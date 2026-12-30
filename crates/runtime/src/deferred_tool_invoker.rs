use lingxi_core::types::utf16_json::Utf16JsonProjection;
use std::sync::Arc;

/// Task handlers are registered before the tool registry can be built.
/// Bind their invoker once the registry exists, before any task can run.
pub(crate) struct DeferredToolInvoker {
    inner: std::sync::OnceLock<Arc<dyn lingxi_core::host::tool_invoker::ToolInvoker>>,
}

impl DeferredToolInvoker {
    pub(crate) fn new() -> Self {
        Self {
            inner: std::sync::OnceLock::new(),
        }
    }

    /// Fill the cell with the real invoker. A second call is a no-op (the
    /// first binding wins), matching the build-once semantics.
    pub(crate) fn set(&self, invoker: Arc<dyn lingxi_core::host::tool_invoker::ToolInvoker>) {
        let _ = self.inner.set(invoker);
    }
}

#[async_trait::async_trait]
impl lingxi_core::host::tool_invoker::ToolInvoker for DeferredToolInvoker {
    fn fork_for_memory(
        &self,
        inherit_reads: bool,
    ) -> Option<Arc<dyn lingxi_core::host::tool_invoker::ToolInvoker>> {
        self.inner
            .get()
            .and_then(|invoker| invoker.fork_for_memory(inherit_reads))
    }

    fn trusted_session_profile(
        &self,
    ) -> Option<lingxi_core::host::session_context::SessionModeSnapshot> {
        self.inner
            .get()
            .and_then(|invoker| invoker.trusted_session_profile())
    }

    fn durable_origin_state(
        &self,
    ) -> Option<lingxi_core::host::tool_invoker::ToolInvocationContextState> {
        self.inner
            .get()
            .and_then(|invoker| invoker.durable_origin_state())
    }

    async fn cleanup_computer_inputs(
        &self,
        agent_id: lingxi_core::types::AgentId,
        origin_session_id: Option<lingxi_core::types::SessionId>,
    ) -> Result<(), lingxi_core::host::tool_invoker::ToolInvokerError> {
        match self.inner.get() {
            Some(inner) => {
                inner
                    .cleanup_computer_inputs(agent_id, origin_session_id)
                    .await
            }
            None => Ok(()),
        }
    }

    fn tool_is_concurrency_safe(&self, name: &str, input: &Utf16JsonProjection) -> Option<bool> {
        self.inner
            .get()
            .and_then(|invoker| invoker.tool_is_concurrency_safe(name, input))
    }

    fn permission_mode(&self) -> Option<String> {
        self.inner
            .get()
            .and_then(|invoker| invoker.permission_mode())
    }

    async fn invoke_supplied_detailed(
        &self,
        name: &str,
        input: Utf16JsonProjection,
        ctx: lingxi_core::host::tool_invoker::SubagentInvocationContext,
        supplied: Arc<dyn std::any::Any + Send + Sync>,
    ) -> Result<
        lingxi_core::host::tool_invoker::ToolInvocationResult,
        lingxi_core::host::tool_invoker::ToolInvokerError,
    > {
        match self.inner.get() {
            Some(invoker) => {
                invoker
                    .invoke_supplied_detailed(name, input, ctx, supplied)
                    .await
            }
            None => Err(lingxi_core::host::tool_invoker::ToolInvokerError::Internal(
                "DeferredToolInvoker: tool dispatch attempted before build() bound the registry"
                    .into(),
            )),
        }
    }

    async fn invoke_detailed(
        &self,
        name: &str,
        input: Utf16JsonProjection,
        ctx: lingxi_core::host::tool_invoker::SubagentInvocationContext,
    ) -> Result<
        lingxi_core::host::tool_invoker::ToolInvocationResult,
        lingxi_core::host::tool_invoker::ToolInvokerError,
    > {
        match self.inner.get() {
            Some(invoker) => invoker.invoke_detailed(name, input, ctx).await,
            None => Err(lingxi_core::host::tool_invoker::ToolInvokerError::Internal(
                "DeferredToolInvoker: tool dispatch attempted before build() bound the registry"
                    .into(),
            )),
        }
    }

    async fn invoke(
        &self,
        name: &str,
        input: Utf16JsonProjection,
        ctx: lingxi_core::host::tool_invoker::SubagentInvocationContext,
    ) -> Result<Utf16JsonProjection, lingxi_core::host::tool_invoker::ToolInvokerError> {
        match self.inner.get() {
            Some(invoker) => invoker.invoke(name, input, ctx).await,
            None => Err(lingxi_core::host::tool_invoker::ToolInvokerError::Internal(
                "DeferredToolInvoker: tool dispatch attempted before build() bound the registry"
                    .into(),
            )),
        }
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod deferred_invoker_tests {
    use std::sync::Arc;

    use lingxi_core::host::tool_invoker::{
        SubagentInvocationContext, ToolInvoker, ToolInvokerError,
    };

    macro_rules! source_json {
        ($($tokens:tt)*) => {
            lingxi_core::types::utf16_json::Utf16JsonProjection::from_serde_value(
                &serde_json::json!($($tokens)*)
            )
            .expect("test JSON value is valid source JSON")
        };
    }

    struct RecordingInvoker;

    #[async_trait::async_trait]
    impl ToolInvoker for RecordingInvoker {
        fn permission_mode(&self) -> Option<String> {
            Some("plan".into())
        }

        async fn invoke_supplied_detailed(
            &self,
            name: &str,
            input: lingxi_core::types::utf16_json::Utf16JsonProjection,
            ctx: SubagentInvocationContext,
            supplied: Arc<dyn std::any::Any + Send + Sync>,
        ) -> Result<lingxi_core::host::tool_invoker::ToolInvocationResult, ToolInvokerError>
        {
            assert_eq!(
                supplied.downcast_ref::<String>().map(String::as_str),
                Some("private child tool")
            );
            let mut result = self.invoke_detailed(name, input, ctx).await?;
            result.turn_end = Some(lingxi_core::host::tool_invoker::ToolResultTurnEnd {
                source: lingxi_core::host::tool_invoker::ToolResultTurnEndSource::Tool,
            });
            Ok(result)
        }

        async fn invoke_detailed(
            &self,
            _name: &str,
            _input: lingxi_core::types::utf16_json::Utf16JsonProjection,
            _ctx: SubagentInvocationContext,
        ) -> Result<lingxi_core::host::tool_invoker::ToolInvocationResult, ToolInvokerError>
        {
            Ok(lingxi_core::host::tool_invoker::ToolInvocationResult {
                is_error: true,
                data: source_json!({"error": "contract validation failed"}),
                model_content: Some("contract validation failed".into()),
                turn_end: None,
                new_messages: Vec::new(),
                context_modifier: None,
                mcp_meta: None,
                context: source_json!([]),
                tool_discovery: None,
                context_state: None,
            })
        }

        async fn invoke(
            &self,
            _name: &str,
            _input: lingxi_core::types::utf16_json::Utf16JsonProjection,
            _ctx: SubagentInvocationContext,
        ) -> Result<lingxi_core::types::utf16_json::Utf16JsonProjection, ToolInvokerError> {
            Ok(lingxi_core::types::utf16_json::Utf16JsonProjection::parse("{}").unwrap())
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    #[tokio::test]
    async fn deferred_invoker_preserves_error_content() {
        let deferred = super::DeferredToolInvoker::new();
        deferred.set(Arc::new(RecordingInvoker));
        let result = deferred
            .invoke_detailed(
                "Read",
                lingxi_core::types::utf16_json::Utf16JsonProjection::parse("{}").unwrap(),
                bare_ctx(),
            )
            .await
            .unwrap();
        assert!(result.is_error);
        assert!(result
            .data
            .semantically_eq(&source_json!({"error": "contract validation failed"})));
        assert_eq!(
            result
                .model_content
                .as_ref()
                .and_then(|content| content.string_at("")),
            Some("contract validation failed")
        );
    }

    #[tokio::test]
    async fn deferred_invoker_preserves_private_child_tool_and_live_mode() {
        let deferred = super::DeferredToolInvoker::new();
        deferred.set(Arc::new(RecordingInvoker));
        assert_eq!(deferred.permission_mode().as_deref(), Some("plan"));
        let result = deferred
            .invoke_supplied_detailed(
                "SubagentHandback",
                source_json!({}),
                bare_ctx(),
                Arc::new("private child tool".to_string()),
            )
            .await
            .unwrap();
        assert_eq!(
            result.turn_end.unwrap().source,
            lingxi_core::host::tool_invoker::ToolResultTurnEndSource::Tool
        );
    }

    fn bare_ctx() -> SubagentInvocationContext {
        SubagentInvocationContext {
            session_interactive: None,
            prompt_policy: None,
            available_tool_names: None,
            cancellation_token: lingxi_core::host::CancellationToken::new(),
            permission_pause_observer: None,
            parent_agent_id: None,
            native_query_depth: None,
            origin_session_id: None,
            instruction_context: None,
            fork_context: None,
            tool_execution_policy: lingxi_core::host::tool_invoker::ToolExecutionPolicy::Ordinary,
            agent_name: None,
            team_name: None,
            is_async: false,
            is_non_interactive_session: false,
            can_show_permission_prompts: false,
            cwd: None,
            tool_use_id: None,
            assistant_message_id: None,
            depth: 0,
            observer: None,
            parent_model: None,
            parent_model_profile: None,
            agent_spawn_provenance: Default::default(),
            tool_context_state: None,
            assistant_message: None,
            same_turn_tool_uses: Vec::new(),
            current_history: Vec::new(),
            mode_override: None,
            request_source: None,
            frozen_command_denies: Vec::new(),
            tool_hooks: None,
        }
    }
}
