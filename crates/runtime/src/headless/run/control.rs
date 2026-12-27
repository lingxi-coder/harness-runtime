use super::suggestions::{SdkPromptSuggestions, StreamFileSuggestionIndex};
use crate::headless::stream_json_input::ControlPlaneWriter;
use crate::headless::HeadlessRuntime as Runtime;
use lingxi_core::host::OrchestratorHandle;
use lingxi_core::types::utf16_json::{JsonValueView, Utf16JsonProjection};
use permission;
use serde_json::{json, Value};
use std::sync::Arc;

/// Resolution of a `set_model` control request's `model` field against the
/// session default, byte-faithful to claude-code 2.1.208's engine handler:
/// `if(fr!=null&&typeof fr!=="string"){…reject…} let or=model??"default",
/// Jr=or.trim().toLowerCase()==="default",vr=Jr?SE():or`.
pub(super) enum SetModelTarget {
    /// Apply the Native default sentinel. Keep it distinct from a concrete
    /// model so the orchestrator can clear an explicit override without
    /// applying the concrete-candidate admission gate.
    Default,
    /// Apply the raw concrete model requested by the caller.
    Apply(String),
    /// The `model` field was present but neither a string nor null — reject.
    Reject,
}

fn native_json_value_for_error(
    projection: &Utf16JsonProjection,
    pointer: &str,
    field: Option<JsonValueView<'_>>,
    quote_strings: bool,
) -> String {
    let Some(field) = field else {
        return "undefined".to_owned();
    };
    if !quote_strings {
        if let Some(value) = field.as_str() {
            return value.to_owned();
        }
    }
    projection
        .subprojection(pointer)
        .ok()
        .and_then(|value| value.to_json_string().ok())
        .unwrap_or_else(|| "undefined".to_owned())
}

fn resolve_set_proactivity_offer_bypass(
    projection: &Utf16JsonProjection,
) -> Result<Option<bool>, String> {
    let field = projection.get_property("offer_bypass");
    match field {
        None => Ok(None),
        Some(value) => match value.as_bool() {
            Some(value) => Ok(Some(value)),
            None => Err(format!(
                "Cannot set proactivity: offer_bypass must be a boolean when present (got {})",
                native_json_value_for_error(projection, "/offer_bypass", Some(value), true)
            )),
        },
    }
}

fn sdk_message_server_is_connected(status: &Utf16JsonProjection, server: &str) -> bool {
    sdk_message_server_units_are_connected(status, &server.encode_utf16().collect::<Vec<_>>())
}

fn sdk_message_server_units_are_connected(status: &Utf16JsonProjection, server: &[u16]) -> bool {
    (0..status.array_len("/mcpServers").unwrap_or(0)).any(|index| {
        status
            .string_units(&format!("/mcpServers/{index}/name"))
            .as_deref()
            == Some(server)
            && status.string_at(&format!("/mcpServers/{index}/status")) == Some("connected")
    })
}

pub(super) fn resolve_set_model_target(field: Option<JsonValueView<'_>>) -> SetModelTarget {
    // CC: `fr != null` — in JS `!= null` covers both `null` and `undefined`, so
    // an explicit JSON `null` is treated as absent (→ default), not a type
    // error. `model ?? "default"` collapses absent/null to `"default"`.
    let requested = match field {
        Some(value) if value.is_null() => "default",
        None => "default",
        Some(value) => match value.as_str() {
            Some(requested) => requested,
            None => return SetModelTarget::Reject,
        },
    };
    // CC: `or.trim().toLowerCase() === "default"` — JS whitespace, case-insensitive.
    if lingxi_core::host::effort::trim_js_whitespace(requested).to_lowercase() == "default" {
        SetModelTarget::Default
    } else {
        // CC: `vr = Jr ? SE() : or` — the RAW requested string (untrimmed).
        SetModelTarget::Apply(requested.to_string())
    }
}

async fn apply_initialize_tool_aliases(
    orchestrator: &Arc<orchestrator::ConversationOrchestrator>,
    request: &Utf16JsonProjection,
) -> Result<(), String> {
    if request.get_property("toolAliases").is_none() {
        return Ok(());
    }
    let aliases = request
        .subprojection("/toolAliases")
        .map_err(|error| format!("initialize: invalid toolAliases source: {error}"))?;
    orchestrator.set_native_tool_aliases(aliases).await
}

/// Dispatch a single `control_request` frame using initialization data collected
/// before the asynchronous dispatcher task starts.
#[allow(clippy::too_many_arguments)]
pub(super) async fn dispatch_control_request(
    subtype: &str,
    request_id: &str,
    frame: &Utf16JsonProjection,
    writer: &ControlPlaneWriter,
    cancel_tx: &tokio::sync::watch::Sender<bool>,
    lifecycle: &crate::headless::queued_commands::QueueLifecycle,
    orchestrator: &Arc<orchestrator::ConversationOrchestrator>,
    task_registry: &Arc<tasks::registry::TaskRegistry>,
    session_cwd: &Arc<tool_api::SessionCwd>,
    control_plane: &Arc<crate::headless::control_plane::StdioControlPlane>,
    end_notify: &Arc<tokio::sync::Notify>,
    init_commands: &[Utf16JsonProjection],
    init_agents: &[serde_json::Value],
    init_models: &[serde_json::Value],
    init_account: &serde_json::Value,
    sandbox_enabled: bool,
    init_fast_mode_state: &'static str,
    init_fast_mode_disabled_reason: Option<&'static str>,
    file_suggestions: &StreamFileSuggestionIndex,
    prompt_suggestions: &Arc<SdkPromptSuggestions>,
    host: &dyn crate::headless::host::HeadlessHostServices,
    auxiliary_tasks: &Arc<super::PrintAuxTaskGroup>,
    execution_errors: &Arc<std::sync::Mutex<Vec<String>>>,
) -> Result<(), crate::headless::stream_json_input::InputError> {
    // The writer wrapper keeps the exact native request identity beside display
    // JSON; serde Value cannot represent an unpaired UTF-16 request id.
    let request_projection = frame
        .subprojection("/request")
        .unwrap_or_else(|_| Utf16JsonProjection::parse("{}").expect("valid empty object"));
    let sdk_configs = (subtype == "initialize")
        .then(|| crate::headless::sdk_mcp_transport::sdk_servers_from_initialize(frame));
    let writer = RequestReplyWriter {
        writer,
        delivery_error: std::sync::Mutex::new(None),
        request_id: frame
            .subprojection("/request_id")
            .unwrap_or_else(|_| Utf16JsonProjection::from(request_id)),
    };
    // The request projection keeps exact source strings and keys across dispatch.
    let field = |key: &str| request_projection.get_property(key);

    match subtype {
        "initialize" => {
            if let Err(error) =
                super::super::sdk_mcp_server_controls::validate_initialize(&request_projection)
            {
                writer.reply_error(request_id, &error);
                return writer.finish();
            }
            if let Err(error) =
                apply_initialize_tool_aliases(orchestrator, &request_projection).await
            {
                writer.reply_error(request_id, &error);
                return writer.finish();
            }
            orchestrator.apply_native_proactivity_initialize(
                field("proactivity").and_then(JsonValueView::as_bool),
                field("reinitialize").and_then(JsonValueView::as_bool) == Some(true),
            );
            prompt_suggestions.initialize(
                field("promptSuggestions").and_then(JsonValueView::as_bool),
                host.environment_variable("CLAUDE_CODE_ENTRYPOINT")
                    .as_deref()
                    == Some("remote_cowork"),
            );
            let snapshot = InitializeSnapshot::collect(
                orchestrator,
                task_registry,
                control_plane,
                host,
                &request_projection,
                sandbox_enabled,
            )
            .await;
            let payload = initialize_response_payload_scaffold(
                init_agents,
                init_models,
                init_account,
                host.process_id(),
                init_fast_mode_state,
                init_fast_mode_disabled_reason,
                &snapshot,
            );
            let mut configs = sdk_configs.unwrap_or_default();
            for config in &mut configs {
                config.metadata.relayed = host.is_remote_control_transport();
            }
            orchestrator
                .finalize_sdk_mcp_initialize_names(&mut configs)
                .await;
            orchestrator
                .apply_sdk_mcp_initialize_policies(&configs)
                .await;
            let names = configs
                .iter()
                .map(|config| config.name.clone())
                .collect::<Vec<_>>();
            let mut manifest_parked = false;
            let mut manifest_status = None;
            if let Some(transport) = control_plane.sdk_mcp_transport() {
                transport.configure_server_names(&configs);
                if let Some(statuses) = transport.park_manifests(
                    &names,
                    request_projection
                        .subprojection("/sdkMcpServerManifests")
                        .ok()
                        .as_ref(),
                ) {
                    manifest_parked = statuses.object_entries().is_some_and(|statuses| {
                        statuses
                            .into_iter()
                            .any(|status| status.value.as_str() == Some("parked"))
                    });
                    manifest_status = Some(statuses);
                }
            }
            let mut payload = projection_from_value(&payload);
            if !snapshot.session_cron_list.is_empty() {
                payload
                    .set_pointer(
                        "/work_in_flight/session_cron_list",
                        projected_array(snapshot.session_cron_list),
                    )
                    .expect("valid session cron projections");
            }
            if let Some(status) = manifest_status {
                payload
                    .set_field("sdk_mcp_manifests_parked", status)
                    .expect("manifest status projection");
            }
            payload
                .set_field("commands", projected_array(init_commands.to_vec()))
                .expect("valid initialize command projections");
            payload
                .set_field("output_style", super::init_output_style(orchestrator).await)
                .expect("valid active output style projection");
            if let Some(styles) = orchestrator.output_styles().await {
                let mut names = styles
                    .styles
                    .into_iter()
                    .map(|(name, _)| name)
                    .collect::<Vec<_>>();
                // Og uses Object.keys(r2(...)): canonical array-index names
                // precede the other names, whose insertion order is retained.
                names.sort_by_key(|name| {
                    name.parse::<u32>()
                        .ok()
                        .filter(|index| *index != u32::MAX && index.to_string() == *name)
                        .map_or((1, 0), |index| (0, index))
                });
                payload
                    .set_field(
                        "available_output_styles",
                        projected_array(names.into_iter().map(Into::into).collect()),
                    )
                    .expect("valid output style names");
            }
            let mut connect_after_reply = Some(configs);
            if !manifest_parked && !names.is_empty() {
                let configs = connect_after_reply.take().unwrap_or_default();
                let completed = tokio_util::sync::CancellationToken::new();
                let done = completed.clone();
                let owner = orchestrator.clone();
                auxiliary_tasks.push(tokio::spawn(async move {
                    owner.connect_sdk_mcp_servers(configs).await;
                    done.cancel();
                }));
                if let Some(transport) = control_plane.sdk_mcp_transport() {
                    tokio::select! {
                        _ = transport.wait_for_handshake_admission(&names) => {},
                        _ = completed.cancelled() => {},
                    }
                }
            }
            writer.reply_initialize(
                payload,
                control_plane.pending_permission_requests().await,
                control_plane.pending_user_dialog_requests().await,
            );
            writer.finish()?;
            if let Some(configs) = connect_after_reply.filter(|configs| !configs.is_empty()) {
                let orchestrator = orchestrator.clone();
                auxiliary_tasks.push(tokio::spawn(async move {
                    orchestrator.connect_sdk_mcp_servers(configs).await;
                }));
            }
        }
        "set_prompt_suggestions_paused" => {
            match crate::headless::sdk_prompt_suggestions::parse_paused(field("paused")) {
                Ok(paused) => {
                    prompt_suggestions.set_paused(paused);
                    writer.reply_success(request_id, None);
                }
                Err(error) => writer.reply_error(request_id, &error),
            }
        }
        "interrupt" => {
            let cancel_queued =
                field("cancel_queued").and_then(JsonValueView::as_bool) == Some(true);
            if !cancel_queued && field("send_now").and_then(JsonValueView::as_bool) == Some(true) {
                let waiting = lifecycle.queued.still_queued();
                let named = field("message_uuid")
                    .filter(|value| !value.is_null() && value.as_str() != Some(""));
                let has_waiting = match named {
                    None => !waiting.is_empty(),
                    Some(value) => value
                        .as_str()
                        .is_some_and(|uuid| waiting.iter().any(|queued| queued == uuid)),
                };
                let outcome = if !has_waiting {
                    "nothing_waiting"
                } else if !control_plane.is_busy().await {
                    "delivering"
                } else if control_plane.cancel_active_turn().await {
                    let _ = cancel_tx.send(true);
                    "stopped"
                } else {
                    "delivering"
                };
                writer.reply_success(
                    request_id,
                    Some(json!({"still_queued":waiting,"send_now":outcome})),
                );
                return writer.finish();
            }
            let aim = if cancel_queued {
                None
            } else {
                parse_interrupt_turn_aim(field("for_user_message_uuids"))
            };
            if aim
                .as_ref()
                .is_some_and(|aim| lifecycle.queued.current_turn_matches(aim) == Some(false))
            {
                writer.reply_success(
                    request_id,
                    Some(json!({"still_queued":lifecycle.queued.still_queued(),"turn":"spared"})),
                );
                return writer.finish();
            }
            let stopped = control_plane.cancel_active_turn().await;
            prompt_suggestions.discard();
            let _ = cancel_tx.send(stopped);
            if cancel_queued {
                let cancelled = lifecycle.queued.cancel_all_queued();
                for uuid in &cancelled {
                    writer.record(
                        lifecycle.emit(uuid, crate::headless::queued_commands::LIFECYCLE_CANCELLED),
                    );
                }
                writer.reply_success(
                    request_id,
                    Some(json!({"still_queued": [], "cancelled": cancelled})),
                );
            } else {
                let mut receipt = json!({"still_queued": lifecycle.queued.still_queued()});
                if aim.is_some() {
                    receipt["turn"] = json!(if stopped { "stopped" } else { "idle" });
                }
                writer.reply_success(request_id, Some(receipt));
            }
        }
        "cancel_async_message" => {
            let cancelled = field("message_uuid")
                .and_then(JsonValueView::as_str)
                .is_some_and(|uuid| lifecycle.queued.cancel_one(uuid));
            if cancelled {
                writer.record(
                    lifecycle.emit(
                        field("message_uuid")
                            .and_then(JsonValueView::as_str)
                            .expect("matched string UUID"),
                        crate::headless::queued_commands::LIFECYCLE_CANCELLED,
                    ),
                );
            }
            writer.reply_success(request_id, Some(json!({"cancelled":cancelled})));
        }
        "set_model" => {
            // Native set_model owns a case-insensitive trimmed `default`
            // sentinel. Concrete values retain their source projection until
            // the orchestrator separates a known route from a provider-local
            // model source.
            let request = match resolve_set_model_target(field("model")) {
                SetModelTarget::Default => lingxi_core::host::ModelSelectionRequest::Reset {
                    origin: lingxi_core::host::ModelSelectionOrigin::Sdk,
                },
                SetModelTarget::Apply(target) => {
                    let raw_source = frame
                        .subprojection("/model")
                        .ok()
                        .unwrap_or_else(|| Utf16JsonProjection::from(target.clone()));
                    let parsed = raw_source
                        .string_units("")
                        .and_then(|units| String::from_utf16(&units).ok());
                    let (source, route_hint) = if let Some(parsed) = parsed {
                        let listings = orchestrator.list_model_listings().await;
                        let (model, profile) =
                            lingxi_core::host::parse_model_ref(&parsed, &listings);
                        let source = Utf16JsonProjection::from(model.clone());
                        let hint = profile.map(|profile| lingxi_core::host::ModelRouteAnchor {
                            model,
                            profile: Some(profile),
                        });
                        (source, hint)
                    } else {
                        (raw_source, None)
                    };
                    lingxi_core::host::ModelSelectionRequest::Select {
                        source,
                        route_hint,
                        origin: lingxi_core::host::ModelSelectionOrigin::Sdk,
                        validation:
                            lingxi_core::host::ModelValidationMode::GzrAbortAfterFiveSeconds,
                    }
                }
                SetModelTarget::Reject => {
                    // CC 2.1.208: `set_model: model must be a string`.
                    writer.reply_error(request_id, "set_model: model must be a string");
                    return writer.finish();
                }
            };
            match orchestrator.select_model(request).await {
                Ok(()) => writer.reply_success(request_id, None),
                Err(e) => writer.reply_error(request_id, &e.to_string()),
            }
        }
        "set_max_thinking_tokens" => {
            let max_tokens_update = match field("max_thinking_tokens") {
                None => None,
                Some(value) if value.is_null() => Some(None),
                Some(value) => value
                    .as_number()
                    .and_then(llm_runtime::model::thinking_state::NativeIntegerNumber::new)
                    .map(Some),
            };
            let max_tokens_valid =
                field("max_thinking_tokens").is_none() || max_tokens_update.is_some();
            let display_valid = match field("thinking_display") {
                None => true,
                Some(value) if value.is_null() => true,
                Some(value) => value
                    .as_str()
                    .is_some_and(|value| value == "summarized" || value == "omitted"),
            };
            if !max_tokens_valid || !display_valid {
                writer.reply_error(
                    request_id,
                    "set_max_thinking_tokens: max_thinking_tokens must be an integer or null and thinking_display must be \"summarized\", \"omitted\", or null",
                );
                return writer.finish();
            }
            if let Some(value) = max_tokens_update {
                orchestrator.set_max_thinking_tokens_override(value);
            }
            if let Some(value) = field("thinking_display") {
                orchestrator.set_thinking_display(value.as_str());
            }
            writer.reply_success(request_id, None);
        }
        "rename_session" => {
            let title = field("title").and_then(JsonValueView::as_str).unwrap_or("");
            if title.trim().is_empty() {
                writer.reply_error(request_id, "title must be non-empty");
                return writer.finish();
            }
            match orchestrator.rename_session(title.to_string().into()).await {
                Ok(()) => writer.reply_success(request_id, None),
                Err(err) => writer.reply_error(request_id, &format!("rename_session: {err}")),
            }
        }
        "mcp_status" => match orchestrator.sdk_mcp_status().await {
            Ok(status) => writer.reply_projected_payload(status),
            Err(error) => writer.reply_error(request_id, &error),
        },
        "mcp_set_servers" => {
            let parsed = match super::super::sdk_mcp_server_controls::parse_set_servers(
                &request_projection,
                host.is_remote_control_transport(),
            ) {
                Ok(parsed) => parsed,
                Err(error) => {
                    writer.reply_error(request_id, &error);
                    return writer.finish();
                }
            };
            if let Some(tools) = parsed.denied_tools {
                orchestrator.replace_control_mcp_denied_tools(tools);
            }
            let transport = control_plane.sdk_mcp_transport();
            let retire = |names: &[String]| {
                if let Some(transport) = &transport {
                    transport.retire_server_keys(names);
                }
            };
            match orchestrator
                .set_mcp_servers_from_control(
                    parsed.configs,
                    parsed.errors,
                    host.is_remote_control_transport(),
                    &host.mcp_operator_owned_server_names(),
                    &retire,
                )
                .await
            {
                Ok((response, connect_sdk)) => {
                    if let Some(transport) = &transport {
                        transport.configure_server_names(&connect_sdk);
                    }
                    writer.reply_projected_payload(response);
                    writer.finish()?;
                    if !connect_sdk.is_empty() {
                        let owner = orchestrator.clone();
                        auxiliary_tasks.push(tokio::spawn(async move {
                            owner.connect_control_mcp_servers(connect_sdk).await;
                        }));
                    }
                }
                Err(error) => writer.reply_error(request_id, &error),
            }
        }
        "mcp_call" => {
            // Replacement cancels the previous owner even if this new
            // request is rejected by the synchronous validation below.
            let owner = control_plane.begin_inbound_ui_request(&writer.request_id)?;
            let Some(tool_units) = field("tool").and_then(JsonValueView::code_units) else {
                writer.reply_error(request_id, "mcp_call: tool must be a string");
                return writer.finish();
            };
            // Only a display fallback travels beside the request. Execution
            // and diagnostics consume its exact `/tool` source projection.
            let tool = String::from_utf16_lossy(tool_units);
            let local = !host.is_remote_control_transport() && !host.redacts_persisted_content();
            let checked = match field("check_permissions") {
                None => false,
                Some(value) => match value.as_bool() {
                    Some(false) => false,
                    Some(true) if local => true,
                    Some(true) => {
                        writer.reply_error(
                            request_id,
                            "The tool did not run: check_permissions is not available here.",
                        );
                        return writer.finish();
                    }
                    None => {
                        writer.reply_error(
                            request_id,
                            "mcp_call: check_permissions must be a boolean",
                        );
                        return writer.finish();
                    }
                },
            };
            let program_result = local
                && field("result_not_for_model").and_then(JsonValueView::as_bool) == Some(true);
            let environment = super::super::sdk_mcp_call::CallEnvironment {
                essential_traffic_only: host
                    .environment_variable("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC")
                    .is_some_and(|value| {
                        matches!(
                            value.to_ascii_lowercase().as_str(),
                            "1" | "true" | "yes" | "on"
                        )
                    }),
                program_result,
                checked,
                file_store: super::super::host::mcp_staged_store_for_session(
                    host,
                    &session_cwd.cwd(),
                ),
            };
            let call = request_projection.clone();
            let request_id = writer.request_id.clone();
            let reply = control_plane.outbound_writer();
            let orchestrator = orchestrator.clone();
            let cancel = owner.cancellation_token();
            let errors = execution_errors.clone();
            let stopped = end_notify.clone();
            auxiliary_tasks.push(tokio::spawn(async move {
                let result = super::super::sdk_mcp_call::execute(
                    &orchestrator,
                    &tool,
                    &call,
                    environment,
                    cancel,
                )
                .await;
                let delivered = owner.reply_if_current(|| match result {
                    Ok(payload) => reply.reply_success_projected(request_id, Some(payload)),
                    Err(error) => reply.reply_error_projected(request_id, error.into()),
                });
                if let Err(error) = delivered {
                    errors
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(error.to_string());
                    stopped.notify_one();
                }
            }));
        }
        "mcp_message" => {
            if let (Some(server), Ok(message), Some(transport)) = (
                field("server_name").and_then(JsonValueView::code_units),
                request_projection.subprojection("/message"),
                control_plane.sdk_mcp_transport(),
            ) {
                let connected = orchestrator.sdk_mcp_message_is_connected(server).await;
                if connected {
                    if let Err(error) = transport.deliver_units(server, &message) {
                        tracing::debug!(server = %String::from_utf16_lossy(server), %error, "Ignoring late SDK MCP message");
                    }
                }
            }
            // Native acknowledges this control subtype even for unknown
            // servers, missing wrapper fields, or invalid JSON-RPC payloads.
            writer.reply_success(request_id, None);
        }
        "mcp_read_resource" => {
            let (server, uri) = match (
                field("serverName").and_then(JsonValueView::as_str),
                field("uri").and_then(JsonValueView::as_str),
            ) {
                (Some(server), Some(uri)) if uri.starts_with("ui://") => {
                    (server.to_owned(), uri.to_owned())
                }
                invalid => {
                    let message = match invalid {
                        (None, _) => "mcp_read_resource: serverName must be a string",
                        (_, None) => "mcp_read_resource: uri must be a string",
                        _ => "mcp_read_resource: uri must use the ui:// scheme",
                    };
                    writer.reply_error(request_id, message);
                    return writer.finish();
                }
            };
            let owner = control_plane.begin_inbound_ui_request(&writer.request_id)?;
            let id = writer.request_id.clone();
            let reply = control_plane.outbound_writer();
            let orchestrator = orchestrator.clone();
            let cancel = owner.cancellation_token();
            let errors = execution_errors.clone();
            let stopped = end_notify.clone();
            auxiliary_tasks.push(tokio::spawn(async move {
                let result = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => Err("mcp_read_resource: cancelled".to_owned()),
                    answer = tokio::time::timeout(std::time::Duration::from_secs(30),
                        orchestrator.read_sdk_mcp_resource(&server, &uri)) =>
                        answer.unwrap_or_else(|_| Err("mcp_read_resource: timed out".to_owned())),
                };
                if let Err(error) = owner.reply_if_current(|| match result {
                    Ok(payload) => reply.reply_success_projected(id, Some(payload)),
                    Err(error) => reply.reply_error_projected(id, error.into()),
                }) {
                    errors
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(error.to_string());
                    stopped.notify_one();
                }
            }));
        }
        "ui_attach" => match validate_ui_attach(&request_projection) {
            Ok((client, surface, viewport)) => {
                let answers = field("answers").map(|answers| {
                    (0..answers.array_len().unwrap_or_default())
                        .filter_map(|index| {
                            answers.get_index(index).and_then(JsonValueView::as_str)
                        })
                        .filter_map(lingxi_core::host::ModRemoteUiAnswer::parse)
                        .collect()
                });
                let (surfaces, event) =
                    orchestrator.prepare_sdk_ui_surface_attach(&client, surface, viewport, answers);
                writer.reply_success(request_id, Some(json!({"surfaces":surfaces})));
                writer.finish()?;
                spawn_ui_surface_event(
                    auxiliary_tasks,
                    orchestrator.clone(),
                    "session.attach",
                    event,
                );
            }
            Err(error) => writer.reply_error(request_id, error),
        },
        "ui_detach" => {
            if let Some(client) = field("client_id")
                .and_then(JsonValueView::as_str)
                .filter(|client| orchestrator::mod_surface_roster::valid_client_id(client))
            {
                let (detached, surfaces, event) =
                    orchestrator.prepare_sdk_ui_surface_detach(client);
                writer.reply_success(
                    request_id,
                    Some(json!({"detached":detached,"surfaces":surfaces})),
                );
                writer.finish()?;
                spawn_ui_surface_event(
                    auxiliary_tasks,
                    orchestrator.clone(),
                    "session.detach",
                    event,
                );
            } else {
                writer.reply_error(request_id, "ui_detach: client_id must be 1-64 of letters, digits, . _ - (the colon is the engine's)");
            }
        }
        "ui_render" | "ui_client_module" | "ui_message" | "ui_client_fault" | "ui_client_press"
        | "ui_press" | "ui_input" | "ui_select" => {
            let request =
                match hooks::mods::normalize_mod_ui_control_request(request_projection.clone()) {
                    Ok(request) => request,
                    Err(error) => {
                        writer.reply_error(request_id, &error.to_string());
                        return writer.finish();
                    }
                };
            // Native ui_client_module is synchronous. The other UI operations
            // are admitted tasks, so their Mod awaits cannot block Stop/cancel.
            if subtype == "ui_client_module" {
                match orchestrator.mod_ui_control(request).await {
                    Ok(outcome) => writer.reply_projected_payload(outcome.response),
                    Err(error) => writer.reply_error(request_id, &error.to_string()),
                }
            } else {
                let inbound = if subtype == "ui_render" {
                    // Validation above precedes replacement of an existing ID.
                    let guard = control_plane.begin_inbound_ui_request(&writer.request_id)?;
                    let event = orchestrator.prepare_sdk_ui_render_attach(&request);
                    spawn_ui_surface_event(
                        auxiliary_tasks,
                        orchestrator.clone(),
                        "session.attach",
                        event,
                    );
                    Some(guard)
                } else {
                    None
                };
                let orchestrator = orchestrator.clone();
                let reply = control_plane.outbound_writer();
                let request_id = writer.request_id.clone();
                let plane = control_plane.clone();
                let end_notify = end_notify.clone();
                let execution_errors = execution_errors.clone();
                auxiliary_tasks.push(tokio::spawn(async move {
                    // Cancellation suppresses the reply, but never drops the
                    // Mod owner future. Native hGe.run receives no abort signal.
                    let outcome = orchestrator.mod_ui_control(request).await;
                    let send_reply = || match outcome {
                        Ok(outcome) => {
                            reply.reply_success_projected(request_id, Some(outcome.response))
                        }
                        Err(error) => reply.reply_error_projected(
                            request_id,
                            Utf16JsonProjection::from(error.to_string()),
                        ),
                    };
                    let result = match inbound {
                        Some(guard) => guard.reply_if_live(send_reply),
                        None => send_reply(),
                    };
                    if let Err(error) = result {
                        execution_errors
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push(error.to_string());
                        plane.shutdown(&error.to_string()).await;
                        end_notify.notify_one();
                    }
                }));
            }
        }
        "get_context_usage" => {
            // §2.2 #9: token-budget breakdown (shape inferred — not byte-dumped).
            writer.reply_context_usage(orchestrator.context_window_usage().await);
        }
        "get_session_cost" => {
            // §2.2 #10: `{text}` (format inferred — not byte-dumped).
            let cost = orchestrator.snapshot_cost().await;
            writer.reply_success(
                request_id,
                Some(json!({"text": format!("Total cost: ${:.4}", cost.total_usd)})),
            );
        }
        "get_usage" => {
            // §2.2 #11: usage snapshot (shape inferred — not byte-dumped).
            let cost = orchestrator.snapshot_cost().await;
            writer.reply_success(
                request_id,
                Some(json!({
                    "input_tokens": cost.input_tokens,
                    "output_tokens": cost.output_tokens,
                    "cache_read_tokens": cost.cache_read_tokens,
                    "cache_creation_tokens": cost.cache_creation_tokens,
                    "total_tokens": cost.total_tokens
                })),
            );
        }
        "stop_task" => {
            // §2.2 #38: best-effort kill; not_found/not_running ⇒ success `{}`.
            if let Some(task_id) = field("task_id").and_then(JsonValueView::as_str) {
                // The control-channel `stopTask` — claude-code's `source:"user"`
                // caller, which inherits `killedBy = "user"`.
                let _ = task_registry.kill_with_reason(task_id, "user").await;
            }
            writer.reply_success(request_id, Some(json!({})));
        }
        "background_tasks" => {
            // claude-code's SDK/bridge `background_tasks` request:
            // `if(D.toolUseId!==void 0){let ue=Ode(D.toolUseId,F);Xe(r,{backgrounded:ue})}
            //  else zM(F),Xe(r,{})`.
            //
            // `K4t` validation runs FIRST, before the disabled gate: absent,
            // null or empty means "background everything", a string means
            // "background that one tool call", and any other JSON type is a
            // hard error.
            enum Target {
                All,
                One(String),
                Invalid,
            }
            let target = match field("tool_use_id") {
                None => Target::All,
                Some(value) if value.is_null() => Target::All,
                Some(value) => match value.as_str() {
                    Some("") => Target::All,
                    Some(id) => Target::One(id.to_owned()),
                    None => Target::Invalid,
                },
            };
            match target {
                Target::Invalid => {
                    writer.reply_error(request_id, "background_tasks: tool_use_id must be a string")
                }
                _ if lingxi_core::host::env::is_env_truthy(
                    host.environment_variable(branding::DISABLE_BACKGROUND_TASKS_ENV)
                        .as_deref(),
                ) =>
                {
                    writer.reply_error(request_id, "Background tasks are disabled in this session.")
                }
                Target::One(id) => {
                    let backgrounded = task_registry.background_task_for_tool_use(&id).await;
                    writer.reply_success(request_id, Some(json!({"backgrounded": backgrounded})));
                }
                Target::All => {
                    task_registry.background_all_tasks().await;
                    writer.reply_success(request_id, Some(json!({})));
                }
            }
        }
        "register_repo_root" => {
            let request = request_projection
                .to_json_string()
                .map_err(|error| error.to_string())
                .and_then(|json| {
                    serde_json::from_str::<lingxi_core::host::RegisterRepoRootRequest>(&json)
                        .map_err(|error| error.to_string())
                });
            match request {
                Ok(request) if !request.path.trim().is_empty() => {
                    match orchestrator.register_repo_root(request).await {
                        Ok(outcome) => match serde_json::to_value(outcome) {
                            Ok(value) => writer.reply_success(request_id, Some(value)),
                            Err(error) => writer.reply_error(
                                request_id,
                                &format!("register_repo_root: failed to encode response: {error}"),
                            ),
                        },
                        Err(error) => {
                            writer.reply_error(request_id, &format!("register_repo_root: {error}"));
                        }
                    }
                }
                Ok(_) => {
                    writer.reply_error(request_id, "register_repo_root: path must not be empty")
                }
                Err(error) => writer.reply_error(
                    request_id,
                    &format!("register_repo_root: invalid request: {error}"),
                ),
            }
        }
        "set_cwd" => {
            // Move the live session to another directory. This crosses the
            // TRUST boundary — the target's files become readable and writable
            // under the session's rules — so an untrusted directory is
            // confirmed by the client before the move, via the
            // `needs_trust` → `trust_accepted` + `trusted_directory` echo
            // handshake. The decision (and every byte-exact rejection) lives in
            // `permission::set_cwd`; this arm only gathers the facts and
            // performs the move.
            let request = permission::set_cwd::SetCwdRequest {
                path: field("path")
                    .and_then(JsonValueView::as_str)
                    .unwrap_or_default()
                    .to_string(),
                trust_accepted: field("trust_accepted").and_then(JsonValueView::as_bool),
                trusted_directory: field("trusted_directory")
                    .and_then(JsonValueView::as_str)
                    .map(str::to_string),
            };
            let trimmed = request.path.trim().to_string();
            let raw = std::path::PathBuf::from(&trimmed);
            let target = if raw.is_absolute() {
                raw
            } else {
                session_cwd.cwd().join(raw)
            };
            // Canonicalise when we can; a path that cannot be canonicalised is
            // reported at the path the user typed, not at a half-resolved one.
            let display = std::fs::canonicalize(&target).unwrap_or(target.clone());
            let display_str = display.to_string_lossy().into_owned();
            let resolved = if !display.exists() {
                permission::set_cwd::ResolvedPath::NotFound(display_str.clone())
            } else if display.is_dir() {
                permission::set_cwd::ResolvedPath::Directory(display_str.clone())
            } else {
                permission::set_cwd::ResolvedPath::NotADirectory(display_str.clone())
            };
            // A relocation must own the same lease as admitted operations,
            // not just sample the busy token before an async transcript move.
            let _cwd_operation = control_plane.try_lock_operation();
            let ctx = permission::set_cwd::SetCwdContext {
                resolved,
                current_cwd: session_cwd.cwd().to_string_lossy().into_owned(),
                // `Cd(…)` rules have no port representation yet, so no rule can
                // block. Left explicit rather than implied: when Cd rules land,
                // this is the one line that has to change.
                blocking_cd_rule: None,
                // No config path (no resolvable home) ⇒ nothing can be
                // recorded as trusted, so the handshake runs — fail closed.
                trusted: host.trust_config_path().is_some_and(|p| {
                    migrations::global_config::check_has_trust_dialog_accepted(&p, &display)
                }),
                project_root: permission::set_cwd::project_root_of(&display)
                    .map(|p| p.to_string_lossy().into_owned()),
                // The control channel is served off the turn loop, so a
                // concurrently running turn is exactly what this guards.
                busy: _cwd_operation.is_none() || control_plane.is_busy().await,
            };
            match permission::set_cwd::decide_set_cwd(&request, &ctx) {
                permission::set_cwd::SetCwdDecision::Respond(
                    permission::set_cwd::SetCwdResponse::Invalid(message),
                ) => writer.reply_error(request_id, &message),
                permission::set_cwd::SetCwdDecision::Respond(
                    permission::set_cwd::SetCwdResponse::Rejected { reason, message },
                ) => writer.reply_success(
                    request_id,
                    Some(json!({
                        "status": "rejected",
                        "reason": reason.as_str(),
                        "message": message,
                    })),
                ),
                permission::set_cwd::SetCwdDecision::Respond(
                    permission::set_cwd::SetCwdResponse::NeedsTrust {
                        directory,
                        trust_root,
                    },
                ) => {
                    let mut payload = serde_json::Map::new();
                    payload.insert("status".into(), json!("needs_trust"));
                    payload.insert("directory".into(), json!(directory));
                    // Omitted, not null, when there is nothing useful to offer.
                    if let Some(root) = trust_root {
                        payload.insert("trust_root".into(), json!(root));
                    }
                    writer.reply_success(request_id, Some(Value::Object(payload)));
                }
                permission::set_cwd::SetCwdDecision::Respond(
                    permission::set_cwd::SetCwdResponse::AlreadyThere { cwd },
                ) => writer.reply_success(
                    request_id,
                    Some(json!({
                        "status": "ok",
                        "cwd": cwd,
                        "changed": false,
                        "transcript_relocated": true,
                    })),
                ),
                permission::set_cwd::SetCwdDecision::Proceed {
                    directory,
                    mark_trusted,
                } => {
                    // Record the trust BEFORE the move, so a crash in between
                    // leaves a trusted directory the user did approve rather
                    // than a session sitting in one it never confirmed.
                    if mark_trusted {
                        if let Some(cfg) = host.trust_config_path() {
                            migrations::global_config::record_trust_accept(&cfg, &display);
                        }
                    }
                    let dir = std::path::PathBuf::from(&directory);
                    let previous = session_cwd.snapshot();
                    // The new cwd becomes the SOLE trusted directory, matching
                    // what `EnterWorktree` and the worktree restore already do.
                    // Any `--add-dir` extras are dropped rather than carried
                    // across: narrowing a trust boundary on a move is the safe
                    // direction, and inheriting the old session's extras into a
                    // directory the user has just been asked to trust would
                    // grant more than the prompt described.
                    let trusted = vec![dir.clone()];
                    session_cwd.swap(dir.clone(), trusted);
                    let transcript_path = match orchestrator.retarget_transcript_for_cwd(&dir).await
                    {
                        Ok(path) => path,
                        Err(error) => {
                            // Do not acknowledge a cwd move if its transcript could
                            // not be rehomed. Restore both cwd and trusted roots so
                            // a subsequent request cannot run against a different
                            // directory while still reading the old session file.
                            session_cwd.swap(previous.0, previous.1);
                            tracing::warn!(%error, "failed to retarget transcript after set_cwd; rolled back cwd");
                            writer.reply_error(
                                request_id,
                                &format!("Could not change directory: {error}"),
                            );
                            return writer.finish();
                        }
                    };
                    if let Some(path) = transcript_path {
                        if let Err(error) = host.refresh_launch_identity(&dir, &path) {
                            let body = rollback_cd_after_launch_identity_failure(
                                orchestrator,
                                session_cwd,
                                previous,
                                &error.to_string(),
                                host,
                            )
                            .await;
                            tracing::warn!(
                                %error,
                                "rejected set_cwd because background launch identity is stale"
                            );
                            writer.reply_error(request_id, &body);
                            return writer.finish();
                        }
                    }
                    writer.reply_success(
                        request_id,
                        Some(json!({
                            "status": "ok",
                            "cwd": directory,
                            "changed": true,
                            "transcript_relocated": true,
                        })),
                    );
                }
            }
        }
        "set_permission_mode" => {
            // §2.2 #4: the net-new runtime mode-mutation surface. The gate
            // parses + validates the wire mode and applies it live; success
            // echoes `{mode}`, an invalid/disallowed mode returns an error frame.
            let mode = field("mode")
                .and_then(JsonValueView::as_str)
                .unwrap_or("default");
            match orchestrator.set_permission_mode(mode).await {
                Ok(()) => {
                    host.remember_permission_mode(mode);
                    writer.reply_success(request_id, Some(json!({"mode": mode})));
                }
                Err(e) => writer.reply_error(request_id, &e),
            }
        }
        "set_proactivity_level" => {
            if let Err(error) = orchestrator.validate_native_proactivity_level_change() {
                writer.reply_error(request_id, &error);
            } else {
                let level = native_json_value_for_error(
                    &request_projection,
                    "/level",
                    field("level"),
                    false,
                );
                if orchestrator::conversation::NativeProactivityLevel::parse_wire(&level).is_none()
                {
                    match orchestrator
                        .set_native_proactivity_level(&level, None)
                        .await
                    {
                        Ok(_) => writer
                            .reply_error(request_id, "Cannot set proactivity: unrecognized level"),
                        Err(error) => writer.reply_error(request_id, &error),
                    }
                } else {
                    match resolve_set_proactivity_offer_bypass(&request_projection) {
                        Ok(offer_bypass) => {
                            match orchestrator
                                .set_native_proactivity_level(&level, offer_bypass)
                                .await
                            {
                                Ok(response) => {
                                    host.remember_permission_mode(&response.permission_mode);
                                    writer.reply_success(
                                        request_id,
                                        Some(json!({
                                            "level": response.level.as_wire(),
                                            "permissionMode": response.permission_mode,
                                        })),
                                    );
                                }
                                Err(error) => writer.reply_error(request_id, &error),
                            }
                        }
                        Err(error) => writer.reply_error(request_id, &error),
                    }
                }
            }
        }
        "set_mcp_permission_mode_override" => {
            let server_name = field("serverName")
                .and_then(JsonValueView::as_str)
                .unwrap_or("")
                .to_string();
            let mode = match field("mode") {
                None => None,
                Some(value) if value.is_null() => None,
                Some(value) => match value.as_str() {
                    Some("default" | "auto") => value.as_str(),
                    Some(s) if permission::PermissionMode::from_chat_wire(s).is_some() => {
                        writer.reply_error(
                            request_id,
                            &format!(
                                "Permission mode override over the control channel is tighten-only ('default', 'auto', or null); rejected '{s}'"
                            ),
                        );
                        return writer.finish();
                    }
                    _ => {
                        writer.reply_error(
                            request_id,
                            "Cannot set permission mode: must be one of acceptEdits, auto, bypassPermissions, default, dontAsk",
                        );
                        return writer.finish();
                    }
                },
            };
            let known = orchestrator
                .list_mcp_servers()
                .await
                .into_iter()
                .any(|s| s.name == server_name);
            if !known {
                if let Err(e) = orchestrator
                    .set_mcp_permission_mode_override(&server_name, mode)
                    .await
                {
                    writer.reply_error(request_id, &e);
                    return writer.finish();
                }
                let warning = match mode {
                    Some(_) => format!(
                        "MCP server '{server_name}' is not yet known; override stored but will not apply until a server with that exact name connects."
                    ),
                    None => format!(
                        "MCP server '{server_name}' is not known; no override was present to clear."
                    ),
                };
                writer.reply_success(request_id, Some(json!({"warning": warning})));
                return writer.finish();
            }

            match orchestrator
                .set_mcp_permission_mode_override(&server_name, mode)
                .await
            {
                Ok(()) => writer.reply_success(request_id, None),
                Err(e) => writer.reply_error(request_id, &e),
            }
        }
        "end_session" => {
            prompt_suggestions.discard();
            // Cancel the actual owner too: idle notification turns do not use
            // the normal input turn's watch bridge.
            control_plane.shutdown("Session ended").await;
            let _ = cancel_tx.send(true);
            writer.reply_success(request_id, None);
            end_notify.notify_one();
        }
        "file_suggestions" => {
            let query = field("query").and_then(JsonValueView::as_str).unwrap_or("");
            let suggestions = file_suggestions
                .suggestions(&session_cwd.cwd(), query)
                .await
                .into_iter()
                .map(|path| json!({"path": path}))
                .collect::<Vec<_>>();
            writer.reply_success(request_id, Some(json!({"suggestions": suggestions})));
        }
        "seed_read_state" => {
            if let (Some(path), Some(mtime)) = (
                field("path").and_then(JsonValueView::as_str),
                field("mtime").and_then(JsonValueView::as_number),
            ) {
                let _ = orchestrator.seed_read_state_from_host(path, mtime).await;
            }
            writer.reply_success(request_id, None);
        }
        "mcp_authenticate" => {
            let server = request_projection
                .subprojection("/serverName")
                .unwrap_or_else(|_| "".into());
            let redirect_uri = field("redirectUri")
                .and_then(JsonValueView::as_str)
                .map(str::to_owned);
            let redirect_only =
                field("redirectUriOnly").and_then(JsonValueView::as_bool) == Some(true);
            match orchestrator
                .authenticate_sdk_mcp(&server, redirect_uri, redirect_only)
                .await
            {
                Ok(response) => writer.reply_success(request_id, Some(response)),
                Err(error) => writer.reply_sdk_auth_error(&error),
            }
        }
        "mcp_oauth_callback_url" => {
            let server = request_projection
                .subprojection("/serverName")
                .unwrap_or_else(|_| "".into());
            let callback = field("callbackUrl")
                .and_then(JsonValueView::as_str)
                .unwrap_or("");
            match orchestrator
                .submit_sdk_mcp_oauth_callback(&server, callback)
                .await
            {
                Ok(()) => writer.reply_success(request_id, None),
                Err(error) => writer.reply_sdk_auth_error(&error),
            }
        }
        "mcp_toggle" => {
            let server = request_projection
                .subprojection("/serverName")
                .unwrap_or_else(|_| projection_from_value(&Value::Null));
            let enabled = request_projection
                .subprojection("/enabled")
                .unwrap_or_else(|_| projection_from_value(&Value::Null));
            let sdk_enable = enabled.at_pointer("").and_then(|value| value.as_bool()) == Some(true)
                && orchestrator
                    .sdk_mcp_status()
                    .await
                    .ok()
                    .is_some_and(|status| {
                        (0..status.array_len("/mcpServers").unwrap_or(0)).any(|index| {
                            status.string_units(&format!("/mcpServers/{index}/name"))
                                == server.string_units("")
                                && status.string_at(&format!("/mcpServers/{index}/transport"))
                                    == Some("sdk")
                        })
                    });
            if sdk_enable {
                // Native admits SDK enable independently of the control input
                // loop so status and other server messages can progress while
                // its caller is still answering the new initialize request.
                let owner = orchestrator.clone();
                let transport = control_plane.sdk_mcp_transport();
                if let (Some(transport), Some(units)) = (&transport, server.string_units("")) {
                    transport.admit_server_name_units(&units);
                }
                let reply = control_plane.outbound_writer();
                let request_id = writer.request_id.clone();
                let errors = execution_errors.clone();
                let stopped = end_notify.clone();
                auxiliary_tasks.push(tokio::spawn(async move {
                    let retire = |names: &[String]| {
                        if let Some(transport) = &transport {
                            transport.retire_server_keys(names);
                        }
                    };
                    let delivered = match owner
                        .toggle_mcp_from_control(&server, &enabled, &retire)
                        .await
                    {
                        Ok(()) => reply.reply_success_projected(request_id, None),
                        Err(error) => reply.reply_error_projected(request_id, error),
                    };
                    if let Err(error) = delivered {
                        errors
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push(error.to_string());
                        stopped.notify_one();
                    }
                }));
                return writer.finish();
            }
            let transport = control_plane.sdk_mcp_transport();
            let retire = |names: &[String]| {
                if let Some(transport) = &transport {
                    transport.retire_server_keys(names);
                }
            };
            match orchestrator
                .toggle_mcp_from_control(&server, &enabled, &retire)
                .await
            {
                Ok(()) => writer.reply_success(request_id, None),
                Err(error) => writer.reply_error_projection(error),
            }
        }
        "mcp_reconnect" => {
            let server = request_projection
                .subprojection("/serverName")
                .unwrap_or_else(|_| projection_from_value(&Value::Null));
            match orchestrator.reconnect_mcp_from_control(&server).await {
                Ok(()) => writer.reply_success(request_id, None),
                Err(error) => writer.reply_error_projection(error),
            }
        }
        // The orchestrator-free arms (get_binary_version, message_rated),
        // the CLI-originated guard subtypes (no-reply),
        // and the byte-exact `Unsupported control request subtype` fallthrough
        // are pure — classified by `pure_control_response` so the wire shapes
        // are unit-testable without a live orchestrator.
        other => match pure_control_response(other, frame) {
            PureControlReply::Success(payload) => writer.reply_success(request_id, payload),
            PureControlReply::Error(msg) => writer.reply_error(request_id, &msg),
            // CLI-originated subtype seen inbound — no control_response (see below).
            PureControlReply::Ignore => {}
        },
    }
    writer.finish()
}

/// Reply for a pure (orchestrator-free) control arm.
#[derive(Debug, PartialEq)]
pub(super) enum PureControlReply {
    /// `control_response` success; `None` ⇒ inner `response` key omitted.
    Success(Option<serde_json::Value>),
    /// `control_response` error with this message.
    Error(String),
    /// No `control_response` at all — a CLI-originated subtype seen inbound that
    /// the binary handles as a top-of-chain guard, never in the server switch.
    Ignore,
}

/// Classify the control arms that need no async orchestrator/registry access,
/// including the byte-exact `Unsupported control request subtype` fallthrough.
///
pub(super) fn pure_control_response(
    subtype: &str,
    frame: &Utf16JsonProjection,
) -> PureControlReply {
    let field = |key: &str| {
        frame
            .get_property("request")
            .and_then(|request| request.get_property(key))
    };
    match subtype {
        // §2.2 #8: `{version, buildTime}`.
        "get_binary_version" => PureControlReply::Success(Some(json!({
            "version": crate::headless::SDK_REFERENCE_VERSION,
            "buildTime": ""
        }))),
        // §2.2 #45: telemetry-only; ack with `{}`.
        "message_rated" => PureControlReply::Success(Some(json!({}))),
        // Pure no-active-flow projection; the runtime's owning async arm above
        // submits callbacks to the session's SDK OAuth continuation.
        "mcp_oauth_callback_url" => {
            let server_name = field("serverName")
                .and_then(JsonValueView::as_str)
                .unwrap_or("");
            PureControlReply::Error(format!("No active OAuth flow for server: {server_name}"))
        }
        // CLI-ORIGINATED subtypes: `can_use_tool` / `request_user_dialog` /
        // `elicitation` are CLIENT→SERVER frames the CLI itself SENDS (their
        // `control_response` is handled by the resolver task). The binary checks
        // them as top-of-chain GUARDS routed to the StructuredIO pending-request
        // path — they NEVER enter this server switch nor reach the Unsupported
        // fallthrough. A well-behaved host never sends them inbound as a
        // control_request, so we emit NO control_response rather than erroring.
        "can_use_tool" | "request_user_dialog" | "elicitation" => PureControlReply::Ignore,
        // The binary fallthrough for every unhandled / deep [D] subtype.
        _ => PureControlReply::Error(format!("Unsupported control request subtype: {subtype}")),
    }
}

/// Live facts are sampled for every initialize, including reinitialization
/// during a turn. The product's model, agent and command inventories are
/// collected separately by the control dispatcher.
struct InitializeSnapshot {
    styles_dir: Option<std::path::PathBuf>,
    permission_mode: String,
    hooks_applied: Option<bool>,
    analytics_disabled: bool,
    sandbox_enabled: bool,
    local_mcp_calls: bool,
    busy: bool,
    background_tasks: usize,
    session_crons: usize,
    session_cron_list: Vec<Utf16JsonProjection>,
}

impl InitializeSnapshot {
    async fn collect(
        orchestrator: &orchestrator::ConversationOrchestrator,
        task_registry: &Arc<tasks::registry::TaskRegistry>,
        control_plane: &crate::headless::control_plane::StdioControlPlane,
        host: &dyn crate::headless::host::HeadlessHostServices,
        request: &Utf16JsonProjection,
        sandbox_enabled: bool,
    ) -> Self {
        let registry: Arc<dyn lingxi_core::host::task_registry::TaskRegistryHandle> =
            task_registry.clone();
        let jobs = cron::session_jobs(&registry).await.unwrap_or_default();
        let session_crons = jobs.len();
        let local = !host.is_remote_control_transport() && !host.redacts_persisted_content();
        let session_cron_list = if local {
            session_cron_projections(jobs)
        } else {
            // The cron rows include user prompts. An untrusted or redacting
            // transport can receive the count but must not receive the rows.
            Vec::new()
        };
        Self {
            styles_dir: if local {
                orchestrator
                    .reasoning_default_settings_path()
                    .await
                    .map(|path| path.with_file_name("output-styles"))
            } else {
                None
            },
            permission_mode: orchestrator
                .permission_mode()
                .unwrap_or_else(|| "default".into()),
            // The hook engine supports onFailure and enforces a PreToolUse
            // ask floor. This transport cannot register SDK callback IDs.
            hooks_applied: request
                .get_property("hooks")
                .filter(|value| !value.is_null())
                .map(|value| {
                    value
                        .object_entries()
                        .is_some_and(|entries| entries.is_empty())
                }),
            analytics_disabled: super::init_privacy(host).0,
            sandbox_enabled,
            local_mcp_calls: local,
            busy: control_plane.is_busy().await,
            background_tasks: task_registry.background_task_count().await,
            session_crons,
            session_cron_list,
        }
    }
}

/// The SDK preview caps the prefix at 1,000 UTF-16 units, backing up one
/// unit if the cut falls inside a pair. Preserve any existing lone units.
fn session_cron_prompt(prompt: Utf16JsonProjection) -> Utf16JsonProjection {
    const LIMIT: usize = 1_000;
    let Some(units) = prompt.at_pointer("").and_then(JsonValueView::code_units) else {
        return "".into();
    };
    if units.len() <= LIMIT {
        return prompt;
    }
    let splits_pair =
        (0xd800..=0xdbff).contains(&units[LIMIT - 1]) && (0xdc00..=0xdfff).contains(&units[LIMIT]);
    let end = LIMIT - usize::from(splits_pair);
    let mut preview = units[..end].to_vec();
    preview.extend(format!("… [+{} chars]", units.len() - end).encode_utf16());
    Utf16JsonProjection::root_string(String::from_utf16_lossy(&preview), preview)
        .expect("preview display derived from its units")
}

fn session_cron_projections(mut jobs: Vec<cron::SessionCronTask>) -> Vec<Utf16JsonProjection> {
    // As in CronList, recover session creation order from the scheduler's
    // ID-sorted snapshot. Break equal timestamps deterministically.
    jobs.sort_unstable_by(|a, b| {
        a.created_at
            .cmp(&b.created_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    jobs.into_iter().map(session_cron_projection).collect()
}

fn session_cron_projection(job: cron::SessionCronTask) -> Utf16JsonProjection {
    use std::time::SystemTime;
    let millis = |time: SystemTime| {
        time.duration_since(SystemTime::UNIX_EPOCH)
            .ok()
            .and_then(|elapsed| u64::try_from(elapsed.as_millis()).ok())
    };
    let next = cron::next_fire_epoch_ms_for_task(
        &job.id,
        &job.cron,
        millis(job.created_at).unwrap_or_default(),
        job.last_fired_at.and_then(millis),
        job.recurring,
        SystemTime::now(),
    );
    let mut row = projection_from_value(&json!({
        "id": job.id, "schedule": job.cron, "recurring": job.recurring
    }));
    row.set_field("prompt", session_cron_prompt(job.prompt))
        .expect("session prompt");
    if let Some(next) = next {
        row.set_field("next_fire_at", projection_from_value(&json!(next)))
            .expect("next cron alarm");
    }
    row
}

/// Claude Code 2.1.358 SDK initialize key order. Only advertise capabilities
/// the active host actually supports. A remote transport alone does not
/// provide the SDK with a remote-control enablement service.
fn initialize_response_payload_scaffold(
    agents: &[serde_json::Value],
    models: &[serde_json::Value],
    account: &serde_json::Value,
    pid: u32,
    fast_mode_state: &str,
    fast_mode_disabled_reason: Option<&str>,
    state: &InitializeSnapshot,
) -> serde_json::Value {
    let mut payload = json!({
        "commands": [],
        "agents": agents,
        "output_style": "default",
        "available_output_styles": ["default", "Proactive", "Concise", "Explanatory", "Learning"],
    });
    if let Some(path) = &state.styles_dir {
        payload["user_output_styles_dir"] = json!(path.to_string_lossy());
    }
    payload["models"] = json!(models);
    payload["account"] = account.clone();
    payload["pid"] = json!(pid);
    payload["claude_code_version"] = json!(crate::headless::SDK_REFERENCE_VERSION);
    payload["current_permission_mode"] = json!(state.permission_mode);
    if let Some(applied) = state.hooks_applied {
        payload["hooks_applied"] = json!(applied);
    }
    payload["hook_on_failure_supported"] = json!(true);
    payload["hooks_when_unanswered_kept"] = json!(0);
    payload["other_hook_ask_outranks_host"] = json!(true);
    payload["feedback_mode"] = json!({"kind":"disabled"});
    payload["analytics_disabled"] = json!(state.analytics_disabled);
    payload["sandbox_enabled"] = json!(state.sandbox_enabled);
    payload["remote_control_auto_enable"] = json!(false);
    payload["remote_control_auto_connect_default"] = json!(false);
    payload["remote_control_available"] = json!(false);
    payload["remote_control_auto_on_by_default"] = json!(false);
    payload["ide_rc_auto_enable_gate"] = json!(false);
    payload["fast_mode_state"] = json!(fast_mode_state);
    if let Some(reason) = fast_mode_disabled_reason {
        payload["fast_mode_disabled_reason"] = json!(reason);
    }
    payload["session_state"] = json!(if state.busy { "running" } else { "idle" });
    payload["capabilities"] = if state.local_mcp_calls {
        json!([
            "ui_surface_v1",
            "mcp_call_result_not_for_model_v1",
            "mcp_call_check_permissions_v1"
        ])
    } else {
        json!(["ui_surface_v1"])
    };
    payload["work_in_flight"] = json!({
        "background_tasks": state.background_tasks,
        "session_crons": state.session_crons,
        "session_cron_list": [],
        "busy": state.busy,
    });
    payload
}

/// Map the raw inner `control_response.response` permission payload onto a
/// [`permission::gate::PermissionOutcome`] for orphaned-tool recovery.
///
/// Mirrors the allow/deny shape of `StdioControlPermissionGate::map_payload`
/// but is deliberately LENIENT where the live gate is strict: an `allow`
/// WITHOUT `updatedInput` is honoured (falling back to the original tool input)
/// rather than rejected — matching claude-code's `handleOrphanedPermission`,
/// which logs a warning and uses the original input when `updatedInput` is
/// `undefined` (queryHelpers.ts:262-272), instead of `map_payload`'s strict
/// §3.3 "missing updatedInput" deny used for live responses.
pub(super) fn orphan_decision_from_payload(
    name: &str,
    projection: &Utf16JsonProjection,
) -> permission::gate::PermissionOutcome {
    use permission::gate::PermissionOutcome;
    if crate::headless::control_plane::invalid_plan_approval_payload(name, projection) {
        return PermissionOutcome::Deny {
            reason: "Invalid response to plan approval".into(),
        };
    }
    match projection.string_at("/behavior") {
        Some("allow") => {
            // Carry `updatedInput` only when it is a non-empty object (claude-code
            // applies it "when it has keys"); otherwise fall back to the original.
            let updated_input = projection
                .get_property("updatedInput")
                .filter(|value| {
                    value
                        .object_entries()
                        .is_some_and(|entries| !entries.is_empty())
                })
                .and_then(|_| projection.subprojection("/updatedInput").ok());
            let permission_updates = projection
                .array_len("/updatedPermissions")
                .into_iter()
                .flat_map(|length| 0..length)
                .filter_map(|index| {
                    projection
                        .subprojection(&format!("/updatedPermissions/{index}"))
                        .ok()
                })
                .collect();
            let decision_classification = projection
                .string_at("/decisionClassification")
                .and_then(|value| match value {
                    "user_temporary" => {
                        Some(lingxi_core::host::permission_gate::ToolDecisionClassification::UserTemporary)
                    }
                    "user_permanent" => {
                        Some(lingxi_core::host::permission_gate::ToolDecisionClassification::UserPermanent)
                    }
                    "user_reject" => {
                        Some(lingxi_core::host::permission_gate::ToolDecisionClassification::UserReject)
                    }
                    _ => None,
                });
            PermissionOutcome::Allow {
                updated_input,
                permission_updates,
                decision_classification,
            }
        }
        Some("deny") => PermissionOutcome::Deny {
            reason: projection
                .get_property("message")
                .filter(|message| message.as_str().is_some())
                .and_then(|_| projection.subprojection("/message").ok())
                .unwrap_or_else(|| Utf16JsonProjection::from("Tool permission denied")),
        },
        // Any non-allow/deny behaviour is a schema-invalid result; deny safely
        // rather than execute on a malformed recovered decision.
        _ => PermissionOutcome::Deny {
            reason: Utf16JsonProjection::from(
                "Tool permission request failed: malformed orphaned control_response",
            ),
        },
    }
}

/// Re-run a single ORPHANED tool: dequeued between turns, this looks the
/// unresolved `tool_use` up in the (resumed) session history and executes it
/// with the recovered permission decision. 1:1 with claude-code's
/// `handleOrphanedPermission` (queryHelpers.ts:224-343). Deduped per-toolUseID
/// via `handled_orphans` (twin of `handledOrphanedToolUseIds`, print.ts:2766):
/// a given id recovers once, but DISTINCT orphans each recover. An id is marked
/// handled ONLY on a real recovery (`Ok(true)`, which also covers the
/// unknown-tool case where the gate is consumed but nothing runs), so a
/// not-found orphan (`Ok(false)`) leaves a later same-id delivery able to
/// recover — matching claude-code, which adds to the Set only when
/// `findUnresolvedToolUse` succeeds.
pub(super) async fn recover_orphaned_permission(
    runtime: &Runtime,
    cmd: crate::headless::control_plane::OrphanedPermission,
    handled_orphans: &mut std::collections::HashSet<lingxi_core::types::ToolUseId>,
    cancel: tokio_util::sync::CancellationToken,
) {
    let crate::headless::control_plane::OrphanedPermission {
        tool_use_id,
        permission_decision,
    } = cmd;
    if handled_orphans.contains(&tool_use_id) {
        tracing::debug!(
            "ignoring duplicate orphaned permission for toolUseID={} (already handled)",
            tool_use_id.as_str()
        );
        return;
    }
    match runtime
        .orchestrator
        .run_orphaned_permission_for_tool(
            &tool_use_id,
            |name| orphan_decision_from_payload(name, &permission_decision),
            Some(cancel),
        )
        .await
    {
        Ok(true) => {
            handled_orphans.insert(tool_use_id.clone());
            tracing::info!(
                "recovered orphaned permission for toolUseID={}",
                tool_use_id.as_str()
            );
        }
        Ok(false) => {
            tracing::debug!(
                "orphaned permission toolUseID={} had no unresolved tool_use; skipped",
                tool_use_id.as_str()
            );
        }
        Err(e) => {
            tracing::warn!(
                "orphaned permission recovery failed for toolUseID={}: {e}",
                tool_use_id.as_str()
            );
        }
    }
}

/// Port of the 2.1.219 fast-mode reason resolver `JW()` (binary @227890982),
/// narrowed to the inputs reachable on the print/stream-json surface:
///
/// ```js
/// function JW(e){
///   if(!El())return xn()!=="firstParty"?"not_first_party":"disabled_by_env";
///   if(Ke("tengu_penguins_off",null)!==null)return"unknown";
///   if(!Hl(jkt())){…}                                    // model_not_allowed
///   let t=Hr("flagSettings")?.fastMode===!0;
///   if(_n()&&LVt()&&!t)return"sdk_opt_in_required";
///   if(mB.status==="pending"&&…)return"pending";
///   if(mB.status==="disabled"&&…)return mB.reason;       // free|preference|…
///   return null}
/// ```
///
/// * `El()` = firstParty provider && `!CLAUDE_CODE_DISABLE_FAST_MODE` (raw JS
///   truthiness — any non-empty value disables).
/// * `tengu_penguins_off` is a dynamic-config STRING read (`Ke(key,null)`);
///   with no fetcher wired the shipped binary resolves `null` there too, so
///   the port's flag-absent default falls through identically.
/// * `Hl` (org allowed-models policy) has no port surface — managed
///   `allowedModels` is unported, so `model_not_allowed` is unreachable.
/// * `_n()&&LVt()` — the SDK/non-interactive entrypoint check — is
///   constitutively TRUE here: this resolver only runs on the `-p`
///   stream-json/json paths, which ARE the Agent-SDK surface.
/// * The availability prober (`mB`) is unported; its `pending` and
///   `free|preference|extra_usage_disabled|network_error|unknown` arms are
///   unreachable, matching the fall-through `null` of an active status.
pub(super) fn resolve_fast_mode_disabled_reason(
    first_party: bool,
    sdk_fast_mode_opt_in: bool,
    host: &dyn crate::headless::host::HeadlessHostServices,
) -> Option<&'static str> {
    if !first_party {
        return Some("not_first_party");
    }
    if host
        .environment_variable(branding::DISABLE_FAST_MODE_ENV)
        .is_some_and(|v| !v.is_empty())
    {
        return Some("disabled_by_env");
    }
    if !sdk_fast_mode_opt_in {
        return Some("sdk_opt_in_required");
    }
    None
}

/// Port of `cK(model, fastModeOptIn)` (binary @227895153) — the
/// `fast_mode_state` carried by `system/init`, the `initialize`
/// control_response and every `result` frame:
///
/// ```js
/// function cK(e,t){let r=El()&&QN()&&!!t&&fE(e);
///   if(r&&z0e())return"cooldown";if(r)return"on";return"off"}
/// ```
///
/// * `QN()` is `El()&&fde(undefined)===null` i.e. `El()&&JW()===null`, so
///   `El()&&QN()` collapses to "the disabled reason resolved to null" — the
///   value this function is handed.
/// * `fE(model)` (@227892311) is the canonical registry's `fast_mode`
///   capability. The UI state, initialize response, and request path all
///   consume the same table.
/// * `z0e()` (`"cooldown"`) rides the unported availability prober `mB` — the
///   same dead arm as `JW`'s `pending` / `disabled` branches.
pub(super) fn resolve_fast_mode_state(
    model: &str,
    fast_mode_disabled_reason: Option<&str>,
    sdk_fast_mode_opt_in: bool,
) -> &'static str {
    let model_supports_fast_mode = lingxi_core::host::model_capabilities::has_capability(
        model,
        lingxi_core::host::model_capabilities::ModelCapability::FastMode,
    );
    if fast_mode_disabled_reason.is_none() && sdk_fast_mode_opt_in && model_supports_fast_mode {
        "on"
    } else {
        "off"
    }
}

/// `Hr("flagSettings")?.fastMode===!0` — the Agent-SDK fast-mode opt-in
/// carried by `--settings` (inline JSON or a settings-file path). Strictly
/// boolean `true`, like the oracle's `===!0`.
pub(super) fn flag_settings_fast_mode_opt_in(settings: Option<&str>) -> bool {
    let Some(raw) = settings else { return false };
    let trimmed = raw.trim();
    let text = if trimmed.starts_with('{') {
        trimmed.to_string()
    } else {
        match std::fs::read_to_string(trimmed) {
            Ok(t) => t,
            Err(_) => return false,
        }
    };
    serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|v| v.get("fastMode").and_then(serde_json::Value::as_bool))
        == Some(true)
}

/// Map a model's `request_model` string to its capability flags.
///
/// Returns `(supportsEffort, supportedEffortLevels, supportsAdaptiveThinking,
///           supportsFastMode, supportsAutoMode)`.
///
/// Refreshed to the 2.1.220 registry truth. The binary's initialize models
/// builder (print.ts @223434963) computes per-row: effort = `iw` (registry
/// "effort" capability), levels = `UR = [low,medium,high,xhigh,max]` filtered
/// by `BIe` ("max_effort") and `Zne` ("xhigh_effort", which additionally
/// EXCLUDES opus-4-6/sonnet-4-6 by name), adaptive = `Vit`
/// ("adaptive_thinking"), fast = `_h` (registry "fast_mode" or the
/// opus-4-7/opus-4-8 pair, gated on firstParty via `lc()`), auto = `mTe`
/// (true on firstParty for every non-legacy model). Capability sets come from
/// the baked-in catalog (binary blob @207769000..207775500). Legacy Claude
/// ids (claude-3-*, opus-4-0/4-1/4-5, sonnet-4-0/4-5, haiku-4-5) are the
/// shared exclusion list in all four predicates → all-false. Unknown /
/// non-Anthropic models keep all-false / empty defaults (multi-provider
/// divergence: the binary's `RN(Fh(e))` non-1P fallback has no lingxi seam).
pub(super) fn model_capabilities(
    request_model: &str,
) -> (bool, Vec<&'static str>, bool, bool, bool) {
    // The "default" pseudo-model: the binary computes capabilities on the
    // RESOLVED model (`r = R_()` for the Default row); lingxi's default
    // resolves to claude-sonnet-5 (2.1.197/198, M1).
    if request_model.eq_ignore_ascii_case("default") {
        return model_capabilities("claude-sonnet-5");
    }
    let capabilities =
        lingxi_core::host::model_capabilities::initialization_capabilities_for(request_model);
    (
        capabilities.supports_effort,
        capabilities.supported_effort_levels.to_vec(),
        capabilities.supports_adaptive_thinking,
        capabilities.supports_fast_mode,
        capabilities.supports_auto_mode,
    )
}

/// Restore transcript and cwd together after a host launch-identity failure.
async fn rollback_cd_after_launch_identity_failure(
    orch: &Arc<orchestrator::ConversationOrchestrator>,
    session_cwd: &Arc<tool_api::SessionCwd>,
    previous: (std::path::PathBuf, Vec<std::path::PathBuf>),
    refresh_error: &str,
    host: &dyn crate::headless::host::HeadlessHostServices,
) -> String {
    match orch.retarget_transcript_for_cwd(&previous.0).await {
        Ok(_) => {
            session_cwd.swap(previous.0, previous.1);
            format!("Could not change directory: {refresh_error}")
        }
        Err(rollback_error) => {
            host.launch_identity_rollback_failed(&format!(
                "background launch identity refresh failed and transcript rollback failed: {refresh_error}; rollback: {rollback_error}"
            ));
            tracing::error!(%refresh_error, %rollback_error, "failed to roll back /cd after background launch identity refresh failure; job disabled");
            format!(
                "Could not change directory: {refresh_error}; background session disabled because transcript rollback failed: {rollback_error}"
            )
        }
    }
}

fn spawn_ui_surface_event(
    owner: &Arc<super::PrintAuxTaskGroup>,
    orchestrator: Arc<orchestrator::ConversationOrchestrator>,
    event_name: &'static str,
    event: Option<Value>,
) {
    if event.is_some() {
        owner.push(tokio::spawn(async move {
            orchestrator
                .dispatch_sdk_ui_surface_event(event_name, event)
                .await;
        }));
    }
}

/// A response writer bound to the input frame's exact JavaScript identity.
struct RequestReplyWriter<'a> {
    writer: &'a ControlPlaneWriter,
    delivery_error: std::sync::Mutex<Option<crate::headless::stream_json_input::InputError>>,
    request_id: Utf16JsonProjection,
}

fn validate_ui_attach(
    request: &Utf16JsonProjection,
) -> Result<
    (
        String,
        orchestrator::config::ModRenderSurface,
        Option<Value>,
    ),
    &'static str,
> {
    const INVALID: &str = "ui_attach: surface must be \"desktop\", \"mobile\" or \"vscode\", client_id 1-64 of letters, digits, . _ - (the colon is the engine's), viewport (when given) positive integer columns and rows with isFullscreen (when given) a boolean, and answers (when given) a list of \"ui_copy\", \"ui_prompt_read\", \"ui_prompt_fill\", \"ui_prompt_suggest\", \"ui_read_selection\"";
    let field = |key: &str| request.get_property(key);
    let surface = match field("surface").and_then(JsonValueView::as_str) {
        Some("desktop") => orchestrator::config::ModRenderSurface::Desktop,
        Some("mobile") => orchestrator::config::ModRenderSurface::Mobile,
        Some("vscode") => orchestrator::config::ModRenderSurface::Vscode,
        _ => return Err(INVALID),
    };
    let client = field("client_id")
        .and_then(JsonValueView::as_str)
        .filter(|client| orchestrator::mod_surface_roster::valid_client_id(client))
        .ok_or(INVALID)?
        .to_owned();
    let viewport = match field("viewport") {
        None => None,
        Some(value) => {
            let Some(columns) = value
                .get_property("columns")
                .and_then(JsonValueView::as_number)
                .filter(|number| *number > 0.0 && number.fract() == 0.0)
            else {
                return Err(INVALID);
            };
            let Some(rows) = value
                .get_property("rows")
                .and_then(JsonValueView::as_number)
                .filter(|number| *number > 0.0 && number.fract() == 0.0)
            else {
                return Err(INVALID);
            };
            let mut viewport = json!({"columns": columns, "rows": rows});
            if let Some(fullscreen) = value.get_property("isFullscreen") {
                let Some(fullscreen) = fullscreen.as_bool() else {
                    return Err(INVALID);
                };
                viewport["isFullscreen"] = json!(fullscreen);
            }
            Some(viewport)
        }
    };
    if let Some(answers) = field("answers") {
        let Some(length) = answers.array_len() else {
            return Err(INVALID);
        };
        if length > 5
            || !(0..length).all(|index| {
                matches!(
                    answers.get_index(index).and_then(JsonValueView::as_str),
                    Some(
                        "ui_copy"
                            | "ui_prompt_read"
                            | "ui_prompt_fill"
                            | "ui_prompt_suggest"
                            | "ui_read_selection"
                    )
                )
            })
        {
            return Err(INVALID);
        }
    }
    Ok((client, surface, viewport))
}

impl RequestReplyWriter<'_> {
    fn record(&self, result: Result<(), crate::headless::stream_json_input::InputError>) {
        if let Err(error) = result {
            *self
                .delivery_error
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(error);
        }
    }
    fn finish(&self) -> Result<(), crate::headless::stream_json_input::InputError> {
        self.delivery_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .map_or(Ok(()), Err)
    }
    fn reply_projected_payload(&self, payload: Utf16JsonProjection) {
        self.record(
            self.writer
                .reply_success_projected(self.request_id.clone(), Some(payload)),
        );
    }
    fn reply_initialize(
        &self,
        payload: Utf16JsonProjection,
        permissions: Vec<Utf16JsonProjection>,
        dialogs: Vec<Utf16JsonProjection>,
    ) {
        let mut response = projection_from_value(&json!({"subtype":"success"}));
        response
            .set_field("request_id", self.request_id.clone())
            .expect("valid request identity");
        response
            .set_field("response", payload)
            .expect("valid initialize payload");
        response
            .set_field("pending_permission_requests", projected_array(permissions))
            .expect("valid pending permission projections");
        response
            .set_field("pending_user_dialog_requests", projected_array(dialogs))
            .expect("valid pending dialog projections");
        let mut frame = projection_from_value(&json!({"type":"control_response"}));
        frame
            .set_field("response", response)
            .expect("valid initialization response");
        self.record(self.writer.send_projected(&frame));
    }
    fn reply_success(&self, _request_id: &str, payload: Option<Value>) {
        self.record(self.writer.reply_success_projected(
            self.request_id.clone(),
            payload.as_ref().map(projection_from_value),
        ));
    }

    fn reply_context_usage(
        &self,
        result: Result<(u64, u64), lingxi_core::settings::SettingsError>,
    ) {
        match result {
            Ok((used, total)) => self.reply_success(
                "",
                Some(json!({
                    "usedTokens": used,
                    "maxTokens": total
                })),
            ),
            Err(error) => self.reply_error_projection(error.message_projection()),
        }
    }

    fn reply_error_projection(&self, message: Utf16JsonProjection) {
        self.record(
            self.writer
                .reply_error_projected(self.request_id.clone(), message),
        );
    }

    fn reply_error(&self, _request_id: &str, message: &str) {
        self.reply_error_projection(Utf16JsonProjection::from(message));
    }

    fn reply_sdk_auth_error(&self, error: &mcp::registry::SdkMcpAuthenticationError) {
        let mut response = projection_from_value(&json!({"subtype":"error","error":error.message}));
        response
            .set_field("request_id", self.request_id.clone())
            .expect("source request identity");
        if let Some(code) = error.error_code.as_ref() {
            response
                .set_field("error_code", code.as_str().into())
                .expect("SDK error code");
        }
        let mut frame = projection_from_value(&json!({"type":"control_response"}));
        frame
            .set_field("response", response)
            .expect("SDK authentication error response");
        self.record(self.writer.send_projected(&frame));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::headless::run::PrintAuxTaskGroup;

    #[test]
    fn orphaned_plan_response_rejects_invalid_metadata_before_normalization() {
        use permission::gate::PermissionOutcome;

        for raw in [
            r#"{"behavior":"allow","permissionMode":"auto","updatedInput":{}}"#,
            r#"{"behavior":"allow","mode":"acceptEdits","updatedInput":{}}"#,
            r#"{"behavior":"allow","decisionClassification":"unknown","updatedInput":{}}"#,
            r#"{"behavior":"allow","decisionClassification":null,"updatedInput":{}}"#,
            r#"{"behavior":"allow","updatedPermissions":{"type":"setMode","mode":"auto"},"updatedInput":{}}"#,
            r#"{"behavior":"allow","updatedPermissions":"invalid","updatedInput":{}}"#,
            r#"{"behavior":"allow","updatedInput":null}"#,
        ] {
            let response = Utf16JsonProjection::parse(raw).unwrap();
            assert!(matches!(
                orphan_decision_from_payload("ExitPlanMode", &response),
                PermissionOutcome::Deny { .. }
            ));
            assert!(matches!(
                orphan_decision_from_payload("Bash", &response),
                PermissionOutcome::Allow { .. }
            ));
        }
        let plain = Utf16JsonProjection::parse(
            r#"{"behavior":"allow","updatedPermissions":[],"decisionClassification":"user_temporary"}"#,
        ).unwrap();
        assert!(matches!(
            orphan_decision_from_payload("ExitPlanMode", &plain),
            PermissionOutcome::Allow { .. }
        ));
    }

    #[test]
    fn native_322_sdk_auth_error_preserves_source_id_and_error_code() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let output = ControlPlaneWriter::new(Arc::new(tx));
        let identity = Utf16JsonProjection::parse(r#""auth\ud800""#).unwrap();
        let writer = RequestReplyWriter {
            writer: &output,
            delivery_error: std::sync::Mutex::new(None),
            request_id: identity.clone(),
        };
        writer.reply_sdk_auth_error(&mcp::registry::SdkMcpAuthenticationError {
            message: "SDK auth failed: LOCAL_REDIRECT_REJECTED".into(),
            error_code: Some("mcp_redirect_uri_unusable".into()),
        });
        writer.finish().unwrap();
        let crate::headless::stream_json::OutboundMsg::Line(line) = rx.try_recv().unwrap() else {
            panic!("expected a control response");
        };
        let frame = Utf16JsonProjection::parse(&line).unwrap();
        assert_eq!(
            frame.string_units("/response/request_id"),
            identity.string_units("")
        );
        assert_eq!(frame.string_at("/response/subtype"), Some("error"));
        assert_eq!(
            frame.string_at("/response/error_code"),
            Some("mcp_redirect_uri_unusable")
        );
        assert_eq!(
            frame.string_at("/response/error"),
            Some("SDK auth failed: LOCAL_REDIRECT_REJECTED")
        );
        assert!(frame.at_pointer("/response/response").is_none());
    }

    #[test]
    fn sdk_message_delivery_requires_connected_server_and_unknown_names_are_ignored() {
        let status = Utf16JsonProjection::parse(r#"{"mcpServers":[{"name":"ready","status":"connected"},{"name":"starting","status":"pending"},{"name":"failed","status":"failed"}]}"#).unwrap();
        assert!(sdk_message_server_is_connected(&status, "ready"));
        for name in ["starting", "failed", "unknown"] {
            assert!(!sdk_message_server_is_connected(&status, name));
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn dispatch_initialize_alias_request(
        runtime: &Runtime,
        writer: &ControlPlaneWriter,
        _outbound: &Arc<crate::headless::stream_json::OutboundTx>,
        receiver: &mut tokio::sync::mpsc::UnboundedReceiver<
            crate::headless::stream_json::OutboundMsg,
        >,
        id: &str,
        request: &str,
        cancel: &tokio::sync::watch::Sender<bool>,
        lifecycle: &crate::headless::queued_commands::QueueLifecycle,
        plane: &Arc<crate::headless::control_plane::StdioControlPlane>,
        end: &Arc<tokio::sync::Notify>,
        auxiliary_tasks: &Arc<PrintAuxTaskGroup>,
    ) -> serde_json::Value {
        let frame = Utf16JsonProjection::parse(&format!(
            r#"{{"type":"control_request","request_id":"{id}","request":{request}}}"#
        ))
        .unwrap();
        let subtype = frame.string_at("/request/subtype").unwrap_or("initialize");
        dispatch_control_request(
            subtype,
            id,
            &frame,
            writer,
            cancel,
            lifecycle,
            &runtime.orchestrator,
            &runtime.task_registry,
            &runtime.session_cwd,
            plane,
            end,
            &[],
            &[],
            &[],
            &json!({}),
            runtime
                .sandbox_toggle
                .load(std::sync::atomic::Ordering::Acquire),
            "off",
            None,
            &StreamFileSuggestionIndex::default(),
            &runtime.prompt_suggestions,
            runtime.services.as_ref(),
            auxiliary_tasks,
            &runtime.execution_errors,
        )
        .await
        .unwrap();

        let Some(crate::headless::stream_json::OutboundMsg::Line(line)) = receiver.recv().await
        else {
            panic!("initialize must return one control response")
        };
        serde_json::from_str(&line).unwrap()
    }

    #[tokio::test]
    async fn native_322_malformed_sdk_envelopes_are_acknowledged() {
        let root = tempfile::tempdir().unwrap();
        let stream = Arc::new(
            crate::headless::stream_json::StreamJsonStream::new_placeholder(
                crate::headless::io::Output::new(tokio::io::sink()),
            ),
        );
        let runtime = super::super::tests::fixture_runtime(stream, root.path()).await;
        let (tx, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let outbound = Arc::new(tx);
        let writer = ControlPlaneWriter::new(outbound.clone());
        let cancel = tokio::sync::watch::channel(false).0;
        let lifecycle = crate::headless::queued_commands::QueueLifecycle::new(
            outbound.clone(),
            "sdk-outer-envelope".to_owned(),
        );
        let plane = crate::headless::control_plane::StdioControlPlane::new(outbound.clone());
        let end = Arc::new(tokio::sync::Notify::new());
        let tasks = Arc::new(PrintAuxTaskGroup::default());
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/mcp_sdk_control_2_1_322.json"
        ))
        .unwrap();
        for case in fixture["ingressCases"].as_array().unwrap() {
            let reply = dispatch_initialize_alias_request(
                &runtime,
                &writer,
                &outbound,
                &mut receiver,
                case["name"].as_str().unwrap(),
                &case["request"].to_string(),
                &cancel,
                &lifecycle,
                &plane,
                &end,
                &tasks,
            )
            .await;
            assert_eq!(
                reply["response"]["subtype"], case["responseSubtype"],
                "{}",
                case["name"]
            );
        }
    }

    #[tokio::test]
    async fn initialize_tool_aliases_refresh_the_live_policy_and_reject_invalid_maps() {
        let root = tempfile::tempdir().unwrap();
        let stream = Arc::new(
            crate::headless::stream_json::StreamJsonStream::new_placeholder(
                crate::headless::io::Output::new(tokio::io::sink()),
            ),
        );
        let runtime = super::super::tests::fixture_runtime(stream, root.path()).await;
        let (tx, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let outbound = Arc::new(tx);
        let writer = ControlPlaneWriter::new(Arc::clone(&outbound));
        let cancel = tokio::sync::watch::channel(false).0;
        let lifecycle = crate::headless::queued_commands::QueueLifecycle::new(
            Arc::clone(&outbound),
            "initialize-tool-aliases".to_owned(),
        );
        let plane = crate::headless::control_plane::StdioControlPlane::new(Arc::clone(&outbound));
        let end = Arc::new(tokio::sync::Notify::new());
        let auxiliary_tasks = Arc::new(PrintAuxTaskGroup::default());

        let initial = dispatch_initialize_alias_request(
            &runtime,
            &writer,
            &outbound,
            &mut receiver,
            "aliases-initial",
            r#"{"subtype":"initialize","toolAliases":{"friendly":"Read","surrogate-\ud800":"target-\udfff"}}"#,
            &cancel,
            &lifecycle,
            &plane,
            &end,
            &auxiliary_tasks,
        )
        .await;
        assert_eq!(initial["response"]["subtype"], "success");
        let initial_payload = &initial["response"]["response"];
        assert!(initial_payload.get("hooks_applied").is_none());
        assert_eq!(initial_payload["session_state"], "idle");
        assert_eq!(initial_payload["work_in_flight"]["busy"], false);
        assert_eq!(initial_payload["work_in_flight"]["background_tasks"], 0);
        assert_eq!(
            initial_payload["user_output_styles_dir"],
            json!(root.path().join("home/output-styles"))
        );
        let initial_aliases =
            Utf16JsonProjection::parse(r#"{"friendly":"Read","surrogate-\ud800":"target-\udfff"}"#)
                .unwrap();
        assert_eq!(
            runtime
                .orchestrator
                .native_mcp_deny_context()
                .await
                .tool_aliases,
            Some(initial_aliases)
        );

        let styles_dir = root.path().join("home/output-styles");
        std::fs::create_dir_all(&styles_dir).unwrap();
        std::fs::write(styles_dir.join("Team notes.md"), "Write brief team notes.").unwrap();
        runtime
            .orchestrator
            .set_output_style("Team notes")
            .await
            .unwrap();
        runtime
            .task_registry
            .register_background_bash(
                "binit0001".into(),
                "test".into(),
                "background".into(),
                None,
                None,
                None,
            )
            .await
            .unwrap();
        plane
            .set_active_turn(tokio_util::sync::CancellationToken::new())
            .await;
        runtime
            .sandbox_toggle
            .store(true, std::sync::atomic::Ordering::Release);
        let refreshed = dispatch_initialize_alias_request(
            &runtime,
            &writer,
            &outbound,
            &mut receiver,
            "aliases-refreshed",
            r#"{"subtype":"initialize","reinitialize":true,"hooks":{},"toolAliases":{"friendly":"Write","surrogate-\ud800":"replacement-\udfff"}}"#,
            &cancel,
            &lifecycle,
            &plane,
            &end,
            &auxiliary_tasks,
        )
        .await;
        let refreshed_payload = &refreshed["response"]["response"];
        assert_eq!(refreshed_payload["hooks_applied"], true);
        assert_eq!(refreshed_payload["session_state"], "running");
        assert_eq!(refreshed_payload["work_in_flight"]["busy"], true);
        assert_eq!(refreshed_payload["work_in_flight"]["background_tasks"], 1);
        assert_eq!(refreshed_payload["output_style"], "Team notes");
        assert!(refreshed_payload["available_output_styles"]
            .as_array()
            .unwrap()
            .contains(&json!("Team notes")));
        assert_eq!(refreshed_payload["sandbox_enabled"], true);
        plane.clear_active_turn().await;
        assert_eq!(refreshed["response"]["subtype"], "success");
        let refreshed_aliases = Utf16JsonProjection::parse(
            r#"{"friendly":"Write","surrogate-\ud800":"replacement-\udfff"}"#,
        )
        .unwrap();
        assert_eq!(
            runtime
                .orchestrator
                .native_mcp_deny_context()
                .await
                .tool_aliases,
            Some(refreshed_aliases.clone())
        );

        let omitted = dispatch_initialize_alias_request(
            &runtime,
            &writer,
            &outbound,
            &mut receiver,
            "aliases-omitted",
            r#"{"subtype":"initialize","proactivity":true}"#,
            &cancel,
            &lifecycle,
            &plane,
            &end,
            &auxiliary_tasks,
        )
        .await;
        assert_eq!(omitted["response"]["subtype"], "success");
        assert_eq!(
            runtime
                .orchestrator
                .native_mcp_deny_context()
                .await
                .tool_aliases,
            Some(refreshed_aliases.clone()),
            "an omitted field leaves the current map unchanged"
        );

        let invalid = dispatch_initialize_alias_request(
            &runtime,
            &writer,
            &outbound,
            &mut receiver,
            "aliases-invalid",
            r#"{"subtype":"initialize","toolAliases":{"friendly":false}}"#,
            &cancel,
            &lifecycle,
            &plane,
            &end,
            &auxiliary_tasks,
        )
        .await;
        assert_eq!(invalid["response"]["subtype"], "error");
        assert_eq!(
            invalid["response"]["error"],
            "toolAliases must be an object of string values"
        );
        assert_eq!(
            runtime
                .orchestrator
                .native_mcp_deny_context()
                .await
                .tool_aliases,
            Some(refreshed_aliases),
            "a rejected initialize leaves the prior map current"
        );
    }

    #[test]
    fn attach_viewport_is_canonical_and_accepts_positive_integer_numbers() {
        let request = projection_from_value(
            &serde_json::json!({"surface":"mobile","client_id":"phone","viewport":{"columns":80.0,"rows":24,"isFullscreen":false,"unrecognized":true}}),
        );
        let (_, _, viewport) = super::validate_ui_attach(&request).unwrap();
        assert_eq!(
            viewport.unwrap(),
            serde_json::json!({"columns":80.0,"rows":24.0,"isFullscreen":false})
        );
        let request = projection_from_value(
            &serde_json::json!({"surface":"mobile","client_id":"phone","viewport":{"columns":80.5,"rows":24}}),
        );
        assert!(super::validate_ui_attach(&request).is_err());
    }

    #[tokio::test]
    async fn request_reply_retains_utf16_identity_and_native_key_order() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let writer = ControlPlaneWriter::new(Arc::new(tx));
        let request_id = Utf16JsonProjection::parse(r#""\ud800""#).unwrap();
        let reply = RequestReplyWriter {
            writer: &writer,
            request_id,
            delivery_error: std::sync::Mutex::new(None),
        };
        reply.reply_error("display only", "unsupported");
        let Some(crate::headless::stream_json::OutboundMsg::Line(line)) = rx.recv().await else {
            panic!("expected reply");
        };
        assert_eq!(
            line,
            "{\"type\":\"control_response\",\"response\":{\"subtype\":\"error\",\"request_id\":\"\\ud800\",\"error\":\"unsupported\"}}\n"
        );
    }

    #[tokio::test]
    async fn initialize_reply_preserves_command_source_units_and_field_order() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let writer = ControlPlaneWriter::new(Arc::new(tx));
        let reply = RequestReplyWriter {
            writer: &writer,
            request_id: Utf16JsonProjection::parse(r#""\ud800""#).unwrap(),
            delivery_error: std::sync::Mutex::new(None),
        };
        let payload = Utf16JsonProjection::parse(
            r#"{"commands":[{"name":"raw-\ud800","description":"desc-\udfff","argumentHint":"","aliases":["alias-\ud800"]}],"pid":42}"#,
        )
        .unwrap();
        reply.reply_initialize(payload, Vec::new(), Vec::new());
        reply.finish().unwrap();
        let Some(crate::headless::stream_json::OutboundMsg::Line(line)) = rx.recv().await else {
            panic!("expected initialize reply");
        };
        assert_eq!(
            line,
            concat!(
                r#"{"type":"control_response","response":{"subtype":"success","request_id":"\ud800","response":{"commands":[{"name":"raw-\ud800","description":"desc-\udfff","argumentHint":"","aliases":["alias-\ud800"]}],"pid":42},"pending_permission_requests":[],"pending_user_dialog_requests":[]}}"#,
                "\n"
            )
        );
    }

    #[tokio::test]
    async fn context_usage_preserves_success_and_settings_error_wire_responses() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let writer = ControlPlaneWriter::new(Arc::new(tx));
        let reply = RequestReplyWriter {
            writer: &writer,
            request_id: Utf16JsonProjection::parse(r#""\ud800""#).unwrap(),
            delivery_error: std::sync::Mutex::new(None),
        };
        let error = lingxi_core::settings::SettingsError::source_failure(
            "context_usage",
            Utf16JsonProjection::parse(r#""\udfff""#).unwrap(),
            Utf16JsonProjection::parse("{}").unwrap(),
            None,
        );

        reply.reply_context_usage(Err(error));
        reply.finish().unwrap();
        let Some(crate::headless::stream_json::OutboundMsg::Line(line)) = rx.recv().await else {
            panic!("expected request error response");
        };
        assert_eq!(
            line,
            "{\"type\":\"control_response\",\"response\":{\"subtype\":\"error\",\"request_id\":\"\\ud800\",\"error\":\"\\udfff\"}}\n"
        );

        reply.reply_context_usage(Ok((5, 12)));
        reply.finish().unwrap();
        let Some(crate::headless::stream_json::OutboundMsg::Line(line)) = rx.recv().await else {
            panic!("expected context-usage success response");
        };
        assert_eq!(
            line,
            "{\"type\":\"control_response\",\"response\":{\"subtype\":\"success\",\"request_id\":\"\\ud800\",\"response\":{\"usedTokens\":5,\"maxTokens\":12}}}\n"
        );
    }

    fn apply(field: Option<serde_json::Value>) -> Option<(String, bool)> {
        let projection = field.as_ref().map(projection_from_value);
        let value = projection.as_ref().and_then(|value| value.at_pointer(""));
        match resolve_set_model_target(value) {
            SetModelTarget::Default => Some(("default".into(), true)),
            SetModelTarget::Apply(t) => Some((t, false)),
            SetModelTarget::Reject => None,
        }
    }

    #[test]
    fn set_model_absent_or_null_applies_session_default() {
        // CC `model ?? "default"`: both absent and explicit JSON null collapse
        // to the session default — never a type error.
        assert_eq!(apply(None), Some(("default".into(), true)));
        assert_eq!(
            apply(Some(serde_json::Value::Null)),
            Some(("default".into(), true))
        );
    }

    #[test]
    fn set_model_default_is_case_insensitive_and_trimmed() {
        // CC `or.trim().toLowerCase() === "default"`.
        for s in [
            "default",
            "DEFAULT",
            "Default",
            "  default  ",
            "\tdefault\n",
        ] {
            assert_eq!(
                apply(Some(serde_json::Value::String(s.into()))),
                Some(("default".into(), true)),
                "{s:?} must resolve to the session default"
            );
        }
    }

    #[test]
    fn set_model_named_model_passes_raw_string() {
        // CC `vr = Jr ? SE() : or` — the raw requested string, untrimmed.
        assert_eq!(
            apply(Some(serde_json::json!("claude-opus-4"))),
            Some(("claude-opus-4".into(), false))
        );
    }

    #[test]
    fn set_model_non_string_non_null_is_rejected() {
        // CC `if(fr!=null && typeof fr!=="string")` → reject.
        assert!(apply(Some(serde_json::json!(42))).is_none());
        assert!(apply(Some(serde_json::json!(true))).is_none());
        assert!(apply(Some(serde_json::json!({"a": 1}))).is_none());
        assert!(apply(Some(serde_json::json!(["x"]))).is_none());
    }

    #[test]
    fn set_proactivity_offer_bypass_preserves_absent_null_and_false() {
        let absent = projection_from_value(&json!({}));
        assert_eq!(resolve_set_proactivity_offer_bypass(&absent), Ok(None));

        let disabled = projection_from_value(&json!({"offer_bypass": false}));
        assert_eq!(
            resolve_set_proactivity_offer_bypass(&disabled),
            Ok(Some(false))
        );

        let explicit_null = projection_from_value(&json!({"offer_bypass": null}));
        assert_eq!(
            resolve_set_proactivity_offer_bypass(&explicit_null).unwrap_err(),
            "Cannot set proactivity: offer_bypass must be a boolean when present (got null)"
        );
        let string_false = projection_from_value(&json!({"offer_bypass": "false"}));
        assert!(resolve_set_proactivity_offer_bypass(&string_false).is_err());
    }

    #[test]
    fn set_proactivity_level_error_value_keeps_absence_and_raw_string() {
        let absent = projection_from_value(&json!({}));
        assert_eq!(
            native_json_value_for_error(&absent, "/level", None, false),
            "undefined"
        );
        let null = projection_from_value(&json!({"level": null}));
        assert_eq!(
            native_json_value_for_error(&null, "/level", null.get_property("level"), false,),
            "null"
        );
        let string = projection_from_value(&json!({"level": "unknown"}));
        assert_eq!(
            native_json_value_for_error(&string, "/level", string.get_property("level"), false,),
            "unknown"
        );
    }

    fn req(subtype: &str, body: serde_json::Value) -> Utf16JsonProjection {
        let mut request = body;
        request["subtype"] = json!(subtype);
        projection_from_value(&json!({
            "type": "control_request",
            "request_id": "r1",
            "request": request
        }))
    }

    #[test]
    fn pure_unknown_subtype_falls_through_byte_exact() {
        let frame = req("totally_made_up", json!({}));
        assert_eq!(
            pure_control_response("totally_made_up", &frame),
            PureControlReply::Error(
                "Unsupported control request subtype: totally_made_up".to_string()
            )
        );
    }

    #[test]
    fn pure_cli_originated_subtypes_are_ignored_not_unsupported() {
        // #5: an inbound control_request for a CLI-originated subtype is a guard
        // case — no control_response, NOT an Unsupported error.
        for st in ["can_use_tool", "request_user_dialog", "elicitation"] {
            let frame = req(st, json!({}));
            assert_eq!(
                pure_control_response(st, &frame),
                PureControlReply::Ignore,
                "{st} must be ignored (top-of-chain guard), not Unsupported"
            );
        }
    }

    #[test]
    fn pure_mcp_oauth_callback_url_no_active_flow() {
        // ORACLE 2.1.201 `-p`: no in-flight OAuth flow ⇒ byte-exact error.
        let frame = req(
            "mcp_oauth_callback_url",
            json!({ "serverName": "s1", "callbackUrl": "http://x?code=1" }),
        );
        assert_eq!(
            pure_control_response("mcp_oauth_callback_url", &frame),
            PureControlReply::Error("No active OAuth flow for server: s1".to_string())
        );
    }

    fn initialize_fixture() -> InitializeSnapshot {
        InitializeSnapshot {
            styles_dir: Some("/fixture/output-styles".into()),
            permission_mode: "dontAsk".into(),
            hooks_applied: Some(true),
            analytics_disabled: true,
            sandbox_enabled: false,
            local_mcp_calls: true,
            busy: false,
            background_tasks: 0,
            session_crons: 0,
            session_cron_list: Vec::new(),
        }
    }

    #[test]
    fn initialize_358_matches_wire_order_with_product_inventories() {
        let payload = initialize_response_payload_scaffold(
            &[json!({"name":"custom"})],
            &[json!({"value":"selected-model"})],
            &json!({"apiProvider":"selected-provider"}),
            4242,
            "off",
            Some("sdk_opt_in_required"),
            &initialize_fixture(),
        );
        assert_eq!(
            projection_from_value(&payload).to_json_string().unwrap(),
            concat!(
                r#"{"commands":[],"agents":[{"name":"custom"}],"output_style":"default","#,
                r#""available_output_styles":["default","Proactive","Concise","Explanatory","Learning"],"#,
                r#""user_output_styles_dir":"/fixture/output-styles","models":[{"value":"selected-model"}],"#,
                r#""account":{"apiProvider":"selected-provider"},"pid":4242,"claude_code_version":"2.1.358","#,
                r#""current_permission_mode":"dontAsk","hooks_applied":true,"hook_on_failure_supported":true,"#,
                r#""hooks_when_unanswered_kept":0,"other_hook_ask_outranks_host":true,"feedback_mode":{"kind":"disabled"},"#,
                r#""analytics_disabled":true,"sandbox_enabled":false,"remote_control_auto_enable":false,"#,
                r#""remote_control_auto_connect_default":false,"remote_control_available":false,"#,
                r#""remote_control_auto_on_by_default":false,"ide_rc_auto_enable_gate":false,"fast_mode_state":"off","#,
                r#""fast_mode_disabled_reason":"sdk_opt_in_required","session_state":"idle","#,
                r#""capabilities":["ui_surface_v1","mcp_call_result_not_for_model_v1","mcp_call_check_permissions_v1"],"#,
                r#""work_in_flight":{"background_tasks":0,"session_crons":0,"session_cron_list":[],"busy":false}}"#
            )
        );
    }

    #[test]
    fn pure_get_binary_version_shape() {
        let frame = req("get_binary_version", json!({}));
        let PureControlReply::Success(Some(payload)) =
            pure_control_response("get_binary_version", &frame)
        else {
            panic!("expected success payload");
        };
        assert_eq!(payload["version"], "2.1.358");
        assert!(payload.get("buildTime").is_some());
    }

    #[test]
    fn initialize_358_omits_unavailable_fields_and_reports_live_work() {
        let state = InitializeSnapshot {
            styles_dir: None,
            hooks_applied: None,
            sandbox_enabled: true,
            analytics_disabled: false,
            local_mcp_calls: false,
            busy: true,
            background_tasks: 2,
            session_crons: 1,
            ..initialize_fixture()
        };
        let payload =
            initialize_response_payload_scaffold(&[], &[], &json!({}), 42, "off", None, &state);
        for optional in [
            "hooks_applied",
            "user_output_styles_dir",
            "fast_mode_disabled_reason",
        ] {
            assert!(payload.get(optional).is_none(), "{optional}");
        }
        assert_eq!(payload["sandbox_enabled"], true);
        assert_eq!(payload["analytics_disabled"], false);
        assert_eq!(payload["session_state"], "running");
        assert_eq!(payload["capabilities"], json!(["ui_surface_v1"]));
        assert_eq!(
            payload["work_in_flight"],
            json!({
                "background_tasks":2,"session_crons":1,"session_cron_list":[],"busy":true
            })
        );
    }

    #[test]
    fn initialize_358_cron_prompt_respects_utf16_preview_boundary() {
        let prefix = "x".repeat(999);
        let preview = session_cron_prompt(format!("{prefix}😀abc").into());
        assert_eq!(
            preview.string_at("").unwrap(),
            format!("{prefix}… [+5 chars]")
        );
        let exact = format!("{prefix}y");
        assert_eq!(
            session_cron_prompt(exact.clone().into())
                .string_at("")
                .unwrap(),
            exact
        );
    }

    #[test]
    fn initialize_session_crons_follow_creation_order_then_id() {
        let job = |id: &str, seconds| cron::SessionCronTask {
            id: id.into(),
            cron: "0 0 * * *".into(),
            prompt: "test".into(),
            recurring: true,
            created_at: std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(seconds),
            last_fired_at: None,
            owner: None,
        };
        let rows = session_cron_projections(vec![
            job("a0000001", 1_800_000_002),
            job("c0000001", 1_800_000_001),
            job("b0000001", 1_800_000_001),
        ]);
        assert_eq!(
            rows.iter()
                .map(|row| row.string_at("/id").unwrap())
                .collect::<Vec<_>>(),
            ["b0000001", "c0000001", "a0000001"]
        );
    }

    #[test]
    fn initialize_session_cron_preserves_prompt_and_reports_scheduler_alarm() {
        let created_at =
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        let row = session_cron_projection(cron::SessionCronTask {
            id: "a1b2c3d4".into(),
            cron: "0 0 * * *".into(),
            prompt: Utf16JsonProjection::parse(r#""unit-\ud800""#).unwrap(),
            recurring: true,
            created_at,
            last_fired_at: None,
            owner: None,
        });
        let next = cron::next_fire_epoch_ms_for_task(
            "a1b2c3d4",
            "0 0 * * *",
            1_800_000_000_000,
            None,
            true,
            created_at,
        )
        .unwrap();
        assert_eq!(
            row.to_json_string().unwrap(),
            format!(
                r#"{{"id":"a1b2c3d4","schedule":"0 0 * * *","recurring":true,"prompt":"unit-\ud800","next_fire_at":{next}}}"#
            )
        );
    }

    #[test]
    fn flag_settings_fast_mode_opt_in_parses_inline_and_file() {
        assert!(flag_settings_fast_mode_opt_in(Some(
            r#"{"fastMode": true}"#
        )));
        assert!(!flag_settings_fast_mode_opt_in(Some(
            r#"{"fastMode": "true"}"#
        )));
        assert!(!flag_settings_fast_mode_opt_in(Some(r#"{}"#)));
        assert!(!flag_settings_fast_mode_opt_in(None));

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("settings.json");
        std::fs::write(&file, r#"{"fastMode": true}"#).unwrap();
        assert!(flag_settings_fast_mode_opt_in(file.to_str()));
        assert!(!flag_settings_fast_mode_opt_in(Some(
            "/nonexistent/lingxi-settings.json"
        )));
    }
}

fn projected_array(values: Vec<Utf16JsonProjection>) -> Utf16JsonProjection {
    Utf16JsonProjection::array(values).expect("valid request snapshot projections")
}

fn parse_interrupt_turn_aim(value: Option<JsonValueView<'_>>) -> Option<Vec<String>> {
    let length = value?.array_len()?;
    if !(1..=8).contains(&length) {
        return None;
    }
    (0..length)
        .map(|index| {
            let uuid = value?.get_index(index)?.as_str()?;
            uuid::Uuid::parse_str(uuid).ok()?;
            Some(uuid.to_owned())
        })
        .collect()
}

fn projection_from_value(value: &Value) -> Utf16JsonProjection {
    Utf16JsonProjection::from_serde_value(value).expect("generated JSON value is valid")
}
