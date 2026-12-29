//! Captured with Claude Code 2.1.358 (macOS arm64 SHA-256
//! 3d2258f595959d3fc8034b80c91dde095774637dbaddc791b21f5013c35e1763).
//! A loopback API scripted LSP tool calls against a local stdio plugin.
//! Only the temporary workspace URI is replaced. Each row contains the
//! input, ordered request/response pairs and SDK tool_use_result. Model
//! content is stored separately when it differs from output.result.

use super::*;
use jsonrpc::{InboundHandler, Request, Response};
use lingxi_core::host::LspServerConfig;
use lingxi_core::types::PluginId;
use std::collections::VecDeque;
use std::sync::Mutex;
use tool_api::test_support::{ctx_for_file_tools, fresh_ctx, fresh_tx, make_dummy_fs};
use tool_api::wire::tool_to_wire_deferred;

fn tool(root: &Path, registry: Option<Arc<LspRegistry>>) -> LSPTool {
    let mut ctx = ctx_for_file_tools(
        make_dummy_fs(),
        Arc::new(AnalyticsBus::new()),
        vec![root.to_owned()],
    );
    ctx.lsp_registry = registry;
    LSPTool::new(ctx)
}

#[tokio::test]
async fn wire_definition_matches_loaded_and_deferred_captures() {
    let tool = tool(Path::new("/project"), None);
    assert!(tool.should_defer());
    for (deferred, expected) in [
        (false, include_str!("fixtures/schema.json")),
        (true, include_str!("fixtures/schema.deferred.json")),
    ] {
        let wire = tool_to_wire_deferred(&tool, &PromptOptions::default(), deferred).await;
        assert!(!wire.strict);
        let mut fields = vec![
            ("name".into(), wire.name.into()),
            ("description".into(), wire.description),
            ("input_schema".into(), wire.input_schema),
        ];
        if wire.defer_loading {
            fields.push(("defer_loading".into(), generated_input(&json!(true))));
        }
        let definition = Utf16JsonProjection::object(fields).unwrap();
        assert_eq!(
            definition.to_json_string().unwrap(),
            expected.trim_end_matches('\n')
        );
    }
}

#[derive(Default)]
struct Peer {
    replies: Mutex<VecDeque<Value>>,
    requests: Mutex<Vec<(String, String)>>,
}

#[async_trait]
impl InboundHandler for Peer {
    async fn handle(&self, request: Request) -> Response {
        self.requests.lock().unwrap().push((
            request.method.display(),
            request.params.unwrap().into_json(),
        ));
        let reply = self.replies.lock().unwrap().pop_front().unwrap_or_default();
        if let Some(error) = reply.get("error") {
            Response::error(
                Some(request.id),
                serde_json::from_value(error.clone()).unwrap(),
            )
        } else {
            Response::success(request.id, &reply["result"])
        }
    }
}

async fn invoke(tool: &LSPTool, input: &Value) -> (String, String) {
    let ctx = fresh_ctx();
    let parsed = match tool.parse_native_input(&generated_input(input)).unwrap() {
        Ok(input) => input,
        Err(issue) => {
            return (
                format!(
                    "<tool_use_error>InputValidationError: {}</tool_use_error>",
                    issue.display.string_at("").unwrap()
                ),
                json!(format!(
                    "InputValidationError: {}",
                    issue.raw.string_at("").unwrap()
                ))
                .to_string(),
            )
        }
    };
    if let Err(error) = tool.validate_input(&parsed, &ctx).await {
        let text = error.0.string_at("").unwrap();
        return (
            format!("<tool_use_error>{text}</tool_use_error>"),
            json!(format!("Error: {text}")).to_string(),
        );
    }
    let result = tool
        .call(parsed, ctx, fresh_tx())
        .await
        .expect("LSP result");
    assert!(!result.is_error);
    (
        result
            .model_content
            .unwrap()
            .string_at("")
            .unwrap()
            .to_owned(),
        result.data.to_json_string().unwrap(),
    )
}

#[tokio::test]
async fn restricted_session_returns_a_normal_result_without_counts() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("probe.zz"), "test").unwrap();
    let registry =
        LspRegistry::new(Arc::new(DummyTransport(None))).with_session_policy(true, false, []);
    let (text, data) = invoke(
        &tool(dir.path(), Some(Arc::new(registry))),
        &json!({"operation":"hover", "filePath":"probe.zz", "line":1, "character":18}),
    )
    .await;
    assert_eq!(text, "Language servers are off in this session: it is restricted or its folder isn't trusted, and they can run the folder's code. Search and read the files instead. Retrying won't help.");
    assert_eq!(
        data,
        json!({"operation":"hover","result":text,"filePath":"probe.zz"}).to_string()
    );
}

#[tokio::test]
async fn replay_claude_code_358() {
    let workspace = tempfile::tempdir().unwrap();
    // The captured /tmp/xy.ts is external. With TMPDIR=/tmp a direct
    // child would shorten it to ../xy.ts under the one-parent display rule.
    let project = workspace.path().join("project");
    std::fs::create_dir(&project).unwrap();
    let root = project.as_path();
    assert!(std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(root)
        .status()
        .unwrap()
        .success());
    std::fs::write(root.join(".gitignore"), "ignored.zz\n").unwrap();
    std::fs::create_dir(root.join("dir.zz")).unwrap();
    std::fs::File::create(root.join("huge.zz"))
        .unwrap()
        .set_len(11 * 1024 * 1024 + 4096)
        .unwrap();

    let (a, b) = tokio::io::duplex(65536);
    let (ar, aw) = tokio::io::split(a);
    let (br, bw) = tokio::io::split(b);
    let server = Connection::new_lsp(br, bw);
    let peer = Arc::new(Peer::default());
    let transport = DummyTransport(Some(Arc::new(Connection::new_lsp(ar, aw))));
    let registry = Arc::new(LspRegistry::new(Arc::new(transport)));
    registry
        .register_plugin_servers(
            PluginId::new(),
            vec![LspServerConfig {
                name: "plugin:probe-lsp:wire".into(),
                extension_to_language: HashMap::from([(".zz".to_owned(), "zeta".to_owned())]),
                ..Default::default()
            }],
        )
        .await;
    let tool = tool(root, Some(registry));
    let uri = Url::from_directory_path(root).unwrap();
    let cases =
        include_str!("fixtures/claude-2.1.358.jsonl").replace("file:///PROJECT/", uri.as_str());
    let mut failures = Vec::new();
    let mut methods = HashSet::new();
    let mut rpc_count = 0;
    for line in cases.lines() {
        let case: Value = serde_json::from_str(line).unwrap();
        let input = &case["input"];
        if let Some(file) = input["filePath"].as_str().filter(|file| !file.is_empty()) {
            assert_eq!(Path::new(file).file_name().unwrap(), file);
            if file != "missing.zz" && !root.join(file).exists() {
                std::fs::write(root.join(file), "export function alpha() {}\n").unwrap();
            }
        }
        let rpcs = case["rpcs"].as_array().unwrap();
        for rpc in rpcs {
            let method = rpc["method"].as_str().unwrap();
            if methods.insert(method.to_string()) {
                server.register_handler(method, peer.clone()).await;
            }
        }
        *peer.replies.lock().unwrap() = rpcs.iter().cloned().collect();
        let (content, data) = invoke(&tool, input).await;
        let observed = std::mem::take(&mut *peer.requests.lock().unwrap());
        rpc_count += observed.len();
        let expected: Vec<_> = rpcs
            .iter()
            .map(|rpc| {
                (
                    rpc["method"].as_str().unwrap().to_owned(),
                    rpc["params"].to_string(),
                )
            })
            .collect();
        let output = &case["output"];
        let expected_text = case.get("content").unwrap_or(&output["result"]);
        if observed != expected
            || data != serde_json::to_string(output).unwrap()
            || expected_text != &content
        {
            failures.push(format!("{}: expected {expected:?}, {output}, {expected_text}\nreceived {observed:?}, {data}, {content:?}",case["id"]));
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} failed:\n{}",
        failures.len(),
        cases.lines().count(),
        failures.join("\n")
    );
    assert_eq!((cases.lines().count(), rpc_count), (272, 302));
}
