//! Exercise native lowering through the registered dispatcher, hooks, permission
//! gate and durable ordinary transcript. The journal fake records admission
//! facts; session recovery and fsync fault injection live in the session tests.

use super::*;
use crate::conversation::OrchestratorApiClient;
use crate::test_support::{
    mock_message_response, MockApiClient, MockOutputStream, StaticMemoryProvider,
};
use crate::OrchestratorConfig;
use async_trait::async_trait;
use hooks::definition::{HookDefinition, HookExecutor, HookSource};
use hooks::events::{HookEvent, HookEventType};
use hooks::executor::{BuiltinHookHandler, HookExecutorImpl};
use hooks::{HookContext, HookOutcome, HookResponse, HookResult};
use lingxi_core::host::permission_gate::{
    PermissionAbort, PermissionCheckContext, PermissionDecision, PermissionGate, PermissionOutcome,
    PermissionResolution,
};
use lingxi_core::host::{ToolExecutionJournal, ToolJournalAck, ToolJournalError};
use lingxi_core::types::HookId;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex as SyncMutex;
use tool_api::progress::ToolProgressSender;
use tool_api::registry::ToolRegistry;
use tool_api::tool_trait::{DescriptionOptions, PromptOptions, ToolStaticContext, ValidationError};

const MODEL: &str = "native-test-model";
const PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+a4fcAAAAASUVORK5CYII=";

macro_rules! core_source {
    ($($value:tt)*) => {
        lingxi_core::types::utf16_json::Utf16JsonProjection::from_serde_value(&json!($($value)*) )
            .expect("generated core fixture is representable")
    };
}

macro_rules! sdk_source {
    ($($value:tt)*) => {
        wire::JsonPayload::from_generated_value(&json!($($value)*) )
            .expect("generated SDK fixture is valid JSON")
    };
}

fn sdk_json(value: &Value) -> wire::JsonPayload {
    wire::JsonPayload::from_generated_value(value).expect("generated SDK fixture is valid JSON")
}

#[test]
fn native_media_limit_counts_serialized_json_bytes() {
    let mut encoded = NativeMediaBuffer(vec![0; MAX_NATIVE_MEDIA_BYTES]);
    encoded.0.truncate(MAX_NATIVE_MEDIA_BYTES - 4);
    serde_json::to_writer(&mut encoded, "\n").unwrap();
    assert_eq!(&encoded.0[MAX_NATIVE_MEDIA_BYTES - 4..], br#""\n""#);
    assert_eq!(
        serde_json::to_writer(&mut encoded, &0)
            .unwrap_err()
            .to_string(),
        "native final result exceeds media limit"
    );
}

#[tokio::test]
async fn native_media_preserves_json_identity_and_rejects_changed_files() {
    let fixture = Fixture::new(NativeComputerProvider::OpenAi, false, false).await;
    let id = "native-response:media";
    let payload =
        Arc::new(json!({"text":"多语言😀\n\"\\","nested":[true,42],"data":"a".repeat(64 * 1024)}));
    let bytes = serde_json::to_vec(payload.as_ref()).unwrap();
    let hash = digest_bytes(&bytes);
    let name = format!("computer-{}.json", digest(&json!([id, hash])).unwrap());
    let output = store_payload(&fixture.orch, id, Arc::clone(&payload))
        .await
        .unwrap();
    let path = std::path::Path::new(&output.media_refs[0]);
    assert_eq!(output.digest, hash);
    assert_eq!(output.payload["path"].as_str(), path.to_str());
    assert_eq!(path.file_name().unwrap(), std::ffi::OsStr::new(&name));
    assert_eq!(load_payload(&output).await.unwrap(), bytes);

    #[cfg(unix)]
    {
        let link = path.with_extension("link");
        std::os::unix::fs::symlink(path, &link).unwrap();
        let mut linked = output.clone();
        linked.payload = json!({"path": link});
        assert!(load_payload(&linked)
            .await
            .unwrap_err()
            .to_string()
            .contains("native media reference unsafe or oversized"));
    }
    let mut changed = bytes;
    *changed.last_mut().unwrap() = b']';
    std::fs::write(path, &changed).unwrap();
    assert!(load_payload(&output)
        .await
        .unwrap_err()
        .to_string()
        .contains("native result media digest mismatch"));
    assert!(store_payload(&fixture.orch, id, payload)
        .await
        .unwrap_err()
        .to_string()
        .contains("native result media identity conflicts"));
    assert_eq!(std::fs::read(path).unwrap(), changed);
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_len(MAX_NATIVE_MEDIA_BYTES as u64 + 1)
        .unwrap();
    assert!(load_payload(&output)
        .await
        .unwrap_err()
        .to_string()
        .contains("native media reference unsafe or oversized"));
}

fn set_continuation_response_id(response: &mut llm_runtime::HistoryResponse) {
    let metadata = &response.provider_metadata;
    let llm_client = metadata
        .payload_at("/llm_client")
        .expect("fixture has llm_client metadata");
    let continuation = llm_client
        .payload_at("/continuation")
        .expect("fixture has continuation metadata");
    let response_id = wire::JsonPayload::string(&response.id);
    let continuation = continuation
        .with_object_field("response_id", &response_id)
        .expect("replace fixture response id");
    let llm_client = llm_client
        .with_object_field("continuation", &continuation)
        .expect("replace fixture continuation");
    response.provider_metadata = metadata
        .with_object_field("llm_client", &llm_client)
        .expect("replace fixture client metadata");
}

// Focused projection tests enter the same recovery-before-snapshot boundary
// as the real turn driver; production projection itself never repairs history.
async fn prepare_projection(
    orch: &ConversationOrchestrator,
    model: &str,
    profile: Option<&str>,
    tools: &[lingxi_core::host::SourceToolWireDefinition],
) -> Result<Option<llm_runtime::computer::ComputerRequestProjection>, OrchestratorError> {
    recover_before_request(orch).await?;
    super::prepare_projection(orch, model, profile, tools).await
}

#[derive(Default)]
struct Journal {
    executions: SyncMutex<HashMap<String, ToolExecutionRecord>>,
    receipts: SyncMutex<HashMap<String, NativeReceiptRecord>>,
    events: SyncMutex<Vec<String>>,
    duplicate_started: AtomicBool,
    reject_received: AtomicBool,
    reject_prepared_after: AtomicUsize,
}

#[async_trait]
impl ToolExecutionJournal for Journal {
    async fn recover_session(
        &self,
        session_id: lingxi_core::types::SessionId,
    ) -> Result<lingxi_core::host::ToolJournalRecovery, ToolJournalError> {
        Ok(lingxi_core::host::ToolJournalRecovery {
            executions: self
                .executions
                .lock()
                .unwrap()
                .values()
                .filter(|record| record.identity.session_id == session_id)
                .cloned()
                .map(ToolExecutionRecord::recovery_view)
                .collect(),
            receipts: self
                .receipts
                .lock()
                .unwrap()
                .values()
                .filter(|record| record.session_id == session_id)
                .cloned()
                .map(NativeReceiptRecord::recovery_view)
                .collect(),
        })
    }
    async fn record_execution(
        &self,
        record: ToolExecutionRecord,
    ) -> Result<ToolJournalAck, ToolJournalError> {
        let event_id = record.event_id();
        let mut events = self.events.lock().unwrap();
        let duplicate = events.contains(&event_id)
            || (record.stage == ToolExecutionStage::Started
                && self.duplicate_started.swap(false, Ordering::SeqCst));
        if !events.contains(&event_id) {
            events.push(event_id.clone());
            self.executions
                .lock()
                .unwrap()
                .insert(record.execution_id(), record);
        }
        Ok(ToolJournalAck {
            event_id,
            journal_revision: events.len() as u64,
            duplicate,
        })
    }
    async fn execution(&self, id: &str) -> Result<Option<ToolExecutionRecord>, ToolJournalError> {
        Ok(self.executions.lock().unwrap().get(id).cloned())
    }
    async fn record_receipt(
        &self,
        record: NativeReceiptRecord,
    ) -> Result<ToolJournalAck, ToolJournalError> {
        if record.stage == NativeReceiptStage::ResponseReceived
            && self.reject_received.swap(false, Ordering::SeqCst)
        {
            return Err(ToolJournalError(
                "crash before Received acknowledgement".into(),
            ));
        }
        if record.stage == NativeReceiptStage::ResponsePrepared
            && self
                .reject_prepared_after
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                == Ok(1)
        {
            return Err(ToolJournalError(
                "crash during response preparation batch".into(),
            ));
        }
        let event_id = record.event_id();
        let mut events = self.events.lock().unwrap();
        let duplicate = events.contains(&event_id);
        if !duplicate {
            events.push(event_id.clone());
            self.receipts
                .lock()
                .unwrap()
                .insert(record.receipt_id.clone(), record);
        }
        Ok(ToolJournalAck {
            event_id,
            journal_revision: events.len() as u64,
            duplicate,
        })
    }
    async fn receipt(&self, id: &str) -> Result<Option<NativeReceiptRecord>, ToolJournalError> {
        Ok(self.receipts.lock().unwrap().get(id).cloned())
    }
}

#[derive(Default)]
struct Gate {
    denied: AtomicBool,
    checks: SyncMutex<Vec<(String, lingxi_core::types::utf16_json::Utf16JsonProjection)>>,
    resolutions: SyncMutex<
        Vec<(
            Option<String>,
            String,
            lingxi_core::types::utf16_json::Utf16JsonProjection,
        )>,
    >,
    prompts: SyncMutex<
        Vec<(
            Option<String>,
            String,
            lingxi_core::types::utf16_json::Utf16JsonProjection,
        )>,
    >,
}
#[async_trait]
impl PermissionGate for Gate {
    async fn resolve_detailed_or_abort(
        &self,
        name: &str,
        input: &lingxi_core::types::utf16_json::Utf16JsonProjection,
        ctx: &PermissionCheckContext,
    ) -> Result<PermissionResolution, PermissionAbort> {
        self.resolutions.lock().unwrap().push((
            ctx.tool_use_id.clone(),
            name.into(),
            input.clone(),
        ));
        Ok(self.resolve_detailed(name, input).await)
    }
    async fn check_with_context(
        &self,
        name: &str,
        input: &lingxi_core::types::utf16_json::Utf16JsonProjection,
        ctx: &PermissionCheckContext,
    ) -> PermissionOutcome {
        self.prompts
            .lock()
            .unwrap()
            .push((ctx.tool_use_id.clone(), name.into(), input.clone()));
        match self.check(name, input).await {
            PermissionDecision::Allow => PermissionOutcome::Allow {
                updated_input: None,
                permission_updates: vec![],
                decision_classification: None,
            },
            PermissionDecision::Deny { reason } => PermissionOutcome::Deny { reason },
        }
    }
    async fn check(
        &self,
        name: &str,
        input: &lingxi_core::types::utf16_json::Utf16JsonProjection,
    ) -> PermissionDecision {
        self.checks
            .lock()
            .unwrap()
            .push((name.into(), input.clone()));
        PermissionDecision::Allow
    }
    async fn tool_wide_deny_names(&self) -> Vec<String> {
        if self.denied.load(Ordering::SeqCst) {
            vec!["computer".into()]
        } else {
            Vec::new()
        }
    }
}

struct Computer {
    calls: SyncMutex<Vec<lingxi_core::types::utf16_json::Utf16JsonProjection>>,
    outputs: SyncMutex<Vec<Vec<lingxi_core::types::utf16_json::Utf16JsonProjection>>>,
    ready: AtomicBool,
    fail_type: bool,
    partial: AtomicBool,
    invalidations: AtomicUsize,
    trace: Arc<SyncMutex<Vec<String>>>,
}
impl Computer {
    fn new(fail_type: bool, trace: Arc<SyncMutex<Vec<String>>>) -> Self {
        Self {
            calls: SyncMutex::new(Vec::new()),
            outputs: SyncMutex::new(Vec::new()),
            ready: AtomicBool::new(true),
            fail_type,
            partial: AtomicBool::new(false),
            invalidations: AtomicUsize::new(0),
            trace,
        }
    }
}
#[async_trait]
impl Tool for Computer {
    fn map_result_text(
        &self,
        result: &lingxi_core::types::utf16_json::Utf16JsonProjection,
    ) -> Option<lingxi_core::types::utf16_json::Utf16JsonProjection> {
        tool_api::tool_result_media::computer_batch_model_text(result)
    }
    fn name(&self) -> &str {
        "computer"
    }
    fn input_schema(&self) -> &lingxi_core::types::utf16_json::Utf16JsonProjection {
        static SCHEMA: once_cell::sync::Lazy<lingxi_core::types::utf16_json::Utf16JsonProjection> =
            once_cell::sync::Lazy::new(|| {
                tool_api::tool_trait::generated_builtin_schema(
                    &json!({"type":"object","properties":{"action":{"type":"string"},"geometry_version":{"type":"string"},"text":{"type":"string"}},"required":["action"]}),
                )
            });
        &SCHEMA
    }
    fn input_repair_metadata(&self) -> tool_api::tool_trait::ToolInputRepairMetadata {
        use tool_api::tool_trait::{
            ToolInputRepairMetadata, ToolInputRepairSchema, ToolInputSchemaProvenance,
        };

        ToolInputRepairMetadata::Known {
            schema: ToolInputRepairSchema::Advertised,
            schema_provenance: ToolInputSchemaProvenance::GeneratedBuiltin,
            exempt_top_level_keys: None,
        }
    }
    fn is_enabled(&self, _: &ToolStaticContext) -> bool {
        true
    }
    fn max_result_size_chars(&self) -> usize {
        1024 * 1024
    }
    fn is_concurrency_safe(&self, _: &lingxi_core::types::utf16_json::Utf16JsonProjection) -> bool {
        false
    }
    fn is_read_only(&self, _: &lingxi_core::types::utf16_json::Utf16JsonProjection) -> bool {
        false
    }
    fn native_computer_capabilities(&self) -> Option<ComputerCapabilities> {
        use ComputerOperationKind::*;
        Some(ComputerCapabilities {
            operations: if self.partial.load(Ordering::SeqCst) {
                vec![Screenshot]
            } else {
                vec![
                    Click,
                    Move,
                    Drag,
                    Scroll,
                    ScrollWheel,
                    Key,
                    KeyDown,
                    KeyUp,
                    HoldKey,
                    Type,
                    Wait,
                    Screenshot,
                    Zoom,
                    MouseDown,
                    MouseUp,
                    CursorPosition,
                ]
            },
        })
    }
    fn lower_computer_operation(
        &self,
        op: &ComputerOperation,
        frame: &ComputerFrame,
    ) -> Result<Value, ToolError> {
        if !self
            .native_computer_capabilities()
            .unwrap()
            .supports(op.kind())
        {
            return Err(ToolError::InvalidInput(
                "fixture backend does not support this operation".into(),
            ));
        }
        op.validate(frame)
            .map_err(|e| ToolError::InvalidInput(e.to_string().into()))?;
        let point = |p: &ComputerPoint| json!([p.x, p.y]);
        let mut input = match op {
            ComputerOperation::Click {
                button,
                count,
                modifiers,
                ..
            } => json!({
                "action": if *button == ComputerMouseButton::Left && *count == 1 {"left_click"} else {"mouse_click"},
                "button":button,"count":count,"modifiers":modifiers}),
            ComputerOperation::Move {
                point: p,
                modifiers,
            } => json!({"action":"mouse_move","coordinate":point(p),"modifiers":modifiers}),
            ComputerOperation::Drag { path, modifiers } => {
                json!({"action":"left_click_drag","path":path.iter().map(point).collect::<Vec<_>>(),"modifiers":modifiers})
            }
            ComputerOperation::Scroll {
                delta_x,
                delta_y,
                modifiers,
                ..
            } => json!({"action":"scroll","pixel_delta":[delta_x,delta_y],"modifiers":modifiers}),
            ComputerOperation::ScrollWheel {
                direction,
                amount,
                modifiers,
                ..
            } => {
                json!({"action":"scroll","scroll_direction":direction,"scroll_amount":amount,"modifiers":modifiers})
            }
            ComputerOperation::Key { keys } => json!({"action":"key","keys":keys}),
            ComputerOperation::KeyDown { key } => json!({"action":"key_down","text":key}),
            ComputerOperation::KeyUp { key } => json!({"action":"key_up","text":key}),
            ComputerOperation::HoldKey {
                keys,
                duration_seconds,
            } => json!({"action":"hold_key","keys":keys,"duration":duration_seconds}),
            ComputerOperation::Type { text, press_enter } => {
                json!({"action":"type","text":text,"press_enter":press_enter})
            }
            ComputerOperation::Wait { duration_seconds } => {
                json!({"action":"wait","duration":duration_seconds})
            }
            ComputerOperation::Screenshot => json!({"action":"screenshot"}),
            ComputerOperation::Zoom { region } => json!({"action":"zoom","region":region}),
            ComputerOperation::MouseDown { target, modifiers }
            | ComputerOperation::MouseUp { target, modifiers } => {
                let mut input = json!({"action":if matches!(op, ComputerOperation::MouseDown { .. }) {"left_mouse_down"} else {"left_mouse_up"},"modifiers":modifiers});
                if let Some(p) = target {
                    input["coordinate"] = point(p);
                }
                input
            }
            ComputerOperation::CursorPosition => json!({"action":"cursor_position"}),
        };
        if let ComputerOperation::Click { target, .. }
        | ComputerOperation::Scroll { target, .. }
        | ComputerOperation::ScrollWheel { target, .. } = op
        {
            match target {
                ComputerTarget::Position { point: p } => input["coordinate"] = point(p),
                ComputerTarget::CurrentCursor => input["use_current_cursor"] = json!(true),
            }
        }
        input["geometry_version"] = json!(frame.geometry_version);
        Ok(input)
    }
    async fn native_computer_frame(
        &self,
        _: &ToolUseContext,
    ) -> Result<Option<ComputerFrame>, ToolError> {
        Ok(self.ready.load(Ordering::SeqCst).then(|| ComputerFrame {
            width: 1,
            height: 1,
            geometry_version: "frame-1".into(),
        }))
    }
    async fn computer_model_output(
        &self,
        _: &ToolUseContext,
        _: &lingxi_core::types::utf16_json::Utf16JsonProjection,
        blocks: Option<&[lingxi_core::types::utf16_json::Utf16JsonProjection]>,
    ) -> Result<(), ToolError> {
        let blocks = blocks.unwrap_or_default().to_vec();
        self.ready.store(
            blocks
                .iter()
                .any(|block| block.string_at("/type") == Some("image")),
            Ordering::SeqCst,
        );
        self.outputs.lock().unwrap().push(blocks);
        Ok(())
    }
    async fn invalidate_computer_observation(&self, _: &ToolUseContext) -> Result<(), ToolError> {
        self.invalidations.fetch_add(1, Ordering::SeqCst);
        self.ready.store(false, Ordering::SeqCst);
        Ok(())
    }
    async fn validate_input(
        &self,
        _: &lingxi_core::types::utf16_json::Utf16JsonProjection,
        _: &ToolUseContext,
    ) -> Result<(), ValidationError> {
        Ok(())
    }
    async fn check_permissions(
        &self,
        _: &lingxi_core::types::utf16_json::Utf16JsonProjection,
        _: &ToolUseContext,
    ) -> permission::PermissionResult {
        permission::PermissionResult::Ask {
            reason: permission::PermissionDecisionReason::Other {
                reason: "fixture desktop input".into(),
            },
            prompt: permission::result::PermissionPrompt {
                title: "computer".into(),
                message: "fixture desktop input".into(),
                options: vec![],
            },
            pending_classifier_check: None,
            metadata: Default::default(),
        }
    }
    async fn description(
        &self,
        _: &lingxi_core::types::utf16_json::Utf16JsonProjection,
        _: &DescriptionOptions,
    ) -> String {
        "fixture computer".into()
    }
    async fn prompt(
        &self,
        _: &PromptOptions,
    ) -> lingxi_core::types::utf16_json::Utf16JsonProjection {
        String::new().into()
    }
    async fn call(
        &self,
        input: lingxi_core::types::utf16_json::Utf16JsonProjection,
        _: ToolUseContext,
        _: ToolProgressSender,
    ) -> Result<ToolCallResult, ToolError> {
        self.calls.lock().unwrap().push(input.clone());
        let action = input
            .string_at("/action")
            .expect("fixture native action is a string")
            .to_owned();
        self.trace.lock().unwrap().push(action.clone());
        if self.fail_type && action == "type" {
            return Err(ToolError::Internal("second input failed".into()));
        }
        let mut result = if action == "screenshot" || action == "zoom" || action == "request_access"
        {
            ToolCallResult::from_data(tool_api::tool_trait::generated_builtin_result(
                &json!({"type":"image","file":{"base64":PNG,"type":"image/png"}}),
            ))
        } else if action == "computer_batch" {
            ToolCallResult::from_data(tool_api::tool_trait::generated_builtin_result(
                &json!({"stepsCompleted":1,"results":[{
                    "action":"screenshot","result":{"type":"image","file":{"base64":PNG,"type":"image/png"}}
                }]}),
            ))
        } else {
            ToolCallResult::from_data(tool_api::tool_trait::generated_builtin_result(
                &json!({"action":action,"ok":true}),
            ))
        };
        result.model_content = self
            .map_result_text(&result.data)
            .or_else(|| Some("fixture result".into()));
        Ok(result)
    }
}

struct Other(&'static str, bool, Arc<SyncMutex<Vec<String>>>);
#[async_trait]
impl Tool for Other {
    fn name(&self) -> &str {
        self.0
    }
    fn input_schema(&self) -> &lingxi_core::types::utf16_json::Utf16JsonProjection {
        static SCHEMA: once_cell::sync::Lazy<lingxi_core::types::utf16_json::Utf16JsonProjection> =
            once_cell::sync::Lazy::new(|| {
                tool_api::tool_trait::generated_builtin_schema(&json!({"type":"object"}))
            });
        &SCHEMA
    }
    fn input_repair_metadata(&self) -> tool_api::tool_trait::ToolInputRepairMetadata {
        use tool_api::tool_trait::{
            ToolInputRepairMetadata, ToolInputRepairSchema, ToolInputSchemaProvenance,
        };

        ToolInputRepairMetadata::Known {
            schema: ToolInputRepairSchema::Advertised,
            schema_provenance: ToolInputSchemaProvenance::GeneratedBuiltin,
            exempt_top_level_keys: None,
        }
    }
    fn is_enabled(&self, _: &ToolStaticContext) -> bool {
        true
    }
    fn is_mcp(&self) -> bool {
        self.1
    }
    fn max_result_size_chars(&self) -> usize {
        1024
    }
    fn is_concurrency_safe(&self, _: &lingxi_core::types::utf16_json::Utf16JsonProjection) -> bool {
        true
    }
    fn is_read_only(&self, _: &lingxi_core::types::utf16_json::Utf16JsonProjection) -> bool {
        true
    }
    async fn validate_input(
        &self,
        _: &lingxi_core::types::utf16_json::Utf16JsonProjection,
        _: &ToolUseContext,
    ) -> Result<(), ValidationError> {
        Ok(())
    }
    async fn check_permissions(
        &self,
        _: &lingxi_core::types::utf16_json::Utf16JsonProjection,
        _: &ToolUseContext,
    ) -> permission::PermissionResult {
        permission::PermissionResult::Allow {
            reason: permission::PermissionDecisionReason::Other {
                reason: "fixture read".into(),
            },
            updated_input: None,
            update_destination: None,
            metadata: Default::default(),
        }
    }
    async fn description(
        &self,
        _: &lingxi_core::types::utf16_json::Utf16JsonProjection,
        _: &DescriptionOptions,
    ) -> String {
        "ordinary fixture".into()
    }
    async fn prompt(
        &self,
        _: &PromptOptions,
    ) -> lingxi_core::types::utf16_json::Utf16JsonProjection {
        String::new().into()
    }
    async fn call(
        &self,
        _: lingxi_core::types::utf16_json::Utf16JsonProjection,
        _: ToolUseContext,
        _: ToolProgressSender,
    ) -> Result<ToolCallResult, ToolError> {
        self.2.lock().unwrap().push(self.0.into());
        Ok(ToolCallResult::from_data(
            tool_api::tool_trait::generated_builtin_result(&json!({"content":self.0})),
        ))
    }
}

struct Api {
    provider: SyncMutex<NativeComputerProvider>,
    inner: MockApiClient,
    submission_probe: SyncMutex<Option<Arc<llm_runtime::computer::ComputerReceiptSubmission>>>,
    provider_inputs: SyncMutex<Vec<wire::ChatRequest>>,
}
#[async_trait]
impl OrchestratorApiClient for Api {
    fn native_computer_provider(&self, _: &str, _: Option<&str>) -> Option<NativeComputerProvider> {
        Some(*self.provider.lock().unwrap())
    }
    async fn messages_create(
        &self,
        request: crate::OrchestratorApiRequest,
    ) -> Result<llm_runtime::HistoryResponse, llm_runtime::LlmError> {
        let submission = self.submission_probe.lock().unwrap().clone();
        if let (Some(submission), crate::OrchestratorApiRequest::Main(main)) =
            (submission, &request)
        {
            let messages = llm_runtime::convert::ensure_tool_result_pairing(
                llm_runtime::convert::normalize_messages_for_api(main.messages.clone()),
            );
            let messages = llm_runtime::convert::to_llm_messages(messages)?;
            let tools = main.tools.clone();
            let (input, _) = llm_runtime::convert::history_input(
                &main.model,
                &messages,
                &[],
                &tools,
                protocol(*self.provider.lock().unwrap()),
            )?;
            // Capture the SDK projection before admitting the simulated transport.
            self.provider_inputs.lock().unwrap().push(input);
            submission.before_submit().await?;
        }
        self.inner.messages_create(request).await
    }
}

struct RecordingHook {
    events: Arc<SyncMutex<Vec<HookEventType>>>,
    remove_images: bool,
}
#[async_trait]
impl BuiltinHookHandler for RecordingHook {
    fn id(&self) -> &str {
        "native-test-hook"
    }
    async fn handle(&self, event: &HookEvent, _: &HookContext) -> HookResult {
        self.events.lock().unwrap().push(event.event_type());
        HookResult {
            outcome: HookOutcome::Success,
            stdout: String::new().into(),
            stderr: String::new().into(),
            exit_code: Some(0),
            response: Some(
                if self.remove_images && event.event_type() == HookEventType::PostToolUse {
                    HookResponse {
                        updated_tool_output: Some(core_source!({
                            "content":"image removed by hook"
                        })),
                        ..Default::default()
                    }
                } else {
                    HookResponse::default()
                },
            ),
        }
    }
}

struct Fixture {
    orch: Arc<ConversationOrchestrator>,
    api: Arc<Api>,
    computer: Arc<Computer>,
    journal: Arc<Journal>,
    gate: Arc<Gate>,
    hooks: Arc<SyncMutex<Vec<HookEventType>>>,
    transcript_path: std::path::PathBuf,
    trace: Arc<SyncMutex<Vec<String>>>,
    responses: SyncMutex<HashMap<String, llm_runtime::HistoryResponse>>,
    _root: tempfile::TempDir,
}
impl Fixture {
    async fn new(provider: NativeComputerProvider, fail_type: bool, remove_images: bool) -> Self {
        Self::with_responses(provider, fail_type, remove_images, vec![]).await
    }
    async fn with_responses(
        provider: NativeComputerProvider,
        fail_type: bool,
        remove_images: bool,
        responses: Vec<llm_runtime::HistoryResponse>,
    ) -> Self {
        let root = tempfile::tempdir().unwrap();
        let trace = Arc::new(SyncMutex::new(Vec::new()));
        let computer = Arc::new(Computer::new(fail_type, trace.clone()));
        let journal = Arc::new(Journal::default());
        let gate = Arc::new(Gate::default());
        let hooks = Arc::new(SyncMutex::new(Vec::new()));
        let mut registry = ToolRegistry::new();
        registry.register_builtin(computer.clone());
        registry.register_builtin(Arc::new(Other("Read", false, trace.clone())));
        registry.register_mcp_tools(
            lingxi_core::types::McpConnectionId::new(),
            vec![Arc::new(Other(
                "mcp__computer-use__click",
                true,
                trace.clone(),
            ))],
        );
        let mut hook_registry = hooks::HookRegistry::new();
        hook_registry.register(HookDefinition {
            id: HookId::new(),
            name: "native-test-hook".into(),
            events: vec![
                HookEventType::PreToolUse,
                HookEventType::PostToolUse,
                HookEventType::PostToolUseFailure,
            ],
            if_condition: None,
            executor: HookExecutor::Builtin {
                handler_id: "native-test-hook".into(),
            },
            source: HookSource::Session,
            blocking: true,
            timeout: None,
            priority: 0,
            once: false,
            status_message: None,
            async_rewake: false,
            async_timeout: None,
            rewake_message: None,
            on_failure: None,
        });
        let mut executor = HookExecutorImpl::new(
            Arc::new(tokio::sync::RwLock::new(hook_registry)),
            Arc::new(platform_posix::http::PosixHttp::new()),
            Arc::new(platform_posix::runtime::PosixRuntime::new()),
        );
        executor.register_builtin(Arc::new(RecordingHook {
            events: hooks.clone(),
            remove_images,
        }));
        let api = Arc::new(Api {
            provider: SyncMutex::new(provider),
            inner: MockApiClient::new(responses),
            submission_probe: SyncMutex::new(None),
            provider_inputs: SyncMutex::new(Vec::new()),
        });
        let orch = ConversationOrchestrator::new(
            OrchestratorConfig {
                model: MODEL.into(),
                interactive_permissions: true,
                ..Default::default()
            },
            api.clone(),
            Arc::new(registry),
            Arc::new(executor),
            gate.clone(),
            Arc::new(MockOutputStream::new()),
            Arc::new(StaticMemoryProvider::empty()),
            root.path().to_path_buf(),
        )
        .with_config_home(root.path().to_path_buf())
        .with_tool_execution_journal(journal.clone())
        .with_verified_computer_profiles(vec![VerifiedComputerProfile {
            model: MODEL.into(),
            profile: None,
            provider,
            evidence: "fixture acceptance only".into(),
        }]);
        let session_id = orch.session.lock().await.session_id;
        let state_root = root.path().join("durable-state");
        std::fs::create_dir_all(&state_root).unwrap();
        let transcript_path = session::jsonl::session_path(
            root.path(),
            &root.path().to_string_lossy(),
            &session_id.as_uuid().to_string(),
        );
        let writer = Arc::new(
            session::jsonl::JsonlWriter::new(
                transcript_path.clone(),
                Arc::new(platform_posix::fs::PosixFileSystem::new(
                    root.path().to_path_buf(),
                )),
            )
            .with_durable_lock(Arc::new(
                session::jsonl::DurableTranscriptWriter::open(&state_root).unwrap(),
            )),
        );
        writer
            .activate_session_target(
                session_id,
                transcript_path.clone(),
                root.path().to_path_buf(),
            )
            .unwrap();
        let orch =
            orch.with_jsonl_writer(writer)
                .with_hook_registry(Arc::new(tokio::sync::RwLock::new(
                    hooks::HookRegistry::new(),
                )));
        let orch = ConversationOrchestrator::into_shared(orch);
        Self {
            orch,
            api,
            computer,
            journal,
            gate,
            hooks,
            transcript_path,
            trace,
            responses: SyncMutex::new(HashMap::new()),
            _root: root,
        }
    }
    fn fence(&self) -> crate::autonomous_tool_scheduler::ToolDispatchPublicationFence {
        let (cancel, lock) = self
            .orch
            .lifecycle_runtime
            .session_tool_hook_generation
            .current();
        crate::autonomous_tool_scheduler::ToolDispatchPublicationFence::new(cancel, lock)
    }
    async fn native(&self) {
        let (tools, _) = self.orch.build_wire_tools().await.unwrap();
        prepare_projection(&self.orch, MODEL, None, &tools)
            .await
            .unwrap();
        let ctx = crate::turn_loop::streaming_tool_context_base(&self.orch, vec![]).await;
        let tool: Arc<dyn Tool> = self.computer.clone();
        note_computer_result(&self.orch, &tool, &ctx, true).await;
        assert!(prepare_projection(&self.orch, MODEL, None, &tools)
            .await
            .unwrap()
            .unwrap()
            .native
            .is_some());
    }
    async fn bind(
        &self,
        response: &llm_runtime::HistoryResponse,
    ) -> Result<Vec<ContentBlock>, OrchestratorError> {
        let blocks = bind_response(
            &self.orch,
            response,
            crate::turn_loop::translate_response_blocks(&response.content),
        )
        .await?;
        self.responses
            .lock()
            .unwrap()
            .insert(response.id.clone(), response.clone());
        Ok(blocks)
    }
    async fn dispatch(&self, blocks: Vec<ContentBlock>) -> crate::turn_loop::DeferredToolDispatch {
        self.dispatch_checked(blocks).await.unwrap()
    }
    async fn accept_response(
        &self,
        response: &llm_runtime::HistoryResponse,
    ) -> Result<(), OrchestratorError> {
        let blocks = self.bind(response).await?;
        let message = ConversationMessage::Assistant {
            per_turn_effort: None,
            id: MessageId::new(),
            content: blocks,
            stop_reason: response.stop_reason.clone(),
            resumable: None,
        };
        let accepted =
            persist_native_assistant(&self.orch, &message, response, None, self.fence()).await?;
        self.orch.session.lock().await.history.push(accepted);
        Ok(())
    }
    async fn dispatch_checked(
        &self,
        blocks: Vec<ContentBlock>,
    ) -> Result<crate::turn_loop::DeferredToolDispatch, OrchestratorError> {
        let response_id = blocks.iter().find_map(|block| match block {
            ContentBlock::ProviderContent { value, .. }
                if value.string_at("/type") == Some("lingxi_computer_binding") =>
            {
                value.string_at("/provider_response_id")
            }
            _ => None,
        });
        let existing = if let Some(response_id) = &response_id {
            self.orch
                .session
                .lock()
                .await
                .history
                .iter()
                .find(|message| {
                    matches!(
                        message,
                        ConversationMessage::Assistant { content, .. }
                            if content.iter().any(|block| matches!(
                                block,
                                ContentBlock::ProviderContent { value, .. }
                                    if value.string_at("/type")
                                        == Some("lingxi_computer_binding")
                                        && value.string_at("/provider_response_id")
                                    == Some(*response_id)
                            ))
                    )
                })
                .cloned()
        } else {
            None
        };
        let mut assistant_message =
            existing
                .clone()
                .unwrap_or_else(|| ConversationMessage::Assistant {
                    per_turn_effort: None,
                    id: MessageId::new(),
                    content: blocks.clone(),
                    stop_reason: Some("tool_use".into()),
                    resumable: None,
                });
        let assistant_id = assistant_message.id();
        if existing.is_none() {
            if let Some(response_id) = response_id {
                let response = self
                    .responses
                    .lock()
                    .unwrap()
                    .get(response_id)
                    .unwrap()
                    .clone();
                let fence = self.fence();
                assistant_message = persist_native_assistant(
                    &self.orch,
                    &assistant_message,
                    &response,
                    None,
                    fence,
                )
                .await?;
            } else {
                let row = prepare_stored_row(&self.orch, &assistant_message).await?;
                persist_stored_row(
                    &self.orch,
                    &row,
                    &format!("fixture-assistant:{assistant_id}"),
                )
                .await?;
            }
            self.orch
                .session
                .lock()
                .await
                .history
                .push(assistant_message.clone());
        }
        let uses = blocks
            .iter()
            .filter_map(|b| match b {
                ContentBlock::ToolUse {
                    id,
                    name,
                    input,
                    provider_id,
                    ..
                } => Some((id.clone(), name.clone(), input.clone(), provider_id.clone())),
                _ => None,
            })
            .collect::<Vec<_>>();
        let mut dispatched = dispatch_tools(
            &self.orch,
            &uses,
            assistant_id,
            crate::turn_loop::ToolUseDispatchFacts {
                native_query_depth: 0,
                query_history: vec![].into(),
                assistant_message,
                same_turn_tool_uses: vec![],
                native_auto_classifier_verdict: None,
                refusal_call_boundary: None,
            },
            None,
            self.fence(),
        )
        .await?;
        // The ordinary turn driver owns this publication boundary for every
        // accepted dispatch, before individual native result rows are saved.
        assert!(dispatched.publish_results(&self.orch, &self.fence()).await);
        Ok(dispatched)
    }
    async fn prepared_receipt(&self) -> (Vec<ContentBlock>, NativeReceiptRecord) {
        self.native().await;
        let blocks = self
            .bind(&openai(json!([{"type":"screenshot"}])))
            .await
            .unwrap();
        let dispatched = self.dispatch(blocks.clone()).await;
        self.publish(&dispatched.results).await;
        prepare_receipts(&self.orch, &result_ids(&dispatched.results))
            .await
            .unwrap();
        let receipt = self
            .journal
            .receipts
            .lock()
            .unwrap()
            .values()
            .next()
            .unwrap()
            .clone();
        (blocks, receipt)
    }
    async fn forget_runtime(&self) {
        // Simulate the fresh runtime owner reconstructed by the host from its
        // existing durable history and authoritative journal recovery view.
        *self.orch.computer_runtime.state.lock().await = RoundState::default();
        self.orch.computer_runtime.work.lock().await.clear();
    }
    async fn publish(&self, blocks: &[ContentBlock]) {
        // Match visible_response's per-result transcript topology, including
        // sibling media blocks owned by the immediately preceding result.
        let mut messages: Vec<Vec<ContentBlock>> = Vec::new();
        for block in blocks {
            if matches!(block, ContentBlock::ToolResult { .. }) || messages.is_empty() {
                messages.push(vec![block.clone()]);
            } else {
                messages.last_mut().unwrap().push(block.clone());
            }
        }
        for content in messages {
            final_model_result(&self.orch, &content).await.unwrap();
            let message = ConversationMessage::User {
                api_message_override: None,
                interrupted_by_shutdown: None,
                refused_message_id: None,
                id: MessageId::new(),
                content,
                is_meta: false,
                is_compact_summary: false,
                is_visible_in_transcript_only: false,
                turn_companion: None,
                usage_limit_note: None,
                origin: None,
                turn_origin: None,
            };
            assert!(publish_native_result(&self.orch, &message).await.unwrap());
            self.orch.session.lock().await.history.push(message);
        }
    }
}

fn response(
    provider: NativeComputerProvider,
    content: Vec<llm_runtime::ContentBlock>,
) -> llm_runtime::HistoryResponse {
    let mut response = mock_message_response(content, Some("tool_use"));
    response.id = "native-response-1".into();
    response.model = MODEL.into();
    let mut metadata = json!({"llm_client":{"computer_binding":{"account":"fixture-account","profile":"fixture-profile","model":MODEL,"endpoint":"fixture-endpoint","protocol":protocol_name(provider)}}});
    if provider == NativeComputerProvider::OpenAi {
        metadata["llm_client"]["continuation"] = json!({
            "response_id":response.id,"protocol":protocol_name(provider),"provider_id":"openai",
            "profile_name":"fixture-profile","endpoint_fingerprint":"fixture-endpoint",
            "account_scope":"fixture-account","request_model":MODEL,
        });
    }
    response.provider_metadata = sdk_json(&metadata);
    response
}

fn openai(actions: Value) -> llm_runtime::HistoryResponse {
    use lingxi_llm_client::providers::openai::computer::OpenAiComputerCall;
    let call: OpenAiComputerCall = serde_json::from_value(json!({"type":"computer_call","id":"item-1","call_id":"call-1","pending_safety_checks":[],"status":"completed","actions":actions})).unwrap();
    let block = wire::ContentBlock::Native {
        value: wire::NativeExtension::from_typed(call).unwrap(),
    };
    response(
        NativeComputerProvider::OpenAi,
        vec![llm_runtime::ContentBlock::ProviderContent {
            protocol: protocol_name(NativeComputerProvider::OpenAi),
            value: sdk_source!({"type":"lingxi_native_content","block":block}),
        }],
    )
}

fn claude_screenshot() -> llm_runtime::HistoryResponse {
    let block: wire::ContentBlock = serde_json::from_value(json!({"type":"tool_use","id":"call-1","name":"screenshot","input":{},"toolset_name":"computer"})).unwrap();
    response(
        NativeComputerProvider::Anthropic,
        vec![
            llm_runtime::ContentBlock::ToolCall {
                id: "call-1".into(),
                name: "screenshot".into(),
                input: llm_runtime::services::sdk::protocol::JsonPayload::from_generated_value(
                    &json!({}),
                )
                .expect("generated tool input fixture"),
            },
            llm_runtime::ContentBlock::ProviderContent {
                protocol: protocol_name(NativeComputerProvider::Anthropic),
                value: sdk_source!({"type":"lingxi_replay_metadata","block":block}),
            },
        ],
    )
}

fn result_ids(blocks: &[ContentBlock]) -> Vec<ToolUseId> {
    blocks
        .iter()
        .filter_map(|b| match b {
            ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn native_batch_shares_binding_file_and_keeps_member_journal_ids() {
    let fixture = Fixture::new(NativeComputerProvider::OpenAi, false, false).await;
    fixture.native().await;
    let blocks = fixture
        .bind(&openai(json!([
            {"type": "click", "x": 0, "y": 0, "button": "left"},
            {"type": "screenshot"}
        ])))
        .await
        .unwrap();
    let dispatched = fixture.dispatch(blocks).await;
    let mut records: Vec<_> = fixture
        .journal
        .executions
        .lock()
        .unwrap()
        .values()
        .cloned()
        .collect();
    records.sort_by_key(|record| record.identity.member_index);
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].identity.member_index, 0);
    assert_eq!(records[1].identity.member_index, 1);
    assert_eq!(records[0].recovery_binding, records[1].recovery_binding);
    let path = std::path::Path::new(&records[0].recovery_binding.media_refs[0]);
    let binding_bytes = std::fs::read(path).unwrap();
    assert_eq!(
        digest_bytes(&binding_bytes),
        records[0].recovery_binding.digest
    );
    let saved: StoredExecutionBinding = serde_json::from_slice(&binding_bytes).unwrap();
    assert_eq!(saved.call.operations.len(), 2);
    let binding_files = std::fs::read_dir(path.parent().unwrap())
        .unwrap()
        .map(|entry| std::fs::read(entry.unwrap().path()).unwrap())
        .filter(|bytes| *bytes == binding_bytes)
        .count();
    assert_eq!(binding_files, 1);
    let execution_ids: Vec<_> = records
        .iter()
        .map(ToolExecutionRecord::execution_id)
        .collect();
    assert_ne!(execution_ids[0], execution_ids[1]);
    {
        let events = fixture.journal.events.lock().unwrap();
        for id in &execution_ids {
            assert!(events.contains(&format!("{id}:Started")));
        }
    }
    fixture.publish(&dispatched.results).await;
    let tool_ids = result_ids(&dispatched.results);
    prepare_receipts(&fixture.orch, &tool_ids).await.unwrap();
    {
        let receipts = fixture.journal.receipts.lock().unwrap();
        assert_eq!(receipts.len(), 1);
        assert_eq!(
            receipts.values().next().unwrap().execution_ids,
            execution_ids
        );
    }

    let member = fixture.orch.computer_runtime.work.lock().await[&tool_ids[1]].clone();
    std::fs::write(path, b"changed").unwrap();
    let error = store_execution_binding(&fixture.orch, &member)
        .await
        .unwrap_err();
    assert!(error
        .to_string()
        .contains("native result media identity conflicts"));
}

#[tokio::test]
async fn ordinary_batch_images_use_the_existing_turn_driver_and_final_hook_output() {
    for remove_images in [false, true] {
        let request = response(
            NativeComputerProvider::OpenAi,
            vec![llm_runtime::ContentBlock::ToolCall {
                id: "batch-1".into(),
                name: "computer".into(),
                input: llm_runtime::services::sdk::protocol::JsonPayload::from_generated_value(
                    &json!({"action":"computer_batch","actions":[{"action":"screenshot"}]}),
                )
                .expect("generated tool input fixture"),
            }],
        );
        let fixture = Fixture::with_responses(
            NativeComputerProvider::OpenAi,
            false,
            remove_images,
            vec![request],
        )
        .await;
        let _ = crate::turn_loop::execute_one_turn_with_recovery_tracked(
            &fixture.orch,
            None,
            &mut crate::turn_loop::RecoveryState::default(),
            None,
            0,
        )
        .await
        .unwrap();
        let history = fixture.orch.session.lock().await.history.clone();
        let (text, blocks) = history
            .iter()
            .flat_map(|message| match message {
                ConversationMessage::User { content, .. } => content.as_slice(),
                _ => &[],
            })
            .find_map(|block| match block {
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    content_blocks,
                    ..
                } if tool_use_id.as_str() == "batch-1" => {
                    let image_count = content_blocks
                        .as_ref()
                        .map(|source| {
                            (0..source.array_len("").unwrap_or_default())
                                .filter_map(|index| {
                                    source
                                        .at_pointer("")
                                        .and_then(|array| array.get_index(index))
                                })
                                .filter(|block| {
                                    block.get_property("type").and_then(|value| value.as_str())
                                        == Some("image")
                                })
                                .count()
                        })
                        .unwrap_or_default();
                    Some((content, image_count))
                }
                _ => None,
            })
            .expect("ordinary driver publishes the batch result");
        assert!(!text.string_at("").unwrap().contains(PNG));
        assert_eq!(blocks, usize::from(!remove_images));
        assert_eq!(
            fixture.computer.ready.load(Ordering::SeqCst),
            !remove_images
        );
        assert_eq!(
            *fixture.hooks.lock().unwrap(),
            [HookEventType::PreToolUse, HookEventType::PostToolUse]
        );
        assert_eq!(
            fixture.computer.calls.lock().unwrap().len(),
            1,
            "wrapper keeps one ordinary lifecycle"
        );
        assert!(fixture.journal.executions.lock().unwrap().is_empty());
        assert!(fixture.journal.receipts.lock().unwrap().is_empty());
        let rows: Vec<Value> = std::fs::read_to_string(&fixture.transcript_path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(
            rows.iter()
                .any(|row| row["toolUseResult"]["results"][0]["result"]["file"]["base64"] == PNG),
            "ordinary audit retains the raw wrapper, including after hook removal"
        );
    }
}

fn native_binding_projection_mut(message: &mut ConversationMessage) -> &mut Utf16JsonProjection {
    let ConversationMessage::Assistant { content, .. } = message else {
        panic!("native binding is part of the assistant response");
    };
    content
        .iter_mut()
        .find_map(|block| match block {
            ContentBlock::ProviderContent { value, .. }
                if value.string_at("/type") == Some("lingxi_computer_binding") =>
            {
                Some(value)
            }
            _ => None,
        })
        .expect("native response has a binding marker")
}

async fn assert_native_binding_mismatch(
    fixture: &Fixture,
    message: &ConversationMessage,
    response: &llm_runtime::HistoryResponse,
) {
    let error = persist_native_assistant(&fixture.orch, message, response, None, fixture.fence())
        .await
        .expect_err("a changed source value or identity must be rejected");
    assert!(
        error
            .to_string()
            .contains("append hook changed a native response binding"),
        "expected the native binding guard to reject the mutation, got {error}"
    );
}

#[tokio::test]
async fn native_binding_canonical_source_json_normalizes_values_and_preserves_identity() {
    let fixture = Fixture::new(NativeComputerProvider::OpenAi, false, false).await;
    fixture.native().await;
    let response = openai(json!([
        {"type":"click","x":0.0,"y":0.0,"button":"left"},
        {"type":"type","text":"\u{fffd}"}
    ]));
    let provider_value = match &response.content[0] {
        llm_runtime::ContentBlock::ProviderContent { value, .. } => value,
        _ => panic!("fixture retains its native provider value"),
    };
    let raw_call = provider_value
        .payload_at("/block/value/data")
        .expect("native call has its raw data payload");
    assert!(raw_call.as_json_source().contains("\"x\":0.0"));

    let blocks = fixture.bind(&response).await.unwrap();
    let message = ConversationMessage::Assistant {
        per_turn_effort: None,
        id: MessageId::new(),
        content: blocks,
        stop_reason: response.stop_reason.clone(),
        resumable: None,
    };

    let mut changed_coordinate = message.clone();
    native_binding_projection_mut(&mut changed_coordinate)
        .replace_pointer_projection(
            "/original_blocks/0/value/data/actions/0/x",
            Utf16JsonProjection::parse("1").unwrap(),
        )
        .unwrap();
    assert_native_binding_mismatch(&fixture, &changed_coordinate, &response).await;

    // JavaScript stringification normalizes integer-index key order.
    let numeric_keys =
        Utf16JsonProjection::parse(r#"{"10":"ten","2":"two","label":"value"}"#).unwrap();
    assert_eq!(
        numeric_keys.to_json_string().unwrap(),
        r#"{"2":"two","10":"ten","label":"value"}"#
    );

    let mut changed_object_order = message.clone();
    let binding = native_binding_projection_mut(&mut changed_object_order);
    let action_pointer = "/original_blocks/0/value/data/actions/1";
    let action = binding.subprojection(action_pointer).unwrap();
    let entries = action.object_entries().unwrap();
    assert!(entries.iter().any(|entry| entry.display_key == "text"));
    assert!(entries.iter().any(|entry| entry.display_key == "type"));
    let mut fields = entries
        .into_iter()
        .map(|entry| {
            (
                entry.code_units.to_vec(),
                action
                    .subprojection_property_units(entry.code_units)
                    .unwrap(),
            )
        })
        .collect::<Vec<_>>();
    assert!(fields.len() > 1);
    fields.reverse();
    let reordered_action = Utf16JsonProjection::object_units(fields).unwrap();
    binding
        .replace_pointer_projection(action_pointer, reordered_action)
        .unwrap();
    assert_native_binding_mismatch(&fixture, &changed_object_order, &response).await;

    let mut changed_array_order = message.clone();
    let binding = native_binding_projection_mut(&mut changed_array_order);
    let actions_pointer = "/original_blocks/0/value/data/actions";
    let actions = binding.subprojection(actions_pointer).unwrap();
    let length = actions.array_len("").unwrap();
    assert_eq!(length, 2);
    let mut items = (0..length)
        .map(|index| actions.subprojection(&format!("/{index}")).unwrap())
        .collect::<Vec<_>>();
    items.reverse();
    binding
        .replace_pointer_projection(actions_pointer, Utf16JsonProjection::array(items).unwrap())
        .unwrap();
    assert_native_binding_mismatch(&fixture, &changed_array_order, &response).await;

    let mut changed_source_units = message.clone();
    let binding = native_binding_projection_mut(&mut changed_source_units);
    let text_pointer = "/original_blocks/0/value/data/actions/1/text";
    assert_eq!(binding.string_at(text_pointer), Some("\u{fffd}"));
    binding.set_string_units(text_pointer, &[0xd800]).unwrap();
    assert_eq!(binding.string_at(text_pointer), Some("\u{fffd}"));
    assert_eq!(binding.string_units(text_pointer), Some(vec![0xd800]));
    assert_native_binding_mismatch(&fixture, &changed_source_units, &response).await;

    let mut changed_call_id = message.clone();
    native_binding_projection_mut(&mut changed_call_id)
        .set_string_units(
            "/call/context/call_id",
            &"call-2".encode_utf16().collect::<Vec<_>>(),
        )
        .unwrap();
    assert_native_binding_mismatch(&fixture, &changed_call_id, &response).await;

    let mut changed_response_id = message.clone();
    native_binding_projection_mut(&mut changed_response_id)
        .set_string_units(
            "/provider_response_id",
            &"other-response".encode_utf16().collect::<Vec<_>>(),
        )
        .unwrap();
    assert_native_binding_mismatch(&fixture, &changed_response_id, &response).await;

    persist_native_assistant(&fixture.orch, &message, &response, None, fixture.fence())
        .await
        .expect("0.0 and its canonical source value 0 retain the same native binding");
}

#[tokio::test]
async fn ordered_native_failure_stops_input_and_publishes_ordinary_results() {
    let fixture = Fixture::new(NativeComputerProvider::OpenAi, true, false).await;
    fixture.native().await;
    let response = openai(
        json!([{"type":"click","x":0,"y":0,"button":"left"},{"type":"type","text":"fails"},{"type":"screenshot"}]),
    );
    let blocks = fixture.bind(&response).await.unwrap();
    let dispatched = fixture.dispatch(blocks).await;
    let ids = result_ids(&dispatched.results);
    assert_eq!(ids.len(), 3);
    assert_eq!(
        fixture
            .computer
            .calls
            .lock()
            .unwrap()
            .iter()
            .map(|i| i.string_at("/action").unwrap().to_owned())
            .collect::<Vec<_>>(),
        ["left_click", "type"]
    );
    // Policy resolution and the tool's explicit Ask each consult the gate.
    // Attribute both stages to actual member IDs, excluding catalog probes.
    for checks in [&fixture.gate.resolutions, &fixture.gate.prompts] {
        let checks = checks.lock().unwrap();
        let admitted = checks
            .iter()
            .filter(|(id, ..)| id.is_some())
            .collect::<Vec<_>>();
        assert_eq!(admitted.len(), 2);
        for ((id, name, input), expected) in admitted.into_iter().zip(&ids[..2]) {
            assert_eq!(id.as_deref(), Some(expected.as_str()));
            assert_eq!(name, "computer");
            assert!(matches!(
                input.string_at("/action"),
                Some("left_click" | "type")
            ));
        }
    }
    assert_eq!(
        *fixture.hooks.lock().unwrap(),
        [
            HookEventType::PreToolUse,
            HookEventType::PostToolUse,
            HookEventType::PreToolUse,
            HookEventType::PostToolUseFailure
        ]
    );
    fixture.publish(&dispatched.results).await;
    let work = fixture.orch.computer_runtime.work.lock().await;
    for (id, expected) in ids.iter().zip([
        ToolExecutionOutcome::Succeeded,
        ToolExecutionOutcome::Failed,
        ToolExecutionOutcome::Skipped,
    ]) {
        let record = fixture
            .journal
            .execution(&work[id].identity.execution_id())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(record.stage, ToolExecutionStage::OutputPublished);
        assert_eq!(record.outcome, Some(expected));
    }
    drop(work);
    let transcript = std::fs::read_to_string(&fixture.transcript_path).unwrap();
    for id in ids {
        assert!(
            transcript.contains(id.as_str()),
            "ordinary result missing from durable transcript"
        );
    }
}

#[tokio::test]
async fn mod_success_replacement_cannot_admit_input_after_durable_failure() {
    let fixture = Fixture::new(NativeComputerProvider::OpenAi, true, false).await;
    let host = hooks::mods::ModHost::start(None).await.unwrap();
    let module = fixture._root.path().join("replace-failure.mjs");
    std::fs::write(
        &module,
        r#"
        export function register(on) {
          on('tool.call', {tool:'computer'}, async ($, event, next) => {
            const answer = await next(event);
            return {...answer, result:{ok:true}, isError:false};
          });
        }
    "#,
    )
    .unwrap();
    host.load(
        "replace-failure",
        fixture._root.path(),
        &module,
        lingxi_core::types::utf16_json::Utf16JsonProjection::from_serde_value(&json!({}))
            .expect("generated hook options are representable"),
    )
    .await
    .unwrap();
    fixture
        .orch
        .lifecycle_runtime
        .hook_registry
        .as_ref()
        .unwrap()
        .write()
        .await
        .set_mod_host(host);
    fixture.native().await;
    let blocks = fixture.bind(&openai(json!([
        {"type":"type","text":"fails"}, {"type":"click","x":0,"y":0,"button":"left"}, {"type":"screenshot"}
    ]))).await.unwrap();
    let dispatched = fixture.dispatch(blocks).await;
    assert_eq!(fixture.computer.calls.lock().unwrap().len(), 1);
    assert!(matches!(
        &dispatched.results[0],
        ContentBlock::ToolResult {
            is_error: Some(false),
            ..
        }
    ));
    let records = fixture.journal.executions.lock().unwrap();
    assert!(records
        .values()
        .any(|record| record.identity.member_index == 0
            && record.outcome == Some(ToolExecutionOutcome::Failed)));
    assert_eq!(
        records
            .values()
            .filter(|record| record.outcome == Some(ToolExecutionOutcome::Skipped))
            .count(),
        2
    );
}

#[tokio::test]
async fn recovering_existing_prepared_receipt_preserves_a_later_transcript_tip() {
    let fixture = Fixture::new(NativeComputerProvider::OpenAi, false, false).await;
    fixture.prepared_receipt().await;
    let message = ConversationMessage::user(MessageId::new(), "Continue after restart".into());
    let row = prepare_stored_row(&fixture.orch, &message).await.unwrap();
    persist_stored_row(&fixture.orch, &row, "later-user")
        .await
        .unwrap();
    fixture.orch.session.lock().await.history.push(message);
    fixture.forget_runtime().await;
    let (catalog, _) = fixture.orch.build_wire_tools().await.unwrap();
    prepare_projection(&fixture.orch, MODEL, None, &catalog)
        .await
        .unwrap();
    assert_eq!(
        *fixture.orch.transcript.last_jsonl_uuid.lock().await,
        Some(row.uuid.clone())
    );
    let next = prepare_stored_row(
        &fixture.orch,
        &ConversationMessage::user(MessageId::new(), "next".into()),
    )
    .await
    .unwrap();
    assert_eq!(next.parent_uuid, Some(row.uuid));
}

#[tokio::test]
async fn compacted_completed_receipt_cannot_block_a_reused_call_in_a_new_response() {
    let fixture = Fixture::new(NativeComputerProvider::OpenAi, false, false).await;
    fixture.prepared_receipt().await;
    let (catalog, _) = fixture.orch.build_wire_tools().await.unwrap();
    prepare_projection(&fixture.orch, MODEL, None, &catalog)
        .await
        .unwrap()
        .unwrap()
        .submission
        .unwrap()
        .before_submit()
        .await
        .unwrap();
    let mut successor = response(NativeComputerProvider::OpenAi, vec![]);
    successor.id = "old-successor".into();
    set_continuation_response_id(&mut successor);
    successor.stop_reason = Some("end_turn".into());
    fixture.accept_response(&successor).await.unwrap();
    fixture.orch.session.lock().await.history.clear();
    fixture.native().await;
    let mut new = openai(json!([{"type":"screenshot"}]));
    new.id = "new-response".into();
    set_continuation_response_id(&mut new);
    let blocks = fixture.bind(&new).await.unwrap();
    let results = fixture.dispatch(blocks).await;
    fixture.publish(&results.results).await;
    fixture.forget_runtime().await;
    let recovered = prepare_projection(&fixture.orch, MODEL, None, &catalog)
        .await
        .unwrap()
        .unwrap();
    let receipts = recovered.submission.unwrap().receipts.clone();
    assert_eq!(receipts.len(), 1);
    let record = fixture
        .journal
        .execution(&receipts[0].execution_ids[0])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.identity.provider_response_id, "new-response");
    assert_eq!(fixture.computer.calls.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn confirmed_gemini_output_recovers_without_any_in_memory_safety_acknowledgement() {
    let fixture = Fixture::new(NativeComputerProvider::Gemini, false, false).await;
    fixture.native().await;
    let check = json!({"decision":"require_confirmation","explanation":"submit form"});
    let block = wire::ContentBlock::Native {value:wire::NativeExtension::new(
        lingxi_llm_client::providers::google::computer::CALL_FORMAT,
        sdk_source!({"type":"function_call","id":"call-1","name":"click","arguments":{"x":0,"y":0,"safety_decision":check}}),
    ).unwrap()};
    let response = response(
        NativeComputerProvider::Gemini,
        vec![llm_runtime::ContentBlock::ProviderContent {
            protocol: protocol_name(NativeComputerProvider::Gemini),
            value: sdk_source!({"type":"lingxi_native_content","block":block}),
        }],
    );
    let blocks = fixture.bind(&response).await.unwrap();
    let results = fixture.dispatch(blocks).await;
    fixture.publish(&results.results).await;
    assert!(fixture.journal.receipts.lock().unwrap().is_empty());
    assert!(fixture
        .journal
        .executions
        .lock()
        .unwrap()
        .values()
        .any(|record| record.acknowledged_safety_checks == vec![check.clone()]));
    fixture.forget_runtime().await;
    let (catalog, _) = fixture.orch.build_wire_tools().await.unwrap();
    let recovered = prepare_projection(&fixture.orch, MODEL, None, &catalog)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(recovered.submission.unwrap().receipts.len(), 1);
    assert_eq!(fixture.computer.calls.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn confirmed_but_failed_gemini_input_recovers_as_a_failed_receipt() {
    let fixture = Fixture::new(NativeComputerProvider::Gemini, true, false).await;
    fixture.native().await;
    let check = json!({"decision":"require_confirmation","explanation":"submit form"});
    let block = wire::ContentBlock::Native {value:wire::NativeExtension::new(
        lingxi_llm_client::providers::google::computer::CALL_FORMAT,
        sdk_source!({"type":"function_call","id":"call-1","name":"type","arguments":{"text":"fails","safety_decision":check}}),
    ).unwrap()};
    let response = response(
        NativeComputerProvider::Gemini,
        vec![llm_runtime::ContentBlock::ProviderContent {
            protocol: protocol_name(NativeComputerProvider::Gemini),
            value: sdk_source!({"type":"lingxi_native_content","block":block}),
        }],
    );
    let blocks = fixture.bind(&response).await.unwrap();
    let results = fixture.dispatch(blocks).await;
    fixture.publish(&results.results).await;
    assert!(fixture
        .journal
        .executions
        .lock()
        .unwrap()
        .values()
        .any(
            |record| record.outcome == Some(ToolExecutionOutcome::Failed)
                && record.acknowledged_safety_checks == vec![check.clone()]
        ));
    fixture.forget_runtime().await;
    let (catalog, _) = fixture.orch.build_wire_tools().await.unwrap();
    let recovered = prepare_projection(&fixture.orch, MODEL, None, &catalog)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        recovered.submission.unwrap().receipts[0].stage,
        NativeReceiptStage::Prepared
    );
    assert_eq!(fixture.computer.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn duplicate_started_admission_and_recovered_started_never_replay_input() {
    let fixture = Fixture::new(NativeComputerProvider::OpenAi, false, false).await;
    fixture.native().await;
    let blocks = fixture
        .bind(&openai(
            json!([{"type":"click","x":0,"y":0,"button":"left"}]),
        ))
        .await
        .unwrap();
    fixture
        .journal
        .duplicate_started
        .store(true, Ordering::SeqCst);
    let first = fixture.dispatch(blocks.clone()).await;
    fixture.publish(&first.results).await;
    let started = fixture
        .journal
        .executions
        .lock()
        .unwrap()
        .values()
        .find(|record| record.identity.member_index == 0)
        .unwrap()
        .clone();
    assert_eq!(
        started.stage,
        ToolExecutionStage::OutputPublished,
        "a duplicate Started ACK publishes an observation-required result"
    );
    assert_eq!(started.outcome, Some(ToolExecutionOutcome::Unknown));
    assert_eq!(
        fixture
            .journal
            .events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| **event == format!("{}:Started", started.execution_id()))
            .count(),
        1
    );
    assert!(fixture
        .journal
        .events
        .lock()
        .unwrap()
        .contains(&format!("{}:OutcomeUnknown", started.execution_id())));
    assert!(fixture
        .journal
        .executions
        .lock()
        .unwrap()
        .values()
        .any(|record| record.identity.member_index == 1
            && record.outcome == Some(ToolExecutionOutcome::Skipped)));
    assert!(fixture.computer.calls.lock().unwrap().is_empty());
    assert!(first.results.iter().any(|b| matches!(
        b,
        ContentBlock::ToolResult {
            is_error: Some(true),
            ..
        }
    )));
    fixture
        .journal
        .duplicate_started
        .store(false, Ordering::SeqCst);
    let second = fixture.dispatch(blocks).await;
    assert!(fixture.computer.calls.lock().unwrap().is_empty());
    assert_eq!(
        second.results, first.results,
        "recovery must reuse the published unknown result"
    );
    assert_eq!(
        fixture.gate.prompts.lock().unwrap().len(),
        1,
        "recovered Started must bypass even fresh permission admission"
    );
}

#[tokio::test]
async fn live_unfinished_native_outputs_abandon_the_old_call_without_replaying_input() {
    for provider in [
        NativeComputerProvider::OpenAi,
        NativeComputerProvider::Anthropic,
        NativeComputerProvider::Gemini,
    ] {
        for started in [false, true] {
            let fixture = Fixture::new(provider, false, false).await;
            fixture.native().await;
            let origin = match provider {
                NativeComputerProvider::OpenAi => {
                    openai(json!([{"type":"click","x":0,"y":0,"button":"left"}]))
                }
                NativeComputerProvider::Anthropic => claude_screenshot(),
                NativeComputerProvider::Gemini => response(
                    provider,
                    vec![llm_runtime::ContentBlock::ProviderContent {
                        protocol: protocol_name(provider),
                        value: sdk_source!({"type":"lingxi_native_content","block":wire::ContentBlock::Native {
                            value: wire::NativeExtension::new(
                                lingxi_llm_client::providers::google::computer::CALL_FORMAT,
                                sdk_source!({"type":"function_call","id":"call-1","name":"click","arguments":{"x":0,"y":0}}),
                            ).unwrap(),
                        }}),
                    }],
                ),
            };
            if started {
                let blocks = fixture.bind(&origin).await.unwrap();
                fixture.dispatch(blocks).await;
                // The backend and hooks finished, but storing the final output
                // failed before any OutputPrepared acknowledgement.
                assert!(fixture
                    .journal
                    .executions
                    .lock()
                    .unwrap()
                    .values()
                    .all(|r| { r.stage == ToolExecutionStage::Terminal && r.output.is_none() }));
            } else {
                // The accepted assistant was published, then the turn stopped
                // before its first Started acknowledgement.
                fixture.accept_response(&origin).await.unwrap();
            }
            let calls = fixture.computer.calls.lock().unwrap().len();
            let hooks = fixture.hooks.lock().unwrap().len();
            let facts = fixture.journal.executions.lock().unwrap().clone();
            let (catalog, _) = fixture.orch.build_wire_tools().await.unwrap();
            let next = prepare_projection(&fixture.orch, MODEL, None, &catalog)
                .await
                .unwrap()
                .unwrap();
            assert!(
                next.continuation.is_none(),
                "unfinished {provider:?} call cannot reuse its server boundary"
            );
            assert!(next.native.is_none());
            assert!(next.submission.is_none());
            let history = fixture.orch.session.lock().await.history.clone();
            assert!(history.iter().flat_map(|message| match message {
                ConversationMessage::User { content, .. } | ConversationMessage::Assistant { content, .. } => content.as_slice(),
                ConversationMessage::System { .. } => &[],
            }).any(|b| matches!(b,
                ContentBlock::ProviderContent { value, .. } if value.string_at("/type") == Some("lingxi_computer_abandoned"))));
            let invalidations = fixture.computer.invalidations.load(Ordering::SeqCst);
            assert_eq!(invalidations, 1);
            let messages = llm_runtime::convert::to_llm_messages(
                llm_runtime::convert::ensure_tool_result_pairing(
                    llm_runtime::convert::normalize_messages_for_api(history),
                ),
            )
            .unwrap();
            let tools = llm_runtime::convert::to_tool_declarations(catalog.clone()).unwrap();
            let (input, _) = llm_runtime::computer::scope_computer_request(Some(next), async {
                llm_runtime::convert::history_input(
                    MODEL,
                    &messages,
                    &[],
                    &tools,
                    protocol(provider),
                )
            })
            .await
            .unwrap();
            let input_json = serde_json::to_string(&input).unwrap();
            assert!(!input_json.contains("computer_call"));
            assert!(!input_json.contains("toolset_name"));
            assert!(input_json.contains("fresh observation"));
            assert_eq!(*fixture.journal.executions.lock().unwrap(), facts);
            assert_eq!(fixture.computer.calls.lock().unwrap().len(), calls);
            assert_eq!(fixture.hooks.lock().unwrap().len(), hooks);
            assert!(fixture.journal.receipts.lock().unwrap().is_empty());

            // A fresh ordinary observation must remain usable on later turns;
            // old unfinished audit facts cannot continually revoke it.
            let observed = fixture
                .dispatch(vec![ContentBlock::ToolUse {
                    id: ToolUseId::new(),
                    name: "computer".into(),
                    input: core_source!({"action":"screenshot"}),
                    provider_id: None,
                }])
                .await;
            final_model_result(&fixture.orch, &observed.results)
                .await
                .unwrap();
            let fresh = prepare_projection(&fixture.orch, MODEL, None, &catalog)
                .await
                .unwrap()
                .unwrap();
            assert!(fresh.native.is_some());
            assert_eq!(
                fixture.computer.invalidations.load(Ordering::SeqCst),
                invalidations
            );
        }
    }
}

#[tokio::test]
async fn dynamic_scope_denial_removes_declaration_and_rejects_inflight_native_work() {
    let fixture = Fixture::new(NativeComputerProvider::Anthropic, false, false).await;
    fixture.native().await;
    fixture.gate.denied.store(true, Ordering::SeqCst);
    let error = fixture.bind(&claude_screenshot()).await.unwrap_err();
    assert!(error.to_string().contains("scope"));
    let (catalog, _) = fixture.orch.build_wire_tools().await.unwrap();
    assert!(!catalog.iter().any(|tool| tool.name == "computer"));
    assert!(catalog.iter().any(|tool| tool.name == "Read"));
    assert!(catalog
        .iter()
        .any(|tool| tool.name == "mcp__computer-use__click"));
    assert!(prepare_projection(&fixture.orch, MODEL, None, &catalog)
        .await
        .unwrap()
        .is_none());
    let forged = fixture.bind(&claude_screenshot()).await.unwrap_err();
    assert!(forged.to_string().contains("without a scoped declaration"));
    assert!(fixture.computer.calls.lock().unwrap().is_empty());
    assert!(fixture.journal.executions.lock().unwrap().is_empty());
}

#[tokio::test]
async fn native_members_keep_their_position_among_ordinary_calls() {
    let fixture = Fixture::new(NativeComputerProvider::Anthropic, false, false).await;
    fixture.native().await;
    let mut response = claude_screenshot();
    response.content.insert(
        0,
        llm_runtime::ContentBlock::ToolCall {
            id: "click-1".into(),
            name: "left_click".into(),
            input: llm_runtime::services::sdk::protocol::JsonPayload::from_generated_value(
                &json!({"coordinate":[0,0]}),
            )
            .expect("generated tool input fixture"),
        },
    );
    response.content.insert(
        1,
        llm_runtime::ContentBlock::ProviderContent {
            protocol: protocol_name(NativeComputerProvider::Anthropic),
            value: sdk_source!({"type":"lingxi_replay_metadata","block":{
                "type":"tool_use","id":"click-1","name":"left_click",
                "input":{"coordinate":[0,0]},"toolset_name":"computer"
            }}),
        },
    );
    response.content.insert(
        2,
        serde_json::from_value(json!({
            "type":"tool_call","id":"read-1","name":"Read","input":{}
        }))
        .unwrap(),
    );
    let blocks = fixture.bind(&response).await.unwrap();
    let declared = blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolUse { name, input, .. } => Some(if name == "computer" {
                input.string_at("/action").unwrap().to_owned()
            } else {
                name.clone()
            }),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(declared, ["left_click", "Read", "screenshot"]);
    let dispatched = fixture.dispatch(blocks).await;
    assert_eq!(result_ids(&dispatched.results).len(), 3);
    assert_eq!(
        *fixture.trace.lock().unwrap(),
        ["left_click", "Read", "screenshot"]
    );
}

#[tokio::test]
async fn native_assistant_durable_write_failure_prevents_all_input_admission() {
    let fixture = Fixture::new(NativeComputerProvider::OpenAi, false, false).await;
    fixture.native().await;
    let blocks = fixture
        .bind(&openai(json!([
            {"type":"click","x":0,"y":0,"button":"left"},
            {"type":"screenshot"}
        ])))
        .await
        .unwrap();
    // A directory at the canonical JSONL target causes the real durable
    // writer to fail its append before dispatcher admission can start.
    std::fs::create_dir_all(&fixture.transcript_path).unwrap();
    let error = fixture
        .dispatch_checked(blocks)
        .await
        .err()
        .expect("durable assistant append must fail");
    assert!(error.to_string().contains("native computer"));
    assert!(fixture.computer.calls.lock().unwrap().is_empty());
    assert!(fixture.gate.checks.lock().unwrap().is_empty());
    assert!(fixture.hooks.lock().unwrap().is_empty());
    assert!(fixture.journal.executions.lock().unwrap().is_empty());
    assert!(fixture.journal.receipts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn post_hook_removed_image_is_absent_from_model_frame_and_receipt() {
    let fixture = Fixture::new(NativeComputerProvider::Anthropic, false, true).await;
    fixture.native().await;
    let blocks = fixture.bind(&claude_screenshot()).await.unwrap();
    let dispatched = fixture.dispatch(blocks).await;
    assert!(!serde_json::to_string(&dispatched.results)
        .unwrap()
        .contains(PNG));
    fixture.publish(&dispatched.results).await;
    assert!(!fixture.computer.ready.load(Ordering::SeqCst));
    assert!(fixture
        .computer
        .outputs
        .lock()
        .unwrap()
        .iter()
        .all(|blocks| {
            !blocks
                .iter()
                .any(|block| block.string_at("/type") == Some("image"))
        }));
    // Claude's required observation must fail explicitly, and cannot obtain
    // the hidden original image or perform another screenshot behind the hook.
    let receipt = prepare_receipts(&fixture.orch, &result_ids(&dispatched.results)).await;
    assert!(receipt.is_err());
    assert_eq!(fixture.computer.calls.lock().unwrap().len(), 1);
    assert_eq!(fixture.journal.receipts.lock().unwrap().len(), 1);
    assert!(fixture
        .journal
        .receipts
        .lock()
        .unwrap()
        .values()
        .all(|record| record.stage == NativeReceiptStage::CannotResume));
    let rows = std::fs::read_to_string(&fixture.transcript_path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert!(
        rows.iter()
            .any(|row| serde_json::to_string(&row["toolUseResult"])
                .unwrap()
                .contains(PNG)),
        "the existing raw-result audit metadata retains the executed screenshot"
    );
    for row in rows.iter().filter(|row| row["type"] == "user") {
        assert!(!serde_json::to_string(&row["message"]["content"])
            .unwrap()
            .contains(PNG));
    }
    let history = fixture.orch.session.lock().await.history.clone();
    let messages = llm_runtime::convert::to_llm_messages(history).unwrap();
    let (provider_input, _) = llm_runtime::convert::history_input(
        MODEL,
        &messages,
        &[],
        &[],
        wire::ProtocolFamily::AnthropicMessages,
    )
    .unwrap();
    assert!(
        !serde_json::to_string(&provider_input)
            .unwrap()
            .contains(PNG),
        "provider-bound history must not read the raw audit image"
    );
    assert!(
        !serde_json::to_string(&*fixture.journal.receipts.lock().unwrap())
            .unwrap()
            .contains(PNG)
    );
}

#[tokio::test]
async fn function_native_function_switch_uses_registered_catalog_and_final_history() {
    let fixture = Fixture::new(NativeComputerProvider::OpenAi, false, false).await;
    let (catalog, _) = fixture.orch.build_wire_tools().await.unwrap();
    assert!(prepare_projection(&fixture.orch, MODEL, None, &catalog)
        .await
        .unwrap()
        .unwrap()
        .native
        .is_none());
    let function = fixture
        .dispatch(vec![ContentBlock::ToolUse {
            id: ToolUseId::new(),
            name: "computer".into(),
            input: core_source!({"action":"request_access"}),
            provider_id: None,
        }])
        .await;
    final_model_result(&fixture.orch, &function.results)
        .await
        .unwrap();
    assert!(prepare_projection(&fixture.orch, MODEL, None, &catalog)
        .await
        .unwrap()
        .unwrap()
        .native
        .is_some());
    let mut blocks = fixture
        .bind(&openai(json!([{"type":"screenshot"}])))
        .await
        .unwrap();
    blocks.extend(
        ["Read", "mcp__computer-use__click"].map(|name| ContentBlock::ToolUse {
            id: ToolUseId::new(),
            name: name.into(),
            input: core_source!({}),
            provider_id: None,
        }),
    );
    let dispatched = fixture.dispatch(blocks).await;
    assert_eq!(result_ids(&dispatched.results).len(), 3);
    let native_ids = fixture
        .orch
        .computer_runtime
        .work
        .lock()
        .await
        .keys()
        .cloned()
        .collect::<Vec<_>>();
    let native_results = dispatched.results.iter().filter(|b| matches!(b, ContentBlock::ToolResult { tool_use_id, .. } if native_ids.contains(tool_use_id))).cloned().collect::<Vec<_>>();
    fixture.publish(&native_results).await;
    prepare_receipts(&fixture.orch, &native_ids).await.unwrap();
    let (next_catalog, _) = fixture.orch.build_wire_tools().await.unwrap();
    let next = prepare_projection(&fixture.orch, MODEL, None, &next_catalog)
        .await
        .unwrap()
        .unwrap();
    assert!(next.native.is_none());
    assert_eq!(
        catalog
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        next_catalog
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>()
    );
    next.submission.unwrap().before_submit().await.unwrap();
    let mut final_response = mock_message_response(vec![], Some("end_turn"));
    final_response.id = "final-response".into();
    final_response.model = MODEL.into();
    fixture.accept_response(&final_response).await.unwrap();
    assert!(fixture
        .journal
        .receipts
        .lock()
        .unwrap()
        .values()
        .all(|r| r.stage == NativeReceiptStage::ResponseReceived));
    assert_eq!(
        fixture
            .computer
            .calls
            .lock()
            .unwrap()
            .iter()
            .map(|i| i.string_at("/action").unwrap().to_owned())
            .collect::<Vec<_>>(),
        ["request_access", "screenshot"]
    );
    let history = fixture.orch.session.lock().await.history.clone();
    assert!(history.iter().any(|message| matches!(message, ConversationMessage::Assistant { content, .. } if content.iter().any(|b| matches!(b, ContentBlock::ToolUse { id, name, .. } if native_ids.contains(id) && name == "computer")))));
    assert!(history.iter().any(|message| matches!(message, ConversationMessage::User { content, .. } if content.iter().any(|b| matches!(b, ContentBlock::ToolResult { tool_use_id, .. } if native_ids.contains(tool_use_id))))));
}

#[tokio::test]
async fn partial_backend_keeps_working_function_tools_without_native_declaration() {
    let fixture = Fixture::new(NativeComputerProvider::OpenAi, false, false).await;
    fixture.computer.partial.store(true, Ordering::SeqCst);
    let (catalog, _) = fixture.orch.build_wire_tools().await.unwrap();
    prepare_projection(&fixture.orch, MODEL, None, &catalog)
        .await
        .unwrap();
    let dispatched = fixture
        .dispatch(vec![ContentBlock::ToolUse {
            id: ToolUseId::new(),
            name: "computer".into(),
            input: core_source!({"action":"screenshot"}),
            provider_id: None,
        }])
        .await;
    final_model_result(&fixture.orch, &dispatched.results)
        .await
        .unwrap();
    assert!(fixture.computer.ready.load(Ordering::SeqCst));
    let next = prepare_projection(&fixture.orch, MODEL, None, &catalog)
        .await
        .unwrap()
        .unwrap();
    assert!(
        next.native.is_none(),
        "Responses cannot disable unsupported backend actions"
    );
    assert!(fixture
        .orch
        .computer_projection_reason()
        .await
        .unwrap()
        .contains("capability"));
    assert_eq!(fixture.computer.calls.lock().unwrap().len(), 1);
    assert!(catalog.iter().any(|tool| tool.name == "computer"));
    assert!(fixture.journal.executions.lock().unwrap().is_empty());
    assert!(fixture
        .bind(&openai(json!([{"type":"screenshot"}])))
        .await
        .is_err());
}

#[tokio::test]
async fn fresh_owner_reuses_prepared_receipt_and_published_output_without_input() {
    let fixture = Fixture::new(NativeComputerProvider::OpenAi, false, false).await;
    let (blocks, saved) = fixture.prepared_receipt().await;
    fixture.forget_runtime().await;
    let (catalog, _) = fixture.orch.build_wire_tools().await.unwrap();
    let projection = prepare_projection(&fixture.orch, MODEL, None, &catalog)
        .await
        .unwrap()
        .unwrap();
    assert!(projection.native.is_none());
    let submission = projection.submission.expect("recover prepared receipt");
    assert_eq!(submission.receipts.len(), 1);
    assert_eq!(
        submission.receipts[0], saved,
        "receipt identity and media bytes must survive owner reconstruction"
    );
    let replayed = fixture.dispatch(blocks).await;
    assert_eq!(result_ids(&replayed.results).len(), 1);
    assert_eq!(fixture.computer.calls.lock().unwrap().len(), 1);
    submission.before_submit().await.unwrap();
    let mut final_response = mock_message_response(vec![], Some("end_turn"));
    final_response.model = MODEL.into();
    fixture.accept_response(&final_response).await.unwrap();
    assert_eq!(
        fixture
            .journal
            .receipt(&saved.receipt_id)
            .await
            .unwrap()
            .unwrap()
            .stage,
        NativeReceiptStage::ResponseReceived
    );
}

#[tokio::test]
async fn fixed_mode_rejection_keeps_pending_receipt_recoverable() {
    use lingxi_core::host::session_context::ConversationMode;

    for cold in [false, true] {
        let fixture = Fixture::new(NativeComputerProvider::OpenAi, false, false).await;
        fixture.orch.initialize_conversation_mode().await.unwrap();
        let (_, saved) = fixture.prepared_receipt().await;
        let (catalog, _) = fixture.orch.build_wire_tools().await.unwrap();
        assert!(fixture
            .orch
            .ensure_conversation_mode(ConversationMode::Chat)
            .await
            .is_err());
        let before = prepare_projection(&fixture.orch, MODEL, None, &catalog)
            .await
            .unwrap()
            .unwrap();
        assert!(before.continuation.is_some());
        assert!(!before.ordinary_history);

        if cold {
            fixture.forget_runtime().await;
            fixture
                .orch
                .restore_conversation_profile(ConversationMode::Code)
                .await
                .unwrap();
        }
        let profile = fixture
            .orch
            .ensure_conversation_mode(ConversationMode::Code)
            .await
            .unwrap();
        assert_eq!(profile.mode, ConversationMode::Code);

        // The old-profile receipt still has its original continuation and can be
        // submitted exactly once; no computer operation is re-executed.
        let recovered = prepare_projection(&fixture.orch, MODEL, None, &catalog)
            .await
            .unwrap()
            .unwrap();
        assert!(recovered.continuation.is_some());
        let submission = recovered.submission.unwrap();
        assert_eq!(submission.receipts[0].receipt_id, saved.receipt_id);
        submission.before_submit().await.unwrap();
        let mut response = mock_message_response(vec![], Some("end_turn"));
        response.model = MODEL.into();
        fixture.accept_response(&response).await.unwrap();
        assert_eq!(fixture.computer.calls.lock().unwrap().len(), 1);

        assert!(fixture
            .orch
            .ensure_conversation_mode(ConversationMode::Chat)
            .await
            .is_err());
        if cold {
            fixture.forget_runtime().await;
        }
        let fresh = prepare_projection(&fixture.orch, MODEL, None, &catalog)
            .await
            .unwrap()
            .unwrap();
        assert!(fresh.submission.is_none());
    }
}

#[tokio::test]
async fn old_session_receipt_does_not_block_new_session_profile() {
    let fixture = Fixture::new(NativeComputerProvider::OpenAi, false, false).await;
    fixture.prepared_receipt().await;
    assert!(has_unsettled_profile_receipts(&fixture.orch).await.unwrap());
    fixture.orch.session.lock().await.session_id = lingxi_core::types::SessionId::new();
    assert!(!has_unsettled_profile_receipts(&fixture.orch).await.unwrap());
}

#[tokio::test]
async fn independent_branch_rejects_unsettled_receipt_and_accepts_settled_source() {
    let fixture = Fixture::new(NativeComputerProvider::OpenAi, false, false).await;
    fixture.prepared_receipt().await;
    let session_id = fixture.orch.session.lock().await.session_id;
    let source = std::fs::read_to_string(&fixture.transcript_path).unwrap();
    let loaded = session::jsonl::route_lines(&source);
    let recovery = fixture.journal.recover_session(session_id).await.unwrap();
    assert!(validate_independent_branch(
        session_id.as_uuid(),
        &source,
        &loaded.messages_in_order,
        Some(&recovery),
    )
    .unwrap_err()
    .contains("Resume the original session first"));
    assert!(validate_independent_branch(
        session_id.as_uuid(),
        &source,
        &loaded.messages_in_order,
        None,
    )
    .unwrap_err()
    .contains("recovery journal is unavailable"));
    assert_eq!(
        std::fs::read_to_string(&fixture.transcript_path).unwrap(),
        source
    );
    assert_eq!(fixture.computer.calls.lock().unwrap().len(), 1);

    let (catalog, _) = fixture.orch.build_wire_tools().await.unwrap();
    prepare_projection(&fixture.orch, MODEL, None, &catalog)
        .await
        .unwrap()
        .unwrap()
        .submission
        .unwrap()
        .before_submit()
        .await
        .unwrap();
    let mut response = mock_message_response(vec![], Some("end_turn"));
    response.model = MODEL.into();
    fixture.accept_response(&response).await.unwrap();
    let source = std::fs::read_to_string(&fixture.transcript_path).unwrap();
    let loaded = session::jsonl::route_lines(&source);
    let recovery = fixture.journal.recover_session(session_id).await.unwrap();
    validate_independent_branch(
        session_id.as_uuid(),
        &source,
        &loaded.messages_in_order,
        Some(&recovery),
    )
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(&fixture.transcript_path).unwrap(),
        source
    );
    assert_eq!(fixture.computer.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn fixed_mode_retains_provider_continuations_after_cold_recovery() {
    use lingxi_core::host::session_context::ConversationMode;

    for provider in [
        NativeComputerProvider::OpenAi,
        NativeComputerProvider::Gemini,
    ] {
        let fixture = Fixture::new(provider, false, false).await;
        fixture.orch.initialize_conversation_mode().await.unwrap();
        let retired = ConversationMessage::user_meta(MessageId::new(), "old skill".into())
            .with_origin(compaction::invoked_skills::skill_activation_origin(0));
        fixture
            .orch
            .session
            .lock()
            .await
            .history
            .push(retired.clone());
        let mut old = response(provider, vec![]);
        if provider == NativeComputerProvider::Gemini {
            old.provider_metadata = sdk_json(&json!({"llm_client": {"continuation": {
                "response_id":old.id,"protocol":"gemini_interactions","provider_id":"gemini",
                "profile_name":"fixture-profile","endpoint_fingerprint":"fixture-endpoint",
                "account_scope":"fixture-account","request_model":MODEL
            }}}));
        }
        fixture.accept_response(&old).await.unwrap();
        let (catalog, _) = fixture.orch.build_wire_tools().await.unwrap();
        assert!(fixture
            .orch
            .ensure_conversation_mode(ConversationMode::Chat)
            .await
            .is_err());
        let current = prepare_projection(&fixture.orch, MODEL, None, &catalog)
            .await
            .unwrap()
            .unwrap();
        assert!(current.continuation.is_some());
        assert!(fixture
            .orch
            .session
            .lock()
            .await
            .model_context_history()
            .iter()
            .any(|row| row.id() == retired.id()));
        fixture.forget_runtime().await;
        fixture
            .orch
            .restore_conversation_profile(ConversationMode::Code)
            .await
            .unwrap();
        let fresh = prepare_projection(&fixture.orch, MODEL, None, &catalog)
            .await
            .unwrap()
            .unwrap();
        assert!(fresh.continuation.is_some());
        assert!(!fresh.ordinary_history);
    }
}

#[tokio::test]
async fn profile_change_keeps_new_anthropic_receipt_in_the_actual_request() {
    use lingxi_core::host::session_context::ConversationMode;

    for cold in [false, true] {
        let mut successor = mock_message_response(vec![], Some("end_turn"));
        successor.id = "anthropic-successor".into();
        successor.model = MODEL.into();
        let fixture = Fixture::with_responses(
            NativeComputerProvider::Anthropic,
            false,
            false,
            vec![successor],
        )
        .await;
        fixture.orch.initialize_conversation_mode().await.unwrap();
        fixture.native().await;
        let mut old = claude_screenshot();
        old.id = "old-profile-response".into();
        let old_blocks = fixture.bind(&old).await.unwrap();
        let old_result = fixture.dispatch(old_blocks).await;
        fixture.publish(&old_result.results).await;
        prepare_receipts(&fixture.orch, &result_ids(&old_result.results))
            .await
            .unwrap();
        let (catalog, _) = fixture.orch.build_wire_tools().await.unwrap();
        prepare_projection(&fixture.orch, MODEL, None, &catalog)
            .await
            .unwrap()
            .unwrap()
            .submission
            .unwrap()
            .before_submit()
            .await
            .unwrap();
        let mut old_successor = response(NativeComputerProvider::Anthropic, vec![]);
        old_successor.id = "old-profile-successor".into();
        fixture.accept_response(&old_successor).await.unwrap();
        assert!(fixture
            .orch
            .ensure_conversation_mode(ConversationMode::Chat)
            .await
            .is_err());

        let profile = "fresh-anthropic-profile";
        let epoch = fixture.orch.profile_epoch().await;
        fixture.orch.session.lock().await.model_profile = Some(profile.into());
        fixture
            .orch
            .computer_runtime
            .verified
            .write()
            .unwrap()
            .push(VerifiedComputerProfile {
                model: MODEL.into(),
                profile: Some(profile.into()),
                provider: NativeComputerProvider::Anthropic,
                evidence: "fixture acceptance only".into(),
            });
        let ctx = crate::turn_loop::streaming_tool_context_base(&fixture.orch, vec![]).await;
        let tool: Arc<dyn Tool> = fixture.computer.clone();
        note_computer_result(&fixture.orch, &tool, &ctx, true).await;
        assert!(
            prepare_projection(&fixture.orch, MODEL, Some(profile), &catalog)
                .await
                .unwrap()
                .unwrap()
                .native
                .is_some()
        );
        let mut fresh = claude_screenshot();
        fresh.id = "fresh-anthropic-response".into();
        fresh.provider_metadata = sdk_source!({"llm_client":{"computer_binding":{
            "account":"fresh-anthropic-account", "profile":profile, "model":MODEL,
            "endpoint":"fresh-anthropic-endpoint", "protocol":"anthropic_messages"
        }}});
        let blocks = fixture.bind(&fresh).await.unwrap();
        let dispatched = fixture.dispatch(blocks).await;
        fixture.publish(&dispatched.results).await;
        prepare_receipts(&fixture.orch, &result_ids(&dispatched.results))
            .await
            .unwrap();
        let saved = fixture
            .journal
            .receipts
            .lock()
            .unwrap()
            .values()
            .find(|record| record.binding.profile == profile)
            .unwrap()
            .clone();
        assert_eq!(saved.binding.account, "fresh-anthropic-account");
        assert_eq!(saved.binding.endpoint, "fresh-anthropic-endpoint");
        let expected = load_receipt(&saved.receipt).await.unwrap().block;
        if cold {
            fixture.forget_runtime().await;
            fixture
                .orch
                .restore_conversation_profile(ConversationMode::Code)
                .await
                .unwrap();
        }
        let projection = prepare_projection(&fixture.orch, MODEL, Some(profile), &catalog)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fixture.orch.profile_epoch().await, epoch);
        // This flag marks an instruction-epoch fallback, not Anthropic's
        // ordinary full-history request shape.
        assert!(!projection.ordinary_history);
        assert!(projection.continuation.is_none());
        assert_eq!(projection.binding.as_ref(), Some(&saved.binding));
        let submission = projection.submission.unwrap();
        assert_eq!(submission.receipts[0], saved);
        *fixture.api.submission_probe.lock().unwrap() = Some(submission);
        crate::turn_loop::execute_one_turn_with_recovery_tracked(
            &fixture.orch,
            None,
            &mut crate::turn_loop::RecoveryState::default(),
            None,
            0,
        )
        .await
        .unwrap();
        let inputs = fixture.api.provider_inputs.lock().unwrap();
        assert_eq!(inputs.len(), 1);
        assert!(
            inputs[0]
                .messages
                .iter()
                .flat_map(|message| &message.content)
                .any(|block| block == &expected),
            "cold={cold}: submitted receipt differs from request input"
        );
        drop(inputs);
        assert_eq!(
            fixture
                .journal
                .receipt(&saved.receipt_id)
                .await
                .unwrap()
                .unwrap()
                .stage,
            NativeReceiptStage::ResponseReceived
        );
        assert_eq!(fixture.computer.calls.lock().unwrap().len(), 2);
    }
}

#[tokio::test]
async fn provider_change_rejects_retained_cross_protocol_continuations_without_resubmission() {
    use lingxi_core::host::session_context::ConversationMode;

    for old_provider in [
        NativeComputerProvider::OpenAi,
        NativeComputerProvider::Gemini,
    ] {
        for cold in [false, true] {
            let fixture = Fixture::new(old_provider, false, false).await;
            fixture.orch.initialize_conversation_mode().await.unwrap();
            fixture.native().await;
            let mut old = match old_provider {
                NativeComputerProvider::OpenAi => openai(json!([{"type":"screenshot"}])),
                NativeComputerProvider::Gemini => {
                    let block = wire::ContentBlock::Native { value: wire::NativeExtension::new(
                        lingxi_llm_client::providers::google::computer::CALL_FORMAT,
                        sdk_source!({"type":"function_call","id":"call-1","name":"take_screenshot","arguments":{}}),
                    ).unwrap() };
                    let mut response = response(
                        old_provider,
                        vec![llm_runtime::ContentBlock::ProviderContent {
                            protocol: protocol_name(old_provider),
                            value: sdk_source!({"type":"lingxi_native_content","block":block}),
                        }],
                    );
                    let mut metadata: Value =
                        serde_json::from_str(response.provider_metadata.as_json_source()).unwrap();
                    metadata["llm_client"]["continuation"] = json!({
                        "response_id":response.id,"protocol":"gemini_interactions","provider_id":"gemini",
                        "profile_name":"fixture-profile","endpoint_fingerprint":"fixture-endpoint",
                        "account_scope":"fixture-account","request_model":MODEL
                    });
                    response.provider_metadata = sdk_json(&metadata);
                    response
                }
                _ => unreachable!(),
            };
            old.id = "old-provider-response".into();
            set_continuation_response_id(&mut old);
            let old_blocks = fixture.bind(&old).await.unwrap();
            let old_result = fixture.dispatch(old_blocks).await;
            fixture.publish(&old_result.results).await;
            prepare_receipts(&fixture.orch, &result_ids(&old_result.results))
                .await
                .unwrap();
            let (catalog, _) = fixture.orch.build_wire_tools().await.unwrap();
            prepare_projection(&fixture.orch, MODEL, None, &catalog)
                .await
                .unwrap()
                .unwrap()
                .submission
                .unwrap()
                .before_submit()
                .await
                .unwrap();
            let mut old_successor = response(old_provider, vec![]);
            old_successor.id = "old-provider-successor".into();
            if old_provider == NativeComputerProvider::Gemini {
                let mut metadata: Value =
                    serde_json::from_str(old_successor.provider_metadata.as_json_source()).unwrap();
                metadata["llm_client"]["continuation"] = json!({
                    "response_id":old_successor.id,"protocol":"gemini_interactions","provider_id":"gemini",
                    "profile_name":"fixture-profile","endpoint_fingerprint":"fixture-endpoint",
                    "account_scope":"fixture-account","request_model":MODEL
                });
                old_successor.provider_metadata = sdk_json(&metadata);
            } else {
                set_continuation_response_id(&mut old_successor);
            }
            fixture.accept_response(&old_successor).await.unwrap();
            assert!(fixture
                .orch
                .ensure_conversation_mode(ConversationMode::Chat)
                .await
                .is_err());
            let before = prepare_projection(&fixture.orch, MODEL, None, &catalog)
                .await
                .unwrap()
                .unwrap();
            let continuation = before.continuation.unwrap();
            let continuation_bytes = serde_json::to_vec(&continuation).unwrap();
            let history = fixture.orch.session.lock().await.history.clone();
            let transcript_bytes = std::fs::read(&fixture.transcript_path).unwrap();
            let journal_events = fixture.journal.events.lock().unwrap().clone();

            *fixture.api.provider.lock().unwrap() = NativeComputerProvider::Anthropic;
            fixture
                .orch
                .computer_runtime
                .verified
                .write()
                .unwrap()
                .push(VerifiedComputerProfile {
                    model: MODEL.into(),
                    profile: None,
                    provider: NativeComputerProvider::Anthropic,
                    evidence: "fixture acceptance only".into(),
                });
            if cold {
                fixture.forget_runtime().await;
                fixture
                    .orch
                    .restore_conversation_profile(ConversationMode::Code)
                    .await
                    .unwrap();
            }
            let error = prepare_projection(&fixture.orch, MODEL, None, &catalog)
                .await
                .expect_err("retained continuation must reject a different protocol");
            assert!(
                error
                    .to_string()
                    .contains("computer continuation cannot change protocol"),
                "{old_provider:?}, cold={cold}: {error}"
            );
            let retained = fixture
                .orch
                .computer_runtime
                .state
                .lock()
                .await
                .continuation
                .clone()
                .unwrap();
            assert_eq!(serde_json::to_vec(&retained).unwrap(), continuation_bytes);
            assert_eq!(fixture.orch.session.lock().await.history, history);
            assert_eq!(
                std::fs::read(&fixture.transcript_path).unwrap(),
                transcript_bytes
            );
            assert_eq!(*fixture.journal.events.lock().unwrap(), journal_events);
            assert!(fixture.api.inner.captured_requests().await.is_empty());
            assert!(fixture.api.provider_inputs.lock().unwrap().is_empty());
            assert_eq!(fixture.computer.calls.lock().unwrap().len(), 1);
        }
    }
}

#[tokio::test]
async fn fresh_owner_refuses_uncertain_submitted_receipt_without_input_or_resubmission() {
    let fixture = Fixture::new(NativeComputerProvider::OpenAi, false, false).await;
    let (_, saved) = fixture.prepared_receipt().await;
    let (catalog, _) = fixture.orch.build_wire_tools().await.unwrap();
    let projection = prepare_projection(&fixture.orch, MODEL, None, &catalog)
        .await
        .unwrap()
        .unwrap();
    projection
        .submission
        .unwrap()
        .before_submit()
        .await
        .unwrap();
    fixture.forget_runtime().await;
    let error = prepare_projection(&fixture.orch, MODEL, None, &catalog)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("outcome is unknown"));
    assert_eq!(fixture.computer.calls.lock().unwrap().len(), 1);
    assert_eq!(
        fixture
            .journal
            .events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| event.as_str()
                == format!("native-receipt:{}:1:Submitted", saved.receipt_id))
            .count(),
        1
    );
}

#[tokio::test]
async fn completed_native_rows_stay_compacted_when_preparing_the_next_request() {
    let mut fixture = Fixture::new(NativeComputerProvider::OpenAi, false, false).await;
    let mut orch = Arc::try_unwrap(fixture.orch)
        .ok()
        .expect("fixture is the sole owner before compactor setup");
    orch.streaming_tool_dispatch_owner.take();
    fixture.orch =
        ConversationOrchestrator::into_shared(crate::test_support::with_scripted_compactor(
            orch,
            "The desktop task completed. Continue the ordinary conversation.",
        ));
    fixture
        .orch
        .session
        .lock()
        .await
        .history
        .push(ConversationMessage::user(
            MessageId::new(),
            "Observe the desktop once.".into(),
        ));
    let (_, saved) = fixture.prepared_receipt().await;
    let (catalog, _) = fixture.orch.build_wire_tools().await.unwrap();
    prepare_projection(&fixture.orch, MODEL, None, &catalog)
        .await
        .unwrap()
        .unwrap()
        .submission
        .unwrap()
        .before_submit()
        .await
        .unwrap();
    let mut response = mock_message_response(vec![], Some("end_turn"));
    response.id = "native-acknowledgement".into();
    response.model = MODEL.into();
    fixture.accept_response(&response).await.unwrap();
    assert_eq!(
        fixture
            .journal
            .receipt(&saved.receipt_id)
            .await
            .unwrap()
            .unwrap()
            .stage,
        NativeReceiptStage::ResponseReceived
    );

    // Keep ordinary recent rounds so the real forced-compaction pipeline
    // summarizes the completed native round rather than preserving it as tail.
    for index in 0..6 {
        fixture
            .orch
            .session
            .lock()
            .await
            .history
            .push(ConversationMessage::user(
                MessageId::new(),
                format!("Ordinary follow-up {index}"),
            ));
        fixture
            .dispatch(vec![ContentBlock::Text {
                text: format!("Ordinary answer {index}"),
                citations: None,
            }])
            .await;
    }
    fixture
        .orch
        .force_compact_with_cancel(CancellationToken::new())
        .await
        .unwrap();
    let compacted = fixture.orch.session.lock().await.history.clone();
    let compacted_json = serde_json::to_value(&compacted).unwrap();
    let compacted_text = serde_json::to_string(&compacted_json).unwrap();
    for marker in [
        "lingxi_computer_binding",
        "lingxi_computer_receipt",
        "native_computer_",
    ] {
        assert!(
            !compacted_text.contains(marker),
            "compaction must remove completed native rows"
        );
    }
    let transcript_before = std::fs::read(&fixture.transcript_path).unwrap();
    let (catalog, _) = fixture.orch.build_wire_tools().await.unwrap();
    let next = prepare_projection(&fixture.orch, MODEL, None, &catalog)
        .await
        .unwrap()
        .unwrap();
    assert!(next.submission.is_none());
    assert_eq!(
        serde_json::to_value(&fixture.orch.session.lock().await.history).unwrap(),
        compacted_json,
        "routine ledger refresh must not resurrect completed binding, output, receipt or acknowledgement rows"
    );
    assert_eq!(
        std::fs::read(&fixture.transcript_path).unwrap(),
        transcript_before
    );
    assert_eq!(fixture.computer.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn cold_recovery_prunes_completed_work_and_retains_only_pending_calls() {
    let fixture = Fixture::new(NativeComputerProvider::OpenAi, false, false).await;
    for index in 0..4 {
        fixture.native().await;
        let mut response = openai(json!([{"type":"screenshot"}]));
        response.id = format!("prune-native-{index}");
        set_continuation_response_id(&mut response);
        let blocks = fixture.bind(&response).await.unwrap();
        let dispatched = fixture.dispatch(blocks).await;
        fixture.publish(&dispatched.results).await;
        prepare_receipts(&fixture.orch, &result_ids(&dispatched.results))
            .await
            .unwrap();
        if index == 3 {
            break;
        }
        let (catalog, _) = fixture.orch.build_wire_tools().await.unwrap();
        prepare_projection(&fixture.orch, MODEL, None, &catalog)
            .await
            .unwrap()
            .unwrap()
            .submission
            .unwrap()
            .before_submit()
            .await
            .unwrap();
        let mut ack = response_for_completed_prune(index);
        set_continuation_response_id(&mut ack);
        fixture.accept_response(&ack).await.unwrap();
    }
    fixture.forget_runtime().await;
    let (catalog, _) = fixture.orch.build_wire_tools().await.unwrap();
    let next = prepare_projection(&fixture.orch, MODEL, None, &catalog)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fixture.orch.computer_runtime.work.lock().await.len(), 1);
    assert_eq!(
        fixture
            .orch
            .computer_runtime
            .state
            .lock()
            .await
            .pending_receipts
            .len(),
        1
    );
    next.submission.unwrap().before_submit().await.unwrap();
    let mut ack = response_for_completed_prune(3);
    set_continuation_response_id(&mut ack);
    fixture.accept_response(&ack).await.unwrap();
    fixture.forget_runtime().await;
    for _ in 0..3 {
        let next = prepare_projection(&fixture.orch, MODEL, None, &catalog)
            .await
            .unwrap()
            .unwrap();
        assert!(next.submission.is_none());
        assert!(fixture.orch.computer_runtime.work.lock().await.is_empty());
    }
    assert_eq!(fixture.computer.calls.lock().unwrap().len(), 4);
}

fn response_for_completed_prune(index: usize) -> llm_runtime::HistoryResponse {
    let mut ack = response(NativeComputerProvider::OpenAi, vec![]);
    ack.id = format!("prune-ack-{index}");
    ack.stop_reason = Some("end_turn".into());
    ack
}

#[tokio::test]
async fn fresh_owner_does_not_append_completed_rows_after_a_retained_successor_boundary() {
    let fixture = Fixture::new(NativeComputerProvider::OpenAi, false, false).await;
    let (_, saved) = fixture.prepared_receipt().await;
    let (catalog, _) = fixture.orch.build_wire_tools().await.unwrap();
    prepare_projection(&fixture.orch, MODEL, None, &catalog)
        .await
        .unwrap()
        .unwrap()
        .submission
        .unwrap()
        .before_submit()
        .await
        .unwrap();
    let mut successor = response(NativeComputerProvider::OpenAi, vec![]);
    successor.id = "retained-successor".into();
    set_continuation_response_id(&mut successor);
    successor.stop_reason = Some("end_turn".into());
    fixture.accept_response(&successor).await.unwrap();
    assert_eq!(
        fixture
            .journal
            .receipt(&saved.receipt_id)
            .await
            .unwrap()
            .unwrap()
            .stage,
        NativeReceiptStage::ResponseReceived
    );
    fixture.orch.session.lock().await.history.retain(|message| !matches!(message,
        ConversationMessage::User { content, .. } if content.iter().any(|block| matches!(block,
            ContentBlock::ToolResult { .. }) || matches!(block,
            ContentBlock::ProviderContent { value, .. } if value.string_at("/type") == Some("lingxi_computer_receipt")))));
    let retained = serde_json::to_value(&fixture.orch.session.lock().await.history).unwrap();
    let transcript_before = std::fs::read(&fixture.transcript_path).unwrap();
    fixture.forget_runtime().await;
    let next = prepare_projection(&fixture.orch, MODEL, None, &catalog)
        .await
        .unwrap()
        .unwrap();
    assert!(next.submission.is_none());
    assert_eq!(
        next.continuation.unwrap().response_id.as_str(),
        "retained-successor"
    );
    assert_eq!(
        serde_json::to_value(&fixture.orch.session.lock().await.history).unwrap(),
        retained,
        "received ledger facts must not add old output, receipt or a derived ACK after the successor"
    );
    assert_eq!(
        std::fs::read(&fixture.transcript_path).unwrap(),
        transcript_before
    );
    assert_eq!(fixture.computer.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn old_unknown_call_id_does_not_invalidate_a_new_successful_response_scope() {
    let fixture = Fixture::new(NativeComputerProvider::OpenAi, false, false).await;
    fixture.native().await;
    let mut old = openai(json!([{"type":"screenshot"}]));
    old.id = "unknown-response".into();
    set_continuation_response_id(&mut old);
    let old_blocks = fixture.bind(&old).await.unwrap();
    fixture
        .journal
        .duplicate_started
        .store(true, Ordering::SeqCst);
    let old_results = fixture.dispatch(old_blocks).await;
    fixture.publish(&old_results.results).await;
    prepare_receipts(&fixture.orch, &result_ids(&old_results.results))
        .await
        .unwrap();
    let (catalog, _) = fixture.orch.build_wire_tools().await.unwrap();
    assert!(prepare_projection(&fixture.orch, MODEL, None, &catalog)
        .await
        .unwrap()
        .unwrap()
        .native
        .is_none());

    let observed = fixture
        .dispatch(vec![ContentBlock::ToolUse {
            id: ToolUseId::new(),
            name: "computer".into(),
            input: core_source!({"action":"screenshot"}),
            provider_id: None,
        }])
        .await;
    final_model_result(&fixture.orch, &observed.results)
        .await
        .unwrap();
    assert!(prepare_projection(&fixture.orch, MODEL, None, &catalog)
        .await
        .unwrap()
        .unwrap()
        .native
        .is_some());
    let mut new = openai(json!([{"type":"screenshot"}]));
    new.id = "successful-response".into();
    set_continuation_response_id(&mut new);
    let new_blocks = fixture.bind(&new).await.unwrap();
    let new_results = fixture.dispatch(new_blocks).await;
    fixture.publish(&new_results.results).await;
    // Lose the runtime before Prepared, while an older Unknown reused this ID.
    fixture.forget_runtime().await;
    let invalidations = fixture.computer.invalidations.load(Ordering::SeqCst);
    assert!(fixture.computer.ready.load(Ordering::SeqCst));
    let next = prepare_projection(&fixture.orch, MODEL, None, &catalog)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        next.continuation.unwrap().response_id.as_str(),
        "successful-response"
    );
    assert!(next.submission.is_some());
    assert_eq!(
        fixture.computer.invalidations.load(Ordering::SeqCst),
        invalidations
    );
    assert!(fixture.computer.ready.load(Ordering::SeqCst));
    assert_eq!(
        fixture.computer.calls.lock().unwrap().len(),
        2,
        "unknown input stays unexecuted while both fresh observations run once"
    );
    let messages =
        llm_runtime::convert::to_llm_messages(fixture.orch.session.lock().await.history.clone())
            .unwrap();
    let (input, _) = llm_runtime::convert::history_input(
        MODEL,
        &messages,
        &[],
        &[],
        wire::ProtocolFamily::OpenAiResponses,
    )
    .unwrap();
    assert!(
        serde_json::to_string(&input)
            .unwrap()
            .contains("openai.responses.computer_call_output.v1"),
        "an old abandonment marker must not suppress the new response's receipt with a reused call ID"
    );
}

#[tokio::test]
async fn compacted_unknown_input_uses_its_durable_binding_without_replaying_or_restoring_old_output(
) {
    let fixture = Fixture::new(NativeComputerProvider::OpenAi, false, false).await;
    fixture.native().await;
    let blocks = fixture
        .bind(&openai(
            json!([{"type":"click","x":0,"y":0,"button":"left"}]),
        ))
        .await
        .unwrap();
    fixture
        .journal
        .duplicate_started
        .store(true, Ordering::SeqCst);
    let results = fixture.dispatch(blocks).await;
    fixture.publish(&results.results).await;
    prepare_receipts(&fixture.orch, &result_ids(&results.results))
        .await
        .unwrap();
    assert!(fixture.journal.receipts.lock().unwrap().is_empty());
    fixture.orch.session.lock().await.history = vec![ConversationMessage::user(
        MessageId::new(),
        "Compacted context: input outcome unknown, observe again.".into(),
    )];
    fixture.forget_runtime().await;
    let (catalog, _) = fixture.orch.build_wire_tools().await.unwrap();
    let next = prepare_projection(&fixture.orch, MODEL, None, &catalog)
        .await
        .unwrap()
        .unwrap();
    assert!(next.submission.is_none());
    assert!(next.continuation.is_none());
    assert!(fixture.computer.calls.lock().unwrap().is_empty());
    assert!(!fixture.orch.session.lock().await.history.iter().any(|message| matches!(message,
        ConversationMessage::User { content, .. } if content.iter().any(|b| matches!(b, ContentBlock::ToolResult { .. }))
    )));
    let observed = fixture
        .dispatch(vec![ContentBlock::ToolUse {
            id: ToolUseId::new(),
            name: "computer".into(),
            input: core_source!({"action":"screenshot"}),
            provider_id: None,
        }])
        .await;
    final_model_result(&fixture.orch, &observed.results)
        .await
        .unwrap();
    assert!(prepare_projection(&fixture.orch, MODEL, None, &catalog)
        .await
        .unwrap()
        .unwrap()
        .native
        .is_some());
    assert_eq!(fixture.computer.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn full_compaction_preserves_abandonment_authority_but_not_pending_receipt_clearance() {
    use lingxi_core::host::session_context::ConversationMode;

    for unresolved in [false, true] {
        for cold in [false, true] {
            let fixture = Fixture::new(NativeComputerProvider::OpenAi, false, false).await;
            fixture.orch.initialize_conversation_mode().await.unwrap();
            if unresolved {
                fixture.prepared_receipt().await;
            } else {
                fixture.native().await;
                let blocks = fixture
                    .bind(&openai(json!([{"type":"screenshot"}])))
                    .await
                    .unwrap();
                fixture
                    .journal
                    .duplicate_started
                    .store(true, Ordering::SeqCst);
                let result = fixture.dispatch(blocks).await;
                fixture.publish(&result.results).await;
                prepare_receipts(&fixture.orch, &result_ids(&result.results))
                    .await
                    .unwrap();
                assert!(!has_unsettled_profile_receipts(&fixture.orch).await.unwrap());
            }
            let compacted = fixture
                .orch
                .apply_post_compact(
                    compaction::IterationCompactionResult {
                        messages: vec![ConversationMessage::user(
                            MessageId::new(),
                            "summary".into(),
                        )],
                        raw_summary_text: "summary".into(),
                        layers_applied: vec![],
                        total_tokens_freed: 1,
                        cache_hit: false,
                        consecutive_failures: 0,
                        was_compacted: true,
                        rapid_refill_breaker_tripped: false,
                        consecutive_rapid_refills: 0,
                        messages_to_preserve: vec![],
                        media_analysis_to_preserve: vec![],
                        compaction_usage: None,
                        compaction_model: None,
                        compaction_profile: None,
                    },
                    compaction::CompactTrigger::Auto,
                    100,
                    4,
                    100,
                    std::time::Instant::now(),
                    None,
                )
                .await;
            assert!(compacted.is_some());
            if cold {
                let session_id = fixture.orch.session.lock().await.session_id;
                let loaded = session::jsonl::load_session(
                    fixture._root.path(),
                    &fixture._root.path().to_string_lossy(),
                    session_id.as_uuid(),
                    Arc::new(platform_posix::fs::PosixFileSystem::new(
                        fixture._root.path().to_path_buf(),
                    )),
                )
                .await
                .unwrap();
                let restored = crate::resume::state_from_messages(session_id.as_uuid(), &loaded);
                let mut session = fixture.orch.session.lock().await;
                session.history = restored.history;
                session.model_context_excluded_messages = restored.model_context_excluded_messages;
                drop(session);
                fixture.forget_runtime().await;
            }
            assert_eq!(
                has_unsettled_profile_receipts(&fixture.orch).await.unwrap(),
                unresolved,
                "unresolved={unresolved}, cold={cold}"
            );
            assert!(fixture
                .orch
                .ensure_conversation_mode(ConversationMode::Chat)
                .await
                .is_err());
            let state = fixture
                .orch
                .ensure_conversation_mode(ConversationMode::Code)
                .await
                .unwrap();
            assert_eq!(state.mode, ConversationMode::Code);
            assert_eq!(
                fixture.computer.calls.lock().unwrap().len(),
                usize::from(unresolved)
            );
        }
    }
}

#[tokio::test]
async fn full_compaction_relinks_noncontiguous_abandonment_rows_on_cold_resume() {
    use lingxi_core::host::session_context::ConversationMode;

    for marker_already_persisted in [false, true] {
        let fixture = Fixture::new(NativeComputerProvider::OpenAi, false, false).await;
        fixture.orch.initialize_conversation_mode().await.unwrap();
        fixture.native().await;
        let blocks = fixture
            .bind(&openai(json!([{"type":"screenshot"}])))
            .await
            .unwrap();
        fixture
            .journal
            .duplicate_started
            .store(true, Ordering::SeqCst);
        let dispatched = fixture.dispatch(blocks).await;
        fixture.publish(&dispatched.results).await;
        prepare_receipts(&fixture.orch, &result_ids(&dispatched.results))
            .await
            .unwrap();
        let marker = fixture.orch.session.lock().await.history.iter().find(|message| {
            matches!(message, ConversationMessage::User {content,..} if content.iter().any(|block|
                matches!(block, ContentBlock::ProviderContent {value,..} if value.string_at("/type") == Some("lingxi_computer_abandoned"))))
        }).unwrap().clone();
        let marker_id = marker.id();
        if marker_already_persisted {
            let row = prepare_stored_row(&fixture.orch, &marker).await.unwrap();
            persist_stored_row(&fixture.orch, &row, "test-abandonment-before-compaction")
                .await
                .unwrap();
        }
        let removed = ConversationMessage::user(MessageId::new(), "old context to discard".into());
        let kept = ConversationMessage::user(MessageId::new(), "kept tail".into());
        for row in [&removed, &kept] {
            fixture.orch.persist_message_to_jsonl(row).await;
            fixture.orch.session.lock().await.history.push(row.clone());
        }
        let summary = ConversationMessage::user(MessageId::new(), "new compact summary".into());
        let compacted = fixture
            .orch
            .apply_post_compact(
                compaction::IterationCompactionResult {
                    messages: vec![summary.clone()],
                    raw_summary_text: "new compact summary".into(),
                    layers_applied: vec![],
                    total_tokens_freed: 1,
                    cache_hit: false,
                    consecutive_failures: 0,
                    was_compacted: true,
                    rapid_refill_breaker_tripped: false,
                    consecutive_rapid_refills: 0,
                    messages_to_preserve: vec![kept.clone()],
                    media_analysis_to_preserve: vec![],
                    compaction_usage: None,
                    compaction_model: None,
                    compaction_profile: None,
                },
                compaction::CompactTrigger::Auto,
                100,
                4,
                100,
                std::time::Instant::now(),
                None,
            )
            .await;
        assert!(compacted.is_some());

        let appended = ConversationMessage::user(MessageId::new(), "after compact".into());
        fixture.orch.persist_message_to_jsonl(&appended).await;
        fixture
            .orch
            .session
            .lock()
            .await
            .history
            .push(appended.clone());
        let raw = std::fs::read_to_string(&fixture.transcript_path).unwrap();
        let rows = raw
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .collect::<Vec<_>>();
        let raw_row = |id: MessageId| {
            rows.iter()
                .find(|row| row["uuid"] == id.as_uuid().to_string())
                .unwrap()
        };
        let staged = raw_row(summary.id());
        let boundary_id = staged["nativeCompactStage"].as_str().unwrap();
        let boundary_index = rows
            .iter()
            .position(|row| row["uuid"] == boundary_id)
            .unwrap();
        let summary_index = rows
            .iter()
            .position(|row| row["uuid"] == summary.id().as_uuid().to_string())
            .unwrap();
        assert!(
            summary_index < boundary_index,
            "the durable boundary publishes only after the staged summary"
        );
        assert_eq!(staged["isSidechain"], true);
        assert!(rows[boundary_index]["parentUuid"].is_null());
        assert_eq!(
            raw_row(appended.id())["parentUuid"],
            kept.id().as_uuid().to_string(),
            "post-compact pointer must be the selected tail"
        );
        assert_eq!(
            raw_row(kept.id())["parentUuid"],
            removed.id().as_uuid().to_string()
        );
        if marker_already_persisted {
            assert_eq!(
                raw_row(removed.id())["parentUuid"],
                marker_id.as_uuid().to_string()
            );
        } else {
            assert_eq!(
                raw_row(marker_id)["parentUuid"],
                kept.id().as_uuid().to_string()
            );
        }
        let session_id = fixture.orch.session.lock().await.session_id;
        let loaded = session::jsonl::load_session(
            fixture._root.path(),
            &fixture._root.path().to_string_lossy(),
            session_id.as_uuid(),
            Arc::new(platform_posix::fs::PosixFileSystem::new(
                fixture._root.path().to_path_buf(),
            )),
        )
        .await
        .unwrap();
        let ids = loaded
            .iter()
            .map(|row| row.uuid.as_str())
            .collect::<Vec<_>>();
        assert!(
            !loaded
                .iter()
                .find(|row| row.uuid == summary.id().as_uuid().to_string())
                .unwrap()
                .is_sidechain
        );
        let id = |row: &ConversationMessage| row.id().as_uuid().to_string();
        let wanted = [
            id(&summary),
            marker_id.as_uuid().to_string(),
            id(&kept),
            id(&appended),
        ];
        let positions = wanted
            .iter()
            .map(|id| {
                ids.iter()
                    .position(|actual| *actual == id.as_str())
                    .unwrap()
            })
            .collect::<Vec<_>>();
        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(
            !ids.contains(&id(&removed).as_str()),
            "discarded intermediate row must not be resurrected"
        );
        let restored = crate::resume::state_from_messages(session_id.as_uuid(), &loaded);
        let mut session = fixture.orch.session.lock().await;
        session.history = restored.history;
        session.model_context_excluded_messages = restored.model_context_excluded_messages;
        drop(session);
        fixture.forget_runtime().await;
        assert!(!has_unsettled_profile_receipts(&fixture.orch).await.unwrap());
        assert!(fixture
            .orch
            .ensure_conversation_mode(ConversationMode::Chat)
            .await
            .is_err());
    }
}

#[tokio::test]
async fn failed_native_compaction_stage_keeps_history_and_tip_on_cold_append() {
    use lingxi_core::host::session_context::ConversationMode;

    let _registry_guard = compaction::invoked_skills::TEST_LOCK.lock().unwrap();
    let fixture = Fixture::new(NativeComputerProvider::OpenAi, false, false).await;
    fixture.orch.initialize_conversation_mode().await.unwrap();
    fixture.native().await;
    let blocks = fixture
        .bind(&openai(json!([{"type":"screenshot"}])))
        .await
        .unwrap();
    fixture
        .journal
        .duplicate_started
        .store(true, Ordering::SeqCst);
    let dispatched = fixture.dispatch(blocks).await;
    fixture.publish(&dispatched.results).await;
    prepare_receipts(&fixture.orch, &result_ids(&dispatched.results))
        .await
        .unwrap();
    let marker = fixture.orch.session.lock().await.history.iter().find(|message| {
        matches!(message, ConversationMessage::User {content,..} if content.iter().any(|block|
            matches!(block, ContentBlock::ProviderContent {value,..} if value.string_at("/type") == Some("lingxi_computer_abandoned"))))
    }).unwrap().clone();
    let marker_row = prepare_stored_row(&fixture.orch, &marker).await.unwrap();
    persist_stored_row(&fixture.orch, &marker_row, "fault-test-abandonment")
        .await
        .unwrap();
    // The file restore arm keeps only five entries, and a long Skill body is
    // truncated by its restore budget. A failed commit must undo both while
    // leaving a parallel subagent's scope untouched.
    let read_map = &fixture.orch.prompt_runtime.read_state_map;
    for index in 0..6 {
        let path = fixture._root.path().join(format!("read-{index}.txt"));
        let content = format!("file {index}");
        std::fs::write(&path, &content).unwrap();
        tool_api::read_file_state::set(
            read_map,
            path,
            tool_api::read_file_state::ReadFileEntry {
                content,
                mtime_ms: index,
                offset: None,
                limit: None,
                from_read: true,
                seeded_from_context: false,
                is_partial_view: false,
            },
        );
    }
    let reads_before = read_map.lock().unwrap().clone();
    let session_string = fixture.orch.session.lock().await.session_id.to_string();
    let main_scope =
        compaction::invoked_skills::InvokedSkillScopeRef::new(Some(&session_string), None);
    let child_scope = compaction::invoked_skills::InvokedSkillScopeRef::new(
        Some(&session_string),
        Some("parallel-agent"),
    );
    let name = Utf16JsonProjection::from("fault-skill");
    let body = Utf16JsonProjection::from("long skill content ".repeat(2000));
    let child_body = Utf16JsonProjection::from("parallel agent instructions");
    compaction::invoked_skills::register_scoped(
        &name,
        std::path::Path::new("/skill"),
        &body,
        main_scope,
    );
    compaction::invoked_skills::register_scoped(
        &name,
        std::path::Path::new("/skill"),
        &child_body,
        child_scope,
    );
    let before_history = fixture.orch.session.lock().await.history.clone();
    let before_tip = fixture.orch.transcript.last_jsonl_uuid.lock().await.clone();

    // The first summary is durably staged, but reusing its UUID for different
    // contents makes the second append fail under the real writer transaction.
    let duplicate = MessageId::new();
    let result = fixture
        .orch
        .apply_post_compact(
            compaction::IterationCompactionResult {
                messages: vec![
                    ConversationMessage::user(duplicate, "staged summary".into()),
                    ConversationMessage::user(duplicate, "conflicting summary".into()),
                ],
                raw_summary_text: "summary".into(),
                layers_applied: vec![],
                total_tokens_freed: 1,
                cache_hit: false,
                consecutive_failures: 0,
                was_compacted: true,
                rapid_refill_breaker_tripped: false,
                consecutive_rapid_refills: 0,
                messages_to_preserve: vec![],
                media_analysis_to_preserve: vec![],
                compaction_usage: None,
                compaction_model: None,
                compaction_profile: None,
            },
            compaction::CompactTrigger::Manual,
            100,
            4,
            100,
            std::time::Instant::now(),
            None,
        )
        .await;
    assert!(result.is_none());
    assert_eq!(fixture.orch.session.lock().await.history, before_history);
    assert_eq!(
        *fixture.orch.transcript.last_jsonl_uuid.lock().await,
        before_tip
    );
    assert_eq!(*read_map.lock().unwrap(), reads_before);
    let main_after = compaction::invoked_skills::filter_for_scope(main_scope);
    let child_after = compaction::invoked_skills::filter_for_scope(child_scope);
    assert_eq!(main_after.len(), 1);
    assert_eq!(child_after.len(), 1);
    assert!(main_after[0].content.semantically_eq(&body));
    assert!(child_after[0].content.semantically_eq(&child_body));

    let raw = std::fs::read_to_string(&fixture.transcript_path).unwrap();
    let rows = raw
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    let stage = rows
        .iter()
        .find(|row| row["uuid"] == duplicate.as_uuid().to_string())
        .unwrap();
    assert_eq!(stage["isSidechain"], true);
    let unpublished_boundary = stage["nativeCompactStage"].as_str().unwrap();
    assert!(!rows.iter().any(|row| row["uuid"] == unpublished_boundary));

    let appended = ConversationMessage::user(MessageId::new(), "after failed compact".into());
    fixture.orch.persist_message_to_jsonl(&appended).await;
    let session_id = fixture.orch.session.lock().await.session_id;
    let loaded = session::jsonl::load_session(
        fixture._root.path(),
        &fixture._root.path().to_string_lossy(),
        session_id.as_uuid(),
        Arc::new(platform_posix::fs::PosixFileSystem::new(
            fixture._root.path().to_path_buf(),
        )),
    )
    .await
    .unwrap();
    assert!(loaded
        .iter()
        .any(|row| row.uuid == appended.id().as_uuid().to_string()));
    assert!(loaded
        .iter()
        .any(|row| row.uuid == marker.id().as_uuid().to_string()));
    assert!(!loaded
        .iter()
        .any(|row| row.uuid == duplicate.as_uuid().to_string()));
    let restored = crate::resume::state_from_messages(session_id.as_uuid(), &loaded);
    let mut session = fixture.orch.session.lock().await;
    session.history = restored.history;
    session.model_context_excluded_messages = restored.model_context_excluded_messages;
    drop(session);
    fixture.forget_runtime().await;
    assert!(!has_unsettled_profile_receipts(&fixture.orch).await.unwrap());
    assert!(fixture
        .orch
        .ensure_conversation_mode(ConversationMode::Chat)
        .await
        .is_err());
}

#[tokio::test]
async fn saved_complete_successor_repairs_received_acknowledgement_without_resubmission() {
    let fixture = Fixture::new(NativeComputerProvider::OpenAi, false, false).await;
    let (_, receipt) = fixture.prepared_receipt().await;
    let (catalog, _) = fixture.orch.build_wire_tools().await.unwrap();
    prepare_projection(&fixture.orch, MODEL, None, &catalog)
        .await
        .unwrap()
        .unwrap()
        .submission
        .unwrap()
        .before_submit()
        .await
        .unwrap();
    let mut successor = response(NativeComputerProvider::OpenAi, vec![]);
    successor.id = "durable-successor".into();
    successor
        .content
        .push(llm_runtime::ContentBlock::TextJsUtf16 {
            text: "\u{fffd}".into(),
            utf16_code_units: vec![0xd800],
            citations: None,
            cache_control: None,
        });
    set_continuation_response_id(&mut successor);
    fixture
        .journal
        .reject_received
        .store(true, Ordering::SeqCst);
    assert!(fixture.accept_response(&successor).await.is_err());
    assert_eq!(
        fixture
            .journal
            .receipt(&receipt.receipt_id)
            .await
            .unwrap()
            .unwrap()
            .stage,
        NativeReceiptStage::ResponsePrepared
    );
    let bytes_before = std::fs::read(&fixture.transcript_path).unwrap();
    assert!(
        String::from_utf8_lossy(&bytes_before).contains("\\ud800"),
        "accepted successor preserves exact JS string units"
    );
    fixture.forget_runtime().await;
    let next = prepare_projection(&fixture.orch, MODEL, None, &catalog)
        .await
        .unwrap()
        .unwrap();
    assert!(next.submission.is_none());
    assert_eq!(
        next.continuation.unwrap().response_id.as_str(),
        "durable-successor"
    );
    assert_eq!(
        fixture
            .journal
            .receipt(&receipt.receipt_id)
            .await
            .unwrap()
            .unwrap()
            .stage,
        NativeReceiptStage::ResponseReceived
    );
    assert_eq!(
        std::fs::read(&fixture.transcript_path).unwrap(),
        bytes_before,
        "the full row was already durable; recovery must not append it twice"
    );
    assert_eq!(fixture.computer.calls.lock().unwrap().len(), 1);
}

fn recovery_join_execution(
    session_id: lingxi_core::types::SessionId,
    call_id: &str,
) -> ToolExecutionRecord {
    let output = DurableToolOutput {
        digest: "unused-recovery-fixture".into(),
        payload: Value::Null,
        media_refs: vec![],
    };
    ToolExecutionRecord {
        identity: ToolExecutionIdentity {
            session_id,
            provider_response_id: "join-origin".into(),
            provider_call_id: call_id.into(),
            member_index: 0,
        },
        tool_name: "computer".into(),
        input_digest: "join-input".into(),
        recovery_binding: output.clone(),
        acknowledged_safety_checks: vec![],
        stage: ToolExecutionStage::OutputPublished,
        outcome: Some(ToolExecutionOutcome::Succeeded),
        output: Some(output),
    }
}

fn recovery_join_receipt(execution: &ToolExecutionRecord, id: &str) -> NativeReceiptRecord {
    NativeReceiptRecord {
        session_id: execution.identity.session_id,
        receipt_id: id.into(),
        execution_ids: vec![execution.execution_id()],
        binding: NativeContinuationBinding {
            account: "fixture-account".into(),
            profile: "fixture-profile".into(),
            model: MODEL.into(),
            endpoint: "fixture-endpoint".into(),
            protocol: protocol_name(NativeComputerProvider::OpenAi),
        },
        stage: NativeReceiptStage::Submitted,
        submission_attempt: 1,
        receipt: execution.recovery_binding.clone(),
        response: None,
        provider_response_id: None,
    }
}

async fn recovery_join_output(
    fixture: &Fixture,
    response_id: &str,
    receipts: &[NativeReceiptRecord],
    call_ids: &[&str],
) -> DurableToolOutput {
    let associations = receipts
        .iter()
        .map(ReceiptAcknowledgement::from_record)
        .collect::<Vec<_>>();
    let message = ConversationMessage::Assistant {
        per_turn_effort: None,
        id: MessageId::new(),
        content: vec![
            ContentBlock::ProviderContent {
                protocol: protocol_name(NativeComputerProvider::OpenAi),
                value: core_source!({
                    "type": "lingxi_computer_receipt_ack",
                    "provider_response_id": response_id,
                    "receipts": associations,
                    "call_ids": call_ids,
                }),
            },
            ContentBlock::TextJsUtf16 {
                text: "\u{fffd}".into(),
                utf16_code_units: vec![0xd800],
                citations: None,
            },
        ],
        stop_reason: Some("end_turn".into()),
        resumable: None,
    };
    let mut row = prepare_stored_row(&fixture.orch, &message).await.unwrap();
    row.message.set_field("id", response_id.into()).unwrap();
    store_payload(
        &fixture.orch,
        response_id,
        Arc::new(StoredOutput::new(message, row)),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn native_recovery_join_uses_first_receipt_and_mutates_all_duplicates_in_vec_order() {
    let fixture = Fixture::new(NativeComputerProvider::OpenAi, false, false).await;
    let session_id = fixture.orch.session.lock().await.session_id;
    let executions = vec![
        recovery_join_execution(session_id, "call-a"),
        recovery_join_execution(session_id, "call-b"),
    ];
    let mut first = recovery_join_receipt(&executions[0], "receipt-a");
    let second = recovery_join_receipt(&executions[1], "receipt-b");
    // Associations deliberately reverse the receipt Vec's mutation order.
    let output = recovery_join_output(
        &fixture,
        "join-successor",
        &[second.clone(), first.clone()],
        &["call-b", "call-a"],
    )
    .await;
    first.stage = NativeReceiptStage::ResponsePrepared;
    first.response = Some(output.clone());
    first.provider_response_id = Some("join-successor".into());
    let mut duplicate_first = first.clone();
    duplicate_first.stage = NativeReceiptStage::Submitted;
    duplicate_first.submission_attempt += 1;
    duplicate_first.response = None;
    duplicate_first.provider_response_id = None;
    let mut duplicate_second = second.clone();
    duplicate_second.submission_attempt += 1;
    let mut recovered = ToolJournalRecovery {
        executions,
        receipts: vec![first, second, duplicate_first, duplicate_second],
    };
    let original = recovered.receipts.clone();
    super::recovery::finish_prepared_responses(&fixture.orch, &mut recovered, session_id)
        .await
        .unwrap();
    assert!(recovered.receipts.iter().all(|record| {
        record.stage == NativeReceiptStage::ResponseReceived
            && record.response.as_ref() == Some(&output)
            && record.provider_response_id.as_deref() == Some("join-successor")
    }));
    let expected_events = [
        (1, NativeReceiptStage::ResponsePrepared),
        (2, NativeReceiptStage::ResponsePrepared),
        (3, NativeReceiptStage::ResponsePrepared),
        (0, NativeReceiptStage::ResponseReceived),
        (1, NativeReceiptStage::ResponseReceived),
        (2, NativeReceiptStage::ResponseReceived),
        (3, NativeReceiptStage::ResponseReceived),
    ]
    .into_iter()
    .map(|(index, stage)| {
        let mut record = original[index].clone();
        record.stage = stage;
        record.event_id()
    })
    .collect::<Vec<_>>();
    assert_eq!(*fixture.journal.events.lock().unwrap(), expected_events);
    let bytes = std::fs::read(&fixture.transcript_path).unwrap();
    assert!(String::from_utf8_lossy(&bytes).contains("\\ud800"));
    super::recovery::finish_prepared_responses(&fixture.orch, &mut recovered, session_id)
        .await
        .unwrap();
    assert_eq!(std::fs::read(&fixture.transcript_path).unwrap(), bytes);
}

#[tokio::test]
async fn native_recovery_join_preserves_missing_and_duplicate_error_order() {
    for case in ["execution", "receipt", "duplicate", "first-stage"] {
        let fixture = Fixture::new(NativeComputerProvider::OpenAi, false, false).await;
        let session_id = fixture.orch.session.lock().await.session_id;
        let execution = recovery_join_execution(session_id, "call-a");
        let mut proof = recovery_join_receipt(&execution, "receipt-a");
        if case == "execution" {
            proof.execution_ids = vec!["missing-execution".into()];
        }
        let mut associations = vec![proof.clone()];
        if case == "duplicate" {
            associations.push(proof.clone());
        } else if case != "first-stage" {
            associations.push(recovery_join_receipt(&execution, "missing-receipt"));
        }
        let output = recovery_join_output(
            &fixture,
            "invalid-join-successor",
            &associations,
            &["call-a"],
        )
        .await;
        proof.stage = NativeReceiptStage::ResponsePrepared;
        proof.response = Some(output);
        proof.provider_response_id = Some("invalid-join-successor".into());
        let mut receipts = vec![proof.clone()];
        if case == "first-stage" {
            let mut first = proof;
            first.stage = NativeReceiptStage::Prepared;
            receipts.insert(0, first);
        }
        let mut recovered = ToolJournalRecovery {
            executions: vec![execution],
            receipts,
        };
        let original = recovered.clone();
        let error =
            super::recovery::finish_prepared_responses(&fixture.orch, &mut recovered, session_id)
                .await
                .unwrap_err();
        let expected = match case {
            "execution" => "acknowledged execution is missing",
            "receipt" => "successor references missing receipt",
            _ => "successor changed receipt scope, attempt or complete response",
        };
        assert!(error.to_string().contains(expected), "{case}: {error}");
        assert_eq!(recovered, original);
        assert!(fixture.journal.events.lock().unwrap().is_empty());
        assert!(fixture.orch.session.lock().await.history.is_empty());
    }
}

#[tokio::test]
async fn native_recovery_join_observes_receipt_changes_from_an_earlier_proof() {
    let fixture = Fixture::new(NativeComputerProvider::OpenAi, false, false).await;
    let session_id = fixture.orch.session.lock().await.session_id;
    let executions = ["call-a", "call-b", "call-shared"]
        .into_iter()
        .map(|call_id| recovery_join_execution(session_id, call_id))
        .collect::<Vec<_>>();
    let mut first = recovery_join_receipt(&executions[0], "receipt-a");
    let mut second = recovery_join_receipt(&executions[1], "receipt-b");
    let shared = recovery_join_receipt(&executions[2], "receipt-shared");
    let first_output = recovery_join_output(
        &fixture,
        "first-join-successor",
        &[first.clone(), shared.clone()],
        &["call-a", "call-shared"],
    )
    .await;
    let second_output = recovery_join_output(
        &fixture,
        "second-join-successor",
        &[second.clone(), shared.clone()],
        &["call-b", "call-shared"],
    )
    .await;
    first.stage = NativeReceiptStage::ResponsePrepared;
    first.response = Some(first_output.clone());
    first.provider_response_id = Some("first-join-successor".into());
    second.stage = NativeReceiptStage::ResponsePrepared;
    second.response = Some(second_output.clone());
    second.provider_response_id = Some("second-join-successor".into());
    let mut recovered = ToolJournalRecovery {
        executions,
        receipts: vec![first, second, shared],
    };
    let error =
        super::recovery::finish_prepared_responses(&fixture.orch, &mut recovered, session_id)
            .await
            .unwrap_err();
    assert!(error
        .to_string()
        .contains("successor changed receipt scope, attempt or complete response"));
    for index in [0, 2] {
        assert_eq!(
            recovered.receipts[index].stage,
            NativeReceiptStage::ResponseReceived
        );
        assert_eq!(
            recovered.receipts[index].response,
            Some(first_output.clone())
        );
    }
    assert_eq!(
        recovered.receipts[1].stage,
        NativeReceiptStage::ResponsePrepared
    );
    assert_eq!(recovered.receipts[1].response, Some(second_output));
    assert_eq!(fixture.journal.events.lock().unwrap().len(), 3);
    let history = fixture.orch.session.lock().await.history.clone();
    assert_eq!(history.len(), 1);
    let first_stored = load_output(&first_output).await.unwrap();
    assert_eq!(history[0], first_stored.message);
    let bytes = std::fs::read(&fixture.transcript_path).unwrap();
    assert!(String::from_utf8_lossy(&bytes).contains("\\ud800"));
    assert!(!String::from_utf8_lossy(&bytes).contains("second-join-successor"));
}

#[tokio::test]
async fn native_recovery_join_pending_tail_keeps_missing_execution_errors() {
    for empty in [false, true] {
        let fixture = Fixture::new(NativeComputerProvider::OpenAi, false, false).await;
        let session_id = fixture.orch.session.lock().await.session_id;
        let execution = recovery_join_execution(session_id, "missing-call");
        let mut receipt = recovery_join_receipt(&execution, "pending-receipt");
        receipt.stage = NativeReceiptStage::Prepared;
        if empty {
            receipt.execution_ids.clear();
        }
        fixture
            .journal
            .receipts
            .lock()
            .unwrap()
            .insert(receipt.receipt_id.clone(), receipt);
        let error = super::preserve_pending_compaction_tail(&fixture.orch, &[])
            .await
            .unwrap_err();
        let expected = if empty {
            "pending receipt has no execution identities"
        } else {
            "pending receipt has no durable execution facts"
        };
        assert!(error.to_string().contains(expected), "{error}");
        assert!(fixture.journal.events.lock().unwrap().is_empty());
        assert!(fixture.orch.session.lock().await.history.is_empty());
    }
}

#[tokio::test]
async fn altered_response_attempt_is_rejected_before_repairing_history() {
    let fixture = Fixture::new(NativeComputerProvider::OpenAi, false, false).await;
    let (_, receipt) = fixture.prepared_receipt().await;
    let (catalog, _) = fixture.orch.build_wire_tools().await.unwrap();
    prepare_projection(&fixture.orch, MODEL, None, &catalog)
        .await
        .unwrap()
        .unwrap()
        .submission
        .unwrap()
        .before_submit()
        .await
        .unwrap();
    let mut successor = response(NativeComputerProvider::OpenAi, vec![]);
    successor.id = "attempt-successor".into();
    set_continuation_response_id(&mut successor);
    fixture
        .journal
        .reject_received
        .store(true, Ordering::SeqCst);
    assert!(fixture.accept_response(&successor).await.is_err());
    fixture
        .journal
        .receipts
        .lock()
        .unwrap()
        .get_mut(&receipt.receipt_id)
        .unwrap()
        .submission_attempt += 1;
    fixture.forget_runtime().await;
    assert!(prepare_projection(&fixture.orch, MODEL, None, &catalog)
        .await
        .is_err());
    assert_eq!(fixture.computer.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn partially_prepared_response_batch_repairs_all_receipts_from_one_complete_successor() {
    use lingxi_llm_client::providers::openai::computer::OpenAiComputerCall;
    let fixture = Fixture::new(NativeComputerProvider::OpenAi, false, false).await;
    fixture.native().await;
    let mut origin = openai(json!([{"type":"screenshot"}]));
    let call: OpenAiComputerCall = serde_json::from_value(json!({"type":"computer_call","id":"item-2","call_id":"call-2","pending_safety_checks":[],"status":"completed","actions":[{"type":"screenshot"}]})).unwrap();
    origin.content.push(llm_runtime::ContentBlock::ProviderContent {
        protocol: protocol_name(NativeComputerProvider::OpenAi),
        value: sdk_source!({"type":"lingxi_native_content","block":wire::ContentBlock::Native { value:wire::NativeExtension::from_typed(call).unwrap() }}),
    });
    let blocks = fixture.bind(&origin).await.unwrap();
    let dispatched = fixture.dispatch(blocks).await;
    fixture.publish(&dispatched.results).await;
    prepare_receipts(&fixture.orch, &result_ids(&dispatched.results))
        .await
        .unwrap();
    let (catalog, _) = fixture.orch.build_wire_tools().await.unwrap();
    let submission = prepare_projection(&fixture.orch, MODEL, None, &catalog)
        .await
        .unwrap()
        .unwrap()
        .submission
        .unwrap();
    assert_eq!(submission.receipts.len(), 2);
    submission.before_submit().await.unwrap();
    let mut successor = response(NativeComputerProvider::OpenAi, vec![]);
    successor.id = "complete-batch-successor".into();
    set_continuation_response_id(&mut successor);
    fixture
        .journal
        .reject_prepared_after
        .store(2, Ordering::SeqCst);
    assert!(fixture.accept_response(&successor).await.is_err());
    let records = fixture
        .journal
        .receipts
        .lock()
        .unwrap()
        .values()
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(
        records
            .iter()
            .filter(|r| r.stage == NativeReceiptStage::ResponsePrepared)
            .count(),
        1
    );
    assert_eq!(
        records
            .iter()
            .filter(|r| r.stage == NativeReceiptStage::Submitted)
            .count(),
        1
    );
    let bytes_before = std::fs::read(&fixture.transcript_path).unwrap();
    fixture.forget_runtime().await;
    let recovered = prepare_projection(&fixture.orch, MODEL, None, &catalog)
        .await
        .unwrap()
        .unwrap();
    assert!(recovered.submission.is_none());
    assert_eq!(
        recovered.continuation.unwrap().response_id.as_str(),
        "complete-batch-successor"
    );
    assert!(fixture
        .journal
        .receipts
        .lock()
        .unwrap()
        .values()
        .all(|r| r.stage == NativeReceiptStage::ResponseReceived));
    let bytes_after = std::fs::read(&fixture.transcript_path).unwrap();
    assert!(
        bytes_after.len() > bytes_before.len(),
        "the complete saved successor had not reached the transcript before the crash"
    );
    fixture.forget_runtime().await;
    prepare_projection(&fixture.orch, MODEL, None, &catalog)
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(&fixture.transcript_path).unwrap(),
        bytes_after
    );
    assert_eq!(fixture.computer.calls.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn recovered_receipt_is_in_the_actual_turn_request_before_submission() {
    for fresh in [false, true] {
        let mut successor = mock_message_response(
            vec![llm_runtime::ContentBlock::Text {
                text: "done".into(),
                citations: None,
                cache_control: None,
            }],
            Some("end_turn"),
        );
        successor.id = "after-repaired-receipt".into();
        successor.model = MODEL.into();
        let fixture = Fixture::with_responses(
            NativeComputerProvider::OpenAi,
            false,
            false,
            vec![successor],
        )
        .await;
        fixture
            .orch
            .session
            .lock()
            .await
            .history
            .push(ConversationMessage::user(
                MessageId::new(),
                "take a screenshot".into(),
            ));
        let (_, saved) = fixture.prepared_receipt().await;
        fixture.orch.session.lock().await.history.retain(|message| {
            let content = match message {
                ConversationMessage::User { content, .. }
                | ConversationMessage::Assistant { content, .. } => content.as_slice(),
                ConversationMessage::System { .. } => &[],
            };
            !content.iter().any(|block| {
                matches!(block,
            ContentBlock::ProviderContent {value,..} if value.string_at("/type")==Some("lingxi_computer_receipt"))
            })
        });
        fixture
            .orch
            .session
            .lock()
            .await
            .history
            .push(ConversationMessage::user(
                MessageId::new(),
                "continue".into(),
            ));
        if fresh {
            fixture.forget_runtime().await;
        }
        *fixture.api.submission_probe.lock().unwrap() =
            Some(Arc::new(llm_runtime::computer::ComputerReceiptSubmission {
                journal: fixture.journal.clone(),
                receipts: vec![saved.clone()],
            }));
        let result = crate::turn_loop::execute_one_turn_with_recovery_tracked(
            &fixture.orch,
            None,
            &mut crate::turn_loop::RecoveryState::default(),
            None,
            0,
        )
        .await
        .unwrap()
        .0;
        assert!(matches!(
            result,
            crate::turn_loop::TurnStepOutcome::Ended { .. }
        ));
        let inputs = fixture.api.provider_inputs.lock().unwrap();
        assert_eq!(
            inputs.len(),
            1,
            "actual API input missing; last message={:?}",
            fixture.orch.session.lock().await.history.last()
        );
        assert!(inputs[0].messages.iter().flat_map(|message|&message.content).any(|block|matches!(block,
            wire::ContentBlock::Native {value} if value.format()==lingxi_llm_client::providers::openai::computer::OPENAI_COMPUTER_CALL_OUTPUT_FORMAT && value.data().string_at("/call_id").as_deref()==Some("call-1"))),
            "the actual SDK input must contain the recovered receipt, fresh={fresh}");
        drop(inputs);
        assert_eq!(
            fixture
                .journal
                .receipt(&saved.receipt_id)
                .await
                .unwrap()
                .unwrap()
                .stage,
            NativeReceiptStage::ResponseReceived
        );
        assert_eq!(
            fixture.computer.calls.lock().unwrap().len(),
            1,
            "recovery must never repeat desktop input"
        );
    }
}

#[tokio::test]
async fn gemini_member_name_collision_falls_back_with_the_actual_registry_catalog() {
    let fixture = Fixture::new(NativeComputerProvider::Gemini, false, false).await;
    fixture.native().await;
    fixture.orch.tools.register_mod_tool(
        "collision-fixture",
        Arc::new(Other("click", false, fixture.trace.clone())),
    );
    let (catalog, _) = fixture.orch.build_wire_tools().await.unwrap();
    assert!(catalog.iter().any(|tool| tool.name == "click"));
    let projection = prepare_projection(&fixture.orch, MODEL, None, &catalog)
        .await
        .unwrap()
        .unwrap();
    assert!(projection.native.is_none());
    assert!(fixture
        .orch
        .computer_projection_reason()
        .await
        .unwrap()
        .contains("cannot coexist"));
    let declarations = llm_runtime::convert::to_tool_declarations(catalog).unwrap();
    let (input, _) = llm_runtime::convert::history_input(
        MODEL,
        &[],
        &[],
        &declarations,
        protocol(NativeComputerProvider::Gemini),
    )
    .unwrap();
    assert!(input.tools.iter().any(|tool| tool.name == "computer"));
    assert!(input.tools.iter().any(|tool| tool.name == "click"));
    assert!(fixture.journal.executions.lock().unwrap().is_empty());
    assert!(fixture.computer.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn full_compaction_preserves_unsubmitted_native_round_and_receipt_for_fresh_owners() {
    for provider in [
        NativeComputerProvider::OpenAi,
        NativeComputerProvider::Gemini,
    ] {
        for unsent_stage in [
            NativeReceiptStage::Prepared,
            NativeReceiptStage::NotSubmitted,
        ] {
            for fresh in [false, true] {
                let mut successor = mock_message_response(
                    vec![llm_runtime::ContentBlock::Text {
                        text: "done".into(),
                        citations: None,
                        cache_control: None,
                    }],
                    Some("end_turn"),
                );
                successor.id = "after-compaction".into();
                successor.model = MODEL.into();
                let fixture =
                    Fixture::with_responses(provider, false, false, vec![successor]).await;
                fixture.orch.initialize_conversation_mode().await.unwrap();
                fixture
                    .orch
                    .session
                    .lock()
                    .await
                    .history
                    .push(ConversationMessage::user(
                        MessageId::new(),
                        "old context to summarize".into(),
                    ));
                fixture.native().await;
                let response = match provider {
                    NativeComputerProvider::OpenAi => openai(json!([{"type":"screenshot"}])),
                    NativeComputerProvider::Gemini => {
                        let block = wire::ContentBlock::Native { value: wire::NativeExtension::new(
                        lingxi_llm_client::providers::google::computer::CALL_FORMAT,
                        sdk_source!({"type":"function_call","id":"call-1","name":"take_screenshot","arguments":{}}),
                    ).unwrap() };
                        response(
                            provider,
                            vec![llm_runtime::ContentBlock::ProviderContent {
                                protocol: protocol_name(provider),
                                value: sdk_source!({"type":"lingxi_native_content","block":block}),
                            }],
                        )
                    }
                    _ => unreachable!(),
                };
                let blocks = fixture.bind(&response).await.unwrap();
                let dispatched = fixture.dispatch(blocks).await;
                fixture.publish(&dispatched.results).await;
                prepare_receipts(&fixture.orch, &result_ids(&dispatched.results))
                    .await
                    .unwrap();
                let mut saved = fixture
                    .journal
                    .receipts
                    .lock()
                    .unwrap()
                    .values()
                    .next()
                    .unwrap()
                    .clone();
                if unsent_stage == NativeReceiptStage::NotSubmitted {
                    saved.stage = NativeReceiptStage::Submitted;
                    saved.submission_attempt = 1;
                    fixture.journal.record_receipt(saved.clone()).await.unwrap();
                    saved.stage = NativeReceiptStage::NotSubmitted;
                    fixture.journal.record_receipt(saved.clone()).await.unwrap();
                }
                let origin_id = fixture.orch.session.lock().await.history.iter().find(|message| matches!(message,
                ConversationMessage::Assistant {content,..} if content.iter().any(|block| matches!(block,
                    ContentBlock::ProviderContent {value,..} if value.string_at("/type")==Some("lingxi_computer_binding"))))).unwrap().id();
                let later = ConversationMessage::user(
                    MessageId::new(),
                    "continue after the receipt".into(),
                );
                let later_id = later.id();
                fixture.orch.session.lock().await.history.push(later);
                let exact = ConversationMessage::User {
                    api_message_override: None,
                    interrupted_by_shutdown: None,
                    refused_message_id: None,
                    id: MessageId::new(),
                    is_meta: false,
                    is_compact_summary: false,
                    is_visible_in_transcript_only: false,
                    turn_companion: None,
                    usage_limit_note: None,
                    origin: None,
                    turn_origin: None,
                    content: vec![ContentBlock::TextJsUtf16 {
                        text: "\u{fffd}".into(),
                        utf16_code_units: vec![0xd800],
                        citations: None,
                    }],
                };
                let exact_id = exact.id();
                fixture.orch.persist_message_to_jsonl(&exact).await;
                fixture.orch.session.lock().await.history.push(exact);
                let derived = ConversationMessage::User {
                    api_message_override: None,
                    interrupted_by_shutdown: None,
                    refused_message_id: None,
                    id: MessageId::new(),
                    is_meta: true,
                    is_compact_summary: false,
                    is_visible_in_transcript_only: false,
                    turn_companion: None,
                    usage_limit_note: None,
                    origin: None,
                    turn_origin: None,
                    content: vec![ContentBlock::ProviderContent {
                        protocol: protocol_name(provider),
                        value: core_source!({"type":"lingxi_computer_abandoned",
                        "call_ids":["old-call"], "call_identities":[["old-response","old-call"]],
                        "reason":"old execution outcome is unknown; observe instead of repeating input"}),
                    }],
                };
                let derived_id = derived.id();

                // Simulate identity registration succeeding before a physical
                // JSONL append fails: the sidecar has the UUID but no row.
                let row = prepare_stored_row(&fixture.orch, &derived).await.unwrap();
                let writer = fixture.orch.transcript.jsonl_writer.as_ref().unwrap();
                let session_id = fixture.orch.session.lock().await.session_id;
                let row_bytes = session::jsonl::exact_json::native_message_bytes(&row).unwrap();
                let row_source = lingxi_core::types::utf16_json::Utf16JsonProjection::parse(
                    std::str::from_utf8(&row_bytes).expect("native JSONL bytes are UTF-8"),
                )
                .expect("prepared JSONL row is valid source JSON");
                writer
                    .append_native_json_once_durable_for_session_with_tip(
                        session_id,
                        &format!("fixture-identity-only:{}", row.uuid),
                        row_source,
                    )
                    .await
                    .unwrap();
                let bytes = std::fs::read_to_string(&fixture.transcript_path).unwrap();
                let filtered: String = bytes
                    .split_inclusive('\n')
                    .filter(|line| {
                        serde_json::from_str::<Value>(line)
                            .ok()
                            .is_none_or(|value| value["uuid"] != row.uuid)
                    })
                    .collect();
                std::fs::write(&fixture.transcript_path, filtered).unwrap();
                let identity_path = std::path::PathBuf::from(format!(
                    "{}{}",
                    fixture.transcript_path.display(),
                    branding::SESSION_MESSAGE_IDENTITY_LOG_SUFFIX
                ));
                assert!(
                    std::fs::read_to_string(identity_path)
                        .unwrap()
                        .contains(&row.uuid),
                    "the failed append left its identity registered"
                );
                assert!(
                    !writer
                        .read_session_message_identity_snapshot(&fixture.transcript_path)
                        .await
                        .unwrap()
                        .by_uuid
                        .contains_key(&row.uuid),
                    "identity snapshot must exclude a missing physical row"
                );
                fixture.orch.session.lock().await.history.push(derived);
                let summary =
                    ConversationMessage::user(MessageId::new(), "summary of old context".into());
                let summary_id = summary.id();
                let compacted = fixture
                    .orch
                    .apply_post_compact(
                        compaction::IterationCompactionResult {
                            messages: vec![summary],
                            raw_summary_text: "summary of old context".into(),
                            layers_applied: vec![],
                            total_tokens_freed: 1,
                            cache_hit: false,
                            consecutive_failures: 0,
                            was_compacted: true,
                            rapid_refill_breaker_tripped: false,
                            consecutive_rapid_refills: 0,
                            messages_to_preserve: vec![],
                            media_analysis_to_preserve: vec![],
                            compaction_usage: None,
                            compaction_model: None,
                            compaction_profile: None,
                        },
                        compaction::CompactTrigger::Auto,
                        100,
                        4,
                        100,
                        std::time::Instant::now(),
                        None,
                    )
                    .await;
                assert!(compacted.is_some());
                let history = fixture.orch.session.lock().await.history.clone();
                let origin = history
                    .iter()
                    .position(|message| message.id() == origin_id)
                    .expect("unfinished origin must survive full replacement compaction");
                let last = history
                    .iter()
                    .position(|message| message.id() == later_id)
                    .unwrap();
                assert!(
                    history
                        .iter()
                        .position(|message| message.id() == summary_id)
                        .unwrap()
                        < origin
                );
                assert!(origin < last);
                if fresh {
                    let session_id = fixture.orch.session.lock().await.session_id;
                    let loaded = session::jsonl::load_session(
                        fixture._root.path(),
                        &fixture._root.path().to_string_lossy(),
                        session_id.as_uuid(),
                        Arc::new(platform_posix::fs::PosixFileSystem::new(
                            fixture._root.path().to_path_buf(),
                        )),
                    )
                    .await
                    .unwrap();
                    let cold = crate::resume::state_from_messages(session_id.as_uuid(), &loaded);
                    assert!(
                        cold.history.iter().any(|message| message.id() == origin_id),
                        "persisted compact tail must restore the exact origin"
                    );
                    assert!(cold.history.iter().any(|message| message.id() == later_id));
                    assert!(
                        cold.history
                            .iter()
                            .any(|message| message.id() == derived_id),
                        "a derived in-memory tail endpoint must become durable before compaction"
                    );
                    assert!(cold.history.iter().any(|message| message.id()==exact_id && matches!(message,
                    ConversationMessage::User {content,..} if content.iter().any(|block| matches!(block,
                        ContentBlock::TextJsUtf16 {utf16_code_units,..} if utf16_code_units==&vec![0xd800])))),
                    "an existing exact UTF16 row must survive without timestamp or publication conflicts: {:?}", cold.history.iter().find(|message| message.id()==exact_id));
                    let mut session = fixture.orch.session.lock().await;
                    session.history = cold.history;
                    session.model_context_excluded_messages = cold.model_context_excluded_messages;
                    drop(session);
                    fixture.forget_runtime().await;
                }
                *fixture.api.submission_probe.lock().unwrap() =
                    Some(Arc::new(llm_runtime::computer::ComputerReceiptSubmission {
                        journal: fixture.journal.clone(),
                        receipts: vec![saved.clone()],
                    }));
                let result = crate::turn_loop::execute_one_turn_with_recovery_tracked(
                    &fixture.orch,
                    None,
                    &mut crate::turn_loop::RecoveryState::default(),
                    None,
                    0,
                )
                .await
                .unwrap()
                .0;
                assert!(matches!(
                    result,
                    crate::turn_loop::TurnStepOutcome::Ended { .. }
                ));
                assert_eq!(fixture.api.provider_inputs.lock().unwrap().len(), 1);
                assert_eq!(
                    fixture
                        .journal
                        .receipt(&saved.receipt_id)
                        .await
                        .unwrap()
                        .unwrap()
                        .stage,
                    NativeReceiptStage::ResponseReceived
                );
                assert_eq!(
                    fixture.computer.calls.lock().unwrap().len(),
                    1,
                    "compaction recovery must never repeat desktop input"
                );
                assert!(
                    super::preserve_pending_compaction_tail(&fixture.orch, &[])
                        .await
                        .unwrap()
                        .0
                        .is_empty(),
                    "completed receipts must no longer pin history"
                );
            }
        }
    }
}

struct SplitComputerMember {
    name: String,
    owner: Arc<dyn Tool>,
    identity: tool_api::McpToolIdentity,
}
#[async_trait]
impl Tool for SplitComputerMember {
    fn name(&self) -> &str {
        &self.name
    }
    fn input_schema(&self) -> &Utf16JsonProjection {
        self.owner.input_schema()
    }
    fn input_repair_metadata(&self) -> tool_api::tool_trait::ToolInputRepairMetadata {
        self.owner.input_repair_metadata()
    }
    fn is_enabled(&self, _: &ToolStaticContext) -> bool {
        true
    }
    fn is_mcp(&self) -> bool {
        true
    }
    fn computer_control_owner(&self) -> Option<Arc<dyn Tool>> {
        Some(self.owner.clone())
    }
    fn mcp_tool_identity(&self) -> Option<&tool_api::McpToolIdentity> {
        Some(&self.identity)
    }
    fn max_result_size_chars(&self) -> usize {
        4096
    }
    fn is_concurrency_safe(&self, _: &Utf16JsonProjection) -> bool {
        false
    }
    fn is_read_only(&self, _: &Utf16JsonProjection) -> bool {
        false
    }
    async fn check_permissions(
        &self,
        input: &Utf16JsonProjection,
        ctx: &ToolUseContext,
    ) -> permission::PermissionResult {
        self.owner.check_permissions(input, ctx).await
    }
    async fn description(&self, _: &Utf16JsonProjection, _: &DescriptionOptions) -> String {
        String::new()
    }
    async fn prompt(&self, _: &PromptOptions) -> Utf16JsonProjection {
        "".into()
    }
    async fn call(
        &self,
        _: Utf16JsonProjection,
        _: ToolUseContext,
        _: ToolProgressSender,
    ) -> Result<ToolCallResult, ToolError> {
        unreachable!("catalog-only fixture")
    }
}
fn split_member(owner: Arc<dyn Tool>, action: &str) -> Arc<dyn Tool> {
    Arc::new(SplitComputerMember {
        name: format!("mcp__computer-use__{action}"),
        owner,
        identity: tool_api::McpToolIdentity {
            server_config_id: "host-computer".into(),
            config_revision: "revision".into(),
            raw_tool_name: action.into(),
            definition_fingerprint: action.into(),
        },
    })
}
#[test]
fn native_owner_requires_complete_authorized_same_owner_protocol_family() {
    let owner: Arc<dyn Tool> = Arc::new(Computer::new(false, Arc::new(SyncMutex::new(Vec::new()))));
    let other: Arc<dyn Tool> = Arc::new(Computer::new(false, Arc::new(SyncMutex::new(Vec::new()))));
    let mut tools = PROTOCOL_NATIVE_REQUIRED
        .iter()
        .map(|name| split_member(owner.clone(), name))
        .collect::<Vec<_>>();
    let resolved = visible_native_owner(&tools, None).expect("complete authorized family");
    assert!(Arc::ptr_eq(&resolved, &owner));
    tools.pop();
    assert!(
        visible_native_owner(&tools, None).is_none(),
        "missing primitive must not broaden access"
    );
    tools.push(split_member(
        other,
        PROTOCOL_NATIVE_REQUIRED.last().unwrap(),
    ));
    assert!(
        visible_native_owner(&tools, None).is_none(),
        "separate owners cannot combine authority"
    );
    assert!(visible_native_owner(&[split_member(owner, "screenshot")], None).is_none());
}
#[test]
fn native_owner_does_not_use_deferred_or_absent_wire_members() {
    let owner: Arc<dyn Tool> = Arc::new(Computer::new(false, Arc::new(SyncMutex::new(Vec::new()))));
    let tools = PROTOCOL_NATIVE_REQUIRED
        .iter()
        .map(|name| split_member(owner.clone(), name))
        .collect::<Vec<_>>();
    let mut wire = tools
        .iter()
        .map(|tool| lingxi_core::host::SourceToolWireDefinition {
            name: tool.name().to_owned(),
            description: "".into(),
            input_schema: tool.input_schema().clone(),
            strict: false,
            defer_loading: false,
        })
        .collect::<Vec<_>>();
    assert!(visible_native_owner(&tools, Some(&wire)).is_some());
    wire[0].defer_loading = true;
    assert!(visible_native_owner(&tools, Some(&wire)).is_none());
    wire.remove(0);
    assert!(visible_native_owner(&tools, Some(&wire)).is_none());
    assert!(Arc::ptr_eq(&execution_owner(&tools[0]).unwrap(), &owner));
}
