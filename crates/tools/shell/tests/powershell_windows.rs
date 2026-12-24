//! The PowerShell tool with the PowerShell of Windows and the real process runner.
//! CI runs it on Windows; elsewhere it is only compiled.
//! `test-harness/tests/shell_processes.rs` has the same for Linux and macOS.

use lingxi_core::types::utf16_json::Utf16JsonProjection;
use mobile_linux_api::ProcessOutput;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tool_api::test_support::{fresh_ctx, fresh_tx, shell_test_ctx_in};
use tool_api::{Tool, ToolError};
use tool_shell::PowerShellTool;

/// For a computer that is busy. Only a failed test takes that long.
const LONG: Duration = Duration::from_secs(90);

fn tool(dir: &Path) -> PowerShellTool {
    let unused = ProcessOutput {
        stdout: String::new(),
        stderr: String::new(),
        exit_code: 0,
        timed_out: false,
    };
    let mut ctx = shell_test_ctx_in(unused, dir.to_path_buf());
    ctx.process = Arc::new(platform_windows::WindowsProcess::new());
    PowerShellTool::new(ctx)
}

/// The data of the result.
async fn call(tool: &PowerShellTool, input: Value) -> Value {
    let input = Utf16JsonProjection::from_serde_value(&input).unwrap();
    let call = tool.call(input, fresh_ctx(), fresh_tx());
    let result = tokio::time::timeout(LONG, call).await.unwrap().unwrap();
    serde_json::from_str(&result.data.to_json_string().unwrap()).unwrap()
}

async fn until(done: impl Fn() -> bool) {
    let wait = async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    tokio::time::timeout(LONG, wait).await.unwrap();
}

#[tokio::test]
#[cfg_attr(not(windows), ignore = "needs Windows")]
async fn it_keeps_the_exit_code_and_the_folder() {
    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("it's 中");
    std::fs::create_dir(&sub).unwrap();
    std::fs::write(sub.join("here.txt"), "text").unwrap();
    let tool = tool(dir.path());
    for (command, exit_code, output) in [
        ("'text'", 0, "text"),
        ("Set-StrictMode -Version Latest; 'strict'", 0, "strict"),
        ("Get-Item here.txt", 1, ""),
        ("cd \"it's 中\"; cmd /c exit 3", 3, ""),
        ("Get-Content here.txt; cd ..", 0, "text"),
        ("Test-Path here.txt", 0, "False"),
    ] {
        let data = call(&tool, json!({"command": command})).await;
        assert_eq!(data["exit_code"], exit_code, "{command}: {data}");
        assert_eq!(data["stdout"].as_str().unwrap().trim(), output, "{command}");
    }
}

#[tokio::test]
#[cfg_attr(not(windows), ignore = "needs Windows")]
async fn a_timeout_and_a_stop_end_the_command() {
    let dir = tempfile::tempdir().unwrap();
    let tool = tool(dir.path());
    let input = json!({"command": "Start-Sleep 99", "timeout": 3_000});
    let data = call(&tool, input).await;
    assert_eq!(data["exit_code"], 143, "{data}");
    assert_eq!(data["timed_out"], true, "{data}");

    let command = "powershell -NoProfile -Command \"'runs' > runs.txt; Start-Sleep 99\"";
    let input = Utf16JsonProjection::from_serde_value(&json!({"command": command})).unwrap();
    let mut ctx = fresh_ctx();
    let cancel = ctx.cancel.insert(CancellationToken::new()).clone();
    let stop = async {
        until(|| dir.path().join("runs.txt").exists()).await;
        cancel.cancel();
    };
    let call = tool.call(input, ctx, fresh_tx());
    let both = async { tokio::join!(call, stop).0 };
    let result = tokio::time::timeout(LONG, both).await.unwrap();
    assert!(matches!(result, Err(ToolError::Aborted)), "{result:?}");
    // Windows keeps the folder of a running program.
    until(|| std::fs::remove_dir_all(dir.path()).is_ok() || !dir.path().exists()).await;
}

#[tokio::test]
#[cfg_attr(not(windows), ignore = "needs Windows")]
async fn a_command_goes_on_in_the_background() {
    let dir = tempfile::tempdir().unwrap();
    let tool = tool(dir.path());
    let command = "while (!(Test-Path go)) { Start-Sleep -Milliseconds 50 }; 'went on'";
    for (input, timed_out) in [
        (
            json!({"command": command, "run_in_background": true}),
            false,
        ),
        (json!({"command": command, "timeout": 1_000}), true),
    ] {
        let data = call(&tool, input).await;
        assert_eq!(data.get("timedOutAfterMs").is_some(), timed_out, "{data}");
        let output = tool_shell::bash::task_output_path(data["backgroundTaskId"].as_str().unwrap());
        std::fs::write(dir.path().join("go"), "").unwrap();
        until(|| std::fs::read_to_string(&output).is_ok_and(|text| text.contains("went on"))).await;
        std::fs::remove_file(dir.path().join("go")).unwrap();
    }
}
