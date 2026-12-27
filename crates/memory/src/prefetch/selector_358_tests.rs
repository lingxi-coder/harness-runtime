//! Captured with memory_workers_347_oracle.mjs --check --selector.
use super::tests::InlineRuntime;
use super::*;
use async_trait::async_trait;
use serde_json::{json, Value};
use sidequery::{SideQueryClient, SideQueryError, SideQueryRequest, SideQueryResponse};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

#[derive(Default)]
struct NativeSelector {
    calls: Mutex<Vec<SideQueryRequest>>,
    picks: Vec<Value>,
}

#[async_trait]
impl SideQueryClient for NativeSelector {
    async fn query(&self, request: SideQueryRequest) -> Result<SideQueryResponse, SideQueryError> {
        let mut calls = self.calls.lock().unwrap();
        let names = self
            .picks
            .get(calls.len())
            .cloned()
            .unwrap_or_else(|| json!([]));
        calls.push(request);
        let reply = json!({"selected_memories": names}).to_string();
        Ok(SideQueryResponse {
            text: Some(reply.into()),
            structured: None,
            tool_calls: Vec::new(),
            usage: Default::default(),
            stop_reason: Some("end_turn".into()),
            retry_count: 0,
        })
    }
}

#[tokio::test]
async fn memory_selector_358_native_requests_history_and_recall_bytes() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../../scripts/tests/fixtures/memory_selector_358.json"
    ))
    .unwrap();
    let epoch = fixture["epoch"].as_u64().unwrap();
    for row in fixture["records"].as_array().unwrap() {
        let dir = tempfile::tempdir().unwrap();
        let roots =
            crate::memdir::paths::memdir_roots_at(dir.path(), Path::new("/workspace"), false);
        let store = roots.user_memdir.clone();
        for (i, file) in row["files"].as_array().unwrap().iter().enumerate() {
            let path = store.join(file[0].as_str().unwrap());
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, file[1].as_str().unwrap()).unwrap();
            std::fs::File::open(path)
                .unwrap()
                .set_modified(
                    SystemTime::UNIX_EPOCH + Duration::from_millis(epoch + i as u64 * 1000),
                )
                .unwrap();
        }
        let client = Arc::new(NativeSelector {
            picks: row["picks"].as_array().unwrap().clone(),
            ..NativeSelector::default()
        });
        let prefetch = MemoryPrefetch::new(
            Arc::new(MemorySelector::new(client.clone())),
            Arc::new(InlineRuntime),
            roots,
        );
        for (turn, prompt) in row["prompts"].as_array().unwrap().iter().enumerate() {
            let pending = prefetch
                .start_for_session(
                    prompt.as_str().unwrap().into(),
                    "local-model".into(),
                    Some("profile".into()),
                    dir.path().into(),
                    Some("one".into()),
                )
                .await;
            let files = pending.take().await;
            let Some(expected) = row["requests"].get(turn) else {
                assert!(files.is_empty());
                continue;
            };
            let calls = client.calls.lock().unwrap();
            let req = &calls[turn];
            assert_eq!(req.model, "local-model");
            assert_eq!(req.profile.as_deref(), Some("profile"));
            assert!(req.skip_system_prompt_prefix && req.enable_prompt_caching);
            assert!(req.tools.is_empty() && req.temperature.is_none());
            assert_eq!(req.max_tokens.unwrap(), expected["maxTokens"]);
            assert_eq!(req.output_format.as_ref().unwrap(), &expected["format"]);
            let system = expected["system"]
                .as_str()
                .unwrap()
                .replace("Claude Code", branding::PRODUCT_NAME);
            assert_eq!(
                req.system_prompt.as_ref().unwrap().string_at(""),
                Some(system.as_str())
            );
            let messages: Vec<_> = req
                .messages
                .iter()
                .map(|m| {
                    json!({
                        "role":m.role(), "text":m.text_content()
                    })
                })
                .collect();
            assert_eq!(json!(messages), expected["messages"]);
            let selected: Vec<_> = files
                .iter()
                .map(|file| {
                    file.path
                        .strip_prefix(&store)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/")
                })
                .collect();
            assert_eq!(json!(selected), row["picks"][turn]);
            if turn == 0 {
                let blocks = crate::surfacing::render_surfacing_messages(&files);
                let observed = if row["reminder"]["role"] == "system" {
                    blocks.join("\n")
                } else {
                    blocks
                        .into_iter()
                        .map(|body| format!("\n\n<system-reminder>\n{body}\n</system-reminder>"))
                        .collect::<String>()
                };
                let portable = observed
                    .replace(
                        store.to_str().unwrap(),
                        fixture["directory"].as_str().unwrap(),
                    )
                    .replace('\\', "/");
                assert_eq!(portable, row["reminder"]["text"]);
            }
        }
        assert_eq!(
            client.calls.lock().unwrap().len(),
            row["requests"].as_array().unwrap().len()
        );
    }
}

#[tokio::test]
async fn memory_selector_358_discards_unconsumed_or_retargeted_query_history() {
    let dir = tempfile::tempdir().unwrap();
    let roots = crate::memdir::paths::memdir_roots_at(dir.path(), Path::new("/project"), false);
    std::fs::create_dir_all(&roots.user_memdir).unwrap();
    let topic = roots.user_memdir.join("fact.md");
    std::fs::write(
        &topic,
        "---\ndescription: AKIAIOSFODNN7EXAMPLE\n---\nSome fact.",
    )
    .unwrap();
    let client = Arc::new(NativeSelector::default());
    let prefetch = MemoryPrefetch::new(
        Arc::new(MemorySelector::new(client.clone())),
        Arc::new(InlineRuntime),
        roots,
    );
    let start = |session: &str, profile: &str| {
        prefetch.start_for_session(
            "which fact".into(),
            "shared".into(),
            Some(profile.into()),
            dir.path().into(),
            Some(session.into()),
        )
    };
    let unused = start("a", "first").await;
    tokio::time::timeout(Duration::from_secs(2), async {
        while !unused.is_ready() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    drop(unused);
    for (session, profile) in [
        ("a", "first"),
        ("a", "first"),
        ("a", "second"),
        ("b", "second"),
    ] {
        start(session, profile).await.take().await;
    }
    prefetch.set_enabled(false);
    prefetch.set_enabled(true);
    start("b", "second").await.take().await;
    std::fs::write(&topic, "---\ndescription: different\n---\nTopic changed").unwrap();
    start("b", "second").await.take().await;
    let calls = client.calls.lock().unwrap();
    assert_eq!(
        calls
            .iter()
            .map(|request| request.messages.len())
            .collect::<Vec<_>>(),
        [2, 2, 4, 2, 2, 2, 2]
    );
    let first = calls[0].messages[0].text_content();
    assert!(first.contains("[REDACTED:") && !first.contains("AKIAIOSFODNN7EXAMPLE"));
}

#[tokio::test]
async fn memory_selector_358_stops_after_every_candidate_has_surfaced() {
    let dir = tempfile::tempdir().unwrap();
    let roots = crate::memdir::paths::memdir_roots_at(dir.path(), Path::new("/project"), false);
    std::fs::create_dir_all(&roots.user_memdir).unwrap();
    for name in ["alpha.md", "second.md"] {
        std::fs::write(roots.user_memdir.join(name), "fact").unwrap();
    }
    let client = Arc::new(NativeSelector {
        picks: vec![json!([
            "unknown.md",
            "second.md",
            "second.md",
            "../x.md",
            "alpha.md"
        ])],
        ..NativeSelector::default()
    });
    let prefetch = MemoryPrefetch::new(
        Arc::new(MemorySelector::new(client.clone())),
        Arc::new(InlineRuntime),
        roots,
    );
    let start = || {
        prefetch.start_for_session(
            "hi there".into(),
            "local".into(),
            None,
            dir.path().into(),
            Some("session".into()),
        )
    };
    let selected = start().await.take().await;
    assert_eq!(selected.len(), 2);
    assert!(selected[0].path.ends_with("second.md"));
    assert!(selected[1].path.ends_with("alpha.md"));
    assert!(start().await.take().await.is_empty());
    assert_eq!(client.calls.lock().unwrap().len(), 1);
    prefetch.reset_replay();
    start().await.take().await;
    assert_eq!(client.calls.lock().unwrap().len(), 2);
}
