//! `SkillTool` — resolves a slash-command skill via injected `SkillLoader`.
//!
//! Wire identifiers locked in spec §7:
//! - Tool name: `Skill`.
//! - Descriptor cap: 1024 chars.
//! - Telemetry: `SKILL_STARTED` / `SKILL_COMPLETED` / `SKILL_FAILED`.
//!
//! Contract (parity batch MISC.10, TS `tools/SkillTool/SkillTool.ts`):
//! - Input `{skill, args?}` (TS `:291-298`). `skill` is the slash-command name;
//!   `args` is accepted and echoed but **not** expanded into a prompt.
//! - `validateInput`/`call` trim `skill`, strip a single leading `/`
//!   (TS `:366-372`), then resolve by normalized name.
//! - The three rejection strings are byte-faithful with TS `:406`, `:412-416`,
//!   `:421-427`:
//!   - `Unknown skill: <name>`
//!   - `Skill <name> cannot be used with Skill tool due to disable-model-invocation`
//!   - `<name> is a built-in CLI command, not a skill. Ask the user to run /<name> themselves — it cannot be invoked via the Skill tool.`
//! - Output (inline path) mirrors the TS inline output union (TS `:301-326`):
//!   `{success:true, commandName, allowedTools?, model?, status:"inline"}`.
//!
//! ## `context: fork`
//! A skill declaring `context: fork` does NOT expand inline. It launches a
//! background subagent under the skill's own permission scoping (persisted to
//! the scoping sidecars so a later resume can re-establish it — see
//! `session::forked_skill`) and returns a handle instead of the body. The
//! decision logic — the background predicate, the caps, the one-live-fork-per-
//! skill guard, and the result shapes — lives in [`crate::fork`].
//!
//! Every guard degrades to the INLINE path rather than failing the call, which
//! is claude's own behaviour: a skill that cannot fork still runs, just here.
//! The one exception is the depth-chain cap, which is a hard error.
//!
//! Both fork shapes are implemented: the BACKGROUND fork detaches and returns
//! a handle, the SYNCHRONOUS fork runs the subagent to completion and returns
//! its answer. Both apply the skill's scoping and inject nothing into the
//! caller's conversation; only the background one is resumable, so only it
//! writes the scoping sidecars.
//!
//! MCP prompts reach this tool as ordinary `<server>:<prompt>` commands —
//! the `getAllCommands` merge lives in `command_api::mcp_prompts` and runs at
//! the composition root. They resolve as [`SkillCommandType::Other`], so the
//! locked "is a built-in CLI command, not a skill" rejection applies: an MCP
//! prompt's body comes from a remote server and is never shell-expanded here.
//!
//! (`EXPERIMENTAL_SKILL_SEARCH` is ported in `skill::prefetch`, gated off
//! by default — an earlier revision of this comment claimed otherwise.)
//!
//! Hermetic by default: the `EmptySkillLoader` always returns "skill not
//! found" (→ `Unknown skill:`). Production hosts inject a loader backed by the
//! real command/skill registry.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use lingxi_core::types::utf16_json::Utf16JsonProjection;
use once_cell::sync::Lazy;
use permission::result::PermissionMetadata;
use permission::{PermissionDecisionReason, PermissionResult};
use serde_json::{json, Value};
use telemetry::pii::{PiiTagged, Verified};
use telemetry::sink::{AnalyticsValue, LogEventMetadata};
use telemetry::tengu::tool::{SKILL_COMPLETED, SKILL_FAILED, SKILL_INVOKED, SKILL_STARTED};
use telemetry::AnalyticsBus;

use tool_api::context::ToolUseContext;
use tool_api::progress::ToolProgressSender;
use tool_api::tool_trait::{
    generated_builtin_result, generated_builtin_schema, DescriptionOptions, InterruptBehavior,
    PromptOptions, Tool, ToolCallResult, ToolError, ToolInputRepairMetadata, ToolInputRepairSchema,
    ToolInputSchemaProvenance, ToolStaticContext, ValidationError,
};

pub(crate) fn skill_prompt_for_rewrite(rewrite: bool) -> String {
    let native = if rewrite {
        include_str!("templates/skill_rewritten_319.md")
    } else {
        include_str!("templates/skill_standard_319.md")
    };
    format!("{native}\nWhen a skill explicitly loads reference topics through `args`, calling it with a topic not yet loaded retrieves new material; do not repeat a topic already present.\n")
}

/// Tool name byte-lock.
pub const SKILL_TOOL_NAME: &str = "Skill";
/// Descriptor (description) char cap (spec §7).
pub const MAX_SKILL_DESCRIPTOR_LEN: usize = 1024;
/// Maximum skill name length (defensive cap; matches team name lock).
pub const MAX_SKILL_NAME_LEN: usize = 128;

/// Command kind for a resolved skill. Mirrors the TS `Command.type` discriminant
/// — only `prompt`-typed commands may be invoked via the Skill tool
/// (TS `:421-427`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillCommandType {
    /// A prompt-based slash command (the only model-invocable kind).
    Prompt,
    /// Any other command kind (local/jsx/etc.) — rejected with the locked
    /// "is a built-in CLI command, not a skill…" error.
    Other,
}

/// A skill's declared `effort`, or `None` when it declared nothing usable.
///
/// Upstream's parse is `Gx`, validating against
/// `union([enum(low|medium|high|xhigh|max), int().min(1).max(1000)])` and
/// yielding `undefined` when neither arm matches — so a typo silently means
/// "no declared effort" rather than failing the skill. The integer arm is tried
/// first because YAML hands `effort: 500` to this layer as text.
fn parse_declared_effort(raw: &str) -> Option<session::forked_skill::Effort> {
    use session::forked_skill::Effort;
    let raw = raw.trim();
    if let Ok(steps) = raw.parse::<i64>() {
        let candidate = Effort::Steps(steps);
        return candidate.is_valid().then_some(candidate);
    }
    let candidate = Effort::Level(raw.to_string());
    candidate.is_valid().then_some(candidate)
}

/// Skill descriptor returned by a [`SkillLoader`]. Subset of the TS
/// `PromptCommand` shape — the fields the Skill tool actually surfaces.
#[derive(Debug, Clone)]
pub struct SkillDescriptor {
    /// Canonical name (matches the normalized input field).
    pub name: Utf16JsonProjection,
    /// Short description (capped at [`MAX_SKILL_DESCRIPTOR_LEN`]).
    pub description: Utf16JsonProjection,
    /// Body content (markdown sans frontmatter). Rides along as an extra
    /// output field — Rust's stand-in for forked execution.
    pub body: Utf16JsonProjection,
    /// Whether model invocation is disabled (TS `disableModelInvocation`).
    /// `true` → rejected with the locked "disable-model-invocation" error.
    pub disable_model_invocation: bool,
    /// The command kind (TS `Command.type`). Only [`SkillCommandType::Prompt`]
    /// is model-invocable.
    pub command_type: SkillCommandType,
    /// Optional model override surfaced in the result (TS `command.model`).
    pub model: Option<String>,
    /// The skill's declared `effort`, raw and unvalidated. A forked launch
    /// converts it and writes it into the scoping record; upstream's
    /// equivalent is the `effort` the skill→command builder carries.
    pub effort: Option<String>,
    /// Tools this skill allows, surfaced in the result (TS `allowedTools`).
    pub allowed_tools: Vec<String>,
    /// Tools this skill REMOVES (frontmatter `disallowed-tools`). For a
    /// `context: fork` skill these ride onto the spawned agent as
    /// `SubagentSpawnRequest::additional_disallowed_tools` — without them the
    /// fork would run with the parent's tools, which is the scoping the fork
    /// exists to narrow.
    pub disallowed_tools: Vec<String>,
    /// Declared positional argument names (markdown frontmatter `arguments`).
    /// Threaded into [`command_api::substitute_arguments_source`] so a named
    /// placeholder like `$ticket` in the skill body resolves to the matching
    /// positional argument. Empty → only `$ARGUMENTS` / `$N` placeholders expand
    /// (TS `processPromptSlashCommand` passes the command's `argNames`).
    pub argument_names: Vec<Utf16JsonProjection>,
    /// Shell to route embedded `!command` expansion through (the markdown
    /// frontmatter `shell` selector). `None` -> bash (the TS default). Forwarded
    /// to [`command_api::execute_shell_commands_in_prompt`] as the `shell` arg —
    /// 1:1 with TS `getPromptForCommand(..., shell)` (`loadSkillsDir.ts:394`).
    pub shell: Option<command_api::FrontmatterShell>,
    /// Skip embedded `!command` shell expansion for this skill. Mirrors the TS
    /// `loadedFrom !== 'mcp'` gate (`loadSkillsDir.ts:374`): MCP skills are
    /// remote/untrusted, so their markdown body is NEVER shell-expanded. `false`
    /// (the default) -> expansion runs (the on-disk / plugin markdown case).
    pub skip_shell_expansion: bool,
    /// The skill's own base directory (TS `baseDir`). `Some(dir)` for file-based
    /// skills (the SKILL.md / command markdown's parent directory); `None` for
    /// non-file skills (e.g. MCP-sourced, which have no `baseDir`). When `Some`,
    /// `${LINGXI_SKILL_DIR}` in the body is replaced with this path so embedded
    /// `!command` blocks can reference bundled scripts
    /// (`loadSkillsDir.ts:359-363`).
    pub skill_root: Option<std::path::PathBuf>,
    /// Execution context from the frontmatter: `Some("fork")` runs the skill as
    /// a subagent under its own permission scoping instead of expanding it
    /// inline. Anything else (including `None`) is inline.
    pub context: Option<String>,
    /// Whether a forking skill runs in the BACKGROUND. `None` ⇒ background (the
    /// claude default); see `crate::fork::should_background_fork`.
    pub background: Option<bool>,
    /// The agent type a forking skill spawns (frontmatter `agent`). `None` ⇒
    /// the `general-purpose` fallback.
    pub agent: Option<String>,
    /// The current session id, surfaced to substitute `${LINGXI_SESSION_ID}` in
    /// the body (TS `getSessionId()`, `loadSkillsDir.ts:366-369`). `None` for
    /// hermetic/loaderless construction (the token is then left as-is); the
    /// production loader stamps the engine's per-session id here. Carried on the
    /// descriptor rather than the frozen `BuiltinToolContext` (whose mobile
    /// construction site cannot be extended).
    pub session_id: Option<String>,
    /// Dynamic prompt builder for bundled skills (port of the reference
    /// `getPromptForCommand`, `loop.ts:84`). When `Some`, [`SkillTool::call`]
    /// calls it with the raw args to produce the prompt INSTEAD of source
    /// argument substitution over `body` — letting a bundled skill
    /// branch on empty vs non-empty args. `None` for all file/MCP skills (the
    /// byte-identical static path).
    pub dynamic_body: Option<std::sync::Arc<dyn command_api::BundledPromptFn>>,
}

impl SkillDescriptor {
    /// Forked task prompts are already expanded. Bind the persisted identity
    /// to the execution policy as well as the body and invocation channel.
    pub fn fork_digest(&self, explicit: bool) -> [u8; 32] {
        let body = self
            .dynamic_body
            .as_ref()
            .and_then(|b| b.activation_definition_digest())
            .unwrap_or_else(|| compaction::invoked_skills::definition_digest(&self.body));
        let policy = serde_json::json!([
            "fork-v2",
            explicit,
            body,
            self.disable_model_invocation,
            self.agent,
            self.model,
            self.effort,
            self.context,
            self.background,
            self.allowed_tools,
            self.disallowed_tools,
            self.skip_shell_expansion,
            self.shell.map(|s| format!("{s:?}")),
            self.argument_names
                .iter()
                .map(|name| name.string_units(""))
                .collect::<Vec<_>>()
        ]);
        compaction::invoked_skills::definition_digest(&policy.to_string().into())
    }
}

impl Default for SkillDescriptor {
    fn default() -> Self {
        Self {
            name: String::new().into(),
            description: String::new().into(),
            body: String::new().into(),
            disable_model_invocation: false,
            command_type: SkillCommandType::Prompt,
            model: None,
            effort: None,
            allowed_tools: Vec::new(),
            disallowed_tools: Vec::new(),
            argument_names: Vec::new(),
            shell: None,
            skip_shell_expansion: false,
            skill_root: None,
            context: None,
            background: None,
            agent: None,
            session_id: None,
            dynamic_body: None,
        }
    }
}

/// Loader trait — production wraps the real command/skill registry; tests inject
/// a fixed descriptor.
#[async_trait]
pub trait SkillLoader: Send + Sync {
    /// Load a skill by its normalized name (leading slash already stripped).
    /// Returns `None` if no such skill is registered → `Unknown skill:`.
    async fn load(&self, name: &Utf16JsonProjection) -> Result<Option<SkillDescriptor>, ToolError>;

    /// Notify the host that a validated prompt skill is about to run. The
    /// canonical name is the persistent usage identity; input name preserves
    /// the actual alias/qualified text for invocation observers. Default
    /// loaders have no lifecycle side effects.
    async fn skill_invoked(
        &self,
        _canonical_name: &Utf16JsonProjection,
        _input_name: &Utf16JsonProjection,
    ) {
    }

    /// Every registered skill name, used only to suggest a full name after a
    /// lookup miss. Defaulted to EMPTY so no implementor breaks and, more
    /// importantly, so a loader that cannot enumerate simply offers no
    /// suggestion — the miss still reports `Unknown skill:` exactly as before.
    async fn list_names(&self) -> Vec<Utf16JsonProjection> {
        Vec::new()
    }
}

/// Oracle `Fee` — whether a skill name is safe to echo into a user-facing
/// message: non-empty, at most 256 chars, and free of control characters,
/// U+2028/U+2029 line separators, and `<`/`>`.
///
/// Skill names come from plugins and marketplaces, so they are third-party
/// input. Upstream refuses to quote an unsafe one rather than sanitising it,
/// and so does this: an unsuggestable name simply yields no suggestion.
#[must_use]
pub fn skill_name_is_displayable(name: &Utf16JsonProjection) -> bool {
    let Some(units) = name.string_units("") else {
        return false;
    };
    if units.is_empty() || utf16_char_count(&units) > 256 {
        return false;
    }
    let mut index = 0;
    while index < units.len() {
        let first = units[index];
        let (code_point, width) = if (0xd800..=0xdbff).contains(&first)
            && units
                .get(index + 1)
                .is_some_and(|next| (0xdc00..=0xdfff).contains(next))
        {
            let second = units[index + 1];
            (
                0x10000 + ((u32::from(first) - 0xd800) << 10) + (u32::from(second) - 0xdc00),
                2,
            )
        } else {
            // An unpaired surrogate is still a legal JavaScript string unit.
            // Keep it displayable as source; only reject the same unsafe scalar
            // values the UTF-8 path rejects.
            (u32::from(first), 1)
        };
        if code_point <= 0x1f
            || (0x7f..=0x9f).contains(&code_point)
            || matches!(code_point, 0x2028 | 0x2029 | 0x3c | 0x3e)
        {
            return false;
        }
        index += width;
    }
    true
}

/// The suffix-match half of oracle `gqe` — what to append to `Unknown skill:`.
///
/// A bare `foo` can be the tail of a plugin-qualified `some-plugin:foo`. When
/// exactly one registered name ends with `:{requested}` the miss names it;
/// when several do, it lists them. Candidates whose name IS already the bare
/// request are filtered out first (oracle `drt`) — they are not suggestions,
/// they are the thing that just failed to load.
///
/// Returns `None` (plain `Unknown skill:`) when nothing matches, or when ANY
/// name involved fails [`skill_name_is_displayable`].
#[must_use]
pub fn unknown_skill_suffix_hint(
    requested: &Utf16JsonProjection,
    names: &[Utf16JsonProjection],
) -> Option<Utf16JsonProjection> {
    let requested_units = requested.string_units("")?;
    if requested_units.is_empty() {
        return None;
    }
    let mut suffix = vec![u16::from(b':')];
    suffix.extend_from_slice(&requested_units);
    let mut matches: Vec<(Vec<u16>, &Utf16JsonProjection)> = names
        .iter()
        .filter_map(|name| {
            let units = name.string_units("")?;
            (units != requested_units && units.ends_with(&suffix)).then_some((units, name))
        })
        .collect();
    matches.sort_by(|left, right| left.0.cmp(&right.0));
    matches.dedup_by(|left, right| left.0 == right.0);
    if matches.is_empty() {
        return None;
    }
    if !matches
        .iter()
        .all(|(_, name)| skill_name_is_displayable(name))
    {
        return None;
    }
    if let [only] = matches.as_slice() {
        return Some(join_source_parts(&[
            " Did you mean ".into(),
            only.1.clone(),
            "? Invoke it by that full name.".into(),
        ]));
    }
    let mut parts = vec![" Several skills match that name: ".into()];
    for (index, (_, name)) in matches.iter().enumerate() {
        if index > 0 {
            parts.push(", ".into());
        }
        parts.push((*name).clone());
    }
    parts.push(" \u{2014} invoke one by its full name.".into());
    Some(join_source_parts(&parts))
}

/// Default hermetic loader — always reports "not found" (→ `Unknown skill:`).
pub struct EmptySkillLoader;

#[async_trait]
impl SkillLoader for EmptySkillLoader {
    async fn load(
        &self,
        _name: &Utf16JsonProjection,
    ) -> Result<Option<SkillDescriptor>, ToolError> {
        Ok(None)
    }
}

// SKILLEXEC.6: the embedded-`!command` host runner + permission gate for skill
// bodies live in this crate's `crate::prompt_shell` module (the former
// `SkillShellRunner` → `crate::PromptShellRunner`) so the dispatcher, the
// TUI, and this `Skill` tool share ONE real runner + one policy-backed gate.
// (It bridges `tool_api::BuiltinToolContext` with `command_api`'s shell traits,
// so it cannot live in the impl-free `tool-api` API crate — §8.1.)
// The gate is no longer allow-all: it is now the faithful port of
// `hasPermissionsToUseTool(BashTool, {command})` (see `PolicyShellPermissionGate`),
// with the skill's own frontmatter `allowedTools` injected per expansion. This
// tool builds it via `crate::build_prompt_shell_provider(&self.ctx)` at the
// expansion site below.

/// `SkillTool` — resolves + validates a slash-command skill.
pub struct SkillTool {
    pub(crate) ctx: tool_api::BuiltinToolContext,
    pub(crate) loader: Arc<dyn SkillLoader>,
    /// SESSION-scoped prompt shell-expansion provider. `SkillTool` is registered
    /// ONCE per session, so building the provider (and its lazily-created shell
    /// snapshot) here — rather than fresh in every `call()` — makes the snapshot
    /// shell run at most ONCE per session (the snapshot's `OnceCell`), matching
    /// the oracle. Re-creating it per invocation re-executed the user's
    /// `~/.zshrc`/`~/.bashrc` (unsandboxed, 10s budget) on every skill call.
    pub(crate) prompt_shell: Arc<dyn command_api::ShellExpansionProvider>,
}

impl SkillTool {
    /// Construct with the default `EmptySkillLoader`.
    #[must_use]
    pub fn new(ctx: tool_api::BuiltinToolContext) -> Self {
        let prompt_shell = crate::build_prompt_shell_provider(&ctx);
        Self {
            ctx,
            loader: Arc::new(EmptySkillLoader),
            prompt_shell,
        }
    }

    /// Construct with a caller-supplied loader.
    #[must_use]
    pub fn with_loader(ctx: tool_api::BuiltinToolContext, loader: Arc<dyn SkillLoader>) -> Self {
        let prompt_shell = crate::build_prompt_shell_provider(&ctx);
        Self {
            ctx,
            loader,
            prompt_shell,
        }
    }

    /// The dispatcher already resolved and expanded the command. Never expand it
    /// twice, or publish its instructions to the parent if the launch fails.
    pub async fn launch_slash_fork(
        &self,
        ctx: &ToolUseContext,
        desc: &SkillDescriptor,
        prompt: &Utf16JsonProjection,
    ) -> Result<Utf16JsonProjection, String> {
        if !crate::fork::declares_fork(desc.context.as_deref())
            || !crate::fork::is_forkable_skill_name(&desc.name)
        {
            return Err("This skill cannot run in a fork.".into());
        }
        self.try_fork(&self.ctx.bus, ctx, desc, &desc.name, prompt, true)
            .await
            .map_err(|error| error.to_string())?
            .and_then(|result| result.model_content)
            .ok_or_else(|| "No fork agent is available.".to_string())
    }

    /// Attempt the `context: fork` path.
    ///
    /// `Ok(None)` means "run inline instead" — every guard except the
    /// depth-chain cap degrades that way, and so does a host with no spawner or
    /// task registry wired. `Ok(Some(result))` is a launched fork.
    ///
    /// Both fork shapes are handled. The BACKGROUND fork detaches through
    /// `spawn_async` and returns a handle; the SYNCHRONOUS fork (a skill that
    /// opts out, a session with background tasks off, or a caller that is
    /// already a subagent) runs the subagent to completion through `spawn` and
    /// returns its answer. Only the background one is addressable and
    /// resumable, so only it claims a `SendMessage` name, a fork identity on
    /// the task index, and the scoping sidecars.
    async fn try_fork(
        &self,
        bus: &Arc<AnalyticsBus>,
        ctx: &ToolUseContext,
        desc: &SkillDescriptor,
        command_name: &Utf16JsonProjection,
        prompt: &Utf16JsonProjection,
        explicit: bool,
    ) -> Result<Option<ToolCallResult>, ToolError> {
        let command_name_text = source_display_string(command_name);
        let (Some(spawner), Some(registry)) = (
            self.ctx.subagent_spawner.as_ref(),
            self.ctx.task_registry.as_ref(),
        ) else {
            return Ok(None);
        };
        let background_tasks_disabled = lingxi_core::host::env::is_env_truthy(
            std::env::var("LINGXI_DISABLE_BACKGROUND_TASKS")
                .ok()
                .as_deref(),
        );
        let background = crate::fork::should_background_fork(
            desc.background,
            false,
            background_tasks_disabled,
            ctx.depth > 0,
        );

        let tasks = registry
            .list(lingxi_core::host::task_registry::TaskListFilter::default())
            .await
            .unwrap_or_default();
        let frozen_command_denies = frozen_command_denies(&self.ctx.permission_policy);
        let spawn_cap = max_subagents_per_session();
        let inputs = crate::fork::ForkLaunchInputs {
            skill_name: command_name.clone(),
            attribution_name: command_name.clone(),
            // The skill's declared `effort`, if it declared a usable one.
            // Upstream spreads it conditionally into the scoping record
            // (`…n.effort !== void 0 && { effort: n.effort }`), and its parse
            // (`Gx`) yields `undefined` for a value outside
            // `low|medium|high|xhigh|max` or `1..=1000` — so an unusable
            // declaration degrades to "none" and the fork still launches,
            // rather than failing `is_valid` and falling back to inline.
            effort: desc.effort.as_deref().and_then(parse_declared_effort),
            // Snapshot the command deny rules in force RIGHT NOW (claude's
            // `freezeCommandDenies`, which it sets only on the background
            // path). Persisted with the scoping so a resume can replay them
            // ahead of whatever is live then.
            frozen_command_denies: frozen_command_denies.clone(),
            depth: ctx.depth as usize + 1,
            depth_limit: lingxi_core::host::subagent_spawn::max_subagent_spawn_depth() as usize,
            total_spawns: registry.get_total_agent_spawns(),
            spawn_cap,
            tasks: &tasks,
        };
        let scoping = match crate::fork::decide_fork_launch(&inputs) {
            crate::fork::ForkDecision::Launch(s) => s,
            crate::fork::ForkDecision::Inline(reason) => {
                emit_failed(bus, reason.reason(), 0).await;
                return Ok(None);
            }
            crate::fork::ForkDecision::DepthChainCap { spawned, cap } => {
                emit_failed(bus, "forked_skill_depth_chain_cap", 0).await;
                return Err(ToolError::InvalidInput(
                    crate::fork::depth_chain_cap_message(spawned, cap).into(),
                ));
            }
        };

        let origin_session_id = if let Some(session) = ctx.session.as_ref() {
            Some(session.lock().await.session_id)
        } else {
            ctx.origin_session_id
        };
        let request = lingxi_core::host::subagent_spawn::SubagentSpawnRequest {
            // A skill fork is launched by the Skill tool, not admitted through
            // AgentTool's statistics/accounting path. Preserve the primary
            // implementation's explicit absence of an AgentSpawnToken.
            agent_spawn_token: None,
            stop_hook_scope: lingxi_core::host::subagent_spawn::SubagentStopScope::AgentScoped,
            agent_spawn_provenance: Default::default(),
            teammate_color: None,
            parent_native_query_depth: None,
            subagent_type: desc
                .agent
                .clone()
                .unwrap_or_else(|| "general-purpose".to_string()),
            prompt: prompt.clone(),
            observer: None,
            description: Some(format!("/{command_name_text}").into()),
            model: desc.model.clone(),
            run_in_background: true,
            // The `SendMessage` handle AND the fork identity: the launch is
            // announced as `@<skill>`, and the identity is what the resume gate
            // corroborates against the scoping record on disk.
            name: Some(command_name_text.clone()),
            forked_skill_name: Some(scoping.skill_name.clone()),
            forked_skill_attribution: Some(scoping.attribution_name.clone()),
            forked_skill_effort: scoping.effort.as_ref().map(|effort| match effort {
                session::forked_skill::Effort::Level(s) => s.clone(),
                session::forked_skill::Effort::Steps(n) => n.to_string(),
            }),
            forked_skill_identity: Some(lingxi_core::host::SlashSkillIdentity {
                name: desc.name.clone(),
                path: desc.skill_root.clone().unwrap_or_default(),
                definition_sha256: Some(desc.fork_digest(explicit)),
            }),
            frozen_command_denies: scoping.frozen_command_denies.clone().unwrap_or_default(),
            depth: ctx.depth + 1,
            origin_session_id,
            context_paths: Vec::new(),
            model_profile: None,
            team_name: None,
            creator_teammate_name: None,
            creator_team_name: None,
            creator_agent_id: None,
            mode: None,
            isolation: None,
            cwd: None,
            worktree: None,
            fork_context_messages: None,
            instruction_context: ctx.instruction_context.clone(),
            fork_parent_system_prompt: None,
            fork_prompt_policy: None,
            fork_custom_system_prompt: None,
            fork_append_system_prompt: None,
            fork_role_system_prompt: None,
            schema: None,
            structured_output_mode: Default::default(),
            structured_output_parse_retries: 0,
            effort: scoping
                .effort
                .as_ref()
                .and_then(|e| serde_json::to_value(e).ok()),
            tool_use_id: ctx.tool_use_id.as_ref().map(ToString::to_string),
            system_prompt_override: None,
            system_prompt_addendum: None,
            // The skill's own `disallowed-tools` — half of the scoping a fork
            // exists to narrow. Without this the forked agent would run with
            // the PARENT's tools, which is strictly wider than the skill's.
            additional_disallowed_tools: desc.disallowed_tools.clone(),
            parent_model_override: {
                let model = ctx.options.main_loop_model.trim();
                (!model.is_empty() && model != "subagent").then(|| model.to_owned())
            },
            parent_model_profile_override: ctx.options.model_profile.clone(),
            resumed_history: None,
            max_turns_override: None,
            max_output_tokens_per_turn: None,
            max_input_bytes_per_turn: None,
            query_source_label: None,
            correlation_id: None,
            model_attempt: None,
            handback_opt_in: false,
            parent_permission_mode: None,
            handback_enabled: None,
            handback_ends_turn_enabled: None,
            restored_handback_state: None,
            restored_handback_history: Vec::new(),
            restore_handback_start: None,
        };
        let mut invoker_impl = tool_api::tool_invoker_impl::RegistryToolInvoker::new(
            ctx.subagent_registry.clone().ok_or_else(|| {
                ToolError::Internal("Skill: subagent tool registry is not configured".into())
            })?,
        )
        .with_trusted_session(
            ctx.trusted_session_profile.clone(),
            ctx.durable_tool_origins.clone(),
        );
        // (3b) Gate the fork's tool dispatch with the same permission gate the
        // main loop and the Agent tool use (`tools/agent/src/agent.rs`). Without
        // it `RegistryToolInvoker::gate` is `None` and the ENTIRE permission
        // block in `invoke_with_workspace_lease` is skipped — including the
        // frozen command-deny prefix carried in the invocation context. Bind
        // the gate for both the initial fork and its later cold restoration.
        // Hosts with no gate continue to dispatch unconditionally.
        if let Some(gate) = self.ctx.permission_gate.clone() {
            invoker_impl = invoker_impl.with_gate(gate);
        }
        let budget = self.ctx.budget_enforcer.clone().ok_or_else(|| {
            ToolError::Internal("Skill: budget enforcer is not configured".into())
        })?;
        let budget = origin_session_id
            .and_then(|session_id| budget.scoped_for_session(session_id))
            .unwrap_or(budget);
        let inherit = lingxi_core::host::subagent_spawn::SubagentInheritance {
            tool_invoker: Arc::new(invoker_impl),
            budget,
        };

        // Re-check across the await window: a concurrent tool call can launch
        // the same skill or exhaust the spawn budget while this one is in
        // flight (claude re-runs both tests after its scoping write).
        //
        // The budget half RESERVES atomically rather than re-reading the
        // counter. Read-then-increment lets two concurrent forks both observe
        // `spawns < cap` and both spawn, overshooting the session cap; the
        // reservation is compare-and-increment in one step. Released on every
        // path that then declines to spawn, so a duplicate-loss does not burn
        // budget.
        let reserved = registry.try_reserve_total_agent_spawn(spawn_cap).is_ok();
        if !reserved {
            emit_failed(bus, crate::fork::InlineFallback::SpawnCap.reason(), 0).await;
            return Ok(None);
        }
        if crate::fork::has_live_fork(
            &registry
                .list(lingxi_core::host::task_registry::TaskListFilter::default())
                .await
                .unwrap_or_default(),
            command_name,
        ) {
            registry.release_total_agent_spawn_reservation();
            emit_failed(bus, crate::fork::InlineFallback::LiveDuplicate.reason(), 0).await;
            return Ok(None);
        }

        // SYNCHRONOUS fork (claude's `background: false` branch, and the branch
        // its predicate routes to when background tasks are off or the caller
        // is already a subagent): run the subagent to completion HERE and
        // return its answer. Still a fork — the skill's scoping applies and
        // nothing is injected into this conversation — just not detached.
        //
        // It is NOT resumable, so it writes no scoping sidecars: there is
        // nothing to resume, and a record with no agent behind it would only
        // give a later resume something spurious to corroborate.
        if !background {
            let mut sync_request = request;
            sync_request.run_in_background = false;
            // A synchronous fork is not addressable, so it claims no
            // `SendMessage` name and no fork identity on the task index — both
            // exist to route to, and later resume, a LIVE background agent.
            sync_request.name = None;
            sync_request.forked_skill_name = None;
            sync_request.forked_skill_identity = None;
            sync_request.forked_skill_effort = None;
            // Claude captures `freezeCommandDenies` only on the BACKGROUND
            // branch (see the snapshot site above). The snapshot is inert
            // without a resume to replay it against, and now that a consumer
            // exists, leaving it set would clamp a synchronous fork to the
            // launch-time deny set for its whole run — a divergence, and a full
            // policy clone on every one of its tool calls.
            sync_request.frozen_command_denies = Vec::new();
            let (agent_id, result) = match spawner.spawn(sync_request, inherit).await {
                Ok(lingxi_core::host::subagent_spawn::SubagentResult::Completed {
                    agent_id,
                    content,
                    ..
                }) => {
                    let text = crate::fork::final_text(&content);
                    (
                        agent_id,
                        if text.string_units("").is_some_and(|units| units.is_empty()) {
                            crate::fork::SYNC_FORK_EMPTY_RESULT.into()
                        } else {
                            text
                        },
                    )
                }
                // A failed or killed fork surfaces as a tool error rather than
                // silently reporting success with an empty result.
                Ok(lingxi_core::host::subagent_spawn::SubagentResult::Failed {
                    reason, ..
                }) => {
                    // The spawn HAPPENED, so the reservation is correctly
                    // consumed — only a fork that never launched releases it.
                    return Err(ToolError::Internal(format!(
                        "Skill {command_name_text} (forked execution) failed: {reason}"
                    )));
                }
                Ok(lingxi_core::host::subagent_spawn::SubagentResult::Killed { .. }) => {
                    return Err(ToolError::Internal(format!(
                        "Skill {command_name_text} (forked execution) was stopped"
                    )));
                }
                // An unwired spawner falls back to inline — the skill still
                // runs, just in this context.
                Err(_) => {
                    registry.release_total_agent_spawn_reservation();
                    return Ok(None);
                }
            };
            return Ok(Some(ToolCallResult {
                data: crate::fork::fork_result(command_name, &agent_id.to_string(), false, &result),
                model_content: Some(crate::fork::fork_tool_result_text(
                    command_name,
                    false,
                    &result,
                )),
                new_messages: Vec::new(),
                context_modifier: None,
                is_error: false,
                mcp_meta: None,
                subagent_hooks_fired: false,
            }));
        }

        let launch = match spawner.spawn_async(request, inherit).await {
            Ok(l) => l,
            // A spawner that cannot background (unwired seam, or the scoping
            // write failed) falls back to inline rather than failing the call —
            // the skill still runs, just here.
            Err(_) => {
                registry.release_total_agent_spawn_reservation();
                emit_failed(
                    bus,
                    crate::fork::InlineFallback::ScopingWriteFailed.reason(),
                    0,
                )
                .await;
                return Ok(None);
            }
        };

        let result_line = crate::fork::running_in_background_line(&command_name_text);
        Ok(Some(ToolCallResult {
            data: crate::fork::fork_result(
                command_name,
                &launch.agent_id.to_string(),
                true,
                &result_line,
            ),
            model_content: Some(crate::fork::fork_tool_result_text(
                command_name,
                true,
                &result_line,
            )),
            // A forked skill injects NOTHING into this conversation — that is
            // the whole point of forking. The inline path's `new_messages` is
            // what this replaces.
            new_messages: Vec::new(),
            context_modifier: None,
            is_error: false,
            mcp_meta: None,
            subagent_hooks_fired: false,
        }))
    }
}

static SCHEMA: Lazy<Value> = Lazy::new(|| {
    json!({
        "type": "object",
        "properties": {
            "skill": {
                "type": "string",
                "description": "The name of a skill from the available-skills list. Do not guess names."
            },
            "args": {
                "type": "string",
                "description": "Optional arguments for the skill"
            }
        },
        "required": ["skill"]
    })
});
static SOURCE_SCHEMA: Lazy<Utf16JsonProjection> = Lazy::new(|| generated_builtin_schema(&SCHEMA));

/// Snapshot the COMMAND deny rules currently in force as canonical source
/// projections (claude `freezeCommandDenies` — `getAppState().toolPermissionContext
/// .alwaysDenyRules.command ?? []`, captured only on the background fork path).
///
/// Claude freezes these because its resume rebuilds the permission context from
/// LIVE app state, so without a snapshot a settings edit made while the fork was
/// parked could REMOVE a deny that was in force when it launched. The same is
/// true in-process here: `PolicyPermissionGate::apply_permission_update` mutates
/// the live deny rules, so a host update CAN drop an in-force deny while a fork
/// is parked. Persisting the snapshot is what makes the resume checkable.
fn frozen_command_denies(policy: &permission::PermissionPolicy) -> Vec<Utf16JsonProjection> {
    // `alwaysDenyRules.command` is keyed by rule SOURCE, not by tool. The port's
    // `PermissionRuleSource::Command` is the same bucket — "rules emitted by a
    // command" — and it legitimately holds rules for tools other than `Bash`
    // (skill frontmatter `disallowed-tools` lands here too).
    //
    // This used to filter `tool_name == "Bash"`, which read `command` as if it
    // meant "the command tool" and under-froze every non-Bash deny. Native
    // snapshots the source bucket's array directly, preserving order and
    // duplicates; this Vec is already ordered and must not be sorted or
    // deduplicated at the sidecar boundary.
    policy
        .deny_rules
        .get(&permission::PermissionRuleSource::Command)
        .into_iter()
        .flatten()
        .map(|r| {
            r.value
                .original_rule_projection()
                .cloned()
                .unwrap_or_else(|| r.value.to_rule_projection())
        })
        .collect()
}

/// The per-session subagent spawn cap (claude 2.1.212 `xtu()` =
/// `CLAUDE_CODE_MAX_SUBAGENTS_PER_SESSION ?? 200`). Duplicated from the Agent
/// tool rather than shared: both read the same env var, and `tool-skill` does
/// not depend on `tool-agent`. An unset or unparseable value falls back to the
/// default, so a garbage env string cannot silently disable the cap.
fn max_subagents_per_session() -> u64 {
    std::env::var("CLAUDE_CODE_MAX_SUBAGENTS_PER_SESSION")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(200)
}

fn pii_str(s: &str) -> AnalyticsValue {
    AnalyticsValue::String(PiiTagged::assert_pii_tagged_column(s.to_string()).into_inner())
}

fn verified_str(s: &str) -> AnalyticsValue {
    AnalyticsValue::String(Verified::assert_safe(s.to_string()).into_inner())
}

async fn emit_failed(bus: &Arc<AnalyticsBus>, kind: &str, duration_ms: u64) {
    let mut md: LogEventMetadata = HashMap::new();
    md.insert("error_kind".into(), verified_str(kind));
    md.insert(
        "duration_ms".into(),
        AnalyticsValue::Int(duration_ms as i64),
    );
    bus.log_event(SKILL_FAILED, md).await;
}

/// Trim `skill` and strip one invocation prefix (`/` or `$`).
///
/// The canonical `Skill` tool contract passes the bare name, but the mobile
/// app coordinator describes specialist skills using the `$name`
/// shorthand. Normalize that shorthand at the tool boundary so the model's
/// invocation syntax cannot turn an otherwise registered skill into an
/// `Unknown skill` lookup.
/// Returns the normalized command name (may be empty if input was blank).
fn normalize_skill_name(skill: &Utf16JsonProjection) -> Utf16JsonProjection {
    let units = skill
        .string_units("")
        .expect("Skill input name is a root string");
    let trimmed = trim_skill_name_units(&units);
    let normalized = trimmed
        .strip_prefix(&[u16::from(b'/')])
        .or_else(|| trimmed.strip_prefix(&[u16::from(b'$')]))
        .unwrap_or(trimmed);
    source_from_units(normalized.to_vec())
}

fn source_from_units(units: Vec<u16>) -> Utf16JsonProjection {
    Utf16JsonProjection::root_string(String::from_utf16_lossy(&units), units)
        .expect("display text derives from exact UTF-16 units")
}

fn source_string_at(input: &Utf16JsonProjection, pointer: &str) -> Option<Utf16JsonProjection> {
    Some(source_from_units(input.string_units(pointer)?))
}

fn join_source_parts(parts: &[Utf16JsonProjection]) -> Utf16JsonProjection {
    let mut units = Vec::new();
    for part in parts {
        units.extend(
            part.string_units("")
                .expect("skill text composition uses root strings"),
        );
    }
    source_from_units(units)
}

fn source_parser_text(
    source: &Utf16JsonProjection,
    avoid: &Utf16JsonProjection,
) -> (String, std::collections::HashMap<char, u16>) {
    let units = source
        .string_units("")
        .expect("parser input is a root string");
    let avoid_units = avoid.string_units("").expect("skill body is a root string");
    let mut unavailable = std::collections::HashSet::new();
    for character in std::char::decode_utf16(avoid_units.iter().copied()).flatten() {
        unavailable.insert(u32::from(character));
    }
    let mut index = 0;
    while index < units.len() {
        if (0xd800..=0xdbff).contains(&units[index])
            && units
                .get(index + 1)
                .is_some_and(|next| (0xdc00..=0xdfff).contains(next))
        {
            let scalar = 0x10000
                + (((u32::from(units[index]) - 0xd800) << 10)
                    | (u32::from(units[index + 1]) - 0xdc00));
            unavailable.insert(scalar);
            index += 2;
        } else if (0xd800..=0xdfff).contains(&units[index]) {
            index += 1;
        } else {
            unavailable.insert(u32::from(units[index]));
            index += 1;
        }
    }

    let mut markers = std::collections::HashMap::new();
    let mut by_unit = std::collections::HashMap::<u16, char>::new();
    let mut output = String::new();
    let mut next_marker = 0xf0000_u32;
    let mut index = 0;
    while index < units.len() {
        let unit = units[index];
        if (0xd800..=0xdbff).contains(&unit)
            && units
                .get(index + 1)
                .is_some_and(|next| (0xdc00..=0xdfff).contains(next))
        {
            let scalar = 0x10000
                + (((u32::from(unit) - 0xd800) << 10) | (u32::from(units[index + 1]) - 0xdc00));
            output.push(char::from_u32(scalar).expect("valid surrogate pair"));
            index += 2;
        } else if (0xd800..=0xdfff).contains(&unit) {
            let marker = *by_unit.entry(unit).or_insert_with(|| {
                while unavailable.contains(&next_marker) || char::from_u32(next_marker).is_none() {
                    next_marker += 1;
                    assert!(next_marker < 0x10fffe, "no source marker scalar available");
                }
                let marker = char::from_u32(next_marker).expect("available marker scalar");
                unavailable.insert(next_marker);
                next_marker += 1;
                markers.insert(marker, unit);
                marker
            });
            output.push(marker);
            index += 1;
        } else {
            output.push(char::from_u32(u32::from(unit)).expect("non-surrogate BMP unit"));
            index += 1;
        }
    }
    (output, markers)
}

fn restore_parser_text(
    source: Utf16JsonProjection,
    markers: &std::collections::HashMap<char, u16>,
) -> Utf16JsonProjection {
    if markers.is_empty() {
        return source;
    }
    let source_units = source
        .string_units("")
        .expect("dynamic skill prompt is a root string");
    let mut units = Vec::with_capacity(source_units.len());
    let mut index = 0;
    while index < source_units.len() {
        let unit = source_units[index];
        if (0xd800..=0xdbff).contains(&unit)
            && source_units
                .get(index + 1)
                .is_some_and(|next| (0xdc00..=0xdfff).contains(next))
        {
            let low = source_units[index + 1];
            let scalar = 0x10000 + (((u32::from(unit) - 0xd800) << 10) | (u32::from(low) - 0xdc00));
            let character = char::from_u32(scalar).expect("valid UTF-16 surrogate pair");
            if let Some(original_unit) = markers.get(&character) {
                units.push(*original_unit);
            } else {
                units.extend_from_slice(&[unit, low]);
            }
            index += 2;
        } else {
            // Preserve any unpaired unit supplied by a source-backed dynamic
            // prompt instead of converting it through a Rust String.
            units.push(unit);
            index += 1;
        }
    }
    source_from_units(units)
}

fn replace_source_units(
    source: &Utf16JsonProjection,
    needle: &[u16],
    replacement: &[u16],
) -> Utf16JsonProjection {
    if needle.is_empty() {
        return source.clone();
    }
    let units = source
        .string_units("")
        .expect("source replacement uses a root string");
    let mut output = Vec::with_capacity(units.len());
    let mut index = 0;
    while index < units.len() {
        if units[index..].starts_with(needle) {
            output.extend_from_slice(replacement);
            index += needle.len();
        } else {
            output.push(units[index]);
            index += 1;
        }
    }
    source_from_units(output)
}

fn replace_source_text(
    source: &Utf16JsonProjection,
    needle: &str,
    replacement: &str,
) -> Utf16JsonProjection {
    replace_source_units(
        source,
        &needle.encode_utf16().collect::<Vec<_>>(),
        &replacement.encode_utf16().collect::<Vec<_>>(),
    )
}

fn truncate_source_string(source: &Utf16JsonProjection, limit: usize) -> Utf16JsonProjection {
    let units = source
        .string_units("")
        .expect("descriptor description is a root string");
    if utf16_char_count(&units) <= limit {
        return source.clone();
    }
    let mut end = 0;
    let mut count = 0;
    while end < units.len() && count < limit {
        if (0xd800..=0xdbff).contains(&units[end])
            && units
                .get(end + 1)
                .is_some_and(|next| (0xdc00..=0xdfff).contains(next))
        {
            end += 2;
        } else {
            end += 1;
        }
        count += 1;
    }
    source_from_units(units[..end].to_vec())
}

fn user_message_from_source(
    source: &Utf16JsonProjection,
    context_epoch: u64,
    skill_name: &Utf16JsonProjection,
    skill_path: &std::path::Path,
    definition: [u8; 32],
) -> lingxi_core::types::ConversationMessage {
    let units = source
        .string_units("")
        .expect("skill prompt message is a root string");
    lingxi_core::types::ConversationMessage::User {
        api_message_override: None,
        interrupted_by_shutdown: None,
        refused_message_id: None,
        id: lingxi_core::types::MessageId::new(),
        content: vec![lingxi_core::types::ContentBlock::TextJsUtf16 {
            text: String::from_utf16_lossy(&units),
            utf16_code_units: units,
            citations: None,
        }],
        is_meta: false,
        is_compact_summary: false,
        is_visible_in_transcript_only: false,
        turn_companion: None,
        usage_limit_note: None,
        origin: Some(
            compaction::invoked_skills::skill_activation_origin_with_digest(
                context_epoch,
                skill_name,
                skill_path,
                Some(definition),
            ),
        ),
        turn_origin: None,
    }
}

fn generated_projection(value: &Value) -> Utf16JsonProjection {
    generated_builtin_result(value)
}

fn projection_object(fields: Vec<(String, Utf16JsonProjection)>) -> Utf16JsonProjection {
    Utf16JsonProjection::object(fields).expect("Skill result object is valid JSON")
}

fn projection_array(values: Vec<Utf16JsonProjection>) -> Utf16JsonProjection {
    Utf16JsonProjection::array(values).expect("Skill result array is valid JSON")
}

fn trim_skill_name_units(units: &[u16]) -> &[u16] {
    fn is_whitespace(unit: u16) -> bool {
        matches!(
            unit,
            0x0009..=0x000d
                | 0x0020
                | 0x00a0
                | 0x1680
                | 0x2000..=0x200a
                | 0x2028..=0x2029
                | 0x202f
                | 0x205f
                | 0x3000
                | 0xfeff
        )
    }
    let start = units
        .iter()
        .position(|unit| !is_whitespace(*unit))
        .unwrap_or(units.len());
    let end = units
        .iter()
        .rposition(|unit| !is_whitespace(*unit))
        .map_or(start, |index| index + 1);
    &units[start..end]
}

fn utf16_char_count(units: &[u16]) -> usize {
    let mut index = 0;
    let mut count = 0;
    while index < units.len() {
        if (0xd800..=0xdbff).contains(&units[index])
            && units
                .get(index + 1)
                .is_some_and(|next| (0xdc00..=0xdfff).contains(next))
        {
            index += 2;
        } else {
            index += 1;
        }
        count += 1;
    }
    count
}

fn exact_string(projection: &Utf16JsonProjection) -> Option<String> {
    String::from_utf16(&projection.string_units("")?).ok()
}

fn source_display_string(projection: &Utf16JsonProjection) -> String {
    projection
        .string_units("")
        .map(|units| String::from_utf16_lossy(&units))
        .unwrap_or_default()
}

fn substitute_skill_prompt(
    body: &Utf16JsonProjection,
    args: Option<&Utf16JsonProjection>,
    argument_names: &[Utf16JsonProjection],
) -> Result<Utf16JsonProjection, command_api::SubstitutionError> {
    let empty_args = Utf16JsonProjection::from("");
    let args = args.unwrap_or(&empty_args);
    command_api::substitute_arguments_source(body, args, true, argument_names)
}

/// Sanitize a normalized skill name for the `SKILL_INVOKED` telemetry
/// `skill_name` dimension (a `Verified`/whitelisted, non-PII field). Builtin
/// command names pass through; any non-builtin collapses to `"custom"` — TS
/// `command_name = NOT_CODE_OR_FILEPATHS` over `builtInCommandNames`
/// (`commands.ts:350-353`). The descriptor carries no bundled/official-source
/// flag, so bundled/official skills are indistinguishable here and all
/// non-builtins map to `"custom"`.
fn skill_name_dimension(command_name: &str) -> String {
    if command_api::builtin_support::names::BUILTIN_COMMAND_NAMES.contains(&command_name) {
        command_name.to_string()
    } else {
        "custom".to_string()
    }
}

#[async_trait]
impl Tool for SkillTool {
    fn name(&self) -> &str {
        SKILL_TOOL_NAME
    }
    /// 2.1.206 tool-definition `searchHint` (byte-verified).
    fn search_hint(&self) -> Option<Utf16JsonProjection> {
        Some("invoke a slash-command skill".into())
    }
    fn input_schema(&self) -> &Utf16JsonProjection {
        &SOURCE_SCHEMA
    }
    fn input_repair_metadata(&self) -> ToolInputRepairMetadata {
        ToolInputRepairMetadata::Known {
            schema: ToolInputRepairSchema::Advertised,
            schema_provenance: ToolInputSchemaProvenance::GeneratedBuiltin,
            exempt_top_level_keys: None,
        }
    }
    fn is_enabled(&self, _: &ToolStaticContext) -> bool {
        true
    }
    fn max_result_size_chars(&self) -> usize {
        tool_api::util::output_truncation::MAX_TOOL_OUTPUT_LENGTH
    }
    fn is_concurrency_safe(&self, _: &Utf16JsonProjection) -> bool {
        true
    }
    fn is_read_only(&self, _: &Utf16JsonProjection) -> bool {
        true
    }
    fn is_destructive(&self, _: &Utf16JsonProjection) -> bool {
        false
    }
    fn is_open_world(&self, _: &Utf16JsonProjection) -> bool {
        false
    }
    fn interrupt_behavior(&self, _: &Utf16JsonProjection) -> InterruptBehavior {
        InterruptBehavior::Block
    }

    async fn check_permissions(
        &self,
        _: &Utf16JsonProjection,
        _: &ToolUseContext,
    ) -> PermissionResult {
        PermissionResult::Allow {
            reason: PermissionDecisionReason::Other {
                reason: "Skill loads a registered skill descriptor (read-only)".into(),
            },
            updated_input: None,
            update_destination: None,
            metadata: PermissionMetadata::default(),
        }
    }

    async fn description(&self, input: &Utf16JsonProjection, _: &DescriptionOptions) -> String {
        // TS `:342`: `Execute skill: ${skill}`.
        match input.string_at("/skill") {
            Some(s) => format!("Execute skill: {s}"),
            None => "Execute a slash-command skill.".into(),
        }
    }

    async fn prompt(&self, options: &PromptOptions) -> Utf16JsonProjection {
        let rewrite = tool_api::prompt_uses_rewrite(options);
        skill_prompt_for_rewrite(rewrite).into()
    }

    async fn validate_input(
        &self,
        input: &Utf16JsonProjection,
        ctx: &ToolUseContext,
    ) -> Result<(), ValidationError> {
        let skill = source_string_at(input, "/skill")
            .ok_or_else(|| ValidationError("Skill: missing or non-string skill".into()))?;

        // Trim; reject blank (TS `:356-363` → "Invalid skill format").
        let skill_units = skill.string_units("").expect("root string");
        if trim_skill_name_units(&skill_units).is_empty() {
            return Err(ValidationError(join_source_parts(&[
                "Invalid skill format: ".into(),
                skill,
            ])));
        }

        // Strip a single leading slash (TS `:366-372`).
        let normalized = normalize_skill_name(&skill);
        let normalized_units = normalized.string_units("").expect("root string");
        let normalized_len = utf16_char_count(&normalized_units);
        if normalized_len > MAX_SKILL_NAME_LEN {
            return Err(ValidationError(
                format!("Skill: name length {normalized_len} exceeds max {MAX_SKILL_NAME_LEN}")
                    .into(),
            ));
        }

        // Resolve + apply the three locked rejections (TS `:399-427`).
        match self.loader.load(&normalized).await {
            Ok(Some(desc)) => {
                if desc.disable_model_invocation {
                    return Err(ValidationError(join_source_parts(&[
                        "Skill ".into(),
                        normalized.clone(),
                        format!(
                            " cannot be used with {SKILL_TOOL_NAME} tool due to disable-model-invocation"
                        )
                        .into(),
                    ])));
                }
                if desc.command_type != SkillCommandType::Prompt {
                    // Binary `skill_invoke_not_prompt_type`: `${name} is a ${u}
                    // command, not a skill. Ask the user to run /${name}
                    // themselves — it cannot be invoked via the Skill tool.`
                    // where `u = type==="local-jsx" ? "UI" : "built-in CLI"`. The
                    // port collapses non-prompt to `Other` (it does not surface
                    // local-jsx commands as skills), so `u` = "built-in CLI".
                    return Err(ValidationError(join_source_parts(&[
                        normalized.clone(),
                        " is a built-in CLI command, not a skill. Ask the user to run /".into(),
                        normalized,
                        format!(
                            " themselves — it cannot be invoked via the {SKILL_TOOL_NAME} tool."
                        )
                        .into(),
                    ])));
                }
                Ok(())
            }
            Ok(None) => {
                // A bare name can be the tail of a plugin-qualified one, so the
                // miss says which full name to use rather than just refusing.
                let hint = unknown_skill_suffix_hint(&normalized, &self.loader.list_names().await);
                let mut parts = vec!["Unknown skill: ".into(), normalized];
                if let Some(hint) = hint {
                    parts.push(hint);
                }
                Err(ValidationError(join_source_parts(&parts)))
            }
            // Loader I/O failure — surface verbatim; not one of the locked
            // contract strings.
            Err(error) => {
                let _ = ctx;
                Err(ValidationError(error.model_facing_message()))
            }
        }
    }

    async fn call(
        &self,
        input: Utf16JsonProjection,
        ctx: ToolUseContext,
        _progress: ToolProgressSender,
    ) -> Result<ToolCallResult, ToolError> {
        let started = Instant::now();
        let bus = if self.ctx.side_chat {
            Arc::new(telemetry::AnalyticsBus::disabled())
        } else {
            self.ctx.bus.clone()
        };

        // 2.1.266 `a0`: refuse while THIS agent's own stop is still completing
        // (see `agent_processes::mark_stop_pending`).
        if let Some(agent_id) = ctx.agent_id {
            if lingxi_core::host::agent_processes::is_stop_pending(&agent_id.to_string()) {
                emit_failed(
                    &bus,
                    "skill_fork_spawner_stop_pending",
                    started.elapsed().as_millis() as u64,
                )
                .await;
                return Err(ToolError::InvalidInput(
                    lingxi_core::host::agent_processes::stop_pending_refusal("launch skills.")
                        .into(),
                ));
            }
        }

        let Some(skill) = source_string_at(&input, "/skill") else {
            emit_failed(&bus, "missing_skill", started.elapsed().as_millis() as u64).await;
            return Err(ToolError::InvalidInput(
                "Skill: missing or non-string skill".into(),
            ));
        };

        // `args` is accepted and echoed, never expanded into a prompt
        // (substrate gap — see module doc).
        let args = source_string_at(&input, "/args");

        // Trim; reject blank (TS `:356-363`).
        let skill_units = skill.string_units("").expect("root string");
        if trim_skill_name_units(&skill_units).is_empty() {
            emit_failed(&bus, "empty_skill", started.elapsed().as_millis() as u64).await;
            return Err(ToolError::InvalidInput(join_source_parts(&[
                "Invalid skill format: ".into(),
                skill,
            ])));
        }

        // Strip a single leading slash (TS `:597-598`).
        let command_name = normalize_skill_name(&skill);

        let mut md: LogEventMetadata = HashMap::new();
        let command_name_display = exact_string(&command_name);
        md.insert(
            "_PROTO_skill_name".into(),
            pii_str(command_name_display.as_deref().unwrap_or("custom")),
        );
        bus.log_event(SKILL_STARTED, md).await;

        let loaded = match self.loader.load(&command_name).await {
            Ok(o) => o,
            Err(e) => {
                emit_failed(&bus, "loader_error", started.elapsed().as_millis() as u64).await;
                return Err(e);
            }
        };
        let mut desc = match loaded {
            Some(d) => d,
            None => {
                emit_failed(&bus, "unknown_skill", started.elapsed().as_millis() as u64).await;
                // Locked string (TS `:406`), plus the suffix hint when a
                // plugin-qualified name ends with the bare one.
                let hint =
                    unknown_skill_suffix_hint(&command_name, &self.loader.list_names().await);
                let mut parts = vec!["Unknown skill: ".into(), command_name.clone()];
                if let Some(hint) = hint {
                    parts.push(hint);
                }
                return Err(ToolError::InvalidInput(join_source_parts(&parts)));
            }
        };

        if self.ctx.side_chat
            && !command_api::registry::side_skill_allowed(
                &command_name,
                desc.context.as_deref(),
                desc.background,
                desc.agent.as_deref(),
                &desc.allowed_tools,
            )
        {
            return Err(ToolError::InvalidInput(join_source_parts(&[
                "Skill ".into(),
                command_name.clone(),
                " is unavailable in Side Chat".into(),
            ])));
        }

        // Locked rejection: disable-model-invocation (TS `:412-416`).
        if desc.disable_model_invocation {
            emit_failed(
                &bus,
                "disable_model_invocation",
                started.elapsed().as_millis() as u64,
            )
            .await;
            return Err(ToolError::InvalidInput(join_source_parts(&[
                "Skill ".into(),
                command_name.clone(),
                format!(
                    " cannot be used with {SKILL_TOOL_NAME} tool due to disable-model-invocation"
                )
                .into(),
            ])));
        }

        // Locked rejection: non-prompt skill (TS `:421-427`).
        if desc.command_type != SkillCommandType::Prompt {
            emit_failed(&bus, "not_prompt", started.elapsed().as_millis() as u64).await;
            // Binary `skill_invoke_not_prompt_type` reject (see validate_input).
            return Err(ToolError::InvalidInput(join_source_parts(&[
                command_name.clone(),
                " is a built-in CLI command, not a skill. Ask the user to run /".into(),
                command_name.clone(),
                format!(" themselves — it cannot be invoked via the {SKILL_TOOL_NAME} tool.")
                    .into(),
            ])));
        }

        let coordinator_read_only = ctx.agent_id.is_none()
            && !self.ctx.side_chat
            && self
                .ctx
                .coordinator_mode
                .as_ref()
                .is_some_and(|mode| mode.is_enabled());
        if !self.ctx.side_chat && !coordinator_read_only {
            self.loader.skill_invoked(&desc.name, &command_name).await;
        }

        // SKILLEXEC.5: fire the registered `SKILL_INVOKED` event on the success
        // path — after validateInput passes (descriptor loaded, prompt-type, not
        // disable-model-invocation) — mirroring TS `SkillTool.ts:654-709`. The
        // `skill_name` dimension is a `Verified` (whitelisted, non-PII) field, so
        // it is sanitized to the builtin command name, or `"custom"` for any
        // non-builtin skill (TS `command_name = NOT_CODE_OR_FILEPATHS` over
        // `builtInCommandNames`, `commands.ts:350-353`). The `SkillDescriptor`
        // carries no bundled/official-source flag, so every non-builtin collapses
        // to `"custom"` — faithful for the hermetic substrate.
        let skill_name_dim = command_name_display
            .as_deref()
            .map(skill_name_dimension)
            .unwrap_or_else(|| "custom".to_string());
        let mut inv_md: LogEventMetadata = HashMap::new();
        inv_md.insert(
            "invocation_id".into(),
            verified_str(&tool_api::util::ids::ulid_or_uuid()),
        );
        inv_md.insert("skill_name".into(), verified_str(&skill_name_dim));
        bus.log_event(SKILL_INVOKED, inv_md).await;

        // Enforce descriptor cap byte-lock.
        let description_units = desc
            .description
            .string_units("")
            .expect("SkillDescriptor description is a root string");
        let descriptor_len = utf16_char_count(&description_units);
        let truncated = descriptor_len > MAX_SKILL_DESCRIPTOR_LEN;
        if truncated {
            desc.description = truncate_source_string(&desc.description, MAX_SKILL_DESCRIPTOR_LEN);
        }

        // SKILLEXEC.3: expand the skill body into the prompt the model must
        // process. Faithful to TS `processPromptSlashCommand`
        // (SkillTool.ts:634-643 → `getPromptForCommand`): `$ARGUMENTS` / `$N` /
        // `$name` substitution over the markdown body with the raw args string
        // (`args || ''`), `appendIfNoPlaceholder = true`, and the command's
        // declared argument names. The result is returned as `new_messages` (a
        // user message) so the turn loop appends it after this tool_result and
        // the model acts on the skill (SkillTool.ts:735-774 `newMessages`).
        //
        // SKILLEXEC.6: the embedded `!command` shell-expansion step (TS
        // `getPromptForCommand` step 4) RUNS here, after argument substitution
        // and before the user message is built — see below. The TS tagging of the
        // message with the parent toolUseID (transient-until-resolved) has no Rust
        // `ConversationMessage` substrate and is scoped out: the expanded prompt
        // enters as a plain user message. The adjacent TS `${LINGXI_SKILL_DIR}` /
        // `${LINGXI_SESSION_ID}` token replacements (steps 2-3) run between
        // argument substitution and shell expansion — see just below.
        let (args_for_expansion, argument_markers) = match args.as_ref() {
            Some(args) => source_parser_text(args, &desc.body),
            None => (String::new(), std::collections::HashMap::new()),
        };
        let expanded_prompt = if let Some(builder) = desc.dynamic_body.as_ref() {
            // SKILLEXEC.3 (bundled): the dynamic builder replaces static
            // templating — mirrors the reference `getPromptForCommand(args)`
            // (`loop.ts:84`). The builder does its own arg handling
            // (empty→usage, else→buildPrompt(trimmed)), so `$ARGUMENTS`/`$N`
            // substitution is bypassed entirely.
            let cwd = ctx.cwd.clone().unwrap_or_else(|| self.ctx.cwd());
            let args_for_builder = Utf16JsonProjection::from(args_for_expansion.as_str());
            match builder.try_build_at(
                &args_for_builder,
                command_api::BundledPromptContext {
                    project_root: &self.ctx.session_cwd.project_root(),
                    cwd: &cwd,
                    is_preload: coordinator_read_only,
                    main_loop_model: Some(ctx.options.main_loop_model.as_str()),
                    available_tool_names: ctx.available_tool_names.as_deref(),
                    workflow_authoring_base_allowed: false,
                },
            ) {
                Ok(prompt) => restore_parser_text(prompt, &argument_markers),
                Err(error) => {
                    emit_failed(
                        &bus,
                        "expansion_error",
                        started.elapsed().as_millis() as u64,
                    )
                    .await;
                    return Err(ToolError::Internal(format!(
                        "Skill expansion failed: {error}"
                    )));
                }
            }
        } else {
            match substitute_skill_prompt(&desc.body, args.as_ref(), &desc.argument_names) {
                Ok(p) => p,
                Err(e) => {
                    emit_failed(
                        &bus,
                        "expansion_error",
                        started.elapsed().as_millis() as u64,
                    )
                    .await;
                    return Err(ToolError::Internal(format!("Skill expansion failed: {e}")));
                }
            }
        };

        // SKILLEXEC: `${LINGXI_SKILL_DIR}` / `${LINGXI_SESSION_ID}` token
        // replacement (TS `getPromptForCommand` steps 2-3,
        // `loadSkillsDir.ts:359-369`). Faithful ordering: AFTER argument
        // substitution, BEFORE the embedded `!command` shell expansion below, so
        // a `!command` that references `${LINGXI_SKILL_DIR}` / `${LINGXI_SESSION_ID}`
        // sees the substituted value. Both are plain literal-token replacements
        // (the tokens carry no regex metacharacters), so `str::replace` (global by
        // default) matches the TS global-regex `.replace(/.../g, …)` exactly.
        //
        // SAFETY (byte-identical): a body containing NEITHER token is returned
        // unchanged by both `replace` calls (no match → no allocation difference
        // in output), preserving the byte-for-byte invariant for the common case.
        let mut expanded_prompt = expanded_prompt;
        // Step 2: `${LINGXI_SKILL_DIR}` — only for file-based skills (TS gates on
        // `baseDir`). On Windows, normalize backslashes to forward slashes BEFORE
        // the replace so embedded shell commands don't treat them as escapes
        // (`loadSkillsDir.ts:360-361`).
        if let Some(skill_root) = desc.skill_root.as_ref() {
            let skill_dir = skill_root.to_string_lossy();
            let skill_dir = if cfg!(windows) {
                skill_dir.replace('\\', "/")
            } else {
                skill_dir.into_owned()
            };
            expanded_prompt =
                replace_source_text(&expanded_prompt, "${LINGXI_SKILL_DIR}", &skill_dir);
        }
        // Step 3: `${LINGXI_SESSION_ID}` — always replaced (TS calls
        // `getSessionId()` unconditionally). `None` (hermetic/loaderless) leaves
        // the token untouched rather than substituting an empty string.
        if let Some(session_id) = desc.session_id.as_ref() {
            expanded_prompt =
                replace_source_text(&expanded_prompt, "${LINGXI_SESSION_ID}", session_id);
        }

        // SKILLEXEC.6: embedded `!command` shell expansion over the substituted
        // body, faithful to TS `getPromptForCommand` step 4
        // (`loadSkillsDir.ts:374-395` -> `executeShellCommandsInPrompt`). Gated on
        // `!skip_shell_expansion` (the TS `loadedFrom !== 'mcp'` guard): MCP skills
        // are remote/untrusted and never shell-expand their body. The slash-command
        // name arg is `/${command_name}`; the shell arg is the descriptor's
        // frontmatter `shell` selector.
        //
        // SAFETY (byte-identical): when the substituted body contains NO `!command`
        // block, `execute_shell_commands_in_prompt` returns it UNCHANGED (block
        // scan finds nothing; the inline scan is gated behind a `"!`"` substring
        // fast-path), so the common case is byte-identical to today. MCP-sourced
        // skills (`skip_shell_expansion = true`) skip the call entirely.
        let mut expanded_prompt = if coordinator_read_only && !desc.skip_shell_expansion {
            command_api::shell_expansion::disable_coordinator_skill_shell(&expanded_prompt)
        } else if desc.skip_shell_expansion {
            expanded_prompt
        } else {
            // Build the shared per-command expansion context: the real host
            // runner (`crate::PromptShellRunner`) + the policy-backed gate
            // (`PolicyShellPermissionGate`), with THIS skill's frontmatter
            // `allowed_tools` injected on top of the base policy — 1:1 with
            // claude-code building a fresh `toolPermissionContext` before
            // `executeShellCommandsInPrompt`. The `shell` selector drives both the
            // gate's tool-name choice and the runner's routing.
            let shell_ctx = self.prompt_shell.build_for_workspace(
                &desc.allowed_tools,
                desc.shell,
                ctx.agent_id
                    .as_ref()
                    .map(ToString::to_string)
                    .or_else(|| self.ctx.session_id.map(|id| id.to_string())),
                ctx.cancel.clone(),
                ctx.cwd.clone(),
            );
            let slash_command_name = join_source_parts(&["/".into(), command_name.clone()]);
            match command_api::execute_shell_commands_in_prompt(
                &expanded_prompt,
                &shell_ctx,
                &slash_command_name,
                desc.shell,
                ctx.cancel
                    .clone()
                    .unwrap_or_else(lingxi_core::host::CancellationToken::new),
            )
            .await
            {
                Ok(p) => p,
                Err(e) => {
                    emit_failed(
                        &bus,
                        "shell_expansion_error",
                        started.elapsed().as_millis() as u64,
                    )
                    .await;
                    return Err(ToolError::InvalidInput(join_source_parts(&[
                        "Skill ".into(),
                        command_name.clone(),
                        " shell expansion failed: ".into(),
                        e.source_message(),
                    ])));
                }
            }
        };
        if let Some(skill_root) = desc.skill_root.as_ref() {
            let skill_dir = skill_root.to_string_lossy();
            let skill_dir = if cfg!(windows) {
                skill_dir.replace('\\', "/")
            } else {
                skill_dir.into_owned()
            };
            expanded_prompt = join_source_parts(&[
                format!("Base directory for this skill: {skill_dir}\nResolve relative references and assets from this directory; use their exact paths instead of searching the application home directory. Use read-only file tools for skill assets; keep project writes in the project directory.\n\n").into(),
                expanded_prompt,
            ]);
        }

        if coordinator_read_only {
            use lingxi_core::types::{ConversationMessage, MessageId};
            let units = expanded_prompt
                .string_units("")
                .expect("skill body is a root string");
            let message = ConversationMessage::user_meta_js_utf16(
                MessageId::new(),
                String::from_utf16_lossy(&units),
                units,
            );
            let output = join_source_parts(&[
                "Loaded skill instructions (read-only): ".into(),
                command_name.clone(),
                ". Nothing was executed; delegate execution to a worker.".into(),
            ]);
            return Ok(ToolCallResult {
                data: projection_object(vec![
                    ("success".into(), generated_projection(&json!(true))),
                    ("commandName".into(), command_name),
                    ("readOnly".into(), generated_projection(&json!(true))),
                    ("model_content".into(), output),
                ]),
                model_content: None,
                new_messages: vec![message],
                context_modifier: None,
                is_error: false,
                mcp_meta: None,
                subagent_hooks_fired: false,
            });
        }

        // ── `context: fork` ─────────────────────────────────────────────────
        // A forking skill does not expand into this conversation. It runs as a
        // subagent under its OWN permission scoping, normally in the
        // background, and this call returns a handle instead of the body.
        //
        // Every guard below degrades to the inline path rather than failing the
        // call (claude returns `null` from its launch helper and falls through),
        // with one exception: past the nesting cap AND out of spawn budget is a
        // hard error, because running inline there would hide an exhausted
        // chain from the model.
        if crate::fork::declares_fork(desc.context.as_deref())
            && crate::fork::is_forkable_skill_name(&command_name)
        {
            if let Some(res) = self
                .try_fork(&bus, &ctx, &desc, &command_name, &expanded_prompt, false)
                .await?
            {
                return Ok(res);
            }
        }

        // ── inline `disallowed-tools` ───────────────────────────────────────
        // The skill is running IN this conversation, so its own
        // `disallowed-tools` has to narrow THIS session's permissions — upstream
        // `Tbt(o.setToolPermissionContext, T, "union")`, which runs right after
        // the skill is resolved and before its body is executed. Union, not
        // replace: whatever the current user input already denied stays denied.
        // A forking skill returned above; it scopes the SPAWNED agent through
        // `additional_disallowed_tools` instead, which is a different pool.
        //
        // The union is cleared by the next user input's replace (the dispatcher
        // calls the same seam with that input's `disallowed-tools`, empty for a
        // plain prompt), which is the whole reason the lifetime is bounded.
        if !desc.disallowed_tools.is_empty() {
            if let Some(gate) = self.ctx.permission_gate.as_ref() {
                // Skill frontmatter was parsed from UTF-8 text. Project it
                // once at this producer boundary and keep the source shape
                // through PermissionGate and rule parsing.
                let disallowed_tools = desc
                    .disallowed_tools
                    .iter()
                    .map(|spec| {
                        lingxi_core::types::utf16_json::Utf16JsonProjection::from(spec.as_str())
                    })
                    .collect::<Vec<_>>();
                gate.set_command_input_denies(&disallowed_tools, true);
            }
        }

        // Carry the canonical source identity with the generated row. The host
        // activates it only after its generation fence, append hook and durable
        // write have accepted this exact row; an abandoned tool result must not
        // replace the currently effective Skill.
        let skill_path = desc.skill_root.clone().unwrap_or_default();
        let session_id = if let Some(session) = ctx.session.as_ref() {
            Some(session.lock().await.session_id.to_string())
        } else {
            ctx.origin_session_id
                .or(self.ctx.session_id)
                .map(|id| id.to_string())
        };
        let agent_id = ctx.agent_id.as_ref().map(ToString::to_string);
        let scope = compaction::invoked_skills::InvokedSkillScopeRef::new(
            session_id.as_deref(),
            agent_id.as_deref(),
        );
        let skill_message = user_message_from_source(
            &expanded_prompt,
            compaction::invoked_skills::context_epoch(scope),
            &desc.name,
            &skill_path,
            desc.dynamic_body.as_ref().map_or_else(
                || compaction::invoked_skills::definition_digest(&desc.body),
                |builder| {
                    builder.activation_definition_digest().unwrap_or_else(|| {
                        compaction::invoked_skills::definition_digest(
                            &format!(
                                "bundled-command:{}",
                                desc.name.string_at("").unwrap_or_default()
                            )
                            .into(),
                        )
                    })
                },
            ),
        );
        let new_messages = vec![skill_message];

        let mut md: LogEventMetadata = HashMap::new();
        md.insert(
            "duration_ms".into(),
            AnalyticsValue::Int(started.elapsed().as_millis() as i64),
        );
        md.insert(
            "descriptor_len".into(),
            AnalyticsValue::Int(descriptor_len as i64),
        );
        md.insert(
            "descriptor_truncated".into(),
            AnalyticsValue::Bool(truncated),
        );
        bus.log_event(SKILL_COMPLETED, md).await;

        // Inline output union (TS `:301-326`). `allowedTools` and `model` are
        // optional — omitted when empty/absent — matching the TS `.optional()`
        // surfacing. `commandName` is the normalized name. `body`/`args`/
        // `descriptor_truncated` ride along as extra fields (Rust substitute
        // for actually forking).
        //
        // Supply the same compact result to direct tool invokers (including
        // agents) and the main loop. The body has its own revocable activation.
        let model_text = join_source_parts(&["Launching skill: ".into(), command_name.clone()]);
        let mut fields = vec![
            ("success".to_string(), generated_projection(&json!(true))),
            ("commandName".to_string(), command_name.clone()),
            ("status".to_string(), "inline".into()),
            ("body".to_string(), desc.body.clone()),
            (
                "descriptor_truncated".to_string(),
                generated_projection(&json!(truncated)),
            ),
            ("model_content".to_string(), model_text.clone()),
        ];
        // Capture the model override BEFORE `desc.model` is moved into the
        // result JSON below — it feeds the SKILLEXEC.3 `context_modifier`.
        let model_override = desc.model.clone();

        if !desc.allowed_tools.is_empty() {
            fields.push((
                "allowedTools".to_string(),
                projection_array(
                    desc.allowed_tools
                        .into_iter()
                        .map(Utf16JsonProjection::from)
                        .collect(),
                ),
            ));
        }
        if let Some(model) = desc.model {
            fields.push(("model".to_string(), model.into()));
        }
        if let Some(args) = args {
            fields.push(("args".to_string(), args));
        }
        let data = projection_object(fields);

        // Resolve a frontmatter model against the live model and profile after
        // dispatch. A skill model has no independent profile; qualified model
        // references and route-scoped aliases are resolved by the host catalog.
        let context_modifier: Option<tool_api::ContextModifier> =
            model_override.map(|model| -> tool_api::ContextModifier {
                Box::new(move |mut ctx: ToolUseContext| {
                    ctx.options.main_loop_model = model;
                    ctx.options.model_profile = None;
                    ctx
                })
            });

        Ok(ToolCallResult {
            data,
            model_content: Some(model_text),
            new_messages,
            context_modifier,
            is_error: false,
            mcp_meta: None,
            subagent_hooks_fired: false,
        })
    }
}

#[cfg(test)]
#[path = "skill_test.rs"]
mod skill_test;
