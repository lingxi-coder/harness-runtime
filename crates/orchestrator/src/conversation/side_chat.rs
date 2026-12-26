//! Fixed, legal parent model context for lightweight RAM-only children.
use super::*;
use lingxi_core::types::ContentBlock;

/// A creation-time snapshot. Reading it never waits for the parent's turn gate
/// and never consumes its queued peer reports.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct SideChatParentSnapshot {
    /// Model and request configuration frozen at creation.
    pub config: OrchestratorConfig,
    /// Longest legal committed model-context prefix.
    pub history: Vec<ConversationMessage>,
    /// Only typed presentation rows from the committed prefix. Their original
    /// IDs let a child recognize the last announced model after a round trip.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    announcements: Vec<(MessageId, String)>,
    /// Provider profile paired with the acknowledged model.
    pub model_profile: Option<String>,
    /// Parent's admitted auto-compaction policy; independent after capture.
    #[serde(default)]
    pub auto_compact: lingxi_core::host::auto_compact::AutoCompactSettings,
    /// Configured source identity and its route anchor at snapshot time.
    pub configured_model_source: Option<lingxi_core::host::ModelSourceBinding>,
    /// Raw source binding stored on the session at snapshot time.
    pub user_model_setting: Option<lingxi_core::host::ModelSourceBinding>,
    /// Whether configured state or an explicit session selection owns source
    /// projection for the snapshot's main route.
    pub user_model_setting_source: lingxi_core::session::SessionModelSettingSource,
    /// Acknowledged reasoning selection.
    pub reasoning: lingxi_core::host::ReasoningSelection,
    /// Selected tool approval policy, independent of the planning workflow.
    pub permission_mode: String,
    /// The child owns its planning workflow after creation.
    pub plan_mode: bool,
    /// A checkpoint can resume an undelivered exit reminder from this child only.
    plan_mode_exit_pending: bool,
    /// Independent initial working directory.
    pub cwd: std::path::PathBuf,
    /// Fixed parent instruction-file context kept in RAM.
    pub memory_files: Vec<crate::prompt::MemoryFile>,
    /// Recovery snapshots already contain the child context boundary.
    #[serde(default)]
    pub restored: bool,
    /// Parent history is context, never authority to reactivate parent skills.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    child_skills: Option<ChildSkills>,
    /// Child-only discovery witnesses. Never inherit parent reads or file contents.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skill_paths: Vec<std::path::PathBuf>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct ChildSkills {
    epoch: u64,
    pub(super) owned: std::collections::HashSet<MessageId>,
    // Aggregate rows get a new message ID at compaction. Retain only
    // members still active in the child, never inherited parent rows.
    #[serde(default)]
    pub(super) compact_names: std::collections::HashSet<Vec<u16>>,
    compact: Vec<(MessageId, Vec<String>)>,
}

fn is_announcement(source: &lingxi_core::types::utf16_json::Utf16JsonProjection) -> bool {
    matches!(
        source.string_at("/type"),
        Some(
            "environment"
                | "model"
                | "date"
                | "remote_session_change"
                | "auto_mode"
                | "total_tokens_reminder"
                | "side_catalog"
        )
    )
}

/// Keep the longest prefix containing complete tool-use/result groups. An
/// assistant row is committed atomically, but its tools may still be running.
fn legal_prefix(history: &[ConversationMessage]) -> Vec<ConversationMessage> {
    let mut pending = HashSet::new();
    let mut complete = 0;
    for (index, message) in history.iter().enumerate() {
        match message {
            ConversationMessage::Assistant { content, .. } => {
                for block in content {
                    if let ContentBlock::ToolUse { id, .. } = block {
                        pending.insert(id.clone());
                    }
                }
            }
            ConversationMessage::User { content, .. } => {
                for block in content {
                    if let ContentBlock::ToolResult { tool_use_id, .. } = block {
                        // Orphan results cannot be admitted to a fresh provider context.
                        if !pending.remove(tool_use_id) {
                            return history[..complete].to_vec();
                        }
                    }
                }
            }
            _ => {}
        }
        if pending.is_empty() {
            complete = index + 1;
        }
    }
    history[..complete].to_vec()
}

fn prompt_snapshot_system_source_text(
    snapshot: &lingxi_core::host::PromptSnapshot,
) -> lingxi_core::types::utf16_json::Utf16JsonProjection {
    let boundary = lingxi_llm_client::providers::anthropic::system_prompt::DYNAMIC_BOUNDARY
        .encode_utf16()
        .collect::<Vec<_>>();
    let mut units = Vec::new();
    let mut joined = false;
    for (index, display) in snapshot.system_prompt.iter().enumerate() {
        let section = snapshot
            .system_prompt_utf16
            .get(index)
            .and_then(Option::as_ref)
            .cloned()
            .unwrap_or_else(|| display.encode_utf16().collect());
        if section == boundary {
            continue;
        }
        if joined {
            units.extend("\n\n".encode_utf16());
        }
        units.extend(section);
        joined = true;
    }
    lingxi_core::types::utf16_json::Utf16JsonProjection::root_string(
        String::from_utf16_lossy(&units),
        units,
    )
    .expect("joined prompt snapshot source is a root string")
}

impl ConversationOrchestrator {
    /// Restrict child model selection to ready host routes and its current route.
    pub fn with_side_chat_model_refs(mut self, mut models: Vec<String>) -> Self {
        models.sort();
        models.dedup();
        self.side_chat_model_refs = Some(models);
        self
    }

    /// Capture context without waiting for the parent turn gate or draining reports.
    pub async fn side_chat_parent_snapshot(&self) -> SideChatParentSnapshot {
        let session = self.session.lock().await;
        let configured_model_source = self
            .model_runtime
            .configured_model_source
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let mut config = self.config.clone();
        config.model = session.model.clone();
        config.effort = self
            .model_runtime
            .current_effort
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let history = legal_prefix(&session.model_context_history());
        let announcements =
            if self.native_desktop_prompt(&session.model, session.model_profile.as_deref()) {
                let sources = self
                    .transcript
                    .model_reminder_attachments
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                history
                    .iter()
                    .filter(|row| row.is_meta())
                    .filter_map(|row| {
                        let source = sources.get(&row.id())?;
                        // Keep the original rows in their attachment positions.
                        // Carry no parent advertisement, invocation or tool
                        // metadata into the child's live discovery state.
                        if matches!(
                            source.string_at("/type"),
                            Some(
                                "deferred_tools_delta"
                                    | "agent_listing_delta"
                                    | "mcp_instructions_delta"
                                    | "skill_listing"
                            )
                        ) {
                            return Some((row.id(), r#"{"type":"side_catalog"}"#.to_owned()));
                        }
                        if !is_announcement(source) {
                            return None;
                        }
                        Some((
                            row.id(),
                            source.to_json_string().expect("typed reminder source"),
                        ))
                    })
                    .collect()
            } else {
                Vec::new()
            };
        let mut snapshot = SideChatParentSnapshot {
            announcements,
            auto_compact: self
                .model_runtime
                .native_model_settings
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .auto_compact
                .clone(),
            config,

            model_profile: session.model_profile.clone(),
            configured_model_source,
            user_model_setting: session.user_model_setting.clone(),
            user_model_setting_source: session.user_model_setting_source,
            reasoning: self.current_reasoning_selection(),
            permission_mode: self.permission_mode_or_default(),
            plan_mode: session.plan_mode,
            plan_mode_exit_pending: self.side_chat && session.plan_mode_exit_pending,
            cwd: self.current_cwd(),
            memory_files: Vec::new(),
            restored: self.side_chat,
            skill_paths: if self.side_chat {
                self.prompt_runtime
                    .read_state_map
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .skill_paths()
                    .into_iter()
                    .filter(|p| p.to_str().is_some())
                    .collect()
            } else {
                Vec::new()
            },
            child_skills: if self.side_chat {
                use lingxi_core::host::invoked_skills as active;
                let id = session.session_id.to_string();
                let scope = active::InvokedSkillScopeRef::new(Some(&id), None);
                let visible = history
                    .iter()
                    .map(ConversationMessage::id)
                    .collect::<std::collections::HashSet<_>>();
                let active = active::activation_metadata_for_scope(scope);
                let mut owned = std::collections::HashSet::new();
                let mut compact_names = std::collections::HashSet::new();
                for row in active.into_iter().filter(|row| row.effective) {
                    if let Some(id) = row.message_id.filter(|id| visible.contains(id)) {
                        owned.insert(id);
                    }
                    if let Some(name) = row.skill_name.string_units("") {
                        compact_names.insert(name);
                    }
                }
                let compact = self
                    .transcript
                    .post_compact_skill_attachments
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .iter()
                    .filter(|(id, _)| visible.contains(*id))
                    .map(|(id, bodies)| {
                        (
                            *id,
                            bodies
                                .iter()
                                .map(|body| body.to_json_string().expect("UTF-16 source"))
                                .collect(),
                        )
                    })
                    .collect();
                Some(ChildSkills {
                    epoch: active::context_epoch(scope),
                    owned,
                    compact_names,
                    compact,
                })
            } else {
                None
            },
            history,
        };
        drop(session);
        if !self.side_chat {
            if let Some(prompt) = self.prompt_runtime.prompt_snapshot.lock().await.as_ref() {
                snapshot.config.system_prompt_override =
                    Some(prompt_snapshot_system_source_text(prompt));
            }
        }
        snapshot.memory_files = self.memory.load(&snapshot.cwd).await;
        snapshot
    }

    /// Seed only model context. The child UI replay is independently owned by
    /// its event sink, so inherited messages never appear in its timeline.
    pub async fn seed_side_chat(&self, snapshot: &SideChatParentSnapshot) -> Result<(), String> {
        if !self.side_chat || self.has_jsonl_writer() {
            return Err("side context requires an isolated RAM-only orchestrator".into());
        }
        let mut session = self.session.lock().await;
        if !session.history.is_empty() {
            return Err("side context is already seeded".into());
        }
        // Never recover an announcement by recognizing prose in a user message.
        // In particular, do not transfer parent skill, hook or tool authority.
        let visible: HashSet<_> = snapshot
            .history
            .iter()
            .filter(|row| row.is_meta())
            .map(ConversationMessage::id)
            .collect();
        let mut announcements = std::collections::HashMap::new();
        for (id, raw) in &snapshot.announcements {
            let payload = lingxi_core::types::utf16_json::Utf16JsonProjection::parse(raw)
                .map_err(|err| err.to_string())?;
            if !visible.contains(id)
                || !is_announcement(&payload)
                || announcements.insert(*id, payload).is_some()
            {
                return Err("invalid side context announcement".into());
            }
        }
        self.transcript
            .model_reminder_attachments
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(announcements);
        session.history = snapshot.history.clone();
        if !snapshot.restored {
            session.history.push(ConversationMessage::user_meta(MessageId::new(),
            "This is an independent side conversation with a fixed parent context. Only this conversation's advertised tools and inline skills are available. Background tasks, agents, teams, workflows, MCP, hooks, worktrees, and nested /side are unavailable. User file changes remain after this conversation closes.".into()));
        }
        session.model = snapshot.config.model.clone();
        session.model_profile = snapshot.model_profile.clone();
        session.user_model_setting = snapshot.user_model_setting.clone();
        session.user_model_setting_source = snapshot.user_model_setting_source;
        session.set_plan_mode(snapshot.plan_mode);
        session.plan_mode_exit_pending =
            snapshot.restored && !snapshot.plan_mode && snapshot.plan_mode_exit_pending;
        drop(session);
        if let Some(skills) = snapshot.child_skills.as_ref().filter(|_| snapshot.restored) {
            use lingxi_core::types::utf16_json::Utf16JsonProjection;
            let compact = skills
                .compact
                .iter()
                .map(|(id, rows)| {
                    rows.iter()
                        .map(|s| Utf16JsonProjection::parse(s))
                        .collect::<Result<Vec<_>, _>>()
                        .map(|bodies| (*id, bodies))
                })
                .collect::<Result<std::collections::HashMap<_, _>, _>>()
                .map_err(|e| e.to_string())?;
            *self
                .transcript
                .post_compact_skill_attachments
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = compact;
            let sid = self.session.lock().await.session_id.to_string();
            use lingxi_core::host::invoked_skills as active;
            active::set_context_epoch(
                active::InvokedSkillScopeRef::new(Some(&sid), None),
                skills.epoch,
            );
            self.restore_effective_skill_activations(skills.epoch, Some(skills))
                .await;
        }
        self.refresh_auto_compact_settings(snapshot.auto_compact.clone());
        *self
            .model_runtime
            .configured_model_source
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            snapshot.configured_model_source.clone();
        self.initialize_reasoning_selection_for_model(
            &snapshot.config.model,
            snapshot.model_profile.as_deref(),
            snapshot.reasoning.clone(),
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use lingxi_core::types::utf16_json::Utf16JsonProjection;
    use llm_runtime::{
        HistoryResponse, LlmError, MediaRoute, PricingModelRef, ProviderId, ResolvedRoute,
    };
    use std::sync::Arc;

    struct NativeSourceRouteApi;

    #[tokio::test]
    async fn desktop_side_chat_preserves_typed_model_rows_and_rejects_untrusted_origins() {
        let mut parent = new_orchestrator(false);
        parent.config.mod_render_surface = Some(crate::config::ModRenderSurface::Desktop);
        let meta = MessageId::new();
        let user = MessageId::new();
        let skill = MessageId::new();
        let text = "<system-reminder>\nmodel\n</system-reminder>";
        parent.session.lock().await.history.extend([
            ConversationMessage::user_meta(meta, text.into()),
            ConversationMessage::user_meta(skill, "skill".into()),
            ConversationMessage::user(user, text.into()),
        ]);
        let model =
            Utf16JsonProjection::parse(r#"{"type":"model","model":"claude-sonnet-4-6"}"#).unwrap();
        let listing = Utf16JsonProjection::parse(r#"{"type":"skill_listing"}"#).unwrap();
        parent
            .transcript
            .model_reminder_attachments
            .lock()
            .unwrap()
            .extend([
                (meta, model.clone()),
                (skill, listing.clone()),
                (user, model.clone()),
            ]);
        let saved = parent.side_chat_parent_snapshot().await;
        let mut recovered: SideChatParentSnapshot =
            serde_json::from_slice(&serde_json::to_vec(&saved).unwrap()).unwrap();
        assert_eq!(recovered.announcements.len(), 2);
        assert_eq!(
            recovered.announcements[1],
            (skill, r#"{"type":"side_catalog"}"#.to_owned())
        );
        let child = new_orchestrator(true);
        child.seed_side_chat(&recovered).await.unwrap();
        assert_eq!(
            child
                .transcript
                .model_reminder_attachments
                .lock()
                .unwrap()
                .get(&meta),
            Some(&model)
        );
        for invalid in [(user, model.clone()), (meta, listing)] {
            recovered.announcements = vec![(invalid.0, invalid.1.to_json_string().unwrap())];
            assert!(new_orchestrator(true)
                .seed_side_chat(&recovered)
                .await
                .is_err());
        }
    }

    #[tokio::test]
    async fn side_chat_preserves_auto_compact_policy_across_capture_and_recovery() {
        let parent = new_orchestrator(false);
        let policy = lingxi_core::host::auto_compact::AutoCompactSettings {
            layers: vec![
                lingxi_core::host::auto_compact::AutoCompactSettingsLayer::from_projection(
                    lingxi_core::settings::tracer::Source::User,
                    &Utf16JsonProjection::parse(
                        r#"{"autoCompactEnabled":false,"autoCompactWindow":500000}"#,
                    )
                    .unwrap(),
                ),
            ],
        };
        parent.refresh_auto_compact_settings(policy.clone());
        let snapshot = parent.side_chat_parent_snapshot().await;
        parent.refresh_auto_compact_settings(Default::default());
        let recovered: SideChatParentSnapshot =
            serde_json::from_str(&serde_json::to_string(&snapshot).unwrap()).unwrap();
        let child = new_orchestrator(true);
        child.seed_side_chat(&recovered).await.unwrap();
        assert_eq!(
            child
                .model_runtime
                .native_model_settings
                .read()
                .unwrap()
                .auto_compact,
            policy
        );
        assert_eq!(
            parent
                .model_runtime
                .native_model_settings
                .read()
                .unwrap()
                .auto_compact,
            Default::default()
        );
    }

    #[async_trait]
    impl OrchestratorApiClient for NativeSourceRouteApi {
        fn is_first_party_route(&self, _: &str, _: Option<&str>) -> bool {
            true
        }

        async fn messages_create(
            &self,
            _request: OrchestratorApiRequest,
        ) -> Result<HistoryResponse, LlmError> {
            Err(LlmError::ModelUnavailable)
        }

        fn resolve_media_route(
            &self,
            model: &str,
            profile: Option<&str>,
        ) -> Result<MediaRoute, LlmError> {
            let provider_id = ProviderId::AnthropicFirstParty;
            let profile_name = profile.unwrap_or("side-chat-profile").to_owned();
            Ok(MediaRoute {
                main: ResolvedRoute {
                    provider_id: provider_id.clone(),
                    profile_name,
                    request_model: model.to_owned(),
                    display_model: model.to_owned(),
                    pricing_model: PricingModelRef {
                        pricing_provider_id: provider_id,
                        billing_model: model.to_owned(),
                        request_model: model.to_owned(),
                        display_model: model.to_owned(),
                    },
                    capabilities: llm_runtime::Capabilities::default(),
                    connection_chain: Vec::new(),
                    failover: Default::default(),
                },
                vision_delegate: None,
            })
        }
    }

    fn new_orchestrator(side_chat: bool) -> ConversationOrchestrator {
        let mut config = OrchestratorConfig::default();
        config.model = "claude-side-chat-model".into();
        let api: Arc<dyn OrchestratorApiClient> = Arc::new(NativeSourceRouteApi);
        let streaming_api: Arc<dyn StreamingApiClient> =
            Arc::new(crate::test_support::MockStreamingApiClient::empty());
        let tools = Arc::new(tool_api::registry::ToolRegistry::new());
        let hooks = crate::test_support::noop_hook_executor();
        let perms = Arc::new(crate::test_support::NoOpPermissionGate);
        let output = Arc::new(crate::test_support::MockOutputStream::new());
        let memory = Arc::new(crate::test_support::StaticMemoryProvider::empty());
        let cwd = std::env::temp_dir();
        if side_chat {
            ConversationOrchestrator::new_side_chat(
                config,
                api,
                streaming_api,
                tools,
                hooks,
                perms,
                output,
                memory,
                cwd,
            )
        } else {
            ConversationOrchestrator::new_with_streaming(
                config,
                api,
                streaming_api,
                tools,
                hooks,
                perms,
                output,
                memory,
                cwd,
            )
        }
    }

    #[tokio::test]
    async fn side_chat_compact_skill_recovery_tracks_members_not_original_message_ids() {
        use lingxi_core::host::invoked_skills as active;
        let side = new_orchestrator(true);
        let sid = side.session.lock().await.session_id.to_string();
        let scope = active::InvokedSkillScopeRef::new(Some(&sid), None);
        let path = std::path::Path::new("/test/notes");
        let name = Utf16JsonProjection::from("notes");
        let body = Utf16JsonProjection::from("current body");
        active::register_scoped_for_message(&name, path, &body, scope, MessageId::new());
        let id = MessageId::new();
        let mut origin = active::skill_activation_origin(active::context_epoch(scope));
        let items = vec![
            active::skill_source_metadata(&name, path, scope),
            active::skill_source_metadata(&"revoked".into(), path, scope),
        ];
        origin
            .set_field("skills", Utf16JsonProjection::array(items).unwrap())
            .unwrap();
        side.session
            .lock()
            .await
            .history
            .push(ConversationMessage::user_meta(id, "summary".into()).with_origin(origin));
        side.transcript
            .post_compact_skill_attachments
            .lock()
            .unwrap()
            .insert(id, vec![body.clone(), "old".into()]);
        let snapshot = side.side_chat_parent_snapshot().await;
        let recovered = new_orchestrator(true);
        let checkpoint = serde_json::from_str(&serde_json::to_string(&snapshot).unwrap()).unwrap();
        recovered.seed_side_chat(&checkpoint).await.unwrap();
        let target = recovered.session.lock().await.session_id.to_string();
        let active =
            active::filter_for_scope(active::InvokedSkillScopeRef::new(Some(&target), None));
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].name, name);
        assert_eq!(active[0].content, body);
    }

    fn binding(label: &str) -> lingxi_core::host::ModelSourceBinding {
        let units = label.encode_utf16().chain([0xD800]).collect::<Vec<_>>();
        let source = Utf16JsonProjection::root_string(String::from_utf16_lossy(&units), units)
            .expect("lone-surrogate model-source projection");
        lingxi_core::host::ModelSourceBinding {
            source: source.clone(),
            effective_source: source,
            route_anchor: lingxi_core::host::ModelRouteAnchor {
                model: "claude-side-chat-model".into(),
                profile: Some("side-chat-profile".into()),
            },
        }
    }

    #[tokio::test]
    async fn side_chat_recovers_its_own_pending_plan_exit_only() {
        let parent = new_orchestrator(false);
        parent.set_session_plan_mode(true).await.unwrap();
        parent.set_session_plan_mode(false).await.unwrap();
        let child = new_orchestrator(true);
        child
            .seed_side_chat(&parent.side_chat_parent_snapshot().await)
            .await
            .unwrap();
        assert!(!child.session.lock().await.plan_mode_exit_pending);

        child.set_session_plan_mode(true).await.unwrap();
        child.set_session_plan_mode(false).await.unwrap();
        let snapshot = child.side_chat_parent_snapshot().await;
        let encoded = serde_json::to_string(&snapshot).unwrap();
        let recovered = new_orchestrator(true);
        recovered
            .seed_side_chat(&serde_json::from_str(&encoded).unwrap())
            .await
            .unwrap();
        let session = recovered.session.lock().await;
        assert!(!session.plan_mode);
        assert!(session.plan_mode_exit_pending);
    }

    #[tokio::test]
    async fn side_chat_snapshot_freezes_model_source_bindings_and_keeps_route_anchor() {
        use lingxi_core::session::SessionModelSettingSource::{Configured, UserSelection};

        for owner in [Configured, UserSelection] {
            let parent = new_orchestrator(false);
            {
                let mut session = parent.session.lock().await;
                session.model_profile = Some("side-chat-profile".into());
                session.user_model_setting_source = owner;
                session.user_model_setting = Some(binding(if owner == Configured {
                    "configured-active"
                } else {
                    "user-active"
                }));
            }
            let original_configured = binding("configured-original");
            *parent
                .model_runtime
                .configured_model_source
                .write()
                .expect("configured source lock") = Some(original_configured.clone());

            let snapshot = parent.side_chat_parent_snapshot().await;
            let original_user = snapshot.user_model_setting.clone();
            let original_owner = snapshot.user_model_setting_source;
            assert_eq!(
                snapshot.configured_model_source,
                Some(original_configured.clone())
            );
            assert_eq!(original_owner, owner);

            // Changes to the parent after capture must not leak into the child.
            let changed_parent_configured = binding("configured-parent-updated");
            *parent
                .model_runtime
                .configured_model_source
                .write()
                .expect("configured source lock") = Some(changed_parent_configured.clone());
            let changed_parent_user = binding("user-parent-updated");
            parent.session.lock().await.user_model_setting = Some(changed_parent_user.clone());

            let child = new_orchestrator(true);
            child.seed_side_chat(&snapshot).await.expect("seed child");
            assert_eq!(
                *child
                    .model_runtime
                    .configured_model_source
                    .read()
                    .expect("child configured source lock"),
                Some(original_configured.clone()),
            );
            {
                let session = child.session.lock().await;
                assert_eq!(session.user_model_setting, original_user);
                assert_eq!(session.user_model_setting_source, original_owner);
            }

            let expected = if owner == Configured {
                original_configured.effective_source.string_units("")
            } else {
                original_user
                    .as_ref()
                    .and_then(|user| user.effective_source.string_units(""))
            };
            let attached = child
                .main_model_source_for_request("claude-side-chat-model", Some("side-chat-profile"))
                .await
                .expect("active source requires a raw model-source carrier");
            assert_eq!(attached.string_units(""), expected);
            assert!(
                child
                    .main_model_source_for_request(
                        "claude-side-chat-fallback",
                        Some("side-chat-profile"),
                    )
                    .await
                    .is_none(),
                "a different route cannot inherit the snapshot source"
            );

            // Mutating the child must not write through to either parent owner.
            let child_change = binding("child-source-change");
            *child
                .model_runtime
                .configured_model_source
                .write()
                .expect("child configured source lock") = Some(child_change.clone());
            child.session.lock().await.user_model_setting = Some(child_change);
            assert_eq!(
                *parent
                    .model_runtime
                    .configured_model_source
                    .read()
                    .expect("parent configured source lock"),
                Some(changed_parent_configured),
            );
            assert_eq!(
                parent.session.lock().await.user_model_setting,
                Some(changed_parent_user),
            );
        }
    }

    #[tokio::test]
    async fn side_chat_snapshot_keeps_exact_prompt_snapshot_source_units() {
        let parent = new_orchestrator(false);
        let mut exact_units = "second static section".encode_utf16().collect::<Vec<_>>();
        exact_units.push(0xD800);
        *parent.prompt_runtime.prompt_snapshot.lock().await =
            Some(lingxi_core::host::PromptSnapshot {
                system_prompt: vec![
                    "first static section".into(),
                    lingxi_llm_client::providers::anthropic::system_prompt::DYNAMIC_BOUNDARY.into(),
                    String::from_utf16_lossy(&exact_units),
                ],
                system_prompt_utf16: vec![None, None, Some(exact_units.clone())],
                ..Default::default()
            });

        let snapshot = parent.side_chat_parent_snapshot().await;
        let source = snapshot
            .config
            .system_prompt_override
            .expect("prompt snapshot becomes a child system prompt");
        let expected = "first static section\n\n"
            .encode_utf16()
            .chain(exact_units)
            .collect::<Vec<_>>();
        assert_eq!(source.string_units(""), Some(expected));
    }
}
