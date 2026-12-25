//! Cache routing for ChatGPT sign-in.
//!
//! The Codex backend picks the cache of a request from its `session-id` header,
//! as the official client documents next to its own header. A request without the
//! header can miss a prefix that the backend still holds.
use super::request::{request_query_source_category, QuerySourceCategory};
use lingxi_llm_client::protocol::{AuthStrategy, ChatRequest, ProtocolFamily};

/// The session that owns the cache of one ChatGPT request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChatGptSession {
    id: String,
    main_thread: bool,
}

impl ChatGptSession {
    /// Returns `None` for other accounts, for helper queries that do not share
    /// the conversation prefix, and when no stable session UUID exists.
    pub(crate) fn of(
        request: &crate::LlmRequest,
        protocol: ProtocolFamily,
        auth: AuthStrategy,
    ) -> Option<Self> {
        if protocol != ProtocolFamily::OpenAiResponses
            || !matches!(auth, AuthStrategy::ChatGptOAuth | AuthStrategy::ChatGptPlan)
            || request.execution.enable_prompt_caching == Some(false)
            || lingxi_core::host::env::is_env_truthy(
                std::env::var("DISABLE_PROMPT_CACHING").ok().as_deref(),
            )
        {
            return None;
        }
        let compaction = request.execution.query_source.as_deref() == Some("compaction");
        let main_thread = match request_query_source_category(request) {
            Some(QuerySourceCategory::Main) => true,
            Some(QuerySourceCategory::Subagent) => false,
            _ if compaction => true,
            _ => return None,
        };
        // A session UUID survives a restart. Never send arbitrary host strings.
        let id = uuid::Uuid::parse_str(request.execution.request_session_id.as_deref()?)
            .ok()
            .filter(|id| !id.is_nil())?
            .to_string();
        Some(Self { id, main_thread })
    }

    /// No cache lifetime is sent: the backend chooses it for signed-in users.
    pub(crate) fn project_body(&self, input: &mut ChatRequest) {
        input
            .controls
            .responses
            .prompt_cache_key
            .get_or_insert_with(|| self.id.clone());
    }

    pub(crate) fn headers(&self) -> Vec<(String, String)> {
        let mut headers = vec![("session-id".to_owned(), self.id.clone())];
        if self.main_thread {
            headers.push(("thread-id".to_owned(), self.id.clone()));
        }
        headers
    }
}

#[cfg(test)]
mod tests {
    use crate::{Credential, LlmRequest, ModelRuntime, StaticCredentialProvider};
    use serde_json::{json, Value};
    use std::sync::Arc;

    fn runtime(auth: &str, endpoint: &str, credential: Credential) -> ModelRuntime {
        let config = serde_json::from_value(json!({"providers":[{
            "provider_id":"open_ai","profile_name":"signed-in","base_url":endpoint,
            "protocol":"open_ai_responses","auth":auth,
            "credential":{"type":"host_managed","id":"synthetic"},
            "models":[{"display_model":"alias","request_model":"gpt-6.3-astra","billing_model":"gpt-6.3-astra",
                "capabilities":{"streaming":true,"tools":true,"vision":false,"documents":false,"reasoning":true,"structured_output":true}}]
        }]}))
        .unwrap();
        ModelRuntime::from_config(config)
            .unwrap()
            .with_credential_provider(Arc::new(StaticCredentialProvider::new(credential)))
    }

    fn signed_in() -> ModelRuntime {
        runtime(
            "chat_gpt_o_auth",
            "https://chatgpt.com/backend-api/codex",
            Credential::ChatGptOAuth {
                access_token: "synthetic".into(),
                account_id: Some("account".into()),
                fedramp: false,
            },
        )
    }

    fn request(source: &str, session: Option<&str>) -> LlmRequest {
        let mut request = LlmRequest::new("alias")
            .with_profile("signed-in")
            .with_user_text("hello");
        request.stream = true;
        request.execution.query_source = Some(source.into());
        request.execution.request_session_id = session.map(str::to_owned);
        request
    }

    async fn sent(
        runtime: &ModelRuntime,
        request: &LlmRequest,
    ) -> (Value, Option<String>, Option<String>) {
        let prepared = runtime.prepare(request).await.unwrap().provider_request;
        let header = |name: &str| {
            prepared
                .headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.clone())
        };
        (
            serde_json::from_slice(&prepared.wire_body_bytes().unwrap()).unwrap(),
            header("session-id"),
            header("thread-id"),
        )
    }

    #[tokio::test]
    async fn signed_in_conversation_keeps_one_session_across_restart_and_compaction() {
        let id = uuid::Uuid::new_v4().to_string();
        for source in ["repl_main_thread", "sdk", "compaction"] {
            // A new runtime stands for a restarted app.
            let (body, session, thread) = sent(&signed_in(), &request(source, Some(&id))).await;
            assert_eq!(body["prompt_cache_key"], id, "{source}");
            assert!(body.get("prompt_cache_options").is_none(), "{source}");
            assert_eq!(session.as_deref(), Some(id.as_str()), "{source}");
            assert_eq!(thread.as_deref(), Some(id.as_str()), "{source}");
        }
    }

    #[tokio::test]
    async fn subagent_shares_the_session_but_does_not_claim_its_thread() {
        let id = uuid::Uuid::new_v4().to_string();
        let (body, session, thread) =
            sent(&signed_in(), &request("agent:general", Some(&id))).await;
        assert_eq!(body["prompt_cache_key"], id);
        assert_eq!(session, Some(id));
        assert_eq!(thread, None);
    }

    #[tokio::test]
    async fn no_session_is_sent_without_a_stable_owner_or_for_helpers() {
        let id = uuid::Uuid::new_v4().to_string();
        let mut disabled = request("repl_main_thread", Some(&id));
        disabled.execution.enable_prompt_caching = Some(false);
        for request in [
            request("repl_main_thread", None),
            request("repl_main_thread", Some("host string")),
            request("generate_session_title", Some(&id)),
            disabled,
        ] {
            let (body, session, thread) = sent(&signed_in(), &request).await;
            assert!(body.get("prompt_cache_key").is_none());
            assert_eq!((session, thread), (None, None));
        }
    }

    #[tokio::test]
    async fn api_key_account_gets_no_session_header() {
        let id = uuid::Uuid::new_v4().to_string();
        let runtime = runtime(
            "api_key",
            "https://api.openai.com/v1",
            Credential::ApiKey("synthetic".into()),
        );
        let (body, session, thread) = sent(&runtime, &request("repl_main_thread", Some(&id))).await;
        assert_eq!(body["prompt_cache_options"]["ttl"], "30m");
        assert_eq!((session, thread), (None, None));
    }
}
