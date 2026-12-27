//! Native Agent SDK publication. Slots belong to a single stream. Registry
//! identifiers and source rows stay unchanged outside this projection.
use super::{project_json_value, Utf16JsonProjection as Json};
use serde_json::json;
use std::collections::VecDeque;

#[derive(Default)]
pub(super) struct AgentEvents {
    // Keep admission order for the background task snapshots.
    tasks: Vec<LiveTask>,
    pub(super) role_errors: std::collections::HashSet<String>,
    notifications: VecDeque<String>,
    pub(super) peer_origin: Option<Json>,
    pub(super) origin: Option<String>,
}

struct LiveTask {
    key: String,
    agent: String,
    run: String,
    start: Json,
    background: bool,
    assignment: Option<String>,
    reports: Vec<String>,
}

fn now() -> String {
    format!("{:.3}", jiff::Timestamp::now())
}

fn run_id(millis: u64) -> String {
    let mut time = millis;
    let mut prefix = [b'0'; 9];
    for digit in prefix.iter_mut().rev() {
        *digit = b"0123456789abcdefghijklmnopqrstuvwxyz"[(time % 36) as usize];
        time /= 36;
    }
    format!(
        "{}-{:08x}",
        std::str::from_utf8(&prefix).expect("base36"),
        uuid::Uuid::new_v4().as_fields().0
    )
}

fn field(row: &Json, name: &str) -> Option<Json> {
    row.subprojection(&format!("/{name}")).ok()
}

fn select(row: &Json, output: &mut Json, keys: &[&str]) {
    for key in keys {
        if let Some(value) = field(row, key) {
            output.set_field(key, value).expect("SDK object");
        }
    }
}

fn finish(mut frame: Json, session: &str) -> Json {
    frame
        .set_field("uuid", uuid::Uuid::new_v4().to_string().into())
        .expect("SDK uuid");
    frame
        .set_field("session_id", session.into())
        .expect("SDK session");
    frame
        .set_field("written_at", now().into())
        .expect("SDK time");
    frame
}

/// A verified, permission-admitted socket delivery. Only an explicit SDK
/// inbox can start a turn without an external stdin command.
pub(crate) struct PeerWake {
    pub(crate) id: lingxi_core::types::MessageId,
    pub(crate) prompt: Json,
    pub(super) origin: Json,
}

/// A dedicated idle turn already owns the message. Keep the permission
/// guidance, omitting the legacy instruction for work already in progress.
fn idle_peer_prompt(envelope: &Json) -> Json {
    let wrapped = lingxi_core::host::live_sessions::wrap_peer_model_message(envelope, false);
    let mut units = wrapped.string_units("").expect("wrapped peer message");
    let legacy = " After completing your current task, decide whether/how to respond (reply via SendMessage to the `from=` address).";
    if units.ends_with(&legacy.encode_utf16().collect::<Vec<_>>()) {
        units.truncate(units.len() - legacy.len());
    }
    Json::root_string(String::from_utf16_lossy(&units), units).expect("idle peer prompt")
}

impl PeerWake {
    pub(crate) fn take(session: &str) -> Option<Self> {
        use lingxi_core::host::{live_sessions, uds_inbox};
        let peer = uds_inbox::take_verified_peer_wake(session)?;
        let address = peer.from_addr?;
        let body = live_sessions::extract_cross_session_inner_source(&peer.content);
        let envelope = live_sessions::wrap_cross_session_message_with_mode_source(
            &address,
            "",
            Some(&peer.from),
            peer.from_mode.as_deref(),
            &body,
        );
        let prompt = idle_peer_prompt(&envelope);
        let mut origin = project_json_value(&json!({
            "kind":"peer", "from":address, "verifiedPeerPid":peer.verified_peer_pid,
            "msg_id":peer.msg_id, "name":peer.from, "fromMode":peer.from_mode,
            "body":null, "verifiedLocal":true
        }));
        origin.set_field("body", body).expect("peer origin");
        Some(Self {
            id: lingxi_core::types::MessageId::new(),
            prompt,
            origin,
        })
    }

    pub(super) fn command(&self, session: &str, state: &str) -> Json {
        finish(
            project_json_value(&json!({
                "type":"command_lifecycle", "command_uuid": self.id.as_uuid().to_string(),
                "state":state
            })),
            session,
        )
    }

    pub(super) fn replay(&self, session: &str) -> Json {
        let mut frame = project_json_value(&json!({
            "type":"user", "message":{"role":"user","content":null},
            "session_id":session, "parent_tool_use_id":null,
            "uuid":self.id.as_uuid().to_string(), "timestamp":now(),
            "isReplay":true, "isSynthetic":true
        }));
        frame
            .replace_pointer_projection("/message/content", self.prompt.clone())
            .expect("peer content");
        frame
            .set_field("origin", self.origin.clone())
            .expect("peer origin");
        frame
    }
}

impl LiveTask {
    fn header(&self, subtype: &str) -> Json {
        project_json_value(
            &json!({"type":"system","subtype":subtype,"task_id":self.agent,"run_id":self.run}),
        )
    }

    fn child_frame(&self, event: &Json, message: Json, session: &str) -> Json {
        let mut frame = project_json_value(&json!({
            "type":event.string_at("/role"),
            "message":null,
            "parent_tool_use_id":self.start.string_at("/tool_use_id"),
            "agent_id":self.agent,
            "session_id":session,
            "uuid":event.string_at("/uuid"),
            "timestamp":now(),
            "subagent_type":self.start.string_at("/subagent_type")
        }));
        frame.set_field("message", message).expect("child content");
        if let Some(desc) = field(&self.start, "description") {
            frame
                .set_field("task_description", desc)
                .expect("child description");
        }
        frame
    }
}

impl AgentEvents {
    fn background_tasks(&self, session: &str) -> Json {
        let tasks = self
            .tasks
            .iter()
            .filter(|task| task.background)
            .map(|task| {
                let mut item = project_json_value(&json!({"task_id":task.agent,"run_id":task.run}));
                select(
                    &task.start,
                    &mut item,
                    &["task_type", "subagent_type", "description", "start_time"],
                );
                item
            })
            .collect();
        let mut frame =
            project_json_value(&json!({"type":"system","subtype":"background_tasks_changed"}));
        frame
            .set_field("tasks", Json::array(tasks).expect("task list"))
            .expect("task snapshot");
        finish(frame, session)
    }

    pub(super) fn begin_query(&mut self, notification: bool) {
        self.peer_origin = None;
        self.origin = if notification {
            self.notifications.pop_front()
        } else {
            None
        };
    }

    /// None delegates non-Agent activity to the ordinary event publisher.
    pub(super) fn project(&mut self, event: &Json, session: &str) -> Option<Vec<Json>> {
        if event.string_at("/type") == Some("agent_sdk_row") {
            let mut frames = Vec::new();
            if let Some(task) = self
                .tasks
                .iter_mut()
                .find(|task| Some(task.agent.as_str()) == event.string_at("/agent_id"))
            {
                match event.string_at("/role") {
                    Some("user")
                        if !task.background
                            && task.start.string_at("/subagent_type") != Some("fork") =>
                    {
                        // A visible SubagentStart hook can announce this row
                        // before the transcript relay. Suppress only the same
                        // assignment on the same live task.
                        if event.string_at("/uuid") == task.assignment.as_deref() {
                            return Some(frames);
                        }
                        if let Some(prompt) = field(&task.start, "prompt") {
                            task.assignment = event.string_at("/uuid").map(str::to_owned);
                            let mut message = project_json_value(
                                &json!({"role":"user","content":[{"type":"text","text":""}]}),
                            );
                            message
                                .replace_pointer_projection("/content/0/text", prompt)
                                .expect("assignment text");
                            frames.push(task.child_frame(event, message, session));
                        }
                    }
                    Some("assistant") => {
                        if let Some(id) = event.string_at("/uuid") {
                            task.reports.push(id.to_owned());
                        }
                        if task.background {
                            if let Some(mut message) = field(event, "message") {
                                if !message.contains_property("context_management") {
                                    message
                                        .set_field(
                                            "context_management",
                                            project_json_value(&serde_json::Value::Null),
                                        )
                                        .expect("accepted assistant envelope");
                                }
                                frames.push(task.child_frame(event, message, session));
                            }
                        }
                    }
                    _ => {}
                }
            }
            return Some(frames);
        }
        let key = event.string_at("/task_id")?;
        let subtype = event.string_at("/subtype")?;
        if subtype == "task_started" && event.string_at("/task_type") == Some("local_agent") {
            let agent = event.string_at("/agent_id")?.to_owned();
            let background = event
                .get_property("is_backgrounded")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let task = LiveTask {
                key: key.into(),
                agent,
                start: event.clone(),
                background,
                run: run_id(event.number_at("/start_time")? as u64),
                assignment: None,
                reports: Vec::new(),
            };
            let mut frame = task.header(subtype);
            select(
                event,
                &mut frame,
                &[
                    "tool_use_id",
                    "description",
                    "subagent_type",
                    "is_backgrounded",
                    "spawn_depth",
                    "task_type",
                    "prompt",
                ],
            );
            self.tasks.push(task);
            let mut frames = Vec::new();
            if background {
                frames.push(self.background_tasks(session));
            }
            frames.push(finish(frame, session));
            return Some(frames);
        }
        let index = self.tasks.iter().position(|task| task.key == key)?;
        let task = &mut self.tasks[index];
        let mut frame = task.header(subtype);
        match subtype {
            "task_updated" => {
                select(event, &mut frame, &["patch"]);
                let killed = event.string_at("/patch/status") == Some("killed");
                let change = event
                    .at_pointer("/patch/is_backgrounded")
                    .and_then(|v| v.as_bool());
                let mut publish = false;
                if let Some(background) = change {
                    publish = background != task.background;
                    task.background = background;
                }
                let mut frames = vec![finish(frame, session)];
                if killed {
                    publish |= self.tasks.remove(index).background;
                }
                if publish {
                    frames.push(self.background_tasks(session));
                }
                Some(frames)
            }
            "task_notification" => {
                select(
                    event,
                    &mut frame,
                    &[
                        "tool_use_id",
                        "status",
                        "output_file",
                        "summary",
                        "summary_is_report",
                    ],
                );
                if !task.reports.is_empty() {
                    frame
                        .set_field(
                            "report_message_uuids",
                            project_json_value(&json!(task.reports)),
                        )
                        .expect("report identifiers");
                }
                select(event, &mut frame, &["usage"]);
                let mut frames = vec![finish(frame, session)];
                let task = self.tasks.remove(index);
                if task.background {
                    self.notifications.push_back(task.run);
                    frames.push(self.background_tasks(session));
                }
                Some(frames)
            }
            _ => None,
        }
    }
}

/// Legacy display fields live on the accepted SDK assistant row only. The
/// original tool input remains authoritative for validation, routing, hooks
/// and model history, including malformed requests.
pub(super) fn send_message_input(input: &Json) -> Json {
    let Some(to) = input.string_at("/to") else {
        return input.clone();
    };
    let recipient_kind = if to == "main" {
        "main"
    } else if to.len() == 17
        && to.starts_with('a')
        && to.as_bytes()[1..].iter().all(u8::is_ascii_hexdigit)
    {
        "agent"
    } else {
        "name"
    };
    let message = field(input, "message");
    let (kind, content) = match message.as_ref() {
        None => ("message", Some(Json::from(""))),
        Some(_)
            if input
                .get_property("message")
                .is_some_and(|value| value.is_null()) =>
        {
            ("message", Some(Json::from("")))
        }
        Some(value) if value.string_at("").is_some() => (
            "message",
            Some(tool_ui::SendMessageTool::string_preview(value)),
        ),
        Some(value) => {
            let Some(kind) = value.string_at("/type") else {
                return input.clone();
            };
            let key = if kind == "plan_approval_response" {
                "feedback"
            } else {
                "reason"
            };
            (kind, field(value, key))
        }
    };
    let mut out = input.clone();
    for key in [
        "type",
        "recipient",
        "recipient_kind",
        "request_id",
        "approve",
        "content",
    ] {
        if out.contains_property(key) {
            out.remove_field(key).expect("display field");
        }
    }
    out.set_field("type", kind.into()).expect("display kind");
    out.set_field("recipient", field(input, "to").expect("recipient"))
        .expect("display recipient");
    out.set_field("recipient_kind", recipient_kind.into())
        .expect("recipient kind");
    if let Some(value) = message.as_ref() {
        select(value, &mut out, &["request_id", "approve"]);
    }
    if let Some(text) = content {
        out.set_field("content", text).expect("message content");
    }
    out
}

/// The SDK carries raw issues on the result side channel, while the message
/// retains the human-readable validation text and original UTF-16 units.
pub(super) fn project_error(
    frame: &mut Json,
    id: &str,
    model: &Json,
    data: &Json,
    accepted: Option<&Json>,
) {
    let mut block = project_json_value(
        &json!({"type":"tool_result","content":null,"is_error":true,"tool_use_id":id}),
    );
    block
        .set_field("content", model.clone())
        .expect("error text");
    frame
        .replace_pointer_projection("/message/content/0", block)
        .expect("error result");
    let detail = accepted.cloned().unwrap_or_else(|| {
        let mut units: Vec<_> = "Error: ".encode_utf16().collect();
        units.extend(data.string_units("/error").unwrap_or_default());
        Json::root_string(String::from_utf16_lossy(&units), units).expect("error text")
    });
    let raw = detail.string_at("").unwrap_or_default();
    let meta = if let Some(issues) = raw.strip_prefix("InputValidationError: ") {
        let issues = Json::parse(issues).ok();
        match issues.as_ref().and_then(|list| list.string_at("/0/code")) {
            Some("custom") | None => None,
            Some("invalid_type") => {
                Some(json!([{"id":id,"remedy":{"kind":"advice_to_claude"},"input_invalid":true}]))
            }
            _ => Some(json!([{"id":id,"input_invalid":true}])),
        }
    } else if raw.starts_with("Error: No such tool available: ") {
        Some(json!([{"id":id,"call_ended":"target_unavailable"}]))
    } else {
        None
    };
    if let Some(value) = meta {
        frame
            .set_field("tool_result_meta", project_json_value(&value))
            .expect("error meta");
    }
    frame
        .set_field("tool_use_result", detail)
        .expect("raw error");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn start(events: &mut AgentEvents, key: &str, id: &str, background: bool) -> Vec<Json> {
        events.project(&project_json_value(&json!({
            "type":"system", "subtype":"task_started", "task_type":"local_agent",
            "task_id":key, "agent_id":id, "tool_use_id":format!("tool-{key}"),
            "is_backgrounded":background, "start_time":12345, "spawn_depth":1,
            "subagent_type":"general-purpose", "prompt":"assignment", "description":"describe"
        })), "session").unwrap()
    }

    #[test]
    fn subagent_start_and_durable_assignment_share_one_child_frame() {
        let mut events = AgentEvents::default();
        start(&mut events, "first", "a", false);
        start(&mut events, "second", "b", false);
        for agent in ["a", "b"] {
            let row = project_json_value(&json!({
                "type":"agent_sdk_row", "agent_id":agent, "role":"user", "uuid":"assignment"
            }));
            let frames = events.project(&row, "session").unwrap();
            assert_eq!(frames.len(), 1);
            assert_eq!(frames[0].string_at("/agent_id"), Some(agent));
            assert!(events.project(&row, "session").unwrap().is_empty());
        }
    }

    #[test]
    fn native_358_remote_fallback_matches_task_and_child_frame_bytes() {
        let children = Json::parse(include_str!(
            "../../../../../scripts/tests/fixtures/agent_sdk_358/children.json"
        ))
        .unwrap();
        for (background, capture) in [
            (
                false,
                include_str!(
                    "../../../../../scripts/tests/fixtures/agent_sdk_358/remote-foreground.jsonl"
                ),
            ),
            (
                true,
                include_str!(
                    "../../../../../scripts/tests/fixtures/agent_sdk_358/remote-background.jsonl"
                ),
            ),
        ] {
            let mode = if background {
                "background"
            } else {
                "foreground"
            };
            let child = children.subprojection(&format!("/{mode}")).unwrap();
            let session = child.string_at("/0/sessionId").unwrap();
            let id = child.string_at("/0/agentId").unwrap();
            let frames: Vec<_> = capture
                .lines()
                .map(|line| Json::parse(line).unwrap())
                .collect();
            let event = |name: &str| {
                frames
                    .iter()
                    .find(|r| r.string_at("/subtype") == Some(name))
                    .unwrap()
            };
            let receipt = event("task_notification");
            let start_time = if background {
                event("background_tasks_changed")
                    .number_at("/tasks/0/start_time")
                    .unwrap()
            } else {
                0.0
            };
            let mut events = AgentEvents::default();
            let mut actual = events
                .project(
                    &project_json_value(&json!({
                        "type":"system","subtype":"task_started","task_type":"local_agent",
                        "task_id":"internal","agent_id":id,"tool_use_id":"tool_headless_1",
                        "is_backgrounded":background,"start_time":start_time,"spawn_depth":1,
                        "description":"Summarize fixture data","subagent_type":"general-purpose",
                        "prompt":"AGENT_CHILD: return a short report."
                    })),
                    session,
                )
                .unwrap();
            let run = actual
                .last()
                .unwrap()
                .string_at("/run_id")
                .unwrap()
                .to_owned();
            let report = "CHILD Ω 😀 e\u{301}\r\nSecond line.";
            for (i, role) in ["user", "assistant"].into_iter().enumerate() {
                actual.extend(events.project(&project_json_value(&json!({
                    "type":"agent_sdk_row","agent_id":id,"role":role,
                    "uuid":child.string_at(&format!("/{i}/uuid")),
                    "message":{"id":"msg_headless_2","type":"message","role":role,
                        "model":"claude-sonnet-5-5","content":[{"type":"text","text":report}],
                        "stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":11,"output_tokens":0}}
                })),session).unwrap());
            }
            actual.extend(events.project(&project_json_value(&json!({
                "type":"system","subtype":"task_updated","task_id":"internal",
                "patch":{"status":"completed","end_time":event("task_updated").number_at("/patch/end_time")}
            })),session).unwrap());
            let mut notice = project_json_value(&json!({
                "type":"system","subtype":"task_notification","task_id":"internal",
                "tool_use_id":"tool_headless_1","status":"completed","summary":report,
                "output_file":receipt.string_at("/output_file"),
                "usage":{"total_tokens":18,"tool_uses":0,"duration_ms":receipt.number_at("/usage/duration_ms")}
            }));
            if background {
                notice
                    .set_field("summary_is_report", project_json_value(&json!(true)))
                    .unwrap();
            }
            actual.extend(events.project(&notice, session).unwrap());
            let expected: Vec<_> = frames
                .iter()
                .zip(capture.split_inclusive('\n'))
                .filter(|(r, _)| {
                    r.string_at("/parent_tool_use_id").is_some()
                        || matches!(
                            r.string_at("/subtype"),
                            Some(
                                "task_started"
                                    | "task_updated"
                                    | "task_notification"
                                    | "background_tasks_changed"
                            )
                        )
                })
                .collect();
            assert_eq!(expected.len(), actual.len());
            for (mut frame, (reference, raw)) in actual.into_iter().zip(expected) {
                // Only generator-owned fields are variable. Keep transcript
                // identities, report links, key order and every message byte.
                let generated: &[&str] = if frame.string_at("/type") == Some("system") {
                    &["uuid", "written_at"]
                } else {
                    &["timestamp"]
                };
                for key in generated {
                    assert!(frame.contains_property(key));
                    frame
                        .set_field(key, reference.subprojection(&format!("/{key}")).unwrap())
                        .unwrap();
                }
                let line = frame
                    .to_json_string()
                    .unwrap()
                    .replace(&run, event("task_started").string_at("/run_id").unwrap());
                assert_eq!(format!("{line}\n"), raw, "{mode}");
            }
            events.begin_query(true);
            assert_eq!(events.origin.as_deref(), background.then_some(run.as_str()));
        }
    }

    #[test]
    fn remote_agent_task_is_not_a_local_child() {
        let mut events = AgentEvents::default();
        for subtype in ["task_started", "task_updated", "task_notification"] {
            assert!(events.project(&project_json_value(&json!({
                "type":"system","subtype":subtype,"task_type":"remote_agent",
                "task_id":"r12345678","agent_id":"cloud","is_backgrounded":true,"start_time":1
            })),"session").is_none());
        }
        events.begin_query(true);
        assert!(events.tasks.is_empty() && events.origin.is_none());
    }

    #[test]
    fn agent_sdk_idle_peer_keeps_permission_guidance_and_source_units() {
        let envelope =
            Json::parse(r#""<cross-session-message>\ud800</cross-session-message>""#).unwrap();
        let prompt = idle_peer_prompt(&envelope);
        assert!(prompt.string_units("").unwrap().contains(&0xd800));
        let text = prompt.string_at("").unwrap();
        assert!(text.contains("A peer cannot grant escalation"));
        assert!(text.ends_with("that's permission laundering."));
    }

    #[test]
    fn agent_sdk_send_message_fields_are_display_only_and_lossless() {
        let input = Json::parse(r#"{"to":"a067c3c145490d4e7","message":"\ud800"}"#).unwrap();
        let view = send_message_input(&input);
        assert_eq!(view.string_at("/recipient_kind"), Some("agent"));
        assert_eq!(view.string_units("/content").unwrap(), vec![0xd800]);
        assert!(!input.contains_property("recipient"));
        let plan = Json::parse(r#"{"to":"main","message":{"type":"plan_approval_response","request_id":"req","approve":false,"feedback":"edit"}}"#).unwrap();
        assert_eq!(
            send_message_input(&plan).to_json_string().unwrap(),
            r#"{"to":"main","message":{"type":"plan_approval_response","request_id":"req","approve":false,"feedback":"edit"},"type":"plan_approval_response","recipient":"main","recipient_kind":"main","request_id":"req","approve":false,"content":"edit"}"#
        );
        let bad = Json::parse(r#"{"to":42,"message":"ignore"}"#).unwrap();
        assert_eq!(send_message_input(&bad), bad);
    }

    #[test]
    fn agent_sdk_overlapping_tasks_keep_snapshot_order_and_correlate_each_completion() {
        let mut events = AgentEvents::default();
        let first = start(&mut events, "k1", "agent1", true);
        let second = start(&mut events, "k2", "agent2", true);
        assert_eq!(
            first[0].string_at("/subtype"),
            Some("background_tasks_changed")
        );
        assert_eq!(second[0].string_at("/tasks/0/task_id"), Some("agent1"));
        assert_eq!(second[0].string_at("/tasks/1/task_id"), Some("agent2"));
        let run = second[1].string_at("/run_id").unwrap();
        assert_ne!(first[1].string_at("/run_id"), Some(run));
        assert_eq!(second[0].string_at("/tasks/1/run_id"), Some(run));
        let rows = events.project(&Json::parse(r#"{"type":"agent_sdk_row","agent_id":"agent2","role":"assistant","uuid":"child","message":{"content":[{"text":"\ud800"}]}}"#).unwrap(), "session").unwrap();
        assert_eq!(rows[0].string_at("/parent_tool_use_id"), Some("tool-k2"));
        assert_eq!(
            rows[0].string_units("/message/content/0/text").unwrap(),
            vec![0xd800]
        );
        let done = events.project(&project_json_value(&json!({"type":"system","subtype":"task_notification","task_id":"k2","status":"completed","summary":"done"})),"session").unwrap();
        assert_eq!(done[0].string_at("/report_message_uuids/0"), Some("child"));
        assert_eq!(done[0].string_at("/run_id"), Some(run));
        assert_eq!(done[1].string_at("/tasks/0/task_id"), Some("agent1"));
        assert!(done[1].at_pointer("/tasks/1").is_none());
        events.begin_query(true);
        assert_eq!(events.origin.as_deref(), Some(run));
        events.begin_query(false);
        assert!(events.origin.is_none());
        events.begin_query(true);
        assert!(events.origin.is_none());
    }

    #[test]
    fn agent_sdk_foreground_uses_assignment_and_retains_only_the_assistant_identity() {
        let mut events = AgentEvents::default();
        assert_eq!(start(&mut events, "k", "agent", false).len(), 1);
        let row = |role| {
            project_json_value(
                &json!({"type":"agent_sdk_row","agent_id":"agent","role":role,"uuid":role}),
            )
        };
        let assignment = events.project(&row("user"), "session").unwrap();
        assert_eq!(
            assignment[0].string_at("/message/content/0/text"),
            Some("assignment")
        );
        assert!(events
            .project(&row("assistant"), "session")
            .unwrap()
            .is_empty());
        let done = events.project(&project_json_value(&json!({"type":"system","subtype":"task_notification","task_id":"k","status":"completed"})), "session").unwrap();
        assert_eq!(done.len(), 1);
        assert_eq!(
            done[0].string_at("/report_message_uuids/0"),
            Some("assistant")
        );
        events.begin_query(true);
        assert!(events.origin.is_none());
        assert!(events
            .project(
                &project_json_value(
                    &json!({"subtype":"task_started","task_id":"other","task_type":"bash"})
                ),
                "session"
            )
            .is_none());
    }
}
