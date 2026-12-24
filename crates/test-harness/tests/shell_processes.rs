//! The shell tools with real shells, started by the real process runner.
#![cfg(any(target_os = "linux", target_os = "macos"))]

use async_trait::async_trait;
use lingxi_core::types::utf16_json::Utf16JsonProjection;
use mobile_linux_api::ProcessOutput;
use sandbox::runtime_config::{Platform, SandboxRuntimeConfig};
use sandbox::wrap::SandboxWrapError;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tool_api::test_support::{fresh_ctx, fresh_tx, shell_test_ctx_in};
use tool_api::{BuiltinToolContext, SandboxRunner, Tool, ToolError};
use tool_shell::{BashTool, PowerShellTool};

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
    ctx.process = Arc::new(platform_posix::PosixProcess::new());
    ctx.sandbox_available = sandboxed;
    ctx.sandbox_runtime.enabled = sandboxed;
    ctx.sandbox_runner = Arc::new(ShellRunner);
    ctx
}

fn input(command: &str, timeout: u64) -> Utf16JsonProjection {
    let input = serde_json::json!({"command": command, "timeout": timeout});
    Utf16JsonProjection::from_serde_value(&input).unwrap()
}

/// Whether the call failed, and its data.
async fn call(tool: &dyn Tool, command: &str, timeout: u64) -> (bool, serde_json::Value) {
    let call = tool.call(input(command, timeout), fresh_ctx(), fresh_tx());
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
fn powershell(dir: &Path, sandboxed: bool) -> Option<PowerShellTool> {
    if tool_shell::powershell::resolve_powershell_path().is_none() {
        eprintln!("skipping: pwsh not installed");
        return None;
    }
    std::fs::write(dir.join("notes.txt"), "text\n").unwrap();
    Some(PowerShellTool::new(context(dir, sandboxed)))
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
        ] {
            let (is_error, data) = call(&tool, command, 90_000).await;
            assert_eq!(data["exit_code"], exit_code, "{command}: {data}");
            assert_eq!(is_error, failed, "{command}: {data}");
            let text = format!("{}{}", data["stdout"], data["stderr"]);
            assert!(text.contains(output), "{command}: {data}");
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
        // On a busy computer PowerShell takes a while to start.
        for timeout in [3_000, 30_000, 90_000] {
            let (is_error, data) = call(&tool, GOES_ON, timeout).await;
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

/// Cancels the turn once the program runs.
async fn cancel_leaves_nothing_running(tool: &dyn Tool, dir: &Path) {
    let mut ctx = fresh_ctx();
    let cancel = ctx.cancel.insert(CancellationToken::new()).clone();
    let stop = async {
        while started(dir).is_none() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        cancel.cancel();
    };
    let call = tool.call(input(GOES_ON, 90_000), ctx, fresh_tx());
    let both = async { tokio::join!(call, stop).0 };
    let result = tokio::time::timeout(Duration::from_secs(80), both).await;
    assert!(matches!(result, Ok(Err(ToolError::Aborted))), "{result:?}");
    has_ended(&started(dir).unwrap()).await;
}

#[tokio::test]
async fn a_cancelled_turn_leaves_nothing_running() {
    for sandboxed in [false, true] {
        // Without a list of tasks Bash has no background either.
        let dir = tempfile::tempdir().unwrap();
        let bash = BashTool::new(context(dir.path(), sandboxed));
        cancel_leaves_nothing_running(&bash, dir.path()).await;
        let dir = tempfile::tempdir().unwrap();
        if let Some(tool) = powershell(dir.path(), sandboxed) {
            cancel_leaves_nothing_running(&tool, dir.path()).await;
        }
    }
}
