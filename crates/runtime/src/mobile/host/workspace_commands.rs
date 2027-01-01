use std::path::{Path, PathBuf};

use client::protocol::events::ClientEvent;
use client::protocol::listings::{SessionRowDto, SkillDto, WorkspaceStateDto};
use lingxi_core::host::OrchestratorHandle;

use super::{ClientError, MobileEngineHandle};

#[derive(Debug, Clone, Copy)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
pub enum MobileSessionDiscoveryScope {
    Current,
    Repository,
    All,
}

pub(super) struct MobileWorkspaceCatalog {
    pub registry: std::sync::Arc<tokio::sync::RwLock<command_api::CommandRegistry>>,
    pub agents: std::sync::Arc<tokio::sync::RwLock<Vec<agent::AgentDefinition>>>,
    pub config_home: PathBuf,
    pub home: PathBuf,
    pub device_skill_tools: Vec<String>,
    pub media_tools: std::sync::Arc<tool_api::ToolRegistry>,
}

impl MobileWorkspaceCatalog {
    pub async fn reload(&self, cwd: &Path, roots: &[PathBuf]) -> Result<(), String> {
        let staged =
            std::sync::Arc::new(tokio::sync::RwLock::new(self.registry.read().await.clone()));
        let handler = super::mobile_reload_skills_handler(
            staged.clone(),
            cwd.to_path_buf(),
            self.config_home.clone(),
            self.home.clone(),
            self.device_skill_tools.clone(),
            self.media_tools.clone(),
            roots.to_vec(),
        );
        // The cloned registry still contains the live handler for the old roots.
        // Dispatch would redirect to that handler instead of updating this snapshot.
        if let command_api::CommandResult::Failed { source } = handler.reload_configured().await {
            return Err(source.to_string());
        }
        let directories = agent::catalog::agent_dir_precedence(
            self.config_home.join("agents"),
            cwd,
            &self.home,
            permission::set_cwd::project_root_of(cwd).as_deref(),
            roots,
        );
        let loaded_agents = agent::load_agents_from_dirs(&directories).await;
        let mut replacement = staged.read().await.clone();
        replacement.register_builtin_handler(std::sync::Arc::new(
            super::mobile_reload_skills_handler(
                self.registry.clone(),
                cwd.to_path_buf(),
                self.config_home.clone(),
                self.home.clone(),
                self.device_skill_tools.clone(),
                self.media_tools.clone(),
                roots.to_vec(),
            ),
        ));
        replacement.register_builtin_handler(std::sync::Arc::new(
            command_api::builtins::SkillsHandler::with_all_roots(
                cwd.to_path_buf(),
                self.config_home.clone(),
                None,
                roots
                    .iter()
                    .map(|root| root.join(branding::DOT_DIR).join("skills"))
                    .collect(),
            ),
        ));
        let mut registry = self.registry.write().await;
        let mut agents = self.agents.write().await;
        agents.retain(|definition| {
            matches!(
                definition.source,
                agent::AgentSource::BuiltIn | agent::AgentSource::Plugin
            )
        });
        agent::catalog::merge_agents_later_wins(&mut agents, loaded_agents);
        *registry = replacement;
        Ok(())
    }
}

impl MobileEngineHandle {
    pub(super) async fn capture_workspace_session_source(
        &self,
        session_id: &str,
        transcript_path: &str,
    ) -> Result<super::restoration::InitialMobileSession, ClientError> {
        let mut config = self.current_mobile_config()?;
        config.initial_session_id = Some(session_id.to_string());
        config.initial_session_transcript_path = Some(PathBuf::from(transcript_path));
        config.session_mode = self.inner.orchestrator.conversation_mode().await.mode;
        super::restoration::capture_initial_mobile_session(&config, &self.firer_platform)
            .await
            .map_err(|error| ClientError::Rejected {
                message: error.to_string(),
            })?
            .ok_or_else(|| ClientError::Rejected {
                message: "selected session source is missing".into(),
            })
    }

    pub(super) fn current_mobile_config(&self) -> Result<super::MobileConfig, ClientError> {
        let mut cfg = self.firer_cfg.clone();
        let logical = PathBuf::from(self.session_cwd());
        cfg.cwd = self
            .fs
            .translate_model_path(&logical.to_string_lossy(), false)
            .map_err(|error| ClientError::Rejected {
                message: error.to_string(),
            })?
            .map(PathBuf::from)
            .unwrap_or_else(|| logical.clone());
        cfg.logical_cwd = Some(logical);
        Ok(cfg)
    }

    pub(super) fn current_settings(
        &self,
    ) -> Option<::configuration_admin::settings_bridge::SettingsContext> {
        let initial = self.settings.as_ref()?;
        Some(::configuration_admin::settings_bridge::SettingsContext {
            plugin_archive_session: initial.plugin_archive_session.clone(),
            fusion_layers: initial.fusion_layers.clone(),
            paths: ::configuration_admin::settings_bridge::SettingsPaths {
                lingxi_home: self.lingxi_home.clone(),
                project_dir: self.current_mobile_config().ok()?.cwd,
            },
            active: initial.active.clone(),
            managed: initial.managed.clone(),
            managed_diagnostics: initial.managed_diagnostics.clone(),
        })
    }

    pub(super) fn workspace_state_snapshot(&self) -> WorkspaceStateDto {
        let path = self.inner.session_writer.active_path();
        let transcript_path = self
            .logical_path_for_host(&path)
            .unwrap_or_else(|| path.to_string_lossy().into_owned());
        WorkspaceStateDto {
            session_id: self.active_session_id(),
            cwd: self.session_cwd(),
            project_root: self
                .inner
                .session_cwd
                .project_root()
                .to_string_lossy()
                .into_owned(),
            additional_directories: self
                .inner
                .session_cwd
                .explicit_trusted_dirs()
                .iter()
                .filter_map(|path| path.to_str())
                .filter(|path| {
                    self.inner.mobile_linux.is_none()
                        || path.starts_with(mobile_linux_api::guest_paths::HOME)
                })
                .map(str::to_string)
                .collect(),
            transcript_path,
        }
    }

    fn check_workspace_owner(&self, expected_session_id: &str) -> Result<(), ClientError> {
        if expected_session_id != self.active_session_id() {
            return Err(ClientError::Rejected {
                message:
                    "the session changed while choosing a directory; reopen the directory picker"
                        .into(),
            });
        }
        Ok(())
    }
    /// The orchestrator's discovery root is its boot directory. The composer
    /// follows the current session after /cd and must send paths the guest can read.
    pub(super) fn workspace_skill_listing(&self) -> Vec<SkillDto> {
        let Ok(config) = self.current_mobile_config() else {
            return Vec::new();
        };
        let managed = lingxi_core::host::live_sessions::managed_settings_dir();
        skill::load_file_skill_sections_with_roots(
            &config.cwd,
            &config.lingxi_home,
            Some(&managed),
            &[],
        )
        .into_iter()
        .flat_map(|section| section.rows)
        .filter_map(|row| {
            let source_dir = if self.inner.mobile_linux.is_some() {
                self.logical_path_for_host(&row.source_dir)?
            } else {
                row.source_dir.to_string_lossy().into_owned()
            };
            Some(SkillDto {
                name: row.name,
                source_dir,
            })
        })
        .collect()
    }

    pub(super) fn logical_path_for_host(&self, host: &Path) -> Option<String> {
        let runtime = self.inner.mobile_linux.as_ref()?;
        let mut mounts = runtime.current_mounts();
        for mount in &mut mounts {
            mount.host_path = PathBuf::from(super::canonical_cwd_string(&mount.host_path));
        }
        mobile_linux_api::map_host_path_to_guest(
            Path::new(&super::canonical_cwd_string(host)),
            &mounts,
        )
    }

    pub(super) fn workspace_target(&self, input: &str) -> Result<(PathBuf, PathBuf), ClientError> {
        let cwd = self.inner.session_cwd.cwd();
        let guest_home = self
            .inner
            .mobile_linux
            .as_ref()
            .map(|_| Path::new(mobile_linux_api::guest_paths::HOME));
        let requested = command_api::workspace_directory::resolve_path(input, &cwd, guest_home);
        let host = self
            .fs
            .translate_model_path(&requested.to_string_lossy(), false)
            .map_err(|error| ClientError::Rejected {
                message: error.to_string(),
            })?
            .map(PathBuf::from)
            .unwrap_or_else(|| requested.clone());
        let host = host.canonicalize().map_err(|error| ClientError::Rejected {
            message: format!(
                "Couldn't find a directory at {}: {error}",
                requested.display()
            ),
        })?;
        if !host.is_dir() {
            return Err(ClientError::Rejected {
                message: format!("{} is not a directory", requested.display()),
            });
        }
        let logical = if self.inner.mobile_linux.is_some() {
            let logical = self
                .logical_path_for_host(&host)
                .map(PathBuf::from)
                .ok_or_else(|| ClientError::Rejected {
                    message: "directory is outside the Linux user's mounted storage".into(),
                })?;
            if !logical.starts_with(mobile_linux_api::guest_paths::HOME) {
                return Err(ClientError::Rejected {
                    message: "workspace must remain inside the Linux user's home".into(),
                });
            }
            logical
        } else {
            host.clone()
        };
        // Resolve aliases first. A session can work in subdirectories without
        // changing which Bot owns its registry.
        if self
            .firer_cfg
            .session_mcp_workspace
            .as_deref()
            .is_some_and(|root| !super::private_mcp::contains_workspace_path(root, &logical))
        {
            return Err(ClientError::Rejected {
                message: "Open another workspace in a separate session outside this Bot.".into(),
            });
        }
        Ok((logical, host))
    }

    /// A new Bot transcript must be anchored at the original project root,
    /// even when the previous session was working in a subdirectory.
    pub(super) fn new_session_workspace(
        &self,
        input: Option<&str>,
    ) -> Result<Option<PathBuf>, ClientError> {
        let requested = input
            .filter(|path| !path.is_empty())
            .map(|path| self.workspace_target(path).map(|(logical, _)| logical))
            .transpose()?;
        let Some(root) = self.firer_cfg.session_mcp_workspace.as_deref() else {
            return Ok(requested);
        };
        if requested.as_deref().is_some_and(|cwd| cwd != root) {
            return Err(ClientError::Rejected {
                message: "New Bot sessions must start in the Bot workspace root.".into(),
            });
        }
        if self.inner.session_cwd.cwd() == root {
            return Ok(None);
        }
        let (logical, _) = self.workspace_target(&root.to_string_lossy())?;
        Ok(Some(logical))
    }

    pub(super) async fn change_workspace_inner(&self, input: &str) -> Result<(), ClientError> {
        if self.active_cancel.lock().await.is_some() || !self.message_queue.is_empty().await {
            return Err(ClientError::Rejected {
                message: "working directory can only change while the session is idle".into(),
            });
        }
        self.change_owned_workspace(input).await
    }

    /// The caller has reserved the session transition (idle navigation or
    /// the local slash command that just created a fresh session).
    pub(super) async fn change_owned_workspace(&self, input: &str) -> Result<(), ClientError> {
        let (logical, host) = self.workspace_target(input)?;
        let (rules, roots) = self
            .inner
            .permission_policy_gate
            .directory_permission_snapshot();
        if let Some(roots) = roots {
            let requested = command_api::workspace_directory::resolve_path(
                input,
                &self.inner.session_cwd.cwd(),
                self.inner
                    .mobile_linux
                    .as_ref()
                    .map(|_| Path::new(mobile_linux_api::guest_paths::HOME)),
            );
            let check = command_api::workspace_directory::check_cd_permission_with_paths(
                &[requested, logical.clone(), host.clone()],
                &[logical.clone(), host.clone()],
                &rules,
                &roots,
            );
            if check != command_api::cd_permissions::CdCheck::Allowed {
                return Err(ClientError::Rejected {
                    message: command_api::cd_permissions::format_cd_rejection(
                        &logical.to_string_lossy(),
                        &check,
                        false,
                    ),
                });
            }
        }
        // A native picker can move a never-persisted draft before its first
        // user turn. Anchor it at the Bot root before recording the move.
        // Resets to the root have already changed the active writer UUID.
        if self
            .firer_cfg
            .session_mcp_workspace
            .as_deref()
            .is_some_and(|root| logical != root && self.inner.session_cwd.cwd() == root)
        {
            self.ensure_mobile_session_anchor().await?;
        }
        let mut trusted = self.inner.session_cwd.trusted_dirs();
        for path in [logical.clone(), host] {
            if !trusted.contains(&path) {
                trusted.push(path);
            }
        }
        self.inner
            .orchestrator
            .change_working_directory(logical, trusted)
            .await
            .map_err(|error| ClientError::Rejected {
                message: error.to_string(),
            })?;
        let owner = self.inner.orchestrator.current_session_id().await;
        self.inner.session_accounts.restore(
            &self.lingxi_home,
            owner.as_uuid(),
            &self.inner.session_cwd.project_root(),
        );
        // The transcript/cwd transaction is committed. Publish that identity
        // even if reloading an optional project service subsequently fails.
        self.emit_workspace_state().await;
        if let Some(scheduler) = &self.session_cron {
            scheduler
                .set_tasks_file(cron::tasks_file::session_scheduled_tasks_path(
                    std::path::Path::new(&self.session_cwd()),
                ))
                .await
                .map_err(|error| ClientError::Internal {
                    message: error.to_string(),
                })?;
        }
        self.reload_workspace_catalog(None).await?;
        self.reload_configured_mcp().await;
        Ok(())
    }

    pub(super) async fn add_workspace_inner(&self, input: &str) -> Result<(), ClientError> {
        if self.active_cancel.lock().await.is_some() || !self.message_queue.is_empty().await {
            return Err(ClientError::Rejected {
                message: "working directories can only change while the session is idle".into(),
            });
        }
        let (logical, host) = self.workspace_target(input)?;
        let source = self.inner.session_writer.active_path();
        if let Some(bucket) = source.parent() {
            session::jsonl::record_session_alias(&self.lingxi_home, bucket, &logical)
                .await
                .map_err(|error| ClientError::Internal {
                    message: format!("persist directory association: {error}"),
                })?;
        }
        self.reload_workspace_catalog(Some(host.clone())).await?;
        self.inner.session_cwd.add_trusted_dir(logical.clone());
        self.inner.session_cwd.add_trusted_dir(host.clone());
        let update = serde_json::json!({"type":"addDirectories", "directories":[logical.to_string_lossy(), host.to_string_lossy()], "destination":"session"});
        if let Ok(update) =
            lingxi_core::types::utf16_json::Utf16JsonProjection::from_serde_value(&update)
        {
            self.inner
                .permission_policy_gate
                .apply_permission_update(&update);
        }
        self.inner.mcp_registry.add_root(logical.clone());
        self.inner
            .mcp_registry
            .notify_roots_list_changed_all()
            .await;
        self.inner
            .orchestrator
            .fire_directory_added(&logical.to_string_lossy(), "slash_command")
            .await;
        self.emit_workspace_state().await;
        Ok(())
    }

    pub(super) async fn reload_workspace_catalog(
        &self,
        additional: Option<PathBuf>,
    ) -> Result<(), ClientError> {
        let mut roots = self
            .inner
            .session_cwd
            .explicit_trusted_dirs()
            .iter()
            .filter_map(|path| {
                self.fs
                    .translate_model_path(&path.to_string_lossy(), false)
                    .ok()
                    .flatten()
                    .map(PathBuf::from)
                    .or_else(|| Some(path.clone()))
            })
            .collect::<Vec<_>>();
        if let Some(path) = additional {
            roots.push(path);
        }
        roots.sort();
        roots.dedup();
        self.inner
            .workspace_catalog
            .reload(&self.current_mobile_config()?.cwd, &roots)
            .await
            .map_err(|message| ClientError::Internal { message })?;
        self.inner.dispatcher.refresh_command_snapshot().await;
        Ok(())
    }

    async fn inbox_activity_path(&self, session_id: &str) -> Result<PathBuf, ClientError> {
        let id = uuid::Uuid::parse_str(session_id).map_err(|_| ClientError::Rejected {
            message: "Invalid session identity".into(),
        })?;
        session::jsonl::resolve_session_path_in_scope(
            &self.lingxi_home,
            &self.session_cwd(),
            session::jsonl::SessionDiscoveryScope::All,
            id,
        )
        .await
        .map_err(|e| ClientError::Rejected {
            message: e.to_string(),
        })
    }

    pub(super) async fn workspace_sessions_inner(
        &self,
        scope: MobileSessionDiscoveryScope,
        limit: u32,
        mode: Option<session::jsonl::SessionMode>,
    ) -> Result<Vec<SessionRowDto>, ClientError> {
        let scope = match scope {
            MobileSessionDiscoveryScope::Current => session::jsonl::SessionDiscoveryScope::Current,
            MobileSessionDiscoveryScope::Repository => {
                session::jsonl::SessionDiscoveryScope::Repository
            }
            MobileSessionDiscoveryScope::All => session::jsonl::SessionDiscoveryScope::All,
        };
        let rows = if let Some(runtime) = &self.inner.mobile_linux {
            let mut roots = Vec::new();
            if scope == session::jsonl::SessionDiscoveryScope::Repository
                && self
                    .current_mobile_config()?
                    .cwd
                    .ancestors()
                    .any(|directory| directory.join(".git").exists())
            {
                if let Ok(output) = runtime
                    .run(mobile_linux_api::LinuxCommandRequest {
                        command: "git".into(),
                        args: vec!["worktree".into(), "list".into(), "--porcelain".into()],
                        cwd: Some(self.session_cwd()),
                        env: Default::default(),
                        stdin: None,
                        timeout_ms: Some(2000),
                        network: mobile_linux_api::NetworkPolicy::Allowed,
                        resource_limits: Default::default(),
                        mounts: Vec::new(),
                    })
                    .await
                {
                    if output.exit_code == 0 && !output.timed_out && !output.cancelled {
                        roots = output
                            .stdout
                            .lines()
                            .filter_map(|line| line.strip_prefix("worktree "))
                            .filter_map(|path| {
                                self.workspace_target(path)
                                    .ok()
                                    .map(|(logical, _)| logical.to_string_lossy().into_owned())
                            })
                            .collect();
                    }
                }
            }
            session::jsonl::list_recent_sessions_in_scope_with_worktrees_and_mode(
                &self.lingxi_home,
                &self.session_cwd(),
                scope,
                limit as usize,
                self.host_fs.clone(),
                &roots,
                mode,
            )
            .await
            .map(|catalog| catalog.sessions)
        } else {
            session::jsonl::list_recent_sessions_in_scope_with_mode(
                &self.lingxi_home,
                &self.session_cwd(),
                scope,
                limit as usize,
                self.host_fs.clone(),
                mode,
            )
            .await
            .map(|catalog| catalog.sessions)
        };
        let rows = match rows {
            Ok(rows) => rows,
            Err(session::jsonl::LoaderError::EmptyDirectory) => Vec::new(),
            Err(error) => {
                return Err(ClientError::Internal {
                    message: format!("session catalog: {error}"),
                });
            }
        };
        Ok(rows
            .iter()
            .map(|row| {
                let mut lowered = client::adapter::lowering::lower_session_metadata(row);
                lowered.path = self
                    .logical_path_for_host(&row.path)
                    .unwrap_or(lowered.path);
                lowered
            })
            .collect())
    }

    pub(super) async fn emit_workspace_state(&self) {
        self.event_sink
            .emit(ClientEvent::WorkspaceChanged {
                state: self.workspace_state_snapshot(),
            })
            .await;
    }
}

#[cfg_attr(feature = "uniffi", uniffi::export(async_runtime = "tokio"))]
impl MobileEngineHandle {
    /// Read one complete directory/session generation, after any active
    /// identity transition has published its writer and cwd together.
    pub async fn workspace_state(&self) -> WorkspaceStateDto {
        let _transition = self.loop_transition.lock().await;
        self.workspace_state_snapshot()
    }

    pub async fn change_workspace(
        &self,
        path: String,
        expected_session_id: String,
    ) -> Result<(), ClientError> {
        if self.firer_cfg.scheduler_controller {
            return Err(ClientError::Rejected {
                message: "scheduler controller does not own a conversation".into(),
            });
        }
        let _transition = self.loop_transition.lock().await;
        self.check_workspace_owner(&expected_session_id)?;
        self.change_workspace_inner(&path).await
    }

    pub async fn add_workspace_directory(
        &self,
        path: String,
        expected_session_id: String,
    ) -> Result<(), ClientError> {
        if self.firer_cfg.scheduler_controller {
            return Err(ClientError::Rejected {
                message: "scheduler controller does not own a conversation".into(),
            });
        }
        let _transition = self.loop_transition.lock().await;
        self.check_workspace_owner(&expected_session_id)?;
        self.add_workspace_inner(&path).await
    }

    /// Resume the exact source selected in a Current/Repository/All catalog.
    pub async fn resume_workspace_session(
        &self,
        session_id: String,
        transcript_path: String,
    ) -> Result<(), ClientError> {
        if self.firer_cfg.scheduler_controller {
            return Err(ClientError::Rejected {
                message: "scheduler controller does not own a conversation".into(),
            });
        }
        let _transition = self.loop_transition.lock().await;
        let captured = self
            .capture_workspace_session_source(&session_id, &transcript_path)
            .await?;
        self.resume_session_impl(session_id, captured).await
    }

    /// Read at most 50 content-free semantic positions from this device's source.
    pub async fn assistant_activity_page(
        &self,
        session_id: String,
        after: u64,
    ) -> Result<String, ClientError> {
        let path = self.inbox_activity_path(&session_id).await?;
        tokio::task::spawn_blocking(move || {
            let page = session::jsonl::activity::page(&path, after).map_err(|e| {
                ClientError::Internal {
                    message: e.to_string(),
                }
            })?;
            serde_json::to_string(&page).map_err(|e| ClientError::Internal {
                message: e.to_string(),
            })
        })
        .await
        .map_err(|e| ClientError::Internal {
            message: e.to_string(),
        })?
    }

    /// Resolve a single result for an explicit preview, independent of the active session.
    pub async fn assistant_activity_preview(
        &self,
        session_id: String,
        through: u64,
    ) -> Result<String, ClientError> {
        use client::protocol::message::{MessageBlockDto, MessageDto};
        use client::protocol::text::ClientTextDto;
        let path = self.inbox_activity_path(&session_id).await?;
        tokio::task::spawn_blocking(move || {
            let rows = session::jsonl::activity::preview(&path, through).map_err(|e| {
                ClientError::Internal {
                    message: e.to_string(),
                }
            })?;
            #[derive(serde::Serialize)]
            struct Preview {
                available: bool,
                messages: Vec<MessageDto>,
            }
            let messages: Vec<_> = rows
                .into_iter()
                .map(|row| MessageDto {
                    transcript_uuid: Some(row.uuid),
                    role: "assistant".into(),
                    sent_at_ms: Some(row.at),
                    blocks: row
                        .blocks
                        .into_iter()
                        .map(|units| MessageBlockDto::Text {
                            text: ClientTextDto::from_code_units(units),
                        })
                        .collect(),
                    images: Vec::new(),
                    loop_wakeup: None,
                    visualization_context: None,
                    skill_name: None,
                })
                .collect();
            serde_json::to_string(&Preview {
                available: !messages.is_empty(),
                messages,
            })
            .map_err(|e| ClientError::Internal {
                message: e.to_string(),
            })
        })
        .await
        .map_err(|e| ClientError::Internal {
            message: e.to_string(),
        })?
    }

    pub async fn workspace_sessions(
        &self,
        scope: MobileSessionDiscoveryScope,
        limit: u32,
    ) -> Result<Vec<SessionRowDto>, ClientError> {
        let _transition = self.loop_transition.lock().await;
        self.workspace_sessions_inner(scope, limit, None).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mobile::test_support::{
        new_engine_with_streaming, test_config, CollectingPermissionSink, FakeListener,
        HostFakePlatform, MountTableRuntime,
    };
    use mobile_linux_api::MobileLinuxRuntime;
    use std::sync::Arc;

    fn cron_automation() -> String {
        serde_json::json!({
            "version": 2, "status": "active", "model": "test/provider",
            "reasoning": {"type": "automatic"}, "runMode": "new_session",
            "sessionMode": "code", "sessionScopeKey": "project.test",
            "notificationPolicy": "all"
        })
        .to_string()
    }

    fn fixture() -> (
        tempfile::TempDir,
        crate::mobile::MobileUserDirectories,
        super::super::MobileConfig,
        Arc<dyn lingxi_core::host::Platform>,
    ) {
        fixture_with_runtime(None)
    }

    fn fixture_with_runtime(
        runtime: Option<Arc<dyn MobileLinuxRuntime>>,
    ) -> (
        tempfile::TempDir,
        crate::mobile::MobileUserDirectories,
        super::super::MobileConfig,
        Arc<dyn lingxi_core::host::Platform>,
    ) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("runtime");
        let directories =
            crate::mobile::mobile_user_directories(root.display().to_string()).unwrap();
        directories.prepare().unwrap();
        let a = Path::new(&directories.projects).join("a");
        let b = Path::new(&directories.projects).join("b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let runtime = runtime.unwrap_or_else(|| {
            Arc::new(mobile_linux_android::AndroidProotRuntime::new(
                mobile_linux_android::AndroidProotRuntimeConfig {
                    managed_root: root,
                    brand_profile: mobile_linux_api::BrandRuntimeProfile::default(),
                    app_sandbox_root: temp.path().to_path_buf(),
                    abi: "arm64-v8a".into(),
                    rootfs_version: "test".into(),
                    archive_sha256: None,
                    native_library_dir: None,
                },
            ))
        });
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(runtime.configure_mounts(vec![mobile_linux_api::MountSpec {
            host_path: PathBuf::from(&directories.projects),
            guest_path: directories.projects_guest_path.clone(),
            read_only: false,
            purpose: mobile_linux_api::MountPurpose::Workspace,
        }]))
        .unwrap();
        drop(rt);
        let platform =
            Arc::new(HostFakePlatform::new(temp.path().to_path_buf()).with_mobile_linux(runtime))
                as Arc<dyn lingxi_core::host::Platform>;
        let mut cfg = test_config(&a);
        cfg.cwd = a;
        cfg.logical_cwd = Some(Path::new(&directories.projects_guest_path).join("a"));
        cfg.lingxi_home = PathBuf::from(&directories.config_home);
        (temp, directories, cfg, platform)
    }

    #[test]
    fn fork_session_receipt_uses_the_same_guest_namespace_as_resume() {
        fork_and_resume_at_reply(false);
    }

    #[test]
    fn private_mcp_fork_after_cd_keeps_bot_root_and_current_subdirectory() {
        fork_and_resume_at_reply(true);
    }

    fn fork_and_resume_at_reply(bot: bool) {
        let (_temp, directories, mut cfg, platform) = fixture();
        if bot {
            cfg.session_mcp_workspace = cfg.logical_cwd.clone();
            std::fs::create_dir_all(cfg.cwd.join("notes")).unwrap();
        }
        let handle = new_engine_with_streaming(
            cfg,
            platform,
            Arc::new(FakeListener::default()),
            Arc::new(CollectingPermissionSink::default()),
            None,
        )
        .unwrap();
        let initial = handle.workspace_state_snapshot();
        let id = initial.session_id;
        let source = handle.inner.session_writer.active_path();
        let user = uuid::Uuid::new_v4();
        let reply = uuid::Uuid::new_v4();
        let rows = [
            serde_json::json!({"type":"fixed-session-mode","sessionId":id,"sessionMode":"code","instructionEpoch":0}),
            serde_json::json!({"type":"user","uuid":user,"sessionId":id,"parentUuid":null,
                "cwd":initial.cwd,"timestamp":"2026-05-25T12:00:00.000Z","message":{"role":"user","content":"hello"}}),
            serde_json::json!({"type":"assistant","uuid":reply,"sessionId":id,"parentUuid":user,
                "cwd":initial.cwd,"timestamp":"2026-05-25T12:00:01.000Z","message":{"role":"assistant","content":"answer"}}),
        ];
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::write(
            source,
            rows.iter()
                .map(|row| format!("{row}\n"))
                .collect::<String>(),
        )
        .unwrap();
        handle.runtime().block_on(async {
            handle
                .resume_workspace_session(id.clone(), initial.transcript_path)
                .await
                .unwrap();
            if bot {
                handle
                    .change_workspace(format!("{}/notes", initial.cwd), id.clone())
                    .await
                    .unwrap();
            }
            let original = handle.workspace_state_snapshot();
            let source = handle.inner.session_writer.active_path();
            let before = std::fs::read(&source).unwrap();
            let path = handle
                .branch_at_reply(id, reply.to_string(), super::super::SessionModeDto::Code)
                .await
                .unwrap();
            assert_eq!(std::fs::read(&source).unwrap(), before);
            assert_eq!(handle.workspace_state_snapshot(), original);
            assert!(Path::new(&path).starts_with(&directories.guest_home));
            let child = Path::new(&path)
                .file_stem()
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned();
            handle
                .resume_workspace_session(child, path.clone())
                .await
                .unwrap();
            let resumed = handle.workspace_state_snapshot();
            assert_eq!(resumed.transcript_path, path);
            assert_eq!(resumed.project_root, original.project_root);
            assert_eq!(resumed.cwd, original.cwd);
        });
    }

    #[test]
    fn private_mcp_rejects_other_workspace_targets_before_mutating_the_session() {
        let (_temp, directories, mut cfg, platform) = fixture();
        cfg.session_mcp_workspace = cfg.logical_cwd.clone();
        std::fs::create_dir_all(Path::new(&directories.projects).join("a-sibling")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("../b", cfg.cwd.join("outside")).unwrap();
        let handle = new_engine_with_streaming(
            cfg,
            platform,
            Arc::new(FakeListener::default()),
            Arc::new(CollectingPermissionSink::default()),
            None,
        )
        .unwrap();
        let before = handle.workspace_state_snapshot();
        let other = format!("{}/b", directories.projects_guest_path);
        handle.runtime().block_on(async {
            assert!(handle.workspace_target(&before.cwd).is_ok());
            assert!(handle
                .workspace_target(&format!("{}-sibling", before.cwd))
                .is_err());
            assert!(handle.workspace_target("../b").is_err());
            #[cfg(unix)]
            assert!(handle.workspace_target("outside").is_err());
            assert!(handle
                .add_workspace_directory(other.clone(), before.session_id.clone())
                .await
                .is_err());
            assert!(handle
                .change_workspace(other.clone(), before.session_id.clone())
                .await
                .is_err());
            assert!(handle
                .submit(client::protocol::commands::ClientCommand::NewSession {
                    cwd: Some(other),
                    model: None,
                    mode: client::protocol::listings::SessionModeDto::Code,
                })
                .await
                .is_err());
            assert_eq!(handle.workspace_state_snapshot(), before);
        });
    }

    fn recorded_workspace_session(home: &Path, root: &str, cwd: &str) -> (String, PathBuf) {
        let id = uuid::Uuid::new_v4().to_string();
        let path = session::jsonl::session_path(home, root, &id);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let records = [
            serde_json::json!({"type":"fixed-session-mode","sessionId":id,"sessionMode":"code","instructionEpoch":0}),
            serde_json::json!({"type":"user","uuid":uuid::Uuid::new_v4(),"sessionId":id,"parentUuid":null,
                "cwd":root,"timestamp":"2026-05-25T12:00:00.000Z","message":{"role":"user","content":"hello"}}),
            serde_json::json!({"type":"relocated","sessionId":id,"relocatedCwd":cwd}),
        ];
        std::fs::write(
            &path,
            records
                .iter()
                .map(|row| format!("{row}\n"))
                .collect::<String>(),
        )
        .unwrap();
        (id, path)
    }

    #[test]
    fn private_mcp_requires_both_original_and_current_transcript_workspace() {
        let (_temp, directories, mut cfg, platform) = fixture();
        cfg.session_mcp_workspace = cfg.logical_cwd.clone();
        let handle = new_engine_with_streaming(
            cfg.clone(),
            platform.clone(),
            Arc::new(FakeListener::default()),
            Arc::new(CollectingPermissionSink::default()),
            None,
        )
        .unwrap();
        let before = handle.workspace_state_snapshot();
        let own = before.cwd.as_str();
        let other = format!("{}/b", directories.projects_guest_path);
        let other = other.as_str();
        std::fs::create_dir_all(cfg.cwd.join("sub")).unwrap();
        let sub = format!("{own}/sub");
        handle.runtime().block_on(async {
            for (root, cwd) in [
                (other, own),
                (own, other),
                (other, other),
                (sub.as_str(), own),
                (own, own),
                (own, sub.as_str()),
            ] {
                let (id, path) = recorded_workspace_session(&handle.lingxi_home, root, cwd);
                cfg.initial_session_id = Some(id.clone());
                cfg.initial_session_transcript_path = Some(path.clone());
                let captured =
                    super::super::restoration::capture_initial_mobile_session(&cfg, &platform)
                        .await;
                let resumed = handle
                    .resume_workspace_session(id.clone(), path.display().to_string())
                    .await;
                if root == own && cwd != other {
                    assert!(captured.unwrap().is_some());
                    resumed.unwrap();
                    assert_eq!(handle.active_session_id(), id);
                    assert_eq!(handle.session_cwd(), cwd);
                } else {
                    assert!(captured
                        .err()
                        .unwrap()
                        .to_string()
                        .contains("Bot workspace"));
                    assert!(resumed.unwrap_err().to_string().contains("Bot workspace"));
                    assert_eq!(handle.workspace_state_snapshot(), before);
                }
            }
        });
    }

    #[test]
    fn private_mcp_cold_resume_keeps_bot_root_when_the_session_changed_directories() {
        use client::protocol::commands::ClientCommand;
        use client::protocol::listings::SessionModeDto;
        let (_temp, _, mut cfg, platform) = fixture();
        let root = cfg.logical_cwd.as_ref().unwrap().display().to_string();
        cfg.session_mcp_workspace = cfg.logical_cwd.clone();
        std::fs::create_dir_all(cfg.cwd.join("sub")).unwrap();
        let sub = format!("{root}/sub");
        let (id, path) = recorded_workspace_session(&cfg.lingxi_home, &root, &sub);
        cfg.initial_session_id = Some(id);
        cfg.initial_session_transcript_path = Some(path);
        let handle = new_engine_with_streaming(
            cfg,
            platform,
            Arc::new(FakeListener::default()),
            Arc::new(CollectingPermissionSink::default()),
            None,
        )
        .unwrap();
        let before = handle.workspace_state_snapshot();
        assert_eq!(before.cwd, sub);
        assert_eq!(before.project_root, root);
        handle.runtime().block_on(async {
            let new_session = |cwd| ClientCommand::NewSession {
                cwd,
                model: None,
                mode: SessionModeDto::Code,
            };
            assert!(handle.submit(new_session(Some(sub))).await.is_err());
            assert_eq!(handle.workspace_state_snapshot(), before);
            handle.submit(new_session(None)).await.unwrap();
            let after = handle.workspace_state_snapshot();
            assert_ne!(before.session_id, after.session_id);
            assert_eq!(after.cwd, root);
            assert_eq!(after.project_root, root);
        });
    }

    #[test]
    fn private_mcp_empty_picker_move_and_slash_clear_preserve_bot_ownership() {
        use client::protocol::commands::ClientCommand;
        let (_temp, _, mut cfg, platform) = fixture();
        let root = cfg.logical_cwd.as_ref().unwrap().display().to_string();
        cfg.session_mcp_workspace = cfg.logical_cwd.clone();
        std::fs::create_dir_all(cfg.cwd.join("notes")).unwrap();
        let handle = new_engine_with_streaming(
            cfg,
            platform,
            Arc::new(FakeListener::default()),
            Arc::new(CollectingPermissionSink::default()),
            None,
        )
        .unwrap();
        let before = handle.workspace_state_snapshot();
        handle.runtime().block_on(async {
            let notes = format!("{root}/notes");
            handle
                .change_workspace(notes.clone(), before.session_id.clone())
                .await
                .unwrap();
            let moved = handle.workspace_state_snapshot();
            let draft = handle
                .capture_workspace_session_source(&moved.session_id, &moved.transcript_path)
                .await
                .unwrap();
            assert_eq!(draft.project_root, Path::new(&root));
            assert_eq!(draft.logical_cwd, Path::new(&notes));

            handle
                .submit(ClientCommand::RunSlashCommand {
                    raw: "/clear".into(),
                    images: vec![],
                    turn_id: Some(724),
                })
                .await
                .unwrap();
            let cleared = handle.workspace_state_snapshot();
            assert_ne!(cleared.session_id, before.session_id);
            assert_eq!(cleared.cwd, root);
            assert_eq!(cleared.project_root, root);
            let fresh = handle
                .capture_workspace_session_source(&cleared.session_id, &cleared.transcript_path)
                .await
                .unwrap();
            assert_eq!(fresh.project_root, Path::new(&root));
            assert_eq!(fresh.logical_cwd, Path::new(&root));
            handle
                .resume_workspace_session(moved.session_id, moved.transcript_path)
                .await
                .unwrap();
            assert_eq!(handle.workspace_state_snapshot().cwd, notes);
            handle.submit(ClientCommand::ClearSession).await.unwrap();
            let cleared = handle.workspace_state_snapshot();
            assert_eq!(cleared.cwd, root);
            let fresh = handle
                .capture_workspace_session_source(&cleared.session_id, &cleared.transcript_path)
                .await
                .unwrap();
            assert_eq!(fresh.project_root, Path::new(&root));
            assert_eq!(fresh.logical_cwd, Path::new(&root));
        });
    }

    #[test]
    fn private_mcp_metadata_edit_does_not_mount_another_workspace() {
        use client::protocol::listings::SessionModeDto;
        let (_temp, directories, mut cfg, platform) = fixture();
        cfg.session_mcp_workspace = cfg.logical_cwd.clone();
        let other = format!("{}/b", directories.projects_guest_path);
        let (id, path) = recorded_workspace_session(&cfg.lingxi_home, &other, &other);
        let selected = path.display().to_string();
        let handle = new_engine_with_streaming(
            cfg,
            platform,
            Arc::new(FakeListener::default()),
            Arc::new(CollectingPermissionSink::default()),
            None,
        )
        .unwrap();
        let before = handle.workspace_state_snapshot();
        handle.runtime().block_on(async {
            assert!(handle
                .capture_workspace_metadata(id.clone(), selected.clone(), SessionModeDto::Chat)
                .await
                .is_err());
            let receipt = handle
                .capture_workspace_metadata(id.clone(), selected.clone(), SessionModeDto::Code)
                .await
                .unwrap();
            handle
                .rename_workspace_session(receipt.clone(), "Renamed".into())
                .await
                .unwrap();
            handle
                .touch_workspace_session(receipt.clone())
                .await
                .unwrap();
            let renamed = std::fs::read_to_string(&path).unwrap();
            assert!(renamed.contains("Renamed"));
            assert!(handle.resume_workspace_session(id, selected).await.is_err());
            std::fs::rename(&path, path.with_extension("old")).unwrap();
            std::fs::write(&path, &renamed).unwrap();
            assert!(handle
                .rename_workspace_session(receipt, "Stale".into())
                .await
                .is_err());
            assert_eq!(std::fs::read_to_string(path).unwrap(), renamed);
            assert_eq!(handle.workspace_state_snapshot(), before);
        });
    }

    #[test]
    fn directory_move_and_cold_resume_share_guest_identity_and_exact_source() {
        let (_temp, directories, cfg, platform) = fixture();
        let handle = new_engine_with_streaming(
            cfg.clone(),
            platform.clone(),
            Arc::new(FakeListener::default()),
            Arc::new(CollectingPermissionSink::default()),
            None,
        )
        .unwrap();
        let initial = handle.workspace_state_snapshot();
        let id = initial.session_id;
        let original_path = initial.transcript_path;
        let a = cfg.logical_cwd.as_ref().unwrap().display().to_string();
        let b = format!("{}/b", directories.projects_guest_path);
        let source = handle.inner.session_writer.active_path();
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        let message = serde_json::json!({"type":"user","sessionId":id,"uuid":uuid::Uuid::new_v4().to_string(),"parentUuid":null,"cwd":a,"isSidechain":false,"timestamp":"2026-10-22T12:00:00.000Z","message":{"role":"user","content":[{"type":"text","text":"original directory"}]}});
        use std::io::Write;
        writeln!(
            std::fs::OpenOptions::new()
                .append(true)
                .open(&source)
                .unwrap(),
            "{message}"
        )
        .unwrap();
        let moved = handle.runtime().block_on(async {
            handle
                .resume_workspace_session(id.clone(), source.display().to_string())
                .await
                .unwrap();
            handle
                .add_workspace_directory(b.clone(), id.clone())
                .await
                .unwrap();
            handle
                .change_workspace(b.clone(), id.clone())
                .await
                .unwrap();
            let state = handle.workspace_state_snapshot();
            assert_eq!(state.session_id, id);
            assert_eq!(state.cwd, b);
            assert_eq!(state.project_root, a);
            assert!(source.exists());
            assert_eq!(state.transcript_path, original_path);
            handle
                .fs
                .write_file(&format!("{b}/after-move.txt"), "written in B")
                .await
                .unwrap();
            assert_eq!(
                std::fs::read_to_string(Path::new(&directories.projects).join("b/after-move.txt"))
                    .unwrap(),
                "written in B"
            );
            assert!(!Path::new(&directories.projects)
                .join("a/after-move.txt")
                .exists());
            let rows = handle
                .workspace_sessions(MobileSessionDiscoveryScope::Current, 100)
                .await
                .unwrap();
            assert!(rows
                .iter()
                .any(|row| row.uuid == id && row.path == state.transcript_path));
            state.transcript_path
        });
        drop(handle);
        let resumed = new_engine_with_streaming(
            cfg,
            platform,
            Arc::new(FakeListener::default()),
            Arc::new(CollectingPermissionSink::default()),
            None,
        )
        .unwrap();
        resumed
            .runtime()
            .block_on(resumed.resume_workspace_session(id.clone(), moved.clone()))
            .unwrap();
        let state = resumed.workspace_state_snapshot();
        assert_eq!(
            (
                state.session_id,
                state.cwd,
                state.project_root,
                state.transcript_path
            ),
            (id, b, a, moved)
        );
    }

    #[test]
    fn project_skill_documents_follow_the_native_backing_directory_after_cd() {
        let (_temp, directories, cfg, platform) = fixture();
        let skill = Path::new(&directories.projects).join("b/.lingxi/skills/current-project");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(
            skill.join("SKILL.md"),
            "---\nname: current-project\ndescription: Current project fixture\n---\nDirectory B skill body\n",
        )
        .unwrap();
        let listener = Arc::new(FakeListener::default());
        let handle = new_engine_with_streaming(
            cfg,
            platform,
            listener.clone(),
            Arc::new(CollectingPermissionSink::default()),
            None,
        )
        .unwrap();
        handle.runtime().block_on(async {
            let owner = handle.workspace_state().await.session_id;
            handle
                .change_workspace(format!("{}/b", directories.projects_guest_path), owner)
                .await
                .unwrap();
            assert!(handle
                .inner
                .slash_registry
                .read()
                .await
                .list_all()
                .iter()
                .any(|command| command.name == "current-project".into()));
            let logical_skill = format!(
                "{}/b/.lingxi/skills/current-project",
                directories.projects_guest_path
            );
            assert!(handle
                .workspace_skill_listing()
                .iter()
                .any(|row| row.name == "current-project" && row.source_dir == logical_skill));
            handle
                .submit(client::protocol::commands::ClientCommand::SkillAdmin {
                    command: client::protocol::commands::SkillAdminCommandDto {
                        action: "get_document".into(),
                        operation_id: None,
                        target: Some(skill.to_string_lossy().to_string().into()),
                        scope: None,
                        revision: None,
                        payload_json: None,
                    },
                })
                .await
                .unwrap();
            assert!(listener.received.lock().await.iter().any(|event| {
                matches!(event, ClientEvent::SkillDocument { document_json }
                    if document_json.contains("Directory B skill body"))
            }));
        });
    }

    #[test]
    fn missing_directory_and_wrong_selected_uuid_leave_owner_unchanged() {
        let (_temp, directories, cfg, platform) = fixture();
        let handle = new_engine_with_streaming(
            cfg,
            platform,
            Arc::new(FakeListener::default()),
            Arc::new(CollectingPermissionSink::default()),
            None,
        )
        .unwrap();
        let before = handle.workspace_state_snapshot();
        handle.runtime().block_on(async {
            assert!(handle
                .change_workspace(
                    format!("{}/missing", directories.projects_guest_path),
                    before.session_id.clone()
                )
                .await
                .is_err());
            assert!(handle
                .change_workspace("/root".into(), before.session_id.clone())
                .await
                .is_err());
            assert!(handle
                .resume_workspace_session(
                    uuid::Uuid::new_v4().to_string(),
                    before.transcript_path.clone()
                )
                .await
                .is_err());
        });
        assert_eq!(handle.workspace_state_snapshot(), before);
    }
    #[test]
    fn stale_picker_and_denied_cd_leave_session_and_transcript_unchanged() {
        let (_temp, directories, cfg, platform) = fixture();
        let settings = cfg.cwd.join(branding::DOT_DIR);
        std::fs::create_dir_all(&settings).unwrap();
        std::fs::write(
            settings.join("settings.json"),
            r#"{"permissions":{"deny":["Cd"]}}"#,
        )
        .unwrap();
        let handle = new_engine_with_streaming(
            cfg,
            platform,
            Arc::new(FakeListener::default()),
            Arc::new(CollectingPermissionSink::default()),
            None,
        )
        .unwrap();
        let before = handle.workspace_state_snapshot();
        handle.runtime().block_on(async {
            let b = format!("{}/b", directories.projects_guest_path);
            assert!(handle
                .add_workspace_directory(b.clone(), uuid::Uuid::new_v4().to_string())
                .await
                .is_err());
            let error = handle
                .change_workspace(b, before.session_id.clone())
                .await
                .unwrap_err();
            assert!(error.to_string().contains("Cd"), "{error}");
        });
        assert_eq!(handle.workspace_state_snapshot(), before);
    }

    #[test]
    fn cwd_alias_failure_leaves_source_and_owner_unchanged() {
        let (_temp, directories, cfg, platform) = fixture();
        let home = cfg.lingxi_home.clone();
        let handle = new_engine_with_streaming(
            cfg,
            platform,
            Arc::new(FakeListener::default()),
            Arc::new(CollectingPermissionSink::default()),
            None,
        )
        .unwrap();
        let before = handle.workspace_state_snapshot();
        let source = handle.inner.session_writer.active_path();
        let original = std::fs::read(&source).unwrap();
        let b = format!("{}/b", directories.projects_guest_path);
        let target_bucket = home
            .join("projects")
            .join(session::jsonl::project_dir_name(&b));
        std::fs::create_dir_all(target_bucket.parent().unwrap()).unwrap();
        std::fs::write(&target_bucket, b"not a directory").unwrap();
        handle.runtime().block_on(async {
            assert!(handle
                .change_workspace(b, before.session_id.clone())
                .await
                .is_err());
        });
        assert_eq!(handle.workspace_state_snapshot(), before);
        assert_eq!(std::fs::read(source).unwrap(), original);
    }

    #[test]
    fn linked_directory_reloads_skills_and_cron_store_follows_current_cwd() {
        let (_temp, directories, cfg, platform) = fixture();
        let skill = Path::new(&directories.projects)
            .join("b")
            .join(branding::DOT_DIR)
            .join("skills/workspace-skill");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(skill.join("SKILL.md"), "---\nname: workspace-skill\ndescription: linked workspace regression\n---\nUse the linked source.").unwrap();
        let handle = new_engine_with_streaming(
            cfg,
            platform,
            Arc::new(FakeListener::default()),
            Arc::new(CollectingPermissionSink::default()),
            None,
        )
        .unwrap();
        let owner = handle.workspace_state_snapshot().session_id;
        handle.runtime().block_on(async {
            let b = format!("{}/b", directories.projects_guest_path);
            handle
                .add_workspace_directory(b.clone(), owner.clone())
                .await
                .unwrap();
            assert!(handle
                .inner
                .slash_registry
                .read()
                .await
                .list_all()
                .iter()
                .any(|command| command.name == "workspace-skill".into()));
            handle.change_workspace(b.clone(), owner).await.unwrap();
            let store = handle.cron_store().await.unwrap();
            store
                .create_configured(
                    "0 9 * * *".into(),
                    "local task".into(),
                    true,
                    cron_automation(),
                    None,
                )
                .await
                .unwrap();
            assert!(Path::new(&directories.projects)
                .join("b")
                .join(branding::DOT_DIR)
                .join("scheduled_tasks.json")
                .is_file());
            assert!(!Path::new(&directories.projects)
                .join("a")
                .join(branding::DOT_DIR)
                .join("scheduled_tasks.json")
                .exists());
        });
    }

    #[test]
    fn read_only_workspace_denies_public_cron_mutation_and_run_claim() {
        fn source_bytes(root: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
            let mut files = std::collections::BTreeMap::new();
            for entry in std::fs::read_dir(root).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                if entry.file_type().unwrap().is_dir() {
                    files.extend(source_bytes(&path));
                } else {
                    files.insert(path.clone(), std::fs::read(path).unwrap());
                }
            }
            files
        }

        struct UnexpectedCronOwner(Arc<std::sync::atomic::AtomicUsize>);

        #[async_trait::async_trait]
        impl super::super::MobileCronOwnerAdmission for UnexpectedCronOwner {
            async fn begin_owner(&self, _: super::super::CronOwnerCandidateDto) -> bool {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                false
            }

            async fn confirm_owner(&self, _: super::super::CronOwnerReservationDto) -> bool {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                false
            }
        }

        let (_temp, directories, cfg, platform) =
            fixture_with_runtime(Some(Arc::new(MountTableRuntime::default())));
        let handle = new_engine_with_streaming(
            cfg,
            platform.clone(),
            Arc::new(FakeListener::default()),
            Arc::new(CollectingPermissionSink::default()),
            None,
        )
        .unwrap();
        handle.runtime().block_on(async {
            let store = handle.cron_store().await.unwrap();
            let task = store
                .create_configured(
                    "0 9 * * *".into(),
                    "original".into(),
                    true,
                    cron_automation(),
                    None,
                )
                .await
                .unwrap();
            let path = Path::new(&directories.projects)
                .join("a")
                .join(branding::DOT_DIR)
                .join("scheduled_tasks.json");
            let before = std::fs::read(&path).unwrap();
            let files_before = source_bytes(_temp.path());
            let workspace_before = handle.workspace_state_snapshot();
            assert!(handle.active_cancel.lock().await.is_none());
            assert!(handle.message_queue.is_empty().await);
            assert!(!handle.message_queue.has_active_turn().await);
            let linux = platform.mobile_linux().unwrap();
            let mut mounts = linux.current_mounts();
            for mount in &mut mounts {
                mount.read_only = true;
            }
            linux.configure_mounts(mounts).await.unwrap();
            assert!(store
                .create_configured(
                    "0 9 * * *".into(),
                    "new".into(),
                    true,
                    cron_automation(),
                    None
                )
                .await
                .unwrap_err()
                .to_string()
                .contains("read-only"));
            assert!(store
                .update_configured(
                    task.id.clone(),
                    "0 9 * * *".into(),
                    "changed".into(),
                    true,
                    cron_automation(),
                    None,
                )
                .await
                .unwrap_err()
                .to_string()
                .contains("read-only"));
            assert!(!store.delete(task.id.clone()).await);
            let admission_error = super::super::automation::cron_admission_snapshot(
                handle.fs.as_ref(),
                &Path::new(&directories.projects_guest_path).join("a"),
                &task.id,
                None,
            )
            .await
            .err()
            .expect("the pinned admission lock must respect the read-only mount");
            assert!(admission_error.contains("read-only"), "{admission_error}");
            let owner_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let result = handle
                .run_cron_task_now_at(
                    task.id.clone(),
                    1,
                    super::super::MobileCronAdmission::new(Box::new(UnexpectedCronOwner(
                        owner_calls.clone(),
                    ))),
                )
                .await
                .expect("a failed admission read must report an unverifiable occurrence");
            // The pinned admission lock is a write, so a read-only workspace
            // rejects it before reserving an owner or claiming an execution.
            assert_eq!(result.id, task.id);
            assert!(matches!(
                result.status,
                super::super::CronFireStatusDto::OutcomeUnknown { .. }
            ));
            assert!(!result.retryable);
            assert!(result.session_id.is_none());
            assert!(result.session_transcript_path.is_none());
            assert!(result.session_mode.is_none());
            assert!(result.session_scope_key.is_none());
            assert!(result.result_text.is_none());
            assert_eq!(owner_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
            assert!(handle.active_cancel.lock().await.is_none());
            assert!(handle.message_queue.is_empty().await);
            assert!(!handle.message_queue.has_active_turn().await);
            assert_eq!(handle.workspace_state_snapshot(), workspace_before);
            assert_eq!(std::fs::read(path).unwrap(), before);
            assert_eq!(source_bytes(_temp.path()), files_before);
        });
    }

    #[test]
    fn mobile_cron_rejects_missing_automation_without_creating_a_session() {
        let (_temp, directories, cfg, platform) = fixture();
        let handle = new_engine_with_streaming(
            cfg,
            platform,
            Arc::new(FakeListener::default()),
            Arc::new(CollectingPermissionSink::default()),
            None,
        )
        .unwrap();
        handle.runtime().block_on(async {
            let store = handle.cron_store().await.unwrap();
            assert!(store.create_configured("0 9 * * *".into(), "missing".into(), true, String::new(), None).await.is_err());
            let path = Path::new(&directories.projects).join("a").join(branding::DOT_DIR).join("scheduled_tasks.json");
            assert!(!path.exists());
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let mut tasks = cron::ScheduledTasks::default();
            tasks.tasks.push(serde_json::from_value(serde_json::json!({
                "id":"generic01", "cron":"0 9 * * *", "prompt":"must not execute",
                "createdAt":1, "recurring":true
            })).unwrap());
            std::fs::write(&path, cron::serialize_tasks(&tasks)).unwrap();
            let before = std::fs::read(&path).unwrap();
            let active = handle.workspace_state_snapshot();
            assert!(store.list().await.is_empty());
            assert!(store.list_strict().await.unwrap().is_empty());
            assert!(store.update_configured(
                "generic01".into(), "0 9 * * *".into(), "cannot convert".into(),
                true, cron_automation(), None,
            ).await.is_err());
            assert!(store.update_automation("generic01".into(), cron_automation()).await.is_err());
            assert!(!store.delete("generic01".into()).await);
            for result in [
                handle.run_cron_task_now_at("generic01".into(), 1, super::super::automation::allow_cron_owner()).await,
                handle.run_cron_task_if_due("generic01".into(), 1, super::super::automation::allow_cron_owner()).await,
            ] {
                let result = result.expect("missing automation must be reported");
                assert!(matches!(result.status, super::super::CronFireStatusDto::Failed { ref message } if message.starts_with("paused:")));
                assert!(!result.retryable);
            }
            assert_eq!(std::fs::read(path).unwrap(), before);
            assert_eq!(handle.workspace_state_snapshot(), active);
        });
    }

    #[test]
    fn mobile_cron_mutations_preserve_damaged_task_documents() {
        let (_temp, directories, cfg, platform) = fixture();
        let handle = new_engine_with_streaming(
            cfg,
            platform,
            Arc::new(FakeListener::default()),
            Arc::new(CollectingPermissionSink::default()),
            None,
        )
        .unwrap();
        let path = Path::new(&directories.projects)
            .join("a")
            .join(branding::DOT_DIR)
            .join("scheduled_tasks.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        handle.runtime().block_on(async {
            let store = handle.cron_store().await.unwrap();
            for body in [
                "{broken".to_string(),
                serde_json::json!({"tasks":[
                    {"id":"valid", "cron":"0 9 * * *", "prompt":"ok", "createdAt":1},
                    {"id":"broken", "cron":"invalid", "prompt":"bad", "createdAt":1}
                ]})
                .to_string(),
            ] {
                std::fs::write(&path, &body).unwrap();
                assert!(store
                    .create_configured(
                        "0 9 * * *".into(),
                        "new".into(),
                        true,
                        cron_automation(),
                        None
                    )
                    .await
                    .is_err());
                assert!(store
                    .update_configured(
                        "valid".into(),
                        "0 9 * * *".into(),
                        "changed".into(),
                        true,
                        cron_automation(),
                        None,
                    )
                    .await
                    .is_err());
                assert!(!store.delete("valid".into()).await);
                assert_eq!(std::fs::read_to_string(&path).unwrap(), body);
            }
        });
    }

    #[test]
    fn scheduler_controller_never_publishes_a_conversation_before_admission() {
        let (_temp, _directories, mut cfg, platform) = fixture();
        cfg.scheduler_controller = true;
        std::fs::write(
            cfg.cwd.join(".mcp.json"),
            r#"{"mcpServers":{"remote":{"type":"http","url":"http://127.0.0.1:1/mcp"}}}"#,
        )
        .unwrap();
        let listener = Arc::new(FakeListener::default());
        let handle = new_engine_with_streaming(
            cfg,
            platform,
            listener.clone(),
            Arc::new(CollectingPermissionSink::default()),
            None,
        )
        .unwrap();
        assert!(handle.is_scheduler_controller());
        assert!(handle.create_session("model".into()).is_err());
        assert!(handle
            .inner
            .mcp_reload_generations
            .lock()
            .unwrap()
            .is_empty());
        let phantom = handle.inner.session_writer.active_path();
        assert!(!phantom.exists());
        handle.runtime().block_on(async {
            assert!(!listener.received.lock().await.iter().any(|event| matches!(
                event,
                ClientEvent::SessionStarted { .. } | ClientEvent::SessionResumed { .. }
            )));
            assert!(handle
                .submit(client::protocol::commands::ClientCommand::NewSession {
                    cwd: None,
                    model: None,
                    mode: client::protocol::listings::SessionModeDto::Code,
                })
                .await
                .is_err());
            assert!(handle
                .resume_workspace_session(
                    uuid::Uuid::new_v4().to_string(),
                    phantom.display().to_string()
                )
                .await
                .is_err());
        });
        assert!(!phantom.exists());
    }

    #[test]
    fn scheduled_reload_rejects_same_bytes_from_a_different_inode() {
        let (_temp, _directories, cfg, platform) = fixture();
        let handle = new_engine_with_streaming(
            cfg,
            platform,
            Arc::new(FakeListener::default()),
            Arc::new(CollectingPermissionSink::default()),
            None,
        )
        .unwrap();
        let path = handle.inner.session_writer.active_path();
        let original = path.with_extension("original");
        let bytes = std::fs::read(&path).unwrap();
        std::fs::rename(&path, &original).unwrap();
        std::fs::write(&path, &bytes).unwrap();
        handle
            .scheduled_reload
            .store(true, std::sync::atomic::Ordering::Release);
        handle.runtime().block_on(async {
            assert!(handle.reload_scheduled_if_needed().await.is_err());
        });
        assert!(handle
            .scheduled_reload
            .load(std::sync::atomic::Ordering::Acquire));
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(std::fs::read(&original).unwrap(), bytes);
    }
    #[test]
    fn empty_session_restores_its_exact_directory_from_another_workspace() {
        let (_temp, directories, cfg, platform) = fixture();
        let handle = new_engine_with_streaming(
            cfg,
            platform,
            Arc::new(FakeListener::default()),
            Arc::new(CollectingPermissionSink::default()),
            None,
        )
        .unwrap();
        handle.runtime().block_on(async {
            let id = uuid::Uuid::new_v4();
            let b = format!("{}/b", directories.projects_guest_path);
            let path = session::jsonl::session_path(&handle.lingxi_home, &b, &id.to_string());
            let writer = session::jsonl::JsonlWriter::new(path.clone(), handle.host_fs.clone());
            writer
                .initialize_fixed_session_mode(
                    &id.to_string(),
                    session::jsonl::SessionMode::Code,
                    0,
                )
                .await
                .unwrap();
            writer
                .append_mobile_empty_session(&id.to_string(), "Empty in B", &b)
                .await
                .unwrap();
            let rows = handle
                .workspace_sessions(MobileSessionDiscoveryScope::All, 100)
                .await
                .unwrap();
            assert_eq!(
                rows.iter()
                    .find(|row| row.uuid == id.to_string())
                    .unwrap()
                    .workspace_path
                    .as_deref(),
                Some(b.as_str())
            );
            handle
                .resume_workspace_session(id.to_string(), path.display().to_string())
                .await
                .unwrap();
            let state = handle.workspace_state().await;
            assert_eq!(state.cwd, b);
            assert_eq!(state.project_root, b);
            assert_eq!(state.session_id, id.to_string());
        });
    }

    #[test]
    fn moving_an_empty_session_preserves_its_original_root_after_cold_resume() {
        let (_temp, directories, cfg, platform) = fixture();
        let handle = new_engine_with_streaming(
            cfg.clone(),
            platform.clone(),
            Arc::new(FakeListener::default()),
            Arc::new(CollectingPermissionSink::default()),
            None,
        )
        .unwrap();
        let (id, path, original, b) = handle.runtime().block_on(async {
            handle
                .submit(client::protocol::commands::ClientCommand::NewSession {
                    cwd: None,
                    model: None,
                    mode: client::protocol::listings::SessionModeDto::Code,
                })
                .await
                .unwrap();
            let before = handle.workspace_state().await;
            let b = format!("{}/b", directories.projects_guest_path);
            handle
                .change_workspace(b.clone(), before.session_id.clone())
                .await
                .unwrap();
            let moved = handle.workspace_state().await;
            assert_eq!(moved.transcript_path, before.transcript_path);
            (
                before.session_id,
                moved.transcript_path,
                before.project_root,
                b,
            )
        });
        drop(handle);
        let handle = new_engine_with_streaming(
            cfg,
            platform,
            Arc::new(FakeListener::default()),
            Arc::new(CollectingPermissionSink::default()),
            None,
        )
        .unwrap();
        handle.runtime().block_on(async {
            handle
                .resume_workspace_session(id.clone(), path.clone())
                .await
                .unwrap();
            let restored = handle.workspace_state().await;
            assert_eq!(restored.session_id, id);
            assert_eq!(restored.transcript_path, path);
            assert_eq!(restored.cwd, b);
            assert_eq!(restored.project_root, original);
        });
    }

    #[test]
    fn resume_rejects_missing_and_escaping_recorded_workspaces_before_mutating_owner() {
        let (_temp, directories, cfg, platform) = fixture();
        let handle = new_engine_with_streaming(
            cfg,
            platform,
            Arc::new(FakeListener::default()),
            Arc::new(CollectingPermissionSink::default()),
            None,
        )
        .unwrap();
        let before = handle.workspace_state_snapshot();
        handle.runtime().block_on(async {
            for cwd in [format!("{}/missing", directories.projects_guest_path), "/root".into()] {
                let id = uuid::Uuid::new_v4().to_string();
                let path = session::jsonl::session_path(&handle.lingxi_home, &cwd, &id);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                let message = serde_json::json!({"type":"user","sessionId":id,"uuid":uuid::Uuid::new_v4().to_string(),"parentUuid":null,"cwd":cwd,"isSidechain":false,"timestamp":"2026-10-22T12:00:00.000Z","message":{"role":"user","content":[{"type":"text","text":"must retain recorded cwd"}]}});
                let writer = session::jsonl::JsonlWriter::new(path.clone(), handle.host_fs.clone());
                writer.initialize_fixed_session_mode(&id, session::jsonl::SessionMode::Code, 0).await.unwrap();
                use std::io::Write;
                writeln!(std::fs::OpenOptions::new().append(true).open(&path).unwrap(), "{message}").unwrap();
                assert!(handle.resume_workspace_session(id, path.display().to_string()).await.is_err());
                assert_eq!(handle.workspace_state_snapshot(), before);
            }
        });
    }

    #[test]
    fn workspace_snapshot_waits_for_the_identity_transition_to_finish() {
        let (_temp, _directories, cfg, platform) = fixture();
        let handle = new_engine_with_streaming(
            cfg,
            platform,
            Arc::new(FakeListener::default()),
            Arc::new(CollectingPermissionSink::default()),
            None,
        )
        .unwrap();
        handle.runtime().block_on(async {
            let before = handle.workspace_state().await;
            let store = handle.cron_store().await.unwrap();
            let task = store.create_configured(
                "0 9 * * *".into(), "busy task".into(), true, cron_automation(), None,
            ).await.unwrap();
            let lease = handle.loop_transition.lock().await;
            let busy = tokio::time::timeout(
                std::time::Duration::from_secs(1),
                handle.run_cron_task_now_at(task.id, 1, super::super::automation::allow_cron_owner()),
            ).await.unwrap().expect("busy must remain retryable");
            assert!(busy.retryable);
            assert!(matches!(busy.status, super::super::CronFireStatusDto::Failed { ref message } if message.starts_with("busy:")));
            let absent = tokio::time::timeout(
                std::time::Duration::from_secs(1),
                handle.run_cron_task_now_at("absent-task".into(), 1, super::super::automation::allow_cron_owner()),
            ).await.unwrap();
            assert!(absent.is_none());
            assert!(tokio::time::timeout(
                std::time::Duration::from_millis(10),
                handle.workspace_state()
            )
            .await
            .is_err());
            assert!(tokio::time::timeout(
                std::time::Duration::from_millis(10),
                handle.workspace_sessions(MobileSessionDiscoveryScope::Current, 100)
            )
            .await
            .is_err());
            drop(lease);
            assert_eq!(handle.workspace_state().await, before);
        });
    }
}
