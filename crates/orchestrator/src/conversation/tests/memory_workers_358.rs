// Original requests from scripts/tests/memory_workers_347_oracle.mjs.
use super::*;
use lingxi_core::types::{ContentBlock, ToolUseId};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

fn captures() -> Value {
    let captures: Value = serde_json::from_str(include_str!(
        "../../../../../scripts/tests/fixtures/memory_workers_358.json"
    ))
    .unwrap();
    assert_eq!(captures["version"], "2.1.358");
    assert_eq!(captures["records"].as_array().unwrap().len(), 64);
    captures
}

fn assert_matches(label: &str, body: &str, expected: &Value) {
    assert_eq!(body.len(), expected["bytes"], "{label}");
    assert_eq!(
        format!("{:x}", Sha256::digest(body.as_bytes())),
        expected["sha256"],
        "{label}"
    );
}

fn assistant(block: ContentBlock) -> ConversationMessage {
    ConversationMessage::Assistant {
        id: MessageId::new(),
        content: vec![block],
        stop_reason: None,
        per_turn_effort: None,
        resumable: None,
    }
}

fn tool_result(content: &str) -> ConversationMessage {
    let mut message = user("");
    if let ConversationMessage::User {
        content: blocks, ..
    } = &mut message
    {
        *blocks = vec![ContentBlock::ToolResult {
            tool_use_id: ToolUseId::from("worker-call"),
            content: content.into(),
            is_error: Some(false),
            provider_tool_use_id: None,
            content_blocks: None,
        }];
    }
    message
}

fn seed_inventory(root: &Path, case: &Value, epoch: u64) {
    let seed = |filename: &str, body: &str, i| {
        let path = root.join(filename);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, body).unwrap();
        std::fs::File::open(path)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_millis(epoch + i * 1000))
            .unwrap();
    };
    for (i, file) in case["files"].as_array().unwrap().iter().enumerate() {
        seed(
            file[0].as_str().unwrap(),
            file[1].as_str().unwrap(),
            i as u64,
        );
    }
    for i in 0..case["mass"].as_u64().unwrap() {
        seed(&format!("{i}.md"), "body", i);
    }
}

#[tokio::test]
async fn memory_358_file_fork_uses_live_inventory_cadence_and_cursor() {
    let captures = captures();
    let mut checked = 0;
    for row in captures["records"].as_array().unwrap() {
        // The handle receives admitted foreground turns. The SDK's one-shot
        // process and permission denials never submit a snapshot here.
        let flags = crate::conversation::background_memory::MemoryWorkerFlags::resolve(|key| {
            if row["flagsOff"] == true || row["cache"] == false {
                Value::Null
            } else {
                row["features"][key].clone()
            }
        });
        if !flags.extract
            || row["enabled"] != true
            || row["disabled"] == true
            || row["sdk"] == true
            || !row["rule"].is_null()
        {
            assert_eq!(row["extraction"], json!([]));
            continue;
        }
        let name = row["name"].as_str().unwrap();
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        seed_inventory(root, row, captures["epoch"].as_u64().unwrap());
        let spawner = Arc::new(RecordingSpawner::new(false, None));
        let runtime = Arc::new(ManualRuntime::default());
        let handle = handle(root, spawner.clone(), runtime.clone());
        handle.set_every_n_turns(flags.cadence);
        let mut history = Vec::new();
        for (turn, prompt) in row["prompts"].as_array().unwrap().iter().enumerate() {
            if turn == 1 && matches!(row["action"].as_str(), Some("topic" | "mixed")) {
                seed_inventory(
                    root,
                    &json!({"files": [["a<1>&b.md", "topic"]], "mass": 0}),
                    captures["epoch"].as_u64().unwrap(),
                );
            }
            history.push(user(prompt.as_str().unwrap()));
            if matches!(row["action"].as_str(), Some("main-read" | "main-write")) {
                let write = row["action"] == "main-write";
                history.push(assistant(ContentBlock::ToolUse {
                    id: ToolUseId::from("worker-call"),
                    name: if write { "Write" } else { "Read" }.to_owned(),
                    input: Utf16JsonProjection::plain(json!({"file_path": root.join("choice.md")})),
                    provider_id: None,
                }));
                history.push(tool_result("ok"));
            }
            history.push(assistant(ContentBlock::Text {
                text: "Preference recorded.".into(),
                citations: None,
            }));
            let mut snapshot = snapshot(&handle, history.clone());
            snapshot.request.parent_model_override =
                Some(row["model"].as_str().unwrap().to_owned());
            let before = spawner.requests.lock().unwrap().len();
            handle.submit(snapshot).await;
            runtime.take().await;
            let expected = row["extraction"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["turn"] == turn);
            let requests = spawner.requests.lock().unwrap();
            assert_eq!(
                requests.len() - before,
                usize::from(expected.is_some()),
                "{name} turn {turn}"
            );
            if let Some(expected) = expected {
                checked += 1;
                let request = &requests[before];
                assert_eq!(
                    request.parent_model_override.as_deref(),
                    row["model"].as_str()
                );
                assert_eq!(
                    request.parent_model_profile_override.as_deref(),
                    Some("selected-provider")
                );
                let prefix = request.fork_context_messages.as_ref().unwrap();
                assert_eq!(prefix.len(), history.len() + 1);
                let directive = request.prompt.string_at("").unwrap();
                assert_eq!(prefix.last().unwrap().text_content(), directive);
                assert!(
                    directive.contains(&format!("most recent ~{} messages", expected["count"])),
                    "{name}"
                );
                assert_matches(name, directive, &expected["prompt"]);
                if name == "extract-cap" {
                    assert_eq!(request.max_turns_override.unwrap(), row["requests"]);
                }
            }
        }
    }
    assert_eq!(checked, 32);
}

#[test]
fn memory_358_dream_directives_include_the_exact_session_catalog() {
    use tasks::auto_dream::{scheduler_additional_context, AutoDreamRunContext};
    use tasks::handlers::dream::{render_consolidation_prompt, DREAM_MAX_TURNS};
    let captures = captures();
    let mut checked = 0;
    for row in captures["records"].as_array().unwrap() {
        for expected in row["dreams"].as_array().unwrap() {
            let sessions: Vec<String> = serde_json::from_value(expected["ids"].clone()).unwrap();
            let mut context = AutoDreamRunContext {
                current_session_id: "current".into(),
                prompt_context: Default::default(),
                gates: Default::default(),
                config: Default::default(),
                writes_permitted: true,
                fork_request: None,
                fork_wire: None,
            };
            context.bind_directories(
                Some(Path::new(captures["directory"].as_str().unwrap())),
                Some(Path::new(captures["transcripts"].as_str().unwrap())),
            );
            context.prompt_context.additional_context =
                Some(scheduler_additional_context(&sessions));
            let prompt = render_consolidation_prompt(&context.prompt_context);
            let name = row["name"].as_str().unwrap();
            assert_matches(name, &prompt, &expected["host"]);
            assert_matches(
                name,
                &prompt.replace(branding::MEMORY_FILE, branding::NATIVE_INSTRUCTION_FILE),
                &expected["native"],
            );
            if name == "dream-cap" {
                assert_eq!(DREAM_MAX_TURNS, row["requests"]);
            }
            checked += 1;
        }
    }
    assert_eq!(checked, 21);
}

#[tokio::test]
async fn memory_358_worker_denials_and_successful_index_writes_match_the_model() {
    let captures = captures();
    let mut checked = 0;
    for row in captures["records"].as_array().unwrap() {
        if row["denial"].is_null() && row["indexNotice"].is_null() {
            continue;
        }
        checked += 1;
        let name = row["name"].as_str().unwrap();
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let invoker = MemoryAgentToolInvoker::new(Arc::new(FileInvoker), root.clone());
        let (tool, input) = match row["action"].as_str().unwrap() {
            "deny" => (
                "Write",
                json!({"file_path":root.parent().unwrap().join("outside.md"),"content":"fixture"}),
            ),
            "shell-deny" => ("Bash", json!({"command":"echo fixture > probe.txt"})),
            "background-deny" => ("Bash", json!({"command":"pwd","run_in_background":true})),
            action => (
                "Write",
                json!({"file_path":root.join("MEMORY.md"),
                "content":"x\n".repeat(if action == "over" {201} else {160})}),
            ),
        };
        let mut ctx = invocation_context();
        ctx.tool_use_id = Some("worker-call".into());
        let outcome = invoker
            .invoke_detailed(tool, Utf16JsonProjection::plain(input), ctx)
            .await;
        if let Some(expected) = row["denial"].as_str() {
            let denial = outcome
                .expect_err("policy must deny this call")
                .model_tool_result_content();
            let actual = denial.string_at("").unwrap().replace(
                root.to_str().unwrap(),
                captures["directory"].as_str().unwrap(),
            );
            assert_eq!(actual, expected, "{name}");
            assert!(invoker.completed_touched_paths().is_empty());
            continue;
        }
        let invocation = outcome.unwrap();
        assert_eq!(invocation.new_messages.len(), 1);
        let notice = &invocation.new_messages[0];
        let mut messages = vec![tool_result("ok"), notice.clone()];
        let system = row["indexNotice"]["role"] == "system";
        llm_runtime::convert::project_memory_notices(
            &mut messages,
            &[notice.id()].into_iter().collect(),
            || system,
        );
        let expected = row["indexNotice"]["text"].as_str().unwrap();
        if system {
            let ConversationMessage::System {
                api_system: Some(body),
                ..
            } = &messages[1]
            else {
                panic!("{name}")
            };
            assert_eq!(body.content[0].visible_text(), Some(expected), "{name}");
        } else {
            assert_eq!(messages.len(), 1);
            let ConversationMessage::User { content, .. } = &messages[0] else {
                panic!("{name}")
            };
            let ContentBlock::ToolResult { content, .. } = &content[0] else {
                panic!("{name}")
            };
            assert_eq!(
                content.string_at(""),
                Some(format!("ok{expected}").as_str()),
                "{name}"
            );
        }
    }
    assert_eq!(checked, 8);
}
