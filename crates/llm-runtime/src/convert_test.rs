//! Tests for `convert.rs`, extracted from inline `#[cfg(test)]` blocks. Included via `#[path] mod convert_test;`.

pub use super::*;

#[cfg(test)]
mod tests {
    use super::*;
    use lingxi_core::types::{MediaAnalysis, MediaObservation, MessageId, ToolUseId};

    fn projection(value: serde_json::Value) -> lingxi_core::types::utf16_json::Utf16JsonProjection {
        lingxi_core::types::utf16_json::Utf16JsonProjection::from_serde_value(&value)
            .expect("test JSON is valid")
    }

    fn raw_projection(source: &str) -> lingxi_core::types::utf16_json::Utf16JsonProjection {
        lingxi_core::types::utf16_json::Utf16JsonProjection::parse(source)
            .expect("test source is valid JSON")
    }

    fn projected_value(
        projection: &lingxi_core::types::utf16_json::Utf16JsonProjection,
    ) -> serde_json::Value {
        serde_json::from_str(&projection.to_json_string().expect("valid test projection"))
            .expect("projection is valid JSON")
    }

    // ── to_llm_messages ───────────────────────────────────────────────────────

    #[test]
    fn provider_content_and_tool_input_keep_exact_utf16_source_at_sdk_boundary() {
        let provider_source = r#"{"type":"future_block","payload":"\ud800"}"#;
        let tool_input_source = r#"{"query":"\udfff","nested":{"n":1}}"#;
        let message = ConversationMessage::Assistant {
            id: MessageId::new(),
            content: vec![
                ProtoBlock::ProviderContent {
                    protocol: "anthropic_messages".into(),
                    value: raw_projection(provider_source),
                },
                ProtoBlock::ToolUse {
                    id: ToolUseId::from("toolu_source"),
                    name: "Lookup".into(),
                    input: raw_projection(tool_input_source),
                    provider_id: None,
                },
            ],
            stop_reason: None,
            resumable: None,
            per_turn_effort: None,
        };

        let converted = to_llm_messages(vec![message]).unwrap();
        assert!(matches!(
            &converted[0].content[0],
            LlmBlock::ProviderContent { value, .. }
                if value.as_json_source() == provider_source
        ));
        assert!(matches!(
            &converted[0].content[1],
            LlmBlock::ToolCall { input, .. }
                if input.as_json_source() == tool_input_source
        ));
    }

    #[test]
    fn text_block_maps_to_llm_text_with_no_cache_control() {
        let msg = ConversationMessage::User {
            api_message_override: None,
            interrupted_by_shutdown: None,
            refused_message_id: None,
            id: MessageId::new(),
            content: vec![ProtoBlock::Text {
                text: "hello".to_string(),
                citations: None,
            }],
            is_meta: false,
            is_compact_summary: false,
            is_visible_in_transcript_only: false,
            turn_companion: None,
            usage_limit_note: None,
            origin: None,
            turn_origin: None,
        };
        let result = to_llm_messages(vec![msg]).unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].role, "user");
        assert!(matches!(
            &result[0].content[0],
            LlmBlock::Text { text, cache_control: None, ..} if text == "hello"
        ));
    }

    #[test]
    fn tool_use_block_maps_to_tool_call() {
        let id = ToolUseId::new();
        let id_str = id.to_string();
        let msg = ConversationMessage::Assistant {
            per_turn_effort: None,
            id: MessageId::new(),
            content: vec![ProtoBlock::ToolUse {
                id,
                name: "Read".to_string(),
                input: projection(serde_json::json!({"path": "/tmp/x"})),
                provider_id: None,
            }],
            stop_reason: None,
            resumable: None,
        };
        let result = to_llm_messages(vec![msg]).unwrap();
        assert_eq!(result[0].role, "assistant");
        assert!(matches!(
            &result[0].content[0],
            LlmBlock::ToolCall { id, name, input }
                if id == &id_str && name == "Read" && input.string_at("/path").as_deref() == Some("/tmp/x")
        ));
    }

    #[test]
    fn tool_use_provider_id_replayed_verbatim_on_egress() {
        // P0: the canonical provider id (Anthropic `toolu_…`) carried in the
        // `ToolUseId` MUST be replayed verbatim as the egress `tool_call` id.
        let msg = ConversationMessage::Assistant {
            per_turn_effort: None,
            id: MessageId::new(),
            content: vec![ProtoBlock::ToolUse {
                id: ToolUseId::from("toolu_01ABCDEF"),
                name: "Read".to_string(),
                input: projection(serde_json::json!({"path": "/tmp/x"})),
                provider_id: None,
            }],
            stop_reason: None,
            resumable: None,
        };
        let result = to_llm_messages(vec![msg]).unwrap();
        assert!(matches!(
            &result[0].content[0],
            LlmBlock::ToolCall { id, .. } if id == "toolu_01ABCDEF"
        ));
    }

    #[test]
    fn tool_result_provider_id_replayed_verbatim_on_egress() {
        // P0: the paired `tool_result` must echo the SAME verbatim canonical id.
        let msg = ConversationMessage::User {
            api_message_override: None,
            interrupted_by_shutdown: None,
            refused_message_id: None,
            id: MessageId::new(),
            content: vec![ProtoBlock::ToolResult {
                tool_use_id: ToolUseId::from("toolu_01ABCDEF"),
                content: "file content".into(),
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
        };
        let result = to_llm_messages(vec![msg]).unwrap();
        assert!(matches!(
            &result[0].content[0],
            LlmBlock::ToolResult { tool_call_id, .. } if tool_call_id == "toolu_01ABCDEF"
        ));
    }

    #[test]
    fn tool_result_block_wraps_content_as_string_value() {
        let tool_use_id = ToolUseId::new();
        let tool_call_id_str = tool_use_id.to_string();
        let msg = ConversationMessage::User {
            api_message_override: None,
            interrupted_by_shutdown: None,
            refused_message_id: None,
            id: MessageId::new(),
            content: vec![ProtoBlock::ToolResult {
                tool_use_id,
                content: "file content".into(),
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
        };
        let result = to_llm_messages(vec![msg]).unwrap();
        assert!(matches!(
            &result[0].content[0],
            LlmBlock::ToolResult { tool_call_id, output, is_error: Some(false), cache_control: None, cache_reference: None }
                if tool_call_id == &tool_call_id_str && output.as_json_source() == r#""file content""#
        ));
    }

    #[test]
    fn tool_result_error_flag_preserved() {
        let msg = ConversationMessage::User {
            api_message_override: None,
            interrupted_by_shutdown: None,
            refused_message_id: None,
            id: MessageId::new(),
            content: vec![ProtoBlock::ToolResult {
                tool_use_id: ToolUseId::new(),
                content: "boom".into(),
                is_error: Some(true),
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
        };
        let result = to_llm_messages(vec![msg]).unwrap();
        assert!(matches!(
            &result[0].content[0],
            LlmBlock::ToolResult {
                is_error: Some(true),
                ..
            }
        ));
    }

    #[test]
    fn thinking_block_maps_to_reasoning() {
        let msg = ConversationMessage::Assistant {
            per_turn_effort: None,
            id: MessageId::new(),
            content: vec![ProtoBlock::Thinking {
                thinking: "let me think".to_string(),
                signature: Some("sig_abc".to_string()),
            }],
            stop_reason: None,
            resumable: None,
        };
        let result = to_llm_messages(vec![msg]).unwrap();
        assert!(matches!(
            &result[0].content[0],
            LlmBlock::Reasoning { text, signature }
                if text == "let me think" && signature.as_deref() == Some("sig_abc")
        ));
    }

    #[test]
    fn image_base64_source_decoded_to_bytes() {
        // "hello" base64 encodes to "aGVsbG8="
        let raw = b"hello";
        let encoded = base64::engine::general_purpose::STANDARD.encode(raw);
        let msg = ConversationMessage::User {
            api_message_override: None,
            interrupted_by_shutdown: None,
            refused_message_id: None,
            id: MessageId::new(),
            content: vec![ProtoBlock::Image {
                source: ImageSource::Base64 {
                    media_type: "image/png".to_string(),
                    data: encoded,
                },
            }],
            is_meta: false,
            is_compact_summary: false,
            is_visible_in_transcript_only: false,
            turn_companion: None,
            usage_limit_note: None,
            origin: None,
            turn_origin: None,
        };
        let result = to_llm_messages(vec![msg]).unwrap();
        assert!(matches!(
            &result[0].content[0],
            LlmBlock::Image { media_type, bytes }
                if media_type == "image/png" && bytes.as_slice() == raw
        ));
    }

    #[test]
    fn image_url_source_maps_to_image_url() {
        let msg = ConversationMessage::User {
            api_message_override: None,
            interrupted_by_shutdown: None,
            refused_message_id: None,
            id: MessageId::new(),
            content: vec![ProtoBlock::Image {
                source: ImageSource::Url {
                    url: "https://example.com/img.png".to_string(),
                },
            }],
            is_meta: false,
            is_compact_summary: false,
            is_visible_in_transcript_only: false,
            turn_companion: None,
            usage_limit_note: None,
            origin: None,
            turn_origin: None,
        };
        let result = to_llm_messages(vec![msg]).unwrap();
        assert!(matches!(
            &result[0].content[0],
            LlmBlock::ImageUrl { url } if url == "https://example.com/img.png"
        ));
    }

    #[test]
    fn media_analysis_block_is_lowered_to_model_visible_text() {
        let msg = ConversationMessage::User {
            api_message_override: None,
            interrupted_by_shutdown: None,
            refused_message_id: None,
            id: MessageId::new(),
            content: vec![ProtoBlock::MediaAnalysis {
                analysis: MediaAnalysis {
                    question_key: "msg-123".into(),
                    media_fingerprints: vec!["fp-a".into()],
                    model: "deepseek-flash".into(),
                    prompt_version: 1,
                    created_at: std::time::UNIX_EPOCH,
                    task_findings: vec!["shows a receipt".into()],
                    media: vec![MediaObservation {
                        fingerprint: "fp-a".into(),
                        label: "receipt".into(),
                        description: "A printed store receipt.".into(),
                        ocr: Some("TOTAL 12.34".into()),
                        relevant_facts: vec!["total is 12.34".into()],
                        uncertainty: Some("merchant name is blurry".into()),
                    }],
                    cross_media_findings: vec!["only one image".into()],
                    truncated: false,
                },
            }],
            is_meta: true,
            is_compact_summary: false,
            is_visible_in_transcript_only: false,
            turn_companion: None,
            usage_limit_note: None,
            origin: None,
            turn_origin: None,
        };
        let result = to_llm_messages(vec![msg]).unwrap();
        let LlmBlock::Text {
            text,
            cache_control,
            ..
        } = &result[0].content[0]
        else {
            panic!("media analysis should become text");
        };
        assert_eq!(cache_control, &None);
        assert!(text.contains("[Media analysis]"));
        assert!(text.contains("question_key: msg-123"));
        assert!(text.contains("shows a receipt"));
        assert!(text.contains("TOTAL 12.34"));
        assert!(text.contains("merchant name is blurry"));
    }

    #[test]
    fn redacted_thinking_replayed_verbatim() {
        let msg = ConversationMessage::Assistant {
            per_turn_effort: None,
            id: MessageId::new(),
            content: vec![ProtoBlock::RedactedThinking {
                data: "enc==".to_string(),
            }],
            stop_reason: None,
            resumable: None,
        };
        let result = to_llm_messages(vec![msg]).unwrap();
        assert!(matches!(
            &result[0].content[0],
            LlmBlock::RedactedThinking { data } if data == "enc=="
        ));
    }

    #[test]
    fn server_tool_use_replayed_verbatim() {
        let msg = ConversationMessage::Assistant {
            per_turn_effort: None,
            id: MessageId::new(),
            content: vec![ProtoBlock::ServerToolUse {
                id: "srvtoolu_01".to_string(),
                name: "web_search".to_string(),
                input: projection(serde_json::json!({"query": "rust"})),
            }],
            stop_reason: None,
            resumable: None,
        };
        let result = to_llm_messages(vec![msg]).unwrap();
        assert!(matches!(
            &result[0].content[0],
            LlmBlock::ServerToolUse { id, name, input }
                if id == "srvtoolu_01" && name == "web_search" && input.string_at("/query").as_deref() == Some("rust")
        ));
    }

    #[test]
    fn connector_text_and_advisor_result_replayed_verbatim() {
        let msg = ConversationMessage::Assistant {
            per_turn_effort: None,
            id: MessageId::new(),
            content: vec![
                ProtoBlock::ConnectorText {
                    connector_text: "hi".to_string(),
                    signature: Some("sig".to_string()),
                },
                ProtoBlock::AdvisorToolResult {
                    tool_use_id: "srvtoolu_01".to_string(),
                    content: projection(serde_json::json!("ok")),
                    is_error: true,
                },
            ],
            stop_reason: None,
            resumable: None,
        };
        let result = to_llm_messages(vec![msg]).unwrap();
        assert!(matches!(
            &result[0].content[0],
            LlmBlock::ConnectorText { connector_text, signature }
                if connector_text == "hi" && signature.as_deref() == Some("sig")
        ));
        assert!(matches!(
            &result[0].content[1],
            LlmBlock::AdvisorToolResult { tool_use_id, content, is_error }
                if tool_use_id == "srvtoolu_01" && content.string_at("").as_deref() == Some("ok") && *is_error
        ));
    }

    #[test]
    fn multi_block_assistant_message_all_convert() {
        let id = ToolUseId::new();
        let id_str = id.to_string();
        let msg = ConversationMessage::Assistant {
            per_turn_effort: None,
            id: MessageId::new(),
            content: vec![
                ProtoBlock::Text {
                    text: "sure".to_string(),
                    citations: None,
                },
                ProtoBlock::ToolUse {
                    id,
                    name: "Read".to_string(),
                    input: projection(serde_json::json!({"path": "/x"})),
                    provider_id: None,
                },
            ],
            stop_reason: Some("tool_use".to_string()),
            resumable: None,
        };
        let result = to_llm_messages(vec![msg]).unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].role, "assistant");
        assert_eq!(result[0].content.len(), 2);
        assert!(matches!(&result[0].content[0], LlmBlock::Text { text, .. } if text == "sure"));
        assert!(matches!(
            &result[0].content[1],
            LlmBlock::ToolCall { id, name, .. } if id == &id_str && name == "Read"
        ));
    }

    #[test]
    fn empty_messages_vec_returns_empty() {
        let result = to_llm_messages(vec![]).unwrap();
        assert!(result.is_empty());
    }

    #[test]
    fn document_base64_source_decoded_to_bytes() {
        let raw = b"%PDF-1.4";
        let encoded = base64::engine::general_purpose::STANDARD.encode(raw);
        let msg = ConversationMessage::User {
            api_message_override: None,
            interrupted_by_shutdown: None,
            refused_message_id: None,
            id: MessageId::new(),
            content: vec![ProtoBlock::Document {
                source: DocumentSource::Base64 {
                    media_type: "application/pdf".to_string(),
                    data: encoded,
                },
            }],
            is_meta: false,
            is_compact_summary: false,
            is_visible_in_transcript_only: false,
            turn_companion: None,
            usage_limit_note: None,
            origin: None,
            turn_origin: None,
        };
        let result = to_llm_messages(vec![msg]).unwrap();
        assert!(matches!(
            &result[0].content[0],
            LlmBlock::Document { media_type, bytes }
                if media_type == "application/pdf" && bytes.as_slice() == raw
        ));
    }

    #[test]
    fn system_message_rejected_with_invalid_request() {
        let msg = ConversationMessage::System {
            api_system: None,
            id: MessageId::new(),
            content: "you are a helpful assistant".into(),
            subtype: None,
            compact_metadata: None,
            model_fallback: None,
            refusal_fallback: None,
        };
        let err = to_llm_messages(vec![msg]).unwrap_err();
        assert!(matches!(err, LlmError::InvalidRequest { .. }));
    }

    #[test]
    fn user_and_assistant_roles_mapped_correctly() {
        let user = ConversationMessage::User {
            api_message_override: None,
            interrupted_by_shutdown: None,
            refused_message_id: None,
            id: MessageId::new(),
            content: vec![ProtoBlock::Text {
                text: "hi".to_string(),
                citations: None,
            }],
            is_meta: false,
            is_compact_summary: false,
            is_visible_in_transcript_only: false,
            turn_companion: None,
            usage_limit_note: None,
            origin: None,
            turn_origin: None,
        };
        let assistant = ConversationMessage::Assistant {
            per_turn_effort: None,
            id: MessageId::new(),
            content: vec![ProtoBlock::Text {
                text: "hello".to_string(),
                citations: None,
            }],
            stop_reason: Some("end_turn".to_string()),
            resumable: None,
        };
        let result = to_llm_messages(vec![user, assistant]).unwrap();
        assert_eq!(result[0].role, "user");
        assert_eq!(result[1].role, "assistant");
    }

    // ── to_tool_declarations ─────────────────────────────────────────────────
    // Required-field omissions are not runtime inputs to this API anymore:
    // `SourceToolWireDefinition` requires name, description, and input_schema at
    // construction time. The tests below cover reachable source conversion,
    // invalid description roots, and a typed null schema carried to the SDK's
    // codec preflight; omitted fields are not runtime validation cases.

    fn source_tool(
        description: &str,
        input_schema: &str,
    ) -> lingxi_core::host::SourceToolWireDefinition {
        lingxi_core::host::SourceToolWireDefinition {
            name: "Read".into(),
            description: lingxi_core::types::utf16_json::Utf16JsonProjection::parse(description)
                .unwrap(),
            input_schema: lingxi_core::types::utf16_json::Utf16JsonProjection::parse(input_schema)
                .unwrap(),
            strict: true,
            defer_loading: true,
        }
    }

    #[test]
    fn source_tool_declaration_preserves_exact_string_and_schema_json() {
        let description = r#""Read \ud800 a file""#;
        let schema = r#"{"type":"object","properties":{"path":{"type":"string"}}}"#;
        let tools = vec![source_tool(description, schema)];
        let result = to_tool_declarations(tools).unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].name, "Read");
        assert_eq!(result[0].description.as_json_source(), description);
        assert_eq!(result[0].input_schema.as_json_source(), schema);
        assert!(result[0].strict);
        assert!(result[0].defer_loading);
    }

    #[test]
    fn native_computer_descriptors_survive_actual_tool_lowering() {
        use lingxi_core::{host::SourceToolWireDefinition, types::utf16_json::Utf16JsonProjection};
        let corpus: serde_json::Value = serde_json::from_str(include_str!(
            "../../tools/computer-use/fixtures/protocol-2.1.347.json"
        ))
        .unwrap();
        let descriptors = corpus["descriptorCorpus"].as_array().unwrap();
        assert_eq!(descriptors.len(), 76);
        for (index, raw) in descriptors.iter().enumerate() {
            let raw = raw.as_str().unwrap();
            let original = JsonPayload::parse(raw).unwrap();
            let native = Utf16JsonProjection::parse(raw).unwrap();
            let source = SourceToolWireDefinition {
                name: format!("mcp__computer-use__{}", native.string_at("/name").unwrap()),
                description: native.subprojection("/description").unwrap(),
                input_schema: native.subprojection("/inputSchema").unwrap(),
                strict: false,
                defer_loading: true,
            };
            let lowered = to_tool_declarations(vec![source.clone()])
                .unwrap()
                .pop()
                .unwrap();
            assert_eq!(lowered.name, source.name, "descriptor {index}");
            assert_eq!(
                lowered.description.as_json_source(),
                original.raw_source_at("/description").unwrap(),
                "descriptor {index}"
            );
            assert_eq!(
                lowered.input_schema.as_json_source(),
                original.raw_source_at("/inputSchema").unwrap(),
                "descriptor {index}"
            );
            assert_eq!(
                lowered.input_schema_projection.as_ref(),
                Some(&source.input_schema),
                "descriptor {index}"
            );
            assert!(!lowered.strict);
            assert!(lowered.defer_loading);
        }
    }

    #[test]
    fn source_tool_declaration_rejects_non_string_description() {
        let mut tool = source_tool(r#""Read a file""#, r#"{"type":"object"}"#);
        tool.description =
            lingxi_core::types::utf16_json::Utf16JsonProjection::parse("null").unwrap();
        let tools = vec![tool];
        let err = to_tool_declarations(tools).unwrap_err();
        assert!(
            matches!(err, LlmError::InvalidRequest { message } if message.contains("description"))
        );
    }

    #[test]
    fn source_tool_null_schema_reaches_and_is_rejected_by_anthropic_codec() {
        use lingxi_llm_client::{self as sdk, WireCodec};

        let host_tool = to_tool_declarations(vec![source_tool(r#""Read a file""#, "null")])
            .unwrap()
            .pop()
            .expect("one typed source tool");
        assert_eq!(
            host_tool
                .input_schema_projection
                .as_ref()
                .expect("Host retains its source schema")
                .to_json_string()
                .expect("typed null is valid JSON"),
            "null"
        );
        assert_eq!(host_tool.input_schema.as_json_source(), "null");

        let sdk_tool = sdk::protocol::ToolSpec {
            name: host_tool.name,
            description: host_tool.description,
            input_schema: host_tool.input_schema,
            strict: host_tool.strict,
            defer_loading: host_tool.defer_loading,
            native_options: Vec::new(),
            tool_type: None,
            extra: sdk::protocol::JsonPayload::default(),
        };
        assert_eq!(sdk_tool.input_schema.as_json_source(), "null");

        let mut request = sdk::protocol::ChatRequest::new("claude-sonnet-4-6");
        request.tools.push(sdk_tool);
        let profile: sdk::protocol::ProviderProfile = serde_json::from_value(serde_json::json!({
            "provider_id": "anthropic",
            "profile_name": "anthropic",
            "base_url": "https://api.anthropic.com",
            "protocol": sdk::protocol::ProtocolFamily::AnthropicMessages,
            "auth": "none",
            "models": []
        }))
        .expect("minimal Anthropic codec profile");
        let codec = sdk::codecs::anthropic::AnthropicMessagesCodec;
        let context =
            sdk::CodecContext::new(&profile, "claude-sonnet-4-6", sdk::RequestMode::Complete);
        let error = codec
            .validate_request(&request, &context)
            .expect_err("SDK codec owns the JSON Schema root-shape check");
        assert!(matches!(
            error,
            sdk::protocol::LlmError::InvalidRequest { message }
                if message == "tool input schema must be a JSON object"
        ));
    }

    #[test]
    fn image_bad_base64_returns_invalid_request() {
        let msg = ConversationMessage::User {
            api_message_override: None,
            interrupted_by_shutdown: None,
            refused_message_id: None,
            id: MessageId::new(),
            content: vec![ProtoBlock::Image {
                source: ImageSource::Base64 {
                    media_type: "image/png".to_string(),
                    data: "not-valid-base64!!!".to_string(),
                },
            }],
            is_meta: false,
            is_compact_summary: false,
            is_visible_in_transcript_only: false,
            turn_companion: None,
            usage_limit_note: None,
            origin: None,
            turn_origin: None,
        };
        let err = to_llm_messages(vec![msg]).unwrap_err();
        assert!(matches!(err, LlmError::InvalidRequest { message } if message.contains("base64")));
    }

    // ── normalize_messages_for_api ───────────────────────────────────────────

    fn user(id: MessageId, text: &str) -> ConversationMessage {
        ConversationMessage::User {
            api_message_override: None,
            interrupted_by_shutdown: None,
            refused_message_id: None,
            id,
            content: vec![ProtoBlock::Text {
                text: text.to_string(),
                citations: None,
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

    fn assistant(text: &str) -> ConversationMessage {
        ConversationMessage::Assistant {
            per_turn_effort: None,
            id: MessageId::new(),
            content: vec![ProtoBlock::Text {
                text: text.to_string(),
                citations: None,
            }],
            stop_reason: None,
            resumable: None,
        }
    }

    fn text_of(blocks: &[ProtoBlock]) -> Vec<&str> {
        blocks
            .iter()
            .map(|b| match b {
                ProtoBlock::Text { text, .. } => text.as_str(),
                _ => panic!("expected text block"),
            })
            .collect()
    }

    #[test]
    fn task_delivery_normalization_is_request_local_and_keeps_source_task_id() {
        use lingxi_core::host::task_delivery::{TaskDeliveryPlacement, TaskDeliveryRequest};
        let carrier_id = MessageId::new();
        let previous = assistant("The command is running.");
        let previous_id = previous.id();
        let carrier = user(carrier_id, "finished task notification");
        let history = vec![previous, carrier.clone(), carrier];
        let original = history.clone();
        let source = raw_projection(
            r#"{"taskId":"task\ud800","status":"completed","statusMessage":"done","createdAt":"now","lastUpdatedAt":"now","result":{"content":[{"type":"text","text":"result\udfff"}],"isError":false},"retainedInHistory":true}"#,
        );
        let deliveries = std::collections::HashMap::from([(
            carrier_id,
            TaskDeliveryRequest {
                snapshot: source.clone(),
                placement: TaskDeliveryPlacement {
                    starts_turn: true,
                    in_drain_position: false,
                    behind_earlier_messages: false,
                    in_human_turn: false,
                },
            },
        )]);
        let normalize = || {
            normalize_messages_for_api_with_tool_search_and_sources(
                ConversationMessagesWithSources::new(history.clone()),
                &HashSet::new(),
                &deliveries,
                false,
                None,
            )
        };
        let first = normalize();
        let second = normalize();
        assert_eq!(history, original);
        assert_eq!(deliveries[&carrier_id].snapshot, source);
        assert_eq!(
            first.messages, second.messages,
            "a fresh request replays the source carrier"
        );
        assert_eq!(
            first.contributing_message_ids(),
            HashSet::from([previous_id, carrier_id]),
        );
        let wire = to_llm_messages(first.messages).unwrap();
        let calls: Vec<_> = wire
            .iter()
            .flat_map(|message| &message.content)
            .filter_map(|block| match block {
                LlmBlock::ToolCall { name, input, .. } if name == "TaskOutput" => Some(input),
                _ => None,
            })
            .collect();
        assert_eq!(
            calls.len(),
            1,
            "duplicate carrier IDs are consumed only once per request"
        );
        assert_eq!(calls[0].as_json_source(), r#"{"taskId":"task\ud800"}"#);
    }

    #[test]
    fn invalid_task_delivery_keeps_the_ordinary_user_projection() {
        use lingxi_core::host::task_delivery::{TaskDeliveryPlacement, TaskDeliveryRequest};
        let carrier_id = MessageId::new();
        let history = vec![
            user(MessageId::new(), "first"),
            user(carrier_id, "ordinary"),
        ];
        let deliveries = std::collections::HashMap::from([(
            carrier_id,
            TaskDeliveryRequest {
                snapshot: raw_projection("null"),
                placement: TaskDeliveryPlacement {
                    starts_turn: true,
                    in_drain_position: false,
                    behind_earlier_messages: false,
                    in_human_turn: false,
                },
            },
        )]);
        let actual = normalize_messages_for_api_with_tool_search_and_sources(
            ConversationMessagesWithSources::new(history.clone()),
            &HashSet::new(),
            &deliveries,
            false,
            None,
        );
        assert_eq!(actual.messages, normalize_messages_for_api(history));
    }

    #[test]
    fn two_consecutive_users_merge_into_one_keeping_first_id_and_order() {
        let first_id = MessageId::new();
        let out =
            normalize_messages_for_api(vec![user(first_id, "a"), user(MessageId::new(), "b")]);
        assert_eq!(out.len(), 1);
        match &out[0] {
            ConversationMessage::User { id, content, .. } => {
                assert_eq!(id, &first_id, "merged message keeps the first message's id");
                // joinTextAtSeam inserts a `\n` on a's last text at a text|text seam.
                assert_eq!(text_of(content), vec!["a\n", "b"]);
            }
            other => panic!("expected User, got {other:?}"),
        }
    }

    #[test]
    fn typed_text_attachment_appends_without_user_seam_and_keeps_both_sources() {
        let previous_id = MessageId::new();
        let attachment_id = MessageId::new();
        let mut attachment = user(attachment_id, "attachment text");
        if let ConversationMessage::User { is_meta, .. } = &mut attachment {
            *is_meta = true;
        }
        let normalized = normalize_messages_for_api_with_tool_search_and_sources(
            ConversationMessagesWithSources::new(vec![user(previous_id, "body text"), attachment]),
            &HashSet::from([attachment_id]),
            &std::collections::HashMap::new(),
            false,
            None,
        );

        assert_eq!(normalized.messages.len(), 1);
        assert_eq!(
            normalized.contributing_message_ids(),
            HashSet::from([previous_id, attachment_id])
        );
        assert!(matches!(
            &normalized.messages[0],
            ConversationMessage::User { content, .. }
                if text_of(content) == vec!["body text", "attachment text"]
        ));
    }

    #[test]
    fn ordinary_meta_user_without_typed_identity_keeps_the_user_seam() {
        let attachment_id = MessageId::new();
        let mut meta_user = user(attachment_id, "ordinary meta row");
        if let ConversationMessage::User { is_meta, .. } = &mut meta_user {
            *is_meta = true;
        }
        let normalized = normalize_messages_for_api_with_tool_search_and_sources(
            ConversationMessagesWithSources::new(vec![user(MessageId::new(), "body"), meta_user]),
            &HashSet::new(),
            &std::collections::HashMap::new(),
            false,
            None,
        );

        assert!(matches!(
            &normalized.messages[0],
            ConversationMessage::User { content, .. }
                if text_of(content) == vec!["body\n", "ordinary meta row"]
        ));
    }

    #[test]
    fn typed_utf16_attachment_keeps_exact_units_and_source_identity_without_seam() {
        let previous_id = MessageId::new();
        let attachment_id = MessageId::new();
        let attachment = user_blocks(
            attachment_id,
            vec![ProtoBlock::TextJsUtf16 {
                text: "tail �".into(),
                utf16_code_units: vec![
                    b't' as u16,
                    b'a' as u16,
                    b'i' as u16,
                    b'l' as u16,
                    b' ' as u16,
                    0xd800,
                ],
                citations: None,
            }],
        );
        let normalized = normalize_messages_for_api_with_tool_search_and_sources(
            ConversationMessagesWithSources::new(vec![user(previous_id, "head"), attachment]),
            &HashSet::from([attachment_id]),
            &std::collections::HashMap::new(),
            false,
            None,
        );

        assert_eq!(
            normalized.contributing_message_ids(),
            HashSet::from([previous_id, attachment_id])
        );
        let converted = to_llm_messages(normalized.messages).unwrap();
        assert!(matches!(
            &converted[0].content[1],
            LlmBlock::TextJsUtf16 { utf16_code_units, .. }
                if utf16_code_units == &[b't' as u16, b'a' as u16, b'i' as u16, b'l' as u16, b' ' as u16, 0xd800]
        ));
    }

    #[test]
    fn typed_text_after_tool_result_uses_native_result_string_fold_and_sources() {
        let result_row_id = MessageId::new();
        let attachment_id = MessageId::new();
        let normalized = normalize_messages_for_api_with_tool_search_and_sources(
            ConversationMessagesWithSources::new(vec![
                user_blocks(result_row_id, vec![tool_result("  result  ")]),
                user(attachment_id, "  attachment text  "),
            ]),
            &HashSet::from([attachment_id]),
            &std::collections::HashMap::new(),
            false,
            None,
        );

        assert_eq!(
            normalized.contributing_message_ids(),
            HashSet::from([result_row_id, attachment_id])
        );
        assert!(matches!(
            &normalized.messages[0],
            ConversationMessage::User { content, .. }
                if matches!(&content[..], [ProtoBlock::ToolResult { content, .. }]
                    if content.string_at("") == Some("result\n\nattachment text"))
        ));
    }

    #[test]
    fn typed_text_after_tool_result_array_uses_native_trailing_text_rule() {
        let result_row_id = MessageId::new();
        let attachment_id = MessageId::new();
        let result = ProtoBlock::ToolResult {
            tool_use_id: ToolUseId::new(),
            content: "display result".into(),
            is_error: Some(false),
            provider_tool_use_id: None,
            content_blocks: Some(raw_projection(r#"[{"type":"text","text":"result"}]"#)),
        };
        let normalized = normalize_messages_for_api_with_tool_search_and_sources(
            ConversationMessagesWithSources::new(vec![
                user_blocks(result_row_id, vec![result]),
                user(attachment_id, "attachment text"),
            ]),
            &HashSet::from([attachment_id]),
            &std::collections::HashMap::new(),
            false,
            None,
        );

        assert_eq!(
            normalized.contributing_message_ids(),
            HashSet::from([result_row_id, attachment_id])
        );
        let ConversationMessage::User { content, .. } = &normalized.messages[0] else {
            panic!("expected merged user result");
        };
        let ProtoBlock::ToolResult {
            content_blocks: Some(content_blocks),
            ..
        } = &content[0]
        else {
            panic!("expected tool result content array");
        };
        assert_eq!(
            content_blocks.to_json_string().unwrap(),
            r#"[{"type":"text","text":"result\n"},{"type":"text","text":"attachment text"}]"#
        );
    }

    #[test]
    fn assistant_separates_users_no_merge() {
        let out = normalize_messages_for_api(vec![
            user(MessageId::new(), "a"),
            assistant("mid"),
            user(MessageId::new(), "b"),
        ]);
        assert_eq!(out.len(), 3);
        assert!(matches!(out[0], ConversationMessage::User { .. }));
        assert!(matches!(out[1], ConversationMessage::Assistant { .. }));
        assert!(matches!(out[2], ConversationMessage::User { .. }));
    }

    #[test]
    fn compact_boundary_drops_pre_boundary_history_and_marker() {
        let post_boundary_id = MessageId::new();
        let out = normalize_messages_for_api(vec![
            user(MessageId::new(), "old"),
            ConversationMessage::System {
                api_system: None,
                id: MessageId::new(),
                content: "Conversation compacted".into(),
                subtype: Some("compact_boundary".to_string()),
                compact_metadata: None,
                model_fallback: None,
                refusal_fallback: None,
            },
            user(post_boundary_id, "summary"),
        ]);
        assert_eq!(out.len(), 1, "pre-boundary history and marker are hidden");
        match &out[0] {
            ConversationMessage::User { id, content, .. } => {
                assert_eq!(id, &post_boundary_id);
                assert_eq!(text_of(content), vec!["summary"]);
            }
            other => panic!("expected post-boundary User, got {other:?}"),
        }
    }

    #[test]
    fn ordinary_system_compaction_text_does_not_truncate_model_history() {
        for notice in [
            "Conversation compacted",
            "Conversation compacted: ordinary system notice",
        ] {
            let before = MessageId::new();
            let after = MessageId::new();
            let normalized = normalize_messages_for_api(vec![
                user(before, "before notice"),
                assistant("answer before notice"),
                ConversationMessage::System {
                    id: MessageId::new(),
                    content: notice.into(),
                    subtype: None,
                    api_system: None,
                    compact_metadata: None,
                    model_fallback: None,
                    refusal_fallback: None,
                },
                user(after, "after notice"),
            ]);
            assert_eq!(normalized.len(), 3, "ordinary text is not a boundary");
            assert_eq!(normalized[0].id(), before);
            assert_eq!(normalized[2].id(), after);
            let wire = serde_json::to_string(&to_llm_messages(normalized).unwrap()).unwrap();
            assert!(wire.contains("before notice"));
            assert!(wire.contains("answer before notice"));
            assert!(wire.contains("after notice"));
            assert!(
                !wire.contains(notice),
                "system notices remain transcript-only"
            );
        }
    }

    #[test]
    fn typed_compact_boundary_and_summary_metadata_never_reach_provider_wire() {
        let metadata: lingxi_core::types::CompactBoundaryMetadata =
            serde_json::from_value(serde_json::json!({"trigger":"manual","preTokens":42})).unwrap();
        let summary =
            ConversationMessage::compact_summary(MessageId::new(), "typed summary".to_string());
        let normalized = normalize_messages_for_api(vec![
            user(MessageId::new(), "old"),
            ConversationMessage::compact_boundary(
                MessageId::new(),
                "localized boundary text".to_string(),
                metadata,
            ),
            summary,
        ]);
        assert_eq!(normalized.len(), 1);
        assert!(normalized[0].is_compact_summary());
        let provider_messages = to_llm_messages(normalized).unwrap();
        let wire = serde_json::to_string(&provider_messages).unwrap();
        assert!(wire.contains("typed summary"));
        assert!(!wire.contains("compact_boundary"));
        assert!(!wire.contains("compactMetadata"));
        assert!(!wire.contains("isCompactSummary"));
        assert!(!wire.contains("isVisibleInTranscriptOnly"));
    }

    #[test]
    fn most_recent_compact_boundary_wins() {
        let out = normalize_messages_for_api(vec![
            user(MessageId::new(), "old"),
            ConversationMessage::System {
                api_system: None,
                id: MessageId::new(),
                content: "Conversation compacted".into(),
                subtype: Some("compact_boundary".to_string()),
                compact_metadata: None,
                model_fallback: None,
                refusal_fallback: None,
            },
            user(MessageId::new(), "first summary"),
            ConversationMessage::System {
                api_system: None,
                id: MessageId::new(),
                content: "Conversation compacted".into(),
                subtype: Some("compact_boundary".to_string()),
                compact_metadata: None,
                model_fallback: None,
                refusal_fallback: None,
            },
            user(MessageId::new(), "latest summary"),
        ]);
        assert_eq!(out.len(), 1);
        let ConversationMessage::User { content, .. } = &out[0] else {
            panic!("expected latest summary")
        };
        assert_eq!(text_of(content), vec!["latest summary"]);
    }

    #[test]
    fn single_user_is_unchanged() {
        let id = MessageId::new();
        let out = normalize_messages_for_api(vec![user(id, "solo")]);
        assert_eq!(out.len(), 1);
        match &out[0] {
            ConversationMessage::User {
                id: got, content, ..
            } => {
                assert_eq!(got, &id);
                assert_eq!(text_of(content), vec!["solo"]);
            }
            other => panic!("expected User, got {other:?}"),
        }
    }

    #[test]
    fn three_consecutive_users_merge_into_one_in_order() {
        let first_id = MessageId::new();
        let out = normalize_messages_for_api(vec![
            user(first_id, "a"),
            user(MessageId::new(), "b"),
            user(MessageId::new(), "c"),
        ]);
        assert_eq!(out.len(), 1);
        match &out[0] {
            ConversationMessage::User { id, content, .. } => {
                assert_eq!(id, &first_id);
                // Each text|text seam (a|b then b|c) gets its own `\n`.
                assert_eq!(text_of(content), vec!["a\n", "b\n", "c"]);
            }
            other => panic!("expected User, got {other:?}"),
        }
    }

    #[test]
    fn assistant_user_user_assistant_merges_only_the_middle_pair() {
        let mid_id = MessageId::new();
        let out = normalize_messages_for_api(vec![
            assistant("start"),
            user(mid_id, "a"),
            user(MessageId::new(), "b"),
            assistant("end"),
        ]);
        assert_eq!(out.len(), 3);
        assert!(matches!(out[0], ConversationMessage::Assistant { .. }));
        match &out[1] {
            ConversationMessage::User { id, content, .. } => {
                assert_eq!(id, &mid_id);
                assert_eq!(text_of(content), vec!["a\n", "b"]);
            }
            other => panic!("expected merged User, got {other:?}"),
        }
        assert!(matches!(out[2], ConversationMessage::Assistant { .. }));
    }

    // ── hoistToolResults + joinTextAtSeam (mergeUserMessages pipeline) ────────

    fn user_blocks(id: MessageId, content: Vec<ProtoBlock>) -> ConversationMessage {
        ConversationMessage::User {
            api_message_override: None,
            interrupted_by_shutdown: None,
            refused_message_id: None,
            id,
            content,
            is_meta: false,
            is_compact_summary: false,
            is_visible_in_transcript_only: false,
            turn_companion: None,
            usage_limit_note: None,
            origin: None,
            turn_origin: None,
        }
    }

    fn tool_result(content: &str) -> ProtoBlock {
        ProtoBlock::ToolResult {
            tool_use_id: ToolUseId::new(),
            content: content.into(),
            is_error: Some(false),
            provider_tool_use_id: None,
            content_blocks: None,
        }
    }

    fn image() -> ProtoBlock {
        ProtoBlock::Image {
            source: ImageSource::Url {
                url: "https://example.com/i.png".to_string(),
            },
        }
    }

    /// Classify a block as one of a few coarse kinds for order assertions.
    fn kinds(blocks: &[ProtoBlock]) -> Vec<&'static str> {
        blocks
            .iter()
            .map(|b| match b {
                ProtoBlock::Text { .. } => "text",
                ProtoBlock::ToolResult { .. } => "tool_result",
                ProtoBlock::Image { .. } => "image",
                _ => "other",
            })
            .collect()
    }

    #[test]
    fn merge_two_text_users_inserts_newline_at_seam() {
        let id = MessageId::new();
        let out = normalize_messages_for_api(vec![user(id, "a"), user(MessageId::new(), "b")]);
        assert_eq!(out.len(), 1);
        match &out[0] {
            ConversationMessage::User { content, .. } => {
                assert_eq!(text_of(content), vec!["a\n", "b"]);
            }
            other => panic!("expected User, got {other:?}"),
        }
    }

    #[test]
    fn normalize_direct_bash_input_after_images_adds_newline_before_result_on_wire() {
        let command = "<bash-input>printf mobile-bash</bash-input>";
        let result =
            "<bash-stdout>mobile stdout</bash-stdout><bash-stderr>mobile stderr</bash-stderr>";
        let first_image_data = "cG5nLWZpcnN0";
        let second_image_data = "anBlZy1zZWNvbmQ=";
        let image_block = |media_type: &str, data: &str| ProtoBlock::Image {
            source: ImageSource::Base64 {
                media_type: media_type.to_owned(),
                data: data.to_owned(),
            },
        };
        let input_id = MessageId::new();
        let input = user_blocks(
            input_id,
            vec![
                image_block("image/png", first_image_data),
                image_block("image/jpeg", second_image_data),
                ProtoBlock::Text {
                    text: command.to_owned(),
                    citations: None,
                },
            ],
        );
        let output = user(MessageId::new(), result);

        let normalized = normalize_messages_for_api(vec![input, output]);
        assert_eq!(normalized.len(), 1);
        match &normalized[0] {
            ConversationMessage::User { id, content, .. } => {
                assert_eq!(id, &input_id, "the normalized turn keeps the input row id");
                assert_eq!(kinds(content), vec!["image", "image", "text", "text"]);
                assert!(matches!(
                    &content[0],
                    ProtoBlock::Image {
                        source: ImageSource::Base64 { media_type, data }
                    } if media_type == "image/png" && data == first_image_data
                ));
                assert!(matches!(
                    &content[1],
                    ProtoBlock::Image {
                        source: ImageSource::Base64 { media_type, data }
                    } if media_type == "image/jpeg" && data == second_image_data
                ));
                assert!(matches!(
                    &content[2],
                    ProtoBlock::Text { text, citations: None }
                        if text == &format!("{command}\n")
                ));
                assert!(matches!(
                    &content[3],
                    ProtoBlock::Text { text, citations: None } if text == result
                ));
            }
            other => panic!("expected normalized User, got {other:?}"),
        }

        let wire = to_llm_messages(normalized).expect("normalized Native Bash turn converts");
        assert_eq!(wire.len(), 1);
        assert_eq!(wire[0].role, "user");
        assert_eq!(wire[0].content.len(), 4);
        assert!(matches!(
            &wire[0].content[0],
            LlmBlock::Image { media_type, bytes }
                if media_type == "image/png" && bytes.as_slice() == b"png-first"
        ));
        assert!(matches!(
            &wire[0].content[1],
            LlmBlock::Image { media_type, bytes }
                if media_type == "image/jpeg" && bytes.as_slice() == b"jpeg-second"
        ));
        assert!(matches!(
            &wire[0].content[2],
            LlmBlock::Text { text, .. } if text == &format!("{command}\n")
        ));
        assert!(matches!(
            &wire[0].content[3],
            LlmBlock::Text { text, .. } if text == result
        ));
    }

    #[test]
    fn merge_hoists_tool_result_before_text() {
        // [User[Text"hi"], User[ToolResult, Text"after"]] → tool_result leads.
        let id = MessageId::new();
        let out = normalize_messages_for_api(vec![
            user_blocks(
                id,
                vec![ProtoBlock::Text {
                    text: "hi".to_string(),
                    citations: None,
                }],
            ),
            user_blocks(
                MessageId::new(),
                vec![
                    tool_result("r"),
                    ProtoBlock::Text {
                        text: "after".to_string(),
                        citations: None,
                    },
                ],
            ),
        ]);
        assert_eq!(out.len(), 1);
        match &out[0] {
            ConversationMessage::User { content, .. } => {
                // hoist: tool_result first, then the two text blocks in order.
                // No seam `\n` is added because b leads with a non-text block,
                // so the text|text adjacency never occurs at the seam.
                assert_eq!(kinds(content), vec!["tool_result", "text", "text"]);
                assert_eq!(text_of(&content[1..]), vec!["hi", "after"]);
            }
            other => panic!("expected User, got {other:?}"),
        }
    }

    #[test]
    fn merge_toolresult_user_then_image_user_keeps_toolresult_leading() {
        // The real Read-image shape: [User[ToolResult], User[Image]] → [ToolResult, Image].
        let id = MessageId::new();
        let out = normalize_messages_for_api(vec![
            user_blocks(id, vec![tool_result("file bytes")]),
            user_blocks(MessageId::new(), vec![image()]),
        ]);
        assert_eq!(out.len(), 1);
        match &out[0] {
            ConversationMessage::User { content, .. } => {
                assert_eq!(kinds(content), vec!["tool_result", "image"]);
            }
            other => panic!("expected User, got {other:?}"),
        }
    }

    #[test]
    fn hoist_preserves_relative_order_within_groups() {
        // [tr1, txtX, tr2, txtY] across two users → [tr1, tr2, txtX, txtY].
        let id = MessageId::new();
        let out = normalize_messages_for_api(vec![
            user_blocks(
                id,
                vec![
                    tool_result("tr1"),
                    ProtoBlock::Text {
                        text: "X".to_string(),
                        citations: None,
                    },
                ],
            ),
            user_blocks(
                MessageId::new(),
                vec![
                    tool_result("tr2"),
                    ProtoBlock::Text {
                        text: "Y".to_string(),
                        citations: None,
                    },
                ],
            ),
        ]);
        assert_eq!(out.len(), 1);
        match &out[0] {
            ConversationMessage::User { content, .. } => {
                assert_eq!(
                    kinds(content),
                    vec!["tool_result", "tool_result", "text", "text"]
                );
                // intra-group order preserved: tr1 before tr2, X before Y.
                match (&content[0], &content[1]) {
                    (
                        ProtoBlock::ToolResult { content: c0, .. },
                        ProtoBlock::ToolResult { content: c1, .. },
                    ) => {
                        assert_eq!(c0.string_at(""), Some("tr1"));
                        assert_eq!(c1.string_at(""), Some("tr2"));
                    }
                    _ => panic!("expected two leading tool_results"),
                }
                assert_eq!(text_of(&content[2..]), vec!["X", "Y"]);
            }
            other => panic!("expected User, got {other:?}"),
        }
    }

    #[test]
    fn seam_no_newline_when_b_leads_with_non_text() {
        // [User[Text"a"], User[ToolResult]] → hoist runs, no seam `\n`.
        let id = MessageId::new();
        let out = normalize_messages_for_api(vec![
            user_blocks(
                id,
                vec![ProtoBlock::Text {
                    text: "a".to_string(),
                    citations: None,
                }],
            ),
            user_blocks(MessageId::new(), vec![tool_result("r")]),
        ]);
        assert_eq!(out.len(), 1);
        match &out[0] {
            ConversationMessage::User { content, .. } => {
                assert_eq!(kinds(content), vec!["tool_result", "text"]);
                // text block kept its exact bytes — no trailing `\n`.
                assert_eq!(text_of(&content[1..]), vec!["a"]);
            }
            other => panic!("expected User, got {other:?}"),
        }
    }

    // ── ensure_tool_result_pairing ────────────────────────────────────────────

    fn tu(id: &str) -> ProtoBlock {
        ProtoBlock::ToolUse {
            id: ToolUseId::from(id),
            name: "Read".into(),
            input: projection(serde_json::json!({})),
            provider_id: None,
        }
    }
    fn tr(id: &str) -> ProtoBlock {
        ProtoBlock::ToolResult {
            tool_use_id: ToolUseId::from(id),
            content: "ok".into(),
            is_error: Some(false),
            provider_tool_use_id: None,
            content_blocks: None,
        }
    }
    fn asst_blocks(blocks: Vec<ProtoBlock>) -> ConversationMessage {
        ConversationMessage::Assistant {
            per_turn_effort: None,
            id: MessageId::new(),
            content: blocks,
            stop_reason: None,
            resumable: None,
        }
    }
    fn usr_blocks(blocks: Vec<ProtoBlock>) -> ConversationMessage {
        ConversationMessage::User {
            api_message_override: None,
            interrupted_by_shutdown: None,
            refused_message_id: None,
            id: MessageId::new(),
            content: blocks,
            is_meta: false,
            is_compact_summary: false,
            is_visible_in_transcript_only: false,
            turn_companion: None,
            usage_limit_note: None,
            origin: None,
            turn_origin: None,
        }
    }

    /// Clean turn → strict identity no-op.
    #[test]
    fn pairing_clean_turn_is_noop() {
        let out = ensure_tool_result_pairing(vec![
            usr_blocks(vec![ProtoBlock::Text {
                text: "go".into(),
                citations: None,
            }]),
            asst_blocks(vec![tu("toolu_a")]),
            usr_blocks(vec![tr("toolu_a")]),
        ]);
        assert_eq!(out.len(), 3);
        assert!(
            matches!(&out[1], ConversationMessage::Assistant { content, .. } if content.len() == 1)
        );
        assert!(matches!(&out[2], ConversationMessage::User { content, .. }
            if content.len() == 1 && matches!(content[0], ProtoBlock::ToolResult { .. })));
    }

    /// A tool_use with no matching tool_result → synthetic error result injected.
    #[test]
    fn pairing_missing_result_synthesizes_error() {
        let out = ensure_tool_result_pairing(vec![
            asst_blocks(vec![tu("toolu_x")]),
            usr_blocks(vec![ProtoBlock::Text {
                text: "next".into(),
                citations: None,
            }]),
        ]);
        let ConversationMessage::User { content, .. } = &out[1] else {
            panic!("expected user");
        };
        match &content[0] {
            ProtoBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
                ..
            } => {
                assert_eq!(tool_use_id.as_str(), "toolu_x");
                assert!(is_error.unwrap_or(false));
                assert_eq!(
                    content.string_at(""),
                    Some("[Tool result missing due to internal error]")
                );
            }
            other => panic!("expected synthetic tool_result, got {other:?}"),
        }
    }

    /// An orphaned tool_result (no matching tool_use) → stripped.
    #[test]
    fn pairing_orphaned_result_is_stripped() {
        let out = ensure_tool_result_pairing(vec![
            asst_blocks(vec![tu("toolu_a")]),
            usr_blocks(vec![tr("toolu_a"), tr("toolu_ORPHAN")]),
        ]);
        let ConversationMessage::User { content, .. } = &out[1] else {
            panic!("expected user");
        };
        let ids: Vec<&str> = content
            .iter()
            .filter_map(|b| match b {
                ProtoBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(ids, vec!["toolu_a"], "orphan stripped: {content:?}");
    }

    /// Leading orphaned tool_result (resume mid-turn, no preceding assistant)
    /// → replaced by the placeholder text.
    #[test]
    fn pairing_leading_orphan_stripped_to_placeholder() {
        let out = ensure_tool_result_pairing(vec![usr_blocks(vec![tr("toolu_gone")])]);
        assert_eq!(out.len(), 1);
        let ConversationMessage::User { content, .. } = &out[0] else {
            panic!("expected user");
        };
        assert!(matches!(&content[0], ProtoBlock::Text { text, ..}
            if text == "[Orphaned tool result removed due to conversation resume]"));
    }

    // ── mergeAssistantMessages + stripAdvisorBlocks (followup) ────────────────

    /// Consecutive `Assistant` messages (the per-content-block streaming lines)
    /// re-collapse to one turn on the wire, keeping the first id and block order.
    #[test]
    fn consecutive_assistants_merge_into_one() {
        let first = MessageId::new();
        let out = normalize_messages_for_api(vec![
            ConversationMessage::Assistant {
                per_turn_effort: None,
                id: first,
                content: vec![ProtoBlock::Text {
                    text: "hi".into(),
                    citations: None,
                }],
                stop_reason: None,
                resumable: None,
            },
            asst_blocks(vec![tu("toolu_a")]),
        ]);
        assert_eq!(out.len(), 1, "split assistant lines re-merge: {out:?}");
        match &out[0] {
            ConversationMessage::Assistant { id, content, .. } => {
                assert_eq!(id, &first, "keeps the first line's id");
                assert!(matches!(content[0], ProtoBlock::Text { .. }));
                assert!(matches!(content[1], ProtoBlock::ToolUse { .. }));
            }
            other => panic!("expected merged Assistant, got {other:?}"),
        }
    }

    /// A tool_result `user` line between assistant turns is a real boundary —
    /// the assistants must NOT merge across it.
    #[test]
    fn tool_result_user_separates_assistant_turns_no_merge() {
        let out = normalize_messages_for_api(vec![
            asst_blocks(vec![ProtoBlock::Text {
                text: "t1".into(),
                citations: None,
            }]),
            usr_blocks(vec![tr("toolu_a")]),
            asst_blocks(vec![ProtoBlock::Text {
                text: "t2".into(),
                citations: None,
            }]),
        ]);
        assert_eq!(out.len(), 3);
        assert!(matches!(out[0], ConversationMessage::Assistant { .. }));
        assert!(matches!(out[1], ConversationMessage::User { .. }));
        assert!(matches!(out[2], ConversationMessage::Assistant { .. }));
    }

    /// `connector_text` + `advisor_tool_result` are stripped before the wire;
    /// `redacted_thinking` + `server_tool_use` are kept (they round-trip).
    #[test]
    fn advisor_and_connector_stripped_redacted_and_server_kept() {
        let out = normalize_messages_for_api(vec![asst_blocks(vec![
            ProtoBlock::Text {
                text: "x".into(),
                citations: None,
            },
            ProtoBlock::RedactedThinking { data: "op".into() },
            ProtoBlock::ServerToolUse {
                id: "s1".into(),
                name: "web_search".into(),
                input: projection(serde_json::json!({})),
            },
            ProtoBlock::ConnectorText {
                connector_text: "c".into(),
                signature: None,
            },
            ProtoBlock::AdvisorToolResult {
                tool_use_id: "s1".into(),
                content: projection(serde_json::json!({})),
                is_error: false,
            },
        ])]);
        let ConversationMessage::Assistant { content, .. } = &out[0] else {
            panic!("expected assistant");
        };
        assert_eq!(content.len(), 3, "connector+advisor stripped: {content:?}");
        assert!(matches!(content[0], ProtoBlock::Text { .. }));
        assert!(matches!(content[1], ProtoBlock::RedactedThinking { .. }));
        assert!(matches!(content[2], ProtoBlock::ServerToolUse { .. }));
    }

    fn tool_reference_result(names: &[&str]) -> ConversationMessage {
        usr_blocks(vec![ProtoBlock::ToolResult {
            tool_use_id: ToolUseId::from("toolu_search"),
            content: String::new().into(),
            is_error: Some(false),
            provider_tool_use_id: None,
            content_blocks: Some(projection(serde_json::Value::Array(
                names
                    .iter()
                    .map(|name| serde_json::json!({"type": "tool_reference", "tool_name": name}))
                    .collect(),
            ))),
        }])
    }

    #[test]
    fn disabled_tool_search_strips_references_with_placeholder() {
        let out = normalize_messages_for_api_with_tool_search(
            vec![tool_reference_result(&["mcp__x__read"])],
            false,
            None,
        );
        let ConversationMessage::User { content, .. } = &out[0] else {
            panic!("expected user");
        };
        let ProtoBlock::ToolResult {
            content_blocks: Some(blocks),
            ..
        } = &content[0]
        else {
            panic!("expected structured tool result");
        };
        assert_eq!(
            projected_value(blocks),
            serde_json::json!([{
                "type": "text",
                "text": "[Tool references removed - tool search not enabled]"
            }])
        );
        assert_eq!(content.len(), 1, "disabled mode adds no turn boundary");
    }

    #[test]
    fn enabled_tool_search_filters_unavailable_refs_and_adds_boundary() {
        let available = std::collections::HashSet::from(["mcp__x__read".to_string()]);
        let out = normalize_messages_for_api_with_tool_search(
            vec![tool_reference_result(&["mcp__x__read", "mcp__gone__write"])],
            true,
            Some(&available),
        );
        let ConversationMessage::User { content, .. } = &out[0] else {
            panic!("expected user");
        };
        let ProtoBlock::ToolResult {
            content_blocks: Some(blocks),
            ..
        } = &content[0]
        else {
            panic!("expected structured tool result");
        };
        assert_eq!(
            projected_value(blocks),
            serde_json::json!([{
                "type": "tool_reference",
                "tool_name": "mcp__x__read"
            }])
        );
        assert!(matches!(
            &content[1],
            ProtoBlock::Text { text, ..} if text == "Tool loaded."
        ));
    }

    #[test]
    fn current_tool_aliases_exclude_removed_agent_and_output_aliases() {
        let oracle: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/tool_aliases_2_1_287.json"))
                .unwrap();
        assert_eq!(oracle["aliases"].as_object().unwrap().len(), 8);
        let cases = oracle["cases"].as_array().unwrap();
        assert_eq!(cases.len(), 19);
        for case in cases {
            let input = case["input"].as_str().unwrap();
            // Preserve the native oracle; Task-to-Agent compatibility is excluded
            // from the current product contract at this import boundary.
            if input == "Task" {
                continue;
            }
            let expected = case["expected"].as_str().unwrap();
            let available = std::collections::HashSet::from([expected.to_owned()]);
            let out = normalize_messages_for_api_with_tool_search(
                vec![tool_reference_result(&[input])],
                true,
                Some(&available),
            );
            let ConversationMessage::User { content, .. } = &out[0] else {
                panic!("expected user")
            };
            let ProtoBlock::ToolResult {
                content_blocks: Some(blocks),
                ..
            } = &content[0]
            else {
                panic!("expected tool result")
            };
            assert_eq!(
                blocks,
                &projection(serde_json::json!([{"type":"tool_reference", "tool_name":input}])),
                "native mapped {input} to {expected}"
            );
        }
        let available = std::collections::HashSet::from([
            "Agent".to_string(),
            "TaskStop".to_string(),
            "TaskOutput".to_string(),
            "SendUserMessage".to_string(),
        ]);
        let out = normalize_messages_for_api_with_tool_search(
            vec![tool_reference_result(&[
                "Task",
                "KillShell",
                "BashOutputTool",
                "Brief",
            ])],
            true,
            Some(&available),
        );
        let ConversationMessage::User { content, .. } = &out[0] else {
            panic!("expected user")
        };
        let ProtoBlock::ToolResult {
            content_blocks: Some(blocks),
            ..
        } = &content[0]
        else {
            panic!("expected structured tool result")
        };
        assert_eq!(
            blocks,
            &projection(serde_json::json!([
                {"type":"tool_reference", "tool_name":"KillShell"},
                {"type":"tool_reference", "tool_name":"Brief"}
            ])),
            "removed Task and BashOutputTool aliases must not authorize current references"
        );
    }

    #[test]
    fn request_sources_exclude_rows_before_compact_boundary() {
        let discarded_id = MessageId::new();
        let current_id = MessageId::new();
        let messages = ConversationMessagesWithSources::new(vec![
            user(discarded_id, "discarded before compaction"),
            ConversationMessage::System {
                id: MessageId::new(),
                content: "Conversation compacted".into(),
                subtype: Some("compact_boundary".to_string()),
                api_system: None,
                compact_metadata: None,
                model_fallback: None,
                refusal_fallback: None,
            },
            user(current_id, "current summary"),
        ]);
        let normalized = normalize_messages_for_api_with_tool_search_and_sources(
            messages,
            &HashSet::new(),
            &std::collections::HashMap::new(),
            true,
            None,
        );
        let paired = ensure_tool_result_pairing_with_sources(normalized);
        let sources = paired.contributing_message_ids();
        assert!(!sources.contains(&discarded_id));
        assert!(sources.contains(&current_id));
    }

    #[test]
    fn request_sources_follow_blocks_removed_after_user_merge() {
        let discarded_id = MessageId::new();
        let retained_id = MessageId::new();
        let merged = normalize_messages_for_api_with_tool_search_and_sources(
            ConversationMessagesWithSources::new(vec![
                ConversationMessage::User {
                    id: discarded_id,
                    content: vec![tr("toolu_orphan")],
                    is_meta: true,
                    is_compact_summary: false,
                    is_visible_in_transcript_only: false,
                    turn_companion: None,
                    usage_limit_note: None,
                    origin: None,
                    turn_origin: None,
                    api_message_override: None,
                    interrupted_by_shutdown: None,
                    refused_message_id: None,
                },
                user(retained_id, "ordinary user content"),
            ]),
            &HashSet::new(),
            &std::collections::HashMap::new(),
            true,
            None,
        );
        let paired = ensure_tool_result_pairing_with_sources(merged);
        let sources = paired.contributing_message_ids();
        assert!(!sources.contains(&discarded_id));
        assert!(sources.contains(&retained_id));
        assert!(matches!(
            &paired.messages[0],
            ConversationMessage::User { content, .. }
                if text_of(content).contains(&"ordinary user content")
        ));
    }
}

#[test]
fn queued_api_system_rows_merge_exact_text_and_admission_sources() {
    let first = lingxi_core::types::MessageId::new();
    let second = lingxi_core::types::MessageId::new();
    let row = |id, units: Vec<u16>| {
        ConversationMessage::api_system(
            id,
            lingxi_core::types::ApiSystemMessage {
                content: vec![ProtoBlock::TextJsUtf16 {
                    text: String::from_utf16_lossy(&units),
                    utf16_code_units: units,
                    citations: None,
                }],
                output_config: None,
            },
        )
    };
    let normalized = normalize_messages_for_api_with_tool_search_and_sources(
        ConversationMessagesWithSources::new(vec![
            row(first, vec![0xD800]),
            row(second, vec![0xD801]),
        ]),
        &HashSet::new(),
        &std::collections::HashMap::new(),
        false,
        None,
    );
    assert_eq!(normalized.messages.len(), 1);
    assert_eq!(
        normalized.contributing_message_ids(),
        HashSet::from([first, second])
    );
    let messages = to_llm_messages(normalized.messages).unwrap();
    assert_eq!(messages[0].role, "system");
    assert!(
        matches!(&messages[0].content[0],LlmBlock::TextJsUtf16 {utf16_code_units,..} if utf16_code_units==&vec![0xD800,10,10,0xD801])
    );
}

#[test]
fn ordinary_user_text_seam_preserves_utf16_for_all_text_block_pairs() {
    let make_user = |id, content| ConversationMessage::User {
        api_message_override: None,
        interrupted_by_shutdown: None,
        refused_message_id: None,
        id,
        content: vec![content],
        is_meta: false,
        is_compact_summary: false,
        is_visible_in_transcript_only: false,
        turn_companion: None,
        usage_limit_note: None,
        origin: None,
        turn_origin: None,
    };
    let text_block = |js_utf16: bool, prefix: &str, unpaired: u16| {
        let citations = Some(Some(
            lingxi_core::types::utf16_json::Utf16JsonProjection::parse(r#"{"source":"preserved"}"#)
                .unwrap(),
        ));
        if js_utf16 {
            ProtoBlock::TextJsUtf16 {
                text: String::from_utf16_lossy(&[unpaired]),
                utf16_code_units: vec![unpaired],
                citations,
            }
        } else {
            ProtoBlock::Text {
                text: prefix.to_owned(),
                citations,
            }
        }
    };

    for (left_is_utf16, right_is_utf16) in
        [(false, false), (false, true), (true, false), (true, true)]
    {
        let left_id = MessageId::new();
        let right_id = MessageId::new();
        let normalized = normalize_messages_for_api_with_tool_search_and_sources(
            ConversationMessagesWithSources::new(vec![
                make_user(left_id, text_block(left_is_utf16, "left", 0xD800)),
                make_user(right_id, text_block(right_is_utf16, "right", 0xD801)),
            ]),
            &HashSet::new(),
            &std::collections::HashMap::new(),
            false,
            None,
        );

        assert_eq!(normalized.messages.len(), 1);
        assert_eq!(
            normalized.contributing_message_ids(),
            HashSet::from([left_id, right_id])
        );
        assert_eq!(normalized.block_sources[0].len(), 2);
        assert_eq!(normalized.block_sources[0][0], HashSet::from([left_id]));
        assert_eq!(normalized.block_sources[0][1], HashSet::from([right_id]));

        let llm_messages = to_llm_messages(normalized.messages).unwrap();
        let content = &llm_messages[0].content;
        assert_eq!(content.len(), 2);
        if left_is_utf16 {
            assert!(matches!(
                &content[0],
                LlmBlock::TextJsUtf16 { text, utf16_code_units, citations: Some(Some(citations)), .. }
                    if text == "\u{FFFD}\n"
                        && utf16_code_units == &[0xD800, b'\n' as u16]
                        && citations.as_json_source() == r#"{"source":"preserved"}"#
            ));
        } else {
            assert!(matches!(
                &content[0],
                LlmBlock::Text { text, citations: Some(Some(citations)), .. }
                    if text == "left\n"
                        && citations.as_json_source() == r#"{"source":"preserved"}"#
            ));
        }
        if right_is_utf16 {
            assert!(matches!(
                &content[1],
                LlmBlock::TextJsUtf16 { text, utf16_code_units, citations: Some(Some(citations)), .. }
                    if text == "\u{FFFD}"
                        && utf16_code_units == &[0xD801]
                        && citations.as_json_source() == r#"{"source":"preserved"}"#
            ));
        } else {
            assert!(matches!(
                &content[1],
                LlmBlock::Text { text, citations: Some(Some(citations)), .. }
                    if text == "right"
                        && citations.as_json_source() == r#"{"source":"preserved"}"#
            ));
        }
    }
}
