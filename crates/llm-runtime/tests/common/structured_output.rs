//! Shared inputs and transport for the two independent structured-output suites.
use async_trait::async_trait;
use llm_runtime::{
    AuthStrategy, Capabilities, CredentialConfig, LlmRequest, ModelProfile, PricingConfig,
    ProtocolFamily, ProviderId, ProviderProfile, Transport,
};
use serde_json::json;
use std::sync::Mutex;

pub(super) struct Environment(Vec<(&'static str, Option<std::ffi::OsString>)>);
impl Environment {
    pub(super) fn own() -> Self {
        let vars = [
            "CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS",
            "CLAUDE_CODE_EXTRA_BODY",
            branding::EFFORT_LEVEL_ENV,
            branding::MODEL_CAPABILITIES_ENV,
            branding::DISABLE_FAST_MODE_ENV,
            branding::DISABLE_STRUCTURED_OUTPUTS_ENV,
            "DISABLE_INTERLEAVED_THINKING",
            "CLAUDE_CODE_FORCE_MID_CONVERSATION_SYSTEM",
            "CLAUDE_CODE_ALWAYS_ENABLE_EFFORT",
        ];
        let result = Self(
            vars.iter()
                .map(|&name| (name, std::env::var_os(name)))
                .collect(),
        );
        for name in vars {
            std::env::remove_var(name);
        }
        result
    }
}
impl Drop for Environment {
    fn drop(&mut self) {
        for (name, value) in self.0.drain(..) {
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
    }
}

pub(super) fn profile(protocol: ProtocolFamily, structured_output: bool) -> ProviderProfile {
    let (name, provider_id, base_url) = match protocol {
        ProtocolFamily::AnthropicMessages => (
            "anthropic",
            ProviderId::AnthropicFirstParty,
            "https://api.anthropic.com",
        ),
        ProtocolFamily::BedrockClaude => (
            "bedrock",
            ProviderId::BedrockClaude,
            "https://bedrock-runtime.us-east-1.amazonaws.com",
        ),
        ProtocolFamily::VertexClaude => (
            "vertex",
            ProviderId::VertexClaude,
            "https://us-central1-aiplatform.googleapis.com/v1/projects/p/locations/us-central1",
        ),
        ProtocolFamily::FoundryClaude => (
            "foundry",
            ProviderId::FoundryClaude,
            "https://fixture.services.ai.azure.com/anthropic",
        ),
        ProtocolFamily::OpenAiChat => ("openai", ProviderId::OpenAI, "https://api.openai.com/v1"),
        ProtocolFamily::OpenAiResponses => {
            ("responses", ProviderId::OpenAI, "https://api.openai.com/v1")
        }
        ProtocolFamily::GeminiGenerateContent => (
            "gemini",
            ProviderId::Gemini,
            "https://generativelanguage.googleapis.com/v1beta",
        ),
        _ => panic!("unexpected test route"),
    };
    ProviderProfile {
        wire_profile: None,
        regions: llm_runtime::Region::all(),
        provider_id,
        profile_name: name.into(),
        base_url: base_url.into(),
        protocol,
        auth: AuthStrategy::None,
        credential: CredentialConfig::None,
        models: vec![ModelProfile {
            display_model: "claude-sonnet-4-6".into(),
            request_model: "claude-sonnet-4-6".into(),
            billing_model: "claude-sonnet-4-6".into(),
            aliases: vec![],
            description: None,
            metadata: Default::default(),
            capabilities: Capabilities {
                streaming: true,
                tools: true,
                structured_output,
                ..Default::default()
            },
        }],
        pricing: PricingConfig::default(),
        signing: None,
        azure: None,
        supports_websockets: false,
        supports_websocket_compression: false,
        websocket_connect_timeout_ms: None,
        vision_delegate: None,
        connection: Default::default(),
    }
}

pub(super) fn schema_request() -> LlmRequest {
    let mut request = policy_request_with_budget("claude-sonnet-4-6", "Return the result");
    request.input.output_format = lingxi_llm_client::protocol::OutputFormat::JsonSchema {
        name: "response".into(),
        schema: lingxi_llm_client::protocol::JsonPayload::from_generated_value(&json!({"type":"object","properties":{"ok":{"type":"boolean"}},"required":["ok"],"additionalProperties":false})).unwrap(),
        strict: true,
    };
    request
}

/// Policy fixtures may select names outside the SDK's default-budget catalog.
/// Keep those cases focused on policy by supplying a budget explicitly; tests
/// of the default-budget contract use `LlmRequest` directly.
pub(super) fn policy_request_with_budget(model: &str, prompt: &str) -> LlmRequest {
    let mut request = LlmRequest::new(model).with_user_text(prompt);
    request.input.max_tokens = Some(4096);
    request
}

#[derive(Default)]
pub(super) struct Capture(pub(super) Mutex<Vec<lingxi_llm_client::HttpRequest>>);
#[async_trait]
impl Transport for Capture {
    async fn send(
        &self,
        request: lingxi_llm_client::HttpRequest,
    ) -> Result<lingxi_llm_client::StreamResponse, lingxi_llm_client::protocol::LlmError> {
        self.0.lock().unwrap().push(request);
        Ok(lingxi_llm_client::StreamResponse {
            status: 400,
            headers: vec![],
            body: Box::pin(futures::stream::once(async {
                Ok(bytes::Bytes::from_static(br#"{"type":"error","error":{"type":"invalid_request_error","message":"fixture rejection"}}"#))
            })),
        })
    }
}
