//! Shared mobile session-host module (plan F3-03).
//!
//! This is the mobile sibling of `harness_runtime::desktop::build` (F2-01): the single
//! place that wires an off-device-buildable [`ConversationOrchestrator`] from a
//! deterministic [`MobileConfig`] + an `Arc<dyn Platform>`, binding the
//! transport-agnostic [`client::adapter::AdapterOutputStream`] and the id-keyed
//! [`client::adapter::AdapterPermissionGate`] as its sinks. The same lowering
//! pipeline therefore feeds the mobile [`ClientEventListener`] exactly as it
//! feeds the bridge-server WebSocket — governing decision §0.1 / §0.2.
//!
//! ## Why this lives in `harness-runtime::mobile` (not the FFI crates)
//!
//! The FFI packagers (`ios-framework` / `android-aar`) must NOT each re-derive
//! the runtime wiring — that would let iOS and Android drift. Instead they
//! re-export the shared host built here (F3-04 grows `MobileEngineHandle` to own
//! a [`MobileRuntime`]; F3-05 adds the async `submit`). F3-03 only builds the
//! orchestrator + binds the adapter sinks.
//!
//! ## Off-device determinism
//!
//! `build_mobile` takes every functional input through [`MobileConfig`] and the
//! OS handles through `Arc<dyn Platform>`. It reads a SMALL, fixed set of
//! `std::env` vars purely to mirror desktop parity behavior — the
//! `LINGXI_MEMDIR_PREFETCH` activation gate, the `ANTHROPIC_SMALL_FAST_MODEL`
//! / `ANTHROPIC_DEFAULT_HAIKU_MODEL` model ids a `prompt` hook may resolve to, and
//! `HOME` for the permission `FsRoots` (absent on a sandboxed device ⇒ `None`).
//! These are all unset on a real device, so on-device behavior stays
//! deterministic (prefetch off, no model override, no home root). No other env /
//! argv is read. On the host (CI) a fake `Platform` shim (see the `tests` module)
//! supplies portable handles so the orchestrator is constructed and the adapter
//! sinks are exercised without a device — exactly the spec §8 "prove from a
//! Swift/Kotlin unit test" smoke path, runnable on the host. The real device
//! `Platform` (`platform-ios` / `platform-android`) is `cfg(target_os)`-gated in
//! `Cargo.toml`, so this module never names a device crate.

mod assembly;
mod audio_context;
mod audio_realtime_owner;
mod automation;
mod configuration;
mod linux_runtime;
mod list_agents;
mod provider_services;
mod restoration;
mod scheduled_workspaces;
mod side_chat;
mod turn_admission;

#[cfg(test)]
struct SubmitPollGate {
    turn_id: u64,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[cfg(test)]
async fn wait_for_submit_test_gate(gate: Option<Arc<SubmitPollGate>>, command: &ClientCommand) {
    if let (
        Some(gate),
        ClientCommand::SendPrompt {
            turn_id: Some(turn_id),
            ..
        }
        | ClientCommand::RunSlashCommand {
            turn_id: Some(turn_id),
            ..
        },
    ) = (gate, command)
    {
        if *turn_id == gate.turn_id {
            gate.entered.notify_one();
            gate.release.notified().await;
        }
    }
}

#[cfg(test)]
async fn wait_for_turn_test_gate(gate: Option<Arc<SubmitPollGate>>, turn_id: Option<u64>) {
    if let (Some(gate), Some(turn_id)) = (gate, turn_id) {
        if turn_id == gate.turn_id {
            gate.entered.notify_one();
            gate.release.notified().await;
        }
    }
}

pub use audio_context::MediaSessionContext;
pub use audio_realtime_owner::MediaAgentHandoffRequest;
pub use orchestrator::{MediaConversationAttachment, RealtimeAgentSessionIo};

pub use assembly::{
    build_mobile, build_mobile_engine, build_mobile_engine_inner, build_mobile_inner,
};
#[cfg(test)]
use automation::supervise_mobile_automation;
use automation::{
    busy_cron_dto, cron_admission_snapshot, cron_admission_unknown_dto,
    cron_owner_reservation_failure_dto, cron_task_active, finalize_cron_occurrence, fired_cron_dto,
    mobile_automation_runtime, mobile_cron_schedule_error, mobile_cron_session_gate,
    read_cron_tasks, read_cron_tasks_for_mutation, reserve_mobile_cron_owner,
    supervise_mobile_automation_with_cancel, try_mobile_automation_runtime,
    CronAdmissionOccurrence, CRON_OWNER_RESERVATION_BUSY,
};
pub use automation::{
    CronDueOccurrenceDto, CronFireStatusDto, CronOwnerCandidateDto, CronOwnerReservationDto,
    CronTaskDto, FiredCronJobDto, MobileCronAdmission, MobileCronOwnerAdmission,
    MobileCronStoreHandle,
};
use automation::{MobileTurnFirer, MOBILE_CRON_HANDLES};
pub use configuration::{parse_mobile_provider_config_json, MobileBuildError, MobileConfig};
pub use linux_runtime::MobileLinuxStatusDto;
use linux_runtime::{
    build_mobile_runtime_environment, build_mobile_subagent_env_renderer, gate_mobile_git_ctx,
    gate_mobile_shell_ctx, lower_mobile_linux_status, mobile_launch_is_interactive,
    mobile_typescript_lsp_ready, model_visible_mobile_cwd,
};
pub use provider_services::ProviderCatalogEntryDto;
use provider_services::{
    anthropic_models, apply_mobile_profile_allowlist, builtin_provider_catalog,
    mobile_provider_settings, model_listings, provider_catalog_from_profiles,
    provider_model_catalog_from_listings, resolve_default_model_ref,
};
use restoration::{canonical_cwd_string, lower_session_mode};
mod workspace_commands;
pub use workspace_commands::MobileSessionDiscoveryScope;

/// Initialize the process-lifetime mobile cleanup executor before a native host
/// issues an attachment or returns an engine handle.
pub fn initialize_mobile_lifecycle_runtime() -> Result<(), String> {
    try_mobile_automation_runtime().map(|_| ())
}

/// Schedule cleanup or recovery work on the process-lifetime mobile executor.
/// This Rust-only host API is not part of the UniFFI surface.
pub fn spawn_mobile_lifecycle_task(
    task: impl std::future::Future<Output = ()> + Send + 'static,
) -> Result<(), String> {
    try_mobile_automation_runtime()?.spawn(task);
    Ok(())
}

#[cfg(test)]
use lingxi_core::host::{Clock, FileSystem};
use lingxi_core::types::utf16_json::Utf16JsonProjection;

fn split_model_selection_source(
    source: Utf16JsonProjection,
    listings: &[lingxi_core::host::ModelListing],
) -> (
    Utf16JsonProjection,
    Option<lingxi_core::host::ModelRouteAnchor>,
) {
    let Some(units) = source.string_units("") else {
        return (source, None);
    };
    let Ok(text) = String::from_utf16(&units) else {
        return (source, None);
    };
    let trimmed = lingxi_core::host::effort::trim_js_whitespace(&text);
    let (model, profile) = lingxi_core::host::parse_model_ref(&trimmed, listings);
    let route_hint = profile.map(|profile| lingxi_core::host::ModelRouteAnchor {
        model: model.clone(),
        profile: Some(profile),
    });
    if route_hint.is_some() {
        (source, route_hint)
    } else if model != trimmed {
        (Utf16JsonProjection::from(model), route_hint)
    } else {
        (source, route_hint)
    }
}

#[cfg(test)]
use provider_services::anthropic_route_id;

#[cfg(test)]
use automation::{
    cron_scheduled_turn_outcome, cron_task_dto, decode_cron_automation,
    ImmediateDenyPermissionSink, MobileCronBorrow,
};

mod configuration_admin;
mod fast_mode_preference;
mod goal_proposal;
mod goal_workspace_trust;
mod model_preference;
mod permission_preference;
mod settings_commands;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use crate::session_agent_transcript::{
    parse_main_session_agent_message_rows, parse_session_agent_message_rows,
    session_agent_conversation_is_visible, session_identity_snapshot_for_path,
};
use async_trait::async_trait;
use client::adapter::controls::{decode_reasoning_selection, lower_conversation_controls};
use client::adapter::lowering::lower_status_snapshot;
use client::adapter::{
    AdapterOutputStream, AdapterPermissionGate, ClientEventListener, TurnEventEmitter,
};
use client::protocol::commands::{
    ClientCommand, ImageRefDto, ListingKindDto as ProtocolListingKind, PromptModeDto,
};
use client::protocol::controls::{ConversationControlsDto, ReasoningSelectionDto};
use client::protocol::error::ClientError;
use client::protocol::events::{ClientEvent, ErrorKindDto, TurnOutcomeDto, TurnRecoveryStateDto};
use client::protocol::listings::{
    ModelDetailsDto, ProviderModelCatalogEntryDto, SessionAgentSummaryDto, SessionModeDto,
    SlashCommandDto,
};
use client::protocol::permission::PermissionResponseDto;
use client::protocol::text::ClientTextDto;
use command_api::RegistrySlashDispatcher;

use mcp::{McpRegistry, McpServerConfig};

use mobile_linux_api::MobileLinuxRuntime;

use orchestrator::ConversationOrchestrator;
use permission::gate::PermissionGate;
use permission::PermissionMode;

use lingxi_core::host::audio::{
    AudioError, AudioErrorKind, AudioOperation, AudioOperationContext, AudioOperationId,
    AudioOperationSuccess, AudioOwner, AudioService,
};
use lingxi_core::host::{OrchestratorHandle, Platform, SlashCommandDispatcher};

use secret::CredentialManager;
use tokio::sync::{Mutex, Notify, OwnedMutexGuard, RwLock};
use tokio_util::sync::CancellationToken;
use tool_api::ToolRegistry;
use tool_workflow::WorkflowLauncher as _;

static NEXT_MOBILE_AUDIO_TEARDOWN_GENERATION: AtomicU64 = AtomicU64::new(1);

fn trim_model_source_text(source: &Utf16JsonProjection) -> Utf16JsonProjection {
    let units = source.string_units("").unwrap_or_default();
    let is_js_whitespace = |unit: u16| {
        char::from_u32(u32::from(unit))
            .is_some_and(lingxi_core::host::effort::javascript_whitespace)
    };
    let mut start = 0;
    let mut end = units.len();
    while start < end && is_js_whitespace(units[start]) {
        start += 1;
    }
    while end > start && is_js_whitespace(units[end - 1]) {
        end -= 1;
    }
    let units = units[start..end].to_vec();
    Utf16JsonProjection::root_string(String::from_utf16_lossy(&units), units)
        .expect("display text is derived from the same UTF-16 source units")
}
const MOBILE_AUDIO_OWNER_TEARDOWN_BUDGET: std::time::Duration = std::time::Duration::from_secs(2);

async fn end_mobile_audio_owner(
    service: &Arc<dyn AudioService>,
    recording_handles: &Arc<
        tokio::sync::Mutex<HashMap<AudioOwner, lingxi_core::host::audio::AudioRecordingHandle>>,
    >,
    owner: AudioOwner,
) -> Result<(), AudioError> {
    let capabilities = service.capabilities();
    let context = AudioOperationContext::new(
        AudioOperationId::new(
            NEXT_MOBILE_AUDIO_TEARDOWN_GENERATION
                .fetch_add(1, Ordering::Relaxed)
                .max(1),
            capabilities.service_epoch,
        ),
        owner.clone(),
    )
    .with_timeout_budget_ms(
        u64::try_from(MOBILE_AUDIO_OWNER_TEARDOWN_BUDGET.as_millis()).unwrap_or(u64::MAX),
    )
    .with_max_payload_bytes(capabilities.max_payload_bytes);
    let result = tokio::time::timeout(
        MOBILE_AUDIO_OWNER_TEARDOWN_BUDGET,
        service.execute(context, AudioOperation::EndOwner),
    )
    .await
    .map_err(|_| {
        AudioError::new(
            AudioErrorKind::Timeout,
            "audio owner teardown exceeded its shutdown budget",
        )
    })??;

    match result {
        AudioOperationSuccess::OwnerEnded => {
            recording_handles.lock().await.remove(&owner);
            Ok(())
        }
        _ => Err(AudioError::new(
            AudioErrorKind::NativeFailure,
            "audio service returned an invalid owner-teardown result",
        )),
    }
}

use crate::mobile::turn_durability::{
    DurableBashResult, DurableSkillPrompt, DurableTurnStore, DurableTurnStoreError,
    QueueDeliveryState, QueueOperationKind, ResumeDisposition,
};

/// Own the command registry's back edge for exactly one mobile composition.
/// The guard is installed during assembly, so cancellation and build errors
/// retire the same graph as a successfully returned runtime.
struct MobileSessionRetirement {
    state: Option<MobileSessionRetirementState>,
}

struct MobileSessionRetirementState {
    orchestrator: Arc<ConversationOrchestrator>,
    registry: Arc<RwLock<command_api::CommandRegistry>>,
    tasks: Arc<tasks::registry::TaskRegistry>,
    spawner: Arc<agent::PoolSubagentSpawner>,
    receipt: Option<Arc<MobileRetirementReceipt>>,
}

/// A scheduled mount must keep its reader lease until failed assembly cleanup
/// has also retired the partially constructed child.
#[derive(Default)]
struct MobileRetirementReceipt {
    installed: std::sync::atomic::AtomicBool,
    complete: std::sync::atomic::AtomicBool,
    changed: tokio::sync::Notify,
}

impl MobileRetirementReceipt {
    async fn wait_if_installed(&self) {
        if !self.installed.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.complete.load(std::sync::atomic::Ordering::Acquire) {
                return;
            }
            changed.await;
        }
    }
}

impl MobileSessionRetirement {
    fn new(
        orchestrator: Arc<ConversationOrchestrator>,
        registry: Arc<RwLock<command_api::CommandRegistry>>,
        tasks: Arc<tasks::registry::TaskRegistry>,
        spawner: Arc<agent::PoolSubagentSpawner>,
        receipt: Option<Arc<MobileRetirementReceipt>>,
    ) -> Self {
        if let Some(receipt) = &receipt {
            receipt
                .installed
                .store(true, std::sync::atomic::Ordering::Release);
        }
        Self {
            state: Some(MobileSessionRetirementState {
                orchestrator,
                registry,
                tasks,
                spawner,
                receipt,
            }),
        }
    }

    async fn retire(mut self) {
        if let Some(state) = self.state.take() {
            state.retire().await;
        }
    }
}

impl MobileSessionRetirementState {
    async fn retire(self) {
        let orchestrator = &self.orchestrator;
        orchestrator.close_background_producer_admission();
        orchestrator.cancel_idle_compaction();
        wait_for_mobile_background_producers(
            (),
            || orchestrator.drain_background_session_launches(),
            || orchestrator.shutdown_startup_responses_websocket_prewarm(),
            std::time::Duration::from_secs(2),
            std::time::Duration::from_secs(1),
            std::time::Duration::from_secs(60),
        )
        .await;
        orchestrator.shutdown_background_memory().await;
        orchestrator.shutdown_idle_compaction().await;
        // No handler graph is retired while an admitted turn can use it.
        orchestrator.wait_for_turn_idle().await;
        let mut retry = std::time::Duration::from_secs(1);
        loop {
            match self.tasks.shutdown_background_tasks().await {
                Ok(()) => break,
                Err(error) => {
                    tracing::warn!(%error, "mobile background task drain is unconfirmed");
                    tokio::time::sleep(retry).await;
                    retry = retry
                        .saturating_mul(2)
                        .min(std::time::Duration::from_secs(60));
                }
            }
        }
        for error in orchestrator.close_and_drain_session_switches().await {
            tracing::warn!(%error, "mobile session switch drain reported an error");
        }
        orchestrator.wait_for_turn_idle().await;
        let handlers = { self.registry.write().await.take_builtin_handlers() };
        // A handler may release the orchestrator, whose listing provider reads
        // this registry; never run those destructors under the write lock.
        drop(handlers);
        // The tools, hooks and skills to which the pool links own the pool in
        // turn. Every child has stopped, so nothing can start another one.
        self.spawner.release_runtime_links();
        if let Some(receipt) = self.receipt {
            receipt
                .complete
                .store(true, std::sync::atomic::Ordering::Release);
            receipt.changed.notify_waiters();
        }
    }
}

impl Drop for MobileSessionRetirement {
    fn drop(&mut self) {
        let Some(state) = self.state.take() else {
            return;
        };
        state.orchestrator.close_background_producer_admission();
        state.orchestrator.cancel_idle_compaction();
        match try_mobile_automation_runtime() {
            Ok(runtime) => {
                runtime.spawn(state.retire());
            }
            Err(error) => {
                // No executor can prove the old work has stopped. Keep the
                // claim and authorities alive instead of admitting a new owner.
                tracing::error!(%error, "mobile session retirement could not start");
                std::mem::forget(state);
            }
        }
    }
}

/// Everything a mobile host needs to drive a conversation, built deterministically
/// by [`build_mobile`] from a [`MobileConfig`] + an `Arc<dyn Platform>`.
///
/// The mobile analog of `harness_runtime::desktop::DesktopRuntime`. F3-04 grows
/// `MobileEngineHandle` to OWN one of these (plus the handle-owned tokio
/// runtime); F3-05 adds the async `submit` that drives the orchestrator and
/// resolves the permission gate.
pub struct MobileRuntime {
    /// Scheduled child lifecycle/tool recovery starts only after host owner confirmation.
    scheduled_startup: std::sync::Mutex<
        Option<
            std::pin::Pin<
                Box<dyn std::future::Future<Output = Result<(), MobileBuildError>> + Send>,
            >,
        >,
    >,
    pub(crate) provider_account_catalog: crate::provider_accounts::ProviderAccountCatalog,
    pub(crate) account_runtime: Arc<crate::account_pool_store::AccountRuntimeSource>,
    /// Official provider settings data from the same settled startup snapshot.
    pub provider_catalog: Vec<ProviderCatalogEntryDto>,
    pub official_catalog: Option<provider_config::startup_catalog::StartupCatalog>,
    pub(crate) catalog_refresh: Option<provider_config::startup_catalog::CatalogRefreshGuard>,
    pub(crate) catalog_observer:
        std::sync::Mutex<Option<provider_config::startup_catalog::CatalogRefreshGuard>>,
    /// Per-host owner for V2 installed-plugin archive materializations.
    /// Plugin discovery and the manager retain clones of this same session.
    pub(crate) plugin_archive_session: Arc<plugin::PluginArchiveSession>,
    /// Ready services used to create RAM-only lightweight conversations.
    pub side_chat_factory: Arc<dyn crate::side_chat::SideChatFactory>,
    /// Independent Local App tasks over ready native host services.
    pub app_agent_factory: Arc<super::app_agent::AppAgentFactory>,
    /// Product region captured with the running model client.
    pub provider_region: llm_runtime::Region,
    /// App-scoped media facade shared by tools, UI and remote media callers.
    pub media_service: Option<Arc<dyn media_api::MediaService>>,
    /// Host-issued media scope retained until its drain is confirmed.
    pub(crate) media_attachment_handle: Option<media_runtime::MediaAttachmentHandle>,
    /// Release retained native routes only after confirmed teardown.
    pub(crate) media_attachment_confirmed_callback: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Host adapter for Conversation-intent media sessions.
    pub(crate) media_conversation_attachment: Option<Arc<dyn MediaConversationAttachment>>,
    /// Identity-bound queue for deferred media Agent continuation.
    pub(crate) media_agent_handoffs: Arc<MobileMediaAgentHandoffQueue>,
    /// Shared settings baseline used by both the Mod reader and the public
    /// settings context attached to the engine handle.
    pub(super) settings_active:
        Arc<std::sync::RwLock<lingxi_core::types::utf16_json::Utf16JsonProjection>>,
    pub(super) settings_managed: lingxi_core::types::utf16_json::Utf16JsonProjection,
    pub(super) audio_services: llm_runtime::services::ProviderServices,
    pub(super) audio_credential_ids: std::collections::BTreeMap<String, String>,
    /// Only interactive hosts inherit device-owned permission preferences.
    interactive_launch: bool,
    /// The fully-constructed orchestrator, bound to the adapter output stream
    /// and the id-keyed permission gate.
    pub orchestrator: Arc<ConversationOrchestrator>,
    /// Live dynamic /loop scheduler cell shared with ScheduleWakeup.
    pub(crate) wakeup_scheduler: tool_cron::WakeupSchedulerCell,
    /// Slash-command dispatcher seeded with the builtin + mobile handlers.
    pub dispatcher: RegistrySlashDispatcher,
    /// Shared registry snapshot that both dispatch and listings read. Mobile
    /// must not maintain a second slash-command table beside the live engine
    /// registry.
    pub slash_registry: Arc<RwLock<command_api::CommandRegistry>>,
    /// Retires the per-engine command graph only after its owners have drained.
    retirement: Option<MobileSessionRetirement>,
    workspace_catalog: workspace_commands::MobileWorkspaceCatalog,
    /// D1 (P-1.5 review): the VERY handle `build_mobile` passed to
    /// `.with_skill_listing(...)`, retained so a test can interrogate the
    /// per-turn skill listing the orchestrator actually reads.
    ///
    /// A test that rebuilds its own provider from [`Self::slash_registry`]
    /// proves only that a provider over that registry works — it never
    /// observes which registry the WIRED provider was handed, so a refactor
    /// that gives the listing provider a registry of its own leaves the
    /// model's per-turn skill listing permanently empty on device with the
    /// whole suite still green. Test-only: nothing in production reads it, and
    /// retaining it in shipping builds would only keep an `Arc` alive.
    #[cfg(test)]
    pub(crate) wired_skill_listing_provider:
        Arc<dyn orchestrator::prompt::skill_listing::SkillListingProvider>,
    /// D1 (P-1.5 review): the VERY `SkillLoader` `build_mobile` handed to the
    /// mobile tool registry, retained for the same reason as
    /// [`Self::wired_skill_listing_provider`] — the Skill tool's view of the
    /// registry must be observable, not re-derived by the test.
    #[cfg(test)]
    pub(crate) wired_skill_loader: Arc<dyn tool_skill::skill::SkillLoader>,
    /// P1.8 (§19.2): the mobile `PluginManager` `build_mobile_inner` composed
    /// and registered the compiled-in plugin through, retained so a test can
    /// materialize a REAL fixture plugin via [`plugin::PluginManager::enable`]
    /// (never `register_verified_builtin` — that symbol keeps its single
    /// production call site in `lib.rs`) and observe the mutation through the
    /// SAME live surfaces the model reads, rather than asserting against a
    /// manager the test built itself.
    #[cfg(test)]
    pub(crate) wired_plugin_manager: Arc<plugin::PluginManager>,
    /// Test-only handles for proving every plugin-workflow consumer shares one
    /// production registry allocation.
    #[cfg(test)]
    pub(crate) wired_plugin_workflow_registry: Arc<workflow::PluginWorkflowRegistry>,
    #[cfg(test)]
    pub(crate) wired_local_workflow_handler: Arc<tasks::handlers::LocalWorkflowHandler>,
    #[cfg(test)]
    pub(crate) wired_workflow_tool: Arc<tool_workflow::WorkflowTool>,
    /// The live plugin lifecycle manager used by the mobile plugin command
    /// route.  This is deliberately the same allocation retained by the
    /// test-only `wired_plugin_manager` field above, so enable/disable/status
    /// commands mutate the registries that the rest of this runtime reads.
    pub(crate) plugin_manager: Arc<plugin::PluginManager>,
    /// P1.8: the VERY agent catalog `plugin_manager` was built
    /// `.with_agent_catalog(..)` over. A plugin-declared agent lands here.
    #[cfg(test)]
    pub(crate) wired_agent_catalog: Arc<tokio::sync::RwLock<Vec<agent::AgentDefinition>>>,
    /// P1.8: the subagent spawner's OWN set-once agent-catalog cell — the
    /// object the real invocation path (`PoolSubagentSpawner::spawn`)
    /// actually consults. Retained separately from
    /// [`Self::wired_agent_catalog`] so a test can prove the two are
    /// `Arc::ptr_eq` — i.e. the SAME allocation — rather than two catalogs
    /// that merely started out holding equal builtin content.
    #[cfg(test)]
    pub(crate) wired_subagent_agent_catalog_cell:
        Arc<std::sync::OnceLock<Arc<tokio::sync::RwLock<Vec<agent::AgentDefinition>>>>>,
    /// The real subagent spawner's skill-preload cell. Phase 2 Plugin agents
    /// declare frontmatter skills, so leaving this empty makes every declared
    /// preload silently warn-and-skip on mobile.
    #[cfg(test)]
    pub(crate) wired_subagent_skill_loader_cell:
        Arc<agent::RuntimeLink<Arc<dyn lingxi_core::host::skill_loader::SkillLoader>>>,
    /// Auth handle for `/login` and `/logout`.
    /// Native mobile OAuth coordinator. It owns the provider-specific handles
    /// and the one pending PKCE callback, while the foreign UI only receives a
    /// redacted session descriptor and returns the callback URL.
    pub(crate) account_authority: Arc<crate::provider_accounts::AccountOAuthCoordinator>,
    /// The connection-scoped [`AdapterPermissionGate`] handle. Mobile ALWAYS
    /// binds the adapter gate (no always-allow mode), so unlike desktop this is
    /// never `None`: F3-05's `submit(ApprovePermission/DenyPermission)` calls
    /// [`AdapterPermissionGate::resolve`] on it to satisfy a parked `check()`.
    pub permission_gate: Arc<AdapterPermissionGate>,
    /// The enforcing policy gate. The iOS UI records an explicit risk
    /// acknowledgement here before it sends a live bypass-mode transition.
    pub permission_policy_gate: Arc<permission::PolicyPermissionGate>,
    /// User-requested permission mode before model/provider auto resolution.
    pub requested_permission_mode: Arc<StdMutex<String>>,
    /// Older native clients only have a combined selector. Once a client uses
    /// SetPlanMode it can display and change the two controls independently.
    independent_plan_controls: AtomicBool,
    /// Mode assigned to a newly-created session when it has no transcript
    /// metadata of its own. Existing sessions always restore their own value.
    pub session_default_permission_mode: String,
    /// The registered foreign event listener. Held so F3-04's handle can own /
    /// re-surface it; the adapter already feeds it via a [`ListenerSink`].
    pub listener: Arc<dyn ClientEventListener>,
    /// The connection's [`client::adapter::ClientEventSink`] (a [`ListenerSink`]
    /// over `listener`). The orchestrator's [`AdapterOutputStream`] already pushes
    /// streamed turn events here; F3-05's `submit` reuses the SAME sink to
    /// synthesize boundary events (`TurnStarted` / `MessageComplete`) and emit
    /// listing replies, so everything rides one outbound channel.
    pub event_sink: Arc<dyn client::adapter::ClientEventSink>,
    /// In-memory child transcript rows for agents without a durable JSONL
    /// writer. This shares the live observer's UUID/index allocator and keeps
    /// full server-fallback API-error envelopes available to snapshots.
    pub(super) session_agent_transcript_cache: SessionAgentTranscriptCache,
    /// Cloneable handle to the response accumulator behind `output`, retained
    /// so hard turn failures cannot leak partial message blocks into a later
    /// prompt on this long-lived mobile connection.
    pub message_output: AdapterOutputStream,
    /// The session transcript writer shared with the orchestrator.
    ///
    /// Mobile keeps one orchestrator alive while New/Resume changes the active
    /// session, so the command path retargets this writer to the new UUID before
    /// another turn can begin.
    pub session_writer: Arc<session::jsonl::writer::JsonlWriter>,
    /// Owns active and provisional UUID reservations for this orchestrator.
    pub(crate) transcript_sessions: Arc<crate::mobile::transcript::MobileTranscriptSessionSwitcher>,
    /// Shared logical workspace identity; never an OS container path.
    pub session_cwd: Arc<tool_api::SessionCwd>,
    /// Whether the wired secure-storage backend can actually PERSIST credentials
    /// (i.e. is a real OS Keychain/Keystore, `is_encrypted() == true`). Mobile
    /// currently wires the non-persisting `PlainTextSecureStorage` stub, so this
    /// is `false` and OAuth `/login` cannot persist its tokens — the Login arm
    /// short-circuits with a clear message instead of failing at the persist step
    /// with a cryptic `BackendUnavailable` (audit re-pass, secure-storage finding;
    /// the real native store is a §11 / Plan-17 follow-up). Becomes `true`
    /// automatically once a native Keychain/Keystore SecureStorage is injected.
    pub oauth_supported: bool,
    /// Shared provider credential manager used by the live LLM client, OAuth,
    /// and the mobile provider-settings commands. Retaining this handle is what
    /// lets a credential written after boot take effect on the next request
    /// without rebuilding the engine.
    pub credentials: Arc<CredentialManager>,
    /// Mobile-only Linux userspace runtime seam (Android PRoot / iOS iSH),
    /// when the platform wires one. `None` preserves the pre-migration state.
    pub mobile_linux: Option<Arc<dyn MobileLinuxRuntime>>,
    /// The mobile MCP registry. It loads the app-private `settings.json` plus
    /// project `.mcp.json` entries using the shared MCP parser.
    pub mcp_registry: Arc<McpRegistry>,
    /// The exact registry/context pair used to materialize MCP tools for the
    /// main conversation.
    mcp_tool_registry: Arc<ToolRegistry>,
    mcp_tool_context: tool_api::BuiltinToolContext,
    /// Shared mobile LSP registry used by plugin registration, file sync, and
    /// passive diagnostics.
    pub lsp_registry: Arc<lsp::LspRegistry>,
    /// Whether the pinned TypeScript runtime passed the rootfs/target probe.
    /// Kept separate from the requested policy so the UI can show a degraded
    /// effective `off` without overwriting the user's preference.
    pub typescript_lsp_runtime_available: bool,
    /// Per-server CAS watermarks for asynchronous MCP settings reconciliation.
    /// A detached reload job may only clean up or publish work while its
    /// watermark is still current.
    mcp_reload_generations: Arc<StdMutex<HashMap<String, MobileMcpReloadIntent>>>,
    /// Most recent MCP OAuth authorization URL. Retained for hosts without a
    /// native deep-link opener so the user can copy it.
    pub mcp_oauth_authorization_url: Arc<StdMutex<Option<String>>>,
    /// Every `(provider, model)` this connection can actually route to — the
    /// LIVE client config after `apply_mobile_profile_allowlist`.
    ///
    /// `OrchestratorHandle::list_model_listings` cannot answer this. It returns
    /// the STATIC llm-runtime catalog: every builtin preset whether or not the
    /// user configured it, and — because it is assembled from
    /// `builtin_presets()` — no user-defined provider at all. Reading it left
    /// the picker wrong in both directions, advertising providers nobody enabled
    /// while hiding the custom endpoint someone had just configured.
    ///
    /// Desktop needs no equivalent: its picker gates the same static catalog on
    /// per-provider availability maps that mobile does not have.
    pub routable_listings: Vec<lingxi_core::host::ModelListing>,
    /// Settings-visible provider model directory generated before the mobile
    /// routing allowlist is applied.
    pub provider_model_catalog: Vec<ProviderModelCatalogEntryDto>,
    /// v3 Phase 1 (workflow-on-mobile): the connection's task registry —
    /// backs the `Workflow` tool's `LocalWorkflow` tasks, the Task command
    /// family (`TaskList`/`TaskOutput`/`TaskStop`), and the per-turn
    /// `<task-notification>` drain.
    pub(crate) task_registry: Arc<tasks::registry::TaskRegistry>,
    /// The same live ordered name store consumed by the mobile `/list-agents`
    /// provider. Retained only so host tests can seed the exact composed store.
    #[cfg(test)]
    pub(crate) wired_agent_name_registry:
        Arc<dyn lingxi_core::host::agent_name_registry::AgentNameRegistry>,
    /// Durable workflow handoff store used to adopt interrupted runs as paused
    /// when their owning session is resumed after a process restart.
    pub(crate) workflow_checkpoints:
        Arc<crate::mobile::workflow_support::MobileWorkflowCheckpointStore>,
    /// Status/progress sink shared by the registered workflow handler and its
    /// launcher so events buffered during task registration can be flushed.
    pub(crate) workflow_status_sink: Arc<crate::mobile::workflow_support::MobileWorkflowStatusSink>,
    /// The same launcher used by the Workflow tool. Keeping one instance here
    /// makes explicit UI resume use the identical validation/checkpoint path.
    pub(crate) workflow_launcher: Arc<crate::mobile::workflow_support::MobileWorkflowLauncher>,
    /// The live current-session uuid. Updated by `retarget_session_writer` on
    /// every session change.
    pub(crate) active_session_uuid: Arc<std::sync::Mutex<String>>,
    pub(crate) parked_agent_restore_inheritance: lingxi_core::host::SubagentInheritance,
    pub(crate) agent_resume_gate: Arc<dyn lingxi_core::host::fork_resume_gate::ForkResumeGate>,
    pub(crate) main_report_waker: Arc<crate::main_report_waker::MainReportWakeRouter>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SlashAuthoritySnapshot {
    session_id: String,
    plan_active: bool,
    model: String,
    model_source: Option<ClientTextDto>,
    permission_mode: String,

    catalog: Vec<SlashCommandDto>,
}

fn lower_controls(
    controls: lingxi_core::host::ConversationControls,
    requested_permission: String,
    independent_plan_controls: bool,
    proactivity: lingxi_core::host::NativeProactivityStatusSnapshot,
) -> ConversationControlsDto {
    let mut controls = lower_conversation_controls(controls, proactivity);
    controls.permission.requested = requested_permission;
    // This legacy display value never goes to the enforcing gate.
    if controls.plan_active && !independent_plan_controls {
        controls.permission.effective = "plan".into();
    }
    for option in &mut controls.reasoning.spec.options {
        if matches!(&option.selection, ReasoningSelectionDto::Level { id } if id == "max") {
            option.persistable = false;
        }
    }
    controls
}

fn lower_model_details(listing: &lingxi_core::host::ModelListing) -> ModelDetailsDto {
    client::adapter::lowering::lower_model_details(listing)
}

fn lower_model_source(source: Option<&Utf16JsonProjection>) -> Option<ClientTextDto> {
    source.and_then(|source| ClientTextDto::from_projection(source).ok())
}

#[cfg(test)]
#[cfg(test)]
#[path = "host/tests/mobile_tool_gate_tests.rs"]
mod mobile_tool_gate_tests;

// Phase 2a-mobile: the multi-provider client config / chains / credential
// sources / pricing catalog are now assembled by `provider_config::assemble`
// (which owns the byte-equivalent Anthropic profile + the builtin catalog
// presets + the settings-`providers` merge). The old single-Anthropic
// `builtin_anthropic_config` / `apply_settings_providers` /
// `parse_routing_overrides` helpers from `platform_common::llm_config` are no
// longer wired here; they remain in `platform_common` (the desktop e2e tests
// still reach them via fully-qualified paths). Provider networking uses the
// shared SDK transport.

#[cfg(test)]
fn mobile_skill_listing_provider(
    registry: Arc<RwLock<command_api::CommandRegistry>>,
    session_mode: session::jsonl::SessionMode,
    read_file_state: Option<tool_api::read_file_state::ReadFileStateMap>,
) -> Arc<dyn orchestrator::prompt::skill_listing::SkillListingProvider> {
    mobile_skill_listing_provider_with_settings(
        registry,
        session_mode,
        read_file_state,
        Arc::new(|| Ok(false)),
        None,
        None,
    )
}

fn mobile_skill_listing_provider_with_settings(
    registry: Arc<RwLock<command_api::CommandRegistry>>,
    session_mode: session::jsonl::SessionMode,
    read_file_state: Option<tool_api::read_file_state::ReadFileStateMap>,
    include_code_review_suggestion: Arc<
        dyn Fn() -> Result<bool, lingxi_core::settings::SettingsError> + Send + Sync,
    >,
    listing_config: Option<MobileConfig>,
    command_snapshot_provider: Option<command_api::CommandSnapshotProvider>,
) -> Arc<dyn orchestrator::prompt::skill_listing::SkillListingProvider> {
    // Session state: once a touched file has revealed a conditional skill, a
    // later turn must not hide it again (the read-state map is an LRU, so the
    // matching path can age out).
    let conditional = Arc::new(std::sync::Mutex::new(skill::ConditionalSkills::new()));
    let precommit_registry = registry.clone();
    let precommit_snapshot_provider = command_snapshot_provider.clone();
    Arc::new(
        orchestrator::prompt::skill_listing::LazySkillListingProvider::new(move || {
            let registry = registry.clone();
            let conditional = conditional.clone();
            let read_file_state = read_file_state.clone();
            let listing_config = listing_config.clone();
            let command_snapshot_provider = command_snapshot_provider.clone();
            async move {
                if let Some(provider) = &command_snapshot_provider {
                    provider().await;
                }
                use command_api::CommandSource;
                let reg = registry.read().await;
                let effective_settings = listing_config
                    .as_ref()
                    .map(mobile_provider_settings)
                    .transpose()?;
                let usage_snapshot = listing_config.as_ref().and_then(|cfg| {
                    command_api::skill_usage::SkillUsageSnapshot::read(&cfg.lingxi_home).ok()
                });
                let full_catalog = reg
                    .native_source_ordered_commands()
                    .into_iter()
                    // Native `Sge`/`sso` visibility gates run before both
                    // full-catalog alias resolution and prompt listing.
                    .filter(|command| command.is_enabled)
                    .filter(|command| {
                        session_mode != session::jsonl::SessionMode::Chat
                            || command.loaded_from.as_deref()
                                != Some(crate::local_apps::SKILL_LOADED_FROM)
                    })
                    .map(
                        |command| orchestrator::prompt::skill_listing::SkillListingCatalogName {
                            name: command.name.clone(),
                            user_facing_name: command.user_facing_name.clone(),
                            aliases: command.aliases.clone(),
                        },
                    )
                    .collect::<Vec<_>>();
                let display_names =
                    orchestrator::prompt::skill_listing::NativeDisplayNameResolver::new(
                        &full_catalog,
                    );
                let touched = read_file_state.as_ref().map_or_else(Vec::new, |m| {
                    m.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .keys()
                });
                let root =
                    std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
                let entries = reg
                    .model_invocable_commands() // !disable_model_invocation (registry.rs)
                    .into_iter()
                    .filter(|c| c.is_enabled)
                    .filter(|c| {
                        session_mode != session::jsonl::SessionMode::Chat
                            || c.loaded_from.as_deref()
                                != Some(crate::local_apps::SKILL_LOADED_FROM)
                    })
                    // Native `cmd.type === 'prompt'`; dispatch kind alone does
                    // not classify prompt commands, and builtin prompts use
                    // the separate `Xwr` bundled-skill gate below.
                    .filter(|c| c.is_prompt())
                    // A CONDITIONAL skill (`paths:`) stays out of the listing
                    // until the session has touched a matching file
                    // (claude-code `lhr`).
                    .filter(|c| match c.paths.as_deref() {
                        None => true,
                        Some(patterns) => conditional
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .is_available_named(&c.name, patterns, &touched, &root),
                    })
                    // Native Gee eligibility after mobile mode/workspace filtering.
                    .filter(|c| {
                        c.source == CommandSource::Builtin
                            || matches!(
                                c.loaded_from.as_deref(),
                                Some("bundled" | "skills" | "syncedSkills" | "commands_DEPRECATED")
                            )
                            || c.has_user_specified_description
                            || c.when_to_use.is_some()
                    })
                    .filter_map(|c| {
                        use orchestrator::prompt::skill_listing::{
                            native_builtin_skill_gate_active, native_skill_listing_mode,
                            native_skill_override, SkillListingEntry,
                        };
                        let mut entry = SkillListingEntry {
                            name: c.name.clone(),
                            display_name: c.name.clone(),
                            user_facing_name: c.user_facing_name.clone(),
                            unqualified_name: c.unqualified_name.clone(),
                            is_synced_skill: c.loaded_from.as_deref() == Some("syncedSkills"),
                            bare_name_reserved: c.bare_name_reserved,
                            aliases: c.aliases.clone(),
                            source: c.native_source.clone(),
                            plugin_name: c.plugin_name.clone(),
                            description: c.description.clone(),
                            when_to_use: c.when_to_use.clone().map(Into::into),
                            is_bundled_prompt: c.source == CommandSource::Bundled,
                            is_name_only: false,
                            priority: usage_snapshot
                                .as_ref()
                                .map_or(0.0, |snapshot| snapshot.priority_for_command(&c.name)),
                        };
                        let is_builtin_prompt = c.source == CommandSource::Builtin;
                        let disable_bundled_skills =
                            crate::bundled_skills_policy::bundled_skills_disabled(
                                effective_settings.as_ref().is_some_and(|settings| {
                                    settings.disable_bundled_skills == Some(true)
                                }),
                            );
                        let builtin_gate_active = is_builtin_prompt
                            && native_builtin_skill_gate_active(
                                &c.name,
                                disable_bundled_skills,
                                crate::bundled_skills_policy::local_policy_allows_bundled_skills(
                                    None,
                                ),
                                Some(&[]),
                            );
                        let mode = native_skill_listing_mode(
                            native_skill_override(
                                &entry,
                                effective_settings
                                    .as_ref()
                                    .and_then(|settings| settings.skill_overrides.as_ref()),
                                None,
                                None,
                            ),
                            c.source == CommandSource::Plugin,
                            builtin_gate_active,
                        );
                        if matches!(
                            mode,
                            lingxi_core::settings::SkillOverride::Off
                                | lingxi_core::settings::SkillOverride::UserInvocableOnly
                        ) {
                            return None;
                        }
                        entry.is_name_only = mode == lingxi_core::settings::SkillOverride::NameOnly;
                        entry.display_name = display_names.display_name(&entry);
                        Some(entry)
                    })
                    .collect();
                let budget_settings = effective_settings.as_ref().map_or_else(
                    orchestrator::prompt::skill_listing::SkillListingBudgetSettings::default,
                    |settings| orchestrator::prompt::skill_listing::SkillListingBudgetSettings {
                        budget_fraction: settings.skill_listing_budget_fraction,
                        max_desc_chars: settings.skill_listing_max_desc_chars,
                    },
                );
                Ok(orchestrator::prompt::skill_listing::SkillListingSnapshot {
                    entries,
                    budget_settings,
                })
            }
        })
        .with_bash_precommit_skills(move |entries| {
            let registry = precommit_registry.clone();
            let include_code_review_suggestion = include_code_review_suggestion.clone();
            let command_snapshot_provider = precommit_snapshot_provider.clone();
            async move {
                if let Some(provider) = &command_snapshot_provider {
                    provider().await;
                }
                let include_code_review_suggestion = include_code_review_suggestion()?;
                let registry_guard = registry.read().await;
                Ok(crate::skill_prompt::bash_precommit_skills(
                    &registry_guard,
                    &entries,
                    include_code_review_suggestion,
                ))
            }
        }),
    )
}

fn mobile_code_review_suggestion_provider(
    cfg: MobileConfig,
) -> Arc<dyn Fn() -> Result<bool, lingxi_core::settings::SettingsError> + Send + Sync> {
    Arc::new(move || {
        // cfg.cwd owns the HOST settings root; SessionCwd may name a guest mount.
        let settings = mobile_provider_settings(&cfg)?;
        Ok(settings.include_code_review_suggestion == Some(true))
    })
}

async fn mobile_live_plugin_skill_count(dispatcher: &RegistrySlashDispatcher) -> usize {
    dispatcher.refresh_command_snapshot().await;
    let registry = dispatcher.registry();
    let registry = registry.read().await;
    registry
        .list_all()
        .into_iter()
        .filter(|command| command.source == command_api::CommandSource::Plugin)
        .count()
}

fn mobile_reload_skills_handler(
    registry: Arc<RwLock<command_api::CommandRegistry>>,
    cwd: std::path::PathBuf,
    lingxi_home: std::path::PathBuf,
    home: std::path::PathBuf,
    device_skill_tools: Vec<String>,
    media_tools: Arc<ToolRegistry>,
    workflow_tool: Arc<tool_workflow::WorkflowTool>,
    workflow_command_snapshot: Arc<crate::workflow_catalog::WorkflowCommandSnapshot>,
    additional_roots: Vec<std::path::PathBuf>,
) -> command_api::builtins::reload_skills::ReloadSkillsHandler {
    let workflow_finalizer = workflow_command_snapshot.locked_post_reload_finalizer(workflow_tool);
    command_api::builtins::reload_skills::ReloadSkillsHandler::with_all_roots(
        registry,
        cwd,
        lingxi_home,
        None,
        home,
        additional_roots
            .iter()
            .map(|root| root.join(branding::DOT_DIR).join("skills"))
            .collect(),
        false,
    )
    .with_additional_command_dirs(
        additional_roots
            .iter()
            .map(|root| root.join(branding::DOT_DIR).join("commands"))
            .collect(),
    )
    .with_locked_post_reload_finalizer(
        true,
        Arc::new(move |reg| {
            crate::mobile::register_mobile_bundled_prompt_commands(reg);
            crate::mobile::device_skills::register_mobile_device_skills_with_tools(
                reg,
                &device_skill_tools,
                Some(media_tools.clone()),
            );
            workflow_finalizer(reg);
        }),
    )
}

/// Apply the mobile MCP dial preflight consistently on boot and reload.
/// OAuth-configured remote entries are only dialable when the platform supplied
/// an encrypted credential store; this check runs before `connect_all`, so it
/// cannot issue OAuth discovery, remote HTTP, or plaintext-storage writes.
fn mobile_mcp_preflight(
    mut configs: Vec<McpServerConfig>,
    oauth_supported: bool,
) -> Vec<McpServerConfig> {
    if oauth_supported {
        return configs;
    }
    for config in &mut configs {
        if config.config_error.is_none()
            && matches!(
                config.spec,
                lingxi_core::host::McpTransportSpec::Sse { oauth: Some(_), .. }
                    | lingxi_core::host::McpTransportSpec::Http { oauth: Some(_), .. }
            )
        {
            config.config_error =
                Some("MCP OAuth requires an encrypted secure credential store".to_string());
        }
    }
    configs
}

/// Serialize the complete MCP config for reload identity checks. `McpHeaders`
/// intentionally preserves insertion order because it is part of the server
/// key, so the serialized form also distinguishes a meaningful header-order
/// change. Returning `None` is fail-closed for equality: an unrepresentable
/// config is treated as changed and is never silently retained.
fn mobile_mcp_config_snapshot(config: &McpServerConfig) -> Option<String> {
    serde_json::to_string(config).ok()
}

fn mobile_mcp_config_unchanged(current: &McpServerConfig, desired: &McpServerConfig) -> bool {
    match (
        mobile_mcp_config_snapshot(current),
        mobile_mcp_config_snapshot(desired),
    ) {
        (Some(current), Some(desired)) => current == desired,
        _ => false,
    }
}

fn mobile_mcp_state_is_transitional(state: &mcp::connection::McpConnectionState) -> bool {
    matches!(
        state,
        mcp::connection::McpConnectionState::Connecting { .. }
            | mcp::connection::McpConnectionState::AwaitingOAuth { .. }
    )
}

fn mobile_mcp_reload_requires_replacement(
    current: &mcp::connection::McpConnectionState,
    desired: &McpServerConfig,
    intent_changed: bool,
) -> bool {
    if mobile_mcp_config_unchanged(current.config(), desired) {
        return mobile_mcp_state_is_transitional(current) && intent_changed;
    }
    true
}

/// Latest disk intent observed by mobile MCP reconciliation. This is kept
/// separately from the registry's visible state because a previous
/// background job may still be waiting on a lifecycle lock or a network/OAuth
/// operation while settings have already changed again.
struct MobileMcpReloadIntent {
    generation: u64,
    desired: Option<McpServerConfig>,
}

enum MobileMcpReloadJob {
    Remove {
        name: String,
        generation: u64,
        expected: McpServerConfig,
    },
    Connect {
        name: String,
        generation: u64,
        desired: McpServerConfig,
        previous: Option<McpServerConfig>,
    },
}

fn mobile_mcp_record_reload_intent(
    generations: &Arc<StdMutex<HashMap<String, MobileMcpReloadIntent>>>,
    name: &str,
    desired: Option<&McpServerConfig>,
) -> (u64, bool) {
    let mut generations = generations
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let unchanged =
        generations
            .get(name)
            .is_some_and(|intent| match (intent.desired.as_ref(), desired) {
                (Some(current), Some(desired)) => mobile_mcp_config_unchanged(current, desired),
                (None, None) => true,
                _ => false,
            });
    let intent = generations
        .entry(name.to_string())
        .or_insert_with(|| MobileMcpReloadIntent {
            generation: 0,
            desired: None,
        });
    if !unchanged {
        intent.generation = intent.generation.saturating_add(1);
        intent.desired = desired.cloned();
    }
    (intent.generation, !unchanged)
}

fn mobile_mcp_reload_generation_is_current(
    generations: &Arc<StdMutex<HashMap<String, MobileMcpReloadIntent>>>,
    name: &str,
    generation: u64,
) -> bool {
    generations
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(name)
        .map(|intent| intent.generation)
        == Some(generation)
}

fn is_plugin_owned_mcp_config(config: &McpServerConfig) -> bool {
    config.metadata.agent_source == Some(mcp::McpAgentSource::Plugin)
}

fn mobile_mcp_reload_guard(
    generations: &Arc<StdMutex<HashMap<String, MobileMcpReloadIntent>>>,
    name: &str,
    generation: u64,
) -> Arc<mcp::registry::McpOperationGuard> {
    let generations = generations.clone();
    let name = name.to_string();
    Arc::new(move || mobile_mcp_reload_generation_is_current(&generations, &name, generation))
}

async fn mobile_mcp_run_reload_job(
    job: MobileMcpReloadJob,
    registry: Arc<McpRegistry>,
    generations: Arc<StdMutex<HashMap<String, MobileMcpReloadIntent>>>,
) {
    match job {
        MobileMcpReloadJob::Remove {
            name,
            generation,
            expected,
        } => {
            let guard = mobile_mcp_reload_guard(&generations, &name, generation);
            let _ = registry
                .remove_without_revoking_auth_if_config_guarded(&name, &expected, guard)
                .await;
        }
        MobileMcpReloadJob::Connect {
            name,
            generation,
            desired,
            previous,
        } => {
            let guard = mobile_mcp_reload_guard(&generations, &name, generation);
            if let Some(previous) = previous.as_ref() {
                if let Err(error) = registry
                    .remove_without_revoking_auth_if_config_guarded(&name, previous, guard.clone())
                    .await
                {
                    tracing::debug!(server = %name, %error, "mobile MCP reload removal failed");
                    return;
                }
            }

            loop {
                if !mobile_mcp_reload_generation_is_current(&generations, &name, generation) {
                    return;
                }
                let current = registry
                    .connections
                    .read()
                    .await
                    .get(&name)
                    .map(|state| state.config().clone());
                if current
                    .as_ref()
                    .is_some_and(|config| mobile_mcp_config_unchanged(config, &desired))
                {
                    return;
                }
                if let Some(current) = current {
                    // A prior generation may have completed after this job's
                    // initial conditional removal. Retire only the exact
                    // state observed here; the registry rechecks it under its
                    // lifecycle lock before touching clients/catalog/cache.
                    if let Err(error) = registry
                        .remove_without_revoking_auth_if_config_guarded(
                            &name,
                            &current,
                            guard.clone(),
                        )
                        .await
                    {
                        tracing::debug!(server = %name, %error, "mobile MCP reload removal failed");
                        return;
                    }
                    continue;
                }
                match registry
                    .connect_if_current(desired.clone(), guard.clone())
                    .await
                {
                    Ok(Some(_)) => return,
                    Ok(None) => {
                        // The registry either observed a newer generation or
                        // another config won the lifecycle race. Re-read the
                        // state and let the guarded conditional removal above
                        // retire only that exact state if this generation is
                        // still current.
                        continue;
                    }
                    Err(error) => {
                        tracing::debug!(server = %name, %error, "mobile MCP reload connect failed");
                        return;
                    }
                }
            }
        }
    }
}

fn mobile_mcp_oauth_authorization_callback(
    slot: Arc<StdMutex<Option<String>>>,
    opener: Option<Arc<dyn lingxi_core::host::DeepLinkOpener>>,
) -> mcp::oauth::OnAuthorizationUrl {
    Arc::new(move |url| {
        // Record before attempting the native opener. A successful open is
        // still observable as a copyable fallback, and an opener rejection or
        // missing opener cannot lose the authorization URL.
        if let Ok(mut current) = slot.lock() {
            *current = Some(url.to_string());
        }
        if let Some(opener) = opener.as_ref() {
            let opener = opener.clone();
            let url = url.to_string();
            tokio::spawn(async move {
                if let Err(error) = opener.open(url).await {
                    tracing::warn!(%error, "MCP OAuth authorization URL opener failed; copy the recorded URL");
                }
            });
        } else {
            tracing::info!(url = %url, "MCP OAuth authorization URL is ready to copy");
        }
    })
}

/// Errors surfaced to the foreign (Swift / Kotlin) host across the FFI boundary.
///
/// This is the SINGLE shared error vocabulary both FFI packager crates re-export
/// (F3-04), folded from the legacy per-crate `MobileEngineError`: keeping it in
/// the shared host crate is what prevents iOS and Android from drifting. Under
/// the `uniffi` feature (F3-01) this becomes `#[derive(uniffi::Error)]`-able; it
/// is intentionally flat (no embedded engine types) so it marshals across the
/// boundary unchanged.
#[derive(Debug, Clone, thiserror::Error)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Error))]
pub enum MobileEngineError {
    /// The requested session id is not registered with this engine handle.
    #[error("session not found")]
    NotFound,
    /// The engine is in a state that does not allow the requested operation.
    #[error("invalid state")]
    InvalidState,
    /// `build_mobile_engine` was called off-device. The real device `Platform`
    /// (`platform-ios` / `platform-android`) is `cfg(target_os)`-gated, so the
    /// FFI constructor returns this on the host — but the shared session host
    /// itself is fully exercised off-device via the test shim.
    #[error("platform unavailable on this target")]
    PlatformUnavailable,
    /// Catch-all for engine-internal failures (the message is log-safe).
    #[error("internal: {0}")]
    Internal(String),
}

/// Authoritative admission facts for client-persisted turn IDs. A coalesced
/// member's recovery snapshot names its actual executor owner.
#[derive(Debug, Clone)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct MobileTurnAdmissionDto {
    pub turn_id: u64,
    pub admitted: bool,
    pub queued: bool,
    pub settled: bool,
    pub executor_active: bool,
    pub recovery: Option<client::protocol::events::TurnRecoverySnapshotDto>,
}

enum MobileStartupInput {
    Prompt {
        text: Utf16JsonProjection,
        mode: Option<PromptModeDto>,
        images: Vec<ImageRefDto>,
        skill: Option<DurableSkillPrompt>,
        client_turn_id: Option<u64>,
    },
    Slash {
        raw: Utf16JsonProjection,
        images: Vec<ImageRefDto>,
    },
}

/// Own the interval before a real driver JoinHandle is installed. A foreign
/// future can disappear even while its initial callback is permanently parked.
/// Cleanup owns only runtime components, never the FFI handle or its Runtime.
struct MobileTurnStartupGuard {
    turn: Arc<ActiveTurn>,
    active: Arc<Mutex<Option<Arc<ActiveTurn>>>>,
    durable: Arc<DurableTurnStore>,
    queue: Arc<msgqueue::MessageQueueManager>,
    permissions: Arc<AdapterPermissionGate>,
    events: Arc<dyn client::adapter::ClientEventSink>,
    runtime: tokio::runtime::Handle,
    tasks: tokio_util::task::TaskTracker,
    input: Option<MobileStartupInput>,
    armed: bool,
}

impl MobileTurnStartupGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for MobileTurnStartupGuard {
    fn drop(&mut self) {
        if !self.armed || self.turn.completed.load(Ordering::Acquire) {
            return;
        }
        self.turn.explicit_cancel.store(true, Ordering::Release);
        self.turn.foreign_abandoned.cancel();
        self.turn.cancel.cancel();
        // Spawn + set_task_handle have no suspension point. The sole aborted
        // startup future cannot concurrently install a second driver here.
        let driver_owned = self
            .turn
            .task
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_some();
        let turn = self.turn.clone();
        let task_turn = turn.clone();
        let active = self.active.clone();
        let durable = self.durable.clone();
        let queue = self.queue.clone();
        let permissions = self.permissions.clone();
        let events = self.events.clone();
        let delivery_runtime = self.runtime.clone();
        let input = self.input.take();
        let task = self.runtime.spawn(self.tasks.track_future(async move {
            let gate = task_turn.initial_event_gate.lock().await;
            let mut terminals = Vec::new();
            if let Some(id) = task_turn.turn_id {
                if matches!(durable.load(&task_turn.session_id, id), Err(DurableTurnStoreError::NotFound { .. })) {
                    let admitted = match input {
                        Some(MobileStartupInput::Prompt { text, mode, images, skill, client_turn_id }) =>
                            durable.begin_direct_with_skill_prompt(&task_turn.session_id, id, client_turn_id, text, mode, images, skill),
                        Some(MobileStartupInput::Slash { raw, images }) =>
                            durable.admit_queued_slash(&task_turn.session_id, Some(id), Some(id), raw, images),
                        None => Err(DurableTurnStoreError::NotFound { session_id: task_turn.session_id.clone(), turn_id: id }),
                    };
                    if let Err(error) = admitted {
                        tracing::warn!(%error, "mobile: abandoned startup checkpoint could not be established");
                    }
                }
                let cancellation = durable.load(&task_turn.session_id, id).and_then(|checkpoint| {
                    if checkpoint.coalesced_batch.is_some() {
                        durable.cancel_coalesced(&task_turn.session_id, id).map(|batch| batch.map(|(ids, snapshot)| {
                            ids.into_iter().map(|member| {
                                let mut proof = snapshot.clone();
                                if member != proof.turn_id { proof.turn_id = member; proof.first_sequence = 0; proof.last_sequence = 0; }
                                proof
                            }).collect::<Vec<_>>()
                        }).unwrap_or_default())
                    } else if checkpoint.state.is_none() {
                        durable.cancel_unstarted_initial(&task_turn.session_id, id).map(|snapshot| vec![snapshot])
                    } else {
                        durable.cancel(&task_turn.session_id, id).map(|snapshot| snapshot.into_iter().collect())
                    }
                });
                match cancellation {
                    Ok(snapshots) => terminals = snapshots,
                    Err(DurableTurnStoreError::Terminal { .. }) | Err(DurableTurnStoreError::NotFound { .. }) => {},
                    Err(error) => tracing::warn!(%error, "mobile: abandoned startup cancellation could not be persisted"),
                }
            }
            drop(gate);
            if driver_owned {
                task_turn.wait_completed().await;
            } else {
                clear_mobile_turn_slot(&active, &queue, &task_turn).await;
                if let Some(owner_id) = task_turn.permission_owner_id {
                    permissions.end_main_turn(owner_id);
                }
                task_turn.mark_completed();
            }
            // Completion and slot release do not depend on a foreign terminal
            // acknowledgement. The delivery task holds no engine/Runtime Arc.
            if !terminals.is_empty() {
                delivery_runtime.spawn(async move {
                    // An unavailable listener cannot retain the native cleanup
                    // graph forever. Durable metadata remains authoritative.
                    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), async move {
                        for snapshot in terminals { events.emit(ClientEvent::TurnRecoveryState { snapshot }).await; }
                    }).await;
                });
            }
        }));
        if !driver_owned {
            turn.set_task_handle(task);
        }
    }
}

struct MobileSessionAnchor {
    path: std::path::PathBuf,
    session_id: uuid::Uuid,
    file_id: u128,
    observed_len: u64,
}

#[cfg(unix)]
fn mobile_anchor_file_id(metadata: &std::fs::Metadata) -> u128 {
    use std::os::unix::fs::MetadataExt;
    (u128::from(metadata.dev()) << 64) | u128::from(metadata.ino())
}

#[cfg(not(unix))]
fn mobile_anchor_file_id(metadata: &std::fs::Metadata) -> u128 {
    metadata
        .created()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |time| time.as_nanos())
}

#[cfg(test)]
static MOBILE_ANCHOR_STARTUP_SCANS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, usize>>,
> = std::sync::OnceLock::new();

#[cfg(test)]
fn mobile_anchor_startup_scan_count(path: &std::path::Path) -> usize {
    MOBILE_ANCHOR_STARTUP_SCANS
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .get(path)
        .copied()
        .unwrap_or(0)
}

/// A startup attachment may precede the first user turn. Keep this predicate
/// shared between empty-session anchoring and cold replay, so no other kind of
/// attachment (in particular a deferred tool) can be treated as empty history.
fn mobile_startup_hook_attachment(attachment: &Utf16JsonProjection) -> bool {
    let event = attachment.string_at("/hookEvent");
    let name = attachment.string_at("/hookName");
    let kind = attachment.string_at("/type");
    if kind == Some("hook_additional_context") {
        let content = attachment.at_pointer("/content");
        return event == Some("SessionStart")
            && name == Some("SessionStart")
            && attachment.string_at("/toolUseID") == Some("SessionStart")
            && content
                .and_then(|value| value.array_len())
                .is_some_and(|length| {
                    length > 0
                        && (0..length).all(|index| {
                            content
                                .and_then(|value| value.get_index(index))
                                .and_then(|value| value.as_str())
                                .is_some()
                        })
                });
    }
    let startup_hook = matches!(
        (event, name),
        (Some("SessionStart"), Some("SessionStart:startup"))
            | (Some("InstructionsLoaded"), Some("InstructionsLoaded"))
    );
    if !startup_hook
        || attachment
            .string_at("/toolUseID")
            .and_then(|id| uuid::Uuid::parse_str(id).ok())
            .is_none()
    {
        return false;
    }
    let string = |field: &str| attachment.string_at(field).is_some();
    let number = |field: &str| {
        attachment
            .at_pointer(field)
            .and_then(|value| value.as_number())
            .is_some()
    };
    match kind {
        Some("hook_success") => {
            string("/content")
                && string("/stdout")
                && string("/stderr")
                && number("/exitCode")
                && string("/command")
                && number("/durationMs")
        }
        Some("hook_non_blocking_error") => {
            string("/stdout") && string("/stderr") && number("/exitCode")
        }
        Some("hook_cancelled") => true,
        Some("hook_system_message") => string("/content"),
        _ => false,
    }
}

fn mobile_anchored_startup_only(loaded: &session::jsonl::LoadedTranscript, id: uuid::Uuid) -> bool {
    if !loaded.mobile_empty_sessions.contains(&id.to_string())
        || loaded.malformed_line_count != 0
        || loaded.messages_in_order.is_empty()
    {
        return false;
    }
    let mut seen = std::collections::HashSet::new();
    loaded.messages_in_order.iter().all(|row| {
        let Ok(row_id) = uuid::Uuid::parse_str(&row.uuid) else {
            return false;
        };
        let parent_valid = row.parent_uuid.as_ref().is_none_or(|parent| {
            uuid::Uuid::parse_str(parent)
                .ok()
                .is_some_and(|parent| seen.contains(&parent))
        });
        let valid = row.message_type == "attachment"
            && uuid::Uuid::parse_str(&row.session_id).ok() == Some(id)
            && !row.is_sidechain
            && !seen.contains(&row_id)
            && parent_valid
            && row.message.to_json_string().ok().as_deref() == Some("null")
            && row.tool_use_result_projection.is_none()
            && ["rendered", "renderedRole", "toolUseResult"]
                .iter()
                .all(|field| !row.extra.contains_property(field))
            && row
                .attachment_projection
                .as_ref()
                .is_some_and(mobile_startup_hook_attachment);
        seen.insert(row_id);
        valid
    })
}

/// Replay the existing startup attachments using the same projections as a
/// normal conversation, even though there is not yet a user/assistant tip.
fn replay_mobile_anchored_startup(
    path: std::path::PathBuf,
    source: String,
    loaded: session::jsonl::LoadedTranscript,
    id: uuid::Uuid,
    instruction_epoch: u64,
) -> orchestrator::ReplayedSession {
    let sid = id.to_string();
    let transcript_metadata =
        session::jsonl::JsonlWriter::capture_session_metadata_source(&source, &sid);
    let profile_epoch = instruction_epoch;
    let (snapshot, rendering) =
        orchestrator::resume::prompt_state_for_epoch_from_source(&source, &sid, profile_epoch);
    let mut runtime_metadata =
        orchestrator::resume::runtime_metadata_from_messages(&loaded.messages_in_order);
    let (agent_type, agent_definition) =
        session::jsonl::loader::agent_resume_state_from_loaded(&loaded, &sid);
    runtime_metadata.main_thread_agent_type = agent_type;
    runtime_metadata.main_thread_agent_definition = agent_definition;
    runtime_metadata.prompt_snapshot = snapshot;
    runtime_metadata.prompt_snapshot_epoch = Some(profile_epoch);
    runtime_metadata.context_rendering_hint = rendering;
    let worktree_session = loaded.worktree_states.get(&sid).cloned();
    let messages = loaded.messages_in_order;
    let last_message_uuid = messages
        .last()
        .and_then(|row| uuid::Uuid::parse_str(&row.uuid).ok());
    let state = orchestrator::resume::state_from_messages(id, &messages);
    let display_history = state.history.clone();
    let client_state_tool_results =
        orchestrator::resume::client_state_tool_results_from_messages(&messages);
    orchestrator::ReplayedSession {
        transcript_path: path,
        working_directory: None,
        worktree_session,
        transcript_metadata,
        state,
        display_history,
        // These lifecycle attachments project only to model-only meta rows,
        // so there are no visible message timestamps to restore.
        display_timestamps: Default::default(),
        last_message_uuid,
        messages,
        runtime_metadata,
        client_state_tool_results,
    }
}

/// The real mobile session host (plan F3-04): the opaque handle the foreign
/// (Swift / Kotlin) side holds for the lifetime of one engine connection.
///
/// This is the grown-up form of the M8 stub (which held only an `Arc<dyn
/// Platform>` + a `skill_count` and whose `create_session` returned an
/// `Internal` error). It now OWNS, per governing decision §0.5 (one connection ⇒
/// one engine host):
///
/// - the **handle-owned tokio runtime** (`rt-multi-thread`) every turn / FFI
///   `submit` (F3-05) is driven on — so the engine never blocks the foreign UI
///   thread, and F3-07 registers this same runtime as `UniFFI`'s foreign async
///   executor;
/// - the fully-wired [`MobileRuntime`] from [`build_mobile`] (F3-03): the
///   orchestrator bound to the [`AdapterOutputStream`] + the id-keyed
///   [`AdapterPermissionGate`], the slash dispatcher, the auth handle;
/// - the registered foreign [`ClientEventListener`] (re-surfaced via
///   [`MobileRuntime::listener`]) that the adapter feeds every translated
///   [`client::protocol::events::ClientEvent`].
///
/// Both FFI packager crates (`ios-framework` / `android-aar`) RE-EXPORT this
/// shared host rather than each re-deriving it — that is what keeps iOS and
/// Android from drifting (plan F3-04). Under the `uniffi` feature this becomes
/// `#[derive(uniffi::Object)]`.
///
/// The connection-scoped adapter sinks (output stream / permission gate /
/// listener) survive an in-place orchestrator swap on New / Resume (§0.5); F3-05
/// adds the async `submit` that resolves the parked permission gate from inbound
/// commands and drives the turn on the owned runtime.
#[cfg_attr(feature = "uniffi", derive(uniffi::Object))]
pub struct MobileEngineHandle {
    self_weak: std::sync::Weak<Self>,
    /// Summary work belongs to this source and never cancels its active turn.
    handoffs: Arc<crate::handoff::SessionHandoffManager>,
    /// This Host generation owns all side state; no durable store is involved.
    side_chats: Arc<crate::side_chat::SideChatManager>,
    session_cron: Option<Arc<cron::CronScheduler>>,
    scheduled_reload: std::sync::atomic::AtomicBool,
    settings: Option<::configuration_admin::settings_bridge::SettingsContext>,
    task_notification_watcher: tokio::task::AbortHandle,
    task_notification_watcher_join: Option<tokio::task::JoinHandle<()>>,
    /// Tracks the queue watcher and every accepted turn until their futures
    /// have actually been dropped, including after the active slot is cleared.
    turn_tasks: tokio_util::task::TaskTracker,
    /// The handle-owned multi-thread tokio runtime. Owned (not borrowed) so the
    /// engine outlives any single FFI call and F3-05's `submit(SendPrompt)` can
    /// `spawn` a streaming turn that returns promptly while results stream to the
    /// listener. F3-07 registers this runtime as the foreign async executor.
    runtime: Option<tokio::runtime::Runtime>,
    /// The fully-wired mobile runtime: orchestrator + dispatcher + auth + the
    /// connection-scoped [`AdapterPermissionGate`] + the registered listener.
    inner: MobileRuntime,
    /// The connection's event sink (a [`ListenerSink`] over the registered
    /// listener). Held so [`Self::submit`] can synthesize boundary events
    /// (`TurnStarted` / `MessageComplete`) and push listing replies to the SAME
    /// outbound channel the streamed turn events ride.
    event_sink: Arc<dyn client::adapter::ClientEventSink>,
    /// The same outbound channel as [`Self::event_sink`], taken BEFORE the
    /// [`TurnLifecycleListener`] wrap.
    ///
    /// `SystemNotice` is live-turn payload (`TurnLifecycleListener::
    /// is_live_turn_payload`), so the turn gate drops one emitted while no turn
    /// is in flight. That is right for stray turn output arriving after the
    /// active-turn slot is cleared, and wrong for a connection-scoped
    /// acknowledgement a command handler owes the user right now — the gate
    /// cannot tell the two apart, because both ride the same variant.
    ///
    /// This is mobile's counterpart to bridge-server's private
    /// `unscoped_event_sink` (`apps/bridge-server/src/server.rs`), which is why
    /// the desktop host does not have this bug: `server.rs` already routes every
    /// `ClientCommand` through the unscoped sink, so a command handler's reply
    /// never meets the turn filter there.
    ///
    /// Use ONLY for events that belong to the connection rather than to a turn;
    /// anything a turn produces must keep going through [`Self::event_sink`] so
    /// it stays gated, sequenced and journaled.
    connection_sink: Arc<dyn client::adapter::ClientEventSink>,
    /// The cancellation token for the IN-FLIGHT turn, armed by
    /// `submit(SendPrompt)` and fired by `submit(Cancel)`. `None` when no turn is
    /// active. One connection ⇒ one in-flight turn (§0.5), so a single slot.
    active_cancel: Arc<Mutex<Option<Arc<ActiveTurn>>>>,
    /// Explicit IDs remain fenced after cancel until this handle is dropped.
    turn_admission: turn_admission::TurnAdmission,
    #[cfg(test)]
    submit_test_gate: std::sync::Mutex<Option<Arc<SubmitPollGate>>>,
    #[cfg(test)]
    reserve_test_gate: std::sync::Mutex<Option<Arc<SubmitPollGate>>>,
    #[cfg(test)]
    queue_test_gate: std::sync::Mutex<Option<Arc<SubmitPollGate>>>,
    #[cfg(test)]
    initial_event_test_gate: std::sync::Mutex<Option<Arc<SubmitPollGate>>>,
    #[cfg(test)]
    slash_running_test_gate: std::sync::Mutex<Option<Arc<SubmitPollGate>>>,
    #[cfg(test)]
    queued_anchor_failure_for_test: Notify,
    /// The same priority-aware message queue used by desktop/CLI. Running
    /// prompts enter at `Next` and are consumed inside the existing turn loop.
    message_queue: Arc<msgqueue::MessageQueueManager>,
    loop_transition: Arc<Mutex<()>>,
    cancel_reason: orchestrator::prompt::mid_turn_input::CancelReasonFlag,
    /// Correlates interactive `AskUserQuestion` events with inbound answers.
    ask_user_question_broker: Arc<client::adapter::AskUserQuestionBroker>,
    /// Crash-safe input, event cursor, and recovery policy for client-addressed
    /// turns. This is deliberately independent from Activity/View ownership.
    durable_turns: Arc<DurableTurnStore>,
    /// Producer side of the tool-to-broker bridge. Retaining it with the
    /// handle keeps the broker's input lifetime explicit and lets host tests
    /// exercise ownership-scoped pause cancellation through the real path.
    ask_user_question_tx: tokio::sync::mpsc::Sender<tool_ui::AskUserQuestionExchange>,
    /// Number of builtin mobile skills assembled (the M8 smoke signal, retained
    /// so the existing Swift/Kotlin smoke test keeps working).
    skill_count: usize,
    /// The `~/.claude`-equivalent root the session enumerator walks
    /// (`<lingxi_home>/projects/<sanitized cwd>/*.jsonl`). Captured from the
    /// `MobileConfig` so `submit(ListSessions)` can read the on-disk catalog
    /// without re-deriving it (SESSIONS/HISTORY).
    lingxi_home: std::path::PathBuf,
    /// Process-wide per-settings-file transaction lock shared by every mobile
    /// engine handle in this process. Plugin toggles and reasoning selection
    /// both read-modify-write the same document.
    settings_write_lock: Arc<Mutex<()>>,
    /// The session enumerator's `cwd` key (its sanitized form selects the project
    /// subdir under `lingxi_home/projects/`). Captured from the `MobileConfig`.
    /// Lifecycle watermark used by the child-agent pump. Session switches
    /// publish this only after their SessionStarted/SessionResumed (or
    /// SessionEnded for ClearSession) event has entered the shared sink.
    session_lifecycle_tx: tokio::sync::watch::Sender<String>,
    /// Model-visible filesystem, including the guest path fence.
    fs: Arc<dyn lingxi_core::host::FileSystem>,
    /// The active target whose initial transcript anchor has been established.
    /// Retargeting and failed initialization are retried under this guard.
    initialized_session_anchor: Mutex<Option<MobileSessionAnchor>>,
    /// Host-coordinate access for paths derived from the trusted configuration,
    /// transcript catalog, and already validated workspace directory.
    host_fs: Arc<dyn lingxi_core::host::FileSystem>,
    /// The deterministic build recipe, captured so the cron firing path
    /// (the per-task `run_cron_task_if_due`) can rebuild a FRESH, throwaway
    /// [`MobileRuntime`] per fired job (an isolated session that never pollutes
    /// the user's live conversation). Also carries `cwd`, which resolves the
    /// `<cwd>/.lingxi/scheduled_tasks.json` the cron FFI reads/writes.
    firer_cfg: MobileConfig,
    /// The aggregate device `Platform`, captured alongside `firer_cfg` so the
    /// cron firing path can call `build_mobile_inner` (and reach `filesystem()` /
    /// `clock()`) without re-deriving the device handles.
    firer_platform: Arc<dyn Platform>,
}

/// Wait until all native owners for a session have drained. This observes the
/// process-local registry only; a subsequent mount still performs admission.
#[cfg_attr(feature = "uniffi", uniffi::export(async_runtime = "tokio"))]
pub async fn wait_for_mobile_session_release(
    lingxi_home: String,
    session_id: String,
    timeout_ms: u32,
) -> bool {
    if lingxi_home.is_empty() {
        return false;
    }
    let Ok(id) = uuid::Uuid::parse_str(session_id.strip_prefix("sess:").unwrap_or(&session_id))
    else {
        return false;
    };
    let home = std::path::PathBuf::from(canonical_cwd_string(std::path::Path::new(&lingxi_home)));
    let id = lingxi_core::types::SessionId::from_uuid(id);
    let deadline = tokio::time::Instant::now()
        + std::time::Duration::from_millis(u64::from(timeout_ms.min(60_000)));
    loop {
        if !crate::mobile::transcript::session_owner_is_live(home.clone(), id) {
            return true;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return false;
        }
        tokio::time::sleep_until((now + std::time::Duration::from_millis(25)).min(deadline)).await;
    }
}

impl Drop for MobileRuntime {
    fn drop(&mut self) {
        begin_mobile_attachment_revocation(
            self.media_attachment_handle.take(),
            self.media_attachment_confirmed_callback.take(),
        );
        // Also covers short-lived cron runtimes that have no MobileEngineHandle.
        self.orchestrator.close_background_producer_admission();
    }
}

impl MobileRuntime {
    /// Keep every session-scoped tool and transcript consumer on one identity.
    /// The caller owns the foreground/background session lease while switching.
    async fn retarget_session_context(
        &self,
        home: &std::path::Path,
        session_id: lingxi_core::types::SessionId,
        cwd: &str,
    ) -> Result<(), ClientError> {
        let next_session_id = session_id.as_uuid().to_string();
        let previous_session_id = self
            .active_session_uuid
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if previous_session_id != next_session_id {
            if let Some(pending) = self
                .media_agent_handoffs
                .clear_for_session(&previous_session_id)
            {
                if let Some(service) = self.media_service.as_ref() {
                    crate::media_handoff::stop_media_session(
                        service,
                        &pending.request.session,
                        media_api::MediaOwner::Session {
                            session_id: previous_session_id.clone(),
                        },
                    )
                    .await;
                } else {
                    tracing::warn!(
                        session_id = %previous_session_id,
                        "discarded pending media conversation handoff without a media service for cleanup"
                    );
                }
            }
            if let Some(service) = self.media_service.as_ref() {
                let stopped = crate::media_handoff::stop_media_owner_resources(
                    service,
                    media_api::MediaOwner::Session {
                        session_id: previous_session_id.clone(),
                    },
                )
                .await;
                if stopped > 0 {
                    tracing::debug!(
                        session_id = %previous_session_id,
                        stopped,
                        "stopped active media resources for the retired mobile session"
                    );
                }
            }
            if let Some(audio) = self.mcp_tool_context.audio.as_ref() {
                let owner = AudioOwner::Session {
                    session_id: previous_session_id.clone(),
                };
                if let Err(error) = end_mobile_audio_owner(
                    audio,
                    &self.mcp_tool_context.audio_recording_handles,
                    owner,
                )
                .await
                {
                    tracing::warn!(
                        kind = %error.kind,
                        %error,
                        "mobile audio owner teardown failed during session switch"
                    );
                }
            }
        }
        if let Some(scheduler) = self.wakeup_scheduler.get() {
            tool_cron::stop_dynamic_loop(Some(scheduler)).await;
            if let Some(state) = scheduler.loop_runtime() {
                state.reset();
            }
        }
        let active = self.session_writer.active_path();
        let path = if active
            .file_stem()
            .and_then(|value| value.to_str())
            .and_then(|value| uuid::Uuid::parse_str(value).ok())
            == Some(session_id.as_uuid())
        {
            active
        } else {
            orchestrator::transcript_paths::main_transcript_path(
                home,
                cwd,
                &session_id.as_uuid().to_string(),
            )
        };
        // The owned orchestrator switch has already prepared and installed this
        // session's durable lock. Publish the same target to host consumers;
        // retargeting only the display path would leave durable appends behind.
        self.session_writer
            .activate_session_target(session_id, path, std::path::PathBuf::from(cwd))
            .map_err(|error| ClientError::Internal {
                message: format!("session transcript authority: {error}"),
            })?;
        // New/Resume may activate another project. Resolve against that real
        // root (not a Bash-mutated cwd), keeping the slug restored at commit.
        self.orchestrator
            .rebind_plan_directory_to_project_root(&self.session_cwd.project_root());
        // Keep the live session uuid in lockstep with the session on every
        // retarget (New/Resume/Clear).
        let session_uuid = next_session_id;
        {
            let mut guard = self
                .active_session_uuid
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *guard = session_uuid.clone();
            // The orchestrator installed this session's plan identity at its
            // durable commit. Keep that restored slug while host state follows
            // the switch; minting another here would split permission/tool paths.
            self.permission_gate
                .set_session_id(Some(session_uuid.clone()));
            self.task_registry
                .set_workflow_session_filter(Some(session_uuid.clone()));
        }
        Ok(())
    }
}

/// Keep shutdown dependencies until both independently owned producer families
/// have stopped and any launch recovery has been confirmed. A timed-out waiter
/// does not cancel either owner; retrying also lets transient recovery errors
/// settle without keeping a foreign UI thread blocked.
async fn wait_for_mobile_background_producers<O, L, LF, P, PF>(
    retained: O,
    mut drain_launches: L,
    mut drain_prewarm: P,
    attempt_budget: std::time::Duration,
    initial_retry: std::time::Duration,
    max_retry: std::time::Duration,
) -> O
where
    L: FnMut() -> LF,
    LF: std::future::Future<
        Output = lingxi_core::host::bg_session_forker::lifecycle::BackgroundLaunchDrainReport,
    >,
    P: FnMut() -> PF,
    PF: std::future::Future<Output = Vec<String>>,
{
    let mut launches_drained = false;
    let mut prewarm_drained = false;
    let mut retry = initial_retry;
    loop {
        let (launches, prewarm) = tokio::join!(
            async {
                if launches_drained {
                    None
                } else {
                    Some(tokio::time::timeout(attempt_budget, drain_launches()).await)
                }
            },
            async {
                if prewarm_drained {
                    None
                } else {
                    Some(tokio::time::timeout(attempt_budget, drain_prewarm()).await)
                }
            },
        );
        if let Some(result) = launches {
            match result {
                Ok(report) => {
                    for diagnostic in report.diagnostics {
                        tracing::warn!(%diagnostic, "mobile background launch diagnostic");
                    }
                    launches_drained = report.unconfirmed_recoveries.is_empty();
                    for recovery in report.unconfirmed_recoveries {
                        tracing::warn!(%recovery, "mobile background launch recovery is unconfirmed");
                    }
                }
                Err(_) => tracing::warn!("mobile background launch drain timed out"),
            }
        }
        if let Some(result) = prewarm {
            match result {
                Ok(diagnostics) => {
                    for diagnostic in diagnostics {
                        tracing::warn!(%diagnostic, "mobile startup prewarm diagnostic");
                    }
                    prewarm_drained = true;
                }
                Err(_) => tracing::warn!("mobile startup prewarm drain timed out"),
            }
        }
        if launches_drained && prewarm_drained {
            return retained;
        }
        tokio::time::sleep(retry).await;
        retry = retry.saturating_mul(2).min(max_retry);
    }
}

async fn cancel_mobile_turn_after_watcher(
    watcher: Option<tokio::task::JoinHandle<()>>,
    active_cancel: Arc<Mutex<Option<Arc<ActiveTurn>>>>,
) {
    // Aborting the watcher is asynchronous. It can still register a turn in
    // its last poll, so join it before taking the final slot snapshot.
    if let Some(watcher) = watcher {
        let _ = watcher.await;
    }
    let active_turn = active_cancel.lock().await.clone();
    if let Some(turn) = active_turn {
        turn.cancel.cancel();
        if tokio::time::timeout(crate::media_handoff::CLEANUP_BUDGET, turn.wait_completed())
            .await
            .is_err()
        {
            turn.abort_task();
        }
    }
}

impl Drop for MobileEngineHandle {
    fn drop(&mut self) {
        let attachment_configured = begin_mobile_attachment_revocation(
            self.inner.media_attachment_handle.take(),
            self.inner.media_attachment_confirmed_callback.take(),
        );
        self.task_notification_watcher.abort();
        let watcher = self.task_notification_watcher_join.take();
        self.turn_tasks.close();
        // Native audio callbacks may need the platform's UI executor. In
        // particular, Swift can release this handle on MainActor while an
        // EndOwner callback is awaiting MainActor; Drop must return before that
        // callback can finish. The process-lifetime automation runtime survives
        // this handle's disposal, so use it for bounded owner cleanup and the
        // remaining graceful shutdown work without joining from a foreign
        // executor or relying on the runtime being dropped here.
        let audio_service = self.inner.mcp_tool_context.audio.clone();
        let audio_recording_handles = self.inner.mcp_tool_context.audio_recording_handles.clone();
        let current_session_id = self
            .inner
            .active_session_uuid
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let active_turn = self
            .active_cancel
            .try_lock()
            .ok()
            .and_then(|active| active.clone());
        if let Some(turn) = active_turn.as_ref() {
            turn.cancel.cancel();
        }
        let active_cancel = self.active_cancel.clone();
        let media_service = self.inner.media_service.clone();
        let media_agent_handoffs = self.inner.media_agent_handoffs.clone();
        let lsp_registry = self.inner.lsp_registry.clone();
        let session_cron = self.session_cron.clone();
        let side_chats = self.side_chats.clone();
        let orchestrator = self.inner.orchestrator.clone();
        orchestrator.close_background_producer_admission();
        orchestrator.cancel_idle_compaction();
        let runtime = self.runtime.take();
        let retained_authorities = (
            self.inner.task_registry.clone(),
            self.inner.mcp_tool_registry.clone(),
            self.inner.session_writer.clone(),
        );
        let turn_tasks = self.turn_tasks.clone();
        let producer_orchestrator = orchestrator.clone();
        // MobileRuntime's fallback handles aborted assembly and Rust-only
        // owners. For an engine, the watcher and turn tracker must drain first.
        let retirement = self.inner.retirement.take();
        let (cancelled_tx, cancelled_rx) = tokio::sync::oneshot::channel();
        mobile_automation_runtime().spawn(async move {
            let (runtime, retained_authorities) = wait_for_mobile_background_producers(
                (runtime, retained_authorities),
                || producer_orchestrator.drain_background_session_launches(),
                || producer_orchestrator.shutdown_startup_responses_websocket_prewarm(),
                std::time::Duration::from_secs(2),
                std::time::Duration::from_secs(1),
                std::time::Duration::from_secs(60),
            )
            .await;
            // The slot can be empty while a turn is still completing. The
            // watcher is tracked too, so it cannot register a queued turn
            // after this barrier observes the closed tracker as empty.
            if tokio::time::timeout(crate::media_handoff::CLEANUP_BUDGET, turn_tasks.wait())
                .await
                .is_err()
            {
                tracing::warn!("mobile turn tasks did not drain within the shutdown budget");
                turn_tasks.wait().await;
            }
            producer_orchestrator.shutdown_background_memory().await;
            producer_orchestrator.shutdown_idle_compaction().await;
            let mut side_chat_retry = std::time::Duration::from_secs(1);
            loop {
                match side_chats.shutdown().await {
                    Ok(()) => break,
                    Err(error) => {
                        tracing::warn!(%error, "mobile side chat teardown is unconfirmed");
                        tokio::time::sleep(side_chat_retry).await;
                        side_chat_retry = side_chat_retry
                            .saturating_mul(2)
                            .min(std::time::Duration::from_secs(60));
                    }
                }
            }
            lsp_registry.shutdown_all().await;
            if let Some(retirement) = retirement {
                retirement.retire().await;
            }
            if let Some(runtime) = runtime {
                runtime.shutdown_background();
            }
            drop(retained_authorities);
        });
        mobile_automation_runtime().spawn(async move {
            cancel_mobile_turn_after_watcher(watcher, active_cancel).await;
            let _ = cancelled_tx.send(());
        });
        mobile_automation_runtime().spawn(async move {
            // Media cleanup must not wait indefinitely for a stuck watcher or
            // turn. The executor and turn authorities remain separately held
            // by the producer barrier above until the tracked tasks stop.
            let _ = tokio::time::timeout(
                crate::media_handoff::CLEANUP_BUDGET + std::time::Duration::from_secs(1),
                cancelled_rx,
            )
            .await;
            if let Some(pending) = media_agent_handoffs.clear_for_session(&current_session_id) {
                if !attachment_configured {
                    if let Some(service) = media_service.as_ref() {
                        crate::media_handoff::stop_media_session(
                            service,
                            &pending.request.session,
                            media_api::MediaOwner::Session {
                                session_id: current_session_id.clone(),
                            },
                        )
                        .await;
                    }
                }
            }
            if !attachment_configured {
                if let Some(service) = media_service.as_ref() {
                    let stopped = crate::media_handoff::stop_media_owner_resources(
                        service,
                        media_api::MediaOwner::Session {
                            session_id: current_session_id.clone(),
                        },
                    )
                    .await;
                    if stopped > 0 {
                        tracing::debug!(
                            session_id = %current_session_id,
                            stopped,
                            "stopped active media resources during mobile engine disposal"
                        );
                    }
                }
            }
            if !attachment_configured {
                if let Some(audio_service) = audio_service {
                    let mut audio_owners = vec![AudioOwner::Session {
                        session_id: current_session_id,
                    }];
                    for owner in audio_recording_handles.lock().await.keys() {
                        if !audio_owners.contains(owner) {
                            audio_owners.push(owner.clone());
                        }
                    }
                    for owner in audio_owners {
                        if let Err(error) =
                            end_mobile_audio_owner(&audio_service, &audio_recording_handles, owner)
                                .await
                        {
                            tracing::warn!(
                                kind = %error.kind,
                                %error,
                                "mobile audio owner teardown failed during engine disposal"
                            );
                        }
                    }
                }
            }
            if let Some(scheduler) = session_cron {
                let _ = scheduler.stop().await;
            }
        });
    }
}

fn begin_mobile_attachment_revocation(
    attachment: Option<media_runtime::MediaAttachmentHandle>,
    confirmed_callback: Option<Arc<dyn Fn() + Send + Sync>>,
) -> bool {
    let Some(attachment) = attachment else {
        return false;
    };
    attachment.begin_revoke();
    mobile_automation_runtime().spawn(async move {
        revoke_mobile_attachment(attachment, confirmed_callback).await;
    });
    true
}

async fn revoke_mobile_attachment(
    attachment: media_runtime::MediaAttachmentHandle,
    confirmed_callback: Option<Arc<dyn Fn() + Send + Sync>>,
) {
    // `Drop` marks the phase Revoking synchronously. The first poll on the
    // process-lifetime executor starts the shared drain before any graceful
    // engine cleanup can block.
    let first = attachment
        .revoke(crate::media_handoff::CLEANUP_BUDGET)
        .await;
    // A wait timeout leaves the drain running in the host-owned attachment
    // map. Give that same flight one more bounded wait for a just-late receipt.
    let outcome = match first {
        media_runtime::MediaAttachmentRevocation::Unknown { .. }
            if attachment.phase() == media_runtime::MediaAttachmentPhase::Revoking =>
        {
            attachment
                .revoke(crate::media_handoff::CLEANUP_BUDGET)
                .await
        }
        outcome => outcome,
    };
    match outcome {
        media_runtime::MediaAttachmentRevocation::Confirmed => {
            if let Some(on_confirmed) = confirmed_callback {
                on_confirmed();
            }
        }
        media_runtime::MediaAttachmentRevocation::Unknown { reason } => {
            tracing::warn!(
                %reason,
                attachment_id = ?attachment.id(),
                "mobile media attachment teardown remains unconfirmed"
            );
            match attachment.phase() {
                media_runtime::MediaAttachmentPhase::Revoked => {
                    // The drain may have crossed its completion boundary just
                    // after the bounded wait expired.
                    if matches!(
                        attachment
                            .revoke(crate::media_handoff::CLEANUP_BUDGET)
                            .await,
                        media_runtime::MediaAttachmentRevocation::Confirmed
                    ) {
                        if let Some(on_confirmed) = confirmed_callback {
                            on_confirmed();
                        }
                    }
                }
                media_runtime::MediaAttachmentPhase::Revoking => {
                    // Keep watching the same flight. Unknown remains retained;
                    // a later Confirmed observation may release its route.
                    let attachment = attachment.clone();
                    mobile_automation_runtime().spawn(async move {
                        if attachment.wait_for_drain_completion().await
                            == media_runtime::MediaAttachmentPhase::Revoked
                            && matches!(
                                attachment
                                    .revoke(crate::media_handoff::CLEANUP_BUDGET)
                                    .await,
                                media_runtime::MediaAttachmentRevocation::Confirmed
                            )
                        {
                            if let Some(on_confirmed) = confirmed_callback {
                                on_confirmed();
                            }
                        }
                    });
                }
                media_runtime::MediaAttachmentPhase::Unknown
                | media_runtime::MediaAttachmentPhase::Active => {}
            }
        }
    }
}

/// Count valid append-only JSONL message records in a transcript prefix. This
/// monotonic raw watermark includes hidden compact-summary and lifecycle
/// records, so replacing a summary cannot be mistaken for an equal visible
/// message snapshot.
fn session_agent_transcript_revision(raw: &[u8]) -> u64 {
    raw.split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .filter_map(|line| std::str::from_utf8(line).ok())
        .filter_map(|line| lingxi_core::types::utf16_json::Utf16JsonProjection::parse(line).ok())
        .filter_map(|projection| session_agent_message_from_projection(&projection).ok())
        .count() as u64
}

fn session_agent_transcript_event(
    requested_session_id: lingxi_core::types::SessionId,
    current_session_id: lingxi_core::types::SessionId,
    agent_id: String,
    messages: Vec<client::protocol::listings::SessionAgentMessageRowDto>,
    next_message_index: u64,
    revision: u64,
) -> Option<ClientEvent> {
    if requested_session_id != current_session_id {
        return None;
    }
    Some(ClientEvent::SessionAgentTranscript {
        session_id: requested_session_id.as_uuid().to_string(),
        agent_id,
        messages,
        next_message_index,
        revision,
    })
}

fn session_agent_message_from_projection(
    row: &lingxi_core::types::utf16_json::Utf16JsonProjection,
) -> Result<lingxi_core::types::ConversationMessage, String> {
    let message = row
        .subprojection("/message")
        .map_err(|error| format!("session-agent transcript message: {error}"))?;
    let raw = message
        .to_json_string()
        .map_err(|error| format!("invalid session-agent message: {error}"))?;
    serde_json::from_str(&raw).map_err(|error| format!("invalid session-agent message: {error}"))
}

#[cfg(test)]
mod session_identity_import_tests {
    use super::session_identity_snapshot_for_path;
    use session::jsonl::{JsonlWriter, SessionMessageIdentitySnapshot};
    use std::sync::Arc;

    #[tokio::test]
    async fn metadata_only_new_session_bootstraps_before_first_message_without_rewriting_bytes() {
        let directory = tempfile::tempdir().unwrap();
        let transcript_path = directory.path().join("session.jsonl");
        let filesystem: Arc<dyn lingxi_core::host::FileSystem> = Arc::new(
            platform_posix_minimal::fs::PosixFileSystem::new(directory.path().to_path_buf()),
        );
        let writer = JsonlWriter::new(transcript_path.clone(), filesystem);
        let anchor = concat!(
            "{\"type\":\"fixed-session-mode\",\"sessionId\":\"11111111-2222-3333-4444-555555555555\",\"sessionMode\":\"code\",\"instructionEpoch\":0}\n",
            "{\"type\":\"custom-title\",\"customTitle\":\"New\",\"sessionId\":\"11111111-2222-3333-4444-555555555555\",\"mobileEmptySession\":1}\n"
        );
        std::fs::write(&transcript_path, anchor).unwrap();

        let imported = session_identity_snapshot_for_path(&writer, &transcript_path)
            .await
            .unwrap();
        assert_eq!(imported, SessionMessageIdentitySnapshot::default());
        assert_eq!(std::fs::read_to_string(&transcript_path).unwrap(), anchor);

        let row = session::jsonl::reader::route_lines(
            r#"{"type":"user","uuid":"first-message","parentUuid":null,"sessionId":"11111111-2222-3333-4444-555555555555","timestamp":"2026-10-04T12:00:00.000Z","cwd":"/home/lingxi/lingxi","version":"test","isSidechain":false,"userType":"external","message":{"role":"user","content":"hello"}}"#,
        )
        .messages_in_order
        .into_iter()
        .next()
        .unwrap();
        writer.append(&row).await.unwrap();
        let after_first_message = session_identity_snapshot_for_path(&writer, &transcript_path)
            .await
            .unwrap();
        assert_eq!(after_first_message.by_uuid["first-message"], 0);
        assert_eq!(after_first_message.next_message_index, 1);
    }

    #[tokio::test]
    async fn resumed_native_transcript_keeps_bytes_and_exposes_original_indices() {
        let directory = tempfile::tempdir().unwrap();
        let transcript_path = directory
            .path()
            .join("11111111-2222-3333-4444-555555555555.jsonl");
        let filesystem: Arc<dyn lingxi_core::host::FileSystem> = Arc::new(
            platform_posix_minimal::fs::PosixFileSystem::new(directory.path().to_path_buf()),
        );
        let writer = JsonlWriter::new(transcript_path.clone(), filesystem);
        let native = concat!(
            "{\"type\":\"fixed-session-mode\",\"sessionId\":\"11111111-2222-3333-4444-555555555555\",\"sessionMode\":\"code\",\"instructionEpoch\":0}\n",
            "{\"type\":\"user\",\"uuid\":\"resume-user\",\"parentUuid\":null,\"sessionId\":\"11111111-2222-3333-4444-555555555555\",\"timestamp\":\"2026-10-04T12:00:00.000Z\",\"cwd\":\"/home/lingxi/lingxi\",\"version\":\"test\",\"isSidechain\":false,\"message\":{\"role\":\"user\",\"content\":\"hello\"}}\n",
            "{\"type\":\"assistant\",\"uuid\":\"resume-assistant\",\"parentUuid\":\"resume-user\",\"sessionId\":\"11111111-2222-3333-4444-555555555555\",\"timestamp\":\"2026-10-04T12:00:01.000Z\",\"cwd\":\"/home/lingxi/lingxi\",\"version\":\"test\",\"isSidechain\":false,\"message\":{\"role\":\"assistant\",\"content\":\"world\"}}\n"
        );
        std::fs::write(&transcript_path, native).unwrap();

        let imported = session_identity_snapshot_for_path(&writer, &transcript_path)
            .await
            .unwrap();

        assert_eq!(std::fs::read_to_string(&transcript_path).unwrap(), native);
        assert_eq!(imported.by_uuid["resume-user"], 0);
        assert_eq!(imported.by_uuid["resume-assistant"], 1);
        assert_eq!(imported.next_message_index, 2);
    }

    #[tokio::test]
    async fn missing_and_empty_paths_do_not_create_identity_sidecars() {
        let directory = tempfile::tempdir().unwrap();
        let transcript_path = directory.path().join("session.jsonl");
        let filesystem: Arc<dyn lingxi_core::host::FileSystem> = Arc::new(
            platform_posix_minimal::fs::PosixFileSystem::new(directory.path().to_path_buf()),
        );
        let writer = JsonlWriter::new(transcript_path.clone(), filesystem);
        let empty = session_identity_snapshot_for_path(&writer, &transcript_path)
            .await
            .unwrap();
        assert_eq!(empty, SessionMessageIdentitySnapshot::default());

        std::fs::write(&transcript_path, "").unwrap();
        let empty = session_identity_snapshot_for_path(&writer, &transcript_path)
            .await
            .unwrap();
        assert_eq!(empty, SessionMessageIdentitySnapshot::default());
        let sidecar = transcript_path.with_file_name(format!(
            "session.jsonl{}",
            branding::SESSION_MESSAGE_IDENTITY_LOG_SUFFIX
        ));
        assert!(!sidecar.exists());
    }
}

#[cfg(test)]
mod session_agent_exact_utf16_tests {
    use super::*;

    #[test]
    fn hidden_exact_tool_context_rows_are_valid_transcript_entries() {
        let mut row = lingxi_core::types::utf16_json::Utf16JsonProjection::parse(
            r#"{
                "message_index":0,
                "uuid":"agent-message-1",
                "message":{
                    "role":"user",
                    "id":"11111111-2222-4333-8444-555555555555",
                    "content":[{"type":"text","text":"ctx�"}],
                    "is_meta":true,
                    "is_compact_summary":false,
                    "is_visible_in_transcript_only":false
                },
                "source_attachment":{"content":["ctx�"]}
            }"#,
        )
        .unwrap();
        let exact_context = [0x0063, 0x0074, 0x0078, 0xd800];
        row.set_string_units("/message/content/0/text", &exact_context)
            .unwrap();
        row.set_string_units("/source_attachment/content/0", &exact_context)
            .unwrap();
        let raw = format!("{}\n", row.to_json_string().unwrap());

        assert!(parse_session_agent_message_rows(raw.as_bytes())
            .unwrap()
            .is_empty());
        assert_eq!(session_agent_transcript_revision(raw.as_bytes()), 1);
    }
}

fn session_agent_id_from_path(path: &std::path::Path) -> Option<String> {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("agent-"))
        .and_then(|id| id.strip_suffix(".jsonl"))
        .and_then(lingxi_core::types::AgentId::parse_prefixed)
        .map(|id| id.to_string())
}

async fn collect_session_agent_transcript_paths(
    root: &std::path::Path,
) -> std::io::Result<Vec<std::path::PathBuf>> {
    let mut dirs = vec![root.to_path_buf()];
    let mut paths = Vec::new();
    while let Some(dir) = dirs.pop() {
        let mut entries = match tokio::fs::read_dir(&dir).await {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        while let Some(entry) = entries.next_entry().await? {
            let path = entry.path();
            let meta = tokio::fs::symlink_metadata(&path).await?;
            let file_type = meta.file_type();
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                dirs.push(path);
                continue;
            }
            if file_type.is_file() && session_agent_id_from_path(&path).is_some() {
                paths.push(path);
            }
        }
    }
    paths.sort();
    Ok(paths)
}

async fn find_session_agent_transcript_path(
    root: &std::path::Path,
    agent_id: &str,
) -> std::io::Result<Option<std::path::PathBuf>> {
    Ok(collect_session_agent_transcript_paths(root)
        .await?
        .into_iter()
        .find(|path| session_agent_id_from_path(path).as_deref() == Some(agent_id)))
}

/// Read both the body and its allocator high-water mark beneath the trusted
/// transcript root. A child symlink or replaced parent cannot escape that root.
async fn read_mobile_agent_transcript(
    root: &std::path::Path,
    path: &std::path::Path,
    fs: &dyn lingxi_core::host::FileSystem,
) -> Result<(Vec<u8>, u64), ClientError> {
    let relative = path.strip_prefix(root).map_err(|_| ClientError::Rejected {
        message: "session-agent transcript is outside the transcript root".into(),
    })?;
    let read = |error| ClientError::Rejected {
        message: format!("read session-agent transcript failed: {error}"),
    };
    let body = fs
        .read_file_rooted_no_follow_window(root, relative, None, None)
        .await
        .map_err(read)?;
    let mut metadata = relative.as_os_str().to_os_string();
    metadata.push(".meta");
    let metadata = fs
        .read_file_rooted_no_follow_window(root, std::path::Path::new(&metadata), None, None)
        .await
        .map_err(read)?;
    if body.truncated || metadata.truncated {
        return Err(ClientError::Rejected {
            message: "session-agent transcript or message index is truncated".into(),
        });
    }
    let metadata: serde_json::Value =
        serde_json::from_str(&metadata.content).map_err(|error| ClientError::Rejected {
            message: format!("parse session-agent message index failed: {error}"),
        })?;
    let next = metadata
        .get("next_message_index")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| ClientError::Rejected {
            message: "session-agent index metadata omitted next_message_index".into(),
        })?;
    Ok((body.content.into_bytes(), next))
}

/// Lower a complete JSONL prefix into the same snapshot DTOs used by the
/// explicit transcript-load command. This is intentionally prefix-scoped: a
/// compact-summary mutation can trigger a replacement snapshot before later
/// visible live rows in the same filesystem read are emitted.
fn lower_session_agent_snapshot(raw: &[u8]) -> Vec<client::protocol::message::MessageDto> {
    client::adapter::lowering::lower_transcript(&parse_session_agent_messages(raw))
}

fn unix_time_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|duration| u64::try_from(duration.as_millis()).ok())
        .unwrap_or(0)
}

/// Read the user-tier global TypeScript LSP policy. Project/local settings are
/// intentionally ignored so repository content cannot promote execution.
fn mobile_typescript_lsp_mode(
    settings_path: &std::path::Path,
) -> Result<lsp::LspActivationMode, String> {
    let raw = match std::fs::read_to_string(settings_path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(lsp::LspActivationMode::Auto);
        }
        Err(error) => return Err(error.to_string()),
    };
    let root: serde_json::Value =
        serde_json::from_str(&raw).map_err(|error| format!("invalid settings JSON: {error}"))?;
    let Some(value) = root
        .get("lsp")
        .and_then(|value| value.get("typescript"))
        .and_then(|value| value.get("mode"))
    else {
        return Ok(lsp::LspActivationMode::Auto);
    };
    let mode = value
        .as_str()
        .and_then(lsp::LspActivationMode::from_wire)
        .ok_or_else(|| "settings lsp.typescript.mode must be auto, off, or on".to_string())?;
    Ok(mode)
}

fn persist_mobile_typescript_lsp_mode(
    settings_path: &std::path::Path,
    mode: lsp::LspActivationMode,
) -> Result<(), String> {
    let mut root = match std::fs::read_to_string(settings_path) {
        Ok(raw) => serde_json::from_str::<serde_json::Value>(&raw)
            .map_err(|error| format!("invalid settings JSON: {error}"))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
        Err(error) => return Err(error.to_string()),
    };
    let object = root
        .as_object_mut()
        .ok_or_else(|| "settings JSON root must be an object".to_string())?;
    let lsp = object.entry("lsp").or_insert_with(|| serde_json::json!({}));
    let lsp = lsp
        .as_object_mut()
        .ok_or_else(|| "settings lsp must be an object".to_string())?;
    let typescript = lsp
        .entry("typescript")
        .or_insert_with(|| serde_json::json!({}));
    let typescript = typescript
        .as_object_mut()
        .ok_or_else(|| "settings lsp.typescript must be an object".to_string())?;
    typescript.insert(
        "mode".to_string(),
        serde_json::Value::String(mode.wire_str().to_string()),
    );
    persist_mobile_settings_root(settings_path, &root)
}

fn persist_mobile_settings_root(
    settings_path: &std::path::Path,
    root: &serde_json::Value,
) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(root)
        .map_err(|error| format!("serialize settings JSON: {error}"))?;
    if let Some(parent) = settings_path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let file_name = settings_path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("invalid settings path {}", settings_path.display()))?;
    static SETTINGS_TEMP_SEQUENCE: std::sync::atomic::AtomicU64 =
        std::sync::atomic::AtomicU64::new(0);
    let sequence = SETTINGS_TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let tmp_path = settings_path.with_file_name(format!(
        ".{file_name}.tmp-{}-{nanos}-{sequence}",
        std::process::id()
    ));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }

    let write_result = (|| -> Result<(), String> {
        let mut file = options.open(&tmp_path).map_err(|error| error.to_string())?;

        {
            use std::io::Write as _;
            file.write_all(&bytes).map_err(|error| error.to_string())?;
        }

        file.sync_all().map_err(|error| error.to_string())?;
        drop(file);
        std::fs::rename(&tmp_path, settings_path).map_err(|error| error.to_string())?;
        Ok(())
    })();
    if let Err(error) = write_result {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(error);
    }
    if let Some(parent) = settings_path.parent() {
        if let Ok(directory) = std::fs::File::open(parent) {
            let _ = directory.sync_all();
        }
    }
    Ok(())
}

fn mobile_settings_write_lock(settings_path: &std::path::Path) -> Arc<Mutex<()>> {
    static LOCKS: std::sync::OnceLock<
        StdMutex<HashMap<std::path::PathBuf, std::sync::Weak<Mutex<()>>>>,
    > = std::sync::OnceLock::new();
    let locks = LOCKS.get_or_init(|| StdMutex::new(HashMap::new()));
    let mut locks = locks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(existing) = locks.get(settings_path).and_then(std::sync::Weak::upgrade) {
        return existing;
    }
    let lock = Arc::new(Mutex::new(()));
    locks.insert(settings_path.to_path_buf(), Arc::downgrade(&lock));
    lock
}

fn live_session_agent_activity(
    message: &lingxi_core::types::ConversationMessage,
) -> Option<ClientTextDto> {
    let summarize_utf8 = |text: &str| {
        let code_units = text.encode_utf16().collect::<Vec<_>>();
        client::adapter::activity::summarize_activity_line(&code_units)
    };
    let summarize_projection = |text: &Utf16JsonProjection| {
        let code_units = text.string_units("")?;
        client::adapter::activity::summarize_activity_line(&code_units)
    };
    match message {
        lingxi_core::types::ConversationMessage::Assistant { content, .. }
        | lingxi_core::types::ConversationMessage::User { content, .. } => {
            content.iter().find_map(|block| match block {
                lingxi_core::types::ContentBlock::Text { text, .. } => summarize_utf8(text),
                lingxi_core::types::ContentBlock::TextJsUtf16 {
                    utf16_code_units, ..
                } => client::adapter::activity::summarize_activity_line(utf16_code_units),
                lingxi_core::types::ContentBlock::ToolUse { name, .. } => summarize_utf8(name),
                lingxi_core::types::ContentBlock::ToolResult { content, .. } => {
                    summarize_projection(content)
                }
                _ => None,
            })
        }
        lingxi_core::types::ConversationMessage::System { content, .. } => {
            summarize_projection(content)
        }
    }
}

#[derive(Clone)]
struct BoundSessionAgentMeta {
    session_id: String,
    name: String,
    agent_type: String,
    model: String,
    model_profile: Option<String>,
    persistent: bool,
}

#[derive(Clone, Default)]
pub(super) struct SessionAgentTranscriptRows {
    rows: Vec<client::protocol::listings::SessionAgentMessageRowDto>,
    next_message_index: u64,
    revision: u64,
}

pub(super) type SessionAgentTranscriptCache = Arc<tokio::sync::Mutex<session_agent_cache::Cache>>;

mod session_agent_cache;

struct MobileSessionAgentObserver {
    event_sink: Arc<dyn client::adapter::ClientEventSink>,
    session_uuid: Arc<std::sync::Mutex<String>>,
    bound_agents: tokio::sync::Mutex<HashMap<String, BoundSessionAgentMeta>>,
    tool_indexes: tokio::sync::Mutex<HashMap<String, client::adapter::turn::ToolUseIndex>>,
    message_indexes: tokio::sync::Mutex<HashMap<String, u64>>,
    transcript_revisions: tokio::sync::Mutex<HashMap<String, u64>>,
    transcript_cache: SessionAgentTranscriptCache,
    session_writer: Option<Arc<session::jsonl::JsonlWriter>>,
    transcript_root: Option<std::path::PathBuf>,
}

impl MobileSessionAgentObserver {
    fn new(
        event_sink: Arc<dyn client::adapter::ClientEventSink>,
        session_uuid: Arc<std::sync::Mutex<String>>,
    ) -> Self {
        Self {
            event_sink,
            session_uuid,
            bound_agents: tokio::sync::Mutex::new(HashMap::new()),
            tool_indexes: tokio::sync::Mutex::new(HashMap::new()),
            message_indexes: tokio::sync::Mutex::new(HashMap::new()),
            transcript_revisions: tokio::sync::Mutex::new(HashMap::new()),
            transcript_cache: Arc::new(tokio::sync::Mutex::new(Default::default())),
            session_writer: None,
            transcript_root: None,
        }
    }

    fn with_transcript_storage(
        mut self,
        writer: Arc<session::jsonl::JsonlWriter>,
        root: std::path::PathBuf,
    ) -> Self {
        self.session_writer = Some(writer);
        self.transcript_root = Some(root);
        self
    }

    async fn next_transcript_revision(&self, agent_id: &str) -> u64 {
        let mut revisions = self.transcript_revisions.lock().await;
        let revision = revisions.entry(agent_id.to_owned()).or_default();
        *revision = revision.saturating_add(1);
        *revision
    }

    async fn finish_transcript(&self, bound: &BoundSessionAgentMeta, agent_id: &str) {
        let key = (bound.session_id.clone(), agent_id.to_owned());
        let _capture = session_agent_cache::lock_capture(&self.transcript_cache, &key).await;
        let durable = async {
            let writer = self.session_writer.as_ref()?;
            let root = self.transcript_root.as_ref()?;
            let session = lingxi_core::types::SessionId::parse_prefixed(&bound.session_id)?;
            let source = writer.session_target_path(session)?;
            let dir = source.with_extension("").join("subagents");
            let path = find_session_agent_transcript_path(&dir, agent_id)
                .await
                .ok()??;
            let (raw, next) =
                read_mobile_agent_transcript(root, &path, writer.filesystem_handle().as_ref())
                    .await
                    .ok()?;
            let rows = parse_session_agent_message_rows(&raw).ok()?;
            Some(
                self.transcript_cache
                    .lock()
                    .await
                    .covered_by(&key, &rows, next),
            )
        }
        .await
        .unwrap_or(false);
        self.transcript_cache.lock().await.finish(&key, durable);
    }

    fn allocated_session_id(&self) -> String {
        if let Some(session_id) = agent::workflow_transcript_subdir_override()
            .and_then(|path| path.ancestors().nth(3).map(std::path::Path::to_path_buf))
            .and_then(|path| path.file_name().map(|name| name.to_owned()))
            .and_then(|name| name.to_str().map(str::to_string))
        {
            return session_id;
        }
        self.session_uuid
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    async fn clear_agent_state(&self, agent_id: &str) {
        self.bound_agents.lock().await.remove(agent_id);
        self.tool_indexes.lock().await.remove(agent_id);
        self.message_indexes.lock().await.remove(agent_id);
        self.transcript_revisions.lock().await.remove(agent_id);
    }
}

#[async_trait::async_trait]
impl lingxi_core::host::subagent_spawn::SubagentSpawnObserver for MobileSessionAgentObserver {
    async fn on_event(&self, event: lingxi_core::host::subagent_spawn::SubagentObservation) {
        match event {
            lingxi_core::host::subagent_spawn::SubagentObservation::Allocated {
                agent_id,
                agent_type,
                name,
                model,
                model_profile,
                persistent,
                initial_message_index,
                origin_session_id,
            } => {
                let session_id = origin_session_id
                    .map(|session| session.as_uuid().to_string())
                    .unwrap_or_else(|| self.allocated_session_id());
                let name = name.unwrap_or_else(|| agent_type.clone());
                self.bound_agents.lock().await.insert(
                    agent_id.to_string(),
                    BoundSessionAgentMeta {
                        session_id: session_id.clone(),
                        name: name.clone(),
                        agent_type: agent_type.clone(),
                        model: model.clone(),
                        model_profile: model_profile.clone(),
                        persistent,
                    },
                );
                self.message_indexes
                    .lock()
                    .await
                    .insert(agent_id.to_string(), initial_message_index);
                {
                    let _capture = session_agent_cache::lock_capture(
                        &self.transcript_cache,
                        &(session_id.clone(), agent_id.to_string()),
                    )
                    .await;
                    let mut cache = self.transcript_cache.lock().await;
                    cache.activate(
                        (session_id.clone(), agent_id.to_string()),
                        initial_message_index,
                    );
                }
                self.event_sink
                    .emit(ClientEvent::SessionAgentUpdated {
                        session_id,
                        agent: SessionAgentSummaryDto {
                            report_delivery: None,
                            agent_id: agent_id.to_string(),
                            name: name.into(),
                            agent_type,
                            model: Some(model),
                            model_profile,
                            status: "running".to_string(),
                            latest_activity: None,
                            updated_at_ms: Some(unix_time_ms()),
                        },
                    })
                    .await;
            }
            lingxi_core::host::subagent_spawn::SubagentObservation::MessageRow {
                agent_id,
                message,
                message_index,
            } => {
                let agent_key = agent_id.to_string();
                let mut indexes = self.message_indexes.lock().await;
                let next = indexes.entry(agent_key).or_default();
                *next = (*next).max(message_index);
                drop(indexes);
                Box::pin(self.on_event(
                    lingxi_core::host::subagent_spawn::SubagentObservation::Message {
                        agent_id,
                        message,
                    },
                ))
                .await;
            }
            lingxi_core::host::subagent_spawn::SubagentObservation::Message {
                agent_id,
                message,
            } => {
                let parked = matches!(
                    &message,
                    lingxi_core::types::ConversationMessage::System { subtype: Some(subtype), .. } if subtype == "agent_idle"
                );
                let hidden_wake = matches!(
                    &message,
                    lingxi_core::types::ConversationMessage::User { is_meta: true, .. }
                );
                if parked || hidden_wake {
                    let agent_key = agent_id.to_string();
                    let Some(bound) = self.bound_agents.lock().await.get(&agent_key).cloned()
                    else {
                        return;
                    };
                    if parked {
                        self.finish_transcript(&bound, &agent_key).await;
                    } else {
                        let next = self
                            .message_indexes
                            .lock()
                            .await
                            .get(&agent_key)
                            .copied()
                            .unwrap_or(0);
                        let _capture = session_agent_cache::lock_capture(
                            &self.transcript_cache,
                            &(bound.session_id.clone(), agent_key.clone()),
                        )
                        .await;
                        self.transcript_cache
                            .lock()
                            .await
                            .activate((bound.session_id.clone(), agent_key.clone()), next);
                    }
                    // Foreground agents park between turns and can wake again,
                    // including agents that were allocated as nonpersistent.
                    // Keep their binding and visible-message indexes intact.
                    self.event_sink
                        .emit(ClientEvent::SessionAgentUpdated {
                            session_id: bound.session_id,
                            agent: SessionAgentSummaryDto {
                                report_delivery: None,
                                agent_id: agent_key,
                                name: bound.name.into(),
                                agent_type: bound.agent_type,
                                model: Some(bound.model),
                                model_profile: bound.model_profile,
                                status: if parked { "completed" } else { "running" }.to_string(),
                                latest_activity: None,
                                updated_at_ms: Some(unix_time_ms()),
                            },
                        })
                        .await;
                    return;
                }

                if !session_agent_conversation_is_visible(&message) {
                    return;
                }
                let agent_key = agent_id.to_string();
                let Some(bound) = self.bound_agents.lock().await.get(&agent_key).cloned() else {
                    return;
                };
                let dto = {
                    let mut indexes = self.tool_indexes.lock().await;
                    let index = indexes.entry(agent_key.clone()).or_default();
                    client::adapter::lowering::lower_conversation_message_with(&message, index)
                };
                let message_index = {
                    let mut indexes = self.message_indexes.lock().await;
                    let next = indexes.entry(agent_key.clone()).or_default();
                    let current = *next;
                    *next = next.saturating_add(1);
                    current
                };
                let row = client::protocol::listings::SessionAgentMessageRowDto {
                    message_index,
                    message_uuid: message.id().as_uuid().to_string(),
                    message: dto,
                    api_error_json: None,
                };
                let revision = self.next_transcript_revision(&agent_key).await;
                {
                    let _capture = session_agent_cache::lock_capture(
                        &self.transcript_cache,
                        &(bound.session_id.clone(), agent_key.clone()),
                    )
                    .await;
                    let mut cache = self.transcript_cache.lock().await;
                    cache.record(
                        (bound.session_id.clone(), agent_key.clone()),
                        &row,
                        revision,
                    );
                }
                self.event_sink
                    .emit(ClientEvent::SessionAgentMessage {
                        session_id: bound.session_id.clone(),
                        agent_id: agent_key.clone(),
                        row,
                    })
                    .await;
                self.event_sink
                    .emit(ClientEvent::SessionAgentUpdated {
                        session_id: bound.session_id,
                        agent: SessionAgentSummaryDto {
                            report_delivery: None,
                            agent_id: agent_key.clone(),
                            name: bound.name.into(),
                            agent_type: bound.agent_type,
                            model: Some(bound.model),
                            model_profile: bound.model_profile,
                            status: "running".to_string(),
                            latest_activity: live_session_agent_activity(&message),
                            updated_at_ms: Some(unix_time_ms()),
                        },
                    })
                    .await;
            }
            lingxi_core::host::subagent_spawn::SubagentObservation::ServerFallbackTombstone {
                agent_id,
                message,
                display_only,
            } => {
                let agent_key = agent_id.to_string();
                let Some(bound) = self.bound_agents.lock().await.get(&agent_key).cloned() else {
                    return;
                };
                let revision = self.next_transcript_revision(&agent_key).await;
                {
                    let _capture = session_agent_cache::lock_capture(
                        &self.transcript_cache,
                        &(bound.session_id.clone(), agent_key.clone()),
                    )
                    .await;
                    let mut cache = self.transcript_cache.lock().await;
                    cache.tombstone(
                        &(bound.session_id.clone(), agent_key.clone()),
                        &message.uuid.as_uuid().to_string(),
                        revision,
                    );
                }
                self.event_sink
                    .emit(ClientEvent::SessionAgentTombstone {
                        session_id: bound.session_id,
                        agent_id: agent_key,
                        message_uuid: message.uuid.as_uuid().to_string(),
                        display_only,
                    })
                    .await;
            }
            lingxi_core::host::subagent_spawn::SubagentObservation::ServerFallbackApiErrorRow {
                agent_id,
                row,
                message_index,
            } => {
                let agent_key = agent_id.to_string();
                let Some(bound) = self.bound_agents.lock().await.get(&agent_key).cloned() else {
                    return;
                };
                let message = row.query_message();
                let dto = {
                    let mut indexes = self.tool_indexes.lock().await;
                    let index = indexes.entry(agent_key.clone()).or_default();
                    client::adapter::lowering::lower_conversation_message_with(&message, index)
                };
                let message_index = {
                    let mut indexes = self.message_indexes.lock().await;
                    let next = indexes.entry(agent_key.clone()).or_default();
                    *next = (*next).max(message_index.saturating_add(1));
                    message_index
                };
                let row_dto = client::protocol::listings::SessionAgentMessageRowDto {
                    message_index,
                    message_uuid: row.uuid.as_uuid().to_string(),
                    message: dto,
                    api_error_json: Some(
                        serde_json::to_string(&row).expect("fallback API-error row serializes"),
                    ),
                };
                let revision = self.next_transcript_revision(&agent_key).await;
                {
                    let _capture = session_agent_cache::lock_capture(
                        &self.transcript_cache,
                        &(bound.session_id.clone(), agent_key.clone()),
                    )
                    .await;
                    let mut cache = self.transcript_cache.lock().await;
                    cache.record(
                        (bound.session_id.clone(), agent_key.clone()),
                        &row_dto,
                        revision,
                    );
                }
                self.event_sink
                    .emit(ClientEvent::SessionAgentMessage {
                        session_id: bound.session_id,
                        agent_id: agent_key,
                        row: row_dto,
                    })
                    .await;
            }
            lingxi_core::host::subagent_spawn::SubagentObservation::Completed {
                agent_id,
                handback,
                ..
            } => {
                let agent_key = agent_id.to_string();
                let Some(bound) = self.bound_agents.lock().await.get(&agent_key).cloned() else {
                    return;
                };
                let terminal = !bound.persistent;
                self.finish_transcript(&bound, &agent_key).await;
                self.event_sink
                    .emit(ClientEvent::SessionAgentUpdated {
                        session_id: bound.session_id,
                        agent: SessionAgentSummaryDto {
                            report_delivery: handback
                                .as_ref()
                                .and_then(|state| state.delivery_status().map(str::to_owned)),
                            agent_id: agent_key.clone(),
                            name: bound.name.into(),
                            agent_type: bound.agent_type,
                            model: Some(bound.model),
                            model_profile: bound.model_profile,
                            // `completed` either way: claude-code labels a
                            // finished background agent `(done)` whether or not
                            // it can still be resumed, and reserves `idle` for
                            // the footer group and for teammates. Resumability
                            // stays in `terminal` below, which decides whether
                            // the agent's state is cleared.
                            status: "completed".to_string(),
                            latest_activity: None,
                            updated_at_ms: Some(unix_time_ms()),
                        },
                    })
                    .await;
                if terminal {
                    self.clear_agent_state(&agent_key).await;
                }
            }
            lingxi_core::host::subagent_spawn::SubagentObservation::Failed { agent_id, error } => {
                let agent_key = agent_id.to_string();
                let Some(bound) = self.bound_agents.lock().await.get(&agent_key).cloned() else {
                    return;
                };
                self.finish_transcript(&bound, &agent_key).await;
                self.event_sink
                    .emit(ClientEvent::SessionAgentUpdated {
                        session_id: bound.session_id,
                        agent: SessionAgentSummaryDto {
                            report_delivery: None,
                            agent_id: agent_key.clone(),
                            name: bound.name.into(),
                            agent_type: bound.agent_type,
                            model: Some(bound.model),
                            model_profile: bound.model_profile,
                            status: "failed".to_string(),
                            latest_activity: {
                                let code_units = error.encode_utf16().collect::<Vec<_>>();
                                client::adapter::activity::summarize_activity_line(&code_units)
                            },
                            updated_at_ms: Some(unix_time_ms()),
                        },
                    })
                    .await;
                self.clear_agent_state(&agent_key).await;
            }
            lingxi_core::host::subagent_spawn::SubagentObservation::Killed { agent_id } => {
                let agent_key = agent_id.to_string();
                let Some(bound) = self.bound_agents.lock().await.get(&agent_key).cloned() else {
                    return;
                };
                self.finish_transcript(&bound, &agent_key).await;
                self.event_sink
                    .emit(ClientEvent::SessionAgentUpdated {
                        session_id: bound.session_id,
                        agent: SessionAgentSummaryDto {
                            report_delivery: None,
                            agent_id: agent_key.clone(),
                            name: bound.name.into(),
                            agent_type: bound.agent_type,
                            model: Some(bound.model),
                            model_profile: bound.model_profile,
                            status: "killed".to_string(),
                            latest_activity: None,
                            updated_at_ms: Some(unix_time_ms()),
                        },
                    })
                    .await;
                self.clear_agent_state(&agent_key).await;
            }
            lingxi_core::host::subagent_spawn::SubagentObservation::Progress { .. } => {}
            lingxi_core::host::subagent_spawn::SubagentObservation::Retry { .. } => {}
        }
    }
}

fn parse_session_agent_messages(raw: &[u8]) -> Vec<lingxi_core::types::ConversationMessage> {
    let mut messages = Vec::new();
    for line in raw.split(|byte| *byte == b'\n') {
        if line.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(line) else {
            continue;
        };
        let Some(message) = value.get("message") else {
            continue;
        };
        let Ok(conversation) =
            serde_json::from_value::<lingxi_core::types::ConversationMessage>(message.clone())
        else {
            continue;
        };
        if matches!(
            &conversation,
            lingxi_core::types::ConversationMessage::System {
                subtype: Some(subtype),
                ..
            } if subtype.starts_with("agent_")
        ) {
            continue;
        }
        if !session_agent_conversation_is_visible(&conversation) {
            continue;
        }
        messages.push(conversation);
    }
    messages
}

#[async_trait]
impl cron::scheduler::SessionCronDelivery for MobileWakeupDelivery {
    async fn clear_queued(&self) {
        let ids: Vec<_> = self
            .queue
            .snapshot()
            .await
            .into_iter()
            .filter(|command| {
                command.source == msgqueue::QueueSource::Cron
                    && command.uuid.starts_with("cron-fire-")
            })
            .map(|command| command.uuid)
            .collect();
        self.queue.remove(&ids, "session changed").await;
    }
    async fn is_loading(&self) -> bool {
        self.queue.has_active_turn().await
    }

    async fn enqueue(&self, fire: cron::scheduler::SessionCronFire) -> Result<(), String> {
        if fire.cron.is_empty() {
            self.queue
                .enqueue(msgqueue::QueuedCommand {
                    scheduled_task_id: None,
                    scheduled_fire_id: None,
                    uuid: format!("cron-fire-{}", fire.id),
                    content: msgqueue::QueuedCommandContent::UserInput { text: fire.prompt },
                    priority: msgqueue::QueuePriority::Later,
                    queued_at: std::time::SystemTime::now(),
                    source: msgqueue::QueueSource::Cron,
                    agent_id: None,
                    skip_slash_commands: true,
                    is_meta: true,
                })
                .await;
            return Ok(());
        }
        let task = tool_cron::WakeupTask::scheduled(&fire);
        let id = task.command_id();
        tool_cron::WakeupDelivery::deliver(self, &id, fire.prompt, String::new(), task).await;
        Ok(())
    }
}

/// Default `ListSessions` row cap when the command omits an explicit `limit`
/// (SESSIONS/HISTORY). Mirrors the CLI `/resume` default (`apps/cli/src/run.rs`
/// passes `5`).
const DEFAULT_SESSION_LIST_LIMIT: usize = 5;

/// Connection-scoped ownership record for one streamed turn.
struct ActiveTurn {
    /// Optional client correlator supplied by `SendPrompt`. `Cancel(Some(id))`
    /// may only affect the owner carrying the same id; Android's legacy
    /// `Cancel(None)` intentionally targets whichever turn is current.
    turn_id: Option<u64>,
    /// Stable session captured when the owner slot was reserved.
    session_id: String,
    permission_owner_id: Option<u64>,
    cancel: CancellationToken,
    explicit_cancel: AtomicBool,
    foreign_abandoned: CancellationToken,
    /// Orders only initial lifecycle publication against this owner's cancel.
    initial_event_gate: Mutex<()>,
    /// Only this executor's admitted, unacknowledged mid-turn batches. Durable
    /// Running metadata from an earlier executor cannot establish ownership.
    mid_turn_batches: StdMutex<HashMap<u64, Vec<u64>>>,
    task: StdMutex<Option<MobileTurnTask>>,
    completed: AtomicBool,
    /// Set before asking the orchestrator to unwind for a platform pause.
    /// Unlike an explicit cancel, a quiesced turn must not surface the
    /// orchestrator's `Cancelled` outcome or any late live payloads.
    quiescing: AtomicBool,
    /// Set before the terminal event is forwarded to the foreign listener.
    /// Any subsequent live-turn event is stale and must be discarded.
    terminal_emitted: AtomicBool,
    /// Ordinary terminal event held until a requested media continuation has
    /// either started or been rejected by the current turn owner.
    deferred_terminal: StdMutex<Option<ClientEvent>>,
    completion: Notify,
}

struct MobileTurnTask {
    join: Option<tokio::task::JoinHandle<()>>,
    abort: tokio::task::AbortHandle,
}

async fn clear_mobile_turn_slot(
    slot: &Mutex<Option<Arc<ActiveTurn>>>,
    queue: &msgqueue::MessageQueueManager,
    turn: &Arc<ActiveTurn>,
) {
    let mut active = slot.lock().await;
    if active
        .as_ref()
        .is_some_and(|owner| Arc::ptr_eq(owner, turn))
    {
        // Do not expose an empty owner slot before retiring its queue token:
        // otherwise this clear can erase a successor's registration.
        queue.clear_active_turn().await;
        *active = None;
    }
}

async fn emit_mobile_initial_event(
    events: &Arc<dyn client::adapter::ClientEventSink>,
    turn: &Arc<ActiveTurn>,
    event: ClientEvent,
) -> bool {
    tokio::select! {
        biased;
        _ = turn.cancel.cancelled() => false,
        _ = events.emit(event) => true,
    }
}

fn deliver_mobile_terminal(
    runtime: &tokio::runtime::Handle,
    events: Arc<dyn client::adapter::ClientEventSink>,
    snapshot: client::protocol::events::TurnRecoverySnapshotDto,
) {
    std::mem::drop(spawn_mobile_terminal_delivery(runtime, events, snapshot));
}

fn spawn_mobile_terminal_delivery(
    runtime: &tokio::runtime::Handle,
    events: Arc<dyn client::adapter::ClientEventSink>,
    snapshot: client::protocol::events::TurnRecoverySnapshotDto,
) -> tokio::task::JoinHandle<()> {
    runtime.spawn(async move {
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            events.emit(ClientEvent::TurnRecoveryState { snapshot }),
        )
        .await;
    })
}

struct MobileWakeupDelivery {
    transition: Arc<Mutex<()>>,
    queue: Arc<msgqueue::MessageQueueManager>,
    orchestrator: std::sync::Weak<ConversationOrchestrator>,
    events: Arc<dyn client::adapter::ClientEventSink>,
    state: Arc<tool_cron::LoopRuntime>,
}

#[async_trait]
impl tool_cron::WakeupDelivery for MobileWakeupDelivery {
    async fn deliver(
        &self,

        command_id: &str,
        prompt: Utf16JsonProjection,
        _reason: String,
        task: tool_cron::WakeupTask,
    ) {
        let _transition = loop {
            let guard = self.transition.lock().await;
            if !self.queue.has_active_turn().await {
                break guard;
            }
            drop(guard);
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        };
        let Some(orchestrator) = self.orchestrator.upgrade() else {
            return;
        };
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_millis() as u64);
        let streak = task
            .task_kind_loop
            .then(|| self.state.noop_streak())
            .flatten();
        let (message, companion) = task.lines(now_ms, streak);
        let since_ms = streak.map_or(0, |(_, since)| {
            since
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |duration| duration.as_millis() as u64)
        });
        let count = streak.map_or(0, |(count, _)| count);
        if let Err(error) = orchestrator
            .append_scheduled_loop_wakeup(
                message.clone(),
                companion.clone(),
                count,
                since_ms,
                orchestrator::ScheduledLoopFire {
                    fire_id: task.fire_id,
                    task_id: task.task_id.clone(),
                    cron: task.cron.clone(),
                    prompt: task.display_prompt.clone(),
                    task_kind_loop: task.task_kind_loop,
                },
            )
            .await
        {
            tracing::warn!(%error, "mobile: could not persist /loop wakeup boundary");
        }
        self.events
            .emit(if task.task_kind_loop {
                ClientEvent::LoopWakeup {
                    message,
                    companion,
                    streak: count,
                    since_ms,
                }
            } else {
                ClientEvent::ScheduledTaskFire { message }
            })
            .await;
        self.queue
            .enqueue(msgqueue::QueuedCommand {
                scheduled_task_id: Some(task.task_id.clone()),
                scheduled_fire_id: Some(task.fire_id.as_uuid().to_string()),
                uuid: command_id.into(),
                content: msgqueue::QueuedCommandContent::UserInput { text: prompt },
                priority: msgqueue::QueuePriority::Later,
                queued_at: std::time::SystemTime::now(),
                source: msgqueue::QueueSource::Cron,
                agent_id: None,
                skip_slash_commands: true,
                is_meta: true,
            })
            .await;
    }

    async fn cancel_queued(&self) -> Vec<Utf16JsonProjection> {
        let commands = self
            .queue
            .get_by_max_priority(msgqueue::QueuePriority::Later, |command| {
                command.source == msgqueue::QueueSource::Cron
                    && command.uuid.starts_with("loop-wakeup-")
                    && command.is_main_thread()
            })
            .await;
        let ids = commands
            .iter()
            .map(|command| command.uuid.clone())
            .collect::<Vec<_>>();
        self.queue.remove(&ids, "dynamic loop cancelled").await;
        commands
            .iter()
            .filter_map(|command| command.text_projection().cloned())
            .collect()
    }
}

async fn settle_mobile_loop_turn(
    orchestrator: &ConversationOrchestrator,
    scheduler: &Arc<dyn tool_cron::WakeupScheduler>,
    cancel: &CancellationToken,
    reason: &orchestrator::prompt::mid_turn_input::CancelReasonFlag,
    human: bool,
) {
    let Some(state) = scheduler.loop_runtime() else {
        return;
    };
    let span = orchestrator.turn_span().snapshot();
    let user_aborted = cancel.is_cancelled()
        && reason.get() == orchestrator::prompt::mid_turn_input::CancelReason::UserInterrupt;
    if span.compactions > 0 {
        state.veto_tick(tool_cron::LoopFoldVeto::BlockingSystemInSpan);
        state.reset_autonomous_loop_delivered();
    }
    if user_aborted || span.aborts > 0 {
        state.veto_tick(tool_cron::LoopFoldVeto::ToolAbort);
    }
    if span.denials > 0 {
        state.veto_tick(tool_cron::LoopFoldVeto::ToolDenial);
    }
    if cancel.is_cancelled() && !user_aborted {
        state.veto_tick(tool_cron::LoopFoldVeto::QueuedCommand);
    }
    if state.in_flight_prompt().is_none()
        && (human || span.compactions > 0 || span.denials > 0 || span.aborts > 0)
    {
        state.invalidate_noop_streak();
    }
    tool_cron::settle_loop_tick(
        &state,
        tool_cron::LoopSpanCounts {
            tool_uses: span.tool_uses,
            span_len: span.messages,
        },
    );
    if user_aborted {
        tool_cron::cancel_dynamic_loop_on_user_abort(scheduler).await;
    } else {
        tool_cron::maybe_arm_keepalive_with_runtime(scheduler, &state).await;
    }
}

pub(super) async fn ensure_mobile_session_identity(
    session_writer: &session::jsonl::writer::JsonlWriter,
    session_id: &str,
) -> Result<(), ClientError> {
    let session = lingxi_core::types::SessionId::parse_prefixed(session_id).ok_or_else(|| {
        ClientError::Internal {
            message: "session transcript identity import failed: invalid session UUID".into(),
        }
    })?;
    let transcript_path = session_writer.active_path();
    // A directory change records an alias without moving the admitted source.
    // Its durable writer target, rather than the live cwd, owns the transcript.
    if session_writer.session_target_path(session).as_ref() != Some(&transcript_path)
        || transcript_path
            .file_stem()
            .and_then(|name| name.to_str())
            .and_then(|name| uuid::Uuid::parse_str(name).ok())
            != Some(session.as_uuid())
    {
        return Err(ClientError::Internal {
            message: format!(
                "session transcript identity import failed: writer is not active for reserved session {session_id}"
            ),
        });
    }
    match tokio::fs::symlink_metadata(&transcript_path).await {
        Ok(metadata) if metadata.file_type().is_file() => {}
        Ok(_) => {
            return Err(ClientError::Internal {
                message: format!(
                    "session transcript identity import failed: transcript is not a regular file: {}",
                    transcript_path.display()
                ),
            });
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(ClientError::Internal {
                message: format!(
                    "session transcript identity import failed: could not inspect transcript {}: {error}",
                    transcript_path.display()
                ),
            });
        }
    }
    let Some(filename) = transcript_path.file_name() else {
        return Err(ClientError::Internal {
            message: "session transcript identity import failed: transcript has no filename".into(),
        });
    };
    let mut identity_filename = filename.to_os_string();
    identity_filename.push(branding::SESSION_MESSAGE_IDENTITY_LOG_SUFFIX);
    let identity_path = transcript_path.with_file_name(identity_filename);
    match tokio::fs::symlink_metadata(&identity_path).await {
        Ok(metadata) if metadata.file_type().is_file() => Ok(()),
        Ok(_) => Err(ClientError::Internal {
            message: format!(
                "session transcript identity import failed: identity sidecar is not a regular file: {}",
                identity_path.display()
            ),
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            session_identity_snapshot_for_path(session_writer, &transcript_path)
                .await
                .map(|_| ())
                .map_err(|error| ClientError::Internal {
                    message: format!("session transcript identity import failed: {error}"),
                })
        }
        Err(error) => Err(ClientError::Internal {
            message: format!(
                "session transcript identity import failed: could not inspect identity sidecar {}: {error}",
                identity_path.display()
            ),
        }),
    }
}

struct MobileMsgQueueInput {
    queue: Arc<msgqueue::MessageQueueManager>,
    loop_state: Arc<tool_cron::LoopRuntime>,
    durable_turns: Arc<DurableTurnStore>,
    active_session_uuid: Arc<std::sync::Mutex<String>>,
    active_turn: Option<Arc<Mutex<Option<Arc<ActiveTurn>>>>>,
}

#[async_trait]
impl orchestrator::prompt::mid_turn_input::MidTurnInputSource for MobileMsgQueueInput {
    fn supports_goal_proposals(&self) -> bool {
        true
    }
    async fn enqueue_goal_proposal(
        &self,
        id: String,
        body: Utf16JsonProjection,
        origin: lingxi_core::session::GoalOrigin,
        cancel: CancellationToken,
    ) -> Result<(), String> {
        self.queue
            .enqueue_goal_proposal(id, body, origin, cancel)
            .await;
        Ok(())
    }
    async fn has_queued_manual_goal(&self) -> bool {
        self.queue.has_queued_manual_goal().await
    }

    fn supports_goal_retries(&self) -> bool {
        true
    }
    async fn has_queued_goal_work(&self) -> bool {
        self.queue.has_main_thread_commands().await
    }
    async fn enqueue_goal_retry(
        &self,
        id: String,
        body: Utf16JsonProjection,
        cancel: CancellationToken,
    ) {
        self.queue.enqueue_goal_retry(id, body, cancel).await;
    }

    async fn take_mid_turn_input(&self) -> Option<Utf16JsonProjection> {
        let commands = self
            .queue
            .take_mid_turn_commands_until(|command| !is_mobile_dispatch_command(&command.uuid))
            .await?;
        let prompt = msgqueue::join_prompt_values(&commands).map(|(text, _)| text);
        if prompt.is_some() {
            self.loop_state
                .veto_tick(tool_cron::LoopFoldVeto::ForeignUserInput);
        }
        prompt
    }

    async fn take_mid_turn_batch(
        &self,
    ) -> Result<Option<Vec<orchestrator::prompt::mid_turn_input::MidTurnInput>>, String> {
        use orchestrator::prompt::mid_turn_input::{MidTurnInput, PendingMidTurnPromptIdentity};

        let session_id = self
            .active_session_uuid
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let mobile_prefix = loop {
            let Some(commands) = self
                .queue
                .peek_mid_turn_commands_until(|command| {
                    command
                        .uuid
                        .starts_with(&format!("mobile-prompt:{session_id}:"))
                })
                .await
            else {
                break None;
            };
            let Some(first_command) = commands.first() else {
                break None;
            };
            let owner_id = parse_mobile_prompt_command(&first_command.uuid, &session_id)
                .ok_or_else(|| "mobile prompt dispatch identity is malformed".to_string())?;
            let owner = match self.durable_turns.load(&session_id, owner_id) {
                Ok(owner) => owner,
                Err(DurableTurnStoreError::NotFound { .. })
                | Err(DurableTurnStoreError::Terminal { .. }) => {
                    self.queue
                        .consume(
                            std::slice::from_ref(&first_command.uuid),
                            "remove stale durable mobile prompt dispatch",
                        )
                        .await;
                    continue;
                }
                Err(error) => return Err(error.to_string()),
            };
            let is_dispatch_pending = self
                .durable_turns
                .scan_pending(&session_id)
                .map_err(|error| error.to_string())?
                .iter()
                .any(|checkpoint| checkpoint.turn_id == owner_id);
            if is_dispatch_pending
                && owner.state.is_none()
                && matches!(
                    owner.queue_delivery,
                    QueueDeliveryState::Pending
                        | QueueDeliveryState::CoalescedPending
                        | QueueDeliveryState::CoalescedClaimed
                )
            {
                break Some((commands, owner));
            }
            let stale_ids = owner
                .coalesced_batch
                .as_ref()
                .map(|batch| batch.member_turn_ids.clone())
                .unwrap_or_else(|| vec![owner_id]);
            let command_ids = stale_ids
                .iter()
                .map(|turn_id| mobile_prompt_command_uuid(&session_id, *turn_id))
                .collect::<Vec<_>>();
            self.queue
                .consume(&command_ids, "remove acknowledged mobile prompt dispatch")
                .await;
        };
        if let Some((mobile_commands, owner)) = mobile_prefix {
            // This mid-turn source only knows how to inject normal user text.
            // Leave Bash at the head of the durable dispatch queue for the
            // between-turn direct executor; returning it here would silently
            // turn a side-effecting command back into model prompt text.
            if owner.prompt_mode == Some(PromptModeDto::Bash) {
                return Ok(None);
            }
            // An already persisted batch is an append-once boundary. A later
            // arrival remains queued for the next drain pass.
            let member_turn_ids = if let Some(batch) = owner.coalesced_batch.as_ref() {
                batch.member_turn_ids.clone()
            } else {
                // Bash is a direct side-effecting command, not ordinary prompt
                // text. It is always its own claim boundary. Normal prompts
                // coalesce only across the contiguous Normal prefix; a later
                // Bash or other mode remains at the front of the next drain.
                let mut member_turn_ids = Vec::new();
                for command in &mobile_commands {
                    let turn_id = parse_mobile_prompt_command(&command.uuid, &session_id)
                        .ok_or_else(|| {
                            "mobile prompt dispatch identity is malformed".to_string()
                        })?;
                    let checkpoint = match self.durable_turns.load(&session_id, turn_id) {
                        Ok(checkpoint) => checkpoint,
                        Err(DurableTurnStoreError::NotFound { .. })
                        | Err(DurableTurnStoreError::Terminal { .. }) => break,
                        Err(error) => return Err(error.to_string()),
                    };
                    let is_bash = checkpoint.prompt_mode == Some(PromptModeDto::Bash);
                    if is_bash {
                        break;
                    }
                    member_turn_ids.push(turn_id);
                }
                member_turn_ids
            };
            let active_turn = if let Some(active) = &self.active_turn {
                active
                    .lock()
                    .await
                    .clone()
                    .filter(|turn| turn.session_id == session_id)
            } else {
                None
            };
            let admission_guard = if let Some(turn) = active_turn.as_ref() {
                Some(turn.initial_event_gate.lock().await)
            } else {
                None
            };
            if active_turn.as_ref().is_some_and(|turn| {
                turn.cancel.is_cancelled() || turn.completed.load(Ordering::Acquire)
            }) {
                return Ok(None);
            }
            let batch = match self
                .durable_turns
                .prepare_mid_turn_batch(&session_id, &member_turn_ids)
            {
                Ok(batch) => batch,
                Err(DurableTurnStoreError::Terminal { .. })
                | Err(DurableTurnStoreError::NotFound { .. }) => {
                    // A cancellation can win before the owner envelope is
                    // committed. Retire only those stale dispatch markers;
                    // survivors remain queued and form the next ordered batch.
                    let pending_member_ids = self
                        .durable_turns
                        .scan_pending(&session_id)
                        .map_err(|error| error.to_string())?
                        .into_iter()
                        .flat_map(|checkpoint| {
                            let mut members = vec![checkpoint.turn_id];
                            if let Some(batch) = checkpoint.coalesced_batch {
                                members.extend(batch.member_turn_ids);
                            }
                            members
                        })
                        .collect::<Vec<_>>();
                    let command_ids = member_turn_ids
                        .iter()
                        .filter(|turn_id| !pending_member_ids.contains(*turn_id))
                        .map(|turn_id| mobile_prompt_command_uuid(&session_id, *turn_id))
                        .collect::<Vec<_>>();
                    if !command_ids.is_empty() {
                        self.queue
                            .consume(
                                &command_ids,
                                "retire prompt canceled before mid-turn admission",
                            )
                            .await;
                    }
                    return Ok(None);
                }
                Err(error) => return Err(error.to_string()),
            };
            if let Some(turn) = active_turn.as_ref() {
                turn.mid_turn_batches
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(batch.owner_turn_id, batch.member_turn_ids.clone());
            }
            drop(admission_guard);
            let mut inputs = Vec::with_capacity(batch.member_turn_ids.len());
            let mut client_turn_ids = Vec::with_capacity(batch.member_turn_ids.len());
            for turn_id in &batch.member_turn_ids {
                let checkpoint = self
                    .durable_turns
                    .load(&session_id, *turn_id)
                    .map_err(|error| error.to_string())?;
                client_turn_ids.push(
                    checkpoint
                        .original_client_turn_id
                        .unwrap_or(checkpoint.turn_id)
                        .to_string(),
                );
                inputs.push(MidTurnInput {
                    text: checkpoint.prompt,
                    images: checkpoint
                        .images
                        .into_iter()
                        .map(|image| lingxi_core::types::ImageSource::Base64 {
                            media_type: image.media_type,
                            data: image.base64,
                        })
                        .collect(),
                    origin_kind: None,
                    projected_content: None,
                    source_message_uuid: None,
                    queue_delivery: None,
                    pending_prompt_identity: None,
                });
            }
            let first = inputs
                .first_mut()
                .ok_or_else(|| "mobile prompt batch contains no entries".to_string())?;
            first.pending_prompt_identity = Some(PendingMidTurnPromptIdentity {
                session_id,
                owner_turn_id: batch.owner_turn_id,
                message_id: batch.aggregate_identity.message_id,
                prompt_id: batch.aggregate_identity.prompt_id,
                transcript_row_token: Some(format!("client-turn:{}", client_turn_ids.join(","))),
                member_turn_ids: batch.member_turn_ids,
            });
            self.loop_state
                .veto_tick(tool_cron::LoopFoldVeto::ForeignUserInput);
            return Ok(Some(inputs));
        }

        // Other Next-priority producers keep the existing volatile behavior,
        // but stop at a durable Mobile prompt so the two source classes are
        // never merged into one unrepeatable transcript row.
        let Some(commands) = self
            .queue
            .take_mid_turn_commands_until(|command| !is_mobile_dispatch_command(&command.uuid))
            .await
        else {
            return Ok(None);
        };
        let inputs = commands
            .into_iter()
            .filter_map(|command| {
                command.text_projection().cloned().map(|text| MidTurnInput {
                    text,
                    images: Vec::new(),
                    origin_kind: None,
                    projected_content: None,
                    source_message_uuid: None,
                    queue_delivery: None,
                    pending_prompt_identity: None,
                })
            })
            .collect::<Vec<_>>();
        if !inputs.is_empty() {
            self.loop_state
                .veto_tick(tool_cron::LoopFoldVeto::ForeignUserInput);
        }
        Ok(Some(inputs))
    }

    async fn input_consumed(
        &self,
        inputs: &[orchestrator::prompt::mid_turn_input::MidTurnInput],
    ) -> Result<(), String> {
        let Some(identity) = inputs
            .iter()
            .find_map(|input| input.pending_prompt_identity.as_ref())
        else {
            return Ok(());
        };
        self.durable_turns
            .acknowledge_mid_turn_batch(
                &identity.session_id,
                identity.owner_turn_id,
                &identity.member_turn_ids,
            )
            .map_err(|error| error.to_string())?;
        if let Some(active) = &self.active_turn {
            if let Some(turn) = active.lock().await.as_ref() {
                turn.mid_turn_batches
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&identity.owner_turn_id);
            }
        }
        let command_ids = identity
            .member_turn_ids
            .iter()
            .map(|turn_id| mobile_prompt_command_uuid(&identity.session_id, *turn_id))
            .collect::<Vec<_>>();
        self.queue
            .consume(&command_ids, "durable mobile prompt appended")
            .await;
        Ok(())
    }
}

async fn execute_mobile_bash_tool(
    orchestrator: &ConversationOrchestrator,
    command: &Utf16JsonProjection,
    cancellation: CancellationToken,
) -> DurableBashResult {
    let result = orchestrator
        .call_direct_bash_from_host(command.clone(), cancellation)
        .await;
    let result = match result {
        Ok(result) => result,
        Err(tool_api::ToolError::Aborted) => {
            return DurableBashResult {
                stdout: String::new(),
                stderr: String::new(),
                exit_code: 130,
                interrupted: true,
            };
        }
        Err(error) => {
            let message = error.model_facing_message();
            return DurableBashResult {
                stdout: String::new(),
                stderr: message.string_at("").unwrap_or_default().to_owned(),
                exit_code: 1,
                interrupted: false,
            };
        }
    };
    let payload = result.data;
    let stdout = payload.string_at("/stdout").unwrap_or_default().to_owned();
    let mut stderr = payload.string_at("/stderr").unwrap_or_default().to_owned();
    let is_error = result.is_error
        || payload
            .at_pointer("/is_error")
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
    let exit_code = payload
        .number_at("/exit_code")
        .filter(|number| number.is_finite() && number.fract() == 0.0)
        .map(|number| number as i32)
        .unwrap_or_else(|| i32::from(is_error));
    if is_error && stderr.is_empty() {
        stderr = "mobile Shell command failed".into();
    }
    DurableBashResult {
        stdout,
        stderr,
        exit_code,
        interrupted: false,
    }
}

fn mobile_prompt_command(
    session_id: &str,
    checkpoint: &crate::mobile::turn_durability::DurableTurnCheckpoint,
) -> msgqueue::QueuedCommand {
    msgqueue::QueuedCommand {
        scheduled_task_id: None,
        scheduled_fire_id: None,
        uuid: mobile_prompt_command_uuid(session_id, checkpoint.turn_id),
        content: msgqueue::QueuedCommandContent::UserInput {
            text: checkpoint.prompt.clone(),
        },
        priority: checkpoint.priority.unwrap_or(msgqueue::QueuePriority::Next),
        queued_at: std::time::SystemTime::now(),
        source: msgqueue::QueueSource::PromptInput,
        agent_id: None,
        skip_slash_commands: false,
        is_meta: false,
    }
}

pub(super) async fn enqueue_mobile_prompt_dispatch(
    queue: &msgqueue::MessageQueueManager,
    session_id: &str,
    checkpoint: &crate::mobile::turn_durability::DurableTurnCheckpoint,
) {
    let uuid = mobile_prompt_command_uuid(session_id, checkpoint.turn_id);
    if queue
        .snapshot()
        .await
        .iter()
        .any(|command| command.uuid == uuid)
    {
        return;
    }
    queue
        .enqueue_without_interrupt(mobile_prompt_command(session_id, checkpoint))
        .await;
}

async fn enqueue_mobile_slash_dispatch(
    queue: &msgqueue::MessageQueueManager,
    session_id: &str,
    checkpoint: &crate::mobile::turn_durability::DurableTurnCheckpoint,
) {
    let uuid = mobile_slash_command_uuid(session_id, checkpoint.turn_id);
    if queue
        .snapshot()
        .await
        .iter()
        .any(|command| command.uuid == uuid)
    {
        return;
    }
    queue
        .enqueue(msgqueue::QueuedCommand {
            scheduled_task_id: None,
            scheduled_fire_id: None,
            uuid,
            content: msgqueue::QueuedCommandContent::UserInput {
                text: checkpoint.prompt.clone(),
            },
            priority: msgqueue::QueuePriority::Next,
            queued_at: std::time::SystemTime::now(),
            source: msgqueue::QueueSource::PromptInput,
            agent_id: None,
            skip_slash_commands: false,
            is_meta: false,
        })
        .await;
}

pub(super) async fn remove_mobile_prompt_dispatches(
    queue: &msgqueue::MessageQueueManager,
    session_id: &str,
    turn_ids: &[u64],
) {
    let ids = turn_ids
        .iter()
        .flat_map(|turn_id| {
            [
                mobile_prompt_command_uuid(session_id, *turn_id),
                mobile_slash_command_uuid(session_id, *turn_id),
            ]
        })
        .collect::<Vec<_>>();
    queue.remove(&ids, "cancel durable mobile prompt").await;
}

pub(super) async fn rebuild_mobile_prompt_dispatch_cache(
    queue: &msgqueue::MessageQueueManager,
    durable_turns: &DurableTurnStore,
    session_id: &str,
) -> Result<(), DurableTurnStoreError> {
    let stale_ids = queue
        .snapshot()
        .await
        .into_iter()
        .filter(|command| is_mobile_dispatch_command(&command.uuid))
        .map(|command| command.uuid)
        .collect::<Vec<_>>();
    queue
        .remove(&stale_ids, "rebuild durable mobile prompt dispatch cache")
        .await;
    for checkpoint in durable_turns.scan_pending(session_id)? {
        match checkpoint.queue_operation {
            QueueOperationKind::Prompt => {
                enqueue_mobile_prompt_dispatch(queue, session_id, &checkpoint).await
            }
            QueueOperationKind::Slash => {
                enqueue_mobile_slash_dispatch(queue, session_id, &checkpoint).await
            }
        }
    }
    Ok(())
}

fn mobile_prompt_command_uuid(session_id: &str, turn_id: u64) -> String {
    format!("mobile-prompt:{session_id}:{turn_id}")
}

fn is_mobile_prompt_command(uuid: &str) -> bool {
    uuid.starts_with("mobile-prompt:")
}

fn mobile_slash_command_uuid(session_id: &str, turn_id: u64) -> String {
    format!("mobile-slash:{session_id}:{turn_id}")
}

fn is_mobile_slash_command(uuid: &str) -> bool {
    uuid.starts_with("mobile-slash:")
}

fn is_mobile_dispatch_command(uuid: &str) -> bool {
    is_mobile_prompt_command(uuid) || is_mobile_slash_command(uuid)
}

fn parse_mobile_slash_command(uuid: &str, session_id: &str) -> Option<u64> {
    let suffix = uuid.strip_prefix("mobile-slash:")?;
    let (queued_session, turn_id) = suffix.rsplit_once(':')?;
    (queued_session == session_id)
        .then(|| turn_id.parse().ok())
        .flatten()
}

fn parse_mobile_prompt_command(uuid: &str, session_id: &str) -> Option<u64> {
    let suffix = uuid.strip_prefix("mobile-prompt:")?;
    let (queued_session, turn_id) = suffix.rsplit_once(':')?;
    (queued_session == session_id)
        .then(|| turn_id.parse().ok())
        .flatten()
}

impl ActiveTurn {
    fn new(turn_id: Option<u64>) -> Self {
        Self {
            turn_id,
            session_id: String::new(),
            permission_owner_id: None,
            cancel: CancellationToken::new(),
            explicit_cancel: AtomicBool::new(false),
            foreign_abandoned: CancellationToken::new(),
            initial_event_gate: Mutex::new(()),
            mid_turn_batches: StdMutex::new(HashMap::new()),
            task: StdMutex::new(None),
            completed: AtomicBool::new(false),
            quiescing: AtomicBool::new(false),
            terminal_emitted: AtomicBool::new(false),
            deferred_terminal: StdMutex::new(None),
            completion: Notify::new(),
        }
    }

    fn new_owned(turn_id: Option<u64>, session_id: String, permission_owner_id: u64) -> Self {
        let mut turn = Self::new(turn_id);
        turn.session_id = session_id;
        turn.permission_owner_id = Some(permission_owner_id);
        turn
    }

    fn set_task_handle(&self, handle: tokio::task::JoinHandle<()>) {
        let mut task = self
            .task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *task = Some(MobileTurnTask {
            abort: handle.abort_handle(),
            join: Some(handle),
        });
    }

    fn take_task_handle(&self) -> Option<tokio::task::JoinHandle<()>> {
        self.task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_mut()
            .and_then(|task| task.join.take())
    }

    fn abort_task(&self) {
        if let Some(task) = self
            .task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
        {
            task.abort.abort();
        }
    }

    async fn wait_completed(&self) {
        loop {
            if self.completed.load(Ordering::Acquire) {
                return;
            }
            let notified = self.completion.notified();
            tokio::pin!(notified);
            // Register before the second state check so completion cannot be
            // lost between checking and awaiting.
            notified.as_mut().enable();
            if self.completed.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }

    fn mark_completed(&self) {
        self.completed.store(true, Ordering::Release);
        self.completion.notify_waiters();
    }

    fn matches_cancel(&self, requested_turn_id: Option<u64>) -> bool {
        requested_turn_id.is_none() || self.turn_id == requested_turn_id
    }

    fn request_quiesce(&self) {
        // Publish the delivery gate before firing cancellation. The
        // orchestrator may synchronously emit a final `TurnEnded` while it
        // observes the token, and that event must not be rewritten to
        // `Cancelled` or reach the client after the pause boundary.
        self.quiescing.store(true, Ordering::Release);
        self.cancel.cancel();
    }

    fn is_quiescing(&self) -> bool {
        self.quiescing.load(Ordering::Acquire)
    }

    fn defer_terminal(&self, event: ClientEvent) {
        let mut deferred = self
            .deferred_terminal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if deferred.is_none() {
            *deferred = Some(event);
        }
    }

    fn take_deferred_terminal(&self) -> Option<ClientEvent> {
        self.deferred_terminal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }
}

type PendingMediaAgentHandoff = crate::media_handoff::MediaHandoffInvocation;

/// One pending main-thread media conversation takeover. It is bound to the
/// active session and exact tool-use row returned by a trusted host callback.
#[derive(Default)]
pub(crate) struct MobileMediaAgentHandoffQueue {
    session_id: StdMutex<Option<Arc<StdMutex<String>>>>,
    state: StdMutex<MediaAgentHandoffQueueState>,
    next_claim_generation: AtomicU64,
    attachment: StdMutex<Option<Arc<dyn MediaConversationAttachment>>>,
}

#[derive(Default)]
struct MediaAgentHandoffQueueState {
    pending: Option<PendingMediaAgentHandoff>,
    in_progress_session: Option<(String, u64)>,
}

impl MobileMediaAgentHandoffQueue {
    fn set_attachment(&self, attachment: Option<Arc<dyn MediaConversationAttachment>>) {
        *self
            .attachment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = attachment;
    }

    fn supported_modes(&self) -> Vec<media_api::MediaSessionMode> {
        let attachment = self
            .attachment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        attachment.map_or_else(Vec::new, |attachment| {
            attachment
                .supported_modes()
                .into_iter()
                .filter(|mode| *mode != media_api::MediaSessionMode::Video)
                .collect()
        })
    }

    fn supported_modes_for_context(
        &self,
        capability_context: &orchestrator::MediaAgentCapabilityContext,
    ) -> Vec<media_api::MediaSessionMode> {
        if self.current_session_id().ok().as_deref() != Some(capability_context.session_id.as_str())
        {
            return Vec::new();
        }
        let attachment = self
            .attachment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        attachment.map_or_else(Vec::new, |attachment| {
            attachment
                .supported_modes_for_session(capability_context)
                .into_iter()
                .filter(|mode| {
                    *mode != media_api::MediaSessionMode::Video
                        && attachment.supports_mode(capability_context, *mode)
                })
                .collect()
        })
    }

    fn supports_mode(
        &self,
        capability_context: &orchestrator::MediaAgentCapabilityContext,
        mode: media_api::MediaSessionMode,
    ) -> bool {
        if mode == media_api::MediaSessionMode::Video {
            return false;
        }
        if self.current_session_id().ok().as_deref() != Some(capability_context.session_id.as_str())
        {
            return false;
        }
        let attachment = self
            .attachment
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        attachment.is_some_and(|attachment| attachment.supports_mode(&capability_context, mode))
    }

    fn bind_session(&self, session_id: Arc<StdMutex<String>>) {
        *self
            .session_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(session_id);
    }

    fn current_session_id(&self) -> Result<String, String> {
        let session_cell = self
            .session_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .ok_or_else(|| "media handoff has no active session owner".to_owned())?;
        let session_id = session_cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if session_id.is_empty() {
            return Err("media handoff has no active session owner".to_owned());
        }
        Ok(session_id)
    }

    fn has_pending_for_session(&self, session_id: &str) -> bool {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state
            .pending
            .as_ref()
            .is_some_and(|pending| pending.session_id == session_id)
            || state
                .in_progress_session
                .as_ref()
                .is_some_and(|(active, _)| active == session_id)
    }

    fn take_for_turn(&self, session_id: &str) -> Option<(PendingMediaAgentHandoff, u64)> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match state.pending.as_ref() {
            Some(request) if request.session_id == session_id => {
                let pending = state.pending.take();
                let generation = self
                    .next_claim_generation
                    .fetch_add(1, Ordering::Relaxed)
                    .saturating_add(1)
                    .max(1);
                state.in_progress_session = Some((session_id.to_owned(), generation));
                pending.map(|pending| (pending, generation))
            }
            // The queue has one slot and one current-session binding. A stale
            // request can never be consumed by another session, so discard it
            // rather than blocking a future Conversation request forever.
            Some(_) => {
                state.pending = None;
                None
            }
            None => None,
        }
    }

    fn clear_for_session(&self, session_id: &str) -> Option<PendingMediaAgentHandoff> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let pending = if state
            .pending
            .as_ref()
            .is_some_and(|request| request.session_id == session_id)
        {
            state.pending.take()
        } else {
            None
        };
        if state
            .in_progress_session
            .as_ref()
            .is_some_and(|(active, _)| active == session_id)
        {
            state.in_progress_session = None;
        }
        pending
    }

    fn finish_for_session(&self, session_id: &str, generation: u64) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.in_progress_session.as_ref() == Some(&(session_id.to_owned(), generation)) {
            state.in_progress_session = None;
        }
    }
}

struct MediaAgentHandoffClaim {
    queue: Arc<MobileMediaAgentHandoffQueue>,
    session_id: String,
    generation: u64,
}

impl Drop for MediaAgentHandoffClaim {
    fn drop(&mut self) {
        self.queue
            .finish_for_session(&self.session_id, self.generation);
    }
}

impl tool_api::MediaAgentHandoffHandle for MobileMediaAgentHandoffQueue {
    fn supported_modes(&self) -> Vec<media_api::MediaSessionMode> {
        MobileMediaAgentHandoffQueue::supported_modes(self)
    }

    fn supported_modes_for_context(
        &self,
        capability_context: &orchestrator::MediaAgentCapabilityContext,
    ) -> Vec<media_api::MediaSessionMode> {
        MobileMediaAgentHandoffQueue::supported_modes_for_context(self, capability_context)
    }

    fn supports_mode(
        &self,
        capability_context: &orchestrator::MediaAgentCapabilityContext,
        mode: media_api::MediaSessionMode,
    ) -> bool {
        MobileMediaAgentHandoffQueue::supports_mode(self, capability_context, mode)
    }

    fn request(
        &self,
        invocation: &tool_api::ToolUseContext,
        capability_context: &orchestrator::MediaAgentCapabilityContext,
        request: tool_api::MediaAgentHandoffRequest,
    ) -> Result<(), String> {
        if invocation.is_scheduled_turn {
            return Err("media conversation handoff is unavailable during scheduled turns".into());
        }
        if !self.supports_mode(capability_context, request.mode) {
            return Err(format!(
                "media conversation mode {:?} is not supported by this host attachment",
                request.mode
            ));
        }
        if invocation.agent_id.is_some()
            || invocation.origin_session_id.is_some()
            || invocation.depth != 0
        {
            return Err("media conversation handoff is available only to the main Agent".into());
        }
        if invocation.session.is_none() {
            return Err("media conversation handoff has no trusted session context".into());
        }
        let assistant_message_id = invocation
            .assistant_message_id
            .clone()
            .ok_or_else(|| "media handoff is not attached to an active Agent turn".to_owned())?;
        let tool_use_id = invocation
            .tool_use_id
            .clone()
            .ok_or_else(|| "media handoff is not attached to a tool call".to_owned())?;
        let assistant_message = crate::media_handoff::capture_assistant_message(
            invocation,
            &assistant_message_id,
            &tool_use_id,
        )?;
        let session_id = self.current_session_id()?;
        if capability_context.session_id != session_id {
            return Err("media conversation handoff belongs to a different active session".into());
        }
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.pending.is_some() || state.in_progress_session.is_some() {
            return Err("another media conversation handoff is already pending".into());
        }
        state.pending = Some(PendingMediaAgentHandoff {
            session_id,
            capability_context: capability_context.clone(),
            assistant_message_id,
            assistant_message,
            tool_use_id,
            request,
        });
        Ok(())
    }
}

async fn continue_media_agent_handoff(
    orchestrator: Arc<ConversationOrchestrator>,
    turn: Arc<ActiveTurn>,
    handoffs: Arc<MobileMediaAgentHandoffQueue>,
    service: Option<Arc<dyn media_api::MediaService>>,
    attachment: Option<Arc<dyn MediaConversationAttachment>>,
    ordinary_turn_succeeded: bool,
) -> Result<Option<orchestrator::RealtimeAgentEnd>, orchestrator::OrchestratorError> {
    let pending = handoffs.take_for_turn(&turn.session_id);
    let Some((pending, claim_generation)) = pending else {
        return Ok(None);
    };
    let _claim = MediaAgentHandoffClaim {
        queue: handoffs,
        session_id: turn.session_id.clone(),
        generation: claim_generation,
    };
    crate::media_handoff::continue_media_handoff(
        orchestrator,
        pending,
        &turn.session_id,
        turn.cancel.clone(),
        service,
        attachment,
        ordinary_turn_succeeded,
    )
    .await
}

/// Mobile lifecycle guard around the foreign listener. It ensures that one
/// terminal event closes a turn and ignores later live-turn events.
struct TurnLifecycleListener {
    inner: Arc<dyn ClientEventListener>,
    active_turn: Arc<Mutex<Option<Arc<ActiveTurn>>>>,
    durable_turns: Option<Arc<DurableTurnStore>>,
    media_agent_handoffs: Option<Arc<MobileMediaAgentHandoffQueue>>,
}

impl TurnLifecycleListener {
    async fn deliver(&self, event: ClientEvent, turn: Option<&Arc<ActiveTurn>>) -> bool {
        if let Some(turn) = turn {
            // Only an abandoned foreign command may withdraw an in-flight
            // callback. Ordinary Stop keeps its existing live-result delivery.
            tokio::select! {
                biased;
                _ = self.inner.on_event(event) => true,
                _ = turn.foreign_abandoned.cancelled() => false,
            }
        } else {
            self.inner.on_event(event).await;
            true
        }
    }

    fn new(
        inner: Arc<dyn ClientEventListener>,
        active_turn: Arc<Mutex<Option<Arc<ActiveTurn>>>>,
    ) -> Self {
        Self {
            inner,
            active_turn,
            durable_turns: None,
            media_agent_handoffs: None,
        }
    }

    fn new_durable(
        inner: Arc<dyn ClientEventListener>,
        active_turn: Arc<Mutex<Option<Arc<ActiveTurn>>>>,
        durable_turns: Arc<DurableTurnStore>,
    ) -> Self {
        Self {
            inner,
            active_turn,
            durable_turns: Some(durable_turns),
            media_agent_handoffs: None,
        }
    }

    fn new_durable_with_media_handoffs(
        inner: Arc<dyn ClientEventListener>,
        active_turn: Arc<Mutex<Option<Arc<ActiveTurn>>>>,
        durable_turns: Arc<DurableTurnStore>,
        media_agent_handoffs: Arc<MobileMediaAgentHandoffQueue>,
    ) -> Self {
        Self {
            inner,
            active_turn,
            durable_turns: Some(durable_turns),
            media_agent_handoffs: Some(media_agent_handoffs),
        }
    }

    fn is_live_turn_payload(event: &ClientEvent) -> bool {
        // AskUserQuestion is connection-scoped: a background workflow can park
        // on it after the launching conversation turn has already ended.
        matches!(
            event,
            ClientEvent::SystemNotice { .. }
                | ClientEvent::UiLog { .. }
                | ClientEvent::UiToast { .. }
                | ClientEvent::UiStatus { .. }
                | ClientEvent::TextDelta { .. }
                | ClientEvent::ToolUseStarted { .. }
                | ClientEvent::ToolHeartbeat { .. }
                | ClientEvent::ToolUseResult { .. }
                | ClientEvent::MessageComplete { .. }
                | ClientEvent::MessageIdentity { .. }
                | ClientEvent::MessageRetracted { .. }
                | ClientEvent::CostUpdate { .. }
                | ClientEvent::CompactionCompleted { .. }
                | ClientEvent::CoordinatorStatus { .. }
                | ClientEvent::CoordinatorWorker { .. }
                | ClientEvent::ThinkingDelta { .. }
                | ClientEvent::UsageUpdate { .. }
                | ClientEvent::Attachment { .. }
                | ClientEvent::ApiRetry { .. }
        )
    }

    /// Events that belong to one conversation turn's replayable transcript.
    ///
    /// The turn journal is the attach/replay source of truth for a single
    /// turn, and it is bounded (`MAX_RETAINED_EVENTS`). Connection-scoped
    /// listing/session/app/task/settings events are neither owned by the turn
    /// nor decodable by the clients' retained-event decoders — they replay as
    /// envelopes that map to null — so journaling them only evicts real turn
    /// output from the retention window and makes
    /// `DurableTurnCheckpoint::can_resume_without_user` false for a turn that
    /// has produced nothing of its own. The boundary set here is the same one
    /// `turn_durability::event_requires_durable_flush` already names, plus the
    /// live-turn payloads.
    fn is_turn_journal_event(event: &ClientEvent) -> bool {
        Self::is_live_turn_payload(event)
            || matches!(
                event,
                ClientEvent::TurnStarted { .. }
                    | ClientEvent::TurnEnded { .. }
                    | ClientEvent::Error { .. }
                    | ClientEvent::AskUserQuestion { .. }
                    | ClientEvent::AskUserQuestionResolved { .. }
                    | ClientEvent::PermissionRequestResolved { .. }
                    | ClientEvent::PlanUpdated { .. }
            )
    }
}

#[async_trait]
impl ClientEventListener for TurnLifecycleListener {
    async fn on_event(&self, mut event: ClientEvent) {
        let active = self.active_turn.lock().await.clone();
        if let (Some(turn), ClientEvent::TurnEnded { .. }) = (active.as_ref(), &event) {
            let handoff_pending = self
                .media_agent_handoffs
                .as_ref()
                .is_some_and(|handoffs| handoffs.has_pending_for_session(&turn.session_id));
            if handoff_pending
                && !turn.is_quiescing()
                && !turn.terminal_emitted.load(Ordering::Acquire)
            {
                let mut deferred = event.clone();
                if turn.cancel.is_cancelled() {
                    if let ClientEvent::TurnEnded {
                        outcome,
                        stop_reason,
                        ..
                    } = &mut deferred
                    {
                        *outcome = TurnOutcomeDto::Cancelled;
                        *stop_reason = Some("cancelled".to_string());
                    }
                }
                turn.defer_terminal(deferred);
                return;
            }
        }
        let is_live_turn_payload = Self::is_live_turn_payload(&event);
        let should_forward = match &mut event {
            ClientEvent::TurnEnded {
                outcome,
                stop_reason,
                ..
            } => {
                if let Some(turn) = active.as_ref() {
                    if turn.is_quiescing() {
                        return;
                    }
                    if turn.terminal_emitted.swap(true, Ordering::AcqRel) {
                        return;
                    }
                    if turn.cancel.is_cancelled() {
                        *outcome = TurnOutcomeDto::Cancelled;
                        *stop_reason = Some("cancelled".to_string());
                    }
                    true
                } else {
                    false
                }
            }
            ClientEvent::Error { .. } => {
                if let Some(turn) = active.as_ref() {
                    !turn.is_quiescing() && !turn.terminal_emitted.swap(true, Ordering::AcqRel)
                } else {
                    true
                }
            }
            ClientEvent::TurnStarted { turn_id } => active.as_ref().is_some_and(|turn| {
                turn.turn_id == *turn_id
                    && !turn.is_quiescing()
                    && !turn.terminal_emitted.load(Ordering::Acquire)
            }),
            _ if is_live_turn_payload => active.as_ref().is_some_and(|turn| {
                !turn.is_quiescing() && !turn.terminal_emitted.load(Ordering::Acquire)
            }),
            // Listing, session, app, task and explicit resolution events are
            // connection-scoped rather than owned by a live conversation turn.
            _ => true,
        };

        if should_forward {
            let durable_identity = active
                .as_ref()
                .filter(|turn| !turn.is_quiescing())
                .and_then(|turn| {
                    turn.turn_id
                        .filter(|_| !turn.session_id.is_empty())
                        .map(|turn_id| (turn.session_id.as_str(), turn_id))
                });
            let is_recovery_event = matches!(
                event,
                ClientEvent::TurnRecoveryState { .. } | ClientEvent::TurnEventReplay { .. }
            );
            // The sequenced `TurnEventReplay` envelope — not the raw event — is
            // what advances a recovery cursor. Withholding ONLY that envelope
            // keeps the invariant "never acknowledge a sequence for an event
            // that was never retained" while a journal failure degrades replay
            // instead of live delivery.
            //
            // Suppressing the raw event too is not a disk-full edge case:
            // `cancel_active_turn` marks the checkpoint `Cancelled` (terminal)
            // BEFORE the executor unwinds, so on every Stop each non-terminal
            // event the unwinding executor emits gets `Err(Terminal)` from
            // `append_event`. The old `return` therefore dropped a completing
            // Block tool's `ToolUseResult` on the floor — the client kept the
            // tool "running" forever, and the journal could not recover it
            // either. Worse, `TurnEnded` had already consumed the
            // `terminal_emitted` latch above, so a dropped terminal silenced
            // every later terminal event and left the client streaming with no
            // path back to Send.
            let retained_event = if is_recovery_event {
                None
            } else {
                durable_identity
                    .filter(|_| Self::is_turn_journal_event(&event))
                    .and_then(|(session_id, turn_id)| {
                        let store = self.durable_turns.as_ref()?;
                        let event_json = match serde_json::to_string(&event) {
                            Ok(event_json) => event_json,
                            Err(error) => {
                                tracing::warn!(
                                    %error,
                                    session_id,
                                    turn_id,
                                    "mobile: failed to serialize turn event for durability; delivering without a replay sequence"
                                );
                                return None;
                            }
                        };
                        match store.append_event(session_id, turn_id, event_json) {
                            Ok(retained) => Some((session_id.to_string(), turn_id, retained)),
                            Err(error) => {
                                tracing::warn!(%error, session_id, turn_id, "mobile: failed to checkpoint turn event; delivering without a replay sequence");
                                None
                            }
                        }
                    })
            };

            let recovery_snapshot = durable_identity.and_then(|(session_id, turn_id)| {
                let (state, safe_to_resume, reason) = match &event {
                    ClientEvent::ToolUseStarted { .. } => (
                        TurnRecoveryStateDto::Running,
                        false,
                        Some("tool_boundary_requires_confirmation".to_string()),
                    ),
                    // AskUserQuestion is connection-scoped (see
                    // `is_live_turn_payload`): a background workflow can park
                    // on it while the conversation turn streams normally. The
                    // forward edge is kept because a turn whose slot is held
                    // while a question is outstanding must not auto-resume,
                    // but it MUST have a reverse edge — the broker always
                    // emits `AskUserQuestionResolved` on answer, cancel,
                    // timeout, and owner unwind. Without it the turn stayed
                    // labelled `WaitingForUser` for the rest of its life even
                    // though it was still running.
                    ClientEvent::AskUserQuestion { .. } => (
                        TurnRecoveryStateDto::WaitingForUser,
                        false,
                        Some("waiting_for_user".to_string()),
                    ),
                    // `safe_to_resume` stays false: a question was asked, so
                    // re-running the prompt is still not side-effect free.
                    ClientEvent::AskUserQuestionResolved { .. } => (
                        TurnRecoveryStateDto::Running,
                        false,
                        Some("ask_user_question_resolved".to_string()),
                    ),
                    ClientEvent::TurnEnded { outcome, .. } => match outcome {
                        TurnOutcomeDto::EndTurn => {
                            (TurnRecoveryStateDto::Completed, false, None)
                        }
                        TurnOutcomeDto::MaxTurns => (
                            TurnRecoveryStateDto::Failed,
                            false,
                            Some("max_turns".to_string()),
                        ),
                        TurnOutcomeDto::Cancelled => return None,
                        _ => return None,
                    },
                    ClientEvent::Error { message, .. } => (
                        TurnRecoveryStateDto::Failed,
                        false,
                        Some(message.display()),
                    ),
                    _ => return None,
                };
                match self.durable_turns.as_ref()?.transition_if_live(
                    session_id,
                    turn_id,
                    state,
                    safe_to_resume,
                    reason,
                ) {
                    Ok(snapshot) => snapshot,
                    Err(DurableTurnStoreError::Terminal { .. }) => None,
                    Err(error) => {
                        tracing::warn!(%error, session_id, turn_id, "mobile: failed to transition durable turn");
                        None
                    }
                }
            });

            if let Some((session_id, turn_id, retained)) = retained_event {
                let delivered = self.deliver(event, active.as_ref()).await;
                // The raw event must reach reducers before the sequenced
                // envelope is acknowledged, otherwise a crash can advance the
                // cursor without the UI ever materializing the payload.
                if delivered {
                    self.deliver(
                        ClientEvent::TurnEventReplay {
                            session_id,
                            turn_id,
                            sequence: retained.sequence,
                            event_json: retained.event_json,
                        },
                        active.as_ref(),
                    )
                    .await;
                }
            } else {
                self.deliver(event, active.as_ref()).await;
            }
            if let Some(snapshot) = recovery_snapshot {
                self.deliver(ClientEvent::TurnRecoveryState { snapshot }, active.as_ref())
                    .await;
            }
        } else {
            tracing::debug!("mobile: dropped stale live-turn event");
        }
    }

    async fn on_workflow_progress(
        &self,
        origin_session_id: String,
        task_id: String,
        run_id: String,
        progress: client::protocol::listings::WorkflowProgressDto,
    ) {
        let active = self.active_turn.lock().await.clone();
        let delivery =
            self.inner
                .on_workflow_progress(origin_session_id, task_id, run_id, progress);
        if let Some(turn) = active {
            tokio::select! {
                biased;
                _ = delivery => {},
                _ = turn.foreign_abandoned.cancelled() => {},
            }
        } else {
            delivery.await;
        }
    }
}

impl MobileEngineHandle {
    /// The same live logical cwd used by file tools, Bash and the orchestrator.
    fn session_cwd(&self) -> String {
        self.inner.session_cwd.cwd().to_string_lossy().into_owned()
    }

    async fn emit_controls_snapshot(&self) {
        let handle: Arc<dyn OrchestratorHandle> = self.inner.orchestrator.clone();
        let Some(controls) = handle.conversation_controls().await else {
            return;
        };
        let requested_permission = self
            .inner
            .requested_permission_mode
            .lock()
            .map(|mode| mode.clone())
            .unwrap_or_else(|_| controls.permission.requested.clone());
        self.event_sink
            .emit(ClientEvent::ConversationControlsChanged {
                controls: lower_controls(
                    controls,
                    requested_permission,
                    self.inner.independent_plan_controls.load(Ordering::Acquire),
                    handle.native_proactivity_snapshot(),
                ),
            })
            .await;
        self.event_sink
            .emit(ClientEvent::FastModeChanged {
                enabled: handle.fast_mode().await,
            })
            .await;
    }

    async fn emit_typescript_lsp_mode(&self) {
        let requested = self.inner.lsp_registry.activation_mode();
        let effective = if self.inner.typescript_lsp_runtime_available {
            requested
        } else {
            lsp::LspActivationMode::Off
        };
        self.event_sink
            .emit(ClientEvent::TypescriptLspModeChanged {
                requested: requested.wire_str().to_string(),
                effective: effective.wire_str().to_string(),
                available: self.inner.typescript_lsp_runtime_available,
            })
            .await;
    }

    /// Return a credential-free view over this handle's validated cron store.
    pub async fn cron_store(&self) -> Result<Arc<MobileCronStoreHandle>, ClientError> {
        let cfg = self.current_mobile_config()?;
        Ok(Arc::new(MobileCronStoreHandle::new(
            cfg.logical_cwd.unwrap_or(cfg.cwd),
            self.fs.clone(),
            self.firer_platform.clock(),
        )))
    }

    /// Check the occurrence without waiting on the active transition or
    /// claiming work; a changing scope is not a safe basis for retry.
    async fn cron_busy_during_transition(
        &self,
        task_id: String,
        occurrence: CronAdmissionOccurrence,
        admission: Arc<MobileCronAdmission>,
    ) -> Option<FiredCronJobDto> {
        let cfg = match self.current_mobile_config() {
            Ok(cfg) => cfg,
            Err(_) => return Some(cron_admission_unknown_dto(task_id)),
        };
        let cwd = cfg.logical_cwd.unwrap_or(cfg.cwd);
        let snapshot = match cron_admission_snapshot(self.fs.as_ref(), &cwd, &task_id, None).await {
            Ok(Some(snapshot)) => snapshot,
            Ok(None) => return None,
            Err(_) => return Some(cron_admission_unknown_dto(task_id)),
        };
        let Some(automation) = snapshot.task.automation.as_ref() else {
            return Some(fired_cron_dto(
                &snapshot.task,
                Err("paused: Complete automation settings are required".into()),
            ));
        };
        if let Err(error) = cron::validate_automation_source(automation) {
            return Some(fired_cron_dto(
                &snapshot.task,
                Err(format!("paused: {error}")),
            ));
        }
        if mobile_cron_schedule_error(
            &snapshot.task.cron,
            snapshot.task.recurring.unwrap_or(false),
        )
        .is_some()
        {
            return None;
        }
        let result = cron_owner_reservation_failure_dto(
            self.fs.as_ref(),
            &cwd,
            &snapshot,
            occurrence,
            self.firer_platform.clock().now(),
            admission.as_ref(),
            CRON_OWNER_RESERVATION_BUSY.into(),
        )
        .await;
        let current = self
            .current_mobile_config()
            .ok()
            .map(|cfg| cfg.logical_cwd.unwrap_or(cfg.cwd));
        if current.as_ref() != Some(&cwd) {
            return Some(cron_admission_unknown_dto(task_id));
        }
        match result {
            Some(result) if result.retryable => Some(busy_cron_dto(task_id)),
            other => other,
        }
    }

    async fn fire_automation_task(
        &self,
        cfg: MobileConfig,
        task_id: String,
        scheduled_at: Option<u64>,
        manual_at: Option<u64>,
        owner_admission: automation::MobileCronAdmissionLease,
    ) -> Option<FiredCronJobDto> {
        let firer = MobileTurnFirer {
            cfg: cfg.clone(),
            platform: self.firer_platform.clone(),
        };
        let fs = self.fs.clone();
        let cwd = cfg.logical_cwd.clone().unwrap_or_else(|| cfg.cwd.clone());
        let clock = self.firer_platform.clock();
        let claim_fs = fs.clone();
        let claim_cwd = cwd.clone();
        let claim_clock = clock.clone();
        let tracked_admission = owner_admission.admission();
        supervise_mobile_automation_with_cancel(
            fs,
            cwd,
            clock,
            async move {
                match (scheduled_at, manual_at) {
                    (Some(at), _) => {
                        cron::claim_automation_run(
                            claim_fs.as_ref(),
                            &claim_cwd,
                            &task_id,
                            claim_clock.now(),
                            Some(at),
                        )
                        .await
                    }
                    (None, Some(at)) => {
                        cron::claim_automation_run_now_at(
                            claim_fs.as_ref(),
                            &claim_cwd,
                            &task_id,
                            claim_clock.now(),
                            at,
                        )
                        .await
                    }
                    (None, None) => {
                        cron::claim_automation_run_now(
                            claim_fs.as_ref(),
                            &claim_cwd,
                            &task_id,
                            claim_clock.now(),
                        )
                        .await
                    }
                }
            },
            move |request, cancel| async move {
                firer
                    .fire_automation_with_cancel(&request, cancel, owner_admission)
                    .await
            },
            Some(tracked_admission),
        )
        .await
    }

    /// Number of currently-live builtin mobile Plugin skills. This is read
    /// from the same registry used by listing and invocation, so a runtime
    /// disable immediately reports zero rather than a boot-time constant.
    /// (Under `uniffi`: `#[uniffi::export]`.)
    #[must_use]
    pub fn skill_count(&self) -> u32 {
        let count = self
            .runtime()
            .block_on(mobile_live_plugin_skill_count(&self.inner.dispatcher));
        u32::try_from(count).unwrap_or(u32::MAX)
    }

    /// Controllers may fire admitted scheduled children but cannot own turns.
    pub fn is_scheduler_controller(&self) -> bool {
        self.firer_cfg.scheduler_controller
    }

    /// Create a conversation session for `model`.
    ///
    /// No longer stubbed (F3-04): the handle now owns a real, fully-wired
    /// [`MobileRuntime`], so a session is a live attribute of THIS connection
    /// (§0.5 — `session_id` is a connection attribute, not a per-command param).
    /// Returns the connection's session ref. The full New/Resume orchestrator
    /// swap lands with the command path (F3-05); here we confirm the host is no
    /// longer a stub by returning the live session ref instead of an error.
    ///
    /// # Errors
    ///
    /// Returns [`MobileEngineError::InvalidState`] only if the handle were ever
    /// torn down mid-call (cannot happen with `&self`); kept typed so the FFI
    /// signature is stable for the F3-05 command path.
    // `_model` is a deliberately-unused, by-value FFI-shape placeholder (see the
    // doc above): the F3-05 command path keeps the owned `String` signature, so
    // it is not narrowed to `&str` just to satisfy the lint.
    #[allow(clippy::needless_pass_by_value)]
    pub fn create_session(&self, _model: String) -> Result<u64, MobileEngineError> {
        if self.firer_cfg.scheduler_controller {
            return Err(MobileEngineError::Internal(
                "scheduler controller does not own a conversation".into(),
            ));
        }
        // One connection ⇒ one engine host ⇒ a single session ref (1). The
        // orchestrator is already constructed and bound; New/Resume swap it in
        // place (F3-05) without minting a new handle.
        Ok(1)
    }

    /// Borrow the owned tokio runtime (F3-05 spawns the streaming turn on it;
    /// F3-07 registers it as the foreign async executor).
    #[must_use]
    pub fn runtime(&self) -> &tokio::runtime::Runtime {
        self.runtime
            .as_ref()
            .expect("engine runtime is present while the handle is live")
    }

    /// Return the app-scoped media facade used by tools and native UI callers.
    #[must_use]
    pub fn media_service(&self) -> Option<Arc<dyn media_api::MediaService>> {
        self.inner.media_service.clone()
    }

    /// The identity of the handle-owned tokio runtime (F3-07), as a stable
    /// string token.
    ///
    /// UniFFI's `#[uniffi::export(async_runtime = "tokio")]` drives every async
    /// export (`submit`, the async inspection helpers) on a tokio runtime via the
    /// `tokio` feature's foreign-executor scaffolding; the host registers THIS
    /// owned `rt-multi-thread` runtime as that executor (decision §0.5 — one
    /// connection ⇒ one engine host owning one runtime). The
    /// `async_submit_resolves_on_handle_runtime` test compares this token against
    /// the one an async export observes via [`Self::observed_runtime_id`] to PROVE
    /// the export awaits on this runtime — not a transient ambient one.
    /// (`tokio::runtime::Id` is not UniFFI-representable, so the token is its
    /// `Debug` form, which is stable for the lifetime of the runtime.)
    #[doc(hidden)]
    #[must_use]
    pub fn runtime_id(&self) -> String {
        format!("{:?}", self.runtime().handle().id())
    }

    /// Borrow the wired [`MobileRuntime`] (orchestrator / dispatcher / auth /
    /// gate / listener) the F3-05 command path drives.
    #[must_use]
    pub fn inner(&self) -> &MobileRuntime {
        &self.inner
    }

    /// The connection-scoped [`AdapterPermissionGate`] — F3-05's
    /// `submit(ApprovePermission/DenyPermission)` calls `resolve` on it to
    /// satisfy a parked `check()`.
    #[must_use]
    pub fn permission_gate(&self) -> Arc<AdapterPermissionGate> {
        self.inner.permission_gate.clone()
    }

    /// The registered foreign event listener the adapter feeds.
    #[must_use]
    pub fn listener(&self) -> Arc<dyn ClientEventListener> {
        self.inner.listener.clone()
    }

    /// Test/inspection helper: `true` iff the in-flight turn's cancellation token
    /// has been fired.
    #[doc(hidden)]
    pub async fn active_turn_is_cancelled(&self) -> bool {
        self.active_cancel
            .lock()
            .await
            .as_ref()
            .is_some_and(|turn| turn.cancel.is_cancelled())
    }

    async fn ensure_reserved_session_identity(&self, session_id: &str) -> Result<(), ClientError> {
        ensure_mobile_session_identity(&self.inner.session_writer, session_id).await
    }

    async fn retarget_session_writer(
        &self,
        session_id: lingxi_core::types::SessionId,
        cwd: &str,
    ) -> Result<(), ClientError> {
        self.inner
            .retarget_session_context(&self.lingxi_home, session_id, cwd)
            .await?;
        let transcript_path = self.inner.session_writer.active_path();
        if transcript_path
            .file_stem()
            .and_then(|name| name.to_str())
            .and_then(|name| uuid::Uuid::parse_str(name).ok())
            != Some(session_id.as_uuid())
        {
            return Err(ClientError::Internal {
                message: "session transcript identity does not match the active UUID".into(),
            });
        }
        session_identity_snapshot_for_path(&self.inner.session_writer, &transcript_path)
            .await
            .map_err(|error| ClientError::Internal {
                message: format!("session transcript identity import failed: {error}"),
            })?;
        if let Some(scheduler) = &self.session_cron {
            scheduler
                .set_tasks_file(cron::tasks_file::session_scheduled_tasks_path(
                    std::path::Path::new(&self.session_cwd()),
                ))
                .await
                .map_err(|error| ClientError::Internal {
                    message: error.to_string(),
                })?;
            if let Err(error) = scheduler
                .set_session_id(session_id.as_uuid().to_string())
                .await
            {
                tracing::warn!(%error, "mobile: could not restart session cron");
            }
        }
        self.reload_workspace_catalog(None).await?;
        self.reload_configured_mcp().await;
        let session_uuid = session_id.as_uuid().to_string();
        rebuild_mobile_prompt_dispatch_cache(
            &self.message_queue,
            &self.durable_turns,
            &session_uuid,
        )
        .await
        .map_err(Self::map_durable_turn_error)?;
        if let Err(error) = self.inner.orchestrator.recover_main_reports().await {
            tracing::warn!(%error, "could not recover reports for the resumed mobile session");
        }
        let subagents_dir = transcript_path.with_extension("").join("subagents");
        for (agent_id, outcome) in crate::parked_agent_restore::restore_parked_agents_in_registry(
            &subagents_dir,
            self.inner.task_registry.clone(),
            self.inner.agent_resume_gate.as_ref(),
            &self.inner.parked_agent_restore_inheritance,
            self.inner.orchestrator.permission_mode(),
        )
        .await
        {
            if let crate::parked_agent_restore::RestoreOutcome::Failed(error) = outcome {
                tracing::warn!(%agent_id, %error, "mobile parked agent restore failed");
            }
        }
        self.emit_workspace_state().await;
        Ok(())
    }

    async fn restore_preferred_permission_mode(
        &self,
        fallback: &str,
    ) -> Result<String, ClientError> {
        if let Some(preference) = self
            .inner
            .interactive_launch
            .then(|| permission_preference::load(&self.lingxi_home))
            .flatten()
            .filter(|mode| *mode != PermissionMode::Plan)
        {
            match self
                .restore_session_permission_mode(preference.wire_str())
                .await
            {
                Ok(active) => return Ok(active),
                Err(ClientError::Rejected { message }) => {
                    // A policy change can invalidate a saved choice. Keep the engine's
                    // validated current mode rather than preventing all session changes.
                    tracing::warn!(%message, "saved mobile permission mode rejected by current policy");
                    let handle: Arc<dyn OrchestratorHandle> = self.inner.orchestrator.clone();
                    let current = handle
                        .permission_mode()
                        .await
                        .unwrap_or_else(|| self.inner.session_default_permission_mode.clone());
                    return self.restore_session_permission_mode(&current).await;
                }
                Err(error) => return Err(error),
            }
        }
        self.restore_session_permission_mode(fallback).await
    }

    async fn restore_preferred_reasoning_selection(&self) {
        let handle: Arc<dyn OrchestratorHandle> = self.inner.orchestrator.clone();
        let saved = command_api::builtins::effort::load_reasoning_default_selection_at(
            &self.lingxi_home.join("settings.json"),
        );
        if let Some(selection) = saved {
            if let Err(error) = handle.set_reasoning_selection(selection).await {
                tracing::warn!(%error, "saved mobile reasoning selection rejected by current model");
                let _ = handle
                    .set_reasoning_selection(lingxi_core::host::ReasoningSelection::Automatic)
                    .await;
            }
            return;
        }
        if let Some(controls) = handle.conversation_controls().await {
            if controls.requested_reasoning_selection != controls.effective_reasoning_selection {
                let _ = handle
                    .set_reasoning_selection(lingxi_core::host::ReasoningSelection::Automatic)
                    .await;
            }
        }
    }

    async fn restore_preferred_fast_mode(&self) {
        if !self.inner.interactive_launch {
            return;
        }
        let Some(enabled) = fast_mode_preference::load(&self.lingxi_home) else {
            return;
        };
        let handle: Arc<dyn OrchestratorHandle> = self.inner.orchestrator.clone();
        if let Err(error) = handle.set_fast_mode(enabled).await {
            tracing::warn!(%error, "saved mobile Fast mode rejected by current runtime");
        }
    }

    async fn select_plan_mode(&self, active: bool, independent: bool) -> Result<(), ClientError> {
        if !self.inner.interactive_launch
            || self.firer_cfg.app_agent_host
            || self.active_cancel.lock().await.is_some()
        {
            return Err(ClientError::Rejected {
                message: "Plan controls require an idle interactive conversation.".into(),
            });
        }
        self.inner
            .orchestrator
            .set_plan_mode(active)
            .await
            .map_err(|error| ClientError::Rejected {
                message: error.to_string(),
            })?;
        self.inner
            .independent_plan_controls
            .store(independent, Ordering::Release);
        self.emit_controls_snapshot().await;
        Ok(())
    }

    async fn restore_session_permission_mode(&self, mode: &str) -> Result<String, ClientError> {
        let handle: Arc<dyn OrchestratorHandle> = self.inner.orchestrator.clone();
        let result = if mode == "bypassPermissions" {
            self.inner
                .permission_policy_gate
                .restore_session_permission_mode(mode)
                .await
        } else {
            handle
                .set_permission_mode(mode)
                .await
                .map_err(|error| error.to_string())
        };
        result.map_err(|error| ClientError::Rejected {
            message: format!("restore session permission mode failed: {error}"),
        })?;
        let active = handle
            .permission_mode()
            .await
            .unwrap_or_else(|| mode.to_string());
        if let Ok(mut requested) = self.inner.requested_permission_mode.lock() {
            *requested = active.clone();
        }
        Ok(active)
    }

    /// An engine can begin in an empty draft without `NewSession`. Anchor it
    /// before a mode selection or first turn so its initial profile survives
    /// closing and reopening the conversation.
    async fn ensure_mobile_session_anchor(&self) -> Result<(), ClientError> {
        let mut initialized = self.initialized_session_anchor.lock().await;
        let path = self.inner.session_writer.active_path();
        let session_id = self.inner.orchestrator.current_session_id().await;
        let session_uuid = session_id.as_uuid().to_string();
        // This checks that both paths are regular files and that the writer is
        // still bound to the reserved session. It imports only a missing
        // identity sidecar, rather than replaying both files on every command.
        self.ensure_reserved_session_identity(&session_uuid).await?;
        let metadata = tokio::fs::symlink_metadata(&path).await.ok();
        let nonempty = metadata
            .as_ref()
            .is_some_and(|metadata| metadata.file_type().is_file() && metadata.len() > 0);
        if let Some(anchor) = initialized.as_mut() {
            if anchor.path == path && anchor.session_id == session_id.as_uuid() {
                if let Some(metadata) = metadata.as_ref().filter(|_| nonempty) {
                    if anchor.file_id == mobile_anchor_file_id(metadata)
                        && metadata.len() >= anchor.observed_len
                    {
                        anchor.observed_len = metadata.len();
                        return Ok(());
                    }
                } else {
                    *initialized = None;
                    return Err(ClientError::Internal {
                        message: "initialized session transcript is missing or empty".into(),
                    });
                }
            }
            // Retargeting, replacement, or truncation requires a fresh proof.
            *initialized = None;
        }
        // Initial Chat can persist its profile (and startup hook attachments)
        // before any command creates the normal empty-session anchor. Existing
        // titles and conversation rows must never be replaced by this path.
        let unanchored_startup =
            if nonempty {
                use tokio::io::AsyncBufReadExt;

                #[cfg(test)]
                {
                    let mut scans = MOBILE_ANCHOR_STARTUP_SCANS
                        .get_or_init(Default::default)
                        .lock()
                        .unwrap();
                    *scans.entry(path.clone()).or_default() += 1;
                }
                let file =
                    tokio::fs::File::open(&path)
                        .await
                        .map_err(|error| ClientError::Internal {
                            message: format!("read session anchor metadata failed: {error}"),
                        })?;
                let mut reader = tokio::io::BufReader::new(file);
                let mut line = String::new();
                let mut saw_mode = false;
                let mut valid = true;
                loop {
                    line.clear();
                    let count = reader.read_line(&mut line).await.map_err(|error| {
                        ClientError::Internal {
                            message: format!("read session anchor metadata failed: {error}"),
                        }
                    })?;
                    if count == 0 {
                        break;
                    }
                    if !line.ends_with('\n') {
                        valid = false;
                        break;
                    }
                    if line.trim().is_empty() {
                        continue;
                    }
                    let Ok(row) = Utf16JsonProjection::parse(&line) else {
                        valid = false;
                        break;
                    };
                    let same_session = row
                        .string_at("/sessionId")
                        .and_then(|id| uuid::Uuid::parse_str(id).ok())
                        == Some(session_id.as_uuid());
                    let no_conversation = ["message", "rendered", "renderedRole", "toolUseResult"]
                        .iter()
                        .all(|field| !row.contains_property(field));
                    let startup_row = match row.string_at("/type") {
                        Some("fixed-session-mode") if !saw_mode => {
                            saw_mode = true;
                            !row.contains_property("attachment")
                                && session::JsonlWriter::fixed_session_mode_from_source(
                                    &line,
                                    &session_uuid,
                                )
                                .is_ok()
                        }
                        Some("attachment") if saw_mode => {
                            row.subprojection("/attachment")
                                .ok()
                                .as_ref()
                                .is_some_and(mobile_startup_hook_attachment)
                                && row
                                    .string_at("/uuid")
                                    .and_then(|id| uuid::Uuid::parse_str(id).ok())
                                    .is_some()
                                && row.at_pointer("/isSidechain").and_then(|v| v.as_bool())
                                    == Some(false)
                        }
                        _ => false,
                    };
                    if !same_session || !no_conversation || !startup_row {
                        valid = false;
                        break;
                    }
                }
                valid && saw_mode
            } else {
                false
            };
        if !nonempty || unanchored_startup {
            self.inner
                .session_writer
                .append_mobile_empty_session(&session_uuid, "新对话", &self.session_cwd())
                .await
                .map_err(|error| ClientError::Internal {
                    message: format!("persist session anchor failed: {error}"),
                })?;
        }
        self.inner
            .orchestrator
            .initialize_conversation_mode()
            .await
            .map_err(|error| ClientError::Internal {
                message: format!("initialize conversation mode failed: {error}"),
            })?;
        let metadata =
            tokio::fs::symlink_metadata(&path)
                .await
                .map_err(|error| ClientError::Internal {
                    message: format!("inspect initialized session transcript failed: {error}"),
                })?;
        if !metadata.file_type().is_file() || metadata.len() == 0 {
            return Err(ClientError::Internal {
                message: "initialized session transcript is missing or empty".into(),
            });
        }
        *initialized = Some(MobileSessionAnchor {
            path,
            session_id: session_id.as_uuid(),
            file_id: mobile_anchor_file_id(&metadata),
            observed_len: metadata.len(),
        });
        Ok(())
    }

    async fn persist_session_permission_mode(&self, mode: &str) -> Result<(), ClientError> {
        let path = self.inner.session_writer.active_path();
        self.ensure_mobile_session_anchor().await?;
        session_identity_snapshot_for_path(&self.inner.session_writer, &path)
            .await
            .map_err(|error| ClientError::Internal {
                message: format!("session transcript identity import failed: {error}"),
            })?;
        self.inner
            .session_writer
            .append_permission_mode(mode)
            .await
            .map_err(|error| ClientError::Internal {
                message: format!("persist session permission mode failed: {error}"),
            })?;
        session_identity_snapshot_for_path(&self.inner.session_writer, &path)
            .await
            .map_err(|error| ClientError::Internal {
                message: format!("session transcript identity import failed: {error}"),
            })?;
        Ok(())
    }

    #[cfg(test)]
    async fn resume_seeded_test_session(&self, session_id: String) -> Result<(), ClientError> {
        let uuid = uuid::Uuid::parse_str(session_id.strip_prefix("sess:").unwrap_or(&session_id))
            .map_err(|error| ClientError::Rejected {
            message: error.to_string(),
        })?;
        let id = lingxi_core::types::SessionId::from_uuid(uuid);
        let path = self
            .inner
            .session_writer
            .session_target_path(id)
            .unwrap_or_else(|| {
                session::jsonl::session_path(
                    &self.lingxi_home,
                    &self.session_cwd(),
                    &uuid.to_string(),
                )
            });
        self.resume_workspace_session(session_id, path.to_string_lossy().into_owned())
            .await
    }

    async fn resume_session_impl(
        &self,
        session_id: String,
        pinned: restoration::InitialMobileSession,
    ) -> Result<(), ClientError> {
        if self.active_cancel.lock().await.is_some() {
            return Err(ClientError::Rejected {
                message: "cannot resume while a turn is in flight".into(),
            });
        }

        let canonical_session_id = session_id.strip_prefix("sess:").unwrap_or(&session_id);
        let uuid =
            uuid::Uuid::parse_str(canonical_session_id).map_err(|error| ClientError::Rejected {
                message: format!("resume: malformed session id {session_id:?}: {error}"),
            })?;
        let reservation = self
            .inner
            .transcript_sessions
            .reserve(lingxi_core::types::SessionId::from_uuid(uuid))
            .map_err(|error| ClientError::Rejected {
                message: format!("resume: {error}"),
            })?;
        let reservation = lingxi_core::host::orchestrator::ResumeLifetimeGuard::new(reservation);
        if pinned.id != uuid {
            return Err(ClientError::Rejected {
                message: "captured session identity changed".into(),
            });
        }
        let cwd = self.session_cwd().clone();
        let pinned_source = Some(lingxi_core::host::PinnedResumeSource {
            root: pinned.transcript_root.clone(),
            relative: pinned.transcript_relative.clone(),
            root_identity: pinned.transcript_identity,
            file_identity: pinned.transcript_file_identity,
            expected_content: pinned.source.clone(),
        });
        let captured = Ok::<_, session::jsonl::LoaderError>((
            pinned.replayed.transcript_path.clone(),
            pinned.source.clone(),
            session::jsonl::route_lines(&pinned.source),
        ));
        let current_mode = self.inner.orchestrator.conversation_mode().await.mode;
        if pinned.mode != current_mode {
            return Err(ClientError::Rejected {
                message: format!(
                    "resume: session mode mismatch (source {})",
                    pinned.mode.as_str()
                ),
            });
        }
        if let Some(scheduler) = self.inner.wakeup_scheduler.get() {
            tool_cron::stop_dynamic_loop(Some(scheduler)).await;
        }
        // Resolve a recorded directory before changing any active-session state.
        // A missing or escaping workspace is a failed restore, never permission
        // to run the recovered conversation in the previous session's cwd.
        let restored_directory = captured
            .as_ref()
            .ok()
            .and_then(|(path, _, loaded)| {
                session::jsonl::loader::transcript_workspace_path(path, loaded)
            })
            .map(|hint| self.workspace_target(&hint).map(|(logical, _)| logical))
            .transpose()?;
        let captured_empty_source = captured
            .as_ref()
            .ok()
            .filter(|(_, _, loaded)| {
                loaded.messages_in_order.is_empty()
                    && loaded.mobile_empty_sessions.contains(&uuid.to_string())
            })
            .map(|(path, _, _)| path.clone());
        // Empty anchored sessions have no replay object, so preserve their
        // metadata from the same captured transcript instead of trusting the
        // writer's possibly stale in-memory mirror after a background owner.
        let captured_empty_metadata = captured
            .as_ref()
            .ok()
            .filter(|(_, _, loaded)| {
                loaded.messages_in_order.is_empty()
                    && loaded.mobile_empty_sessions.contains(&uuid.to_string())
            })
            .map(|(_, source, _)| {
                session::jsonl::JsonlWriter::capture_session_metadata_source(
                    source,
                    &uuid.to_string(),
                )
            });
        let recorded_permission_mode = captured
            .as_ref()
            .ok()
            .and_then(|(_, _, loaded)| loaded.permission_modes.get(&uuid.to_string()).cloned());
        let mut restored_project_root = None;
        let fallback_permission_mode = recorded_permission_mode
            .as_deref()
            .filter(|mode| *mode != "plan")
            .unwrap_or(&self.inner.session_default_permission_mode);
        let replay_result = captured
            .map_err(orchestrator::resume::ResumeError::from)
            .and_then(|(path, source, loaded)| {
                restored_project_root = loaded
                    .mobile_empty_session_cwds
                    .get(&uuid.to_string())
                    .map(std::path::PathBuf::from)
                    .or_else(|| {
                        loaded
                            .messages_in_order
                            .first()
                            .map(|message| std::path::PathBuf::from(&message.cwd))
                    })
                    .or_else(|| restored_directory.clone());
                let mut replayed = if mobile_anchored_startup_only(&loaded, uuid) {
                    let profile = session::jsonl::JsonlWriter::fixed_session_profile_from_source(
                        &source,
                        &uuid.to_string(),
                    )
                    .map_err(orchestrator::resume::ResumeError::Profile)?;
                    replay_mobile_anchored_startup(
                        path,
                        source,
                        loaded,
                        uuid,
                        profile.instruction_epoch,
                    )
                } else {
                    orchestrator::resume::replay_captured_session(path, source, loaded, uuid)?
                };
                replayed.working_directory = restored_directory.clone();
                Ok(replayed)
            });
        match replay_result {
            Ok(replayed) => {
                let handle: Arc<dyn OrchestratorHandle> = self.inner.orchestrator.clone();
                let resume_plan_mode = replayed.state.plan_mode;
                let previous_permission_mode = handle
                    .permission_mode()
                    .await
                    .unwrap_or_else(|| self.inner.session_default_permission_mode.clone());
                self.restore_preferred_permission_mode(fallback_permission_mode)
                    .await?;
                let mut resume_runtime = self
                    .resume_runtime_with_model_preference(replayed.handle_runtime_snapshot())
                    .await;
                resume_runtime.lifetime_guard = Some(reservation.clone());
                resume_runtime.transcript_source = pinned_source.clone();
                if let Err(error) = handle
                    .resume_session(
                        lingxi_core::types::SessionId::from_uuid(uuid),
                        replayed.state.history.clone(),
                        replayed.last_message_uuid.map(|id| id.to_string()),
                        replayed
                            .state
                            .active_goal
                            .as_ref()
                            .map(lingxi_core::host::ActiveGoalSnapshot::from),
                        resume_runtime,
                    )
                    .await
                {
                    let _ = self
                        .restore_session_permission_mode(&previous_permission_mode)
                        .await;
                    return Err(ClientError::Internal {
                        message: format!("resume_session failed: {error}"),
                    });
                }
                if let Some(root) = restored_project_root {
                    if self.inner.mobile_linux.is_none()
                        || root.starts_with(mobile_linux_api::guest_paths::HOME)
                    {
                        self.inner.session_cwd.restore_project_root(root);
                    }
                }
                let cwd = self.session_cwd();
                self.restore_preferred_reasoning_selection().await;
                self.restore_preferred_fast_mode().await;
                {
                    if let Err(error) = handle.set_plan_mode(resume_plan_mode).await {
                        let _ = self
                            .restore_session_permission_mode(&previous_permission_mode)
                            .await;
                        return Err(ClientError::Internal {
                            message: format!("resume plan mode failed: {error}"),
                        });
                    }
                }
                self.retarget_session_writer(lingxi_core::types::SessionId::from_uuid(uuid), &cwd)
                    .await?;
                let restored_mode = handle.conversation_mode().await;
                self.inner
                    .workflow_checkpoints
                    .adopt_session(&uuid.to_string(), self.inner.task_registry.as_ref())
                    .await;
                let messages = client::adapter::lowering::lower_replayed_transcript(&replayed);
                self.event_sink
                    .emit(ClientEvent::SessionResumed {
                        session_id: uuid.to_string(),
                        mode: lower_session_mode(restored_mode.mode),
                        messages,
                    })
                    .await;
                if let Some(usage) = replayed.runtime_metadata.current_usage {
                    self.event_sink
                        .emit(client::adapter::lowering::lower_current_usage(usage))
                        .await;
                }
                self.event_sink
                    .emit(ClientEvent::StatusSnapshot {
                        snapshot: lower_status_snapshot(&handle.get_status_snapshot().await),
                    })
                    .await;
                self.emit_controls_snapshot().await;
                let _ = self.session_lifecycle_tx.send(uuid.to_string());
                Ok(())
            }
            Err(error) => {
                let is_empty = matches!(
                    &error,
                    orchestrator::resume::ResumeError::Loader(
                        session::jsonl::LoaderError::EmptyDirectory
                    )
                );
                let cwd = restored_directory
                    .as_ref()
                    .map(|path| path.to_string_lossy().into_owned())
                    .unwrap_or(cwd);
                if !is_empty || captured_empty_source.is_none() {
                    return Err(ClientError::Rejected {
                        message: format!("resume: session {session_id} not resumable: {error}"),
                    });
                }

                let handle: Arc<dyn OrchestratorHandle> = self.inner.orchestrator.clone();
                let previous_permission_mode = handle
                    .permission_mode()
                    .await
                    .unwrap_or_else(|| self.inner.session_default_permission_mode.clone());
                self.restore_preferred_permission_mode(fallback_permission_mode)
                    .await?;
                if let Err(resume_error) = handle
                    .resume_session(
                        lingxi_core::types::SessionId::from_uuid(uuid),
                        Vec::new(),
                        None,
                        None,
                        self.resume_runtime_with_model_preference(
                            lingxi_core::host::ResumeRuntimeSnapshot {
                                lifetime_guard: Some(reservation.clone()),
                                transcript_path: captured_empty_source,
                                transcript_source: pinned_source,
                                transcript_metadata: captured_empty_metadata,
                                working_directory: restored_directory,
                                ..Default::default()
                            },
                        )
                        .await,
                    )
                    .await
                {
                    let _ = self
                        .restore_session_permission_mode(&previous_permission_mode)
                        .await;
                    return Err(ClientError::Internal {
                        message: format!("resume empty session failed: {resume_error}"),
                    });
                }
                let root = restored_project_root
                    .filter(|root| {
                        self.inner.mobile_linux.is_none()
                            || root.starts_with(mobile_linux_api::guest_paths::HOME)
                    })
                    .unwrap_or_else(|| std::path::PathBuf::from(&cwd));
                self.inner.session_cwd.restore_project_root(root);
                self.restore_preferred_reasoning_selection().await;
                self.restore_preferred_fast_mode().await;
                handle
                    .set_plan_mode(recorded_permission_mode.as_deref() == Some("plan"))
                    .await
                    .map_err(|error| ClientError::Internal {
                        message: format!("resume empty session plan mode failed: {error}"),
                    })?;
                self.retarget_session_writer(lingxi_core::types::SessionId::from_uuid(uuid), &cwd)
                    .await?;
                let restored_mode = handle.conversation_mode().await;
                self.inner
                    .workflow_checkpoints
                    .adopt_session(&uuid.to_string(), self.inner.task_registry.as_ref())
                    .await;
                self.event_sink
                    .emit(ClientEvent::SessionResumed {
                        session_id: uuid.to_string(),
                        mode: lower_session_mode(restored_mode.mode),
                        messages: Vec::new(),
                    })
                    .await;
                self.emit_controls_snapshot().await;
                let _ = self.session_lifecycle_tx.send(uuid.to_string());
                Ok(())
            }
        }
    }

    fn startup_guard(
        &self,
        turn: &Arc<ActiveTurn>,
        input: Option<MobileStartupInput>,
    ) -> MobileTurnStartupGuard {
        MobileTurnStartupGuard {
            turn: turn.clone(),
            active: self.active_cancel.clone(),
            durable: self.durable_turns.clone(),
            queue: self.message_queue.clone(),
            permissions: self.inner.permission_gate.clone(),
            events: self.event_sink.clone(),
            runtime: self.runtime().handle().clone(),
            tasks: self.turn_tasks.clone(),
            input,
            armed: true,
        }
    }

    /// Reserve the connection's single turn slot without replacing its owner.
    async fn reserve_turn(&self, turn_id: Option<u64>) -> Result<Arc<ActiveTurn>, ClientError> {
        self.reserve_turn_for_session(turn_id, None, turn_id).await
    }

    async fn reserve_turn_for_session(
        &self,
        turn_id: Option<u64>,
        expected_session_id: Option<&str>,
        client_turn_id: Option<u64>,
    ) -> Result<Arc<ActiveTurn>, ClientError> {
        let mut active = self.active_cancel.lock().await;
        if active.is_some() {
            return Err(ClientError::Rejected {
                message: "a turn is already in flight".into(),
            });
        }
        let session_id = self
            .inner
            .active_session_uuid
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default();
        if expected_session_id.is_some_and(|expected| expected != session_id) {
            return Err(ClientError::Rejected {
                message: "queued mobile slash belongs to a session that is no longer active".into(),
            });
        }
        self.turn_admission
            .with_allowed(&session_id, client_turn_id, || {
                let permission_owner_id = self
                    .inner
                    .permission_gate
                    .begin_main_turn(Some(session_id.clone()), turn_id);
                let turn = Arc::new(ActiveTurn::new_owned(
                    turn_id,
                    session_id.clone(),
                    permission_owner_id,
                ));
                *active = Some(turn.clone());
                Ok(turn)
            })
    }

    /// Cooperatively cancel exactly the requested turn and wait until every
    /// owned tool/event producer has unwound. `Block` tools deliberately finish
    /// naturally; force-aborting the outer task would violate their mutation
    /// safety contract. A stale specific id is a no-op and cannot drain or
    /// otherwise disturb the current turn.
    async fn cancel_active_turn(&self, requested_turn_id: Option<u64>) -> Result<(), ClientError> {
        let session_id = self.active_session_id();
        if let Some(turn_id) = requested_turn_id {
            self.turn_admission.cancel(&session_id, turn_id);
        }
        self.cancel_active_turn_for_session(
            requested_turn_id,
            requested_turn_id.map(|_| session_id.as_str()),
        )
        .await
    }

    async fn publish_coalesced_cancellation(
        &self,
        member_ids: &[u64],
        snapshot: client::protocol::events::TurnRecoverySnapshotDto,
    ) {
        // The owner envelope is the durable group commit. Every original
        // client correlator receives that same terminal proof, including IDs
        // that never owned an independent executor or event journal.
        for member_id in member_ids {
            let mut member = snapshot.clone();
            if member.turn_id != *member_id {
                member.turn_id = *member_id;
                member.first_sequence = 0;
                member.last_sequence = 0;
            }
            self.event_sink
                .emit(ClientEvent::TurnRecoveryState { snapshot: member })
                .await;
        }
    }

    async fn cancel_active_turn_for_session(
        &self,
        requested_turn_id: Option<u64>,
        source_session: Option<&str>,
    ) -> Result<(), ClientError> {
        let active_guard = self.active_cancel.lock().await;
        let active = active_guard
            .as_ref()
            .filter(|turn| source_session.is_none_or(|session_id| turn.session_id == session_id))
            .cloned();
        let Some(turn) = active else {
            // A paused / waiting turn has no executor owner, but its durable
            // checkpoint remains cancellable. The explicit admission fence
            // prevents a matching late send from reserving after this snapshot.
            let mut cancelled_coalesced = None;
            let snapshot = if let Some(turn_id) = requested_turn_id {
                let session_id = source_session
                    .map(str::to_owned)
                    .unwrap_or_else(|| self.active_session_id());
                let was_slash_claim = self
                    .durable_turns
                    .load(&session_id, turn_id)
                    .ok()
                    .is_some_and(|checkpoint| {
                        checkpoint.queue_operation
                            == crate::mobile::turn_durability::QueueOperationKind::Slash
                            && checkpoint.state.is_none()
                            && checkpoint.queue_delivery == QueueDeliveryState::SlashClaimed
                    });
                let snapshot = if let Some((member_ids, snapshot)) = self
                    .durable_turns
                    .cancel_coalesced(&session_id, turn_id)
                    .map_err(Self::map_durable_turn_error)?
                {
                    remove_mobile_prompt_dispatches(&self.message_queue, &session_id, &member_ids)
                        .await;
                    cancelled_coalesced = Some((member_ids, snapshot));
                    None
                } else {
                    match self.durable_turns.cancel_pending(&session_id, turn_id) {
                        Ok(Some(member_ids)) => {
                            remove_mobile_prompt_dispatches(
                                &self.message_queue,
                                &session_id,
                                &member_ids,
                            )
                            .await;
                            None
                        }
                        Ok(None) => match self.durable_turns.cancel(&session_id, turn_id) {
                            Ok(snapshot) => snapshot,
                            Err(DurableTurnStoreError::NotFound { .. })
                            | Err(DurableTurnStoreError::Terminal { .. }) => None,
                            Err(error) => {
                                tracing::warn!(
                                    %error,
                                    requested_turn_id = turn_id,
                                    "mobile: failed to persist inactive explicit cancel"
                                );
                                None
                            }
                        },
                        Err(DurableTurnStoreError::NotFound { .. })
                        | Err(DurableTurnStoreError::Terminal { .. }) => None,
                        Err(error) => {
                            tracing::warn!(
                                %error,
                                requested_turn_id = turn_id,
                                "mobile: failed to persist inactive explicit cancel"
                            );
                            None
                        }
                    }
                };
                if snapshot.is_none() && was_slash_claim {
                    Some(
                        self.durable_turns
                            .cancel_unstarted_initial(&session_id, turn_id)
                            .map_err(Self::map_durable_turn_error)?,
                    )
                } else {
                    snapshot
                }
            } else {
                None
            };
            // Keep worker reservation excluded through the durable cancel and
            // queue retirement, then release before invoking the listener.
            drop(active_guard);
            if let Some((member_ids, snapshot)) = cancelled_coalesced {
                self.publish_coalesced_cancellation(&member_ids, snapshot)
                    .await;
            }
            if requested_turn_id.is_none() {
                if let Some(scheduler) = self.inner.wakeup_scheduler.get() {
                    tool_cron::cancel_dynamic_loop_on_user_abort(scheduler).await;
                }
            }
            if let Some(snapshot) = snapshot {
                self.event_sink
                    .emit(ClientEvent::TurnRecoveryState { snapshot })
                    .await;
            }
            tracing::debug!(
                requested_turn_id,
                "mobile: ignored cancel without an active turn"
            );
            return Ok(());
        };
        drop(active_guard);
        let mut cancelled_batches = Vec::new();
        if !turn.matches_cancel(requested_turn_id) {
            // Mid-turn admission binds the batch while holding this same gate.
            // Inspect that live binding before deciding which executor to unwind.
            let batch_admission_guard = turn.initial_event_gate.lock().await;
            let owner_guard = self.active_cancel.lock().await;
            if !owner_guard
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &turn))
            {
                drop(owner_guard);
                drop(batch_admission_guard);
                return Box::pin(
                    self.cancel_active_turn_for_session(requested_turn_id, source_session),
                )
                .await;
            }
            let active_batch = requested_turn_id.and_then(|requested_id| {
                let owner = self
                    .durable_turns
                    .coalesced_owner_for_member(&turn.session_id, requested_id)
                    .ok()
                    .flatten()
                    .and_then(|owner_id| self.durable_turns.load(&turn.session_id, owner_id).ok());
                owner.and_then(|owner| {
                    let batch = owner.coalesced_batch.as_ref()?;
                    let cancelling = owner.queue_delivery == QueueDeliveryState::Cancelled
                        && owner.state == Some(TurnRecoveryStateDto::Cancelled);
                    (batch.member_turn_ids.contains(&requested_id)
                        && (((owner.queue_delivery == QueueDeliveryState::CoalescedClaimed
                            || cancelling)
                            && turn
                                .mid_turn_batches
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .get(&owner.turn_id)
                                .is_some_and(|members| members.contains(&requested_id)))
                            || (turn.turn_id == Some(owner.turn_id)
                                && ((owner.queue_delivery == QueueDeliveryState::Claimed
                                    && owner.state == Some(TurnRecoveryStateDto::Running))
                                    || cancelling))))
                        .then(|| (owner.turn_id, batch.member_turn_ids.clone()))
                })
            });
            if active_batch.is_none() {
                if let Some(turn_id) = requested_turn_id {
                    if let Some((member_ids, snapshot)) = self
                        .durable_turns
                        .cancel_coalesced(&turn.session_id, turn_id)
                        .map_err(Self::map_durable_turn_error)?
                    {
                        drop(owner_guard);
                        drop(batch_admission_guard);
                        remove_mobile_prompt_dispatches(
                            &self.message_queue,
                            &turn.session_id,
                            &member_ids,
                        )
                        .await;
                        self.publish_coalesced_cancellation(&member_ids, snapshot)
                            .await;
                        return Ok(());
                    }
                    match self.durable_turns.cancel_pending(&turn.session_id, turn_id) {
                        Ok(Some(member_ids)) => {
                            remove_mobile_prompt_dispatches(
                                &self.message_queue,
                                &turn.session_id,
                                &member_ids,
                            )
                            .await;
                        }
                        Ok(None)
                        | Err(DurableTurnStoreError::NotFound { .. })
                        | Err(DurableTurnStoreError::Terminal { .. }) => {}
                        Err(error) => tracing::warn!(
                            %error,
                            requested_turn_id = turn_id,
                            "mobile: failed to persist queued prompt cancellation"
                        ),
                    }
                }
                drop(owner_guard);
                drop(batch_admission_guard);
                tracing::debug!(
                    requested_turn_id,
                    active_turn_id = turn.turn_id,
                    "mobile: ignored stale turn cancellation"
                );
                return Ok(());
            }
            // Cancel and retire this bound group while its real executor still
            // occupies the slot. Otherwise the queue watcher can claim it in
            // the gap between owner release and this Cancel resuming.
            turn.explicit_cancel.store(true, Ordering::Release);
            turn.cancel.cancel();
            let (batch_owner_id, member_ids) = active_batch.expect("active batch was selected");
            cancelled_batches.push((
                batch_owner_id,
                self.durable_turns.cancel_coalesced(
                    &turn.session_id,
                    requested_turn_id.expect("active batch has a requested member"),
                ),
            ));
            // Even if persistence reports an uncertain publication, prevent a
            // warm redispatch. Return the storage error only after the owner
            // has unwound; an explicit retry can recover every terminal proof.
            remove_mobile_prompt_dispatches(&self.message_queue, &turn.session_id, &member_ids)
                .await;
            drop(owner_guard);
            drop(batch_admission_guard);
        }

        // Trigger the owner immediately, before any foreign event callback,
        // transition, permission drain, or lifecycle-event ordering wait.
        turn.explicit_cancel.store(true, Ordering::Release);
        turn.cancel.cancel();
        let initial_event_guard = turn.initial_event_gate.lock().await;
        let finalize_claimed_bash_cancel = if let Some(turn_id) = turn.turn_id {
            self.durable_turns
                .load(&turn.session_id, turn_id)
                .ok()
                .is_some_and(|checkpoint| {
                    checkpoint.queue_operation
                        == crate::mobile::turn_durability::QueueOperationKind::Prompt
                        && checkpoint.prompt_mode == Some(PromptModeDto::Bash)
                        && checkpoint.state == Some(TurnRecoveryStateDto::Running)
                        && (checkpoint.queue_delivery == QueueDeliveryState::BashClaimed
                            || (checkpoint.queue_delivery == QueueDeliveryState::Claimed
                                && checkpoint.bash_result.is_some()))
                })
        } else {
            false
        };
        let mut cancelled_members = None;
        let mut primary_cancel_snapshot = None;
        if let Some(turn_id) = turn.turn_id {
            let checkpoint = self.durable_turns.load(&turn.session_id, turn_id).ok();
            let queued_member_ids = checkpoint
                .as_ref()
                .and_then(|checkpoint| checkpoint.coalesced_batch.as_ref())
                .map(|batch| batch.member_turn_ids.clone())
                .unwrap_or_else(|| vec![turn_id]);
            let mut primary_batch_retiring = cancelled_batches
                .iter()
                .any(|(owner_id, _)| *owner_id == turn_id);
            if !primary_batch_retiring
                && !finalize_claimed_bash_cancel
                && checkpoint.as_ref().is_some_and(|checkpoint| {
                    checkpoint
                        .coalesced_batch
                        .as_ref()
                        .is_some_and(|batch| batch.owner_turn_id == turn_id)
                })
            {
                // The queue worker can own a coalesced envelope before its
                // first row exists. Primary Stop (including legacy Cancel
                // None) must retire and later prove every original member.
                let retirement = self
                    .durable_turns
                    .cancel_coalesced(&turn.session_id, turn_id);
                if !matches!(&retirement, Ok(None)) {
                    cancelled_batches.push((turn_id, retirement));
                    primary_batch_retiring = true;
                    remove_mobile_prompt_dispatches(
                        &self.message_queue,
                        &turn.session_id,
                        &queued_member_ids,
                    )
                    .await;
                }
            }
            if !primary_batch_retiring {
                let cancel_result = if finalize_claimed_bash_cancel {
                    self.durable_turns
                        .mark_claimed_bash_cancel_pending(&turn.session_id, turn_id)
                        .map(Some)
                } else {
                    self.durable_turns.cancel(&turn.session_id, turn_id)
                };
                match cancel_result {
                    Ok(Some(snapshot)) => {
                        primary_cancel_snapshot = Some(snapshot);
                        cancelled_members = Some(queued_member_ids);
                    }
                    Ok(None) => {
                        cancelled_members = Some(queued_member_ids);
                    }
                    Err(DurableTurnStoreError::NotFound { .. }) => {}
                    Err(error) => {
                        tracing::warn!(%error, turn_id, "mobile: failed to persist explicit cancel");
                    }
                }
            }
        }
        drop(initial_event_guard);
        if let Some(member_ids) = cancelled_members {
            remove_mobile_prompt_dispatches(&self.message_queue, &turn.session_id, &member_ids)
                .await;
        }
        // An unstarted sender can still be suspended before it observes the
        // cancel token. Publish its durable terminal without waiting for that
        // startup future, and keep callback acknowledgement independent of
        // owner cleanup. Normal callbacks are joined after the owner releases.
        let primary_cancel_delivery = primary_cancel_snapshot.map(|snapshot| {
            spawn_mobile_terminal_delivery(
                self.runtime().handle(),
                self.event_sink.clone(),
                snapshot,
            )
        });

        let cancelled_permissions = if let Some(owner_id) = turn.permission_owner_id {
            self.inner.permission_gate.cancel_owner(owner_id).await
        } else {
            Vec::new()
        };
        let permission_count = cancelled_permissions.len();
        drop(cancelled_permissions);
        if !lingxi_core::host::env::background_tasks_disabled() {
            self.inner
                .task_registry
                .background_all_tasks_with_reason(
                    lingxi_core::host::task_registry::TaskBackgroundReason::TurnAbort,
                )
                .await;
        }
        self.wait_for_turn_release(&turn, true).await;
        if let Some(delivery) = primary_cancel_delivery {
            let _ = delivery.await;
        }
        let mut cancellation_error = None;
        for (_, retirement) in cancelled_batches {
            match retirement {
                Ok(Some((member_ids, snapshot))) => {
                    self.publish_coalesced_cancellation(&member_ids, snapshot)
                        .await;
                }
                Ok(None) => {}
                Err(error) => {
                    cancellation_error.get_or_insert_with(|| Self::map_durable_turn_error(error));
                }
            }
        }
        // A claimed slash has a real durable input but no public Running
        // state yet. If cancellation withdrew that private claim, publish its
        // terminal only after the owner has stopped executing it.
        if let Some(turn_id) = turn.turn_id {
            let cancelled_claim = self
                .durable_turns
                .load(&turn.session_id, turn_id)
                .ok()
                .is_some_and(|checkpoint| {
                    checkpoint.queue_operation
                        == crate::mobile::turn_durability::QueueOperationKind::Slash
                        && checkpoint.state.is_none()
                        && checkpoint.queue_delivery == QueueDeliveryState::Cancelled
                });
            if cancelled_claim {
                self.settle_cancelled_unstarted_initial(&turn.session_id, turn_id)
                    .await?;
            }
        }
        if finalize_claimed_bash_cancel {
            if let Some(turn_id) = turn.turn_id {
                match self.durable_turns.cancel(&turn.session_id, turn_id) {
                    Ok(Some(snapshot)) => {
                        self.event_sink
                            .emit(ClientEvent::TurnRecoveryState { snapshot })
                            .await;
                    }
                    Ok(None)
                    | Err(DurableTurnStoreError::NotFound { .. })
                    | Err(DurableTurnStoreError::Terminal { .. }) => {}
                    Err(error) => tracing::warn!(
                        %error,
                        turn_id,
                        "mobile: failed to finalize interrupted Bash checkpoint"
                    ),
                }
            }
        }
        // AskUserQuestion's Block resolver observes the turn cancellation
        // token and drops only its own response receiver. Remove exactly
        // those closed requests after the owner has unwound; unrelated
        // workflow questions remain parked until connection/session teardown.
        let question_count = self.ask_user_question_broker.cancel_closed().await;
        tracing::debug!(
            requested_turn_id,
            active_turn_id = turn.turn_id,
            permission_count,
            question_count,
            "mobile: waiting for cancelled turn to release its owner slot"
        );
        tracing::debug!(active_turn_id = turn.turn_id, "mobile: cancel completed");
        cancellation_error.map_or(Ok(()), Err)
    }

    /// Ask a live turn to unwind and wait until its owner slot is released.
    /// `emit_task_error` is used only for an explicit cancel; a paused turn is
    /// intentionally silent because its recovery snapshot is the authoritative
    /// boundary event.
    async fn wait_for_turn_release(&self, turn: &Arc<ActiveTurn>, emit_task_error: bool) {
        if let Some(task) = turn.take_task_handle() {
            if task.await.is_err() {
                clear_mobile_turn_slot(&self.active_cancel, &self.message_queue, turn).await;
                if let Some(owner_id) = turn.permission_owner_id {
                    self.inner.permission_gate.end_main_turn(owner_id);
                }
                turn.mark_completed();
                if emit_task_error {
                    self.event_sink
                        .emit(ClientEvent::Error {
                            kind: ErrorKindDto::Internal,
                            message: "turn task terminated unexpectedly".into(),
                        })
                        .await;
                }
            }
            // A slash wrapper may have handed ownership to a streamed driver
            // after this caller took its JoinHandle. Only completion proves
            // that the final driver and its matching slot have been released.
            turn.wait_completed().await;
        } else {
            // Another concurrent Cancel/Pause may own the JoinHandle. The
            // completion notification still gives every caller the same
            // release guarantee.
            turn.wait_completed().await;
        }
    }

    /// Quiesce the matching live turn before publishing its recoverable pause.
    /// The cancellation token is still used to stop the orchestrator, but the
    /// lifecycle listener observes `quiescing` and drops the resulting
    /// cancellation/late live events rather than exposing `Cancelled`.
    async fn pause_active_turn(&self, turn_id: u64, reason: String) -> Result<(), ClientError> {
        let active = self.active_cancel.lock().await.clone();
        let owns_live_slot = active
            .as_ref()
            .is_some_and(|turn| turn.turn_id == Some(turn_id));
        let session_id = if let Some(turn) = active.clone().filter(|_| owns_live_slot) {
            let session_id = turn.session_id.clone();
            turn.request_quiesce();
            if let Some(owner_id) = turn.permission_owner_id {
                let _ = self.inner.permission_gate.cancel_owner(owner_id).await;
            }
            self.wait_for_turn_release(&turn, false).await;
            // AskUserQuestion's Block resolver observes the turn cancellation
            // token and drops only its own response receiver. Remove exactly
            // those closed requests after the owner has unwound; unrelated
            // workflow questions still have an open receiver and remain
            // parked in the connection-scoped broker.
            let question_count = self.ask_user_question_broker.cancel_closed().await;
            tracing::debug!(
                turn_id,
                question_count,
                "mobile: cancelled closed main-turn AskUserQuestion requests before pause"
            );
            session_id
        } else {
            // A pause for a turn that does not own the live executor slot must
            // still be ANSWERED. The previous `return Ok(())` completed the
            // command while emitting nothing at all, and a client that awaits
            // the acknowledging `TurnRecoveryState` (iOS parks an untimed
            // continuation in `pauseAcknowledgements`) then waited forever.
            // Fall through to the same durable path a background pause takes:
            // it publishes the requested turn's snapshot, or maps a
            // missing/terminal checkpoint to a `ClientError` the caller can
            // observe. Nothing here touches the unrelated live turn.
            tracing::debug!(
                requested_turn_id = turn_id,
                active_turn_id = ?active.as_ref().and_then(|turn| turn.turn_id),
                "mobile: pausing a turn that does not own the live executor slot"
            );
            self.active_session_id()
        };

        // Read only after the owner has unwound. This captures all events that
        // were already in-flight before quiescence and prevents a later live
        // producer from racing the paused snapshot.
        let checkpoint = self
            .durable_turns
            .load(&session_id, turn_id)
            .map_err(Self::map_durable_turn_error)?;
        let snapshot = self
            .durable_turns
            .transition(
                &session_id,
                turn_id,
                TurnRecoveryStateDto::PausedRecoverable,
                checkpoint.safe_to_resume,
                Some(reason),
            )
            .map_err(Self::map_durable_turn_error)?;
        self.event_sink
            .emit(ClientEvent::TurnRecoveryState { snapshot })
            .await;
        Ok(())
    }

    async fn submit_slash_command(
        &self,
        raw: ClientTextDto,
        images: Vec<ImageRefDto>,
        client_turn_id: Option<u64>,
        transition: OwnedMutexGuard<()>,
        scheduled_guard: OwnedMutexGuard<()>,
    ) -> Result<(), ClientError> {
        if let Ok(raw_text) = String::from_utf16(&raw.code_units) {
            let _ = self
                .inner
                .orchestrator
                .record_prompt_suggestion_submission(&raw_text)
                .await;
        }
        let raw_source = raw.into_projection();
        // Workspace commands are explicit host navigation. They must never be
        // queued as model turns or accepted while another turn owns the session.
        if let Some(parsed) = command_api::parse_slash_command(&raw_source) {
            let name = parsed.name.string_at("").unwrap_or("");
            if matches!(name, "cd" | "add-dir") {
                let result = match parsed.raw_args_utf8().filter(|input| !input.is_empty()) {
                    Some(input) if name == "cd" => self.change_workspace_inner(input).await,
                    Some(input) => self.add_workspace_inner(input).await,
                    None => Err(ClientError::Rejected {
                        message: format!("Usage: /{name} <path>"),
                    }),
                };
                let (display, is_error) = match result {
                    Ok(()) => (
                        format!(
                            "{} {}",
                            if name == "cd" {
                                "Moved to"
                            } else {
                                "Added directory to"
                            },
                            self.session_cwd()
                        ),
                        false,
                    ),
                    Err(error) => (error.to_string(), true),
                };
                self.event_sink
                    .emit(ClientEvent::SlashCommandResult {
                        turn_id: client_turn_id,
                        display: display.into(),
                        is_error,
                    })
                    .await;
                return Ok(());
            }
        }
        self.inner.dispatcher.refresh_command_snapshot().await;
        // A queued item always remains attached to the active owner's session.
        // The loop transition guard prevents a concurrent New/Resume retarget
        // between choosing that session and durably admitting the operation.
        let active = self.active_cancel.lock().await.clone();
        if let Some(active) = active {
            if command_api::builtins::is_goal_clear_command(&raw_source) {
                // Retire the evaluator before this turn reaches its next Stop hook.
                let result = self
                    .inner
                    .dispatcher
                    .dispatch(raw_source, CancellationToken::new())
                    .await;
                use lingxi_core::host::SlashDispatchResult;
                let (display, is_error) = match &result {
                    SlashDispatchResult::Handled { display }
                    | SlashDispatchResult::Unknown { display, .. } => {
                        let is_error = matches!(&result, SlashDispatchResult::Unknown { .. });
                        (
                            ClientTextDto::from_projection(display)
                                .expect("slash command output is a text source"),
                            is_error,
                        )
                    }
                    SlashDispatchResult::Failed { diagnostic } => {
                        let display = diagnostic
                            .string_units("/message")
                            .or_else(|| diagnostic.string_units(""))
                            .map(ClientTextDto::from_code_units)
                            .unwrap_or_else(|| "command settings failed".into());
                        (display, true)
                    }
                    _ => ("Goal clear was not handled".into(), true),
                };
                self.event_sink
                    .emit(ClientEvent::SlashCommandResult {
                        turn_id: client_turn_id,
                        display,
                        is_error,
                    })
                    .await;
                return Ok(());
            }
            self.persist_and_enqueue_mobile_slash(
                &active.session_id,
                client_turn_id,
                raw_source,
                images.clone(),
            )
            .await?;
            return Ok(());
        }
        let session_id = self.active_session_id();
        if self
            .durable_turns
            .has_inactive_recovery(&session_id)
            .map_err(Self::map_durable_turn_error)?
            || !self
                .durable_turns
                .scan_pending(&session_id)
                .map_err(Self::map_durable_turn_error)?
                .is_empty()
        {
            self.persist_and_enqueue_mobile_slash(
                &session_id,
                client_turn_id,
                raw_source,
                images.clone(),
            )
            .await?;
            return Ok(());
        }

        let owner = match self.reserve_turn(client_turn_id).await {
            Ok(owner) => owner,
            Err(ClientError::Rejected { message })
                if message == crate::side_chat::TURN_CANCELLED_BEFORE_ADMISSION =>
            {
                return Err(ClientError::Rejected { message });
            }
            Err(ClientError::Rejected { .. }) => {
                if let Some(active) = self.active_cancel.lock().await.clone() {
                    self.persist_and_enqueue_mobile_slash(
                        &active.session_id,
                        client_turn_id,
                        raw_source,
                        images.clone(),
                    )
                    .await?;
                    return Ok(());
                }
                return Err(ClientError::Rejected {
                    message: "a turn is already in flight".into(),
                });
            }
            Err(error) => return Err(error),
        };
        let mut startup = self.startup_guard(
            &owner,
            Some(MobileStartupInput::Slash {
                raw: raw_source.clone(),
                images: images.clone(),
            }),
        );
        #[cfg(test)]
        {
            let gate = self
                .reserve_test_gate
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            wait_for_turn_test_gate(gate, client_turn_id).await;
        }
        let initial_event_guard = owner.initial_event_gate.lock().await;
        let checkpoint =
            match self
                .turn_admission
                .with_allowed(&owner.session_id, client_turn_id, || {
                    self.durable_turns
                        .admit_queued_slash(
                            &owner.session_id,
                            client_turn_id,
                            client_turn_id,
                            raw_source.clone(),
                            images.clone(),
                        )
                        .map_err(Self::map_durable_turn_error)
                }) {
                Ok(checkpoint) => checkpoint,
                Err(error) => {
                    if matches!(&error, ClientError::Rejected { message }
                        if message == crate::side_chat::TURN_CANCELLED_BEFORE_ADMISSION)
                    {
                        // The owner was reserved before cancellation won. The
                        // actual slash input is available, so persist and
                        // settle it instead of claiming it was never admitted.
                        let result = match self.durable_turns.admit_queued_slash(
                            &owner.session_id,
                            client_turn_id,
                            client_turn_id,
                            raw_source.clone(),
                            images.clone(),
                        ) {
                            Ok(checkpoint) => {
                                self.settle_cancelled_unstarted_initial(
                                    &owner.session_id,
                                    checkpoint.turn_id,
                                )
                                .await
                            }
                            Err(error) => Err(Self::map_durable_turn_error(error)),
                        };
                        drop(initial_event_guard);
                        self.release_unspawned_turn(&owner).await;
                        return result;
                    }
                    drop(initial_event_guard);
                    self.release_unspawned_turn(&owner).await;
                    return Err(error);
                }
            };
        #[cfg(test)]
        {
            let gate = self
                .queue_test_gate
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            wait_for_turn_test_gate(gate, client_turn_id).await;
        }
        let claim_result = if owner.cancel.is_cancelled() {
            Err(ClientError::Rejected {
                message: crate::side_chat::TURN_CANCELLED_BEFORE_ADMISSION.into(),
            })
        } else {
            self.turn_admission
                .with_allowed(&owner.session_id, client_turn_id, || {
                    self.durable_turns
                        .claim_queued_slash(&owner.session_id, checkpoint.turn_id)
                        .map_err(Self::map_durable_turn_error)
                })
        };
        let claimed = match claim_result {
            Ok(checkpoint) => checkpoint,
            Err(error) => {
                if matches!(&error, ClientError::Rejected { message }
                    if message == crate::side_chat::TURN_CANCELLED_BEFORE_ADMISSION)
                {
                    let result = self
                        .settle_cancelled_unstarted_initial(&owner.session_id, checkpoint.turn_id)
                        .await;
                    drop(initial_event_guard);
                    self.release_unspawned_turn(&owner).await;
                    return result;
                }
                drop(initial_event_guard);
                self.release_unspawned_turn(&owner).await;
                return Err(error);
            }
        };
        drop(initial_event_guard);
        self.cancel_reason.reset();
        self.message_queue
            .register_active_turn(owner.cancel.clone())
            .await;
        // Admission and durable claim are complete. As for an ordinary
        // SendPrompt, Cron may inspect this session again, where the active
        // owner makes a concurrent scheduled turn report busy. Do not keep
        // the startup gate while an arbitrary slash dispatcher is executing.
        drop(scheduled_guard);
        drop(transition);
        #[cfg(test)]
        {
            let gate = self
                .initial_event_test_gate
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            wait_for_turn_test_gate(gate, client_turn_id).await;
        }
        let execution_images = claimed.images.clone();
        let result = self
            .execute_owned_slash(raw_source, client_turn_id, owner, claimed, execution_images)
            .await;
        startup.disarm();
        result
    }

    async fn persist_and_enqueue_mobile_slash(
        &self,
        session_id: &str,
        client_turn_id: Option<u64>,
        raw: Utf16JsonProjection,
        images: Vec<ImageRefDto>,
    ) -> Result<(), ClientError> {
        let checkpoint =
            self.turn_admission
                .with_allowed(session_id, client_turn_id, || {
                    match self.durable_turns.admit_queued_slash(
                        session_id,
                        client_turn_id,
                        client_turn_id,
                        raw.clone(),
                        images.clone(),
                    ) {
                        Ok(checkpoint) => Ok(checkpoint),
                        Err(DurableTurnStoreError::AlreadyExists { .. }) => {
                            let Some(turn_id) = client_turn_id else {
                                return Err(ClientError::Internal {
                        message: "mobile slash operation id collided without a client turn id"
                            .into(),
                    });
                            };
                            let existing = self
                                .durable_turns
                                .load(session_id, turn_id)
                                .map_err(Self::map_durable_turn_error)?;
                            if existing.queue_operation != QueueOperationKind::Slash
                                || existing.prompt != raw
                                || existing.images != images
                                || existing.original_client_turn_id != client_turn_id
                            {
                                return Err(ClientError::Internal {
                                    message: format!(
                            "mobile slash turn id {turn_id} was reused for different input"
                        ),
                                });
                            }
                            Ok(existing)
                        }
                        Err(error) => Err(Self::map_durable_turn_error(error)),
                    }
                })?;
        if checkpoint.queue_delivery == QueueDeliveryState::Pending && checkpoint.state.is_none() {
            enqueue_mobile_slash_dispatch(&self.message_queue, session_id, &checkpoint).await;
        }
        Ok(())
    }

    async fn run_queued_mobile_slash(
        &self,
        session_id: &str,
        turn_id: u64,
    ) -> Result<(), ClientError> {
        let transition = self.loop_transition.lock().await;
        let checkpoint = match self.durable_turns.load(session_id, turn_id) {
            Ok(checkpoint)
                if checkpoint.queue_operation == QueueOperationKind::Slash
                    && checkpoint.queue_delivery == QueueDeliveryState::Pending
                    && checkpoint.state.is_none() =>
            {
                checkpoint
            }
            Ok(_)
            | Err(DurableTurnStoreError::NotFound { .. })
            | Err(DurableTurnStoreError::Terminal { .. }) => {
                remove_mobile_prompt_dispatches(&self.message_queue, session_id, &[turn_id]).await;
                return Ok(());
            }
            Err(error) => return Err(Self::map_durable_turn_error(error)),
        };
        if self
            .durable_turns
            .has_inactive_recovery(session_id)
            .map_err(Self::map_durable_turn_error)?
        {
            enqueue_mobile_slash_dispatch(&self.message_queue, session_id, &checkpoint).await;
            return Ok(());
        }
        let owner = match self
            .reserve_turn_for_session(
                Some(turn_id),
                Some(session_id),
                checkpoint.original_client_turn_id,
            )
            .await
        {
            Ok(owner) => owner,
            Err(ClientError::Rejected { .. }) => {
                if self.active_cancel.lock().await.is_some() {
                    enqueue_mobile_slash_dispatch(&self.message_queue, session_id, &checkpoint)
                        .await;
                } else {
                    remove_mobile_prompt_dispatches(&self.message_queue, session_id, &[turn_id])
                        .await;
                }
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let mut startup = self.startup_guard(&owner, None);
        let claimed = match self.durable_turns.claim_queued_slash(session_id, turn_id) {
            Ok(checkpoint) => checkpoint,
            Err(DurableTurnStoreError::Terminal { .. })
            | Err(DurableTurnStoreError::NotFound { .. }) => {
                self.release_unspawned_turn(&owner).await;
                return Ok(());
            }
            Err(error) => {
                self.release_unspawned_turn(&owner).await;
                return Err(Self::map_durable_turn_error(error));
            }
        };
        self.cancel_reason.reset();
        self.message_queue
            .register_active_turn(owner.cancel.clone())
            .await;
        drop(transition);
        #[cfg(test)]
        {
            let gate = self
                .initial_event_test_gate
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            wait_for_turn_test_gate(gate, checkpoint.original_client_turn_id).await;
        }
        let execution_images = claimed.images.clone();
        let result = self
            .execute_owned_slash(
                checkpoint.prompt,
                checkpoint.original_client_turn_id,
                owner,
                claimed,
                execution_images,
            )
            .await;
        startup.disarm();
        result
    }

    async fn run_queued_mobile_bash(
        &self,
        session_id: &str,
        turn_id: u64,
    ) -> Result<(), ClientError> {
        let transition = self.loop_transition.lock().await;
        let checkpoint = match self.durable_turns.load(session_id, turn_id) {
            Ok(checkpoint) if checkpoint.is_pending_mobile_bash() => checkpoint,
            Ok(_)
            | Err(DurableTurnStoreError::NotFound { .. })
            | Err(DurableTurnStoreError::Terminal { .. }) => {
                remove_mobile_prompt_dispatches(&self.message_queue, session_id, &[turn_id]).await;
                return Ok(());
            }
            Err(error) => return Err(Self::map_durable_turn_error(error)),
        };
        if self
            .durable_turns
            .has_inactive_recovery(session_id)
            .map_err(Self::map_durable_turn_error)?
        {
            enqueue_mobile_prompt_dispatch(&self.message_queue, session_id, &checkpoint).await;
            return Ok(());
        }
        let owner = match self
            .reserve_turn_for_session(
                Some(turn_id),
                Some(session_id),
                checkpoint.original_client_turn_id,
            )
            .await
        {
            Ok(owner) => owner,
            Err(ClientError::Rejected { .. }) => {
                if self.active_cancel.lock().await.is_some() {
                    enqueue_mobile_prompt_dispatch(&self.message_queue, session_id, &checkpoint)
                        .await;
                } else {
                    // The checkpoint belongs to a session that was retargeted
                    // while this marker was in the volatile queue. Keep the
                    // durable pending record for a later resume, but do not
                    // dispatch it under the new session owner.
                    remove_mobile_prompt_dispatches(&self.message_queue, session_id, &[turn_id])
                        .await;
                }
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let mut startup = self.startup_guard(&owner, None);
        if let Err(error) = self
            .ensure_reserved_session_identity(&owner.session_id)
            .await
        {
            self.release_unspawned_turn(&owner).await;
            enqueue_mobile_prompt_dispatch(&self.message_queue, session_id, &checkpoint).await;
            return Err(error);
        }
        let should_query = self.mobile_bash_respond_to_command();
        let claimed = match self
            .durable_turns
            .claim_queued_bash(session_id, turn_id, should_query)
        {
            Ok(checkpoint) => checkpoint,
            Err(DurableTurnStoreError::Terminal { .. })
            | Err(DurableTurnStoreError::NotFound { .. }) => {
                self.release_unspawned_turn(&owner).await;
                remove_mobile_prompt_dispatches(&self.message_queue, session_id, &[turn_id]).await;
                return Ok(());
            }
            Err(error) => {
                self.release_unspawned_turn(&owner).await;
                return Err(Self::map_durable_turn_error(error));
            }
        };
        self.prepare_mobile_bash_owner(&owner, &claimed).await;
        drop(transition);
        self.spawn_mobile_bash_turn(owner, claimed);
        startup.disarm();
        Ok(())
    }

    async fn execute_owned_slash(
        &self,
        raw: Utf16JsonProjection,
        client_turn_id: Option<u64>,
        owner: Arc<ActiveTurn>,
        checkpoint: crate::mobile::turn_durability::DurableTurnCheckpoint,
        images: Vec<ImageRefDto>,
    ) -> Result<(), ClientError> {
        let handle =
            automation::MobileCronBorrow(Some(self.self_weak.upgrade().ok_or_else(|| {
                ClientError::Internal {
                    message: "mobile engine is shutting down".into(),
                }
            })?));
        let task_owner = owner.clone();
        let (result_tx, result_rx) = tokio::sync::oneshot::channel();
        let task = self
            .runtime()
            .spawn(self.turn_tasks.track_future(async move {
                let cleanup_owner = task_owner.clone();
                let result = handle
                    .execute_claimed_slash(raw, client_turn_id, task_owner, checkpoint, images)
                    .await;
                if result.is_err() && !cleanup_owner.completed.load(Ordering::Acquire) {
                    handle.release_unspawned_turn(&cleanup_owner).await;
                }
                let _ = result_tx.send(result);
            }));
        owner.set_task_handle(task);
        result_rx.await.map_err(|error| ClientError::Internal {
            message: format!("mobile slash owner terminated: {error}"),
        })?
    }

    async fn execute_claimed_slash(
        &self,
        raw: Utf16JsonProjection,
        client_turn_id: Option<u64>,
        owner: Arc<ActiveTurn>,
        checkpoint: crate::mobile::turn_durability::DurableTurnCheckpoint,
        images: Vec<ImageRefDto>,
    ) -> Result<(), ClientError> {
        if owner.cancel.is_cancelled() {
            let result = self
                .settle_interrupted_slash_owner(&owner, checkpoint.turn_id)
                .await;
            self.release_unspawned_turn(&owner).await;
            return result;
        }
        let before = self.capture_slash_authority().await;
        let builtin_model =
            command_api::parse_slash_command(&raw).and_then(|parsed| {
                let model_selection = trim_model_source_text(&parsed.raw_args);
                let raw_args = model_selection.string_at("").unwrap_or_default().to_owned();
                (parsed.name.string_at("") == Some("model") && !raw_args.trim().is_empty())
                    .then_some((parsed, raw_args, model_selection))
            });
        if let Some((parsed, raw_model_args, model_selection)) = builtin_model {
            let is_builtin = self
                .inner
                .slash_registry
                .read()
                .await
                .resolve(&parsed.name)
                .is_some_and(|command| {
                    command.source == command_api::model::CommandSource::Builtin
                });
            if is_builtin {
                let result = async {
                    let listings = self.inner.orchestrator.list_model_listings().await;
                    let (source, route_hint) =
                        split_model_selection_source(model_selection.clone(), &listings);
                    let model = source.string_at("").unwrap_or(&raw_model_args).to_owned();
                    let selected = self
                        .switch_model_and_remember(
                            lingxi_core::host::ModelSelectionRequest::Select {
                                source,
                                route_hint,
                                origin: lingxi_core::host::ModelSelectionOrigin::Command,
                                validation:
                                    lingxi_core::host::ModelValidationMode::SlashOuterRaceDetached,
                            },
                        )
                        .await?;
                    Ok::<_, ClientError>((model, selected))
                }
                .await;
                match result {
                    Ok((model, selected)) => {
                        self.restore_preferred_reasoning_selection().await;
                        self.event_sink
                            .emit(ClientEvent::SlashCommandResult {
                                turn_id: client_turn_id,
                                display: format!("Switched to model: {model}").into(),
                                is_error: false,
                            })
                            .await;
                        self.event_sink
                            .emit(ClientEvent::ModelChanged {
                                model: selected,
                                model_source: lower_model_source(
                                    self.inner
                                        .orchestrator
                                        .get_status_snapshot()
                                        .await
                                        .model_source
                                        .as_ref(),
                                ),
                            })
                            .await;
                        self.emit_controls_snapshot().await;
                    }
                    Err(error) => {
                        self.event_sink
                            .emit(ClientEvent::SlashCommandResult {
                                turn_id: client_turn_id,
                                display: format!("Could not switch model: {error}").into(),
                                is_error: true,
                            })
                            .await;
                    }
                }
                self.finish_local_slash(&owner, checkpoint.turn_id, &before)
                    .await?;
                return Ok(());
            }
        }

        let dispatch = self
            .inner
            .dispatcher
            .dispatch(raw.clone(), owner.cancel.clone());
        let result = lingxi_core::host::goal::with_native_goal_trust_prompt(dispatch).await;
        if owner.cancel.is_cancelled() {
            let result = self
                .settle_interrupted_slash_owner(&owner, checkpoint.turn_id)
                .await;
            self.release_unspawned_turn(&owner).await;
            return result;
        }
        match result {
            lingxi_core::host::SlashDispatchResult::RunAsTurn { prompt } => {
                let initial_event_guard = owner.initial_event_gate.lock().await;
                if owner.cancel.is_cancelled() {
                    let result = self
                        .settle_interrupted_slash_owner(&owner, checkpoint.turn_id)
                        .await;
                    drop(initial_event_guard);
                    self.release_unspawned_turn(&owner).await;
                    return result;
                }
                let checkpoint = match self.durable_turns.prepare_claimed_slash_turn(
                    &owner.session_id,
                    checkpoint.turn_id,
                    prompt.clone(),
                    None,
                ) {
                    Ok(checkpoint) => checkpoint,
                    Err(error) => {
                        drop(initial_event_guard);
                        self.release_unspawned_turn(&owner).await;
                        return Err(Self::map_durable_turn_error(error));
                    }
                };
                let published = self
                    .publish_initial_slash_running(&owner, &checkpoint)
                    .await;
                drop(initial_event_guard);
                if !matches!(published, Ok(true)) {
                    self.release_unspawned_turn(&owner).await;
                    return published.map(|_| ());
                }
                let after = self.capture_slash_authority().await;
                if let Err(error) = self.emit_slash_authority_changes(&before, &after).await {
                    self.release_unspawned_turn(&owner).await;
                    return Err(error);
                }
                let queued_inputs = match checkpoint.initial_prompt_inputs() {
                    Ok(inputs) => inputs,
                    Err(error) => {
                        self.release_unspawned_turn(&owner).await;
                        return Err(Self::map_durable_turn_error(error));
                    }
                };
                self.start_streaming_turn_inner(
                    prompt,
                    None,
                    images,
                    Some(checkpoint.turn_id),
                    checkpoint.original_client_turn_id,
                    false,
                    false,
                    Some(queued_inputs),
                    None,
                    Some(owner),
                )
                .await
            }
            lingxi_core::host::SlashDispatchResult::RunSkillAsTurn {
                command,
                body,
                hook_messages,
                skill,
            } => {
                let skill_prompt =
                    DurableSkillPrompt::new(command.clone(), body, hook_messages, skill);
                let initial_event_guard = owner.initial_event_gate.lock().await;
                if owner.cancel.is_cancelled() {
                    let result = self
                        .settle_interrupted_slash_owner(&owner, checkpoint.turn_id)
                        .await;
                    drop(initial_event_guard);
                    self.release_unspawned_turn(&owner).await;
                    return result;
                }
                let checkpoint = match self.durable_turns.prepare_claimed_slash_turn(
                    &owner.session_id,
                    checkpoint.turn_id,
                    command.clone(),
                    Some(skill_prompt.clone()),
                ) {
                    Ok(checkpoint) => checkpoint,
                    Err(error) => {
                        drop(initial_event_guard);
                        self.release_unspawned_turn(&owner).await;
                        return Err(Self::map_durable_turn_error(error));
                    }
                };
                let published = self
                    .publish_initial_slash_running(&owner, &checkpoint)
                    .await;
                drop(initial_event_guard);
                if !matches!(published, Ok(true)) {
                    self.release_unspawned_turn(&owner).await;
                    return published.map(|_| ());
                }
                let after = self.capture_slash_authority().await;
                if let Err(error) = self.emit_slash_authority_changes(&before, &after).await {
                    self.release_unspawned_turn(&owner).await;
                    return Err(error);
                }
                let queued_inputs = match checkpoint.initial_prompt_inputs() {
                    Ok(inputs) => inputs,
                    Err(error) => {
                        self.release_unspawned_turn(&owner).await;
                        return Err(Self::map_durable_turn_error(error));
                    }
                };
                self.start_streaming_turn_inner(
                    command,
                    None,
                    Vec::new(),
                    Some(checkpoint.turn_id),
                    checkpoint.original_client_turn_id,
                    false,
                    false,
                    Some(queued_inputs),
                    Some(skill_prompt),
                    Some(owner),
                )
                .await
            }
            lingxi_core::host::SlashDispatchResult::Handled { display } => {
                self.event_sink
                    .emit(ClientEvent::SlashCommandResult {
                        turn_id: client_turn_id,
                        display: ClientTextDto::from_projection(&display)
                            .expect("slash command output is a text source"),
                        is_error: false,
                    })
                    .await;
                self.finish_local_slash(&owner, checkpoint.turn_id, &before)
                    .await
            }
            lingxi_core::host::SlashDispatchResult::Unknown { display, .. } => {
                self.event_sink
                    .emit(ClientEvent::SlashCommandResult {
                        turn_id: client_turn_id,
                        display: ClientTextDto::from_projection(&display)
                            .expect("slash command output is a text source"),
                        is_error: true,
                    })
                    .await;
                self.finish_local_slash(&owner, checkpoint.turn_id, &before)
                    .await
            }
            lingxi_core::host::SlashDispatchResult::Failed { diagnostic } => {
                let display = diagnostic
                    .string_units("/message")
                    .or_else(|| diagnostic.string_units(""))
                    .map(ClientTextDto::from_code_units)
                    .unwrap_or_else(|| "command settings failed".into());
                self.event_sink
                    .emit(ClientEvent::SlashCommandResult {
                        turn_id: client_turn_id,
                        display,
                        is_error: true,
                    })
                    .await;
                self.finish_local_slash(&owner, checkpoint.turn_id, &before)
                    .await
            }
            lingxi_core::host::SlashDispatchResult::ParseFailure { input: _ } => {
                self.event_sink
                    .emit(ClientEvent::SlashCommandResult {
                        turn_id: client_turn_id,
                        display: "Commands are in the form `/command [args]`".into(),
                        is_error: false,
                    })
                    .await;
                self.finish_local_slash(&owner, checkpoint.turn_id, &before)
                    .await
            }
            lingxi_core::host::SlashDispatchResult::NotASlashCommand => {
                self.event_sink
                    .emit(ClientEvent::SlashCommandResult {
                        turn_id: client_turn_id,
                        display: ClientTextDto::from_code_units(
                            "not a slash command: "
                                .encode_utf16()
                                .chain(raw.string_units("").expect("slash input is text"))
                                .collect(),
                        ),
                        is_error: true,
                    })
                    .await;
                self.finish_local_slash(&owner, checkpoint.turn_id, &before)
                    .await
            }
        }
    }

    /// The caller holds this owner's initial-event gate through the checkpoint
    /// transition and publication; no model or tool execution is held by it.
    async fn publish_initial_slash_running(
        &self,
        owner: &Arc<ActiveTurn>,
        checkpoint: &crate::mobile::turn_durability::DurableTurnCheckpoint,
    ) -> Result<bool, ClientError> {
        #[cfg(test)]
        {
            let gate = self
                .slash_running_test_gate
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            wait_for_turn_test_gate(gate, checkpoint.original_client_turn_id).await;
        }
        if owner.cancel.is_cancelled() {
            if owner.is_quiescing() && !owner.explicit_cancel.load(Ordering::Acquire) {
                // A pause owns this cancellation token. Keep the real Running
                // checkpoint recoverable for pause_active_turn to transition.
                return Ok(false);
            }
            if let Some(snapshot) = self
                .durable_turns
                .cancel(&owner.session_id, checkpoint.turn_id)
                .map_err(Self::map_durable_turn_error)?
            {
                deliver_mobile_terminal(self.runtime().handle(), self.event_sink.clone(), snapshot);
            }
            return Ok(false);
        }
        Ok(emit_mobile_initial_event(
            &self.event_sink,
            owner,
            ClientEvent::TurnRecoveryState {
                snapshot: checkpoint.snapshot(),
            },
        )
        .await)
    }

    async fn finish_local_slash(
        &self,
        owner: &Arc<ActiveTurn>,
        checkpoint_turn_id: u64,
        before: &SlashAuthoritySnapshot,
    ) -> Result<(), ClientError> {
        let after = self.capture_slash_authority().await;
        let authority_result = self.emit_slash_authority_changes(before, &after).await;
        let initial_event_guard = owner.initial_event_gate.lock().await;
        let completion_result = if owner.cancel.is_cancelled() {
            self.settle_interrupted_slash_owner(owner, checkpoint_turn_id)
                .await
        } else {
            self.durable_turns
                .complete_claimed_slash(&owner.session_id, checkpoint_turn_id, None)
                .map_err(Self::map_durable_turn_error)
        };
        drop(initial_event_guard);
        self.release_unspawned_turn(owner).await;
        authority_result?;
        completion_result
    }

    async fn release_unspawned_turn(&self, owner: &Arc<ActiveTurn>) {
        clear_mobile_turn_slot(&self.active_cancel, &self.message_queue, owner).await;
        if let Some(permission_owner_id) = owner.permission_owner_id {
            self.inner
                .permission_gate
                .end_main_turn(permission_owner_id);
        }
        owner.mark_completed();
    }

    async fn settle_cancelled_unstarted_initial(
        &self,
        session_id: &str,
        turn_id: u64,
    ) -> Result<(), ClientError> {
        let snapshot = self
            .durable_turns
            .cancel_unstarted_initial(session_id, turn_id)
            .map_err(Self::map_durable_turn_error)?;
        deliver_mobile_terminal(self.runtime().handle(), self.event_sink.clone(), snapshot);
        Ok(())
    }

    async fn settle_interrupted_slash_owner(
        &self,
        owner: &Arc<ActiveTurn>,
        turn_id: u64,
    ) -> Result<(), ClientError> {
        if owner.is_quiescing() && !owner.explicit_cancel.load(Ordering::Acquire) {
            // A pre-Running claimed slash cannot be cold resumed by the
            // existing pause contract. Preserve the real claim and let Pause
            // report that state instead of inventing an explicit Stop.
            return Ok(());
        }
        self.settle_cancelled_unstarted_initial(&owner.session_id, turn_id)
            .await
    }

    /// Start one streamed turn and release its slot on every normal return path
    /// (success, orchestrator error, or cancellation). Pointer ownership keeps a
    /// finishing task from clearing a newer reservation.
    async fn start_streaming_turn(
        &self,
        text: Utf16JsonProjection,
        prompt_mode: Option<PromptModeDto>,
        images: Vec<ImageRefDto>,
        turn_id: Option<u64>,
        queue_if_busy: bool,
    ) -> Result<(), ClientError> {
        self.start_streaming_turn_inner(
            text,
            prompt_mode,
            images,
            turn_id,
            turn_id,
            true,
            queue_if_busy,
            None,
            None,
            None,
        )
        .await
    }

    async fn start_mobile_bash_turn(
        &self,
        command: Utf16JsonProjection,
        images: Vec<ImageRefDto>,
        client_turn_id: Option<u64>,
        transition: OwnedMutexGuard<()>,
    ) -> Result<(), ClientError> {
        if let Some(active) = self.active_cancel.lock().await.clone() {
            self.persist_and_enqueue_mobile_prompt(
                &active.session_id,
                None,
                client_turn_id,
                client_turn_id,
                command,
                Some(PromptModeDto::Bash),
                images,
            )
            .await?;
            drop(transition);
            return Ok(());
        }

        let session_id = self.active_session_id();
        if self
            .durable_turns
            .has_inactive_recovery(&session_id)
            .map_err(Self::map_durable_turn_error)?
            || !self
                .durable_turns
                .scan_pending(&session_id)
                .map_err(Self::map_durable_turn_error)?
                .is_empty()
        {
            self.persist_and_enqueue_mobile_prompt(
                &session_id,
                None,
                client_turn_id,
                client_turn_id,
                command,
                Some(PromptModeDto::Bash),
                images,
            )
            .await?;
            drop(transition);
            return Ok(());
        }

        let admitted = self
            .turn_admission
            .with_allowed(&session_id, client_turn_id, || {
                self.durable_turns
                    .admit_queued_prompt(
                        &session_id,
                        client_turn_id,
                        client_turn_id,
                        command,
                        Some(PromptModeDto::Bash),
                        images,
                    )
                    .map_err(Self::map_durable_turn_error)
            })?;
        #[cfg(test)]
        {
            let gate = self
                .queue_test_gate
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            wait_for_turn_test_gate(gate, client_turn_id).await;
        }
        let owner = match self
            .reserve_turn_for_session(Some(admitted.turn_id), Some(&session_id), client_turn_id)
            .await
        {
            Ok(owner) => owner,
            Err(error) => {
                if self
                    .turn_admission
                    .with_allowed(&session_id, client_turn_id, || Ok(()))
                    .is_err()
                {
                    // This Bash input was already durably admitted before the
                    // cancellation; it is not a no-admission rejection.
                    return self
                        .settle_cancelled_unstarted_initial(&session_id, admitted.turn_id)
                        .await;
                }
                if let Some(active) = self.active_cancel.lock().await.clone() {
                    if active.session_id == session_id {
                        enqueue_mobile_prompt_dispatch(&self.message_queue, &session_id, &admitted)
                            .await;
                        drop(transition);
                        return Ok(());
                    }
                }
                let _ = self
                    .durable_turns
                    .cancel_pending(&session_id, admitted.turn_id);
                return Err(error);
            }
        };
        let mut startup = self.startup_guard(&owner, None);
        if let Err(error) = self
            .ensure_reserved_session_identity(&owner.session_id)
            .await
        {
            let _ = self
                .durable_turns
                .cancel_pending(&owner.session_id, admitted.turn_id);
            self.release_unspawned_turn(&owner).await;
            return Err(error);
        }
        let should_query = self.mobile_bash_respond_to_command();
        let claimed =
            match self
                .turn_admission
                .with_allowed(&owner.session_id, client_turn_id, || {
                    self.durable_turns
                        .claim_queued_bash(&owner.session_id, admitted.turn_id, should_query)
                        .map_err(Self::map_durable_turn_error)
                }) {
                Ok(checkpoint) => checkpoint,
                Err(error) => {
                    if matches!(&error, ClientError::Rejected { message }
                    if message == crate::side_chat::TURN_CANCELLED_BEFORE_ADMISSION)
                    {
                        let result = self
                            .settle_cancelled_unstarted_initial(&owner.session_id, admitted.turn_id)
                            .await;
                        self.release_unspawned_turn(&owner).await;
                        return result;
                    }
                    self.release_unspawned_turn(&owner).await;
                    return Err(error);
                }
            };
        self.prepare_mobile_bash_owner(&owner, &claimed).await;
        drop(transition);
        self.spawn_mobile_bash_turn(owner, claimed);
        startup.disarm();
        Ok(())
    }

    fn mobile_bash_respond_to_command(&self) -> bool {
        self.settings
            .as_ref()
            .and_then(|settings| settings.snapshot().ok())
            .and_then(|snapshot| {
                snapshot
                    .effective_source
                    .at_pointer("/respondToBashCommands")
                    .and_then(|value| value.as_bool())
            })
            .unwrap_or(true)
    }

    async fn prepare_mobile_bash_owner(
        &self,
        owner: &Arc<ActiveTurn>,
        checkpoint: &crate::mobile::turn_durability::DurableTurnCheckpoint,
    ) {
        self.cancel_reason.reset();
        if let Some(state) = self
            .inner
            .wakeup_scheduler
            .get()
            .and_then(|scheduler| scheduler.loop_runtime())
        {
            state.take_in_flight_prompt();
            state.invalidate_noop_streak();
        }
        self.inner.orchestrator.turn_span().reset();
        self.message_queue
            .register_active_turn(owner.cancel.clone())
            .await;
        self.inner.message_output.reset_message_buffer().await;
        #[cfg(test)]
        {
            let gate = self
                .initial_event_test_gate
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            wait_for_turn_test_gate(gate, checkpoint.original_client_turn_id).await;
        }
        let _initial_event_guard = owner.initial_event_gate.lock().await;
        if owner.cancel.is_cancelled() {
            // The claimed Bash task is still spawned below so its established
            // cancellation path can settle the real interrupted checkpoint.
            return;
        }
        if emit_mobile_initial_event(
            &self.event_sink,
            owner,
            ClientEvent::TurnRecoveryState {
                snapshot: checkpoint.snapshot(),
            },
        )
        .await
        {
            emit_mobile_initial_event(
                &self.event_sink,
                owner,
                ClientEvent::TurnStarted {
                    turn_id: Some(checkpoint.turn_id),
                },
            )
            .await;
        }
    }

    fn spawn_mobile_bash_turn(
        &self,
        owner: Arc<ActiveTurn>,
        claimed: crate::mobile::turn_durability::DurableTurnCheckpoint,
    ) {
        let orchestrator = self.inner.orchestrator.clone();
        let durable_turns = self.durable_turns.clone();
        let sink = self.event_sink.clone();
        let active_cancel = self.active_cancel.clone();
        let message_output = self.inner.message_output.clone();
        let permission_gate = self.inner.permission_gate.clone();
        let message_queue = self.message_queue.clone();
        let task_turn = owner.clone();
        let loop_scheduler = self.inner.wakeup_scheduler.get().cloned();
        let cancel_reason = self.cancel_reason.clone();
        let task = self
            .runtime()
            .spawn(self.turn_tasks.track_future(async move {
                let shell_result = if task_turn.cancel.is_cancelled() {
                    DurableBashResult {
                        stdout: String::new(),
                        stderr: String::new(),
                        exit_code: 130,
                        interrupted: true,
                    }
                } else {
                    execute_mobile_bash_tool(
                        &orchestrator,
                        &claimed.prompt,
                        task_turn.cancel.clone(),
                    )
                    .await
                };
                let still_should_query = claimed.bash_should_query.unwrap_or(true)
                    && !task_turn.cancel.is_cancelled()
                    && !shell_result.interrupted;
                match durable_turns.prepare_claimed_bash_turn(
                    &task_turn.session_id,
                    claimed.turn_id,
                    shell_result,
                    still_should_query,
                ) {
                    Ok(checkpoint) => {
                        sink.emit(ClientEvent::TurnRecoveryState {
                            snapshot: checkpoint.snapshot(),
                        })
                        .await;
                        let checkpoint = durable_turns
                            .load(&task_turn.session_id, checkpoint.turn_id)
                            .unwrap_or(checkpoint);
                        match checkpoint.queued_prompt_inputs(&durable_turns) {
                            Ok(mut inputs) => {
                                if task_turn.cancel.is_cancelled() {
                                    for input in &mut inputs {
                                        if input.prompt_ingress_kind
                                            == Some(orchestrator::PromptIngressKind::DirectBash)
                                        {
                                            input.skip_model_query = true;
                                        }
                                    }
                                }
                                let append_only_direct_bash = inputs
                                    .iter()
                                    .any(|input| input.skip_model_query)
                                    && inputs.iter().any(|input| {
                                        input.prompt_ingress_kind
                                            == Some(orchestrator::PromptIngressKind::DirectBash)
                                    })
                                    && inputs.iter().filter(|input| !input.is_meta).all(|input| {
                                        input.skip_model_query
                                            && input.prompt_ingress_kind
                                                == Some(orchestrator::PromptIngressKind::DirectBash)
                                    });
                                let append_cancel = if task_turn.cancel.is_cancelled() {
                                    append_only_direct_bash.then(CancellationToken::new)
                                } else {
                                    Some(task_turn.cancel.clone())
                                };
                                if let Some(append_cancel) = append_cancel {
                                    if let Err(error) = orchestrator
                                        .run_queued_prompt_batch(inputs, append_cancel)
                                        .await
                                    {
                                        message_output.reset_message_buffer().await;
                                        sink.emit(client::adapter::map_orchestrator_error(&error))
                                            .await;
                                    }
                                }
                            }
                            Err(error) => {
                                sink.emit(ClientEvent::Error {
                                    kind: ErrorKindDto::Internal,
                                    message: format!(
                                        "could not restore mobile Bash history rows: {error}"
                                    )
                                    .into(),
                                })
                                .await;
                            }
                        }
                    }
                    Err(error) if !task_turn.cancel.is_cancelled() => {
                        sink.emit(ClientEvent::Error {
                            kind: ErrorKindDto::Internal,
                            message: format!("could not persist mobile Bash result: {error}")
                                .into(),
                        })
                        .await;
                    }
                    Err(_) => {}
                }
                if let Some(scheduler) = &loop_scheduler {
                    settle_mobile_loop_turn(
                        &orchestrator,
                        scheduler,
                        &task_turn.cancel,
                        &cancel_reason,
                        true,
                    )
                    .await;
                }
                clear_mobile_turn_slot(&active_cancel, &message_queue, &task_turn).await;
                if let Some(owner_id) = task_turn.permission_owner_id {
                    permission_gate.end_main_turn(owner_id);
                }
                task_turn.mark_completed();
            }));
        owner.set_task_handle(task);
    }

    async fn start_streaming_turn_inner(
        &self,
        text: Utf16JsonProjection,
        prompt_mode: Option<PromptModeDto>,
        images: Vec<ImageRefDto>,
        mut turn_id: Option<u64>,
        original_client_turn_id: Option<u64>,
        create_checkpoint: bool,
        queue_if_busy: bool,
        mut queued_inputs: Option<Vec<orchestrator::QueuedPromptInput>>,
        skill_prompt: Option<DurableSkillPrompt>,
        reserved_owner: Option<Arc<ActiveTurn>>,
    ) -> Result<(), ClientError> {
        if queue_if_busy && queued_inputs.is_none() {
            let session_id = self.active_session_id();
            if self
                .durable_turns
                .has_inactive_recovery(&session_id)
                .map_err(Self::map_durable_turn_error)?
                || !self
                    .durable_turns
                    .scan_pending(&session_id)
                    .map_err(Self::map_durable_turn_error)?
                    .is_empty()
            {
                self.persist_and_enqueue_mobile_prompt(
                    &session_id,
                    None,
                    turn_id,
                    original_client_turn_id,
                    text,
                    prompt_mode,
                    images,
                )
                .await?;
                return Ok(());
            }
        }
        // A direct SendPrompt without a client correlator still needs a stable
        // durable identity. Admit it through the same private checkpoint path
        // as a busy prompt, then reserve and claim it before any Running event.
        let direct_queued_checkpoint =
            if create_checkpoint && queue_if_busy && queued_inputs.is_none() && turn_id.is_none() {
                let session_id = self.active_session_id();
                let checkpoint = self
                    .durable_turns
                    .admit_queued_prompt(
                        &session_id,
                        None,
                        original_client_turn_id,
                        text.clone(),
                        prompt_mode,
                        images.clone(),
                    )
                    .map_err(Self::map_durable_turn_error)?;
                turn_id = Some(checkpoint.turn_id);
                Some(checkpoint)
            } else {
                None
            };
        let turn = if let Some(turn) = reserved_owner {
            let current = self.active_cancel.lock().await.clone();
            let active_session = self.active_session_id();
            if turn.completed.load(Ordering::Acquire)
                || turn.session_id != active_session
                || !current
                    .as_ref()
                    .is_some_and(|owner| Arc::ptr_eq(owner, &turn))
            {
                return Err(ClientError::Rejected {
                    message: "the reserved slash turn is no longer current".into(),
                });
            }
            turn
        } else {
            match self
                .reserve_turn_for_session(turn_id, None, original_client_turn_id)
                .await
            {
                Ok(turn) => turn,
                Err(ClientError::Rejected { .. }) if queue_if_busy && queued_inputs.is_none() => {
                    let session_id = self.active_session_id();
                    self.persist_and_enqueue_mobile_prompt(
                        &session_id,
                        None,
                        turn_id,
                        original_client_turn_id,
                        text,
                        prompt_mode,
                        images,
                    )
                    .await?;
                    return Ok(());
                }
                Err(error) => {
                    if let Some(checkpoint) = direct_queued_checkpoint.as_ref() {
                        let _ = self
                            .durable_turns
                            .cancel_pending(&checkpoint.session_id, checkpoint.turn_id);
                    }
                    return Err(error);
                }
            }
        };
        let mut startup = self.startup_guard(
            &turn,
            create_checkpoint.then(|| MobileStartupInput::Prompt {
                text: text.clone(),
                mode: prompt_mode,
                images: images.clone(),
                skill: skill_prompt.clone(),
                client_turn_id: original_client_turn_id,
            }),
        );
        #[cfg(test)]
        {
            let gate = self
                .reserve_test_gate
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            wait_for_turn_test_gate(gate, original_client_turn_id).await;
        }
        // Pending prompt rows append through the same Host-only identity ledger
        // as ordinary durable rows. Import an existing Native transcript before
        // checkpointing or starting the producer; session retargets do this at
        // their lifecycle boundary, while the initially active session may
        // first encounter a nonempty transcript here.
        if let Err(error) = self
            .ensure_reserved_session_identity(&turn.session_id)
            .await
        {
            if let Some(checkpoint) = direct_queued_checkpoint.as_ref() {
                let _ = self
                    .durable_turns
                    .cancel_pending(&checkpoint.session_id, checkpoint.turn_id);
            }
            self.release_unspawned_turn(&turn).await;
            return Err(error);
        }
        self.cancel_reason.reset();
        if let Some(state) = self
            .inner
            .wakeup_scheduler
            .get()
            .and_then(|scheduler| scheduler.loop_runtime())
        {
            state.take_in_flight_prompt();
            state.invalidate_noop_streak();
        }
        self.inner.orchestrator.turn_span().reset();
        self.message_queue
            .register_active_turn(turn.cancel.clone())
            .await;

        // Resume-only non-checkpointed paths can still carry inline image
        // sources directly. New direct prompts always have a stable identity.
        let direct_image_sources =
            if queued_inputs.is_none() && (!create_checkpoint || turn_id.is_none()) {
                images
                    .iter()
                    .map(|image| lingxi_core::types::ImageSource::Base64 {
                        media_type: image.media_type.clone(),
                        data: image.base64.clone(),
                    })
                    .collect()
            } else {
                Vec::new()
            };

        let mut initial_snapshot = None;
        if create_checkpoint {
            let checkpoint_result = if let Some(admitted) = direct_queued_checkpoint.as_ref() {
                Some(
                    self.durable_turns
                        .claim_pending(&turn.session_id, admitted.turn_id)
                        .map_err(Self::map_durable_turn_error),
                )
            } else {
                turn_id.map(|turn_id| {
                    self.turn_admission.with_allowed(
                        &turn.session_id,
                        original_client_turn_id,
                        || {
                            self.durable_turns
                                .begin_direct_with_skill_prompt(
                                    &turn.session_id,
                                    turn_id,
                                    original_client_turn_id,
                                    text.clone(),
                                    prompt_mode,
                                    images.clone(),
                                    skill_prompt.clone(),
                                )
                                .map_err(Self::map_durable_turn_error)
                        },
                    )
                })
            };
            if let Some(checkpoint) = checkpoint_result {
                match checkpoint.and_then(|checkpoint| {
                    if queued_inputs.is_none() {
                        queued_inputs = Some(
                            checkpoint
                                .initial_prompt_inputs()
                                .map_err(Self::map_durable_turn_error)?,
                        );
                    }
                    Ok(checkpoint)
                }) {
                    Ok(checkpoint) => {
                        if let Some(inputs) = queued_inputs.as_mut() {
                            checkpoint.correlate_prompt_inputs(inputs);
                        }
                        tracing::debug!(
                            session_id = %checkpoint.session_id,
                            turn_id,
                            checkpoint_revision = checkpoint.revision,
                            "mobile: durable turn checkpoint created"
                        );
                        initial_snapshot = Some(checkpoint.snapshot());
                    }
                    Err(error) => {
                        if matches!(&error, ClientError::Rejected { message }
                            if message == crate::side_chat::TURN_CANCELLED_BEFORE_ADMISSION)
                            && direct_queued_checkpoint.is_none()
                        {
                            // A live owner already exists. Record the real
                            // prompt and settle it before releasing that owner;
                            // the no-admission code would be false here.
                            let result = match turn_id {
                                Some(id) => match self.durable_turns.begin_direct_with_skill_prompt(
                                    &turn.session_id,
                                    id,
                                    original_client_turn_id,
                                    text.clone(),
                                    prompt_mode,
                                    images.clone(),
                                    skill_prompt.clone(),
                                ) {
                                    Ok(_) => match self.durable_turns.cancel(&turn.session_id, id) {
                                        Ok(Some(snapshot)) => Ok(snapshot),
                                        Err(DurableTurnStoreError::Terminal { .. }) => self
                                            .durable_turns
                                            .load(&turn.session_id, id)
                                            .map(|checkpoint| checkpoint.snapshot())
                                            .map_err(Self::map_durable_turn_error),
                                        Ok(None) => Err(ClientError::Internal {
                                            message:
                                                "cancelled direct prompt has no terminal snapshot"
                                                    .into(),
                                        }),
                                        Err(error) => Err(Self::map_durable_turn_error(error)),
                                    },
                                    Err(error) => Err(Self::map_durable_turn_error(error)),
                                },
                                None => Err(error),
                            };
                            if let Ok(snapshot) = &result {
                                self.event_sink
                                    .emit(ClientEvent::TurnRecoveryState {
                                        snapshot: snapshot.clone(),
                                    })
                                    .await;
                            }
                            self.release_unspawned_turn(&turn).await;
                            return result.map(|_| ());
                        }
                        self.release_unspawned_turn(&turn).await;
                        return Err(error);
                    }
                }
            }
        }

        self.inner.message_output.reset_message_buffer().await;
        #[cfg(test)]
        {
            let gate = self
                .initial_event_test_gate
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            wait_for_turn_test_gate(gate, original_client_turn_id).await;
        }
        let initial_event_guard = turn.initial_event_gate.lock().await;
        // Cancel can finish its durable update while this sender was awaiting
        // identity or publication. Never forward an older Running snapshot
        // after a terminal snapshot, or launch a producer for that owner.
        let terminal = if let Some(snapshot) = initial_snapshot.as_ref() {
            self.durable_turns
                .load(&turn.session_id, snapshot.turn_id)
                .map_err(Self::map_durable_turn_error)
                .map(|checkpoint| checkpoint.state.is_some_and(|state| state.is_terminal()))
        } else {
            Ok(false)
        };
        if turn.cancel.is_cancelled() || !matches!(terminal, Ok(false)) {
            drop(initial_event_guard);
            self.release_unspawned_turn(&turn).await;
            return terminal.map(|_| ());
        }
        if let Some(snapshot) = initial_snapshot {
            if !emit_mobile_initial_event(
                &self.event_sink,
                &turn,
                ClientEvent::TurnRecoveryState { snapshot },
            )
            .await
            {
                drop(initial_event_guard);
                self.release_unspawned_turn(&turn).await;
                return Ok(());
            }
        }
        emit_mobile_initial_event(
            &self.event_sink,
            &turn,
            ClientEvent::TurnStarted { turn_id },
        )
        .await;
        drop(initial_event_guard);
        if turn.cancel.is_cancelled() {
            self.release_unspawned_turn(&turn).await;
            return Ok(());
        }

        let orch = self.inner.orchestrator.clone();
        let sink = self.event_sink.clone();
        let active_cancel = self.active_cancel.clone();
        let message_output = self.inner.message_output.clone();
        let permission_gate = self.inner.permission_gate.clone();
        let message_queue = self.message_queue.clone();
        let task_turn = turn.clone();
        let loop_scheduler = self.inner.wakeup_scheduler.get().cloned();
        let cancel_reason = self.cancel_reason.clone();
        let media_agent_handoffs = self.inner.media_agent_handoffs.clone();
        let media_service = self.inner.media_service.clone();
        let media_conversation_attachment = self.inner.media_conversation_attachment.clone();
        let task = self
            .runtime()
            .spawn(self.turn_tasks.track_future(async move {
                let result = match queued_inputs {
                    Some(inputs) => {
                        orch.run_queued_prompt_batch(inputs, task_turn.cancel.clone())
                            .await
                    }
                    None => {
                        orch.run_turn_streaming_with_cancel_image_sources(
                            &text,
                            direct_image_sources,
                            task_turn.cancel.clone(),
                        )
                        .await
                    }
                };
                if let Err(err) = &result {
                    message_output.reset_message_buffer().await;
                    sink.emit(client::adapter::map_orchestrator_error(err))
                        .await;
                }

                let (media_handoff_end, media_handoff_error) = match continue_media_agent_handoff(
                    orch.clone(),
                    task_turn.clone(),
                    media_agent_handoffs,
                    media_service,
                    media_conversation_attachment,
                    result.is_ok(),
                )
                .await
                {
                    Ok(end) => (end, None),
                    Err(error) => {
                        message_output.reset_message_buffer().await;
                        sink.emit(client::adapter::map_orchestrator_error(&error))
                            .await;
                        (None, Some(error))
                    }
                };
                let deferred_terminal = task_turn.take_deferred_terminal();

                if let Some(scheduler) = &loop_scheduler {
                    settle_mobile_loop_turn(
                        &orch,
                        scheduler,
                        &task_turn.cancel,
                        &cancel_reason,
                        true,
                    )
                    .await;
                }
                if let Some(end) = media_handoff_end {
                    let (outcome, stop_reason) = match end {
                        orchestrator::RealtimeAgentEnd::Cancelled => (
                            client::protocol::events::TurnOutcomeDto::Cancelled,
                            "cancelled",
                        ),
                        orchestrator::RealtimeAgentEnd::Closed => (
                            client::protocol::events::TurnOutcomeDto::EndTurn,
                            "media_realtime_closed",
                        ),
                        orchestrator::RealtimeAgentEnd::Deadline => (
                            client::protocol::events::TurnOutcomeDto::EndTurn,
                            "media_realtime_deadline",
                        ),
                        orchestrator::RealtimeAgentEnd::Idle => (
                            client::protocol::events::TurnOutcomeDto::EndTurn,
                            "media_realtime_idle",
                        ),
                        orchestrator::RealtimeAgentEnd::ToolStopped => (
                            client::protocol::events::TurnOutcomeDto::EndTurn,
                            "media_realtime_tool_stopped",
                        ),
                    };
                    sink.emit(ClientEvent::TurnEnded {
                        outcome,
                        stop_reason: Some(stop_reason.into()),
                        cost: client::adapter::lowering::lower_cost_snapshot(
                            &orch.snapshot_cost_real().await,
                        ),
                    })
                    .await;
                } else if !task_turn.terminal_emitted.load(Ordering::Acquire) {
                    // A requested handoff can be cleaned up without entering
                    // realtime (ordinary turn failure/cancellation). In that
                    // case restore the terminal event held by the lifecycle gate
                    // so the client still leaves its running state exactly once.
                    if let Some(mut event @ ClientEvent::TurnEnded { .. }) = deferred_terminal {
                        let terminal_cost = client::adapter::lowering::lower_cost_snapshot(
                            &orch.snapshot_cost_real().await,
                        );
                        if let ClientEvent::TurnEnded {
                            outcome,
                            stop_reason,
                            cost,
                        } = &mut event
                        {
                            if task_turn.cancel.is_cancelled() {
                                *outcome = client::protocol::events::TurnOutcomeDto::Cancelled;
                                *stop_reason = Some("cancelled".into());
                            } else if media_handoff_error.is_some() {
                                *outcome = client::protocol::events::TurnOutcomeDto::EndTurn;
                                *stop_reason = Some("media_handoff_error".into());
                            } else if result.is_err() {
                                *outcome = client::protocol::events::TurnOutcomeDto::EndTurn;
                                *stop_reason = Some("error".into());
                            }
                            *cost = terminal_cost;
                        }
                        sink.emit(event).await;
                    }
                }
                clear_mobile_turn_slot(&active_cancel, &message_queue, &task_turn).await;
                if let Some(owner_id) = task_turn.permission_owner_id {
                    permission_gate.end_main_turn(owner_id);
                }
                // Notify only after the slot is released: Cancel returning is the
                // guarantee that New/Resume/Clear can no longer observe this turn.
                task_turn.mark_completed();
            }));
        turn.set_task_handle(task);
        startup.disarm();
        Ok(())
    }

    async fn persist_and_enqueue_mobile_prompt(
        &self,
        session_id: &str,
        priority: Option<msgqueue::QueuePriority>,
        requested_turn_id: Option<u64>,
        original_client_turn_id: Option<u64>,
        text: Utf16JsonProjection,
        prompt_mode: Option<PromptModeDto>,
        images: Vec<ImageRefDto>,
    ) -> Result<(), ClientError> {
        let checkpoint =
            self.turn_admission
                .with_allowed(session_id, original_client_turn_id, || {
                    self.durable_turns
                        .admit_queued_operation(
                            crate::mobile::turn_durability::QueueOperationKind::Prompt,
                            priority,
                            session_id,
                            requested_turn_id,
                            original_client_turn_id,
                            text,
                            prompt_mode,
                            images,
                        )
                        .map_err(Self::map_durable_turn_error)
                })?;
        #[cfg(test)]
        {
            let gate = self
                .queue_test_gate
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            wait_for_turn_test_gate(gate, original_client_turn_id).await;
        }
        enqueue_mobile_prompt_dispatch(&self.message_queue, session_id, &checkpoint).await;
        tracing::debug!(
            %session_id,
            turn_id = checkpoint.turn_id,
            queue_sequence = checkpoint.queue_sequence,
            "mobile: durable queued prompt accepted"
        );
        if checkpoint.priority != Some(msgqueue::QueuePriority::Later)
            && !lingxi_core::host::env::background_tasks_disabled()
        {
            self.inner
                .task_registry
                .background_all_tasks_with_reason(
                    lingxi_core::host::task_registry::TaskBackgroundReason::DeliverMessage,
                )
                .await;
        }
        Ok(())
    }

    fn map_durable_turn_error(error: DurableTurnStoreError) -> ClientError {
        match error {
            DurableTurnStoreError::Storage(_) => ClientError::Internal {
                message: "durable turn storage failed".to_string(),
            },
            other => ClientError::Rejected {
                message: other.to_string(),
            },
        }
    }

    fn active_session_id(&self) -> String {
        self.inner
            .active_session_uuid
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    async fn read_mobile_linux_status(
        runtime: &dyn MobileLinuxRuntime,
    ) -> Result<MobileLinuxStatusDto, MobileEngineError> {
        let capability = runtime.probe_capability().await;
        let status = runtime
            .rootfs_status()
            .await
            .map_err(|e| MobileEngineError::Internal(format!("mobile_linux_status failed: {e}")))?;
        Ok(lower_mobile_linux_status(capability, status))
    }
}

// F3-05: the inbound command path — the async FFI entry point. Under the
// `uniffi` feature this impl block is a `#[uniffi::export(async_runtime =
// "tokio")]` so `submit` is exported as an async foreign method that resolves on
// the handle-owned tokio runtime (the runtime F3-07 registers as the foreign
// executor). Plain (non-FFI) on the host build so `cargo test` exercises the
// SAME method body.
#[cfg_attr(feature = "uniffi", uniffi::export(async_runtime = "tokio"))]
impl MobileEngineHandle {
    /// Return the most recent MCP OAuth authorization URL. This is a
    /// copyable fallback for mobile hosts when no deep-link opener exists or
    /// the native opener rejects the URL; the slot never contains credentials
    /// or a PKCE verifier.
    #[must_use]
    pub fn mcp_oauth_authorization_url(&self) -> Option<String> {
        self.inner
            .mcp_oauth_authorization_url
            .lock()
            .ok()
            .and_then(|url| url.clone())
    }

    /// Compatibility spelling for mobile clients that prefix host-owned
    /// MCP surfaces with `mobile_`. Both accessors read the same slot.
    #[must_use]
    pub fn mobile_mcp_oauth_authorization_url(&self) -> Option<String> {
        self.mcp_oauth_authorization_url()
    }

    /// Return the built-in provider catalog without credentials or runtime
    /// secrets. The catalog is assembled from the same vendored models.dev
    /// snapshots used to build the live LLM registry.
    #[must_use]
    pub fn builtin_provider_catalog(&self) -> Vec<ProviderCatalogEntryDto> {
        self.inner
            .official_catalog
            .as_ref()
            .map(|source| provider_catalog_from_profiles(source.snapshot().providers.clone()))
            .unwrap_or_else(|| self.inner.provider_catalog.clone())
    }

    /// Read the complete secret-free account directory without modifying credentials.
    pub async fn provider_accounts_snapshot(&self) -> Result<String, MobileEngineError> {
        let root = self.lingxi_home.clone();
        let scope = crate::provider_accounts::account_store_scope(
            &root,
            &format!("{:?}", self.inner.credentials.account_storage_backend()),
        );
        let store = crate::provider_accounts::ProviderAccountStore::new(
            root,
            scope,
            self.inner.credentials.clone(),
        )
        .with_catalog(self.inner.provider_account_catalog.clone());
        serde_json::to_string(
            &store
                .snapshot()
                .await
                .map_err(MobileEngineError::Internal)?,
        )
        .map_err(|_| MobileEngineError::Internal("account snapshot encoding failed".into()))
    }
    /// Revision-fenced account action; the optional secret never enters directory/event JSON.
    pub async fn provider_account_command(
        &self,
        request_json: String,
        credential: Option<String>,
    ) -> Result<String, MobileEngineError> {
        use lingxi_core::host::provider_accounts::{ProviderAccountAction, ProviderAccountCommand};
        let command: ProviderAccountCommand = serde_json::from_str(&request_json)
            .map_err(|_| MobileEngineError::Internal("invalid account command".into()))?;
        let root = self.lingxi_home.clone();
        let scope = crate::provider_accounts::account_store_scope(
            &root,
            &format!("{:?}", self.inner.credentials.account_storage_backend()),
        );
        let store = Arc::new(
            crate::provider_accounts::ProviderAccountStore::new(
                root,
                scope,
                self.inner.credentials.clone(),
            )
            .with_catalog(self.inner.provider_account_catalog.clone()),
        );
        let authority = &self.inner.account_authority;
        let result = match command.action.clone() {
            ProviderAccountAction::BeginOauth { account_id } => {
                if !self.inner.oauth_supported {
                    return Err(MobileEngineError::Internal(
                        "OAuth requires an encrypted secure credential store".into(),
                    ));
                }
                return serde_json::to_string(
                    &authority
                        .begin_device(account_id, command.expected_revision)
                        .await
                        .map_err(MobileEngineError::Internal)?,
                )
                .map_err(|_| MobileEngineError::Internal("OAuth flow encoding failed".into()));
            }
            ProviderAccountAction::PollOauth {
                account_id,
                flow_id,
            } => {
                let mut result = authority
                    .poll_device(&account_id, &flow_id)
                    .await
                    .map_err(MobileEngineError::Internal)?;
                if result.snapshot.is_some() {
                    let snapshot = store
                        .snapshot()
                        .await
                        .map_err(MobileEngineError::Internal)?;
                    self.inner
                        .account_runtime
                        .refresh(snapshot.clone())
                        .map_err(MobileEngineError::Internal)?;
                    result.snapshot = Some(snapshot);
                }
                return serde_json::to_string(&result)
                    .map_err(|_| MobileEngineError::Internal("OAuth poll encoding failed".into()));
            }
            ProviderAccountAction::CancelOauth {
                account_id,
                flow_id,
            } => {
                authority
                    .cancel(&account_id, &flow_id)
                    .await
                    .map_err(MobileEngineError::Internal)?;
                store.snapshot().await
            }
            _ => store.execute(command, credential).await,
        }
        .map_err(MobileEngineError::Internal)?;
        self.inner
            .account_runtime
            .refresh(result.clone())
            .map_err(MobileEngineError::Internal)?;
        serde_json::to_string(&result)
            .map_err(|_| MobileEngineError::Internal("account snapshot encoding failed".into()))
    }

    /// Record the iOS risk acknowledgement that permits a subsequent live
    /// `bypassPermissions` mode transition for this session.
    pub async fn confirm_bypass_permissions(&self) -> Result<(), ClientError> {
        self.inner
            .permission_policy_gate
            .confirm_bypass_permissions()
            .map_err(|message| ClientError::Rejected { message })
    }

    /// Submit one [`ClientCommand`] to the engine (plan F3-05).
    ///
    /// This is the mobile analog of the bridge-server's inbound frame dispatch
    /// (`apps/bridge-server/src/server.rs`): it never blocks the foreign UI
    /// thread for a whole turn. `SendPrompt` SPAWNS the streaming turn on the
    /// handle-owned runtime and returns promptly (results stream via the
    /// listener); the other commands resolve their engine entry and return.
    ///
    /// Command routing (decision §0.2 — the same lowering surface both transports
    /// share):
    /// - `SendPrompt` → arm a fresh [`CancellationToken`], synthesize
    ///   `TurnStarted`, SPAWN `run_turn_streaming_with_cancel` on the owned
    ///   runtime, return immediately. The orchestrator's [`AdapterOutputStream`]
    ///   streams `TextDelta` / `ToolUse*` / `CostUpdate` / `TurnEnded` to the
    ///   listener as side effects. Inline `images` are DEFERRED on mobile
    ///   (§0.8 / §5.12) — carried in the DTO, not fed to the engine.
    /// - `Cancel` → fire the in-flight cancellation token.
    /// - `ApprovePermission` / `DenyPermission` → resolve the parked oneshot on
    ///   the connection-scoped [`AdapterPermissionGate`] (F1-14), looking the
    ///   recorded tool name back up for an `AllowAlways` rule append.
    /// - `SetModel` → [`OrchestratorHandle::switch_model`], confirmed by a
    ///   `ModelChanged` event.
    /// - `RunSlashCommand` → the mobile slash dispatcher; local results use
    ///   `SlashCommandResult`, while prompt commands enter the normal turn stream.
    /// - `RefreshListings` / `ListModels` → the `list_*` handle reads, lowered to
    ///   their listing events through the shared `client::adapter::lowering` fns.
    /// - `ForceCompact` / `ClearSession` / `RequestExit` / `Login` / `Logout` →
    ///   their `OrchestratorHandle` / `AuthHandle` entries.
    ///
    /// - `ListSessions` → enumerate the on-disk JSONL catalog via
    ///   `session::jsonl::list_recent_sessions`, lower each row through the shared
    ///   `client::adapter::lower_session_metadata`, reply with `SessionList`.
    /// - `NewSession` → `clear_session` (mints a fresh `SessionId`) + optional
    ///   `switch_model`, confirmed by `SessionStarted` (SESSIONS/HISTORY).
    /// - `ResumeSession` → LIVE hot-restore (SESSIONS/HISTORY): reject mid-turn,
    ///   parse the `session_id` as a `Uuid`, load + validate the on-disk JSONL via
    ///   `orchestrator::replay_session_state`, adopt it into the running
    ///   orchestrator with `OrchestratorHandle::resume_session`, and confirm with a
    ///   `SessionResumed { session_id, messages }` carrying the full restored
    ///   transcript (lowered via `client::adapter::lowering::lower_transcript`).
    ///   An explicitly anchored mobile zero-message session restores with an empty
    ///   transcript and the same UUID. Other missing, corrupt, or malformed
    ///   sessions are honestly `Rejected` — we never emit a false
    ///   `SessionResumed`.
    ///
    /// Remaining host-driven / reserved commands (the task commands — mobile binds
    /// no `TaskRegistry`) are accepted and no-op'd (the `#[non_exhaustive]` enum
    /// also requires a catch-all); lighting them up is additive and does not
    /// change this seam.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] when a command's engine entry fails synchronously
    /// (e.g. `SetModel` on an unknown model → [`ClientError::Internal`]). A turn
    /// failure is NOT surfaced here — it streams as a `ClientEvent::Error` to the
    /// listener (the turn is spawned, so `submit` has already returned `Ok`).
    // One match over the full command surface — the one-place-routes-everything
    // map this entry exists to be (same convention as `EngineCommandRouter::route`
    // and `harness_runtime::desktop::build`).
    #[allow(clippy::too_many_lines)]
    /// Poll engine commands on the owned runtime. Foreign executors, including
    /// Swift's cooperative pool, can have much smaller stacks than our workers.
    pub async fn submit(&self, command: ClientCommand) -> Result<(), ClientError> {
        self.submit_prioritized(command, None).await
    }

    /// Submit a main-chat follow-up, preserving the owner captured by the composer.
    pub async fn submit_follow_up(
        &self,
        command: ClientCommand,
        owner_turn_id: u64,
        priority: String,
    ) -> Result<(), ClientError> {
        let priority = match priority.as_str() {
            "now" => msgqueue::QueuePriority::Now,
            "next" => msgqueue::QueuePriority::Next,
            "later" => msgqueue::QueuePriority::Later,
            _ => {
                return Err(ClientError::Rejected {
                    message: "invalid follow-up priority".into(),
                });
            }
        };
        if !matches!(&command, ClientCommand::SendPrompt { turn_id: Some(id), prompt_mode: None, .. } if *id != owner_turn_id)
        {
            return Err(ClientError::Rejected {
                message: "expected a new main-chat prompt".into(),
            });
        }
        self.submit_prioritized(command, Some((owner_turn_id, priority)))
            .await
    }
}

impl MobileEngineHandle {
    async fn submit_prioritized(
        &self,
        command: ClientCommand,
        follow_up: Option<(u64, msgqueue::QueuePriority)>,
    ) -> Result<(), ClientError> {
        if matches!(&command, ClientCommand::ForkSession { .. }) {
            return self.submit_owned_transition(command).await;
        }
        // Capture the originating session before a foreign executor can race
        // the owned-runtime worker or a session transition. A specific cancel
        // fences the same identity even if the send has not been polled yet.
        let source_session = match &command {
            ClientCommand::SendAudioPrompt { .. } => Some(self.active_session_id()),
            ClientCommand::SendPrompt {
                turn_id: Some(_), ..
            }
            | ClientCommand::RunSlashCommand {
                turn_id: Some(_), ..
            }
            | ClientCommand::Cancel { turn_id: Some(_) } => Some(self.active_session_id()),
            _ => None,
        };
        if let (
            ClientCommand::Cancel {
                turn_id: Some(turn_id),
            },
            Some(session_id),
        ) = (&command, source_session.as_deref())
        {
            self.turn_admission.cancel(session_id, *turn_id);
        }
        let handle = self
            .self_weak
            .upgrade()
            .ok_or_else(|| ClientError::Internal {
                message: "mobile engine is shutting down".into(),
            })?;
        #[cfg(test)]
        let test_gate = self
            .submit_test_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        let task = self.runtime().spawn(async move {
            #[cfg(test)]
            wait_for_submit_test_gate(test_gate, &command).await;
            handle
                .submit_on_runtime(command, source_session, follow_up)
                .await
        });
        // Preserve cancellation when a foreign caller drops its Rust future.
        struct AbortCommand(tokio::task::AbortHandle);
        impl Drop for AbortCommand {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let _abort = AbortCommand(task.abort_handle());
        task.await.map_err(|error| ClientError::Internal {
            message: format!("mobile command task failed: {error}"),
        })?
    }

    async fn resolve_ask_user_question(
        &self,
        request_id: u64,
        answers: Option<client::protocol::ask_user_question::AskUserQuestionAnswersDto>,
    ) -> Result<(), ClientError> {
        let resolved = match answers {
            Some(answers) => {
                self.ask_user_question_broker
                    .resolve(request_id, answers.into_projections())
                    .await
            }
            None => self.ask_user_question_broker.cancel(request_id).await,
        };
        if !resolved {
            tracing::debug!(
                request_id,
                "mobile: resolve for unknown / already-resolved AskUserQuestion id"
            );
        }
        Ok(())
    }

    async fn submit_impl(
        &self,
        command: ClientCommand,
        source_session: Option<String>,
        follow_up: Option<(u64, msgqueue::QueuePriority)>,
    ) -> Result<(), ClientError> {
        if self.firer_cfg.scheduler_controller {
            return Err(ClientError::Rejected {
                message: "scheduler controller does not own a conversation".into(),
            });
        }
        if matches!(&command, ClientCommand::ResumeSession { .. }) {
            return Err(ClientError::Rejected {
                message: "resume requires the selected transcript path".into(),
            });
        }
        // Branch publication keeps its owner until the durable write completes.
        if matches!(&command, ClientCommand::ForkSession { .. }) {
            return self.submit_owned_transition(command).await;
        }
        let transition = self.loop_transition.clone().lock_owned().await;
        if source_session
            .as_deref()
            .is_some_and(|source| source != self.active_session_id())
        {
            return Err(ClientError::Rejected {
                message: "the session changed before turn admission".into(),
            });
        }
        if let (
            ClientCommand::SendPrompt {
                turn_id: Some(turn_id),
                ..
            },
            Some(session_id),
        ) = (&command, source_session.as_deref())
        {
            self.turn_admission
                .with_allowed(session_id, Some(*turn_id), || Ok(()))?;
        }
        self.submit_impl_with_transition(command, transition, follow_up)
            .await
    }
}

impl MobileEngineHandle {
    /// The caller owns both the foreground transition and this session's cron
    /// gate. Preserve the flag if the caller is cancelled during a reload.
    async fn reload_scheduled_if_needed(&self) -> Result<(), ClientError> {
        if !self
            .scheduled_reload
            .swap(false, std::sync::atomic::Ordering::AcqRel)
        {
            return Ok(());
        }
        struct RestoreFlag<'a>(&'a std::sync::atomic::AtomicBool, bool);
        impl Drop for RestoreFlag<'_> {
            fn drop(&mut self) {
                if self.1 {
                    self.0.store(true, std::sync::atomic::Ordering::Release);
                }
            }
        }
        let mut flag = RestoreFlag(&self.scheduled_reload, true);
        let id = self
            .inner
            .orchestrator
            .current_session_id()
            .await
            .as_uuid()
            .to_string();
        let path = self.inner.session_writer.active_path();
        let existing = self
            .inner
            .session_writer
            .active_transcript_authority()
            .ok_or_else(|| ClientError::Rejected {
                message: "active session has no captured transcript authority".into(),
            })?;
        let captured = self
            .capture_workspace_session_source(&id, &path.to_string_lossy())
            .await?;
        let selected = session::jsonl::writer::TranscriptFileAuthority::from_capture(
            captured.transcript_root.clone(),
            captured.transcript_relative.clone(),
            captured.transcript_identity,
            captured.transcript_file_identity,
        )
        .map_err(|error| ClientError::Rejected {
            message: format!("session source: {error}"),
        })?;
        if !existing.same_source(&selected)
            || existing
                .read_checked()
                .map_err(|error| ClientError::Rejected {
                    message: format!("session source: {error}"),
                })?
                != captured.raw_source
        {
            return Err(ClientError::Rejected {
                message: "scheduled session source changed".into(),
            });
        }
        self.resume_session_impl(id, captured).await?;
        flag.1 = false;
        Ok(())
    }

    async fn submit_owned_transition(&self, command: ClientCommand) -> Result<(), ClientError> {
        let handle = self
            .self_weak
            .upgrade()
            .ok_or_else(|| ClientError::Internal {
                message: "mobile engine is shutting down".into(),
            })?;
        // Until this guard is acquired, cancellation drops the waiter without
        // leaving a task that can mutate a later selection or session owner.
        let transition = self.loop_transition.clone().lock_owned().await;
        // Once claimed, the task owns both the handle and guard until durable
        // persistence and publication finish, even if its caller disappears.
        let task = self.runtime().spawn(async move {
            handle
                .submit_impl_with_transition(command, transition, None)
                .await
        });
        task.await.map_err(|error| ClientError::Internal {
            message: format!("mobile command task failed: {error}"),
        })?
    }

    async fn submit_impl_with_transition(
        &self,
        command: ClientCommand,
        transition: OwnedMutexGuard<()>,
        follow_up: Option<(u64, msgqueue::QueuePriority)>,
    ) -> Result<(), ClientError> {
        // Serialize session mutation and turn reservation with wakeup publication.
        let _transition = transition;
        let requested_mode = match &command {
            ClientCommand::NewSession { mode, .. } => Some(*mode),
            ClientCommand::ResumeSession { expected_mode, .. } => Some(*expected_mode),
            _ => None,
        };
        if let Some(mode) = requested_mode {
            let current =
                lower_session_mode(self.inner.orchestrator.conversation_mode().await.mode);
            if mode != current {
                return Err(ClientError::Rejected {
                    message: "session mode does not match this live runtime".into(),
                });
            }
        }
        if (matches!(
            &command,
            ClientCommand::ClearSession
                | ClientCommand::NewSession { .. }
                | ClientCommand::ForkSession { .. }
                | ClientCommand::RequestExit
        ) || self
            .scheduled_reload
            .load(std::sync::atomic::Ordering::Acquire))
            && self.active_cancel.lock().await.is_none()
        {
            if let Some(scheduler) = self.inner.wakeup_scheduler.get() {
                tool_cron::stop_dynamic_loop(Some(scheduler)).await;
            }
        }
        let handle: Arc<dyn OrchestratorHandle> = self.inner.orchestrator.clone();
        let current_id = handle.current_session_id().await.as_uuid().to_string();
        let gate_id = match &command {
            ClientCommand::ResumeSession { session_id, .. } => session_id
                .strip_prefix("sess:")
                .unwrap_or(session_id)
                .to_string(),
            _ => current_id.clone(),
        };
        let gate = mobile_cron_session_gate(&self.session_cwd(), &gate_id);
        let _scheduled_guard = gate.lock_owned().await;
        // Only reload while idle. `resume_session_impl` hard-rejects with a turn
        // in flight, and this block runs before the command `match` — so failing
        // here would reject EVERY command (`Cancel` included) for the life of
        // that turn, leaving the user unable to stop it. Leave the flag armed
        // and let the next idle `submit` do the reload.
        if self.active_cancel.lock().await.is_none() {
            self.reload_scheduled_if_needed().await?;
        }

        let command = match command {
            ClientCommand::SendAudioPrompt {
                session_id,
                profile_id,
                model,
                text,
                wav_base64,
                turn_id,
            } => {
                let bound = self.inner.orchestrator.current_audio_binding().await.ok();
                if session_id != current_id
                    || self.active_cancel.lock().await.is_some()
                    || bound.as_ref() != Some(&(session_id.clone(), profile_id.clone()))
                {
                    return Err(ClientError::Rejected {
                        message: "Open the original idle conversation before sending audio.".into(),
                    });
                }
                self.turn_admission
                    .with_allowed(&session_id, Some(turn_id), || Ok(()))?;
                let caption = llm_runtime::recorded_prompt::stage(
                    session_id, profile_id, model, text, wav_base64,
                )
                .map_err(|e| ClientError::Rejected {
                    message: e.to_string(),
                })?;
                ClientCommand::SendPrompt {
                    text: caption.into(),
                    prompt_mode: None,
                    images: Vec::new(),
                    turn_id: Some(turn_id),
                    visualization_context: None,
                }
            }
            other => other,
        };
        if matches!(
            &command,
            ClientCommand::SendPrompt { .. } | ClientCommand::RunSlashCommand { .. }
        ) {
            self.ensure_mobile_session_anchor().await?;
        }
        if matches!(
            &command,
            ClientCommand::SendPrompt { .. }
                | ClientCommand::RunSlashCommand { .. }
                | ClientCommand::TaskMessage { .. }
        ) {
            let busy = self.active_cancel.lock().await.is_some();
            self.inner
                .task_registry
                .update_shell_session_activity(true, busy, true);
        }
        match command {
            ClientCommand::ProviderAccounts {
                operation_id,
                action,
                request_json,
                credential,
            } => {
                let result = if action == "list" {
                    self.provider_accounts_snapshot().await
                } else {
                    self.provider_account_command(request_json, credential.map(|s| s.value))
                        .await
                };
                let (snapshot_json, error) = match result {
                    Ok(json) => (json, None),
                    Err(_) => (
                        String::new(),
                        Some("provider account operation failed".into()),
                    ),
                };
                self.connection_sink
                    .emit(ClientEvent::ProviderAccountsUpdated {
                        operation_id,
                        snapshot_json,
                        error,
                    })
                    .await;
                Ok(())
            }
            // ── Turn driving (SPAWN + return promptly) ─────────────────────
            ClientCommand::GetAudioSessionContext { request_id } => {
                let session_id = self
                    .inner
                    .orchestrator
                    .current_session_id()
                    .await
                    .as_uuid()
                    .to_string();
                let profile = self
                    .inner
                    .orchestrator
                    .current_audio_binding()
                    .await
                    .ok()
                    .and_then(|(bound_session, profile)| {
                        (bound_session == session_id).then_some(profile)
                    });
                self.connection_sink
                    .emit(ClientEvent::AudioSessionContext {
                        request_id,
                        session_id: Some(session_id),
                        account_scope: profile.as_ref().map(|_| {
                            lingxi_core::host::provider_accounts::UNBOUND_ACCOUNT_SCOPE.to_owned()
                        }),
                        profile_id: profile,
                        media_owner: None,
                    })
                    .await;
                Ok(())
            }
            ClientCommand::SendPrompt {
                text,
                prompt_mode,
                images,
                turn_id,
                visualization_context,
            } => {
                if let Ok(text) = String::from_utf16(&text.code_units) {
                    let _ = self
                        .inner
                        .orchestrator
                        .record_prompt_suggestion_submission(&text)
                        .await;
                }
                let root_session = self
                    .inner
                    .active_session_uuid
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                let source_text = text.into_projection();
                if prompt_mode == Some(PromptModeDto::Bash) {
                    return self
                        .start_mobile_bash_turn(source_text, images, turn_id, _transition)
                        .await;
                }
                let text = crate::inline_visualization::followup_text(
                    self.fs.clone(),
                    &self.lingxi_home,
                    &root_session,
                    visualization_context.as_ref(),
                    source_text,
                )
                .await;
                if let Some((owner, priority)) = follow_up {
                    // Publish the new checkpoint before interrupting. Session
                    // transitions and slot reservations share this gate.
                    self.persist_and_enqueue_mobile_prompt(
                        &root_session,
                        Some(priority),
                        turn_id,
                        turn_id,
                        text,
                        prompt_mode,
                        images,
                    )
                    .await?;
                    if priority == msgqueue::QueuePriority::Now
                        && self
                            .active_cancel
                            .lock()
                            .await
                            .as_ref()
                            .is_some_and(|active| {
                                active.session_id == root_session && active.turn_id == Some(owner)
                            })
                    {
                        drop(_transition);
                        self.cancel_active_turn_for_session(Some(owner), Some(&root_session))
                            .await?;
                    }
                    return Ok(());
                }
                self.start_streaming_turn(text, prompt_mode, images, turn_id, true)
                    .await
            }

            ClientCommand::Cancel { turn_id } => self.cancel_active_turn(turn_id).await,

            ClientCommand::AttachTurn {
                turn_id,
                after_sequence,
            } => {
                let session_id = self.active_session_id();
                let checkpoint = self
                    .durable_turns
                    .load(&session_id, turn_id)
                    .map_err(Self::map_durable_turn_error)?;
                if checkpoint.state.is_none() {
                    return Err(ClientError::Rejected {
                        message: "queued prompt has not been claimed for execution".into(),
                    });
                }
                let snapshot = if checkpoint.has_replay_gap(after_sequence) {
                    tracing::warn!(
                        %session_id,
                        turn_id,
                        after_sequence,
                        first_sequence = checkpoint.first_sequence,
                        last_sequence = checkpoint.last_sequence,
                        "mobile: attach cursor fell behind retained durable turn history"
                    );
                    let live_owner = self
                        .active_cancel
                        .lock()
                        .await
                        .as_ref()
                        .is_some_and(|turn| {
                            turn.session_id == session_id
                                && turn.turn_id == Some(turn_id)
                                && !turn.cancel.is_cancelled()
                                && !turn.completed.load(Ordering::SeqCst)
                        });
                    if live_owner
                        || checkpoint
                            .state
                            .as_ref()
                            .is_some_and(TurnRecoveryStateDto::is_terminal)
                    {
                        // Attaching a viewer cannot change a running owner's
                        // lifecycle, or resurrect a terminal turn. Explain the
                        // missing suffix without mutating either checkpoint.
                        checkpoint
                            .snapshot_with_reason(Some("replay_history_truncated".to_string()))
                    } else {
                        self.durable_turns
                            .transition(
                                &session_id,
                                turn_id,
                                TurnRecoveryStateDto::WaitingForUser,
                                false,
                                Some("replay_history_truncated".to_string()),
                            )
                            .map_err(Self::map_durable_turn_error)?
                    }
                } else {
                    checkpoint.snapshot()
                };
                tracing::debug!(
                    %session_id,
                    turn_id,
                    after_sequence,
                    replayed_event_count = if snapshot.reason.as_deref()
                        == Some("replay_history_truncated")
                    {
                        0
                    } else {
                        checkpoint.replay_after(after_sequence).len()
                    },
                    checkpoint_revision = checkpoint.revision,
                    "mobile: attached durable turn"
                );
                self.event_sink
                    .emit(ClientEvent::TurnRecoveryState { snapshot })
                    .await;
                if !checkpoint.has_replay_gap(after_sequence) {
                    for retained in checkpoint.replay_after(after_sequence) {
                        self.event_sink
                            .emit(ClientEvent::TurnEventReplay {
                                session_id: session_id.clone(),
                                turn_id,
                                sequence: retained.sequence,
                                event_json: retained.event_json.clone(),
                            })
                            .await;
                    }
                }
                Ok(())
            }

            ClientCommand::ResumeTurn { turn_id } => {
                if self.active_cancel.lock().await.is_some() {
                    return Err(ClientError::Rejected {
                        message: "a turn is already in flight".to_string(),
                    });
                }
                let session_id = self.active_session_id();
                let checkpoint = self
                    .durable_turns
                    .load(&session_id, turn_id)
                    .map_err(Self::map_durable_turn_error)?;
                // Explicit cold resume can also precede the first public
                // prompt. Initialize before publishing Running or reserving a
                // driver that will hold the mode initialization turn gate.
                if checkpoint.can_resume_without_user() {
                    self.ensure_mobile_session_anchor().await?;
                }
                let (disposition, snapshot) = self
                    .durable_turns
                    .resume(&session_id, turn_id)
                    .map_err(Self::map_durable_turn_error)?;
                if let Some(snapshot) = snapshot {
                    self.event_sink
                        .emit(ClientEvent::TurnRecoveryState { snapshot })
                        .await;
                }
                match disposition {
                    ResumeDisposition::Queued => {
                        // Recover an admission whose metadata rename committed
                        // before the original volatile enqueue failed.
                        match checkpoint.queue_operation {
                            QueueOperationKind::Prompt => {
                                enqueue_mobile_prompt_dispatch(
                                    &self.message_queue,
                                    &session_id,
                                    &checkpoint,
                                )
                                .await
                            }
                            QueueOperationKind::Slash => {
                                enqueue_mobile_slash_dispatch(
                                    &self.message_queue,
                                    &session_id,
                                    &checkpoint,
                                )
                                .await
                            }
                        }
                        Ok(())
                    }
                    ResumeDisposition::Ready => {
                        tracing::info!(
                            %session_id,
                            turn_id,
                            recovery_source = "client_resume",
                            "mobile: resuming turn from pre-execution checkpoint"
                        );
                        let skill_prompt = checkpoint.skill_prompt.clone();
                        let mut queued_inputs = if checkpoint.prompt_mode
                            == Some(PromptModeDto::Bash)
                            || checkpoint.coalesced_batch.is_some()
                        {
                            Some(
                                checkpoint
                                    .queued_prompt_inputs(&self.durable_turns)
                                    .map_err(Self::map_durable_turn_error)?,
                            )
                        } else {
                            Some(
                                checkpoint
                                    .initial_prompt_inputs()
                                    .map_err(Self::map_durable_turn_error)?,
                            )
                        };
                        if let Some(inputs) = queued_inputs.as_mut() {
                            checkpoint.correlate_prompt_inputs(inputs);
                        }
                        self.start_streaming_turn_inner(
                            checkpoint.prompt,
                            checkpoint.prompt_mode,
                            checkpoint.images,
                            Some(turn_id),
                            checkpoint.original_client_turn_id,
                            false,
                            false,
                            queued_inputs,
                            skill_prompt,
                            None,
                        )
                        .await
                    }
                    ResumeDisposition::WaitingForUser | ResumeDisposition::Terminal => Ok(()),
                }
            }

            ClientCommand::PauseTurn { turn_id, reason } => {
                self.pause_active_turn(turn_id, reason).await
            }

            // ── Permission resolution (resolve the parked oneshot, F1-14) ───
            ClientCommand::ApprovePermission {
                request_id,
                response,
            } => self.resolve_permission(request_id, response).await,
            ClientCommand::DenyPermission { request_id } => {
                self.resolve_permission(request_id, PermissionResponseDto::Deny)
                    .await
            }
            ClientCommand::AnswerAskUserQuestion {
                request_id,
                answers,
            } => {
                self.resolve_ask_user_question(request_id, Some(answers))
                    .await
            }
            ClientCommand::CancelAskUserQuestion { request_id } => {
                self.resolve_ask_user_question(request_id, None).await
            }

            ClientCommand::GetContextManifest => {
                let manifest = handle.context_manifest().await;
                let manifest_json =
                    serde_json::to_string(&manifest).map_err(|error| ClientError::Internal {
                        message: format!("serialize context manifest failed: {error}"),
                    })?;
                self.connection_sink
                    .emit(ClientEvent::ContextManifest { manifest_json })
                    .await;
                Ok(())
            }

            ClientCommand::SetPlanMode { enabled } => self.select_plan_mode(enabled, true).await,
            // Legacy selectors send "plan" as a permission choice. Apply the
            // same admission checks without writing a permission preference.
            ClientCommand::SetPermissionMode { mode } if mode == "plan" => {
                self.select_plan_mode(true, false).await
            }
            ClientCommand::SetPermissionMode { mode } => {
                let requested_mode = mode.clone();
                let previous_requested = self
                    .inner
                    .requested_permission_mode
                    .lock()
                    .ok()
                    .map(|value| value.clone());
                let handle: Arc<dyn OrchestratorHandle> = self.inner.orchestrator.clone();
                let previous_mode = handle
                    .permission_mode()
                    .await
                    .unwrap_or_else(|| self.inner.session_default_permission_mode.clone());
                handle
                    .set_permission_mode(&mode)
                    .await
                    .map_err(|e| ClientError::Rejected {
                        message: format!("set_permission_mode failed: {e}"),
                    })?;
                let active = handle.permission_mode().await.unwrap_or(mode);
                if let Err(error) = self.persist_session_permission_mode(&active).await {
                    let _ = self.restore_session_permission_mode(&previous_mode).await;
                    if let (Some(previous), Ok(mut requested)) = (
                        previous_requested.as_ref(),
                        self.inner.requested_permission_mode.lock(),
                    ) {
                        *requested = previous.clone();
                    }
                    return Err(error);
                }
                if let Err(error) = if self.inner.interactive_launch {
                    permission_preference::save(&self.lingxi_home, &active)
                } else {
                    Ok(())
                } {
                    let _ = self.restore_session_permission_mode(&previous_mode).await;
                    if let (Some(previous), Ok(mut requested)) = (
                        previous_requested.as_ref(),
                        self.inner.requested_permission_mode.lock(),
                    ) {
                        *requested = previous.clone();
                    }
                    let _ = self.persist_session_permission_mode(&previous_mode).await;
                    return Err(ClientError::Internal {
                        message: format!("save permission preference failed: {error}"),
                    });
                }
                // Selecting a regular entry is the only way to leave Plan on
                // clients with one selector. A failed permission change above
                // leaves planning and its pending approval untouched.
                if !self.inner.independent_plan_controls.load(Ordering::Acquire)
                    && handle.plan_mode().await
                {
                    handle
                        .set_plan_mode(false)
                        .await
                        .map_err(|error| ClientError::Internal {
                            message: error.to_string(),
                        })?;
                }
                if let Ok(mut requested) = self.inner.requested_permission_mode.lock() {
                    *requested = requested_mode;
                }
                self.event_sink
                    .emit(ClientEvent::PermissionModeChanged { mode: active })
                    .await;
                self.emit_controls_snapshot().await;
                Ok(())
            }

            ClientCommand::SetTypescriptLspMode { mode } => {
                let requested = lsp::LspActivationMode::from_wire(&mode).ok_or_else(|| {
                    ClientError::Rejected {
                        message: "TypeScript LSP mode must be auto, off, or on".to_string(),
                    }
                })?;
                let _settings_guard = self.settings_write_lock.lock().await;
                persist_mobile_typescript_lsp_mode(
                    &self.lingxi_home.join("settings.json"),
                    requested,
                )
                .map_err(|error| ClientError::Rejected {
                    message: format!("persist TypeScript LSP mode failed: {error}"),
                })?;
                let previous = self.inner.lsp_registry.activation_mode();
                self.inner.lsp_registry.set_activation_mode(requested);
                if previous != requested {
                    self.inner.lsp_registry.shutdown_instances().await;
                }
                self.emit_typescript_lsp_mode().await;
                Ok(())
            }

            ClientCommand::GetConversationControls => {
                self.emit_controls_snapshot().await;
                Ok(())
            }

            ClientCommand::InitializeProactivity {
                proactivity,
                reinitialize,
            } => {
                let handle: Arc<dyn OrchestratorHandle> = self.inner.orchestrator.clone();
                handle
                    .apply_native_proactivity_initialize(proactivity, reinitialize.unwrap_or(false))
                    .await
                    .map_err(|error| ClientError::Rejected {
                        message: format!("initialize_proactivity failed: {error}"),
                    })?;
                self.emit_controls_snapshot().await;
                Ok(())
            }

            ClientCommand::SetProactivityLevel {
                level,
                offer_bypass,
            } => {
                let handle: Arc<dyn OrchestratorHandle> = self.inner.orchestrator.clone();
                match handle
                    .set_native_proactivity_level(&level, offer_bypass)
                    .await
                {
                    Ok(response) => {
                        if let Ok(mut requested) = self.inner.requested_permission_mode.lock() {
                            *requested = response.permission_mode.clone();
                        }
                        self.event_sink
                            .emit(ClientEvent::PermissionModeChanged {
                                mode: response.permission_mode,
                            })
                            .await;
                        self.emit_controls_snapshot().await;
                        Ok(())
                    }
                    Err(error) => Err(ClientError::Rejected {
                        message: format!("set_proactivity_level failed: {error}"),
                    }),
                }
            }

            ClientCommand::SetReasoningSelection { selection } => {
                let _settings_guard = self.settings_write_lock.lock().await;
                let handle: Arc<dyn OrchestratorHandle> = self.inner.orchestrator.clone();
                let requested = decode_reasoning_selection(selection);
                let previous = handle.conversation_controls().await.map(|controls| {
                    (
                        controls.requested_reasoning_selection,
                        controls.effective_reasoning_selection,
                        controls.reasoning_spec.selections_persistable,
                    )
                });
                let settings_path = self.lingxi_home.join("settings.json");
                if let Err(error) = handle.set_reasoning_selection(requested).await {
                    return Err(ClientError::Rejected {
                        message: format!("set_reasoning_selection failed: {error}"),
                    });
                }

                // The engine is authoritative: an unsupported selection is
                // reset to Auto rather than nearest-mapped. Persist only the
                // validated/effective value so an invalid request cannot
                // poison the next session's default.
                let (effective, persistable) = handle
                    .conversation_controls()
                    .await
                    .map(|controls| {
                        (
                            controls.effective_reasoning_selection,
                            controls.reasoning_spec.selections_persistable,
                        )
                    })
                    .unwrap_or((lingxi_core::host::ReasoningSelection::Automatic, true));
                let persisted_default = if persistable {
                    effective
                } else {
                    lingxi_core::host::ReasoningSelection::Automatic
                };
                if let Err(error) =
                    command_api::builtins::effort::persist_reasoning_default_selection_at(
                        &settings_path,
                        Some(&persisted_default),
                    )
                {
                    let rollback = previous
                        .as_ref()
                        .map(|(requested, _, _)| requested.clone())
                        .unwrap_or(lingxi_core::host::ReasoningSelection::Automatic);
                    let _ = handle.set_reasoning_selection(rollback.clone()).await;
                    let previous_default = previous.as_ref().map_or(
                        lingxi_core::host::ReasoningSelection::Automatic,
                        |(_, effective, persistable)| {
                            persistable
                                .then_some(effective.clone())
                                .unwrap_or(lingxi_core::host::ReasoningSelection::Automatic)
                        },
                    );
                    let _ = command_api::builtins::effort::persist_reasoning_default_selection_at(
                        &settings_path,
                        Some(&previous_default),
                    );
                    return Err(ClientError::Rejected {
                        message: format!("persist reasoning selection failed: {error}"),
                    });
                }
                self.emit_controls_snapshot().await;
                Ok(())
            }

            ClientCommand::SetFastMode { enabled } => {
                let handle: Arc<dyn OrchestratorHandle> = self.inner.orchestrator.clone();
                let previous = handle.fast_mode().await;
                handle
                    .set_fast_mode(enabled)
                    .await
                    .map_err(|e| ClientError::Rejected {
                        message: format!("set_fast_mode failed: {e}"),
                    })?;
                let active = handle.fast_mode().await;
                if self.inner.interactive_launch {
                    if let Err(error) = fast_mode_preference::save(&self.lingxi_home, active) {
                        let _ = handle.set_fast_mode(previous).await;
                        return Err(ClientError::Internal {
                            message: format!("save Fast mode preference failed: {error}"),
                        });
                    }
                }
                self.event_sink
                    .emit(ClientEvent::FastModeChanged { enabled: active })
                    .await;
                Ok(())
            }

            // ── Provider credentials ────────────────────────────────────────
            // Mobile uses the same CredentialManager instance as the live
            // multi-provider client. Settings writes therefore become visible
            // to the next request immediately; secret values are never echoed.
            // ── Model ──────────────────────────────────────────────────────
            ClientCommand::SetModel { model } => {
                let model_selection = model.into_projection();
                let listings = self.inner.orchestrator.list_model_listings().await;
                let (source, route_hint) = split_model_selection_source(model_selection, &listings);
                let selected = self
                    .switch_model_and_remember(lingxi_core::host::ModelSelectionRequest::Select {
                        source,
                        route_hint,
                        origin: lingxi_core::host::ModelSelectionOrigin::Sdk,
                        validation:
                            lingxi_core::host::ModelValidationMode::GzrAbortAfterFiveSeconds,
                    })
                    .await?;
                self.restore_preferred_reasoning_selection().await;
                self.event_sink
                    .emit(ClientEvent::ModelChanged {
                        model: selected,
                        model_source: lower_model_source(
                            self.inner
                                .orchestrator
                                .get_status_snapshot()
                                .await
                                .model_source
                                .as_ref(),
                        ),
                    })
                    .await;
                self.emit_controls_snapshot().await;
                Ok(())
            }
            ClientCommand::RefreshProviderCatalog { trigger } => {
                if let Some(source) = &self.inner.official_catalog {
                    let trigger = trigger
                        .parse()
                        .map_err(|e: String| ClientError::Internal { message: e })?;
                    if let Err(error) = source.trigger(trigger).await {
                        tracing::warn!(%error, "official provider directory refresh failed; keeping current snapshot");
                    }
                }
                self.emit_listing(ProtocolListingKind::Models).await;
                Ok(())
            }
            ClientCommand::ListModels => {
                self.emit_listing(ProtocolListingKind::Models).await;
                Ok(())
            }

            // ── Slash commands ──────────────────────────────────────────────
            // Display-only (`type: "local"`) commands surface as a TextDelta; a
            // `type: "prompt"` command (`/loop`, Markdown/Plugin) runs its
            // expanded prompt AS a turn through the SAME streaming path as
            // `SendPrompt` (claude-code injects the expanded prompt as the user
            // message), so a typed `/loop` actually schedules + executes.
            ClientCommand::RunSlashCommand {
                raw,
                images,
                turn_id,
            } => {
                self.submit_slash_command(raw, images, turn_id, _transition, _scheduled_guard)
                    .await
            }

            ClientCommand::UpdateSettings {
                destination,
                patch_json,
            } => {
                self.apply_settings_patch(destination, &patch_json, self.connection_sink.as_ref())
                    .await;
                Ok(())
            }
            ClientCommand::UpdatePermissionRules {
                destination,
                behavior,
                add,
                remove,
            } => {
                self.apply_permission_rule_update(
                    destination,
                    behavior,
                    add,
                    remove,
                    self.connection_sink.as_ref(),
                )
                .await;
                Ok(())
            }
            ClientCommand::SetDefaultPermissionMode { destination, mode } => {
                self.apply_default_permission_mode(
                    destination,
                    mode,
                    self.connection_sink.as_ref(),
                )
                .await;
                Ok(())
            }
            ClientCommand::UpdateWorkspaceDirectories {
                destination,
                add,
                remove,
            } => {
                self.apply_workspace_directories_update(
                    destination,
                    add,
                    remove,
                    self.connection_sink.as_ref(),
                )
                .await;
                Ok(())
            }
            ClientCommand::UpsertMcpServer {
                scope,
                name,
                config_json,
            } => {
                self.apply_mobile_mcp_write(scope, &name, Some(&config_json))
                    .await;
                Ok(())
            }
            ClientCommand::RemoveMcpServer { scope, name } => {
                self.apply_mobile_mcp_write(scope, &name, None).await;
                Ok(())
            }
            ClientCommand::SkillAdmin { command } => {
                self.apply_skill_admin(command, self.connection_sink.as_ref())
                    .await;
                Ok(())
            }
            ClientCommand::McpAdmin { command } => {
                self.apply_mcp_admin(command, self.connection_sink.as_ref())
                    .await;
                Ok(())
            }
            ClientCommand::PluginAdmin { command } => {
                self.apply_plugin_admin(command, self.connection_sink.as_ref())
                    .await;
                Ok(())
            }
            ClientCommand::HookAdmin { command } => {
                self.apply_hook_admin(command, self.connection_sink.as_ref())
                    .await;
                Ok(())
            }

            // ── Listings ────────────────────────────────────────────────────
            ClientCommand::RefreshListings { which } => {
                for kind in which {
                    self.emit_listing(kind).await;
                }
                Ok(())
            }
            ClientCommand::ListSessionAgents => self.emit_session_agent_list().await,
            ClientCommand::LoadSessionAgentTranscript { agent_id } => {
                self.emit_session_agent_transcript(agent_id).await
            }

            // ── Auth ─────────────────────────────────────────────────────────
            // ── Compaction ─────────────────────────────────────────────────
            ClientCommand::ForceCompact => {
                let handle: Arc<dyn OrchestratorHandle> = self.inner.orchestrator.clone();
                match handle.force_compact().await {
                    Ok(summary) => {
                        // Same gate as the task-message reply: `/compact` is
                        // issued BETWEEN turns by construction, and
                        // `CompactionCompleted` is live-turn payload, so the
                        // turn-scoped sink drops the confirmation in exactly the
                        // case the user asked for it.
                        self.connection_sink
                            .emit(ClientEvent::CompactionCompleted {
                                messages_before: summary.messages_before,
                                messages_after: summary.messages_after,
                                bytes_saved: summary.bytes_saved,
                                summary: client::protocol::text::ClientTextDto::from_projection(
                                    &summary.summary,
                                )
                                .expect("compaction summary is text"),
                            })
                            .await;
                        Ok(())
                    }
                    Err(e) => Err(ClientError::Internal {
                        message: format!("force_compact failed: {e}"),
                    }),
                }
            }

            // ── Session control ──────────────────────────────────────────────
            ClientCommand::ClearSession => {
                // Mid-turn semantics (plan §2): reject while a turn is in flight.
                let mid_turn = self.active_cancel.lock().await.is_some();
                if mid_turn {
                    return Err(ClientError::Rejected {
                        message: "cannot clear the session while a turn is in flight".into(),
                    });
                }
                let handle: Arc<dyn OrchestratorHandle> = self.inner.orchestrator.clone();
                handle
                    .clear_session()
                    .await
                    .map_err(|e| ClientError::Internal {
                        message: format!("clear_session failed: {e}"),
                    })?;
                self.retarget_session_writer(
                    handle.current_session_id().await,
                    &self.session_cwd(),
                )
                .await?;
                self.event_sink.emit(ClientEvent::SessionEnded).await;
                let _ = self
                    .session_lifecycle_tx
                    .send(handle.current_session_id().await.as_uuid().to_string());
                Ok(())
            }
            ClientCommand::RequestExit => {
                if let Some(scheduler) = self.inner.wakeup_scheduler.get() {
                    tool_cron::stop_dynamic_loop(Some(scheduler)).await;
                }
                let handle: Arc<dyn OrchestratorHandle> = self.inner.orchestrator.clone();
                handle.request_exit().await;
                Ok(())
            }

            // ── Sessions / history (SESSIONS/HISTORY) ────────────────────────
            //
            // `ListSessions` enumerates the on-disk JSONL catalog
            // (`<lingxi_home>/projects/<sanitized cwd>/*.jsonl`) via the shared
            // `session::jsonl::list_recent_sessions`, lowers each row through the
            // shared `client::adapter::lower_session_metadata`, and replies with a
            // `SessionList` event — the same listing surface the bridge-server
            // router uses (decision §0.2). An empty / missing catalog replies with
            // an empty list (the loader's `EmptyDirectory` is not an error here —
            // it is "no resumable sessions yet").
            ClientCommand::ListSessions { limit, mode } => {
                let limit = limit.map_or(DEFAULT_SESSION_LIST_LIMIT, |l| l as usize);
                self.emit_session_list(limit, mode).await;
                Ok(())
            }

            ClientCommand::ForkSession {
                session_id,
                target_mode,
            } => {
                if self.active_cancel.lock().await.is_some() {
                    return Err(ClientError::Rejected {
                        message: "cannot fork a session while a turn is in flight".into(),
                    });
                }
                let canonical = session_id.strip_prefix("sess:").unwrap_or(&session_id);
                let source_uuid =
                    uuid::Uuid::parse_str(canonical).map_err(|error| ClientError::Rejected {
                        message: format!("fork: malformed session id {session_id:?}: {error}"),
                    })?;
                let target_mode = match target_mode {
                    SessionModeDto::Chat => session::jsonl::SessionMode::Chat,
                    SessionModeDto::Code => session::jsonl::SessionMode::Code,
                };
                let cwd = self.session_cwd();
                let source_id = lingxi_core::types::SessionId::from_uuid(source_uuid);
                let source_uuid_text = source_uuid.to_string();
                if source_uuid != handle.current_session_id().await.as_uuid() {
                    return Err(ClientError::Rejected {
                        message: "fork: select the source conversation first".into(),
                    });
                }
                let source_path = self.inner.session_writer.active_path();
                let source_authority = self
                    .inner
                    .session_writer
                    .active_transcript_authority()
                    .ok_or_else(|| ClientError::Rejected {
                        message: "fork: active session has no captured source".into(),
                    })?;
                let live = lingxi_core::host::live_sessions::LiveSessionDir::at_live(
                    self.lingxi_home.join("sessions"),
                );
                let source_lease = live
                    .claim_session_id(&source_uuid_text, std::process::id())
                    .map_err(|error| ClientError::Rejected {
                        message: format!("fork: source session is in use: {error}"),
                    })?
                    .into_shared();
                let authority = crate::mobile::transcript::MobileTranscriptSessionSwitcher::new(
                    self.lingxi_home.clone(),
                )
                .writer(source_id)
                .await
                .map_err(|error| ClientError::Rejected {
                    message: format!("fork: source transcript authority failed: {error}"),
                })?;
                let source = tokio::task::spawn_blocking(move || {
                    authority.with_transaction(|_| {
                        let bytes = source_authority.read_checked()?;
                        String::from_utf8(bytes).map_err(|error| {
                            lingxi_core::host::FsError::Io(error.to_string()).into()
                        })
                    })
                })
                .await
                .map_err(|error| ClientError::Internal {
                    message: format!("fork: source capture task failed: {error}"),
                })?
                .map_err(|error| ClientError::Rejected {
                    message: format!("fork: source transcript unavailable: {error}"),
                })?;
                let loaded = session::jsonl::loader::route_captured_session_source(
                    &source_path,
                    source_uuid,
                    &source,
                )
                .map_err(|error| ClientError::Rejected {
                    message: format!("fork: invalid source: {error}"),
                })?;
                if loaded.malformed_line_count != 0 {
                    return Err(ClientError::Rejected {
                        message: "fork: source transcript is malformed".into(),
                    });
                }
                let source_mode = session::jsonl::JsonlWriter::fixed_session_mode_from_source(
                    &source,
                    &source_uuid_text,
                )
                .map_err(|error| ClientError::Rejected {
                    message: format!("fork: invalid source mode: {error}"),
                })?;
                if source_mode != target_mode {
                    return Err(ClientError::Rejected {
                        message: "fork: the target mode must match the source session".into(),
                    });
                }
                let target_uuid = uuid::Uuid::new_v4();
                let _target_lease = live
                    .claim_session_id(&target_uuid.to_string(), std::process::id())
                    .map_err(|error| ClientError::Rejected {
                        message: format!("fork: could not claim branch session: {error}"),
                    })?
                    .into_shared();
                let recovery = crate::branch_recovery::capture_branch_recovery(
                    &self.lingxi_home,
                    source_uuid,
                    source_lease.clone(),
                )
                .await
                .map_err(|error| ClientError::Rejected {
                    message: format!("fork: resume the original session first: {error}"),
                })?;
                orchestrator::native_computer::validate_independent_branch(
                    source_uuid,
                    &source,
                    &loaded.messages_in_order,
                    recovery.as_ref(),
                )
                .map_err(|message| ClientError::Rejected { message })?;
                let result = session::branch::create_branch_from_captured(
                    session::branch::CapturedBranch {
                        lingxi_home: &self.lingxi_home,
                        source_cwd: &cwd,
                        target_cwd: &cwd,
                        source_session_id: source_uuid,
                        target_session_id: target_uuid,
                        source_content: &source,
                        messages: &loaded.messages_in_order,
                        custom_title: None,
                        mode: Some(target_mode),
                    },
                    self.host_fs.clone(),
                )
                .await
                .map_err(|error| ClientError::Rejected {
                    message: format!("fork: could not duplicate session {session_id}: {error}"),
                })?;
                let published =
                    result
                        .authority
                        .read_checked()
                        .map_err(|error| ClientError::Rejected {
                            message: format!("fork: published session changed: {error}"),
                        })?;
                if published != result.content.as_bytes() {
                    return Err(ClientError::Rejected {
                        message: "fork: published session changed".into(),
                    });
                }
                drop(source_lease);
                self.event_sink
                    .emit(ClientEvent::SessionForked {
                        source_session_id: source_uuid.to_string(),
                        session_id: result.result.new_session_id.to_string(),
                        mode: lower_session_mode(target_mode),
                    })
                    .await;
                Ok(())
            }

            // `NewSession` swaps the connection's orchestrator to a fresh session
            // (decision §0.5 — `session_id` is a connection attribute). The
            // orchestrator handle's `clear_session` mints a brand-new `SessionId`
            // and resets the in-memory history + JSONL parent chain; we then read
            // the new id back and confirm with `SessionStarted`. An optional
            // `model` override is applied via `switch_model` (the only New-session
            // knob is validated before mutation). A cwd override moves only
            // the new draft through the shared owned directory transition.
            ClientCommand::NewSession {
                cwd,
                model,
                mode: _,
            } => {
                let requested_workspace = cwd
                    .as_deref()
                    .filter(|path| !path.is_empty())
                    .map(|path| self.workspace_target(path))
                    .transpose()?;
                // Reject mid-turn (same contract as `ClearSession`): a new session
                // must not race an in-flight turn.
                let mid_turn = self.active_cancel.lock().await.is_some();
                if mid_turn {
                    return Err(ClientError::Rejected {
                        message: "cannot start a new session while a turn is in flight".into(),
                    });
                }
                // Parse the model-source carrier before session mutation. The
                // orchestrator performs source-aware route and Native validation
                // when the fresh session applies the selection.
                let requested_model = match model {
                    Some(model) => {
                        let model_selection = model.into_projection();
                        let listings = self.inner.orchestrator.list_model_listings().await;
                        let (source, route_hint) =
                            split_model_selection_source(model_selection, &listings);
                        Some(lingxi_core::host::ModelSelectionRequest::Select {
                            source,
                            route_hint,
                            origin: lingxi_core::host::ModelSelectionOrigin::Sdk,
                            validation:
                                lingxi_core::host::ModelValidationMode::GzrAbortAfterFiveSeconds,
                        })
                    }
                    None => None,
                };
                if let Some(request) = requested_model.as_ref() {
                    self.inner
                        .orchestrator
                        .validate_model_selection(request)
                        .await
                        .map_err(|error| ClientError::Internal {
                            message: format!("new session model validation failed: {error}"),
                        })?;
                }
                let handle: Arc<dyn OrchestratorHandle> = self.inner.orchestrator.clone();
                let previous_permission_mode = handle
                    .permission_mode()
                    .await
                    .unwrap_or_else(|| self.inner.session_default_permission_mode.clone());
                let new_session_permission_mode = self
                    .restore_preferred_permission_mode(&self.inner.session_default_permission_mode)
                    .await?;
                if let Err(error) = handle.clear_session().await {
                    let _ = self
                        .restore_session_permission_mode(&previous_permission_mode)
                        .await;
                    return Err(ClientError::Internal {
                        message: format!("new session (clear_session) failed: {error}"),
                    });
                }
                handle
                    .set_plan_mode(false)
                    .await
                    .map_err(|error| ClientError::Internal {
                        message: error.to_string(),
                    })?;
                if let Some((logical, _)) = requested_workspace {
                    self.change_workspace_inner(&logical.to_string_lossy())
                        .await?;
                }
                self.inner
                    .session_cwd
                    .restore_project_root(self.inner.session_cwd.cwd());
                let new_session_id = handle.current_session_id().await;
                self.retarget_session_writer(new_session_id, &self.session_cwd())
                    .await?;
                self.inner
                    .session_writer
                    .append_mobile_empty_session(
                        &new_session_id.as_uuid().to_string(),
                        "新对话",
                        &self.session_cwd(),
                    )
                    .await
                    .map_err(|error| ClientError::Internal {
                        message: format!("new session anchor failed: {error}"),
                    })?;
                self.ensure_mobile_session_anchor().await?;
                self.persist_session_permission_mode(&new_session_permission_mode)
                    .await?;
                if let Some(request) = requested_model {
                    self.switch_model_and_remember(request).await?;
                }
                self.restore_preferred_reasoning_selection().await;
                self.restore_preferred_fast_mode().await;
                // Mobile clients persist this value as the resumable catalog key.
                // `SessionId::Display` is presentation-oriented (`sess:<uuid>`),
                // while the JSONL filename and ResumeSession contract use the
                // bare UUID. Never leak the display prefix into persisted state.
                let session_id = new_session_id.as_uuid().to_string();
                let started_mode = handle.conversation_mode().await;
                self.event_sink
                    .emit(ClientEvent::SessionStarted {
                        session_id: session_id.clone(),
                        mode: lower_session_mode(started_mode.mode),
                    })
                    .await;
                self.emit_controls_snapshot().await;
                let _ = self.session_lifecycle_tx.send(session_id);
                Ok(())
            }

            // A UUID alone cannot identify the source selected by the host.
            // Exact-source mobile resumes use resume_workspace_session.
            ClientCommand::ResumeSession { .. } => Err(ClientError::Rejected {
                message: "resume requires the selected transcript path".into(),
            }),
            // ── Background tasks (v3 Phase 1: workflow-on-mobile) ───────────
            //
            // The Task command family routes to the real mobile `TaskRegistry`
            // now (it was a documented no-op while `task_registry: None`).
            // Replies ride the pre-existing (previously emitter-less) DTOs:
            // one `TaskRow` per record, one `TaskOutputChunk`, one
            // `TaskStatusChanged` after a stop.
            ClientCommand::TaskList { status_filter, .. } => {
                let filter = lingxi_core::host::task_registry::TaskListFilter {
                    status: status_filter.map(|s| {
                        match s {
                            client::protocol::listings::TaskStatusDto::Pending => "pending",
                            client::protocol::listings::TaskStatusDto::Running => "running",
                            client::protocol::listings::TaskStatusDto::Paused => "paused",
                            client::protocol::listings::TaskStatusDto::Completed => "completed",
                            client::protocol::listings::TaskStatusDto::Failed => "failed",
                            // The DTO's user-stop variant maps back to the
                            // engine's terminal "killed" wire status (the same
                            // reconciliation as `lower_task_status`).
                            _ => "killed",
                        }
                        .to_string()
                    }),
                };
                let registry: &dyn lingxi_core::host::task_registry::TaskRegistryHandle =
                    &*self.inner.task_registry;
                let records = registry
                    .list(filter)
                    .await
                    .map_err(|e| ClientError::Internal {
                        message: format!("task list failed: {e}"),
                    })?;
                for record in &records {
                    let task = client::adapter::lowering::lower_task_record(record);
                    self.event_sink.emit(ClientEvent::TaskRow { task }).await;
                }
                Ok(())
            }
            ClientCommand::TaskOutput { task_id, offset } => {
                let registry: &dyn lingxi_core::host::task_registry::TaskRegistryHandle =
                    &*self.inner.task_registry;
                let chunk = registry.output(&task_id, Some(offset)).await.map_err(|e| {
                    ClientError::Internal {
                        message: format!("task output failed: {e}"),
                    }
                })?;
                let (task_id, content, total_lines, truncated) =
                    client::adapter::lowering::lower_task_output_chunk(&chunk);
                self.event_sink
                    .emit(ClientEvent::TaskOutputChunk {
                        task_id,
                        content,
                        total_lines,
                        truncated,
                    })
                    .await;
                Ok(())
            }
            ClientCommand::TaskMessage { task_id, message } => {
                if !self.inner.orchestrator.workspace_trusted().await {
                    return Err(ClientError::Rejected {
                        message: "Trust this workspace before messaging a task".into(),
                    });
                }
                let registry: &dyn lingxi_core::host::task_registry::TaskRegistryHandle =
                    &*self.inner.task_registry;
                let message_source = Utf16JsonProjection::from(message);
                registry
                    .send_human_task_message(&task_id, &message_source)
                    .await
                    .map_err(|error| ClientError::Rejected {
                        message: format!("task message failed: {error}"),
                    })?;
                // Connection-scoped: the user sent this outside any turn, so the
                // turn gate would drop it (see `connection_sink`).
                self.connection_sink
                    .emit(ClientEvent::SystemNotice {
                        message: format!("Message accepted for task {task_id}").into(),
                        is_error: false,
                    })
                    .await;
                Ok(())
            }
            ClientCommand::TaskStop { task_id } => {
                let registry: &dyn lingxi_core::host::task_registry::TaskRegistryHandle =
                    &*self.inner.task_registry;
                let record = registry
                    .kill(&task_id)
                    .await
                    .map_err(|e| ClientError::Internal {
                        message: format!("task stop failed: {e}"),
                    })?;
                if record.task_type != "local_workflow" {
                    self.event_sink
                        .emit(ClientEvent::TaskStatusChanged {
                            task_id: record.task_id.clone(),
                            status: client::adapter::lowering::lower_task_status(&record.status),
                            origin_session_id: None,
                            // A user stop is `killed`, never `failed`.
                            error: None,
                        })
                        .await;
                }
                Ok(())
            }
            ClientCommand::ResumeWorkflow { task_id } => {
                let registry: &dyn lingxi_core::host::task_registry::TaskRegistryHandle =
                    &*self.inner.task_registry;
                let resume_session = self
                    .inner
                    .active_session_uuid
                    .lock()
                    .ok()
                    .map(|guard| guard.clone())
                    .unwrap_or_default();
                let mut workflow = registry
                    .list_workflows()
                    .await
                    .map_err(|error| ClientError::Internal {
                        message: format!("workflow list failed: {error}"),
                    })?
                    .into_iter()
                    .find(|workflow| workflow.task_id == task_id);
                if workflow.is_none() && self.active_session_id() == resume_session {
                    // Terminal task GC can remove the live row while that
                    // workflow's validated recovery checkpoint remains durable.
                    self.inner
                        .workflow_checkpoints
                        .adopt_task(&resume_session, &task_id, self.inner.task_registry.as_ref())
                        .await;
                    workflow = registry
                        .list_workflows()
                        .await
                        .map_err(|error| ClientError::Internal {
                            message: format!("workflow list failed: {error}"),
                        })?
                        .into_iter()
                        .find(|workflow| workflow.task_id == task_id);
                }
                let workflow = workflow.ok_or_else(|| ClientError::NotFound {
                    message: format!("workflow task {task_id}"),
                })?;
                let still_active = self
                    .inner
                    .active_session_uuid
                    .lock()
                    .ok()
                    .map(|guard| guard.clone())
                    .unwrap_or_default();
                if still_active != resume_session {
                    return Err(ClientError::Rejected {
                        message: "cannot resume workflow while the active session is changing"
                            .to_string(),
                    });
                }
                if workflow.status != "paused" {
                    return Err(ClientError::Rejected {
                        message: format!("workflow task {task_id} is not paused"),
                    });
                }
                let run_id = workflow
                    .run_id
                    .clone()
                    .ok_or_else(|| ClientError::Rejected {
                        message: format!("workflow task {task_id} has no resumable run id"),
                    })?;
                let script_path =
                    workflow
                        .script_path
                        .clone()
                        .ok_or_else(|| ClientError::Rejected {
                            message: format!("workflow task {task_id} has no persisted script"),
                        })?;
                let args = workflow
                    .args
                    .as_deref()
                    .map(serde_json::from_str)
                    .transpose()
                    .map_err(|error| ClientError::Rejected {
                        message: format!("workflow task {task_id} has invalid args: {error}"),
                    })?;
                let launch_spec = tool_workflow::WorkflowLaunchSpec {
                    script_path: Some(script_path),
                    args,
                    resume_from_run_id: Some(run_id.clone()),
                    session_uuid: Some(resume_session.clone()),
                    ..Default::default()
                };
                let launched = self
                    .inner
                    .workflow_launcher
                    .launch(launch_spec)
                    .await
                    .map_err(|error| ClientError::Rejected {
                        message: error.to_string(),
                    })?;
                let new_record = registry
                    .get(&launched.task_id)
                    .await
                    .map_err(|error| ClientError::Internal {
                        message: format!("resumed workflow lookup failed: {error}"),
                    })?
                    .ok_or_else(|| ClientError::Internal {
                        message: format!("resumed workflow task {} disappeared", launched.task_id),
                    })?;
                self.event_sink
                    .emit(ClientEvent::WorkflowResumed {
                        previous_task_id: task_id,
                        task: client::adapter::lowering::lower_task_record(&new_record),
                        run_id,
                        origin_session_id: Some(resume_session),
                    })
                    .await;
                Ok(())
            }

            // ── Host-driven / reserved in the foundation ────────────────────
            //
            // The `#[non_exhaustive]` enum requires a catch-all for commands
            // this host does not route.
            other => {
                tracing::debug!(
                    ?other,
                    "engine-mobile: command not routed by submit in the foundation"
                );
                Ok(())
            }
        }
    }
}

#[cfg_attr(feature = "uniffi", uniffi::export(async_runtime = "tokio"))]
impl MobileEngineHandle {
    /// Test a provider endpoint without exposing a stored credential to the
    /// foreign host or mutating the live engine configuration.
    ///
    /// The request uses each provider's model-list endpoint because it verifies
    /// DNS/TLS, authentication, and the selected model without consuming
    /// inference tokens. An optional draft credential takes precedence over the
    /// secure-store value and is never persisted.

    /// Reconcile only client-persisted IDs against this exact session. The
    /// transition guard and store lock cover retarget, admission and claims;
    /// this query never emits lifecycle events or advances replay cursors.
    pub async fn query_turn_admissions(
        &self,
        expected_session_id: String,
        turn_ids: Vec<u64>,
    ) -> Result<Vec<MobileTurnAdmissionDto>, ClientError> {
        let _transition = self.loop_transition.lock().await;
        if expected_session_id != self.active_session_id() {
            return Err(ClientError::Rejected {
                message: "turn admission query belongs to another session".into(),
            });
        }
        let mut facts = self
            .durable_turns
            .query_admissions(&expected_session_id, &turn_ids)
            .map_err(Self::map_durable_turn_error)?;
        let active = self.active_cancel.lock().await;
        for fact in &mut facts {
            let owner_id = fact
                .recovery
                .as_ref()
                .map_or(fact.turn_id, |snapshot| snapshot.turn_id);
            fact.executor_active = active.as_ref().is_some_and(|turn| {
                turn.session_id == expected_session_id
                    && turn.turn_id == Some(owner_id)
                    && !turn.completed.load(Ordering::Acquire)
            });
        }
        Ok(facts)
    }

    /// The tokio runtime [`tokio::runtime::Id`] (as a string token) this async
    /// export RESOLVES ON (plan F3-07).
    ///
    /// This is a genuine async `#[uniffi::export(async_runtime = "tokio")]`
    /// method, so polling it travels the EXACT foreign-executor path `submit`
    /// does: `UniFFI` hands the returned future to the registered tokio runtime —
    /// the handle-owned `rt-multi-thread` runtime — which polls it to completion.
    /// It reads `tokio::runtime::Handle::current()` (which panics outside a tokio
    /// context) and returns that runtime's id token. The
    /// `async_submit_resolves_on_handle_runtime` test asserts the returned token
    /// equals [`Self::runtime_id`], proving the async export awaits on the
    /// handle-owned runtime rather than a transient ambient one — i.e. that the
    /// foreign async executor is registered to THIS runtime.
    pub async fn observed_runtime_id(&self) -> String {
        // `Handle::current()` resolves the runtime the polling thread is bound to.
        // Yield once so the value is read AFTER an actual await point — the future
        // is genuinely driven by the executor, not resolved eagerly on the caller.
        tokio::task::yield_now().await;
        format!("{:?}", tokio::runtime::Handle::current().id())
    }

    /// Inspect the mobile Linux runtime/rootfs status exposed by the current
    /// mobile platform backend.
    pub async fn mobile_linux_status(&self) -> Result<MobileLinuxStatusDto, MobileEngineError> {
        let Some(runtime) = self.inner.mobile_linux.as_ref() else {
            return Err(MobileEngineError::PlatformUnavailable);
        };

        Self::read_mobile_linux_status(runtime.as_ref()).await
    }

    /// Re-run rootfs verification and return the updated status.
    pub async fn verify_mobile_linux_rootfs(
        &self,
    ) -> Result<MobileLinuxStatusDto, MobileEngineError> {
        let Some(runtime) = self.inner.mobile_linux.as_ref() else {
            return Err(MobileEngineError::PlatformUnavailable);
        };
        let status = runtime.verify_rootfs().await.map_err(|e| {
            MobileEngineError::Internal(format!("verify_mobile_linux_rootfs failed: {e}"))
        })?;
        let capability = runtime.probe_capability().await;
        Ok(lower_mobile_linux_status(capability, status))
    }

    /// Attempt a non-destructive rootfs repair and return the updated status.
    pub async fn repair_mobile_linux_rootfs(
        &self,
    ) -> Result<MobileLinuxStatusDto, MobileEngineError> {
        let Some(runtime) = self.inner.mobile_linux.as_ref() else {
            return Err(MobileEngineError::PlatformUnavailable);
        };
        let status = runtime.repair_rootfs().await.map_err(|e| {
            MobileEngineError::Internal(format!("repair_mobile_linux_rootfs failed: {e}"))
        })?;
        let capability = runtime.probe_capability().await;
        Ok(lower_mobile_linux_status(capability, status))
    }

    /// Reset the managed rootfs state and return the updated status.
    pub async fn reset_mobile_linux_rootfs(
        &self,
    ) -> Result<MobileLinuxStatusDto, MobileEngineError> {
        let Some(runtime) = self.inner.mobile_linux.as_ref() else {
            return Err(MobileEngineError::PlatformUnavailable);
        };
        let status = runtime.reset_rootfs().await.map_err(|e| {
            MobileEngineError::Internal(format!("reset_mobile_linux_rootfs failed: {e}"))
        })?;
        let capability = runtime.probe_capability().await;
        Ok(lower_mobile_linux_status(capability, status))
    }
}

impl MobileEngineHandle {
    async fn submit_on_runtime(
        &self,
        command: ClientCommand,
        source_session: Option<String>,
        follow_up: Option<(u64, msgqueue::QueuePriority)>,
    ) -> Result<(), ClientError> {
        // A questionnaire parks work that can itself be holding the transition
        // lock (for example, a long-running workflow). Its answer is
        // connection-scoped and only resolves the broker's oneshot, so waiting
        // behind that lock turns the native sheet's submit spinner into a
        // deadlock. Resolve these commands before serializing session state.
        match command {
            ClientCommand::Cancel { turn_id } => self.cancel_active_turn_for_session(turn_id, source_session.as_deref()).await,
            ClientCommand::PrepareSessionHandoff { request_id, target_mode } => {
                let sink = self.connection_sink.clone();
                self.handoffs
                    .prepare(
                        self.inner.orchestrator.clone(),
                        request_id,
                        target_mode,
                        move |event| {
                            let sink = sink.clone();
                            async move { sink.emit(event).await }
                        },
                    )
                    .await
                    .map_err(|message| ClientError::Rejected { message })
            }
            ClientCommand::CancelSessionHandoff { request_id } => {
                self.handoffs.cancel(&request_id);
                Ok(())
            }
            ClientCommand::RetrySessionHandoff { request_id } => {
                let sink = self.connection_sink.clone();
                self.handoffs
                    .retry(self.inner.orchestrator.clone(), request_id, move |event| {
                        let sink = sink.clone();
                        async move { sink.emit(event).await }
                    })
                    .await
                    .map_err(|message| ClientError::Rejected { message })
            }
            ClientCommand::UpdatePromptSuggestionContext {
                session_id,
                focus,
                input_empty,
                pending_permission,
                elicitation_active,
            } => self
                .inner
                .orchestrator
                .update_prompt_suggestion_context(
                    lingxi_core::host::orchestrator::PromptSuggestionContext {
                        session_id,
                        focus,
                        input_empty,
                        pending_permission,
                        elicitation_active,
                    },
                )
                .await
                .map_err(|error| ClientError::Internal {
                    message: error.to_string(),
                }),
            ClientCommand::RecordPromptSuggestionSubmission { text } => self
                .inner
                .orchestrator
                .record_prompt_suggestion_submission(&text)
                .await
                .map_err(|error| ClientError::Internal {
                    message: error.to_string(),
                }),
            ClientCommand::PromptSuggestionFeedback {
                session_id,
                uuid,
                action,
            } => self
                .inner
                .orchestrator
                .prompt_suggestion_feedback(&session_id, &uuid, &action)
                .await
                .map_err(|error| ClientError::Internal {
                    message: error.to_string(),
                }),
            ClientCommand::AnswerAskUserQuestion {
                request_id,
                answers,
            } => {
                self.resolve_ask_user_question(request_id, Some(answers))
                    .await
            }
            ClientCommand::CancelAskUserQuestion { request_id } => {
                self.resolve_ask_user_question(request_id, None).await
            }
            ClientCommand::UiRender {
                request_id,
                request_json,
            } => {
                let request =
                    client::adapter::turn::parse_mod_ui_control_request(&request_json, "ui_render");
                self.emit_mod_ui_control_result(request_id, request).await
            }
            ClientCommand::UiClientModule { request_id, plugin } => {
                self.emit_mod_ui_control_result(
                    request_id,
                    Ok(Utf16JsonProjection::object(vec![
                        ("subtype".into(), "ui_client_module".into()),
                        ("plugin".into(), plugin.into()),
                    ])
                    .expect("UI module request is a flat object")),
                )
                .await
            }
            ClientCommand::UiMessage {
                request_id,
                request_json,
            } => {
                let request = client::adapter::turn::parse_mod_ui_control_request(
                    &request_json,
                    "ui_message",
                );
                self.emit_mod_ui_control_result(request_id, request).await
            }
            ClientCommand::UiClientFault {
                request_id,
                request_json,
            } => {
                let request = client::adapter::turn::parse_mod_ui_control_request(
                    &request_json,
                    "ui_client_fault",
                );
                self.emit_mod_ui_control_result(request_id, request).await
            }
            ClientCommand::UiClientPress {
                request_id,
                request_json,
            } => {
                let request = client::adapter::turn::parse_mod_ui_control_request(
                    &request_json,
                    "ui_client_press",
                );
                self.emit_mod_ui_control_result(request_id, request).await
            }
            ClientCommand::UiPress {
                request_id,
                request_json,
            } => {
                let request =
                    client::adapter::turn::parse_mod_ui_control_request(&request_json, "ui_press");
                self.emit_mod_ui_control_result(request_id, request).await
            }
            ClientCommand::UiInput {
                request_id,
                request_json,
            } => {
                let request =
                    client::adapter::turn::parse_mod_ui_control_request(&request_json, "ui_input");
                self.emit_mod_ui_control_result(request_id, request).await
            }
            ClientCommand::UiSelect {
                request_id,
                request_json,
            } => {
                let request =
                    client::adapter::turn::parse_mod_ui_control_request(&request_json, "ui_select");
                self.emit_mod_ui_control_result(request_id, request).await
            }
            ClientCommand::UiClientOperation {
                request_id,
                operation_json,
            } => {
                let operation =
                    client::adapter::turn::parse_mod_ui_client_operation(&operation_json);
                self.emit_mod_ui_client_operation_result(request_id, operation)
                    .await
            }
            ClientCommand::MediaServiceRequest { request }
                if request.validate().is_err() =>
            {
                Err(ClientError::Rejected {
                    message: "media service request failed validation".into(),
                })
            }
            ClientCommand::MediaServiceRequest { .. }
            | ClientCommand::MediaDeviceResponse { .. }
            | ClientCommand::MediaConnectionResponse { .. }
            | ClientCommand::MediaControlResponse { .. } => Err(ClientError::Rejected {
                message: "host-private media transport is not accepted by the mobile session command path".into(),
            }),
            command => Box::pin(self.submit_impl(command, source_session, follow_up)).await,
        }
    }

    /// Dispatch one non-turn Mod UI query directly to the currently mounted
    /// session handle. These commands bypass the live-turn/transition gate and
    /// report a response on the connection sink with their original correlator.
    async fn emit_mod_ui_control_result(
        &self,
        request_id: String,
        request: Result<lingxi_core::types::utf16_json::Utf16JsonProjection, String>,
    ) -> Result<(), ClientError> {
        let result = match request {
            Ok(request) => {
                let handle: Arc<dyn OrchestratorHandle> = self.inner.orchestrator.clone();
                handle.mod_ui_control(request).await
            }
            Err(error) => Err(lingxi_core::host::HandleError::ActionFailed(error)),
        };
        self.connection_sink
            .emit(client::adapter::turn::mod_ui_control_result_event(
                request_id, result,
            ))
            .await;
        Ok(())
    }

    /// Route one host-local UI VM operation to the current session handle.
    async fn emit_mod_ui_client_operation_result(
        &self,
        request_id: String,
        operation: Result<lingxi_core::types::utf16_json::Utf16JsonProjection, String>,
    ) -> Result<(), ClientError> {
        let result = match operation {
            Ok(operation) => {
                let handle: Arc<dyn OrchestratorHandle> = self.inner.orchestrator.clone();
                handle.mod_ui_client_operation(operation).await
            }
            Err(error) => Err(lingxi_core::host::HandleError::ActionFailed(error)),
        };
        self.connection_sink
            .emit(client::adapter::turn::mod_ui_client_operation_result_event(
                request_id, result,
            ))
            .await;
        Ok(())
    }

    /// Resolve a parked permission request on the connection-scoped gate (the
    /// inbound side of the inverted handshake). The gate owns the original tool
    /// name and rejects stale/unknown ids rather than accepting a phantom tap.
    async fn resolve_permission(
        &self,
        request_id: u64,
        response: PermissionResponseDto,
    ) -> Result<(), ClientError> {
        let resolved = self
            .inner
            .permission_gate
            .resolve(request_id, response, "")
            .await;
        if resolved {
            Ok(())
        } else {
            Err(ClientError::NotFound {
                message: format!("permission request {request_id} is no longer pending"),
            })
        }
    }

    /// Enumerate the on-disk resumable-session catalog and emit a `SessionList`
    /// event (SESSIONS/HISTORY).
    ///
    /// Reads `<lingxi_home>/projects/<sanitized cwd>/*.jsonl` via the shared
    /// `session::jsonl::list_recent_sessions` (the SAME enumerator the CLI
    /// `/resume` picker uses), capped at `limit`, then lowers each
    /// `SessionMetadata` row through the shared
    /// `client::adapter::lower_session_metadata` (decision §0.2). A missing /
    /// empty catalog (`LoaderError::EmptyDirectory`) is NOT an error here — it
    /// replies with an empty list ("no resumable sessions yet"); a real I/O
    /// failure is logged and also yields an empty list so the client always gets
    /// a reply.
    async fn emit_session_list(&self, limit: usize, mode: Option<SessionModeDto>) {
        match self
            .workspace_sessions_inner(
                MobileSessionDiscoveryScope::Repository,
                limit.min(u32::MAX as usize) as u32,
                mode.map(|mode| match mode {
                    SessionModeDto::Chat => session::jsonl::SessionMode::Chat,
                    SessionModeDto::Code => session::jsonl::SessionMode::Code,
                }),
            )
            .await
        {
            Ok(sessions) => {
                self.event_sink
                    .emit(ClientEvent::SessionList { sessions })
                    .await
            }
            Err(error) => {
                self.event_sink
                    .emit(ClientEvent::Error {
                        kind: ErrorKindDto::Internal,
                        message: format!("session catalog: {error}").into(),
                    })
                    .await
            }
        }
    }

    /// The catalog rows this connection can actually route to.
    ///
    /// The LIVE client config, not `OrchestratorHandle::list_model_listings` —
    /// see [`MobileRuntime::routable_listings`] for why the static catalog
    /// answers a different question than the one a picker is asking.
    ///
    /// The one exception is an EMPTY routable set. iOS always emits
    /// `routing.mobileEnabledProfiles`, so a fresh install with nothing
    /// configured sends `[]`, which `apply_mobile_profile_allowlist` treats as
    /// fail-closed and strips every profile. Nothing is routable in that state
    /// whatever we show, so fall back to the static catalog rather than hand the
    /// client an empty picker it can neither act on nor explain.
    async fn routable_model_listings(&self) -> Vec<lingxi_core::host::ModelListing> {
        if !self.inner.routable_listings.is_empty() {
            return self.inner.routable_listings.clone();
        }
        let handle: Arc<dyn OrchestratorHandle> = self.inner.orchestrator.clone();
        let listings = handle.list_model_listings().await;
        if !listings.is_empty() {
            return listings;
        }
        // An explicit empty mobile profile allowlist intentionally strips all
        // live routes. Keep a shortlist of what can be configured in this
        // runtime's captured region, including when a region change filtered
        // out every enabled profile.
        let providers: Vec<_> = llm_runtime::builtin_presets()
            .providers
            .into_iter()
            .filter(|provider| provider.regions.contains(&self.inner.provider_region))
            .collect();
        model_listings(&providers)
    }

    async fn resume_runtime_with_model_preference(
        &self,
        mut runtime: lingxi_core::host::ResumeRuntimeSnapshot,
    ) -> lingxi_core::host::ResumeRuntimeSnapshot {
        if self.inner.interactive_launch {
            if let Some(saved) = model_preference::load(&self.lingxi_home) {
                // Picker listings can fall back to unavailable built-ins. Only
                // live, enabled routes may restore an implicit preference.
                let listings = &self.inner.routable_listings;
                let current = self.inner.orchestrator.get_status_snapshot().await;
                let (model, profile) = model_preference::resolve(&saved, listings)
                    .unwrap_or((current.model, current.model_profile));
                runtime.model = model;
                runtime.model_profile = profile;
            }
        }
        runtime
    }

    async fn switch_model_and_remember(
        &self,
        request: lingxi_core::host::ModelSelectionRequest,
    ) -> Result<String, ClientError> {
        let handle: Arc<dyn OrchestratorHandle> = self.inner.orchestrator.clone();
        let previous = handle.get_status_snapshot().await;
        handle
            .select_model(request)
            .await
            .map_err(|error| ClientError::Internal {
                message: format!("switch_model failed: {error}"),
            })?;
        let current = handle.get_status_snapshot().await;
        let selected = lingxi_core::host::qualified_model_ref(
            &current.model,
            current.model_profile.as_deref(),
        );
        if self.inner.interactive_launch {
            if let Err(error) = model_preference::save(&self.lingxi_home, &selected) {
                let rollback = handle
                    .switch_model(&previous.model, previous.model_profile.as_deref())
                    .await;
                let message = match rollback {
                    Ok(()) => format!("save model preference failed: {error}"),
                    Err(rollback_error) => format!(
                        "save model preference failed: {error}; restore previous model failed: {rollback_error}"
                    ),
                };
                return Err(ClientError::Internal { message });
            }
        }
        Ok(selected)
    }

    /// Resolve a client-supplied model reference into the `(wire id, profile)`
    /// pair the orchestrator takes, REFUSING one no configured provider serves.
    ///
    /// [`lingxi_core::host::parse_model_ref`] falls back to treating an unresolvable
    /// reference as a bare wire id, so accepting one put `provider/model` —
    /// which is not a wire id at all — into `session.model`. Every turn of that
    /// session then 404'd, and because the transcript persists the session
    /// model, the failure outlived the session.
    async fn resolve_routable_model(
        &self,
        model: &str,
    ) -> Result<(String, Option<String>), ClientError> {
        let listings = &self.inner.routable_listings;
        let (model_id, profile) = lingxi_core::host::parse_model_ref(model, listings);
        let routable = listings.iter().any(|listing| {
            listing.request_model == model_id
                && profile
                    .as_deref()
                    .is_none_or(|wanted| listing.provider_id == wanted)
        });
        if routable {
            Ok((model_id, profile))
        } else {
            Err(ClientError::Rejected {
                message: format!(
                    "model {model:?} is not served by any configured provider; \
                     enable its provider in settings or pick another model"
                ),
            })
        }
    }

    /// Return the directory containing child-agent transcripts for the live
    /// connection session. The path is derived exclusively from engine-owned
    /// session state; callers never get to supply a filesystem path.
    async fn session_agent_dir(
        &self,
    ) -> Result<(lingxi_core::types::SessionId, std::path::PathBuf), ClientError> {
        let session_id = self.inner.orchestrator.current_session_id().await;
        let source = self
            .inner
            .session_writer
            .session_target_path(session_id)
            .ok_or_else(|| ClientError::Internal {
                message: "active session has no admitted transcript target".into(),
            })?;
        Ok((session_id, source.with_extension("").join("subagents")))
    }

    fn agent_summary_activity(
        messages: &[client::protocol::message::MessageDto],
    ) -> Option<ClientTextDto> {
        messages
            .iter()
            .rev()
            .flat_map(|message| message.blocks.iter())
            .find_map(|block| match block {
                client::protocol::message::MessageBlockDto::Text { text } => {
                    client::adapter::activity::summarize_activity_line(&text.code_units)
                }
                client::protocol::message::MessageBlockDto::Thinking { thinking, .. } => {
                    let units = thinking.encode_utf16().collect::<Vec<_>>();
                    client::adapter::activity::summarize_activity_line(&units)
                }
                _ => None,
            })
    }

    fn hide_agent_lifecycle_messages(
        messages: Vec<lingxi_core::types::ConversationMessage>,
    ) -> Vec<lingxi_core::types::ConversationMessage> {
        messages
            .into_iter()
            .filter(|message| {
                !matches!(
                    message,
                    lingxi_core::types::ConversationMessage::System {
                        subtype: Some(subtype),
                        ..
                    } if subtype.starts_with("agent_")
                )
            })
            .collect()
    }

    async fn read_agent_summary(
        agent_id: String,
        path: &std::path::Path,
    ) -> Option<SessionAgentSummaryDto> {
        let messages = Self::hide_agent_lifecycle_messages(
            session::agent_rows::read_transcript_messages(path.parent()?, &agent_id).await,
        )
        .into_iter()
        .filter(session_agent_conversation_is_visible)
        .collect::<Vec<_>>();
        let raw = tokio::fs::read_to_string(path).await.ok();
        let mut status = "running".to_string();
        let mut metadata_name: Option<Utf16JsonProjection> = None;
        let mut metadata_type: Option<String> = None;
        let mut metadata_model: Option<String> = None;
        let mut metadata_model_profile: Option<String> = None;
        let mut latest_activity =
            Self::agent_summary_activity(&client::adapter::lowering::lower_transcript(&messages));
        if let Some(raw) = raw {
            for line in raw.lines().rev().filter(|line| !line.trim().is_empty()) {
                let Ok(source) = Utf16JsonProjection::parse(line) else {
                    continue;
                };
                metadata_name = source
                    .subprojection("/agent_name")
                    .ok()
                    .filter(|name| {
                        name.string_units("")
                            .is_some_and(|code_units| !code_units.is_empty())
                    })
                    .or(metadata_name);
                metadata_type = source
                    .string_at("/agent_type")
                    .filter(|value| !value.is_empty())
                    .map(ToOwned::to_owned)
                    .or(metadata_type);
                metadata_model = source
                    .string_at("/model")
                    .filter(|value| !value.is_empty())
                    .map(ToOwned::to_owned)
                    .or(metadata_model);
                metadata_model_profile = source
                    .string_at("/model_profile")
                    .filter(|value| !value.is_empty())
                    .map(ToOwned::to_owned)
                    .or(metadata_model_profile);
                if let Some(status_value) = source.string_at("/status") {
                    status = match status_value {
                        "completed" => "completed",
                        "failed" => "failed",
                        "killed" => "killed",
                        "cancelled" => "cancelled",
                        // The TRANSCRIPT's own rest marker (`agent_idle`,
                        // written by `agent::transcript::record_terminal`) is
                        // an engine-internal word. Translate it here rather
                        // than letting it reach a client: on the wire a parked
                        // agent is `completed`, exactly like claude-code's row.
                        "idle" => "completed",
                        "running" => "running",
                        _ => "unknown",
                    }
                    .to_string();
                    if let Some(error_units) = source
                        .string_units("/error")
                        .filter(|code_units| !code_units.is_empty())
                    {
                        latest_activity =
                            client::adapter::activity::summarize_activity_line(&error_units);
                    }
                    break;
                }
            }
        }
        let row = session::agent_rows::read_row(path.parent()?, &agent_id).await;
        let report_delivery = row
            .as_ref()
            .and_then(|row| row.handback_state.as_ref())
            .and_then(|state| state.delivery_status().map(str::to_owned));
        let (row_name, row_type, row_model, row_model_profile, parked) = row
            .map(|row| {
                (
                    row.request
                        .name
                        .map(Utf16JsonProjection::from)
                        .or(row.request.description),
                    (!row.request.subagent_type.is_empty()).then_some(row.request.subagent_type),
                    row.request.model,
                    row.request.model_profile,
                    true,
                )
            })
            .unwrap_or((None, None, None, None, false));
        let agent_type = metadata_type
            .or(row_type)
            .unwrap_or_else(|| "unknown".to_string());
        let name = metadata_name
            .map(Utf16JsonProjection::from)
            .or(row_name)
            .or_else(|| {
                (agent_type != "unknown").then(|| Utf16JsonProjection::from(agent_type.clone()))
            })
            .unwrap_or_else(|| {
                agent_id
                    .strip_prefix("agent:")
                    .unwrap_or(&agent_id)
                    .chars()
                    .take(8)
                    .collect::<String>()
                    .into()
            });
        // A `.task.json` row beside the transcript means the agent PARKED:
        // it finished a turn-set and is resumable. claude-code renders that as
        // `(done)` under status `completed`; `idle` is the footer group's word,
        // not a row's status.
        if parked && status == "running" {
            status = "completed".to_string();
        }
        let updated_at_ms = tokio::fs::metadata(path)
            .await
            .ok()
            .and_then(|meta| meta.modified().ok())
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX));
        Some(SessionAgentSummaryDto {
            report_delivery,
            agent_id,
            name: client::protocol::text::ClientTextDto::from_projection(&name)
                .expect("agent label is text"),
            agent_type,
            model: metadata_model.or(row_model),
            model_profile: metadata_model_profile.or(row_model_profile),
            status,
            latest_activity,
            updated_at_ms,
        })
    }

    async fn emit_session_agent_list(&self) -> Result<(), ClientError> {
        let (session_id, dir) = self.session_agent_dir().await?;
        let snapshot = self.inner.orchestrator.get_status_snapshot().await;
        let status = if self.active_cancel.lock().await.is_some() {
            "running"
        } else {
            "idle"
        };
        let mut agents = vec![SessionAgentSummaryDto {
            report_delivery: None,
            agent_id: "main".to_string(),
            name: "Main agent".into(),
            agent_type: "main".to_string(),
            model: Some(snapshot.model.clone()),
            model_profile: snapshot.model_profile.clone(),
            status: status.to_string(),
            latest_activity: (snapshot.n_messages > 0)
                .then(|| format!("{} messages · {}", snapshot.n_messages, snapshot.model).into()),
            updated_at_ms: None,
        }];
        if let Ok(paths) = collect_session_agent_transcript_paths(&dir).await {
            for path in paths {
                let Some(agent_id) = session_agent_id_from_path(&path) else {
                    continue;
                };
                if let Some(summary) = Self::read_agent_summary(agent_id, &path).await {
                    agents.push(summary);
                }
            }
        }
        agents[1..].sort_by(|a, b| b.updated_at_ms.cmp(&a.updated_at_ms));
        self.event_sink
            .emit(ClientEvent::SessionAgentList {
                session_id: session_id.as_uuid().to_string(),
                agents,
            })
            .await;
        Ok(())
    }

    async fn load_session_agent_transcript_for_session(
        &self,
        session_id: lingxi_core::types::SessionId,
        dir: &std::path::Path,
        agent_id: &str,
    ) -> Result<
        (
            Vec<client::protocol::listings::SessionAgentMessageRowDto>,
            u64,
            u64,
        ),
        ClientError,
    > {
        let (messages, revision, next_message_index) = if agent_id == "main" {
            let uuid = session_id.as_uuid();
            ensure_mobile_session_identity(&self.inner.session_writer, &uuid.to_string()).await?;
            let captured = self
                .inner
                .session_writer
                .capture_committed_transcript(uuid)
                .await
                .map_err(|error| ClientError::Rejected {
                    message: format!("capture main transcript failed: {error}"),
                })?;
            let path = captured.transcript_path;
            let loaded = session::jsonl::loader::route_captured_session_source(
                &path,
                uuid,
                &captured.source,
            )
            .map_err(|error| ClientError::Rejected {
                message: format!("load main transcript failed: {error}"),
            })?;
            let revision = session_agent_transcript_revision(captured.source.as_bytes());
            let identity_snapshot =
                session_identity_snapshot_for_path(&self.inner.session_writer, &path)
                    .await
                    .map_err(|error| ClientError::Rejected {
                        message: format!("load main transcript identity import failed: {error}"),
                    })?;
            let rows = if loaded.messages_in_order.is_empty() {
                Vec::new()
            } else {
                let replayed = orchestrator::resume::replay_captured_session(
                    path,
                    captured.source,
                    loaded,
                    uuid,
                )
                .map_err(|error| ClientError::Rejected {
                    message: format!("replay main transcript failed: {error}"),
                })?;
                parse_main_session_agent_message_rows(&replayed, &identity_snapshot).map_err(
                    |message| ClientError::Rejected {
                        message: format!("load main transcript rows failed: {message}"),
                    },
                )?
            };
            (rows, revision, identity_snapshot.next_message_index)
        } else {
            let parsed =
                lingxi_core::types::AgentId::parse_prefixed(agent_id).ok_or_else(|| {
                    ClientError::Rejected {
                        message: format!("malformed session agent id: {agent_id:?}"),
                    }
                })?;
            // Serialize capture, fallback merge and publication generation.
            // A slow older disk capture must not acquire a newer view revision.
            let key = (session_id.as_uuid().to_string(), parsed.to_string());
            let _capture =
                session_agent_cache::lock_capture(&self.inner.session_agent_transcript_cache, &key)
                    .await;
            let path = find_session_agent_transcript_path(dir, &parsed.to_string())
                .await
                .map_err(|error| ClientError::Rejected {
                    message: format!("load session agent transcript failed: {error}"),
                })?;
            if let Some(path) = path {
                let (raw, next_message_index) = read_mobile_agent_transcript(
                    &self.lingxi_home.join("projects"),
                    &path,
                    self.host_fs.as_ref(),
                )
                .await?;
                let messages = parse_session_agent_message_rows(&raw).map_err(|message| {
                    ClientError::Rejected {
                        message: format!("load session-agent transcript rows failed: {message}"),
                    }
                })?;
                let merged = self
                    .inner
                    .session_agent_transcript_cache
                    .lock()
                    .await
                    .merge_persisted(
                        &(session_id.as_uuid().to_string(), parsed.to_string()),
                        messages,
                        session_agent_transcript_revision(&raw),
                        next_message_index,
                    );
                (merged.rows, merged.revision, merged.next_message_index)
            } else {
                let mut cache = self.inner.session_agent_transcript_cache.lock().await;
                if let Some(snapshot) = cache.get(&key) {
                    let snapshot = cache.publish(&key, snapshot);
                    (
                        snapshot.rows,
                        snapshot.revision,
                        snapshot.next_message_index,
                    )
                } else {
                    let empty = cache.publish(
                        &key,
                        SessionAgentTranscriptRows {
                            rows: Vec::new(),
                            revision: 0,
                            next_message_index: 0,
                        },
                    );
                    (empty.rows, empty.revision, empty.next_message_index)
                }
            }
        };
        Ok((messages, revision, next_message_index))
    }

    async fn emit_session_agent_transcript(&self, agent_id: String) -> Result<(), ClientError> {
        let (requested_session_id, dir) = self.session_agent_dir().await?;
        let (messages, revision, next_message_index) = self
            .load_session_agent_transcript_for_session(requested_session_id, &dir, &agent_id)
            .await?;
        let current_session_id = self.inner.orchestrator.current_session_id().await;
        if let Some(event) = session_agent_transcript_event(
            requested_session_id,
            current_session_id,
            agent_id,
            messages,
            next_message_index,
            revision,
        ) {
            self.event_sink.emit(event).await;
        }
        Ok(())
    }

    fn slash_command_catalog_from_registry(
        reg: &command_api::CommandRegistry,
    ) -> Vec<SlashCommandDto> {
        let mut commands: Vec<_> = reg
            .palette_commands()
            .into_iter()
            .map(|command| SlashCommandDto {
                hidden: command_api::builtin_support::names::is_palette_hidden(
                    command.name.string_at("").expect("command name is text"),
                ),
                source: command_source_string(command.source).to_string(),
                name: client::protocol::text::ClientTextDto::from_projection(&command.name)
                    .expect("command name is text"),
                description: client::protocol::text::ClientTextDto::from_projection(
                    &command.description,
                )
                .expect("command description is text"),
                aliases: command
                    .aliases
                    .iter()
                    .map(|alias| {
                        client::protocol::text::ClientTextDto::from_projection(alias)
                            .expect("command alias is text")
                    })
                    .collect(),
                argument_hint: command.argument_hint.as_ref().map(|hint| {
                    client::protocol::text::ClientTextDto::from_projection(hint)
                        .expect("command hint is text")
                }),
                argument_names: if matches!(
                    &command.kind,
                    command_api::SlashCommandKind::Builtin { .. }
                ) {
                    Vec::new()
                } else {
                    command
                        .argument_names
                        .iter()
                        .map(|argument| {
                            client::protocol::text::ClientTextDto::from_projection(argument)
                                .expect("command argument name is text")
                        })
                        .collect()
                },
                menu_description: command.menu_description,
            })
            .collect();
        commands.sort_by(|a, b| a.name.code_units.cmp(&b.name.code_units));
        commands
    }

    async fn slash_command_catalog_snapshot(&self) -> Vec<SlashCommandDto> {
        self.inner.dispatcher.refresh_command_snapshot().await;
        let reg = self.inner.slash_registry.read().await;
        Self::slash_command_catalog_from_registry(&reg)
    }

    async fn capture_slash_authority(&self) -> SlashAuthoritySnapshot {
        let snapshot = self.inner.orchestrator.get_status_snapshot().await;
        SlashAuthoritySnapshot {
            plan_active: self.inner.orchestrator.plan_mode().await,
            session_id: self
                .inner
                .orchestrator
                .current_session_id()
                .await
                .as_uuid()
                .to_string(),
            model: lingxi_core::host::qualified_model_ref(
                &snapshot.model,
                snapshot.model_profile.as_deref(),
            ),
            model_source: lower_model_source(snapshot.model_source.as_ref()),
            permission_mode: self
                .inner
                .orchestrator
                .permission_mode()
                // `capture_slash_authority` runs after construction and on
                // command dispatch; the boot-local resolved mode is not in
                // scope here. The orchestrator is authoritative once built,
                // while Auto is the built-in fallback for new runtimes.
                .unwrap_or_else(|| PermissionMode::Auto.wire_str().to_string()),

            catalog: self.slash_command_catalog_snapshot().await,
        }
    }

    async fn emit_slash_authority_changes(
        &self,
        before: &SlashAuthoritySnapshot,
        after: &SlashAuthoritySnapshot,
    ) -> Result<(), ClientError> {
        if before.session_id != after.session_id {
            self.retarget_session_writer(
                self.inner.orchestrator.current_session_id().await,
                &self.session_cwd(),
            )
            .await?;
            self.event_sink.emit(ClientEvent::SessionEnded).await;
            let _ = self.session_lifecycle_tx.send(after.session_id.clone());
        }
        if before.model != after.model || before.model_source != after.model_source {
            self.event_sink
                .emit(ClientEvent::ModelChanged {
                    model: after.model.clone(),
                    model_source: after.model_source.clone(),
                })
                .await;
        }
        if before.permission_mode != after.permission_mode {
            self.event_sink
                .emit(ClientEvent::PermissionModeChanged {
                    mode: after.permission_mode.clone(),
                })
                .await;
        }
        if before.plan_active != after.plan_active {
            self.emit_controls_snapshot().await;
        }
        if before.catalog != after.catalog {
            self.event_sink
                .emit(ClientEvent::CommandsChanged {
                    commands: after.catalog.clone(),
                })
                .await;
        }
        Ok(())
    }

    /// Pull a single listing kind and emit its listing event through the
    /// connection's event sink, reusing the shared `client::adapter::lowering`
    /// parity fns (decision §0.2). Listing kinds with no engine handle on mobile
    /// (`Sessions` / `Memory` / `Settings` / `Tasks`) are skipped. Slash
    /// commands are the engine's authoritative skill catalog on mobile.
    async fn emit_listing(&self, kind: ProtocolListingKind) {
        use client::adapter::lowering::{
            lower_agent_info, lower_doctor_report, lower_hook_info, lower_mcp_server_info,
            lower_status_snapshot,
        };
        let handle: Arc<dyn OrchestratorHandle> = self.inner.orchestrator.clone();
        match kind {
            ProtocolListingKind::Settings => {
                self.emit_settings_snapshot(self.connection_sink.as_ref())
                    .await
            }
            ProtocolListingKind::Models => {
                self.event_sink
                    .emit(ClientEvent::ProviderModelCatalog {
                        providers: self
                            .inner
                            .official_catalog
                            .as_ref()
                            .map(|source| crate::provider_directory::entries(&source.snapshot()))
                            .unwrap_or_else(|| self.inner.provider_model_catalog.clone()),
                    })
                    .await;
                // Curate to the "latest few" per provider instead of flooding the
                // client with the full assembled catalog (~hundreds of ids — every
                // preset is injected into the live config by `provider_config::assemble`).
                // Mobile lacks the TUI's availability maps, so this trims to the
                // shared `is_curated_model` whitelist (keeping the current model);
                // `[Connect]` gating + grouping stays a TUI/structured-DTO concern.
                let available = handle.list_available_models().await;
                let listings = self.routable_model_listings().await;
                let snapshot = handle.get_status_snapshot().await;
                let curated = lingxi_core::host::curated_model_listings(
                    &listings,
                    &snapshot.model,
                    snapshot.model_profile.as_deref(),
                );
                let models = lingxi_core::host::curated_model_refs(
                    &listings,
                    &available,
                    &snapshot.model,
                    snapshot.model_profile.as_deref(),
                );
                let details = curated.iter().map(lower_model_details).collect();
                let current = lingxi_core::host::qualified_model_ref(
                    &snapshot.model,
                    snapshot.model_profile.as_deref(),
                );
                self.event_sink
                    .emit(ClientEvent::ModelList {
                        models,
                        current,
                        current_model_source: lower_model_source(snapshot.model_source.as_ref()),
                        details,
                    })
                    .await;
            }
            ProtocolListingKind::Mcp => {
                self.reload_configured_mcp().await;
                let servers = handle
                    .list_mcp_servers()
                    .await
                    .iter()
                    .map(lower_mcp_server_info)
                    .collect();
                self.event_sink
                    .emit(ClientEvent::McpServers { servers })
                    .await;
            }
            ProtocolListingKind::SlashCommands => {
                // `/reload-skills` reconciles project/user SKILL.md files into
                // the same command registry that dispatches them. Ignore the
                // display result; the following snapshot is the structured
                // source of truth for the settings UI.
                let _ = self
                    .inner
                    .dispatcher
                    .dispatch(
                        "/reload-skills".into(),
                        tokio_util::sync::CancellationToken::new(),
                    )
                    .await;
                let commands = self.slash_command_catalog_snapshot().await;
                self.event_sink
                    .emit(ClientEvent::SlashCommandCatalog { commands })
                    .await;
            }
            ProtocolListingKind::Hooks => {
                let hooks = handle
                    .list_hooks()
                    .await
                    .iter()
                    .map(lower_hook_info)
                    .collect();
                self.event_sink.emit(ClientEvent::Hooks { hooks }).await;
            }
            ProtocolListingKind::Agents => {
                let agents = handle
                    .list_agents()
                    .await
                    .iter()
                    .map(lower_agent_info)
                    .collect();
                self.event_sink.emit(ClientEvent::Agents { agents }).await;
            }
            ProtocolListingKind::Status => {
                let snapshot = lower_status_snapshot(&handle.get_status_snapshot().await);
                self.event_sink
                    .emit(ClientEvent::StatusSnapshot { snapshot })
                    .await;
            }
            ProtocolListingKind::Doctor => {
                let report = lower_doctor_report(&handle.run_doctor_checks().await);
                self.event_sink
                    .emit(ClientEvent::DoctorReport { report })
                    .await;
            }
            // No engine handle on mobile in the foundation — additive to wire.
            _ => {
                tracing::debug!(
                    ?kind,
                    "engine-mobile: listing kind unhandled in the foundation"
                );
            }
        }
    }

    /// Re-read MCP config before a settings refresh so a save in the iOS UI
    /// becomes visible without rebuilding the whole conversation engine.
    /// The live catalog refresher below the initial tool registration observes
    /// the registry changes and updates the model-facing tools asynchronously.
    /// The listing and the next turn therefore use the same live registry.
    async fn reload_configured_mcp(&self) {
        let Ok(cfg) = self.current_mobile_config() else {
            return;
        };
        let cwd = cfg.cwd;
        let configured = mobile_mcp_preflight(
            mcp::load_mcp_servers(
                &cwd.join(".mcp.json"),
                &self.lingxi_home.join("mcp-config.json"),
                &cwd,
            ),
            self.inner.oauth_supported,
        );
        let desired: std::collections::HashMap<String, McpServerConfig> = configured
            .iter()
            .cloned()
            .map(|config| (config.name.clone(), config))
            .collect();
        let generations = self.inner.mcp_reload_generations.clone();
        let current_states: std::collections::HashMap<_, _> = self
            .inner
            .mcp_registry
            .connections
            .read()
            .await
            .iter()
            .map(|(name, state)| (name.clone(), state.clone()))
            .collect();
        let current_names: std::collections::HashSet<String> =
            current_states.keys().cloned().collect();
        let retained_plugin_names: std::collections::HashSet<String> = current_states
            .iter()
            // `reconcileMcpServers` retains only plugin-sourced CURRENT configs
            // that disappeared from desired state. A desired name collision is
            // an overlap/replacement, not a retained plugin.
            .filter(|(name, state)| {
                !desired.contains_key(*name) && is_plugin_owned_mcp_config(state.config())
            })
            .map(|(name, _)| name.clone())
            .collect();
        let desired_count = desired.len();
        let current_count = current_names.len();
        let tracked_names: Vec<String> = generations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .cloned()
            .collect();
        let mut reconcile_names = std::collections::HashSet::new();
        reconcile_names.extend(
            current_names
                .into_iter()
                .filter(|name| !retained_plugin_names.contains(name)),
        );
        reconcile_names.extend(
            tracked_names
                .into_iter()
                .filter(|name| !retained_plugin_names.contains(name)),
        );
        reconcile_names.extend(desired.keys().cloned());
        let mut to_add_count = 0_usize;
        let mut to_remove_count = 0_usize;
        let mut to_replace_count = 0_usize;
        let mut jobs = Vec::new();
        for name in reconcile_names {
            let current_state = current_states.get(&name).cloned();
            let mut desired_config = desired.get(&name).cloned();
            if let (Some(current), Some(desired)) =
                (current_state.as_ref(), desired_config.as_mut())
            {
                // Oracle retention carries plugin provenance across a desired
                // collision even though the transport config is replaced.
                if is_plugin_owned_mcp_config(current.config()) {
                    desired.metadata.agent_source = Some(mcp::McpAgentSource::Plugin);
                }
            }
            let desired_config_ref = desired_config.as_ref();
            let Some(current_state) = current_state else {
                let (generation, _) =
                    mobile_mcp_record_reload_intent(&generations, &name, desired_config_ref);
                let Some(config) = desired_config else {
                    continue;
                };
                to_add_count += 1;
                jobs.push(MobileMcpReloadJob::Connect {
                    name,
                    generation,
                    desired: config,
                    previous: None,
                });
                continue;
            };
            let expected = current_state.config().clone();
            let (generation, intent_changed) =
                mobile_mcp_record_reload_intent(&generations, &name, desired_config_ref);
            if let Some(config) = desired_config {
                if !mobile_mcp_reload_requires_replacement(&current_state, &config, intent_changed)
                {
                    // Preserve live/cached/failed state exactly as-is. In
                    // particular, do not redial, purge discovery, or touch
                    // OAuth storage merely because the listing was refreshed.
                    continue;
                }
                to_replace_count += 1;
                jobs.push(MobileMcpReloadJob::Connect {
                    name,
                    generation,
                    desired: config,
                    previous: Some(expected),
                });
            } else {
                to_remove_count += 1;
                jobs.push(MobileMcpReloadJob::Remove {
                    name,
                    generation,
                    expected,
                });
            }
        }
        telemetry::emit_mcp_reconcile(&telemetry::tengu::mcp::ReconcilePayload {
            // This mobile listing-triggered refresh has no Claude Code caller
            // equivalent. `reconcileMcpServers` defaults an omitted caller to
            // the exact low-cardinality value `unknown`.
            caller: telemetry::Verified::assert_safe("unknown".to_string()),
            desired_count: u32::try_from(desired_count).expect("desired MCP count fits in u32"),
            current_count: u32::try_from(current_count).expect("current MCP count fits in u32"),
            to_remove_count: u32::try_from(to_remove_count).expect("remove MCP count fits in u32"),
            to_add_count: u32::try_from(to_add_count).expect("add MCP count fits in u32"),
            to_replace_count: u32::try_from(to_replace_count)
                .expect("replace MCP count fits in u32"),
            retained_plugin_count: u32::try_from(retained_plugin_names.len())
                .expect("retained plugin MCP count fits in u32"),
        });
        if !jobs.is_empty() {
            // A settings listing must never wait for a server's transport
            // teardown, network handshake, or interactive OAuth. Every job
            // carries a per-server generation; stale jobs stop before touching
            // state and stale connect completions are disconnected by CAS.
            let registry = self.inner.mcp_registry.clone();
            tokio::spawn(async move {
                futures_util::future::join_all(jobs.into_iter().map(|job| {
                    mobile_mcp_run_reload_job(job, registry.clone(), generations.clone())
                }))
                .await;
            });
        }
    }
}

fn command_source_string(source: command_api::model::CommandSource) -> &'static str {
    match source {
        command_api::model::CommandSource::Builtin => "builtin",
        command_api::model::CommandSource::Settings(lingxi_core::types::SettingsScope::User) => {
            "user"
        }
        command_api::model::CommandSource::Settings(lingxi_core::types::SettingsScope::Project) => {
            "project"
        }
        command_api::model::CommandSource::Settings(lingxi_core::types::SettingsScope::Local) => {
            "local"
        }
        command_api::model::CommandSource::Plugin => "plugin",
        command_api::model::CommandSource::Settings(lingxi_core::types::SettingsScope::Managed) => {
            "managed"
        }
        command_api::model::CommandSource::Mcp => "mcp",
        command_api::model::CommandSource::Bundled => "bundled",
    }
}

// ───────────────────────────────────────────────────────────────────────────
// Cron firing — the Android background-scheduler bridge.
//
// The desktop `cron::CronScheduler` 60s tick loop is unavailable on mobile (no
// long-lived daemon, and the mobile engine binds no `TaskRegistry` / subagent
// spawner). Android WorkManager calls the single-occurrence methods below after
// AlarmManager or the 15-minute watchdog wakes it. Due-detection and
// bookkeeping remain in the shared cron store; firing is a fresh, throwaway
// orchestrator turn. Durable allow rules still apply, while any permission that
// would require foreground interaction is denied immediately.
// ───────────────────────────────────────────────────────────────────────────

// Headless turns share session gates with foreground command dispatch. They
// write persistent JSONL through an isolated listener, then invalidate any
// idle foreground reader so its next command reloads the updated transcript.

// The cron FFI surface — async UniFFI exports driven on the handle-owned runtime
// (same `async_runtime = "tokio"` contract as `submit`). A separate impl block so
// the cron methods read as one unit; UniFFI supports multiple exported blocks.
#[cfg_attr(feature = "uniffi", uniffi::export(async_runtime = "tokio"))]
impl MobileEngineHandle {
    /// Run one scheduled occurrence exactly once across duplicate alarm/worker
    /// deliveries. A retryable transport failure intentionally leaves the
    /// occurrence unacknowledged so WorkManager can retry it.
    pub async fn run_cron_task_if_due(
        &self,
        task_id: String,
        scheduled_at_ms: u64,
        owner_admission: Arc<MobileCronAdmission>,
    ) -> Option<FiredCronJobDto> {
        let owner_admission = owner_admission.begin()?;
        let transition = match self.loop_transition.try_lock() {
            Ok(transition) => transition,
            Err(_) => {
                return self
                    .cron_busy_during_transition(
                        task_id,
                        CronAdmissionOccurrence::Due(scheduled_at_ms),
                        owner_admission.admission(),
                    )
                    .await
            }
        };
        let cfg = self.current_mobile_config().ok()?;
        let cwd = cfg.logical_cwd.clone().unwrap_or_else(|| cfg.cwd.clone());
        let fs = self.fs.clone();
        let snapshot = match cron_admission_snapshot(fs.as_ref(), &cwd, &task_id, None).await {
            Ok(Some(snapshot)) => snapshot,
            Ok(None) => return None,
            Err(_) => return Some(cron_admission_unknown_dto(task_id)),
        };
        let existing = &snapshot.task;
        if existing.automation.is_none() {
            return Some(fired_cron_dto(
                existing,
                Err("paused: Complete automation settings are required".into()),
            ));
        }
        if mobile_cron_schedule_error(&existing.cron, existing.recurring.unwrap_or(false)).is_some()
        {
            return None;
        }
        drop(transition);
        let admission = owner_admission.admission();
        let owner_admission = match reserve_mobile_cron_owner(
            owner_admission,
            existing.automation.as_ref().expect("checked automation"),
        )
        .await
        {
            Ok(admission) => admission,
            Err(error) => {
                return cron_owner_reservation_failure_dto(
                    fs.as_ref(),
                    &cwd,
                    &snapshot,
                    CronAdmissionOccurrence::Due(scheduled_at_ms),
                    self.firer_platform.clock().now(),
                    admission.as_ref(),
                    error,
                )
                .await
            }
        };
        self.fire_automation_task(cfg, task_id, Some(scheduled_at_ms), None, owner_admission)
            .await
    }

    /// Mark a retry-exhausted occurrence complete without running it again.
    pub async fn acknowledge_cron_occurrence(&self, task_id: String, scheduled_at_ms: u64) -> bool {
        let _transition = self.loop_transition.lock().await;
        let cfg = match self.current_mobile_config() {
            Ok(cfg) => cfg,
            Err(_) => return false,
        };
        let cwd = cfg.logical_cwd.clone().unwrap_or_else(|| cfg.cwd.clone());
        let fs = self.fs.clone();
        let _process_guard = cron::lock_cron_file().await;
        let Ok(_file_guard) = cron::tasks_file::lock_automation_tasks(fs.as_ref(), &cwd).await
        else {
            return false;
        };
        let Ok(mut document) = read_cron_tasks_for_mutation(fs.as_ref(), &cwd, false).await else {
            return false;
        };
        let now = self.firer_platform.clock().now();
        let now_ms = now
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .map(|duration| duration.as_millis() as u64)
            .unwrap_or(0);
        let Some(task) = document.tasks.iter().find(|task| task.id == task_id) else {
            return false;
        };
        if !cron_task_active(task) {
            return false;
        }
        let expected = cron::next_fire_epoch_ms_for_persisted_task(task, now);
        if expected != Some(scheduled_at_ms) || scheduled_at_ms > now_ms {
            return false;
        }
        finalize_cron_occurrence(&mut document, &task_id, now_ms);
        cron::tasks_file::write_automation_tasks_body(
            fs.as_ref(),
            &cwd,
            &cron::serialize_tasks(&document),
        )
        .await
        .is_ok()
    }

    /// Execute a persisted manual occurrence. Initial dispatch and every retry
    /// must use the same host-saved timestamp; terminal duplicates never rerun.
    pub async fn run_cron_task_now_at(
        &self,
        task_id: String,
        scheduled_at_ms: u64,
        owner_admission: Arc<MobileCronAdmission>,
    ) -> Option<FiredCronJobDto> {
        let owner_admission = owner_admission.begin()?;
        let transition = match self.loop_transition.try_lock() {
            Ok(transition) => transition,
            Err(_) => {
                return self
                    .cron_busy_during_transition(
                        task_id,
                        CronAdmissionOccurrence::ManualAt(scheduled_at_ms),
                        owner_admission.admission(),
                    )
                    .await
            }
        };
        let cfg = self.current_mobile_config().ok()?;
        let cwd = cfg.logical_cwd.clone().unwrap_or_else(|| cfg.cwd.clone());
        let fs = self.fs.clone();
        let snapshot = match cron_admission_snapshot(fs.as_ref(), &cwd, &task_id, None).await {
            Ok(Some(snapshot)) => snapshot,
            Ok(None) => return None,
            Err(_) => return Some(cron_admission_unknown_dto(task_id)),
        };
        let task = &snapshot.task;
        // Stable manual occurrence identities require the versioned run ledger.
        if task.automation.is_none() {
            return Some(fired_cron_dto(
                task,
                Err("paused: Complete automation settings are required".into()),
            ));
        }
        if mobile_cron_schedule_error(&task.cron, task.recurring.unwrap_or(false)).is_some() {
            return None;
        }
        drop(transition);
        let admission = owner_admission.admission();
        let owner_admission = match reserve_mobile_cron_owner(
            owner_admission,
            task.automation.as_ref().expect("checked automation"),
        )
        .await
        {
            Ok(admission) => admission,
            Err(error) => {
                return cron_owner_reservation_failure_dto(
                    fs.as_ref(),
                    &cwd,
                    &snapshot,
                    CronAdmissionOccurrence::ManualAt(scheduled_at_ms),
                    self.firer_platform.clock().now(),
                    admission.as_ref(),
                    error,
                )
                .await
            }
        };
        self.fire_automation_task(cfg, task_id, None, Some(scheduled_at_ms), owner_admission)
            .await
    }

    /// Execute a task immediately without moving its recurring/one-shot anchor.
    pub async fn run_cron_task_now(
        &self,
        task_id: String,
        owner_admission: Arc<MobileCronAdmission>,
    ) -> Option<FiredCronJobDto> {
        let owner_admission = owner_admission.begin()?;
        let transition = match self.loop_transition.try_lock() {
            Ok(transition) => transition,
            Err(_) => {
                return self
                    .cron_busy_during_transition(
                        task_id,
                        CronAdmissionOccurrence::Manual,
                        owner_admission.admission(),
                    )
                    .await
            }
        };
        let cfg = self.current_mobile_config().ok()?;
        let cwd = cfg.logical_cwd.clone().unwrap_or_else(|| cfg.cwd.clone());
        let fs = self.fs.clone();
        let snapshot = match cron_admission_snapshot(fs.as_ref(), &cwd, &task_id, None).await {
            Ok(Some(snapshot)) => snapshot,
            Ok(None) => return None,
            Err(_) => return Some(cron_admission_unknown_dto(task_id)),
        };
        let existing = &snapshot.task;
        if existing.automation.is_none() {
            return Some(fired_cron_dto(
                existing,
                Err("paused: Complete automation settings are required".into()),
            ));
        }
        if mobile_cron_schedule_error(&existing.cron, existing.recurring.unwrap_or(false)).is_some()
        {
            return None;
        }
        drop(transition);
        let admission = owner_admission.admission();
        let owner_admission = match reserve_mobile_cron_owner(
            owner_admission,
            existing.automation.as_ref().expect("checked automation"),
        )
        .await
        {
            Ok(admission) => admission,
            Err(error) => {
                return cron_owner_reservation_failure_dto(
                    fs.as_ref(),
                    &cwd,
                    &snapshot,
                    CronAdmissionOccurrence::Manual,
                    self.firer_platform.clock().now(),
                    admission.as_ref(),
                    error,
                )
                .await
            }
        };
        self.fire_automation_task(cfg, task_id, None, None, owner_admission)
            .await
    }
}

#[cfg_attr(feature = "uniffi", uniffi::export)]
impl MobileEngineHandle {
    /// Inline-visualization host for a dedicated native WebView answering for
    /// `origin` (`lingxi-viz://visualization` on iOS,
    /// `https://lingxi-visualization.invalid` on Android). It shares this
    /// engine's store, so widgets the agent publishes are mountable at once.
    /// `None` for an origin that is not `scheme://host`.
    #[must_use]
    pub fn visualization_host(
        &self,
        origin: String,
    ) -> Option<Arc<crate::mobile::visualization_host::VisualizationHost>> {
        crate::mobile::visualization_host::VisualizationHost::for_config_home(
            self.fs.clone(),
            &self.lingxi_home,
            &origin,
            self.runtime().handle().clone(),
        )
        .map(Arc::new)
    }
}
#[cfg(test)]
#[path = "host/tests/tests.rs"]
mod tests;

#[cfg(test)]
#[path = "host/tests/mobile_provider_allowlist_tests.rs"]
mod mobile_provider_allowlist_tests;

#[cfg(test)]
#[path = "host/tests/media_owner_cleanup_tests.rs"]
mod media_owner_cleanup_tests;

#[cfg(test)]
#[path = "host/tests/shutdown_tests.rs"]
mod shutdown_tests;

/// The Anthropic profile's exact-id registry — what `/model` (and every client
/// model picker riding `ClientEvent::ModelList`) can route under "anthropic".
#[cfg(test)]
#[path = "host/tests/anthropic_model_registry_tests.rs"]
mod anthropic_model_registry_tests;

/// `default_model` → `(request_model, profile)`, including the self-heal for a
/// reference no registered provider serves.
#[cfg(test)]
#[path = "host/tests/default_model_resolution_tests.rs"]
mod default_model_resolution_tests;

#[cfg(test)]
#[path = "host/tests/cron_automation_tests.rs"]
mod cron_automation_tests;

#[cfg(test)]
#[path = "host/tests/list_agents_tests.rs"]
mod list_agents_tests;

#[cfg(test)]
#[path = "host/tests/read_auto_allow_wiring_tests.rs"]
mod read_auto_allow_wiring_tests;
