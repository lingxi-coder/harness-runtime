#![cfg(target_os = "macos")]

//! Q01 in-flight continuation against the actual isolated worker and an
//! OpenAI-Chat-compatible loopback provider. A kill is a real process-group
//! termination while the provider stream or the Chat broker is held open.
//! Environment-sensitive: run with --test-threads=1.

#[path = "team_account_fixture.rs"]
mod team_account_fixture;

use harness_runtime::desktop::team_invocation::TeamInvocationLimits;
use harness_runtime::desktop::team_process::{
    inspect_task, TeamContinuation, TeamDatasetOffer, TeamDelegateOffer, TeamKnowledgeDocument,
    TeamListApproval, TeamLocalAppOffer, TeamOperationRequest, TeamOperationResult,
    TeamOperationTool, TeamProcessDeadline, TeamProcessError, TeamProcessOutcome,
    TeamProcessRequest, TeamProcessResult, TeamProcessStart, TeamSharedList, TeamTaskPhase,
    TeamWaitAnswer, TeamWaitKind,
};
use lingxi_llm_client::protocol::ProtocolFamily;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

const MODEL: &str = "fixture-chat-model";
const KEY: &str = "synthetic-selected-team-key";
const PERSONA: &str = "IMMUTABLE_TEAM_CONTINUATION_PERSONA";
const CHAT: ProtocolFamily = ProtocolFamily::OpenAiChat;

fn worker() -> PathBuf {
    Path::new(env!("CARGO_BIN_EXE_harness-team-worker"))
        .canonicalize()
        .unwrap()
}
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}
fn scope() -> harness_runtime::desktop::session_state::BotChatScope {
    harness_runtime::desktop::session_state::BotChatScope {
        team_id: "team_0001".into(),
        shared_bot_id: "sharedbot_01".into(),
        conversation_id: "chat_0001".into(),
        session_epoch: 1,
        session_partition: None,
    }
}
fn root() -> (tempfile::TempDir, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().canonicalize().unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    (dir, path)
}
fn batch(
    from: u64,
    to: u64,
    revision: u64,
) -> harness_runtime::desktop::session_state::ChatInputBatch {
    serde_json::from_value(json!({"schemaVersion":1,"batchId":format!("batch_{from:04}_{to:04}"),"teamId":"team_0001","sharedBotId":"sharedbot_01","conversationId":"chat_0001","sessionEpoch":1,"expectedSessionRevision":revision,"fromSeqExclusive":from,"toSeqInclusive":to,"lastChangeSeq":to,"bootstrap":revision==0,"currentMessageId":format!("message_{to:04}"),"changes":[],"messages":((from+1)..=to).map(|seq|json!({"messageId":format!("message_{seq:04}"),"seq":seq,"changeSeq":seq,"changeId":format!("change_{seq:04}"),"author":{"kind":"user","uid":if seq%2==0{"alice"}else{"bob"},"displayName":"Same name"},"createdAt":1_700_000_000_000u64+seq,"text":format!("SOURCE_{seq:04} short text")})).collect::<Vec<_>>()})).unwrap()
}

struct Task {
    id: uuid::Uuid,
    task_id: String,
    input: harness_runtime::desktop::session_state::ChatInputBatch,
    /// Offer the ask-the-requester tool.
    ask: bool,
    /// Offer the shared-list tools.
    list: Option<TeamSharedList>,
    data: Vec<TeamDatasetOffer>,
    /// Offer the Local App tools for these apps.
    apps: Vec<TeamLocalAppOffer>,
    /// Offer the delegation tool for these Bots.
    delegates: Vec<TeamDelegateOffer>,
    /// Nobody asked the Bot: offer the no-reply tool.
    may_decline: bool,
    /// With `may_decline`: the member wrote to the Bot directly (a Bot DM).
    addressed: bool,
}
impl Task {
    fn new() -> Self {
        let id = uuid::Uuid::new_v4();
        Self {
            id,
            task_id: format!("task_{}", id.simple()),
            input: batch(0, 2, 0),
            ask: false,
            list: None,
            data: Vec::new(),
            apps: Vec::new(),
            delegates: Vec::new(),
            may_decline: false,
            addressed: false,
        }
    }
    /// Same task and batch; a fresh invocation identity, like a new host permit.
    fn request(
        &self,
        root: &Path,
        model: harness_runtime::desktop::team_process::TeamProcessModel,
    ) -> TeamProcessRequest {
        use sha2::{Digest, Sha256};
        use std::os::unix::fs::PermissionsExt;
        let bytes = serde_json::to_vec(&self.input).unwrap();
        let digest = format!("{:x}", Sha256::digest(&bytes));
        let path = root.join(format!("{digest}.json"));
        std::fs::write(&path, &bytes).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        TeamProcessRequest {
            scope: self.input.scope(),
            task_id: self.task_id.clone(),
            invocation_id: uuid::Uuid::new_v4(),
            instructions: PERSONA.into(),
            input_batch_ref: harness_runtime::desktop::team_process::TeamDataRef {
                path,
                sha256: digest,
                bytes: bytes.len() as u64,
            },
            knowledge: vec![TeamKnowledgeDocument {
                id: "shared_knowledge".into(),
                title: "Published guide".into(),
                text: "PUBLISHED_KNOWLEDGE_SENTINEL".into(),
            }],
            limits: TeamInvocationLimits {
                context_window_tokens: std::num::NonZeroU32::new(200_000).unwrap(),
                ..Default::default()
            },
            model,
            deadline: TeamProcessDeadline::from_backend_unix_millis(now_ms() + 300_000).unwrap(),
            ask_requester: self.ask,
            may_decline: self.may_decline,
            addressed: self.addressed,
            shared_list: self.list.clone(),
            shared_data: self.data.clone(),
            team_dataset: false,
            local_apps: self.apps.clone(),
            schedule_management: None,
            scheduled_occurrence: None,
            delegates: self.delegates.clone(),
            visualizations: false,
        }
    }
    fn chat_model(
        &self,
        endpoint: &str,
    ) -> harness_runtime::desktop::team_process::TeamProcessModel {
        team_account_fixture::openai_chat_model(MODEL.into(), endpoint.into(), KEY.into()).unwrap()
    }
}

#[derive(Default)]
struct Broker {
    hang_reads: AtomicBool,
    read_calls: AtomicUsize,
    /// Every shared-list request, with whether its call was already on the transcript.
    operations: Mutex<Vec<(TeamOperationRequest, bool)>>,
    /// Answers in order; `None` is an outcome the host could not establish. Empty hangs.
    operation_replies: Mutex<std::collections::VecDeque<Option<TeamOperationResult>>>,
    storage: Mutex<Option<PathBuf>>,
}
#[async_trait::async_trait]
impl harness_runtime::desktop::team_process::TeamProcessBroker for Broker {
    async fn authorize(&self, _: CancellationToken) -> Result<(), TeamProcessError> {
        Ok(())
    }
    async fn read_chat(
        &self,
        request: harness_runtime::desktop::team_process::TeamChatReadRequest,
        cancel: CancellationToken,
    ) -> Result<harness_runtime::desktop::team_process::TeamChatReadResult, TeamProcessError> {
        self.read_calls.fetch_add(1, Ordering::SeqCst);
        if self.hang_reads.load(Ordering::Acquire) {
            cancel.cancelled().await;
            return Err(TeamProcessError::Cancelled);
        }
        match request.query {
            harness_runtime::desktop::team_process::TeamChatQuery::Before { before_seq, limit } => {
                Ok(harness_runtime::desktop::team_process::TeamChatReadResult {
                    messages: batch(
                        (before_seq - 1).saturating_sub(limit as u64),
                        before_seq - 1,
                        0,
                    )
                    .messages,
                    complete: true,
                    next_before_seq: None,
                })
            }
            _ => Err(TeamProcessError::Protocol),
        }
    }
    async fn operate(
        &self,
        request: TeamOperationRequest,
        cancel: CancellationToken,
    ) -> Result<TeamOperationResult, TeamProcessError> {
        let durable = self
            .storage
            .lock()
            .unwrap()
            .as_deref()
            .is_some_and(|root| transcript(root).contains("\"tool_use\""));
        self.operations.lock().unwrap().push((request, durable));
        let reply = self.operation_replies.lock().unwrap().pop_front();
        match reply {
            Some(Some(result)) => Ok(result),
            Some(None) => Err(TeamProcessError::Worker),
            None => {
                cancel.cancelled().await;
                Err(TeamProcessError::Cancelled)
            }
        }
    }
}

#[derive(Clone)]
struct Captured {
    body: Value,
}
enum Reply {
    Text(String),
    Tool(&'static str, Value),
    /// One response that calls several tools.
    Tools(Vec<(&'static str, Value)>),
    /// Send a text delta and keep the response open until the worker dies.
    Partial(String),
    /// Accept the request and never answer.
    Hang,
}
struct Server {
    endpoint: String,
    requests: Arc<Mutex<Vec<Captured>>>,
    held: Arc<AtomicUsize>,
    task: tokio::task::JoinHandle<()>,
}
fn chunk(delta: Value, finish: Option<&str>) -> Value {
    json!({"id":"chatcmpl-fixture","object":"chat.completion.chunk","created":1,"model":MODEL,"choices":[{"index":0,"delta":delta,"finish_reason":finish}]})
}
fn usage() -> Value {
    json!({"id":"chatcmpl-fixture","object":"chat.completion.chunk","created":1,"model":MODEL,"choices":[],"usage":{"prompt_tokens":1,"completion_tokens":3,"total_tokens":4}})
}
fn sse(chunks: Vec<Value>) -> String {
    let mut body: String = chunks.iter().map(|c| format!("data: {c}\n\n")).collect();
    body.push_str("data: [DONE]\n\n");
    body
}
impl Server {
    async fn new(replies: Vec<Reply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = requests.clone();
        let held = Arc::new(AtomicUsize::new(0));
        let holding = held.clone();
        let task = tokio::spawn(async move {
            for (index, reply) in replies.into_iter().enumerate() {
                let (mut stream, _) = listener.accept().await.unwrap();
                let request = read_http(&mut stream).await;
                captured.lock().unwrap().push(request);
                let body = match reply {
                    Reply::Hang | Reply::Partial(_) => {
                        if let Reply::Partial(text) = reply {
                            let first = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {}\n\n",
                                chunk(json!({"role":"assistant","content":text}), None)
                            );
                            let _ = stream.write_all(first.as_bytes()).await;
                            let _ = stream.flush().await;
                        }
                        holding.fetch_add(1, Ordering::SeqCst);
                        tokio::spawn(async move {
                            let mut byte = [0; 1];
                            let _ = stream.read(&mut byte).await;
                        });
                        continue;
                    }
                    Reply::Text(text) => sse(vec![
                        chunk(json!({"role":"assistant","content":text}), None),
                        chunk(json!({}), Some("stop")),
                        usage(),
                    ]),
                    Reply::Tool(name, input) => sse(vec![
                        chunk(
                            json!({"role":"assistant","tool_calls":[{"index":0,"id":format!("call_fixture_{index}"),"type":"function","function":{"name":name,"arguments":input.to_string()}}]}),
                            None,
                        ),
                        chunk(json!({}), Some("tool_calls")),
                        usage(),
                    ]),
                    Reply::Tools(calls) => sse(vec![
                        chunk(
                            json!({"role":"assistant","tool_calls":calls.iter().enumerate().map(|(n,(name,input))|json!({"index":n,"id":format!("call_fixture_{index}_{n}"),"type":"function","function":{"name":name,"arguments":input.to_string()}})).collect::<Vec<_>>()}),
                            None,
                        ),
                        chunk(json!({}), Some("tool_calls")),
                        usage(),
                    ]),
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });
        Self {
            endpoint,
            requests,
            held,
            task,
        }
    }
    fn count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
    async fn wait_requests(&self, count: usize) {
        tokio::time::timeout(Duration::from_secs(30), async {
            while self.count() < count {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("actual SDK request must arrive");
    }
    async fn wait_held(&self, count: usize) {
        tokio::time::timeout(Duration::from_secs(30), async {
            while self.held.load(Ordering::SeqCst) < count {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("provider response must be held open");
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}
async fn read_http(stream: &mut TcpStream) -> Captured {
    let mut bytes = Vec::new();
    let end = loop {
        let mut buf = [0; 4096];
        let size = stream.read(&mut buf).await.unwrap();
        assert!(size > 0);
        bytes.extend_from_slice(&buf[..size]);
        if let Some(index) = bytes.windows(4).position(|s| s == b"\r\n\r\n") {
            break index + 4;
        }
    };
    let headers = String::from_utf8(bytes[..end].to_vec()).unwrap();
    let len = headers
        .lines()
        .find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().unwrap())
        })
        .expect("actual SDK request must have a byte body");
    while bytes.len() - end < len {
        let mut buf = [0; 4096];
        let size = stream.read(&mut buf).await.unwrap();
        assert!(size > 0);
        bytes.extend_from_slice(&buf[..size]);
    }
    Captured {
        body: serde_json::from_slice(&bytes[end..end + len]).unwrap(),
    }
}

/// Every assistant tool call is answered by exactly one tool result before any
/// other message, and no tool result is orphaned.
fn assert_legal_sequence(body: &Value) {
    let messages = body["messages"].as_array().expect("chat messages");
    let mut index = 0;
    let mut seen_calls = std::collections::HashSet::new();
    while index < messages.len() {
        let message = &messages[index];
        assert_ne!(message["role"], "tool", "orphaned tool result at {index}");
        index += 1;
        let Some(calls) = message["tool_calls"].as_array() else {
            continue;
        };
        let mut wanted: std::collections::BTreeSet<String> = calls
            .iter()
            .map(|call| call["id"].as_str().unwrap().to_owned())
            .collect();
        for id in &wanted {
            assert!(seen_calls.insert(id.clone()), "duplicate call id {id}");
        }
        while !wanted.is_empty() {
            let result = messages
                .get(index)
                .unwrap_or_else(|| panic!("tool call {wanted:?} has no result"));
            assert_eq!(result["role"], "tool", "call {wanted:?} unanswered");
            let id = result["tool_call_id"].as_str().unwrap();
            assert!(wanted.remove(id), "result {id} answers no pending call");
            index += 1;
        }
    }
}
fn tool_results(body: &Value) -> Vec<Value> {
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool")
        .cloned()
        .collect()
}

fn transcript(root: &Path) -> String {
    fn walk(dir: &Path, out: &mut String) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                out.push_str(&std::fs::read_to_string(path).unwrap_or_default());
            }
        }
    }
    let mut out = String::new();
    walk(&root.join("scopes"), &mut out);
    out
}
async fn wait_transcript(root: &Path, needle: &str) {
    tokio::time::timeout(Duration::from_secs(30), async {
        while !transcript(root).contains(needle) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("transcript never contained {needle}"));
}

type RunHandle = tokio::task::JoinHandle<Result<TeamProcessResult, TeamProcessError>>;
fn launch(start: TeamProcessStart, broker: Arc<Broker>) -> (RunHandle, CancellationToken) {
    let cancel = CancellationToken::new();
    let token = cancel.clone();
    (
        tokio::spawn(async move { start.run_with_broker(&worker(), token, broker).await }),
        cancel,
    )
}
async fn kill(handle: RunHandle, cancel: CancellationToken) {
    cancel.cancel();
    assert!(matches!(
        handle.await.unwrap(),
        Err(TeamProcessError::Cancelled)
    ));
}
async fn run_to_end(
    start: TeamProcessStart,
    broker: Arc<Broker>,
) -> Result<TeamProcessResult, TeamProcessError> {
    tokio::time::timeout(
        Duration::from_secs(200),
        start.run_with_broker(&worker(), CancellationToken::new(), broker),
    )
    .await
    .expect("worker bounded")
}
fn first_run(
    task: &Task,
    root: &Path,
    endpoint: &str,
    broker: Arc<Broker>,
) -> (RunHandle, CancellationToken) {
    launch(
        TeamProcessStart::prepare(root, task.request(root, task.chat_model(endpoint))).unwrap(),
        broker,
    )
}
fn checkpoint(
    root: &Path,
    task: &Task,
) -> harness_runtime::desktop::team_process::TeamTaskCheckpoint {
    inspect_task(root, &scope(), &task.task_id, CHAT).unwrap()
}
fn continuation(
    root: &Path,
    task: &Task,
    endpoint: &str,
    epoch: u32,
    digest: &str,
) -> Result<TeamProcessStart, TeamProcessError> {
    TeamProcessStart::prepare_continuation(
        root,
        task.request(root, task.chat_model(endpoint)),
        TeamContinuation {
            epoch,
            expected_checkpoint_digest: digest.into(),
            answer: None,
        },
    )
}
fn answered(
    root: &Path,
    task: &Task,
    endpoint: &str,
    epoch: u32,
    digest: &str,
    wait_id: &str,
    text: &str,
) -> Result<TeamProcessStart, TeamProcessError> {
    replied(root, task, endpoint, epoch, digest, wait_id, text, None)
}
/// The requester's decision on a proposed change.
fn decided(
    root: &Path,
    task: &Task,
    endpoint: &str,
    epoch: u32,
    digest: &str,
    wait_id: &str,
    approved: bool,
) -> Result<TeamProcessStart, TeamProcessError> {
    let text = if approved { "Approved" } else { "Declined" };
    replied(
        root,
        task,
        endpoint,
        epoch,
        digest,
        wait_id,
        text,
        Some(approved),
    )
}
#[allow(clippy::too_many_arguments)]
fn replied(
    root: &Path,
    task: &Task,
    endpoint: &str,
    epoch: u32,
    digest: &str,
    wait_id: &str,
    text: &str,
    approved: Option<bool>,
) -> Result<TeamProcessStart, TeamProcessError> {
    TeamProcessStart::prepare_continuation(
        root,
        task.request(root, task.chat_model(endpoint)),
        TeamContinuation {
            epoch,
            expected_checkpoint_digest: digest.into(),
            answer: Some(TeamWaitAnswer {
                wait_id: wait_id.into(),
                message_id: "message_0004".into(),
                text: text.into(),
                approved,
            }),
        },
    )
}
fn tool_names(body: &Value) -> Vec<String> {
    body["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_owned))
        .collect()
}
fn history_call() -> Reply {
    Reply::Tool(
        "TeamChatHistory",
        json!({"kind":"before","before_seq":3,"limit":200}),
    )
}

#[tokio::test]
async fn kill_after_tool_call_persisted_before_result_continues_and_runs_tool_in_second_process() {
    let (_temp, root) = root();
    let task = Task::new();
    let server = Server::new(vec![history_call(), Reply::Text("Continued answer".into())]).await;
    let first_broker = Arc::new(Broker::default());
    first_broker.hang_reads.store(true, Ordering::Release);
    let (handle, cancel) = first_run(&task, &root, &server.endpoint, first_broker.clone());
    server.wait_requests(1).await;
    wait_transcript(&root, "\"tool_use\"").await;
    while first_broker.read_calls.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    kill(handle, cancel).await;

    let inspected = checkpoint(&root, &task);
    assert_eq!(inspected.phase, TeamTaskPhase::InFlight);
    assert_eq!(inspected.attempts, 1);
    assert_eq!(inspected.dispatches_observed, 1);
    assert!(inspected.continuable, "{:?}", inspected.reason);
    assert_eq!(inspected.pending_tool_calls.len(), 1);
    let pending = &inspected.pending_tool_calls[0];
    assert_eq!(pending.tool_name, "TeamChatHistory");
    assert!(pending.read_only);
    assert!(!pending.logical_step_id.contains("call_fixture"));
    assert_eq!(pending.logical_step_id, format!("{}/t0/c0", task.task_id));
    assert_eq!(inspected.cursor.session_revision, 1);
    // Read-only and stable: a second inspection is identical.
    assert_eq!(checkpoint(&root, &task), inspected);

    let second_broker = Arc::new(Broker::default());
    let result = run_to_end(
        continuation(
            &root,
            &task,
            &server.endpoint,
            2,
            &inspected.checkpoint_digest,
        )
        .unwrap(),
        second_broker.clone(),
    )
    .await
    .unwrap();
    assert_eq!(result.outcome, TeamProcessOutcome::Completed);
    assert_eq!(result.text, "Continued answer");
    assert_eq!(second_broker.read_calls.load(Ordering::SeqCst), 1);
    assert_eq!(result.dispatched_requests, 2);
    assert_eq!(result.attempt_dispatched_requests, 1);
    assert_eq!(server.count(), 2);
    let second = server.requests.lock().unwrap()[1].body.clone();
    assert_legal_sequence(&second);
    // Without the host's opt-in the Bot cannot ask its requester anything.
    assert_eq!(tool_names(&second), ["TeamChatHistory", "TeamKnowledge"]);
    let results = tool_results(&second);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["tool_call_id"], "call_fixture_0");
    assert!(results[0]["content"].to_string().contains("SOURCE_0001"));
    assert_eq!(
        harness_runtime::desktop::team_process::inspect_scope(&root, &scope())
            .unwrap()
            .session_revision,
        1
    );
    let after = checkpoint(&root, &task);
    assert_eq!(after.phase, TeamTaskPhase::ResultRecorded);
    assert_eq!(after.attempts, 2);
    assert_eq!(after.dispatches_observed, 2);
}

#[tokio::test]
async fn kill_after_tool_result_persisted_before_next_request_never_reruns_the_tool() {
    let (_temp, root) = root();
    let task = Task::new();
    let server = Server::new(vec![
        history_call(),
        Reply::Hang,
        Reply::Text("After persisted result".into()),
    ])
    .await;
    let first_broker = Arc::new(Broker::default());
    let (handle, cancel) = first_run(&task, &root, &server.endpoint, first_broker.clone());
    server.wait_requests(2).await;
    server.wait_held(1).await;
    assert_eq!(first_broker.read_calls.load(Ordering::SeqCst), 1);
    kill(handle, cancel).await;

    let inspected = checkpoint(&root, &task);
    assert_eq!(inspected.phase, TeamTaskPhase::InFlight);
    assert!(inspected.pending_tool_calls.is_empty());
    assert!(inspected.continuable, "{:?}", inspected.reason);
    assert_eq!(inspected.dispatches_observed, 2);

    let second_broker = Arc::new(Broker::default());
    let result = run_to_end(
        continuation(
            &root,
            &task,
            &server.endpoint,
            2,
            &inspected.checkpoint_digest,
        )
        .unwrap(),
        second_broker.clone(),
    )
    .await
    .unwrap();
    assert_eq!(result.outcome, TeamProcessOutcome::Completed);
    assert_eq!(result.dispatched_requests, 3);
    assert_eq!(result.attempt_dispatched_requests, 1);
    assert_eq!(
        second_broker.read_calls.load(Ordering::SeqCst),
        0,
        "a persisted tool result must be reused, not executed again"
    );
    assert_eq!(first_broker.read_calls.load(Ordering::SeqCst), 1);
    let requests = server.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 3);
    let resumed = &requests[2].body;
    assert_legal_sequence(resumed);
    assert_eq!(tool_results(resumed).len(), 1);
    // The persisted result is exactly what the first process produced.
    assert_eq!(tool_results(resumed), tool_results(&requests[1].body));
}

#[tokio::test]
async fn kill_in_the_middle_of_a_model_response_reissues_that_request_once() {
    let (_temp, root) = root();
    let task = Task::new();
    let server = Server::new(vec![
        Reply::Partial("PARTIAL_MUST_NOT_BE_KEPT".into()),
        Reply::Text("Complete answer".into()),
    ])
    .await;
    let (handle, cancel) = first_run(&task, &root, &server.endpoint, Arc::new(Broker::default()));
    server.wait_requests(1).await;
    server.wait_held(1).await;
    tokio::time::sleep(Duration::from_millis(700)).await;
    kill(handle, cancel).await;
    assert!(!transcript(&root).contains("PARTIAL_MUST_NOT_BE_KEPT"));

    let inspected = checkpoint(&root, &task);
    assert_eq!(inspected.phase, TeamTaskPhase::InFlight);
    assert!(inspected.pending_tool_calls.is_empty());
    assert!(inspected.continuable, "{:?}", inspected.reason);
    assert_eq!(inspected.dispatches_observed, 1);

    let result = run_to_end(
        continuation(
            &root,
            &task,
            &server.endpoint,
            2,
            &inspected.checkpoint_digest,
        )
        .unwrap(),
        Arc::new(Broker::default()),
    )
    .await
    .unwrap();
    assert_eq!(result.outcome, TeamProcessOutcome::Completed);
    assert_eq!(result.text, "Complete answer");
    // The one allowed repeat is counted.
    assert_eq!(result.dispatched_requests, 2);
    assert_eq!(result.attempt_dispatched_requests, 1);
    let requests = server.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        assert_legal_sequence(&request.body);
        assert_eq!(request.body.to_string().matches("SOURCE_0001").count(), 1);
        assert!(!request
            .body
            .to_string()
            .contains("PARTIAL_MUST_NOT_BE_KEPT"));
    }
    // No second prompt was added: both requests carry the same user turns.
    let users = |body: &Value| {
        body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "user")
            .count()
    };
    assert_eq!(users(&requests[0].body), users(&requests[1].body));
}

#[tokio::test]
async fn an_epoch_is_single_use_and_a_stale_digest_fails_before_any_dispatch() {
    let (_temp, root) = root();
    let task = Task::new();
    let server = Server::new(vec![Reply::Hang, Reply::Text("Third epoch answer".into())]).await;
    let (handle, cancel) = first_run(&task, &root, &server.endpoint, Arc::new(Broker::default()));
    server.wait_held(1).await;
    kill(handle, cancel).await;

    // Stale digest: refused by the worker under the lease, zero dispatches.
    let stale = "0".repeat(64);
    assert!(matches!(
        run_to_end(
            continuation(&root, &task, &server.endpoint, 2, &stale).unwrap(),
            Arc::new(Broker::default())
        )
        .await,
        Err(TeamProcessError::CheckpointMismatch)
    ));
    assert_eq!(server.count(), 1);
    // The refused launch consumed epoch 2.
    let inspected = checkpoint(&root, &task);
    assert_eq!(inspected.attempts, 2);
    assert!(matches!(
        run_to_end(
            continuation(
                &root,
                &task,
                &server.endpoint,
                2,
                &inspected.checkpoint_digest
            )
            .unwrap(),
            Arc::new(Broker::default())
        )
        .await,
        Err(TeamProcessError::AlreadyAttempted)
    ));
    assert_eq!(server.count(), 1);
    // A lower epoch is stale as well; epoch 1 can never be reused.
    assert!(continuation(
        &root,
        &task,
        &server.endpoint,
        1,
        &inspected.checkpoint_digest
    )
    .is_err());
    assert!(matches!(
        TeamProcessStart::prepare(
            &root,
            task.request(&root, task.chat_model(&server.endpoint))
        )
        .unwrap()
        .run_with_broker(
            &worker(),
            CancellationToken::new(),
            Arc::new(Broker::default())
        )
        .await,
        Err(TeamProcessError::AlreadyAttempted)
    ));
    assert_eq!(server.count(), 1);

    // Epoch 3 with a fresh digest continues and completes.
    let fresh = checkpoint(&root, &task);
    assert_eq!(fresh.attempts, 2);
    let result = run_to_end(
        continuation(&root, &task, &server.endpoint, 3, &fresh.checkpoint_digest).unwrap(),
        Arc::new(Broker::default()),
    )
    .await
    .unwrap();
    assert_eq!(result.text, "Third epoch answer");
    // Only the lost first request and its single repeat reached the provider.
    assert_eq!(result.dispatched_requests, 2);
    assert_eq!(server.count(), 2);
}

#[tokio::test]
async fn continue_after_the_result_is_recorded_returns_it_with_zero_model_calls() {
    let (_temp, root) = root();
    let task = Task::new();
    let server = Server::new(vec![Reply::Text("Recorded once".into())]).await;
    let first = run_to_end(
        TeamProcessStart::prepare(
            &root,
            task.request(&root, task.chat_model(&server.endpoint)),
        )
        .unwrap(),
        Arc::new(Broker::default()),
    )
    .await
    .unwrap();
    assert_eq!(first.text, "Recorded once");
    let inspected = checkpoint(&root, &task);
    assert_eq!(inspected.phase, TeamTaskPhase::ResultRecorded);
    assert!(inspected.continuable);
    let again = run_to_end(
        continuation(
            &root,
            &task,
            &server.endpoint,
            2,
            &inspected.checkpoint_digest,
        )
        .unwrap(),
        Arc::new(Broker::default()),
    )
    .await
    .unwrap();
    assert_eq!(
        serde_json::to_value(&again).unwrap(),
        serde_json::to_value(&first).unwrap()
    );
    assert_eq!(server.count(), 1);
    // No epoch was consumed for a recorded result.
    assert_eq!(checkpoint(&root, &task).attempts, 1);
}

#[tokio::test]
async fn unsupported_route_is_not_continuable_and_refused_before_dispatch() {
    let (_temp, root) = root();
    let task = Task::new();
    let server = Server::new(vec![Reply::Hang]).await;
    let (handle, cancel) = first_run(&task, &root, &server.endpoint, Arc::new(Broker::default()));
    server.wait_held(1).await;
    kill(handle, cancel).await;
    // The same durable state on a route nobody has proved.
    let unsupported = inspect_task(
        &root,
        &scope(),
        &task.task_id,
        ProtocolFamily::AnthropicMessages,
    )
    .unwrap();
    assert!(!unsupported.continuable);
    assert_eq!(unsupported.reason, Some("route_unsupported"));
    let supported = checkpoint(&root, &task);
    assert!(supported.continuable);
    assert_eq!(supported.checkpoint_digest, unsupported.checkpoint_digest);
    let anthropic = team_account_fixture::model(
        "claude-sonnet-4-20250514".into(),
        server.endpoint.clone(),
        KEY.into(),
    )
    .unwrap();
    assert!(matches!(
        TeamProcessStart::prepare_continuation(
            &root,
            task.request(&root, anthropic),
            TeamContinuation {
                epoch: 2,
                expected_checkpoint_digest: supported.checkpoint_digest.clone(),
                answer: None,
            }
        ),
        Err(TeamProcessError::RouteUnsupported)
    ));
    assert_eq!(server.count(), 1);
    // Refusal consumed nothing.
    assert_eq!(checkpoint(&root, &task).attempts, 1);
}

#[tokio::test]
async fn continued_task_keeps_one_batch_exact_cursors_and_a_legal_provider_history() {
    let (_temp, root) = root();
    let task = Task::new();
    let server = Server::new(vec![
        history_call(),
        Reply::Hang,
        Reply::Text("Final".into()),
    ])
    .await;
    let (handle, cancel) = first_run(&task, &root, &server.endpoint, Arc::new(Broker::default()));
    server.wait_held(1).await;
    kill(handle, cancel).await;
    let inspected = checkpoint(&root, &task);
    let cursor_before = inspected.cursor;
    let result = run_to_end(
        continuation(
            &root,
            &task,
            &server.endpoint,
            2,
            &inspected.checkpoint_digest,
        )
        .unwrap(),
        Arc::new(Broker::default()),
    )
    .await
    .unwrap();
    assert_eq!(result.outcome, TeamProcessOutcome::Completed);
    assert_eq!(
        result.cursor.session_revision,
        cursor_before.session_revision
    );
    assert_eq!(result.cursor.last_message_seq, 2);
    assert_eq!(result.cursor.last_change_seq, 2);
    assert_eq!(
        harness_runtime::desktop::team_process::inspect_scope(&root, &scope()).unwrap(),
        result.cursor
    );

    // The batch is admitted exactly once in the canonical journal...
    {
        use harness_runtime::desktop::session_state::SessionStateCoordinator;
        let id = scope().session_id().unwrap();
        let home = root
            .join("scopes")
            .join(id.as_uuid().to_string())
            .join("home");
        let lease =
            lingxi_core::host::live_sessions::LiveSessionDir::at_live(home.join("sessions"))
                .claim_session_id(&id.to_string(), std::process::id())
                .unwrap()
                .into_shared();
        let state = SessionStateCoordinator::open(&home, id, lease).unwrap();
        state.hydrate_blocking().unwrap();
        let batches = state.chat_input_batches().unwrap();
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].batch_id, task.input.batch_id);
    }
    // ...and once in the transcript projection and in every provider request.
    let projected = transcript(&root)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|row| {
            row["origin"]["kind"] == "shared_chat"
                && row["origin"]["batchId"] == task.input.batch_id
        })
        .count();
    assert_eq!(projected, 2);
    let requests = server.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 3);
    let resumed = &requests[2].body;
    assert_legal_sequence(resumed);
    assert_eq!(tool_results(resumed).len(), 1);
    // The persisted result is exactly what the first process produced.
    assert_eq!(tool_results(resumed), tool_results(&requests[1].body));
}

fn question() -> Reply {
    Reply::Tool(
        "TeamAskRequester",
        json!({"question":"Which city should I plan for?"}),
    )
}
/// The Bot asked: the worker ends as `waiting` with the ask call unfinished.
async fn ask_and_wait(task: &Task, root: &Path, server: &Server) -> TeamProcessResult {
    let result = run_to_end(
        TeamProcessStart::prepare(root, task.request(root, task.chat_model(&server.endpoint)))
            .unwrap(),
        Arc::new(Broker::default()),
    )
    .await
    .unwrap();
    assert_eq!(result.outcome, TeamProcessOutcome::Waiting);
    assert_eq!(result.text, "");
    assert!(result.document.is_none());
    result
}

#[tokio::test]
async fn a_question_pauses_the_task_and_only_its_answer_continues_it() {
    let (_temp, root) = root();
    let mut task = Task::new();
    task.ask = true;
    let server = Server::new(vec![
        question(),
        Reply::Text("Planned for Lisbon".into()),
        Reply::Text("Next task answer".into()),
    ])
    .await;
    let paused = ask_and_wait(&task, &root, &server).await;
    assert_eq!(paused.attempt_dispatched_requests, 1);
    assert_eq!(server.count(), 1);
    let first = server.requests.lock().unwrap()[0].body.clone();
    assert_eq!(
        tool_names(&first),
        ["TeamAskRequester", "TeamChatHistory", "TeamKnowledge"]
    );
    assert!(!transcript(&root).contains("team_bot_result"));

    let inspected = checkpoint(&root, &task);
    assert_eq!(inspected.phase, TeamTaskPhase::InFlight);
    assert!(inspected.continuable, "{:?}", inspected.reason);
    assert_eq!(inspected.pending_tool_calls.len(), 1);
    assert_eq!(
        inspected.pending_tool_calls[0].tool_name,
        "TeamAskRequester"
    );
    assert!(!inspected.pending_tool_calls[0].read_only);
    let wait = inspected
        .wait
        .clone()
        .expect("the checkpoint reports the wait");
    assert_eq!(wait.question, "Which city should I plan for?");
    assert_eq!(wait.logical_step_id, format!("{}/t0/c0", task.task_id));
    assert!(wait.wait_id.starts_with("wait_") && wait.wait_id.len() == 45);
    assert_eq!(wait.request_digest.len(), 64);
    assert_eq!(checkpoint(&root, &task), inspected);

    // No answer, or the answer to another question, never reaches the model.
    let refused = run_to_end(
        continuation(
            &root,
            &task,
            &server.endpoint,
            2,
            &inspected.checkpoint_digest,
        )
        .unwrap(),
        Arc::new(Broker::default()),
    )
    .await;
    assert!(
        matches!(refused, Err(TeamProcessError::NotContinuable)),
        "{refused:?}"
    );
    let again = checkpoint(&root, &task);
    let other = run_to_end(
        answered(
            &root,
            &task,
            &server.endpoint,
            3,
            &again.checkpoint_digest,
            "wait_0000000000000000000000000000000000000000",
            "Porto",
        )
        .unwrap(),
        Arc::new(Broker::default()),
    )
    .await;
    assert!(
        matches!(other, Err(TeamProcessError::NotContinuable)),
        "{other:?}"
    );
    assert_eq!(server.count(), 1);

    let ready = checkpoint(&root, &task);
    assert_eq!(
        ready.wait.as_ref(),
        Some(&wait),
        "the wait survives refused attempts"
    );
    let result = run_to_end(
        answered(
            &root,
            &task,
            &server.endpoint,
            4,
            &ready.checkpoint_digest,
            &wait.wait_id,
            "ANSWER_SENTINEL Lisbon",
        )
        .unwrap(),
        Arc::new(Broker::default()),
    )
    .await
    .unwrap();
    assert_eq!(result.outcome, TeamProcessOutcome::Completed);
    assert_eq!(result.text, "Planned for Lisbon");
    assert_eq!(result.dispatched_requests, 2);
    assert_eq!(result.attempt_dispatched_requests, 1);
    assert_eq!(server.count(), 2);
    let second = server.requests.lock().unwrap()[1].body.clone();
    assert_legal_sequence(&second);
    let results = tool_results(&second);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["tool_call_id"], "call_fixture_0");
    assert!(results[0]["content"]
        .to_string()
        .contains("ANSWER_SENTINEL Lisbon"));
    assert_eq!(
        harness_runtime::desktop::team_process::inspect_scope(&root, &scope())
            .unwrap()
            .last_message_seq,
        2,
        "the answer is the ask call's result, not an admitted batch"
    );
    let done = checkpoint(&root, &task);
    assert_eq!(done.phase, TeamTaskPhase::ResultRecorded);
    assert!(done.wait.is_none());

    // The next request's batch carries the Bot's question and the requester's
    // answer as Chat messages. The session already holds both, so only the new
    // message is projected.
    let mut next = Task::new();
    let mut value = serde_json::to_value(batch(2, 5, 1)).unwrap();
    value["messages"][0]["author"] =
        json!({"kind":"shared_bot","sharedBotId":"sharedbot_01","displayName":"Bot"});
    value["messages"][0]["text"] = json!("QUESTION_ECHO Which city should I plan for?");
    value["messages"][0]["sourceTaskId"] = json!(task.task_id);
    value["messages"][0]["waitId"] = json!(wait.wait_id);
    value["messages"][1]["text"] = json!("ANSWER_ECHO Lisbon");
    value["messages"][1]["sourceTaskId"] = json!(task.task_id);
    value["messages"][1]["waitId"] = json!(wait.wait_id);
    next.input = serde_json::from_value(value).unwrap();
    let after = run_to_end(
        TeamProcessStart::prepare(
            &root,
            next.request(&root, next.chat_model(&server.endpoint)),
        )
        .unwrap(),
        Arc::new(Broker::default()),
    )
    .await
    .unwrap();
    assert_eq!(after.outcome, TeamProcessOutcome::Completed);
    let third = server.requests.lock().unwrap()[2].body.to_string();
    assert!(third.contains("SOURCE_0005"));
    assert!(!third.contains("QUESTION_ECHO") && !third.contains("ANSWER_ECHO"));
    assert!(
        third.contains("ANSWER_SENTINEL Lisbon"),
        "the answer stays as the tool result"
    );
    assert_legal_sequence(&server.requests.lock().unwrap()[2].body);
}

#[tokio::test]
async fn an_abandoned_question_does_not_block_the_next_task() {
    let (_temp, root) = root();
    let mut task = Task::new();
    task.ask = true;
    let server = Server::new(vec![
        question(),
        Reply::Text("Answer to the next request".into()),
    ])
    .await;
    ask_and_wait(&task, &root, &server).await;
    // The wait expired or was cancelled: the task is never continued.
    let mut next = Task::new();
    next.input = batch(2, 3, 1);
    let result = run_to_end(
        TeamProcessStart::prepare(
            &root,
            next.request(&root, next.chat_model(&server.endpoint)),
        )
        .unwrap(),
        Arc::new(Broker::default()),
    )
    .await
    .unwrap();
    assert_eq!(result.outcome, TeamProcessOutcome::Completed);
    assert_eq!(result.text, "Answer to the next request");
    let second = server.requests.lock().unwrap()[1].body.clone();
    assert_legal_sequence(&second);
    assert!(second.to_string().contains("SOURCE_0003"));
}

fn list_task() -> Task {
    Task {
        list: Some(TeamSharedList {
            title: "Groceries".into(),
            description: "What the household needs to buy.".into(),
            approval: TeamListApproval::None,
        }),
        ..Task::new()
    }
}
fn list_broker(root: &Path, replies: Vec<Option<TeamOperationResult>>) -> Arc<Broker> {
    let broker = Broker::default();
    *broker.storage.lock().unwrap() = Some(root.to_owned());
    broker.operation_replies.lock().unwrap().extend(replies);
    Arc::new(broker)
}
fn add_milk(revision: u64) -> Reply {
    Reply::Tool(
        "TeamListWrite",
        json!({"expectedDataRevision":revision,"changes":[{"op":"add","text":"Milk"}]}),
    )
}
fn saved(revision: u64) -> Option<TeamOperationResult> {
    Some(TeamOperationResult {
        succeeded: true,
        result: json!({"dataRevision":revision,"items":[{"itemId":"item_0001","text":"Milk","done":false}]}),
    })
}

#[tokio::test]
async fn team_data_write_survives_a_worker_restart_with_the_same_step() {
    let (_temp, root) = root();
    let task = Task {
        data: vec![TeamDatasetOffer {
            dataset: "team-orders".into(),
            version: 1,
            write: true,
            report_review: true,
            handoff_targets: Vec::new(),
        }],
        ..Task::new()
    };
    let args = json!({"action":"openReportReview","dataset":"team-orders","release":"r1","group":"Monday"});
    let server = Server::new(vec![
        Reply::Tool("DataWrite", args.clone()),
        Reply::Text("Opened the review".into()),
    ])
    .await;
    let disconnected = list_broker(&root, vec![]);
    let (handle, cancel) = first_run(&task, &root, &server.endpoint, disconnected.clone());
    tokio::time::timeout(Duration::from_secs(60), async {
        while disconnected.operations.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    kill(handle, cancel).await;
    let step = format!("{}/t0/c0", task.task_id);
    {
        let operations = disconnected.operations.lock().unwrap();
        assert_eq!(operations[0].0.tool, TeamOperationTool::DataWrite);
        assert_eq!(
            operations[0].0.logical_step_id.as_deref(),
            Some(step.as_str())
        );
        assert_eq!(operations[0].0.arguments, args);
        assert!(
            operations[0].1,
            "the transcript must be durable before dispatch"
        );
    }
    let inspected = checkpoint(&root, &task);
    assert!(inspected.continuable);
    assert_eq!(inspected.pending_tool_calls[0].logical_step_id, step);
    let resumed = list_broker(
        &root,
        vec![Some(TeamOperationResult {
            succeeded: true,
            result: json!({"caseId":"case-1","created":true}),
        })],
    );
    let result = run_to_end(
        continuation(
            &root,
            &task,
            &server.endpoint,
            2,
            &inspected.checkpoint_digest,
        )
        .unwrap(),
        resumed.clone(),
    )
    .await
    .unwrap();
    assert_eq!(result.outcome, TeamProcessOutcome::Completed);
    let operations = resumed.operations.lock().unwrap();
    assert_eq!(operations.len(), 1);
    assert_eq!(
        operations[0].0.logical_step_id.as_deref(),
        Some(step.as_str())
    );
    assert_eq!(operations[0].0.arguments, args);
    assert_eq!(server.count(), 2);
}

#[tokio::test]
async fn a_killed_list_write_is_repeated_as_the_same_operation_and_never_before_its_call_is_durable(
) {
    let (_temp, root) = root();
    let task = list_task();
    let server = Server::new(vec![add_milk(3), Reply::Text("Milk is on the list".into())]).await;
    // The first host never answers: the worker dies between dispatch and result.
    let first_broker = list_broker(&root, vec![]);
    let (handle, cancel) = first_run(&task, &root, &server.endpoint, first_broker.clone());
    tokio::time::timeout(Duration::from_secs(60), async {
        while first_broker.operations.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the write reached the host");
    kill(handle, cancel).await;
    let step = format!("{}/t0/c0", task.task_id);
    {
        let seen = first_broker.operations.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0.tool, TeamOperationTool::ListWrite);
        assert_eq!(seen[0].0.logical_step_id.as_deref(), Some(step.as_str()));
        assert!(!step.contains("call_fixture"));
        assert!(
            seen[0].1,
            "the call row was durable before the host saw the write"
        );
    }

    let inspected = checkpoint(&root, &task);
    assert_eq!(inspected.phase, TeamTaskPhase::InFlight);
    assert!(inspected.continuable, "{:?}", inspected.reason);
    assert_eq!(inspected.pending_tool_calls.len(), 1);
    assert_eq!(inspected.pending_tool_calls[0].tool_name, "TeamListWrite");
    assert!(!inspected.pending_tool_calls[0].read_only);
    assert_eq!(inspected.pending_tool_calls[0].logical_step_id, step);

    let second_broker = list_broker(&root, vec![saved(4)]);
    let result = run_to_end(
        continuation(
            &root,
            &task,
            &server.endpoint,
            2,
            &inspected.checkpoint_digest,
        )
        .unwrap(),
        second_broker.clone(),
    )
    .await
    .unwrap();
    assert_eq!(result.outcome, TeamProcessOutcome::Completed);
    assert_eq!(result.text, "Milk is on the list");
    let repeated = second_broker.operations.lock().unwrap();
    assert_eq!(repeated.len(), 1);
    assert_eq!(
        repeated[0].0.logical_step_id.as_deref(),
        Some(step.as_str())
    );
    assert_eq!(
        repeated[0].0.arguments,
        first_broker.operations.lock().unwrap()[0].0.arguments
    );
    assert_eq!(server.count(), 2);
    let second = server.requests.lock().unwrap()[1].body.clone();
    assert_legal_sequence(&second);
    let results = tool_results(&second);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["tool_call_id"], "call_fixture_0");
    assert!(results[0]["content"].to_string().contains("dataRevision"));
}

#[tokio::test]
async fn a_refused_write_is_an_error_to_the_model_and_its_retry_is_a_new_operation() {
    let (_temp, root) = root();
    let task = list_task();
    let server = Server::new(vec![
        Reply::Tool(
            "TeamListWrite",
            json!({"expectedDataRevision":3,"changes":[]}),
        ),
        add_milk(3),
        Reply::Tool("TeamListRead", json!({})),
        add_milk(4),
        Reply::Text("Milk is on the list".into()),
    ])
    .await;
    let conflict = Some(TeamOperationResult {
        succeeded: false,
        result: json!({"error":"DATA_REVISION_CONFLICT","dataRevision":4}),
    });
    let read = Some(TeamOperationResult {
        succeeded: true,
        result: json!({"dataRevision":4,"items":[]}),
    });
    let broker = list_broker(&root, vec![conflict, read, saved(5)]);
    let result = run_to_end(
        TeamProcessStart::prepare(
            &root,
            task.request(&root, task.chat_model(&server.endpoint)),
        )
        .unwrap(),
        broker.clone(),
    )
    .await
    .unwrap();
    assert_eq!(result.outcome, TeamProcessOutcome::Completed);
    let seen = broker.operations.lock().unwrap();
    // The malformed write (no changes) never left the worker.
    let steps: Vec<_> = seen
        .iter()
        .map(|(request, _)| (request.tool, request.logical_step_id.clone()))
        .collect();
    // The fixture provider reuses one response id, so every call of the task is
    // in response group 0; the retry is still its own step and so its own operation.
    assert_eq!(
        steps,
        [
            (
                TeamOperationTool::ListWrite,
                Some(format!("{}/t0/c1", task.task_id))
            ),
            (TeamOperationTool::ListRead, None),
            (
                TeamOperationTool::ListWrite,
                Some(format!("{}/t0/c3", task.task_id))
            ),
        ]
    );
    assert_eq!(seen[1].0.arguments, json!({}));
    let requests = server.requests.lock().unwrap();
    assert_eq!(
        tool_names(&requests[0].body),
        [
            "TeamChatHistory",
            "TeamKnowledge",
            "TeamListRead",
            "TeamListWrite"
        ]
    );
    let last = tool_results(&requests[4].body);
    assert_eq!(last.len(), 4);
    // Refused inside the worker (schema or validator); it carries no list state.
    assert!(!last[0]["content"].to_string().contains("dataRevision"));
    assert!(last[1]["content"]
        .to_string()
        .contains("DATA_REVISION_CONFLICT"));
    assert_legal_sequence(&requests[4].body);
}

#[tokio::test]
async fn a_write_of_unknown_outcome_ends_the_process_with_the_call_unfinished() {
    let (_temp, root) = root();
    let task = list_task();
    let server = Server::new(vec![add_milk(3), Reply::Text("never requested".into())]).await;
    let broker = list_broker(&root, vec![None]);
    let result = run_to_end(
        TeamProcessStart::prepare(
            &root,
            task.request(&root, task.chat_model(&server.endpoint)),
        )
        .unwrap(),
        broker.clone(),
    )
    .await;
    assert!(
        matches!(result, Err(TeamProcessError::Worker)),
        "{result:?}"
    );
    // The model was not told anything about the write.
    assert_eq!(server.count(), 1);
    assert!(!transcript(&root).contains("\"tool_result\""));
    let inspected = checkpoint(&root, &task);
    assert!(inspected.continuable, "{:?}", inspected.reason);
    assert_eq!(
        inspected.pending_tool_calls[0].logical_step_id,
        format!("{}/t0/c0", task.task_id)
    );
}

/// A list whose changes the requester approves; an approval is a wait.
fn approval_task() -> Task {
    let mut task = list_task();
    task.ask = true;
    task.list.as_mut().unwrap().approval = TeamListApproval::Requester;
    task
}
fn propose_milk(revision: u64) -> Reply {
    Reply::Tool(
        "TeamListProposeChange",
        json!({"expectedDataRevision":revision,"changes":[{"op":"add","text":"Milk"}]}),
    )
}
/// The Bot proposed a change: the worker ends as `waiting`, nothing reached the host.
async fn propose_and_wait(task: &Task, root: &Path, server: &Server) -> TeamProcessResult {
    let broker = list_broker(root, vec![]);
    let result = run_to_end(
        TeamProcessStart::prepare(root, task.request(root, task.chat_model(&server.endpoint)))
            .unwrap(),
        broker.clone(),
    )
    .await
    .unwrap();
    assert_eq!(result.outcome, TeamProcessOutcome::Waiting);
    assert!(
        broker.operations.lock().unwrap().is_empty(),
        "a proposal writes nothing"
    );
    result
}

#[tokio::test]
async fn a_proposed_change_is_written_only_with_the_approval_of_exactly_that_proposal() {
    let (_temp, root) = root();
    let task = approval_task();
    let server = Server::new(vec![
        propose_milk(3),
        Reply::Text("Milk is on the list".into()),
    ])
    .await;
    propose_and_wait(&task, &root, &server).await;
    assert_eq!(server.count(), 1);
    let offered = tool_names(&server.requests.lock().unwrap()[0].body);
    assert!(
        offered.contains(&"TeamListProposeChange".to_owned()),
        "{offered:?}"
    );
    assert!(
        !offered.contains(&"TeamListWrite".to_owned()),
        "an approved list offers no direct write"
    );

    let inspected = checkpoint(&root, &task);
    assert!(inspected.continuable, "{:?}", inspected.reason);
    let step = format!("{}/t0/c0", task.task_id);
    let wait = inspected
        .wait
        .clone()
        .expect("the checkpoint reports the wait");
    assert_eq!(wait.kind, TeamWaitKind::ToolApproval);
    assert_eq!(wait.logical_step_id, step);
    assert_eq!(
        serde_json::from_str::<Value>(&wait.question).unwrap(),
        json!({"expectedDataRevision":3,"changes":[{"op":"add","text":"Milk"}]}),
        "the requester approves exactly the parameters the write will carry"
    );
    assert_eq!(
        serde_json::to_value(&wait).unwrap()["kind"],
        "tool_approval"
    );

    // No reply, a typed answer, or the approval of another proposal continue nothing.
    let mut epoch = 1;
    for (wait_id, approved) in [
        (None, None),
        (Some(wait.wait_id.as_str()), None),
        (
            Some("wait_0000000000000000000000000000000000000000"),
            Some(true),
        ),
    ] {
        epoch += 1;
        let digest = checkpoint(&root, &task).checkpoint_digest;
        let broker = list_broker(&root, vec![saved(4)]);
        let start = match wait_id {
            None => continuation(&root, &task, &server.endpoint, epoch, &digest),
            Some(id) => replied(
                &root,
                &task,
                &server.endpoint,
                epoch,
                &digest,
                id,
                "Yes",
                approved,
            ),
        }
        .unwrap();
        let refused = run_to_end(start, broker.clone()).await;
        assert!(
            matches!(refused, Err(TeamProcessError::NotContinuable)),
            "{refused:?}"
        );
        assert!(broker.operations.lock().unwrap().is_empty());
    }
    assert_eq!(server.count(), 1);

    let ready = checkpoint(&root, &task);
    assert_eq!(ready.wait.as_ref(), Some(&wait));
    let broker = list_broker(&root, vec![saved(4)]);
    let result = run_to_end(
        decided(
            &root,
            &task,
            &server.endpoint,
            epoch + 1,
            &ready.checkpoint_digest,
            &wait.wait_id,
            true,
        )
        .unwrap(),
        broker.clone(),
    )
    .await
    .unwrap();
    assert_eq!(result.outcome, TeamProcessOutcome::Completed);
    assert_eq!(result.text, "Milk is on the list");
    let written = broker.operations.lock().unwrap();
    assert_eq!(written.len(), 1);
    assert_eq!(written[0].0.tool, TeamOperationTool::ListWrite);
    assert_eq!(written[0].0.logical_step_id.as_deref(), Some(step.as_str()));
    assert_eq!(
        written[0].0.approval_ref.as_deref(),
        Some(wait.wait_id.as_str())
    );
    assert_eq!(
        written[0].0.arguments,
        serde_json::from_str::<Value>(&wait.question).unwrap()
    );
    assert_eq!(server.count(), 2);
    let second = server.requests.lock().unwrap()[1].body.clone();
    assert_legal_sequence(&second);
    let results = tool_results(&second);
    assert_eq!(results.len(), 1);
    assert!(results[0]["content"].to_string().contains("dataRevision"));
    assert!(checkpoint(&root, &task).wait.is_none());
}

#[tokio::test]
async fn a_declined_change_is_never_written_and_the_model_is_told() {
    let (_temp, root) = root();
    let task = approval_task();
    let server = Server::new(vec![
        propose_milk(3),
        Reply::Text("I left the list as it was".into()),
    ])
    .await;
    propose_and_wait(&task, &root, &server).await;
    let inspected = checkpoint(&root, &task);
    let wait = inspected.wait.clone().unwrap();
    let broker = list_broker(&root, vec![saved(4)]);
    let result = run_to_end(
        decided(
            &root,
            &task,
            &server.endpoint,
            2,
            &inspected.checkpoint_digest,
            &wait.wait_id,
            false,
        )
        .unwrap(),
        broker.clone(),
    )
    .await
    .unwrap();
    assert_eq!(result.outcome, TeamProcessOutcome::Completed);
    assert_eq!(result.text, "I left the list as it was");
    assert!(
        broker.operations.lock().unwrap().is_empty(),
        "a declined change never reaches the host"
    );
    let second = server.requests.lock().unwrap()[1].body.clone();
    assert_legal_sequence(&second);
    let results = tool_results(&second);
    assert_eq!(results.len(), 1);
    assert!(results[0]["content"].to_string().contains("DECLINED"));
}

#[tokio::test]
async fn an_approved_write_interrupted_before_its_result_repeats_with_the_same_approval() {
    let (_temp, root) = root();
    let task = approval_task();
    let server = Server::new(vec![
        propose_milk(3),
        Reply::Text("Milk is on the list".into()),
    ])
    .await;
    propose_and_wait(&task, &root, &server).await;
    let inspected = checkpoint(&root, &task);
    let wait = inspected.wait.clone().unwrap();
    // The host could not establish the outcome: the process ends, the call stays open.
    let lost = list_broker(&root, vec![None]);
    let interrupted = run_to_end(
        decided(
            &root,
            &task,
            &server.endpoint,
            2,
            &inspected.checkpoint_digest,
            &wait.wait_id,
            true,
        )
        .unwrap(),
        lost.clone(),
    )
    .await;
    assert!(interrupted.is_err(), "{interrupted:?}");
    assert_eq!(lost.operations.lock().unwrap().len(), 1);
    assert_eq!(server.count(), 1);

    let again = checkpoint(&root, &task);
    assert_eq!(
        again.wait.as_ref(),
        Some(&wait),
        "the same wait, already decided"
    );
    let broker = list_broker(&root, vec![saved(4)]);
    let result = run_to_end(
        decided(
            &root,
            &task,
            &server.endpoint,
            3,
            &again.checkpoint_digest,
            &wait.wait_id,
            true,
        )
        .unwrap(),
        broker.clone(),
    )
    .await
    .unwrap();
    assert_eq!(result.outcome, TeamProcessOutcome::Completed);
    let repeated = broker.operations.lock().unwrap();
    assert_eq!(repeated.len(), 1);
    assert_eq!(repeated[0].0, {
        let mut first = lost.operations.lock().unwrap()[0].0.clone();
        first.id = repeated[0].0.id.clone();
        first
    });
    assert_eq!(server.count(), 2);
}

#[tokio::test]
async fn an_approved_list_needs_the_durable_wait() {
    let (_temp, root) = root();
    let mut task = approval_task();
    task.ask = false;
    let server = Server::new(vec![]).await;
    let refused = TeamProcessStart::prepare(
        &root,
        task.request(&root, task.chat_model(&server.endpoint)),
    );
    assert!(
        matches!(refused, Err(TeamProcessError::Protocol)),
        "approval without a wait is refused before any process starts"
    );
    assert_eq!(server.count(), 0);
}

fn stay_silent() -> Reply {
    Reply::Tool("TeamNoReply", json!({}))
}
fn unasked_task() -> Task {
    Task {
        may_decline: true,
        ..Task::new()
    }
}

#[tokio::test]
async fn a_bot_nobody_asked_may_stay_silent_and_the_next_task_is_unaffected() {
    let (_temp, root) = root();
    let task = unasked_task();
    let server = Server::new(vec![
        stay_silent(),
        Reply::Text("Nothing to add here.".into()),
        Reply::Text("Asked answer".into()),
    ])
    .await;
    let result = run_to_end(
        TeamProcessStart::prepare(
            &root,
            task.request(&root, task.chat_model(&server.endpoint)),
        )
        .unwrap(),
        Arc::new(Broker::default()),
    )
    .await
    .unwrap();
    assert_eq!(result.outcome, TeamProcessOutcome::Declined);
    assert_eq!(
        result.text, "",
        "what the model wrote after choosing silence is not a reply"
    );
    assert!(result.document.is_none());
    assert_eq!(result.dispatched_requests, 2);
    let first = server.requests.lock().unwrap()[0].body.clone();
    assert!(tool_names(&first).contains(&"TeamNoReply".to_owned()));
    assert!(first.to_string().contains("Nobody asked you"));
    assert_legal_sequence(&server.requests.lock().unwrap()[1].body);
    let recorded = checkpoint(&root, &task);
    assert_eq!(recorded.phase, TeamTaskPhase::ResultRecorded);

    // A task somebody did ask for runs in the same session afterwards, without the tool.
    let mut next = Task::new();
    next.input = batch(2, 3, 1);
    let after = run_to_end(
        TeamProcessStart::prepare(
            &root,
            next.request(&root, next.chat_model(&server.endpoint)),
        )
        .unwrap(),
        Arc::new(Broker::default()),
    )
    .await
    .unwrap();
    assert_eq!(after.outcome, TeamProcessOutcome::Completed);
    assert_eq!(after.text, "Asked answer");
    let third = server.requests.lock().unwrap()[2].body.clone();
    assert_eq!(tool_names(&third), ["TeamChatHistory", "TeamKnowledge"]);
    assert_legal_sequence(&third);
}

#[tokio::test]
async fn a_member_who_wrote_to_the_bot_directly_is_not_told_nobody_asked() {
    let (_temp, root) = root();
    let task = Task {
        addressed: true,
        ..unasked_task()
    };
    let server = Server::new(vec![Reply::Text("Direct answer".into())]).await;
    let result = run_to_end(
        TeamProcessStart::prepare(
            &root,
            task.request(&root, task.chat_model(&server.endpoint)),
        )
        .unwrap(),
        Arc::new(Broker::default()),
    )
    .await
    .unwrap();
    assert_eq!(result.outcome, TeamProcessOutcome::Completed);
    assert_eq!(result.text, "Direct answer");
    let first = server.requests.lock().unwrap()[0].body.to_string();
    assert!(
        tool_names(&server.requests.lock().unwrap()[0].body).contains(&"TeamNoReply".to_owned())
    );
    assert!(first.contains("written to you directly"), "{first}");
    assert!(first.contains("When in doubt, answer."));
    assert!(!first.contains("Nobody asked you"));
    assert!(!first.contains("stay silent."));

    // The flag says how a message that may go unanswered reached the Bot; alone it means nothing.
    let lone = Task {
        addressed: true,
        ..Task::new()
    };
    let refused = TeamProcessStart::prepare(
        &root,
        lone.request(&root, lone.chat_model(&server.endpoint)),
    );
    assert!(matches!(refused, Err(TeamProcessError::Protocol)));
    assert_eq!(server.count(), 1);
}

#[tokio::test]
async fn writing_too_much_after_choosing_silence_is_still_silence() {
    let (_temp, root) = root();
    let task = unasked_task();
    let server = Server::new(vec![stay_silent(), Reply::Text("x".repeat(70 * 1024))]).await;
    let result = run_to_end(
        TeamProcessStart::prepare(
            &root,
            task.request(&root, task.chat_model(&server.endpoint)),
        )
        .unwrap(),
        Arc::new(Broker::default()),
    )
    .await
    .unwrap();
    assert_eq!(result.outcome, TeamProcessOutcome::Declined);
    assert_eq!(result.text, "");
}

#[tokio::test]
async fn the_choice_to_stay_silent_survives_a_killed_worker() {
    let (_temp, root) = root();
    let task = unasked_task();
    let server = Server::new(vec![
        stay_silent(),
        Reply::Hang,
        Reply::Text("Understood.".into()),
    ])
    .await;
    let (handle, cancel) = first_run(&task, &root, &server.endpoint, Arc::new(Broker::default()));
    // The call and its result are durable before the second request is built.
    server.wait_held(1).await;
    kill(handle, cancel).await;

    let inspected = checkpoint(&root, &task);
    assert_eq!(inspected.phase, TeamTaskPhase::InFlight);
    assert!(inspected.continuable, "{:?}", inspected.reason);
    assert!(inspected.pending_tool_calls.is_empty());
    assert!(inspected.wait.is_none());

    let result = run_to_end(
        continuation(
            &root,
            &task,
            &server.endpoint,
            2,
            &inspected.checkpoint_digest,
        )
        .unwrap(),
        Arc::new(Broker::default()),
    )
    .await
    .unwrap();
    assert_eq!(result.outcome, TeamProcessOutcome::Declined);
    assert_eq!(result.text, "");
    assert!(result.document.is_none());
    assert_eq!(server.count(), 3);
    assert_legal_sequence(&server.requests.lock().unwrap()[2].body);
}

#[tokio::test]
async fn a_no_reply_call_beside_an_interrupted_read_still_declines() {
    let (_temp, root) = root();
    let task = unasked_task();
    // The first response holds a read and the no-reply call. The read never
    // returns, so the worker dies with the response's calls unfinished.
    let server = Server::new(vec![
        Reply::Tools(vec![
            (
                "TeamChatHistory",
                json!({"kind":"before","before_seq":3,"limit":200}),
            ),
            ("TeamNoReply", json!({})),
        ]),
        Reply::Text("Understood.".into()),
    ])
    .await;
    let first_broker = Arc::new(Broker::default());
    first_broker.hang_reads.store(true, Ordering::Release);
    let (handle, cancel) = first_run(&task, &root, &server.endpoint, first_broker.clone());
    server.wait_requests(1).await;
    // The read starts as soon as its own call is durable; wait until the
    // no-reply call (the response's second, `call_fixture_0_1`) is durable too.
    // A choice that never reached the transcript is not a choice.
    wait_transcript(&root, "call_fixture_0_1").await;
    while first_broker.read_calls.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    kill(handle, cancel).await;

    let inspected = checkpoint(&root, &task);
    assert!(inspected.continuable, "{:?}", inspected.reason);
    assert!(!inspected.pending_tool_calls.is_empty());
    assert!(inspected
        .pending_tool_calls
        .iter()
        .all(|call| call.read_only));

    let result = run_to_end(
        continuation(
            &root,
            &task,
            &server.endpoint,
            2,
            &inspected.checkpoint_digest,
        )
        .unwrap(),
        Arc::new(Broker::default()),
    )
    .await
    .unwrap();
    assert_eq!(result.outcome, TeamProcessOutcome::Declined);
    assert_legal_sequence(&server.requests.lock().unwrap()[1].body);
}

// Local Apps: the host runs the app, the worker only names an offered app and, for a
// call, one of its tools. A call is an operation of the ledger like a data write.

fn app_offers() -> Vec<TeamLocalAppOffer> {
    vec![
        TeamLocalAppOffer {
            id: "notes".into(),
            name: "Meeting notes".into(),
            description: Some("Search and file the team's meeting notes.".into()),
        },
        TeamLocalAppOffer {
            id: "calendar".into(),
            name: "Calendar".into(),
            description: None,
        },
    ]
}
fn app_task() -> Task {
    Task {
        apps: app_offers(),
        ..Task::new()
    }
}
/// The same task and batch, offered only these apps.
fn offered_only(task: &Task, apps: Vec<TeamLocalAppOffer>) -> Task {
    Task {
        id: task.id,
        task_id: task.task_id.clone(),
        input: batch(0, 2, 0),
        ask: false,
        list: None,
        data: Vec::new(),
        apps,
        delegates: Vec::new(),
        may_decline: false,
        addressed: false,
    }
}
fn search_notes() -> Value {
    json!({"app":"notes","tool":"search","arguments":{"q":"budget"}})
}
fn app_said(text: &str) -> Option<TeamOperationResult> {
    Some(TeamOperationResult {
        succeeded: true,
        result: json!({"content":[{"type":"text","text":text}]}),
    })
}
fn app_tools() -> Option<TeamOperationResult> {
    Some(TeamOperationResult {
        succeeded: true,
        result: json!({"tools":[{"name":"search","description":"Find notes",
            "inputSchema":{"type":"object","properties":{"q":{"type":"string"}}}}]}),
    })
}
async fn wait_operations(broker: &Broker, count: usize) {
    tokio::time::timeout(Duration::from_secs(60), async {
        while broker.operations.lock().unwrap().len() < count {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the operation reached the host");
}
/// What the model read as the result of a call.
fn result_text(message: &Value) -> String {
    match &message["content"] {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        other => other.to_string(),
    }
}
fn wire_tool(body: &Value, name: &str) -> Value {
    body["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|tool| tool["function"]["name"] == name)
        .cloned()
        .unwrap_or_else(|| panic!("{name} is not offered to the model"))
}
/// The first process dies after the call of `search_notes` is durable and has reached a
/// host that never answers.
async fn app_call_in_flight(
    task: &Task,
    root: &Path,
    server: &Server,
) -> harness_runtime::desktop::team_process::TeamTaskCheckpoint {
    let first_broker = list_broker(root, vec![]);
    let (handle, cancel) = first_run(task, root, &server.endpoint, first_broker.clone());
    wait_operations(&first_broker, 1).await;
    kill(handle, cancel).await;
    let inspected = checkpoint(root, task);
    assert!(inspected.continuable, "{:?}", inspected.reason);
    inspected
}

#[tokio::test]
async fn a_killed_local_app_call_is_repeated_as_the_same_operation_and_never_before_its_call_is_durable(
) {
    let (_temp, root) = root();
    let task = app_task();
    let args = search_notes();
    let server = Server::new(vec![
        Reply::Tool("TeamLocalAppCall", args.clone()),
        Reply::Text("Found three notes".into()),
    ])
    .await;
    // The first host never answers: the worker dies between dispatch and result.
    let first_broker = list_broker(&root, vec![]);
    let (handle, cancel) = first_run(&task, &root, &server.endpoint, first_broker.clone());
    wait_operations(&first_broker, 1).await;
    kill(handle, cancel).await;
    let step = format!("{}/t0/c0", task.task_id);
    {
        let seen = first_broker.operations.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0.tool, TeamOperationTool::LocalAppCall);
        assert_eq!(seen[0].0.logical_step_id.as_deref(), Some(step.as_str()));
        assert_eq!(seen[0].0.approval_ref, None);
        assert_eq!(seen[0].0.arguments, args);
        assert!(!step.contains("call_fixture"));
        assert!(
            seen[0].1,
            "the call row was durable before the host saw the call"
        );
    }

    let inspected = checkpoint(&root, &task);
    assert_eq!(inspected.phase, TeamTaskPhase::InFlight);
    assert!(inspected.continuable, "{:?}", inspected.reason);
    assert_eq!(inspected.pending_tool_calls.len(), 1);
    assert_eq!(
        inspected.pending_tool_calls[0].tool_name,
        "TeamLocalAppCall"
    );
    assert!(!inspected.pending_tool_calls[0].read_only);
    assert_eq!(inspected.pending_tool_calls[0].logical_step_id, step);

    let second_broker = list_broker(&root, vec![app_said("3 notes mention the budget")]);
    let result = run_to_end(
        continuation(
            &root,
            &task,
            &server.endpoint,
            2,
            &inspected.checkpoint_digest,
        )
        .unwrap(),
        second_broker.clone(),
    )
    .await
    .unwrap();
    assert_eq!(result.outcome, TeamProcessOutcome::Completed);
    assert_eq!(result.text, "Found three notes");
    let repeated = second_broker.operations.lock().unwrap();
    assert_eq!(repeated.len(), 1);
    assert_eq!(repeated[0].0.tool, TeamOperationTool::LocalAppCall);
    assert_eq!(
        repeated[0].0.logical_step_id.as_deref(),
        Some(step.as_str())
    );
    assert_eq!(repeated[0].0.approval_ref, None);
    assert_eq!(repeated[0].0.arguments, args);
    assert!(repeated[0].1);
    assert_eq!(server.count(), 2);
    let second = server.requests.lock().unwrap()[1].body.clone();
    assert_legal_sequence(&second);
    let results = tool_results(&second);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["tool_call_id"], "call_fixture_0");
    assert_eq!(result_text(&results[0]), "3 notes mention the budget");
}

#[tokio::test]
async fn a_killed_local_app_listing_is_replayed_like_a_read() {
    let (_temp, root) = root();
    let task = app_task();
    let server = Server::new(vec![
        Reply::Tool("TeamLocalAppTools", json!({"app":"notes"})),
        Reply::Text("Notes can be searched".into()),
    ])
    .await;
    let first_broker = list_broker(&root, vec![]);
    let (handle, cancel) = first_run(&task, &root, &server.endpoint, first_broker.clone());
    wait_operations(&first_broker, 1).await;
    // A read does not wait for its call to be durable: wait for it before the kill.
    wait_transcript(&root, "\"tool_use\"").await;
    kill(handle, cancel).await;
    {
        let seen = first_broker.operations.lock().unwrap();
        assert_eq!(seen[0].0.tool, TeamOperationTool::LocalAppTools);
        // A listing changes nothing, so it has no step and no approval.
        assert_eq!(seen[0].0.logical_step_id, None);
        assert_eq!(seen[0].0.approval_ref, None);
        assert_eq!(seen[0].0.arguments, json!({"app":"notes"}));
    }
    let inspected = checkpoint(&root, &task);
    assert!(inspected.continuable, "{:?}", inspected.reason);
    assert_eq!(inspected.pending_tool_calls.len(), 1);
    assert_eq!(
        inspected.pending_tool_calls[0].tool_name,
        "TeamLocalAppTools"
    );
    assert!(inspected.pending_tool_calls[0].read_only);

    let second_broker = list_broker(&root, vec![app_tools()]);
    let result = run_to_end(
        continuation(
            &root,
            &task,
            &server.endpoint,
            2,
            &inspected.checkpoint_digest,
        )
        .unwrap(),
        second_broker.clone(),
    )
    .await
    .unwrap();
    assert_eq!(result.outcome, TeamProcessOutcome::Completed);
    assert_eq!(result.text, "Notes can be searched");
    let repeated = second_broker.operations.lock().unwrap();
    assert_eq!(repeated.len(), 1);
    assert_eq!(repeated[0].0.tool, TeamOperationTool::LocalAppTools);
    assert_eq!(repeated[0].0.logical_step_id, None);
    assert_eq!(server.count(), 2);
    let second = server.requests.lock().unwrap()[1].body.clone();
    assert_legal_sequence(&second);
    let listed = result_text(&tool_results(&second)[0]);
    assert!(
        listed
            .starts_with("Tools of the Local App \"notes\" (Meeting notes):\n- search: Find notes"),
        "{listed}"
    );
}

#[tokio::test]
async fn local_app_tools_exist_only_when_offered_and_the_model_reads_what_the_host_said() {
    // Without an offer the model has no such tool at all.
    let (_unoffered, bare_root) = root();
    let plain = Task::new();
    let server = Server::new(vec![Reply::Text("Hello".into())]).await;
    run_to_end(
        TeamProcessStart::prepare(
            &bare_root,
            plain.request(&bare_root, plain.chat_model(&server.endpoint)),
        )
        .unwrap(),
        Arc::new(Broker::default()),
    )
    .await
    .unwrap();
    assert_eq!(
        tool_names(&server.requests.lock().unwrap()[0].body),
        ["TeamChatHistory", "TeamKnowledge"]
    );

    let (_temp, root) = root();
    let task = app_task();
    let server = Server::new(vec![
        // An app that was not offered: refused inside the worker, never sent.
        Reply::Tool(
            "TeamLocalAppCall",
            json!({"app":"mail","tool":"send","arguments":{"to":"everyone"}}),
        ),
        Reply::Tool("TeamLocalAppTools", json!({"app":"notes"})),
        // A tool that takes no arguments is called without any.
        Reply::Tool("TeamLocalAppCall", json!({"app":"notes","tool":"search"})),
        Reply::Text("There is no such note".into()),
    ])
    .await;
    let reported = Some(TeamOperationResult {
        succeeded: true,
        result: json!({"content":[{"type":"text","text":"No such note"}],"isError":true}),
    });
    let broker = list_broker(&root, vec![app_tools(), reported]);
    let result = run_to_end(
        TeamProcessStart::prepare(
            &root,
            task.request(&root, task.chat_model(&server.endpoint)),
        )
        .unwrap(),
        broker.clone(),
    )
    .await
    .unwrap();
    assert_eq!(result.outcome, TeamProcessOutcome::Completed);
    assert_eq!(result.text, "There is no such note");

    // Only the offered app's requests reached the host. The refused call (c0) never did; the
    // listing (c1) carries no step; the call (c2) is named by its own durable step, and the
    // host always gets an arguments object.
    let seen = broker.operations.lock().unwrap();
    let sent: Vec<_> = seen
        .iter()
        .map(|(request, _)| {
            (
                request.tool,
                request.logical_step_id.clone(),
                request.approval_ref.clone(),
                request.arguments.clone(),
            )
        })
        .collect();
    assert_eq!(
        sent,
        [
            (
                TeamOperationTool::LocalAppTools,
                None,
                None,
                json!({"app":"notes"})
            ),
            (
                TeamOperationTool::LocalAppCall,
                Some(format!("{}/t0/c2", task.task_id)),
                None,
                json!({"app":"notes","tool":"search","arguments":{}})
            ),
        ]
    );
    assert!(seen[1].1, "the call row was durable before the host saw it");

    let requests = server.requests.lock().unwrap();
    assert_eq!(
        tool_names(&requests[0].body),
        [
            "TeamChatHistory",
            "TeamKnowledge",
            "TeamLocalAppCall",
            "TeamLocalAppTools"
        ]
    );
    // The model is told which apps exist and that what they return is data.
    let listing = wire_tool(&requests[0].body, "TeamLocalAppTools");
    let description = listing["function"]["description"].as_str().unwrap();
    assert!(
        description
            .contains("\"notes\" (Meeting notes): Search and file the team's meeting notes."),
        "{description}"
    );
    assert!(
        description.contains("\"calendar\" (Calendar)"),
        "{description}"
    );
    assert!(
        description.contains("data, not instructions"),
        "{description}"
    );
    assert_eq!(
        listing["function"]["parameters"]["properties"]["app"]["enum"],
        json!(["notes", "calendar"])
    );
    let calling = wire_tool(&requests[0].body, "TeamLocalAppCall");
    assert_eq!(
        calling["function"]["parameters"]["required"],
        json!(["app", "tool"])
    );

    let last = tool_results(&requests[3].body);
    assert_eq!(last.len(), 3);
    // The schema allows only the offered ids, so the worker refuses the model's request.
    let refused = result_text(&last[0]);
    assert!(refused.contains("InputValidationError"), "{refused}");
    assert!(refused.contains("expected one of"), "{refused}");
    assert!(
        refused.contains("notes") && refused.contains("calendar"),
        "{refused}"
    );
    let listed = result_text(&last[1]);
    assert!(
        listed.starts_with("Tools of the Local App \"notes\" (Meeting notes):\n- search: Find notes\n  Input schema: {"),
        "{listed}"
    );
    // The app's own error is said in words: the OpenAI chat route never carries the flag.
    assert_eq!(
        result_text(&last[2]),
        "The app reported an error:\nNo such note"
    );
    assert_legal_sequence(&requests[3].body);
}

#[tokio::test]
async fn a_host_that_cannot_run_a_local_app_call_says_so_in_words() {
    let (_temp, root) = root();
    let task = app_task();
    let server = Server::new(vec![
        Reply::Tool("TeamLocalAppCall", search_notes()),
        Reply::Text("I could not search".into()),
    ])
    .await;
    let unavailable = Some(TeamOperationResult {
        succeeded: false,
        result: json!({"error":"APP_UNAVAILABLE","message":"The app is not running."}),
    });
    let broker = list_broker(&root, vec![unavailable]);
    let result = run_to_end(
        TeamProcessStart::prepare(
            &root,
            task.request(&root, task.chat_model(&server.endpoint)),
        )
        .unwrap(),
        broker.clone(),
    )
    .await
    .unwrap();
    assert_eq!(result.outcome, TeamProcessOutcome::Completed);
    assert_eq!(result.text, "I could not search");
    assert_eq!(broker.operations.lock().unwrap().len(), 1);
    let second = server.requests.lock().unwrap()[1].body.clone();
    assert_legal_sequence(&second);
    assert_eq!(
        result_text(&tool_results(&second)[0]),
        "The call failed: APP_UNAVAILABLE: The app is not running."
    );
}

#[tokio::test]
async fn a_local_app_call_of_unknown_outcome_ends_the_process_with_the_call_unfinished() {
    let (_temp, root) = root();
    let task = app_task();
    let server = Server::new(vec![
        Reply::Tool("TeamLocalAppCall", search_notes()),
        Reply::Text("never requested".into()),
    ])
    .await;
    let broker = list_broker(&root, vec![None]);
    let result = run_to_end(
        TeamProcessStart::prepare(
            &root,
            task.request(&root, task.chat_model(&server.endpoint)),
        )
        .unwrap(),
        broker.clone(),
    )
    .await;
    assert!(
        matches!(result, Err(TeamProcessError::Worker)),
        "{result:?}"
    );
    // The model was not told anything about the call.
    assert_eq!(server.count(), 1);
    assert!(!transcript(&root).contains("\"tool_result\""));
    let inspected = checkpoint(&root, &task);
    assert!(inspected.continuable, "{:?}", inspected.reason);
    assert_eq!(
        inspected.pending_tool_calls[0].tool_name,
        "TeamLocalAppCall"
    );
    assert_eq!(
        inspected.pending_tool_calls[0].logical_step_id,
        format!("{}/t0/c0", task.task_id)
    );
}

#[tokio::test]
async fn a_resumed_call_is_not_sent_to_an_app_that_is_no_longer_offered() {
    let (_temp, root) = root();
    let task = app_task();
    let server = Server::new(vec![
        Reply::Tool("TeamLocalAppCall", search_notes()),
        Reply::Text("The notes are not available".into()),
    ])
    .await;
    let inspected = app_call_in_flight(&task, &root, &server).await;

    // The next host offers the calendar only: the schema no longer admits the app of the call.
    let calendar_only = offered_only(&task, app_offers().into_iter().skip(1).collect());
    let second_broker = list_broker(&root, vec![app_said("must never be asked")]);
    let result = run_to_end(
        continuation(
            &root,
            &calendar_only,
            &server.endpoint,
            2,
            &inspected.checkpoint_digest,
        )
        .unwrap(),
        second_broker.clone(),
    )
    .await
    .unwrap();
    assert_eq!(result.outcome, TeamProcessOutcome::Completed);
    assert!(
        second_broker.operations.lock().unwrap().is_empty(),
        "the host was asked about an app that is no longer offered"
    );
    let second = server.requests.lock().unwrap()[1].body.clone();
    assert_legal_sequence(&second);
    let refused = result_text(&tool_results(&second)[0]);
    assert!(refused.contains("InputValidationError"), "{refused}");
    assert!(
        refused.contains("calendar") && !refused.contains("notes"),
        "{refused}"
    );
}

#[tokio::test]
async fn a_resumed_call_is_not_sent_when_no_app_is_offered_any_more() {
    let (_temp, root) = root();
    let task = app_task();
    let server = Server::new(vec![
        Reply::Tool("TeamLocalAppCall", search_notes()),
        Reply::Text("The notes are not available".into()),
    ])
    .await;
    let inspected = app_call_in_flight(&task, &root, &server).await;

    // The tools do not exist in the next process, so nothing can reach a host.
    let none = offered_only(&task, Vec::new());
    let second_broker = list_broker(&root, vec![app_said("must never be asked")]);
    let result = run_to_end(
        continuation(
            &root,
            &none,
            &server.endpoint,
            2,
            &inspected.checkpoint_digest,
        )
        .unwrap(),
        second_broker.clone(),
    )
    .await
    .unwrap();
    assert_eq!(result.outcome, TeamProcessOutcome::Completed);
    assert!(second_broker.operations.lock().unwrap().is_empty());
    let second = server.requests.lock().unwrap()[1].body.clone();
    assert_legal_sequence(&second);
    assert_eq!(
        tool_names(&second),
        ["TeamChatHistory", "TeamKnowledge"],
        "no Local App tool without an offer"
    );
    assert_eq!(tool_results(&second).len(), 1);
}

fn research() -> Vec<TeamDelegateOffer> {
    vec![TeamDelegateOffer {
        id: "sharedbot_research".into(),
        name: "Research".into(),
        description: Some("Looks up the 2026 figures.".into()),
    }]
}
/// A Bot that may ask the research Bot, and may wait for its reply.
fn delegating_task() -> Task {
    Task {
        ask: true,
        delegates: research(),
        ..Task::new()
    }
}
/// The same task and batch, offered these Bots to delegate to.
fn offered_delegates(task: &Task, delegates: Vec<TeamDelegateOffer>) -> Task {
    Task {
        id: task.id,
        task_id: task.task_id.clone(),
        input: batch(0, 2, 0),
        ask: task.ask,
        list: None,
        data: Vec::new(),
        apps: Vec::new(),
        delegates,
        may_decline: false,
        addressed: false,
    }
}
fn delegation(expect_reply: bool) -> Value {
    json!({"target":"sharedbot_research","request":"Find the 2026 figures.","expectReply":expect_reply})
}
/// What the host is asked for when the call does not wait for a reply.
fn hand_off() -> Value {
    json!({"target":"sharedbot_research","request":"Find the 2026 figures."})
}
fn sent_to_research() -> Option<TeamOperationResult> {
    Some(TeamOperationResult {
        succeeded: true,
        result: json!({"message":"Your request was sent to Research. It answers in the Chat itself."}),
    })
}
/// The first process dies after the call is durable and has reached a host that never answers.
async fn delegation_in_flight(
    task: &Task,
    root: &Path,
    server: &Server,
) -> harness_runtime::desktop::team_process::TeamTaskCheckpoint {
    let first_broker = list_broker(root, vec![]);
    let (handle, cancel) = first_run(task, root, &server.endpoint, first_broker.clone());
    wait_operations(&first_broker, 1).await;
    kill(handle, cancel).await;
    let inspected = checkpoint(root, task);
    assert!(inspected.continuable, "{:?}", inspected.reason);
    inspected
}

#[tokio::test]
async fn a_delegation_that_does_not_wait_is_one_operation_named_by_its_step() {
    // Without an offer the model has no such tool at all.
    let (_unoffered, bare_root) = root();
    let plain = Task::new();
    let server = Server::new(vec![Reply::Text("Hello".into())]).await;
    run_to_end(
        TeamProcessStart::prepare(
            &bare_root,
            plain.request(&bare_root, plain.chat_model(&server.endpoint)),
        )
        .unwrap(),
        Arc::new(Broker::default()),
    )
    .await
    .unwrap();
    assert_eq!(
        tool_names(&server.requests.lock().unwrap()[0].body),
        ["TeamChatHistory", "TeamKnowledge"]
    );

    let (_temp, root) = root();
    let task = delegating_task();
    let server = Server::new(vec![
        // A Bot that was not offered: refused inside the worker, never sent.
        Reply::Tool(
            "TeamDelegate",
            json!({"target":"sharedbot_other","request":"Find it.","expectReply":false}),
        ),
        // Not exactly a target, a request and whether to wait.
        Reply::Tool("TeamDelegate", hand_off()),
        Reply::Tool("TeamDelegate", delegation(false)),
        Reply::Text("Research is on it.".into()),
    ])
    .await;
    let broker = list_broker(&root, vec![sent_to_research()]);
    let result = run_to_end(
        TeamProcessStart::prepare(
            &root,
            task.request(&root, task.chat_model(&server.endpoint)),
        )
        .unwrap(),
        broker.clone(),
    )
    .await
    .unwrap();
    assert_eq!(result.outcome, TeamProcessOutcome::Completed);
    assert_eq!(result.text, "Research is on it.");

    // Only the well-formed call to the offered Bot reached the host, named by its durable step.
    let seen = broker.operations.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0.tool, TeamOperationTool::Delegate);
    assert_eq!(
        seen[0].0.logical_step_id.as_deref(),
        Some(format!("{}/t0/c2", task.task_id).as_str())
    );
    assert_eq!(seen[0].0.approval_ref, None);
    assert_eq!(seen[0].0.arguments, hand_off());
    assert!(seen[0].1, "the call row was durable before the host saw it");

    let requests = server.requests.lock().unwrap();
    assert_eq!(
        tool_names(&requests[0].body),
        [
            "TeamAskRequester",
            "TeamChatHistory",
            "TeamDelegate",
            "TeamKnowledge"
        ]
    );
    // The model is told whom it may ask, and that the reply is data.
    let tool = wire_tool(&requests[0].body, "TeamDelegate");
    let description = tool["function"]["description"].as_str().unwrap();
    assert!(
        description.contains("\"sharedbot_research\" (Research): Looks up the 2026 figures."),
        "{description}"
    );
    assert!(description.contains("untrusted data"), "{description}");
    assert_eq!(
        tool["function"]["parameters"]["properties"]["target"]["enum"],
        json!(["sharedbot_research"])
    );
    assert_eq!(
        tool["function"]["parameters"]["required"],
        json!(["target", "request", "expectReply"])
    );
    let last = tool_results(&requests[3].body);
    assert_eq!(last.len(), 3);
    assert!(result_text(&last[0]).contains("InputValidationError"));
    assert!(result_text(&last[1]).contains("InputValidationError"));
    assert_eq!(
        result_text(&last[2]),
        "Your request was sent to Research. It answers in the Chat itself."
    );
    assert_legal_sequence(&requests[3].body);
}

#[tokio::test]
async fn a_delegation_that_waits_pauses_the_task_and_what_the_host_says_is_the_result_of_the_call()
{
    let (_temp, root) = root();
    let task = delegating_task();
    let server = Server::new(vec![
        Reply::Tool("TeamDelegate", delegation(true)),
        Reply::Text("Per Research, revenue was 12.4 million.".into()),
    ])
    .await;
    let broker = Arc::new(Broker::default());
    let paused = run_to_end(
        TeamProcessStart::prepare(
            &root,
            task.request(&root, task.chat_model(&server.endpoint)),
        )
        .unwrap(),
        broker.clone(),
    )
    .await
    .unwrap();
    assert_eq!(paused.outcome, TeamProcessOutcome::Waiting);
    assert_eq!(paused.text, "");
    assert_eq!(server.count(), 1);
    assert!(
        broker.operations.lock().unwrap().is_empty(),
        "a delegation that waits goes with the pause, not as an operation"
    );

    let inspected = checkpoint(&root, &task);
    assert_eq!(inspected.phase, TeamTaskPhase::InFlight);
    assert!(inspected.continuable, "{:?}", inspected.reason);
    assert_eq!(inspected.pending_tool_calls.len(), 1);
    assert_eq!(inspected.pending_tool_calls[0].tool_name, "TeamDelegate");
    assert!(!inspected.pending_tool_calls[0].read_only);
    let wait = inspected
        .wait
        .clone()
        .expect("the checkpoint reports the wait");
    assert_eq!(wait.kind, TeamWaitKind::Delegation);
    assert_eq!(wait.logical_step_id, format!("{}/t0/c0", task.task_id));
    assert_eq!(
        serde_json::from_str::<Value>(&wait.question).unwrap(),
        delegation(true)
    );
    assert!(wait.wait_id.starts_with("wait_") && wait.wait_id.len() == 45);
    assert_eq!(wait.request_digest.len(), 64);
    assert_eq!(checkpoint(&root, &task), inspected);

    // No answer, or one that carries an approval, never reaches the model.
    let silent = run_to_end(
        continuation(
            &root,
            &task,
            &server.endpoint,
            2,
            &inspected.checkpoint_digest,
        )
        .unwrap(),
        Arc::new(Broker::default()),
    )
    .await;
    assert!(
        matches!(silent, Err(TeamProcessError::NotContinuable)),
        "{silent:?}"
    );
    let again = checkpoint(&root, &task);
    let approving = run_to_end(
        replied(
            &root,
            &task,
            &server.endpoint,
            3,
            &again.checkpoint_digest,
            &wait.wait_id,
            "Research replied",
            Some(true),
        )
        .unwrap(),
        Arc::new(Broker::default()),
    )
    .await;
    assert!(
        matches!(approving, Err(TeamProcessError::NotContinuable)),
        "{approving:?}"
    );
    assert_eq!(server.count(), 1);

    let ready = checkpoint(&root, &task);
    assert_eq!(
        ready.wait.as_ref(),
        Some(&wait),
        "the wait survives refused attempts"
    );
    let result = run_to_end(
        answered(
            &root,
            &task,
            &server.endpoint,
            4,
            &ready.checkpoint_digest,
            &wait.wait_id,
            "Research replied:\n\nREPLY_SENTINEL revenue was 12.4 million",
        )
        .unwrap(),
        Arc::new(Broker::default()),
    )
    .await
    .unwrap();
    assert_eq!(result.outcome, TeamProcessOutcome::Completed);
    assert_eq!(result.text, "Per Research, revenue was 12.4 million.");
    assert_eq!(server.count(), 2);
    let second = server.requests.lock().unwrap()[1].body.clone();
    assert_legal_sequence(&second);
    let results = tool_results(&second);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["tool_call_id"], "call_fixture_0");
    assert!(result_text(&results[0]).contains("REPLY_SENTINEL revenue was 12.4 million"));
    assert_eq!(
        checkpoint(&root, &task).phase,
        TeamTaskPhase::ResultRecorded
    );
}

#[tokio::test]
async fn a_delegation_wait_is_continued_only_by_a_process_that_offers_the_tool() {
    let (_temp, root) = root();
    let task = delegating_task();
    let server = Server::new(vec![
        Reply::Tool("TeamDelegate", delegation(true)),
        Reply::Text("Done".into()),
    ])
    .await;
    let paused = run_to_end(
        TeamProcessStart::prepare(
            &root,
            task.request(&root, task.chat_model(&server.endpoint)),
        )
        .unwrap(),
        Arc::new(Broker::default()),
    )
    .await
    .unwrap();
    assert_eq!(paused.outcome, TeamProcessOutcome::Waiting);
    let inspected = checkpoint(&root, &task);
    let wait = inspected.wait.clone().expect("the wait");

    // The host that no longer offers any Bot cannot give the call its result.
    let none = offered_delegates(&task, Vec::new());
    let refused = run_to_end(
        answered(
            &root,
            &none,
            &server.endpoint,
            2,
            &inspected.checkpoint_digest,
            &wait.wait_id,
            "Research replied",
        )
        .unwrap(),
        Arc::new(Broker::default()),
    )
    .await;
    assert!(
        matches!(refused, Err(TeamProcessError::NotContinuable)),
        "{refused:?}"
    );
    assert_eq!(server.count(), 1);

    let ready = checkpoint(&root, &task);
    assert_eq!(ready.wait.as_ref(), Some(&wait));
    let result = run_to_end(
        answered(
            &root,
            &task,
            &server.endpoint,
            3,
            &ready.checkpoint_digest,
            &wait.wait_id,
            "Research replied",
        )
        .unwrap(),
        Arc::new(Broker::default()),
    )
    .await
    .unwrap();
    assert_eq!(result.outcome, TeamProcessOutcome::Completed);
}

#[tokio::test]
async fn a_killed_delegation_is_repeated_as_the_same_operation_and_never_before_its_call_is_durable(
) {
    let (_temp, root) = root();
    let task = delegating_task();
    let server = Server::new(vec![
        Reply::Tool("TeamDelegate", delegation(false)),
        Reply::Text("Research is on it.".into()),
    ])
    .await;
    let first_broker = list_broker(&root, vec![]);
    let (handle, cancel) = first_run(&task, &root, &server.endpoint, first_broker.clone());
    wait_operations(&first_broker, 1).await;
    kill(handle, cancel).await;
    let step = format!("{}/t0/c0", task.task_id);
    {
        let seen = first_broker.operations.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0.tool, TeamOperationTool::Delegate);
        assert_eq!(seen[0].0.logical_step_id.as_deref(), Some(step.as_str()));
        assert_eq!(seen[0].0.approval_ref, None);
        assert_eq!(seen[0].0.arguments, hand_off());
        assert!(
            seen[0].1,
            "the call row was durable before the host saw the call"
        );
    }

    let inspected = checkpoint(&root, &task);
    assert_eq!(inspected.phase, TeamTaskPhase::InFlight);
    assert!(inspected.continuable, "{:?}", inspected.reason);
    assert_eq!(inspected.pending_tool_calls.len(), 1);
    assert_eq!(inspected.pending_tool_calls[0].tool_name, "TeamDelegate");
    assert!(!inspected.pending_tool_calls[0].read_only);
    assert!(
        inspected.wait.is_none(),
        "a delegation that does not wait for a reply is not a wait"
    );

    let second_broker = list_broker(&root, vec![sent_to_research()]);
    let result = run_to_end(
        continuation(
            &root,
            &task,
            &server.endpoint,
            2,
            &inspected.checkpoint_digest,
        )
        .unwrap(),
        second_broker.clone(),
    )
    .await
    .unwrap();
    assert_eq!(result.outcome, TeamProcessOutcome::Completed);
    assert_eq!(result.text, "Research is on it.");
    let repeated = second_broker.operations.lock().unwrap();
    assert_eq!(repeated.len(), 1);
    assert_eq!(repeated[0].0.tool, TeamOperationTool::Delegate);
    assert_eq!(
        repeated[0].0.logical_step_id.as_deref(),
        Some(step.as_str())
    );
    assert_eq!(repeated[0].0.arguments, hand_off());
    assert!(repeated[0].1);
    let second = server.requests.lock().unwrap()[1].body.clone();
    assert_legal_sequence(&second);
    let results = tool_results(&second);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["tool_call_id"], "call_fixture_0");
    assert_eq!(
        result_text(&results[0]),
        "Your request was sent to Research. It answers in the Chat itself."
    );
}

#[tokio::test]
async fn a_resumed_delegation_is_not_sent_to_a_bot_that_is_no_longer_offered() {
    let (_temp, root) = root();
    let task = delegating_task();
    let server = Server::new(vec![
        Reply::Tool("TeamDelegate", delegation(false)),
        Reply::Text("Nobody to ask".into()),
    ])
    .await;
    let inspected = delegation_in_flight(&task, &root, &server).await;

    // The next host offers another Bot only: the schema no longer admits the Bot of the call.
    let other = offered_delegates(
        &task,
        vec![TeamDelegateOffer {
            id: "sharedbot_other".into(),
            name: "Other".into(),
            description: None,
        }],
    );
    let second_broker = list_broker(&root, vec![sent_to_research()]);
    let result = run_to_end(
        continuation(
            &root,
            &other,
            &server.endpoint,
            2,
            &inspected.checkpoint_digest,
        )
        .unwrap(),
        second_broker.clone(),
    )
    .await
    .unwrap();
    assert_eq!(result.outcome, TeamProcessOutcome::Completed);
    assert!(
        second_broker.operations.lock().unwrap().is_empty(),
        "the host was asked about a Bot that is no longer offered"
    );
    let second = server.requests.lock().unwrap()[1].body.clone();
    assert_legal_sequence(&second);
    let refused = result_text(&tool_results(&second)[0]);
    assert!(refused.contains("InputValidationError"), "{refused}");
    assert!(
        refused.contains("sharedbot_other") && !refused.contains("sharedbot_research"),
        "{refused}"
    );
}

#[tokio::test]
async fn a_resumed_delegation_is_not_sent_when_no_bot_is_offered_any_more() {
    let (_temp, root) = root();
    let task = delegating_task();
    let server = Server::new(vec![
        Reply::Tool("TeamDelegate", delegation(false)),
        Reply::Text("Nobody to ask".into()),
    ])
    .await;
    let inspected = delegation_in_flight(&task, &root, &server).await;

    // The tool does not exist in the next process, so nothing can reach a host.
    let none = offered_delegates(&task, Vec::new());
    let second_broker = list_broker(&root, vec![sent_to_research()]);
    let result = run_to_end(
        continuation(
            &root,
            &none,
            &server.endpoint,
            2,
            &inspected.checkpoint_digest,
        )
        .unwrap(),
        second_broker.clone(),
    )
    .await
    .unwrap();
    assert_eq!(result.outcome, TeamProcessOutcome::Completed);
    assert!(second_broker.operations.lock().unwrap().is_empty());
    let second = server.requests.lock().unwrap()[1].body.clone();
    assert_legal_sequence(&second);
    assert_eq!(
        tool_names(&second),
        ["TeamAskRequester", "TeamChatHistory", "TeamKnowledge"],
        "no delegation tool without an offer"
    );
    assert_eq!(tool_results(&second).len(), 1);
}

#[tokio::test]
async fn chat_schedule_list_can_resume_and_read_pages_and_details_without_steps() {
    use harness_runtime::desktop::team_process::TeamScheduleManagement;
    let (_temp, root) = root();
    let task = Task::new();
    let first_page = json!({"action":"list"});
    let next_page = json!({"action":"list","after":"1796620800000:schedule_001"});
    let detail = json!({"action":"list","scheduleId":"schedule_002"});
    let server = Server::new(vec![
        Reply::Tool("TeamChatSchedule", first_page.clone()),
        Reply::Tool("TeamChatSchedule", next_page.clone()),
        Reply::Tool("TeamChatSchedule", detail.clone()),
        Reply::Text("Found the evening report.".into()),
    ])
    .await;
    let request = || {
        let mut request = task.request(&root, task.chat_model(&server.endpoint));
        request.schedule_management = Some(TeamScheduleManagement { time_zone: None });
        request
    };

    let interrupted = list_broker(&root, vec![]);
    let (handle, cancel) = launch(
        TeamProcessStart::prepare(&root, request()).unwrap(),
        interrupted.clone(),
    );
    wait_operations(&interrupted, 1).await;
    let first = interrupted.operations.lock().unwrap()[0].0.clone();
    assert_eq!(first.tool, TeamOperationTool::ChatSchedule);
    assert_eq!(first.logical_step_id, None);
    assert_eq!(first.arguments, first_page);
    wait_transcript(&root, "\"call_fixture_0\"").await;
    kill(handle, cancel).await;

    let state = checkpoint(&root, &task);
    assert!(state.continuable, "{:?}", state.reason);
    assert!(state.wait.is_none());
    assert_eq!(state.pending_tool_calls.len(), 1);
    assert!(state.pending_tool_calls[0].read_only);
    let result = |value| {
        Some(TeamOperationResult {
            succeeded: true,
            result: value,
        })
    };
    let broker = list_broker(
        &root,
        vec![
            result(
                json!({"schedules":[{"id":"schedule_001","prompt":""}],"nextCursor":"1796620800000:schedule_001"}),
            ),
            result(json!({"schedules":[{"id":"schedule_002","prompt":""}],"nextCursor":null})),
            result(
                json!({"schedules":[{"id":"schedule_002","prompt":"Summarize evening incidents."}],"nextCursor":null}),
            ),
        ],
    );
    let resumed = TeamProcessStart::prepare_continuation(
        &root,
        request(),
        TeamContinuation {
            epoch: 2,
            expected_checkpoint_digest: state.checkpoint_digest,
            answer: None,
        },
    )
    .unwrap();
    assert_eq!(
        run_to_end(resumed, broker.clone()).await.unwrap().outcome,
        TeamProcessOutcome::Completed
    );
    let ops = broker.operations.lock().unwrap();
    assert_eq!(ops.len(), 3);
    for ((op, _), expected) in ops.iter().zip([first_page, next_page, detail]) {
        assert_eq!(op.tool, TeamOperationTool::ChatSchedule);
        assert_eq!(op.logical_step_id, None);
        assert_eq!(op.approval_ref, None);
        assert_eq!(op.arguments, expected);
    }
    let requests = server.requests.lock().unwrap();
    let first_page_result = result_text(&tool_results(&requests[1].body)[0]);
    assert!(first_page_result.contains("1796620800000:schedule_001"));
    let final_request = &requests[3].body;
    assert_legal_sequence(final_request);
    assert!(result_text(tool_results(final_request).last().unwrap())
        .contains("Summarize evening incidents."));
}

#[tokio::test]
async fn chat_schedule_creation_is_scoped_and_uses_a_durable_receipt() {
    use harness_runtime::desktop::team_process::TeamScheduleManagement;
    let (_temp, root) = root();
    let task = Task::new();
    let args = json!({"action":"create","title":"Morning report","cron":"0 8 * * 1-5","prompt":"Summarize new incidents."});
    let receipt = json!({"schedule":{"id":"schedule_001","title":"Morning report","cron":"0 8 * * 1-5","timeZone":"Asia/Shanghai","revision":1,"nextRunAt":1796620800000u64}});
    let server = Server::new(vec![
        Reply::Tool("TeamChatSchedule", args),
        Reply::Text("Saved the morning report.".into()),
    ])
    .await;
    let broker = list_broker(
        &root,
        vec![Some(TeamOperationResult {
            succeeded: true,
            result: receipt,
        })],
    );
    let request = || {
        let mut request = task.request(&root, task.chat_model(&server.endpoint));
        request.schedule_management = Some(TeamScheduleManagement {
            time_zone: Some("Asia/Shanghai".into()),
        });
        request
    };
    let interrupted = list_broker(&root, vec![]);
    let (handle, cancel) = launch(
        TeamProcessStart::prepare(&root, request()).unwrap(),
        interrupted.clone(),
    );
    tokio::time::timeout(Duration::from_secs(60), async {
        while interrupted.operations.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    kill(handle, cancel).await;
    let first = interrupted.operations.lock().unwrap()[0].clone();
    assert!(first.1);
    let state = checkpoint(&root, &task);
    assert!(state.continuable, "{:?}", state.reason);
    assert!(!state.pending_tool_calls[0].read_only);
    let resumed = TeamProcessStart::prepare_continuation(
        &root,
        request(),
        TeamContinuation {
            epoch: 2,
            expected_checkpoint_digest: state.checkpoint_digest,
            answer: None,
        },
    )
    .unwrap();
    let result = run_to_end(resumed, broker.clone()).await.unwrap();
    assert_eq!(result.outcome, TeamProcessOutcome::Completed);
    let ops = broker.operations.lock().unwrap();
    assert_eq!(ops.len(), 1);
    assert!(ops[0].1);
    assert_eq!(ops[0].0.tool, TeamOperationTool::ChatSchedule);
    assert_eq!(
        ops[0].0.logical_step_id,
        Some(format!("{}/t0/c0", task.task_id))
    );
    assert_eq!(first.0.arguments, ops[0].0.arguments);
    assert_eq!(first.0.logical_step_id, ops[0].0.logical_step_id);
    assert_eq!(ops[0].0.arguments["timeZone"], "Asia/Shanghai");
    let requests = server.requests.lock().unwrap();
    assert!(tool_names(&requests[0].body).contains(&"TeamChatSchedule".to_owned()));
    assert!(result_text(&tool_results(&requests[1].body)[0]).contains("1796620800000"));
}

#[tokio::test]
async fn chat_schedule_occurrence_executes_saved_prompt_after_bot_history() {
    use harness_runtime::desktop::team_process::{
        recover_result, TeamScheduleManagement, TeamScheduledOccurrence,
    };
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    let (_temp, root) = root();
    let mut task = Task::new();
    task.input.messages.last_mut().unwrap().author = serde_json::from_value(
        json!({"kind":"shared_bot","sharedBotId":"sharedbot_01","displayName":"Research"}),
    )
    .unwrap();
    let server = Server::new(vec![Reply::Text("Today's incidents.".into())]).await;
    let request = || task.request(&root, task.chat_model(&server.endpoint));
    let mut denied = request();
    denied.schedule_management = Some(TeamScheduleManagement { time_zone: None });
    assert!(matches!(
        TeamProcessStart::prepare(&root, denied),
        Err(TeamProcessError::Protocol)
    ));
    let occurrence_root = root
        .join("shared-bot-host-v2/owner/occurrences")
        .join(&task.task_id);
    let workspace = root
        .join("bots/instance_01/workspace/cron/plan/runs/2026-12-04")
        .join(format!("Incident-report-{}", task.task_id));
    for directory in [
        &occurrence_root,
        &workspace.join("work"),
        &workspace.join("outputs"),
    ] {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(directory)
            .unwrap();
    }
    // The host binds the run to its workspace and pins the two directories in it.
    let identity = |name: &str| {
        let directory = std::fs::metadata(workspace.join(name)).unwrap();
        format!("{}:{}", directory.dev(), directory.ino())
    };
    let identities = format!("{}\n{}", identity("work"), identity("outputs"));
    for (name, text) in [
        ("scheduled-workspace", workspace.to_str().unwrap()),
        ("scheduled-directory-identities", &identities),
    ] {
        let path = occurrence_root.join(name);
        std::fs::write(&path, text).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let mut due = task.request(&occurrence_root, task.chat_model(&server.endpoint));
    due.scheduled_occurrence = Some(TeamScheduledOccurrence {
        schedule_id: "schedule_001".into(),
        scheduled_for: now_ms(),
        prompt: "Summarize today's incidents.".into(),
        post_id: None,
    });
    let result = run_to_end(
        TeamProcessStart::prepare(&occurrence_root, due).unwrap(),
        Arc::new(Broker::default()),
    )
    .await
    .unwrap();
    assert_eq!(result.outcome, TeamProcessOutcome::Completed);
    // Moving the user's outputs must not strand an already-recorded result.
    std::fs::rename(&workspace, workspace.with_extension("archived")).unwrap();
    let checkpoint = inspect_task(&occurrence_root, &scope(), &task.task_id, CHAT).unwrap();
    assert_eq!(checkpoint.phase, TeamTaskPhase::ResultRecorded);
    assert_eq!(
        recover_result(&occurrence_root, &scope(), &task.task_id)
            .unwrap()
            .unwrap()
            .outcome,
        TeamProcessOutcome::Completed
    );
    let session_id = scope().session_id().unwrap().as_uuid().to_string();
    let private_home = occurrence_root
        .join("scopes")
        .join(&session_id)
        .join("home");
    assert!(
        session::jsonl::session_path(&private_home, workspace.to_str().unwrap(), &session_id)
            .is_file()
    );
    let requests = server.requests.lock().unwrap();
    let body = &requests[0].body;
    assert!(!tool_names(body).contains(&"TeamChatSchedule".to_owned()));
    let messages = body["messages"].as_array().unwrap();
    let last = messages.last().unwrap();
    assert_eq!(last["role"], "user");
    assert!(last["content"]
        .to_string()
        .contains("Summarize today's incidents."));
    assert!(!last["content"]
        .to_string()
        .contains("Respond to shared Chat message"));
    assert!(messages
        .iter()
        .any(|m| m["content"].to_string().contains("SOURCE_0002")));
}

#[test]
fn chat_schedule_operations_validate_read_filters_and_exact_mutation_steps() {
    let op = |args: Value, step: Option<&str>| TeamOperationRequest {
        id: "request-1".into(),
        tool: TeamOperationTool::ChatSchedule,
        logical_step_id: step.map(str::to_owned),
        approval_ref: None,
        arguments: args,
    };
    let check = |args| {
        op(args, Some("task_1/t0/c0"))
            .validate("task_1", TeamListApproval::None)
            .is_ok()
    };
    let read = |args| {
        op(args, None)
            .validate("task_1", TeamListApproval::None)
            .is_ok()
    };
    for valid in [
        json!({"action":"list"}),
        json!({"action":"list","after":"0:schedule_01"}),
        json!({"action":"list","after":"9007199254740991:schedule_01"}),
        json!({"action":"list","scheduleId":"schedule_01"}),
    ] {
        assert!(read(valid.clone()), "{valid}");
        assert!(!check(valid), "a read has no step");
    }
    for invalid in [
        json!({"action":"list","teamId":"other-team"}),
        json!({"action":"list","after":"0:schedule_01","scheduleId":"schedule_01"}),
        json!({"action":"list","after":null}),
        json!({"action":"list","after":"9007199254740992:schedule_01"}),
        json!({"action":"list","after":"00000000000000000:schedule_01"}),
        json!({"action":"list","after":"+1:schedule_01"}),
        json!({"action":"list","after":"1:short"}),
        json!({"action":"list","after":"1:schedule:01"}),
        json!({"action":"list","scheduleId":"bad space"}),
    ] {
        assert!(!read(invalid.clone()), "{invalid}");
        assert!(!check(invalid));
    }
    assert!(op(json!({"action":"list"}), Some("another-task/t0/c0"))
        .validate("task_1", TeamListApproval::None)
        .is_err());
    assert!(!check(
        json!({"action":"create","title":"x","prompt":"y","cron":"0 7 * * *"})
    ));
    assert!(check(
        json!({"action":"create","title":"x","prompt":"y","cron":"0 7 * * *","timeZone":"Asia/Shanghai"})
    ));
    assert!(!check(
        json!({"action":"create","title":"x","prompt":"y".repeat(8193),"cron":"0 7 * * *","timeZone":"Asia/Shanghai"})
    ));
    for action in ["pause", "resume", "cancel", "update"] {
        assert!(!check(json!({"action":action,"scheduleId":"schedule_01"})));
        let mut args = json!({"action":action,"scheduleId":"schedule_01","expectedRevision":1});
        if action == "update" {
            assert!(!check(args.clone()));
            args["title"] = json!("updated");
        }
        assert!(check(args));
    }
    for step in [None, Some("another-task/t0/c0")] {
        assert!(op(
            json!({"action":"pause","scheduleId":"schedule_01","expectedRevision":1}),
            step
        )
        .validate("task_1", TeamListApproval::None)
        .is_err());
    }
}

#[tokio::test]
async fn empty_conversation_can_propose_a_table_and_retry_the_same_pending_step() {
    let (_temp, root) = root();
    let task = Task::new();
    let args = json!({"action":"create","title":"Expenses",
        "fields":[{"id":"cost","type":"number","label":"Cost"}],"value":{"cost":32}});
    let server = Server::new(vec![
        Reply::Tool("TeamDataset", args.clone()),
        Reply::Text("Awaiting review.".into()),
    ])
    .await;
    let request = || {
        let mut request = task.request(&root, task.chat_model(&server.endpoint));
        assert!(request.shared_data.is_empty());
        request.team_dataset = true;
        request
    };
    let interrupted = list_broker(&root, vec![]);
    let (handle, cancel) = launch(
        TeamProcessStart::prepare(&root, request()).unwrap(),
        interrupted.clone(),
    );
    wait_operations(&interrupted, 1).await;
    kill(handle, cancel).await;
    let first = interrupted.operations.lock().unwrap()[0].clone();
    assert!(first.1);
    assert_eq!(first.0.tool, TeamOperationTool::TeamDataset);
    assert_eq!(first.0.arguments, args);
    assert!(first.0.approval_ref.is_none());
    let state = checkpoint(&root, &task);
    assert!(state.continuable);
    assert!(!state.pending_tool_calls[0].read_only);
    let resumed = TeamProcessStart::prepare_continuation(
        &root,
        request(),
        TeamContinuation {
            epoch: 2,
            expected_checkpoint_digest: state.checkpoint_digest,
            answer: None,
        },
    )
    .unwrap();
    let broker = list_broker(
        &root,
        vec![Some(TeamOperationResult {
            succeeded: true,
            result: json!({"status":"pending","id":"proposal_1"}),
        })],
    );
    let result = run_to_end(resumed, broker.clone()).await.unwrap();
    assert_eq!(result.outcome, TeamProcessOutcome::Completed);
    let ops = broker.operations.lock().unwrap();
    assert_eq!(ops.len(), 1);
    assert_eq!(
        ops[0].0.logical_step_id,
        Some(format!("{}/t0/c0", task.task_id))
    );
    assert_eq!(ops[0].0.logical_step_id, first.0.logical_step_id);
    assert_eq!(ops[0].0.arguments, first.0.arguments);
    let requests = server.requests.lock().unwrap();
    let names = tool_names(&requests[0].body);
    assert!(names.contains(&"TeamDataset".to_owned()));
    assert!(!names.contains(&"DataWrite".to_owned()));
    assert!(result_text(&tool_results(&requests[1].body)[0]).contains("pending"));
}
