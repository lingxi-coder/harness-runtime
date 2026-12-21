//! Metadata-only Desktop catalog. No orchestrator, tool execution or plugin activation.
use super::{settings_watch, DesktopConfig};
use command_api::{CommandRegistry, CommandSource};
use lingxi_core::host::session_context::ConversationMode;
use lingxi_core::settings::{EffectiveSettings, SettingsError};
use orchestrator::prompt::skill_listing::SkillListingProvider;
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
    pub incomplete: bool,
    _archives: Arc<plugin::PluginArchiveSession>,
}

/// Discover the same installed sources without enabling any plugin components.
pub async fn desktop_skill_sources(
    home: &Path,
    cwd: &Path,
) -> Result<DesktopSkillSources, SettingsError> {
    let mut reg = base_preview();
    let cfg = DesktopConfig {
        cwd: cwd.to_owned(),
        lingxi_home: home.to_owned(),
        setting_source_scope: (true, false),
        ..DesktopConfig::default()
    };
    let managed = settings_watch::managed_settings_snapshot_for_config(&cfg).await;
    let settings = super::load_effective_settings_for_config(&cfg, Some(&managed))?;
    let strict = plugin::StrictPluginOnlyPolicy::from_settings_tiers(
        managed.effective_json().iter().map(String::as_str),
    )
    .is_locked(plugin::PluginComponent::Skills);
    let user = dirs::home_dir().unwrap_or_else(|| home.to_owned());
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
    )
    .await;
    potential_host_skills(&mut reg);
    let archives = Arc::new(plugin::PluginArchiveSession::new());
    let context = plugin::PluginDiscoveryContext::new(
        cwd.to_owned(),
        permission::set_cwd::project_root_of(cwd).unwrap_or_else(|| cwd.to_owned()),
        archives.clone(),
    );
    let plugins_dir = std::env::var_os("LINGXI_PLUGIN_CACHE_DIR")
        .map_or_else(|| home.join("plugins"), std::path::PathBuf::from);
    let plugins = super::discover_plugin_set(
        true,
        false,
        home,
        cwd,
        &context,
        &plugins_dir,
        &[],
        &[],
        false,
        None,
        &managed,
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
        managed_workflows_disabled(&managed),
    );
    reg.replace_native_workflow_commands(crate::workflow_slash::workflow_slash_commands(
        &workflow.refresh_workflow_catalog(cwd),
    ));
    Ok(DesktopSkillSources {
        registry: reg,
        plugins,
        managed_only: strict,
        incomplete: managed.read_failed(),
        _archives: archives,
    })
}

/// Adapter from the model's live, pre-budget listing to the existing lexical
/// registry. Only metadata of admitted entries is indexed. No prompt bodies
/// or previously selected entries are retained across discovery requests.
pub(super) struct SessionCandidates {
    listing: Arc<dyn SkillListingProvider>,
    commands: Weak<RwLock<CommandRegistry>>,
}

impl SessionCandidates {
    pub(super) fn new(
        listing: Arc<dyn SkillListingProvider>,
        commands: &Arc<RwLock<CommandRegistry>>,
    ) -> Self {
        Self {
            listing,
            commands: Arc::downgrade(commands),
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
        self.listing.skill_listing_snapshot().await
    }

    async fn bash_precommit_skills(
        &self,
        entries: &[orchestrator::prompt::skill_listing::SkillListingEntry],
    ) -> Result<tool_api::tool_trait::BashPrecommitSkills, SettingsError> {
        self.listing.bash_precommit_skills(entries).await
    }

    async fn reconcile_activations(&self, session_id: &str) {
        use lingxi_core::host::invoked_skills as active;
        let scope = active::InvokedSkillScopeRef::new(Some(session_id), None);
        let records = active::activation_metadata_for_scope(scope);
        if !records.iter().any(|row| row.effective) {
            return;
        }
        // The listing call also refreshes a side session's parent snapshot.
        let listed = self.listing.skill_listing_snapshot().await.ok();
        let commands = self.commands.upgrade();
        let guard = match commands.as_ref() {
            Some(registry) => Some(registry.read().await),
            None => None,
        };
        let permitted = |row: &active::SkillActivationMetadata| {
            let Some(registry) = guard.as_deref() else {
                return false;
            };
            let Some(cmd) = registry.resolve(&row.skill_name) else {
                return false;
            };
            if !registry.session_skill_allowed(cmd)
                || !self.is_skill_available(&cmd.name)
                || !listed
                    .as_ref()
                    .is_some_and(|snapshot| snapshot.entries.iter().any(|s| s.name == cmd.name))
            {
                return false;
            }
            if cmd.skill_root.as_deref().unwrap_or(Path::new("")) != row.skill_path {
                return false;
            }
            match &cmd.kind {
                command_api::SlashCommandKind::Markdown {
                    prompt_template, ..
                }
                | command_api::SlashCommandKind::Plugin {
                    prompt_template, ..
                } => active::definition_digest(prompt_template) == row.definition_sha256,
                _ if cmd.loaded_from.as_deref() == Some("syncedSkills") => cmd
                    .account_instruction_text()
                    .is_some_and(|body| active::definition_digest(&body) == row.definition_sha256),
                _ => true,
            }
        };
        let invalid = records
            .iter()
            .filter(|r| r.effective && !permitted(r))
            .map(|r| r.activation_id)
            .collect();
        active::expire_unavailable(scope, &invalid);
    }
}

#[async_trait::async_trait]
impl SkillCandidateSource for SessionCandidates {
    async fn discover(&self, query: &str) -> Vec<skill::DiscoveredSkill> {
        let Some(commands) = self.commands.upgrade() else {
            return Vec::new();
        };
        let Ok(snapshot) = self.listing.skill_listing_snapshot().await else {
            return Vec::new();
        };
        let mut candidates = SkillRegistry::new();
        {
            let registry = commands.read().await;
            for entry in snapshot.entries {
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
        matches.sort_by_key(|s| !lower.contains(&s.name.to_lowercase()));
        matches
    }
}
