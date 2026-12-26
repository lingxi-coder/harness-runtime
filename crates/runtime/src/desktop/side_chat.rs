//! Lightweight Desktop composition from already-resolved host inputs.
use crate::side_chat::{SideChatFactory, SideChatSession};
use async_trait::async_trait;
use client::adapter::{
    AdapterOutputStream, AdapterPermissionGate, AskUserQuestionBroker, ClientEventSink,
    PermissionRequestSink,
};
use command_api::{CommandRegistry, RegistrySlashDispatcher};
use lingxi_core::host::{OrchestratorHandle, PermissionGate};
use orchestrator::{ConversationOrchestrator, ProviderApiAdapter, SideChatParentSnapshot};
use std::sync::Arc;
use tokio::sync::RwLock;
use tool_api::{BuiltinToolContext, ToolRegistry};

pub(super) struct DesktopSideChatFactory {
    pub api: Arc<llm_runtime::ApiService>,
    pub context: BuiltinToolContext,
    pub commands: Arc<RwLock<CommandRegistry>>,
    pub settings: super::NativeSkillListingSettingsLoader,
    pub bot_catalog: bool,
    pub nested_root: Option<std::path::PathBuf>,
    pub sandbox: Arc<std::sync::atomic::AtomicBool>,
    pub availability: std::collections::BTreeMap<String, bool>,
    /// Same per-request window as the main session's gate: the same client
    /// answers this side chat's prompts.
    pub permission_timeout: std::time::Duration,
}
#[async_trait]
impl SideChatFactory for DesktopSideChatFactory {
    async fn build(
        &self,
        snapshot: SideChatParentSnapshot,
        sink: Arc<dyn ClientEventSink>,
        permission_sink: Arc<dyn PermissionRequestSink>,
    ) -> Result<SideChatSession, String> {
        let id = lingxi_core::types::SessionId::new();
        let ready_models = crate::side_chat::composition::ready_model_refs(
            &self.api,
            &self.availability,
            &snapshot,
        );
        let api = Arc::new(self.api.fork_independent());
        let request_session_id = id.to_string();
        api.set_request_session_id_source(Arc::new(move || {
            let id = request_session_id.clone();
            Box::pin(async move { Some(id) })
        }));
        let adapter =
            Arc::new(ProviderApiAdapter::new(api.clone()).with_route_refusal_api_text_facts(true));
        let permission_gate = Arc::new(
            AdapterPermissionGate::new(permission_sink)
                .with_timeout(self.permission_timeout)
                .with_event_sink(sink.clone()),
        );
        permission_gate.set_session_id(Some(id.to_string()));
        let mut ctx = self.context.clone();
        ctx.side_chat = true;
        ctx.bus = Arc::new(telemetry::AnalyticsBus::disabled());
        let cleanup_failed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        ctx.side_chat_cleanup_failed = Some(cleanup_failed.clone());
        ctx.session_id = Some(id);
        ctx.default_model = snapshot.config.model.clone();
        ctx.session_cwd =
            tool_api::SessionCwd::new(snapshot.cwd.clone(), self.context.trusted_dirs());
        ctx.read_file_state = tool_api::read_file_state::new_read_file_state_map();
        // Witnesses for registered conditional skills are independent of nested discovery.
        if snapshot.restored {
            if let Some(root) = &self.nested_root {
                let mut valid = Vec::new();
                if let Ok(real_root) = tokio::fs::canonicalize(root).await {
                    for path in snapshot.skill_paths.iter().take(512) {
                        let Ok(relative) = path.strip_prefix(root) else {
                            continue;
                        };
                        if relative
                            .components()
                            .all(|p| matches!(p, std::path::Component::Normal(_)))
                            && tokio::fs::canonicalize(path)
                                .await
                                .is_ok_and(|real| real == real_root.join(relative))
                        {
                            valid.push(path.clone());
                        }
                    }
                }
                ctx.read_file_state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .restore_skill_paths(valid);
            }
        }
        ctx.worktree_session = Arc::new(std::sync::Mutex::new(None));
        ctx.fs = Arc::new(super::platform::DesktopFileSystem::new(
            snapshot.cwd.clone(),
        ));
        ctx.process = Arc::new(super::platform::DesktopProcess::new());
        ctx.permission_mode = crate::side_chat::composition::initial_permission_mode(
            &snapshot,
            &self.context.permission_policy,
        )?;
        ctx.sandbox_enabled_override =
            self.context.sandbox_enabled_override.as_ref().map(|value| {
                Arc::new(std::sync::atomic::AtomicBool::new(
                    value.load(std::sync::atomic::Ordering::Acquire),
                ))
            });
        let mut policy = self
            .context
            .permission_policy
            .fork_independent(ctx.permission_mode);
        if let Some(sandbox) = &mut policy.sandbox_runtime {
            sandbox.detach_toggle(ctx.sandbox_available && ctx.effective_sandbox_runtime().enabled);
        }
        ctx.permission_policy = Arc::new(policy);
        let policy_gate = Arc::new(permission::PolicyPermissionGate::new(
            ctx.permission_policy.clone(),
            permission_gate.clone(),
        ));
        let perms: Arc<dyn PermissionGate> = policy_gate.clone();
        ctx.permission_gate = Some(perms.clone());
        ctx.sandbox_runner = super::new_live_sandbox_runner_with_permission_gate(perms.clone());
        ctx.subagent_spawner = None;
        ctx.task_registry = None;
        ctx.mailbox_router = None;
        ctx.budget_enforcer = None;
        ctx.coordinator_mode = None;
        ctx.bash_edit_diff = None;
        ctx.mcp_registry = None;
        ctx.lsp_registry = None;
        ctx.task_lifecycle_hooks = None;
        ctx.camera = None;
        ctx.audio = None;
        ctx.media = None;
        ctx.media_agent_handoff = None;
        ctx.share = None;
        ctx.notifications = None;
        ctx.clipboard = None;
        ctx.location = None;
        ctx.device_status = None;
        ctx.haptics = None;
        ctx.deep_link = None;
        ctx.calendar = None;
        ctx.contacts = None;
        ctx.computer_control = None;
        ctx.hosted_search = Some(adapter.clone());
        ctx.mcp_token_counter = None;
        let commands = Arc::new(RwLock::new(CommandRegistry::new()));
        // Reuse the dispatcher's snapshot seam for the listing and the Skill
        // tool as well. Never hold a parent session alive through a child.
        let refresh: command_api::CommandSnapshotProvider = {
            let parent = Arc::downgrade(&self.commands);
            let discovery = Arc::new(tokio::sync::Mutex::new(
                super::prompt_directories::NestedDiscovery::default(),
            ));
            let cwd = self.nested_root.clone();
            let files = ctx.read_file_state.clone();
            let sandbox = self.sandbox.clone();
            let child = Arc::downgrade(&commands);
            Arc::new(move || {
                let parent = parent.upgrade();
                let discovery = discovery.clone();
                let cwd = cwd.clone();
                let files = files.clone();
                let sandbox = sandbox.clone();
                let child = child.upgrade();
                Box::pin(async move {
                    if let Some(child) = child {
                        if let Some(parent) = parent {
                            let mut state = discovery.lock().await;
                            let revision = parent.read().await.snapshot_revision();
                            let inherited =
                                child.read().await.mirrors_parent(&*parent.read().await);
                            let start = if inherited { state.published } else { 0 };
                            let changed = if let Some(root) = &cwd {
                                state
                                    .update(
                                        root,
                                        &files,
                                        sandbox.load(std::sync::atomic::Ordering::Acquire),
                                        revision,
                                    )
                                    .await
                            } else {
                                false
                            };
                            if !changed && inherited {
                                return;
                            }
                            let dirs = state.roots[start..]
                                .iter()
                                .map(|p| p.join(branding::DOT_DIR).join("skills"))
                                .collect::<Vec<_>>();
                            let added =
                                command_api::markdown_loader::load_additional_skill_markdown_files(
                                    &dirs,
                                )
                                .await;
                            let extra = if inherited {
                                let mut rows = state.side_files.clone();
                                rows.extend(added);
                                command_api::markdown_loader::deduplicate_skill_files_by_inode(rows)
                            } else {
                                added
                            };
                            let mut target = child.write().await;
                            let source = parent.read().await;
                            state.side_files = extra.clone();
                            target.refresh_side_chat_with_skills(
                                &*source,
                                cwd.as_deref().unwrap_or(std::path::Path::new("")),
                                extra,
                            );
                            state.published = state.roots.len();
                        } else {
                            *child.write().await = CommandRegistry::new();
                        }
                    }
                })
            })
        };
        refresh().await;
        let skill_loader = Arc::new(
            super::skill_loader::CommandRegistrySkillLoader::with_session_id(
                commands.clone(),
                id.to_string(),
            )
            .with_command_snapshot_provider(refresh.clone()),
        );
        let question_broker = Arc::new(AskUserQuestionBroker::new(sink.clone()));
        let (question_tx, question_rx) = tokio::sync::mpsc::channel(8);
        let broker = question_broker.clone();
        tokio::spawn(async move {
            broker.run(question_rx).await;
        });
        let timeout = tool_ui::ask_user_question::AskUserQuestionTimeout::parse_or_default(
            ctx.ask_user_question_timeout.as_deref(),
        );
        let resolver = Arc::new(tool_ui::ask_user_question::TuiBridgeResolver::new(
            timeout,
            question_tx,
        ));
        let mut tools = ToolRegistry::new();
        let live_cwd = Arc::new(std::sync::Mutex::new(snapshot.cwd.clone()));
        let _ = policy_gate.shell_cwd_handle().set(live_cwd.clone());
        tool_file::register_all_with_live_cwd(&mut tools, ctx.clone(), Some(live_cwd.clone()));
        tool_shell::register_all_with_cwd_firer(
            &mut tools,
            ctx.clone(),
            None,
            Some(live_cwd.clone()),
        );
        tool_web::register_all(&mut tools, ctx.clone(), None);
        tools.register_builtin(Arc::new(
            tool_ui::ask_user_question::AskUserQuestionTool::with_resolver(ctx.clone(), resolver),
        ));
        tools.register_builtin(Arc::new(tool_skill::skill::SkillTool::with_loader(
            ctx.clone(),
            skill_loader.clone(),
        )));
        tools.set_session_tool_allowlist(
            &[
                "Read",
                "Edit",
                "Write",
                "Glob",
                "Grep",
                "NotebookEdit",
                "WebSearch",
                "WebFetch",
                "AskUserQuestion",
                "Skill",
                "Bash",
            ]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>(),
        );
        let hooks = Arc::new(
            hooks::HookExecutorImpl::new(
                Arc::new(RwLock::new(hooks::HookRegistry::new())),
                ctx.http.clone(),
                Arc::new(platform_posix::PosixRuntime::new()),
            )
            .with_policy_disable_all_hooks(true),
        );
        let output = Arc::new(AdapterOutputStream::new(sink));
        let (compactor, cache_safe_slot) =
            crate::side_chat::composition::compaction(api.clone(), &snapshot.config.model);
        // Use Desktop's listing policy with this child's command restrictions
        // and its own conditional file activation history.
        let cwd = ctx.session_cwd.clone();
        let skill_listing = super::registry_skill_listing_provider_with_sources(
            commands.clone(),
            ctx.read_file_state.clone(),
            Arc::new(|| Ok(false)),
            self.settings.clone(),
            Arc::new(move || cwd.cwd()),
            None,
            Some(refresh.clone()),
        );
        let candidates = self.bot_catalog.then(|| {
            Arc::new(super::skill_catalog::SessionCandidates::new(
                skill_listing.clone(),
                &commands,
            ))
        });
        let skill_listing: Arc<dyn orchestrator::prompt::skill_listing::SkillListingProvider> =
            match &candidates {
                Some(live) => live.clone(),
                None => skill_listing,
            };
        let builder = ConversationOrchestrator::new_side_chat(
            snapshot.config.clone(),
            adapter.clone(),
            adapter,
            Arc::new(tools),
            hooks,
            perms,
            output,
            Arc::new(
                orchestrator::test_support::StaticMemoryProvider::with_files(
                    snapshot.memory_files.clone(),
                ),
            ),
            snapshot.cwd.clone(),
        )
        .with_side_chat_model_refs(ready_models)
        .with_session_id(id)
        .with_session_cwd(ctx.session_cwd.clone())
        .with_current_cwd(live_cwd)
        .with_read_state_map(ctx.read_file_state.clone())
        .with_compaction(compactor)
        .with_cache_safe_slot(cache_safe_slot)
        .with_skill_listing(skill_listing.clone());
        if self.bot_catalog {
            skill_loader.bind_listing(&skill_listing);
        }
        let builder = if let Some(source) = candidates {
            builder.with_skill_discovery_prefetch(Arc::new(skill::SkillDiscoveryPrefetch::new(
                source,
                Arc::new(platform_posix::PosixRuntime::new()),
            )))
        } else {
            builder
        };
        let orch = ConversationOrchestrator::into_shared(builder);
        crate::side_chat::composition::bind_permission_classifier(
            &policy_gate,
            self.context.permission_gate.as_deref(),
            &orch,
            api,
        );
        orch.seed_side_chat(&snapshot).await?;
        {
            let mut commands = commands.write().await;
            commands.register_builtin_handler(Arc::new(command_api::builtins::HelpHandler::new()));
            commands.register_builtin_handler(Arc::new(
                command_api::builtins::CompactHandler::new(
                    orch.clone() as Arc<dyn OrchestratorHandle>
                ),
            ));
            commands.register_builtin_handler(Arc::new(command_api::builtins::ModelHandler::new(
                orch.clone() as Arc<dyn OrchestratorHandle>,
            )));
        }
        let dispatcher = Arc::new(
            RegistrySlashDispatcher::new(commands)
                .with_expansion_session(id.to_string())
                .with_command_snapshot_provider(refresh)
                .with_shell_expansion(tool_skill::prompt_shell::build_prompt_shell_provider(&ctx)),
        );
        Ok(SideChatSession {
            orchestrator: orch,
            dispatcher,
            permission_gate,
            question_broker,
            cleanup_failed,
        })
    }
}
