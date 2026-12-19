//! Per-worker model projections. Every invocation still runs through the
//! memory permission gate and reads current data before we compare results.
use crate::handback_output::{HandbackReportOutput, PREVIEW_UTF16};
use lingxi_core::host::tool_invoker::{ToolInvocationResult, ToolInvokerError};
use lingxi_core::types::utf16_json::Utf16JsonProjection as Source;
use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Mutex;

const SHELL_LIMIT: usize = 30_000;
const REPEAT_NOTICE: usize = 6;
const REPEAT_STOP: usize = 12;
const DENIAL_NOTICE: usize = 3;
const CONSOLIDATION_REMINDER: &str = "<system-reminder>\nYou are repeating inspections without finding new information. Inspection is complete. Proceed directly to consolidation and pruning using the contents already returned. Do not call Read, Glob, Grep or shell inspections again for these results. Your next action should be a supported Write or Edit, removal of a confirmed redundant memory file, or a final answer if no changes are needed. Keep the current facts in one canonical note and reconcile MEMORY.md with the files you keep.\n</system-reminder>";

/// State belongs to one fork, never the parent or another worker.
pub struct MemoryToolResults {
    output: Option<HandbackReportOutput>,
    auto_dream: Option<Mutex<ReadProgress>>,
}

#[derive(Default)]
struct ReadProgress {
    // Keep only the last digest for a call. A file reverting from B to A is
    // a change even if A appeared earlier in this fork.
    last: HashMap<u64, u64>,
    search_hits: HashSet<u64>,
    last_was_search: bool,
    used_read_grace: bool,
    reminder_sent: bool,
    review_pending: bool,
    shell_denials: usize,
    denial_notice: bool,
    consecutive: usize,
}

impl ReadProgress {
    fn observe(&mut self, name: &str, input: &Source, units: &[u16]) -> usize {
        let mut hash = DefaultHasher::new();
        name.hash(&mut hash);
        input
            .to_json_string()
            .expect("valid tool input")
            .hash(&mut hash);
        let key = hash.finish();
        let mut content = DefaultHasher::new();
        units.hash(&mut content);
        let digest = content.finish();
        let previous = self.last.insert(key, digest);
        let search = matches!(name, "Glob" | "Grep");
        // A series of narrower patterns can enumerate an already returned
        // directory one file at a time. Track the actual paths or matching
        // lines, including their root. A changed response to a known query
        // still wins, even if the change was the removal of a line.
        let mut covered = false;
        if search && input.string_at("").is_none() && !units.is_empty() {
            covered = true;
            for line in units
                .split(|unit| *unit == 10)
                .filter(|line| !line.is_empty())
            {
                let mut entry = DefaultHasher::new();
                (name, input.string_at("/path"), line).hash(&mut entry);
                if self.search_hits.insert(entry.finish()) {
                    covered = false;
                }
            }
        }
        if previous.map_or(covered, |prior| prior == digest) {
            // Allow one verification pass when the worker switches from a
            // stalled search to opening the notes before editing them.
            if self.consecutive >= REPEAT_NOTICE
                && self.last_was_search
                && name == "Read"
                && !self.used_read_grace
            {
                self.consecutive = 0;
                self.used_read_grace = true;
            }
            self.consecutive += 1;
        } else {
            self.consecutive = 0;
            self.used_read_grace = false;
        }
        self.last_was_search = search;
        self.consecutive
    }
}

impl MemoryToolResults {
    /// Denials bypass the successful-result projection. Changing a search
    /// term does not make a rejected shell operation productive.
    pub(crate) fn invocation_error(&self, name: &str, error: ToolInvokerError) -> ToolInvokerError {
        let Some(progress) = &self.auto_dream else {
            return error;
        };
        if !matches!(name, "Bash" | "PowerShell" | "Shell")
            || !matches!(&error, ToolInvokerError::Denied(_))
        {
            return error;
        }
        let mut state = progress.lock().unwrap_or_else(|e| e.into_inner());
        state.shell_denials += 1;
        if state.shell_denials >= REPEAT_STOP {
            return ToolInvokerError::Abort(
                "Dream stopped after repeated denied shell commands without progress.".into(),
            );
        }
        if state.shell_denials % DENIAL_NOTICE == 0 {
            state.denial_notice = true;
            state.review_pending = true;
        }
        error
    }

    pub(crate) fn take_denial_notice(&self) -> Option<lingxi_core::types::ConversationMessage> {
        let mut state = self
            .auto_dream
            .as_ref()?
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut state.denial_notice).then(|| {
            lingxi_core::types::ConversationMessage::user_meta(
                lingxi_core::types::MessageId::new(),
                "<system-reminder>\nRepeated shell operations have been denied. Stop retrying them. Changing search terms cannot resolve this. Do not run more shell searches. Finish consolidation now using the contents already returned. Preserve existing paths, apply supported changes with Write or Edit, prune only confirmed redundant copies with an allowed removal, and reconcile MEMORY.md. If no changes are justified, finish now.\n</system-reminder>".into(),
            )
        })
    }

    /// Coalesce concurrent duplicate results into a single check at the
    /// request boundary, when the worker has seen the whole batch.
    pub(crate) fn take_stalled_review(&self) -> bool {
        self.auto_dream.as_ref().is_some_and(|state| {
            let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut state.review_pending)
        })
    }

    pub(crate) fn new(output: Option<HandbackReportOutput>, auto_dream: bool) -> Self {
        Self {
            output,
            auto_dream: auto_dream.then(Mutex::default),
        }
    }

    pub(crate) async fn project(
        &self,
        name: &str,
        input: &Source,
        provider_id: Option<&str>,
        mut result: ToolInvocationResult,
    ) -> Result<ToolInvocationResult, ToolInvokerError> {
        let shell = matches!(name, "Bash" | "PowerShell" | "Shell");
        if let Some(progress) = self.auto_dream.as_ref().filter(|_| !result.is_error) {
            let mut state = progress.lock().unwrap_or_else(|e| e.into_inner());
            state.shell_denials = 0;
            state.denial_notice = false;
        }
        if !shell && !matches!(name, "Read" | "Grep" | "Glob") {
            if let Some(progress) = self.auto_dream.as_ref().filter(|_| !result.is_error) {
                *progress.lock().unwrap_or_else(|e| e.into_inner()) = ReadProgress::default();
            }
            return Ok(result);
        }
        // Rooted memory pruning is performed by the host before Bash.call.
        // Handle empty successful output here so both paths agree.
        if name == "Bash"
            && !result.is_error
            && result
                .model_content
                .as_ref()
                .and_then(|text| text.string_at(""))
                == Some("")
        {
            result.model_content = Some("(Bash completed with no output)".into());
        }
        let body = result.model_content.as_ref().unwrap_or(&result.data);
        let Some(units) = body.string_units("") else {
            return Ok(result);
        };
        if let Some(progress) = self.auto_dream.as_ref().filter(|_| !result.is_error) {
            // A pattern change alone is not progress when the same lines are
            // omitted or the same directory keeps yielding empty searches.
            // Keep exact queries to detect changes to earlier results.
            let empty_search = matches!(
                (name, body.string_at("")),
                ("Grep", Some("No matches found")) | ("Glob", Some("No files found"))
            );
            let target = if empty_search {
                Some(Source::from(
                    input.string_at("/path").unwrap_or_default().to_owned(),
                ))
            } else {
                omitted_transcript_target(name, input, body)
            };
            let mut state = progress.lock().unwrap_or_else(|e| e.into_inner());
            let repeats = state.observe(name, target.as_ref().unwrap_or(input), &units);
            if repeats >= REPEAT_STOP {
                return Err(ToolInvokerError::Abort(
                    "Dream stopped after repeated unchanged tool results without progress.".into(),
                ));
            }
            // A batch can contain several repeated Reads. Recheck outstanding
            // file work once more when we start returning the limit notice.
            if repeats == REPEAT_STOP - 3 {
                state.review_pending = true;
            }
            // A result is untrusted tool data. Send the host's guidance as
            // its own meta row once per inspection phase, before a long
            // sequence of duplicate calls can dominate the conversation.
            let duplicate_preview = repeats > 0 && units.len() > PREVIEW_UTF16;
            let omitted_again = repeats > 0 && !empty_search && target.is_some();
            // Tool definitions precede the system prompt in the cache key.
            // Keep them frozen even on a stall. Only append advice to the tail.
            if repeats == REPEAT_NOTICE
                || (!state.reminder_sent
                    && state.last.len() >= REPEAT_NOTICE
                    && (duplicate_preview || omitted_again))
            {
                state.reminder_sent = true;
                state.review_pending = true;
                result
                    .new_messages
                    .push(lingxi_core::types::ConversationMessage::user_meta(
                        lingxi_core::types::MessageId::new(),
                        CONSOLIDATION_REMINDER.into(),
                    ));
            }
            if empty_search && repeats >= REPEAT_NOTICE {
                result.model_content = Some(format!(
                    "{}\nSeveral searches here have returned no results. Use the evidence already gathered to finish consolidating the notes and their MEMORY.md links, then stop.",
                    body.string_at("").unwrap_or_default()
                ).into());
                return Ok(result);
            }
            if omitted_again {
                result.model_content = Some(format!(
                    "{}\nThese same lines were omitted before. Changing the search pattern cannot reveal them. If still needed, use Read with offset and limit for the specific lines. Otherwise finish consolidating the notes and their MEMORY.md links.",
                    body.string_at("").unwrap_or_default()
                ).into());
                return Ok(result);
            }
            // A duplicate larger than a preview can already cost thousands
            // of tokens. Small verification reads retain the native reply.
            if repeats >= REPEAT_NOTICE || duplicate_preview {
                let notice = if repeats >= REPEAT_STOP - 3 {
                    "Inspection limit reached. The worker will stop if unchanged calls continue. Make the justified memory changes now or finish without further tools."
                } else if matches!(name, "Grep" | "Glob") {
                    "These entries have already been returned. Use the earlier results. Finish consolidating the notes and their MEMORY.md links, then stop."
                } else {
                    "This result is unchanged. Use the earlier tool result. Finish consolidating the notes and their MEMORY.md links, then stop."
                };
                result.model_content = Some(notice.into());
                return Ok(result);
            }
            if name == "Read"
                && input.string_at("/file_path").is_some_and(|p| {
                    p.ends_with(".jsonl")
                        && self.output.as_ref().is_some_and(|out| {
                            std::path::Path::new(p).parent() == out.session_dir.parent()
                        })
                })
            {
                if let Some(text) = body.string_at("").and_then(without_prompt_snapshots) {
                    result.model_content = Some(text.into());
                    return Ok(result);
                }
            }
        }
        if shell && units.len() > SHELL_LIMIT {
            if let Some(output) = &self.output {
                if let Some(saved) = output
                    .substitute_above(&units, provider_id, SHELL_LIMIT)
                    .await
                {
                    result.model_content = Some(saved.text);
                }
            }
        }
        Ok(result)
    }
}

fn omitted_transcript_target(name: &str, input: &Source, body: &Source) -> Option<Source> {
    let path = input.string_at("/path")?;
    if name != "Grep" || !path.ends_with(".jsonl") {
        return None;
    }
    let text = body.string_at("")?;
    (!text.is_empty()
        && text.lines().all(|line| {
            line.strip_suffix(":[Omitted long matching line]")
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        }))
    .then(|| Source::from(path.to_owned()))
}

/// LingXi transcripts may contain a complete copy of the host prompt in one
/// numbered line. It is not dialogue. Keep line numbers and every other row.
fn without_prompt_snapshots(text: &str) -> Option<String> {
    if text.len() <= SHELL_LIMIT || !text.contains("prompt_snapshot") {
        return None;
    }
    let mut shortened = String::new();
    let mut changed = false;
    for line in text.split_inclusive('\n') {
        if line.len() > SHELL_LIMIT {
            if let Some((number, json)) = line.split_once('\t') {
                if let Ok(row) = serde_json::from_str::<serde_json::Value>(json) {
                    if row["type"] == "attachment" && row["attachment"]["type"] == "prompt_snapshot"
                    {
                        shortened.push_str(number);
                        shortened.push_str("\t[Omitted host prompt snapshot]");
                        if line.ends_with('\n') {
                            shortened.push('\n');
                        }
                        changed = true;
                        continue;
                    }
                }
            }
        }
        shortened.push_str(line);
    }
    changed.then_some(shortened)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(text: &str) -> ToolInvocationResult {
        ToolInvocationResult {
            data: "structured original".into(),
            model_content: Some(text.to_owned().into()),
            new_messages: vec![],
            is_error: false,
            context_modifier: None,
            mcp_meta: None,
            turn_end: None,
            context: Source::parse("[]").unwrap(),
            tool_discovery: None,
            context_state: None,
        }
    }

    #[tokio::test]
    async fn auto_dream_detects_cycles_but_rechecks_ranges_writes_and_changed_files() {
        let state = MemoryToolResults::new(None, true);
        let a = Source::parse(r#"{"file_path":"MEMORY.md"}"#).unwrap();
        let b = Source::parse(r#"{"file_path":"topic.md"}"#).unwrap();
        let range = Source::parse(r#"{"file_path":"topic.md","offset":2}"#).unwrap();
        for i in 0..(2 + REPEAT_NOTICE) {
            let input = if i % 2 == 0 { &a } else { &b };
            let res = state
                .project("Read", input, None, result("same"))
                .await
                .unwrap();
            assert_eq!(res.data.string_at(""), Some("structured original"));
            assert_eq!(
                res.model_content.unwrap().string_at("") == Some("same"),
                i < 1 + REPEAT_NOTICE
            );
        }
        for (name, input, text) in [
            ("Read", &range, "same"),
            ("Read", &b, "updated"),
            ("Write", &b, "ok"),
            ("Read", &a, "same"),
        ] {
            let res = state
                .project(name, input, None, result(text))
                .await
                .unwrap();
            assert_eq!(res.model_content.unwrap().string_at(""), Some(text));
        }
        let other = MemoryToolResults::new(None, false);
        for i in 1..=REPEAT_STOP {
            let res = state.project("Read", &a, None, result("same")).await;
            assert_eq!(
                matches!(res, Err(ToolInvokerError::Abort(_))),
                i == REPEAT_STOP
            );
            let res = other
                .project("Read", &a, None, result("same"))
                .await
                .unwrap();
            assert_eq!(res.model_content.unwrap().string_at(""), Some("same"));
        }
    }

    #[test]
    fn auto_dream_groups_only_fully_omitted_lines_in_the_same_transcript() {
        let a = Source::parse(r#"{"path":"a.jsonl","pattern":"user"}"#).unwrap();
        let b = Source::parse(r#"{"path":"a.jsonl","pattern":"content"}"#).unwrap();
        let c = Source::parse(r#"{"path":"b.jsonl","pattern":"content"}"#).unwrap();
        let key =
            |input, text: &str| omitted_transcript_target("Grep", input, &text.to_owned().into());
        let omitted = "3:[Omitted long matching line]";
        assert_eq!(key(&a, omitted), key(&b, omitted));
        assert_ne!(key(&b, omitted), key(&c, omitted));
        assert!(key(&a, "No matches found").is_none());
        assert!(key(&a, &format!("{omitted}\n4:real text")).is_none());
    }

    #[test]
    fn auto_dream_recognizes_subset_searches_and_allows_one_readback_pass() {
        let mut state = ReadProgress::default();
        let file = Source::parse(r#"{"file_path":"a.md"}"#).unwrap();
        let listing = |path: &str, pattern: &str| {
            Source::plain(serde_json::json!({"path":path,"pattern":pattern}))
        };
        let all = listing("notes", "*");
        let paths = "a.md\nb.md".encode_utf16().collect::<Vec<_>>();
        let one = "a.md".encode_utf16().collect::<Vec<_>>();
        assert_eq!(state.observe("Read", &file, &[97]), 0);
        assert_eq!(state.observe("Glob", &all, &paths), 0);
        for i in 1..=REPEAT_NOTICE {
            let pattern = format!("{}a.md", "*".repeat(i));
            assert_eq!(state.observe("Glob", &listing("notes", &pattern), &one), i);
        }
        assert_eq!(state.observe("Read", &file, &[97]), 1);
        assert_eq!(state.observe("Glob", &listing("other", "*"), &one), 0);
        assert_eq!(state.observe("Glob", &all, &one), 0);
    }

    #[test]
    fn auto_dream_counts_only_unchanged_results_including_reversions() {
        let mut state = ReadProgress::default();
        let input = Source::parse(r#"{"file_path":"topic.md"}"#).unwrap();
        for (body, repeats) in [(1, 0), (1, 1), (2, 0), (1, 0), (1, 1)] {
            assert_eq!(state.observe("Read", &input, &[body]), repeats);
        }
    }

    #[tokio::test]
    async fn auto_dream_counts_shell_denials_and_resets_after_success() {
        let state = MemoryToolResults::new(None, true);
        let other = MemoryToolResults::new(None, false);
        let denial = || ToolInvokerError::Denied("read-only".into());
        for _ in 0..2 {
            for n in 1..=REPEAT_STOP {
                let err = state.invocation_error("Bash", denial());
                assert_eq!(matches!(err, ToolInvokerError::Abort(_)), n == REPEAT_STOP);
                assert!(matches!(
                    other.invocation_error("Bash", denial()),
                    ToolInvokerError::Denied(_)
                ));
                assert!(matches!(
                    state.invocation_error("Read", denial()),
                    ToolInvokerError::Denied(_)
                ));
                let notice = n < REPEAT_STOP && n % DENIAL_NOTICE == 0;
                assert_eq!(state.take_denial_notice().is_some(), notice);
                assert!(state.take_denial_notice().is_none());
                assert_eq!(state.take_stalled_review(), notice);
            }
            state
                .project(
                    "Read",
                    &Source::plain(serde_json::json!({})),
                    None,
                    result("ok"),
                )
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn auto_dream_stall_only_appends_a_reminder_and_preserves_the_frozen_prefix() {
        use crate::memory_fork::MemoryForkProjection;
        use lingxi_core::host::SourceToolWireDefinition;
        use std::sync::Arc;
        let state = Arc::new(MemoryToolResults::new(None, true));
        let parent = Arc::new(MemoryForkProjection {
            tool_results: Some(state.clone()),
            tool_invoker: None,
            system_prompt_input: None,
            tools: ["Read", "Edit", "Grep", "Write", "Bash", "Glob"]
                .into_iter()
                .map(|name| SourceToolWireDefinition {
                    name: name.into(),
                    description: "test".into(),
                    input_schema: Source::parse("{}").unwrap(),
                    strict: false,
                    defer_loading: false,
                })
                .collect(),
            typed_attachment_ids: HashSet::new(),
            task_deliveries: HashMap::new(),
            model_source: Some("route".into()),
        });
        let request = || MemoryForkProjection::rebind_for_route(&parent, false, None, None, &[]);
        let input = Source::parse(r#"{"file_path":"a.md"}"#).unwrap();
        for i in 0..REPEAT_STOP {
            assert!(Arc::ptr_eq(&request(), &parent));
            let result = state
                .project("Read", &input, None, result("same"))
                .await
                .unwrap();
            assert_eq!(result.new_messages.len(), usize::from(i == REPEAT_NOTICE));
            assert_eq!(
                state.take_stalled_review(),
                i == REPEAT_NOTICE || i == REPEAT_STOP - 3
            );
            assert!(!state.take_stalled_review());
        }
        assert_eq!(parent.tools.len(), 6);
        assert!(Arc::ptr_eq(&request(), &parent));
    }

    #[tokio::test]
    async fn auto_dream_injects_one_host_reminder_after_redundant_large_search() {
        let state = MemoryToolResults::new(None, true);
        let text = "x".repeat(PREVIEW_UTF16 + 1);
        for i in 0..(REPEAT_NOTICE + 3) {
            let input = Source::plain(serde_json::json!({"path":"logs","pattern":i.to_string()}));
            let msg = if i < REPEAT_NOTICE {
                format!("{i}\n{text}")
            } else {
                text.clone()
            };
            let res = state
                .project("Grep", &input, None, result(&msg))
                .await
                .unwrap();
            assert_eq!(res.new_messages.len(), usize::from(i == REPEAT_NOTICE));
            if let Some(row) = res.new_messages.first() {
                assert!(matches!(
                    row,
                    lingxi_core::types::ConversationMessage::User { is_meta: true, .. }
                ));
            }
        }
    }

    #[tokio::test]
    async fn auto_dream_bounds_empty_searches_across_patterns_but_not_directories() {
        let state = MemoryToolResults::new(None, true);
        let empty = "No matches found";
        for i in 0..=REPEAT_NOTICE {
            let input =
                Source::plain(serde_json::json!({"path":"sessions","pattern":format!("kind-{i}")}));
            let res = state
                .project("Grep", &input, None, result(empty))
                .await
                .unwrap();
            let projected = res.model_content.unwrap();
            let msg = projected.string_at("").unwrap();
            assert!(msg.starts_with(empty));
            assert_eq!(msg.contains("Several searches"), i == REPEAT_NOTICE);
        }
        let other = Source::parse(r#"{"path":"notes","pattern":"release"}"#).unwrap();
        let res = state
            .project("Grep", &other, None, result(empty))
            .await
            .unwrap();
        assert_eq!(res.model_content.unwrap().string_at(""), Some(empty));
    }

    #[tokio::test]
    async fn memory_worker_renders_empty_bash_success_only() {
        let state = MemoryToolResults::new(None, true);
        let input = Source::parse(r#"{"command":"rm old.md"}"#).unwrap();
        for error in [true, false] {
            let mut invocation = result("");
            invocation.is_error = error;
            let mapped = state
                .project("Bash", &input, None, invocation)
                .await
                .unwrap();
            let expected = if error {
                ""
            } else {
                "(Bash completed with no output)"
            };
            assert_eq!(mapped.model_content.unwrap().string_at(""), Some(expected));
        }
    }

    #[tokio::test]
    async fn auto_dream_keeps_one_copy_of_large_search_results() {
        let state = MemoryToolResults::new(None, true);
        let input = Source::parse(r#"{"pattern":"review"}"#).unwrap();
        for size in [PREVIEW_UTF16, PREVIEW_UTF16 + 1] {
            let text = "x".repeat(size);
            for duplicate in [false, true] {
                let res = state
                    .project("Grep", &input, None, result(&text))
                    .await
                    .unwrap();
                let projected = res.model_content.unwrap();
                assert_eq!(
                    projected.string_at("") == Some(text.as_str()),
                    !duplicate || size == PREVIEW_UTF16
                );
            }
        }
    }

    #[test]
    fn auto_dream_omits_only_oversized_host_snapshots() {
        let filler = "x".repeat(SHELL_LIMIT);
        let user = format!(
            "2\t{}",
            serde_json::json!({"type":"user","content":filler,"attachment":{"type":"prompt_snapshot"}})
        );
        let host = format!(
            "1\t{}",
            serde_json::json!({"type":"attachment","attachment":{"type":"prompt_snapshot","spec":filler}})
        );
        assert!(without_prompt_snapshots(&user).is_none());
        let mixed = format!("{host}\n{user}\n3\tmalformed");
        assert_eq!(
            without_prompt_snapshots(&mixed).unwrap(),
            format!("1\t[Omitted host prompt snapshot]\n{user}\n3\tmalformed")
        );
    }
}
