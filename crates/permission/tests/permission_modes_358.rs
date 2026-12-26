//! Replay the 2.1.358 loopback samples through the same policy snapshot and
//! execution phase as the orchestrator. No tools or provider are needed here.
use lingxi_core::host::permission_gate::{
    NativeAutoClassifierVerdict as Review, PermissionCheckContext, PermissionGate,
    PermissionResolution,
};
use lingxi_core::types::utf16_json::Utf16JsonProjection;
use permission::classifier::{AutoModeClassifierVerdict, LoopPermissionClassifier};
use permission::{
    DenyOnAskGate, FsRoots, PermissionMode, PermissionPolicy, PermissionRuleSource,
    PolicyPermissionGate,
};
use std::sync::Arc;

struct SideReview;
#[async_trait::async_trait]
impl LoopPermissionClassifier for SideReview {
    async fn classify(
        &self,
        _: &str,
        _: &Utf16JsonProjection,
        _: &[permission::host_context::HostContextRecord],
        _: &[Utf16JsonProjection],
    ) -> AutoModeClassifierVerdict {
        AutoModeClassifierVerdict::Deny {
            score: 1.0,
            reason: "Fixture verdict.".into(),
            hard: false,
        }
    }
}

fn review(case: &serde_json::Value) -> Option<Review> {
    let status = case.get("status")?;
    if status.is_null() {
        return Some(Review::MissingReview);
    }
    let call = &status["tool_uses"]["tool_headless_1"];
    Some(match (call["type"].as_str(), call["outcome"].as_str()) {
        (Some("evaluated"), Some("flagged")) => Review::Flagged {
            explanation: call["explanation"].as_str().map(str::to_owned),
        },
        (Some("evaluated"), Some("not_flagged")) => Review::Allow,
        (Some("skipped"), _) => Review::Skipped,
        (Some("unavailable"), _) => Review::NoVerdict {
            reason: "the server returned none".into(),
        },
        (None, None) => Review::MissingCall,
        _ => panic!("unrecognized fixture result {call}"),
    })
}

#[tokio::test]
async fn three_mode_loopback_decisions() {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/permissions_2_1_358.json")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    std::fs::write(cwd.join("fixture.txt"), "fixture").unwrap();
    let mut failures = Vec::new();
    for case in fixture["cases"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        let mode = match case["mode"].as_str().unwrap() {
            "default" => PermissionMode::Default,
            "auto" => PermissionMode::Auto,
            "bypassPermissions" => PermissionMode::BypassPermissions,
            _ => panic!("out of scope"),
        };
        let raw = serde_json::json!({"permissions":case["permissions"]});
        let rules = permission::loader::permission_rules_from_settings_json(
            &raw.to_string(),
            PermissionRuleSource::Settings(lingxi_core::types::SettingsScope::User),
        )
        .unwrap();
        let policy = PermissionPolicy::from_rules(mode, rules)
            .with_roots(FsRoots {
                cwd: cwd.clone(),
                home: None,
                lingxi_home: cwd.join("state"),
            })
            .with_classify_all_shell(id == "allShell");
        let gate = PolicyPermissionGate::new(Arc::new(policy), Arc::new(DenyOnAskGate));
        assert!(gate
            .loop_classifier_handle()
            .set(Arc::new(SideReview))
            .is_ok());
        let name = case["tool"]["name"].as_str().unwrap();
        let input = Utf16JsonProjection::from_serde_value(&case["tool"]["input"]).unwrap();
        let ctx = PermissionCheckContext {
            native_auto_classifier_verdict: review(case),
            is_non_interactive_session: true,
            ..Default::default()
        };
        let evaluation = gate.check_mod_query(name, &input, &ctx).await.unwrap();
        let result = gate
            .resolve_tool_check_execution(name, &input, &ctx, &evaluation)
            .await
            .unwrap();
        let denied = case["outcome"] == "deny";
        let matches_decision = match &result {
            PermissionResolution::Allow { .. } => !denied,
            PermissionResolution::Deny {
                reason,
                decision_reason_type,
                decision_reason,
                ..
            } => {
                if case["reasonType"] == "classifier" {
                    let expected = case["message"]
                        .as_str()
                        .unwrap()
                        .replace("Claude Code", branding::PRODUCT_NAME);
                    reason.string_at("") == Some(expected.as_str())
                        && decision_reason_type.as_deref() == Some("classifier")
                        && decision_reason.as_ref().and_then(|s| s.string_at(""))
                            == case["reason"].as_str()
                } else if id == "deny" {
                    reason.string_at("") == case["message"].as_str()
                } else {
                    matches!(id, "denyRead" | "denyWrite")
                }
            }
            PermissionResolution::Ask | PermissionResolution::AskWithContext { .. } => {
                // The captured host could not answer. Preserve the Ask for
                // interactive callers, distinct from a rule or classifier denial.
                let ask = evaluation.verdict.reason.as_ref();
                let message = if id == "none" {
                    gate.native_no_approval_diagnostic(name, &input, &ctx, ask)
                } else {
                    gate.native_unanswered_ask(name, &input, &ctx, ask)
                };
                let expected = case["message"]
                    .as_str()
                    .unwrap_or_default()
                    .replace("$CWD", cwd.to_str().unwrap())
                    .replace(
                        "Claude requested permissions",
                        &format!("{} requested permissions", branding::PRODUCT_NAME),
                    );
                if message.as_ref().and_then(|m| m.string_at("")) != Some(expected.as_str()) {
                    failures.push(format!(
                        "{mode:?}/{id}: ask message {:?}, expected {expected}",
                        message.as_ref().and_then(|m| m.string_at(""))
                    ));
                }
                denied
                    && !matches!(id, "deny" | "denyRead" | "denyWrite")
                    && case["reasonType"] != "classifier"
            }
        };
        if !matches_decision {
            failures.push(format!("{mode:?}/{id}: {result:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
