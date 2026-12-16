//! Trusted Team execution profiles. No wire, settings or renderer decoder can
//! construct this capability. A host still owns authenticated start, routing,
//! wall-clock supervision and durable recovery; this module is not an executor.

use super::{CustomizationGates, DesktopConfig, DesktopSessionComposition};
use lingxi_core::host::rooted_fs::{self, RootIdentity};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tool_api::isolated_shell::IsolatedShellPolicy;
use tool_api::{SessionToolGrantLease, SessionToolPolicy};

pub use super::session_state::team_chat::BotChatScope;

/// Finite host ceilings. Input validation must precede the product host's run
/// call; duration and reliable process termination remain host responsibilities.
#[derive(Clone, Copy, Debug)]
pub struct TeamInvocationLimits {
    pub max_turns: NonZeroU32,
    pub context_window_tokens: NonZeroU32,
    pub output_tokens_per_request: NonZeroU32,
    pub physical_dispatches: NonZeroU32,
}
impl Default for TeamInvocationLimits {
    fn default() -> Self {
        Self {
            max_turns: NonZeroU32::new(12).unwrap(),
            context_window_tokens: NonZeroU32::new(128_000).unwrap(),
            output_tokens_per_request: NonZeroU32::new(4_096).unwrap(),
            physical_dispatches: NonZeroU32::new(24).unwrap(),
        }
    }
}

/// Frozen, revocable authority for one admitted invocation. Clones share the
/// same tool lease and generation quota; enforcing the config never resets them.
#[derive(Clone)]
pub struct TeamInvocationProfile {
    scope: BotChatScope,
    scope_root: PathBuf,
    invocation_id: uuid::Uuid,
    inputs_path: PathBuf,
    instructions: Arc<str>,
    limits: TeamInvocationLimits,
    shell: Arc<IsolatedShellPolicy>,
    lease: SessionToolGrantLease,
    quota: Arc<llm_runtime::ScopeOutputQuota>,
    policy_cache: super::settings_watch::ManagedPolicySnapshotCache,
    selected_model: Option<Arc<super::team_process::TeamProcessModel>>,
    scheduled_directories: Option<Arc<ScheduledDirectories>>,
    pub(crate) request_media: Option<llm_runtime::ScopedUserMedia>,
    pub(crate) read_tools: Option<Arc<super::team_process::read_tools::TeamReadTools>>,
}

impl std::fmt::Debug for TeamInvocationProfile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TeamInvocationProfile")
            .field("scope_root", &self.scope_root)
            .field("invocation_id", &self.invocation_id)
            .field("limits", &self.limits)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum TeamInvocationError {
    #[error("invalid Team invocation principal")]
    Identity,
    #[error("Team invocation limits exceed host ceilings")]
    Limits,
    #[error("Team invocation requires an explicit qualified model")]
    Model,
    #[error("Team and Local App profiles cannot be combined")]
    MixedProfile,
    #[error("Team persona/skills must be bounded immutable text")]
    Instructions,
    #[error("Team invocation has been revoked")]
    Revoked,
    #[error("Team credentials must use an explicit isolated memory store")]
    Credentials,
    #[error(
        "Team scope must use canonical private host-owned directories and regular immutable inputs"
    )]
    Storage,
    #[error("Team sandbox profile is unsupported on this platform")]
    Platform,
    #[error("Team scope storage: {0}")]
    Io(#[from] std::io::Error),
}

impl TeamInvocationProfile {
    /// Materialize only host-supplied text in a private scope. `storage_root`
    /// must already be canonical, owner-only and host-controlled. No Bot owner
    /// home, filesystem link, credential or live Skill directory is copied.
    /// `instructions` contains the owner's selected persona/Skill snapshot.
    ///
    /// This creates fresh authority, so the product host may call it only for
    /// a one-shot authenticated start permit, never for ambiguous restart replay.
    pub fn prepare(
        storage_root: &Path,
        scope: BotChatScope,
        invocation_id: uuid::Uuid,
        instructions: String,
        limits: TeamInvocationLimits,
    ) -> Result<Self, TeamInvocationError> {
        if !cfg!(target_os = "macos") {
            return Err(TeamInvocationError::Platform);
        }
        let root_text = storage_root.to_str().ok_or(TeamInvocationError::Storage)?;
        // The platform profile generator accepts glob patterns. Scope paths
        // are literal capabilities and must never widen into sibling grants.
        if root_text.chars().any(char::is_control)
            || sandbox_runtime::path_utils::contains_glob_chars(root_text)
        {
            return Err(TeamInvocationError::Storage);
        }
        let key = scope
            .session_id()
            .map_err(|_| TeamInvocationError::Identity)?
            .as_uuid()
            .to_string();
        if invocation_id.is_nil()
            || limits.max_turns.get() > 20
            || !(8_192..=2_000_000).contains(&limits.context_window_tokens.get())
            || limits.output_tokens_per_request.get() > 4_096
            || limits.physical_dispatches.get() > 32
        {
            return Err(TeamInvocationError::Limits);
        }
        if instructions.trim().is_empty()
            || instructions.len() > 65_536
            || instructions.contains('\0')
        {
            return Err(TeamInvocationError::Instructions);
        }
        check_private_directory(storage_root)?;
        let scope_root = private_child(&private_child(storage_root, "scopes")?, &key)?;
        for name in ["home", "tmp", "shell-home", "inputs"] {
            private_child(&scope_root, name)?;
        }
        let mut scheduled_directories = None;
        let workspace = match scheduled_workspace_binding(storage_root)? {
            Some(workspace) => {
                check_private_directory(&workspace)?;
                scheduled_directories = Some(Arc::new(ScheduledDirectories::open(
                    storage_root,
                    &workspace,
                )?));
                workspace
            }
            None => private_child(&scope_root, "workspace")?,
        };
        private_child(
            &private_child(&scope_root.join("home"), "tool-output")?,
            &invocation_id.to_string(),
        )?;
        let snapshot = format!("{:x}.md", Sha256::digest(instructions.as_bytes()));
        let inputs_path = scope_root.join("inputs").join(snapshot);
        write_immutable(&inputs_path, instructions.as_bytes())?;
        let shell = Arc::new(IsolatedShellPolicy::with_workspace(&scope_root, &workspace));
        let lease = SessionToolGrantLease::new(SessionToolPolicy {
            builtin_tools: HashSet::from(["TeamChatHistory".into(), "TeamKnowledge".into()]),
            mcp_tools: HashSet::new(),
        });
        let quota = Arc::new(llm_runtime::ScopeOutputQuota::new(
            limits.output_tokens_per_request,
            limits.physical_dispatches,
        ));
        Ok(Self {
            scope,
            scope_root,
            invocation_id,
            inputs_path,
            instructions: instructions.into(),
            limits,
            shell,
            lease,
            quota,
            policy_cache: Default::default(),
            selected_model: None,
            scheduled_directories,
            request_media: None,
            read_tools: None,
        })
    }

    #[must_use]
    pub fn scope(&self) -> &BotChatScope {
        &self.scope
    }
    #[must_use]
    pub fn scope_root(&self) -> &Path {
        &self.scope_root
    }
    #[must_use]
    pub fn workspace(&self) -> &Path {
        self.shell.workspace()
    }

    pub(super) fn scheduled_directories(&self) -> Option<Arc<ScheduledDirectories>> {
        self.scheduled_directories.clone()
    }

    #[must_use]
    pub fn shell_policy(&self) -> Arc<IsolatedShellPolicy> {
        self.shell.clone()
    }
    /// All output spools stay under the host-writable private home.
    #[must_use]
    pub fn task_output_dir(&self) -> PathBuf {
        self.scope_root
            .join("home")
            .join("tool-output")
            .join(self.invocation_id.to_string())
    }
    /// Prepare a host config without exposing a settings/wire constructor.
    pub fn apply_to(&self, config: &mut DesktopConfig) -> Result<(), TeamInvocationError> {
        config.team_invocation = Some(self.clone());
        enforce_team_config(config)
    }
    #[must_use]
    pub fn output_quota(&self) -> Arc<llm_runtime::ScopeOutputQuota> {
        self.quota.clone()
    }

    /// Freeze one host-selected registry route before private runtime assembly.
    #[must_use]
    pub fn with_selected_model(mut self, model: super::team_process::TeamProcessModel) -> Self {
        self.selected_model = Some(Arc::new(model));
        self
    }

    pub(crate) fn selected_model(&self) -> Option<&super::team_process::TeamProcessModel> {
        self.selected_model.as_deref()
    }

    pub(crate) fn with_read_tools(
        mut self,
        tools: Arc<super::team_process::read_tools::TeamReadTools>,
    ) -> Self {
        // Called once, before the profile is applied or cloned: the grant
        // lease is replaced so it names exactly the tools of this process.
        self.lease = SessionToolGrantLease::new(SessionToolPolicy {
            builtin_tools: tools.names().into_iter().collect(),
            mcp_tools: HashSet::new(),
        });
        self.read_tools = Some(tools);
        self
    }

    /// The published tools of this invocation: the whole capability set.
    pub(crate) fn tool_names(&self) -> Vec<String> {
        match &self.read_tools {
            Some(tools) => tools.names(),
            None => vec!["TeamChatHistory".into(), "TeamKnowledge".into()],
        }
    }

    /// All captured tools and future model dispatches lose authority. This is
    /// not proof that an already-admitted OS process has stopped.
    pub fn revoke(&self) {
        self.lease.revoke();
        self.quota.revoke();
    }

    pub fn session_id(&self) -> lingxi_core::types::SessionId {
        self.scope.session_id().expect("validated scope")
    }
    pub fn context_window_tokens(&self) -> u32 {
        self.limits.context_window_tokens.get()
    }

    fn check_storage(&self) -> Result<(), TeamInvocationError> {
        check_private_directory(&self.scope_root)?;
        for name in ["home", "tmp", "shell-home", "inputs", "home/tool-output"] {
            check_private_directory(&self.scope_root.join(name))?;
        }
        check_private_directory(self.workspace())?;
        if let Some(directories) = &self.scheduled_directories {
            directories.work.verify()?;
            directories.outputs.verify()?;
        }
        check_private_directory(&self.task_output_dir())?;
        check_immutable(&self.inputs_path, self.instructions.as_bytes())
    }
}

pub(super) struct ScheduledDirectories {
    pub(super) work: ScheduledDirectory,
    pub(super) outputs: ScheduledDirectory,
}

pub(super) struct ScheduledDirectory {
    pub(super) path: PathBuf,
    pub(super) identity: RootIdentity,
    // Keep the admitted inode alive across tool calls. Each rooted operation
    // also checks that the pathname still resolves to this directory.
    _pin: std::fs::File,
}

impl ScheduledDirectories {
    #[cfg(unix)]
    fn open(storage: &Path, workspace: &Path) -> Result<Self, TeamInvocationError> {
        let proof = scheduled_directory_proof(storage)?.ok_or(TeamInvocationError::Storage)?;
        let (work, outputs) = split_scheduled_directory_proof(&proof)?;
        Ok(Self {
            work: ScheduledDirectory::open(workspace.join("work"), work)?,
            outputs: ScheduledDirectory::open(workspace.join("outputs"), outputs)?,
        })
    }

    #[cfg(not(unix))]
    fn open(_storage: &Path, _workspace: &Path) -> Result<Self, TeamInvocationError> {
        Err(TeamInvocationError::Platform)
    }
}

impl ScheduledDirectory {
    #[cfg(unix)]
    fn open(path: PathBuf, expected: &str) -> Result<Self, TeamInvocationError> {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

        let pin = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW)
            .open(&path)?;
        let metadata = pin.metadata()?;
        if metadata.mode() & 0o777 != 0o700
            || metadata.uid() != nix::unistd::geteuid().as_raw()
            || expected != format!("{}:{}", metadata.dev(), metadata.ino())
        {
            return Err(TeamInvocationError::Storage);
        }
        let directory = Self {
            path,
            identity: rooted_fs::metadata_file_identity(&metadata),
            _pin: pin,
        };
        directory.verify()?;
        Ok(directory)
    }

    fn verify(&self) -> Result<(), TeamInvocationError> {
        if rooted_fs::root_identity(&self.path).ok() != Some(self.identity) {
            return Err(TeamInvocationError::Storage);
        }
        Ok(())
    }
}

/// Apply before credentials or settings are opened, on every assembly entry.
/// Starting from defaults deliberately discards owner callbacks, injected MCP,
/// plugins, resume state, workspaces and capabilities as the config evolves.
pub(super) fn enforce_team_config(config: &mut DesktopConfig) -> Result<(), TeamInvocationError> {
    let Some(profile) = config.team_invocation.clone() else {
        return Ok(());
    };
    if config.app_invocation.is_some() {
        return Err(TeamInvocationError::MixedProfile);
    }
    profile.check_storage()?;
    if profile.lease.is_revoked() || profile.quota.is_revoked() {
        return Err(TeamInvocationError::Revoked);
    }
    if !config
        .default_model
        .split_once('/')
        .is_some_and(|(provider, model)| !provider.is_empty() && !model.is_empty())
        || config.default_model.trim() != config.default_model
        || config.default_model.chars().any(char::is_control)
    {
        return Err(TeamInvocationError::Model);
    }
    let mut scoped = DesktopConfig::default();
    scoped.build_info = config.build_info.clone();
    scoped.managed_policy_snapshot_cache = profile.policy_cache.clone();
    scoped.default_model = config.default_model.clone();
    scoped.default_model_explicit = true;
    // Only the explicitly selected provider profile may carry credentials or
    // endpoint configuration. Never copy the owner's entire provider catalog.
    let selected_profile = config.default_model.split_once('/').unwrap().0;
    if selected_profile == "anthropic" {
        scoped.api_base = config.api_base.clone();
    }
    scoped.provider_profiles = config.provider_profiles.as_ref().map(|profiles| {
        profiles
            .iter()
            .filter(|(name, _)| name.as_str() == selected_profile)
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect()
    });
    if let Some(model) = profile.selected_model() {
        model.validate().map_err(|_| TeamInvocationError::Model)?;
        scoped.default_model = format!(
            "{}/{}",
            model.route().model_provider,
            model.route().model_id
        );
        scoped.provider_profiles = None;
    }
    scoped.credential_storage_policy = lingxi_core::host::CredentialStoragePolicy::NativeOrMemory;
    scoped.isolated_credential_storage = true;
    // The owner's interactive question channel never reaches a Team worker;
    // a Bot asks its requester only through the published ask tool.
    scoped.ask_user_question_tx = None;
    scoped.team_invocation = Some(profile.clone());
    scoped.session_tool_grant_lease = Some(profile.lease.clone());
    scoped.scope_output_quota = Some(profile.quota.clone());
    scoped.restricted = true;
    scoped.restricted_tools = Some(profile.tool_names());
    scoped.set_settings_file_scope((false, false, false));
    scoped.customization_gates = CustomizationGates {
        safe_mode: true,
        bare: false,
    };
    scoped.composition = Some(DesktopSessionComposition::Transport);
    scoped.use_noop_permission_gate = false;
    scoped.deny_unresolved_ask = true;
    scoped.host_workspace_trusted = Some(false);
    scoped.permission_mode = permission::PermissionMode::Default;
    scoped.permission_mode_cli = Some("default".into());
    scoped.permission_mode_cli_explicit = true;
    scoped.allow_dangerously_skip_permissions = false;
    scoped.strict_mcp_config = true;
    scoped.connect_mcp_in_background = false;
    scoped.mcp_paths.clear();
    scoped.cli_mcp_servers.clear();
    scoped.initial_prompt_directories.clear();
    scoped.add_dir.clear();
    scoped.session_skill_allowlist = Some(Vec::new());
    scoped.disable_slash_commands = true;
    scoped.inline_visualization = false;
    scoped.private_pages = false;
    scoped.exclude_dynamic_system_prompt_sections = true;
    scoped.insights_policy_gate = Some(false);
    scoped.team_onboarding_policy_gate = Some(false);
    scoped.local_apps = false;
    scoped.idle_compaction_enabled = false;
    scoped.enable_automation_scheduler = false;
    scoped.session_persistence = true;
    scoped.max_turns = Some(profile.limits.max_turns.get());
    scoped.max_structured_output_retries = 1;
    scoped.lingxi_home = profile.scope_root.join("home");
    scoped.cwd = profile.workspace().to_path_buf();
    scoped.session_id_override = Some(profile.session_id().to_string());
    // The ordinary canonical projects path is required by captured resume.
    // Preserve only a capture of this exact private Bot×Chat session.
    if config
        .session_id_override
        .as_deref()
        .and_then(lingxi_core::types::SessionId::parse_prefixed)
        == Some(profile.session_id())
        && config.lingxi_home == scoped.lingxi_home
        && config.cwd == scoped.cwd
    {
        scoped.session_transcript_path = config.session_transcript_path.clone();
        scoped.session_transcript_authority = config.session_transcript_authority.clone();
        scoped.session_resume_snapshot = config.session_resume_snapshot.clone();
        scoped.session_resume_target_snapshot = config.session_resume_target_snapshot.clone();
        scoped.session_writer_lease = config.session_writer_lease.clone();
        scoped.session_resume_cost = config.session_resume_cost.clone();
        scoped.defer_session_start = config.defer_session_start;
    }
    scoped.append_system_prompt = Some(profile.instructions.to_string().into());
    *config = scoped;
    Ok(())
}

/// The invocation's published tools are its entire capability set. A managed
/// policy may deny them but cannot restore ambient owner capabilities.
pub(super) fn enforce_team_permission_policy(
    policy: &mut permission::PermissionPolicy,
    profile: &TeamInvocationProfile,
) {
    policy.allow_rules.clear();
    policy.ask_rules.clear();
    for name in profile.tool_names() {
        let rule = permission::PermissionRule::allow_tool_session(&name);
        policy
            .allow_rules
            .entry(rule.source)
            .or_default()
            .push(rule);
    }
    policy.sandbox_runtime = None;
    policy.set_mode(permission::PermissionMode::Default);
}

fn private_child(parent: &Path, name: &str) -> Result<PathBuf, TeamInvocationError> {
    let path = parent.join(name);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        match std::fs::DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
    }
    check_private_directory(&path)?;
    Ok(path)
}

/// The private binding supplies a transcript key even after the run's files
/// have moved. Preparing a worker also checks the live workspace directories.
pub(super) fn scheduled_workspace_binding(
    storage_root: &Path,
) -> Result<Option<PathBuf>, TeamInvocationError> {
    let Some(occurrences) = storage_root
        .parent()
        .filter(|path| path.ends_with("occurrences"))
    else {
        return Ok(None);
    };
    let host_root = occurrences
        .parent()
        .and_then(Path::parent)
        .filter(|path| path.ends_with("shared-bot-host-v2"))
        .ok_or(TeamInvocationError::Storage)?;
    let bots = host_root
        .parent()
        .ok_or(TeamInvocationError::Storage)?
        .join("bots");
    #[cfg(unix)]
    {
        use std::io::Read;
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW)
            .open(storage_root.join("scheduled-workspace"))?;
        let info = file.metadata()?;
        if !info.is_file()
            || info.mode() & 0o777 != 0o600
            || info.nlink() != 1
            || info.uid() != nix::unistd::geteuid().as_raw()
            || info.len() > 4096
        {
            return Err(TeamInvocationError::Storage);
        }
        let mut value = String::new();
        file.take(4097).read_to_string(&mut value)?;
        if value.len() > 4096
            || value.chars().any(char::is_control)
            || sandbox_runtime::path_utils::contains_glob_chars(&value)
        {
            return Err(TeamInvocationError::Storage);
        }
        let workspace = PathBuf::from(value);
        let relative = workspace
            .strip_prefix(&bots)
            .map_err(|_| TeamInvocationError::Storage)?;
        use std::path::Component::Normal;
        let parts: Vec<_> = relative.components().collect();
        let [Normal(_), Normal(work), Normal(cron), Normal(_), Normal(runs), Normal(_), Normal(run)] =
            parts.as_slice()
        else {
            return Err(TeamInvocationError::Storage);
        };
        if *work != "workspace" || *cron != "cron" || *runs != "runs" {
            return Err(TeamInvocationError::Storage);
        }
        let run = run.to_str().ok_or(TeamInvocationError::Storage)?;
        let task_id = storage_root
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or(TeamInvocationError::Storage)?;
        if !run
            .strip_suffix(task_id)
            .is_some_and(|prefix| prefix.ends_with('-'))
        {
            return Err(TeamInvocationError::Storage);
        }
        Ok(Some(workspace))
    }
    #[cfg(not(unix))]
    {
        let _ = bots;
        Err(TeamInvocationError::Platform)
    }
}

#[cfg(unix)]
fn scheduled_directory_proof(storage: &Path) -> Result<Option<String>, TeamInvocationError> {
    use rooted_fs::FsError;
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;

    let root = rooted_fs::root_identity(storage).map_err(|_| TeamInvocationError::Storage)?;
    let file = match rooted_fs::open_read_file_pinned(
        storage,
        Path::new("scheduled-directory-identities"),
        Some(&root),
    ) {
        Ok(file) => file,
        Err(FsError::NotFound(_)) => return Ok(None),
        Err(_) => return Err(TeamInvocationError::Storage),
    };
    let metadata = file.metadata()?;
    if metadata.mode() & 0o777 != 0o600
        || metadata.uid() != nix::unistd::geteuid().as_raw()
        || metadata.nlink() != 1
        || metadata.len() > 128
    {
        return Err(TeamInvocationError::Storage);
    }
    let mut proof = String::new();
    file.take(129).read_to_string(&mut proof)?;
    if proof.len() > 128 {
        return Err(TeamInvocationError::Storage);
    }
    Ok(Some(proof))
}

#[cfg(unix)]
fn split_scheduled_directory_proof(proof: &str) -> Result<(&str, &str), TeamInvocationError> {
    let (work, outputs) = proof.split_once('\n').ok_or(TeamInvocationError::Storage)?;
    for entry in [work, outputs] {
        let (device, inode) = entry.split_once(':').ok_or(TeamInvocationError::Storage)?;
        if [device, inode]
            .iter()
            .any(|value| value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()))
        {
            return Err(TeamInvocationError::Storage);
        }
    }
    Ok((work, outputs))
}

/// The Desktop calls this after the occurrence no longer has a Worker.
/// Reopen the admitted work directory and remove it through the rooted
/// filesystem. An absent or replaced directory is left for its current owner.
#[cfg(unix)]
pub(super) fn clean_scheduled_work(storage_root: &Path) -> Result<(), TeamInvocationError> {
    use rooted_fs::FsError;
    use std::io::ErrorKind;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let Some(proof) = scheduled_directory_proof(storage_root)? else {
        return Ok(());
    };
    let (work_identity, outputs_identity) = split_scheduled_directory_proof(&proof)?;
    let workspace =
        scheduled_workspace_binding(storage_root)?.ok_or(TeamInvocationError::Storage)?;
    let user_data = storage_root
        .ancestors()
        .nth(4)
        .ok_or(TeamInvocationError::Storage)?;
    let work = workspace.join("work");
    let run = workspace
        .strip_prefix(user_data)
        .map_err(|_| TeamInvocationError::Storage)?;
    let root = rooted_fs::root_identity(user_data).map_err(|_| TeamInvocationError::Storage)?;
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW)
        .open(&work)
    {
        Ok(file) => Some(file),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error)
            if matches!(
                error.raw_os_error(),
                Some(nix::libc::ELOOP | nix::libc::ENOTDIR)
            ) =>
        {
            return Ok(())
        }
        Err(error) => return Err(error.into()),
    };
    if let Some(file) = file {
        let metadata = file.metadata()?;
        if work_identity != format!("{}:{}", metadata.dev(), metadata.ino()) {
            return Ok(());
        }
        match rooted_fs::remove_tree_pinned(user_data, &run.join("work"), &root, &file) {
            Ok(()) | Err(FsError::NotFound(_)) => {}
            Err(FsError::OutsideWorkspace(_)) => return Ok(()),
            Err(_) => return Err(TeamInvocationError::Storage),
        }
    }
    // Nonempty outputs keep the whole run. Remove only empty directories up
    // through the schedule, never the Bot's cron root or workspace.
    let _outputs = match ScheduledDirectory::open(workspace.join("outputs"), outputs_identity) {
        Ok(directory) => Some(directory),
        Err(TeamInvocationError::Io(error)) if error.kind() == ErrorKind::NotFound => None,
        Err(_) => return Ok(()),
    };
    let outputs = run.join("outputs");
    for path in std::iter::once(outputs.as_path()).chain(run.ancestors().take(4)) {
        match rooted_fs::remove_empty_directory_pinned(user_data, path, &root) {
            Ok(true) => {}
            Ok(false) | Err(FsError::OutsideWorkspace(_)) => break,
            Err(_) => return Err(TeamInvocationError::Storage),
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod scheduled_cleanup_tests {
    use super::{clean_scheduled_work, ScheduledDirectories};
    use std::fs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::Path;

    fn identity(path: &Path) -> String {
        let metadata = fs::metadata(path).unwrap();
        format!("{}:{}", metadata.dev(), metadata.ino())
    }

    #[test]
    fn worker_requires_both_admitted_directory_identities() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let storage = root.join("storage");
        let run = root.join("run");
        let work = run.join("work");
        let outputs = run.join("outputs");
        for path in [&storage, &work, &outputs] {
            fs::create_dir_all(path).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let proof = storage.join("scheduled-directory-identities");
        assert!(ScheduledDirectories::open(&storage, &run).is_err());
        fs::write(
            &proof,
            format!("{}\n{}", identity(&work), identity(&outputs)),
        )
        .unwrap();
        fs::set_permissions(&proof, fs::Permissions::from_mode(0o600)).unwrap();
        let directories = ScheduledDirectories::open(&storage, &run).unwrap();
        directories.work.verify().unwrap();
        directories.outputs.verify().unwrap();
        for wrong in [
            format!("0:0\n{}", identity(&outputs)),
            format!("{}\n0:0", identity(&work)),
        ] {
            fs::write(&proof, wrong).unwrap();
            assert!(ScheduledDirectories::open(&storage, &run).is_err());
        }
    }

    #[test]
    fn cleanup_removes_only_the_admitted_work_and_preserves_outputs() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let run = root.join("bots/fixture_bot/workspace/cron/plan/runs/2026-12-05/run-task_id");
        let work = run.join("work");
        let output = run.join("outputs");
        let storage = root.join("shared-bot-host-v2/owner/occurrences/task_id");
        for path in [&work, &output, &storage] {
            fs::create_dir_all(path).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let manifest = storage.join("scheduled-workspace");
        fs::write(&manifest, run.to_str().unwrap()).unwrap();
        fs::set_permissions(manifest, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(work.join("intermediate"), "private working file").unwrap();
        fs::write(output.join("deliverable"), "preserved").unwrap();
        let proof = storage.join("scheduled-directory-identities");
        fs::write(&proof, format!("0:0\n{}", identity(&output))).unwrap();
        fs::set_permissions(&proof, fs::Permissions::from_mode(0o600)).unwrap();
        clean_scheduled_work(&storage).unwrap();
        assert!(work.exists());
        fs::write(proof, format!("{}\n{}", identity(&work), identity(&output))).unwrap();
        clean_scheduled_work(&storage).unwrap();
        clean_scheduled_work(&storage).unwrap();
        assert!(!work.exists());
        assert_eq!(
            fs::read_to_string(output.join("deliverable")).unwrap(),
            "preserved"
        );
    }
}

fn check_private_directory(path: &Path) -> Result<(), TeamInvocationError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::symlink_metadata(path)?;
        if !path.is_absolute()
            || !m.is_dir()
            || m.mode() & 0o777 != 0o700
            || m.uid() != nix::unistd::geteuid().as_raw()
            || std::fs::canonicalize(path)? != path
        {
            return Err(TeamInvocationError::Storage);
        }
        return Ok(());
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Err(TeamInvocationError::Platform)
    }
}

fn write_immutable(path: &Path, bytes: &[u8]) -> Result<(), TeamInvocationError> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o400)
            .open(path)
        {
            Ok(mut file) => {
                file.write_all(bytes)?;
                file.sync_all()?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
    }
    check_immutable(path, bytes)
}

fn check_immutable(path: &Path, bytes: &[u8]) -> Result<(), TeamInvocationError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::symlink_metadata(path)?;
        if !m.is_file()
            || m.len() != bytes.len() as u64
            || m.mode() & 0o777 != 0o400
            || m.nlink() != 1
            || m.uid() != nix::unistd::geteuid().as_raw()
            || std::fs::canonicalize(path)? != path
            || std::fs::read(path)? != bytes
        {
            return Err(TeamInvocationError::Storage);
        }
        return Ok(());
    }
    #[cfg(not(unix))]
    {
        let _ = (path, bytes);
        Err(TeamInvocationError::Platform)
    }
}

/// Embedded prompt commands must not construct the ordinary host shell or its
/// login snapshot. Even direct host access to the public provider refuses.
pub(super) struct DisabledShellExpansion;

#[async_trait::async_trait]
impl command_api::ShellExpansionProvider for DisabledShellExpansion {
    async fn git_worktree_context(&self) -> command_api::shell_expansion::GitWorktreeContext {
        command_api::shell_expansion::GitWorktreeContext {
            cwd: "".into(),
            inside: false,
        }
    }
    fn build(
        &self,
        _: &[String],
        _: Option<command_api::model::FrontmatterShell>,
    ) -> command_api::shell_expansion::ShellExpansionCtx {
        command_api::shell_expansion::ShellExpansionCtx {
            runner: Arc::new(DisabledShellExpansion),
            permission_gate: Arc::new(DisabledShellExpansion),
        }
    }
}
impl command_api::shell_expansion::ShellPermissionGate for DisabledShellExpansion {
    fn check(
        &self,
        _: &lingxi_core::types::utf16_json::Utf16JsonProjection,
        _: Option<command_api::model::FrontmatterShell>,
    ) -> command_api::shell_expansion::ShellPermissionDecision {
        command_api::shell_expansion::ShellPermissionDecision::Deny {
            message: Some("Prompt shell expansion is unavailable for Team invocations".into()),
        }
    }
}
#[async_trait::async_trait]
impl command_api::shell_expansion::ShellRunner for DisabledShellExpansion {
    async fn run(
        &self,
        _: &lingxi_core::types::utf16_json::Utf16JsonProjection,
        _: Option<command_api::model::FrontmatterShell>,
        _: lingxi_core::host::CancellationToken,
    ) -> Result<command_api::shell_expansion::ShellOut, command_api::shell_expansion::ShellRunError>
    {
        Err(command_api::shell_expansion::ShellRunError {
            generic_message: Some(
                "Prompt shell expansion is unavailable for Team invocations".into(),
            ),
            ..Default::default()
        })
    }
}
