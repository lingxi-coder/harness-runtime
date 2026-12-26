use super::*;
use tool_api::{
    test_support::{fresh_ctx, fresh_tx},
    ToolRegistry, ToolRegistryView,
};

fn registry(owner: BrowserTool) -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    registry.set_main_loop_model(Some("claude-sonnet-4-6".into()));
    protocol::register(&mut registry, Arc::new(owner));
    registry
}

fn context() -> ToolUseContext {
    let mut ctx = fresh_ctx();
    ctx.available_tool_names = Some(protocol::tool_names().into_iter().map(Into::into).collect());
    ctx
}

async fn call(
    registry: &ToolRegistry,
    action: &str,
    input: Value,
    ctx: ToolUseContext,
) -> Result<ToolCallResult, ToolError> {
    registry
        .find_by_name(&format!("mcp__claude-in-chrome__{action}"))
        .expect("live host member")
        .call(crate::test_projection(&input), ctx, fresh_tx())
        .await
}

#[tokio::test]
async fn browser_358_native_descriptors_survive_registry_and_provider_encoding() {
    use lingxi_llm_client::{
        protocol::{ChatRequest, JsonPayload, ProviderProfile, ToolSpec},
        AnthropicMessagesCodec, CodecContext, EncodeRequest, RequestMode, WireCodec,
    };
    use sha2::{Digest, Sha256};
    let mut registry = registry(BrowserTool {
        descriptor: "/absent".into(),
        instance_id: "test".into(),
        resolver: resolver(vec![]),
    });
    registry.replace_mcp_tools(Vec::new());
    let native = ToolStaticContext::default();
    let available = registry.available_tools(&native);
    assert_eq!(available.len(), 15);
    let owner = registry.find_registered("browser").unwrap();
    let input = crate::test_projection(&json!({}));
    for tool in &available {
        assert!(tool.is_mcp() && tool.should_defer());
        assert_eq!(tool.mcp_server_provenance().unwrap().source, "builtin");
        assert!(Arc::ptr_eq(&tool.computer_control_owner().unwrap(), &owner));
        assert_eq!(tool.mcp_deny_aliases()[0], "browser");
        assert_eq!(tool.native_computer_capabilities(), None);
        if tool.name() != "mcp__claude-in-chrome__browser_batch" {
            for schema in [
                tool.headless_validation_schema(&input),
                tool.input_validation_schema(),
            ] {
                assert_eq!(
                    schema.to_json_string().unwrap(),
                    tool.input_schema().to_json_string().unwrap(),
                    "{} must validate its full input before hooks",
                    tool.name()
                );
            }
        }
    }
    assert_eq!(
        registry
            .find_by_name("mcp__claude-in-chrome__read_page")
            .unwrap()
            .max_result_size_chars(),
        60_000
    );
    let corpus = JsonPayload::parse(include_str!("../../fixtures/browser-2.1.347.json")).unwrap();
    let mut expected = Vec::new();
    for index in 0..20 {
        let path = |key| format!("/{index}/{key}");
        let raw = |key| corpus.raw_source_at(&path(key)).unwrap();
        let name = format!(
            "mcp__claude-in-chrome__{}",
            serde_json::from_str::<String>(&raw("name")).unwrap()
        );
        if protocol::tool_names().contains(&name) {
            expected.push((name, raw("description"), raw("inputSchema")));
        }
    }
    expected.sort_by(|a, b| tool_api::wire::locale_cmp(&a.0, &b.0));
    assert_eq!(expected.len(), available.len());
    let opts = PromptOptions::default();
    let definitions = tool_api::wire::tools_to_wire(&available, &opts).await;
    let deferral =
        tool_api::defer::DeferralState::new(tool_api::defer::ToolSearchMode::Enabled, false);
    let mut first = definitions.clone();
    tool_api::wire::apply_defer_loading(&mut first, &available, &deferral);
    assert!(first.is_empty());
    deferral.mark_loaded(available.iter().map(|t| t.name()));
    let mut loaded = definitions.clone();
    tool_api::wire::apply_defer_loading(&mut loaded, &available, &deferral);
    assert_eq!(loaded.len(), expected.len());
    let profile: ProviderProfile = serde_json::from_value(json!({
        "provider_id":"anthropic","profile_name":"fixture","base_url":"https://api.anthropic.com",
        "protocol":lingxi_llm_client::protocol::ProtocolFamily::AnthropicMessages,"auth":"none","models":[],"extra":{}
    })).unwrap();
    let codec = CodecContext::new(&profile, "claude-test", RequestMode::Complete);
    // The oracle checks the ordered browser objects against actual request bytes.
    // Other tools, including the CLI's deferred placeholder, are outside this array.
    for (definitions, deferred, length, digest) in [
        (
            definitions,
            false,
            20857,
            "6c414628d50b6c3f3f22f36bc20429fe69fc10e7066de4397c6759cd098a4cca",
        ),
        (
            loaded,
            true,
            21172,
            "a6064cce222e7742a0fb91f832555eaca2db5db7de6b5b2293c27ace23cb5fe7",
        ),
    ] {
        let mut request = ChatRequest::new("claude-test");
        request.max_tokens = Some(4096);
        if deferred {
            request.tools.push(ToolSpec {
                name: "ToolSearch".into(),
                description: JsonPayload::string("Search"),
                input_schema: JsonPayload::parse(r#"{"type":"object"}"#).unwrap(),
                strict: false,
                defer_loading: false,
                native_options: Vec::new(),
                tool_type: None,
                extra: JsonPayload::default(),
            });
        }
        let start = request.tools.len();
        for definition in definitions {
            assert_eq!(definition.defer_loading, deferred);
            request.tools.push(ToolSpec {
                name: definition.name,
                description: JsonPayload::parse(&definition.description.to_json_string().unwrap())
                    .unwrap(),
                input_schema: JsonPayload::parse(
                    &definition.input_schema.to_json_string().unwrap(),
                )
                .unwrap(),
                strict: definition.strict,
                defer_loading: definition.defer_loading,
                native_options: Vec::new(),
                tool_type: None,
                extra: JsonPayload::default(),
            });
        }
        let encoded = AnthropicMessagesCodec
            .encode_request(EncodeRequest::new(&request), &codec)
            .unwrap();
        let body = JsonPayload::parse(std::str::from_utf8(&encoded.body).unwrap()).unwrap();
        let suffix = if deferred {
            r#","defer_loading":true"#
        } else {
            ""
        };
        let mut objects = Vec::new();
        for (index, (name, desc, schema)) in expected.iter().enumerate() {
            let raw = body
                .raw_source_at(&format!("/tools/{}", index + start))
                .unwrap();
            let expected = format!(
                r#"{{"name":"{name}","description":{desc},"input_schema":{schema}{suffix}}}"#
            );
            assert_eq!(raw.as_bytes(), expected.as_bytes(), "{name}");
            objects.push(raw);
        }
        let array = format!("[{}]", objects.join(","));
        assert_eq!(array.len(), length);
        assert_eq!(format!("{:x}", Sha256::digest(array.as_bytes())), digest);
    }
    let generic = ToolStaticContext {
        native_tool_prompts: Some(false),
        ..Default::default()
    };
    assert_eq!(
        registry
            .available_tools(&generic)
            .iter()
            .map(|t| t.name())
            .collect::<Vec<_>>(),
        ["browser"]
    );
    registry.set_main_loop_model(Some("gpt-6".into()));
    assert_eq!(registry.available_tools(&native)[0].name(), "browser");
    let explicit = ToolStaticContext {
        native_tool_prompts: Some(true),
        ..Default::default()
    };
    assert_eq!(registry.available_tools(&explicit).len(), 15);
    registry.set_deferral(Arc::new(tool_api::defer::DeferralState::new(
        tool_api::defer::ToolSearchMode::Enabled,
        false,
    )));
    let wire = tool_api::wire::tools_to_wire(&registry.available_tools(&explicit), &opts).await;
    registry.refresh_tool_search_view_for_context(&explicit, &wire, &wire);
    assert_eq!(registry.tool_search_view().entries().len(), 15);
    registry.refresh_tool_search_view_for_context(&generic, &wire, &wire);
    assert!(registry.tool_search_view().is_empty());
    registry.set_restricted_builtin_filter(Some(&["Read".to_owned()]));
    assert!(registry.available_tools(&explicit).is_empty());
    assert!(registry
        .find_by_name("mcp__claude-in-chrome__navigate")
        .is_none());
}

#[tokio::test]
async fn browser_358_startup_creates_only_when_empty_and_reuses_first_session_tab() {
    let host = Host::new(vec![
        (200, json!({"result":{"tabs":[]}})),
        (200, json!({"result":{"tabId":7}})),
        (200, json!({"result":{"tabs":[{"id":7},{"id":8}]}})),
        (200, json!({"result":{"text":"navigated"}})),
    ]);
    let registry = registry(host.tool(resolver(vec![])));
    let tabs = call(
        &registry,
        "tabs_context_mcp",
        json!({"createIfEmpty":true}),
        context(),
    )
    .await
    .unwrap();
    assert!(tabs
        .data
        .string_at("/0/text")
        .unwrap()
        .contains(r#""id":7"#));
    let result = call(
        &registry,
        "navigate",
        json!({"url":"example.test"}),
        context(),
    )
    .await
    .unwrap();
    assert_eq!(result.data.string_at("/0/text"), Some("navigated"));
    let context = result.data.string_at("/1/text").unwrap();
    assert!(context.starts_with("Tab context (from front-loaded tabs_context_mcp):\n"));
    assert!(context.contains(r#""id":8"#));
    let requests = host.finish();
    assert_eq!(requests[1]["action"], "tabs_create_mcp");
    assert_eq!(requests[2]["action"], "tabs");
    assert_eq!(requests[3]["action"], "navigate");
    assert_eq!(requests[3]["tabId"], 7);
}

#[tokio::test]
async fn navigate_without_tab_uses_only_session_tabs_and_one_approval_owner() {
    let host = Host::new(vec![
        (200, json!({"result":{"tabs":[]}})),
        (200, json!({"result":{"tabId":5,"url":"about:blank"}})),
        (200, ask()),
        (
            200,
            json!({"result":{"tabId":5,"url":"https://example.test/"}}),
        ),
        (200, json!({"result":{"text":"Visible text"}})),
    ]);
    let approval = resolver(vec!["Browsing https://example.test".into()]);
    let registry = registry(host.tool(approval.clone()));
    let ctx = context();
    let result = call(
        &registry,
        "navigate",
        json!({"url":"example.test"}),
        ctx.clone(),
    )
    .await
    .unwrap();
    assert!(!result.is_error);
    let output = result.data.to_json_string().unwrap();
    assert!(output.contains("Tab context (from front-loaded tabs_context_mcp)"));
    assert!(!output.contains("nonce") && !output.contains(TOKEN));
    let text = call(&registry, "get_page_text", json!({"tabId":5}), ctx)
        .await
        .unwrap();
    assert_eq!(text.data.string_at("/0/text"), Some("Visible text"));
    assert_eq!(approval.requests.lock().unwrap().len(), 1);
    let requests = host.finish();
    assert!(requests
        .iter()
        .all(|r| r["sessionId"] == requests[0]["sessionId"]));
    assert_eq!(requests[0]["action"], "tabs");
    assert_eq!(requests[1]["action"], "tabs_create_mcp");
    assert_eq!(requests[2]["url"], "https://example.test");
    assert_eq!(requests[2]["tabId"], 5);
    assert_eq!(requests[3]["approved"], true);
    assert_eq!(requests[4]["action"], "get_page_text");
}

#[tokio::test]
async fn batch_preserves_image_order_and_stops_at_the_first_refusal() {
    let mut png = std::io::Cursor::new(vec![]);
    image::DynamicImage::new_rgb8(4, 4)
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
    let encoded = base64::engine::general_purpose::STANDARD.encode(png.into_inner());
    let host = Host::new(vec![
        (200, json!({"result":{"text":"before"}})),
        (
            200,
            json!({"result":{"image":{"data":encoded,"mimeType":"image/png"},"viewport":{"width":8,"height":8,"offsetX":10,"offsetY":20}}}),
        ),
        (200, ask()),
        (400, json!({"error":"denied"})),
    ]);
    let registry = registry(host.tool(resolver(vec![])));
    let result = call(
        &registry,
        "browser_batch",
        json!({"actions":[
            {"name":"read_page","input":{"tabId":7}},
            {"name":"computer","input":{"action":"zoom","tabId":7,"region":[10,20,18,28],"save_to_disk":true}},
            {"name":"form_input","input":{"tabId":7,"ref":"ref_1","value":"test"}},
            {"name":"tabs_close_mcp","input":{"tabId":7}}
        ]}),
        context(),
    )
    .await
    .unwrap();
    assert!(result.is_error);
    assert_eq!(result.data.string_at("/0/text"), Some("before"));
    assert_eq!(result.data.string_at("/1/type"), Some("image"));
    assert!(result
        .data
        .string_at("/2/text")
        .unwrap()
        .contains("offsetX"));
    assert_eq!(
        result.data.string_at("/4/text"),
        Some("Browser access was denied.")
    );
    assert!(result
        .data
        .string_at("/3/text")
        .unwrap()
        .contains("save_to_disk had no effect"));
    let blocks = tool_api::tool_result_media::media_content_blocks(&result.data).unwrap();
    assert_eq!(
        blocks[1].string_at("/source/data"),
        result.data.string_at("/1/data")
    );
    let requests = host.finish();
    assert_eq!(requests[1]["action"], "computer");
    assert_eq!(requests[1]["operation"], "zoom");
    assert!(requests[1].get("save_to_disk").is_none());
    assert_eq!(requests[3]["approved"], false);
    assert_eq!(requests.len(), 4);
}

// Keep the listener live during preflight. A rejected action that reaches the
// host will consume the one response reserved for this final read.
async fn assert_first_request_is_probe(host: Host, registry: &ToolRegistry) {
    call(registry, "tabs_context_mcp", json!({}), context())
        .await
        .unwrap();
    let requests = host.finish();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["action"], "tabs");
}

#[tokio::test]
async fn malformed_browser_batch_matches_358_mcp_errors_without_host_io() {
    let host = Host::new(vec![(200, json!({"result":{"tabs":[]}}))]);
    let registry = registry(host.tool(resolver(vec![])));
    let batch = registry
        .find_by_name("mcp__claude-in-chrome__browser_batch")
        .unwrap();
    assert_eq!(
        batch.input_schema().string_at("/properties/actions/type"),
        Some("array")
    );
    // Both pre-hook and final dispatch must reach the server's own validation.
    let invalid = crate::test_projection(&json!({"actions":null}));
    for schema in [
        batch.headless_validation_schema(&invalid),
        batch.input_validation_schema(),
    ] {
        assert_eq!(schema.to_json_string().unwrap(), r#"{"type":"object"}"#);
    }
    for (input, expected) in [
        (
            json!({"actions":null}),
            "browser_batch: actions must be an array",
        ),
        (
            json!({"actions":[{}]}),
            "browser_batch: every action needs a string tool name (and batches don't nest)",
        ),
        (
            json!({"actions":[
                {"name":"tabs_create_mcp","input":{}},
                {"name":"browser_batch","input":{"actions":[]}}
            ]}),
            "browser_batch: every action needs a string tool name (and batches don't nest)",
        ),
    ] {
        let error = call(&registry, "browser_batch", input, context())
            .await
            .unwrap_err();
        assert_eq!(error.model_facing_message().string_at(""), Some(expected));
    }
    assert_first_request_is_probe(host, &registry).await;
}

#[tokio::test]
async fn browser_preflight_rejects_hidden_nested_and_host_fields_before_io() {
    let host = Host::new(vec![(200, json!({"result":{"tabs":[]}}))]);
    let registry = registry(host.tool(resolver(vec![])));
    for field in [
        "reason",
        "sessionId",
        "approvalNonce",
        "approved",
        "operation",
        "expectedOrigin",
        "policy",
        "method",
        "params",
    ] {
        let mut input = json!({"action":"screenshot","tabId":1});
        input[field] = json!(true);
        assert!(
            matches!(
                call(&registry, "computer", input, context()).await,
                Err(ToolError::InvalidInput(_))
            ),
            "{field}"
        );
    }
    for actions in [
        json!([{"name":"browser_batch","input":{"actions":[]}}]),
        json!([{"name":"navigate","input":{"url":"example.test"}}]),
        json!([{"name":"read_page","input":{"tabId":1}},{"name":"form_input","input":{"tabId":2,"ref":"ref_1","value":"a"}}]),
        json!([{"name":"computer","input":{"tabId":1,"action":"screenshot","approved":true}}]),
        json!([{"name":"read_page","input":{"tabId":-1}}]),
        json!([{"name":"javascript_tool","input":{"tabId":7,"action":"other","text":"1"}}]),
    ] {
        assert!(matches!(
            call(
                &registry,
                "browser_batch",
                json!({"actions":actions}),
                context()
            )
            .await,
            Err(ToolError::InvalidInput(_))
        ));
    }
    let mut ctx = context();
    ctx.available_tool_names = Some(vec!["mcp__claude-in-chrome__browser_batch".into()]);
    assert!(matches!(
        call(
            &registry,
            "browser_batch",
            json!({"actions":[{"name":"read_page","input":{"tabId":1}}]}),
            ctx
        )
        .await,
        Err(ToolError::PermissionDenied(_))
    ));
    assert!(matches!(
        call(&registry, "navigate", json!({"url":"back"}), context()).await,
        Err(ToolError::InvalidInput(_))
    ));
    assert_first_request_is_probe(host, &registry).await;
}
