use super::*;

#[tokio::test]
async fn recorded_prompt_scopes_audio_to_one_main_projection() {
    use crate::recorded_prompt::{bind, stage};
    use base64::{Engine, engine::general_purpose::STANDARD};
    use lingxi_core::types::MessageId;
    use lingxi_llm_client::protocol::ContentBlock;
    let service = make_adapter_for_protocol_with_transport(
        ProtocolFamily::GeminiGenerateContent,
        ProviderId::Gemini,
        "https://generativelanguage.googleapis.com",
        "fixture",
        "gemini-fixture",
        FakeTransport::always(ProviderResponse::json(200, ok_response_json())),
    );
    let mut bytes = b"RIFF&\x00\x00\x00WAVEfmt ".to_vec();
    for n in [16u32, 65537, 16000, 32000, 1048578] {
        bytes.extend(n.to_le_bytes());
    }
    bytes.extend(b"data\x02\0\0\0ab");
    let wav = STANDARD.encode(&bytes);
    for i in 0..44 {
        let mut broken = bytes.clone();
        broken[i] ^= 1;
        assert!(
            stage(
                "session".into(),
                "fixture".into(),
                "gemini-fixture".into(),
                String::new(),
                STANDARD.encode(broken)
            )
            .is_err()
        );
    }
    for question in ["", "identify this"] {
        let row = MessageId::new();
        let caption = stage(
            "session".into(),
            "fixture".into(),
            "gemini-fixture".into(),
            question.into(),
            wav.clone(),
        )
        .unwrap();
        assert!(!caption.contains(&wav));
        assert!(bind("other", &caption, row).is_none());
        let guard = bind("session", &caption, row).unwrap();
        let build = |id, main: bool| {
            let mut request = MessagesCreateRequest::new(
                "gemini-fixture",
                None,
                None,
                vec![ConversationMessage::user(id, caption.clone())],
                vec![],
            );
            request.opts.query_source = main.then(|| "sdk".to_string());
            service
                .build_main_message_request(request, false)
                .unwrap()
                .0
        };
        assert!(build(row, false).execution.recorded_destination.is_none());
        assert!(
            build(MessageId::new(), true)
                .execution
                .recorded_destination
                .is_none()
        );
        let mut req = build(row, true);
        let runtime = service.client();
        let route = runtime.resolve_media_route(&req.input.model, req.profile.as_deref()).unwrap().main;
        let target = req.execution.recorded_destination.as_mut().unwrap();
        target.1 = route.profile_name;
        target.2 = route.request_model;
        req.execution.request_session_id = Some("other".into());
        assert!(crate::recorded_prompt::validate_attempt(&mut req, &runtime).is_err());
        req.execution.request_session_id = Some("session".into());
        crate::recorded_prompt::validate_attempt(&mut req, &runtime).unwrap();
        req.execution.recorded_destination.as_mut().unwrap().1 = "other".into();
        assert!(crate::recorded_prompt::validate_attempt(&mut req, &runtime).is_err());
        assert!(req.execution.recorded_destination.is_some());
        let content = &req.input.messages.last().unwrap().content;
        assert!(matches!(content.last(),Some(ContentBlock::Audio{data,..}) if data==&wav));
        assert_eq!(content.len(), if question.is_empty() { 1 } else { 2 });
        if !question.is_empty() {
            assert!(matches!(&content[0],ContentBlock::Text{text,..} if text==question));
        }
        assert!(build(row, true).execution.recorded_destination.is_none());
        drop(guard);
        let cancelled = stage(
            "session".into(),
            "fixture".into(),
            "gemini-fixture".into(),
            question.into(),
            wav.clone(),
        )
        .unwrap();
        drop(bind("session", &cancelled, row).unwrap());
        assert!(bind("session", &cancelled, row).is_none());
    }
}

#[test]
fn scoped_team_media_reaches_only_the_authorized_source_in_the_main_request() {
    use lingxi_core::types::MessageId;
    use lingxi_llm_client::protocol::{ContentBlock, VideoSource};

    let source = MessageId::new();
    let media = vec![
        ContentBlock::Audio {
            format: "wav".into(),
            data: "UklGRg==".into(),
        },
        ContentBlock::Video {
            source: VideoSource::Base64 {
                data: "ZnR5cA==".into(),
                media_type: "video/mp4".into(),
            },
        },
    ];
    let service = make_adapter_for_protocol_with_transport(
        ProtocolFamily::GeminiGenerateContent,
        ProviderId::Gemini,
        "https://generativelanguage.googleapis.com",
        "fixture",
        "gemini-fixture",
        FakeTransport::always(ProviderResponse::json(200, ok_response_json())),
    )
    .with_scoped_user_media(Some((source, media.into())));
    for (query_source, current, expected) in [
        (Some("sdk"), source, 2),
        (None, source, 0),
        (Some("sdk"), MessageId::new(), 0),
    ] {
        let mut request = MessagesCreateRequest::new(
            "gemini-fixture",
            None,
            None,
            vec![ConversationMessage::user(current, "Attachment".into())],
            vec![],
        );
        request.opts.query_source = query_source.map(str::to_owned);
        let request = service
            .build_main_message_request(request, false)
            .unwrap()
            .0;
        let count = request
            .input
            .messages
            .iter()
            .flat_map(|message| &message.content)
            .filter(|block| {
                matches!(
                    block,
                    ContentBlock::Audio { .. } | ContentBlock::Video { .. }
                )
            })
            .count();
        assert_eq!(count, expected);
    }
}

#[test]
fn scoped_team_media_keeps_current_files_when_an_older_pdf_would_exceed_gemini_budget() {
    use lingxi_core::types::{
        ContentBlock as HistoryBlock, DocumentSource as HistoryDocument, MessageId,
    };
    use lingxi_llm_client::{
        codecs::{CodecContext, EncodeRequest, RequestMode, WireCodec},
        protocol::{ContentBlock, DocumentSource, VideoSource},
        GeminiCodec,
    };

    let source = MessageId::new();
    let media = vec![
        ContentBlock::Audio {
            format: "wav".into(),
            data: "AAAA".repeat(350_000),
        },
        ContentBlock::Video {
            source: VideoSource::Base64 {
                data: "AAAA".repeat(2_800_000),
                media_type: "video/mp4".into(),
            },
        },
    ];
    let service = make_adapter_for_protocol_with_transport(
        ProtocolFamily::GeminiGenerateContent,
        ProviderId::Gemini,
        "https://generativelanguage.googleapis.com",
        "fixture",
        "gemini-fixture",
        FakeTransport::always(ProviderResponse::json(200, ok_response_json())),
    )
    .with_scoped_user_media(Some((source, media.into())));

    fn with_pdf(id: MessageId, label: &str, repeats: usize) -> ConversationMessage {
        let mut message = ConversationMessage::user(id, label.into());
        if let ConversationMessage::User { content, .. } = &mut message {
            content.push(HistoryBlock::Document {
                source: HistoryDocument::Base64 {
                    media_type: "application/pdf".into(),
                    data: "AAAA".repeat(repeats),
                },
            });
        }
        message
    }
    let mut request = MessagesCreateRequest::new(
        "gemini-fixture",
        None,
        None,
        vec![
            with_pdf(MessageId::new(), "Earlier PDF", 2_800_000),
            with_pdf(source, "Current PDF and media", 2),
        ],
        vec![],
    );
    request.opts.query_source = Some("sdk".into());
    let request = service
        .build_main_message_request(request, false)
        .unwrap()
        .0;
    let blocks: Vec<_> = request
        .input
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .collect();
    assert_eq!(
        blocks
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Document {
                    source: DocumentSource::Base64 { data, .. },
                    ..
                } => Some(data.len()),
                _ => None,
            })
            .collect::<Vec<_>>(),
        [8]
    );
    assert!(blocks.iter().any(
        |block| matches!(block, ContentBlock::Text { text, .. } if text.contains("Earlier PDF"))
    ));
    assert!(blocks
        .iter()
        .any(|block| matches!(block, ContentBlock::Audio { .. })));
    assert!(blocks
        .iter()
        .any(|block| matches!(block, ContentBlock::Video { .. })));
    let context = CodecContext::new(
        request
            .execution
            .prompt_projection_profile
            .as_ref()
            .unwrap(),
        "gemini-fixture",
        RequestMode::Complete,
    );
    let size = GeminiCodec
        .encoded_body_len(EncodeRequest::new(&request.input), &context)
        .unwrap();
    assert!(size < 20_000_000);
}

#[tokio::test]
async fn token_count_projects_deferred_system_through_real_service_paths() {
    use lingxi_llm_client::providers::anthropic::system_prompt::SystemPromptInput;
    let transport = FakeTransport::always(ProviderResponse::json(
        200,
        serde_json::json!({"input_tokens":2095}),
    ));
    let service = make_adapter(transport.clone());
    assert_eq!(
        service
            .count_tokens(
                "claude-sonnet-4-20250514",
                None,
                Some("count this system"),
                vec![],
                vec![]
            )
            .await
            .unwrap(),
        2095
    );
    assert_eq!(
        transport
            .seen_body(0)
            .string_at("/system/0/text")
            .as_deref(),
        Some("count this system")
    );
    service
        .count_tokens_exact(
            "claude-sonnet-4-20250514",
            None,
            Some("count exact system"),
            vec![],
            vec![],
        )
        .await
        .unwrap();
    assert_eq!(
        transport
            .seen_body(1)
            .string_at("/system/0/text")
            .as_deref(),
        Some("count exact system")
    );
    let source = SystemPromptInput::source_vector(
        vec![PromptText::from_utf16(vec![
            b'A' as u16,
            0xd800,
            b'B' as u16,
        ])],
        Some(PromptText::from_string("dynamic source")),
        None,
    );
    for stream in [false, true] {
        let (request, _) = service
            .build_main_message_request(
                MessagesCreateRequest::new(
                    "claude-sonnet-4-20250514",
                    None,
                    Some(source.clone()),
                    vec![ConversationMessage::user(
                        lingxi_core::types::MessageId::new(),
                        "hello".into(),
                    )],
                    vec![],
                ),
                stream,
            )
            .unwrap();
        let generated = service.client().prepare(&request).await.unwrap();
        let counted = service
            .client()
            .prepare_count_tokens(&request)
            .await
            .unwrap();
        let generated = &generated.provider_request.body_json;
        let text = counted.body_json.payload_at("/system/0/text").unwrap();
        assert_eq!(text, generated.payload_at("/system/0/text").unwrap());
        assert!(text.root_string_code_units().unwrap().starts_with(&[
            b'A' as u16,
            0xd800,
            b'B' as u16
        ]));
        crate::model::count_tokens::try_count_tokens_exact(
            service.client().as_ref(),
            transport.clone(),
            &request,
        )
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn non_messages_count_and_first_generation_admit_the_same_large_system() {
    use lingxi_llm_client::providers::anthropic::system_prompt::SystemPromptInput;
    let (service, transport) = context_policy_fixture(100);
    let system = "large system ".repeat(200);
    let without = service
        .count_tokens("m", Some("context-policy-test"), None, vec![], vec![])
        .await
        .unwrap();
    let with = service
        .count_tokens(
            "m",
            Some("context-policy-test"),
            Some(&system),
            vec![],
            vec![],
        )
        .await
        .unwrap();
    assert!(with > without + 100);
    for stream in [false, true] {
        let source = SystemPromptInput::custom_prompt(PromptText::from_string(system.clone()));
        let (request, _) = service
            .build_main_message_request(
                MessagesCreateRequest::new(
                    "m",
                    Some("context-policy-test"),
                    Some(source.clone()),
                    vec![ConversationMessage::user(
                        lingxi_core::types::MessageId::new(),
                        "hello".into(),
                    )],
                    vec![],
                ),
                stream,
            )
            .unwrap();
        let error = if stream {
            match service.stream_request(request).await {
                Ok(_) => panic!("large system must exceed the input budget"),
                Err(error) => error,
            }
        } else {
            service
                .execute_non_stream_request(
                    request,
                    NonStreamingRequestClass::Main,
                    Default::default(),
                )
                .await
                .unwrap_err()
        };
        assert!(matches!(
            error,
            LlmError::InputBudgetExceeded {
                budget: 100,
                estimated: true,
                ..
            }
        ));
    }
    assert_eq!(transport.seen_count(), 0);
}

#[tokio::test]
async fn measured_context_rejects_a_changed_prompt_before_new_request_binding() {
    use crate::model::count_tokens::estimate_input_tokens;
    use lingxi_llm_client::providers::anthropic::system_prompt::SystemPromptInput;
    let (service, transport) = context_policy_fixture(1000);
    assert_eq!(
        service
            .protocol_for_model("m", Some("context-policy-test"))
            .unwrap(),
        ProtocolFamily::OpenAiResponses,
    );
    *transport.responses.lock().unwrap() = vec![FakeResponse::Ok(ProviderResponse::json(
        200,
        serde_json::json!({
            "id":"measured", "object":"response", "model":"m", "status":"completed",
            "output":[{
                "type":"message", "id":"measured-message", "role":"assistant", "status":"completed",
                "content":[{"type":"output_text","text":"ok","annotations":[]}]
            }],
            "usage":{"input_tokens":8,"output_tokens":2,"total_tokens":10}
        }),
    ))];
    let original_history = vec![ConversationMessage::user(
        lingxi_core::types::MessageId::new(),
        "hello".into(),
    )];
    let system = SystemPromptInput::custom_prompt(PromptText::from_string("original system"));
    for stream in [false, true] {
        let build = |system: &SystemPromptInput, tools| {
            service
                .build_main_message_request(
                    MessagesCreateRequest::new(
                        "m",
                        Some("context-policy-test"),
                        Some(system.clone()),
                        original_history.clone(),
                        tools,
                    ),
                    stream,
                )
                .unwrap()
                .0
        };
        let original = build(&system, vec![]);
        let response = service
            .execute_non_stream_request(
                original,
                NonStreamingRequestClass::Main,
                Default::default(),
            )
            .await
            .unwrap();
        assert_eq!(response.usage.counts().input_tokens, 8);
        assert_eq!(response.usage.counts().output_tokens, 2);
        let measured_tokens = response.usage.context_tokens().unwrap();
        assert_eq!(measured_tokens, 10);
        let prefix: crate::context_usage::ContextUsagePrefix = serde_json::from_str(
            response
                .usage
                .provider_metadata
                .payload_at("/lingxi_context_usage_prefix")
                .unwrap()
                .as_json_source(),
        )
        .unwrap();
        let estimator =
            crate::context_usage::ContextUsageEstimator::with_prefix(move |_, _, history| {
                prefix
                    .matches_history(history)
                    .then(|| (measured_tokens, prefix.clone()))
            });
        let unchanged = estimator.scope(async { build(&system, vec![]) }).await;
        assert_eq!(estimate_input_tokens(&unchanged), measured_tokens);
        let tools = vec![crate::ToolDeclaration {
            name: "new_live_tool".into(),
            description: "schema ".repeat(1500).into(),
            input_schema: lingxi_llm_client::protocol::JsonPayload::parse("{\"type\":\"object\"}")
                .unwrap(),
            ..Default::default()
        }];
        let changed = estimator.scope(async { build(&system, tools) }).await;
        assert!(changed.execution.context_usage_estimate.is_none());
        assert!(estimate_input_tokens(&changed) > 1000);
        assert!(matches!(
            service.ensure_context_fit(&changed, false).await,
            Err(LlmError::InputBudgetExceeded { .. })
        ));
        let new_system = SystemPromptInput::custom_prompt(PromptText::from_string(
            "updated system ".repeat(1000),
        ));
        let changed_system = estimator.scope(async { build(&new_system, vec![]) }).await;
        assert!(changed_system.execution.context_usage_estimate.is_none());
        assert!(estimate_input_tokens(&changed_system) > 1000);
    }
}

#[tokio::test]
async fn batched_pooled_context_measurement_survives_route_selection_and_serialized_replay() {
    pooled_context_usage_survives_physical_account_selection(false).await;
}

#[tokio::test]
async fn streaming_pooled_context_measurement_survives_route_selection_and_serialized_replay() {
    pooled_context_usage_survives_physical_account_selection(true).await;
}

#[tokio::test]
async fn context_beta_refusal_isolated_between_physical_connections_nonstream() {
    let _lock = THINKING_ENV_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let _restore = CacheEnvRestore::clear(&["CLAUDE_CODE_EXTRA_BODY"]);
    let transport = FakeTransport::sequence(vec![
        context_1m_refusal_response("context-1m-2025-08-07 beta is not supported"),
        FakeResponse::Ok(ProviderResponse::json(200, ok_response_json())),
        FakeResponse::Ok(ProviderResponse::json(200, ok_response_json())),
        FakeResponse::Ok(ProviderResponse::json(200, ok_response_json())),
    ]);
    let model = "claude-sonnet-4-20250514[1m]";
    let service = two_context_beta_connections(transport.clone(), model);
    let scope = crate::thinking_scope::ThinkingRecoveryScope::default();
    for profile in ["connection-a", "connection-b", "connection-a"] {
        let mut request = LlmRequest::new(model)
            .with_profile(profile)
            .with_user_text("hello");
        request.execution.thinking_recovery_scope = Some(scope.clone());
        service
            .execute_non_stream_request(request, NonStreamingRequestClass::Main, Default::default())
            .await
            .unwrap();
    }
    assert_eq!(transport.seen_count(), 4);
    for (index, expected) in [true, false, true, false].into_iter().enumerate() {
        assert_eq!(
            request_body_has_beta(&transport.seen_body(index), crate::model::betas::CONTEXT_1M),
            expected,
            "request {index}"
        );
    }
    let a = service
        .context_1m_route_key(&LlmRequest::new(model).with_profile("connection-a"))
        .unwrap();
    let b = service
        .context_1m_route_key(&LlmRequest::new(model).with_profile("connection-b"))
        .unwrap();
    assert!(scope.context_1m_refused_for(&a));
    assert!(!scope.context_1m_refused_for(&b));
    let mut other_endpoint = a.clone();
    other_endpoint.endpoint = "https://replacement.bedrock.example.test".into();
    assert!(!scope.context_1m_refused_for(&other_endpoint));
}

#[tokio::test]
async fn context_beta_refusal_isolated_between_physical_connections_stream() {
    use futures::StreamExt;
    let _lock = THINKING_ENV_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let _restore = CacheEnvRestore::clear(&["CLAUDE_CODE_EXTRA_BODY"]);
    let model = "claude-sonnet-4-20250514[1m]";
    let mut responses = vec![FakeStreamResp::Status {
        status: 400,
        headers: BTreeMap::new(),
        body_json: Some(
            serde_json::json!({"error":{"type":"invalid_request_error","message":"context-1m-2025-08-07 beta is not supported"}}),
        ),
    }];
    responses.extend((0..3).map(|_| FakeStreamResp::Frames {
        status: 200,
        headers: BTreeMap::new(),
        frames: successful_bedrock_anthropic_frames(model),
    }));
    let transport = FakeStreamTransport::sequence(responses);
    let service = two_context_beta_connections(transport.clone(), model);
    let scope = crate::thinking_scope::ThinkingRecoveryScope::default();
    for profile in ["connection-a", "connection-b", "connection-a"] {
        let mut request = LlmRequest::new(model)
            .with_profile(profile)
            .with_user_text("hello");
        request.execution.thinking_recovery_scope = Some(scope.clone());
        let mut stream = service.stream_request(request).await.unwrap();
        while let Some(event) = stream.next().await {
            event.unwrap();
        }
    }
    assert_eq!(transport.stream_call_count(), 4);
    for (index, expected) in [true, false, true, false].into_iter().enumerate() {
        assert_eq!(
            request_body_has_beta(&transport.seen_body(index), crate::model::betas::CONTEXT_1M),
            expected,
            "request {index}"
        );
    }
}

#[tokio::test]
async fn context_policy_stops_oversized_custom_input_before_generation() {
    let (service, transport) = context_policy_fixture(100);
    let mut request = LlmRequest::new("m").with_user_text("x".repeat(1000));
    request.profile = Some("context-policy-test".into());
    let error = service
        .execute_non_stream_request(request, NonStreamingRequestClass::Main, Default::default())
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        LlmError::InputBudgetExceeded {
            budget: 100,
            estimated: true,
            ..
        }
    ));
    assert_eq!(transport.seen_count(), 0);
}

#[tokio::test]
async fn context_policy_measured_prefix_ignores_opaque_bytes_but_admits_new_input() {
    use crate::model::count_tokens::{approximate_tokens, estimate_input_tokens};
    use lingxi_core::types::{ContentBlock, MessageId};

    let (service, transport) = context_policy_fixture(272_000);
    let encrypted = "x".repeat(900_000);
    *transport.responses.lock().unwrap() = vec![FakeResponse::Ok(ProviderResponse::json(
        200,
        serde_json::json!({
            "id":"replayed", "object":"response", "model":"m", "status":"completed",
            "output":[{
                "type":"message", "id":"answer", "role":"assistant", "status":"completed",
                "content":[{"type":"output_text","text":"ok","annotations":[]}]
            }],
        }),
    ))];
    let old = ConversationMessage::Assistant {
        id: MessageId::new(),
        content: vec![ContentBlock::ProviderContent {
            protocol: "open_ai_responses".into(),
            value: lingxi_core::types::utf16_json::Utf16JsonProjection::from_serde_value(
                &serde_json::json!({
                    "type":"reasoning", "id":"rs_old", "summary":[],
                    "encrypted_content": &encrypted,
                }),
            )
            .unwrap(),
        }],
        stop_reason: Some("end_turn".into()),
        per_turn_effort: None,
        resumable: None,
    };
    let estimator = crate::context_usage::ContextUsageEstimator::new(|model, profile, history| {
        assert_eq!((model, profile), ("m", Some("context-policy-test")));
        // Orchestrator tests cover extracting this measured baseline from
        // provider usage. Here exercise request building and admission.
        let new_tokens = history[1..]
            .iter()
            .flat_map(|message| match message {
                ConversationMessage::User { content, .. } => content.as_slice(),
                _ => &[],
            })
            .map(|block| match block {
                ContentBlock::Text { text, .. } => text.len() as u64 / 4,
                _ => 0,
            })
            .sum::<u64>();
        Some(127_967 + new_tokens)
    });
    for stream in [false, true] {
        let make_request = |text: String| {
            MessagesCreateRequest::new(
                "m",
                Some("context-policy-test"),
                None,
                vec![
                    old.clone(),
                    ConversationMessage::user(MessageId::new(), text),
                ],
                vec![],
            )
        };
        let (request, _) = estimator
            .scope(async {
                service.build_main_message_request(make_request("tailtail".into()), stream)
            })
            .await
            .unwrap();
        assert!(approximate_tokens(&request) < 127_969);
        assert_eq!(estimate_input_tokens(&request), 127_969);
        service.ensure_context_fit(&request, false).await.unwrap();

        let (larger, _) = estimator
            .scope(async {
                service.build_main_message_request(make_request("x".repeat(600_000)), stream)
            })
            .await
            .unwrap();
        assert_eq!(estimate_input_tokens(&larger), 277_967);
        assert!(matches!(
            service.ensure_context_fit(&larger, false).await,
            Err(LlmError::InputBudgetExceeded {
                input_tokens: 277_967,
                budget: 272_000,
                ..
            })
        ));

        let (unmeasured, _) = service
            .build_main_message_request(make_request("tailtail".into()), stream)
            .unwrap();
        assert!(unmeasured.execution.context_usage_estimate.is_none());
        service
            .ensure_context_fit(&unmeasured, false)
            .await
            .unwrap();
        if !stream {
            service
                .execute_non_stream_request(
                    unmeasured,
                    NonStreamingRequestClass::Main,
                    Default::default(),
                )
                .await
                .unwrap();
            let sent = transport.seen_body(0);
            assert_eq!(
                sent.string_at("/input/0/type").as_deref(),
                Some("reasoning")
            );
            assert!(
                sent.string_at("/input/0/encrypted_content").as_deref() == Some(encrypted.as_str()),
                "token estimation must preserve ciphertext in the dispatched request"
            );
        }

        let (large_unmeasured, _) = service
            .build_main_message_request(make_request("visible text ".repeat(70_000)), stream)
            .unwrap();
        assert!(matches!(
            service.ensure_context_fit(&large_unmeasured, false).await,
            Err(LlmError::InputBudgetExceeded {
                budget: 272_000,
                estimated: true,
                ..
            })
        ));
    }
    assert_eq!(
        transport.seen_count(),
        1,
        "only the admitted replay should dispatch"
    );
}

#[tokio::test]
async fn context_policy_fresh_provider_count_overrides_measured_prefix_estimate() {
    let (service, transport, mut request) = context_policy_count_fixture(FakeResponse::Ok(
        ProviderResponse::json(200, serde_json::json!({"input_tokens":9000})),
    ));
    request.execution.context_usage_estimate =
        crate::context_usage::ContextUsageEstimate::bind(&request, 7400);
    assert!(matches!(
        service.ensure_context_fit(&request, false).await,
        Err(LlmError::ContextOverflow { .. })
    ));
    assert_eq!(transport.seen_count(), 1);
}

#[tokio::test]
async fn context_policy_missing_count_endpoint_still_dispatches_generation() {
    for status in [404, 405, 501] {
        let (service, transport, request) = context_policy_count_fixture(FakeResponse::Ok(
            ProviderResponse::json(
                status,
                serde_json::json!({"error":{"type":"not_found_error","message":"count_tokens endpoint is not implemented"}}),
            ),
        ));
        service
            .execute_non_stream_request(request, NonStreamingRequestClass::Main, Default::default())
            .await
            .unwrap();
        let seen = transport.seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "HTTP {status}");
        assert!(url::Url::parse(&seen[0].url)
            .unwrap()
            .path()
            .ends_with("/messages/count_tokens"));
        assert!(url::Url::parse(&seen[1].url)
            .unwrap()
            .path()
            .ends_with("/messages"));
        assert_eq!(
            seen[1].body_json.unsigned_integer_at("/max_tokens"),
            Some(512)
        );
    }
}

#[tokio::test]
async fn context_count_obeys_host_dispatch_admission_for_batch_and_stream() {
    for stream in [false, true] {
        let (service, transport, mut request) = context_policy_count_fixture(FakeResponse::Ok(
            ProviderResponse::json(200, serde_json::json!({"input_tokens":100})),
        ));
        request
            .execution
            .set_request_dispatch_admission(Some(crate::RequestDispatchAdmission::new(|| false)));
        let error = if stream {
            service
                .stream_request(request)
                .await
                .err()
                .expect("stream admission failure")
        } else {
            service
                .execute_non_stream_request(
                    request,
                    NonStreamingRequestClass::Main,
                    Default::default(),
                )
                .await
                .unwrap_err()
        };
        assert!(matches!(
            error,
            LlmError::RequestDispatchRejected {
                prior_dispatch: false
            }
        ));
        assert_eq!(transport.seen_count(), 0);
    }
}

#[tokio::test]
async fn output_limited_requests_use_local_counts_and_live_generation_authorization() {
    use std::num::NonZeroU32;

    for stream in [false, true] {
        let (service, transport, mut request) = context_policy_count_fixture(FakeResponse::Ok(
            ProviderResponse::json(200, serde_json::json!({"input_tokens":100})),
        ));
        let quota = Arc::new(crate::ScopeOutputQuota::new(
            NonZeroU32::new(512).unwrap(),
            NonZeroU32::MIN,
        ));
        quota
            .set_dispatch_authorization(Arc::new(|| {
                Box::pin(async {
                    Err(LlmError::InvalidRequest {
                        message: "denied by host".into(),
                    })
                })
            }))
            .unwrap();
        let service = service.with_scope_output_quota(Some(quota));
        request.execution.context_usage_estimate =
            crate::context_usage::ContextUsageEstimate::bind(&request, 7400);
        let error = if stream {
            service
                .stream_request(request)
                .await
                .err()
                .expect("host denied generation")
        } else {
            service
                .execute_non_stream_request(
                    request,
                    NonStreamingRequestClass::Main,
                    Default::default(),
                )
                .await
                .unwrap_err()
        };
        assert!(matches!(
            error.classification_source(),
            LlmError::InvalidRequest { message } if message == "denied by host"
        ));
        assert_eq!(transport.seen_count(), 0);
    }
}

#[tokio::test]
async fn context_count_obeys_physical_attempt_budget_for_batch_and_stream() {
    for stream in [false, true] {
        let (service, transport, mut request) = context_policy_count_fixture(FakeResponse::Ok(
            ProviderResponse::json(200, serde_json::json!({"input_tokens":100})),
        ));
        request.execution.api_attempts_left = Some(crate::ApiAttemptsLeft::new(0));
        let error = if stream {
            service
                .stream_request(request)
                .await
                .err()
                .expect("stream attempt budget failure")
        } else {
            service
                .execute_non_stream_request(
                    request,
                    NonStreamingRequestClass::Main,
                    Default::default(),
                )
                .await
                .unwrap_err()
        };
        assert!(matches!(error, LlmError::ApiAttemptsExhausted));
        assert_eq!(transport.seen_count(), 0);
    }
}

#[tokio::test]
async fn context_policy_count_failures_preserve_auth_and_transport_errors() {
    for (status, kind) in [
        (401, "authentication_error"),
        (403, "permission_error"),
        (429, "rate_limit_error"),
        (500, "api_error"),
    ] {
        let (service, transport, request) =
            context_policy_count_fixture(FakeResponse::Ok(ProviderResponse::json(
                status,
                serde_json::json!({"error":{"type":kind,"message":"count rejected"}}),
            )));
        let error = service
            .ensure_context_fit(&request, false)
            .await
            .unwrap_err();
        assert_eq!(error.http_status(), Some(status));
        assert_eq!(transport.seen_count(), 1);
    }
    for error in [
        LlmError::tls_cert("CERT_HAS_EXPIRED"),
        LlmError::TransportTimeout {
            message: "count timed out".into(),
        },
    ] {
        let (service, transport, request) =
            context_policy_count_fixture(FakeResponse::Err(error.clone()));
        let actual = service
            .ensure_context_fit(&request, false)
            .await
            .unwrap_err();
        // FixtureTransport projects host errors through the SDK transport,
        // which may enrich diagnostic text; their failure class must survive.
        assert_eq!(
            std::mem::discriminant(actual.classification_source()),
            std::mem::discriminant(&error)
        );
        assert_eq!(transport.seen_count(), 1);
    }
}

#[test]
fn output_recovery_grows_explicit_budget_without_crossing_route_limit() {
    let mut provider = crate::builtin_presets()
        .providers
        .into_iter()
        .find(|p| p.profile_name == "deepseek")
        .unwrap();
    provider.connection = Default::default();
    provider.auth = crate::AuthStrategy::None;
    provider.credential = crate::CredentialConfig::None;
    provider.models.truncate(1);
    let model = provider.models[0].request_model.clone();
    provider.models[0].metadata.max_output_tokens = Some(16000);
    provider.models[0].metadata.context_window_tokens = Some(1000000);
    let client = crate::ModelRuntime::from_config(crate::ClientConfig {
        providers: vec![provider],
    })
    .unwrap();
    let service = ApiService::new(
        Arc::new(client),
        FakeTransport::always(ProviderResponse::json(200, serde_json::json!({}))),
        SubscriberState::default(),
        UserAgentEnv::default(),
        "test",
        None,
        None,
    );
    let mut usage = crate::ExecutionUsage::from_counts(lingxi_llm_client::protocol::Usage {
        input_tokens: 1000,
        output_tokens: 8000,
        ..Default::default()
    });
    usage.provider_metadata = provider_payload(serde_json::json!({"llm_client": {
        "output_budget":{"source":"explicit", "value":8000, "profile":"deepseek", "model":model}
    }}));
    assert_eq!(
        service
            .next_output_budget(&model, Some("deepseek"), &usage)
            .unwrap(),
        Some(16000)
    );
    usage.provider_metadata = provider_payload(serde_json::json!({"llm_client": {
        "executed_profile":"deepseek", "output_budget":{"source":"explicit", "value":16000}
    }}));
    assert_eq!(
        service
            .next_output_budget(&model, Some("deepseek"), &usage)
            .unwrap(),
        None
    );
    usage.provider_metadata = provider_payload(serde_json::json!({"llm_client": {
        "executed_profile":"another-route", "output_budget":{"source":"explicit", "value":8000}
    }}));
    assert_eq!(
        service
            .next_output_budget(&model, Some("deepseek"), &usage)
            .unwrap(),
        None
    );
    for (profile, wire_model) in [
        ("another-route", model.as_str()),
        ("deepseek", "another-model"),
    ] {
        usage.provider_metadata = provider_payload(serde_json::json!({"llm_client": {
            "output_budget":{"source":"explicit", "value":8000, "profile":profile, "model":wire_model}
        }}));
        assert_eq!(
            service
                .next_output_budget(&model, Some("deepseek"), &usage)
                .unwrap(),
            None
        );
    }
}

#[test]
fn native_model_option_overrides_follow_gd_provider_gate() {
    assert!(!ApiService::native_model_option_overrides_allowed(
        &crate::ProviderId::AnthropicFirstParty
    ));
    assert!(!ApiService::native_model_option_overrides_allowed(
        &crate::ProviderId::Custom {
            name: "gateway".into(),
        }
    ));
    assert!(!ApiService::native_model_option_overrides_allowed(
        &crate::ProviderId::Custom {
            name: "anthropicAws".into(),
        }
    ));
    assert!(!ApiService::native_model_option_overrides_allowed(
        &crate::ProviderId::OpenAICompatible {
            name: "anthropicGoogleCloud".into(),
        }
    ));
    for provider_id in [
        crate::ProviderId::FoundryClaude,
        crate::ProviderId::VertexClaude,
        crate::ProviderId::BedrockClaude,
    ] {
        assert!(ApiService::native_model_option_overrides_allowed(
            &provider_id
        ));
    }
}

#[tokio::test]
async fn main_request_preserves_source_thinking_type_before_wire_projection() {
    use crate::model::thinking::ThinkingConfig;

    for (thinking, expected) in [
        (ThinkingConfig::Disabled, Some(true)),
        (ThinkingConfig::Adaptive, Some(false)),
        // Automatic has no explicit Native thinking type. Applying Main
        // policy preserves that absence while retaining the base snapshot.
        (ThinkingConfig::Automatic, None),
    ] {
        let service = make_adapter_for_protocol_with_transport(
            ProtocolFamily::AnthropicMessages,
            ProviderId::AnthropicFirstParty,
            "https://api.anthropic.com",
            "native",
            "claude-opus-4-6",
            FakeTransport::always(ProviderResponse::json(200, ok_response_json())),
        )
        .with_thinking(thinking);
        let mut main = MessagesCreateRequest::new(
            "claude-opus-4-6",
            None,
            None,
            vec![text_user_msg("hello")],
            vec![],
        );
        main.opts.query_source = Some("sdk".into());
        let mut request = service
            .build_main_message_request(main, false)
            .expect("build a StandardMain request from the captured session config")
            .0;
        assert_eq!(
            request
                .execution
                .native_thinking_state_snapshot
                .map(|state| state.base()),
            Some(thinking),
            "the main request captures the session base before native preparation"
        );
        service
            .apply_native_main_thinking_policy(&mut request)
            .expect("apply the Native Main policy before SDK preparation");
        assert_eq!(
            request.execution.native_thinking_request_type_disabled,
            expected
        );
        assert_eq!(
            request.execution.native_thinking_mechanically_disabled,
            Some(false)
        );
        let prepared = service
            .client
            .prepare(&request)
            .await
            .expect("prepare the request without losing source thinking type");
        assert_eq!(prepared.native_thinking_request_type_disabled, expected);
        assert_eq!(prepared.native_thinking_mechanically_disabled, Some(false));

        let utility_request = service
            .build_request(
                "claude-opus-4-6",
                None,
                None,
                vec![text_user_msg("utility query")],
                vec![],
                false,
                None,
                false,
                PromptCacheQuerySource::Unspecified,
            )
            .expect("build a utility request without claiming StandardMain provenance");
        assert_eq!(
            utility_request
                .execution
                .native_thinking_request_type_disabled,
            None
        );
        assert_eq!(
            utility_request
                .execution
                .native_thinking_mechanically_disabled,
            None
        );

        let scheduled_request = service
            .build_scheduled_request(
                MessagesCreateRequest::new(
                    "claude-opus-4-6",
                    None,
                    None,
                    vec![text_user_msg("scheduled turn")],
                    vec![],
                ),
                ThinkingConfig::Disabled,
                None,
            )
            .expect("scheduled requests use their own thinking source");
        assert_eq!(
            scheduled_request
                .execution
                .native_thinking_request_type_disabled,
            None
        );
        assert_eq!(
            scheduled_request
                .execution
                .native_thinking_mechanically_disabled,
            None
        );
    }
}

#[test]
fn main_request_retains_scalar_shape_sources_through_adjacent_user_merge() {
    use lingxi_core::types::MessageId;
    use std::collections::HashSet;

    let service = make_adapter_for_protocol_with_transport(
        ProtocolFamily::AnthropicMessages,
        ProviderId::AnthropicFirstParty,
        "https://api.anthropic.com",
        "native",
        "claude-opus-4-6",
        FakeTransport::always(ProviderResponse::json(200, ok_response_json())),
    );
    let scalar = MessageId::new();
    let array = MessageId::new();
    let merged_scalar = MessageId::new();
    let merged_array = MessageId::new();
    let assistant = |text: &str| ConversationMessage::Assistant {
        per_turn_effort: None,
        id: MessageId::new(),
        content: vec![lingxi_core::types::ContentBlock::Text {
            text: text.to_owned(),
            citations: None,
        }],
        stop_reason: Some("end_turn".into()),
        resumable: None,
    };
    let mut main = MessagesCreateRequest::new(
        "claude-opus-4-6",
        None,
        None,
        vec![
            ConversationMessage::user(scalar, "same text".into()),
            assistant("first response"),
            ConversationMessage::user(array, "same text".into()),
            assistant("second response"),
            ConversationMessage::user(merged_scalar, "scalar source".into()),
            ConversationMessage::user(merged_array, "array source".into()),
        ],
        vec![],
    );
    main.opts.scalar_user_content_ids = HashSet::from([scalar, merged_scalar]);
    let request = service.build_main_message_request(main, false).unwrap().0;
    assert_eq!(
        request.execution.scalar_user_content_ids,
        HashSet::from([scalar, merged_scalar])
    );
    assert_eq!(request.input.messages.len(), 5);
    assert_eq!(
        request.execution.request_content_source_ids[0],
        vec![HashSet::from([scalar])]
    );
    assert_eq!(
        request.execution.request_content_source_ids[2],
        vec![HashSet::from([array])]
    );
    assert_eq!(request.input.messages[4].content.len(), 2);
    assert_eq!(
        request.execution.request_content_source_ids[4],
        vec![
            HashSet::from([merged_scalar]),
            HashSet::from([merged_array])
        ]
    );
}
