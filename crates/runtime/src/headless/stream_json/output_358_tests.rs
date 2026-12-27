//! Field positions captured with the 2.1.358 CLI and the local SSE provider.
use super::*;
use lingxi_core::host::PermissionDenial;
use lingxi_core::types::ToolUseId;

fn stream() -> (StreamJsonStream, Arc<StdMutex<Vec<u8>>>) {
    let bytes = Arc::new(StdMutex::new(Vec::new()));
    let stream = StreamJsonStream::new(
        super::tests::make_params("session"),
        Output::new(super::verbose_json_tests::CapturedWriter(bytes.clone())),
    );
    (stream, bytes)
}

#[tokio::test]
async fn init_and_result_use_transport_fields_independently_of_provider() {
    for native in [false, true] {
        for verbose in [false, true] {
            let bytes = Arc::new(StdMutex::new(Vec::new()));
            let params = super::tests::make_params("session");
            let writer = Output::new(super::verbose_json_tests::CapturedWriter(bytes.clone()));
            let stream = if verbose {
                StreamJsonStream::new_verbose_json_mode(params, writer)
            } else {
                StreamJsonStream::new(params, writer)
            };
            stream.configure_agent_sdk(native, true, native);
            stream.emit_init().await;
            stream
                .emit_result_success(
                    &"ok".into(),
                    "end_turn",
                    &CostSnapshot::default(),
                    "off",
                    None,
                    &[],
                )
                .await;
            stream.finish().await.unwrap();
            let raw = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
            let rows: Vec<Value> = if verbose {
                assert!(raw.ends_with("}]\n"));
                serde_json::from_str(&raw).unwrap()
            } else {
                raw.lines()
                    .map(|line| serde_json::from_str(line).unwrap())
                    .collect()
            };
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0]["claude_code_version"], "2.1.358");
            assert_eq!(rows[0]["served_by_anthropic"], native);
            assert_eq!(rows[0]["sandbox_enabled"], true);
            let keys: Vec<_> = rows[0]
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            let uuid = keys.iter().position(|key| *key == "uuid").unwrap();
            assert_eq!(
                &keys[uuid - 1..=uuid + 1],
                &["served_by_anthropic", "uuid", "sandbox_enabled"]
            );
            for row in rows {
                if verbose {
                    assert!(row.get("written_at").is_none());
                } else {
                    assert_eq!(
                        row.as_object().unwrap().keys().last().unwrap(),
                        "written_at"
                    );
                    row["written_at"]
                        .as_str()
                        .unwrap()
                        .parse::<jiff::Timestamp>()
                        .unwrap();
                }
            }
        }
    }
}

#[tokio::test]
async fn admitted_starts_and_first_request_metrics_keep_exact_bytes_until_query_reset() {
    let (stream, bytes) = stream();
    stream.set_flags(true, false);
    stream.begin_query_timing();
    let marker = Utf16JsonProjection::from("client");
    stream
        .begin_request_markers(Some(marker.clone()), vec![marker], false)
        .unwrap();
    stream.enqueue_requesting_status("session");
    stream.note_response_timing(
        ResponseTimingEvent::RequestStarted,
        std::time::Instant::now(),
    );
    stream.note_first_request_usage(42, 77, 9);
    stream.note_first_request_usage(100, 9, 10);
    for raw in [r#""msg_1""#, r#""msg_\ud800""#] {
        let id = Utf16JsonProjection::parse(raw).unwrap();
        stream
            .emit_stream_event_with_metadata(
                r#"{"type":"message_start"}"#,
                true,
                &PartialStreamEventMetadata {
                    api_message_id: Some(id),
                    ..Default::default()
                },
            )
            .await;
    }
    stream.hold_sdk_results(true);
    stream
        .emit_result_success(
            &"ok".into(),
            "end_turn",
            &CostSnapshot::default(),
            "off",
            None,
            &[],
        )
        .await;
    stream.begin_query_timing();
    stream.begin_request_markers(None, vec![], false).unwrap();
    stream.release_sdk_results(false);
    stream
        .emit_result_error(
            "error_max_turns",
            vec![],
            &CostSnapshot::default(),
            "off",
            None,
            &[],
        )
        .await;
    stream.finish().await.unwrap();
    let raw = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
    let lines: Vec<_> = raw.lines().collect();
    assert_eq!(lines.len(), 5);
    assert!(lines[0].contains(r#""user_message_uuids":["client"],"written_at":"#));
    assert!(lines[1].ends_with(r#""api_message_id":"msg_1","user_message_uuid":"client","user_message_uuids":["client"],"owed_rows":[]}"#));
    assert!(!lines[2].contains("user_message_uuid"));
    assert!(lines[3]
        .contains(r#""begun_message_ids":["msg_1","msg_\ud800"],"user_message_uuid":"client""#));
    assert!(lines[3].contains(r#""first_request_input_tokens":128,"first_request_cache_read_input_tokens":77,"queued_turn_count":0"#));
    assert!(lines[4].contains(r#""begun_message_ids":[],"queued_turn_count":0"#));
}

#[tokio::test]
async fn refusals_count_tool_effects_for_this_query_only() {
    let (stream, _bytes) = stream();
    let history = Arc::new(Mutex::new(Vec::new()));
    stream.share_permission_denials(history.clone());
    stream.begin_query_usage().await;
    let read = ToolUseId::from("a");
    stream.note_tool_call_effect(&read, ToolCallEffect::ReadOnly);
    // A real execution failure with no attached permission reason stays a Read.
    stream
        .emit_tool_result_with_metadata(
            &read,
            "Read",
            &"file missing".into(),
            &project_json_value(&json!({"error":"file missing"})),
            None,
            None,
            &Default::default(),
        )
        .await;
    let input = project_json_value(&json!({"command":"printf test > sample.txt"}));
    let bash = ToolUseId::from("b");
    stream.note_tool_call_effect(&bash, ToolCallEffect::MayChange);
    stream
        .emit_tool_result_with_metadata(
            &bash,
            "Bash",
            &"denied".into(),
            &project_json_value(&json!({"error":"denied"})),
            None,
            Some("permission-rule"),
            &Default::default(),
        )
        .await;
    history.lock().await.push(PermissionDenial {
        tool_name: "Bash".into(),
        tool_use_id: "b".into(),
        tool_input: input,
    });
    let cost = CostSnapshot::default();
    let result = stream
        .build_result_success_frame("done", "end_turn", &cost, "off", None, &[])
        .await;
    assert_eq!(
        result["tool_calls"].to_string(),
        r#"{"refused":{"read_only":0,"sent":0,"may_change":1},"not_refused":{"read_only":1,"sent":0,"may_change":0}}"#
    );
    assert!(result.get("begun_message_ids").is_none());
    stream.set_flags(true, false);
    let marker = Utf16JsonProjection::from("client");
    stream
        .begin_request_markers(Some(marker.clone()), vec![marker], false)
        .unwrap();
    for subtype in ["error_max_structured_output_retries", "error_max_turns"] {
        let error = stream
            .build_result_error_frame(subtype, vec![], &cost, "off", None, &[])
            .await;
        assert!(error.get("tool_calls").is_none());
        let raw = error.to_string();
        if subtype == "error_max_structured_output_retries" {
            assert!(raw.contains(
                r#""user_message_uuids":["client"],"begun_message_ids":[],"type":"result""#
            ));
        } else {
            assert!(raw.contains(
                r#""begun_message_ids":[],"user_message_uuids":["client"],"queued_turn_count":0"#
            ));
        }
    }
    // A schema rejection gets no admitted effect, even with a reused ID.
    stream
        .emit_tool_result_with_metadata(
            &ToolUseId::from("a"),
            "Read",
            &"missing required field".into(),
            &project_json_value(&json!({"error":"invalid input"})),
            None,
            None,
            &Default::default(),
        )
        .await;
    let invalid = stream
        .build_result_success_frame("done", "end_turn", &cost, "off", None, &[])
        .await;
    assert_eq!(invalid["tool_calls"]["not_refused"]["may_change"], 1);
    assert_eq!(invalid["tool_calls"]["not_refused"]["read_only"], 1);
    stream.begin_query_timing();
    stream.begin_query_usage().await;
    let result = stream
        .build_result_success_frame("done", "end_turn", &cost, "off", None, &[])
        .await;
    assert_eq!(result["permission_denials"], json!([]));
    assert!(result.get("tool_calls").is_none());
    assert_eq!(history.lock().await.len(), 1);
}

#[tokio::test]
async fn reused_ids_keep_each_effect_and_review_in_final_json() {
    let stream = StreamJsonStream::new_json_mode_placeholder(Output::new(tokio::io::sink()));
    stream.configure_agent_sdk(true, false, true);
    let history = Arc::new(Mutex::new(Vec::new()));
    stream.share_permission_denials(history.clone());
    let id = ToolUseId::from("reused");
    stream.begin_query_timing();
    stream.begin_query_usage().await;
    for (tool, effect, denial) in [
        (
            "Read",
            ToolCallEffect::ReadOnly,
            Some("automode-unavailable"),
        ),
        ("Write", ToolCallEffect::MayChange, None),
        ("SendMessage", ToolCallEffect::Sent, Some("permission-rule")),
        ("Agent", ToolCallEffect::MayChange, Some("permission-rule")),
    ] {
        stream.note_tool_call_effect(&id, effect);
        if denial.is_some() {
            history.lock().await.push(PermissionDenial {
                tool_name: tool.into(),
                tool_use_id: id.to_string(),
                tool_input: project_json_value(&json!({"name":tool})),
            });
        }
        let mut metadata = lingxi_core::host::orchestrator::ToolResultFrameMetadata::default();
        if tool == "Agent" {
            metadata.native_agent_grant = Some(project_json_value(&json!({"decision":"accept"})));
        }
        stream
            .emit_tool_result_with_metadata(
                &id,
                tool,
                &"result".into(),
                &project_json_value(&json!({})),
                None,
                denial,
                &metadata,
            )
            .await;
    }
    let result = stream
        .build_result_success_frame(
            "done",
            "end_turn",
            &CostSnapshot::default(),
            "off",
            None,
            &[],
        )
        .await;
    assert_eq!(result["permission_denials"].as_array().unwrap().len(), 2);
    assert_eq!(
        result["permission_denials"][0]["auto_mode_unchecked"],
        "no_verdict"
    );
    assert_eq!(result["permission_denials"][1]["tool_name"], "SendMessage");
    assert!(result["permission_denials"][1]
        .get("auto_mode_unchecked")
        .is_none());
    assert_eq!(
        result["tool_calls"],
        json!({
            "refused":{"read_only":1,"sent":1,"may_change":0},
            "not_refused":{"read_only":0,"sent":0,"may_change":2}
        })
    );

    stream.begin_query_timing();
    stream.begin_query_usage().await;
    history.lock().await.push(PermissionDenial {
        tool_name: "Bash".into(),
        tool_use_id: id.to_string(),
        tool_input: project_json_value(&json!({})),
    });
    stream
        .emit_tool_result_with_metadata(
            &id,
            "Bash",
            &"denied".into(),
            &project_json_value(&json!({})),
            None,
            Some("permission-rule"),
            &Default::default(),
        )
        .await;
    let next = stream
        .build_result_success_frame(
            "done",
            "end_turn",
            &CostSnapshot::default(),
            "off",
            None,
            &[],
        )
        .await;
    assert_eq!(
        next["permission_denials"],
        json!([{
            "tool_name":"Bash","tool_use_id":"reused","tool_input":{}
        }])
    );
    assert_eq!(
        next["tool_calls"],
        json!({
            "refused":{"read_only":0,"sent":0,"may_change":1},
            "not_refused":{"read_only":0,"sent":0,"may_change":0}
        })
    );
    assert_eq!(history.lock().await.len(), 4);
}

#[tokio::test]
async fn api_errors_keep_client_identity_without_success_metrics() {
    let (stream, _) = stream();
    stream.begin_query_timing();
    let client = Utf16JsonProjection::from("client");
    stream
        .begin_request_markers(Some(client.clone()), vec![client], false)
        .unwrap();
    stream.note_response_timing(
        ResponseTimingEvent::RequestStarted,
        std::time::Instant::now(),
    );
    stream.note_first_request_usage(10, 1, 5);
    stream
        .set_result_metadata(StreamJsonResultMetadata {
            is_error: true,
            api_error_status: Some(429),
            ..Default::default()
        })
        .await;
    let row = stream
        .build_result_success_frame(
            "throttled",
            "end_turn",
            &CostSnapshot::default(),
            "off",
            None,
            &[],
        )
        .await;
    assert_eq!(row["user_message_uuid"], "client");
    assert_eq!(row["user_message_uuids"], json!(["client"]));
    for key in [
        "request_sent_wall_ms",
        "first_request_input_tokens",
        "first_request_cache_read_input_tokens",
    ] {
        assert!(row.get(key).is_none());
    }
}

#[tokio::test]
async fn late_json_refresh_preserves_observation_order_cost_bytes() {
    use lingxi_core::host::result_usage::{
        ResultCost, ResultModelUsage, ResultUsageSource, ResultUsageTotals,
    };
    use lingxi_core::types::SessionId;
    struct Ledger;
    impl ResultUsageSource for Ledger {
        fn begin_query(&self, _: SessionId) {}
        fn query_usage(&self, _: SessionId, _: &mut dyn FnMut(&[ResultModelUsage])) {}
        fn publish_result_usage(
            &self,
            _: SessionId,
            publish: &mut dyn FnMut(&[ResultModelUsage], &ResultUsageTotals) -> bool,
        ) {
            let totals = ResultUsageTotals {
                total: Some(ResultCost {
                    nano_usd: 6_750_000,
                    cost_usd: 0.006749999999999999,
                }),
                models: vec![],
            };
            assert!(!publish(&[], &totals));
        }
    }
    let bytes = Arc::new(StdMutex::new(Vec::new()));
    let stream = StreamJsonStream::new_json_mode_placeholder(Output::new(
        super::verbose_json_tests::CapturedWriter(bytes.clone()),
    ));
    let cost = CostSnapshot {
        total_usd: 0.00675,
        total_nano_usd: 6_750_000,
        ..Default::default()
    };
    *stream.session_id_handle().lock().await = cost.session_id.as_uuid().to_string();
    stream.set_result_usage_source(Arc::new(Ledger));
    stream
        .emit_result_success(&"done".into(), "end_turn", &cost, "off", None, &[])
        .await;
    stream.refresh_held_result_totals(&cost, &[], None);
    stream.finish().await.unwrap();
    let wire = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
    assert!(
        wire.contains(r#""total_cost_usd":0.006749999999999999,"usage":"#),
        "{wire}"
    );
}

#[tokio::test]
async fn next_query_clears_schema_slot_without_mutating_held_output() {
    let (stream, bytes) = stream();
    let value = Utf16JsonProjection::parse(r#"{"answer":"a\ud800b"}"#).unwrap();
    stream.set_structured_output(Some(value.clone())).await;
    stream.hold_sdk_results(true);
    stream
        .emit_result_success(
            &"".into(),
            "tool_use",
            &CostSnapshot::default(),
            "off",
            None,
            &[],
        )
        .await;
    stream.begin_query_usage().await;
    stream.release_sdk_results(false);
    stream
        .emit_result_success(
            &"next".into(),
            "end_turn",
            &CostSnapshot::default(),
            "off",
            None,
            &[],
        )
        .await;
    stream.finish().await.unwrap();
    let raw = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
    let rows: Vec<_> = raw
        .lines()
        .map(|line| Utf16JsonProjection::parse(line).unwrap())
        .collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].subprojection("/structured_output").unwrap(), value);
    assert_eq!(
        rows[0].string_at("/result"),
        Some(r#"{"answer":"a\ud800b"}"#)
    );
    assert!(!rows[1].contains_property("structured_output"));
    assert_eq!(rows[1].string_at("/result"), Some("next"));
}

#[tokio::test]
async fn prepared_result_keeps_exact_denials_when_session_history_advances() {
    let (stream, bytes) = stream();
    let history = Arc::new(Mutex::new(Vec::new()));
    stream.share_permission_denials(history.clone());
    stream.begin_query_usage().await;
    for id in ["one", "two"] {
        history.lock().await.push(PermissionDenial {
            tool_name: "Read".into(),
            tool_use_id: id.into(),
            tool_input: Utf16JsonProjection::parse(r#"{"file_path":"\ud800"}"#).unwrap(),
        });
    }
    let (frame, inputs) = stream
        .prepare_result_success("ok", "end_turn", &CostSnapshot::default(), "off", None, &[])
        .await;
    history.lock().await.push(PermissionDenial {
        tool_name: "Write".into(),
        tool_use_id: "later".into(),
        tool_input: project_json_value(&json!({})),
    });
    stream
        .enqueue_result_frame(&frame, Some(&"ok".into()), inputs)
        .await;
    stream.finish().await.unwrap();
    let raw = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
    assert_eq!(
        raw.matches(r#""tool_input":{"file_path":"\ud800"}"#)
            .count(),
        2
    );
    assert!(!raw.contains("later"));
}

#[tokio::test]
async fn sdk_bash_rule_label_only_projects_an_accepted_read_only_config_decision() {
    use lingxi_core::host::orchestrator::ToolResultFrameMetadata;
    let accepted = json!({"decision":"accept","source":"config","reason_type":"subcommandResults"});
    let rejected = json!({"decision":"reject","source":"config","reason_type":"subcommandResults"});
    let explicit = json!({"decision":"accept","source":"user","reason_type":"subcommandResults"});
    let mode = json!({"decision":"accept","source":"config","reason_type":"mode"});
    let rule = json!({"decision":"accept","source":"config","reason_type":"rule"});
    for (enabled, tool, unchanged_read, denial, original, expected) in [
        (true, "Bash", true, None, &accepted, &rule),
        (false, "Bash", true, None, &accepted, &accepted),
        (true, "Bash", false, None, &accepted, &accepted),
        (
            true,
            "Bash",
            true,
            Some("permission-rule"),
            &rejected,
            &rejected,
        ),
        (true, "Bash", true, Some("cancelled"), &accepted, &accepted),
        (true, "Bash", true, None, &rejected, &rejected),
        (true, "Bash", true, None, &explicit, &explicit),
        (true, "Bash", true, None, &mode, &mode),
        (true, "Read", true, None, &accepted, &accepted),
        (true, "SendMessage", false, None, &accepted, &accepted),
    ] {
        let (mut stream, bytes) = stream();
        stream.use_sdk_bash_rule_label = enabled;
        let id = ToolUseId::from("tool_1");
        let metadata = ToolResultFrameMetadata {
            unmodified_read_only_bash: unchanged_read,
            permission_decision: Some(project_json_value(original)),
            ..Default::default()
        };
        stream
            .emit_tool_result_with_metadata(
                &id,
                tool,
                &"ok".into(),
                &project_json_value(&json!({"stdout":"ok"})),
                None,
                denial,
                &metadata,
            )
            .await;
        stream.finish().await.unwrap();
        let raw = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
        let row: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            &row["tool_result_meta"][0]["permission_decision"], expected,
            "{tool} {raw}"
        );
        assert_eq!(
            metadata
                .permission_decision
                .as_ref()
                .unwrap()
                .to_json_string()
                .unwrap(),
            original.to_string()
        );
    }
}
