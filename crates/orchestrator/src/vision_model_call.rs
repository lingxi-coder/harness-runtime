use std::collections::HashSet;
use std::sync::Arc;

use async_trait::async_trait;
use lingxi_core::types::{
    ContentBlock, ConversationMessage, MediaAnalysis, MessageId, MessageRole,
};
use llm_runtime::LlmError;
use sidequery::{
    filter_messages_to_fingerprints, prepare_media_for_nonvision, PreparedDelegation, VisionPacket,
    PROMPT_VERSION,
};

use crate::conversation::{
    ConversationOrchestrator, ModelCallPath, ModelCallPreparer, OutgoingHistoryRewriter,
    PreparedModelCall,
};
use crate::error::OrchestratorError;

const MEDIA_PROGRESS_NAME: &str = "VisionDelegation";

pub(crate) struct VisionModelCallPreparer {
    enabled: bool,
}

impl VisionModelCallPreparer {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self { enabled: true }
    }

    #[must_use]
    pub(crate) fn with_enabled(enabled: bool) -> Self {
        Self { enabled }
    }
}

impl Default for VisionModelCallPreparer {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ModelCallPreparer for VisionModelCallPreparer {
    async fn prepare(
        &self,
        orch: &ConversationOrchestrator,
        _path: ModelCallPath,
        _system_prompt: Option<
            &lingxi_llm_client::providers::anthropic::system_prompt::SystemPromptInput,
        >,
        cancel: Option<&tokio_util::sync::CancellationToken>,
        mut draft: PreparedModelCall,
    ) -> Result<PreparedModelCall, OrchestratorError> {
        // Do not delegate or reject a previous screen that has already been used.
        llm_runtime::project_android_observations(&mut draft.history_snapshot);
        let route = orch
            .api
            .resolve_media_route(&draft.model, draft.model_profile.as_deref())
            .map_err(OrchestratorError::ApiCall)?;

        if route.main.capabilities.vision {
            return Ok(finish_prepared_call(
                draft,
                true,
                route.main.capabilities.documents,
                None,
            ));
        }
        let prepared_full =
            prepare_for_main(&draft.history_snapshot, route.main.capabilities.documents)?;
        if prepared_full.media.is_empty() {
            return Ok(finish_prepared_call(
                draft,
                false,
                route.main.capabilities.documents,
                Some(prepared_full.rewritten_messages),
            ));
        }
        if !self.enabled {
            return Err(OrchestratorError::ApiCall(
                LlmError::MediaDelegationUnavailable {
                    message: "vision delegation is disabled".to_string(),
                },
            ));
        }
        let delegate = route.vision_delegate.as_ref().ok_or_else(|| {
            OrchestratorError::ApiCall(LlmError::MediaDelegationUnavailable {
                message: format!(
                    "model '{}' cannot accept images and no vision delegate is configured",
                    route.main.display_model
                ),
            })
        })?;

        let Some(question_index) = last_real_user_index(&draft.history_snapshot) else {
            return Ok(finish_prepared_call(
                draft,
                false,
                route.main.capabilities.documents,
                Some(prepared_full.rewritten_messages),
            ));
        };
        let question_key = draft.history_snapshot[question_index].id().to_string();
        let question_messages = draft.history_snapshot[question_index..].to_vec();
        let prepared_question = prepare_for_delegate(&question_messages)?;
        let question_fingerprints = prepared_question
            .media
            .iter()
            .map(|media| media.fingerprint.clone())
            .collect::<Vec<_>>();
        if question_fingerprints.is_empty() {
            return Ok(finish_prepared_call(
                draft,
                false,
                route.main.capabilities.documents,
                Some(prepared_full.rewritten_messages),
            ));
        }

        let covered = covered_delegate_fingerprints(
            &draft.history_snapshot,
            &question_key,
            &delegate.request_model,
        );
        let uncovered: HashSet<String> = question_fingerprints
            .iter()
            .filter(|fingerprint| !covered.contains(*fingerprint))
            .cloned()
            .collect();
        if uncovered.is_empty() {
            return Ok(finish_prepared_call(
                draft,
                false,
                route.main.capabilities.documents,
                Some(prepared_full.rewritten_messages),
            ));
        }

        let packet = VisionPacket {
            question_key: question_key.clone(),
            model: delegate.request_model.clone(),
            profile: Some(delegate.profile_name.clone()),
            current_user_text: latest_real_user_text(&draft.history_snapshot),
            prior_text_context: prior_text_context(&draft.history_snapshot, question_index),
            media_messages: filter_messages_to_fingerprints(&question_messages, &uncovered)
                .map_err(as_media_error)?,
        };
        let progress_id = format!("vision-delegation:{question_key}");
        let status = format!(
            "正在用 `{}` 分析 {} 张图片",
            delegate.request_model,
            uncovered.len()
        );
        let mut cost_scope = orch
            .model_runtime
            .cost_scope
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if cost_scope.is_none() {
            if let Some(tracker) = orch.model_runtime.cost_tracker.as_ref() {
                let session_id = orch.session.lock().await.session_id;
                cost_scope = Some(tracker.session_scope(session_id));
            }
        }
        if let Some(scope) = cost_scope.as_ref() {
            scope.preflight().await.map_err(|error| {
                OrchestratorError::Internal(format!(
                    "vision cost durability preflight failed: {error}"
                ))
            })?;
        }
        orch.output
            .emit_hook_progress_started(
                &progress_id,
                MEDIA_PROGRESS_NAME,
                MEDIA_PROGRESS_NAME,
                Some(&status),
            )
            .await;
        let progress = VisionProgressGuard::new(orch.output.clone(), progress_id);
        // The progress sink may itself await. Re-check the captured session
        // immediately before the paid delegation so a freeze that landed
        // while opening progress cannot leak one more provider request.
        if let Some(scope) = cost_scope.as_ref() {
            scope.preflight().await.map_err(|error| {
                OrchestratorError::Internal(format!(
                    "vision cost durability preflight failed: {error}"
                ))
            })?;
        }
        let analyzed = if let Some(cancel) = cancel {
            tokio::select! {
                result = orch.api.analyze_vision_delegation(packet) => {
                    result.map_err(OrchestratorError::ApiCall)
                }
                () = cancel.cancelled() => Err(OrchestratorError::VisionDelegationCancelled),
            }
        } else {
            orch.api
                .analyze_vision_delegation(packet)
                .await
                .map_err(OrchestratorError::ApiCall)
        };
        let owned_cost_response = match &analyzed {
            Ok(result) if result.api_calls > 0 => cost_scope.as_ref().map(|scope| {
                (
                    scope.submit_model_response(cost::CostModelResponse {
                        model_ref: crate::cost_wiring::model_ref_from_string(
                            &delegate.request_model,
                            Some(delegate.profile_name.as_str()),
                        ),
                        usage: result.usage,
                        duration: result.elapsed,
                        retries: result.retry_count,
                        cache_read_input_tokens: result.usage.tokens.cache_read,
                        cache_creation_input_tokens: result
                            .usage
                            .tokens
                            .cache_write
                            .saturating_add(result.usage.tokens.cache_write_1h),
                        is_batch_request: false,
                        account: None,
                        bus: orch.model_runtime.analytics_bus.clone(),
                    }),
                    result.api_calls,
                )
            }),
            Err(OrchestratorError::ApiCall(LlmError::MediaDelegationPartial {
                accounting,
                ..
            })) if accounting.api_calls > 0 => cost_scope.as_ref().map(|scope| {
                let usage = cost::Usage {
                    tokens: cost::TokenUsage {
                        input: accounting.input_tokens,
                        output: accounting.output_tokens,
                        cache_write: accounting.cache_write,
                        cache_read: accounting.cache_read,
                        reasoning_output: accounting.reasoning_output,
                        cache_write_1h: accounting.cache_write_1h,
                    },
                    server_tool_use: None,
                    speed: None,
                };
                (
                    scope.submit_model_response(cost::CostModelResponse {
                        model_ref: crate::cost_wiring::model_ref_from_string(
                            &delegate.request_model,
                            Some(delegate.profile_name.as_str()),
                        ),
                        usage,
                        duration: accounting.elapsed(),
                        retries: accounting.retry_count,
                        cache_read_input_tokens: usage.tokens.cache_read,
                        cache_creation_input_tokens: usage
                            .tokens
                            .cache_write
                            .saturating_add(usage.tokens.cache_write_1h),
                        is_batch_request: false,
                        account: None,
                        bus: orch.model_runtime.analytics_bus.clone(),
                    }),
                    accounting.api_calls,
                )
            }),
            _ => None,
        };
        progress.finish().await;
        if let Some((receipt, api_calls)) = owned_cost_response {
            let settlement = receipt.settle().await;
            orch.model_runtime
                .api_calls_recorded
                .fetch_add(api_calls, std::sync::atomic::Ordering::SeqCst);
            if let Err(error) = settlement.persistence_result() {
                orch.note_cost_settlement_failure(error).await;
            }
        }
        let analyzed = match analyzed {
            Ok(analyzed) => analyzed,
            Err(OrchestratorError::ApiCall(LlmError::MediaDelegationPartial {
                message,
                accounting: _,
            })) => {
                return Err(OrchestratorError::ApiCall(
                    LlmError::MediaDelegationUnavailable { message },
                ));
            }
            Err(error) => return Err(error),
        };
        ensure_not_cancelled(cancel)?;

        let appended = maybe_append_analysis(
            orch,
            &question_key,
            &question_fingerprints,
            analyzed.analysis,
            cancel,
        )
        .await?;
        let Some(message) = appended else {
            return Err(OrchestratorError::ApiCall(
                LlmError::MediaDelegationUnavailable {
                    message:
                        "conversation changed while vision delegation was running; retry the turn"
                            .to_string(),
                },
            ));
        };
        if let Err(error) = ensure_not_cancelled(cancel) {
            discard_analysis_message(orch, &message).await;
            return Err(error);
        }
        orch.persist_message_to_jsonl(&message).await;
        let refreshed_history = {
            let session = orch.session.lock().await;
            session.model_context_history()
        };
        let rewritten = rewrite_for_main(refreshed_history, route.main.capabilities.documents)?;
        Ok(finish_prepared_call(
            draft,
            false,
            route.main.capabilities.documents,
            Some(rewritten),
        ))
    }
}

struct VisionProgressGuard {
    output: Arc<dyn lingxi_core::host::OutputStream>,
    id: String,
    armed: bool,
}

impl VisionProgressGuard {
    fn new(output: Arc<dyn lingxi_core::host::OutputStream>, id: String) -> Self {
        Self {
            output,
            id,
            armed: true,
        }
    }

    async fn finish(mut self) {
        self.armed = false;
        self.output.emit_hook_progress_finished(&self.id).await;
    }
}

impl Drop for VisionProgressGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let output = self.output.clone();
        let id = self.id.clone();
        runtime.spawn(async move {
            output.emit_hook_progress_finished(&id).await;
        });
    }
}

struct VisionHistoryRewriter {
    documents_supported: bool,
}

#[async_trait]
impl OutgoingHistoryRewriter for VisionHistoryRewriter {
    async fn rewrite(
        &self,
        orch: &ConversationOrchestrator,
        mut raw_history: Vec<ConversationMessage>,
    ) -> Result<Vec<ConversationMessage>, OrchestratorError> {
        // The retry wrapper filters again on return. Excluded rows must not
        // close the current Android observation before we prepare the media.
        {
            let session = orch.session.lock().await;
            let excluded = &session.model_context_excluded_messages;
            if !excluded.is_empty() {
                raw_history.retain(|message| !excluded.contains(&message.id()));
            }
        }
        rewrite_for_main(raw_history, self.documents_supported)
    }
}

fn finish_prepared_call(
    draft: PreparedModelCall,
    native_vision: bool,
    documents_supported: bool,
    rewritten_history: Option<Vec<ConversationMessage>>,
) -> PreparedModelCall {
    if native_vision {
        return draft;
    }
    PreparedModelCall {
        history_snapshot: rewritten_history.unwrap_or(draft.history_snapshot),
        model: draft.model,
        model_profile: draft.model_profile,
        outgoing_history_rewriter: Some(Arc::new(VisionHistoryRewriter {
            documents_supported,
        })),
    }
}

async fn maybe_append_analysis(
    orch: &ConversationOrchestrator,
    expected_question_key: &str,
    expected_fingerprints: &[String],
    analysis: MediaAnalysis,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<Option<ConversationMessage>, OrchestratorError> {
    if analysis.media_fingerprints.is_empty() {
        return Ok(None);
    }

    let mut session = orch.session.lock().await;
    ensure_not_cancelled(cancel)?;
    let visible = |message: &ConversationMessage| {
        !session
            .model_context_excluded_messages
            .contains(&message.id())
    };
    let Some(question_index) = session
        .history
        .iter()
        .rposition(|message| visible(message) && real_user_content(message).is_some())
    else {
        return Ok(None);
    };
    if session.history[question_index].id().to_string() != expected_question_key {
        return Ok(None);
    }
    // Compare the same request view used to build the delegate packet. The
    // live transcript also contains older Android screens from this question.
    let mut current_question: Vec<_> = session.history[question_index..]
        .iter()
        .filter(|message| visible(message))
        .cloned()
        .collect();
    llm_runtime::project_android_observations(&mut current_question);
    let prepared_question = prepare_for_delegate(&current_question)?;
    let current_fingerprints = prepared_question
        .media
        .iter()
        .map(|media| media.fingerprint.clone())
        .collect::<Vec<_>>();
    if current_fingerprints != expected_fingerprints {
        return Ok(None);
    }

    let message = ConversationMessage::user_media_analysis(MessageId::new(), analysis);
    session.history.push(message.clone());
    Ok(Some(message))
}

fn ensure_not_cancelled(
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<(), OrchestratorError> {
    if cancel.is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
        Err(OrchestratorError::VisionDelegationCancelled)
    } else {
        Ok(())
    }
}

async fn discard_analysis_message(orch: &ConversationOrchestrator, message: &ConversationMessage) {
    let id = message.id().to_string();
    let mut session = orch.session.lock().await;
    session.history.retain(|entry| entry.id().to_string() != id);
}

fn prepare_for_main(
    messages: &[ConversationMessage],
    documents_supported: bool,
) -> Result<PreparedDelegation, OrchestratorError> {
    prepare_media_for_nonvision(messages, documents_supported).map_err(as_media_error)
}

// A refresh after delegation and a later retry both start from raw history.
fn rewrite_for_main(
    mut history: Vec<ConversationMessage>,
    documents_supported: bool,
) -> Result<Vec<ConversationMessage>, OrchestratorError> {
    llm_runtime::project_android_observations(&mut history);
    Ok(prepare_for_main(&history, documents_supported)?.rewritten_messages)
}

fn prepare_for_delegate(
    messages: &[ConversationMessage],
) -> Result<PreparedDelegation, OrchestratorError> {
    prepare_media_for_nonvision(messages, true).map_err(as_media_error)
}

fn covered_delegate_fingerprints(
    history: &[ConversationMessage],
    question_key: &str,
    delegate_model: &str,
) -> HashSet<String> {
    history
        .iter()
        .flat_map(|message| match message {
            ConversationMessage::User { content, .. } => content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::MediaAnalysis { analysis } => Some(analysis),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            ConversationMessage::Assistant { .. } | ConversationMessage::System { .. } => {
                Vec::new()
            }
        })
        .filter(|analysis| {
            analysis.question_key == question_key
                && analysis.model == delegate_model
                && analysis.prompt_version == PROMPT_VERSION
        })
        .flat_map(|analysis| analysis.media_fingerprints.iter().cloned())
        .collect()
}

fn last_real_user_index(history: &[ConversationMessage]) -> Option<usize> {
    history
        .iter()
        .rposition(|message| real_user_content(message).is_some())
}

fn real_user_content(message: &ConversationMessage) -> Option<&[ContentBlock]> {
    match message {
        ConversationMessage::User {
            content,
            is_meta: false,
            ..
        } if !content.iter().any(|block| match block {
            ContentBlock::ToolResult { .. } => true,
            // Native receipts are machine-owned User rows too. They must
            // not split the human question from its screenshot results.
            ContentBlock::ProviderContent { value, .. } => value
                .string_at("/type")
                .is_some_and(|kind| kind.starts_with("lingxi_computer_")),
            _ => false,
        }) =>
        {
            Some(content)
        }
        _ => None,
    }
}

fn latest_real_user_text(history: &[ConversationMessage]) -> String {
    history
        .iter()
        .rev()
        .find_map(real_user_content)
        .map(join_text_blocks)
        .unwrap_or_default()
}

fn prior_text_context(
    history: &[ConversationMessage],
    question_index: usize,
) -> Vec<(MessageRole, String)> {
    let mut out = Vec::new();
    for message in history[..question_index].iter().rev() {
        if let Some(content) = real_user_content(message) {
            let text = join_text_blocks(content);
            if !text.is_empty() {
                out.push((MessageRole::User, text));
            }
        } else if let ConversationMessage::Assistant { content, .. } = message {
            let text = join_text_blocks(content);
            if !text.is_empty() {
                out.push((MessageRole::Assistant, text));
            }
        }
        if out.len() == 2 {
            break;
        }
    }
    out.reverse();
    out
}

fn join_text_blocks(content: &[ContentBlock]) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text, .. } | ContentBlock::TextJsUtf16 { text, .. } => {
                Some(text.as_str())
            }
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn as_media_error(error: impl std::fmt::Display) -> OrchestratorError {
    OrchestratorError::ApiCall(LlmError::MediaDelegationUnavailable {
        message: error.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use sidequery::VisionDelegationResult;

    use crate::test_support::{
        mock_message_response, noop_hook_executor, MockApiClient, MockOutputStream,
        NoOpPermissionGate, StaticMemoryProvider,
    };
    use tool_api::registry::ToolRegistry;

    struct VisionAwareMockApiClient {
        inner: MockApiClient,
        route: llm_runtime::MediaRoute,
        result: std::sync::Mutex<Option<VisionDelegationResult>>,
        packets: std::sync::Mutex<Vec<VisionPacket>>,
        block_delegation: bool,
    }

    impl VisionAwareMockApiClient {
        fn new(
            responses: Vec<llm_runtime::HistoryResponse>,
            route: llm_runtime::MediaRoute,
            result: VisionDelegationResult,
        ) -> Self {
            Self {
                inner: MockApiClient::new(responses),
                route,
                result: std::sync::Mutex::new(Some(result)),
                packets: std::sync::Mutex::new(Vec::new()),
                block_delegation: false,
            }
        }

        fn blocking(route: llm_runtime::MediaRoute) -> Self {
            Self {
                inner: MockApiClient::new(vec![]),
                route,
                result: std::sync::Mutex::new(None),
                packets: std::sync::Mutex::new(Vec::new()),
                block_delegation: true,
            }
        }

        async fn captured_msgs(&self) -> Vec<Vec<ConversationMessage>> {
            self.inner.captured_msgs().await
        }

        fn captured_packets(&self) -> Vec<VisionPacket> {
            self.packets.lock().unwrap().clone()
        }
    }

    #[test]
    fn post_response_cancellation_guard_rejects_commit() {
        let cancel = tokio_util::sync::CancellationToken::new();
        cancel.cancel();
        assert!(matches!(
            ensure_not_cancelled(Some(&cancel)),
            Err(OrchestratorError::VisionDelegationCancelled)
        ));
    }

    #[async_trait]
    impl crate::conversation::OrchestratorApiClient for VisionAwareMockApiClient {
        async fn messages_create(
            &self,
            request: crate::OrchestratorApiRequest,
        ) -> Result<llm_runtime::HistoryResponse, LlmError> {
            self.inner.messages_create(request).await
        }

        fn resolve_media_route(
            &self,
            _model: &str,
            _profile: Option<&str>,
        ) -> Result<llm_runtime::MediaRoute, LlmError> {
            Ok(self.route.clone())
        }

        async fn analyze_vision_delegation(
            &self,
            packet: VisionPacket,
        ) -> Result<VisionDelegationResult, LlmError> {
            self.packets.lock().unwrap().push(packet);
            if self.block_delegation {
                return std::future::pending().await;
            }
            self.result
                .lock()
                .unwrap()
                .take()
                .ok_or_else(|| LlmError::Transport {
                    message: "vision delegation script exhausted".to_string(),
                })
        }
    }

    fn media_route() -> llm_runtime::MediaRoute {
        llm_runtime::MediaRoute {
            main: llm_runtime::ResolvedRoute {
                provider_id: llm_runtime::ProviderId::OpenAICompatible {
                    name: "test".to_string(),
                },
                profile_name: "test".to_string(),
                request_model: "text-only".to_string(),
                display_model: "text-only".to_string(),
                pricing_model: llm_runtime::PricingModelRef {
                    pricing_provider_id: llm_runtime::ProviderId::OpenAICompatible {
                        name: "test".to_string(),
                    },
                    billing_model: "text-only".to_string(),
                    request_model: "text-only".to_string(),
                    display_model: "text-only".to_string(),
                },
                capabilities: llm_runtime::Capabilities {
                    streaming: true,
                    tools: true,
                    vision: false,
                    documents: false,
                    reasoning: false,
                    structured_output: false,
                },
                connection_chain: Vec::new(),
                failover: Default::default(),
            },
            vision_delegate: Some(llm_runtime::ResolvedRoute {
                provider_id: llm_runtime::ProviderId::OpenAICompatible {
                    name: "test".to_string(),
                },
                profile_name: "test".to_string(),
                request_model: "vision".to_string(),
                display_model: "vision".to_string(),
                pricing_model: llm_runtime::PricingModelRef {
                    pricing_provider_id: llm_runtime::ProviderId::OpenAICompatible {
                        name: "test".to_string(),
                    },
                    billing_model: "vision".to_string(),
                    request_model: "vision".to_string(),
                    display_model: "vision".to_string(),
                },
                capabilities: llm_runtime::Capabilities {
                    streaming: true,
                    tools: false,
                    vision: true,
                    documents: false,
                    reasoning: false,
                    structured_output: false,
                },
                connection_chain: Vec::new(),
                failover: Default::default(),
            }),
        }
    }

    #[test]
    fn prior_question_analysis_does_not_cover_repeated_current_media() {
        let history = vec![ConversationMessage::user_media_analysis(
            MessageId::new(),
            MediaAnalysis {
                question_key: "old-question".to_string(),
                media_fingerprints: vec!["same-image".to_string()],
                model: "vision".to_string(),
                prompt_version: PROMPT_VERSION,
                created_at: std::time::SystemTime::UNIX_EPOCH,
                task_findings: vec![],
                media: vec![],
                cross_media_findings: vec![],
                truncated: false,
            },
        )];

        assert!(covered_delegate_fingerprints(&history, "new-question", "vision").is_empty());
        assert!(
            covered_delegate_fingerprints(&history, "old-question", "vision")
                .contains("same-image")
        );
    }

    #[tokio::test]
    async fn cancellation_discards_delegate_result_and_clears_progress() {
        let user_message = ConversationMessage::user_with_images(
            MessageId::new(),
            "look".to_string(),
            vec![lingxi_core::types::ImageSource::Url {
                url: "https://example.com/cancel.png".to_string(),
            }],
        );
        let api = Arc::new(VisionAwareMockApiClient::blocking(media_route()));
        let output = Arc::new(MockOutputStream::new());
        let orch = ConversationOrchestrator::new(
            crate::OrchestratorConfig::default(),
            api,
            Arc::new(ToolRegistry::new()),
            noop_hook_executor(),
            Arc::new(NoOpPermissionGate),
            output.clone(),
            Arc::new(StaticMemoryProvider::empty()),
            std::env::temp_dir(),
        );
        {
            let mut session = orch.session.lock().await;
            session.history.push(user_message.clone());
        }
        let cancel = tokio_util::sync::CancellationToken::new();
        cancel.cancel();
        let result = VisionModelCallPreparer::new()
            .prepare(
                &orch,
                ModelCallPath::Streaming,
                None,
                Some(&cancel),
                PreparedModelCall {
                    history_snapshot: vec![user_message],
                    model: "text-only".to_string(),
                    model_profile: Some("test".to_string()),
                    outgoing_history_rewriter: None,
                },
            )
            .await;
        let error = match result {
            Err(error) => error,
            Ok(_) => panic!("cancel must stop the delegate"),
        };
        assert!(matches!(
            error,
            OrchestratorError::VisionDelegationCancelled
        ));
        let session = orch.session.lock().await;
        assert_eq!(session.history.len(), 1);
        drop(session);
    }

    #[tokio::test]
    async fn image_tool_result_followed_by_text_result_keeps_the_human_question() {
        let question = ConversationMessage::user(MessageId::new(), "Read the serial number".into());
        let question_key = question.id().to_string();
        let mut image_result = ConversationMessage::user_with_images(
            MessageId::new(),
            String::new(),
            vec![lingxi_core::types::ImageSource::Url {
                url: "https://example.com/tool-image.png".into(),
            }],
        );
        let ConversationMessage::User { content, .. } = &mut image_result else {
            unreachable!()
        };
        content.insert(
            0,
            serde_json::from_str(
                r#"{"type":"tool_result","tool_use_id":"image-tool","content":"image captured"}"#,
            )
            .unwrap(),
        );
        let mut text_result = ConversationMessage::user(MessageId::new(), String::new());
        let ConversationMessage::User { content, .. } = &mut text_result else {
            unreachable!()
        };
        *content = vec![
            serde_json::from_str(
                r#"{"type":"tool_result","tool_use_id":"text-tool","content":"file read"}"#,
            )
            .unwrap(),
            ContentBlock::Text {
                text: "tool sibling text is not a new human question".into(),
                citations: None,
            },
        ];
        let mut receipt = ConversationMessage::user(MessageId::new(), String::new());
        let ConversationMessage::User { content, .. } = &mut receipt else {
            unreachable!()
        };
        *content = vec![ContentBlock::ProviderContent {
            protocol: "openai_responses".into(),
            value: lingxi_core::types::utf16_json::Utf16JsonProjection::parse(
                r#"{"type":"lingxi_computer_receipt","call_id":"image-tool"}"#,
            )
            .unwrap(),
        }];
        let history = vec![question.clone(), image_result, text_result.clone(), receipt];
        let fingerprints = sidequery::collect_media_fingerprints(&history).unwrap();
        assert_eq!(fingerprints.len(), 1);
        let api = Arc::new(VisionAwareMockApiClient::new(
            vec![],
            media_route(),
            VisionDelegationResult {
                analysis: MediaAnalysis {
                    question_key: question_key.clone(),
                    media_fingerprints: fingerprints.clone(),
                    model: "vision".into(),
                    prompt_version: PROMPT_VERSION,
                    created_at: std::time::SystemTime::UNIX_EPOCH,
                    task_findings: vec!["Serial 1234".into()],
                    media: vec![],
                    cross_media_findings: vec![],
                    truncated: false,
                },
                usage: cost::Usage::default(),
                elapsed: std::time::Duration::ZERO,
                retry_count: 0,
                api_calls: 1,
            },
        ));
        let orch = ConversationOrchestrator::new(
            crate::OrchestratorConfig::default(),
            api.clone(),
            Arc::new(ToolRegistry::new()),
            noop_hook_executor(),
            Arc::new(NoOpPermissionGate),
            Arc::new(MockOutputStream::new()),
            Arc::new(StaticMemoryProvider::empty()),
            std::env::temp_dir(),
        );
        orch.session.lock().await.history = history.clone();
        let prepared = VisionModelCallPreparer::new()
            .prepare(
                &orch,
                ModelCallPath::Batched,
                None,
                None,
                PreparedModelCall {
                    history_snapshot: history,
                    model: "text-only".into(),
                    model_profile: Some("test".into()),
                    outgoing_history_rewriter: None,
                },
            )
            .await
            .unwrap();
        let packets = api.captured_packets();
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0].question_key, question_key);
        assert_eq!(packets[0].current_user_text, "Read the serial number");
        assert_eq!(
            sidequery::collect_media_fingerprints(&packets[0].media_messages).unwrap(),
            fingerprints
        );
        assert!(packets[0].prior_text_context.is_empty());
        let rendered = serde_json::to_string(&prepared.history_snapshot).unwrap();
        assert!(rendered.contains("Serial 1234"));
        assert!(!rendered.contains("\"type\":\"image\""));

        let next_question = ConversationMessage::user(MessageId::new(), "Next question".into());
        let later = vec![question, text_result, next_question];
        assert_eq!(last_real_user_index(&later), Some(2));
        assert_eq!(latest_real_user_text(&later), "Next question");
        assert_eq!(
            prior_text_context(&later, 2),
            vec![(MessageRole::User, "Read the serial number".into())]
        );
    }

    #[tokio::test]
    async fn sequential_android_screens_delegate_only_the_new_image_and_survive_retry() {
        use lingxi_core::types::{utf16_json::Utf16JsonProjection, ToolUseId};

        let screenshot = |id: &str, data: &str| {
            let call = ConversationMessage::Assistant {
                id: MessageId::new(),
                content: vec![ContentBlock::ToolUse {
                    id: ToolUseId::from(id),
                    provider_id: Some(format!("call_{id}")),
                    name: "android_use".into(),
                    input: Utf16JsonProjection::parse(r#"{"action":"screenshot"}"#).unwrap(),
                }],
                stop_reason: None,
                resumable: None,
                per_turn_effort: None,
            };
            let mut result = ConversationMessage::user(MessageId::new(), String::new());
            let ConversationMessage::User { content, .. } = &mut result else {
                unreachable!()
            };
            let image = serde_json::json!([{
                "type": "image",
                "source": {"type": "base64", "media_type": "image/png", "data": data}
            }]);
            *content = vec![ContentBlock::ToolResult {
                tool_use_id: ToolUseId::from(id),
                provider_tool_use_id: Some(format!("call_{id}")),
                content: "screen".into(),
                content_blocks: Some(Utf16JsonProjection::from_serde_value(&image).unwrap()),
                is_error: Some(false),
            }];
            [call, result]
        };
        let question = ConversationMessage::user(MessageId::new(), "Compare screens".into());
        let question_key = question.id().to_string();
        let script = |rows: &[ConversationMessage]| VisionDelegationResult {
            analysis: MediaAnalysis {
                question_key: question_key.clone(),
                media_fingerprints: sidequery::collect_media_fingerprints(rows).unwrap(),
                model: "vision".into(),
                prompt_version: PROMPT_VERSION,
                created_at: std::time::SystemTime::UNIX_EPOCH,
                task_findings: vec![],
                media: vec![],
                cross_media_findings: vec![],
                truncated: false,
            },
            usage: cost::Usage::default(),
            elapsed: std::time::Duration::ZERO,
            retry_count: 0,
            api_calls: 1,
        };
        let first = screenshot("a", "YQ==");
        let second = screenshot("b", "Yg==");
        let api = Arc::new(VisionAwareMockApiClient::new(
            vec![],
            media_route(),
            script(&first),
        ));
        let orch = ConversationOrchestrator::new(
            crate::OrchestratorConfig::default(),
            api.clone(),
            Arc::new(ToolRegistry::new()),
            noop_hook_executor(),
            Arc::new(NoOpPermissionGate),
            Arc::new(MockOutputStream::new()),
            Arc::new(StaticMemoryProvider::empty()),
            std::env::temp_dir(),
        );
        orch.session.lock().await.history.push(question);
        for (index, rows) in [first, second].into_iter().enumerate() {
            if index == 1 {
                *api.result.lock().unwrap() = Some(script(&rows));
            }
            let expected = sidequery::collect_media_fingerprints(&rows).unwrap();
            let history_snapshot = {
                let mut session = orch.session.lock().await;
                session.history.extend(rows);
                if index == 1 {
                    let excluded = ConversationMessage::user(
                        MessageId::new(),
                        "transcript-only completion".into(),
                    );
                    session
                        .model_context_excluded_messages
                        .insert(excluded.id());
                    session.history.push(excluded);
                }
                session.model_context_history()
            };
            let prepared = VisionModelCallPreparer::new()
                .prepare(
                    &orch,
                    ModelCallPath::Streaming,
                    None,
                    None,
                    PreparedModelCall {
                        history_snapshot,
                        model: "text-only".into(),
                        model_profile: Some("test".into()),
                        outgoing_history_rewriter: None,
                    },
                )
                .await
                .unwrap();
            let packets = api.captured_packets();
            assert_eq!(packets.len(), index + 1);
            assert_eq!(packets[index].question_key, question_key);
            assert_eq!(
                sidequery::collect_media_fingerprints(&packets[index].media_messages).unwrap(),
                expected
            );
            let raw = orch.session.lock().await.history.clone();
            assert_eq!(
                sidequery::collect_media_fingerprints(&raw).unwrap().len(),
                index + 1
            );
            let retry = prepared
                .outgoing_history_rewriter
                .unwrap()
                .rewrite(&orch, raw)
                .await
                .unwrap();
            assert_eq!(retry, prepared.history_snapshot);
            let rendered = serde_json::to_string(&retry).unwrap();
            assert_eq!(rendered.matches("see media analysis").count(), 1);
            assert!(!rendered.contains("\"type\":\"image\""));
            assert!(!rendered.contains("transcript-only completion"));
        }
    }

    #[tokio::test]
    async fn delegate_packet_keeps_source_preserving_question_and_prior_context() {
        let mut question_units: Vec<u16> = "Read the serial number on the red box"
            .encode_utf16()
            .collect();
        question_units.push(0xd800);
        let question = String::from_utf16_lossy(&question_units);
        let mut prior_units: Vec<u16> = "Earlier context".encode_utf16().collect();
        prior_units.push(0xdfff);
        let prior = String::from_utf16_lossy(&prior_units);
        let mut previous = ConversationMessage::user(MessageId::new(), prior.clone());
        let ConversationMessage::User { content, .. } = &mut previous else {
            unreachable!()
        };
        *content = vec![ContentBlock::TextJsUtf16 {
            text: prior.clone(),
            utf16_code_units: prior_units,
            citations: None,
        }];
        let mut current = ConversationMessage::user_with_images(
            MessageId::new(),
            question.clone(),
            vec![lingxi_core::types::ImageSource::Url {
                url: "https://example.com/serial.png".into(),
            }],
        );
        let ConversationMessage::User { content, .. } = &mut current else {
            unreachable!()
        };
        content[0] = ContentBlock::TextJsUtf16 {
            text: question.clone(),
            utf16_code_units: question_units.clone(),
            citations: None,
        };
        let fingerprint = sidequery::collect_media_fingerprints(&[current.clone()])
            .unwrap()
            .remove(0);
        let api = Arc::new(VisionAwareMockApiClient::new(
            vec![],
            media_route(),
            VisionDelegationResult {
                analysis: MediaAnalysis {
                    question_key: current.id().to_string(),
                    media_fingerprints: vec![fingerprint],
                    model: "vision".into(),
                    prompt_version: PROMPT_VERSION,
                    created_at: std::time::SystemTime::UNIX_EPOCH,
                    task_findings: vec!["serial number".into()],
                    media: vec![],
                    cross_media_findings: vec![],
                    truncated: false,
                },
                usage: cost::Usage::default(),
                elapsed: std::time::Duration::ZERO,
                retry_count: 0,
                api_calls: 0,
            },
        ));
        let orch = ConversationOrchestrator::new(
            crate::OrchestratorConfig::default(),
            api.clone(),
            Arc::new(ToolRegistry::new()),
            noop_hook_executor(),
            Arc::new(NoOpPermissionGate),
            Arc::new(MockOutputStream::new()),
            Arc::new(StaticMemoryProvider::empty()),
            std::env::temp_dir(),
        );
        let history = vec![previous, current];
        orch.session.lock().await.history = history.clone();
        let prepared = VisionModelCallPreparer::new()
            .prepare(
                &orch,
                ModelCallPath::Batched,
                None,
                None,
                PreparedModelCall {
                    history_snapshot: history,
                    model: "text-only".into(),
                    model_profile: Some("test".into()),
                    outgoing_history_rewriter: None,
                },
            )
            .await
            .unwrap();
        let packets = api.captured_packets();
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0].current_user_text, question);
        assert_eq!(
            packets[0].prior_text_context,
            vec![(MessageRole::User, prior)]
        );
        assert!(prepared.history_snapshot.iter().any(|message| matches!(
            message, ConversationMessage::User { content, .. }
                if content.iter().any(|block| matches!(block, ContentBlock::TextJsUtf16 { utf16_code_units, .. } if *utf16_code_units == question_units))
        )));
    }

    #[tokio::test]
    async fn preparer_rewrites_outgoing_image_and_persists_media_analysis() {
        let user_message = ConversationMessage::user_with_images(
            MessageId::new(),
            "look".to_string(),
            vec![lingxi_core::types::ImageSource::Url {
                url: "https://example.com/a.png".to_string(),
            }],
        );
        let question_key = user_message.id().to_string();
        let fingerprint =
            sidequery::collect_media_fingerprints(&[ConversationMessage::user_with_images(
                MessageId::new(),
                String::new(),
                vec![lingxi_core::types::ImageSource::Url {
                    url: "https://example.com/a.png".to_string(),
                }],
            )])
            .expect("fingerprint")
            .remove(0);
        let api = Arc::new(VisionAwareMockApiClient::new(
            vec![mock_message_response(
                vec![llm_runtime::ContentBlock::Text {
                    text: "ok".to_string(),
                    cache_control: None,
                    citations: None,
                }],
                Some("end_turn"),
            )],
            media_route(),
            VisionDelegationResult {
                analysis: MediaAnalysis {
                    question_key,
                    media_fingerprints: vec![fingerprint],
                    model: "vision".to_string(),
                    prompt_version: PROMPT_VERSION,
                    created_at: std::time::SystemTime::UNIX_EPOCH,
                    task_findings: vec!["found".to_string()],
                    media: vec![],
                    cross_media_findings: vec![],
                    truncated: false,
                },
                usage: cost::Usage::default(),
                elapsed: std::time::Duration::from_millis(1),
                retry_count: 0,
                api_calls: 1,
            },
        ));
        let output = Arc::new(MockOutputStream::new());
        let orch = ConversationOrchestrator::new(
            crate::OrchestratorConfig::default(),
            api.clone(),
            Arc::new(ToolRegistry::new()),
            noop_hook_executor(),
            Arc::new(NoOpPermissionGate),
            output.clone(),
            Arc::new(StaticMemoryProvider::empty()),
            std::env::temp_dir(),
        )
        .with_model_call_preparer(Arc::new(VisionModelCallPreparer::new()));
        {
            let mut session = orch.session.lock().await;
            session.history.push(user_message);
        }

        let _ = crate::turn_loop::execute_one_turn_with_recovery_tracked(
            &orch,
            None,
            &mut crate::turn_loop::RecoveryState::default(),
            None,
            0,
        )
        .await
        .expect("turn succeeds");

        let calls = api.captured_msgs().await;
        assert_eq!(calls.len(), 1);
        let rendered = serde_json::to_string(&calls[0]).expect("serialize request");
        assert!(rendered.contains("see media analysis"));
        assert!(!rendered.contains("\"type\":\"image\""));
        assert_eq!(api.captured_packets().len(), 1);
        assert!(!output.snapshot().await.is_empty());
    }
}
