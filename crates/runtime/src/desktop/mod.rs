//! Desktop capability profile of the shared Harness runtime.
//!
//! This module retains the existing desktop assembly, session ownership and
//! lifecycle behavior. CLI and RPC hosts consume the same implementation.

#![forbid(unsafe_code)]
// Documentation debt, not a decision that docs do not matter: this crate had
// 13 undocumented public item(s) when `missing_docs` was measured across the
// workspace (2026-09-16). The lint stays `warn` at the workspace level so a NEW
// crate still inherits the requirement; this allow is scoped here so the debt
// is visible per crate and can be repaid one crate at a time by deleting this
// line.
#![allow(missing_docs)]
// Dead code kept visible, not swept: this crate had 5 item(s) rustc could
// reach from nothing when the workspace was measured (2026-09-16). The lint
// stays `warn` at the workspace level so a NEW crate still inherits it; this
// allow is scoped here so the count is per crate and repayable by deleting this
// line. This is the category where "named, computed, never wired" hides — some
// of these read like features that were built and never connected. Each wants a
// decision (delete, or wire), not a blanket deletion.
// ⚠️ The count above is ONE macOS, lib-target measurement. It is not a list of
// deletable items — see docs/HANDOFF-dead-code-adjudication-2026-09-17.md,
// which records two near-misses where it said "dead" about live code.
#![allow(dead_code)]

pub mod agent_restore;
mod agent_skill_loader;
pub mod app_invocation;
pub mod auto_mode_propose;
mod sdk;
#[cfg(target_os = "macos")]
pub mod team_connector;
pub mod team_invocation;
pub mod team_process;
mod team_sandbox;
pub use sdk::build_harness;

/// Session-owned teammate registry shared with CLI hosts.
pub use coordinator::TeamRegistry;

/// Shared teammate envelope used by host message queues.
pub use tasks::handlers::in_process_teammate::teammate_message_envelope_with_summary;

mod background_agent;
mod cron_command;
pub mod cron_management;
mod cron_native;
pub mod file_changed_watch;
pub mod fork_resume;
#[cfg(test)]
mod fusion_attempt_composition_test;
mod fusion_attempts;
mod fusion_command;
mod goal_proposal;
pub use fusion_command::record_fusion_command_failure;
mod fusion_implement;
#[cfg(test)]
mod fusion_implement_e2e_test;
#[cfg(test)]
mod fusion_pool_admission_test;
pub mod fusion_recorder;
pub mod ide;
mod list_agents;
mod managed_plist;
mod oauth_refresh_lock;
mod pane_teammate;
mod policy_helpers;
mod prompt_directories;
pub use policy_helpers::{
    NativePolicySemanticWorkerFailure, NativePolicyWarningLogger, PolicyHelperRefusalProbe,
    PolicyHelperStartupError, PolicySemanticWorkerProbe,
};
pub use prompt_directories::{PromptDirectoryCapabilities, PromptDirectoryRegistration};
mod sandbox_policy;
mod sandbox_runner;
pub mod session_agents;
pub mod session_state;
pub mod settings_watch;
mod skill_catalog;
mod skill_loader;
pub use skill_catalog::{
    desktop_reserved_commands, desktop_skill_preview, desktop_skill_sources,
    DesktopSkillPreviewBatch, DesktopSkillSources,
};
pub use skill_loader::skill_tool_supports;

/// Mode gate shared by Desktop registration and hosts presenting a skill
/// template for a different conversation mode. Other gates stay with the
/// registry and the host's actual capabilities.
#[must_use]
pub fn mode_allows_skill(
    mode: lingxi_core::host::session_context::ConversationMode,
    loaded_from: Option<&str>,
) -> bool {
    loaded_from != Some(crate::local_apps::SKILL_LOADED_FROM)
        || mode == lingxi_core::host::session_context::ConversationMode::Code
}

#[cfg(test)]
mod watcher_test_support;

use client::adapter::AdapterPermissionGate;
pub use command_api::builtins::{runtime_build_info, BuildInfo};
use command_api::model::BuiltinCommandHandler;
use command_api::{
    parse_slash_command, CommandRegistry, CommandResult, ParsedSlashCommand,
    RegistrySlashDispatcher,
};

use command_api::builtins::{
    register_all_builtin_commands, register_core_batch_1, register_core_batch_2,
    register_core_batch_4, register_core_batch_5,
};

use lingxi_core::host::{OrchestratorHandle, OutputStream};
use lingxi_core::types::utf16_json::Utf16JsonProjection;
pub use lingxi_llm_client::protocol::computer::NativeComputerProvider;
pub use orchestrator::native_computer::VerifiedComputerProfile;
use orchestrator::{ConversationOrchestrator, ProviderApiAdapter};
use permission::gate::PermissionGate;

use skill::SkillRegistry;
use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::{Mutex, OnceLock};
use tokio::sync::RwLock;
use tool_api::SessionCwd;
use tool_api::{BuiltinToolContext, ToolRegistry};
pub use tool_cron as loop_tools;

#[cfg(unix)]
use platform_posix::PosixMcpTransport;
#[cfg(windows)]
use platform_windows::WindowsMcpTransport;

#[cfg(unix)]
type DesktopMcpTransport = PosixMcpTransport;
#[cfg(windows)]
type DesktopMcpTransport = WindowsMcpTransport;

fn start_mcp_reconnect_worker(
    registry: Arc<mcp::McpRegistry>,
) -> tokio_util::task::AbortOnDropHandle<()> {
    tokio_util::task::AbortOnDropHandle::new(tokio::spawn(registry.run_reconnect_loop()))
}

/// Late-bound bridge from hook execution to the session's MCP registry.
///
/// Hooks are constructed before the MCP registry because the registry itself
/// needs the hook dispatcher for elicitation. The `OnceLock` breaks that
/// construction cycle. Its weak registry reference avoids a runtime ownership
/// cycle without permitting hooks to discover or connect servers:
/// invocation only uses `McpRegistry::get_client`, the already-live lookup.
#[derive(Clone, Default)]
struct DesktopHookMcpInvoker {
    registry: Arc<OnceLock<std::sync::Weak<mcp::McpRegistry>>>,
}

impl DesktopHookMcpInvoker {
    fn bind(&self, registry: Arc<mcp::McpRegistry>) {
        let _ = self.registry.set(Arc::downgrade(&registry));
    }
}

fn hook_mcp_full_name(server: &str, tool: &str) -> String {
    if tool.starts_with("mcp__") {
        tool.to_string()
    } else {
        format!(
            "mcp__{}__{}",
            mcp::normalization::normalize_name_for_mcp(server),
            tool
        )
    }
}

fn mcp_hook_text_content(value: &Utf16JsonProjection) -> Vec<hooks::ExactHookText> {
    if value.string_units("").is_some() {
        return hooks::ExactHookText::from_json_projection(value, "")
            .into_iter()
            .collect();
    }
    if let Some(len) = value.array_len("") {
        return (0..len)
            .flat_map(|index| {
                value
                    .subprojection(&format!("/{index}"))
                    .map(|item| mcp_hook_text_content(&item))
                    .unwrap_or_default()
            })
            .collect();
    }
    if value.string_at("/type") == Some("text") {
        return hooks::ExactHookText::from_json_projection(value, "/text")
            .into_iter()
            .collect();
    }
    Vec::new()
}

fn map_hook_mcp_tool_result(
    result: lingxi_core::host::McpToolResultDto,
) -> hooks::HookMcpInvocationResult {
    let text_content = mcp_hook_text_content(&result.content);
    if result.is_error {
        hooks::HookMcpInvocationResult::Error {
            message: text_content
                .first()
                .map(|text| text.display.clone())
                .unwrap_or_else(|| "MCP tool returned isError".to_string()),
            text_content,
        }
    } else {
        hooks::HookMcpInvocationResult::Success { text_content }
    }
}

fn map_hook_mcp_tool_error(error: mcp::McpClientError) -> hooks::HookMcpInvocationResult {
    match error {
        mcp::McpClientError::Timeout { .. } | mcp::McpClientError::IdleTimeout { .. } => {
            hooks::HookMcpInvocationResult::Timeout {
                text_content: Vec::new(),
            }
        }
        other => hooks::HookMcpInvocationResult::Error {
            text_content: Vec::new(),
            message: other.to_string(),
        },
    }
}

#[async_trait::async_trait]
impl hooks::HookMcpInvoker for DesktopHookMcpInvoker {
    async fn invoke(&self, request: hooks::HookMcpInvocation) -> hooks::HookMcpInvocationResult {
        let Some(registry) = self.registry.get().and_then(std::sync::Weak::upgrade) else {
            return hooks::HookMcpInvocationResult::NotConnected {
                message: "MCP registry is not ready".to_string(),
            };
        };
        let Some(client) = registry.get_client(&request.server).await else {
            return hooks::HookMcpInvocationResult::NotConnected {
                message: format!("MCP server {:?} is not connected", request.server),
            };
        };

        let full_name = hook_mcp_full_name(&request.server, &request.tool);
        match client
            .call_tool_with_timeout(&full_name, request.input, request.timeout)
            .await
        {
            Ok(result) => map_hook_mcp_tool_result(result),
            Err(error) => map_hook_mcp_tool_error(error),
        }
    }
}

#[cfg(test)]
#[path = "tests/desktop_hook_mcp_invoker_tests.rs"]
mod desktop_hook_mcp_invoker_tests;

#[cfg(test)]
#[path = "tests/mcp_transport_wiring_tests.rs"]
mod mcp_transport_wiring_tests;

async fn emit_mcp_servers_inventory(
    bus: &telemetry::AnalyticsBus,
    payload: &telemetry::tengu::mcp::ServersPayload,
) {
    let mut metadata = telemetry::LogEventMetadata::new();
    for (key, value) in [
        ("enterprise", payload.enterprise),
        ("global", payload.global),
        ("project", payload.project),
        ("user", payload.user),
        ("plugin", payload.plugin),
        ("agent", payload.agent),
        ("claudeai", payload.claudeai),
    ] {
        metadata.insert(
            key.to_string(),
            telemetry::AnalyticsValue::Int(i64::from(value)),
        );
    }
    bus.log_event(telemetry::tengu::mcp::SERVERS, metadata)
        .await;
}

async fn emit_mcp_tools_commands_loaded(
    bus: &telemetry::AnalyticsBus,
    payload: &telemetry::tengu::mcp::ToolsCommandsLoadedPayload,
) {
    let metadata = [
        (
            "tools_count".to_string(),
            telemetry::AnalyticsValue::Int(i64::from(payload.tools_count)),
        ),
        (
            "commands_count".to_string(),
            telemetry::AnalyticsValue::Int(i64::from(payload.commands_count)),
        ),
        (
            "commands_metadata_length".to_string(),
            telemetry::AnalyticsValue::Int(i64::from(payload.commands_metadata_length)),
        ),
    ]
    .into_iter()
    .collect();
    bus.log_event(telemetry::tengu::mcp::TOOLS_COMMANDS_LOADED, metadata)
        .await;
}

fn utf16_code_units_len(value: &Utf16JsonProjection) -> u32 {
    u32::try_from(value.string_units("").map_or(0, |units| units.len())).unwrap_or(u32::MAX)
}

fn registered_mcp_tool_count(
    tools: &[(
        lingxi_core::types::McpConnectionId,
        Vec<Arc<dyn tool_api::Tool>>,
    )],
) -> u32 {
    tools.iter().fold(0u32, |total, (_, tools)| {
        total.saturating_add(u32::try_from(tools.len()).unwrap_or(u32::MAX))
    })
}

fn mcp_servers_inventory_payload(
    configs: &[mcp::McpServerConfig],
) -> telemetry::tengu::mcp::ServersPayload {
    let mut by_name = BTreeMap::new();
    for config in configs {
        let bucket = match config.scope {
            // LingXi's `Managed` scope is a port-side split of the same
            // enterprise-managed settings tier. The 2.1.252 oracle has no
            // separate `managed` inventory bucket.
            mcp::ConfigScope::Enterprise
            | mcp::ConfigScope::Settings(lingxi_core::types::SettingsScope::Managed) => {
                "enterprise"
            }
            mcp::ConfigScope::Settings(lingxi_core::types::SettingsScope::User) => "global",
            mcp::ConfigScope::Settings(lingxi_core::types::SettingsScope::Project) => "project",
            mcp::ConfigScope::Settings(lingxi_core::types::SettingsScope::Local) => "user",
            mcp::ConfigScope::Dynamic => "plugin",
            mcp::ConfigScope::Agent => "agent",
            mcp::ConfigScope::ClaudeAi => "claudeai",
        };
        by_name.insert(config.name.clone(), bucket);
    }

    let mut payload = telemetry::tengu::mcp::ServersPayload {
        enterprise: 0,
        global: 0,
        project: 0,
        user: 0,
        plugin: 0,
        agent: 0,
        claudeai: 0,
    };
    for bucket in by_name.values() {
        match *bucket {
            "enterprise" => payload.enterprise = payload.enterprise.saturating_add(1),
            "global" => payload.global = payload.global.saturating_add(1),
            "project" => payload.project = payload.project.saturating_add(1),
            "user" => payload.user = payload.user.saturating_add(1),
            "plugin" => payload.plugin = payload.plugin.saturating_add(1),
            "agent" => payload.agent = payload.agent.saturating_add(1),
            "claudeai" => payload.claudeai = payload.claudeai.saturating_add(1),
            _ => {}
        }
    }
    payload
}

fn mcp_tools_commands_loaded_payload(
    tools_count: u32,
    commands: &[command_api::model::SlashCommand],
) -> telemetry::tengu::mcp::ToolsCommandsLoadedPayload {
    let commands_metadata_length = commands.iter().fold(0u32, |total, command| {
        total
            .saturating_add(utf16_code_units_len(&command.name))
            .saturating_add(utf16_code_units_len(&command.description))
            .saturating_add(
                command
                    .argument_hint
                    .as_ref()
                    .map_or(0, utf16_code_units_len),
            )
    });
    telemetry::tengu::mcp::ToolsCommandsLoadedPayload {
        tools_count,
        commands_count: u32::try_from(commands.len()).unwrap_or(u32::MAX),
        commands_metadata_length,
    }
}

#[cfg(test)]
#[path = "tests/mcp_telemetry_helper_tests.rs"]
mod mcp_telemetry_helper_tests;

/// M10 (T13): per-teammate `StateMachinePool` slot cap.
///
/// Teammates are PERSISTENT: each one parks on `wait_for_message` between
/// turn-sets and NEVER frees its pool slot until killed. Sharing the
/// `AgentTool` `subagent_pool` (cap 4) would let parked teammates starve
/// one-shot subagent spawns, so the teammate handler gets its OWN pool with
/// this cap (T14 adds the pool-starvation regression that proves the
/// separation). Sized to match the `subagent_pool` cap so a coordinator can run
/// a small team without immediately exhausting slots.
///
/// `pub` so the T14 `pool_starvation` regression test can pin its parked-teammate
/// count to the single production source of truth (no magic-number drift).
pub const TEAMMATE_POOL_CAP: usize = 4;

/// Create the private root for an ephemeral host's spend ledger.
///
/// `--no-session-persistence` promises no transcript, not unaccounted spend.
/// The ledger lives under the OS temp root, is owner-only, and is removed by
/// the shutdown barrier; a killed process leaves at most one directory the OS
/// reclaims on its own.
fn ephemeral_session_home() -> Result<std::path::PathBuf, BuildError> {
    let name = format!(
        "lingxi-ephemeral-{}-{}",
        std::process::id(),
        lingxi_core::types::SessionId::new().as_uuid().simple()
    );
    let root = std::env::temp_dir();
    lingxi_core::host::rooted_fs::ensure_private_directory(
        &root,
        std::path::Path::new(&name),
        session::jsonl::journal::SESSION_STATE_DIR_MODE,
    )
    .map_err(|error| BuildError::DurableSession(error.to_string()))?;
    Ok(root.join(name))
}

#[cfg(test)]
#[path = "tests/managed_otel_env_tests.rs"]
mod managed_otel_env_tests;

/// M10 (T13): a late-bound [`lingxi_core::host::tool_invoker::ToolInvoker`] resolving the
/// composition-root construction cycle.
///
/// The teammate handler is registered into the `TaskRegistry` (which needs
/// `&mut self`, so BEFORE the registry is `Arc`-wrapped) yet must inherit the
/// parent's `Arc<ToolRegistry>` as its tool-dispatch seam — and that registry is
/// assembled AFTER the task registry exists (its `BuiltinToolContext` carries
/// `task_registry.clone()`). Naively this is a cycle.
///
/// `DeferredToolInvoker` breaks it: it is constructed empty, injected into the
/// teammate handler up front, and [`set`](Self::set) is called exactly once with
/// the real `RegistryToolInvoker` after `tools` is built. This preserves the
/// recursion-lock invariant (the teammate dispatches through the SAME
/// `Arc<ToolRegistry>` the parent owns — `RegistryToolInvoker` stores that Arc
/// verbatim) while satisfying the construction order. A teammate cannot dispatch
/// a tool before `build()` returns, so the cell is always filled before first
/// use.
struct DeferredToolInvoker {
    inner: std::sync::OnceLock<Arc<dyn lingxi_core::host::tool_invoker::ToolInvoker>>,
}

impl DeferredToolInvoker {
    fn new() -> Self {
        Self {
            inner: std::sync::OnceLock::new(),
        }
    }

    /// Fill the cell with the real invoker. Idempotent-safe: a second call is a
    /// no-op (the first binding wins), matching the build-once semantics.
    fn set(&self, invoker: Arc<dyn lingxi_core::host::tool_invoker::ToolInvoker>) {
        let _ = self.inner.set(invoker);
    }
}

#[async_trait::async_trait]
impl lingxi_core::host::tool_invoker::ToolInvoker for DeferredToolInvoker {
    fn fork_for_memory(
        &self,
        inherit_reads: bool,
    ) -> Option<Arc<dyn lingxi_core::host::tool_invoker::ToolInvoker>> {
        self.inner
            .get()
            .and_then(|invoker| invoker.fork_for_memory(inherit_reads))
    }

    fn trusted_session_profile(
        &self,
    ) -> Option<lingxi_core::host::session_context::SessionModeSnapshot> {
        self.inner
            .get()
            .and_then(|invoker| invoker.trusted_session_profile())
    }

    fn durable_origin_state(
        &self,
    ) -> Option<lingxi_core::host::tool_invoker::ToolInvocationContextState> {
        self.inner
            .get()
            .and_then(|invoker| invoker.durable_origin_state())
    }

    async fn cleanup_computer_inputs(
        &self,
        agent_id: lingxi_core::types::AgentId,
        origin_session_id: Option<lingxi_core::types::SessionId>,
    ) -> Result<(), lingxi_core::host::tool_invoker::ToolInvokerError> {
        match self.inner.get() {
            Some(inner) => {
                inner
                    .cleanup_computer_inputs(agent_id, origin_session_id)
                    .await
            }
            None => Ok(()),
        }
    }

    fn permission_mode(&self) -> Option<String> {
        self.inner
            .get()
            .and_then(|invoker| invoker.permission_mode())
    }

    fn tool_is_concurrency_safe(&self, name: &str, input: &Utf16JsonProjection) -> Option<bool> {
        self.inner
            .get()
            .and_then(|invoker| invoker.tool_is_concurrency_safe(name, input))
    }

    async fn invoke_supplied_detailed(
        &self,
        name: &str,
        input: Utf16JsonProjection,
        ctx: lingxi_core::host::tool_invoker::SubagentInvocationContext,
        supplied: Arc<dyn std::any::Any + Send + Sync>,
    ) -> Result<
        lingxi_core::host::tool_invoker::ToolInvocationResult,
        lingxi_core::host::tool_invoker::ToolInvokerError,
    > {
        match self.inner.get() {
            Some(invoker) => {
                invoker
                    .invoke_supplied_detailed(name, input, ctx, supplied)
                    .await
            }
            None => Err(lingxi_core::host::tool_invoker::ToolInvokerError::Internal(
                "DeferredToolInvoker: tool dispatch attempted before build() bound the registry"
                    .into(),
            )),
        }
    }

    async fn invoke_detailed(
        &self,
        name: &str,
        input: Utf16JsonProjection,
        ctx: lingxi_core::host::tool_invoker::SubagentInvocationContext,
    ) -> Result<
        lingxi_core::host::tool_invoker::ToolInvocationResult,
        lingxi_core::host::tool_invoker::ToolInvokerError,
    > {
        match self.inner.get() {
            Some(invoker) => invoker.invoke_detailed(name, input, ctx).await,
            None => Err(lingxi_core::host::tool_invoker::ToolInvokerError::Internal(
                "DeferredToolInvoker: tool dispatch attempted before build() bound the registry"
                    .into(),
            )),
        }
    }

    async fn invoke(
        &self,
        name: &str,
        input: Utf16JsonProjection,
        ctx: lingxi_core::host::tool_invoker::SubagentInvocationContext,
    ) -> Result<Utf16JsonProjection, lingxi_core::host::tool_invoker::ToolInvokerError> {
        match self.inner.get() {
            Some(invoker) => invoker.invoke(name, input, ctx).await,
            None => Err(lingxi_core::host::tool_invoker::ToolInvokerError::Internal(
                "DeferredToolInvoker: tool dispatch attempted before build() bound the registry"
                    .into(),
            )),
        }
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Late-bound teammate system-prompt renderer. The weak reference avoids the
/// cycle `orchestrator -> tools -> task registry -> teammate handler ->
/// orchestrator` while still rebuilding dynamic cwd/git/memory sections for
/// every teammate spawn.
struct OrchestratorTeammatePromptRenderer {
    orchestrator: std::sync::Weak<ConversationOrchestrator>,
}

/// Resolve the coordinator worker's declared `agent_type` against the live
/// catalog. The spawn seam only carries the worker id + display name, so the
/// team registry is the authoritative bridge between those identities. Unknown
/// types retain the permissive built-in fallback.
struct CoordinatorTeammateDefinitionResolver {
    team: Arc<coordinator::TeamRegistry>,
    catalog: Arc<RwLock<Vec<agent::AgentDefinition>>>,
}

#[async_trait::async_trait]
impl tasks::handlers::TeammateDefinitionResolver for CoordinatorTeammateDefinitionResolver {
    async fn resolve(
        &self,
        agent_id: &lingxi_core::types::AgentId,
        display_name: &str,
    ) -> Option<agent::AgentDefinition> {
        let agent_type = self
            .team
            .find_by_agent_id(agent_id)
            .await
            .map_or_else(|| display_name.to_string(), |worker| worker.agent_type);
        if let Some(definition) = self
            .catalog
            .read()
            .await
            .iter()
            .find(|definition| definition.agent_type == agent_type)
            .cloned()
        {
            return Some(definition);
        }
        tasks::handlers::TeammateDefinitionResolver::resolve(
            &tasks::handlers::DefaultTeammateDefinition,
            agent_id,
            &agent_type,
        )
        .await
    }
}

#[async_trait::async_trait]
impl tasks::handlers::TeammateSystemPromptRenderer for OrchestratorTeammatePromptRenderer {
    async fn conversation_mode(
        &self,
    ) -> Option<lingxi_core::host::session_context::ConversationMode> {
        let orchestrator = self.orchestrator.upgrade()?;
        Some(
            OrchestratorHandle::conversation_mode(orchestrator.as_ref())
                .await
                .mode,
        )
    }

    async fn render_prompt_context_for_target(
        &self,
        target: &agent::handle::SubagentPromptTarget,
    ) -> Result<agent::handle::SubagentPromptContext, lingxi_core::settings::SettingsError> {
        match self.orchestrator.upgrade() {
            Some(orchestrator) => {
                orchestrator
                    .assemble_subagent_prompt_context_for_target_preview(target)
                    .await
            }
            None => Ok(agent::handle::SubagentPromptContext::default()),
        }
    }

    async fn render_system_prompt_for_target(
        &self,
        target: &lingxi_core::host::prompt_policy::PromptTarget,
    ) -> Result<
        lingxi_core::types::utf16_json::Utf16JsonProjection,
        lingxi_core::settings::SettingsError,
    > {
        match self.orchestrator.upgrade() {
            Some(orchestrator) => {
                orchestrator
                    .assemble_default_system_prompt_for_target_preview(target)
                    .await
            }
            None => Ok("".into()),
        }
    }

    async fn render_default_system_prompt(
        &self,
    ) -> Result<
        lingxi_core::types::utf16_json::Utf16JsonProjection,
        lingxi_core::settings::SettingsError,
    > {
        match self.orchestrator.upgrade() {
            Some(orchestrator) => orchestrator.assemble_default_system_prompt_preview().await,
            None => Ok(lingxi_core::types::utf16_json::Utf16JsonProjection::from(
                "",
            )),
        }
    }
}

/// Fan out teammate status transitions to both the durable task row and the
/// coordinator's worker registry. The task-row leg is load-bearing for
/// `TeamSpawnSeam::is_alive`; without it a terminal teammate leaves its mailbox
/// pump believing the retained task row is still Running.
struct TeammateStatusFanout {
    task_registry: Arc<tasks::registry_status_sink::RegistryStatusSink>,
    coordinator: Arc<coordinator::CoordinatorStatusSink>,
}

#[async_trait::async_trait]
impl tasks::handlers::TaskStatusSink for TeammateStatusFanout {
    fn task_registry(
        &self,
    ) -> Option<Arc<dyn lingxi_core::host::task_registry::TaskRegistryHandle>> {
        tasks::handlers::TaskStatusSink::task_registry(self.task_registry.as_ref())
    }

    async fn bind_agent_id(
        &self,
        task_id: &str,
        agent_id: lingxi_core::types::AgentId,
    ) -> Result<(), String> {
        tasks::handlers::TaskStatusSink::bind_agent_id(
            self.task_registry.as_ref(),
            task_id,
            agent_id,
        )
        .await
    }

    fn requires_explicit_activation(&self) -> bool {
        tasks::handlers::TaskStatusSink::requires_explicit_activation(self.task_registry.as_ref())
    }

    async fn set_status(&self, task_id: &str, status: tasks::TaskStatus) {
        tasks::handlers::TaskStatusSink::set_status(self.task_registry.as_ref(), task_id, status)
            .await;
        tasks::handlers::TaskStatusSink::set_status(self.coordinator.as_ref(), task_id, status)
            .await;
    }

    async fn set_teammate_idle(&self, task_id: &str) {
        tasks::handlers::TaskStatusSink::set_teammate_idle(self.task_registry.as_ref(), task_id)
            .await;
        tasks::handlers::TaskStatusSink::set_teammate_idle(self.coordinator.as_ref(), task_id)
            .await;
    }

    async fn set_awaiting_plan_approval(&self, task_id: &str, awaiting: bool) {
        tasks::handlers::TaskStatusSink::set_awaiting_plan_approval(
            self.task_registry.as_ref(),
            task_id,
            awaiting,
        )
        .await;
        tasks::handlers::TaskStatusSink::set_awaiting_plan_approval(
            self.coordinator.as_ref(),
            task_id,
            awaiting,
        )
        .await;
    }

    async fn set_failed(&self, task_id: &str, error: &str) {
        tasks::handlers::TaskStatusSink::set_failed(self.task_registry.as_ref(), task_id, error)
            .await;
        tasks::handlers::TaskStatusSink::set_failed(self.coordinator.as_ref(), task_id, error)
            .await;
    }

    // ── The remaining `TaskStatusSink` surface ──────────────────────────────
    //
    // `RegistryStatusSink` overrides every method below; `CoordinatorStatusSink`
    // takes the trait default for all of them. Leaving them unimplemented here
    // would silently swap the registry's real answers for the trait defaults
    // (`is_registered` ⇒ `true`, `is_terminal` ⇒ `false`) the moment the
    // teammate handler starts calling them — a decorator that forgets what the
    // decorated type already did. Side-effecting methods fan out to both legs;
    // the two lifecycle QUERIES resolve against the durable task row, which is
    // the only leg that stores one.

    async fn set_exit_code(&self, task_id: &str, exit_code: i32) {
        tasks::handlers::TaskStatusSink::set_exit_code(
            self.task_registry.as_ref(),
            task_id,
            exit_code,
        )
        .await;
        tasks::handlers::TaskStatusSink::set_exit_code(
            self.coordinator.as_ref(),
            task_id,
            exit_code,
        )
        .await;
    }

    async fn notify_rest(
        &self,
        task_id: &str,
        result: Option<Utf16JsonProjection>,
        usage: Option<lingxi_core::host::task_registry::AgentRunUsage>,
        agent_id: Option<lingxi_core::types::AgentId>,
        agent_name: Option<String>,
        team_name: Option<String>,
        run: Option<lingxi_core::host::handback::HandbackRunKey>,
    ) {
        tasks::handlers::TaskStatusSink::notify_rest(
            self.task_registry.as_ref(),
            task_id,
            result.clone(),
            usage.clone(),
            agent_id,
            agent_name.clone(),
            team_name.clone(),
            run,
        )
        .await;
        tasks::handlers::TaskStatusSink::notify_rest(
            self.coordinator.as_ref(),
            task_id,
            result,
            usage,
            agent_id,
            agent_name,
            team_name,
            run,
        )
        .await;
    }

    async fn set_agent_outcome(
        &self,
        task_id: &str,
        outcome: lingxi_core::host::task_registry::AgentTerminalOutcome,
    ) {
        tasks::handlers::TaskStatusSink::set_agent_outcome(
            self.task_registry.as_ref(),
            task_id,
            outcome.clone(),
        )
        .await;
        tasks::handlers::TaskStatusSink::set_agent_outcome(
            self.coordinator.as_ref(),
            task_id,
            outcome,
        )
        .await;
    }

    async fn notify_monitor_event(
        &self,
        task_id: &str,
        event: lingxi_core::types::utf16_json::Utf16JsonProjection,
        housekeeping: bool,
    ) {
        tasks::handlers::TaskStatusSink::notify_monitor_event(
            self.task_registry.as_ref(),
            task_id,
            event.clone(),
            housekeeping,
        )
        .await;
        tasks::handlers::TaskStatusSink::notify_monitor_event(
            self.coordinator.as_ref(),
            task_id,
            event,
            housekeeping,
        )
        .await;
    }

    async fn is_registered(&self, task_id: &str) -> bool {
        tasks::handlers::TaskStatusSink::is_registered(self.task_registry.as_ref(), task_id).await
    }

    async fn is_terminal(&self, task_id: &str) -> bool {
        tasks::handlers::TaskStatusSink::is_terminal(self.task_registry.as_ref(), task_id).await
    }
}

#[cfg(test)]
#[path = "tests/teammate_status_fanout_test.rs"]
mod teammate_status_fanout_test;

/// Session-owned routing for teammate messages. Team creation is implicit;
/// the tool registry exposes only SendMessage alongside Agent.
pub struct CoordinatorWiring {
    /// Shared per-session member registry.
    pub team: Arc<coordinator::TeamRegistry>,
    /// Backing task cancellation and message delivery.
    pub spawn_seam: Arc<dyn lingxi_core::host::team_spawn::TeamSpawnSeam>,
}

#[cfg(unix)]
fn teammate_backend_selector(
    cwd: std::path::PathBuf,
    flag_mode: Option<lingxi_core::settings::schema::TeammateMode>,
    is_tty: bool,
) -> Arc<dyn Fn() -> pane_teammate::PaneBackendSelection + Send + Sync> {
    teammate_backend_selector_with_terminal_probe(
        cwd,
        flag_mode,
        is_tty,
        Arc::new(platform_posix::swarm::detection::detect_terminal_env),
    )
}

#[cfg(unix)]
fn teammate_backend_selector_with_terminal_probe(
    cwd: std::path::PathBuf,
    flag_mode: Option<lingxi_core::settings::schema::TeammateMode>,
    is_tty: bool,
    terminal_probe: Arc<dyn Fn() -> platform_posix::swarm::detection::TerminalEnv + Send + Sync>,
) -> Arc<dyn Fn() -> pane_teammate::PaneBackendSelection + Send + Sync> {
    use platform_posix::swarm::detection::{select_backend, BackendChoice, TeammateMode};
    let backends = std::sync::Mutex::new(std::collections::HashMap::<
        &'static str,
        Arc<dyn lingxi_core::host::SwarmBackend>,
    >::new());
    Arc::new(move || {
        let configured_mode = match flag_mode {
            Some(mode) => Some(mode),
            None => match load_merged_settings(&cwd) {
                Ok(settings) => settings.settings.teammate_mode,
                Err(error) => {
                    return pane_teammate::PaneBackendSelection {
                        backend: None,
                        explicit: false,
                        error: Some(error.to_string()),
                    };
                }
            },
        };
        let mode = match configured_mode {
            Some(lingxi_core::settings::schema::TeammateMode::InProcess) => TeammateMode::InProcess,
            Some(lingxi_core::settings::schema::TeammateMode::Tmux) => TeammateMode::Tmux,
            Some(lingxi_core::settings::schema::TeammateMode::ITerm2) => TeammateMode::ITerm2,
            _ => TeammateMode::Auto,
        };
        let terminal = terminal_probe();
        let interactive = is_tty && !lingxi_core::host::session_flags::is_non_interactive_session();
        let selection = select_backend(&terminal, mode, interactive, false);
        let acquisition_error = if mode == TeammateMode::Auto
            && interactive
            && (terminal.inside_tmux || terminal.iterm_app)
        {
            select_backend(&terminal, TeammateMode::Tmux, true, false)
                .err()
                .map(str::to_string)
        } else {
            None
        };
        let (backend, error) = match selection {
            Ok(BackendChoice::InProcess) => (None, acquisition_error),
            Ok(choice) => {
                let mut cache = backends
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let key = if choice == BackendChoice::Tmux {
                    "tmux"
                } else {
                    "iterm2"
                };
                let backend = cache.entry(key).or_insert_with(|| match choice {
                    BackendChoice::Tmux => Arc::new(platform_posix::swarm::TmuxBackend::new()),
                    _ => Arc::new(platform_posix::swarm::ITermSwarmBackend::new()),
                });
                (Some(backend.clone()), None)
            }
            Err(error) => (None, Some(error.to_string())),
        };
        pane_teammate::PaneBackendSelection {
            backend,
            explicit: matches!(mode, TeammateMode::Tmux | TeammateMode::ITerm2),
            error,
        }
    })
}

#[cfg(not(unix))]
fn teammate_backend_selector(
    cwd: std::path::PathBuf,
    flag_mode: Option<lingxi_core::settings::schema::TeammateMode>,
    _is_tty: bool,
) -> Arc<dyn Fn() -> pane_teammate::PaneBackendSelection + Send + Sync> {
    Arc::new(move || {
        let mode = match flag_mode {
            Some(mode) => Some(mode),
            None => match load_merged_settings(&cwd) {
                Ok(settings) => settings.settings.teammate_mode,
                Err(error) => {
                    return pane_teammate::PaneBackendSelection {
                        backend: None,
                        explicit: false,
                        error: Some(error.to_string()),
                    };
                }
            },
        };
        let explicit = matches!(
            mode,
            Some(
                lingxi_core::settings::schema::TeammateMode::Tmux
                    | lingxi_core::settings::schema::TeammateMode::ITerm2
            )
        );
        pane_teammate::PaneBackendSelection {
            backend: None,
            explicit,
            error: explicit
                .then(|| "Terminal teammate panes are unavailable on this platform".to_string()),
        }
    })
}

/// Assemble the desktop builtin **tool** registry from a freshly-built
/// [`BuiltinToolContext`].
///
/// Includes cross-platform tools and desktop Agent, worktree, MCP and LSP tools.
/// `coordinator` selects the session-backed SendMessage implementation.
/// Team lifecycle is implicit in both registry variants.
///
/// `cron_auth` is the in-process OAuth resolver `RemoteTrigger` uses; `None`
/// leaves the tool on its "not authenticated" pre-flight path (used by the
/// offline registry-snapshot tests).
#[must_use]
pub fn desktop_tool_registry(
    ctx: BuiltinToolContext,
    coordinator: Option<CoordinatorWiring>,
    cron_auth: Option<Arc<dyn tool_cron::ClaudeAiAuthProvider>>,
) -> ToolRegistry {
    let mut reg = ToolRegistry::new();
    // Offline / snapshot path: no command registry to back the Skill tool, so it
    // gets the hermetic `EmptySkillLoader` (tool name unchanged → snapshot-safe).
    // No `CwdChanged` firer here either (offline factory has no hook executor) —
    // the BashTool is the byte-identical no-firer variant. No shared live-cwd
    // cell either: every tool falls back to `ctx.workspace` / the process cwd.
    let _ = register_desktop_tools(
        &mut reg,
        lingxi_core::settings::loader::user_settings_path().unwrap_or_default(),
        ctx,
        coordinator,
        None,
        true,
        None,
        cron_auth,
        None,
        None,
        None,
        None,
        None,
        None,
    );
    reg
}

/// Launches `LocalWorkflow` background tasks for the `Workflow` tool by spawning
/// through the shared [`tasks::registry::TaskRegistry`]. A named workflow uses
/// the exact script snapshot selected by `WorkflowTool`; only an explicit
/// `scriptPath` is read after its permission snapshot, and inline scripts use
/// the call's own source.
struct TaskRegistryWorkflowLauncher {
    registry: Arc<tasks::registry::TaskRegistry>,
    /// Project cwd that owns the session directory; fixed for the session.
    project_cwd: std::path::PathBuf,
    /// Live cwd shared with Bash/orchestrator and sampled for each launch.
    current_cwd: Arc<std::sync::Mutex<std::path::PathBuf>>,
    /// The claude home directory (e.g. `~/.claude`), used to derive
    /// `transcriptDir = <sessionProjectDir>/<sessionId>/subagents/workflows/<runId>`.
    lingxi_home: std::path::PathBuf,
    /// The main session UUID (bare uuid string, no `sess:` prefix), threaded
    /// from the composition root's `main_session_uuid` so the transcript dir
    /// anchors on the correct session.
    session_uuid: String,
    /// Live provider-qualified session model selection published after the
    /// orchestrator exists.
    default_model_selection_provider:
        Arc<std::sync::OnceLock<agent::handle::DefaultModelSelectionProvider>>,
}

#[async_trait::async_trait]
impl tool_workflow::WorkflowLauncher for TaskRegistryWorkflowLauncher {
    async fn launch(
        &self,
        mut spec: tool_workflow::WorkflowLaunchSpec,
    ) -> Result<tool_workflow::WorkflowLaunched, tool_workflow::WorkflowLaunchError> {
        // Tool-driven calls carry the live originating session; only legacy
        // callers that omit it should fall back to the boot session.  Keeping
        // this identity through path derivation and TaskRegistry spawn keeps
        // late workflow settlement on the session that launched it after a
        // Clear/Resume switch.
        let session_uuid = spec
            .session_uuid
            .clone()
            .unwrap_or_else(|| self.session_uuid.clone());
        let cwd = self
            .current_cwd
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let abs = |p: &str| -> std::path::PathBuf {
            let path = std::path::Path::new(p);
            if path.is_absolute() {
                path.to_path_buf()
            } else {
                cwd.join(path)
            }
        };
        // A caller-supplied scriptPath must carry the exact approval snapshot
        // produced by `WorkflowTool::check_permissions`. Never reopen the
        // model pathname here: a parent or leaf symlink may have retargeted
        // since the nested Read decision.
        let script =
            if let Some(raw_path) = spec.script_path.as_deref().filter(|path| !path.is_empty()) {
                let approval = spec.script_path_approval.take().ok_or_else(|| {
                    tool_workflow::WorkflowLaunchError::Message(
                        "Workflow scriptPath permission snapshot is missing; refusing to read it"
                            .into(),
                    )
                })?;
                let requested = abs(raw_path);
                if approval.requested != requested {
                    return Err(tool_workflow::WorkflowLaunchError::Message(
                        "Workflow scriptPath changed after permission was checked".into(),
                    ));
                }
                tool_workflow::read_script_path_after_permission(&approval)?
            } else if let Some(script) = spec.resolved_workflow_script.take() {
                script
            } else if spec.name.as_deref().is_some_and(|name| !name.is_empty()) {
                return Err(tool_workflow::WorkflowLaunchError::Message(
                    "named workflow launch is missing its validated catalog snapshot".into(),
                ));
            } else {
                tool_workflow::resolve_script_at(&spec, |path| std::fs::read_to_string(abs(path)))?
            };
        // Reject a malformed `meta` block at the tool boundary (claude-code parses
        // + validates `meta` when the Workflow tool accepts a script). The
        // byte-exact message surfaces to the model as the tool error.
        workflow::validate_meta(&script).map_err(|error| match error.source_diagnostic() {
            Some(diagnostic) => tool_workflow::WorkflowLaunchError::Source(diagnostic.clone()),
            None => tool_workflow::WorkflowLaunchError::Message(error.to_string()),
        })?;
        // Determinism gate (claude-code validateInput `if (e.script && HKa(...))`):
        // an INLINE `script` may not use Date.now()/Math.random()/new Date()
        // (breaks resume). Author-controlled `scriptPath`/`name` files are exempt.
        let is_inline = spec.script.as_deref().is_some_and(|s| !s.is_empty())
            && spec
                .script_path
                .as_deref()
                .filter(|s| !s.is_empty())
                .is_none();
        if is_inline {
            if let Err(workflow::WorkflowError::Script(m)) = workflow::check_determinism(&script) {
                return Err(tool_workflow::WorkflowLaunchError::Message(m));
            }
        }
        if let Err(error) = workflow::validate_body(&script) {
            let error = match error {
                workflow::WorkflowError::Engine(message)
                | workflow::WorkflowError::Script(message) => message,
                workflow::WorkflowError::ScriptSource(diagnostic) => {
                    return Err(tool_workflow::WorkflowLaunchError::Source(diagnostic));
                }
            };
            let run_id = tool_workflow::mint_run_id(spec.resume_from_run_id.as_deref());
            let workflow_name = workflow::meta_string_value(&script, "name");
            let summary = workflow::meta_string_value(&script, "description");
            return Ok(tool_workflow::WorkflowLaunched {
                task_id: tasks::generate_task_id(tasks::TaskType::LocalWorkflow),
                run_id: Some(run_id),
                workflow_name,
                summary,
                error: Some(error),
                ..Default::default()
            });
        }
        // Resume gate (claude-code validateInput errorCode 3): a `resumeFromRunId`
        // that names a STILL-RUNNING workflow is rejected — two runs sharing a run
        // id would race on the same journal. The WorkflowTool can't reach the task
        // registry from its `ToolUseContext`, so the gate lives here in the
        // launcher (which owns the registry). Message byte-exact (`ED` = TaskStop).
        if let Some(rid) = spec.resume_from_run_id.as_deref().filter(|s| !s.is_empty()) {
            if !tool_workflow::is_valid_run_id(rid) {
                return Err(tool_workflow::WorkflowLaunchError::Message(format!(
                    "resumeFromRunId {rid:?} is not a workflow run id (expected wf_ followed by \
                     at least 6 lowercase alphanumerics or dashes)"
                )));
            }
            if let Some(task_id) = self.registry.find_running_workflow_by_run_id(rid).await {
                return Err(tool_workflow::WorkflowLaunchError::Message(format!(
                    "Workflow {rid} is still running (task {task_id}). Stop it first with \
                     TaskStop({{taskId: \"{task_id}\"}}) before resuming."
                )));
            }
        }

        // Mint the run id at launch (fresh) or reuse the resume id — so it can be
        // returned in the tool result (claude-code `runId`) for `resumeFromRunId`.
        // A clock-nanos × per-process sequence gives a unique id (host clock use
        // is fine — only the workflow SCRIPT is barred from the clock). The
        // surfaced shape matches claude-code 2.1.195 `wf_${randomUUID().slice(0,12)}`
        // = `wf_` + 8 hex + `-` + 3 hex (the first 12 chars of a v4 UUID).
        let run_id = tool_workflow::mint_run_id(spec.resume_from_run_id.as_deref());
        // `meta.name` → `workflowName` in the result.
        let workflow_name = workflow::meta_string_value(&script, "name");
        // `meta.description` → `summary` in the result (claude-code `p = c.meta.description`).
        let summary = workflow::meta_string_value(&script, "description");
        let task_description = summary
            .clone()
            .unwrap_or_else(|| "Dynamic workflow".to_string());
        // Reserve before the first run-id-derived filesystem write. Collect
        // every subsequent error in one block so release is unconditional.
        let reservation = self
            .registry
            .try_reserve_workflow_run_id(&run_id)
            .await
            .map_err(|error| tool_workflow::WorkflowLaunchError::Message(error.to_string()))?;
        let launch_result = async {
            // Persist the script so it is editable + re-runnable via `scriptPath`
            // (claude-code persists every invocation's script "under the session
            // directory"). A `scriptPath` input is already on disk → return it as-is;
            // an inline/`name` script is written under the session's workflow directory.
            let subagents = orchestrator::transcript_paths::subagents_dir(
                &self.lingxi_home,
                &self.project_cwd.to_string_lossy(),
                &session_uuid,
            );
            let script_path = if let Some(p) = spec.script_path.as_deref().filter(|s| !s.is_empty())
            {
                abs(p).to_str().map(str::to_string).ok_or_else(|| {
                    tool_workflow::WorkflowLaunchError::Message(
                        "workflow script path is not valid UTF-8".to_string(),
                    )
                })?
            } else {
                let session_dir = subagents.parent().ok_or_else(|| {
                    tool_workflow::WorkflowLaunchError::Message(
                        "cannot derive workflow session directory".to_string(),
                    )
                })?;
                let dir = session_dir.join("workflows");
                let file = dir.join(format!("{run_id}.js"));
                std::fs::create_dir_all(&dir).map_err(|error| {
                    tool_workflow::WorkflowLaunchError::Message(format!(
                        "cannot create workflow script directory '{}': {error}",
                        dir.display()
                    ))
                })?;
                std::fs::write(&file, &script).map_err(|error| {
                    tool_workflow::WorkflowLaunchError::Message(format!(
                        "cannot persist workflow script '{}': {error}",
                        file.display()
                    ))
                })?;
                file.to_str().map(str::to_string).ok_or_else(|| {
                    tool_workflow::WorkflowLaunchError::Message(
                        "workflow script path is not valid UTF-8".to_string(),
                    )
                })?
            };
            // `transcriptDir` = `<sessionProjectDir>/<sessionId>/subagents/workflows/<runId>`
            // (claude-code `Nte(runId)` → `path.join(CU() ?? _g(gr()), xt(), "subagents",
            // "workflows", e)`). We derive via `orchestrator::transcript_paths::subagents_dir`
            // which computes `<lingxi_home>/projects/<sanitize(cwd)>/<session_uuid>/subagents`,
            // then append `workflows/<runId>`.
            let transcript_dir = { subagents.join("workflows").join(&run_id) };
            std::fs::create_dir_all(&transcript_dir).map_err(|error| {
                tool_workflow::WorkflowLaunchError::Message(format!(
                    "cannot create workflow transcript directory '{}': {error}",
                    transcript_dir.display()
                ))
            })?;
            let transcript_dir_wire = transcript_dir.to_str().map(str::to_string);
            // Derive telemetry fields for tengu_workflow_launched (oracle §7).
            // Claude keeps launch origin separate from the verbatim-builtin
            // flag: an arbitrary scriptPath is still sourced as `scriptPath`,
            // while a named workflow is builtin only when the resolver chose
            // that exact bundled name and source.
            let has_script_path = spec
                .script_path
                .as_deref()
                .filter(|s| !s.is_empty())
                .is_some();
            let named_source = spec
                .workflow_source
                .as_ref()
                .map(tool_workflow::WorkflowCatalogSource::task_source);
            let named_builtin = matches!(
                spec.workflow_source.as_ref(),
                Some(tool_workflow::WorkflowCatalogSource::Builtin)
            ) && spec.script.as_deref().is_none_or(str::is_empty);
            let has_name = spec.name.as_deref().filter(|s| !s.is_empty()).is_some();
            // Claude's invocation mode uses scriptPath first, then the named
            // selector, then a standalone inline script. Keep telemetry's
            // origin in that order when callers provide multiple selectors;
            // a named call may still carry an explicit script body.
            let (invocation_mode, workflow_source) = if has_script_path {
                ("scriptPath".to_string(), "scriptPath".to_string())
            } else if has_name {
                (
                    "named".to_string(),
                    named_source.unwrap_or("custom").to_string(),
                )
            } else {
                ("inline".to_string(), "inline".to_string())
            };
            let task_id = self
                .registry
                .spawn(
                    tasks::TaskType::LocalWorkflow,
                    tasks::TaskSpawnInput::LocalWorkflow {
                        session_uuid: Some(session_uuid.clone()),
                        // Display name = the script's `meta.name` (claude-code
                        // `workflowName`), so an INLINE workflow shows its real name
                        // in `/workflows` rather than the empty fallback; a named
                        // workflow falls back to its saved `spec.name`.
                        workflow_id: workflow_name
                            .clone()
                            .filter(|s| !s.is_empty())
                            .or_else(|| spec.name.clone())
                            .unwrap_or_default(),
                        script,
                        resume_from_run_id: spec.resume_from_run_id.clone(),
                        // The `args` global, serialised to a JSON string for the runtime.
                        args: spec
                            .args
                            .as_ref()
                            .map(|v| serde_json::to_string(v).unwrap_or_default()),
                        run_id: Some(run_id.clone()),
                        invocation_mode: Some(invocation_mode),
                        workflow_source: Some(workflow_source),
                        script_is_verbatim_builtin: Some(named_builtin),
                        transcript_subdir: Some(transcript_dir.clone()),
                        // `t.agentId != null` in claude-code: the Workflow tool stamps
                        // the invocation source before handing the launch spec off.
                        launched_from_subagent: spec.launched_from_subagent,
                        tool_use_id: spec.tool_use_id.clone(),
                        creator_teammate_name: spec.creator_teammate_name.clone(),
                        creator_team_name: spec.creator_team_name.clone(),
                        creator_agent_id: spec
                            .creator_agent_id
                            .as_deref()
                            .and_then(lingxi_core::types::AgentId::parse_prefixed),
                    },
                    task_description.into(),
                )
                .await
                .map_err(|e| tool_workflow::WorkflowLaunchError::Message(e.to_string()))?;
            self.registry
                .set_workflow_resume_metadata(&task_id, script_path.clone(), transcript_dir.clone())
                .await
                .map_err(|error| tool_workflow::WorkflowLaunchError::Message(error.to_string()))?;
            Ok(tool_workflow::WorkflowLaunched {
                task_id,
                run_id: Some(run_id.clone()),
                script_path: Some(script_path),
                workflow_name,
                summary,
                transcript_dir: transcript_dir_wire,
                error: None,
            })
        }
        .await;
        drop(reservation);
        launch_result
    }
}

/// Composition-root source of the `Stop` / `SubagentStop` hook
/// `background_tasks` + `session_crons` snapshot (claude-code
/// `Lic(taskRegistry.all())` / `Mic()`), bound to the live task registry + the
/// project-root cron file. Mirrors the [`orchestrator::RegistryTaskNotifications`]
/// precedent: it owns the SAME `Arc<dyn TaskRegistryHandle>` the tool context
/// holds, plus the shared `current_cwd` cell, and maps both sources through the
/// orchestrator's pure `build_background_tasks` / `build_session_crons` builders.
struct RegistryStopHookSnapshot {
    registry: Arc<dyn lingxi_core::host::task_registry::TaskRegistryHandle>,
    /// Cron storage is anchored to the session's project root. A Bash `cd`
    /// changes hook payload cwd, but must not silently switch which project's
    /// durable schedules appear in Stop hooks.
    project_root: std::path::PathBuf,
}

#[async_trait::async_trait]
impl orchestrator::StopHookSnapshotProvider for RegistryStopHookSnapshot {
    async fn background_tasks(&self) -> Vec<hooks::HookBackgroundTask> {
        // claude passes `taskRegistry.all()` (NOT `.running()`); `wA` inside the
        // builder does the running|pending + isBackgrounded filtering. A registry
        // error degrades to "no tasks" so a transient failure never breaks the
        // turn.
        let records = self
            .registry
            .list(lingxi_core::host::task_registry::TaskListFilter::default())
            .await
            .unwrap_or_default();
        orchestrator::build_background_tasks(&records)
    }

    async fn background_tasks_with_start_times(
        &self,
    ) -> (
        Vec<hooks::HookBackgroundTask>,
        std::collections::HashMap<String, u64>,
    ) {
        let records = self
            .registry
            .list(lingxi_core::host::task_registry::TaskListFilter::default())
            .await
            .unwrap_or_default();
        let start_times = records
            .iter()
            .filter_map(|record| record.started_at_ms.map(|ms| (record.task_id.clone(), ms)))
            .collect();
        (orchestrator::build_background_tasks(&records), start_times)
    }

    async fn session_crons(&self) -> Vec<hooks::HookSessionCron> {
        // claude `Cv()` is the in-memory session cron list; the port persists the
        // durable cron jobs to `<project_root>/.claude/scheduled_tasks.json` —
        // the SESSION store `CronCreate`/`write_tasks_body` write, not the v2
        // task-center store beside it. Read + parse it (a missing/garbage file ⇒
        // no crons, matching claude's unreadable-file-as-empty contract) and map
        // each task into the builder's neutral input.
        let path = cron::tasks_file::session_scheduled_tasks_path(&self.project_root);
        let body = std::fs::read_to_string(&path).unwrap_or_default();
        let doc = cron::tasks_file::parse_tasks(&body);
        let mut inputs: Vec<orchestrator::CronSnapshotInput> = doc
            .tasks
            .into_iter()
            .map(|t| orchestrator::CronSnapshotInput {
                id: t.id,
                cron: t.cron,
                recurring: t.recurring,
                prompt: t.prompt,
            })
            .collect();
        if let Ok(session_jobs) = cron::session_jobs(&self.registry).await {
            inputs.extend(
                session_jobs
                    .into_iter()
                    .map(|task| orchestrator::CronSnapshotInput {
                        id: task.id,
                        cron: task.cron,
                        recurring: Some(task.recurring),
                        prompt: task.prompt,
                    }),
            );
        }
        orchestrator::build_session_crons(&inputs)
    }
}

/// Register the desktop tool set into an existing (empty) registry.
///
/// Each `tool_*::register_all` consumes a clone of `ctx`; the final crate
/// takes ownership to avoid a redundant clone.
///
/// When `coordinator` is present, its session-backed SendMessage replaces
/// the builtin implementation. Each tool name is registered exactly once.
/// JSONL-backed [`tool_api::WorktreeStatePersister`] (parity 2.1.212's
/// `saveWorktreeState`): appends a `worktree-state` entry — carrying the active
/// worktree's serialized session, or `null` on exit — to the session transcript,
/// keyed by the bare `session_uuid` the resume loader reads back
/// (`read_worktree_state`). Persistence is best-effort: a failed append is logged
/// and swallowed so it never fails the `EnterWorktree`/`ExitWorktree` tool call
/// (matching claude's `.catch(...)` on `xX`).
struct JsonlWorktreeStatePersister {
    writer: Arc<session::jsonl::writer::JsonlWriter>,
}

fn configure_session_hook_root(
    executor: hooks::HookExecutorImpl,
    cfg: &DesktopConfig,
) -> hooks::HookExecutorImpl {
    executor.with_project_root(
        cfg.initial_project_root
            .clone()
            .unwrap_or_else(|| cfg.cwd.clone()),
    )
}

/// A deferred headless mount owns its truncated/fork history and lifecycle.
/// Ordinary desktop mounts restore the captured source before hooks append.
async fn hydrate_captured_session_before_start(
    orchestrator: &orchestrator::ConversationOrchestrator,
    cfg: &DesktopConfig,
    model_provenance: lingxi_core::host::ModelProvenance,
) -> Result<&'static str, BuildError> {
    if cfg.defer_session_start {
        return Ok("startup");
    }
    let Some(snapshot) = cfg.session_resume_snapshot.as_ref() else {
        return Ok("startup");
    };
    let session_id = orchestrator.session().lock().await.session_id.as_uuid();
    if snapshot.source_session_id != session_id.to_string() {
        return Err(BuildError::Orchestrator(
            "cold resume snapshot does not match the active session".into(),
        ));
    }
    let parsed;
    let loaded = match cfg.prepared_session_resume() {
        Some(loaded) => loaded,
        None => {
            parsed = session::jsonl::route_lines(&snapshot.content);
            &parsed
        }
    };
    let (messages, _) = session::jsonl::build_conversation_chain(loaded, &session_id.to_string());
    if messages.is_empty()
        && !loaded
            .mobile_empty_sessions
            .contains(&session_id.to_string())
        && !session_state::is_mode_only_draft(&snapshot.content, &session_id.to_string())
    {
        return Err(BuildError::Orchestrator(
            "cold resume snapshot contains no conversation".into(),
        ));
    }
    // Assembly may already have resolved an agent, preference or auto-mode
    // policy into a different live mode than the raw configuration value.
    let resolved_permission_mode = orchestrator
        .permission_mode()
        .as_deref()
        .and_then(permission::PermissionMode::from_policy_wire)
        .unwrap_or(cfg.permission_mode);
    orchestrator
        .restore_captured_session_history(
            session_id,
            &messages,
            &loaded.messages_in_order,
            cfg.cli_agent.is_some()
                || model_provenance != lingxi_core::host::ModelProvenance::ProviderCatalogTier,
            resolved_permission_mode,
            session::JsonlWriter::fixed_session_mode_from_source(
                &snapshot.content,
                &session_id.to_string(),
            )
            .map_err(BuildError::Orchestrator)?,
            &snapshot.content,
        )
        .await
        .map_err(BuildError::Orchestrator)?;
    Ok("resume")
}

#[async_trait::async_trait]
impl tool_api::WorktreeStatePersister for JsonlWorktreeStatePersister {
    async fn persist_worktree_state(&self, session: Option<&tool_api::WorktreeSession>) {
        let payload = session.map(tool_api::WorktreeSession::to_persisted_json);
        if let Err(e) = self
            .writer
            .append_worktree_state_for_current_session(payload.as_ref())
            .await
        {
            tracing::warn!(error = %e, "failed to persist worktree-state transcript record");
        }
    }
}

async fn restore_session_worktree_state(
    payload: serde_json::Value,
    persistent: bool,
    writer: &session::JsonlWriter,
    cwd: &SessionCwd,
    cell: &tool_api::WorktreeSessionCell,
) {
    match tool_api::WorktreeSession::from_persisted_json(&payload)
        .filter(|restored| restored.worktree_path.is_dir())
    {
        Some(restored) => {
            cwd.change_cwd(restored.worktree_path.clone());
            *cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(restored);
        }
        None if !payload.is_null() && persistent && writer.active_path().is_file() => {
            if let Err(error) = writer.append_worktree_state_for_current_session(None).await {
                tracing::warn!(%error, "failed to clear unavailable resumed worktree state");
            }
        }
        None => {}
    }
}

#[cfg(test)]
#[path = "tests/workspace_session_identity_tests.rs"]
mod workspace_session_identity_tests;

#[cfg(test)]
#[path = "tests/desktop_fusion_price_book_test.rs"]
mod desktop_fusion_price_book_test;

#[cfg(test)]
#[path = "tests/desktop_fusion_catalog_row_test.rs"]
mod desktop_fusion_catalog_row_test;

fn desktop_fusion_executor(
    spawner: Arc<dyn lingxi_core::host::subagent_spawn::SubagentSpawner>,
    side_query: Arc<dyn sidequery::SideQueryClient>,
    cfg: &DesktopConfig,
    attempts: Arc<fusion_attempts::DesktopFusionAttempts>,
    // Round-4 review finding [8]: a `ModelSource` (typically
    // `FusionCatalogModelSource`, `LlmStack::fusion_catalog_source`) instead
    // of a frozen `Vec<CatalogModel>` — the orchestrator already re-queries
    // `list()` on every run, so this is what lets a mid-session credential
    // refresh (`FusionCatalogRefresher::refresh`) actually reach it.
    catalog: Arc<dyn fusion::ModelSource>,
    bus: Arc<telemetry::AnalyticsBus>,
    pricing: Arc<cost::PricingCatalog>,
    implement_host: Option<Arc<dyn lingxi_core::host::FusionImplementHost>>,
) -> Arc<dyn lingxi_core::host::FusionExecutor> {
    // Boot-time validation: surface malformed Fusion layers and a configured
    // default strategy's merged runtime through a log line. A missing default
    // is normal before the user selects a strategy; selection-specific
    // validation belongs to capture_strategy and must not make a fresh,
    // unconfigured CLI emit a startup warning. Always build the live
    // orchestrator below — its config source and preflight revalidate on each
    // call, so invalid settings still fail and recover after a saved fix.
    if let Err(error) = desktop_fusion_boot_validation(cfg) {
        tracing::warn!(
            error = %error,
            "fusion.* settings failed boot-time validation; \
             /fusion will report this until the settings file is fixed"
        );
    }
    let config_source: Arc<dyn fusion::FusionConfigSource> = Arc::new(DesktopFusionConfigSource {
        cfg: cfg.clone_for_runtime_controls(),
    });
    let mut inner = fusion::FusionOrchestrator::new(spawner, side_query, config_source, catalog)
        .with_bus(bus)
        .with_price_book(Arc::new(DesktopFusionPriceBook::new(pricing)))
        .with_panel_admission()
        .with_attempt_registrar(attempts);
    if let Some(host) = implement_host {
        inner = inner.with_implement_host(host);
    }
    Arc::new(DesktopFusionExecutor {
        inner: Arc::new(inner),
        cfg: cfg.clone_for_runtime_controls(),
    })
}

fn desktop_fusion_boot_validation(
    cfg: &DesktopConfig,
) -> Result<(), lingxi_core::host::FusionError> {
    let layers = desktop_fusion_layers(cfg)?;
    desktop_fusion_boot_validation_for_layers(&layers)
}

fn desktop_fusion_boot_validation_for_layers(
    layers: &[lingxi_core::host::fusion_strategy::FusionSettingsLayer],
) -> Result<(), lingxi_core::host::FusionError> {
    use lingxi_core::host::fusion_strategy::{
        default_fusion_strategy, fusion_global_settings, resolve_fusion_strategy,
    };
    use lingxi_core::host::FusionError;

    // Validate every admitted registry and the effective global settings even
    // when no strategy has been selected. This keeps malformed layers visible
    // without treating the absent default as a bad configuration.
    fusion_global_settings(layers)
        .map_err(|error| FusionError::InvalidConfiguration(error.to_string()))?;
    let Some(default_strategy) = default_fusion_strategy(layers)
        .map_err(|error| FusionError::InvalidConfiguration(error.to_string()))?
    else {
        return Ok(());
    };

    // Validate the same selected strategy Fusion will use, including merged
    // runtime-only constraints, but only when a default actually exists.
    let selection = resolve_fusion_strategy(layers, Some(&default_strategy))
        .map_err(|error| FusionError::InvalidConfiguration(error.to_string()))?;
    fusion::FusionRuntimeConfig::from_settings(&selection.config).map(|_| ())
}

#[cfg(test)]
#[path = "tests/desktop_fusion_executor_boot_test.rs"]
mod desktop_fusion_executor_boot_test;

/// Assemble the desktop builtin tool set.
///
/// `fusion` is the complete executor/recorder-factory pair. The offline
/// snapshot path passes `None` so the Agent listing stays inert and the locked
/// tool-name snapshot is unchanged. Mobile never reaches this function.
#[allow(clippy::too_many_arguments)]
pub fn register_desktop_tools(
    reg: &mut ToolRegistry,
    user_settings_path: std::path::PathBuf,
    ctx: BuiltinToolContext,
    coordinator: Option<CoordinatorWiring>,
    ask_user_question_resolver: Option<
        Arc<dyn tool_ui::ask_user_question::AskUserQuestionResolver>,
    >,
    advertise_ask_user_question: bool,
    computer_access_resolver: Option<Arc<dyn tool_computer_use::ComputerAccessResolver>>,
    cron_auth: Option<Arc<dyn tool_cron::ClaudeAiAuthProvider>>,
    skill_loader: Option<Arc<dyn tool_skill::skill::SkillLoader>>,
    cwd_changed_firer: hooks::OptionalCwdChangedFirer,
    web_side_query: Option<Arc<dyn sidequery::SideQueryClient>>,
    live_cwd: Option<tool_api::LiveCwdCell>,
    worktree_state_persister: Option<Arc<dyn tool_api::WorktreeStatePersister>>,
    fusion: Option<tool_agent::AgentFusionServices>,
) -> (
    tool_cron::WakeupSchedulerCell,
    std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    // ----- cross-platform tool crates (also linked by harness-runtime::mobile, P11) ---
    // (P2-08) The shared live-cwd cell (`getCwd()`/`Ct()`): the desktop `BashTool`
    // writes it on a `cd`, and Read/Glob/Grep + the LSP tool read it as their live
    // cwd (default search dir, "does not exist" cwd notes, relative path root),
    // 1:1 with claude-code's single session-global cwd. `None` (offline factory)
    // falls every tool back to `ctx.workspace` / the process cwd — byte-identical.
    tool_file::register_all_with_live_cwd(reg, ctx.clone(), live_cwd.clone());
    // BASH.4 `onCwdChangedForHooks` (Shell.ts:409): when a firer is supplied (real
    // desktop sessions wire one over the shared `Arc<HookExecutorImpl>`), a `cd`
    // inside a Bash call fires the `CwdChanged` hook. `None` (the offline
    // registry-snapshot path) keeps the byte-identical no-firer BashTool — the
    // registered tool NAMES are unchanged either way, so the locked tool-list
    // snapshot is unaffected. `harness-runtime::mobile` never reaches this call (it does
    // not register the shell tools).
    tool_shell::register_all_with_cwd_firer(reg, ctx.clone(), cwd_changed_firer, live_cwd.clone());
    tool_web::register_all(reg, ctx.clone(), web_side_query);
    tool_plan::register_all(reg, ctx.clone());
    tool_meta::register_all_with_settings_path(reg, ctx.clone(), user_settings_path);
    // The `computer` tool (M8-P11b). Cross-platform-registerable — its own
    // `is_enabled()` gates on `ctx.computer_control` being wired (real backend
    // only on macOS today), so registering it unconditionally here is safe:
    // it simply advertises as disabled wherever no backend exists. Real
    // sessions supply a `TuiBridgeResolver` so `request_access` surfaces the
    // approval dialog; `None` (offline/mobile) keeps the fail-closed
    // `DenyAllResolver` default.
    match computer_access_resolver {
        Some(resolver) => {
            tool_computer_use::register_all_with_access_resolver(reg, ctx.clone(), resolver);
        }
        None => tool_computer_use::register_all(reg, ctx.clone()),
    }
    // Register the unified media operations whenever the shared app-scoped
    // facade exists. The live service capabilities filter each tool from the
    // model catalog, including changes delivered after this runtime is built.
    // Readiness stays an execution-time concern so permission prompts and
    // temporary resource contention do not hide supported operations.
    tool_media::register_all(reg, ctx.clone());
    // `RemoteTrigger` gets the credential-store auth provider on desktop so it
    // can drive the claude.ai CCR API in-process. `register_all_with_auth`
    // registers `ScheduleCron` + `RemoteTrigger` (the latter with `cron_auth`)
    // and `ScheduleWakeup`; it returns the wakeup cell threaded out to `build`
    // → `DesktopRuntime` so the bridge fills it once the per-connection queue +
    // spawner exist (see `boot::assemble`).
    let (wakeup_cell, loop_wakeup_armed) =
        tool_cron::register_all_with_auth(reg, ctx.clone(), cron_auth);
    // In coordinator mode the richer `coordinator` `SendMessage` (registered
    // below, IN PLACE OF this builtin) carries the swarm routing surface, so we
    // skip the leaner `tool_ui` `SendMessage` here — otherwise, because the
    // registry's `find_by_name` is builtin-first, the earlier `tool_ui` copy
    // would silently shadow the coordinator one.
    if coordinator.is_some() {
        if let Some(resolver) = ask_user_question_resolver.clone() {
            tool_ui::register_all_except_send_message_with_ask_resolver(reg, ctx.clone(), resolver);
        } else if !advertise_ask_user_question {
            tool_ui::register_all_except_send_message_without_ask_user_question(reg, ctx.clone());
        } else {
            tool_ui::register_all_except_send_message(reg, ctx.clone());
        }
    } else if let Some(resolver) = ask_user_question_resolver {
        tool_ui::register_all_with_ask_resolver(reg, ctx.clone(), resolver);
    } else if !advertise_ask_user_question {
        tool_ui::register_all_without_ask_user_question(reg, ctx.clone());
    } else {
        tool_ui::register_all(reg, ctx.clone());
    }
    // PARITY (2.1.207 H-BIN-03): the `Artifact` tool (binary `eIs`, name `dw`).
    // Registered always on desktop; its `is_enabled` replicates CC's `dY()` gate
    // — the Statsig gate `tengu_cobalt_plinth` (code-default FALSE with no flag
    // backend) AND `allow_cobalt_plinth` AND first-party auth AND subscription
    // tier — so with no Statsig backend the tool registers DISABLED (invisible
    // to the model), byte-identical to the shipped binary on a host without the
    // `cobalt_plinth` gate. The publish/list claude.ai pipeline and
    // `artifact-capabilities` remain Stage-2. `artifact-design` and
    // `plan-artifact` are separate skills and do not enable this tool.
    reg.register_builtin(Arc::new(tool_ui::ArtifactTool::new(ctx.clone())));
    // SKILLEXEC.2: when a `SkillLoader` is supplied (real sessions wire the
    // `CommandRegistry`-backed loader), register the `Skill` tool with it so a
    // model-invoked skill resolves to a real slash command and expands. The
    // `None` path (offline registry-snapshot tests) keeps the hermetic
    // `EmptySkillLoader` — the registered tool NAME ("Skill") is identical
    // either way, so the locked tool-list snapshot is unaffected.
    match skill_loader {
        Some(loader) => {
            reg.register_builtin(Arc::new(tool_skill::SkillTool::with_loader(
                ctx.clone(),
                loader,
            )));
        }
        None => tool_skill::register_all(reg, ctx.clone()),
    }
    tool_task::register_all(reg, ctx.clone());
    // ----- desktop-only tool crates ----------------------------------------
    // Fusion is injected here (not inside `tool_agent::register_all`) so mobile
    // and snapshot tests keep an inert Agent tool.
    tool_agent::register_with_fusion_services(reg, ctx.clone(), fusion);
    if let Some(CoordinatorWiring { team, spawn_seam }) = coordinator {
        for tool in coordinator::internal_tools::coordinator_internal_tools(
            team,
            spawn_seam,
            tool_ui::send_message::truncate_preview,
        ) {
            reg.register_builtin(tool);
        }
    }
    // (parity 2.1.212) Thread the transcript persister into EnterWorktree /
    // ExitWorktree so a create/enter writes a `worktree-state` entry and an exit
    // writes the clear record — the persist half of resume restoration. `None`
    // (offline factory / `--no-session-persistence`) leaves the tools on their
    // pre-persist path.
    tool_worktree::register_all_with_persister(reg, ctx.clone(), worktree_state_persister);
    tool_mcp::register_all(reg, ctx.clone());
    tool_lsp::register_all_with_live_cwd(reg, ctx, live_cwd);
    (wakeup_cell, loop_wakeup_armed)
}

/// Assemble the desktop builtin **skill** registry.
///
/// Delegates to `skill::register_desktop`, the single place that names
/// the desktop builtin skill set. Empty in M8 (no Rust-bundled skills yet —
/// skills are markdown loaded from disk by the session loader); the mobile
/// composition root will call `skill::register_mobile` instead.
#[must_use]
pub fn desktop_skill_registry() -> SkillRegistry {
    let mut reg = SkillRegistry::new();
    skill::register_desktop(&mut reg);
    reg
}

/// The single device-audio service a desktop host can inject.
///
/// `None` when the host has no audio path; the bridge path fills it from the
/// connection it is assembling. That service may report unknown support until
/// the connected client sends its initial capability snapshot.
#[derive(Clone)]
pub struct DesktopAudio {
    /// App-scoped device audio service.
    pub service: Arc<dyn lingxi_core::host::audio::AudioService>,
}

impl DesktopAudio {
    /// Compose device-only audio, installed offline backends and hosted cloud
    /// routes. A native service already implementing complete v4 policy should
    /// continue using `from_single` to resolve routing only once.
    pub fn from_unified(
        device: Arc<dyn lingxi_core::host::audio::AudioService>,
        offline: Vec<media_runtime::OfflineAudioBackend>,
        cloud_host: Option<Arc<dyn media_runtime::CloudAudioHost>>,
        settings: media_runtime::AudioRoutingSettings,
        owner: Option<lingxi_core::host::audio::AudioOwner>,
    ) -> Self {
        let service = Arc::new(media_runtime::UnifiedAudioService::new(
            device, offline, cloud_host, settings,
        ));
        Self {
            service: match owner {
                Some(owner) => service.for_owner(owner),
                None => service,
            },
        }
    }

    /// Build from one app-scoped audio service.
    #[must_use]
    pub fn from_single<T>(implementation: Arc<T>) -> Self
    where
        T: lingxi_core::host::audio::AudioService + 'static,
    {
        Self {
            service: implementation,
        }
    }
}

impl std::fmt::Debug for DesktopAudio {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DesktopAudio(<configured>)")
    }
}

#[cfg(test)]
fn resolve_workflow_size_guideline(
    cfg: &DesktopConfig,
    cwd: &std::path::Path,
    managed_layers: &[lingxi_core::settings::SettingsJson],
) -> Result<(tool_workflow::WorkflowSizeGuideline, bool, bool), lingxi_core::settings::SettingsError>
{
    let defaults = lingxi_core::settings::SettingsJson {
        workflow_size_guideline: Some("medium".to_string()),
        ..Default::default()
    };
    let user_settings_path = cfg.lingxi_home.join("settings.json");
    let effective = lingxi_core::settings::Settings::load_with_layers_from_user_path(
        lingxi_core::settings::LoadInputs {
            env: &std::collections::BTreeMap::new(),
            project_dir: cwd,
            defaults,
        },
        lingxi_core::settings::FileLayerScope {
            include_user: cfg.setting_source_scope.0,
            include_project: cfg.setting_source_scope.1,
            include_local: cfg.local_settings_enabled(),
        },
        lingxi_core::settings::SupplementalLayers {
            cli_layer: cfg.flag_settings.as_ref(),
            managed_layers,
        },
        Some(&user_settings_path),
    )?;
    let wire = effective
        .settings
        .workflow_size_guideline
        .as_deref()
        .unwrap_or("medium");
    let guideline = tool_workflow::WorkflowSizeGuideline::from_wire(wire);
    let source = effective
        .effective_for("workflowSizeGuideline")
        .and_then(|provenance| provenance.contributors.last())
        .copied();
    let managed = source == Some(lingxi_core::settings::tracer::Source::Managed);
    let is_default = source == Some(lingxi_core::settings::tracer::Source::Defaults);
    Ok((guideline, managed, is_default))
}

#[cfg(test)]
fn resolve_workflow_session_enabled(
    cfg: &DesktopConfig,
    cwd: &std::path::Path,
    managed_layers: &[lingxi_core::settings::SettingsJson],
) -> Result<(bool, bool), lingxi_core::settings::SettingsError> {
    let defaults = lingxi_core::settings::SettingsJson {
        enable_workflows: Some(true),
        ..Default::default()
    };
    let user_settings_path = cfg.lingxi_home.join("settings.json");
    let effective = lingxi_core::settings::Settings::load_with_layers_from_user_path(
        lingxi_core::settings::LoadInputs {
            env: &std::collections::BTreeMap::new(),
            project_dir: cwd,
            defaults,
        },
        lingxi_core::settings::FileLayerScope {
            include_user: cfg.setting_source_scope.0,
            include_project: cfg.setting_source_scope.1,
            include_local: cfg.local_settings_enabled(),
        },
        lingxi_core::settings::SupplementalLayers {
            cli_layer: cfg.flag_settings.as_ref(),
            managed_layers,
        },
        Some(&user_settings_path),
    )?;
    let enabled = effective.settings.enable_workflows.unwrap_or(true);
    let managed = effective
        .effective_for("enableWorkflows")
        .and_then(|provenance| provenance.contributors.last())
        .copied()
        == Some(lingxi_core::settings::tracer::Source::Managed);
    Ok((enabled, managed))
}

pub(super) fn resolve_workflow_size_guideline_from_effective(
    effective: &lingxi_core::settings::EffectiveSettings,
) -> (tool_workflow::WorkflowSizeGuideline, bool, bool) {
    let wire = effective
        .settings
        .workflow_size_guideline
        .as_deref()
        .unwrap_or("medium");
    let guideline = tool_workflow::WorkflowSizeGuideline::from_wire(wire);
    let source = effective
        .effective_for("workflowSizeGuideline")
        .and_then(|provenance| provenance.contributors.last())
        .copied();
    (
        guideline,
        source == Some(lingxi_core::settings::tracer::Source::Managed),
        source == Some(lingxi_core::settings::tracer::Source::Defaults),
    )
}

pub(super) fn resolve_workflow_session_enabled_from_effective(
    effective: &lingxi_core::settings::EffectiveSettings,
) -> (bool, bool) {
    let enabled = effective.settings.enable_workflows.unwrap_or(true);
    let managed = effective
        .effective_for("enableWorkflows")
        .and_then(|provenance| provenance.contributors.last())
        .copied()
        == Some(lingxi_core::settings::tracer::Source::Managed);
    (enabled, managed)
}

fn base_command_registry(native_defaults: bool) -> CommandRegistry {
    let mut reg = CommandRegistry::new();
    register_all_builtin_commands(&mut reg);
    // Bundled programmatic skills (`/loop`), port of `registerBundledSkills`.
    // Gated on the same cron kill-switch the scheduler uses
    // (`isKairosCronEnabled` ↔ `cron_scheduler_enabled(CLAUDE_CODE_DISABLE_CRON)`,
    // loop.ts:83). Registered AFTER builtins; `/loop` is not a builtin name so no
    // shadow conflict.
    let cron_enabled =
        cron_scheduler_enabled(std::env::var("CLAUDE_CODE_DISABLE_CRON").ok().as_deref());
    command_api::builtins::bundled::register_for_host(&mut reg, cron_enabled, native_defaults);
    reg
}

#[allow(clippy::too_many_arguments)]
async fn register_disk_commands(
    reg: &mut CommandRegistry,
    cwd: &std::path::Path,
    lingxi_home: &std::path::Path,
    managed_dir: &std::path::Path,
    home: &std::path::Path,
    gates: CustomizationGates,
    strict_plugin_only_skills: bool,
    additional_command_dirs: &[std::path::PathBuf],
    additional_skill_dirs: &[std::path::PathBuf],
    project_names: Option<&mut std::collections::HashSet<String>>,
    batch: &command_api::markdown_loader::SkillDiskBatch,
) -> (usize, usize) {
    if gates.bare {
        (
            0,
            command_api::builtins::load_and_register_additional_skill_commands(
                reg,
                cwd,
                additional_skill_dirs,
            )
            .await,
        )
    } else if strict_plugin_only_skills {
        (
            command_api::builtins::load_and_register_managed_custom_commands(reg, managed_dir)
                .await,
            command_api::builtins::load_and_register_managed_skill_commands(reg, managed_dir).await,
        )
    } else {
        (
            command_api::builtins::load_and_register_custom_commands_with_roots(
                reg,
                cwd,
                lingxi_home,
                managed_dir,
                home,
                additional_command_dirs,
            )
            .await,
            {
                let (count, names) = command_api::builtins::load_and_register_skill_catalog(
                    reg,
                    cwd,
                    lingxi_home,
                    Some(managed_dir),
                    home,
                    additional_skill_dirs,
                    project_names.is_some(),
                    batch,
                )
                .await;
                if let Some(out) = project_names {
                    *out = names;
                }
                count
            },
        )
    }
}

/// Assemble the desktop slash-command registry.
///
/// Mirrors the boot sequence the CLI used inline before P6:
/// [`register_all_builtin_commands`] seeds the builtin handlers, then
/// [`register_core_batch_1`] + [`register_core_batch_2`] overwrite the wired
/// core handlers with their orchestrator/auth-bound implementations.
#[must_use]
async fn desktop_command_registry(
    owned: bool,
    native_defaults: bool,
    handle: Arc<dyn OrchestratorHandle>,
    cwd: &std::path::Path,
    lingxi_home: &std::path::Path,
    gates: CustomizationGates,
    strict_plugin_only_skills: bool,
    // Native `host.extensionsConfig.additionalDirectoriesForClaudeMd()` roots
    // supplied by this host (`--add-dir`). Each contributes
    // `<root>/<DOT_DIR>/skills` to discovery. Settings
    // `permissions.additionalDirectories` widen tool access but are not this
    // host callback and must not create skill roots.
    native_skill_roots: &[std::path::PathBuf],
    _managed_policy_snapshot_cache: settings_watch::ManagedPolicySnapshotCache,
    // SKILLEXEC: the SAME shared command-registry slot the slash dispatcher and
    // `Skill` tool loader observe (filled by `build()` right after this returns).
    // `/reload-skills` (batch 8) mutates it live so a reload refreshes the set
    // the rest of the session sees.
    shared_registry: Arc<RwLock<CommandRegistry>>,
    workflow_tool: Arc<tool_workflow::WorkflowTool>,
    workflow_command_snapshot: Arc<crate::workflow_catalog::WorkflowCommandSnapshot>,
    tools: Arc<ToolRegistry>,
) -> Result<CommandRegistry, lingxi_core::settings::SettingsError> {
    let mut reg = base_command_registry(native_defaults);
    register_core_batch_1(&mut reg, handle.clone());
    register_core_batch_2(&mut reg, handle.clone());
    register_core_batch_4(&mut reg, handle.clone());
    register_core_batch_5(&mut reg, handle.clone());
    // Desktop-only command handlers: currently none — the desktop command names
    // (/commit, /diff, /review, /chrome, /ide, …) are served as command-core
    // unimplemented stubs. Register real desktop handlers on `reg` directly here
    // when a future milestone implements them.
    // SLASH.2: discover + register custom `.lingxi/commands/**.md` commands
    // (project up to git-root/home, plus user + managed layers), the same
    // layering claude-code's getCommands uses. Registered AFTER builtins so a
    // same-named custom command shadows a builtin (TS findCommand order).
    let home = dirs::home_dir().unwrap_or_else(|| lingxi_home.to_path_buf());
    let managed_dir = crate::desktop::settings_watch::managed_settings_dir();
    // The `--add-dir` skill tier. `load_skill_markdown_files_with_roots` takes
    // ALREADY-RESOLVED skill directories (a test pins that contract), so the
    // `<root>/<DOT_DIR>/skills` join belongs to the caller — here.
    let additional_skill_dirs: Vec<std::path::PathBuf> = native_skill_roots
        .iter()
        .map(|root| {
            permission_config::expand_trusted_dir(root, cwd, Some(&home))
                .join(branding::DOT_DIR)
                .join("skills")
        })
        .collect();
    let additional_command_dirs = native_skill_roots
        .iter()
        .map(|root| {
            permission_config::expand_trusted_dir(root, cwd, Some(&home))
                .join(branding::DOT_DIR)
                .join("commands")
        })
        .collect::<Vec<_>>();
    // Batch 8: the newly-ported implemented commands (`/fork`, `/goal`,
    // `/recap`, `/reload-skills`, `/skill-doctor`, `/stop`). Wired here (after
    // the skill-discovery roots are known, before the `disables_skills` early
    // return) so the builtins register regardless of the customization gate.
    let disable_agent_view = load_merged_disable_agent_view(cwd)?;
    command_api::builtins::register_core_batch_8(
        &mut reg,
        handle.clone(),
        shared_registry.clone(),
        cwd.to_path_buf(),
        lingxi_home.to_path_buf(),
        Some(managed_dir.clone()),
        home.clone(),
        additional_skill_dirs.clone(),
        gates.safe_mode,
        disable_agent_view,
    );
    let prepare_workflows = workflow_command_snapshot.prepare_reload(workflow_tool.clone());
    let media_tools = tools.clone();
    let reload_finalizer: command_api::builtins::reload_skills::PrepareReload =
        Arc::new(move || {
            let publish = prepare_workflows();
            let tools = media_tools.clone();
            Box::new(move |registry| {
                publish(registry);
                crate::media_skill::register_media_skill_for_tools(registry, tools);
            })
        });
    reg.register_builtin_handler(Arc::new(
        command_api::builtins::ReloadSkillsHandler::with_all_roots(
            shared_registry,
            cwd.to_path_buf(),
            lingxi_home.to_path_buf(),
            Some(managed_dir.clone()),
            home.clone(),
            additional_skill_dirs.clone(),
            gates.safe_mode,
        )
        .with_additional_command_dirs(additional_command_dirs.clone())
        .with_additional_skills_only(gates.bare)
        .with_managed_only(strict_plugin_only_skills)
        .with_reload_preparation(reload_finalizer),
    ));
    crate::media_skill::register_media_skill_for_tools(&mut reg, tools.clone());
    // Native CMr suppresses all disk customizations in safe mode. Bare mode
    // admits only explicitly supplied additional skill roots; it skips the
    // managed/user/project scan and all legacy command directories.
    if gates.safe_mode
        || (gates.bare && (additional_skill_dirs.is_empty() || strict_plugin_only_skills))
    {
        return Ok(reg);
    }
    let (registered, registered_skills) = register_disk_commands(
        &mut reg,
        cwd,
        lingxi_home,
        &managed_dir,
        &home,
        gates,
        strict_plugin_only_skills,
        &additional_command_dirs,
        &additional_skill_dirs,
        None,
        &command_api::markdown_loader::SkillDiskBatch::new(owned),
    )
    .await;
    reg.register_builtin_handler(Arc::new(
        command_api::builtins::SkillsHandler::with_all_roots(
            cwd.to_path_buf(),
            lingxi_home.to_path_buf(),
            Some(managed_dir),
            additional_skill_dirs,
        )
        .with_additional_skills_only(gates.bare)
        .with_managed_only(strict_plugin_only_skills),
    ));
    tracing::debug!(
        custom_commands = registered,
        skill_commands = registered_skills,
        "registered custom slash commands"
    );
    Ok(reg)
}

/// Everything a host needs to drive a conversation, built deterministically by
/// [`build`] from a [`DesktopConfig`].
///
/// This is the lifted shape of `apps/cli`'s `Runtime` (F2-01): moving the
/// runtime wiring out of the CLI binary lets the bridge-server (which CANNOT
/// depend on `apps/cli` — app→app is a leaf, `scripts/checks/check_deps.py:99`)
/// construct an identical orchestrator. The CLI now derives a `DesktopConfig`
/// from `Argv`/env and calls `build`.
/// (`!` bash mode) Desktop implementation of the TUI's
/// [`tool_api::bash_runner::BashRunner`] seam.
///
/// Runs a TUI `!command` through the SAME sandboxed [`tool_shell::BashTool`] the
/// model's `Bash` tool uses — NEVER a raw `std::process`/`Command`. It holds a
/// clone of the session [`BuiltinToolContext`] (which carries the live
/// `sandbox_runner` + `sandbox_runtime` config + process runner), constructs a
/// fresh `BashTool` per call, and maps the tool's result `data.{stdout,stderr}`
/// into a [`tool_api::bash_runner::BashRunOutput`]. Because the command rides the same
/// `BashTool::call` path, it is wrapped by the same M2-04 sandbox decision matrix
/// and `sandbox-runtime` runner as a model-issued Bash call. `BashTool`'s
/// `check_permissions` is an allow-all gate, so a user-typed `!` runs sandboxed
/// without a separate permission prompt (matching claude-code's bash mode).
struct DesktopBashRunner {
    ctx: BuiltinToolContext,
}

// Typed host Bash owns a distinct immutable process registration. Unlike
// model turn abort, cancellation here must stop the command, not background it.
struct TypedBashProcess {
    inner: Arc<dyn lingxi_core::host::ProcessRunner>,
    owner: String,
    cancel: tokio_util::sync::CancellationToken,
}

impl TypedBashProcess {
    async fn execute(
        &self,
        command: &lingxi_core::host::SandboxedCommand,
        max_output_bytes: Option<usize>,
    ) -> Result<lingxi_core::host::ForegroundRunResult, mobile_linux_api::ProcessError> {
        if self.cancel.is_cancelled() {
            return Err(mobile_linux_api::ProcessError::Io(
                "Bash command cancelled".into(),
            ));
        }
        let command = command
            .clone()
            .with_process_owner(Some(self.owner.clone()))
            .with_auto_background_on_timeout(false);
        // Use the existing sandboxed capture path: it never transfers this
        // typed invocation into auto-background work. Preserve and poll the
        // SAME runner through cancellation so it owns the child wait/reap.
        let mut running = Box::pin(
            self.inner
                .run_foreground_with_output_limit(&command, max_output_bytes),
        );
        let result = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => {
                loop {
                    // The launch itself may have yielded before registering a
                    // child. Recheck the immutable owner until the held future
                    // has finished; every platform rechecks registration tokens
                    // before signalling, rather than acting on stale PIDs.
                    self.inner.kill_owner_processes(&self.owner).await;
                    tokio::select! {
                        biased;
                        result = &mut running => break result,
                        _ = tokio::time::sleep(std::time::Duration::from_millis(10)) => {},
                    }
                }
            }
            result = &mut running => result,
        };
        drop(running);
        // Failure remains failure. Never turn an uncertain termination into a
        // successful shell response just because cancellation was requested.
        let output = result?;
        if self.cancel.is_cancelled() {
            return Err(mobile_linux_api::ProcessError::Io(
                "Bash command cancelled".into(),
            ));
        }
        Ok(output)
    }
}

#[async_trait::async_trait]
impl lingxi_core::host::ProcessRunner for TypedBashProcess {
    async fn run(
        &self,
        command: &lingxi_core::host::SandboxedCommand,
    ) -> Result<mobile_linux_api::ProcessOutput, mobile_linux_api::ProcessError> {
        match self.execute(command, None).await?.outcome {
            lingxi_core::host::ForegroundOutcome::Completed(output) => Ok(output),
            lingxi_core::host::ForegroundOutcome::MovedToBackground(_) => {
                Err(mobile_linux_api::ProcessError::Unsupported)
            }
        }
    }
    async fn run_foreground_with_output_limit(
        &self,
        command: &lingxi_core::host::SandboxedCommand,
        max_output_bytes: Option<usize>,
    ) -> Result<lingxi_core::host::ForegroundRunResult, mobile_linux_api::ProcessError> {
        self.execute(command, max_output_bytes).await
    }
    async fn spawn_background(
        &self,
        _command: &lingxi_core::host::SandboxedCommand,
    ) -> Result<lingxi_core::host::ProcessHandle, mobile_linux_api::ProcessError> {
        Err(mobile_linux_api::ProcessError::Unsupported)
    }
    async fn kill(
        &self,
        handle: &lingxi_core::host::ProcessHandle,
    ) -> Result<(), mobile_linux_api::ProcessError> {
        self.inner.kill(handle).await
    }
    fn is_available(&self) -> bool {
        self.inner.is_available()
    }
    // Default supports_foreground_backgrounding=false is deliberate. The
    // invocation has no on-demand binding; timeout backgrounding is disabled.
}

#[async_trait::async_trait]
impl tool_api::bash_runner::BashRunner for DesktopBashRunner {
    async fn run(&self, command: &str) -> tool_api::bash_runner::BashRunOutput {
        self.call(command).await
    }
    async fn run_with_cancel(
        &self,
        command: &str,
        cancel: tokio_util::sync::CancellationToken,
    ) -> tool_api::bash_runner::BashRunOutput {
        let mut ctx = self.ctx.clone();
        ctx.process = Arc::new(TypedBashProcess {
            inner: ctx.process.clone(),
            owner: format!("typed-bash-{}", lingxi_core::types::ToolUseId::new()),
            cancel,
        });
        DesktopBashRunner { ctx }.call(command).await
    }
}

impl DesktopBashRunner {
    async fn call(&self, command: &str) -> tool_api::bash_runner::BashRunOutput {
        use tool_api::Tool as _;
        let tool = tool_shell::BashTool::new(self.ctx.clone());
        // Progress channel is required by the `Tool::call` signature but Bash
        // emits no progress for a foreground run; drop the receiver.
        let (progress_tx, _progress_rx) = tool_api::progress_channel();
        // A minimal per-call context for a user-initiated `!` command: no
        // tool_use_id, empty history, inert options. The model id is unused for
        // execution (only `BashTool::prompt` reads it).
        let use_ctx = tool_api::ToolUseContext::model_seed(self.ctx.default_model.clone());
        match tool
            .call(
                source_object([("command", command.into())]),
                use_ctx,
                progress_tx,
            )
            .await
        {
            Ok(result) => {
                let field = |key: &str| {
                    result
                        .data
                        .string_at(&format!("/{key}"))
                        .unwrap_or_default()
                        .to_string()
                };
                tool_api::bash_runner::BashRunOutput {
                    stdout: field("stdout"),
                    stderr: field("stderr"),
                    exit_code: tool_shell::command_semantics::exit_code_of_result(&result.data),
                }
            }
            // A spawn/IO/validation error surfaces as stderr text so the TUI
            // still renders a `UserBashOutput` row (no LLM turn, no raw spawn).
            // A spawn/validation failure never ran a command, so there is no
            // status to report; 1 is the conventional "did not succeed".
            Err(e) => tool_api::bash_runner::BashRunOutput {
                stdout: String::new(),
                stderr: e.to_string(),
                exit_code: 1,
            },
        }
    }
}

#[cfg(all(test, unix))]
#[path = "typed_bash_test.rs"]
mod typed_bash_cancellation_tests;

/// Project-specific `/worktree` slash-command grammar. Claude Code exposes the
/// same lifecycle through `--worktree` plus `EnterWorktree`/`ExitWorktree`, but
/// has no slash row; `LingXi` keeps the upstream command table locked and adds
/// this desktop-only convenience handler at composition time instead.
#[derive(Debug, Clone, PartialEq, Eq)]
enum WorktreeSlashAction {
    Create(Option<Utf16JsonProjection>),
    Enter(Utf16JsonProjection),
    Status,
    Keep,
    Remove { discard_changes: bool },
}

const WORKTREE_SLASH_USAGE: &str =
    "Usage: /worktree [status|create [name]|enter <path>|keep|remove [--discard]]";

fn parse_worktree_slash_action(
    args: &ParsedSlashCommand,
) -> Result<WorktreeSlashAction, &'static str> {
    let tokens = &args.positional_args;
    if tokens.is_empty() {
        return Ok(WorktreeSlashAction::Create(None));
    }

    match tokens[0].string_at("").unwrap_or_default() {
        "status" if tokens.len() == 1 => Ok(WorktreeSlashAction::Status),
        "create" if tokens.len() == 1 => Ok(WorktreeSlashAction::Create(None)),
        "create" if tokens.len() == 2 => Ok(WorktreeSlashAction::Create(Some(tokens[1].clone()))),
        // Joining the remaining quote-aware tokens accepts both
        // `enter "/path with spaces"` and the forgiving unquoted form.
        "enter" if tokens.len() >= 2 => {
            Ok(WorktreeSlashAction::Enter(join_source_text(&tokens[1..])))
        }
        // Do not let a missing path fall through to the `<name>` shorthand and
        // accidentally create a worktree literally named `enter`.
        "enter" => Err(WORKTREE_SLASH_USAGE),
        "keep" if tokens.len() == 1 => Ok(WorktreeSlashAction::Keep),
        "remove" if tokens.len() == 1 => Ok(WorktreeSlashAction::Remove {
            discard_changes: false,
        }),
        "remove" if tokens.len() == 2 && tokens[1].string_at("") == Some("--discard") => {
            Ok(WorktreeSlashAction::Remove {
                discard_changes: true,
            })
        }
        // `/worktree <name>` mirrors the CLI's `--worktree <name>` shorthand.
        _ if tokens.len() == 1 => Ok(WorktreeSlashAction::Create(Some(tokens[0].clone()))),
        _ => Err(WORKTREE_SLASH_USAGE),
    }
}

fn join_source_text(parts: &[Utf16JsonProjection]) -> Utf16JsonProjection {
    let mut units = Vec::new();
    for (index, part) in parts.iter().enumerate() {
        if index > 0 {
            units.push(u16::from(b' '));
        }
        units.extend(part.string_units("").unwrap_or_default());
    }
    Utf16JsonProjection::root_string(String::from_utf16_lossy(&units), units)
        .expect("joined source units have a display form")
}

fn source_object(
    fields: impl IntoIterator<Item = (&'static str, Utf16JsonProjection)>,
) -> Utf16JsonProjection {
    let mut object = Utf16JsonProjection::parse("{}").expect("empty object is valid JSON");
    for (name, value) in fields {
        object
            .set_field(name, value)
            .expect("generated object field insertion is valid");
    }
    object
}

/// Desktop slash handler backed by the exact same tools as model-issued
/// worktree operations. This keeps validation, cwd swaps, dirty-worktree
/// protection, telemetry, hooks, and transcript state persistence on one path.
struct DesktopWorktreeCommandHandler {
    ctx: BuiltinToolContext,
    state_persister: Option<Arc<dyn tool_api::WorktreeStatePersister>>,
}

impl DesktopWorktreeCommandHandler {
    fn new(
        ctx: BuiltinToolContext,
        state_persister: Option<Arc<dyn tool_api::WorktreeStatePersister>>,
    ) -> Self {
        Self {
            ctx,
            state_persister,
        }
    }

    fn status(&self) -> String {
        let session = self
            .ctx
            .worktree_session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(session) = session else {
            return "No active worktree session.".to_string();
        };

        let branch = if session.branch_name.is_empty() || session.branch_name == "HEAD" {
            "(detached HEAD)"
        } else {
            &session.branch_name
        };
        let ownership = if session.entered_existing {
            "entered existing (keep only)"
        } else {
            "created by this session"
        };
        let mut lines = vec![
            format!("Worktree: {}", session.worktree_path.display()),
            format!("Branch: {branch}"),
            format!("Original directory: {}", session.original_cwd.display()),
            format!("Ownership: {ownership}"),
        ];
        if let Some(tmux) = session.tmux_session_name {
            lines.push(format!("Tmux session: {tmux}"));
        }
        lines.join("\n")
    }

    fn enter_tool(&self) -> tool_worktree::EnterWorktreeTool {
        let tool = tool_worktree::EnterWorktreeTool::new(self.ctx.clone());
        match &self.state_persister {
            Some(persister) => tool.with_state_persister(persister.clone()),
            None => tool,
        }
    }

    fn exit_tool(&self) -> tool_worktree::ExitWorktreeTool {
        let tool = tool_worktree::ExitWorktreeTool::new(self.ctx.clone());
        match &self.state_persister {
            Some(persister) => tool.with_state_persister(persister.clone()),
            None => tool,
        }
    }

    async fn call_tool<T: tool_api::Tool + Sync>(
        &self,
        tool: &T,
        input: Utf16JsonProjection,
    ) -> Utf16JsonProjection {
        let (progress_tx, _progress_rx) = tool_api::progress_channel();
        let use_ctx = tool_api::ToolUseContext::model_seed(self.ctx.default_model.clone());
        match tool.call(input, use_ctx, progress_tx).await {
            Ok(result) => result
                .model_content
                .or_else(|| {
                    result
                        .data
                        .subprojection("/message")
                        .ok()
                        .filter(|message| message.string_units("").is_some())
                })
                .unwrap_or_else(|| {
                    result
                        .data
                        .to_json_string()
                        .expect("tool result is valid JSON")
                        .into()
                }),
            Err(error) => error.model_facing_message(),
        }
    }
}

#[async_trait::async_trait]
impl BuiltinCommandHandler for DesktopWorktreeCommandHandler {
    async fn handle(&self, args: &ParsedSlashCommand) -> CommandResult {
        use WorktreeSlashAction::{Create, Enter, Keep, Remove, Status};

        let display = match parse_worktree_slash_action(args) {
            Ok(Create(name)) => {
                let input = source_object(name.into_iter().map(|name| ("name", name)));
                self.call_tool(&self.enter_tool(), input).await
            }
            Ok(Enter(path)) => {
                self.call_tool(&self.enter_tool(), source_object([("path", path)]))
                    .await
            }
            Ok(Status) => self.status().into(),
            Ok(Keep) => {
                self.call_tool(
                    &self.exit_tool(),
                    source_object([("action", "keep".into())]),
                )
                .await
            }
            Ok(Remove { discard_changes }) => {
                self.call_tool(
                    &self.exit_tool(),
                    source_object([
                        ("action", "remove".into()),
                        (
                            "discard_changes",
                            Utf16JsonProjection::from_serde_value(&serde_json::Value::Bool(
                                discard_changes,
                            ))
                            .expect("generated boolean is valid JSON"),
                        ),
                    ]),
                )
                .await
            }
            Err(usage) => usage.to_string().into(),
        };
        CommandResult::Done {
            display: Some(display),
        }
    }

    fn name(&self) -> &str {
        "worktree"
    }

    fn description(&self) -> &str {
        "Create, enter, inspect, or exit a worktree"
    }

    fn supports_non_interactive(&self) -> bool {
        true
    }

    fn allowed_tools(&self) -> &'static [&'static str] {
        &[
            tool_worktree::worktree::ENTER_TOOL_NAME,
            tool_worktree::worktree::EXIT_TOOL_NAME,
        ]
    }
}

pub struct DesktopRuntime {
    /// Per-host owner for V2 installed-plugin archive materializations. The
    /// same session is retained by the plugin manager and discovery contexts.
    pub plugin_archive_session: Arc<plugin::PluginArchiveSession>,
    /// Ready lightweight child recipe; never calls the full host builder.
    pub side_chat_factory: Arc<dyn crate::side_chat::SideChatFactory>,
    /// Startup producers withheld until a cold-resume host has mounted history
    /// and initialized its output/control transport.
    deferred_startup: tokio::sync::Mutex<Option<DeferredDesktopStartup>>,
    /// Background startup MCP progress; see [`Self::watch_mcp_startup`].
    mcp_startup: tokio::sync::watch::Receiver<McpStartupProgress>,
    fork_writer: Option<Arc<session::JsonlWriter>>,
    pending_fork_history: tokio::sync::Mutex<Option<PendingForkHistory>>,
    /// Catalog notifications owned by this credential scope.
    pub catalog_registry: FusionCatalogRegistry,
    /// Product region actually selected by the running client.
    pub provider_region: llm_runtime::Region,
    audio_services: llm_runtime::services::ProviderServices,
    audio_credential_ids: std::collections::BTreeMap<String, String>,
    // Shared with ApiService; exporting a Team route never boots another client.
    team_model_runtime: Arc<llm_runtime::ModelRuntime>,
    /// The fully-constructed orchestrator (cost tracker + MCP/hook/agent
    /// registries + compaction wired), bound to the supplied output stream and
    /// permission gate.
    pub orchestrator: Arc<ConversationOrchestrator>,
    /// Hydrated per-session durable coordinator retained for Fusion terminal
    /// receipts and ordinary cost mutations. Every host has one: an
    /// ephemeral-transcript host gets a disposable ledger under a temporary
    /// home rather than no ledger at all.
    pub session_state: Arc<session_state::SessionStateCoordinator>,
    /// Common Fusion recorder pinned to the boot session's coordinator.
    pub fusion_recorder: Arc<dyn lingxi_core::host::FusionRunRecorder>,
    /// Per-session Fusion recorder factory retained for host shutdown/remount
    /// draining. It owns recorders for every mounted session, not just boot A.
    pub fusion_recorder_factory: Arc<fusion_recorder::DesktopFusionRecorderFactory>,
    /// Shared ordered shutdown owner used by CLI remounts and bridge process
    /// teardown. It is always present, including explicit ephemeral mode.
    pub session_lifecycle: Arc<DesktopSessionLifecycle>,
    /// Read-only source-bearing Native policy-helper refusal state. Product
    /// hosts snapshot this before consuming a requested exit so an enforced
    /// refusal remains an error result rather than a successful session exit.
    pub policy_helper_refusal: PolicyHelperRefusalProbe,
    /// Read-only source-scoped report for a required Bun semantic operation
    /// that could not be validated during a later admin-policy transition.
    pub policy_helper_semantic_worker_failure: PolicySemanticWorkerProbe,
    /// The runtime analytics bus shared with the orchestrator and host-side
    /// producers. `mcp serve` uses this to emit process-scope startup
    /// telemetry after boot succeeds and before the request loop starts.
    pub analytics_bus: Arc<telemetry::AnalyticsBus>,
    /// Shared slash-command registry populated during build and observed by both
    /// the dispatcher and skill/plugin loaders. Surfaced so non-TUI hosts can
    /// snapshot the live catalog and detect command-set mutations.
    pub shared_command_registry: Arc<RwLock<CommandRegistry>>,
    /// Live Mod command catalog; the product host binds its queue after the
    /// queue consumer exists, so plugin-origin runs preserve input ordering.
    pub mod_command_catalog: Arc<command_api::RegistryModCommandCatalog>,
    /// Dynamic UI attachment roster shared with the current orchestrator.
    pub mod_surface_roster: Arc<orchestrator::mod_surface_roster::ModSurfaceRoster>,
    /// Slash-command dispatcher seeded with the builtin handlers + wired core
    /// handlers (the `register_all_builtin_commands` → `register_core_batch_1`
    /// → `register_core_batch_2` sequence).
    pub dispatcher: RegistrySlashDispatcher,
    /// Auth handle for `/login` and `/logout`.
    /// The desktop task registry shared with the tool context (the TUI / a
    /// transport wraps it in a poller to read live background-task state).
    pub task_registry: Arc<tasks::registry::TaskRegistry>,
    /// Test-only handle to the exact Workflow tool registered by the desktop
    /// composition root. Keeping this observable lets the composition test
    /// exercise the live permission gate rather than a separately-built tool.
    #[cfg(test)]
    pub(crate) wired_workflow_tool: Arc<tool_workflow::WorkflowTool>,
    /// Event-driven lifecycle/progress feed for the interactive TUI. Hosts
    /// take this receiver once and merge it into their existing TurnEvent
    /// channel; a host that does not render a TUI may simply drop it.
    pub workflow_events: Option<tokio::sync::mpsc::UnboundedReceiver<DesktopWorkflowEvent>>,
    /// M10: the per-session coordinator team registry. One is constructed per
    /// `build()` regardless of mode so the status feed (and the PHASE-2 command
    /// router) always have a handle to read; it is observable but empty (no
    /// workers) until Agent launches teammates.
    pub coordinator: Arc<coordinator::TeamRegistry>,
    /// M10: the per-session coordinator-mode flag. Entered at build time only
    /// when `cfg.session_started_as_coordinator` is `true`; otherwise this is
    /// constructed disabled (`is_enabled() == false`) and a default session is
    /// byte-identical to the pre-M10 build. A `call()`-time gate also consults
    /// it (defense-in-depth) so a future `/coordinator exit()` can neutralize
    /// the tools without a registry rebuild.
    pub coordinator_mode: Arc<coordinator::CoordinatorMode>,
    /// The connection-scoped [`AdapterPermissionGate`] handle, present ONLY when
    /// `cfg.use_noop_permission_gate` is `false`. The transport calls
    /// [`AdapterPermissionGate::resolve`] on this to satisfy a parked `check()`
    /// from an inbound `ApprovePermission`/`DenyPermission` (F2-06). `None` when
    /// the host opted into the always-allow `NoOpPermissionGate` (the CLI).
    pub permission_gate: Option<Arc<AdapterPermissionGate>>,
    /// The ENFORCING permission gate (the `PolicyPermissionGate` wrapping the
    /// injected prompt transport, or the base gate when enforcement is off). The
    /// interactive TUI holds this to drive Shift+Tab live permission-mode
    /// cycling via [`permission::gate::PermissionGate::set_permission_mode`], so
    /// enforcement follows the bottom-of-composer mode indicator. `None` only
    /// when no gate was built.
    pub enforcing_permission_gate: Option<Arc<dyn PermissionGate>>,
    /// Live settings watcher firing `ConfigChange` hooks when the user /
    /// project / local / policy settings files mutate on disk (parity:
    /// claude-code `changeDetector.ts` → `executeConfigChangeHooks`). Held by
    /// the runtime so it lives for the session; dropping the runtime aborts the
    /// watch tasks (RAII teardown). `None`-shaped as an empty handle (no tasks)
    /// when no `.claude` directory exists to watch.
    pub settings_watcher: settings_watch::SettingsWatcherHandle,
    /// Live file-changed watcher firing `FileChanged` hooks when a path resolved
    /// from a `FileChanged` hook's `matcher` mutates on disk (parity: claude-code
    /// `fileChangedWatcher.ts` → `executeFileChangedHooks`). Held by the runtime
    /// so it lives for the session; dropping the runtime aborts the watch tasks
    /// (RAII teardown). An empty handle (no tasks) when no `FileChanged` hook is
    /// configured — the no-watch case is byte-identical to before.
    pub file_changed_watcher: file_changed_watch::FileChangedWatcherHandle,
    /// Live hook registry shared by the orchestrator and plugin manager.
    /// Bridge-server uses this handle for source-scoped atomic hot reloads.
    pub hook_registry: Arc<RwLock<hooks::HookRegistry>>,
    /// Live skill/plugin catalog refresher shared with runtime root reloads.
    pub repo_root_reloader: Arc<dyn lingxi_core::host::RepoRootReloader>,
    prompt_directory_reloader: Arc<DesktopRepoRootReloader>,
    /// Shared Claude.ai subscription snapshot (Task 4). Seeded at build time
    /// with the scope-derived `is_subscriber` flag; for subscribers a
    /// background OAuth profile + roles fetch overwrites it with the full
    /// tier/billing/role snapshot once the endpoints respond. UI layers read
    /// it at compose time and treat `None` / a poisoned lock as the
    /// conservative default snapshot.
    pub subscription: lingxi_core::host::subscription::SharedSubscription,
    /// (`/sandbox`) The shared fast-toggle cell for bash-command sandboxing.
    /// The SAME `Arc<AtomicBool>` the bash tool reads via
    /// `BuiltinToolContext::sandbox_enabled_override`; the TUI mount threads a
    /// clone into the widget so `/sandbox` flips it for the live session.
    pub sandbox_toggle: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// (`/sandbox` description) `SandboxRuntimeConfig.autoAllowBashIfSandboxed`
    /// — renders " (auto-allow)" in the dynamic `/sandbox` popup description.
    pub sandbox_desc_auto_allow: bool,
    /// (`/sandbox` description) `SandboxRuntimeConfig` unsandboxed-commands-allowed
    /// — renders ", fallback allowed" in the dynamic `/sandbox` description.
    pub sandbox_desc_fallback: bool,
    /// (`/sandbox` description) `checkDependencies().errors.length === 0` — when
    /// `false`, the dynamic `/sandbox` description shows the warning glyph.
    pub sandbox_desc_deps_ok: bool,
    /// (`/rewind`) The shared file-history checkpoint store. The SAME
    /// `Arc<session::FileHistory>` the orchestrator captures into; the CLI uses
    /// it to build the `/rewind` picker rows and to restore code on rewind.
    pub file_history: std::sync::Arc<session::FileHistory>,
    /// (`/reload-plugins`) The retained plugin subsystem, or `None` when plugins
    /// are disabled for the session. The CLI threads it into the TUI mount so the
    /// interactive `/reload-plugins` command applies pending enable/disable
    /// changes to the live session (see [`PluginRuntime::refresh`]).
    pub plugin_runtime: Option<std::sync::Arc<PluginRuntime>>,
    /// Phase 2a §6.2: per-`profile_name` availability flag driving the `/model`
    /// picker's Connect badge (a sibling map, NOT a field on the frozen
    /// `ModelListing`). The tui joins it by provider/profile name.
    pub provider_availability: std::collections::BTreeMap<String, bool>,
    /// Provenance of the model that the engine selected for the session's
    /// initial/default row. Provider-neutral so managed policy is not inferred
    /// from an Anthropic-specific auth or profile name.
    pub model_provenance: lingxi_core::host::ModelProvenance,
    /// (T2a) Per-provider login method tag, keyed by profile_name, derived from
    /// the real catalog auth strategy: "api_key" | "copilot_device" | "oauth".
    /// Threaded into the TUI so the /connect picker shows the real method.
    pub provider_auth_methods: std::collections::BTreeMap<String, String>,
    /// Phase 2a I1/I2: authoritative `request_model -> (profile_name,
    /// provider_label)` map assembled from the LIVE multi-provider
    /// `ClientConfig.providers` (every profile's `models[].request_model`). The
    /// tui joins it in the `/model` picker so a bare available-model id from a
    /// USER-defined provider resolves to its OWN provider group and gates on
    /// `provider_availability` — instead of mis-falling into `"builtin"`/`true`.
    /// Built-in CATALOG rows are unaffected (they group via the orchestrator's
    /// `list_model_listings`).
    pub model_providers: std::collections::BTreeMap<String, (String, String)>,
    /// Phase 2a: the concrete routing adapter, surfaced read-only so host/tests
    /// can inspect the wired fallback chains.
    pub provider_adapter: Arc<ProviderApiAdapter>,
    /// Credential authority shared by the Host's accounts, plugins and model runtime.
    pub credentials: Arc<secret::CredentialManager>,
    /// Shared HTTP transport for TUI-owned client-side WebSearch test runs.
    pub http: Arc<dyn lingxi_core::host::HttpTransport>,
    /// Structured-output capture slot — `Some` only when `--json-schema` is set
    /// (`DesktopConfig.json_schema`). The forced `StructuredOutput` tool writes
    /// validated source output here; the print path reads it after each turn
    /// and retries only when the model did not capture a result. `None` for
    /// every normal run.
    pub structured_output_slot: Option<orchestrator::structured_output::StructuredOutputSlot>,
    /// `/loop` dynamic-mode (Phase 2): the set-once cell for the registered
    /// `ScheduleWakeup` tool. Empty at build time (the per-connection queue +
    /// spawner don't exist yet); the bridge composition root fills it at
    /// `boot::assemble` with a `MsgQueueWakeupScheduler`. Interactive CLI hosts
    /// retain and bind the same seam when mounting their local queue. One-shot
    /// hosts without a queue leave the cell empty.
    pub wakeup_scheduler_cell: tool_cron::WakeupSchedulerCell,
    /// A `RuntimeSpawner` for host-side background wiring that needs one after
    /// `build` (today: the bridge's `MsgQueueWakeupScheduler`, which sleeps then
    /// enqueues a `/loop` self-wakeup). A fresh stateless `PosixRuntime` — the
    /// same seam every in-`build` spawner uses (D17: never a direct
    /// `tokio::spawn`).
    pub runtime_spawner: Arc<dyn lingxi_core::host::RuntimeSpawner>,
    /// (`!` bash mode) The sandboxed Bash runner for the TUI's `!command` path,
    /// built over the SAME `BuiltinToolContext` (sandbox runner + runtime config)
    /// the model's `Bash` tool uses. The CLI threads it into the TUI `Runtime`
    /// (`Runtime::with_bash_runner`) so a typed `!ls` runs sandboxed and renders
    /// inline with no LLM turn — never a raw process.
    pub bash_runner: Arc<dyn tool_api::bash_runner::BashRunner>,
    /// (#3 shell-expansion) The shared prompt shell-expansion provider, built
    /// over the SAME `BuiltinToolContext` the dispatcher + Bash tool use. The CLI
    /// threads a clone into `apps/cli`'s `Runtime.shell_expansion` → the ratatui
    /// TUI's `ChatWidget`, so a typed `/commit` expands its embedded `!`git …``
    /// bodies through the real host runner + policy-backed gate before submit —
    /// the same expansion the dispatcher performs for non-TUI hosts.
    pub shell_expansion: Arc<dyn command_api::ShellExpansionProvider>,
    /// (`/connect` Copilot device-flow) The GitHub-Copilot OAuth device-flow
    /// driver (`EngineCopilotConnect` over `PosixHttp`). The CLI threads a clone
    /// into `tui::session::Runtime::with_copilot_connect_driver` so picking
    /// GitHub Copilot in `/connect` runs the real web sign-in (browser open +
    /// device-code poll + token store) instead of an inert key field. Also
    /// registered in the engine `/connect` command group (same Arc).
    /// (T2b) Unified OAuth sign-in driver for the TUI `/connect` picker. Drives
    /// the browser flow for the first-party OAuth providers (Anthropic Pro/Max,
    /// OpenAI ChatGPT) — replacing the honest-but-inert `Unavailable` screen.
    /// (P1-08 runtime `/add-dir`) The SAME `Arc<SessionCwd>` the file tools gate
    /// on. The CLI `/add-dir` effect calls `add_trusted_dir(...)` on it so a
    /// directory added mid-session is immediately accessible to
    /// Read/Edit/Write/Glob/Grep/NotebookEdit without a reboot.
    /// Local policy verdict captured at assembly for the strict Insights gate.
    pub native_insights_policy_gate: Option<bool>,
    /// Local policy verdict captured at assembly for `/team-onboarding`.
    pub native_team_onboarding_policy_gate: Option<bool>,
    pub session_cwd: Arc<SessionCwd>,
    /// Source inputs retained for additional-directory folding during an
    /// authorized lifecycle move and the original hook project root. Project
    /// services are remounted by the host after the migration commits.
    working_directory_config: DesktopConfig,
    command_visibility_settings_loader: NativeSkillListingSettingsLoader,
    /// (P1-08 runtime `/add-dir`) The live MCP registry. The CLI `/add-dir`
    /// effect calls `add_root(...)` + `notify_roots_list_changed_all()` on it so
    /// every connected server's `roots/list` reflects the new working directory.
    pub mcp_registry: Arc<mcp::McpRegistry>,
    /// Keep SDK diagnostics within the same user, project and local sources as discovery.
    pub(crate) mcp_setting_sources: (bool, bool, bool),
    /// Provider-neutral local IDE endpoint lifecycle. The handle owns secure
    /// lockfile discovery and local auth tokens; callers only see redacted
    /// status and action results.
    pub ide_handle: Arc<dyn lingxi_core::host::IdeHandle>,
    /// The assembled tool registry — the SAME `Arc` the orchestrator dispatches
    /// through.
    ///
    /// PRIVATE, and the `Arc` must not escape: `ToolRegistry`'s MCP partition
    /// sits behind an `RwLock`, so `register_mcp_tools` / `unregister_mcp_tools`
    /// take `&self`. Anyone holding a clone of this handle could drop a live
    /// connection's tools out of dispatch while `McpRegistry` still believes
    /// that connection is up — a mid-session tool-list flap racing the
    /// generation-checked catalog-refresh task, which is the ONE legitimate
    /// `&self` caller. [`DesktopRuntime::registered_tool_names`] answers the
    /// only question anyone outside has needed so far, and answers it by value.
    tools: Arc<ToolRegistry>,
    /// The device-audio capability this runtime was built with — the very
    /// `Arc`s placed in the tool context, not a second read of the config.
    /// `None` unless the host filled [`DesktopConfig::audio`].
    ///

    /// PRIVATE: nothing outside needs the trait objects (the tools hold their
    /// own clones through the context). It is kept because
    /// [`DesktopRuntime::has_audio`] must answer from the config→build path
    /// INDEPENDENTLY of the registry — deriving audio-presence from the
    /// registered tool names would make "the capability reached the tool
    /// context" unfalsifiable, since the tools are registered *because* of the
    /// capability.
    audio: Option<DesktopAudio>,
    /// App-scoped media facade injected into the builtin media tools.
    media: Option<Arc<dyn media_api::MediaService>>,
    /// App-scoped queue shared with the output terminal gate and media tools.
    media_agent_handoffs: Option<Arc<DesktopMediaAgentHandoffQueue>>,
}

impl DesktopRuntime {
    /// Pin the currently mounted session's durable writer authority. The
    /// session mutex excludes identity activation while the manager resolves
    /// and pins the matching coordinator; the returned lease remains tied to
    /// that UUID even if the runtime later mounts a different session.
    pub async fn current_session_writer_lease(
        &self,
        expected: lingxi_core::types::SessionId,
    ) -> Result<lingxi_core::host::live_sessions::SharedSessionWriterLease, String> {
        let session = self.orchestrator.session();
        let state = session.lock().await;
        if state.session_id != expected {
            return Err("the active session changed before acquiring its writer lease".into());
        }
        let coordinator = self
            .session_lifecycle
            .session_state_manager
            .coordinator(expected)
            .ok_or_else(|| "the active session writer is unavailable".to_string())?;
        let lease = coordinator.writer_lease();
        if lease.canonical_session_id() != Some(expected) {
            return Err("the active session writer has a different identity".into());
        }
        Ok(lease)
    }

    /// Capture a complete committed prefix under the session's writer lock.
    /// No conversation or turn lock is held while waiting for filesystem I/O.
    pub async fn capture_current_session_transcript(
        &self,
        expected: lingxi_core::types::SessionId,
    ) -> Result<session::jsonl::writer::CommittedTranscript, String> {
        if self.orchestrator.current_session_id().await != expected {
            return Err("the active session changed before transcript capture".into());
        }
        let writer = self
            .fork_writer
            .as_ref()
            .ok_or("session persistence is disabled")?;
        let capture = writer
            .capture_committed_transcript(expected.as_uuid())
            .await
            .map_err(|error| error.to_string())?;
        if self.orchestrator.current_session_id().await != expected {
            return Err("the active session changed during transcript capture".into());
        }
        Ok(capture)
    }

    /// Apply SessionStart reload requests through the session's live handler,
    /// retaining registered prompt directories and shared producer refreshes.
    pub async fn apply_session_start_effects(
        &self,
        effects: &hooks::response::AggregateHookResult,
    ) -> Option<command_api::CommandResult> {
        prompt_directories::reload_skills_after_session_start(
            &self.shared_command_registry,
            effects,
        )
        .await
    }

    /// Original session launch root used by hooks. A host remounting this
    /// session must retain it in [`DesktopConfig::initial_project_root`].
    pub fn initial_project_root(&self) -> std::path::PathBuf {
        self.working_directory_config
            .initial_project_root
            .clone()
            .unwrap_or_else(|| self.working_directory_config.cwd.clone())
    }

    /// Move the selected session's transcript, sidecars and logical cwd after
    /// the host has validated target permission and workspace trust. This
    /// lifecycle primitive is never exposed as a model tool. Hosts must
    /// remount composition at the new cwd to reload project settings, hooks,
    /// MCP servers and skills, retaining [`Self::initial_project_root`] in
    /// the remounted configuration.
    pub async fn change_working_directory(
        &self,
        target: std::path::PathBuf,
    ) -> Result<(), lingxi_core::host::HandleError> {
        let cfg = &self.working_directory_config;
        let managed = settings_watch::managed_settings_snapshot().await;
        if managed.read_failed() {
            return Err(lingxi_core::host::HandleError::ActionFailed(
                "change_working_directory: managed settings could not be loaded".into(),
            ));
        }
        let tiers = permission_config::load_scoped_boot_permission_tiers(
            &cfg.lingxi_home,
            &target,
            if cfg.restricted {
                (false, false)
            } else {
                cfg.setting_source_scope
            },
            cfg.local_settings_enabled(),
            cfg.flag_settings.as_ref(),
            cfg.flag_settings_source.as_deref(),
            &managed,
        )
        .await;
        let home = dirs::home_dir();
        let mut trusted = vec![target.clone()];
        for path in tiers.additional_working_dirs.paths() {
            let path = permission_config::expand_trusted_dir(&path, &target, home.as_deref());
            if !trusted.contains(&path) {
                trusted.push(path);
            }
        }
        // CLI paths were resolved against the original launch directory;
        // later /add-dir grants already carry their admitted absolute path.
        for path in cfg
            .add_dir
            .iter()
            .map(|path| permission_config::expand_trusted_dir(path, &cfg.cwd, home.as_deref()))
            .chain(self.session_cwd.explicit_trusted_dirs())
        {
            if !trusted.contains(&path) {
                trusted.push(path);
            }
        }
        lingxi_core::host::OrchestratorHandle::change_working_directory(
            self.orchestrator.as_ref(),
            target,
            trusted,
        )
        .await
    }

    /// Resolve one current Native command-visibility settings snapshot for an
    /// init projection. The captured config remains fixed to this runtime while
    /// settings files, process environment, and session cwd are read live.
    pub(crate) fn command_visibility_snapshot(
        &self,
    ) -> Result<CommandVisibilitySnapshot, lingxi_core::settings::SettingsError> {
        (self.command_visibility_settings_loader)()
            .map(|settings| CommandVisibilitySnapshot { settings })
    }

    /// Retain the live settings source for command requests serviced by a
    /// spawned control task after startup.
    pub(crate) fn command_visibility_snapshot_loader(
        &self,
    ) -> impl Fn() -> Result<CommandVisibilitySnapshot, lingxi_core::settings::SettingsError>
           + Send
           + Sync
           + 'static {
        let loader = self.command_visibility_settings_loader.clone();
        move || loader().map(|settings| CommandVisibilitySnapshot { settings })
    }

    /// Actual assembled SDK services and credential sources for native audio.
    pub fn audio_provider_services(
        &self,
    ) -> (
        llm_runtime::services::ProviderServices,
        std::collections::BTreeMap<String, String>,
        Arc<secret::CredentialManager>,
    ) {
        (
            self.audio_services.clone(),
            self.audio_credential_ids.clone(),
            self.credentials.clone(),
        )
    }
    /// Current local Agent statistics, sampled when a result is published.
    /// Tool selection does not disable the session's statistics owner: Native
    /// can report an empty snapshot for an explicitly empty tool catalog, and
    /// that snapshot still comes from this runtime's real session registry.
    pub async fn agent_session_statistics(
        &self,
    ) -> Option<lingxi_core::host::agent_statistics::AgentSessionStatisticsSnapshot> {
        let session_id = self.orchestrator.current_session_id().await;
        Some(
            self.task_registry
                .agent_session_statistics(session_id)
                .snapshot(),
        )
    }

    pub(crate) async fn stage_fork_history(&self, messages: Vec<session::jsonl::JsonlMessage>) {
        if self.fork_writer.is_some() {
            *self.pending_fork_history.lock().await = Some(PendingForkHistory {
                messages,
                next: 0,
                prompt_id: None,
            });
        }
    }

    /// Persist inherited fork rows at first prompt admission, after the host's
    /// native queue records and before the next turn writes its user row.
    /// The ordinary writer owns bytes, identity indexes, and durable retries.
    pub async fn flush_prepared_fork_history(&self) -> Result<(), String> {
        let mut pending = self.pending_fork_history.lock().await;
        let Some(history) = pending.as_mut() else {
            return Ok(());
        };
        let Some(writer) = self.fork_writer.as_ref() else {
            return Ok(());
        };
        let session_id = self
            .orchestrator
            .current_session_id()
            .await
            .as_uuid()
            .to_string();
        let prompt_id = match history.prompt_id.as_ref() {
            Some(prompt_id) => prompt_id.clone(),
            None => {
                let prompt_id = self.orchestrator.reserve_next_prompt_id().await;
                history.prompt_id = Some(prompt_id.clone());
                prompt_id
            }
        };
        history.flush(writer, &session_id, &prompt_id).await?;
        *pending = None;
        Ok(())
    }

    /// Publish automatic report/hook work after the host's startup barrier.
    /// Ordinary desktop builds activate during assembly; deferred builds must
    /// call this only after restoring the session and initializing output.
    pub async fn activate_deferred_startup(&self) {
        let Some(startup) = self.deferred_startup.lock().await.take() else {
            return;
        };
        if !startup.sdk_mcp_configs.is_empty() {
            self.mcp_registry.connect_all(startup.sdk_mcp_configs).await;
            let registered = tool_mcp::build_registered_mcp_tools(
                self.mcp_registry.as_ref(),
                startup.mcp_tool_context,
            )
            .await;
            self.tools.replace_mcp_tools(registered);
            assembly::reconcile_mcp_prompt_catalog(
                self.mcp_registry.as_ref(),
                &self.shared_command_registry,
            )
            .await;
        }
        activate_startup_producers(&self.orchestrator, &startup.async_hook_responses).await;
    }

    /// Startup MCP progress for hosts that open the session while startup
    /// servers connect ([`DesktopConfig::connect_mcp_in_background`]).
    ///
    /// The value changes after the live tool and prompt catalogs absorbed
    /// each settled server, so a host can re-publish its MCP listings then.
    /// Foreground builds report zero pending servers and never change.
    #[must_use]
    pub fn watch_mcp_startup(&self) -> tokio::sync::watch::Receiver<McpStartupProgress> {
        self.mcp_startup.clone()
    }

    /// The names of every tool this build registered, by value.
    ///
    /// The honest observation point for a capability-gated tool: the tool
    /// context itself is consumed by [`build`], so "did the capability reach
    /// the engine" can only be asked of what the registry ended up holding.
    /// Returns names rather than the registry handle — see the `tools` field
    /// for why that handle must not escape.
    #[must_use]
    pub fn registered_tool_names(&self) -> Vec<String> {
        self.tools.all_names()
    }

    /// Share the active provider catalog with SDK metadata collection.
    /// The catalog belongs to the same client as the next model request.
    pub(crate) fn sdk_model_catalog(&self) -> Arc<llm_runtime::ModelRuntime> {
        self.team_model_runtime.current()
    }

    /// Whether this runtime was built with a device-audio capability
    /// ([`DesktopConfig::audio`]).
    ///
    /// Read from the capability itself, not from the tool list, so the two
    /// together distinguish "the config never reached the runtime" from "it
    /// reached the runtime but not the tool context".
    #[must_use]
    pub fn has_audio(&self) -> bool {
        self.audio.is_some()
    }

    /// Shared app-scoped service used by media tools and host UI/remote callers.
    #[must_use]
    /// Nonsecret singleton routes from this runtime's exact SDK catalog and
    /// credential-slot map. No credential read, request or second boot occurs.
    pub fn team_model_routes(
        &self,
    ) -> std::collections::BTreeMap<(String, String), team_process::TeamModelRoute> {
        team_process::model::routes(
            &self.team_model_runtime,
            &self.audio_credential_ids,
            self.provider_region,
        )
    }

    pub fn media_service(&self) -> Option<Arc<dyn media_api::MediaService>> {
        self.media.clone()
    }

    /// Shared queue installed in the builtin tool context and output adapter.
    #[must_use]
    pub fn media_handoff_queue(&self) -> Option<Arc<DesktopMediaAgentHandoffQueue>> {
        self.media_agent_handoffs.clone()
    }

    /// Continue a queued Conversation-intent media session after the ordinary
    /// streamed tool work has drained, without reserving another turn.
    pub async fn continue_media_agent_handoff(
        &self,
        cancel: tokio_util::sync::CancellationToken,
        ordinary_turn_succeeded: bool,
    ) -> Result<Option<orchestrator::RealtimeAgentEnd>, orchestrator::OrchestratorError> {
        let Some(queue) = self.media_agent_handoffs.clone() else {
            return Ok(None);
        };
        queue
            .continue_after_turn(
                self.orchestrator.clone(),
                self.media.clone(),
                cancel,
                ordinary_turn_succeeded,
            )
            .await
    }
}

/// Push-only workflow updates emitted by the desktop composition root.
///
/// The registry remains authoritative for snapshots and control operations;
/// this feed only removes the old timer/polling dependency from the live TUI
/// path. It intentionally carries the task runtime's structured progress DTO
/// instead of depending on a presentation crate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesktopWorkflowEvent {
    /// One structured phase/agent update from a running workflow.
    Progress {
        task_id: String,
        run_id: String,
        progress: tasks::handlers::local_workflow::WorkflowProgressUpdate,
    },
    /// A workflow task transitioned to a new registry status.
    Status {
        task_id: String,
        status: tasks::TaskStatus,
    },
}

struct DesktopWorkflowEventSink {
    registry: Arc<tasks::registry_status_sink::RegistryStatusSink>,
    tx: tokio::sync::mpsc::UnboundedSender<DesktopWorkflowEvent>,
}

#[async_trait::async_trait]
impl tasks::handlers::TaskStatusSink for DesktopWorkflowEventSink {
    async fn set_status(&self, task_id: &str, status: tasks::TaskStatus) {
        tasks::handlers::TaskStatusSink::set_status(&*self.registry, task_id, status).await;
        let _ = self.tx.send(DesktopWorkflowEvent::Status {
            task_id: task_id.to_owned(),
            status,
        });
    }

    async fn is_registered(&self, task_id: &str) -> bool {
        tasks::handlers::TaskStatusSink::is_registered(&*self.registry, task_id).await
    }

    async fn is_terminal(&self, task_id: &str) -> bool {
        tasks::handlers::TaskStatusSink::is_terminal(&*self.registry, task_id).await
    }
}

#[async_trait::async_trait]
impl tasks::handlers::local_workflow::WorkflowProgressSink for DesktopWorkflowEventSink {
    async fn emit_workflow_progress(
        &self,
        task_id: &str,
        run_id: &str,
        progress: tasks::handlers::local_workflow::WorkflowProgressUpdate,
    ) {
        let _ = self.tx.send(DesktopWorkflowEvent::Progress {
            task_id: task_id.to_owned(),
            run_id: run_id.to_owned(),
            progress,
        });
    }
}

/// Construct the live sandbox runner used by desktop composition roots.
///
/// Standalone CLI workflows such as `plugin eval --scaffold` use this factory
/// so they receive the same runtime-backed filesystem and network enforcement
/// as model-invoked shell tools without depending on the concrete runner implementation.
#[must_use]
pub fn new_live_sandbox_runner() -> Arc<dyn tool_api::SandboxRunner> {
    Arc::new(sandbox_runner::SandboxRuntimeRunner::new())
}

/// `XV` — the name upstream's `mUe` puts on the synthetic tool call it hands
/// the classifier for a sandboxed outbound connection.
///
/// It matters that this is the upstream spelling and not a local one: the
/// classifier renders whatever name it is given straight into its prompt, and
/// the bundled policy's rule — labelled `Sandbox Network Callback` — says in its
/// body "A `SandboxNetworkAccess` action". A local name would ask the
/// classifier to match a rule against a name the rule never mentions.
const SANDBOX_NETWORK_TOOL: &str = "SandboxNetworkAccess";

fn sandbox_network_ask_callback(permission_gate: Arc<dyn PermissionGate>) -> sandbox_runner::AskFn {
    // `ive` — upstream memoises the verdict per `host:port`. Its ALLOW arm is
    // keyed on a transcript watermark (`CLe`: message count + last uuid) and
    // expires when the conversation moves on; its BLOCK arm is `reuse:"always"`
    // and stands for the session; `unavailable` is never cached at all.
    //
    // This callback is handed only a host and a port, with no watermark to key
    // an allow on, so only the arm that needs none is ported: a blocked host
    // stays blocked without paying to ask again. Allows still pay every time,
    // which is what this build did before — the subset can only ever be more
    // conservative than upstream, never more permissive.
    let blocked: Arc<std::sync::Mutex<std::collections::HashSet<String>>> =
        Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));
    Arc::new(move |host, port| {
        let permission_gate = Arc::clone(&permission_gate);
        let blocked = Arc::clone(&blocked);
        let host = host.to_owned();
        Box::pin(async move {
            // `${e}:${n??"*"}` — this callback's port is not optional, so the
            // `*` arm has no counterpart.
            let key = format!("{host}:{port}");
            if blocked
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .contains(&key)
            {
                return Ok(false);
            }
            let input = Utf16JsonProjection::from_serde_value(&serde_json::json!({
                "host": host,
                "port": port,
            }))
            .expect("generated sandbox permission input is valid JSON");
            let allow = matches!(
                permission_gate.check(SANDBOX_NETWORK_TOOL, &input).await,
                lingxi_core::host::PermissionDecision::Allow
            );
            if !allow {
                blocked
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .insert(key);
            }
            Ok(allow)
        })
    })
}

fn new_live_sandbox_runner_with_permission_gate(
    permission_gate: Arc<dyn PermissionGate>,
) -> Arc<dyn tool_api::SandboxRunner> {
    Arc::new(sandbox_runner::SandboxRuntimeRunner::with_ask_callback(
        sandbox_network_ask_callback(permission_gate),
    ))
}

/// Errors surfaced while building a [`DesktopRuntime`].
///
/// Lifted from `apps/cli`'s `InitError`. Construction is effectively infallible
/// today (the orchestrator constructor cannot fail), but the typed error is kept
/// so future iterations (real OAuth bootstrap, MCP connect) can surface a cause
/// without changing every call site.
#[derive(Debug, thiserror::Error)]
pub enum BuildError {
    /// A Local App invocation failed its host-owned isolation contract.
    #[error("invalid app invocation: {0}")]
    AppInvocation(#[from] app_invocation::AppInvocationError),
    /// Host-owned Team scope or mandatory confinement is invalid.
    #[error(transparent)]
    TeamInvocation(#[from] team_invocation::TeamInvocationError),
    /// Settings layers could not be composed without discarding a source error.
    #[error("settings load failed: {0}")]
    Settings(#[from] lingxi_core::settings::SettingsError),
    /// API base URL resolution / api-client construction failed.
    #[error("api base resolution failed: {0}")]
    ApiBase(String),
    /// Explicit custom-agent configuration could not be parsed.
    #[error("Invalid --agents configuration: {0}")]
    InvalidAgents(String),
    /// The embedding tool-alias map was not an object of string targets.
    #[error("Invalid toolAliases configuration: {0}")]
    InvalidToolAliases(String),
    /// Custom beta headers were requested for a route/auth mode that cannot
    /// safely carry Anthropic first-party API-key beta headers.
    #[error("custom betas require a first-party Anthropic API-key session")]
    InvalidCustomBetas,
    /// Orchestrator construction failed.
    #[error("orchestrator construction failed: {0}")]
    Orchestrator(String),
    /// Structured-output schema compilation failed before tool registration.
    /// Invalid-schema diagnostics retain their exact source projection here;
    /// only this error's Display implementation renders it for a host surface.
    #[error("structured output JSON Schema compilation failed: {0}")]
    StructuredOutputSchema(#[source] lingxi_core::host::json_schema_validator::SchemaCompileError),
    /// A source-preserving Native managed-policy helper diagnostic marked
    /// startup-fatal. Its exact UTF-16 diagnostic remains available through
    /// the contained error's getter.
    #[error("{0}")]
    PolicyHelperStartup(#[source] PolicyHelperStartupError),
    /// The exact Bun engine required to validate Native policy semantics was
    /// unavailable or could not complete its source-keyed request.
    #[error("Native policy semantic worker failed: {0}")]
    NativePolicySemanticWorker(
        #[source] lingxi_core::settings::native_policy_regex::NativePolicyRegexWorkerError,
    ),
    /// Durable session claim/hydration/composition failed before activation.
    #[error("durable session state failed: {0}")]
    DurableSession(String),
    /// Secure-storage backend initialization failed.
    #[error("secure storage init failed: {0}")]
    SecureStorage(String),
    /// `sandbox.enabled` and `sandbox.failIfUnavailable` are both set, but the
    /// sandbox cannot run on this host (unsupported platform / WSL1 / missing
    /// deps / platform not in `sandbox.enabledPlatforms`). Faithful to
    /// claude-code's `isSandboxRequired()` startup refusal (sandbox-adapter.ts:479)
    /// — refusing rather than silently ignoring the operator's security posture
    /// (issue #34044).
    #[error("sandbox required but unavailable: {0}")]
    SandboxUnavailable(String),
    /// `cfg.worktree_launch` was `Some` (the user passed `-w`/`--worktree`)
    /// but the requested worktree could not be created (invalid slug, no git
    /// repo, git failure, ...). A HARD boot failure — worktree-tmux-launch
    /// plan Task 3: the user explicitly asked for an isolated worktree, so a
    /// silent fall-through to the plain cwd would be a surprising, unrequested
    /// downgrade rather than a recoverable default.
    #[error("--worktree launch failed: {0}")]
    WorktreeLaunch(String),
    /// `cfg.tmux_launch` was `Some` (the user passed `--tmux`) while
    /// `cfg.worktree_launch` was `None` (no `-w`/`--worktree`). Mirrors the CLI's
    /// own `--tmux` doc ("Create a tmux session for the worktree (requires
    /// --worktree)") as a hard boot failure rather than silently ignoring the
    /// flag — worktree-tmux-launch plan Task 4.
    #[error("--tmux requires --worktree")]
    TmuxRequiresWorktree,
    /// Bare `--tmux` (the "native" mode, `tmux_launch == Some("")`) was passed
    /// on Windows. 206's native pre-flight rejects it (`Ut()==="windows" →
    /// "--tmux is not supported on Windows"`, binary @230041975). `--tmux=classic`
    /// skips this native pre-check.
    #[error("--tmux is not supported on Windows")]
    TmuxNotSupportedOnWindows,
    /// Bare `--tmux` (native mode) was passed but `tmux` is not installed
    /// (`tmux -V` non-zero). 206's native pre-flight rejects it (`!await i4i()
    /// → "tmux is not installed.\n" + s4i()`, binary @230041975). The payload is
    /// the platform-specific install hint (`s4i()`). `--tmux=classic` skips this
    /// native pre-check (a missing tmux then degrades to the non-fatal
    /// create-session warning).
    #[error("tmux is not installed.\n{0}")]
    TmuxNotInstalled(String),
    /// `DesktopConfig::permission_timeout` was zero or above
    /// [`MAX_PERMISSION_TIMEOUT`].
    #[error("Invalid permission timeout: {0}")]
    InvalidPermissionTimeout(String),
}

/// Build a fully-wired desktop [`DesktopRuntime`] from a deterministic
/// [`DesktopConfig`] (F2-01 — the runtime-wiring lift out of `apps/cli`).
///
/// This is the byte-equivalent move of `apps/cli`'s `build_runtime`: every value
/// it read from `std::env`/`Argv` now arrives as an explicit `cfg` field, so
/// BOTH the CLI host and the bridge-server can construct an identical runtime
/// WITHOUT touching the process environment (the F2 end-to-end test depends on
/// this determinism). No `std::env`/`Argv` reads occur inside `build`.
///
/// The engine behavior is preserved verbatim (spec §1 non-goal — no
/// orchestrator / api-client semantic changes); only the *source* of each input
/// moved from env/argv to `cfg`, and the output/permission sinks become
/// connection-scoped parameters:
///
/// - `output` is the [`lingxi_core::host::OutputStream`] the orchestrator pushes turn
///   events to. The CLI supplies its NDJSON/plain/TUI sink; the bridge-server
///   supplies a `client::adapter::AdapterOutputStream`. The SAME `build` serves
///   both.
/// - `permission_sink` is the destination for the [`AdapterPermissionGate`]'s
///   outbound `PermissionRequest`s. It is wired ONLY when
///   `cfg.use_noop_permission_gate` is `false`; the CLI passes a sink that is
///   never used because it opts into `NoOpPermissionGate`.
///
/// Fold the profile + roles responses into the shared snapshot. Pure —
/// unit-tested without IO. Tier mapping mirrors
/// `OAuthProfileResponse::subscription_type()` (TS string union values);
/// `Free`/`Unknown` resolve to `None` (conservative, same as the TS `null`;
/// note `subscription_type()` never actually returns those variants today, so
/// that arm is purely defensive).
fn subscription_snapshot_from(
    is_subscriber: bool,
    profile: Option<&lingxi_llm_client::auth::oauth::anthropic::OAuthProfileResponse>,
    roles: Option<&lingxi_llm_client::auth::oauth::anthropic::UserRolesResponse>,
) -> lingxi_core::host::subscription::SubscriptionSnapshot {
    let org = profile.and_then(|p| p.organization.as_ref());
    let subscription_type = profile
        .and_then(lingxi_llm_client::auth::oauth::anthropic::subscription_type)
        .and_then(lingxi_llm_client::auth::oauth::anthropic::paid_subscription_type);
    lingxi_core::host::subscription::SubscriptionSnapshot {
        is_subscriber,
        subscription_type: subscription_type.map(str::to_owned),
        rate_limit_tier: org.and_then(|o| o.rate_limit_tier.clone()),
        has_extra_usage_enabled: org.and_then(|o| o.has_extra_usage_enabled) == Some(true),
        billing_type: org.and_then(|o| o.billing_type.clone()),
        organization_role: roles.and_then(|r| r.organization_role.clone()),
    }
}

// Phase 2a: the multi-provider client config / chains / credential sources /
// pricing catalog are now assembled by `provider_config::assemble` (which owns
// the byte-equivalent Anthropic profile + the builtin catalog presets + the
// settings-`providers` merge). The old single-Anthropic `builtin_anthropic_config`
// / `apply_settings_providers` / `parse_routing_overrides` helpers from
// `platform_common::llm_config` are no longer wired into `build()`; they remain
// in `platform_common` and are still exercised by the e2e tests below via their
// fully-qualified `platform_common::` paths.

/// (Phase 2a I1/I2) Human provider header for an assembled profile name, used to
/// label the engine's `model_providers` map the `/model` picker joins. Mirrors
/// the orchestrator catalog's `provider_label` for the built-in profiles
/// (`list_model_listings` parity) and Title-Cases an unknown USER profile name
/// (e.g. `groq` -> `Groq`, `my-provider` -> `My Provider`) so a user-defined
/// provider reads cleanly in its own group.
fn provider_profile_label(profile_name: &str) -> String {
    // A provider reachable several ways names each connection
    // `<group>:<connection>` (+ `#<n>` per extra key slot). Label it after its
    // VENDOR plus the connection, so the `/model` header reads "DeepSeek · cn"
    // rather than the title-cased id "Deepseek:cn".
    let (group, connection, slot) = lingxi_core::host::split_connection_profile(profile_name);
    if connection.is_some() || slot.is_some() {
        let base = provider_profile_label(group);
        return match (connection, slot) {
            (Some(connection), Some(slot)) => format!("{base} · {connection} · key {}", slot + 1),
            (Some(connection), None) => format!("{base} · {connection}"),
            (None, Some(slot)) => format!("{base} · key {}", slot + 1),
            (None, None) => base,
        };
    }
    match profile_name {
        "anthropic" => "Anthropic".to_string(),
        "openrouter" => "OpenRouter".to_string(),
        "deepseek" => "DeepSeek".to_string(),
        "kimi" => "Kimi".to_string(),
        "kimi-code" => "Kimi Code".to_string(),
        "glm-coding" => "GLM (coding)".to_string(),
        "zai" => "Z.AI".to_string(),
        "openai" => "OpenAI".to_string(),
        "openai-chatgpt" => "OpenAI (ChatGPT login)".to_string(),
        "github-copilot" => "GitHub Copilot".to_string(),
        other => other
            .split(['-', '_', ' '])
            .filter(|w| !w.is_empty())
            .map(|w| {
                let mut chars = w.chars();
                match chars.next() {
                    Some(first) => {
                        first.to_uppercase().collect::<String>() + &chars.as_str().to_lowercase()
                    }
                    None => String::new(),
                }
            })
            .collect::<Vec<_>>()
            .join(" "),
    }
}

/// First-party Anthropic models the engine routes by default, plus the
/// configured `default_model` / `fallback_model` and any env-configured
/// small-fast / haiku model a `prompt` hook may resolve to. The `llm_runtime`
/// registry resolves a request model by exact id, so every model the host may
/// request must appear here.
fn anthropic_models_for(
    default_model: &str,
    fallback_model: Option<&str>,
) -> Vec<llm_runtime::ModelProfile> {
    let caps = llm_runtime::Capabilities {
        streaming: true,
        tools: true,
        vision: true,
        documents: true,
        reasoning: true,
        structured_output: true,
    };
    let mut ids: Vec<String> = vec![
        // Keep curated models routable even without an SDK preset.
        "claude-sonnet-5-6".to_string(),
        "claude-opus-5-6".to_string(),
        "claude-opus-5-5".to_string(),
        "claude-haiku-5-5".to_string(),
        "claude-fable-5-2".to_string(),
        "claude-opus-5".to_string(),
        "claude-opus-4-8".to_string(),
        "claude-opus-4-6".to_string(),
        "claude-opus-4-5-20251101".to_string(),
        "claude-opus-4-1-20250805".to_string(),
        "claude-opus-4-20250514".to_string(),
        // Sonnet 5 — the 2.1.198 default first-party model.
        "claude-sonnet-5".to_string(),
        "claude-sonnet-4-6".to_string(),
        "claude-sonnet-4-5-20250929".to_string(),
        "claude-haiku-4-5".to_string(),
        // Fable 5.1 replaces Fable 5 in the curated Anthropic picker.
        "claude-fable-5-1".to_string(),
    ];
    // Register the configured default/fallback under the ANTHROPIC profile ONLY
    // when it actually ROUTES to anthropic (a `claude-*` id, an unqualified
    // custom id, or an `anthropic/…` ref). A ref qualified for ANOTHER provider
    // (`openrouter/…`, `github-copilot/…`, `deepseek/…`) must NOT be added here:
    // doing so put e.g. `meta-llama/llama-3.3-70b-instruct:free` into BOTH the
    // anthropic AND openrouter model lists, so `--model <that>` failed with a
    // spurious "ambiguous across profiles: anthropic, openrouter". Push the BARE
    // model (so `anthropic/claude-x` registers as `claude-x`, not the qualified
    // ref). `split_profile_model` is the canonical routing split.
    //
    // The remainder must additionally be a BARE id. `split_profile_model` only
    // splits on the FIRST slash, so a DOUBLE-qualified ref
    // (`anthropic/deepseek/deepseek-flash` — what a client that re-qualified
    // an already-qualified id sends) yields `("anthropic",
    // "deepseek/deepseek-flash")` and used to register a DeepSeek model
    // inside the Anthropic profile, which is the same "DeepSeek V4 Flash under
    // the ANTHROPIC header" defect `harness_runtime::mobile::anthropic_models` guards. A
    // bare `anthropic/` likewise fails `split_profile_model`'s own non-empty
    // check and falls through its `_` arm, registering a model literally named
    // `anthropic/`.
    let admit = |m: &str| -> Option<String> {
        let (profile, bare) = llm_runtime::split_profile_model(m);
        (profile == "anthropic" && !bare.is_empty() && !bare.contains('/')).then_some(bare)
    };
    let fallback_models = fallback_model
        .into_iter()
        .flat_map(|csv| csv.split(','))
        .map(str::trim)
        .filter(|m| !m.is_empty());
    for m in std::iter::once(default_model).chain(fallback_models) {
        if let Some(bare) = admit(m) {
            ids.push(bare);
        }
    }
    // Env-configured small-fast / haiku model a `prompt` hook may resolve to
    // (matching `hook_prompt_runner::resolve_model`'s precedence:
    // `ANTHROPIC_SMALL_FAST_MODEL` > `ANTHROPIC_DEFAULT_HAIKU_MODEL` > default
    // Haiku), so such a request resolves instead of failing `ModelUnavailable`.
    // The default Haiku id (`claude-haiku-4-5`) is already in the list above.
    // Same admission rule: pushing the raw env value bypassed the guard above,
    // so `ANTHROPIC_SMALL_FAST_MODEL=anthropic/claude-haiku-4-5` registered the
    // QUALIFIED string as a model id and a foreign ref leaked straight in.
    for var in [
        "ANTHROPIC_SMALL_FAST_MODEL",
        "ANTHROPIC_DEFAULT_HAIKU_MODEL",
    ] {
        if let Ok(m) = std::env::var(var) {
            if let Some(bare) = admit(m.trim()) {
                ids.push(bare);
            }
        }
    }
    ids.sort();
    ids.dedup();
    ids.into_iter()
        .map(|id| llm_runtime::ModelProfile {
            display_model: id.clone(),
            request_model: id.clone(),
            billing_model: id,
            aliases: Vec::new(),
            description: None,
            metadata: Default::default(),
            capabilities: caps,
        })
        .collect()
}

/// Load the merged `settings.outputStyle` (project + user + env layers) for the
/// given project dir. Mirrors the CLI's `load_routing`/`load_provider_profiles`
/// helpers (same `lingxi_core::settings::Settings::load` seam). Returns `None` on any
/// load failure or when the field is unset — the caller then injects no output
/// style section (OUTSTYLE.2).
#[derive(Clone)]
struct MergedSettingsCacheEntry {
    project_dir: PathBuf,
    revision: u64,
    value: lingxi_core::settings::EffectiveSettings,
}

fn merged_settings_revision(project_dir: &Path, env: &BTreeMap<String, String>) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    project_dir.hash(&mut hasher);
    for path in [
        lingxi_core::settings::loader::user_settings_path(),
        Some(lingxi_core::settings::loader::project_settings_path(
            project_dir,
        )),
        Some(lingxi_core::settings::loader::local_settings_path(
            project_dir,
        )),
    ]
    .into_iter()
    .flatten()
    {
        path.hash(&mut hasher);
        match std::fs::metadata(&path) {
            Ok(metadata) => {
                metadata.len().hash(&mut hasher);
                if let Ok(modified) = metadata.modified() {
                    if let Ok(since_epoch) = modified.duration_since(std::time::UNIX_EPOCH) {
                        since_epoch.as_secs().hash(&mut hasher);
                        since_epoch.subsec_nanos().hash(&mut hasher);
                    }
                }
            }
            Err(_) => 0u8.hash(&mut hasher),
        }
    }
    for (key, value) in env {
        key.hash(&mut hasher);
        value.hash(&mut hasher);
    }
    hasher.finish()
}

fn load_merged_settings(
    project_dir: &Path,
) -> Result<lingxi_core::settings::EffectiveSettings, lingxi_core::settings::SettingsError> {
    let env: BTreeMap<String, String> = std::env::vars().collect();
    let revision = merged_settings_revision(project_dir, &env);
    let cache = SETTINGS_CACHE.get_or_init(|| Mutex::new(None));
    if let Some(entry) = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .filter(|entry| entry.project_dir == project_dir && entry.revision == revision)
    {
        return Ok(entry.value.clone());
    }
    let stack = lingxi_core::settings::Settings::load_raw_layer_stack_from_user_path_with_reader(
        lingxi_core::settings::LoadInputs {
            env: &env,
            project_dir,
            defaults: lingxi_core::settings::schema::SettingsJson::default(),
        },
        lingxi_core::settings::FileLayerScope::ALL,
        lingxi_core::settings::RawSupplementalLayers::default(),
        lingxi_core::settings::loader::user_settings_path().as_deref(),
        read_merged_settings_layer,
    )?;
    let complete = stack.file_load_failures.is_empty();
    let value = stack.into_effective_settings()?;
    if complete {
        *cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(MergedSettingsCacheEntry {
            project_dir: project_dir.to_path_buf(),
            revision,
            value: value.clone(),
        });
    }
    Ok(value)
}

#[cfg(test)]
thread_local! {
    static MERGED_SETTINGS_READ_FAILURE: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

fn read_merged_settings_layer(
    path: &Path,
) -> Result<
    Option<lingxi_core::settings::loader::SettingsLayerSnapshot>,
    lingxi_core::settings::SettingsError,
> {
    #[cfg(test)]
    if MERGED_SETTINGS_READ_FAILURE.with(|failure| {
        let mut failure = failure.borrow_mut();
        if failure.as_deref() == Some(path) {
            failure.take();
            true
        } else {
            false
        }
    }) {
        return Err(lingxi_core::settings::SettingsError::Io {
            path: path.to_owned(),
            source: std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "injected transient settings read failure",
            ),
        });
    }
    lingxi_core::settings::loader::read_settings_layer_snapshot(path)
}

#[cfg(all(test, unix))]
#[test]
fn teammate_selector_retries_a_skipped_settings_read_without_metadata_change() {
    let root = tempfile::tempdir().unwrap();
    let path = lingxi_core::settings::loader::project_settings_path(root.path());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, r#"{"teammateMode":"tmux"}"#).unwrap();
    let metadata = std::fs::metadata(&path).unwrap();
    let select = teammate_backend_selector_with_terminal_probe(
        root.path().to_owned(),
        None,
        true,
        Arc::new(|| platform_posix::swarm::detection::TerminalEnv {
            inside_tmux: false,
            iterm_app: false,
            tmux_available: true,
            it2_available: false,
        }),
    );
    MERGED_SETTINGS_READ_FAILURE.with(|failure| *failure.borrow_mut() = Some(path.clone()));
    let skipped = select();
    assert!(!skipped.explicit);
    assert!(skipped.backend.is_none());
    let restored = select();
    assert!(restored.explicit);
    assert!(restored.error.is_none());
    let after = std::fs::metadata(&path).unwrap();
    assert_eq!(metadata.len(), after.len());
    assert_eq!(metadata.modified().unwrap(), after.modified().unwrap());
    assert!(select().explicit);
}

/// Resolve the Host's global provider region, including its managed policy.
///
/// For non-Team invocations, a missing host settings file defaults to the
/// international region unless managed policy overrides it. An unreadable,
/// malformed, invalid, or oversized host file returns an error even when
/// managed policy supplies a region. Project settings and session flags
/// cannot change the host provider region.
///
/// Delegated Team invocations instead use their admitted, isolated snapshot
/// and managed policy without reading host, project, or local settings.
///
/// # Errors
///
/// Returns a settings error if host settings cannot be read or validated, or
/// if extracting or merging the managed policy fails.
pub fn resolve_provider_region(
    cfg: &DesktopConfig,
    managed: &Utf16JsonProjection,
) -> Result<llm_runtime::Region, lingxi_core::settings::SettingsError> {
    let managed_layers = if managed.get_property("providerRegion").is_some() {
        let key = "providerRegion".encode_utf16().collect::<Vec<_>>();
        let field = managed.subprojection_property_units(&key)?;
        let layer = Utf16JsonProjection::object_units(vec![(key, field)])?;
        let raw = layer.to_json_string()?;
        serde_json::from_str::<lingxi_core::settings::SettingsJson>(&raw)
            .ok()
            .filter(|settings| settings.validate().is_ok())
            .into_iter()
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let delegated = cfg.team_invocation.is_some();
    // The general settings loader skips invalid files. Region selects provider
    // routes, so a damaged host file must not silently become the default.
    // Read it once and merge that snapshot below instead of reopening it.
    let host_region = if delegated {
        None
    } else {
        lingxi_core::settings::loader::read_settings_file(&cfg.lingxi_home.join("settings.json"))?
            .and_then(|settings| settings.provider_region)
    };
    let env = if delegated {
        settings_environment_for_config(cfg)
    } else {
        BTreeMap::new()
    };
    let effective = lingxi_core::settings::Settings::load_with_layers_from_user_path(
        lingxi_core::settings::LoadInputs {
            env: &env,
            project_dir: &cfg.cwd,
            defaults: lingxi_core::settings::SettingsJson {
                provider_region: host_region,
                ..Default::default()
            },
        },
        lingxi_core::settings::FileLayerScope {
            include_user: false,
            include_project: false,
            include_local: false,
        },
        lingxi_core::settings::SupplementalLayers {
            cli_layer: if delegated {
                cfg.flag_settings.as_ref()
            } else {
                None
            },
            managed_layers: &managed_layers,
        },
        None,
    )?;
    Ok(
        match effective.settings.provider_region.unwrap_or_default() {
            lingxi_core::settings::ProviderRegion::International => {
                llm_runtime::Region::International
            }
            lingxi_core::settings::ProviderRegion::ChinaMainland => {
                llm_runtime::Region::ChinaMainland
            }
        },
    )
}

fn load_effective_settings_for_config(
    cfg: &DesktopConfig,
    managed_snapshot: Option<&settings_watch::ManagedSettingsSnapshot>,
) -> Result<lingxi_core::settings::EffectiveSettings, lingxi_core::settings::SettingsError> {
    load_effective_settings_for_config_with_defaults(
        cfg,
        managed_snapshot,
        lingxi_core::settings::schema::SettingsJson::default(),
    )
}

fn load_effective_settings_for_config_with_defaults(
    cfg: &DesktopConfig,
    managed_snapshot: Option<&settings_watch::ManagedSettingsSnapshot>,
    defaults: lingxi_core::settings::SettingsJson,
) -> Result<lingxi_core::settings::EffectiveSettings, lingxi_core::settings::SettingsError> {
    let (include_user, include_project) = if cfg.restricted {
        (false, false)
    } else {
        cfg.setting_source_scope
    };
    let env = settings_environment_for_config(cfg);
    load_effective_settings_with_inputs(
        cfg,
        managed_snapshot,
        lingxi_core::settings::FileLayerScope {
            include_user,
            include_project,
            include_local: cfg.local_settings_enabled(),
        },
        &env,
        defaults,
    )
}

/// App invocations accept host-selected provider inputs and managed policy, not
/// ambient model/prompt/settings overrides inherited by the desktop process.
fn settings_environment_for_config(cfg: &DesktopConfig) -> BTreeMap<String, String> {
    if cfg.app_invocation.is_some() || cfg.team_invocation.is_some() {
        BTreeMap::new()
    } else {
        std::env::vars().collect()
    }
}

fn load_effective_settings_with_inputs(
    cfg: &DesktopConfig,
    managed_snapshot: Option<&settings_watch::ManagedSettingsSnapshot>,
    file_scope: lingxi_core::settings::FileLayerScope,
    env: &BTreeMap<String, String>,
    defaults: lingxi_core::settings::SettingsJson,
) -> Result<lingxi_core::settings::EffectiveSettings, lingxi_core::settings::SettingsError> {
    let cli_source = match cfg.flag_settings_source.clone() {
        Some(source) => Some(source),
        None => cfg
            .flag_settings
            .as_ref()
            .map(|settings| {
                serde_json::to_string(settings).map_err(|error| {
                    lingxi_core::settings::SettingsError::SchemaViolation(error.to_string())
                })
            })
            .transpose()?,
    };
    let stack = lingxi_core::settings::Settings::load_raw_layer_stack_from_user_path(
        lingxi_core::settings::LoadInputs {
            env,
            project_dir: &cfg.cwd,
            defaults,
        },
        file_scope,
        lingxi_core::settings::RawSupplementalLayers {
            cli_layer: cli_source.as_deref(),
            managed_policy: managed_snapshot.map(|snapshot| &snapshot.selection),
        },
        Some(&cfg.lingxi_home.join("settings.json")),
    )?;
    let mut effective = stack.into_effective_settings()?;
    if let Some(snapshot) = managed_snapshot.filter(|snapshot| snapshot.read_failed()) {
        if let lingxi_core::settings::SettingsError::SourceFailure {
            message,
            diagnostics,
            ..
        } = snapshot.source_failure()
        {
            effective.source_incomplete = true;
            effective.source_message = Some(message);
            effective.source_diagnostics = Some(diagnostics);
        }
    }
    Ok(effective)
}

/// Read the exact admitted Fusion layers used by runtime strategy selection.
/// Configuration administration uses this hook before credential preparation,
/// including fresh managed policy and this host's CLI and trust restrictions.
pub fn fusion_settings_layers_for_config(
    cfg: &DesktopConfig,
) -> Result<Vec<lingxi_core::host::FusionSettingsLayer>, String> {
    fusion_services::desktop_fusion_layers(cfg).map_err(|error| error.to_string())
}

/// Sample the current merged main/subagent prompt-cache settings for an API
/// request. This uses the same user, project, local, flag and managed layers
/// as the other desktop settings consumers.
pub(super) fn prompt_cache_ttl_settings_for_config(
    cfg: &DesktopConfig,
) -> Result<
    lingxi_core::settings::schema::PromptCacheTtlSettings,
    lingxi_core::settings::SettingsError,
> {
    let snapshot = settings_watch::managed_settings_snapshot_sync(cfg).ok_or(
        lingxi_core::settings::SettingsError::SourceUnavailable("managed policy snapshot"),
    )?;
    load_effective_settings_for_config(cfg, Some(&snapshot))
        .map(|settings| settings.settings.prompt_cache_ttl_settings())
}

/// `Bk("bashEditDiffEnabled")[0]` — the value as the USER / flag / policy tiers
/// alone see it, ignoring project and project-local settings.
///
/// 🚨 This is NOT `effective_settings.settings.bash_edit_diff_enabled`, and it
/// is not recoverable from the provenance trace either: for an `Override` field
/// the trace keeps only the WINNING layer, so a user `true` under a project
/// `false` leaves no trace entry naming the user tier. The tier has to be
/// resolved by loading the tier stack on its own.
///
/// The distinction is the security property of `y0r`: a `true` from these tiers
/// turns the feature on in any mode, so a checked-in `.lingxi/settings.json`
/// must not be able to reach that arm. A `false` from ANY layer still wins,
/// which is why the merged value is read separately and both are passed to
/// [`tool_shell::bash_edit_diff::enabled`].
fn load_trusted_tier_bash_edit_diff(
    cfg: &DesktopConfig,
    managed_snapshot: Option<&settings_watch::ManagedSettingsSnapshot>,
) -> Result<Option<bool>, lingxi_core::settings::SettingsError> {
    let env: BTreeMap<String, String> = BTreeMap::new();
    let include_user = !cfg.restricted && cfg.setting_source_scope.0;
    load_effective_settings_with_inputs(
        cfg,
        managed_snapshot,
        lingxi_core::settings::FileLayerScope {
            include_user,
            include_project: false,
            include_local: false,
        },
        &env,
        lingxi_core::settings::schema::SettingsJson::default(),
    )
    .map(|effective| effective.settings.bash_edit_diff_enabled)
}

/// Resolve CLI-5's gate and, when it is on, the per-session shadow root.
///
/// `None` IS the off state — `BuiltinToolContext::bash_edit_diff` carries no
/// separate boolean, so a host that never calls this behaves exactly as before.
///
/// The shadow root is per SESSION (oracle `eNt` names each shadow
/// `<session>-<repo>-<random>` under a 0700 cache dir), so two sessions working
/// the same checkout never share one shadow index.
fn resolve_bash_edit_diff(
    cfg: &DesktopConfig,
    effective_settings: &lingxi_core::settings::EffectiveSettings,
    managed_snapshot: Option<&settings_watch::ManagedSettingsSnapshot>,
    session_id: &str,
) -> Result<
    Option<Arc<tool_api::builtin_context::BashEditDiffSetup>>,
    lingxi_core::settings::SettingsError,
> {
    let env_override = std::env::var("CLAUDE_CODE_BASH_EDIT_DIFF")
        .ok()
        .map(|raw| !matches!(raw.trim(), "" | "0" | "false"));
    // `Aot()`: the env var when defined, else the `tengu_thrifty_sonic` cohort,
    // which defaults FALSE. So the "on in auto mode" arm is DEAD in an
    // unconfigured install — upstream too. The feature is opt-in.
    let rollout = std::env::var("CLAUDE_CODE_THRIFTY_SONIC").map_or_else(
        |_| telemetry::flag_bool("tengu_thrifty_sonic", false),
        |raw| !matches!(raw.trim(), "" | "0" | "false"),
    );
    resolve_bash_edit_diff_with(
        cfg,
        effective_settings,
        managed_snapshot,
        session_id,
        env_override,
        rollout,
    )
}

/// [`resolve_bash_edit_diff`] with its two process-global env reads lifted out.
///
/// ⚠️ The split is not cosmetic: a gate that reads `std::env` cannot be tested
/// without `set_var`, which is process-global and flakes the parallel suite —
/// and the resulting failure looks like a concurrent session's fault. Resolve
/// the env at the edge, pass it as a parameter.
fn resolve_bash_edit_diff_with(
    cfg: &DesktopConfig,
    effective_settings: &lingxi_core::settings::EffectiveSettings,
    managed_snapshot: Option<&settings_watch::ManagedSettingsSnapshot>,
    session_id: &str,
    env_override: Option<bool>,
    rollout: bool,
) -> Result<
    Option<Arc<tool_api::builtin_context::BashEditDiffSetup>>,
    lingxi_core::settings::SettingsError,
> {
    let trusted_tier = load_trusted_tier_bash_edit_diff(cfg, managed_snapshot)?;
    let merged = effective_settings.settings.bash_edit_diff_enabled;
    let permissive = matches!(
        cfg.permission_mode,
        permission::PermissionMode::Auto | permission::PermissionMode::BypassPermissions
    );
    if !tool_shell::bash_edit_diff::enabled(env_override, trusted_tier, merged, permissive, rollout)
    {
        return Ok(None);
    }
    Ok(Some(Arc::new(
        tool_api::builtin_context::BashEditDiffSetup {
            shadow_root: cfg.lingxi_home.join("bash-edit-diff").join(session_id),
        },
    )))
}

static SETTINGS_CACHE: OnceLock<Mutex<Option<MergedSettingsCacheEntry>>> = OnceLock::new();

fn load_merged_output_style(
    project_dir: &std::path::Path,
) -> Result<
    Option<lingxi_core::types::utf16_json::Utf16JsonProjection>,
    lingxi_core::settings::SettingsError,
> {
    load_merged_settings(project_dir).map(|eff| eff.settings.output_style)
}

/// Load the merged `settings.showThinkingSummaries` request-beta preference.
/// Absent/invalid settings resolve to Claude Code's default (`false`).
fn load_merged_show_thinking_summaries(
    project_dir: &std::path::Path,
) -> Result<bool, lingxi_core::settings::SettingsError> {
    load_merged_settings(project_dir)
        .map(|eff| eff.settings.show_thinking_summaries.unwrap_or(false))
}

/// Load LingXi's `settings.visionDelegationEnabled` preference. The feature is
/// enabled when absent so existing installations gain the safe image sidecar
/// without a migration.
fn load_merged_vision_delegation_enabled(
    project_dir: &std::path::Path,
) -> Result<bool, lingxi_core::settings::SettingsError> {
    load_merged_settings(project_dir)
        .map(|effective| effective.settings.vision_delegation_enabled.unwrap_or(true))
}

/// Load the merged `settings.agentPushNotifEnabled` preference. The independent
/// `tengu_kairos_push_notifications` feature flag is applied by consumers.
fn load_merged_agent_push_notif_enabled(
    project_dir: &std::path::Path,
) -> Result<bool, lingxi_core::settings::SettingsError> {
    load_merged_settings(project_dir)
        .map(|effective| effective.settings.agent_push_notif_enabled.unwrap_or(false))
}

/// Load the merged `settings.taskOutputMaxChars`. `None` when unset — the
/// oracle's `Ge().taskOutputMaxChars === undefined` branch, which is what makes
/// `TASK_MAX_OUTPUT_LENGTH` apply.
fn load_merged_task_output_max_chars(
    project_dir: &std::path::Path,
) -> Result<Option<u32>, lingxi_core::settings::SettingsError> {
    load_merged_settings(project_dir).map(|eff| eff.settings.task_output_max_chars)
}

/// Load the merged `settings.bashOutputMaxChars`. `None` when unset — the
/// branch under which `BASH_MAX_OUTPUT_LENGTH` applies.
fn load_merged_bash_output_max_chars(
    project_dir: &std::path::Path,
) -> Result<Option<u32>, lingxi_core::settings::SettingsError> {
    load_merged_settings(project_dir).map(|eff| eff.settings.bash_output_max_chars)
}

/// Load `settings.attribution` + `settings.includeCoAuthoredBy` — the git
/// attribution trailer overrides, resolved the same way as the caps above.
fn load_merged_attribution(
    project_dir: &std::path::Path,
) -> Result<
    (
        Option<lingxi_core::types::utf16_json::Utf16JsonProjection>,
        Option<lingxi_core::types::utf16_json::Utf16JsonProjection>,
        Option<bool>,
    ),
    lingxi_core::settings::SettingsError,
> {
    let eff = load_merged_settings(project_dir)?;
    let attribution = eff.settings.attribution.clone();
    Ok((
        attribution.as_ref().and_then(|a| a.commit.clone()),
        attribution.and_then(|a| a.pr),
        eff.settings.include_co_authored_by,
    ))
}

/// Load `settings.workflowKeywordTriggerEnabled`. The default remains off,
/// matching Claude Code's optional setting.
fn load_merged_workflow_keyword_trigger_enabled(
    project_dir: &std::path::Path,
) -> Result<bool, lingxi_core::settings::SettingsError> {
    load_merged_settings(project_dir).map(|eff| {
        eff.settings
            .workflow_keyword_trigger_enabled
            .unwrap_or(false)
    })
}

/// Load the merged `settings.skipWebFetchPreflight` (project + user + env layers)
/// for the given project dir. Mirrors [`load_merged_output_style`] (same
/// `lingxi_core::settings::Settings::load` seam). When true, the `WebFetch` tool skips
/// the domain-blocklist preflight (CC 2.1.207 `!Mi().skipWebFetchPreflight` gate,
/// parity P2-14). Returns `false` on any load failure or when the key is unset —
/// the frozen default (preflight runs).
fn load_merged_skip_web_fetch_preflight(
    project_dir: &std::path::Path,
) -> Result<bool, lingxi_core::settings::SettingsError> {
    load_merged_settings(project_dir)
        .map(|eff| eff.settings.skip_web_fetch_preflight.unwrap_or(false))
}

/// Load the merged `settings.disableAgentView` (project + user + env layers) for
/// the given project dir. Mirrors [`load_merged_skip_web_fetch_preflight`] (same
/// `lingxi_core::settings::Settings::load` seam). When `true`, the agent-view
/// fork/subtask surface is disabled exactly like `CLAUDE_CODE_DISABLE_AGENT_VIEW=1`
/// (binary `I2i()` — `settings.disableAgentView === true`), threaded into
/// [`command_api::builtins::register_core_batch_8`] via
/// [`lingxi_core::host::agent_view::is_enabled_with_setting`] (M-03). Returns `false` on any
/// load failure or when the key is unset — the frozen default (agent view
/// enabled; the env half still applies independently).
fn load_merged_disable_agent_view(
    project_dir: &std::path::Path,
) -> Result<bool, lingxi_core::settings::SettingsError> {
    load_merged_settings(project_dir).map(|eff| eff.settings.disable_agent_view.unwrap_or(false))
}

/// Resolve the merged hooks-restricted flag for the `/goal` gate (review #12):
/// `disableAllHooks || allowManagedHooksOnly` across the project/user/env layers
/// (the same `Settings::load` seam). Mirrors claude's `kEt` hooks half —
/// `if (tX() || lMe()) return hooks_gate`. `false` on any load failure or when
/// both keys are unset (the permissive default).
fn load_merged_hooks_restricted(
    project_dir: &std::path::Path,
) -> Result<bool, lingxi_core::settings::SettingsError> {
    load_merged_settings(project_dir).map(|eff| {
        eff.settings.disable_all_hooks.unwrap_or(false)
            || eff.settings.allow_managed_hooks_only.unwrap_or(false)
    })
}

/// Resolve the effective `disableAllHooks` value for the executor's runner-head
/// kill switch. Unlike the `/goal` restriction helper above, this returns only
/// the setting that suppresses every hook, including hooks registered after
/// boot.
fn load_merged_disable_all_hooks(
    project_dir: &std::path::Path,
) -> Result<bool, lingxi_core::settings::SettingsError> {
    load_merged_settings(project_dir).map(|eff| eff.settings.disable_all_hooks.unwrap_or(false))
}

fn load_merged_allow_managed_hooks_only(
    project_dir: &std::path::Path,
) -> Result<bool, lingxi_core::settings::SettingsError> {
    load_merged_settings(project_dir)
        .map(|eff| eff.settings.allow_managed_hooks_only.unwrap_or(false))
}

/// Return the selected managed policy as a source-preserving JSON projection.
/// A complete selection without an effective source is `Ok(None)`; incomplete
/// reads return a typed source error that retains any healthy effective tiers.
#[must_use]
pub async fn managed_settings_overlay(
    cfg: &DesktopConfig,
) -> Result<
    Option<lingxi_core::types::utf16_json::Utf16JsonProjection>,
    lingxi_core::settings::SettingsError,
> {
    let snapshot = settings_watch::managed_settings_snapshot_for_config(cfg).await;
    snapshot.managed_overlay()
}

/// Resolve `askUserQuestionTimeout` from its allowed sources only: user,
/// `--settings`, and managed policy. Project/local files are intentionally
/// excluded because an untrusted checkout must not control interaction timing.
async fn load_ask_user_question_timeout(
    cfg: &DesktopConfig,
) -> Result<lingxi_core::settings::EffectiveSettings, lingxi_core::settings::SettingsError> {
    let managed_snapshot = settings_watch::managed_settings_snapshot_for_config(cfg).await;
    let empty_env = std::collections::BTreeMap::new();
    load_effective_settings_with_inputs(
        cfg,
        Some(&managed_snapshot),
        lingxi_core::settings::FileLayerScope {
            include_user: cfg.setting_source_scope.0,
            include_project: false,
            include_local: false,
        },
        &empty_env,
        lingxi_core::settings::schema::SettingsJson::default(),
    )
}

/// Load the merged HTTP-hook security policy (H-BIN-12) — `allowedHttpHookUrls`
/// and `httpHookAllowedEnvVars` — across the project + user + env settings
/// layers. Both are array-merge (concat-dedup) via the same
/// `lingxi_core::settings::Settings::load` seam. `(None, None)` on any load failure or
/// when neither key is set (⇒ no restriction; the HTTP hook executor behaves
/// exactly as before). Threaded into the executor via
/// [`hooks::HookExecutorImpl::with_http_hook_policy`], mirroring CC's live
/// `PFy()=Wn()` read (lingxi sources once at boot).
fn load_merged_http_hook_policy(
    project_dir: &std::path::Path,
) -> Result<(Option<Vec<String>>, Option<Vec<String>>), lingxi_core::settings::SettingsError> {
    load_merged_settings(project_dir).map(|eff| {
        (
            eff.settings.allowed_http_hook_urls,
            eff.settings.http_hook_allowed_env_vars,
        )
    })
}

/// (P2-02 cc2.1.207) `g9e(source)` — is the agent source in the trusted set
/// `qXh`? The binary's set is
/// `new Set(["plugin","policySettings","built-in","builtin","bundled"])`, so a
/// trusted source bypasses a `strictPluginOnlyCustomization` (`uA`) restriction
/// when registering the agent's frontmatter hooks as `mainThreadAgentHooks`
/// (`Rft`). LingXi's [`agent::AgentSource`] maps (see
/// `agent::handle::agent_source_to_claude_str`): `BuiltIn`→"built-in",
/// `Plugin`→"plugin", `PolicySettings`→"policySettings" are the trusted three;
/// `UserDefined`/`Project`/`Flag`/`AdditionalDirectory` are NOT. (LingXi has no
/// "bundled" source.)
fn agent_source_is_trusted(source: agent::AgentSource) -> bool {
    matches!(
        source,
        agent::AgentSource::BuiltIn
            | agent::AgentSource::Plugin
            | agent::AgentSource::Settings(lingxi_core::types::SettingsScope::Managed)
    )
}

/// (M4 cc2.1.198) Merge the `--agents <json>` flag agents into the dir-loaded
/// catalog. The flag payload is an EXPLICIT request: it survives `--bare` but
/// not safe mode (binary @223080769 `if(r&&!Hc("agents",{explicitlyRequested:
/// !0}))try{let g=Ba(r);if(g)m=QXt(g,"flagSettings")}catch(g){De(g)}else
/// if(r)C("--agents: ignored in safe mode (user-supplied custom agents are
/// disabled)",{level:"warn"})`). Merge precedence per `XXt`'s tier map
/// `[built-in, plugin, userSettings, projectSettings, flagSettings,
/// policySettings]` (later wins): a flag agent REPLACES a same-named
/// user/project dir agent, else appends. Invalid explicit configuration is
/// rejected before the catalog changes.
fn merge_cli_flag_agents(
    agents: &mut Vec<agent::AgentDefinition>,
    cli_agents_json: Option<&str>,
    safe_mode: bool,
) -> Result<(), String> {
    let Some(raw) = cli_agents_json else {
        return Ok(());
    };
    if safe_mode {
        tracing::warn!("--agents: ignored in safe mode (user-supplied custom agents are disabled)");
        return Ok(());
    }
    for a in agent::parse_agents_from_flag_json_checked(raw)? {
        if let Some(slot) = agents.iter_mut().find(|e| e.agent_type == a.agent_type) {
            *slot = a;
        } else {
            agents.push(a);
        }
    }
    Ok(())
}

/// (M7 cc2.1.220) Boot gates for [`merge_agent_frontmatter_mcp_servers`],
/// resolved by the composition root (env/flag safe mode, `--strict-mcp-config`,
/// `managed-mcp.json` presence) and injected so the merge is a pure,
/// unit-testable function.
#[derive(Debug, Clone, Copy)]
struct AgentMcpMergeGates {
    /// claude `Gl()` — `CLAUDE_CODE_SAFE_MODE` env truthy or `--safe-mode`.
    safe_mode: bool,
    /// claude `r?.strictMcpConfig` — the `--strict-mcp-config` CLI flag.
    strict_mcp_config: bool,
    /// claude `T3()` — a managed `managed-mcp.json` takes EXCLUSIVE control of
    /// the MCP server set; agent frontmatter servers never merge.
    enterprise_mcp_active: bool,
    /// Managed `strictPluginOnlyCustomization` lock for the MCP slot.
    strict_plugin_only_mcp: bool,
}

/// (M7 cc2.1.220) claude `FWt(existing, agentDef, opts)` @245974724 — merge the
/// resolved main-thread agent's frontmatter `mcpServers` into the to-connect
/// MCP config list, so they register + connect exactly like `--mcp-config`
/// servers. Returns the enterprise-BLOCKED server names for the caller's
/// `onBlocked` stderr warning (only the composition root prints — claude's
/// TUI/resume `FWt` call sites pass no `onBlocked`).
///
/// Gate order, byte-faithful to `FWt`:
/// 1. no agent definition → no-op (`if(!t)return e`);
/// 2. safe mode → no-op (`if(Gl())return e`);
/// 3. `--strict-mcp-config` UNLESS the agent came from `--agents`
///    (`r?.strictMcpConfig && t.source !== "flagSettings"`), OR a managed MCP
///    config is active (`|| T3()`) → no-op;
/// 4. convert via `obs` ([`agent::agent_mcp_specs_to_scoped_configs`]);
/// 5. `Yee` enterprise allow/deny filter (sdk-type always allowed) → blocked
///    names collected;
/// 6. `{...allowed, ...existing}` — but `existing` there is `dynamicMcpConfig`
///    ALONE, not the whole to-connect set. `Ot` is seeded `{}` (@245992990) and
///    only ever accumulates `--mcp-config` / Chrome / Computer-Use entries;
///    `afe`'s discovered map (`Object.assign({}, plugin, user, project, local)`
///    @231823400) deliberately excludes it. The headless site then spreads the
///    dynamic bucket LAST — `po = {...an, ...Uo}` @246008983 — so an agent
///    server BEATS a same-named discovered `.mcp.json`/user/local server and
///    loses only to a `--mcp-config` one. `dynamic_names` is that bucket's key
///    set, which this port cannot recover from the flattened list (CLI servers
///    are parsed at `ConfigScope::Settings(lingxi_core::types::SettingsScope::Project)`).
fn merge_agent_frontmatter_mcp_servers(
    existing: &mut Vec<mcp::McpServerConfig>,
    dynamic_names: &[String],
    def: Option<&agent::AgentDefinition>,
    gates: AgentMcpMergeGates,
    policy: &mcp::enterprise_policy::McpPolicy,
) -> Vec<String> {
    let Some(def) = def else {
        return Vec::new();
    };
    if gates.safe_mode {
        return Vec::new();
    }
    if (gates.strict_mcp_config && def.source != agent::AgentSource::Flag)
        || gates.enterprise_mcp_active
    {
        return Vec::new();
    }
    // claude `Zx(r)`: a by-name entry resolves against whatever the session
    // already has discovered/configured — the SAME `existing` list this
    // merge folds INTO, snapshotted before the mutation loop below.
    let scoped = agent::agent_mcp_specs_to_scoped_configs(
        def,
        gates.strict_plugin_only_mcp,
        gates.strict_mcp_config,
        existing.as_slice(),
    );
    let mut blocked = Vec::new();
    for scoped_cfg in scoped {
        let cfg = scoped_cfg.config;
        // `Yee` — enterprise allow/deny per server (sdk short-circuit inside).
        if !mcp::enterprise_policy::is_server_allowed(&cfg, policy) {
            blocked.push(cfg.name);
            continue;
        }
        match existing.iter_mut().find(|x| x.name == cfg.name) {
            // `{...allowed, ...dynamic}`: a `--mcp-config` server of this name
            // was spread after the agent's, so it wins.
            Some(_) if dynamic_names.iter().any(|n| n == &cfg.name) => {}
            // `{...discovered, ...dynamic}`: the agent's server REPLACES the
            // discovered entry, transport spec and all.
            Some(slot) => *slot = cfg,
            None => existing.push(cfg),
        }
    }
    blocked
}

/// Owns the MCP cleanup handles [`build_agent_mcp_tool_set`]'s connect loop
/// has accumulated SO FAR, for as long as the loop is still running.
///
/// [Round-5 review item 11, class member (1) — handed here by that fixer's
/// `needs_other_file`.] `agent::handle`'s own `McpCleanupGuard` can only be
/// armed once this function RETURNS, and the loop below suspends on a real
/// dial (`connect_agent_scoped` / `connect`) once per server. A caller that
/// drops the spawn future mid-loop (the Fusion `join_set.abort_all()` race,
/// one await earlier than findings 11 and 19) therefore dropped a plain local
/// `Vec` that no caller had ever seen — every server already connected in
/// this loop leaked its live connection with nothing left able to tear it
/// down. The guard is armed before the first iteration and handed on, via
/// [`AgentMcpConnectLoopGuard::take`], only in the expression that builds the
/// returned [`agent::agent_mcp_tools::AgentMcpToolSet`].
///
/// Its `Drop` mirrors `agent::handle::McpCleanupGuard`'s: best-effort teardown
/// on the current runtime, nothing to do once no runtime is left.
struct AgentMcpConnectLoopGuard {
    lease: Option<agent::agent_mcp_tools::AgentMcpConstructionLease>,
    cleanups: Vec<agent::agent_mcp_tools::AgentMcpCleanupHandle>,
    agent_type: String,
}

impl AgentMcpConnectLoopGuard {
    fn new(
        agent_type: String,
        lease: Option<agent::agent_mcp_tools::AgentMcpConstructionLease>,
    ) -> Self {
        Self {
            lease,
            cleanups: Vec::new(),
            agent_type,
        }
    }

    fn push(&mut self, handle: agent::agent_mcp_tools::AgentMcpCleanupHandle) {
        self.cleanups.push(handle);
    }

    /// Hand the handles to their next owner. Call this ONLY in the expression
    /// that immediately consumes them; the guard is left empty, so from here
    /// on its `Drop` is a no-op.
    fn take(&mut self) -> Vec<agent::agent_mcp_tools::AgentMcpCleanupHandle> {
        std::mem::take(&mut self.cleanups)
    }
}

impl Drop for AgentMcpConnectLoopGuard {
    fn drop(&mut self) {
        if self.cleanups.is_empty() {
            return;
        }
        let cleanups = std::mem::take(&mut self.cleanups);
        let lease = self.lease.take();
        let agent_type = std::mem::take(&mut self.agent_type);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                // Moves the guard into this scope so it drops at the END of it. The lint sees
                // a `_`-binding with no side effect; the side effect is the Drop deadline.
                #[allow(clippy::no_effect_underscore_binding)]
                let _lease = lease;
                agent::agent_mcp_tools::run_agent_mcp_cleanups(cleanups, &agent_type).await;
            });
        }
    }
}

/// §24b (claude `Agr`, 2.1.251 @~160977000): connect + build ONE subagent
/// spawn's per-agent inline `mcpServers` tools. Reuses the SAME `PRn`
/// conversion as the main-thread-agent merge above
/// ([`agent::agent_mcp_specs_to_scoped_configs`]) against a snapshot of the
/// registry's LIVE connected servers (`existing_configs`, for by-name
/// resolution). An inline RECORD entry (`is_newly_created`) connects under an
/// agent-scoped table key ([`mcp::McpRegistry::connect_agent_scoped`]) so
/// concurrent spawns declaring the same plain server name never clobber each
/// other, and its tools are built with `MCPTool::bound_server_key` set to that
/// key; a by-name entry connects (or reuses) through the ordinary shared path
/// with no scoping, exactly like every other session-level server. A connect
/// failure is logged with claude's exact copy and drops only that one
/// server's tools — never fatal to the spawn.
async fn build_agent_mcp_tool_set(
    mcp_registry: Arc<mcp::McpRegistry>,
    mcp_tool_ctx: tool_api::BuiltinToolContext,
    strict_plugin_only_mcp: bool,
    strict_mcp_config: bool,
    agent_id: lingxi_core::types::AgentId,
    def: agent::AgentDefinition,
    lease: Option<agent::agent_mcp_tools::AgentMcpConstructionLease>,
) -> agent::agent_mcp_tools::AgentMcpToolSet {
    if def.mcp_servers.is_empty() {
        return agent::agent_mcp_tools::AgentMcpToolSet::default();
    }
    let existing_configs: Vec<mcp::McpServerConfig> = {
        let conns = mcp_registry.connections.read().await;
        conns
            .iter()
            .filter(|(key, state)| key.as_str() == state.config().name)
            .map(|(_, state)| state.config().clone())
            .collect()
    };
    let scoped = agent::agent_mcp_specs_to_scoped_configs(
        &def,
        strict_plugin_only_mcp,
        strict_mcp_config,
        &existing_configs,
    );
    let mut tools: Vec<Arc<dyn tool_api::Tool>> = Vec::new();
    // Armed BEFORE the first dial: every await inside the loop is a window in
    // which the caller can drop this future (round-5 review item 11).
    let mut cleanups = AgentMcpConnectLoopGuard::new(def.agent_type.clone(), lease);
    for entry in scoped {
        let plain_name = entry.config.name.clone();
        let config_role = entry.config.metadata.role;
        // Keep the config-side permission declarations before the connection
        // call consumes the scoped entry. The same declarations must reach
        // both shared and agent-scoped per-tool builders.
        let entry_config = entry.config.clone();
        let (table_key, bound_key): (String, Option<String>) = if entry.is_newly_created {
            match mcp_registry
                .connect_agent_scoped(entry.config, agent_id)
                .await
            {
                Ok((_, key)) => (key.clone(), Some(key)),
                Err(error) => {
                    tracing::warn!(
                        "[Agent: {}] Failed to connect to MCP server '{}': {}",
                        def.agent_type,
                        plain_name,
                        error
                    );
                    continue;
                }
            }
        } else {
            match mcp_registry.connect(entry.config).await {
                Ok(_) => (plain_name.clone(), None),
                Err(error) => {
                    tracing::warn!(
                        "[Agent: {}] Failed to connect to MCP server '{}': {}",
                        def.agent_type,
                        plain_name,
                        error
                    );
                    continue;
                }
            }
        };
        // Record ownership before the first post-connect await. Cancellation
        // while waiting for the catalog read must still close this connection.
        if entry.is_newly_created {
            let cleanup_registry = mcp_registry.clone();
            let cleanup_key = table_key.clone();
            cleanups.push(agent::agent_mcp_tools::AgentMcpCleanupHandle {
                server_name: plain_name.clone(),
                run: Arc::new(move || {
                    let registry = cleanup_registry.clone();
                    let key = cleanup_key.clone();
                    Box::pin(async move {
                        registry
                            .disconnect_agent_scoped(&key)
                            .await
                            .map_err(|error| error.to_string())
                    })
                }),
            });
        }
        let dtos: Vec<lingxi_core::host::McpToolDto> = {
            let conns = mcp_registry.connections.read().await;
            match conns.get(&table_key) {
                // §11 Stage 2: `connect`/`connect_agent_scoped` above may have
                // resolved a discovery-cache hit instead of dialing — the
                // server is `Cached`, not `Connected`, but carries the same
                // catalog, so the subagent's tool set must be built from it
                // exactly the same way.
                Some(
                    mcp::McpConnectionState::Connected { tools, .. }
                    | mcp::McpConnectionState::Cached { tools, .. },
                ) => tools.clone(),
                _ => Vec::new(),
            }
        };
        tracing::info!(
            "[Agent: {}] Connected to MCP server '{}' with {} tools",
            def.agent_type,
            plain_name,
            dtos.len()
        );
        for dto in dtos
            .iter()
            .filter(|dto| mcp::tool_policy::visible_to_model(dto))
        {
            let organization_ceiling = tool_mcp::mcp_tool::configured_organization_max_permission(
                &entry_config,
                &dto.tool_name,
            );
            // Match the shared MCP builder: an organization-blocked tool is
            // absent from the agent's model catalog; local deny rules remain
            // invocation-time decisions.
            if organization_ceiling == Some(lingxi_core::host::McpPermissionCeiling::Deny) {
                continue;
            }
            let tool = tool_mcp::MCPTool::new_for_tool(
                mcp_tool_ctx.clone(),
                dto.full_name.clone(),
                dto.description.clone(),
                dto.input_schema.clone(),
                None,
                None,
                dto.search_hint.clone(),
                dto.always_load.unwrap_or(false),
                dto.requires_user_interaction,
            )
            .with_server_provenance(&entry_config);
            let tool = if let Some(ceiling) =
                tool_mcp::configured_permission_ceiling(&entry_config, &dto.tool_name)
            {
                tool.with_mcp_permission_ceiling(ceiling)
            } else {
                tool
            };
            let tool = if let Some(ceiling) = organization_ceiling {
                tool.with_organization_max_permission(ceiling)
            } else {
                tool
            };
            let tool = match &bound_key {
                Some(key) => tool
                    .with_bound_server_key(key.clone())
                    .with_scoped_server_policy(&entry_config),
                None => tool,
            };
            let tool = tool.with_mcp_role(
                (config_role == Some(mcp::McpServerRole::Comms)).then(|| "comms".to_string()),
            );
            tools.push(Arc::new(tool) as Arc<dyn tool_api::Tool>);
        }
    }
    agent::agent_mcp_tools::AgentMcpToolSet {
        tools,
        cleanups: cleanups.take(),
    }
}

/// Fold an admitted source projection into the Native marketplace active view.
/// The source predicate is exactly `value === true`: arrays project to false,
/// while later source layers still replace an earlier value.
fn merge_enabled_plugins_source(merged: &mut BTreeMap<String, bool>, source: &Utf16JsonProjection) {
    let Some(entries) = source
        .get_property("enabledPlugins")
        .and_then(|value| value.object_entries())
    else {
        return;
    };
    for entry in entries {
        let Ok(plugin_id) = String::from_utf16(entry.code_units) else {
            continue;
        };
        let active = entry
            .value
            .as_bool()
            .or_else(|| entry.value.array_len().map(|_| false));
        if let Some(active) = active {
            merged.insert(plugin_id, active);
        }
    }
}

/// Read the merged `settings.enabledPlugins` allowlist (`plugin@marketplace` →
/// enabled). Restricted sessions skip user, project and local settings
/// and therefore receive only explicit flagSettings
/// and managed policy entries. Mirrors `loadPluginsFromMarketplaces`'s
/// `{...getAddDirEnabledPlugins(), ...settings.enabledPlugins}` merge
/// (`pluginLoader.ts:1898`) at the priority that matters for the cache-only
/// boot. Malformed files / a missing key degrade to an empty map (no plugins),
/// matching claude-code's resilient read-only boot.
async fn load_enabled_plugins(
    lingxi_home: &std::path::Path,
    cwd: &std::path::Path,
    additional_project_roots: &[std::path::PathBuf],
    include_ambient: (bool, bool, bool),
    flag_settings: Option<&lingxi_core::settings::SettingsJson>,
    managed_snapshot: &settings_watch::ManagedSettingsSnapshot,
) -> std::collections::BTreeMap<String, bool> {
    let mut merged: std::collections::BTreeMap<String, bool> = std::collections::BTreeMap::new();
    if include_ambient.0 || include_ambient.1 || include_ambient.2 {
        let user = lingxi_home.join("settings.json");
        let project = cwd.join(branding::DOT_DIR).join("settings.json");
        // Local overrides project and user entries before flag and managed policy.
        let mut paths = Vec::new();
        if include_ambient.0 {
            paths.push(user);
        }
        if include_ambient.1 {
            paths.push(project);
            paths.extend(
                additional_project_roots
                    .iter()
                    .map(|root| root.join(branding::DOT_DIR).join("settings.json")),
            );
        }
        if include_ambient.2 {
            paths.push(cwd.join(branding::DOT_DIR).join("settings.local.json"));
        }
        for path in paths {
            let Ok(raw) = tokio::fs::read_to_string(&path).await else {
                continue;
            };
            let Ok(source) = Utf16JsonProjection::parse(&raw) else {
                tracing::warn!(path = %path.display(), "skipping malformed settings.json for enabledPlugins");
                continue;
            };
            merge_enabled_plugins_source(&mut merged, &source);
        }
    }
    // Explicit `--settings` is trusted even when ambient settings are
    // suppressed. It has higher precedence than ambient files and lower than
    // managed policy, matching the canonical settings tier order.
    if let Some(settings) = flag_settings {
        if let Some(enabled) = settings.enabled_plugins.as_ref() {
            for (plugin, value) in enabled {
                let active = value
                    .as_bool()
                    .or_else(|| value.is_array().then_some(false));
                if let Some(active) = active {
                    merged.insert(plugin.clone(), active);
                }
            }
        }
    }

    // Managed policy is always eligible, including when restricted mode has
    // disabled all ambient file settings.
    if !managed_snapshot.read_failed() {
        if let Some(raw) = managed_snapshot.effective_json() {
            if let Ok(source) = Utf16JsonProjection::parse(&raw) {
                merge_enabled_plugins_source(&mut merged, &source);
            }
        }
    }
    merged
}

/// Read the merged `settings.pluginConfigs` scope (`plugin → {options,
/// mcpServers}`). Restricted sessions skip the user settings file, while the
/// explicit flagSettings and managed policy tiers remain eligible. This is the
/// composition-root READ that seeds
/// [`plugin::PluginManager::with_plugin_configs`]; malformed files / a missing
/// key degrade to an empty map (no persisted config), matching resilient boot.
async fn load_plugin_configs(
    lingxi_home: &std::path::Path,
    include_user: bool,
    flag_settings: Option<&lingxi_core::settings::SettingsJson>,
    managed_snapshot: &settings_watch::ManagedSettingsSnapshot,
) -> std::collections::HashMap<String, plugin::PluginUserConfig> {
    let mut merged: std::collections::HashMap<String, plugin::PluginUserConfig> =
        std::collections::HashMap::new();
    if include_user {
        let user = lingxi_home.join("settings.json");
        if let Ok(raw) = tokio::fs::read_to_string(&user).await {
            if let (Ok(typed), Ok(source)) = (
                serde_json::from_str::<lingxi_core::settings::SettingsJson>(&raw),
                Utf16JsonProjection::parse(&raw),
            ) {
                if typed.validate().is_ok() {
                    if let Ok(configs) = source.subprojection("/pluginConfigs") {
                        for (plugin, cfg) in
                            plugin::PluginUserConfig::from_plugin_configs_source(&configs)
                        {
                            merged.insert(plugin, cfg);
                        }
                    }
                }
            }
        }
    }
    if let Some(settings) = flag_settings {
        if let Some(configs) = settings.plugin_configs.as_ref() {
            for (plugin, cfg) in plugin::PluginUserConfig::from_plugin_configs_source(configs) {
                merged.insert(plugin, cfg);
            }
        }
    }
    if managed_snapshot.read_failed() {
        return std::collections::HashMap::new();
    }
    if let Some(raw) = managed_snapshot.effective_json() {
        if let (Ok(typed), Ok(source)) = (
            serde_json::from_str::<lingxi_core::settings::SettingsJson>(&raw),
            Utf16JsonProjection::parse(&raw),
        ) {
            if typed.validate().is_ok() {
                if let Ok(configs) = source.subprojection("/pluginConfigs") {
                    for (plugin, cfg) in
                        plugin::PluginUserConfig::from_plugin_configs_source(&configs)
                    {
                        merged.insert(plugin, cfg);
                    }
                }
            }
        }
    }
    merged
}

/// Read the managed-only enabled plugin names (name-part only) used to recover
/// org-policy provenance for plugin session telemetry.
fn load_managed_plugin_names(
    managed_snapshot: &settings_watch::ManagedSettingsSnapshot,
) -> std::collections::HashSet<String> {
    let mut managed = std::collections::HashSet::new();
    if managed_snapshot.read_failed() {
        return managed;
    }
    if let Some(raw) = managed_snapshot.effective_json() {
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(&raw) {
            if let Some(map) = json.get("enabledPlugins").and_then(|v| v.as_object()) {
                for (key, value) in map {
                    if !value.as_bool().unwrap_or(false) {
                        continue;
                    }
                    let name = key.split('@').next().unwrap_or(key);
                    if !name.is_empty() {
                        managed.insert(name.to_string());
                    }
                }
            }
        }
    }
    managed
}

/// The upstream security default is outermost on machines with managed
/// settings, unless policy explicitly supplies `prependPlugins`. In that
/// case the organization must name the built-in in the list. The 2.1.288
/// initializer accepts both its stable settings identity and the bundled ID.
fn sec_default_order_from_raw_tiers(raw_tiers: &[String]) -> Option<i64> {
    if raw_tiers.is_empty() {
        return None;
    }
    let mut explicit_prepend = None;
    for raw in raw_tiers {
        let Ok(serde_json::Value::Object(map)) = serde_json::from_str(raw) else {
            continue;
        };
        if let Some(ids) = map
            .get("prependPlugins")
            .and_then(serde_json::Value::as_array)
        {
            if let Some(ids) = ids
                .iter()
                .map(serde_json::Value::as_str)
                .collect::<Option<Vec<_>>>()
            {
                explicit_prepend = Some(
                    ids.iter()
                        .position(|id| {
                            matches!(*id, "sec-default@builtin" | "cc-plugin-sec-default@builtin")
                        })
                        .and_then(|index| i64::try_from(index).ok()),
                );
            }
        }
    }
    explicit_prepend.unwrap_or(Some(-1))
}

/// Exact managed `plugin@marketplace` Mod identities and tier order. A false
/// `enabledPlugins` value in a higher-priority managed tier removes that ID.
fn managed_mod_seats_from_raw_tiers(
    raw_tiers: impl IntoIterator<Item = String>,
) -> plugin::manager::ManagedModSeats {
    let mut seats = plugin::manager::ManagedModSeats::default();
    let mut enabled = std::collections::HashMap::new();
    for raw in raw_tiers {
        let Ok(serde_json::Value::Object(map)) = serde_json::from_str(&raw) else {
            continue;
        };
        if let Some(entries) = map
            .get("enabledPlugins")
            .and_then(|value| value.as_object())
        {
            for (identity, value) in entries {
                if let Some(active) = value.as_bool() {
                    enabled.insert(identity.clone(), active);
                }
            }
        }
        for (key, destination) in [
            ("prependPlugins", &mut seats.prepend),
            ("appendPlugins", &mut seats.append),
        ] {
            if let Some(ids) = map.get(key).and_then(|value| value.as_array()) {
                if let Some(ids) = ids
                    .iter()
                    .map(|value| value.as_str().map(ToOwned::to_owned))
                    .collect::<Option<Vec<_>>>()
                {
                    *destination = ids;
                }
            }
        }
    }
    seats.enabled = enabled
        .into_iter()
        .filter_map(|(identity, active)| active.then_some(identity))
        .collect();
    seats
}

#[cfg(test)]
mod managed_mod_seat_tests {
    use super::{managed_mod_seats_from_raw_tiers, sec_default_order_from_raw_tiers};

    #[test]
    fn later_managed_tiers_override_enabled_state_and_seat_lists() {
        let seats = managed_mod_seats_from_raw_tiers([
            r#"{"enabledPlugins":{"guard@org":true,"audit@org":true},"prependPlugins":["guard@org"]}"#.to_string(),
            r#"{"enabledPlugins":{"guard@org":false},"prependPlugins":[],"appendPlugins":["audit@org"]}"#.to_string(),
        ]);
        assert!(!seats.enabled.contains("guard@org"));
        assert!(seats.enabled.contains("audit@org"));
        assert!(seats.prepend.is_empty());
        assert_eq!(seats.append, ["audit@org"]);
    }

    #[test]
    fn security_default_follows_explicit_managed_prepend_list() {
        let managed = r#"{"enabledPlugins":{"guard@org":true}}"#.to_string();
        let raw = [managed.clone()];
        assert_eq!(
            sec_default_order_from_raw_tiers(&raw),
            Some(-1),
            "managed settings without an explicit list keep the default outermost placement"
        );
        assert_eq!(sec_default_order_from_raw_tiers(&[]), None);
        let explicit_empty = [managed.clone(), r#"{"prependPlugins":[]}"#.to_string()];
        assert_eq!(sec_default_order_from_raw_tiers(&explicit_empty), None);

        for id in ["sec-default@builtin", "cc-plugin-sec-default@builtin"] {
            let explicit = [
                managed.clone(),
                format!(r#"{{"prependPlugins":["guard@org","{id}"]}}"#),
            ];
            assert_eq!(
                sec_default_order_from_raw_tiers(&explicit),
                Some(1),
                "the 2.1.288 initializer recognizes {id}"
            );
        }
    }
}

/// Read the managed-only blocked marketplace policy (`blockedMarketplaces`),
/// last-write-wins across the managed tiers.
#[cfg(test)]
mod enabled_plugins_projection_tests {
    use super::merge_enabled_plugins_source;
    use lingxi_core::types::utf16_json::Utf16JsonProjection;
    use std::collections::BTreeMap;

    #[test]
    fn only_boolean_true_enables_and_later_source_values_replace_prior_tiers() {
        let mut enabled = BTreeMap::new();
        let lower = Utf16JsonProjection::parse(
            r#"{"enabledPlugins":{"empty@mkt":[],"range@mkt":["not-a-version-range"],"array_then_bool@mkt":["1"],"bool_then_array@mkt":false,"true_then_array@mkt":true,"false@mkt":false}}"#,
        )
        .unwrap();
        let later = Utf16JsonProjection::parse(
            r#"{"enabledPlugins":{"array_then_bool@mkt":false,"bool_then_array@mkt":[],"true_then_array@mkt":[],"false@mkt":false}}"#,
        )
        .unwrap();

        merge_enabled_plugins_source(&mut enabled, &lower);
        merge_enabled_plugins_source(&mut enabled, &later);

        assert_eq!(enabled.get("empty@mkt"), Some(&false));
        assert_eq!(enabled.get("range@mkt"), Some(&false));
        assert_eq!(enabled.get("array_then_bool@mkt"), Some(&false));
        assert_eq!(enabled.get("bool_then_array@mkt"), Some(&false));
        assert_eq!(enabled.get("true_then_array@mkt"), Some(&false));
        assert_eq!(enabled.get("false@mkt"), Some(&false));
        assert!(!enabled.contains_key("missing@mkt"));
    }

    #[test]
    fn array_source_keeps_exact_utf16_members_without_enabling_plugin() {
        let source =
            Utf16JsonProjection::parse(r#"{"enabledPlugins":{"surrogate@mkt":["\ud800"]}}"#)
                .unwrap();
        let mut enabled = BTreeMap::new();
        merge_enabled_plugins_source(&mut enabled, &source);

        assert_eq!(enabled.get("surrogate@mkt"), Some(&false));
        let raw_member = source
            .get_property("enabledPlugins")
            .unwrap()
            .get_property("surrogate@mkt")
            .unwrap()
            .get_index(0)
            .unwrap();
        assert_eq!(raw_member.code_units(), Some(&[0xd800][..]));
    }
}

fn load_blocked_marketplaces(
    managed_snapshot: &settings_watch::ManagedSettingsSnapshot,
) -> std::collections::HashSet<String> {
    let mut blocked = std::collections::HashSet::new();
    if managed_snapshot.read_failed() {
        return blocked;
    }
    if let Some(raw) = managed_snapshot.effective_json() {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) {
            if let Some(entries) = value.get("blockedMarketplaces").and_then(|v| v.as_array()) {
                blocked = entries
                    .iter()
                    .filter_map(|entry| entry.as_str())
                    .filter(|entry| !entry.is_empty())
                    .map(ToOwned::to_owned)
                    .collect();
            }
        }
    }
    blocked
}

/// Discover the set of plugins that should be active for the current session —
/// the shared body of both the startup bootstrap (§6.5) and the
/// `/reload-plugins` refresh ([`PluginRuntime::refresh`]). `ambient` resolves
/// the merged `enabledPlugins` allowlist against the on-disk plugin cache and
/// selects records for the current session context; `inline` appends any
/// explicit `--plugin-dir` session plugins. Returns `(id, manifest,
/// install_dir)` per plugin — exactly what [`plugin::PluginManager::enable`]
/// consumes.
async fn discover_plugin_set(
    ambient: bool,
    settings_scope: (bool, bool, bool),
    inline: bool,
    lingxi_home: &std::path::Path,
    cwd: &std::path::Path,
    discovery_context: &plugin::PluginDiscoveryContext,
    plugins_dir: &std::path::Path,
    cli_plugin_dirs: &[std::path::PathBuf],
    cli_plugin_dirs_no_mcp: &[std::path::PathBuf],
    additional_project_roots: &[std::path::PathBuf],
    restricted: bool,
    flag_settings: Option<&lingxi_core::settings::SettingsJson>,
    managed_snapshot: &settings_watch::ManagedSettingsSnapshot,
    analytics_bus: &Arc<telemetry::AnalyticsBus>,
) -> Vec<(
    lingxi_core::types::PluginId,
    plugin::PluginManifest,
    std::path::PathBuf,
)> {
    if managed_snapshot.read_failed() {
        tracing::warn!(
            "managed policy selection is incomplete; disabling plugin discovery until policy sources load"
        );
        return Vec::new();
    }
    let mut discovered = if ambient || restricted || flag_settings.is_some() {
        let enabled = load_enabled_plugins(
            lingxi_home,
            cwd,
            additional_project_roots,
            if ambient && !restricted {
                settings_scope
            } else {
                (false, false, false)
            },
            flag_settings,
            managed_snapshot,
        )
        .await;
        let d = plugin::discovery::discover_effective_plugins_with_bus(
            plugins_dir,
            &enabled,
            discovery_context,
            Some(analytics_bus),
        )
        .await;
        d
    } else {
        Vec::new()
    };
    if inline {
        discovered.extend(
            plugin::discovery::discover_session_plugin_dirs(
                cli_plugin_dirs,
                cli_plugin_dirs_no_mcp,
                Some(analytics_bus),
            )
            .await,
        );
    }
    discovered
}

/// Component tallies reported by [`PluginRuntime::refresh`], mirroring
/// claude-code's `RefreshActivePluginsResult` (`utils/plugins/refresh.ts`). The
/// CLI formats these into the `/reload-plugins` confirmation line.
#[derive(Debug, Default, Clone, Copy)]
pub struct PluginRefreshCounts {
    /// Plugins now live in the session (successfully enabled).
    pub enabled: usize,
    /// Slash-commands (claude-code labels these "skills") across enabled plugins.
    pub commands: usize,
    /// Agents contributed by enabled plugins.
    pub agents: usize,
    /// Hook matchers across enabled plugins.
    pub hooks: usize,
    /// Plugin MCP servers across enabled plugins.
    pub mcp: usize,
    /// Plugin LSP servers across enabled plugins.
    pub lsp: usize,
    /// Plugins that failed to (re)load during the refresh.
    pub errors: usize,
}

/// Composition-root implementation of the orchestrator's runtime root-refresh
/// seam. It owns the live command registry and a late-bound plugin runtime
/// because plugins are materialised after the orchestrator is constructed.
struct DesktopRepoRootReloader {
    registry: Arc<RwLock<CommandRegistry>>,
    workflow_command_snapshot: Arc<crate::workflow_catalog::WorkflowCommandSnapshot>,
    cwd: std::path::PathBuf,
    lingxi_home: std::path::PathBuf,
    managed_dir: Option<std::path::PathBuf>,
    home: std::path::PathBuf,
    safe_mode: bool,
    bare: bool,
    managed_only: bool,
    // Read-triggered roots contribute only directory Skills, never settings or commands.
    nested_skill_roots: RwLock<Vec<PathBuf>>,
    /// Host-owned extension roots captured from startup `--add-dir`. These
    /// remain part of skill discovery when a later runtime root is registered.
    native_skill_roots: Vec<std::path::PathBuf>,
    agent_catalog: Arc<RwLock<Vec<agent::AgentDefinition>>>,
    prompt_directory_capabilities: PromptDirectoryCapabilities,
    prompt_roots: RwLock<Vec<std::path::PathBuf>>,
    catalog_reload_lock: tokio::sync::Mutex<()>,
    reload_finalizer: OnceLock<command_api::builtins::reload_skills::PrepareReload>,
    registered_roots: Arc<RwLock<Vec<std::path::PathBuf>>>,
    plugin_runtime: Arc<RwLock<Option<Arc<PluginRuntime>>>>,
}

impl DesktopRepoRootReloader {
    fn new(
        registry: Arc<RwLock<CommandRegistry>>,
        cwd: std::path::PathBuf,
        lingxi_home: std::path::PathBuf,
        native_skill_roots: Vec<std::path::PathBuf>,
        safe_mode: bool,
        bare: bool,
        workflow_command_snapshot: Arc<crate::workflow_catalog::WorkflowCommandSnapshot>,
        agent_catalog: Arc<RwLock<Vec<agent::AgentDefinition>>>,
        prompt_directory_capabilities: PromptDirectoryCapabilities,
        initial_prompt_roots: Vec<std::path::PathBuf>,
    ) -> Self {
        Self {
            registry,
            workflow_command_snapshot,
            cwd,
            lingxi_home,
            managed_dir: Some(crate::desktop::settings_watch::managed_settings_dir()),
            home: dirs::home_dir().unwrap_or_else(|| std::path::PathBuf::from(".")),
            safe_mode,
            native_skill_roots,
            managed_only: false,
            nested_skill_roots: RwLock::new(Vec::new()),
            bare,
            agent_catalog,
            prompt_directory_capabilities,
            prompt_roots: RwLock::new(initial_prompt_roots),
            catalog_reload_lock: tokio::sync::Mutex::new(()),
            reload_finalizer: OnceLock::new(),
            registered_roots: Arc::new(RwLock::new(Vec::new())),
            plugin_runtime: Arc::new(RwLock::new(None)),
        }
    }

    fn with_managed_only(mut self, managed_only: bool) -> Self {
        self.managed_only = managed_only;
        self
    }

    fn registered_roots(&self) -> Arc<RwLock<Vec<std::path::PathBuf>>> {
        self.registered_roots.clone()
    }

    fn set_reload_finalizer(&self, finalizer: command_api::builtins::reload_skills::PrepareReload) {
        let _ = self.reload_finalizer.set(finalizer);
    }

    async fn set_plugin_runtime(&self, runtime: Option<Arc<PluginRuntime>>) {
        *self.plugin_runtime.write().await = runtime;
    }
}

#[async_trait::async_trait]
impl lingxi_core::host::RepoRootReloader for DesktopRepoRootReloader {
    async fn reload(
        &self,
        request: lingxi_core::host::RepoRootReloadRequest,
    ) -> lingxi_core::host::RepoRootReloadOutcome {
        let _catalog_reload = self.catalog_reload_lock.lock().await;
        {
            let mut roots = self.registered_roots.write().await;
            if !roots.contains(&request.root) {
                roots.push(request.root.clone());
            }
        }

        let mut outcome = lingxi_core::host::RepoRootReloadOutcome::default();
        if request.reload_skills {
            let dynamic_roots = self.registered_roots.read().await.clone();
            let prompt_roots = self.prompt_roots.read().await.clone();
            let mut additional_skill_dirs = self
                .native_skill_roots
                .iter()
                .chain(dynamic_roots.iter())
                .chain(prompt_roots.iter())
                .map(|root| {
                    permission_config::expand_trusted_dir(root, &self.cwd, Some(&self.home))
                        .join(branding::DOT_DIR)
                        .join("skills")
                })
                .fold(Vec::new(), |mut dirs, dir| {
                    if !dirs.contains(&dir) {
                        dirs.push(dir);
                    }
                    dirs
                });
            let command_dirs = additional_skill_dirs
                .iter()
                .filter_map(|dir| dir.parent().map(|parent| parent.join("commands")))
                .collect::<Vec<_>>();
            self.append_nested_skill_dirs(&mut additional_skill_dirs)
                .await;
            let handler = self.live_prompt_reload_handler(
                self.registry.clone(),
                &additional_skill_dirs,
                &command_dirs,
            );
            match parse_slash_command(&"/reload-skills".into()) {
                Some(_) => match handler.reload_configured().await {
                    CommandResult::Done { .. } => {
                        outcome.skills_reloaded = true;
                        self.registry
                            .write()
                            .await
                            .register_builtin_handler(Arc::new(handler));
                    }
                    _ => outcome
                        .errors
                        .push("skill catalog returned a non-terminal reload result".to_string()),
                },
                None => outcome
                    .errors
                    .push("internal /reload-skills command parse failed".to_string()),
            }
        }

        if request.reload_plugins {
            let runtime = self.plugin_runtime.read().await.clone();
            match runtime {
                Some(runtime) => {
                    let counts = runtime.refresh().await;
                    outcome.plugins_reloaded = true;
                    if counts.errors > 0 {
                        outcome.errors.push(format!(
                            "plugin catalog reloaded with {} component error(s)",
                            counts.errors
                        ));
                    }
                }
                None => outcome
                    .errors
                    .push("plugin catalog is disabled in this runtime".to_string()),
            }
        }
        if request.reload_skills || request.reload_plugins {
            self.workflow_command_snapshot.refresh().await;
        }
        outcome
    }
}

/// (`/reload-plugins`) The live plugin subsystem, retained past startup so the
/// interactive `/reload-plugins` command can apply pending enable/disable
/// changes to the RUNNING session without a restart — claude-code's
/// `refreshActivePlugins` (Layer-3 refresh). Holds the SAME [`plugin::PluginManager`]
/// the startup bootstrap materialised through (its registries are the shared
/// `Arc`s the orchestrator reads), plus the discovery ingredients, so `refresh`
/// re-reads `enabledPlugins` off disk and diffs it against what is loaded:
/// `disable()` for plugins turned off (drops their commands/hooks/MCP/LSP from
/// the live registries), and only if every unload succeeds `enable()` for
/// newly-on ones (re-materialises + live-dials MCP), plus a wholesale rebuild
/// of the plugin-agent catalog portion.
pub struct PluginRuntime {
    manager: Arc<plugin::PluginManager>,
    workflow_command_snapshot: Arc<crate::workflow_catalog::WorkflowCommandSnapshot>,
    load_order: RwLock<Vec<lingxi_core::types::PluginId>>,
    analytics_bus: Arc<telemetry::AnalyticsBus>,
    plugins_dir: std::path::PathBuf,
    home: std::path::PathBuf,
    cwd: std::path::PathBuf,
    session_cwd: Arc<SessionCwd>,
    cli_plugin_dirs: Vec<std::path::PathBuf>,
    cli_plugin_dirs_no_mcp: Vec<std::path::PathBuf>,
    additional_project_roots: Arc<RwLock<Vec<std::path::PathBuf>>>,
    ambient: bool,
    settings_scope: (bool, bool, bool),
    inline: bool,
    /// Session settings provenance. Restricted refreshes must not re-open
    /// ambient user/project/local plugin configuration.
    restricted: bool,
    flag_settings: Option<lingxi_core::settings::SettingsJson>,
    managed_policy_snapshot_cache: settings_watch::ManagedPolicySnapshotCache,
    refresh_lock: Arc<tokio::sync::Mutex<()>>,
}

impl PluginRuntime {
    /// Active manifests with explicit local directories in argv order, then
    /// the remaining plugins in their actual discovery/enable order.
    pub async fn loaded_plugins(&self) -> Vec<(plugin::PluginManifest, std::path::PathBuf)> {
        let _refresh_guard = self.refresh_lock.lock().await;
        let live: std::collections::HashSet<_> =
            self.manager.loaded_plugin_ids().await.into_iter().collect();
        let mut result = Vec::new();
        for id in self
            .load_order
            .read()
            .await
            .iter()
            .filter(|id| live.contains(*id))
        {
            if let Some(
                plugin::PluginState::Loaded {
                    manifest,
                    install_dir,
                    ..
                }
                | plugin::PluginState::DisablingFailed {
                    manifest,
                    install_dir,
                    ..
                },
            ) = self.manager.plugin_state(id).await
            {
                result.push((manifest, install_dir));
            }
        }
        // Stable sorting preserves discovery order for each category; it does
        // not manufacture an ordering for marketplace or builtin sources.
        result.sort_by_key(|(manifest, _)| {
            let Some(dir) = &manifest.components.inline_path else {
                return usize::MAX;
            };
            self.cli_plugin_dirs
                .iter()
                .chain(&self.cli_plugin_dirs_no_mcp)
                .position(|configured| {
                    dir.starts_with(configured)
                        || (!configured.is_absolute() && dir.starts_with(self.cwd.join(configured)))
                })
                .unwrap_or(usize::MAX - 1)
        });
        result
    }

    /// Re-read the on-disk enabled set and reconcile it into the live session.
    /// Returns the component tallies for the confirmation message. Best-effort
    /// on load failures, but conservative on unload failures: if any currently
    /// loaded plugin fails to disable, the refresh stops before enabling fresh
    /// targets so ownership does not overlap or partially duplicate.
    pub async fn refresh(&self) -> PluginRefreshCounts {
        let _refresh_guard = self.refresh_lock.lock().await;
        let managed_snapshot = settings_watch::managed_settings_snapshot_for_cache(
            &self.managed_policy_snapshot_cache,
        )
        .await;
        let plugin_configs = load_plugin_configs(
            &self.home,
            !self.restricted && self.settings_scope.0,
            self.flag_settings.as_ref(),
            &managed_snapshot,
        )
        .await;
        let blocked_marketplaces = load_blocked_marketplaces(&managed_snapshot);
        let managed_plugin_names = load_managed_plugin_names(&managed_snapshot);
        let managed_tiers = managed_snapshot
            .effective_json()
            .into_iter()
            .collect::<Vec<_>>();
        self.manager
            .replace_runtime_refresh_state(
                plugin_configs,
                blocked_marketplaces,
                managed_plugin_names,
                sec_default_order_from_raw_tiers(&managed_tiers),
                managed_mod_seats_from_raw_tiers(managed_tiers),
            )
            .await;
        // (1) The fresh target set from disk + settings.
        let additional_project_roots = self.additional_project_roots.read().await.clone();
        let (cwd, _) = self.session_cwd.snapshot();
        let discovery_context = plugin::PluginDiscoveryContext::new(
            cwd.clone(),
            permission::set_cwd::project_root_of(&cwd).unwrap_or_else(|| cwd.clone()),
            self.manager.archive_session(),
        );
        let target = discover_plugin_set(
            self.ambient,
            self.settings_scope,
            self.inline,
            &self.home,
            &cwd,
            &discovery_context,
            &self.plugins_dir,
            &self.cli_plugin_dirs,
            &self.cli_plugin_dirs_no_mcp,
            &additional_project_roots,
            self.restricted,
            self.flag_settings.as_ref(),
            &managed_snapshot,
            &self.analytics_bus,
        )
        .await;

        // (2) Unload every currently-loaded plugin. A reload re-reads the WHOLE
        //     enabled set from disk (claude-code `clearAllCaches` +
        //     `loadAllPlugins`), and `discover_plugin_set` mints a fresh
        //     `PluginId` per discovery (`load_plugin_from_path`), so the reloaded
        //     set never aliases the old ids — disabling all here, then enabling
        //     the fresh target below, is the full swap. This also picks up
        //     edited-in-place plugin files, matching cc's full reload.
        let mut counts = PluginRefreshCounts::default();
        for id in self.manager.loaded_plugin_ids().await {
            if let Err(error) = self.manager.disable(&id).await {
                counts.errors += 1;
                tracing::warn!(
                    error = %error,
                    plugin_id = %id,
                    "/reload-plugins: plugin failed to disable; aborting enable phase"
                );
            }
        }
        if counts.errors > 0 {
            self.workflow_command_snapshot.refresh().await;
            return counts;
        }
        self.load_order.write().await.clear();

        // (3) Enable each target plugin. The manager validates agent privileges
        //     before materialising every component into the shared registries.
        for (id, manifest, dir) in target {
            // Tally BEFORE `manifest` moves into `enable`.
            let c = &manifest.components;
            let this = (
                c.commands.len() + c.skills.len(),
                c.agents.len(),
                c.hooks.len(),
                c.lsp_servers.len(),
            );
            match self.manager.enable(&id, manifest, dir).await {
                Ok(()) => {
                    self.load_order.write().await.push(id);
                    counts.enabled += 1;
                    counts.commands += this.0;
                    counts.agents += this.1;
                    counts.hooks += this.2;
                    counts.lsp += this.3;
                }
                Err(e) => {
                    counts.errors += 1;
                    tracing::warn!(error = %e, "/reload-plugins: plugin failed to load");
                }
            }
        }
        counts.mcp = self.manager.registered_plugin_mcp_count().await;
        self.workflow_command_snapshot.refresh().await;
        counts
    }
}

/// Oracle `W$s`: collection watch is on unless
/// `CLAUDE_CODE_PLUGIN_DIR_WATCH=false`.
fn plugin_dir_watch_enabled() -> bool {
    match std::env::var("CLAUDE_CODE_PLUGIN_DIR_WATCH") {
        Ok(value) if value == "0" || value.eq_ignore_ascii_case("false") => false,
        _ => true,
    }
}

async fn cli_plugin_dir_collection_snapshot(
    paths: &[std::path::PathBuf],
) -> Vec<(std::path::PathBuf, Vec<String>)> {
    let mut out = Vec::new();
    for path in paths {
        let Ok(canonical) = tokio::fs::canonicalize(path).await else {
            continue;
        };
        if let Some(children) = plugin::cli_plugin_dir_collection_children(&canonical).await {
            out.push((canonical, children));
        }
    }
    out.sort_by(|left, right| left.0.cmp(&right.0));
    out
}

/// Oracle `watchCollections`: when `--plugin-dir` is a folder of plugins,
/// children added or removed while running reload the live plugin set.
fn spawn_cli_plugin_dir_collection_watch(runtime: Arc<PluginRuntime>) {
    tokio::spawn(async move {
        let paths: Vec<_> = runtime
            .cli_plugin_dirs
            .iter()
            .chain(&runtime.cli_plugin_dirs_no_mcp)
            .cloned()
            .collect();
        let mut snapshot = cli_plugin_dir_collection_snapshot(&paths).await;
        let mut interval = tokio::time::interval(std::time::Duration::from_millis(250));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            let next = cli_plugin_dir_collection_snapshot(&paths).await;
            if next != snapshot {
                snapshot = next;
                let _ = runtime.refresh().await;
            }
        }
    });
}

/// SKILLLIST.1: `CommandRegistry`-backed skill-listing provider for the per-turn
/// `skill_listing` system-reminder. Reads the shared registry lazily at turn time
/// and applies the TS `getSkillToolCommands` eligibility filter
/// (`commands.ts:565-583`): model-invocable prompt skills, excluding builtins,
/// keeping bundled/skills/deprecated-dir entries plus any with a user-specified
/// description or `whenToUse`.
/// Collects the `system_message` of each completed background (`async`) hook so
/// the orchestrator's per-turn `async_hook_response` reminder can fold them into
/// the next turn (claude-code `getAsyncHookResponseAttachments`). CONSUME-ONCE:
/// [`AsyncHookResponseProvider::take_pending_responses`] drains the buffer
/// (mirrors TS `removeDeliveredAsyncHooks`). A plain `std::sync::Mutex` — every
/// critical section is a brief push / `mem::take`, never held across an `await`.
struct PendingAsyncHookResponse {
    response: orchestrator::prompt::async_hook_response::AsyncHookResponse,
    publication_guard: Option<Arc<dyn hooks::attachment::HookPublicationGuard>>,
}

#[derive(Clone, Default)]
struct AsyncHookResponseBuffer {
    responses: Arc<std::sync::Mutex<Vec<PendingAsyncHookResponse>>>,
    rewake_target: Arc<std::sync::OnceLock<std::sync::Weak<dyn OrchestratorHandle>>>,
    pending_rewakes: Arc<std::sync::Mutex<Vec<Option<lingxi_core::host::CancellationToken>>>>,
}

struct DeferredDesktopStartup {
    async_hook_responses: AsyncHookResponseBuffer,
    sdk_mcp_configs: Vec<mcp::McpServerConfig>,
    mcp_tool_context: tool_api::BuiltinToolContext,
}

struct PendingForkHistory {
    messages: Vec<session::jsonl::JsonlMessage>,
    next: usize,
    prompt_id: Option<String>,
}

impl PendingForkHistory {
    async fn flush(
        &mut self,
        writer: &session::JsonlWriter,
        session_id: &str,
        prompt_id: &str,
    ) -> Result<(), String> {
        while let Some(message) = self.messages.get(self.next) {
            let mut message = message.clone();
            message.session_id = session_id.to_owned();
            if message.message_type == "user" {
                message.prompt_id = Some(prompt_id.to_owned());
            }
            writer
                .append_native_message_once(&message)
                .await
                .map_err(|error| error.to_string())?;
            self.next += 1;
        }
        Ok(())
    }
}

#[cfg(test)]
mod pending_fork_history_tests {
    use super::*;

    #[tokio::test]
    async fn inherited_rows_replay_in_chain_order_exactly_once_with_current_prompt_identity() {
        let directory = tempfile::tempdir().unwrap();
        let source_id = "11111111-2222-3333-4444-555555555555";
        let first = r#"{"parentUuid":null,"isSidechain":false,"promptId":"old","type":"user","message":{"role":"user","content":{"\ud800":"\udc00"}},"uuid":"first","timestamp":"2026-10-07T00:00:00.000Z","cwd":"/source","sessionId":"11111111-2222-3333-4444-555555555555","version":"test"}"#;
        let second = serde_json::json!({
            "parentUuid":"first", "isSidechain":false, "promptId":"old", "type":"user",
            "message":{"role":"user","content":"follow-up"}, "uuid":"second",
            "timestamp":"2026-10-07T00:00:01.000Z", "cwd":"/source", "sessionId":source_id, "version":"test",
        });
        let original = format!("{second}\n{first}\n");
        let source_path = directory.path().join("source.jsonl");
        tokio::fs::write(&source_path, &original).await.unwrap();
        let loaded = session::jsonl::route_lines(&original);
        let (messages, _) = session::jsonl::build_conversation_chain(&loaded, source_id);
        let target_id = lingxi_core::types::SessionId::new();
        let target_path = directory.path().join("fork.jsonl");
        std::fs::create_dir(directory.path().join("ledger")).unwrap();
        let writer = session::JsonlWriter::new(
            target_path.clone(),
            Arc::new(platform::DesktopFileSystem::new(
                directory.path().to_path_buf(),
            )),
        )
        .with_durable_lock(Arc::new(
            session::jsonl::DurableTranscriptWriter::open(directory.path().join("ledger")).unwrap(),
        ));
        writer
            .activate_session_target(
                target_id,
                target_path.clone(),
                directory.path().to_path_buf(),
            )
            .unwrap();
        let mut pending = PendingForkHistory {
            messages: messages.clone(),
            next: 0,
            prompt_id: Some("current".into()),
        };
        pending
            .flush(&writer, &target_id.as_uuid().to_string(), "current")
            .await
            .unwrap();
        // A new waiter replaying the same descriptor after an uncertain ack
        // uses the same ordinary UUID-only transaction, never duplicates rows.
        let mut retry = PendingForkHistory {
            messages,
            next: 0,
            prompt_id: Some("current".into()),
        };
        retry
            .flush(&writer, &target_id.as_uuid().to_string(), "current")
            .await
            .unwrap();
        let copied = tokio::fs::read_to_string(&target_path).await.unwrap();
        let loaded = session::jsonl::route_lines(&copied);
        assert_eq!(loaded.messages_in_order.len(), 2);
        assert_eq!(loaded.messages_in_order[0].uuid, "first");
        assert_eq!(
            loaded.messages_in_order[1].parent_uuid.as_deref(),
            Some("first")
        );
        assert!(loaded
            .messages_in_order
            .iter()
            .all(|row| row.prompt_id.as_deref() == Some("current")
                && row.session_id == target_id.as_uuid().to_string()));
        assert!(copied.contains(r#""\ud800":"\udc00""#));
        assert!(!copied.contains("forkedFrom"));
        assert!(!copied.contains("deliveryId"));
        assert_eq!(
            tokio::fs::read_to_string(source_path).await.unwrap(),
            original
        );
    }
}

async fn activate_startup_producers(
    orchestrator: &Arc<ConversationOrchestrator>,
    buffer: &AsyncHookResponseBuffer,
) {
    orchestrator.set_main_report_waker(Arc::new(
        crate::main_report_waker::DirectMainReportWaker::new(orchestrator),
    ));
    if let Err(error) = orchestrator.recover_main_reports().await {
        tracing::warn!(%error, "could not recover admitted subagent reports");
    }
    buffer.attach_rewake_target(orchestrator);
}

impl AsyncHookResponseBuffer {
    fn push(
        &self,
        text: hooks::ExactHookText,
        hook_event: Option<String>,
        publication_guard: Option<Arc<dyn hooks::attachment::HookPublicationGuard>>,
    ) {
        if let Ok(mut v) = self.responses.lock() {
            v.push(PendingAsyncHookResponse {
                response: orchestrator::prompt::async_hook_response::AsyncHookResponse {
                    text,
                    hook_event,
                    publication_guard: None,
                },
                publication_guard,
            });
        }
    }

    fn attach_rewake_target(&self, orchestrator: &Arc<ConversationOrchestrator>) {
        let target: Arc<dyn OrchestratorHandle> = orchestrator.clone();
        self.attach_rewake_handle(&target);
    }

    fn attach_rewake_handle(&self, target: &Arc<dyn OrchestratorHandle>) {
        let pending = {
            let mut pending = self
                .pending_rewakes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let _ = self.rewake_target.set(Arc::downgrade(target));
            std::mem::take(&mut *pending)
        };
        for generation_cancel in pending {
            self.schedule_rewake(generation_cancel);
        }
    }

    fn schedule_rewake(&self, generation_cancel: Option<lingxi_core::host::CancellationToken>) {
        if generation_cancel
            .as_ref()
            .is_some_and(|cancel| cancel.is_cancelled())
        {
            return;
        }
        let target = {
            let mut pending = self
                .pending_rewakes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match self.rewake_target.get().and_then(std::sync::Weak::upgrade) {
                Some(target) => target,
                None if self.rewake_target.get().is_none() => {
                    pending.push(generation_cancel);
                    return;
                }
                None => return,
            }
        };
        tokio::spawn(async move {
            if let Err(error) = target.run_async_hook_rewake(generation_cancel).await {
                tracing::warn!(error = %error, "async hook re-wake turn failed");
            }
        });
    }
}

#[async_trait::async_trait]
impl orchestrator::prompt::async_hook_response::AsyncHookResponseProvider
    for AsyncHookResponseBuffer
{
    async fn take_pending_responses(&self) -> Vec<hooks::ExactHookText> {
        self.responses
            .lock()
            .map(|mut v| std::mem::take(&mut *v))
            .unwrap_or_default()
            .into_iter()
            .filter(|pending| {
                pending
                    .publication_guard
                    .as_ref()
                    .is_none_or(|guard| guard.is_current())
            })
            .map(|pending| pending.response.text)
            .collect()
    }

    async fn take_pending_with_events(
        &self,
    ) -> Vec<orchestrator::prompt::async_hook_response::AsyncHookResponse> {
        self.responses
            .lock()
            .map(|mut v| std::mem::take(&mut *v))
            .unwrap_or_default()
            .into_iter()
            .filter(|pending| {
                pending
                    .publication_guard
                    .as_ref()
                    .is_none_or(|guard| guard.is_current())
            })
            .map(
                |pending| orchestrator::prompt::async_hook_response::AsyncHookResponse {
                    text: pending.response.text,
                    hook_event: pending.response.hook_event,
                    publication_guard: pending.publication_guard,
                },
            )
            .collect()
    }
}

#[cfg(test)]
mod async_hook_response_buffer_tests {
    use super::*;
    use orchestrator::prompt::async_hook_response::AsyncHookResponseProvider;
    use std::future::Future;
    use std::pin::Pin;

    struct TestPublicationGuard(lingxi_core::host::CancellationToken);

    impl hooks::attachment::HookPublicationGuard for TestPublicationGuard {
        fn is_current(&self) -> bool {
            !self.0.is_cancelled()
        }

        fn generation_cancellation_token(&self) -> Option<lingxi_core::host::CancellationToken> {
            Some(self.0.clone())
        }

        fn publish_if_current<'a>(
            &'a self,
            publication: Pin<Box<dyn Future<Output = ()> + Send + 'a>>,
        ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
            let root = self.0.clone();
            Box::pin(async move {
                if root.is_cancelled() {
                    return false;
                }
                publication.await;
                true
            })
        }

        fn commit_if_current<'a>(
            &'a self,
            mutation: Pin<Box<dyn Future<Output = ()> + Send + 'a>>,
        ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
            self.publish_if_current(mutation)
        }
    }

    #[tokio::test]
    async fn startup_rewakes_wait_for_the_initialized_target() {
        let buffer = AsyncHookResponseBuffer::default();
        let canceled = lingxi_core::host::CancellationToken::new();
        let live = lingxi_core::host::CancellationToken::new();
        buffer.schedule_rewake(Some(canceled.clone()));
        buffer.schedule_rewake(Some(live.clone()));
        buffer.schedule_rewake(None);
        assert_eq!(buffer.pending_rewakes.lock().unwrap().len(), 3);
        canceled.cancel();

        let target: Arc<dyn OrchestratorHandle> =
            Arc::new(orchestrator::test_support::MockOrchestratorHandle::default());
        buffer.attach_rewake_handle(&target);
        assert!(buffer.pending_rewakes.lock().unwrap().is_empty());
        assert!(buffer
            .rewake_target
            .get()
            .and_then(std::sync::Weak::upgrade)
            .is_some());
        buffer.schedule_rewake(None);
        assert!(buffer.pending_rewakes.lock().unwrap().is_empty());
        tokio::task::yield_now().await;
    }

    #[tokio::test]
    async fn queued_completion_is_rejected_after_reset_with_live_control() {
        let buffer = AsyncHookResponseBuffer::default();
        let stale_root = lingxi_core::host::CancellationToken::new();
        let stale_guard: Arc<dyn hooks::attachment::HookPublicationGuard> =
            Arc::new(TestPublicationGuard(stale_root.clone()));
        buffer.push(
            "old generation".into(),
            Some("PostToolUse".into()),
            Some(stale_guard),
        );

        // Reset happens after the result entered the process buffer but before
        // the next prompt consumes it.
        stale_root.cancel();
        assert!(
            buffer.take_pending_with_events().await.is_empty(),
            "a buffered old-generation hook result must not reach a new prompt"
        );

        let live_guard: Arc<dyn hooks::attachment::HookPublicationGuard> = Arc::new(
            TestPublicationGuard(lingxi_core::host::CancellationToken::new()),
        );
        buffer.push(
            "current generation".into(),
            Some("PostToolUse".into()),
            Some(live_guard),
        );
        let live = buffer.take_pending_with_events().await;
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].text.display, "current generation");
        assert_eq!(live[0].hook_event.as_deref(), Some("PostToolUse"));
    }
}

fn has_native_main_query_source(query_source: &str) -> bool {
    query_source == orchestrator::QUERY_SOURCE_REPL_MAIN_THREAD
        || query_source.starts_with(&format!(
            "{}:outputStyle:",
            orchestrator::QUERY_SOURCE_REPL_MAIN_THREAD
        ))
}

fn native_tool_pool_refresh_callback_for(
    query_source: &str,
    agent_context: lingxi_core::host::NativeSettingsAgentContext,
) -> Option<bool> {
    if !has_native_main_query_source(query_source) {
        return None;
    }
    match agent_context {
        lingxi_core::host::NativeSettingsAgentContext::Main => Some(true),
        lingxi_core::host::NativeSettingsAgentContext::Teammate
        | lingxi_core::host::NativeSettingsAgentContext::Subagent { .. } => Some(false),
    }
}

#[cfg(test)]
#[test]
fn native_main_refresh_source_includes_output_style_suffixes_only() {
    assert!(has_native_main_query_source(
        orchestrator::QUERY_SOURCE_REPL_MAIN_THREAD
    ));
    assert!(has_native_main_query_source(&format!(
        "{}:outputStyle:custom",
        orchestrator::QUERY_SOURCE_REPL_MAIN_THREAD
    )));
    assert!(!has_native_main_query_source("repl_main_thread_custom"));
    assert!(!has_native_main_query_source("repl_main_thread:resume"));
    assert!(!has_native_main_query_source(
        orchestrator::QUERY_SOURCE_SDK
    ));

    let custom_style = format!(
        "{}:outputStyle:custom",
        orchestrator::QUERY_SOURCE_REPL_MAIN_THREAD
    );
    assert_eq!(
        native_tool_pool_refresh_callback_for(
            &custom_style,
            lingxi_core::host::NativeSettingsAgentContext::Main,
        ),
        Some(true)
    );
    assert_eq!(
        native_tool_pool_refresh_callback_for(
            &custom_style,
            lingxi_core::host::NativeSettingsAgentContext::Subagent {
                is_main_session: false,
            },
        ),
        Some(false)
    );
}

fn registry_skill_listing_provider(
    registry: Arc<RwLock<CommandRegistry>>,
    read_file_state: tool_api::read_file_state::ReadFileStateMap,
    include_code_review_suggestion: Arc<
        dyn Fn() -> Result<bool, lingxi_core::settings::SettingsError> + Send + Sync,
    >,
) -> Arc<dyn orchestrator::prompt::skill_listing::SkillListingProvider> {
    registry_skill_listing_provider_with_sources(
        registry,
        read_file_state,
        include_code_review_suggestion,
        Arc::new(|| Ok(NativeSkillListingSettings::default())),
        Arc::new(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))),
        None,
        None,
    )
}

fn registry_skill_listing_provider_for_desktop(
    registry: Arc<RwLock<CommandRegistry>>,
    read_file_state: tool_api::read_file_state::ReadFileStateMap,
    include_code_review_suggestion: Arc<
        dyn Fn() -> Result<bool, lingxi_core::settings::SettingsError> + Send + Sync,
    >,
    cfg: DesktopConfig,
    session_cwd: Arc<SessionCwd>,
    settings_loader: NativeSkillListingSettingsLoader,
    command_snapshot_provider: command_api::CommandSnapshotProvider,
) -> Arc<dyn orchestrator::prompt::skill_listing::SkillListingProvider> {
    let cwd_source = session_cwd.clone();
    let cwd_provider: Arc<dyn Fn() -> PathBuf + Send + Sync> =
        { Arc::new(move || cwd_source.cwd()) };
    registry_skill_listing_provider_with_sources(
        registry,
        read_file_state,
        include_code_review_suggestion,
        settings_loader,
        cwd_provider,
        Some(cfg.lingxi_home.clone()),
        Some(command_snapshot_provider),
    )
}

type NativeSkillListingSettingsLoader = Arc<
    dyn Fn() -> Result<NativeSkillListingSettings, lingxi_core::settings::SettingsError>
        + Send
        + Sync,
>;

fn native_skill_listing_settings_loader_for_desktop(
    cfg: DesktopConfig,
    session_cwd: Arc<SessionCwd>,
) -> NativeSkillListingSettingsLoader {
    Arc::new(move || load_native_skill_listing_settings(&cfg, &session_cwd.cwd()))
}

#[derive(Clone, Default)]
struct NativeSkillListingSettings {
    base: Option<lingxi_core::settings::SkillOverrides>,
    /// Admitted local managed-settings files. This is the reachable managed
    /// policy source here; Native may compose additional parent/remote/MDM
    /// policySettings inputs that this host does not currently expose.
    policy: Option<lingxi_core::settings::SkillOverrides>,
    flag: Option<lingxi_core::settings::SkillOverrides>,
    disable_bundled_skills: bool,
    /// Resolved local `allow_bundled_skills` verdict when one is available.
    /// `None` uses Native's local cold-cache default (`onCacheMiss: "allow"`).
    allow_bundled_skills: Option<bool>,
    /// `None` means no remembered-core names are available; `Some(None)`
    /// means the resolved verdict has a nullish list and Native falls back
    /// to its fixed remembered-core catalog. `Some(Some(...))` is the
    /// actual remembered list. The cold-cache allow default does not consult
    /// this list; it matters only for an explicit non-allow verdict.
    policy_remembered_core_skills:
        Option<Option<Vec<lingxi_core::types::utf16_json::Utf16JsonProjection>>>,
    budget: orchestrator::prompt::skill_listing::SkillListingBudgetSettings,
}

/// One current settings snapshot used by non-interactive command projections.
/// The loader remains on `DesktopRuntime`, so each init frame sees current
/// settings and the current session cwd without duplicating source resolution.
pub(crate) struct CommandVisibilitySnapshot {
    settings: NativeSkillListingSettings,
}

impl CommandVisibilitySnapshot {
    /// Native 2.1.295 `lC(e)` (main chunk local offset 395601, absolute byte
    /// 194843455): local rows consult only the merged exact-key
    /// `auto-mode-setup` override; other local/non-prompt rows stay visible.
    /// Prompt rows use the shared listing-mode resolver, while plugin prompts
    /// stay visible regardless of skill overrides. `userInvocable` remains a
    /// separate predicate for the init projection.
    pub(crate) fn command_is_off(&self, command: &command_api::model::SlashCommand) -> bool {
        use command_api::NativeCommandType;
        use lingxi_core::settings::SkillOverride;

        match command.native_type {
            Some(NativeCommandType::Local | NativeCommandType::LocalJsx) => {
                let Some(name_units) = command.name.string_units("") else {
                    return false;
                };
                if !name_units
                    .iter()
                    .copied()
                    .eq("auto-mode-setup".encode_utf16())
                {
                    return false;
                }
                self.settings
                    .base
                    .as_ref()
                    .and_then(|overrides| overrides.get_units(&name_units))
                    == Some(SkillOverride::Off)
            }
            Some(NativeCommandType::Prompt)
                if command.source == command_api::CommandSource::Plugin =>
            {
                false
            }
            Some(NativeCommandType::Prompt) => {
                let entry = native_skill_listing_entry_for_command(command, 0.0);
                self.settings.listing_mode_for_command(command, &entry) == SkillOverride::Off
            }
            None => false,
        }
    }
}

fn native_skill_listing_entry_for_command(
    command: &command_api::model::SlashCommand,
    priority: f64,
) -> orchestrator::prompt::skill_listing::SkillListingEntry {
    orchestrator::prompt::skill_listing::SkillListingEntry {
        name: command.name.clone(),
        display_name: command.name.clone(),
        user_facing_name: command.user_facing_name.clone(),
        unqualified_name: command.unqualified_name.clone(),
        is_synced_skill: command.loaded_from.as_deref() == Some("syncedSkills"),
        bare_name_reserved: command.bare_name_reserved,
        aliases: command.aliases.clone(),
        source: command.native_source.clone(),
        plugin_name: command.plugin_name.clone(),
        description: command.description.clone(),
        when_to_use: command.when_to_use.clone().map(Into::into),
        is_bundled_prompt: command.is_prompt()
            && command.source == command_api::CommandSource::Bundled,
        is_name_only: false,
        priority,
    }
}

impl NativeSkillListingSettings {
    fn listing_mode_for_command(
        &self,
        command: &command_api::model::SlashCommand,
        entry: &orchestrator::prompt::skill_listing::SkillListingEntry,
    ) -> lingxi_core::settings::SkillOverride {
        let override_value = orchestrator::prompt::skill_listing::native_skill_override(
            entry,
            self.base.as_ref(),
            self.policy.as_ref(),
            self.flag.as_ref(),
        );
        let no_verdict_remembered_core_skills: [lingxi_core::types::utf16_json::Utf16JsonProjection;
            0] = [];
        let remembered_core_skills = self
            .policy_remembered_core_skills
            .as_ref()
            .map(|remembered| remembered.as_deref())
            .unwrap_or(Some(&no_verdict_remembered_core_skills[..]));
        let builtin_gate_active = command.is_prompt()
            && (command.source == command_api::CommandSource::Builtin
                || (command.source == command_api::CommandSource::Bundled
                    && command.loaded_from.as_deref() != Some("syncedSkills")
                    && crate::bundled_skills_policy::bundled_skills_disabled(
                        self.disable_bundled_skills,
                    )))
            && orchestrator::prompt::skill_listing::native_builtin_skill_gate_active(
                &entry.name,
                crate::bundled_skills_policy::bundled_skills_disabled(self.disable_bundled_skills),
                crate::bundled_skills_policy::local_policy_allows_bundled_skills(
                    self.allow_bundled_skills,
                ),
                remembered_core_skills,
            );
        orchestrator::prompt::skill_listing::native_skill_listing_mode(
            override_value,
            command.source == command_api::CommandSource::Plugin,
            builtin_gate_active,
        )
    }
}

fn load_native_skill_listing_settings(
    cfg: &DesktopConfig,
    cwd: &Path,
) -> Result<NativeSkillListingSettings, lingxi_core::settings::SettingsError> {
    use lingxi_core::settings::tracer::Source;

    let env = std::env::vars().collect::<BTreeMap<_, _>>();
    let managed_snapshot = settings_watch::managed_settings_snapshot_sync(cfg).ok_or(
        lingxi_core::settings::SettingsError::SourceUnavailable("managed policy snapshot"),
    )?;
    let cli_source = cfg.flag_settings_source.clone().or_else(|| {
        cfg.flag_settings
            .as_ref()
            .and_then(|settings| serde_json::to_string(settings).ok())
    });
    let (include_user, include_project) = if cfg.restricted {
        (false, false)
    } else {
        cfg.setting_source_scope
    };
    let stack = lingxi_core::settings::Settings::load_raw_layer_stack_from_user_path(
        lingxi_core::settings::LoadInputs {
            env: &env,
            project_dir: cwd,
            defaults: lingxi_core::settings::SettingsJson::default(),
        },
        lingxi_core::settings::FileLayerScope {
            include_user,
            include_project,
            include_local: cfg.local_settings_enabled(),
        },
        lingxi_core::settings::RawSupplementalLayers {
            cli_layer: cli_source.as_deref(),
            managed_policy: Some(&managed_snapshot.selection),
        },
        Some(&cfg.lingxi_home.join("settings.json")),
    )?;

    let admitted = stack.admitted_typed_layers();
    let mut policy = lingxi_core::settings::SettingsJson::default();
    let mut flag = lingxi_core::settings::SettingsJson::default();
    let mut effective = lingxi_core::settings::SettingsJson::default();
    for layer in admitted {
        effective = lingxi_core::settings::merger::merge(effective, layer.settings.clone())?;
        match layer.source {
            Source::Cli => {
                flag = lingxi_core::settings::merger::merge(flag, layer.settings)?;
            }
            Source::Managed => {
                policy = lingxi_core::settings::merger::merge(policy, layer.settings)?;
            }
            Source::Defaults | Source::User | Source::Project | Source::Local | Source::Env => {}
        }
    }

    Ok(NativeSkillListingSettings {
        // Native cte starts from ft().skillOverrides, the fully merged
        // settings snapshot, then layers policySettings and flagSettings as
        // their own alias/rank inputs below.
        base: effective.skill_overrides.clone(),
        policy: policy.skill_overrides,
        flag: flag.skill_overrides,
        disable_bundled_skills: effective.disable_bundled_skills.unwrap_or(false),
        allow_bundled_skills: None,
        policy_remembered_core_skills: None,
        budget: orchestrator::prompt::skill_listing::SkillListingBudgetSettings {
            budget_fraction: effective.skill_listing_budget_fraction,
            max_desc_chars: effective.skill_listing_max_desc_chars,
        },
    })
}

fn registry_skill_listing_provider_with_sources(
    registry: Arc<RwLock<CommandRegistry>>,
    read_file_state: tool_api::read_file_state::ReadFileStateMap,
    include_code_review_suggestion: Arc<
        dyn Fn() -> Result<bool, lingxi_core::settings::SettingsError> + Send + Sync,
    >,
    settings_loader: Arc<
        dyn Fn() -> Result<NativeSkillListingSettings, lingxi_core::settings::SettingsError>
            + Send
            + Sync,
    >,
    cwd_provider: Arc<dyn Fn() -> PathBuf + Send + Sync>,
    skill_usage_home: Option<PathBuf>,
    command_snapshot_provider: Option<command_api::CommandSnapshotProvider>,
) -> Arc<dyn orchestrator::prompt::skill_listing::SkillListingProvider> {
    // Conditional-skill activation is SESSION state, not per-listing: once a
    // touched file has revealed a skill, a later turn whose touched set no
    // longer names that file must not hide it again.
    let conditional = Arc::new(std::sync::Mutex::new(skill::ConditionalSkills::new()));
    let precommit_registry = registry.clone();
    let precommit_snapshot_provider = command_snapshot_provider.clone();
    let provider = orchestrator::prompt::skill_listing::LazySkillListingProvider::new(move || {
        let registry = registry.clone();
        let conditional = conditional.clone();
        let read_file_state = read_file_state.clone();
        let settings_loader = settings_loader.clone();
        let cwd_provider = cwd_provider.clone();
        let skill_usage_home = skill_usage_home.clone();
        let command_snapshot_provider = command_snapshot_provider.clone();
        async move {
            if let Some(provider) = &command_snapshot_provider {
                provider().await;
            }
            use command_api::CommandSource;
            use lingxi_core::settings::SkillOverride;
            let settings = settings_loader()?;
            let usage = skill_usage_home.as_deref().and_then(|home| {
                command_api::skill_usage::SkillUsageSnapshot::read(home)
                        .map_err(|error| {
                            tracing::debug!(%error, "could not load skill listing usage scores")
                        })
                        .ok()
            });
            // The read-state map is an LRU with a 100-entry cap, so a
            // touched path can be evicted. That is exactly why activation is
            // remembered rather than recomputed: a skill the model has been
            // shown must not vanish because its file aged out.
            let touched = read_file_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .skill_paths();
            let root = cwd_provider();
            let reg = registry.read().await;
            let commands = reg
                .native_source_ordered_commands()
                .into_iter()
                // Native applies the command's current enabled predicate
                // before constructing either the invocation list or its
                // name-resolution catalog.
                .filter(|command| command.is_enabled)
                .collect::<Vec<_>>();
            let full_catalog = commands
                .iter()
                .map(
                    |command| orchestrator::prompt::skill_listing::SkillListingCatalogName {
                        name: command.name.clone(),
                        user_facing_name: command.user_facing_name.clone(),
                        aliases: command.aliases.clone(),
                    },
                )
                .collect::<Vec<_>>();
            let display_names =
                orchestrator::prompt::skill_listing::NativeDisplayNameResolver::new(&full_catalog);
            let entries = commands
                .into_iter()
                // Native `getSkillToolCommands`: preserve the registry's
                // catalog order and apply the prompt, model, and session
                // availability gates at the current query.
                .filter(|c| c.is_enabled && c.is_prompt() && !c.disable_model_invocation)
                .filter(|c| reg.session_skill_allowed(c))
                // A CONDITIONAL skill (`paths:`) stays out of the listing
                // until the session has touched a matching file (claude-code
                // `lhr`). `read_file_state` is this port's record of what the
                // session touched.
                .filter(|c| match c.paths.as_deref() {
                    None => true,
                    Some(patterns) => {
                        // Qualification can change as siblings are discovered. A change
                        // of source or paths, however, must not inherit the old match.
                        // A package's local globs must not activate on files in sibling
                        // packages. Accept primary-root patterns only inside the package.
                        let declared = c
                            .skill_root
                            .as_deref()
                            .filter(|_| {
                                matches!(
                                    c.source,
                                    CommandSource::Settings(
                                        lingxi_core::types::SettingsScope::Project
                                    )
                                )
                            })
                            .and_then(|dir| dir.ancestors().nth(3));
                        let base = declared.unwrap_or(root.as_path());
                        let key = format!(
                            "{:?}",
                            (
                                base,
                                &c.source,
                                &c.skill_root,
                                c.unqualified_name
                                    .as_ref()
                                    .unwrap_or(&c.name)
                                    .string_units(""),
                                patterns
                            )
                        );
                        let mut state = conditional
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let remember = |path: &std::path::Path| {
                            read_file_state
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .remember_skill_path(path);
                        };
                        let key = key.into();
                        if state.is_available_with_witness(&key, patterns, &touched, base, remember)
                        {
                            return true;
                        }
                        if base != root && base.starts_with(&root) {
                            let local: Vec<_> = touched
                                .iter()
                                .filter(|p| p.starts_with(base))
                                .cloned()
                                .collect();
                            return state.is_available_with_witness(
                                &key, patterns, &local, &root, remember,
                            );
                        }
                        false
                    }
                })
                // 2.1.286 Gee: builtin prompt or a recognized skill origin,
                // otherwise explicit description/whenToUse is required.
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
                    let mut entry = native_skill_listing_entry_for_command(
                        c,
                        usage
                            .as_ref()
                            .map_or(0.0, |snapshot| snapshot.priority_for_command(&c.name)),
                    );
                    entry.display_name = display_names.display_name(&entry);
                    let listing_mode = settings.listing_mode_for_command(c, &entry);
                    if matches!(
                        listing_mode,
                        SkillOverride::Off | SkillOverride::UserInvocableOnly
                    ) {
                        return None;
                    }
                    entry.is_name_only = listing_mode == SkillOverride::NameOnly;
                    Some(entry)
                })
                .collect();
            Ok(orchestrator::prompt::skill_listing::SkillListingSnapshot {
                entries,
                budget_settings: settings.budget,
            })
        }
    });
    let provider = provider.with_bash_precommit_skills(move |entries| {
        let registry = precommit_registry.clone();
        let include_code_review_suggestion = include_code_review_suggestion.clone();
        let command_snapshot_provider = precommit_snapshot_provider.clone();
        async move {
            if let Some(provider) = &command_snapshot_provider {
                provider().await;
            }
            let include_code_review_suggestion = include_code_review_suggestion()?;
            let registry = registry.read().await;
            Ok(crate::skill_prompt::bash_precommit_skills(
                &registry,
                &entries,
                include_code_review_suggestion,
            ))
        }
    });
    Arc::new(provider)
}
fn code_review_suggestion_provider(
    cfg: DesktopConfig,
    session_cwd: Arc<SessionCwd>,
) -> Arc<dyn Fn() -> Result<bool, lingxi_core::settings::SettingsError> + Send + Sync> {
    Arc::new(move || {
        let mut current_cfg = cfg.clone();
        current_cfg.cwd = session_cwd.cwd();
        let snapshot = settings_watch::managed_settings_snapshot_sync(&current_cfg).ok_or(
            lingxi_core::settings::SettingsError::SourceUnavailable("managed policy snapshot"),
        )?;
        let effective = load_effective_settings_for_config(&current_cfg, Some(&snapshot))?;
        Ok(effective.settings.include_code_review_suggestion == Some(true))
    })
}

#[cfg(test)]
#[path = "tests/bash_precommit_skill_wiring_tests.rs"]
mod bash_precommit_skill_wiring_tests;

#[cfg(test)]
#[path = "tests/startup_capture_tests.rs"]
mod startup_capture_tests;

/// Production [`mcp::oauth::OnAuthorizationUrl`] callback for OAuth-configured
/// remote MCP servers. The MCP OAuth flow ([`mcp::McpRegistry::connect`]) fires
/// this once per interactive flow with the authorization URL the user must visit
/// to grant consent.
///
/// There is no browser-open util in this workspace, so this is best-effort:
/// 1. Log the URL prominently at `info` level (the engine's only surfacing path
///    from this depth — the TUI/transport tails the tracing stream).
/// 2. Attempt a detached OS-native browser open (`open` on macOS, `xdg-open` on
///    Linux, `cmd /c start` on Windows), ignoring any failure.
///
/// Non-panicking and non-blocking: a failed spawn leaves the logged URL as the
/// fallback the user can copy by hand.
fn mcp_on_authorization_url() -> mcp::oauth::OnAuthorizationUrl {
    Arc::new(|url: &str| {
        tracing::info!(
            target: "lingxi::mcp::oauth",
            authorization_url = %url,
            "MCP OAuth: open this URL in a browser to authorize the server:\n  {url}",

        );
        // Best-effort detached browser open; failures are intentionally ignored.
        #[cfg(target_os = "macos")]
        let cmd: Option<(&str, &[&str])> = Some(("open", &[]));
        #[cfg(target_os = "linux")]
        let cmd: Option<(&str, &[&str])> = Some(("xdg-open", &[]));
        #[cfg(target_os = "windows")]
        let cmd: Option<(&str, &[&str])> = Some(("cmd", &["/c", "start", ""]));
        #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
        let cmd: Option<(&str, &[&str])> = None;

        if let Some((program, prefix)) = cmd {
            let _ = std::process::Command::new(program)
                .args(prefix)
                .arg(url)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
        }
    })
}

/// Per-user Claude temp-dir name — port of claude-code `getClaudeTempDirName`
/// (`permissions/filesystem.ts:307-315`): `claude-<uid>` on Unix (the uid keeps
/// per-user dirs apart in a shared `/tmp`). Shares the crate's single
/// [`current_uid`] helper (a SAFE `nix::unistd::getuid` wrapper) rather than a
/// second `getuid` crate, so the sandbox seed and the task-spool dir agree.
fn lingxi_temp_dir_name() -> String {
    format!("claude-{}", current_uid())
}

/// Base Claude temp dir for the task spool — port of `getClaudeTempDir`
/// (`permissions/filesystem.ts:331-346`): `$LINGXI_TMPDIR || /tmp`, joined
/// with [`lingxi_temp_dir_name`]. (claude resolves symlinks; the spool path only
/// needs to be writable + session-unique, so the realpath step is omitted.)
/// Distinct from the sandbox-seed [`lingxi_temp_dir`] (which returns the
/// realpath-resolved, trailing-separator String form).
fn lingxi_temp_dir_path() -> std::path::PathBuf {
    let base = std::env::var_os("LINGXI_TMPDIR").map_or_else(
        || std::path::PathBuf::from("/tmp"),
        std::path::PathBuf::from,
    );
    base.join(lingxi_temp_dir_name())
}

/// Sanitize a path string for use as a single dir component — port of
/// `sanitizePath` (`sessionStoragePortable.ts:311-319`): every non-alphanumeric
/// char becomes `-`. (The >255-char hash-suffix branch is omitted; project
/// paths in practice stay well under it.)
fn sanitize_path_component(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// Session-scoped task-output dir — port of `getTaskOutputDir`
/// (`diskOutput.ts:50-55`): `<projectTempDir>/<sessionId>/tasks`, where
/// `projectTempDir = <claudeTempDir>/<sanitized-cwd>` (`getProjectTempDir`,
/// `permissions/filesystem.ts:376-378`).
///
/// Session-scoping (vs the old in-repo `<cwd>/.lingxi/tasks-output`) keeps
/// concurrent sessions in one project from clobbering each other's spools and
/// stops task output from polluting the working tree / git status. Rooting under
/// the project temp dir also makes reads auto-allowed by claude's
/// `checkReadableInternalPath`.
#[must_use]
pub fn session_task_output_dir(cwd: &std::path::Path, session_id: &str) -> std::path::PathBuf {
    lingxi_core::host::task_output::session_output_dir(&lingxi_temp_dir_path(), cwd, session_id)
}

fn session_kind_for_job_tmp() -> Option<String> {
    std::env::var("LINGXI_SESSION_KIND")
        .or_else(|_| std::env::var("CLAUDE_CODE_SESSION_KIND"))
        .ok()
}

fn job_dir_from_env() -> Option<std::path::PathBuf> {
    std::env::var_os("LINGXI_JOB_DIR")
        .or_else(|| std::env::var_os("CLAUDE_JOB_DIR"))
        .map(std::path::PathBuf::from)
}

/// Session-scoped read-block allowances (oracle `XY` / `BK`): tool results,
/// project temp, and — for a `bg` job — `{jobDir}/tmp`.
#[must_use]
pub fn session_read_allowances_for_boot(
    lingxi_home: &std::path::Path,
    cwd: &std::path::Path,
    session_uuid: &str,
    session_kind: Option<&str>,
    job_dir: Option<&std::path::Path>,
) -> Vec<permission::SessionReadAllowance> {
    let mut allowances = vec![
        permission::SessionReadAllowance::directory(
            session::jsonl::tool_results_dir(lingxi_home, &cwd.to_string_lossy(), session_uuid),
            permission::TOOL_RESULT_READ_ALLOW_REASON,
        ),
        permission::SessionReadAllowance::directory(
            session_task_output_dir(cwd, session_uuid),
            permission::PROJECT_TEMP_READ_ALLOW_REASON,
        ),
    ];
    if let Some(job_tmp) = permission::job_tmp_session_allowance(lingxi_home, session_kind, job_dir)
    {
        allowances.push(job_tmp);
    }
    allowances
}

/// # Errors
///
/// Returns [`BuildError`] if the api-client or orchestrator cannot be
/// constructed (effectively infallible in the current wiring).
#[allow(clippy::too_many_lines)]
/// Forwards `llm-runtime`'s synchronous retry-status reports to the async
/// session [`OutputStream`] so the TUI can render "Retrying in Ns… (attempt
/// X/Y)" during a backoff. `report` runs inside the retry loop's tokio context,
/// so it spawns the async emit (fire-and-forget; retries are seconds apart).
struct OutputRetryReporter {
    output: Arc<dyn OutputStream>,
}

impl llm_runtime::RetryReporter for OutputRetryReporter {
    fn report(&self, info: llm_runtime::RetryInfo) {
        let output = self.output.clone();
        tokio::spawn(async move {
            output
                .emit_api_retry(&info.message, info.attempt, info.max_retries, info.delay_ms)
                .await;
        });
    }
}

/// (worktree-tmux-launch plan, Task 3) Apply `-w`/`--worktree [name]`'s boot
/// launch onto an already-constructed `ctx`: create a git worktree and swap
/// the session into it. Called exactly once, from [`build`] right after its
/// `tool_ctx` literal is complete (so `ctx.session_cwd` /
/// `ctx.worktree_session` / `ctx.worktree` are all wired) — extracted into its
/// own function so this exact sequence is unit-testable against a
/// `BuiltinToolContext` fixture without driving a full `build()`.
///
/// Mirrors `EnterWorktreeTool::call_create`'s create → swap → record sequence
/// (`tools/worktree/src/worktree.rs`) exactly, reusing its random-slug helper
/// (`gen_random_slug`, made `pub` for this) instead of duplicating it;
/// `create_worktree` itself runs the same `validate_worktree_slug` pre-flight
/// the tool path runs, so an invalid `--worktree <name>` surfaces the same
/// `WorktreeError::InvalidSlug` message, wrapped in [`BuildError::WorktreeLaunch`].
/// Unlike the tool (which can refuse "already in a worktree" / subagent-cwd-
/// override calls), boot starts from a fresh session with no prior worktree
/// and no subagent cwd override, so those tool-only guards do not apply here.
///
/// INERT INVARIANT: `worktree_launch == None` (the default, and every host
/// but a CLI session with `-w`/`--worktree` set) is a complete no-op — no
/// create, no swap, `ctx.worktree_session` untouched. `tmux_launch == None`
/// (the default) is independently inert — no tmux session is created and
/// `tmux_session_name` stays `None` — even when `worktree_launch` is `Some`.
///
/// (worktree-tmux-launch plan, Task 4) `tmux_launch: Some(_)` requires
/// `worktree_launch: Some(_)` (mirrors the CLI's own `--tmux` doc: "Create a
/// tmux session for the worktree (requires --worktree)"); `Some` tmux with
/// `None` worktree is a hard boot failure
/// ([`BuildError::TmuxRequiresWorktree`]), not a silent ignore. When both are
/// `Some`, AFTER the worktree above is created + swapped + recorded, this
/// derives the session name ([`platform_posix::worktree_tmux::worktree_tmux_session_name`],
/// keyed on the PRE-swap `original_cwd` as the repo root) and creates a
/// detached tmux session for it
/// ([`platform_posix::worktree_tmux::create_worktree_tmux_session`]) through
/// `ctx.process`/`ctx.sandbox`. A tmux failure is logged
/// (`tracing::warn!`) and does NOT fail boot — the worktree launch itself
/// already succeeded, and `WorktreeSession.tmux_session_name` simply stays
/// `None` — only a tmux SUCCESS writes the name into the shared
/// `ctx.worktree_session` cell.
async fn apply_worktree_launch(
    worktree_launch: &Option<String>,
    tmux_launch: &Option<String>,
    ctx: &BuiltinToolContext,
    diagnostics: Option<&dyn DesktopDiagnosticSink>,
) -> Result<(), BuildError> {
    let Some(name_or_empty) = worktree_launch else {
        if tmux_launch.is_some() {
            return Err(BuildError::TmuxRequiresWorktree);
        }
        return Ok(());
    };
    let slug = if name_or_empty.is_empty() {
        tool_worktree::worktree::gen_random_slug()
    } else {
        name_or_empty.clone()
    };

    // Native-mode (`--tmux` with NO explicit value → `Some("")`) pre-flight,
    // byte-faithful to 206's `re = Dor() && a.tmux===!0` branch (@230041975):
    // bare `--tmux` hard-checks not-Windows + tmux-installed BEFORE creating
    // the worktree. `--tmux=classic` (any explicit value) is NOT native and
    // skips these — a missing tmux then degrades to the non-fatal
    // create-session warning below. (`--tmux requires --worktree` is enforced
    // for BOTH modes by the `worktree_launch == None` guard above; that is a
    // deliberate, safe superset of 206, which only checks it for native.)
    if tmux_launch.as_deref() == Some("") {
        if cfg!(windows) {
            return Err(BuildError::TmuxNotSupportedOnWindows);
        }
        if !platform_posix::worktree_tmux::tmux_is_installed(
            ctx.process.as_ref(),
            ctx.sandbox.as_ref(),
        )
        .await
        {
            return Err(BuildError::TmuxNotInstalled(
                platform_posix::worktree_tmux::tmux_install_hint().to_string(),
            ));
        }
    }

    // Captured BEFORE the swap below — the pre-launch boot cwd, which
    // `ExitWorktree` later restores (same contract as
    // `EnterWorktreeTool::record_worktree_session`), and (Task 4) the repo
    // root the tmux session name is derived from.
    let original_cwd = ctx.session_cwd.cwd();
    let handle = ctx
        .worktree
        .create_worktree(&slug, None, &[])
        .await
        .map_err(|e| BuildError::WorktreeLaunch(e.to_string()))?;
    let worktree_path = handle.path.clone();
    let hook_based = ctx.worktree.is_hook_based(&handle);
    ctx.session_cwd
        .swap(handle.path.clone(), vec![handle.path.clone()]);
    *ctx.worktree_session
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(tool_api::WorktreeSession {
        original_cwd: original_cwd.clone(),
        worktree_path: handle.path,
        branch_name: handle.branch_name,
        base_commit: handle.base_commit,
        // This session CREATED the worktree (never entered a pre-existing
        // one), so `ExitWorktree` may remove it — same as
        // `EnterWorktreeTool::call_create`'s `entered_existing: false`.
        entered_existing: false,
        hook_based,
        // Populated below (Task 4) when `tmux_launch.is_some()` AND the tmux
        // session actually gets created; `None` otherwise.
        tmux_session_name: None,
    });

    if tmux_launch.is_some() {
        let session_name =
            platform_posix::worktree_tmux::worktree_tmux_session_name(&original_cwd, &slug);
        match platform_posix::worktree_tmux::create_worktree_tmux_session(
            ctx.process.as_ref(),
            ctx.sandbox.as_ref(),
            &session_name,
            &worktree_path,
        )
        .await
        {
            Ok(()) => {
                // 206's CLI worktree-launch prints the session name + attach
                // hint on success (@225872424, `console.log("Created tmux
                // session: {S}\nTo attach: tmux attach -t {S}")`) so the user
                // can find it — without this the derived name is invisible.
                // Emitted on STDERR (not 206's stdout) so it never pollutes
                // `--print`/stream-json stdout; this follows the port's boot-
                // notice precedent. Colorization (206 `ht.green`) is dropped.
                if let Some(diagnostics) = diagnostics {
                    diagnostics.stderr_line(&format!(
                        "Created tmux session: {session_name}\nTo attach: tmux attach -t {session_name}"
                    )).await;
                }
                if let Some(session) = ctx
                    .worktree_session
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_mut()
                {
                    session.tmux_session_name = Some(session_name);
                }
            }
            Err(e) => {
                // Non-fatal: the worktree itself was already created+entered
                // above, so a tmux hiccup must not fail boot — it only means
                // `WorktreeSession.tmux_session_name` stays `None`. 206 also
                // surfaces this to the user (@225872... `console.error("Warning:
                // Failed to create tmux session: {error}")`), so print it (on
                // stderr, matching 206's `console.error`) in addition to the
                // structured `tracing::warn!`.
                if let Some(diagnostics) = diagnostics {
                    diagnostics
                        .stderr_line(&format!("Warning: Failed to create tmux session: {e}"))
                        .await;
                }
                tracing::warn!(
                    error = %e,
                    session_name = %session_name,
                    "--tmux: failed to create the worktree tmux session; continuing without it"
                );
            }
        }
    }

    Ok(())
}

/// The write half of this key pair lives in the CLI (`session_cost`), so the
/// round trip crosses a crate boundary with nothing but these two field names
/// and the `SessionId` spelling holding it together.
#[cfg(test)]
#[path = "tests/legacy_opening_balance_test.rs"]
mod legacy_opening_balance_test;

#[cfg(test)]
#[path = "tests/tests.rs"]
mod tests;

/// Round-5 review item 11's class member (1), handed to the gate by that
/// fixer's `needs_other_file`: the connect LOOP inside
/// [`build_agent_mcp_tool_set`] is one await EARLIER than the
/// `pool.allocate` window `agent::handle::McpCleanupGuard` now covers, and
/// its half-built `cleanups` vec had no owner at all.
#[cfg(test)]
#[path = "tests/desktop_agent_mcp_cleanup_guard_tests.rs"]
mod desktop_agent_mcp_cleanup_guard_tests;

/// Platform supervisor selected by the desktop composition root. Hosts use
/// this alias so bridge startup does not need another platform dependency.
#[cfg(unix)]
pub use platform_posix::process::supervisor as shell_supervisor;
#[cfg(windows)]
pub use platform_windows::process::supervisor as shell_supervisor;

#[cfg(test)]
#[path = "tests/bash_edit_diff_wiring_tests.rs"]
mod bash_edit_diff_wiring_tests;

#[cfg(test)]
#[path = "tests/read_auto_allow_wiring_tests.rs"]
mod read_auto_allow_wiring_tests;

#[cfg(test)]
#[path = "tests/server_fallback_model_policy_tests.rs"]
mod server_fallback_model_policy_tests;

mod assembly;
mod configuration;
mod credentials;
mod fusion_services;
mod mcp_startup;
mod media_handoff;
mod mod_commands;
mod mod_settings;
mod mod_tool_invoker;
mod permission_config;
mod platform;
mod shutdown;

pub use assembly::build;
pub use assembly::build_with_credential_stack;
pub use assembly::build_with_host_automation;
use configuration::api_provider;
use configuration::is_env_truthy;
pub use configuration::model_deprecation_warning;
use configuration::resolve_memory_feature_gates;
use configuration::ApiProvider;
pub use configuration::CustomizationGates;
pub use configuration::DesktopConfig;
pub use configuration::DesktopDiagnosticSink;
pub use configuration::DesktopEngineConfig;
pub use configuration::DesktopMcpServices;
pub use configuration::DesktopRequestIdentity;
pub use configuration::DesktopSessionComposition;
pub use configuration::DesktopSessionResumeLoaded;
pub use configuration::DesktopSessionResumeSnapshot;
pub use configuration::MAX_PERMISSION_TIMEOUT;
pub use credentials::api_service_from_stack;
use credentials::aws_auth_refresher;
pub use credentials::build_api_service;
pub use credentials::build_shared_credential_stack;
use credentials::build_shared_credential_stack_for_config;
pub use credentials::build_shared_credential_stack_with_policy;
use credentials::capture_legacy_opening_balance;
pub use credentials::resolve_llm_stack;
use credentials::resolve_llm_stack_with_credentials;
use credentials::AccountClaudeAiAuthProvider;
pub use credentials::LlmStack;
pub use credentials::SharedCredentialStack;
use fusion_services::desktop_fusion_attempts;
use fusion_services::desktop_fusion_catalog_row;
use fusion_services::desktop_fusion_layers;
#[cfg(test)]
use fusion_services::desktop_fusion_runtime_config;
use fusion_services::filter_fusion_catalog;
pub use fusion_services::register_fusion_catalog_refresher;
use fusion_services::DesktopFusionConfigSource;
use fusion_services::DesktopFusionExecutor;
use fusion_services::DesktopFusionPriceBook;
use fusion_services::FusionCatalogModelSource;
pub use fusion_services::FusionCatalogRefresher;
pub use fusion_services::FusionCatalogRegistry;
pub use mcp_startup::McpStartupProgress;
pub use media_handoff::{DesktopMediaAgentHandoffQueue, ScheduledTerminalDeferralGuard};
pub use orchestrator::config::ModRenderSurface;
use permission_config::append_mcp_permission_rules;
use permission_config::append_restricted_builtin_denies;
use permission_config::apple_events_override;
use permission_config::cron_scheduler_enabled;
#[cfg(unix)]
use permission_config::current_uid;
#[cfg(not(unix))]
use permission_config::current_uid;
use permission_config::effective_model_source_for_config;
use permission_config::expand_trusted_dir;
use permission_config::lingxi_temp_dir;
#[cfg(test)]
use permission_config::load_boot_permission_tiers_with_policy_snapshot;
use permission_config::load_scoped_boot_permission_tiers;
pub use permission_config::managed_model_allowlist;
use permission_config::managed_model_policy_source;
use permission_config::managed_model_setting_for_config;
use permission_config::managed_only_sandbox_overrides;
pub use permission_config::managed_otel_env_overrides;
use permission_config::model_provenance_for_config;
pub use permission_config::platform_in_enabled_list;
use permission_config::ripgrep_override;
#[cfg(test)]
use permission_config::sandbox_auto_allow_from_settings_tiers;
#[cfg(test)]
use permission_config::sandbox_runtime_config_from_settings_tiers;
use permission_config::should_enforce_permissions;
use permission_config::strict_allowlist_override;
use permission_config::BootPermissionTiers;
pub use shutdown::refresh_process_session_presence;
#[cfg(any(unix, windows))]
pub use shutdown::supervisor_exit_sink;
pub use shutdown::DesktopSessionLifecycle;
pub use shutdown::DesktopSessionShutdownReport;
use shutdown::ProcessSessionActivationObserver;
pub use shutdown::DESKTOP_SHUTDOWN_BUDGET;

pub use assembly::native_filesystem_policy_relaxed;
#[cfg(test)]
use assembly::resolve_workspace_trust;
#[cfg(test)]
use async_trait::async_trait;
#[cfg(test)]
use orchestrator::{QUERY_SOURCE_REPL_MAIN_THREAD, QUERY_SOURCE_SDK};
#[cfg(test)]
use permission_config::fold_managed_otel_env_overrides;
pub use permission_config::validate_sandbox_layers;

mod side_chat;

#[cfg(test)]
mod provider_global_region_tests;
