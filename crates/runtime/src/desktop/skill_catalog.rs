//! Metadata-only Desktop catalog. No orchestrator, tool execution or plugin activation.
use super::{settings_watch, DesktopConfig};
use command_api::{CommandRegistry, CommandSource};
use lingxi_core::host::session_context::ConversationMode;
use lingxi_core::settings::{EffectiveSettings, SettingsError};
use orchestrator::prompt::skill_listing::{preparation_snapshot, SkillListingProvider};
use std::collections::{HashMap, HashSet};

/// A temporary ZIP extraction is not a new skill definition. Only match two
/// plugin roots when their marketplace, plugin key and package-relative file agree.
fn archive_root(path: &Path) -> Option<&Path> {
    let cache = path.ancestors().find(|p| {
        p.file_name().is_some_and(|n| n == "cache")
            && p.parent()
                .and_then(Path::file_name)
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.starts_with("lingxi-plugin-session-"))
    })?;
    let active = path.strip_prefix(cache).ok()?.iter().nth(2)?.to_str()?;
    if !active
        .strip_prefix("active-")
        .is_some_and(|key| key.len() == 16 && key.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return None;
    }
    cache.parent()
}

pub(super) struct SavedCommand<'a> {
    pub command: &'a command_api::SlashCommand,
    pub moved: Option<(String, String)>,
}

impl SavedCommand<'_> {
    /// Compare the new template in the original root without executing it.
    pub fn digest(&self) -> Option<[u8; 32]> {
        if let (
            Some((old, new)),
            command_api::SlashCommandKind::Plugin {
                prompt_template, ..
            },
        ) = (&self.moved, &self.command.kind)
        {
            return Some(lingxi_core::host::invoked_skills::definition_digest(
                &super::agent_skill_loader::replace_prompt_text(prompt_template, new, old),
            ));
        }
        self.command.activation_definition_digest()
    }
}

pub(super) fn saved_command<'a>(
    reg: &'a CommandRegistry,
    name: &lingxi_core::types::utf16_json::Utf16JsonProjection,
    path: &Path,
) -> Option<SavedCommand<'a>> {
    if let Some(command) = reg.resolve(name) {
        let current = command.skill_root.as_deref().unwrap_or(Path::new(""));
        if path == current {
            return Some(SavedCommand {
                command,
                moved: None,
            });
        }
        if matches!(command.kind, command_api::SlashCommandKind::Plugin { .. }) {
            let (old, new) = (archive_root(path)?, archive_root(current)?);
            if path.strip_prefix(old).ok()? == current.strip_prefix(new).ok()? {
                return Some(SavedCommand {
                    command,
                    moved: Some((old.to_str()?.into(), new.to_str()?.into())),
                });
            }
        }
    }
    // The short name can disappear when a second package is discovered.
    // Require one live winner with the same physical root and original name.
    if path.as_os_str().is_empty() {
        return None;
    }
    let mut candidates =
        reg.list_all().into_iter().filter(|cmd| {
            cmd.skill_root.as_deref() == Some(path)
                && (cmd.unqualified_name.as_ref() == Some(name)
                    || name.string_at("").zip(cmd.name.string_at("")).is_some_and(
                        |(old, current)| {
                            // Previous releases used '/' for nested namespace components.
                            // The physical path above must still match.
                            old.contains('/')
                            && command_api::builtins::custom_commands::canonical_legacy_skill_name(
                                old,
                            ) == current
                        },
                    )
                    || name.string_at("").zip(cmd.name.string_at("")).is_some_and(
                        |(old, current)| {
                            old.strip_suffix(current)
                                .is_some_and(|prefix| prefix.ends_with(':'))
                        },
                    ))
        });
    let command = candidates.next()?;
    candidates.next().is_none().then_some(SavedCommand {
        command,
        moved: None,
    })
}

#[derive(Default)]
struct DefinitionCache {
    revision: Weak<()>,
    digests: HashMap<Vec<u16>, Option<[u8; 32]>>,
}
use skill::{
    LoadedFrom, Skill, SkillCandidateSource, SkillFrontmatter, SkillRegistry, SkillSource,
};
use std::path::Path;
use std::sync::{Arc, Weak};
use tokio::sync::RwLock;
use tool_workflow::WorkflowTool;

pub(super) fn managed_workflows_disabled(
    managed_snapshot: &settings_watch::ManagedSettingsSnapshot,
) -> bool {
    managed_snapshot
        .effective_projection()
        .and_then(|projection| projection.subprojection("/disableWorkflows").ok())
        .and_then(|projection| projection.at_pointer("").and_then(|value| value.as_bool()))
        .unwrap_or(false)
}

pub(super) fn apply_workflow_policy(
    tool: WorkflowTool,
    settings: &EffectiveSettings,
    managed_disabled: bool,
) -> WorkflowTool {
    let (enabled, _) = super::resolve_workflow_session_enabled_from_effective(settings);
    let tool = tool
        .with_disable_workflows(managed_disabled)
        .with_session_enabled(enabled);
    if crate::bundled_skills_policy::bundled_workflows_admitted(
        settings.settings.disable_bundled_skills == Some(true),
        None,
    ) {
        tool
    } else {
        tool.with_allowed_builtin_workflow_names(Vec::new())
    }
}

pub(super) fn register_host_skills(
    reg: &mut CommandRegistry,
    construction_mode: ConversationMode,
    inline_visualization: bool,
    local_apps: bool,
) {
    if inline_visualization {
        crate::inline_visualization::register_skill(
            reg,
            &[visualization::TOOL_NAME.to_string(), "Bash".to_string()],
            "Bash",
        );
    }
    if local_apps
        && super::mode_allows_skill(
            construction_mode,
            Some(crate::local_apps::SKILL_LOADED_FROM),
        )
    {
        crate::local_apps::register_skill(
            reg,
            &[local_app::TOOL_NAME.to_string(), "Bash".to_string()],
            Some("Bash"),
        );
    }
}

fn potential_host_skills(reg: &mut CommandRegistry) {
    // The editor needs the union of both modes. It applies mode_allows_skill
    // to this catalog before showing a mode's initial selection.
    register_host_skills(reg, ConversationMode::Code, true, true);
    command_api::builtins::bundled::register_decision_skill(reg);
}

fn base_preview() -> CommandRegistry {
    let mut reg = super::base_command_registry(false);
    // Reserve host handlers installed after the engine exists.
    for name in ["side", "list-agents"] {
        reg.register_builtin_handler(Arc::new(
            command_api::builtin_support::UnimplementedCommandHandler::new(name, ""),
        ));
    }
    reg.register_alias(
        command_api::builtins::list_agents::LIST_AGENTS_ALIAS.into(),
        "list-agents".into(),
    );
    // Bind resolution-only aliases even when the live handlers need an engine.
    let names = reg
        .list_all()
        .iter()
        .map(|cmd| cmd.name.clone())
        .collect::<Vec<_>>();
    for name in names {
        for alias in reg.aliases_for(&name) {
            reg.register_alias(alias, name.clone());
        }
    }
    let media = tool_media::TOOL_NAMES
        .iter()
        .map(|name| name.to_string())
        .collect::<Vec<_>>();
    crate::media_skill::register_media_skill(&mut reg, &media);
    reg
}

/// All host command names (including aliases and non-prompts) reserved for Desktop.
pub fn desktop_reserved_commands() -> CommandRegistry {
    let mut reg = base_preview();
    potential_host_skills(&mut reg);
    reg
}

/// Preview all selectable modes of one Desktop session with user-only settings.
/// Live capability gates continue to be evaluated on the actual session.
pub async fn desktop_skill_preview(
    home: &Path,
    cwd: &Path,
) -> Result<CommandRegistry, SettingsError> {
    Ok(desktop_skill_sources(home, cwd).await?.registry)
}

/// All plugin paths remain owned by this preview until the caller finishes
/// reading metadata (including for temporary ZIP extractions).
pub struct DesktopSkillSources {
    pub registry: CommandRegistry,
    pub plugins: Vec<(
        lingxi_core::types::PluginId,
        plugin::PluginManifest,
        std::path::PathBuf,
    )>,
    pub managed_only: bool,
    pub project_names: HashSet<String>,
    pub incomplete: bool,
    _archives: Arc<plugin::PluginArchiveSession>,
}

/// Discover the same installed sources without enabling any plugin components.
pub async fn desktop_skill_sources(
    home: &Path,
    cwd: &Path,
) -> Result<DesktopSkillSources, SettingsError> {
    DesktopSkillPreviewBatch::default().sources(home, cwd).await
}

/// Per-preview extraction cache. Each workspace still resolves its own
/// project settings, plugin allowlist, aliases and workflow precedence.
#[derive(Default)]
pub struct DesktopSkillPreviewBatch {
    base: std::sync::OnceLock<CommandRegistry>,
    managed: tokio::sync::OnceCell<settings_watch::ManagedSettingsSnapshot>,
    files: command_api::markdown_loader::SkillDiskBatch,
    archives: Arc<plugin::PluginArchiveSession>,
}

impl DesktopSkillPreviewBatch {
    pub fn for_bot() -> Self {
        Self {
            files: command_api::markdown_loader::SkillDiskBatch::new(true),
            ..Self::default()
        }
    }

    /// Discover a single workspace using this preview's archive lifetime.
    pub async fn sources(
        &self,
        home: &Path,
        cwd: &Path,
    ) -> Result<DesktopSkillSources, SettingsError> {
        let mut reg = self.base.get_or_init(base_preview).clone();
        let cfg = DesktopConfig {
            cwd: cwd.to_owned(),
            lingxi_home: home.to_owned(),
            setting_source_scope: (true, false),
            ..DesktopConfig::default()
        };
        let managed = self
            .managed
            .get_or_init(|| settings_watch::managed_settings_snapshot_for_config(&cfg))
            .await;
        let settings = super::load_effective_settings_for_config(&cfg, Some(managed))?;
        let strict = plugin::StrictPluginOnlyPolicy::from_settings_tiers(
            managed.effective_json().iter().map(String::as_str),
        )
        .is_locked(plugin::PluginComponent::Skills);
        let user = dirs::home_dir().unwrap_or_else(|| home.to_owned());
        let mut project_names = HashSet::new();
        super::register_disk_commands(
            &mut reg,
            cwd,
            home,
            &settings_watch::managed_settings_dir(),
            &user,
            cfg.customization_gates,
            strict,
            &[],
            &[],
            Some(&mut project_names),
            &self.files,
        )
        .await;
        potential_host_skills(&mut reg);
        let archives = self.archives.clone();
        let context = plugin::PluginDiscoveryContext::new(
            cwd.to_owned(),
            permission::set_cwd::project_root_of(cwd).unwrap_or_else(|| cwd.to_owned()),
            archives.clone(),
        );
        let plugins_dir = std::env::var_os("LINGXI_PLUGIN_CACHE_DIR")
            .map_or_else(|| home.join("plugins"), std::path::PathBuf::from);
        let plugins = super::discover_plugin_set(
            true,
            (true, false),
            false,
            home,
            cwd,
            &context,
            &plugins_dir,
            &[],
            &[],
            false,
            None,
            managed,
            &Arc::new(telemetry::AnalyticsBus::disabled()),
        )
        .await;
        let registered = Arc::new(workflow::PluginWorkflowRegistry::new());
        for (id, manifest, root) in &plugins {
            registered.register(
                *id,
                plugin::manager::validated_plugin_workflows(manifest, root).await,
            );
        }
        let workflow = apply_workflow_policy(
            WorkflowTool::new(None).with_plugin_workflows(registered),
            &settings,
            managed_workflows_disabled(managed),
        );
        let descriptors = workflow.refresh_workflow_catalog(cwd);
        project_names.extend(
            descriptors
                .iter()
                .filter(|d| d.source == tool_workflow::WorkflowCatalogSource::ProjectSettings)
                .filter_map(|d| d.name.string_at("").map(str::to_owned)),
        );
        reg.replace_native_workflow_commands(crate::workflow_slash::workflow_slash_commands(
            &descriptors,
        ));
        Ok(DesktopSkillSources {
            registry: reg,
            plugins,
            managed_only: strict,
            project_names,
            incomplete: managed.read_failed(),
            _archives: archives,
        })
    }
}

/// Adapter from the model's live, pre-budget listing to the existing lexical
/// registry. Only metadata of admitted entries is indexed. No prompt bodies
/// or previously selected entries are retained across discovery requests.
pub(super) struct SessionCandidates {
    listing: Arc<dyn SkillListingProvider>,
    commands: Weak<RwLock<CommandRegistry>>,
    definitions: std::sync::Mutex<DefinitionCache>,
}

impl SessionCandidates {
    pub(super) fn new(
        listing: Arc<dyn SkillListingProvider>,
        commands: &Arc<RwLock<CommandRegistry>>,
    ) -> Self {
        Self {
            listing,
            commands: Arc::downgrade(commands),
            definitions: Default::default(),
        }
    }
}

// Keep the existing Desktop provider as the authority both for new reminders
// and for previously accepted instructions. Never rebuild dynamic prompts in
// order to check their availability.
#[async_trait::async_trait]
impl SkillListingProvider for SessionCandidates {
    fn uses_session_catalog(&self) -> bool {
        true
    }

    fn is_skill_available(
        &self,
        name: &lingxi_core::types::utf16_json::Utf16JsonProjection,
    ) -> bool {
        self.listing.is_skill_available(name)
    }

    async fn skill_listing_snapshot(
        &self,
    ) -> Result<orchestrator::prompt::skill_listing::SkillListingSnapshot, SettingsError> {
        preparation_snapshot(&self.listing)
            .await
            .map(|listing| (*listing).clone())
    }

    async fn bash_precommit_skills(
        &self,
        entries: &[orchestrator::prompt::skill_listing::SkillListingEntry],
    ) -> Result<tool_api::tool_trait::BashPrecommitSkills, SettingsError> {
        self.listing.bash_precommit_skills(entries).await
    }

    async fn reconcile_activations(&self, session_id: &str) -> Result<(), SettingsError> {
        use lingxi_core::host::invoked_skills as active;
        let scope = active::InvokedSkillScopeRef::new(Some(session_id), None);
        let records = active::activation_metadata_for_scope(scope);
        if !records.iter().any(|row| row.effective) {
            return Ok(());
        }
        // The listing call also refreshes a side session's parent snapshot.
        // An unreadable snapshot is not an empty one. Do not permanently
        // expire activations on an intermittent settings or storage failure.
        let snapshot = preparation_snapshot(&self.listing).await?;
        let listed: HashSet<_> = snapshot
            .entries
            .iter()
            .filter_map(|row| row.name.string_units(""))
            .collect();
        let commands = self.commands.upgrade();
        let guard = match commands.as_ref() {
            Some(registry) => Some(registry.read().await),
            None => None,
        };
        let mut cache = self
            .definitions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(registry) = guard.as_deref() {
            let revision = registry.snapshot_revision();
            if !cache.revision.ptr_eq(&revision) {
                cache.revision = revision;
                cache.digests.clear();
            }
        }
        let mut winners = HashMap::new();
        let mut invalid = HashSet::new();
        let mut permitted = |row: &active::SkillActivationMetadata| {
            let Some(registry) = guard.as_deref() else {
                return false;
            };
            let Some(saved) = saved_command(registry, &row.skill_name, &row.skill_path) else {
                return false;
            };
            let cmd = saved.command;
            if !cmd.name.semantically_eq(&row.skill_name) && !registry.session_skill_allowed(cmd) {
                return false;
            };
            let Some(key) = cmd.name.string_units("") else {
                return false;
            };
            if !registry.execution_allowed(cmd)
                || !cmd.is_enabled
                || (!row.explicit_only
                    && (!registry.session_skill_allowed(cmd)
                        || !self.is_skill_available(&cmd.name)
                        || !listed.contains(&key)))
            {
                return false;
            }
            // A reinvocation under the new qualified name supersedes the old
            // short-name activation even though the transcript preserves both names.
            let winner = winners.entry(key.clone()).or_insert(row.activation_id);
            if row.activation_id > *winner {
                invalid.insert(*winner);
                *winner = row.activation_id;
            } else if row.activation_id < *winner {
                return false;
            }
            if let Some((old, new)) = &saved.moved {
                if saved.digest() != Some(row.definition_sha256) {
                    return false;
                }
                active::relocate_activation(
                    scope,
                    row,
                    cmd.skill_root.as_deref().expect("plugin root"),
                    cmd.activation_definition_digest().expect("plugin template"),
                    |body| super::agent_skill_loader::replace_prompt_text(body, old, new),
                );
                return true;
            }
            cache
                .digests
                .entry(key)
                .or_insert_with(|| cmd.activation_definition_digest())
                .is_some_and(|digest| digest == row.definition_sha256)
        };
        let unavailable: Vec<_> = records
            .iter()
            .filter(|r| r.effective && !permitted(r))
            .map(|r| r.activation_id)
            .collect();
        invalid.extend(unavailable);
        active::expire_unavailable(scope, &invalid);
        Ok(())
    }
}

#[async_trait::async_trait]
impl SkillCandidateSource for SessionCandidates {
    fn uses_preparation_snapshot(&self) -> bool {
        true
    }

    async fn discover(&self, query: &str) -> Vec<skill::DiscoveredSkill> {
        let Some(commands) = self.commands.upgrade() else {
            return Vec::new();
        };
        let Ok(snapshot) = preparation_snapshot(&self.listing).await else {
            return Vec::new();
        };
        let mut candidates = SkillRegistry::new();
        {
            let registry = commands.read().await;
            for entry in &snapshot.entries {
                let Some(name) = entry.name.string_at("") else {
                    continue;
                };
                let Some(cmd) = registry.resolve(&entry.name) else {
                    continue;
                };
                if !super::skill_tool_supports(cmd)
                    || !registry.session_skill_allowed(cmd)
                    || cmd.disable_model_invocation
                    || !cmd.is_enabled
                {
                    continue;
                }
                let (source, loaded_from) = match cmd.source {
                    CommandSource::Bundled => (SkillSource::Bundled, LoadedFrom::Bundled),
                    CommandSource::Settings(scope) => {
                        (SkillSource::Settings(scope), LoadedFrom::Skills)
                    }
                    CommandSource::Plugin => (SkillSource::Plugin, LoadedFrom::Plugin),
                    CommandSource::Builtin | CommandSource::Mcp => continue,
                };
                let mut triggers = vec![name.to_owned()];
                if let command_api::SlashCommandKind::Markdown { frontmatter, .. }
                | command_api::SlashCommandKind::Plugin { frontmatter, .. }
                | command_api::SlashCommandKind::Bundled { frontmatter, .. } = &cmd.kind
                {
                    // RegistryCandidateSource indexes every registered trigger.
                    // Keep author opt-outs out of this automatic candidate set,
                    // without removing them from manual lookup or execution.
                    if frontmatter.auto_search == Some(false) {
                        continue;
                    }
                    if !entry.is_name_only {
                        triggers.extend(
                            frontmatter
                                .triggers
                                .iter()
                                .filter(|s| !s.trim().is_empty())
                                .cloned(),
                        );
                    }
                }
                if let Some(short) = cmd
                    .unqualified_name
                    .as_ref()
                    .filter(|short| {
                        registry
                            .resolve(short)
                            .is_some_and(|resolved| resolved.name == cmd.name)
                    })
                    .and_then(|short| short.string_at(""))
                {
                    triggers.push(short.to_owned());
                }
                if cmd.source == CommandSource::Bundled {
                    triggers.extend(
                        skill::builtin::desktop_builtin_triggers(name)
                            .iter()
                            .map(|s| (*s).to_owned()),
                    );
                }
                triggers.extend(
                    entry
                        .aliases
                        .iter()
                        .chain(entry.user_facing_name.iter())
                        .filter_map(|value| value.string_at(""))
                        .filter(|s| !s.trim().is_empty())
                        .map(str::to_owned),
                );
                // Do not re-expose a name-only description or a first line
                // inferred from the private body of a Markdown skill.
                let description = if !entry.is_name_only
                    && (cmd.has_user_specified_description || cmd.source == CommandSource::Bundled)
                {
                    cmd.description.clone()
                } else {
                    String::new().into()
                };
                if !entry.is_name_only {
                    triggers.extend(
                        entry
                            .when_to_use
                            .iter()
                            .chain(std::iter::once(&description))
                            .filter_map(|value| value.string_at(""))
                            .filter(|s| !s.trim().is_empty())
                            .map(str::to_owned),
                    );
                }
                triggers.sort_unstable();
                triggers.dedup();
                candidates.register(Skill {
                    name: name.to_owned(),
                    description,
                    frontmatter: SkillFrontmatter {
                        name: name.to_owned(),
                        triggers,
                        auto_search: true,
                        ..Default::default()
                    },
                    source,
                    loaded_from,
                    content: String::new().into(),
                    plugin_id: None,
                    file_path: Default::default(),
                });
            }
        }
        let mut matches = skill::RegistryCandidateSource::new(Arc::new(candidates))
            .discover(query)
            .await;
        // Preserve the existing matcher. Prefer a skill explicitly requested
        // by name when the reminder cannot fit all matching descriptions.
        let lower = query.to_lowercase();
        // A substring match is still useful, but must not take the description
        // budget away from the complete name explicitly present in the query.
        let word = |c: char| c.is_alphanumeric() || matches!(c, '-' | '_' | ':' | '.');
        matches.sort_by_key(|s| {
            let name = s.name.to_lowercase();
            let mut rank = 2u8;
            for (offset, _) in lower.match_indices(&name) {
                if !lower[..offset].chars().next_back().is_some_and(word)
                    && !lower[offset + name.len()..]
                        .chars()
                        .next()
                        .is_some_and(word)
                {
                    return 0;
                }
                rank = 1;
            }
            rank
        });
        matches
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lingxi_core::host::invoked_skills as active;
    use orchestrator::prompt::skill_listing::{
        scope_preparation_snapshot, LazySkillListingProvider, SkillListingSnapshot,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn skill_reconciliation_and_rendering_share_one_session_snapshot() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let provider = Arc::new(LazySkillListingProvider::new(move || {
            let counter = counter.clone();
            async move {
                if counter.fetch_add(1, Ordering::Relaxed) == 0 {
                    return Err(SettingsError::Missing("temporary".into()));
                }
                Ok(SkillListingSnapshot {
                    entries: vec![],
                    budget_settings: Default::default(),
                })
            }
        }));
        let commands = Arc::new(RwLock::new(CommandRegistry::new()));
        let live = Arc::new(SessionCandidates::new(provider, &commands));
        let search = skill::SkillDiscoveryPrefetch::new(
            live.clone(),
            Arc::new(platform_posix::PosixRuntime::new()),
        );
        let live: Arc<dyn SkillListingProvider> = live;
        let session = "catalog-reconciliation-single-snapshot";
        let scope = active::InvokedSkillScopeRef::new(Some(session), None);
        active::register_activation_with_message(
            &"old".into(),
            Path::new(""),
            &"body".into(),
            None,
            scope,
            lingxi_core::types::MessageId::new(),
        );
        assert!(live.reconcile_activations(session).await.is_err());
        assert!(active::activation_metadata_for_scope(scope)
            .iter()
            .any(|s| s.effective));
        scope_preparation_snapshot(async {
            live.reconcile_activations(session).await.unwrap();
            let pending = search.start("query".to_owned(), true).await;
            assert!(pending.is_ready());
            assert!(pending.take().await.is_empty());
            preparation_snapshot(&live).await.unwrap();
            assert_eq!(calls.load(Ordering::Relaxed), 2);
        })
        .await;
        assert!(!active::activation_metadata_for_scope(scope)
            .iter()
            .any(|s| s.effective));
        preparation_snapshot(&live).await.unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 3);
    }
}
