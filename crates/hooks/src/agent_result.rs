//! Public Agent result shared by native stream-JSON and command hooks.

use lingxi_core::types::utf16_json::Utf16JsonProjection as Json;

/// Project a completed Agent result without exposing hook ownership flags.
/// Keep the source projection intact for dispatch, Mods and later validation.
#[must_use]
pub fn completed(result: &Json) -> Json {
    let mut data = result.clone();
    for key in ["subagentHooksFired", "subagentStopHooksOwned"] {
        data.remove_field(key).expect("Agent result object");
    }
    if let Ok(mut source) = data.subprojection("/usage") {
        if source.object_entries().is_some() {
            for key in ["server_tool_use", "service_tier", "cache_creation"] {
                if source
                    .get_property(key)
                    .is_some_and(|value| value.is_null())
                {
                    source.remove_field(key).expect("Agent usage object");
                }
            }
            // Empty SDK usage has a distinct key order from aggregate usage.
            let mut usage = Json::plain(serde_json::json!({
                "output_tokens_details":{"thinking_tokens":0},
                "input_tokens":0,"cache_creation_input_tokens":0,
                "cache_read_input_tokens":0,"output_tokens":0,
                "server_tool_use":{"web_search_requests":0,"web_fetch_requests":0},
                "service_tier":"standard",
                "cache_creation":{"ephemeral_1h_input_tokens":0,"ephemeral_5m_input_tokens":0},
                "inference_geo":"","iterations":[],"speed":"standard","fallback_credit":null,
            }));
            usage.merge_object_projection(&source).expect("SDK usage");
            data.set_field("usage", usage).expect("Agent usage");
        }
    }
    data
}
