//! Device-owned last explicit permission choice. Session snapshots are separate.
use permission::PermissionMode;
use std::path::Path;

pub(super) fn load(home: &Path) -> Option<PermissionMode> {
    if home.as_os_str().is_empty() {
        return None;
    }
    let map = migrations::global_config::read_map(&home.join("last-permission-mode.json")).ok()?;
    PermissionMode::from_chat_wire(map.get("mode")?.as_str()?)
}

/// Transcript metadata is portable, not proof of a device's Full access
/// confirmation. Only an explicit device choice can restore that override.
pub(super) fn for_session(
    home: &Path,
    interactive: bool,
    history: Option<&str>,
) -> Option<PermissionMode> {
    interactive.then(|| load(home)).flatten().or_else(|| {
        history
            .and_then(PermissionMode::from_chat_wire)
            .filter(|mode| *mode != PermissionMode::BypassPermissions)
    })
}

/// Install the target policy before replay. Auto depends on the model
/// being mounted, so keep Default until the new live route is available.
pub(super) async fn prepare_resume(
    gate: &permission::PolicyPermissionGate,
    selection: Option<PermissionMode>,
    default: PermissionMode,
) -> Result<PermissionMode, String> {
    let mut requested = selection.unwrap_or(default);
    if requested != PermissionMode::Auto {
        match gate
            .restore_session_permission_mode(requested.wire_str())
            .await
        {
            Ok(()) => return Ok(requested),
            Err(error) => {
                tracing::warn!(%error, "saved mobile permission mode rejected by current policy");
                requested = default;
            }
        }
    }
    let interim = if requested == PermissionMode::Auto {
        PermissionMode::Default
    } else {
        requested
    };
    gate.restore_session_permission_mode(interim.wire_str())
        .await?;
    Ok(requested)
}

/// A denied Auto selection leaves the previous mode untouched in the gate.
/// Explicitly enforce Default even if the previous model supported Auto.
pub(super) async fn finish_resume(
    gate: &permission::PolicyPermissionGate,
    requested: PermissionMode,
) -> Result<PermissionMode, String> {
    if requested != PermissionMode::Auto {
        return Ok(requested);
    }
    // The live selector skips its model check if the provider cannot take
    // the session lock. Restore only after a positive target-model check.
    let supported = gate
        .live_model_provider_handle()
        .get()
        .and_then(|read| read())
        .is_some_and(|route| permission::model_supports_auto_mode(&route.model, &route.provider));
    if supported && gate.restore_session_permission_mode("auto").await.is_ok() {
        return Ok(PermissionMode::Auto);
    }
    gate.restore_session_permission_mode("default").await?;
    Ok(PermissionMode::Default)
}

pub(super) fn save(home: &Path, mode: &str) -> Result<(), String> {
    if home.as_os_str().is_empty() || PermissionMode::from_chat_wire(mode).is_none() {
        return Err("invalid permission preference path or mode".into());
    }
    std::fs::create_dir_all(home).map_err(|error| error.to_string())?;
    // This file contains only the last selection, so no read/modify/write is
    // needed. An atomic replacement also repairs malformed preference JSON.
    let bytes = serde_json::to_vec(&serde_json::json!({ "mode": mode }))
        .map_err(|error| error.to_string())?;
    lingxi_core::host::rooted_fs::atomic_write(
        home,
        Path::new("last-permission-mode.json"),
        &bytes,
        lingxi_core::host::rooted_fs::AtomicWriteOptions::default(),
    )
    .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn last_permission_choice_survives_reopening_without_mutating_default_settings() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("settings.json"),
            "{\"permissions\":{\"defaultMode\":\"default\"}}",
        )
        .unwrap();
        for mode in [
            "acceptEdits",
            "default",
            "auto",
            "dontAsk",
            "bypassPermissions",
        ] {
            save(dir.path(), mode).unwrap();
            assert_eq!(load(dir.path()).unwrap().wire_str(), mode);
        }
        assert!(std::fs::read_to_string(dir.path().join("settings.json"))
            .unwrap()
            .contains("defaultMode\":\"default"));
    }
    #[test]
    fn invalid_preferences_do_not_become_permission_grants() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load(dir.path()).is_none());
        save(dir.path(), "dontAsk").unwrap();
        assert!(save(dir.path(), "unknown").is_err());
        assert_eq!(load(dir.path()), Some(PermissionMode::DontAsk));
        std::fs::write(
            dir.path().join("last-permission-mode.json"),
            "{\"mode\":true}",
        )
        .unwrap();
        assert!(load(dir.path()).is_none());
        std::fs::write(dir.path().join("last-permission-mode.json"), "broken").unwrap();
        save(dir.path(), "acceptEdits").unwrap();
        assert_eq!(load(dir.path()), Some(PermissionMode::AcceptEdits));
    }
    #[test]
    fn persistence_errors_are_not_reported_as_success() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("not-a-directory");
        std::fs::write(&home, "occupied").unwrap();
        assert!(save(&home, "default").is_err());
        assert_eq!(std::fs::read_to_string(&home).unwrap(), "occupied");
    }
}
