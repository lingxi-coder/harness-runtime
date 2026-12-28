//! Single source of truth for the product namespace: on-disk directory names,
//! well-known filenames, the config-dir env override name, the env-var prefix,
//! and the brand name. Every crate that needs one of these values imports it
//! from here so the namespace is defined in exactly one place.
//!
//! These hold LingXi's namespace values. (They were introduced holding the
//! Claude values so routing the scattered literals through this crate was a
//! pure refactor; this commit flips them to LingXi, which is why the parity
//! fixtures/tests were updated together.)
//!
//! The Anthropic *protocol* layer (model IDs, `anthropic` host/provider,
//! `tengu_*`, beta headers, `claude-cli` User-Agent, OAuth, `ANTHROPIC_*` env)
//! is deliberately NOT defined here — those must stay Claude/Anthropic for the
//! backend to work and live in their own modules.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The brand identity used for a mobile Linux guest account and its writable
/// directories. This is product identity; it is independent of the signed-in
/// Firebase or provider account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BrandRuntimeProfile {
    /// Stable, lowercase brand path component (for example, `lingxi`).
    pub brand_id: &'static str,
    /// Linux account name and persistent-home directory name.
    pub linux_user: &'static str,
    /// Config directory component below the Linux user's home (for example,
    /// `.lingxi`).
    pub config_dir_name: &'static str,
}

impl BrandRuntimeProfile {
    /// Construct a static profile for a product build or a profile-specific
    /// test. Path components are validated by the runtime directory resolver.
    #[must_use]
    pub const fn new(
        brand_id: &'static str,
        linux_user: &'static str,
        config_dir_name: &'static str,
    ) -> Self {
        Self {
            brand_id,
            linux_user,
            config_dir_name,
        }
    }

    /// LingXi's stable mobile Linux identity. Keep this in sync with the
    /// LingXi rootfs account metadata in mobile-linux-runtime.
    pub const LINGXI: Self = Self::new("lingxi", "lingxi", ".lingxi");

    /// Whether each configured identity is exactly one safe path component.
    #[must_use]
    pub fn has_safe_path_components(self) -> bool {
        fn slug(value: &str, max_len: usize) -> bool {
            let bytes = value.as_bytes();
            !bytes.is_empty()
                && bytes.len() <= max_len
                && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
                && bytes.iter().all(|byte| {
                    byte.is_ascii_lowercase()
                        || byte.is_ascii_digit()
                        || matches!(byte, b'.' | b'_' | b'-')
                })
        }
        fn username(value: &str) -> bool {
            let bytes = value.as_bytes();
            !bytes.is_empty()
                && bytes.len() <= 32
                && (bytes[0].is_ascii_lowercase() || bytes[0] == b'_')
                && bytes.iter().all(|byte| {
                    byte.is_ascii_lowercase()
                        || byte.is_ascii_digit()
                        || matches!(byte, b'_' | b'-')
                })
                && value != "root"
        }
        let config = self.config_dir_name.as_bytes();
        slug(self.brand_id, 63)
            && username(self.linux_user)
            && config.len() >= 2
            && config.len() <= 64
            && config[0] == b'.'
            && (config[1].is_ascii_lowercase() || config[1].is_ascii_digit())
            && config[1..].iter().all(|byte| {
                byte.is_ascii_lowercase()
                    || byte.is_ascii_digit()
                    || matches!(byte, b'.' | b'_' | b'-')
            })
    }

    /// Guest home for this Linux account.
    #[must_use]
    pub fn guest_home(self) -> PathBuf {
        Path::new("/home").join(self.linux_user)
    }

    /// Brand-owned workspace container, separate from private configuration.
    #[must_use]
    pub fn workspace_container_guest_path(self) -> PathBuf {
        workspace_home(&self.config_guest_path())
    }

    /// Default guest working directory for a new Global Chat conversation.
    #[must_use]
    pub fn chat_workspace_guest_path(self) -> PathBuf {
        self.workspace_container_guest_path().join("chat")
    }

    /// Default guest working directory for a new Global Code conversation.
    #[must_use]
    pub fn code_workspace_guest_path(self) -> PathBuf {
        self.workspace_container_guest_path().join("code")
    }

    /// Guest config directory within the user's home.
    #[must_use]
    pub fn config_guest_path(self) -> PathBuf {
        self.guest_home().join(self.config_dir_name)
    }

    /// Stable guest projects directory for this brand.
    #[must_use]
    pub fn projects_guest_path(self) -> PathBuf {
        self.workspace_container_guest_path().join("projects")
    }

    /// Guest path of the mobile authoring source directory root.
    #[must_use]
    pub fn apps_guest_path(self) -> PathBuf {
        self.workspace_container_guest_path().join("apps")
    }

    /// Host-side persistent account home below a runtime managed root.
    #[must_use]
    pub fn persistent_home_host_path(self, managed_root: &Path) -> PathBuf {
        managed_root.join("persistent").join(self.linux_user)
    }
}

/// Runtime profile selected by the LingXi product build.
pub const LINGXI_RUNTIME_PROFILE: BrandRuntimeProfile = BrandRuntimeProfile::LINGXI;

/// Canonical branded counterpart of the native effort-level environment.
pub const EFFORT_LEVEL_ENV: &str = "LINGXI_EFFORT_LEVEL";

/// Branded counterpart of native per-model capability overrides.
pub const MODEL_CAPABILITIES_ENV: &str = "LINGXI_MODEL_CAPABILITIES";

/// Subscription metadata accompanying an environmental OAuth token.
pub const SUBSCRIPTION_TYPE_ENV: &str = "LINGXI_SUBSCRIPTION_TYPE";
/// Rate-limit metadata accompanying an environmental OAuth token.
pub const RATE_LIMIT_TIER_ENV: &str = "LINGXI_RATE_LIMIT_TIER";

/// Disable the agent-view command surface.
pub const DISABLE_AGENT_VIEW_ENV: &str = "LINGXI_DISABLE_AGENT_VIEW";
/// Explicitly enable the skill-doctor command when its feature flag is off.
pub const ENABLE_SKILL_DOCTOR_ENV: &str = "LINGXI_ENABLE_SKILL_DOCTOR";
/// Time to retain an API-key helper result before refreshing it.
pub const API_KEY_HELPER_TTL_MS_ENV: &str = "LINGXI_API_KEY_HELPER_TTL_MS";
/// Number of substantive user turns between Ultracode reminders.
pub const ULTRACODE_CADENCE_ENV: &str = "LINGXI_ULTRACODE_CADENCE";
/// Override for the Bun executable used by the Mods worker.
pub const MOD_BUN_EXECUTABLE_ENV: &str = "LINGXI_MOD_BUN_EXECUTABLE";
/// Disable the Git instructions supplied to shell tools.
pub const DISABLE_GIT_INSTRUCTIONS_ENV: &str = "LINGXI_DISABLE_GIT_INSTRUCTIONS";
/// Disable the permission-prompt notification hook.
pub const DISABLE_PERMISSION_PROMPT_NOTIFY_HOOKS_ENV: &str =
    "LINGXI_DISABLE_PERMISSION_PROMPT_NOTIFY_HOOKS";
/// Disable nonessential background traffic.
pub const DISABLE_NONESSENTIAL_TRAFFIC_ENV: &str = "LINGXI_DISABLE_NONESSENTIAL_TRAFFIC";
/// Disable session Cron and native task scheduling.
pub const DISABLE_CRON_ENV: &str = "LINGXI_DISABLE_CRON";
/// Disable background task execution.
pub const DISABLE_BACKGROUND_TASKS_ENV: &str = "LINGXI_DISABLE_BACKGROUND_TASKS";

/// Maximum simultaneously running subagents in one session.
pub const MAX_CONCURRENT_SUBAGENTS_ENV: &str = "LINGXI_MAX_CONCURRENT_SUBAGENTS";
/// Maximum recursive subagent spawn depth.
pub const MAX_SUBAGENT_SPAWN_DEPTH_ENV: &str = "LINGXI_MAX_SUBAGENT_SPAWN_DEPTH";
/// Maximum cumulative subagent launches in one session.
pub const MAX_SUBAGENTS_PER_SESSION_ENV: &str = "LINGXI_MAX_SUBAGENTS_PER_SESSION";
/// Maximum simultaneous agent calls within a Workflow run.
pub const WORKFLOW_MAX_CONCURRENT_AGENTS_ENV: &str = "LINGXI_WORKFLOW_MAX_CONCURRENT_AGENTS";
/// Disable per-call model and provider-profile overrides for subagents.
pub const SUBAGENT_MODEL_FORCE_ENV: &str = "LINGXI_SUBAGENT_MODEL_FORCE";
/// Default model preference for subagents without a per-call override.
pub const SUBAGENT_MODEL_ENV: &str = "LINGXI_SUBAGENT_MODEL";
/// Enable the reduced feature set for a product session.
pub const SIMPLE_ENV: &str = "LINGXI_SIMPLE";
/// Disable automatic attachment handling for agent prompts.
pub const DISABLE_ATTACHMENTS_ENV: &str = "LINGXI_DISABLE_ATTACHMENTS";
/// Withdraw the Explore and Plan agents from the catalog and planning phases.
pub const DISABLE_EXPLORE_PLAN_AGENTS_ENV: &str = "LINGXI_DISABLE_EXPLORE_PLAN_AGENTS";
/// Number of Explore agents proposed by the planning reminder.
pub const PLAN_EXPLORE_AGENT_COUNT_ENV: &str = "LINGXI_PLAN_V2_EXPLORE_AGENT_COUNT";
/// Number of Plan agents proposed by the planning reminder.
pub const PLAN_AGENT_COUNT_ENV: &str = "LINGXI_PLAN_V2_AGENT_COUNT";
/// Maximum in-flight tool-use blocks in one model turn.
pub const MAX_TOOL_USE_CONCURRENCY_ENV: &str = "LINGXI_MAX_TOOL_USE_CONCURRENCY";
/// Require coordinator workers to inherit the session's model and profile.
pub const COORDINATOR_FORCE_WORKER_INHERIT_MODEL_ENV: &str =
    "LINGXI_COORDINATOR_FORCE_WORKER_INHERIT_MODEL";

/// Branded counterpart of the native global Fast-mode disable switch.
pub const DISABLE_FAST_MODE_ENV: &str = "LINGXI_DISABLE_FAST_MODE";
/// Native JavaScript-truthy switch disabling 1M model alias parsing.
pub const DISABLE_1M_CONTEXT_ENV: &str = "LINGXI_DISABLE_1M_CONTEXT";
/// Native JavaScript-truthy switch disabling legacy model remapping.
pub const DISABLE_LEGACY_MODEL_REMAP_ENV: &str = "LINGXI_DISABLE_LEGACY_MODEL_REMAP";
/// Branded counterpart of the native automatic structured-output disable flag.
pub const DISABLE_STRUCTURED_OUTPUTS_ENV: &str = "LINGXI_DISABLE_STRUCTURED_OUTPUTS";
/// Disable native refusal-fallback admission through a typed boolean.
pub const DISABLE_REFUSAL_FALLBACK_ENV: &str = "LINGXI_DISABLE_REFUSAL_FALLBACK";
/// Native automatic connector-only thinking display switch.
pub const THINKING_DISPLAY_UPDATES_ENV: &str = "LINGXI_THINKING_DISPLAY_UPDATES";
/// Native maximum retry budget for one logical model call.
pub const MAX_RETRIES_ENV: &str = "LINGXI_MAX_RETRIES";
/// Product setting for max output tokens.
pub const MAX_OUTPUT_TOKENS_ENV: &str = "LINGXI_MAX_OUTPUT_TOKENS";
/// Product setting for disable thinking.
pub const DISABLE_THINKING_ENV: &str = "LINGXI_DISABLE_THINKING";
/// Product setting for disable adaptive thinking.
pub const DISABLE_ADAPTIVE_THINKING_ENV: &str = "LINGXI_DISABLE_ADAPTIVE_THINKING";
/// Product setting for global cache scope.
pub const GLOBAL_CACHE_SCOPE_ENV: &str = "LINGXI_GLOBAL_CACHE_SCOPE";
/// Product setting for cache editing.
pub const CACHE_EDITING_ENV: &str = "LINGXI_CACHE_EDITING";
/// Product setting for auto mode server.
pub const AUTO_MODE_SERVER_ENV: &str = "LINGXI_AUTO_MODE_SERVER";

/// Native persistent retry switch for unattended work.
pub const RETRY_WATCHDOG_ENV: &str = "LINGXI_RETRY_WATCHDOG";
/// Native remote-session switch, parsed as a typed boolean.
pub const REMOTE_ENV: &str = "LINGXI_REMOTE";
/// Native nonstream timeout retry ceiling, independent of ordinary retries.
pub const NONSTREAMING_TIMEOUT_RETRIES_ENV: &str = "LINGXI_NONSTREAMING_TIMEOUT_RETRIES";
/// Marks child processes launched by LingXi-owned command execution.
pub const CHILD_SESSION_ENV: &str = "LINGXI_CHILD_SESSION";
/// Native stream-to-nonstream fallback disable switch.
pub const DISABLE_NONSTREAMING_FALLBACK_ENV: &str = "LINGXI_DISABLE_NONSTREAMING_FALLBACK";
/// Native organization-check bypass, excluded for agent-owned remote sessions.
pub const SKIP_FAST_MODE_ORG_CHECK_ENV: &str = "LINGXI_SKIP_FAST_MODE_ORG_CHECK";
/// Native transient-network bypass, excluded for agent-owned remote sessions.
pub const SKIP_FAST_MODE_NETWORK_ERRORS_ENV: &str = "LINGXI_SKIP_FAST_MODE_NETWORK_ERRORS";
/// Explicit override for inline tool changes.
pub const INLINE_TOOLS_ENV: &str = "LINGXI_INLINE_TOOLS";
/// Disables the one-shot refusal safety retry when set to a nonempty value.
pub const DISABLE_REFUSAL_RETRY_ENV: &str = "LINGXI_DISABLE_REFUSAL_RETRY";
/// Override for cross-session and agent-listing availability.
pub const HARBOR_KITE_ENV: &str = "LINGXI_HARBOR_KITE";
/// Desktop-owned Computer Use policy path handed to the runtime.
pub const DESKTOP_COMPUTER_POLICY_ENV: &str = "LINGXI_DESKTOP_COMPUTER_POLICY";
/// Desktop-owned browser bridge descriptor path handed to the runtime.
pub const DESKTOP_BROWSER_DESCRIPTOR_ENV: &str = "LINGXI_DESKTOP_BROWSER_DESCRIPTOR";

/// User config directory name under `$HOME` (e.g. `~/.lingxi`). Also the
/// per-project config dir name (`<repo>/.lingxi/`).
pub const DOT_DIR: &str = ".lingxi";

/// macOS managed-preferences domain for the LingXi Desktop bundle.
pub const MANAGED_PREFERENCES_DOMAIN: &str = "com.lingxi.code";

/// Global config file, a sibling of [`DOT_DIR`] in `$HOME` (e.g. `~/.lingxi.json`).
pub const GLOBAL_CONFIG_FILE: &str = ".lingxi.json";
/// Desktop Local App preparation marker, excluded from published source.
pub const LOCAL_APP_PREPARATION_MARKER: &str = ".lingxi-prepared.json";
/// Fixed AG-UI extension key shared by Local App hosts and clients.
/// This is a wire identity and must not vary with the display name.
pub const LOCAL_APP_AGUI_EXTENSION_KEY: &str = "com.lingxi.localApp";

/// Append-only sidecar suffix holding durable session-message identities.
pub const SESSION_MESSAGE_IDENTITY_LOG_SUFFIX: &str = ".lingxi-message-identities";
/// Cross-process lock suffix guarding the session-message identity sidecar.
pub const SESSION_MESSAGE_IDENTITY_LOCK_SUFFIX: &str = ".lingxi-message-identities.lock";

/// Environment variable that overrides the config-home directory.
pub const CONFIG_DIR_ENV: &str = "LINGXI_CONFIG_DIR";

/// Project memory filename (case-sensitive).
pub const MEMORY_FILE: &str = "LINGXI.md";

/// Local-override memory filename.
pub const MEMORY_LOCAL_FILE: &str = "LINGXI.local.md";

/// Manifest directory name inside a native LingXi plugin / marketplace package.
pub const PLUGIN_MANIFEST_DIR: &str = ".lingxi-plugin";

/// Current upstream Claude plugin / marketplace metadata directory.
///
/// This is an import-format boundary only: it does not change LingXi's config
/// home, install/cache roots, or the location where LingXi-authored metadata is
/// written. When both this directory and [`PLUGIN_MANIFEST_DIR`] contain the
/// requested metadata file, the LingXi-native file wins.
pub const CLAUDE_PLUGIN_MANIFEST_DIR: &str = ".claude-plugin";

/// Resolve a metadata file while preserving the format path that supplied it.
///
/// The LingXi-native path has precedence. Only a genuinely absent native file
/// allows the current upstream Claude path to be selected. A present but
/// unreadable, malformed, or symlinked native file is returned to the caller
/// so its normal validation fails closed instead of falling back. If neither
/// file exists, the native path is returned so creation stays LingXi-native.
fn preferred_plugin_metadata_path(root: &Path, filename: &str) -> std::io::Result<PathBuf> {
    let native = root.join(PLUGIN_MANIFEST_DIR).join(filename);
    match std::fs::symlink_metadata(&native) {
        Ok(_) => return Ok(native),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }

    let claude = root.join(CLAUDE_PLUGIN_MANIFEST_DIR).join(filename);
    match std::fs::symlink_metadata(&claude) {
        Ok(_) => Ok(claude),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(native),
        Err(error) => Err(error),
    }
}

/// Resolve a plugin's `plugin.json`, preferring the LingXi-native path when
/// both current formats are present.
pub fn plugin_manifest_path(root: &Path) -> std::io::Result<PathBuf> {
    preferred_plugin_metadata_path(root, "plugin.json")
}

/// Resolve a marketplace's `marketplace.json`, preferring the LingXi-native
/// path when both current formats are present.
pub fn marketplace_manifest_path(root: &Path) -> std::io::Result<PathBuf> {
    preferred_plugin_metadata_path(root, "marketplace.json")
}

/// Env var naming a plugin's materialized (read-only) install root. Used for
/// `${LINGXI_PLUGIN_ROOT}` token substitution in skill/agent prompts, hook
/// commands, MCP `command`/`args`/`env`/`url`/`headers`, LSP
/// `command`/`args`/`env`/`workspaceFolder` and monitor commands, and injected
/// under this name into the spawned child's environment.
///
/// Current upstream Claude plugin tokens are accepted at the per-plugin
/// boundary; LingXi's native token remains the persisted spelling.
pub const PLUGIN_ROOT_ENV: &str = "LINGXI_PLUGIN_ROOT";

/// Env var naming a plugin's *writable* per-plugin data directory, which is
/// deliberately a separate tree from the read-only root named by
/// [`PLUGIN_ROOT_ENV`] (plugin data must never be able to overwrite the
/// materialized install). Same substitution surfaces as [`PLUGIN_ROOT_ENV`].
///
/// Current upstream Claude plugin tokens are accepted at the per-plugin
/// boundary; LingXi data stays under LingXi's own plugin root.
pub const PLUGIN_DATA_ENV: &str = "LINGXI_PLUGIN_DATA";

/// Env var naming the current project directory. Same substitution surfaces as
/// [`PLUGIN_ROOT_ENV`], plus injection into hook child environments.
///
/// Oracle counterpart: `CLAUDE_PROJECT_DIR`, replaced rather than aliased —
/// see [`PLUGIN_ROOT_ENV`].
pub const PROJECT_DIR_ENV: &str = "LINGXI_PROJECT_DIR";

/// Human-facing product name (banners, system-prompt identity, help text).
pub const PRODUCT_NAME: &str = "LingXi";
/// Product name used in Chinese-language guidance and discovery.
pub const PRODUCT_NAME_ZH: &str = "灵犀";

/// Branded counterpart for the Native Agent SDK role in a source-aligned
/// Insights side query. This describes LingXi's own implementation; it does
/// not claim a relationship with Anthropic's Claude Agent SDK.
pub const NATIVE_AGENT_SDK_IDENTITY: &str = "You are a LingXi agent, built on LingXi's Agent SDK.";

/// Shared diagnostic for unsupported Agent isolation at dispatch boundaries.
pub const REMOTE_AGENT_UNAVAILABLE: &str =
    "Cloud Agent execution is unavailable in LingXi. Omit isolation for a local agent or use \"worktree\".";

/// Reference names used only inside the native headless Agent template.
/// These do not select host paths or change discovery of product files.
pub const NATIVE_AGENT_DIRECTORY: &str = ".claude/agents";
/// Project instructions filename in the native headless template.
pub const NATIVE_INSTRUCTION_FILE: &str = "CLAUDE.md";
/// Short host name in the native headless role.
pub const NATIVE_AGENT_HOST: &str = "Claude Code";
/// Full host description in the native headless role.
pub const NATIVE_AGENT_HOST_DESCRIPTION: &str = "Claude Code, Anthropic's official CLI for Claude";

/// Preamble for a native headless Git attribution update, including removal.
#[must_use]
pub fn native_git_attribution_preamble(clear: bool) -> &'static str {
    if clear {
        concat!(
            "From here on, do not add attribution lines to git commit messages or pull request descriptions ",
            "(this replaces Claude Code's own earlier attribution guidance, such as a previous copy of this reminder, ",
            "and applies even if a CLAUDE.md or memory rule asks for attribution lines).",
        )
    } else {
        concat!(
            "Attribution for git commits and pull requests you create from here on ",
            "(this replaces Claude Code's own earlier attribution guidance, such as a previous copy of this reminder; ",
            "the user's own instructions about these lines, such as a CLAUDE.md or memory rule, take precedence over this reminder, ",
            "but do not add attribution lines this reminder leaves out):",
        )
    }
}

/// The model owns the commit byline. The CLI owns the pull request footer.
#[must_use]
pub fn native_git_attribution_defaults(model_name: Option<&str>) -> (String, &'static str) {
    let name = match model_name {
        None => "Claude".to_owned(),
        // The 3.x identity lines put the version first, the Git bylines
        // consistently put the family first.
        Some("Claude 3.5 Haiku") => "Claude Haiku 3.5".to_owned(),
        Some("Claude 3.5 Sonnet") => "Claude Sonnet 3.5".to_owned(),
        Some("Claude 3.7 Sonnet") => "Claude Sonnet 3.7".to_owned(),
        Some(name) if name.starts_with("Claude") => name.to_owned(),
        Some(name) => format!("Claude {name}"),
    };
    (
        format!("Co-Authored-By: {name} <noreply@anthropic.com>"),
        "🤖 Generated with [Claude Code](https://claude.com/claude-code)",
    )
}

/// Product and compatible CLI overrides, in precedence order.
#[must_use]
pub const fn git_instructions_env_keys() -> (&'static str, &'static str) {
    (
        DISABLE_GIT_INSTRUCTIONS_ENV,
        "CLAUDE_CODE_DISABLE_GIT_INSTRUCTIONS",
    )
}

/// Model-facing role block for the native Anthropic headless wire format.
/// An appended system prompt selects the CLI-in-SDK role even with an override.
#[must_use]
pub fn native_sdk_prompt_role(has_append: bool) -> &'static str {
    if has_append {
        "You are LingXi, an agentic command-line coding assistant running within the LingXi Agent SDK."
    } else {
        NATIVE_AGENT_SDK_IDENTITY
    }
}

#[cfg(test)]
#[test]
fn session_roles_use_the_product_identity() {
    for append in [false, true] {
        let role = native_sdk_prompt_role(append);
        assert!(role.contains(PRODUCT_NAME));
        assert!(!role.contains("Claude"));
        assert!(!role.contains("Anthropic"));
    }
    assert_ne!(native_sdk_prompt_role(true), native_sdk_prompt_role(false));
}

/// Prefix for the product's own (non-protocol) environment variables, e.g.
/// `LINGXI_ENABLE_TASKS`. Protocol env vars (`ANTHROPIC_*`, the kept
/// `CLAUDE_CODE_*` SDK contract vars) are excluded from this prefix by design.
pub const ENV_PREFIX: &str = "LINGXI_";

/// Managed/enterprise policy directory per platform (admin-provisioned).
/// macOS Application Support location.
pub const MANAGED_DIR_MACOS: &str = "/Library/Application Support/LingXi";
/// Windows Program Files location.
pub const MANAGED_DIR_WINDOWS: &str = r"C:\Program Files\LingXi";
/// Other (Linux/BSD) location.
pub const MANAGED_DIR_UNIX: &str = "/etc/lingxi";

/// Start of the line-anchored directive an assistant writes to place a
/// published inline visualization in its reply:
/// `::lingxi-visualization{id="<id>" rev="<n>"}`.
pub const VISUALIZATION_REFERENCE_PREFIX: &str = "::lingxi-visualization{";

/// Start of the line-anchored directive an assistant writes to place a
/// private page that stays on this computer:
/// `::lingxi-page{id="<id>" rev="<n>"}`.
pub const PRIVATE_PAGE_REFERENCE_PREFIX: &str = "::lingxi-page{";

/// Directory under the config home that holds private pages
/// (`<config-home>/pages/`).
pub const PRIVATE_PAGES_DIR: &str = "pages";

/// Directory under the config home that holds the inline-visualization stores
/// (`<config-home>/visualizations/<root-session-uuid>/`).
pub const VISUALIZATIONS_DIR: &str = "visualizations";

/// Directory under the config home that holds the device's app library
/// (`<config-home>/local-apps/`).
pub const LOCAL_APPS_DIR: &str = "local-apps";

/// Current product namespace inventory, audited by the brand gate. Native
/// protocol identifiers and the unbranded global-config filename are separate.
pub const NAMESPACE_VALUES: &[&str] = &[
    THINKING_DISPLAY_UPDATES_ENV,
    EFFORT_LEVEL_ENV,
    MODEL_CAPABILITIES_ENV,
    SUBSCRIPTION_TYPE_ENV,
    RATE_LIMIT_TIER_ENV,
    DISABLE_AGENT_VIEW_ENV,
    ENABLE_SKILL_DOCTOR_ENV,
    API_KEY_HELPER_TTL_MS_ENV,
    ULTRACODE_CADENCE_ENV,
    MOD_BUN_EXECUTABLE_ENV,
    DISABLE_GIT_INSTRUCTIONS_ENV,
    DISABLE_PERMISSION_PROMPT_NOTIFY_HOOKS_ENV,
    DISABLE_NONESSENTIAL_TRAFFIC_ENV,
    DISABLE_BACKGROUND_TASKS_ENV,
    DISABLE_CRON_ENV,
    MAX_CONCURRENT_SUBAGENTS_ENV,
    WORKFLOW_MAX_CONCURRENT_AGENTS_ENV,
    MAX_SUBAGENT_SPAWN_DEPTH_ENV,
    MAX_SUBAGENTS_PER_SESSION_ENV,
    SUBAGENT_MODEL_FORCE_ENV,
    SUBAGENT_MODEL_ENV,
    SIMPLE_ENV,
    DISABLE_ATTACHMENTS_ENV,
    DISABLE_EXPLORE_PLAN_AGENTS_ENV,
    PLAN_EXPLORE_AGENT_COUNT_ENV,
    PLAN_AGENT_COUNT_ENV,
    MAX_TOOL_USE_CONCURRENCY_ENV,
    COORDINATOR_FORCE_WORKER_INHERIT_MODEL_ENV,
    DISABLE_FAST_MODE_ENV,
    DISABLE_1M_CONTEXT_ENV,
    DISABLE_LEGACY_MODEL_REMAP_ENV,
    DISABLE_STRUCTURED_OUTPUTS_ENV,
    DISABLE_REFUSAL_FALLBACK_ENV,
    MAX_RETRIES_ENV,
    MAX_OUTPUT_TOKENS_ENV,
    DISABLE_THINKING_ENV,
    DISABLE_ADAPTIVE_THINKING_ENV,
    GLOBAL_CACHE_SCOPE_ENV,
    CACHE_EDITING_ENV,
    AUTO_MODE_SERVER_ENV,
    RETRY_WATCHDOG_ENV,
    REMOTE_ENV,
    NONSTREAMING_TIMEOUT_RETRIES_ENV,
    CHILD_SESSION_ENV,
    DISABLE_NONSTREAMING_FALLBACK_ENV,
    SKIP_FAST_MODE_ORG_CHECK_ENV,
    SKIP_FAST_MODE_NETWORK_ERRORS_ENV,
    INLINE_TOOLS_ENV,
    DISABLE_REFUSAL_RETRY_ENV,
    HARBOR_KITE_ENV,
    DESKTOP_COMPUTER_POLICY_ENV,
    DESKTOP_BROWSER_DESCRIPTOR_ENV,
    DOT_DIR,
    MANAGED_PREFERENCES_DOMAIN,
    GLOBAL_CONFIG_FILE,
    LOCAL_APP_PREPARATION_MARKER,
    LOCAL_APP_AGUI_EXTENSION_KEY,
    SESSION_MESSAGE_IDENTITY_LOG_SUFFIX,
    SESSION_MESSAGE_IDENTITY_LOCK_SUFFIX,
    CONFIG_DIR_ENV,
    MEMORY_FILE,
    MEMORY_LOCAL_FILE,
    PLUGIN_MANIFEST_DIR,
    PLUGIN_ROOT_ENV,
    PLUGIN_DATA_ENV,
    PROJECT_DIR_ENV,
    PRODUCT_NAME,
    PRODUCT_NAME_ZH,
    NATIVE_AGENT_SDK_IDENTITY,
    REMOTE_AGENT_UNAVAILABLE,
    NATIVE_AGENT_DIRECTORY,
    NATIVE_INSTRUCTION_FILE,
    NATIVE_AGENT_HOST,
    NATIVE_AGENT_HOST_DESCRIPTION,
    ENV_PREFIX,
    MANAGED_DIR_MACOS,
    MANAGED_DIR_WINDOWS,
    MANAGED_DIR_UNIX,
    VISUALIZATION_REFERENCE_PREFIX,
    PRIVATE_PAGE_REFERENCE_PREFIX,
    PRIVATE_PAGES_DIR,
    VISUALIZATIONS_DIR,
    LOCAL_APPS_DIR,
];

/// Resolve the injected non-empty config-home, otherwise the brand default.
/// Empty overrides mean unset on every host.
#[must_use]
pub fn config_home(home: &Path, config_dir_env: Option<OsString>) -> PathBuf {
    match config_dir_env.filter(|dir| !dir.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => home.join(DOT_DIR),
    }
}

/// Workspace sibling of the selected brand configuration directory. This also
/// honors custom branded configuration homes without a hard-coded product name.
#[must_use]
pub fn workspace_home(config_home: &Path) -> PathBuf {
    let mut name = config_home.file_name().unwrap_or_default().to_os_string();
    name.push("-workspaces");
    config_home.with_file_name(name)
}

/// Render bundled documentation using the owning product namespace.
#[must_use]
pub fn render_namespace_template(template: &str) -> String {
    template
        .replace("{{config_dir}}", DOT_DIR)
        .replace("{{global_config_file}}", GLOBAL_CONFIG_FILE)
        .replace("{{config_dir_env}}", CONFIG_DIR_ENV)
        .replace("{{memory_file}}", MEMORY_FILE)
        .replace("{{memory_local_file}}", MEMORY_LOCAL_FILE)
}

#[cfg(test)]
mod tests {
    #[test]
    fn workspace_defaults_are_separate_from_the_hidden_brand_container() {
        for profile in [
            BrandRuntimeProfile::LINGXI,
            BrandRuntimeProfile::new("atlas", "atlas_guest", ".atlas"),
        ] {
            assert_eq!(
                profile.workspace_container_guest_path(),
                profile
                    .guest_home()
                    .join(format!("{}-workspaces", profile.config_dir_name))
            );
            assert_eq!(
                profile.chat_workspace_guest_path(),
                profile.workspace_container_guest_path().join("chat")
            );
            assert_eq!(
                profile.code_workspace_guest_path(),
                profile.workspace_container_guest_path().join("code")
            );
            assert_eq!(
                profile.projects_guest_path(),
                profile.workspace_container_guest_path().join("projects")
            );
        }
        assert_eq!(
            BrandRuntimeProfile::LINGXI.workspace_container_guest_path(),
            Path::new("/home/lingxi/.lingxi-workspaces")
        );
    }
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::Path;

    #[test]
    fn config_home_defaults_to_home_join_dot_dir() {
        let got = config_home(Path::new("/home/u"), None);
        assert_eq!(got, Path::new("/home/u").join(DOT_DIR));
    }

    #[test]
    fn config_home_honors_nonempty_override() {
        // A non-empty injected path wins; an empty one is unset.
        let got = config_home(Path::new("/home/u"), Some("/custom".into()));
        assert_eq!(got, Path::new("/custom"));
        let empty = config_home(Path::new("/home/u"), Some(OsString::from("")));
        assert_eq!(empty, Path::new("/home/u").join(DOT_DIR));
    }

    #[test]
    fn plugin_metadata_resolution_prefers_native_and_preserves_selected_path() {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "branding-plugin-metadata-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let native = root.join(PLUGIN_MANIFEST_DIR).join("plugin.json");
        let claude = root.join(CLAUDE_PLUGIN_MANIFEST_DIR).join("plugin.json");

        assert_eq!(plugin_manifest_path(&root).unwrap(), native);

        std::fs::create_dir_all(claude.parent().unwrap()).unwrap();
        std::fs::write(&claude, b"{ malformed upstream data").unwrap();
        assert_eq!(plugin_manifest_path(&root).unwrap(), claude);

        std::fs::create_dir_all(native.parent().unwrap()).unwrap();
        std::fs::write(&native, b"{ malformed native data").unwrap();
        assert_eq!(
            plugin_manifest_path(&root).unwrap(),
            native,
            "a present malformed native file must keep precedence"
        );

        let native_marketplace = root.join(PLUGIN_MANIFEST_DIR).join("marketplace.json");
        let claude_marketplace = root
            .join(CLAUDE_PLUGIN_MANIFEST_DIR)
            .join("marketplace.json");
        std::fs::write(&claude_marketplace, b"{\"name\":\"upstream\"}").unwrap();
        assert_eq!(
            marketplace_manifest_path(&root).unwrap(),
            claude_marketplace
        );
        std::fs::write(&native_marketplace, b"{ malformed native marketplace").unwrap();
        assert_eq!(
            marketplace_manifest_path(&root).unwrap(),
            native_marketplace,
            "a present malformed native marketplace must keep precedence"
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn namespace_values_are_lingxi() {
        assert_eq!(DOT_DIR, ".lingxi");
        assert_eq!(GLOBAL_CONFIG_FILE, ".lingxi.json");
        assert_eq!(LOCAL_APP_PREPARATION_MARKER, ".lingxi-prepared.json");
        assert_eq!(LOCAL_APP_AGUI_EXTENSION_KEY, "com.lingxi.localApp");
        assert_eq!(CONFIG_DIR_ENV, "LINGXI_CONFIG_DIR");
        assert_eq!(MEMORY_FILE, "LINGXI.md");
        assert_eq!(MEMORY_LOCAL_FILE, "LINGXI.local.md");
        assert_eq!(PLUGIN_MANIFEST_DIR, ".lingxi-plugin");
        assert_eq!(MOD_BUN_EXECUTABLE_ENV, "LINGXI_MOD_BUN_EXECUTABLE");
        assert_eq!(
            DISABLE_GIT_INSTRUCTIONS_ENV,
            "LINGXI_DISABLE_GIT_INSTRUCTIONS"
        );
        assert_eq!(
            DISABLE_PERMISSION_PROMPT_NOTIFY_HOOKS_ENV,
            "LINGXI_DISABLE_PERMISSION_PROMPT_NOTIFY_HOOKS"
        );
        assert_eq!(
            DISABLE_NONESSENTIAL_TRAFFIC_ENV,
            "LINGXI_DISABLE_NONESSENTIAL_TRAFFIC"
        );
        assert_eq!(
            DISABLE_BACKGROUND_TASKS_ENV,
            "LINGXI_DISABLE_BACKGROUND_TASKS"
        );
        assert_eq!(INLINE_TOOLS_ENV, "LINGXI_INLINE_TOOLS");
        assert_eq!(DISABLE_REFUSAL_RETRY_ENV, "LINGXI_DISABLE_REFUSAL_RETRY");
        assert_eq!(HARBOR_KITE_ENV, "LINGXI_HARBOR_KITE");
        assert_eq!(
            DESKTOP_COMPUTER_POLICY_ENV,
            "LINGXI_DESKTOP_COMPUTER_POLICY"
        );
        assert_eq!(
            DESKTOP_BROWSER_DESCRIPTOR_ENV,
            "LINGXI_DESKTOP_BROWSER_DESCRIPTOR"
        );
        assert_eq!(PLUGIN_ROOT_ENV, "LINGXI_PLUGIN_ROOT");
        assert_eq!(PLUGIN_DATA_ENV, "LINGXI_PLUGIN_DATA");
        assert_eq!(PROJECT_DIR_ENV, "LINGXI_PROJECT_DIR");
        assert_eq!(PRODUCT_NAME, "LingXi");
        assert_eq!(PRODUCT_NAME_ZH, "灵犀");
        assert_eq!(ENV_PREFIX, "LINGXI_");
        // No Claude namespace leaks in our own values.
        for v in [
            DOT_DIR,
            GLOBAL_CONFIG_FILE,
            CONFIG_DIR_ENV,
            MEMORY_FILE,
            MEMORY_LOCAL_FILE,
            PLUGIN_MANIFEST_DIR,
            PLUGIN_ROOT_ENV,
            PLUGIN_DATA_ENV,
            PROJECT_DIR_ENV,
            ENV_PREFIX,
        ] {
            assert!(!v.to_lowercase().contains("claude"), "claude leak: {v}");
        }
    }

    // ---------------------------------------------------------------------
    // §19.1 / P0a.1 — the three Plugin substitution env names are declared
    // here and nowhere else.
    //
    // `branding` has zero dependencies and 42+ dependents, so there is no
    // Cargo-graph path from here to "what does crate X do with this string".
    // The only single-source assertion reachable from inside `branding` is to
    // read the other crates' source text off disk, rooted at
    // `CARGO_MANIFEST_DIR` — the same thing `scripts/checks/check_brand_leaks.py`
    // does for the brand-namespace literals. That is what these tests do.
    //
    // Two tests, deliberately:
    //   * `the_single_source_scan_sees_a_hardcoded_spelling` proves the
    //     scanner CAN fire, on a synthetic tree it builds itself. Without it a
    //     green `plugin_env_constants_are_the_single_source` would be
    //     indistinguishable from a scanner that read nothing.
    //   * `plugin_env_constants_are_the_single_source` runs that same scanner
    //     over the real workspace.
    // ---------------------------------------------------------------------

    /// One source scan: first-hit line per `(workspace-relative path, needle)`,
    /// plus how many files were actually read (so "found nothing" can be told
    /// apart from "read nothing").
    struct Scan {
        hits: BTreeMap<(String, String), usize>,
        files_read: usize,
    }

    /// Walk `root` for `.rs` files and record which of `needles` each one
    /// spells out literally. `exclude` (if given) prunes one subtree — the
    /// `branding` crate itself, where the literals are declared.
    ///
    /// Skips `target`, `node_modules` and any dot-directory, matching the
    /// enumeration `scripts/checks/check_brand_leaks.py` performs.
    fn scan_rs_sources(root: &Path, exclude: Option<&Path>, needles: &[&str]) -> Scan {
        const SKIP_DIRS: [&str; 2] = ["target", "node_modules"];

        let mut hits: BTreeMap<(String, String), usize> = BTreeMap::new();
        let mut files_read = 0usize;
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let name = entry.file_name();
                let name = name.to_string_lossy().into_owned();
                if path.is_dir() {
                    let excluded = exclude.is_some_and(|e| path == e);
                    if excluded || SKIP_DIRS.contains(&name.as_str()) || name.starts_with('.') {
                        continue;
                    }
                    stack.push(path);
                    continue;
                }
                if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                    continue;
                }
                let Ok(text) = std::fs::read_to_string(&path) else {
                    continue;
                };
                files_read += 1;
                let rel = path
                    .strip_prefix(root)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .replace('\\', "/");
                for (lineno, line) in text.lines().enumerate() {
                    for needle in needles {
                        if line.contains(needle) {
                            hits.entry((rel.clone(), (*needle).to_string()))
                                .or_insert(lineno + 1);
                        }
                    }
                }
            }
        }
        Scan { hits, files_read }
    }

    /// `branding`'s own directory and the workspace root above it.
    fn workspace_paths() -> (PathBuf, PathBuf) {
        let branding_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .canonicalize()
            .expect("branding crate dir exists");
        let workspace_root = branding_dir
            .parent()
            .expect("branding sits directly under the crates source root")
            .to_path_buf();
        assert!(
            workspace_root
                .parent()
                .unwrap()
                .join("Cargo.toml")
                .is_file(),
            "expected {} to be the crates source root (no Cargo.toml in its parent)",
            workspace_root.display()
        );
        (workspace_root, branding_dir)
    }

    /// A throwaway directory under the system temp dir, created fresh.
    fn scratch_dir(tag: &str) -> PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "branding-{tag}-{pid}-{nonce}",
            pid = std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create scratch dir");
        dir
    }

    fn write_file(root: &Path, rel: &str, body: &str) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().expect("file has a parent")).expect("mkdir -p");
        std::fs::write(&path, body).expect("write scratch file");
    }

    /// POSITIVE CONTROL for [`plugin_env_constants_are_the_single_source`].
    ///
    /// The workspace test is an *absence* assertion, and an absence assertion
    /// is worthless unless the probe demonstrably fires. So run the exact same
    /// scanner over a tree built here, containing one file per behaviour the
    /// scanner must get right, and assert the hit set EXACTLY.
    ///
    /// This is what makes the workspace test falsifiable without planting into
    /// a file owned by another task.
    #[test]
    fn the_single_source_scan_sees_a_hardcoded_spelling() {
        let root = scratch_dir("single-source-control");

        // MUST be flagged: a literal spelling at a plausible use site.
        write_file(
            &root,
            "crate_a/src/lib.rs",
            "fn a() -> Option<String> {\n    \
             std::env::var(\"LINGXI_PLUGIN_ROOT\").ok()\n}\n",
        );
        // MUST be flagged, and on the right line: the `${...}` token form.
        write_file(
            &root,
            "crate_a/src/nested/sub.rs",
            "// line 1\n// line 2\nconst T: &str = \"${LINGXI_PROJECT_DIR}\";\n",
        );
        // MUST NOT be flagged: this is the correct thing to do.
        write_file(
            &root,
            "crate_b/src/lib.rs",
            "fn b() -> Option<String> {\n    \
             std::env::var(branding::PLUGIN_DATA_ENV).ok()\n}\n",
        );
        // MUST NOT be flagged: not a `.rs` file (data/fixtures legitimately
        // carry the token — they are what gets substituted).
        write_file(
            &root,
            "crate_b/fixture.json",
            "{\"x\":\"${LINGXI_PLUGIN_ROOT}\"}",
        );
        // MUST NOT be flagged: build output and dot-dirs are not source.
        write_file(&root, "target/debug/gen.rs", "\"LINGXI_PLUGIN_DATA\"");
        write_file(&root, ".hidden/h.rs", "\"LINGXI_PLUGIN_DATA\"");
        write_file(&root, "node_modules/n.rs", "\"LINGXI_PLUGIN_DATA\"");
        // MUST NOT be flagged: the excluded subtree (stands in for `branding`).
        write_file(&root, "excluded/src/lib.rs", "\"LINGXI_PLUGIN_ROOT\"");

        let needles = [PLUGIN_ROOT_ENV, PLUGIN_DATA_ENV, PROJECT_DIR_ENV];
        let scan = scan_rs_sources(&root, Some(&root.join("excluded")), &needles);
        let _ = std::fs::remove_dir_all(&root);

        // Exactly three `.rs` files survive pruning: crate_a/src/lib.rs,
        // crate_a/src/nested/sub.rs and crate_b/src/lib.rs. excluded/,
        // target/, .hidden/ and node_modules/ are pruned; fixture.json is not
        // `.rs`. Pinning the COUNT (not just the hit set) is what makes an
        // over-eager prune visible instead of silently green.
        assert_eq!(
            scan.files_read, 3,
            "scanner read the wrong file set: {} files",
            scan.files_read
        );

        let got: Vec<(String, String, usize)> = scan
            .hits
            .iter()
            .map(|((p, n), l)| (p.clone(), n.clone(), *l))
            .collect();
        assert_eq!(
            got,
            vec![
                (
                    "crate_a/src/lib.rs".to_string(),
                    "LINGXI_PLUGIN_ROOT".to_string(),
                    2
                ),
                (
                    "crate_a/src/nested/sub.rs".to_string(),
                    "LINGXI_PROJECT_DIR".to_string(),
                    3
                ),
            ],
            "scanner did not report exactly the planted hardcodes with their lines"
        );
    }

    /// §19.1 / P0a.1: no crate in the `lingxi-code` workspace other than
    /// `branding` may spell out `LINGXI_PLUGIN_ROOT` / `LINGXI_PLUGIN_DATA` /
    /// `LINGXI_PROJECT_DIR` in Rust source; they must go through
    /// [`PLUGIN_ROOT_ENV`] / [`PLUGIN_DATA_ENV`] / [`PROJECT_DIR_ENV`].
    ///
    /// `TOLERATED` is the pre-existing debt this task inherits and is not
    /// permitted to touch: `hooks/`, `orchestrator/`, `platforms/posix/`,
    /// `apps/cli`'s `plugin_init` scaffold and `plugin/`'s materializer all
    /// implement `${LINGXI_PLUGIN_*}` / `${LINGXI_PROJECT_DIR}` substitution by
    /// hand today, predating these constants. Migrating them is follow-up work
    /// on the crates that own those files.
    ///
    /// The check is deliberately ONE-WAY (`found ⊆ tolerated`), not set
    /// equality:
    ///   * growth is the failure this test exists to catch, and it fails
    ///     naming `path:line` and the needle;
    ///   * shrinkage is the migration succeeding. Failing on shrinkage would
    ///     make `branding` — a crate with 42 dependents — go red because a
    ///     *different* crate did the right thing, and every task in this phase
    ///     that edits `plugin/src/*` is a candidate. That is an unattributable
    ///     red for a non-defect.
    ///
    /// One-way subset checking never hides a new violation; the only thing it
    /// tolerates is a `TOLERATED` line outliving its use site. The cost of that
    /// is bounded to the exact `(file, needle)` pair listed.
    #[test]
    fn plugin_env_constants_are_the_single_source() {
        /// `(workspace-relative path, needle)` pairs that hardcode one of the
        /// three spellings today. File-level, not line-level: an unrelated edit
        /// above a hit must not trip this gate.
        const TOLERATED: &[(&str, &str)] = &[
            ("apps/cli/src/commands/plugin_init.rs", "LINGXI_PLUGIN_ROOT"),
            ("hooks/src/attachment.rs", "LINGXI_PLUGIN_ROOT"),
            ("hooks/src/executor.rs", "LINGXI_PLUGIN_DATA"),
            ("hooks/src/executor.rs", "LINGXI_PLUGIN_ROOT"),
            ("hooks/src/executor.rs", "LINGXI_PROJECT_DIR"),
            ("hooks/src/executor_test.rs", "LINGXI_PLUGIN_DATA"),
            ("hooks/src/executor_test.rs", "LINGXI_PLUGIN_ROOT"),
            ("hooks/src/executor_test.rs", "LINGXI_PROJECT_DIR"),
            ("hooks/src/registry.rs", "LINGXI_PROJECT_DIR"),
            ("hooks/src/user_config.rs", "LINGXI_PLUGIN_ROOT"),
            (
                "orchestrator/src/cwd_changed_firer.rs",
                "LINGXI_PROJECT_DIR",
            ),
            (
                "orchestrator/src/file_changed_firer.rs",
                "LINGXI_PROJECT_DIR",
            ),
            (
                "orchestrator/src/mcp_hook_dispatcher.rs",
                "LINGXI_PROJECT_DIR",
            ),
            (
                "orchestrator/src/task_completed_firer.rs",
                "LINGXI_PROJECT_DIR",
            ),
            (
                "orchestrator/src/task_created_firer.rs",
                "LINGXI_PROJECT_DIR",
            ),
            (
                "orchestrator/src/task_lifecycle_hook_firer.rs",
                "LINGXI_PROJECT_DIR",
            ),
            (
                "orchestrator/src/teammate_idle_firer.rs",
                "LINGXI_PROJECT_DIR",
            ),
            (
                "platforms/posix/src/process/runner.rs",
                "LINGXI_PROJECT_DIR",
            ),
            ("plugin/src/manager.rs", "LINGXI_PLUGIN_DATA"),
            ("plugin/src/manager.rs", "LINGXI_PLUGIN_ROOT"),
            ("plugin/src/manager.rs", "LINGXI_PROJECT_DIR"),
            ("plugin/tests/materialize.rs", "LINGXI_PLUGIN_DATA"),
            ("plugin/tests/materialize.rs", "LINGXI_PLUGIN_ROOT"),
        ];

        let (workspace_root, branding_dir) = workspace_paths();
        let needles = [PLUGIN_ROOT_ENV, PLUGIN_DATA_ENV, PROJECT_DIR_ENV];
        let scan = scan_rs_sources(&workspace_root, Some(&branding_dir), &needles);

        // POSITIVE CONTROL: this workspace has ~1.8k `.rs` files. A scanner
        // that walked the wrong root, or was pruned to nothing, would report
        // zero offenders and look green — so refuse to draw any conclusion
        // from a scan that plainly did not read this workspace.
        assert!(
            scan.files_read >= 500,
            "single-source scan only read {} .rs files under {} — it did not \
             traverse this workspace, so its 'no offenders' result means \
             nothing",
            scan.files_read,
            workspace_root.display()
        );
        // POSITIVE CONTROL: read + match really fired on those files. Keyed on
        // a needle that cannot go to zero as the migration proceeds.
        let control = scan_rs_sources(&workspace_root, Some(&branding_dir), &["pub fn "]);
        assert!(
            control.hits.len() >= 200,
            "single-source scan matched `pub fn ` in only {} files — the \
             read/match path is broken, so a clean result proves nothing",
            control.hits.len()
        );

        let tolerated: BTreeSet<(&str, &str)> = TOLERATED.iter().copied().collect();
        let offenders: Vec<String> = scan
            .hits
            .iter()
            .filter(|((path, needle), _)| !tolerated.contains(&(path.as_str(), needle.as_str())))
            .map(|((path, needle), line)| format!("{path}:{line} hardcodes {needle}"))
            .collect();

        assert!(
            offenders.is_empty(),
            "{} crate source file(s) spell a Plugin env name out instead of \
             referencing the branding constant — use \
             branding::{{PLUGIN_ROOT_ENV, PLUGIN_DATA_ENV, PROJECT_DIR_ENV}}:\n  {}",
            offenders.len(),
            offenders.join("\n  ")
        );
    }
}
