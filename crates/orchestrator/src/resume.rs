//! Resume entrypoint — load a prior session, validate the chain, replay its
//! messages into a fresh [`SessionState`], and continue the turn loop.
//!
//! Spec §3 M5-08 row + §4.x resume completeness checks.
//!
//! ## SES-4: this layer is a pure transcript replay, deliberately
//!
//! Verified 2026-09-14: nothing in this file mentions tasks or background
//! workers, so a resume through it does not re-attach to a background session
//! that is still running. That is the gap the backlog names — but the
//! capability is not missing from the product, only from this layer: shell
//! handoff/adoption lives at the CLI composition root
//! (`apps/cli/src/shell_handoff.rs` driving
//! `TaskRegistryHandle::{export,prepare,adopt}_shell_handoff`), and a live
//! attach is an explicit `lingxi-cli attach` (`apps/cli/src/commands/attach.rs`).
//!
//! ⇒ The question to settle before building anything here is which HOSTS lose
//! live workers on resume — desktop and mobile resume through this path and
//! have no `attach` command — not whether `replay_session_state` "should" know
//! about tasks. Moving the adoption down into the orchestrator would also move
//! it away from the only layer that currently owns process handles.
//!
//! Plan adaptation: the M5-07 `load_session` surface takes
//! `(lingxi_home, cwd, session_id, fs)` (rather than the plan-doc's
//! `(session_id, cwd)`), so [`replay_session_state`] mirrors that signature.
//! The CLI/REPL callers already have a `lingxi_home: PathBuf` and an
//! `Arc<dyn FileSystem>` from M3-01 + M4-01, so threading them through is
//! cheap and avoids hard-coding `dirs::home_dir()` inside the orchestrator.

use crate::config::OrchestratorConfig;
use crate::conversation::{ConversationOrchestrator, NoStreamingApiClient, OrchestratorApiClient};
use crate::test_support::{HookExecutor, PermissionGate};
use lingxi_core::host::{FileSystem, OutputStream};
use lingxi_core::session::{ActiveGoalState, GoalOrigin};
use lingxi_core::types::utf16_json::{JsonValueView, Utf16JsonProjection};
use lingxi_core::types::{ContentBlock, ConversationMessage, MessageId, SessionId, ToolUseId};
use lingxi_core::SessionState;
use llm_runtime::services::sdk::protocol::JsonPayload;
use serde::de::DeserializeOwned;
use serde_json::Value;
use session::jsonl::{JsonlMessage, JsonlWriter, LoadedTranscript, LoaderError};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use telemetry::tengu::session::RESUMED;
use tokio::sync::Mutex;
use tool_api::registry::ToolRegistry;
use uuid::Uuid;

#[cfg(test)]
mod compaction_iteration_tests;
#[cfg(test)]
mod deferred_authority_tests;
mod deferred_checkpoint;
#[cfg(test)]
mod deferred_state_replay_tests;
pub(crate) mod file_state;
#[cfg(test)]
mod file_state_tests;
#[cfg(test)]
mod mod_attachment_provenance_tests;
#[cfg(test)]
mod nested_memory_mod_recovery_tests;
mod plan_files;
pub(crate) mod todo_state;
#[cfg(test)]
mod typed_policy_recovery_tests;

/// Errors raised by the resume path. Forwards loader errors verbatim.
#[derive(Debug, thiserror::Error)]
pub enum ResumeError {
    /// Bubbled up from [`load_session`].
    #[error(transparent)]
    Loader(#[from] LoaderError),
    /// Deferred-tool replay failed after the transcript loaded.
    #[error("deferred replay: {0}")]
    DeferredReplay(String),
    /// The captured conversation profile could not be restored.
    #[error("conversation profile restore: {0}")]
    Profile(String),
}

// Shared by the two unconditional test modules below. Keep this helper under
// cfg(test), outside either nested module, so default lib-test builds can see it.
#[cfg(test)]
fn hook_attachment_row(session: Uuid, uuid: Uuid, attachment: Value) -> JsonlMessage {
    serde_json::from_value(serde_json::json!({
        "type":"attachment",
        "uuid":uuid.to_string(),
        "parentUuid":null,
        "sessionId":session.to_string(),
        "attachment":attachment
    }))
    .unwrap()
}

#[cfg(test)]
mod mod_session_turn_resume_tests {
    use super::*;

    #[test]
    fn native_memory_347_replay_recovers_only_index_hook_targets() {
        let advisory = memory::memory_index_cap_notice(&"x\n".repeat(160))
            .unwrap()
            .text;
        for (event, body, marked) in [
            ("PostToolUse", advisory.as_str(), true),
            ("PreToolUse", advisory.as_str(), false),
            ("PostToolUse", "an unrelated hook", false),
        ] {
            let id = Uuid::new_v4();
            let row = hook_attachment_row(
                Uuid::new_v4(),
                id,
                serde_json::json!({
                    "type": "hook_additional_context",
                    "hookEvent": event,
                    "hookName": format!("{event}:Write"),
                    "toolUseID": "write-347",
                    "content": ["another context", body]
                }),
            );
            let message = hook_attachment_message_for_api(&row, id).unwrap();
            let ConversationMessage::User { origin, .. } = message else {
                unreachable!()
            };
            assert_eq!(
                origin,
                marked.then(|| crate::prompt::memory_update::index_notice_origin("write-347"))
            );
        }
    }

    #[test]
    fn captured_queued_human_attachment_cold_resume_restores_system_api_input() {
        let fixture = Utf16JsonProjection::parse(include_str!(
            "../../../scripts/tests/headless-fixtures/native-2.1.293-queued-command-jsonl.json"
        ))
        .unwrap();
        let mut count = 0;
        for index in 0..fixture.array_len("/rows").unwrap_or_default() {
            let path = format!("/rows/{index}/rawLine");
            let raw = fixture.string_at(&path).unwrap();
            if !raw.contains("\"type\":\"attachment\"") {
                continue;
            }
            let loaded = session::jsonl::reader::route_lines(raw);
            let row = loaded.messages_in_order.first().unwrap();
            let source_uuid = row
                .attachment_projection
                .as_ref()
                .and_then(|attachment| attachment.string_at("/source_uuid"))
                .unwrap();
            let message =
                queued_human_attachment_message_for_api(row, Uuid::parse_str(&row.uuid).unwrap())
                    .unwrap();
            assert_eq!(message.id().as_uuid().to_string(), source_uuid);
            let ConversationMessage::User {
                content,
                api_message_override: Some(api),
                ..
            } = &message
            else {
                panic!("queued attachment API projection");
            };
            assert_eq!(*content, api.content);
            let expected = row
                .extra
                .string_at("/rendered/0/content")
                .unwrap()
                .strip_prefix("<system-reminder>\n")
                .unwrap()
                .strip_suffix("\n</system-reminder>")
                .unwrap();
            // Product branding is an explicit allowed difference; compare
            // all remaining Native text without changing the captured row.
            assert_eq!(
                expected.matches("This is how Claude Code surfaces").count(),
                1
            );
            let expected = expected.replacen(
                "This is how Claude Code surfaces",
                &format!("This is how {} surfaces", branding::PRODUCT_NAME),
                1,
            );
            assert_eq!(message.text_content(), expected);
            // API role overrides are applied by the same request normalizer used before
            // production conversion.
            let normalized = llm_runtime::convert::normalize_messages_for_api_with_tool_search(
                vec![message],
                true,
                None,
            );
            let model = llm_runtime::convert::to_llm_messages(normalized).unwrap();
            assert_eq!(model[0].role, "system");
            count += 1;
        }
        assert_eq!(count, 2);
    }

    fn prompt_ingress_row(
        session: Uuid,
        uuid: Uuid,
        attachment: Value,
        rendered_role: &str,
        rendered: &str,
    ) -> JsonlMessage {
        let mut row = hook_attachment_row(session, uuid, attachment);
        row.extra = Utf16JsonProjection::from_serde_value(&serde_json::json!({
            "rendered": [{"content": rendered}],
            "renderedRole": rendered_role
        }))
        .unwrap();
        row
    }

    #[test]
    fn replay_rejects_retired_mode_instructions_but_preserves_user_text_and_other_reminders() {
        let session = Uuid::new_v4();
        let row = |is_meta: bool, body: &str| -> JsonlMessage {
            serde_json::from_value(serde_json::json!({
                "type": "user", "uuid": Uuid::new_v4(), "sessionId": session,
                "parentUuid": null, "isMeta": is_meta,
                "message": {"role":"user", "content": [{"type":"text",
                    "text":format!("<system-reminder>\n{body}\n</system-reminder>")}]}
            }))
            .unwrap()
        };
        let mut rows = [
            "Ultracode is on. Use a retired tool.",
            "Ultracode is still on. Continue.",
            "Ultracode is off. Stop.",
            "The user explicitly requested ultracode. Start.",
        ]
        .map(|body| row(true, body))
        .to_vec();
        rows.push(row(false, "Ultracode is on. Use a retired tool."));
        rows.push(row(true, "An unrelated reminder."));
        let state = state_from_messages(session, &rows);
        assert_eq!(state.history.len(), rows.len());
        let model = state.model_context_history();
        assert_eq!(model.len(), 2);
        assert_eq!(model[0].id().as_uuid().to_string(), rows[4].uuid);
        assert_eq!(model[1].id().as_uuid().to_string(), rows[5].uuid);
    }

    #[test]
    fn cold_resume_keeps_excluded_attachment_in_history_but_not_model_context() {
        let session_id = Uuid::new_v4();
        let excluded_id = Uuid::new_v4();
        let visible_id = Uuid::new_v4();
        let payload = serde_json::json!({"type":"environment","snapshot":{}});
        let mut excluded = prompt_ingress_row(
            session_id,
            excluded_id,
            payload.clone(),
            "system",
            "same evidence",
        );
        excluded
            .extra
            .set_field(
                "isModelContextExcluded",
                Utf16JsonProjection::from_serde_value(&serde_json::json!(true)).unwrap(),
            )
            .unwrap();
        let visible =
            prompt_ingress_row(session_id, visible_id, payload, "system", "same evidence");
        let queued_id = MessageId::new();
        let mut queued = prompt_ingress_row(
            session_id,
            Uuid::new_v4(),
            serde_json::json!({
                "type":"queued_command",
                "commandMode":"prompt",
                "prompt":"queued request",
                "source_uuid":queued_id.to_string()
            }),
            "system",
            "queued request",
        );
        queued
            .extra
            .set_field(
                "isModelContextExcluded",
                Utf16JsonProjection::from_serde_value(&serde_json::json!(true)).unwrap(),
            )
            .unwrap();

        let state = state_from_messages(session_id, &[excluded, visible, queued]);
        assert_eq!(state.history.len(), 3);
        let model = state.model_context_history();
        assert_eq!(model.len(), 1);
        assert_eq!(model[0].id().as_uuid(), visible_id);
        assert!(state
            .model_context_excluded_messages
            .contains(&MessageId::from_uuid(excluded_id)));
        assert!(state.model_context_excluded_messages.contains(&queued_id));
    }

    #[test]
    fn prompt_ingress_resume_uses_rendered_roles_and_restores_listing_deltas() {
        let session_id = Uuid::new_v4();
        let environment_id = Uuid::new_v4();
        let fallback_id = Uuid::new_v4();
        let agent_initial_id = Uuid::new_v4();
        let agent_delta_id = Uuid::new_v4();
        let skill_id = Uuid::new_v4();
        let mut skill_row = prompt_ingress_row(
            session_id,
            skill_id,
            serde_json::json!({"type":"skill_listing","names":["skill-🧪"]}),
            "system",
            "Skill listing",
        );
        skill_row.attachment_projection = Some(
            Utf16JsonProjection::parse(r#"{"type":"skill_listing","names":["odd-\ud800"]}"#)
                .unwrap(),
        );
        let rows = vec![
            prompt_ingress_row(
                session_id,
                environment_id,
                serde_json::json!({"type":"environment","snapshot":{}}),
                "system",
                "# Environment\nworkspace",
            ),
            prompt_ingress_row(
                session_id,
                fallback_id,
                serde_json::json!({"type":"unknown_command_fallback","commandName":"missing"}),
                "user",
                "<system-reminder>unknown command</system-reminder>",
            ),
            prompt_ingress_row(
                session_id,
                agent_initial_id,
                serde_json::json!({
                    "type":"agent_listing_delta",
                    "addedTypes":["alpha"],
                    "removedTypes":[]
                }),
                "system",
                "Available agent types",
            ),
            prompt_ingress_row(
                session_id,
                agent_delta_id,
                serde_json::json!({
                    "type":"agent_listing_delta",
                    "addedTypes":["beta"],
                    "removedTypes":["alpha"]
                }),
                "system",
                "Agent types changed",
            ),
            skill_row,
        ];

        let environment = hook_attachment_message_for_api(&rows[0], environment_id).unwrap();
        assert!(matches!(
            &environment,
            ConversationMessage::User { is_meta: true, .. }
        ));
        assert_eq!(environment.text_content(), "# Environment\nworkspace");
        let fallback = hook_attachment_message_for_api(&rows[1], fallback_id).unwrap();
        // Native 2.1.295's renderer sets isMeta independently of renderedRole.
        assert!(matches!(&fallback, ConversationMessage::User { .. }));
        assert!(fallback.is_meta());
        assert_eq!(rows[1].extra.string_at("/renderedRole"), Some("user"));
        assert!(rows[1].extra.at_pointer("/isMeta").is_none());
        assert!(rows[1]
            .attachment_projection
            .as_ref()
            .unwrap()
            .at_pointer("/isMeta")
            .is_none());
        assert_eq!(
            fallback.text_content(),
            "<system-reminder>unknown command</system-reminder>"
        );

        let active_ids = rows
            .iter()
            .map(|row| MessageId::from_uuid(Uuid::parse_str(&row.uuid).unwrap()))
            .collect::<HashSet<_>>();
        let (agents, skills, _) = prompt_ingress_sent_sets_from_messages(&rows, &active_ids);
        assert_eq!(agents, HashSet::from(["beta".to_owned()]));
        assert!(skills.contains(&vec![
            u16::from(b'o'),
            u16::from(b'd'),
            u16::from(b'd'),
            u16::from(b'-'),
            0xd800,
        ]));
    }

    #[test]
    fn restored_mod_chain_context_uses_plugin_origin_and_skips_record_only_hooks() {
        let session = Uuid::new_v4();
        let plugin_id = Uuid::new_v4();
        let ignored_id = Uuid::new_v4();
        let rows = vec![
            hook_attachment_row(
                session,
                plugin_id,
                serde_json::json!({
                    "type":"hook_additional_context",
                    "hookName":"prompt.submit",
                    "hookEvent":"UserPromptSubmit",
                    "content":["plugin context"]
                }),
            ),
            hook_attachment_row(
                session,
                ignored_id,
                serde_json::json!({
                    "type":"hook_error_during_execution",
                    "hookName":"PostToolUse",
                    "hookEvent":"PostToolUse",
                    "message":"record only"
                }),
            ),
        ];
        let descriptors = mod_attachment_descriptors_from_messages(&rows);
        assert_eq!(descriptors.len(), 1);
        assert_eq!(
            descriptors.get(&MessageId::from_uuid(plugin_id)),
            Some(&(
                "hook_additional_context".into(),
                serde_json::json!({"kind":"plugin","event":"prompt.submit"})
            ))
        );
    }

    #[tokio::test]
    async fn restored_hook_attachment_keeps_origin_and_can_be_omitted_from_model_copy() {
        use crate::test_support::{
            noop_hook_executor, MockApiClient, MockOutputStream, NoOpPermissionGate,
            StaticMemoryProvider,
        };

        let session_id = Uuid::new_v4();
        let attachment_id = Uuid::new_v4();
        let rows = vec![hook_attachment_row(
            session_id,
            attachment_id,
            serde_json::json!({
                "type":"hook_additional_context",
                "hookName":"SessionStart",
                "hookEvent":"SessionStart",
                "content":["RESTORED SECRET"]
            }),
        )];
        let state = state_from_messages(session_id, &rows);
        assert_eq!(state.history.len(), 1);
        assert_eq!(state.history[0].id(), MessageId::from_uuid(attachment_id));
        let descriptors = mod_attachment_descriptors_from_messages(&rows);
        assert_eq!(
            descriptors.get(&MessageId::from_uuid(attachment_id)),
            Some(&(
                "hook_additional_context".into(),
                serde_json::json!({"kind":"hook","event":"SessionStart"})
            ))
        );

        let dir = tempfile::tempdir().unwrap();
        let module = dir.path().join("omit-restored.js");
        std::fs::write(
            &module,
            r#"export function register(on) {
              on('prompt.attachment', { type: 'hook_additional_context' }, ($, e, next) =>
                e.origin.kind === 'hook' && e.origin.event === 'SessionStart'
                  ? { text: null } : next(e));
            }"#,
        )
        .unwrap();
        let host = hooks::mods::ModHost::start(None).await.unwrap();
        host.load(
            "omit-restored",
            dir.path(),
            &module,
            lingxi_core::types::utf16_json::Utf16JsonProjection::from_serde_value(
                &serde_json::json!({}),
            )
            .expect("generated Mod options are representable"),
        )
        .await
        .unwrap();
        let mut registry = hooks::HookRegistry::new();
        registry.set_mod_host(host);
        let orch = ConversationOrchestrator::new(
            OrchestratorConfig::default(),
            Arc::new(MockApiClient::new(vec![])),
            Arc::new(ToolRegistry::new()),
            noop_hook_executor(),
            Arc::new(NoOpPermissionGate),
            Arc::new(MockOutputStream::new()),
            Arc::new(StaticMemoryProvider::empty()),
            dir.path().to_path_buf(),
        )
        .with_hook_registry(Arc::new(tokio::sync::RwLock::new(registry)));
        *orch.session.lock().await = state;
        orch.restore_resume_prompt_metadata(&rows).await;
        let is_regular_user_prompt = orch.regular_user_prompt_for_model_step().await;
        let prepared = orch
            .prepare_turn_step(
                crate::conversation::ModelCallPath::Batched,
                None,
                true,
                is_regular_user_prompt,
                None,
            )
            .await
            .unwrap();
        assert!(prepared
            .snapshot
            .iter()
            .all(|message| !message.text_content().contains("RESTORED SECRET")));
        assert!(orch
            .session
            .lock()
            .await
            .history
            .iter()
            .any(|message| message.text_content().contains("RESTORED SECRET")));
    }

    fn user_row(session: &str, content: Value, flags: &[(&str, bool)]) -> JsonlMessage {
        let mut row = serde_json::json!({
            "type": "user",
            "uuid": uuid::Uuid::new_v4().to_string(),
            "parentUuid": null,
            "sessionId": session,
            "message": { "role": "user", "content": content },
        });
        for (name, value) in flags {
            row[*name] = Value::Bool(*value);
        }
        serde_json::from_value(row).unwrap()
    }

    #[test]
    fn full_jsonl_resume_counts_real_prompts_without_virtual_or_summary_rows() {
        let id = uuid::Uuid::new_v4();
        let session = id.to_string();
        let text = |value: &str| serde_json::json!([{ "type": "text", "text": value }]);
        let rows = vec![
            user_row(&session, text("first"), &[]),
            user_row(&session, text("virtual"), &[("isVirtual", true)]),
            user_row(
                &session,
                serde_json::json!([{ "type": "tool_result", "tool_use_id": "toolu_1", "content": "ok", "is_error": false }]),
                &[],
            ),
            user_row(
                &session,
                text("summary"),
                &[
                    ("isCompactSummary", true),
                    ("isVisibleInTranscriptOnly", true),
                ],
            ),
            user_row(&session, text("second"), &[]),
        ];
        let mut state = state_from_messages(id, &rows);
        assert_eq!(state.real_user_turns(), 2);
        assert_eq!(state.virtual_user_messages.len(), 1);
        let summary = state.history[3].clone();
        let second = state.history[4].clone();
        state.replace_model_context_history(vec![summary, second]);
        assert_eq!(state.real_user_turns(), 2);
    }
}

/// Result of [`replay_session_state`]: the rebuilt session, the UUID of the
/// last replayed message (`None` only if zero messages were replayed — i.e.
/// the loader returned an empty `Vec`, which is structurally rejected
/// upstream but kept as `Option` for type safety), and the raw replayed
/// messages (callers may want to inspect them, e.g. interop tests).
#[derive(Debug)]
pub struct ReplayedSession {
    /// Actual transcript selected by cross-worktree/alias discovery.
    pub transcript_path: PathBuf,
    /// Existing workspace recorded by the transcript; missing directories do
    /// not force a resumed session away from the caller's current directory.
    pub working_directory: Option<PathBuf>,
    /// Latest durable active-worktree record (JSON null means no worktree).
    pub worktree_session: Option<Value>,
    /// Latest metadata records captured from the same source read as history.
    pub transcript_metadata: Vec<Utf16JsonProjection>,
    /// Replayed session state with `history` populated from the JSONL.
    pub state: SessionState,
    /// Main-thread display history from the latest compact boundary onward.
    /// Earlier history is loaded by the host on demand. Persistent App Chat
    /// checkpoints retain their exact full projection for checkpoint identity.
    pub display_history: Vec<ConversationMessage>,
    /// Persisted timestamps for the complete display history, keyed by row UUID.
    pub display_timestamps: std::collections::HashMap<String, i64>,
    /// UUID of the last replayed message — used to seed the orchestrator's
    /// `last_jsonl_uuid` so the next append chains via `parent_uuid`.
    pub last_message_uuid: Option<Uuid>,
    /// Raw replayed messages (file-order), for callers that need them.
    pub messages: Vec<JsonlMessage>,
    /// Runtime-only state reconstructed from transcript envelope metadata.
    /// This is not representable in `SessionState.history`, but must survive a
    /// cold resume for effort and compaction behavior to remain continuous.
    pub runtime_metadata: ResumeRuntimeMetadata,
    /// The [`CLIENT_STATE_TOOLS`] results in [`Self::display_history`], keyed by
    /// `tool_use_id` — see [`client_state_tool_results_from_messages`]. A host
    /// lowering that transcript passes this to
    /// `client::adapter::lowering::lower_transcript_with_tool_results` so a
    /// replayed subagent card still knows which call created it, and a replayed
    /// plan card still has its document and its approval.
    pub client_state_tool_results:
        std::collections::HashMap<String, lingxi_core::types::utf16_json::Utf16JsonProjection>,
}

impl ReplayedSession {
    /// Project the JSONL-only state into the leaf trait used by bridge/mobile
    /// hot-resume. Keeping this conversion beside replay prevents individual
    /// hosts from restoring only a subset of compaction state.
    #[must_use]
    pub fn handle_runtime_snapshot(&self) -> lingxi_core::host::ResumeRuntimeSnapshot {
        let tracking = &self.runtime_metadata.compaction_tracking;
        // Only present a model in the snapshot when a REAL assistant model row
        // was recovered from the transcript (same filter the replay uses:
        // non-empty, not a `<synthetic>`-style placeholder). Otherwise emit an
        // EMPTY model so the hot-resume consumer's `!model.is_empty()` guard
        // keeps the live session model instead of adopting the `DEFAULT_MODEL`
        // seed that `build_state_from_jsonl` left behind.
        let model_recovered = self.messages.iter().any(|m| {
            carries_human_turn_settings(m)
                && m.message
                    .string_at("/model")
                    .is_some_and(|s| !s.is_empty() && !(s.starts_with('<') && s.ends_with('>')))
        });
        lingxi_core::host::ResumeRuntimeSnapshot {
            lifetime_guard: None,
            pending_transient_reminder_authority: None,
            transcript_path: Some(self.transcript_path.clone()),
            transcript_source: None,
            working_directory: self.working_directory.clone(),
            worktree_session: self.worktree_session.clone(),
            transcript_metadata: Some(self.transcript_metadata.clone()),
            api_error_message_ids: prompt_suggestion_api_error_ids(&self.messages),
            current_usage: self.runtime_metadata.current_usage,
            main_loop_latest_assistant_usage: self
                .runtime_metadata
                .main_loop_latest_assistant_usage
                .clone(),
            plan_mode: self.state.plan_mode,
            plan_mode_exit_pending: self.state.plan_mode_exit_pending,
            plan_slug: self.runtime_metadata.plan_slug.clone(),
            user_model_setting: None,
            user_model_setting_provenance: None,
            user_model_setting_source: None,
            model: if model_recovered {
                self.state.model.clone()
            } else {
                String::new()
            },
            model_profile: self.state.model_profile.clone(),
            effort: self.runtime_metadata.effort.clone(),
            reasoning_selection: self.runtime_metadata.reasoning_selection.clone(),
            main_thread_agent_type: self.runtime_metadata.main_thread_agent_type.clone(),
            main_thread_agent_definition: self
                .runtime_metadata
                .main_thread_agent_definition
                .clone(),
            transcript_only_message_ids: self
                .state
                .transcript_only_messages
                .iter()
                .copied()
                .collect(),
            compact_summary_message_ids: self
                .state
                .compact_summary_messages
                .iter()
                .copied()
                .collect(),
            virtual_user_message_ids: self.state.virtual_user_messages.iter().copied().collect(),
            thinking_signature_stripped: self.state.thinking_signature_stripped,
            thinking_stripped_messages: self.state.thinking_stripped_messages.clone(),
            compacted_user_turns: self.state.compacted_user_turns,
            model_context_excluded_message_ids: self
                .state
                .model_context_excluded_messages
                .iter()
                .copied()
                .collect(),
            loaded_tool_names: session::jsonl::discovered_tool_names(&self.messages),
            post_compact_skill_attachments: post_compact_skill_attachments_from_messages(
                &self.messages,
            )
            .into_iter()
            .collect(),
            model_reminder_attachments: {
                let mut attachments = model_reminder_attachments_from_messages(&self.messages);
                attachments.extend(
                    self.runtime_metadata
                        .historical_read_fence_attachments
                        .iter()
                        .cloned(),
                );
                attachments.into_iter().collect()
            },
            native_request_history: self.state.native_request_history.clone(),
            cumulative_dropped_tokens: self.runtime_metadata.cumulative_dropped_tokens,
            compacted: tracking.compacted,
            turn_counter: tracking.turn_counter,
            turn_id: tracking.turn_id.clone(),
            consecutive_failures: tracking.consecutive_failures,
            consecutive_rapid_refills: tracking.consecutive_rapid_refills,
            deferred_tools: self.runtime_metadata.deferred_tools.clone(),
            prompt_snapshot: self.runtime_metadata.prompt_snapshot.clone(),
            prompt_snapshot_epoch: self.runtime_metadata.prompt_snapshot_epoch,
            context_rendering_hint: self.runtime_metadata.context_rendering_hint,
        }
    }
}

fn prompt_suggestion_api_error_ids(messages: &[JsonlMessage]) -> Vec<MessageId> {
    messages
        .iter()
        .filter(|row| {
            row.message_type == "assistant"
                && row
                    .extra
                    .at_pointer("/isApiErrorMessage")
                    .and_then(JsonValueView::as_bool)
                    == Some(true)
        })
        .filter_map(|row| {
            row.message
                .string_units("/id")
                .and_then(|units| String::from_utf16(&units).ok())
                .and_then(|id| Uuid::parse_str(&id).ok())
                .or_else(|| Uuid::parse_str(&row.uuid).ok())
        })
        .map(MessageId::from_uuid)
        .collect()
}

/// Runtime state recoverable from a persisted JSONL transcript.
#[derive(Debug, Clone)]
pub struct ResumeRuntimeMetadata {
    /// Latest non-sentinel achievement from the full routed capture, including
    /// off-chain rows. Chain-only projections do not populate this field.
    pub last_achieved_goal: Option<lingxi_core::host::GoalStatusAttachment>,
    /// Latest real assistant usage, never cumulative session billing.
    pub current_usage: Option<lingxi_core::host::CurrentUsageSnapshot>,
    /// Native Mge threshold usage paired with the exact latest assistant row.
    pub main_loop_latest_assistant_usage: Option<lingxi_core::host::MainLoopAssistantUsageSnapshot>,
    /// Last valid main-thread plan filename stem recorded in the transcript.
    pub plan_slug: Option<String>,
    /// Last real assistant response's top-level `effort` value.
    pub effort: Option<String>,
    /// Structured reasoning selection persisted by newer runtimes.
    pub reasoning_selection: Option<lingxi_core::host::ReasoningSelection>,
    /// Persisted main-thread agent name, when the session selected one.
    pub main_thread_agent_type: Option<String>,
    /// Integrity-checked immutable resolved agent definition, when available.
    pub main_thread_agent_definition: Option<serde_json::Value>,
    /// Latest compact boundary's `cumulativeDroppedTokens` value.
    pub cumulative_dropped_tokens: u64,
    /// Reconstructed rapid-refill/autocompact tracking state.
    pub compaction_tracking: compaction::AutoCompactTrackingState,
    /// Deferred hook tools that were persisted but never produced a result.
    pub deferred_tools: Vec<lingxi_core::host::DeferredToolReplay>,
    /// Last valid static prompt snapshot recovered from the transcript.
    pub prompt_snapshot: Option<lingxi_core::host::PromptSnapshot>,
    /// Admitted epoch for the recovered static prefix and routing hint.
    pub prompt_snapshot_epoch: Option<u64>,
    /// Hint from the latest raw prompt_snapshot, with no older-row fallback.
    pub context_rendering_hint: Option<lingxi_core::host::instructions::InstructionRendering>,
    /// Explicit clipping provenance on the selected lineage before compact
    /// boundaries. This is kept outside model history and ordinary file reads.
    pub historical_read_fence_attachments: Vec<(MessageId, Utf16JsonProjection)>,
}

/// Load + replay a session by UUID. Emits a single [`RESUMED`]
/// (`tengu_session_resumed`) after a successful replay — matching claude's
/// single resume event (the started/completed pair is not in the binary).
///
/// Errors: any [`LoaderError`] from `load_session` is wrapped in
/// [`ResumeError::Loader`].
pub async fn replay_session_state(
    lingxi_home: &Path,
    cwd: &str,
    session_id: Uuid,
    fs: Arc<dyn FileSystem>,
) -> Result<ReplayedSession, ResumeError> {
    // One routed read yields the resumable chain, every entry, and the agent
    // state, each exactly as its own loader derives it from that file.
    let (transcript_path, source, loaded) =
        session::jsonl::load_routed_session_with_source(lingxi_home, cwd, session_id, fs).await?;
    replay_captured_session(transcript_path, source, loaded, session_id)
}

/// Replay the exact transcript selected by a resume catalog row. This never
/// resolves the UUID again, so a newer sibling copy cannot replace the chosen
/// source. History, cwd and metadata all come from one captured source read.
pub async fn replay_session_state_from_path(
    path: &Path,
    session_id: Uuid,
    fs: Arc<dyn FileSystem>,
) -> Result<ReplayedSession, ResumeError> {
    let (transcript_path, source, loaded) =
        session::jsonl::load_routed_session_from_path_with_source(path, session_id, fs).await?;
    replay_captured_session(transcript_path, source, loaded, session_id)
}

/// Replay the complete display and model state from one captured transcript.
/// The host must already have validated the selected path and session identity
/// and captured `source` and `loaded` from the same claimed source revision.
/// This function performs no filesystem reads.
pub fn replay_captured_session(
    transcript_path: PathBuf,
    source: String,
    loaded: LoadedTranscript,
    session_id: Uuid,
) -> Result<ReplayedSession, ResumeError> {
    replay_captured_session_inner(transcript_path, &source, &loaded, session_id, false, true)
}

/// Replay an already-routed immutable transcript without cloning its full
/// parsed entry stream. The caller must validate that `source` and `loaded`
/// describe the same selected path, session and claimed source revision.
/// This function performs no filesystem reads.
pub fn replay_prepared_session(
    transcript_path: PathBuf,
    source: &str,
    loaded: &LoadedTranscript,
    session_id: Uuid,
) -> Result<ReplayedSession, ResumeError> {
    replay_captured_session_inner(transcript_path, source, loaded, session_id, false, true)
}

/// Project the complete display and model checkpoint from an already-routed
/// immutable source without recording a session-resume event or executing
/// deferred tools. Source identity requirements match [`replay_prepared_session`].
/// This function performs no filesystem reads.
pub fn project_transcript_checkpoint(
    transcript_path: PathBuf,
    source: &str,
    loaded: &LoadedTranscript,
    session_id: Uuid,
) -> Result<ReplayedSession, ResumeError> {
    replay_captured_session_inner(transcript_path, source, loaded, session_id, false, false)
}

/// App Chat checkpoints replay exact source units in both canonical and display
/// history. Native Chat/Code keeps its measured assistant replacement boundary.
pub(crate) fn replay_persistent_app_chat_session(
    transcript_path: PathBuf,
    source: String,
    loaded: LoadedTranscript,
    session_id: Uuid,
) -> Result<ReplayedSession, ResumeError> {
    replay_captured_session_inner(transcript_path, &source, &loaded, session_id, true, true)
}

fn replay_captured_session_inner(
    transcript_path: PathBuf,
    source: &str,
    loaded: &LoadedTranscript,
    session_id: Uuid,
    persistent_app_chat: bool,
    emit_resumed: bool,
) -> Result<ReplayedSession, ResumeError> {
    let sid_str = session_id.to_string();
    let (messages, _) = session::jsonl::build_conversation_chain(loaded, &sid_str);
    if messages.is_empty()
        && !(session::jsonl::validated_empty_draft_cwd(source, &sid_str).is_some()
            && manual_plan_mode_after(source, session_id, None).is_some())
    {
        return Err(session::jsonl::LoaderError::EmptyDirectory.into());
    }
    let (agent_type, agent_definition) =
        session::jsonl::loader::agent_resume_state_from_loaded(loaded, &sid_str);
    let working_directory =
        session::jsonl::loader::transcript_workspace_path(&transcript_path, loaded)
            .map(PathBuf::from)
            .filter(|path| path.is_dir());
    let worktree_session = loaded.worktree_states.get(&sid_str).cloned();
    let mut transcript_metadata = JsonlWriter::capture_session_metadata_source(source, &sid_str);
    transcript_metadata.extend(
        crate::conversation::date_context_impl::metadata_from_source(
            source,
            SessionId::from_uuid(session_id),
        ),
    );
    let transcript_entries = &loaded.messages_in_order;
    let lineage_ids = messages
        .iter()
        .map(|row| row.uuid.as_str())
        .collect::<HashSet<_>>();
    let owns = |row: &JsonlMessage| {
        Uuid::parse_str(
            row.session_id
                .strip_prefix("sess:")
                .unwrap_or(&row.session_id),
        )
        .ok()
            == Some(session_id)
    };
    let (mut state, last_uuid, mut runtime_metadata) = build_state_from_jsonl_with_text_projection(
        session_id,
        &messages,
        !persistent_app_chat,
        source,
    );
    runtime_metadata.last_achieved_goal =
        crate::conversation::LastAchievedGoal::from_entries(&sid_str, transcript_entries);
    // Rebuilding pre-compact display rows is independent of restoring model
    // context and durable metadata. Keep those rows on disk until requested.
    let display_start = if persistent_app_chat {
        0
    } else {
        transcript_entries
            .iter()
            .rposition(|row| {
                !row.is_sidechain
                    && lineage_ids.contains(row.uuid.as_str())
                    && is_compact_boundary(row)
            })
            .unwrap_or(0)
    };
    let display_entries = transcript_entries[display_start..]
        .iter()
        .filter(|message| {
            !message.is_sidechain && (owns(message) || lineage_ids.contains(message.uuid.as_str()))
        })
        .collect::<Vec<_>>();
    runtime_metadata.historical_read_fence_attachments = historical_read_fence_attachments(
        transcript_entries,
        messages
            .iter()
            .map(|message| message.uuid.clone())
            .collect(),
    );
    let display_history = replay_message_rows(
        session_id,
        display_entries.iter().copied(),
        !persistent_app_chat,
    )
    .0
    .history;
    runtime_metadata.main_thread_agent_type = agent_type;
    runtime_metadata.main_thread_agent_definition = agent_definition;
    // Off-chain hook attachments are intentional, but only the selected
    // foreground owner may contribute pending work or resolve its tool IDs.
    runtime_metadata.deferred_tools =
        deferred_tool_replays_for_session(transcript_entries, session_id);
    // `load_session` returns only the resumable chain; prompt snapshots are
    // generic attachments and may be off-chain when a transcript ended before
    // the assistant response. Recover from the full routed entry stream.
    let profile_epoch = JsonlWriter::fixed_session_profile_from_source(source, &sid_str)
        .map_err(ResumeError::Profile)?
        .instruction_epoch;
    let (snapshot, rendering) = prompt_state_from_validated_source(source, session_id);
    if persistent_app_chat {
        // The live owner applies this same epoch projection when it resumes.
        // Keep canonical history intact while every App Chat replay consumer
        // observes the same model-visible context.
        let obsolete = state
            .history
            .iter()
            .filter_map(|message| {
                crate::conversation::obsolete_skill_activation(message, profile_epoch)
            })
            .collect::<Vec<_>>();
        state.model_context_excluded_messages.extend(obsolete);
    }
    runtime_metadata.prompt_snapshot = snapshot;
    runtime_metadata.prompt_snapshot_epoch = Some(profile_epoch);
    runtime_metadata.context_rendering_hint = rendering;
    // claude emits a SINGLE `tengu_session_resumed` on resume (no started/
    // completed pair — those names have 0 hits in the 2.1.195 binary).
    if emit_resumed {
        tracing::info!(
            event = RESUMED,
            session_id = %sid_str,
            message_count = messages.len() as u64,
        );
    }
    // A displayed result may answer a call before the compact boundary. Keep
    // only the visible results, but resolve their tool identity in the owner's
    // full source so structured client state survives that display cut.
    let visible_results = display_entries
        .iter()
        .copied()
        .flat_map(tool_result_ids)
        .collect::<HashSet<_>>();
    let client_state_tool_results = client_state_tool_results_from_rows(
        transcript_entries.iter().filter(|row| {
            !row.is_sidechain && (owns(row) || lineage_ids.contains(row.uuid.as_str()))
        }),
        Some(&visible_results),
    );
    Ok(ReplayedSession {
        transcript_path,
        working_directory,
        worktree_session,
        transcript_metadata,
        state,
        display_timestamps: display_entries
            .iter()
            .filter_map(|row| {
                row.timestamp
                    .parse::<jiff::Timestamp>()
                    .ok()
                    .map(|at| (row.uuid.clone(), at.as_millisecond()))
            })
            .collect(),
        display_history,
        last_message_uuid: last_uuid,
        messages,
        runtime_metadata,
        client_state_tool_results,
    })
}

/// Rebuild a replayed [`SessionState`] from transcript messages ALREADY loaded
/// from disk (`session::jsonl::load_session` → `Vec<JsonlMessage>`).
///
/// (M5-13) The CLI's `--resume <uuid>` mount loads the transcript once (for the
/// existence check + the TUI scrollback seed) and must NOT re-read it to seed the
/// engine session: a second `load_session` is both wasteful and a TOCTOU window
/// against a concurrent delete. This thin public wrapper exposes the SAME
/// per-line mapping [`replay_session_state`] uses ([`build_state_from_jsonl`]) so
/// the caller seeds the orchestrator's session directly from the in-hand
/// messages. Returns only the [`SessionState`] (callers seeding an already-built
/// orchestrator through its public `session()` accessor cannot set the
/// `pub(crate)` `last_jsonl_uuid` chain pointer anyway; the desktop/CLI build
/// wires no JSONL writer, so that pointer is inert on this path).
#[must_use]
pub fn state_from_messages(session_id: Uuid, messages: &[JsonlMessage]) -> SessionState {
    build_state_from_jsonl(session_id, messages).0
}

/// Restore a selected message chain together with its non-message workflow
/// controls. Both arguments must come from the same immutable capture.
#[must_use]
pub fn state_from_messages_with_source(
    session_id: Uuid,
    messages: &[JsonlMessage],
    source: &str,
) -> SessionState {
    build_state_from_jsonl_with_text_projection(session_id, messages, true, source).0
}

/// Recover the runtime-only resume metadata without rebuilding the session
/// history. CLI remount paths use this before constructing a replacement
/// runtime so the saved effort can seed the provider adapter.
#[must_use]
pub fn runtime_metadata_from_messages(messages: &[JsonlMessage]) -> ResumeRuntimeMetadata {
    resume_runtime_metadata(messages)
}

/// Recover exact post-compact skill attachment bodies from version-tolerant
/// JSONL envelope metadata. The contents are intentionally opaque: Markdown
/// may contain any renderer separator, so resume must never reverse-parse the
/// model-visible message body.
#[must_use]
pub fn post_compact_skill_attachments_from_messages(
    messages: &[JsonlMessage],
) -> std::collections::HashMap<MessageId, Vec<lingxi_core::types::utf16_json::Utf16JsonProjection>>
{
    messages
        .iter()
        .filter_map(|message| {
            let uuid = Uuid::parse_str(&message.uuid).ok()?;
            let count = message.extra.array_len("/invokedSkillContents")?;
            let mut contents = Vec::with_capacity(count);
            for index in 0..count {
                let content = message
                    .extra
                    .subprojection(&format!("/invokedSkillContents/{index}"))
                    .ok()?;
                content.string_units("")?;
                contents.push(content);
            }
            (!contents.is_empty()).then_some((MessageId::from_uuid(uuid), contents))
        })
        .collect()
}

/// Recover the last valid carved-slate prompt snapshot from generic JSONL
/// attachment rows. Invalid or incomplete rows are ignored so a damaged tail
/// falls back to live prompt/tool assembly; a later valid row still wins.
#[must_use]
pub fn prompt_snapshot_from_messages(
    messages: &[JsonlMessage],
) -> Option<lingxi_core::host::PromptSnapshot> {
    messages.iter().rev().find_map(|message| {
        if message.message_type != "attachment" {
            return None;
        }
        let attachment = message.attachment_projection.as_ref()?;
        if attachment.string_at("/type") != Some("prompt_snapshot") {
            return None;
        }
        let prompt = attachment.at_pointer("/systemPrompt")?;
        let prompt_len = prompt.array_len()?;
        let mut system_prompt = Vec::with_capacity(prompt_len);
        let mut system_prompt_utf16 = Vec::with_capacity(prompt_len);
        for index in 0..prompt_len {
            let member = prompt.get_index(index)?;
            let display = member.as_str()?.to_owned();
            let units = member.code_units()?.to_vec();
            system_prompt.push(display);
            system_prompt_utf16.push(String::from_utf16(&units).is_err().then_some(units));
        }
        let tools =
            projection_value::<Vec<lingxi_core::host::PromptToolDescription>>(attachment, "/tools")
                .unwrap_or_default();
        let context_rendering = projection_value::<
            lingxi_core::host::instructions::InstructionRendering,
        >(attachment, "/contextRendering");
        let snapshot = lingxi_core::host::PromptSnapshot {
            prompt_policy: projection_value::<
                lingxi_core::host::prompt_policy::PromptPolicyMetadata,
            >(attachment, "/promptPolicy"),
            append_system_prompt: attachment
                .subprojection("/appendSystemPrompt")
                .ok()
                .filter(|source| source.string_units("").is_some()),
            system_prompt,
            system_prompt_utf16,
            tools,
            context_rendering,
        };
        (!snapshot.system_prompt.is_empty()
            && snapshot.tools.iter().all(|tool| !tool.name.is_empty()))
        .then_some(snapshot)
    })
}

pub fn context_rendering_hint_from_messages(
    messages: &[JsonlMessage],
) -> Option<lingxi_core::host::instructions::InstructionRendering> {
    let attachments = messages
        .iter()
        .filter(|message| message.message_type == "attachment")
        .filter_map(|message| message.attachment_projection.clone())
        .collect::<Vec<_>>();
    lingxi_core::host::instruction_announcements::latest_snapshot_context_rendering(&attachments)
}

/// Recover prompt attachments when the captured session's fixed profile matches
/// the expected instruction epoch.
#[must_use]
pub fn prompt_state_for_epoch_from_source(
    source: &str,
    session_id: &str,
    expected_epoch: u64,
) -> (
    Option<lingxi_core::host::PromptSnapshot>,
    Option<lingxi_core::host::instructions::InstructionRendering>,
) {
    let Ok(target_id) = Uuid::parse_str(session_id) else {
        return (None, None);
    };
    if !JsonlWriter::fixed_session_profile_from_source(source, session_id)
        .is_ok_and(|profile| profile.instruction_epoch == expected_epoch)
    {
        return (None, None);
    }
    prompt_state_from_validated_source(source, target_id)
}

fn prompt_state_from_validated_source(
    source: &str,
    target_id: Uuid,
) -> (
    Option<lingxi_core::host::PromptSnapshot>,
    Option<lingxi_core::host::instructions::InstructionRendering>,
) {
    let mut matching = String::new();
    for line in source.lines() {
        if !session::jsonl::reader::may_contain_record_kind(line, &["prompt_snapshot"]) {
            continue;
        }
        let Ok(row) = Utf16JsonProjection::parse(line) else {
            continue;
        };
        if !row
            .string_at("/sessionId")
            .and_then(|value| Uuid::parse_str(value).ok())
            .is_some_and(|value| value == target_id)
        {
            continue;
        }
        if let Some("attachment") = row.string_at("/type") {
            // A fork copies source attachments for audit, but its new
            // instruction epoch must assemble a fresh prompt. Branch
            // records carry their source in `forkedFrom`.
            if row.string_at("/attachment/type") == Some("prompt_snapshot")
                && row.string_at("/forkedFrom/sessionId").is_none()
            {
                matching.push_str(line);
                matching.push('\n');
            }
        }
    }
    let entries = session::jsonl::route_lines(&matching).messages_in_order;
    (
        prompt_snapshot_from_messages(&entries),
        context_rendering_hint_from_messages(&entries),
    )
}

fn projection_value<T: DeserializeOwned>(
    projection: &lingxi_core::types::utf16_json::Utf16JsonProjection,
    pointer: &str,
) -> Option<T> {
    let value = projection.subprojection(pointer).ok()?;
    serde_json::from_str(&value.to_json_string().ok()?).ok()
}

fn projection_u64(
    projection: &lingxi_core::types::utf16_json::Utf16JsonProjection,
    pointer: &str,
) -> Option<u64> {
    let value = projection
        .subprojection(pointer)
        .ok()?
        .to_json_string()
        .ok()?;
    serde_json::from_str(&value).ok()
}

fn attachment_projection(
    message: &JsonlMessage,
) -> Option<&lingxi_core::types::utf16_json::Utf16JsonProjection> {
    (message.message_type == "attachment")
        .then_some(message.attachment_projection.as_ref())
        .flatten()
}

/// An in-progress run of consecutive per-block "assistant" JSONL rows that
/// share one originating turn (see [`flush_pending_assistant`]).
struct PendingAssistant {
    per_turn_effort: Option<Utf16JsonProjection>,
    /// Grouping key: the inner `message.id` shared by every row of the
    /// turn (or, for legacy/malformed rows with no inner id, that row's own
    /// top-level `uuid` — which degrades to "one row, one group", matching
    /// pre-grouping behavior).
    inner_key: String,
    hook_grouping: (bool, bool),
    /// The turn's logical id, restored from `inner_key` when it parses as a
    /// UUID (the common case); falls back to the first row's own uuid.
    message_id: Uuid,
    content: Vec<ContentBlock>,
    stop_reason: Option<String>,
    resumable: Option<lingxi_core::types::utf16_json::Utf16JsonProjection>,
    model_context_excluded: bool,
}

/// Flush an accumulated per-block assistant run into `state.history` as ONE
/// merged [`ConversationMessage::Assistant`].
///
/// Write-side, one assistant turn `[reasoning, tool_use A, tool_use B]` is
/// persisted as three single-block "assistant" JSONL rows sharing one inner
/// `message.id` (`ConversationOrchestrator::persist_assistant_per_block`).
/// Without this merge, [`build_state_from_jsonl`] would push three SEPARATE
/// single-block `ConversationMessage::Assistant` turns on resume — which
/// then encode as three separate provider-wire messages instead of one. For
/// DeepSeek's thinking mode that splits a turn's `reasoning_content` off
/// from the `tool_calls` message it belongs to, and the provider 400s with
/// "The reasoning_content in the thinking mode must be passed back to the
/// API." Restoring the single-turn shape here fixes it at the source
/// instead of papering over it in the OpenAI-chat encoder.
fn flush_pending_assistant(state: &mut SessionState, pending: Option<PendingAssistant>) {
    if let Some(pending) = pending {
        let message_id = MessageId::from_uuid(pending.message_id);
        if pending.hook_grouping != (false, false) {
            state
                .hook_message_grouping
                .insert(message_id, pending.hook_grouping);
        }
        if pending.model_context_excluded {
            state.model_context_excluded_messages.insert(message_id);
        }
        state.history.push(ConversationMessage::Assistant {
            per_turn_effort: pending.per_turn_effort,
            id: message_id,
            content: pending.content,
            stop_reason: pending.stop_reason,
            resumable: pending.resumable,
        });
    }
}

fn assistant_effort(message: &JsonlMessage) -> Option<Utf16JsonProjection> {
    if message
        .extra
        .at_pointer("/isApiErrorMessage")
        .and_then(JsonValueView::as_bool)
        == Some(true)
    {
        return None;
    }
    let pointer = if message.extra.contains_property("perTurnEffort") {
        "/perTurnEffort"
    } else if message.extra.contains_property("effort") {
        "/effort"
    } else {
        return None;
    };
    let value = message.extra.subprojection(pointer).ok()?;
    value.string_units("").map(|_| value)
}

/// Convert the replayed JSONL into a fresh [`SessionState`] + the UUID of
/// the tail message. `type: "user" | "assistant"` lines are appended to
/// `history`; compact-boundary system lines are rebuilt as typed protocol
/// messages, while other system / sidechain / agent-internal entries are
/// reconstructed from settings + memory and are not replayed.
fn build_state_from_jsonl(
    session_id: Uuid,
    messages: &[JsonlMessage],
) -> (SessionState, Option<Uuid>, ResumeRuntimeMetadata) {
    build_state_from_jsonl_with_text_projection(session_id, messages, true, "")
}

fn build_state_from_jsonl_with_text_projection(
    session_id: Uuid,
    messages: &[JsonlMessage],
    project_assistant_text: bool,
    source: &str,
) -> (SessionState, Option<Uuid>, ResumeRuntimeMetadata) {
    let (mut state, last_uuid) = replay_message_rows(session_id, messages, project_assistant_text);
    state.native_request_history = native_request_history_from_messages(messages);
    todo_state::restore(&mut state);
    restore_thinking_stripped_ranges(&mut state, messages);
    let runtime_metadata = resume_runtime_metadata(messages);
    let event = latest_plan_event(messages);
    let manual = manual_plan_mode_after(source, session_id, event.map(|(row, _)| row));
    let was_planning = event.is_some_and(|(_, active)| active);
    state.plan_mode = manual.unwrap_or(was_planning);
    // No reminder is needed for an untouched draft or after a later turn
    // already consumed the manual exit. Startup hooks do not consume it.
    if was_planning && manual == Some(false) {
        let last_turn = messages.iter().rev().find(|row| {
            !row.is_sidechain && matches!(row.message_type.as_str(), "user" | "assistant")
        });
        state.plan_mode_exit_pending =
            manual_plan_mode_after(source, session_id, last_turn) == Some(false);
        state.plan_mode_exited = state.plan_mode_exit_pending;
    }
    (state, last_uuid, runtime_metadata)
}

/// Mounting or clearing a session is not a workflow transition. Invalidate
/// outgoing approvals and never deliver that session's reminders to the new one.
pub(crate) fn adopt_plan_mode(state: &mut SessionState, active: bool, exit_pending: bool) {
    state.plan_mode_generation = state.plan_mode_generation.wrapping_add(1);
    state.plan_mode = active;
    state.plan_reminder_shown = false;
    state.plan_mode_exited = !active && exit_pending;
    state.plan_mode_exit_pending = !active && exit_pending;
}

// The streaming writer can finish a fast tool while its assistant's final
// Responses phase block is still in flight. The physical append order is
// call -> result -> phase. Only rejoin the phase to the original assistant
// for an unambiguous pair. Do not reorder journal rows or the append cursor.
fn rejoin_responses_phase(
    state: &mut SessionState,
    previous: (Option<&JsonlMessage>, Option<&JsonlMessage>),
    phase: &JsonlMessage,
    blocks: &mut Vec<ContentBlock>,
) -> bool {
    let [ContentBlock::ProviderContent { protocol, value }] = blocks.as_slice() else {
        return false;
    };
    if protocol != "open_ai_responses"
        || value.string_at("/type") != Some("responses_message_phase")
        || value.string_at("/phase") != Some("commentary")
    {
        return false;
    }
    let (Some(call), Some(result)) = previous else {
        return false;
    };
    let Some(id) = call
        .message
        .string_at("/content/0/id")
        .filter(|id| !id.is_empty())
    else {
        return false;
    };
    if call.message_type != "assistant"
        || result.message_type != "user"
        || call.session_id != phase.session_id
        || result.session_id != phase.session_id
        || result.parent_uuid.as_deref() != Some(call.uuid.as_str())
        || phase.parent_uuid.as_deref() != Some(result.uuid.as_str())
        || result.extra.string_at("/sourceToolAssistantUUID") != Some(call.uuid.as_str())
        || call.message.array_len("/content") != Some(1)
        || call.message.string_at("/content/0/type") != Some("tool_use")
        || result.message.array_len("/content") != Some(1)
        || result.message.string_at("/content/0/type") != Some("tool_result")
        || result.message.string_at("/content/0/tool_use_id") != Some(id)
        || !call
            .message
            .string_at("/id")
            .is_some_and(|key| !key.is_empty() && Some(key) == phase.message.string_at("/id"))
        || !call
            .extra
            .string_at("/logicalMessageId")
            .is_some_and(|key| {
                !key.is_empty() && Some(key) == phase.extra.string_at("/logicalMessageId")
            })
        || [call, result, phase].iter().any(|row| {
            row.is_sidechain
                || row
                    .extra
                    .at_pointer("/isModelContextExcluded")
                    .and_then(JsonValueView::as_bool)
                    == Some(true)
        })
    {
        return false;
    }
    let [.., ConversationMessage::Assistant {
        content,
        per_turn_effort,
        stop_reason,
        resumable,
        ..
    }, ConversationMessage::User { id: result_id, .. }] = state.history.as_mut_slice()
    else {
        return false;
    };
    if Uuid::parse_str(&result.uuid).ok() != Some(result_id.as_uuid())
        || !matches!(content.last(), Some(ContentBlock::ToolUse { id: local, provider_id, .. })
            if provider_id.as_deref().unwrap_or_else(|| local.as_str()) == id)
    {
        return false;
    }
    content.append(blocks);
    if let Some(effort) = assistant_effort(phase) {
        *per_turn_effort = Some(effort);
    }
    if let Some(reason) = phase.message.string_at("/stop_reason") {
        *stop_reason = Some(reason.to_owned());
    }
    if let Ok(value) = phase.message.subprojection("/resumable") {
        *resumable = Some(value);
    }
    true
}

/// Standalone task delivery has its own turn, unlike a queued attachment
/// accompanying human input. Never infer provenance from the prompt text.
#[must_use]
pub(crate) fn is_session_task_turn(row: &JsonlMessage) -> bool {
    !row.is_sidechain
        && row.message_type == "user"
        && row.extra.string_at("/promptSource") == Some("system")
        && row
            .turn_origin_projection
            .as_ref()
            .and_then(|v| v.string_at(""))
            == Some("task_notification")
        && row.origin_projection.as_ref().is_some_and(|v| {
            v.string_at("/kind") == Some("task-notification")
                && v.string_at("/producer") == Some("session-task")
        })
        && !row.extra.contains_property("sourceToolAssistantUUID")
        && !row.extra.contains_property("isCompactSummary")
}

// A retired mode's generated directives must never regain authority on replay.
// Only unowned, single-block meta reminders can be mode directives.
fn retired_mode_directive(content: &[ContentBlock]) -> bool {
    let [ContentBlock::Text {
        text,
        citations: None,
    }] = content
    else {
        return false;
    };
    let Some(body) = text
        .strip_prefix("<system-reminder>\n")
        .and_then(|text| text.strip_suffix("\n</system-reminder>"))
    else {
        return false;
    };
    body.starts_with("Ultracode is on. ")
        || body.starts_with("Ultracode is still on. ")
        || body.starts_with("Ultracode is off. ")
        || body.starts_with("The user explicitly requested ultracode. ")
}

/// Decode history with the same grouping and text projection for canonical and display rows.
fn replay_message_rows<'a>(
    session_id: Uuid,
    messages: impl IntoIterator<Item = &'a JsonlMessage>,
    project_assistant_text: bool,
) -> (SessionState, Option<Uuid>) {
    let mut state = SessionState::empty(
        SessionId::from_uuid(session_id),
        crate::config::DEFAULT_MODEL.to_string(),
    );
    let mut last_uuid: Option<Uuid> = None;
    let mut pending_assistant: Option<PendingAssistant> = None;
    let mut previous = (None, None);
    for m in messages {
        let preceding = previous;
        previous = (previous.1, Some(m));
        let Ok(msg_uuid) = Uuid::parse_str(&m.uuid) else {
            tracing::warn!(
                message_type = %m.message_type,
                "skipping transcript row with malformed UUID"
            );
            continue;
        };
        match m.message_type.as_str() {
            "user" => {
                flush_pending_assistant(&mut state, pending_assistant.take());
                let mut content_blocks = extract_content_blocks(&m.message, true, false);
                if restore_main_handback_content(m, &mut content_blocks).is_err() {
                    tracing::warn!(uuid = %m.uuid, "skipping invalid native Peer handback row");
                    continue;
                }
                if let Err(error) = restore_exact_history_strings(m, &mut content_blocks, false) {
                    tracing::warn!(uuid = %m.uuid, %error, "skipping invalid exact user history row");
                    continue;
                }
                // Native standalone task rows store raw XML. The model receives
                // the provenance envelope, including on cold resume. Keep the
                // stored scalar and its UTF-16 units intact for transcript reads.
                let task_turn = is_session_task_turn(m);
                if task_turn && m.message.string_at("/content").is_some() {
                    let body = m.message.subprojection("/content").expect("scalar content");
                    let wire = lingxi_core::host::task_notification::wrap_task_notification(&body);
                    let envelope = Utf16JsonProjection::object(vec![("content".into(), wire)])
                        .expect("notification");
                    content_blocks = extract_content_blocks(&envelope, false, false);
                }
                // Restore the `isMeta` outer-envelope flag (claude-code persists
                // it as a top-level field; we read it back from `extra`) so a
                // resumed Stop-hook-feedback message stays meta/hidden.
                let is_meta = task_turn
                    || m.extra
                        .at_pointer("/isMeta")
                        .and_then(JsonValueView::as_bool)
                        .unwrap_or(false);
                let interrupted_by_shutdown = m
                    .extra
                    .at_pointer("/interruptedByShutdown")
                    .and_then(JsonValueView::as_bool);
                let refused_message_id = m
                    .extra
                    .subprojection("/refusedMessageId")
                    .ok()
                    .filter(|value| value.string_units("").is_some());
                if m.extra
                    .at_pointer("/isVirtual")
                    .and_then(JsonValueView::as_bool)
                    == Some(true)
                {
                    state
                        .virtual_user_messages
                        .insert(MessageId::from_uuid(msg_uuid));
                }
                let is_visible_in_transcript_only = m
                    .extra
                    .at_pointer("/isVisibleInTranscriptOnly")
                    .and_then(JsonValueView::as_bool)
                    .unwrap_or(false);
                if is_visible_in_transcript_only {
                    state
                        .transcript_only_messages
                        .insert(MessageId::from_uuid(msg_uuid));
                }
                let is_compact_summary = m
                    .extra
                    .at_pointer("/isCompactSummary")
                    .and_then(JsonValueView::as_bool)
                    .unwrap_or(false);
                if is_compact_summary {
                    state
                        .compact_summary_messages
                        .insert(MessageId::from_uuid(msg_uuid));
                }
                let is_model_context_excluded = m
                    .extra
                    .at_pointer("/isModelContextExcluded")
                    .and_then(JsonValueView::as_bool)
                    .unwrap_or(false);
                if is_model_context_excluded
                    || (is_meta
                        && !is_compact_summary
                        && m.origin_projection.is_none()
                        && m.turn_origin_projection.is_none()
                        && retired_mode_directive(&content_blocks))
                {
                    state
                        .model_context_excluded_messages
                        .insert(MessageId::from_uuid(msg_uuid));
                }
                state.history.push(ConversationMessage::User {
                    api_message_override: None,
                    id: MessageId::from_uuid(msg_uuid),
                    content: content_blocks,
                    is_meta,
                    is_compact_summary,
                    is_visible_in_transcript_only,
                    turn_companion: m.turn_companion,
                    usage_limit_note: m.usage_limit_note,
                    origin: m.origin_projection.clone(),
                    turn_origin: m.turn_origin_projection.clone(),
                    interrupted_by_shutdown,
                    refused_message_id,
                });
                last_uuid = Some(msg_uuid);
            }
            "system" if m.extra.string_at("/subtype") == Some("api_system") => {
                flush_pending_assistant(&mut state, pending_assistant.take());
                let content = extract_api_system_content_blocks(&m.message);
                let output_config = m
                    .extra
                    .subprojection("/outputConfig")
                    .ok()
                    .and_then(|value| serde_json::from_str(&value.to_json_string().ok()?).ok());
                state.history.push(ConversationMessage::api_system(
                    MessageId::from_uuid(msg_uuid),
                    lingxi_core::types::ApiSystemMessage {
                        content,
                        output_config,
                    },
                ));
                last_uuid = Some(msg_uuid);
            }
            "assistant" => {
                let mut content_blocks =
                    extract_content_blocks(&m.message, false, project_assistant_text);
                if let Err(error) =
                    restore_exact_history_strings(m, &mut content_blocks, project_assistant_text)
                {
                    tracing::warn!(uuid = %m.uuid, %error, "skipping invalid exact assistant history row");
                    continue;
                }
                // Recover the session's active model: each assistant line records
                // the model that produced it, so the LAST one is the model the
                // session was on at save time. Restoring it (over the
                // `DEFAULT_MODEL` seed) lets a resumed session continue on its
                // saved model instead of the launch default — otherwise a
                // resumed non-default session reported/showed the wrong model.
                //
                // SKIP placeholder markers like `<synthetic>` (error/system
                // messages that carry no real model): a real model id never
                // starts with `<`. Otherwise a session whose LAST assistant line
                // was a synthetic error (e.g. a request-rejection notice) would
                // resume onto model `<synthetic>` → `resolve_in` → ModelUnavailable
                // on the first turn.
                if let Some(model) = m
                    .message
                    .string_at("/model")
                    .filter(|s| !s.is_empty() && !(s.starts_with('<') && s.ends_with('>')))
                    .filter(|_| carries_human_turn_settings(m))
                {
                    state.model = model.to_string();
                }
                // Newer real-assistant rows record the provider profile beside
                // the model. Presence is significant: JSON null intentionally
                // clears a profile, while legacy rows omit the field and retain
                // the most recently reconstructed value.
                if m.extra.contains_property("modelProfile") && carries_human_turn_settings(m) {
                    state.model_profile = m
                        .extra
                        .at_pointer("/modelProfile")
                        .and_then(JsonValueView::as_str)
                        .map(str::to_owned);
                }
                // Per-block persistence (write-side) splits one assistant turn
                // into several single-block rows sharing one inner `message.id`
                // — merge consecutive rows with the same inner id back into one
                // turn instead of pushing each block as its own turn (see
                // `flush_pending_assistant`).
                let inner_key = m
                    .message
                    .string_at("/id")
                    .map(str::to_string)
                    .unwrap_or_else(|| m.uuid.clone());
                match &mut pending_assistant {
                    None if rejoin_responses_phase(
                        &mut state,
                        preceding,
                        m,
                        &mut content_blocks,
                    ) => {}
                    Some(pending) if pending.inner_key == inner_key => {
                        pending.content.extend(content_blocks);
                        if let Some(effort) = assistant_effort(m) {
                            pending.per_turn_effort = Some(effort);
                        }
                        if let Some(reason) = m.message.string_at("/stop_reason") {
                            pending.stop_reason = Some(reason.to_string());
                        }
                        if let Ok(value) = m.message.subprojection("/resumable") {
                            pending.resumable = Some(value);
                        }
                        pending.model_context_excluded |= m
                            .extra
                            .at_pointer("/isModelContextExcluded")
                            .and_then(JsonValueView::as_bool)
                            .unwrap_or(false);
                    }
                    _ => {
                        flush_pending_assistant(&mut state, pending_assistant.take());
                        let message_id = Uuid::parse_str(&inner_key).unwrap_or(msg_uuid);
                        pending_assistant = Some(PendingAssistant {
                            per_turn_effort: assistant_effort(m),
                            hook_grouping: (
                                m.extra
                                    .at_pointer("/isVirtual")
                                    .and_then(JsonValueView::as_bool)
                                    .unwrap_or(false),
                                m.extra
                                    .at_pointer("/resumedFromIncompleteThinking")
                                    .and_then(JsonValueView::as_bool)
                                    .unwrap_or(false),
                            ),
                            inner_key,
                            message_id,
                            content: content_blocks,
                            stop_reason: m.message.string_at("/stop_reason").map(str::to_owned),
                            resumable: m.message.subprojection("/resumable").ok(),
                            model_context_excluded: m
                                .extra
                                .at_pointer("/isModelContextExcluded")
                                .and_then(JsonValueView::as_bool)
                                .unwrap_or(false),
                        });
                    }
                }
                // Message timing is a session sidecar, not part of the frozen
                // ConversationMessage wire shape. Legacy or malformed rows
                // leave it absent, making time-based microcompact a safe no-op.
                if let Some(committed_at) = m
                    .timestamp
                    .parse::<jiff::Timestamp>()
                    .ok()
                    .and_then(|parsed| std::time::SystemTime::try_from(parsed).ok())
                {
                    if match state.message_timing.last_assistant_at {
                        Some(current) => committed_at > current,
                        None => true,
                    } {
                        state.message_timing.last_assistant_at = Some(committed_at);
                    }
                }
                last_uuid = Some(msg_uuid);
            }
            _ => {
                flush_pending_assistant(&mut state, pending_assistant.take());
                if let Some(message) = queued_human_attachment_message_for_api(m, msg_uuid)
                    .or_else(|| hook_attachment_message_for_api(m, msg_uuid))
                {
                    if m.extra
                        .at_pointer("/isModelContextExcluded")
                        .and_then(JsonValueView::as_bool)
                        == Some(true)
                    {
                        // Queued attachments may project to their source UUID,
                        // which can differ from the attachment envelope UUID.
                        state.model_context_excluded_messages.insert(message.id());
                    }
                    state.history.push(message);
                }
                if is_compact_boundary(m) {
                    let content = m
                        .extra
                        .subprojection("/content")
                        .ok()
                        .filter(|source| source.string_units("").is_some())
                        .unwrap_or_else(|| compaction::BOUNDARY_CONTENT.into());
                    let compact_metadata = m
                        .extra
                        .subprojection("/compactMetadata")
                        .ok()
                        .and_then(|value| {
                            serde_json::from_str::<lingxi_core::types::CompactBoundaryMetadata>(
                                &value.to_json_string().ok()?,
                            )
                            .ok()
                        })
                        .map(|mut metadata| {
                            metadata.logical_parent_uuid = m.logical_parent_uuid.clone();
                            metadata
                        });
                    state.history.push(ConversationMessage::System {
                        api_system: None,
                        id: MessageId::from_uuid(msg_uuid),
                        content,
                        subtype: Some("compact_boundary".to_string()),
                        compact_metadata,
                        model_fallback: None,
                        refusal_fallback: None,
                    });
                }
                if is_scheduled_task_fire(m) {
                    // The live path (`transcript.rs`) pushes the fire into
                    // history AND excludes it from model context; resume did
                    // neither, so a `/loop` or fixed fire was written to the
                    // transcript and then dropped on the way back in. The
                    // companion `user_meta` row is NOT excluded — it is the
                    // line the model is meant to read.
                    state.history.push(ConversationMessage::System {
                        api_system: None,
                        id: MessageId::from_uuid(msg_uuid),
                        content: m
                            .extra
                            .subprojection("/content")
                            .unwrap_or_else(|_| "".into()),
                        subtype: Some("scheduled_task_fire".to_string()),
                        compact_metadata: None,
                        model_fallback: None,
                        refusal_fallback: None,
                    });
                    state
                        .model_context_excluded_messages
                        .insert(MessageId::from_uuid(msg_uuid));
                }
                if m.message_type == "system"
                    && m.extra.string_at("/subtype") == Some("model_refusal_fallback")
                {
                    if let Ok(mut metadata) =
                        serde_json::from_str::<lingxi_core::types::RefusalFallbackMetadata>(
                            &m.extra
                                .to_json_string()
                                .expect("transcript fields are JSON"),
                        )
                    {
                        metadata.notice_timestamp = Some(m.timestamp.clone());
                        state.history.push(ConversationMessage::System {
                            id: MessageId::from_uuid(msg_uuid),
                            content: m
                                .extra
                                .subprojection("/content")
                                .unwrap_or_else(|_| "".into()),
                            subtype: Some("model_refusal_fallback".into()),
                            api_system: None,
                            compact_metadata: None,
                            model_fallback: None,
                            refusal_fallback: Some(metadata),
                        });
                    }
                }
                if m.message_type == "system"
                    && m.extra.string_at("/subtype") == Some("model_fallback")
                {
                    if let (Some(trigger), Some(original_model), Some(fallback_model)) = (
                        m.extra.string_at("/trigger"),
                        m.extra.string_at("/originalModel"),
                        m.extra.string_at("/fallbackModel"),
                    ) {
                        state.history.push(ConversationMessage::System {
                            id: MessageId::from_uuid(msg_uuid),
                            content: m
                                .extra
                                .subprojection("/content")
                                .unwrap_or_else(|_| "".into()),
                            subtype: Some("model_fallback".into()),
                            api_system: None,
                            compact_metadata: None,
                            refusal_fallback: None,
                            model_fallback: Some(lingxi_core::types::ModelFallbackMetadata {
                                trigger: trigger.into(),
                                original_model: original_model.into(),
                                fallback_model: fallback_model.into(),
                            }),
                        });
                    }
                }
                if let Some(active_goal) = goal_state_from_message(m) {
                    state.active_goal = active_goal;
                }
                // Other system / sidechain / agent-internal entries are
                // skipped for history replay. Every persisted line still
                // advances the chain pointer so the next append is anchored to
                // the file tail (matching claude-code's chain semantics).
                if !m.uuid.is_empty() {
                    last_uuid = Some(msg_uuid);
                }
            }
        }
    }
    flush_pending_assistant(&mut state, pending_assistant.take());
    (state, last_uuid)
}

/// Claude 2.1.263 mce/uhr/wys: markers only affect preceding assistant
/// blocks, with partial offsets counted across per-block rows sharing an ID.
fn restore_thinking_stripped_ranges(state: &mut SessionState, messages: &[JsonlMessage]) {
    fn strip_marker(message: &JsonlMessage) -> Option<&Utf16JsonProjection> {
        attachment_projection(message)
            .filter(|attachment| attachment.string_at("/type") == Some("thinking_stripped"))
    }

    struct Row {
        key: String,
        id: MessageId,
        thinking_before: usize,
        thinking_count: usize,
    }
    // A marker only covers earlier rows on this replay chain. Avoid decoding
    // assistant content for ranges that no marker can ever reference.
    let Some(last_marker) = messages.iter().rposition(|message| {
        strip_marker(message).is_some() && Uuid::parse_str(&message.uuid).is_ok()
    }) else {
        return;
    };
    let mut rows: Vec<Row> = Vec::new();
    let mut totals = std::collections::HashMap::<String, usize>::new();
    let mut pending: Option<(String, MessageId)> = None;
    let mut group_offsets = std::collections::HashMap::<MessageId, usize>::new();
    for message in &messages[..=last_marker] {
        let Ok(uuid) = Uuid::parse_str(&message.uuid) else {
            continue;
        };
        if message.message_type == "assistant" {
            let key = message
                .message
                .string_at("/id")
                .unwrap_or(&message.uuid)
                .to_string();
            let id = match &pending {
                Some((previous, id)) if previous == &key => *id,
                _ => MessageId::from_uuid(Uuid::parse_str(&key).unwrap_or(uuid)),
            };
            pending = Some((key.clone(), id));
            let thinking_count = extract_content_blocks(&message.message, false, false)
                .iter()
                .filter(|block| {
                    matches!(
                        block,
                        ContentBlock::Thinking { .. } | ContentBlock::RedactedThinking { .. }
                    )
                })
                .count();
            let total = totals.entry(key.clone()).or_default();
            group_offsets.entry(id).or_insert(*total);
            rows.push(Row {
                key,
                id,
                thinking_before: *total,
                thinking_count,
            });
            *total += thinking_count;
            continue;
        }
        pending = None;
        let Some(attachment) = strip_marker(message) else {
            continue;
        };
        state.thinking_signature_stripped = true;
        let partial = if attachment.string_at("/scope") == Some("partial") {
            attachment.at_pointer("/from").and_then(|from| {
                Some((
                    from.get_property("messageId")?.as_str()?,
                    projection_value::<usize>(attachment, "/from/thinkingIndex")?,
                ))
            })
        } else {
            None
        };
        let start = partial.and_then(|(key, from)| {
            rows.iter()
                .position(|row| row.key == key && row.thinking_before + row.thinking_count > from)
        });
        for row in &rows[start.unwrap_or(0)..] {
            let from = if let (Some(_), Some((key, from))) = (start, partial) {
                if row.key == key {
                    from.saturating_sub(row.thinking_before)
                } else {
                    0
                }
            } else {
                0
            };
            // Several JSONL rows can coalesce into the same history message.
            // Preserve the group's earlier thinking when the marker starts
            // inside a later row belonging to that same group.
            let group_start = group_offsets.get(&row.id).copied().unwrap_or(0);
            let from = if let (Some(_), Some((key, index))) = (start, partial) {
                if row.key == key {
                    index.saturating_sub(group_start)
                } else {
                    from
                }
            } else {
                from
            };
            state
                .thinking_stripped_messages
                .entry(row.id)
                .and_modify(|current| *current = (*current).min(from))
                .or_insert(from);
        }
    }
}

/// Retain original raw attachment payloads independently of API projection.
/// Visible history and its compact boundary decide which payloads are active;
/// unknown attachment kinds are never recovered by parsing rendered prose.
pub(crate) fn model_reminder_attachments_from_messages(
    messages: &[JsonlMessage],
) -> std::collections::HashMap<MessageId, lingxi_core::types::utf16_json::Utf16JsonProjection> {
    messages
        .iter()
        .filter_map(|message| {
            if message.message_type != "attachment" {
                return None;
            }
            let attachment = attachment_projection(message)?;
            let id = Uuid::parse_str(&message.uuid).ok()?;
            Some((MessageId::from_uuid(id), attachment.clone()))
        })
        .collect()
}

/// Follow original parent links and compact-boundary logical back-links from
/// the selected chain. Unrelated branches and sidechains cannot contribute a
/// historical clipping fence merely because they share the transcript file.
fn historical_read_fence_attachments(
    entries: &[JsonlMessage],
    mut pending: Vec<String>,
) -> Vec<(MessageId, Utf16JsonProjection)> {
    let rows = entries
        .iter()
        .filter(|row| !row.is_sidechain)
        .map(|row| (row.uuid.as_str(), row))
        .collect::<std::collections::HashMap<_, _>>();
    let mut selected = HashSet::new();
    while let Some(id) = pending.pop() {
        if !selected.insert(id.clone()) {
            continue;
        }
        let Some(row) = rows.get(id.as_str()) else {
            continue;
        };
        pending.extend(row.parent_uuid.iter().cloned());
        if is_compact_boundary(row) {
            pending.extend(row.logical_parent_uuid.iter().cloned());
        }
    }
    entries
        .iter()
        .filter(|row| {
            !row.is_sidechain && selected.contains(&row.uuid) && row.message_type == "attachment"
        })
        .filter_map(|row| {
            let attachment = attachment_projection(row)?;
            if file_state::start_only_paths(attachment).is_empty() {
                return None;
            }
            Some((
                MessageId::from_uuid(Uuid::parse_str(&row.uuid).ok()?),
                attachment.clone(),
            ))
        })
        .collect()
}

fn restore_deferred_tool_state_from_messages(
    deferral: &tool_api::DeferralState,
    messages: &[JsonlMessage],
) {
    deferral.replace_loaded(session::jsonl::discovered_tool_names(messages));
    let attachments = model_reminder_attachments_from_messages(messages);
    let ordered_rows = messages.iter().filter_map(|message| {
        if message.message_type != "attachment" {
            return None;
        }
        let uuid = Uuid::parse_str(&message.uuid).ok()?;
        let message_id = MessageId::from_uuid(uuid);
        attachments
            .get(&message_id)
            .map(|attachment| (message_id, attachment))
    });
    replay_deferred_tool_state_in_order(deferral, ordered_rows, &attachments);
}

/// Restore deferred-tool state for a hot resume from the exact model-visible
/// history order and the raw sidecars carried by the resume snapshot. The
/// snapshot's sidecar collection is map-backed, so it cannot establish row
/// order by itself. `deferred_tools_record` rows are normally persistence-only;
/// their payload names the delta UUIDs that were announced by name only, which
/// lets us restore that latch immediately before folding each ordered delta.
fn restore_deferred_tool_state_from_history(
    deferral: &tool_api::DeferralState,
    history: &[ConversationMessage],
    attachments: &std::collections::HashMap<MessageId, Utf16JsonProjection>,
) {
    let ordered_rows = history.iter().filter_map(|message| {
        attachments
            .get(&message.id())
            .map(|payload| (message.id(), payload))
    });
    replay_deferred_tool_state_in_order(deferral, ordered_rows, attachments);
}

fn deferred_records_by_delta(
    attachments: &std::collections::HashMap<MessageId, Utf16JsonProjection>,
) -> std::collections::HashMap<&str, Vec<MessageId>> {
    let mut records_by_delta = std::collections::HashMap::<&str, Vec<MessageId>>::new();
    // Keep each delta's record IDs in the same attachment-map traversal order
    // as the former per-delta scan. A record may link several deltas, and a
    // duplicate link must still admit that record only once for a given delta.
    for (record_id, record) in attachments {
        if record.string_at("/type") != Some("deferred_tools_record") {
            continue;
        }
        for index in 0..record
            .array_len("/nameOnlyAnnouncements")
            .unwrap_or_default()
        {
            let Some(delta_uuid) = record.string_at(&format!("/nameOnlyAnnouncements/{index}"))
            else {
                continue;
            };
            let record_ids = records_by_delta.entry(delta_uuid).or_default();
            if record_ids.last() != Some(record_id) {
                record_ids.push(*record_id);
            }
        }
    }
    records_by_delta
}

fn replay_deferred_tool_state_in_order<'a>(
    deferral: &tool_api::DeferralState,
    ordered_rows: impl IntoIterator<Item = (MessageId, &'a Utf16JsonProjection)>,
    attachments: &std::collections::HashMap<MessageId, Utf16JsonProjection>,
) {
    let records_by_delta = deferred_records_by_delta(attachments);
    let mut replayed_records = HashSet::new();
    for (message_id, attachment) in ordered_rows {
        if attachment.string_at("/type") == Some("deferred_tools_delta") {
            let delta_uuid = message_id.to_string();
            // A record's own UUID is distinct from the delta UUIDs listed in
            // its payload. Its sidecar is not necessarily model-visible, so
            // find the records that name this delta and replay their set-like
            // latch before folding the history-ordered delta row. The set
            // latch is commutative when multiple record sidecars name a row.
            if let Some(record_ids) = records_by_delta.get(delta_uuid.as_str()) {
                for record_id in record_ids {
                    if replayed_records.insert(*record_id) {
                        deferral.replay_deferred_tool_state_attachment(
                            &attachments[record_id],
                            &record_id.to_string(),
                        );
                    }
                }
            }
            deferral.replay_deferred_mcp_status_attachment(attachment);
        } else if attachment.string_at("/type") == Some("deferred_tools_record")
            && !replayed_records.insert(message_id)
        {
            continue;
        }
        deferral.replay_deferred_tool_state_attachment(attachment, &message_id.to_string());
    }
}

/// Restore only source-backed Native request-history fields. Placement is an
/// outer JSONL row field keyed by that row's UUID; taskDelivery is copied only
/// from a user row's outer `extra` object. Synthetic closing IDs require the
/// complete `ZCe` shape and are never inferred from text alone.
pub(crate) fn native_request_history_from_messages(
    messages: &[JsonlMessage],
) -> lingxi_core::host::NativeRequestHistoryMetadata {
    use lingxi_core::host::{NativeRequestHistoryMetadata, TaskDeliveryHistoryEnvelope};

    let mut typed_attachment_ids = HashSet::new();
    let mut attachment_types = std::collections::HashMap::new();
    let mut outer_extras = std::collections::HashMap::new();
    let mut task_deliveries = std::collections::HashMap::new();
    let mut task_delivery_envelopes = std::collections::HashMap::new();
    let mut synthetic_closing_ids = HashSet::new();
    let mut scalar_user_content_ids = HashSet::new();

    for row in messages {
        let Ok(outer_uuid) = Uuid::parse_str(&row.uuid) else {
            continue;
        };
        let outer_id = MessageId::from_uuid(outer_uuid);
        match row.message_type.as_str() {
            "attachment" => {
                let Some(attachment) = attachment_projection(row) else {
                    continue;
                };
                typed_attachment_ids.insert(outer_id);
                if let Some(attachment_type) = attachment.string_at("/type") {
                    attachment_types.insert(outer_id, attachment_type.to_owned());
                }
                outer_extras.insert(outer_id, row.extra.clone());
            }
            "user" => {
                if row.message.string_units("/content").is_some() {
                    scalar_user_content_ids.insert(outer_id);
                } else {
                    scalar_user_content_ids.remove(&outer_id);
                }
                if let Ok(task_delivery) = row.extra.subprojection("/taskDelivery") {
                    task_deliveries.insert(outer_id, task_delivery);
                }
                let envelope = TaskDeliveryHistoryEnvelope {
                    verified_slack_human_turn: row
                        .extra
                        .subprojection("/verifiedSlackHumanTurn")
                        .ok(),
                    prompt_source: row.extra.subprojection("/promptSource").ok(),
                    tool_use_result: row.tool_use_result_projection.clone(),
                };
                if !envelope.is_empty() {
                    task_delivery_envelopes.insert(outer_id, envelope);
                }
            }
            "assistant" => {
                if let Some(message_id) = native_zce_message_id(row) {
                    synthetic_closing_ids.insert(message_id);
                }
            }
            _ => {}
        }
    }

    let before_closing_line_ids =
        super::conversation::closing_placement::collect_outer_placement_ids(
            &typed_attachment_ids,
            &attachment_types,
            &outer_extras,
        );
    NativeRequestHistoryMetadata {
        scalar_user_content_ids,
        before_closing_line_ids,
        synthetic_closing_ids,
        task_deliveries,
        task_delivery_envelopes,
        assistant_usage: crate::conversation::context_usage::usage_metadata_from_rows(messages),
    }
}

/// Return the stable `ConversationMessage` ID only when a JSONL assistant row
/// satisfies Native's exact synthetic closing-line predicate (`ZCe`).
pub(crate) fn native_zce_message_id(row: &JsonlMessage) -> Option<MessageId> {
    if row.message_type != "assistant"
        || row.message.string_at("/model") != Some("<synthetic>")
        || row
            .extra
            .at_pointer("/isApiErrorMessage")
            .and_then(JsonValueView::as_bool)
            == Some(true)
        || row
            .extra
            .at_pointer("/isVirtual")
            .and_then(JsonValueView::as_bool)
            == Some(true)
        || !native_no_response_sentinel(row)
    {
        return None;
    }
    let outer_uuid = Uuid::parse_str(&row.uuid).ok()?;
    Some(
        row.message
            .string_at("/id")
            .and_then(|value| Uuid::parse_str(value).ok())
            .map(MessageId::from_uuid)
            .unwrap_or_else(|| MessageId::from_uuid(outer_uuid)),
    )
}

fn native_no_response_sentinel(row: &JsonlMessage) -> bool {
    const SENTINEL: &str = "No response requested.";
    let expected = SENTINEL.encode_utf16().collect::<Vec<_>>();
    if row.message.string_units("/content").as_deref() == Some(expected.as_slice()) {
        return true;
    }
    row.message.array_len("/content") == Some(1)
        && row.message.string_at("/content/0/type") == Some("text")
        && row.message.string_units("/content/0/text").as_deref() == Some(expected.as_slice())
}

fn prompt_ingress_sent_sets_from_messages(
    messages: &[JsonlMessage],
    active_ids: &HashSet<MessageId>,
) -> (
    std::collections::HashSet<String>,
    std::collections::HashSet<Vec<u16>>,
    std::collections::HashMap<Vec<u16>, u64>,
) {
    prompt_ingress_sent_sets_from_payloads(messages.iter().filter_map(|message| {
        if message.message_type != "attachment" {
            return None;
        }
        let uuid = Uuid::parse_str(&message.uuid).ok()?;
        active_ids
            .contains(&MessageId::from_uuid(uuid))
            .then(|| attachment_projection(message))
            .flatten()
    }))
}

fn prompt_ingress_sent_sets_from_history(
    history: &[ConversationMessage],
    attachments: &std::collections::HashMap<MessageId, Utf16JsonProjection>,
) -> (
    std::collections::HashSet<String>,
    std::collections::HashSet<Vec<u16>>,
    std::collections::HashMap<Vec<u16>, u64>,
) {
    prompt_ingress_sent_sets_from_payloads(
        history
            .iter()
            .filter_map(|message| attachments.get(&message.id())),
    )
}

fn prompt_ingress_sent_sets_from_payloads<'a>(
    attachments: impl IntoIterator<Item = &'a Utf16JsonProjection>,
) -> (
    std::collections::HashSet<String>,
    std::collections::HashSet<Vec<u16>>,
    std::collections::HashMap<Vec<u16>, u64>,
) {
    let mut versions = std::collections::HashMap::new();
    let mut agents = std::collections::HashSet::new();
    let mut skills = std::collections::HashSet::new();
    for attachment in attachments {
        match attachment.string_at("/type") {
            Some("agent_listing_delta") => {
                for (path, remove) in [("/addedTypes", false), ("/removedTypes", true)] {
                    let Some(values) = attachment.at_pointer(path) else {
                        continue;
                    };
                    let Some(count) = values.array_len() else {
                        continue;
                    };
                    for index in 0..count {
                        let Some(value) = values.get_index(index).and_then(|value| value.as_str())
                        else {
                            continue;
                        };
                        if remove {
                            agents.remove(value);
                        } else {
                            agents.insert(value.to_owned());
                        }
                    }
                }
            }
            Some("skill_listing") => {
                for (pointer, remove) in [("/removedNames", true), ("/names", false)] {
                    if let Some(names) = attachment.at_pointer(pointer) {
                        if let Some(count) = names.array_len() {
                            for index in 0..count {
                                if let Some(units) = names.get_index(index).and_then(|value| {
                                    value.code_units().map(|units| units.to_vec())
                                }) {
                                    versions.remove(&units);
                                    if remove {
                                        skills.remove(&units);
                                    } else {
                                        if let Some(version) = attachment
                                            .string_at(&format!("/listingVersions/{index}"))
                                            .and_then(|s| s.parse::<u64>().ok())
                                        {
                                            versions.insert(units.clone(), version);
                                        }
                                        skills.insert(units);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    (agents, skills, versions)
}

fn hook_attachment_message_for_api(
    message: &JsonlMessage,
    message_uuid: Uuid,
) -> Option<ConversationMessage> {
    let attachment = attachment_projection(message)?;
    match attachment.string_at("/type")? {
        "file" | "compact_file_reference" => ConversationOrchestrator::file_attachment_projection(
            MessageId::from_uuid(message_uuid),
            attachment,
        ),
        "nested_memory" => ConversationOrchestrator::nested_memory_attachment_projection(
            MessageId::from_uuid(message_uuid),
            attachment,
        ),
        "critical_system_reminder" => ConversationOrchestrator::memory_toggle_projection(
            MessageId::from_uuid(message_uuid),
            attachment,
        ),
        "instructions" | "session_context" | "context_sections" | "date" => Some(
            crate::conversation::context_announcements_impl::context_attachment_projection(
                MessageId::from_uuid(message_uuid),
                attachment,
            ),
        ),
        "mcp_instructions_delta" => {
            let content = crate::prompt::mcp_instructions::render_source(attachment)?;
            Some(ConversationMessage::user_meta_js_utf16(
                MessageId::from_uuid(message_uuid),
                content.string_at("")?.to_owned(),
                content.string_units("")?,
            ))
        }
        "auto_mode"
        | "auto_mode_exit"
        | "sandbox_instructions"
        | "attention_budget"
        | "proactivity" => {
            // Policy NAr rows are durable model history as well as inputs to
            // later delta producers. Restore only
            // the exact rendered cache; an absent, empty, or unsupported
            // rendering must not be reconstructed from the raw payload.
            if message
                .extra
                .string_units("/rendered/0/content")
                .is_none_or(|units| units.is_empty())
            {
                return None;
            }
            rendered_prompt_ingress_message_for_api(message, message_uuid)
        }
        "environment"
        | "model"
        | "date_change"
        | "deferred_tools_delta"
        | "mcp_dropped_tools_delta"
        | "agent_listing_delta"
        | "skill_listing"
        | "output_style_instructions"
        | "language"
        | "edited_text_file"
        | "budget_usd"
        | "remote_session_change"
        | "unknown_command_fallback" => {
            rendered_prompt_ingress_message_for_api(message, message_uuid)
        }
        "total_tokens_reminder" => rendered_prompt_ingress_message_for_api(message, message_uuid)
            .or_else(|| {
                Some(ConversationMessage::user_meta(
                    MessageId::from_uuid(message_uuid),
                    format!(
                        "<system-reminder>\n{}\n</system-reminder>",
                        attachment.string_at("/text")?
                    ),
                ))
            }),
        "queued_command" if attachment.string_at("/commandMode") == Some("task-notification") => {
            queued_task_notification_attachment_message_for_api(message, message_uuid)
        }
        "hook_stopped_continuation" => {
            let hook_name = attachment.string_at("/hookName")?;
            let reason = attachment.string_at("/message")?;
            Some(ConversationMessage::user_meta(
                MessageId::from_uuid(message_uuid),
                format!(
                    "<system-reminder>\n{hook_name} hook stopped continuation: {reason}\n</system-reminder>"
                ),
            ))
        }
        "hook_success" => ConversationOrchestrator::native_hook_success_message_for_api(
            MessageId::from_uuid(message_uuid),
            &attachment,
        ),
        "hook_additional_context"
            if attachment.string_at("/hookEvent") == Some("UserPromptExpansion")
                || ConversationOrchestrator::is_native_submit_context(attachment) =>
        {
            ConversationOrchestrator::native_hook_additional_context_message_for_api(
                MessageId::from_uuid(message_uuid),
                &attachment,
            )
        }
        "hook_additional_context" => {
            let hook_name = attachment.string_at("/hookName")?;
            let content = attachment.at_pointer("/content")?;
            let content_len = content.array_len()?;
            if content_len == 0 {
                return None;
            }
            // Claude 2.1.263 JDo/Eht rejects the entire malformed attachment;
            // filtering individual values would replay a different hook body.
            let mut display = String::from("<system-reminder>\n");
            let mut units = display.encode_utf16().collect::<Vec<_>>();
            display.push_str(hook_name);
            units.extend(attachment.string_units("/hookName")?);
            let separator = " hook additional context: ";
            display.push_str(separator);
            units.extend(separator.encode_utf16());
            for index in 0..content_len {
                let member = content.get_index(index)?;
                let text = member.as_str()?;
                if index > 0 {
                    display.push('\n');
                    units.push(u16::from(b'\n'));
                }
                display.push_str(text);
                units.extend_from_slice(member.code_units()?);
            }
            let suffix = "\n</system-reminder>";
            display.push_str(suffix);
            units.extend(suffix.encode_utf16());
            let mut message = ConversationMessage::user_meta_js_utf16(
                MessageId::from_uuid(message_uuid),
                display,
                units,
            );
            if let Some(origin) =
                crate::prompt::memory_update::restored_index_notice_origin(attachment)
            {
                message = message.with_origin(origin);
            }
            Some(message)
        }
        "hook_blocking_error" => {
            let hook_name = attachment.string_at("/hookName")?;
            let command = attachment.string_at("/blockingError/command")?;
            let error = attachment.string_at("/blockingError/blockingError")?;
            Some(ConversationMessage::user_meta(
                MessageId::from_uuid(message_uuid),
                format!(
                    "<system-reminder>\n{hook_name} hook blocking error from command: \"{command}\": {error}\n</system-reminder>"
                ),
            ))
        }
        _ => None,
    }
}

/// Rehydrate Native's model-facing prompt-ingress attachments from the exact
/// rendered cache persisted beside their typed payload. The payload remains
/// available independently through `model_reminder_attachments_from_messages`.
fn rendered_prompt_ingress_message_for_api(
    message: &JsonlMessage,
    message_uuid: Uuid,
) -> Option<ConversationMessage> {
    let role = message.extra.string_at("/renderedRole")?;
    let attachment = attachment_projection(message)?;
    let is_meta = crate::request_context::request_context_attachment_is_meta(&attachment, role);
    let id = MessageId::from_uuid(message_uuid);
    if attachment.string_at("/type") == Some("deferred_tools_delta")
        && message.extra.array_len("/rendered") == Some(0)
    {
        // Preserve the raw deferred sidecar's UUID and transcript slot in cold
        // history. The request-view projector either renders it from its
        // source payload or removes this internal placeholder before API send.
        let mut placeholder = ConversationMessage::user_meta(id, String::new());
        if let ConversationMessage::User { content, .. } = &mut placeholder {
            content.clear();
        }
        return Some(placeholder);
    }
    let rendered = message.extra.subprojection("/rendered/0/content").ok()?;
    let text = rendered.string_at("")?.to_owned();
    let units = rendered.string_units("")?;
    match role {
        "system" => Some(ConversationMessage::user_meta_js_utf16(id, text, units)),
        "user" => {
            let mut row = if is_meta {
                ConversationMessage::user_meta(id, text.clone())
            } else {
                ConversationMessage::user(id, text.clone())
            };
            if let ConversationMessage::User { content, .. } = &mut row {
                *content = vec![ContentBlock::TextJsUtf16 {
                    text,
                    utf16_code_units: units,
                    citations: None,
                }];
            }
            Some(row)
        }
        _ => None,
    }
}

fn queued_human_attachment_message_for_api(
    message: &JsonlMessage,
    message_uuid: Uuid,
) -> Option<ConversationMessage> {
    let attachment = attachment_projection(message)?;
    if attachment.string_at("/commandMode") != Some("prompt")
        || message.extra.string_at("/renderedRole") != Some("system")
        || attachment
            .at_pointer("/isMeta")
            .and_then(JsonValueView::as_bool)
            == Some(true)
        || attachment
            .at_pointer("/renderedByBatchHead")
            .and_then(JsonValueView::as_bool)
            == Some(true)
        || message.extra.array_len("/rendered") == Some(0)
    {
        return None;
    }
    let prompt = attachment.subprojection("/prompt").ok()?;
    let id = attachment
        .string_at("/source_uuid")
        .and_then(MessageId::parse_prefixed)
        .unwrap_or_else(|| MessageId::from_uuid(message_uuid));
    ConversationOrchestrator::queued_human_attachment_projection(id, &prompt).ok()
}

fn queued_task_notification_attachment_message_for_api(
    message: &JsonlMessage,
    message_uuid: Uuid,
) -> Option<ConversationMessage> {
    let attachment = attachment_projection(message)?;
    if attachment.string_at("/type") != Some("queued_command")
        || attachment.string_at("/commandMode") != Some("task-notification")
    {
        return None;
    }
    attachment.string_units("/prompt")?;
    attachment.string_at("/source_uuid")?;
    attachment.string_at("/delivery_id")?;
    rendered_prompt_ingress_message_for_api(message, message_uuid)
}

/// Resolve request-rendering provenance from a typed source, never its rendered
/// text. Both hot and cold resume use this classification after selecting the
/// adopted model history.
fn mod_attachment_descriptor_from_payload(
    attachment: &Utf16JsonProjection,
) -> Option<(String, Value)> {
    let kind = attachment.string_at("/type")?;
    let is_task_notification = kind == "queued_command"
        && attachment.string_at("/commandMode") == Some("task-notification");
    let origin = if is_task_notification
        || matches!(
            kind,
            "sandbox_instructions"
                | "attention_budget"
                | "environment"
                | "model"
                | "date_change"
                | "output_style_instructions"
                | "language"
                | "deferred_tools_delta"
                | "mcp_instructions_delta"
                | "mcp_dropped_tools_delta"
                | "agent_listing_delta"
                | "skill_listing"
                | "nested_memory"
                | "edited_text_file"
                | "proactivity"
                | "auto_mode"
                | "auto_mode_exit"
                | "total_tokens_reminder"
                | "budget_usd"
                | "unknown_command_fallback"
        ) {
        serde_json::json!({"kind":"engine"})
    } else {
        match kind {
            "hook_additional_context"
                if matches!(
                    attachment.string_at("/hookName"),
                    Some("prompt.submit" | "tool.call")
                ) =>
            {
                let event = attachment.string_at("/hookName")?;
                serde_json::json!({"kind":"plugin","event":event})
            }
            "hook_additional_context"
            | "hook_success"
            | "hook_stopped_continuation"
            | "hook_blocking_error" => {
                let event = attachment.string_at("/hookEvent")?;
                serde_json::json!({"kind":"hook","event":event})
            }
            _ => return None,
        }
    };
    Some((kind.to_owned(), origin))
}

/// Restore the provenance of model-visible attachments from their JSONL
/// rows. The replay renderer gives the derived history message the attachment
/// row's UUID, so the same key identifies its original text on later requests.
fn mod_attachment_descriptors_from_messages(
    messages: &[JsonlMessage],
) -> std::collections::HashMap<MessageId, (String, Value)> {
    messages
        .iter()
        .filter_map(|message| {
            let uuid = Uuid::parse_str(&message.uuid).ok()?;
            hook_attachment_message_for_api(message, uuid)?;
            let attachment = attachment_projection(message)?;
            let descriptor = mod_attachment_descriptor_from_payload(attachment)?;
            Some((MessageId::from_uuid(uuid), descriptor))
        })
        .collect()
}

fn tool_result_ids(message: &JsonlMessage) -> impl Iterator<Item = &str> {
    let mut ids = Vec::new();
    if let Some(content) = message.message.at_pointer("/content") {
        if let Some(length) = content.array_len() {
            for index in 0..length {
                let Some(block) = content.get_index(index) else {
                    continue;
                };
                if block.get_property("type").and_then(JsonValueView::as_str) == Some("tool_result")
                {
                    if let Some(id) = block
                        .get_property("tool_use_id")
                        .and_then(JsonValueView::as_str)
                    {
                        ids.push(id);
                    }
                }
            }
        }
    }
    ids.into_iter()
}

/// The tools whose STRUCTURED result a client rebuilds UI state from, and which
/// therefore has to survive a replay.
///
/// Deliberately an allowlist and not a shape test. Every other tool's `data` is
/// the uncapped raw result — `Read` ships an image's base64, `Edit` ships the
/// whole pre-edit file — which no client renders and which would replace the
/// capped model-facing text; carrying all of them measured 2.0x-34.5x growth on
/// real transcripts for a payload that crosses as ONE `SessionResumed` frame.
///
/// * `Agent` / `Skill` — the payload's `agentId` is the only structural
///   link from a subagent card back to the call that spawned it.
/// * `ExitPlanMode` — the payload's `plan` is the plan document and its
///   `model_content` is the approval wording. Without them a resumed plan card
///   has no body and falls back to its `submitted` placeholder, so a plan the
///   user actually approved reads as still being prepared.
/// * `Visualization` — `{id, revision, title}` let a resumed tool row reopen
///   the widget it published even when the reply never placed it.
/// * `LocalApp` — `{action, id, revision, name}` let a resumed tool row show
///   the card that opens the app it published. The payload never carries
///   the document itself.
pub const CLIENT_STATE_TOOLS: &[&str] = &[
    "Agent",
    "Skill",
    "ExitPlanMode",
    "Visualization",
    "LocalApp",
];

/// Recover the [`CLIENT_STATE_TOOLS`] results from the persisted MAIN-CHAIN
/// transcript, keyed by the `tool_use_id` each one answers.
///
/// The turn loop stamps a tool's raw structured result on the persisted
/// `tool_result` user line as `toolUseResult` (`conversation/transcript.rs`)
/// precisely because `ContentBlock::ToolResult` cannot hold it: that block keeps
/// only the model-facing TEXT. Replay used to drop it, so every client that
/// rebuilds state from `result_json` saw nothing after a restart.
///
/// Scope, all three parts load-bearing:
///
/// * **Allowlisted tools only** — see [`CLIENT_STATE_TOOLS`]. The pairing index
///   below is what makes this a TOOL test rather than a guess at the payload's
///   shape: the `tool_result` line names only the id it answers, so the name has
///   to come from the `tool_use` in an earlier message.
/// * **Main chain only.** Callers pass the non-sidechain display entries, so
///   this can never describe a SUBAGENT's own transcript. Those are read from a
///   separate per-agent file (`engine-desktop::session_agents`), which drops the
///   sibling before lowering and needs its own recovery — do not reach for this
///   map there; it would compile, stay green, and be empty.
/// * **Single-block lines only.** Mirrors the writer: `take_tool_use_result`
///   stamps the field only when the line holds exactly one `tool_result`
///   (`sole_tool_result_id`). Fanning one payload across a multi-block line
///   would hand tool B tool A's payload and anchor a card to the WRONG call —
///   a wrong answer in place of the old missing one.
#[must_use]
pub fn client_state_tool_results_from_messages(
    messages: &[JsonlMessage],
) -> std::collections::HashMap<String, lingxi_core::types::utf16_json::Utf16JsonProjection> {
    client_state_tool_results_from_rows(messages.iter(), None)
}

fn client_state_tool_results_from_rows<'a>(
    messages: impl Iterator<Item = &'a JsonlMessage>,
    wanted: Option<&HashSet<&str>>,
) -> std::collections::HashMap<String, lingxi_core::types::utf16_json::Utf16JsonProjection> {
    let mut names: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
    let mut results = std::collections::HashMap::new();
    for message in messages {
        if let Some(content) = message.message.at_pointer("/content") {
            if let Some(length) = content.array_len() {
                for index in 0..length {
                    let Some(block) = content.get_index(index) else {
                        continue;
                    };
                    if block.get_property("type").and_then(JsonValueView::as_str)
                        != Some("tool_use")
                    {
                        continue;
                    }
                    if let (Some(id), Some(name)) = (
                        block.get_property("id").and_then(JsonValueView::as_str),
                        block.get_property("name").and_then(JsonValueView::as_str),
                    ) {
                        if wanted.is_none_or(|ids| ids.contains(id)) {
                            names.insert(id, name);
                        }
                    }
                }
            }
        }
        let Some(result) = message.tool_use_result_projection.as_ref() else {
            continue;
        };
        let mut ids = tool_result_ids(message);
        let (Some(only), None) = (ids.next(), ids.next()) else {
            continue;
        };
        if wanted.is_some_and(|ids| !ids.contains(only)) {
            continue;
        }
        if !names
            .get(only)
            .is_some_and(|name| CLIENT_STATE_TOOLS.contains(name))
        {
            continue;
        }
        results.insert(only.to_string(), result.clone());
    }
    results
}

/// Extract deferred hook tools from an already scoped stream of messages.
/// Resume entry points must use [`deferred_tool_replays_for_session`] instead.
#[must_use]
pub fn deferred_tool_replays_from_messages(
    messages: &[JsonlMessage],
) -> Vec<lingxi_core::host::DeferredToolReplay> {
    scoped_deferred_tool_replays(messages, |_| true)
}

/// Extract unresolved main-thread hook tools owned by the resumed session.
/// Foreign results and assistant origins cannot resolve or impersonate its work.
#[must_use]
pub fn deferred_tool_replays_for_session(
    messages: &[JsonlMessage],
    session_id: Uuid,
) -> Vec<lingxi_core::host::DeferredToolReplay> {
    scoped_deferred_tool_replays(messages, |row| {
        !row.is_sidechain
            && Uuid::parse_str(
                row.session_id
                    .strip_prefix("sess:")
                    .unwrap_or(&row.session_id),
            )
            .ok()
                == Some(session_id)
    })
}

fn scoped_deferred_tool_replays(
    messages: &[JsonlMessage],
    include: impl Fn(&JsonlMessage) -> bool,
) -> Vec<lingxi_core::host::DeferredToolReplay> {
    let messages = messages
        .iter()
        .filter(|row| include(row))
        .collect::<Vec<_>>();
    let mut resolved: HashSet<&str> = HashSet::new();
    let mut seen: HashSet<&str> = HashSet::new();
    let mut deferred = Vec::new();
    for message in messages.iter().rev() {
        resolved.extend(tool_result_ids(message));
        if message.message_type != "attachment" {
            continue;
        }
        let Some(attachment) = attachment_projection(message) else {
            continue;
        };
        if attachment.string_at("/type") != Some("hook_deferred_tool") {
            continue;
        }
        let Some(tool_use_id) = attachment.string_at("/toolUseID") else {
            continue;
        };
        if resolved.contains(tool_use_id) {
            continue;
        }
        // One replay per tool_use_id, not one per attachment. A replay whose
        // hook defers the tool AGAIN writes a fresh `hook_deferred_tool`
        // attachment while nothing resolving is persisted, so a transcript can
        // hold several unresolved attachments for the same id. Without this the
        // next resume dispatches that tool once per attachment — the side
        // effects (a Bash command, a Write) run twice, and the duplicate
        // `tool_result` is then silently discarded downstream, hiding it. The
        // walk is newest-first, so the first attachment seen is the live one.
        if !seen.insert(tool_use_id) {
            continue;
        }
        let Some(tool_name) = attachment.string_at("/toolName") else {
            continue;
        };
        let Some(tool_input) = attachment.subprojection("/toolInput").ok() else {
            continue;
        };
        let assistant_message_id = attachment
            .string_at("/assistantMessageId")
            .and_then(MessageId::parse_prefixed)
            .and_then(|id| {
                let logical = id.as_uuid().to_string();
                let mut rows = messages.iter().filter(|row| {
                    if row.message_type != "assistant"
                        || row.session_id != message.session_id
                        || (row.uuid != logical
                            && row.message.string_at("/id") != Some(logical.as_str()))
                    {
                        return false;
                    }
                    let Some(content) = row.message.at_pointer("/content") else {
                        return false;
                    };
                    (0..content.array_len().unwrap_or(0)).any(|index| {
                        content.get_index(index).is_some_and(|block| {
                            block.get_property("type").and_then(JsonValueView::as_str)
                                == Some("tool_use")
                                && block.get_property("id").and_then(JsonValueView::as_str)
                                    == Some(tool_use_id)
                        })
                    })
                });
                let row = rows.next()?;
                if rows.next().is_some() {
                    return None;
                }
                MessageId::parse_prefixed(&row.uuid)
            });
        deferred.push(lingxi_core::host::DeferredToolReplay {
            tool_use_id: tool_use_id.to_string(),
            assistant_message_id,
            tool_name: tool_name.to_string(),
            tool_input,
            permission_mode: attachment.string_at("/permissionMode").map(str::to_string),
            traceparent: attachment.string_at("/traceparent").map(str::to_string),
        });
    }
    deferred.reverse();
    deferred
}

/// What one replayed tool contributes to the single batched result message.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct DeferredReplayOutcome {
    tool_use_id: ToolUseId,
    tool_results: Vec<ContentBlock>,
    injected_messages: Vec<(ConversationMessage, ToolUseId)>,
    had_context_modifiers: bool,
    /// Exact raw sidecar for a completed call restored without re-execution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tool_use_result_json: Option<String>,
}

async fn replay_deferred_tool_after_resume(
    orch: &ConversationOrchestrator,
    deferred: lingxi_core::host::DeferredToolReplay,
) -> Result<DeferredReplayOutcome, crate::OrchestratorError> {
    let tool_use_id = ToolUseId::from(deferred.tool_use_id);
    let assistant_message_id = deferred.assistant_message_id;
    if let Some(assistant) = assistant_message_id {
        // The loader only retains this ID after matching the captured durable
        // assistant row and its exact tool-use block in the same session.
        orch.record_source_tool_assistant_uuid(&tool_use_id, assistant.as_uuid().to_string())
            .await;
        if deferred.tool_name == "LocalApp" {
            orch.record_durable_tool_origin(
                &tool_use_id,
                &assistant.as_uuid().to_string(),
                Ok(assistant.as_uuid().to_string()),
            )
            .await;
        }
    }
    let trace_context = deferred.traceparent.as_deref().map(|traceparent| {
        telemetry::otel::SerializedTraceContext {
            traceparent: traceparent.to_string(),
            tracestate: None,
        }
    });
    let live_permission_mode = orch.permission_mode_or_default();
    if deferred
        .permission_mode
        .as_deref()
        .is_some_and(|stored| stored != live_permission_mode.as_str())
    {
        tracing::warn!(
            tool_use_id = %tool_use_id,
            stored_permission_mode = deferred.permission_mode.as_deref().unwrap_or("default"),
            live_permission_mode = %live_permission_mode,
            "resuming deferred tool under a different permission mode; replaying with the live mode"
        );
    }

    let tool_uses = vec![(
        tool_use_id.clone(),
        deferred.tool_name,
        deferred.tool_input,
        None,
    )];
    // Replay can enter the full permission/classifier stack. Construct large
    // futures outside this poll frame, preserving the same per-poll trace scope.
    let (tool_results, _prevent, injected_messages, context_modifiers) =
        crate::turn_loop::boxed_turn_future(|| {
            telemetry::otel::with_trace_context_future(
                trace_context.as_ref(),
                crate::turn_loop::boxed_turn_future(|| async {
                    let dispatched =
                        crate::turn_loop::tool_dispatch::dispatch_tool_uses_tracked_deferred(
                            orch,
                            &tool_uses,
                            None,
                            assistant_message_id,
                        )
                        .await?;
                    crate::turn_loop::tool_dispatch::finish_direct_tool_dispatch(orch, dispatched)
                        .await
                }),
            )
        })
        .await?;

    // Applied per tool, before the next one is dispatched: a context modifier
    // is about the model's context, not about message shape, and the following
    // replay has to see it.
    let had_context_modifiers = !context_modifiers.is_empty();
    crate::turn_loop::boxed_turn_future(|| {
        crate::turn_loop::apply_model_context_modifiers(orch, context_modifiers)
    })
    .await?;
    let raw_result = orch
        .transcript
        .tool_use_results
        .lock()
        .await
        .get(tool_use_id.as_str())
        .cloned();
    let tool_use_result_json = raw_result
        .map(|result| result.to_json_string())
        .transpose()
        .map_err(|error| {
            crate::OrchestratorError::Internal(format!("deferred result sidecar: {error}"))
        })?;
    Ok(DeferredReplayOutcome {
        tool_use_id,
        tool_results,
        injected_messages,
        had_context_modifiers,
        tool_use_result_json,
    })
}

/// Replay all persisted deferred hook tools after a cold or in-place resume.
pub async fn replay_deferred_tools_after_resume(
    orch: &ConversationOrchestrator,
    deferred_tools: Vec<lingxi_core::host::DeferredToolReplay>,
) -> Result<(), crate::OrchestratorError> {
    if deferred_tools.is_empty() {
        return Ok(());
    }
    let session_id = orch.session.lock().await.session_id;
    let checkpoints = deferred_checkpoint::ReplayCheckpoints::open(orch, session_id).await?;
    // ONE user message carrying EVERY replayed result, exactly as the normal
    // dispatch path batches a turn's results. Emitting one message per tool
    // would be a wire-shape bug, not a cosmetic one: `ensure_tool_result_pairing`
    // only inspects the single message that FOLLOWS an assistant turn, so with
    // two deferred tools in one assistant message it sees only the first
    // result, synthesizes `[Tool result missing due to internal error]` for the
    // second, and then strips the trailing user message as an orphan — the
    // second tool's real output never reaches the model.
    let mut tool_use_ids: Vec<ToolUseId> = Vec::new();
    let mut tool_results: Vec<ContentBlock> = Vec::new();
    let mut injected_messages: Vec<(ConversationMessage, ToolUseId)> = Vec::new();
    for deferred in deferred_tools {
        if let Some(writer) = &orch.transcript.jsonl_writer {
            writer
                .verify_active_replay_source(session_id)
                .await
                .map_err(|error| {
                    crate::OrchestratorError::Internal(format!(
                        "deferred replay transcript authority: {error}"
                    ))
                })?;
        }
        let descriptor = deferred_checkpoint::ReplayDescriptor::new(session_id, &deferred)?;
        let outcome = if let Some(completed) = checkpoints.completed(&descriptor).await? {
            completed.restore(orch).await?
        } else {
            // Only a new durable Started ACK authorizes permission/dispatch.
            // A dropped or uncertain attempt remains a blocker on every retry.
            checkpoints.start(&descriptor).await?;
            if let Some(writer) = &orch.transcript.jsonl_writer {
                writer
                    .verify_active_replay_source(session_id)
                    .await
                    .map_err(|error| {
                        crate::OrchestratorError::Internal(format!(
                            "deferred replay transcript authority: {error}"
                        ))
                    })?;
            }
            orch.check_storage_pause().await?;
            let before = deferred_checkpoint::ReplayContext::capture(orch).await?;
            let outcome = crate::turn_loop::boxed_turn_future(|| {
                replay_deferred_tool_after_resume(orch, deferred)
            })
            .await?;
            let context = before.finish(orch, outcome.had_context_modifiers).await?;
            checkpoints.complete(&descriptor, &outcome, context).await?;
            outcome
        };
        if outcome.tool_results.is_empty() {
            continue;
        }
        tool_use_ids.push(outcome.tool_use_id);
        tool_results.extend(outcome.tool_results);
        injected_messages.extend(outcome.injected_messages);
    }
    persist_replayed_tool_results(orch, tool_use_ids, tool_results, injected_messages).await
}

/// Put every replayed result in ONE user message, in history and transcript.
async fn persist_replayed_tool_results(
    orch: &ConversationOrchestrator,
    tool_use_ids: Vec<ToolUseId>,
    tool_results: Vec<ContentBlock>,
    injected_messages: Vec<(ConversationMessage, ToolUseId)>,
) -> Result<(), crate::OrchestratorError> {
    if tool_results.is_empty() {
        return Ok(());
    }

    let tool_results_msg = ConversationMessage::User {
        api_message_override: None,
        interrupted_by_shutdown: None,
        refused_message_id: None,
        id: MessageId::new(),
        content: tool_results,
        is_meta: false,
        is_compact_summary: false,
        is_visible_in_transcript_only: false,
        turn_companion: None,
        usage_limit_note: None,
        origin: None,
        turn_origin: None,
    };
    {
        let mut session = orch.session.lock().await;
        session.history.push(tool_results_msg.clone());
    }
    crate::turn_loop::boxed_turn_future(|| orch.persist_message_to_jsonl(&tool_results_msg)).await;
    for tool_use_id in &tool_use_ids {
        crate::turn_loop::boxed_turn_future(|| orch.flush_hook_attachments(tool_use_id)).await;
    }
    crate::turn_loop::boxed_turn_future(|| {
        crate::turn_loop::append_tool_injected_messages(orch, injected_messages, None)
    })
    .await;
    Ok(())
}

/// Execute calls whose assistant row is durable but whose result row is not,
/// through the ordinary dispatch/permission/hook path. Unlike a deferred hook
/// replay this keeps no Started checkpoint: the caller guarantees that every
/// call is an idempotent read-only capability that may run again under the
/// current authorization. One user row carries every result.
pub async fn replay_unfinished_read_only_tool_calls(
    orch: &ConversationOrchestrator,
    calls: Vec<lingxi_core::host::DeferredToolReplay>,
) -> Result<(), crate::OrchestratorError> {
    let mut tool_use_ids: Vec<ToolUseId> = Vec::new();
    let mut tool_results: Vec<ContentBlock> = Vec::new();
    let mut injected_messages: Vec<(ConversationMessage, ToolUseId)> = Vec::new();
    for call in calls {
        orch.check_storage_pause().await?;
        let outcome =
            crate::turn_loop::boxed_turn_future(|| replay_deferred_tool_after_resume(orch, call))
                .await?;
        if outcome.tool_results.is_empty() {
            continue;
        }
        tool_use_ids.push(outcome.tool_use_id);
        tool_results.extend(outcome.tool_results);
        injected_messages.extend(outcome.injected_messages);
    }
    persist_replayed_tool_results(orch, tool_use_ids, tool_results, injected_messages).await
}

fn goal_state_from_message(message: &JsonlMessage) -> Option<Option<ActiveGoalState>> {
    if message.message_type == "attachment" {
        let attachment = attachment_projection(message)?;
        if attachment.string_at("/type") == Some("goal_status") {
            let status: lingxi_core::host::GoalStatusAttachment =
                serde_json::from_str(&attachment.to_json_string().ok()?).ok()?;
            // 2.1.266 shape: a SENTINEL announces set (`met:false`) or clear
            // (`met:true`); a non-sentinel record is an evaluation, terminal
            // when it is `met` (achieved) or `failed` (impossible), and
            // otherwise a not-met turn that leaves the goal running.
            let terminal = if status.sentinel == Some(true) {
                status.met
            } else {
                status.met || status.failed == Some(true)
            };
            if terminal {
                return Some(None);
            }
            if let Some(goal) = status.goal_state {
                return Some(Some(ActiveGoalState {
                    paused_reason: goal
                        .paused_by_user
                        .then_some(lingxi_core::session::GoalPause::User),
                    condition: goal.condition,
                    set_at: goal.set_at,
                    last_reason: goal.last_reason,
                    iterations: goal.iterations,
                    tokens_at_start: goal.tokens_at_start,
                    origin: GoalOrigin::Restored,
                }));
            }
            if status.sentinel == Some(true) {
                return Some(Some(ActiveGoalState {
                    paused_reason: None,
                    condition: status.condition,
                    set_at: message
                        .timestamp
                        .parse::<jiff::Timestamp>()
                        .ok()
                        .and_then(|timestamp| std::time::SystemTime::try_from(timestamp).ok())
                        .unwrap_or(std::time::SystemTime::UNIX_EPOCH),
                    last_reason: None,
                    iterations: 0,
                    tokens_at_start: 0,
                    origin: GoalOrigin::Restored,
                }));
            }
            return None;
        }
    }
    if message.message_type != "system" {
        return None;
    }
    if message.extra.string_at("/subtype") == Some("thread_goal_updated") {
        let goal_state = message.extra.subprojection("/goalState").ok()?;
        return serde_json::from_str::<Option<ActiveGoalState>>(&goal_state.to_json_string().ok()?)
            .ok()
            .map(restored);
    }
    let goal_state = message
        .extra
        .subprojection("/compactMetadata/activeGoal")
        .ok()?;
    // Compact metadata has a protocol-owned shape. Decoding it as engine
    // state silently drops paused_by_user and ignores SDK field aliases.
    let json = goal_state.to_json_string().ok()?;
    serde_json::from_str::<Option<lingxi_core::types::CompactActiveGoalState>>(&json)
        .map(|goal| goal.map(compaction::compact_active_goal_into_engine))
        .ok()
        .map(restored)
}

/// `mon` (`src_182607998.js`) stamps `origin:"restored"` on the goal it hands
/// back, whichever transcript record it recovered the goal from. `origin` is not
/// part of the persisted shape, so the fold re-derives it here rather than
/// trusting whatever a decode defaulted to.
fn restored(goal: Option<ActiveGoalState>) -> Option<ActiveGoalState> {
    goal.map(|goal| ActiveGoalState {
        origin: GoalOrigin::Restored,
        ..goal
    })
}

/// A scheduled-task fire row — `/loop` wakeups and fixed-schedule fires alike.
/// Written by `conversation::transcript`, and until now read by nothing.
/// Whether this row's model / profile / effort / reasoning describe the
/// session's HUMAN defaults.
///
/// An automatic (scheduled) turn persists the settings IT ran under and tags the
/// row `perTurnSettings`. `docs/cron-task-center.md`: "Automatic assistant
/// transcript rows carry `perTurnSettings` and retain their actual
/// model/provider/reasoning. Session replay keeps these messages in history but
/// excludes their settings when recovering human defaults." Every settings scan
/// below goes through this, because each of them scanned independently and none
/// of them excluded scheduled rows — so a nightly task's model, effort and
/// reasoning became the session's own on the next resume.
fn carries_human_turn_settings(message: &JsonlMessage) -> bool {
    message.message_type == "assistant"
        && !message
            .extra
            .at_pointer("/perTurnSettings")
            .and_then(JsonValueView::as_bool)
            .unwrap_or(false)
}

fn is_scheduled_task_fire(message: &JsonlMessage) -> bool {
    message.message_type == "system"
        && message.extra.string_at("/subtype") == Some("scheduled_task_fire")
}

fn is_compact_boundary(message: &JsonlMessage) -> bool {
    message.message_type == "system"
        && message.extra.string_at("/subtype") == Some("compact_boundary")
}

/// Claude `getCurrentUsage` / `getTokenUsage`: scan the effective chain in
/// reverse, skip synthetic responses, and default missing cache counts to zero.
/// Never cross a compact boundary; preserved pre-compact usage is zeroed by
/// the session loader before this projection.
fn current_usage_from_messages(
    messages: &[JsonlMessage],
) -> Option<lingxi_core::host::CurrentUsageSnapshot> {
    for message in messages.iter().rev() {
        if is_compact_boundary(message) {
            break;
        }
        if message.is_sidechain
            || message.message_type != "assistant"
            || message.message.string_at("/model") == Some("<synthetic>")
        {
            continue;
        }
        let first_text = (message.message.string_at("/content/0/type") == Some("text"))
            .then(|| message.message.string_at("/content/0/text"))
            .flatten();
        if matches!(
            first_text,
            Some(
                "[Request interrupted by user]"
                    | "[Request interrupted by user for tool use]"
                    | "No response requested."
                    | "The user doesn't want to take this action right now. STOP what you are doing and wait for the user to tell you how to proceed."
                    | "The user doesn't want to proceed with this tool use. The tool use was rejected (eg. if it was a file edit, the new_string was NOT written to the file). STOP what you are doing and wait for the user to tell you how to proceed."
            )
        ) {
            continue;
        }
        if let Ok(mut usage) = message.message.subprojection("/usage") {
            if usage
                .at_pointer("")
                .and_then(JsonValueView::object_entries)
                .is_none()
            {
                continue;
            }
            // Claude uses `?? 0`, including providers that explicitly send null.
            for field in ["cache_read_input_tokens", "cache_creation_input_tokens"] {
                if usage
                    .at_pointer(&format!("/{field}"))
                    .is_none_or(JsonValueView::is_null)
                {
                    usage
                        .set_field(
                            field,
                            Utf16JsonProjection::parse("0").expect("zero is JSON"),
                        )
                        .expect("usage is an object");
                }
            }
            if let Ok(usage_json) = usage.to_json_string() {
                if let Ok(usage) = serde_json::from_str(&usage_json) {
                    return Some(usage);
                }
            }
        }
    }
    None
}

/// Native Mge selects the last assistant row first, then reads only that row's
/// usage via sL. It does not scan backward when the latest assistant is
/// synthetic, unmetered, or has no usage.
pub(crate) fn main_loop_latest_assistant_usage_from_messages(
    messages: &[JsonlMessage],
) -> Option<lingxi_core::host::MainLoopAssistantUsageSnapshot> {
    let latest = messages
        .iter()
        .rev()
        .find(|message| message.message_type == "assistant" && !message.is_sidechain)?;
    if latest.message.string_at("/model") == Some("<synthetic>")
        || latest
            .extra
            .at_pointer("/isUnmetered")
            .and_then(JsonValueView::as_bool)
            == Some(true)
    {
        return None;
    }
    let message_id = latest.message.string_at("/id").unwrap_or(&latest.uuid);
    let uuid = Uuid::parse_str(message_id).ok()?;
    let first_text = (latest.message.string_at("/content/0/type") == Some("text"))
        .then(|| latest.message.string_at("/content/0/text"))
        .flatten();
    if matches!(
        first_text,
        Some(
            "[Request interrupted by user]"
                | "[Request interrupted by user for tool use]"
                | "No response requested."
                | "The user doesn't want to take this action right now. STOP what you are doing and wait for the user to tell you how to proceed."
                | "The user doesn't want to proceed with this tool use. The tool use was rejected (eg. if it was a file edit, the new_string was NOT written to the file). STOP what you are doing and wait for the user to tell you how to proceed."
        )
    ) {
        return None;
    }
    let usage = latest.message.subprojection("/usage").ok()?;
    let context_tokens = native_usage_context_tokens_from_projection(&usage)?;
    Some(lingxi_core::host::MainLoopAssistantUsageSnapshot {
        message_id: MessageId::from_uuid(uuid),
        context_tokens,
    })
}

/// Compute Native `FI(usage)` from the persisted provider usage projection.
/// `Pre` uses the aggregate counters unless the aggregate has input/cache
/// context and an iterations array ends in a valid message/fallback_message
/// entry; when such an entry exists, only its four counters are used.
pub(crate) fn native_usage_context_tokens_from_projection(
    usage: &Utf16JsonProjection,
) -> Option<f64> {
    let [input, cache_creation, cache_read, output] = native_usage_token_counts(usage)?;
    Some(finite_native_token_sum(
        input,
        cache_creation,
        cache_read,
        output,
    ))
}

pub(crate) fn native_usage_input_tokens_from_projection(
    usage: &Utf16JsonProjection,
) -> Option<f64> {
    let [input, cache_creation, cache_read, _] = native_usage_token_counts(usage)?;
    Some(finite_native_token_sum(
        input,
        cache_creation,
        cache_read,
        0.0,
    ))
}

fn native_usage_token_counts(usage: &Utf16JsonProjection) -> Option<[f64; 4]> {
    if usage
        .at_pointer("")
        .and_then(JsonValueView::object_entries)
        .is_none()
    {
        return None;
    }
    let number_or_zero = |path: &str| {
        usage
            .at_pointer(path)
            .and_then(JsonValueView::as_number)
            .unwrap_or(0.0)
    };
    let aggregate = [
        number_or_zero("/input_tokens"),
        number_or_zero("/cache_creation_input_tokens"),
        number_or_zero("/cache_read_input_tokens"),
        number_or_zero("/output_tokens"),
    ];
    if aggregate[0] + aggregate[1] + aggregate[2] == 0.0 {
        return Some(aggregate);
    }
    let Some(iterations) = native_usage_iterations_from_projection(usage) else {
        return Some(aggregate);
    };
    let Some(count) = iterations.array_len("") else {
        return Some(aggregate);
    };
    let selected = (0..count).rev().find_map(|index| {
        let source = iterations.subprojection(&format!("/{index}")).ok()?;
        let iteration_type = source.string_at("/type")?;
        (!matches!(iteration_type, "advisor_message" | "compaction")).then_some(source)
    });
    let Some(iteration) = selected else {
        return Some(aggregate);
    };
    if !matches!(
        iteration.string_at("/type"),
        Some("message" | "fallback_message")
    ) {
        return Some(aggregate);
    }
    let fields = [
        "/input_tokens",
        "/cache_creation_input_tokens",
        "/cache_read_input_tokens",
        "/output_tokens",
    ];
    let mut selected = [0.0; 4];
    for (index, field) in fields.iter().enumerate() {
        let Some(value) = native_iteration_counter(&iteration, field) else {
            return Some(aggregate);
        };
        selected[index] = value;
    }
    if selected[0] + selected[1] + selected[2] <= 0.0 {
        return Some(aggregate);
    }
    Some(selected)
}

pub(crate) fn native_usage_iterations_from_projection(
    usage: &Utf16JsonProjection,
) -> Option<Utf16JsonProjection> {
    usage
        .subprojection(&native_usage_iterations_pointer(usage)?)
        .ok()
}

/// Select the exact Native iterations array from either its persisted usage
/// object or an SDK provider event. The JSON pointer is resolved through the
/// flat UTF-16 projection so unusual property names and string code units are
/// handled by the same parser as cold resume.
fn native_usage_iterations_pointer(usage: &Utf16JsonProjection) -> Option<String> {
    if usage.array_len("/iterations").is_some() {
        return Some("/iterations".into());
    }
    for base in [
        "",
        "/provider_metadata",
        "/stream",
        "/provider_metadata/stream",
    ] {
        let events_path = format!("{base}/llm_client/provider_events");
        let Some(count) = usage.array_len(&events_path) else {
            continue;
        };
        for index in (0..count).rev() {
            let path = format!("{events_path}/{index}/payload/usage/iterations");
            if usage.array_len(&path).is_some() {
                return Some(path);
            }
        }
    }
    None
}

/// Return the selected iterations array as an SDK raw-source payload. This
/// lets transcript persistence promote only the Native usage field without
/// materializing or reserializing SDK event metadata.
pub(crate) fn native_usage_iterations_payload(usage: &JsonPayload) -> Option<JsonPayload> {
    let projection = Utf16JsonProjection::parse(usage.as_json_source()).ok()?;
    usage.payload_at(&native_usage_iterations_pointer(&projection)?)
}

fn native_iteration_counter(iteration: &Utf16JsonProjection, path: &str) -> Option<f64> {
    let value = iteration
        .at_pointer(path)
        .and_then(JsonValueView::as_number)?;
    (value.is_finite() && value >= 0.0).then_some(value)
}

fn finite_native_token_sum(input: f64, cache_creation: f64, cache_read: f64, output: f64) -> f64 {
    let total = input + cache_creation + cache_read + output;
    if total.is_finite() {
        total
    } else if total.is_sign_negative() {
        -f64::MAX
    } else {
        f64::MAX
    }
}

/// Count logical model iterations rather than their per-block JSONL envelopes.
fn assistant_iteration_count(messages: &[JsonlMessage]) -> usize {
    let logical_by_response = messages
        .iter()
        .filter_map(|message| {
            let logical = message
                .extra
                .string_at("/logicalMessageId")
                .filter(|id| !id.is_empty())?;
            let response = message
                .message
                .string_at("/id")
                .filter(|id| !id.is_empty())?;
            (message.message_type == "assistant").then_some((response, logical))
        })
        .collect::<std::collections::HashMap<_, _>>();
    let mut iterations = HashSet::new();
    for (index, message) in messages.iter().enumerate() {
        if message.message_type != "assistant" {
            continue;
        }
        let identity = message
            .extra
            .string_at("/logicalMessageId")
            .filter(|id| !id.is_empty())
            .map(|id| ("logical", id.to_owned()))
            .or_else(|| {
                message
                    .message
                    .string_at("/id")
                    .filter(|id| !id.is_empty())
                    .map(|id| match logical_by_response.get(id) {
                        Some(logical) => ("logical", (*logical).to_owned()),
                        None => ("response", id.to_owned()),
                    })
            })
            // Older transcripts did not persist a shared response identity.
            // Their outer row UUID remains one iteration; do not merge rows
            // by model, timestamp, adjacency, or content.
            .unwrap_or_else(|| {
                let id = if message.uuid.is_empty() {
                    format!("missing-row-{index}")
                } else {
                    message.uuid.clone()
                };
                ("row", id)
            });
        iterations.insert(identity);
    }
    iterations.len()
}

/// Reconstruct state Claude keeps adjacent to the message array. Boundaries
/// persist the cumulative counter directly; the rapid-refill window is derived
/// from completed assistant iterations between and after compact boundaries.
fn resume_runtime_metadata(messages: &[JsonlMessage]) -> ResumeRuntimeMetadata {
    let reasoning_selection = messages.iter().rev().find_map(|m| {
        (carries_human_turn_settings(m)
            && !m
                .extra
                .at_pointer("/isApiErrorMessage")
                .and_then(JsonValueView::as_bool)
                .unwrap_or(false))
        .then(|| projection_value(&m.extra, "/reasoningSelection"))
        .flatten()
    });
    let effort = messages.iter().rev().find_map(|m| {
        if !carries_human_turn_settings(m)
            || m.extra
                .at_pointer("/isApiErrorMessage")
                .and_then(JsonValueView::as_bool)
                .unwrap_or(false)
        {
            return None;
        }
        m.extra
            .string_at("/effort")
            .filter(|value| matches!(*value, "low" | "medium" | "high" | "xhigh" | "max"))
            .map(str::to_owned)
    });

    let boundary_indices: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter_map(|(index, message)| is_compact_boundary(message).then_some(index))
        .collect();

    let mut cumulative_dropped_tokens = 0;
    let mut tracking = compaction::AutoCompactTrackingState::default();
    if let Some(&last_boundary) = boundary_indices.last() {
        let compact_metadata = &messages[last_boundary].extra;
        cumulative_dropped_tokens =
            projection_u64(compact_metadata, "/compactMetadata/cumulativeDroppedTokens")
                .or_else(|| {
                    let pre = projection_u64(compact_metadata, "/compactMetadata/preTokens")?;
                    let post = projection_u64(compact_metadata, "/compactMetadata/postTokens")?;
                    Some(pre.saturating_sub(post))
                })
                .unwrap_or(0);

        tracking.compacted = true;
        tracking.turn_counter =
            u32::try_from(assistant_iteration_count(&messages[last_boundary + 1..]))
                .unwrap_or(u32::MAX);
        tracking.turn_id = messages[last_boundary + 1..]
            .iter()
            .rev()
            .find(|message| message.message_type == "assistant")
            .map_or_else(
                || messages[last_boundary].uuid.clone(),
                |message| message.uuid.clone(),
            );

        // A first compact stores zero rapid refills. Each later compact whose
        // predecessor is fewer than the configured turn window away increments
        // the consecutive count; a wider interval resets it.
        let mut consecutive = 0_u32;
        for pair in boundary_indices.windows(2) {
            let turns = assistant_iteration_count(&messages[pair[0] + 1..pair[1]]);
            if turns < compaction::RAPID_REFILL_TURN_WINDOW as usize {
                consecutive = consecutive.saturating_add(1);
            } else {
                consecutive = 0;
            }
        }
        tracking.consecutive_rapid_refills = consecutive;
    }

    ResumeRuntimeMetadata {
        last_achieved_goal: None,
        current_usage: current_usage_from_messages(messages),
        main_loop_latest_assistant_usage: main_loop_latest_assistant_usage_from_messages(messages),
        plan_slug: plan_files::plan_slug_from_messages(messages),
        effort,
        reasoning_selection,
        main_thread_agent_type: None,
        main_thread_agent_definition: None,
        cumulative_dropped_tokens,
        compaction_tracking: tracking,
        deferred_tools: Vec::new(),
        prompt_snapshot: prompt_snapshot_from_messages(messages),
        prompt_snapshot_epoch: Some(0),
        context_rendering_hint: context_rendering_hint_from_messages(messages),
        historical_read_fence_attachments: historical_read_fence_attachments(
            messages,
            messages
                .iter()
                .map(|message| message.uuid.clone())
                .collect(),
        ),
    }
}

/// A manual marker is a side record, so it does not change the selected
/// lineage, tip or visible history. Read only as far back as the latest
/// workflow transition on that lineage. Older markers must not override a
/// subsequent prompt, reminder or successful workflow tool.
fn manual_plan_mode_after(
    source: &str,
    session_id: Uuid,
    latest_event: Option<&JsonlMessage>,
) -> Option<bool> {
    for line in source.lines().rev() {
        // The prefilter also admits any escaped JSON string, including an
        // escaped UUID. A literal UUID only needs the cheaper substring test.
        if !session::jsonl::reader::may_contain_record_kind(line, &["plan-workflow"])
            && latest_event.is_none_or(|event| !line.contains(event.uuid.as_str()))
        {
            continue;
        }
        let Ok(row) = Utf16JsonProjection::parse(line) else {
            continue;
        };
        if latest_event.is_some_and(|event| {
            row.string_at("/uuid") == Some(event.uuid.as_str())
                && row.string_at("/type") == Some(event.message_type.as_str())
        }) {
            break;
        }
        if let Some(active) = session::jsonl::reader::plan_workflow_marker(&row, session_id) {
            return Some(active);
        }
    }
    None
}

/// Recover the latest planning marker or successful workflow tool transition.
/// The user's permission selection is independent of planning.
fn latest_plan_event(messages: &[JsonlMessage]) -> Option<(&JsonlMessage, bool)> {
    let mut duplicate_tool_uses = HashSet::new();
    let mut seen_tool_uses = HashSet::new();
    for message in messages {
        if message.message_type != "assistant" {
            continue;
        }
        let Some(content) = message.message.at_pointer("/content") else {
            continue;
        };
        let Some(length) = content.array_len() else {
            continue;
        };
        for index in 0..length {
            let Some(block) = content.get_index(index) else {
                continue;
            };
            if block.get_property("type").and_then(JsonValueView::as_str) != Some("tool_use") {
                continue;
            }
            if let Some(id) = block.get_property("id").and_then(JsonValueView::as_str) {
                if !seen_tool_uses.insert(id.to_string()) {
                    duplicate_tool_uses.insert(id.to_string());
                }
            }
        }
    }

    let mut successful_tool_results = std::collections::HashMap::new();
    let mut failed_tool_results = HashSet::new();
    for message in messages.iter().rev() {
        if message.message_type == "attachment" {
            match message
                .attachment_projection
                .as_ref()
                .and_then(|attachment| attachment.string_at("/type"))
            {
                Some("plan_mode" | "plan_mode_reentry") => return Some((message, true)),
                Some("plan_mode_exit") => return Some((message, false)),
                _ => {}
            }
            continue;
        }

        if message.message_type == "assistant" {
            let Some(content) = message.message.at_pointer("/content") else {
                continue;
            };
            let Some(length) = content.array_len() else {
                continue;
            };
            for index in (0..length).rev() {
                let Some(block) = content.get_index(index) else {
                    continue;
                };
                if block.get_property("type").and_then(JsonValueView::as_str) != Some("tool_use") {
                    continue;
                }
                let Some(id) = block.get_property("id").and_then(JsonValueView::as_str) else {
                    continue;
                };
                let Some(name) = block.get_property("name").and_then(JsonValueView::as_str) else {
                    continue;
                };
                let Some(&result) = successful_tool_results.get(id) else {
                    continue;
                };
                if name == "ExitPlanMode"
                    && !failed_tool_results.contains(id)
                    && !duplicate_tool_uses.contains(id)
                {
                    return Some((result, false));
                }
                if name == "EnterPlanMode"
                    && (!failed_tool_results.contains(id) || duplicate_tool_uses.contains(id))
                {
                    return Some((result, true));
                }
            }
            continue;
        }

        if message.message_type != "user" {
            continue;
        }
        if let Some(active) = message
            .extra
            .at_pointer("/planActive")
            .and_then(JsonValueView::as_bool)
        {
            return Some((message, active));
        }
        if let Some(content) = message.message.at_pointer("/content") {
            if let Some(length) = content.array_len() {
                for index in 0..length {
                    let Some(block) = content.get_index(index) else {
                        continue;
                    };
                    if block.get_property("type").and_then(JsonValueView::as_str)
                        != Some("tool_result")
                    {
                        continue;
                    }
                    let Some(id) = block
                        .get_property("tool_use_id")
                        .and_then(JsonValueView::as_str)
                    else {
                        continue;
                    };
                    if block
                        .get_property("is_error")
                        .and_then(JsonValueView::as_bool)
                        .unwrap_or(false)
                    {
                        failed_tool_results.insert(id.to_string());
                    } else {
                        successful_tool_results
                            .entry(id.to_string())
                            .or_insert(message);
                    }
                }
            }
        }
    }
    None
}

/// A native Peer report is meta input with one framed text block. The reader
/// reconstructs exact units from JSON string escapes; validating that frame
/// against its Peer body prevents a retained carrier from changing authority
/// or supplying different model text during cold resume.
fn restore_main_handback_content(
    message: &JsonlMessage,
    content: &mut [ContentBlock],
) -> Result<(), ()> {
    let Some(origin) = message.origin_projection.as_ref() else {
        return Ok(());
    };
    if origin.string_at("/kind") != Some("peer")
        || origin
            .at_pointer("/handback")
            .and_then(JsonValueView::as_bool)
            != Some(true)
    {
        return Ok(());
    }
    let from = origin.string_at("/from").ok_or(())?;
    let body = origin.string_at("/body").ok_or(())?;
    let body_units = origin.string_units("/body").ok_or(())?;
    if message.message_type != "user"
        || message.message.string_at("/role") != Some("user")
        || message
            .extra
            .at_pointer("/isMeta")
            .and_then(JsonValueView::as_bool)
            != Some(true)
        || !origin
            .string_at("/senderTaskId")
            .is_some_and(|id| !id.is_empty())
        || (origin.contains_property("name") && origin.string_units("/name").is_none())
        || (origin.contains_property("flagged")
            && origin
                .at_pointer("/flagged")
                .and_then(JsonValueView::as_bool)
                != Some(true))
        || message
            .extra
            .at_pointer("/isVisibleInTranscriptOnly")
            .and_then(JsonValueView::as_bool)
            == Some(true)
        || message
            .extra
            .at_pointer("/isModelContextExcluded")
            .and_then(JsonValueView::as_bool)
            == Some(true)
    {
        return Err(());
    }
    if message.message.array_len("/content") != Some(1)
        || message.message.string_at("/content/0/type") != Some("text")
    {
        return Err(());
    }
    let model_units = message.message.string_units("/content/0/text").ok_or(())?;
    let text = match content {
        [ContentBlock::Text { text, .. }] => text,
        [ContentBlock::TextJsUtf16 {
            text,
            utf16_code_units,
            ..
        }] if *utf16_code_units == model_units => text,
        _ => return Err(()),
    };
    if String::from_utf16_lossy(&body_units) != body
        || String::from_utf16_lossy(&model_units) != *text
    {
        return Err(());
    }
    // origin.body has already passed native wXe neutralization. Insert it
    // between the native escaped sender and closing line without applying the
    // neutralizer again.
    let wrapper = lingxi_core::host::handback_wire::render_agent_message_utf16(from, &[]);
    let body_start = wrapper
        .len()
        .checked_sub("\n</agent-message>".len())
        .ok_or(())?;
    let mut expected = wrapper[..body_start].to_vec();
    expected.extend(body_units);
    expected.extend_from_slice(&wrapper[body_start..]);
    if expected != model_units {
        return Err(());
    }
    if String::from_utf16(&model_units).is_err() {
        content[0] = ContentBlock::TextJsUtf16 {
            text: text.clone(),
            utf16_code_units: model_units,
            citations: None,
        };
    }
    Ok(())
}

/// Native cold resume's assistant-text projection replaces lone UTF-16
/// surrogates while retaining valid pairs and all well-formed text.
fn native_cold_resume_units(units: &[u16]) -> Vec<u16> {
    match String::from_utf16(units) {
        Ok(_) => units.to_vec(),
        Err(_) => String::from_utf16_lossy(units).encode_utf16().collect(),
    }
}

/// Best-effort extraction of `content` from a JSONL `message` payload.
///
/// claude-code stores `message.content` as either:
/// - a string (for simple text-only turns), or
/// - an array of content blocks.
///
/// We accept both: a string becomes one text block; an array is deserialized
/// after removing malformed text blocks and normalizing non-text user
/// tool-result payloads. Only callers rebuilding assistant model text request
/// the measured Native replacement projection. If neither shape
/// matches, the result is an empty `Vec` — the message is still appended
/// so the chain is preserved, but the inner content is empty.
fn extract_content_blocks(
    message: &Utf16JsonProjection,
    normalize_tool_results: bool,
    project_assistant_text: bool,
) -> Vec<ContentBlock> {
    let Some(content) = message.at_pointer("/content") else {
        return Vec::new();
    };
    if let Some(text) = content.as_str() {
        let units = content.code_units().unwrap_or_default();
        return if !project_assistant_text && String::from_utf16(units).is_err() {
            vec![ContentBlock::TextJsUtf16 {
                text: text.to_owned(),
                utf16_code_units: units.to_vec(),
                citations: None,
            }]
        } else {
            vec![ContentBlock::Text {
                text: text.to_owned(),
                citations: None,
            }]
        };
    }
    if let Some(length) = content.array_len() {
        // Claude 2.1.263 nNo drops malformed text blocks on resume before
        // normalizing history. One damaged text block must not erase its
        // otherwise valid siblings (including tool calls and tool results).
        let mut blocks = Vec::with_capacity(length);
        for index in 0..length {
            let Some(block_view) = content.get_index(index) else {
                continue;
            };
            let block_type = block_view
                .get_property("type")
                .and_then(JsonValueView::as_str);
            if block_type == Some("text")
                && block_view
                    .get_property("text")
                    .and_then(JsonValueView::as_str)
                    .is_none()
            {
                continue;
            }
            let pointer = format!("/content/{index}");
            let Ok(block) = message.subprojection(&pointer) else {
                continue;
            };
            if let Some(block) = decode_content_block(block, normalize_tool_results) {
                blocks.push(block);
            }
        }
        return blocks;
    }
    Vec::new()
}

fn decode_content_block(
    mut block: Utf16JsonProjection,
    normalize_tool_results: bool,
) -> Option<ContentBlock> {
    if normalize_tool_results && block.string_at("/type") == Some("tool_result") {
        if let Ok(result_content) = block.subprojection("/content") {
            let content_view = result_content.at_pointer("").expect("root view");
            if content_view.array_len().is_some() {
                let encoded = result_content
                    .to_json_string()
                    .expect("tool-result content array is valid JSON");
                block
                    .set_field(
                        "content",
                        Utf16JsonProjection::root_string(
                            encoded.clone(),
                            encoded.encode_utf16().collect(),
                        )
                        .expect("serialized tool-result content is valid text"),
                    )
                    .expect("tool result is an object");
                block
                    .set_field("content_blocks", result_content)
                    .expect("tool result is an object");
            } else if !content_view.is_null() && content_view.as_str().is_none() {
                block
                    .set_field(
                        "content",
                        crate::tool_result_text::normalized_tool_result_projection(&result_content),
                    )
                    .expect("tool result is an object");
            }
        }
    }
    serde_json::from_str(&block.to_json_string().ok()?).ok()
}

/// API-system rows can carry native controls, such as tool additions, which
/// have no application ContentBlock variant. Retain only those unknown tags as
/// opaque provider data; malformed recognized blocks keep the normal filter.
fn extract_api_system_content_blocks(message: &Utf16JsonProjection) -> Vec<ContentBlock> {
    let Some(length) = message.array_len("/content") else {
        return extract_content_blocks(message, true, false);
    };
    let mut blocks = Vec::with_capacity(length);
    for index in 0..length {
        let Ok(source) = message.subprojection(&format!("/content/{index}")) else {
            continue;
        };
        let Some(tag) = source.string_at("/type") else {
            continue;
        };
        if matches!(
            tag,
            "provider_content"
                | "text"
                | "text_js_utf16"
                | "tool_use"
                | "tool_result"
                | "thinking"
                | "image"
                | "document"
                | "redacted_thinking"
                | "server_tool_use"
                | "connector_text"
                | "advisor_tool_result"
                | "media_analysis"
        ) {
            if let Some(block) = decode_content_block(source, true) {
                blocks.push(block);
            }
        } else {
            blocks.push(ContentBlock::ProviderContent {
                protocol: "anthropic_messages".into(),
                value: source,
            });
        }
    }
    blocks
}

/// Reapply exact JSONL text for cold-resumed user content, while projecting
/// only assistant text through Native's observed replacement boundary. Other
/// fields (tool inputs, metadata, resumable state) keep their Source carrier.
fn restore_exact_history_strings(
    message: &JsonlMessage,
    content: &mut [ContentBlock],
    project_assistant_text: bool,
) -> Result<(), lingxi_core::types::utf16_json::Utf16JsonProjectionError> {
    let mut paths = Vec::new();
    if message.message.string_units("/content").is_some() {
        paths.push("/content".to_owned());
    } else if let Some(length) = message.message.array_len("/content") {
        for index in 0..length {
            let source_path = format!("/content/{index}");
            if message.message.string_at(&format!("{source_path}/type")) == Some("text")
                && message
                    .message
                    .string_units(&format!("{source_path}/text"))
                    .is_none()
            {
                continue;
            }
            paths.push(source_path);
        }
    } else {
        return Ok(());
    };

    for (block, source_path) in content.iter_mut().zip(paths) {
        match block {
            ContentBlock::Text { text, citations } => {
                let text_path = if source_path == "/content" {
                    source_path.clone()
                } else {
                    format!("{source_path}/text")
                };
                let Some(units) = message.message.string_units(&text_path) else {
                    continue;
                };
                if project_assistant_text {
                    let projected = native_cold_resume_units(&units);
                    *text = String::from_utf16(&projected)
                        .expect("cold-resume text projection is valid UTF-16");
                } else if String::from_utf16(&units).is_err() {
                    *block = ContentBlock::TextJsUtf16 {
                        text: text.clone(),
                        utf16_code_units: units,
                        citations: citations.clone(),
                    };
                }
            }
            ContentBlock::TextJsUtf16 {
                utf16_code_units,
                citations,
                ..
            } => {
                let text_path = if source_path == "/content" {
                    source_path.clone()
                } else {
                    format!("{source_path}/text")
                };
                let units = message
                    .message
                    .string_units(&text_path)
                    .unwrap_or_else(|| utf16_code_units.clone());
                if project_assistant_text {
                    let projected = native_cold_resume_units(&units);
                    *block = ContentBlock::Text {
                        text: String::from_utf16(&projected)
                            .expect("cold-resume text projection is valid UTF-16"),
                        citations: citations.clone(),
                    };
                } else if String::from_utf16(&units).is_err() {
                    *utf16_code_units = units;
                }
            }
            ContentBlock::ToolResult { content, .. } => {
                let result_path = format!("{source_path}/content");
                if let Some(units) = message.message.string_units(&result_path) {
                    if String::from_utf16(&units).is_err() {
                        *content = Utf16JsonProjection::root_string(
                            String::from_utf16_lossy(&units),
                            units,
                        )?;
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

impl ConversationOrchestrator {
    pub(crate) fn restore_main_loop_latest_assistant_usage(
        &self,
        usage: Option<lingxi_core::host::MainLoopAssistantUsageSnapshot>,
    ) {
        *self
            .model_runtime
            .main_loop_latest_assistant_usage
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = usage;
    }

    pub(crate) fn restore_response_usage(
        &self,
        usage: Option<lingxi_core::host::CurrentUsageSnapshot>,
    ) {
        let usage = usage.unwrap_or_default();
        self.compaction_runtime.last_response_input_tokens.store(
            usage
                .input_tokens
                .saturating_add(usage.cache_read_input_tokens)
                .saturating_add(usage.cache_creation_input_tokens),
            std::sync::atomic::Ordering::Relaxed,
        );
        self.compaction_runtime
            .last_response_output_tokens
            .store(usage.output_tokens, std::sync::atomic::Ordering::Relaxed);
        self.compaction_runtime.total_tokens_reminder_usage.store(
            usage
                .input_tokens
                .saturating_add(usage.cache_read_input_tokens)
                .saturating_add(usage.cache_creation_input_tokens)
                .saturating_add(usage.output_tokens),
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    /// Adopt a host-captured cold transcript before any startup hooks can write.
    /// The host has already selected and claimed the writer target; this only
    /// restores conversation state from those same captured bytes. `entries` must
    /// contain all routed rows in file order, not only the selected history chain.
    pub async fn restore_captured_session_history(
        &self,
        session_id: Uuid,
        messages: &[JsonlMessage],
        entries: &[JsonlMessage],
        preserve_boot_model: bool,
        permission_mode: permission::PermissionMode,
        expected_mode: lingxi_core::host::session_context::ConversationMode,
        source: &str,
    ) -> Result<(), String> {
        let achieved =
            crate::conversation::LastAchievedGoal::from_entries(&session_id.to_string(), entries);
        self.restore_captured_session_history_with_goal(
            session_id,
            messages,
            entries,
            preserve_boot_model,
            permission_mode,
            expected_mode,
            source,
            achieved,
        )
        .await
    }

    /// A mobile mount retains only the selected chain for prompt recovery.
    /// Its achievement must come from the same complete capture before pruning.
    #[allow(clippy::too_many_arguments)]
    pub async fn restore_captured_session_history_with_goal(
        &self,
        session_id: Uuid,
        messages: &[JsonlMessage],
        entries: &[JsonlMessage],
        preserve_boot_model: bool,
        permission_mode: permission::PermissionMode,
        expected_mode: lingxi_core::host::session_context::ConversationMode,
        source: &str,
        achieved: Option<lingxi_core::host::GoalStatusAttachment>,
    ) -> Result<(), String> {
        let persisted =
            JsonlWriter::fixed_session_profile_from_source(source, &session_id.to_string())?;
        if expected_mode != persisted.mode {
            return Err("captured session mode does not match the supplied profile".into());
        }
        let captured_path = self
            .transcript
            .jsonl_writer
            .as_ref()
            .map(|writer| writer.active_path());
        self.ensure_conversation_mode(persisted.mode)
            .await
            .map_err(|error| error.to_string())?;
        let (replayed, last_uuid, metadata) =
            build_state_from_jsonl_with_text_projection(session_id, messages, true, source);
        let model_recovered = messages.iter().any(|message| {
            carries_human_turn_settings(message)
                && message.message.string_at("/model").is_some_and(|model| {
                    !model.is_empty() && !(model.starts_with('<') && model.ends_with('>'))
                })
        });
        self.seed_last_jsonl_uuid(last_uuid.map(|id| id.to_string()))
            .await;
        {
            let mut state = self.session.lock().await;
            state.session_id = replayed.session_id;
            state.history = replayed.history;
            state.todos = replayed.todos;
            state.turns_since_last_todo_write = replayed.turns_since_last_todo_write;
            state.turns_since_last_reminder = replayed.turns_since_last_reminder;
            state.compacted_user_turns = replayed.compacted_user_turns;
            state.virtual_user_messages = replayed.virtual_user_messages;
            state.transcript_only_messages = replayed.transcript_only_messages;
            state.compact_summary_messages = replayed.compact_summary_messages;
            state.model_context_excluded_messages = replayed.model_context_excluded_messages;
            // The retained signed history and its durable recovery ranges
            // belong to the same mounted session. Restore both before the API
            // clients receive the rejected-thinking projection below.
            state.thinking_signature_stripped = replayed.thinking_signature_stripped;
            state.thinking_stripped_messages = replayed.thinking_stripped_messages;
            state.active_goal = replayed.active_goal;
            if !preserve_boot_model && model_recovered {
                state.model = replayed.model;
                state.model_profile = replayed.model_profile;
            }
            adopt_plan_mode(
                &mut state,
                replayed.plan_mode,
                replayed.plan_mode_exit_pending,
            );
        }
        if let (Some(writer), Some(path)) = (&self.transcript.jsonl_writer, captured_path) {
            let mut cache = self.transcript.last_achieved_goal.lock().await;
            if writer.active_path() == path {
                *cache = Some(crate::conversation::LastAchievedGoal {
                    session_id: session_id.to_string(),
                    path,
                    status: achieved,
                });
            }
        }
        if self.permission_mode().as_deref() != Some(permission_mode.wire_str()) {
            self.set_permission_mode(permission_mode.wire_str()).await?;
        }
        self.restart_restored_goal_metrics().await;
        self.sync_active_goal_stop_hook_for_current_state().await;
        self.restore_resume_runtime_metadata(messages).await;
        self.restore_resume_prompt_metadata(entries).await;
        self.restore_resume_prompt_state_from_source(
            source,
            &session_id.to_string(),
            persisted.instruction_epoch,
        )
        .await;
        // A captured resume is mounted before SessionStart and instruction
        // hooks run. Restore the admitted profile and epoch at that boundary,
        // including its model-only exclusions, before any hook observes it.
        self.restore_captured_conversation_profile(persisted.mode, persisted.instruction_epoch)
            .await
            .map_err(|error| error.to_string())?;
        let (model, profile) = {
            let state = self.session.lock().await;
            (state.model.clone(), state.model_profile.clone())
        };
        if let Some(selection) = metadata.reasoning_selection {
            self.restore_reasoning_selection_from_resume(&model, profile.as_deref(), selection);
        } else if model_recovered || metadata.effort.is_some() {
            self.restore_effort_from_resume(&model, profile.as_deref(), metadata.effort);
        }
        self.sync_thinking_signature_strip_flag_to_api().await;
        // Tool execution requires the host's permission transport and hook
        // runners. The post-assembly resume handshake owns that replay.
        Ok(())
    }

    /// Restore transcript-derived compaction state on an already-built runtime.
    /// Used by the CLI's remount path, which intentionally constructs the
    /// writer for the target session before adopting its history.
    pub async fn restore_resume_runtime_metadata(&self, messages: &[JsonlMessage]) {
        let history = self.session.lock().await.history.clone();
        self.restore_sdk_position(messages);
        self.prompt_runtime.install_silent_clocks(
            crate::prompt::silent_turn::restore_silent_clocks(messages, &history),
        );
        let metadata = resume_runtime_metadata(messages);
        self.restore_plan_file_slug(metadata.plan_slug.as_deref());
        restore_deferred_tool_state_from_messages(self.tools.deferral(), messages);
        self.session.lock().await.native_request_history =
            native_request_history_from_messages(messages);
        self.restore_response_usage(metadata.current_usage);
        self.restore_main_loop_latest_assistant_usage(
            metadata.main_loop_latest_assistant_usage.clone(),
        );
        // A resumed transcript is never allowed to manufacture a missing
        // prompt snapshot on its first subsequent request. Adopt the last
        // valid attachment (if any), otherwise leave prompt assembly live.
        self.prompt_runtime
            .prompt_snapshot_resume
            .store(true, std::sync::atomic::Ordering::Release);
        self.prompt_runtime
            .restore_prompt_snapshot_append_source(metadata.prompt_snapshot.as_ref());
        *self.prompt_runtime.prompt_snapshot.lock().await = metadata.prompt_snapshot;
        self.prompt_runtime
            .memory_resume_prompt_checked
            .store(false, std::sync::atomic::Ordering::Release);
        *self.prompt_runtime.prompt_snapshot_epoch.lock().await = Some(0);
        *self.prompt_runtime.context_rendering_hint.lock().await = metadata.context_rendering_hint;
        self.compaction_runtime
            .compaction_cumulative_dropped_tokens
            .store(
                metadata.cumulative_dropped_tokens,
                std::sync::atomic::Ordering::Relaxed,
            );
        *self.compaction_runtime.compaction_tracking.lock().await = metadata.compaction_tracking;
        *self
            .transcript
            .post_compact_skill_attachments
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            post_compact_skill_attachments_from_messages(messages);
        *self
            .transcript
            .model_reminder_attachments
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            model_reminder_attachments_from_messages(messages);
        self.restore_prompt_ingress_sent_sets(messages).await;
        self.restore_file_read_state().await;
    }

    /// Restore only metadata that may live off the resumable model chain.
    ///
    /// CLI resume callers first restore runtime counters from the normalized
    /// chain returned by `load_session`, then read the full routed transcript
    /// again to recover prompt snapshots and skill attachments. Re-running the
    /// full runtime projection on that raw stream would let preserved
    /// pre-compaction assistant rows overwrite the normalized current usage.
    pub async fn restore_resume_prompt_metadata(&self, messages: &[JsonlMessage]) {
        self.restore_inline_date_messages(messages).await;
        let selected = self
            .session
            .lock()
            .await
            .history
            .iter()
            .map(|message| message.id().as_uuid().to_string())
            .collect();
        let historical_fences = historical_read_fence_attachments(messages, selected);
        let historical_ids = historical_fences
            .iter()
            .map(|(id, _)| *id)
            .collect::<HashSet<_>>();
        self.restore_plan_file_slug(plan_files::plan_slug_from_messages(messages).as_deref());
        *self.prompt_runtime.context_rendering_hint.lock().await =
            context_rendering_hint_from_messages(messages);
        if let Some(snapshot) = prompt_snapshot_from_messages(messages) {
            self.prompt_runtime
                .restore_prompt_snapshot_append_source(Some(&snapshot));
            *self.prompt_runtime.prompt_snapshot.lock().await = Some(snapshot);
            self.prompt_runtime
                .memory_resume_prompt_checked
                .store(false, std::sync::atomic::Ordering::Release);
        }
        *self
            .transcript
            .post_compact_skill_attachments
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            post_compact_skill_attachments_from_messages(messages);
        *self
            .transcript
            .model_reminder_attachments
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            model_reminder_attachments_from_messages(messages)
                .into_iter()
                .filter(|(id, attachment)| {
                    file_state::start_only_paths(attachment).is_empty()
                        || historical_ids.contains(id)
                })
                .collect();
        {
            let mut state = self
                .prompt_runtime
                .read_state_map
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (_, attachment) in &historical_fences {
                for path in file_state::start_only_paths(attachment) {
                    state.mark_start_only(path);
                }
            }
        }
        self.restore_prompt_ingress_sent_sets(messages).await;
        self.restore_mod_attachment_provenance_from_messages(messages)
            .await;
    }

    /// Bind restored prompt state to the admitted profile in the same raw
    /// transcript that supplied the mounted history and metadata.
    pub async fn restore_resume_prompt_state_from_source(
        &self,
        source: &str,
        session_id: &str,
        active_epoch: u64,
    ) {
        if let Some(session) = SessionId::parse_prefixed(session_id) {
            self.restore_inline_date_metadata(
                session,
                &crate::conversation::date_context_impl::metadata_from_source(source, session),
            );
            self.restore_consumed_reminders_metadata(
                session,
                &JsonlWriter::capture_session_metadata_source(source, session_id),
            );
        }
        let (snapshot, rendering) =
            prompt_state_for_epoch_from_source(source, session_id, active_epoch);
        self.prompt_runtime
            .restore_prompt_snapshot_append_source(snapshot.as_ref());
        *self.prompt_runtime.prompt_snapshot.lock().await = snapshot;
        self.prompt_runtime
            .memory_resume_prompt_checked
            .store(false, std::sync::atomic::Ordering::Release);
        *self.prompt_runtime.prompt_snapshot_epoch.lock().await = Some(active_epoch);
        *self.prompt_runtime.context_rendering_hint.lock().await = rendering;
        self.prompt_runtime
            .prompt_snapshot_resume
            .store(true, std::sync::atomic::Ordering::Release);
    }

    async fn restore_prompt_ingress_sent_sets(&self, messages: &[JsonlMessage]) {
        let active_ids = self
            .session
            .lock()
            .await
            .history
            .iter()
            .map(ConversationMessage::id)
            .collect::<HashSet<_>>();
        let (agents, skills, versions) =
            prompt_ingress_sent_sets_from_messages(messages, &active_ids);
        *self.prompt_runtime.sent_agent_names.lock().await = agents;
        *self.prompt_runtime.sent_skill_names.lock().await = skills;
        *self.prompt_runtime.sent_skill_versions.lock().await = versions;
    }

    /// Rebuild sticky prompt-ingress and deferred-tool state after an in-place
    /// hot resume. The runtime snapshot preserves raw sidecars, while the
    /// adopted session history supplies their authoritative ordering and
    /// active-model-context filter.
    pub(crate) async fn restore_hot_resume_prompt_state(&self) {
        let history = self.session.lock().await.model_context_history();
        let attachments = self
            .transcript
            .model_reminder_attachments
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let (agents, skills, versions) =
            prompt_ingress_sent_sets_from_history(&history, &attachments);
        *self.prompt_runtime.sent_agent_names.lock().await = agents;
        *self.prompt_runtime.sent_skill_names.lock().await = skills;
        *self.prompt_runtime.sent_skill_versions.lock().await = versions;
        restore_deferred_tool_state_from_history(self.tools.deferral(), &history, &attachments);
        let active_ids = history
            .iter()
            .map(ConversationMessage::id)
            .collect::<HashSet<_>>();
        let descriptors = history.iter().filter_map(|message| {
            let id = message.id();
            let attachment = attachments.get(&id)?;
            Some((id, mod_attachment_descriptor_from_payload(attachment)?))
        });
        {
            // Session activation cleared the old catalog. Retain registrations
            // produced by accepted resumed-session hooks before this restore,
            // and rebuild historical rows from their adopted raw sidecars.
            let mut catalog = self.prompt_runtime.mod_persisted_attachments.lock().await;
            catalog.retain(|id, _| active_ids.contains(id));
            catalog.extend(descriptors);
        }
        self.restore_file_read_state().await;
        self.restore_historical_read_fences_from_sidecars();
    }

    /// Rebuild only historical file contents proven by the adopted model
    /// history. The replay never reads current disk bytes as if the model had
    /// seen them; restored entries require content verification on first use.
    pub(crate) async fn restore_file_read_state(&self) {
        let session = self.session.lock().await;
        self.restore_file_read_state_for_session(&session);
    }

    pub(crate) fn restore_file_read_state_for_session(&self, session: &SessionState) {
        self.prompt_runtime
            .prepare_read_state_restore(session.session_id);
        let attachments = self
            .transcript
            .model_reminder_attachments
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        file_state::restore_file_state(
            session,
            &self.cwd,
            &self.prompt_runtime.read_state_map,
            &attachments,
        );
    }

    /// Admission-only replay: callers have just installed this session's
    /// lineage-filtered raw sidecars. Ordinary same-session read reconstruction
    /// does not treat stale sidecars from another session as authority.
    pub(crate) fn restore_historical_read_fences_from_sidecars(&self) {
        let attachments = self
            .transcript
            .model_reminder_attachments
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut state = self
            .prompt_runtime
            .read_state_map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for attachment in attachments.values() {
            for path in file_state::start_only_paths(attachment) {
                state.mark_start_only(path);
            }
        }
    }

    async fn restore_mod_attachment_provenance_from_messages(&self, messages: &[JsonlMessage]) {
        let history_ids = self
            .session
            .lock()
            .await
            .history
            .iter()
            .map(ConversationMessage::id)
            .collect::<HashSet<_>>();
        let mut descriptors = mod_attachment_descriptors_from_messages(messages);
        descriptors.retain(|id, _| history_ids.contains(id));
        *self.prompt_runtime.mod_persisted_attachments.lock().await = descriptors;
    }

    /// Construct an orchestrator pre-populated with a replayed session.
    ///
    /// 1. Calls [`replay_session_state`] to load + validate the JSONL.
    /// 2. Constructs the orchestrator (via the existing
    ///    [`Self::new_with_streaming`]) and overrides its internal session +
    ///    `last_jsonl_uuid` with the replayed values.
    /// 3. Sets `config.resume_session_id = Some(session_id)` so downstream
    ///    code can introspect the resume status.
    ///
    /// The new appends emitted by the M5-07 writer chain off
    /// `last_jsonl_uuid` so the parent-uuid chain continues unbroken.
    #[allow(clippy::too_many_arguments)]
    pub fn with_resume(
        mut config: OrchestratorConfig,
        session_id: Uuid,
        lingxi_home: PathBuf,
        cwd_str: String,
        fs: Arc<dyn FileSystem>,
        api: Arc<dyn OrchestratorApiClient>,
        tools: Arc<ToolRegistry>,
        hooks: Arc<HookExecutor>,
        perms: Arc<dyn PermissionGate>,
        output: Arc<dyn OutputStream>,
        memory: Arc<dyn crate::prompt::MemoryHierarchyProvider>,
        cwd: std::path::PathBuf,
        jsonl_writer: Option<Arc<JsonlWriter>>,
    ) -> futures::future::BoxFuture<'static, Result<Self, ResumeError>> {
        crate::turn_loop::boxed_turn_future(|| async move {
            config.resume_session_id = Some(session_id);
            let replayed =
                replay_session_state(&lingxi_home, &cwd_str, session_id, fs.clone()).await?;
            let metadata_source = replayed
                .transcript_metadata
                .iter()
                .map(|row| {
                    row.to_json_string()
                        .map_err(|error| ResumeError::Profile(error.to_string()))
                })
                .collect::<Result<Vec<_>, _>>()?
                .join("\n");
            let fixed_profile = JsonlWriter::fixed_session_profile_from_source(
                &metadata_source,
                &session_id.to_string(),
            )
            .map_err(ResumeError::Profile)?;
            let effort_was_explicit = config.effort.is_some();
            if config.effort.is_none() {
                config.effort.clone_from(&replayed.runtime_metadata.effort);
            }

            // Re-seed dynamic-tool discovery from both surviving tool_reference
            // blocks and compact-boundary carry metadata. Scanning only boundaries
            // loses every tool discovered in a session that has not compacted yet.
            restore_deferred_tool_state_from_messages(tools.deferral(), &replayed.messages);

            let mut orch = Self::new_with_streaming(
                config,
                api,
                Arc::new(NoStreamingApiClient),
                tools,
                hooks,
                perms,
                output,
                memory,
                cwd,
            )
            .with_conversation_mode(fixed_profile.mode);
            orch.restore_prompt_suggestion_api_errors(prompt_suggestion_api_error_ids(
                &replayed.messages,
            ));
            // A transcript-inherited effort must remain inheritable if this
            // runtime later hot-resumes another session. Only the caller's
            // pre-resume launch choice pins the value.
            orch.model_runtime
                .current_effort_explicit
                .store(effort_was_explicit, std::sync::atomic::Ordering::Release);
            // Override the auto-generated session + chain pointer with the
            // replayed values. Both fields are `pub(crate)` so this is allowed
            // from a sibling module in the same crate.
            orch.session = Arc::new(Mutex::new(replayed.state));
            {
                let mut state = orch.session.lock().await;
                let recorded_model = replayed.messages.iter().any(|message| {
                    carries_human_turn_settings(message)
                        && message.message.string_at("/model").is_some_and(|model| {
                            !model.is_empty() && !(model.starts_with('<') && model.ends_with('>'))
                        })
                });
                if recorded_model {
                    // The assistant row selects the cold-resume model. A server
                    // notice may supply only the provider-profile companion, and
                    // only when its target matches that independently selected
                    // model. A notice written just before a crash cannot select a
                    // fallback route before any fallback assistant response.
                    if let Some(profile) = crate::query_model::server_session_serving_profile(
                        &state.history,
                        &state.model,
                    ) {
                        state.model_profile = profile;
                    }
                }
                let restored = crate::query_model::restore_refusal_selection(
                    &orch,
                    recorded_model.then_some(state.model.as_str()),
                    &state.history,
                    false,
                );
                if !restored {
                    state.model = orch.config.model.clone();
                    state.model_profile = None;
                }
            }
            orch.main_reports
                .reset_for_builder(orch.session.lock().await.session_id);
            orch.restore_plan_file_slug(replayed.runtime_metadata.plan_slug.as_deref());
            orch.restore_response_usage(replayed.runtime_metadata.current_usage);
            orch.restore_main_loop_latest_assistant_usage(
                replayed
                    .runtime_metadata
                    .main_loop_latest_assistant_usage
                    .clone(),
            );
            orch.sync_thinking_signature_strip_flag_to_api().await;
            orch.transcript.last_jsonl_uuid = Arc::new(Mutex::new(
                replayed.last_message_uuid.map(|u| u.to_string()),
            ));
            orch.compaction_runtime
                .compaction_cumulative_dropped_tokens
                .store(
                    replayed.runtime_metadata.cumulative_dropped_tokens,
                    std::sync::atomic::Ordering::Relaxed,
                );
            orch.compaction_runtime.compaction_tracking =
                Mutex::new(replayed.runtime_metadata.compaction_tracking);
            *orch
                .transcript
                .post_compact_skill_attachments
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                post_compact_skill_attachments_from_messages(&replayed.messages);
            *orch
                .transcript
                .model_reminder_attachments
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = {
                let mut attachments = model_reminder_attachments_from_messages(&replayed.messages);
                attachments.extend(
                    replayed
                        .runtime_metadata
                        .historical_read_fence_attachments
                        .iter()
                        .cloned(),
                );
                attachments
            };
            orch.prompt_runtime
                .prompt_snapshot_resume
                .store(true, std::sync::atomic::Ordering::Release);
            orch.prompt_runtime.restore_prompt_snapshot_append_source(
                replayed.runtime_metadata.prompt_snapshot.as_ref(),
            );
            *orch.prompt_runtime.prompt_snapshot.lock().await =
                replayed.runtime_metadata.prompt_snapshot.clone();
            *orch.prompt_runtime.prompt_snapshot_epoch.lock().await =
                replayed.runtime_metadata.prompt_snapshot_epoch;
            *orch.prompt_runtime.context_rendering_hint.lock().await =
                replayed.runtime_metadata.context_rendering_hint;
            let history = orch.session.lock().await.history.clone();
            orch.restore_consumed_reminders_metadata(
                SessionId::from_uuid(session_id),
                &replayed.transcript_metadata,
            );
            orch.restore_inline_date_metadata(
                SessionId::from_uuid(session_id),
                &replayed.transcript_metadata,
            );
            orch.prompt_runtime.install_silent_clocks(
                crate::prompt::silent_turn::restore_silent_clocks(&replayed.messages, &history),
            );
            orch.restore_mod_attachment_provenance_from_messages(&replayed.messages)
                .await;
            if let Some(writer) = jsonl_writer {
                if writer.active_path() == replayed.transcript_path {
                    *orch.transcript.last_achieved_goal.get_mut() =
                        Some(crate::conversation::LastAchievedGoal {
                            session_id: session_id.to_string(),
                            path: replayed.transcript_path,
                            status: replayed.runtime_metadata.last_achieved_goal,
                        });
                }
                orch.transcript.jsonl_writer = Some(writer);
            }
            // The metadata was captured with the same source that supplied the
            // history and prompt snapshot, even when no writer is attached.
            orch.restore_captured_conversation_profile(
                fixed_profile.mode,
                fixed_profile.instruction_epoch,
            )
            .await
            .map_err(|error| ResumeError::Profile(error.to_string()))?;
            orch.initialize_conversation_mode()
                .await
                .map_err(|error| ResumeError::Profile(error.to_string()))?;
            orch.restart_restored_goal_metrics().await;
            orch.sync_active_goal_stop_hook_for_current_state().await;
            orch.restore_file_read_state().await;
            orch.restore_historical_read_fences_from_sidecars();
            if !replayed.runtime_metadata.deferred_tools.is_empty() {
                replay_deferred_tools_after_resume(
                    &orch,
                    replayed.runtime_metadata.deferred_tools.clone(),
                )
                .await
                .map_err(|error| ResumeError::DeferredReplay(error.to_string()))?;
            }
            Ok(orch)
        })
    }
}

#[cfg(test)]
mod exact_history_string_tests {
    use super::*;

    fn run_with_large_stack<F, Fut>(build: F)
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(build());
            })
            .unwrap()
            .join()
            .unwrap();
    }

    fn native_settings_test_orchestrator(
        config: OrchestratorConfig,
        session_id: SessionId,
        cwd: &Path,
        writer: Arc<JsonlWriter>,
    ) -> ConversationOrchestrator {
        ConversationOrchestrator::new(
            config,
            Arc::new(crate::test_support::MockApiClient::new(Vec::new())),
            Arc::new(ToolRegistry::new()),
            crate::test_support::noop_hook_executor(),
            Arc::new(crate::test_support::NoOpPermissionGate),
            Arc::new(crate::test_support::MockOutputStream::new()),
            Arc::new(crate::test_support::StaticMemoryProvider::empty()),
            cwd.to_owned(),
        )
        .with_session_id(session_id)
        .with_jsonl_writer(writer)
    }

    fn parsed_jsonl_row(source: &str) -> JsonlMessage {
        let mut loaded = session::jsonl::route_lines(source);
        assert_eq!(loaded.malformed_line_count, 0);
        assert_eq!(loaded.messages_in_order.len(), 1);
        loaded.messages_in_order.pop().unwrap()
    }

    #[test]
    fn responses_phase_after_fast_tool_recovers_live_order_and_physical_tail() {
        let session = Uuid::new_v4();
        let call = Uuid::new_v4();
        let result = Uuid::new_v4();
        let phase = Uuid::new_v4();
        let logical = Uuid::new_v4();
        let rows = [
            serde_json::json!({"type":"assistant","sessionId":session,"uuid":call,"parentUuid":null,"logicalMessageId":logical,
                "message":{"role":"assistant","id":"resp_x","content":[{"type":"tool_use","id":"call_x","name":"Read","input":{}}]}}),
            serde_json::json!({"type":"user","sessionId":session,"uuid":result,"parentUuid":call,"sourceToolAssistantUUID":call,
                "message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"call_x","content":"ok"}]}}),
            serde_json::json!({"type":"assistant","sessionId":session,"uuid":phase,"parentUuid":result,"logicalMessageId":logical,"perTurnEffort":"high",
                "message":{"role":"assistant","id":"resp_x","stop_reason":"tool_use","resumable":{"cursor":"next"},"content":[{"type":"provider_content","protocol":"open_ai_responses","value":{"type":"responses_message_phase","phase":"commentary"}}]}}),
        ];
        let replay = |rows: &[serde_json::Value]| {
            let messages: Vec<_> = rows
                .iter()
                .map(|x| parsed_jsonl_row(&x.to_string()))
                .collect();
            let (state, tail) = replay_message_rows(session, &messages, true);
            assert_eq!(tail, Some(phase));
            state.history
        };
        let restored = replay(&rows);
        assert_eq!(restored.len(), 2);
        assert!(
            matches!(&restored[0],ConversationMessage::Assistant{content,..} if matches!(content.as_slice(),[ContentBlock::ToolUse{..},ContentBlock::ProviderContent{..}]))
        );
        let ConversationMessage::Assistant {
            per_turn_effort,
            stop_reason,
            resumable,
            ..
        } = &restored[0]
        else {
            unreachable!()
        };
        assert_eq!(stop_reason.as_deref(), Some("tool_use"));
        assert_eq!(
            per_turn_effort.as_ref().unwrap().string_at(""),
            Some("high")
        );
        assert_eq!(
            resumable.as_ref().unwrap().string_at("/cursor"),
            Some("next")
        );
        assert!(matches!(restored[1], ConversationMessage::User { .. }));
        for (i, path) in [
            (1, "/sourceToolAssistantUUID"),
            (1, "/message/content/0/tool_use_id"),
            (2, "/logicalMessageId"),
            (2, "/message/id"),
            (2, "/message/content/0/value/phase"),
        ] {
            let mut other = rows.clone();
            *other[i].pointer_mut(path).unwrap() = serde_json::json!("different");
            assert_eq!(replay(&other).len(), 3, "{path}");
        }
    }

    #[test]
    fn prepared_replay_can_borrow_one_routed_source_repeatedly() {
        let session_id = Uuid::parse_str("11111111-2222-3333-4444-555555555555").unwrap();
        let source = concat!(
            r#"{"type":"fixed-session-mode","sessionId":"11111111-2222-3333-4444-555555555555","sessionMode":"code","instructionEpoch":0}"#,
            "\n",
            r#"{"type":"assistant","uuid":"aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa","parentUuid":null,"sessionId":"11111111-2222-3333-4444-555555555555","message":{"id":"aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa","role":"assistant","content":[{"type":"text","text":"你好😀\ud800"}]}}"#,
        );
        let loaded = session::jsonl::route_lines(source);
        let path = PathBuf::from("/fixture/prepared-resume.jsonl");
        let first = replay_prepared_session(path.clone(), source, &loaded, session_id).unwrap();
        let second = replay_prepared_session(path.clone(), source, &loaded, session_id).unwrap();
        let checkpoint =
            project_transcript_checkpoint(path.clone(), source, &loaded, session_id).unwrap();
        let owned = replay_captured_session(
            path,
            source.to_owned(),
            session::jsonl::route_lines(source),
            session_id,
        )
        .unwrap();
        for replayed in [first, second, checkpoint] {
            assert_eq!(replayed.state.history, owned.state.history);
            assert_eq!(replayed.display_history, owned.display_history);
            assert_eq!(replayed.transcript_metadata, owned.transcript_metadata);
            assert_eq!(replayed.last_message_uuid, owned.last_message_uuid);
            assert_eq!(
                replayed.client_state_tool_results,
                owned.client_state_tool_results
            );
        }
        assert_eq!(loaded.messages_in_order.len(), 1);
        assert_eq!(loaded.malformed_line_count, 0);
    }

    fn row(role: &str, content: &str) -> JsonlMessage {
        row_with_extra(role, content, "")
    }

    fn row_with_extra(role: &str, content: &str, extra_fields: &str) -> JsonlMessage {
        let id = Uuid::new_v4();
        let source = format!(
            r#"{{"type":"{role}","uuid":"{id}","parentUuid":null,"isSidechain":false,"timestamp":"2026-10-07T12:00:00Z","cwd":"/fixture","version":"test","sessionId":"11111111-2222-3333-4444-555555555555","message":{{"id":"{id}","role":"{role}","content":{content}}}{extra}}}"#,
            extra = if extra_fields.is_empty() {
                String::new()
            } else {
                format!(",{extra_fields}")
            }
        );
        let mut loaded = session::jsonl::route_lines(&source);
        assert_eq!(loaded.malformed_line_count, 0);
        assert_eq!(loaded.messages_in_order.len(), 1);
        loaded.messages_in_order.pop().unwrap()
    }

    fn assistant_usage_row(
        row_id: Uuid,
        message_id: Uuid,
        usage: Option<&str>,
        extra_fields: &str,
    ) -> JsonlMessage {
        let usage = usage.map_or_else(String::new, |usage| format!(",\"usage\":{usage}"));
        let extra = if extra_fields.is_empty() {
            String::new()
        } else {
            format!(",{extra_fields}")
        };
        let source = format!(
            r#"{{"type":"assistant","uuid":"{row_id}","parentUuid":null,"isSidechain":false,"timestamp":"2026-10-07T12:00:00Z","cwd":"/fixture","version":"test","sessionId":"11111111-2222-3333-4444-555555555555","message":{{"id":"{message_id}","model":"claude-opus-5","role":"assistant","content":[{{"type":"text","text":"answer"}}]{usage}}}{extra}}}"#
        );
        let mut loaded = session::jsonl::route_lines(&source);
        assert_eq!(loaded.malformed_line_count, 0);
        assert_eq!(loaded.messages_in_order.len(), 1);
        loaded.messages_in_order.pop().unwrap()
    }

    #[test]
    fn native_plan_usage_uses_latest_assistant_and_strict_200k_context_boundary() {
        let older_id = Uuid::new_v4();
        let older = assistant_usage_row(
            Uuid::new_v4(),
            older_id,
            Some(r#"{"input_tokens":250001,"output_tokens":0}"#),
            "",
        );
        let latest_id = Uuid::new_v4();
        let latest = assistant_usage_row(
            Uuid::new_v4(),
            latest_id,
            Some(
                r#"{"input_tokens":170000,"cache_creation_input_tokens":10000,"cache_read_input_tokens":10000,"output_tokens":10000}"#,
            ),
            "",
        );
        let snapshot = main_loop_latest_assistant_usage_from_messages(&[older.clone(), latest])
            .expect("latest assistant usage");
        assert_eq!(snapshot.message_id, MessageId::from_uuid(latest_id));
        assert_eq!(snapshot.context_tokens, 200_000.0);
        assert_ne!(
            snapshot.context_tokens.partial_cmp(&200_000.0),
            Some(std::cmp::Ordering::Greater)
        );

        let over_id = Uuid::new_v4();
        let over = assistant_usage_row(
            Uuid::new_v4(),
            over_id,
            Some(
                r#"{"input_tokens":170000,"cache_creation_input_tokens":10000,"cache_read_input_tokens":10000,"output_tokens":10001}"#,
            ),
            "",
        );
        let snapshot = main_loop_latest_assistant_usage_from_messages(&[older, over])
            .expect("latest assistant usage");
        assert_eq!(snapshot.message_id, MessageId::from_uuid(over_id));
        assert_eq!(snapshot.context_tokens, 200_001.0);
        assert!(snapshot.context_tokens > 200_000.0);
    }

    #[test]
    fn native_358_resumed_task_and_agent_result_content_bytes() {
        use llm_runtime::convert::{
            append_anthropic_tool_result_reminder, AnthropicToolResultReminderSuffix,
        };
        let rows = session::jsonl::route_lines(include_str!(
            "../../../scripts/tests/fixtures/lifecycle_358.jsonl"
        ));
        let expected = include_str!("../../../scripts/tests/fixtures/resumed_results_358.jsonl");
        let mut wires = expected.lines();
        let mut count = 0;
        for row in rows
            .messages_in_order
            .iter()
            .filter(|m| m.tool_use_result_projection.is_some())
        {
            let wire = Utf16JsonProjection::parse(wires.next().unwrap()).unwrap();
            let mut messages = state_from_messages(
                Uuid::parse_str(&row.session_id).unwrap(),
                std::slice::from_ref(row),
            )
            .history;
            let id = MessageId::new();
            let reminder = "<system-reminder>\n<total_tokens>14999890 tokens left</total_tokens>\n</system-reminder>";
            messages.push(ConversationMessage::user_meta(id, reminder.into()));
            let suffix = AnthropicToolResultReminderSuffix {
                tool_use_id: lingxi_core::types::ToolUseId::from(
                    wire.string_at("/tool_use_id").unwrap(),
                ),
                reminder_message_id: id,
                text: reminder.into(),
            };
            assert!(append_anthropic_tool_result_reminder(
                &mut messages,
                &suffix
            ));
            assert_eq!(messages.len(), 1);
            let ConversationMessage::User { content, .. } = &messages[0] else {
                panic!("expected result")
            };
            let ContentBlock::ToolResult {
                content,
                content_blocks,
                ..
            } = &content[0]
            else {
                panic!("expected tool result")
            };
            assert_eq!(
                content_blocks
                    .as_ref()
                    .unwrap_or(content)
                    .to_json_string()
                    .unwrap(),
                wire.subprojection("/content")
                    .unwrap()
                    .to_json_string()
                    .unwrap()
            );
            count += 1;
        }
        assert_eq!(count, 12);
        assert!(wires.next().is_none());
    }

    #[test]
    fn native_358_cold_resume_wraps_only_standalone_task_turns() {
        let rows = session::jsonl::route_lines(include_str!(
            "../../../scripts/tests/fixtures/lifecycle_358.jsonl"
        ));
        let mut row = rows
            .messages_in_order
            .into_iter()
            .find(is_session_task_turn)
            .unwrap();
        let session_id = Uuid::parse_str(&row.session_id).unwrap();
        let wire: Value = serde_json::from_str(include_str!(
            "../../../scripts/tests/fixtures/notification_358.json"
        ))
        .unwrap();
        let restored = state_from_messages(session_id, std::slice::from_ref(&row));
        assert!(matches!(
            restored.history[0],
            ConversationMessage::User { is_meta: true, .. }
        ));
        assert_eq!(
            restored.history[0].text_content(),
            wire["wire"].as_str().unwrap()
        );
        row.origin_projection = None;
        let ordinary = state_from_messages(session_id, std::slice::from_ref(&row));
        assert!(matches!(
            ordinary.history[0],
            ConversationMessage::User { is_meta: false, .. }
        ));
        assert_eq!(
            ordinary.history[0].text_content(),
            row.message.string_at("/content").unwrap()
        );
    }

    #[test]
    fn cold_resume_retains_scalar_user_source_shape_beside_exact_text() {
        let scalar = parsed_jsonl_row(
            r#"{"type":"user","uuid":"11111111-1111-4111-8111-111111111111","parentUuid":null,"sessionId":"33333333-3333-4333-8333-333333333333","timestamp":"2026-11-09T00:00:00.000Z","cwd":"/fixture","message":{"role":"user","content":"\ud800A\udc00"}}"#,
        );
        let array = parsed_jsonl_row(
            r#"{"type":"user","uuid":"22222222-2222-4222-8222-222222222222","parentUuid":"11111111-1111-4111-8111-111111111111","sessionId":"33333333-3333-4333-8333-333333333333","timestamp":"2026-11-09T00:00:01.000Z","cwd":"/fixture","message":{"role":"user","content":[{"type":"text","text":"\ud800A\udc00"}]}}"#,
        );
        let rows = [scalar, array];
        let state = state_from_messages(
            Uuid::parse_str("33333333-3333-4333-8333-333333333333").unwrap(),
            &rows,
        );
        let scalar_id = MessageId::from_uuid(Uuid::parse_str(&rows[0].uuid).unwrap());
        let array_id = MessageId::from_uuid(Uuid::parse_str(&rows[1].uuid).unwrap());
        assert_eq!(
            state.native_request_history.scalar_user_content_ids,
            HashSet::from([scalar_id])
        );
        assert!(!state
            .native_request_history
            .scalar_user_content_ids
            .contains(&array_id));
        assert_eq!(state.history.len(), 2);
        for message in state.history {
            let ConversationMessage::User { content, .. } = message else {
                panic!("expected a restored user row");
            };
            assert!(
                matches!(content.as_slice(), [ContentBlock::TextJsUtf16 { utf16_code_units, .. }]
                if utf16_code_units.as_slice() == [0xd800, 65, 0xdc00])
            );
        }

        let mut later_array = rows[1].clone();
        later_array.uuid.clone_from(&rows[0].uuid);
        let metadata = native_request_history_from_messages(&[rows[0].clone(), later_array]);
        assert!(
            metadata.scalar_user_content_ids.is_empty(),
            "a later array source with the same UUID replaces earlier scalar provenance"
        );
    }

    #[test]
    fn native_request_history_restores_outer_placement_exact_zce_and_user_task_delivery() {
        let assistant = parsed_jsonl_row(
            r#"{"type":"assistant","uuid":"11111111-1111-4111-8111-111111111111","parentUuid":null,"isSidechain":false,"timestamp":"2026-10-07T12:00:00Z","cwd":"/fixture","version":"test","sessionId":"22222222-2222-4222-8222-222222222222","message":{"id":"33333333-3333-4333-8333-333333333333","role":"assistant","model":"<synthetic>","content":[{"type":"text","text":"No response requested."}]}}"#,
        );
        let attachment = parsed_jsonl_row(
            r#"{"type":"attachment","uuid":"44444444-4444-4444-8444-444444444444","parentUuid":null,"isSidechain":false,"timestamp":"2026-10-07T12:00:00Z","cwd":"/fixture","version":"test","sessionId":"22222222-2222-4222-8222-222222222222","message":null,"attachment":{"type":"environment"},"placement":"before_closing_line"}"#,
        );
        let user = parsed_jsonl_row(
            r#"{"type":"user","uuid":"55555555-5555-4555-8555-555555555555","parentUuid":null,"isSidechain":false,"timestamp":"2026-10-07T12:00:00Z","cwd":"/fixture","version":"test","sessionId":"22222222-2222-4222-8222-222222222222","message":{"role":"user","content":[]},"taskDelivery":{"taskId":"r12345678","status":"completed"},"verifiedSlackHumanTurn":false,"promptSource":null,"toolUseResult":null}"#,
        );
        let slack_verified = parsed_jsonl_row(
            r#"{"type":"user","uuid":"66666666-6666-4666-8666-666666666666","parentUuid":null,"isSidechain":false,"timestamp":"2026-10-07T12:00:00Z","cwd":"/fixture","version":"test","sessionId":"22222222-2222-4222-8222-222222222222","message":{"role":"user","content":[]},"verifiedSlackHumanTurn":true,"promptSource":false}"#,
        );
        let slack_null = parsed_jsonl_row(
            r#"{"type":"user","uuid":"99999999-9999-4999-8999-999999999999","parentUuid":null,"isSidechain":false,"timestamp":"2026-10-07T12:00:00Z","cwd":"/fixture","version":"test","sessionId":"22222222-2222-4222-8222-222222222222","message":{"role":"user","content":[]},"verifiedSlackHumanTurn":null}"#,
        );
        let absent_envelope = parsed_jsonl_row(
            r#"{"type":"user","uuid":"77777777-7777-4777-8777-777777777777","parentUuid":null,"isSidechain":false,"timestamp":"2026-10-07T12:00:00Z","cwd":"/fixture","version":"test","sessionId":"22222222-2222-4222-8222-222222222222","message":{"role":"user","content":[]}}"#,
        );
        let metadata = native_request_history_from_messages(&[
            assistant,
            attachment,
            user,
            slack_verified,
            slack_null,
            absent_envelope,
        ]);
        assert_eq!(
            metadata.synthetic_closing_ids,
            HashSet::from([MessageId::from_uuid(
                Uuid::parse_str("33333333-3333-4333-8333-333333333333").unwrap()
            )])
        );
        assert_eq!(
            metadata.before_closing_line_ids,
            HashSet::from([MessageId::from_uuid(
                Uuid::parse_str("44444444-4444-4444-8444-444444444444").unwrap()
            )])
        );
        let user_id =
            MessageId::from_uuid(Uuid::parse_str("55555555-5555-4555-8555-555555555555").unwrap());
        assert_eq!(
            metadata.task_deliveries[&user_id].string_at("/taskId"),
            Some("r12345678")
        );
        assert_eq!(
            metadata.task_deliveries[&user_id].string_at("/status"),
            Some("completed")
        );
        let user_envelope = &metadata.task_delivery_envelopes[&user_id];
        assert_eq!(
            user_envelope
                .verified_slack_human_turn
                .as_ref()
                .and_then(|value| value.at_pointer("")?.as_bool()),
            Some(false),
            "false remains present but does not equal Native's strict-true exclusion"
        );
        assert!(user_envelope
            .prompt_source
            .as_ref()
            .unwrap()
            .at_pointer("")
            .unwrap()
            .is_null());
        assert!(user_envelope
            .tool_use_result
            .as_ref()
            .unwrap()
            .at_pointer("")
            .unwrap()
            .is_null());
        let slack_id =
            MessageId::from_uuid(Uuid::parse_str("66666666-6666-4666-8666-666666666666").unwrap());
        assert_eq!(
            metadata.task_delivery_envelopes[&slack_id]
                .verified_slack_human_turn
                .as_ref()
                .and_then(|value| value.at_pointer("")?.as_bool()),
            Some(true)
        );
        let slack_null_id =
            MessageId::from_uuid(Uuid::parse_str("99999999-9999-4999-8999-999999999999").unwrap());
        assert!(metadata.task_delivery_envelopes[&slack_null_id]
            .verified_slack_human_turn
            .as_ref()
            .unwrap()
            .at_pointer("")
            .unwrap()
            .is_null());
        let absent_id =
            MessageId::from_uuid(Uuid::parse_str("77777777-7777-4777-8777-777777777777").unwrap());
        assert!(!metadata.task_delivery_envelopes.contains_key(&absent_id));
    }

    #[test]
    fn native_origin_absence_and_null_survive_cold_hydration() {
        let explicit_null = parsed_jsonl_row(
            r#"{"type":"user","uuid":"aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa","parentUuid":null,"isSidechain":false,"timestamp":"2026-10-07T12:00:00Z","cwd":"/fixture","version":"test","sessionId":"22222222-2222-4222-8222-222222222222","message":{"role":"user","content":[]},"origin":null}"#,
        );
        let absent = parsed_jsonl_row(
            r#"{"type":"user","uuid":"bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb","parentUuid":null,"isSidechain":false,"timestamp":"2026-10-07T12:00:00Z","cwd":"/fixture","version":"test","sessionId":"22222222-2222-4222-8222-222222222222","message":{"role":"user","content":[]}}"#,
        );
        let (state, _, _) = build_state_from_jsonl(
            Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap(),
            &[explicit_null, absent],
        );
        let ConversationMessage::User { origin: null, .. } = &state.history[0] else {
            panic!("first cold row is a user message")
        };
        assert!(null.as_ref().unwrap().at_pointer("").unwrap().is_null());
        let ConversationMessage::User { origin: absent, .. } = &state.history[1] else {
            panic!("second cold row is a user message")
        };
        assert!(absent.is_none());
    }

    #[test]
    fn shutdown_interruption_metadata_and_utf16_content_survive_cold_hydration() {
        let shutdown = parsed_jsonl_row(
            r#"{"type":"user","uuid":"aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa","parentUuid":null,"isSidechain":false,"timestamp":"2026-10-07T12:00:00Z","cwd":"/fixture","version":"test","sessionId":"22222222-2222-4222-8222-222222222222","message":{"role":"user","content":[{"type":"text","text":"A\ud800B"}]},"interruptedByShutdown":true}"#,
        );
        let explicit_false = parsed_jsonl_row(
            r#"{"type":"user","uuid":"bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb","parentUuid":null,"isSidechain":false,"timestamp":"2026-10-07T12:00:01Z","cwd":"/fixture","version":"test","sessionId":"22222222-2222-4222-8222-222222222222","message":{"role":"user","content":[]},"interruptedByShutdown":false}"#,
        );
        let absent = parsed_jsonl_row(
            r#"{"type":"user","uuid":"cccccccc-cccc-4ccc-8ccc-cccccccccccc","parentUuid":null,"isSidechain":false,"timestamp":"2026-10-07T12:00:02Z","cwd":"/fixture","version":"test","sessionId":"22222222-2222-4222-8222-222222222222","message":{"role":"user","content":[]}}"#,
        );
        let refused = parsed_jsonl_row(
            r#"{"type":"user","uuid":"dddddddd-dddd-4ddd-8ddd-dddddddddddd","parentUuid":null,"isSidechain":false,"timestamp":"2026-10-07T12:00:03Z","cwd":"/fixture","version":"test","sessionId":"22222222-2222-4222-8222-222222222222","message":{"role":"user","content":[{"type":"text","text":"retry"}]},"refusedMessageId":"A\ud800B"}"#,
        );
        let state = state_from_messages(
            Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap(),
            &[shutdown, explicit_false, absent, refused],
        );
        let ConversationMessage::User {
            content,
            interrupted_by_shutdown: Some(true),
            ..
        } = &state.history[0]
        else {
            panic!("shutdown marker must hydrate with its flag")
        };
        let ContentBlock::TextJsUtf16 {
            utf16_code_units, ..
        } = &content[0]
        else {
            panic!("the transcript must retain the exact UTF-16 carrier")
        };
        assert_eq!(utf16_code_units, &[0x0041, 0xd800, 0x0042]);
        assert!(matches!(
            &state.history[1],
            ConversationMessage::User {
                interrupted_by_shutdown: Some(false),
                ..
            }
        ));
        assert!(matches!(
            &state.history[2],
            ConversationMessage::User {
                interrupted_by_shutdown: None,
                refused_message_id: None,
                ..
            }
        ));
        let ConversationMessage::User {
            refused_message_id: Some(refused_message_id),
            ..
        } = &state.history[3]
        else {
            panic!("refusal nudge id must hydrate as source-preserving user metadata")
        };
        assert_eq!(
            refused_message_id.string_units(""),
            Some(vec![65, 0xd800, 66])
        );
    }

    #[test]
    fn memory_358_cold_resume_recognizes_only_the_two_typed_toggle_notices() {
        let captures: Value = serde_json::from_str(include_str!(
            "../../../scripts/tests/fixtures/memory_toggle_358.json"
        ))
        .unwrap();
        let mut checked = 0;
        for turn in captures["cases"][0]["turns"].as_array().unwrap() {
            if turn["attachment"].is_null() {
                continue;
            }
            let session = Uuid::new_v4();
            let id = Uuid::new_v4();
            let mut attachment = turn["attachment"].clone();
            let row = hook_attachment_row(session, id, attachment.clone());
            let message = hook_attachment_message_for_api(&row, id).unwrap();
            assert_eq!(message.id(), MessageId::from_uuid(id));
            assert_eq!(message.text_content() + "\n", turn["notice"]["text"]);
            attachment["autoMemory"] = Value::Bool(!attachment["autoMemory"].as_bool().unwrap());
            let invalid = hook_attachment_row(session, id, attachment);
            assert!(hook_attachment_message_for_api(&invalid, id).is_none());
            checked += 1;
        }
        assert_eq!(checked, 2);
    }

    #[test]
    fn deferred_tools_delta_cold_resume_uses_rendered_cache_and_keeps_raw_placement() {
        let row = parsed_jsonl_row(
            r#"{"type":"attachment","uuid":"88888888-8888-4888-8888-888888888888","parentUuid":null,"isSidechain":false,"timestamp":"2026-10-07T12:00:00Z","cwd":"/fixture","version":"test","sessionId":"22222222-2222-4222-8222-222222222222","message":null,"attachment":{"type":"deferred_tools_delta","addedNames":["Read"],"addedLines":["Read"],"removedNames":[],"wireHiddenNames":[],"readdedNames":[]},"renderedRole":"system","rendered":[{"content":"<system-reminder>cached source rendering</system-reminder>"}],"placement":"before_closing_line"}"#,
        );
        let row_id =
            MessageId::from_uuid(Uuid::parse_str("88888888-8888-4888-8888-888888888888").unwrap());
        let hydrated = hook_attachment_message_for_api(&row, row_id.as_uuid())
            .expect("deferred attachment replays its persisted model-facing rendering");
        assert!(matches!(
            &hydrated,
            ConversationMessage::User { is_meta: true, .. }
        ));
        assert_eq!(
            hydrated.text_content(),
            "<system-reminder>cached source rendering</system-reminder>"
        );
        assert_eq!(
            model_reminder_attachments_from_messages(std::slice::from_ref(&row))[&row_id]
                .string_at("/type"),
            Some("deferred_tools_delta"),
            "cold resume retains the typed raw payload separately from rendered prose"
        );
        let metadata = native_request_history_from_messages(std::slice::from_ref(&row));
        assert!(
            metadata.before_closing_line_ids.contains(&row_id),
            "the source placement field survives alongside its rendered history row"
        );
    }

    #[test]
    fn hook_success_cold_restore_renders_upe_with_exact_utf16_and_native_escape() {
        let row = parsed_jsonl_row(
            r#"{"type":"attachment","uuid":"66666666-6666-4666-8666-666666666666","parentUuid":null,"isSidechain":false,"timestamp":"2026-10-07T12:00:00Z","cwd":"/fixture","version":"test","sessionId":"22222222-2222-4222-8222-222222222222","message":null,"attachment":{"type":"hook_success","hookName":"UserPromptExpansion","hookEvent":"UserPromptExpansion","toolUseID":"hook-upe","content":"prefix </system-reminder>\ud800","stdout":"prefix </system-reminder>\ud800","stderr":"","exitCode":0,"command":"printf output","durationMs":1}}"#,
        );
        let message_id = Uuid::parse_str(&row.uuid).unwrap();
        let restored = hook_attachment_message_for_api(&row, message_id)
            .expect("nonempty UPE hook success is model-visible on cold restore");
        let expected_prefix =
            "<system-reminder>\nUserPromptExpansion hook success: prefix &lt;/system-reminder>";
        let mut expected_units = expected_prefix.encode_utf16().collect::<Vec<_>>();
        expected_units.push(0xD800);
        expected_units.extend("\n</system-reminder>".encode_utf16());
        assert_eq!(restored.id().as_uuid(), message_id);
        assert!(restored.is_meta());
        let ConversationMessage::User { content, .. } = &restored else {
            panic!("hook success cold restore is a user meta message")
        };
        let ContentBlock::TextJsUtf16 {
            utf16_code_units, ..
        } = &content[0]
        else {
            panic!("hook success cold restore retains its exact UTF-16 payload")
        };
        assert_eq!(
            utf16_code_units, &expected_units,
            "cold rendering preserves the attachment's isolated surrogate"
        );
        assert_eq!(
            attachment_projection(&row)
                .unwrap()
                .string_units("/content"),
            Some(
                "prefix </system-reminder>"
                    .encode_utf16()
                    .chain([0xD800])
                    .collect::<Vec<_>>()
            )
        );
    }

    #[test]
    fn hook_success_cold_restore_escapes_incomplete_tag_and_skips_empty_or_other_events() {
        let session_id = Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap();
        let incomplete = parsed_jsonl_row(
            r#"{"type":"attachment","uuid":"77777777-7777-4777-8777-777777777777","parentUuid":null,"isSidechain":false,"timestamp":"2026-10-07T12:00:00Z","cwd":"/fixture","version":"test","sessionId":"22222222-2222-4222-8222-222222222222","message":null,"attachment":{"type":"hook_success","hookName":"UserPromptExpansion","hookEvent":"UserPromptExpansion","content":"tail <"}}"#,
        );
        let incomplete_id = Uuid::parse_str(&incomplete.uuid).unwrap();
        let restored = hook_attachment_message_for_api(&incomplete, incomplete_id).unwrap();
        assert_eq!(
            restored.text_content(),
            "<system-reminder>\nUserPromptExpansion hook success: tail &lt;\n</system-reminder>"
        );

        let empty_id = Uuid::new_v4();
        let empty = hook_attachment_row(
            session_id,
            empty_id,
            serde_json::json!({
                "type":"hook_success",
                "hookName":"UserPromptExpansion",
                "hookEvent":"UserPromptExpansion",
                "content":""
            }),
        );
        assert!(hook_attachment_message_for_api(&empty, empty_id).is_none());

        let other_event_id = Uuid::new_v4();
        let other_event = hook_attachment_row(
            session_id,
            other_event_id,
            serde_json::json!({
                "type":"hook_success",
                "hookName":"PostToolUse:Bash",
                "hookEvent":"PostToolUse",
                "content":"visible only for its native renderer"
            }),
        );
        assert!(hook_attachment_message_for_api(&other_event, other_event_id).is_none());
    }

    #[test]
    fn hook_success_escape_uses_native_js_whitespace_for_utf16_text() {
        let session_id = Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap();
        let id = Uuid::new_v4();
        let row = hook_attachment_row(
            session_id,
            id,
            serde_json::json!({
                "type":"hook_success",
                "hookName":"UserPromptExpansion",
                "hookEvent":"UserPromptExpansion",
                "content":"BOM </\u{FEFF}SYSTEM-REMINDER> NEL </\u{0085}system-reminder> ZWSP </\u{200B}system-reminder> suffix </system-reminderx> middle <\u{FEFF}/ + <\u{0085}/"
            }),
        );
        let message = hook_attachment_message_for_api(&row, id).unwrap();
        assert_eq!(
            message.text_content(),
            // Native Xst's `\\s` lookahead is Unicode ECMAScript whitespace:
            // BOM matches, while NEL and ZWSP do not. Native aE's second
            // replacement is end-anchored, so the middle `<BOM/` is untouched.
            // Source: helper chunk src_190631345.js local 44006 (Xst), main
            // src_194447854.js local 619111 (aE), binary 2.1.295.
            "<system-reminder>\nUserPromptExpansion hook success: BOM &lt;/\u{FEFF}SYSTEM-REMINDER> NEL </\u{0085}system-reminder> ZWSP </\u{200B}system-reminder> suffix </system-reminderx> middle <\u{FEFF}/ + <\u{0085}/\n</system-reminder>"
        );

        let trailing_id = Uuid::new_v4();
        let trailing = hook_attachment_row(
            session_id,
            trailing_id,
            serde_json::json!({
                "type":"hook_success",
                "hookName":"UserPromptExpansion",
                "hookEvent":"UserPromptExpansion",
                "content":"tail <\u{FEFF}/"
            }),
        );
        let trailing_message = hook_attachment_message_for_api(&trailing, trailing_id).unwrap();
        assert_eq!(
            trailing_message.text_content(),
            "<system-reminder>\nUserPromptExpansion hook success: tail &lt;\u{FEFF}/\n</system-reminder>",
            "Native aE escapes an incomplete tag only when its slash and trailing whitespace reach the end of the body"
        );
    }

    #[test]
    fn mcp_dropped_tools_delta_cold_resume_uses_rendered_cache_and_keeps_raw_placement() {
        let row = parsed_jsonl_row(
            r#"{"type":"attachment","uuid":"eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee","parentUuid":null,"isSidechain":false,"timestamp":"2026-10-07T12:00:00Z","cwd":"/fixture","version":"test","sessionId":"22222222-2222-4222-8222-222222222222","message":null,"attachment":{"type":"mcp_dropped_tools_delta","addedEntries":["mcp__fixture__run"]},"renderedRole":"system","rendered":[{"content":"<system-reminder>cached unavailable MCP tools rendering</system-reminder>"}],"placement":"before_closing_line"}"#,
        );
        let row_id =
            MessageId::from_uuid(Uuid::parse_str("eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee").unwrap());
        let hydrated = hook_attachment_message_for_api(&row, row_id.as_uuid())
            .expect("dropped MCP tools replay their persisted model-facing rendering");
        assert!(matches!(
            &hydrated,
            ConversationMessage::User { is_meta: true, .. }
        ));
        assert_eq!(
            hydrated.text_content(),
            "<system-reminder>cached unavailable MCP tools rendering</system-reminder>"
        );
        assert_eq!(
            model_reminder_attachments_from_messages(std::slice::from_ref(&row))[&row_id]
                .string_at("/type"),
            Some("mcp_dropped_tools_delta"),
            "cold resume retains the raw typed payload beside rendered prose"
        );
        let metadata = native_request_history_from_messages(std::slice::from_ref(&row));
        assert!(
            metadata.before_closing_line_ids.contains(&row_id),
            "source placement survives with the cold model-history row"
        );
    }

    #[test]
    fn auto_mode_and_exit_cold_restore_cached_meta_rows_with_source_identity_and_utf16() {
        let session_id = Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap();
        let active_id = Uuid::parse_str("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa").unwrap();
        let exit_id = Uuid::parse_str("bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb").unwrap();
        let before = row("user", r#"[{"type":"text","text":"before"}]"#);
        let active = parsed_jsonl_row(
            r#"{"type":"attachment","uuid":"aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa","parentUuid":null,"isSidechain":false,"timestamp":"2026-10-07T12:00:00Z","cwd":"/fixture","version":"test","sessionId":"22222222-2222-4222-8222-222222222222","message":null,"attachment":{"type":"auto_mode","steerOnly":false,"rawOnly":"must not be rendered from payload"},"renderedRole":"system","rendered":[{"content":"cached active auto mode \ud800"}]}"#,
        );
        let exit = parsed_jsonl_row(
            r#"{"type":"attachment","uuid":"bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb","parentUuid":null,"isSidechain":false,"timestamp":"2026-10-07T12:00:01Z","cwd":"/fixture","version":"test","sessionId":"22222222-2222-4222-8222-222222222222","message":null,"attachment":{"type":"auto_mode_exit","bashFirst":true,"steerOnly":false},"renderedRole":"system","rendered":[{"content":"cached auto mode exit"}]}"#,
        );
        let after = row("user", r#"[{"type":"text","text":"after"}]"#);
        let rows = [before, active, exit, after];

        let state = state_from_messages(session_id, &rows);
        assert_eq!(state.history.len(), 4);
        let before_id = Uuid::parse_str(&rows[0].uuid).unwrap();
        let after_id = Uuid::parse_str(&rows[3].uuid).unwrap();
        assert_eq!(state.history[0].id().as_uuid(), before_id);
        assert_eq!(state.history[1].id().as_uuid(), active_id);
        assert_eq!(state.history[2].id().as_uuid(), exit_id);
        assert_eq!(state.history[3].id().as_uuid(), after_id);

        let ConversationMessage::User {
            content: active_content,
            is_meta: true,
            ..
        } = &state.history[1]
        else {
            panic!("auto_mode restores as a model-visible meta user row")
        };
        let ContentBlock::TextJsUtf16 {
            utf16_code_units: active_units,
            ..
        } = &active_content[0]
        else {
            panic!("auto_mode restores the cached rendered UTF-16 block")
        };
        assert_eq!(
            active_units,
            &"cached active auto mode "
                .encode_utf16()
                .chain([0xd800])
                .collect::<Vec<_>>(),
            "cold restore preserves the cached lone-surrogate code unit"
        );
        assert_eq!(
            state.history[1].text_content(),
            "cached active auto mode \u{fffd}"
        );
        assert_eq!(state.history[2].text_content(), "cached auto mode exit");
        assert!(state.history[2].is_meta());

        // The sidecar still carries source state by the same identities used
        // by the restored history rows; later Native policy production can
        // distinguish active mode from its explicit exit without parsing text.
        let sidecars = model_reminder_attachments_from_messages(&rows);
        assert_eq!(
            sidecars[&MessageId::from_uuid(active_id)].string_at("/type"),
            Some("auto_mode")
        );
        assert_eq!(
            sidecars[&MessageId::from_uuid(active_id)].string_at("/rawOnly"),
            Some("must not be rendered from payload")
        );
        assert_eq!(
            sidecars[&MessageId::from_uuid(exit_id)].string_at("/type"),
            Some("auto_mode_exit")
        );
    }

    #[test]
    fn auto_mode_cold_restore_does_not_invent_rows_without_nonempty_rendered_cache() {
        let session_id = Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap();
        let missing_id = Uuid::parse_str("cccccccc-cccc-4ccc-8ccc-cccccccccccc").unwrap();
        let empty_id = Uuid::parse_str("dddddddd-dddd-4ddd-8ddd-dddddddddddd").unwrap();
        let invalid_role_id = Uuid::parse_str("eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeef").unwrap();
        let missing_cache = parsed_jsonl_row(
            r#"{"type":"attachment","uuid":"cccccccc-cccc-4ccc-8ccc-cccccccccccc","parentUuid":null,"isSidechain":false,"timestamp":"2026-10-07T12:00:00Z","cwd":"/fixture","version":"test","sessionId":"22222222-2222-4222-8222-222222222222","message":null,"attachment":{"type":"auto_mode","steerOnly":false}}"#,
        );
        let empty_cache = parsed_jsonl_row(
            r#"{"type":"attachment","uuid":"dddddddd-dddd-4ddd-8ddd-dddddddddddd","parentUuid":null,"isSidechain":false,"timestamp":"2026-10-07T12:00:01Z","cwd":"/fixture","version":"test","sessionId":"22222222-2222-4222-8222-222222222222","message":null,"attachment":{"type":"auto_mode_exit","bashFirst":true},"renderedRole":"system","rendered":[{"content":""}]}"#,
        );
        let invalid_role = parsed_jsonl_row(
            r#"{"type":"attachment","uuid":"eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeef","parentUuid":null,"isSidechain":false,"timestamp":"2026-10-07T12:00:02Z","cwd":"/fixture","version":"test","sessionId":"22222222-2222-4222-8222-222222222222","message":null,"attachment":{"type":"auto_mode_exit","bashFirst":true},"renderedRole":"assistant","rendered":[{"content":"must not be projected as an assistant row"}]}"#,
        );
        let rows = [missing_cache, empty_cache, invalid_role];

        let state = state_from_messages(session_id, &rows);
        assert!(
            state.history.is_empty(),
            "invalid or empty caches create no model context"
        );
        let sidecars = model_reminder_attachments_from_messages(&rows);
        for id in [missing_id, empty_id, invalid_role_id] {
            assert!(
                sidecars.contains_key(&MessageId::from_uuid(id)),
                "raw auto-mode state remains available as a sidecar even when it has no renderable model row"
            );
        }
        assert!(hook_attachment_message_for_api(&rows[0], missing_id).is_none());
        assert!(hook_attachment_message_for_api(&rows[1], empty_id).is_none());
        assert!(hook_attachment_message_for_api(&rows[2], invalid_role_id).is_none());
    }

    #[test]
    fn native_settings_rows_rehydrate_through_cold_fork_and_reset_without_duplicate() {
        run_with_large_stack(|| async {
            use lingxi_core::host::NativeSettingsAgentContext;
            use lingxi_core::types::utf16_json::Utf16JsonProjection as Source;
            use platform_posix::fs::PosixFileSystem;
            use session::jsonl::{reader::JsonlReader, writer::JsonlWriter};
            use std::sync::Arc;

            let temp = tempfile::tempdir().unwrap();
            let root = std::fs::canonicalize(temp.path()).unwrap();
            let cwd = root.join("project");
            let home = root.join("home");
            std::fs::create_dir_all(&cwd).unwrap();
            std::fs::create_dir_all(&home).unwrap();
            let cwd_string = cwd.to_string_lossy().into_owned();
            let fs = Arc::new(PosixFileSystem::new(root.clone()))
                as Arc<dyn lingxi_core::host::FileSystem>;
            let session_id = SessionId::new();
            let transcript = session::jsonl::path::session_path(
                &home,
                &cwd_string,
                &session_id.as_uuid().to_string(),
            );
            std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
            let writer = Arc::new(JsonlWriter::new(transcript.clone(), fs.clone()));
            let style = Source::parse(r#""Concise""#).unwrap();
            let language = Source::parse(r#""English\ud800""#).unwrap();
            let mut config = OrchestratorConfig::default();
            config.output_style = Some(style.clone());
            config.language = Some(language.clone());

            let absent = native_settings_test_orchestrator(
                OrchestratorConfig::default(),
                SessionId::new(),
                &cwd,
                writer.clone(),
            );
            assert!(
                absent
                    .native_settings_prompt_ingress_attachments(&[])
                    .await
                    .is_empty(),
                "absent current values do not manufacture initial null rows"
            );

            let first =
                native_settings_test_orchestrator(config.clone(), session_id, &cwd, writer.clone());
            first.initialize_conversation_mode().await.unwrap();
            let user_prompt = ConversationMessage::user(MessageId::new(), "start".into());
            first.session.lock().await.history.push(user_prompt.clone());
            first.persist_message_to_jsonl(&user_prompt).await;
            let initial_history = first.session.lock().await.history.clone();
            let initial_rows = first
                .native_settings_prompt_ingress_attachments(&initial_history)
                .await;
            assert_eq!(
                initial_rows
                    .iter()
                    .filter_map(|row| row.payload.string_at("/type"))
                    .collect::<Vec<_>>(),
                ["output_style_instructions", "language"],
                "the real settings producer keeps Native's style-then-language order"
            );
            for row in &initial_rows {
                first.persist_prompt_ingress_reminder(row).await;
            }
            let original_attachment_rows = JsonlReader::new(transcript.clone(), fs.clone())
                .read_all()
                .await
                .unwrap()
                .into_iter()
                .filter(|row| {
                    row.message_type == "attachment"
                        && row.attachment_projection.as_ref().is_some_and(|payload| {
                            matches!(
                                payload.string_at("/type"),
                                Some("output_style_instructions" | "language")
                            )
                        })
                })
                .collect::<Vec<_>>();
            assert_eq!(original_attachment_rows.len(), 2);
            let language_row = original_attachment_rows
                .iter()
                .find(|row| {
                    row.attachment_projection
                        .as_ref()
                        .and_then(|payload| payload.string_at("/type"))
                        == Some("language")
                })
                .unwrap();
            assert_eq!(
                language_row
                    .attachment_projection
                    .as_ref()
                    .unwrap()
                    .string_units("/language"),
                language.string_units(""),
                "the actual JSONL writer retains the source language's lone UTF-16 unit"
            );

            let cold_fork = ConversationOrchestrator::with_resume(
                config.clone(),
                session_id.as_uuid(),
                home.clone(),
                cwd_string.clone(),
                fs.clone(),
                Arc::new(crate::test_support::MockApiClient::new(Vec::new())),
                Arc::new(ToolRegistry::new()),
                crate::test_support::noop_hook_executor(),
                Arc::new(crate::test_support::NoOpPermissionGate),
                Arc::new(crate::test_support::MockOutputStream::new()),
                Arc::new(crate::test_support::StaticMemoryProvider::empty()),
                cwd.clone(),
                Some(writer.clone()),
            )
            .await
            .unwrap()
            .with_native_settings_agent_context(NativeSettingsAgentContext::Subagent {
                is_main_session: true,
            });
            let cold_history = cold_fork.session.lock().await.history.clone();
            for row in &original_attachment_rows {
                let message_id = MessageId::from_uuid(Uuid::parse_str(&row.uuid).unwrap());
                let hydrated = cold_history
                    .iter()
                    .find(|message| message.id() == message_id)
                    .expect("cold resume restores each settings row into model history");
                let ConversationMessage::User { content, .. } = hydrated else {
                    panic!("settings row rehydrates as its model-facing user message");
                };
                let [ContentBlock::TextJsUtf16 {
                    utf16_code_units, ..
                }] = content.as_slice()
                else {
                    panic!("rendered settings reminder retains its UTF-16 carrier");
                };
                assert_eq!(
                    Some(utf16_code_units.as_slice()),
                    row.extra.string_units("/rendered/0/content").as_deref(),
                    "cold history uses the exact rendered cache, not a fabricated payload rendering"
                );
            }
            assert!(
                cold_fork
                    .native_settings_prompt_ingress_attachments(&cold_history)
                    .await
                    .is_empty(),
                "the admitted main-session background fork sees restored payloads and does not resend unchanged settings"
            );

            cold_fork.refresh_native_output_style(None).await;
            cold_fork.refresh_native_response_language(None).await;
            let reset_rows = cold_fork
                .native_settings_prompt_ingress_attachments(&cold_history)
                .await;
            assert_eq!(
                reset_rows
                    .iter()
                    .filter_map(|row| row.payload.string_at("/type"))
                    .collect::<Vec<_>>(),
                ["output_style_instructions", "language"]
            );
            assert!(reset_rows.iter().all(|row| {
                row.payload
                    .at_pointer(
                        if row.payload.string_at("/type") == Some("output_style_instructions") {
                            "/style"
                        } else {
                            "/language"
                        },
                    )
                    .is_some_and(|value| value.is_null())
            }));
            assert_eq!(
                reset_rows[0].message.text_content(),
                "<system-reminder>\nThe output style was reset to the default. Respond in your usual style.\n</system-reminder>"
            );
            assert_eq!(
                reset_rows[1].message.text_content(),
                "<system-reminder>\nThe language preference was cleared. Match the user's language.\n</system-reminder>"
            );
            for row in &reset_rows {
                cold_fork.persist_prompt_ingress_reminder(row).await;
            }

            let cold_after_reset = ConversationOrchestrator::with_resume(
                OrchestratorConfig::default(),
                session_id.as_uuid(),
                home,
                cwd_string,
                fs,
                Arc::new(crate::test_support::MockApiClient::new(Vec::new())),
                Arc::new(ToolRegistry::new()),
                crate::test_support::noop_hook_executor(),
                Arc::new(crate::test_support::NoOpPermissionGate),
                Arc::new(crate::test_support::MockOutputStream::new()),
                Arc::new(crate::test_support::StaticMemoryProvider::empty()),
                cwd,
                Some(writer),
            )
            .await
            .unwrap()
            .with_native_settings_agent_context(NativeSettingsAgentContext::Subagent {
                is_main_session: true,
            });
            let reset_history = cold_after_reset.session.lock().await.history.clone();
            assert!(
                cold_after_reset
                    .native_settings_prompt_ingress_attachments(&reset_history)
                    .await
                    .is_empty(),
                "cold fork restores explicit null values and does not send reset rows again"
            );
        });
    }

    #[test]
    fn deferred_mcp_status_cold_resume_replays_raw_rows_in_transcript_order() {
        let earlier = parsed_jsonl_row(
            r#"{"type":"attachment","uuid":"cccccccc-cccc-4ccc-8ccc-cccccccccccc","parentUuid":null,"isSidechain":false,"timestamp":"2026-10-07T12:00:00Z","cwd":"/fixture","version":"test","sessionId":"22222222-2222-4222-8222-222222222222","message":null,"attachment":{"type":"deferred_tools_delta","addedNames":[],"addedLines":[],"removedNames":[],"wireHiddenNames":[],"readdedNames":[],"pendingMcpServers":["mcp-z","mcp-a"],"needsAuthMcpServers":["auth"],"failedMcpServers":[{"name":"broken"}]}}"#,
        );
        let later = parsed_jsonl_row(
            r#"{"type":"attachment","uuid":"dddddddd-dddd-4ddd-8ddd-dddddddddddd","parentUuid":"cccccccc-cccc-4ccc-8ccc-cccccccccccc","isSidechain":false,"timestamp":"2026-10-07T12:00:01Z","cwd":"/fixture","version":"test","sessionId":"22222222-2222-4222-8222-222222222222","message":null,"attachment":{"type":"deferred_tools_delta","addedNames":[],"addedLines":[],"removedNames":[],"wireHiddenNames":[],"readdedNames":[],"pendingMcpServers":[],"failedMcpServers":[]}}"#,
        );
        let deferral = tool_api::DeferralState::new(tool_api::ToolSearchMode::Enabled, false);
        restore_deferred_tool_state_from_messages(&deferral, &[earlier, later]);

        let unchanged = deferral.compute_deferred_delta_with_mcp_status(
            &[],
            tool_api::DeferredMcpServerStatus {
                pending: Some(Vec::new()),
                needs_auth: Some(vec!["auth".into()]),
                failed: Some(Vec::new()),
            },
        );
        assert!(unchanged.is_empty(), "cold replay restores the last arrays");

        let changed = deferral.compute_deferred_delta_with_mcp_status(
            &[],
            tool_api::DeferredMcpServerStatus {
                pending: None,
                needs_auth: Some(vec!["auth-next".into()]),
                failed: Some(Vec::new()),
            },
        );
        assert!(!changed.is_empty());
        let payload = changed.attachment_payload();
        assert!(payload.at_pointer("/pendingMcpServers").is_none());
        assert_eq!(
            payload.string_at("/needsAuthMcpServers/0"),
            Some("auth-next")
        );
        assert!(payload.array_len("/failedMcpServers") == Some(0));
    }

    #[test]
    fn deferred_name_only_record_cold_replay_uses_message_id_display_and_precedes_delta() {
        let session_id = Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap();
        let delta_id = Uuid::parse_str("cccccccc-cccc-4ccc-8ccc-cccccccccccc").unwrap();
        let record_id = Uuid::parse_str("dddddddd-dddd-4ddd-8ddd-dddddddddddd").unwrap();
        let delta_message_id = MessageId::from_uuid(delta_id);
        let delta = hook_attachment_row(
            session_id,
            delta_id,
            serde_json::json!({
                "type":"deferred_tools_delta",
                "addedNames":["DeferredTool"],
                "addedLines":["DeferredTool"],
                "removedNames":[],
                "wireHiddenNames":[],
                "surfacedNames":["DeferredTool"]
            }),
        );
        // The name-only record is persistence-only and is written after the
        // visible delta row. Its reference uses the same `msg:<uuid>` carrier
        // that the producer generated from MessageId::to_string().
        let record = hook_attachment_row(
            session_id,
            record_id,
            serde_json::json!({
                "type":"deferred_tools_record",
                "nameOnlyAnnouncements":[delta_message_id.to_string()]
            }),
        );
        let deferral = tool_api::DeferralState::new(tool_api::ToolSearchMode::Enabled, false);
        restore_deferred_tool_state_from_messages(&deferral, &[delta, record]);

        let replayed = deferral.compute_deferred_delta_with_native_state(
            &["DeferredTool".to_string()],
            tool_api::DeferredMcpServerStatus::default(),
            tool_api::DeferredToolNativeContext {
                current_tool_names: vec!["DeferredTool".to_string()],
                declared_pool_available: true,
                tool_search_absent: true,
                ..Default::default()
            },
        );
        assert!(replayed.readded.is_empty(), "the name was never removed");
        assert_eq!(
            replayed.added_lines,
            vec!["DeferredTool".to_string()],
            "cold replay correlates the future record sidecar to its visible delta before folding state"
        );
    }

    #[test]
    fn native_plan_usage_does_not_scan_past_unmetered_or_usage_missing_latest_row() {
        let older = assistant_usage_row(
            Uuid::new_v4(),
            Uuid::new_v4(),
            Some(r#"{"input_tokens":250001,"output_tokens":0}"#),
            "",
        );
        let unmetered = assistant_usage_row(
            Uuid::new_v4(),
            Uuid::new_v4(),
            Some(r#"{"input_tokens":250001,"output_tokens":0}"#),
            r#""isUnmetered":true"#,
        );
        assert!(
            main_loop_latest_assistant_usage_from_messages(&[older.clone(), unmetered]).is_none()
        );

        let missing = assistant_usage_row(Uuid::new_v4(), Uuid::new_v4(), None, "");
        assert!(main_loop_latest_assistant_usage_from_messages(&[older, missing]).is_none());
    }

    #[test]
    fn cold_resume_keeps_admitted_effort_and_rich_api_system_control() {
        let assistant = row_with_extra(
            "assistant",
            r#"[{"type":"text","text":"answer"}]"#,
            r#""effort":"low","perTurnEffort":"medium""#,
        );
        let control = row_with_extra(
            "system",
            r#"[{"type":"text","text":"\ud800"}]"#,
            r#""subtype":"api_system","outputConfig":{"effort":"high"}"#,
        );
        let synthetic = row_with_extra(
            "assistant",
            r#"[{"type":"text","text":"API error"}]"#,
            r#""isApiErrorMessage":true,"perTurnEffort":"forged""#,
        );
        let state = state_from_messages(Uuid::new_v4(), &[assistant, control, synthetic]);
        assert!(matches!(
            &state.history[0],
            ConversationMessage::Assistant {
                per_turn_effort: Some(effort),
                ..
            } if effort.string_at("") == Some("medium")
        ));
        assert!(matches!(
            &state.history[1],
            ConversationMessage::System {
                api_system: Some(payload),
                ..
            } if payload.output_config.as_ref()
                .and_then(|config| config.effort.as_ref())
                .and_then(|effort| effort.string_at("")) == Some("high")
                && matches!(&payload.content[0], ContentBlock::TextJsUtf16 { utf16_code_units, .. }
                    if utf16_code_units == &vec![0xD800])
        ));
        assert!(matches!(
            &state.history[2],
            ConversationMessage::Assistant {
                per_turn_effort: None,
                ..
            }
        ));
    }

    #[test]
    fn api_system_resume_keeps_unknown_native_blocks_and_exact_utf16() {
        let native = r#"{"type":"tool_addition","tools":[{"name":"late","description":"\udfff","input_schema":{"type":"object"}}]}"#;
        let control = row_with_extra(
            "system",
            &format!(
                r#"[{{"type":"text","text":"x\ud800y"}},{{"type":"text","text":false}},{native},{{"type":"tool_use","id":"malformed","name":"Read"}},{{"type":"text","text":"tail\ud801"}}]"#
            ),
            r#""subtype":"api_system","outputConfig":{"effort":"high\ud800"}"#,
        );
        let expected = ConversationMessage::api_system(
            MessageId::from_uuid(Uuid::parse_str(&control.uuid).unwrap()),
            lingxi_core::types::ApiSystemMessage {
                content: vec![
                    ContentBlock::TextJsUtf16 {
                        text: String::from_utf16_lossy(&[b'x' as u16, 0xD800, b'y' as u16]),
                        utf16_code_units: vec![b'x' as u16, 0xD800, b'y' as u16],
                        citations: None,
                    },
                    ContentBlock::ProviderContent {
                        protocol: "anthropic_messages".into(),
                        value: Utf16JsonProjection::parse(native).unwrap(),
                    },
                    ContentBlock::TextJsUtf16 {
                        text: String::from_utf16_lossy(&[
                            b't' as u16,
                            b'a' as u16,
                            b'i' as u16,
                            b'l' as u16,
                            0xD801,
                        ]),
                        utf16_code_units: vec![
                            b't' as u16,
                            b'a' as u16,
                            b'i' as u16,
                            b'l' as u16,
                            0xD801,
                        ],
                        citations: None,
                    },
                ],
                output_config: Some(lingxi_core::types::ApiSystemOutputConfig {
                    effort: Some(Utf16JsonProjection::parse(r#""high\ud800""#).unwrap()),
                }),
            },
        );
        let state = state_from_messages(Uuid::new_v4(), &[control]);
        assert_eq!(state.history, vec![expected]);
    }

    #[test]
    fn cold_resume_projects_assistant_text_and_keeps_unverified_user_source() {
        let messages = vec![
            row(
                "user",
                r#"[{"type":"text","text":"\ud800Ω\udc00"},{"type":"text","text":1},{"type":"text","text":"\ud801"},{"type":"tool_result","tool_use_id":"call","content":"\ud802","is_error":false}]"#,
            ),
            row(
                "assistant",
                r#"[{"type":"text","text":"accepted Mod text \ud800Ω\udc00"}]"#,
            ),
            row("assistant", r#""\ud803""#),
        ];
        let state = state_from_messages(Uuid::new_v4(), &messages);
        let ConversationMessage::User { content, .. } = &state.history[0] else {
            panic!()
        };
        assert_eq!(content.len(), 3);
        assert!(
            matches!(&content[0], ContentBlock::TextJsUtf16 { utf16_code_units, .. }
            if utf16_code_units == &vec![0xd800, 0x03a9, 0xdc00])
        );
        assert!(
            matches!(&content[1], ContentBlock::TextJsUtf16 { utf16_code_units, .. }
            if utf16_code_units == &vec![0xd801])
        );
        let ContentBlock::ToolResult { content, .. } = &content[2] else {
            panic!()
        };
        assert_eq!(content.string_units(""), Some(vec![0xd802]));
        assert!(
            matches!(&state.history[1], ConversationMessage::Assistant {content,..}
            if matches!(content.as_slice(), [ContentBlock::Text { text, .. }] if text == "accepted Mod text �Ω�"))
        );
        assert!(
            matches!(&state.history[2], ConversationMessage::Assistant {content,..}
            if matches!(content.as_slice(), [ContentBlock::Text { text, .. }] if text == "�"))
        );
        assert_eq!(
            messages[0].message.string_units("/content/0/text"),
            Some(vec![0xd800, 0x03a9, 0xdc00])
        );
        assert_eq!(
            messages[0].message.string_units("/content/3/content"),
            Some(vec![0xd802])
        );
        assert_eq!(
            messages[1].message.string_units("/content/0/text"),
            Some(
                "accepted Mod text "
                    .encode_utf16()
                    .chain([0xd800, 0x03a9, 0xdc00])
                    .collect()
            )
        );
        assert_eq!(
            messages[2].message.string_units("/content"),
            Some(vec![0xd803])
        );
    }

    #[test]
    fn filtered_text_keeps_original_tool_input_and_result_projection_indices() {
        let messages = [row(
            "user",
            r#"[{"type":"text","text":1},{"type":"tool_use","id":"call","name":"Read","input":{"\ud800":"\ud801"}},{"type":"text","text":null},{"type":"tool_result","tool_use_id":"call","content":"\ud802"}]"#,
        )];
        let state = state_from_messages(Uuid::new_v4(), &messages);
        let ConversationMessage::User { content, .. } = &state.history[0] else {
            panic!()
        };
        assert_eq!(content.len(), 2);
        assert_eq!(
            content[0]
                .projected_tool_input()
                .unwrap()
                .unwrap()
                .to_json_string()
                .unwrap(),
            r#"{"\ud800":"\ud801"}"#
        );
        assert_eq!(
            content[1]
                .projected_tool_result()
                .unwrap()
                .unwrap()
                .to_json_string()
                .unwrap(),
            r#""\ud802""#
        );
    }

    #[test]
    fn object_tool_result_resume_stringifies_exact_keys_and_values_before_association() {
        let messages = [row(
            "user",
            r#"[{"type":"text","text":false},{"type":"tool_result","tool_use_id":"call","content":{"\ud800":"\udfff","plain":1}}]"#,
        )];
        let state = state_from_messages(Uuid::new_v4(), &messages);
        let ConversationMessage::User { content, .. } = &state.history[0] else {
            panic!()
        };
        assert_eq!(content.len(), 1);
        let expected = r#"{"\ud800":"\udfff","plain":1}"#;
        let exact = content[0].projected_tool_result().unwrap().unwrap();
        assert_eq!(exact.string_at(""), Some(expected));
        assert_eq!(
            exact.to_json_string().unwrap(),
            serde_json::to_string(expected).unwrap()
        );
        let ContentBlock::ToolResult {
            content_blocks,
            content: text,
            ..
        } = &content[0]
        else {
            panic!()
        };
        assert!(content_blocks.is_none());
        assert_eq!(text.string_at(""), Some(expected));
    }

    #[test]
    fn exact_history_restore_does_not_replace_accepted_tool_input() {
        let message = row(
            "user",
            r#"[{"type":"tool_use","id":"call","name":"Read","input":{"name":"\ud800"}}]"#,
        );
        let mut content = extract_content_blocks(&message.message, true, false);
        let ContentBlock::ToolUse { input, .. } = &mut content[0] else {
            panic!()
        };
        *input = Utf16JsonProjection::parse(r#"{"name":"changed"}"#).unwrap();
        // Tool inputs already own their accepted Source carrier. Reapplying
        // text from the JSONL row must not overwrite that accepted input.
        restore_exact_history_strings(&message, &mut content, false).unwrap();
        let ContentBlock::ToolUse { input, .. } = &content[0] else {
            panic!()
        };
        assert_eq!(input.to_json_string().unwrap(), r#"{"name":"changed"}"#);
        assert_eq!(
            message.message.string_units("/content/0/input/name"),
            Some(vec![0xd800])
        );
    }

    #[test]
    fn native_array_tool_result_resumes_exact_blocks_without_dropping_sibling_text() {
        let messages = [row(
            "user",
            r#"[{"type":"text","text":null},{"type":"tool_result","tool_use_id":"call","content":[{"type":"text","text":"\ud800"},{"type":"image","source":{"type":"base64","media_type":"image/png","data":"YWJj"}},{"\ud801":"\udfff"}]},{"type":"text","text":"kept"}]"#,
        )];
        let state = state_from_messages(Uuid::new_v4(), &messages);
        let ConversationMessage::User { content, .. } = &state.history[0] else {
            panic!()
        };
        assert_eq!(content.len(), 2);
        let exact = content[0].projected_tool_result().unwrap().unwrap();
        let expected = r#"[{"type":"text","text":"\ud800"},{"type":"image","source":{"type":"base64","media_type":"image/png","data":"YWJj"}},{"\ud801":"\udfff"}]"#;
        assert_eq!(exact.to_json_string().unwrap(), expected);
        let ContentBlock::ToolResult {
            content_blocks,
            content: text,
            ..
        } = &content[0]
        else {
            panic!()
        };
        assert_eq!(content_blocks.as_ref().unwrap().array_len(""), Some(3));
        assert_eq!(text.string_at(""), Some(expected));
        assert!(matches!(&content[1], ContentBlock::Text {text,..} if text=="kept"));
    }

    #[test]
    fn tool_result_array_preserves_opaque_elements_without_applying_message_text_filter() {
        let messages = [row(
            "user",
            r#"[{"type":"text","text":1},{"type":"tool_result","tool_use_id":"call","content":[{"type":"text","text":1},{"type":"text"},null,3,{"vendor":{"\ud800":"\udfff"}}]}]"#,
        )];
        let state = state_from_messages(Uuid::new_v4(), &messages);
        let ConversationMessage::User { content, .. } = &state.history[0] else {
            panic!()
        };
        assert_eq!(content.len(), 1);
        let exact = content[0].projected_tool_result().unwrap().unwrap();
        assert_eq!(exact.array_len(""), Some(5));
        assert_eq!(
            exact.to_json_string().unwrap(),
            r#"[{"type":"text","text":1},{"type":"text"},null,3,{"vendor":{"\ud800":"\udfff"}}]"#
        );
    }
}

#[cfg(test)]
mod assistant_resumable_source_tests {
    use super::*;

    #[test]
    fn assistant_resumable_survives_flat_jsonl_read_and_resume() {
        let source = r#"{"text":"\ud800"}"#;
        let row_source = format!(
            r#"{{"type":"assistant","uuid":"11111111-1111-4111-8111-111111111111","parentUuid":null,"sessionId":"22222222-2222-4222-8222-222222222222","message":{{"id":"33333333-3333-4333-8333-333333333333","role":"assistant","content":[],"stop_reason":"max_tokens","resumable":{source}}}}}"#
        );
        let row = JsonlMessage::from_projection(
            &lingxi_core::types::utf16_json::Utf16JsonProjection::parse(&row_source)
                .expect("valid JSONL row source"),
        )
        .expect("flat JSONL row decodes");
        let serialized = serde_json::to_string(&row).expect("flat JSONL row serializes");
        assert!(serialized.contains(r#""resumable":{"text":"\ud800"}"#));

        let session_id = Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap();
        let state = state_from_messages(session_id, &[row]);
        let Some(ConversationMessage::Assistant {
            resumable: Some(actual),
            ..
        }) = state.history.last()
        else {
            panic!("assistant resumable source was restored")
        };
        assert_eq!(actual.string_units("/text"), Some(vec![0xd800]));
    }
}

#[cfg(test)]
#[path = "nested_memory_resume_287_tests.rs"]
mod nested_memory_resume_287_tests;

#[cfg(test)]
#[path = "resume/captured_thinking_recovery_tests.rs"]
mod captured_thinking_recovery_tests;

#[cfg(test)]
mod read_fence_lineage_tests {
    use super::*;

    #[test]
    fn native_322_clipping_restore_follows_logical_ancestors_and_rejects_unrelated_branches() {
        let session = Uuid::new_v4();
        let clipped = Uuid::new_v4();
        let tail = Uuid::new_v4();
        let boundary = Uuid::new_v4();
        let summary = Uuid::new_v4();
        let unrelated = Uuid::new_v4();
        let child = Uuid::new_v4();
        let attachment = serde_json::json!({
            "type":"nested_memory", "path":"/project/LINGXI.md",
            "content":{"path":"/project/LINGXI.md","content":"prefix", "startOnly":true}
        });
        let rows = [
            serde_json::json!({"type":"attachment","uuid":clipped,"parentUuid":null,"sessionId":session,"attachment":attachment}),
            serde_json::json!({"type":"user","uuid":tail,"parentUuid":clipped,"sessionId":session,"message":{"role":"user","content":"continue"}}),
            serde_json::json!({"type":"system","subtype":"compact_boundary","uuid":boundary,"parentUuid":null,"logicalParentUuid":tail,"sessionId":session,"compactMetadata":{},"content":"compact"}),
            serde_json::json!({"type":"user","uuid":summary,"parentUuid":boundary,"sessionId":session,"message":{"role":"user","content":"summary"}}),
            serde_json::json!({"type":"attachment","uuid":unrelated,"parentUuid":null,"sessionId":session,"attachment":attachment}),
            serde_json::json!({"type":"attachment","uuid":child,"parentUuid":boundary,"sessionId":session,"isSidechain":true,"attachment":attachment}),
        ];
        let source = rows
            .iter()
            .map(|row| format!("{row}\n"))
            .collect::<String>();
        let loaded = session::jsonl::route_lines(&source);
        let retained =
            historical_read_fence_attachments(&loaded.messages_in_order, vec![summary.to_string()]);
        assert_eq!(retained.len(), 1);
        assert_eq!(retained[0].0, MessageId::from_uuid(clipped));
    }
}
