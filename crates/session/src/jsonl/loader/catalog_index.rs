//! Append index for ordinary catalog rows. Offsets always refer to a freshly
//! authorized, complete UTF-8 read. Never use a projected chain for resume,
//! mutation, or alias admission.

use super::{
    assistant_model, assistant_profile, has_autonomous_tick_prompt, is_visible_message,
    CatalogCacheRevision, LoadedTranscript,
};
use crate::jsonl::reader::{
    is_transcript_message_type, route_observed_lines, strip_transcript_bom,
};
use crate::jsonl::schema::MessageRead;
use crate::jsonl::title::settled_prompt_position;
use catalog_sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::ops::Range;
use uuid::Uuid;

// Bound one busy session's share of the catalog LRU. Small transcripts don't
// warrant a second index alongside their already cached result.
const MAX_INDEX_BYTES: usize = 1024 * 1024;
const MIN_SOURCE_BYTES: usize = crate::jsonl::LITE_READ_BUF_SIZE;

pub(super) struct CatalogIndex {
    len: usize,
    digest: [u8; 32],
    ids: HashSet<Uuid>,
    lines: Vec<Range<usize>>,
    retained_messages: usize,
    omitted_visible: usize,
}

impl CatalogIndex {
    pub(super) fn bytes(&self) -> usize {
        // Include hash control bytes, slack, allocations and Arc header.
        std::mem::size_of::<Self>()
            + 128
            + 2 * self.ids.capacity() * std::mem::size_of::<Uuid>()
            + self.lines.capacity() * std::mem::size_of::<Range<usize>>()
    }

    fn verified_prefix(&self, content: &str) -> Option<Sha256> {
        let prefix = content.get(..self.len)?;
        let hash = Sha256::new().chain_update(prefix.as_bytes());
        let digest: [u8; 32] = hash.clone().finalize().into();
        (digest == self.digest).then_some(hash)
    }
}

pub(super) struct CatalogParse {
    pub loaded: LoadedTranscript,
    pub omitted_visible: usize,
    pub index: Option<CatalogIndex>,
}

impl CatalogParse {
    fn full(content: &str) -> Self {
        Self {
            loaded: route_observed_lines(
                strip_transcript_bom(content).lines(),
                MessageRead::Catalog,
                |_, _| {},
            ),
            omitted_visible: 0,
            index: None,
        }
    }
}

pub(super) fn parse(
    content: &str,
    cacheable: bool,
    prior: Option<&CatalogIndex>,
    complete_digest: Option<[u8; 32]>,
) -> CatalogParse {
    if !cacheable || content.len() < MIN_SOURCE_BYTES || !content.ends_with('\n') {
        return CatalogParse::full(content);
    }
    let verified = prior
        .filter(|index| index.len < content.len())
        .and_then(|index| index.verified_prefix(content).map(|hash| (index, hash)));
    let prior = verified.as_ref().map(|(index, _)| *index);
    let offset = prior.map_or(0, |index| index.len);
    let retained = prior
        .into_iter()
        .flat_map(|index| index.lines.iter().map(|range| &content[range.clone()]));
    let mut side_records = Vec::new();
    let mut messages = Vec::new();
    let mut loaded = route_observed_lines(
        retained.chain(content[offset..].lines()),
        MessageRead::Catalog,
        |line, kind| {
            let start = line.as_ptr().addr() - content.as_ptr().addr();
            let range = start..start + line.len();
            if is_transcript_message_type(kind) {
                messages.push(range);
            } else if matches!(
                kind,
                "custom-title"
                    | "ai-title"
                    | "agent-name"
                    | "summary"
                    | "relocated"
                    | "pr-link"
                    | "last-prompt"
            ) {
                side_records.push(range);
            }
        },
    );

    // A checkpoint selecting an older branch, duplicate, compact boundary or
    // broken edge needs the complete graph, including timestamp recovery.
    let Some(ids) = linear_chain(&loaded, prior) else {
        if prior.is_some() {
            return CatalogParse::full(content);
        }
        return CatalogParse {
            loaded,
            omitted_visible: 0,
            index: None,
        };
    };
    let omitted_visible = prior.map_or(0, |index| index.omitted_visible);
    if let Some(index) = prior {
        // Collapse only the proven linear prefix, linking each retained
        // participant to its nearest retained ancestor. The final physical
        // message is always retained, so the suffix's actual edges stay intact.
        let prefix = &mut loaded.messages_in_order[..index.retained_messages];
        for position in 1..prefix.len() {
            prefix[position].parent_uuid = Some(prefix[position - 1].uuid.clone());
        }
    }
    let mut next = CatalogIndex {
        len: content.len(),
        digest: complete_digest.unwrap_or_else(|| match verified {
            Some((_, hash)) => hash
                .chain_update(&content.as_bytes()[offset..])
                .finalize()
                .into(),
            None => CatalogCacheRevision::digest(content),
        }),
        ids,
        lines: side_records,
        retained_messages: 0,
        omitted_visible,
    };
    retain_catalog_messages(&mut next, &loaded, messages);
    let index = (next.bytes() <= MAX_INDEX_BYTES).then_some(next);
    CatalogParse {
        loaded,
        omitted_visible,
        index,
    }
}

fn linear_chain(loaded: &LoadedTranscript, prior: Option<&CatalogIndex>) -> Option<HashSet<Uuid>> {
    let rows = &loaded.messages_in_order;
    let last = rows.last()?.uuid.as_str();
    if loaded.malformed_line_count != 0
        || loaded.cleared_to_empty
        || loaded.last_transcript_uuid.as_deref() != Some(last)
        || (loaded.last_prompt_explicit && loaded.last_prompt_leaf_uuid.as_deref() != Some(last))
    {
        return None;
    }
    let mut ids = prior.map_or_else(HashSet::new, |index| index.ids.clone());
    let start = prior.map_or(0, |index| index.retained_messages);
    for (position, row) in rows.iter().enumerate().skip(start) {
        let parent = position.checked_sub(1).map(|i| rows[i].uuid.as_str());
        if row.parent_uuid.as_deref() != parent
            || row.is_sidechain
            || (row.message_type == "system"
                && row.extra.string_at("/subtype") == Some("compact_boundary"))
            || !ids.insert(Uuid::parse_str(&row.uuid).ok()?)
        {
            return None;
        }
    }
    Some(ids)
}

fn retain_catalog_messages(
    next: &mut CatalogIndex,
    loaded: &LoadedTranscript,
    ranges: Vec<Range<usize>>,
) {
    let rows = &loaded.messages_in_order;
    // Before the first settled title, any user row can decide /loop or a
    // command fallback. A later <tick> can still affect an empty display title.
    let prompt = settled_prompt_position(rows).unwrap_or(rows.len());
    let tick = rows
        .iter()
        .position(|row| has_autonomous_tick_prompt(std::slice::from_ref(row)));
    let turn = rows
        .iter()
        .rposition(|row| matches!(row.message_type.as_str(), "user" | "assistant"));
    let model = rows.iter().rposition(|row| assistant_model(row).is_some());
    let profile = rows
        .iter()
        .rposition(|row| assistant_profile(row).is_some());
    for (i, (row, range)) in rows.iter().zip(ranges).enumerate() {
        if i == 0
            || i + 1 == rows.len()
            || (i <= prompt && row.message_type == "user")
            || [turn, model, profile, tick].contains(&Some(i))
        {
            next.lines.push(range);
            next.retained_messages += 1;
        } else if is_visible_message(row) {
            next.omitted_visible += 1;
        }
    }
    next.lines.sort_unstable_by_key(|range| range.start);
}
