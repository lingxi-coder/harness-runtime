//! The renderer lifecycle is independent of durable turn attachment. A
//! background executor can keep running without advertising an interactive UI.
use client::protocol::commands::UiSurfaceDto;
use orchestrator::config::ModRenderSurface;
use orchestrator::mod_surface_roster::{valid_client_id, ModSurfaceDetachReason};

use super::{ClientError, MobileEngineHandle};

impl MobileEngineHandle {
    pub(super) async fn set_mobile_ui_surface(
        &self,
        client_id: &str,
        surface: Option<UiSurfaceDto>,
    ) -> Result<(), ClientError> {
        if self.firer_cfg.scheduler_controller || self.firer_cfg.app_agent_host {
            return Err(ClientError::Rejected {
                message: "this host does not own an interactive conversation".into(),
            });
        }
        if !valid_client_id(client_id) || !matches!(surface, None | Some(UiSurfaceDto::Mobile)) {
            return Err(ClientError::Rejected {
                message: "invalid mobile UI client or surface".into(),
            });
        }
        let _gate = self.ui_surface_gate.lock().await;
        // This handle owns its orchestrator's roster. Its duplicate attach and
        // unknown detach operations are idempotent, including across resume.
        let orchestrator = &self.inner.orchestrator;
        if surface.is_some() {
            orchestrator
                .mod_ui_attach(client_id, ModRenderSurface::Mobile)
                .await;
        } else {
            orchestrator
                .mod_ui_detach(client_id, ModSurfaceDetachReason::Detach)
                .await;
        }
        Ok(())
    }
}
