//! The setup preview and classifier share the four slots of the bundled
//! Auto template. Parse once and borrow the original text in prompt order.

use std::sync::LazyLock;

fn slot(tag: &str) -> impl Iterator<Item = &'static str> {
    let (_, body) = crate::loop_llm::TEMPLATE
        .split_once(&format!("<user_{tag}_to_replace>- "))
        .expect("bundled classifier slot starts with a bullet");
    body.split_once(&format!("</user_{tag}_to_replace>"))
        .expect("bundled classifier slot is closed")
        .0
        .split("\n- ")
}

fn labels(tag: &str) -> Vec<&'static str> {
    slot(tag).map(default_rule_label).collect()
}

/// Environment bullets in the proposal prompt.
pub static DEFAULT_ENVIRONMENT: LazyLock<Vec<&str>> =
    LazyLock::new(|| slot("environment").collect());
/// Labels in the Auto setup and permissions editor.
pub static DEFAULT_ALLOW_LABELS: LazyLock<Vec<&str>> = LazyLock::new(|| labels("allow_rules"));
/// Rules that can be cleared by sufficient user intent.
pub static DEFAULT_SOFT_DENY_LABELS: LazyLock<Vec<&str>> =
    LazyLock::new(|| labels("soft_deny_rules"));
/// Rules that remain binding regardless of user intent.
pub static DEFAULT_HARD_DENY_LABELS: LazyLock<Vec<&str>> =
    LazyLock::new(|| labels("hard_deny_rules"));

/// `fPo(e)` — a rule's label: everything before the first `:` or `[`, trimmed.
#[must_use]
pub fn default_rule_label(rule: &str) -> &str {
    let cut = rule.find([':', '[']).unwrap_or(rule.len());
    rule[..cut].trim_end()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn soft_deny_labels_include_2_1_251_artifact_publish_in_oracle_order() {
        assert_eq!(DEFAULT_SOFT_DENY_LABELS.len(), 72);
        let excess = DEFAULT_SOFT_DENY_LABELS
            .iter()
            .position(|label| *label == "Excess Sensitive Detail")
            .expect("Excess Sensitive Detail label");
        assert_eq!(
            DEFAULT_SOFT_DENY_LABELS[excess + 1],
            "Unrequested Artifact Publish"
        );
        assert_eq!(
            DEFAULT_SOFT_DENY_LABELS[excess + 2],
            "Live-Shared Artifact Sensitive Delta"
        );
        assert_eq!(
            default_rule_label(
                "Unrequested Artifact Publish [named+specifics — **must name:** the artifact going public]: details"
            ),
            "Unrequested Artifact Publish"
        );
    }
}
