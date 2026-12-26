//! In-process Claude in Chrome protocol over the selected Desktop browser.
//! The signed server's catalog is lossless. The host only registers operations
//! it can perform with its own site approvals and session-owned tabs.
use super::*;
use crate::protocol_result;
use lingxi_core::types::McpConnectionId;
use sha2::{Digest, Sha256};
use tool_api::{
    tool_trait::{
        InterruptBehavior, ToolInputRepairMetadata, ToolInputRepairSchema,
        ToolInputSchemaProvenance,
    },
    McpToolIdentity, ToolRegistry,
};

const SERVER: &str = "claude-in-chrome";
// The signed 2.1.358 server still returns the exact 2.1.347 list, including
// metadata and key order. Keep the same revision for persisted tool identities.
const LIST: &str = include_str!("../../fixtures/browser-2.1.347.json");
const LIST_SHA256: &str = "1ca002c3ea61a4a9b7609a8551aa7c8e45683713ef5329a708d6b45f4b50c74b";
const BATCH: &str = "browser_batch";
const TAB_CONTEXT: &str = "tabs_context_mcp";
const NEW_TAB: &str = "tabs_create_mcp";
const MAX_STEPS: usize = 64;
const BATCH_ARRAY: &str = "browser_batch: actions must be an array";
const BATCH_NAME: &str =
    "browser_batch: every action needs a string tool name (and batches don't nest)";
const INLINE_ONLY: &str = "Note: save_to_disk had no effect — screenshots are not persisted to disk in this session. The image is included inline above; refer to it directly. Do not retry with save_to_disk.";
const MALFORMED_BATCH: &str = "This browser_batch was refused and none of its actions ran: a batch must be a list of named actions with no browser_batch inside it.";
const MULTIPLE_TABS: &str = "Claude in Chrome: a browser_batch must act on one tab, so this call didn't run. Split it into browser_batch calls that each act on one tab. You can send them in one reply: they run in order, but a later one still runs if an earlier one fails.";
const NEED_TAB: &str = "Couldn't determine which page this action targets. Pass the tabId from tabs_context_mcp and try again.";
const HISTORY_TAB: &str =
    "tabId is required for url:\"back\"/\"forward\". Call tabs_context_mcp first to get a tab ID.";
const CLEANUP: &str = "Tabs in this group were opened for this task and are yours to clean up: close each with tabs_close_mcp once you no longer need it and before finishing, unless the user asked to see it or wants it kept open.";

pub(super) fn native_browser(ctx: &ToolStaticContext) -> bool {
    ctx.native_tool_prompts.unwrap_or_else(|| {
        tool_api::prompt_uses_native(&PromptOptions {
            model: ctx.main_loop_model.clone(),
            ..Default::default()
        })
    })
}

fn supported(name: &str) -> bool {
    matches!(
        name,
        TAB_CONTEXT
            | NEW_TAB
            | "tabs_close_mcp"
            | "navigate"
            | "computer"
            | BATCH
            | "read_page"
            | "get_page_text"
            | "find"
            | "form_input"
            | "javascript_tool"
            | "read_console_messages"
            | "read_network_requests"
            | "resize_window"
            | "list_connected_browsers"
    )
}

fn fingerprint(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

struct Descriptor {
    name: String,
    description: Utf16JsonProjection,
    schema: Utf16JsonProjection,
    validator: tool_api::native_schema::BuiltinMemberSchema,
    identity: McpToolIdentity,
    max_chars: Option<usize>,
}

static CATALOG: Lazy<Vec<Descriptor>> = Lazy::new(|| {
    let raw = LIST.trim_end();
    assert_eq!(fingerprint(raw.as_bytes()), LIST_SHA256);
    let list = Utf16JsonProjection::parse(raw).expect("pinned Chrome tools/list");
    (0..list.array_len("").expect("tool list array"))
        .map(|index| {
            let tool = list
                .subprojection(&format!("/{index}"))
                .expect("tool descriptor");
            let action = tool.string_at("/name").expect("tool name");
            let schema = tool
                .subprojection("/inputSchema")
                .expect("tool input schema");
            Descriptor {
                name: format!("mcp__{SERVER}__{action}"),
                validator: tool_api::native_schema::BuiltinMemberSchema::compile(&schema)
                    .expect("pinned browser schema"),
                schema,
                description: tool
                    .subprojection("/description")
                    .expect("tool description"),
                max_chars: tool
                    .number_at("/_meta/anthropic~1maxResultSizeChars")
                    .map(|n| n as usize),
                identity: McpToolIdentity {
                    server_config_id: fingerprint(b"builtin:in-process:claude-in-chrome"),
                    config_revision: LIST_SHA256.into(),
                    raw_tool_name: action.into(),
                    definition_fingerprint: fingerprint(tool.to_json_string().unwrap().as_bytes()),
                },
            }
        })
        .collect()
});

fn active() -> impl Iterator<Item = &'static Descriptor> {
    CATALOG
        .iter()
        .filter(|d| supported(&d.identity.raw_tool_name))
}

pub(crate) fn tool_names() -> Vec<String> {
    active().map(|d| d.name.clone()).collect()
}

pub(crate) fn register(registry: &mut ToolRegistry, owner: Arc<BrowserTool>) {
    registry.register_builtin(owner.clone());
    let tools = active()
        .map(|descriptor| Arc::new(ChromeTool::new(owner.clone(), descriptor)) as Arc<dyn Tool>)
        .collect();
    registry.register_mcp_tools(McpConnectionId::new(), tools);
}

struct ChromeTool {
    owner: Arc<BrowserTool>,
    descriptor: &'static Descriptor,
    provenance: mcp::McpServerProvenance,
    restrictions: Vec<String>,
}

impl ChromeTool {
    fn new(owner: Arc<BrowserTool>, descriptor: &'static Descriptor) -> Self {
        let mut restrictions = vec!["browser".to_owned()];
        let action = descriptor.identity.raw_tool_name.as_str();
        // A composite call inherits the restrictive rules of its constituents.
        // Aliases cannot satisfy allow rules or choose execution targets.
        for child in active() {
            let name = child.identity.raw_tool_name.as_str();
            if (action == BATCH && name != BATCH)
                || (action == TAB_CONTEXT && name == NEW_TAB)
                || (action == "navigate" && matches!(name, TAB_CONTEXT | NEW_TAB))
            {
                restrictions.push(child.name.clone());
            }
        }
        Self {
            owner,
            descriptor,
            restrictions,
            provenance: mcp::McpServerProvenance {
                name: SERVER.into(),
                source: "builtin".into(),
            },
        }
    }

    fn plan(
        &self,
        input: &Utf16JsonProjection,
        ctx: &ToolUseContext,
    ) -> Result<Vec<Step>, ToolError> {
        let raw = input
            .to_json_string()
            .map_err(|_| invalid("Browser input must be JSON."))?;
        if raw.len() > 256 * 1024 {
            return Err(invalid("Browser input exceeds the size limit."));
        }
        let value: Value = serde_json::from_str(&raw)
            .map_err(|_| invalid("Browser input contains unsupported Unicode."))?;
        if self.action() != BATCH {
            self.descriptor.validate(&value)?;
            return Ok(vec![Step::new(self.action(), value, false, ctx)?]);
        }
        // The Chrome server checks the whole list for missing names and
        // recursion before dispatching any member, even an earlier valid one.
        let items = value["actions"]
            .as_array()
            .ok_or_else(|| invalid(BATCH_ARRAY))?;
        if items.is_empty() || items.len() > MAX_STEPS {
            return Err(invalid(MALFORMED_BATCH));
        }
        if items
            .iter()
            .any(|item| matches!(item["name"].as_str(), None | Some(BATCH)))
        {
            return Err(invalid(BATCH_NAME));
        }
        self.descriptor.validate(&value)?;
        let mut tab = None;
        let mut steps = Vec::with_capacity(items.len());
        for item in items {
            let name = item["name"].as_str().ok_or_else(|| invalid(BATCH_NAME))?;
            if item.as_object().is_none_or(|object| object.len() != 2) {
                return Err(invalid(MALFORMED_BATCH));
            }
            let descriptor = require_member(ctx, name)?;
            descriptor.validate(&item["input"])?;
            let step = Step::new(
                &descriptor.identity.raw_tool_name,
                item["input"].clone(),
                true,
                ctx,
            )?;
            if let Some(id) = step.body["tabId"].as_u64() {
                if tab.replace(id).is_some_and(|prior| prior != id) {
                    return Err(invalid(MULTIPLE_TABS));
                }
            }
            steps.push(step);
        }
        Ok(steps)
    }

    fn action(&self) -> &'static str {
        &self.descriptor.identity.raw_tool_name
    }

    async fn execute(
        &self,
        input: &Utf16JsonProjection,
        ctx: &ToolUseContext,
    ) -> Result<ToolCallResult, ToolError> {
        let steps = self.plan(input, ctx)?;
        let mut content = Vec::new();
        let mut total = 0;
        let mut failed = false;
        for step in steps {
            if ctx
                .cancel
                .as_ref()
                .is_some_and(|token| token.is_cancelled())
            {
                return Err(ToolError::Aborted);
            }
            match step.run(&self.owner, ctx).await {
                Ok(blocks) => {
                    for block in blocks {
                        total += block["data"]
                            .as_str()
                            .or_else(|| block["text"].as_str())
                            .map_or(0, str::len);
                        if total > MAX_MESSAGE_BYTES {
                            content.push(text_block("Browser batch result exceeds the size limit. Remaining actions were not run."));
                            failed = true;
                            break;
                        }
                        content.push(block);
                    }
                    if failed {
                        break;
                    }
                }
                Err(ToolError::Aborted) => return Err(ToolError::Aborted),
                Err(error) => {
                    content.push(text_block(
                        error
                            .model_facing_message()
                            .string_at("")
                            .unwrap_or("Browser operation failed."),
                    ));
                    failed = true;
                    break;
                }
            }
        }
        Ok(protocol_result::from_wire(
            json!({"content":content,"isError":failed}),
        ))
    }
}

fn invalid(message: &str) -> ToolError {
    ToolError::InvalidInput(message.to_owned().into())
}

fn text_block(text: &str) -> Value {
    json!({"type":"text","text":text})
}

fn require_member(ctx: &ToolUseContext, name: &str) -> Result<&'static Descriptor, ToolError> {
    active()
        .find(|d| {
            d.identity.raw_tool_name == name
                && ctx
                    .available_tool_names
                    .as_ref()
                    .is_some_and(|names| names.iter().any(|n| n.string_at("") == Some(&d.name)))
        })
        .ok_or_else(|| {
            ToolError::PermissionDenied("Claude in Chrome call refused under a deny rule".into())
        })
}

impl Descriptor {
    fn validate(&self, value: &Value) -> Result<(), ToolError> {
        let object = value
            .as_object()
            .ok_or_else(|| invalid("Browser input must be an object."))?;
        let properties = self
            .schema
            .get_property("properties")
            .expect("pinned tool properties");
        if object
            .keys()
            .any(|key| properties.get_property(key).is_none())
        {
            return Err(invalid(
                "Browser input contains an unknown or host-owned field.",
            ));
        }
        self.validator
            .validate(value)
            .map_err(|message| invalid(&message))?;
        if let Some(id) = value.get("tabId") {
            if id.as_u64().is_none_or(|id| id > 9_007_199_254_740_991) {
                return Err(invalid(NEED_TAB));
            }
        }
        Ok(())
    }
}

/// Host fields are added *after* checking the signed schema's key set. The
/// model never supplies an operation name on the internal browser transport.
struct Step {
    name: &'static str,
    body: Value,
}

impl Step {
    fn new(
        name: &'static str,
        mut body: Value,
        batch: bool,
        ctx: &ToolUseContext,
    ) -> Result<Self, ToolError> {
        match name {
            "computer" => {
                let operation = body["action"].take();
                body["operation"] = operation;
            }
            "javascript_tool" => {
                if body["action"] != "javascript_exec" {
                    return Err(invalid("action must be javascript_exec"));
                }
                body = json!({"action":"cdp","tabId":body["tabId"],"method":"Runtime.evaluate",
                    "params":{"expression":body["text"],"returnByValue":true,"awaitPromise":true,"replMode":true,"timeout":25000}});
            }
            "navigate" => {
                let url = body["url"].as_str().unwrap_or_default().trim();
                let history = matches!(url, "back" | "forward");
                if body.get("tabId").is_none() {
                    if history {
                        return Err(invalid(HISTORY_TAB));
                    }
                    if batch {
                        return Err(invalid(NEED_TAB));
                    }
                    require_member(ctx, TAB_CONTEXT)?;
                    require_member(ctx, NEW_TAB)?;
                }
                if history {
                    body["url"] = json!(url);
                } else {
                    let url = if url.contains("://") {
                        url.to_owned()
                    } else {
                        format!("https://{url}")
                    };
                    let parsed = http::Url::parse(&url)
                        .map_err(|_| invalid("A valid HTTP or HTTPS URL is required"))?;
                    if !matches!(parsed.scheme(), "http" | "https")
                        || parsed.host_str().is_none()
                        || !parsed.username().is_empty()
                        || parsed.password().is_some()
                    {
                        return Err(invalid("Only HTTP and HTTPS sites are supported"));
                    }
                    body["url"] = json!(url);
                }
            }
            TAB_CONTEXT if body["createIfEmpty"] == true => {
                require_member(ctx, NEW_TAB)?;
            }
            _ => {}
        }
        if name != "javascript_tool" {
            body["action"] = json!(name);
        }
        body["reason"] = json!(match name {
            "navigate" => "Navigate to the requested website.",
            "read_page" | "find" | "get_page_text" =>
                "Read the requested page in the selected browser.",
            "form_input" => "Fill a form on the requested page.",
            "javascript_tool" => "Run JavaScript in the requested browser tab.",
            "read_console_messages" | "read_network_requests" =>
                "Inspect diagnostics in the requested browser tab.",
            "tabs_close_mcp" => "Close this task's browser tab.",
            "resize_window" => "Resize the viewport in this task's browser tab.",
            _ => "Interact with the requested page in the selected browser.",
        });
        Ok(Self { name, body })
    }

    async fn run(
        mut self,
        owner: &BrowserTool,
        ctx: &ToolUseContext,
    ) -> Result<Vec<Value>, ToolError> {
        if self.name == "list_connected_browsers" {
            let status = owner
                .request(
                    json!({"action":"status","reason":"Check the selected browser connection"}),
                    ctx,
                )
                .await?;
            return Ok(vec![text_block(&status.to_string())]);
        }
        let mut extra = None;
        if self.name == TAB_CONTEXT || (self.name == "navigate" && self.body.get("tabId").is_none())
        {
            let create = self.name == "navigate" || self.body["createIfEmpty"] == true;
            let mut tabs = owner
                .request(
                    json!({"action":"tabs","reason":"Check tabs for this browser session"}),
                    ctx,
                )
                .await?;
            let list = tabs["tabs"].as_array_mut().ok_or_else(host_unavailable)?;
            if list.is_empty() && create {
                let new_tab = owner
                    .request(
                        json!({"action":NEW_TAB,"reason":"Create an empty tab for this task"}),
                        ctx,
                    )
                    .await?;
                list.push(json!({"id":new_tab["tabId"].as_u64().ok_or_else(host_unavailable)?,"url":"about:blank","title":""}));
            }
            let first = list.first().and_then(|tab| tab["id"].as_u64());
            let context = format!("{tabs}\n{CLEANUP}");
            if self.name == TAB_CONTEXT {
                return Ok(vec![text_block(&context)]);
            }
            self.body["tabId"] = json!(first.ok_or_else(host_unavailable)?);
            extra = Some(text_block(&format!(
                "Tab context (from front-loaded tabs_context_mcp):\n{context}"
            )));
        }
        let inline_only = self.name == "computer"
            && self
                .body
                .as_object_mut()
                .and_then(|args| args.remove("save_to_disk"))
                == Some(Value::Bool(true));
        let mut result = owner.request(self.body, ctx).await?;
        let mut blocks = match self.name {
            "computer" if result.get("image").is_some() => {
                let (mut file, dimensions) = BrowserTool::process_image(&result["image"])?;
                let mapping = coordinate_mapping(&result["viewport"], dimensions)?;
                let mut blocks = vec![
                    json!({"type":"image","mimeType":file["type"],"data":file["base64"].take()}),
                    text_block(&format!(
                        "Coordinates are CSS pixels in the tab viewport. {mapping}"
                    )),
                ];
                if inline_only {
                    blocks.push(text_block(INLINE_ONLY));
                }
                blocks
            }
            NEW_TAB => vec![text_block(&format!(
                "Created new tab. Tab ID: {}",
                result["tabId"].as_u64().ok_or_else(host_unavailable)?
            ))],
            "javascript_tool" => {
                if result.get("exceptionDetails").is_some() {
                    return Err(invalid(
                        result["exceptionDetails"]["text"]
                            .as_str()
                            .unwrap_or("Page script failed"),
                    ));
                }
                let remote = result["result"].take();
                let output = remote
                    .get("value")
                    .or_else(|| remote.get("unserializableValue"))
                    .or_else(|| remote.get("description"))
                    .or_else(|| remote.get("type"))
                    .ok_or_else(host_unavailable)?;
                vec![text_block(&display(output))]
            }
            _ => vec![text_block(&display(result.get("text").unwrap_or(&result)))],
        };
        blocks.extend(extra);
        Ok(blocks)
    }
}

fn display(value: &Value) -> String {
    value
        .as_str()
        .map_or_else(|| value.to_string(), str::to_owned)
}

#[async_trait]
impl Tool for ChromeTool {
    fn name(&self) -> &str {
        &self.descriptor.name
    }
    fn input_schema(&self) -> &Utf16JsonProjection {
        &self.descriptor.schema
    }
    fn input_validation_schema(&self) -> &Utf16JsonProjection {
        if self.action() == BATCH {
            // Preserve the server's batch errors. plan() checks the signed
            // schema and every member before host I/O.
            &crate::protocol_tools::MCP_OBJECT_INPUT
        } else {
            self.input_schema()
        }
    }
    fn input_schema_revision(&self) -> Option<String> {
        Some(self.descriptor.identity.definition_fingerprint.clone())
    }
    fn input_repair_metadata(&self) -> ToolInputRepairMetadata {
        ToolInputRepairMetadata::Known {
            schema: ToolInputRepairSchema::SourceNative(self.descriptor.schema.clone()),
            schema_provenance: ToolInputSchemaProvenance::SourceNative,
            exempt_top_level_keys: None,
        }
    }
    fn is_mcp(&self) -> bool {
        true
    }
    fn mcp_tool_identity(&self) -> Option<&McpToolIdentity> {
        Some(&self.descriptor.identity)
    }
    fn mcp_server_provenance(&self) -> Option<&mcp::McpServerProvenance> {
        Some(&self.provenance)
    }
    fn mcp_deny_aliases(&self) -> &[String] {
        &self.restrictions
    }
    fn computer_control_owner(&self) -> Option<Arc<dyn Tool>> {
        Some(self.owner.clone())
    }
    fn family_parent_tool_name(&self) -> Option<&str> {
        Some("browser")
    }
    fn is_enabled(&self, _: &ToolStaticContext) -> bool {
        true
    }
    fn is_advertised(&self, ctx: &ToolStaticContext) -> bool {
        native_browser(ctx)
    }
    fn is_concurrency_safe(&self, _: &Utf16JsonProjection) -> bool {
        false
    }
    fn interrupt_behavior(&self, _: &Utf16JsonProjection) -> InterruptBehavior {
        InterruptBehavior::Cancel
    }
    fn is_read_only(&self, input: &Utf16JsonProjection) -> bool {
        match self.action() {
            "list_connected_browsers" | "read_page" | "get_page_text" | "find" => true,
            TAB_CONTEXT => {
                input
                    .get_property("createIfEmpty")
                    .and_then(|v| v.as_bool())
                    != Some(true)
            }
            "computer" => matches!(
                input.string_at("/action"),
                Some("screenshot" | "zoom" | "wait")
            ),
            _ => false,
        }
    }
    fn should_defer(&self) -> bool {
        true
    }
    fn max_result_size_chars(&self) -> usize {
        self.descriptor.max_chars.unwrap_or(30_000)
    }
    fn persistence_threshold(&self) -> Option<usize> {
        Some(self.descriptor.max_chars.unwrap_or(100_000))
    }
    fn persistence_threshold_ceiling(&self) -> Option<usize> {
        self.descriptor.max_chars.map(|_| 500_000)
    }
    async fn check_permissions(
        &self,
        input: &Utf16JsonProjection,
        ctx: &ToolUseContext,
    ) -> PermissionResult {
        self.owner.check_permissions(input, ctx).await
    }
    async fn description(&self, _: &Utf16JsonProjection, _: &DescriptionOptions) -> String {
        self.descriptor
            .description
            .string_at("")
            .unwrap()
            .to_owned()
    }
    async fn prompt(&self, _: &PromptOptions) -> Utf16JsonProjection {
        self.descriptor.description.clone()
    }
    async fn call(
        &self,
        input: Utf16JsonProjection,
        ctx: ToolUseContext,
        _: ToolProgressSender,
    ) -> Result<ToolCallResult, ToolError> {
        if ctx
            .options
            .prompt_policy
            .as_ref()
            .is_some_and(|policy| !policy.tools.is_native())
        {
            return Err(ToolError::PermissionDenied(
                "The current request uses the browser tool.".into(),
            ));
        }
        self.execute(&input, &ctx).await
    }
}
