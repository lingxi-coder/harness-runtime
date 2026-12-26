//! `PermissionMode` — top-level authorization mode that gates unmatched tool calls.
//!
//! Chat modes are separate from the internal Plan and Bubble agent policies.

use serde::{Deserialize, Serialize};

/// The active permission mode applied when no rule matches a tool call.
///
/// `Default` asks the user, `Plan` restricts to read-only operations,
/// `AcceptEdits` auto-allows file edits, `BypassPermissions` allows
/// everything (unless the killswitch is set), and `DontAsk` denies
/// everything that does not have an explicit allow rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PermissionMode {
    /// Ask the user before each unmatched tool call.
    Default,
    /// Internal restriction for a read-only planning agent.
    Plan,
    /// Auto-accept file edits without prompting.
    AcceptEdits,
    /// Allow everything (subject to the bypass killswitch).
    BypassPermissions,
    /// Deny everything that lacks an explicit allow rule.
    DontAsk,
    /// Internal: bubble the decision to a parent agent.
    Bubble,
    /// Classifier-driven auto-accept with denial-tracking fallback.
    Auto,
}

impl PermissionMode {
    /// Parse a user-selectable permission independently of the Plan workflow.
    #[must_use]
    pub fn from_chat_wire(mode: &str) -> Option<Self> {
        match mode {
            "default" | "manual" => Some(Self::Default),
            "acceptEdits" => Some(Self::AcceptEdits),
            "bypassPermissions" => Some(Self::BypassPermissions),
            "dontAsk" => Some(Self::DontAsk),
            "auto" => Some(Self::Auto),
            _ => None,
        }
    }

    /// Decode an internal tool policy, including restrictions on spawned agents.
    #[must_use]
    pub fn from_policy_wire(mode: &str) -> Option<Self> {
        match mode {
            "plan" => Some(Self::Plan),
            _ => Self::from_chat_wire(mode),
        }
    }

    /// Returns true when this mode may appear in user-facing configuration.
    #[must_use]
    pub fn is_external(self) -> bool {
        !matches!(self, Self::Bubble | Self::Plan)
    }

    /// The human-facing mode title shown in permission prompts, 1:1 with
    /// claude-code's `permissionModeTitle` → `getModeConfig(mode).title`
    /// (`PermissionMode.ts:46-83`). `Bubble` has no claude-code config entry
    /// (internal-only, never user-displayed) and falls back to `Default`.
    #[must_use]
    pub(crate) fn title(self) -> &'static str {
        match self {
            Self::Default | Self::Bubble => "Manual",
            Self::Plan => "Plan",
            Self::AcceptEdits => "Accept edits",
            Self::BypassPermissions => "Bypass Permissions",
            Self::DontAsk => "Don't Ask",
            Self::Auto => "Auto",
        }
    }

    /// Wire form of a live policy. The internal Bubble mode uses the default.
    #[must_use]
    pub fn wire_str(self) -> &'static str {
        match self {
            Self::Default | Self::Bubble => "default",
            Self::Plan => "plan",
            Self::AcceptEdits => "acceptEdits",
            Self::BypassPermissions => "bypassPermissions",
            Self::DontAsk => "dontAsk",
            Self::Auto => "auto",
        }
    }
}

/// Cycle through the available Chat permissions with Shift+Tab.
#[must_use]
pub fn next_permission_mode(
    current: PermissionMode,
    bypass_available: bool,
    can_cycle_to_auto: bool,
) -> PermissionMode {
    use PermissionMode::{AcceptEdits, Auto, BypassPermissions, Default};
    match current {
        Default => AcceptEdits,
        AcceptEdits if bypass_available => BypassPermissions,
        AcceptEdits | BypassPermissions if can_cycle_to_auto => Auto,
        _ => Default,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bubble_is_internal() {
        assert!(!PermissionMode::Bubble.is_external());
    }

    #[test]
    fn default_is_external() {
        assert!(PermissionMode::Default.is_external());
    }

    #[test]
    fn auto_is_external_and_modes_match_the_318_oracle() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../tests/fixtures/permission_modes_2_1_318.json"
        ))
        .unwrap();
        assert!(PermissionMode::Auto.is_external());
        for row in fixture["modeParsing"].as_array().unwrap() {
            assert_eq!(
                crate::permission_mode_from_cli_string(row["input"].as_str().unwrap()).wire_str(),
                row["expected"].as_str().unwrap()
            );
        }
    }

    #[test]
    fn titles_match_2_1_211_mode_config_map() {
        // MODE-TITLE-BYTES-05: the 2.1.211 `tyl` map gives plan.title="Plan"
        // and auto.title="Auto" (NOT "Plan Mode"/"Auto mode"); these titles are
        // interpolated verbatim into the `Current permission mode (${title})
        // requires approval for this ${tool} command` ask message.
        assert_eq!(PermissionMode::Default.title(), "Manual");
        assert_eq!(PermissionMode::Bubble.title(), "Manual");
        assert_eq!(PermissionMode::Plan.title(), "Plan");
        assert_eq!(PermissionMode::AcceptEdits.title(), "Accept edits");
        assert_eq!(
            PermissionMode::BypassPermissions.title(),
            "Bypass Permissions"
        );
        assert_eq!(PermissionMode::DontAsk.title(), "Don't Ask");
        assert_eq!(PermissionMode::Auto.title(), "Auto");
    }

    #[test]
    fn cycle_uses_only_available_chat_permissions() {
        use PermissionMode::{AcceptEdits, Auto, BypassPermissions, Default, DontAsk};
        for (bypass, auto, after_edits) in [
            (false, false, Default),
            (false, true, Auto),
            (true, false, BypassPermissions),
            (true, true, BypassPermissions),
        ] {
            let next = |mode| next_permission_mode(mode, bypass, auto);
            assert_eq!(next(Default), AcceptEdits);
            assert_eq!(next(AcceptEdits), after_edits);
            assert_eq!(next(BypassPermissions), if auto { Auto } else { Default });
            assert_eq!(next(DontAsk), Default);
            assert_eq!(next(Auto), Default);
        }
    }
}
