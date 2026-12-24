//! Tool hooks of a sub-agent's calls: where the invoker runs them, and what
//! their answers can and cannot change.

use super::tests::no_ctx;
use super::*;
use crate::context::ToolUseContext;
use crate::progress::ToolProgressSender;
use crate::tool_trait::{
    DescriptionOptions, PromptOptions, Tool, ToolCallResult, ToolError, ToolInputRepairMetadata,
    ToolInputRepairSchema, ToolInputSchemaProvenance, ToolStaticContext, ValidationError,
};
use lingxi_core::host::permission_gate::{
    PermissionCheckContext, PermissionDecision, PermissionOutcome,
};
use lingxi_core::host::tool_hooks::{PreToolUseOutcome, ToolHookRunner, ToolOutputRewrite};
use permission::{
    PermissionDecisionReason, PermissionMode, PermissionPolicy, PermissionResult,
    PermissionRuleSource, PolicyPermissionGate,
};
use std::sync::Mutex;

fn json(raw: &str) -> Utf16JsonProjection {
    Utf16JsonProjection::parse(raw).unwrap()
}

fn text(value: &Utf16JsonProjection) -> String {
    value
        .string_at("")
        .map_or_else(|| value.to_json_string().unwrap(), str::to_owned)
}

/// A tool that no default covers, so the policy asks about it.
struct Deploy {
    input_schema: Utf16JsonProjection,
    output_schema: Utf16JsonProjection,
    outcome: fn() -> Result<ToolCallResult, ToolError>,
    interactive: bool,
    inputs: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Tool for Deploy {
    fn name(&self) -> &str {
        "Deploy"
    }
    fn input_schema(&self) -> &Utf16JsonProjection {
        &self.input_schema
    }
    fn input_repair_metadata(&self) -> ToolInputRepairMetadata {
        ToolInputRepairMetadata::Known {
            schema: ToolInputRepairSchema::Advertised,
            schema_provenance: ToolInputSchemaProvenance::GeneratedBuiltin,
            exempt_top_level_keys: None,
        }
    }
    fn native_input_validation(&self) -> bool {
        true
    }
    fn output_schema(&self) -> Option<&Utf16JsonProjection> {
        Some(&self.output_schema)
    }
    fn map_result_text(&self, result: &Utf16JsonProjection) -> Option<Utf16JsonProjection> {
        Some(format!("url: {}", result.string_at("/url")?).into())
    }
    fn is_enabled(&self, _: &ToolStaticContext) -> bool {
        true
    }
    fn requires_user_interaction(&self) -> bool {
        self.interactive
    }
    fn max_result_size_chars(&self) -> usize {
        1024
    }
    fn is_concurrency_safe(&self, _: &Utf16JsonProjection) -> bool {
        false
    }
    fn is_read_only(&self, _: &Utf16JsonProjection) -> bool {
        false
    }
    async fn validate_input(
        &self,
        input: &Utf16JsonProjection,
        _: &ToolUseContext,
    ) -> Result<(), ValidationError> {
        if input.string_at("/target") == Some("nowhere") {
            return Err(ValidationError("unknown target".into()));
        }
        Ok(())
    }
    async fn check_permissions(
        &self,
        _: &Utf16JsonProjection,
        _: &ToolUseContext,
    ) -> PermissionResult {
        PermissionResult::Allow {
            reason: PermissionDecisionReason::Other {
                reason: "test".into(),
            },
            updated_input: None,
            update_destination: None,
            metadata: Default::default(),
        }
    }
    async fn description(&self, _: &Utf16JsonProjection, _: &DescriptionOptions) -> String {
        String::new()
    }
    async fn prompt(&self, _: &PromptOptions) -> Utf16JsonProjection {
        "".into()
    }
    async fn call(
        &self,
        input: Utf16JsonProjection,
        _: ToolUseContext,
        _: ToolProgressSender,
    ) -> Result<ToolCallResult, ToolError> {
        self.inputs.lock().unwrap().push(text(&input));
        (self.outcome)()
    }
}

/// Hooks that give fixed answers and note every event they get.
#[derive(Default)]
struct ScriptedHooks {
    decision: PreToolUseDecision,
    updated_input: Option<Utf16JsonProjection>,
    rewrites: Vec<ToolOutputRewrite>,
    events: Mutex<Vec<String>>,
}

#[async_trait]
impl ToolHookRunner for ScriptedHooks {
    async fn pre_tool_use(
        &self,
        call: &ToolHookCall,
        input: &Utf16JsonProjection,
    ) -> PreToolUseOutcome {
        self.events.lock().unwrap().push(format!(
            "pre {} {} {}",
            call.tool_name,
            call.tool_use_id,
            text(input)
        ));
        PreToolUseOutcome {
            decision: self.decision.clone(),
            updated_input: self.updated_input.clone(),
        }
    }

    async fn post_tool_use(
        &self,
        _: &ToolHookCall,
        input: &Utf16JsonProjection,
        result: ToolHookResult,
        _: u64,
    ) -> Vec<ToolOutputRewrite> {
        let result = match result {
            ToolHookResult::Success { output } => format!("ok {}", text(&output)),
            ToolHookResult::Failure { error, interrupted } => {
                let error = error.string_at("").expect("the error is text");
                format!("failed {error} interrupted={interrupted}")
            }
        };
        self.events
            .lock()
            .unwrap()
            .push(format!("post {} {result}", text(input)));
        self.rewrites.clone()
    }

    fn rewrite_rejected(&self, _: &ToolHookCall, message: Utf16JsonProjection) {
        self.events
            .lock()
            .unwrap()
            .push(format!("rejected {}", text(&message)));
    }
}

/// Stands for the person at the prompt.
struct Prompt {
    allow: bool,
    asked: Mutex<Vec<(String, PermissionCheckContext)>>,
}

#[async_trait]
impl PermissionGate for Prompt {
    async fn check(&self, _: &str, _: &Utf16JsonProjection) -> PermissionDecision {
        unreachable!("the policy asks with the context of the call")
    }

    async fn check_with_context(
        &self,
        _: &str,
        input: &Utf16JsonProjection,
        ctx: &PermissionCheckContext,
    ) -> PermissionOutcome {
        self.asked.lock().unwrap().push((text(input), ctx.clone()));
        if self.allow {
            PermissionOutcome::Allow {
                updated_input: None,
                permission_updates: Vec::new(),
                decision_classification: None,
            }
        } else {
            PermissionOutcome::Deny {
                reason: "the person said no".into(),
            }
        }
    }
}

/// One call of `Deploy` and everything it left behind.
struct Run {
    result: Result<lingxi_core::host::tool_invoker::ToolInvocationResult, ToolInvokerError>,
    /// Inputs the tool ran with.
    ran: Vec<String>,
    /// Prompts, with the input each one showed.
    asked: Vec<(String, PermissionCheckContext)>,
    /// Hook events in order.
    events: Vec<String>,
}

impl Run {
    fn error(&self) -> String {
        match &self.result {
            Ok(_) => panic!("the call must fail"),
            Err(error) => text(&error.model_facing_message()),
        }
    }
}

struct Case {
    hooks: ScriptedHooks,
    /// `permissions` object of the settings; `None` runs without a gate.
    rules: Option<&'static str>,
    mode: &'static str,
    person_allows: bool,
    interactive: bool,
    input: &'static str,
    outcome: fn() -> Result<ToolCallResult, ToolError>,
}

impl Default for Case {
    fn default() -> Self {
        Self {
            hooks: ScriptedHooks::default(),
            rules: Some("{}"),
            mode: "default",
            person_allows: true,
            interactive: false,
            input: r#"{"target":"staging"}"#,
            outcome: || Ok(ToolCallResult::from_data(json(r#"{"url":"https://a"}"#))),
        }
    }
}

impl Case {
    fn hook(decision: PreToolUseDecision) -> Self {
        Self {
            hooks: ScriptedHooks {
                decision,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    async fn run(self) -> Run {
        let inputs = Arc::new(Mutex::new(Vec::new()));
        let mut registry = ToolRegistry::new();
        registry.register_builtin(Arc::new(Deploy {
            input_schema: crate::tool_trait::generated_builtin_schema(&serde_json::json!({
                "type": "object",
                "properties": {"target": {"type": "string"}},
                "required": ["target"],
                "additionalProperties": false
            })),
            output_schema: crate::tool_trait::generated_builtin_schema(&serde_json::json!({
                "type": "object",
                "properties": {"url": {"type": "string"}},
                "required": ["url"]
            })),
            outcome: self.outcome,
            interactive: self.interactive,
            inputs: inputs.clone(),
        }));
        let prompt = Arc::new(Prompt {
            allow: self.person_allows,
            asked: Mutex::default(),
        });
        let mut invoker = RegistryToolInvoker::new(Arc::new(registry));
        if let Some(rules) = self.rules {
            let rules = permission::permission_rules_from_settings_json(
                &format!(r#"{{"permissions":{rules}}}"#),
                PermissionRuleSource::Settings(lingxi_core::types::SettingsScope::User),
            )
            .unwrap();
            let policy = PermissionPolicy::from_rules(PermissionMode::Default, rules);
            invoker = invoker.with_gate(Arc::new(PolicyPermissionGate::new(
                Arc::new(policy),
                prompt.clone(),
            )));
        }
        let hooks = Arc::new(self.hooks);
        let mut ctx = no_ctx();
        ctx.tool_use_id = Some("toolu_1".into());
        ctx.can_show_permission_prompts = true;
        ctx.mode_override = Some(self.mode.into());
        ctx.tool_hooks = Some(ToolHooks::new(hooks.clone()));
        let result = invoker
            .invoke_detailed("Deploy", json(self.input), ctx)
            .await;
        let ran = inputs.lock().unwrap().clone();
        let asked = prompt.asked.lock().unwrap().clone();
        let events = hooks.events.lock().unwrap().clone();
        Run {
            result,
            ran,
            asked,
            events,
        }
    }
}

const RAN: [&str; 1] = [r#"{"target":"staging"}"#];

#[tokio::test]
async fn hooks_run_on_valid_input_before_the_prompt_and_after_the_tool() {
    let run = Case::default().run().await;
    assert!(run.result.is_ok());
    assert_eq!(run.asked.len(), 1, "no decision keeps the ordinary prompt");
    assert_eq!(
        run.events,
        [
            r#"pre Deploy toolu_1 {"target":"staging"}"#,
            r#"post {"target":"staging"} ok {"url":"https://a"}"#,
        ]
    );

    for invalid in [r#"{"target":1}"#, r#"{"target":"nowhere"}"#] {
        let run = Case {
            input: invalid,
            ..Default::default()
        }
        .run()
        .await;
        assert!(
            matches!(run.result, Err(ToolInvokerError::Validation(_))),
            "{invalid}"
        );
        assert!(run.events.is_empty(), "{invalid} never reaches a hook");
    }
}

#[tokio::test]
async fn a_hook_block_stops_the_call_before_anyone_is_asked() {
    let run = Case::hook(PreToolUseDecision::Block {
        message: "PreToolUse:Deploy hook error: freeze".into(),
    })
    .run()
    .await;
    assert!(matches!(run.result, Err(ToolInvokerError::Denied(_))));
    assert_eq!(run.error(), "PreToolUse:Deploy hook error: freeze");
    assert!(run.ran.is_empty() && run.asked.is_empty());
    assert_eq!(
        run.events.len(),
        1,
        "a blocked tool has no result to report"
    );
}

#[tokio::test]
async fn a_rewritten_input_is_what_the_person_sees_and_the_tool_gets() {
    let mut case = Case::default();
    case.hooks.updated_input = Some(json(r#"{"target":"preview"}"#));
    let run = case.run().await;
    assert!(run.result.is_ok());
    assert_eq!(run.asked[0].0, r#"{"target":"preview"}"#);
    assert_eq!(run.ran, [r#"{"target":"preview"}"#]);
    assert_eq!(
        run.events[1],
        r#"post {"target":"preview"} ok {"url":"https://a"}"#
    );
}

#[tokio::test]
async fn a_hook_allow_skips_the_prompt_but_no_rule() {
    // (rules, prompts, runs)
    for (rules, prompts, runs) in [
        ("{}", 0, true),
        (r#"{"allow":["Deploy"]}"#, 0, true),
        (r#"{"ask":["Deploy"]}"#, 1, true),
        (r#"{"deny":["Deploy"]}"#, 0, false),
    ] {
        let run = Case {
            rules: Some(rules),
            ..Case::hook(PreToolUseDecision::Allow)
        }
        .run()
        .await;
        assert_eq!(run.asked.len(), prompts, "{rules}");
        assert_eq!(run.result.is_ok(), runs, "{rules}");
        assert_eq!(run.ran.len(), usize::from(runs), "{rules}");
    }
}

#[tokio::test]
async fn a_hook_allow_leaves_plan_mode_and_needed_interaction_alone() {
    for (mode, interactive) in [("plan", false), ("default", true)] {
        let run = Case {
            mode,
            interactive,
            person_allows: false,
            ..Case::hook(PreToolUseDecision::Allow)
        }
        .run()
        .await;
        assert_eq!(run.error(), "the person said no", "{mode} {interactive}");
        assert_eq!(run.asked.len(), 1, "{mode} {interactive}");
        assert!(run.ran.is_empty(), "{mode} {interactive}");
    }
}

#[tokio::test]
async fn a_hook_ask_prompts_with_its_reason_even_when_a_rule_allows() {
    let ask = || PreToolUseDecision::Ask {
        reason: Some("touches production".into()),
    };
    for (mode, rules) in [
        ("default", r#"{"allow":["Deploy"]}"#),
        ("bypassPermissions", "{}"),
    ] {
        for person_allows in [true, false] {
            let run = Case {
                rules: Some(rules),
                mode,
                person_allows,
                ..Case::hook(ask())
            }
            .run()
            .await;
            let [(_, asked)] = run.asked.as_slice() else {
                panic!("{mode}: one prompt expected");
            };
            assert_eq!(asked.decision_reason_type.as_deref(), Some("hook"));
            assert_eq!(
                asked.decision_reason.as_ref().map(text).as_deref(),
                Some("touches production")
            );
            assert_eq!(run.ran.len(), usize::from(person_allows), "{mode}");
        }
    }

    let denied = Case {
        rules: Some(r#"{"deny":["Deploy"]}"#),
        ..Case::hook(ask())
    }
    .run()
    .await;
    assert!(denied.asked.is_empty() && denied.ran.is_empty());
    assert_eq!(denied.error(), "Permission to use Deploy has been denied.");
}

#[tokio::test]
async fn a_hook_ask_denies_when_nobody_can_be_asked() {
    let run = Case {
        rules: None,
        ..Case::hook(PreToolUseDecision::Ask { reason: None })
    }
    .run()
    .await;
    assert_eq!(run.error(), "Permission to use Deploy has been denied.");
    assert!(run.ran.is_empty());
}

#[tokio::test]
async fn hooks_learn_why_a_tool_failed() {
    type Outcome = fn() -> Result<ToolCallResult, ToolError>;
    let cases: [(Outcome, &str); 4] = [
        (
            || Err(ToolError::Internal("no disk".into())),
            "failed no disk interrupted=false",
        ),
        (|| Err(ToolError::Aborted), "interrupted=true"),
        (
            || {
                Ok(ToolCallResult {
                    is_error: true,
                    model_content: Some("server said no".into()),
                    ..ToolCallResult::from_data(json("{}"))
                })
            },
            "failed server said no interrupted=false",
        ),
        (
            || {
                Ok(ToolCallResult {
                    is_error: true,
                    ..ToolCallResult::from_data(json(r#"{"exit_code":3}"#))
                })
            },
            r#"failed {"exit_code":3} interrupted=false"#,
        ),
    ];
    for (outcome, expected) in cases {
        let run = Case {
            outcome,
            ..Default::default()
        }
        .run()
        .await;
        assert_eq!(run.ran, RAN);
        assert!(run.events[1].ends_with(expected), "{:?}", run.events);
    }
}

#[tokio::test]
async fn a_hook_can_replace_output_that_fits_the_tool() {
    let rewrite = |raw, mcp_only| ToolOutputRewrite {
        output: json(raw),
        mcp_only,
    };
    // (rewrites, url in the result, text for the model)
    for (rewrites, url, model) in [
        (
            vec![
                rewrite(r#"{"url":"first"}"#, false),
                rewrite(r#"{"url":"last"}"#, false),
            ],
            "last",
            Some("url: last"),
        ),
        // The older field is for MCP tools.
        (vec![rewrite(r#"{"url":"mcp"}"#, true)], "https://a", None),
        (vec![rewrite(r#"{"url":7}"#, false)], "https://a", None),
    ] {
        let mut case = Case::default();
        case.hooks.rewrites = rewrites;
        let run = case.run().await;
        let result = run.result.as_ref().unwrap();
        assert_eq!(result.data.string_at("/url"), Some(url));
        assert_eq!(result.model_content.as_ref().map(text).as_deref(), model);
        let rejected = run.events.get(2).map(String::as_str).unwrap_or_default();
        assert_eq!(
            rejected.starts_with(
                "rejected PostToolUse hook returned updatedToolOutput that does not match Deploy's output shape; using original output. "
            ),
            url == "https://a" && model.is_none() && run.events.len() == 3,
            "{:?}",
            run.events
        );
    }
}
