//! Metadata-only Desktop catalog. No orchestrator, tool execution or plugin activation.
use super::{settings_watch, DesktopConfig};
use command_api::CommandRegistry;
use lingxi_core::host::session_context::ConversationMode;
use lingxi_core::settings::{EffectiveSettings, SettingsError};
use std::path::Path;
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
    let workflow = apply_workflow_policy(
        WorkflowTool::new(None),
        &settings,
        managed_workflows_disabled(&managed),
    );
    reg.replace_native_workflow_commands(crate::workflow_slash::workflow_slash_commands(
        &workflow.refresh_workflow_catalog(cwd),
    ));
    Ok(reg)
}
