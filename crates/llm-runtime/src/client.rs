use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::{
    validate_capabilities, AuthStrategy, ClientConfig, Credential, CredentialConfig,
    CredentialProvider, CredentialScope, EnvCredentialProvider, LlmError, LlmRequest, MediaRoute,
    ModelListing, ModelRegistry, ProtocolFamily, ProviderId, ProviderRequest,
    ProviderStreamTransport, Route, Transport,
};

/// Host-owned catalog projection. Implementations preserve user settings and
/// return a validated immutable execution snapshot for new operations.
pub trait ModelRuntimeSource: std::fmt::Debug + Send + Sync {
    fn current(&self, template: &ModelRuntime) -> Arc<ModelRuntime>;
    fn rebind_accounts(&self, captured: &ModelRuntime) -> Arc<ModelRuntime> {
        Arc::new(captured.clone())
    }
}

/// Identity of the authenticated count request. The correlation ID can change
/// on a re-prepare without affecting what the endpoint counts.
fn exact_count_key(
    call: &lingxi_llm_client::PreparedCall,
    account_generation: Option<u64>,
    credential_revision: Option<u64>,
) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let request = call.request();
    let mut hash = Sha256::new();
    let mut field = |bytes: &[u8]| {
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    };
    field(call.profile().profile_name.as_bytes());
    for revision in [account_generation, credential_revision] {
        if let Some(revision) = revision {
            field(&revision.to_le_bytes());
        } else {
            field(&[]);
        }
    }
    field(request.method.as_bytes());
    field(request.url.as_bytes());
    field(&request.body);
    for (name, value) in &request.headers {
        if !name.eq_ignore_ascii_case("x-client-request-id") {
            field(name.as_bytes());
            field(value.as_bytes());
        }
    }
    hash.finalize().into()
}

/// Host execution composition: immutable routing, request-local credentials,
/// and shared SDK clients. Protocol execution and stream assembly belong to SDK.
#[derive(Debug, Clone)]
pub struct ModelRuntime {
    source: Option<Arc<dyn ModelRuntimeSource>>,
    account_pool: Option<Arc<crate::accounts::AccountPool>>,
    account_routing_version: Option<(Arc<str>, u64)>,
    cache: Arc<crate::execution::ClientCache>,
    registry: Arc<ModelRegistry>,
    routes: Arc<BTreeMap<String, RouteEntry>>,
    credentials: Option<Arc<dyn CredentialProvider>>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RouteEntry {
    identity_generation: Option<u64>,
    profile: lingxi_llm_client::protocol::ProviderProfile,
    prompt_provider_id: String,
    protocol: ProtocolFamily,
    provider_id: ProviderId,
    auth: AuthStrategy,
    credential: CredentialConfig,
    base_url: String,
    signing: Option<crate::SigningConfig>,
    supports_websockets: bool,
    websocket_connect_timeout_ms: Option<u64>,
}

impl RouteEntry {
    fn matches_native_endpoint(&self, request: &LlmRequest) -> bool {
        request
            .execution
            .native_anthropic_base_url_fingerprint
            .as_deref()
            .is_some_and(|fingerprint| {
                fingerprint
                    == lingxi_llm_client::files::provider_file_endpoint_fingerprint(&self.base_url)
            })
    }

    fn effective_protocol(&self, route: &crate::registry::ResolvedRoute) -> ProtocolFamily {
        lingxi_llm_client::providers::github_copilot::responses_protocol_override(
            &route.profile_name,
            &self.protocol,
            &route.request_model,
        )
        .unwrap_or(self.protocol)
    }
}

/// Project local discovery into ordinary function schemas for generic routes.
fn portable_local_tool_discovery(
    request: &LlmRequest,
) -> Result<std::borrow::Cow<'_, LlmRequest>, LlmError> {
    use lingxi_llm_client::protocol::{ContentBlock, JsonPayload};
    let has_local_defer = request.input.hosted_openai_tool_search().is_none()
        && request.input.hosted_openrouter_tool_search().is_none()
        && request.input.tools.iter().any(|tool| tool.defer_loading);
    let has_references = request
        .input
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .any(|block| {
            let ContentBlock::ToolResult {
                blocks: Some(blocks),
                ..
            } = block
            else {
                return false;
            };
            (0..blocks.array_len("").unwrap_or(0)).any(|index| {
                blocks.array_item(index).is_some_and(|item| {
                    item.string_at("/type").as_deref() == Some("tool_reference")
                })
            })
        });
    if !has_local_defer && !has_references {
        return Ok(std::borrow::Cow::Borrowed(request));
    }
    let mut request = request.clone();
    // Explicit SDK hosted-search requests retain their own provider contract.
    // Local Harness discovery does not manufacture a hosted-search descriptor.
    if request.input.hosted_openai_tool_search().is_none()
        && request.input.hosted_openrouter_tool_search().is_none()
    {
        for tool in &mut request.input.tools {
            tool.defer_loading = false;
        }
    }
    for message in &mut request.input.messages {
        for block in &mut message.content {
            if let ContentBlock::ToolResult {
                blocks: Some(blocks),
                ..
            } = block
            {
                let Some(count) = blocks.array_len("") else {
                    continue;
                };
                let mut items = Vec::with_capacity(count);
                let mut changed = false;
                for index in 0..count {
                    let item = blocks.array_item(index).expect("valid array index");
                    if item.string_at("/type").as_deref() == Some("tool_reference") {
                        changed = true;
                        let name = item.string_at("/tool_name").unwrap_or_default();
                        items.push(
                            JsonPayload::from_generated_value(&serde_json::json!({
                                "type": "text", "text": format!("Tool available: {name}")
                            }))
                            .map_err(|error| {
                                LlmError::InvalidRequest {
                                    message: error.to_string(),
                                }
                            })?,
                        );
                    } else {
                        items.push(item);
                    }
                }
                if changed {
                    *blocks = JsonPayload::array_from_items(
                        &items,
                        lingxi_llm_client::exact_json::JsonEncoding::JavaScript,
                    )
                    .map_err(crate::upstream::error)?;
                }
            }
        }
    }
    Ok(std::borrow::Cow::Owned(request))
}

/// Pure physical-input projection shared by generation, counting and fit
/// estimates. Borrow unchanged inputs; only a real route/content rewrite owns
/// a clone, with replay provenance and exact-string positions kept together.
fn project_route_input<'a>(
    request: &'a LlmRequest,
    protocol: ProtocolFamily,
    route: &crate::registry::ResolvedRoute,
    profile: &lingxi_llm_client::protocol::ProviderProfile,
    auth: AuthStrategy,
) -> Result<std::borrow::Cow<'a, LlmRequest>, LlmError> {
    let mut projected = std::borrow::Cow::Borrowed(request);
    let native_route_admitted = request
        .execution
        .native_anthropic_base_url_fingerprint
        .as_ref()
        .is_some_and(|fingerprint| {
            *fingerprint
                == lingxi_llm_client::files::provider_file_endpoint_fingerprint(&profile.base_url)
        });
    if request
        .input
        .messages
        .iter()
        .any(crate::service::is_per_turn_effort_marker)
        && !should_project_native_per_turn_effort(
            &route.provider_id,
            protocol,
            native_route_admitted,
            request.execution.anthropic_request_kind,
            &route.request_model,
            crate::model::thinking_binding_controls::native_b6_disabled(),
        )
    {
        let mut retained = request.clone();
        retained.input.messages.clear();
        let mut positions = lingxi_llm_client::message_projection::MessageProjectionMap::default();
        for (source, message) in request.input.messages.iter().enumerate() {
            if crate::service::is_per_turn_effort_marker(message) {
                positions
                    .insert_message(source, Vec::new())
                    .map_err(crate::upstream::error)?;
                continue;
            }
            let target = retained.input.messages.len();
            positions
                .insert_message(source, vec![target])
                .map_err(crate::upstream::error)?;
            for block in 0..message.content.len() {
                positions
                    .insert((source, block), vec![(target, block)])
                    .map_err(crate::upstream::error)?;
            }
            retained.input.messages.push(message.clone());
        }
        crate::request_projection::apply(request, &mut retained, &positions)?;
        projected = std::borrow::Cow::Owned(retained);
    }
    if let Some(source) = projected.execution.input_protocol.filter(|source| {
        lingxi_llm_client::replay::native_family(*source)
            != lingxi_llm_client::replay::native_family(protocol)
    }) {
        projected = std::borrow::Cow::Owned(crate::upstream::adapt_request(
            projected.as_ref(),
            source,
            protocol,
        )?);
    }
    if !crate::anthropic_extra_body::is_anthropic(protocol) {
        if let std::borrow::Cow::Owned(native) = crate::local_tool_search::project(
            projected.as_ref(),
            profile,
            &route.request_model,
            auth,
        )? {
            projected = std::borrow::Cow::Owned(native);
        }
        if let std::borrow::Cow::Owned(portable) =
            portable_local_tool_discovery(projected.as_ref())?
        {
            projected = std::borrow::Cow::Owned(portable);
        }
    }
    if let Some(host_id) = projected.execution.anthropic_user_id.as_deref() {
        let input_id = projected.input.metadata.string_at("/user_id");
        if protocol.is_anthropic_family() && input_id.is_none() {
            let metadata =
                crate::protocol::anthropic_user_id_metadata(&projected.input.metadata, host_id)?;
            projected.to_mut().input.metadata = metadata;
        } else if !protocol.is_anthropic_family() && input_id.as_deref() == Some(host_id) {
            let metadata = projected
                .input
                .metadata
                .without_object_field("user_id")
                .map_err(crate::upstream::error)?;
            projected.to_mut().input.metadata = metadata;
        }
    }
    // The host's automatic Claude mode belongs to its source codec. A
    // different target uses its own automatic default and retains an explicit
    // portable effort selection.
    if !protocol.is_anthropic_family()
        && projected.execution.automatic_thinking_budget
        && projected.input.thinking.as_ref().is_some_and(|thinking| {
            matches!(
                thinking.mode,
                Some(
                    lingxi_llm_client::protocol::ThinkingMode::Adaptive
                        | lingxi_llm_client::protocol::ThinkingMode::Enabled
                )
            ) || thinking.budget.is_some()
        })
    {
        projected.to_mut().set_reasoning(None);
    }
    let reasoning_block = |block: &lingxi_llm_client::protocol::ContentBlock| {
        matches!(
            block,
            lingxi_llm_client::protocol::ContentBlock::Thinking { .. }
                | lingxi_llm_client::protocol::ContentBlock::RedactedThinking { .. }
        )
    };
    if !route.capabilities.reasoning
        && (projected.input.thinking.is_some()
            || projected
                .input
                .messages
                .iter()
                .any(|message| message.content.iter().any(reasoning_block)))
    {
        let request = projected.to_mut();
        request.input.thinking = None;
        crate::model::thinking_signature::retain_input_blocks(
            request,
            |_, block| !reasoning_block(block),
            None,
        );
    }
    // A route can discard an automatically requested schema before encoding.
    // Fit estimates and exact counts must see that same input, while retaining
    // the caller's canonical schema for a later supported fallback route.
    if crate::structured_output::disabled_for(
        projected.as_ref(),
        &route.provider_id,
        protocol,
        &route.request_model,
        route.capabilities.structured_output,
        crate::anthropic_extra_body::body(projected.as_ref(), protocol),
    ) {
        projected.to_mut().input.output_format = lingxi_llm_client::protocol::OutputFormat::Text;
    }
    Ok(projected)
}

fn credential_scope(entry: &RouteEntry, profile_name: &str) -> CredentialScope {
    let mut scope = CredentialScope::new(entry.provider_id.clone(), profile_name)
        .with_route(entry.base_url.clone(), entry.protocol);
    scope.expected_identity_generation = entry.identity_generation;
    match &entry.credential {
        CredentialConfig::HostManaged { id } | CredentialConfig::Static { id } => {
            scope.with_credential_id(id.clone())
        }
        CredentialConfig::None | CredentialConfig::Env { .. } => scope,
    }
}

fn selected_auth(entry: &RouteEntry, credential: Option<&Credential>) -> AuthStrategy {
    if credential_scope(entry, &entry.profile.profile_name).selects_anthropic_auth() {
        match credential {
            Some(Credential::ApiKey(_)) => return AuthStrategy::ApiKey,
            Some(Credential::AnthropicOAuth { .. } | Credential::BearerToken(_)) => {
                return AuthStrategy::OAuthBearer;
            }
            _ => {}
        }
    }
    entry.auth
}

fn uses_session_subscription(scope: &CredentialScope, credential: Option<&Credential>) -> bool {
    scope.selects_anthropic_auth()
        && matches!(credential,
        Some(Credential::AnthropicOAuth { access_token, scopes }) if !access_token.is_empty()
            && lingxi_llm_client::auth::oauth::anthropic::subscription_from_scopes(scopes))
}

fn plain_text_message_content_for_execution(execution: &crate::ExecutionContext) -> bool {
    use lingxi_llm_client::providers::anthropic::request_policy::AnthropicRequestKind;

    execution.classifier_system_blocks
        || (execution.anthropic_request_kind == AnthropicRequestKind::SideQuery
            && execution.query_source.as_deref() == Some("insights")
            && execution.enable_prompt_caching == Some(false))
}

fn source_scalar_user_content_indices(request: &LlmRequest) -> std::collections::BTreeSet<usize> {
    // Anthropic's codec emits input.messages one-for-one, including native
    // in-conversation system rows; input.system is a separate top-level field.
    let sources = &request.execution.request_content_source_ids;
    if sources.len() != request.input.messages.len() {
        return Default::default();
    }
    request
        .input
        .messages
        .iter()
        .zip(sources)
        .enumerate()
        .filter_map(|(index, (message, blocks))| {
            if message.role != lingxi_llm_client::protocol::MessageRole::User
                || message.content.len() != 1
                || blocks.len() != 1
                || blocks[0].len() != 1
            {
                return None;
            }
            blocks[0]
                .iter()
                .next()
                .filter(|id| request.execution.scalar_user_content_ids.contains(id))
                .map(|_| index)
        })
        .collect()
}

fn append_native_per_turn_effort_marker(
    request: &mut LlmRequest,
    effort: lingxi_llm_client::providers::anthropic::types::AnthropicMessageEffort,
) {
    use lingxi_llm_client::protocol::{ConversationMessage, MessageRole};
    use lingxi_llm_client::providers::anthropic::types::AnthropicMessageOptions;

    if request.execution.request_content_source_ids.len() == request.input.messages.len() {
        request
            .execution
            .request_content_source_ids
            .push(Vec::new());
    } else {
        request.execution.request_content_source_ids.clear();
    }
    request.input.messages.push(
        ConversationMessage {
            role: MessageRole::System,
            content: Vec::new(),
            native_options: Vec::new(),
        }
        .with_anthropic_options(AnthropicMessageOptions {
            effort: Some(effort),
            ..AnthropicMessageOptions::default()
        }),
    );
}

/// The history projection already expresses effort transitions. Reconcile a
/// late change to the current request without replaying an unchanged level.
fn reconcile_per_turn_effort(
    request: &mut LlmRequest,
    effort: lingxi_llm_client::providers::anthropic::types::AnthropicMessageEffort,
    protocol: ProtocolFamily,
    inherit_history: bool,
) {
    use lingxi_llm_client::protocol::MessageRole;

    let messages = &mut request.input.messages;
    let Some(user) = messages
        .iter()
        .rposition(|row| row.role == MessageRole::User)
    else {
        return;
    };
    let (history, active) = messages.split_at_mut(user + 1);
    if active.iter().any(|row| row.role == MessageRole::Assistant) {
        return;
    }
    if let Some(row) = active.iter_mut().rev().find(|row| {
        row.role == MessageRole::System
            && row
                .anthropic_options()
                .is_some_and(|options| options.effort.is_some())
            && (protocol != ProtocolFamily::FoundryClaude
                || crate::service::is_per_turn_effort_marker(row))
    }) {
        let mut options = row.anthropic_options().cloned().unwrap_or_default();
        options.effort = Some(effort);
        *row = row.clone().with_anthropic_options(options);
        return;
    }
    if inherit_history {
        let previous = history
            .iter()
            .rev()
            .filter(|row| row.role == MessageRole::System)
            .find_map(|row| row.anthropic_options()?.effort);
        if previous == Some(effort) {
            return;
        }
    }
    append_native_per_turn_effort_marker(request, effort);
}

/// An initial announcement is real message content. Empty control records
/// still defer to the SDK's usual last user / tool-result breakpoint.
fn cache_headless_announcement(request: &mut LlmRequest) -> bool {
    use lingxi_llm_client::protocol::{
        CacheBreakpoint, CachePosition, CacheTtl, ContentBlock, MessageRole,
    };
    let Some((index, last)) = request.input.messages.iter().enumerate().next_back() else {
        return false;
    };
    if last.role != MessageRole::System
        || !matches!(
            last.content.as_slice(),
            [ContentBlock::Text { .. } | ContentBlock::TextJsUtf16 { .. }]
        )
        || !last
            .anthropic_options()
            .is_some_and(|o| o.effort.is_some() && o.clear_at.is_none())
    {
        return false;
    }
    let position = CachePosition::Message { index, block: 0 };
    let points = &mut request.input.prompt_cache.breakpoints;
    if !points.iter().any(|point| point.position == position) {
        points.push(CacheBreakpoint {
            position,
            ttl: CacheTtl::FiveMinutes,
            scope: None,
        });
    }
    true
}

fn native_message_effort(
    value: &lingxi_llm_client::protocol::JsonPayload,
) -> Option<lingxi_llm_client::providers::anthropic::types::AnthropicMessageEffort> {
    use lingxi_llm_client::providers::anthropic::types::AnthropicMessageEffort as Effort;

    match value.string_at("")?.as_str() {
        "low" => Some(Effort::Low),
        "medium" => Some(Effort::Medium),
        "high" => Some(Effort::High),
        "xhigh" => Some(Effort::XHigh),
        "max" => Some(Effort::Max),
        _ => None,
    }
}

fn supports_native_per_turn_effort_route(
    provider_id: &ProviderId,
    protocol: ProtocolFamily,
) -> bool {
    protocol == ProtocolFamily::FoundryClaude
        || (provider_id == &ProviderId::AnthropicFirstParty
            && protocol == ProtocolFamily::AnthropicMessages)
}

fn should_project_native_per_turn_effort(
    provider_id: &ProviderId,
    protocol: ProtocolFamily,
    native_route_admitted: bool,
    request_kind: lingxi_llm_client::providers::anthropic::request_policy::AnthropicRequestKind,
    model: &str,
    experimental_betas_disabled: bool,
) -> bool {
    if experimental_betas_disabled
        || request_kind
            != lingxi_llm_client::providers::anthropic::request_policy::AnthropicRequestKind::Main
        || !lingxi_llm_client::providers::anthropic::supports_per_message_effort(model)
    {
        return false;
    }

    protocol == ProtocolFamily::FoundryClaude
        || (native_route_admitted
            && provider_id == &ProviderId::AnthropicFirstParty
            && protocol == ProtocolFamily::AnthropicMessages)
}

struct ServiceAuthenticator(ModelRuntime);

#[async_trait::async_trait]
impl lingxi_llm_client::Authenticator for ServiceAuthenticator {
    async fn apply(
        &self,
        request: &mut lingxi_llm_client::HttpRequest,
        profile: &lingxi_llm_client::protocol::ProviderProfile,
        credential: Option<&lingxi_llm_client::protocol::Secret<String>>,
    ) -> Result<(), lingxi_llm_client::protocol::LlmError> {
        use lingxi_llm_client::protocol::AuthStrategy as WireAuth;

        if let Some(credential) = credential {
            // Resource references inherit the operation's account scope. Never
            // authenticate them with a different account from the host store.
            let authenticator: &dyn lingxi_llm_client::Authenticator = match profile.auth {
                WireAuth::ApiKey => &lingxi_llm_client::ApiKeyAuthenticator,
                WireAuth::Bearer | WireAuth::OAuthBearer | WireAuth::GcpToken => {
                    &lingxi_llm_client::BearerAuthenticator
                }
                WireAuth::CopilotBearer
                | WireAuth::ChatGptOAuth
                | WireAuth::ChatGptPlan
                | WireAuth::AwsSigV4
                | WireAuth::AzureToken
                | WireAuth::None => {
                    return Err(
                        lingxi_llm_client::protocol::LlmError::UnsupportedCapability {
                            message: format!(
                                "explicit service credentials are unsupported for {:?} authentication on profile {:?}",
                                profile.auth, profile.profile_name
                            ),
                        },
                    );
                }
            };
            authenticator
                .apply(request, profile, Some(credential))
                .await?;

            return Ok(());
        }
        self.0
            .authenticate_wire(
                &profile.profile_name,
                request,
                std::time::SystemTime::now(),
                None,
            )
            .await
            .map_err(crate::execution::wire_error)
    }
}

/// Polling knobs for [`ModelRuntime::wait_for_file_active`]. The defaults
/// (2s interval, 300s budget) are this crate's own convenience choice — there
/// is no claude-code/codex counterpart to pin against; tune per call site.
#[derive(Debug, Clone, Copy)]
pub struct FileActivationPoll {
    /// Delay between consecutive status requests.
    pub interval: Duration,
    /// Total budget before giving up with [`LlmError::Transport`].
    pub max_wait: Duration,
}

impl Default for FileActivationPoll {
    fn default() -> Self {
        Self {
            interval: Duration::from_secs(2),
            max_wait: Duration::from_secs(300),
        }
    }
}

pub use lingxi_llm_client::websocket::ResponsesWebSocketRequestSnapshot;
pub use lingxi_llm_client::ResponsesSession;

impl ModelRuntime {
    pub(crate) fn output_token_limits_in(
        &self,
        model: &str,
        profile: Option<&str>,
    ) -> Result<lingxi_llm_client::client::OutputTokenLimits, LlmError> {
        if self.source.is_some() {
            return self.current().output_token_limits_in(model, profile);
        }
        self.registry.output_token_limits_in(model, profile)
    }

    /// Resolve the output budget against the exact selected route profile and
    /// provider-local model id. This preserves route metadata such as an
    /// application output default while keeping the SDK as the policy owner.
    pub(crate) fn resolve_output_budget_in(
        &self,
        model: &str,
        profile: Option<&str>,
        requested: Option<u32>,
    ) -> Result<lingxi_llm_client::client::ResolvedOutputBudget, LlmError> {
        if self.source.is_some() {
            return self
                .current()
                .resolve_output_budget_in(model, profile, requested);
        }
        let route = self.registry.resolve_in(model, profile)?;
        let entry = self
            .routes
            .get(&route.profile_name)
            .ok_or(LlmError::ModelUnavailable)?;
        let selected = entry
            .profile
            .models
            .iter()
            .find(|row| {
                row.request_model == route.request_model
                    && row.display_model == route.display_model
                    && row.billing_model == route.pricing_model.billing_model
            })
            .ok_or(LlmError::ModelUnavailable)?;
        let context = lingxi_llm_client::CodecContext::for_model(
            &entry.profile,
            selected,
            lingxi_llm_client::RequestMode::Complete,
        );
        lingxi_llm_client::client::resolve_output_budget(
            context.profile(),
            &route.request_model,
            requested,
        )
        .map_err(crate::upstream::error)
    }

    /// Resolve prompt identity from one immutable route/catalog snapshot.
    pub fn prompt_target(
        &self,
        model: &str,
        profile: Option<&str>,
        mode: lingxi_core::host::session_context::ConversationMode,
    ) -> Result<lingxi_core::host::prompt_policy::PromptTarget, LlmError> {
        if self.source.is_some() {
            return self.current().prompt_target(model, profile, mode);
        }
        let route = self.registry.resolve_in(model, profile)?;
        let entry = self
            .routes
            .get(&route.profile_name)
            .ok_or(LlmError::ModelUnavailable)?;
        let selected = entry
            .profile
            .models
            .iter()
            .find(|selected| {
                selected.request_model == route.request_model
                    && selected.display_model == route.display_model
                    && selected.billing_model == route.pricing_model.billing_model
            })
            .ok_or(LlmError::ModelUnavailable)?;
        Ok(lingxi_core::host::prompt_policy::PromptTarget::from_route(
            mode,
            &entry.prompt_provider_id,
            &route.request_model,
            selected
                .foundry
                .as_ref()
                .map(|foundry| foundry.model_id.as_str()),
            selected.metadata.family.as_deref(),
            Some(&route.profile_name),
        ))
    }

    /// Resolve the SDK wire family before adapting durable history. Per-model
    /// protocol selection is provider-owned, while the host selects the route.
    pub fn protocol_for_model(
        &self,
        model: &str,
        profile: Option<&str>,
    ) -> Result<ProtocolFamily, LlmError> {
        if self.source.is_some() {
            return self.current().protocol_for_model(model, profile);
        }
        let route = self.registry.resolve_in(model, profile)?;
        let entry = self
            .routes
            .get(&route.profile_name)
            .ok_or(LlmError::ModelUnavailable)?;
        Ok(entry.effective_protocol(&route))
    }

    /// Whether this exact route can use the Responses WebSocket transport.
    /// This uses the same resolved profile and effective protocol as request
    /// preparation, without loading credentials or constructing a request.
    pub fn supports_responses_websocket(
        &self,
        model: &str,
        profile: Option<&str>,
    ) -> Result<bool, LlmError> {
        if self.source.is_some() {
            return self.current().supports_responses_websocket(model, profile);
        }
        let route = self.registry.resolve_in(model, profile)?;
        let entry = self
            .routes
            .get(&route.profile_name)
            .ok_or(LlmError::ModelUnavailable)?;
        Ok(entry.supports_websockets
            && self.protocol_for_model(model, profile)? == ProtocolFamily::OpenAiResponses)
    }

    pub(crate) fn fast_account_identity(
        &self,
        model: &str,
        profile: Option<&str>,
    ) -> Result<crate::model::fast_admission::Account, LlmError> {
        let route = self.registry.resolve_in(model, profile)?;
        let entry = self
            .routes
            .get(&route.profile_name)
            .ok_or(LlmError::ModelUnavailable)?;
        let first_party = route.provider_id == ProviderId::AnthropicFirstParty
            && entry.protocol == ProtocolFamily::AnthropicMessages
            && entry.base_url.trim_end_matches('/') == "https://api.anthropic.com";
        let default_model = self
            .registry
            .resolve_in("opus", Some(&route.profile_name))
            .map(|value| value.request_model)
            .unwrap_or_else(|_| "opus".into());
        Ok(crate::model::fast_admission::Account {
            profile: route.profile_name,
            base_url: entry.base_url.clone(),
            model: route.request_model,
            default_model,
            first_party,
            credential: None,
            alternate_api_key: None,
            oauth_scope: None,
        })
    }

    /// Provider identity for protocol metadata. A configured API base does not
    /// change Native's provider label; fast admission separately validates the
    /// endpoint and credentials through `fast_account_identity`.
    pub fn is_first_party_route(
        &self,
        model: &str,
        profile: Option<&str>,
    ) -> Result<bool, LlmError> {
        let route = self.registry.resolve_in(model, profile)?;
        let entry = self
            .routes
            .get(&route.profile_name)
            .ok_or(LlmError::ModelUnavailable)?;
        Ok(route.provider_id == ProviderId::AnthropicFirstParty
            && entry.protocol == ProtocolFamily::AnthropicMessages)
    }

    pub(crate) async fn load_fast_account(
        &self,
        model: &str,
        profile: Option<&str>,
    ) -> Result<crate::model::fast_admission::Account, LlmError> {
        let mut account = self.fast_account_identity(model, profile)?;
        if account.first_party {
            let entry = self
                .routes
                .get(&account.profile)
                .ok_or(LlmError::ModelUnavailable)?;
            let mut scope = CredentialScope::new(entry.provider_id.clone(), &account.profile);
            if let CredentialConfig::HostManaged { id } | CredentialConfig::Static { id } =
                &entry.credential
            {
                scope = scope.with_credential_id(id);
            }
            let mut snapshot = match &self.credentials {
                Some(provider) => provider.anthropic_auth_snapshot(&scope).await,
                None => Ok(crate::AnthropicAuthSnapshot::default()),
            }
            .unwrap_or_default();
            if let CredentialConfig::Env { var } = &entry.credential {
                // An environment key selects model auth without suppressing
                // the host's independent status OAuth snapshot.
                snapshot.api_key = EnvCredentialProvider::new(var)
                    .anthropic_auth_snapshot(&scope)
                    .await
                    .unwrap_or_default()
                    .api_key;
            }
            account.alternate_api_key = snapshot.api_key.and_then(|credential| match credential {
                Credential::ApiKey(key) => Some(key),
                _ => None,
            });
            if let Some((oauth_scope, credential @ Credential::AnthropicOAuth { .. })) =
                snapshot.oauth
            {
                account.credential = Some(credential);
                account.oauth_scope = Some(oauth_scope);
            } else {
                account.credential = account.alternate_api_key.clone().map(Credential::ApiKey);
            }
        }
        Ok(account)
    }

    pub(crate) async fn refresh_fast_account(
        &self,
        account: &crate::model::fast_admission::Account,
    ) -> Result<Option<Credential>, LlmError> {
        let (Some(provider), Some(rejected), Some(scope)) =
            (&self.credentials, &account.credential, &account.oauth_scope)
        else {
            return Ok(None);
        };
        provider.refresh(scope, rejected).await
    }

    /// Refresh one captured first-party Anthropic OAuth credential after the
    /// Native model-validation request receives an HTTP 401. This deliberately
    /// does not refresh API keys or credentials for other Anthropic-family
    /// providers.
    pub(crate) async fn refresh_rejected_anthropic_oauth(
        &self,
        model: &str,
        profile: Option<&str>,
        rejected: &Credential,
    ) -> Result<Option<Credential>, LlmError> {
        if !matches!(rejected, Credential::AnthropicOAuth { .. }) {
            return Ok(None);
        }
        let route = self.registry.resolve_in(model, profile)?;
        if route.provider_id != ProviderId::AnthropicFirstParty {
            return Ok(None);
        }
        let entry = self
            .routes
            .get(&route.profile_name)
            .ok_or(LlmError::ModelUnavailable)?;
        if entry.protocol != ProtocolFamily::AnthropicMessages {
            return Ok(None);
        }
        let Some(provider) = &self.credentials else {
            return Ok(None);
        };
        let scope = credential_scope(entry, &route.profile_name);
        Ok(provider
            .refresh(&scope, rejected)
            .await?
            .filter(|credential| matches!(credential, Credential::AnthropicOAuth { .. })))
    }

    pub(crate) async fn refresh_rejected_account_credential(
        &self,
        model: &str,
        profile: Option<&str>,
        rejected: &Credential,
    ) -> Result<
        Option<crate::auth::provider::VersionedCredential>,
        crate::auth::provider::VersionedCredentialError,
    > {
        if !matches!(
            rejected,
            Credential::AnthropicOAuth { .. }
                | Credential::ChatGptOAuth { .. }
                | Credential::BearerToken(_)
        ) {
            return Ok(None);
        }
        let route = self.registry.resolve_in(model, profile)?;
        let entry = self
            .routes
            .get(&route.profile_name)
            .ok_or(LlmError::ModelUnavailable)?;
        let scope = credential_scope(entry, &route.profile_name);
        if entry.identity_generation.is_none() {
            return Ok(None);
        }
        match &self.credentials {
            Some(provider) => provider.refresh_versioned(&scope, rejected).await,
            None => Ok(None),
        }
    }
    pub(crate) async fn current_account_credential_revision(
        &self,
        model: &str,
        profile: &str,
    ) -> Result<Option<u64>, LlmError> {
        let route = self.registry.resolve_in(model, Some(profile))?;
        self.current_service_credential_revision(&route.profile_name)
            .await
    }
    pub(crate) async fn current_service_credential_revision(
        &self,
        profile: &str,
    ) -> Result<Option<u64>, LlmError> {
        let entry = self.routes.get(profile).ok_or(LlmError::ModelUnavailable)?;
        match &self.credentials {
            Some(provider) => {
                provider
                    .current_credential_revision(&credential_scope(entry, profile))
                    .await
            }
            None => Ok(None),
        }
    }
    pub(crate) async fn rejected_account_credential_is_current(
        &self,
        profile: &str,
        rejected: &Credential,
    ) -> Result<bool, LlmError> {
        let entry = self.routes.get(profile).ok_or(LlmError::ModelUnavailable)?;
        match &self.credentials {
            Some(provider) => provider
                .rejected_credential_is_current(&credential_scope(entry, profile), rejected)
                .await
                .map(|current| current.unwrap_or(true)),
            None => Ok(true),
        }
    }

    /// Resolve current Fast admission without authentication or transport.
    pub(crate) fn fast_model_allowed(
        &self,
        model: &str,
        profile: Option<&str>,
    ) -> Result<bool, LlmError> {
        let route = self.registry.resolve_in(model, profile)?;
        let entry = self
            .routes
            .get(&route.profile_name)
            .ok_or(LlmError::ModelUnavailable)?;
        Ok(route_allows_first_party_fast_mode(&route, entry))
    }

    /// Resolve native effort inputs without encoding, credentials or transport.
    pub(crate) fn native_per_turn_effort_policy(
        &self,
        request: &LlmRequest,
    ) -> Result<
        Option<lingxi_llm_client::providers::anthropic::request_policy::AnthropicEffortPolicy>,
        LlmError,
    > {
        let route = self
            .registry
            .resolve_in(&request.input.model, request.profile.as_deref())?;
        let entry = self
            .routes
            .get(&route.profile_name)
            .ok_or(LlmError::ModelUnavailable)?;
        if !supports_native_per_turn_effort_route(&route.provider_id, entry.protocol)
            || request.execution.anthropic_request_kind
                != lingxi_llm_client::providers::anthropic::request_policy::AnthropicRequestKind::Main
            || crate::model::thinking_binding_controls::native_b6_disabled()
            || !lingxi_llm_client::providers::anthropic::supports_per_message_effort(
                &route.request_model,
            )
        {
            return Ok(None);
        }
        let admitted = entry.matches_native_endpoint(request)
            && route.provider_id == ProviderId::AnthropicFirstParty
            && entry.protocol == ProtocolFamily::AnthropicMessages;
        Ok(crate::model::effort::prepare(
            request,
            entry.protocol,
            &route.provider_id,
            &entry.profile,
            &route.request_model,
            admitted,
        ))
    }

    pub(crate) fn native_api_system_route(&self, model: &str, profile: Option<&str>) -> bool {
        self.registry.resolve_in(model, profile).is_ok_and(|route| {
            route.provider_id == ProviderId::AnthropicFirstParty
                && self
                    .routes
                    .get(&route.profile_name)
                    .is_some_and(|entry| entry.protocol == ProtocolFamily::AnthropicMessages)
        })
    }

    pub(crate) fn effort_command_snapshot(
        &self,
        request: &LlmRequest,
    ) -> Result<Option<lingxi_core::host::effort::EffortCommandSnapshot>, LlmError> {
        let route = self
            .registry
            .resolve_in(&request.input.model, request.profile.as_deref())?;
        let entry = self
            .routes
            .get(&route.profile_name)
            .ok_or(LlmError::ModelUnavailable)?;
        let protocol = self.protocol_for_model(&request.input.model, request.profile.as_deref())?;
        Ok(crate::model::effort::command_snapshot(
            request,
            protocol,
            &route.provider_id,
            &entry.profile,
            &route.request_model,
            entry.matches_native_endpoint(request),
        ))
    }

    /// Exact first-party profile for independent web APIs. Never selects a
    /// different connection/account or rewrites custom gateway origins.
    pub(crate) fn deepseek_web_profile(
        &self,
        model: &str,
        profile: Option<&str>,
    ) -> Option<String> {
        let route = self.registry.resolve_in(model, profile).ok()?;
        let entry = self.routes.get(&route.profile_name)?;
        lingxi_llm_client::providers::deepseek::web::supports(&entry.profile)
            .then_some(route.profile_name)
    }

    /// Independent web operations have already passed host region admission.
    /// Bind the SDK to a region supported by this exact selected profile.
    pub(crate) fn deepseek_web_region(&self, profile: &str) -> Result<crate::Region, LlmError> {
        let entry = self.routes.get(profile).ok_or(LlmError::ModelUnavailable)?;
        let regions = &entry.profile.regions;
        if regions.contains(&crate::Region::International) {
            return Ok(crate::Region::International);
        }
        regions.first().copied().ok_or(LlmError::ModelUnavailable)
    }

    /// Resolve an auxiliary hosted-search route without changing conversation routing.
    pub(crate) fn hosted_search_route(
        &self,
        model: &str,
        profile: Option<&str>,
    ) -> Result<crate::ResolvedRoute, LlmError> {
        let route = self.registry.resolve_in(model, profile)?;
        let source = self
            .routes
            .get(&route.profile_name)
            .ok_or(LlmError::ModelUnavailable)?;
        if lingxi_llm_client::hosted_search::supports_model_with_config(
            &source.profile,
            &route.request_model,
            &Default::default(),
        ) {
            return Ok(route);
        }
        // The caller chooses a format supporting native search from the SDK's
        // declared alternatives. SDK resolution validates provider/account identity.
        let catalog = self.registry.routing_catalog();
        for format in source.profile.connection.protocol_profiles.keys() {
            if let Ok(selected) = catalog.resolve_in_with_protocol(
                &route.request_model,
                Some(&route.profile_name),
                Some(*format),
            ) {
                if let Some(target) = self.routes.get(&selected.profile_name) {
                    if target.credential == source.credential
                        && lingxi_llm_client::hosted_search::supports_model_with_config(
                            &target.profile,
                            &selected.request_model,
                            &Default::default(),
                        )
                    {
                        return self
                            .registry
                            .resolve_in(&selected.request_model, Some(&selected.profile_name));
                    }
                }
            }
        }
        Ok(route)
    }

    pub(crate) fn search_profile(
        &self,
        model: &str,
        profile: Option<&str>,
    ) -> Option<&lingxi_llm_client::protocol::ProviderProfile> {
        let route = self.hosted_search_route(model, profile).ok()?;
        self.routes
            .get(&route.profile_name)
            .map(|entry| &entry.profile)
    }
    pub(crate) fn attempt_price_bounds(
        &self,
        route: &crate::ResolvedRoute,
    ) -> Result<Option<crate::AttemptPriceBounds>, LlmError> {
        let entry = self
            .routes
            .get(&route.profile_name)
            .ok_or(LlmError::ModelUnavailable)?;
        crate::attempt_pricing::bounds(&entry.profile, route)
    }

    pub(crate) fn profile_pricing_config(&self, profile: &str) -> Option<crate::PricingConfig> {
        self.registry.profile_pricing_config(profile)
    }

    pub fn from_config(config: ClientConfig) -> Result<Self, LlmError> {
        let registry = ModelRegistry::from_config(config.clone())?;
        let mut routes = BTreeMap::new();

        for provider in config.providers {
            if routes.contains_key(&provider.profile_name) {
                return Err(LlmError::InvalidRequest {
                    message: format!("duplicate provider profile_name: {}", provider.profile_name),
                });
            }
            validate_provider_profile(&provider)?;
            let base_url = provider.base_url.clone();
            let signing = provider.signing.clone();
            let prompt_provider_id = provider
                .wire_profile
                .as_ref()
                .map_or_else(
                    || crate::upstream::provider_name(&provider.provider_id),
                    |profile| profile.provider_id.as_str(),
                )
                .to_owned();
            routes.insert(
                provider.profile_name.clone(),
                RouteEntry {
                    identity_generation: None,
                    profile: crate::upstream::profile(&provider)?,
                    prompt_provider_id,
                    protocol: provider.protocol,
                    provider_id: provider.provider_id,
                    auth: provider.auth,
                    credential: provider.credential,
                    base_url,
                    signing,
                    supports_websockets: provider.supports_websockets,
                    websocket_connect_timeout_ms: provider.websocket_connect_timeout_ms,
                },
            );
        }

        Ok(Self {
            source: None,
            account_pool: None,
            account_routing_version: None,
            cache: Arc::new(Default::default()),
            registry: Arc::new(registry),
            routes: Arc::new(routes),
            credentials: None,
        })
    }

    /// Attach the app-scoped official directory; prepared requests retain their
    /// own SDK client and route even when a newer directory is published.
    pub fn with_catalog_source(mut self, source: Arc<dyn ModelRuntimeSource>) -> Self {
        self.source = Some(source);
        self
    }
    pub fn current(&self) -> Arc<Self> {
        crate::catalog_task::client(self)
    }
    /// Resolve a composed catalog source without recursively entering the
    /// per-turn cache mutex. Intended for ModelRuntimeSource implementations.
    pub fn current_without_task_scope(&self) -> Arc<Self> {
        self.unscoped_current()
    }
    pub(crate) async fn account_call_snapshot(&self) -> Result<Arc<Self>, LlmError> {
        let captured = self.current();
        if let Some(pool) = self.account_pool.as_ref() {
            pool.refresh_from_store().await?;
        }
        Ok(self
            .source
            .as_ref()
            .map_or(captured.clone(), |source| source.rebind_accounts(&captured)))
    }
    pub(crate) fn unscoped_current(&self) -> Arc<Self> {
        self.source
            .as_ref()
            .map_or_else(|| Arc::new(self.clone()), |source| source.current(self))
    }
    pub(crate) fn catalog_owner_key(&self) -> usize {
        self.source.as_ref().map_or_else(
            || Arc::as_ptr(&self.cache) as usize,
            |source| Arc::as_ptr(source) as *const () as usize,
        )
    }
    pub fn with_owner_state(&self, template: &Self) -> Arc<Self> {
        let mut current = self.clone();
        current.source = None;
        current.credentials = template.credentials.clone();
        current.account_pool = template.account_pool.clone();
        current.account_routing_version = None;
        current.capture_account_identities();
        current.cache = template.cache.clone();
        Arc::new(current)
    }
    /// Current execution facts for host-owned model resolution. Metadata lookup
    /// stays available for a disabled saved default so settings can still open.
    pub fn configuration(&self) -> ClientConfig {
        if self.source.is_some() {
            return self.current().configuration();
        }
        self.registry.configuration().clone()
    }
    /// A disabled model keeps its identity but cannot dispatch a new request.
    pub fn model_enabled(&self, model: &str, profile: Option<&str>) -> bool {
        if self.source.is_some() {
            return self.current().model_enabled(model, profile);
        }
        self.registry
            .available_route_and_source(model, profile)
            .is_ok()
    }

    pub fn reconfigured(&self, config: ClientConfig) -> Result<Self, LlmError> {
        let mut current = Self::from_config(config)?;
        current.credentials = self.credentials.clone();
        current.account_pool = self.account_pool.clone();
        current.capture_account_identities();
        current.cache = self.cache.clone();
        Ok(current)
    }

    /// Host-only account catalog rebuild. The supplied snapshot must be the
    /// same one used to assemble the account routes in `config`.
    pub fn reconfigured_with_account_snapshot(
        &self,
        config: ClientConfig,
        snapshot: &lingxi_core::host::provider_accounts::AccountSnapshot,
    ) -> Result<Arc<Self>, LlmError> {
        let mut current = Self::from_config(config)?;
        current.credentials = self.credentials.clone();
        current.account_pool = self.account_pool.clone();
        current.capture_account_identities_from_snapshot(snapshot);
        current.account_routing_version = Some((
            Arc::from(snapshot.store_scope.as_str()),
            snapshot.config_revision,
        ));
        current.cache = self.cache.clone();
        Ok(Arc::new(current))
    }

    /// Test the version of the authoritative directory used to build these routes.
    #[must_use]
    pub fn matches_account_routing_snapshot(
        &self,
        snapshot: &lingxi_core::host::provider_accounts::AccountSnapshot,
    ) -> bool {
        self.account_routing_version
            .as_ref()
            .is_some_and(|(scope, revision)| {
                scope.as_ref() == snapshot.store_scope && *revision == snapshot.config_revision
            })
    }

    /// Reuse a runtime that [`Self::reconfigured_with_account_snapshot`] built
    /// from the same configuration and account snapshot for another owner.
    /// Routing and account identities are already frozen for that snapshot;
    /// only the owner's credentials, account pool and client cache differ.
    pub fn with_account_owner_state(&self, template: &Self) -> Arc<Self> {
        let mut current = self.clone();
        current.credentials = template.credentials.clone();
        current.account_pool = template.account_pool.clone();
        current.cache = template.cache.clone();
        Arc::new(current)
    }

    /// Share one host account health domain across main, auxiliary and child calls.
    pub fn with_account_pool(mut self, pool: Arc<crate::accounts::AccountPool>) -> Self {
        self.account_pool = Some(pool);
        self.account_routing_version = None;
        self.capture_account_identities();
        self
    }

    fn capture_account_identities(&mut self) {
        if let Some(snapshot) = self.account_pool.as_ref().map(|pool| pool.snapshot()) {
            self.capture_account_identities_from_snapshot(&snapshot);
        }
    }

    fn capture_account_identities_from_snapshot(
        &mut self,
        snapshot: &lingxi_core::host::provider_accounts::AccountSnapshot,
    ) {
        for (name, entry) in Arc::make_mut(&mut self.routes).iter_mut() {
            entry.identity_generation = snapshot
                .accounts
                .iter()
                .find(|account| *name == format!("account.{}", account.account_id))
                .map(|account| account.identity_generation);
        }
    }

    pub fn has_account_pool(&self) -> bool {
        self.account_pool.is_some()
    }
    pub(crate) fn derives_account_bearer(&self, profile: &str) -> bool {
        self.routes
            .get(profile)
            .is_some_and(|entry| entry.auth == AuthStrategy::CopilotBearer)
    }
    /// Project account-specific model readiness without loading credentials,
    /// claiming recovery probes, or treating discovery as authorization.
    /// `config` contains the visible bindings and their exact account profiles.
    pub fn project_account_model_availability(
        config: &ClientConfig,
        snapshot: &lingxi_core::host::provider_accounts::AccountSnapshot,
        now_ms: u64,
    ) -> Result<Vec<lingxi_core::host::provider_accounts::AccountModelAvailability>, LlmError> {
        use lingxi_core::host::provider_accounts::{
            AccountModelAvailability, AccountModelEntitlementStatus,
        };
        let pool = Arc::new(crate::accounts::AccountPool::from_directory(
            Arc::new(std::sync::RwLock::new(snapshot.clone())),
            Arc::new(crate::accounts::MemoryAccountPoolStore::default()),
        ));
        let runtime = Self::from_config(config.clone())?.with_account_pool(pool);
        let mut result = Vec::new();
        for profile in config.providers.iter().filter(|profile| {
            !profile.connection.hidden && !profile.profile_name.starts_with("account.")
        }) {
            let provider_id = snapshot
                .accounts
                .iter()
                .find(|account| account.execution_binding_id == profile.profile_name)
                .map(|account| account.provider_id.clone())
                .unwrap_or_else(|| {
                    profile
                        .connection
                        .group
                        .clone()
                        .unwrap_or_else(|| profile.profile_name.clone())
                });
            // The public availability row is keyed by wire ID. Several selectable
            // display rows can share it, each admitting different account copies.
            let mut by_wire = BTreeMap::new();
            for model in &profile.models {
                let index = *by_wire
                    .entry(model.request_model.as_str())
                    .or_insert_with(|| {
                        let index = result.len();
                        result.push(AccountModelAvailability {
                            provider_id: provider_id.clone(),
                            execution_binding_id: profile.profile_name.clone(),
                            model_id: model.request_model.clone(),
                            eligible_account_ids: vec![],
                            confirmed_account_ids: vec![],
                            unverified_account_ids: vec![],
                            forbidden_account_ids: vec![],
                        });
                        index
                    });
                let row = &mut result[index];
                let Some(key) = runtime.row_selector(
                    &profile.profile_name,
                    &model.display_model,
                    &model.request_model,
                ) else {
                    continue;
                };
                let coordinator =
                    match runtime.account_coordinator(key, Some(&profile.profile_name)) {
                        Ok(Some(coordinator)) => coordinator,
                        Ok(None)
                        | Err(
                            LlmError::ModelUnavailable | LlmError::AllAccountsUnavailable { .. },
                        ) => continue,
                        Err(error) => return Err(error),
                    };
                for candidate in coordinator.candidate_profiles() {
                    let Some(account) = snapshot
                        .accounts
                        .iter()
                        .find(|account| candidate == format!("account.{}", account.account_id))
                    else {
                        continue;
                    };
                    if !account.enabled
                        || row.eligible_account_ids.contains(&account.account_id)
                        || row.forbidden_account_ids.contains(&account.account_id)
                    {
                        continue;
                    }
                    let Some(status) = runtime.account_model_status(
                        snapshot,
                        account,
                        &candidate,
                        &model.request_model,
                        now_ms,
                    ) else {
                        continue;
                    };
                    if status == AccountModelEntitlementStatus::Forbidden {
                        row.forbidden_account_ids.push(account.account_id.clone());
                        continue;
                    }
                    row.eligible_account_ids.push(account.account_id.clone());
                    if status == AccountModelEntitlementStatus::Confirmed {
                        row.confirmed_account_ids.push(account.account_id.clone());
                    } else {
                        row.unverified_account_ids.push(account.account_id.clone());
                    }
                }
            }
        }
        Ok(result)
    }
    fn account_model_status(
        &self,
        snapshot: &lingxi_core::host::provider_accounts::AccountSnapshot,
        account: &lingxi_core::host::provider_accounts::AccountMetadata,
        candidate: &str,
        model: &str,
        now_ms: u64,
    ) -> Option<lingxi_core::host::provider_accounts::AccountModelEntitlementStatus> {
        use lingxi_core::host::provider_accounts::{
            AccountHealthScopeKind, AccountHealthStatus, AccountModelEntitlementStatus,
        };
        let entitlement = snapshot.model_entitlements.iter().find(|entry| {
            entry.account_id == account.account_id
                && entry.identity_generation == account.identity_generation
                && entry.model_id == model
        });
        let forbidden = entitlement.is_some_and(|entry| {
            entry.status == AccountModelEntitlementStatus::Forbidden
                && entry.retry_at_ms.is_none_or(|retry| retry > now_ms)
        });
        if forbidden {
            return Some(AccountModelEntitlementStatus::Forbidden);
        }
        let endpoint = self.routes.get(candidate).map(|entry| {
            lingxi_llm_client::files::provider_file_endpoint_fingerprint(&entry.base_url)
        });
        let scoped_unavailable = snapshot.scoped_health.iter().any(|health| {
            health.account_id == account.account_id
                && health.identity_generation == account.identity_generation
                && match &health.scope_kind {
                    AccountHealthScopeKind::Model => health.scope_id == model,
                    AccountHealthScopeKind::Endpoint => {
                        endpoint.as_deref() == Some(health.scope_id.as_str())
                    }
                }
                && health
                    .unavailable_until_ms
                    .is_none_or(|until| until > now_ms)
        });
        if scoped_unavailable {
            return None;
        }
        let healthy = snapshot
            .health
            .iter()
            .filter(|health| {
                health.account_id == account.account_id
                    && health.identity_generation == account.identity_generation
            })
            .all(|health| match health.status {
                AccountHealthStatus::Ready => true,
                AccountHealthStatus::CoolingDown
                | AccountHealthStatus::QuotaExhausted
                | AccountHealthStatus::StorageUnavailable => health
                    .cooldown_until_ms
                    .is_some_and(|until| until <= now_ms),
                AccountHealthStatus::NeedsAuth | AccountHealthStatus::Disabled => false,
            });
        if !healthy {
            return None;
        }

        Some(
            if entitlement
                .is_some_and(|entry| entry.status == AccountModelEntitlementStatus::Confirmed)
            {
                AccountModelEntitlementStatus::Confirmed
            } else {
                AccountModelEntitlementStatus::Unverified
            },
        )
    }

    pub(crate) fn row_selector(&self, profile: &str, display: &str, wire: &str) -> Option<&str> {
        crate::registry::row_selector(&self.routes.get(profile)?.profile, display, wire)
    }
    pub(crate) fn account_supports_request(
        &self,
        request: &LlmRequest,
        hop: &crate::ConnectionHop,
    ) -> bool {
        self.registry
            .resolve_in(hop.selector(), Some(&hop.profile_name))
            .is_ok_and(|route| {
                if route.profile_name != hop.profile_name
                    || route.request_model != hop.request_model
                    || hop
                        .display_model
                        .as_ref()
                        .is_some_and(|display| display != &route.display_model)
                    || self.registry.model_disabled(&route)
                {
                    return false;
                }
                let mut capabilities = route.capabilities;
                // Thinking is an existing optional degradation; hard capabilities
                // (streaming, tools, structured output, media) must be supported.
                capabilities.reasoning = true;
                crate::validate_capabilities(request, capabilities).is_ok()
            })
    }
    fn logical_account_provider(
        &self,
        snapshot: &lingxi_core::host::provider_accounts::AccountSnapshot,
        binding: &str,
    ) -> Option<String> {
        if let Some(account) = snapshot
            .accounts
            .iter()
            .find(|account| account.execution_binding_id == binding)
        {
            return Some(account.provider_id.clone());
        }
        let config = self.registry.configuration();
        let group = config
            .providers
            .iter()
            .find(|profile| profile.profile_name == binding)?
            .connection
            .group
            .as_deref()?;
        snapshot
            .accounts
            .iter()
            .find(|account| {
                config.providers.iter().any(|profile| {
                    profile.profile_name == account.execution_binding_id
                        && profile.connection.group.as_deref() == Some(group)
                })
            })
            .map(|account| account.provider_id.clone())
    }
    pub(crate) fn service_account_coordinator(
        &self,
        profile: &str,
        operation_model: &str,
    ) -> Result<Option<crate::accounts::AttemptCoordinator>, LlmError> {
        let Some(pool) = self.account_pool.as_ref() else {
            return Ok(None);
        };
        self.service_account_coordinator_at_snapshot(profile, operation_model, pool.snapshot())
    }

    pub(crate) fn service_account_coordinator_at_snapshot(
        &self,
        profile: &str,
        operation_model: &str,
        snapshot: lingxi_core::host::provider_accounts::AccountSnapshot,
    ) -> Result<Option<crate::accounts::AttemptCoordinator>, LlmError> {
        let Some(pool) = self.account_pool.as_ref() else {
            return Ok(None);
        };
        let original = self.routes.get(profile).ok_or(LlmError::ModelUnavailable)?;
        let selected = snapshot
            .accounts
            .iter()
            .find(|account| profile == format!("account.{}", account.account_id));
        if profile.starts_with("account.")
            && selected.is_none_or(|account| {
                original.identity_generation != Some(account.identity_generation)
            })
        {
            return Err(LlmError::AllAccountsUnavailable {
                accounts: vec![],
                earliest_recovery_ms: None,
            });
        }
        let binding = selected.map_or(profile, |account| account.execution_binding_id.as_str());
        let provider = selected
            .map(|account| account.provider_id.clone())
            .or_else(|| self.logical_account_provider(&snapshot, binding));
        let Some(provider) = provider else {
            return Err(LlmError::AllAccountsUnavailable {
                accounts: vec![],
                earliest_recovery_ms: None,
            });
        };
        let allow_metered = snapshot
            .provider_policies
            .get(&provider)
            .is_some_and(|policy| policy.allow_subscription_to_metered);
        let mut candidates = Vec::new();
        let native = operation_model.starts_with("audio/NativeRealtime/");
        let binding_check = operation_model == "audio/binding";
        for account in snapshot
            .accounts
            .iter()
            .filter(|account| account.provider_id == provider)
        {
            let name = format!("account.{}", account.account_id);
            let Some(entry) = self.routes.get(&name) else {
                continue;
            };
            if entry.identity_generation != Some(account.identity_generation) {
                continue;
            }
            // A voice request must keep the exact selected execution binding. In
            // particular, never spend an API key when ChatGPT voice is unavailable.
            let codex = entry.auth == AuthStrategy::ChatGptOAuth;
            let exact_binding = native
                || (binding_check
                    && (selected.is_some()
                        || codex
                        || original.auth == AuthStrategy::ChatGptOAuth));
            if exact_binding
                && (account.execution_binding_id != binding
                    || (selected.is_some() && name != profile)
                    || entry.auth != original.auth)
            {
                continue;
            }
            if !(matches!(
                entry.auth,
                AuthStrategy::ApiKey
                    | AuthStrategy::Bearer
                    | AuthStrategy::OAuthBearer
                    | AuthStrategy::GcpToken
            ) || (codex && (native || binding_check)))
            {
                continue;
            }
            let compatible = entry.profile.pricing.billing_mode
                == original.profile.pricing.billing_mode
                || (allow_metered
                    && original.profile.pricing.billing_mode
                        == lingxi_llm_client::protocol::BillingMode::Subscription
                    && entry.profile.pricing.billing_mode
                        == lingxi_llm_client::protocol::BillingMode::PerToken);
            if compatible {
                candidates.push(crate::ConnectionHop {
                    profile_name: name,
                    request_model: operation_model.into(),
                    display_model: None,
                    selected_key: None,
                });
            }
        }
        if candidates.is_empty() {
            return Err(LlmError::AllAccountsUnavailable {
                accounts: snapshot
                    .accounts
                    .iter()
                    .filter(|account| account.provider_id == provider)
                    .map(|account| crate::accounts::AccountUnavailable {
                        account_id: account.account_id.clone(),
                        reason: "service_auth_or_billing_ineligible".into(),
                        scope: crate::accounts::FailureScope::Model(operation_model.into()),
                        retryable: false,
                        recovery_at_ms: None,
                    })
                    .collect(),
                earliest_recovery_ms: None,
            });
        }
        // The pinned SDK sends each independent DeepSeek operation to a
        // fixed first-party path, regardless of the account's chat base URL.
        let operation_endpoint = match operation_model {
            "web/search" => Some("https://api.deepseek.com/v1/tools/search"),
            "web/fetch" => Some("https://api.deepseek.com/v1/tools/fetch"),
            _ => None,
        };
        let endpoints = self
            .routes
            .iter()
            .map(|(name, entry)| {
                (
                    name.clone(),
                    lingxi_llm_client::files::provider_file_endpoint_fingerprint(
                        operation_endpoint.unwrap_or(&entry.base_url),
                    ),
                )
            })
            .collect();
        let mut coordinator =
            pool.coordinator_from_snapshot(operation_model, candidates, &endpoints, snapshot);
        if let Some(coordinator) = coordinator.as_mut() {
            if profile.starts_with("account.") {
                coordinator.prefer_profile(profile);
            }
        }
        coordinator
            .map(Some)
            .ok_or(LlmError::AllAccountsUnavailable {
                accounts: vec![],
                earliest_recovery_ms: None,
            })
    }
    pub fn account_coordinator(
        &self,
        model: &str,
        profile: Option<&str>,
    ) -> Result<Option<crate::accounts::AttemptCoordinator>, LlmError> {
        let Some(pool) = self.account_pool.as_ref() else {
            return Ok(None);
        };
        self.account_coordinator_at_snapshot(model, profile, pool.snapshot())
    }

    pub(crate) fn account_coordinator_at_snapshot(
        &self,
        model: &str,
        profile: Option<&str>,
        snapshot: lingxi_core::host::provider_accounts::AccountSnapshot,
    ) -> Result<Option<crate::accounts::AttemptCoordinator>, LlmError> {
        let Some(pool) = self.account_pool.as_ref() else {
            return Ok(None);
        };
        let (wire, source) = self.registry.available_route_and_source(model, profile)?;
        let route = source.unwrap_or(wire);
        let source = &route.profile_name;
        let selected = snapshot
            .accounts
            .iter()
            .find(|account| *source == format!("account.{}", account.account_id));
        if source.starts_with("account.")
            && selected.is_none_or(|account| {
                self.routes.get(source).is_none_or(|entry| {
                    entry.identity_generation != Some(account.identity_generation)
                })
            })
        {
            return Err(LlmError::AllAccountsUnavailable {
                accounts: vec![],
                earliest_recovery_ms: None,
            });
        }
        let binding = selected.map_or(source.as_str(), |account| {
            account.execution_binding_id.as_str()
        });
        let logical_provider = selected
            .map(|account| account.provider_id.clone())
            .or_else(|| self.logical_account_provider(&snapshot, binding));
        let Some(logical_provider) = logical_provider else {
            return Err(LlmError::AllAccountsUnavailable {
                accounts: vec![],
                earliest_recovery_ms: None,
            });
        };
        let billing_of = |route: &crate::ResolvedRoute| {
            let entry = self.routes.get(&route.profile_name)?;
            entry
                .profile
                .models
                .iter()
                .find(|model| {
                    model.request_model == route.request_model
                        && model.display_model == route.display_model
                })
                .map(|model| model.billing_mode_on(&entry.profile.pricing))
        };
        let billing = billing_of(&route).ok_or(LlmError::ModelUnavailable)?;
        let allow_metered = snapshot
            .provider_policies
            .get(&logical_provider)
            .is_some_and(|policy| policy.allow_subscription_to_metered);
        let mut hops = Vec::new();
        for account in snapshot
            .accounts
            .iter()
            .filter(|account| account.provider_id == logical_provider)
        {
            let account_profile = format!("account.{}", account.account_id);
            let Some(account_entry) = self
                .routes
                .get(&account_profile)
                .filter(|entry| entry.identity_generation == Some(account.identity_generation))
            else {
                continue;
            };
            // Prefer the matching display/wire pair. Connections that label the
            // same model differently may still use an unambiguous wire selector.
            let exact_key = crate::registry::row_selector(
                &account_entry.profile,
                &route.display_model,
                &route.request_model,
            );
            let selector = exact_key.unwrap_or(&route.request_model);
            let Ok(target) = self.registry.resolve_in(selector, Some(&account_profile)) else {
                continue;
            };
            if target.profile_name != account_profile
                || target.request_model != route.request_model
                || (exact_key.is_some() && target.display_model != route.display_model)
                || self.registry.model_disabled(&target)
            {
                continue;
            }
            let Some(target_billing) = billing_of(&target) else {
                continue;
            };
            if billing == target_billing
                || (allow_metered
                    && billing == lingxi_llm_client::protocol::BillingMode::Subscription
                    && target_billing == lingxi_llm_client::protocol::BillingMode::PerToken)
            {
                hops.push(crate::ConnectionHop {
                    profile_name: account_profile,
                    request_model: target.request_model,
                    selected_key: Some(selector.to_owned()),
                    display_model: Some(target.display_model),
                });
            }
        }
        if hops.is_empty() {
            return Err(LlmError::AllAccountsUnavailable {
                accounts: snapshot
                    .accounts
                    .iter()
                    .filter(|account| account.provider_id == logical_provider)
                    .map(|account| crate::accounts::AccountUnavailable {
                        account_id: account.account_id.clone(),
                        reason: if account.enabled {
                            "model_or_billing_ineligible".into()
                        } else {
                            "disabled".into()
                        },
                        scope: crate::accounts::FailureScope::Model(route.request_model.clone()),
                        retryable: false,
                        recovery_at_ms: None,
                    })
                    .collect(),
                earliest_recovery_ms: None,
            });
        }
        let endpoints = self
            .routes
            .iter()
            .map(|(name, entry)| {
                (
                    name.clone(),
                    lingxi_llm_client::files::provider_file_endpoint_fingerprint(&entry.base_url),
                )
            })
            .collect();
        let mut coordinator =
            pool.coordinator_from_snapshot(&route.display_model, hops, &endpoints, snapshot);
        if let (Some(coordinator), Some(profile)) = (
            coordinator.as_mut(),
            profile.filter(|profile| profile.starts_with("account.")),
        ) {
            coordinator.prefer_profile(profile);
        }
        coordinator
            .map(Some)
            .ok_or(LlmError::AllAccountsUnavailable {
                accounts: vec![],
                earliest_recovery_ms: None,
            })
    }

    /// Attach a host-managed credential store consulted for
    /// `CredentialConfig::Static` and `CredentialConfig::HostManaged` ids.
    #[must_use]
    pub fn with_credential_provider(mut self, provider: Arc<dyn CredentialProvider>) -> Self {
        self.credentials = Some(provider);
        self
    }

    /// Reuse configured provider profiles and the host transport for independent
    /// SDK services. Create this once per configuration/transport lifetime.
    ///
    /// SDK operations using the registered authenticator honor an explicit
    /// `RequestOptions::credential` for API-key, bearer, OAuth-bearer and GCP-token
    /// profiles. Other authenticated strategies reject explicit overrides rather
    /// than silently using a different account. Without an explicit credential,
    /// these operations reuse this client's host-managed authentication.
    /// Audio and remote Skills may use their dedicated credential handling.
    /// Supply resource account scopes on every operation; independent services
    /// do not participate in [`crate::ApiService`] turn accounting.
    pub fn provider_services(
        &self,
        region: lingxi_llm_client::protocol::Region,
        transport: Arc<dyn Transport>,
    ) -> Result<crate::services::ProviderServices, lingxi_llm_client::BuildError> {
        let profiles = self.provider_service_profiles();
        let authenticator: Arc<dyn lingxi_llm_client::Authenticator> =
            Arc::new(ServiceAuthenticator(self.clone()));
        crate::services::ProviderServices::with_configured_transport(
            &profiles,
            region,
            transport,
            |builder| {
                for profile in &profiles {
                    builder.register_authenticator(profile.auth, authenticator.clone());
                }
            },
        )
        .map(|services| services.with_credential_source(self.clone()))
    }

    /// Capture a configured profile's key/token through the original resolver.
    /// Signing and account-specific OAuth authentication cannot be represented
    /// by a lone service token and must keep their full SDK authenticator.
    pub async fn service_credential(
        &self,
        profile: &str,
    ) -> Result<lingxi_llm_client::protocol::Secret<String>, LlmError> {
        self.service_credential_versioned(profile)
            .await
            .map(|(credential, _)| credential)
            .map_err(|error| error.error)
    }
    pub(crate) async fn audio_credential_versioned(
        &self,
        profile: &str,
        operation: lingxi_llm_client::audio::AudioOperation,
    ) -> Result<
        (crate::services::AudioCredential, Option<u64>),
        crate::auth::provider::VersionedCredentialError,
    > {
        use crate::services::AudioCredential;
        let entry = self.routes.get(profile).ok_or(LlmError::ModelUnavailable)?;
        if entry.auth != AuthStrategy::ChatGptOAuth
            || operation != lingxi_llm_client::audio::AudioOperation::NativeRealtime
        {
            return self
                .service_credential_versioned(profile)
                .await
                .map(|(token, rev)| (AudioCredential::Service(token), rev));
        }
        let invalid = || LlmError::Authentication {
            message: "ChatGPT voice requires a signed-in workspace account".into(),
        };
        let loaded = self
            .load_versioned_credential(entry, profile)
            .await?
            .ok_or_else(invalid)?;
        let Credential::ChatGptOAuth {
            access_token,
            account_id: Some(id),
            fedramp,
        } = loaded.credential
        else {
            return Err(invalid().into());
        };
        let login = lingxi_llm_client::providers::openai::codex_voice::VoiceLogin::new(
            profile.into(),
            lingxi_llm_client::protocol::Secret::new(access_token),
            id,
            fedramp,
        )
        .map_err(|_| invalid())?;
        Ok((AudioCredential::Codex(login), loaded.credential_revision))
    }

    pub(crate) async fn service_credential_versioned(
        &self,
        profile: &str,
    ) -> Result<
        (lingxi_llm_client::protocol::Secret<String>, Option<u64>),
        crate::auth::provider::VersionedCredentialError,
    > {
        let entry = self.routes.get(profile).ok_or(LlmError::ModelUnavailable)?;
        if !matches!(
            entry.auth,
            AuthStrategy::ApiKey
                | AuthStrategy::Bearer
                | AuthStrategy::OAuthBearer
                | AuthStrategy::GcpToken
        ) {
            return Err(LlmError::UnsupportedCapability {
                capability:
                    "this profile's authentication cannot be reduced to a service key/token".into(),
            }
            .into());
        }
        let credential = self
            .load_versioned_credential(entry, profile)
            .await?
            .ok_or_else(|| LlmError::Authentication {
                message: "the selected service profile has no configured credential".into(),
            })?;
        let token = match credential.credential {
            Credential::ApiKey(token)
            | Credential::BearerToken(token)
            | Credential::AnthropicOAuth {
                access_token: token,
                ..
            } => token,
            Credential::ChatGptOAuth { .. } | Credential::AwsSigV4 { .. } => {
                return Err(LlmError::UnsupportedCapability {
                    capability: "the selected credential requires account headers or signing"
                        .into(),
                }
                .into());
            }
        };
        if token.is_empty() {
            return Err(crate::auth::provider::VersionedCredentialError {
                error: LlmError::Authentication {
                    message: "the selected service credential is empty".into(),
                },
                credential_revision: credential.credential_revision,
            });
        }
        Ok((
            lingxi_llm_client::protocol::Secret::new(token),
            credential.credential_revision,
        ))
    }
    pub(crate) async fn service_credential_source_exact(
        &self,
        profile: &str,
    ) -> Result<crate::CredentialSource, LlmError> {
        let entry = self.routes.get(profile).ok_or(LlmError::ModelUnavailable)?;
        if entry.auth == AuthStrategy::None {
            return Ok(crate::CredentialSource::None);
        }
        let scope = credential_scope(entry, profile);
        match &entry.credential {
            CredentialConfig::None => Ok(crate::CredentialSource::None),
            CredentialConfig::Env { var } => EnvCredentialProvider::new(var).source(&scope).await,
            CredentialConfig::Static { .. } | CredentialConfig::HostManaged { .. } => {
                match self.credentials.as_ref() {
                    Some(provider) => provider.source(&scope).await,
                    None => Ok(crate::CredentialSource::None),
                }
            }
        }
    }
    /// Export exact independent-service profiles with their original authentication.
    /// This does not dispatch requests or read host credentials.
    pub fn provider_service_profiles(&self) -> Vec<lingxi_llm_client::protocol::ProviderProfile> {
        self.routes
            .values()
            .map(|entry| {
                let mut profile = entry.profile.clone();
                profile.auth = entry.auth;
                profile
            })
            .collect()
    }

    pub(crate) fn same_service_profile(&self, other: &Self, profile: &str) -> bool {
        self.routes
            .get(profile)
            .zip(other.routes.get(profile))
            .is_some_and(|(bound, current)| bound == current)
    }

    #[must_use]
    pub fn available_models(&self) -> Vec<ModelListing> {
        if self.source.is_some() {
            return self.current().available_models();
        }
        self.registry
            .available_models()
            .into_iter()
            .filter(|m| m.metadata.status.as_deref() != Some("disabled"))
            .collect()
    }

    /// Inspect the credential source for the exact selected model/profile.
    /// Route resolution is shared with requests; authentication is not executed.
    pub async fn credential_source(
        &self,
        model: &str,
        profile: Option<&str>,
    ) -> Result<crate::CredentialSource, LlmError> {
        let current = self.current();
        let route = current.registry.resolve_in(model, profile)?;
        let Some(pool) = current.account_pool.as_ref() else {
            return current
                .service_credential_source_exact(&route.profile_name)
                .await;
        };
        // Bindings describe models. Only their eligible account routes own
        // credentials. A catalog lookup must never claim a probe or load a key.
        let snapshot = pool.snapshot();
        let candidates = current
            .account_coordinator_at_snapshot(model, profile, snapshot.clone())?
            .ok_or(LlmError::ModelUnavailable)?;
        let now = pool.now_ms();
        for candidate in candidates.candidate_profiles() {
            if route.profile_name.starts_with("account.") && candidate != route.profile_name {
                continue;
            }
            let Some(id) = candidate.strip_prefix("account.") else {
                continue;
            };
            let Some(account) = snapshot
                .accounts
                .iter()
                .find(|a| a.account_id == id && a.enabled)
            else {
                continue;
            };
            use lingxi_core::host::provider_accounts::AccountModelEntitlementStatus;
            if !matches!(
                current.account_model_status(
                    &snapshot,
                    account,
                    &candidate,
                    &route.request_model,
                    now
                ),
                Some(
                    AccountModelEntitlementStatus::Confirmed
                        | AccountModelEntitlementStatus::Unverified
                )
            ) {
                continue;
            }
            let source = current.service_credential_source_exact(&candidate).await?;
            if !matches!(
                source,
                crate::CredentialSource::None | crate::CredentialSource::Unknown
            ) {
                return Ok(source);
            }
        }
        Ok(crate::CredentialSource::None)
    }

    /// Capture redacted classifier route facts from the same exact profile and
    /// credential resolver as provider requests. No secret leaves this method.
    pub async fn classifier_model_route_facts(
        &self,
        model: &str,
        profile: Option<&str>,
    ) -> Result<crate::model::classifier_model_policy::ClassifierModelRouteFacts, LlmError> {
        use crate::model::classifier_model_policy::ClassifierModelRouteFacts;
        use lingxi_llm_client::providers::anthropic::system_prompt::{
            classifier_native_api_key, classifier_native_base_url,
        };
        let route = self.registry.resolve_in(model, profile)?;
        let entry = self
            .routes
            .get(&route.profile_name)
            .ok_or(LlmError::ModelUnavailable)?;
        let provider = match entry.provider_id {
            ProviderId::AnthropicFirstParty => Some("firstParty"),
            ProviderId::BedrockClaude => Some("bedrock"),
            ProviderId::VertexClaude => Some("vertex"),
            ProviderId::FoundryClaude => Some("foundry"),
            _ => None,
        }
        .map(str::to_owned);
        let mut facts = ClassifierModelRouteFacts {
            provider,
            native_base_url: classifier_native_base_url(&entry.base_url),
            native_api_key: false,
        };
        if facts.provider.as_deref() == Some("firstParty") {
            // Source inspection and credential loading are separate live
            // queries. Classify one material snapshot so a rotation between
            // those queries cannot pair an old source with the new key.
            facts.native_api_key = self
                .load_credential(entry, &route.profile_name)
                .await?
                .is_some_and(|credential| match credential {
                    Credential::ApiKey(key) => classifier_native_api_key(&key),
                    _ => false,
                });
        }
        Ok(facts)
    }

    /// Resolve a request and the profile that owns its authorized wire route.
    pub(crate) fn resolve_model_binding(
        &self,
        model: &str,
        profile: Option<&str>,
    ) -> Result<(crate::ResolvedRoute, String), LlmError> {
        if self.source.is_some() {
            return self.current().resolve_model_binding(model, profile);
        }
        let route = self.registry.resolve_in(model, profile)?;
        let binding = self.registry.source_binding(model, profile, &route)?;
        Ok((route, binding))
    }

    /// Resolve the selected main route plus an optional same-profile vision delegate.
    pub fn resolve_media_route(
        &self,
        model: &str,
        profile: Option<&str>,
    ) -> Result<MediaRoute, LlmError> {
        if self.source.is_some() {
            return self.current().resolve_media_route(model, profile);
        }
        self.registry.resolve_media_route_in(model, profile)
    }

    /// Resolve the exact SDK profile used to project a persisted prompt source
    /// vector and its transient provider cache layout. This is a synchronous
    /// route lookup only; it does not prepare a request or touch credentials.
    pub fn prompt_cache_profile(
        &self,
        model: &str,
        profile: Option<&str>,
    ) -> Option<lingxi_llm_client::protocol::ProviderProfile> {
        if self.source.is_some() {
            return self.current().prompt_cache_profile(model, profile);
        }
        let route = self.registry.resolve_in(model, profile).ok()?;
        let entry = self.routes.get(&route.profile_name)?;
        Some(entry.profile.clone())
    }

    /// Bind a child notice to the credential snapshot that counting and sealing
    /// will reuse. Ordinary requests never resolve credentials through here.
    pub(crate) async fn subagent_wrap_up_note(
        &self,
        request: &mut LlmRequest,
        hint: &crate::service::BoundWrapUpHint,
    ) -> Result<Option<(&'static str, lingxi_core::types::MessageId)>, LlmError> {
        let route = self.resolve_available_route(request)?;
        let entry = self
            .routes
            .get(&route.profile_name)
            .ok_or(LlmError::ModelUnavailable)?;
        let scope = credential_scope(entry, &route.profile_name);
        if !hint.may_match(&scope) {
            return Ok(None);
        }
        let shared = request
            .execution
            .request_credentials
            .get_or_insert_with(Default::default);
        let auth = crate::execution::HostAuthenticator::for_request(
            self.clone(),
            route.profile_name.clone(),
            None,
            Default::default(),
        )
        .with_request_credentials(Some(shared));
        let credential = auth.captured_credential().await?;
        let native = route.provider_id == ProviderId::AnthropicFirstParty
            && entry.effective_protocol(&route) == ProtocolFamily::AnthropicMessages;
        let selected = credential.as_ref().filter(|_| native);
        Ok(hint
            .note_for(
                &scope,
                selected_auth(entry, selected),
                uses_session_subscription(&scope, selected),
                &auth,
            )
            .await)
    }

    /// Resolve, validate, encode, and authenticate a request.
    ///
    /// The returned provider request may carry credentials in its headers;
    /// redact with [`crate::Redactor`] before logging.
    pub async fn prepare(&self, request: &LlmRequest) -> Result<PreparedLlmCall, LlmError> {
        use std::time::SystemTime;
        self.prepare_at(request, SystemTime::now()).await
    }

    /// Clock-injectable variant of [`prepare`] used by tests to pin the `SigV4`
    /// timestamp and produce a deterministic `Authorization` header.
    ///
    /// Production code uses [`prepare`] which passes `SystemTime::now()`.
    pub async fn prepare_at(
        &self,
        request: &LlmRequest,
        now: std::time::SystemTime,
    ) -> Result<PreparedLlmCall, LlmError> {
        self.prepare_internal(request, now, None, true, Default::default())
            .await
    }

    pub(crate) async fn prepare_on(
        &self,
        request: &LlmRequest,
        transport: Arc<dyn Transport>,
        dispatch: crate::execution::PreparationDispatchPolicy,
    ) -> Result<PreparedLlmCall, LlmError> {
        self.prepare_internal(
            request,
            std::time::SystemTime::now(),
            Some(transport),
            false,
            dispatch,
        )
        .await
    }

    // Preparation owns SDK request, attachment and authentication state. Box it
    // once here so all execution entry points retain a bounded stack footprint.
    fn prepare_internal<'a>(
        &'a self,
        request: &'a LlmRequest,
        now: std::time::SystemTime,
        transport: Option<Arc<dyn Transport>>,
        authenticate: bool,
        dispatch: crate::execution::PreparationDispatchPolicy,
    ) -> crate::BoxFuture<'a, Result<PreparedLlmCall, LlmError>> {
        if self.source.is_some() {
            let current = self.current();
            return Box::pin(async move {
                current
                    .prepare_internal_impl(request, now, transport, authenticate, dispatch)
                    .await
            });
        }
        Box::pin(self.prepare_internal_impl(request, now, transport, authenticate, dispatch))
    }

    pub(crate) fn resolve_available_route(
        &self,
        request: &LlmRequest,
    ) -> Result<crate::ResolvedRoute, LlmError> {
        if self.source.is_some() {
            return self.current().resolve_available_route(request);
        }
        self.registry
            .available_route_and_source(&request.input.model, request.profile.as_deref())
            .map(|(route, _)| route)
    }

    async fn prepare_internal_impl(
        &self,
        request: &LlmRequest,
        now: std::time::SystemTime,
        transport: Option<Arc<dyn Transport>>,
        authenticate: bool,
        dispatch: crate::execution::PreparationDispatchPolicy,
    ) -> Result<PreparedLlmCall, LlmError> {
        let resolved_route = self.resolve_available_route(request)?;

        let effective_protocol =
            self.protocol_for_model(&request.input.model, request.profile.as_deref())?;
        crate::anthropic_extra_body::validate(request, effective_protocol)?;
        let entry = self
            .routes
            .get(&resolved_route.profile_name)
            .ok_or(LlmError::ModelUnavailable)?;
        let native_route_admitted = entry.matches_native_endpoint(request)
            && resolved_route.provider_id == ProviderId::AnthropicFirstParty
            && effective_protocol == ProtocolFamily::AnthropicMessages;
        // Select effort from the current request/environment before the first
        // credential await. Authentication may have host-side effects, but it
        // must not change the controls selected for this preparation.
        // Preserve explicit effort and disabled-mode caps before the physical
        // input projection removes unsupported reasoning controls.
        let effort_policy = crate::model::effort::prepare(
            request,
            effective_protocol,
            &resolved_route.provider_id,
            &entry.profile,
            &resolved_route.request_model,
            native_route_admitted,
        );
        let projected = project_route_input(
            request,
            effective_protocol,
            &resolved_route,
            &entry.profile,
            entry.auth,
        )?;
        let request = projected.as_ref();
        let host_failure = Arc::new(Mutex::new(None));
        let authenticator = Arc::new(
            crate::execution::HostAuthenticator::for_request(
                self.clone(),
                resolved_route.profile_name.clone(),
                None,
                host_failure.clone(),
            )
            .with_request_credentials(
                (request.execution.selected_account.is_some()
                    || request.execution.wrap_up_credential_bound
                    || (resolved_route.provider_id == ProviderId::AnthropicFirstParty
                        && entry.protocol == ProtocolFamily::AnthropicMessages))
                    .then_some(request.execution.request_credentials.as_ref())
                    .flatten(),
            ),
        );
        // Bind prompt-cache account identity before the first credential
        // await. Native TBC admission below loads through the same request
        // OnceCell, so sampling afterward could associate an old token with a
        // newer account generation.
        let prompt_cache_account_epoch_before = request
            .execution
            .prompt_cache
            .as_ref()
            .map(|context| (context.current_account_epoch)());
        let prompt_cache_scope = credential_scope(entry, &resolved_route.profile_name);
        let native_thinking_binding_controls_attempt = if effective_protocol.is_anthropic_family() {
            request
                .execution
                .native_tbc_routes
                .clone()
                .or_else(|| {
                    request
                        .execution
                        .thinking_recovery_scope
                        .as_ref()
                        .map(|scope| scope.native_thinking_binding_controls_routes())
                })
                .map(|routes| {
                    routes.attempt(
                        prompt_cache_scope.clone(),
                        request.execution.selected_account.clone(),
                        prompt_cache_account_epoch_before.unwrap_or_default(),
                    )
                })
        } else {
            None
        };
        // Native h3() can be proven false from a selected non-empty API key.
        // Capture through this request's HostAuthenticator OnceCell before the
        // TBC beta policy runs; final SDK signing reuses the same snapshot.
        let captured_credential = if resolved_route.provider_id == ProviderId::AnthropicFirstParty
            && effective_protocol == ProtocolFamily::AnthropicMessages
        {
            authenticator.captured_credential().await?
        } else {
            None
        };
        let request_auth = selected_auth(entry, captured_credential.as_ref());
        let plan_classifier_fallback = if (request_auth == AuthStrategy::ApiKey
            && resolved_route.provider_id == ProviderId::AnthropicFirstParty
            && effective_protocol == ProtocolFamily::AnthropicMessages
            || effective_protocol == ProtocolFamily::FoundryClaude)
            && request
                .execution
                .native_anthropic_request_context
                .as_ref()
                .and_then(|context| context.server_classifier.as_ref())
                .is_some_and(|classifier| {
                    classifier
                        .classifier_context()
                        .string_at("/permission_mode")
                        .as_deref()
                        == Some("plan")
                }) {
            request
                .execution
                .thinking_recovery_scope
                .as_ref()
                .map(|scope| {
                    scope.plan_classifier_fallback(
                        prompt_cache_scope.clone(),
                        request.execution.selected_account.clone(),
                        prompt_cache_account_epoch_before.unwrap_or_default(),
                    )
                })
        } else {
            None
        };
        let mut selected_profile = entry.profile.clone();
        selected_profile.auth = request_auth;
        let native_tbc_first_party_h3 =
            crate::model::thinking_binding_controls::first_party_h3_from_selected_credential(
                captured_credential.as_ref(),
            );
        let uses_session_subscription =
            uses_session_subscription(&prompt_cache_scope, captured_credential.as_ref());
        // Fast mode is a first-party Anthropic request property, not a generic
        // Anthropic-wire feature. Resolve the route before encoding and strip
        // it for custom compatible endpoints, cloud transports, and models
        // without the canonical capability. Doing this before authentication
        // is essential for signed Bedrock/Vertex requests.
        let fast_mode_allowed = route_allows_first_party_fast_mode(&resolved_route, entry);
        let needs_speed_degrade = matches!(
            entry.protocol,
            ProtocolFamily::AnthropicMessages
                | ProtocolFamily::BedrockClaude
                | ProtocolFamily::VertexClaude
                | ProtocolFamily::FoundryClaude
        ) && request.input.service_tier
            == Some(lingxi_llm_client::protocol::ServiceTier::Fast)
            && !fast_mode_allowed;

        let extra_body = crate::anthropic_extra_body::body(request, effective_protocol).cloned();
        let headless_messages = native_route_admitted
            && request.execution.anthropic_request_kind
                == lingxi_llm_client::providers::anthropic::request_policy::AnthropicRequestKind::Main
            && request.execution.prompt_cache.as_ref()
                .and_then(|cache| cache.native_system_prefix.as_ref())
                .is_some_and(|(prefix, _)| {
                    prefix.compatibility_version == crate::model::user_agent::CLAUDE_CODE_REFERENCE_VERSION
                });
        let native_per_turn_effort = should_project_native_per_turn_effort(
            &resolved_route.provider_id,
            effective_protocol,
            native_route_admitted,
            request.execution.anthropic_request_kind,
            &resolved_route.request_model,
            crate::model::thinking_binding_controls::native_b6_disabled(),
        )
        .then(|| {
            effort_policy
                .as_ref()
                .filter(|policy| policy.supported)
                .and_then(|policy| policy.value.as_ref())
                .and_then(native_message_effort)
        })
        .flatten();
        let mut owned: Option<LlmRequest> = None;
        if needs_speed_degrade || effort_policy.is_some() || native_per_turn_effort.is_some() {
            let mut r = request.clone();
            if needs_speed_degrade {
                r.input.service_tier = None;
            }
            if effort_policy.is_some() {
                if let Some(thinking) = r.input.thinking.as_mut() {
                    thinking.effort = None;
                    if *thinking == Default::default() {
                        r.input.thinking = None;
                    }
                }
            }
            owned = Some(r);
        }

        let mut computer_binding = None;
        let interactions = effective_protocol == ProtocolFamily::GeminiInteractions;
        if request.execution.computer_request || interactions {
            let credential = authenticator.captured_credential().await?;
            let account_required = interactions
                || request.execution.computer_native
                || request.input.continuation.is_some()
                || request.execution.expected_computer_binding.is_some()
                || request.execution.computer_submission.is_some();
            if credential.is_some() || account_required {
                let account_scope = if self.account_pool.is_some() {
                    let selected =
                        request.execution.selected_account.as_ref().ok_or_else(|| {
                            LlmError::InvalidRequest {
                            message:
                                "native provider resources require an explicitly selected account"
                                    .into(),
                        }
                        })?;
                    if resolved_route.profile_name != format!("account.{}", selected.account_id)
                        || entry.identity_generation != Some(selected.identity_generation)
                        || self
                            .account_pool
                            .as_ref()
                            .and_then(|pool| pool.account_for_profile(&resolved_route.profile_name))
                            .is_none_or(|account| {
                                account.credential_ref.store_scope != selected.store_scope
                                    || account.identity_generation != selected.identity_generation
                            })
                    {
                        return Err(LlmError::InvalidRequest {
                            message: "native provider resource account identity is stale".into(),
                        });
                    }
                    serde_json::to_string(selected).expect("account resource scope")
                } else {
                    crate::computer::credential_account_scope(credential.as_ref())?
                };
                if request
                    .input
                    .continuation
                    .as_ref()
                    .is_some_and(|reference| reference.account_scope != account_scope)
                {
                    return Err(LlmError::InvalidRequest {
                        message:
                            "native computer continuation belongs to a different captured account"
                                .into(),
                    });
                }
                let binding = lingxi_core::host::NativeContinuationBinding {
                    account: account_scope.clone(),
                    profile: resolved_route.profile_name.clone(),
                    model: resolved_route.request_model.clone(),
                    endpoint: lingxi_llm_client::files::provider_file_endpoint_fingerprint(
                        &entry.base_url,
                    ),
                    protocol: serde_json::to_value(effective_protocol)
                        .map_err(|error| LlmError::InvalidRequest {
                            message: error.to_string(),
                        })?
                        .as_str()
                        .expect("protocol serializes as string")
                        .into(),
                };
                if request
                    .execution
                    .expected_computer_binding
                    .as_ref()
                    .is_some_and(|expected| expected != &binding)
                {
                    return Err(LlmError::InvalidRequest { message: "native computer receipt does not match the current account, profile, model, endpoint or protocol".into() });
                }
                if request.execution.computer_request {
                    computer_binding = Some(binding);
                }
                owned
                    .get_or_insert_with(|| request.clone())
                    .execution
                    .account_scope = Some(account_scope);
            }
        }

        // Implicit conversation references use the same captured credentials
        // as sealing. A profile label alone is never an account identity.
        if request.execution.account_scope.is_none()
            && lingxi_llm_client::ContinuationCapability::for_profile(&entry.profile)
                != lingxi_llm_client::ContinuationCapability::Unsupported
            && self.account_pool.is_none()
        {
            if let Some(credential) = authenticator.captured_credential().await? {
                // An empty captured credential has no account identity. The
                // implicit scope is optional for a request without its own
                // continuation, so it goes out unscoped and the provider decides
                // on the credential; a request carrying a continuation still
                // requires an identity.
                match crate::computer::credential_account_scope(Some(&credential)) {
                    Ok(account_scope) => {
                        owned
                            .get_or_insert_with(|| request.clone())
                            .execution
                            .account_scope = Some(account_scope);
                    }
                    Err(_) if request.input.continuation.is_none() => {}
                    Err(error) => return Err(error),
                }
            }
        }

        let mut prepared_prompt_cache = None;
        if let Some((context, account_epoch_before)) = request
            .execution
            .prompt_cache
            .as_ref()
            .zip(prompt_cache_account_epoch_before)
        {
            use lingxi_llm_client::providers::anthropic::system_prompt::PromptCacheSubscriberState;
            let caching_enabled = request.execution.enable_prompt_caching.unwrap_or(true)
                && lingxi_llm_client::providers::anthropic::system_prompt::prompt_caching_enabled(
                    &request.input.model,
                    effective_protocol,
                );
            let caching_requested = request.execution.enable_prompt_caching.unwrap_or(true);

            // The logical request may have been assembled before an account
            // change. Read the live Host generation immediately before the
            // request-scoped credential await, then again afterward. A stable
            // pair binds this call to the current account; a changed pair
            // keeps the earlier epoch so late responses cannot be attributed
            // to the new account using credential material captured mid-swap.
            let subscriber = if !caching_requested || context.native_bare_mode {
                PromptCacheSubscriberState::NotSubscriber
            } else if context.native_unix_socket {
                // Native resolves this path directly from the OAuth token env;
                // the selected Host credential scope does not prove that source.
                PromptCacheSubscriberState::Unknown
            } else if resolved_route.provider_id == ProviderId::AnthropicFirstParty
                && effective_protocol == ProtocolFamily::AnthropicMessages
                && request_auth == AuthStrategy::OAuthBearer
                && entry.base_url.trim_end_matches('/') == "https://api.anthropic.com"
            {
                let selected_credential = authenticator.captured_credential().await?;
                match selected_credential.as_ref() {
                    Some(Credential::AnthropicOAuth {
                        access_token,
                        scopes,
                    }) if !access_token.is_empty()
                        && lingxi_llm_client::auth::oauth::anthropic::subscription_from_scopes(
                            scopes,
                        ) =>
                    {
                        PromptCacheSubscriberState::Subscriber
                    }
                    Some(Credential::AnthropicOAuth { .. }) | Some(_) | None => {
                        PromptCacheSubscriberState::NotSubscriber
                    }
                }
            } else if matches!(
                resolved_route.provider_id,
                ProviderId::Custom { .. } | ProviderId::OpenAICompatible { .. }
            ) || (resolved_route.provider_id == ProviderId::AnthropicFirstParty
                && effective_protocol == ProtocolFamily::AnthropicMessages
                && request_auth == AuthStrategy::OAuthBearer)
            {
                PromptCacheSubscriberState::Unknown
            } else {
                PromptCacheSubscriberState::NotSubscriber
            };
            let account_epoch_after = (context.current_account_epoch)();
            let account_epoch_stale = account_epoch_before != account_epoch_after;
            let account_epoch = if account_epoch_stale {
                account_epoch_before
            } else {
                account_epoch_after
            };
            let is_subscriber = subscriber == PromptCacheSubscriberState::Subscriber;
            let mut cache_policy = context.policy.clone();
            if effective_protocol.is_anthropic_family() {
                if let Some(load_settings) = &context.ttl_settings {
                    cache_policy.prompt_cache_ttl_settings = load_settings()?;
                }
            }
            cache_policy.prompt_cache_ttl_inputs.subscriber = subscriber;
            cache_policy.prompt_cache_ttl_inputs.is_using_overage = is_subscriber
                && !account_epoch_stale
                && (context.overage_for_scope)(&prompt_cache_scope, account_epoch);

            let request_for_encoding = owned.get_or_insert_with(|| request.clone());
            crate::prompt_projection::apply_system(
                request_for_encoding,
                Some(&selected_profile),
                effective_protocol,
                cache_policy,
                caching_enabled || request.execution.classifier_system_blocks,
            );
            if request.execution.query_source.as_deref() == Some("prompt_suggestion") {
                use lingxi_llm_client::providers::anthropic::system_prompt::ForkMessageCachePolicy;
                let fork_point = request.execution.fork_point_message_id.and_then(|id| {
                    request
                        .execution
                        .request_message_source_indices
                        .get(&id)
                        .copied()
                });
                let policy = ForkMessageCachePolicy::for_profile(
                    &selected_profile,
                    context.policy.gate(),
                    fork_point,
                    telemetry::feature_flags::flag_bool("tengu_basalt_spur", false),
                    telemetry::feature_flags::flag_bool("tengu_basalt_scarp", false),
                );
                lingxi_llm_client::providers::anthropic::system_prompt::apply_fork_message_breakpoints(
                    &mut request_for_encoding.input,
                    caching_enabled,
                    policy,
                );
            } else if native_route_admitted && request.execution.sdk_manual_compaction {
                lingxi_llm_client::providers::anthropic::system_prompt::apply_skip_cache_write_breakpoint(
                    &mut request_for_encoding.input,
                    caching_enabled,
                );
            } else if !request.execution.classifier_system_blocks
                // The two-stage permission classifier owns its history and
                // action checkpoints. Its per-stage suffix is never cached.
                && !(effective_protocol.is_anthropic_family()
                    && request.execution.classifier_cache_layout.is_some())
                && !(headless_messages
                    && caching_enabled
                    && cache_headless_announcement(request_for_encoding))
            {
                lingxi_llm_client::providers::anthropic::system_prompt::apply_last_message_breakpoint(
                    &mut request_for_encoding.input,
                    caching_enabled,
                );
            }
            if request.input.prompt_cache == Default::default() {
                crate::classifier_cache::adapt_generated_claude_cache(
                    &mut request_for_encoding.input,
                    &selected_profile,
                    &resolved_route.request_model,
                    if request.stream {
                        lingxi_llm_client::RequestMode::Stream
                    } else {
                        lingxi_llm_client::RequestMode::Complete
                    },
                );
            } else if crate::classifier_cache::requires_cache_adaptation(&selected_profile) {
                // Restricted providers must validate the caller's explicit
                // policy rather than silently degrading it with generated hints.
                request_for_encoding.input.prompt_cache = request.input.prompt_cache.clone();
            }
            prepared_prompt_cache = Some(PreparedPromptCacheContext {
                scope: prompt_cache_scope.clone(),
                account_epoch,
                account_epoch_stale,
                is_subscriber,
            });
        }

        // The default prompt-cache breakpoint targets the last eligible
        // conversation block. Native's per-turn effort marker is a synthetic
        // empty system row, so append it only after cache projection has
        // selected and attached the user-message breakpoint.
        if let Some(effort) = native_per_turn_effort {
            let request_for_encoding = owned.get_or_insert_with(|| request.clone());
            reconcile_per_turn_effort(
                request_for_encoding,
                effort,
                effective_protocol,
                headless_messages,
            );
        }
        if plan_classifier_fallback
            .as_ref()
            .is_some_and(crate::thinking_scope::PlanClassifierFallback::is_active)
        {
            let request = owned.get_or_insert_with(|| request.clone());
            if let Some(context) = request.execution.native_anthropic_request_context.as_mut() {
                context.server_classifier = None;
            }
        }
        let request = owned.as_ref().unwrap_or(request);

        validate_capabilities(request, resolved_route.capabilities)?;

        let mut routed_request;
        let encoding_request = if request.input.model == resolved_route.request_model {
            request
        } else {
            routed_request = request.clone();
            routed_request
                .input
                .model
                .clone_from(&resolved_route.request_model);
            &routed_request
        };
        let mut profile = selected_profile;
        profile.protocol = crate::upstream::family(&effective_protocol);
        let (wire_draft, mut provider_request) = Box::pin(crate::execution::prepare(
            &self.cache,
            profile,
            request_auth,
            &resolved_route,
            encoding_request,
            transport,
            authenticator.clone(),
            crate::execution::PreparationOptions {
                mode: if request.stream {
                    lingxi_llm_client::RequestMode::Stream
                } else {
                    lingxi_llm_client::RequestMode::Complete
                },
                fast_capability: fast_mode_allowed
                    .then_some(lingxi_llm_client::protocol::CapabilitySupport::Supported),
                dispatch,
            },
        ))
        .await
        .map_err(|error| {
            host_failure
                .lock()
                .expect("host failure")
                .take()
                .unwrap_or(error)
        })?;
        provider_request.json_encoding =
            lingxi_llm_client::exact_json::JsonEncoding::for_protocol(effective_protocol);
        // Native Anthropic requests omit the default tool choice. Apply this
        // before authentication so the final body is also the signed body.
        if matches!(effective_protocol, ProtocolFamily::AnthropicMessages) {
            lingxi_llm_client::providers::anthropic::request_policy::omit_default_auto_tool_choice(
                &mut provider_request.body_json,
                &mut provider_request.json_string_overrides,
                &encoding_request.input.tool_choice,
            )
            .map_err(crate::upstream::error)?;
        }
        if authenticate {
            // Inspection and every later handshake/seal share this draft's
            // material. Only the initial inspection uses the caller's time;
            // SDK callbacks sign their final body at the current time.
            provider_request = Self::authenticate_at(
                &authenticator,
                &resolved_route.profile_name,
                provider_request,
                now,
            )
            .await?;
        }
        if request.stream
            && entry.supports_websockets
            && matches!(effective_protocol, ProtocolFamily::OpenAiResponses)
        {
            provider_request.stream_transport = ProviderStreamTransport::ResponsesWebSocket;
            provider_request.websocket_connect_timeout_ms = entry.websocket_connect_timeout_ms;
        }

        Ok(PreparedLlmCall {
            credential_scope: prompt_cache_scope.clone(),
            request_auth,
            uses_session_subscription,
            local_tool_search_admitted: request.execution.local_tool_search_admitted,
            request_session_id: request.execution.request_session_id.clone(),
            api_attempts_left: request.execution.api_attempts_left.clone(),
            request_dispatch_admission: request.execution.request_dispatch_admission.clone(),
            computer_binding,
            computer_submission: request.execution.computer_submission.clone(),
            server_fallback_lane: None,
            server_fallback: request.execution.server_fallback.clone(),
            server_fallback_betas: request
                .execution
                .thinking_recovery_scope
                .as_ref()
                .map(|scope| {
                    scope.server_fallback_betas(
                        &resolved_route.provider_id,
                        &resolved_route.profile_name,
                        effective_protocol,
                    )
                })
                .unwrap_or_default(),
            refusal_fallback_context: request.execution.refusal_fallback_context.clone(),
            prompt_cache: prepared_prompt_cache,
            thinking_display_probe: Default::default(),
            computed_beta_headers: Vec::new(),
            native_beta_rejection_candidates: Vec::new(),
            planned_native_beta_context: None,
            context_1m_beta_suppressed: request.execution.context_1m_beta_suppressed,
            native_thinking_binding_controls_beta_requested: request
                .execution
                .native_thinking_binding_controls_beta_requested,
            native_tbc_first_party_h3,
            native_thinking_request_type_disabled: request
                .execution
                .native_thinking_request_type_disabled
                .or_else(|| {
                    request
                        .input
                        .thinking
                        .as_ref()
                        .and_then(|thinking| thinking.mode)
                        .map(|mode| mode == lingxi_llm_client::protocol::ThinkingMode::Disabled)
                }),
            native_thinking_mechanically_disabled: request
                .execution
                .native_thinking_mechanically_disabled,
            beta_rejection_state: request
                .execution
                .thinking_recovery_scope
                .as_ref()
                .map(|scope| scope.beta_rejections())
                .unwrap_or_default(),
            native_thinking_binding_controls_attempt,
            thinking_recovery_scope: request.execution.thinking_recovery_scope.clone(),
            plan_classifier_fallback,
            authenticator,
            fast_account_binding: None,
            host_failure,
            wire_draft: Some(wire_draft),
            wire_call: None,
            registered_attempt: request.execution.model_attempt.is_some(),
            anthropic_request_kind: request.execution.anthropic_request_kind,
            native_anthropic_request_context: request
                .execution
                .native_anthropic_request_context
                .clone(),
            classifier_system_blocks: request.execution.classifier_system_blocks,
            continuation_snapshot: Default::default(),
            plain_text_message_content: plain_text_message_content_for_execution(
                &request.execution,
            ),
            plain_text_message_content_indices: {
                let mut indices = source_scalar_user_content_indices(request);
                // Streaming forks use main request policy. Only a real
                // main-loop turn forces the last user message into blocks.
                // The SDK summary instruction retains its scalar source.
                if headless_messages && !request.execution.sdk_manual_compaction {
                    if let Some(last) = request
                        .input
                        .messages
                        .iter()
                        .rposition(|row| !row.content.is_empty())
                    {
                        indices.remove(&last);
                    }
                }
                indices
            },
            stream_fallback: request.execution.stream_fallback,
            extra_body,
            effort_policy,
            anthropic_context_management: request.execution.anthropic_context_management.clone(),
            headless_agent: request.execution.headless_agent,
            native_thinking_display: request.execution.native_thinking_display.clone(),
            fast_mode_allowed,
            route: Route {
                resolved_route,
                protocol: effective_protocol,
            },
            provider_request,
        })
    }

    /// Execute one unregistered request using the shared execution lifecycle.
    pub async fn execute(
        &self,
        request: &LlmRequest,
        transport: Arc<dyn Transport>,
    ) -> Result<lingxi_llm_client::protocol::ChatResponse, LlmError> {
        if request.execution.model_attempt.is_some() {
            return Err(crate::model_attempt::missing_hooks_error());
        }
        let mut prepared = self
            .prepare_on(request, transport.clone(), Default::default())
            .await?;
        self.seal_prepared(&mut prepared).await?;
        let call = prepared.wire_call.take().expect("sealed");
        let received = prepared
            .dispatch_unregistered(call, transport.as_ref(), None)
            .await?;
        let collected = received.collect().await.map_err(crate::upstream::error)?;
        let decoded = crate::execution::decode(&collected);
        collected.finish().await;
        decoded
    }
    pub async fn execute_stream(
        &self,
        request: &LlmRequest,
        transport: Arc<dyn Transport>,
    ) -> Result<lingxi_llm_client::ModelStream, LlmError> {
        if request.execution.model_attempt.is_some() {
            return Err(crate::model_attempt::missing_hooks_error());
        }
        if !request.stream {
            return Err(LlmError::InvalidRequest {
                message: "execute_stream requires LlmRequest.stream = true".into(),
            });
        }
        let mut prepared = self
            .prepare_on(request, transport.clone(), Default::default())
            .await?;
        self.seal_prepared(&mut prepared).await?;
        let call = prepared.wire_call.take().expect("sealed");
        let received = prepared
            .dispatch_unregistered(call, transport.as_ref(), None)
            .await?;
        model_stream(received).await
    }
    pub async fn preconnect_websocket(
        &self,
        request: &LlmRequest,
        transport: Arc<dyn Transport>,
        session: &mut ResponsesSession,
    ) -> Result<(), LlmError> {
        if request.execution.model_attempt.is_some() {
            return Err(crate::model_attempt::missing_hooks_error());
        }
        if session.fallback_to_http() {
            return Ok(());
        }
        let mut req = request.clone();
        req.stream = true;
        let mut prepared = self
            .prepare_on(&req, transport.clone(), Default::default())
            .await?;
        if !matches!(
            prepared.provider_request.stream_transport,
            ProviderStreamTransport::ResponsesWebSocket
        ) {
            return Err(LlmError::InvalidRequest {message:"preconnect_websocket requires an OpenAI Responses profile with supports_websockets=true".into()});
        }
        let mut draft = prepared.wire_draft.take().expect("draft");
        session
            .prepare_using(&mut draft, false, true, Some(transport.clone()))
            .await
            .map_err(|error| crate::execution::restore_error(error, &prepared.host_failure))
    }
    pub async fn prewarm_websocket(
        &self,
        request: &LlmRequest,
        transport: Arc<dyn Transport>,
        session: &mut ResponsesSession,
    ) -> Result<(), LlmError> {
        if request.execution.model_attempt.is_some() {
            return Err(crate::model_attempt::missing_hooks_error());
        }
        let mut req = request.clone();
        req.stream = true;
        let prepared = self
            .prepare_on(&req, transport.clone(), Default::default())
            .await?;
        self.prewarm_prepared_websocket(prepared, transport, session)
            .await
    }
    pub async fn prewarm_prepared_websocket(
        &self,
        prepared: PreparedLlmCall,
        transport: Arc<dyn Transport>,
        session: &mut ResponsesSession,
    ) -> Result<(), LlmError> {
        if prepared.registered_attempt {
            return Err(crate::model_attempt::missing_hooks_error());
        }
        if session.fallback_to_http() {
            return Ok(());
        }
        if !matches!(
            prepared.provider_request.stream_transport,
            ProviderStreamTransport::ResponsesWebSocket
        ) {
            return Err(LlmError::InvalidRequest {
                message:
                    "prewarm_prepared_websocket requires an OpenAI Responses WebSocket request"
                        .into(),
            });
        }
        let (_prepared, received) = self
            .dispatch_unregistered_stream(prepared, transport, session, true)
            .await?;
        let mut stream = model_stream(received).await?;
        while let Some(batch) = stream.next_batch().await {
            for event in batch.events {
                event.map_err(crate::upstream::error)?;
            }
        }
        Ok(())
    }
    pub async fn execute_stream_with_session(
        &self,
        request: &LlmRequest,
        transport: Arc<dyn Transport>,
        session: &mut ResponsesSession,
    ) -> Result<lingxi_llm_client::ModelStream, LlmError> {
        if request.execution.model_attempt.is_some() {
            return Err(crate::model_attempt::missing_hooks_error());
        }
        if !request.stream {
            return Err(LlmError::InvalidRequest {
                message: "execute_stream_with_session requires LlmRequest.stream = true".into(),
            });
        }
        let prepared = self
            .prepare_on(request, transport.clone(), Default::default())
            .await?;
        let (_prepared, received) = self
            .dispatch_unregistered_stream(prepared, transport, session, false)
            .await?;
        model_stream(received).await
    }
    async fn dispatch_unregistered_stream(
        &self,
        mut prepared: PreparedLlmCall,
        transport: Arc<dyn Transport>,
        session: &mut ResponsesSession,
        prewarm: bool,
    ) -> Result<(PreparedLlmCall, lingxi_llm_client::ReceivedCall), LlmError> {
        let websocket = matches!(
            prepared.provider_request.stream_transport,
            ProviderStreamTransport::ResponsesWebSocket
        );
        let raw = transport.clone();
        let mut draft = prepared.wire_draft.take().expect("draft");
        draft.request_mut().headers = prepared
            .provider_request
            .headers
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        draft
            .request_mut()
            .url
            .clone_from(&prepared.provider_request.url);
        draft
            .set_json_body(
                prepared.provider_request.body_json.clone(),
                &prepared.provider_request.json_string_overrides,
            )
            .map_err(crate::upstream::error)?;
        if websocket {
            session
                .prepare_using(&mut draft, prewarm, !prewarm, Some(raw.clone()))
                .await
                .map_err(|error| crate::execution::restore_error(error, &prepared.host_failure))?;
        }
        let call = draft
            .seal()
            .await
            .map_err(|error| crate::execution::restore_error(error, &prepared.host_failure))?;
        let received = prepared
            .dispatch_unregistered(call, raw.as_ref(), websocket.then_some(session))
            .await?;
        Ok((prepared, received))
    }

    /// Resolve, validate, encode, and authenticate an Anthropic
    /// `count_tokens` call. Errors on non-Anthropic routes.
    pub async fn prepare_count_tokens(
        &self,
        request: &LlmRequest,
    ) -> Result<ProviderRequest, LlmError> {
        let captured = self.source.as_ref().map(|_| self.current());
        let runtime = captured.as_deref().unwrap_or(self);
        let route = runtime.resolve_available_route(request)?;
        let entry = runtime
            .routes
            .get(&route.profile_name)
            .ok_or(LlmError::ModelUnavailable)?;
        let (draft, mut host, failure, _) =
            runtime.count_draft(request, &route, entry, None).await?;
        let call = crate::execution::seal(draft, &host, None)
            .await
            .map_err(|error| {
                failure
                    .lock()
                    .expect("host failure")
                    .take()
                    .unwrap_or(error)
            })?;
        host.headers = call.request().headers.iter().cloned().collect();
        host.body_bytes = Some(call.request().body.to_vec());
        Ok(host)
    }
    /// Resolve only content/route facts; no credential, dispatch or generation
    /// policy is evaluated while estimating an input budget.
    pub(crate) fn estimate_input_tokens_for_route(
        &self,
        request: &LlmRequest,
    ) -> Result<u64, LlmError> {
        let captured = self.source.as_ref().map(|_| self.current());
        let runtime = captured.as_deref().unwrap_or(self);
        let route = runtime
            .registry
            .resolve_in(&request.input.model, request.profile.as_deref())?;
        let entry = runtime
            .routes
            .get(&route.profile_name)
            .ok_or(LlmError::ModelUnavailable)?;
        let protocol = entry.effective_protocol(&route);
        crate::anthropic_extra_body::validate(request, protocol)?;
        // A logical builder already recorded this route's protocol/profile.
        // Preserve its bound fingerprint when only the optional physical slot
        // is absent. Reroutes must still project and bind independently.
        if request
            .execution
            .context_usage_protocol
            .or(request.execution.input_protocol)
            == Some(protocol)
            && request.execution.prompt_projection_profile.as_ref() == Some(&entry.profile)
        {
            if let Some(tokens) = request
                .execution
                .context_usage_estimate
                .as_ref()
                .and_then(|usage| usage.tokens_for(request))
            {
                return Ok(tokens);
            }
        }
        let projected = project_route_input(request, protocol, &route, &entry.profile, entry.auth)?;
        Ok(crate::model::count_tokens::approximate_tokens_for_route(
            projected.as_ref(),
            Some(&entry.profile),
            protocol,
        ))
    }

    pub(crate) fn bind_context_usage_for_route(
        &self,
        request: &mut LlmRequest,
    ) -> Result<(), LlmError> {
        let Some(binding) = request.execution.context_usage_binding.clone() else {
            return Ok(());
        };
        let route = self
            .registry
            .resolve_in(&request.input.model, request.profile.as_deref())?;
        let entry = self
            .routes
            .get(&route.profile_name)
            .ok_or(LlmError::ModelUnavailable)?;
        let protocol = entry.effective_protocol(&route);
        request.execution.context_usage_protocol = Some(protocol);
        request.execution.context_usage_wire_model = Some(route.request_model.clone());
        request.execution.prompt_projection_profile = Some(entry.profile.clone());
        binding.bind(request);
        Ok(())
    }

    async fn count_draft(
        &self,
        request: &LlmRequest,
        route: &crate::ResolvedRoute,
        entry: &RouteEntry,
        transport: Option<Arc<dyn Transport>>,
    ) -> Result<
        (
            lingxi_llm_client::RequestDraft,
            ProviderRequest,
            crate::execution::HostFailure,
            Option<u64>,
        ),
        LlmError,
    > {
        let protocol = entry.effective_protocol(route);
        crate::anthropic_extra_body::validate(request, protocol)?;
        let visible = project_route_input(request, protocol, route, &entry.profile, entry.auth)?;
        let request = visible.as_ref();
        validate_capabilities(request, route.capabilities)?;
        if !matches!(protocol, ProtocolFamily::AnthropicMessages) {
            return Err(LlmError::InvalidRequest {
                message: "count_tokens is only available on AnthropicMessages routes".into(),
            });
        }
        let projected =
            crate::prompt_projection::for_count(request, Some(&entry.profile), protocol);
        let request = projected.as_ref();
        let failure = Arc::new(Mutex::new(None));
        let auth = Arc::new(
            crate::execution::HostAuthenticator::for_request(
                self.clone(),
                route.profile_name.clone(),
                None,
                failure.clone(),
            )
            .with_request_credentials(request.execution.request_credentials.as_ref()),
        );
        let captured = auth.captured_credential().await?;
        let credential_revision = auth.captured_credential_revision();
        let request_auth = selected_auth(entry, captured.as_ref());
        let mut profile = entry.profile.clone();
        profile.auth = request_auth;
        let (draft, mut host) = crate::execution::prepare(
            &self.cache,
            profile,
            request_auth,
            route,
            request,
            transport,
            auth,
            crate::execution::PreparationOptions {
                mode: lingxi_llm_client::RequestMode::CountTokens,
                fast_capability: None,
                dispatch: Default::default(),
            },
        )
        .await?;
        crate::prompt_projection::apply_count_output_format(request, &mut host.body_json)?;
        if let Some(extra) = crate::anthropic_extra_body::count(request, protocol) {
            use lingxi_llm_client::providers::anthropic::request_policy::AnthropicRequestPolicy;
            AnthropicRequestPolicy {
                protocol,
                request_kind: request.execution.anthropic_request_kind,
                extra_body: extra.clone(),
                ..Default::default()
            }
            .apply(
                &mut host.body_json,
                &mut host.headers,
                &mut host.json_string_overrides,
                &mut host.url,
            )
            .map_err(crate::upstream::error)?;
        }
        if request.execution.read_token_count {
            // Native322 d8t counts one scalar user string with an explicitly
            // empty tool list. Keep exact text coordinates synchronized when
            // converting the canonical SDK block array to that source shape.
            use lingxi_llm_client::providers::anthropic::request_policy::{
                AnthropicRequestKind, AnthropicRequestPolicy,
            };
            AnthropicRequestPolicy {
                request_kind: AnthropicRequestKind::SideQuery,
                explicit_empty_tools: true,
                plain_text_message_content: true,
                ..Default::default()
            }
            .apply(
                &mut host.body_json,
                &mut host.headers,
                &mut host.json_string_overrides,
                &mut host.url,
            )
            .map_err(crate::upstream::error)?;
        }
        let betas = crate::model::betas::assemble_beta_header(
            crate::model::betas::Provider::Anthropic,
            crate::model::betas::Endpoint::CountTokens,
            &crate::model::betas::BetaContext::for_model(&route.request_model),
        );
        let betas = betas
            .split(',')
            .filter(|beta| !beta.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>();
        lingxi_llm_client::providers::anthropic::request_policy::normalize_count_tokens_message_parameters(
            &mut host.body_json,
            &mut host.headers,
            &mut host.json_string_overrides,
            &mut host.url,
            &betas,
        )
        .map_err(crate::upstream::error)?;
        Ok((draft, host, failure, credential_revision))
    }
    pub(crate) async fn count_tokens_exact(
        &self,
        request: &LlmRequest,
        transport: Arc<dyn Transport>,
        scope: Option<&crate::model::retry_scope::ModelCallRetryScope>,
        before_dispatch: impl FnOnce() -> Result<(), LlmError> + Send,
    ) -> Result<Option<u64>, LlmError> {
        let captured = self.source.as_ref().map(|_| self.current());
        let runtime = captured.as_deref().unwrap_or(self);
        let route = runtime.resolve_available_route(request)?;
        let entry = runtime
            .routes
            .get(&route.profile_name)
            .ok_or(LlmError::ModelUnavailable)?;
        if !matches!(
            entry.effective_protocol(&route),
            ProtocolFamily::AnthropicMessages
        ) {
            return Ok(None);
        }
        // Counting is an auxiliary operation outside the generation watchdog.
        // Bound preparation/authentication, dispatch and response collection together.
        tokio::time::timeout(std::time::Duration::from_secs(120), async {
            let (draft, host, failure, credential_revision) = runtime
                .count_draft(request, &route, entry, Some(transport.clone()))
                .await?;
            let call = crate::execution::seal(draft, &host, None)
                .await
                .map_err(|error| {
                    failure
                        .lock()
                        .expect("host failure")
                        .take()
                        .unwrap_or(error)
                })?;
            let count_key = scope.map(|scope| {
                let key = exact_count_key(&call, entry.identity_generation, credential_revision);
                (scope, key)
            });
            if let Some(tokens) = count_key.and_then(|(scope, key)| scope.exact_context_count(key))
            {
                return Ok(Some(tokens));
            }
            let mut admission_error = None;
            let collected = call
                .dispatch_once_using(transport.as_ref(), || {
                    let admitted = before_dispatch().and_then(|()| {
                        if let Some(budget) = request.execution.api_attempts_left.as_ref() {
                            budget
                                .reserve()
                                .ok_or(LlmError::ApiAttemptsExhausted)?
                                .commit();
                        }
                        Ok(())
                    });
                    admitted.map_err(|error| {
                        admission_error = Some(error.clone());
                        crate::execution::wire_error(error)
                    })
                })
                .await
                .map_err(|error| admission_error.unwrap_or_else(|| crate::upstream::error(error)))?
                .collect()
                .await
                .map_err(crate::upstream::error)?;
            let result = collected
                .decode_token_count()
                .map(Some)
                .map_err(crate::upstream::error);
            collected.finish().await;
            if let (Ok(Some(tokens)), Some((scope, key))) = (&result, count_key) {
                scope.record_exact_context_count(key, *tokens);
            }
            result
        })
        .await
        .map_err(|_| LlmError::TransportTimeout {
            message: "Exact token counting exceeded its 120 second deadline".into(),
        })?
    }

    /// Upload raw media bytes via the Gemini File API resumable protocol.
    ///
    /// Resolves `model_or_alias` exactly like [`prepare`](Self::prepare) and
    /// requires the resolved profile's protocol family to be EXACTLY
    /// [`ProtocolFamily::GeminiGenerateContent`] — Vertex Gemini does not use
    /// the File API (media goes through GCS URIs there), so `VertexGemini`
    /// routes are rejected with [`LlmError::InvalidRequest`].
    ///
    /// Two-leg flow, both legs authenticated through the same path as
    /// `prepare` (`x-goog-api-key` for `ApiKey`-auth Gemini profiles):
    ///
    /// 1. START — `POST {upload_base}/upload/v1beta/files` with metadata; the
    ///    response's `x-goog-upload-url` header is the session URL.
    /// 2. UPLOAD+FINALIZE — `POST` the raw `bytes` (via
    ///    `ProviderRequest::body_bytes`) to that session URL.
    ///
    /// Non-2xx responses on either leg map through the shared Gemini error
    /// taxonomy. The returned [`crate::GeminiFile`] is NOT polled here:
    /// callers must poll
    /// [`Self::wait_for_file_active`] until
    /// `state == "ACTIVE"` for video/PDF uploads (or use the
    /// [`Self::wait_for_file_active`] convenience); images are typically
    /// `ACTIVE` immediately. A `FAILED` state passes through as data, not an
    /// error. The resulting `uri` plugs into
    /// [`crate::ContentBlock::ImageUrl`], which the Gemini codec encodes as a
    /// `file_data.file_uri` part.
    pub async fn upload_file(
        &self,
        model_or_alias: &str,
        bytes: Vec<u8>,
        mime_type: &str,
        display_name: &str,
        transport: Arc<dyn Transport>,
    ) -> Result<crate::GeminiFile, LlmError> {
        let route = self.registry.resolve(model_or_alias)?;
        let entry = self
            .routes
            .get(&route.profile_name)
            .ok_or(LlmError::ModelUnavailable)?;
        let failure = Arc::new(Mutex::new(None));
        let auth = crate::execution::HostAuthenticator::live(self.clone(), None, failure.clone());
        let http = transport.clone();
        let mut profile = entry.profile.clone();
        profile.auth = lingxi_llm_client::protocol::AuthStrategy::Bearer;
        let service =
            lingxi_llm_client::FileService::new(http.as_ref(), &profile, Some(&auth), None, None);
        service
            .upload_gemini_unpolled(&lingxi_llm_client::UploadFile {
                filename: display_name.into(),
                media_type: mime_type.into(),
                bytes: bytes.into(),
            })
            .await
            .map_err(|e| crate::execution::restore_error(e, &failure))
    }

    /// Wait for readiness through the shared file lifecycle service.
    pub async fn wait_for_file_active(
        &self,
        model_or_alias: &str,
        file_name: &str,
        transport: Arc<dyn Transport>,
        poll: FileActivationPoll,
    ) -> Result<crate::GeminiFile, LlmError> {
        let route = self.registry.resolve(model_or_alias)?;
        let entry = self
            .routes
            .get(&route.profile_name)
            .ok_or(LlmError::ModelUnavailable)?;
        let failure = Arc::new(Mutex::new(None));
        let auth = crate::execution::HostAuthenticator::live(self.clone(), None, failure.clone());
        let http = transport.clone();
        let mut profile = entry.profile.clone();
        profile.auth = lingxi_llm_client::protocol::AuthStrategy::Bearer;
        let service =
            lingxi_llm_client::FileService::new(http.as_ref(), &profile, Some(&auth), None, None);
        service
            .poll_gemini_active(file_name, poll.interval, poll.max_wait)
            .await
            .map_err(|e| crate::execution::restore_error(e, &failure))
    }

    /// Preparation inspection uses the same SDK authenticator as live sends.
    async fn authenticate_at(
        authenticator: &crate::execution::HostAuthenticator,
        profile_name: &str,
        mut request: ProviderRequest,
        now: std::time::SystemTime,
    ) -> Result<ProviderRequest, LlmError> {
        let mut wire = lingxi_llm_client::HttpRequest {
            method: request.method.clone(),
            url: request.url.clone(),
            headers: request
                .headers
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            body: request.wire_body_bytes()?.into(),
            timeout: None,
            http1_header_layout: None,
        };
        authenticator
            .authenticate_at(profile_name, &mut wire, now)
            .await?;
        request.headers = wire.headers.into_iter().collect();
        if let Ok(body) =
            serde_json::from_slice::<lingxi_llm_client::protocol::JsonPayload>(&wire.body)
        {
            request.body_json = body;
        }
        // Preserve the signed byte image, including exact UTF-16 overrides.
        request.body_bytes = Some(wire.body.to_vec());
        Ok(request)
    }

    /// Load credential material for `entry`, returning `None` when the
    /// credential config is `None` (host opted out of client auth).
    async fn load_credential(
        &self,
        entry: &RouteEntry,
        profile_name: &str,
    ) -> Result<Option<Credential>, LlmError> {
        self.load_versioned_credential(entry, profile_name)
            .await
            .map(|credential| credential.map(|value| value.credential))
            .map_err(|error| error.error)
    }
    async fn load_versioned_credential(
        &self,
        entry: &RouteEntry,
        profile_name: &str,
    ) -> Result<
        Option<crate::auth::provider::VersionedCredential>,
        crate::auth::provider::VersionedCredentialError,
    > {
        if entry.identity_generation.is_none() && self.account_pool.is_some() {
            return Err(LlmError::InvalidRequest {
                message: "host provider credentials require an explicitly selected account".into(),
            }
            .into());
        }
        let scope = credential_scope(entry, profile_name);
        let credential = match &entry.credential {
            CredentialConfig::None => return Ok(None),
            CredentialConfig::Env { var } => {
                EnvCredentialProvider::new(var.clone())
                    .load_versioned(&scope)
                    .await?
            }
            CredentialConfig::Static { .. } | CredentialConfig::HostManaged { .. } => {
                self.credentials
                    .as_ref()
                    .ok_or(LlmError::Authentication {
                        message: String::new(),
                    })?
                    .load_versioned(&scope)
                    .await?
            }
        };
        Ok(Some(credential))
    }

    async fn load_snapshot_credential(
        &self,
        entry: &RouteEntry,
        snapshot: &crate::execution::RequestCredentialSnapshot,
    ) -> Result<Option<Credential>, LlmError> {
        let value = match self
            .load_versioned_credential(entry, &snapshot.profile)
            .await
        {
            Ok(value) => value,
            Err(error) => {
                *snapshot
                    .rejected_credential_revision
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = error.credential_revision;
                return Err(error.error);
            }
        };
        let _ = snapshot
            .credential_revision
            .set(value.as_ref().and_then(|value| value.credential_revision));
        Ok(value.map(|value| value.credential))
    }

    pub(crate) async fn capture_request_credential(
        &self,
        snapshot: &crate::execution::RequestCredentialSnapshot,
    ) -> Result<Option<Credential>, LlmError> {
        let entry = self
            .routes
            .get(&snapshot.profile)
            .ok_or(LlmError::ModelUnavailable)?;
        if entry.auth == AuthStrategy::None {
            return Ok(None);
        }
        snapshot
            .credential
            .get_or_try_init(|| self.load_snapshot_credential(entry, snapshot))
            .await
            .cloned()
    }
}

fn route_allows_first_party_fast_mode(route: &crate::ResolvedRoute, entry: &RouteEntry) -> bool {
    route.provider_id == ProviderId::AnthropicFirstParty
        && entry.protocol == ProtocolFamily::AnthropicMessages
        && entry.base_url.trim_end_matches('/') == "https://api.anthropic.com"
        && crate::model::fast::model_allowed(&route.request_model)
}

fn validate_provider_profile(provider: &crate::ProviderProfile) -> Result<(), LlmError> {
    if provider.supports_websocket_compression {
        return Err(LlmError::InvalidRequest {
            message: format!(
                "provider profile '{}' enables supports_websocket_compression, \
                 but this build does not expose a stable WebSocket compression configuration",
                provider.profile_name
            ),
        });
    }

    if !provider.supports_websockets {
        return Ok(());
    }

    if !matches!(provider.protocol, ProtocolFamily::OpenAiResponses) {
        return Err(LlmError::InvalidRequest {
            message: format!(
                "provider profile '{}' enables supports_websockets but uses protocol {:?}; \
                 Responses WebSocket transport is only valid for OpenAiResponses",
                provider.profile_name, provider.protocol
            ),
        });
    }

    if matches!(provider.auth, AuthStrategy::AwsSigV4) {
        return Err(LlmError::InvalidRequest {
            message: format!(
                "provider profile '{}' enables supports_websockets with AwsSigV4; \
                 Responses WebSocket transport does not support SigV4 signing",
                provider.profile_name
            ),
        });
    }

    Ok(())
}

/// The beta lists produced by Native host policy before `extra.body` is
/// merged.  These are distinct from the final wire beta collection: arbitrary
/// user body fields can carry an `anthropic_beta` entry but do not make a beta
/// a planned Native producer input.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PlannedNativeBetaContext {
    pub(crate) header: Vec<String>,
    pub(crate) generated_body: Vec<String>,
}

impl PlannedNativeBetaContext {
    pub(crate) fn contains(&self, beta: &str) -> bool {
        self.header.iter().any(|candidate| candidate == beta)
            || self
                .generated_body
                .iter()
                .any(|candidate| candidate == beta)
    }

    pub(crate) fn header_contains(&self, beta: &str) -> bool {
        self.header.iter().any(|candidate| candidate == beta)
    }
}

pub struct PreparedLlmCall {
    pub(crate) credential_scope: CredentialScope,
    pub(crate) request_auth: AuthStrategy,
    pub(crate) uses_session_subscription: bool,
    pub(crate) local_tool_search_admitted: bool,
    pub(crate) request_session_id: Option<String>,
    pub(crate) api_attempts_left: Option<crate::ApiAttemptsLeft>,
    request_dispatch_admission: Option<crate::RequestDispatchAdmission>,
    pub(crate) computer_binding: Option<lingxi_core::host::NativeContinuationBinding>,
    pub(crate) computer_submission: Option<Arc<crate::computer::ComputerReceiptSubmission>>,
    pub(crate) server_fallback_lane:
        Option<lingxi_llm_client::providers::anthropic::fallback_request::ServerLane>,
    pub(crate) server_fallback:
        Option<lingxi_llm_client::providers::anthropic::fallback_request::RequestPolicy>,
    pub(crate) server_fallback_betas:
        lingxi_llm_client::providers::anthropic::fallback_request::ServerBetaState,
    pub(crate) refusal_fallback_context:
        Option<lingxi_core::host::refusal_driver::FallbackTargetContext>,
    /// Selected credential scope, subscriber fact and account generation used
    /// by the late prompt projection for response observations.
    pub(crate) prompt_cache: Option<PreparedPromptCacheContext>,
    pub(crate) thinking_display_probe:
        lingxi_llm_client::providers::anthropic::thinking_display::DisplayProbe,
    pub(crate) computed_beta_headers: Vec<String>,
    /// Native-computed beta header snapshot captured before the extra-body
    /// spread. Error repair classifies against this snapshot, even if that
    /// later spread removes a candidate from the wire request.
    pub(crate) native_beta_rejection_candidates: Vec<String>,
    /// Exact header and host-generated Bedrock body beta lists before custom
    /// extra-body fields are merged.  Used by Native's `DJe`/`Tp` refusal
    /// classifier; it must not be inferred from `request_beta_tokens`.
    pub(crate) planned_native_beta_context: Option<PlannedNativeBetaContext>,
    pub(crate) context_1m_beta_suppressed: bool,
    pub(crate) native_thinking_binding_controls_beta_requested: Option<bool>,
    /// Source-owned h3 fact captured from this request's authentication OnceCell.
    /// Only a selected non-empty API key proves false; all other auth states remain unknown.
    pub(crate) native_tbc_first_party_h3: Option<bool>,
    pub(crate) native_thinking_request_type_disabled: Option<bool>,
    pub(crate) native_thinking_mechanically_disabled: Option<bool>,
    pub(crate) beta_rejection_state:
        lingxi_llm_client::providers::anthropic::beta_repair::ConversationBetaState,
    /// Native TBC membership object captured for this logical query. A later
    /// context reset replaces the scope's active object without retargeting
    /// an in-flight response's eventual QEE mutation.
    pub(crate) native_thinking_binding_controls_attempt:
        Option<crate::thinking_scope::NativeThinkingBindingControlsAttempt>,
    /// Captured conversation-local state for actual request dispatch and
    /// Native tool-change refusal observations.
    pub(crate) thinking_recovery_scope: Option<crate::thinking_scope::ThinkingRecoveryScope>,
    pub(crate) plan_classifier_fallback: Option<crate::thinking_scope::PlanClassifierFallback>,
    pub(crate) authenticator: Arc<crate::execution::HostAuthenticator>,
    pub(crate) fast_account_binding: Option<crate::model::fast_admission::Binding>,
    /// Native Fast admission captured before SDK validation and credential work.
    pub(crate) fast_mode_allowed: bool,
    pub(crate) anthropic_context_management:
        Option<lingxi_llm_client::providers::anthropic::request_policy::AnthropicContextManagement>,
    pub(crate) headless_agent: Option<crate::service::AgentRequestOptions>,
    pub(crate) native_thinking_display:
        Option<lingxi_llm_client::providers::anthropic::thinking_display::ThinkingDisplayPolicy>,
    pub(crate) effort_policy:
        Option<lingxi_llm_client::providers::anthropic::request_policy::AnthropicEffortPolicy>,
    pub(crate) classifier_system_blocks: bool,
    pub(crate) continuation_snapshot: lingxi_llm_client::ConversationRequestSnapshot,
    /// Preserve source plain-string content only for the explicitly uncached
    /// Native Insights side query, while retaining classifier behavior.
    pub(crate) plain_text_message_content: bool,
    pub(crate) plain_text_message_content_indices: std::collections::BTreeSet<usize>,
    pub(crate) anthropic_request_kind:
        lingxi_llm_client::providers::anthropic::request_policy::AnthropicRequestKind,
    pub(crate) native_anthropic_request_context:
        Option<lingxi_llm_client::NativeAnthropicRequestContext>,
    pub(crate) stream_fallback: bool,
    pub(crate) extra_body: Option<lingxi_llm_client::protocol::JsonPayload>,
    pub(crate) host_failure: crate::execution::HostFailure,
    pub(crate) wire_draft: Option<lingxi_llm_client::RequestDraft>,
    pub(crate) wire_call: Option<lingxi_llm_client::PreparedCall>,
    registered_attempt: bool,
    pub route: Route,
    pub provider_request: ProviderRequest,
}

#[cfg(test)]
#[path = "count_catalog_snapshot_tests.rs"]
mod count_catalog_snapshot_tests;

#[cfg(test)]
mod physical_input_projection_tests {
    use super::*;

    #[test]
    fn unchanged_input_stays_borrowed_and_measured_prefix_precedes_cold_projection() {
        let mut provider = crate::builtin_presets()
            .providers
            .into_iter()
            .find(|provider| provider.profile_name == "anthropic")
            .unwrap();
        provider.profile_name = "projection-test".into();
        provider.auth = AuthStrategy::None;
        provider.credential = CredentialConfig::None;
        provider.wire_profile = None;
        provider.models.truncate(1);
        let model = &mut provider.models[0];
        model.display_model = "claude-sonnet-4-6".into();
        model.request_model = "claude-sonnet-4-6".into();
        model.billing_model = "claude-sonnet-4-6".into();
        model.aliases.clear();
        model.capabilities.reasoning = true;
        let runtime = ModelRuntime::from_config(ClientConfig {
            providers: vec![provider],
        })
        .unwrap();
        let route = runtime
            .registry
            .resolve_in("claude-sonnet-4-6", Some("projection-test"))
            .unwrap();
        let mut request = LlmRequest::new("claude-sonnet-4-6")
            .with_profile("projection-test")
            .with_user_text("opaque retained history ".repeat(50_000));
        let entry = &runtime.routes["projection-test"];
        let projected = project_route_input(
            &request,
            ProtocolFamily::AnthropicMessages,
            &route,
            &entry.profile,
            entry.auth,
        )
        .unwrap();
        assert!(matches!(projected, std::borrow::Cow::Borrowed(_)));
        assert!(std::ptr::eq(projected.as_ref(), &request));
        drop(projected);

        request.execution.context_usage_protocol = Some(ProtocolFamily::AnthropicMessages);
        request.execution.prompt_projection_profile =
            Some(runtime.routes["projection-test"].profile.clone());
        request.execution.context_usage_estimate =
            crate::context_usage::ContextUsageEstimate::bind(&request, 321);
        request.input.max_tokens = Some(64);
        request.input.metadata = lingxi_llm_client::protocol::JsonPayload::parse(
            r#"{"user_id":"new diagnostic metadata"}"#,
        )
        .unwrap();
        request.input.prompt_cache.automatic =
            Some(lingxi_llm_client::protocol::CacheTtl::FiveMinutes);
        assert_eq!(
            runtime.estimate_input_tokens_for_route(&request).unwrap(),
            321
        );
        request.execution.context_usage_estimate = None;
        assert!(runtime.estimate_input_tokens_for_route(&request).unwrap() > 100_000);
    }
}

#[cfg(test)]
mod plain_text_message_content_tests {
    use super::{
        append_native_per_turn_effort_marker, plain_text_message_content_for_execution,
        reconcile_per_turn_effort, source_scalar_user_content_indices,
    };
    use crate::ExecutionContext;
    use lingxi_llm_client::providers::anthropic::request_policy::AnthropicRequestKind;

    fn execution(
        request_kind: AnthropicRequestKind,
        query_source: Option<&str>,
        enable_prompt_caching: Option<bool>,
        classifier_system_blocks: bool,
    ) -> ExecutionContext {
        ExecutionContext {
            anthropic_request_kind: request_kind,
            query_source: query_source.map(str::to_owned),
            enable_prompt_caching,
            classifier_system_blocks,
            ..ExecutionContext::default()
        }
    }

    #[test]
    fn scalar_user_projection_requires_one_unambiguous_original_source() {
        use lingxi_core::types::MessageId;
        use lingxi_llm_client::protocol::{ConversationMessage, MessageRole};
        use std::collections::{BTreeSet, HashSet};

        let scalar = MessageId::new();
        let array = MessageId::new();
        let other_scalar = MessageId::new();
        let mut request = crate::LlmRequest::new("claude-sonnet-4-6");
        request.input.messages = (0..5)
            .map(|_| ConversationMessage::user_text("same text"))
            .collect();
        request.input.messages[4].role = MessageRole::Assistant;
        request.execution.scalar_user_content_ids = HashSet::from([scalar, other_scalar]);
        request.execution.request_content_source_ids = vec![
            vec![HashSet::from([scalar])],
            vec![HashSet::from([array])],
            vec![HashSet::from([scalar, array])],
            vec![HashSet::new()],
            vec![HashSet::from([scalar])],
        ];
        assert_eq!(
            source_scalar_user_content_indices(&request),
            BTreeSet::from([0])
        );
        request
            .input
            .messages
            .insert(0, ConversationMessage::system_text("system row"));
        request
            .execution
            .request_content_source_ids
            .insert(0, vec![HashSet::new()]);
        assert_eq!(
            source_scalar_user_content_indices(&request),
            BTreeSet::from([1])
        );
        request.execution.request_content_source_ids.pop();
        assert!(source_scalar_user_content_indices(&request).is_empty());
    }

    #[test]
    fn headless_effort_emits_only_changes_across_history_and_retry() {
        use crate::ProtocolFamily::AnthropicMessages;
        use lingxi_llm_client::protocol::{ConversationMessage, MessageRole};
        use lingxi_llm_client::providers::anthropic::types::AnthropicMessageEffort::{High, Low};

        let mut request = crate::LlmRequest::new("claude-sonnet-5-5").with_user_text("one");
        reconcile_per_turn_effort(&mut request, Low, AnthropicMessages, true);
        let mut assistant = ConversationMessage::user_text("response");
        assistant.role = MessageRole::Assistant;
        request.input.messages.push(assistant.clone());
        request
            .input
            .messages
            .push(ConversationMessage::user_text("two"));
        let mut legacy = request.clone();
        reconcile_per_turn_effort(&mut legacy, Low, AnthropicMessages, false);
        assert_eq!(legacy.input.messages.len(), 5);

        reconcile_per_turn_effort(&mut request, Low, AnthropicMessages, true);
        assert_eq!(request.input.messages.len(), 4);
        reconcile_per_turn_effort(&mut request, High, AnthropicMessages, true);
        reconcile_per_turn_effort(&mut request, High, AnthropicMessages, true);
        assert_eq!(request.input.messages.len(), 5);
        request.input.messages.push(assistant);
        request
            .input
            .messages
            .push(ConversationMessage::user_text("three"));
        reconcile_per_turn_effort(&mut request, Low, AnthropicMessages, true);
        let levels: Vec<_> = request
            .input
            .messages
            .iter()
            .filter_map(|row| row.anthropic_options()?.effort)
            .collect();
        assert_eq!(levels, [Low, High, Low]);
    }

    #[test]
    fn synthetic_effort_tail_preserves_scalar_source_indices() {
        use lingxi_core::types::MessageId;
        use lingxi_llm_client::protocol::MessageRole;
        use lingxi_llm_client::providers::anthropic::types::AnthropicMessageEffort;
        use std::collections::{BTreeSet, HashSet};

        let scalar = MessageId::new();
        let mut request = crate::LlmRequest::new("claude-sonnet-4-6").with_user_text("history");
        request.execution.scalar_user_content_ids.insert(scalar);
        request.execution.request_content_source_ids = vec![vec![HashSet::from([scalar])]];
        append_native_per_turn_effort_marker(&mut request, AnthropicMessageEffort::High);
        assert_eq!(request.input.messages.len(), 2);
        assert_eq!(request.input.messages[1].role, MessageRole::System);
        assert!(request.execution.request_content_source_ids[1].is_empty());
        assert_eq!(
            source_scalar_user_content_indices(&request),
            BTreeSet::from([0])
        );

        request.execution.request_content_source_ids.clear();
        append_native_per_turn_effort_marker(&mut request, AnthropicMessageEffort::Low);
        assert!(request.execution.request_content_source_ids.is_empty());
        assert!(source_scalar_user_content_indices(&request).is_empty());

        let mut too_long = crate::LlmRequest::new("claude-sonnet-4-6").with_user_text("history");
        too_long.execution.scalar_user_content_ids.insert(scalar);
        too_long.execution.request_content_source_ids =
            vec![vec![HashSet::from([scalar])], vec![HashSet::from([scalar])]];
        assert!(source_scalar_user_content_indices(&too_long).is_empty());
        append_native_per_turn_effort_marker(&mut too_long, AnthropicMessageEffort::High);
        assert!(too_long.execution.request_content_source_ids.is_empty());
        assert!(source_scalar_user_content_indices(&too_long).is_empty());
    }

    #[test]
    fn plain_string_projection_is_scoped_to_uncached_insights_side_queries() {
        assert!(plain_text_message_content_for_execution(&execution(
            AnthropicRequestKind::SideQuery,
            Some("insights"),
            Some(false),
            false,
        )));
        assert!(!plain_text_message_content_for_execution(&execution(
            AnthropicRequestKind::SideQuery,
            Some("prompt_suggestion"),
            Some(false),
            false,
        )));
        assert!(!plain_text_message_content_for_execution(&execution(
            AnthropicRequestKind::SideQuery,
            Some("insights"),
            None,
            false,
        )));
        assert!(!plain_text_message_content_for_execution(&execution(
            AnthropicRequestKind::Main,
            Some("insights"),
            Some(false),
            false,
        )));
        assert!(plain_text_message_content_for_execution(&execution(
            AnthropicRequestKind::Main,
            None,
            None,
            true,
        )));
    }
}

#[derive(Debug, Clone)]
pub(crate) struct PreparedPromptCacheContext {
    pub scope: CredentialScope,
    /// Generation bound around the selected credential await. When stale is
    /// true, this remains the pre-await epoch so late observations are dropped.
    pub account_epoch: u64,
    pub account_epoch_stale: bool,
    pub is_subscriber: bool,
}

/// Keep provider execution canonical. History projection is the service edge.
async fn model_stream(
    received: lingxi_llm_client::ReceivedCall,
) -> Result<lingxi_llm_client::ModelStream, LlmError> {
    match received.into_stream() {
        Ok(stream) => Ok(stream),
        Err(received) => {
            let collected = received.collect().await.map_err(crate::upstream::error)?;
            let error = crate::execution::decode(&collected)
                .err()
                .unwrap_or(LlmError::ProviderInternal);
            collected.finish().await;
            Err(error)
        }
    }
}

/// Append `beta` to the comma-joined `anthropic-beta` header value if it is not
/// already present.
///
/// - If `existing` is `None`, returns `beta.to_string()` (first entry).
/// - If `existing` already contains `beta` as a comma-separated segment (trimmed
///   match — handles `"a, b"` spacing that arises when headers are joined with
///   `", "`), the original value is returned unchanged.
/// - Otherwise `", beta"` is appended to `existing`.
///
/// **Passing `Some("")` is not expected and would yield a leading comma.**
///
/// **Parity:** mirrors `claude-code/src/utils/betas.ts:251-252` semantics where
/// `OAUTH_BETA_HEADER` is pushed into the beta list only when
/// `isClaudeAISubscriber()` is true, and the list is later joined — it is never
/// a standalone clobbering insert.
///
/// **`constants/oauth.ts:36`:** `OAUTH_BETA_HEADER = 'oauth-2025-04-20'` is the
/// beta value passed to this function by `authenticate()` for OAuth sessions.
#[cfg(test)]
#[must_use]
fn append_beta(existing: Option<&str>, beta: &str) -> String {
    match existing {
        None => beta.to_string(),
        Some(current) => {
            // Check whether `beta` is already a segment (trim to handle ", "-joined lists).
            if current.split(',').any(|seg| seg.trim() == beta) {
                current.to_string()
            } else {
                format!("{current},{beta}")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn local_discovery_projects_schemas_and_replay_without_mutating_history() {
        use super::{portable_local_tool_discovery, LlmRequest};
        use lingxi_llm_client::protocol::ContentBlock;
        let mut request = LlmRequest::new("gpt-6-astra");
        request.input.tools = serde_json::from_value(serde_json::json!([
            {"name":"mcp__docs", "description":"Docs", "input_schema":{"type":"object"}, "defer_loading":true}
        ])).unwrap();
        request.input.messages = serde_json::from_value(serde_json::json!([
            {"role":"user", "content":[{"type":"tool_result", "tool_use_id":"search-1",
              "content":"Found docs", "blocks":[
                {"type":"text", "text":"keep"},
                {"type":"tool_reference", "tool_name":"mcp__docs"}
              ]}]}
        ]))
        .unwrap();
        let original = request.clone();
        let projected = portable_local_tool_discovery(&request).unwrap();
        assert_eq!(request, original);
        assert!(!projected.input.tools[0].defer_loading);
        assert_eq!(
            projected.input.tools[0].input_schema,
            request.input.tools[0].input_schema
        );
        let ContentBlock::ToolResult {
            blocks: Some(blocks),
            ..
        } = &projected.input.messages[0].content[0]
        else {
            panic!("tool result")
        };
        assert_eq!(blocks.array_len(""), Some(2));
        assert_eq!(
            blocks.array_item(0).unwrap().string_at("/text").as_deref(),
            Some("keep")
        );
        assert_eq!(
            blocks.array_item(1).unwrap().string_at("/text").as_deref(),
            Some("Tool available: mcp__docs")
        );
    }

    use super::append_beta;

    // ---- Task 2: `append_beta` pure-fn unit tests ----
    //
    // Reference: `claude-code/src/utils/betas.ts:251-252`:
    //   if (isClaudeAISubscriber()) { betaHeaders.push(OAUTH_BETA_HEADER) }
    // Reference: `claude-code/src/constants/oauth.ts:36`:
    //   export const OAUTH_BETA_HEADER = 'oauth-2025-04-20' as const

    #[test]
    fn append_beta_to_none_returns_beta_alone() {
        assert_eq!(append_beta(None, "oauth-2025-04-20"), "oauth-2025-04-20");
    }

    #[test]
    fn append_beta_to_existing_single_entry_comma_joins() {
        assert_eq!(
            append_beta(Some("claude-code-20250219"), "oauth-2025-04-20"),
            "claude-code-20250219,oauth-2025-04-20",
        );
    }

    #[test]
    fn append_beta_to_existing_multi_entry_appends_at_end() {
        assert_eq!(
            append_beta(
                Some("claude-code-20250219,interleaved-thinking-2025-05-14"),
                "oauth-2025-04-20"
            ),
            "claude-code-20250219,interleaved-thinking-2025-05-14,oauth-2025-04-20",
        );
    }

    #[test]
    fn append_beta_does_not_duplicate_when_already_present() {
        // oauth-2025-04-20 is already in the list — must not be added again.
        assert_eq!(
            append_beta(
                Some("claude-code-20250219,oauth-2025-04-20"),
                "oauth-2025-04-20"
            ),
            "claude-code-20250219,oauth-2025-04-20",
        );
    }

    #[test]
    fn append_beta_does_not_duplicate_when_only_entry() {
        assert_eq!(
            append_beta(Some("oauth-2025-04-20"), "oauth-2025-04-20"),
            "oauth-2025-04-20",
        );
    }

    /// Verify the `authenticate()` clobbering bug is exercised via `append_beta`:
    /// a pre-existing multi-beta header must not be overwritten when oauth is added.
    #[test]
    fn oauth_beta_does_not_clobber_existing_betas() {
        let existing = "claude-code-20250219,interleaved-thinking-2025-05-14";
        let result = append_beta(Some(existing), "oauth-2025-04-20");
        // Both pre-existing betas survive.
        assert!(
            result.split(',').any(|p| p == "claude-code-20250219"),
            "claude-code beta must survive; got: {result}"
        );
        assert!(
            result
                .split(',')
                .any(|p| p == "interleaved-thinking-2025-05-14"),
            "interleaved-thinking beta must survive; got: {result}"
        );
        // And oauth is now present.
        assert!(
            result.split(',').any(|p| p == "oauth-2025-04-20"),
            "oauth beta must be present; got: {result}"
        );
    }

    /// Dedup must work even when segments carry surrounding whitespace from a
    /// `", "`-joined list (e.g., `"a, oauth-2025-04-20"` — the space after
    /// the comma is present).  Passing the same beta again must be a no-op.
    #[test]
    fn append_beta_dedups_with_whitespace() {
        // "a, oauth-2025-04-20" — note the space after the comma.
        let result = append_beta(Some("a, oauth-2025-04-20"), "oauth-2025-04-20");
        assert_eq!(
            result, "a, oauth-2025-04-20",
            "dedup must fire even when the segment has leading whitespace; got: {result}",
        );
    }
}

impl std::fmt::Debug for PreparedLlmCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedLlmCall")
            .field("route", &self.route)
            .finish_non_exhaustive()
    }
}
impl ModelRuntime {
    pub(crate) async fn seal_prepared(
        &self,
        prepared: &mut PreparedLlmCall,
    ) -> Result<(), LlmError> {
        self.seal_prepared_with_session(prepared, None).await
    }
    pub(crate) async fn seal_prepared_with_session(
        &self,
        prepared: &mut PreparedLlmCall,
        mut session: Option<&mut lingxi_llm_client::ConversationSession>,
    ) -> Result<(), LlmError> {
        let mut draft = prepared
            .wire_draft
            .take()
            .ok_or_else(|| LlmError::InvalidRequest {
                message: "request already sealed".into(),
            })?;
        draft.set_native_anthropic_thinking_binding_controls_beta_requested(
            prepared.native_thinking_binding_controls_beta_requested,
        );
        let call = crate::execution::seal_with_session(
            draft,
            &prepared.provider_request,
            Some(&prepared.route.resolved_route.provider_id),
            session.as_deref_mut(),
        )
        .await
        .map_err(|error| {
            prepared
                .host_failure
                .lock()
                .expect("host failure")
                .take()
                .unwrap_or(error)
        })?;
        if let Some(session) = session {
            prepared.continuation_snapshot = session.last_request().clone();
        }
        prepared.provider_request.headers = call.request().headers.iter().cloned().collect();
        if let Ok(body) =
            serde_json::from_slice::<lingxi_llm_client::protocol::JsonPayload>(&call.request().body)
        {
            prepared.provider_request.body_json = body;
        }
        prepared.computed_beta_headers =
            lingxi_llm_client::providers::anthropic::beta_repair::request_betas(
                &prepared.provider_request.headers,
            );
        prepared.wire_call = Some(call);
        Ok(())
    }
}

impl ModelRuntime {
    pub(crate) fn shared_stream_draft(
        prepared: &mut PreparedLlmCall,
    ) -> Result<lingxi_llm_client::RequestDraft, LlmError> {
        let mut draft = prepared
            .wire_draft
            .take()
            .ok_or_else(|| LlmError::InvalidRequest {
                message: "request already sealed".into(),
            })?;
        let http = draft.request_mut();
        http.url.clone_from(&prepared.provider_request.url);
        http.headers = prepared
            .provider_request
            .headers
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        draft
            .set_json_body(
                prepared.provider_request.body_json.clone(),
                &prepared.provider_request.json_string_overrides,
            )
            .map_err(crate::upstream::error)?;
        draft.set_native_anthropic_thinking_binding_controls_beta_requested(
            prepared.native_thinking_binding_controls_beta_requested,
        );
        Ok(draft)
    }

    pub(crate) async fn prepare_shared_stream(
        &self,
        mut prepared: PreparedLlmCall,
        mut draft: lingxi_llm_client::RequestDraft,
        session: &mut lingxi_llm_client::ConversationSession,
    ) -> Result<PreparedLlmCall, LlmError> {
        session
            .prepare(&mut draft)
            .await
            .map_err(crate::upstream::error)?;
        {
            let snapshot = session.last_request();
            prepared.continuation_snapshot = snapshot.clone();
            let transport = session.responses_transport();
            tracing::debug!(target: "llm_runtime::continuation", mode = ?snapshot.mode,
                logical_bytes = snapshot.logical_bytes, wire_bytes = snapshot.wire_bytes,
                new_items = snapshot.new_items,
                websocket_enabled = draft.profile().supports_websockets,
                websocket_prepared = transport.is_some(),
                http_fallback = transport.is_some_and(|transport| transport.fallback_to_http()),
                previous_response_present = transport.is_some_and(|transport| transport.last_response_id().is_some()));
        }

        let call = draft
            .seal()
            .await
            .map_err(|error| crate::execution::restore_error(error, &prepared.host_failure))?;
        prepared.provider_request.headers = call.request().headers.iter().cloned().collect();
        if let Ok(body) =
            serde_json::from_slice::<lingxi_llm_client::protocol::JsonPayload>(&call.request().body)
        {
            prepared.provider_request.body_json = body;
        }
        prepared.computed_beta_headers =
            lingxi_llm_client::providers::anthropic::beta_repair::request_betas(
                &prepared.provider_request.headers,
            );
        prepared.wire_call = Some(call);
        Ok(prepared)
    }
    pub(crate) async fn open_shared_stream(
        &self,
        mut prepared: PreparedLlmCall,
        session: &mut lingxi_llm_client::ConversationSession,
        on_dispatch: &mut (dyn FnMut(&PreparedLlmCall) -> Result<Option<u64>, LlmError> + Send),
        on_headers: &mut (dyn FnMut(Option<u64>, &lingxi_llm_client::ReceivedCall) + Send),
    ) -> Result<
        (
            PreparedLlmCall,
            lingxi_llm_client::ReceivedCall,
            Option<lingxi_llm_client::HttpResponse>,
        ),
        LlmError,
    > {
        let call = prepared
            .wire_call
            .take()
            .ok_or_else(|| LlmError::InvalidRequest {
                message: "request must be sealed before dispatch".into(),
            })?;
        let mut callback_error = None;
        let mut submission = prepared.prepare_computer_submission().await?;
        let mut rate_limit_binding = None;
        let mark = || {
            rate_limit_binding = on_dispatch(&prepared).map_err(|error| {
                callback_error = Some(error.clone());
                crate::execution::wire_error(error)
            })?;
            if let Some(guard) = submission.as_mut() {
                guard.dispatched();
            }
            Ok(())
        };
        let received = session.dispatch(call, mark).await;
        if let Ok(received) = &received {
            on_headers(rate_limit_binding, received);
        }
        if let Some(guard) = submission.as_mut() {
            guard.close().await?;
        }
        let mut received = received
            .map_err(|error| callback_error.unwrap_or_else(|| crate::upstream::error(error)))?;
        let rejection = session
            .preflight_rejection(&mut received)
            .await
            .map_err(crate::upstream::error)?;
        Ok((prepared, received, rejection))
    }
}

impl ModelRuntime {
    pub(crate) async fn authenticate_wire(
        &self,
        profile: &str,
        request: &mut lingxi_llm_client::HttpRequest,
        now: std::time::SystemTime,
        snapshot: Option<&crate::execution::RequestCredentialSnapshot>,
    ) -> Result<(), LlmError> {
        use lingxi_llm_client::auth::{apply_credential, ClientIdentity, CredentialRef};
        if snapshot.is_some_and(|snapshot| snapshot.profile != profile) {
            return Err(LlmError::Authentication {
                message: "credential snapshot belongs to another provider profile".into(),
            });
        }
        let entry = self.routes.get(profile).ok_or(LlmError::ModelUnavailable)?;
        if entry.auth == AuthStrategy::None {
            return Ok(());
        }
        let live;
        let credential = if let Some(snapshot) = snapshot {
            snapshot
                .credential
                .get_or_try_init(|| self.load_snapshot_credential(entry, snapshot))
                .await?
        } else {
            live = self.load_credential(entry, profile).await?;
            &live
        };
        let Some(credential) = credential else {
            return Ok(());
        };
        if matches!(credential, Credential::AnthropicOAuth { .. })
            && credential_scope(entry, profile).forbids_anthropic_oauth()
        {
            return Err(LlmError::Authentication {
                message: "first-party OAuth cannot authenticate this endpoint".into(),
            });
        }
        let material = match credential {
            Credential::ApiKey(secret) | Credential::BearerToken(secret) => {
                CredentialRef::Token(secret)
            }
            Credential::AnthropicOAuth { access_token, .. } => CredentialRef::Token(access_token),
            Credential::AwsSigV4 {
                access_key_id,
                secret_access_key,
                session_token,
            } => CredentialRef::Aws {
                access_key_id,
                secret_access_key,
                session_token: session_token.as_deref(),
            },
            Credential::ChatGptOAuth {
                access_token,
                account_id,
                fedramp,
            } => CredentialRef::ChatGpt {
                access_token,
                account_id: account_id.as_deref(),
                fedramp: *fedramp,
            },
        };
        let mut sdk_profile = entry.profile.clone();
        sdk_profile.auth = selected_auth(entry, Some(credential));
        if credential_scope(entry, profile).selects_anthropic_auth() {
            request.headers.retain(|(name, _)| {
                !name.eq_ignore_ascii_case("authorization")
                    && !name.eq_ignore_ascii_case("x-api-key")
            });
        }
        apply_credential(
            request,
            &sdk_profile,
            material,
            ClientIdentity {
                user_agent: crate::auth::copilot::COPILOT_USER_AGENT,
                editor_version: crate::auth::copilot::COPILOT_EDITOR_VERSION,
                plugin_version: crate::auth::copilot::COPILOT_EDITOR_PLUGIN_VERSION,
            },
            now,
        )
        .map_err(crate::upstream::error)
    }
}

impl PreparedLlmCall {
    async fn dispatch_unregistered(
        &self,
        call: lingxi_llm_client::PreparedCall,
        transport: &dyn Transport,
        session: Option<&mut ResponsesSession>,
    ) -> Result<lingxi_llm_client::ReceivedCall, LlmError> {
        let check_admission = || {
            if self
                .request_dispatch_admission
                .as_ref()
                .is_some_and(|gate| !gate.is_admitted())
            {
                Err(LlmError::RequestDispatchRejected {
                    prior_dispatch: false,
                })
            } else {
                Ok(())
            }
        };
        if self.computer_submission.is_some() {
            check_admission()?;
            if self
                .api_attempts_left
                .as_ref()
                .is_some_and(|budget| budget.remaining() == 0)
            {
                return Err(LlmError::ApiAttemptsExhausted);
            }
        }
        let mut submission = self.prepare_computer_submission().await?;
        let mut callback_error = None;
        let dispatch = || {
            let admission = check_admission().and_then(|()| {
                if let Some(budget) = &self.api_attempts_left {
                    budget
                        .reserve()
                        .ok_or(LlmError::ApiAttemptsExhausted)?
                        .commit();
                }
                Ok(())
            });
            admission.map_err(|error| {
                callback_error = Some(error.clone());
                crate::execution::wire_error(error)
            })?;
            if let Some(guard) = submission.as_mut() {
                guard.dispatched();
            }
            Ok(())
        };
        let received = match session {
            Some(session) => {
                session
                    .dispatch_using(call, dispatch, Some(transport))
                    .await
            }
            None => call.dispatch_once_using(transport, dispatch).await,
        };
        if let Some(guard) = submission.as_mut() {
            guard.close().await?;
        }
        received.map_err(|error| callback_error.unwrap_or_else(|| crate::upstream::error(error)))
    }

    pub(crate) async fn prepare_computer_submission(
        &self,
    ) -> Result<Option<crate::computer::PendingComputerSubmission>, LlmError> {
        match &self.computer_submission {
            Some(submission) => Ok(Some(submission.prepare_dispatch().await?)),
            None => Ok(None),
        }
    }
    /// Exact model prices retained before the physical generation dispatch.
    pub fn pricing_snapshot(&self) -> Option<lingxi_llm_client::FrozenPricing> {
        self.wire_call
            .as_ref()
            .map(lingxi_llm_client::PreparedCall::pricing_snapshot)
            .or_else(|| {
                let draft = self.wire_draft.as_ref()?;
                lingxi_llm_client::FrozenPricing::capture(
                    draft.profile(),
                    &draft.model().display_model,
                    &draft.model().request_model,
                )
                .ok()
            })
    }
}

#[cfg(test)]
#[path = "client_auth_snapshot_tests.rs"]
mod auth_snapshot_tests;

#[cfg(test)]
#[path = "client_dynamic_auth_tests.rs"]
mod dynamic_auth_tests;

#[cfg(test)]
#[path = "client_prompt_target_tests.rs"]
mod prompt_target_tests;

#[cfg(test)]
mod shared_client_regression {
    use super::*;

    #[derive(Debug)]
    struct MetadataOnlyProvider;

    impl CredentialProvider for MetadataOnlyProvider {
        fn source<'a>(
            &'a self,
            scope: &'a CredentialScope,
        ) -> crate::BoxFuture<'a, Result<crate::CredentialSource, LlmError>> {
            Box::pin(async move {
                assert_eq!(
                    scope.credential_id.as_deref(),
                    Some(scope.profile_name.as_str())
                );
                Ok(crate::CredentialSource::Environment {
                    variable: format!("{}_KEY", scope.profile_name),
                })
            })
        }

        fn load<'a>(
            &'a self,
            _scope: &'a CredentialScope,
        ) -> crate::BoxFuture<'a, Result<Credential, LlmError>> {
            panic!("credential source inspection must not load or refresh credentials");
        }
    }

    #[tokio::test]
    async fn credential_source_uses_exact_profile_and_never_executes_authentication() {
        let profiles = ["alpha", "beta"].into_iter().map(|profile| {
            serde_json::json!({
                "provider_id":"open_ai", "profile_name":profile,
                "base_url":"https://api.openai.com/v1", "protocol":"open_ai_responses",
                "auth":"api_key", "credential":{"type":"host_managed","id":profile},
                "models":[{"display_model":"shared-model","request_model":"shared-model","billing_model":"shared-model",
                    "capabilities":{"streaming":true,"tools":false,"vision":false,"documents":false,"reasoning":false,"structured_output":false}}]
            })
        }).collect::<Vec<_>>();
        let config = serde_json::from_value(serde_json::json!({"providers":profiles})).unwrap();
        let client = ModelRuntime::from_config(config)
            .unwrap()
            .with_credential_provider(Arc::new(MetadataOnlyProvider));
        for profile in ["alpha", "beta"] {
            assert_eq!(
                client
                    .credential_source("shared-model", Some(profile))
                    .await
                    .unwrap(),
                crate::CredentialSource::Environment {
                    variable: format!("{profile}_KEY")
                }
            );
        }
        assert!(client
            .credential_source("shared-model", Some("missing"))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn credential_source_without_provider_metadata_is_unknown_not_absent() {
        let config: ClientConfig = serde_json::from_value(serde_json::json!({"providers":[{
            "provider_id":"open_ai", "profile_name":"snapshot", "base_url":"https://api.openai.com/v1",
            "protocol":"open_ai_responses", "auth":"api_key", "credential":{"type":"host_managed","id":"snapshot-key"},
            "models":[{"display_model":"shared-model","request_model":"shared-model","billing_model":"shared-model",
                "capabilities":{"streaming":true,"tools":false,"vision":false,"documents":false,"reasoning":false,"structured_output":false}}]
        }]})).unwrap();
        #[derive(Debug)]
        struct UnsupportedMetadata;
        impl CredentialProvider for UnsupportedMetadata {
            fn load<'a>(
                &'a self,
                _: &'a CredentialScope,
            ) -> crate::BoxFuture<'a, Result<Credential, LlmError>> {
                panic!("metadata must not execute the provider");
            }
        }
        let client = ModelRuntime::from_config(config)
            .unwrap()
            .with_credential_provider(Arc::new(UnsupportedMetadata));
        assert_eq!(
            client
                .credential_source("shared-model", Some("snapshot"))
                .await
                .unwrap(),
            crate::CredentialSource::Unknown
        );
    }

    #[test]
    fn output_budget_resolution_uses_selected_profile_default_and_cap() {
        let model = |request_model: &str| {
            serde_json::json!({
                "display_model": "claude-opus-4-6",
                "request_model": request_model,
                "billing_model": request_model,
                "capabilities": {
                    "streaming": true,
                    "tools": false,
                    "vision": false,
                    "documents": false,
                    "reasoning": true,
                    "structured_output": false
                }
            })
        };
        let provider = |profile_name: &str, request_model: &str| {
            serde_json::json!({
                "provider_id": "anthropic_first_party",
                "profile_name": profile_name,
                "base_url": "https://api.anthropic.com",
                "protocol": "anthropic_messages",
                "auth": "none",
                "credential": {"type": "none"},
                "models": [model(request_model)]
            })
        };
        let config: ClientConfig = serde_json::from_value(serde_json::json!({
            "providers": [
                provider("primary", "primary-wire-model"),
                provider("alternate", "alternate-wire-model")
            ]
        }))
        .unwrap();
        let mut client = ModelRuntime::from_config(config).unwrap();
        for (profile_name, application_default, maximum) in
            [("primary", 18_000, 24_000), ("alternate", 7_000, 9_000)]
        {
            let routes = Arc::make_mut(&mut client.routes);
            let selected = routes
                .get_mut(profile_name)
                .expect("test profile was configured");
            let selected_model = selected
                .profile
                .models
                .iter_mut()
                .find(|model| model.request_model.ends_with("wire-model"))
                .expect("test model was configured");
            selected_model.metadata.application_output_tokens = Some(application_default);
            selected_model.metadata.max_output_tokens = Some(maximum);
        }

        let primary_default = client
            .resolve_output_budget_in("claude-opus-4-6", Some("primary"), None)
            .unwrap();
        assert_eq!(primary_default.value, Some(18_000));
        assert_eq!(primary_default.maximum, Some(24_000));
        assert_eq!(
            primary_default.source,
            lingxi_llm_client::client::OutputBudgetSource::ApplicationDefault
        );

        let alternate_default = client
            .resolve_output_budget_in("claude-opus-4-6", Some("alternate"), None)
            .unwrap();
        assert_eq!(alternate_default.value, Some(7_000));
        assert_eq!(alternate_default.maximum, Some(9_000));

        let primary_capped = client
            .resolve_output_budget_in("claude-opus-4-6", Some("primary"), Some(30_000))
            .unwrap();
        assert_eq!(primary_capped.value, Some(24_000));
        assert_eq!(primary_capped.maximum, Some(24_000));
        assert_eq!(
            primary_capped.source,
            lingxi_llm_client::client::OutputBudgetSource::ClampedExplicit
        );
    }

    #[test]
    fn output_budget_uses_the_exact_catalog_row_when_wire_ids_are_shared() {
        let source = serde_json::json!({"providers":[{
            "provider_id":"anthropic_first_party", "profile_name":"proxy", "protocol":"anthropic_messages",
            "auth":"none", "credential":{"type":"none"}, "base_url":"https://proxy.test",
            "models":[
                {"display_model":"Small", "request_model":"shared", "billing_model":"shared", "metadata":{"applicationOutputTokens":32000,"maxOutputTokens":8192}},
                {"display_model":"Large", "request_model":"shared", "billing_model":"shared", "metadata":{"applicationOutputTokens":48000,"maxOutputTokens":64000}}
            ]
        }]});
        let mut config: ClientConfig = serde_json::from_value(source.clone()).unwrap();
        // Application defaults belong to the SDK source snapshot, while the
        // host metadata projection contains published display facts only.
        let mut sdk_source = source["providers"][0].clone();
        sdk_source.as_object_mut().unwrap().remove("credential");
        config.providers[0].wire_profile = Some(serde_json::from_value(sdk_source).unwrap());
        let client = ModelRuntime::from_config(config).unwrap();
        let small = client
            .resolve_output_budget_in("Small", Some("proxy"), None)
            .unwrap();
        let large = client
            .resolve_output_budget_in("Large", Some("proxy"), None)
            .unwrap();
        assert_eq!(small.value, Some(8192));
        assert_eq!(
            small.source,
            lingxi_llm_client::client::OutputBudgetSource::ClampedApplicationDefault
        );
        assert_eq!(large.value, Some(48000));
        assert_eq!(large.maximum, Some(64000));
    }

    #[tokio::test]
    async fn canonical_openai_controls_survive_host_anthropic_wire_policy() {
        let config: ClientConfig = serde_json::from_value(serde_json::json!({"providers":[{
            "provider_id":"open_ai", "profile_name":"openai", "base_url":"https://api.openai.com/v1", "protocol":"open_ai_responses", "auth":"none", "credential":{"type":"none"},
            "models":[{"display_model":"gpt-5","request_model":"gpt-5","billing_model":"gpt-5","capabilities":{"streaming":true,"tools":true,"vision":false,"documents":false,"reasoning":true,"structured_output":true}}]
        }]})).unwrap();
        let client = ModelRuntime::from_config(config).unwrap();
        let mut request = LlmRequest::new("gpt-5").with_user_text("test");
        request.input.service_tier = Some(lingxi_llm_client::protocol::ServiceTier::Fast);
        request.input.tools.push(
            serde_json::from_value(serde_json::json!({
                "name": "Read",
                "description": "Read a file",
                "input_schema": {"type": "object", "properties": {}}
            }))
            .unwrap(),
        );
        let prepared = client.prepare(&request).await.unwrap();
        // This configured SDK catalog row uses FastWire::Fast. The host must
        // preserve the SDK choice instead of removing the selected tier.
        assert_eq!(
            prepared
                .provider_request
                .body_json
                .string_at("/service_tier")
                .as_deref(),
            Some("fast")
        );
        assert_eq!(
            prepared
                .provider_request
                .body_json
                .string_at("/tool_choice")
                .as_deref(),
            Some("auto")
        );
        assert_eq!(
            prepared
                .provider_request
                .body_json
                .string_at("/tools/0/name")
                .as_deref(),
            Some("Read")
        );
    }

    #[tokio::test]
    async fn managed_native_resource_scope_survives_token_rotation_and_fences_identity_replacement()
    {
        use lingxi_core::host::provider_accounts::{
            AccountAuthKind, AccountMetadata, CredentialRef,
        };
        let config: ClientConfig = serde_json::from_value(serde_json::json!({"providers":[{
            "provider_id":"open_ai", "profile_name":"account.a", "base_url":"https://api.openai.com/v1", "protocol":"open_ai_responses", "auth":"bearer", "credential":{"type":"host_managed","id":"acct.a"},
            "models":[{"display_model":"gpt-test","request_model":"gpt-test","billing_model":"gpt-test","capabilities":{"streaming":true,"tools":true,"vision":false,"documents":false,"reasoning":false,"structured_output":false}}]
        }]})).unwrap();
        let account = AccountMetadata {
            account_id: "a".into(),
            provider_id: "openai".into(),
            display_name: "A".into(),
            auth_kind: AccountAuthKind::ApiKey,
            execution_binding_id: "openai".into(),
            credential_ref: CredentialRef {
                store_scope: "domain".into(),
                secret_ref: "acct.a".into(),
            },
            enabled: true,
            additional_openai_models: false,
            user_priority: 0,
            config_revision: 1,
            identity_generation: 1,
        };
        let pool = Arc::new(crate::accounts::AccountPool::new(
            vec![account],
            Arc::new(crate::accounts::MemoryAccountPoolStore::default()),
        ));
        let base = ModelRuntime::from_config(config)
            .unwrap()
            .with_account_pool(pool.clone());
        let mut request = LlmRequest::new("gpt-test")
            .with_profile("account.a")
            .with_user_text("test");
        request.input.max_tokens = Some(4096);
        request.execution.computer_request = true;
        request.execution.selected_account = Some(crate::accounts::AccountResourceScope {
            store_scope: "domain".into(),
            account_id: "a".into(),
            identity_generation: 1,
        });
        let mut bindings = Vec::new();
        for token in ["token-before-refresh", "token-after-refresh"] {
            let runtime = base.clone().with_credential_provider(Arc::new(
                crate::StaticCredentialProvider::new(crate::Credential::BearerToken(token.into())),
            ));
            bindings.push(
                runtime
                    .prepare(&request)
                    .await
                    .unwrap()
                    .computer_binding
                    .unwrap(),
            );
        }
        assert_eq!(bindings[0], bindings[1]);
        let mut snapshot = pool.snapshot();
        snapshot.config_revision += 1;
        snapshot.accounts[0].config_revision += 1;
        snapshot.accounts[0].identity_generation += 1;
        pool.refresh(snapshot).unwrap();
        let replaced = base
            .with_account_pool(pool)
            .with_credential_provider(Arc::new(crate::StaticCredentialProvider::new(
                crate::Credential::BearerToken("token-after-refresh".into()),
            )));
        assert!(matches!(
            replaced.prepare(&request).await,
            Err(LlmError::InvalidRequest { .. })
        ));
        request
            .execution
            .selected_account
            .as_mut()
            .unwrap()
            .identity_generation = 2;
        let replacement = replaced
            .prepare(&request)
            .await
            .unwrap()
            .computer_binding
            .unwrap();
        assert_ne!(
            bindings[1].account, replacement.account,
            "same token bytes cannot join different account generations"
        );
    }

    #[tokio::test]
    async fn configuration_cache_is_reused_without_caching_request_credentials() {
        let config: ClientConfig = serde_json::from_value(serde_json::json!({"providers":[{
            "provider_id":"anthropic_first_party", "profile_name":"test", "base_url":"https://api.anthropic.com", "protocol":"anthropic_messages", "auth":"api_key", "credential":{"type":"host_managed","id":"key"},
            "models":[{"display_model":"claude-test","request_model":"claude-test","billing_model":"claude-test","capabilities":{"streaming":true,"tools":false,"vision":false,"documents":false,"reasoning":false,"structured_output":false}}]
        }]})).unwrap();
        let client = ModelRuntime::from_config(config).unwrap();
        for secret in ["account-a", "account-b", "account-a"] {
            let client = client.clone().with_credential_provider(Arc::new(
                crate::StaticCredentialProvider::new(crate::Credential::ApiKey(secret.into())),
            ));
            let mut request = LlmRequest::new("claude-test");
            request.input.max_tokens = Some(4096);
            let prepared = client.prepare(&request).await.unwrap();
            assert_eq!(
                prepared
                    .provider_request
                    .headers
                    .get("x-api-key")
                    .map(String::as_str),
                Some(secret)
            );
        }
        assert_eq!(client.cache.len(), 1);
    }
}

#[cfg(test)]
mod native_per_turn_effort_admission_tests {
    use super::*;
    use lingxi_llm_client::providers::anthropic::request_policy::AnthropicRequestKind;

    const MODEL: &str = "claude-sonnet-5-5";

    #[test]
    fn per_turn_projection_is_foundry_main_or_admitted_first_party_only() {
        assert!(should_project_native_per_turn_effort(
            &ProviderId::FoundryClaude,
            ProtocolFamily::FoundryClaude,
            false,
            AnthropicRequestKind::Main,
            MODEL,
            false,
        ));
        assert!(should_project_native_per_turn_effort(
            &ProviderId::AnthropicFirstParty,
            ProtocolFamily::AnthropicMessages,
            true,
            AnthropicRequestKind::Main,
            MODEL,
            false,
        ));
        assert!(!should_project_native_per_turn_effort(
            &ProviderId::AnthropicFirstParty,
            ProtocolFamily::AnthropicMessages,
            false,
            AnthropicRequestKind::Main,
            MODEL,
            false,
        ));
        assert!(!should_project_native_per_turn_effort(
            &ProviderId::FoundryClaude,
            ProtocolFamily::FoundryClaude,
            false,
            AnthropicRequestKind::SideQuery,
            MODEL,
            false,
        ));
        assert!(!should_project_native_per_turn_effort(
            &ProviderId::FoundryClaude,
            ProtocolFamily::FoundryClaude,
            false,
            AnthropicRequestKind::Main,
            MODEL,
            true,
        ));
        assert!(!should_project_native_per_turn_effort(
            &ProviderId::Custom {
                name: "custom".into()
            },
            ProtocolFamily::AnthropicMessages,
            true,
            AnthropicRequestKind::Main,
            MODEL,
            false,
        ));
    }
}
