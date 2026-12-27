//! Output facts scoped to one external query, including all tool continuations.
//! These projections never decide whether a tool is allowed to run.
use super::*;
use lingxi_core::host::PermissionDenial;
use std::collections::{HashMap, VecDeque};

#[derive(Clone, Copy, Default)]
struct Counts {
    read_only: u64,
    sent: u64,
    may_change: u64,
}

impl Counts {
    fn add(&mut self, effect: ToolCallEffect) {
        match effect {
            ToolCallEffect::ReadOnly => self.read_only += 1,
            ToolCallEffect::Sent => self.sent += 1,
            ToolCallEffect::MayChange => self.may_change += 1,
        }
    }

    fn value(self) -> Value {
        json!({"read_only":self.read_only, "sent":self.sent, "may_change":self.may_change})
    }
}

#[derive(Clone, Copy, Default)]
struct DeniedCall {
    effect: ToolCallEffect,
    role_error: bool,
    unchecked: Option<&'static str>,
}

/// Keep each row paired with its exact UTF-16 input. A late addition to the
/// session's denial log must not change a frame already being assembled.
#[derive(Default)]
pub(super) struct PermissionSummary {
    pub(super) entries: Vec<Value>,
    pub(super) inputs: Vec<Utf16JsonProjection>,
    pub(super) counts: Option<Value>,
}

#[derive(Default)]
pub(super) struct QueryOutput {
    begun: Vec<Utf16JsonProjection>,
    // Provider IDs may be reused across continuations. A result consumes one
    // classification. Calls discarded before publication don't affect totals.
    pending: HashMap<String, VecDeque<ToolCallEffect>>,
    accepted: Counts,
    denied: HashMap<String, Vec<DeniedCall>>,
}

impl QueryOutput {
    pub(super) fn note_effect(&mut self, id: &str, effect: ToolCallEffect) {
        self.pending
            .entry(id.to_owned())
            .or_default()
            .push_back(effect);
    }

    pub(super) fn accept_result(
        &mut self,
        id: &str,
        denial_kind: Option<&str>,
        role_error: bool,
        model_text: &Utf16JsonProjection,
    ) {
        let effect = self
            .pending
            .get_mut(id)
            .and_then(VecDeque::pop_front)
            .unwrap_or_default();
        self.accepted.add(effect);
        if matches!(denial_kind, None | Some("cancelled" | "interrupted")) && !role_error {
            return;
        }
        let unchecked = (denial_kind == Some("automode-unavailable") && !role_error).then(|| {
            if no_auto_check_in_session(model_text) {
                "no_check_in_session"
            } else {
                "no_verdict"
            }
        });
        self.denied
            .entry(id.to_owned())
            .or_default()
            .push(DeniedCall {
                effect,
                role_error,
                unchecked,
            });
    }

    /// Only the permission layer's rows are refusals. Pair those rows with
    /// accepted metadata in occurrence order, including repeated IDs.
    fn denials<'a>(
        &'a self,
        rows: &'a [PermissionDenial],
    ) -> impl Iterator<Item = (&'a PermissionDenial, Option<DeniedCall>)> + 'a {
        let mut occurrences = HashMap::<&str, usize>::new();
        rows.iter().filter_map(move |row| {
            let index = occurrences.entry(row.tool_use_id.as_str()).or_default();
            let call = self
                .denied
                .get(&row.tool_use_id)
                .and_then(|calls| calls.get(*index))
                .copied();
            *index += 1;
            (!call.is_some_and(|call| call.role_error)).then_some((row, call))
        })
    }

    pub(super) fn permission_summary(&self, rows: &[PermissionDenial]) -> PermissionSummary {
        let mut refused = Counts::default();
        let mut other = self.accepted;
        let mut summary = PermissionSummary::default();
        for (row, call) in self.denials(rows) {
            refused.add(call.unwrap_or_default().effect);
            if let Some(call) = call {
                match call.effect {
                    ToolCallEffect::ReadOnly => other.read_only -= 1,
                    ToolCallEffect::Sent => other.sent -= 1,
                    ToolCallEffect::MayChange => other.may_change -= 1,
                }
            }
            let mut entry = json!({
                "tool_name": row.tool_name,
                "tool_use_id": row.tool_use_id,
                // enqueue_result_frame restores the exact source projection.
                "tool_input": json_value_from_projection(&row.tool_input).unwrap_or(Value::Null),
            });
            if let Some(kind) = call.and_then(|call| call.unchecked) {
                entry["auto_mode_unchecked"] = json!(kind);
            }
            summary.entries.push(entry);
            summary.inputs.push(row.tool_input.clone());
        }
        summary.counts = (!summary.entries.is_empty()).then(|| {
            json!({
                "refused": refused.value(), "not_refused": other.value()
            })
        });
        summary
    }
}

impl StreamJsonStream {
    pub(super) fn output_facts(&self) -> std::sync::MutexGuard<'_, QueryOutput> {
        self.query_output
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn record_message_start(&self, id: Utf16JsonProjection) {
        self.output_facts().begun.push(id);
    }

    pub(super) fn append_begun_messages(&self, obj: &mut serde_json::Map<String, Value>) {
        if self.wants_partial_stream_events() {
            let facts = self.output_facts();
            let ids = facts
                .begun
                .iter()
                .map(|id| json!(id.string_at("")))
                .collect();
            obj.insert("begun_message_ids".into(), Value::Array(ids));
        }
    }

    pub(super) fn restore_begun_messages(
        &self,
        frame: &mut Utf16JsonProjection,
    ) -> Result<(), Utf16JsonProjectionError> {
        if frame.contains_property("begun_message_ids") {
            frame.replace_pointer_projection(
                "/begun_message_ids",
                Utf16JsonProjection::array(self.output_facts().begun.clone())?,
            )?;
        }
        Ok(())
    }
}
