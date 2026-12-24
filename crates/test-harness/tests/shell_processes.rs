//! The shell tools with real shells, started by the real process runner.
#![cfg(any(target_os = "linux", target_os = "macos"))]

use async_trait::async_trait;
use lingxi_core::host::task_registry::TaskRegistryHandle;
use lingxi_core::types::utf16_json::Utf16JsonProjection;
use lingxi_core::types::ToolUseId;
use mobile_linux_api::ProcessOutput;
use orchestrator::test_support::{
    noop_hook_executor, MockApiClient, MockOutputStream, NoOpPermissionGate, StaticMemoryProvider,
};
use orchestrator::test_support_stream::{
    content_block_start_tool_use, content_block_stop, input_json_delta, message_delta_stop,
    message_start, message_stop, MockStreamingApiClient,
};
use orchestrator::{scripted, ConversationOrchestrator, OrchestratorConfig, TurnOutcome};
use platform_posix::{PosixFileSystem, PosixProcess, PosixRuntime};
use sandbox::runtime_config::{Platform, SandboxRuntimeConfig};
use sandbox::wrap::SandboxWrapError;
use serde_json::json;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tasks::{output_manager::TaskOutputManager, registry::TaskRegistry};
use tokio_util::sync::CancellationToken;
use tool_api::builtin_context::MobileShellToolCtx;
use tool_api::registry::ToolRegistry;
use tool_api::test_support::{fresh_ctx, fresh_tx, shell_test_ctx_in};
use tool_api::{BuiltinToolContext, SandboxRunner, Tool};
use tool_shell::{BashTool, PowerShellTool};
use tool_shell_mobile::ShellMobileTool;

/// Starts `<shell> -c <command>`, as the sandboxes do.
struct ShellRunner;

#[async_trait]
impl SandboxRunner for ShellRunner {
    async fn wrap(
        &self,
        command: &str,
        _: &SandboxRuntimeConfig,
        _: Platform,
        shell: Option<&str>,
        _: Option<&Path>,
    ) -> Result<String, SandboxWrapError> {
        let command = command.replace('\'', r"'\''");
        Ok(format!("{} -c '{command}'", shell.unwrap()))
    }
}

fn context(dir: &Path, sandboxed: bool) -> BuiltinToolContext {
    let unused = ProcessOutput {
        stdout: String::new(),
        stderr: String::new(),
        exit_code: 0,
        timed_out: false,
    };
    let mut ctx = shell_test_ctx_in(unused, dir.to_path_buf());
    ctx.process = Arc::new(PosixProcess::new());
    ctx.sandbox_available = sandboxed;
    ctx.sandbox_runtime.enabled = sandboxed;
    ctx.sandbox_runner = Arc::new(ShellRunner);
    ctx
}

/// Whether the call failed, and its data.
async fn call(tool: &dyn Tool, command: &str, timeout: u64) -> (bool, serde_json::Value) {
    let input = json!({"command": command, "timeout": timeout});
    let input = Utf16JsonProjection::from_serde_value(&input).unwrap();
    let call = tool.call(input, fresh_ctx(), fresh_tx());
    let result = call.await.unwrap();
    let data = result.data.to_json_string().unwrap();
    (result.is_error, serde_json::from_str(&data).unwrap())
}

/// The tool appends to the command, which must not depend on how it ends.
#[tokio::test]
async fn a_bash_command_may_end_with_anything() {
    for sandboxed in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().canonicalize().unwrap();
        let tool = BashTool::new(context(&dir, sandboxed));
        let sub = dir.join("sub").display().to_string();
        for (command, output) in [
            ("cat > made.txt <<'END'\nit's here\nEND", ""),
            ("cat made.txt # all of it", "it's here"),
            ("echo one;", "one"),
            ("echo two\n", "two"),
            ("true &", ""),
            ("mkdir sub; cd sub # and stay", ""),
            ("pwd", &sub),
            ("cd ..; false", ""),
            ("pwd", &sub),
        ] {
            let (failed, data) = call(&tool, command, 60_000).await;
            assert_eq!(failed, command.ends_with("false"), "{command}: {data}");
            assert_eq!(data["stdout"], output, "{command}: {data}");
        }
    }
}

/// Unless there is no `pwsh`; GitHub's Linux runners have one.
fn has_powershell() -> bool {
    let found = tool_shell::powershell::resolve_powershell_path().is_some();
    if !found {
        eprintln!("skipping: pwsh not installed");
    }
    found
}

fn powershell(dir: &Path, sandboxed: bool) -> Option<PowerShellTool> {
    std::fs::write(dir.join("notes.txt"), "text\n").unwrap();
    has_powershell().then(|| PowerShellTool::new(context(dir, sandboxed)))
}

#[tokio::test]
async fn powershell_tells_the_exit_code_of_a_program() {
    for sandboxed in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let Some(tool) = powershell(dir.path(), sandboxed) else {
            return;
        };
        for (command, exit_code, failed, output) in [
            (
                "using namespace System.Text\n[Encoding]::UTF8.WebName",
                0,
                false,
                "utf-8",
            ),
            (
                "Get-Item notes.txt | Select-Object Name",
                0,
                false,
                "notes.txt",
            ),
            ("'it''s'; sh -c 'exit 3' # then stop", 3, true, "it's"),
            ("grep needle notes.txt", 1, false, ""),
            ("grep needle missing.txt", 2, true, "missing.txt"),
            ("Get-Item missing.txt", 1, true, "missing.txt"),
            (
                "Set-StrictMode -Version Latest; 'strict'",
                0,
                false,
                "strict",
            ),
        ] {
            let (is_error, data) = call(&tool, command, 90_000).await;
            assert_eq!(data["exit_code"], exit_code, "{command}: {data}");
            assert_eq!(is_error, failed, "{command}: {data}");
            let text = format!("{}{}", data["stdout"], data["stderr"]);
            assert!(text.contains(output), "{command}: {data}");
        }
    }
}

#[tokio::test]
async fn powershell_keeps_its_folder() {
    for sandboxed in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().canonicalize().unwrap();
        let Some(tool) = powershell(&dir, sandboxed) else {
            return;
        };
        let root = format!("{}\n", dir.display());
        let sub = format!("{}\n", dir.join("it's 中").display());
        for (command, exit_code, output) in [
            (
                "$null = mkdir \"it's 中\"; cd \"it's 中\" # and stay",
                0,
                "",
            ),
            ("(pwd).Path", 0, sub.as_str()),
            ("cd ..; sh -c 'exit 3'", 3, ""),
            ("(pwd).Path", 0, &root),
            ("cd \"it's 中\"; cd Env:", 0, ""),
            ("(pwd).Path", 0, &sub),
            ("cd /", 0, ""),
            ("(pwd).Path", 0, &root),
        ] {
            let (_, data) = call(&tool, command, 90_000).await;
            assert_eq!(data["exit_code"], exit_code, "{command}: {data}");
            assert_eq!(data["stdout"], output, "{command}: {data}");
            let told = data["stderr"].as_str().unwrap();
            assert_eq!(!told.is_empty(), command == "cd /", "{command}: {data}");
        }
    }
}

/// Writes its number into `pid`, and goes on.
const GOES_ON: &str = "'before'; sh -c 'echo $$ > pid; exec sleep 99'";

fn started(dir: &Path) -> Option<String> {
    let pid = std::fs::read_to_string(dir.join("pid")).unwrap_or_default();
    pid.ends_with('\n').then(|| pid.trim().to_owned())
}

async fn has_ended(pid: &str) {
    let mut state = String::new();
    for _ in 0..100 {
        let ps = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", pid])
            .output()
            .unwrap();
        state = String::from_utf8(ps.stdout).unwrap();
        if state.trim().is_empty() || state.starts_with('Z') {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("still running: {state}");
}

#[tokio::test]
async fn powershell_leaves_nothing_running_at_the_timeout() {
    for sandboxed in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let Some(tool) = powershell(dir.path(), sandboxed) else {
            return;
        };
        // A command that starts with a sleep does not go on in the background.
        let command = format!("Start-Sleep 0; {GOES_ON}");
        // On a busy computer PowerShell takes a while to start.
        for timeout in [3_000, 30_000, 90_000] {
            let (is_error, data) = call(&tool, &command, timeout).await;
            assert!(is_error, "{data}");
            assert_eq!(data["exit_code"], 143, "{data}");
            let told = data["stderr"].as_str().unwrap();
            assert!(told.starts_with("Command timed out after "), "{data}");
            if started(dir.path()).is_some() {
                assert_eq!(data["stdout"], "before\n", "{data}");
                break;
            }
        }
        has_ended(&started(dir.path()).unwrap()).await;
    }
}

/// Stops the conversation once the program runs.
async fn a_stop_leaves_nothing_running(tool: Arc<dyn Tool>, dir: &Path) {
    let call = json!({"command": GOES_ON, "timeout": 90_000}).to_string();
    let turn = scripted![
        message_start("m1", "claude-opus-4-7"),
        content_block_start_tool_use(0, ToolUseId::new(), tool.name()),
        input_json_delta(0, &call),
        content_block_stop(0),
        message_delta_stop("tool_use"),
        message_stop(),
    ];
    let mut tools = ToolRegistry::new();
    tools.register_builtin(tool);
    let conversation =
        ConversationOrchestrator::into_shared(ConversationOrchestrator::new_with_streaming(
            OrchestratorConfig::default(),
            Arc::new(MockApiClient::new(Vec::new())),
            Arc::new(MockStreamingApiClient::with_turns(vec![turn])),
            Arc::new(tools),
            noop_hook_executor(),
            Arc::new(NoOpPermissionGate),
            Arc::new(MockOutputStream::new()),
            Arc::new(StaticMemoryProvider::empty()),
            dir.to_path_buf(),
        ));
    let cancel = CancellationToken::new();
    let stop = async {
        while started(dir).is_none() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        cancel.cancel();
    };
    let turn = conversation.run_turn_streaming_with_cancel("go", cancel.clone());
    let both = async { tokio::join!(turn, stop).0 };
    let outcome = tokio::time::timeout(Duration::from_secs(80), both).await;
    assert_eq!(outcome.unwrap().unwrap(), TurnOutcome::Cancelled);
    has_ended(&started(dir).unwrap()).await;
}

#[tokio::test]
async fn a_stopped_conversation_leaves_nothing_running() {
    for sandboxed in [false, true] {
        // Without a list of tasks there is no background.
        let dir = tempfile::tempdir().unwrap();
        let bash = BashTool::new(context(dir.path(), sandboxed));
        a_stop_leaves_nothing_running(Arc::new(bash), dir.path()).await;
        let dir = tempfile::tempdir().unwrap();
        if let Some(tool) = powershell(dir.path(), sandboxed) {
            a_stop_leaves_nothing_running(Arc::new(tool), dir.path()).await;
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let mut ctx = context(dir.path(), false);
    ctx.mobile_shell = Some(MobileShellToolCtx::mobile_linux_guest(true, vec![], None));
    a_stop_leaves_nothing_running(Arc::new(ShellMobileTool::new(ctx)), dir.path()).await;
}

/// The same for both shells.
#[tokio::test]
async fn a_command_goes_on_in_the_background() {
    const COMMAND: &str =
        "echo one; sh -c 'touch runs; until [ -e go ]; do sleep 0.05; done; echo two; exit 3'";
    for (sandboxed, name) in [
        (false, "Bash"),
        (true, "Bash"),
        (false, "PowerShell"),
        (true, "PowerShell"),
    ] {
        if name == "PowerShell" && !has_powershell() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let (runs, go) = (dir.path().join("runs"), dir.path().join("go"));
        let files = Arc::new(PosixFileSystem::new(dir.path().to_path_buf()));
        let outputs = dir.path().join("tasks");
        std::fs::create_dir(&outputs).unwrap();
        let output = TaskOutputManager::new(outputs, files.clone());
        let runtime = Arc::new(PosixRuntime::new());
        let tasks: Arc<dyn TaskRegistryHandle> =
            Arc::new(TaskRegistry::new(runtime, files, Arc::new(output)));
        let mut ctx = context(dir.path(), sandboxed);
        ctx.task_registry = Some(tasks.clone());
        let bash = BashTool::new(ctx.clone());
        let powershell = PowerShellTool::beside(ctx, &bash);
        let tool: &dyn Tool = if name == "Bash" { &bash } else { &powershell };
        for (reason, input) in [
            (
                "asked",
                json!({"command": COMMAND, "run_in_background": true}),
            ),
            (
                "timedOutAfterMs",
                json!({"command": COMMAND, "timeout": 1_000}),
            ),
            ("backgroundedByTurnAbort", json!({"command": COMMAND})),
        ] {
            let mut ctx = fresh_ctx();
            let cancel = ctx.cancel.insert(CancellationToken::new()).clone();
            let stop = async {
                while reason == "backgroundedByTurnAbort" && !cancel.is_cancelled() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    if runs.exists() {
                        cancel.cancel();
                    }
                }
            };
            let input = Utf16JsonProjection::from_serde_value(&input).unwrap();
            let call = tool.call(input, ctx, fresh_tx());
            let both = async { tokio::join!(call, stop).0 };
            let result = tokio::time::timeout(Duration::from_secs(80), both).await;
            let result = result.unwrap().unwrap();
            let data = result.data.to_json_string().unwrap();
            let data: serde_json::Value = serde_json::from_str(&data).unwrap();
            assert_eq!(data.get(reason).is_some(), reason != "asked", "{data}");
            let id = data["backgroundTaskId"].as_str().unwrap();
            assert!(!tasks.output(id, None).await.unwrap().done);
            std::fs::write(&go, "").unwrap();
            let mut end = tasks.output(id, None).await.unwrap();
            for _ in 0..1_600 {
                if end.done {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
                end = tasks.output(id, None).await.unwrap();
            }
            let output = "one\ntwo\n\n[exited with code 3]\n";
            assert_eq!(end.content, output, "{name}, {reason}");
            std::fs::remove_file(&runs).unwrap();
            std::fs::remove_file(&go).unwrap();
        }
    }
}
