//! Orchestrator-side [`TaskNotificationProvider`] backed by the live
//! [`TaskRegistryHandle`].
//!
//! T35: the orchestrator folds a `<task-notification>` reminder into each turn
//! (see [`ConversationOrchestrator::task_notification_reminder_messages`]) by
//! draining the registry's terminal-not-notified tasks. The orchestrator names
//! the registry only through the narrow `lingxi_core::host::task_registry::TaskRegistryHandle`
//! seam (it has no dependency on the `tasks` crate), so this adapter closes the
//! seam from the orchestrator side: it owns an `Arc<dyn TaskRegistryHandle>` —
//! the SAME registry handle the composition root hands the tool context — and
//! forwards [`TaskNotificationProvider::take_pending_task_notifications`] to the
//! registry's `take_pending_task_notifications` (which snapshots + marks-notified
//! + evicts, so each completion surfaces exactly once).
//!
//! Best-effort: a registry error degrades to "nothing to surface" (empty) so a
//! transient registry failure never breaks the turn — matching the fold's
//! `None`-on-empty contract.
//!
//! Wiring: the composition root (`engine-desktop`) builds this over the SAME
//! `Arc` it registers as the `task_registry`, then injects it via
//! [`ConversationOrchestrator::with_task_notifications`].
//!
//! [`ConversationOrchestrator::task_notification_reminder_messages`]:
//!     crate::ConversationOrchestrator
//! [`ConversationOrchestrator::with_task_notifications`]:
//!     crate::ConversationOrchestrator

use std::sync::Arc;

use async_trait::async_trait;
use lingxi_core::host::task_delivery::TaskDeliveryPolicy;
use lingxi_core::host::task_registry::{TaskNotification, TaskRegistryHandle};

use crate::prompt::task_notification::TaskNotificationProvider;

/// Host facts consumed by Native's `m1()` gate. The feature value is resolved
/// at each notification drain so a snapshot reflects the current producer gate.
#[derive(Debug, Clone, Copy, Default)]
pub struct TaskDeliveryHostFacts {
    /// Native `Td()` Windows/WSL exclusion.
    pub windows_or_wsl: bool,
    /// Native `Oon()` strict-tool-result-pairing exclusion.
    pub strict_tool_result_pairing: bool,
    /// Native `ur()` bare/simple-mode exclusion.
    pub bare_mode: bool,
}

impl TaskDeliveryHostFacts {
    fn effective_policy(self) -> TaskDeliveryPolicy {
        TaskDeliveryPolicy {
            feature_enabled: telemetry::flag_bool("tengu_violin_rosin", false),
            windows_or_wsl: self.windows_or_wsl,
            strict_tool_result_pairing: self.strict_tool_result_pairing,
            bare_mode: self.bare_mode,
        }
    }
}

/// [`TaskNotificationProvider`] that drains the live registry each turn.
pub struct RegistryTaskNotifications {
    registry: Arc<dyn TaskRegistryHandle>,
    task_delivery_host_facts: TaskDeliveryHostFacts,
}

impl RegistryTaskNotifications {
    /// Wrap the registry handle the composition root shares with the tool
    /// context.
    #[must_use]
    pub fn new(
        registry: Arc<dyn TaskRegistryHandle>,
        task_delivery_host_facts: TaskDeliveryHostFacts,
    ) -> Self {
        Self {
            registry,
            task_delivery_host_facts,
        }
    }
}

#[async_trait]
impl TaskNotificationProvider for RegistryTaskNotifications {
    fn subscribe_task_lifecycle(
        &self,
    ) -> Option<
        tokio::sync::mpsc::UnboundedReceiver<lingxi_core::types::utf16_json::Utf16JsonProjection>,
    > {
        self.registry.subscribe_task_lifecycle()
    }

    fn update_shell_session_activity(&self, interactive: bool, busy: bool, user_interaction: bool) {
        self.registry
            .update_shell_session_activity(interactive, busy, user_interaction);
    }

    async fn take_pending_task_notifications(&self) -> Vec<TaskNotification> {
        // Best-effort: an error degrades to "nothing to surface" so a transient
        // registry failure never breaks the turn.
        self.registry
            .take_pending_task_notifications(self.task_delivery_host_facts.effective_policy())
            .await
            .unwrap_or_default()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use lingxi_core::host::task_registry::{
        TaskCreateInput, TaskListFilter, TaskOutputChunk, TaskRecord, TaskRegistryError,
        TaskUpdatePatch,
    };
    use std::sync::Mutex;

    /// A `TaskRegistryHandle` whose only meaningful method is the
    /// notification drain — every other method is unreachable in these tests.
    struct FakeRegistry(Mutex<Vec<TaskNotification>>, Mutex<Vec<(bool, bool, bool)>>);
    impl FakeRegistry {
        fn new(notes: Vec<TaskNotification>) -> Self {
            Self(Mutex::new(notes), Mutex::new(Vec::new()))
        }
        fn complete(&self) {
            self.0.lock().unwrap().push(TaskNotification {
                task_id: "done".into(),
                task_type: "local_bash".into(),
                status: "completed".into(),
                description: "background result".into(),
                ..Default::default()
            });
        }
    }

    #[async_trait]
    impl TaskRegistryHandle for FakeRegistry {
        fn update_shell_session_activity(&self, interactive: bool, busy: bool, human: bool) {
            self.1.lock().unwrap().push((interactive, busy, human));
        }
        async fn has_pending_task_notifications_for(
            &self,
            recipient: Option<lingxi_core::types::AgentId>,
        ) -> bool {
            recipient.is_none() && !self.0.lock().unwrap().is_empty()
        }

        async fn create(&self, _i: TaskCreateInput) -> Result<TaskRecord, TaskRegistryError> {
            unreachable!()
        }
        async fn get(&self, _id: &str) -> Result<Option<TaskRecord>, TaskRegistryError> {
            unreachable!()
        }
        async fn list(&self, _f: TaskListFilter) -> Result<Vec<TaskRecord>, TaskRegistryError> {
            unreachable!()
        }
        async fn update(
            &self,
            _id: &str,
            _p: TaskUpdatePatch,
        ) -> Result<TaskRecord, TaskRegistryError> {
            unreachable!()
        }
        async fn set_status(&self, _id: &str, _s: &str) -> Result<TaskRecord, TaskRegistryError> {
            unreachable!()
        }
        async fn kill(&self, _id: &str) -> Result<TaskRecord, TaskRegistryError> {
            unreachable!()
        }
        async fn output(
            &self,
            _id: &str,
            _o: Option<u64>,
        ) -> Result<TaskOutputChunk, TaskRegistryError> {
            unreachable!()
        }
        async fn take_pending_task_notifications(
            &self,
            _policy: TaskDeliveryPolicy,
        ) -> Result<Vec<TaskNotification>, TaskRegistryError> {
            // Drain once (consume-once), mirroring the real registry.
            Ok(std::mem::take(&mut *self.0.lock().unwrap()))
        }
    }

    #[tokio::test]
    async fn sdk_lifecycle_relay_emits_without_a_model_turn_and_stops_on_drop() {
        use crate::test_support::*;
        struct Provider(
            Mutex<
                Option<
                    tokio::sync::mpsc::UnboundedReceiver<
                        lingxi_core::types::utf16_json::Utf16JsonProjection,
                    >,
                >,
            >,
        );
        #[async_trait]
        impl TaskNotificationProvider for Provider {
            fn subscribe_task_lifecycle(
                &self,
            ) -> Option<
                tokio::sync::mpsc::UnboundedReceiver<
                    lingxi_core::types::utf16_json::Utf16JsonProjection,
                >,
            > {
                self.0.lock().unwrap().take()
            }
            async fn take_pending_task_notifications(&self) -> Vec<TaskNotification> {
                vec![]
            }
        }
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        let output = Arc::new(MockOutputStream::new());
        let orch = crate::ConversationOrchestrator::new_with_streaming(
            crate::OrchestratorConfig::default(),
            Arc::new(MockApiClient::new(vec![])),
            Arc::new(MockStreamingApiClient::with_turns(vec![])),
            Arc::new(tool_api::ToolRegistry::new()),
            noop_hook_executor(),
            Arc::new(NoOpPermissionGate),
            output.clone(),
            Arc::new(StaticMemoryProvider::empty()),
            std::env::temp_dir(),
        )
        .with_task_notifications(Arc::new(Provider(Mutex::new(Some(receiver)))));
        let event = lingxi_core::types::utf16_json::Utf16JsonProjection::parse(
            r#"{"type":"system","subtype":"task_started","task_id":"b12345678","prompt":"\ud800"}"#,
        )
        .unwrap();
        sender.send(event.clone()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while output.lifecycle_event_snapshot().await.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(output.lifecycle_event_snapshot().await, vec![event]);
        drop(orch);
        tokio::time::timeout(std::time::Duration::from_secs(2), sender.closed())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn forwards_drain_to_registry_then_empty() {
        let n = TaskNotification {
            task_id: "b1".into(),
            task_type: "local_bash".into(),
            status: "completed".into(),
            description: "x".into(),
            tool_use_id: None,
            output_path: None,
            exit_code: Some(0),
            error: None,
            result: None,
            usage: None,
            killed_by: None,
            worktree_path: None,
            worktree_branch: None,
            workflow_failures: Vec::new(),
            workflow_agent_count: None,
            workflow_total_tokens: None,
            workflow_total_tool_calls: None,
            workflow_duration_ms: None,
            ..Default::default()
        };
        let reg = Arc::new(FakeRegistry::new(vec![n.clone()]));
        let provider = RegistryTaskNotifications::new(reg, TaskDeliveryHostFacts::default());
        assert_eq!(provider.take_pending_task_notifications().await, vec![n]);
        // Consume-once: the registry drained, so the second call is empty.
        assert!(provider.take_pending_task_notifications().await.is_empty());
    }
    fn wake_orchestrator(
        registry: Arc<FakeRegistry>,
        print: bool,
    ) -> (
        Arc<crate::ConversationOrchestrator>,
        Arc<crate::test_support::MockStreamingApiClient>,
        Arc<crate::test_support::MockOutputStream>,
    ) {
        use crate::test_support::*;
        let output = Arc::new(MockOutputStream::new());
        let api = Arc::new(MockStreamingApiClient::with_turns(vec![vec![
            message_start("wake", "claude-opus-4-7"),
            content_block_start_text(0),
            text_delta(0, "received"),
            content_block_stop(0),
            message_delta_stop("end_turn"),
            message_stop(),
        ]]));
        let orch = crate::ConversationOrchestrator::new_with_streaming(
            crate::OrchestratorConfig {
                print,
                ..Default::default()
            },
            Arc::new(MockApiClient::new(vec![])),
            api.clone(),
            Arc::new(tool_api::ToolRegistry::new()),
            noop_hook_executor(),
            Arc::new(NoOpPermissionGate),
            output.clone(),
            Arc::new(StaticMemoryProvider::empty()),
            std::env::temp_dir(),
        )
        .with_task_notifications(Arc::new(RegistryTaskNotifications::new(
            registry,
            TaskDeliveryHostFacts::default(),
        )));
        (
            crate::ConversationOrchestrator::into_shared(orch),
            api,
            output,
        )
    }

    #[tokio::test]
    async fn native_358_idle_agent_notification_matches_resumed_wire() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../scripts/tests/fixtures/notification_358.json"
        ))
        .unwrap();
        let rows = session::jsonl::route_lines(include_str!(
            "../../../scripts/tests/fixtures/lifecycle_358.jsonl"
        ));
        let launch = rows
            .messages_in_order
            .iter()
            .filter_map(|row| row.tool_use_result_projection.as_ref())
            .find(|r| r.string_at("/status") == Some("async_launched"))
            .unwrap();
        let registry = Arc::new(FakeRegistry::new(vec![TaskNotification {
            task_id: launch.string_at("/agentId").unwrap().into(),
            task_type: "local_agent".into(),
            status: "completed".into(),
            description: "Probe".into(),
            tool_use_id: Some("toolu_probe_12".into()),
            result: Some("Report 🌿\nsecond line".into()),
            usage: Some(lingxi_core::host::task_registry::AgentRunUsage {
                subagent_tokens: 110,
                tool_uses: 0,
                duration_ms: fixture["duration_ms"].as_u64().unwrap(),
            }),
            ..Default::default()
        }]));
        let (orch, api, _) = wake_orchestrator(registry.clone(), true);
        orch.run_task_notification_rewake(
            registry.as_ref(),
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();
        let calls = api.captured_calls().await;
        let messages: Vec<_> = calls[0]
            .messages
            .iter()
            .map(|m| m.text_content())
            .filter(|s| s.contains("<task-id>"))
            .collect();
        assert_eq!(messages, [fixture["wire"].as_str().unwrap()]);
    }

    #[tokio::test]
    async fn idle_wake_delivers_preexisting_completion_without_a_human_prompt() {
        let registry = Arc::new(FakeRegistry::new(vec![]));
        registry.complete(); // No subscriber yet: startup must check existing state.
        let (orch, api, output) = wake_orchestrator(registry.clone(), false);
        orch.run_task_notification_rewake(
            registry.as_ref(),
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();
        // A rewake is a turn NOBODY submitted, so it has to say so: hosts that
        // track turn liveness (Desktop's bridge, mobile's turn listener) learn
        // about a turn only from its start, and drop every event — and every
        // permission request — belonging to one they were never told about.
        assert_eq!(
            output.turn_start_count().await,
            1,
            "the rewake must announce itself exactly once",
        );
        let calls = api.captured_calls().await;
        assert_eq!(calls.len(), 1);
        let content = calls[0]
            .messages
            .iter()
            .map(|m| m.text_content())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(content.contains(lingxi_core::host::task_notification::NON_USER_INPUT_HEADER));
        assert!(!content.contains(lingxi_core::host::task_notification::IN_HUMAN_TURN_HEADER));
        assert!(calls[0].messages.iter().all(|message| !matches!(
            message,
            lingxi_core::types::ConversationMessage::User { is_meta: false, .. }
        ) || !message.text_content().is_empty()));
        let native_context = orch.context_attachment_history(&calls[0].messages);
        assert_eq!(
            native_context
                .iter()
                .map(|attachment| attachment.string_at("/type"))
                .collect::<Vec<_>>(),
            vec![
                Some("queued_command"),
                Some("total_tokens_reminder"),
                Some("session_context"),
                Some("date"),
            ],
            "the task notification is a typed row before the later reminder fan-out"
        );
        let task_attachment = &native_context[0];
        assert_eq!(
            task_attachment.string_at("/commandMode"),
            Some("task-notification")
        );
        assert_eq!(task_attachment.string_at("/type"), Some("queued_command"));
        for absent_native_field in ["origin", "timestamp", "isMeta", "taskDelivery"] {
            assert!(
                !task_attachment.contains_property(absent_native_field),
                "task notification source did not provide {absent_native_field}"
            );
        }
        let task_message = calls[0]
            .messages
            .iter()
            .find(|message| message.text_content().contains("done"))
            .expect("the task notification has a model-facing history row");
        let source_uuid = task_attachment
            .string_at("/source_uuid")
            .expect("Native queued command source UUID");
        let delivery_id = task_attachment
            .string_at("/delivery_id")
            .expect("Native queued command delivery ID");
        let outer_uuid = task_message.id().as_uuid().to_string();
        assert!(uuid::Uuid::parse_str(source_uuid).is_ok());
        assert!(uuid::Uuid::parse_str(delivery_id).is_ok());
        assert_ne!(source_uuid, delivery_id);
        assert_ne!(source_uuid, outer_uuid.as_str());
        assert_ne!(delivery_id, outer_uuid.as_str());
        let expected = crate::prompt::task_notification::render_reminder_sources_in_turn(
            &[TaskNotification {
                task_id: "done".into(),
                task_type: "local_bash".into(),
                status: "completed".into(),
                description: "background result".into(),
                ..Default::default()
            }],
            false,
        )
        .pop()
        .expect("one task notification renders one body and wrapper");
        assert_eq!(
            task_attachment.string_units("/prompt"),
            expected.0.string_units("")
        );
        assert_eq!(
            task_message.text_content(),
            expected.1.string_at("").unwrap()
        );
        assert_eq!(
            native_context,
            vec![
                task_attachment.clone(),
                lingxi_core::types::utf16_json::Utf16JsonProjection::from_serde_value(
                    &serde_json::json!({"type":"total_tokens_reminder","text":"<total_tokens>15000000 tokens left</total_tokens>"}),
                )
                .unwrap(),
                lingxi_core::types::utf16_json::Utf16JsonProjection::from_serde_value(
                    &serde_json::json!({"type":"session_context","context":{}}),
                )
                .unwrap(),
                lingxi_core::types::utf16_json::Utf16JsonProjection::from_serde_value(
                    &serde_json::json!({"type":"date","date":crate::prompt::env_meta::current_date_string()}),
                )
                .unwrap(),
            ],
        );
        let normalized =
            llm_runtime::convert::normalize_messages_for_api(calls[0].messages.clone());
        let wire = serde_json::to_value(
            llm_runtime::convert::to_llm_messages(normalized).expect("rewake request converts"),
        )
        .unwrap();
        assert!(
            wire.as_array().unwrap().iter().all(|message| {
                message["role"] != "user"
                    || message["content"].as_array().is_some_and(|blocks| {
                        blocks.iter().any(|block| {
                            block["text"].as_str().is_some_and(|text| !text.is_empty())
                                || block["type"] != "text"
                        })
                    })
            }),
            "the converted request must not contain an empty User message"
        );
        let wire_text = wire
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|message| message["content"].as_array().unwrap())
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(wire_text.contains(lingxi_core::host::task_notification::NON_USER_INPUT_HEADER));
    }

    #[tokio::test]
    async fn idle_wake_waits_for_active_turn_and_rechecks_consumed_completion() {
        let registry = Arc::new(FakeRegistry::new(vec![]));
        let (orch, api, _output) = wake_orchestrator(registry.clone(), false);
        let gate = orch.turn_gate.lock().await;
        registry.complete();
        let wake_orch = orch.clone();
        let wake_registry = registry.clone();
        let wake = tokio::spawn(async move {
            wake_orch
                .run_task_notification_rewake(
                    wake_registry.as_ref(),
                    tokio_util::sync::CancellationToken::new(),
                )
                .await
                .unwrap();
        });
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        assert!(
            api.captured_calls().await.is_empty(),
            "busy owner must not be interrupted"
        );
        registry
            .take_pending_task_notifications(TaskDeliveryPolicy::default())
            .await
            .unwrap();
        drop(gate);
        wake.await.unwrap();
        assert!(
            api.captured_calls().await.is_empty(),
            "active turn already consumed the completion"
        );
        registry.complete();
        orch.run_task_notification_rewake(
            registry.as_ref(),
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(api.captured_calls().await.len(), 1);
    }

    #[tokio::test]
    async fn human_turn_completion_uses_the_same_turn_provenance_header() {
        let registry = Arc::new(FakeRegistry::new(vec![]));
        registry.complete();
        let (orch, api, _output) = wake_orchestrator(registry.clone(), false);
        orch.run_turn_streaming("a genuine user message")
            .await
            .unwrap();
        let calls = api.captured_calls().await;
        let texts = calls[0]
            .messages
            .iter()
            .map(|m| m.text_content())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(texts.contains(lingxi_core::host::task_notification::IN_HUMAN_TURN_HEADER));
        assert!(!texts.contains(lingxi_core::host::task_notification::NON_USER_INPUT_HEADER));
        assert!(texts.contains("a genuine user message"));
        let activity = registry.1.lock().unwrap();
        assert!(activity.first().unwrap().1 && activity.first().unwrap().2);
        assert!(!activity.last().unwrap().1 && !activity.last().unwrap().2);
    }
}
