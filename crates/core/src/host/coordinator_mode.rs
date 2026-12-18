//! `CoordinatorModeHandle` — narrow trait abstracting
//! `coordinator::CoordinatorMode` so `AgentTool` (and its prompt path) in
//! `lingxi-tools` can consult whether the session is currently in coordinator
//! mode without taking a cyclic dep on `lingxi-coordinator`.
//!
//! Coordinator mode is mutually exclusive with the fork-subagent path
//! (`forkSubagent.ts:34` — the coordinator already owns the orchestration
//! role), and it also selects the slim coordinator tool prompt. `AgentTool`
//! reads this LIVE at spawn / prompt time rather than snapshotting a `bool` at
//! registration, so a mid-session mode switch (resume flip or runtime upgrade)
//! immediately takes effect — matching claude-code's live `isCoordinatorMode()`.
//!
//! Concrete impl lives in `lingxi-coordinator` (`CoordinatorMode`); tests inject
//! a scriptable mock or simply leave the seam `None` (⇒ not coordinator).

/// Live coordinator-mode consultation seam used by `AgentTool`.
pub trait CoordinatorModeHandle: Send + Sync {
    /// Whether coordinator mode is currently active (reads the live flag).
    fn is_enabled(&self) -> bool;

    /// Adopt the coordinator mode recorded by a resumed session.
    fn restore_mode(&self, _persisted: Option<bool>) -> Option<String> {
        None
    }

    /// Render the live coordinator system prompt for the advertised tool pool.
    fn system_prompt(&self, _options: CoordinatorPromptOptions) -> Option<String> {
        None
    }

    /// Render the worker inventory for the current request.
    fn worker_context(
        &self,
        _tools: &[(&str, Option<String>)],
        _mcp_servers: &[String],
    ) -> Option<String> {
        None
    }
}

/// Capabilities the host exposes to the current coordinator request.
#[derive(Clone, Copy, Default)]
pub struct CoordinatorPromptOptions {
    /// Whether the session uses the simple tool profile.
    pub simple: bool,
    /// Whether workers can use Bash.
    pub bash: bool,
    /// Whether workers can use PowerShell.
    pub powershell: bool,
    /// Whether workers can launch another level of agents.
    pub worker_fanout: bool,
    /// Whether the coordinator has read-only Skill loading.
    pub skill: bool,
    /// Whether the coordinator can start workflows.
    pub workflow: bool,
    /// Whether the coordinator can address peer sessions.
    pub peers: bool,
    /// Whether replies use a communications MCP server.
    pub comms: bool,
    /// Whether workers must inherit the parent model route.
    pub force_inherit_model: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn trait_is_object_safe() {
        let _: Option<Arc<dyn CoordinatorModeHandle>> = None;
    }
}
