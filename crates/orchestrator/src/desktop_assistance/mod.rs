//! A host-only restriction on the live orchestrator, including streamed calls,
//! external tool aliases and nested dispatch. Ordinary turns have no lease.
mod gate;
use crate::ConversationOrchestrator;
pub use gate::{DesktopAssistance, DesktopLease, DesktopUpdates};
use lingxi_core::types::utf16_json::Utf16JsonProjection;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use tool_api::{Tool, ToolError};

impl ConversationOrchestrator {
    pub fn desktop_assistance(&self) -> &DesktopAssistance {
        &self.computer_runtime.desktop
    }
}

pub(crate) struct Restriction(Option<Arc<gate::Turn>>);

fn trusted_action<'a>(
    orch: &ConversationOrchestrator,
    tool: &'a Arc<dyn Tool>,
    cached: &mut Option<Arc<dyn Tool>>,
) -> Option<&'a str> {
    if tool.name() == "ToolSearch" && orch.tools.is_registered_builtin(tool) {
        return Some("ToolSearch");
    }
    let action = tool.name().strip_prefix("mcp__computer-use__")?;
    let owner = tool.computer_control_owner()?;
    let source = tool.mcp_server_provenance()?;
    if owner.name() != "computer" {
        return None;
    }
    if !cached
        .as_ref()
        .is_some_and(|known| Arc::ptr_eq(known, &owner))
    {
        if !orch.tools.is_registered_builtin(&owner) {
            return None;
        }
        *cached = Some(owner);
    }
    (source.source == "builtin"
        && source.name == "computer-use".into()
        && tool.mcp_tool_identity()?.raw_tool_name == action)
        .then_some(action)
}

impl Restriction {
    pub(crate) fn capture(orch: &ConversationOrchestrator) -> Self {
        Self(orch.desktop_assistance().current())
    }

    pub(crate) fn filter_catalog(orch: &ConversationOrchestrator, tools: &mut Vec<Arc<dyn Tool>>) {
        if let Some(turn) = orch.desktop_assistance().current() {
            let mut cached = None;
            tools.retain(|tool| {
                trusted_action(orch, tool, &mut cached).is_some_and(|action| turn.offers(action))
            });
        }
    }

    pub(crate) fn permits(
        &self,
        orch: &ConversationOrchestrator,
        tool: &Arc<dyn Tool>,
        input: &Utf16JsonProjection,
    ) -> bool {
        let Some(turn) = &self.0 else {
            return true;
        };
        let allowed = trusted_action(orch, tool, &mut None).is_some_and(|action| {
            input
                .to_json_string()
                .is_ok_and(|raw| turn.permits(action, &raw))
        });
        if !allowed {
            turn.block();
        }
        allowed
    }

    pub(crate) fn restricted(&self) -> bool {
        self.0.is_some()
    }

    pub(crate) fn check_live(&self, orch: &ConversationOrchestrator) -> Result<(), ToolError> {
        match (&self.0, orch.desktop_assistance().current()) {
            (None, None) => Ok(()),
            (Some(a), Some(b)) if Arc::ptr_eq(a, &b) && a.live() => Ok(()),
            _ => Err(ToolError::Aborted),
        }
    }

    pub(crate) async fn authorize(
        &self,
        orch: &ConversationOrchestrator,
        tool: &Arc<dyn Tool>,
        input: &Utf16JsonProjection,
        cancel: Option<&CancellationToken>,
    ) -> Result<(), ToolError> {
        self.check_live(orch)?;
        let Some(turn) = &self.0 else {
            return Ok(());
        };
        if let (Some(action), Ok(raw)) = (
            trusted_action(orch, tool, &mut None),
            input.to_json_string(),
        ) {
            if turn.authorize(action, raw, cancel).await {
                return self.check_live(orch);
            }
        }
        turn.block();
        Err(ToolError::PermissionDenied(
            "Desktop action not approved".into(),
        ))
    }
}
