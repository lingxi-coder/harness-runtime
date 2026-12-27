//! Source-preserving command projection for the `-p` stream-json initialize
//! response and system init event. Both use the same live command pool.

use command_api::{
    CommandRegistry, CommandSource, NativeCommandType, NativeSlashKind, SlashCommand,
};
use lingxi_core::types::utf16_json::Utf16JsonProjection;
use std::collections::HashSet;

use crate::desktop::CommandVisibilitySnapshot;

/// Per-request SDK presentation facts. Resolve the live model before taking
/// the command registry lock, including after an SDK model switch.
#[derive(Clone, Copy)]
pub(super) struct Session<'a> {
    pub entrypoint: Option<&'a str>,
    pub workflows: bool,
    pub xhigh: Option<bool>,
}

impl<'a> Session<'a> {
    pub(super) async fn for_control(
        entrypoint: Option<&'a str>,
        orchestrator: &dyn lingxi_core::host::OrchestratorHandle,
    ) -> Self {
        let workflows = orchestrator.dynamic_workflows_enabled().await;
        let xhigh = orchestrator
            .effort_command_snapshot()
            .await
            .ok()
            .flatten()
            .map(|snapshot| snapshot.capabilities.xhigh);
        Self {
            entrypoint,
            workflows,
            xhigh,
        }
    }

    pub(super) fn visible(self, command: &SlashCommand, native: bool) -> bool {
        if native
            && !self.workflows
            && command.source == CommandSource::Bundled
            && command.name.string_at("") == Some("workflow-authoring")
        {
            return false;
        }
        entrypoint_visible(command, self.entrypoint)
    }
}

/// Collect control descriptors without changing the registry used for command
/// dispatch, model-facing skill discovery, or product menus.
pub(super) fn collect(
    registry: &CommandRegistry,
    visibility: &CommandVisibilitySnapshot,
    session: Session<'_>,
) -> Vec<Utf16JsonProjection> {
    let reserved = native_reserved_spellings(registry, session.entrypoint);
    let native_defaults = registry.uses_native_command_defaults();
    visible_commands(registry, visibility, session)
        .into_iter()
        .filter_map(|command| {
            let name = command.name.string_units("")?;
            project_command(command, &name, &reserved, session, native_defaults)
        })
        .collect()
}

/// In 2.1.358 the command lists rank *builtin slots* only. For example, a
/// plugin after deep-research stays in place as compact takes the first slot.
/// The independently assembled skills list keeps discovery order.
pub(super) fn visible_commands<'a>(
    registry: &'a CommandRegistry,
    visibility: &CommandVisibilitySnapshot,
    session: Session<'_>,
) -> Vec<&'a SlashCommand> {
    let mut seen = HashSet::new();
    let mut commands = registry
        .headless_init_commands()
        .into_iter()
        .filter(|command| session.visible(command, registry.uses_native_command_defaults()))
        // Keep the first raw name even when that descriptor is not user invocable.
        .filter(|command| {
            command
                .name
                .string_units("")
                .is_some_and(|name| seen.insert(name))
        })
        .filter(|command| {
            command.user_invocable != Some(false) && !visibility.command_is_off(command)
        })
        .collect::<Vec<_>>();
    order_commands(&mut commands);
    commands
}

fn order_commands(commands: &mut [&SlashCommand]) {
    const PRIORITY: &[&str] = &[
        "compact",
        "clear",
        "goal",
        "usage",
        "code-review",
        "context",
        "loop",
        "reload-skills",
    ];
    // Markdown commands from the old commands/ trees form one locale-sorted
    // group after the skills/ trees, spanning user and project directories.
    let group = |command: &SlashCommand| match command.source {
        CommandSource::Settings(_)
            if command.native_slash_kind != Some(NativeSlashKind::Workflow) =>
        {
            u8::from(command.loaded_from.as_deref() == Some("commands_DEPRECATED"))
        }
        _ => 2,
    };
    if commands.iter().any(|command| group(command) == 1) {
        commands.sort_by(|a, b| {
            group(a).cmp(&group(b)).then_with(|| {
                if group(a) == 1 {
                    command_api::native_locale_compare_utf16(
                        &a.name.string_units("").unwrap_or_default(),
                        &b.name.string_units("").unwrap_or_default(),
                    )
                } else {
                    std::cmp::Ordering::Equal
                }
            })
        });
    }

    let mut builtins = commands
        .iter()
        .copied()
        .filter(|command| is_native_builtin(command))
        .collect::<Vec<_>>();
    builtins.sort_by_key(|command| {
        PRIORITY
            .iter()
            .position(|name| Some(*name) == command.name.string_at(""))
            .unwrap_or(PRIORITY.len())
    });
    for (slot, command) in commands
        .iter_mut()
        .filter(|command| is_native_builtin(command))
        .zip(builtins)
    {
        *slot = command;
    }
}

fn project_command(
    command: &SlashCommand,
    raw_name_units: &[u16],
    reserved_native_spellings: &HashSet<String>,
    session: Session<'_>,
    native_defaults: bool,
) -> Option<Utf16JsonProjection> {
    let name = command
        .user_facing_name
        .as_ref()
        .unwrap_or(&command.name)
        .clone();
    let primary_units = name.string_units("")?;
    let mut description = native_description(command, native_defaults);
    let host_line_runs_own = matches!(
        name.string_at(""),
        Some("compact" | "auto-mode-setup" | "autocompact")
    );

    let mut aliases = command
        .aliases
        .iter()
        .filter(|alias| alias.string_units("").as_deref() != Some(primary_units.as_slice()))
        .cloned()
        .collect::<Vec<_>>();

    // Native xAn exposes a qualified canonical name as an alias. For an
    // unqualified non-builtin prompt it exposes the canonical spelling only
    // when it is a legal skill name and does not shadow a reserved builtin.
    if raw_name_units != primary_units.as_slice()
        && should_expose_raw_name_alias(command, raw_name_units, reserved_native_spellings)
        && !aliases
            .iter()
            .any(|alias| alias.string_units("").as_deref() == Some(raw_name_units))
    {
        aliases.push(projection_from_units(raw_name_units.to_vec())?);
    }

    let mut argument_hint = sdk_argument_hint(command, session);
    if native_defaults
        && command.source == CommandSource::Bundled
        && command.native_slash_kind.is_none()
        && command.name.string_at("") == Some("code-review")
        && session.entrypoint.is_some_and(|ep| !ep.starts_with("sdk-"))
    {
        // Non-SDK entrypoints omit the optional review filters.
        if let Some((short, _)) = description
            .string_at("")
            .and_then(|text| text.split_once(" On Fable and on Opus"))
        {
            description = short.into();
        }
        if let Some(hint) = argument_hint.string_at("") {
            argument_hint = hint
                .replace(" [--include-nits] [--include-pre-existing]", "")
                .into();
        }
    }

    let mut fields = vec![
        ("name".to_owned(), name),
        ("description".to_owned(), description),
        ("argumentHint".to_owned(), argument_hint),
    ];
    if !aliases.is_empty() {
        fields.push((
            "aliases".to_owned(),
            Utf16JsonProjection::array(aliases).ok()?,
        ));
    }
    if is_native_builtin(command) {
        fields.push((
            "builtin".to_owned(),
            Utf16JsonProjection::parse("true").ok()?,
        ));
    }

    if let Some(label) = command
        .menu_description
        .as_deref()
        .filter(|label| !label.is_empty())
    {
        fields.push(("menuDescription".to_owned(), label.into()));
    }
    if let Some((source, ending)) = description_source(command) {
        fields.push(("source".to_owned(), source.into()));
        fields.push(("descriptionEnding".to_owned(), ending.into()));
    }
    if host_line_runs_own {
        fields.push((
            "hostLineRunsOwn".to_owned(),
            Utf16JsonProjection::parse("true").ok()?,
        ));
    }
    Utf16JsonProjection::object(fields).ok()
}

/// Print commands use SDK argument syntax in both product profiles. Preserve
/// custom hints and never substitute a same-named builtin's interactive hint.
fn sdk_argument_hint(command: &SlashCommand, session: Session<'_>) -> Utf16JsonProjection {
    if command.source == CommandSource::Builtin
        && command.native_catalog_order.is_some()
        && command.native_type.is_some()
        && matches!(command.kind, command_api::SlashCommandKind::Builtin { .. })
    {
        let name = command.name.string_at("").unwrap_or_default();
        if name == "effort" && (!session.workflows || session.xhigh == Some(false)) {
            return "<low|medium|high|xhigh|max|auto>".into();
        }
        return command_api::builtin_support::names::builtin_argument_hint(name, true)
            .unwrap_or_default()
            .into();
    }
    command.argument_hint.clone().unwrap_or_else(|| "".into())
}

fn should_expose_raw_name_alias(
    command: &SlashCommand,
    raw_name_units: &[u16],
    reserved_native_spellings: &HashSet<String>,
) -> bool {
    if raw_name_units.contains(&(b':' as u16)) {
        return true;
    }
    if command.native_type != Some(NativeCommandType::Prompt)
        || command.source == CommandSource::Mcp
        || is_native_builtin(command)
        || !is_native_skill_name(raw_name_units)
        || raw_name_units.starts_with(&"mcp__".encode_utf16().collect::<Vec<_>>())
    {
        return false;
    }

    let normalized = String::from_utf16_lossy(raw_name_units).to_ascii_lowercase();
    !reserved_native_spellings.contains(&normalized)
}

fn is_native_skill_name(units: &[u16]) -> bool {
    !units.is_empty()
        && units.iter().all(
            |unit| matches!(*unit, 0x41..=0x5a | 0x61..=0x7a | 0x30..=0x39 | 0x2e | 0x5f | 0x2d),
        )
}

fn is_native_builtin(command: &SlashCommand) -> bool {
    if command.native_type == Some(NativeCommandType::Local)
        && command.loaded_from.as_deref() == Some("plugin")
    {
        // Native JPe is checked before t4's non-prompt fallback.
        return false;
    }
    if command.native_type != Some(NativeCommandType::Prompt) {
        // Native t4 only distinguishes non-prompt MCP descriptors by
        // loadedFrom; every other non-prompt row is classified as builtin.
        return command.loaded_from.as_deref() != Some("mcp");
    }

    match command.source {
        CommandSource::Builtin | CommandSource::Bundled => true,
        CommandSource::Settings(_) | CommandSource::Plugin | CommandSource::Mcp => false,
    }
}

fn description_source(command: &SlashCommand) -> Option<(&'static str, &'static str)> {
    use lingxi_core::types::SettingsScope;
    if command.native_type != Some(NativeCommandType::Prompt) {
        return None;
    }
    if command.native_slash_kind == Some(NativeSlashKind::Workflow) {
        return Some(("workflow", " (dynamic workflow)"));
    }
    if command.loaded_from.as_deref() == Some("syncedSkills") {
        return None;
    }
    match command.source {
        CommandSource::Settings(SettingsScope::Managed) => Some(("managed", " (managed)")),
        CommandSource::Settings(SettingsScope::User) => Some(("user", " (user)")),
        CommandSource::Settings(SettingsScope::Project) => Some(("project", " (project)")),
        CommandSource::Settings(SettingsScope::Local) => Some(("local", " (project, gitignored)")),
        _ => None,
    }
}

fn native_description(command: &SlashCommand, native_defaults: bool) -> Utf16JsonProjection {
    if native_defaults {
        if let Some(description) = command_api::builtins::native_headless_description(command) {
            return description.into();
        }
        // The built-in workflow has different SDK and product listings.
        // A custom workflow can own this name and must retain its own text.
        if command.source == CommandSource::Bundled
            && command.native_slash_kind == Some(NativeSlashKind::Workflow)
            && command.name.string_at("") == Some("deep-research")
        {
            return "Deep research harness — fan-out web searches, fetch sources, adversarially verify claims, synthesize a cited report. (dynamic workflow)".into();
        }
    }
    let Some(description_units) = command.description.string_units("") else {
        return Utf16JsonProjection::from("");
    };
    if let Some((_, ending)) = description_source(command) {
        return append_text(&description_units, ending);
    }
    if command.source == CommandSource::Plugin
        && command.native_type == Some(NativeCommandType::Prompt)
        && command.loaded_from.as_deref() != Some("syncedSkills")
    {
        if let Some(plugin_name) = command.plugin_name.as_ref() {
            let mut units = "(".encode_utf16().collect::<Vec<_>>();
            units.extend(plugin_name.string_units("").unwrap_or_default());
            units.extend(") ".encode_utf16());
            units.extend(description_units);
            return projection_from_units(units).unwrap_or_else(|| command.description.clone());
        }
        return append_text(&description_units, " (plugin)");
    }
    command.description.clone()
}

fn native_reserved_spellings(
    registry: &CommandRegistry,
    entrypoint: Option<&str>,
) -> HashSet<String> {
    let mut reserved = native_builtin_plugin_spellings(entrypoint);
    for command in registry.list_all() {
        // A displayed project skill can replace the canonical descriptor
        // while the underlying builtin handler still reserves the spelling.
        // Do not treat arbitrary host aliases as reserved Native names.
        if command.user_facing_name.is_some() {
            if let Some(name) = command.name.string_at("") {
                if command_api::builtin_support::BUILTIN_COMMAND_NAMES.contains(&name)
                    && registry
                        .get_handler(&command.name)
                        .is_some_and(|handler| handler.name() == name)
                {
                    reserved.insert(name.to_owned());
                }
            }
        }
        let is_mzo_or_q4_descriptor = command.native_catalog_order.is_some();
        let is_bundled_skill = command.source == CommandSource::Bundled
            && command
                .native_source
                .as_ref()
                .and_then(|source| source.string_at(""))
                == Some("built-in")
            && command.native_slash_kind != Some(NativeSlashKind::Workflow);
        if !(is_mzo_or_q4_descriptor || is_bundled_skill)
            || !entrypoint_visible(command, entrypoint)
        {
            continue;
        }

        // Native KCe consumes descriptor name, display name, and aliases.
        // CommandRegistry's alias index can also contain unrelated host
        // registrations, so it is not part of the Native reserved set.
        if let Some(name) = command.name.string_units("") {
            insert_normalized_name(&mut reserved, &name);
        }
        if let Some(name) = command
            .user_facing_name
            .as_ref()
            .and_then(|name| name.string_units(""))
        {
            insert_normalized_name(&mut reserved, &name);
        }
        for alias in &command.aliases {
            if let Some(alias) = alias.string_units("") {
                insert_normalized_name(&mut reserved, &alias);
            }
        }
    }
    reserved
}

fn native_builtin_plugin_spellings(entrypoint: Option<&str>) -> HashSet<String> {
    let mut reserved = HashSet::new();
    let local_agent = entrypoint == Some("local-agent");

    // Native's builtin plugin initializer always loads plugin-authoring except
    // for local-agent. Claude Test is an account/policy-gated builtin plugin
    // that this runtime does not produce. Its spellings are reserved only if
    // an actual command descriptor is present in the registry above.
    if !local_agent {
        reserved.insert("plugin-authoring".to_owned());
    }
    reserved
}

pub(super) fn entrypoint_visible(command: &SlashCommand, entrypoint: Option<&str>) -> bool {
    match entrypoint {
        // Remote app sessions omit hidden local descriptors. SSH still
        // advertises those descriptors, like an ordinary SDK session.
        Some(
            "remote" | "remote_mobile" | "remote_desktop" | "remote_projects" | "remote_cowork",
        ) => !(command.source == CommandSource::Builtin && command.is_hidden),
        // Local agents retain workflows, scoped product skills and user skills.
        Some("local-agent")
            if command.source == CommandSource::Bundled
                && command.native_slash_kind != Some(NativeSlashKind::Workflow)
                && command.loaded_from.as_deref() == Some("bundled")
                && command.native_source.as_ref().and_then(|s| s.string_at(""))
                    == Some("built-in") =>
        {
            // Session modes cannot identify product extensions. The shared
            // dataviz skill is also available in both chat and code.
            matches!(
                command.name.string_at(""),
                Some(
                    "lingxi-api"
                        | "document-authoring"
                        | "artifact-design"
                        | "plan-artifact"
                        | "create-bot"
                        | "decision"
                )
            )
        }
        _ => true,
    }
}

fn insert_normalized_name(reserved: &mut HashSet<String>, units: &[u16]) {
    if units.iter().all(|unit| *unit <= 0x7f) {
        reserved.insert(String::from_utf16_lossy(units).to_ascii_lowercase());
    }
}

fn append_text(source_units: &[u16], suffix: &str) -> Utf16JsonProjection {
    let mut units = source_units.to_vec();
    units.extend(suffix.encode_utf16());
    projection_from_units(units).unwrap_or_else(|| Utf16JsonProjection::from(""))
}

fn projection_from_units(units: Vec<u16>) -> Option<Utf16JsonProjection> {
    Utf16JsonProjection::root_string(String::from_utf16_lossy(&units), units).ok()
}

#[cfg(test)]
mod native_workflow_projection_tests {
    use super::*;
    use command_api::{CommandFrontmatter, SlashCommandKind};

    const SDK: Session<'static> = Session {
        entrypoint: Some("sdk-cli"),
        workflows: true,
        xhigh: Some(true),
    };

    #[test]
    fn workflow_kind_changes_description_but_is_not_an_xan_wire_field() {
        let command = SlashCommand {
            name: "deep-research".into(),
            description: "Run the saved review workflow".into(),
            source: CommandSource::Settings(lingxi_core::types::SettingsScope::Project),
            native_type: Some(NativeCommandType::Prompt),
            native_slash_kind: Some(NativeSlashKind::Workflow),
            kind: SlashCommandKind::Bundled {
                frontmatter: CommandFrontmatter::default(),
                prompt_fn: None,
            },
            ..SlashCommand::default()
        };
        let name = command.name.string_units("").expect("workflow name");
        let projected = project_command(&command, &name, &HashSet::new(), SDK, true)
            .expect("workflow descriptor projects");
        assert_eq!(
            projected.string_units("/description"),
            Some(
                "Run the saved review workflow (dynamic workflow)"
                    .encode_utf16()
                    .collect()
            )
        );
        assert_eq!(projected.string_units("/kind"), None);
        assert_eq!(projected.string_at("/source"), Some("workflow"));
        assert_eq!(
            projected.string_at("/descriptionEnding"),
            Some(" (dynamic workflow)")
        );
    }

    #[test]
    fn sdk_priority_reorders_only_builtins_in_their_original_slots() {
        let prompt = |name: &str, source, loaded_from: &str| SlashCommand {
            name: name.into(),
            source,
            native_type: Some(NativeCommandType::Prompt),
            loaded_from: Some(loaded_from.to_owned()),
            ..SlashCommand::default()
        };
        use lingxi_core::types::SettingsScope::{Project, User};
        let rows = [
            prompt("zeta", CommandSource::Settings(User), "commands_DEPRECATED"),
            prompt("usage", CommandSource::Settings(Project), "skills"),
            prompt(
                "alpha",
                CommandSource::Settings(Project),
                "commands_DEPRECATED",
            ),
            prompt("deep-research", CommandSource::Bundled, "bundled"),
            prompt("fixture:skill", CommandSource::Plugin, "plugin"),
            prompt("code-review", CommandSource::Bundled, "bundled"),
            prompt("clear", CommandSource::Builtin, "builtin"),
            prompt("compact", CommandSource::Builtin, "builtin"),
            prompt("mcp__fixture__test", CommandSource::Mcp, "mcp"),
        ];
        let mut ordered = rows.iter().collect::<Vec<_>>();
        order_commands(&mut ordered);
        assert_eq!(
            ordered
                .iter()
                .map(|cmd| cmd.name.string_at("").unwrap())
                .collect::<Vec<_>>(),
            [
                "usage",
                "alpha",
                "zeta",
                "compact",
                "fixture:skill",
                "clear",
                "code-review",
                "deep-research",
                "mcp__fixture__test"
            ]
        );
    }

    #[test]
    fn user_skill_wire_tags_are_based_on_source_and_displayed_name() {
        let command = SlashCommand {
            name: "compact".into(),
            description: "custom compact".into(),
            source: CommandSource::Settings(lingxi_core::types::SettingsScope::Project),
            native_type: Some(NativeCommandType::Prompt),
            loaded_from: Some("skills".into()),
            ..SlashCommand::default()
        };
        let mut registry = CommandRegistry::new();
        command_api::builtins::register_all_builtin_commands(&mut registry);
        let mut renamed = command.clone();
        renamed.user_facing_name = Some("custom".into());
        registry.register_command(renamed.clone());
        let reserved = native_reserved_spellings(&registry, Some("sdk-cli"));
        let name = command.name.string_units("").unwrap();
        let project = |cmd: &SlashCommand| {
            project_command(cmd, &name, &reserved, SDK, true)
                .unwrap()
                .to_json_string()
                .unwrap()
        };
        assert_eq!(
            project(&command),
            r#"{"name":"compact","description":"custom compact (project)","argumentHint":"","source":"project","descriptionEnding":" (project)","hostLineRunsOwn":true}"#
        );
        assert_eq!(
            project(&renamed),
            r#"{"name":"custom","description":"custom compact (project)","argumentHint":"","source":"project","descriptionEnding":" (project)"}"#
        );
    }

    #[test]
    fn builtin_plugin_reservations_follow_runtime_availability_and_entrypoint() {
        let ordinary = native_builtin_plugin_spellings(None);
        assert!(ordinary.contains("plugin-authoring"));
        assert!(!ordinary.contains("claude-test"));
        assert!(!ordinary.contains("claude-test-execute"));
        assert!(!ordinary.contains("claude-test-draft"));

        let remote = native_builtin_plugin_spellings(Some("remote_desktop"));
        assert!(remote.contains("plugin-authoring"));
        assert!(!remote.contains("claude-test"));

        let local_agent = native_builtin_plugin_spellings(Some("local-agent"));
        assert!(local_agent.is_empty());

        let native_facade = SlashCommand {
            name: "plugin-authoring".into(),
            source: CommandSource::Bundled,
            loaded_from: Some("bundled".into()),
            native_source: Some("built-in".into()),
            ..SlashCommand::default()
        };
        assert!(!entrypoint_visible(&native_facade, Some("local-agent")));

        let user_owned_same_name = SlashCommand {
            name: "plugin-authoring".into(),
            source: CommandSource::Settings(lingxi_core::types::SettingsScope::User),
            loaded_from: Some("skills".into()),
            ..SlashCommand::default()
        };
        assert!(entrypoint_visible(
            &user_owned_same_name,
            Some("local-agent")
        ));
    }

    #[test]
    fn product_sdk_hints_use_print_syntax_without_replacing_interactive_or_custom_metadata() {
        let mut registry = CommandRegistry::new();
        command_api::builtins::register_all_builtin_commands(&mut registry);
        command_api::builtins::bundled::register_for_host(&mut registry, true, false);
        for (name, hint) in [
            ("model", "<model>"),
            ("goal", ""),
            ("context", ""),
            ("mcp", "[reconnect|enable|disable [<server>|all]]"),
        ] {
            let command = registry.resolve(&name.into()).unwrap();
            let projected = project_command(
                command,
                &command.name.string_units("").unwrap(),
                &HashSet::new(),
                SDK,
                false,
            )
            .unwrap();
            assert_eq!(projected.string_at("/argumentHint"), Some(hint));
            assert_eq!(
                projected.string_at("/description"),
                command.description.string_at("")
            );
        }
        let model = registry.resolve(&"model".into()).unwrap();
        assert_eq!(
            model.argument_hint.as_ref().and_then(|v| v.string_at("")),
            Some("[model]")
        );
        let mut custom = model.clone();
        custom.argument_hint = Some("[custom]".into());
        custom.native_catalog_order = None;
        assert_eq!(
            sdk_argument_hint(&custom, SDK).string_at(""),
            Some("[custom]")
        );
        custom.native_catalog_order = model.native_catalog_order;
        custom.source = CommandSource::Plugin;
        assert_eq!(
            sdk_argument_hint(&custom, SDK).string_at(""),
            Some("[custom]")
        );
    }

    #[test]
    fn sdk_hints_follow_live_capabilities_and_entrypoint_without_mutating_product_rows() {
        let mut registry = CommandRegistry::new();
        command_api::builtins::register_all_builtin_commands(&mut registry);
        command_api::builtins::bundled::register_for_host(&mut registry, true, true);
        let project = |name: &str, session| {
            let command = registry.resolve(&name.into()).unwrap();
            project_command(
                command,
                &command.name.string_units("").unwrap(),
                &HashSet::new(),
                session,
                true,
            )
            .unwrap()
        };
        let workflows_off = Session {
            workflows: false,
            ..SDK
        };
        let authoring = registry.resolve(&"workflow-authoring".into()).unwrap();
        assert!(!workflows_off.visible(authoring, true));
        assert!(workflows_off.visible(authoring, false));
        for session in [
            workflows_off,
            Session {
                xhigh: Some(false),
                ..SDK
            },
        ] {
            assert_eq!(
                project("effort", session).string_at("/argumentHint"),
                Some("<low|medium|high|xhigh|max|auto>")
            );
        }
        let remote = Session {
            entrypoint: Some("remote_desktop"),
            ..SDK
        };
        let review = project("code-review", remote);
        assert_eq!(review.string_at("/argumentHint"), Some("[low|medium|high|xhigh|max] [--fix] [--comment] [<pr#>|<branch>|<path>] [--stack] [--max-findings <n>|all]"));
        assert!(review
            .string_at("/description")
            .unwrap()
            .ends_with("until you pass --max-findings default."));
        assert!(project("code-review", SDK)
            .string_at("/argumentHint")
            .unwrap()
            .contains("--include-nits"));
    }

    #[test]
    fn local_agent_preserves_product_skills_and_workflows_while_remote_apps_hide_hidden_commands() {
        let mut registry = CommandRegistry::new();
        command_api::builtins::bundled::register_for_host(&mut registry, true, true);
        let visible = |name: &str| {
            entrypoint_visible(registry.resolve(&name.into()).unwrap(), Some("local-agent"))
        };
        assert!(!visible("loop"));
        assert!(!visible("dataviz"));
        assert!(visible("create-bot"));
        assert!(visible("document-authoring"));
        assert!(visible("lingxi-api"));
        let workflow = SlashCommand {
            name: "deep-research".into(),
            source: CommandSource::Bundled,
            native_slash_kind: Some(NativeSlashKind::Workflow),
            loaded_from: Some("bundled".into()),
            native_source: Some("built-in".into()),
            ..SlashCommand::default()
        };
        assert!(entrypoint_visible(&workflow, Some("local-agent")));
        let hidden = SlashCommand {
            name: "agents".into(),
            source: CommandSource::Builtin,
            is_hidden: true,
            ..SlashCommand::default()
        };
        assert!(!entrypoint_visible(&hidden, Some("remote_desktop")));
        assert!(entrypoint_visible(&hidden, Some("ssh-remote")));
        assert!(entrypoint_visible(&hidden, Some("sdk-cli")));
    }

    #[test]
    fn unavailable_claude_test_name_does_not_hide_a_project_skill_alias() {
        let registry = CommandRegistry::new();
        let reserved = native_reserved_spellings(&registry, None);
        let mut command = SlashCommand {
            name: "claude-test".into(),
            description: "Project-owned local browser test skill".into(),
            source: CommandSource::Settings(lingxi_core::types::SettingsScope::Project),
            native_type: Some(NativeCommandType::Prompt),
            loaded_from: Some("skills".into()),
            ..SlashCommand::default()
        };
        command.user_facing_name = Some("project test suite".into());
        let name = command.name.string_units("").expect("project skill name");
        let projected = project_command(&command, &name, &reserved, SDK, true)
            .expect("project skill should remain visible when the gated plugin is unavailable");
        let aliases = projected
            .at_pointer("/aliases")
            .and_then(|aliases| aliases.array_entries())
            .expect("project skill alias list");
        assert!(aliases
            .1
            .iter()
            .any(|(_, alias)| alias.as_str() == Some("claude-test")));
    }

    #[test]
    fn reserved_set_uses_native_sources_and_descriptor_aliases_only() {
        let mut registry = CommandRegistry::new();
        let mut native = SlashCommand {
            name: "native-builtin".into(),
            description: "Native source row".into(),
            source: CommandSource::Builtin,
            native_catalog_order: Some(7),
            aliases: vec!["native-alias".into()],
            ..SlashCommand::default()
        };
        native.user_facing_name = Some("Native Display".into());
        registry.register_command(native);
        registry.register_alias("host-only-alias".into(), "native-builtin".into());
        registry.register_command(SlashCommand {
            name: "lingxi-only-bundled".into(),
            description: "Not in Native KCe input".into(),
            source: CommandSource::Bundled,
            ..SlashCommand::default()
        });
        registry.register_command(SlashCommand {
            name: "deep-research".into(),
            description: "Workflow producer descriptor".into(),
            source: CommandSource::Bundled,
            loaded_from: Some("bundled".into()),
            native_source: Some("built-in".into()),
            native_slash_kind: Some(NativeSlashKind::Workflow),
            ..SlashCommand::default()
        });

        let reserved = native_reserved_spellings(&registry, None);
        assert!(reserved.contains("native-builtin"));
        assert!(reserved.contains("native display"));
        assert!(reserved.contains("native-alias"));
        assert!(!reserved.contains("host-only-alias"));
        assert!(!reserved.contains("lingxi-only-bundled"));
        assert!(!reserved.contains("deep-research"));
    }
}
