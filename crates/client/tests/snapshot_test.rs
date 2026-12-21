//! F1-08 — JSON-schema golden snapshots (the frozen wire contract).
//!
//! This is the single most important F1 deliverable: it serializes ONE canonical
//! instance of EVERY `ClientEvent` / `ClientCommand` variant + the `MessageDto`
//! block set + each permission / error DTO into checked-in
//! `client::protocol/snapshots/*.json` goldens, plus a `feed_status.json` golden
//! enumerating the `RenderedMessage` feed-status table (LIVE-FED vs.
//! RESERVED/feed-deferred). The snapshot IS the frozen wire format and the
//! auditable feed-status record (plan F1-08, governing decisions §0.7 / §0.9).
//!
//! ## Framework choice (plan F1-08)
//!
//! The plan says: "`insta` if already a workspace dev-dep, else a hand-rolled
//! `assert_eq!(serde_json::to_string_pretty(&x), include_str!(golden))` (no new
//! prod dep — dev-only)." `insta` is NOT a `[workspace.dependencies]` entry — it
//! is declared per-crate in `tui` / `engine-*` with a literal version, never as
//! a shared workspace dev-dep — so this harness is the sanctioned hand-rolled
//! variant: `serde_json::to_string_pretty` compared against a checked-in golden
//! read from disk. `serde_json` is a DEV-ONLY dep (it must never enter the
//! contract crate itself, §0.4).
//!
//! ## Regenerating goldens
//!
//! Run with `BLESS=1` to (re)write every golden from the current canonical
//! instances, then review the diff before committing:
//!
//! ```text
//! BLESS=1 cargo test -p client --test snapshot_test
//! ```
//!
//! To generate only the Decision extension's four goldens, use the
//! `decision_variants_match_goldens` test filter. The full variant-coverage
//! and golden checks remain required after generation.
//!
//! The "red" at F1-08 is that NO goldens exist yet, so every case fails with a
//! missing-file error; `BLESS=1` generates them, the goldens are reviewed, and a
//! plain run goes green. Any later structural drift (a renamed tag, a retyped
//! field, a dropped variant) flips the matching golden and the test fails — that
//! is the contract-freeze guarantee.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use client::protocol::ask_user_question::{
    AskOptionDto, AskQuestionDto, AskUserQuestionAnswerDto, AskUserQuestionAnswersDto,
    AskUserQuestionRequestDto,
};
use client::protocol::audio::{
    AudioCapabilitySnapshotDto, AudioOperationDto, AudioOperationIdDto, AudioOperationKindDto,
    AudioOperationReadinessDto, AudioOperationRequestDto, AudioOperationResultDto, AudioOwnerDto,
    AudioReadinessStateDto,
};
use client::protocol::commands::{
    ClientCommand, HookAdminCommandDto, ImageRefDto, ListingKindDto, McpAdminCommandDto,
    PermissionBehaviorDto, PluginAdminCommandDto, PromptModeDto, SkillAdminCommandDto,
    UiSurfaceDto, WritableScopeDto,
};
use client::protocol::computer_access::{
    AccessTierDto, ComputerAccessRequestDto, ComputerAccessResponseDto, RequestedAppDto,
    TccStateDto,
};
use client::protocol::controls::{
    ControlDisabledReasonDto, ConversationControlsDto, NativeProactivityControlStateDto,
    PermissionControlStateDto, PermissionModeOptionDto, ReasoningBudgetRangeDto,
    ReasoningControlSpecDto, ReasoningControlStateDto, ReasoningOptionDto, ReasoningSelectionDto,
};
use client::protocol::error::ClientError;
use client::protocol::events::{
    AttachmentDto, ClientEvent, CostDto, ErrorKindDto, RefusalContinuationJoinDto,
    RefusalContinuationPhaseDto, ServerFallbackProviderMessageDto,
    ServerFallbackTombstoneMessageDto, TurnOutcomeDto, TurnRecoverySnapshotDto,
    TurnRecoveryStateDto,
};
use client::protocol::listings::{
    AgentDto, CheckStatusDto, ConfigurationDomainDto, ConfigurationEffectDto,
    ConfigurationOperationStatusDto, CoordinatorWorkerDto, DoctorCheckDto, DoctorReportDto,
    DoctorSummaryDto, HookDto, McpServerDto, McpStatusDto, MemoryEntryDto, MemoryTierDto,
    SessionAgentMessageRowDto, SessionAgentSummaryDto, SessionModeDto, SessionRowDto, SkillDto,
    SlashCommandDto, StatusSnapshotDto, TaskRowDto, TaskStatusDto,
};
use client::protocol::media::*;
use client::protocol::message::{MessageBlockDto, MessageDto};
use client::protocol::permission::{
    PermissionKindDto, PermissionRequest, PermissionResolutionDto, PermissionResolved,
    PermissionResponseDto, WorkerInfoDto,
};
use client::protocol::text::ClientTextDto;
use client::protocol::tool_display::{
    CodeSegmentDto, DiffLineKindDto, DiffRowDto, HeadlineKindDto, PlanTaskDto, PlanTaskStateDto,
    StructuredDiffDto, SyntaxClassDto, ToolHeaderDto, ToolIconDto, ToolResultDisplayDto,
    ToolVerbDto,
};
use serde::Serialize;

/// Directory holding the checked-in goldens.
fn snapshots_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("snapshots")
}

/// `true` when the test is invoked in regeneration mode (`BLESS=1`).
fn bless() -> bool {
    matches!(std::env::var("BLESS").as_deref(), Ok("1" | "true"))
}

/// Pretty-print a DTO to the canonical golden string (trailing newline so the
/// file is a well-formed text file and `git diff` is clean).
fn pretty<T: Serialize>(value: &T) -> String {
    let mut s = serde_json::to_string_pretty(value).expect("serialize golden instance");
    s.push('\n');
    s
}

/// Assert one canonical instance matches (or, under `BLESS=1`, (re)writes) its
/// golden. Collects a human-readable failure rather than panicking so a single
/// run reports EVERY drifted golden at once.
fn check_golden<T>(filename: &str, value: &T, failures: &mut Vec<String>)
where
    T: Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let path = snapshots_dir().join(filename);
    let want = pretty(value);

    if bless() {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create snapshots dir");
        }
        fs::write(&path, &want).unwrap_or_else(|e| panic!("write golden {filename}: {e}"));
        return;
    }

    let got = match fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) => {
            failures.push(format!(
                "missing golden `{filename}` ({e}); regenerate with `BLESS=1 cargo test -p client --test snapshot_test`"
            ));
            return;
        }
    };

    if got != want {
        failures.push(format!(
            "golden `{filename}` drifted from the canonical instance — the wire \
             contract changed.\n--- on disk ---\n{got}\n--- canonical ---\n{want}\n\
             If this change is intentional, bump CLIENT_PROTOCOL_VERSION per §0.10 \
             and re-bless with `BLESS=1`."
        ));
    }

    // The golden must also be a faithful, deserializable representation of the
    // value — round-trips through the on-disk JSON byte-stably (decision §0.1).
    // Deserialize directly into T so its source-aware string carriers can
    // preserve escaped lone UTF-16 units that serde_json::Value cannot hold.
    let back: T = serde_json::from_str(&got)
        .unwrap_or_else(|e| panic!("golden `{filename}` does not deserialize back: {e}"));
    if &back != value {
        failures.push(format!(
            "golden `{filename}` does not round-trip back to its canonical instance"
        ));
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Canonical instances — ONE per variant, with stable field values.
// ─────────────────────────────────────────────────────────────────────────────

const DECISION_REQUEST_ID: &str = "00000000-0000-4000-8000-000000000071";
const DECISION_INPUT_JSON: &str = r#"{"state":{"text":"检查 \"quoted\" evidence\n你好😀"},"questions":{"supported":{"type":"binary","instructions":"Does the evidence support the change?"}}}"#;
const DATA_REQUEST_ID: &str = "00000000-0000-4000-8000-000000000072";
const DATA_CALL_JSON: &str = r#"{"request":{"action":"query","dataset":"orders","query":{"limit":5}},"agent":{"kind":"session","id":"s1"},"callId":"toolu_1"}"#;
const DATA_RESULT_JSON: &str =
    r#"{"result":{"rows":[{"_record":"o1","total":12}],"next":null,"truncated":false}}"#;
const DECISION_RESULT_JSON: &str = r#"{"result":{"state_revision":0,"answers":{"supported":{"type":"binary","probability":0.8}},"usage":{"input_tokens":24,"output_tokens":null},"actual_model":null,"elapsed_ms":12}}"#;

/// Every `ClientEvent` variant, paired with its golden filename.
#[allow(clippy::too_many_lines)] // a flat data table: one row per ClientEvent variant
fn event_goldens() -> Vec<(&'static str, ClientEvent)> {
    vec![
        (
            "event/decision_request.json",
            ClientEvent::DecisionRequest {
                request_id: DECISION_REQUEST_ID.into(),
                input_json: DECISION_INPUT_JSON.into(),
                timeout_ms: 1_000,
            },
        ),
        (
            "event/decision_cancel.json",
            ClientEvent::DecisionCancel {
                request_id: DECISION_REQUEST_ID.into(),
            },
        ),
        (
            "event/data_request.json",
            ClientEvent::DataRequest {
                request_id: DATA_REQUEST_ID.into(),
                call_json: DATA_CALL_JSON.into(),
                timeout_ms: 60_000,
            },
        ),
        (
            "event/data_cancel.json",
            ClientEvent::DataCancel {
                request_id: DATA_REQUEST_ID.into(),
            },
        ),
        ("event/provider_accounts_updated.json", ClientEvent::ProviderAccountsUpdated {operation_id: 7, snapshot_json: "{}".into(), error: None}),
        ("event/provider_account_routing.json", ClientEvent::ProviderAccountRouting {event_json: "{}".into()}),
        ("event/provider_account_refresh_requested.json", ClientEvent::ProviderAccountRefreshRequested {account_id: "account-a".into(), identity_generation: 2, credential_revision: 3}),
        ("event/prompt_suggestion.json", ClientEvent::PromptSuggestion { suggestion: "Continue reviewing the implementation".into(), uuid: "suggestion-1".into(), session_id: "session-1".into() }),
        ("event/prompt_suggestion_state.json", ClientEvent::PromptSuggestionState { enabled: true, notice: None }),
        ("event/fusion_catalog.json", ClientEvent::FusionCatalog { catalog_json: r#"{"scopes":[],"effective_globals":{},"default_strategy":null,"diagnostics":[]}"#.into() }),
        ("event/fusion_strategy_resolved.json", ClientEvent::FusionStrategyResolved { operation_id: 71, selection_json: Some(r#"{"reference":{"scope":"user","id":"review"},"name":"Review","config":{},"revision":"abc"}"#.into()), error: None }),
        ("event/side_chat_created.json", ClientEvent::SideChatCreated {request_id:"create-1".into(),side_id:"side-1".into()}),
        ("event/side_chat_checkpoint.json", ClientEvent::SideChatCheckpoint {side_id:"side-1".into(),checkpoint_json:"{}".into(),events_json:vec![]}),
        ("event/side_chat_list.json", ClientEvent::SideChatList {side_ids:vec!["side-1".into()]}),
        ("event/side_chat_snapshot.json", ClientEvent::SideChatSnapshot {side_id:"side-1".into(),events_json:vec![r#"{"type":"turn_started","turn_id":1}"#.into()]}),
        ("event/side_chat_event.json", ClientEvent::SideChatEvent {side_id:"side-1".into(),event_json:r#"{"type":"turn_started","turn_id":1}"#.into()}),
        ("event/side_chat_permission.json", ClientEvent::SideChatPermission {side_id:"side-1".into(),request: PermissionRequest {request_id:7,kind:PermissionKindDto::ToolUseConfirm {tool_name:"Bash".into(),tool_input_json:r#"{"command":"pwd"}"#.into(),default_allow:false},worker:None,owner:None,suppress_always_allow_rule:false,auto_mode_prompt:None}}),
        ("event/side_chat_submitted.json", ClientEvent::SideChatSubmitted {side_id:"side-1".into(),request_id:"submit-1".into()}),
        ("event/side_chat_ended.json", ClientEvent::SideChatEnded {side_id:"side-1".into()}),
        ("event/side_chat_error.json", ClientEvent::SideChatError {request_id:None,side_id:Some("side-1".into()),message:"side chat is closing".into()}),
        ("event/audio_session_context.json", ClientEvent::AudioSessionContext {request_id:"context-1".into(),session_id:Some("session-1".into()),profile_id:Some("profile-1".into()),account_scope:Some("unbound".into()),media_owner:Some(MediaOwnerDto::Attached { attachment_host_id:"21eb56b5-2f6c-43d5-b23e-f98766a91f02".into(), attachment_generation:1, logical_kind:MediaOwnerKindDto::Session, logical_owner_id:"session-1".into() })}),
        ("event/realtime_audio_event.json", ClientEvent::RealtimeAudioEvent {session_id:"session-1".into(),event_json:r#"{"type":"closed","reason":"Cancelled"}"#.into()}),
        ("event/cron_run_bound.json", ClientEvent::CronRunBound {run_id: "run-1".into(), error: None}),
        ("event/scheduled_run_finished.json", ClientEvent::ScheduledRunFinished {run_id: "run-1".into(), summary: Some("Completed".into()), error: None}),
        ("event/cron_run_requested.json", ClientEvent::CronRunRequested {run_id: "run-1".into(), task: client::protocol::events::CronJobDto {
            next_run_at: None, automation: None, id: "task-1".into(), cron: "0 9 * * *".into(), prompt: "Daily brief".into(), recurring: true, durable: true, permanent: false, created_at: 0, last_fired_at: None, expires_at: None, session_id: None,
        }}),
        (
            "event/message_identity.json",
            ClientEvent::MessageIdentity {
                message_id: "assistant-attempt-1".into(),
            },
        ),
        (
            "event/message_retracted.json",
            ClientEvent::MessageRetracted {
                message_id: "assistant-attempt-1".into(),
            },
        ),
        (
            "event/cron_result.json",
            ClientEvent::CronResult {
                request_id: "cron-1".into(),
                jobs: Vec::new(),
                error: None,
            },
        ),
        (
            "event/error.json",
            ClientEvent::Error {
                kind: ErrorKindDto::Transport,
                message: "connection reset".into()
            },
        ),
        (
            "event/terminal_api_error.json",
            ClientEvent::TerminalApiError {
                api_error_status: Some(413),
                terminal_reason: "image_error".into(),
                stop_reason: "stop_sequence".into(),
            },
        ),
        (
            "event/system_notice.json",
            ClientEvent::SystemNotice {
                message: "Conversation changes could not be saved.".into(),
                is_error: true,
            },
        ),
        (
            "event/session_storage_state.json",
            ClientEvent::SessionStorageState { disk_full: true },
        ),
        (
            "event/ui_log.json",
            ClientEvent::UiLog {
                plugin: "review".to_string(),
                text: "Found a mismatch".into(),
            },
        ),
        (
            "event/ui_toast.json",
            ClientEvent::UiToast {
                plugin: "review".to_string(),
                text: "Found a mismatch".into(),
                timeout_ms: 4000,
            },
        ),
        (
            "event/ui_notify.json",
            ClientEvent::UiNotify {
                plugin: "review".to_string(),
                text: "Background update is ready".into(),
            },
        ),
        (
            "event/ui_status.json",
            ClientEvent::UiStatus {
                plugin: "review".to_string(),
                text: None,
            },
        ),
        (
            "event/ui_control_result.json",
            ClientEvent::UiControlResult {
                request_id: "render-1".into(),
                response_json: Some(
                    r#"{"tree":{},"props":{},"rewritten":false,"hooked":true}"#.into(),
                ),
                metadata_json: Some(r#"{"renderRevision":7}"#.into()),
                error: None,
            },
        ),
        (
            "event/ui_control_result_error.json",
            ClientEvent::UiControlResult {
                request_id: "module-2".into(),
                response_json: None,
                metadata_json: None,
                error: Some("module unavailable".into()),
            },
        ),
        (
            "event/ui_client_frame.json",
            ClientEvent::UiClientFrame {
                runtime_id: "runtime-1".into(),
                frame_json: r#"{"renderRevision":1,"frameSequence":1,"hasPointerListener":false,"hasKeyListener":false,"tree":null,"parent":{"surface":"desktop","component":"AbovePrompt","instance_id":"above-prompt-1"},"client":{"plugin":"review","key":"card","module":"surface.js"}}"#.into(),
            },
        ),
        (
            "event/ui_invalidate.json",
            ClientEvent::UiInvalidate {
                instances_json: Some("[]".into()),
                uuid: "event-1".into(),
                session_id: "session-1".into(),
            },
        ),
        (
            "event/visualization_block.json",
            ClientEvent::VisualizationBlock {
                status: client::protocol::message::VisualizationBlockStatusDto::Ready,
                reference: Some(client::protocol::message::VisualizationRefDto {
                    id: "chart".into(),
                    revision: 2,
                }),
            },
        ),
        (
            "event/page_block.json",
            ClientEvent::PageBlock {
                status: client::protocol::message::PageBlockStatusDto::Ready,
                reference: Some(client::protocol::message::PageRefDto {
                    id: "notes".into(),
                    revision: 1,
                }),
            },
        ),
        (
            "event/task_lifecycle.json",
            ClientEvent::TaskLifecycle {
                event_json: r#"{"type":"system","subtype":"task_started","task_id":"b12345678","description":"background job","task_type":"local_bash"}"#.to_string(),
            },
        ),
        (
            "event/task_list_complete.json",
            ClientEvent::TaskListComplete { request_id: "guard-1".into(), active_count: 2, error: None },
        ),
        (
            "event/scheduled_task_fire.json",
            ClientEvent::ScheduledTaskFire { message: "Scheduled task fired: check the deploy".into() },
        ),
        (
            "event/loop_wakeup.json",
            ClientEvent::LoopWakeup {
                message: "Claude resuming /loop wakeup (Sep 7 3:04pm) \u{b7} 3 no-op ticks since Sep 7 2:14pm".to_string(),
                companion: Some(
                    "[3 prior /loop wakeups found nothing actionable; loop is healthy.]"
                        .to_string(),
                ),
                streak: 3,
                since_ms: 1_788_790_449_000,
            },
        ),
        (
            "event/loop_wakeup_plain.json",
            ClientEvent::LoopWakeup {
                message: "Claude resuming /loop wakeup (Sep 7 3:04pm)".to_string(),
                companion: None,
                streak: 0,
                since_ms: 0,
            },
        ),
        (
            "event/text_delta.json",
            ClientEvent::TextDelta {
                text: "Hello, world.".into(),
            },
        ),
        (
            "event/tool_use_started.json",
            ClientEvent::ToolUseStarted {
                id: "toolu_01".to_string(),
                tool: "Read".to_string(),
                input_json: r#"{"file_path":"/tmp/example.txt"}"#.to_string(),
                header: ToolHeaderDto {
                    verb: ToolVerbDto::Read,
                    icon: Some(ToolIconDto::Read),
                    label: "Read".to_string(),
                    primary: Some("/tmp/example.txt".to_string()),
                    qualifier: None,
                    count: None,
                    sub_line: None,
                    title: "Read(/tmp/example.txt)".to_string(),
                },
            },
        ),
        (
            "event/plan_updated.json",
            ClientEvent::PlanUpdated {
                tasks: vec![
                    PlanTaskDto {
                        id: None,
                        subject: "Port the diff renderer".to_string(),
                        active_form: Some("Porting the diff renderer".to_string()),
                        state: PlanTaskStateDto::InProgress,
                    },
                    PlanTaskDto {
                        id: Some("task_2".to_string()),
                        subject: "Regenerate the bindings".to_string(),
                        active_form: None,
                        state: PlanTaskStateDto::Pending,
                    },
                ],
            },
        ),
        (
            "event/workflow_resumed.json",
            ClientEvent::WorkflowResumed {
                previous_task_id: "w12345678".to_string(),
                task: canonical_task_row(),
                run_id: "wf_abcdef".to_string(),
                origin_session_id: Some("session-1".to_string()),
            },
        ),
        (
            "event/tool_heartbeat.json",
            ClientEvent::ToolHeartbeat {
                id: "toolu_01".to_string(),
                tool: "Read".to_string(),
                elapsed_ms: 1_500,
            },
        ),
        (
            "event/tool_use_result.json",
            ClientEvent::ToolUseResult {
                id: "toolu_01".to_string(),
                tool: "Read".to_string(),
                result_json: r#"{"content":"file body"}"#.to_string(),
                is_error: false,
                // Populated so the golden locks the full display shape,
                // including one diff row and its segments.
                display: ToolResultDisplayDto {
                    headline: Some("Added 1 line".to_string()),
                    headline_kind: Some(HeadlineKindDto::Added),
                    headline_args: vec![1],
                    diff: Some(StructuredDiffDto {
                        file_path: Some("/tmp/example.txt".to_string()),
                        language: Some("txt".to_string()),
                        gutter_width: 1,
                        additions: 1,
                        removals: 0,
                        truncated_rows: 0,
                        rows: vec![DiffRowDto {
                            kind: DiffLineKindDto::Add,
                            line_no: 1,
                            hunk: 0,
                            word_diffed: false,
                            segments: vec![CodeSegmentDto {
                                text: "file body".to_string(),
                                class: SyntaxClassDto::Plain,
                                rgb: Some(0x00c0_c5ce),
                                bold: false,
                                italic: false,
                                underline: false,
                                emph: false,
                            }],
                        }],
                    }),
                    body: Some("file body".to_string()),
                    body_lines: 1,
                    body_truncated: false,
                    collapsed: false,
                },
            },
        ),
        (
            "event/message_complete.json",
            ClientEvent::MessageComplete {
                stop_reason: Some("end_turn".to_string()),
                message: Some(canonical_message()),
            },
        ),
        (
            "event/turn_started.json",
            ClientEvent::TurnStarted { turn_id: Some(1) },
        ),
        (
            "event/turn_ended.json",
            ClientEvent::TurnEnded {
                outcome: TurnOutcomeDto::EndTurn,
                stop_reason: Some("end_turn".to_string()),
                cost: canonical_cost(),
            },
        ),
        (
            "event/turn_recovery_state.json",
            ClientEvent::TurnRecoveryState {
                snapshot: TurnRecoverySnapshotDto {
                    session_id: "11111111-1111-4111-8111-111111111111".to_string(),
                    turn_id: 1,
                    state: TurnRecoveryStateDto::PausedRecoverable,
                    first_sequence: 1,
                    last_sequence: 7,
                    safe_to_resume: true,
                    reason: Some("background lease expired".to_string()),
                },
            },
        ),
        (
            "event/turn_event_replay.json",
            ClientEvent::TurnEventReplay {
                session_id: "11111111-1111-4111-8111-111111111111".to_string(),
                turn_id: 1,
                sequence: 7,
                event_json: r#"{"type":"text_delta","text":"done"}"#.to_string(),
            },
        ),
        (
            "event/cost_update.json",
            ClientEvent::CostUpdate {
                total_usd: 0.0123,
                input_tokens: 1200,
                output_tokens: 340,
                api_calls: 3,
                session_duration_secs: 42,
                formatted: "$0.0123".to_string(),
                by_account: vec![],
            },
        ),
        (
            "event/compaction_status.json",
            ClientEvent::CompactionStatus {
                phase: "summarizing".to_string(),
                error: None,
            },
        ),
        (
            "event/compaction_completed.json",
            ClientEvent::CompactionCompleted {
                messages_before: 50,
                messages_after: 12,
                bytes_saved: 4096,
                summary: "Summary:\nkept context".into(),
            },
        ),
        (
            "event/session_started.json",
            ClientEvent::SessionStarted {
                session_id: "11111111-1111-4111-8111-111111111111".to_string(),
                mode: SessionModeDto::Code,
            },
        ),
        ("event/session_ended.json", ClientEvent::SessionEnded),
        (
            "event/session_resumed.json",
            ClientEvent::SessionResumed {
                session_id: "22222222-2222-4222-8222-222222222222".to_string(),
                mode: SessionModeDto::Code,
                // The restored transcript, OLDEST-FIRST. The canonical golden
                // carries a two-message conversation (a user turn + the
                // assistant block set) so the wire shape pins the lowered
                // `MessageDto` element exactly for the client mappers.
                messages: vec![
                    MessageDto {
                        transcript_uuid: None,
                        skill_name: None,
                        sent_at_ms: None,
                        loop_wakeup: None,
                        visualization_context: None,
                        role: "user".to_string(),
                        blocks: vec![MessageBlockDto::Text {
                            text: "Resume me.".into(),
                        }],
                        images: Vec::new(),
                    },
                    canonical_message(),
                ],
            },
        ),
        (
            "event/session_forked.json",
            ClientEvent::SessionForked {
                source_session_id: "22222222-2222-4222-8222-222222222222".to_string(),
                session_id: "33333333-3333-4333-8333-333333333333".to_string(),
                mode: SessionModeDto::Chat,
            },
        ),
        (
            "event/session_agent_list.json",
            ClientEvent::SessionAgentList {
                session_id: "22222222-2222-4222-8222-222222222222".to_string(),
                agents: vec![SessionAgentSummaryDto {
                    report_delivery: None,
                    agent_id: "main".to_string(),
                    name: "Main agent".into(),
                    agent_type: "main".to_string(),
                    model: Some("deepseek-flash".to_string()),
                    model_profile: Some("deepseek".to_string()),
                    status: "running".to_string(),
                    latest_activity: Some("Working on the selected conversation".into()),
                    updated_at_ms: Some(1_750_000_000_000),
                }],
            },
        ),
        (
            "event/session_agent_transcript.json",
            ClientEvent::SessionAgentTranscript {
                session_id: "22222222-2222-4222-8222-222222222222".to_string(),
                agent_id: "agent:aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".to_string(),
                messages: vec![SessionAgentMessageRowDto {
                    message_index: 0,
                    message_uuid: "44444444-4444-4444-8444-444444444444".into(),
                    message: canonical_message(),
                    api_error_json: None,
                }],
                next_message_index: 1,
                revision: 1,
            },
        ),
        (
            "event/session_agent_updated.json",
            ClientEvent::SessionAgentUpdated {
                session_id: "22222222-2222-4222-8222-222222222222".to_string(),
                agent: SessionAgentSummaryDto {
                    report_delivery: None,
                    agent_id: "agent:aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".to_string(),
                    name: "Researcher".into(),
                    agent_type: "general-purpose".to_string(),
                    model: Some("deepseek-flash".to_string()),
                    model_profile: Some("deepseek".to_string()),
                    status: "completed".to_string(),
                    latest_activity: Some("Finished source review".into()),
                    updated_at_ms: Some(1_750_000_000_123),
                },
            },
        ),
        (
            "event/session_agent_message.json",
            ClientEvent::SessionAgentMessage {
                session_id: "22222222-2222-4222-8222-222222222222".to_string(),
                agent_id: "agent:aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".to_string(),
                row: SessionAgentMessageRowDto {
                    message_index: 0,
                    message_uuid: "44444444-4444-4444-8444-444444444444".into(),
                    message: canonical_message(),
                    api_error_json: None,
                },
            },
        ),
        (
            "event/session_agent_tombstone.json",
            ClientEvent::SessionAgentTombstone {
                session_id: "22222222-2222-4222-8222-222222222222".into(),
                agent_id: "agent:aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".into(),
                message_uuid: "44444444-4444-4444-8444-444444444444".into(),
                display_only: true,
            },
        ),
        (
            "event/workspace_changed.json",
            ClientEvent::WorkspaceChanged {
                state: client::protocol::listings::WorkspaceStateDto {
                    session_id: "33333333-3333-4333-8333-333333333333".into(),
                    cwd: "/home/lingxi/lingxi/projects/current".into(),
                    project_root: "/home/lingxi/lingxi/projects/original".into(),
                    additional_directories: vec!["/home/lingxi/shared".into()],
                    transcript_path: "/home/lingxi/.lingxi/projects/current/33333333-3333-4333-8333-333333333333.jsonl".into(),
                },
            },
        ),
        (
            "event/session_list.json",
            ClientEvent::SessionList {
                sessions: vec![SessionRowDto {
                    user_title: None,
                    activity_json: None,
                    uuid: "33333333-3333-4333-8333-333333333333".to_string(),
                    title: "Implement the parser".to_string(),
                    modified_rfc3339: "2026-06-02T12:00:00Z".to_string(),
                    message_count: 17,
                    mode: SessionModeDto::Code,
                    path: "/home/dev/.lingxi/sessions/33333333.jsonl".to_string(),
            workspace_path: None,
                }],
            },
        ),
        (
            "event/provider_model_catalog.json",
            ClientEvent::ProviderModelCatalog {
                providers: vec![client::protocol::listings::ProviderModelCatalogEntryDto {
                    provider_id: "anthropic".to_string(),
                    definition: Some(client::protocol::listings::ProviderDirectoryDefinitionDto {
                        base_url: "https://api.anthropic.com".to_string(),
                        protocol: "anthropic_messages".to_string(),
                        auth: "api_key".to_string(),
                        credential_env: Some("ANTHROPIC_API_KEY".to_string()),
                        default_model_id: "claude-opus-4-8".to_string(),
                        description: "Official provider".to_string(),
                    }),
                    provider_label: "Anthropic".to_string(),
                    models: vec![client::protocol::listings::ModelDetailsDto {
                        context_budget: None,
                        reference: "anthropic/claude-opus-4-8".to_string(),
                        provider_id: "anthropic".to_string(),
                        provider_label: "Anthropic".to_string(),
                        display_name: "Claude Opus 4.8".to_string(),
                        model_id: "claude-opus-4-8".to_string(),
                        description: Some("Large reasoning model".to_string()),
                        family: Some("claude".to_string()),
                        status: None,
                        release_date: None,
                        last_updated: None,
                        knowledge_cutoff: None,
                        input_modalities: vec!["text".to_string()],
                        output_modalities: vec!["text".to_string()],
                        context_window_tokens: None,
                        max_input_tokens: None,
                        max_output_tokens: None,
                        open_weights: None,
                        attachments: None,
                        temperature_control: None,
                        pricing: None,
                        capabilities: client::protocol::listings::ModelCapabilitiesDto {
                            streaming: true,
                            tools: true,
                            vision: false,
                            documents: false,
                            reasoning: true,
                            structured_output: false,
                        },
                        reasoning: client::protocol::controls::ReasoningControlSpecDto {
                            options: vec![
                                client::protocol::controls::ReasoningOptionDto {
                                    selection:
                                        client::protocol::controls::ReasoningSelectionDto::Automatic,
                                    persistable: true,
                                },
                                client::protocol::controls::ReasoningOptionDto {
                                    selection:
                                        client::protocol::controls::ReasoningSelectionDto::Disabled,
                                    persistable: true,
                                },
                                client::protocol::controls::ReasoningOptionDto {
                                    selection:
                                        client::protocol::controls::ReasoningSelectionDto::Enabled,
                                    persistable: true,
                                },
                                client::protocol::controls::ReasoningOptionDto {
                                    selection:
                                        client::protocol::controls::ReasoningSelectionDto::Level {
                                            id: "low".to_string(),
                                        },
                                    persistable: true,
                                },
                            ],
                            budget_range: None,
                            provider_default:
                                client::protocol::controls::ReasoningSelectionDto::Automatic,
                            forced_reasoning: false,
                            editable: true,
                            disabled_reason: None,
                        },
                        supports_fast_mode: false,
                        fusion_analyst_capable: false,
                    }],
                    group: None, connection_id: None,
                }],
            },
        ),
        (
            "event/model_list.json",
            ClientEvent::ModelList {
                models: vec![
                    "anthropic/claude-opus-4-8".to_string(),
                    "openai/gpt-5.5".to_string(),
                ],
                current: "anthropic/claude-opus-4-8".to_string(),
                current_model_source: None,
                details: Vec::new(),
            },
        ),
        (
            "event/model_changed.json",
            ClientEvent::ModelChanged {
                model: "openai/gpt-5.5".to_string(),
                model_source: None,
            },
        ),
        (
            "event/permission_mode_changed.json",
            ClientEvent::PermissionModeChanged {
                mode: "acceptEdits".to_string(),
            },
        ),
        (
            "event/conversation_controls_changed.json",
            ClientEvent::ConversationControlsChanged {
                controls: canonical_conversation_controls(),
            },
        ),
        (
            "event/fast_mode_changed.json",
            ClientEvent::FastModeChanged { enabled: true },
        ),
        (
            "event/configuration_operation.json",
            ClientEvent::ConfigurationOperation {
                domain: ConfigurationDomainDto::Plugin,
                operation_id: 41,
                status: ConfigurationOperationStatusDto::Succeeded,
                effect: ConfigurationEffectDto::Applied,
                message: Some("Saved plugin settings.".to_string()),
                details_json: Some(r#"{"scope":"user"}"#.to_string()),
            },
        ),
        (
            "event/skill_catalog.json",
            ClientEvent::SkillCatalog {
                catalog_json: r#"{"skills":[{"id":"user:greet","scope":"user","writable":true}]}"#
                    .to_string(),
            },
        ),
        (
            "event/skill_document.json",
            ClientEvent::SkillDocument {
                document_json: r#"{"id":"user:greet","content":"---\ndescription: greet\n---\n"}"#
                    .to_string(),
            },
        ),
        (
            "event/mcp_configuration_snapshot.json",
            ClientEvent::McpConfigurationSnapshot {
                snapshot_json:
                    r#"{"scopes":[{"scope":"user","raw_json":"{}"}],"runtime_servers":[]}"#
                        .to_string(),
            },
        ),
        (
            "event/plugin_catalog.json",
            ClientEvent::PluginCatalog {
                catalog_json: r#"{"installed":[{"name":"example-plugin","version":"2.0.0"}]}"#
                    .to_string(),
            },
        ),
        (
            "event/mcp_servers.json",
            ClientEvent::McpServers {
                servers: vec![
                    McpServerDto {
                        name: "filesystem".to_string(),
                        status: McpStatusDto::Connected,
                        transport: "stdio".to_string(),
                    },
                    McpServerDto {
                        name: "github".to_string(),
                        status: McpStatusDto::Error {
                            reason: "handshake timeout".to_string(),
                        },
                        transport: "http".to_string(),
                    },
                ],
            },
        ),
        (
            "event/skills.json",
            ClientEvent::Skills {
                skills: vec![
                    SkillDto {
                        name: "greet".to_string(),
                        source_dir: "/home/user/.lingxi/skills/greet".to_string(),
                    },
                    SkillDto {
                        name: "pr-review".to_string(),
                        source_dir: "/repo/.lingxi/skills/pr-review".to_string(),
                    },
                ],
            },
        ),
        (
            "event/typescript_lsp_mode_changed.json",
            ClientEvent::TypescriptLspModeChanged {
                requested: "auto".to_string(),
                effective: "off".to_string(),
                available: false,
            },
        ),
        (
            "event/hooks.json",
            ClientEvent::Hooks {
                hooks: vec![HookDto {
                    name: "format-on-write".to_string(),
                    event: "PostToolUse".to_string(),
                    matcher: Some("Write|Edit".into()),
                    timeout_ms: 60_000,
                    hook_type: Some("command".to_string()),
                    source: Some("User settings (~/.lingxi/settings.json)".to_string()),
                    content: Some("./format.sh".to_string()),
                    status_message: Some("Formatting".to_string()),
                    blocking: Some(true),
                    is_async: Some(false),
                    priority: Some(0),
                    async_rewake: Some(false),
                    async_timeout_ms: None,
                    if_condition: Some("Write(*.ts)".into()),
                }],
            },
        ),
        (
            "event/agents.json",
            ClientEvent::Agents {
                agents: vec![AgentDto {
                    name: "reviewer".to_string(),
                    description: "Reviews diffs for correctness".to_string(),
                    tools_allowed: vec!["Read".to_string(), "Grep".to_string()],
                }],
            },
        ),
        (
            "event/slash_command_catalog.json",
            ClientEvent::SlashCommandCatalog {
                commands: vec![SlashCommandDto {
                    name: "model".into(),
                    description: "Switch the active model".into(),
                    source: "builtin".to_string(),
                    aliases: vec!["m".into()],
                    argument_hint: Some("[model]".into()),
                    argument_names: Vec::new(),
                    menu_description: Some("Switch model".to_string()),
                    hidden: false,
                }],
            },
        ),
        (
            "event/slash_command_result.json",
            ClientEvent::SlashCommandResult {
                turn_id: Some(12),
                display: "Switched model to opus".into(),
                is_error: false,
            },
        ),
        (
            "event/memory_entries.json",
            ClientEvent::MemoryEntries {
                entries: vec![MemoryEntryDto {
                    path: "/home/dev/project/LINGXI.md".to_string(),
                    tier: MemoryTierDto::Project,
                    body: "# Project notes".to_string(),
                    age_days: 3,
                    size_bytes: 256,
                }],
            },
        ),
        (
            "event/status_snapshot.json",
            ClientEvent::StatusSnapshot {
                snapshot: canonical_status(),
            },
        ),
        (
            "event/settings_snapshot.json",
            ClientEvent::SettingsSnapshot {
                effective_json: r#"{"model":"claude-opus-4-7"}"#.to_string(),
                provenance_json: r#"{"model":"user-settings"}"#.to_string(),
                // Left `None` deliberately: the golden proves the ADDED
                // optional fields stay off the wire when unset, so a client
                // that predates them sees the byte-identical payload.
                files_json: None,
                active_json: None,
                locked: None,
                layers_json: None,
                merged_keys: None,
            },
        ),
        (
            "event/doctor_report.json",
            ClientEvent::DoctorReport {
                report: canonical_doctor(),
            },
        ),
        (
            "event/task_row.json",
            ClientEvent::TaskRow {
                task: canonical_task_row(),
            },
        ),
        (
            "event/task_output_chunk.json",
            ClientEvent::TaskOutputChunk {
                task_id: "b12345678".to_string(),
                content: "build output line\n".to_string(),
                total_lines: 128,
                truncated: false,
            },
        ),
        (
            "event/task_status_changed.json",
            ClientEvent::TaskStatusChanged {
                task_id: "b12345678".to_string(),
                status: TaskStatusDto::Running,
                origin_session_id: None,
                error: None,
            },
        ),
        (
            "event/coordinator_status.json",
            ClientEvent::CoordinatorStatus {
                active_workers: 0,
                team: None,
            },
        ),
        (
            "event/coordinator_worker.json",
            ClientEvent::CoordinatorWorker {
                worker: canonical_coordinator_worker(),
            },
        ),
        // ── PluginStatusChanged (§17.1 / §19.2) ───────────────────────────
        //
        // The READ half of the plugin enable/disable protocol, goldened one
        // row per NESTED `AppEventDto` variant like every `app_event` row
        // above — `every_variant_has_a_golden` compares TOP-LEVEL
        // `ClientEvent` tags only, and `app_event` is already covered, so
        // nothing in the repo would ask for this file. It is here because the
        // convention requires it, not because a gate demanded it.
        //
        // What the canonical instance is contracted to hold:
        //
        // 1. The payload is nested under the single `app_event` envelope, so
        //    `AppEventDto`'s variants stay off `ClientEvent`'s UniFFI enum
        //    metadata budget — the same structural reason the write half is
        //    nested under `ClientCommand::PluginCommand`.
        // 2. `plugin_id` is the BARE `enabledPlugins` key, spelled identically
        //    to the `command/plugin_command_*.json` pair. One name on the
        //    wire, read or write.
        // 3. `state` is a PRESENT, distinctly-tagged value — never `null`,
        //    never omitted. "Explicitly disabled" and "not found" must not
        //    collapse into the same payload (§19.2), which is why `disabled`
        //    is the value pinned here rather than the cheerier `loaded`.
        // 4. `state: "disabled"` is paired with `manifest_default_enabled:
        //    true` ON PURPOSE — the two fields DISAGREE. A golden where they
        //    agreed would still pass if an implementation derived one from
        //    the other; this pair can only be produced by carrying both
        //    across the wire independently, which is the actual contract
        //    (an explicit override beats the manifest default).
        (
            "event/thinking_delta.json",
            ClientEvent::ThinkingDelta {
                thinking: "Let me reason about this.".to_string(),
                signature: Some("sig_abc".to_string()),
            },
        ),
        (
            "event/usage_update.json",
            ClientEvent::UsageUpdate {
                is_snapshot: None,
                input_tokens: 1200,
                output_tokens: 340,
                cache_read_tokens: 800,
                cache_creation_tokens: 64,
            },
        ),
        (
            "event/api_retry.json",
            ClientEvent::ApiRetry {
                message: "rate limited".to_string(),
                attempt: 2,
                max_retries: 5,
                delay_ms: 1_000,
            },
        ),
        (
            "event/ask_user_question.json",
            ClientEvent::AskUserQuestion {
                request: AskUserQuestionRequestDto {
                    request_id: 9,
                    questions: vec![AskQuestionDto {
                        question: ClientTextDto::from_utf8(
                            "Which database should the app use?",
                        ),
                        header: ClientTextDto::from_utf8("Storage"),
                        options: vec![AskOptionDto {
                            label: ClientTextDto::from_utf8("SQLite"),
                            description: ClientTextDto::from_utf8(
                                "Local, file-backed, zero setup.",
                            ),
                            preview: Some(ClientTextDto::from_utf8("app.sqlite")),
                        }],
                        multi_select: false,
                    }],
                    timeout_secs: Some(120),
                    session_owned: false,
                },
            },
        ),
        (
            "event/ask_user_question_resolved.json",
            ClientEvent::AskUserQuestionResolved { request_id: 9 },
        ),
        (
            "event/permission_request_resolved.json",
            ClientEvent::PermissionRequestResolved {
                request_id: 10,
                resolution: PermissionResolutionDto::Expired,
            },
        ),
        (
            "event/commands_changed.json",
            ClientEvent::CommandsChanged {
                commands: vec![SlashCommandDto {
                    name: "compact".into(),
                    description: "Compact the conversation history.".into(),
                    source: "builtin".to_string(),
                    aliases: vec!["cmp".into()],
                    argument_hint: None,
                    argument_names: Vec::new(),
                    menu_description: Some("Compact chat".to_string()),
                    hidden: false,
                }],
            },
        ),
        (
            "event/attachment.json",
            ClientEvent::Attachment {
                attachment: AttachmentDto::NestedMemory {
                    display_path: "src/LINGXI.md".to_string(),
                },
            },
        ),
        (
            "event/audio_request.json",
            ClientEvent::AudioRequest {
                request: AudioOperationRequestDto {
                    identity: AudioOperationIdDto {
                        id: "00000000-0000-4000-8000-000000000007".to_string(),
                        generation: 2,
                        service_epoch: 3,
                    },
                    owner: AudioOwnerDto::Session {
                        session_id: "session-1".to_string(),
                    },
                    initiator: None,
                    timeout_budget_ms: Some(1_000),
                    route_policy: None,
                    max_payload_bytes: 12_533_760,
                    operation: AudioOperationDto::Listen {
                        language: Some("zh-CN".to_string()),
                    },
                },
            },
        ),
        (
            "event/audio_cancel.json",
            ClientEvent::AudioCancel {
                identity: AudioOperationIdDto {
                    id: "00000000-0000-4000-8000-000000000007".to_string(),
                    generation: 2,
                    service_epoch: 3,
                },
            },
        ),
        (
            "event/audio_capabilities_changed.json",
            ClientEvent::AudioCapabilitiesChanged {
                capabilities: AudioCapabilitySnapshotDto {
                    service_epoch: 3,
                    support_revision: 2,
                    supported_operations: vec![
                        AudioOperationKindDto::Listen,
                        AudioOperationKindDto::Speak,
                    ],
                    readiness: vec![AudioOperationReadinessDto {
                        operation: AudioOperationKindDto::Listen,
                        state: AudioReadinessStateDto::NeedsPermission,
                    }],
                    max_payload_bytes: 12_533_760,
                },
            },
        ),
        (
            "event/query_model_change.json",
            ClientEvent::QueryModelChange {
                to_model: "claude-sonnet-4".into(),
            },
        ),
        (
            "event/assistant_block_start.json",
            ClientEvent::AssistantBlockStart { block_key: 7 },
        ),
        (
            "event/assistant_block_identity.json",
            ClientEvent::AssistantBlockIdentity {
                block_key: 7,
                message_uuid: "assistant-row-1".into(),
            },
        ),
        (
            "event/user_transcript_row_identity.json",
            ClientEvent::UserTranscriptRowIdentity {
                row_token: "pending-user-row".into(),
                uuid: "persisted-user-row".into(),
            },
        ),
        (
            "event/assistant_transcript_row_uuids.json",
            ClientEvent::AssistantTranscriptRowUuids {
                message_id: "assistant-turn-1".into(),
                uuids: vec![Some("assistant-text-row-1".into()), None],
            },
        ),
        (
            "event/tombstone.json",
            ClientEvent::Tombstone {
                message: ServerFallbackTombstoneMessageDto {
                    uuid: "assistant-row-1".into(),
                    message_type: "assistant".into(),
                    timestamp: "2026-10-03T12:00:00.000Z".into(),
                    request_id: Some("request-1".into()),
                    request_ref_json: Some(r#"{"route":"native"}"#.into()),
                    message: ServerFallbackProviderMessageDto {
                        id: Some("provider-message-1".into()),
                        model: Some("claude-opus-4".into()),
                        stop_reason: Some("tool_use".into()),
                        stop_details_json: Some(r#"{"category":"cyber"}"#.into()),
                        usage_json: Some(r#"{"input_tokens":5,"output_tokens":2}"#.into()),
                        content_json: r#"[{"type":"text","text":"superseded"}]"#.into(),
                    },
                    is_api_error_message: Some(false),
                    supersedes_uuids: Some(vec!["assistant-row-0".into()]),
                },
                display_only: true,
            },
        ),
        (
            "event/refusal_continuation.json",
            ClientEvent::RefusalContinuation {
                phase: RefusalContinuationPhaseDto::Begin,
                salvage_text: "retained refusal text".into(),
                join: RefusalContinuationJoinDto::Exact,
                replaces_uuids: vec!["assistant-row-0".into()],
                display_salvage_text: true,
            },
        ),
        (
            "event/media_connection_request.json",
            ClientEvent::MediaConnectionRequest {
                request: MediaConnectionRequestDto {
                    request_id: "connection-1".into(),
                    connection_id: "route-1".into(),
                    session_id: "session-1".into(),
                    media_session_ref: MediaSessionRefDto {
                        id: "media-session-1".into(),
                    },
                    operation_id: MediaOperationIdDto {
                        id: "operation-1".into(),
                        generation: 1,
                        service_epoch: 2,
                    },
                    owner: MediaOwnerDto::Session {
                        session_id: "session-1".into(),
                    },
                    mode: MediaSessionModeDto::Audio,
                    intent: MediaSessionIntentDto::Observation,
                    audio_source: None,
                    video_source: None,
                    description: MediaSessionDescriptionDto {
                        kind: MediaSessionDescriptionTypeDto::Offer,
                        sdp: "v=0\\r\\n".into(),
                    },
                },
            },
        ),
        (
            "event/media_device_request.json",
            ClientEvent::MediaDeviceRequest {
                request: MediaDeviceRequestEnvelopeDto {
                    request_id: "device-1".into(),
                    request: MediaDeviceRequestDto::Open {
                        request: MediaDeviceOpenRequestDto {
                            identity: MediaOperationIdDto {
                                id: "operation-2".into(),
                                generation: 2,
                                service_epoch: 2,
                            },
                            owner: MediaOwnerDto::Session {
                                session_id: "session-1".into(),
                            },
                            initiator: None,
                            timeout_budget_ms: Some(1000),
                            max_payload_bytes: 1024,
                            request: MediaSessionRequestDto {
                                mode: MediaSessionModeDto::Audio,
                                intent: MediaSessionIntentDto::Observation,
                                audio_source: Some(MediaSourceRefDto { id: "mic-1".into() }),
                                video_source: None,
                            },
                        },
                    },
                },
            },
        ),
        (
            "event/media_service_response.json",
            ClientEvent::MediaServiceResponse {
                response: MediaServiceResponseDto {
                    request_id: "service-1".into(),
                    result: Some(MediaServiceResultDto::Operation {
                        operation_id: MediaOperationIdDto {
                            id: "operation-1".into(),
                            generation: 1,
                            service_epoch: 2,
                        },
                        incarnation: "00000000-0000-4000-8000-000000000001".into(),
                        result: MediaResultDto::Sources { sources: Vec::new() },
                    }),
                    error: None,
                },
            },
        ),
        (
            "event/media_service_settings_updated_response.json",
            ClientEvent::MediaServiceResponse {
                response: MediaServiceResponseDto {
                    request_id: "settings-1".into(),
                    result: Some(MediaServiceResultDto::SettingsUpdated),
                    error: None,
                },
            },
        ),
        (
            "event/media_service_connection_updated_response.json",
            ClientEvent::MediaServiceResponse {
                response: MediaServiceResponseDto {
                    request_id: "route-1".into(),
                    result: Some(MediaServiceResultDto::ConnectionUpdated),
                    error: None,
                },
            },
        ),
        ("event/context_manifest.json", ClientEvent::ContextManifest { manifest_json: "{\"projected\":false}".into() }),
        ("event/session_handoff_prepared.json", ClientEvent::SessionHandoffPrepared { request_id: "handoff-1".into(), source_session_id: "session-1".into(), source_mode: SessionModeDto::Code, target_mode: SessionModeDto::Chat, cutoff: "sha256:example:42".into(), summary: ClientTextDto::from_utf8("Summary") }),
        ("event/session_handoff_failed.json", ClientEvent::SessionHandoffFailed { request_id: "handoff-1".into(), message: "unavailable".into() }),
        (
            "event/media_control_request.json",
            ClientEvent::MediaControlRequest {
                request: MediaControlRequestDto {
                    request_id: "control-1".into(),
                    connection_id: "route-1".into(),
                    media_session_ref: MediaSessionRefDto {
                        id: "media-session-1".into(),
                    },
                    generation: 4,
                    action: MediaControlActionDto::FlushAudio {
                        target_sequence: 10,
                        target_sample_frames: 9600,
                    },
                },
            },
        ),
        (
            "event/media_control_close_request.json",
            ClientEvent::MediaControlRequest {
                request: MediaControlRequestDto {
                    request_id: "control-close-1".into(),
                    connection_id: "route-1".into(),
                    media_session_ref: MediaSessionRefDto {
                        id: "media-session-1".into(),
                    },
                    generation: 4,
                    action: MediaControlActionDto::Close,
                },
            },
        ),
    ]
}

/// Every `ClientCommand` variant, paired with its golden filename.
#[allow(clippy::too_many_lines)]
fn command_goldens() -> Vec<(&'static str, ClientCommand)> {
    vec![
        (
            "command/decision_configuration_changed.json",
            ClientCommand::DecisionConfigurationChanged { configured: true },
        ),
        (
            "command/decision_response.json",
            ClientCommand::DecisionResponse {
                request_id: DECISION_REQUEST_ID.into(),
                result_json: DECISION_RESULT_JSON.into(),
            },
        ),
        (
            "command/data_response.json",
            ClientCommand::DataResponse {
                request_id: DATA_REQUEST_ID.into(),
                result_json: DATA_RESULT_JSON.into(),
            },
        ),
        ("command/provider_accounts.json", ClientCommand::ProviderAccounts {operation_id: 7, action: "list".into(), request_json: "{}".into(), credential: None}),
        ("command/update_prompt_suggestion_context.json", ClientCommand::UpdatePromptSuggestionContext { session_id: "session-1".into(), focus: "focused".into(), input_empty: true, pending_permission: false, elicitation_active: false }),
        ("command/prompt_suggestion_feedback.json", ClientCommand::PromptSuggestionFeedback { session_id: "session-1".into(), uuid: "suggestion-1".into(), action: "accepted".into() }),
        ("command/record_prompt_suggestion_submission.json", ClientCommand::RecordPromptSuggestionSubmission { text: "Continue reviewing the implementation".into() }),
        ("command/fusion_admin.json", ClientCommand::FusionAdmin { command: client::protocol::commands::FusionAdminCommandDto { action: "save".into(), operation_id: Some(71), scope: Some("user".into()), target: None, revision: Some("abc".into()), payload_json: Some(r#"{"id":"review","name":"Review","config":{}}"#.into()) } }),
        ("command/side_chat_create.json",ClientCommand::SideChatCreate {request_id:"create-1".into(),initial_input:Some(ClientTextDto::from_code_units(vec![0xd800]))}),
        ("command/side_chat_restore.json",ClientCommand::SideChatRestore {side_id:"side-1".into(),checkpoint_json:"{}".into(),events_json:vec![]}),
        ("command/side_chat_list.json",ClientCommand::SideChatList {}),
        ("command/side_chat_get.json",ClientCommand::SideChatGet {side_id:"side-1".into()}),
        ("command/side_chat_end.json",ClientCommand::SideChatEnd {side_id:"side-1".into()}),
        ("command/side_chat_submit.json",ClientCommand::SideChatSubmit {side_id:"side-1".into(),request_id:"submit-1".into(),command_json:r#"{"type":"cancel"}"#.into()}),
        ("command/get_audio_session_context.json", ClientCommand::GetAudioSessionContext { request_id: "context-1".into() }),
        ("command/refresh_provider_catalog.json", ClientCommand::RefreshProviderCatalog { trigger: "network_restored".into() }),
        ("command/start_realtime_audio.json", ClientCommand::StartRealtimeAudio {request_json:r#"{"operationId":"audio-1"}"#.into()}),
        ("command/realtime_audio_input.json", ClientCommand::RealtimeAudioInput {input_json:r#"{"type":"commit_input"}"#.into()}),
        ("command/stop_realtime_audio.json", ClientCommand::StopRealtimeAudio),
        ("command/cron_run_started.json", ClientCommand::CronRunStarted {run_id: "run-1".into(), session_id: "session-1".into(), transcript_path: "/project/session.jsonl".into(), session_mode: "code".into(), session_scope_key: Some("scope-1".into())}),
        ("command/cron_run_completed.json", ClientCommand::CronRunCompleted {run_id: "run-1".into(), session_id: Some("session-1".into()), summary: Some("Completed".into()), error: None}),
        ("command/scheduled_run_turn.json", ClientCommand::ScheduledRunTurn {run_id: "run-1".into(), prompt: "Daily brief".into(), model: "openai/model".into(), reasoning: ReasoningSelectionDto::Automatic}),
        ("command/task_message.json", ClientCommand::TaskMessage { task_id: "a12345678".into(), message: "Please continue the review.".into() }),
        ("command/cron_manage.json", ClientCommand::CronManage {
            request_id: "cron-1".into(),
            request: client::protocol::commands::CronRequestDto {
            automation: None,
                action: "list".into(), id: None, cron: None, prompt: None,
                recurring: None, durable: None, expires_at: None, no_expiry: None,
            },
        }),
        (
            "command/send_audio_prompt.json",
            ClientCommand::SendAudioPrompt {
                session_id: "session-1".into(),
                profile_id: "fixture".into(),
                model: "glm-4-voice".into(),
                turn_id: 17,
                text: "".into(),
                wav_base64: "UklGRiYAAABXQVZFZm10IBAAAAABAAEAgD4AAAB9AAACABAAZGF0YQIAAAAAAA==".into(),
            },
        ),
        (
            "command/send_prompt.json",
            ClientCommand::SendPrompt {
                text: "summarize the diff".into(),
                prompt_mode: Some(PromptModeDto::Normal),
                images: vec![ImageRefDto {
                    media_type: "image/png".to_string(),
                    base64: "iVBORw0KGgo=".to_string(),
                }],
                turn_id: Some(1),
                visualization_context: None,
            },
        ),
        (
            "command/cancel.json",
            ClientCommand::Cancel { turn_id: Some(1) },
        ),
        (
            "command/attach_turn.json",
            ClientCommand::AttachTurn {
                turn_id: 1,
                after_sequence: Some(4),
            },
        ),
        (
            "command/resume_turn.json",
            ClientCommand::ResumeTurn { turn_id: 1 },
        ),
        (
            "command/pause_turn.json",
            ClientCommand::PauseTurn {
                turn_id: 1,
                reason: "background_time_expired".to_string(),
            },
        ),
        (
            "command/set_typescript_lsp_mode.json",
            ClientCommand::SetTypescriptLspMode {
                mode: "auto".to_string(),
            },
        ),
        (
            "command/approve_permission.json",
            ClientCommand::ApprovePermission {
                request_id: 7,
                response: PermissionResponseDto::AllowOnce,
            },
        ),
        (
            "command/deny_permission.json",
            ClientCommand::DenyPermission { request_id: 7 },
        ),
        (
            "command/approve_computer_access.json",
            ClientCommand::ApproveComputerAccess {
                request_id: 42,
                response: ComputerAccessResponseDto {
                    granted_apps: vec!["Slack".to_string()],
                    clipboard_read: false,
                    clipboard_write: false,
                    system_key_combos: false,
                    interaction_action: None,
                    preferred_mode: None,
                },
            },
        ),
        (
            "command/deny_computer_access.json",
            ClientCommand::DenyComputerAccess { request_id: 42 },
        ),
        (
            "command/set_plan_mode.json",
            ClientCommand::SetPlanMode { enabled: true },
        ),
        (
            "command/set_permission_mode.json",
            ClientCommand::SetPermissionMode {
                mode: "acceptEdits".to_string(),
            },
        ),
        (
            "command/initialize_proactivity.json",
            ClientCommand::InitializeProactivity {
                proactivity: Some(true),
                reinitialize: None,
            },
        ),
        (
            "command/set_proactivity_level.json",
            ClientCommand::SetProactivityLevel {
                level: "proactive".to_string(),
                offer_bypass: Some(false),
            },
        ),
        (
            "command/set_model.json",
            ClientCommand::SetModel {
                model: ClientTextDto::from_utf8("claude-sonnet-4-5"),
            },
        ),
        ("command/list_models.json", ClientCommand::ListModels),
        (
            "command/get_conversation_controls.json",
            ClientCommand::GetConversationControls,
        ),
        (
            "command/set_reasoning_selection.json",
            ClientCommand::SetReasoningSelection {
                selection: ReasoningSelectionDto::TokenBudget { tokens: 2048 },
            },
        ),
        (
            "command/set_fast_mode.json",
            ClientCommand::SetFastMode { enabled: true },
        ),
        (
            "command/run_slash_command.json",
            ClientCommand::RunSlashCommand {
                raw: "/model opus".into(),
                images: vec![client::protocol::commands::ImageRefDto {
                    media_type: "image/png".into(),
                    base64: "aGVsbG8=".into(),
                }],
                turn_id: Some(7),
            },
        ),
        (
            "command/refresh_listings.json",
            ClientCommand::RefreshListings {
                which: vec![ListingKindDto::Mcp, ListingKindDto::Agents],
            },
        ),
        (
            "command/list_session_agents.json",
            ClientCommand::ListSessionAgents,
        ),
        (
            "command/load_session_agent_transcript.json",
            ClientCommand::LoadSessionAgentTranscript {
                agent_id: "agent:aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".to_string(),
            },
        ),
        (
            "command/new_session.json",
            ClientCommand::NewSession {
                cwd: Some("/home/dev/project".to_string()),
                model: Some(ClientTextDto::from_utf8("claude-opus-4-7")),
                mode: SessionModeDto::Code,
            },
        ),
        (
            "command/resume_session.json",
            ClientCommand::ResumeSession {
                session_id: "44444444-4444-4444-8444-444444444444".to_string(),
                cwd: Some("/home/dev/project".to_string()),
                expected_mode: SessionModeDto::Code,
            },
        ),
        (
            "command/list_sessions.json",
            ClientCommand::ListSessions { limit: Some(20), mode: Some(SessionModeDto::Chat) },
        ),
        (
            "command/fork_session.json",
            ClientCommand::ForkSession {
                session_id: "44444444-4444-4444-8444-444444444444".to_string(),
                target_mode: SessionModeDto::Chat,
            },
        ),
        ("command/force_compact.json", ClientCommand::ForceCompact),
        ("command/clear_session.json", ClientCommand::ClearSession),
        (
            "command/ui_attach.json",
            ClientCommand::UiAttach {
                surface: UiSurfaceDto::Desktop,
                client_id: "electron-window-1".to_string(),
            },
        ),
        (
            "command/ui_detach.json",
            ClientCommand::UiDetach {
                client_id: "electron-window-1".to_string(),
            },
        ),
        (
            "command/ui_render.json",
            ClientCommand::UiRender {
                request_id: "render-1".into(),
                request_json: r#"{"subtype":"ui_render"}"#.into(),
            },
        ),
        (
            "command/ui_client_module.json",
            ClientCommand::UiClientModule {
                request_id: "module-1".into(),
                plugin: "review".into(),
            },
        ),
        (
            "command/ui_message.json",
            ClientCommand::UiMessage {
                request_id: "message-1".into(),
                request_json: r#"{"subtype":"ui_message"}"#.into(),
            },
        ),
        (
            "command/ui_client_fault.json",
            ClientCommand::UiClientFault {
                request_id: "fault-1".into(),
                request_json: r#"{"subtype":"ui_client_fault"}"#.into(),
            },
        ),
        (
            "command/ui_client_press.json",
            ClientCommand::UiClientPress {
                request_id: "press-1".into(),
                request_json: r#"{"subtype":"ui_client_press"}"#.into(),
            },
        ),
        (
            "command/ui_press.json",
            ClientCommand::UiPress {
                request_id: "parent-press-1".into(),
                request_json: r#"{"subtype":"ui_press"}"#.into(),
            },
        ),
        (
            "command/ui_input.json",
            ClientCommand::UiInput {
                request_id: "parent-input-1".into(),
                request_json: r#"{"subtype":"ui_input"}"#.into(),
            },
        ),
        (
            "command/ui_select.json",
            ClientCommand::UiSelect {
                request_id: "parent-select-1".into(),
                request_json: r#"{"subtype":"ui_select"}"#.into(),
            },
        ),
        (
            "command/ui_client_operation.json",
            ClientCommand::UiClientOperation {
                request_id: "operation-1".into(),
                operation_json: r#"{"subtype":"mount"}"#.into(),
            },
        ),
        (
            "command/task_list.json",
            ClientCommand::TaskList {
                request_id: None,
                status_filter: Some(TaskStatusDto::Running),
            },
        ),
        (
            "command/task_output.json",
            ClientCommand::TaskOutput {
                task_id: "b12345678".to_string(),
                offset: 0,
            },
        ),
        (
            "command/task_stop.json",
            ClientCommand::TaskStop {
                task_id: "b12345678".to_string(),
            },
        ),
        (
            "command/resume_workflow.json",
            ClientCommand::ResumeWorkflow {
                task_id: "w12345678".to_string(),
            },
        ),
        (
            // Ordered pairs serialize as the established JSON answer object.
            "command/answer_ask_user_question.json",
            ClientCommand::AnswerAskUserQuestion {
                request_id: 9,
                answers: AskUserQuestionAnswersDto {
                    pairs: vec![AskUserQuestionAnswerDto {
                        question: ClientTextDto::from_utf8(
                            "Which database should the app use?",
                        ),
                        answer: ClientTextDto::from_utf8("SQLite"),
                    }],
                },
            },
        ),
        (
            "command/cancel_ask_user_question.json",
            ClientCommand::CancelAskUserQuestion { request_id: 9 },
        ),
        ("command/request_exit.json", ClientCommand::RequestExit),
        // ── PluginCommand (§17.1 / §19.2) ─────────────────────────────────
        //
        // TWO rows for ONE `ClientCommand` variant, on purpose.
        //
        // `every_variant_has_a_golden` compares TOP-LEVEL tags only, so a
        // single `plugin_command` row satisfies it while leaving the nested
        // `PluginCommandDto` — where every field of this feature actually
        // lives — entirely unpinned. That is the same blind spot the
        // `AppEventDto` rows above already work around: they are goldened one
        // row per NESTED variant (`event/app_details_changed.json`, …), never
        // one row for the `app_event` envelope. These follow that convention.
        //
        // What the pair is contracted to hold, beyond "whatever serde emits":
        //
        // 1. The operation is a nested OBJECT under `command`, never
        //    `#[serde(flatten)]`ed onto the envelope. Flattening would move
        //    §17.1's operations onto `ClientCommand`'s 16 KiB UniFFI metadata
        //    budget (see `CLIENT_COMMAND_METADATA_BUDGET`), which detonates at
        //    const-eval on both mobile builds. The `command` sub-object in
        //    both goldens is what makes that structural choice byte-visible.
        // 2. `plugin_id` is the BARE `enabledPlugins` key — no `@marketplace`
        //    suffix — and it is spelled identically on the write path
        //    (`set_enabled`) and the read path (`get_status`). One name on the
        //    wire, read or write (`PluginStatusDto::plugin_id`).
        // 3. `set_enabled` carries exactly `{plugin_id, enabled}`. There is no
        //    companion "override" / "use default" flag: writing `enabled` IS
        //    the only way to toggle, and `manifest_default_enabled` is
        //    reported back on the event, never sent up. A third key appearing
        //    here is a contract change, not a detail.
        // 4. `get_status` carries exactly `{plugin_id}` — a pure read with no
        //    payload; its answer arrives as `AppEventDto::PluginStatusChanged`.
        (
            "command/update_settings.json",
            ClientCommand::UpdateSettings {
                destination: WritableScopeDto::User,
                patch_json: r#"{"outputStyle":"terse"}"#.to_string(),
            },
        ),
        (
            "command/update_permission_rules.json",
            ClientCommand::UpdatePermissionRules {
                destination: WritableScopeDto::Project,
                behavior: PermissionBehaviorDto::Allow,
                add: vec!["Bash(ls:*)".to_string()],
                remove: vec![],
            },
        ),
        (
            "command/set_default_permission_mode.json",
            ClientCommand::SetDefaultPermissionMode {
                destination: WritableScopeDto::User,
                mode: "acceptEdits".to_string(),
            },
        ),
        (
            "command/update_workspace_directories.json",
            ClientCommand::UpdateWorkspaceDirectories {
                destination: WritableScopeDto::Local,
                add: vec!["/tmp/extra".to_string()],
                remove: vec![],
            },
        ),
        (
            "command/upsert_mcp_server.json",
            ClientCommand::UpsertMcpServer {
                scope: WritableScopeDto::Project,
                name: "linear".to_string(),
                config_json: r#"{"command":"npx","args":["-y","linear-mcp"]}"#.to_string(),
            },
        ),
        (
            "command/remove_mcp_server.json",
            ClientCommand::RemoveMcpServer {
                scope: WritableScopeDto::User,
                name: "linear".to_string(),
            },
        ),
        (
            "command/skill_admin.json",
            ClientCommand::SkillAdmin {
                command: SkillAdminCommandDto {
                    action: "save_document".to_string(),
                    operation_id: Some(31),
                    target: None,
                    scope: None,
                    revision: Some("a".repeat(64)),
                    payload_json: Some(
                        r#"{"skill_id":"/home/dev/.lingxi/skills/greet","content":"---\ndescription: greet\n---\n"}"#
                            .to_string(),
                    ),
                },
            },
        ),
        (
            "command/mcp_admin.json",
            ClientCommand::McpAdmin {
                command: McpAdminCommandDto {
                    action: "save_server".to_string(),
                    operation_id: Some(32),
                    target: None,
                    scope: None,
                    revision: Some("b".repeat(64)),
                    payload_json: Some(
                        r#"{"scope":"project","name":"filesystem","config":{"command":"npx","args":["-y","@modelcontextprotocol/server-filesystem"]}}"#
                            .to_string(),
                    ),
                },
            },
        ),
        (
            "command/plugin_admin.json",
            ClientCommand::PluginAdmin {
                command: PluginAdminCommandDto {
                    action: "preview_operation".to_string(),
                    operation_id: Some(33),
                    target: None,
                    scope: None,
                    revision: Some("c".repeat(64)),
                    payload_json: Some(
                        r#"{"action":"install","plugin_id":"example-plugin"}"#.to_string(),
                    ),
                },
            },
        ),
        (
            "command/hook_admin.json",
            ClientCommand::HookAdmin {
                command: HookAdminCommandDto {
                    action: "save_document".to_string(),
                    operation_id: Some(34),
                    target: None,
                    scope: None,
                    revision: Some("d".repeat(64)),
                    payload_json: Some(
                        r#"{"scope":"local","hooks":{"preToolUse":[]}}"#.to_string(),
                    ),
                },
            },
        ),
        (
            "command/audio_response.json",
            ClientCommand::AudioResponse {
                identity: AudioOperationIdDto {
                    id: "00000000-0000-4000-8000-000000000007".to_string(),
                    generation: 2,
                    service_epoch: 3,
                },
                result: AudioOperationResultDto::Transcript {
                    text: "你好".to_string(),
                    language: Some("zh-CN".to_string()),
                    confidence: Some(0.9),
                },
            },
        ),
        (
            "command/update_audio_capabilities.json",
            ClientCommand::UpdateAudioCapabilities {
                capabilities: AudioCapabilitySnapshotDto {
                    service_epoch: 3,
                    support_revision: 2,
                    supported_operations: vec![
                        AudioOperationKindDto::Listen,
                        AudioOperationKindDto::Speak,
                    ],
                    readiness: vec![AudioOperationReadinessDto {
                        operation: AudioOperationKindDto::Listen,
                        state: AudioReadinessStateDto::NeedsPermission,
                    }],
                    max_payload_bytes: 12_533_760,
                },
            },
        ),
        (
            "command/media_connection_response.json",
            ClientCommand::MediaConnectionResponse {
                response: MediaConnectionResponseDto {
                    request_id: "connection-1".into(),
                    connection_id: "route-1".into(),
                    media_session_ref: MediaSessionRefDto {
                        id: "media-session-1".into(),
                    },
                    description: Some(MediaSessionDescriptionDto {
                        kind: MediaSessionDescriptionTypeDto::Answer,
                        sdp: "v=0\\r\\n".into(),
                    }),
                    error: None,
                },
            },
        ),
        (
            "command/media_device_response.json",
            ClientCommand::MediaDeviceResponse {
                response: MediaDeviceResponseDto {
                    request_id: "device-1".into(),
                    result: MediaDeviceResultDto::Opened {
                        lease: MediaDeviceLeaseDto {
                            lease_id: "lease-1".into(),
                        },
                    },
                },
            },
        ),
        (
            "command/media_device_open_failed_without_resource.json",
            ClientCommand::MediaDeviceResponse {
                response: MediaDeviceResponseDto {
                    request_id: "device-2".into(),
                    result: MediaDeviceResultDto::OpenFailedWithoutResource {
                        error: MediaErrorDto {
                            kind: MediaErrorKindDto::PermissionDenied,
                            message: "permission denied before opening the device".into(),
                        },
                    },
                },
            },
        ),
        (
            "command/media_service_execute_request.json",
            ClientCommand::MediaServiceRequest {
                request: MediaServiceRequestDto {
                    request_id: "service-1".into(),
                    action: MediaServiceActionDto::Execute {
                        operation: MediaOperationDto::Sources {
                            kind: Some(MediaKindDto::Audio),
                            usage: Some(MediaSourceUsageDto::Transcribe),
                        },
                        timeout_budget_ms: Some(1000),
                        max_payload_bytes: Some(1024),
                    },
                },
            },
        ),
        (
            "command/media_service_read_request.json",
            ClientCommand::MediaServiceRequest {
                request: MediaServiceRequestDto {
                    request_id: "service-read-1".into(),
                    action: MediaServiceActionDto::ReadMedia {
                        media_ref: "asset-1".into(),
                    },
                },
            },
        ),
        (
            "command/media_service_cancel_request.json",
            ClientCommand::MediaServiceRequest {
                request: MediaServiceRequestDto {
                    request_id: "service-cancel-1".into(),
                    action: MediaServiceActionDto::Cancel {
                        operation_id: MediaOperationIdDto {
                            id: "operation-1".into(),
                            generation: 1,
                            service_epoch: 2,
                        },
                        incarnation: "00000000-0000-4000-8000-000000000001".into(),
                    },
                },
            },
        ),
        (
            "command/media_service_update_audio_settings_request.json",
            ClientCommand::MediaServiceRequest {
                request: MediaServiceRequestDto {
                    request_id: "settings-1".into(),
                    action: MediaServiceActionDto::UpdateAudioSettings {
                        configuration_json:
                            r#"{"version":4,"vendor_extension":{"future_field":true}}"#
                                .into(),
                    },
                },
            },
        ),
        (
            "command/media_service_register_connection_request.json",
            ClientCommand::MediaServiceRequest {
                request: MediaServiceRequestDto {
                    request_id: "route-1".into(),
                    action: MediaServiceActionDto::RegisterConnection {
                        connection_id: "approved-route".into(),
                        label: "Approved screen and audio route".into(),
                        supported_modes: vec![MediaSessionModeDto::AudioVideo],
                        source_kinds: vec![
                            MediaSourceKindDto::Microphone,
                            MediaSourceKindDto::Screen,
                        ],
                    },
                },
            },
        ),
        (
            "command/media_service_unregister_connection_request.json",
            ClientCommand::MediaServiceRequest {
                request: MediaServiceRequestDto {
                    request_id: "route-2".into(),
                    action: MediaServiceActionDto::UnregisterConnection {
                        connection_id: "approved-route".into(),
                    },
                },
            },
        ),
        (
            "command/media_control_response.json",
            ClientCommand::MediaControlResponse {
                response: MediaControlResponseDto {
                    request_id: "control-1".into(),
                    connection_id: "route-1".into(),
                    media_session_ref: MediaSessionRefDto {
                        id: "media-session-1".into(),
                    },
                    generation: 4,
                    receipt: Some(MediaRenderReceiptDto {
                        accepted_sample_frames: 0,
                        played_sample_frames: 9600,
                        rendered_at_unix_ms: Some(1_234_567),
                    }),
                    error: None,
                },
            },
        ),
        ("command/prepare_session_handoff.json", ClientCommand::PrepareSessionHandoff { request_id: "handoff-1".into(), target_mode: SessionModeDto::Chat }),
        ("command/cancel_session_handoff.json", ClientCommand::CancelSessionHandoff { request_id: "handoff-1".into() }),
        ("command/retry_session_handoff.json", ClientCommand::RetrySessionHandoff { request_id: "handoff-1".into() }),
        ("command/get_context_manifest.json", ClientCommand::GetContextManifest),
        (
            "command/update_media_session_modes.json",
            ClientCommand::UpdateMediaSessionModes {
                modes: vec![MediaSessionModeDto::Audio],
            },
        ),
    ]
}

// ─────────────────────────────────────────────────────────────────────────────
// Variant-coverage anchor
// ─────────────────────────────────────────────────────────────────────────────

/// Read the `snake_case` wire tags declared by one `#[serde(tag = "type",
/// rename_all = "snake_case")]` enum straight out of the crate source.
///
/// This exists because `ClientCommand` / `ClientEvent` are `#[non_exhaustive]`:
/// an integration test is a DOWNSTREAM crate, so a `match` over them always
/// needs a wildcard arm and the compiler can never force a new variant to be
/// handled here. Parsing the declaration is the only mechanism left that makes
/// adding a variant automatically visible to [`every_variant_has_a_golden`] —
/// a hand-maintained count or variant list would just drift the same way the
/// goldens did.
fn declared_wire_tags(source_file: &str, enum_name: &str) -> BTreeSet<String> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src/protocol")
        .join(source_file);
    let src = fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    let syntax = syn::parse_file(&src).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()));
    let macro_name = match enum_name {
        "ClientCommand" => "define_client_command",
        "ClientEvent" => "define_client_event",
        _ => panic!("no protocol macro registered for {enum_name}"),
    };
    let invocation = syntax
        .items
        .iter()
        .find_map(|item| match item {
            syn::Item::Macro(item) if item.mac.path.is_ident(macro_name) => Some(&item.mac),
            _ => None,
        })
        .unwrap_or_else(|| panic!("`{macro_name}!` invocation not found in {source_file}"));
    let enum_source = format!("enum {enum_name} {{ {} }}", invocation.tokens);
    let parsed: syn::ItemEnum = syn::parse_str(&enum_source)
        .unwrap_or_else(|e| panic!("parse {enum_name} variants from {source_file}: {e}"));

    let tags: BTreeSet<String> = parsed
        .variants
        .iter()
        .map(|variant| {
            serde_variant_rename(&variant.attrs)
                .unwrap_or_else(|| to_snake_case(&variant.ident.to_string()))
        })
        .collect();
    assert!(
        !tags.is_empty(),
        "no variants parsed out of {enum_name} — the macro extractor is broken, not the enum"
    );
    tags
}

fn serde_variant_rename(attrs: &[syn::Attribute]) -> Option<String> {
    use syn::{Expr, Lit, Meta};

    for attr in attrs.iter().filter(|attr| attr.path().is_ident("serde")) {
        let entries = attr
            .parse_args_with(syn::punctuated::Punctuated::<Meta, syn::Token![,]>::parse_terminated)
            .expect("serde variant attributes use valid metadata syntax");
        for entry in entries {
            let Meta::NameValue(name_value) = entry else {
                continue;
            };
            if !name_value.path.is_ident("rename") {
                continue;
            }
            if let Expr::Lit(syn::ExprLit {
                lit: Lit::Str(value),
                ..
            }) = name_value.value
            {
                return Some(value.value());
            }
        }
    }
    None
}

/// serde's `rename_all = "snake_case"` rule: lowercase, `_` before each
/// non-leading uppercase letter.
fn to_snake_case(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 4);
    for (i, ch) in name.chars().enumerate() {
        if ch.is_ascii_uppercase() {
            if i != 0 {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

/// The wire tags actually covered by a golden table.
fn goldened_wire_tags<T: Serialize>(goldens: &[(&'static str, T)]) -> BTreeSet<String> {
    goldens
        .iter()
        .map(|(filename, value)| {
            // Keep this as raw JSON text. Going through `Value` requires Rust
            // Unicode strings and rejects the exact escaped surrogate units
            // carried by `ClientTextDto` in command snapshots.
            let json = serde_json::to_string(value)
                .unwrap_or_else(|e| panic!("serialize golden instance for {filename}: {e}"));
            json.strip_prefix(r#"{"type":""#)
                .and_then(|tagged| tagged.split_once('"').map(|(tag, _)| tag))
                .unwrap_or_else(|| panic!("golden {filename} is not internally tagged on `type`"))
                .to_string()
        })
        .collect()
}

/// The permission DTOs — one golden per `PermissionKindDto` variant + the
/// resolution + the worker-bearing request.
fn permission_request_goldens() -> Vec<(&'static str, PermissionRequest)> {
    vec![
        (
            "permission/request_tool_use_confirm.json",
            PermissionRequest {
                request_id: 7,
                kind: PermissionKindDto::ToolUseConfirm {
                    tool_name: "Bash".to_string(),
                    tool_input_json: r#"{"command":"ls -la"}"#.to_string(),
                    default_allow: false,
                },
                worker: None,
                owner: None,
                suppress_always_allow_rule: false,
                auto_mode_prompt: None,
            },
        ),
        (
            "permission/request_exit_plan_mode.json",
            PermissionRequest {
                request_id: 8,
                kind: PermissionKindDto::ExitPlanMode {
                    plan: "1. read files\n2. edit".to_string(),
                },
                worker: None,
                owner: None,
                suppress_always_allow_rule: false,
                auto_mode_prompt: None,
            },
        ),
        (
            "permission/request_bypass_permissions_mode.json",
            PermissionRequest {
                request_id: 9,
                kind: PermissionKindDto::BypassPermissionsMode,
                worker: None,
                owner: None,
                suppress_always_allow_rule: false,
                auto_mode_prompt: None,
            },
        ),
        (
            "permission/request_with_worker.json",
            PermissionRequest {
                request_id: 10,
                kind: PermissionKindDto::ToolUseConfirm {
                    tool_name: "Edit".to_string(),
                    tool_input_json: r#"{"file_path":"/tmp/x"}"#.to_string(),
                    default_allow: true,
                },
                worker: Some(WorkerInfoDto {
                    name: "reviewer".to_string(),
                    color: "cyan".to_string(),
                    team: None,
                }),
                owner: None,
                suppress_always_allow_rule: false,
                auto_mode_prompt: None,
            },
        ),
    ]
}

/// The `computer` tool `request_access` DTOs — one golden per
/// `ComputerAccessRequestDto` example (`tcc_state` present / absent) plus the
/// response.
fn computer_access_goldens() -> Vec<(&'static str, ComputerAccessRequestDto)> {
    vec![
        (
            "computer_access/request_with_tcc_state.json",
            ComputerAccessRequestDto {
                request_id: 42,
                reason: "automate chat".to_string(),
                apps: vec![
                    RequestedAppDto {
                        label: "Slack".to_string(),
                    },
                    RequestedAppDto {
                        label: "Chrome".to_string(),
                    },
                ],
                tier: AccessTierDto::Full,
                clipboard_read: false,
                clipboard_write: false,
                system_key_combos: false,
                tcc_state: Some(TccStateDto {
                    accessibility: true,
                    screen_recording: false,
                }),
                interaction: None,
            },
        ),
        (
            "computer_access/request_without_tcc_state.json",
            ComputerAccessRequestDto {
                request_id: 7,
                reason: "read the clipboard".to_string(),
                apps: vec![RequestedAppDto {
                    label: "Notes".to_string(),
                }],
                tier: AccessTierDto::Read,
                clipboard_read: true,
                clipboard_write: false,
                system_key_combos: false,
                tcc_state: None,
                interaction: None,
            },
        ),
    ]
}

/// The error DTOs — one golden per `ClientError` variant.
fn error_goldens() -> Vec<(&'static str, ClientError)> {
    vec![
        (
            "error/transport.json",
            ClientError::Transport {
                message: "socket closed".to_string(),
            },
        ),
        (
            "error/protocol.json",
            ClientError::Protocol {
                message: "unknown frame tag".to_string(),
            },
        ),
        (
            "error/rejected.json",
            ClientError::Rejected {
                message: "permission denied".to_string(),
            },
        ),
        (
            "error/not_found.json",
            ClientError::NotFound {
                message: "no such session".to_string(),
            },
        ),
        (
            "error/internal.json",
            ClientError::Internal {
                message: "unexpected state".to_string(),
            },
        ),
    ]
}

// ── shared canonical sub-instances ────────────────────────────────────────────

fn canonical_cost() -> CostDto {
    CostDto {
        total_usd: 0.0123,
        input_tokens: 1200,
        output_tokens: 340,
        api_calls: 3,
        session_duration_secs: 42,
        formatted: "$0.0123".to_string(),
        by_account: vec![],
    }
}

/// The `MessageDto` block set — ONE block of each `MessageBlockDto` kind, in the
/// TUI scrollback render order. This is the block-set parity anchor (plan F1-02 /
/// F1-08): the golden enumerates exactly `Text | Thinking | RedactedThinking |
/// CompactBoundary | ToolUse | ToolResult`.
fn canonical_message() -> MessageDto {
    MessageDto {
        transcript_uuid: None,
        skill_name: None,
        sent_at_ms: None,
        loop_wakeup: None,
        visualization_context: None,
        role: "assistant".to_string(),
        blocks: vec![
            MessageBlockDto::Text {
                text: "Here is the plan.".into(),
            },
            MessageBlockDto::Thinking {
                thinking: "I should read the file first.".to_string(),
                signature: Some("sig_think".to_string()),
            },
            MessageBlockDto::RedactedThinking {
                data: "REDACTED_BASE64".to_string(),
            },
            MessageBlockDto::CompactBoundary {
                messages_before: 12,
                messages_after: 3,
                summary: "hidden compact summary".to_string(),
            },
            MessageBlockDto::ToolUse {
                id: "toolu_01".to_string(),
                tool: "Edit".to_string(),
                input_json: r#"{"file_path":"/tmp/x","old_string":"a","new_string":"b"}"#
                    .to_string(),
                header: ToolHeaderDto {
                    verb: ToolVerbDto::Update,
                    icon: None,
                    label: "Edit".to_string(),
                    primary: None,
                    qualifier: None,
                    count: None,
                    sub_line: None,
                    title: "Edit".to_string(),
                },
            },
            MessageBlockDto::ToolResult {
                id: "toolu_01".to_string(),
                tool: "Edit".to_string(),
                result_json: r#"{"ok":true}"#.to_string(),
                is_error: false,
                display: ToolResultDisplayDto {
                    headline: None,
                    headline_kind: None,
                    headline_args: Vec::new(),
                    diff: None,
                    body: None,
                    body_lines: 0,
                    body_truncated: false,
                    collapsed: false,
                },
            },
        ],
        images: Vec::new(),
    }
}

fn canonical_status() -> StatusSnapshotDto {
    StatusSnapshotDto {
        session_id: "11111111-1111-4111-8111-111111111111".to_string(),
        model: "claude-opus-4-7".to_string(),
        model_source: None,
        n_messages: 17,
        total_cost_usd: 0.0123,
        input_tokens: 1200,
        output_tokens: 340,
        n_mcp_connected: 1,
        n_mcp_total: 2,
        n_hooks: 1,
        n_agents: 1,
        started_at: "2026-06-02T12:00:00Z".to_string(),
        cwd: "/home/dev/project".to_string(),
        status_line: Some("opus | $0.0123".to_string()),
        active_workers: Some(2),
    }
}

fn canonical_conversation_controls() -> ConversationControlsDto {
    ConversationControlsDto {
        plan_active: false,
        qualified_model: "gemini/gemini-2.5-pro".to_string(),
        permission: PermissionControlStateDto {
            requested: "auto".to_string(),
            effective: "acceptEdits".to_string(),
            options: vec![
                PermissionModeOptionDto {
                    mode: "default".to_string(),
                    available: true,
                    disabled_reason: None,
                },
                PermissionModeOptionDto {
                    mode: "acceptEdits".to_string(),
                    available: true,
                    disabled_reason: None,
                },
                PermissionModeOptionDto {
                    mode: "plan".to_string(),
                    available: true,
                    disabled_reason: None,
                },
                PermissionModeOptionDto {
                    mode: "auto".to_string(),
                    available: true,
                    disabled_reason: None,
                },
                PermissionModeOptionDto {
                    mode: "dontAsk".to_string(),
                    available: true,
                    disabled_reason: None,
                },
                PermissionModeOptionDto {
                    mode: "bypassPermissions".to_string(),
                    available: false,
                    disabled_reason: Some(ControlDisabledReasonDto {
                        code: "not_yet_available".to_string(),
                        message: Some("Bypass permissions is not available on iOS".to_string()),
                    }),
                },
            ],
        },
        reasoning: ReasoningControlStateDto {
            requested: ReasoningSelectionDto::TokenBudget { tokens: 2048 },
            effective: ReasoningSelectionDto::TokenBudget { tokens: 2048 },
            spec: ReasoningControlSpecDto {
                options: vec![
                    ReasoningOptionDto {
                        selection: ReasoningSelectionDto::Automatic,
                        persistable: true,
                    },
                    ReasoningOptionDto {
                        selection: ReasoningSelectionDto::Disabled,
                        persistable: true,
                    },
                    ReasoningOptionDto {
                        selection: ReasoningSelectionDto::Enabled,
                        persistable: false,
                    },
                    ReasoningOptionDto {
                        selection: ReasoningSelectionDto::TokenBudget { tokens: 2048 },
                        persistable: true,
                    },
                ],
                budget_range: Some(ReasoningBudgetRangeDto {
                    min_tokens: 128,
                    max_tokens: 8192,
                }),
                provider_default: ReasoningSelectionDto::Enabled,
                forced_reasoning: false,
                editable: true,
                disabled_reason: None,
            },
        },
        proactivity: Some(NativeProactivityControlStateDto {
            opted_in: false,
            selector_gate: false,
            selector_gate_ever_on: false,
            attachments_enabled: true,
            opt_in_available: true,
            level: "default".to_string(),
        }),
    }
}

fn canonical_doctor() -> DoctorReportDto {
    DoctorReportDto {
        checks: vec![
            DoctorCheckDto {
                name: "config-dir".to_string(),
                status: CheckStatusDto::Pass,
                detail: None,
            },
            DoctorCheckDto {
                name: "api-key".to_string(),
                status: CheckStatusDto::Warn,
                detail: Some("using env override".to_string()),
            },
        ],
        summary: DoctorSummaryDto {
            passed: 1,
            warnings: 1,
            failed: 0,
        },
    }
}

fn canonical_task_row() -> TaskRowDto {
    TaskRowDto {
        agent_id: None,
        unread: false,
        model: None,
        effort: None,
        kind: None,
        awaiting_plan_approval: false,
        task_id: "b12345678".to_string(),
        task_type: "bash".to_string(),
        status: TaskStatusDto::Running,
        description: ClientTextDto::from_utf8("run the test suite"),
        can_resume: false,
        started_at_ms: None,
        error: None,
        stage: None,
    }
}

fn canonical_coordinator_worker() -> CoordinatorWorkerDto {
    CoordinatorWorkerDto {
        agent_id: "agent:00000000-0000-0000-0000-000000000001".to_string(),
        name: "alpha".to_string(),
        agent_type: "explorer".to_string(),
        status: "working".to_string(),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

/// Keep a narrow regeneration target so adding the missing Decision fixtures
/// cannot rewrite unrelated checked-in protocol snapshots under `BLESS=1`.
#[test]
fn decision_variants_match_goldens() {
    let mut failures = Vec::new();
    let mut filenames = BTreeSet::new();
    for (filename, command) in command_goldens().into_iter().filter(|(_, command)| {
        matches!(
            command,
            ClientCommand::DecisionConfigurationChanged { .. }
                | ClientCommand::DecisionResponse { .. }
        )
    }) {
        assert!(filenames.insert(filename));
        check_golden(filename, &command, &mut failures);
    }
    for (filename, event) in event_goldens().into_iter().filter(|(_, event)| {
        matches!(
            event,
            ClientEvent::DecisionRequest { .. } | ClientEvent::DecisionCancel { .. }
        )
    }) {
        assert!(filenames.insert(filename));
        check_golden(filename, &event, &mut failures);
    }
    assert_eq!(
        filenames,
        BTreeSet::from([
            "command/decision_configuration_changed.json",
            "command/decision_response.json",
            "event/decision_request.json",
            "event/decision_cancel.json",
        ])
    );
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// These fields carry opaque JSON text. The outer command/event serializer
/// must preserve its whitespace, quotes, Unicode and escaped lone UTF-16 units
/// without parsing or normalizing the embedded payload.
#[test]
fn decision_json_envelopes_preserve_escaped_utf16() {
    let input_json = r#"{ "state": {"text":"检查😀\ud800\n\"quoted\""}, "questions": {} }"#;
    let event = ClientEvent::DecisionRequest {
        request_id: DECISION_REQUEST_ID.into(),
        input_json: input_json.into(),
        timeout_ms: 30_000,
    };
    let encoded = pretty(&event);
    let decoded: ClientEvent = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, event);
    let ClientEvent::DecisionRequest {
        input_json: actual, ..
    } = decoded
    else {
        panic!("Decision request must retain its variant");
    };
    assert_eq!(actual.as_bytes(), input_json.as_bytes());
    assert!(encoded.contains(r#"\\ud800"#));

    let result_json = r#"{ "error": "证据不足😀\udfff\n\"quoted\"" }"#;
    let command = ClientCommand::DecisionResponse {
        request_id: DECISION_REQUEST_ID.into(),
        result_json: result_json.into(),
    };
    let encoded = pretty(&command);
    let decoded: ClientCommand = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, command);
    let ClientCommand::DecisionResponse {
        result_json: actual,
        ..
    } = decoded
    else {
        panic!("Decision response must retain its variant");
    };
    assert_eq!(actual.as_bytes(), result_json.as_bytes());
    assert!(encoded.contains(r#"\\udfff"#));
}

/// EVERY `ClientEvent` variant has a byte-stable golden. This is the wire-format
/// freeze: a renamed tag / retyped field / dropped variant flips the golden.
#[test]
fn every_client_event_variant_matches_golden() {
    let mut failures = Vec::new();
    let mut filenames = BTreeSet::new();
    for (filename, ev) in event_goldens() {
        assert!(
            filenames.insert(filename),
            "duplicate canonical golden: {filename}"
        );
        check_golden(filename, &ev, &mut failures);
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// EVERY declared `ClientCommand` / `ClientEvent` variant appears in the golden
/// table — the exhaustiveness anchor.
///
/// `every_client_*_variant_matches_golden` only checks the rows it is handed,
/// so a variant that was never added to `command_goldens()` / `event_goldens()`
/// is silently uncovered (that is exactly how `reset_app_permissions` shipped
/// without a golden). This compares the tags DECLARED in the enum source
/// against the tags the golden tables actually serialize.
#[test]
fn every_variant_has_a_golden() {
    for (source_file, enum_name, goldened) in [
        (
            "commands.rs",
            "ClientCommand",
            goldened_wire_tags(&command_goldens()),
        ),
        (
            "events.rs",
            "ClientEvent",
            goldened_wire_tags(&event_goldens()),
        ),
    ] {
        let declared = declared_wire_tags(source_file, enum_name);
        let missing: Vec<&String> = declared.difference(&goldened).collect();
        assert!(
            missing.is_empty(),
            "{enum_name} variant(s) with no golden: {missing:?}. Add a row to \
             the golden table and re-bless with `BLESS=1 cargo test -p \
             client --test snapshot_test`."
        );
        let unknown: Vec<&String> = goldened.difference(&declared).collect();
        assert!(
            unknown.is_empty(),
            "golden table serializes {enum_name} tag(s) the enum does not \
             declare: {unknown:?}"
        );
    }
}

/// EVERY `ClientCommand` variant has a byte-stable golden.
#[test]
fn every_client_command_variant_matches_golden() {
    let mut failures = Vec::new();
    let mut filenames = BTreeSet::new();
    for (filename, cmd) in command_goldens() {
        assert!(
            filenames.insert(filename),
            "duplicate canonical golden: {filename}"
        );
        check_golden(filename, &cmd, &mut failures);
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// EVERY permission DTO (each `PermissionKindDto`, the worker-bearing request,
/// and `PermissionResolved`) has a byte-stable golden.
#[test]
fn every_permission_dto_matches_golden() {
    let mut failures = Vec::new();
    for (filename, req) in permission_request_goldens() {
        check_golden(filename, &req, &mut failures);
    }
    check_golden(
        "permission/resolved.json",
        &PermissionResolved {
            request_id: 7,
            response: PermissionResponseDto::AllowAlways,
        },
        &mut failures,
    );
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// EVERY `ComputerAccessRequestDto` example (`tcc_state` present / absent) has a
/// byte-stable golden, plus a standalone `ComputerAccessResponseDto` golden.
#[test]
fn every_computer_access_dto_matches_golden() {
    let mut failures = Vec::new();
    for (filename, req) in computer_access_goldens() {
        check_golden(filename, &req, &mut failures);
    }
    check_golden(
        "computer_access/response_granted.json",
        &ComputerAccessResponseDto {
            granted_apps: vec!["Slack".to_string()],
            clipboard_read: false,
            clipboard_write: false,
            system_key_combos: false,
            interaction_action: None,
            preferred_mode: None,
        },
        &mut failures,
    );
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// EVERY `ClientError` variant has a byte-stable golden.
#[test]
fn every_client_error_variant_matches_golden() {
    let mut failures = Vec::new();
    for (filename, err) in error_goldens() {
        check_golden(filename, &err, &mut failures);
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// The `MessageDto` block set golden — the structural parity anchor: ONE block
/// of each `MessageBlockDto` kind (`Text | Thinking | RedactedThinking |
/// CompactBoundary | ToolUse | ToolResult`) in TUI scrollback order (plan
/// F1-02 / F1-08).
#[test]
fn message_dto_block_set_matches_golden() {
    let mut failures = Vec::new();
    check_golden(
        "message/block_set.json",
        &canonical_message(),
        &mut failures,
    );
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));

    // Defence-in-depth: the canonical message enumerates exactly the six block
    // kinds the TUI scrollback renders, in render order — so the golden is the
    // full parity set, not a subset.
    let tags: Vec<&str> = canonical_message()
        .blocks
        .iter()
        .map(|b| match b {
            MessageBlockDto::Text { .. } => "text",
            MessageBlockDto::Thinking { .. } => "thinking",
            MessageBlockDto::RedactedThinking { .. } => "redacted_thinking",
            MessageBlockDto::CompactBoundary { .. } => "compact_boundary",
            MessageBlockDto::ToolUse { .. } => "tool_use",
            MessageBlockDto::ToolResult { .. } => "tool_result",
            _ => "unknown",
        })
        .collect();
    assert_eq!(
        tags,
        vec![
            "text",
            "thinking",
            "redacted_thinking",
            "compact_boundary",
            "tool_use",
            "tool_result"
        ],
        "MessageDto block-set golden must carry exactly the TUI scrollback block kinds"
    );
}

/// The `RenderedMessage` feed-status table golden (plan F1-08): an auditable record
/// of which `RenderedMessage` kinds are LIVE-FED vs. RESERVED / feed-deferred in
/// the foundation (governing decisions §0.7 / §0.9). This makes the §5.3 "~22
/// renderers parity" claim honest — feed-deferred entries are explicitly NOT
/// claimed as live.
#[test]
fn feed_status_table_matches_golden() {
    let table = feed_status_table();
    let mut failures = Vec::new();
    check_golden("feed_status.json", &table, &mut failures);
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));

    // Sanity: the LIVE-FED set is exactly the kinds the adapter actually emits.
    // The §0.7 "light up thinking/usage" follow-up adds ThinkingDelta + UsageUpdate
    // to the live set (event_router -> emit_thinking/emit_usage -> AdapterOutputStream).
    let live: Vec<&str> = table
        .iter()
        .filter(|e| e.status == FeedStatus::LiveFed)
        .map(|e| e.rendered_message.as_str())
        .collect();
    assert_eq!(
        live,
        vec![
            "UserText",
            "AssistantText",
            "AssistantToolUse",
            "UserToolResult",
            "CompactBoundary",
            "ThinkingDelta",
            "UsageUpdate",
            "CoordinatorStatus",
        ],
        "the LIVE-FED set must include the §0.9 coordinator-activation's CoordinatorStatus \
         (now wired via emit_coordinator_status -> AdapterOutputStream)"
    );
    // The §0.9 coordinator-activation program wires CoordinatorStatus to a live
    // source (TeamRegistry::active_worker_count flows through
    // OutputStream::emit_coordinator_status -> AdapterOutputStream). The
    // reserved-now-live flip is a feed-status change only — the DTO
    // {active_workers, team} is byte-identical, so no CLIENT_PROTOCOL_VERSION bump.
    let coordinator_status = table
        .iter()
        .find(|e| e.rendered_message == "CoordinatorStatus")
        .expect("CoordinatorStatus present in the feed-status table");
    assert_eq!(coordinator_status.status, FeedStatus::LiveFed);
    // The §0.7 follow-up is taken: ThinkingDelta + UsageUpdate are now LIVE-FED.
    let thinking_delta = table
        .iter()
        .find(|e| e.rendered_message == "ThinkingDelta")
        .expect("ThinkingDelta present in the feed-status table");
    assert_eq!(thinking_delta.status, FeedStatus::LiveFed);
    let usage_update = table
        .iter()
        .find(|e| e.rendered_message == "UsageUpdate")
        .expect("UsageUpdate present in the feed-status table");
    assert_eq!(usage_update.status, FeedStatus::LiveFed);
    // The whole-block AssistantThinking synthesized form stays RESERVED (the
    // live reasoning stream flows through ThinkingDelta, not AssistantThinking).
    let thinking = table
        .iter()
        .find(|e| e.rendered_message == "AssistantThinking")
        .expect("AssistantThinking present in the feed-status table");
    assert_eq!(thinking.status, FeedStatus::Reserved);
}

// ── feed-status table model ────────────────────────────────────────────────────

/// LIVE-FED vs. RESERVED / feed-deferred classification for the feed-status
/// golden. `serde` is `snake_case`-tagged so the golden reads as
/// `"status": "live_fed"` / `"reserved"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum FeedStatus {
    /// Wired to a live engine source in the foundation.
    LiveFed,
    /// Defined + frozen, but NOT wired to a live source (round-trip only) in the
    /// foundation (decisions §0.7 / §0.9).
    Reserved,
}

/// One row of the `RenderedMessage` feed-status table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
struct FeedStatusEntry {
    /// The `RenderedMessage` / DTO kind being classified.
    rendered_message: String,
    /// LIVE-FED or RESERVED in the foundation.
    status: FeedStatus,
    /// Human-readable note on the engine source (or why it is deferred).
    note: String,
}

fn entry(rendered_message: &str, status: FeedStatus, note: &str) -> FeedStatusEntry {
    FeedStatusEntry {
        rendered_message: rendered_message.to_string(),
        status,
        note: note.to_string(),
    }
}

/// The full feed-status table. LIVE-FED first (the adapter emits them, now incl.
/// the §0.7 follow-up's `ThinkingDelta` + `UsageUpdate` and the §0.9
/// coordinator-activation's `CoordinatorStatus`), then RESERVED / feed-deferred
/// (`AssistantThinking` whole-block form, `ExitPlanMode`, `BypassPermissionsMode`,
/// the lossy session-replay events, …).
fn feed_status_table() -> Vec<FeedStatusEntry> {
    use FeedStatus::*;
    vec![
        // ── LIVE-FED (~6) ──────────────────────────────────────────────────
        entry(
            "UserText",
            LiveFed,
            "SendPrompt user text echoed into the scrollback",
        ),
        entry(
            "AssistantText",
            LiveFed,
            "OutputStream::emit_text -> ClientEvent::TextDelta",
        ),
        entry(
            "AssistantToolUse",
            LiveFed,
            "OutputStream::emit_tool_call -> ClientEvent::ToolUseStarted",
        ),
        entry(
            "UserToolResult",
            LiveFed,
            "OutputStream::emit_tool_result -> ClientEvent::ToolUseResult",
        ),
        entry(
            "CompactBoundary",
            LiveFed,
            "OutputStream::emit_compaction_completed -> ClientEvent::CompactionCompleted",
        ),
        entry(
            "ThinkingDelta",
            LiveFed,
            "OutputStream::emit_thinking -> ClientEvent::ThinkingDelta (§0.7 follow-up: event_router emits per ThinkingDelta SSE chunk)",
        ),
        entry(
            "UsageUpdate",
            LiveFed,
            "OutputStream::emit_usage -> ClientEvent::UsageUpdate (§0.7 follow-up: event_router emits on MessageStart/MessageDelta usage)",
        ),
        entry(
            "CoordinatorStatus",
            LiveFed,
            "OutputStream::emit_coordinator_status -> ClientEvent::CoordinatorStatus (§0.9 coordinator-activation: CoordinatorStatusSink pushes TeamRegistry::active_worker_count on worker status transitions)",
        ),
        // ── RESERVED / feed-deferred ───────────────────────────────────────
        entry(
            "AssistantThinking",
            Reserved,
            "whole-block thinking synthesized form has no live source; the live stream uses ThinkingDelta (decision §0.7)",
        ),
        entry(
            "RedactedThinking",
            Reserved,
            "carried only inside a synthesized MessageDto, not streamed live",
        ),
        entry(
            "ExitPlanMode",
            Reserved,
            "PermissionGate::check never sources it in the foundation (decision §0.6)",
        ),
        entry(
            "BypassPermissionsMode",
            Reserved,
            "PermissionGate::check never sources it in the foundation (decision §0.6)",
        ),
        entry(
            "WorkerInfo",
            Reserved,
            "no wire worker identity in the foundation; always None on a live request",
        ),
        entry(
            "SessionStarted",
            Reserved,
            "lifecycle event; lossy on replay (carries only session_id, decision §0.5)",
        ),
        entry(
            "SessionEnded",
            Reserved,
            "lifecycle event; not part of the live message feed",
        ),
        entry(
            "SessionResumed",
            Reserved,
            "lifecycle event (not part of the per-turn message feed); now carries the full restored transcript (session_id + messages, oldest-first) from the live ResumeSession path rather than session_id alone",
        ),
        entry(
            "TurnStarted",
            Reserved,
            "adapter-synthesized on SendPrompt receipt; no engine source",
        ),
        entry(
            "MobileInlineImage",
            Reserved,
            "mobile inline image input deferred: needs run_turn_streaming_with_image_sources (§5.12)",
        ),
    ]
}

#[test]
fn correlated_audio_context_can_report_no_session_or_media_binding() {
    let context = ClientEvent::AudioSessionContext {
        request_id: "unavailable-1".into(),
        session_id: None,
        profile_id: None,
        account_scope: None,
        media_owner: None,
    };
    let json = serde_json::to_value(&context).unwrap();
    assert_eq!(
        json,
        serde_json::json!({"type":"audio_session_context","request_id":"unavailable-1"})
    );
    assert_eq!(
        serde_json::from_value::<ClientEvent>(json).unwrap(),
        context
    );
    assert!(
        serde_json::from_str::<ClientCommand>(r#"{"type":"get_audio_session_context"}"#).is_err()
    );
}
