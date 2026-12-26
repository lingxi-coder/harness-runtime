//! Live Read checks use the session policy and the request's actual tool set.
use crate::result::{PermissionDecisionReason, PermissionResult};
use crate::PermissionBehavior;
use crate::PermissionMode;

/// Check the effective names used when assembling a prompt.
#[must_use]
pub fn edits_without_a_reader(tool_names: &[String]) -> bool {
    lingxi_core::host::read_auto_allow::edits_without_a_reader(
        tool_names.iter().map(String::as_str),
    )
}

/// Oracle `dh(e, n)`'s tail, given the policy's decision for a Read of the path.
///
/// ```js
/// if (r.behavior === "allow") return !0;
/// if (r.behavior !== "ask")   return !1;
/// if (n.mode !== "bypassPermissions") return !1;
/// return !(s?.type === "rule" && s.rule.ruleBehavior === "ask");
/// ```
///
/// The `ask` arm is the subtle one: an `ask` counts as readable ONLY under
/// `bypassPermissions`, and even there NOT when an explicit `ask` RULE produced
/// it — a user who wrote an ask rule for a path has said they want to be asked,
/// and bypass mode does not get to reinterpret that as consent.
#[must_use]
pub fn decision_permits_read(result: &PermissionResult, mode: PermissionMode) -> bool {
    match result {
        PermissionResult::Allow { .. } => true,
        PermissionResult::Deny { .. } => false,
        PermissionResult::Ask { reason, .. } => {
            if mode != PermissionMode::BypassPermissions {
                return false;
            }
            !matches!(
                reason,
                PermissionDecisionReason::MatchedRule { rule, .. }
                    if rule.behavior == PermissionBehavior::Ask
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::result::PermissionMetadata;

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_string()).collect()
    }

    /// `mh` is true ONLY for "has Edit, has no reader". Every other shape is
    /// false, and `kq` negates it — so a session with no Edit at all, or with
    /// either reader present, is never penalised by this half.
    #[test]
    fn edits_without_a_reader_is_narrow() {
        assert!(edits_without_a_reader(&names(&["Edit", "Bash"])));
        assert!(
            !edits_without_a_reader(&names(&["Edit", "Read"])),
            "Read present ⇒ the model could have read it"
        );
        assert!(
            !edits_without_a_reader(&names(&["Edit", "REPL"])),
            "REPL counts as a reader too"
        );
        assert!(
            !edits_without_a_reader(&names(&["Read", "Bash"])),
            "no Edit at all ⇒ this half does not apply"
        );
        assert!(!edits_without_a_reader(&[]));
    }

    fn ask(reason: PermissionDecisionReason) -> PermissionResult {
        PermissionResult::Ask {
            reason,
            prompt: crate::result::PermissionPrompt {
                title: String::new(),
                message: String::new().into(),
                options: vec![],
            },
            pending_classifier_check: None,
            metadata: PermissionMetadata::default(),
        }
    }

    fn mode_reason() -> PermissionDecisionReason {
        PermissionDecisionReason::PermissionMode {
            mode: PermissionMode::Default,
        }
    }

    /// allow ⇒ readable; deny ⇒ not. The uninteresting arms, pinned so a
    /// refactor cannot quietly invert them.
    #[test]
    fn allow_reads_and_deny_does_not() {
        let allow = PermissionResult::Allow {
            reason: mode_reason(),
            updated_input: None,
            update_destination: None,
            metadata: PermissionMetadata::default(),
        };
        assert!(decision_permits_read(&allow, PermissionMode::Default));

        let deny = PermissionResult::Deny {
            reason: mode_reason(),
            explanation: None,
            metadata: PermissionMetadata::default(),
        };
        assert!(!decision_permits_read(&deny, PermissionMode::Default));
        assert!(
            !decision_permits_read(&deny, PermissionMode::BypassPermissions),
            "bypass does not turn a DENY into a read"
        );
    }

    /// An `ask` counts as readable only under bypassPermissions.
    #[test]
    fn ask_reads_only_under_bypass() {
        let pending = ask(mode_reason());
        assert!(!decision_permits_read(&pending, PermissionMode::Default));
        assert!(!decision_permits_read(
            &pending,
            PermissionMode::AcceptEdits
        ));
        assert!(decision_permits_read(
            &pending,
            PermissionMode::BypassPermissions
        ));
    }

    /// …but NOT when an explicit `ask` RULE produced it. A user who wrote an ask
    /// rule for a path asked to be consulted; bypass mode does not get to read
    /// that as consent. This is the arm that fails OPEN if it is dropped.
    #[test]
    fn an_explicit_ask_rule_is_not_readable_even_under_bypass() {
        let rule = crate::rule::PermissionRule {
            value: crate::rule::PermissionRuleValue {
                tool_name: "Read".into(),
                rule_content: Some("./secret/**".into()),
                original_rule: None,
            },
            behavior: PermissionBehavior::Ask,
            source: crate::rule::PermissionRuleSource::Settings(
                lingxi_core::types::SettingsScope::User,
            ),
        };
        let by_rule = ask(PermissionDecisionReason::MatchedRule { rule: rule.clone() });
        assert!(
            !decision_permits_read(&by_rule, PermissionMode::BypassPermissions),
            "an explicit ask RULE keeps the path unreadable even in bypass mode"
        );

        let mut allow_rule = rule;
        allow_rule.behavior = PermissionBehavior::Allow;
        let by_allow_rule = ask(PermissionDecisionReason::MatchedRule { rule: allow_rule });
        assert!(
            decision_permits_read(&by_allow_rule, PermissionMode::BypassPermissions),
            "only an ASK rule is excluded; another rule that merely led to ask is not"
        );
    }
}
