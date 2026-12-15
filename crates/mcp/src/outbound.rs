//! Ordinary MCP transports use the SDK's property insertion order. The raw
//! discovery probe and listener have their own envelopes. Keep the JSON-RPC
//! router, LSP and embedded SDK controls independent of this representation.

use jsonrpc::{Id, Message};
use serde::{ser::SerializeMap, Serialize, Serializer};

/// Borrow an outgoing message without re-parsing its exact JSON payload.
pub struct McpFrame<'a>(pub &'a Message);

impl Serialize for McpFrame<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            Message::Request(request) if matches!(request.id, Id::Number(_)) => {
                let list = [
                    "tools/list",
                    "resources/list",
                    "resources/templates/list",
                    "prompts/list",
                ]
                .iter()
                .any(|method| request.method == *method);
                let params = request
                    .params
                    .as_ref()
                    .filter(|p| !list || p.as_json() != "{}");
                // The first modern page starts without params. The SDK adds
                // the metadata after assigning jsonrpc/id. Cursors already
                // have params when the request is constructed.
                let late_meta =
                    list && params.is_some_and(|p| p.as_json().starts_with(r#"{"_meta":"#));
                let mut map = serializer.serialize_map(Some(3 + usize::from(params.is_some())))?;
                map.serialize_entry("method", &request.method)?;
                if let Some(params) = params.filter(|_| !late_meta) {
                    map.serialize_entry("params", params)?;
                }
                map.serialize_entry("jsonrpc", &request.jsonrpc)?;
                map.serialize_entry("id", &request.id)?;
                if let Some(params) = params.filter(|_| late_meta) {
                    map.serialize_entry("params", params)?;
                }
                map.end()
            }
            Message::Notification(n)
                if n.method == "notifications/initialized"
                    && n.params.as_ref().is_some_and(|p| p.as_json() == "{}") =>
            {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("jsonrpc", &n.jsonrpc)?;
                map.serialize_entry("method", &n.method)?;
                map.end()
            }
            other => other.serialize(serializer),
        }
    }
}

/// The same request bytes as HTTP, with an LF terminator and tolerant input.
pub fn stdio_codec() -> jsonrpc::LineCodec {
    jsonrpc::LineCodec::with_decoder(
        crate::decode_native_mcp_frame,
        jsonrpc::codec::DecodeErrorHandling::Skip,
    )
    .with_encoder(|message| serde_json::to_vec(&McpFrame(message)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sdk_requests_match_the_347_peer_bytes_without_changing_generic_jsonrpc() {
        for (raw, expected) in [
            (
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}"#,
                r#"{"method":"tools/list","jsonrpc":"2.0","id":1}"#,
            ),
            (
                r#"{"jsonrpc":"2.0","method":"notifications/initialized","params":{}}"#,
                r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            ),
            (
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{"cursor":"\ud800"}}"#,
                r#"{"method":"tools/list","params":{"cursor":"\ud800"},"jsonrpc":"2.0","id":2}"#,
            ),
            (
                r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"echo","arguments":{"value":"foo Ω","foo":7},"_meta":{"claudecode/toolUseId":"tool_headless_1","progressToken":3}}}"#,
                r#"{"method":"tools/call","params":{"name":"echo","arguments":{"value":"foo Ω","foo":7},"_meta":{"claudecode/toolUseId":"tool_headless_1","progressToken":3}},"jsonrpc":"2.0","id":3}"#,
            ),
            (
                r#"{"jsonrpc":"2.0","id":0,"method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28"}}}"#,
                r#"{"method":"tools/list","jsonrpc":"2.0","id":0,"params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28"}}}"#,
            ),
            (
                r#"{"jsonrpc":"2.0","id":"listen:0","method":"subscriptions/listen","params":{}}"#,
                r#"{"jsonrpc":"2.0","id":"listen:0","method":"subscriptions/listen","params":{}}"#,
            ),
        ] {
            let message: Message = serde_json::from_str(raw).unwrap();
            assert_eq!(
                serde_json::to_string(&McpFrame(&message)).unwrap(),
                expected
            );
            assert_eq!(serde_json::to_string(&message).unwrap(), raw);
        }
    }
}
