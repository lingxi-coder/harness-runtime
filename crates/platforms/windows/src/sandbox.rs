//! The Windows Bridge registers the isolated PowerShell entry point before
//! accepting requests. Hosts without that entry point stay unavailable.

use async_trait::async_trait;
use lingxi_core::host::{
    ProcessCommand, Sandbox, SandboxCapability, SandboxError, SandboxFeatures, SandboxPolicy,
    SandboxedCommand, SandboxedTag,
};
use mobile_linux_api::SandboxBackend;

static BRIDGE: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// Called only by the Bridge binary that implements the matching child mode.
#[cfg(windows)]
pub fn register_bridge() -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    if !exe.is_absolute() {
        return Err(std::io::Error::other("invalid Bridge path"));
    }
    BRIDGE
        .set(exe)
        .map_err(|_| std::io::Error::other("Bridge already registered"))
}

/// Isolated, network-free PowerShell. Commands cannot inherit host directory grants.
#[derive(Default)]
pub struct WindowsSandbox;

impl WindowsSandbox {
    /// Construct a new `WindowsSandbox`. Holds no state.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Sandbox for WindowsSandbox {
    fn is_available(&self) -> bool {
        BRIDGE.get().is_some()
    }

    fn backend(&self) -> SandboxBackend {
        if self.is_available() {
            SandboxBackend::WindowsJobObject
        } else {
            SandboxBackend::None
        }
    }

    fn prepare(
        &self,
        cmd: ProcessCommand,
        policy: &SandboxPolicy,
    ) -> Result<SandboxedCommand, SandboxError> {
        let exe = BRIDGE.get().ok_or(SandboxError::Unsupported)?;
        let [flag, script] = cmd.args.as_slice() else {
            return Err(SandboxError::Unsupported);
        };
        if cmd.command != "powershell.exe"
            || flag != "-Command"
            || script.contains('\0')
            || !cmd.env.is_empty()
            || cmd.stdin.is_some()
            || !policy.writable_paths.is_empty()
            || !policy.denied_paths.is_empty()
            || policy.allow_subprocess
            || !matches!(policy.network, mobile_linux_api::NetworkPolicy::Disabled)
            || policy.limits.max_cpu_seconds.is_some()
            || policy.limits.max_memory_mb.is_some()
            || policy.limits.max_open_files.is_some()
            || policy.limits.max_processes.is_some()
        {
            return Err(SandboxError::Unsupported);
        }
        let wrapped = ProcessCommand {
            command: exe.to_str().ok_or(SandboxError::Unsupported)?.to_owned(),
            args: vec!["--windows-bot-shell".into(), script.clone()],
            cwd: exe.parent().map(std::path::Path::to_owned),
            timeout: cmd.timeout,
            stdin: None,
            // Preserve only the profile location needed by the trusted
            // AppContainer launcher, never caller-provided command variables.
            env: std::collections::HashMap::from([
                #[cfg(windows)]
                (
                    "LOCALAPPDATA".to_owned(),
                    crate::process::app_container::local_app_data()
                        .map_err(|_| SandboxError::Unsupported)?,
                ),
            ]),
        };
        Ok(SandboxedCommand::__new_sandboxed(
            wrapped,
            SandboxedTag::Wrapped {
                backend: self.backend(),
            },
        )
        .with_clear_environment(true))
    }

    fn bypass_with_audit(&self, cmd: ProcessCommand, reason: &str) -> SandboxedCommand {
        SandboxedCommand::__new_sandboxed(
            cmd,
            SandboxedTag::BypassAuditedWithReason {
                reason: reason.to_string(),
            },
        )
    }

    async fn probe_capability(&self) -> SandboxCapability {
        SandboxCapability {
            available: self.is_available(),
            reason: (!self.is_available())
                .then(|| "Windows isolated shell is not registered".into()),
            features: SandboxFeatures {
                network_isolation: self.is_available(),
                process_limit: self.is_available(),
                ..Default::default()
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lingxi_core::host::{ProcessCommand, Sandbox, SandboxPolicy};
    use mobile_linux_api::{NetworkPolicy, ResourceLimits, SandboxBackend};
    use std::collections::HashMap;

    fn empty_cmd() -> ProcessCommand {
        ProcessCommand {
            command: "echo".into(),
            args: vec!["hi".into()],
            cwd: None,
            env: HashMap::new(),
            timeout: None,
            stdin: None,
        }
    }

    fn empty_policy() -> SandboxPolicy {
        SandboxPolicy {
            network: NetworkPolicy::Disabled,
            writable_paths: vec![],
            denied_paths: vec![],
            allow_subprocess: false,
            limits: ResourceLimits::default(),
        }
    }

    #[test]
    fn is_available_returns_false() {
        assert!(!WindowsSandbox::new().is_available());
    }

    #[test]
    fn backend_returns_none() {
        assert_eq!(WindowsSandbox::new().backend(), SandboxBackend::None);
    }

    #[test]
    fn prepare_returns_unsupported() {
        let err = WindowsSandbox::new()
            .prepare(empty_cmd(), &empty_policy())
            .unwrap_err();
        assert!(matches!(err, lingxi_core::host::SandboxError::Unsupported));
    }

    #[test]
    fn bypass_with_audit_still_wraps_cmd() {
        // bypass_with_audit returns SandboxedCommand unconditionally — even
        // on unsupported platforms an explicit audit grant must still produce
        // a usable command.
        let wrapped = WindowsSandbox::new().bypass_with_audit(empty_cmd(), "explicit override");
        let _: lingxi_core::host::SandboxedCommand = wrapped;
    }

    #[tokio::test]
    async fn unregistered_host_is_unavailable() {
        let cap = WindowsSandbox::new().probe_capability().await;
        assert!(!cap.available);
        assert_eq!(
            cap.reason.as_deref(),
            Some("Windows isolated shell is not registered"),
        );
    }
}
