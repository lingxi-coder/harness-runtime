use crate::mobile::{
    mcp_transport::MobileMcpTransport, mobile_command_registry, register_android_ui_automation,
    turn_durability::DurableTurnStore,
};
use client::adapter::{
    AdapterOutputStream, AdapterPermissionGate, ClientEventListener, ListenerSink,
    PermissionRequestSink,
};
use client::protocol::events::ClientEvent;
use command_api::model::BuiltinCommandHandler;
use command_api::parse_slash_command;
use command_api::RegistrySlashDispatcher;
use lingxi_core::host::{OrchestratorHandle, OutputStream, Platform};
use lingxi_llm_client::auth::oauth::openai::OpenAiOAuthConfig;
use llm_runtime::auth::openai as openai_oauth;
use llm_runtime::{ModelRuntime, Transport};
use mcp::registry::OAuthDeps;
use mcp::{McpRegistry, RawConnectionProvider};
use orchestrator::model::user_agent::UserAgentEnv;
use orchestrator::provider_adapter::SubscriberState;
use orchestrator::test_support::StaticMemoryProvider;
use orchestrator::{
    ConversationOrchestrator, OrchestratorApiClient, OrchestratorConfig, ProviderApiAdapter,
    StreamingApiClient,
};
use permission::gate::PermissionGate;
use permission::PermissionMode;
use sandbox::runtime_config::{Platform as SandboxPlatform, SandboxRuntimeConfig};
use secret::CredentialManager;
use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::{Mutex, RwLock};
use tool_api::SessionCwd;
use tool_api::{BuiltinToolContext, ToolRegistry};

use super::{
    anthropic_models, apply_mobile_profile_allowlist, build_mobile_runtime_environment,
    build_mobile_subagent_env_renderer, builtin_provider_catalog, fast_mode_preference,
    gate_mobile_git_ctx, gate_mobile_shell_ctx, mobile_launch_is_interactive,
    mobile_mcp_oauth_authorization_callback, mobile_mcp_preflight, mobile_mcp_record_reload_intent,
    mobile_mcp_run_reload_job, mobile_provider_settings, mobile_reload_skills_handler,
    mobile_settings_write_lock, mobile_skill_listing_provider_with_settings,
    mobile_typescript_lsp_mode, mobile_typescript_lsp_ready, model_listings, model_preference,
    model_visible_mobile_cwd, permission_preference, provider_catalog_from_profiles,
    provider_model_catalog_from_listings, rebuild_mobile_prompt_dispatch_cache,
    resolve_default_model_ref, settings_commands, settle_mobile_loop_turn, ActiveTurn,
    MobileBuildError, MobileConfig, MobileEngineError, MobileEngineHandle, MobileMcpReloadJob,
    MobileMediaAgentHandoffQueue, MobileMsgQueueInput, MobileRuntime, MobileSessionAgentObserver,
    MobileWakeupDelivery, TurnLifecycleListener, MOBILE_CRON_HANDLES,
};

// A fixed-mode default is a sibling of the projects mount, so do not re-root
// its boot permission policy onto the unrelated projects directory. Require
// both host and logical guest paths to match the selected mode.
pub(super) fn is_bound_mode_default_cwd(cfg: &MobileConfig, cwd: &std::path::Path) -> bool {
    if cfg.app_agent_host {
        return false;
    }
    let component = if cfg.scheduler_controller {
        "scheduled"
    } else {
        match cfg.session_mode {
            session::jsonl::SessionMode::Chat => "chat",
            session::jsonl::SessionMode::Code => "code",
        }
    };
    let expected_guest = cfg
        .brand_runtime_profile
        .workspace_container_guest_path()
        .join(component);
    cwd == branding::workspace_home(&cfg.lingxi_home).join(component)
        && cfg.logical_cwd.as_deref() == Some(expected_guest.as_path())
}

// Recompute from admitted mobile settings for each plugin-owner connect. This
// keeps a settings refresh from reviving a server that the current local
// allow/deny policy now blocks, without adding a separate watcher.
fn current_mobile_mcp_policy(
    lingxi_home: &std::path::Path,
    cwd: &std::path::Path,
) -> Result<mcp::enterprise_policy::McpPolicy, lingxi_core::settings::SettingsError> {
    use lingxi_core::settings::{
        FileLayerScope, LoadInputs, RawSupplementalLayers, Settings, SettingsJson,
    };

    let env = std::env::vars().collect::<std::collections::BTreeMap<_, _>>();
    let effective = Settings::load_raw_layer_stack_from_user_path(
        LoadInputs {
            env: &env,
            project_dir: cwd,
            defaults: SettingsJson::default(),
        },
        FileLayerScope::ALL,
        RawSupplementalLayers::default(),
        Some(&lingxi_home.join("settings.json")),
    )?
    .into_effective_settings()?;

    // Mobile admits user, project, and local settings tiers. Keep each raw
    // source projection so policy parsing preserves isolated UTF-16 values.
    let ordinary = effective
        .source_layers
        .iter()
        .filter(|layer| {
            matches!(
                layer.source,
                lingxi_core::settings::tracer::Source::User
                    | lingxi_core::settings::tracer::Source::Project
                    | lingxi_core::settings::tracer::Source::Local
            )
        })
        .map(|layer| layer.projection.clone())
        .collect::<Vec<_>>();
    Ok(mcp::enterprise_policy::McpPolicy::from_effective_source_layers(&ordinary, &[]))
}

fn mobile_plugin_mcp_admission(
    lingxi_home: std::path::PathBuf,
    cwd: std::path::PathBuf,
) -> Arc<mcp::PluginMcpAdmission> {
    Arc::new(move |config| {
        let policy = match current_mobile_mcp_policy(&lingxi_home, &cwd) {
            Ok(policy) => policy,
            Err(_) => {
                tracing::warn!(
                    "failed to resolve mobile MCP policy; refusing plugin MCP connection"
                );
                let message = format!(
                    "Your organization's MCP policy does not allow \"{}\".",
                    config.name
                );
                let message = lingxi_core::types::utf16_json::Utf16JsonProjection::root_string(
                    message.clone(),
                    message.encode_utf16().collect(),
                )
                .expect("native plugin MCP refusal text is a valid UTF-16 string");
                return Some(mcp::PluginMcpRefusal {
                    reason: "policy".to_string(),
                    message,
                });
            }
        };
        if mcp::enterprise_policy::is_server_allowed(config, &policy) {
            return None;
        }
        let message = format!(
            "Your organization's MCP policy does not allow \"{}\".",
            config.name
        );
        let message = lingxi_core::types::utf16_json::Utf16JsonProjection::root_string(
            message.clone(),
            message.encode_utf16().collect(),
        )
        .expect("native plugin MCP refusal text is a valid UTF-16 string");
        Some(mcp::PluginMcpRefusal {
            reason: "policy".to_string(),
            message,
        })
    })
}

/// Project the Native marketplace active view from merged settings. Only an
/// explicit boolean `true` enables a plugin; arrays project to false.
fn mobile_enabled_plugins_for_discovery(
    settings: &lingxi_core::settings::SettingsJson,
) -> std::collections::BTreeMap<String, bool> {
    settings
        .enabled_plugins
        .as_ref()
        .into_iter()
        .flat_map(|values| values.iter())
        .filter_map(|(name, value)| {
            value
                .as_bool()
                .or_else(|| value.is_array().then_some(false))
                .map(|enabled| (name.clone(), enabled))
        })
        .collect()
}

#[cfg(test)]
mod mobile_enabled_plugins_tests {
    use super::mobile_enabled_plugins_for_discovery;
    use lingxi_core::settings::SettingsJson;
    use std::collections::BTreeMap;

    #[test]
    fn mobile_projection_maps_arrays_to_false_and_preserves_absent_key_semantics() {
        let settings = SettingsJson {
            enabled_plugins: Some(BTreeMap::from([
                ("empty@mkt".to_string(), serde_json::json!([])),
                (
                    "strings@mkt".to_string(),
                    serde_json::json!(["not-a-version-range"]),
                ),
                ("off@mkt".to_string(), serde_json::Value::Bool(false)),
            ])),
            ..SettingsJson::default()
        };
        let enabled = mobile_enabled_plugins_for_discovery(&settings);

        assert_eq!(enabled.get("empty@mkt"), Some(&false));
        assert_eq!(enabled.get("strings@mkt"), Some(&false));
        assert_eq!(enabled.get("off@mkt"), Some(&false));
        assert!(!enabled.contains_key("missing@mkt"));
    }
}

#[cfg(test)]
mod mobile_plugin_mcp_admission_tests {
    use super::{current_mobile_mcp_policy, mobile_plugin_mcp_admission};
    use mcp::{ConfigScope, McpAgentSource, McpServerConfig, McpServerMetadata};
    use std::fs;

    #[test]
    fn plugin_admission_rereads_settings_without_rebuilding_host() {
        let temp = tempfile::tempdir().expect("temporary mobile home");
        let home = temp.path().join("home");
        let cwd = temp.path().join("project");
        fs::create_dir_all(&home).expect("create home");
        fs::create_dir_all(&cwd).expect("create project cwd");
        let settings_path = home.join("settings.json");
        let config = McpServerConfig {
            name: "fixture-server".to_string(),
            spec: lingxi_core::host::McpTransportSpec::Http {
                url: "http://127.0.0.1:1/mcp".to_string(),
                headers: lingxi_core::host::McpHeaders::new(),
                headers_helper: None,
                oauth: None,
            },
            scope: ConfigScope::Dynamic,
            disabled: false,
            timeout_ms: None,
            discovery_cache: None,
            always_load: false,
            tools: Vec::new(),
            tool_permissions: Default::default(),
            config_error: None,
            metadata: McpServerMetadata {
                agent_source: Some(McpAgentSource::Plugin),
                ..McpServerMetadata::default()
            },
        };
        let admission = mobile_plugin_mcp_admission(home.clone(), cwd.clone());

        fs::write(
            &settings_path,
            r#"{"allowedMcpServers":[{"serverName":"fixture-server"}]}"#,
        )
        .expect("write allow policy");
        assert!(admission(&config).is_none(), "allowed plugin server passes");

        fs::write(
            &settings_path,
            r#"{"deniedMcpServers":[{"serverName":"fixture-server"},{"serverName":"\ud800"}]}"#,
        )
        .expect("replace with deny policy");
        let policy = current_mobile_mcp_policy(&home, &cwd)
            .expect("source-aware settings parser accepts the deny policy");
        assert_eq!(
            policy.denied.as_ref().map(Vec::len),
            Some(2),
            "the matching deny and isolated-surrogate sibling both remain parsed"
        );
        assert!(
            !mcp::enterprise_policy::is_server_allowed(&config, &policy),
            "the parsed policy itself denies the plugin server"
        );
        let refusal = admission(&config).expect("same callback sees the new deny policy");
        assert_eq!(refusal.reason, "policy");
        assert_eq!(
            refusal.message.to_json_string().expect("refusal JSON"),
            r#""Your organization's MCP policy does not allow \"fixture-server\".""#
        );
    }
}

/// Build a fully-wired mobile [`MobileRuntime`] from a deterministic
/// [`MobileConfig`] + an `Arc<dyn Platform>` (plan F3-03 — the mobile sibling of
/// `harness_runtime::desktop::build`).
///
/// Off-device-deterministic: no `std::env` / argv reads. The OS handles
/// (filesystem / http / clock / process / sandbox / worktree) and the device
/// capabilities (camera / audio / share) are read from `platform`; everything
/// else arrives via `cfg`. The `listener` becomes the adapter's
/// [`client::adapter::ClientEventSink`] (wrapped in a [`ListenerSink`]) so every
/// translated [`client::protocol::events::ClientEvent`] is delivered to the
/// foreign host; `permission_sink` is where the [`AdapterPermissionGate`]'s
/// outbound permission requests go.
///
/// Engine behavior is preserved verbatim (spec §1 non-goal): only the *source*
/// of each input moved from env to `cfg`/`platform`, and the output / permission
/// sinks become connection-scoped parameters — mirroring the F2-01 desktop lift.
///
/// # Errors
///
/// Returns [`MobileBuildError`] if the api-client or orchestrator cannot be
/// constructed (effectively infallible in the current wiring).
pub async fn build_mobile(
    cfg: MobileConfig,
    platform: Arc<dyn Platform>,
    listener: Arc<dyn ClientEventListener>,
    permission_sink: Arc<dyn PermissionRequestSink>,
) -> Result<MobileRuntime, MobileBuildError> {
    build_mobile_inner(cfg, platform, listener, permission_sink, None).await
}

/// As [`build_mobile`], but allows a test to substitute the streaming client.
///
/// Production callers use [`build_mobile`] (`streaming_override == None`), which
/// wires the same router-backed [`ProviderApiAdapter`] for BOTH the batched and
/// the streaming paths — a mobile client always streams its turns. The off-device
/// walking-skeleton test (plan F3-06) passes a scripted
/// [`orchestrator::test_support_stream::MockStreamingApiClient`] here so the turn
/// is deterministic without a network — exactly the bridge-server e2e pattern,
/// which builds the orchestrator with the same mock. Engine behavior is unchanged
/// either way: only the *source* of the stream's bytes differs.
#[doc(hidden)]
// A cohesive composition root: the 8 numbered build steps below read as one
// linear sequence; splitting it only to satisfy the line cap would scatter them.
#[allow(clippy::too_many_lines)]
pub async fn build_mobile_inner(
    cfg: MobileConfig,
    platform: Arc<dyn Platform>,
    listener: Arc<dyn ClientEventListener>,
    permission_sink: Arc<dyn PermissionRequestSink>,
    streaming_override: Option<Arc<dyn StreamingApiClient>>,
) -> Result<MobileRuntime, MobileBuildError> {
    build_mobile_inner_with_ask(
        cfg,
        platform,
        listener,
        permission_sink,
        streaming_override,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        false,
    )
    .await
}

/// Internal scheduled-only borrow. The caller must hold the session gate and
/// establish that every matching foreground reader is idle.
pub(super) async fn build_mobile_inner_for_scheduled(
    cfg: MobileConfig,
    platform: Arc<dyn Platform>,
    listener: Arc<dyn ClientEventListener>,
    permission_sink: Arc<dyn PermissionRequestSink>,
    borrowed_sessions: Option<Arc<crate::mobile::transcript::MobileTranscriptSessionSwitcher>>,
    captured_initial_session: Option<super::restoration::InitialMobileSession>,
    new_session_id: Option<lingxi_core::types::SessionId>,
) -> Result<MobileRuntime, MobileBuildError> {
    let receipt = Arc::new(super::MobileRetirementReceipt::default());
    let result = build_mobile_inner_with_ask(
        cfg,
        platform,
        listener,
        permission_sink,
        None,
        None,
        None,
        None,
        borrowed_sessions,
        Some(receipt.clone()),
        captured_initial_session,
        new_session_id,
        true,
    )
    .await;
    if result.is_err() {
        // Failed assembly may already have launched work under the borrowed
        // owner. Keep the caller's session gate until that work has drained.
        receipt.wait_if_installed().await;
    }
    result
}

/// Plan the exact writer target from the same configuration and captured
/// source that assembly will use. Scheduled ownership is persisted against
/// this path before a fresh transcript can become visible.
pub(super) fn planned_mobile_transcript_path(
    cfg: &MobileConfig,
    initial: Option<&super::restoration::InitialMobileSession>,
    session_id: lingxi_core::types::SessionId,
) -> std::path::PathBuf {
    if let Some(initial) = initial {
        return initial.replayed.transcript_path.clone();
    }
    let home = std::path::PathBuf::from(super::canonical_cwd_string(&cfg.lingxi_home));
    let cwd = cfg
        .logical_cwd
        .clone()
        .unwrap_or_else(|| std::path::PathBuf::from(super::canonical_cwd_string(&cfg.cwd)));
    orchestrator::transcript_paths::main_transcript_path(
        &home,
        &cwd.to_string_lossy(),
        &session_id.as_uuid().to_string(),
    )
}

fn mobile_memory_project_root(cfg: &MobileConfig) -> std::path::PathBuf {
    cfg.logical_cwd
        .clone()
        .unwrap_or_else(|| std::path::PathBuf::from(super::canonical_cwd_string(&cfg.cwd)))
}

fn mobile_memory_preferences_provider(
    config: &MobileConfig,
    model_cwd: agent::handle::MobileWorkspaceCwdProvider,
) -> Arc<orchestrator::MemoryPreferencesProvider> {
    let config_home = config.lingxi_home.clone();
    let host_root = std::path::PathBuf::from(super::canonical_cwd_string(&config.cwd));
    let logical_root = config.logical_cwd.clone();
    let trusted = config.workspace_trusted;
    let home = config_home.parent().unwrap_or(&config_home).to_path_buf();
    Arc::new(move |cwd| {
        let config_home = config_home.clone();
        let logical_root = model_cwd(Some(&cwd))
            .map(std::path::PathBuf::from)
            .or_else(|| {
                logical_root.as_ref().and_then(|logical| {
                    cwd.strip_prefix(&host_root)
                        .ok()
                        .map(|relative| logical.join(relative))
                })
            });
        let home = home.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                let mut config = MobileConfig::default();
                config.lingxi_home = config_home;
                config.cwd = cwd;
                config.logical_cwd = logical_root;
                let effective = super::provider_services::mobile_effective_settings(&config)
                    .map_err(|error| error.to_string())?;
                if effective.source_incomplete {
                    return Err("memory settings sources are incomplete".into());
                }
                let setting = effective.auto_memory_directory(trusted);
                Ok(orchestrator::MemoryPreferences {
                    directory: memory::memdir::paths::resolve_auto_memory_directory(
                        &config.lingxi_home,
                        &mobile_memory_project_root(&config),
                        &home,
                        setting.as_deref(),
                    ),
                    enabled: effective.settings.auto_memory_enabled,
                    auto_dream_enabled: effective.settings.auto_dream_enabled,
                })
            })
            .await
            .map_err(|error| format!("memory settings task: {error}"))?
        })
    })
}

#[cfg(test)]
mod memory_project_identity_tests {
    use super::{
        mobile_memory_preferences_provider, mobile_memory_project_root,
        planned_mobile_transcript_path,
    };
    use crate::mobile::host::MobileConfig;
    use std::sync::Arc;

    #[test]
    fn remapped_host_directories_keep_memory_beside_the_same_logical_project_transcripts() {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let mut config = MobileConfig {
            lingxi_home: root.join("configured-brand-home"),
            cwd: root.join("mount-a/project"),
            logical_cwd: Some("/home/user/project".into()),
            ..Default::default()
        };
        let session_id = lingxi_core::types::SessionId::default();
        let transcript = planned_mobile_transcript_path(&config, None, session_id);
        let memory = memory::memdir::paths::user_memdir_for_project(
            &config.lingxi_home,
            &mobile_memory_project_root(&config),
        );
        assert_eq!(memory.parent(), transcript.parent());
        config.cwd = root.join("mount-b/project");
        assert_eq!(
            planned_mobile_transcript_path(&config, None, session_id),
            transcript
        );
        assert_eq!(
            memory::memdir::paths::user_memdir_for_project(
                &config.lingxi_home,
                &mobile_memory_project_root(&config),
            ),
            memory
        );
    }

    #[tokio::test]
    async fn live_memory_preferences_preserve_source_trust_and_retarget_without_creating_stores() {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let config = MobileConfig {
            lingxi_home: root.join("configured-brand-home"),
            cwd: root.join("project"),
            logical_cwd: Some("/home/user/project".into()),
            workspace_trusted: false,
            ..Default::default()
        };
        std::fs::create_dir_all(&config.lingxi_home).unwrap();
        std::fs::create_dir_all(config.cwd.join(branding::DOT_DIR)).unwrap();
        let first_directory = root.join("first-memory");
        let second_directory = root.join("second-memory");
        let project_directory = root.join("project-override");
        let write_user = |directory: &std::path::Path, enabled| {
            std::fs::write(config.lingxi_home.join("settings.json"), serde_json::json!({
                "autoMemoryDirectory":directory, "autoMemoryEnabled":enabled, "autoDreamEnabled":true,
            }).to_string()).unwrap();
        };
        write_user(&first_directory, false);
        std::fs::write(
            config.cwd.join(branding::DOT_DIR).join("settings.json"),
            serde_json::json!({
                "autoMemoryDirectory":project_directory,
            })
            .to_string(),
        )
        .unwrap();
        let mapping: agent::handle::MobileWorkspaceCwdProvider = Arc::new(|_| None);
        let provider = mobile_memory_preferences_provider(&config, mapping.clone());
        let first = provider(config.cwd.clone()).await.unwrap();
        assert_eq!(first.directory, first_directory);
        assert_eq!(first.enabled, Some(false));
        assert_eq!(first.auto_dream_enabled, Some(true));
        write_user(&second_directory, true);
        let second = provider(config.cwd.clone()).await.unwrap();
        assert_eq!(second.directory, second_directory);
        assert_eq!(second.enabled, Some(true));
        assert!(!first_directory.exists());
        assert!(!second_directory.exists());
        let mut trusted = config.clone();
        trusted.workspace_trusted = true;
        let trusted_provider = mobile_memory_preferences_provider(&trusted, mapping);
        assert_eq!(
            trusted_provider(config.cwd.clone())
                .await
                .unwrap()
                .directory,
            project_directory
        );
    }
}

#[allow(clippy::too_many_lines)]
pub(super) async fn build_mobile_inner_with_ask(
    cfg: MobileConfig,
    platform: Arc<dyn Platform>,
    listener: Arc<dyn ClientEventListener>,
    permission_sink: Arc<dyn PermissionRequestSink>,
    streaming_override: Option<Arc<dyn StreamingApiClient>>,
    ask_user_question_tx: Option<tokio::sync::mpsc::Sender<tool_ui::AskUserQuestionExchange>>,
    media_agent_handoffs: Option<Arc<MobileMediaAgentHandoffQueue>>,
    initial_turn_queue: Option<(Arc<msgqueue::MessageQueueManager>, Arc<DurableTurnStore>)>,
    borrowed_sessions: Option<Arc<crate::mobile::transcript::MobileTranscriptSessionSwitcher>>,
    retirement_receipt: Option<Arc<super::MobileRetirementReceipt>>,
    captured_initial_session: Option<super::restoration::InitialMobileSession>,
    new_session_id: Option<lingxi_core::types::SessionId>,
    defer_scheduled_startup: bool,
) -> Result<MobileRuntime, MobileBuildError> {
    let mut cfg = cfg;
    if cfg.scheduler_controller
        && (cfg.initial_session_id.is_some() || cfg.initial_session_transcript_path.is_some())
    {
        return Err(MobileBuildError::Orchestrator(
            "scheduler controller cannot mount a conversation".into(),
        ));
    }
    cfg.lingxi_home = std::path::PathBuf::from(super::canonical_cwd_string(&cfg.lingxi_home));
    cfg.cwd = std::path::PathBuf::from(super::canonical_cwd_string(&cfg.cwd));
    // Validate the selected identity, fixed mode and captured cwd before any
    // writer, startup connection, lifecycle hook or background task exists.
    let initial_session =
        match captured_initial_session {
            Some(initial) => {
                if cfg.initial_session_id.as_deref().and_then(|id| {
                    uuid::Uuid::parse_str(id.strip_prefix("sess:").unwrap_or(id)).ok()
                }) != Some(initial.id)
                    || cfg.initial_session_transcript_path.as_deref()
                        != Some(initial.selected_path.as_path())
                    || cfg.session_mode != initial.mode
                {
                    return Err(MobileBuildError::Orchestrator(
                        "captured session source no longer matches its configuration".into(),
                    ));
                }
                Some(initial)
            }
            None => super::restoration::capture_initial_mobile_session(&cfg, &platform).await?,
        };
    if let Some(initial) = &initial_session {
        cfg.cwd = initial.host_cwd.clone();
        cfg.logical_cwd = Some(initial.logical_cwd.clone());
    }
    if cfg.app_agent_host && cfg.media_attachment_handle.is_some() {
        return Err(MobileBuildError::Orchestrator(
            "Local App Agent engines cannot own a media attachment".into(),
        ));
    }
    if let Some(attachment) = cfg.media_attachment_handle.as_ref() {
        super::initialize_mobile_lifecycle_runtime().map_err(MobileBuildError::Orchestrator)?;
        cfg.media_service = Some(attachment.service());
    }
    if cfg.app_agent_host {
        cfg.cwd = cfg.lingxi_home.join("local-apps/v2/agent/host");
        std::fs::create_dir_all(&cfg.cwd).map_err(|_| {
            MobileBuildError::Orchestrator("app model host storage unavailable".into())
        })?;
        cfg.logical_cwd = None;
        cfg.memory_provider = None;
        cfg.session_skill_allowlist = Some(Vec::new());
        cfg.workspace_trusted = false;
        cfg.inline_visualization = false;
        cfg.private_pages = false;
        cfg.idle_compaction_enabled = false;
        cfg.projects_session_startup_url = None;
        cfg.vision_delegation_enabled = false;
    }

    let cwd = cfg.cwd.clone();
    let logical_cwd = cfg.logical_cwd.clone().unwrap_or_else(|| cwd.clone());
    if initial_session.is_some() && new_session_id.is_some() {
        return Err(MobileBuildError::Orchestrator(
            "captured and new session identities conflict".into(),
        ));
    }
    let main_session_id = initial_session
        .as_ref()
        .map(|initial| lingxi_core::types::SessionId::from_uuid(initial.id))
        .unwrap_or_else(|| new_session_id.unwrap_or_default());
    let main_session_uuid = main_session_id.as_uuid().to_string();
    let transcript_sessions = match borrowed_sessions {
        Some(owner)
            if initial_session.is_some() && owner.owns(&cfg.lingxi_home, main_session_id) =>
        {
            owner
        }
        Some(_) => {
            return Err(MobileBuildError::Orchestrator(
                "scheduled session owner mismatch".into(),
            ))
        }
        None => Arc::new(
            crate::mobile::transcript::MobileTranscriptSessionSwitcher::new(
                cfg.lingxi_home.clone(),
            ),
        ),
    };
    transcript_sessions
        .claim_initial(main_session_id)
        .map_err(|error| MobileBuildError::Orchestrator(format!("session admission: {error}")))?;
    let transcript_authority =
        transcript_sessions
            .writer(main_session_id)
            .await
            .map_err(|error| {
                MobileBuildError::Orchestrator(format!("transcript authority: {error}"))
            })?;
    let transcript_path =
        planned_mobile_transcript_path(&cfg, initial_session.as_ref(), main_session_id);
    let hook_context_source = Arc::new(orchestrator::HookContextSource::new(hooks::HookContext {
        session_id: main_session_id,
        cwd: cwd.clone(),
        transcript_path: transcript_path.clone(),
        ..hooks::HookContext::default()
    }));
    if let Some(initial) = &initial_session {
        // The preflight cannot claim a writer before rejecting a mode mismatch.
        // Recheck the same bytes under the authority before mounting the owner.
        let captured = initial.raw_source.clone();
        let repaired = initial.source.clone();
        let root = initial.transcript_root.clone();
        let relative = initial.transcript_relative.clone();
        let transcript_identity = initial.transcript_identity.clone();
        let transcript_file_identity = initial.transcript_file_identity.clone();
        let authority = transcript_authority.clone();
        tokio::task::spawn_blocking(move || {
            authority.with_transaction(|_| {
                use lingxi_core::host::rooted_fs::{
                    open_existing_file_for_update_pinned, opened_file_identity,
                    validate_open_file_single_link,
                };
                use std::io::{Read, Seek, SeekFrom, Write};
                let mut file =
                    open_existing_file_for_update_pinned(&root, &relative, &transcript_identity)?;
                validate_open_file_single_link(&file)?;
                if opened_file_identity(&file)? != transcript_file_identity {
                    return Err(lingxi_core::host::FsError::Io(
                        "session source identity changed during capture".into(),
                    )
                    .into());
                }
                let mut current = Vec::new();
                file.read_to_end(&mut current)
                    .map_err(|error| lingxi_core::host::FsError::Io(error.to_string()))?;
                if current != captured {
                    return Err(session::jsonl::TranscriptWriterError::Fs(
                        lingxi_core::host::FsError::Io("session changed during capture".into()),
                    ));
                }
                if current != repaired.as_bytes() {
                    // A torn suffix can only be truncated or completed with a
                    // newline. Repair the checked inode, never replace it.
                    if current.starts_with(repaired.as_bytes()) {
                        file.set_len(repaired.len() as u64)
                            .map_err(|error| lingxi_core::host::FsError::Io(error.to_string()))?;
                    } else if repaired.as_bytes().starts_with(&current) {
                        file.seek(SeekFrom::End(0))
                            .and_then(|_| file.write_all(&repaired.as_bytes()[current.len()..]))
                            .map_err(|error| lingxi_core::host::FsError::Io(error.to_string()))?;
                    } else {
                        return Err(lingxi_core::host::FsError::Io(
                            "invalid session suffix repair".into(),
                        )
                        .into());
                    }
                    file.sync_all()
                        .map_err(|error| lingxi_core::host::FsError::Io(error.to_string()))?;
                }
                let current_file = lingxi_core::host::rooted_fs::open_read_file_pinned(
                    &root,
                    &relative,
                    Some(&transcript_identity),
                )?;
                if opened_file_identity(&current_file)? != transcript_file_identity {
                    return Err(lingxi_core::host::FsError::Io(
                        "session source changed before mounting".into(),
                    )
                    .into());
                }
                Ok(())
            })
        })
        .await
        .map_err(|error| MobileBuildError::Orchestrator(error.to_string()))?
        .map_err(|error| MobileBuildError::Orchestrator(error.to_string()))?;
    }
    let _catalog_refresh = cfg.startup_catalog.as_ref().map(|source| source.prefetch());
    settings_commands::prepare_mobile_mcp_storage(&cfg.lingxi_home).map_err(|error| {
        MobileBuildError::Orchestrator(format!("MCP settings migration: {error}"))
    })?;
    // Resolve all platform handles before constructing or connecting the MCP
    // registry. This is intentionally a preflight boundary: an OAuth config
    // must be rejected before any remote dial (or plaintext credential access)
    // when the host did not provide encrypted storage.
    let http = platform.http();
    let clock = platform.clock();
    let fs = platform.filesystem();
    let host_fs = fs.host_filesystem().unwrap_or_else(|| fs.clone());
    let storage: Arc<dyn lingxi_core::host::SecureStorage> = platform
        .secure_storage()
        .unwrap_or_else(|| Arc::new(platform_posix_minimal::PlainTextSecureStorage::new()));
    let oauth_supported = lingxi_core::host::SecureStorage::is_encrypted(storage.as_ref());

    let projects_session_host = Arc::new(mcp::projects_session::ProjectsSessionHostContext::new(
        cfg.projects_session_startup_url.clone(),
    ));
    let remote_mcp = Arc::new(platform_common::RemoteMcpTransport::new());
    let mobile_mcp = Arc::new(MobileMcpTransport::new(remote_mcp));
    let mcp_auth_url = Arc::new(StdMutex::new(None::<String>));
    let mcp_auth_callback =
        mobile_mcp_oauth_authorization_callback(mcp_auth_url.clone(), platform.deep_link());
    let plugin_mcp_admission = mobile_plugin_mcp_admission(cfg.lingxi_home.clone(), cwd.clone());
    let mut mcp_registry = McpRegistry::with_raw_conn(
        mobile_mcp.clone() as Arc<dyn lingxi_core::host::McpTransport>,
        mobile_mcp.clone() as Arc<dyn RawConnectionProvider>,
    )
    .with_projects_session_host(projects_session_host.clone())
    .with_connection_admission(plugin_mcp_admission.clone())
    .with_plugin_mcp_admission(plugin_mcp_admission)
    .with_headers_helper_cwd(cwd.clone())
    .with_discovery_cache_store(mcp::DiscoveryCacheStore::new(
        cfg.lingxi_home.join("mcp-discovery-cache"),
    ));
    if oauth_supported {
        mcp_registry = mcp_registry.with_oauth(OAuthDeps {
            http: http.clone(),
            clock: clock.clone(),
            storage: storage.clone(),
            on_authorization_url: mcp_auth_callback,
            xaa_config: None,
        });
    }
    let mcp_registry = Arc::new(mcp_registry);
    // Subscribe before any server connects so initialization-time catalog
    // notifications are retained until the shared ToolRegistry is ready below.
    let mut mcp_catalog_changes = mcp_registry.subscribe_catalog_changes();
    // Keep iOS/Android MCP discovery on the same parser and precedence rules
    // as desktop. The app-private settings file is the mobile equivalent of
    // the user global config; `.mcp.json` remains project-scoped.
    let configured_mcp = if cfg.app_agent_host || cfg.scheduler_controller {
        Vec::new()
    } else {
        mobile_mcp_preflight(
            mcp::load_mcp_servers(
                &cwd.join(".mcp.json"),
                &cfg.lingxi_home.join("mcp-config.json"),
                &cwd,
            ),
            oauth_supported,
        )
    };
    // Keep the config-side policy declarations while startup connections are
    // driven through the guarded, nonblocking mobile reconciliation path.
    let configured_mcp_policy_rules: Vec<permission::PermissionRule> = configured_mcp
        .iter()
        .flat_map(|server| {
            permission::permission_rules_from_mcp_tool_policies(
                &server.name,
                &mcp::tool_policy::startup_permission_policies(server),
            )
        })
        .collect();
    let mcp_reload_generations = Arc::new(StdMutex::new(HashMap::new()));
    let startup_jobs: Vec<MobileMcpReloadJob> = configured_mcp
        .into_iter()
        .map(|config| {
            let name = config.name.clone();
            let (generation, _) =
                mobile_mcp_record_reload_intent(&mcp_reload_generations, &name, Some(&config));
            MobileMcpReloadJob::Connect {
                name,
                generation,
                desired: config,
                previous: None,
            }
        })
        .collect();
    // Remote startup, especially an interactive OAuth flow, may legitimately
    // wait for the user for several minutes. Never hold the mobile engine
    // constructor open for that interaction: configured MCP connections
    // continue on the owned runtime and publish their catalog through the
    // subscription below.
    let configured_mcp_registry = mcp_registry.clone();
    let startup_generations = mcp_reload_generations.clone();
    tokio::spawn(async move {
        futures_util::future::join_all(startup_jobs.into_iter().map(|job| {
            mobile_mcp_run_reload_job(
                job,
                configured_mcp_registry.clone(),
                startup_generations.clone(),
            )
        }))
        .await;
    });

    // (1) OS handles from the aggregate `Platform` (NOT a concrete posix type —
    //     the device supplies these; the host test supplies a portable shim).
    // The LIVE current-session uuid, updated on every New/Resume/Clear
    // retarget. Model input is never trusted for it.
    let active_session_uuid = Arc::new(std::sync::Mutex::new(main_session_uuid.clone()));
    let media_conversation_attachment = (!cfg.app_agent_host)
        .then(|| cfg.media_conversation_attachment.clone())
        .flatten();
    // Bind the host handle from the long-lived attachment, not a build-time
    // capability snapshot. Product providers/settings may be registered after
    // runtime construction; the tool schema and dispatch both query this same
    // attachment dynamically once the active session context is available.
    let can_handoff_media_conversation =
        media_agent_handoffs.is_some() && media_conversation_attachment.is_some();
    let media_agent_handoffs = media_agent_handoffs.unwrap_or_default();
    media_agent_handoffs.bind_session(active_session_uuid.clone());
    media_agent_handoffs.set_attachment(media_conversation_attachment);
    // The plans directory derivation is shared with the orchestrator's plan-mode
    // reminder rather than re-derived here, so the path the model is told to
    // write, the path the permission carve-out allows, and the path
    // `ExitPlanMode` reads back cannot diverge. Mobile sets no `plansDirectory`,
    // so the directory is the project-local default (`<cwd>/.lingxi/plans/`).
    // 2.1.266 `getPlanSlug`: the plan file is named by a random three-word slug
    // (`brave-quiet-otter.md`), re-rolled on collision, NOT by the session id.
    // A new session takes the unseeded form. Captured-session restore replaces
    // this shared identity with the persisted slug before startup hooks run.
    let plans_dir = orchestrator::ConversationOrchestrator::plans_dir(&cwd, None);
    let plan_files = Arc::new(permission::plan_files::PlanFileMatcher::with_identity(
        permission::plan_files::PlanFileIdentity {
            slug: lingxi_core::host::plan_slug::generate_slug(None, &|candidate| {
                lingxi_core::host::plan_slug::slug_taken_in(&plans_dir, candidate)
            }),
            plans_dir: plans_dir.clone(),
            // `ZUe()` — LingXi ships no workshop skill.
            workshop_enabled: false,
        },
    ));
    let session_writer = Arc::new(
        session::jsonl::writer::JsonlWriter::new(transcript_path.clone(), host_fs.clone())
            .with_durable_lock(transcript_authority),
    );
    if !cfg.app_agent_host && !cfg.scheduler_controller {
        let file_authority = initial_session
            .as_ref()
            .map(|initial| {
                session::jsonl::writer::TranscriptFileAuthority::from_capture(
                    initial.transcript_root.clone(),
                    initial.transcript_relative.clone(),
                    initial.transcript_identity,
                    initial.transcript_file_identity,
                )
            })
            .transpose()
            .map_err(|error| {
                MobileBuildError::Orchestrator(format!("transcript authority: {error}"))
            })?;
        if let (Some(initial), Some(authority)) = (&initial_session, &file_authority) {
            session_writer
                .bootstrap_session_message_identity_snapshot_with_source_authority(
                    &transcript_path,
                    authority,
                    initial.source.as_bytes(),
                )
                .await
                .map_err(|error| {
                    MobileBuildError::Orchestrator(format!("transcript identity: {error}"))
                })?;
        }
        session_writer
            .activate_session_target_with_authority(
                main_session_id,
                transcript_path.clone(),
                logical_cwd.clone(),
                file_authority,
            )
            .map_err(|error| {
                MobileBuildError::Orchestrator(format!("transcript activation: {error}"))
            })?;
        if let Some(initial) = &initial_session {
            session_writer.install_session_metadata_source(
                &main_session_uuid,
                &initial.replayed.transcript_metadata,
            );
        } else {
            // Publish immutable ownership before the empty-session anchor.
            session_writer
                .initialize_fixed_session_mode(&main_session_uuid, cfg.session_mode, 0)
                .await
                .map_err(|error| {
                    MobileBuildError::Orchestrator(format!("session mode: {error}"))
                })?;
            session_writer
                .append_mobile_empty_session(
                    &main_session_uuid,
                    "新对话",
                    &logical_cwd.to_string_lossy(),
                )
                .await
                .map_err(|error| {
                    MobileBuildError::Orchestrator(format!("session anchor: {error}"))
                })?;
        }
    }
    let mobile_linux = platform.mobile_linux();
    let mobile_linux_capability = match mobile_linux.as_ref() {
        Some(runtime) => Some(runtime.probe_capability().await),
        None => None,
    };
    let process = platform.process();
    let sandbox = platform.sandbox();
    let worktree = platform.worktree();
    // Each account credential read uses the native store or an explicit host injection.
    let credentials = Arc::new(CredentialManager::new(
        storage.clone(),
        clock.clone(),
        http.clone(),
    ));
    let llm_transport: Arc<dyn Transport> = Arc::new(
        platform_common::provider_transport()
            .map_err(|e| MobileBuildError::ApiBase(e.to_string()))?,
    );
    let openai_oauth_config = OpenAiOAuthConfig::default();
    let openai_oauth_handle = Arc::new(
        openai_oauth::AccountOAuthClient::new(openai_oauth_config.clone(), llm_transport.clone())
            .with_clock(clock.clone()),
    );
    // Audit fix (telemetry parity): ONE shared AnalyticsBus drives the whole
    // pipeline — the `ApiService` (so `tengu_api_*` events are not dropped), the
    // tool context (`tool_ctx.bus`), and the orchestrator (`.with_analytics_bus`)
    // — instead of the prior split where a private bus served only the tools and
    // the ApiService got `None`. Mirrors the desktop root's single logEvent sink.
    let analytics_bus = Arc::new(telemetry::AnalyticsBus::with_default_sink());

    // Model networking is owned by the shared SDK.
    //
    //      Phase 2a-mobile: assemble the FULL multi-provider client config
    //      (Anthropic + builtin catalog presets + settings `providers`) + chains
    //      + credential sources + pricing catalog via `provider_config::assemble`,
    //      mirroring `harness_runtime::desktop::build`. Restored OAuth sessions are wired
    //      through the provider credential ids below. Anthropic's API-key flag
    //      intentionally remains true when both credentials exist because the
    //      shared assembler gives API Key precedence over OAuth.
    let has_api_key = false;
    let has_anthropic_oauth = false;
    let effective_settings = super::provider_services::mobile_effective_settings(&cfg)
        .map_err(|error| MobileBuildError::Orchestrator(format!("provider settings: {error}")))?;
    let auto_memory_directory_setting =
        effective_settings.auto_memory_directory(cfg.workspace_trusted);
    let provider_settings = super::provider_services::mobile_provider_settings_from_layered(
        &cfg,
        effective_settings.settings,
    )
    .map_err(|error| MobileBuildError::Orchestrator(format!("provider settings: {error}")))?;
    let vision_delegation_enabled = provider_settings
        .vision_delegation_enabled
        .unwrap_or(cfg.vision_delegation_enabled);
    let provider_region = match provider_settings.provider_region.unwrap_or_default() {
        lingxi_core::settings::ProviderRegion::ChinaMainland => llm_runtime::Region::ChinaMainland,
        lingxi_core::settings::ProviderRegion::International => llm_runtime::Region::International,
    };
    let official_catalog = match &cfg.startup_catalog {
        Some(source) => Some((*source.load().await).clone()),
        None => None,
    };
    let provider_catalog = official_catalog
        .as_ref()
        .map(|catalog| provider_catalog_from_profiles(catalog.providers.clone()))
        .unwrap_or_else(builtin_provider_catalog);
    let catalog_inputs = provider_config::AssembleInputs {
        official_catalog,
        anthropic_api_base: cfg.api_base.clone(),
        anthropic_models: anthropic_models(&cfg.default_model),
        anthropic_has_api_key: has_api_key,
        anthropic_has_oauth: has_anthropic_oauth,
        user_providers: provider_settings.providers.unwrap_or_default(),
        routing: provider_settings.routing.clone(),
    };
    let mut assembled =
        provider_config::assemble_for_region(catalog_inputs.clone(), provider_region);
    let provider_account_catalog = crate::provider_accounts::ProviderAccountCatalog::new(
        catalog_inputs.clone(),
        provider_region,
        cfg.startup_catalog.clone(),
        super::provider_services::mobile_enabled_profiles(provider_settings.routing.as_ref()),
    );

    let account_snapshot = crate::account_pool_store::load_native_account_snapshot(
        cfg.lingxi_home.clone(),
        credentials.clone(),
    )
    .await
    .map_err(MobileBuildError::ApiBase)?;
    let full_provider_model_catalog =
        provider_model_catalog_from_listings(&model_listings(&assembled.client_config.providers));
    apply_mobile_profile_allowlist(&mut assembled, provider_settings.routing.as_ref());
    let account_pool = crate::account_pool_store::assemble_pool(
        &mut assembled,
        account_snapshot,
        cfg.lingxi_home.clone(),
    )
    .map_err(MobileBuildError::ApiBase)?;
    for w in &assembled.warnings {
        tracing::warn!(warning = %w, "provider-config assembly (mobile)");
    }

    // TPM-C (mobile): resolve an optional `profile/model` qualifier in the
    // configured default_model so a shared id routes deterministically on the
    // first turn (mirror of harness-runtime::desktop). Must run while
    // `assembled.client_config.providers` is still owned (before `from_config`
    // moves it). `display_model`/`provider_label` are immaterial to parsing, so
    // we reuse `request_model` / the profile name for both fields.
    let default_listings = model_listings(&assembled.client_config.providers);
    let interactive_launch = mobile_launch_is_interactive(cfg.host_environment.as_ref());
    let saved_model = interactive_launch
        .then(|| model_preference::load(&cfg.lingxi_home))
        .flatten();
    let saved_fast_mode = interactive_launch
        .then(|| fast_mode_preference::load(&cfg.lingxi_home))
        .flatten();
    let (default_model_id, default_model_profile) = saved_model
        .as_deref()
        .and_then(|model| model_preference::resolve(model, &default_listings))
        .unwrap_or_else(|| resolve_default_model_ref(&cfg.default_model, &default_listings));
    let profile_auto_mode_provider: std::collections::BTreeMap<String, String> = assembled
        .client_config
        .providers
        .iter()
        .map(|profile| {
            let provider = match &profile.provider_id {
                llm_runtime::ProviderId::AnthropicFirstParty => "firstParty",
                llm_runtime::ProviderId::BedrockClaude => "anthropicAws",
                llm_runtime::ProviderId::VertexClaude => "vertex",
                llm_runtime::ProviderId::FoundryClaude => "foundry",
                _ => "other",
            };
            (profile.profile_name.clone(), provider.to_string())
        })
        .collect();
    let model_resolution_client_config = assembled.client_config.clone();
    let mut client = ModelRuntime::from_config(assembled.client_config)
        .map_err(|e| MobileBuildError::ApiBase(format!("llm-runtime config: {e}")))?;
    if let Some(source) = &cfg.startup_catalog {
        client = client
            .with_catalog_source(source.runtime_source(catalog_inputs.clone(), provider_region));
    }
    let composite = provider_config::MultiCredentialProvider::new(credentials.clone())
        .with_account_version_root(cfg.lingxi_home.clone())
        .with_account_directory(account_pool.directory());
    let account_store = Arc::new(
        crate::provider_accounts::ProviderAccountStore::new(
            cfg.lingxi_home.clone(),
            account_pool.snapshot().store_scope,
            credentials.clone(),
        )
        .with_catalog(provider_account_catalog.clone()),
    );
    let account_authority = Arc::new(crate::provider_accounts::AccountOAuthCoordinator::new(
        account_store,
        openai_oauth_handle.clone(),
    ));
    if !credentials.has_account_credential_refresher() {
        credentials.set_account_credential_refresher(account_authority.clone());
    }
    client = client.with_credential_provider(crate::credential_provider::with_token_exchange(
        Arc::new(composite),
        llm_transport.clone(),
    ));
    let (client, account_runtime) =
        crate::account_pool_store::attach_mobile_account_runtime(client, account_pool);
    let llm_runtime = Arc::new(client);
    let model_resolution_context_provider: Arc<
        dyn agent::model_resolution::ModelResolutionContextProvider,
    > = Arc::new(
        crate::model_resolution::RuntimeModelResolutionProvider::new(
            llm_runtime.clone(),
            &model_resolution_client_config,
        ),
    );
    let (resolved_default_model, default_model_profile, boot_auto_mode_provider) =
        if default_listings.is_empty() {
            // A fail-closed mobile allowlist can intentionally leave this
            // engine with no live route. Keep the configured model reference
            // as an inert initial selection so the host can still expose the
            // region-filtered catalog and let the user configure a provider.
            // In particular, do not restore a disabled saved model, attach a
            // disabled profile, or create a synthetic route just to satisfy
            // boot-time model resolution. "other" is only the Auto-mode
            // capability class for an unresolved route; it adds no provider.
            (default_model_id.clone(), None, "other".to_string())
        } else {
            let boot_model_resolution_context = model_resolution_context_provider
                .context_for_route(&default_model_id, default_model_profile.as_deref())
                .map_err(|error| {
                    MobileBuildError::ApiBase(format!("default model route: {error}"))
                })?;
            let resolved_default_model = agent::model_resolution::resolve_user_specified_model(
                &default_model_id,
                &boot_model_resolution_context,
            )
            .map_err(|error| {
                MobileBuildError::ApiBase(format!("model alias resolution: {error}"))
            })?;
            let default_model_profile = boot_model_resolution_context.route.profile.clone();
            let boot_auto_mode_provider = default_model_profile
                .as_deref()
                .and_then(|profile| profile_auto_mode_provider.get(profile))
                .cloned()
                .ok_or_else(|| {
                    MobileBuildError::ApiBase("default route provider is unresolved".into())
                })?;
            (
                resolved_default_model,
                default_model_profile,
                boot_auto_mode_provider,
            )
        };

    // No live subscription slot on mobile (no OAuth profile fetch) — static state stands.
    let subscriber_state = SubscriberState {
        is_subscriber: false,
        is_enterprise: false,
    };

    // 3c-T3: build the cost estimator from the assembled pricing catalog so
    // LlmResponse.cost is populated on every successful decode. The catalog
    // already carries the built-in reference tiers + non-Anthropic preset rows +
    // any settings per-profile pricing overrides folded in by `assemble`. Unpriced
    // / unknown models leave cost = None (never an error).
    let cost_estimator = {
        use llm_runtime::{CostEstimator, PricingPolicy};
        use orchestrator::cost_wiring::llm_catalog_from_cost;
        let llm_cat = llm_catalog_from_cost(&assembled.pricing);
        Arc::new(CostEstimator::new(llm_cat, PricingPolicy::MarkUnestimated))
    };

    // Audit #15: session CostTracker (desktop parity). The `cost_estimator` above
    // populates per-response `LlmResponse.cost`; the CostTracker accumulates the
    // running SESSION total the orchestrator records each turn. The persist
    // channel is DRAINED by a spawned recv-loop that discards each `CostState` —
    // byte-for-byte mirroring harness-runtime::desktop (which also just drains it): mobile
    // has no on-disk cost persistence / `/cost` UI consumer yet, but wiring the
    // tracker keeps the accounting path 1:1 with desktop. Bind it to the
    // same boot session id as the orchestrator; clear/resume then switch the
    // active projection while late Fusion views retain their origin.
    let app_agent_pricing = Arc::new(assembled.pricing);
    let cost_tracker = {
        let (cost_persist_tx, mut cost_persist_rx) = tokio::sync::mpsc::channel(64);
        tokio::spawn(async move { while cost_persist_rx.recv().await.is_some() {} });
        Arc::new(cost::CostTracker::new(
            main_session_id,
            app_agent_pricing.clone(),
            cost_persist_tx,
        ))
    };
    let api_calls_recorded = Arc::new(std::sync::atomic::AtomicU32::new(0));

    // Retry override → main's scalar settings_max_retries / settings_backoff_ms.
    let settings_max_retries = assembled.chains.retry.as_ref().map(|r| r.max_retries());
    let settings_backoff_ms = assembled.chains.retry.as_ref().map(|r| r.backoff_ms);

    // ONE adapter implements BOTH `OrchestratorApiClient` (batched) and
    // `StreamingApiClient` (the streaming turn path the mobile transport always
    // drives). Production wires it for both paths; a test may substitute the
    // streaming side via `streaming_override` (plan F3-06). Mobile is NOT a
    // subscriber (`SubscriberState::default()` — api-key-only inference), and
    // binds no live subscription slot / availability map / CostTracker (out of
    // scope; mobile parity did not).
    let audio_services = llm_runtime
        .provider_services(provider_region, llm_transport.clone())
        .map_err(|error| {
            MobileBuildError::ApiBase(format!("audio service configuration: {error}"))
        })?;
    let audio_credential_ids = assembled
        .credential_sources
        .iter()
        .map(|source| (source.profile_name.clone(), source.credential_id.clone()))
        .collect();
    let user_agent_environment = UserAgentEnv::from_process_env();
    let memory_sdk_entrypoint = matches!(
        user_agent_environment.entrypoint.as_deref(),
        Some("sdk-ts" | "sdk-py" | "sdk-cli")
    );
    let api_service = Arc::new(
        llm_runtime::ApiService::new_with_routing(
            llm_runtime,
            llm_transport,
            subscriber_state,
            user_agent_environment,
            env!("CARGO_PKG_VERSION"),
            Some(analytics_bus.clone()), // audit fix: API events share the one bus
            None,
            Some(cost_estimator),
            Default::default(),
            settings_max_retries,
            settings_backoff_ms,
        )
        .with_configured_fallbacks(assembled.chains.fallback_overrides())
        .with_fast_policy_source({
            let home = cfg.lingxi_home.clone();
            Arc::new(move || crate::fast_settings::policy(&home, None, &[]).map_err(Into::into))
        })
        .with_interactive_session(interactive_launch)
        .with_effort_table_options(crate::effort_settings::table_options(&cfg.lingxi_home))
        .with_effort_settings_source({
            let effort_cfg = cfg.clone();
            Arc::new(move || {
                super::provider_services::mobile_effective_settings(&effort_cfg)
                    .map(|settings| settings.effort_layers)
            })
        })
        .map_err(|error| {
            MobileBuildError::Orchestrator(format!(
                "settings source failed: {}",
                error
                    .diagnostic_projection()
                    .to_json_string()
                    .expect("settings diagnostic is valid JSON")
            ))
        })?
        .with_prompt_cache_ttl_settings_source({
            let cache_cfg = cfg.clone();
            Arc::new(move || {
                super::provider_services::mobile_effective_settings(&cache_cfg)
                    .map(|settings| settings.settings.prompt_cache_ttl_settings())
            })
        }),
    );
    let fast_flag = Arc::new(AtomicBool::new(saved_fast_mode.unwrap_or(false)));
    let provider_adapter = Arc::new(
        ProviderApiAdapter::new(api_service.clone())
            .with_route_refusal_api_text_facts(interactive_launch)
            .with_fast_mode(fast_flag.clone()),
    );
    let api_client: Arc<dyn OrchestratorApiClient> = provider_adapter.clone();
    let streaming_api: Arc<dyn StreamingApiClient> =
        streaming_override.unwrap_or(provider_adapter.clone() as Arc<dyn StreamingApiClient>);
    // `/login` remains the Anthropic trait-shaped command. Provider settings
    // use `oauth` above so ChatGPT's account-shaped identity stays separate.

    // (4) Orchestrator config from `cfg` (was a host env/arg read).
    let persisted_reasoning_selection =
        command_api::builtins::effort::load_reasoning_default_selection_at(
            &cfg.lingxi_home.join("settings.json"),
        );
    let mut orch_cfg = OrchestratorConfig::default();
    orch_cfg.plan_files = Some(plan_files.clone());
    orch_cfg.model_catalog_restriction =
        llm_runtime::model::allowlist::catalog_restriction_from_settings(
            true,
            provider_settings.available_models.clone(),
        );
    orch_cfg.output_style = provider_settings.output_style.clone();
    orch_cfg.language = provider_settings.language.clone();
    orch_cfg.output_style_dirs = vec![
        cfg.lingxi_home.join("output-styles"),
        cfg.cwd.join(branding::DOT_DIR).join("output-styles"),
    ];
    lingxi_core::host::session_flags::set_show_thinking_summaries(
        provider_settings.show_thinking_summaries.unwrap_or(false),
    );
    lingxi_core::host::session_flags::set_task_output_max_chars(
        provider_settings.task_output_max_chars,
    );
    lingxi_core::host::session_flags::set_bash_output_max_chars(
        provider_settings.bash_output_max_chars,
    );
    // `settings.attribution` / `settings.includeCoAuthoredBy` — the git
    // attribution trailers, published at boot beside the output caps.
    let attribution: (
        Option<lingxi_core::types::utf16_json::Utf16JsonProjection>,
        Option<lingxi_core::types::utf16_json::Utf16JsonProjection>,
    ) = (
        provider_settings
            .attribution
            .as_ref()
            .and_then(|a| a.commit.clone()),
        provider_settings
            .attribution
            .as_ref()
            .and_then(|a| a.pr.clone()),
    );
    lingxi_core::host::session_flags::set_attribution(attribution.0, attribution.1);
    lingxi_core::host::session_flags::set_include_co_authored_by(
        provider_settings.include_co_authored_by,
    );
    lingxi_core::host::session_flags::set_include_git_instructions(
        provider_settings.include_git_instructions,
    );
    // Mobile is a transport host, not the CLI REPL. Keep main-query telemetry
    // on Claude Code's SDK source and never mark it as `--print`.
    orch_cfg.query_source = orchestrator::QUERY_SOURCE_SDK.to_string();
    orch_cfg.print = false;
    orch_cfg.is_tty = false;
    // TPM-C: use the bare id produced by parse_model_ref (strips a profile/
    // prefix when present, passes through unchanged for bare ids).
    orch_cfg.model.clone_from(&default_model_id);
    // Foreground mobile hosts have a live chat UI, so interactive launches
    // follow interactive semantics on BOTH axes the orchestrator distinguishes:
    // - `interactive_permissions` feeds the main loop's per-tool-call
    //   `is_non_interactive_session` (turn_loop's ToolUseContext options) —
    //   the gate `AskUserQuestion` checks before forwarding to the mounted
    //   questionnaire card. The default (`false`) made the tool refuse with
    //   "no live prompt UI" even though the card was wired. Permission asks
    //   themselves already forward through the adapter gate, which is exactly
    //   what this flag asserts a host can do.
    // - `interactive_session` is published by `ConversationOrchestrator::new`
    //   to the PROCESS-global session flag prompt builders read. This one
    //   constructor also serves the cron-fired throwaway runtime, so it must
    //   retain the mobile process's interactive value. The typed runtime
    //   environment independently suppresses interactive prompt guidance for
    //   scheduled-headless sessions without poisoning the live conversation.
    // A session without a prompt transport stays safe regardless of both
    // flags: its registry has no ask resolver (`ask_user_question_tx: None`
    // ⇒ `DefaultTimeoutResolver` refuses) and cron's permission sink
    // auto-denies.
    orch_cfg.interactive_session = true;
    orch_cfg.interactive_permissions = interactive_launch;

    // (5) Connection-scoped sinks — the mobile transport's analog of the
    //     bridge-server's WS writer:
    //     - the `listener` becomes the `ClientEventSink` (via `ListenerSink`)
    //       the `AdapterOutputStream` pushes turn events to;
    //     - the `permission_sink` receives the gate's outbound requests.
    //     Mobile binds the `AdapterPermissionGate` (no always-allow mode), then
    //     wraps it with a local `PolicyPermissionGate` so the core policy binds.
    let event_sink = ListenerSink::arc(listener.clone());
    let message_output = AdapterOutputStream::new(event_sink.clone());
    let output: Arc<dyn OutputStream> = Arc::new(message_output.clone());
    api_service.set_account_routing_reporter(Arc::new(
        crate::account_pool_store::OutputAccountRoutingReporter(output.clone()),
    ));

    // (3c) No `.with_persist` on mobile: a device session has no project
    // `.lingxi/settings.local.json` convention to write back to, so AllowAlways
    // stays session-only here (the desktop transport gate persists; this does not).
    let adapter_gate =
        Arc::new(AdapterPermissionGate::new(permission_sink).with_event_sink(event_sink.clone()));
    if !cfg.app_agent_host && !cfg.scheduler_controller {
        if let Err(error) = session::jsonl::activity::source_id(&cfg.lingxi_home) {
            tracing::warn!(%error, "Could not initialize local inbox source");
        }
        adapter_gate.bind_inbox(&session_writer);
    }
    adapter_gate.set_session_id(Some(main_session_uuid.clone()));
    // Wrap the adapter gate with a local `PolicyPermissionGate` so the CORE
    // allow/deny/ask/defaultMode semantics bind on mobile too — claude-code
    // enforces ONE core policy on every host, not "the remote client is the
    // enforcement". The adapter gate stays the Ask-delegation transport: an
    // unresolved mutating Ask still forwards to the remote client, but local deny/
    // allow rules + defaultMode are honored regardless of what the client
    // replicates. Rules are loaded from the SAME project + user settings.json the
    // hook loader reads below (dedup-aware: on mobile `lingxi_home` can equal
    // `<cwd>/.claude`, so a colliding path is read once to avoid doubling rules).
    // Read(deny) → Grep/Glob search-exclude globs, resolved from the policy below
    // (empty when no Read-deny rule ⇒ unchanged default).
    let read_deny_exclude_globs: Vec<String>;
    // (P2-14) `settings.skipWebFetchPreflight` → WebFetch skips the domain-blocklist
    // preflight. Mobile has no `lingxi_core::settings::Settings::load` seam (no `engine`
    // dep), so it reads the key directly from the SAME settings.json tiers the perms
    // loop below reads, scalar-override (later tier wins). `false` by default.
    let mut skip_web_fetch_preflight = false;
    // (M-15) `settings.askUserQuestionTimeout` (`60s`/`5m`/`10m`/`never`) → the
    // AskUserQuestion resolver idle window. Read from the SAME settings.json tiers
    // as the perms loop below, scalar-override (later tier wins). `None` by default
    // (⇒ `never`, block on the user). Parsed into `AskUserQuestionTimeout` at
    // `tool_ui` registration.
    let mut ask_user_question_timeout: Option<String> = None;
    // (M-03) `settings.disableAgentView` → the agent-view fork/subtask surface is
    // disabled exactly like `CLAUDE_CODE_DISABLE_AGENT_VIEW=1` (binary `I2i()`).
    // Read from the SAME settings.json tiers as the perms loop below,
    // scalar-override (later tier wins). `false` by default (agent view enabled;
    // the env half still applies independently). Threaded into
    // `register_core_batch_8` via `lingxi_core::host::agent_view::is_enabled_with_setting`.
    let mut disable_agent_view = false;
    // `agentPushNotifEnabled` scalar override (user → project → local). The
    // feature flag is checked independently by the cron/tool consumers.
    let mut agent_push_notif_enabled = false;
    // `taskOutputMaxChars` scalar override (user → project → local). Absent
    // leaves `TASK_MAX_OUTPUT_LENGTH` in charge; `tool_task` applies the
    // oracle's 4_000..=128_000 clamp when it reads this.
    let mut task_output_max_chars: Option<u32> = None;
    // `workflowSizeGuideline` scalar override (user → project → local). Absent
    // stays at Claude Code's built-in medium default; an explicit "medium"
    // remains explicit (is_default = false).
    let mut workflow_size_guideline = tool_workflow::WorkflowSizeGuideline::Medium;
    let mut workflow_size_guideline_is_default = true;
    // `enableWorkflows` scalar override (user → project → local). Absent stays
    // enabled, matching Claude Code's default-on session gate when no launch /
    // experiment policy disables it.
    let mut workflow_session_enabled = true;
    // Scalar override across the admitted user → project → local tiers.
    let mut disable_bundled_skills = false;
    // (#3 shell-expansion) Capture the boot `Arc<PermissionPolicy>` before it is
    // consumed by `PolicyPermissionGate::new`, so `tool_ctx.permission_policy`
    // shares the SAME base policy the model-facing gate enforces (the prompt
    // shell-expansion provider reads it as the base for embedded `!`cmd`` bodies).
    let boot_permission_policy: Option<Arc<permission::PermissionPolicy>>;
    // H-CHG-02: capture the enforcing gate's set-once LIVE-model cell (cycle-break),
    // filled once the orchestrator (owner of the live `session.model`) exists, so
    // the live `set_permission_mode` auto gate evaluates `dUe(wi())` against the
    // CURRENT model — mirrors the desktop composition root.
    let loop_classifier_cell;
    let live_model_provider_cell: Option<Arc<std::sync::OnceLock<permission::LiveModelProvider>>>;
    // Published after settings + the auto availability gate resolve.  The
    // value is reused by subagent/workflow composition and the tool context
    // so every surface reports the same effective mode.
    let resolved_permission_mode;
    let legacy_plan_default;
    // (2.1.263 `bs(Rn)`) Spawn-time bypass clamps for subagent definitions,
    // published from the settings fold below like `resolved_permission_mode`.
    // `restricted` is always false on mobile: there is no `--restricted` flag.
    // `confined` is read ONCE here rather than inside the clamp — a gate that
    // reads `CLAUDE_CODE_EVAL_CONFINED` itself makes a parallel suite flaky.
    let mut subagent_bypass_gates = agent::permission_mode::SpawnBypassGates {
        confined: lingxi_core::host::env::is_eval_confined_session(),
        bypass_disabled: false,
        restricted: false,
    };
    let mut requested_permission_mode;
    // ONE derivation of the (host, guest) workspace pairing. `model_cwd` below
    // is rebuilt from THIS binding rather than re-scanning the mount table —
    // two derivations of one root is exactly how the guest/host split forked
    // in the first place.
    let mobile_linux_mounts = mobile_linux
        .as_ref()
        .map(|runtime| runtime.current_mounts())
        .unwrap_or_default();
    // GUEST-COORD: the permission roots must anchor on the workspace the model
    // actually writes into. Uniqueness is a SECURITY precondition once the
    // permission root rides on this — the iOS bridge appends requested mounts
    // with their own `purpose` verbatim, so a second Workspace mount is
    // reachable and a bare `.find()` would silently take table order. With 0 or
    // >1 we keep the engine cwd, i.e. today's behavior.
    let workspace_mounts: Vec<_> = mobile_linux_mounts
        .iter()
        .filter(|m| matches!(m.purpose, mobile_linux_api::MountPurpose::Workspace))
        .collect();
    // THE workspace mount, chosen once. `model_cwd` below reuses this instead
    // of running its own `.find()`: a bare `.find()` takes table order, so with
    // two Workspace mounts the permission root and the model-visible cwd could
    // bind to different ones and the prompt-per-write bug would return
    // silently. Two derivations of one root is how the guest/host split forked.
    let workspace_mount = match workspace_mounts.as_slice() {
        [mount] => Some(*mount),
        _ => None,
    };
    let live_session_cwd = Arc::new(std::sync::OnceLock::<Arc<tool_api::SessionCwd>>::new());
    let permission_cwd = if cfg
        .cwd
        .starts_with(branding::workspace_home(&cfg.lingxi_home).join("cron"))
        || is_bound_mode_default_cwd(&cfg, &cwd)
    {
        cwd.clone()
    } else {
        match workspace_mounts.as_slice() {
            [mount] => {
                // BOTH sides must be canonicalized or the containment tests below
                // compare different spellings of the same directory. `cfg.cwd`
                // arrives from Swift without `resolvingSymlinksInPath()`, so on
                // device it can read `/var/mobile/...` while the mount canonicalizes
                // to `/private/var/mobile/...`. `Path::starts_with` is
                // component-wise, so the very first component already differs, all
                // three tests go false, and a NESTED pair takes the disjoint arm —
                // re-rooting the permission root upward (the case the comment below
                // says must be refused) and turning
                // the profile no longer recognising `roots.cwd`, which disables
                // `denies_host_owned_for_workspace` and `escapes_workspace`
                // outright.
                // Canonical forms are used ONLY to decide. BOTH returned values are
                // raw, and that is load-bearing: `translate_model_path` resolves a
                // guest path to `mount.host_path.join(rest)` with NO
                // canonicalization (`mobile_linux_api::find_guest_mount` is
                // pure path math). Returning the canonicalized spelling here would
                // leave `FsRoots.cwd` as `/private/var/...` while every translated
                // path arrives as `/var/...`; `path_matches_rule_pattern`
                // relativizes component-wise, so the first component would differ
                // and EVERY rule would miss — the guest/host fix would be inert in
                // exactly the disjoint case it exists for.
                let host_canon = std::fs::canonicalize(&mount.host_path)
                    .unwrap_or_else(|_| mount.host_path.clone());
                let cwd_canon = std::fs::canonicalize(&cwd).unwrap_or_else(|_| cwd.clone());
                // Which root the rules resolve against.
                //
                // A WIDER root is not "more deny coverage": the workspace write
                // guards are all-or-nothing on the profile recognising
                // `roots.cwd`. Widening turns them OFF.
                if cwd_canon == host_canon {
                    // Identical — cwd already IS the workspace. No-op.
                    cwd.clone()
                } else if cwd_canon.starts_with(&host_canon) {
                    // cwd is INSIDE the mount. Re-rooting would move the rule root
                    // UPWARD, widening every `./**` pattern. Keep the narrower cwd.
                    cwd.clone()
                } else {
                    // Either disjoint (the `.global` sibling case the on-device
                    // diagnostic printed) or cwd is an ANCESTOR of the mount. Both
                    // re-root onto the workspace: it is the directory the model
                    // actually writes into, and it is the only spelling under which
                    // the workspace guards engage at all.
                    mount.host_path.clone()
                }
            }
            _ => cwd.clone(),
        }
    };

    let (perms, permission_policy_gate): (
        Arc<dyn PermissionGate>,
        Arc<permission::PolicyPermissionGate>,
    ) = {
        let mut rules = Vec::new();
        rules.extend(configured_mcp_policy_rules.iter().cloned());
        // Auto is the built-in default.  `apply_auto_mode_gate` below retains
        // the existing safety downgrade for unsupported models/providers or
        // disabled auto mode.
        let mut mode = PermissionMode::Auto;
        // Audit fix (#1): the project/enterprise bypassPermissions KILLSWITCH
        // (`disableBypassPermissionsMode`), sticky across tiers — mirrors desktop
        // (harness-runtime::desktop sets `policy.bypass_killswitch_active`). Without it a
        // settings `defaultMode:bypassPermissions` becomes an unguarded allow-all
        // on mobile, which has no interactive bypass-safety guard either.
        let mut bypass_disabled = false;
        // Auto-mode killswitch (`Bpa()`), sticky across tiers — mirrors desktop
        // (`policy.auto_mode_disabled`). Feeds both the boot mode-load downgrade
        // and the live `set_permission_mode` auto rejection.
        let mut auto_mode_disabled = false;
        // Audit fix (#12): `permissions.additionalDirectories`, unioned across
        // tiers, so an AcceptEdits write under a settings-declared extra dir
        // auto-allows (mirrors desktop's `.with_working_dirs`); empty ⇒ unchanged.
        let mut additional_working_dirs = permission::working_dirs::AdditionalWorkingDirs::new();
        // Sticky OR of `permissions.blockReadsOutsideWorkingDirectories` across tiers.
        let mut block_reads_outside_working_directories = false;
        let proj = cwd.join(branding::DOT_DIR).join("settings.json");
        let user = cfg.lingxi_home.join("settings.json");
        // Audit fix (#6): also read the LocalSettings tier (`settings.local.json`),
        // LAST so its rules/defaultMode win — mirrors desktop. Mobile does not
        // PERSIST to it (no `.with_persist`), but a synced/checked-in
        // settings.local.json's deny/allow rules + defaultMode are now honored.
        let classifier_user_path = user.clone();
        let classifier_user_enabled = user != proj;
        let classifier_settings_provider: Arc<
            dyn Fn() -> Option<
                    lingxi_core::host::permission_gate::PermissionClassifierAutoModeSettings,
                > + Send
                + Sync,
        > = Arc::new(move || {
            if !classifier_user_enabled {
                return Some(Default::default());
            }
            let raw = permission::auto_mode_io::secure_read_capped(
                &classifier_user_path,
                1_048_576,
                false,
            )?;
            permission::classifier_settings::merge_trusted_auto_mode_settings(&[raw])
        });
        let classifier_settings = classifier_settings_provider();
        let local = cwd.join(branding::DOT_DIR).join("settings.local.json");
        let mut sources: Vec<(std::path::PathBuf, permission::PermissionRuleSource)> = Vec::new();
        if user != proj {
            sources.push((
                user,
                permission::PermissionRuleSource::Settings(lingxi_core::types::SettingsScope::User),
            ));
        }
        sources.push((
            proj,
            permission::PermissionRuleSource::Settings(lingxi_core::types::SettingsScope::Project),
        ));
        // `settings.local.json` is a distinct filename from both `settings.json`
        // paths, so it never collides with the dedup above — always read it last.
        sources.push((
            local,
            permission::PermissionRuleSource::Settings(lingxi_core::types::SettingsScope::Local),
        ));
        for (path, source) in sources {
            if let Ok(raw) = tokio::fs::read_to_string(&path).await {
                match permission::permission_rules_from_settings_json(&raw, source) {
                    Ok(mut r) => rules.append(&mut r),
                    Err(e) => tracing::warn!(
                        error = %e,
                        path = %path.display(),
                        "engine-mobile: skipping malformed settings permissions"
                    ),
                }
                if let Some(m) = permission::default_mode_from_settings_json(&raw) {
                    // Repo-controlled project/local settings may select a
                    // restrictive mode, but cannot promote a session into
                    // classifier-driven auto mode.  User settings are the
                    // trusted mobile tier for that promotion.
                    if m != PermissionMode::Auto
                        || source
                            == permission::PermissionRuleSource::Settings(
                                lingxi_core::types::SettingsScope::User,
                            )
                    {
                        mode = m; // local settings read last → scalar modes win
                    } else {
                        tracing::warn!(
                            source = ?source,
                            "settings defaultMode \"auto\" ignored in an untrusted project/local tier"
                        );
                    }
                }
                if permission::bypass_permissions_disabled_from_settings_json(&raw) {
                    bypass_disabled = true; // sticky: any tier disabling wins
                }
                if permission::auto_mode_disabled_from_settings_json(&raw) {
                    auto_mode_disabled = true; // sticky: any tier disabling wins (Bpa)
                }
                // (P2-14) Scalar-override: a tier that declares the key overrides
                // (sources are ordered user → project → local, so local wins).
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
                    if let Some(b) = v
                        .get("skipWebFetchPreflight")
                        .and_then(serde_json::Value::as_bool)
                    {
                        skip_web_fetch_preflight = b;
                    }
                    // (M-15) Scalar-override: a tier that declares the key overrides
                    // (user → project → local, so local wins).
                    if let Some(s) = v
                        .get("askUserQuestionTimeout")
                        .and_then(serde_json::Value::as_str)
                    {
                        ask_user_question_timeout = Some(s.to_string());
                    }
                    // (M-03) Scalar-override: a tier that declares the key
                    // overrides (user → project → local, so local wins).
                    if let Some(b) = v
                        .get("disableAgentView")
                        .and_then(serde_json::Value::as_bool)
                    {
                        disable_agent_view = b;
                    }
                    if let Some(b) = v
                        .get("agentPushNotifEnabled")
                        .and_then(serde_json::Value::as_bool)
                    {
                        agent_push_notif_enabled = b;
                    }
                    if let Some(chars) = v
                        .get("taskOutputMaxChars")
                        .and_then(serde_json::Value::as_u64)
                        .and_then(|n| u32::try_from(n).ok())
                    {
                        task_output_max_chars = Some(chars);
                    }
                    if let Some(size) = v
                        .get("workflowSizeGuideline")
                        .and_then(serde_json::Value::as_str)
                    {
                        if tool_workflow::WorkflowSizeGuideline::ALL_WIRE.contains(&size) {
                            workflow_size_guideline =
                                tool_workflow::WorkflowSizeGuideline::from_wire(size);
                            workflow_size_guideline_is_default = false;
                        }
                    }
                    if let Some(b) = v
                        .get("enableWorkflows")
                        .and_then(serde_json::Value::as_bool)
                    {
                        workflow_session_enabled = b;
                    }
                    if let Some(b) = v
                        .get("disableBundledSkills")
                        .and_then(serde_json::Value::as_bool)
                    {
                        disable_bundled_skills = b;
                    }
                }
                additional_working_dirs.extend_from_source(
                    permission::additional_directories_from_settings_json(&raw),
                    source,
                );
                if permission::block_reads_outside_working_directories_from_settings_json(&raw) {
                    block_reads_outside_working_directories = true; // any tier arming wins
                }
            }
        }
        lingxi_core::host::session_flags::set_agent_push_notif_enabled(agent_push_notif_enabled);
        lingxi_core::host::session_flags::set_task_output_max_chars(task_output_max_chars);
        // Filesystem roots so file-path CONTENT rules (`Edit(src/**)`,
        // `Read(./secrets/**)`) match the call's path. `dirs` is not a mobile dep,
        // so HOME comes from the env (absent on a sandboxed device ⇒ `None`).
        if let Some(memory) = cfg.scheduled_memory_directory.as_ref() {
            additional_working_dirs.insert(
                memory.clone(),
                permission::rule::PermissionRuleSource::Session,
            );
        }
        let roots = permission::FsRoots {
            cwd: permission_cwd.clone(),
            home: if mobile_linux.is_some() {
                cfg.lingxi_home.parent().map(std::path::Path::to_path_buf)
            } else {
                std::env::var_os("HOME").map(std::path::PathBuf::from)
            },
            lingxi_home: cfg.lingxi_home.clone(),
        };
        // A legacy defaultMode of plan requests the workflow only. It
        // contains no grant, so use the ordinary approval policy underneath.
        legacy_plan_default = interactive_launch && mode == PermissionMode::Plan;
        if legacy_plan_default {
            mode = PermissionMode::Default;
        }
        requested_permission_mode = mode.wire_str().to_string();
        // Auto-mode availability gate — claude-code `xms` mode-load downgrade:
        // a resolved `auto` mode downgrades to `default` when unavailable (the
        // `disableAutoMode` killswitch or an auto-unsupported boot model). Local
        // breaker fresh at boot; provider `"firstParty"` (multi-provider mapping
        // deferred — see `permission::auto_gate`).
        if mode == PermissionMode::Auto {
            let (gated, _reason) = permission::apply_auto_mode_gate(
                mode,
                &permission::AutoGateInputs {
                    disabled_by_settings: auto_mode_disabled,
                    circuit_broken: false,
                    model: default_model_id.clone(),
                    provider: boot_auto_mode_provider.clone(),
                },
            );
            mode = gated;
        }
        resolved_permission_mode = mode;
        let mut policy = permission::PermissionPolicy::from_rules(mode, rules)
            .with_classify_all_shell(
                classifier_settings
                    .as_ref()
                    .is_some_and(|settings| settings.classify_all_shell),
            )
            // `zj`'s `!Ae()` — plan mode counts as bypassPermissions only in an
            // interactive launch. A mobile foreground host is one; a cron-fired
            // throwaway runtime is not.
            .with_interactive_session(interactive_launch)
            .with_roots(roots)
            .with_working_dirs(additional_working_dirs)
            .with_block_reads_outside_working_directories(block_reads_outside_working_directories)
            .with_plan_files(plan_files.clone());
        policy.remote_mcp_server_policy_bypass_exempt =
            mcp::tool_policy::remote_server_policy_bypass_exempt();
        // Audit fix (#1): honor the bypassPermissions killswitch resolved above.
        policy.bypass_killswitch_active = bypass_disabled;
        subagent_bypass_gates.bypass_disabled = bypass_disabled;
        // Auto-mode killswitch (`Bpa()`): the live `set_permission_mode` gate
        // refuses `auto` when any tier set `disableAutoMode: "disable"`.
        policy.auto_mode_disabled = auto_mode_disabled;
        let policy = Arc::new(policy);
        // Resolve active Read(deny) rules to search-exclude globs before the
        // policy moves into the gate (same as the desktop composition root).
        read_deny_exclude_globs = permission::read_deny_exclude_globs(&policy, &permission_cwd);
        // Share the boot policy into `tool_ctx` for the prompt shell-expansion
        // gate (clone the `Arc` BEFORE `policy` moves into the gate below).
        boot_permission_policy = Some(policy.clone());
        // Grab the LIVE-model cell BEFORE coercing to `Arc<dyn PermissionGate>`;
        // filled once the orchestrator exists (below).
        // GUEST-COORD: give the gate the SAME `translate_model_path` seam the
        // file tools use, so the permission check and the tool can never
        // disagree about which mount a path belongs to. `fs` only translates
        // when a mobile-linux runtime is selected; otherwise the trait default
        // returns `Ok(None)` and the gate is byte-identical to desktop.
        let mut gate = permission::PolicyPermissionGate::new(policy, adapter_gate.clone())
            .with_classifier_auto_mode_settings_provider(classifier_settings_provider);
        gate.set_classifier_auto_mode_settings(classifier_settings);
        let live_cwd = live_session_cwd.clone();
        let root_fs = fs.clone();
        let boot_cwd = permission_cwd.clone();
        gate = gate.with_cwd_provider(Arc::new(move || {
            let cwd = live_cwd
                .get()
                .map(|cell| cell.cwd())
                .unwrap_or_else(|| boot_cwd.clone());
            root_fs
                .translate_model_path(&cwd.to_string_lossy(), false)
                .ok()
                .flatten()
                .map(std::path::PathBuf::from)
                .unwrap_or(cwd)
        }));
        if mobile_linux.is_some() {
            gate = gate
                .with_path_translator(Arc::new(permission::FileSystemPathTranslator(fs.clone())));
        }
        let enforcing = Arc::new(gate);
        live_model_provider_cell = Some(enforcing.live_model_provider_handle());
        loop_classifier_cell = Some(enforcing.loop_classifier_handle());
        (enforcing.clone(), enforcing)
    };

    // (6) Hook executor + memory provider.
    //
    // P0.2: the hook executor is no longer the `noop_hook_executor()` stub — it
    // is the REAL `HookExecutorImpl` (mobile sibling of `harness_runtime::desktop::build`
    // §5.2 / §5.25), built from the settings hooks below so the Command / Prompt
    // hook arms run for real and the session-start `SessionStart` /
    // `InstructionsLoaded` lifecycle fires (step (9) below) dispatch against the
    // loaded hooks.
    //
    // (6a) HookRegistry — read settings.json hooks from project
    //      (`<cwd>/.lingxi/settings.json`) then user
    //      (`<lingxi_home>/settings.json`), project last so it wins on identical
    //      command registration (same precedence as desktop). The files are read
    //      via `tokio::fs` (NOT the workspace-constrained `FileSystem::read_file`)
    //      because `lingxi_home` may sit outside the orchestrator's cwd, exactly
    //      as desktop reads them. A missing or malformed file is skipped, never an
    //      error — the common (no-hooks) case registers nothing and stays a no-op.
    let mut hook_registry = hooks::HookRegistry::new();
    let project_settings_path = cwd.join(branding::DOT_DIR).join("settings.json");
    let user_settings_path = cfg.lingxi_home.join("settings.json");
    // On mobile `lingxi_home` is commonly `<cwd>/.claude`, so the user- and
    // project-settings paths can resolve to the SAME file. Desktop never
    // collides (lingxi_home = `~/.claude` ≠ cwd) and so has no dedup. Reading a
    // colliding path twice would `register()` every declared hook twice, so it
    // would fire twice per event — a parity divergence. De-dup to read each
    // distinct path ONCE; when they collide keep the Project tag (project is
    // read last so it wins precedence on differing paths, matching desktop).
    let mut settings_sources: Vec<(std::path::PathBuf, hooks::definition::HookSource)> = Vec::new();
    if user_settings_path != project_settings_path {
        settings_sources.push((
            user_settings_path,
            hooks::definition::HookSource::Settings(lingxi_core::types::SettingsScope::User),
        ));
    }
    settings_sources.push((
        project_settings_path,
        hooks::definition::HookSource::Settings(lingxi_core::types::SettingsScope::Project),
    ));
    // (H-BIN-12) Accumulate the CC 2.1.207 HTTP-hook security allowlists across
    // the SAME settings tiers, concat-deduped (CC merges these arrays across
    // sources). Stay `None` until a tier declares the key (⇒ no restriction); an
    // explicit `[]` sets `Some(empty)` (⇒ block ALL HTTP hooks for
    // allowedHttpHookUrls). Mobile has no `lingxi_core::settings::Settings::load`
    // seam, so read the keys directly like the `skipWebFetchPreflight` path.
    let mut allowed_http_hook_urls: Option<Vec<String>> = None;
    let mut http_hook_allowed_env_vars: Option<Vec<String>> = None;
    let mut disable_all_hooks = false;
    let mut hooks_restricted = false;
    let concat_dedup_str_array =
        |acc: &mut Option<Vec<String>>, val: Option<&serde_json::Value>| {
            let Some(arr) = val.and_then(serde_json::Value::as_array) else {
                return;
            };
            let out = acc.get_or_insert_with(Vec::new);
            for s in arr.iter().filter_map(|x| x.as_str().map(String::from)) {
                if !out.contains(&s) {
                    out.push(s);
                }
            }
        };
    if cfg.app_agent_host {
        settings_sources.clear();
    }
    for (path, source) in settings_sources {
        if let Ok(raw) = tokio::fs::read_to_string(&path).await {
            match hooks::parse_hooks_from_settings_json(&raw, source) {
                Ok(hooks_vec) => {
                    for h in hooks_vec {
                        hook_registry.register(h);
                    }
                }
                Err(e) => tracing::warn!(
                    error = %e,
                    path = %path.display(),
                    "engine-mobile: skipping malformed settings hooks"
                ),
            }
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
                if let Some(value) = v
                    .get("disableAllHooks")
                    .and_then(serde_json::Value::as_bool)
                {
                    disable_all_hooks = value;
                }
                if let Some(value) = v
                    .get("allowManagedHooksOnly")
                    .and_then(serde_json::Value::as_bool)
                {
                    hooks_restricted = value;
                }
                concat_dedup_str_array(&mut allowed_http_hook_urls, v.get("allowedHttpHookUrls"));
                concat_dedup_str_array(
                    &mut http_hook_allowed_env_vars,
                    v.get("httpHookAllowedEnvVars"),
                );
            }
        }
    }
    let hook_registry = Arc::new(RwLock::new(hook_registry));

    // (6b) Build the real executor. Per the mobile runner-sourcing decision:
    //      - `with_process_runner(process, sandbox)` makes the Command arm run
    //        child processes through the SAME platform-sourced runner + sandbox
    //        the tools use (a device-jailed runner on Android, the host runner on
    //        iOS/CI). Both are required — the runner only accepts a
    //        `lingxi_core::host::SandboxedCommand`, which only the sandbox can mint.
    //      - `with_prompt_runner(ApiClientHookPromptRunner)` evaluates inline
    //        single-turn `prompt` hooks over the SAME `api_client` the
    //        orchestrator drives (shared provider routing / auth / telemetry).
    // Agent hooks bind the real mobile spawner after the pool is assembled.
    // Async command hooks remain synchronous because no async registry is wired.
    // Transcript sink for the per-hook-run `attachment` records claude-code
    // persists (one line per hook run). Created empty because the hook
    // executor is built BEFORE the orchestrator that owns the JSONL writer;
    // `attach` fills the cell once `orch` exists (step 8 below).
    let hook_attachment_sink = Arc::new(orchestrator::JsonlHookAttachmentSink::new());
    // Same late-bound shape for the prompt-hook evaluator: it needs the
    // session's live model/profile (a non-Anthropic session evaluates on its
    // own model), and the session does not exist yet. `attach`ed in step 8.
    let hook_prompt_runner = Arc::new(orchestrator::ApiClientHookPromptRunner::new(
        api_client.clone(),
        model_resolution_context_provider.clone(),
    ));
    let hooks: Arc<hooks::HookExecutorImpl> = Arc::new(
        hooks::HookExecutorImpl::new(
            hook_registry.clone(),
            http.clone(),
            Arc::new(platform_posix_minimal::PosixRuntime::new())
                as Arc<dyn lingxi_core::host::RuntimeSpawner>,
        )
        .with_policy_disable_all_hooks(disable_all_hooks)
        .with_process_runner(process.clone(), sandbox.clone())
        .with_prompt_runner(hook_prompt_runner.clone() as Arc<dyn hooks::HookPromptRunner>)
        // (H-BIN-12) Gate outbound HTTP-hook URLs + intersect the per-hook env
        // allowlist from the merged settings; `(None, None)` = no restriction.
        .with_http_hook_policy(allowed_http_hook_urls, http_hook_allowed_env_vars)
        // One transcript `attachment` line per hook run, matching claude-code.
        .with_attachment_sink(hook_attachment_sink.clone() as Arc<dyn hooks::HookAttachmentSink>),
    );

    // P0.2: the production FFI entry points inject
    // `cfg.memory_provider = Some(orchestrator::prompt::real_provider())` so the
    // orchestrator loads the real `<cwd>/LINGXI.md` + `<lingxi_home>/LINGXI.md`
    // hierarchy into its system prompt (claude-code parity) and step (9)'s
    // `fire_instructions_loaded()` fires over those files. `None` (the default +
    // every host test) falls back to the empty `StaticMemoryProvider`, so a
    // default build loads NO memory and the host tests stay deterministic.
    let memory: Arc<dyn orchestrator::prompt::MemoryHierarchyProvider> = cfg
        .memory_provider
        .clone()
        .unwrap_or_else(|| Arc::new(StaticMemoryProvider::empty()));
    // Mobile exposes a user settings tier; project/local options are not trusted.
    let instruction_tiers: Vec<serde_json::Value> =
        std::fs::read_to_string(cfg.lingxi_home.join("settings.json"))
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .into_iter()
            .collect();
    let instruction_options =
        orchestrator::prompt::memory_block::instruction_options_from_tiers(&instruction_tiers);
    let memory = orchestrator::prompt::memory_block::configure_instruction_files(
        memory,
        &instruction_options,
    );
    let root_instruction_provider =
        Arc::new(orchestrator::prompt::memory_block::RootInstructionContextProvider::new());
    let instruction_provider: Arc<dyn lingxi_core::host::instructions::InstructionContextProvider> =
        root_instruction_provider.clone();
    let instruction_provider = if let Some(runtime) = mobile_linux.clone() {
        lingxi_core::host::instructions::with_path_resolver(
            instruction_provider,
            Arc::new(move |path| {
                mobile_linux_api::map_guest_path_to_host(
                    &path.to_string_lossy(),
                    &runtime.current_mounts(),
                )
                .unwrap_or_else(|| path.to_path_buf())
            }),
        )
    } else {
        instruction_provider
    };

    // (7) Assemble the mobile tool registry through the composition root. The
    //     device capabilities (camera / audio / share) come from `platform`;
    //     desktop-only seams (subagent / mcp / lsp / team / worktree-tool) are
    //     absent because `harness-runtime::mobile` does not link those tool crates.
    // P1-06: ONE per-session read-file-state registry (see harness-runtime::desktop
    // note) — cloned into the file tools' `BuiltinToolContext` and the SAME
    // `Arc` handed to the orchestrator via `.with_read_state_map(...)` below.
    let read_state_map = tool_api::read_file_state::new_read_file_state_map();
    // Bound (not inlined) so the SAME `Arc<SessionCwd>` can also be handed to
    // the orchestrator below via `.with_session_cwd(...)` (Task 5 — worktree
    // 206 session-cwd plumbing). Mobile never registers the worktree tool
    // (see above), so this cell never actually swaps today; wiring it keeps
    // the orchestrator's cwd source consistent with desktop and future-proofs
    // a mobile worktree tool without a second staleness bug to fix later.
    // PathAtlas S2: guest paths translate onto the mount table's HOST roots
    // (workspace under `Application Support/workspaces/<id>`, persistent
    // `/root` under the managed rootfs dir) — SIBLINGS of the app-sandbox
    // cwd, not children. Without trusting them, every translated path would
    // pass translation and then die at `canonicalize_and_validate`
    // containment. Legacy/unavailable runtimes serve an empty table, so this
    // adds nothing off mobile-linux.
    let mut trusted_dirs = vec![cwd.clone(), logical_cwd.clone()];
    trusted_dirs.extend(cfg.scheduled_memory_directory.iter().cloned());
    trusted_dirs.extend(mobile_linux_mounts.iter().map(|m| m.host_path.clone()));
    // PathAtlas S3: the MODEL-VISIBLE cwd is the guest workspace when one is
    // mounted — the same coordinate the shell already uses, so file tools and
    // shell commands name the same files. Relative tool paths resolve against
    // it and come back through translate_model_path onto the host twin. The
    // engine-internal cwd (`cwd` — transcripts, .lingxi, memory files) stays
    // host.
    let model_cwd = cfg
        .logical_cwd
        .clone()
        .or_else(|| workspace_mount.map(|mount| std::path::PathBuf::from(&mount.guest_path)))
        .unwrap_or_else(|| cwd.clone());
    // DIAGNOSTIC (permission coordinate audit): the model names files in
    // `model_cwd` (GUEST) while `PermissionPolicy`'s `FsRoots.cwd` was built
    // from `cwd` (HOST) above. When these diverge, every file-path CONTENT
    // rule (`Edit(./**)`, `Read(src/**)`) is tested by relativizing a guest
    // path against a host root — which escapes upward and matches nothing, so
    // allow rules silently never fire and every write falls through to a
    // prompt. Print BOTH values unconditionally: which one the device actually
    // has is not decidable by reading the source (the `unwrap_or_else`
    // fallback collapses them whenever no Workspace mount is linked).
    //
    // `eprintln!` and not `tracing!`: no `tracing-subscriber` is installed on
    // mobile (it is not a dependency of harness-runtime::mobile or ios-framework, and no
    // log-init seam is exposed to Swift), so every `tracing::warn!` in this
    // crate is dropped on the floor on device. stderr reaches the Xcode/device
    // console.
    //
    // Deliberately NOT `#[cfg(debug_assertions)]`: `build-xcframework.sh` pins
    // `PROFILE="release"` and the workspace declares no `[profile.release]`
    // override, so `debug_assertions` is OFF in every shipped iOS engine — a
    // debug-gated diagnostic is compiled out of the only build that can
    // exhibit the bug. (The `[turn-diagnostic]` prints later in this file are
    // debug-gated and therefore already dead on device.)
    //
    // Env-gated rather than unconditional so it stays reachable on a release
    // device build without becoming permanent production output: this line
    // carries the host container path, and nothing would ever have removed it.
    if std::env::var_os("LINGXI_PERMISSION_ROOTS_DIAGNOSTIC").is_some() {
        eprintln!(
            "[permission-roots-diagnostic] host_cwd={} model_cwd={} permission_cwd={} diverged={}",
            cwd.display(),
            model_cwd.display(),
            permission_cwd.display(),
            model_cwd != cwd
        );
    }
    let session_cwd = SessionCwd::new(model_cwd, trusted_dirs);
    if let Some(initial) = &initial_session {
        if mobile_linux.is_none()
            || initial
                .project_root
                .starts_with(mobile_linux_api::guest_paths::HOME)
        {
            session_cwd.restore_project_root(initial.project_root.clone());
        }
    }
    let _ = live_session_cwd.set(session_cwd.clone());
    let gated_shell_ctx = gate_mobile_shell_ctx(
        cfg.mobile_shell().cloned(),
        mobile_linux_capability.as_ref(),
    );
    let gated_git_ctx =
        gate_mobile_git_ctx(cfg.mobile_git().cloned(), mobile_linux_capability.as_ref());
    let mobile_runtime_environment = build_mobile_runtime_environment(
        cfg.host_environment.as_ref(),
        gated_shell_ctx.as_ref(),
        mobile_linux_capability.as_ref(),
        &session_cwd,
    );
    orch_cfg.exclude_dynamic_system_prompt_sections = cfg.host_environment.is_some();
    let mobile_workspace_cwd_provider = {
        let session_cwd = session_cwd.clone();
        let mobile_linux = mobile_linux.clone();
        let has_mobile_linux_guest =
            mobile_runtime_environment
                .as_ref()
                .is_some_and(|environment| {
                    matches!(
                        environment.tool_runtime,
                        lingxi_core::host::MobileToolRuntime::MobileLinuxGuest
                    )
                });
        Arc::new(move |override_cwd: Option<&std::path::Path>| {
            if !has_mobile_linux_guest {
                return None;
            }
            let cwd = override_cwd
                .map(std::path::Path::to_path_buf)
                .unwrap_or_else(|| session_cwd.cwd());
            let mounts = mobile_linux
                .as_ref()
                .map(|runtime| runtime.current_mounts())
                .unwrap_or_default();
            model_visible_mobile_cwd(&cwd, &mounts, has_mobile_linux_guest)
        }) as Arc<dyn Fn(Option<&std::path::Path>) -> Option<String> + Send + Sync>
    };

    // ── v3 Phase 1: workflow-on-mobile stack ─────────────────────────────
    // (a) Task output spool + registry (mirror of the desktop composition,
    // harness-runtime::desktop lib.rs (5.46)). The spool lives under the app-private
    // lingxi home, keyed by the boot session so concurrent processes never
    // share a spool dir.
    let task_output_dir = cfg.lingxi_home.join("task-output").join(&main_session_uuid);
    if let Err(e) = std::fs::create_dir_all(&task_output_dir) {
        tracing::warn!(
            dir = %task_output_dir.display(),
            error = %e,
            "could not create the session task-output dir; task spools may fail to allocate"
        );
    }
    let mut task_registry_inner = tasks::registry::TaskRegistry::new(
        Arc::new(platform_posix_minimal::PosixRuntime::new()),
        fs.clone(),
        Arc::new(tasks::output_manager::TaskOutputManager::new(
            task_output_dir,
            host_fs.clone(),
        )),
    )
    // `tengu_agent_tool_terminated` (async twin): the registry is where
    // `killed_by` is known, so it is where the event can name its origin.
    .with_analytics_bus(analytics_bus.clone())
    // Same blocking TaskCreated/TaskCompleted hook contract as desktop; the
    // transcript path is unavailable before the session mounts (matches the
    // `task_lifecycle_hooks` wiring below).
    .with_task_completed_firer(Arc::new(
        orchestrator::OrchestratorTaskCompletedFirer::new(
            hooks.clone(),
            cwd.clone(),
            std::path::PathBuf::new(),
        )
        .with_context_source(hook_context_source.clone()),
    ))
    .with_task_created_firer(Arc::new(
        orchestrator::OrchestratorTaskCreatedFirer::new(
            hooks.clone(),
            cwd.clone(),
            std::path::PathBuf::new(),
        )
        .with_context_source(hook_context_source.clone()),
    ));
    task_registry_inner.set_workflow_session_filter(Some(main_session_uuid.clone()));
    let lsp_diagnostics = lsp::LspDiagnosticRegistry::new();
    let typescript_lsp_mode =
        match mobile_typescript_lsp_mode(&cfg.lingxi_home.join("settings.json")) {
            Ok(mode) => mode,
            Err(error) => {
                tracing::warn!(%error, "invalid TypeScript LSP setting; using auto");
                lsp::LspActivationMode::Auto
            }
        };
    let mobile_lsp_ready = match mobile_linux.as_ref() {
        Some(runtime) => {
            mobile_typescript_lsp_ready(
                runtime,
                mobile_linux_capability.as_ref(),
                cfg.host_environment.as_ref(),
            )
            .await
        }
        None => false,
    };
    // `Auto` has no trusted workspace shape to key on any more: the setting only
    // takes effect once the user picks `On`.
    let auto_workspace_predicate: Arc<dyn Fn(&std::path::Path) -> bool + Send + Sync> =
        Arc::new(|_| false);
    let (plugin_lsp_registry, mobile_lsp_path_mapper) =
        match (mobile_linux.clone(), mobile_lsp_ready) {
            (Some(runtime), true) => {
                let mapper = Arc::new(
                    crate::mobile::mobile_lsp::MobileLinuxGuestLspPathMapper::new(runtime.clone()),
                );
                (
                    Arc::new(
                        lsp::LspRegistry::new(Arc::new(
                            crate::mobile::mobile_lsp::MobileLinuxLspTransport::new(
                                runtime,
                                mapper.clone(),
                                std::env::temp_dir().join("lingxi-lsp"),
                            ),
                        ))
                        .with_path_mapper(mapper.clone())
                        .with_workspace_activation_predicate(auto_workspace_predicate.clone())
                        .with_diagnostics(lsp_diagnostics.clone()),
                    ),
                    Some(mapper),
                )
            }
            _ => (
                Arc::new(
                    lsp::LspRegistry::new(Arc::new(
                        crate::mobile::mobile_lsp::MobileLinuxLspTransport::unavailable(),
                    ))
                    .with_workspace_activation_predicate(auto_workspace_predicate)
                    .with_diagnostics(lsp_diagnostics.clone()),
                ),
                None,
            ),
        };
    plugin_lsp_registry.set_activation_mode(typescript_lsp_mode);
    if !cfg.app_agent_host {
        plugin_lsp_registry
            .register_plugin_servers(
                crate::mobile::mobile_lsp::global_typescript_lsp_plugin_id(),
                vec![crate::mobile::mobile_lsp::global_typescript_lsp_config()],
            )
            .await;
    }
    let mobile_lsp_workspace_leases = Arc::new(
        crate::mobile::mobile_lsp::MobileWorkspaceLspLeaseManager::new(
            plugin_lsp_registry.clone(),
            lsp_diagnostics.clone(),
            mobile_lsp_path_mapper,
        ),
    );

    // (b) The subagent pool + spawner (adapted from harness-runtime::desktop; no
    // worktree/coordinator seams on mobile). The spawner's set-once cells
    // (tool registry / agent catalog / hook executor / skill loader) are
    // grabbed BEFORE boxing and filled once the tool registry exists below —
    // the same construction-cycle break as desktop. Subagents keep upstream
    // interactivity semantics: a one-shot spawn is `is_async=false`, so
    // `AskUserQuestion` inside a workflow agent reaches the client through
    // the SAME shared registry + `TuiBridgeResolver` channel as the main
    // session.
    let subagent_pool = Arc::new(agent::StateMachinePool::new(
        Arc::new(platform_posix_minimal::PosixRuntime::new())
            as Arc<dyn lingxi_core::host::RuntimeSpawner>,
        lingxi_core::host::subagent_spawn::max_concurrent_subagents(),
    ));
    // Use the owning boot session for hook/checkpoint identity. Hot-resume
    // rebinding still requires the deferred dynamic session-context substrate,
    // but a fresh mobile session must not checkpoint under an unrelated id.
    let subagent_hook_session_id = main_session_id;
    let main_subagents_dir = orchestrator::transcript_paths::subagents_dir(
        &cfg.lingxi_home,
        &logical_cwd.to_string_lossy(),
        &main_session_uuid,
    );

    let workflow_checkpoints = Arc::new(
        crate::mobile::workflow_support::MobileWorkflowCheckpointStore::new(
            cfg.lingxi_home.clone(),
            logical_cwd.clone(),
        )
        .with_cwd_provider({
            let cwd = session_cwd.clone();
            let owner = active_session_uuid.clone();
            Arc::new(move |session: &str| {
                (owner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_str()
                    == session)
                    .then(|| cwd.cwd())
            })
        }),
    );
    let subagent_transcript_writer = session_writer.clone();
    let subagent_active_session = active_session_uuid.clone();
    let subagents_dir_provider = Arc::new(move || {
        let session_uuid = subagent_active_session.lock().ok()?.clone();
        let session = lingxi_core::types::SessionId::parse_prefixed(&session_uuid)?;
        Some(
            subagent_transcript_writer
                .session_target_path(session)?
                .with_extension("")
                .join("subagents"),
        )
    });
    let subagent_env_renderer = build_mobile_subagent_env_renderer(
        cwd.clone(),
        mobile_runtime_environment.as_ref(),
        mobile_workspace_cwd_provider.clone(),
    );
    let parked_agent_store = Arc::new(crate::parked_agent_restore::SessionParkedAgentStore::new(
        cfg.lingxi_home.clone(),
        logical_cwd.to_string_lossy().into_owned(),
        subagents_dir_provider.clone(),
    ));
    let session_agent_observer = Arc::new(
        MobileSessionAgentObserver::new(event_sink.clone(), active_session_uuid.clone())
            .with_transcript_storage(session_writer.clone(), cfg.lingxi_home.join("projects")),
    );
    let session_agent_transcript_cache = session_agent_observer.transcript_cache.clone();
    let mut subagent_spawner_concrete = agent::PoolSubagentSpawner::new(subagent_pool)
        .with_forward_subagent_output(&output)
        .with_instruction_provider(instruction_provider.clone())
        .with_refusal_fallback_chain(orch_cfg.refusal_chain())
        .with_api_client(provider_adapter.clone() as Arc<dyn agent::SubagentApiClient>)
        .with_session_interactive(interactive_launch)
        .with_conversation_mode(cfg.session_mode)
        .with_model_resolution_context_provider(model_resolution_context_provider.clone())
        .with_default_model(resolved_default_model.clone())
        .with_permission_mode(resolved_permission_mode)
        .with_spawn_bypass_gates(subagent_bypass_gates)
        .with_model_setting(orch_cfg.model.clone())
        .with_hook_context(
            subagent_hook_session_id,
            cwd.clone(),
            Some(main_subagents_dir.clone()),
        )
        .with_subagents_dir_provider(subagents_dir_provider)
        .with_transcript_fs(host_fs.clone())
        .with_spawn_observer(session_agent_observer)
        .with_new_diagnostics_source_factory(Arc::new({
            let workspace_leases = mobile_lsp_workspace_leases.clone();
            move |cwd| {
                let host_root = cwd
                    .map(std::path::PathBuf::from)
                    .map(|path| std::fs::canonicalize(&path).unwrap_or(path));
                workspace_leases
                    .diagnostics_source(host_root, Some(std::time::Duration::from_millis(500)))
            }
        }))
        .with_subagent_env_renderer(subagent_env_renderer);
    if let Some(environment) = mobile_runtime_environment.clone() {
        subagent_spawner_concrete = subagent_spawner_concrete
            .with_mobile_runtime_environment(environment)
            .with_mobile_workspace_cwd_provider(mobile_workspace_cwd_provider.clone());
    }
    let subagent_tool_registry_cell = subagent_spawner_concrete.tool_registry_handle();
    let subagent_agent_catalog_cell = subagent_spawner_concrete.agent_catalog_handle();
    let subagent_hook_executor_cell = subagent_spawner_concrete.hook_executor_handle();
    let subagent_skill_loader_cell = subagent_spawner_concrete.skill_loader_handle();
    let subagent_default_model_selection_provider_cell =
        subagent_spawner_concrete.default_model_selection_provider_handle();
    let subagent_spawner_arc = Arc::new(subagent_spawner_concrete);
    let subagent_spawner: Arc<dyn lingxi_core::host::subagent_spawn::SubagentSpawner> =
        subagent_spawner_arc.clone();
    hooks.attach_agent_spawner(Arc::downgrade(&subagent_spawner));

    // (c) Budget enforcer over the session CostTracker (desktop parity —
    // background subagents halt at the same session ceiling as the main loop;
    // with no configured ceiling this stays unlimited).
    let budget_enforcer: Arc<dyn lingxi_core::host::budget::BudgetEnforcerHandle> =
        Arc::new(cost::BudgetEnforcer::new(
            cost::BudgetConfig {
                max_session_nano_usd: orch_cfg.max_budget_nano_usd,
                max_turn_nano_usd: None,
                max_turn_tokens: None,
                warning_thresholds: Vec::new(),
                on_exceed: cost::BudgetExceedPolicy::Halt,
            },
            cost_tracker.clone(),
        ));

    // (d) The LocalWorkflow handler. Its tool-dispatch seam is a deferred
    // invoker (filled with the real `RegistryToolInvoker` once `tools`
    // exists) and its terminal status writes through a deferred
    // mobile status sink (its registry delegate is bound once the registry
    // `Arc` exists) — without it a finished workflow is stuck `Running`
    // forever and the client never sees its terminal state. The output-pool
    // cells are published after the orchestrator is built.
    let plugin_workflow_registry = Arc::new(workflow::PluginWorkflowRegistry::new());
    // Pre-create the shared command-registry slot before the tool registry and
    // the orchestrator so the Skill tool, slash dispatcher, and per-turn skill
    // listing all observe one live command set.
    let shared_command_registry: Arc<RwLock<command_api::CommandRegistry>> =
        Arc::new(RwLock::new(command_api::CommandRegistry::new()));
    let workflow_cwd = Arc::new(std::sync::Mutex::new(session_cwd.cwd()));
    session_cwd.link_live_cwd(workflow_cwd.clone());
    let workflow_tool_slot = Arc::new(RwLock::new(None));
    let workflow_command_snapshot =
        Arc::new(crate::workflow_catalog::WorkflowCommandSnapshot::new(
            shared_command_registry.clone(),
            workflow_tool_slot.clone(),
            workflow_cwd.clone(),
        ));
    let command_snapshot_provider = workflow_command_snapshot.provider();
    let local_workflow_invoker =
        Arc::new(crate::mobile::workflow_support::DeferredToolInvoker::new());
    let memory_invoker = Arc::new(crate::mobile::workflow_support::DeferredToolInvoker::new());
    let dream_status_sink = Arc::new(tasks::registry_status_sink::RegistryStatusSink::new());
    tasks::registry::register_dream_handler(
        &mut task_registry_inner,
        subagent_spawner.clone(),
        memory_invoker.clone(),
        budget_enforcer.clone(),
        dream_status_sink.clone(),
    );
    let local_workflow_status_sink = Arc::new(
        crate::mobile::workflow_support::MobileWorkflowStatusSink::new(
            listener.clone(),
            workflow_checkpoints.clone(),
            active_session_uuid.clone(),
        ),
    );
    let local_workflow_output_pool: Arc<std::sync::OnceLock<Arc<std::sync::atomic::AtomicU64>>> =
        Arc::new(std::sync::OnceLock::new());
    let local_workflow_turn_baseline: Arc<std::sync::OnceLock<Arc<std::sync::atomic::AtomicU64>>> =
        Arc::new(std::sync::OnceLock::new());
    let local_workflow_handler = Arc::new(
        tasks::handlers::LocalWorkflowHandler::new(
            subagent_spawner.clone(),
            local_workflow_invoker.clone() as Arc<dyn lingxi_core::host::tool_invoker::ToolInvoker>,
            budget_enforcer.clone(),
            task_registry_inner.output_manager.clone(),
        )
        .with_token_budget(orch_cfg.token_budget)
        .with_workflow_progress_sink(local_workflow_status_sink.clone()
            as Arc<dyn tasks::handlers::local_workflow::WorkflowProgressSink>)
        .with_output_pool_cell(local_workflow_output_pool.clone())
        .with_turn_baseline_cell(local_workflow_turn_baseline.clone())
        .with_plugin_workflows(plugin_workflow_registry.clone())
        .with_status_sink(
            local_workflow_status_sink.clone() as Arc<dyn tasks::handlers::TaskStatusSink>
        ),
    );
    task_registry_inner.register_handler(
        tasks::TaskType::LocalWorkflow,
        local_workflow_handler.clone(),
    );
    let local_agent_status_sink = Arc::new(tasks::registry_status_sink::RegistryStatusSink::new());
    let agent_resume_gate = Arc::new(crate::mobile::agent_resume::MobileForkResumeGate {
        spawner: subagent_spawner.clone(),
        commands: shared_command_registry.clone(),
    });
    task_registry_inner.register_handler(
        tasks::TaskType::LocalAgent,
        Arc::new(
            tasks::handlers::LocalAgentHandler::new(
                subagent_spawner.clone(),
                local_workflow_invoker.clone()
                    as Arc<dyn lingxi_core::host::tool_invoker::ToolInvoker>,
                budget_enforcer.clone(),
                task_registry_inner.output_manager.clone(),
            )
            .with_streaming_spawner(subagent_spawner_arc.clone())
            .with_status_sink(local_agent_status_sink.clone())
            .with_worktree_manager(worktree.clone())
            .with_fork_resume_gate(agent_resume_gate.clone())
            .with_parked_agent_store(parked_agent_store),
        ),
    );
    #[cfg(feature = "collaboration")]
    task_registry_inner.set_team_member_activity_handle(Arc::new(
        coordinator::team_file::TeamFileMemberActivity::new(cfg.lingxi_home.clone()),
    ));
    let task_registry = Arc::new(task_registry_inner);
    // ONE observer pairing table per session, shared with the orchestrator
    // below (desktop parity). The registry files a pairing when it spawns an
    // observer; `ObserverReport` resolves against this same `Arc`. A second
    // `ObserverPairings::new()` anywhere would compile, look wired, and answer
    // "not armed" forever.
    let observer_pairings = Arc::new(lingxi_core::host::observer_pairing::ObserverPairings::new());
    task_registry.set_observer_pairings(observer_pairings.clone());
    subagent_spawner_arc.set_task_registry(task_registry.clone());
    local_agent_status_sink.bind(task_registry.clone());
    dream_status_sink.bind(task_registry.clone());
    let audio_service = platform
        .audio_service()
        .map(|audio| match cfg.media_attachment_handle.as_ref() {
            Some(attachment) => attachment.audio_service(audio).map_err(|error| {
                MobileBuildError::Orchestrator(format!(
                    "mobile audio attachment is unavailable: {error}"
                ))
            }),
            None => Ok(audio),
        })
        .transpose()?;
    let goal_proposal_host = super::goal_proposal::mobile_goal_proposal_host(
        &cfg,
        interactive_launch,
        ask_user_question_tx.clone(),
        analytics_bus.clone(),
    );
    let tool_ctx = BuiltinToolContext {
        goal_proposal_host: Some(goal_proposal_host.clone()),
        host_git_root_cache: cfg.host_git_root_cache.clone(),
        tool_execution_policy: lingxi_core::host::tool_invoker::ToolExecutionPolicy::Ordinary,
        side_chat: false,
        side_chat_cleanup_failed: None,
        // No session: this context never persists tool output.
        session_id: None,
        // FILE.B / P1-06: file tools share the ONE per-session read-state map
        // (see harness-runtime::desktop note).
        read_file_state: read_state_map.clone(),
        // Read(deny) → Grep/Glob search excludes, resolved from the local
        // `PermissionPolicy` built above (empty when no Read-deny rule ⇒
        // unchanged default).
        read_deny_exclude_globs,
        skill_read_roots: None,
        // P1.8: kept a clone rather than a move — `build_mobile_inner` needs
        // `fs` again below to compose the mobile `PluginManager` with the
        // SAME filesystem handle the rest of the boot path uses.
        fs: fs.clone(),
        bus: analytics_bus.clone(),
        process,
        sandbox,
        clock: clock.clone(),
        sandbox_runtime: SandboxRuntimeConfig::default(),
        // Mobile has no interactive `/sandbox` toggle (no live TUI); the frozen
        // `sandbox_runtime` above governs — full Android/iOS sandboxing intact.
        sandbox_enabled_override: None,
        isolated_shell: None,
        // (P2-14) `settings.skipWebFetchPreflight`, read from the settings.json
        // tiers in the perms loop above (scalar-override, local wins).
        skip_web_fetch_preflight,
        // (M-15) `settings.askUserQuestionTimeout`, read from the settings.json
        // tiers in the perms loop above (scalar-override, local wins).
        ask_user_question_timeout,
        // RUNNER ↔ AVAILABILITY COUPLING (#5): the live `SandboxRuntimeRunner`
        // (domain/proxy/policy enforcement) requires host forward proxies +
        // bwrap/seatbelt — desktop-OS primitives a phone (iOS/Android,
        // `platform-posix-minimal`) does NOT have. So mobile keeps the legacy
        // wrap AND reports `sandbox_available: false`, which makes
        // `should_use_sandbox` short-circuit to `NoSandbox`
        // (`sandbox/decision.rs:64`) BEFORE the runner is ever consulted — the
        // legacy wrap is therefore inert here, not an under-enforcement gap. The
        // `debug_assert!` below pins the invariant: if a future capable host flips
        // `sandbox_available` to `true`, it MUST also inject a live runner (the
        // legacy wrap can only express `--unshare-net`/`--share-net`, never the
        // domain/proxy enforcement the desktop runtime provides).
        sandbox_runner: tool_api::default_sandbox_runner(),
        permission_mode: resolved_permission_mode,
        // (#3 shell-expansion) Share the SAME boot policy the model-facing gate
        // enforces as the base for embedded `!`cmd`` bodies in prompt commands.
        // Always `Some` here (the `perms` block above is unconditional).
        permission_policy: boot_permission_policy
            .clone()
            .expect("boot permission policy is built unconditionally above"),
        sandbox_available: false,
        session_cwd: session_cwd.clone(),
        // Worktree 206 parity (Task 8): a fresh, empty (`None`) session
        // record. Mobile never registers the worktree tool (see the
        // `session_cwd` note above), so this cell stays inert in production —
        // wired for shape-consistency with desktop.
        worktree_session: tool_api::worktree_session::new_worktree_session_cell(),
        platform: if cfg!(target_os = "macos") {
            SandboxPlatform::Mac
        } else {
            SandboxPlatform::Linux
        },
        http: http.clone(),
        hosted_search: Some(provider_adapter.clone()),
        mcp_token_counter: Some(provider_adapter.clone()),
        default_model: orch_cfg.model.clone(),
        worktree,
        // v3 Phase 1 (workflow-on-mobile): the real subagent spawner + task
        // registry + budget enforcer built above — the `Workflow` tool and
        // the Task command family run for real now.
        subagent_spawner: Some(subagent_spawner.clone()),
        agent_name_registry: Some(subagent_spawner_arc.agent_name_registry()),
        task_registry: Some(
            task_registry.clone() as Arc<dyn lingxi_core::host::task_registry::TaskRegistryHandle>
        ),
        mailbox_router: None,
        budget_enforcer: Some(budget_enforcer.clone()),
        main_loop_model_profile_provider: None,
        // Mobile has no coordinator runtime; fork-subagent gate sees non-coordinator.
        coordinator_mode: None,
        // (3b) Share the enforcing mobile `PolicyPermissionGate` with tools
        // that own a permission round-trip (notably `ExitPlanMode`). This is
        // the same `perms` passed to the orchestrator, backed by the
        // connection-scoped `AdapterPermissionGate`; never leave a tool with
        // an approval seam unbound on mobile.
        permission_gate: Some(perms.clone()),
        // (CLI-5) Mobile never registers the shell tools at all, so there is
        // nothing to gate — and no git binary to snapshot with.
        bash_edit_diff: None,
        mcp_registry: Some(mcp_registry.clone()),
        lsp_registry: Some(plugin_lsp_registry.clone()),
        camera: platform.camera(),
        audio: audio_service,
        media: if cfg.app_agent_host {
            None
        } else {
            cfg.media_service.clone()
        },
        media_agent_handoff: can_handoff_media_conversation
            .then(|| media_agent_handoffs.clone() as Arc<dyn tool_api::MediaAgentHandoffHandle>),
        audio_recording_handles: Arc::new(
            tokio::sync::Mutex::new(std::collections::HashMap::new()),
        ),
        share: platform.share(),
        notifications: platform.notifications(),
        clipboard: platform.clipboard(),
        location: platform.location(),
        device_status: platform.device_status(),
        haptics: platform.haptics(),
        deep_link: platform.deep_link(),
        calendar: platform.calendar(),
        contacts: platform.contacts(),
        computer_control: platform.computer_control(),
        // Mobile shell/git registration is fail-closed when the host selected
        // mobile-linux but the runtime is blocked or unlinked. In that state the
        // tools stay ABSENT rather than silently falling back to the Android
        // legacy path.
        mobile_shell: gated_shell_ctx.clone(),
        mobile_git: gated_git_ctx.clone(),
        // Secret carrier follows the same public-gate decision: if the public
        // git tool is gated off, keep the secret seam absent too.
        mobile_git_secret: gated_git_ctx
            .as_ref()
            .and_then(|_| cfg.mobile_git_secret().cloned()),
        // Mobile uses the same blocking TaskCreated/TaskCompleted hook contract
        // as desktop. The transcript path is unavailable before the session is
        // mounted, so it remains empty; cwd and policy are still enforced.
        task_lifecycle_hooks: Some(Arc::new(
            orchestrator::OrchestratorTaskLifecycleHookFirer::new(
                hooks.clone(),
                cwd.clone(),
                std::path::PathBuf::new(),
            )
            .with_context_source(hook_context_source.clone()),
        )),
    };
    // #5 invariant: mobile has no live sandbox runtime, so sandboxing must stay
    // unavailable — otherwise `should_use_sandbox` would route commands through
    // the under-enforcing legacy wrap. Enabling sandboxing on a future capable
    // host REQUIRES injecting a live runner alongside flipping this flag.
    debug_assert!(
        !tool_ctx.sandbox_available,
        "mobile sets sandbox_available=false because it has no live SandboxRuntimeRunner; \
         enabling sandboxing requires injecting one (see the sandbox_runner coupling note)"
    );
    // P1.8 (§19.2): compose the mobile `PluginManager` — P1.6 registered the
    // one compiled-in plugin through `register_verified_builtin`, but nothing
    // called that composition from `build_mobile_inner` yet, and the manager
    // was never handed the SAME live registries the rest of this function
    // wires for listing/dispatch. Handing it a registry of its own here would
    // leave a future plugin-declared command/skill invisible to the model's
    // listing (or a plugin-declared agent unspawnable) while every existing
    // test — none of which exercised `PluginManager` at all — stayed green.
    // So every registry below is the EXACT live object this function already
    // threads through the dispatcher / listing provider / subagent spawner,
    // not a fresh stand-in:
    //   - `command_registry` is `shared_command_registry` itself, the one
    //     `CommandRegistry` the slash dispatcher, `wired_skill_listing_provider`,
    //     and the Skill tool's loader all read below;
    //   - `hook_registry` / `mcp_registry` are the real live hook + MCP
    //     registries this connection already runs;
    //   - `skill_registry` / `output_style_registry` / `tool_registry` still
    //     stay fresh and inert by design, while `lsp_registry` is now the
    //     same live registry shared by plugin loading, file-write sync,
    //     diagnostics, and the builtin `LSP` tool.
    // Share Desktop's canonical layer merge and userConfig/secure-secret resolver.
    // File-backed plugin changes take effect when the native client reconnects.
    let plugin_settings = mobile_provider_settings(&cfg)
        .map_err(|error| MobileBuildError::Orchestrator(format!("plugin settings: {error}")))?;
    let plugin_configs = plugin_settings
        .plugin_configs
        .as_ref()
        .map(plugin::PluginUserConfig::from_plugin_configs_source)
        .unwrap_or_default();
    let enabled_plugins = mobile_enabled_plugins_for_discovery(&plugin_settings);
    let plugin_agent_catalog: Arc<tokio::sync::RwLock<Vec<agent::AgentDefinition>>> = Arc::new(
        tokio::sync::RwLock::new(agent::builtins::builtin_agent_definitions()),
    );
    // Lazy until the first V2 ZIP plugin is materialized. The same session is
    // retained by MobileRuntime and the manager for all loaded install paths.
    let plugin_archive_session = Arc::new(plugin::PluginArchiveSession::new());
    let plugin_manager = Arc::new(
        plugin::PluginManager::new(
            plugin_archive_session.clone(),
            cfg.lingxi_home.join("plugins"),
            fs.clone(),
            http.clone(),
            Arc::new(platform_posix_minimal::PosixRuntime::new())
                as Arc<dyn lingxi_core::host::RuntimeSpawner>,
            credentials.clone(),
            Arc::new(plugin::StrictPluginOnlyPolicy::empty()),
            shared_command_registry.clone(),
            Arc::new(RwLock::new(skill::SkillRegistry::new())),
            hook_registry.clone(),
            Arc::new(RwLock::new(outputstyles::OutputStyleRegistry::new())),
            mcp_registry.clone(),
            plugin_lsp_registry.clone(),
            Arc::new(RwLock::new(ToolRegistry::new())),
        )
        .with_agent_catalog(plugin_agent_catalog.clone())
        .with_mods_enabled(false)
        .with_workspace_trusted(cfg.workspace_trusted)
        .with_plugin_configs(plugin_configs)
        .with_blocked_marketplaces(
            plugin_settings
                .blocked_marketplaces
                .clone()
                .unwrap_or_default(),
        )
        .with_project_dir(cwd.clone())
        .with_task_registry(
            task_registry.clone() as Arc<dyn lingxi_core::host::task_registry::TaskRegistryHandle>
        )
        .with_plugin_workflows(plugin_workflow_registry.clone()),
    );
    // Audit fix (#14): wire the mobile Skill tool to the SAME live registry the
    // slash dispatcher and listing provider use. The registry is filled below
    // once the orchestrator handle is available, and later `/reload-skills`
    // mutations stay visible to all three surfaces.
    // Native shares one per-session throttle between slash invocations and the
    // Skill tool so either surface updates the same usage record at most once
    // every sixty seconds for a canonical name.
    let skill_usage_session =
        command_api::skill_usage::SkillUsageSession::new(cfg.lingxi_home.clone());
    let live_skill_loader = Arc::new(
        crate::mobile::skill_loader::MobileDiskSkillLoader::for_mode(
            shared_command_registry.clone(),
            cfg.session_mode,
        )
        .with_prompt_cwd(session_cwd.clone())
        .with_skill_usage_session(skill_usage_session.clone())
        .with_command_snapshot_provider(command_snapshot_provider.clone()),
    );
    let skill_loader: Arc<dyn tool_skill::skill::SkillLoader> = live_skill_loader.clone();
    let agent_skill_loader: Arc<dyn lingxi_core::host::skill_loader::SkillLoader> =
        live_skill_loader;
    // D1 (P-1.5 review): bind the per-turn skill-listing provider HERE, in the
    // same breath as the Skill loader above, and retain both handles on the
    // returned `MobileRuntime`. There is then exactly ONE construction site per
    // surface, and `mobile_listing_dispatcher_and_skill_tool_share_one_live_registry`
    // asserts against these objects rather than against replacements it builds
    // itself — so handing either surface a registry other than
    // `shared_command_registry` fails that test instead of silently emptying
    // the model's skill listing on device.
    let wired_skill_listing_provider = mobile_skill_listing_provider_with_settings(
        shared_command_registry.clone(),
        cfg.session_mode,
        Some(read_state_map.clone()),
        super::mobile_code_review_suggestion_provider(cfg.clone()),
        Some(cfg.clone()),
        Some(command_snapshot_provider.clone()),
    );
    #[cfg(test)]
    let wired_skill_loader = skill_loader.clone();
    // (#3 shell-expansion) Build the shared prompt shell-expansion provider from
    // `tool_ctx` (carrying the base `permission_policy` + process/sandbox seams)
    // BEFORE `tool_ctx` is moved into the tool registry below, then chain it onto
    // the dispatcher so mobile `/commit` … expand their embedded `!`git …``
    // bodies identically to desktop. Mobile reports `sandbox_available:false`, so
    // `should_use_sandbox` short-circuits to `NoSandbox` and the expansion runs
    // via the plain `ProcessRunner` — consistent with mobile's own Bash tool.
    let app_agent_catalog = Arc::new(std::sync::OnceLock::new());
    let side_chat_context = tool_ctx.clone();
    let shell_expansion_provider = tool_skill::build_prompt_shell_provider(&tool_ctx);
    let ask_resolver = ask_user_question_tx.clone().map(|tx| {
        let timeout = tool_ui::ask_user_question::AskUserQuestionTimeout::parse_or_default(
            tool_ctx.ask_user_question_timeout.as_deref(),
        );
        Arc::new(tool_ui::ask_user_question::TuiBridgeResolver::new(
            timeout, tx,
        )) as Arc<dyn tool_ui::ask_user_question::AskUserQuestionResolver>
    });
    let (mut tools, wakeup_scheduler, loop_wakeup_armed) =
        crate::mobile::mobile_tool_registry_with_wakeup(
            tool_ctx.clone(),
            cfg.lingxi_home.clone(),
            skill_loader,
            ask_resolver,
        );
    register_android_ui_automation(&mut tools, platform.android_ui_automation());
    // v3 Phase 1: register the Workflow tool (mirror of the desktop
    // registration — after the base registry, because the launcher needs the
    // sealed `task_registry` Arc). Mobile has no managed-settings tier, so
    // `disableWorkflows` policy is absent (false); `LINGXI_DISABLE_WORKFLOWS`
    // still works via `workflows_enabled`.
    let workflow_launcher = Arc::new(crate::mobile::workflow_support::MobileWorkflowLauncher {
        registry: task_registry.clone(),
        project_cwd: cwd.clone(),
        current_cwd: workflow_cwd.clone(),
        lingxi_home: cfg.lingxi_home.clone(),
        session_uuid: active_session_uuid.clone(),
        default_model_selection_provider: subagent_default_model_selection_provider_cell.clone(),
        checkpoints: workflow_checkpoints.clone(),
        status_sink: local_workflow_status_sink.clone(),
    });
    let workflow_policy_enabled = tool_workflow::workflows_enabled(false);
    let workflow_size_guideline_state =
        lingxi_core::host::session_flags::WorkflowSizeGuidelineState::new(
            workflow_size_guideline.as_wire(),
            false,
            workflow_size_guideline_is_default,
        )
        .expect("mobile workflowSizeGuideline must be valid");
    let dynamic_workflows_gate = lingxi_core::host::session_flags::DynamicWorkflowsGate::new(
        workflow_policy_enabled && workflow_session_enabled,
        !workflow_policy_enabled,
    );
    let mut workflow_tool_builder = tool_workflow::WorkflowTool::new(Some(
        workflow_launcher.clone() as Arc<dyn tool_workflow::WorkflowLauncher>,
    ))
    .with_current_cwd(workflow_cwd)
    .with_size_guideline_state(workflow_size_guideline_state.clone())
    .with_size_guideline_source(
        workflow_size_guideline,
        false,
        workflow_size_guideline_is_default,
    )
    .with_dynamic_workflows_gate(dynamic_workflows_gate.clone())
    .with_session_enabled(workflow_session_enabled);
    if !crate::bundled_skills_policy::bundled_workflows_admitted(disable_bundled_skills, None) {
        workflow_tool_builder =
            workflow_tool_builder.with_allowed_builtin_workflow_names(Vec::new());
    }
    let workflow_tool = Arc::new(
        workflow_tool_builder
            .with_plugin_workflows(plugin_workflow_registry.clone())
            .with_permission_gate(perms.clone())
            .with_permission_policy(
                boot_permission_policy
                    .clone()
                    .expect("mobile workflow permission policy is always wired"),
            ),
    );
    *workflow_tool_slot.write().await = Some(workflow_tool.clone());
    tools.register_builtin(workflow_tool.clone());
    if cfg.inline_visualization {
        let store =
            crate::inline_visualization::shared_store(tool_ctx.fs.clone(), &cfg.lingxi_home);
        crate::inline_visualization::register_tool(&mut tools, tool_ctx.clone(), store);
    }
    if cfg.local_apps {
        let visualizations = cfg.inline_visualization.then(|| {
            crate::inline_visualization::shared_store(tool_ctx.fs.clone(), &cfg.lingxi_home)
        });
        let app_service = crate::mobile::unified_local_apps::MobileLocalAppServiceHandle::new(
            cfg.lingxi_home.clone(),
            mobile_linux.clone(),
            if cfg!(target_os = "ios") {
                "ios"
            } else {
                "android"
            }
            .into(),
        )
        .map_err(|error| MobileBuildError::Orchestrator(error.to_string()))?;
        let app_host = Arc::new(crate::mobile::local_app_tools::MobileProjectAppHost {
            service: app_service,
            config_home: cfg.lingxi_home.clone(),
            active_session_uuid: active_session_uuid.clone(),
            catalog: app_agent_catalog.clone(),
        });
        tools.register_builtin(Arc::new(
            tool_ui::desktop_local_app::DesktopLocalAppTool::new(
                tool_ctx.clone(),
                cfg.lingxi_home.clone(),
                visualizations,
            )
            .with_host(app_host),
        ));
    }
    let device_skill_tools = tools
        .available_tools(&tool_api::tool_trait::ToolStaticContext::default())
        .into_iter()
        // A Chat owner may use installed apps, but it must not advertise or
        // preload the bundled authoring workflow.
        .filter(|tool| {
            cfg.session_mode != session::jsonl::SessionMode::Chat
                || tool.name() != local_app::TOOL_NAME
        })
        .map(|tool| tool.name().to_owned())
        .collect::<Vec<_>>();
    let live_mcp_tool_ctx = tool_ctx.clone();
    let initial_mcp_tool_ctx = live_mcp_tool_ctx.clone();
    for (connection_id, mcp_tools) in
        tool_mcp::build_registered_mcp_tools(&mcp_registry, tool_ctx).await
    {
        tools.register_mcp_tools(connection_id, mcp_tools);
    }
    let tools = Arc::new(tools);
    let child_skill_listing_provider = wired_skill_listing_provider.clone();
    tools.set_bash_precommit_skills_provider(move || {
        let provider = child_skill_listing_provider.clone();
        async move {
            let snapshot = provider.skill_listing_snapshot().await?;
            provider.bash_precommit_skills(&snapshot.entries).await
        }
    });
    // Oracle `kq` — publish the read-auto-allow probe now that BOTH inputs
    // exist: the policy, and the FINAL tool list. Earlier means an unknown tool
    // list (which the probe answers `false` for); later means after the file
    // tools can already run. With no policy there is nothing to evaluate, so
    // the probe stays unpublished and `read_auto_allowed` keeps answering
    // `false` — the fail-safe answer.
    if let Some(policy) = boot_permission_policy.clone() {
        lingxi_core::host::read_auto_allow::set_read_auto_allow_probe(Arc::new(
            permission::read_auto_allow::PolicyReadAutoAllow::new(policy, tools.all_names()),
        ));
    }

    // MCP servers may change their tool catalog after initialization. Keep the
    // mobile ToolRegistry in sync with the same generation-checked refresh path
    // used by desktop; otherwise settings changes and list_changed events only
    // update the MCP registry while the model continues seeing stale tools.
    {
        let mcp_registry_weak = Arc::downgrade(&mcp_registry);
        let live_tools = tools.clone();
        tokio::spawn(async move {
            let mut recovery = std::collections::VecDeque::new();
            loop {
                let from_recovery = !recovery.is_empty();
                let change = if let Some(change) = recovery.pop_front() {
                    change
                } else {
                    match mcp_catalog_changes.recv().await {
                        Ok(change) => change,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                            let Some(registry) = mcp_registry_weak.upgrade() else {
                                break;
                            };
                            tracing::warn!(
                                target: "lingxi_harness_runtime::mobile::mcp",
                                skipped,
                                "MCP catalog refresh receiver lagged; refreshing every connected catalog"
                            );
                            let refreshed = tool_mcp::build_registered_mcp_tools(
                                registry.as_ref(),
                                live_mcp_tool_ctx.clone(),
                            )
                            .await;
                            live_tools.replace_mcp_tools(refreshed);
                            recovery.extend(registry.catalog_refresh_snapshot().await);
                            continue;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                };
                let Some(registry) = mcp_registry_weak.upgrade() else {
                    break;
                };

                let publication = !from_recovery && change.telemetry_cause.is_none();
                if publication || change.retired_connection_id.is_some() {
                    let refreshed = tool_mcp::build_registered_mcp_tools(
                        registry.as_ref(),
                        live_mcp_tool_ctx.clone(),
                    )
                    .await;
                    live_tools.replace_mcp_tools(refreshed);
                    if publication {
                        continue;
                    }
                }

                tracing::debug!(
                    target: "lingxi_harness_runtime::mobile::mcp",
                    server = %change.server_name,
                    catalog = ?change.kind,
                    "Received MCP list_changed notification, refreshing catalog"
                );
                match registry.refresh_catalog(&change).await {
                    Ok(Some(_)) if change.kind == mcp::McpCatalogKind::Tools => {
                        let refreshed = tool_mcp::build_registered_mcp_tools(
                            registry.as_ref(),
                            live_mcp_tool_ctx.clone(),
                        )
                        .await;
                        live_tools.replace_mcp_tools(refreshed);
                    }
                    Ok(_) => {}
                    Err(error) => {
                        tracing::warn!(
                            target: "lingxi_harness_runtime::mobile::mcp",
                            server = %change.server_name,
                            catalog = ?change.kind,
                            %error,
                            "Failed to refresh MCP catalog; keeping the previous catalog"
                        );
                    }
                }
            }
        });
    }

    // v3 Phase 1: fill the spawner's set-once cells now that the registry
    // exists (desktop (5.46f) mirror): subagents dispatch through the SAME
    // `Arc<ToolRegistry>` as the main loop, gated by the SAME permission
    // gate; the agent catalog serves the builtin definitions (incl.
    // `workflow-subagent`); the deferred workflow invoker + status sink bind
    // to their real targets.
    //
    // P1.8: this MUST be `plugin_agent_catalog` itself, not a fresh
    // `Vec`-seeded catalog of equal starting content — `plugin_manager` above
    // was built `.with_agent_catalog(plugin_agent_catalog.clone())`, so a
    // plugin-declared agent lands in whichever catalog this cell is filled
    // with. A second, separately-allocated catalog here would make the
    // subagent spawner (the actual invocation path) permanently blind to
    // anything `plugin_manager` ever registers, even though both catalogs
    // start out holding the identical builtin definitions.
    let _ = subagent_tool_registry_cell.set(tools.clone());
    let _ = subagent_agent_catalog_cell.set(plugin_agent_catalog.clone());
    let _ = subagent_hook_executor_cell.set(hooks.clone());
    let _ = subagent_skill_loader_cell.set(agent_skill_loader);
    // Phase 2 Plugin agents declare frontmatter `skills:`. Their preload cell
    // therefore reads the same live registry as the Skill tool and listing;
    // bare agent entries resolve through the agent's plugin namespace.
    local_workflow_invoker.set(Arc::new(
        tool_api::RegistryToolInvoker::new(tools.clone()).with_gate(perms.clone()),
    ));
    memory_invoker.set(Arc::new(
        tool_api::RegistryToolInvoker::new(tools.clone())
            .with_gate(perms.clone())
            .with_read_file_state(read_state_map.clone())
            .with_background_owned(true),
    ));
    local_workflow_status_sink.bind(task_registry.clone());
    let parked_agent_restore_inheritance = lingxi_core::host::SubagentInheritance {
        tool_invoker: Arc::new(
            tool_api::RegistryToolInvoker::new(tools.clone()).with_gate(perms.clone()),
        ),
        budget: budget_enforcer.clone(),
    };

    // Keep normal main-session roots available while dormant. The live
    // auto-memory gate controls recall, writes and model-facing instructions;
    // disabling memory never creates or reads the memory directory.
    let memory_runtime: Arc<dyn lingxi_core::host::RuntimeSpawner> =
        Arc::new(platform_posix_minimal::runtime::PosixRuntime::new());
    let mut memory_active = memory::auto_memory_enabled(
        &memory::AutoMemoryEnv::from_process_env(),
        provider_settings.auto_memory_enabled,
    );
    let memory_directory = if !cfg.app_agent_host && !cfg.scheduler_controller {
        let home = cfg
            .lingxi_home
            .parent()
            .map(std::path::Path::to_path_buf)
            .unwrap_or_else(|| cwd.clone());
        // The transcript's stable logical project identity survives mobile
        // mount changes; a host backing-directory path must not create a
        // second memory namespace for the same conversation project.
        let memory_project_root = mobile_memory_project_root(&cfg);
        let directory = memory::memdir::paths::resolve_auto_memory_directory(
            &cfg.lingxi_home,
            &memory_project_root,
            &home,
            auto_memory_directory_setting.as_deref(),
        );
        if memory_active {
            if let Err(error) = tokio::fs::create_dir_all(&directory).await {
                tracing::warn!(%error, path = %directory.display(), "auto-memory directory unavailable");
                memory_active = false;
            }
        }
        Some(directory)
    } else {
        None
    };
    let memdir_prefetch = memory_directory.as_ref().map(|directory| {
        let mut roots = memory::memdir::paths::memdir_roots_at(&cfg.lingxi_home, &cwd, false);
        roots.user_memdir = directory.clone();
        let prefetch = Arc::new(memory::prefetch::MemoryPrefetch::new(
            Arc::new(memory::selector::MemorySelector::new(Arc::new(
                sidequery::ProviderSideQueryClient::from_service(api_service.clone()),
            ))),
            memory_runtime.clone(),
            roots,
        ));
        prefetch.set_enabled(memory_active);
        prefetch
    });

    // Audit fix (#3): autocompaction parity with desktop. Build the real
    // CompactionOrchestrator backed by a forked summary side-query over the SAME
    // device HTTP transport + cfg.api_key the memdir-prefetch uses; nothing here
    // needs a desktop-only primitive. Without this the orchestrator's compaction
    // stays None, the proactive `maybe_compact_before_call` is a strict no-op, and
    // a long mobile session fails at the wire on context-window overflow with no
    // summary recovery. The same `cache_safe_slot` is handed to BOTH the forked
    // summarizer and the orchestrator so the turn loop's per-call snapshot is what
    // the summary call replays. (This is the ordinary M3 autocompaction layer, NOT
    // the flag-gated CONTEXT_COLLAPSE/REACTIVE_COMPACT path.) Built before
    // `orch_cfg` is moved into the orchestrator so it can read `orch_cfg.model`.
    //
    // The autocompact threshold follows the session's CURRENT model
    // (`with_model_derived_threshold`); this expression is only the seed for the
    // model the session boots on — the proactive pre-call trigger re-resolves it
    // per call.
    let cache_safe_slot = Arc::new(sidequery::CacheSafeParamsSlot::new());
    let compaction_side_query: Arc<dyn sidequery::SideQueryClient> = Arc::new(
        sidequery::ProviderSideQueryClient::from_service(api_service.clone()),
    );
    let forked_runner = Arc::new(
        sidequery::ForkedAgentRunner::new()
            .with_side_query_client(compaction_side_query, orch_cfg.model.clone()),
    );
    let compactor = Arc::new(
        compaction::CompactionOrchestrator::with_autocompactor(
            compaction::Autocompactor::with_forked_runner(
                forked_runner.clone(),
                cache_safe_slot.clone(),
            ),
            compaction::thresholds::auto_compact_threshold(&orch_cfg.model, &[]),
        )
        .with_model_derived_threshold(),
    );

    let mod_settings_reader_paths = ::configuration_admin::settings_bridge::SettingsPaths {
        lingxi_home: cfg.lingxi_home.clone(),
        project_dir: cwd.clone(),
    };
    // Mobile currently has no managed-settings tier; this is the same empty
    // overlay previously exposed by its SettingsContext, shared with the Mod
    // reader rather than implying a separate policy source.
    let mod_settings_managed = ::configuration_admin::settings_bridge::empty_settings_source();
    let mut mod_settings_active = ::configuration_admin::settings_bridge::active_settings_baseline(
        &mod_settings_reader_paths,
        &mod_settings_managed,
    )
    .map_err(|error| {
        MobileBuildError::Orchestrator(
            ::configuration_admin::settings_bridge::settings_error_message(&error),
        )
    })?;
    let region_value = serde_json::to_value(provider_region).expect("region serializes");
    mod_settings_active
        .set_field(
            "providerRegion",
            lingxi_core::types::utf16_json::Utf16JsonProjection::from_serde_value(&region_value)
                .expect("provider region is valid source JSON"),
        )
        .map_err(|error| MobileBuildError::Orchestrator(error.to_string()))?;
    let mod_settings_active = Arc::new(std::sync::RwLock::new(mod_settings_active));

    let mod_prompt_output = output.clone();
    let expansion_hook_executor = hooks.clone();
    let mut orch_inner = ConversationOrchestrator::new_with_streaming(
        orch_cfg,
        api_client,
        streaming_api,
        tools.clone(),
        hooks,
        perms,
        output,
        memory,
        logical_cwd.clone(),
    )
    .with_mod_settings_reader(Arc::new(
        super::settings_commands::MobileModSettingsReader::new(
            mod_settings_reader_paths,
            mod_settings_active.clone(),
            mod_settings_managed.clone(),
        ),
    ))
    .with_hook_agent_inheritance(parked_agent_restore_inheritance.clone())
    .with_dynamic_workflows_gate(dynamic_workflows_gate)
    .with_model_resolution_context_provider(model_resolution_context_provider.clone())
    .with_native_model_settings_snapshot(crate::native_model_settings::snapshot(
        super::provider_services::mobile_effective_settings(&cfg)
            .ok()
            .as_ref(),
    ))
    .with_workflow_size_guideline(workflow_size_guideline_state)
    .with_session_id(main_session_id)
    .with_conversation_mode(cfg.session_mode)
    // P0.2: attach the SAME `HookRegistry` the executor reads so `list_hooks`
    // reports the loaded settings hooks (the executor fires against it; this
    // exposes it for inspection — mobile sibling of desktop's
    // `.with_hook_registry(hook_registry)`).
    .with_hook_registry(hook_registry.clone())
    .with_vision_delegation(vision_delegation_enabled)
    // FIX A: hand the orchestrator the resolved claude-home so its hook payloads
    // carry a deterministically-computed `transcript_path` (claude-code
    // `getTranscriptPathForSession`) even though no `JsonlWriter` is wired —
    // mobile sibling of desktop's `.with_config_home(cfg.lingxi_home.clone())`.
    .with_config_home(cfg.lingxi_home.clone())
    .with_workspace_trusted(cfg.workspace_trusted)
    .with_hooks_restricted(hooks_restricted || disable_all_hooks)
    // Audit fix (#15): the orchestrator shares the ONE AnalyticsBus (so its
    // events ride the same sink as the ApiService + tools) + the session
    // CostTracker (desktop parity; accumulates the running session cost total).
    .with_analytics_bus(analytics_bus)
    .with_observer_pairings(observer_pairings.clone())
    .with_cost_tracker(cost_tracker)
    .with_cost_session_switcher(transcript_sessions.clone())
    .with_api_calls_counter(api_calls_recorded)
    .with_new_diagnostics_source(lsp_diagnostics.diagnostics_source(
        Some(std::fs::canonicalize(&cwd).unwrap_or_else(|_| cwd.clone())),
        None,
    ))
    // Audit fix (#3): attach the compactor + the shared cache-safe slot so the
    // turn loop autocompacts before context-window overflow (desktop parity).
    .with_compaction(compactor)
    .with_idle_compaction_enabled(cfg.idle_compaction_enabled)
    .with_cache_safe_slot(cache_safe_slot)
    // Post-turn suggestions share the same provider and cached parent prefix.
    .with_recap_runner(forked_runner)
    // Audit fix (#13): per-turn V2 `<task-reminder>` over the file-backed
    // TodoStore (tool_task IS registered on mobile) — mirror of desktop.
    .with_todo_reminder_tasks(Arc::new(
        orchestrator::TodoStoreReminderTasks::with_config_home(cfg.lingxi_home.clone()),
    ))
    // v3 Phase 1: drain terminal-not-notified background tasks (workflows)
    // into the per-turn `<task-notification>` reminder — the model learns a
    // launched workflow finished on the next turn (desktop mirror).
    .with_task_notifications(Arc::new(orchestrator::RegistryTaskNotifications::new(
        task_registry.clone() as Arc<dyn lingxi_core::host::task_registry::TaskRegistryHandle>,
        orchestrator::task_notifications_provider::TaskDeliveryHostFacts::default(),
    )))
    // SKILLLIST.1: enumerate model-invocable skills each turn so the model
    // can discover bundled and user skills. Reads the shared registry lazily;
    // the registry is populated after the orchestrator handle is available.
    .with_skill_listing(wired_skill_listing_provider.clone())
    // P1-06: share the ONE `readFileState` map with the file tools (created
    // above) so post-compact file restore + staleness consumers see a tool's
    // `readFileState.set` — mirror of desktop.
    .with_read_state_map(read_state_map)
    // Task 5 (worktree 206 session-cwd plumbing): share the SAME
    // `Arc<SessionCwd>` the tool context reads, so the system prompt's env
    // block and the conditional-rules memory cache stay consistent with the
    // tool-facing cwd source (mobile mirror of desktop's
    // `.with_session_cwd(session_cwd)`; inert today — see the binding note
    // above).
    .with_session_cwd(session_cwd.clone());
    // Keep the mobile request adapter and orchestrator on the same persisted
    // device preference. The adapter reads this flag when building the next
    // provider request; the handle exposes it to native controls.
    orch_inner = orch_inner.with_fast_mode(fast_flag);
    if let Some(selection) = persisted_reasoning_selection {
        orch_inner.initialize_reasoning_selection_for_model(
            &default_model_id,
            default_model_profile.as_deref(),
            selection,
        );
    }
    // PathAtlas S3: prompt probes (memory hierarchy, git status, file tree)
    // must read the HOST directory backing the guest session cwd while the
    // env block displays the guest path itself. Live table: external mounts
    // added later still resolve.
    orch_inner = if let Some(runtime) = mobile_linux.clone() {
        orch_inner.with_prompt_probe_cwd_resolver(std::sync::Arc::new(move |path| {
            mobile_linux_api::map_guest_path_to_host(
                &path.to_string_lossy(),
                &runtime.current_mounts(),
            )
            .unwrap_or_else(|| path.to_path_buf())
        }))
    } else {
        orch_inner
    };
    if let Some(environment) = mobile_runtime_environment.clone() {
        let runtime = mobile_linux.clone();
        let has_mobile_linux_guest = matches!(
            environment.tool_runtime,
            lingxi_core::host::MobileToolRuntime::MobileLinuxGuest
        );
        let resolver = Arc::new(move |path: &std::path::Path| {
            let mounts = runtime
                .as_ref()
                .map(|runtime| runtime.current_mounts())
                .unwrap_or_default();
            model_visible_mobile_cwd(path, &mounts, has_mobile_linux_guest)
        });
        orch_inner = orch_inner
            .with_mobile_runtime_environment(environment)
            .with_mobile_workspace_cwd_resolver(resolver);
    }
    orch_inner = orch_inner
        .with_mcp_registry(mcp_registry.clone())
        .with_task_registry(task_registry.clone())
        .with_mod_agent_name_registry(subagent_spawner_arc.agent_name_registry());
    if !cfg.app_agent_host && !cfg.scheduler_controller {
        orch_inner = orch_inner.with_jsonl_writer(session_writer.clone());
    }
    // P0.1 (gated): attach the memdir prefetch when enabled above.
    if let Some(prefetch) = memdir_prefetch {
        orch_inner = orch_inner
            .with_memory_prefetch(prefetch)
            .with_memory_preferences_provider(mobile_memory_preferences_provider(
                &cfg,
                mobile_workspace_cwd_provider,
            ));
    }
    if let Some(directory) = memory_directory {
        orch_inner = orch_inner.with_auto_memory(Arc::new(orchestrator::AutoMemoryHandle::new(
            directory.clone(),
            subagent_spawner.clone(),
            memory_invoker,
            budget_enforcer.clone(),
            memory_runtime.clone(),
        )));
        let flag =
            telemetry::feature_flags::flag_value("tengu_onyx_plover", serde_json::Value::Null);
        let scheduler = Arc::new(tasks::auto_dream::AutoDreamScheduler::new(
            Arc::new(tasks::auto_dream::LocalAutoDreamStorage::new(Arc::new(
                cron::scheduler::pid_alive_check,
            ))),
            task_registry.clone(),
            clock.clone(),
            memory_runtime,
        ));
        orch_inner = orch_inner.with_auto_dream(
            scheduler,
            tasks::auto_dream::AutoDreamRunContext {
                current_session_id: main_session_uuid.clone(),
                prompt_context: tasks::DreamPromptContext {
                    memory_directory: memory::memdir::paths::memory_directory_prompt_path(
                        &directory,
                    ),
                    transcript_directory: transcript_path
                        .parent()
                        .unwrap_or(&cfg.lingxi_home)
                        .to_string_lossy()
                        .into_owned(),
                    additional_context: None,
                    team_memory: false,
                    mcp_memory: false,
                },
                gates: tasks::auto_dream::AutoDreamGates {
                    auto_memory_enabled: memory_active,
                    setting: provider_settings.auto_dream_enabled,
                    is_sdk: memory_sdk_entrypoint,
                    ..Default::default()
                }
                .with_flag(&flag),
                config: tasks::auto_dream::AutoDreamConfig::from_flag(&flag),
                writes_permitted: true,
                fork_request: None,
                fork_wire: None,
            },
        );
    }
    // Keep the resolved provider identity when the selected model is shared
    // by multiple profiles. Session initialization does not emit switch hooks.
    if let Some(profile) = default_model_profile.as_deref() {
        orch_inner
            .seed_initial_model_profile(&default_model_id, profile)
            .await;
    }
    let orch = orchestrator::ConversationOrchestrator::into_shared(
        orch_inner.with_loop_wakeup_armed_slot(loop_wakeup_armed),
    );
    goal_proposal_host.bind(&orch);
    if !cfg.app_agent_host && !cfg.scheduler_controller {
        orch.bind_goal_workspace_trust(Arc::new(
            super::goal_workspace_trust::MobileGoalWorkspaceTrust::new(
                fs.clone(),
                session_cwd.clone(),
                cfg.lingxi_home.clone(),
                storage.clone(),
                ask_user_question_tx.filter(|_| interactive_launch),
            ),
        ));
    }
    // Install before registry population: any later error or cancelled build
    // must drain this exact composition and break its handler back edges.
    let retirement = super::MobileSessionRetirement::new(
        orch.clone(),
        shared_command_registry.clone(),
        task_registry.clone(),
        subagent_spawner_arc.clone(),
        retirement_receipt,
    );
    if let Some(initial) = &initial_session {
        let permission = initial
            .permission_mode
            .as_deref()
            .filter(|mode| *mode != "plan")
            .map(permission::permission_mode_from_cli_string)
            .unwrap_or(resolved_permission_mode);
        orch.restore_captured_session_history_with_goal(
            initial.id,
            &initial.messages,
            &initial.replayed.messages,
            false,
            permission,
            initial.mode,
            &initial.source,
            initial.replayed.runtime_metadata.last_achieved_goal.clone(),
        )
        .await
        .map_err(|error| MobileBuildError::Orchestrator(format!("restore session: {error}")))?;
    }
    if !cfg.app_agent_host {
        orch.initialize_conversation_mode().await.map_err(|error| {
            MobileBuildError::Orchestrator(format!("initialize session mode: {error}"))
        })?;
    }
    root_instruction_provider
        .bind(&orch)
        .map_err(MobileBuildError::Orchestrator)?;
    let mod_session: Arc<dyn hooks::mods::ModSessionContext> = orch.clone();
    hook_registry
        .write()
        .await
        .attach_mod_background_context(Arc::downgrade(&mod_session));
    orch.enable_goal_retries();
    orch.attach_owned_session_switches();
    let main_report_waker = Arc::new(crate::main_report_waker::MainReportWakeRouter::new(
        Arc::new(crate::main_report_waker::DirectMainReportWaker::new(&orch)),
    ));
    orch.set_main_report_waker(main_report_waker.clone());
    task_registry.bind_reporting_admission(Arc::downgrade(
        &(orch.clone() as Arc<dyn lingxi_core::host::handback::ReportingAdmission>),
    ));

    // v3 Phase 1: publish the shared output-token pool + turn baseline to the
    // LocalWorkflow handler's cells now that the orchestrator exists — the
    // workflow script's `budget.spent()` reads the SAME pool as the main loop
    // (desktop (9014) mirror).
    let _ = local_workflow_output_pool.set(orch.output_token_pool());
    let _ = local_workflow_turn_baseline.set(orch.turn_start_output_baseline());
    {
        let session = orch.session();
        let selection_context_provider = model_resolution_context_provider.clone();
        let last_selection = Arc::new(std::sync::Mutex::new(session.try_lock().ok().and_then(
            |state| {
                let context = selection_context_provider
                    .context_for_route(&state.model, state.model_profile.as_deref())
                    .ok()?;
                Some(agent::DefaultModelSelection {
                    model: state.model.clone(),
                    model_profile: context
                        .route
                        .profile
                        .clone()
                        .or(state.model_profile.clone()),
                    model_resolution_context: context,
                })
            },
        )));
        let _ = subagent_default_model_selection_provider_cell.set(Arc::new(move || {
            if let Ok(state) = session.try_lock() {
                let context = selection_context_provider
                    .context_for_route(&state.model, state.model_profile.as_deref())?;
                let selection = agent::DefaultModelSelection {
                    model: state.model.clone(),
                    model_profile: context
                        .route
                        .profile
                        .clone()
                        .or(state.model_profile.clone()),
                    model_resolution_context: context,
                };
                if let Ok(mut cached) = last_selection.lock() {
                    *cached = Some(selection.clone());
                }
                return Ok(Some(selection));
            }
            Ok(last_selection.lock().ok().and_then(|cached| cached.clone()))
        }));
    }

    // Fill the hook-attachment sink's cell now that the orchestrator (and its
    // JSONL writer) exists. The sink holds a `Weak`, so this does not create an
    // orchestrator↔hook-executor reference cycle.
    hook_context_source.attach(&orch);
    hook_attachment_sink.attach(&orch);
    hook_prompt_runner.attach_with_cost_tracking(&orch);

    // H-CHG-02: wire the enforcing gate's live `set_permission_mode` auto gate to
    // the LIVE `session.model` (mutated by `/model` switches / resume), so a
    // runtime switch to `auto` on an auto-unsupported model is rejected
    // (`dUe(wi())` — claude-code `Nle`). Non-blocking `try_lock`; a contended read
    // returns `None` and the model check is skipped (fail-open). Desktop mirror.
    if let Some(cell) = loop_classifier_cell {
        let _ = cell.set(Arc::new(
            orchestrator::loop_permission_classifier::SessionLoopClassifier::new(
                &orch,
                api_service.clone(),
            ),
        ));
    }
    if let Some(cell) = live_model_provider_cell.as_ref() {
        let session = orch.session();
        let profile_auto_mode_provider = profile_auto_mode_provider.clone();
        let model_resolution_context_provider = model_resolution_context_provider.clone();
        let _ = cell.set(std::sync::Arc::new(move || {
            session.try_lock().ok().and_then(|state| {
                let context = model_resolution_context_provider
                    .context_for_route(&state.model, state.model_profile.as_deref())
                    .ok()?;
                let profile = context.route.profile.as_ref()?;
                let provider = profile_auto_mode_provider.get(profile)?.clone();
                Some(permission::LiveModelContext {
                    model: state.model.clone(),
                    provider,
                })
            })
        }));
    }

    // (8) Command registry through the mobile composition root.
    let handle: Arc<dyn OrchestratorHandle> = orch.clone();
    orch.spawn_startup_responses_websocket_prewarm();
    // Fill the shared registry slot so batch-8, the slash dispatcher, the
    // per-turn skill listing, and the Skill tool all observe ONE command set.
    let mut reg = mobile_command_registry(handle.clone());
    // Mobile has no bundled Bun/Node worker. A host can opt in only by
    // injecting a complete executor and explicit local policy facts.
    let insights_availability = command_api::builtins::InsightsCommandAvailability {
        workspace_available: Some(cfg.cwd.is_dir() && cfg.workspace_trusted),
        allow_insights: cfg.insights_policy_gate,
    };
    if insights_availability.is_available() {
        if let Some(source) = cfg.insights_source_executor.clone() {
            let side_queries: Arc<dyn sidequery::SideQueryClient> = Arc::new(
                sidequery::ProviderSideQueryClient::from_service(api_service.clone()),
            );
            let session = orch.session();
            let model_selector: Arc<dyn crate::insights::InsightsModelSelector> =
                Arc::new(crate::insights::RuntimeInsightsModelSelector {
                    session: session.clone(),
                    api: api_service.clone(),
                    model_resolution: model_resolution_context_provider.clone(),
                    main_model_source: orch.configured_model_source_handle(),
                });
            let native_prompt_context: Arc<
                dyn crate::insights::InsightsNativeSideQueryContextProvider,
            > = Arc::new(
                crate::insights::RuntimeInsightsNativeSideQueryContextProvider {
                    api: api_service.clone(),
                    // Mobile has no captured NativeSystemPrefix producer. The context
                    // provider reuses a real ApiService snapshot when present and
                    // otherwise leaves the side query on its existing SDK behavior.
                    fallback_prefix: None,
                },
            );
            let command_name_facts: Arc<
                dyn crate::insights::InsightsNativeCommandNameFactsProvider,
            > = Arc::new(
                crate::insights::RuntimeInsightsNativeCommandNameFactsProvider {
                    api: api_service.clone(),
                    session: session.clone(),
                    disable_agent_view_setting: disable_agent_view,
                },
            );
            let recommendation = Arc::new(crate::insights::RuntimeInsightsRecommendationProvider {
                permission_gate: permission_policy_gate.clone(),
                tool_context: Arc::new(initial_mcp_tool_ctx.clone()),
                api: api_service.clone(),
                session,
            });
            let provider: Arc<dyn command_api::builtins::InsightsReportProvider> =
                Arc::new(crate::insights::LocalInsightsReportProvider::new(
                    cfg.lingxi_home.clone(),
                    insights_availability,
                    side_queries,
                    model_selector,
                    native_prompt_context,
                    recommendation,
                    source,
                    command_name_facts,
                ));
            command_api::builtins::register_insights_command(&mut reg, provider);
        }
    }
    let team_onboarding_availability = command_api::builtins::TeamOnboardingCommandAvailability {
        workspace_available: Some(cfg.cwd.is_dir() && cfg.workspace_trusted),
        // Mobile is a local, app-private host. A missing fact uses its
        // explicit local default; a supplied false verdict remains a deny.
        allow_team_onboarding: cfg.team_onboarding_policy_gate.or(Some(true)),
    };
    if team_onboarding_availability.is_available() {
        let provider: Arc<dyn command_api::builtins::TeamOnboardingPromptProvider> = Arc::new(
            crate::team_onboarding::LocalTeamOnboardingPromptProvider::new(
                cfg.lingxi_home.clone(),
                cfg.cwd.clone(),
                team_onboarding_availability,
            ),
        );
        command_api::builtins::register_team_onboarding_command(&mut reg, provider);
    }
    reg.register_builtin_handler(Arc::new(
        command_api::builtins::VersionHandler::with_build_info(cfg.build_info),
    ));
    if !cfg.app_agent_host {
        crate::mobile::skill_loader::load_mobile_disk_commands_into_registry(
            &mut reg,
            &cwd,
            &cfg.lingxi_home,
            &cwd,
        )
        .await;
        crate::mobile::register_mobile_bundled_prompt_commands(&mut reg);
        crate::mobile::device_skills::register_mobile_device_skills_with_tools(
            &mut reg,
            &device_skill_tools,
            Some(tools.clone()),
        );
    }
    // `/workflows`: mobile cannot open the TUI picker, so bind the shared
    // command handler to the same live registry that powers workflow tools and
    // return the picker's snapshot as a structured command-output result.
    reg.register_builtin_handler(Arc::new(
        command_api::builtins::WorkflowsHandler::with_registry(
            task_registry.clone() as Arc<dyn lingxi_core::host::task_registry::TaskRegistryHandle>
        ),
    ));
    // Batch 8 (`/fork`, `/goal`, `/recap`, `/reload-skills`, `/skill-doctor`,
    // `/stop`): wired here in the uniffi composition root because it needs the
    // shared `Arc<tokio::sync::RwLock<CommandRegistry>>` (tokio is uniffi-only in
    // this crate's default lib build). Mobile has no on-disk custom-skill
    // discovery layer, so no managed dir / no additional dirs / safe-mode off.
    command_api::builtins::register_core_batch_8(
        &mut reg,
        handle.clone(),
        shared_command_registry.clone(),
        cwd.clone(),
        cfg.lingxi_home.clone(),
        None,
        cwd.clone(),
        Vec::new(),
        false,
        disable_agent_view,
    );
    reg.register_builtin_handler(Arc::new(mobile_reload_skills_handler(
        shared_command_registry.clone(),
        cwd.clone(),
        cfg.lingxi_home.clone(),
        cwd.clone(),
        device_skill_tools.clone(),
        tools.clone(),
        workflow_tool.clone(),
        workflow_command_snapshot.clone(),
        Vec::new(),
    )));
    // `/list-agents` reads this mobile session's live task and name stores.
    // Mobile is a local app-private host, so use its explicit local-default
    // verdict; no process environment or remote feature service is consulted.
    let list_agents_availability =
        command_api::builtins::list_agents::ListAgentsCommandAvailability {
            harbor_kite_enabled: Some(true),
        };
    let list_agents_provider: Arc<dyn command_api::builtins::list_agents::ListAgentsProvider> =
        Arc::new(super::list_agents::MobileListAgentsProvider::new(
            task_registry.clone() as Arc<dyn lingxi_core::host::task_registry::TaskRegistryHandle>,
            subagent_spawner_arc.agent_name_registry(),
            list_agents_availability,
        ));
    command_api::builtins::list_agents::register(&mut reg, list_agents_provider);
    *shared_command_registry.write().await = reg;
    shared_command_registry
        .write()
        .await
        .set_session_skill_allowlist(cfg.session_skill_allowlist.clone());
    // Recorded installs are the same canonical manifests used by Desktop.
    // Register after the command registry assignment so materialized commands
    // and skills remain visible to the live dispatcher. Discovery resolves
    // dependency order and manifest defaultEnabled, while explicit layer values win.
    let plugin_discovery_context = plugin::PluginDiscoveryContext::new(
        cwd.clone(),
        orch.project_root(),
        plugin_archive_session.clone(),
    );
    if !cfg.app_agent_host {
        for (id, manifest, install_dir) in plugin::discover_effective_plugins(
            &cfg.lingxi_home.join("plugins"),
            &enabled_plugins,
            &plugin_discovery_context,
        )
        .await
        {
            if let Err(error) = plugin_manager.enable(&id, manifest, install_dir).await {
                tracing::warn!(%error,"installed mobile plugin could not be loaded");
            }
        }
    }
    workflow_command_snapshot.refresh().await;
    let prompt_paths_orch = orch.clone();
    let bundled_prompt_model_orch = orch.clone();
    let workflow_prompt_availability_orch = orch.clone();
    let expansion_ctx_orch = orch.clone();
    let skill_prompt_transformer = crate::skill_prompt::mod_skill_prompt_transformer(
        hook_registry.clone(),
        mod_session.clone(),
        mod_prompt_output,
    );
    let dispatcher = RegistrySlashDispatcher::new(shared_command_registry.clone())
        .with_command_snapshot_provider(command_snapshot_provider)
        .with_skill_prompt_transformer(skill_prompt_transformer)
        .with_expansion_hooks(
            expansion_hook_executor,
            std::sync::Arc::new(move || {
                let orch = expansion_ctx_orch.clone();
                Box::pin(async move { orch.expansion_hook_context().await })
            }),
        )
        .with_prompt_paths(Arc::new(move || {
            (
                prompt_paths_orch.project_root(),
                prompt_paths_orch.current_cwd(),
            )
        }))
        .with_bundled_prompt_model(Arc::new(move || {
            let orch = bundled_prompt_model_orch.clone();
            Box::pin(async move { orch.bundled_prompt_model().await.map(Some) })
        }))
        .with_bundled_prompt_availability(Arc::new(move || {
            let orch = workflow_prompt_availability_orch.clone();
            Box::pin(async move {
                command_api::BundledPromptAvailability {
                    available_tool_names: Some(
                        orch.current_effective_tool_name_projections().await,
                    ),
                    // No mobile PolicyVerdictState exists, so the current
                    // local remembered-core set is empty.
                    workflow_authoring_base_allowed: false,
                }
            })
        }))
        .with_skill_usage_session(skill_usage_session);
    let dispatcher = {
        let background_command_handle = handle.clone();
        dispatcher
            .with_background_prompt_launcher(Arc::new(move |prompt| {
                let handle = background_command_handle.clone();
                Box::pin(async move {
                    handle
                        .fork_conversation(&prompt)
                        .await
                        .map(|outcome| {
                            let tail =
                                &outcome.agent_id[outcome.agent_id.len().saturating_sub(4)..];
                            let mut units = "\u{2442} started code-review in background as "
                                .encode_utf16()
                                .collect::<Vec<_>>();
                            units.extend(outcome.name.string_units("").unwrap_or_default());
                            units.extend(format!(" ({tail})").encode_utf16());
                            lingxi_core::types::utf16_json::Utf16JsonProjection::root_string(
                                String::from_utf16_lossy(&units),
                                units,
                            )
                            .expect("background launch text is a valid UTF-16 string")
                        })
                        .map_err(|error| error.to_string())
                })
            }))
            // The provider checks the actual host shell and permission policy.
            .with_shell_expansion(shell_expansion_provider)
    };
    // MP-1 (mobile sibling of `harness_runtime::desktop::build`): hand the dispatcher the
    // enforcing gate so each input's frontmatter `disallowed-tools` reaches
    // `alwaysDenyRules.command` (upstream `Tbt`). Wiring only one root would
    // leave the field silently inert on the other.
    let dispatcher = dispatcher.with_permission_gate(permission_policy_gate.clone());

    if interactive_launch {
        let preference = permission_preference::load(&cfg.lingxi_home);
        if initial_session.is_none()
            && (preference == Some(PermissionMode::Plan)
                || (preference.is_none() && legacy_plan_default))
        {
            orch.set_plan_mode(true).await.map_err(|error| {
                MobileBuildError::Orchestrator(format!("restore plan state: {error}"))
            })?;
        }
        if let Some(mode) = preference.filter(|mode| *mode != PermissionMode::Plan) {
            match permission_policy_gate
                .restore_session_permission_mode(mode.wire_str())
                .await
            {
                Ok(()) => requested_permission_mode = mode.wire_str().to_string(),
                Err(error) => {
                    tracing::warn!(%error, "saved mobile permission mode rejected by current policy")
                }
            }
        }
    }
    if !defer_scheduled_startup {
        if let Some(initial) = &initial_session {
            orchestrator::replay_deferred_tools_after_resume(
                &orch,
                initial.replayed.runtime_metadata.deferred_tools.clone(),
            )
            .await
            .map_err(|error| {
                MobileBuildError::Orchestrator(format!("restore deferred tools: {error}"))
            })?;
        }
    }
    // The journal is bound to the captured owner before any lifecycle hook can
    // observe the session. Its worker is started only after assembly completes.
    if !cfg.app_agent_host {
        if let Some((queue, durable_turns)) = initial_turn_queue.as_ref() {
            rebuild_mobile_prompt_dispatch_cache(queue, durable_turns, &main_session_uuid)
                .await
                .map_err(|error| {
                    MobileBuildError::Orchestrator(format!("restore turn journal: {error}"))
                })?;
        }
    }

    // (9) Session lifecycle fires (P0.2 — mobile sibling of `harness_runtime::desktop::build`
    //     §7 / §7.1). Fire `SessionStart` then `InstructionsLoaded` now that the
    //     orchestrator + the real hook registry are fully wired:
    //     - `fire_session_start("startup")`: `build_mobile` assembles exactly one
    //       fresh session per call, so the byte-faithful `source` is `"startup"`
    //       (claude-code `utils/hooks.ts` SessionStart path).
    //     - `fire_instructions_loaded()`: fires once per eager LINGXI.md /
    //       `LINGXI.local.md` the memory provider yields (load_reason
    //       `session_start`), exactly as desktop. With the default empty provider
    //       this is a no-op over zero files; with the injected `real_provider()`
    //       it fires over the real hierarchy.
    //     Both are best-effort — each discards the hook aggregate, so a failing /
    //     malformed lifecycle hook never breaks boot, and each is a strict no-op
    //     when no matching hook is registered (the common case). No matching
    //     `SessionEnd` is fired here: like desktop, `build_mobile` returns the
    //     runtime and the FFI host drops it with no hook-capable teardown seam.
    let startup_orchestrator = orch.clone();
    let startup_deferred_tools = defer_scheduled_startup
        .then(|| {
            initial_session
                .as_ref()
                .map(|initial| initial.replayed.runtime_metadata.deferred_tools.clone())
        })
        .flatten();
    let startup_is_resume = initial_session.is_some();
    let startup_enabled = !cfg.app_agent_host && !cfg.scheduler_controller;
    let startup_registry = shared_command_registry.clone();
    let startup_cwd = cwd.clone();
    let startup_home = cfg.lingxi_home.clone();
    let startup_device_tools = device_skill_tools.clone();
    let startup_tools = tools.clone();
    let startup_workflow_tool = workflow_tool.clone();
    let startup_workflow_commands = workflow_command_snapshot.clone();
    let startup: std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<(), MobileBuildError>> + Send>,
    > = Box::pin(async move {
        if let Some(deferred_tools) = startup_deferred_tools {
            orchestrator::replay_deferred_tools_after_resume(&startup_orchestrator, deferred_tools)
                .await
                .map_err(|error| {
                    MobileBuildError::Orchestrator(format!("restore deferred tools: {error}"))
                })?;
        }
        if startup_enabled {
            let session_start = startup_orchestrator
                .fire_session_start(if startup_is_resume {
                    "resume"
                } else {
                    "startup"
                })
                .await;
            if session_start.reload_skills {
                let handler = mobile_reload_skills_handler(
                    startup_registry,
                    startup_cwd.clone(),
                    startup_home,
                    startup_cwd,
                    startup_device_tools,
                    startup_tools,
                    startup_workflow_tool,
                    startup_workflow_commands,
                    Vec::new(),
                );
                if let Some(parsed) = parse_slash_command(&"/reload-skills".into()) {
                    let _ = handler.handle(&parsed).await;
                }
            }
            startup_orchestrator.fire_instructions_loaded().await;
        }
        Ok(())
    });
    let scheduled_startup = if defer_scheduled_startup {
        Some(startup)
    } else {
        startup.await?;
        None
    };
    // Publish the effective boot mode as an authoritative event. Auto may be
    // downgraded to Default by the model/provider/killswitch gate, so clients
    // must not infer the effective value from their persisted preference.
    let initial_permission_mode = orch
        .permission_mode()
        .unwrap_or_else(|| PermissionMode::Auto.wire_str().to_string());
    event_sink
        .emit(ClientEvent::PermissionModeChanged {
            mode: initial_permission_mode.clone(),
        })
        .await;
    if !cfg.app_agent_host && !cfg.scheduler_controller {
        let mode = super::lower_session_mode(orch.conversation_mode().await.mode);
        let event = if let Some(initial) = &initial_session {
            ClientEvent::SessionResumed {
                session_id: main_session_uuid.clone(),
                mode,
                messages: client::adapter::lowering::lower_replayed_transcript(&initial.replayed),
            }
        } else {
            ClientEvent::SessionStarted {
                session_id: main_session_uuid.clone(),
                mode,
            }
        };
        event_sink.emit(event).await;
    }

    let app_agent_factory = Arc::new(crate::mobile::app_agent::AppAgentFactory {
        config_home: cfg.lingxi_home.clone(),
        api: api_service.clone(),
        context: side_chat_context.clone(),
        model_resolution: model_resolution_context_provider.clone(),
        host_hooks: hook_registry.clone(),
        pricing: app_agent_pricing,
    });
    let _ = app_agent_catalog.set(Arc::downgrade(&app_agent_factory));
    if cfg.local_apps && cfg.app_agent_host {
        let service = crate::mobile::unified_local_apps::MobileLocalAppServiceHandle::new(
            cfg.lingxi_home.clone(),
            mobile_linux.clone(),
            if cfg!(target_os = "ios") {
                "ios"
            } else {
                "android"
            }
            .into(),
        )
        .map_err(|error| MobileBuildError::Orchestrator(error.to_string()))?;
        service
            .attach_agent_factory(app_agent_factory.clone())
            .await
            .map_err(MobileBuildError::Orchestrator)?;
    }
    let side_chat_factory = Arc::new(super::side_chat::MobileSideChatFactory {
        api: api_service,
        context: side_chat_context,
        commands: shared_command_registry.clone(),
    });
    let workspace_catalog = super::workspace_commands::MobileWorkspaceCatalog {
        registry: shared_command_registry.clone(),
        agents: plugin_agent_catalog.clone(),
        config_home: cfg.lingxi_home.clone(),
        home: cfg.lingxi_home.parent().unwrap_or(&cfg.cwd).to_path_buf(),
        device_skill_tools: device_skill_tools.clone(),
        media_tools: tools.clone(),
        workflow_tool: workflow_tool.clone(),
        workflow_commands: workflow_command_snapshot.clone(),
    };
    workspace_catalog
        .reload(&cwd, &[])
        .await
        .map_err(MobileBuildError::Orchestrator)?;
    Ok(MobileRuntime {
        scheduled_startup: StdMutex::new(scheduled_startup),
        provider_account_catalog,
        session_cwd,
        provider_catalog,
        official_catalog: cfg.startup_catalog.clone(),
        catalog_refresh: _catalog_refresh,
        catalog_observer: StdMutex::new(None),
        plugin_archive_session,
        side_chat_factory,
        app_agent_factory,
        provider_region,
        media_service: if cfg.app_agent_host {
            None
        } else {
            cfg.media_service.clone()
        },
        media_attachment_handle: if cfg.app_agent_host {
            None
        } else {
            cfg.media_attachment_handle.clone()
        },
        media_attachment_confirmed_callback: if cfg.app_agent_host {
            None
        } else {
            cfg.media_attachment_confirmed_callback.clone()
        },
        media_conversation_attachment: if cfg.app_agent_host {
            None
        } else {
            cfg.media_conversation_attachment.clone()
        },
        media_agent_handoffs,
        settings_active: mod_settings_active,
        settings_managed: mod_settings_managed,
        audio_services,
        audio_credential_ids,
        interactive_launch,
        orchestrator: orch,
        wakeup_scheduler,
        dispatcher,
        slash_registry: shared_command_registry,
        retirement: Some(retirement),
        workspace_catalog,
        #[cfg(test)]
        wired_skill_listing_provider,
        #[cfg(test)]
        wired_skill_loader,
        #[cfg(test)]
        wired_plugin_manager: plugin_manager.clone(),
        #[cfg(test)]
        wired_plugin_workflow_registry: plugin_workflow_registry,
        #[cfg(test)]
        wired_local_workflow_handler: local_workflow_handler,
        #[cfg(test)]
        wired_workflow_tool: workflow_tool,
        plugin_manager,
        #[cfg(test)]
        wired_agent_catalog: plugin_agent_catalog,
        #[cfg(test)]
        wired_agent_name_registry: subagent_spawner_arc.agent_name_registry(),
        #[cfg(test)]
        wired_subagent_agent_catalog_cell: subagent_agent_catalog_cell,
        #[cfg(test)]
        wired_subagent_skill_loader_cell: subagent_skill_loader_cell,
        account_authority,
        permission_gate: adapter_gate,
        permission_policy_gate,
        requested_permission_mode: Arc::new(StdMutex::new(requested_permission_mode)),
        independent_plan_controls: AtomicBool::new(false),
        session_default_permission_mode: initial_permission_mode,
        listener,
        event_sink,
        session_agent_transcript_cache,
        message_output,
        session_writer,
        transcript_sessions,
        oauth_supported,
        credentials,
        account_runtime,
        mobile_linux,
        mcp_registry,
        mcp_tool_registry: tools,
        mcp_tool_context: initial_mcp_tool_ctx,
        lsp_registry: plugin_lsp_registry,
        typescript_lsp_runtime_available: mobile_lsp_ready,
        mcp_reload_generations,
        mcp_oauth_authorization_url: mcp_auth_url,
        routable_listings: default_listings.clone(),
        provider_model_catalog: full_provider_model_catalog,
        task_registry,
        workflow_checkpoints,
        workflow_status_sink: local_workflow_status_sink,
        workflow_launcher,
        active_session_uuid,
        parked_agent_restore_inheritance,
        agent_resume_gate,
        main_report_waker,
    })
}

/// Build the shared mobile session host (plan F3-04): construct the
/// handle-owned tokio runtime, build the [`MobileRuntime`] on it, and return the
/// opaque [`MobileEngineHandle`] both FFI crates re-export.
///
/// The FFI packager crates (`ios-framework` / `android-aar`) call THIS after
/// constructing the device `Platform` from the foreign callbacks — so the
/// runtime / adapter / listener wiring lives in exactly one place and iOS /
/// Android cannot drift. `listener` is the foreign [`ClientEventListener`] the
/// host registers; it is stored on the runtime and fed by the adapter.
/// `permission_sink` is where the gate's outbound permission requests go (on
/// mobile, also the listener's transport).
///
/// Off-device-deterministic: the heavy lifting is [`build_mobile`], which reads
/// nothing from `std::env`. The owned runtime is a fresh `rt-multi-thread`
/// runtime; `build_mobile` (async) is driven to completion on it via
/// `block_on`, after which it owns the orchestrator's spawned work.
///
/// # Errors
///
/// Returns [`MobileEngineError::Internal`] if the tokio runtime cannot be built
/// or [`build_mobile`] fails (effectively infallible in the current wiring).
pub fn build_mobile_engine(
    cfg: MobileConfig,
    platform: Arc<dyn Platform>,
    listener: Arc<dyn ClientEventListener>,
    permission_sink: Arc<dyn PermissionRequestSink>,
) -> Result<Arc<MobileEngineHandle>, MobileEngineError> {
    build_mobile_engine_inner(cfg, platform, listener, permission_sink, None)
}

#[doc(hidden)]
pub fn build_mobile_engine_inner(
    cfg: MobileConfig,
    platform: Arc<dyn Platform>,
    listener: Arc<dyn ClientEventListener>,
    permission_sink: Arc<dyn PermissionRequestSink>,
    streaming_override: Option<Arc<dyn StreamingApiClient>>,
) -> Result<Arc<MobileEngineHandle>, MobileEngineError> {
    // Runtime::block_on polls its root future on the calling thread. Swift's
    // cooperative executor can call this synchronous FFI entry with only a
    // 512 KiB stack, so construct the runtime and its async root on our stack.
    std::thread::Builder::new()
        .name("mobile-engine-build".into())
        .stack_size(crate::RUNTIME_THREAD_STACK_SIZE)
        .spawn(move || {
            build_mobile_engine_on_worker(
                cfg,
                platform,
                listener,
                permission_sink,
                streaming_override,
            )
        })
        .map_err(|error| MobileEngineError::Internal(format!("mobile build thread: {error}")))?
        .join()
        .map_err(|_| MobileEngineError::Internal("mobile build thread panicked".into()))?
}

fn build_mobile_engine_on_worker(
    cfg: MobileConfig,
    platform: Arc<dyn Platform>,
    listener: Arc<dyn ClientEventListener>,
    permission_sink: Arc<dyn PermissionRequestSink>,
    streaming_override: Option<Arc<dyn StreamingApiClient>>,
) -> Result<Arc<MobileEngineHandle>, MobileEngineError> {
    let mut cfg = cfg;
    let app_agent_host = cfg.app_agent_host;
    let scheduler_controller = cfg.scheduler_controller;
    if app_agent_host && cfg.media_attachment_handle.is_some() {
        return Err(MobileEngineError::Internal(
            "Local App Agent engines cannot own a media attachment".into(),
        ));
    }
    if app_agent_host {
        cfg.cwd = cfg.lingxi_home.join("local-apps/v2/agent/host");
    }
    cfg.lingxi_home = std::path::PathBuf::from(super::canonical_cwd_string(&cfg.lingxi_home));
    cfg.cwd = std::path::PathBuf::from(super::canonical_cwd_string(&cfg.cwd));
    // The handle OWNS its runtime (§0.5). A multi-thread runtime so a streaming
    // turn spawned by F3-05 runs concurrently with the FFI read path.
    //
    // The worker stack is set explicitly. A turn driven through
    // `submit(SendPrompt)` builds a deep async state machine, and on tokio's
    // 2 MiB default it overflows and aborts the process with SIGABRT — measured
    // on `host::tests::submit_resume_session_mid_turn_is_rejected`, which
    // reproduces at 2 MiB and passes at 4 MiB. It took the whole harness-runtime::mobile
    // test binary down with it, so every test ordered after it silently never
    // ran. 8 MiB is 2x the measured debug requirement; release frames are
    // smaller, but the margin at the default was clearly not there. The size is
    // reserved address space, not resident memory.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(crate::RUNTIME_THREAD_STACK_SIZE)
        .build()
        .map_err(|e| MobileEngineError::Internal(format!("tokio runtime build failed: {e}")))?;

    // SESSIONS/HISTORY: capture the session-enumerator inputs BEFORE `cfg` /
    // `platform` are moved into `build_mobile_inner`. `submit(ListSessions)`
    // reads the on-disk catalog with these (the SAME `fs` the tools use).
    let lingxi_home = cfg.lingxi_home.clone();
    let fs = platform.filesystem();
    let host_fs = fs.host_filesystem().unwrap_or_else(|| fs.clone());
    // Capture the build recipe + platform BEFORE they move into
    // `build_mobile_inner`, so the cron firing path can rebuild a fresh throwaway
    // runtime per fired job (the same pattern as `lingxi_home`/`session_cwd`/`fs`).
    let mut firer_cfg = cfg.clone();
    firer_cfg.initial_session_id = None;
    firer_cfg.initial_session_transcript_path = None;
    let firer_platform = platform.clone();
    // Construct turn ownership before the runtime so every adapter-originated
    // event is filtered/reclassified by the same connection-scoped lifecycle
    // listener used by the eventual handle.
    let active_cancel: Arc<Mutex<Option<Arc<ActiveTurn>>>> = Arc::new(Mutex::new(None));
    let durable_turns = Arc::new(DurableTurnStore::new(lingxi_home.join("mobile-turns")));
    let message_queue = Arc::new(msgqueue::MessageQueueManager::new());
    let connection_sink = ListenerSink::arc(listener.clone());
    let media_agent_handoffs = Arc::new(MobileMediaAgentHandoffQueue::default());
    let lifecycle_listener: Arc<dyn ClientEventListener> =
        Arc::new(TurnLifecycleListener::new_durable_with_media_handoffs(
            listener,
            active_cancel.clone(),
            durable_turns.clone(),
            media_agent_handoffs.clone(),
        ));

    // `build_mobile` is async; drive it on the owned runtime so any spawned work
    // it does is owned by this handle's runtime, not an ambient one.
    let (ask_user_question_tx, ask_user_question_rx) =
        tokio::sync::mpsc::channel::<tool_ui::AskUserQuestionExchange>(8);
    let inner = runtime
        .block_on(build_mobile_inner_with_ask(
            cfg,
            platform,
            lifecycle_listener,
            permission_sink,
            streaming_override,
            Some(ask_user_question_tx.clone()),
            Some(media_agent_handoffs),
            Some((message_queue.clone(), durable_turns.clone())),
            None,
            None,
            None,
            None,
            false,
        ))
        .map_err(|e| MobileEngineError::Internal(e.to_string()))?;
    let mounted_cwd = inner.session_cwd.cwd();
    firer_cfg.cwd = fs
        .translate_model_path(&mounted_cwd.to_string_lossy(), false)
        .map_err(|error| MobileEngineError::Internal(error.to_string()))?
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| mounted_cwd.clone());
    firer_cfg.logical_cwd = Some(mounted_cwd);
    let initial_session_key = runtime.block_on(async {
        inner
            .orchestrator
            .current_session_id()
            .await
            .as_uuid()
            .to_string()
    });
    let (session_lifecycle_tx, _) = tokio::sync::watch::channel(initial_session_key.clone());

    let skill_count = 0;
    let turn_tasks = tokio_util::task::TaskTracker::new();
    if !app_agent_host && !scheduler_controller {
        inner.main_report_waker.bind_queue(message_queue.clone());
        runtime.block_on(async {
            if let Err(error) = inner.orchestrator.recover_main_reports().await {
                tracing::warn!(%error, "could not recover admitted mobile subagent reports");
            }
        });
    }
    let loop_transition = Arc::new(Mutex::new(()));
    let loop_state = Arc::new(tool_cron::LoopRuntime::default());
    let loop_delivery = Arc::new(MobileWakeupDelivery {
        transition: loop_transition.clone(),
        queue: message_queue.clone(),
        orchestrator: Arc::downgrade(&inner.orchestrator),
        events: connection_sink.clone(),
        state: loop_state.clone(),
    });
    let loop_scheduler: Arc<dyn tool_cron::WakeupScheduler> =
        Arc::new(tool_cron::RuntimeWakeupScheduler::new(
            Arc::new(platform_posix_minimal::runtime::PosixRuntime::new()),
            loop_state.clone(),
            loop_delivery.clone(),
        ));
    let session_cron =
        if !app_agent_host && !scheduler_controller && tool_cron::cron_tools_enabled() {
            let scheduler = Arc::new(
                cron::CronScheduler::new(
                    inner.task_registry.clone(),
                    fs.clone(),
                    firer_platform.clock(),
                    Arc::new(platform_posix_minimal::runtime::PosixRuntime::new()),
                    cron::tasks_file::session_scheduled_tasks_path(
                        firer_cfg.logical_cwd.as_deref().unwrap_or(&firer_cfg.cwd),
                    ),
                )
                .with_session_id(initial_session_key.clone()),
            );
            runtime
                .block_on(async {
                    scheduler.set_session_delivery(loop_delivery).await;
                    scheduler.clone().start().await
                })
                .map_err(|error| MobileEngineError::Internal(error.to_string()))?;
            Some(scheduler)
        } else {
            None
        };
    let _ = inner.wakeup_scheduler.set(loop_scheduler.clone());
    inner
        .orchestrator
        .set_mid_turn_input(Arc::new(MobileMsgQueueInput {
            queue: message_queue.clone(),
            loop_state: loop_state.clone(),
            durable_turns: durable_turns.clone(),
            active_session_uuid: inner.active_session_uuid.clone(),
            active_turn: Some(active_cancel.clone()),
        }));
    let cancel_reason = orchestrator::prompt::mid_turn_input::CancelReasonFlag::new();
    inner.orchestrator.set_cancel_reason(cancel_reason.clone());
    runtime.block_on({
        let message_queue = message_queue.clone();
        let cancel_reason = cancel_reason.clone();
        async move {
            message_queue
                .set_now_abort_hook(Arc::new(move || {
                    cancel_reason
                        .set(orchestrator::prompt::mid_turn_input::CancelReason::QueueNowCommand);
                }))
                .await;
        }
    });

    let event_sink = inner.event_sink.clone();
    let ask_user_question_broker = Arc::new(client::adapter::AskUserQuestionBroker::new(
        event_sink.clone(),
    ));
    ask_user_question_broker.bind_inbox(&inner.session_writer);
    {
        let broker = ask_user_question_broker.clone();
        runtime.spawn(async move { broker.run(ask_user_question_rx).await });
    }

    let settings_write_lock = mobile_settings_write_lock(&lingxi_home.join("settings.json"));
    let queued_slash_handle =
        Arc::new(std::sync::OnceLock::<std::sync::Weak<MobileEngineHandle>>::new());
    // Use the native turn slot and permission owner, exactly like SendPrompt.
    // Capture runtime components, never the handle itself: retaining/upgrading
    // the FFI Arc on a runtime worker can make that worker drop its own Runtime.
    let task_notification_watcher_join = {
        let registry = inner.task_registry.clone();
        let orch = inner.orchestrator.clone();
        let goal_proposal_dispatcher = inner.dispatcher.clone_shared();
        let permission_gate = inner.permission_gate.clone();
        let session_uuid = inner.active_session_uuid.clone();
        let session_writer = inner.session_writer.clone();
        let durable_turns = durable_turns.clone();
        let lingxi_home = lingxi_home.clone();
        let session_cwd = inner.session_cwd.clone();
        let message_output = inner.message_output.clone();
        let sink = event_sink.clone();
        let active_cancel = active_cancel.clone();
        let message_queue = message_queue.clone();
        let cancel_reason = cancel_reason.clone();
        let loop_scheduler = loop_scheduler.clone();
        let loop_transition = loop_transition.clone();
        let queued_slash_handle = queued_slash_handle.clone();
        let child_turn_tasks = turn_tasks.clone();
        runtime
            .spawn(turn_tasks.track_future(async move {
                if app_agent_host { return; }
                loop {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    let turn_busy = active_cancel.lock().await.is_some();
                    if turn_busy
                        && !message_queue
                            .get_by_max_priority(msgqueue::QueuePriority::Next, |command| {
                                command.is_main_thread()
                                    && !matches!(command.content, msgqueue::QueuedCommandContent::HandbackWake { .. })
                            })
                            .await
                            .is_empty()
                        && !lingxi_core::host::env::background_tasks_disabled()
                    {
                        registry
                            .background_all_tasks_with_reason(
                                lingxi_core::host::task_registry::TaskBackgroundReason::DeliverMessage,
                            )
                            .await;
                        continue;
                    }
                    let notifications = registry.has_pending_task_notifications_for(None).await;
                    let queued = message_queue
                        .get_by_max_priority(msgqueue::QueuePriority::Later, |command| {
                            command.is_main_thread()
                                && (command.uuid.starts_with("goal-retry-")
                                    || command.uuid.starts_with("goal-proposal:")
                                    || matches!(
                                        command.source,
                                        msgqueue::QueueSource::Cron
                                            | msgqueue::QueueSource::PromptInput
                                            | msgqueue::QueueSource::SubagentHandback
                                    ))
                        })
                        .await;
                    if !notifications && queued.is_empty() {
                        continue;
                    }
                    let _transition = loop_transition.lock().await;
                    if active_cancel.lock().await.is_some() {
                        continue;
                    }
                    let recovery_session = session_uuid.lock().map(|id| id.clone()).unwrap_or_default();
                    match durable_turns.has_inactive_recovery(&recovery_session) {
                        Ok(false) => {},
                        Ok(true) => continue,
                        Err(error) => {
                            tracing::warn!(%error, "queued turn delayed until durable recovery is readable");
                            continue;
                        }
                    }
                    if let Some(handle) = queued_slash_handle.get().and_then(std::sync::Weak::upgrade) {
                        let handle = super::automation::MobileCronBorrow(Some(handle));
                        if handle.scheduled_reload.load(std::sync::atomic::Ordering::Acquire) {
                            let id = orch.current_session_id().await.as_uuid().to_string();
                            let gate = super::mobile_cron_session_gate(&handle.session_cwd(), &id);
                            let _scheduled_guard = gate.lock().await;
                            if let Err(error) = handle.reload_scheduled_if_needed().await {
                                tracing::warn!(?error, "queued turn delayed until scheduled session reload succeeds");
                                continue;
                            }
                        }
                        // A recovered queue can start before the first public
                        // prompt initialized this connection's anchor cache.
                        // Validate and initialize while idle, before dequeue or
                        // reservation: doing it on a later busy Send would wait
                        // for the queued driver's turn gate for its whole life.
                        if let Err(error) = handle.ensure_mobile_session_anchor().await {
                            #[cfg(test)]
                            handle.queued_anchor_failure_for_test.notify_one();
                            tracing::warn!(?error, "queued turn delayed until session anchor validation succeeds");
                            continue;
                        }
                    } else {
                        continue;
                    }
                    let mut active = active_cancel.lock().await;
                    if active.is_some() {
                        continue;
                    }
                    let scheduled = if notifications {
                        None
                    } else {
                        message_queue
                            .dequeue_filtered(|command| {
                                command.is_main_thread()
                                    && (command.uuid.starts_with("goal-retry-")
                                    || command.uuid.starts_with("goal-proposal:")
                                        || matches!(
                                            command.source,
                                            msgqueue::QueueSource::Cron
                                                | msgqueue::QueueSource::PromptInput
                                                | msgqueue::QueueSource::SubagentHandback
                                        ))
                            })
                            .await
                    };
                    if !notifications && scheduled.is_none() {
                        continue;
                    }
                    let handback_scope = scheduled.as_ref().and_then(|command| {
                        match &command.content {
                            msgqueue::QueuedCommandContent::HandbackWake { scope, .. } => Some(*scope),
                            _ => None,
                        }
                    });
                    if let Some(scope) = handback_scope {
                        if !orch.has_pending_main_reports(scope).await {
                            continue;
                        }
                    }
                    let session_id = session_uuid.lock().map(|id| id.clone()).unwrap_or_default();
                    let mobile_slash_id = scheduled.as_ref().and_then(|command| {
                        super::parse_mobile_slash_command(&command.uuid, &session_id)
                    });
                    if let Some(turn_id) = mobile_slash_id {
                        let Some(handle) = queued_slash_handle
                            .get()
                            .and_then(std::sync::Weak::upgrade)
                        else {
                            if let Some(command) = scheduled.clone() {
                                message_queue.enqueue(command).await;
                            }
                            drop(active);
                            drop(_transition);
                            continue;
                        };
                        drop(active);
                        drop(_transition);
                        if let Err(error) = handle
                            .run_queued_mobile_slash(&session_id, turn_id)
                            .await
                        {
                            sink.emit(ClientEvent::Error {
                                kind: client::protocol::events::ErrorKindDto::Internal,
                                message: format!("could not dispatch queued mobile slash: {error}")
                                    .into(),
                            })
                            .await;
                        }
                        continue;
                    }
                    let mobile_prompt_id = scheduled.as_ref().and_then(|command| {
                        super::parse_mobile_prompt_command(&command.uuid, &session_id)
                    });
                    let mobile_bash_id = mobile_prompt_id.filter(|turn_id| {
                        durable_turns
                            .load(&session_id, *turn_id)
                            .is_ok_and(|checkpoint| checkpoint.is_pending_mobile_bash())
                    });
                    if let Some(turn_id) = mobile_bash_id {
                        let Some(handle) = queued_slash_handle
                            .get()
                            .and_then(std::sync::Weak::upgrade)
                        else {
                            if let Some(command) = scheduled.clone() {
                                message_queue.enqueue(command).await;
                            }
                            drop(active);
                            drop(_transition);
                            continue;
                        };
                        drop(active);
                        drop(_transition);
                        if let Err(error) = handle
                            .run_queued_mobile_bash(&session_id, turn_id)
                            .await
                        {
                            sink.emit(ClientEvent::Error {
                                kind: client::protocol::events::ErrorKindDto::Internal,
                                message: format!("could not execute queued mobile Bash: {error}")
                                    .into(),
                            })
                            .await;
                        }
                        continue;
                    }
                    let mut mobile_delivery = if let Some(turn_id) = mobile_prompt_id {
                        let loaded = durable_turns
                            .load(&session_id, turn_id)
                            .and_then(|checkpoint| {
                                let inputs = checkpoint.queued_prompt_inputs(&durable_turns)?;
                                let is_dispatch_pending = durable_turns
                                    .scan_pending(&session_id)?
                                    .iter()
                                    .any(|candidate| candidate.turn_id == turn_id);
                                Ok((checkpoint, inputs, is_dispatch_pending))
                            });
                        match loaded {
                            Ok((checkpoint, inputs, true))
                                if checkpoint.state.is_none()
                                    && matches!(
                                        checkpoint.queue_delivery,
                                        crate::mobile::turn_durability::QueueDeliveryState::Pending
                                            | crate::mobile::turn_durability::QueueDeliveryState::CoalescedPending
                                            | crate::mobile::turn_durability::QueueDeliveryState::CoalescedClaimed
                                    ) => Some((checkpoint, inputs)),
                            Ok((checkpoint, _, _)) => {
                                let stale_ids = checkpoint
                                    .coalesced_batch
                                    .as_ref()
                                    .map(|batch| batch.member_turn_ids.clone())
                                    .unwrap_or_else(|| vec![checkpoint.turn_id]);
                                super::remove_mobile_prompt_dispatches(
                                    &message_queue,
                                    &session_id,
                                    &stale_ids,
                                )
                                .await;
                                continue;
                            }
                            Err(crate::mobile::turn_durability::DurableTurnStoreError::Terminal { .. })
                            | Err(crate::mobile::turn_durability::DurableTurnStoreError::NotFound { .. }) => {
                                if let Some(command) = scheduled.as_ref() {
                                    message_queue
                                        .remove(
                                            std::slice::from_ref(&command.uuid),
                                            "remove stale durable mobile prompt dispatch",
                                        )
                                        .await;
                                }
                                continue;
                            }
                            Err(error) => {
                                if let Some(command) = scheduled.clone() {
                                    message_queue.enqueue(command).await;
                                }
                                sink.emit(ClientEvent::Error {
                                    kind: client::protocol::events::ErrorKindDto::Internal,
                                    message: format!("could not load queued mobile prompt: {error}")
                                        .into(),
                                })
                                .await;
                                continue;
                            }
                        }
                    } else if scheduled
                        .as_ref()
                        .is_some_and(|command| {
                            command.uuid.starts_with("mobile-prompt:")
                                || command.uuid.starts_with("mobile-slash:")
                        })
                    {
                        // A stale-session or malformed durable cache command is
                        // never reinterpreted as an ordinary text prompt.
                        continue;
                    } else {
                        None
                    };
                    let claimed_turn_id = mobile_delivery
                        .as_ref()
                        .map(|(checkpoint, _)| checkpoint.turn_id);
                    let permission_owner_id =
                        permission_gate.begin_main_turn(Some(session_id.clone()), claimed_turn_id);
                    let turn = Arc::new(ActiveTurn::new_owned(
                        claimed_turn_id,
                        session_id,
                        permission_owner_id,
                    ));
                    *active = Some(turn.clone());
                    drop(active);
                    let mut startup = super::MobileTurnStartupGuard {
                        turn: turn.clone(), active: active_cancel.clone(), durable: durable_turns.clone(),
                        queue: message_queue.clone(), permissions: permission_gate.clone(), events: sink.clone(),
                        runtime: tokio::runtime::Handle::current(), tasks: child_turn_tasks.clone(), input: None, armed: true,
                    };
                    cancel_reason.reset();
                    message_queue
                        .register_active_turn(turn.cancel.clone())
                        .await;
                    message_output.reset_message_buffer().await;
                    if mobile_delivery.is_some() {
                        if let Err(error) = super::ensure_mobile_session_identity(
                            &session_writer,
                            &turn.session_id,
                        )
                        .await
                        {
                            let mut active = active_cancel.lock().await;
                            if active
                                .as_ref()
                                .is_some_and(|owner| Arc::ptr_eq(owner, &turn))
                            {
                                message_queue.clear_active_turn().await;
                                *active = None;
                            }
                            drop(active);
                            if let Some(owner_id) = turn.permission_owner_id {
                                permission_gate.end_main_turn(owner_id);
                            }
                            turn.mark_completed();
                            if let Some(command) = scheduled.clone() {
                                message_queue.enqueue(command).await;
                            }
                            sink.emit(ClientEvent::Error {
                                kind: client::protocol::events::ErrorKindDto::Internal,
                                message: format!(
                                    "could not bootstrap queued mobile prompt transcript identity: {error:?}"
                                )
                                .into(),
                            })
                            .await;
                            continue;
                        }
                        let claim_id = mobile_delivery
                            .as_ref()
                            .map(|(checkpoint, _)| checkpoint.turn_id)
                            .expect("mobile delivery has a checkpoint");
                        match durable_turns.claim_pending(&turn.session_id, claim_id) {
                            Ok(checkpoint) => {
                                if let Some((loaded, _)) = mobile_delivery.as_mut() {
                                    *loaded = checkpoint.clone();
                                }
                                if !super::emit_mobile_initial_event(&sink, &turn, ClientEvent::TurnRecoveryState {
                                    snapshot: checkpoint.snapshot(),
                                }).await || !super::emit_mobile_initial_event(&sink, &turn, ClientEvent::TurnStarted {
                                    turn_id: Some(checkpoint.turn_id),
                                }).await {
                                    // Explicit Cancel/Pause owns the durable
                                    // transition. Withdrawing this initial
                                    // callback is a normal startup return,
                                    // not an abandoned foreign future.
                                    super::clear_mobile_turn_slot(&active_cancel, &message_queue, &turn).await;
                                    if let Some(owner_id) = turn.permission_owner_id {
                                        permission_gate.end_main_turn(owner_id);
                                    }
                                    turn.mark_completed();
                                    startup.disarm();
                                    continue;
                                }
                            }
                            Err(crate::mobile::turn_durability::DurableTurnStoreError::Terminal { .. })
                            | Err(crate::mobile::turn_durability::DurableTurnStoreError::NotFound { .. }) => {
                                let member_ids = mobile_delivery
                                    .as_ref()
                                    .and_then(|(checkpoint, _)| checkpoint.coalesced_batch.as_ref())
                                    .map(|batch| batch.member_turn_ids.clone())
                                    .unwrap_or_else(|| vec![claim_id]);
                                super::remove_mobile_prompt_dispatches(
                                    &message_queue,
                                    &turn.session_id,
                                    &member_ids,
                                )
                                .await;
                                let mut active = active_cancel.lock().await;
                                if active
                                    .as_ref()
                                    .is_some_and(|owner| Arc::ptr_eq(owner, &turn))
                                {
                                    message_queue.clear_active_turn().await;
                                *active = None;
                                }
                                drop(active);
                                if let Some(owner_id) = turn.permission_owner_id {
                                    permission_gate.end_main_turn(owner_id);
                                }
                                turn.mark_completed();
                                continue;
                            }
                            Err(error) => {
                                let mut active = active_cancel.lock().await;
                                if active
                                    .as_ref()
                                    .is_some_and(|owner| Arc::ptr_eq(owner, &turn))
                                {
                                    message_queue.clear_active_turn().await;
                                *active = None;
                                }
                                drop(active);
                                if let Some(owner_id) = turn.permission_owner_id {
                                    permission_gate.end_main_turn(owner_id);
                                }
                                turn.mark_completed();
                                if let Some(command) = scheduled.clone() {
                                    message_queue.enqueue(command).await;
                                }
                                sink.emit(ClientEvent::Error {
                                    kind: client::protocol::events::ErrorKindDto::Internal,
                                    message: format!("could not claim queued mobile prompt: {error}")
                                        .into(),
                                })
                                .await;
                                continue;
                            }
                        }
                    }
                    orch.turn_span().reset();
                    let scheduled_task_id = scheduled
                        .as_ref()
                        .and_then(|command| command.scheduled_task_id.clone());
                    let scheduled_fire_id = scheduled
                        .as_ref()
                        .and_then(|command| command.scheduled_fire_id.clone());
                    let goal_proposal = scheduled
                        .as_ref()
                        .filter(|command| command.uuid.starts_with("goal-proposal:"))
                        .cloned();
                    let goal_retry_id = scheduled
                        .as_ref()
                        .filter(|c| c.uuid.starts_with("goal-retry-"))
                        .map(|c| c.uuid.clone());
                    let is_scheduled = scheduled
                        .as_ref()
                        .is_some_and(|command| command.source == msgqueue::QueueSource::Cron);
                    let human = scheduled.as_ref().is_some_and(|command| {
                        command.source == msgqueue::QueueSource::PromptInput && !command.is_meta
                    });
                    let prompt = scheduled
                        .as_ref()
                        .and_then(|command| command.text_projection().map(|source| (command, source)))
                        .map(|(command, source)| {
                            if command.source == msgqueue::QueueSource::Cron {
                                if let Some(state) = loop_scheduler.loop_runtime() {
                                    state
                                        .try_resolve_loop_default_fire(
                                            source,
                                            &orch.project_root(),
                                            &orch.current_cwd(),
                                        )
                                        .map(|resolved| {
                                            if resolved == *source {
                                                (*source).clone()
                                            } else {
                                                resolved
                                            }
                                        })
                                        .inspect(|_prompt| {
                                            if command.uuid.starts_with("loop-wakeup-") {
                                                state.begin_tick((*source).clone());
                                            } else {
                                                state.take_in_flight_prompt();
                                                state.invalidate_noop_streak();
                                            }
                                        })
                                } else {
                                    Ok((*source).clone())
                                }
                            } else {
                                if let Some(state) = loop_scheduler.loop_runtime() {
                                    state.take_in_flight_prompt();
                                    state.invalidate_noop_streak();
                                }
                                Ok((*source).clone())
                            }
                        })
                        .transpose();
                    if matches!(&prompt, Ok(None)) {
                        if let Some(state) = loop_scheduler.loop_runtime() {
                            state.take_in_flight_prompt();
                        }
                    }
                    // The orchestrator's notification entry emits TurnStarted; no
                    // empty prompt or synthetic durable user checkpoint is created.
                    let (
                        orch,
                        registry,
                        active_cancel,
                        permission_gate,
                        message_queue,
                        message_output,
                        sink,
                        task_turn,
                    ) = (
                        orch.clone(),
                        registry.clone(),
                        active_cancel.clone(),
                        permission_gate.clone(),
                        message_queue.clone(),
                        message_output.clone(),
                        sink.clone(),
                        turn.clone(),
                    );
                    let scheduler = loop_scheduler.clone();
                    let reason = cancel_reason.clone();
                    let goal_dispatcher = goal_proposal_dispatcher.clone_shared();
                    let goal_dispatch_transition = loop_transition.clone();
                    // The turn task embeds the streaming + Mod lifecycle state
                    // machine. Box it at the spawn boundary so the worker does
                    // not materialize the full queued-turn future inline while
                    // creating the Tokio task.
                    let task = tokio::spawn(child_turn_tasks.track_future(Box::pin(async move {
                        let result = if let Some(command) = goal_proposal {
                            super::goal_proposal::run_queued_goal_proposal(
                                &orch,
                                &goal_dispatcher,
                                command,
                                task_turn.cancel.clone(),
                                sink.as_ref(),
                                goal_dispatch_transition,
                            ).await
                        } else {
                            let result = if let Some((_, inputs)) = mobile_delivery {
                            orch.run_queued_prompt_batch(inputs, task_turn.cancel.clone()).await
                        } else {
                            match prompt {
                            Err(error) => {
                                Err(orchestrator::OrchestratorError::Internal(error.to_string()))
                            }
                            Ok(Some(prompt)) if is_scheduled || goal_retry_id.is_some() => {
                                orch.run_queued_prompt_batch(
                                    vec![orchestrator::QueuedPromptInput {
                                        goal_retry_id,
                                        text: prompt,
                                        images: Vec::new(),
                                        is_meta: true,
                                        turn_companion: false,
                                        skill_identity: None,
                                        trailing_history_rows: Vec::new(),
                                        message_id: None,
                                        pending_prompt_identity: None,
                                        message_origin: None,
                                        prompt_source: None,
                                        sdk_content_is_json_string: None,
                                        prompt_ingress_kind: None,
                                        skip_model_query: false,
                                        queue_priority: Some("later".into()),
                                        scheduled_task_id,
                                        scheduled_fire_id,
                                        mod_origin: is_scheduled
                                            .then(|| serde_json::json!({"kind": "scheduled-trigger"})),
                                        transcript_row_token: None,
                                    }],
                                    task_turn.cancel.clone(),
                                )
                                .await
                            }
                            Ok(Some(prompt)) => {
                                orch.run_turn_streaming_source_with_origin(
                                    prompt,
                                    Vec::new(),
                                    task_turn.cancel.clone(),
                                    None,
                                    human,
                                )
                                .await
                            }
                            Ok(None) => {
                                if let Some(scope) = handback_scope {
                                    orch.run_main_report_turn(scope, task_turn.cancel.clone()).await
                                } else {
                                    orch.run_task_notification_rewake(
                                        registry.as_ref(), task_turn.cancel.clone(),
                                    ).await
                                }
                            }
                            }
                        };
                            result.map(|_| ())
                        };
                        if let Err(error) = result {
                            message_output.reset_message_buffer().await;
                            sink.emit(client::adapter::map_orchestrator_error(&error))
                                .await;
                        }
                        settle_mobile_loop_turn(
                            &orch,
                            &scheduler,
                            &task_turn.cancel,
                            &reason,
                            human,
                        )
                        .await;
                        let mut active = active_cancel.lock().await;
                        if active
                            .as_ref()
                            .is_some_and(|owner| Arc::ptr_eq(owner, &task_turn))
                        {
                            message_queue.clear_active_turn().await;
                                *active = None;
                        }
                        drop(active);
                        if let Some(owner_id) = task_turn.permission_owner_id {
                            permission_gate.end_main_turn(owner_id);
                        }
                        task_turn.mark_completed();
                    })));
                    turn.set_task_handle(task);
                    startup.disarm();
                }
            }))
    };
    let task_notification_watcher = task_notification_watcher_join.abort_handle();
    let settings_paths = ::configuration_admin::settings_bridge::SettingsPaths {
        lingxi_home: lingxi_home.clone(),
        project_dir: firer_cfg.cwd.clone(),
    };
    let settings = Some(::configuration_admin::settings_bridge::SettingsContext {
        plugin_archive_session: inner.plugin_archive_session.clone(),
        fusion_layers: None,
        paths: settings_paths,
        active: inner.settings_active.clone(),
        managed: inner.settings_managed.clone(),
        managed_diagnostics: None,
    });
    let side_chats = runtime.block_on(async {
        crate::side_chat::SideChatManager::new(
            inner.orchestrator.clone(),
            inner.side_chat_factory.clone(),
            connection_sink.clone(),
        )
    });
    let handle = Arc::new_cyclic(|self_weak| MobileEngineHandle {
        self_weak: self_weak.clone(),
        handoffs: Arc::new(crate::handoff::SessionHandoffManager::default()),
        side_chats,
        session_cron,
        scheduled_reload: std::sync::atomic::AtomicBool::new(false),
        settings,
        task_notification_watcher,
        task_notification_watcher_join: Some(task_notification_watcher_join),
        turn_tasks,
        runtime: Some(runtime),
        inner,
        event_sink,
        connection_sink,
        active_cancel,
        turn_admission: Default::default(),
        #[cfg(test)]
        submit_test_gate: Default::default(),
        #[cfg(test)]
        reserve_test_gate: Default::default(),
        #[cfg(test)]
        queue_test_gate: Default::default(),
        #[cfg(test)]
        initial_event_test_gate: Default::default(),
        #[cfg(test)]
        slash_running_test_gate: Default::default(),
        #[cfg(test)]
        queued_anchor_failure_for_test: Default::default(),
        message_queue,
        loop_transition,
        cancel_reason,
        ask_user_question_broker,
        durable_turns,
        ask_user_question_tx,
        skill_count,
        lingxi_home,
        settings_write_lock,
        session_lifecycle_tx,
        fs,
        initialized_session_anchor: Mutex::new(None),
        host_fs,
        firer_cfg,
        firer_platform,
    });
    if let Some(source) = &handle.inner.official_catalog {
        let mut updates = source.subscribe();
        let weak = Arc::downgrade(&handle);
        let task = handle.runtime().spawn(async move {
            while updates.changed().await.is_ok() {
                let Some(handle) = weak.upgrade() else {
                    break;
                };
                handle
                    .emit_listing(client::protocol::commands::ListingKindDto::Models)
                    .await;
            }
        });
        *handle
            .inner
            .catalog_observer
            .lock()
            .unwrap_or_else(|e| e.into_inner()) =
            Some(provider_config::startup_catalog::CatalogRefreshGuard(task));
    }
    let _ = queued_slash_handle.set(Arc::downgrade(&handle));
    if !app_agent_host && !scheduler_controller {
        // This runs on every scope switch / reconnect within one process, not
        // just at process start, so drop the handles whose engine is already
        // gone before appending. Without this the vector grows for the app's
        // lifetime and every targeted scheduled run walks all of it.
        let mut handles = MOBILE_CRON_HANDLES
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        handles.retain(|existing| existing.strong_count() > 0);
        handles.push(Arc::downgrade(&handle));
    }
    if !app_agent_host && !scheduler_controller {
        handle.runtime().block_on(handle.emit_controls_snapshot());
        handle.runtime().block_on(handle.emit_typescript_lsp_mode());
    }
    Ok(handle)
}
