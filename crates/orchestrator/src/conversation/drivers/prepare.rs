use super::*;
use lingxi_llm_client::providers::anthropic::system_prompt::SystemPromptInput;

/// Everything one model step needs, collected exactly once.
///
/// Every field here is expensive in the same specific way: computing it ADVANCES
/// session state — prefetches fire, compaction runs, delta trackers move,
/// consume-once sources drain. So a step prepares once and REUSES this value for
/// each rebuild of the same request (PTL retry, the non-streaming fallback, a
/// re-snapshot after compaction); `reattach_outgoing_context` is what puts the
/// ordered reminder suffix back on a snapshot rebuilt from raw history.
///
/// The durable task notifications are deliberately NOT a field. They were
/// appended to `session.history` and the JSONL during preparation, so a rebuild
/// picks them up from history on its own. Newly created model reminders also
/// live in history, but remain in the ordered suffix so rebuilding can remove
/// their history copies and restore their positions among transient reminders.
#[derive(Clone)]
pub(crate) struct PreparedTurnStep {
    pub(crate) prompt_policy: Arc<lingxi_core::host::prompt_policy::ResolvedPromptPolicy>,
    pub(crate) effective_system_prompt:
        Option<lingxi_llm_client::providers::anthropic::system_prompt::SystemPromptInput>,
    pub(crate) snapshot: tool_api::context::RequestHistory,
    pub(crate) model: String,
    pub(crate) model_profile: Option<String>,
    pub(crate) outgoing_history_rewriter: Option<Arc<dyn OutgoingHistoryRewriter>>,
    /// This step's full reminder suffix in request order, including the newly
    /// persisted MCP/total-token messages with their original identities.
    pub(crate) turn_reminders: Vec<ConversationMessage>,
    /// Original engine text and kind, before bundle/Mod rendering. A changed
    /// serving policy may render these again without consuming their producers.
    pub(crate) engine_reminder_sources: std::collections::HashMap<MessageId, EngineReminderSource>,
    /// Optional Anthropic-only request suffix tied to this step's current tool
    /// result. It is applied to the API clone and never persisted in history.
    pub(crate) tool_result_reminder_suffixes:
        Vec<llm_runtime::convert::AnthropicToolResultReminderSuffix>,
    /// Trusted Native classifier facts captured from the live permission gate
    /// for this main request; kept outside conversation history.
    pub(crate) native_anthropic_request_context:
        Option<lingxi_llm_client::NativeAnthropicRequestContext>,
    /// Host gate snapshot used only if this model response reaches max_tokens.
    pub(crate) thinking_resumption_host_facts:
        crate::conversation::NativeThinkingResumptionHostFacts,
    /// Keep async-hook producer generations through PTL/fallback snapshot
    /// rebuilds so reset can remove an old completion at model admission.
    pub(crate) guarded_async_hook_reminders:
        Vec<(MessageId, Arc<dyn hooks::attachment::HookPublicationGuard>)>,
    pub(crate) context_announcements: PreparedContextAnnouncements,
    pub(crate) deferred_context_announcement_rows: Vec<(
        ConversationMessage,
        lingxi_core::types::utf16_json::Utf16JsonProjection,
    )>,
    /// The static prompt snapshot is consumed and persisted only after this
    /// prepared step passes the cancellation boundary.
    pub(crate) deferred_system_prompt:
        Option<lingxi_llm_client::providers::anthropic::system_prompt::SystemPromptInput>,
    pub(crate) wire_tools: Vec<lingxi_core::host::SourceToolWireDefinition>,
    /// Exact canonical names and aliases captured from the same filtered tool
    /// vector that produced this request's wire tools.
    pub(crate) available_tool_names:
        Option<Vec<lingxi_core::types::utf16_json::Utf16JsonProjection>>,
    pub(crate) skip_global_cache_for_system_prompt: bool,
    pub(crate) deferred_reminder: Option<ConversationMessage>,
    pub(crate) date_change_reminder: Option<ConversationMessage>,
}

#[derive(Clone, Default)]
pub(crate) struct PreparedReminders {
    pub(crate) messages: Vec<ConversationMessage>,
    pub(crate) engine_sources: std::collections::HashMap<MessageId, EngineReminderSource>,
}

impl PreparedReminders {
    pub(crate) fn reproject(&self, snapshot: &mut Vec<ConversationMessage>, replacement: &Self) {
        let prior_ids = self
            .messages
            .iter()
            .map(ConversationMessage::id)
            .collect::<std::collections::HashSet<_>>();
        let replacements = replacement
            .messages
            .iter()
            .map(|message| (message.id(), message))
            .collect::<std::collections::HashMap<_, _>>();
        snapshot.retain_mut(|message| {
            if let Some(replacement) = replacements.get(&message.id()) {
                *message = (*replacement).clone();
                true
            } else {
                !prior_ids.contains(&message.id())
            }
        });
    }
}

fn classify_prompt_ingress_history(
    history: &[ConversationMessage],
    mut is_injected: impl FnMut(&lingxi_core::types::MessageId) -> bool,
) -> crate::request_context::PromptIngressKind {
    use crate::request_context::PromptIngressKind::{LocalSkill, Other, RegularUser};

    for message in history.iter().rev() {
        match message {
            ConversationMessage::User {
                id,
                content,
                is_meta,
                is_compact_summary,
                turn_companion,
                ..
            } => {
                if content
                    .iter()
                    .any(|block| matches!(block, ContentBlock::ToolResult { .. }))
                {
                    return Other;
                }
                // A native Skill body is marked by trusted turnCompanion
                // metadata. Never infer this class from its command header text.
                if *turn_companion == Some(Some(true)) {
                    return LocalSkill;
                }
                if *is_meta {
                    continue;
                }
                if is_injected(id) || *is_compact_summary {
                    return Other;
                }
                return RegularUser;
            }
            ConversationMessage::Assistant { .. } => return Other,
            ConversationMessage::System { subtype, .. }
                if subtype.as_deref() == Some("compact_boundary") =>
            {
                return Other;
            }
            ConversationMessage::System { .. } => {}
        }
    }
    Other
}

impl ConversationOrchestrator {
    async fn prepare_model_call_after_auto_compact(
        &self,
        path: ModelCallPath,
        system: Option<&SystemPromptInput>,
        cancel: Option<&CancellationToken>,
        previous: Option<&PreparedTurnStep>,
    ) -> Result<(PreparedModelCall, Option<SystemPromptInput>), OrchestratorError> {
        let route = self.next_main_model_call_route().await;
        crate::query_model::ROUTE
            .scope(
                Some(route),
                crate::turn_loop::boxed_turn_future(|| async {
                    let routed_system = if self.model_runtime.cache_safe_slot.is_some()
                        || previous.is_some()
                    {
                        let policy = self.current_prompt_policy().await?;
                        let prior = match previous {
                            Some(previous)
                                if previous.prompt_policy.fingerprint() == policy.fingerprint() =>
                            {
                                previous.effective_system_prompt.as_ref()
                            }
                            Some(_) => None,
                            None => system,
                        };
                        let system = self.system_prompt_for_policy(&policy, prior).await?;
                        self.seed_compact_cache_safe_params(system.as_ref()).await?;
                        system
                    } else {
                        None
                    };
                    self.clear_tool_results_after_missed_idle().await;
                    self.maybe_compact_before_call(cancel).await;
                    if previous.is_none() {
                        // Commit the peer inbox once, before capturing the outgoing history.
                        let _ = self.drain_peer_inbox(false).await;
                    }
                    let call = self
                        .prepare_model_call_snapshot(
                            path,
                            routed_system.as_ref().or(system),
                            cancel,
                        )
                        .await?;
                    Ok((call, routed_system))
                }),
            )
            .await
    }

    /// Model-chain advancement keeps consume-once context from the same step,
    /// while model-aware preparation receives the new serving route.
    pub(crate) async fn reprepare_model_fallback(
        &self,
        system: Option<&SystemPromptInput>,
        cancel: Option<&CancellationToken>,
        previous: &PreparedTurnStep,
    ) -> Result<PreparedTurnStep, OrchestratorError> {
        let (call, routed_system) = self
            .prepare_model_call_after_auto_compact(
                ModelCallPath::Streaming,
                system,
                cancel,
                Some(previous),
            )
            .await?;
        let system = routed_system.as_ref().or(system);
        let route = crate::query_model::ModelRoute {
            model: call.model.clone(),
            profile: call.model_profile.clone(),
        };
        crate::query_model::ROUTE
            .scope(Some(route), crate::turn_loop::boxed_turn_future(|| async {
                let prompt_policy = self.current_prompt_policy().await?;
                let route = crate::query_model::current().expect("prepared route is in scope");
                super::super::prompt_selection::PROMPT_POLICY_OVERRIDE
                    .scope((route, Arc::clone(&prompt_policy)), crate::turn_loop::boxed_turn_future(|| async {
                        let effective_system_prompt = self
                            .system_prompt_for_policy(&prompt_policy, system)
                            .await?;
                        let system = effective_system_prompt.as_ref();
                        let (
                            wire_tools,
                            skip_global_cache_for_system_prompt,
                            _,
                            available_tool_names,
                        ) = self.build_wire_tools_with_complete().await?;
                        let mut snapshot = call.history_snapshot;
                        let mut turn_reminders = if previous.prompt_policy.fingerprint()
                            == prompt_policy.fingerprint()
                        {
                            previous.turn_reminders.clone()
                        } else {
                            // A dropped/replaced current-step reminder must not
                            // survive through its copy in durable history.
                            let prior_ids = previous.turn_reminders.iter()
                                .map(ConversationMessage::id)
                                .collect::<std::collections::HashSet<_>>();
                            snapshot.retain(|message| !prior_ids.contains(&message.id()));
                            self.rerender_prompt_reminders(
                                &PreparedReminders {
                                    messages: previous.turn_reminders.clone(),
                                    engine_sources: previous.engine_reminder_sources.clone(),
                                },
                                &prompt_policy,
                                &wire_tools,
                            ).await.messages
                        };
                        let mut guarded_async_hook_reminders =
                            previous.guarded_async_hook_reminders.clone();
                        crate::prompt::async_hook_response::retain_current_async_hook_reminders(
                            &mut snapshot,
                            &mut turn_reminders,
                            &mut guarded_async_hook_reminders,
                        );
                        self.reattach_outgoing_context(
                            &mut snapshot,
                            previous.deferred_reminder.as_ref(),
                            previous.date_change_reminder.as_ref(),
                            &mut turn_reminders,
                            &mut guarded_async_hook_reminders,
                            &previous.context_announcements,
                            false,
                        )
                        .await;
                        crate::prompt::async_hook_response::retain_current_async_hook_reminders(
                            &mut snapshot,
                            &mut turn_reminders,
                            &mut guarded_async_hook_reminders,
                        );
                        let mut deferred_context_announcement_rows = Vec::new();
                        if let Some((row, projected)) = self.project_model_prompt_ingress_for_snapshot(
                            &call.model, call.model_profile.as_deref(), &snapshot,
                            &deferred_context_announcement_rows,
                        ).await {
                            if let Some(message) = projected {
                                snapshot.push(message);
                            }
                            deferred_context_announcement_rows.push((row.message, row.payload));
                        }
                        self.project_request_announcements(
                            &mut snapshot, &deferred_context_announcement_rows,
                            &call.model, call.model_profile.as_deref(), &prompt_policy, &wire_tools,
                        );
                        self.project_headless_git(
                            &mut snapshot, &mut deferred_context_announcement_rows,
                            &call.model, call.model_profile.as_deref(), &wire_tools,
                        ).await;
                        let snapshot = self
                            .prepare_persistent_chat_request(
                                snapshot,
                                system,
                                &call.model,
                                call.model_profile.as_deref(),
                                &wire_tools,
                                cancel,
                            )
                            .await?;
                        self.record_context_projection(system, &snapshot, &wire_tools)
                            .await;
                        let tool_result_reminder_suffixes =
                            self.tool_result_reminder_suffixes_for_snapshot(&snapshot);
                        Ok(PreparedTurnStep {
                            prompt_policy,
                            effective_system_prompt: effective_system_prompt.clone(),
                            snapshot: snapshot.into(),
                            model: call.model,
                            model_profile: call.model_profile,
                            outgoing_history_rewriter: call.outgoing_history_rewriter,
                            turn_reminders,
                            engine_reminder_sources: previous.engine_reminder_sources.clone(),
                            tool_result_reminder_suffixes,
                            native_anthropic_request_context: previous
                                .native_anthropic_request_context
                                .clone(),
                            thinking_resumption_host_facts: previous
                                .thinking_resumption_host_facts
                                .clone(),
                            guarded_async_hook_reminders,
                            context_announcements: previous.context_announcements.clone(),
                            deferred_context_announcement_rows,
                            deferred_system_prompt: system.cloned(),
                            wire_tools,
                            available_tool_names: Some(available_tool_names),
                            skip_global_cache_for_system_prompt,
                            deferred_reminder: previous.deferred_reminder.clone(),
                            date_change_reminder: previous.date_change_reminder.clone(),
                        })
                    }))
                    .await
            }))
            .await
    }

    /// Capture the step's prompt origin before preparation can compact history
    /// or append durable attachments. The companion bit is trusted structured
    /// history metadata: it makes a LocalSkill step non-regular even when the
    /// preceding command header is an ordinary user row.
    pub(crate) async fn regular_user_prompt_for_model_step(&self) -> bool {
        if matches!(
            crate::request_context::pending_model_step_ingress_kind(),
            Some(
                crate::request_context::PromptIngressKind::DirectBash
                    | crate::request_context::PromptIngressKind::LocalSkill
            )
        ) || crate::request_context::unknown_command_fallback_pending()
        {
            return false;
        }
        self.current_prompt_ingress_kind_from_history().await
            == crate::request_context::PromptIngressKind::RegularUser
    }

    async fn current_prompt_ingress_kind_from_history(
        &self,
    ) -> crate::request_context::PromptIngressKind {
        let session = self.session.lock().await;
        classify_prompt_ingress_history(&session.history, |id| {
            session.injected_message_sources.contains_key(id)
        })
    }

    async fn owns_prompt_ingress_for_model_step(&self) -> bool {
        let session = self.session.lock().await;
        crate::request_context::prompt_ingress_owner_is_current(&session.history, |id| {
            session.injected_message_sources.contains_key(id)
        })
    }

    async fn prompt_ingress_kind_for_model_step(
        &self,
        captured_regular_user_prompt: bool,
    ) -> crate::request_context::PromptIngressKind {
        use crate::request_context::PromptIngressKind::{LocalSkill, Other, RegularUser};

        if let Some(kind) = crate::request_context::take_model_step_ingress_kind() {
            return kind;
        }
        let detected = self.current_prompt_ingress_kind_from_history().await;
        if detected == LocalSkill {
            return LocalSkill;
        }
        if crate::request_context::unknown_command_fallback_pending() {
            return Other;
        }
        if captured_regular_user_prompt {
            RegularUser
        } else {
            Other
        }
    }

    /// The per-step preparation both turn drivers share.
    ///
    /// The path, prompt origin and cancellation parameters preserve the
    /// differences between the drivers:
    ///
    /// * `path` — `Batched` or `Streaming`, threaded into
    ///   `prepare_model_call_snapshot`.
    /// * `in_human_turn` — batched turns pass `true` unconditionally for
    ///   task-notification provenance; streaming passes its real origin, so a
    ///   rewake or queued batch is not rendered as a human turn.
    /// * `is_regular_user_prompt` — captured at step ingress, before compaction
    ///   or notification persistence can change the history tail.
    /// * `user_cancel` — both turn drivers pass their token into preparation.
    ///   The initial attachment batch checks it before the first durable append;
    ///   once an append starts, callers let preparation finish the batch so the
    ///   transcript tip and the rest of the rows stay in sync. The request
    ///   itself remains cancellation-gated by its caller.
    pub(crate) async fn prepare_turn_step(
        &self,
        path: ModelCallPath,
        system: Option<&lingxi_llm_client::providers::anthropic::system_prompt::SystemPromptInput>,
        in_human_turn: bool,
        is_regular_user_prompt: bool,
        user_cancel: Option<&CancellationToken>,
    ) -> Result<PreparedTurnStep, OrchestratorError> {
        crate::prompt::skill_listing::scope_preparation_snapshot(self.prepare_turn_step_inner(
            path,
            system,
            in_human_turn,
            is_regular_user_prompt,
            user_cancel,
        ))
        .await
    }

    async fn prepare_turn_step_inner(
        &self,
        path: ModelCallPath,
        system: Option<&lingxi_llm_client::providers::anthropic::system_prompt::SystemPromptInput>,
        in_human_turn: bool,
        is_regular_user_prompt: bool,
        user_cancel: Option<&CancellationToken>,
    ) -> Result<PreparedTurnStep, OrchestratorError> {
        crate::request_context::clear_current_tool_change_rows();
        let prompt_ingress_kind = self
            .prompt_ingress_kind_for_model_step(is_regular_user_prompt)
            .await;
        let is_regular_user_prompt =
            prompt_ingress_kind == crate::request_context::PromptIngressKind::RegularUser;
        let owns_prompt_ingress = self.owns_prompt_ingress_for_model_step().await;
        let persistent_app_chat = self.is_persistent_app_chat();
        let native_nar_ingress = !persistent_app_chat
            && crate::request_context::is_native_nar_ingress(prompt_ingress_kind);
        let cache_nar_ingress = native_nar_ingress && owns_prompt_ingress;
        if !is_regular_user_prompt || !owns_prompt_ingress {
            crate::request_context::clear_turn_projection();
        }
        // Native runs its next-turn MCP redial scheduler once at committed
        // regular user-turn start, before deferred status snapshots are read.
        // Cache an empty producer result before entering the stateful registry
        // call so a cancelled preparation cannot run the scheduler twice.
        if !persistent_app_chat
            && is_regular_user_prompt
            && crate::request_context::prompt_ingress_producer_rows("mcp_turn_started").is_none()
            && crate::request_context::cache_prompt_ingress_producer_rows_pending(
                self,
                "mcp_turn_started",
                Vec::new(),
            )
            .await
            .is_some()
        {
            if let Some(registry) = &self.mcp_registry {
                registry.turn_started().await;
            }
            let _ = crate::request_context::complete_prompt_ingress_producer_rows(
                self,
                "mcp_turn_started",
                Vec::new(),
            )
            .await;
        }
        // Peer reports are model output, with no human prompt processing or
        // authority. Keep their queue claims retryable until durable history
        // admission has succeeded, before any request snapshot is captured.
        self.consume_main_reports().await?;
        self.refresh_effective_skill_projection().await?;
        // Start side queries concurrently with the main request. Include any
        // consumed results in this step's context budget.
        if !persistent_app_chat {
            // The selector receives one query per user turn, never a second
            // query for the same text on a tool-result continuation.
            if is_regular_user_prompt || !self.uses_memory_selector() {
                self.start_memory_prefetch().await;
            }
            self.start_skill_discovery_prefetch().await;
            self.maybe_extract_session_memory().await;
        }

        // Native Or freezes the host context before the query's automatic
        // compaction; Gr and the later Br projection reuse that same snapshot.
        let (instruction_key, instruction_load) = self.main_instruction_load().await;
        let scalar_context = self
            .additional_context_message_from_load(instruction_key, &instruction_load)
            .await?;
        let inline_context = if self.uses_announced_context().await {
            None
        } else {
            scalar_context
        };
        let instruction_reason = self.frozen_instruction_refresh_reason();

        let (prepared_call, routed_system) = self
            .prepare_model_call_after_auto_compact(path, system, user_cancel, None)
            .await?;
        let system = routed_system.as_ref().or(system);
        let route = crate::query_model::ModelRoute {
            model: prepared_call.model.clone(),
            profile: prepared_call.model_profile.clone(),
        };
        crate::query_model::ROUTE.scope(Some(route), crate::turn_loop::boxed_turn_future(|| async {
        let prompt_policy = self.current_prompt_policy().await?;
        let route = crate::query_model::current().expect("prepared route is in scope");
        super::super::prompt_selection::PROMPT_POLICY_OVERRIDE.scope((route, Arc::clone(&prompt_policy)), crate::turn_loop::boxed_turn_future(|| async {
        let effective_system_prompt = self.system_prompt_for_policy(&prompt_policy, system).await?;
        let system = effective_system_prompt.as_ref();
        let first_party_anthropic = self
            .api
            .is_first_party_route(&prepared_call.model, prepared_call.model_profile.as_deref());
        let protocol = self
            .api
            .protocol_for_model(&prepared_call.model, prepared_call.model_profile.as_deref());
        let native_classifier_route = protocol.as_ref().is_some_and(|protocol| {
            super::super::native_classifier_context::supports_native_classifier_route(
                protocol,
                first_party_anthropic,
            )
        });
        let native_request_route = protocol.as_ref().is_some_and(
            super::super::native_classifier_context::supports_native_request_context_route,
        );
        let mid_conversation_tool_changes_route = protocol.as_ref().is_some_and(|protocol| {
            super::super::native_classifier_context::supports_native_mid_conversation_tool_changes_route(
                protocol,
                first_party_anthropic,
            )
        });
        let (mid_conversation_tool_changes_feature_gate, inline_tools_feature_gate) =
            if mid_conversation_tool_changes_route {
                self.api.native_tool_change_feature_gates()
            } else {
                (false, false)
            };
        let mut snapshot = prepared_call.history_snapshot;
        // The current Native NAr batch remains task-local until accepted request
        // assembly. Keep its identities out of this earlier history snapshot;
        // the accepted finalizer below re-reads only committed rows.
        if cache_nar_ingress {
            if let Some(rows) = crate::request_context::staged_prompt_ingress_attachments() {
                let ingress_ids = rows
                    .iter()
                    .map(|row| row.message.id())
                    .collect::<std::collections::HashSet<_>>();
                snapshot.retain(|row| !ingress_ids.contains(&row.id()));
            }
        }

        let history = self.session.lock().await.model_context_history();
        let mut deferred_context_announcement_rows = self
            .context_announcement_rows_for_history(&history, instruction_reason.as_str())
            .await;
        let collector_context_attachments = deferred_context_announcement_rows
            .iter()
            .map(|(_, attachment)| attachment.clone())
            .collect::<Vec<_>>();
        let context_announcements = PreparedContextAnnouncements {
            messages: deferred_context_announcement_rows
                .iter()
                .map(|(message, _)| message.clone())
                .collect(),
            refresh_reason: instruction_reason.as_str(),
            inline_context,
        };
        // Sgn runs in Native's first NAr fan-out, before deferred/tool and
        // reminder rows. Produce its settings deltas now so they join the
        // staged turn batch before the collector snapshots that batch.
        if cache_nar_ingress
            && !crate::request_context::prompt_ingress_batch_finalized()
            && crate::request_context::has_staged_prompt_ingress_attachments()
        {
            let prior_history =
                crate::request_context::prior_history_for_current_prompt(self).await;
            let _ = crate::request_context::prompt_ingress_producer_rows_or_else(
                self,
                "native_sandbox",
                || async {
                    self.native_sandbox_prompt_ingress_attachments(&prior_history)
                        .await
                },
            )
            .await;
            let _ = crate::request_context::prompt_ingress_producer_rows_or_else(
                self,
                "native_settings",
                || async {
                    self.native_settings_prompt_ingress_attachments(&prior_history)
                        .await
                },
            )
            .await;
            let _ = crate::request_context::prompt_ingress_producer_rows_or_else(
                self,
                "native_policy",
                || async {
                    self.native_policy_prompt_ingress_attachments(&prior_history)
                        .await
                },
            )
            .await;
        }
        // Refresh the live pool before producing the `skill_listing` NAr row.
        // The common post-user staging path runs before the current request's
        // final tool filters; if it did not produce a row, retry the typed
        // producer now against the exact pool used for this request.
        let (
            wire_tools,
            skip_global_cache_for_system_prompt,
            complete_wire_tools,
            available_tool_names,
        ) = self.build_wire_tools_with_complete().await?;
        if cache_nar_ingress
            && !crate::request_context::prompt_ingress_batch_finalized()
            && crate::request_context::has_staged_prompt_ingress_attachments()
            && crate::request_context::staged_prompt_ingress_attachment("skill_listing").is_none()
        {
            crate::request_context::prompt_ingress_producer_rows_or_else_fallible(
                self,
                "skill_listing",
                || async {
                    Ok(self
                        .skill_listing_prompt_ingress_attachment()
                        .await?
                        .into_iter()
                        .collect())
                },
            )
            .await?;
        }
        let reminders = self
            .collect_turn_reminders_for_prompt_ingress(
                in_human_turn,
                prompt_ingress_kind,
                user_cancel,
                &collector_context_attachments,
                // A host may also inject its own diagnostic source without
                // registering LSP. Only the language-server source needs shell
                // access in the current tool pool (Shell is the mobile host).
                self.tools.find_registered("LSP").is_none()
                    || available_tool_names.iter().any(|name| {
                        matches!(name.string_at(""), Some("Bash" | "Shell"))
                    }),
            )
            .await?;
        let mut guarded_async_hook_reminders = reminders.guarded_async_hook_reminders;
        let engine_reminder_sources = reminders.engine_reminder_sources;
        let transient_reminders = reminders.transient;
        // Durable completions first: they now live in history, so they belong
        // after the last real entry and before the transient reminders. The
        // snapshot was taken before they were appended.
        let task_notification_ids = reminders
            .task_notifications
            .iter()
            .map(ConversationMessage::id)
            .collect::<Vec<_>>();
        snapshot.extend(reminders.task_notifications);
        let mut turn_reminders =
            Vec::with_capacity(transient_reminders.len() + reminders.model_reminders.len());
        // Collectors can insert a later-produced attachment at an earlier
        // source position (for example, MCP instructions after a token row).
        // Stable sorting restores Native NAr order while retaining producer
        // order for rows that share the same insertion point.
        let mut positioned_model_reminders = reminders.model_reminders;
        positioned_model_reminders.sort_by_key(|(position, _)| *position);
        let mut model_reminders = positioned_model_reminders.into_iter().peekable();
        for index in 0..=transient_reminders.len() {
            while model_reminders
                .peek()
                .is_some_and(|(position, _)| *position == index)
            {
                turn_reminders.push(model_reminders.next().expect("peeked reminder").1);
            }
            if let Some(reminder) = transient_reminders.get(index) {
                turn_reminders.push(reminder.clone());
            }
        }
        snapshot.extend(turn_reminders.iter().cloned());
        // Native NAr/rle attaches the turn's reminders before the recursive
        // query emits Wi context announcements. Persistence and retries keep
        // this order; API text packing is a separate projection.
        snapshot.extend(context_announcements.messages.iter().cloned());

        // Inline calendar updates are durable tail context. Commit before this
        // step's deferred delta so only the new batch follows Date -> Deferred;
        // older history retains its exact identities, bytes and positions.
        let date_change_reminder = self.prepare_inline_date_context(user_cancel).await?;
        if let Some(reminder) = &date_change_reminder {
            if !snapshot.iter().any(|message| message.id() == reminder.id()) {
                snapshot.push(reminder.clone());
            }
            // The date was durably appended before the still-staged NAr
            // reminders. Include it in that same first-request projection so
            // later steps replay the identical Date -> NAr source order.
            turn_reminders.insert(0, reminder.clone());
        }

        // Rebuilt on every model step: a ToolSearch result marks schemas as
        // discovered, so the immediately following request must include them
        // with `defer_loading:true`. Computing it ADVANCES the announced-set
        // tracking, so it is computed ONCE here and reattached on re-snapshot.
        let ingress_batch_finalized = crate::request_context::prompt_ingress_batch_finalized();
        let mut deferred_wire_tool_names = self
            .tools
            .tool_search_view()
            .entries()
            .into_iter()
            .map(|entry| entry.name)
            .collect::<Vec<_>>();
        deferred_wire_tool_names.sort();
        deferred_wire_tool_names.dedup();
        let mut current_wire_tool_names = wire_tools
            .iter()
            .map(|tool| tool.name.clone())
            .collect::<Vec<_>>();
        // The final wire excludes undiscovered deferred schemas. NAr receives
        // the active tool pool before that projection, so reconstruct its
        // identity set from the exact shared deferred registry view.
        current_wire_tool_names.extend(deferred_wire_tool_names.iter().cloned());
        current_wire_tool_names.sort();
        current_wire_tool_names.dedup();
        let cached_deferred_attachment = cache_nar_ingress
            .then(|| {
                ingress_batch_finalized
                    .then(|| {
                        crate::request_context::staged_prompt_ingress_attachment(
                            "deferred_tools_delta",
                        )
                    })
                    .flatten()
            })
            .flatten();
        let deferred_rows: Vec<crate::request_context::PromptIngressAttachment> =
            if persistent_app_chat {
                // App Chat uses an eager authorized catalog, supplied in full
                // on each request; it has no Native deferred-tool replay state.
                Vec::new()
            } else if let Some(row) = cached_deferred_attachment {
                vec![row]
            } else if cache_nar_ingress && ingress_batch_finalized {
                Vec::new()
            } else if cache_nar_ingress {
                let rows: Vec<crate::request_context::PromptIngressAttachment> = if let Some(rows) =
                    crate::request_context::prompt_ingress_producer_rows("deferred_tools_delta")
                {
                    rows
                } else {
                    let rows: Vec<crate::request_context::PromptIngressAttachment> = self
                        .deferred_tools_prompt_ingress_attachment(
                            &current_wire_tool_names,
                            self.native_tool_pool_refresh_callback_available(),
                        )
                        .await
                        .into_iter()
                        .collect();
                    crate::request_context::cache_prompt_ingress_producer_rows_pending(
                        self,
                        "deferred_tools_delta",
                        rows.clone(),
                    )
                    .await
                    .unwrap_or(rows)
                };
                rows
            } else {
                self.deferred_tools_prompt_ingress_attachment(
                    &current_wire_tool_names,
                    native_nar_ingress.then(|| self.native_tool_pool_refresh_callback_available()).flatten(),
                )
                    .await
                    .into_iter()
                    .collect()
            };
        // A fresh step already advanced its deferred catalog cursor. Keep its
        // own stable rows through hooks and durable admission if cancelled.
        let deferred_commit = (!cache_nar_ingress && !deferred_rows.is_empty())
            .then(crate::request_context::preparation_commit_scope)
            .flatten();
        let native_tool_change_api_system_rows = if native_nar_ingress {
            let scope = self.native_tool_search_scope_snapshot();
            let latches = scope.native_tool_search_state();
            let beta_rejections = scope.beta_rejections();
            let mctc_beta = lingxi_llm_client::providers::anthropic::beta_repair::Beta::MidConversationToolChanges;
            let mcs_beta =
                lingxi_llm_client::providers::anthropic::beta_repair::Beta::MidConversationSystem;
            let mctc_supported = self.api.native_mid_conversation_tool_change_supported(
                &prepared_call.model,
                prepared_call.model_profile.as_deref(),
            ) == Some(true);
            crate::request_context::prompt_ingress_api_system_rows_or_else(
                self,
                "native_tool_changes",
                || {
                    if !mctc_supported
                        || !mid_conversation_tool_changes_feature_gate
                        || beta_rejections.rejected(mctc_beta)
                        || beta_rejections.rejected(mcs_beta)
                        || latches.tool_change_header_refused
                    {
                        return Vec::new();
                    }
                    deferred_rows
                        .iter()
                        .filter_map(|row| {
                            super::super::reminders_impl::native_tool_change_api_system_message(
                                row,
                                if inline_tools_feature_gate {
                                    &complete_wire_tools
                                } else {
                                    &[]
                                },
                            )
                        })
                        .collect()
                },
            )
            .await
        } else {
            Vec::new()
        };
        let projection_scope = self.native_tool_search_scope_snapshot();
        let projection_latches = projection_scope.native_tool_search_state();
        let projection_beta_rejections = projection_scope.beta_rejections();
        let mctc_beta =
            lingxi_llm_client::providers::anthropic::beta_repair::Beta::MidConversationToolChanges;
        let mcs_beta =
            lingxi_llm_client::providers::anthropic::beta_repair::Beta::MidConversationSystem;
        let mctc_supported = self.api.native_mid_conversation_tool_change_supported(
            &prepared_call.model,
            prepared_call.model_profile.as_deref(),
        ) == Some(true);
        let surface_late_tool_additions = mctc_supported
            && mid_conversation_tool_changes_feature_gate
            && !projection_beta_rejections.rejected(mctc_beta)
            && !projection_beta_rejections.rejected(mcs_beta)
            && !projection_latches.tool_change_header_refused
            && self.tools.deferral().keeps_deferred_tools();
        let by_value_tool_definition_names = |message: &ConversationMessage| {
            let ConversationMessage::System {
                api_system: Some(api_system),
                ..
            } = message
            else {
                return Vec::new();
            };
            api_system
                .content
                .iter()
                .filter_map(|block| {
                    let lingxi_core::types::ContentBlock::ProviderContent { protocol, value } =
                        block
                    else {
                        return None;
                    };
                    (protocol == "anthropic_messages"
                        && value.string_at("/type") == Some("tool_addition")
                        && value.string_at("/tool/type") == Some("tool_definition"))
                    .then(|| value.string_at("/tool/definition/name").map(str::to_owned))
                    .flatten()
                })
                .collect::<Vec<_>>()
        };
        let inline_tool_definition_names = surface_late_tool_additions
            .then(|| {
                snapshot
                    .iter()
                    .chain(turn_reminders.iter())
                    .chain(context_announcements.messages.iter())
                    .chain(native_tool_change_api_system_rows.iter())
                    .flat_map(by_value_tool_definition_names)
                    .collect::<std::collections::HashSet<_>>()
            })
            .filter(|names| !names.is_empty());
        let deferred_tools_projection_facts =
            crate::request_context::DeferredToolsProjectionFacts::new(
                surface_late_tool_additions,
                inline_tool_definition_names,
                deferred_wire_tool_names,
            );
        crate::request_context::set_deferred_tools_projection_facts(
            deferred_tools_projection_facts.clone(),
        );
        if native_nar_ingress {
            let scope = self.native_tool_search_scope_snapshot();
            let latches = scope.native_tool_search_state();
            let beta_rejections = scope.beta_rejections();
            let mctc_beta = lingxi_llm_client::providers::anthropic::beta_repair::Beta::MidConversationToolChanges;
            let mcs_beta =
                lingxi_llm_client::providers::anthropic::beta_repair::Beta::MidConversationSystem;
            let mctc_supported = self.api.native_mid_conversation_tool_change_supported(
                &prepared_call.model,
                prepared_call.model_profile.as_deref(),
            ) == Some(true);
            let use_tool_search = self.tools.deferral().request_supported()
                && wire_tools.iter().any(|tool| tool.name == "ToolSearch");
            let mctc_blocks_eligible = mctc_supported
                && mid_conversation_tool_changes_feature_gate
                && !beta_rejections.rejected(mctc_beta)
                && !beta_rejections.rejected(mcs_beta)
                && !latches.tool_change_header_refused
                && self.tools.deferral().keeps_deferred_tools();
            let inline_tool_names = wire_tools
                .iter()
                .filter(|tool| !tool.defer_loading)
                .map(|tool| tool.name.clone())
                .collect::<std::collections::HashSet<_>>();
            let produce_name_only_rows = || async {
                if !use_tool_search {
                    return Vec::new();
                }
                let addition_names =
                    super::super::reminders_impl::native_tool_change_addition_names(
                        &native_tool_change_api_system_rows,
                    );
                deferred_rows.iter().filter_map(|row| {
                    super::super::reminders_impl::deferred_tools_name_only_record_attachment(
                        row, self.tools.deferral(), use_tool_search,
                        mctc_blocks_eligible, &inline_tool_names, &addition_names,
                    )
                }).collect::<Vec<_>>()
            };
            if cache_nar_ingress {
                crate::request_context::prompt_ingress_producer_rows_or_else(
                    self,
                    "deferred_tools_record",
                    produce_name_only_rows,
                )
                .await;
            } else {
                let rows = produce_name_only_rows().await;
                self.persist_prompt_ingress_reminders(&rows).await;
            }
        }
        if cache_nar_ingress
            && !ingress_batch_finalized
            && deferred_rows.is_empty()
            && !crate::request_context::prompt_ingress_producer_is_complete("deferred_tools_delta")
        {
            let _ = crate::request_context::complete_prompt_ingress_producer_rows(
                self,
                "deferred_tools_delta",
                Vec::new(),
            )
            .await;
        }
        let deferred_attachment = deferred_rows.into_iter().next();
        let deferred_reminder = if let Some(row) = deferred_attachment {
            let pending_initial_producer = cache_nar_ingress
                && !ingress_batch_finalized
                && !crate::request_context::prompt_ingress_producer_is_complete(
                    "deferred_tools_delta",
                );
            // Admit the pristine source even when a request-only Mod hides it.
            // Persisted attachment screening below applies the Mod exactly once
            // after projection and is shared with retry and resume.
            if pending_initial_producer {
                let _ = crate::request_context::complete_prompt_ingress_producer_rows(
                    self,
                    "deferred_tools_delta",
                    vec![row.clone()],
                )
                .await;
            } else if !cache_nar_ingress {
                self.persist_prompt_ingress_reminder(&row).await;
            }
            let cached_rendered_count = row.rendered.array_len("").unwrap_or_default();
            let id = row.message.id();
            crate::request_context::render_deferred_tools_delta_for_request(
                id,
                &row.payload,
                (cached_rendered_count > 0).then_some(row.message),
                cached_rendered_count,
                &deferred_tools_projection_facts,
                crate::request_context::is_staged_name_only_announcement(id),
            )
        } else {
            None
        };
        drop(deferred_commit);
        if cache_nar_ingress {
            crate::request_context::mark_native_request_assembly_accepted();
            crate::request_context::finalize_prompt_ingress_batch(self, user_cancel).await?;

            // The request history snapshot predates accepted NAr publication.
            // Rebuild its current batch from the task-local identities that the
            // finalizer actually committed, so no pre-acceptance row can leak
            // into the request and no accepted row is lost from this request.
            let accepted_ingress =
                crate::request_context::staged_prompt_ingress_attachments().unwrap_or_default();
            let staged_ingress_ids = accepted_ingress
                .iter()
                .map(|row| row.message.id())
                .collect::<std::collections::HashSet<_>>();
            if crate::request_context::prompt_ingress_batch_finalized() {
                let model_visible_ingress_ids = accepted_ingress
                    .iter()
                    .filter(|row| row.rendered.array_len("").is_some_and(|length| length > 0))
                    .map(|row| row.message.id())
                    .collect::<std::collections::HashSet<_>>();
                let deferred_ingress_ids = accepted_ingress
                    .iter()
                    .filter(|row| row.payload.string_at("/type") == Some("deferred_tools_delta"))
                    .map(|row| row.message.id())
                    .collect::<std::collections::HashSet<_>>();
                let request_history_ids = model_visible_ingress_ids
                    .union(&deferred_ingress_ids)
                    .copied()
                    .collect::<std::collections::HashSet<_>>();
                let accepted_history = {
                    let session = self.session.lock().await;
                    session
                        .history
                        .iter()
                        .filter(|row| {
                            request_history_ids.contains(&row.id())
                                && !session.model_context_excluded_messages.contains(&row.id())
                        })
                        .map(|row| (row.id(), row.clone()))
                        .collect::<std::collections::HashMap<_, _>>()
                };
                let accepted_ids = accepted_history
                    .keys()
                    .copied()
                    .collect::<std::collections::HashSet<_>>();
                // A steering prompt must leave the initial batch in its
                // existing history positions. Remove only its transient
                // replays; fresh notices belong beside the later prompt.
                let mut retained_ingress_ids = std::collections::HashSet::new();
                snapshot.retain(|row| {
                    !staged_ingress_ids.contains(&row.id())
                        || (!owns_prompt_ingress
                            && accepted_ids.contains(&row.id())
                            && retained_ingress_ids.insert(row.id()))
                });
                turn_reminders.retain(|row| {
                    !staged_ingress_ids.contains(&row.id())
                        || (owns_prompt_ingress && accepted_ids.contains(&row.id()))
                });
                let mut accepted_history = accepted_history;
                for attachment in accepted_ingress {
                    if attachment
                        .rendered
                        .array_len("")
                        .is_some_and(|length| length > 0)
                        || attachment.payload.string_at("/type") == Some("deferred_tools_delta")
                    {
                        if let Some(message) = accepted_history.remove(&attachment.message.id()) {
                            if owns_prompt_ingress || retained_ingress_ids.insert(message.id()) {
                                snapshot.push(message);
                            }
                        }
                    }
                }
            } else {
                snapshot.retain(|row| !staged_ingress_ids.contains(&row.id()));
                // A cancellation at the commit boundary leaves the cached NAr
                // batch retryable, but this prepared step must not retain it.
                turn_reminders.retain(|row| !staged_ingress_ids.contains(&row.id()));
            }

            // This snapshot predates the NAr finalizer, which flushes the
            // current UPE and following prompt.submit rows into live history.
            // Copy only those exact buffered IDs from model-visible history so
            // the request projection can place the complete tail after NAr.
            // The finalizer remains the sole durable/live append path.
            let mut buffered_tail_ids = self.prompt_runtime.current_prompt_upe_attachment_ids();
            buffered_tail_ids
                .extend(crate::request_context::finalized_buffered_prompt_submit_row_ids());
            if !buffered_tail_ids.is_empty() {
                let snapshot_ids = snapshot
                    .iter()
                    .map(ConversationMessage::id)
                    .collect::<std::collections::HashSet<_>>();
                let missing_tail_rows = {
                    let session = self.session.lock().await;
                    session
                        .history
                        .iter()
                        .filter(|message| {
                            let id = message.id();
                            buffered_tail_ids.contains(&id)
                                && !snapshot_ids.contains(&id)
                                && !session.model_context_excluded_messages.contains(&id)
                        })
                        .cloned()
                        .collect::<Vec<_>>()
                };
                snapshot.extend(missing_tail_rows);
            }
        }
        // The one-shot unknown-command fallback has no regular-user ingress,
        // but Native still places its request-owned row after the initial NAr
        // reminders and before shared context. Later tool steps keep the
        // durable history order instead of moving that row again.
        if (is_regular_user_prompt && owns_prompt_ingress)
            || (native_nar_ingress
                && prompt_ingress_kind == crate::request_context::PromptIngressKind::Other)
        {
            crate::request_context::set_turn_projection(
                task_notification_ids
                    .into_iter()
                    .chain(turn_reminders.iter().map(ConversationMessage::id))
                    .collect(),
                context_announcements
                    .messages
                    .iter()
                    .map(ConversationMessage::id)
                    .collect(),
            );
        } else {
            crate::request_context::clear_turn_projection();
        }
        crate::request_context::attach(&mut snapshot);
        self.project_deferred_tools_request_view(&mut snapshot, deferred_tools_projection_facts);
        self.project_typed_attachment_order(
            &mut snapshot,
            &turn_reminders,
            &context_announcements.messages,
            self.api.supports_native_mid_conversation_system(
                &prepared_call.model,
                prepared_call.model_profile.as_deref(),
            ),
        )
        .await;
        if !native_tool_change_api_system_rows.is_empty() {
            crate::request_context::project_current_tool_change_rows(&mut snapshot);
        }
        // Fixed host/scalar context is an API prefix outside Native's typed
        // attachment grouping, so add it after the full-history projection.
        self.prepend_leading_context(&mut snapshot, &context_announcements)
            .await;
        if let Some(reminder) = deferred_reminder.clone() {
            if !snapshot.iter().any(|message| message.id() == reminder.id()) {
                snapshot.push(reminder);
            }
        }
        self.screen_mod_persisted_attachments(&mut snapshot).await;
        let tool_result_reminder_suffixes =
            self.tool_result_reminder_suffixes_for_snapshot(&snapshot);
        let mut thinking_resumption_host_facts = self
            .native_policy_host_facts_provider
            .as_ref()
            .map(|provider| provider().thinking_resumption)
            .unwrap_or_default();
        let native_resume_route_allowed = crate::output_recovery::native_route_supports_resumption(
            self.api.as_ref(),
            &prepared_call.model,
            prepared_call.model_profile.as_deref(),
        );
        thinking_resumption_host_facts.provider_route_allowed = Some(native_resume_route_allowed);
        let model_capability = if native_resume_route_allowed {
            self.api
                .native_model_option_capability_for_request(
                    &prepared_call.model,
                    prepared_call.model_profile.as_deref(),
                    "interleaved_thinking",
                )
                .or_else(|| {
                    crate::output_recovery::native_interleaved_thinking_default(
                        self.api.as_ref(),
                        &prepared_call.model,
                        prepared_call.model_profile.as_deref(),
                    )
                })
        } else {
            Some(false)
        };
        thinking_resumption_host_facts.model_capability_allowed =
            model_capability.or(thinking_resumption_host_facts.model_capability_allowed);
        thinking_resumption_host_facts.thinking_resumption_refused = self
            .api
            .native_thinking_resumption_refused()
            .or(thinking_resumption_host_facts.thinking_resumption_refused);
        crate::prompt::async_hook_response::retain_current_async_hook_reminders(
            &mut snapshot,
            &mut turn_reminders,
            &mut guarded_async_hook_reminders,
        );

        if let Some((row, projected)) = self.project_model_prompt_ingress_for_snapshot(
            &prepared_call.model, prepared_call.model_profile.as_deref(), &snapshot,
            &deferred_context_announcement_rows,
        ).await {
            if let Some(message) = projected {
                snapshot.push(message);
            }
            deferred_context_announcement_rows.push((row.message, row.payload));
        }
        self.project_dynamic_memory_context(&mut snapshot).await;
        self.project_request_announcements(
            &mut snapshot, &deferred_context_announcement_rows,
            &prepared_call.model, prepared_call.model_profile.as_deref(), &prompt_policy, &wire_tools,
        );
        self.project_headless_git(
            &mut snapshot, &mut deferred_context_announcement_rows,
            &prepared_call.model, prepared_call.model_profile.as_deref(), &wire_tools,
        ).await;
        let snapshot = self
            .prepare_persistent_chat_request(
                snapshot,
                system,
                &prepared_call.model,
                prepared_call.model_profile.as_deref(),
                &wire_tools,
                user_cancel,
            )
            .await?;
        // Native's server classifier is attached only to the selected
        // first-party Anthropic or Foundry Claude route. Resolve provider
        // identity instead of inferring eligibility from the model string.
        let native_anthropic_request_context = if native_request_route {
            let mut followup = if native_classifier_route {
                self.transcript
                    .auto_classifier_history
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .followup(&snapshot)
            } else {
                Default::default()
            };
            let policy = self.perms.permission_policy_snapshot();
            if native_classifier_route && self.config.interactive_session && !self.side_chat {
                followup.with_cli_selection(&self.tools);
                if policy.as_ref().is_some_and(|p| p.permission_mode == "auto" && p.active_auto_mode) {
                    let position = self.prompt_runtime.sdk_position.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    followup.with_cli_inputs(&position.cli_inputs, &snapshot);
                }
            }
            super::super::native_classifier_context::request_context(
                policy,
                native_classifier_route && !self.prompt_runtime.host_environment_probes_disabled,
                mid_conversation_tool_changes_route,
                mid_conversation_tool_changes_feature_gate,
                inline_tools_feature_gate,
                &self.config.query_source,
                &followup,
            )
            .await
        } else {
            None
        };
        self.record_context_projection(system, &snapshot, &wire_tools)
            .await;

        Ok(PreparedTurnStep {
            prompt_policy,
            effective_system_prompt: effective_system_prompt.clone(),
            snapshot: snapshot.into(),
            model: prepared_call.model,
            model_profile: prepared_call.model_profile,
            outgoing_history_rewriter: prepared_call.outgoing_history_rewriter,
            turn_reminders,
            engine_reminder_sources,
            tool_result_reminder_suffixes,
            native_anthropic_request_context,
            thinking_resumption_host_facts,
            guarded_async_hook_reminders,
            context_announcements,
            deferred_context_announcement_rows,
            deferred_system_prompt: system.cloned(),
            wire_tools,
            available_tool_names: Some(available_tool_names),
            skip_global_cache_for_system_prompt,
            deferred_reminder,
            date_change_reminder,
        })
        })).await
        })).await
    }

    /// Persist later-prepared attachments only when the request has not been
    /// cancelled. The initial prompt-ingress batch has its own commit boundary;
    /// these shared-context rows and the static prompt snapshot stay behind the
    /// post-prepare cancellation check.
    pub(crate) async fn persist_prepared_turn_attachments(&self, prepared: &mut PreparedTurnStep) {
        for (message, attachment) in
            std::mem::take(&mut prepared.deferred_context_announcement_rows)
        {
            if matches!(
                attachment.string_at("/type"),
                Some("model" | "remote_session_change")
            ) {
                if let Some(rendered) = crate::request_context::rendered_system_message(&message) {
                    self.persist_prompt_ingress_reminder(
                        &crate::request_context::PromptIngressAttachment {
                            message,
                            payload: attachment,
                            rendered,
                        },
                    )
                    .await;
                }
            } else {
                self.persist_model_reminder(message, attachment).await;
            }
        }
        if let Some(system) = prepared.deferred_system_prompt.take() {
            let route = crate::query_model::ModelRoute {
                model: prepared.model.clone(),
                profile: prepared.model_profile.clone(),
            };
            crate::query_model::ROUTE
                .scope(
                    Some(route.clone()),
                    super::super::prompt_selection::PROMPT_POLICY_OVERRIDE.scope(
                        (route, Arc::clone(&prepared.prompt_policy)),
                        self.record_prompt_snapshot_if_needed(Some(&system), &prepared.wire_tools),
                    ),
                )
                .await;
        }
    }
}

/// Reminders collected once for a single model step.
///
/// Transient reminders are re-appended when the same step rebuilds its request.
/// Task notifications are durable conversation events: they are persisted here
/// and returned separately so the caller can add them to a snapshot that was
/// captured before persistence without duplicating them on retry.
/// Model reminders retain their insertion positions among transient reminders;
/// preparation merges them into the reusable ordered request suffix.
pub(crate) struct TurnReminders {
    pub(crate) transient: Vec<ConversationMessage>,
    pub(crate) engine_reminder_sources: std::collections::HashMap<MessageId, EngineReminderSource>,
    pub(crate) task_notifications: Vec<ConversationMessage>,
    pub(crate) model_reminders: Vec<(usize, ConversationMessage)>,
    pub(crate) guarded_async_hook_reminders:
        Vec<(MessageId, Arc<dyn hooks::attachment::HookPublicationGuard>)>,
}

#[derive(Clone)]
pub(crate) struct EngineReminderSource {
    kind: &'static str,
    message: ConversationMessage,
    detail: Option<serde_json::Value>,
    todo_mode: Option<tool_task::reminder::ReminderMode>,
}

impl ConversationOrchestrator {
    async fn prepare_engine_attachment(
        &self,
        sources: &mut std::collections::HashMap<MessageId, EngineReminderSource>,
        kind: &'static str,
        message: ConversationMessage,
        detail: Option<serde_json::Value>,
    ) -> Option<ConversationMessage> {
        let source = EngineReminderSource {
            kind,
            message: message.clone(),
            detail: detail.clone(),
            todo_mode: if kind == "todo_reminder" {
                self.todo_reminder_mode().await
            } else {
                None
            },
        };
        let rendered = self
            .mod_prompt_attachment_with_detail(
                kind,
                message,
                serde_json::json!({"kind":"engine"}),
                detail,
            )
            .await?;
        sources.insert(rendered.id(), source);
        Some(rendered)
    }

    pub(crate) async fn rerender_prompt_reminders(
        &self,
        previous: &PreparedReminders,
        policy: &lingxi_core::host::prompt_policy::ResolvedPromptPolicy,
        tools: &[lingxi_core::host::SourceToolWireDefinition],
    ) -> PreparedReminders {
        let has_tool = |name: &str| tools.iter().any(|tool| tool.name == name);
        let mut reminders = Vec::with_capacity(previous.messages.len());
        for message in &previous.messages {
            let Some(source) = previous.engine_sources.get(&message.id()) else {
                // Durable notifications and guarded hook completions already
                // belong to this logical step. Never drain their queues again.
                reminders.push(message.clone());
                continue;
            };
            let enabled = match source.kind {
                "todo_reminder" => {
                    source.todo_mode.is_some()
                        && self.todo_reminder_mode().await == source.todo_mode
                        && match source.todo_mode {
                            Some(tool_task::reminder::ReminderMode::V1Todo) => {
                                has_tool("TodoWrite")
                            }
                            Some(tool_task::reminder::ReminderMode::V2Task) => {
                                has_tool("TaskCreate") && has_tool("TaskUpdate")
                            }
                            None => false,
                        }
                }
                "silent_turn_reminder" => {
                    policy.reminders.is_native()
                        && crate::prompt::silent_turn::is_enabled(&policy.target.canonical_model)
                }
                "tool_search_usage_reminder" => has_tool("ToolSearch"),
                _ => true,
            };
            if enabled {
                if let Some(rendered) = self
                    .mod_prompt_attachment_with_detail(
                        source.kind,
                        source.message.clone(),
                        serde_json::json!({"kind":"engine"}),
                        source.detail.clone(),
                    )
                    .await
                {
                    reminders.push(rendered);
                }
            }
        }
        PreparedReminders {
            messages: reminders,
            engine_sources: previous.engine_sources.clone(),
        }
    }

    fn push_engine_attachment<'a>(
        &'a self,
        output: &'a mut Vec<ConversationMessage>,
        sources: &'a mut std::collections::HashMap<MessageId, EngineReminderSource>,
        kind: &'static str,
        message: ConversationMessage,
    ) -> futures::future::BoxFuture<'a, ()> {
        Box::pin(async move {
            if let Some(message) = self
                .prepare_engine_attachment(sources, kind, message, None)
                .await
            {
                output.push(message);
            }
        })
    }

    /// Bool adapter retained only for existing unit tests that exercise the
    /// non-Native reminder collector directly. Production preparation passes
    /// the source-classified per-step kind below.
    #[cfg(test)]
    pub(crate) fn collect_turn_reminders<'a>(
        &'a self,
        in_human_turn: bool,
        is_regular_user_prompt: bool,
        user_cancel: Option<&'a CancellationToken>,
        context_attachments: &'a [lingxi_core::types::utf16_json::Utf16JsonProjection],
    ) -> futures::future::BoxFuture<'a, Result<TurnReminders, lingxi_core::settings::SettingsError>>
    {
        let kind = if is_regular_user_prompt {
            crate::request_context::PromptIngressKind::RegularUser
        } else {
            crate::request_context::PromptIngressKind::Other
        };
        self.collect_turn_reminders_for_prompt_ingress(
            in_human_turn,
            kind,
            user_cancel,
            context_attachments,
            true,
        )
    }

    /// Collect reminder producers in their model-facing order exactly once
    /// using the current model step's source-derived ingress class.
    pub(crate) fn collect_turn_reminders_for_prompt_ingress<'a>(
        &'a self,
        in_human_turn: bool,
        prompt_ingress_kind: crate::request_context::PromptIngressKind,
        user_cancel: Option<&'a CancellationToken>,
        context_attachments: &'a [lingxi_core::types::utf16_json::Utf16JsonProjection],
        include_diagnostics: bool,
    ) -> futures::future::BoxFuture<'a, Result<TurnReminders, lingxi_core::settings::SettingsError>>
    {
        // Reminder fan-out has a large state machine; allocate it here so
        // preparing a turn does not embed or copy that state through its callers.
        Box::pin(async move {
            if self.is_persistent_app_chat() {
                // Keep the explicit App prompt, loaded Skill instructions and
                // authorized wire tools in their normal request paths. Ambient
                // Native reminders are outside the durable App Chat contract.
                return Ok(TurnReminders {
                    transient: Vec::new(),
                    engine_reminder_sources: Default::default(),
                    task_notifications: Vec::new(),
                    model_reminders: Vec::new(),
                    guarded_async_hook_reminders: Vec::new(),
                });
            }
            let is_regular_user_prompt =
                prompt_ingress_kind == crate::request_context::PromptIngressKind::RegularUser;
            let native_nar_ingress =
                crate::request_context::is_native_nar_ingress(prompt_ingress_kind)
                    && self.owns_prompt_ingress_for_model_step().await;
            // Native 2.1.293 SIMPLE returns only the queued task attachments
            // before entering the ordinary reminder producer fan-out.
            if self.config.bare {
                let task_publication = crate::request_context::changed_files_publication_scope();
                crate::request_context::mark_changed_files_publication_started();
                let notification_rows = self
                    .task_notification_reminder_messages_for_step(in_human_turn)
                    .await;
                let staged_batch = native_nar_ingress
                    && !crate::request_context::prompt_ingress_batch_finalized()
                    && crate::request_context::has_staged_prompt_ingress_attachments();
                if !staged_batch {
                    for notification in &notification_rows {
                        self.persist_prompt_ingress_reminder(notification).await;
                    }
                }
                drop(task_publication);
                let task_notifications = notification_rows
                    .into_iter()
                    .map(|row| row.message)
                    .collect();
                return Ok(TurnReminders {
                    transient: Vec::new(),
                    engine_reminder_sources: Default::default(),
                    task_notifications,
                    model_reminders: Vec::new(),
                    guarded_async_hook_reminders: Vec::new(),
                });
            }
            let mut transient = Vec::new();
            let mut engine_reminder_sources = std::collections::HashMap::new();
            let mut model_reminders = Vec::new();
            let mut guarded_async_hook_reminders = Vec::new();
            // Pending NAr rows are request-local until the finalizer accepts
            // them. Once finalized, keep the historical live-ID filter so a
            // later re-snapshot does not resurrect rows removed by compaction.
            let mut staged_ingress = if native_nar_ingress {
                crate::request_context::staged_prompt_ingress_attachments()
            } else {
                None
            };
            if crate::request_context::prompt_ingress_batch_finalized() {
                if let Some(rows) = staged_ingress.as_mut() {
                    let session = self.session.lock().await;
                    let live_ids = session
                        .history
                        .iter()
                        .filter(|row| !session.model_context_excluded_messages.contains(&row.id()))
                        .map(ConversationMessage::id)
                        .collect::<std::collections::HashSet<_>>();
                    rows.retain(|row| live_ids.contains(&row.message.id()));
                }
            }
            let staged = |kind| {
                staged_ingress
                    .as_ref()
                    .and_then(|rows| {
                        rows.iter()
                            .find(|row| row.payload.string_at("/type") == Some(kind))
                    })
                    .map(|row| row.message.clone())
            };

            for kind in [
                "sandbox_instructions",
                "environment",
                "model",
                "output_style_instructions",
                "language",
            ] {
                if let Some(rows) = &staged_ingress {
                    transient.extend(
                        rows.iter()
                            .filter(|row| row.payload.string_at("/type") == Some(kind))
                            .map(|row| row.message.clone()),
                    );
                }
            }

            if let Some(reminder) = self.brief_mode_reminder_message() {
                transient.push(reminder);
            }
            if let Some(reminder) = staged("agent_listing_delta") {
                transient.push(reminder);
            } else if staged_ingress.is_none() {
                if let Some(reminder) = self.agent_listing_reminder_message().await {
                    self.push_engine_attachment(
                        &mut transient,
                        &mut engine_reminder_sources,
                        "agent_listing_delta",
                        reminder,
                    )
                    .await;
                }
            }
            let cache_changed_files_at_ingress = native_nar_ingress
                && staged_ingress.is_some()
                && self.owns_prompt_ingress_for_model_step().await;
            let changed_files_publication =
                crate::request_context::changed_files_publication_scope();
            let changed_file_rows = if cache_changed_files_at_ingress {
                crate::request_context::prompt_ingress_producer_rows_or_else(
                    self,
                    "changed_files",
                    || async { self.changed_files_reminders_for_delivery(user_cancel).await },
                )
                .await
            } else {
                // The ingress cache belongs to the initial prompt and its
                // preparation retries. Later steps, including a queued human
                // prompt classified as RegularUser, need a fresh check. The
                // accepted initial rows already live in ordinary history.
                self.changed_files_reminders_for_delivery(user_cancel).await
            };
            if !cache_changed_files_at_ingress {
                self.persist_prompt_ingress_reminders(&changed_file_rows)
                    .await;
            }
            // Initial notices survive a cancelled assembly in the pending
            // queue. Continuations finish normal history/JSONL publication.
            drop(changed_files_publication);
            for row in changed_file_rows {
                transient.push(row.message);
            }
            for reminder in self
                .nested_memory_reminder_messages(context_attachments)
                .await
            {
                // Keep its raw identity in the reusable suffix even when a
                // Mod suppresses the outgoing view. The common persisted-row
                // screen below renders it once for this request and every retry.
                model_reminders.push((transient.len(), reminder));
            }
            if let Some(reminder) = self.skill_discovery_reminder_message().await {
                self.push_engine_attachment(
                    &mut transient,
                    &mut engine_reminder_sources,
                    "skill_discovery",
                    reminder,
                )
                .await;
            }
            if let Some(reminder) = staged("skill_listing") {
                transient.push(reminder);
            } else if staged_ingress.is_none() {
                if let Some(reminder) = self.skill_listing_reminder_message().await? {
                    self.push_engine_attachment(
                        &mut transient,
                        &mut engine_reminder_sources,
                        "skill_listing",
                        reminder,
                    )
                    .await;
                }
            }
            let mcp_instructions_position = transient.len();

            let plan_reminders = self.plan_mode_turn_messages().await;
            let has_reentry = plan_reminders.len() > 1;
            let plan_detail = if plan_reminders.is_empty() {
                None
            } else {
                let session_id = self.session.lock().await.session_id;
                let plan_file_path = self.session_plan_file_path(&session_id);
                let has_plan = std::path::Path::new(&plan_file_path).exists();
                let emitted = self
                    .prompt_runtime
                    .plan_reminder_cadence
                    .lock()
                    .await
                    .attachments_emitted;
                let reminder = if emitted % PLAN_FULL_REMINDER_EVERY_N_ATTACHMENTS == 1 {
                    "full"
                } else {
                    "sparse"
                };
                Some((plan_file_path, has_plan, reminder))
            };
            for (index, reminder) in plan_reminders.into_iter().enumerate() {
                let kind = if has_reentry && index == 0 {
                    "plan_mode_reentry"
                } else {
                    "plan_mode"
                };
                let detail = plan_detail.as_ref().map(|(path, exists, cadence)| {
                    if kind == "plan_mode_reentry" {
                        serde_json::json!({"planFilePath":path})
                    } else {
                        serde_json::json!({
                            "reminder":cadence,
                            "planFilePath":path,
                            "hasPlan":exists
                        })
                    }
                });
                if let Some(reminder) = self
                    .prepare_engine_attachment(&mut engine_reminder_sources, kind, reminder, detail)
                    .await
                {
                    transient.push(reminder);
                }
            }
            if let Some(reminder) = self.plan_mode_exit_message().await {
                let session_id = self.session.lock().await.session_id;
                let plan_file_path = self.session_plan_file_path(&session_id);
                let has_plan = std::path::Path::new(&plan_file_path).exists();
                if let Some(reminder) = self
                    .prepare_engine_attachment(
                        &mut engine_reminder_sources,
                        "plan_mode_exit",
                        reminder,
                        Some(serde_json::json!({"planFilePath":plan_file_path,"hasPlan":has_plan})),
                    )
                    .await
                {
                    transient.push(reminder);
                }
            }
            // NAr's primary-model policy producer is staged with the complete
            // ingress batch, but unlike the individual staged reminder lanes it
            // has no transient collector. Reattach its current typed rows after
            // plan-mode rows and before Native's todo/reminder tail.
            for kind in ["proactivity", "auto_mode", "auto_mode_exit"] {
                if let Some(reminder) = staged(kind) {
                    model_reminders.push((transient.len(), reminder));
                }
            }

            // `todo_reminder_message` already returns a system-reminder envelope.
            let todo_reminder = self.todo_reminder_message().await;
            let todo_reminder_fired = todo_reminder.is_some();
            if let Some(reminder) = todo_reminder {
                self.push_engine_attachment(
                    &mut transient,
                    &mut engine_reminder_sources,
                    "todo_reminder",
                    reminder,
                )
                .await;
            }
            if let Some(reminder) = self
                .tool_search_usage_reminder_message(todo_reminder_fired)
                .await
            {
                self.push_engine_attachment(
                    &mut transient,
                    &mut engine_reminder_sources,
                    "tool_search_usage_reminder",
                    reminder,
                )
                .await;
            }
            if let Some(reminder) = self.silent_turn_reminder_message().await {
                self.push_engine_attachment(
                    &mut transient,
                    &mut engine_reminder_sources,
                    "silent_turn_reminder",
                    reminder,
                )
                .await;
            }
            let task_publication = crate::request_context::changed_files_publication_scope();
            crate::request_context::mark_changed_files_publication_started();
            let notification_rows = self
                .task_notification_reminder_messages_for_step(in_human_turn)
                .await;
            if staged_ingress.is_none() || crate::request_context::prompt_ingress_batch_finalized()
            {
                for notification in &notification_rows {
                    self.persist_prompt_ingress_reminder(notification).await;
                }
            }
            drop(task_publication);
            let task_notifications = notification_rows
                .into_iter()
                .map(|row| row.message)
                .collect();

            for reminder in self.async_hook_response_mod_messages().await {
                if let Some(guard) = reminder.publication_guard {
                    guarded_async_hook_reminders.push((reminder.message.id(), guard));
                }
                transient.push(reminder.message);
            }
            // PostToolBatch additionalContext is already present in durable
            // session history. Carry only its private generation authority through
            // the same final request-admission filter as async hook reminders.
            guarded_async_hook_reminders.extend(
                self.prompt_runtime
                    .take_guarded_prompt_message_guards()
                    .await,
            );

            // Task completion can enqueue memory updates, so this must follow the
            // notification drain and persistence above.
            for reminder in self.memory_update_reminder_messages().await {
                let id = reminder.id();
                let previous_len = transient.len();
                self.push_engine_attachment(
                    &mut transient,
                    &mut engine_reminder_sources,
                    "memory_update",
                    reminder,
                )
                .await;
                if transient.len() == previous_len {
                    self.acknowledge_consumed_reminder_ids(&[id]).await;
                }
            }
            let recall_position = transient.len();
            for reminder in self
                .relevant_memory_reminders_for_step(is_regular_user_prompt)
                .await
            {
                self.push_engine_attachment(
                    &mut transient,
                    &mut engine_reminder_sources,
                    "relevant_memories",
                    reminder,
                )
                .await;
            }
            let has_recall = transient.len() > recall_position;
            if let Some(reminder) = self.output_style_reminder_message().await {
                self.push_engine_attachment(
                    &mut transient,
                    &mut engine_reminder_sources,
                    "output_style",
                    reminder,
                )
                .await;
            }
            let total_tokens = if staged_ingress.is_none() {
                self.total_tokens_reminder_message(is_regular_user_prompt)
                    .await
            } else {
                None
            };
            let token_notice = if let Some(reminder) = staged("total_tokens_reminder") {
                Some(reminder)
            } else if let Some(reminder) = total_tokens {
                let content = reminder.text_content();
                let text = content
                    .strip_prefix("<system-reminder>\n")
                    .and_then(|text| text.strip_suffix("\n</system-reminder>"))
                    .unwrap_or(&content);
                let attachment = serde_json::json!({"type":"total_tokens_reminder", "text":text});
                let attachment =
                    lingxi_core::types::utf16_json::Utf16JsonProjection::from_serde_value(
                        &attachment,
                    )
                    .expect("generated total-token reminder attachment is valid JSON");
                Some(self.persist_model_reminder(reminder, attachment).await)
            } else {
                None
            };
            if let Some(reminder) = token_notice {
                if has_recall && !is_regular_user_prompt {
                    // The token notice precedes the first recalled file on
                    // both routes. Tag only this step's API copy.
                    let origin = lingxi_core::types::utf16_json::Utf16JsonProjection::plain(
                        serde_json::json!({"type":"total_tokens_reminder"}),
                    );
                    model_reminders.push((recall_position, reminder.with_origin(origin)));
                } else {
                    model_reminders.push((transient.len(), reminder));
                }
            }
            // Native appends diagnostics after the token notice. A disabled
            // source must keep its pending notifications for a later step.
            if include_diagnostics {
                if let Some(reminder) = self.new_diagnostics_reminder_message().await {
                    self.push_engine_attachment(
                        &mut transient,
                        &mut engine_reminder_sources,
                        "diagnostics",
                        reminder,
                    )
                    .await;
                }
            }
            if let Some(reminder) = staged("budget_usd") {
                model_reminders.push((transient.len(), reminder));
            }

            if let Some(reminder) = staged("mcp_instructions_delta") {
                model_reminders.push((mcp_instructions_position, reminder));
            } else if native_nar_ingress
                && !crate::request_context::prompt_ingress_batch_finalized()
            {
                let rows = crate::request_context::prompt_ingress_producer_rows_or_else(
                    self,
                    "mcp_instructions_delta",
                    || async {
                        self.mcp_instructions_prompt_ingress_attachment()
                            .await
                            .into_iter()
                            .collect()
                    },
                )
                .await;
                if let Some(row) = rows.into_iter().next() {
                    let message = row.message.clone();
                    if staged_ingress.is_none() {
                        self.persist_prompt_ingress_reminder(&row).await;
                    }
                    model_reminders.push((mcp_instructions_position, message));
                }
            } else if native_nar_ingress {
                if let Some(row) =
                    crate::request_context::prompt_ingress_producer_rows("mcp_instructions_delta")
                        .and_then(|rows| rows.into_iter().next())
                {
                    model_reminders.push((mcp_instructions_position, row.message));
                }
            } else if !native_nar_ingress {
                if let Some(row) = self.mcp_instructions_prompt_ingress_attachment().await {
                    let commit = crate::request_context::preparation_commit_scope();
                    self.persist_prompt_ingress_reminder(&row).await;
                    model_reminders.push((mcp_instructions_position, row.message));
                    drop(commit);
                }
            }

            if let Some(reminder) = staged("mcp_dropped_tools_delta") {
                model_reminders.push((mcp_instructions_position, reminder));
            } else if native_nar_ingress
                && !crate::request_context::prompt_ingress_batch_finalized()
            {
                let rows = crate::request_context::prompt_ingress_producer_rows_or_else(
                    self,
                    "mcp_dropped_tools_delta",
                    || async {
                        self.mcp_dropped_tools_prompt_ingress_attachment()
                            .await
                            .into_iter()
                            .collect()
                    },
                )
                .await;
                if let Some(row) = rows.into_iter().next() {
                    if staged_ingress.is_none() {
                        self.persist_prompt_ingress_reminder(&row).await;
                    }
                    model_reminders.push((mcp_instructions_position, row.message));
                }
            } else if native_nar_ingress {
                if let Some(row) =
                    crate::request_context::prompt_ingress_producer_rows("mcp_dropped_tools_delta")
                        .and_then(|rows| rows.into_iter().next())
                {
                    model_reminders.push((mcp_instructions_position, row.message));
                }
            } else if let Some(row) = self.mcp_dropped_tools_prompt_ingress_attachment().await {
                let commit = crate::request_context::preparation_commit_scope();
                model_reminders.push((mcp_instructions_position, row.message.clone()));
                self.persist_prompt_ingress_reminder(&row).await;
                drop(commit);
            }

            Ok(TurnReminders {
                transient,
                engine_reminder_sources,
                task_notifications,
                model_reminders,
                guarded_async_hook_reminders,
            })
        })
    }

    pub(crate) fn tool_result_reminder_suffixes_for_snapshot(
        &self,
        snapshot: &[ConversationMessage],
    ) -> Vec<llm_runtime::convert::AnthropicToolResultReminderSuffix> {
        let attachments = self
            .transcript
            .model_reminder_attachments
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        total_token_reminder_suffixes_from_history(snapshot, &attachments)
    }
}

fn total_token_reminder_suffixes_from_history(
    snapshot: &[ConversationMessage],
    attachments: &std::collections::HashMap<
        MessageId,
        lingxi_core::types::utf16_json::Utf16JsonProjection,
    >,
) -> Vec<llm_runtime::convert::AnthropicToolResultReminderSuffix> {
    use lingxi_core::types::ContentBlock;

    let mut current_tool_result = None;
    let mut suffixes = Vec::new();
    for message in snapshot {
        match message {
            ConversationMessage::User {
                id, is_meta: true, ..
            } => {
                let Some(attachment) = attachments.get(id) else {
                    continue;
                };
                if attachment.string_at("/type") != Some("total_tokens_reminder") {
                    continue;
                }
                let Some(tool_use_id) = current_tool_result.clone() else {
                    continue;
                };
                if let Some(text) = total_token_reminder_source(message) {
                    suffixes.push(llm_runtime::convert::AnthropicToolResultReminderSuffix {
                        tool_use_id,
                        reminder_message_id: *id,
                        text,
                    });
                }
            }
            ConversationMessage::User {
                content,
                is_meta: false,
                ..
            } => {
                current_tool_result = if !content.is_empty()
                    && content
                        .iter()
                        .all(|block| matches!(block, ContentBlock::ToolResult { .. }))
                {
                    content.iter().rev().find_map(|block| match block {
                        ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.clone()),
                        _ => None,
                    })
                } else {
                    None
                };
            }
            ConversationMessage::Assistant { .. } | ConversationMessage::System { .. } => {
                current_tool_result = None;
            }
        }
    }
    suffixes
}

fn total_token_reminder_source(
    message: &ConversationMessage,
) -> Option<lingxi_core::types::utf16_json::Utf16JsonProjection> {
    let ConversationMessage::User { content, .. } = message else {
        return None;
    };
    if content.len() != 1 {
        return None;
    }
    match content.first()? {
        lingxi_core::types::ContentBlock::Text { text, .. } => Some(
            lingxi_core::types::utf16_json::Utf16JsonProjection::from(text.as_str()),
        ),
        lingxi_core::types::ContentBlock::TextJsUtf16 {
            text,
            utf16_code_units,
            ..
        } => lingxi_core::types::utf16_json::Utf16JsonProjection::root_string(
            text.clone(),
            utf16_code_units.clone(),
        )
        .ok(),
        _ => None,
    }
}

#[cfg(test)]
mod prompt_ingress_classifier_tests {
    use super::*;
    use crate::request_context::PromptIngressKind::{DirectBash, LocalSkill, Other, RegularUser};
    use lingxi_core::types::{ContentBlock, MessageId};

    fn user(text: &str) -> ConversationMessage {
        ConversationMessage::user(MessageId::new(), text.to_owned())
    }

    fn meta(text: &str) -> ConversationMessage {
        ConversationMessage::user_meta(MessageId::new(), text.to_owned())
    }

    fn skill_body() -> ConversationMessage {
        let mut body = meta("expanded skill body");
        if let ConversationMessage::User { turn_companion, .. } = &mut body {
            *turn_companion = Some(Some(true));
        }
        body
    }

    fn assistant() -> ConversationMessage {
        ConversationMessage::Assistant {
            per_turn_effort: None,
            id: MessageId::new(),
            content: vec![ContentBlock::Text {
                text: "skill response".into(),
                citations: None,
            }],
            stop_reason: Some("end_turn".into()),
            resumable: None,
        }
    }

    fn tool_result() -> ConversationMessage {
        ConversationMessage::User {
            api_message_override: None,
            interrupted_by_shutdown: None,
            refused_message_id: None,
            id: MessageId::new(),
            content: vec![ContentBlock::ToolResult {
                tool_use_id: lingxi_core::types::ToolUseId::from("toolu_skill"),
                content: "done".into(),
                is_error: Some(false),
                provider_tool_use_id: None,
                content_blocks: None,
            }],
            is_meta: false,
            is_compact_summary: false,
            is_visible_in_transcript_only: false,
            turn_companion: None,
            usage_limit_note: None,
            origin: None,
            turn_origin: None,
        }
    }

    #[test]
    fn direct_bash_header_text_alone_does_not_change_history_classification() {
        assert_eq!(
            classify_prompt_ingress_history(&[user("<bash-input>echo hi</bash-input>")], |_| false),
            RegularUser,
            "only the host-stamped queue source marks DirectBash; XML-like text is not authority"
        );
        assert_ne!(DirectBash, RegularUser);
    }

    #[test]
    fn trusted_companion_body_classifies_typed_and_cold_skill_rows_as_nonregular() {
        let rows = vec![
            user("/review"),
            skill_body(),
            meta("UserPromptExpansion additional context"),
            meta("environment metadata"),
        ];
        assert_eq!(
            classify_prompt_ingress_history(&rows, |_| false),
            LocalSkill,
            "metadata rows are skipped back to the trusted companion body, not its header text"
        );
        assert_eq!(
            classify_prompt_ingress_history(&rows, |_| false),
            LocalSkill,
            "the same persisted row shape is sufficient after cold reconstruction"
        );
    }

    #[test]
    fn assistant_tool_result_and_new_ordinary_user_end_the_skill_classifier_window() {
        let prefix = vec![user("/review"), skill_body()];
        let mut after_assistant = prefix.clone();
        after_assistant.push(assistant());
        assert_eq!(
            classify_prompt_ingress_history(&after_assistant, |_| false),
            Other
        );

        let mut after_tool_result = prefix.clone();
        after_tool_result.push(tool_result());
        assert_eq!(
            classify_prompt_ingress_history(&after_tool_result, |_| false),
            Other
        );

        let mut after_new_user = prefix;
        after_new_user.push(user("new human prompt"));
        assert_eq!(
            classify_prompt_ingress_history(&after_new_user, |_| false),
            RegularUser
        );
    }

    #[test]
    fn an_injected_user_row_stops_instead_of_inheriting_an_old_companion() {
        let mut rows = vec![user("/review"), skill_body()];
        let injected = user("tool supplied prompt");
        let injected_id = injected.id();
        rows.push(injected);
        assert_eq!(
            classify_prompt_ingress_history(&rows, |id| *id == injected_id),
            Other
        );
    }
}

#[cfg(test)]
#[path = "prepare_tool_result_reminder_tests.rs"]
mod tool_result_reminder_tests;

#[cfg(test)]
#[path = "deferred_tools_projection_tests.rs"]
mod deferred_tools_projection_tests;
