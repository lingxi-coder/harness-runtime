//! Representative chain rows captured from Claude Code 2.1.348 on macOS arm64.
//! Only the workspace and configuration paths have been replaced. See the
//! session parity report for the executable digest and capture procedure.

mod support;

use lingxi_core::types::utf16_json::Utf16JsonProjection;
use session::jsonl::exact_json::native_message_bytes;
use session::JsonlMessage;

const ROWS: &str = include_str!("fixtures/session_rows_2_1_348.jsonl");

#[test]
fn restored_and_fresh_envelopes_match_348_row_bytes() {
    assert_eq!(ROWS.lines().count(), 17);
    let interactive = include_str!("fixtures/interactive_rows_2_1_348.jsonl");
    assert_eq!(interactive.lines().count(), 10);
    check_envelopes(ROWS.lines().chain(interactive.lines()));
}

#[test]
fn task_agent_and_resume_envelopes_match_358_row_bytes() {
    let rows = include_str!("../../../scripts/tests/fixtures/lifecycle_358.jsonl");
    assert_eq!(rows.lines().count(), 32);
    let foreground = include_str!("../../../scripts/tests/fixtures/foreground_358.jsonl");
    check_envelopes(rows.lines().chain(foreground.lines()));
}

fn check_envelopes<'a>(lines: impl Iterator<Item = &'a str>) {
    for (index, line) in lines.enumerate() {
        let source = Utf16JsonProjection::parse(line).unwrap();
        let mut row = JsonlMessage::from_projection(&source).unwrap();
        assert_eq!(native_message_bytes(&row).unwrap(), line.as_bytes());
        // Fresh rows have no reader receipt. Reverse extra fields so their
        // insertion order cannot accidentally supply the native ordering.
        row.extra
            .remove_field("lingxi_jsonl_source_key_order")
            .unwrap();
        let mut fields = row
            .extra
            .object_entries()
            .unwrap()
            .into_iter()
            .map(|entry| {
                (
                    entry.code_units.to_vec(),
                    row.extra
                        .subprojection_property_units(entry.code_units)
                        .unwrap(),
                )
            })
            .collect::<Vec<_>>();
        fields.reverse();
        row.extra = Utf16JsonProjection::object_units(fields).unwrap();
        let actual = String::from_utf8(native_message_bytes(&row).unwrap()).unwrap();
        assert_eq!(actual, line, "new row {}", index + 1);
    }
}

#[tokio::test]
async fn nested_sdk_fork_rebinds_prompt_and_preserves_original_request_owner() {
    use crate::support::NativeFileSystem;
    use session::branch::{create_sdk_fork_from_captured, CapturedBranch};
    use std::sync::Arc;
    use uuid::Uuid;

    let home = tempfile::tempdir().unwrap();
    let fs = Arc::new(NativeFileSystem::new(home.path().to_path_buf()));
    let original = Uuid::parse_str("11111111-1111-4111-8111-111111111111").unwrap();
    let mut source = original;
    let mut contents = format!(
        "{}\n{}\n",
        serde_json::json!({"type":"fixed-session-mode","sessionId":source,"sessionMode":"code","instructionEpoch":0}),
        ROWS.lines().take(4).collect::<Vec<_>>().join("\n"),
    );
    let original_prompt = session::jsonl::route_lines(&contents).messages_in_order[0]
        .prompt_id
        .clone()
        .unwrap();
    for _ in 0..2 {
        let target = Uuid::new_v4();
        let prompt = Uuid::new_v4();
        let loaded = session::jsonl::route_lines(&contents);
        let published = create_sdk_fork_from_captured(
            CapturedBranch {
                lingxi_home: home.path(),
                source_cwd: "/workspace",
                target_cwd: "/workspace",
                source_session_id: source,
                target_session_id: target,
                source_content: &contents,
                messages: &loaded.messages_in_order,
                custom_title: Some("SDK fork"),
                mode: None,
            },
            fs.clone(),
            prompt,
        )
        .await
        .unwrap();
        assert_eq!(
            published.authority.read_checked().unwrap(),
            published.content.as_bytes()
        );
        let rows = session::jsonl::route_lines(&published.content).messages_in_order;
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].prompt_id, Some(prompt.to_string()));
        assert_eq!(
            rows[0].extra.string_at("/turnPromptId"),
            Some(original_prompt.as_str())
        );
        assert_eq!(
            rows[3].extra.string_at("/requestSessionId"),
            Some(original.to_string().as_str())
        );
        assert_eq!(
            rows[3].extra.string_at("/forkedFrom/sessionId"),
            Some(source.to_string().as_str())
        );
        assert_eq!(rows[3].parent_uuid.as_ref(), Some(&rows[2].uuid));
        contents = published.content;
        source = target;
    }
}

/// The input consists of untouched, synthetic CLI captures. An independently
/// executed turn will instead have its own real timestamps and random IDs.
#[tokio::test]
#[ignore = "requires fresh Claude Code PTY and print captures"]
async fn complete_native_transcripts_reencode_without_byte_changes() {
    let paths = std::env::var_os("SESSION_348_JSONL").expect("supply captured JSONL paths");
    let mut totals = (0, 0, 0);
    for path in std::env::split_paths(&paths) {
        let input = std::fs::read_to_string(&path).unwrap();
        let loaded = session::jsonl::route_lines(&input);
        assert_eq!(loaded.malformed_line_count, 0);
        let mut rows = loaded.messages_in_order.iter();
        let mut output = Vec::new();
        let mut counts = (0, 0);
        for (i, line) in input.lines().enumerate() {
            let source = Utf16JsonProjection::parse(line).unwrap();
            let bytes = if source.contains_property("parentUuid") {
                counts.0 += 1;
                let message = rows.next().expect("typed chain row");
                assert_eq!(source.string_at("/uuid"), Some(message.uuid.as_str()));
                native_message_bytes(message).unwrap()
            } else {
                counts.1 += 1;
                source.to_json_string().unwrap().into_bytes()
            };
            if bytes != line.as_bytes() {
                let offset = bytes
                    .iter()
                    .zip(line.bytes())
                    .position(|(a, b)| *a != b)
                    .unwrap_or_else(|| bytes.len().min(line.len()));
                panic!(
                    "{} row {} ({:?}) first difference at byte {offset}",
                    path.display(),
                    i + 1,
                    source.string_at("/type")
                );
            }
            output.extend(bytes);
            output.push(b'\n');
        }
        assert!(rows.next().is_none());
        assert!(counts.0 > 0 && counts.1 > 0);
        assert!(output == input.as_bytes());

        // Import creates an independent, mode-bound copy. Check the actual
        // historical content separately from the full native byte replay.
        let home = tempfile::tempdir().unwrap();
        let first = &loaded.messages_in_order[0];
        let id = uuid::Uuid::parse_str(&first.session_id).unwrap();
        let imported = session::branch::import_cli_session(home.path(), &first.cwd, id, id, &input)
            .await
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        let mounted = session::jsonl::loader::route_captured_session_source(
            &imported.authority.path(),
            id,
            &imported.content,
        )
        .unwrap();
        assert_eq!(mounted.messages_in_order.len(), counts.0);
        let selected = |state: &session::jsonl::reader::LoadedTranscript| {
            session::jsonl::build_conversation_chain(state, &first.session_id)
                .0
                .into_iter()
                .map(|r| r.uuid)
                .collect::<Vec<_>>()
        };
        assert_eq!(selected(&loaded), selected(&mounted));
        for (original, copy) in loaded
            .messages_in_order
            .iter()
            .zip(mounted.messages_in_order.iter())
        {
            assert_eq!(original.uuid, copy.uuid);
            assert_eq!(original.parent_uuid, copy.parent_uuid);
            assert_eq!(
                original.message.to_json_string().unwrap(),
                copy.message.to_json_string().unwrap()
            );
            for key in [
                "permissionDecision",
                "toolResultScreened",
                "sourceToolAssistantUUID",
                "toolDenialKind",
            ] {
                let read = |m: &JsonlMessage| {
                    m.extra
                        .subprojection(&format!("/{key}"))
                        .ok()
                        .map(|v| v.to_json_string().unwrap())
                };
                assert_eq!(read(original), read(copy));
            }
            assert!(!copy.extra.contains_property("permissionMode"));
            assert!(!copy.extra.contains_property("modelProfile"));
        }
        assert_eq!(std::fs::read(&path).unwrap(), input.as_bytes());
        totals.0 += 1;
        totals.1 += counts.0;
        totals.2 += counts.1;
    }
    assert!(totals.0 > 0);
    println!(
        "{} files, {} typed messages, {} side records identical",
        totals.0, totals.1, totals.2
    );
}
