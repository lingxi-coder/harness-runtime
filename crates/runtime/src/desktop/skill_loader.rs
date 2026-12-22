//! `CommandRegistrySkillLoader` — bridges the `Skill` tool's [`SkillLoader`]
//! seam to the desktop [`CommandRegistry`].
//!
//! SKILLEXEC.2: the `Skill` tool resolves a model-supplied skill name to a real
//! slash command. TS does this via `getAllCommands()` + `findCommand`
//! (`tools/SkillTool/SkillTool.ts:399-409`); the Rust port injects this adapter
//! so `SkillTool::with_loader` reaches the same `CommandRegistry` the slash
//! dispatcher uses. The registry handle is shared (`Arc<RwLock<…>>`) with the
//! dispatcher, so plugin lifecycle mutations are visible to both.
//!
//! Mapping `SlashCommand` → [`SkillDescriptor`]:
//! - markdown / plugin-markdown commands are the model-invocable prompt skills
//!   (`command_type = Prompt`), carrying the markdown body as `body`, plus the
//!   frontmatter `model` / `allowed_tools` / `argument_names`;
//! - builtin and MCP-prompt commands map to `command_type = Other`, so the tool
//!   rejects them with the locked "is not a prompt-based skill" string (MCP
//!   prompt fetch has no Rust substrate — see the `SkillTool` module doc).

use std::sync::Arc;

use command_api::{CommandRegistry, SlashCommand, SlashCommandKind};
use lingxi_core::types::utf16_json::Utf16JsonProjection;
use tokio::sync::RwLock;
use tool_api::tool_trait::ToolError;
use tool_skill::skill::{SkillCommandType, SkillDescriptor, SkillLoader};

/// Whether the Skill tool can interpret this command type. Mode, session
/// selection and disable-model-invocation are separate runtime gates.
#[must_use]
pub fn skill_tool_supports(cmd: &SlashCommand) -> bool {
    command_type(cmd) == SkillCommandType::Prompt
}

fn command_type(cmd: &SlashCommand) -> SkillCommandType {
    match cmd.kind {
        SlashCommandKind::Builtin { .. } | SlashCommandKind::Mcp { .. } => SkillCommandType::Other,
        SlashCommandKind::Markdown { .. }
        | SlashCommandKind::Plugin { .. }
        | SlashCommandKind::Bundled { .. } => SkillCommandType::Prompt,
    }
}

/// Project a registered [`SlashCommand`] onto the [`SkillDescriptor`] subset the
/// `Skill` tool surfaces. `session_id` is the engine's per-session id, stamped on
/// every descriptor so the `Skill` tool can substitute `${LINGXI_SESSION_ID}` in
/// the body (TS `getSessionId()`).
pub(super) fn to_descriptor(cmd: &SlashCommand, session_id: Option<&str>) -> SkillDescriptor {
    let session_id = session_id.map(str::to_owned);
    match &cmd.kind {
        // Markdown-defined (project/user/managed) or plugin-shipped markdown
        // commands are the model-invocable prompt skills.
        SlashCommandKind::Markdown {
            frontmatter,
            prompt_template,
            ..
        }
        | SlashCommandKind::Plugin {
            frontmatter,
            prompt_template,
            ..
        } => SkillDescriptor {
            name: cmd.name.clone(),
            description: cmd.description.clone(),
            body: prompt_template.clone(),
            disable_model_invocation: cmd.disable_model_invocation,
            command_type: command_type(cmd),
            model: frontmatter.model.clone(),
            effort: frontmatter.effort.clone(),
            allowed_tools: frontmatter.allowed_tools.clone().unwrap_or_default(),
            disallowed_tools: frontmatter.disallowed_tools.clone().unwrap_or_default(),
            argument_names: cmd.argument_names.clone(),
            // SKILLEXEC.6: forward the frontmatter `shell` selector so embedded
            // `!command` expansion routes through the author's chosen shell.
            shell: frontmatter.shell,
            // On-disk / plugin markdown is NOT MCP-sourced (TS `loadedFrom !==
            // 'mcp'`), so shell expansion runs for these commands.
            skip_shell_expansion: false,
            skill_root: cmd.skill_root.clone(),
            // Forked-skill declarations from the markdown frontmatter — these
            // are what make `context: fork` reach the Skill tool at all.
            context: frontmatter.context.clone(),
            background: frontmatter.background,
            agent: frontmatter.agent.clone(),
            session_id,
            dynamic_body: None,
        },
        // Builtin handlers are not prompt-based skills.
        SlashCommandKind::Builtin { .. } => SkillDescriptor {
            name: cmd.name.clone(),
            description: cmd.description.clone(),
            disable_model_invocation: cmd.disable_model_invocation,
            command_type: command_type(cmd),
            session_id,
            ..SkillDescriptor::default()
        },
        // Bundled programmatic skills (the `/loop` family, port of
        // `registerBundledSkill`). Prompt-typed and model-invocable; the body is
        // produced dynamically by `prompt_fn` at call time (`getPromptForCommand`,
        // loop.ts:84), so `body` is left empty and `dynamic_body` carries the
        // builder.
        SlashCommandKind::Bundled {
            frontmatter,
            prompt_fn,
        } => SkillDescriptor {
            name: cmd.name.clone(),
            description: cmd.description.clone(),
            // Account prompts are immutable text. Record the actual definition
            // for continuity checks without evaluating dynamic builtins.
            body: cmd.account_instruction_text().unwrap_or_else(|| "".into()),
            disable_model_invocation: cmd.disable_model_invocation,
            command_type: command_type(cmd),
            model: frontmatter.model.clone(),
            effort: frontmatter.effort.clone(),
            allowed_tools: frontmatter.allowed_tools.clone().unwrap_or_default(),
            disallowed_tools: frontmatter.disallowed_tools.clone().unwrap_or_default(),
            argument_names: Vec::new(),
            shell: frontmatter.shell,
            skip_shell_expansion: prompt_fn
                .as_ref()
                .is_some_and(|prompt| prompt.skip_shell_expansion()),
            skill_root: None,
            context: frontmatter.context.clone(),
            background: frontmatter.background,
            agent: frontmatter.agent.clone(),
            session_id,
            dynamic_body: prompt_fn.clone(),
        },
        // MCP-prompt bridges are not prompt-based skills AND are remote/untrusted:
        // mark `skip_shell_expansion` so their body is never shell-expanded (TS
        // `loadedFrom !== 'mcp'` gate). Inert today since `Other` is rejected
        // before expansion, but kept faithful for when MCP prompts gain substrate.
        SlashCommandKind::Mcp { .. } => SkillDescriptor {
            name: cmd.name.clone(),
            description: cmd.description.clone(),
            disable_model_invocation: cmd.disable_model_invocation,
            command_type: command_type(cmd),
            skip_shell_expansion: true,
            // MCP skills have no `baseDir` (TS), so `${LINGXI_SKILL_DIR}` is left
            // as-is; `${LINGXI_SESSION_ID}` is still substituted (TS step 3 runs
            // regardless of `loadedFrom`).
            session_id,
            ..SkillDescriptor::default()
        },
    }
}

/// One session's existing pre-budget provider. Share its handle, never its
/// contents: reloads, account changes and conditional activation can change it.
#[derive(Clone, Default)]
pub(super) struct BotListing(
    Arc<
        std::sync::OnceLock<
            std::sync::Weak<dyn orchestrator::prompt::skill_listing::SkillListingProvider>,
        >,
    >,
);

#[derive(Clone, Default)]
pub(super) struct BotNames(Option<Arc<std::collections::HashSet<Vec<u16>>>>);

impl BotListing {
    pub(super) async fn current(&self) -> BotNames {
        let Some(provider) = self.0.get() else {
            return BotNames::default();
        };
        let mut names = std::collections::HashSet::new();
        if let Some(provider) = provider.upgrade() {
            if let Ok(snapshot) = provider.skill_listing_snapshot().await {
                names.extend(
                    snapshot
                        .entries
                        .iter()
                        .filter_map(|e| e.name.string_units("")),
                );
            }
        }
        BotNames(Some(Arc::new(names)))
    }
}

impl BotNames {
    // Resolve listed commands to their descriptor so Skill can explain why
    // a command such as /init must be run by the user. Never preload it.
    fn listed(&self, command: &SlashCommand) -> bool {
        self.0.as_ref().is_none_or(|names| {
            command
                .name
                .string_units("")
                .is_some_and(|key| names.contains(&key))
        })
    }

    pub(super) fn allows(&self, command: &SlashCommand) -> bool {
        self.0.is_none() || (skill_tool_supports(command) && self.listed(command))
    }
}

/// [`SkillLoader`] backed by the shared desktop [`CommandRegistry`].
pub struct CommandRegistrySkillLoader {
    registry: Arc<RwLock<CommandRegistry>>,
    pub(super) bot_listing: BotListing,
    /// The engine's per-session id, stamped on every resolved descriptor so the
    /// `Skill` tool substitutes `${LINGXI_SESSION_ID}` in the body (TS
    /// `getSessionId()`). `None` keeps the token un-substituted (e.g. tests that
    /// construct the loader without a session).
    session_id: Option<String>,
    /// Shared per-session lifetime usage recorder. The same handle is wired to
    /// slash dispatch so the Native 60-second debounce spans both paths.
    skill_usage_session: Option<command_api::skill_usage::SkillUsageSession>,
    invocation_observer: Option<command_api::SkillInvocationObserver>,
    command_snapshot_provider: Option<command_api::CommandSnapshotProvider>,
}

impl CommandRegistrySkillLoader {
    /// Wrap the shared command registry handle. The same `Arc` is later filled
    /// with the fully-built registry and handed to the slash dispatcher, so the
    /// loader and dispatcher observe one command set. Constructs with no session
    /// id (the `${LINGXI_SESSION_ID}` token is left as-is); use
    /// [`Self::with_session_id`] to wire the engine's session id.
    #[must_use]
    pub fn new(registry: Arc<RwLock<CommandRegistry>>) -> Self {
        Self {
            registry,
            bot_listing: BotListing::default(),
            session_id: None,
            skill_usage_session: None,
            invocation_observer: None,
            command_snapshot_provider: None,
        }
    }

    pub(super) fn bind_listing(
        &self,
        provider: &Arc<dyn orchestrator::prompt::skill_listing::SkillListingProvider>,
    ) {
        let _ = self.bot_listing.0.set(Arc::downgrade(provider));
    }

    /// Wrap the shared command registry handle and stamp `session_id` on every
    /// resolved descriptor (so `${LINGXI_SESSION_ID}` substitutes to it).
    #[must_use]
    pub fn with_session_id(registry: Arc<RwLock<CommandRegistry>>, session_id: String) -> Self {
        Self {
            session_id: Some(session_id),
            ..Self::new(registry)
        }
    }

    /// Wire the plugin-monitor observer used after a prompt descriptor passes
    /// the Skill tool's invocation guards.
    #[must_use]
    pub fn with_invocation_observer(
        mut self,
        observer: command_api::SkillInvocationObserver,
    ) -> Self {
        self.invocation_observer = Some(observer);
        self
    }

    /// Share the session-scoped lifetime usage recorder with slash dispatch.
    #[must_use]
    pub fn with_skill_usage_session(
        mut self,
        session: command_api::skill_usage::SkillUsageSession,
    ) -> Self {
        self.skill_usage_session = Some(session);
        self
    }

    /// Refresh cwd-scoped command rows before this loader reads the registry.
    #[must_use]
    pub fn with_command_snapshot_provider(
        mut self,
        provider: command_api::CommandSnapshotProvider,
    ) -> Self {
        self.command_snapshot_provider = Some(provider);
        self
    }
}

#[async_trait::async_trait]
impl SkillLoader for CommandRegistrySkillLoader {
    async fn load(&self, name: &Utf16JsonProjection) -> Result<Option<SkillDescriptor>, ToolError> {
        if let Some(provider) = &self.command_snapshot_provider {
            provider().await;
        }
        // Use the pre-budget snapshot, so search-only skills remain callable.
        let listing = self.bot_listing.current().await;
        // `resolve` follows aliases (TS `findCommand` over name + aliases).
        let reg = self.registry.read().await;
        Ok(reg
            .resolve(name)
            .filter(|cmd| reg.session_skill_allowed(cmd))
            .filter(|cmd| listing.listed(cmd))
            .map(|cmd| to_descriptor(cmd, self.session_id.as_deref())))
    }

    async fn skill_invoked(
        &self,
        canonical_name: &Utf16JsonProjection,
        input_name: &Utf16JsonProjection,
    ) {
        if let Some(session) = self.skill_usage_session.as_ref() {
            if let Err(error) = session.record(canonical_name) {
                tracing::warn!(%error, "failed to record Skill-tool usage");
            }
        }
        if let Some(observer) = self.invocation_observer.as_ref() {
            observer(input_name.clone()).await;
        }
    }

    /// Every registered command name, so a lookup miss on a bare `foo` can
    /// point at a plugin-qualified `some-plugin:foo`. Only names are exposed —
    /// the suggestion never needs a descriptor, and building them all would
    /// touch disk for a path that is already an error.
    async fn list_names(&self) -> Vec<Utf16JsonProjection> {
        if let Some(provider) = &self.command_snapshot_provider {
            provider().await;
        }
        let listing = self.bot_listing.current().await;
        let reg = self.registry.read().await;
        reg.list_all()
            .iter()
            .filter(|cmd| reg.session_skill_allowed(cmd) && listing.allows(cmd))
            .map(|cmd| cmd.name.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use command_api::{CommandFrontmatter, CommandSource};
    use std::path::PathBuf;

    fn markdown_cmd(name: &str, body: &str) -> SlashCommand {
        SlashCommand {
            name: name.to_string().into(),
            description: format!("{name} description").into(),
            argument_names: vec!["name".into()],
            source: CommandSource::Settings(lingxi_core::types::SettingsScope::Project),
            kind: SlashCommandKind::Markdown {
                file_path: PathBuf::from(format!("/x/{name}.md")),
                frontmatter: CommandFrontmatter {
                    model: Some("opus".to_string()),
                    allowed_tools: Some(vec!["Bash".to_string()]),
                    argument_names: vec!["name".into()],
                    ..CommandFrontmatter::default()
                },
                prompt_template: body.into(),
            },
            ..SlashCommand::default()
        }
    }

    #[tokio::test]
    async fn read_roots_follow_skill_registration_and_removal() {
        use tool_api::builtin_context::SkillReadRoots;
        let registry = Arc::new(RwLock::new(CommandRegistry::new()));
        let roots = RegisteredSkillReadRoots(registry.clone());
        assert!(roots.roots().await.is_empty());
        let mut command = markdown_cmd("dataviz", "Read references/choosing-a-form.md");
        command.skill_root = Some(PathBuf::from("/skills/dataviz"));
        command.loaded_from = Some("test-plugin".into());
        registry.write().await.register_command(command);
        assert_eq!(roots.roots().await, vec![PathBuf::from("/skills/dataviz")]);
        registry.write().await.unregister_loaded_from("test-plugin");
        assert!(roots.roots().await.is_empty());
    }

    #[tokio::test]
    async fn resolves_registered_markdown_command_to_prompt_descriptor() {
        let mut reg = CommandRegistry::new();
        reg.register_command(markdown_cmd("review-pr", "Review $ARGUMENTS"));
        let loader = CommandRegistrySkillLoader::new(Arc::new(RwLock::new(reg)));

        let desc = loader
            .load(&"review-pr".into())
            .await
            .expect("load ok")
            .expect("command present");
        assert_eq!(desc.name.string_at(""), Some("review-pr"));
        assert_eq!(
            desc.description.string_at(""),
            Some("review-pr description")
        );
        assert_eq!(desc.body.string_at(""), Some("Review $ARGUMENTS"));
        assert_eq!(desc.command_type, SkillCommandType::Prompt);
        assert_eq!(desc.model.as_deref(), Some("opus"));
        assert_eq!(desc.allowed_tools, vec!["Bash".to_string()]);
        assert_eq!(
            desc.argument_names
                .iter()
                .map(|name| name.string_at(""))
                .collect::<Vec<_>>(),
            vec![Some("name")]
        );
        assert!(!desc.disable_model_invocation);
    }

    #[tokio::test]
    async fn preserves_exact_command_name_and_description_units_in_skill_descriptor() {
        let raw_name =
            Utf16JsonProjection::root_string(String::from_utf16_lossy(&[0xd800]), vec![0xd800])
                .expect("exact command name fixture");
        let raw_description = Utf16JsonProjection::root_string(
            String::from_utf16_lossy(&[b'd' as u16, 0xdfff]),
            vec![b'd' as u16, 0xdfff],
        )
        .expect("exact description fixture");
        let mut registry = CommandRegistry::new();
        registry.register_command(SlashCommand {
            name: raw_name.clone(),
            description: raw_description.clone(),
            source: CommandSource::Settings(lingxi_core::types::SettingsScope::Project),
            kind: SlashCommandKind::Markdown {
                file_path: PathBuf::from("/x/exact.md"),
                frontmatter: CommandFrontmatter::default(),
                prompt_template: Utf16JsonProjection::parse(r#""body\ud800 $ARGUMENTS""#).unwrap(),
            },
            ..SlashCommand::default()
        });
        let loader = CommandRegistrySkillLoader::new(Arc::new(RwLock::new(registry)));
        let descriptor = loader
            .load(&raw_name)
            .await
            .expect("load succeeds")
            .expect("exact Source name resolves");
        assert_eq!(
            descriptor.body.string_units(""),
            Utf16JsonProjection::parse(r#""body\ud800 $ARGUMENTS""#)
                .unwrap()
                .string_units("")
        );
        assert_eq!(descriptor.name.string_units(""), raw_name.string_units(""));
        assert_eq!(
            descriptor.description.string_units(""),
            raw_description.string_units("")
        );
    }

    #[tokio::test]
    async fn session_skill_grants_filter_load_and_names_without_hiding_manual_commands() {
        let mut registry = CommandRegistry::new();
        registry.register_command(markdown_cmd("verify", "body"));
        registry.register_command(markdown_cmd("simplify", "body"));
        registry.set_session_skill_allowlist(Some(vec!["verify".to_string()]));
        let registry = Arc::new(RwLock::new(registry));
        let loader = CommandRegistrySkillLoader::new(registry.clone());
        assert!(loader.load(&"verify".into()).await.unwrap().is_some());
        assert!(loader.load(&"simplify".into()).await.unwrap().is_none());
        assert_eq!(
            loader
                .list_names()
                .await
                .iter()
                .map(|name| name.string_at(""))
                .collect::<Vec<_>>(),
            vec![Some("verify")]
        );
        assert!(registry.read().await.resolve(&"simplify".into()).is_some());
        registry.write().await.set_session_skill_allowlist(None);
        assert!(loader.load(&"simplify".into()).await.unwrap().is_some());
    }

    /// A skill's declared `effort` must reach the descriptor.
    ///
    /// It previously stopped at the frontmatter reader, which never parsed the
    /// key, so `try_fork` fed `effort: None` into every forked-skill scoping
    /// record no matter what the skill declared. Upstream's skill->command
    /// builder carries it (`wXe({… effort: De …})`) and the scoping spreads it
    /// in conditionally (`…n.effort !== void 0 && { effort: n.effort }`).
    #[tokio::test]
    async fn a_declared_effort_reaches_the_descriptor() {
        let mut reg = CommandRegistry::new();
        let mut cmd = markdown_cmd("deep-review", "body");
        if let SlashCommandKind::Markdown { frontmatter, .. } = &mut cmd.kind {
            frontmatter.effort = Some("high".to_string());
        }
        reg.register_command(cmd);
        reg.register_command(markdown_cmd("plain", "body"));
        let loader = CommandRegistrySkillLoader::new(Arc::new(RwLock::new(reg)));

        let declared = loader
            .load(&"deep-review".into())
            .await
            .expect("load ok")
            .expect("present");
        assert_eq!(
            declared.effort.as_deref(),
            Some("high"),
            "a declared effort must survive to the descriptor"
        );

        let undeclared = loader
            .load(&"plain".into())
            .await
            .expect("load ok")
            .expect("present");
        assert_eq!(
            undeclared.effort, None,
            "a skill that declares none stays none"
        );
    }

    #[tokio::test]
    async fn unregistered_name_resolves_to_none() {
        let reg = CommandRegistry::new();
        let loader = CommandRegistrySkillLoader::new(Arc::new(RwLock::new(reg)));
        assert!(loader
            .load(&"nope".into())
            .await
            .expect("load ok")
            .is_none());
    }

    #[tokio::test]
    async fn builtin_command_maps_to_non_prompt_other() {
        let mut reg = CommandRegistry::new();
        reg.register_command(SlashCommand {
            name: "help".into(),
            description: "Show help".into(),
            source: CommandSource::Builtin,
            kind: SlashCommandKind::Builtin {
                handler_id: "help".to_string(),
            },
            ..SlashCommand::default()
        });
        let command = reg.resolve(&"help".into()).unwrap();
        let listing = BotNames(Some(Arc::new(["help".encode_utf16().collect()].into())));
        assert!(listing.listed(command));
        assert!(!listing.allows(command));
        assert!(!BotNames(Some(Default::default())).listed(command));
        let loader = CommandRegistrySkillLoader::new(Arc::new(RwLock::new(reg)));
        let desc = loader
            .load(&"help".into())
            .await
            .expect("load ok")
            .expect("present");
        // → rejected by the tool with the locked "is not a prompt-based skill".
        assert_eq!(desc.command_type, SkillCommandType::Other);
    }

    #[tokio::test]
    async fn ordinary_markdown_command_does_not_carry_skill_root() {
        let mut reg = CommandRegistry::new();
        reg.register_command(markdown_cmd("dir-skill", "uses ${LINGXI_SKILL_DIR}"));
        let loader = CommandRegistrySkillLoader::with_session_id(
            Arc::new(RwLock::new(reg)),
            "sess:test-1".to_string(),
        );
        let desc = loader
            .load(&"dir-skill".into())
            .await
            .expect("load ok")
            .expect("present");
        assert!(desc.skill_root.is_none());
        assert_eq!(desc.session_id.as_deref(), Some("sess:test-1"));
    }

    #[tokio::test]
    async fn skills_loaded_command_carries_declared_skill_root() {
        let mut cmd = markdown_cmd("dir-skill", "uses ${LINGXI_SKILL_DIR}");
        cmd.loaded_from = Some("skills".to_string());
        cmd.skill_root = Some(PathBuf::from("/x/dir-skill"));
        let mut reg = CommandRegistry::new();
        reg.register_command(cmd);
        let loader = CommandRegistrySkillLoader::new(Arc::new(RwLock::new(reg)));
        let desc = loader
            .load(&"dir-skill".into())
            .await
            .expect("load ok")
            .expect("present");
        assert_eq!(
            desc.skill_root.as_deref(),
            Some(std::path::Path::new("/x/dir-skill"))
        );
        assert!(!desc.skip_shell_expansion);
    }

    #[tokio::test]
    async fn no_session_id_leaves_descriptor_session_unset() {
        let mut reg = CommandRegistry::new();
        reg.register_command(markdown_cmd("plain", "body"));
        // `new` wires no session id.
        let loader = CommandRegistrySkillLoader::new(Arc::new(RwLock::new(reg)));
        let desc = loader
            .load(&"plain".into())
            .await
            .expect("load ok")
            .expect("present");
        assert!(desc.session_id.is_none());
        assert!(desc.skill_root.is_none());
    }

    #[tokio::test]
    async fn product_guide_uses_the_same_topic_prompt_as_slash_invocation() {
        let mut reg = CommandRegistry::new();
        command_api::builtins::register_bundled_skills(&mut reg, false);
        let loader = CommandRegistrySkillLoader::new(Arc::new(RwLock::new(reg)));
        for (name, args) in [
            ("lingxi-api", "bots"),
            ("lingxi-api", "如何发送消息"),
            ("lingxi-api", "remote-control"),
            ("document-authoring", "Write a report"),
            ("artifact-design", "Publish the notes"),
            ("plan-artifact", "Publish the plan"),
            ("create-bot", "Create a writing partner"),
        ] {
            let guide = loader.load(&name.into()).await.unwrap().unwrap();
            assert_eq!(guide.command_type, SkillCommandType::Prompt);
            assert!(!guide.disable_model_invocation);
            assert!(guide.allowed_tools.is_empty());
            assert!(guide.skip_shell_expansion);
            assert!(guide.skill_root.is_none());
            let prompt = guide.dynamic_body.unwrap().build(&args.into());
            assert_eq!(
                prompt,
                skill::desktop_builtin_skill_prompt(name, &args.into()).unwrap()
            );
        }
        assert!(loader.load(&"claude-api".into()).await.unwrap().is_none());
        assert!(loader.load(&"lingxi".into()).await.unwrap().is_none());
        assert!(loader.load(&"docs".into()).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn bundled_command_maps_to_prompt_with_dynamic_body() {
        use command_api::BundledPromptFn;
        struct B;
        impl BundledPromptFn for B {
            fn build(&self, args: &Utf16JsonProjection) -> Utf16JsonProjection {
                let mut units = "built:".encode_utf16().collect::<Vec<_>>();
                units.extend(args.string_units("").unwrap());
                Utf16JsonProjection::root_string(String::from_utf16_lossy(&units), units).unwrap()
            }
        }
        let mut reg = CommandRegistry::new();
        reg.register_command(SlashCommand {
            name: "loop".into(),
            description: "loopy".into(),
            source: CommandSource::Bundled,
            kind: SlashCommandKind::Bundled {
                frontmatter: CommandFrontmatter {
                    model: Some("opus".to_string()),
                    allowed_tools: Some(vec!["CronCreate".to_string()]),
                    ..CommandFrontmatter::default()
                },
                prompt_fn: Some(Arc::new(B)),
            },
            loaded_from: Some("bundled".to_string()),
            ..SlashCommand::default()
        });
        let loader = CommandRegistrySkillLoader::new(Arc::new(RwLock::new(reg)));
        let desc = loader
            .load(&"loop".into())
            .await
            .expect("load ok")
            .expect("present");
        assert_eq!(desc.command_type, SkillCommandType::Prompt);
        assert_eq!(desc.description.string_at(""), Some("loopy"));
        assert_eq!(desc.model.as_deref(), Some("opus"));
        assert_eq!(desc.allowed_tools, vec!["CronCreate".to_string()]);
        let builder = desc.dynamic_body.as_ref().expect("dynamic_body carried");
        assert_eq!(builder.build(&"x".into()).string_at(""), Some("built:x"));
    }

    #[tokio::test]
    async fn disable_model_invocation_flag_is_carried() {
        let mut reg = CommandRegistry::new();
        let mut cmd = markdown_cmd("internal", "body");
        cmd.disable_model_invocation = true;
        reg.register_command(cmd);
        let loader = CommandRegistrySkillLoader::new(Arc::new(RwLock::new(reg)));
        let desc = loader
            .load(&"internal".into())
            .await
            .expect("load ok")
            .expect("present");
        assert!(desc.disable_model_invocation);
        assert_eq!(desc.command_type, SkillCommandType::Prompt);
    }

    /// The suggestion in `Unknown skill:` can only name a plugin-qualified
    /// command if the loader can enumerate one. The trait's default returns an
    /// empty list — correct for hermetic loaders, but silently disabling the
    /// hint here — so pin that THIS loader overrides it.
    #[tokio::test]
    async fn list_names_reports_the_registered_commands() {
        let mut reg = CommandRegistry::new();
        reg.register_command(markdown_cmd("some-plugin:deploy", "body"));
        reg.register_command(markdown_cmd("other", "body"));
        let loader = CommandRegistrySkillLoader::new(Arc::new(RwLock::new(reg)));
        let mut names = loader.list_names().await;
        names.sort_by_key(|name| name.string_units("").unwrap());
        assert_eq!(
            names
                .iter()
                .map(|name| name.string_at("").unwrap())
                .collect::<Vec<_>>(),
            vec!["other", "some-plugin:deploy"]
        );
    }
}

/// File tools use the same live registry as Skill and slash invocations. Removing
/// a plugin removes its asset roots on the next call, without granting writes.
pub(super) struct RegisteredSkillReadRoots(pub Arc<RwLock<CommandRegistry>>);

#[async_trait::async_trait]
impl tool_api::builtin_context::SkillReadRoots for RegisteredSkillReadRoots {
    async fn roots(&self) -> Vec<std::path::PathBuf> {
        self.0
            .read()
            .await
            .list_all()
            .into_iter()
            .filter_map(|command| command.skill_root.clone())
            .collect()
    }
}
