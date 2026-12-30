//! Common transport and permission behavior for hook dispatch tests.
//! The actual tool payload and failure conditions stay in each scenario.

use async_trait::async_trait;
use lingxi_core::types::utf16_json::Utf16JsonProjection;
use permission::{PermissionDecisionReason, PermissionResult};
use std::sync::Arc;
use tool_api::context::ToolUseContext;
use tool_api::progress::ToolProgressSender;
use tool_api::tool_trait::{
    DescriptionOptions, PromptOptions, Tool, ToolCallResult, ToolError, ToolInputRepairMetadata,
    ToolInputRepairSchema, ToolInputSchemaProvenance, ToolStaticContext,
};

pub(super) trait HookAction: Send + Sync + Sized + 'static {
    const DESCRIPTION: &'static str;
    const READ_ONLY: bool;
    fn name(&self) -> &str;
    fn is_mcp(&self) -> bool {
        false
    }
    fn run(&self, input: Utf16JsonProjection) -> Result<ToolCallResult, ToolError>;

    fn registered(self) -> Arc<dyn Tool> {
        Arc::new(RegisteredAction(self))
    }
}

struct RegisteredAction<T>(T);

#[async_trait]
impl<T: HookAction> Tool for RegisteredAction<T> {
    fn name(&self) -> &str {
        self.0.name()
    }
    fn is_mcp(&self) -> bool {
        self.0.is_mcp()
    }
    fn input_schema(&self) -> &Utf16JsonProjection {
        static SCHEMA: once_cell::sync::Lazy<Utf16JsonProjection> =
            once_cell::sync::Lazy::new(|| {
                tool_api::tool_trait::generated_builtin_schema(
                    &serde_json::json!({"type": "object"}),
                )
            });
        &SCHEMA
    }
    fn input_repair_metadata(&self) -> ToolInputRepairMetadata {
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
        1024
    }
    fn is_concurrency_safe(&self, _: &Utf16JsonProjection) -> bool {
        T::READ_ONLY
    }
    fn is_read_only(&self, _: &Utf16JsonProjection) -> bool {
        T::READ_ONLY
    }
    async fn check_permissions(
        &self,
        _: &Utf16JsonProjection,
        _: &ToolUseContext,
    ) -> PermissionResult {
        PermissionResult::Allow {
            reason: PermissionDecisionReason::Other {
                reason: "test".into(),
            },
            updated_input: None,
            update_destination: None,
            metadata: permission::result::PermissionMetadata::default(),
        }
    }
    async fn description(&self, _: &Utf16JsonProjection, _: &DescriptionOptions) -> String {
        T::DESCRIPTION.into()
    }
    async fn prompt(&self, _: &PromptOptions) -> Utf16JsonProjection {
        String::new().into()
    }
    async fn call(
        &self,
        input: Utf16JsonProjection,
        _: ToolUseContext,
        _: ToolProgressSender,
    ) -> Result<ToolCallResult, ToolError> {
        self.0.run(input)
    }
}
