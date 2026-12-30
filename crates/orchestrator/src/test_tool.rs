//! Shared declarations for test doubles of generated builtin tools.
//! Tools with input-dependent scheduling keep their access methods inline.

macro_rules! metadata {
    (max_chars = $limit:expr $(, concurrent = $concurrent:literal, read_only = $read_only:literal)? $(,)?) => {
        fn input_repair_metadata(&self) -> tool_api::tool_trait::ToolInputRepairMetadata {
            use tool_api::tool_trait::{ToolInputRepairMetadata, ToolInputRepairSchema, ToolInputSchemaProvenance};
            ToolInputRepairMetadata::Known {
                schema: ToolInputRepairSchema::Advertised,
                schema_provenance: ToolInputSchemaProvenance::GeneratedBuiltin,
                exempt_top_level_keys: None,
            }
        }

        fn is_enabled(&self, _: &tool_api::tool_trait::ToolStaticContext) -> bool {
            true
        }

        fn max_result_size_chars(&self) -> usize {
            $limit
        }

        $(
            fn is_concurrency_safe(&self, _: &lingxi_core::types::utf16_json::Utf16JsonProjection) -> bool {
                $concurrent
            }

            fn is_read_only(&self, _: &lingxi_core::types::utf16_json::Utf16JsonProjection) -> bool {
                $read_only
            }
        )?
    };
}
pub(crate) use metadata;

macro_rules! schema {
    ($schema:tt) => {
        fn input_schema(&self) -> &lingxi_core::types::utf16_json::Utf16JsonProjection {
            use lingxi_core::types::utf16_json::Utf16JsonProjection;
            static SCHEMA: once_cell::sync::Lazy<Utf16JsonProjection> =
                once_cell::sync::Lazy::new(|| {
                    tool_api::tool_trait::generated_builtin_schema(&serde_json::json!($schema))
                });
            &SCHEMA
        }
    };
}
pub(crate) use schema;

pub(crate) fn allow(reason: &str) -> permission::PermissionResult {
    permission::PermissionResult::Allow {
        reason: permission::PermissionDecisionReason::Other {
            reason: reason.into(),
        },
        updated_input: None,
        update_destination: None,
        metadata: permission::result::PermissionMetadata::default(),
    }
}
