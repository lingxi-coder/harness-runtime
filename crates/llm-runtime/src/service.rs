//! Provider-neutral API service: drive the LLM client with full
//! retry/rate-limit/betas.
//!
//! `ApiService` owns the inherent drive loop relocated from the orchestrator's
//! `ProviderApiAdapter` (`orchestrator/src/provider_adapter.rs`). It speaks
//! `lingxi_core::types::ConversationMessage` + llm-runtime types and references only
//! `crate::*` + `protocol`/`traits`/`telemetry` — never any orchestrator-internal
//! path. The orchestrator's consumer-trait impls delegate to it 1:1.

use crate::agent_prompt_cache_ttl_override;
use crate::convert::{
    ensure_tool_result_pairing_with_sources,
    normalize_messages_for_api_with_tool_search_and_sources, to_llm_messages,
    ConversationMessagesWithSources,
};
use crate::dispatch_header::{
    DispatchAttempt, DispatchFailure, DispatchFallback, DispatchHeaderState, DISPATCH_ID_HEADER,
};
use crate::model::betas::{
    apply_beta_header_with_auth_and_custom, bedrock_extra_body_betas, BetaContext, Endpoint,
    Provider, FAST_MODE,
};
use crate::model::rate_limit::{
    formatted_reset_times_from_decoded, rate_limit_error_message, RateLimitInfo, RawUtilization,
    SubscriptionContext,
};
use crate::model::retry::{
    resolve_retry_control_with_settings, DriveStep, ResolveRetryEnv, RetryControl, RetryState,
};
use crate::model::retry_scope::ModelCallRetryScope;
use crate::model::telemetry;
use crate::model::user_agent::{user_agent, UserAgentEnv};
use crate::{
    CostEstimator, HistoryEvent, HistoryResponse, LlmError, LlmRequest, MediaRoute, ModelRuntime,
    PromptCacheQuerySource, Transport,
};

const NATIVE_ANTHROPIC_FIRST_PARTY_BASE_URL: &str = "https://api.anthropic.com";

// Keep provider state machines out of the generic trace/retry scope futures.
// Construct through a factory so their large temporaries stay off the caller's
// poll stack as well as the final boxed future.
#[inline(never)]
fn boxed_model_future<'a, T, F>(create: impl FnOnce() -> F) -> crate::BoxFuture<'a, T>
where
    F: std::future::Future<Output = T> + Send + 'a,
{
    Box::pin(create())
}

#[path = "service_native_media.rs"]
mod native_media;
use native_media::{strip_native_media_with_sources, NativeMediaLimits};

fn native_custom_beta_provider_route(
    provider_id: &crate::ProviderId,
    protocol: crate::ProtocolFamily,
) -> Option<crate::model::thinking_binding_controls::ProviderRoute> {
    use crate::model::thinking_binding_controls::ProviderRoute;

    match (provider_id, protocol) {
        (crate::ProviderId::AnthropicFirstParty, crate::ProtocolFamily::AnthropicMessages) => {
            Some(ProviderRoute::FirstParty)
        }
        (crate::ProviderId::BedrockClaude, crate::ProtocolFamily::BedrockClaude) => {
            Some(ProviderRoute::Bedrock)
        }
        (crate::ProviderId::VertexClaude, crate::ProtocolFamily::VertexClaude) => {
            Some(ProviderRoute::Vertex)
        }
        (crate::ProviderId::FoundryClaude, crate::ProtocolFamily::FoundryClaude) => {
            Some(ProviderRoute::Foundry)
        }
        _ => None,
    }
}

#[derive(Debug, Clone, Copy)]
struct NativeHqQeeGate {
    original_status: u16,
    u6: Option<bool>,
    planned_tbc_header: bool,
    actual_tbc_header: bool,
    requested_tbc: Option<bool>,
    g_b: Option<bool>,
    j_k: Option<bool>,
}

impl NativeHqQeeGate {
    fn should_retry(self) -> bool {
        self.original_status == 400
            && self.u6 == Some(false)
            && self.planned_tbc_header
            && self.actual_tbc_header
            && self.requested_tbc == Some(true)
            && self.g_b == Some(false)
            && self.j_k == Some(false)
    }
}

fn native_hq_n_b_claim_from_facts(
    speed_model_matches_request: Option<bool>,
    refusal_fallback_target: Option<bool>,
    previously_fast_rejected: Option<bool>,
) -> Option<bool> {
    match speed_model_matches_request {
        Some(false) => Some(false),
        Some(true) => match (refusal_fallback_target, previously_fast_rejected) {
            (Some(true), _) | (_, Some(true)) => Some(true),
            (Some(false), Some(false)) => Some(false),
            _ => None,
        },
        None => None,
    }
}

fn native_hq_j_k_claim_from_facts(k_ye: Option<bool>, n_b: Option<bool>) -> Option<bool> {
    match (k_ye, n_b) {
        (Some(true), _) | (_, Some(true)) => Some(true),
        (Some(false), Some(false)) => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod native_hq_qee_gate_tests {
    use super::NativeHqQeeGate;

    fn base() -> NativeHqQeeGate {
        NativeHqQeeGate {
            original_status: 400,
            u6: Some(false),
            planned_tbc_header: true,
            actual_tbc_header: true,
            requested_tbc: Some(true),
            g_b: Some(false),
            j_k: Some(false),
        }
    }

    #[test]
    fn broad_qee_requires_every_source_guard_to_be_proven_negative() {
        assert!(base().should_retry());
        assert!(!NativeHqQeeGate {
            g_b: None,
            ..base()
        }
        .should_retry());
        assert!(!NativeHqQeeGate {
            j_k: None,
            ..base()
        }
        .should_retry());
        assert!(!NativeHqQeeGate {
            g_b: Some(true),
            ..base()
        }
        .should_retry());
        assert!(!NativeHqQeeGate {
            j_k: Some(true),
            ..base()
        }
        .should_retry());
    }

    #[test]
    fn broad_qee_is_original_400_only_and_outside_u6_only() {
        assert!(!NativeHqQeeGate {
            original_status: 422,
            ..base()
        }
        .should_retry());
        assert!(!NativeHqQeeGate {
            u6: Some(true),
            ..base()
        }
        .should_retry());
        assert!(!NativeHqQeeGate { u6: None, ..base() }.should_retry());
    }

    #[test]
    fn broad_qee_requires_both_planned_and_final_header_membership() {
        assert!(!NativeHqQeeGate {
            planned_tbc_header: false,
            ..base()
        }
        .should_retry());
        assert!(!NativeHqQeeGate {
            actual_tbc_header: false,
            ..base()
        }
        .should_retry());
        assert!(!NativeHqQeeGate {
            requested_tbc: None,
            ..base()
        }
        .should_retry());
    }

    #[test]
    fn native_nb_needs_speed_model_match_and_either_local_fallback_fact() {
        assert_eq!(
            super::native_hq_n_b_claim_from_facts(Some(false), Some(true), Some(true)),
            Some(false)
        );
        assert_eq!(
            super::native_hq_n_b_claim_from_facts(Some(true), Some(true), Some(false)),
            Some(true)
        );
        assert_eq!(
            super::native_hq_n_b_claim_from_facts(Some(true), Some(false), Some(true)),
            Some(true)
        );
        assert_eq!(
            super::native_hq_n_b_claim_from_facts(Some(true), Some(false), Some(false)),
            Some(false)
        );
        assert_eq!(
            super::native_hq_n_b_claim_from_facts(Some(true), None, Some(false)),
            None
        );
        assert_eq!(
            super::native_hq_n_b_claim_from_facts(None, Some(false), Some(false)),
            None
        );
    }

    #[test]
    fn native_jk_positive_n_b_does_not_require_hrn15_evidence() {
        assert_eq!(
            super::native_hq_j_k_claim_from_facts(None, Some(true)),
            Some(true)
        );
        assert_eq!(
            super::native_hq_j_k_claim_from_facts(Some(true), None),
            Some(true)
        );
        assert_eq!(
            super::native_hq_j_k_claim_from_facts(Some(false), Some(false)),
            Some(false)
        );
        assert_eq!(
            super::native_hq_j_k_claim_from_facts(None, Some(false)),
            None
        );
    }
}

/// Native `tf()` accepts a missing or empty ANTHROPIC_BASE_URL, or a
/// configured URL whose WHATWG-normalized host is exactly api.anthropic.com.
/// Non-default ports remain part of URL.host and therefore do not match.
fn native_tbc_first_party_tf(configured_base_url: Option<&std::ffi::OsStr>) -> bool {
    let Some(configured_base_url) = configured_base_url else {
        return true;
    };
    let value = configured_base_url.to_string_lossy();
    if value.is_empty() {
        return true;
    }
    url::Url::parse(&value)
        .ok()
        .is_some_and(|url| url.host_str() == Some(FIRST_PARTY_API_HOST) && url.port().is_none())
}

/// Prefer the resolved profile URL because it is the endpoint this request will
/// actually use. The canonical API host is the Native default, so leave it
/// unconfigured when the process env is absent; that preserves the separate
/// unknown `KXt()` branch. The process value is only a fallback when no route
/// profile was available to the service.
fn native_tbc_effective_base_url(
    selected_profile_base_url: Option<&str>,
    process_base_url: Option<&std::ffi::OsStr>,
) -> Option<String> {
    if let Some(base_url) = selected_profile_base_url {
        if native_tbc_first_party_tf(Some(std::ffi::OsStr::new(base_url))) {
            // An explicit canonical env value is equivalent to the selected
            // canonical route and takes Native KXt's defined-URL branch. An
            // env value for another host cannot override the URL this request
            // actually selected.
            if process_base_url.is_some_and(|value| !value.is_empty())
                && process_base_url.is_some_and(|value| native_tbc_first_party_tf(Some(value)))
            {
                return process_base_url.map(|value| value.to_string_lossy().into_owned());
            }
            return None;
        }
        return Some(base_url.to_owned());
    }
    process_base_url.map(|value| value.to_string_lossy().into_owned())
}

/// Native `M.str()` trims the process environment string and returns undefined
/// for an empty result. KXt's early path checks this parsed value, not whether
/// the raw environment variable exists.
fn native_tbc_first_party_base_url_is_defined(
    configured_base_url: Option<&std::ffi::OsStr>,
) -> bool {
    configured_base_url.is_some_and(|value| {
        !value
            .to_string_lossy()
            .trim_matches(native_js_trim_whitespace)
            .is_empty()
    })
}

/// Native `KXt()` returns true immediately when its parsed ANTHROPIC_BASE_URL
/// is defined and `tf()` passed. With no parsed ANTHROPIC_BASE_URL, its
/// remaining `bd()/h3()` and selected-profile checks are not available here,
/// so keep the result unknown instead of treating the canonical default
/// endpoint as account evidence.
fn native_tbc_first_party_kxt(parsed_base_url_defined: bool, tf: bool) -> Option<bool> {
    if !tf {
        Some(false)
    } else if parsed_base_url_defined {
        Some(true)
    } else {
        None
    }
}

/// Native `sl()` is `Pe()==firstParty && (abe() || tf())`. The process env
/// overrides the captured managed setting only when its triBool parser returns
/// a value; empty and invalid values parse as undefined and use the fallback.
fn native_tbc_first_party_assume(
    process_assume: Option<&std::ffi::OsStr>,
    captured_managed_assume: Option<bool>,
) -> Option<bool> {
    process_assume
        .and_then(native_tbc_first_party_assume_tri_bool)
        .or(captured_managed_assume)
}

fn native_tbc_first_party_assume_tri_bool(value: &std::ffi::OsStr) -> Option<bool> {
    let normalized = value
        .to_string_lossy()
        .trim_matches(native_js_trim_whitespace)
        .to_ascii_lowercase();
    match normalized.as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn native_js_trim_whitespace(value: char) -> bool {
    matches!(
        value,
        '\u{0009}'
            | '\u{000A}'
            | '\u{000B}'
            | '\u{000C}'
            | '\u{000D}'
            | '\u{0020}'
            | '\u{00A0}'
            | '\u{1680}'
            | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

fn native_tbc_first_party_sl(tf: bool, assume: Option<bool>) -> Option<bool> {
    match (tf, assume) {
        (true, _) | (_, Some(true)) => Some(true),
        (false, Some(false)) => Some(false),
        (false, None) => None,
    }
}

fn apply_native_first_party_base_url_assumption(
    facts: &mut crate::model::classifier_model_policy::ClassifierModelRouteFacts,
    assume_first_party_base_url: bool,
) {
    if facts.provider.as_deref() == Some("firstParty") {
        facts.native_base_url |= assume_first_party_base_url;
    }
}

#[cfg(test)]
mod native_first_party_base_url_assumption_tests {
    use super::*;
    use crate::model::classifier_model_policy::ClassifierModelRouteFacts;

    #[test]
    fn explicit_host_assumption_is_limited_to_native_first_party_route() {
        let mut first_party = ClassifierModelRouteFacts {
            provider: Some("firstParty".into()),
            ..Default::default()
        };
        apply_native_first_party_base_url_assumption(&mut first_party, true);
        assert!(first_party.native_base_url);

        let mut bedrock = ClassifierModelRouteFacts {
            provider: Some("bedrock".into()),
            ..Default::default()
        };
        apply_native_first_party_base_url_assumption(&mut bedrock, true);
        assert!(!bedrock.native_base_url);

        let mut already_native = ClassifierModelRouteFacts {
            provider: Some("firstParty".into()),
            native_base_url: true,
            ..Default::default()
        };
        apply_native_first_party_base_url_assumption(&mut already_native, false);
        assert!(already_native.native_base_url);
    }

    #[test]
    fn tbc_tf_uses_native_url_host_and_default_port_normalization() {
        use std::ffi::OsStr;

        assert!(native_tbc_first_party_tf(None));
        assert!(native_tbc_first_party_tf(Some(OsStr::new(""))));
        assert!(native_tbc_first_party_tf(Some(OsStr::new(
            "https://api.anthropic.com"
        ))));
        assert!(native_tbc_first_party_tf(Some(OsStr::new(
            "https://api.anthropic.com:443"
        ))));
        assert!(!native_tbc_first_party_tf(Some(OsStr::new(
            "https://api.anthropic.com:8443"
        ))));
        assert!(!native_tbc_first_party_tf(Some(OsStr::new(
            "https://proxy.example.test"
        ))));
        assert!(!native_tbc_first_party_tf(Some(OsStr::new("   "))));
        assert!(!native_tbc_first_party_tf(Some(OsStr::new("not a URL"))));
    }

    #[test]
    fn tbc_first_party_sl_and_kxt_keep_their_native_separate_gates() {
        use std::ffi::OsStr;

        // An absent env URL makes tf/sl true, but does not resolve KXt's
        // profile/account branch while H has no h3/bd snapshot.
        let default_tf = native_tbc_first_party_tf(None);
        assert_eq!(native_tbc_first_party_sl(default_tf, None), Some(true));
        assert_eq!(native_tbc_first_party_kxt(false, default_tf), None);

        let empty_url = Some(OsStr::new(""));
        let empty_tf = native_tbc_first_party_tf(empty_url);
        assert_eq!(native_tbc_first_party_sl(empty_tf, None), Some(true));
        assert!(!native_tbc_first_party_base_url_is_defined(empty_url));
        assert_eq!(native_tbc_first_party_kxt(false, empty_tf), None);

        let whitespace_url = Some(OsStr::new("   "));
        let whitespace_tf = native_tbc_first_party_tf(whitespace_url);
        assert!(!whitespace_tf);
        assert!(!native_tbc_first_party_base_url_is_defined(whitespace_url));
        assert_eq!(
            native_tbc_first_party_kxt(false, whitespace_tf),
            Some(false)
        );

        // A canonical configured URL takes KXt's source-local true branch.
        let canonical_url = Some(OsStr::new("https://api.anthropic.com"));
        let canonical_tf = native_tbc_first_party_tf(canonical_url);
        assert_eq!(native_tbc_first_party_sl(canonical_tf, None), Some(true));
        assert!(native_tbc_first_party_base_url_is_defined(canonical_url));
        assert_eq!(native_tbc_first_party_kxt(true, canonical_tf), Some(true));

        // An assumption can keep sl true while an invalid/custom tf makes
        // KXt false. The two facts must not be collapsed into one boolean.
        let custom_tf = native_tbc_first_party_tf(Some(OsStr::new("https://proxy.example.test")));
        assert_eq!(native_tbc_first_party_sl(custom_tf, Some(true)), Some(true));
        assert_eq!(native_tbc_first_party_kxt(true, custom_tf), Some(false));
        assert_eq!(
            native_tbc_first_party_sl(custom_tf, Some(false)),
            Some(false)
        );
        assert_eq!(native_tbc_first_party_sl(custom_tf, None), None);
    }

    #[test]
    fn tbc_first_party_assumption_matches_native_tri_bool_and_nullish_fallback() {
        use std::ffi::OsStr;

        for value in ["1", "true", "TRUE", "yes", "On", "\u{FEFF} true \u{2000}"] {
            assert_eq!(
                native_tbc_first_party_assume_tri_bool(OsStr::new(value)),
                Some(true),
                "expected {value:?} to parse as true"
            );
        }
        for value in ["0", "false", "FALSE", "no", "Off", "\u{2000} no \u{FEFF}"] {
            assert_eq!(
                native_tbc_first_party_assume_tri_bool(OsStr::new(value)),
                Some(false),
                "expected {value:?} to parse as false"
            );
        }

        for value in ["", "   ", "maybe", "00", "enabled"] {
            assert_eq!(
                native_tbc_first_party_assume(Some(OsStr::new(value)), Some(true)),
                Some(true),
                "undefined parse should use captured fallback for {value:?}"
            );
            assert_eq!(
                native_tbc_first_party_assume(Some(OsStr::new(value)), Some(false)),
                Some(false),
                "undefined parse should use captured fallback for {value:?}"
            );
        }
        assert_eq!(native_tbc_first_party_assume(None, Some(true)), Some(true));
        assert_eq!(
            native_tbc_first_party_assume(None, Some(false)),
            Some(false)
        );
        assert_eq!(native_tbc_first_party_assume(None, None), None);

        // Parsed env values take precedence over the captured managed setting.
        assert_eq!(
            native_tbc_first_party_assume(Some(OsStr::new("0")), Some(true)),
            Some(false)
        );
        assert_eq!(
            native_tbc_first_party_assume(Some(OsStr::new("yes")), Some(false)),
            Some(true)
        );
    }
}

fn native_js_env_truthy(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|value| !value.is_empty())
}

fn native_bare_flag_before_separator(
    arguments: impl IntoIterator<Item = std::ffi::OsString>,
) -> bool {
    for argument in arguments {
        if argument == std::ffi::OsStr::new("--") {
            break;
        }
        if argument == std::ffi::OsStr::new("--bare") {
            return true;
        }
    }
    false
}

fn native_prompt_cache_bare_mode_for_inputs(
    simple_mode: Option<&std::ffi::OsStr>,
    arguments: impl IntoIterator<Item = std::ffi::OsString>,
) -> bool {
    native_js_env_truthy(simple_mode) || native_bare_flag_before_separator(arguments)
}

fn native_prompt_cache_bare_mode() -> bool {
    native_prompt_cache_bare_mode_for_inputs(
        std::env::var_os(branding::SIMPLE_ENV).as_deref(),
        std::env::args_os(),
    )
}

fn native_mctc_disabled_for_inputs(
    simple_mode: Option<&std::ffi::OsStr>,
    disable_attachments: Option<&std::ffi::OsStr>,
    arguments: impl IntoIterator<Item = std::ffi::OsString>,
) -> bool {
    native_js_env_truthy(disable_attachments)
        || native_prompt_cache_bare_mode_for_inputs(simple_mode, arguments)
}

fn native_mctc_disabled_by_process_mode() -> bool {
    native_mctc_disabled_for_inputs(
        std::env::var_os(branding::SIMPLE_ENV).as_deref(),
        std::env::var_os(branding::DISABLE_ATTACHMENTS_ENV).as_deref(),
        std::env::args_os(),
    )
}

#[cfg(test)]
mod native_simple_and_route_beta_gate_tests {
    use super::*;
    use std::ffi::{OsStr, OsString};

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn native_simple_mode_and_bare_flag_match_source_truthiness_and_separator() {
        assert!(native_mctc_disabled_for_inputs(
            Some(OsStr::new("false")),
            None,
            args(&["lingxi"]),
        ));
        assert!(native_mctc_disabled_for_inputs(
            Some(OsStr::new("0")),
            None,
            args(&["lingxi"]),
        ));
        assert!(native_mctc_disabled_for_inputs(
            None,
            Some(OsStr::new("false")),
            args(&["lingxi"]),
        ));
        assert!(native_prompt_cache_bare_mode_for_inputs(
            None,
            args(&["lingxi", "--bare", "--", "--not-an-option"]),
        ));
        assert!(!native_prompt_cache_bare_mode_for_inputs(
            Some(OsStr::new("")),
            args(&["lingxi", "--", "--bare"]),
        ));
    }

    #[test]
    fn native_tbc_uses_the_selected_profile_endpoint_without_cross_request_state() {
        let profile_a = native_tbc_effective_base_url(
            Some("http://127.0.0.1:31001"),
            Some(OsStr::new("https://env-proxy.example.test")),
        )
        .expect("selected request route has a URL");
        let profile_b = native_tbc_effective_base_url(Some("http://127.0.0.1:31002"), None)
            .expect("selected request route has a URL");
        assert_eq!(profile_a, "http://127.0.0.1:31001");
        assert_eq!(profile_b, "http://127.0.0.1:31002");
        assert!(!native_tbc_first_party_tf(Some(OsStr::new(&profile_a))));
        assert!(!native_tbc_first_party_tf(Some(OsStr::new(&profile_b))));

        // The canonical resolved default keeps the no-env `KXt()` result
        // unknown instead of treating every SDK profile as explicit env input.
        let default_route = native_tbc_effective_base_url(Some("https://api.anthropic.com"), None);
        assert_eq!(default_route, None);
        assert_eq!(
            native_tbc_first_party_kxt(false, native_tbc_first_party_tf(None)),
            None
        );
        let explicit_canonical = native_tbc_effective_base_url(
            Some("https://api.anthropic.com"),
            Some(OsStr::new("https://api.anthropic.com")),
        )
        .expect("explicit canonical env is a defined Native URL");
        assert!(native_tbc_first_party_tf(Some(OsStr::new(
            &explicit_canonical
        ))));
        assert!(native_tbc_first_party_base_url_is_defined(Some(
            OsStr::new(&explicit_canonical)
        )));

        // If no route profile exists, preserve Native's empty and whitespace
        // environment distinctions: empty is the default; whitespace is set
        // but fails URL validation and is not a parsed URL for KXt.
        let empty = native_tbc_effective_base_url(None, Some(OsStr::new(""))).unwrap();
        assert!(native_tbc_first_party_tf(Some(OsStr::new(&empty))));
        assert!(!native_tbc_first_party_base_url_is_defined(Some(
            OsStr::new(&empty)
        )));
        let whitespace = native_tbc_effective_base_url(None, Some(OsStr::new("   "))).unwrap();
        assert!(!native_tbc_first_party_tf(Some(OsStr::new(&whitespace))));
        assert!(!native_tbc_first_party_base_url_is_defined(Some(
            OsStr::new(&whitespace)
        )));
    }
}

fn native_anthropic_unix_socket_enabled() -> bool {
    std::env::var_os("ANTHROPIC_UNIX_SOCKET").is_some_and(|value| !value.is_empty())
}

fn custom_system_prompt(
    text: Option<&str>,
) -> Option<lingxi_llm_client::providers::anthropic::system_prompt::SystemPromptInput> {
    text.map(|text| {
        native_custom_system_prompt(
            lingxi_llm_client::providers::anthropic::system_prompt::PromptText::from_string(text),
        )
    })
}

fn apply_anthropic_tool_result_reminder_suffixes(
    family: lingxi_llm_client::protocol::ProtocolFamily,
    messages: &mut Vec<ConversationMessage>,
    suffixes: &[crate::convert::AnthropicToolResultReminderSuffix],
) {
    if family != lingxi_llm_client::protocol::ProtocolFamily::AnthropicMessages {
        return;
    }
    for suffix in suffixes {
        crate::convert::append_anthropic_tool_result_reminder(messages, suffix);
    }
}

/// Convert a Host `customSystemPrompt` string at its Native input boundary.
/// Native `MDo` applies `hwe` only to this string field; `overrideSystemPrompt`
/// and already-typed source vectors must not pass through this splitter.
pub fn native_custom_system_prompt(
    text: lingxi_llm_client::providers::anthropic::system_prompt::PromptText,
) -> lingxi_llm_client::providers::anthropic::system_prompt::SystemPromptInput {
    use lingxi_llm_client::providers::anthropic::system_prompt::{
        PromptText, SystemPromptInput, DYNAMIC_BOUNDARY,
    };

    let units = text.utf16_code_units();
    let lines = units
        .split(|unit| *unit == b'\n' as u16)
        .collect::<Vec<_>>();
    let marker_units = DYNAMIC_BOUNDARY.encode_utf16().collect::<Vec<_>>();
    let Some(boundary) = lines
        .iter()
        .position(|line| js_trim_whitespace(line) == marker_units.as_slice())
    else {
        return SystemPromptInput::native_custom_prompt(text.clone(), vec![text]);
    };

    let mut elements = Vec::with_capacity(3);
    let mut before = join_js_split_lines(&lines[..boundary]);
    before.push(b'\n' as u16);
    if !js_trim_whitespace(&before).is_empty() {
        elements.push(PromptText::from_utf16(before));
    }
    elements.push(PromptText::from_string(DYNAMIC_BOUNDARY));

    let mut after = vec![b'\n' as u16];
    after.extend(join_js_split_lines(&lines[boundary + 1..]));
    if !js_trim_whitespace(&after).is_empty() {
        elements.push(PromptText::from_utf16(after));
    }

    SystemPromptInput::native_custom_prompt(text, elements)
}

fn native_custom_system_prompt_source(
    source: &lingxi_core::types::utf16_json::Utf16JsonProjection,
) -> Result<lingxi_llm_client::providers::anthropic::system_prompt::SystemPromptInput, LlmError> {
    let units = source
        .string_units("")
        .ok_or_else(|| LlmError::InvalidRequest {
            message: "side-query system prompt must be a root JSON string".into(),
        })?;
    Ok(native_custom_system_prompt(
        lingxi_llm_client::providers::anthropic::system_prompt::PromptText::from_utf16(units),
    ))
}

fn side_query_system_prompt(
    source: Option<&lingxi_core::types::utf16_json::Utf16JsonProjection>,
    captured: Option<&lingxi_llm_client::providers::anthropic::system_prompt::SystemPromptInput>,
) -> Result<
    Option<lingxi_llm_client::providers::anthropic::system_prompt::SystemPromptInput>,
    LlmError,
> {
    match captured {
        Some(input) => Ok(Some(input.clone())),
        None => source.map(native_custom_system_prompt_source).transpose(),
    }
}

fn join_js_split_lines(lines: &[&[u16]]) -> Vec<u16> {
    let capacity = lines.iter().map(|line| line.len()).sum::<usize>() + lines.len();
    let mut joined = Vec::with_capacity(capacity);
    for (index, line) in lines.iter().enumerate() {
        if index > 0 {
            joined.push(b'\n' as u16);
        }
        joined.extend_from_slice(line);
    }
    joined
}

fn js_trim_whitespace(mut units: &[u16]) -> &[u16] {
    while units.first().is_some_and(|unit| is_js_whitespace(*unit)) {
        units = &units[1..];
    }
    while units.last().is_some_and(|unit| is_js_whitespace(*unit)) {
        units = &units[..units.len() - 1];
    }
    units
}

fn is_js_whitespace(unit: u16) -> bool {
    matches!(
        unit,
        0x0009
            | 0x000a
            | 0x000b
            | 0x000c
            | 0x000d
            | 0x0020
            | 0x00a0
            | 0x1680
            | 0x2028
            | 0x2029
            | 0x202f
            | 0x205f
            | 0x3000
            | 0xfeff
    ) || (0x2000..=0x200a).contains(&unit)
}

use futures::stream::BoxStream;
use lingxi_core::types::{is_nested_media_value, ContentBlock, ConversationMessage};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

#[derive(Debug, Default)]
struct NativeThinkingResumptionRefusalLatch(std::sync::atomic::AtomicBool);

impl NativeThinkingResumptionRefusalLatch {
    fn observe(&self, error: &LlmError) {
        if error
            .native_anthropic_error_facts()
            .is_some_and(|facts| facts.thinking_resumption_beta_refused)
        {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    fn is_refused(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[cfg(test)]
mod native_thinking_resumption_refusal_latch_tests {
    use super::NativeThinkingResumptionRefusalLatch;
    use crate::LlmError;
    use lingxi_llm_client::protocol::{
        NativeAnthropicErrorFacts, ProtocolFamily, ProviderErrorText, ProviderId,
    };

    fn error(exact_beta_refusal: bool, broad_refusal: bool) -> LlmError {
        LlmError::ProviderErrorText {
            source: Box::new(LlmError::InvalidRequest {
                message: "fixture provider error".into(),
            }),
            text: ProviderErrorText::new(
                "fixture provider error".into(),
                "fixture provider error".encode_utf16().collect(),
            )
            .expect("fixture text is valid UTF-16"),
            native_anthropic_facts: Some(NativeAnthropicErrorFacts {
                provider_id: ProviderId::from("anthropic"),
                protocol: ProtocolFamily::AnthropicMessages,
                request_authority: Some("api.anthropic.com".into()),
                thinking_resumption_refused: broad_refusal,
                thinking_resumption_beta_requested: Some(true),
                thinking_resumption_beta_refused: exact_beta_refusal,
                native_thinking_type_rejection: None,
                native_thinking_binding_controls_beta_requested: None,
                native_thinking_binding_controls_error_evidence: None,
                native_hq_model_source: None,
                native_hq_model_provider_family: None,
                native_hq_known_error_evidence: None,
                native_hq_hrn15_evidence: None,
                response: None,
            }),
        }
    }

    #[test]
    fn only_exact_beta_refusal_sets_a_sticky_service_latch() {
        let latch = NativeThinkingResumptionRefusalLatch::default();
        assert!(!latch.is_refused());

        latch.observe(&error(false, true));
        assert!(!latch.is_refused(), "the broad refusal fact is not enough");

        latch.observe(&error(true, false));
        assert!(latch.is_refused());

        latch.observe(&error(false, false));
        assert!(
            latch.is_refused(),
            "the service-lifetime latch never clears"
        );
    }
}

tokio::task_local! {
    static ACCOUNT_CALL_CLIENT: (usize,Arc<ModelRuntime>);
    static MOD_REQUEST_EFFORT: serde_json::Value;
}

/// Apply a Mod's effort override to requests assembled by this task only.
/// The ordinary session request and concurrent side-query tasks keep their
/// own effort setting.
pub async fn with_mod_request_effort<T>(
    effort: &str,
    future: impl std::future::Future<Output = T>,
) -> T {
    MOD_REQUEST_EFFORT
        .scope(serde_json::Value::String(effort.to_owned()), future)
        .await
}

/// Mirror claude-code `getPromptCachingEnabled` (services/api/claude.ts:333).
///
/// Collapse a [`ReasoningConfig`] to a numeric budget for telemetry labels.
/// `Adaptive` → 0, `Enabled{b}` → b.
fn reasoning_budget(thinking: Option<&lingxi_llm_client::protocol::ThinkingConfig>) -> u32 {
    match thinking.and_then(|thinking| thinking.budget) {
        Some(lingxi_llm_client::protocol::ThinkingBudget::Tokens(tokens)) => tokens,
        _ => 0,
    }
}

/// Remove provider-authenticated assistant blocks before retrying on a different
/// model. Their signatures are scoped to the model that produced them and must
/// never be replayed to a fallback provider/model.
fn strip_signature_blocks(messages: &mut [lingxi_llm_client::protocol::ConversationMessage]) {
    for message in messages
        .iter_mut()
        .filter(|message| message.role == lingxi_llm_client::protocol::MessageRole::Assistant)
    {
        message.content.retain(|block| {
            !matches!(
                block,
                lingxi_llm_client::protocol::ContentBlock::Thinking { .. }
                    | lingxi_llm_client::protocol::ContentBlock::RedactedThinking { .. }
            ) && !matches!(block, lingxi_llm_client::protocol::ContentBlock::ProviderContent { value, .. }
                if value.string_at("/type").as_deref() == Some("connector_text"))
        });
    }
}

/// Claude Code gates cross-model signature stripping on its internal account
/// class `T2o()`. In the shipped 2.1.218 binary that predicate is a compile-time
/// constant `"external"` (there is NO `process.env.USER_TYPE` read in the CLI
/// bundle for this) — so the strip never runs in the released build. Modeled
/// here as the same inert constant rather than reading `USER_TYPE`, which the
/// oracle does not do for this path. The pure [`strip_signature_blocks`]
/// transform stays separately tested and ready for when the internal account
/// class is actually plumbed.
/// Re-point `req` at the next CONNECTION of the same provider group.
///
/// Returns the connection's profile name when the request was moved and the
/// caller should retry it, `None` when this error does not trigger failover or
/// the group is exhausted.
///
/// This is NOT model fallback. The model is identical — only the endpoint and
/// credential change — so thinking signatures stay valid, nothing is stripped,
/// and no `tengu_model_fallback_triggered` is emitted: from the caller's point
/// of view the same model simply answered.
///
/// Keep the logical call's ordinary retry count across endpoint changes.
/// Only the consecutive-overload counter is specific to this connection.
fn advance_connection(
    req: &mut crate::LlmRequest,
    state: &mut RetryState,
    chain: &[crate::ConnectionHop],
    index: &mut usize,
    triggers: crate::FailoverTriggers,
    error: &LlmError,
) -> Option<String> {
    if !triggers.matches(error) {
        return None;
    }
    let hop = chain.get(*index)?;
    *index += 1;
    req.profile = Some(hop.profile_name.clone());
    req.input.model.clone_from(&hop.request_model);
    state.consecutive_overloaded = 0;
    Some(hop.profile_name.clone())
}

fn strip_signature_blocks_for_fallback(
    messages: &mut [lingxi_llm_client::protocol::ConversationMessage],
) {
    if is_internal_account_class() {
        strip_signature_blocks(messages);
    }
}

/// claude-code `T2o()` — the account class, a compile-time `"external"` constant
/// in the shipped binary. `false` until an internal account class is plumbed.
fn is_internal_account_class() -> bool {
    false
}

/// Allow one overflow-driven output reduction per request drive, and only when
/// it strictly lowers the value already sent on the wire.
fn guard_max_tokens_adjustment(
    step: DriveStep,
    current_max_tokens: Option<u32>,
    already_adjusted: bool,
) -> DriveStep {
    match step {
        DriveStep::AdjustMaxTokens(proposed)
            if already_adjusted
                || !current_max_tokens.is_some_and(|current| proposed < current) =>
        {
            DriveStep::Terminal
        }
        other => other,
    }
}

/// The SDK classifies provider execution state; the host combines that fact
/// with its transport, settlement, and retry policy before any repeat dispatch.
fn allows_automatic_replay(request: &LlmRequest) -> bool {
    if request.execution.computer_submission.is_some()
        || request.execution.expected_computer_binding.is_some()
        || request.execution.input_protocol == Some(crate::ProtocolFamily::GeminiInteractions)
    {
        return false;
    }
    lingxi_llm_client::execution_safety::request_replay_safety(&request.input)
        == lingxi_llm_client::execution_safety::RequestReplaySafety::Stateless
}

fn allows_account_switch(request: &LlmRequest) -> bool {
    allows_automatic_replay(request)
        && request.input.continuation.is_none()
        && request.execution.file_account_scope.is_none()
        && !request.input.messages.iter().any(|message| {
            message.content.iter().any(|block| {
                matches!(
                    block,
                    lingxi_llm_client::protocol::ContentBlock::Thinking { .. }
                        | lingxi_llm_client::protocol::ContentBlock::RedactedThinking { .. }
                        | lingxi_llm_client::protocol::ContentBlock::ProviderContent { .. }
                )
            })
        })
}

// ── Subscriber state ─────────────────────────────────────────────────────────

/// Subscription flags — gates the 429 retry policy.
///
/// Task 8 wires real values from auth; default is both false (conservative:
/// over-retries 429s slightly, but never breaks).
#[derive(Debug, Clone, Copy, Default)]
pub struct SubscriberState {
    /// `true` when the configured credential is a Claude.ai OAuth subscriber.
    pub is_subscriber: bool,
    /// `true` when the subscriber is an enterprise account.
    pub is_enterprise: bool,
}

/// Ordered model fallback policy for one logical non-streaming request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum FallbackPolicy {
    /// Keep the selected model for this logical request.
    #[default]
    Disabled,
    /// Resolve the selected model's settings, then the global settings.
    Configured,
    /// Use exactly this ordered model chain, including an explicitly empty chain.
    Models(Vec<String>),
}

impl FallbackPolicy {
    /// Parse the current CLI's ordered comma-separated model list.
    #[must_use]
    pub fn from_models_csv(models: &str) -> Self {
        Self::Models(parse_fallback_chain(models))
    }
}

/// Controls consumed while assembling and executing a main request.
#[derive(Debug, Clone, Default)]
pub struct MessagesCreateOptions {
    /// Output ceiling, applied before model-aware reasoning and context bounds.
    pub max_output_tokens: Option<u32>,
    /// Explicit request effort, overriding the session's current selection.
    pub effort: Option<serde_json::Value>,
    /// Anthropic context-hint offer; the codec and beta policy consume it.
    pub context_hint: Option<serde_json::Value>,
    /// Activate the hint beta independently of whether an offer meets its floor.
    pub context_hint_beta: bool,
    /// Prior streaming overload count. `Some(0)` identifies a stream fallback.
    pub initial_consecutive_overloaded: Option<u8>,
    /// Ordered fallback policy for this logical request.
    pub fallback: FallbackPolicy,
    /// Exact Native-effective model source for requests whose configured route
    /// cannot reproduce the same wire model. This is intentionally separate
    /// from the route selector and stays empty for ordinary catalog models.
    pub model_source: Option<lingxi_core::types::utf16_json::Utf16JsonProjection>,
    /// Trusted host accounting authority; never enters model input.
    pub model_attempt: Option<lingxi_core::host::ModelAttemptContext>,
    /// Sanitized Native `querySource` used by cache-TTL policy and accounting.
    pub query_source: Option<String>,
    /// Trusted elapsed-time fact from the failed streaming request.
    pub failed_stream_outlasted_timeout: bool,
    /// Native `skipGlobalCacheForSystemPrompt`, computed from registered active
    /// tools before their provider schemas are flattened.
    pub skip_global_cache_for_system_prompt: bool,
    /// Host-owned admission checked immediately before SDK transport dispatch.
    pub request_dispatch_admission: Option<crate::RequestDispatchAdmission>,
    /// Host-owned observation after the first admitted physical dispatch.
    pub request_dispatch_observer: Option<crate::RequestDispatchObserver>,
    /// Request-local Native token reminder target. Applied only to an
    /// Anthropic API-bound clone; it is never written into conversation history.
    pub tool_result_reminder_suffixes: Vec<crate::convert::AnthropicToolResultReminderSuffix>,
    /// Exact transcript identities of typed prompt attachments. These rows
    /// append using Native attachment merge semantics instead of ordinary
    /// adjacent-user text joining.
    pub typed_attachment_ids: std::collections::HashSet<lingxi_core::types::MessageId>,
    /// User source rows whose original content root was a JSON string.
    pub scalar_user_content_ids: std::collections::HashSet<lingxi_core::types::MessageId>,
    /// Captured Native task deliveries indexed by transcript message identity.
    /// These snapshots are request-only and never rewritten into durable history.
    pub task_deliveries: std::collections::HashMap<
        lingxi_core::types::MessageId,
        lingxi_core::host::task_delivery::TaskDeliveryRequest,
    >,
    /// Trusted Native request facts, outside provider input and persisted history.
    pub native_anthropic_request_context: Option<lingxi_llm_client::NativeAnthropicRequestContext>,
}

/// Current owned non-streaming main-message request.
#[derive(Debug, Clone)]
pub struct MessagesCreateRequest {
    pub model: String,
    pub profile: Option<String>,
    pub system: Option<lingxi_llm_client::providers::anthropic::system_prompt::SystemPromptInput>,
    pub messages: Vec<ConversationMessage>,
    pub tools: Vec<crate::ToolDeclaration>,
    pub opts: MessagesCreateOptions,
}

impl MessagesCreateRequest {
    /// Own the assembled conversation and selected route for one logical call.
    #[must_use]
    pub fn new(
        model: &str,
        profile: Option<&str>,
        system: Option<lingxi_llm_client::providers::anthropic::system_prompt::SystemPromptInput>,
        messages: Vec<ConversationMessage>,
        tools: Vec<crate::ToolDeclaration>,
    ) -> Self {
        Self {
            model: model.to_owned(),
            profile: profile.map(str::to_owned),
            system,
            messages,
            tools,
            opts: MessagesCreateOptions::default(),
        }
    }
}

/// Header classification independent of a canonical request's body policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NonStreamingRequestClass {
    Main,
    Auxiliary,
}

/// Retry controls shared by main and isolated canonical requests.
#[derive(Debug, Clone, Default)]
pub struct NonStreamingRetryOptions {
    pub initial_consecutive_overloaded: Option<u8>,
    pub fallback: FallbackPolicy,
}

// ── Stream state (used in drive_stream unfold) ────────────────────────────────

/// State threaded through the `futures::stream::unfold` loop in `drive_stream`.
struct StreamState {
    account_coordinator: Option<crate::accounts::AttemptCoordinator>,
    account_retry_scope: ModelCallRetryScope,
    account_retry_after: Option<Duration>,
    account_authentication: Option<(
        Arc<ModelRuntime>,
        String,
        String,
        Option<u64>,
        Option<crate::Credential>,
    )>,
    account_derived_token: bool,
    per_turn_effort: Option<lingxi_core::types::utf16_json::Utf16JsonProjection>,
    context_usage_prefix: Option<crate::context_usage::ContextUsagePrefix>,
    context_1m_latch: Option<(
        crate::thinking_scope::ThinkingRecoveryScope,
        crate::thinking_scope::Context1mRouteKey,
    )>,
    mark_context_1m_latch_on_message_start: bool,
    safety: crate::safety_observation::SafetyObservation,
    attempt: crate::model_attempt::WireAttempt,
    decoder: crate::history_projection::HistoryProjector,
    frames: lingxi_llm_client::ModelStream,
    native_stream_capture: Option<crate::native_stream_capture::AttemptCapture>,
    native_thinking_resumption_refused: Arc<NativeThinkingResumptionRefusalLatch>,
    pricing: Option<lingxi_llm_client::FrozenPricing>,
    pricing_model: crate::PricingModelRef,
    server_fallback_lane:
        Option<lingxi_llm_client::providers::anthropic::fallback_request::ServerLane>,
    server_fallback_quote_finalized: bool,
    server_fallback_quote_candidate_seen: bool,
    server_fallback_quote_metadata: Option<lingxi_llm_client::protocol::JsonPayload>,
    server_fallback_quote_estimate: Option<crate::CostEstimate>,
    pending_service_error: Option<LlmError>,
    /// First frame already pulled by the drive loop's dispatch body-phase
    /// lookahead.
    /// Consumed in place of the first `next_frame()` so decoding, watchdog and
    /// error handling stay identical to the un-seeded path. `None` on every
    /// stream that did not carry `anthropic-dispatch-id`.
    seed: Option<Result<Option<lingxi_llm_client::StreamBatch>, LlmError>>,
    queue: VecDeque<HistoryEvent>,
    finished: bool,
    /// Guard against double-emit: once we have fired succeed/fail we never fire again.
    done: bool,
    /// Optional analytics bus for stream telemetry twins (`emit_succeeded` / `emit_failed`).
    analytics: Option<Arc<::telemetry::AnalyticsBus>>,
    /// Request model string for telemetry labels.
    model: String,
    /// Client-side request id for telemetry correlation.
    request_id: String,
    /// Wall-clock start of the stream for `duration_ms`.
    started: Instant,
    /// Streaming idle watchdog (cc 2.1.196 default-on). `Some(timeout)` when
    /// the watchdog is enabled: each blocking frame read is bounded by this
    /// duration and, on elapse, the stream yields a watchdog
    /// [`LlmError::StreamInterrupted`] (detectable via
    /// [`crate::model::stream_watchdog::is_stream_idle_timeout`]). `None`
    /// disables it (`LINGXI_ENABLE_STREAM_WATCHDOG=0`). The deadline resets on
    /// every received event because a fresh timeout wraps each frame fetch.
    idle_timeout: Option<Duration>,
    /// Absolute classifier deadline shared by headers and every body read.
    classifier_attempt_deadline: Option<tokio::time::Instant>,
    /// Last so the conversation lease returns only after frames release the socket.
    side_ws_lease: Option<ConversationLease>,
}

fn frozen_stream_quote(
    pricing: Option<&lingxi_llm_client::FrozenPricing>,
    pricing_model: &crate::PricingModelRef,
    usage: &lingxi_llm_client::protocol::UsageReport,
    inference: &lingxi_llm_client::protocol::InferenceReport,
) -> Option<crate::CostEstimate> {
    let estimate = pricing?
        .estimate(
            usage,
            inference,
            lingxi_llm_client::protocol::Submission::default(),
        )
        .ok()?;
    crate::cost::project_estimate(estimate, pricing_model.clone()).ok()
}

fn server_fallback_quote_envelope(
    quote: Option<&lingxi_llm_client::AnthropicFallbackCostQuote>,
    summary_model: Option<&str>,
    complete: bool,
    reason: Option<&str>,
) -> lingxi_llm_client::protocol::JsonPayload {
    let mut value = serde_json::json!({
        "kind": "anthropic_server_fallback_per_iteration",
        "completeness": if complete { "complete" } else { "incomplete" },
        "summaryModel": summary_model,
        "quote": quote.and_then(|quote| serde_json::to_value(quote).ok()),
    });
    if let Some(reason) = reason {
        value["reason"] = serde_json::Value::String(reason.into());
    }
    lingxi_llm_client::protocol::JsonPayload::from_generated_value(&value)
        .expect("host-generated fallback quote metadata is serializable")
}

struct ServerFallbackQuoteProjection {
    estimate: Option<crate::CostEstimate>,
    metadata: lingxi_llm_client::protocol::JsonPayload,
    summary_model: Option<String>,
}

/// `Some` means native cNe's served-fallback branch ran. The estimate may still
/// be absent when the frozen profile cannot price every native component; that
/// must suppress the ordinary dispatched-model aggregate estimate.
fn frozen_server_fallback_quote(
    pricing: Option<&lingxi_llm_client::FrozenPricing>,
    pricing_model: &crate::PricingModelRef,
    lane_model: &str,
    fallback: Option<&lingxi_llm_client::providers::anthropic::fallback_response::FallbackResponse>,
    inference: &lingxi_llm_client::protocol::InferenceReport,
) -> Option<ServerFallbackQuoteProjection> {
    use lingxi_llm_client::protocol::Submission;

    let facts = fallback?;
    let iterations = facts.iterations.as_ref()?;
    // This is the native cNe branch predicate. Some("") is intentionally
    // distinct from no model-bearing fallback iteration.
    iterations.served_fallback_model.as_ref()?;
    let resolved_summary_model = lingxi_llm_client::resolve_anthropic_server_fallback_summary_model(
        Some(lane_model),
        iterations,
    );
    let stop_reason = facts.final_stop_reason.as_deref();
    let Some(pricing) = pricing else {
        return Some(ServerFallbackQuoteProjection {
            estimate: None,
            metadata: server_fallback_quote_envelope(
                None,
                resolved_summary_model.as_deref(),
                false,
                Some("frozen_pricing_unavailable"),
            ),
            summary_model: resolved_summary_model,
        });
    };
    match pricing.estimate_anthropic_server_fallback(
        iterations,
        Some(lane_model),
        stop_reason,
        inference,
        Submission::default(),
    ) {
        Ok(Some(quote)) => {
            let summary_model = Some(quote.summary_model.clone());
            let estimate = quote
                .clone()
                .into_cost_estimate_if_complete()
                .and_then(|estimate| {
                    crate::cost::project_fallback_estimate(estimate, pricing_model).ok()
                });
            let complete = estimate.is_some();
            let reason = (!complete).then_some("native_quote_incomplete");
            Some(ServerFallbackQuoteProjection {
                estimate,
                metadata: server_fallback_quote_envelope(
                    Some(&quote),
                    summary_model.as_deref(),
                    complete,
                    reason,
                ),
                summary_model,
            })
        }
        Ok(None) => Some(ServerFallbackQuoteProjection {
            estimate: None,
            metadata: server_fallback_quote_envelope(
                None,
                resolved_summary_model.as_deref(),
                false,
                Some("native_quote_unavailable"),
            ),
            summary_model: resolved_summary_model,
        }),
        Err(_) => Some(ServerFallbackQuoteProjection {
            estimate: None,
            metadata: server_fallback_quote_envelope(
                None,
                resolved_summary_model.as_deref(),
                false,
                Some("native_quote_failed"),
            ),
            summary_model: resolved_summary_model,
        }),
    }
}

/// A stream may expose iteration facts before its terminal stop reason and
/// final iteration array arrive. Publish only a retractable marker at that
/// point; pricing waits for the terminal snapshot so refusal exclusion and
/// explicit empty-array replacement use the final facts.
fn server_fallback_quote_candidate(
    lane_model: &str,
    fallback: Option<&lingxi_llm_client::providers::anthropic::fallback_response::FallbackResponse>,
) -> Option<ServerFallbackQuoteProjection> {
    let iterations = fallback?.iterations.as_ref()?;
    iterations.served_fallback_model.as_ref()?;
    let summary_model = lingxi_llm_client::resolve_anthropic_server_fallback_summary_model(
        Some(lane_model),
        iterations,
    );
    Some(ServerFallbackQuoteProjection {
        estimate: None,
        metadata: server_fallback_quote_envelope(
            None,
            summary_model.as_deref(),
            false,
            Some("awaiting_terminal_fallback_facts"),
        ),
        summary_model,
    })
}

fn attach_frozen_stream_quote(events: &mut [HistoryEvent], quote: Option<&crate::CostEstimate>) {
    for event in events {
        if let HistoryEvent::MessageDelta {
            usage: Some(usage), ..
        } = event
        {
            usage.cost_estimate = quote.cloned();
        }
    }
}

// ── Adapter state ─────────────────────────────────────────────────────────────

/// Origin of the request id recorded by [`ApiService::last_request_id`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestIdOrigin {
    /// The provider returned its own id in a known response header
    /// (authoritative — valid for provider-side log/support lookups).
    Server,
    /// No server id header was present, so the outgoing `x-client-request-id`
    /// we sent is used as a fallback. Correlation-only: a provider will NOT find
    /// this id in its logs.
    Client,
}

/// Whether `model` is an OpenRouter FREE-tier variant (`…:free`), whose 429 is a
/// shared-quota exhaustion that does NOT clear within the retry-backoff window —
/// so it fails fast (surfaces the rate limit immediately) instead of burning the
/// ~160s ladder. PAID models (incl. the user's main provider) and Anthropic keep
/// Claude Code's parity 429-retry. `:free` is OpenRouter's free-variant suffix
/// and is unused by other providers, so it targets exactly the flaky free tier.
fn is_free_tier_model(model: &str) -> bool {
    model.ends_with(":free")
}

/// Profiles whose credential is a SUBSCRIPTION rather than an API key.
///
/// The distinction is the whole point: an API key's 429 is burst throttling and
/// clears in seconds, while a plan's quota resets on the plan's own clock —
/// minutes to hours. Retrying the second kind spends the entire ladder to reach
/// the same failure, which is what made a rate-limited ChatGPT-login turn sit on
/// "Thinking…" for minutes before reporting "api call failed: rate limited".
///
/// Anthropic's Claude.ai subscription is NOT listed: it is already covered by
/// the parity subscriber gate (`RetryState::is_subscriber`, fed from the live
/// subscription snapshot). That gate speaks Claude.ai's vocabulary
/// (`subscription_type == "enterprise"`), so an OpenAI plan can never set it —
/// which is exactly why the ChatGPT profile has to be named here.
fn is_subscription_profile(profile: Option<&str>) -> bool {
    matches!(profile, Some("openai-chatgpt"))
}

/// Whether a 429 on this route is known not to clear inside the retry-backoff
/// window, and so must surface immediately rather than burn the ~160s ladder.
///
/// Both arms are the same criterion — a quota that resets on someone else's
/// clock — reached by the two identities we can see before the error arrives.
/// A server-named `Retry-After` that outlasts the window is handled separately,
/// per-error, in `next_step_with_backoff`.
fn rate_limit_cannot_clear(profile: Option<&str>, model: &str) -> bool {
    is_free_tier_model(model) || is_subscription_profile(profile)
}

fn openrouter_free_rate_limit_message(
    body: Option<&lingxi_llm_client::protocol::JsonPayload>,
) -> String {
    let detail = body
        .and_then(|body| {
            body.string_at("/error/message")
                .or_else(|| body.string_at("/message"))
        })
        .map(|message| message.trim().to_owned())
        .filter(|message| !message.is_empty())
        .map(|message| message.trim_end_matches(['.', '!', '?']).to_owned());

    match detail {
        Some(detail) => format!(
            "OpenRouter free-model rate limit reached: {detail}. Try another free model or retry later."
        ),
        None => "OpenRouter free-model rate limit reached. Try another free model or retry later."
            .to_string(),
    }
}

const NEAR_LIMIT_WRAP_UP_DEFAULT_THRESHOLD: f64 = 0.95;
const NEAR_LIMIT_WRAP_UP_MAX5X_THRESHOLD: f64 = 0.99;
const NEAR_LIMIT_WRAP_UP_MAX20X_THRESHOLD: f64 = 0.9975;

/// A retry-worthy API failure the [`ApiService`] retry loop is about to back off
/// on, surfaced to the UI so it can show a Claude-Code-style
/// "Retrying in Ns… (attempt X/Y)" status during the wait (mirrors
/// `SystemAPIErrorMessage.tsx`). Emitted once per backoff, before sleeping.
#[derive(Debug, Clone)]
pub struct RetryInfo {
    /// The user-facing error text (e.g. `"provider internal error"`).
    pub message: String,
    /// 1-based attempt number about to be retried.
    pub attempt: u32,
    /// The configured retry cap (`DEFAULT_MAX_RETRIES` = 10 unless overridden).
    pub max_retries: u32,
    /// Backoff before the next attempt, in milliseconds (the countdown seed).
    pub delay_ms: u64,
}

/// Sink for retry-status updates emitted by the [`ApiService`] retry loop. The
/// composition root wires this to the UI output stream so the TUI can render
/// the retry/backoff status during an otherwise-silent backoff. `report` is
/// synchronous (fire-and-forget); the wiring bridges to the async UI channel.
pub trait RetryReporter: Send + Sync {
    /// Called once per backoff, immediately before the retry sleep.
    fn report(&self, info: RetryInfo);
}

type EffortSettingsSource = Arc<
    dyn Fn() -> Result<
            Vec<lingxi_core::host::effort::EffortSettingsLayer>,
            lingxi_core::settings::SettingsError,
        > + Send
        + Sync,
>;
type PromptCacheTtlSettingsSource = Arc<
    dyn Fn() -> Result<
            lingxi_core::settings::schema::PromptCacheTtlSettings,
            lingxi_core::settings::SettingsError,
        > + Send
        + Sync,
>;
/// Live session owner for calls that begin outside a scoped turn.
pub type RequestSessionIdSource =
    Arc<dyn Fn() -> crate::BoxFuture<'static, Option<String>> + Send + Sync>;

fn native_prompt_cache_1h_allowlist() -> Vec<String> {
    static LATCH: OnceLock<Mutex<Option<Vec<String>>>> = OnceLock::new();
    let latch = LATCH.get_or_init(|| Mutex::new(None));
    let mut guard = latch.lock().unwrap_or_else(|error| error.into_inner());
    guard
        .get_or_insert_with(|| {
            ::telemetry::flag_string_list(
                lingxi_llm_client::providers::anthropic::system_prompt::PROMPT_CACHE_1H_ALLOWLIST_FEATURE,
                lingxi_llm_client::providers::anthropic::system_prompt::PROMPT_CACHE_1H_ALLOWLIST_DEFAULT,
            )
        })
        .clone()
}

fn sdk_prompt_cache_ttl_settings(
    settings: lingxi_core::settings::schema::PromptCacheTtlSettings,
) -> lingxi_llm_client::providers::anthropic::system_prompt::PromptCacheTtlSettings {
    use lingxi_core::settings::schema::PromptCacheTtl as HostTtl;
    use lingxi_llm_client::providers::anthropic::system_prompt::PromptCacheTtl as SdkTtl;

    let convert = |ttl: Option<HostTtl>| {
        ttl.map(|ttl| match ttl {
            HostTtl::FiveMinutes => SdkTtl::FiveMinutes,
            HostTtl::OneHour => SdkTtl::OneHour,
        })
    };
    lingxi_llm_client::providers::anthropic::system_prompt::PromptCacheTtlSettings {
        prompt_cache_ttl: convert(settings.main),
        subagent_prompt_cache_ttl: convert(settings.subagent),
    }
}

/// Production service: drives `ModelRuntime` with full retry/rate-limit/betas.
pub struct ApiService {
    /// Provider normalization policy owned by this session service.
    tool_search_enabled: std::sync::atomic::AtomicBool,
    account_routing_reporter: RwLock<Option<Arc<dyn crate::accounts::AccountRoutingReporter>>>,
    scope_output_quota: Option<Arc<crate::ScopeOutputQuota>>,
    fast_policy: crate::model::fast_admission::PolicySource,
    fast_availability: Arc<crate::model::fast_admission::Availability>,
    account_change_observer: Arc<ApiServiceAccountObserver>,
    account_change_observer_keepalive: Vec<Arc<dyn lingxi_core::host::auth::AccountChangeObserver>>,
    effort_settings_source: Option<EffortSettingsSource>,
    inherited_effort_settings: Option<Vec<lingxi_core::host::effort::EffortSettingsLayer>>,
    prompt_cache_ttl_settings_source: Option<PromptCacheTtlSettingsSource>,
    effort_table_options: lingxi_core::host::effort_table::TableOptions,
    session_effort: RwLock<lingxi_core::host::effort_table::SessionEffort>,
    model_attempt_hooks: RwLock<Option<Arc<dyn crate::ModelAttemptHooks>>>,
    request_session_id_source: RwLock<Option<RequestSessionIdSource>>,
    client: Arc<ModelRuntime>,
    transport: Arc<dyn Transport>,
    /// Subscriber state for the 429 gate (Task 8 wires real value).
    ///
    /// Build-time seed/fallback: when [`Self::subscription`] is attached and
    /// resolved, [`Self::effective_subscriber`] prefers the live snapshot.
    subscriber: SubscriberState,
    /// Live shared subscription slot (batch-5 Task 3). Filled asynchronously
    /// by the composition root's background profile/roles fetch (batch 4);
    /// `None` when the host has no OAuth profile fetch (mobile) or predates
    /// the wiring. Read via [`Self::effective_subscriber`].
    subscription: Option<lingxi_core::host::subscription::SharedSubscription>,
    /// Forced `tool_choice` for every request this adapter drives, set by
    /// [`Self::with_forced_tool_choice`]. Used by `--json-schema` structured
    /// output to COMPEL the `StructuredOutput` tool (1:1 with claude-code forcing
    /// `tool_choice` to that tool). `None` (the default for every normal turn)
    /// leaves the request's `tool_choice` unset so the model chooses freely.
    forced_tool_choice: Option<crate::ToolChoice>,
    /// Session thinking configuration (claude-code `thinking` intent).
    ///
    /// Default [`ThinkingConfig::Adaptive`] — claude-code sends adaptive thinking
    /// by default for adaptive-capable models. `build_request` resolves this
    /// against the model's thinking predicates + the `CLAUDE_CODE_DISABLE_*`
    /// env gates to produce the `reasoning` field and the coupled `temperature`.
    /// Set via [`Self::with_thinking`].
    thinking: RwLock<crate::model::thinking_state::ThinkingState>,
    /// Native requestLatches.thinkingTypeOverrides, scoped to this service's
    /// lifetime and partitioned by selected route plus logical UTF-16 model.
    native_thinking_type_overrides: Mutex<
        std::collections::HashMap<
            NativeThinkingTypeKey,
            lingxi_llm_client::protocol::NativeThinkingTypeRejection,
        >,
    >,
    /// Native QTe caches per-model adaptive capability observations including
    /// an absent observation. Route keys keep same-named models on distinct
    /// Harness providers from sharing cached capability state.
    native_model_option_capabilities:
        Mutex<std::collections::HashMap<(NativeThinkingTypeKey, String), Option<bool>>>,
    /// Native requestLatches.thinkingResumptionRefused. Only the SDK's exact
    /// beta-specific HTTP 400 fact may set it, and it stays set for this
    /// ApiService lifetime.
    native_thinking_resumption_refused: Arc<NativeThinkingResumptionRefusalLatch>,
    /// Identity for the Anthropic `metadata.user_id` field (claude-code
    /// `claude.ts:503-525`). `None` (the default) omits `metadata` entirely.
    /// Set via [`Self::with_request_metadata`]; the composition root supplies
    /// the composed identity string.
    request_metadata: Option<crate::RequestMetadata>,
    /// 1P experimental cache-editing inputs (claude.ts `addCacheBreakpoints`
    /// `newCacheEdits`/`pinnedEdits`, claude.ts:3068-3069). LingXi has no
    /// cached-microcompact scheduler to produce these, so the default is
    /// `None`/empty — the gate-armed `cache_reference`-on-tool_results pass
    /// (the directly-exercised behavior) still runs from `req.input.messages`. Set
    /// only by [`Self::with_cache_editing_inputs`] (test-only today); wiring a
    /// real producer is residual. See module note.
    cache_editing_inputs: CacheEditingInputs,
    /// User-agent environment snapshot (Task 3).
    ua: UserAgentEnv,
    /// Build version string for the User-Agent header.
    version: String,
    /// Explicit client wire policy for admitted first-party Anthropic routes.
    anthropic_client_metadata:
        Option<lingxi_llm_client::providers::anthropic::request_policy::AnthropicClientMetadata>,
    /// Exact Native Anthropic endpoint selected by the host. This controls the
    /// Native HTTP/1 layout independently from Native's process-environment
    /// request-id facts, which are resolved later by the SDK authenticator.
    native_anthropic_api_base_url: Option<String>,
    /// Host-selected compatibility version for Anthropic-family user-agent
    /// construction. This is immutable service configuration, not request JSON.
    anthropic_compatible_version: Option<String>,
    /// Host-selected Native display behavior, copied into each admitted main
    /// request's execution context.
    native_thinking_display:
        Option<lingxi_llm_client::providers::anthropic::thinking_display::ThinkingDisplayPolicy>,
    /// Host-selected Native system-prefix policy, captured in each main
    /// request's prompt-cache context.
    native_system_prefix:
        Option<lingxi_llm_client::providers::anthropic::system_prompt::NativeSystemPrefix>,
    /// Optional analytics bus for telemetry events.
    analytics: Option<Arc<::telemetry::AnalyticsBus>>,
    /// Optional UI retry-status sink. Set via [`Self::with_retry_reporter`];
    /// `None` (the default) makes the retry loop silent as before. When set, the
    /// loop reports each backoff so the TUI can show "Retrying in Ns… (attempt
    /// X/Y)".
    retry_reporter: Option<Arc<dyn RetryReporter>>,
    /// Ordered global fallback chain. A scalar legacy value becomes one entry;
    /// the CLI's comma-separated form is normalized into this vector once at
    /// construction so every new user turn starts from the primary model and
    /// walks the same immutable order.
    fallback_models: Vec<String>,
    /// Host-validated CLI beta additions for first-party Anthropic API-key
    /// message requests. Kept as explicit session state instead of a process
    /// environment variable so concurrent embedded runtimes cannot leak flags
    /// into one another.
    custom_cli_betas: Vec<String>,
    /// Session-local interactivity for request beta assembly. Keeping this on
    /// the service prevents concurrently embedded mobile runtimes (foreground
    /// chat plus scheduled headless work) from overwriting one process-global
    /// flag. Defaults to the legacy global when no host supplies a value.
    interactive_session: Option<bool>,
    /// Per-model fallback chains from `routing.fallback`.
    ///
    /// Key is the request's resolved display model; value is the ordered chain
    /// of fallback target display models.  A per-model entry **wins** over
    /// `fallback_model` (global).  The adapter walks the chain in order on
    /// consecutive overload events: chain[0] fires first, chain[1] next, etc.
    fallback_overrides: std::collections::BTreeMap<String, Vec<String>>,
    /// Alias → display-model map built at construction from
    /// `client.available_models()`. Used by configured model fallback
    /// to normalize an alias request string to the display model before
    /// probing `fallback_overrides` (whose keys are display-normalized at
    /// parse time).
    alias_to_display: std::collections::BTreeMap<String, String>,
    /// `routing.retry.maxAttempts` override.
    ///
    /// Precedence: `LINGXI_MAX_RETRIES` env > this > `DEFAULT_MAX_RETRIES`.
    settings_max_retries: Option<u32>,
    /// `routing.retry.backoffMs` override.
    ///
    /// When `Some(b)`, the jitter ladder's first rung is `b` ms (default 500).
    /// Subsequent rungs are scaled proportionally (`DEFAULT[i] * b/500`).
    /// Jitter ±20% still applies.
    settings_backoff_ms: Option<u64>,
    /// Native `hQ` (`Ta(midConversationSystem, model, TF(model))`) memoized
    /// decisions. The service is host-scoped; each entry keeps the raw model
    /// key, partitioned by resolved provider/profile because one Harness
    /// service may route the same model string through multiple providers.
    /// Unsupported non-Anthropic routes are rejected before they reach this
    /// cache.
    native_mid_conversation_system_cache:
        Mutex<std::collections::HashMap<(crate::ProviderId, String, String), bool>>,
    /// Optional cost estimator for populating `HistoryResponse.cost`.
    ///
    /// When `Some`, a successful `decode_response` triggers a cost estimate using
    /// the model's resolved `PricingModelRef` and usage counters.  Unpriced or
    /// unknown models leave `response.cost = None` (never an error).  The
    /// `CostTracker` budget authority is UNTOUCHED by this path.
    estimator: Option<Arc<CostEstimator>>,
    /// Most recently observed 2xx rate-limit header snapshot.
    ///
    /// Parsed via [`RateLimitInfo::from_headers`] on every successful
    /// `drive_non_stream` and `drive_stream` connect-success response.
    /// Exposed via [`Self::last_rate_limit_info`].  `None` until the first
    /// successful response is received.  Interior-mutable so non-`&mut self`
    /// callers (the `OrchestratorApiClient` impls) can update it.
    ///
    /// TUI wiring: no existing `OrchestratorHandle` surface maps naturally to
    /// per-request rate-limit metadata (all status APIs are session-wide
    /// snapshots). Callers that need this should call `last_rate_limit_info()`
    /// on the adapter directly. A future task can thread it into the handle if
    /// needed.
    last_rate_limit: Mutex<Option<RateLimitInfo>>,
    /// Scope-keyed Native overage facts and the auth generation they belong to.
    prompt_cache_overage: Arc<PromptCacheOverageState>,
    /// The request id of the most recently recorded response, with its origin,
    /// captured in [`Self::record_rate_limit_from_headers_for_route`] (the stream
    /// connect-success + non-stream header pass). Read via the
    /// `last_request_id()` trait method to stamp the persisted assistant line's
    /// top-level `requestId`. The value is the provider's server-side id when a
    /// known id header is present ([`RequestIdOrigin::Server`]); otherwise it
    /// falls back to the outgoing `x-client-request-id` we sent
    /// ([`RequestIdOrigin::Client`]) when one exists. That fallback is
    /// correlation-only and is NOT valid for provider-side log lookups. `None`
    /// until a response is recorded or when neither ID is available.
    last_request_id: Mutex<Option<(String, RequestIdOrigin)>>,
    /// Number of budget-consuming retry attempts the most recent drive
    /// performed before its terminal outcome (`RetryState::attempt`). Recorded
    /// on the non-stream success path and at stream connect-success; read via
    /// the `last_retry_count()` trait method (both `OrchestratorApiClient` and
    /// `StreamingApiClient`) so the orchestrator's cost-recording call sites can
    /// pass the real retry count to `CostTracker::record_api_response_v2`
    /// instead of the previous hardcoded `0` (#5 main-loop parity). For the
    /// stream this reflects connect-phase retries only (the value the adapter
    /// knows when it returns the `BoxStream`). `0` until the first drive.
    last_retry_count: Mutex<u32>,
    /// Recovery status and rejected historical identities. New message IDs
    /// remain unaffected, even when their thinking bytes match an older turn.
    thinking_recovery: crate::thinking_scope::ThinkingRecoveryScope,
    /// Most recently observed RAW per-window utilization snapshot.
    ///
    /// Task 2 (llm-runtime future-work batch 5): parsed via
    /// [`RawUtilization::from_headers`] alongside the [`RateLimitInfo`]
    /// parse in `record_rate_limit_from_headers_for_route` — claude-code assigns
    /// `rawUtilization = extractRawUtilization(headers)` on the same passes
    /// that compute the limits (`claudeAiLimits.ts:476`). Assigned
    /// UNCONDITIONALLY on every recorded response (unlike `last_rate_limit`,
    /// which is gated on `has_unified_headers()`), so a later response
    /// without the per-window quartet resets it to the empty snapshot
    /// exactly like the TS module state. `None` until the first recorded
    /// response. Recorded on success passes here AND, as of B6-T1, on a
    /// TERMINAL 429 — TS extracts raw utilization from error headers too
    /// (`extractRawUtilization`, `claudeAiLimits.ts:500`). The 429 path stages
    /// the raw snapshot in [`Self::pending_429`] and promotes it into this
    /// cache only when the turn dies on the 429 (via
    /// [`Self::promote_pending_429`]), never on a retried-then-recovered
    /// attempt. EMPTY snapshots are preserved too so a later headerless
    /// success or terminal 429 can clear stale raw-window state exactly like
    /// the TS module assignment. Exposed via the
    /// `OrchestratorApiClient::last_raw_utilization` override.
    last_raw_utilization: Mutex<Option<RawUtilization>>,
    /// User-facing copy composed from the most recent 429 **error** response.
    ///
    /// Task 6 (llm-runtime future-work batch 5): claude-code builds the
    /// rejected-limits view from the terminal 429's own headers and renders
    /// `getRateLimitErrorMessage` as the user-visible error content
    /// (`errors.ts:480-524`). Set on EVERY decoded 429 by
    /// [`Self::record_rate_limit_from_429_for_route`] — Anthropic's composed limits copy
    /// when unified headers are present, or an actionable OpenRouter free-tier
    /// message (including `error.message`) for `…:free` models. Other
    /// headerless 429s leave this as `None`. Cleared on every successful
    /// response, so it always reflects the most recent response seen. Exposed
    /// via the `OrchestratorApiClient::last_rate_limit_error_message` override.
    last_429_message: Mutex<Option<String>>,
    /// 429-attempt state staged until the retry loop declares the error
    /// TERMINAL.
    ///
    /// B6-T1: claude-code updates the limits/raw module state ONLY in the
    /// terminal catch handler `extractQuotaStatusFromError`
    /// (claudeAiLimits.ts:487), never on a retried attempt that later
    /// recovers. [`Self::record_rate_limit_from_429_for_route`] writes this slot on
    /// every decoded 429; [`Self::promote_pending_429`] promotes it into
    /// `last_rate_limit` / `last_raw_utilization` only at the decode-terminal
    /// returns of both drive fns. Discarded at drive-entry and on any
    /// subsequent success — so a retried-then-recovered 429 never plants a
    /// rejected snapshot (the prior per-attempt-write divergence, CLOSED).
    pending_429: Mutex<Option<Pending429>>,
    /// One-shot subagent wrap-up hint, armed from a near-limit 2xx snapshot and
    /// consumed by the query loop exactly once for that five-hour window.
    pending_near_limit_wrap_up_hint: Mutex<bool>,
    /// Five-hour reset epoch that already armed or consumed the near-limit
    /// wrap-up hint. This is the per-window dedupe key: the same reset must not
    /// re-arm after consumption; a later reset opens a new window.
    near_limit_wrap_up_window_key: Mutex<Option<u64>>,
    /// Optional AWS auth-refresh driver (2.1.198 `ZBd`, `awsAuthRefresh`).
    ///
    /// When set, an AWS-auth failure (401/403) on the Bedrock provider runs
    /// the client-side refresh flow and retries the request, bounded at
    /// [`crate::auth::external_aws::AWS_AUTH_MAX_ATTEMPTS`] (`Ygf = 2`). `None` (the
    /// default) keeps every error path unchanged. Provider-gated inside
    /// [`crate::auth::external_aws::is_aws_auth_error`] — non-AWS providers never
    /// reach the refresh.
    aws_auth: Option<Arc<dyn crate::auth::external_aws::AwsAuthRefresh>>,
    /// Monotonic guard timestamp (ms) for the rate-limit record path — the
    /// binary's `Nha` (@210953364). A record whose timestamp is OLDER than
    /// this is dropped so an out-of-order (parallel) response cannot overwrite
    /// a newer rate-limit snapshot (2.1.196 flicker fix). `None` until the
    /// first record.
    last_rate_limit_record_ts_ms: Mutex<Option<u128>>,
    /// Native Foundry deployment capability observations. Only negative
    /// observations are stored; an unseen deployment/feature remains allowed.
    /// The key is the selected endpoint plus the Native model identity after
    /// removing `[1m]`/`[2m]` tags, matching `pl(e)`/`Fn(e)`.
    foundry_capabilities:
        Mutex<std::collections::HashMap<FoundryDeploymentKey, std::collections::HashSet<String>>>,
    /// Test-only override for the streaming idle-watchdog timeout. `Some(d)`
    /// forces `d` (bypassing the env resolver whose floor is 5 min, which is
    /// otherwise untestable); `None` (production) uses
    /// [`crate::model::stream_watchdog::resolve_stream_idle_timeout`].
    stream_idle_timeout_override: Option<Duration>,
    /// Test-only override for the connect-phase first-byte watchdog. `None`
    /// resolves the provider/body-aware timeout from the process environment.
    stream_first_byte_timeout_override: Option<Duration>,
    /// Main-conversation continuation and transport state. Checked out without
    /// holding a lock across preparation, admission, dispatch or streaming.
    responses_ws_session: Arc<Mutex<ConversationSlot>>,
    /// Bounded projection cache for this conversation; sidequeries bypass it.
    history_projection_cache: Mutex<crate::convert::input_projection::MessageProjectionCache>,
    /// Idle connections only. Every checkout starts without conversation state.
    side_sessions: Arc<Mutex<Vec<lingxi_llm_client::ConversationSession>>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct FoundryDeploymentKey {
    endpoint: String,
    /// Exact Native X.model UTF-16 identity after removing [1m]/[2m] tags.
    model: Vec<u16>,
}

fn native_foundry_model_key(model_units: &[u16]) -> Vec<u16> {
    let mut result = Vec::with_capacity(model_units.len());
    let mut index = 0;
    while index < model_units.len() {
        if index + 3 < model_units.len()
            && model_units[index] == u16::from(b'[')
            && (model_units[index + 1] == u16::from(b'1')
                || model_units[index + 1] == u16::from(b'2'))
            && (model_units[index + 2] == u16::from(b'm')
                || model_units[index + 2] == u16::from(b'M'))
            && model_units[index + 3] == u16::from(b']')
        {
            index += 4;
            continue;
        }
        result.push(model_units[index]);
        index += 1;
    }
    result
}

fn native_request_model_identity(request: &LlmRequest) -> Vec<u16> {
    request
        .input
        .model_source
        .as_ref()
        .and_then(lingxi_llm_client::protocol::JsonPayload::root_string_code_units)
        .unwrap_or_else(|| request.input.model.encode_utf16().collect())
}

fn native_request_model_name_for_option_lookup(request: &LlmRequest) -> Option<String> {
    if let Some(source) = request.input.model_source.as_ref() {
        let units = source.root_string_code_units()?;
        return String::from_utf16(&units).ok();
    }
    Some(request.input.model.clone())
}

fn native_context_1m_model_key(request: &LlmRequest) -> Vec<u16> {
    // Native `Fn(X.model)` strips only case-insensitive `[1m]` and `[2m]` tags.
    // The source projection preserves model_source UTF-16 units where present.
    native_foundry_model_key(&native_request_model_identity(request))
}

fn native_foundry_deployment_endpoint(profile_base_url: &str) -> String {
    // `pl` keys the built-in Foundry client by `fl()`, which omits the
    // `/anthropic/` suffix when `ANTHROPIC_FOUNDRY_RESOURCE` supplies the
    // endpoint. Reuse that host value only when this is exactly the profile
    // URL produced from those same environment inputs; custom profiles stay
    // isolated by their own configured endpoint.
    match (
        crate::foundry_base_host_from_env(),
        crate::foundry_messages_base_url_from_env(),
    ) {
        (Some(host), Some(messages_url)) if messages_url == profile_base_url => host,
        _ => profile_base_url.to_owned(),
    }
}

fn foundry_unsupported_feature_names(message: &str) -> Option<Vec<String>> {
    static NOT_SUPPORTED: OnceLock<regex::Regex> = OnceLock::new();
    static AZURE_FEATURES: OnceLock<regex::Regex> = OnceLock::new();
    static WEB_SEARCH_UNAVAILABLE: OnceLock<regex::Regex> = OnceLock::new();
    let not_supported = NOT_SUPPORTED.get_or_init(|| {
        regex::RegexBuilder::new(r"([a-z0-9_, ]+?)\s+not supported in your workspace")
            .case_insensitive(true)
            .build()
            .expect("fixed Foundry capability pattern compiles")
    });
    if let Some(captures) = not_supported.captures(message) {
        if let Some(found) = captures.get(1) {
            let names = found
                .as_str()
                .split(',')
                .map(str::trim)
                .map(str::to_owned)
                .collect::<Vec<_>>();
            if !names.is_empty() && names.iter().all(|name| native_foundry_feature_name(name)) {
                return Some(names);
            }
        }
    }

    let azure_features = AZURE_FEATURES.get_or_init(|| {
        regex::RegexBuilder::new(
            r"features are not available for Azure AI Foundry workspaces?:\s*([a-z0-9_, ]+)",
        )
        .case_insensitive(true)
        .build()
        .expect("fixed Foundry capability pattern compiles")
    });
    if let Some(captures) = azure_features.captures(message) {
        if let Some(found) = captures.get(1) {
            let names = found
                .as_str()
                .split(|character: char| character == ',' || character.is_whitespace())
                .filter(|name| !name.is_empty() && *name != "and")
                .filter(|name| native_foundry_feature_name(name))
                .map(str::to_owned)
                .collect::<Vec<_>>();
            if !names.is_empty() {
                return Some(names);
            }
        }
    }

    let web_search_unavailable = WEB_SEARCH_UNAVAILABLE.get_or_init(|| {
        regex::RegexBuilder::new(r"server-side web search is not available in this environment")
            .case_insensitive(true)
            .build()
            .expect("fixed Foundry capability pattern compiles")
    });
    web_search_unavailable
        .is_match(message)
        .then(|| vec!["web_search".to_owned()])
}

#[cfg(test)]
const NATIVE_TOOL_SEARCH_NAME: &str = "ToolSearch";
#[cfg(test)]
const NATIVE_TOOL_SEARCH_DESCRIPTION: &str = concat!(
    "Fetches full schema definitions for deferred tools so they can be called.\n\n",
    "Deferred tools appear by name in <system-reminder> messages. Until fetched, only the name is known ",
    "— there is no parameter schema, so the tool cannot be invoked. This tool takes a query, matches it ",
    "against the deferred tool list, and returns the matched tools' complete JSONSchema definitions inside ",
    "a <functions> block. Once a tool's schema appears in that result, it is callable exactly like any tool ",
    "defined at the top of the prompt.\n\n",
    "Result format: each matched tool appears as one <function>{\"description\": \"...\", ",
    "\"name\": \"...\", \"parameters\": {...}}</function> line inside the <functions> block — ",
    "the same encoding as the tool list at the top of this prompt.\n\n",
    "Query forms:\n- \"select:Read,Edit,Grep\" — fetch these exact tools by name\n",
    "- \"notebook jupyter\" — keyword search, up to max_results best matches\n",
    "- \"+slack send\" — require \"slack\" in the name, rank by remaining terms",
);

// Native x_s removes this exact synthetic placeholder when hosted search is unsupported.
const NATIVE_DEFERRED_TOOL_PLACEHOLDER_NAME: &str = "DeferredToolPlaceholder";
const NATIVE_DEFERRED_TOOL_PLACEHOLDER_DESCRIPTION: &str =
    "Reserved placeholder that keeps deferred tool loading active; never call this tool.";

fn native_deferred_tool_placeholder_matches(tool: &lingxi_llm_client::protocol::ToolSpec) -> bool {
    tool.defer_loading
        && tool.name == NATIVE_DEFERRED_TOOL_PLACEHOLDER_NAME
        && tool
            .description
            .root_string_code_units()
            .is_some_and(|units| {
                units
                    == NATIVE_DEFERRED_TOOL_PLACEHOLDER_DESCRIPTION
                        .encode_utf16()
                        .collect::<Vec<_>>()
            })
}

fn native_v_oauth_revocation(status: u16, message: Option<&str>) -> bool {
    let Some(message) = message else {
        return false;
    };
    (status == 403 && message.contains("OAuth token has been revoked"))
        || (status == 401 && message.contains("OAuth access token has been revoked"))
}

fn native_foundry_feature_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes.next().is_some_and(|first| first.is_ascii_lowercase())
        && bytes.all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}

#[derive(Default)]
struct ConversationSlot {
    generation: u64,
    session: Option<lingxi_llm_client::ConversationSession>,
}

/// Only the owner lease can return a session. Reset/compaction advances the
/// generation so an old stream cannot reinstall retired state on drop.
struct ConversationLease {
    session: lingxi_llm_client::ConversationSession,
    slot: Option<Arc<Mutex<ConversationSlot>>>,
    generation: u64,
    pool: Option<Arc<Mutex<Vec<lingxi_llm_client::ConversationSession>>>>,
}
impl ConversationLease {
    fn checkout(slot: &Arc<Mutex<ConversationSlot>>) -> Self {
        let mut state = slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match state.session.take() {
            Some(session) => Self {
                session,
                slot: Some(slot.clone()),
                generation: state.generation,
                pool: None,
            },
            None => Self::independent(),
        }
    }
    fn independent() -> Self {
        Self {
            session: Default::default(),
            slot: None,
            generation: 0,
            pool: None,
        }
    }
    fn auxiliary(pool: &Arc<Mutex<Vec<lingxi_llm_client::ConversationSession>>>) -> Self {
        let mut session = pool
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop()
            .unwrap_or_default();
        session.clear_history_preserving_transport();
        Self {
            session,
            slot: None,
            generation: 0,
            pool: Some(pool.clone()),
        }
    }
    fn session(&mut self) -> &mut lingxi_llm_client::ConversationSession {
        &mut self.session
    }
}
impl Drop for ConversationLease {
    fn drop(&mut self) {
        if let Some(pool) = &self.pool {
            self.session.clear_history_preserving_transport();
            let mut pool = pool
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if pool.len() < 4 {
                pool.push(std::mem::take(&mut self.session));
            }
        }

        if let Some(slot) = &self.slot {
            let mut state = slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.generation == self.generation {
                state.session = Some(std::mem::take(&mut self.session));
            }
        }
    }
}

impl DispatchHeaderState {
    fn for_query_source(query_source: Option<&str>) -> Self {
        Self {
            auxiliary: query_source_category(query_source) == Some(QuerySourceCategory::Auxiliary),
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NonStreamDrivePolicy {
    Standard,
    /// Native `/model` probe: no ordinary retry/fallback/effort inheritance or
    /// internal request deadline; retain only its explicit one-shot repairs.
    ModelValidation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuerySourceCategory {
    Main,
    Subagent,
    Auxiliary,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct NativeThinkingTypeKey {
    provider_id: crate::ProviderId,
    protocol: crate::ProtocolFamily,
    profile_name: String,
    logical_model_utf16: Vec<u16>,
}

/// Native 2.1.287 `Ss`, src_180615120.js bytes [247071,247246).
fn query_source_category(source: Option<&str>) -> Option<QuerySourceCategory> {
    source.map(|source| {
        if source.starts_with("repl_main_thread") || source == "sdk" {
            QuerySourceCategory::Main
        } else if source.starts_with("agent:") || source == "hook_agent" {
            QuerySourceCategory::Subagent
        } else {
            QuerySourceCategory::Auxiliary
        }
    })
}

fn request_query_source_category(request: &LlmRequest) -> Option<QuerySourceCategory> {
    let source = request.execution.query_source.as_deref().or_else(|| {
        request
            .execution
            .prompt_cache
            .as_ref()
            .and_then(|context| context.policy.query_source.as_deref())
    });
    query_source_category(source)
}

/// The Native main retry ledger applies only to the exact Claude request
/// routes represented by Host. Compatible Anthropic codecs and unrelated
/// providers retain their existing retry behavior.
fn is_native_main_anthropic_route(
    provider_id: &crate::ProviderId,
    protocol: crate::ProtocolFamily,
) -> bool {
    (provider_id == &crate::ProviderId::AnthropicFirstParty
        && protocol == crate::ProtocolFamily::AnthropicMessages)
        || (provider_id == &crate::ProviderId::BedrockClaude
            && protocol == crate::ProtocolFamily::BedrockClaude)
        || (provider_id == &crate::ProviderId::VertexClaude
            && protocol == crate::ProtocolFamily::VertexClaude)
        || (provider_id == &crate::ProviderId::FoundryClaude
            && protocol == crate::ProtocolFamily::FoundryClaude)
}

fn native_adaptive_provider_default(
    provider_id: &crate::ProviderId,
    protocol: crate::ProtocolFamily,
) -> Option<bool> {
    match (provider_id, protocol) {
        (crate::ProviderId::AnthropicFirstParty, crate::ProtocolFamily::AnthropicMessages)
        | (crate::ProviderId::FoundryClaude, crate::ProtocolFamily::FoundryClaude) => Some(true),
        (crate::ProviderId::BedrockClaude, crate::ProtocolFamily::BedrockClaude)
        | (crate::ProviderId::VertexClaude, crate::ProtocolFamily::VertexClaude) => Some(false),
        _ => None,
    }
}

fn prompt_cache_query_source(source: Option<&str>) -> PromptCacheQuerySource<'_> {
    source.map_or(
        PromptCacheQuerySource::Unspecified,
        PromptCacheQuerySource::Named,
    )
}

fn native_prompt_attribution(
    messages: &[lingxi_core::types::ConversationMessage],
    workload: Option<String>,
) -> lingxi_llm_client::providers::anthropic::system_prompt::NativePromptAttribution {
    use lingxi_llm_client::providers::anthropic::system_prompt::{
        NativePromptAttribution, PromptText,
    };

    let first = messages
        .iter()
        .find_map(|message| match message {
            lingxi_core::types::ConversationMessage::User {
                content,
                is_meta: false,
                ..
            } => Some(content),
            _ => None,
        })
        .and_then(|content| content.iter().find(|block| block.visible_text().is_some()));
    let first_user_text = first
        .map(|block| {
            let units = match block {
                lingxi_core::types::ContentBlock::Text { text, .. } => {
                    Some(text.encode_utf16().collect())
                }
                lingxi_core::types::ContentBlock::TextJsUtf16 {
                    utf16_code_units, ..
                } => Some(utf16_code_units.clone()),
                lingxi_core::types::ContentBlock::ProviderContent { protocol, value }
                    if protocol == "anthropic_messages"
                        && value.string_at("/type") == Some("text") =>
                {
                    value.string_units("/text")
                }
                _ => None,
            };
            match units {
                Some(units) => PromptText::from_utf16(units),
                None => PromptText::from_string(block.visible_text().unwrap_or_default()),
            }
        })
        .unwrap_or_else(|| PromptText::from_string(""));
    NativePromptAttribution {
        first_user_text,
        is_subagent: lingxi_core::host::session_flags::current_request_is_subagent(),
        workload,
        previous_request_id: None,
        prompt_id: None,
        turn_origin: None,
        turn_position: None,
    }
}

/// 429-attempt state held until the retry loop declares the error TERMINAL —
/// TS updates module state only in the terminal catch handler
/// (`extractQuotaStatusFromError`, claudeAiLimits.ts:487), never on retried
/// attempts. Promoted by [`ApiService::promote_pending_429`]; discarded
/// on drive-entry and on any subsequent success.
struct Pending429 {
    /// Forced-rejected limits snapshot (`from_429_error_headers`); `None`
    /// when the unified-header limits gate did not pass but raw windows did.
    info: Option<RateLimitInfo>,
    /// Raw per-window utilization from the SAME error headers, computed
    /// UNCONDITIONALLY (`extractRawUtilization`, ts:500 — independent of the
    /// limits gate).
    raw: RawUtilization,
}

#[derive(Default)]
struct PromptCacheOverageState {
    state: Mutex<PromptCacheOverageSnapshot>,
}

#[derive(Default)]
struct PromptCacheOverageSnapshot {
    account_epoch: u64,
    by_scope: std::collections::HashMap<crate::CredentialScope, PromptCacheOverageObservation>,
}

#[derive(Clone, Copy)]
struct PromptCacheOverageObservation {
    is_using_overage: bool,
    observed_at_ms: u128,
}

impl PromptCacheOverageState {
    fn account_epoch(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .account_epoch
    }

    fn reset_for_account_change(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.account_epoch = state.account_epoch.wrapping_add(1);
        state.by_scope.clear();
    }

    fn is_using_overage(&self, scope: &crate::CredentialScope, account_epoch: u64) -> bool {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.account_epoch != account_epoch {
            return false;
        }
        state
            .by_scope
            .get(scope)
            .is_some_and(|observation| observation.is_using_overage)
    }

    fn record(
        &self,
        scope: &crate::CredentialScope,
        account_epoch: u64,
        is_using_overage: bool,
        observed_at_ms: u128,
    ) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.account_epoch != account_epoch
            || state
                .by_scope
                .get(scope)
                .is_some_and(|previous| observed_at_ms < previous.observed_at_ms)
        {
            return false;
        }
        state.by_scope.insert(
            scope.clone(),
            PromptCacheOverageObservation {
                is_using_overage,
                observed_at_ms,
            },
        );
        true
    }
}

struct ApiServiceAccountObserver {
    fast_availability: Arc<crate::model::fast_admission::Availability>,
    prompt_cache_overage: Arc<PromptCacheOverageState>,
}

impl lingxi_core::host::auth::AccountChangeObserver for ApiServiceAccountObserver {
    fn account_changed(&self) {
        self.fast_availability.account_changed();
        self.prompt_cache_overage.reset_for_account_change();
    }
}

/// A previously-pinned cache_edits block plus the user-message index it must be
/// re-inserted at. Mirrors claude-code's `CachedMCPinnedEdits`
/// (`services/api/claude.ts:3057-3060`).
#[derive(Debug, Clone, Default)]
struct PinnedCacheEdits {
    /// Index into the request `messages` (the user message to splice into).
    user_message_index: usize,
    /// The cache_edits delete operations to re-insert at that position.
    edits: Vec<crate::CacheEdit>,
}

/// Cache-editing builder inputs — the `newCacheEdits` + `pinnedEdits` args of
/// claude-code's `addCacheBreakpoints`. Default is empty (no producer wired):
/// only the gate-armed `cache_reference`-on-tool_results pass runs by default.
#[derive(Debug, Clone, Default)]
struct CacheEditingInputs {
    /// New cache_edits delete ops to insert into the last user message and pin.
    new_edits: Vec<crate::CacheEdit>,
    /// Previously-pinned cache_edits to re-insert at their original positions.
    pinned: Vec<PinnedCacheEdits>,
}

fn parse_fallback_chain(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for model in raw.split(',').map(str::trim).filter(|m| !m.is_empty()) {
        if !out.iter().any(|existing| existing == model) {
            out.push(model.to_string());
        }
    }
    out
}

pub(crate) fn extra_body_object(
) -> Result<Option<lingxi_llm_client::protocol::JsonPayload>, LlmError> {
    extra_body_object_uncached()
        .map(lingxi_llm_client::providers::anthropic::request_policy::sanitize_extra_body)
        .transpose()
        .map_err(crate::upstream::error)
}

fn extra_body_object_uncached() -> Option<lingxi_llm_client::protocol::JsonPayload> {
    let Ok(t) = std::env::var("CLAUDE_CODE_EXTRA_BODY") else {
        return None;
    };
    if t.is_empty() {
        return None;
    }
    match lingxi_llm_client::protocol::JsonPayload::parse(t.strip_prefix('\u{FEFF}').unwrap_or(&t))
    {
        Ok(body) if body.is_root_object() => Some(body),
        Ok(_) => {
            tracing::error!(
                "CLAUDE_CODE_EXTRA_BODY env var must be a JSON object, but was given {t}"
            );
            None
        }
        Err(err) => {
            tracing::error!("Error parsing CLAUDE_CODE_EXTRA_BODY: {err}");
            None
        }
    }
}

fn extra_metadata_object() -> Option<serde_json::Map<String, serde_json::Value>> {
    extra_metadata_object_uncached()
}

fn extra_metadata_object_uncached() -> Option<serde_json::Map<String, serde_json::Value>> {
    let Ok(extra_str) = std::env::var("CLAUDE_CODE_EXTRA_METADATA") else {
        return None;
    };
    if extra_str.is_empty() {
        return None;
    }
    match serde_json::from_str::<serde_json::Value>(&extra_str) {
        Ok(serde_json::Value::Object(extra)) => Some(extra),
        _ => {
            tracing::error!(
                "CLAUDE_CODE_EXTRA_METADATA env var must be a JSON object, but was given {extra_str}"
            );
            None
        }
    }
}

struct DeepSeekWebOperation {
    client: lingxi_llm_client::providers::DeepSeekClient,
    options: lingxi_llm_client::RequestOptions,
    source: Arc<ModelRuntime>,
    profile: String,
    credential_revision: Option<u64>,
    coordinator: Option<crate::accounts::AttemptCoordinator>,
}

impl DeepSeekWebOperation {
    async fn settle<T>(&mut self, result: &Result<T, LlmError>) {
        let Some(coordinator) = self.coordinator.as_mut() else {
            return;
        };
        match result {
            Ok(_) => coordinator.succeeded().await,
            Err(error) => {
                if matches!(
                    error.classification_source(),
                    LlmError::Authentication { .. } | LlmError::OAuthRefreshDead
                ) && self
                    .source
                    .current_service_credential_revision(&self.profile)
                    .await
                    .ok()
                    != Some(self.credential_revision)
                {
                    return;
                }
                coordinator.set_rejected_credential_revision(self.credential_revision);
                let _ = coordinator.failed(error).await;
            }
        }
    }
}

impl ApiService {
    /// Publish the resolved provider gate without changing another live session.
    pub fn set_tool_search_enabled(&self, enabled: bool) {
        self.tool_search_enabled
            .store(enabled, std::sync::atomic::Ordering::Relaxed);
    }

    /// Sample Native's process-local MCTC and inline-tools gates for one
    /// logical request. Callers retain the result in the trusted request
    /// context so preparation, beta generation, and SDK encoding share it.
    pub fn native_tool_change_feature_gates(&self) -> (bool, bool) {
        let b6_disabled = crate::model::thinking_binding_controls::native_b6_disabled();
        let foamy_spring_enabled =
            ::telemetry::feature_flags::flag_bool("tengu_foamy_spring", true);
        let session_profile_active =
            std::env::var_os("CCR_SESSION_PROFILE").is_some_and(|value| !value.is_empty());
        let inline_tools_env = std::env::var_os(branding::INLINE_TOOLS_ENV)
            .map(|value| value.to_str().map(str::to_owned).unwrap_or_default());
        let brisk_meadow_enabled = if !b6_disabled
            && foamy_spring_enabled
            && !session_profile_active
            && inline_tools_env.is_none()
        {
            ::telemetry::feature_flags::flag_bool("tengu_brisk_meadow", false)
        } else {
            false
        };
        crate::model::betas::native_tool_change_feature_gates_for_inputs(
            b6_disabled,
            foamy_spring_enabled,
            session_profile_active,
            inline_tools_env.as_deref(),
            brisk_meadow_enabled,
        )
    }

    pub fn uses_deepseek_web(&self, model: &str, profile: Option<&str>) -> bool {
        self.client().deepseek_web_profile(model, profile).is_some()
    }

    async fn deepseek_web_client(
        &self,
        model: &str,
        profile: Option<&str>,
        operation: &'static str,
    ) -> Result<DeepSeekWebOperation, LlmError> {
        if self.scope_output_quota.is_some() {
            return Err(LlmError::UnsupportedCapability {
                capability: "independent web requests are disabled for output-limited scopes"
                    .into(),
            });
        }
        let started = tokio::time::Instant::now();
        let timeout = std::time::Duration::from_secs(60);
        // One operation owns one current directory, route and credential source.
        // The service lifetime can span account/catalog publications.
        let operation_client = self.client.account_call_snapshot().await?;
        let profile = operation_client
            .deepseek_web_profile(model, profile)
            .ok_or_else(|| LlmError::UnsupportedCapability {
                capability: "independent DeepSeek web APIs require a first-party route".into(),
            })?;
        let mut coordinator = operation_client.service_account_coordinator(&profile, operation)?;
        if let Some(coordinator) = coordinator.as_mut() {
            coordinator.retain_supported(|candidate| {
                (!profile.starts_with("account.") || candidate.profile_name == profile)
                    && operation_client
                        .deepseek_web_profile(model, Some(&candidate.profile_name))
                        .is_some()
            });
        }
        let profile = match coordinator.as_mut() {
            Some(coordinator) => {
                tokio::time::timeout(
                    timeout.saturating_sub(started.elapsed()),
                    coordinator.select(),
                )
                .await
                .map_err(|_| LlmError::TransportTimeout {
                    message: "DeepSeek web account deadline elapsed".into(),
                })??
                .profile_name
            }
            None => profile,
        };
        let services = operation_client
            .provider_services(
                lingxi_llm_client::protocol::Region::International,
                self.transport.clone(),
            )
            .map_err(|error| LlmError::InvalidRequest {
                message: error.to_string(),
            })?;
        let client = services
            .client()
            .provider::<lingxi_llm_client::providers::DeepSeekClient>(&profile)
            .map_err(|error| LlmError::InvalidRequest {
                message: error.to_string(),
            })?;
        let credential = tokio::time::timeout(
            timeout.saturating_sub(started.elapsed()),
            operation_client.service_credential_versioned(&profile),
        )
        .await
        .map_err(|_| LlmError::TransportTimeout {
            message: "DeepSeek web credential deadline elapsed".into(),
        })?;
        let (credential, credential_revision) = match credential {
            Ok(credential) => credential,
            Err(failure) => {
                let mut failed = DeepSeekWebOperation {
                    client,
                    options: Default::default(),
                    source: operation_client,
                    profile,
                    credential_revision: failure.credential_revision,
                    coordinator,
                };
                failed.settle::<()>(&Err(failure.error.clone())).await;
                return Err(failure.error);
            }
        };
        let options = lingxi_llm_client::RequestOptions {
            credential: Some(credential),
            total_timeout: Some(timeout.saturating_sub(started.elapsed())),
            ..Default::default()
        };
        Ok(DeepSeekWebOperation {
            client,
            options,
            source: operation_client,
            profile,
            credential_revision,
            coordinator,
        })
    }

    /// One independent request; retries and turn generation are not involved.
    pub async fn deepseek_search(
        &self,
        model: &str,
        profile: Option<&str>,
        request: &lingxi_llm_client::providers::deepseek::web::DeepSeekSearchRequest,
    ) -> Result<lingxi_llm_client::providers::deepseek::web::DeepSeekSearchResponse, LlmError> {
        request.validate().map_err(crate::upstream::error)?;
        let mut operation = self
            .deepseek_web_client(model, profile, "web/search")
            .await?;
        let result = operation
            .client
            .web()
            .search(request, &operation.options)
            .await
            .map_err(crate::upstream::error);
        operation.settle(&result).await;
        result
    }

    pub async fn deepseek_fetch(
        &self,
        model: &str,
        profile: Option<&str>,
        request: &lingxi_llm_client::providers::deepseek::web::DeepSeekFetchRequest,
    ) -> Result<lingxi_llm_client::providers::deepseek::web::DeepSeekFetchResponse, LlmError> {
        request.validate().map_err(crate::upstream::error)?;
        let mut operation = self
            .deepseek_web_client(model, profile, "web/fetch")
            .await?;
        let result = operation
            .client
            .web()
            .fetch(request, &operation.options)
            .await
            .map_err(crate::upstream::error);
        operation.settle(&result).await;
        result
    }

    pub fn hosted_search_route(
        &self,
        model: &str,
        profile: Option<&str>,
    ) -> Result<crate::ResolvedRoute, LlmError> {
        self.client().hosted_search_route(model, profile)
    }
    pub fn uses_codex_standalone_search(&self, model: &str, profile: Option<&str>) -> bool {
        self.client()
            .search_profile(model, profile)
            .is_some_and(lingxi_llm_client::providers::openai::codex_search::supports)
    }
    pub fn supports_hosted_search(&self, model: &str, profile: Option<&str>) -> bool {
        self.uses_deepseek_web(model, profile)
            || self.supports_hosted_search_config(model, profile, &Default::default())
    }
    pub fn supports_hosted_search_config(
        &self,
        model: &str,
        profile: Option<&str>,
        config: &lingxi_llm_client::protocol::WebSearchConfig,
    ) -> bool {
        if self.uses_deepseek_web(model, profile) {
            return config.max_uses.is_none();
        }
        let Ok(route) = self.hosted_search_route(model, profile) else {
            return false;
        };
        self.client()
            .search_profile(model, profile)
            .is_some_and(|profile| {
                lingxi_llm_client::hosted_search::supports_model_with_config(
                    profile,
                    &route.request_model,
                    config,
                )
            })
    }
    pub fn hosted_search_max_uses(&self, model: &str, profile: Option<&str>) -> Option<u32> {
        self.client()
            .search_profile(model, profile)
            .filter(|p| {
                p.extra
                    .get("web_search")
                    .and_then(serde_json::Value::as_str)
                    == Some("anthropic")
            })
            .map(|_| 8)
    }

    pub fn transport(&self) -> Arc<dyn Transport> {
        self.transport.clone()
    }
    /// Execute a canonical side-query request through the same host hooks and
    /// retry driver as the high-level side-query entry points.
    pub async fn execute_side_query_request(
        &self,
        mut request: LlmRequest,
    ) -> Result<HistoryResponse, LlmError> {
        request.stream = false;
        request.execution.isolated_query = true;
        request.execution.anthropic_request_kind = lingxi_llm_client::providers::anthropic::request_policy::AnthropicRequestKind::SideQuery;
        let control = resolve_retry_control_with_settings(
            &request.input.model,
            None,
            self.effective_subscriber().is_subscriber,
            &ResolveRetryEnv::from_process_env(),
            self.settings_max_retries,
        );
        self.drive_non_stream(request, control, DispatchHeaderState::AUXILIARY)
            .await
    }

    /// Classifier side queries own a retry budget independent of main turns.
    pub async fn execute_classifier_request(
        &self,
        mut request: LlmRequest,
        max_retries: u32,
    ) -> Result<HistoryResponse, LlmError> {
        request.stream = false;
        request.execution.isolated_query = true;
        request.execution.anthropic_request_kind = lingxi_llm_client::providers::anthropic::request_policy::AnthropicRequestKind::SideQuery;
        let mut control = resolve_retry_control_with_settings(
            &request.input.model,
            None,
            self.effective_subscriber().is_subscriber,
            &ResolveRetryEnv::from_process_env(),
            self.settings_max_retries,
        );
        control.max_retries = max_retries;
        self.drive_non_stream(request, control, DispatchHeaderState::AUXILIARY)
            .await
    }

    /// Classifier streams are accumulated privately, so a failed body may be
    /// replayed without exposing partial output. Headers and bodies share one
    /// retry ledger; reopening a stream never replenishes the query's budget.
    pub async fn execute_classifier_stream_request(
        &self,
        mut request: LlmRequest,
        max_retries: u32,
    ) -> Result<HistoryResponse, LlmError> {
        request.execution.isolated_query = true;
        request.execution.anthropic_request_kind = lingxi_llm_client::providers::anthropic::request_policy::AnthropicRequestKind::SideQuery;
        crate::anthropic_extra_body::capture(&mut request)?;
        let sub = self.effective_subscriber();
        let mut control = resolve_retry_control_with_settings(
            &request.input.model,
            None,
            sub.is_subscriber,
            &ResolveRetryEnv::from_process_env(),
            self.settings_max_retries,
        );
        control.max_retries = max_retries;
        let scope = ModelCallRetryScope::default().with_private_output();
        let mut state = RetryState {
            is_subscriber: sub.is_subscriber,
            is_enterprise: sub.is_enterprise,
            rate_limit_terminal: rate_limit_cannot_clear(
                request.profile.as_deref(),
                &request.input.model,
            ),
            ..RetryState::default()
        };
        let control = scope.configure(&control, &mut state);
        let thinking_budget = reasoning_budget(request.input.thinking.as_ref());
        scope
            .run(async {
                loop {
                    // The stream driver has already exhausted or declined
                    // header retries, including x-should-retry:false. Only a
                    // body failure needs the classifier's outer replay loop.
                    let stream = Box::pin(self.stream_request(request.clone())).await?;
                    let error = match crate::stream_accumulator::accumulate_stream_salvaging(stream)
                        .await
                    {
                        Ok(response) => return Ok(response),
                        Err((_, error)) => error,
                    };
                    match scope.next_step(&mut state, &control, &error, thinking_budget, None) {
                        DriveStep::RetryAfter(delay) => {
                            self.report_and_sleep_retry(&error, delay, &state, &control)
                                .await;
                        }
                        _ => return Err(error),
                    }
                }
            })
            .await
    }

    /// Execute Native model validation through the shared provider driver with
    /// a request-local Native repair policy.
    ///
    /// `request` supplies the selected route/profile plus the model-validation body
    /// (including its exact `model_source`, `Hi` user message, one-token cap, and
    /// ephemeral message breakpoint). The caller owns Native's outer 15-second
    /// Promise race. This method must not add a deadline or cancel the request: a
    /// late probe is allowed to finish and update the caller's validation cache.
    ///
    /// The request uses the shared route, credential, SDK codec, and transport.
    /// Ordinary retries, timeout retries, model fallback, inherited effort and
    /// connection failover are disabled by `ModelValidation`. The shared driver
    /// keeps only Native request-specific repairs: context-1m refusal,
    /// dispatch-header fallback, captured OAuth revocation, and a Foundry
    /// capability refusal when the cached observation changes the request body.
    pub async fn execute_model_validation_request(
        &self,
        mut request: LlmRequest,
    ) -> Result<HistoryResponse, LlmError> {
        if request.execution.model_attempt.is_some() {
            return Err(crate::model_attempt::missing_hooks_error());
        }

        request.stream = false;
        // This is an isolated utility query, not a turn. Clear session-derived
        // prompt/effort/identity sidecars while preserving the SDK ChatRequest
        // body supplied by the caller.
        request.execution = Default::default();
        request.execution.query_source = Some("model_validation".to_owned());
        request.execution.anthropic_request_kind =
            lingxi_llm_client::providers::anthropic::request_policy::AnthropicRequestKind::SideQuery;
        // Validation owns its minimal caller-supplied body. Pin an empty
        // capture so the common driver cannot inherit session environment.
        request.execution.anthropic_extra_body = Some(
            crate::anthropic_extra_body::CapturedAnthropicExtraBody::new(
                None,
                request.execution.anthropic_request_kind,
            )?,
        );

        let mut retry_control = RetryControl {
            primary_model: request.input.model.clone(),
            ..RetryControl::default()
        };
        retry_control.max_retries = 0;
        retry_control.fallback_model = None;
        retry_control.allow_fallback = false;
        retry_control.watchdog = false;
        self.drive_non_stream_seeded_with_chain(
            request,
            retry_control,
            0,
            &[],
            DispatchHeaderState::AUXILIARY,
            NonStreamDrivePolicy::ModelValidation,
        )
        .await
    }

    /// Stream a canonical request through the accounting-aware physical driver.
    pub async fn stream_request(
        &self,
        mut request: LlmRequest,
    ) -> Result<BoxStream<'static, Result<HistoryEvent, LlmError>>, LlmError> {
        request.stream = true;
        self.drive_stream(request).await
    }

    /// Stream a Host subagent request; its COGS label remains separate from
    /// the typed subagent role used by prompt-cache policy.
    #[allow(clippy::too_many_arguments)]
    pub async fn stream_with_attempt_opts(
        &self,
        model: &str,
        profile: Option<&str>,
        system: Option<&lingxi_core::types::utf16_json::Utf16JsonProjection>,
        messages: Vec<ConversationMessage>,
        tools: Vec<crate::ToolDeclaration>,
        forced_tool: Option<&str>,
        effort: Option<serde_json::Value>,
        max_tokens: Option<u32>,
        query_source_label: Option<&str>,
        model_attempt: Option<lingxi_core::host::ModelAttemptContext>,
    ) -> Result<BoxStream<'static, Result<HistoryEvent, LlmError>>, LlmError> {
        let system = system.map(native_custom_system_prompt_source).transpose()?;
        let mut request = self.build_request(
            model,
            profile,
            system.as_ref(),
            messages,
            tools,
            true,
            max_tokens,
            false,
            PromptCacheQuerySource::Subagent,
        )?;
        request.set_effort(effort)?;
        request.execution.query_source = query_source_label.map(str::to_string);
        request.execution.model_attempt = model_attempt;
        // Child tool choice belongs to this request, independently of a
        // shared service's main-loop structured-output configuration.
        request
            .set_tool_choice(forced_tool.map(|name| crate::ToolChoice::Tool { name: name.into() }));
        self.drive_stream(request).await
    }

    /// Stream a background memory fork through the existing request builder,
    /// retaining the parent's source vector and identity-keyed prefix metadata.
    /// Ordinary subagents continue to use `stream_with_attempt_opts`.
    pub async fn stream_memory_fork(
        &self,
        mut request: MessagesCreateRequest,
        fallback_system: Option<lingxi_core::types::utf16_json::Utf16JsonProjection>,
        effort: Option<serde_json::Value>,
        forced_tool: Option<String>,
    ) -> Result<BoxStream<'static, Result<HistoryEvent, LlmError>>, LlmError> {
        if request.system.is_none() {
            request.system = fallback_system
                .as_ref()
                .map(native_custom_system_prompt_source)
                .transpose()?;
        }
        let (mut request, _) = crate::computer::without_computer_request(|| {
            self.build_main_message_request(request, true)
        })?;
        request.set_effort(effort)?;
        request.set_tool_choice(forced_tool.map(|name| crate::ToolChoice::Tool { name }));
        self.drive_stream(request).await
    }
    /// Install the host's registered-attempt authority after composition.
    /// Ordinary requests without context never invoke this hook.
    pub fn set_model_attempt_hooks(&self, hooks: Arc<dyn crate::ModelAttemptHooks>) {
        let retired = self
            .model_attempt_hooks
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .replace(hooks);
        drop(retired);
    }

    /// Retire host authority after the host has drained all producers and
    /// receipts. Registered requests then fail closed; ordinary requests are
    /// unchanged. Other service owners must not extend a closed session lease.
    pub fn clear_model_attempt_hooks(&self) {
        let retired = self
            .model_attempt_hooks
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        // Host destructors can release their own graphs or reenter the service.
        // Never run them under the service's hook lock.
        drop(retired);
    }

    /// Attach a live session owner for calls that begin outside a scoped turn.
    /// The callback is queried per logical request and must not retain the
    /// service or orchestrator strongly.
    pub fn set_request_session_id_source(&self, source: RequestSessionIdSource) {
        *self
            .request_session_id_source
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(source);
    }

    async fn capture_request_session_id(&self, request: &mut LlmRequest) {
        if request.execution.request_session_id.is_none() {
            if request.execution.model_attempt.is_some() {
                request.execution.request_session_id = request
                    .execution
                    .model_attempt
                    .as_ref()
                    .and_then(|context| {
                        self.model_attempt_hooks
                            .read()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .as_ref()
                            .and_then(|hooks| hooks.request_session_id(context))
                    })
                    .map(|session_id| session_id.as_uuid().to_string());
            } else if let Some(session_id) =
                lingxi_core::host::session_flags::current_request_session_id()
            {
                request.execution.request_session_id = Some(session_id.as_uuid().to_string());
            } else if !lingxi_core::host::session_flags::current_request_is_subagent() {
                let source = self
                    .request_session_id_source
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                if let Some(source) = source {
                    request.execution.request_session_id = source().await;
                }
            }
        }

        let (Some(session_id), Some(request_metadata)) = (
            request.execution.request_session_id.as_deref(),
            self.request_metadata.as_ref(),
        ) else {
            return;
        };
        if request.input.metadata.string_at("/user_id").as_deref()
            != Some(request_metadata.user_id.as_str())
        {
            return;
        }
        let Ok(identity) =
            lingxi_llm_client::protocol::JsonPayload::parse(&request_metadata.user_id)
        else {
            return;
        };
        if !identity.is_root_object() {
            return;
        }
        let session_source = lingxi_llm_client::protocol::JsonPayload::string(session_id);
        let Ok(identity) = identity.with_object_field("session_id", &session_source) else {
            return;
        };
        let user_id = lingxi_llm_client::protocol::JsonPayload::string(identity.as_json_source());
        if let Ok(metadata) = request
            .input
            .metadata
            .with_object_field("user_id", &user_id)
        {
            request.input.metadata = metadata;
        }
    }

    async fn begin_model_attempt(
        &self,
        request: &LlmRequest,
        prepared: &crate::PreparedLlmCall,
    ) -> Result<crate::model_attempt::WireAttempt, LlmError> {
        let Some(context) = request.execution.model_attempt.as_ref() else {
            return Ok(
                crate::model_attempt::WireAttempt::new(None).with_classifier(request, prepared)
            );
        };
        let hooks = self
            .model_attempt_hooks
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .ok_or_else(crate::model_attempt::missing_hooks_error)?;
        let lease = hooks
            .begin(context, request, prepared)
            .await
            .map_err(crate::model_attempt::accounting_error)?;
        Ok(crate::model_attempt::WireAttempt::new(Some(lease)).with_classifier(request, prepared))
    }
    /// Prompt routing uses the exact request-local catalog, without credential lookup.
    pub fn prompt_target(
        &self,
        model: &str,
        profile: Option<&str>,
        mode: lingxi_core::host::session_context::ConversationMode,
    ) -> Result<lingxi_core::host::prompt_policy::PromptTarget, LlmError> {
        self.client().prompt_target(model, profile, mode)
    }

    /// Protocol selected for the model's canonical request and history adapter.
    pub fn protocol_for_model(
        &self,
        model: &str,
        profile: Option<&str>,
    ) -> Result<crate::ProtocolFamily, LlmError> {
        self.client().protocol_for_model(model, profile)
    }

    /// Reasoning controls follow the selected route's canonical provider and
    /// wire protocol, independently of its user-defined connection label.
    pub fn reasoning_provider_for_model(
        &self,
        model: &str,
        profile: Option<&str>,
    ) -> Option<String> {
        let client = self.client();
        let target = client
            .prompt_target(
                model,
                profile,
                lingxi_core::host::session_context::ConversationMode::Code,
            )
            .ok()?;
        let protocol = client.protocol_for_model(model, profile).ok()?;
        use crate::ProtocolFamily;
        Some(match protocol {
            ProtocolFamily::AnthropicMessages
            | ProtocolFamily::BedrockClaude
            | ProtocolFamily::VertexClaude
            | ProtocolFamily::FoundryClaude => "anthropic".to_owned(),
            ProtocolFamily::OpenAiResponses | ProtocolFamily::AzureOpenAi => "openai".to_owned(),
            ProtocolFamily::GeminiGenerateContent
            | ProtocolFamily::GeminiInteractions
            | ProtocolFamily::VertexGemini => "gemini".to_owned(),
            ProtocolFamily::OpenAiChat => target.provider_id,
        })
    }

    /// Account epoch used to fence model-validation probes. This is the
    /// existing account observer generation, so token refreshes within the
    /// same account do not invalidate a probe or its cache.
    pub fn model_validation_account_generation(&self) -> u64 {
        self.fast_availability.generation()
    }

    /// Native process-wide ANTHROPIC_CUSTOM_MODEL_OPTION source, kept as UTF-16 units.
    pub fn model_validation_custom_model_option(&self) -> Option<Vec<u16>> {
        std::env::var("ANTHROPIC_CUSTOM_MODEL_OPTION")
            .ok()
            .map(|value| value.encode_utf16().collect())
    }

    /// Native YKe semantics for the current Foundry deployment. An unobserved
    /// deployment or feature is allowed; only an explicit unsupported feature
    /// observation makes the result false. Non-Foundry routes have no answer.
    pub fn foundry_tool_search_supported(
        &self,
        model: &str,
        profile: Option<&str>,
        model_source_units: Option<&[u16]>,
    ) -> Option<bool> {
        let fallback_units;
        let model_units = match model_source_units {
            Some(units) => units,
            None => {
                fallback_units = model.encode_utf16().collect::<Vec<_>>();
                &fallback_units
            }
        };
        let key = self.foundry_deployment_key(model, profile, model_units)?;
        let capabilities = self
            .foundry_capabilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let unsupported = capabilities.get(&key);
        Some(!unsupported.is_some_and(|observed| {
            observed.contains("tool_search_server") || observed.contains("tool_search")
        }))
    }

    fn foundry_deployment_key(
        &self,
        model: &str,
        profile: Option<&str>,
        model_source_units: &[u16],
    ) -> Option<FoundryDeploymentKey> {
        if self.client().protocol_for_model(model, profile).ok()?
            != crate::ProtocolFamily::FoundryClaude
        {
            return None;
        }
        let route = self.client().resolve_media_route(model, profile).ok()?.main;
        if route.provider_id != crate::ProviderId::FoundryClaude {
            return None;
        }
        let client = self.client();
        let selected_profile = client.search_profile(model, Some(&route.profile_name))?;
        Some(FoundryDeploymentKey {
            endpoint: native_foundry_deployment_endpoint(&selected_profile.base_url),
            model: native_foundry_model_key(model_source_units),
        })
    }

    fn strip_cached_foundry_tool_features(
        &self,
        request: &mut LlmRequest,
        model_source_units: &[u16],
    ) -> bool {
        let Some(key) = self.foundry_deployment_key(
            &request.input.model,
            request.profile.as_deref(),
            model_source_units,
        ) else {
            return false;
        };
        let unsupported = self
            .foundry_capabilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .cloned();
        let Some(unsupported) = unsupported else {
            return false;
        };
        let mut changed = false;
        let search_unsupported =
            unsupported.contains("tool_search_server") || unsupported.contains("tool_search");
        if search_unsupported {
            let mut retained = Vec::with_capacity(request.input.tools.len());
            for mut tool in request.input.tools.drain(..) {
                if tool.defer_loading {
                    if native_deferred_tool_placeholder_matches(&tool) {
                        changed = true;
                        continue;
                    }
                    tool.defer_loading = false;
                    changed = true;
                }
                retained.push(tool);
            }
            request.input.tools = retained;
        }
        if unsupported.contains("structured_outputs") {
            for tool in &mut request.input.tools {
                if tool.strict {
                    tool.strict = false;
                    changed = true;
                }
            }
        }
        changed
    }

    fn record_foundry_capability_observation(
        &self,
        model: &str,
        model_source_units: &[u16],
        profile_name: &str,
        protocol: crate::ProtocolFamily,
        provider_id: &crate::ProviderId,
        status: u16,
        body: &lingxi_llm_client::protocol::JsonPayload,
        provider_message: Option<&str>,
    ) -> Option<Vec<String>> {
        if protocol != crate::ProtocolFamily::FoundryClaude
            || provider_id != &crate::ProviderId::FoundryClaude
            || status != 400
        {
            return None;
        }
        let Some(key) = self.foundry_deployment_key(model, Some(profile_name), model_source_units)
        else {
            return None;
        };
        // Native UNn first reads `error.error.message`, then falls back to the
        // provider error's message. The raw SDK body maps to the first shape;
        // `/message` is the source-body counterpart of the fallback.
        let message = body
            .string_at("/error/message")
            .or_else(|| provider_message.map(str::to_owned))?;
        let features = foundry_unsupported_feature_names(&message)?;
        self.foundry_capabilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(key)
            .or_default()
            .extend(features.iter().cloned());
        Some(features)
    }

    /// Native `hQ` decision for placing a model-facing system attachment
    /// before the closing line on this model/profile route. `Ta` lazily
    /// memoizes the `TF` result per host and raw model string. This service
    /// keeps the same raw-key behavior within each resolved Anthropic-family
    /// profile so one provider's route cannot poison another provider's result.
    pub fn supports_native_mid_conversation_system(
        &self,
        model: &str,
        profile: Option<&str>,
    ) -> bool {
        let Ok(protocol) = self.protocol_for_model(model, profile) else {
            return false;
        };
        if !Self::is_anthropic_family_protocol(&protocol) {
            return false;
        }
        let Ok(route) = self.client().resolve_media_route(model, profile) else {
            return false;
        };
        let cache_key = (
            route.main.provider_id.clone(),
            route.main.profile_name.clone(),
            model.to_owned(),
        );
        let mut cache = self
            .native_mid_conversation_system_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(supported) = cache.get(&cache_key) {
            return *supported;
        }
        let supported = crate::model::betas::native_mid_conversation_system_supported(
            model,
            &route.main.request_model,
            Self::native_model_option_overrides_allowed(&route.main.provider_id),
        );
        cache.insert(cache_key, supported);
        supported
    }

    /// Native `mSe(model)` decision after the provider-family and `hQ(model)`
    /// gates. A resolved but ineligible route returns `Some(false)`; `None`
    /// means this service cannot resolve the requested model/profile.
    pub fn native_mid_conversation_tool_change_supported(
        &self,
        model: &str,
        profile: Option<&str>,
    ) -> Option<bool> {
        let protocol = self.protocol_for_model(model, profile).ok()?;
        let route = self.client().resolve_media_route(model, profile).ok()?.main;
        let route_admitted = match protocol {
            crate::ProtocolFamily::AnthropicMessages => {
                route.provider_id == crate::ProviderId::AnthropicFirstParty
            }
            crate::ProtocolFamily::FoundryClaude => true,
            _ => false,
        };
        if !route_admitted || !self.supports_native_mid_conversation_system(model, profile) {
            return Some(false);
        }

        let provider_route =
            serde_json::to_string(&(protocol, &route.provider_id, &route.profile_name))
                .expect("resolved protocol route identity is serializable");
        let unsupported_identity =
            lingxi_llm_client::providers::anthropic::beta_repair::ModelUnsupportedIdentity::new(
                provider_route,
                self.fast_rejection_identity(&route.request_model),
            );
        let model_unsupported =
            lingxi_llm_client::providers::anthropic::beta_repair::ModelUnsupportedBetaRejections::for_process()
                .rejected(
                    &unsupported_identity,
                    lingxi_llm_client::providers::anthropic::beta_repair::Beta::MidConversationToolChanges,
                );
        Some(
            crate::model::betas::native_mid_conversation_tool_change_supported(
                &self.fast_rejection_identity(&route.request_model),
                model_unsupported,
            ),
        )
    }

    fn native_model_option_overrides_allowed(provider_id: &crate::ProviderId) -> bool {
        match provider_id {
            crate::ProviderId::AnthropicFirstParty => false,
            crate::ProviderId::OpenAICompatible { name } | crate::ProviderId::Custom { name } => {
                !matches!(
                    name.to_ascii_lowercase().as_str(),
                    "gateway" | "anthropicaws" | "anthropicgooglecloud"
                )
            }
            crate::ProviderId::OpenAI
            | crate::ProviderId::Gemini
            | crate::ProviderId::VertexGemini
            | crate::ProviderId::VertexClaude
            | crate::ProviderId::BedrockClaude
            | crate::ProviderId::FoundryClaude
            | crate::ProviderId::AzureOpenAI => true,
        }
    }

    /// Return a cached Native per-model environment capability for a request.
    /// The cache key includes the selected route and feature, matching QTe's
    /// model-plus-capability cache without allowing multi-provider routes in
    /// Harness to share observations.
    pub fn native_model_option_capability_for_request(
        &self,
        request: &LlmRequest,
        capability: &str,
    ) -> Result<Option<bool>, LlmError> {
        let route = self
            .client()
            .resolve_media_route(&request.input.model, request.profile.as_deref())?
            .main;
        let protocol = self
            .client()
            .protocol_for_model(&request.input.model, Some(&route.profile_name))?;
        if !is_native_main_anthropic_route(&route.provider_id, protocol) {
            return Ok(None);
        }
        Ok(self.native_model_option_capability_for_route(
            request,
            &route.provider_id,
            protocol,
            &route.profile_name,
            capability,
        ))
    }

    /// Read Native's sticky requestLatches.thinkingResumptionRefused value.
    /// The latch starts false and only transitions to true from the SDK's
    /// exact `thinking_resumption_beta_refused` fact.
    pub fn native_thinking_resumption_refused(&self) -> bool {
        self.native_thinking_resumption_refused.is_refused()
    }

    fn observe_native_thinking_resumption_refusal(&self, error: &LlmError) {
        self.native_thinking_resumption_refused.observe(error);
    }

    fn native_model_option_capability_for_route(
        &self,
        request: &LlmRequest,
        provider_id: &crate::ProviderId,
        protocol: crate::ProtocolFamily,
        profile_name: &str,
        capability: &str,
    ) -> Option<bool> {
        let raw_model = native_request_model_name_for_option_lookup(request)?;
        let mut key = Self::native_thinking_type_key(request, provider_id, protocol, profile_name);
        // Native QTe lowercases the model component before joining it with the
        // feature name. Keep that model behavior while partitioning by the
        // route identity that Harness must preserve across providers.
        key.logical_model_utf16 = raw_model.to_lowercase().encode_utf16().collect();
        let cache_key = (key, capability.to_ascii_lowercase());
        let mut cache = self
            .native_model_option_capabilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *cache.entry(cache_key).or_insert_with(|| {
            crate::model::betas::native_model_option_capability_from_process_env(
                &raw_model,
                Self::native_model_option_overrides_allowed(provider_id),
                capability,
            )
        })
    }

    /// A bounded increase based on complete usage and a documented total-token
    /// contract. Unknown accounting never becomes a guessed retry budget.
    pub fn next_output_budget(
        &self,
        model: &str,
        profile: Option<&str>,
        usage: &crate::ExecutionUsage,
    ) -> Result<Option<u32>, LlmError> {
        if std::env::var("LINGXI_MAX_OUTPUT_TOKENS")
            .ok()
            .is_some_and(|raw| {
                let n = lingxi_core::host::env::parse_int_env(&raw);
                !n.is_nan() && n > 0.0
            })
        {
            return Ok(None);
        }
        if usage.report.complete().is_none() {
            return Ok(None);
        }
        let provider_metadata = usage
            .provider_metadata
            .payload_at("/stream")
            .unwrap_or_else(|| usage.provider_metadata.clone());
        let observed_profile = provider_metadata.string_at("/llm_client/executed_profile");
        let route = self.client().resolve_media_route(model, profile)?.main;
        let profiles = self.client().provider_service_profiles();
        let Some(connection) = profiles
            .iter()
            .find(|p| p.profile_name == route.profile_name)
        else {
            return Ok(None);
        };
        if observed_profile.is_some_and(|actual| actual != route.profile_name) {
            return Ok(None);
        }
        let observation = provider_metadata.payload_at("/llm_client/output_budget");
        // A request budget is recoverable after confirmed output exhaustion.
        // The SDK bounds growth by this route's model and remaining context;
        // administrative LINGXI_MAX_OUTPUT_TOKENS remains a hard ceiling.
        let issued = observation
            .as_ref()
            .and_then(|value| json_payload_u64_at(value, "/value"))
            .or_else(|| {
                observation
                    .as_ref()
                    .and_then(|value| json_payload_u64_at(value, "/provider_default"))
            });

        let Some(selected) = connection.models.iter().find(|row| {
            row.request_model == route.request_model
                && row.display_model == route.display_model
                && row.billing_model == route.pricing_model.billing_model
        }) else {
            return Ok(None);
        };
        let context = lingxi_llm_client::CodecContext::for_model(
            connection,
            selected,
            lingxi_llm_client::RequestMode::Complete,
        );
        let effective_context = selected.metadata.context_window_tokens;
        Ok(lingxi_llm_client::client::recovery_output_budget(
            context.profile(),
            &route.request_model,
            &usage.report,
            issued,
            effective_context,
        ))
    }

    /// Resolve the selected connection's context policy; no bare-name capacity cache.
    pub fn resolve_context(
        &self,
        model: &str,
        profile: Option<&str>,
    ) -> Result<crate::ResolvedContext, LlmError> {
        self.resolve_context_for(
            model,
            profile,
            &lingxi_llm_client::client::context::ContextRequest {
                thinking: self
                    .thinking()
                    .ok()
                    .map(|t| t != crate::model::thinking::ThinkingConfig::Disabled),
                ..Default::default()
            },
            None,
            None,
        )
    }

    fn resolve_context_for(
        &self,
        model: &str,
        profile: Option<&str>,
        context_request: &lingxi_llm_client::client::context::ContextRequest,
        output_tokens: Option<u32>,
        service_tier: Option<lingxi_llm_client::protocol::ServiceTier>,
    ) -> Result<crate::ResolvedContext, LlmError> {
        let route = self.client().resolve_media_route(model, profile)?.main;
        let profiles = self.client().provider_service_profiles();
        let connection = profiles
            .iter()
            .find(|p| p.profile_name == route.profile_name)
            .ok_or_else(|| LlmError::InvalidRequest {
                message: "context route profile is missing".into(),
            })?;
        let selected = connection
            .models
            .iter()
            .find(|m| {
                m.request_model == route.request_model
                    && m.display_model == route.display_model
                    && m.billing_model == route.pricing_model.billing_model
            })
            .ok_or_else(|| LlmError::InvalidRequest {
                message: "context route model is missing".into(),
            })?;
        let codec = lingxi_llm_client::CodecContext::for_model(
            connection,
            selected,
            lingxi_llm_client::RequestMode::Complete,
        );
        let output = lingxi_llm_client::client::resolve_output_budget(
            codec.profile(),
            &selected.request_model,
            output_tokens,
        )
        .ok()
        .and_then(|budget| budget.value);
        lingxi_llm_client::client::context::resolve_context(
            connection,
            selected,
            context_request,
            output,
            &lingxi_llm_client::protocol::PricingContext {
                service_tier,
                unix_seconds: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .ok()
                    .map(|d| d.as_secs()),
                ..Default::default()
            },
        )
        .map_err(|e| LlmError::InvalidRequest {
            message: e.to_string(),
        })
    }

    /// Estimate selected-route input without credentials or transport. Host
    /// preflight callers must use the same schema/replay projection as generation.
    pub fn estimate_input_tokens(&self, request: &LlmRequest) -> Result<u64, LlmError> {
        self.client().estimate_input_tokens_for_route(request)
    }

    /// Check each physical route before generation. Only a provider count may
    /// produce ContextOverflow; approximations can enforce an application soft
    /// budget but are explicitly identified as estimates in that local error.
    async fn ensure_context_fit(&self, request: &LlmRequest) -> Result<(), LlmError> {
        use lingxi_llm_client::protocol::{ContextPolicy, ThinkingMode};
        // An opaque/overridden native model source may not have a catalog row.
        // Do not borrow the route selector's limits for another wire identity.
        if let Some(source) = request.input.model_source.as_ref() {
            if source.string_at("").as_deref() != Some(request.input.model.as_str()) {
                return Ok(());
            }
        }
        let context = self.resolve_context_for(
            &request.input.model,
            request.profile.as_deref(),
            &lingxi_llm_client::client::context::ContextRequest {
                policy: (request.execution.query_source.as_deref() == Some("compaction"))
                    .then_some(ContextPolicy::Long),
                thinking: request
                    .input
                    .thinking
                    .as_ref()
                    .map(|t| t.mode != Some(ThinkingMode::Disabled)),
                ..Default::default()
            },
            request.input.max_tokens,
            request.input.service_tier,
        )?;
        let Some(budget) = context.effective_input_budget else {
            return Ok(());
        };
        let estimate = self.client().estimate_input_tokens_for_route(request)?;
        if estimate < budget.saturating_sub(13_000.min(budget / 10)) {
            return Ok(());
        }
        let mut counted = request.clone();
        counted.profile = Some(context.profile_name.clone());
        let exact = crate::model::count_tokens::try_count_tokens_exact(
            self.client().as_ref(),
            self.transport.clone(),
            &counted,
        )
        .await?;
        crate::model::context_admission::check(&context, estimate, exact)
    }

    pub fn resolve_media_route(
        &self,
        model: &str,
        profile: Option<&str>,
    ) -> Result<MediaRoute, LlmError> {
        self.client().resolve_media_route(model, profile)
    }

    /// Redacted source from the selected route's host credential resolver.
    pub async fn credential_source(
        &self,
        model: &str,
        profile: Option<&str>,
    ) -> Result<crate::CredentialSource, LlmError> {
        self.client().credential_source(model, profile).await
    }

    /// Resolve classifier model gates while fencing credential reads against
    /// the same host account generation used by prompt-cache preparation.
    pub async fn classifier_model_route_facts(
        &self,
        model: &str,
        profile: Option<&str>,
    ) -> Result<crate::model::classifier_model_policy::ClassifierModelRouteFacts, LlmError> {
        for _ in 0..2 {
            let epoch = self.prompt_cache_overage.account_epoch();
            let mut facts = self
                .client()
                .classifier_model_route_facts(model, profile)
                .await?;
            let assume_first_party_base_url = self
                .native_system_prefix
                .as_ref()
                .is_some_and(|prefix| prefix.assume_first_party_base_url);
            apply_native_first_party_base_url_assumption(&mut facts, assume_first_party_base_url);
            if epoch == self.prompt_cache_overage.account_epoch() {
                return Ok(facts);
            }
        }
        Err(LlmError::Authentication {
            message: "account changed while resolving classifier model route".into(),
        })
    }

    /// Native first-party route identity, without credential or network work.
    pub fn is_first_party_route(
        &self,
        model: &str,
        profile: Option<&str>,
    ) -> Result<bool, LlmError> {
        self.client().is_first_party_route(model, profile)
    }

    fn apply_side_query_thinking(
        &self,
        req: &mut LlmRequest,
        model: &str,
        thinking: Option<crate::model::thinking::ThinkingConfig>,
        temperature: Option<f32>,
    ) {
        use crate::model::thinking::{model_sends_temperature, session_thinking_active};

        let has_thinking = thinking.is_some_and(session_thinking_active);
        req.execution.automatic_thinking_budget = matches!(
            thinking,
            Some(crate::model::thinking::ThinkingConfig::Adaptive)
        );
        req.execution.side_thinking_disabled = matches!(
            thinking,
            Some(crate::model::thinking::ThinkingConfig::Disabled)
        );
        req.set_reasoning(thinking.and_then(|thinking| {
            crate::model::thinking::reasoning_for_request(
                thinking,
                model,
                if req.execution.automatic_thinking_budget {
                    None
                } else {
                    req.input.max_tokens
                },
            )
        }));
        if req.execution.side_thinking_disabled {
            // `reasoning_for_request(Disabled)` intentionally returns None
            // for non-Claude models. Keep the explicit off intent in the SDK
            // request anyway: codecs use it to distinguish “thinking is off”
            // from “the caller did not specify a thinking mode”. In
            // particular, DeepSeek rejects forced tool choice while thinking
            // is on, but accepts it when the request explicitly disables
            // thinking.
            req.input.thinking = Some(lingxi_llm_client::protocol::ThinkingConfig {
                mode: Some(lingxi_llm_client::protocol::ThinkingMode::Disabled),
                ..Default::default()
            });
        }
        req.input.temperature = temperature.or_else(|| {
            if thinking.is_some()
                && !has_thinking
                && model_sends_temperature(model)
                && !matches!(
                    thinking,
                    Some(crate::model::thinking::ThinkingConfig::Automatic)
                )
            {
                Some(1.0)
            } else {
                None
            }
        });
    }

    /// Construct the service.  Called by Task 10 host constructors.
    ///
    /// `version` is the build version string embedded in the User-Agent header.
    ///
    /// `estimator` — when `Some`, a successful response decode populates
    /// `HistoryResponse.cost` via the llm-runtime `CostEstimator`.  Pass
    /// `None` to leave ordinary cost estimation disabled. Registered attempts
    /// always retain a frozen quote for their host accounting hooks.
    #[must_use]
    pub fn new(
        client: Arc<ModelRuntime>,
        transport: Arc<dyn Transport>,
        subscriber: SubscriberState,
        ua: UserAgentEnv,
        version: impl Into<String>,
        analytics: Option<Arc<::telemetry::AnalyticsBus>>,
        fallback_model: Option<String>,
    ) -> Self {
        Self::new_with_estimator(
            client,
            transport,
            subscriber,
            ua,
            version,
            analytics,
            fallback_model,
            None,
        )
    }

    /// Construct the service with an explicit cost estimator.
    ///
    /// Hosts that have the `cost::PricingCatalog` available (desktop + mobile)
    /// call this instead of [`Self::new`] to get live `HistoryResponse.cost` values.
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn new_with_estimator(
        client: Arc<ModelRuntime>,
        transport: Arc<dyn Transport>,
        subscriber: SubscriberState,
        ua: UserAgentEnv,
        version: impl Into<String>,
        analytics: Option<Arc<::telemetry::AnalyticsBus>>,
        fallback_model: Option<String>,
        estimator: Option<Arc<CostEstimator>>,
    ) -> Self {
        Self::new_with_routing(
            client,
            transport,
            subscriber,
            ua,
            version,
            analytics,
            fallback_model,
            estimator,
            std::collections::BTreeMap::new(),
            None,
            None,
        )
    }

    /// Construct the service with routing overrides from `routing.fallback` /
    /// `routing.retry` settings.
    ///
    /// ## Constructor choice
    ///
    /// Hosts that parse `routing` settings call this after
    /// `parse_routing_overrides`; the older [`Self::new`] and
    /// [`Self::new_with_estimator`] paths delegate here with empty overrides so
    /// they continue to compile unchanged.
    ///
    /// ## Fallback precedence (per-request)
    ///
    /// Per-model `fallback_overrides` entry for the request's display model **wins**
    /// over the global `fallback_model` field.  When neither is set, no fallback
    /// is configured.
    ///
    /// ## Retry precedence
    ///
    /// `LINGXI_MAX_RETRIES` env > `settings_max_retries` > `DEFAULT_MAX_RETRIES` (10).
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn new_with_routing(
        client: Arc<ModelRuntime>,
        transport: Arc<dyn Transport>,
        subscriber: SubscriberState,
        ua: UserAgentEnv,
        version: impl Into<String>,
        analytics: Option<Arc<::telemetry::AnalyticsBus>>,
        fallback_model: Option<String>,
        estimator: Option<Arc<CostEstimator>>,
        fallback_overrides: std::collections::BTreeMap<String, Vec<String>>,
        settings_max_retries: Option<u32>,
        settings_backoff_ms: Option<u64>,
    ) -> Self {
        let models = client.available_models();
        // Build alias→display map once so configured model fallback can
        // normalize an alias request to the display model before looking up
        // per-model fallback overrides (whose keys are display-normalized).
        let mut alias_to_display = std::collections::BTreeMap::new();
        for m in &models {
            for alias in &m.aliases {
                alias_to_display.insert(alias.clone(), m.display_model.clone());
            }
            // Map display_model → itself so the lookup is always correct
            // whether the caller used the canonical name or an alias.
            alias_to_display.insert(m.display_model.clone(), m.display_model.clone());
        }
        let fallback_models = fallback_model
            .as_deref()
            .map(parse_fallback_chain)
            .unwrap_or_default();
        let fast_availability = Arc::new(crate::model::fast_admission::Availability::default());
        let prompt_cache_overage = Arc::new(PromptCacheOverageState::default());
        let account_change_observer = Arc::new(ApiServiceAccountObserver {
            fast_availability: fast_availability.clone(),
            prompt_cache_overage: prompt_cache_overage.clone(),
        });
        Self {
            tool_search_enabled: std::sync::atomic::AtomicBool::new(false),
            account_routing_reporter: RwLock::new(None),
            fast_policy: Arc::new(|| Ok(crate::model::fast_admission::Policy::default())),
            scope_output_quota: None,
            fast_availability,
            account_change_observer: account_change_observer.clone(),
            account_change_observer_keepalive: vec![account_change_observer],
            client,
            model_attempt_hooks: RwLock::new(None),
            request_session_id_source: RwLock::new(None),
            effort_settings_source: None,
            inherited_effort_settings: None,
            prompt_cache_ttl_settings_source: None,
            effort_table_options: Default::default(),
            session_effort: RwLock::new(Default::default()),
            transport,
            subscriber,
            subscription: None,
            retry_reporter: None,
            forced_tool_choice: None,
            thinking: RwLock::new(crate::model::thinking_state::ThinkingState::default()),
            native_thinking_type_overrides: Mutex::new(Default::default()),
            native_model_option_capabilities: Mutex::new(Default::default()),
            native_thinking_resumption_refused: Arc::new(Default::default()),
            request_metadata: None,
            cache_editing_inputs: CacheEditingInputs::default(),
            ua,
            version: version.into(),
            anthropic_client_metadata: None,
            native_anthropic_api_base_url: None,
            anthropic_compatible_version: None,
            native_thinking_display: None,
            native_system_prefix: None,
            analytics,
            fallback_models,
            custom_cli_betas: Vec::new(),
            interactive_session: None,
            fallback_overrides,
            alias_to_display,
            settings_max_retries,
            settings_backoff_ms,
            native_mid_conversation_system_cache: Mutex::new(Default::default()),
            estimator,
            last_rate_limit: Mutex::new(None),
            prompt_cache_overage,
            last_request_id: Mutex::new(None),
            last_retry_count: Mutex::new(0),
            thinking_recovery: crate::thinking_scope::ThinkingRecoveryScope::default(),
            last_raw_utilization: Mutex::new(None),
            last_429_message: Mutex::new(None),
            pending_429: Mutex::new(None),
            pending_near_limit_wrap_up_hint: Mutex::new(false),
            near_limit_wrap_up_window_key: Mutex::new(None),
            aws_auth: None,
            last_rate_limit_record_ts_ms: Mutex::new(None),
            foundry_capabilities: Mutex::new(Default::default()),
            stream_idle_timeout_override: None,
            stream_first_byte_timeout_override: None,
            responses_ws_session: Arc::new(Mutex::new(ConversationSlot {
                generation: 0,
                session: Some(Default::default()),
            })),
            history_projection_cache: Mutex::default(),
            side_sessions: Arc::default(),
        }
    }

    /// Fork a conversation adapter over the ready route/transport recipe.
    /// Request IDs, retries, thinking recovery, websocket sessions, cache
    /// overage and effort storage are newly allocated for this child.
    #[must_use]
    pub fn fork_independent(&self) -> Self {
        let mut child = Self::new_with_routing(
            self.client.clone(),
            self.transport.clone(),
            self.subscriber,
            self.ua.clone(),
            self.version.clone(),
            None,
            None,
            self.estimator.clone(),
            self.fallback_overrides.clone(),
            self.settings_max_retries,
            self.settings_backoff_ms,
        );
        child.set_tool_search_enabled(
            self.tool_search_enabled
                .load(std::sync::atomic::Ordering::Relaxed),
        );
        *child
            .account_routing_reporter
            .write()
            .unwrap_or_else(|e| e.into_inner()) = self
            .account_routing_reporter
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        child.fallback_models = self.fallback_models.clone();
        child.scope_output_quota = self.scope_output_quota.clone();
        child.subscription = self.subscription.clone();
        child.aws_auth = self.aws_auth.clone();
        child.custom_cli_betas = self.custom_cli_betas.clone();
        child.interactive_session = self.interactive_session;
        child.anthropic_compatible_version = self.anthropic_compatible_version.clone();
        child.native_system_prefix = self.native_system_prefix.clone();
        child.native_thinking_display = self.native_thinking_display.clone();
        child.anthropic_client_metadata = self.anthropic_client_metadata.clone();
        child.native_anthropic_api_base_url = self.native_anthropic_api_base_url.clone();
        child.request_metadata = self.request_metadata.clone();
        child.effort_settings_source = self.effort_settings_source.clone();
        child.inherited_effort_settings = self.inherited_effort_settings.clone();
        child.prompt_cache_ttl_settings_source = self.prompt_cache_ttl_settings_source.clone();
        child.effort_table_options = self.effort_table_options.clone();
        child.fast_policy = self.fast_policy.clone();
        child.thinking = RwLock::new(self.thinking_state());
        child
    }

    /// Fork an app task without inheriting a conversation's fallback models.
    /// The host has authorized one provider/model; failure must stay explicit.
    #[must_use]
    pub fn fork_app_invocation(&self) -> Self {
        let mut child = self.fork_independent();
        child.fallback_models.clear();
        child.fallback_overrides.clear();
        child
    }

    pub fn set_account_routing_reporter(
        &self,
        reporter: Arc<dyn crate::accounts::AccountRoutingReporter>,
    ) {
        *self
            .account_routing_reporter
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(reporter);
    }
    async fn report_account_routing(
        &self,
        event: lingxi_core::host::provider_accounts::ProviderAccountRoutingEvent,
    ) {
        let reporter = self
            .account_routing_reporter
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(reporter) = reporter {
            reporter.report(event).await;
        }
    }
    async fn make_account_coordinator(
        &self,
        request: &LlmRequest,
        scope: &ModelCallRetryScope,
    ) -> Result<Option<crate::accounts::AttemptCoordinator>, LlmError> {
        match self
            .client()
            .account_coordinator(&request.input.model, request.profile.as_deref())
        {
            Ok(mut coordinator) => {
                if let Some(coordinator) = coordinator.as_mut() {
                    let runtime = self.client();
                    coordinator.retain_supported(|candidate| {
                        runtime.account_supports_request(request, candidate)
                    });
                    let resource_bound = request.input.continuation.is_some()
                        || request.execution.file_account_scope.is_some()
                        || request.execution.expected_computer_binding.is_some()
                        || request.execution.computer_submission.is_some();
                    if resource_bound {
                        let mut scopes = Vec::new();
                        if let Some(selected) = request.execution.selected_account.as_ref() {
                            scopes.push(selected.clone());
                        }
                        let raw_scopes = [
                            request.execution.account_scope.as_deref(),
                            request.execution.file_account_scope.as_deref(),
                            request
                                .input
                                .continuation
                                .as_ref()
                                .map(|continuation| continuation.account_scope.as_str()),
                            request
                                .execution
                                .expected_computer_binding
                                .as_ref()
                                .map(|binding| binding.account.as_str()),
                        ];
                        for raw in raw_scopes.into_iter().flatten() {
                            scopes.push(
                                serde_json::from_str::<crate::accounts::AccountResourceScope>(raw)
                                    .map_err(|_| LlmError::InvalidRequest {
                                        message: "account-owned resource scope is invalid".into(),
                                    })?,
                            );
                        }
                        let scope = scopes.first().ok_or_else(|| LlmError::InvalidRequest {
                            message:
                                "account-owned resources require their original account identity"
                                    .into(),
                        })?;
                        if scopes.iter().any(|other| other != scope) {
                            return Err(LlmError::InvalidRequest {message:"account-owned resources belong to different identities or storage domains".into()});
                        }
                        let profile = format!("account.{}", scope.account_id);
                        if request.profile.as_deref().is_some_and(|explicit| {
                            explicit.starts_with("account.") && explicit != profile
                        }) || request
                            .execution
                            .expected_computer_binding
                            .as_ref()
                            .is_some_and(|binding| binding.profile != profile)
                        {
                            return Err(LlmError::InvalidRequest {
                                message: "resource owner differs from the selected account profile"
                                    .into(),
                            });
                        }
                        if !coordinator.pin_scope(scope) {
                            return Err(LlmError::InvalidRequest {message:"account-owned resource belongs to a replaced account identity or storage domain".into()});
                        }
                    }
                }
                Ok(coordinator)
            }
            Err(error) => {
                if let LlmError::AllAccountsUnavailable {
                    accounts,
                    earliest_recovery_ms,
                } = &error
                {
                    self.report_account_routing(
                        lingxi_core::host::provider_accounts::ProviderAccountRoutingEvent {
                            logical_call_id: scope.account_call_id(),
                            model: request.input.model.clone(),
                            attempt: 0,
                            status: "all_unavailable".into(),
                            selected_account_id: None,
                            profile: None,
                            identity_generation: None,
                            config_revision: None,
                            failed_accounts: accounts
                                .iter()
                                .map(crate::accounts::AccountUnavailable::as_public_failure)
                                .collect(),
                            earliest_recovery_ms: *earliest_recovery_ms,
                        },
                    )
                    .await;
                }
                Err(error)
            }
        }
    }

    /// Attach one trusted invocation quota. Forked services retain the same
    /// capability; request JSON, explicit max_tokens and retries cannot reset it.
    #[must_use]
    pub fn with_scope_output_quota(mut self, quota: Option<Arc<crate::ScopeOutputQuota>>) -> Self {
        self.scope_output_quota = quota;
        self
    }

    fn clamp_scope_output(
        &self,
        request: &mut LlmRequest,
        prior_dispatch: bool,
    ) -> Result<(), LlmError> {
        if let Some(quota) = &self.scope_output_quota {
            if quota.is_revoked() {
                return Err(LlmError::RequestDispatchRejected { prior_dispatch });
            }
            request.input.max_tokens = Some(quota.clamp(request.input.max_tokens));
        }
        Ok(())
    }

    fn validate_scope_output(&self, prepared: &crate::PreparedLlmCall) -> Result<(), LlmError> {
        if let Some(quota) = &self.scope_output_quota {
            quota.validate_prepared(prepared)?;
        }
        Ok(())
    }

    /// Attach the AWS auth-refresh driver (2.1.198 `awsAuthRefresh` flow).
    /// Builder-style; the default is `None` (no refresh, errors stay terminal).
    #[must_use]
    pub fn with_aws_auth(
        mut self,
        aws_auth: Arc<dyn crate::auth::external_aws::AwsAuthRefresh>,
    ) -> Self {
        self.aws_auth = Some(aws_auth);
        self
    }

    /// Test-only: force the streaming idle-watchdog timeout (the env floor of
    /// 5 min is otherwise untestable). Builder-style; default `None`.
    #[cfg(test)]
    #[must_use]
    pub fn with_stream_idle_timeout_override(mut self, timeout: Option<Duration>) -> Self {
        self.stream_idle_timeout_override = timeout;
        self
    }

    /// Test-only: force the streaming first-byte timeout. Builder-style;
    /// default `None` uses the provider/body-aware environment resolver.
    #[cfg(test)]
    #[must_use]
    pub fn with_stream_first_byte_timeout_override(mut self, timeout: Duration) -> Self {
        self.stream_first_byte_timeout_override = Some(timeout);
        self
    }

    /// Attach the live subscription slot (batch-5 Task 3). When present and
    /// resolved, the drive loops read subscriber/enterprise state from it at
    /// call time instead of the build-time [`SubscriberState`] copy.
    #[must_use]
    pub fn with_subscription(
        mut self,
        slot: lingxi_core::host::subscription::SharedSubscription,
    ) -> Self {
        self.subscription = Some(slot);
        self
    }

    /// Attach host-validated, stable-deduplicated CLI beta additions.
    #[must_use]
    pub fn with_custom_cli_betas(mut self, betas: Vec<String>) -> Self {
        self.custom_cli_betas = betas;
        self
    }

    /// Attach the session's interaction mode for beta-header decisions.
    #[must_use]
    pub fn with_interactive_session(mut self, interactive: bool) -> Self {
        self.interactive_session = Some(interactive);
        self
    }

    /// Host-validated beta additions active for this service. Orchestrator
    /// context-window and compaction math must use the same list as request
    /// assembly (notably for the 1M-context beta).
    #[must_use]
    pub fn active_custom_betas(&self) -> &[String] {
        &self.custom_cli_betas
    }

    /// Attach a UI retry-status sink. The retry loop then reports each backoff
    /// (error text + attempt/max + delay) so the TUI can surface it, matching
    /// Claude Code's `SystemAPIErrorMessage` retry display.
    #[must_use]
    pub fn with_retry_reporter(mut self, reporter: Arc<dyn RetryReporter>) -> Self {
        self.retry_reporter = Some(reporter);
        self
    }

    /// Report a retry backoff to the attached [`RetryReporter`] (no-op if none).
    /// Called immediately before each retry sleep. Capacity waits under the
    /// watchdog report their separate ordinal; other retries report the
    /// ordinary attempt number against `ctl.max_retries`.
    fn report_retry(
        &self,
        error: &LlmError,
        delay: Duration,
        state: &RetryState,
        ctl: &RetryControl,
    ) {
        if let Some(reporter) = &self.retry_reporter {
            reporter.report(RetryInfo {
                // Oracle `OYr(e).formatted` = `sir(e)`, NOT the taxonomy's own
                // `Display`. This is the text the retry banner shows.
                message: crate::error::error_display_text(error),
                attempt: if ctl.watchdog
                    && matches!(
                        error.classification_source(),
                        LlmError::Overloaded { .. } | LlmError::RateLimited { .. }
                    ) {
                    state.watchdog_capacity_waits
                } else {
                    state.attempt
                },
                max_retries: ctl.max_retries,
                delay_ms: u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
            });
        }
    }

    /// Surface the retry status (if a reporter is attached) then sleep the
    /// backoff — the single choke point every retry-loop sleep routes through so
    /// the UI can show "Retrying in Ns… (attempt X/Y)" during the wait.
    async fn report_and_sleep_retry(
        &self,
        error: &LlmError,
        delay: Duration,
        state: &RetryState,
        ctl: &RetryControl,
    ) {
        self.report_retry(error, delay, state, ctl);
        tokio::time::sleep(delay).await;
    }

    /// Consume an SDK-proven proxy-helper 407 through the ordinary request
    /// retry budget. Returning `Some(false)` means the budget is exhausted;
    /// callers must surface the original wrapped error without failover.
    async fn retry_proxy_auth_helper(
        &self,
        error: &LlmError,
        retry_scope: &ModelCallRetryScope,
        state: &mut RetryState,
        ctl: &RetryControl,
        thinking_budget: u32,
    ) -> Option<bool> {
        if !error.is_proxy_auth_helper_retry() {
            return None;
        }
        let DriveStep::RetryAfter(delay) =
            retry_scope.next_step(state, ctl, error, thinking_budget, self.settings_backoff_ms)
        else {
            return Some(false);
        };
        self.report_and_sleep_retry(error, delay, state, ctl).await;
        Some(true)
    }

    pub fn with_forced_tool_choice(mut self, choice: crate::ToolChoice) -> Self {
        self.forced_tool_choice = Some(choice);
        self
    }

    /// Install the host's admitted settings source. It is sampled before each
    /// physical preparation, so edits and route fallback use current caps.
    /// An empty result clears caps and never triggers ambient settings loading.
    pub fn with_effort_settings_source(
        mut self,
        source: EffortSettingsSource,
    ) -> Result<Self, lingxi_core::settings::SettingsError> {
        self.inherited_effort_settings = Some(source()?);
        self.effort_settings_source = Some(source);
        Ok(self)
    }

    /// Install the host's merged current main/subagent cache-TTL settings.
    /// The source is sampled while building each request so file, CLI, managed,
    /// and mobile settings updates reach the SDK's Native TTL resolver.
    #[must_use]
    pub fn with_prompt_cache_ttl_settings_source(
        mut self,
        source: PromptCacheTtlSettingsSource,
    ) -> Self {
        self.prompt_cache_ttl_settings_source = Some(source);
        self
    }

    /// Supply the native first-start/managed override state without ambient discovery.
    #[must_use]
    pub fn with_effort_table_options(
        mut self,
        options: lingxi_core::host::effort_table::TableOptions,
    ) -> Self {
        self.effort_table_options = options;
        self
    }

    pub fn set_session_effort(&self, effort: lingxi_core::host::effort_table::SessionEffort) {
        *self
            .session_effort
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = effort;
    }

    /// Current route/model Fast gate, without authentication or transport.
    pub fn fast_model_allowed(&self, model: &str, profile: Option<&str>) -> Result<bool, LlmError> {
        if !self.client().fast_model_allowed(model, profile)? {
            return Ok(false);
        }
        let account = self.client().fast_account_identity(model, profile)?;
        let policy = (self.fast_policy)()?;
        let (org, oauth) = self.fast_availability.observed(&account.profile, &policy);
        let inputs = policy.inputs(&account, org, oauth, !self.interactive_session_for_policy());
        Ok(lingxi_core::host::fast_mode::decline(&inputs).is_none())
    }

    fn interactive_session_for_policy(&self) -> bool {
        self.interactive_session.unwrap_or_else(|| {
            !lingxi_core::host::session_flags::effective_non_interactive_session()
        })
    }

    /// Live root settings and managed-policy facts. No model-input field can
    /// manufacture organization admission.
    #[must_use]
    pub fn with_fast_policy_source(
        mut self,
        source: crate::model::fast_admission::PolicySource,
    ) -> Self {
        self.fast_policy = source;
        self
    }

    pub fn account_change_observer(
        &self,
    ) -> Arc<dyn lingxi_core::host::auth::AccountChangeObserver> {
        self.account_change_observer.clone()
    }

    /// Keep an account observer alive while the auth owner retains only its
    /// weak callback. Desktop uses this for its generation-guarded startup
    /// profile refresh writer.
    pub fn retain_account_change_observer(
        mut self,
        observer: Arc<dyn lingxi_core::host::auth::AccountChangeObserver>,
    ) -> Self {
        self.account_change_observer_keepalive.push(observer);
        self
    }

    /// Refresh the selected first-party account before accepting an explicit
    /// enable. Off remains available independently of account status.
    pub async fn validate_fast_enable(
        &self,
        model: &str,
        profile: Option<&str>,
    ) -> Result<(), LlmError> {
        let identity = self.client().fast_account_identity(model, profile)?;
        let policy = (self.fast_policy)()?;
        if identity.first_party
            && !policy.no_user_account
            && !crate::structured_output::bool_environment(branding::DISABLE_FAST_MODE_ENV)
        {
            let account = self
                .client()
                .load_fast_account(model, profile)
                .await
                .unwrap_or(identity);
            let ua = user_agent(&self.ua, &self.version);
            self.fast_availability
                .refresh(&account, &policy, self.transport.as_ref(), &ua, || async {
                    let client = self.client();
                    client.refresh_fast_account(&account).await
                })
                .await;
            return self.validate_fast_snapshot(&account, &policy);
        }
        self.validate_fast_snapshot(&identity, &policy)
    }

    fn validate_fast_snapshot(
        &self,
        account: &crate::model::fast_admission::Account,
        policy: &crate::model::fast_admission::Policy,
    ) -> Result<(), LlmError> {
        let (org, oauth) = self.fast_availability.observed(&account.profile, policy);
        let mut input = policy.inputs(account, org, oauth, !self.interactive_session_for_policy());
        input.session_only = input.non_interactive;
        if let Some(reason) = lingxi_core::host::fast_mode::decline(&input) {
            let message = reason.message(&input);
            if !message.is_empty() {
                return Err(LlmError::PermissionDenied {
                    message: format!("Fast mode unavailable: {message}"),
                });
            }
        }
        Ok(())
    }

    /// Current command state uses the admitted boot defaults and live caps,
    /// exactly like the next main preparation, without invoking authentication.
    pub fn effort_command_snapshot(
        &self,
        model: &str,
        profile: Option<&str>,
    ) -> Result<Option<lingxi_core::host::effort::EffortCommandSnapshot>, LlmError> {
        let mut request = LlmRequest::new(model);
        request.profile = profile.map(str::to_owned);
        request.execution.resolve_native_effort = true;
        self.refresh_effort_settings(&mut request)?;
        self.client().effort_command_snapshot(&request)
    }

    fn refresh_effort_settings(&self, request: &mut LlmRequest) -> Result<(), LlmError> {
        request
            .execution
            .inherited_effort_settings
            .clone_from(&self.inherited_effort_settings);
        request
            .execution
            .effort_table_options
            .clone_from(&self.effort_table_options);
        request.execution.session_effort = self
            .session_effort
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(source) = &self.effort_settings_source {
            request.execution.effort_settings = Some(source()?);
        }
        Ok(())
    }

    /// Set the session thinking configuration. Builder-style; the default is
    /// [`ThinkingConfig::Adaptive`](crate::model::thinking::ThinkingConfig::Adaptive).
    #[must_use]
    pub fn with_thinking(mut self, thinking: crate::model::thinking::ThinkingConfig) -> Self {
        self.thinking = RwLock::new(crate::model::thinking_state::ThinkingState::new(thinking));
        self
    }

    /// Replace the live session thinking policy. The next request observes the
    /// new value; an already-open response stream is intentionally unaffected.
    pub fn set_thinking(&self, thinking: crate::model::thinking::ThinkingConfig) {
        self.thinking
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_base(thinking);
    }

    /// Replace or clear the Native max-thinking-token overlay. `None` restores
    /// the current base policy; changing the base does not clear this overlay.
    pub fn set_max_thinking_tokens_override(
        &self,
        value: Option<crate::model::thinking_state::NativeIntegerNumber>,
    ) {
        self.thinking
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_max_thinking_tokens_override(value);
    }

    fn generic_thinking_config(
        state: crate::model::thinking_state::ThinkingState,
    ) -> Result<crate::model::thinking::ThinkingConfig, LlmError> {
        state.generic_request_config().map_err(|value| LlmError::InvalidRequest {
            message: format!(
                "max thinking token override must be zero or a positive integer no greater than {} for this route (received {})",
                u32::MAX,
                value.get()
            ),
        })
    }

    /// Resolve the session policy through the provider-neutral thinking API.
    /// Native Main requests use their route-specific Lsn policy during request
    /// preparation; this getter is for generic consumers such as side queries.
    pub fn thinking(&self) -> Result<crate::model::thinking::ThinkingConfig, LlmError> {
        Self::generic_thinking_config(self.thinking_state())
    }

    fn main_request_thinking_config(
        &self,
        model: &str,
        profile: Option<&str>,
        query_source: PromptCacheQuerySource<'_>,
        state: crate::model::thinking_state::ThinkingState,
    ) -> Result<crate::model::thinking::ThinkingConfig, LlmError> {
        if self.native_main_thinking_policy_route(model, profile, query_source) {
            // Native Main applies Lsn after the exact route and output budget
            // are selected, so do not reject or narrow its wider JS number here.
            Ok(state.base())
        } else {
            Self::generic_thinking_config(state)
        }
    }

    fn thinking_state(&self) -> crate::model::thinking_state::ThinkingState {
        *self
            .thinking
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Choose an Anthropic compatibility version without changing product UA.
    #[must_use]
    pub fn with_anthropic_compatible_version(mut self, version: impl Into<String>) -> Self {
        self.anthropic_compatible_version = Some(version.into());
        self
    }

    /// Supply a versioned SDK client identity for Anthropic-family requests.
    #[must_use]
    pub fn with_native_thinking_display(
        mut self,
        policy: lingxi_llm_client::providers::anthropic::thinking_display::ThinkingDisplayPolicy,
    ) -> Self {
        self.native_thinking_display = Some(policy);
        self
    }

    /// Explicit host policy for the system attribution envelope. Neutral
    /// providers and ordinary service callers keep their original source.
    pub fn with_native_system_prefix(
        mut self,
        prefix: lingxi_llm_client::providers::anthropic::system_prompt::NativeSystemPrefix,
    ) -> Self {
        self.native_system_prefix = Some(prefix);
        self
    }

    /// Return the immutable host prefix snapshot captured for this session.
    /// Side-query producers may reuse its actual environment and host facts
    /// when they need the Native envelope on an explicitly opted-in request.
    #[must_use]
    pub fn native_system_prefix_snapshot(
        &self,
    ) -> Option<lingxi_llm_client::providers::anthropic::system_prompt::NativeSystemPrefix> {
        self.native_system_prefix.clone()
    }

    fn anthropic_user_agent(&self) -> String {
        user_agent(
            &self.ua,
            self.anthropic_compatible_version
                .as_deref()
                .unwrap_or(&self.version),
        )
    }

    /// Set the identity for the Anthropic `metadata.user_id` field. Builder-style;
    /// the default is `None` (no `metadata` object emitted).
    #[must_use]
    pub fn with_request_metadata(mut self, metadata: crate::RequestMetadata) -> Self {
        self.request_metadata = Some(metadata);
        self
    }

    /// Opt into the Native Anthropic client headers and HTTP/1 field layout.
    /// The resolved provider, protocol and base URL must also pass first-party
    /// admission; custom gateways and other providers retain their own policy.
    #[must_use]
    pub fn with_anthropic_client_metadata(
        mut self,
        metadata: lingxi_llm_client::providers::anthropic::request_policy::AnthropicClientMetadata,
    ) -> Self {
        self.anthropic_client_metadata = Some(metadata);
        self
    }

    /// Select the exact configured API base that is authorized for Native
    /// Anthropic client headers and HTTP/1 field layout. The selected model
    /// must still resolve to the first-party Anthropic Messages provider at
    /// this endpoint. A custom gateway profile without this explicit endpoint
    /// keeps its ordinary provider transport policy.
    #[must_use]
    pub fn with_native_anthropic_endpoint(mut self, api_base_url: impl Into<String>) -> Self {
        self.native_anthropic_api_base_url = Some(api_base_url.into());
        self
    }

    /// `getAPIMetadata()` (`services/api/claude.ts:503-528`): build the Anthropic
    /// request `metadata.user_id` value, which claude-code packs as a JSON STRING
    /// `JSON.stringify({...extra, device_id, account_uuid, session_id})`.
    ///
    /// * `extra` = the `CLAUDE_CODE_EXTRA_METADATA` env var when it parses to a
    ///   JSON object (any other value is ignored, mirroring the TS
    ///   debug-log-and-skip — we have no debug log).
    /// * Key order is `extra…, device_id, account_uuid, session_id` (workspace
    ///   `serde_json` `preserve_order`), and a colliding `extra` key keeps its
    ///   first position but takes the canonical value — byte-identical to the JS
    ///   object spread.
    ///
    /// The composition root supplies `device_id` ([`migrations::global_config::
    /// get_or_create_user_id`]), `account_uuid` (the OAuth account UUID, or `""`
    /// — the TS `getOauthAccountInfo()?.accountUuid ?? ''`), and `session_id`
    /// (the main session id, claude-code's `getSessionId()`).
    #[must_use]
    pub fn build_api_metadata_user_id(
        device_id: &str,
        account_uuid: &str,
        session_id: &str,
        parent_session_id: Option<&str>,
    ) -> String {
        Self::build_api_metadata_user_id_with_extra(
            device_id,
            account_uuid,
            session_id,
            parent_session_id,
            extra_metadata_object(),
        )
    }

    /// Compose an identity from an explicit host snapshot without reading env.
    #[must_use]
    pub fn build_api_metadata_user_id_with_extra(
        device_id: &str,
        account_uuid: &str,
        session_id: &str,
        parent_session_id: Option<&str>,
        extra: Option<serde_json::Map<String, serde_json::Value>>,
    ) -> String {
        let mut obj = extra.unwrap_or_default();
        obj.insert(
            "device_id".to_string(),
            serde_json::Value::String(device_id.to_string()),
        );
        obj.insert(
            "account_uuid".to_string(),
            serde_json::Value::String(account_uuid.to_string()),
        );
        obj.insert(
            "session_id".to_string(),
            serde_json::Value::String(session_id.to_string()),
        );
        if let Some(parent_session_id) = parent_session_id.filter(|id| !id.is_empty()) {
            // The conditional spread is deliberately last: metadata.user_id is
            // a JSON string and key order is externally observable.
            obj.insert(
                "parent_session_id".to_string(),
                serde_json::Value::String(parent_session_id.to_string()),
            );
        }
        serde_json::to_string(&serde_json::Value::Object(obj)).unwrap_or_default()
    }

    /// Inject 1P cache-editing inputs (`newCacheEdits` / `pinnedEdits`). Test-only
    /// today — no production producer (cached-microcompact scheduler) is wired, so
    /// the default is empty. Builder-style.
    #[cfg(test)]
    #[must_use]
    fn with_cache_editing_inputs(mut self, inputs: CacheEditingInputs) -> Self {
        self.cache_editing_inputs = inputs;
        self
    }

    /// Effective subscriber state: the live shared snapshot when provided and
    /// resolved, else the static build-time state. Since M13 the build-time
    /// state (and the seed in the shared slot) already carries the enterprise
    /// tier PERSISTED in the stored credential (claude-code keeps
    /// `subscriptionType` inside `claudeAiOauth`), so the static fallback is
    /// correct from request #1; the slot exists to FRESHEN it once the
    /// background profile fetch lands. Poisoned/empty slot → static fallback
    /// (conservative, pre-batch-5 behavior).
    ///
    /// Granularity: each drive fn hoists this ONCE before its retry loop, so
    /// `RetryState`'s 429/enterprise gate is stable across a request's retry
    /// attempts — the TS-faithful behaviour (`getSubscriptionType()` reads per
    /// attempt-ish but the gate effectively stabilizes per request).
    fn effective_subscriber(&self) -> SubscriberState {
        let Some(slot) = &self.subscription else {
            return self.subscriber;
        };
        let Ok(guard) = slot.read() else {
            return self.subscriber;
        };
        let Some(snap) = guard.as_ref() else {
            return self.subscriber;
        };
        SubscriberState {
            is_subscriber: snap.is_subscriber,
            is_enterprise: snap.subscription_type.as_deref() == Some("enterprise"),
        }
    }

    fn prompt_cache_ttl_inputs(
        &self,
    ) -> lingxi_llm_client::providers::anthropic::system_prompt::PromptCacheTtlInputs {
        use lingxi_llm_client::providers::anthropic::system_prompt::{
            PromptCacheSubscriberState, PromptCacheTtlInputs,
        };
        PromptCacheTtlInputs {
            subscriber: PromptCacheSubscriberState::Unknown,
            is_using_overage: false,
            subscriber_allowlist: Arc::new(native_prompt_cache_1h_allowlist),
        }
    }

    /// Materialize the Native `systemPrompt: string[]` snapshot shape through
    /// the SDK's selected-route gate. An unresolved route deliberately gets no
    /// marker; the source sections themselves are still grouped and retained.
    pub fn prompt_snapshot_source_vector(
        &self,
        model: &str,
        profile: Option<&str>,
        sections: &[lingxi_llm_client::providers::anthropic::system_prompt::SourceSection],
    ) -> Vec<lingxi_llm_client::providers::anthropic::system_prompt::PromptText> {
        use lingxi_llm_client::providers::anthropic::system_prompt as prompt_cache;

        let route_profile = self.client().prompt_cache_profile(model, profile);
        let policy = prompt_cache::CachePolicy::from_process(
            lingxi_core::host::compliance_taints::is_tainted("hipaa"),
            agent_prompt_cache_ttl_override(),
            false,
            PromptCacheQuerySource::Unspecified,
            prompt_cache::PromptCacheTtlSettings::default(),
            prompt_cache::PromptCacheTtlInputs::default(),
        );
        prompt_cache::snapshot_source_vector(sections, route_profile.as_ref(), policy.gate())
    }

    /// 1P experimental cache-EDITING gate — parity `useCachedMC`
    /// (`services/api/claude.ts:3067`, passed down from the caller at
    /// claude.ts:1531-1709, where it additionally requires
    /// `getAPIProvider()==='firstParty' && querySource==='repl_main_thread'`).
    ///
    /// LingXi resolves the concrete provider downstream of this provider-agnostic
    /// request builder and still lacks the rest of the Claude Code protocol:
    /// the once-per-session `CACHE_EDITING_BETA_HEADER` latch and the cross-call
    /// pinned-edits store. Because this partial path can mutate requests without
    /// the required session/header contract, it is kept FAIL-CLOSED here even
    /// when `LINGXI_CACHE_EDITING=1`. Default: off → no `cache_edits` /
    /// `cache_reference` ever emitted, so 3P traffic is byte-unchanged.
    fn should_use_cache_editing(&self) -> bool {
        false
    }

    // ── Shared request build ─────────────────────────────────────────────────

    /// Convert typed host inputs into an `LlmRequest`.
    // An internal request-assembler: model + profile + system + msgs + tools +
    // stream + max_tokens are all genuinely distinct inputs (8/7).
    #[allow(clippy::too_many_arguments)]
    /// Build a provider request from the host's typed messages and tool
    /// declarations. Source-backed JSON stays in `ToolDeclaration` until the
    /// SDK codec emits each provider request.
    #[allow(clippy::too_many_arguments)]
    fn build_request(
        &self,
        model: &str,
        profile: Option<&str>,
        system: Option<&lingxi_llm_client::providers::anthropic::system_prompt::SystemPromptInput>,
        msgs: Vec<ConversationMessage>,
        tools: Vec<crate::ToolDeclaration>,
        stream: bool,
        max_tokens: Option<u32>,
        skip_global_cache_for_system_prompt: bool,
        query_source: PromptCacheQuerySource<'_>,
    ) -> Result<LlmRequest, LlmError> {
        self.build_request_with_typed_attachment_ids(
            model,
            profile,
            system,
            msgs,
            tools,
            stream,
            max_tokens,
            skip_global_cache_for_system_prompt,
            query_source,
            &std::collections::HashSet::new(),
            &std::collections::HashMap::new(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn build_request_with_typed_attachment_ids(
        &self,
        model: &str,
        profile: Option<&str>,
        system: Option<&lingxi_llm_client::providers::anthropic::system_prompt::SystemPromptInput>,
        msgs: Vec<ConversationMessage>,
        tools: Vec<crate::ToolDeclaration>,
        stream: bool,
        max_tokens: Option<u32>,
        skip_global_cache_for_system_prompt: bool,
        query_source: PromptCacheQuerySource<'_>,
        typed_attachment_ids: &std::collections::HashSet<lingxi_core::types::MessageId>,
        task_deliveries: &std::collections::HashMap<
            lingxi_core::types::MessageId,
            lingxi_core::host::task_delivery::TaskDeliveryRequest,
        >,
    ) -> Result<LlmRequest, LlmError> {
        // Auxiliary builders share normal policy, but the main turn alone
        // owns its computer continuation and durable receipt submission.
        crate::computer::without_computer_request(|| {
            self.build_main_request(
                model,
                profile,
                system,
                msgs,
                tools,
                stream,
                max_tokens,
                skip_global_cache_for_system_prompt,
                query_source,
                None,
                &[],
                typed_attachment_ids,
                task_deliveries,
            )
        })
    }

    fn log_deepseek_prepared_request(model: &str, prepared: &crate::PreparedLlmCall, stream: bool) {
        let body = &prepared.provider_request.body_json;
        let is_deepseek = model.contains("deepseek")
            || body
                .string_at("/model")
                .is_some_and(|model| model.contains("deepseek"))
            || prepared.provider_request.url.contains("api.deepseek.com");
        if !is_deepseek {
            return;
        }
        // The message walk exists only for this debug event. A disabled
        // target must not scan every prepared message.
        if !tracing::enabled!(target: "llm_runtime::service", tracing::Level::DEBUG) {
            return;
        }

        let message_count = body.array_len("/messages").unwrap_or_default();
        let messages_with_reasoning_content = (0..message_count)
            .filter(|index| {
                body.array_item_at("/messages", *index)
                    .is_some_and(|message| {
                        lingxi_llm_client::providers::anthropic::request_policy::has_field_path(
                            &message,
                            &["reasoning_content"],
                        )
                    })
            })
            .count();
        let last_assistant = (0..message_count)
            .rev()
            .find(|index| {
                body.array_item_at("/messages", *index)
                    .is_some_and(|message| {
                        message.string_at("/role").as_deref() == Some("assistant")
                    })
            })
            .and_then(|index| body.array_item_at("/messages", index));
        let last_assistant_reasoning_len = last_assistant
            .and_then(|message| message.string_at("/reasoning_content"))
            .map_or(0, |text| text.len());
        tracing::debug!(
            target = "llm_runtime::service",
            event = "deepseek_prepared_request",
            stream = stream,
            model = %model,
            provider_url = %prepared.provider_request.url,
            message_count = message_count,
            messages_with_reasoning_content = messages_with_reasoning_content,
            last_assistant_reasoning_len = last_assistant_reasoning_len,
            tool_choice = ?body.raw_source_at("/tool_choice"),
            tools = body.array_len("/tools").unwrap_or_default(),
            thinking = ?body.raw_source_at("/thinking"),
        );
    }

    /// Apply provider-aware beta, User-Agent, dispatch, and refusal headers to a
    /// prepared request. Native client request-id generation belongs to the SDK
    /// selected-route policy and is already sealed before this Host step.
    ///
    /// Reads [`Self::effective_subscriber`] directly (one resolver call per
    /// attempt — these injectors run once per prepare/execute attempt, so the
    /// live-slot read here is per-attempt, the lighter diff vs. threading the
    /// hoisted value through as a parameter).
    /// Build the per-request [`BetaContext`] (the binary's `xLr(model)` inputs)
    /// from the prepared request body: the resolved model id and `speed: "fast"`.
    /// Interactivity and `showThinkingSummaries` come from the process session
    /// flags published by the composition root, matching Claude's module-level
    /// `getIsNonInteractiveSession()` / initial-settings reads.
    fn beta_context(&self, prepared: &crate::PreparedLlmCall) -> BetaContext {
        let model = prepared
            .provider_request
            .body_json
            .string_at("/model")
            // Vertex/Bedrock codecs move the model into the URL; keep beta
            // capability checks tied to the resolved request model.
            .unwrap_or_else(|| prepared.route.resolved_route.request_model.clone());
        let fast_mode = prepared
            .provider_request
            .body_json
            .string_at("/speed")
            .as_deref()
            == Some("fast");
        // YMe emits a beta for a resolved string or a supported main default.
        let effort_present =
            lingxi_llm_client::providers::anthropic::request_policy::has_field_path(
                &prepared.provider_request.body_json,
                &["output_config", "effort"],
            );
        let body_effort_is_string = prepared
            .provider_request
            .body_json
            .string_at("/output_config/effort")
            .is_some();
        let explicit_effort = prepared.anthropic_request_kind
            == lingxi_llm_client::providers::anthropic::request_policy::AnthropicRequestKind::Main
            && prepared.extra_body.as_ref().is_some_and(|extra| {
                lingxi_llm_client::providers::anthropic::request_policy::has_field_path(
                    extra,
                    &["output_config", "effort"],
                )
            });
        let automatic_schema =
            lingxi_llm_client::providers::anthropic::request_policy::has_field_path(
                &prepared.provider_request.body_json,
                &["output_config", "format"],
            ) && crate::structured_output::native_hun_enabled(
                &prepared.route.resolved_route.provider_id,
                prepared.route.protocol,
                &model,
            )
            .unwrap_or(true);
        let has_tool_search = prepared
            .provider_request
            .body_json
            .array_len("/tools")
            .is_some_and(|length| {
                (0..length).any(|index| {
                    prepared
                        .provider_request
                        .body_json
                        .array_item_at("/tools", index)
                        .is_some_and(|tool| {
                            tool.string_at("/name").as_deref() == Some("ToolSearch")
                                || tool.bool_at("/defer_loading") == Some(true)
                        })
                })
            });
        let first_party_anthropic_route = prepared.route.protocol
            == crate::ProtocolFamily::AnthropicMessages
            && prepared.route.resolved_route.provider_id == crate::ProviderId::AnthropicFirstParty;
        let native_request_facts = (prepared.anthropic_request_kind
            == lingxi_llm_client::providers::anthropic::request_policy::AnthropicRequestKind::Main
            && (first_party_anthropic_route
                || prepared.route.protocol == crate::ProtocolFamily::FoundryClaude))
            .then_some(prepared.native_anthropic_request_context.as_ref())
            .flatten();
        let native_afk_route = match prepared.route.protocol {
            crate::ProtocolFamily::AnthropicMessages => first_party_anthropic_route,
            crate::ProtocolFamily::FoundryClaude
            | crate::ProtocolFamily::VertexClaude
            | crate::ProtocolFamily::BedrockClaude => true,
            _ => false,
        };
        let native_afk_mode = native_afk_route
            && prepared.anthropic_request_kind
                == lingxi_llm_client::providers::anthropic::request_policy::AnthropicRequestKind::Main
            && !prepared.beta_rejection_state.rejected(
                lingxi_llm_client::providers::anthropic::beta_repair::Beta::AfkMode,
            )
            && prepared
                .native_anthropic_request_context
                .as_ref()
                .is_some_and(|context| context.afk_mode);
        let native_per_turn_control = (first_party_anthropic_route
            || prepared.route.protocol == crate::ProtocolFamily::FoundryClaude)
            && prepared.anthropic_request_kind
                == lingxi_llm_client::providers::anthropic::request_policy::AnthropicRequestKind::Main
            && Self::has_native_per_turn_effort_marker(&prepared.provider_request.body_json);
        let interactive = self.interactive_session.unwrap_or_else(|| {
            !lingxi_core::host::session_flags::effective_non_interactive_session()
        });
        let beta_provider = match prepared.route.protocol {
            crate::ProtocolFamily::FoundryClaude => Provider::Foundry,
            crate::ProtocolFamily::VertexClaude => Provider::Vertex,
            crate::ProtocolFamily::BedrockClaude => Provider::Bedrock,
            _ => Provider::Anthropic,
        };
        let supported = prepared.effort_policy.as_ref().map_or_else(
            || crate::model::betas::effort_capable(beta_provider, &model),
            |policy| policy.supported,
        );
        let selected = match prepared.effort_policy.as_ref() {
            Some(policy) => policy.value.as_ref(),
            None => None,
        };
        let selected_is_string = match prepared.effort_policy.as_ref() {
            Some(_) => selected.map_or(
                prepared.anthropic_request_kind
                    == lingxi_llm_client::providers::anthropic::request_policy::AnthropicRequestKind::Main,
                lingxi_llm_client::protocol::JsonPayload::is_root_string,
            ),
            None if effort_present => body_effort_is_string,
            None => {
                prepared.anthropic_request_kind
                    == lingxi_llm_client::providers::anthropic::request_policy::AnthropicRequestKind::Main
            }
        };
        let automatic_effort = supported && !explicit_effort && selected_is_string;
        let beta_model_identity = self.model_unsupported_identity(prepared);
        let native_mctc_admitted = !native_mctc_disabled_by_process_mode()
            && native_request_facts.is_some_and(|facts| {
                facts.mid_conversation_tool_changes
                    && facts.mid_conversation_tool_changes_feature_gate
            })
            && self
            .native_mid_conversation_tool_change_supported(
                &prepared.route.resolved_route.request_model,
                Some(&prepared.route.resolved_route.profile_name),
            ) == Some(true)
            && !prepared.beta_rejection_state.rejected(
                lingxi_llm_client::providers::anthropic::beta_repair::Beta::MidConversationToolChanges,
            )
            && !lingxi_llm_client::providers::anthropic::beta_repair::ModelUnsupportedBetaRejections::for_process()
                .rejected(
                    &beta_model_identity,
                    lingxi_llm_client::providers::anthropic::beta_repair::Beta::MidConversationToolChanges,
                );
        let native_inline_tools_admitted = native_mctc_admitted
            && native_request_facts.is_some_and(|facts| facts.inline_tools_feature_gate);
        BetaContext::for_model(&model)
            .with_interactive(interactive)
            .with_show_thinking_summaries(
                lingxi_core::host::session_flags::show_thinking_summaries(),
            )
            .with_fast_mode(fast_mode)
            .with_effort(automatic_effort)
            .with_per_turn_control(native_per_turn_control)
            .with_mid_conversation_tool_changes(native_mctc_admitted)
            .with_inline_tools(native_inline_tools_admitted)
            .with_afk_mode(native_afk_mode)
            .with_dangerous_tool_use(
                native_request_facts.is_some_and(|facts| facts.server_classifier.is_some()),
            )
            .with_structured_output(automatic_schema)
            .with_request_kind(prepared.anthropic_request_kind)
            .with_tool_search(has_tool_search)
            .with_context_hint(
                lingxi_llm_client::providers::anthropic::request_policy::has_field_path(
                    &prepared.provider_request.body_json,
                    &["context_hint"],
                ),
            )
    }

    fn append_native_afk_beta_after_display(&self, prepared: &mut crate::PreparedLlmCall) {
        if Self::extra_replaces_message_betas(prepared)
            || prepared.anthropic_request_kind
                != lingxi_llm_client::providers::anthropic::request_policy::AnthropicRequestKind::Main
        {
            return;
        }
        let admitted = self.beta_context(prepared).afk_mode;
        Self::append_native_afk_beta_to_headers(
            prepared.route.protocol,
            prepared.anthropic_request_kind,
            admitted,
            &mut prepared.provider_request.headers,
        );
    }

    fn append_native_afk_beta_to_headers(
        protocol: crate::ProtocolFamily,
        request_kind: lingxi_llm_client::providers::anthropic::request_policy::AnthropicRequestKind,
        admitted: bool,
        headers: &mut std::collections::BTreeMap<String, String>,
    ) {
        if request_kind
            != lingxi_llm_client::providers::anthropic::request_policy::AnthropicRequestKind::Main
        {
            return;
        }
        let provider = match protocol {
            crate::ProtocolFamily::FoundryClaude => Provider::Foundry,
            crate::ProtocolFamily::AnthropicMessages => Provider::Anthropic,
            crate::ProtocolFamily::VertexClaude => Provider::Vertex,
            _ => return,
        };
        crate::model::betas::append_afk_mode_after_thinking_display(headers, provider, admitted);
    }

    fn has_native_per_turn_effort_marker(body: &lingxi_llm_client::protocol::JsonPayload) -> bool {
        let Some(length) = body.array_len("/messages") else {
            return false;
        };
        (0..length).any(|index| {
            body.array_item_at("/messages", index)
                .is_some_and(|message| {
                    message.string_at("/role").as_deref() == Some("system")
                        && message.array_len("/content") == Some(0)
                        && lingxi_llm_client::providers::anthropic::request_policy::has_field_path(
                            &message,
                            &["output_config", "effort"],
                        )
                })
        })
    }

    #[cfg(test)]
    fn interactive_session_for_test(&self) -> bool {
        self.interactive_session.unwrap_or_else(|| {
            !lingxi_core::host::session_flags::effective_non_interactive_session()
        })
    }

    /// Apply Native's `Rkr`/`vh` filtering to host-validated CLI beta additions
    /// on the provider families represented by an exact Native Host route.
    /// FirstParty and Foundry keep the full list only while experimental betas
    /// are enabled; Bedrock and Vertex always use Native's static `rS` allowlist.
    /// Generic Anthropic-compatible providers have no Native family evidence.
    fn custom_cli_betas(&self, prepared: &crate::PreparedLlmCall) -> Vec<String> {
        let Some(provider) = native_custom_beta_provider_route(
            &prepared.route.resolved_route.provider_id,
            prepared.route.protocol,
        ) else {
            return Vec::new();
        };
        crate::model::thinking_binding_controls::native_cli_beta_additions(
            provider,
            crate::model::thinking_binding_controls::native_experimental_betas_disabled(),
            lingxi_core::host::compliance_taints::is_tainted("hipaa"),
            &self.custom_cli_betas,
        )
    }

    /// Bedrock's extra-parameter beta IDs are projected through the SDK request
    /// policy into `anthropic_beta`, never appended to the HTTP beta header.
    fn custom_cli_betas_for_header(&self, prepared: &crate::PreparedLlmCall) -> Vec<String> {
        let mut betas = self.custom_cli_betas(prepared);
        if prepared.route.protocol == crate::ProtocolFamily::BedrockClaude {
            betas.retain(|beta| {
                !crate::model::betas::BEDROCK_EXTRA_PARAMS_HEADERS.contains(&beta.as_str())
            });
        }
        betas
    }

    /// A direct first-party Anthropic API route, resolved after profile/model
    /// selection. Custom Anthropic-wire gateways are deliberately excluded:
    /// they may understand the stable Messages schema, but must not inherit
    /// Claude Code's private first-party betas or fast tier.
    fn direct_anthropic_api_route(prepared: &crate::PreparedLlmCall) -> bool {
        if prepared.route.resolved_route.provider_id != crate::ProviderId::AnthropicFirstParty
            || prepared.route.protocol != crate::ProtocolFamily::AnthropicMessages
        {
            return false;
        }
        url::Url::parse(&prepared.provider_request.url).is_ok_and(|url| {
            url.scheme() == "https"
                && url.host_str() == Some(FIRST_PARTY_API_HOST)
                && url.port().is_none()
        })
    }

    async fn capture_fast_account(
        &self,
        prepared: &mut crate::PreparedLlmCall,
    ) -> Result<(), LlmError> {
        if !Self::direct_anthropic_api_route(prepared)
            || !prepared.fast_mode_allowed
            || lingxi_core::host::fast_mode::ModelRejections::for_process().blocked(
                &self.fast_rejection_identity(&prepared.route.resolved_route.request_model),
            )
        {
            return Ok(());
        }
        let fast_requested = prepared
            .provider_request
            .body_json
            .string_at("/speed")
            .as_deref()
            == Some("fast")
            || prepared
                .extra_body
                .as_ref()
                .is_some_and(|body| body.string_at("/speed").as_deref() == Some("fast"));
        if fast_requested {
            let generation = self.fast_availability.generation();
            let credential = prepared.authenticator.captured_credential().await?;
            prepared.fast_account_binding = Some(crate::model::fast_admission::Binding::new(
                credential.as_ref(),
                generation,
            ));
        }
        Ok(())
    }

    fn enforce_fast_route(&self, prepared: &mut crate::PreparedLlmCall) -> Result<(), LlmError> {
        let route = &prepared.route.resolved_route;
        let admitted = match self
            .client()
            .fast_account_identity(&route.request_model, Some(&route.profile_name))
        {
            Ok(account) => {
                let policy = (self.fast_policy)()?;
                let (org, oauth) = prepared.fast_account_binding.map_or_else(
                    || self.fast_availability.observed(&account.profile, &policy),
                    |binding| {
                        self.fast_availability
                            .observed_for(&account.profile, &policy, binding)
                    },
                );
                let mut inputs =
                    policy.inputs(&account, org, oauth, !self.interactive_session_for_policy());
                // Model/global admission was captured before SDK/credential work.
                inputs.disabled = false;
                inputs.model_fast = prepared.fast_mode_allowed;
                lingxi_core::host::fast_mode::decline(&inputs).is_none()
            }
            Err(_) => false,
        };
        let allowed = Self::direct_anthropic_api_route(prepared)
            && prepared.fast_mode_allowed
            && admitted
            && !lingxi_core::host::fast_mode::ModelRejections::for_process().blocked(
                &self.fast_rejection_identity(&prepared.route.resolved_route.request_model),
            );
        if allowed {
            return Ok(());
        }
        lingxi_llm_client::providers::anthropic::request_policy::remove_fast_source(
            &mut prepared.provider_request.body_json,
            &mut prepared.provider_request.headers,
            &mut prepared.provider_request.json_string_overrides,
            FAST_MODE,
        )
        .map_err(crate::upstream::error)?;
        Ok(())
    }

    /// `true` for protocols that speak to Anthropic models (first-party or via
    /// Bedrock/Vertex). Only these get the `claude-cli/<ver>` User-Agent;
    /// OpenAI / Gemini / Azure / Copilot routes get a neutral UA so we don't
    /// announce ourselves as Anthropic's official CLI to third-party providers.
    fn is_anthropic_family_protocol(protocol: &crate::ProtocolFamily) -> bool {
        matches!(
            protocol,
            crate::ProtocolFamily::AnthropicMessages
                | crate::ProtocolFamily::BedrockClaude
                | crate::ProtocolFamily::VertexClaude
                | crate::ProtocolFamily::FoundryClaude
        )
    }

    /// Provider-aware User-Agent. Anthropic-family routes keep the byte-faithful
    /// `claude-cli/...` UA. Other routes get a neutral `LingXi-Code/<ver>` UA —
    /// but only when an authenticator hasn't already set one (e.g. Copilot's
    /// `User-Agent: LingXi-Code`), which avoids shipping two conflicting UA
    /// headers on a case-sensitive header map.
    fn apply_user_agent(&self, prepared: &mut crate::PreparedLlmCall) {
        use lingxi_llm_client::providers::anthropic::request_policy::{
            apply_user_agent, UserAgentPolicy,
        };
        let anthropic = Self::is_anthropic_family_protocol(&prepared.route.protocol);
        let value = if anthropic {
            self.anthropic_user_agent()
        } else {
            format!("LingXi-Code/{}", self.version)
        };
        let policy = if anthropic {
            UserAgentPolicy::Replace(&value)
        } else {
            UserAgentPolicy::IfAbsent(&value)
        };
        apply_user_agent(&mut prepared.provider_request.headers, policy);
        if self.native_anthropic_endpoint_selected(prepared) {
            if let Some(metadata) = &self.anthropic_client_metadata {
                if let Some(draft) = prepared.wire_draft.as_mut() {
                    draft.set_http1_header_layout(Some(
                        lingxi_llm_client::Http1HeaderLayout::NativeFetch,
                    ));
                }
                let mut metadata = metadata.clone();
                metadata.session_id = prepared.request_session_id.clone();
                lingxi_llm_client::providers::anthropic::request_policy::apply_client_metadata(
                    &mut prepared.provider_request.headers,
                    &metadata,
                );
            }
        }
    }

    fn native_anthropic_endpoint_selected(&self, prepared: &crate::PreparedLlmCall) -> bool {
        // NativeFetch layout and client-identity headers need an explicit host
        // selection. Request-body policy is admitted separately below.
        if self.native_anthropic_api_base_url.is_none() || self.anthropic_client_metadata.is_none()
        {
            return false;
        }
        self.native_anthropic_request_selected(prepared)
    }

    fn native_anthropic_request_selected(&self, prepared: &crate::PreparedLlmCall) -> bool {
        if prepared.route.protocol != crate::ProtocolFamily::AnthropicMessages
            || prepared.route.resolved_route.provider_id != crate::ProviderId::AnthropicFirstParty
        {
            return false;
        }
        let Some(profile) = self.client().prompt_cache_profile(
            &prepared.route.resolved_route.request_model,
            Some(&prepared.route.resolved_route.profile_name),
        ) else {
            return false;
        };
        let configured_base_url = self
            .native_anthropic_api_base_url
            .as_deref()
            .unwrap_or(NATIVE_ANTHROPIC_FIRST_PARTY_BASE_URL);
        profile.base_url.trim_end_matches('/') == configured_base_url.trim_end_matches('/')
            && lingxi_llm_client::providers::anthropic::request_policy::messages_request_matches_base_url(
                configured_base_url,
                &prepared.provider_request.url,
            )
    }

    fn native_anthropic_endpoint_fingerprint(
        &self,
        model: &str,
        profile: Option<&str>,
    ) -> Option<String> {
        let configured_base_url = self
            .native_anthropic_api_base_url
            .as_deref()
            .unwrap_or(NATIVE_ANTHROPIC_FIRST_PARTY_BASE_URL);
        let route = self.client().resolve_media_route(model, profile).ok()?.main;
        if route.provider_id != crate::ProviderId::AnthropicFirstParty
            || self.client().protocol_for_model(model, profile).ok()
                != Some(crate::ProtocolFamily::AnthropicMessages)
        {
            return None;
        }
        let selected_profile = self
            .client()
            .prompt_cache_profile(model, Some(&route.profile_name))?;
        (selected_profile.base_url.trim_end_matches('/')
            == configured_base_url.trim_end_matches('/'))
        .then(|| {
            lingxi_llm_client::files::provider_file_endpoint_fingerprint(&selected_profile.base_url)
        })
    }

    fn native_api_system_route(&self, model: &str, profile: Option<&str>) -> bool {
        self.client().native_api_system_route(model, profile)
            && self
                .native_anthropic_endpoint_fingerprint(model, profile)
                .is_some()
    }

    fn native_per_turn_effort_route(&self, model: &str, profile: Option<&str>) -> bool {
        self.native_api_system_route(model, profile)
            || self.client().protocol_for_model(model, profile).ok()
                == Some(crate::ProtocolFamily::FoundryClaude)
    }

    fn native_main_thinking_policy_route(
        &self,
        model: &str,
        profile: Option<&str>,
        query_source: PromptCacheQuerySource<'_>,
    ) -> bool {
        let PromptCacheQuerySource::Named(source) = query_source else {
            return false;
        };
        if query_source_category(Some(source)) != Some(QuerySourceCategory::Main) {
            return false;
        }
        self.client()
            .resolve_media_route(model, profile)
            .ok()
            .is_some_and(|route| {
                self.client()
                    .protocol_for_model(model, Some(&route.main.profile_name))
                    .ok()
                    .is_some_and(|protocol| {
                        is_native_main_anthropic_route(&route.main.provider_id, protocol)
                            && native_adaptive_provider_default(&route.main.provider_id, protocol)
                                .is_some()
                    })
            })
    }

    /// Port of claude-code's `B0t` (2.1.207): parse `CLAUDE_CODE_EXTRA_BODY` into a
    /// JSON object to be spread into the outgoing Anthropic-family request body.
    ///
    /// * Non-object env value → the object is ignored and an error is logged with
    ///   the byte-exact claude-code string
    ///   `CLAUDE_CODE_EXTRA_BODY env var must be a JSON object, but was given {t}`.
    /// * A parse failure logs `Error parsing CLAUDE_CODE_EXTRA_BODY: {err}`.
    /// * `betas` (claude-code's `ol` arg — the bedrock/body beta list, empty on the
    ///   first-party path where betas ride the `anthropic-beta` header) is folded
    ///   into `anthropic_beta`: append-dedupe when the extra body already carries
    ///   that array, else set it.
    ///
    /// Kept under the original `CLAUDE_CODE_` env name (like the sibling
    /// `CLAUDE_CODE_EXTRA_METADATA` at [`ApiService::build_api_metadata_user_id`])
    /// — these are wire-parity vars preserved verbatim through the `LINGXI_` rename.
    #[cfg(test)]
    fn parse_extra_body(betas: &[String]) -> serde_json::Value {
        let payload = lingxi_llm_client::providers::anthropic::request_policy::beta_body(
            extra_body_object()
                .expect("valid extra body")
                .unwrap_or_else(|| {
                    lingxi_llm_client::protocol::JsonPayload::parse("{}")
                        .expect("empty object is valid JSON")
                }),
            betas,
        )
        .expect("beta body is valid JSON");
        serde_json::from_str(payload.as_json_source()).expect("beta body is valid JSON")
    }

    fn is_main_thinking_display_call(prepared: &crate::PreparedLlmCall) -> bool {
        prepared.anthropic_request_kind
            == lingxi_llm_client::providers::anthropic::request_policy::AnthropicRequestKind::Main
            && prepared.route.protocol == crate::ProtocolFamily::AnthropicMessages
            && prepared.route.resolved_route.provider_id == crate::ProviderId::AnthropicFirstParty
    }

    fn is_main_thinking_display_updates_call(prepared: &crate::PreparedLlmCall) -> bool {
        Self::is_main_thinking_display_call(prepared)
            || (prepared.anthropic_request_kind
                == lingxi_llm_client::providers::anthropic::request_policy::AnthropicRequestKind::Main
                && prepared.route.protocol == crate::ProtocolFamily::FoundryClaude)
    }

    fn is_main_anthropic_beta_request(prepared: &crate::PreparedLlmCall) -> bool {
        prepared.anthropic_request_kind
            == lingxi_llm_client::providers::anthropic::request_policy::AnthropicRequestKind::Main
            && Self::is_anthropic_family_protocol(&prepared.route.protocol)
    }

    fn request_beta_tokens(prepared: &crate::PreparedLlmCall) -> Vec<String> {
        let mut betas = prepared.computed_beta_headers.clone();
        if prepared.route.protocol == crate::ProtocolFamily::BedrockClaude {
            if let Some(length) = prepared
                .provider_request
                .body_json
                .array_len("/anthropic_beta")
            {
                for index in 0..length {
                    if let Some(beta) = prepared
                        .provider_request
                        .body_json
                        .array_item_at("/anthropic_beta", index)
                        .and_then(|item| item.string_at(""))
                    {
                        betas.push(beta);
                    }
                }
            }
        }
        betas
    }

    fn capture_native_beta_rejection_candidates(
        &self,
        prepared: &mut crate::PreparedLlmCall,
        provider: Option<Provider>,
        endpoint: Endpoint,
        context_hint_beta: bool,
        display_updates_applied: bool,
    ) -> Result<(), LlmError> {
        if !Self::is_main_anthropic_beta_request(prepared) || provider.is_none() {
            prepared.native_beta_rejection_candidates.clear();
            return Ok(());
        }

        // Native's `oT` is computed before spreading caller extra-body fields.
        // Recompute it from Host's exact provider/model context even when a
        // caller `betas` field suppresses the generated wire header. The
        // existing provider helper owns the beta admission algorithm; the SDK
        // owns parsing and rejection classification.
        // The provider helper only reads the request header map. Start with an
        // empty request so neither profile.extra.headers nor any other
        // caller-owned beta header is mistaken for Native's computed list.
        let mut candidate_request = crate::ProviderRequest::default();
        if let Some(provider) = provider {
            let context = self.beta_context(prepared).with_context_hint(
                context_hint_beta
                    || lingxi_llm_client::providers::anthropic::request_policy::has_field_path(
                        &prepared.provider_request.body_json,
                        &["context_hint"],
                    ),
            );
            // Native calls `zdr` before it materializes Ww/oT, so an admitted
            // structured-output beta belongs in this snapshot. The SDK's
            // fixed `iNe` registry still decides whether it can be rejected.
            let custom_betas = self.custom_cli_betas_for_header(prepared);
            apply_beta_header_with_auth_and_custom(
                &mut candidate_request,
                provider,
                endpoint,
                &context,
                self.effective_subscriber().is_subscriber,
                &custom_betas,
            );
        }

        let fast_identity =
            self.fast_rejection_identity(&prepared.route.resolved_route.request_model);
        let model_unsupported_identity = self.model_unsupported_identity(prepared);
        candidate_request.body_json = lingxi_llm_client::protocol::JsonPayload::parse("{}")
            .expect("empty candidate body is valid JSON");
        lingxi_llm_client::providers::anthropic::beta_repair::apply_rejections(
            &mut candidate_request.headers,
            &mut candidate_request.body_json,
            &prepared.beta_rejection_state,
            Some(&fast_identity),
            Some(&model_unsupported_identity),
            &lingxi_llm_client::providers::anthropic::beta_repair::ModelBetaRejections::for_process(
            ),
        )
        .map_err(crate::upstream::error)?;

        if display_updates_applied {
            use lingxi_llm_client::providers::anthropic::beta_repair;
            let mut betas = beta_repair::request_betas(&candidate_request.headers);
            betas.retain(|beta| beta != crate::model::betas::REDACT_THINKING);
            if !betas.iter().any(|beta| {
                beta == lingxi_llm_client::providers::anthropic::thinking_display::UPDATES_BETA
            }) {
                betas.push(
                    lingxi_llm_client::providers::anthropic::thinking_display::UPDATES_BETA.into(),
                );
            }
            lingxi_llm_client::providers::anthropic::request_policy::set_header(
                &mut candidate_request.headers,
                "anthropic-beta",
                &betas.join(","),
            );
        }

        let afk_admitted = self.beta_context(prepared).afk_mode;
        Self::append_native_afk_beta_to_headers(
            prepared.route.protocol,
            prepared.anthropic_request_kind,
            afk_admitted,
            &mut candidate_request.headers,
        );
        prepared.native_beta_rejection_candidates =
            lingxi_llm_client::providers::anthropic::beta_repair::request_betas(
                &candidate_request.headers,
            );
        Ok(())
    }

    fn native_beta_rejection_candidates(prepared: &crate::PreparedLlmCall) -> Vec<String> {
        prepared.native_beta_rejection_candidates.clone()
    }

    fn request_header_beta_tokens(prepared: &crate::PreparedLlmCall) -> Vec<String> {
        lingxi_llm_client::providers::anthropic::beta_repair::request_betas(
            &prepared.provider_request.headers,
        )
    }

    /// Native-owned Bedrock body betas before the `CLAUDE_CODE_EXTRA_BODY`
    /// spread: model policy plus route-filtered CLI additions that Bedrock
    /// requires in `anthropic_beta`. Arbitrary extra-body values are excluded.
    fn planned_bedrock_body_betas(&self, prepared: &crate::PreparedLlmCall) -> Vec<String> {
        if prepared.route.protocol != crate::ProtocolFamily::BedrockClaude {
            return Vec::new();
        }
        let mut betas = bedrock_extra_body_betas(&self.beta_context(prepared));
        for beta in self.custom_cli_betas(prepared) {
            if crate::model::betas::BEDROCK_EXTRA_PARAMS_HEADERS.contains(&beta.as_str())
                && !betas.iter().any(|existing| existing == &beta)
            {
                betas.push(beta);
            }
        }
        betas
    }

    /// Native's `DJe`: planned beta membership is recorded from the final
    /// host/header producer plus the Bedrock body producer set above, before
    /// the `CLAUDE_CODE_EXTRA_BODY` spread. A token that appears only in an
    /// arbitrary extra-body array is not a planned beta request.
    fn capture_planned_native_beta_context(&self, prepared: &mut crate::PreparedLlmCall) {
        let generated_body = self.planned_bedrock_body_betas(prepared);
        let suppressed = prepared.context_1m_beta_suppressed;
        let mut header = prepared
            .computed_beta_headers
            .iter()
            .filter(|beta| !suppressed || beta.as_str() != crate::model::betas::CONTEXT_1M)
            .cloned()
            .collect::<Vec<_>>();
        if prepared.native_thinking_binding_controls_beta_requested == Some(true)
            && !header.iter().any(|beta| {
                beta == lingxi_llm_client::providers::anthropic::beta_repair::Beta::ThinkingBindingControls.header()
            })
        {
            header.push(
                lingxi_llm_client::providers::anthropic::beta_repair::Beta::ThinkingBindingControls
                    .header()
                    .to_owned(),
            );
        }
        prepared.planned_native_beta_context = Some(crate::client::PlannedNativeBetaContext {
            header,
            generated_body: generated_body
                .into_iter()
                .filter(|beta| !suppressed || beta.as_str() != crate::model::betas::CONTEXT_1M)
                .collect(),
        });
    }

    /// Reconcile Native's source-backed TBC producer after Host request policy
    /// has finished. The SDK's late RequestDraft setter emits the header only
    /// for Some(true); a custom header by itself never upgrades this fact.
    fn update_native_thinking_binding_controls_beta_fact(
        &self,
        prepared: &mut crate::PreparedLlmCall,
    ) {
        use crate::model::thinking_binding_controls::{
            evaluate, Facts, ProviderRoute, RegistrationEffect,
        };

        if !Self::is_main_anthropic_beta_request(prepared) {
            return;
        }
        // An explicit false is this query's final no-membership fact (including
        // QEE suppression). Do not re-evaluate it against a reset state during
        // a retry and accidentally re-add TBC to this query.
        if prepared.native_thinking_binding_controls_beta_requested == Some(false) {
            Self::remove_beta_header_token(
                prepared,
                lingxi_llm_client::providers::anthropic::beta_repair::Beta::ThinkingBindingControls
                    .header(),
            );
            return;
        }
        let provider = match (
            &prepared.route.resolved_route.provider_id,
            prepared.route.protocol,
        ) {
            (crate::ProviderId::AnthropicFirstParty, crate::ProtocolFamily::AnthropicMessages) => {
                Some(ProviderRoute::FirstParty)
            }
            (crate::ProviderId::FoundryClaude, crate::ProtocolFamily::FoundryClaude) => {
                Some(ProviderRoute::Foundry)
            }
            (crate::ProviderId::BedrockClaude, crate::ProtocolFamily::BedrockClaude) => {
                Some(ProviderRoute::Bedrock)
            }
            (crate::ProviderId::VertexClaude, crate::ProtocolFamily::VertexClaude) => {
                Some(ProviderRoute::Vertex)
            }
            _ => None,
        };
        let tbc_state = prepared
            .native_thinking_binding_controls_attempt
            .as_ref()
            .map(|attempt| attempt.state());
        let bedrock_canonical = (provider == Some(ProviderRoute::Bedrock)).then(|| {
            crate::model::betas::beta_canonical(&prepared.route.resolved_route.request_model)
        });
        let (first_party_kxt_eligible, first_party_endpoint_eligible) = if provider
            == Some(ProviderRoute::FirstParty)
        {
            let route_base_url = self
                .client()
                .prompt_cache_profile(
                    &prepared.route.resolved_route.request_model,
                    Some(&prepared.route.resolved_route.profile_name),
                )
                .map(|profile| profile.base_url);
            let process_base_url = std::env::var_os("ANTHROPIC_BASE_URL");
            let configured_base_url = native_tbc_effective_base_url(
                route_base_url.as_deref(),
                process_base_url.as_deref(),
            );
            let configured_base_url = configured_base_url.as_deref().map(std::ffi::OsStr::new);
            let tf = native_tbc_first_party_tf(configured_base_url);
            let process_assume = std::env::var_os("_CLAUDE_CODE_ASSUME_FIRST_PARTY_BASE_URL");
            let captured_managed_assume = self
                .native_system_prefix_snapshot()
                .map(|prefix| prefix.assume_first_party_base_url);
            let assume =
                native_tbc_first_party_assume(process_assume.as_deref(), captured_managed_assume);
            (
                native_tbc_first_party_kxt(
                    native_tbc_first_party_base_url_is_defined(configured_base_url),
                    tf,
                ),
                native_tbc_first_party_sl(tf, assume),
            )
        } else {
            (None, None)
        };
        let facts = Facts {
            provider,
            // Native excludes only disabled thinking with mechanical=true.
            // Enabled/adaptive proves this conjunction false even when the
            // independent mechanical source is unavailable to utility callers.
            mechanically_disabled: if prepared.native_thinking_request_type_disabled == Some(false) {
                Some(false)
            } else {
                prepared.native_thinking_mechanically_disabled
            },
            request_type_disabled: prepared.native_thinking_request_type_disabled,
            simulated_proxy_usage: Some(crate::structured_output::bool_environment(
                "CLAUDE_CODE_SIMULATE_PROXY_USAGE",
            )),
            experimental_betas_disabled: Some(
                crate::model::thinking_binding_controls::native_experimental_betas_disabled(),
            ),
            hipaa_tainted: Some(lingxi_core::host::compliance_taints::is_tainted("hipaa")),
            sent_before: tbc_state.as_ref().map(|state| state.beta_sent),
            rejected_before: Some(
                tbc_state.as_ref().is_some_and(|state| state.beta_rejected)
                    || prepared.beta_rejection_state.rejected(
                        lingxi_llm_client::providers::anthropic::beta_repair::Beta::ThinkingBindingControls,
                    ),
            ),
            // Without an explicit parsed ANTHROPIC_BASE_URL, Native KXt may
            // depend on bd()/h3() and selected-profile state. Only the
            // request's captured non-empty API key proves h3() false; other
            // credential kinds remain unknown.
            first_party_h3: prepared.native_tbc_first_party_h3,
            first_party_kxt_eligible,
            first_party_endpoint_eligible,
            bedrock_base_url_override_defined: Some(
                std::env::var_os("ANTHROPIC_BEDROCK_BASE_URL").is_some(),
            ),
            vertex_base_url_override_defined: Some(
                std::env::var_os("ANTHROPIC_VERTEX_BASE_URL").is_some(),
            ),
            bedrock_native_canonical_model: bedrock_canonical.as_deref(),
        };
        let rejected_before = facts.rejected_before == Some(true);
        let evaluation = evaluate(&facts);
        if evaluation.registration == RegistrationEffect::RegisteredBeforeDispatch {
            if let Some(attempt) = prepared.native_thinking_binding_controls_attempt.as_ref() {
                attempt.mark_beta_sent();
            }
        } else if evaluation.registration == RegistrationEffect::RefusedByConversationState {
            if let Some(attempt) = prepared.native_thinking_binding_controls_attempt.as_ref() {
                attempt.refuse_beta();
            }
        }
        prepared.native_thinking_binding_controls_beta_requested = evaluation.kc.or_else(|| {
            prepared
                .native_thinking_binding_controls_beta_requested
                .filter(|requested| !requested)
        });
        if rejected_before
            || evaluation.registration == RegistrationEffect::RefusedByConversationState
        {
            prepared.native_thinking_binding_controls_beta_requested = Some(false);
            Self::remove_beta_header_token(
                prepared,
                lingxi_llm_client::providers::anthropic::beta_repair::Beta::ThinkingBindingControls
                    .header(),
            );
        }
    }

    fn remove_beta_header_token(prepared: &mut crate::PreparedLlmCall, beta: &str) {
        if let Some((name, value)) = prepared
            .provider_request
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("anthropic-beta"))
            .map(|(name, value)| (name.clone(), value.clone()))
        {
            let kept = value
                .split(',')
                .map(str::trim)
                .filter(|candidate| *candidate != beta)
                .collect::<Vec<_>>();
            if kept.is_empty() {
                prepared.provider_request.headers.remove(&name);
            } else {
                prepared
                    .provider_request
                    .headers
                    .insert(name, kept.join(","));
            }
        }
        prepared
            .computed_beta_headers
            .retain(|candidate| candidate != beta);
    }

    fn native_context_1m_planned(prepared: &crate::PreparedLlmCall) -> bool {
        prepared
            .planned_native_beta_context
            .as_ref()
            .is_some_and(|planned| planned.contains(crate::model::betas::CONTEXT_1M))
    }

    /// The `kc && oT.includes(uB.header)` portion of Native `Tp`; the caller
    /// also applies `!U6` and checks the finalized sent header. Bedrock body
    /// betas are not part of `oT` and cannot satisfy this condition.
    fn native_thinking_binding_controls_planned(prepared: &crate::PreparedLlmCall) -> bool {
        const THINKING_BINDING_CONTROLS: &str = "thinking-binding-controls-2026-08-01";
        prepared.native_thinking_binding_controls_beta_requested == Some(true)
            && prepared
                .planned_native_beta_context
                .as_ref()
                .is_some_and(|planned| planned.header_contains(THINKING_BINDING_CONTROLS))
    }

    fn native_thinking_type_key(
        request: &LlmRequest,
        provider_id: &crate::ProviderId,
        protocol: crate::ProtocolFamily,
        profile_name: &str,
    ) -> NativeThinkingTypeKey {
        NativeThinkingTypeKey {
            provider_id: provider_id.clone(),
            protocol,
            profile_name: profile_name.to_owned(),
            logical_model_utf16: native_request_model_identity(request),
        }
    }

    /// Re-resolve the ordinary Native main thinking body from the live base,
    /// nullable overlay, route-scoped type latch, and selected output ceiling.
    /// This runs before each preparation so overflow/output-budget retries keep
    /// the SDK provenance paired with the actual encoded `max_tokens` value.
    fn apply_native_main_thinking_policy(&self, request: &mut LlmRequest) -> Result<(), LlmError> {
        if request_query_source_category(request) != Some(QuerySourceCategory::Main)
            || request.execution.anthropic_request_kind
                != lingxi_llm_client::providers::anthropic::request_policy::AnthropicRequestKind::Main
        {
            return Ok(());
        }

        let route = self
            .client()
            .resolve_media_route(&request.input.model, request.profile.as_deref())?
            .main;
        let profile_name = route.profile_name.clone();
        let protocol = self
            .client()
            .protocol_for_model(&request.input.model, Some(&profile_name))?;
        if !is_native_main_anthropic_route(&route.provider_id, protocol) {
            return Ok(());
        }
        let Some(provider_default) = native_adaptive_provider_default(&route.provider_id, protocol)
        else {
            return Ok(());
        };

        let state = request
            .execution
            .native_thinking_state_snapshot
            .unwrap_or_else(|| self.thinking_state());
        // Native Lsn normalization and its provenance are resolved separately.
        request.execution.automatic_thinking_budget = false;
        let request_type_disabled = state.native_request_type_disabled();
        request.execution.native_thinking_request_type_disabled = request_type_disabled;
        // This is a standard Native Main request after the exact route fence;
        // the host has no mechanical-disable producer for this path. Preserve
        // the source distinction between a user-selected Disabled type and a
        // mechanical disable so Native `Kn` can still evaluate its beta gate.
        request.execution.native_thinking_mechanically_disabled = Some(false);
        let key =
            Self::native_thinking_type_key(request, &route.provider_id, protocol, &profile_name);
        let type_override = self
            .native_thinking_type_overrides
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .copied();
        let configured_disabled = state.explicitly_disabled()
            || !crate::model::thinking::session_thinking_active(state.base())
            || !crate::model::thinking::model_supports_thinking(&route.request_model)
            || request_type_disabled == Some(true);
        if configured_disabled {
            request.set_reasoning(None);
            request.execution.native_lsn_manual_budget = None;
            request.input.temperature =
                if crate::model::thinking::model_sends_temperature(&route.request_model) {
                    Some(1.0)
                } else {
                    None
                };
            if let Some(context) = request.execution.anthropic_context_management.as_mut() {
                context.has_thinking = false;
            }
            return Ok(());
        }

        let model_option_capability = self.native_model_option_capability_for_route(
            request,
            &route.provider_id,
            protocol,
            &profile_name,
            "adaptive_thinking",
        );
        let model_capabilities = std::env::var(branding::MODEL_CAPABILITIES_ENV).ok();
        let adaptive_default = crate::model::thinking::native_adaptive_default_from_inputs(
            &route.request_model,
            model_option_capability,
            model_capabilities.as_deref(),
            provider_default,
        );
        let use_adaptive = match type_override {
            Some(lingxi_llm_client::protocol::NativeThinkingTypeRejection::Adaptive) => true,
            Some(lingxi_llm_client::protocol::NativeThinkingTypeRejection::Enabled) => false,
            None => adaptive_default,
        };
        request.execution.native_thinking_request_type_disabled = Some(false);
        request.input.temperature = None;
        if let Some(context) = request.execution.anthropic_context_management.as_mut() {
            context.has_thinking = true;
        }
        if use_adaptive {
            request.set_reasoning(Some(crate::ReasoningConfig::Adaptive));
            request.execution.native_lsn_manual_budget = None;
            return Ok(());
        }

        let resolved_output = self
            .client()
            .resolve_output_budget_in(
                &request.input.model,
                Some(&profile_name),
                request.input.max_tokens,
            )?
            .value
            .ok_or_else(|| LlmError::InvalidRequest {
                message: "Native Claude request has no resolved output-token budget".into(),
            })?;
        let selected_model_upper_limit = self
            .client()
            .output_token_limits_in(&request.input.model, Some(&profile_name))?
            .max_output_tokens;
        let budget = state.native_enabled_budget(resolved_output, selected_model_upper_limit);
        request.set_reasoning(Some(crate::ReasoningConfig::Enabled {
            budget_tokens: budget,
        }));
        request.execution.native_lsn_manual_budget = Some(
            lingxi_llm_client::client::NativeLsnManualBudget::new(budget, Some(resolved_output)),
        );
        Ok(())
    }

    /// Store the exact Native `tae` target before checking its dedicated
    /// one-shot repair gate. Repeated matching errors still
    /// update the service-lifetime per-model latch, but only the first one can
    /// claim its dedicated retry.
    fn record_native_thinking_type_rejection(
        &self,
        request: &LlmRequest,
        prepared: &crate::PreparedLlmCall,
        error: &LlmError,
        status: u16,
        retry_scope: &ModelCallRetryScope,
    ) -> bool {
        if status != 400
            || request_query_source_category(request) != Some(QuerySourceCategory::Main)
            || request.execution.anthropic_request_kind
                != lingxi_llm_client::providers::anthropic::request_policy::AnthropicRequestKind::Main
            || !is_native_main_anthropic_route(
                &prepared.route.resolved_route.provider_id,
                prepared.route.protocol,
            )
        {
            return false;
        }
        let Some(rejected) = error
            .native_anthropic_error_facts()
            .and_then(|facts| facts.native_thinking_type_rejection)
        else {
            return false;
        };
        // Native `tae` retries with the opposite mode from the one the SDK
        // reports as rejected: adaptive → enabled, enabled → adaptive.
        let target = match rejected {
            lingxi_llm_client::protocol::NativeThinkingTypeRejection::Adaptive => {
                lingxi_llm_client::protocol::NativeThinkingTypeRejection::Enabled
            }
            lingxi_llm_client::protocol::NativeThinkingTypeRejection::Enabled => {
                lingxi_llm_client::protocol::NativeThinkingTypeRejection::Adaptive
            }
        };
        let key = Self::native_thinking_type_key(
            request,
            &prepared.route.resolved_route.provider_id,
            prepared.route.protocol,
            &prepared.route.resolved_route.profile_name,
        );
        self.native_thinking_type_overrides
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key, target);

        let state = request
            .execution
            .native_thinking_state_snapshot
            .unwrap_or_else(|| self.thinking_state());
        if state.explicitly_disabled()
            || !crate::model::thinking::session_thinking_active(state.base())
            || !crate::model::thinking::model_supports_thinking(
                &prepared.route.resolved_route.request_model,
            )
            || request.execution.native_thinking_request_type_disabled == Some(true)
        {
            return false;
        }
        retry_scope.take_native_thinking_type_retry()
    }

    /// Native `U6`: among the provider identities currently represented by
    /// Harness, first-party and Foundry take the first-party-family branch;
    /// Bedrock and Vertex take the third-party branch. Anthropic AWS/GCP have
    /// no corresponding Harness route identity and are intentionally unknown.
    fn native_thinking_binding_controls_u6(prepared: &crate::PreparedLlmCall) -> Option<bool> {
        match (
            &prepared.route.resolved_route.provider_id,
            prepared.route.protocol,
        ) {
            (crate::ProviderId::AnthropicFirstParty, crate::ProtocolFamily::AnthropicMessages)
            | (crate::ProviderId::FoundryClaude, crate::ProtocolFamily::FoundryClaude) => {
                Some(true)
            }
            (crate::ProviderId::BedrockClaude, crate::ProtocolFamily::BedrockClaude)
            | (crate::ProviderId::VertexClaude, crate::ProtocolFamily::VertexClaude) => Some(false),
            _ => None,
        }
    }

    /// Native `QEe`'s ordinary request path. The SDK reports only source
    /// classifiers (`nNe`, `aMt`, and `xL`) for a prepared request that carried
    /// the TBC beta. `nNe` applies on every route; `aMt` and `xL` are accepted
    /// only outside Native's `U6` provider group. HQ's separate broad unknown
    /// HTTP-400 stage is deliberately not inferred here.
    fn native_thinking_binding_controls_qee_refusal(
        prepared: &crate::PreparedLlmCall,
        error: &LlmError,
        status: u16,
    ) -> bool {
        if status != 400
            || !Self::native_thinking_binding_controls_planned(prepared)
            || !Self::request_header_beta_tokens(prepared).iter().any(|beta| {
                beta == lingxi_llm_client::providers::anthropic::beta_repair::Beta::ThinkingBindingControls
                    .header()
            })
        {
            return false;
        }
        let Some(facts) = error.native_anthropic_error_facts() else {
            return false;
        };
        if facts.native_thinking_binding_controls_beta_requested != Some(true) {
            return false;
        }
        let Some(evidence) = facts
            .native_thinking_binding_controls_error_evidence
            .as_ref()
        else {
            return false;
        };
        evidence.explicit_refusal
            || Self::native_thinking_binding_controls_u6(prepared) == Some(false)
                && (evidence.token_refusal || evidence.invalid_beta_flag)
    }

    /// Native's `nB`: a speed-parameter rejection only contributes to `jk`
    /// when its quoted model normalizes to the original logical `X.model` and
    /// that model is a refusal-fallback target or is already in the Host's
    /// fast-rejection state. This is read-only: the fast-repair handler owns
    /// mutations and runs separately.
    fn native_hq_n_b_claim(
        &self,
        prepared: &crate::PreparedLlmCall,
        error: &LlmError,
        status: u16,
        body: &lingxi_llm_client::protocol::JsonPayload,
    ) -> Option<bool> {
        let facts = error.native_anthropic_error_facts()?;
        let model_source = facts.native_hq_model_source.as_ref()?;
        let model_units = model_source.root_string_code_units()?;
        let model = String::from_utf16(&model_units).ok()?;
        let normalized_status = if status == 422 { 400 } else { status };
        let matches_speed_rejection =
            lingxi_llm_client::providers::anthropic::error_recognition::speed_rejected_for(
                normalized_status,
                body,
                &model,
                |name| self.fast_rejection_identity(name),
            );
        let target = prepared
            .refusal_fallback_context
            .as_ref()
            .is_some_and(|context| {
                context.is_target(&model, |name| self.fast_rejection_identity(name))
            });
        let known_rejected = lingxi_core::host::fast_mode::ModelRejections::for_process()
            .known_rejected(&self.fast_rejection_identity(&model));
        native_hq_n_b_claim_from_facts(
            Some(matches_speed_rejection),
            Some(target),
            Some(known_rejected),
        )
    }

    /// Native's `jk = kYe || nB`. The SDK supplies the 15 exact response
    /// predicates; the prefix-lock healing marker is absent from Harness, so
    /// an AL-only match remains unknown instead of being treated as false.
    fn native_hq_jk_claim(
        &self,
        prepared: &crate::PreparedLlmCall,
        error: &LlmError,
        status: u16,
        body: &lingxi_llm_client::protocol::JsonPayload,
    ) -> Option<bool> {
        let facts = error.native_anthropic_error_facts()?;
        let k_ye = facts
            .native_hq_hrn15_evidence
            .as_ref()
            .and_then(|hrn15| hrn15.aggregate_claim(None));
        let n_b = self.native_hq_n_b_claim(prepared, error, status, body);
        native_hq_j_k_claim_from_facts(k_ye, n_b)
    }

    /// Native's later `HQ` broad QEE fallback. It is reached only for an
    /// original HTTP 400, after the ordinary context-1m RZe and explicit TBC
    /// QEE checks. Require a planned and actually sent TBC header, known
    /// `gB=false`, and known `jk=false`; unknown claims never become negatives.
    fn native_thinking_binding_controls_hq_unknown_refusal(
        &self,
        prepared: &crate::PreparedLlmCall,
        error: &LlmError,
        status: u16,
        body: &lingxi_llm_client::protocol::JsonPayload,
    ) -> bool {
        let Some(facts) = error.native_anthropic_error_facts() else {
            return false;
        };
        let g_b = facts
            .native_hq_known_error_evidence
            .as_ref()
            .filter(|evidence| evidence.normalized_status == 400)
            .and_then(|evidence| evidence.aggregate_claim());
        let j_k = self.native_hq_jk_claim(prepared, error, status, body);
        let gate = NativeHqQeeGate {
            original_status: status,
            u6: Self::native_thinking_binding_controls_u6(prepared),
            planned_tbc_header: Self::native_thinking_binding_controls_planned(prepared),
            actual_tbc_header: Self::request_header_beta_tokens(prepared)
                .iter()
                .any(|beta| {
                    beta == lingxi_llm_client::providers::anthropic::beta_repair::Beta::ThinkingBindingControls
                        .header()
                }),
            requested_tbc: facts.native_thinking_binding_controls_beta_requested,
            g_b,
            j_k,
        };
        if !gate.should_retry() {
            return false;
        }
        true
    }

    /// Native `Wm(nt, uB)`: rejection is conversation-local, drops only this
    /// exact header token, and explicitly clears the SDK's late producer fact
    /// so request sealing cannot restore it on the retry.
    fn refuse_native_thinking_binding_controls(
        request: &mut LlmRequest,
        prepared: &mut crate::PreparedLlmCall,
    ) {
        match (
            prepared.thinking_recovery_scope.as_ref(),
            prepared.native_thinking_binding_controls_attempt.as_ref(),
        ) {
            (Some(scope), Some(attempt)) => {
                scope.refuse_native_thinking_binding_controls_beta_for_attempt(attempt);
            }
            (_, Some(attempt)) => attempt.refuse_beta(),
            _ => {}
        }
        request
            .execution
            .native_thinking_binding_controls_beta_requested = Some(false);
        prepared.native_thinking_binding_controls_beta_requested = Some(false);

        Self::remove_beta_header_token(
            prepared,
            lingxi_llm_client::providers::anthropic::beta_repair::Beta::ThinkingBindingControls
                .header(),
        );
    }

    fn request_has_native_tool_change(prepared: &crate::PreparedLlmCall) -> bool {
        let body = &prepared.provider_request.body_json;
        let Some(messages) = body.array_len("/messages") else {
            return false;
        };
        (0..messages).any(|message_index| {
            let message_pointer = format!("/messages/{message_index}");
            if body
                .string_at(&format!("{message_pointer}/role"))
                .as_deref()
                != Some("system")
            {
                return false;
            }
            let content_pointer = format!("{message_pointer}/content");
            body.array_len(&content_pointer).is_some_and(|blocks| {
                (0..blocks).any(|block_index| {
                    matches!(
                        body.string_at(&format!("{content_pointer}/{block_index}/type"))
                            .as_deref(),
                        Some("tool_addition" | "tool_removal")
                    )
                })
            })
        })
    }

    fn native_tool_change_block_type_unknown(
        status: u16,
        body: &lingxi_llm_client::protocol::JsonPayload,
    ) -> bool {
        if !matches!(status, 400 | 422) {
            return false;
        }
        let message = body.string_at("/error/message").unwrap_or_default();
        ["Input tag 'tool_addition'", "Input tag 'tool_removal'"]
            .iter()
            .any(|tag| message.contains(tag))
    }

    fn settle_thinking_display_probe(
        prepared: &crate::PreparedLlmCall,
        scope: &ModelCallRetryScope,
    ) {
        if Self::is_main_thinking_display_call(prepared) {
            scope.display_probe_succeeded(&prepared.beta_rejection_state);
        }
    }

    /// Native's streaming `Kie` branch runs before the context/TBC error
    /// handlers. Restrict it to the admitted AFK producer and actual request
    /// token so an arbitrary extra-body beta cannot acquire Kie's retry order.
    fn probe_native_stream_afk_error(
        &self,
        prepared: &crate::PreparedLlmCall,
        status: u16,
        body: &lingxi_llm_client::protocol::JsonPayload,
    ) -> bool {
        use lingxi_llm_client::providers::anthropic::beta_repair;

        if status != 400
            || !Self::is_main_anthropic_beta_request(prepared)
            || !self.beta_context(prepared).afk_mode
        {
            return false;
        }

        let sent = Self::request_beta_tokens(prepared);
        let afk_header = beta_repair::Beta::AfkMode.header();
        if !sent.iter().any(|beta| beta == afk_header) {
            return false;
        }
        let Some(afk_rejection) = beta_repair::request_rejections(status, body, &sent)
            .into_iter()
            .find(|rejection| rejection.beta == beta_repair::Beta::AfkMode)
        else {
            return false;
        };

        let model_key = self.fast_rejection_identity(&prepared.route.resolved_route.request_model);
        beta_repair::reject_named(
            std::slice::from_ref(&afk_rejection),
            &prepared.beta_rejection_state,
            Some(&model_key),
            &beta_repair::ModelBetaRejections::for_process(),
        );
        true
    }

    /// Try the SDK's unclaimed display repair before ordinary API retries.
    fn probe_thinking_display_error(
        &self,
        prepared: &crate::PreparedLlmCall,
        scope: &ModelCallRetryScope,
        status: u16,
        body: &lingxi_llm_client::protocol::JsonPayload,
    ) -> bool {
        use lingxi_llm_client::providers::anthropic::thinking_display;
        if !Self::is_main_anthropic_beta_request(prepared) {
            return false;
        }
        let sent = Self::request_beta_tokens(prepared);
        let candidates = Self::native_beta_rejection_candidates(prepared);
        use lingxi_llm_client::providers::anthropic::beta_repair;
        let model_key = self.fast_rejection_identity(&prepared.route.resolved_route.request_model);
        let named = beta_repair::request_rejections(status, body, &candidates)
            .into_iter()
            // Native's `iNe` registry omits TBC; its refusals are handled by
            // the QEE-specific typed evidence path below, never generic named
            // or model-wide beta rejection. AFK is handled by the earlier
            // streaming-only Kie preflight and is never a generic beta repair.
            .filter(|rejection| {
                !matches!(
                    rejection.beta,
                    beta_repair::Beta::ThinkingBindingControls | beta_repair::Beta::AfkMode
                )
            })
            .collect::<Vec<_>>();
        let model_unsupported = beta_repair::model_unsupported_rejection(status, body, &candidates);
        let mctc_header_refused = named
            .iter()
            .any(|rejection| rejection.beta == beta_repair::Beta::MidConversationToolChanges);
        let mctc_header_was_sent = sent
            .iter()
            .any(|header| header == beta_repair::Beta::MidConversationToolChanges.header());
        let mctc_block_refused = mctc_header_was_sent
            && model_unsupported.is_none()
            && Self::request_has_native_tool_change(prepared)
            && Self::native_tool_change_block_type_unknown(status, body);
        if mctc_header_refused || mctc_block_refused {
            if let Some(scope) = prepared.thinking_recovery_scope.as_ref() {
                scope.refuse_mid_conversation_tool_changes();
            }
        }

        if let Some(rejection) = model_unsupported {
            beta_repair::reject_model_unsupported(
                rejection,
                &self.model_unsupported_identity(prepared),
                &beta_repair::ModelUnsupportedBetaRejections::for_process(),
            );
            return true;
        }
        if !named.is_empty() {
            lingxi_llm_client::providers::anthropic::beta_repair::reject_named(
                &named, &prepared.beta_rejection_state,
                Some(&model_key),
                &lingxi_llm_client::providers::anthropic::beta_repair::ModelBetaRejections::for_process(),
            );
            return true;
        }
        if !Self::is_main_thinking_display_call(prepared) {
            return false;
        }
        let identity = self.fast_rejection_identity(&prepared.route.resolved_route.request_model);
        let admission = thinking_display::probe_admission(
            status,
            body,
            candidates
                .iter()
                .any(|beta| beta == thinking_display::UPDATES_BETA),
            Self::direct_anthropic_api_route(prepared),
            lingxi_llm_client::providers::anthropic::error_recognition::RecognitionContext {
                request_model: &prepared.route.resolved_route.request_model,
                refusal_fallback_target: prepared.refusal_fallback_context.as_ref().is_some_and(
                    |context| {
                        context.is_target(&prepared.route.resolved_route.request_model, |model| {
                            self.fast_rejection_identity(model)
                        })
                    },
                ),
                previous_fast_rejection:
                    lingxi_core::host::fast_mode::ModelRejections::for_process()
                        .known_rejected(&identity),
                prefix_heal_declined: false,
            },
            |model| self.fast_rejection_identity(model),
        );
        scope.display_probe_error(
            status,
            admission,
            &thinking_display::DisplayProbeBudget::for_process(),
        )
    }

    fn prepared_per_turn_effort(
        &self,
        prepared: &crate::PreparedLlmCall,
    ) -> Option<lingxi_core::types::utf16_json::Utf16JsonProjection> {
        let route_admitted = prepared.route.protocol == crate::ProtocolFamily::FoundryClaude
            || self.native_anthropic_request_selected(prepared);
        (prepared.anthropic_request_kind
            == lingxi_llm_client::providers::anthropic::request_policy::AnthropicRequestKind::Main
            && route_admitted
            && lingxi_llm_client::providers::anthropic::supports_per_message_effort(
                &prepared.route.resolved_route.request_model,
            ))
        .then(|| {
            prepared
                .effort_policy
                .as_ref()
                .and_then(|policy| policy.value.as_ref())
        })
        .flatten()
        .filter(|_| Self::has_native_per_turn_effort_marker(&prepared.provider_request.body_json))
        .and_then(|value| {
            lingxi_core::types::utf16_json::Utf16JsonProjection::parse(value.as_json_source()).ok()
        })
        .filter(|value| value.string_units("").is_some())
    }

    fn fast_rejection_identity(&self, model: &str) -> String {
        let lower = model.to_lowercase();
        let model = self
            .alias_to_display
            .get(model)
            .or_else(|| self.alias_to_display.get(&lower))
            .map_or(lower.as_str(), String::as_str);
        let canonical = crate::model::betas::beta_canonical(model);
        canonical
            .strip_suffix("[1m]")
            .unwrap_or(&canonical)
            .to_string()
    }

    fn model_unsupported_identity(
        &self,
        prepared: &crate::PreparedLlmCall,
    ) -> lingxi_llm_client::providers::anthropic::beta_repair::ModelUnsupportedIdentity {
        let route = &prepared.route.resolved_route;
        let provider_route = serde_json::to_string(&(
            prepared.route.protocol,
            &route.provider_id,
            &route.profile_name,
        ))
        .expect("resolved protocol route identity is serializable");
        lingxi_llm_client::providers::anthropic::beta_repair::ModelUnsupportedIdentity::new(
            provider_route,
            self.fast_rejection_identity(&route.request_model),
        )
    }

    fn repair_fast_model_rejection(
        &self,
        req: &mut LlmRequest,
        prepared: &crate::PreparedLlmCall,
        status: u16,
        body: &lingxi_llm_client::protocol::JsonPayload,
    ) -> bool {
        if req.input.service_tier != Some(lingxi_llm_client::protocol::ServiceTier::Fast) {
            return false;
        }
        if Self::is_main_thinking_display_call(prepared)
            && prepared
                .provider_request
                .body_json
                .string_at("/speed")
                .as_deref()
                != Some("fast")
        {
            return false;
        }
        if lingxi_llm_client::providers::anthropic::error_recognition::fast_not_enabled(
            status, body,
        ) {
            req.input.service_tier = None;
            return true;
        }
        if !Self::is_main_thinking_display_call(prepared) {
            return false;
        }
        let model = &prepared.route.resolved_route.request_model;
        let identity = self.fast_rejection_identity(model);
        let models = lingxi_core::host::fast_mode::ModelRejections::for_process();
        let target = prepared
            .refusal_fallback_context
            .as_ref()
            .is_some_and(|context| {
                context.is_target(model, |name| self.fast_rejection_identity(name))
            });
        if !(target || models.known_rejected(&identity))
            || !lingxi_llm_client::providers::anthropic::error_recognition::speed_rejected_for(
                status,
                body,
                model,
                |name| self.fast_rejection_identity(name),
            )
        {
            return false;
        }
        models.reject(&identity);
        req.input.service_tier = None;
        true
    }

    fn remove_context_1m_beta(prepared: &mut crate::PreparedLlmCall) {
        let Some((name, value)) = prepared
            .provider_request
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("anthropic-beta"))
            .map(|(name, value)| (name.clone(), value.clone()))
        else {
            return;
        };
        let kept = value
            .split(',')
            .map(str::trim)
            .filter(|beta| *beta != crate::model::betas::CONTEXT_1M)
            .collect::<Vec<_>>();
        if kept.is_empty() {
            prepared.provider_request.headers.remove(&name);
        } else {
            prepared
                .provider_request
                .headers
                .insert(name, kept.join(","));
        }
    }

    fn captured_request_credential(
        request: &LlmRequest,
        profile: &str,
    ) -> Option<crate::Credential> {
        let credentials = request.execution.request_credentials.as_ref()?;
        let snapshots = credentials
            .snapshots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        snapshots.get(profile)?.credential.get()?.clone()
    }
    fn captured_request_credential_revision(request: &LlmRequest, profile: &str) -> Option<u64> {
        let credentials = request.execution.request_credentials.as_ref()?;
        let snapshots = credentials
            .snapshots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let snapshot = snapshots.get(profile)?;
        if snapshot.credential.get().is_some() {
            snapshot.credential_revision.get().copied().flatten()
        } else {
            let revision = *snapshot
                .rejected_credential_revision
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            revision
        }
    }
    async fn account_auth_failure_revision(
        &self,
        request: &LlmRequest,
        error: &LlmError,
    ) -> Result<Option<u64>, LlmError> {
        let Some(profile) = request.profile.as_deref() else {
            return Ok(None);
        };
        let rejected = Self::captured_request_credential_revision(request, profile);
        self.check_account_auth_failure_revision(request, error, rejected, true)
            .await
    }
    async fn check_account_auth_failure_revision(
        &self,
        request: &LlmRequest,
        error: &LlmError,
        rejected: Option<u64>,
        check_material: bool,
    ) -> Result<Option<u64>, LlmError> {
        let Some(profile) = request.profile.as_deref() else {
            return Ok(rejected);
        };
        if matches!(
            error.classification_source(),
            LlmError::Authentication { .. } | LlmError::OAuthRefreshDead
        ) {
            let current = self
                .client()
                .current_account_credential_revision(&request.input.model, profile)
                .await?;
            if current != rejected {
                return Err(error.clone());
            }
            if let Some(credential) =
                Self::captured_request_credential(request, profile).filter(|_| check_material)
            {
                if !self
                    .client()
                    .rejected_account_credential_is_current(profile, &credential)
                    .await?
                {
                    return Err(error.clone());
                }
            }
        }
        Ok(rejected)
    }
    async fn record_pool_failure(
        &self,
        request: &LlmRequest,
        coordinator: &mut crate::accounts::AttemptCoordinator,
        error: &LlmError,
        retry_after: Option<Duration>,
    ) -> Result<bool, LlmError> {
        let revision = self.account_auth_failure_revision(request, error).await?;
        coordinator.set_rejected_credential_revision(revision);
        if matches!(
            error.classification_source(),
            LlmError::Authentication { .. }
        ) && request.profile.as_deref().is_some_and(|profile| {
            self.client().derives_account_bearer(profile)
                && Self::captured_request_credential(request, profile).is_some()
        }) {
            return Ok(coordinator.derived_token_rejected().await);
        }
        let recorded = coordinator
            .failed_with_retry_after(error, retry_after)
            .await;
        if !recorded
            && matches!(
                error.classification_source(),
                LlmError::Authentication { .. } | LlmError::OAuthRefreshDead
            )
        {
            return Err(error.clone());
        }
        Ok(recorded)
    }
    async fn record_pool_refresh_failure(
        &self,
        request: &LlmRequest,
        coordinator: &mut crate::accounts::AttemptCoordinator,
        failure: &crate::auth::provider::VersionedCredentialError,
    ) -> Result<bool, LlmError> {
        let error = &failure.error;
        let rejected = failure.credential_revision.or_else(|| {
            request
                .profile
                .as_deref()
                .and_then(|profile| Self::captured_request_credential_revision(request, profile))
        });
        let revision = self
            .check_account_auth_failure_revision(request, error, rejected, false)
            .await?;
        coordinator.set_rejected_credential_revision(revision);
        let recorded = coordinator.refresh_failed(error).await;
        if !recorded
            && matches!(
                error.classification_source(),
                LlmError::Authentication { .. } | LlmError::OAuthRefreshDead
            )
        {
            return Err(error.clone());
        }
        Ok(recorded)
    }

    fn replace_request_credential(
        request: &mut LlmRequest,
        profile: &str,
        credential: crate::auth::provider::VersionedCredential,
    ) {
        let credentials = request
            .execution
            .request_credentials
            .get_or_insert_with(crate::RequestCredentials::default);
        let snapshot = Arc::new(crate::execution::RequestCredentialSnapshot {
            profile: profile.to_owned(),
            credential: tokio::sync::OnceCell::new(),
            credential_revision: std::sync::OnceLock::new(),
            rejected_credential_revision: std::sync::Mutex::new(None),
        });
        snapshot
            .credential
            .set(Some(credential.credential))
            .expect("new request credential snapshot is empty");
        let _ = snapshot
            .credential_revision
            .set(credential.credential_revision);
        credentials
            .snapshots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(profile.to_owned(), snapshot);
    }

    async fn refresh_pool_account(
        &self,
        request: &mut LlmRequest,
        scope: &ModelCallRetryScope,
        error: &LlmError,
    ) -> Result<bool, crate::auth::provider::VersionedCredentialError> {
        if !matches!(
            error.classification_source(),
            LlmError::Authentication { .. }
        ) {
            return Ok(false);
        }
        let Some(account) = request.execution.selected_account.as_ref() else {
            return Ok(false);
        };
        let Some(profile) = request.profile.clone() else {
            return Ok(false);
        };
        let Some(rejected) = Self::captured_request_credential(request, &profile) else {
            return Ok(false);
        };
        if !matches!(
            rejected,
            crate::Credential::AnthropicOAuth { .. }
                | crate::Credential::ChatGptOAuth { .. }
                | crate::Credential::BearerToken(_)
        ) {
            return Ok(false);
        }
        let key = serde_json::to_string(account).expect("account scope");
        if !scope.take_account_renewal(key) {
            return Ok(false);
        }
        let refreshed = self
            .client()
            .refresh_rejected_account_credential(&request.input.model, Some(&profile), &rejected)
            .await?;
        if let Some(refreshed) = refreshed {
            Self::replace_request_credential(request, &profile, refreshed);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn native_context_1m_probe_refusal(
        status: u16,
        body: &lingxi_llm_client::protocol::JsonPayload,
    ) -> bool {
        if status != 400 {
            return false;
        }
        let Some(message) = body
            .string_at("/error/message")
            .or_else(|| body.string_at("/message"))
        else {
            return false;
        };
        message.contains(crate::model::betas::CONTEXT_1M)
            || message.contains("long context beta")
            || message.to_lowercase().contains("invalid beta flag")
    }

    /// Native RZe: require the context beta in the source-planned lists and
    /// the final wire request. The latter is a safety check; it cannot turn a
    /// custom `extra.body.anthropic_beta` token into planned membership.
    fn native_context_1m_ordinary_refusal(
        &self,
        prepared: &crate::PreparedLlmCall,
        status: u16,
        body: &lingxi_llm_client::protocol::JsonPayload,
    ) -> bool {
        const THINKING_BINDING_CONTROLS: &str = "thinking-binding-controls-2026-08-01";
        if status != 400
            || !Self::native_context_1m_planned(prepared)
            || !Self::request_beta_tokens(prepared)
                .iter()
                .any(|beta| beta == crate::model::betas::CONTEXT_1M)
            || !self.native_context_1m_resend_allowed(prepared)
        {
            return false;
        }
        let Some(message) = body
            .string_at("/error/message")
            .or_else(|| body.string_at("/message"))
        else {
            return false;
        };
        let explicit_context_refusal = message.contains(crate::model::betas::CONTEXT_1M)
            || message.contains("long context beta");
        let ambiguous_beta_refusal = message.to_lowercase().contains("invalid beta flag");
        let thinking_binding_controls_sent =
            Self::native_thinking_binding_controls_planned(prepared)
                && Self::native_thinking_binding_controls_u6(prepared) == Some(false)
                && Self::request_header_beta_tokens(prepared)
                    .iter()
                    .any(|beta| beta == THINKING_BINDING_CONTROLS);
        explicit_context_refusal || ambiguous_beta_refusal && !thinking_binding_controls_sent
    }

    fn apply_refusal_headers(prepared: &mut crate::PreparedLlmCall) {
        let Some(context) = &prepared.refusal_fallback_context else {
            return;
        };
        let first_party = Self::dispatch_first_party(prepared);
        lingxi_llm_client::providers::anthropic::refusal_fallback::apply_request_headers(
            &mut prepared.provider_request.headers,
            first_party,
            context.refusal_header_armed,
            context.refusal_occurred,
            context.refusal_lane_enabled,
            context.refusal_origin_request_id.as_deref(),
        );
    }

    fn apply_server_fallback(prepared: &mut crate::PreparedLlmCall) -> Result<(), LlmError> {
        if prepared.anthropic_request_kind
            != lingxi_llm_client::providers::anthropic::request_policy::AnthropicRequestKind::Main
            || !matches!(
                prepared.route.protocol,
                crate::ProtocolFamily::AnthropicMessages
                    | crate::ProtocolFamily::FoundryClaude
                    | crate::ProtocolFamily::BedrockClaude
                    | crate::ProtocolFamily::VertexClaude
            )
        {
            return Ok(());
        }
        use lingxi_llm_client::providers::anthropic::fallback_request::{
            LaneMode, RequestPolicy, ServerLane,
        };
        let mut policy = prepared
            .server_fallback
            .clone()
            .or_else(|| {
                let facts = prepared
                    .refusal_fallback_context
                    .as_ref()?
                    .server_fallback
                    .as_ref()?;
                let mut host_policy = facts.policy.clone();
                let sticky = prepared.server_fallback_betas.snapshot();
                host_policy.explicit_beta_rejected |= sticky.explicit_rejected;
                host_policy.default_beta_rejected |= sticky.default_rejected;
                let decision = host_policy.decide(&facts.model, &facts.query);
                Some(RequestPolicy {
                    lane: decision.server_lane.map(|lane| ServerLane {
                        for_model: lane.for_model,
                        model: lane.model,
                        mode: match lane.mode {
                            lingxi_core::host::refusal_server::Mode::Default => LaneMode::Default,
                            lingxi_core::host::refusal_server::Mode::Explicit => LaneMode::Explicit,
                        },
                    }),
                    explicit_target_eligible: host_policy.explicit_target_eligible,
                    silent_arm: host_policy.silent_arm,
                    threaded_request: host_policy.threaded_request,
                    beta_transport_enabled: host_policy.beta_transport_enabled,
                    simulated_proxy_usage: false,
                })
            })
            .unwrap_or(RequestPolicy {
                beta_transport_enabled: true,
                ..Default::default()
            });
        policy.simulated_proxy_usage |=
            crate::structured_output::bool_environment("CLAUDE_CODE_SIMULATE_PROXY_USAGE");
        let first_party = Self::dispatch_first_party(prepared);
        prepared.server_fallback_lane = first_party.then(|| policy.lane.clone()).flatten();
        policy
            .apply(
                &prepared.route.resolved_route.request_model,
                first_party,
                &prepared.server_fallback_betas,
                &mut prepared.provider_request.body_json,
                &mut prepared.provider_request.headers,
                &mut prepared.provider_request.json_string_overrides,
            )
            .map_err(crate::upstream::error)
    }

    /// Consume the SDK's typed server-fallback beta repair fact for this query.
    /// The parameter-presence input is captured before the extra-body spread,
    /// matching native `a1`; the SDK facts helper owns the native cause and
    /// one-shot guards, while the prepared call supplies the conversation-local
    /// state handle.
    fn repair_server_fallback_beta_rejection(
        prepared: &crate::PreparedLlmCall,
        status: u16,
        body: &lingxi_llm_client::protocol::JsonPayload,
        server_fallback_parameter_added: bool,
        repair_already_attempted: bool,
    ) -> bool {
        // Native r3e catches this SDK-classified error across all Anthropic
        // Messages transports, including the cloud Claude wrappers.
        if !Self::is_anthropic_family_protocol(&prepared.route.protocol) {
            return false;
        }
        use lingxi_llm_client::providers::anthropic::fallback_request;
        let Some(cause) = fallback_request::classify_server_fallback_rejection(status, body) else {
            return false;
        };
        let Some(facts) = fallback_request::server_fallback_repair_facts(
            cause,
            server_fallback_parameter_added,
            repair_already_attempted,
        ) else {
            return false;
        };
        prepared.server_fallback_betas.reject(facts.rejected_mode);
        true
    }

    fn apply_automatic_thinking_display(
        &self,
        prepared: &mut crate::PreparedLlmCall,
    ) -> Result<bool, LlmError> {
        use lingxi_llm_client::providers::anthropic::thinking_display::{self, UpdatesAdmission};
        // Native's rVe gate admits Foundry for automatic updates even though
        // its separate display-error probe remains limited to first-party API.
        if !Self::is_main_thinking_display_updates_call(prepared) {
            return Ok(false);
        }
        let fast_identity =
            self.fast_rejection_identity(&prepared.route.resolved_route.request_model);
        let model_unsupported_identity = self.model_unsupported_identity(prepared);
        lingxi_llm_client::providers::anthropic::beta_repair::apply_rejections(
            &mut prepared.provider_request.headers,
            &mut prepared.provider_request.body_json,
            &prepared.beta_rejection_state,
            Some(&fast_identity),
            Some(&model_unsupported_identity),
            &lingxi_llm_client::providers::anthropic::beta_repair::ModelBetaRejections::for_process(
            ),
        )
        .map_err(crate::upstream::error)?;
        if crate::model::thinking_binding_controls::native_b6_disabled() {
            return Ok(false);
        }
        let model = &prepared.route.resolved_route.request_model;
        let canonical = crate::model::thinking::canonical(model);
        let interactive = self.interactive_session.unwrap_or_else(|| {
            !lingxi_core::host::session_flags::effective_non_interactive_session()
        });
        let native_thinking_display_route = Self::is_main_thinking_display_updates_call(prepared);
        // The headless host distinguishes terse text/JSON from verbose/stream
        // output. Only hosts without that policy use the interactive fallback.
        let omit_default = self
            .native_thinking_display
            .as_ref()
            .map_or(!interactive, |policy| policy.omit_default);
        let explicit_display = self
            .native_thinking_display
            .as_ref()
            .and_then(|policy| policy.explicit.as_deref())
            .filter(|value| !value.is_empty());
        let updates_setting = std::env::var(branding::THINKING_DISPLAY_UPDATES_ENV).ok();
        let updates = updates_setting
            .as_deref()
            .map(crate::structured_output::bool_value)
            .unwrap_or(!(native_thinking_display_route && omit_default));
        let show_summaries = lingxi_core::host::session_flags::show_thinking_summaries();
        let extra_has_thinking = prepared.extra_body.as_ref().is_some_and(|extra| {
            lingxi_llm_client::providers::anthropic::request_policy::has_field(extra, "thinking")
        });
        let simulated_proxy =
            crate::structured_output::bool_environment("CLAUDE_CODE_SIMULATE_PROXY_USAGE");
        let native_headless_default_omits_display = updates_setting.is_none()
            && native_thinking_display_route
            && omit_default
            && explicit_display.is_none()
            && !show_summaries
            && !extra_has_thinking
            && !simulated_proxy;
        if native_headless_default_omits_display {
            thinking_display::apply_omitted_display(
                &mut prepared.provider_request.body_json,
                &mut prepared.provider_request.json_string_overrides,
                extra_has_thinking,
            )
            .map_err(crate::upstream::error)?;
            return Ok(false);
        }
        let mode = thinking_display::connector_mode(
            explicit_display,
            explicit_display.is_some(),
            show_summaries,
            updates,
        );
        thinking_display::apply_request_updates(
            &mut prepared.provider_request.body_json,
            &mut prepared.provider_request.headers,
            &mut prepared.provider_request.json_string_overrides,
            UpdatesAdmission {
                mode,
                supports_interleaved: !canonical.starts_with("claude-3-")
                    && canonical != "claude-haiku-4-5",
                extra_has_thinking,
                simulated_proxy,
            },
            &prepared.beta_rejection_state,
            &prepared.thinking_display_probe,
        )
        .map_err(crate::upstream::error)
    }

    /// Apply the main/side extra-body policy after automatic fields and beta
    /// selection, preserving JS spread collisions and property ordering.
    fn merge_extra_body(&self, prepared: &mut crate::PreparedLlmCall) -> Result<(), LlmError> {
        if !Self::is_anthropic_family_protocol(&prepared.route.protocol) {
            return Ok(());
        }
        // Bedrock carries a narrow beta subset in `anthropic_beta` inside the
        // body. Other Anthropic-family routes carry their betas in headers.
        let body_betas = self.planned_bedrock_body_betas(prepared);
        let extra_body = prepared.extra_body.clone().unwrap_or_else(|| {
            lingxi_llm_client::protocol::JsonPayload::parse("{}")
                .expect("empty object is valid JSON")
        });
        let policy = lingxi_llm_client::providers::anthropic::request_policy::AnthropicRequestPolicy {
            protocol: prepared.route.protocol,
            request_kind: prepared.anthropic_request_kind,
            plain_text_message_content: prepared.plain_text_message_content,
            plain_text_message_content_indices: prepared.plain_text_message_content_indices.clone(),
            explicit_empty_tools: prepared.anthropic_request_kind
                == lingxi_llm_client::providers::anthropic::request_policy::AnthropicRequestKind::Main,
            extra_body,
            body_betas,
            effort: prepared.effort_policy.clone(),
            context_management: (self.anthropic_client_metadata.is_some()
                && prepared.route.protocol == crate::ProtocolFamily::AnthropicMessages
                && self.native_anthropic_endpoint_selected(prepared))
            .then(|| {
                lingxi_llm_client::providers::anthropic::request_policy::AnthropicContextManagement {
                    has_thinking: matches!(
                        prepared.provider_request.body_json.string_at("/thinking/type").as_deref(),
                        Some("enabled" | "adaptive")
                    ),
                    tool_clearing: None,
                }
            }),
            message_header_parameters: matches!(
                prepared.route.protocol,
                crate::ProtocolFamily::AnthropicMessages
                    | crate::ProtocolFamily::FoundryClaude
                    | crate::ProtocolFamily::BedrockClaude
                    | crate::ProtocolFamily::VertexClaude
            ),
            ..Default::default()
        };
        crate::native_request_layout::reserve_native_request_properties(
            &mut prepared.provider_request.body_json,
            &policy.extra_body,
            policy.request_kind,
        )
        .map_err(crate::upstream::error)?;
        policy
            .apply(
                &mut prepared.provider_request.body_json,
                &mut prepared.provider_request.headers,
                &mut prepared.provider_request.json_string_overrides,
                &mut prepared.provider_request.url,
            )
            .map_err(crate::upstream::error)?;
        if prepared.stream_fallback
            && prepared.route.protocol == crate::ProtocolFamily::AnthropicMessages
        {
            lingxi_llm_client::providers::anthropic::request_policy::nonstream_fallback_parameters_source(
                &mut prepared.provider_request.body_json,
                &mut prepared.provider_request.json_string_overrides,
            )
            .map_err(crate::upstream::error)?;
        }
        Ok(())
    }

    fn apply_structured_output_beta(prepared: &mut crate::PreparedLlmCall) {
        if matches!(
            prepared.route.protocol,
            crate::ProtocolFamily::AnthropicMessages
                | crate::ProtocolFamily::FoundryClaude
                | crate::ProtocolFamily::BedrockClaude
                | crate::ProtocolFamily::VertexClaude
        ) && !Self::extra_replaces_message_betas(prepared)
            && crate::structured_output::native_hun_enabled(
                &prepared.route.resolved_route.provider_id,
                prepared.route.protocol,
                &prepared.route.resolved_route.request_model,
            )
            .unwrap_or(true)
            && lingxi_llm_client::providers::anthropic::request_policy::has_field_path(
                &prepared.provider_request.body_json,
                &["output_config", "format"],
            )
        {
            lingxi_llm_client::providers::anthropic::request_policy::merge_beta_header(
                &mut prepared.provider_request.headers,
                &[crate::model::betas::STRUCTURED_OUTPUTS.to_string()],
            );
        }
    }

    fn extra_replaces_message_betas(prepared: &crate::PreparedLlmCall) -> bool {
        matches!(
            prepared.route.protocol,
            crate::ProtocolFamily::AnthropicMessages
                | crate::ProtocolFamily::FoundryClaude
                | crate::ProtocolFamily::BedrockClaude
                | crate::ProtocolFamily::VertexClaude
        ) && prepared.extra_body.as_ref().is_some_and(|extra| {
            lingxi_llm_client::providers::anthropic::request_policy::has_field(extra, "betas")
        })
    }

    /// (cc 2.1.219) Opt-in `anthropic-dispatch-id: v2s` resolver —
    /// `Mg.CLAUDE_CODE_DISPATCH_V2S ?? Ke("tengu_cedar_lattice", !1)`.
    ///
    /// `Mg` is `oMl(cfh, null)` with `cfh = {}` (2.1.220 @226176806): the
    /// getter loop over `Object.entries({})` never runs and the prototype is
    /// `null`, so `Mg.<ANY>` reads `undefined` and the nullish `??` ALWAYS
    /// falls through to the flag. `CLAUDE_CODE_DISPATCH_V2S` is therefore not
    /// a live switch in the shipped binary — the flag is the sole gate, and
    /// reading the env here would let the port enable (or disable) a header
    /// the oracle cannot.
    fn dispatch_v2s_opt_in() -> bool {
        // `::telemetry` = the flags crate (the unqualified name is the
        // local `crate::model::telemetry` emit module).
        ::telemetry::flag_bool("tengu_cedar_lattice", false)
    }

    /// (cc 2.1.219) `Ooe()` = `xn()==="firstParty" && Yd()` (2.1.220
    /// @227683488) — the header's provider gate has TWO halves.
    ///
    /// `xn()` is env-only (bedrock/foundry/…/else `"firstParty"`), which the
    /// port models as [`crate::ProviderId::AnthropicFirstParty`]. `Yd()` is the
    /// BASE-URL half and is independent of it: `_CLAUDE_CODE_ASSUME_FIRST_PARTY_BASE_URL`
    /// (Native JS nonempty string truthiness) short-circuits to true, else
    /// `d6r()` requires the configured base to be unset or to parse to host
    /// `api.anthropic.com` (`T1e`; an unparseable URL is false). A first-party
    /// route pointed at an enterprise gateway must get NO header.
    fn native_first_party_endpoint(prepared: &crate::PreparedLlmCall) -> bool {
        if prepared.route.resolved_route.provider_id != crate::ProviderId::AnthropicFirstParty {
            return false;
        }
        // Native compares URL.host, including non-default ports. `url::Url`
        // normalizes the default port, while a custom port stays explicit.
        url::Url::parse(&prepared.provider_request.url).is_ok_and(|url| {
            url.host_str().is_some_and(|host| match url.port() {
                Some(port) => format!("{host}:{port}") == FIRST_PARTY_API_HOST,
                None => host == FIRST_PARTY_API_HOST,
            })
        })
    }

    fn dispatch_first_party(prepared: &crate::PreparedLlmCall) -> bool {
        if prepared.route.resolved_route.provider_id != crate::ProviderId::AnthropicFirstParty {
            return false;
        }
        if std::env::var("_CLAUDE_CODE_ASSUME_FIRST_PARTY_BASE_URL")
            .ok()
            .is_some_and(|value| !value.is_empty())
        {
            return true;
        }
        Self::native_first_party_endpoint(prepared)
    }

    /// Capture a connection before preparation, after account/fallback selection.
    fn context_1m_route_key(
        &self,
        request: &LlmRequest,
    ) -> Option<crate::thinking_scope::Context1mRouteKey> {
        let client = self.client();
        let route = client
            .resolve_media_route(&request.input.model, request.profile.as_deref())
            .ok()?
            .main;
        let profile =
            client.prompt_cache_profile(&request.input.model, Some(&route.profile_name))?;
        Some(crate::thinking_scope::Context1mRouteKey {
            provider: serde_json::to_string(&route.provider_id).ok()?,
            profile: route.profile_name,
            endpoint: profile.base_url.trim_end_matches('/').to_owned(),
            protocol: profile.protocol,
            model: native_context_1m_model_key(request),
        })
    }

    /// Native `eRe(cc(model))` gate for the model-validation 1m repair.
    fn native_context_1m_resend_allowed(&self, prepared: &crate::PreparedLlmCall) -> bool {
        if prepared.route.resolved_route.provider_id != crate::ProviderId::AnthropicFirstParty {
            return true;
        }
        match self.native_system_prefix_snapshot() {
            Some(prefix) => {
                !prefix.assume_first_party_base_url && !Self::native_first_party_endpoint(prepared)
            }
            None => !Self::dispatch_first_party(prepared),
        }
    }

    /// Native XMe/hYe: recovery uses v2p for the remainder of this query.
    fn apply_dispatch_header(
        prepared: &mut crate::PreparedLlmCall,
        state: DispatchHeaderState,
    ) -> DispatchAttempt {
        let first_party = Self::dispatch_first_party(prepared);
        let value = state.header(
            first_party,
            ::telemetry::flag_bool("tengu_dreamy_frost", false),
            Self::dispatch_v2s_opt_in(),
        );
        if let Some(value) = value {
            lingxi_llm_client::providers::anthropic::request_policy::set_header(
                &mut prepared.provider_request.headers,
                DISPATCH_ID_HEADER,
                value,
            );
            tracing::debug!("[dispatch] sent {DISPATCH_ID_HEADER}={value}");
        }
        DispatchAttempt {
            value: value.map(str::to_owned),
            first_party,
        }
    }

    fn note_dispatch_header_failure(
        state: &mut DispatchHeaderState,
        attempt: &DispatchAttempt,
        err: &LlmError,
        response: Option<(u16, bool)>,
    ) -> Option<DispatchFallback> {
        state.on_failure(
            attempt,
            DispatchFailure {
                status: response
                    .map(|(status, _)| status)
                    .or_else(|| Self::status_of(err)),
                connection: Self::is_dispatch_conn_err(err),
                declined: response.is_some_and(|(_, declined)| declined),
            },
        )
    }

    async fn report_dispatch_fallback(
        &self,
        req: &LlmRequest,
        fallback: DispatchFallback,
        request_id: Option<&str>,
    ) {
        let what = fallback
            .status
            .map_or_else(|| "connection error".to_string(), |s| format!("HTTP {s}"));
        let previous = fallback.previous.as_deref().map_or_else(
            || format!("no {DISPATCH_ID_HEADER}"),
            |value| format!("{DISPATCH_ID_HEADER}={value}"),
        );
        tracing::warn!(
            "[dispatch] {what} with {previous}; retrying once with {DISPATCH_ID_HEADER}=v2p"
        );
        telemetry::emit_dispatch_header_fallback(
            &self.analytics,
            telemetry::DispatchFallbackEvent {
                model: &req.input.model,
                dispatch: fallback.previous.as_deref(),
                reason: fallback.reason,
                status: fallback.status,
                query_source: req.execution.query_source.as_deref(),
                request_id,
            },
        )
        .await;
        let delay = fallback.delay(rand::random::<f64>());
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
    }

    /// Native yYe checks APIConnectionError, including its timeout subclass.
    /// Body-phase x2 cause classification remains separate below.
    fn is_dispatch_conn_err(err: &LlmError) -> bool {
        matches!(
            err.classification_source(),
            LlmError::Transport { .. }
                | LlmError::TransportTimeout { .. }
                | LlmError::TlsCert { .. }
        )
    }

    fn inject_headers(
        &self,
        prepared: &mut crate::PreparedLlmCall,
        dispatch: DispatchHeaderState,
    ) -> Result<(DispatchAttempt, bool), LlmError> {
        // Provider-specific tool-search beta: first-party/Foundry use
        // advanced-tool-use, Vertex uses tool-search-tool, and Bedrock carries
        // tool-search-tool in the request body's anthropic_beta array.
        let beta_provider = match prepared.route.protocol {
            crate::ProtocolFamily::AnthropicMessages
                if prepared.route.resolved_route.provider_id
                    == crate::ProviderId::AnthropicFirstParty =>
            {
                Some(Provider::Anthropic)
            }
            crate::ProtocolFamily::FoundryClaude => Some(Provider::Foundry),
            crate::ProtocolFamily::VertexClaude => Some(Provider::Vertex),
            crate::ProtocolFamily::BedrockClaude => Some(Provider::Bedrock),
            _ => None,
        };
        if let Some(provider) =
            beta_provider.filter(|_| !Self::extra_replaces_message_betas(prepared))
        {
            let ctx = self.beta_context(prepared).with_context_hint(
                dispatch.context_hint_beta
                    || lingxi_llm_client::providers::anthropic::request_policy::has_field_path(
                        &prepared.provider_request.body_json,
                        &["context_hint"],
                    ),
            );
            let custom_betas = self.custom_cli_betas_for_header(prepared);
            apply_beta_header_with_auth_and_custom(
                &mut prepared.provider_request,
                provider,
                Endpoint::MessagesCreate,
                &ctx,
                self.effective_subscriber().is_subscriber,
                &custom_betas,
            );
        }
        Self::apply_structured_output_beta(prepared);
        // User-Agent (Task 3) — provider-aware (see apply_user_agent).
        self.apply_user_agent(prepared);
        // (cc 2.1.219) opt-in dispatch-routing header (see apply_dispatch_header).
        let attempt = Self::apply_dispatch_header(prepared, dispatch);
        Self::apply_refusal_headers(prepared);
        Self::apply_server_fallback(prepared)?;
        let server_fallback_parameter_added =
            lingxi_llm_client::providers::anthropic::request_policy::has_field_path(
                &prepared.provider_request.body_json,
                &["fallbacks"],
            );
        // CLAUDE_CODE_EXTRA_BODY merge — after the beta header is computed from the
        // pre-merge body (claude-code `B0t` spread; 2.1.207).
        let display_updates_applied = self.apply_automatic_thinking_display(prepared)?;
        self.append_native_afk_beta_after_display(prepared);
        self.capture_native_beta_rejection_candidates(
            prepared,
            beta_provider,
            Endpoint::MessagesCreate,
            dispatch.context_hint_beta,
            display_updates_applied,
        )?;
        self.merge_extra_body(prepared)?;
        // Final resolved-route guard. `CLAUDE_CODE_EXTRA_BODY` is merged above,
        // so this must run last to prevent it from reintroducing first-party
        // speed/beta fields on custom or unsupported routes.
        self.enforce_fast_route(prepared)?;
        self.update_native_thinking_binding_controls_beta_fact(prepared);
        prepared.computed_beta_headers =
            lingxi_llm_client::providers::anthropic::beta_repair::request_betas(
                &prepared.provider_request.headers,
            );
        self.capture_planned_native_beta_context(prepared);
        Ok((attempt, server_fallback_parameter_added))
    }

    /// Same as [`inject_headers`] but for the streaming endpoint.
    fn inject_stream_headers(
        &self,
        prepared: &mut crate::PreparedLlmCall,
        dispatch: DispatchHeaderState,
    ) -> Result<(DispatchAttempt, bool), LlmError> {
        let beta_provider = match prepared.route.protocol {
            crate::ProtocolFamily::AnthropicMessages
                if prepared.route.resolved_route.provider_id
                    == crate::ProviderId::AnthropicFirstParty =>
            {
                Some(Provider::Anthropic)
            }
            crate::ProtocolFamily::FoundryClaude => Some(Provider::Foundry),
            crate::ProtocolFamily::VertexClaude => Some(Provider::Vertex),
            crate::ProtocolFamily::BedrockClaude => Some(Provider::Bedrock),
            _ => None,
        };
        if let Some(provider) =
            beta_provider.filter(|_| !Self::extra_replaces_message_betas(prepared))
        {
            let ctx = self.beta_context(prepared).with_context_hint(
                dispatch.context_hint_beta
                    || lingxi_llm_client::providers::anthropic::request_policy::has_field_path(
                        &prepared.provider_request.body_json,
                        &["context_hint"],
                    ),
            );
            let custom_betas = self.custom_cli_betas_for_header(prepared);
            apply_beta_header_with_auth_and_custom(
                &mut prepared.provider_request,
                provider,
                Endpoint::MessagesCreateStream,
                &ctx,
                self.effective_subscriber().is_subscriber,
                &custom_betas,
            );
        }
        Self::apply_structured_output_beta(prepared);
        self.apply_user_agent(prepared);
        // (cc 2.1.219) opt-in dispatch-routing header (see apply_dispatch_header).
        let attempt = Self::apply_dispatch_header(prepared, dispatch);
        Self::apply_refusal_headers(prepared);
        Self::apply_server_fallback(prepared)?;
        let server_fallback_parameter_added =
            lingxi_llm_client::providers::anthropic::request_policy::has_field_path(
                &prepared.provider_request.body_json,
                &["fallbacks"],
            );
        // CLAUDE_CODE_EXTRA_BODY merge — after the beta header is computed from the
        // pre-merge body (claude-code `B0t` spread; 2.1.207).
        let display_updates_applied = self.apply_automatic_thinking_display(prepared)?;
        self.append_native_afk_beta_after_display(prepared);
        self.capture_native_beta_rejection_candidates(
            prepared,
            beta_provider,
            Endpoint::MessagesCreateStream,
            dispatch.context_hint_beta,
            display_updates_applied,
        )?;
        self.merge_extra_body(prepared)?;
        self.enforce_fast_route(prepared)?;
        self.update_native_thinking_binding_controls_beta_fact(prepared);
        prepared.computed_beta_headers =
            lingxi_llm_client::providers::anthropic::beta_repair::request_betas(
                &prepared.provider_request.headers,
            );
        self.capture_planned_native_beta_context(prepared);
        Ok((attempt, server_fallback_parameter_added))
    }

    // ── 429 retry-after resolution (reset ladder) ─────────────────────────────

    /// Resolve the 429 retry delay using the server-sent reset ladder:
    /// `retry-after` → `anthropic-ratelimit-unified-reset` → `anthropic-ratelimit-requests-reset` → no server hint.
    fn resolve_retry_after(
        headers: &std::collections::BTreeMap<String, String>,
        protocol: lingxi_llm_client::protocol::ProtocolFamily,
        provider_id: &str,
    ) -> Option<std::time::Duration> {
        let wire_headers: Vec<(String, String)> = headers
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let now = std::time::SystemTime::now();
        let metadata =
            lingxi_llm_client::providers::response_headers::ProviderResponseHeaders::decode(
                protocol,
                provider_id,
                &wire_headers,
                now,
            );
        // Host retains source priority; the SDK owns provider header names and
        // wire parsing, including Anthropic vs. OpenAI reset formats.
        metadata
            .retry_after
            .or(metadata.anthropic_unified_reset)
            .or(metadata.anthropic_request_reset)
            .or(metadata.openai_reset)
    }

    // ── error_kind label (for telemetry) ─────────────────────────────────────

    /// Stable `error_kind` label for `emit_failed`.
    ///
    /// Strings are **spec-locked** to the originals from
    /// `api-client/src/anthropic.rs::error_kind` (`:1144`) to keep telemetry
    /// dashboards consistent across the api-client and llm-runtime codepaths.
    ///
    /// Mapping table (api-client variant → llm-runtime variant → label):
    ///
    /// | api-client             | LlmError                           | label            |
    /// |------------------------|------------------------------------|------------------|
    /// | `Unauthorized`         | `Authentication \| PermissionDenied` | `"unauthorized"` |
    /// | `Server`               | `ProviderInternal`                 | `"server"`       |
    /// | `Http`                 | `Transport`                        | `"http"`         |
    /// | `MalformedStream`      | `StreamInterrupted`                | `"malformed_stream"` |
    /// | `Overloaded`           | `Overloaded`                       | `"overloaded"`   |
    /// | `RateLimited`          | `RateLimited`                      | `"rate_limited"` |
    /// | `PromptTooLong`        | `ContextOverflow`                  | `"prompt_too_long"` |
    /// | *(llm-runtime only)*    | `InvalidRequest`                   | `"invalid_request"` |
    /// | *(llm-runtime only)*    | `QuotaExceeded`                    | `"quota_exceeded"` |
    /// | *(llm-runtime only)*    | `ModelUnavailable`                 | `"model_unavailable"` |
    /// | *(llm-runtime only)*    | `CostUnavailable`                  | `"cost_unavailable"` |
    /// | *(llm-runtime only)*    | `FileUploadOutcomeUnknown`         | `"file_upload_outcome_unknown"` |
    /// | *(llm-runtime only)*    | `UnsupportedCapability`            | `"unsupported_capability"` |
    fn error_kind(err: &LlmError) -> &'static str {
        match err.classification_source() {
            LlmError::AllAccountsUnavailable { .. } => "all_accounts_unavailable",
            LlmError::AccountStorageUnavailable => "account_storage_unavailable",
            // "unauthorized" — api-client `Unauthorized(_) => "unauthorized"` (:1153).
            // A dead OAuth session is an auth failure like any other here; it
            // differs only in the copy the orchestrator renders for it.
            LlmError::Authentication { .. }
            | LlmError::OAuthRefreshDead
            | LlmError::PermissionDenied { .. } => "unauthorized",
            // "server" — api-client `Server { .. } => "server"` (:1157)
            LlmError::ProviderInternal | LlmError::ProviderTimeout { .. } => "server",
            // "http" — api-client `Http(_) => "http"` (:1146)
            // A timeout is still an HTTP-layer failure for telemetry.
            LlmError::Transport { .. }
            | LlmError::TransportTimeout { .. }
            | LlmError::ProxyTunnelResponse { .. } => "http",
            // "ssl_cert_error" — 2.1.201 classifier distinguishes SSL/cert
            // transport failures (`if(JF(e)?.isSSLError)return"ssl_cert_error"`).
            LlmError::TlsCert { .. } => "ssl_cert_error",
            // "malformed_stream" — api-client `MalformedStream(_) => "malformed_stream"` (:1155)
            LlmError::StreamInterrupted { .. } => "malformed_stream",
            LlmError::MalformedToolInput { .. } => "malformed_tool_input",
            // "overloaded" — api-client `Overloaded { .. } => "overloaded"` (:1149)
            LlmError::Overloaded { .. } => "overloaded",
            // "rate_limited" — api-client `RateLimited { .. } => "rate_limited"` (:1148)
            LlmError::RateLimited { .. } => "rate_limited",
            // "prompt_too_long" — api-client `PromptTooLong { .. } => "prompt_too_long"` (:1147)
            LlmError::ContextOverflow { .. } => "prompt_too_long",
            LlmError::InputBudgetExceeded { .. } => "input_budget_exceeded",
            // "request_too_large" — 2.1.212 error classifier: a 413 whose message
            // lacks "context window" → `"request_too_large"` (distinct from the
            // context-window `"prompt_too_long"` above).
            LlmError::RequestTooLarge => "request_too_large",
            // llm-runtime-only classes — no api-client analogue; use descriptive names.
            LlmError::InvalidRequest { .. } => "invalid_request",
            LlmError::RequestDispatchRejected { .. } => "request_dispatch_rejected",
            LlmError::ApiAttemptsExhausted => "api_request_attempts_exhausted",
            LlmError::QuotaExceeded => "quota_exceeded",
            LlmError::ModelUnavailable => "model_unavailable",
            LlmError::CostUnavailable { .. } => "cost_unavailable",
            LlmError::FileUploadOutcomeUnknown { .. } => "file_upload_outcome_unknown",
            LlmError::MediaDelegationUnavailable { .. }
            | LlmError::MediaDelegationPartial { .. } => "media_delegation_unavailable",
            LlmError::SettingsSource { .. } => "settings_source",
            LlmError::UnsupportedCapability { .. } => "unsupported_capability",
            LlmError::ProviderErrorText { .. } | LlmError::ProxyAuthHelperRetry { .. } => {
                unreachable!("classification_source removes carrier wrappers")
            }
        }
    }

    /// Return the most recently observed 2xx rate-limit header snapshot, if any.
    ///
    /// Populated on every successful response from `drive_non_stream` and on the
    /// connect-success path of `drive_stream`.  `None` until the first successful
    /// response is received.
    ///
    /// TUI wiring note: no existing `OrchestratorHandle` surface maps naturally
    /// to per-request rate-limit metadata.  Callers that need this should hold an
    /// `Arc<ApiService>` and call this method directly.  A future task can
    /// wire it through the handle if needed.
    pub fn last_rate_limit_info(&self) -> Option<RateLimitInfo> {
        self.last_rate_limit.lock().unwrap().clone()
    }

    /// The request id of the most recently recorded response. Backs the
    /// `OrchestratorApiClient::last_request_id` trait override (used to stamp the
    /// persisted assistant line's top-level `requestId`). Returns the server id
    /// when present, else the actual outgoing client-ID fallback (see
    /// [`Self::last_request_id_origin`]). `None` until the first recorded
    /// response (or when both are absent).
    #[must_use]
    pub fn last_request_id(&self) -> Option<String> {
        self.last_request_id
            .lock()
            .unwrap()
            .as_ref()
            .map(|(value, _origin)| value.clone())
    }

    /// Origin of the value returned by [`Self::last_request_id`] —
    /// [`RequestIdOrigin::Server`] when it came from a provider response header,
    /// [`RequestIdOrigin::Client`] when it is the actual outgoing client-ID fallback.
    /// `None` when no request id has been recorded.
    #[must_use]
    pub fn last_request_id_origin(&self) -> Option<RequestIdOrigin> {
        self.last_request_id
            .lock()
            .unwrap()
            .as_ref()
            .map(|(_value, origin)| *origin)
    }

    /// Number of budget-consuming retry attempts the most recent drive performed
    /// before its terminal outcome. Backs the `last_retry_count` trait overrides
    /// (both `OrchestratorApiClient` and `StreamingApiClient`). `0` until the
    /// first drive.
    #[must_use]
    pub fn last_retry_count(&self) -> u32 {
        *self.last_retry_count.lock().unwrap()
    }

    fn thinking_recovery_scope(&self) -> crate::thinking_scope::ThinkingRecoveryScope {
        crate::thinking_scope::current().unwrap_or_else(|| self.thinking_recovery.clone())
    }

    /// Recovery status for the owning query (legacy direct callers use a private scope).
    #[must_use]
    pub fn thinking_signature_stripped(&self) -> bool {
        self.thinking_recovery_scope().stripped()
    }

    /// Compatibility arm: capture only the next request's historical identities.
    pub fn set_thinking_signature_stripped(&self, stripped: bool) {
        self.thinking_recovery_scope().arm(stripped);
    }

    pub fn thinking_stripped_messages(
        &self,
    ) -> std::collections::HashMap<lingxi_core::types::MessageId, usize> {
        self.thinking_recovery_scope().messages()
    }

    pub fn set_thinking_stripped_messages(
        &self,
        messages: std::collections::HashMap<lingxi_core::types::MessageId, usize>,
    ) {
        self.thinking_recovery_scope().merge(messages);
    }

    /// Apply Native's strict prefix-lock recovery before generic error retry.
    /// Some(true) means the request clone was changed and the logical call
    /// should retry; Some(false) is a terminal same-error decline; None means
    /// the exact error was not marked declined and normal handling continues.
    async fn repair_native_prefix_lock(
        &self,
        req: &mut crate::LlmRequest,
        prepared: &crate::PreparedLlmCall,
        error: &LlmError,
        status: u16,
        retry_scope: &ModelCallRetryScope,
    ) -> Option<bool> {
        let facts = error.native_anthropic_error_facts()?.clone();
        if !crate::prefix_lock_recovery::is_native_prefix_lock_400(status, &facts) {
            return None;
        }
        let attempt = retry_scope.record_prefix_lock_error();
        let stripped_this_call = retry_scope.prefix_lock_stripped_this_call();
        let mismatch = facts
            .response
            .as_ref()
            .and_then(|response| response.thinking_prefix_mismatch.as_ref());
        let plan = crate::prefix_lock_recovery::plan_prefix_lock_recovery(
            status,
            &facts,
            mismatch,
            &req.input,
            &prepared.provider_request.body_json,
            &req.execution.request_content_source_ids,
            &req.execution.source_thinking_messages,
            &req.execution.thinking_source_message_ids,
            &req.execution
                .thinking_recovery_scope
                .as_ref()
                .map(crate::thinking_scope::ThinkingRecoveryScope::messages)
                .unwrap_or_default(),
            attempt,
            stripped_this_call,
            req.execution.resume_incomplete_thinking(),
        )?;

        if let crate::prefix_lock_recovery::PrefixLockPlan::Declined { mark_same_error } = plan {
            let declined_this_error =
                facts
                    .native_hq_hrn15_evidence
                    .as_ref()
                    .is_some_and(|evidence| {
                        evidence.aggregate_claim(Some(mark_same_error)) == Some(false)
                    });
            tracing::warn!(
                attempt,
                mark_same_error,
                declined_this_error,
                "Native prefix-lock error declined by the incomplete-thinking guard"
            );
            return declined_this_error.then_some(false);
        }

        let mut source_ranges = None;
        let mut changed = false;
        if let crate::prefix_lock_recovery::PrefixLockPlan::Partial(target) = plan {
            source_ranges = crate::prefix_lock_recovery::partial_source_ranges(
                target,
                &req.execution.thinking_source_message_ids,
            );
            if source_ranges.is_some() {
                changed = crate::prefix_lock_recovery::strip_partial_request(req, target);
            }
        }
        if source_ranges.is_none() || !changed {
            changed = crate::prefix_lock_recovery::strip_all_request_thinking(req);
            source_ranges = Some(crate::prefix_lock_recovery::all_source_ranges(
                &req.execution.thinking_source_message_ids,
            ));
        }

        if !changed {
            let mark_same_error = !retry_scope.prefix_lock_stripped_this_call();
            let declined_this_error =
                facts
                    .native_hq_hrn15_evidence
                    .as_ref()
                    .is_some_and(|evidence| {
                        evidence.aggregate_claim(Some(mark_same_error)) == Some(false)
                    });
            tracing::warn!(
                attempt,
                mark_same_error,
                declined_this_error,
                "Native prefix-lock error had no thinking blocks to strip"
            );
            return declined_this_error.then_some(false);
        }

        let recovery_scope = req
            .execution
            .thinking_recovery_scope
            .clone()
            .unwrap_or_else(|| self.thinking_recovery_scope());
        recovery_scope.rejected(source_ranges.unwrap_or_default());
        recovery_scope.persist().await;
        retry_scope.mark_prefix_lock_stripped();
        tracing::warn!(
            attempt,
            partial = matches!(
                plan,
                crate::prefix_lock_recovery::PrefixLockPlan::Partial(_)
            ),
            "Native prefix-lock error stripped request-local thinking and will retry"
        );
        Some(true)
    }

    /// Strip thinking blocks after a thinking-signature 400 on any provider.
    /// Returns `true` when the caller should retry immediately.
    async fn handle_thinking_signature_strip(&self, req: &mut crate::LlmRequest) -> bool {
        let (signed, unsigned) =
            crate::model::thinking_signature::count_input_thinking(&req.input.messages);
        if !crate::model::thinking_signature::strip_input_thinking(req) {
            return false;
        }
        tracing::warn!(
            "[thinking] server rejected a thinking block; stripping all thinking blocks and retrying."
        );
        telemetry::emit_thinking_signature_strip_retry(
            &self.analytics,
            req.execution.query_source.as_deref(),
            &req.input.model,
            signed,
            unsigned,
        )
        .await;
        let scope = req
            .execution
            .thinking_recovery_scope
            .clone()
            .unwrap_or_else(|| self.thinking_recovery_scope());
        scope.rejected(
            req.execution
                .thinking_source_message_ids
                .iter()
                .map(|id| (*id, 0))
                .collect(),
        );
        scope.persist().await;
        true
    }

    /// The most recently observed RAW per-window utilization snapshot. Backs the
    /// `OrchestratorApiClient::last_raw_utilization` trait override. `None` until
    /// the first recorded response.
    #[must_use]
    pub fn last_raw_utilization(&self) -> Option<RawUtilization> {
        *self.last_raw_utilization.lock().unwrap()
    }

    /// The user-facing copy composed from the most recent 429 **error**
    /// response. Backs the
    /// `OrchestratorApiClient::last_rate_limit_error_message` trait override (the
    /// orchestrator's terminal-429 re-map, claude-code `errors.ts:480-524`).
    /// `None` when neither unified Anthropic limits nor an OpenRouter free-model
    /// response supplied actionable context.
    #[must_use]
    pub fn last_rate_limit_error_message(&self) -> Option<String> {
        self.last_429_message.lock().unwrap().clone()
    }

    /// Consume the pending near-limit wrap-up hint once.
    ///
    /// The dedupe window key intentionally survives the consume: once a
    /// subagent has seen the hint for a five-hour window, later responses in
    /// that same window must not re-arm it. A later reset starts a new window.
    #[must_use]
    pub fn consume_pending_near_limit_wrap_up_hint(&self) -> bool {
        let mut pending = self.pending_near_limit_wrap_up_hint.lock().unwrap();
        if !*pending {
            return false;
        }
        *pending = false;
        true
    }

    /// Parse rate-limit headers from a 2xx response and update the cached snapshot.
    ///
    /// Emits a `tracing::warn!` when the overage status indicates the account is
    /// at or near exhaustion (`overage_status == "rejected"` or `"allowed_warning"`).
    /// Wall-clock milliseconds since the Unix epoch — the record timestamp for
    /// the rate-limit monotonic guard (binary `Date.now()`).
    fn now_ms() -> u128 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    }

    /// Monotonic rate-limit record guard — ports the binary's `Bha`/`Nha`
    /// (@210953352): returns `true` (STALE ⇒ caller skips the snapshot update)
    /// when `ts_ms` is OLDER than the last recorded timestamp; otherwise
    /// records `ts_ms` and returns `false`. Prevents an out-of-order (older)
    /// parallel response from overwriting a newer rate-limit snapshot — the
    /// 2.1.196 flicker fix. Under normal monotonic wall-clock operation this
    /// never drops, so production behaviour is unchanged.
    fn rate_limit_record_stale(&self, ts_ms: u128) -> bool {
        let mut guard = self.last_rate_limit_record_ts_ms.lock().unwrap();
        match *guard {
            Some(prev) if ts_ms < prev => true,
            _ => {
                *guard = Some(ts_ms);
                false
            }
        }
    }

    fn record_rate_limit_from_headers_for_route(
        &self,
        headers: &std::collections::BTreeMap<String, String>,
        client_request_id: Option<&str>,
        protocol: lingxi_llm_client::protocol::ProtocolFamily,
        provider_id: &str,
    ) {
        self.record_rate_limit_from_headers_at_for_route(
            headers,
            client_request_id,
            protocol,
            provider_id,
            Self::now_ms(),
        );
    }

    fn record_rate_limit_from_headers_at_for_route(
        &self,
        headers: &std::collections::BTreeMap<String, String>,
        client_request_id: Option<&str>,
        protocol: lingxi_llm_client::protocol::ProtocolFamily,
        provider_id: &str,
        ts_ms: u128,
    ) {
        let hvec: Vec<(String, String)> = headers
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        // Capture the request id on every recorded response — the SDK's
        // `response._request_id`, which claude-code persists as the assistant
        // line's top-level `requestId`. Provider-aware: tries each provider's
        // canonical request-id header for the selected route. If absent, use
        // the actual SDK/caller `x-client-request-id`; without one, keep the
        // Host correlation field absent.
        *self.last_request_id.lock().unwrap() =
            match crate::execution::extract_response_request_id(protocol, provider_id, headers) {
                Some(server_id) => Some((server_id, RequestIdOrigin::Server)),
                None if client_request_id.is_some_and(|id| !id.is_empty()) => {
                    let client_request_id = client_request_id.unwrap_or_default();
                    tracing::debug!(
                        client_request_id,
                        "no provider request-id header on response; \
                         falling back to outgoing client request-id for correlation only"
                    );
                    Some((client_request_id.to_string(), RequestIdOrigin::Client))
                }
                None => None,
            };
        // Monotonic guard (binary `Bha`/`Nha`): a response whose record
        // timestamp is OLDER than the last recorded one is STALE — skip the
        // rate-limit snapshot updates so an out-of-order parallel response can
        // never flip the warning off (2.1.196 flicker fix). request-id capture
        // above and the pending-429 bookkeeping below stay unconditional.
        let stale = self.rate_limit_record_stale(ts_ms);
        // Task 2 (llm-runtime future-work batch 5): track the raw per-window
        // snapshot on EVERY recorded (non-stale) headers pass — `rawUtilization
        // = extractRawUtilization(headersToUse)` (claudeAiLimits.ts:476), NOT
        // gated on `has_unified_headers()` like the limits snapshot below.
        let decoded =
            lingxi_llm_client::providers::response_headers::ProviderResponseHeaders::decode(
                protocol,
                provider_id,
                &hvec,
                std::time::SystemTime::now(),
            )
            .anthropic_rate_limits
            .unwrap_or_default();
        let raw = RawUtilization::from_decoded(&decoded);
        if !stale {
            *self.last_raw_utilization.lock().unwrap() = Some(raw);
        }
        let info = RateLimitInfo::from_decoded_at(&decoded, std::time::SystemTime::now());
        if !stale {
            self.update_near_limit_wrap_up_state(&info, raw, ts_ms);
        }
        if !stale && info.has_unified_headers() {
            // Warn when the account is near or at exhaustion.
            match info.overage_status.as_deref() {
                Some("rejected") => {
                    tracing::warn!(
                        overage_status = "rejected",
                        rate_limit_type = ?info.rate_limit_type,
                        "Rate limit: overage rejected — usage limit exhausted"
                    );
                }
                Some("allowed_warning") => {
                    tracing::warn!(
                        overage_status = "allowed_warning",
                        rate_limit_type = ?info.rate_limit_type,
                        "Rate limit: overage warning — nearing usage limit"
                    );
                }
                _ => {}
            }
            *self.last_rate_limit.lock().unwrap() = Some(info);
        }
        // Task 6 (batch 5): a successful response supersedes any cached 429
        // limits copy — the slot always reflects the most recent response.
        *self.last_429_message.lock().unwrap() = None;
        // B6-T1: a success also discards any staged-but-unpromoted 429 from an
        // earlier retried attempt (TS resets module state to the success's
        // `status`, never leaving a stale `rejected` behind).
        self.clear_pending_429();
    }

    #[cfg(test)]
    fn record_rate_limit_from_headers(
        &self,
        headers: &std::collections::BTreeMap<String, String>,
        client_request_id: &str,
    ) {
        self.record_rate_limit_from_headers_for_route(
            headers,
            (!client_request_id.is_empty()).then_some(client_request_id),
            lingxi_llm_client::protocol::ProtocolFamily::AnthropicMessages,
            "anthropic",
        );
    }

    #[cfg(test)]
    fn record_rate_limit_from_headers_at(
        &self,
        headers: &std::collections::BTreeMap<String, String>,
        client_request_id: &str,
        ts_ms: u128,
    ) {
        self.record_rate_limit_from_headers_at_for_route(
            headers,
            (!client_request_id.is_empty()).then_some(client_request_id),
            lingxi_llm_client::protocol::ProtocolFamily::AnthropicMessages,
            "anthropic",
            ts_ms,
        );
    }

    fn record_prompt_cache_overage_from_headers(
        &self,
        headers: &std::collections::BTreeMap<String, String>,
        prepared: Option<&crate::client::PreparedPromptCacheContext>,
    ) {
        let Some(prepared) = prepared.filter(|facts| facts.is_subscriber) else {
            return;
        };
        let headers = headers
            .iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect::<Vec<_>>();
        let decoded =
            lingxi_llm_client::providers::anthropic::limits::quota_status_from_headers(&headers);
        if self.prompt_cache_overage.record(
            &prepared.scope,
            prepared.account_epoch,
            decoded.is_using_overage,
            Self::now_ms(),
        ) {
            *prepared
                .pending_overage
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        }
    }

    fn stage_prompt_cache_overage_from_429(
        &self,
        headers: &std::collections::BTreeMap<String, String>,
        prepared: Option<&crate::client::PreparedPromptCacheContext>,
    ) {
        let Some(prepared) = prepared.filter(|facts| facts.is_subscriber) else {
            return;
        };
        let headers = headers
            .iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect::<Vec<_>>();
        let decoded =
            lingxi_llm_client::providers::anthropic::limits::quota_status_from_429_headers(
                &headers,
            );
        *prepared
            .pending_overage
            .lock()
            .unwrap_or_else(|error| error.into_inner()) =
            Some(crate::PendingPromptCacheObservation {
                scope: prepared.scope.clone(),
                account_epoch: prepared.account_epoch,
                is_using_overage: decoded.is_using_overage,
                observed_at_ms: Self::now_ms(),
            });
    }

    fn record_prompt_cache_overage_from_quota_wait(
        &self,
        status_code: u16,
        headers: &std::collections::BTreeMap<String, String>,
        retry_watchdog_enabled: bool,
        prepared: Option<&crate::client::PreparedPromptCacheContext>,
    ) {
        let Some(prepared) = prepared.filter(|facts| facts.is_subscriber) else {
            return;
        };
        let headers = headers
            .iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect::<Vec<_>>();
        let Some(wait) =
            lingxi_llm_client::providers::anthropic::limits::retry_quota_window_wait_from_headers(
                status_code,
                &headers,
                retry_watchdog_enabled,
                std::time::SystemTime::now(),
            )
        else {
            return;
        };
        if self.prompt_cache_overage.record(
            &prepared.scope,
            prepared.account_epoch,
            wait.status.is_using_overage,
            Self::now_ms(),
        ) {
            *prepared
                .pending_overage
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        }
    }

    /// Whether the live subscription snapshot is a Pro or Enterprise plan —
    /// the `getSubscriptionType() === 'pro' || 'enterprise'` predicate gating
    /// the `seven_day_sonnet` wording (claude-code
    /// `rateLimitMessages.ts:176-181`).
    ///
    /// Reads the live [`Self::subscription`] slot directly (the snapshot
    /// carries `subscription_type`; [`SubscriberState`] does not). With no
    /// resolved snapshot, falls back to the build-time enterprise bit —
    /// `pro` is unknowable pre-snapshot, matching an unresolved
    /// `getSubscriptionType()` evaluating to neither.
    fn is_pro_or_enterprise(&self) -> bool {
        if let Some(slot) = &self.subscription {
            if let Ok(guard) = slot.read() {
                if let Some(snap) = guard.as_ref() {
                    return matches!(
                        snap.subscription_type.as_deref(),
                        Some("pro" | "enterprise")
                    );
                }
            }
        }
        self.subscriber.is_enterprise
    }

    /// Record the unified rate-limit context from a 429 **error** response —
    /// the Rust seam for claude-code `errors.ts:471-524`, which extracts the
    /// unified headers from the error itself when a turn dies on a 429
    /// (success-path recording never sees them).
    ///
    /// When the 429 carries unified headers (the
    /// `if (rateLimitType || overageStatus)` gate, `errors.ts:480`):
    /// 1. the forced-`rejected` limits view is STAGED in [`Self::pending_429`]
    ///    (TS updates its limits state from the error headers with
    ///    `status: 'rejected'`, `errors.ts:482-516`), and
    /// 2. the composed `getRateLimitErrorMessage` copy is cached for the
    ///    orchestrator's terminal-error re-map
    ///    (`OrchestratorError::RateLimitRejected`). A headerless OpenRouter
    ///    free-model 429 instead caches its `error.message` plus retry/model
    ///    switching guidance.
    ///
    /// The RAW per-window utilization is parsed from the SAME error headers
    /// UNCONDITIONALLY — `extractRawUtilization(headersToUse)` runs for ANY
    /// error headers (claudeAiLimits.ts:500), independent of the limits gate —
    /// and staged alongside.
    ///
    /// The staged slot is PROMOTED into the live `last_rate_limit` /
    /// `last_raw_utilization` caches only when the retry loop declares the
    /// error TERMINAL (via [`Self::promote_pending_429`]), mirroring the TS
    /// terminal catch handler `extractQuotaStatusFromError`
    /// (claudeAiLimits.ts:487) — NOT on a retried attempt that later recovers.
    /// This closes the prior per-attempt-write divergence (a
    /// retried-then-recovered 429 no longer plants a rejected snapshot).
    ///
    /// The staged slot is written on EVERY non-stale 429, even when both the
    /// gated limits view and the raw windows are empty/default. That preserves
    /// Claude Code's unconditional `rawUtilization = extractRawUtilization(...)`
    /// assignment on terminal 429s, allowing a headerless rejection to clear a
    /// previously non-empty raw snapshot.
    /// `body` is the 429's parsed JSON error body, when available — Task 5
    /// threads it through to [`crate::RateLimitInfo::from_429_error`] so the
    /// `Nqi(e)` `credits_required` / body-derived `overage_disabled_reason`
    /// can be recovered from the error BODY (not just the response headers).
    fn record_rate_limit_from_429_for_route(
        &self,
        headers: &std::collections::BTreeMap<String, String>,
        body: Option<&lingxi_llm_client::protocol::JsonPayload>,
        model: &str,
        client_request_id: Option<&str>,
        protocol: lingxi_llm_client::protocol::ProtocolFamily,
        provider_id: &str,
    ) -> bool {
        self.record_rate_limit_from_429_at_for_route(
            headers,
            body,
            model,
            client_request_id,
            protocol,
            provider_id,
            Self::now_ms(),
        )
    }

    fn record_rate_limit_from_429_at_for_route(
        &self,
        headers: &std::collections::BTreeMap<String, String>,
        body: Option<&lingxi_llm_client::protocol::JsonPayload>,
        model: &str,
        client_request_id: Option<&str>,
        protocol: lingxi_llm_client::protocol::ProtocolFamily,
        provider_id: &str,
        ts_ms: u128,
    ) -> bool {
        let hvec: Vec<(String, String)> = headers
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        *self.last_request_id.lock().unwrap() =
            match crate::execution::extract_response_request_id(protocol, provider_id, headers) {
                Some(server_id) => Some((server_id, RequestIdOrigin::Server)),
                None if client_request_id.is_some_and(|id| !id.is_empty()) => {
                    let client_request_id = client_request_id.unwrap_or_default();
                    Some((client_request_id.to_string(), RequestIdOrigin::Client))
                }
                None => None,
            };
        // `extractRawUtilization(headersToUse)` (claudeAiLimits.ts:500) runs
        // for ANY error headers, independent of the limits gate below.
        let decoded =
            lingxi_llm_client::providers::response_headers::ProviderResponseHeaders::decode(
                protocol,
                provider_id,
                &hvec,
                std::time::SystemTime::now(),
            )
            .anthropic_rate_limits
            .unwrap_or_default();
        let raw = RawUtilization::from_decoded(&decoded);
        let info = (protocol == lingxi_llm_client::protocol::ProtocolFamily::AnthropicMessages)
            .then(|| {
                lingxi_llm_client::providers::response_headers::AnthropicRateLimitHeaders::decode_429_error(
                    &hvec,
                    body,
                )
            })
            .flatten()
            .as_ref()
            .map(RateLimitInfo::from_decoded_429_error);

        // MESSAGE composition ports errors.ts:482-516 (a LOCAL limits object
        // built from the error headers) — kept verbatim; it is NOT staged and
        // is set per-attempt because the terminal error re-map reads it
        // directly (the most-recent-429 slot, cleared on success).
        let composed = info.as_ref().map(|info| {
            // `formatResetTime(…, true)` analogue for both reset headers
            // (`rateLimitMessages.ts:144-148`), formatted at error time.
            let formatted = formatted_reset_times_from_decoded(&decoded);
            rate_limit_error_message(
                info,
                &formatted.as_reset_times(),
                SubscriptionContext {
                    is_pro_or_enterprise: self.is_pro_or_enterprise(),
                },
            )
        });
        *self.last_429_message.lock().unwrap() = composed.flatten().or_else(|| {
            is_free_tier_model(model).then(|| openrouter_free_rate_limit_message(body))
        });

        // Monotonic guard (binary `Bha`/`Nha`): a stale (out-of-order) 429 must
        // not stage a snapshot that could later PROMOTE over a newer response's
        // state. The composed message above is per-attempt (most-recent-429)
        // and stays unconditional; only the promotable staged slot is gated.
        if self.rate_limit_record_stale(ts_ms) {
            return false;
        }
        // Stage EVERY non-stale 429 so the terminal promote can also write the
        // EMPTY raw snapshot and thereby clear stale raw-window state.
        *self.pending_429.lock().unwrap() = Some(Pending429 { info, raw });
        true
    }

    #[cfg(test)]
    fn record_rate_limit_from_429(
        &self,
        headers: &std::collections::BTreeMap<String, String>,
        body: Option<&lingxi_llm_client::protocol::JsonPayload>,
        model: &str,
    ) -> bool {
        self.record_rate_limit_from_429_for_route(
            headers,
            body,
            model,
            None,
            lingxi_llm_client::protocol::ProtocolFamily::AnthropicMessages,
            "anthropic",
        )
    }

    /// Discard any staged 429 snapshot. Called at drive entry and on success so
    /// a retried-then-recovered 429 (or a non-RateLimited terminal that leaves a
    /// staged slot) cannot promote into a LATER drive. Defensive backstop: the
    /// active cross-drive isolation is the per-attempt record stage-or-clear in
    /// [`Self::record_rate_limit_from_429_for_route`] (a fresh attempt always overwrites
    /// or clears the slot before the terminal promote runs); this guards against
    /// a future refactor that adds a promote-without-record path.
    fn clear_pending_429(&self) {
        *self.pending_429.lock().expect("pending_429 poisoned") = None;
    }

    /// Promote a staged 429 snapshot into the live caches — the Rust analogue
    /// of the TS terminal catch handler `extractQuotaStatusFromError`
    /// (claudeAiLimits.ts:487-515), which updates module state only when the
    /// turn DIES on a 429.
    ///
    /// `.take()`s [`Self::pending_429`]; when `Some`:
    /// - `info` `Some` → the forced-`rejected` limits snapshot replaces
    ///   `last_rate_limit`;
    /// - the raw per-window snapshot (including the EMPTY `{}` snapshot)
    ///   replaces `last_raw_utilization`.
    ///
    /// The orchestrator may still choose not to emit the EMPTY snapshot on its
    /// event stream, but the client cache preserves it so stale state can be
    /// cleared at the next seam that wants the exact current snapshot.
    /// Idempotent via `.take()`: a second call after promotion is a no-op.
    fn promote_pending_429(
        &self,
        prompt_cache: Option<&crate::client::PreparedPromptCacheContext>,
    ) {
        if let Some(pending) = self.pending_429.lock().unwrap().take() {
            if let Some(info) = pending.info {
                *self.last_rate_limit.lock().unwrap() = Some(info);
            }
            *self.last_raw_utilization.lock().unwrap() = Some(pending.raw);
        }
        let Some(prepared) = prompt_cache.filter(|facts| facts.is_subscriber) else {
            return;
        };
        let pending = prepared
            .pending_overage
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(pending) = pending {
            if pending.scope == prepared.scope && pending.account_epoch == prepared.account_epoch {
                self.prompt_cache_overage.record(
                    &pending.scope,
                    pending.account_epoch,
                    pending.is_using_overage,
                    pending.observed_at_ms,
                );
            }
        }
    }

    fn near_limit_wrap_up_threshold(&self) -> f64 {
        if let Some(slot) = &self.subscription {
            if let Ok(guard) = slot.read() {
                if let Some(snapshot) = guard.as_ref() {
                    return match snapshot.rate_limit_tier.as_deref() {
                        Some("default_claude_max_5x") => NEAR_LIMIT_WRAP_UP_MAX5X_THRESHOLD,
                        Some("default_claude_max_20x") => NEAR_LIMIT_WRAP_UP_MAX20X_THRESHOLD,
                        _ => NEAR_LIMIT_WRAP_UP_DEFAULT_THRESHOLD,
                    };
                }
            }
        }
        // The static subscriber seed carries only subscriber/enterprise bits,
        // not `getRateLimitTier()`. The oracle's `OZt(mw())` therefore falls
        // through to the default threshold until the live tier snapshot lands.
        NEAR_LIMIT_WRAP_UP_DEFAULT_THRESHOLD
    }

    fn update_near_limit_wrap_up_state(
        &self,
        info: &RateLimitInfo,
        raw: RawUtilization,
        _observation_ts_ms: u128,
    ) {
        // Oracle 2.1.252 `extractQuotaStatusFromHeaders` uses `Date.now()` for
        // expiry/future checks, independently of the observation timestamp
        // used by the stale-response guard. `five_hour` names the quota bucket;
        // it is not a "reset within five hours" duration predicate.
        let now_secs = u64::try_from(Self::now_ms() / 1000).unwrap_or(u64::MAX);
        let mut pending = self.pending_near_limit_wrap_up_hint.lock().unwrap();
        let mut window_key = self.near_limit_wrap_up_window_key.lock().unwrap();
        if window_key.is_some_and(|reset| reset < now_secs) {
            *pending = false;
            *window_key = None;
        }

        let Some(window) = raw.five_hour else {
            return;
        };
        if !window.utilization.is_finite()
            || window.resets_at <= now_secs
            || window.utilization < self.near_limit_wrap_up_threshold()
        {
            return;
        }

        // Oracle also requires `!aM()` here, where `aM()` is its separate
        // low-priority/slow-mode controller. LingXi does not implement that
        // subsystem, so every representable runtime state is the inactive
        // branch. If slow mode is added, it must suppress arming here and make
        // `consume_pending_near_limit_wrap_up_hint` clear-then-return-false.

        // Extra usage suppresses an armed hint but deliberately preserves the
        // reset key. If overage later turns off in the same window, the hint
        // must not re-arm (`nearLimitWrapUpWindowKey !== resets_at`).
        if matches!(
            info.overage_status.as_deref(),
            Some("allowed" | "allowed_warning")
        ) {
            *pending = false;
            return;
        }

        if *window_key != Some(window.resets_at) {
            *window_key = Some(window.resets_at);
            *pending = true;
        }
    }

    /// HTTP status code approximation for `emit_failed` (best-effort: only the
    /// variants that carry an HTTP status are non-None).
    fn status_of(err: &LlmError) -> Option<u16> {
        match err.classification_source() {
            LlmError::Authentication { .. } | LlmError::PermissionDenied { .. } => {
                err.http_status().or(Some(401))
            }
            LlmError::InvalidRequest { .. } | LlmError::ContextOverflow { .. } => Some(400),
            LlmError::RequestTooLarge => Some(413),
            LlmError::RateLimited { .. } | LlmError::QuotaExceeded => Some(429),
            LlmError::ModelUnavailable => Some(404),
            LlmError::ProviderInternal => Some(500),
            LlmError::ProviderTimeout { .. } => err.http_status(),
            LlmError::Overloaded { .. } => Some(529),
            LlmError::ProxyTunnelResponse { status, .. } => Some(*status),
            // No HTTP status: the request never reached the model API. The
            // refresh call to the IdP failed locally, so inventing a 401 here
            // would put a status in the transcript that no server ever sent.
            LlmError::AllAccountsUnavailable { .. }
            | LlmError::AccountStorageUnavailable
            | LlmError::OAuthRefreshDead
            | LlmError::InputBudgetExceeded { .. }
            | LlmError::Transport { .. }
            | LlmError::TransportTimeout { .. }
            | LlmError::TlsCert { .. }
            | LlmError::StreamInterrupted { .. }
            | LlmError::MalformedToolInput { .. }
            | LlmError::CostUnavailable { .. }
            | LlmError::FileUploadOutcomeUnknown { .. }
            | LlmError::UnsupportedCapability { .. }
            | LlmError::MediaDelegationUnavailable { .. }
            | LlmError::MediaDelegationPartial { .. }
            | LlmError::SettingsSource { .. }
            | LlmError::RequestDispatchRejected { .. }
            | LlmError::ApiAttemptsExhausted => None,
            LlmError::ProviderErrorText { .. } | LlmError::ProxyAuthHelperRetry { .. } => {
                unreachable!("classification_source removes carrier wrappers")
            }
        }
    }

    /// Native Anthropic returns some accumulated-request 413s as
    /// `invalid_request_error`, while the HTTP status is the authoritative
    /// `RequestTooLarge` signal. Preserve the provider-text wrapper and its
    /// status, but expose the semantic class expected by the Host's existing
    /// `image_error` surface. Other providers and context-window errors keep
    /// their original classification.
    fn classify_native_invalid_request_413(err: &mut LlmError) {
        if err.http_status() != Some(413)
            || err.native_anthropic_error_facts().is_none()
            || !matches!(err.classification_source(), LlmError::InvalidRequest { .. })
        {
            return;
        }
        *err.classification_source_mut() = LlmError::RequestTooLarge;
    }

    // ── Non-stream drive (Step 1 + 1b) ───────────────────────────────────────

    /// Shared non-stream retry driver. Accepts an already-built `LlmRequest` so
    /// purpose-specific canonical request entry points can route here.
    ///
    /// Step 1b: before classifying a retryable 5xx, the driver checks
    /// `x-should-retry: false` — that header makes the response terminal (same
    /// behaviour as api-client `retry.rs:196`).
    ///
    /// `dispatch` classifies the query for the `anthropic-dispatch-id` gate
    /// (`fB(i.querySource)`) and carries this query's `Kt` latch.
    #[allow(clippy::too_many_lines)]
    async fn drive_non_stream(
        &self,
        req: LlmRequest,
        retry_control: RetryControl,
        dispatch: DispatchHeaderState,
    ) -> Result<HistoryResponse, LlmError> {
        self.drive_non_stream_seeded_with_chain(
            req,
            retry_control,
            0,
            &[],
            dispatch,
            NonStreamDrivePolicy::Standard,
        )
        .await
    }

    /// Non-stream retry driver with a pre-seeded `consecutive_overloaded` counter
    /// and an optional fallback chain.
    ///
    /// The seed is set to 1 when this call is a non-streaming fallback triggered by
    /// a mid-stream `LlmError::Overloaded` — mirroring TS `claude.ts:2559`
    /// (`initialConsecutive529Errors: is529Error(streamingError) ? 1 : 0`).
    ///
    /// `chain` is the ordered slice of fallback models to walk on consecutive
    /// overload events.  `retry_control` must already carry `chain[0]` as
    /// `fallback_model` (set by [`Self::execute_non_stream_request`]); on
    /// each [`DriveStep::Fallback`] the loop advances `chain_idx` and rebuilds
    /// `retry_control` with `chain[chain_idx]` (or disables fallback when
    /// exhausted).
    // Keep the provider/retry state machine on the heap so every public wrapper
    // does not embed and move its full future on the caller's stack.
    fn drive_non_stream_seeded_with_chain<'a>(
        &'a self,
        req: LlmRequest,
        retry_control: RetryControl,
        initial_consecutive_overloaded: u8,
        chain: &'a [String],
        dispatch: DispatchHeaderState,
        policy: NonStreamDrivePolicy,
    ) -> crate::BoxFuture<'a, Result<HistoryResponse, LlmError>> {
        Box::pin(async move {
            let mut req = req;
            crate::anthropic_extra_body::capture(&mut req)?;
            let client = self.client.account_call_snapshot().await?;
            let owner = Arc::as_ptr(&self.client) as usize;
            ACCOUNT_CALL_CLIENT
                .scope((owner, client), async move {
                    let pooled = self.client().has_account_pool();
                    let scope = ModelCallRetryScope::current_or_new();
                    if pooled {
                        if let Some(error) = scope.account_replay_error() {
                            return Err(error);
                        }
                    }
                    let deadline =
                        if pooled {
                            Some(scope.account_deadline(
                                crate::model::request_timeout::non_stream_timeout()?,
                            ))
                        } else {
                            None
                        };
                    let drive = crate::model::request_trace::non_stream(boxed_model_future(|| {
                        self.drive_non_stream_inner(
                            req,
                            retry_control,
                            initial_consecutive_overloaded,
                            chain,
                            dispatch,
                            policy,
                        )
                    }));
                    if let Some(deadline) = deadline {
                        tokio::time::timeout_at(deadline, scope.run(drive))
                            .await
                            .map_err(|_| LlmError::TransportTimeout {
                                message: "logical account call deadline exceeded".into(),
                            })?
                    } else {
                        scope.run(drive).await
                    }
                })
                .await
        })
    }

    #[allow(clippy::too_many_lines)]
    async fn drive_non_stream_inner(
        &self,
        mut req: LlmRequest,
        mut retry_control: RetryControl,
        initial_consecutive_overloaded: u8,
        chain: &[String],
        mut dispatch: DispatchHeaderState,
        policy: NonStreamDrivePolicy,
    ) -> Result<HistoryResponse, LlmError> {
        if policy == NonStreamDrivePolicy::Standard
            && req.execution.thinking_recovery_scope.is_none()
        {
            req.execution.thinking_recovery_scope = Some(self.thinking_recovery_scope());
        }
        // Native captures `nt` once for this logical query, before any request
        // awaits. Retries keep the same identity even if a reset replaces the
        // conversation's active sticky-beta object while a response is pending.
        let native_tbc_attempt = (policy == NonStreamDrivePolicy::Standard)
            .then(|| {
                req.execution
                    .thinking_recovery_scope
                    .as_ref()
                    .map(|scope| scope.native_thinking_binding_controls_attempt())
            })
            .flatten();
        if policy == NonStreamDrivePolicy::Standard {
            self.capture_request_session_id(&mut req).await;
        }
        if req.execution.request_credentials.is_none()
            && self.native_api_system_route(&req.input.model, req.profile.as_deref())
        {
            req.execution.request_credentials = Some(crate::RequestCredentials::default());
        }
        let mut safety = crate::safety_observation::SafetyObservation::capture(&mut req);
        dispatch.context_hint_beta = req.execution.context_hint_beta;
        if req.execution.query_source.is_some() {
            dispatch.auxiliary = query_source_category(req.execution.query_source.as_deref())
                == Some(QuerySourceCategory::Auxiliary);
        }
        if req.execution.input_protocol.is_none() {
            req.execution.input_protocol =
                Some(self.protocol_for_model(&req.input.model, req.profile.as_deref())?);
        }
        let request_id = new_telemetry_id();
        let started = Instant::now();
        let allow_replay = allows_automatic_replay(&req);
        // Sibling connections of this model's provider group, captured from the
        // FIRST prepare: once `req.profile` is pinned to one connection a later
        // resolve sees only that one, so the remaining hops must be held here.
        let mut connection_chain: Vec<crate::ConnectionHop> = Vec::new();
        let mut connection_index = 0usize;
        let mut failover = crate::FailoverTriggers::NONE;
        let mut connections_captured = false;
        telemetry::emit_started(&self.analytics, &req.input.model, &request_id, false).await;
        if let Some(query_source) = req.execution.query_source.as_deref() {
            telemetry::emit_query_source(&self.analytics, &req.input.model, query_source).await;
        }

        // B6-T1: discard any 429 snapshot staged by a PRIOR drive (whose
        // terminal was non-rate-limited, so it never promoted) — TS module
        // state for the terminal catch handler is per-error, never carried
        // across calls.
        self.clear_pending_429();

        // Batch-5 Task 3: resolve the live subscriber state ONCE per drive call
        // (not per attempt) — RetryState persists across the retry loop, so the
        // 429/enterprise gate is stable for the whole request, matching the TS
        // granularity (the gate effectively stabilizes per request).
        let sub = self.effective_subscriber();
        let mut state = RetryState {
            consecutive_overloaded: initial_consecutive_overloaded,
            is_subscriber: sub.is_subscriber,
            is_enterprise: sub.is_enterprise,
            // Fail FAST on a rate limit that cannot clear in the backoff window
            // (a subscription plan's quota, an OpenRouter free-tier share);
            // API-key routes + Anthropic keep the parity 429-retry.
            rate_limit_terminal: rate_limit_cannot_clear(req.profile.as_deref(), &req.input.model),
            ..RetryState::default()
        };
        let retry_scope = match policy {
            NonStreamDrivePolicy::Standard => ModelCallRetryScope::current_or_new(),
            NonStreamDrivePolicy::ModelValidation => ModelCallRetryScope::default(),
        };
        let mut account_coordinator = self.make_account_coordinator(&req, &retry_scope).await?;
        if account_coordinator.is_some() && req.execution.api_attempts_left.is_none() {
            req.execution.api_attempts_left = Some(retry_scope.account_api_budget());
        }
        let context_1m_scope = (policy == NonStreamDrivePolicy::Standard)
            .then(|| req.execution.thinking_recovery_scope.clone())
            .flatten();
        retry_control = retry_scope.configure(&retry_control, &mut state);
        // thinking_budget for telemetry: Adaptive → 0, Enabled{b} → b.
        let thinking_budget: u32 = reasoning_budget(req.input.thinking.as_ref());
        // Index into `chain` for the NEXT fallback entry to use.
        // chain_idx=0 means chain[0] is the current fallback in `retry_control`.
        // After a Fallback step, chain_idx advances to point at the next entry.
        // When chain_idx >= chain.len(), the chain is exhausted.
        let mut chain_idx: usize = 0;
        let mut max_tokens_adjusted = false;
        let mut any_dispatched = false;
        // Native `oSe` is scoped to this logical query and survives every
        // prepare/retry within it; a later query gets a fresh one-shot repair.
        let mut server_fallback_beta_repair_attempted = false;
        let mut model_validation_context_1m_retried = false;
        let mut model_validation_oauth_refreshed = false;
        let mut suppress_context_1m_for_retry = false;
        let mut context_1m_ordinary_retry_attempted = false;
        let mut context_1m_repair_key: Option<crate::thinking_scope::Context1mRouteKey> = None;
        let caller_context_1m_suppressed = req.execution.context_1m_beta_suppressed;
        let timeout = match policy {
            NonStreamDrivePolicy::Standard => {
                Some(match req.execution.classifier_attempt_timeout_ms {
                    Some(milliseconds) => std::time::Duration::from_millis(milliseconds),
                    None => crate::model::request_timeout::non_stream_timeout()?,
                })
            }
            NonStreamDrivePolicy::ModelValidation => None,
        };
        let mut timeout_retries = crate::model::request_timeout::TimeoutRetryCount::default();
        let mut conversation_lease = if policy == NonStreamDrivePolicy::Standard
            && !req.execution.isolated_query
            && request_query_source_category(&req) == Some(QuerySourceCategory::Main)
        {
            ConversationLease::checkout(&self.responses_ws_session)
        } else {
            ConversationLease::auxiliary(&self.side_sessions)
        };
        let mut continuation_recovered = false;

        loop {
            if let Some(coordinator) = account_coordinator.as_mut() {
                if coordinator.active_scope().is_none() {
                    let selected = coordinator.select_with_scope(&retry_scope).await;
                    self.report_account_routing(coordinator.routing_event(
                        retry_scope.account_call_id(),
                        selected.as_ref().ok().map(|hop| hop.profile_name.clone()),
                    ))
                    .await;
                    let hop = selected?;
                    req.profile = Some(hop.profile_name);
                    req.input.model = hop.request_model;
                    req.execution.selected_account = coordinator.active_scope();
                    req.execution
                        .request_credentials
                        .get_or_insert_with(Default::default);
                    // SDK-owned continuation and socket state must remain tied
                    // to the selected account; ordinary token rotation is stable.
                    req.execution.account_scope = req
                        .execution
                        .selected_account
                        .as_ref()
                        .map(|scope| serde_json::to_string(scope).expect("account scope"));
                }
            }

            self.clamp_scope_output(&mut req, any_dispatched)?;
            if policy == NonStreamDrivePolicy::Standard {
                self.apply_native_main_thinking_policy(&mut req)?;
            }
            let context_1m_attempt_key = self.context_1m_route_key(&req);
            if policy == NonStreamDrivePolicy::Standard {
                req.execution.context_1m_beta_suppressed = caller_context_1m_suppressed
                    || context_1m_repair_key
                        .as_ref()
                        .is_some_and(|key| Some(key) == context_1m_attempt_key.as_ref())
                    || context_1m_scope
                        .as_ref()
                        .zip(context_1m_attempt_key.as_ref())
                        .is_some_and(|(scope, key)| scope.context_1m_refused_for(key));
            }
            let model_source_units = native_request_model_identity(&req);
            self.strip_cached_foundry_tool_features(&mut req, &model_source_units);
            // Strip rejected thinking before encode so Gemini / OpenAI-compat
            // thinking models can prepare. DeepSeek / Kimi skip this.
            // prepare → inject headers → execute.
            let preparing = tokio::time::Instant::now();
            let prepare_future = async {
                if policy == NonStreamDrivePolicy::Standard {
                    self.refresh_effort_settings(&mut req)?;
                    req.execution.resolve_native_effort = true;
                }
                self.client().bind_context_usage_for_route(&mut req)?;
                self.ensure_context_fit(&req).await?;
                let request_client = self.client();
                let mut prepared = request_client
                    .prepare_on(&req, self.transport.clone())
                    .await?;
                prepared.native_thinking_binding_controls_attempt = native_tbc_attempt.clone();
                if suppress_context_1m_for_retry {
                    Self::remove_context_1m_beta(&mut prepared);
                }
                self.capture_fast_account(&mut prepared).await?;
                prepared.thinking_display_probe = retry_scope.display_probe();
                Self::log_deepseek_prepared_request(&req.input.model, &prepared, false);
                let (dispatch_attempt, server_fallback_parameter_added) =
                    self.inject_headers(&mut prepared, dispatch)?;
                request_client
                    .seal_prepared_with_session(&mut prepared, Some(conversation_lease.session()))
                    .await?;
                self.validate_scope_output(&prepared)?;
                Ok((prepared, dispatch_attempt, server_fallback_parameter_added))
            };
            let prepared = match timeout {
                Some(timeout) => crate::execution::non_stream_bound(timeout, prepare_future).await,
                None => prepare_future.await,
            };
            let (mut prepared, dispatch_attempt, server_fallback_parameter_added) = match prepared {
                Ok(prepared) => prepared,
                Err(error) => {
                    if let Some(coordinator) = account_coordinator.as_mut() {
                        if self
                            .record_pool_failure(&req, coordinator, &error, None)
                            .await?
                        {
                            retry_scope.mark_account_failed(coordinator.last_failed_account_key());
                            if allows_account_switch(&req) {
                                continue;
                            }
                        }
                    }

                    telemetry::emit_failed(
                        &self.analytics,
                        &req.input.model,
                        &request_id,
                        Self::error_kind(&error),
                        Self::status_of(&error),
                    )
                    .await;
                    return Err(error);
                }
            };
            if !connections_captured {
                connections_captured = true;
                if policy == NonStreamDrivePolicy::Standard && account_coordinator.is_none() {
                    connection_chain.clone_from(&prepared.route.resolved_route.connection_chain);
                    failover = prepared.route.resolved_route.failover;
                }
            }
            // Pause the provider deadline while waiting for host admission.
            let prepare_elapsed = preparing.elapsed();
            let remaining = timeout.map(|timeout| timeout.saturating_sub(prepare_elapsed));
            let mut attempt = self.begin_model_attempt(&req, &prepared).await?;
            safety.inherit_if_missing(attempt.model_safety_observer());
            let dispatch_started = tokio::time::Instant::now();
            let admission = req.execution.request_dispatch_admission.clone();
            let dispatch_observer = req.execution.request_dispatch_observer.clone();
            let api_attempts_left = req.execution.api_attempts_left.clone();
            let mut admission_rejected = false;
            let mut dispatch_callback_rejected = false;
            let mut callback_error = None;
            let cache_snapshot = crate::prompt_cache::snapshot_prepared(&prepared);
            let openai_cache_snapshot = crate::prompt_cache::openai_snapshot_prepared(&prepared);
            let mctc_header_sent = Self::request_beta_tokens(&prepared).iter().any(|beta| {
                beta == lingxi_llm_client::providers::anthropic::beta_repair::Beta::MidConversationToolChanges.header()
            });
            let thinking_recovery_scope = prepared.thinking_recovery_scope.clone();
            let call = prepared.wire_call.take().expect("sealed call");
            let pricing =
                (self.estimator.is_some() || req.execution.model_attempt.is_some()).then(|| {
                    let snapshot = call.pricing_snapshot();
                    self.estimator.as_ref().map_or_else(
                        || snapshot.clone(),
                        |est| {
                            est.capture(
                                snapshot.clone(),
                                &prepared.route.resolved_route.pricing_model,
                            )
                        },
                    )
                });
            let dispatch_future = async {
                if req.execution.computer_submission.is_some()
                    && admission
                        .as_ref()
                        .is_some_and(|admission| !admission.is_admitted())
                {
                    admission_rejected = true;
                    return Err(LlmError::InvalidRequest {
                        message: "host rejected request dispatch admission".into(),
                    });
                }
                prepared.before_computer_submit().await?;
                if let Some(quota) = &self.scope_output_quota {
                    if let Err(error) = quota.authorize_dispatch().await {
                        // Scope revocation is a host admission rejection even
                        // when it precedes the physical dispatch callback.
                        admission_rejected |= quota.is_revoked();
                        return Err(error);
                    }
                }
                let mut api_attempt_reservation = None;
                let received = conversation_lease
                    .session()
                    .dispatch(call, || {
                        if admission
                            .as_ref()
                            .is_some_and(|admission| !admission.is_admitted())
                            || self
                                .scope_output_quota
                                .as_ref()
                                .is_some_and(|quota| quota.is_revoked())
                        {
                            admission_rejected = true;
                            dispatch_callback_rejected = true;
                            return Err(crate::execution::wire_error(LlmError::InvalidRequest {
                                message: "host rejected request dispatch admission".into(),
                            }));
                        }
                        if let Some(budget) = api_attempts_left.as_ref() {
                            let Some(reservation) = budget.reserve() else {
                                dispatch_callback_rejected = true;
                                callback_error = Some(LlmError::ApiAttemptsExhausted);
                                return Err(crate::execution::wire_error(
                                    LlmError::ApiAttemptsExhausted,
                                ));
                            };
                            api_attempt_reservation = Some(reservation);
                        }
                        let scope_reservation = match self.scope_output_quota.as_ref() {
                            Some(quota) => {
                                let Some(reservation) = quota.reserve() else {
                                    dispatch_callback_rejected = true;
                                    callback_error = Some(LlmError::ApiAttemptsExhausted);
                                    return Err(crate::execution::wire_error(
                                        LlmError::ApiAttemptsExhausted,
                                    ));
                                };
                                Some(reservation)
                            }
                            None => None,
                        };
                        if let Err(error) = attempt.mark_dispatched() {
                            dispatch_callback_rejected = true;
                            return Err(crate::execution::wire_error(error));
                        }
                        if let Some(reservation) = api_attempt_reservation.take() {
                            reservation.commit();
                        }
                        if let Some(reservation) = scope_reservation {
                            reservation.commit();
                        }
                        if mctc_header_sent {
                            if let Some(scope) = thinking_recovery_scope.as_ref() {
                                scope.mark_mid_conversation_tool_changes_sent();
                            }
                        }
                        if let Some(observer) = dispatch_observer.as_ref() {
                            observer.mark_dispatched();
                        }
                        any_dispatched = true;
                        crate::prompt_cache::observe_snapshot(cache_snapshot.clone());
                        crate::prompt_cache::observe_openai_snapshot(openai_cache_snapshot.clone());
                        Ok(())
                    })
                    .await;
                let received = match received {
                    Ok(received) => received,
                    Err(error) => {
                        return Err(callback_error
                            .take()
                            .unwrap_or_else(|| crate::upstream::error(error)));
                    }
                };
                received.collect().await.map_err(crate::upstream::error)
            };
            let resp_result = match remaining {
                Some(remaining) => {
                    crate::execution::non_stream_bound(remaining, dispatch_future).await
                }
                None => dispatch_future.await,
            };

            if dispatch_callback_rejected {
                if let Some(submission) = req.execution.computer_submission.as_ref() {
                    submission.not_submitted().await?;
                }
            }

            match resp_result {
                Err(mut transport_err) => {
                    Self::classify_native_invalid_request_413(&mut transport_err);
                    self.observe_native_thinking_resumption_refusal(&transport_err);
                    safety.error(&transport_err);
                    if admission_rejected {
                        attempt.finish().await?;
                        return Err(LlmError::RequestDispatchRejected {
                            prior_dispatch: any_dispatched,
                        });
                    }
                    let timeout_limit_exhausted = timeout.is_some_and(|timeout| {
                        timeout_retries.exhausted_from_environment(
                            req.execution.failed_stream_outlasted_timeout,
                            &transport_err,
                            timeout,
                            prepare_elapsed.saturating_add(dispatch_started.elapsed()),
                        )
                    });
                    attempt.finish().await?;
                    if timeout_limit_exhausted {
                        telemetry::emit_failed(
                            &self.analytics,
                            &req.input.model,
                            &request_id,
                            Self::error_kind(&transport_err),
                            None,
                        )
                        .await;
                        return Err(transport_err);
                    }
                    if let Some(retried) = self
                        .retry_proxy_auth_helper(
                            &transport_err,
                            &retry_scope,
                            &mut state,
                            &retry_control,
                            thinking_budget,
                        )
                        .await
                    {
                        if retried {
                            continue;
                        }
                        telemetry::emit_failed(
                            &self.analytics,
                            &req.input.model,
                            &request_id,
                            Self::error_kind(&transport_err),
                            Self::status_of(&transport_err),
                        )
                        .await;
                        return Err(transport_err);
                    }
                    if transport_err.is_proxy_tunnel_auth_rejection() {
                        telemetry::emit_failed(
                            &self.analytics,
                            &req.input.model,
                            &request_id,
                            Self::error_kind(&transport_err),
                            Self::status_of(&transport_err),
                        )
                        .await;
                        return Err(transport_err);
                    }
                    if policy == NonStreamDrivePolicy::ModelValidation {
                        if let Some(fallback) = Self::note_dispatch_header_failure(
                            &mut dispatch,
                            &dispatch_attempt,
                            &transport_err,
                            None,
                        ) {
                            self.report_dispatch_fallback(&req, fallback, None).await;
                            continue;
                        }
                        telemetry::emit_failed(
                            &self.analytics,
                            &req.input.model,
                            &request_id,
                            Self::error_kind(&transport_err),
                            Self::status_of(&transport_err),
                        )
                        .await;
                        return Err(transport_err);
                    }
                    if !allow_replay {
                        telemetry::emit_failed(
                            &self.analytics,
                            &req.input.model,
                            &request_id,
                            Self::error_kind(&transport_err),
                            Self::status_of(&transport_err),
                        )
                        .await;
                        return Err(transport_err);
                    }
                    if account_coordinator.is_some()
                        && matches!(
                            transport_err.classification_source(),
                            LlmError::Transport { .. }
                                | LlmError::TransportTimeout { .. }
                                | LlmError::StreamInterrupted { .. }
                        )
                    {
                        return Err(transport_err);
                    }
                    if let Some(fallback) = Self::note_dispatch_header_failure(
                        &mut dispatch,
                        &dispatch_attempt,
                        &transport_err,
                        None,
                    ) {
                        self.report_dispatch_fallback(&req, fallback, None).await;
                        continue;
                    }
                    if let Some(coordinator) = account_coordinator.as_mut() {
                        match self
                            .refresh_pool_account(&mut req, &retry_scope, &transport_err)
                            .await
                        {
                            Ok(true) => continue,
                            Err(refresh_error) => {
                                self.record_pool_refresh_failure(&req, coordinator, &refresh_error)
                                    .await?;
                                retry_scope
                                    .mark_account_failed(coordinator.last_failed_account_key());
                                if allows_account_switch(&req) {
                                    continue;
                                }
                                return Err(refresh_error.error);
                            }
                            Ok(false) => {}
                        }
                        if self
                            .record_pool_failure(&req, coordinator, &transport_err, None)
                            .await?
                        {
                            retry_scope.mark_account_failed(coordinator.last_failed_account_key());
                            if allows_account_switch(&req) {
                                continue;
                            }
                            return Err(transport_err);
                        }
                        // Unknown transport settlement cannot be replayed under a
                        // different account or by the standalone retry driver.
                        if matches!(
                            transport_err.classification_source(),
                            LlmError::Transport { .. } | LlmError::TransportTimeout { .. }
                        ) {
                            return Err(transport_err);
                        }
                    }
                    if let Some(next) = advance_connection(
                        &mut req,
                        &mut state,
                        &connection_chain,
                        &mut connection_index,
                        failover,
                        &transport_err,
                    ) {
                        tracing::info!(
                            event = "connection_failover",
                            next_connection = %next,
                            "endpoint failed; retrying the same model on the next connection"
                        );
                        continue;
                    }
                    // Transport-layer failure; feed into the retry driver.
                    let step = retry_scope.next_step(
                        &mut state,
                        &retry_control,
                        &transport_err,
                        thinking_budget,
                        self.settings_backoff_ms,
                    );
                    if let DriveStep::RetryAfter(delay) = step {
                        self.report_and_sleep_retry(&transport_err, delay, &state, &retry_control)
                            .await;
                        continue;
                    }
                    telemetry::emit_failed(
                        &self.analytics,
                        &req.input.model,
                        &request_id,
                        Self::error_kind(&transport_err),
                        None,
                    )
                    .await;
                    return Err(transport_err);
                }
                Ok(collected) => {
                    let provider_resp = crate::execution::response(
                        collected.response(),
                        prepared.route.protocol,
                        crate::execution::response_provider_id(
                            &prepared.route.resolved_route.provider_id,
                        ),
                    );
                    let outgoing_client_request_id =
                        collected.client_request_id().map(str::to_owned);
                    // Step 1b: x-should-retry: false is terminal for retryable 5xx.
                    let x_should_retry_false = provider_resp
                        .headers
                        .get("x-should-retry")
                        .is_some_and(|v| v.as_str() == "false");

                    let server_fallback_facts = collected.anthropic_fallback();
                    let server_fallback_quote =
                        prepared.server_fallback_lane.as_ref().and_then(|lane| {
                            frozen_server_fallback_quote(
                                pricing.as_ref(),
                                &prepared.route.resolved_route.pricing_model,
                                &lane.model,
                                server_fallback_facts.as_ref(),
                                collected.inference_report(),
                            )
                        });
                    let estimate = match &server_fallback_quote {
                        Some(quote) => quote.estimate.clone(),
                        None => frozen_stream_quote(
                            pricing.as_ref(),
                            &prepared.route.resolved_route.pricing_model,
                            collected.usage_report(),
                            collected.inference_report(),
                        ),
                    };
                    let mut extracted_usage = crate::upstream::usage(
                        collected.usage_report(),
                        collected.inference_report(),
                    );
                    if let Some((usage, completeness)) = &mut extracted_usage {
                        usage.cost_estimate = estimate.clone();
                        if let Some(quote) = &server_fallback_quote {
                            crate::history_projection::attach_server_fallback_cost_quote(
                                &mut usage.provider_metadata,
                                quote.metadata.clone(),
                            )?;
                        }
                        attempt.observe(usage, *completeness);
                    }
                    let decoded = crate::execution::decode(&collected).and_then(|mut decoded| {
                        safety.response(&decoded);
                        let server_event=prepared.server_fallback_lane.as_ref().and_then(|_|lingxi_llm_client::providers::anthropic::fallback_response::project_nonstream(&mut decoded,&prepared.route.resolved_route.request_model,provider_resp.request_id.clone()));
                        let mut response=crate::history_projection::project_response(
                            decoded,
                            provider_resp.clone(),
                            crate::upstream::family(&prepared.route.protocol),
                        )?;
                        if prepared.local_tool_search_admitted {
                            crate::history_projection::admit_local_tool_search(&mut response)?;
                        }
                        if let Some(prefix) = req.execution.context_usage_prefix.as_ref().filter(|prefix| prefix.matches_prompt(&req)) {
                            prefix.attach(&mut response.usage)?;
                        }
                        let budget = prepared_output_budget_observation(&prepared, &req.input);
                        crate::history_projection::attach_output_budget(
                            &mut response.provider_metadata,
                            budget.clone(),
                        )?;
                        crate::history_projection::attach_output_budget(
                            &mut response.usage.provider_metadata,
                            budget,
                        )?;
                        let per_turn_effort = self.prepared_per_turn_effort(&prepared);
                        response.set_per_turn_effort(per_turn_effort.as_ref())?;
                        response.usage.account_usage = account_coordinator
                            .as_ref()
                            .and_then(|coordinator| coordinator.usage_attribution());
                        response.usage.cost_estimate = estimate.clone();
                        if let Some(quote) = &server_fallback_quote {
                            crate::history_projection::attach_server_fallback_cost_quote(
                                &mut response.provider_metadata,
                                quote.metadata.clone(),
                            )?;
                            crate::history_projection::attach_server_fallback_cost_quote(
                                &mut response.usage.provider_metadata,
                                quote.metadata.clone(),
                            )?;
                        }
                        if let (Some(event),Some(lane))=(server_event,prepared.server_fallback_lane.clone()) {
                            let event = serde_json::to_value(crate::history::HistoryServerFallback {
                                event,
                                profile: prepared.route.resolved_route.profile_name.clone(),
                                lane,
                            })
                            .map_err(|error| LlmError::InvalidRequest {
                                message: error.to_string(),
                            })?;
                            let event = lingxi_llm_client::protocol::JsonPayload::from_generated_value(&event)
                                .map_err(|error| LlmError::InvalidRequest {
                                    message: error.to_string(),
                                })?;
                            crate::history_projection::append_observation(
                                &mut response.provider_metadata,
                                "server_fallback_events",
                                event,
                            )?;
                        }
                        Ok(response)
                    });
                    if extracted_usage.is_none() {
                        if let Ok(response) = &decoded {
                            let completeness =
                                if crate::model_attempt::has_usage_report(&response.usage) {
                                    crate::ModelAttemptUsageCompleteness::Complete
                                } else {
                                    crate::ModelAttemptUsageCompleteness::Partial
                                };
                            attempt.observe(&response.usage, completeness);
                        }
                    }
                    let recover_continuation = !continuation_recovered
                        && allow_replay
                        && conversation_lease.session().recover(collected.response());
                    attempt.finish().await?;
                    collected.finish().await;
                    if recover_continuation {
                        continuation_recovered = true;
                        continue;
                    }
                    match decoded {
                        Ok(mut response) => {
                            if let Some(binding) = prepared.computer_binding.as_ref() {
                                crate::history_projection::attach_computer_binding(
                                    &mut response.provider_metadata,
                                    binding,
                                )?;
                            }
                            Self::settle_thinking_display_probe(&prepared, &retry_scope);
                            // Feed rate-limit headers from every 2xx success response.
                            self.record_rate_limit_from_headers_for_route(
                                &provider_resp.headers,
                                outgoing_client_request_id.as_deref(),
                                prepared.route.protocol,
                                crate::execution::response_provider_id(
                                    &prepared.route.resolved_route.provider_id,
                                ),
                            );
                            self.record_prompt_cache_overage_from_headers(
                                &provider_resp.headers,
                                prepared.prompt_cache.as_ref(),
                            );
                            // 3c-T3: populate response.cost when an estimator is wired.
                            // Unpriced or unknown models leave response.cost = None — never an error.
                            response.cost = estimate;
                            let elapsed_ms =
                                u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                            telemetry::emit_succeeded(
                                &self.analytics,
                                &req.input.model,
                                &request_id,
                                elapsed_ms,
                                provider_resp.status,
                            )
                            .await;
                            if req.execution.capture_retry_count {
                                if !response.provider_metadata.is_root_object() {
                                    response.provider_metadata =
                                        lingxi_llm_client::protocol::JsonPayload::parse("{}")
                                            .expect("empty metadata object is valid JSON");
                                }
                                let retry_count = serde_json::to_value(retry_scope.retry_count())
                                    .map_err(|error| LlmError::InvalidRequest {
                                    message: error.to_string(),
                                })?;
                                let retry_count =
                                    lingxi_llm_client::protocol::JsonPayload::from_generated_value(
                                        &retry_count,
                                    )
                                    .map_err(|error| {
                                        LlmError::InvalidRequest {
                                            message: error.to_string(),
                                        }
                                    })?;
                                response.provider_metadata = response
                                    .provider_metadata
                                    .with_object_field("_lingxi_retry_count", &retry_count)
                                    .map_err(crate::upstream::error)?;
                            }
                            // #5: surface this drive's retry count to the cost
                            // path via `last_retry_count()`.
                            *self.last_retry_count.lock().unwrap() = retry_scope.retry_count();
                            if context_1m_repair_key
                                .as_ref()
                                .is_some_and(|key| Some(key) == context_1m_attempt_key.as_ref())
                            {
                                if let Some((scope, key)) = context_1m_scope
                                    .as_ref()
                                    .zip(context_1m_attempt_key.clone())
                                {
                                    scope.mark_context_1m_refused_for(key);
                                }
                            }
                            if let Some(coordinator) = account_coordinator.as_mut() {
                                coordinator.succeeded().await;
                            }
                            return Ok(response);
                        }
                        Err(mut decode_err) => {
                            Self::classify_native_invalid_request_413(&mut decode_err);
                            self.observe_native_thinking_resumption_refusal(&decode_err);
                            safety.error(&decode_err);
                            if policy == NonStreamDrivePolicy::Standard
                                && !context_1m_ordinary_retry_attempted
                                && self.native_context_1m_ordinary_refusal(
                                    &prepared,
                                    provider_resp.status,
                                    &provider_resp.body_json,
                                )
                            {
                                context_1m_ordinary_retry_attempted = true;
                                context_1m_repair_key = context_1m_attempt_key.clone();
                                req.execution.context_1m_beta_suppressed = true;
                                continue;
                            }
                            if policy == NonStreamDrivePolicy::Standard
                                && self.record_native_thinking_type_rejection(
                                    &req,
                                    &prepared,
                                    &decode_err,
                                    provider_resp.status,
                                    &retry_scope,
                                )
                            {
                                continue;
                            }
                            if policy == NonStreamDrivePolicy::Standard
                                && Self::native_thinking_binding_controls_qee_refusal(
                                    &prepared,
                                    &decode_err,
                                    provider_resp.status,
                                )
                            {
                                Self::refuse_native_thinking_binding_controls(
                                    &mut req,
                                    &mut prepared,
                                );
                                continue;
                            }
                            if let Some(retried) = self
                                .retry_proxy_auth_helper(
                                    &decode_err,
                                    &retry_scope,
                                    &mut state,
                                    &retry_control,
                                    thinking_budget,
                                )
                                .await
                            {
                                if retried {
                                    continue;
                                }
                                telemetry::emit_failed(
                                    &self.analytics,
                                    &req.input.model,
                                    &request_id,
                                    Self::error_kind(&decode_err),
                                    Self::status_of(&decode_err),
                                )
                                .await;
                                return Err(decode_err);
                            }
                            if decode_err.is_proxy_tunnel_auth_rejection() {
                                telemetry::emit_failed(
                                    &self.analytics,
                                    &req.input.model,
                                    &request_id,
                                    Self::error_kind(&decode_err),
                                    Self::status_of(&decode_err),
                                )
                                .await;
                                return Err(decode_err);
                            }
                            if policy == NonStreamDrivePolicy::ModelValidation
                                && !model_validation_context_1m_retried
                                && Self::request_beta_tokens(&prepared)
                                    .iter()
                                    .any(|beta| beta == crate::model::betas::CONTEXT_1M)
                                && self.native_context_1m_resend_allowed(&prepared)
                                && Self::native_context_1m_probe_refusal(
                                    provider_resp.status,
                                    &provider_resp.body_json,
                                )
                            {
                                model_validation_context_1m_retried = true;
                                suppress_context_1m_for_retry = true;
                                req.execution.context_1m_beta_suppressed = true;
                                continue;
                            }
                            if policy == NonStreamDrivePolicy::ModelValidation
                                && !model_validation_oauth_refreshed
                                && (provider_resp.status == 401
                                    || native_v_oauth_revocation(
                                        provider_resp.status,
                                        decode_err.provider_message(),
                                    ))
                            {
                                let profile = &prepared.route.resolved_route.profile_name;
                                if let Some(rejected) =
                                    Self::captured_request_credential(&req, profile)
                                {
                                    if let Some(refreshed) = self
                                        .client()
                                        .refresh_rejected_anthropic_oauth(
                                            &req.input.model,
                                            Some(profile),
                                            &rejected,
                                        )
                                        .await?
                                    {
                                        model_validation_oauth_refreshed = true;
                                        Self::replace_request_credential(
                                            &mut req,
                                            profile,
                                            crate::auth::provider::VersionedCredential {
                                                credential: refreshed,
                                                credential_revision: None,
                                            },
                                        );
                                        continue;
                                    }
                                }
                            }
                            if policy == NonStreamDrivePolicy::ModelValidation {
                                let model_source_units = native_request_model_identity(&req);
                                let foundry_observation = self
                                    .record_foundry_capability_observation(
                                        &req.input.model,
                                        &model_source_units,
                                        &prepared.route.resolved_route.profile_name,
                                        prepared.route.protocol,
                                        &prepared.route.resolved_route.provider_id,
                                        provider_resp.status,
                                        &provider_resp.body_json,
                                        decode_err.provider_message(),
                                    );
                                if foundry_observation.is_some()
                                    && self.strip_cached_foundry_tool_features(
                                        &mut req,
                                        &model_source_units,
                                    )
                                {
                                    continue;
                                }
                                if let Some(fallback) = Self::note_dispatch_header_failure(
                                    &mut dispatch,
                                    &dispatch_attempt,
                                    &decode_err,
                                    Some((provider_resp.status, x_should_retry_false)),
                                ) {
                                    self.report_dispatch_fallback(
                                        &req,
                                        fallback,
                                        provider_resp.request_id.as_deref(),
                                    )
                                    .await;
                                    continue;
                                }
                                telemetry::emit_failed(
                                    &self.analytics,
                                    &req.input.model,
                                    &request_id,
                                    Self::error_kind(&decode_err),
                                    Self::status_of(&decode_err),
                                )
                                .await;
                                return Err(decode_err);
                            }
                            if Self::repair_server_fallback_beta_rejection(
                                &prepared,
                                provider_resp.status,
                                &provider_resp.body_json,
                                server_fallback_parameter_added,
                                server_fallback_beta_repair_attempted,
                            ) {
                                server_fallback_beta_repair_attempted = true;
                                continue;
                            }
                            if allow_replay
                                && self.probe_thinking_display_error(
                                    &prepared,
                                    &retry_scope,
                                    provider_resp.status,
                                    &provider_resp.body_json,
                                )
                            {
                                continue;
                            }
                            if allow_replay
                                && self.repair_fast_model_rejection(
                                    &mut req,
                                    &prepared,
                                    provider_resp.status,
                                    &provider_resp.body_json,
                                )
                            {
                                continue;
                            }
                            if allow_replay {
                                if let Some(fallback) = Self::note_dispatch_header_failure(
                                    &mut dispatch,
                                    &dispatch_attempt,
                                    &decode_err,
                                    Some((provider_resp.status, x_should_retry_false)),
                                ) {
                                    self.report_dispatch_fallback(
                                        &req,
                                        fallback,
                                        provider_resp.request_id.as_deref(),
                                    )
                                    .await;
                                    continue;
                                }
                            }
                            let model_source_units = native_request_model_identity(&req);
                            let foundry_observation = self.record_foundry_capability_observation(
                                &req.input.model,
                                &model_source_units,
                                &prepared.route.resolved_route.profile_name,
                                prepared.route.protocol,
                                &prepared.route.resolved_route.provider_id,
                                provider_resp.status,
                                &provider_resp.body_json,
                                decode_err.provider_message(),
                            );
                            if foundry_observation.is_some()
                                && self.strip_cached_foundry_tool_features(
                                    &mut req,
                                    &model_source_units,
                                )
                            {
                                continue;
                            }
                            if policy == NonStreamDrivePolicy::Standard
                                && self.native_thinking_binding_controls_hq_unknown_refusal(
                                    &prepared,
                                    &decode_err,
                                    provider_resp.status,
                                    &provider_resp.body_json,
                                )
                            {
                                Self::refuse_native_thinking_binding_controls(
                                    &mut req,
                                    &mut prepared,
                                );
                                continue;
                            }
                            if policy == NonStreamDrivePolicy::Standard {
                                if let Some(retried) = self
                                    .repair_native_prefix_lock(
                                        &mut req,
                                        &prepared,
                                        &decode_err,
                                        provider_resp.status,
                                        &retry_scope,
                                    )
                                    .await
                                {
                                    if retried {
                                        continue;
                                    }
                                    telemetry::emit_failed(
                                        &self.analytics,
                                        &req.input.model,
                                        &request_id,
                                        Self::error_kind(&decode_err),
                                        Self::status_of(&decode_err),
                                    )
                                    .await;
                                    return Err(decode_err);
                                }
                            }
                            // Capacity acceptance precedes retry-decline headers in native eWo.
                            if account_coordinator.is_none() && crate::model::retry_scope::http_retry_decline_is_terminal(
                                provider_resp.status,
                                x_should_retry_false,
                                lingxi_llm_client::providers::anthropic::response_policy::has_overload_payload(&provider_resp.body_json),
                                crate::model::retry::retry_watchdog_from_env(),
                            ) {
                                telemetry::emit_failed(
                                    &self.analytics,
                                    &req.input.model,
                                    &request_id,
                                    Self::error_kind(&decode_err),
                                    Self::status_of(&decode_err),
                                )
                                .await;
                                return Err(decode_err);
                            }

                            // Rate-limited: resolve delay from headers.
                            let mut effective_err = decode_err.clone();
                            if let LlmError::RateLimited { retry_after, .. } =
                                decode_err.classification_source()
                            {
                                // Task 6 (batch 5): capture the 429's OWN
                                // unified headers (errors.ts:471-516) so a
                                // terminal 429 can surface the limits copy.
                                self.record_rate_limit_from_429_for_route(
                                    &provider_resp.headers,
                                    Some(&provider_resp.body_json),
                                    &req.input.model,
                                    outgoing_client_request_id.as_deref(),
                                    prepared.route.protocol,
                                    crate::execution::response_provider_id(
                                        &prepared.route.resolved_route.provider_id,
                                    ),
                                );
                                self.stage_prompt_cache_overage_from_429(
                                    &provider_resp.headers,
                                    prepared.prompt_cache.as_ref(),
                                );
                                let delay = retry_after.or_else(|| {
                                    Self::resolve_retry_after(
                                        &provider_resp.headers,
                                        prepared.route.protocol,
                                        crate::execution::response_provider_id(
                                            &prepared.route.resolved_route.provider_id,
                                        ),
                                    )
                                });
                                if let Some(delay) = delay {
                                    telemetry::emit_rate_limited(
                                        &self.analytics,
                                        &req.input.model,
                                        u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
                                    )
                                    .await;
                                }
                                if let LlmError::RateLimited {
                                    retry_after: effective_retry_after,
                                    ..
                                } = effective_err.classification_source_mut()
                                {
                                    *effective_retry_after = delay;
                                }
                            }

                            if !allow_replay {
                                if matches!(
                                    decode_err.classification_source(),
                                    LlmError::RateLimited { .. }
                                ) {
                                    self.promote_pending_429(prepared.prompt_cache.as_ref());
                                }
                                telemetry::emit_failed(
                                    &self.analytics,
                                    &req.input.model,
                                    &request_id,
                                    Self::error_kind(&decode_err),
                                    Self::status_of(&decode_err),
                                )
                                .await;
                                return Err(decode_err);
                            }

                            // 2.1.198 `V_c`/`G_c`/`s_f` + `Ygf`: an AWS-auth
                            // failure (401/403) on the Bedrock provider runs
                            // the awsAuthRefresh flow (`ZBd`) and retries,
                            // bounded at AWS_AUTH_MAX_ATTEMPTS (Ygf=2). The
                            // binary clears the memoized credential resolver
                            // (`xce()`) and lets the retry's credential
                            // resolve run ZBd; lingxi resolves credentials
                            // inside `prepare()`, so the flow runs inline
                            // before the re-prepare. Once the bound is hit
                            // the error falls through to the normal driver
                            // (Authentication ⇒ Terminal — the binary's
                            // `api_request_aws_auth_exhausted` throw).
                            if let Some(aws) = &self.aws_auth {
                                if crate::auth::external_aws::is_aws_auth_error(
                                    &decode_err,
                                    &prepared.route.resolved_route.provider_id,
                                ) && retry_scope.take_credential_renewal()
                                {
                                    aws.refresh().await;
                                    continue;
                                }
                            }

                            if let Some(coordinator) = account_coordinator.as_mut() {
                                match self
                                    .refresh_pool_account(&mut req, &retry_scope, &effective_err)
                                    .await
                                {
                                    Ok(true) => continue,
                                    Err(refresh_error) => {
                                        self.record_pool_refresh_failure(
                                            &req,
                                            coordinator,
                                            &refresh_error,
                                        )
                                        .await?;
                                        retry_scope.mark_account_failed(
                                            coordinator.last_failed_account_key(),
                                        );
                                        if allows_account_switch(&req) {
                                            continue;
                                        }
                                        return Err(refresh_error.error);
                                    }
                                    Ok(false) => {}
                                }
                                if self
                                    .record_pool_failure(
                                        &req,
                                        coordinator,
                                        &effective_err,
                                        Self::resolve_retry_after(
                                            &provider_resp.headers,
                                            prepared.route.protocol,
                                            crate::execution::response_provider_id(
                                                &prepared.route.resolved_route.provider_id,
                                            ),
                                        ),
                                    )
                                    .await?
                                {
                                    retry_scope
                                        .mark_account_failed(coordinator.last_failed_account_key());
                                    if allows_account_switch(&req) {
                                        continue;
                                    }
                                    return Err(effective_err);
                                }
                                // Unknown transport settlement cannot be replayed under a
                                // different account or by the standalone retry driver.
                                if matches!(
                                    effective_err.classification_source(),
                                    LlmError::Transport { .. } | LlmError::TransportTimeout { .. }
                                ) {
                                    return Err(effective_err);
                                }
                            }
                            if let Some(next) = advance_connection(
                                &mut req,
                                &mut state,
                                &connection_chain,
                                &mut connection_index,
                                failover,
                                &effective_err,
                            ) {
                                tracing::info!(
                                    event = "connection_failover",
                                    next_connection = %next,
                                    "endpoint failed; retrying the same model on the next connection"
                                );
                                continue;
                            }
                            let step = guard_max_tokens_adjustment(
                                retry_scope.next_step(
                                    &mut state,
                                    &retry_control,
                                    &effective_err,
                                    thinking_budget,
                                    self.settings_backoff_ms,
                                ),
                                req.input.max_tokens,
                                max_tokens_adjusted,
                            );
                            match step {
                                DriveStep::RetryAfter(delay) => {
                                    self.record_prompt_cache_overage_from_quota_wait(
                                        provider_resp.status,
                                        &provider_resp.headers,
                                        retry_control.watchdog,
                                        prepared.prompt_cache.as_ref(),
                                    );
                                    self.report_and_sleep_retry(
                                        &effective_err,
                                        delay,
                                        &state,
                                        &retry_control,
                                    )
                                    .await;
                                    continue;
                                }
                                DriveStep::AdjustMaxTokens(new_max) => {
                                    // Emit telemetry for the overflow adjustment.
                                    if let Some(overflow) =
                                        crate::model::overflow::parse_overflow_message(
                                            match &decode_err {
                                                LlmError::InvalidRequest { message } => message,
                                                _ => "",
                                            },
                                        )
                                    {
                                        telemetry::emit_max_tokens_overflow_adjustment(
                                            &self.analytics,
                                            &req.input.model,
                                            overflow.input_tokens,
                                            overflow.context_limit,
                                            new_max,
                                            state.attempt,
                                        )
                                        .await;
                                    }
                                    max_tokens_adjusted = true;
                                    req.input.max_tokens = Some(new_max);
                                    continue;
                                }
                                DriveStep::StripThinkingSignature => {
                                    if !req.execution.resume_incomplete_thinking()
                                        && self.handle_thinking_signature_strip(&mut req).await
                                    {
                                        continue;
                                    }
                                    telemetry::emit_failed(
                                        &self.analytics,
                                        &req.input.model,
                                        &request_id,
                                        Self::error_kind(&decode_err),
                                        Self::status_of(&decode_err),
                                    )
                                    .await;
                                    return Err(decode_err);
                                }
                                DriveStep::Fallback { fallback_model } => {
                                    if req.execution.model_attempt.is_some() {
                                        return Err(decode_err);
                                    }
                                    // Switch to the fallback model; advance the
                                    // chain index so the next iteration's ctl
                                    // points at chain[chain_idx] (or is
                                    // exhausted → allow_fallback=false).
                                    strip_signature_blocks_for_fallback(&mut req.input.messages);
                                    req.input.model = fallback_model;
                                    chain_idx += 1;
                                    // Reset the consecutive-overload counter so
                                    // the new primary model's 529 budget is fresh.
                                    state.consecutive_overloaded = 0;
                                    retry_scope.reset_model_overloads();
                                    // Rebuild retry_control with the next chain
                                    // entry (None when exhausted).
                                    let next_fallback = chain.get(chain_idx).cloned();
                                    let allow_fallback = next_fallback.is_some();
                                    retry_control = resolve_retry_control_with_settings(
                                        &req.input.model,
                                        next_fallback,
                                        sub.is_subscriber,
                                        &ResolveRetryEnv::from_process_env(),
                                        self.settings_max_retries,
                                    );
                                    if allow_fallback {
                                        retry_control.allow_fallback = true;
                                    }
                                    retry_control =
                                        retry_scope.configure(&retry_control, &mut state);
                                    continue;
                                }
                                DriveStep::Terminal => {
                                    // B6-T1: the turn DIES here — promote the
                                    // 429 snapshot staged this attempt into the
                                    // live caches (the TS terminal catch handler
                                    // `extractQuotaStatusFromError`,
                                    // claudeAiLimits.ts:487). Gated on the
                                    // RateLimited discriminant so a non-429
                                    // terminal never promotes a stale slot.
                                    if matches!(
                                        decode_err.classification_source(),
                                        LlmError::RateLimited { .. }
                                    ) {
                                        self.promote_pending_429(prepared.prompt_cache.as_ref());
                                    }
                                    telemetry::emit_failed(
                                        &self.analytics,
                                        &req.input.model,
                                        &request_id,
                                        Self::error_kind(&decode_err),
                                        Self::status_of(&decode_err),
                                    )
                                    .await;
                                    return Err(decode_err);
                                }
                                DriveStep::RepeatedOverloaded => {
                                    // External non-sandbox threshold: surface the
                                    // repeated bit so the conversion layer produces
                                    // `OrchestratorError::RepeatedOverloaded` with the
                                    // byte-locked "Repeated 529 Overloaded errors" copy
                                    // (errors.ts:166).
                                    let repeated_err = LlmError::Overloaded { repeated: true };
                                    telemetry::emit_failed(
                                        &self.analytics,
                                        &req.input.model,
                                        &request_id,
                                        Self::error_kind(&repeated_err),
                                        Self::status_of(&repeated_err),
                                    )
                                    .await;
                                    return Err(repeated_err);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // ── Inherent provider-neutral entry points ───────────────────────────────

    /// Build a main request without clearing the session's structured-output
    /// or thinking policy, then execute every requested control together.
    pub async fn messages_create(
        &self,
        request: MessagesCreateRequest,
    ) -> Result<HistoryResponse, LlmError> {
        let (req, retry) = self.build_main_message_request(request, false)?;
        self.execute_non_stream_request(req, NonStreamingRequestClass::Main, retry)
            .await
    }

    /// Execute a canonical request through the physical retry, watchdog and
    /// registered-attempt driver without changing its body policy.
    pub async fn execute_non_stream_request(
        &self,
        mut request: LlmRequest,
        class: NonStreamingRequestClass,
        retry: NonStreamingRetryOptions,
    ) -> Result<HistoryResponse, LlmError> {
        request.stream = false;
        let model = &request.input.model;
        let display_model = self
            .alias_to_display
            .get(model)
            .map_or(model.as_str(), String::as_str);
        let chain = match retry.fallback {
            FallbackPolicy::Disabled => Vec::new(),
            FallbackPolicy::Models(models) => models,
            FallbackPolicy::Configured => self
                .fallback_overrides
                .get(display_model)
                .cloned()
                .unwrap_or_else(|| self.fallback_models.clone()),
        };
        let mut control = resolve_retry_control_with_settings(
            model,
            chain.first().cloned(),
            self.effective_subscriber().is_subscriber,
            &ResolveRetryEnv::from_process_env(),
            self.settings_max_retries,
        );
        if !chain.is_empty() {
            control.allow_fallback = true;
        }
        let dispatch = match class {
            NonStreamingRequestClass::Main => DispatchHeaderState::default(),
            NonStreamingRequestClass::Auxiliary => {
                request.execution.isolated_query = true;
                DispatchHeaderState::AUXILIARY
            }
        };
        self.drive_non_stream_seeded_with_chain(
            request,
            control,
            retry.initial_consecutive_overloaded.unwrap_or(0),
            &chain,
            dispatch,
            NonStreamDrivePolicy::Standard,
        )
        .await
    }

    /// Build the canonical non-strict side-query request used by both
    /// estimation and the live Session dispatch path.
    #[allow(clippy::too_many_arguments)]
    pub fn build_side_query_request_with_thinking(
        &self,
        model: &str,
        profile: Option<&str>,
        system: Option<&lingxi_core::types::utf16_json::Utf16JsonProjection>,
        system_input: Option<
            &lingxi_llm_client::providers::anthropic::system_prompt::SystemPromptInput,
        >,
        skip_global_cache_for_system_prompt: bool,
        messages: Vec<ConversationMessage>,
        tools: Vec<crate::ToolDeclaration>,
        max_tokens: Option<u32>,
        tool_choice: Option<crate::ToolChoice>,
        stop_sequences: Vec<String>,
        thinking: Option<crate::model::thinking::ThinkingConfig>,
        effort: Option<serde_json::Value>,
        temperature: Option<f32>,
        query_source: Option<&str>,
        typed_attachment_ids: std::collections::HashSet<lingxi_core::types::MessageId>,
        task_deliveries: std::collections::HashMap<
            lingxi_core::types::MessageId,
            lingxi_core::host::task_delivery::TaskDeliveryRequest,
        >,
    ) -> Result<LlmRequest, LlmError> {
        let system = side_query_system_prompt(system, system_input)?;
        let side_query_attribution = self
            .native_system_prefix
            .as_ref()
            .map(|_| native_prompt_attribution(&messages, self.ua.workload.clone()));
        let mut req = crate::thinking_scope::isolated(|| {
            self.build_request_with_typed_attachment_ids(
                model,
                profile,
                system.as_ref(),
                messages,
                tools,
                false,
                max_tokens,
                skip_global_cache_for_system_prompt,
                prompt_cache_query_source(query_source),
                &typed_attachment_ids,
                &task_deliveries,
            )
        })?;
        if req
            .execution
            .input_protocol
            .as_ref()
            .is_some_and(Self::is_anthropic_family_protocol)
        {
            if let (Some(prefix), Some(attribution), Some(prompt_cache)) = (
                self.native_system_prefix.as_ref(),
                side_query_attribution,
                req.execution.prompt_cache.as_mut(),
            ) {
                // Native bze carries Fmo attribution on Anthropic-family side
                // queries even when the route is hosted. Main-request route
                // admission remains unchanged, and identity stays opt-in in
                // the side-query execution context.
                if prompt_cache.native_system_prefix.is_none() {
                    prompt_cache.native_system_prefix = Some((prefix.clone(), attribution));
                }
            }
        }
        // A main turn's Mod effort is task-local. Side queries assembled in
        // that same task keep their own explicit/default effort instead.
        if MOD_REQUEST_EFFORT.try_with(|_| ()).is_ok() {
            if let Some(thinking) = req.input.thinking.as_mut() {
                thinking.effort = None;
            }
        }
        req.set_tool_choice(tool_choice);
        req.input.stop_sequences = stop_sequences;
        req.execution.capture_retry_count = true;
        req.execution.anthropic_request_kind = lingxi_llm_client::providers::anthropic::request_policy::AnthropicRequestKind::SideQuery;
        req.execution.query_source = query_source.map(str::to_string);
        self.apply_side_query_thinking(&mut req, model, thinking, temperature);
        if query_source == Some("agent_classifier") {
            // Native yF only sends an explicitly supplied temperature and
            // preserves thinking:false as a disabled protocol block.
            req.input.temperature = temperature;
            if req.execution.side_thinking_disabled {
                req.input.thinking = Some(lingxi_llm_client::protocol::ThinkingConfig {
                    mode: Some(lingxi_llm_client::protocol::ThinkingMode::Disabled),
                    ..Default::default()
                });
            }
        }
        req.set_effort(effort)?;
        crate::anthropic_extra_body::capture(&mut req)?;
        Ok(req)
    }

    /// Build the canonical strict JSON-schema request used by both estimation
    /// and the live Session dispatch path.
    #[allow(clippy::too_many_arguments)]
    pub fn build_json_schema_request_with_thinking(
        &self,
        model: &str,
        profile: Option<&str>,
        system: Option<&lingxi_core::types::utf16_json::Utf16JsonProjection>,
        system_input: Option<
            &lingxi_llm_client::providers::anthropic::system_prompt::SystemPromptInput,
        >,
        messages: Vec<ConversationMessage>,
        schema: serde_json::Value,
        max_tokens: Option<u32>,
        effort: Option<serde_json::Value>,
        thinking: Option<crate::model::thinking::ThinkingConfig>,
        temperature: Option<f32>,
        query_source: Option<&str>,
    ) -> Result<LlmRequest, LlmError> {
        let system = side_query_system_prompt(system, system_input)?;
        let mut req = self.build_request(
            model,
            profile,
            system.as_ref(),
            messages,
            Vec::new(),
            true,
            max_tokens,
            false,
            prompt_cache_query_source(query_source),
        )?;
        req.input.tool_choice = lingxi_llm_client::protocol::ToolChoice::Auto;
        req.execution.anthropic_request_kind = lingxi_llm_client::providers::anthropic::request_policy::AnthropicRequestKind::SideQuery;
        req.input.output_format = lingxi_llm_client::protocol::OutputFormat::JsonSchema {
            name: "response".into(),
            schema: lingxi_llm_client::protocol::JsonPayload::from_generated_value(&schema)
                .map_err(|error| LlmError::InvalidRequest {
                    message: format!("JSON schema could not be encoded as source: {error}"),
                })?,
            strict: true,
        };
        self.apply_side_query_thinking(&mut req, model, thinking, temperature);
        req.set_effort(effort)?;
        if query_source.is_some() {
            req.execution.query_source = query_source.map(str::to_string);
        }
        crate::anthropic_extra_body::capture(&mut req)?;
        Ok(req)
    }

    /// Run a session-bound side query through the same request builder,
    /// provider routing, credentials, cache layout, headers, and retry driver
    /// as the parent conversation.
    ///
    /// This is the compaction/recap path. It deliberately replaces the main
    /// request's forced tool choice (for example `--json-schema`) with the side
    /// query's own choice: Claude Code's compaction call exposes no tools and
    /// must not inherit a main-turn `StructuredOutput` requirement. All other
    /// session-scoped wire behavior, including thinking configuration and
    /// request metadata, remains shared.
    ///
    /// `max_tokens` is `None` for the model-aware ordinary request budget — the
    /// same signal the main turn passes. The selected route's output ceiling
    /// is bounded by the available context before dispatch. It was
    /// previously a bare `u32`, which forced every caller to invent a ceiling;
    /// on a reasoning model that invented number silently capped the THINKING
    /// pass as well as the answer. Pass `Some(n)` only where a caller has a real
    /// reason to request a different budget.
    #[allow(clippy::too_many_arguments)]
    pub async fn messages_create_side_query(
        &self,
        model: &str,
        profile: Option<&str>,
        system: Option<&str>,
        messages: Vec<ConversationMessage>,
        tools: Vec<crate::ToolDeclaration>,
        max_tokens: Option<u32>,
        tool_choice: Option<crate::ToolChoice>,
        stop_sequences: Vec<String>,
        temperature: Option<f32>,
        query_source: Option<&str>,
    ) -> Result<HistoryResponse, LlmError> {
        let system = custom_system_prompt(system);
        let mut req = crate::thinking_scope::isolated(|| {
            self.build_request(
                model,
                profile,
                system.as_ref(),
                messages,
                tools,
                false,
                max_tokens,
                false,
                prompt_cache_query_source(query_source),
            )
        })?;

        // `build_request` applies main-turn-only overrides. A forked summary
        // owns these fields independently, so restore its explicit values.
        req.set_tool_choice(tool_choice);
        req.execution.anthropic_request_kind = lingxi_llm_client::providers::anthropic::request_policy::AnthropicRequestKind::SideQuery;
        req.input.stop_sequences = stop_sequences;
        req.input.temperature = temperature;
        req.execution.query_source = query_source.map(str::to_string);

        let ctl = resolve_retry_control_with_settings(
            model,
            None,
            self.effective_subscriber().is_subscriber,
            &ResolveRetryEnv::from_process_env(),
            self.settings_max_retries,
        );
        self.drive_non_stream(req, ctl, DispatchHeaderState::AUXILIARY)
            .await
    }

    /// Non-streaming side query with explicit thinking semantics.
    ///
    /// `thinking = None` means emit no reasoning field at all; `Some(cfg)`
    /// resolves through the same model-specific thinking policy as the main
    /// request path.
    #[allow(clippy::too_many_arguments)]
    pub async fn messages_create_side_query_with_thinking(
        &self,
        model: &str,
        profile: Option<&str>,
        system: Option<&lingxi_core::types::utf16_json::Utf16JsonProjection>,
        system_input: Option<
            &lingxi_llm_client::providers::anthropic::system_prompt::SystemPromptInput,
        >,
        skip_global_cache_for_system_prompt: bool,
        messages: Vec<ConversationMessage>,
        tools: Vec<crate::ToolDeclaration>,
        max_tokens: Option<u32>,
        tool_choice: Option<crate::ToolChoice>,
        stop_sequences: Vec<String>,
        thinking: Option<crate::model::thinking::ThinkingConfig>,
        effort: Option<serde_json::Value>,
        temperature: Option<f32>,
        query_source: Option<&str>,
    ) -> Result<HistoryResponse, LlmError> {
        let req = self.build_side_query_request_with_thinking(
            model,
            profile,
            system,
            system_input,
            skip_global_cache_for_system_prompt,
            messages,
            tools,
            max_tokens,
            tool_choice,
            stop_sequences,
            thinking,
            effort,
            temperature,
            query_source,
            std::collections::HashSet::new(),
            std::collections::HashMap::new(),
        )?;

        let ctl = resolve_retry_control_with_settings(
            model,
            None,
            self.effective_subscriber().is_subscriber,
            &ResolveRetryEnv::from_process_env(),
            self.settings_max_retries,
        );
        self.drive_non_stream(req, ctl, DispatchHeaderState::AUXILIARY)
            .await
    }

    /// Open a session-bound streaming side query for bounded embedded clients.
    /// This mirrors [`Self::messages_create_side_query`] while preserving the
    /// caller's output and temperature limits on the streaming request.
    #[allow(clippy::too_many_arguments)]
    pub async fn messages_create_side_query_stream(
        &self,
        model: &str,
        profile: Option<&str>,
        system: Option<&str>,
        messages: Vec<ConversationMessage>,
        tools: Vec<crate::ToolDeclaration>,
        max_tokens: Option<u32>,
        tool_choice: Option<crate::ToolChoice>,
        stop_sequences: Vec<String>,
        temperature: Option<f32>,
        query_source: Option<&str>,
    ) -> Result<BoxStream<'static, Result<HistoryEvent, LlmError>>, LlmError> {
        let system = custom_system_prompt(system);
        let mut req = crate::thinking_scope::isolated(|| {
            self.build_request(
                model,
                profile,
                system.as_ref(),
                messages,
                tools,
                true,
                max_tokens,
                false,
                prompt_cache_query_source(query_source),
            )
        })?;
        req.set_tool_choice(tool_choice);
        req.execution.anthropic_request_kind = lingxi_llm_client::providers::anthropic::request_policy::AnthropicRequestKind::SideQuery;
        req.input.stop_sequences = stop_sequences;
        req.input.temperature = temperature;
        req.execution.query_source = query_source.map(str::to_string);
        self.drive_stream(req).await
    }

    /// Streaming side query with explicit thinking semantics.
    #[allow(clippy::too_many_arguments)]
    pub async fn messages_create_side_query_stream_with_thinking(
        &self,
        model: &str,
        profile: Option<&str>,
        system: Option<&str>,
        messages: Vec<ConversationMessage>,
        tools: Vec<crate::ToolDeclaration>,
        max_tokens: Option<u32>,
        tool_choice: Option<crate::ToolChoice>,
        stop_sequences: Vec<String>,
        thinking: Option<crate::model::thinking::ThinkingConfig>,
        temperature: Option<f32>,
        query_source: Option<&str>,
    ) -> Result<BoxStream<'static, Result<HistoryEvent, LlmError>>, LlmError> {
        let system = custom_system_prompt(system);
        let mut req = crate::thinking_scope::isolated(|| {
            self.build_request(
                model,
                profile,
                system.as_ref(),
                messages,
                tools,
                true,
                max_tokens,
                false,
                prompt_cache_query_source(query_source),
            )
        })?;
        req.set_tool_choice(tool_choice);
        req.execution.anthropic_request_kind = lingxi_llm_client::providers::anthropic::request_policy::AnthropicRequestKind::SideQuery;
        req.input.stop_sequences = stop_sequences;
        req.execution.query_source = query_source.map(str::to_string);
        self.apply_side_query_thinking(&mut req, model, thinking, temperature);
        self.drive_stream(req).await
    }

    /// Count the input tokens a non-streaming `messages.create` for
    /// `(model, profile, system, messages, tools)` would consume on its resolved
    /// route. The drive logic of the orchestrator's
    /// `OrchestratorApiClient::count_tokens`: build the same non-streaming request
    /// shape `messages_create` sends, then delegate to the count_tokens facade —
    /// the real `/v1/messages/count_tokens` endpoint (with the `count_tokens`
    /// beta) on Anthropic routes, byte-length/4 approximation elsewhere.
    pub async fn count_tokens(
        &self,
        model: &str,
        profile: Option<&str>,
        system: Option<&str>,
        messages: Vec<ConversationMessage>,
        tools: Vec<crate::ToolDeclaration>,
    ) -> Result<u64, LlmError> {
        let system = custom_system_prompt(system);
        let req = self.build_request(
            model,
            profile,
            system.as_ref(),
            messages,
            tools,
            false,
            None,
            false,
            PromptCacheQuerySource::Unspecified,
        )?;
        self.count_request_with_accounts(req, false)
            .await
            .map(|count| count.expect("approximate token count always returns a value"))
    }

    /// Return an exact provider token count when the resolved route supports
    /// it. Unlike [`Self::count_tokens`], this never substitutes the generic
    /// text-only approximation, which is unsuitable for ToolSearch's schema
    /// threshold calculation.
    pub async fn count_tokens_exact(
        &self,
        model: &str,
        profile: Option<&str>,
        system: Option<&str>,
        messages: Vec<ConversationMessage>,
        tools: Vec<crate::ToolDeclaration>,
    ) -> Result<Option<u64>, LlmError> {
        let system = custom_system_prompt(system);
        let req = self.build_request(
            model,
            profile,
            system.as_ref(),
            messages,
            tools,
            false,
            None,
            false,
            PromptCacheQuerySource::Unspecified,
        )?;
        self.count_request_with_accounts(req, true).await
    }

    async fn count_request_with_accounts(
        &self,
        mut request: LlmRequest,
        exact: bool,
    ) -> Result<Option<u64>, LlmError> {
        crate::anthropic_extra_body::capture(&mut request)?;
        let runtime = self.client.account_call_snapshot().await?;
        let owner = Arc::as_ptr(&self.client) as usize;
        ACCOUNT_CALL_CLIENT
            .scope((owner, runtime), async move {
                let runtime = self.client();
                let model = request.input.model.clone();
                let profile = request.profile.clone();
                let mut coordinator = None;
                // Other protocols use a pure approximation/unsupported result and
                // need no credential or account health mutation.
                if runtime.protocol_for_model(&model, profile.as_deref())?
                    == crate::ProtocolFamily::AnthropicMessages
                {
                    let route = runtime
                        .resolve_media_route(&model, profile.as_deref())?
                        .main;
                    coordinator = runtime.account_coordinator(&model, profile.as_deref())?;
                    if let Some(coordinator) = coordinator.as_mut() {
                        coordinator.retain_supported(|candidate| {
                            (!route.profile_name.starts_with("account.")
                                || candidate.profile_name == route.profile_name)
                                && runtime.account_supports_request(&request, candidate)
                                && runtime
                                    .protocol_for_model(&model, Some(&candidate.profile_name))
                                    .is_ok_and(|protocol| {
                                        protocol == crate::ProtocolFamily::AnthropicMessages
                                    })
                        });
                        coordinator.map_candidate_models(|_| {
                            format!("tokens/count/{}", route.request_model)
                        });
                        let selected = coordinator.select().await?;
                        request.input.model = runtime
                            .resolve_media_route(&model, Some(&selected.profile_name))?
                            .main
                            .request_model;
                        request.profile = Some(selected.profile_name);
                        request.execution.selected_account = coordinator.active_scope();
                        request.execution.account_scope = request
                            .execution
                            .selected_account
                            .as_ref()
                            .map(|scope| serde_json::to_string(scope).expect("account scope"));
                        request.execution.request_credentials = Some(Default::default());
                    }
                }
                let result = if exact {
                    crate::model::count_tokens::try_count_tokens_exact(
                        runtime.as_ref(),
                        self.transport.clone(),
                        &request,
                    )
                    .await
                } else {
                    crate::model::count_tokens::count_tokens(
                        runtime.as_ref(),
                        self.transport.clone(),
                        &request,
                    )
                    .await
                    .map(Some)
                };
                if let Some(coordinator) = coordinator.as_mut() {
                    match &result {
                        Ok(_) => coordinator.succeeded().await,
                        Err(error) => {
                            self.record_pool_failure(&request, coordinator, error, None)
                                .await?;
                        }
                    }
                }
                result
            })
            .await
    }

    /// Count exactly one Read source string on its selected route. This
    /// auxiliary request intentionally starts from model input rather than
    /// normal conversation preparation, which may inject effort/cache rows.
    pub async fn count_read_text_tokens_exact(
        &self,
        model: &str,
        profile: Option<&str>,
        source: &lingxi_core::types::utf16_json::Utf16JsonProjection,
    ) -> Result<Option<u64>, LlmError> {
        let units = source
            .string_units("")
            .ok_or_else(|| LlmError::InvalidRequest {
                message: "Read token counting requires source text".into(),
            })?;
        if units.is_empty() {
            return Ok(Some(0));
        }
        let mut request = LlmRequest::new(model).with_user_text(String::from_utf16_lossy(&units));
        request.profile = profile.map(str::to_owned);
        request.execution.read_token_count = true;
        request.execution.anthropic_request_kind =
            lingxi_llm_client::providers::anthropic::request_policy::AnthropicRequestKind::SideQuery;
        request
            .execution
            .message_json_string_overrides
            .insert("/messages/0/content/0/text".into(), units);
        // Generation selects a named account before credential admission. The
        // visible provider binding cannot authenticate directly in that host.
        // Freeze the same live account catalog for this auxiliary operation.
        let runtime = self.client.account_call_snapshot().await?;
        let owner = Arc::as_ptr(&self.client) as usize;
        ACCOUNT_CALL_CLIENT
            .scope((owner, runtime), async move {
                let runtime = self.client();
                if runtime.protocol_for_model(model, profile)?
                    != crate::ProtocolFamily::AnthropicMessages
                {
                    return Ok(None);
                }
                let route = runtime.resolve_media_route(model, profile)?.main;
                let mut coordinator = if let Some(mut auxiliary) =
                    runtime.account_coordinator(model, profile)?
                {
                    auxiliary.retain_supported(|candidate| {
                        (!route.profile_name.starts_with("account.")
                            || candidate.profile_name == route.profile_name)
                            && runtime.account_supports_request(&request, candidate)
                            && runtime
                                .protocol_for_model(
                                    &candidate.request_model,
                                    Some(&candidate.profile_name),
                                )
                                .is_ok_and(|protocol| {
                                    protocol == crate::ProtocolFamily::AnthropicMessages
                                })
                    });
                    // Keep the model-authorized candidates, including
                    // model billing overrides. Only health's operation key
                    // differs from the generation call's model identity.
                    auxiliary
                        .map_candidate_models(|_| format!("tokens/count/{}", route.request_model));
                    let selected = auxiliary.select().await?;
                    request.profile = Some(selected.profile_name);
                    request.input.model = route.request_model;
                    request.execution.selected_account = auxiliary.active_scope();
                    request.execution.account_scope = request
                        .execution
                        .selected_account
                        .as_ref()
                        .map(|scope| serde_json::to_string(scope).expect("account scope"));
                    request.execution.request_credentials = Some(Default::default());
                    Some(auxiliary)
                } else {
                    None
                };
                let result = crate::model::count_tokens::try_count_tokens_exact(
                    runtime.as_ref(),
                    self.transport.clone(),
                    &request,
                )
                .await;
                if let Some(coordinator) = coordinator.as_mut() {
                    match &result {
                        Ok(_) => coordinator.succeeded().await,
                        Err(error) => {
                            self.record_pool_failure(&request, coordinator, error, None)
                                .await?;
                        }
                    }
                }
                result
            })
            .await
    }

    fn client(&self) -> Arc<ModelRuntime> {
        let owner = Arc::as_ptr(&self.client) as usize;
        ACCOUNT_CALL_CLIENT
            .try_with(|(selected_owner, client)| (*selected_owner == owner).then(|| client.clone()))
            .ok()
            .flatten()
            .unwrap_or_else(|| crate::catalog_task::client(&self.client))
    }

    /// Enumerate available `provider/model` ids + `@aliases` for `/model`'s list
    /// mode — the available-model ids captured from the client registry at
    /// construction. Backs the orchestrator's
    /// `OrchestratorApiClient::available_models`.
    #[must_use]
    pub fn available_models(&self) -> Vec<String> {
        self.client()
            .available_models()
            .into_iter()
            .map(|m| m.display_model)
            .collect()
    }

    /// Enumerate full provider-specific model metadata for picker surfaces.
    #[must_use]
    pub fn model_listings(&self) -> Vec<crate::ModelListing> {
        self.client().available_models()
    }

    /// Validate an accounting route against this call's authoritative account
    /// candidates. A request payload cannot manufacture another provider route.
    pub fn authorized_account_route(
        &self,
        original: &crate::ResolvedRoute,
        selected: &crate::accounts::AccountResourceScope,
        actual: &crate::ResolvedRoute,
    ) -> Option<lingxi_core::host::provider_accounts::AccountMetadata> {
        let runtime = self.client();
        let coordinator = runtime
            .account_coordinator(&original.request_model, Some(&original.profile_name))
            .ok()??;
        let account = coordinator.permits(selected, &actual.profile_name, &actual.request_model)?;
        let mut resolved = runtime
            .resolve_media_route(&actual.request_model, Some(&actual.profile_name))
            .ok()?
            .main;
        let mut actual = actual.clone();
        resolved.connection_chain.clear();
        actual.connection_chain.clear();
        (resolved == actual).then_some(account)
    }
    /// Validate an audio session's owner independently of chat-model routing.
    /// The refresh happens before the check; no base credential is loaded.
    pub async fn audio_account_binding_is_current(
        &self,
        original_profile: &str,
        actual_profile: &str,
        scope: &str,
    ) -> bool {
        let Ok(runtime) = self.client.account_call_snapshot().await else {
            return false;
        };
        match runtime.service_account_coordinator(original_profile, "audio/binding") {
            Ok(Some(coordinator)) => {
                let Ok(scope) =
                    serde_json::from_str::<crate::accounts::AccountResourceScope>(scope)
                else {
                    return false;
                };
                coordinator
                    .permits(&scope, actual_profile, "audio/binding")
                    .is_some()
            }
            Ok(None) => {
                actual_profile == original_profile && scope.starts_with("explicit-service.")
            }
            Err(_) => false,
        }
    }

    /// Capture the configured pricing policy for one exact provider profile.
    /// Unlike diagnostic model metadata, this preserves explicit override
    /// declarations. It exposes no credentials and does not resolve a price.
    #[must_use]
    pub fn profile_pricing_config(&self, profile: &str) -> Option<crate::PricingConfig> {
        self.client().profile_pricing_config(profile)
    }

    /// Conservative rate ceilings for a model with contextual or scheduled prices.
    /// These authorize a budget; only a frozen execution quote may settle it.
    pub fn attempt_price_bounds(
        &self,
        route: &crate::ResolvedRoute,
    ) -> Result<Option<crate::AttemptPriceBounds>, LlmError> {
        self.client().attempt_price_bounds(route)
    }

    // ── OpenAI Responses WebSocket preconnect ────────────────────────────────

    /// Best-effort startup preconnect for OpenAI Responses WebSocket profiles.
    ///
    /// This opens the WebSocket handshake only; no prompt payload is sent.
    /// Callers intentionally ignore failures so normal HTTP/SSE or later WS
    /// connect paths remain authoritative.
    pub async fn preconnect_responses_websocket(
        &self,
        model: &str,
        profile: Option<&str>,
    ) -> Result<(), LlmError> {
        let mut request = LlmRequest::new(model);
        request.profile = profile.map(str::to_string);
        request.stream = true;
        let mut lease = ConversationLease::checkout(&self.responses_ws_session);
        let session = lease.session();
        self.client()
            .preconnect_websocket(
                &request,
                self.transport.clone(),
                session.responses_transport_mut(),
            )
            .await
    }

    /// Spawn [`Self::preconnect_responses_websocket`] on the current runtime and
    /// discard errors. Intended for engine startup where latency reduction must
    /// never block session initialization.
    pub fn spawn_responses_websocket_preconnect(
        self: &Arc<Self>,
        model: String,
        profile: Option<String>,
    ) {
        let adapter = Arc::clone(self);
        tokio::spawn(async move {
            let _ = adapter
                .preconnect_responses_websocket(&model, profile.as_deref())
                .await;
        });
    }

    /// Check startup prewarm eligibility before assembling the prompt and tools.
    pub fn supports_responses_websocket_prewarm(&self, model: &str, profile: Option<&str>) -> bool {
        self.client()
            .supports_responses_websocket(model, profile)
            .unwrap_or(false)
    }

    /// Best-effort startup **prewarm** for OpenAI Responses WebSocket providers:
    /// send the provided (empty-history) request with `generate=false` over the
    /// session so the handshake + first round-trip are warm. Backs the
    /// `OrchestratorApiClient::prewarm_responses_websocket` trait override.
    pub async fn prewarm_responses_websocket(
        &self,
        model: &str,
        profile: Option<&str>,
        system: Option<&crate::SystemPromptInput>,
        messages: Vec<ConversationMessage>,
        tools: Vec<crate::ToolDeclaration>,
        skip_global_cache_for_system_prompt: bool,
    ) -> Result<(), LlmError> {
        // An optional latency optimization must not send an unmetered side
        // request for an invocation with a hard generation ceiling.
        if self.scope_output_quota.is_some() {
            return Ok(());
        }
        // Account selection belongs to the next real business request. A
        // speculative prewarm must neither consume its recovery probe lease
        // nor establish a socket authenticated to an unselected base profile.
        if self.client().account_coordinator(model, profile)?.is_some() {
            return Ok(());
        }
        let mut req = self.build_request(
            model,
            profile,
            system,
            messages,
            tools,
            true,
            None,
            skip_global_cache_for_system_prompt,
            PromptCacheQuerySource::Unspecified,
        )?;
        self.refresh_effort_settings(&mut req)?;
        req.execution.resolve_native_effort = true;
        let request_client = self.client();
        let mut prepared = request_client
            .prepare_on(&req, self.transport.clone())
            .await?;
        // Responses-WebSocket prewarm only — never a first-party Anthropic
        // route, so the dispatch gate is inert here.
        self.inject_stream_headers(&mut prepared, DispatchHeaderState::default())?;
        let mut lease = ConversationLease::checkout(&self.responses_ws_session);
        let session = lease.session();
        request_client
            .prewarm_prepared_websocket(
                prepared,
                self.transport.clone(),
                session.responses_transport_mut(),
            )
            .await
    }

    /// Close any reusable Responses WebSocket session held by this service. Backs
    /// the `OrchestratorApiClient::close_responses_websocket_session` trait
    /// override.
    pub async fn close_responses_websocket_session(&self) -> Result<(), LlmError> {
        let mut session = self.retire_conversation_context();
        session.close().await.map_err(crate::upstream::error)
    }

    fn retire_conversation_context(&self) -> lingxi_llm_client::ConversationSession {
        *self
            .history_projection_cache
            .lock()
            .expect("history projection cache") = Default::default();
        let mut slot = self
            .responses_ws_session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        slot.generation = slot.generation.wrapping_add(1);
        slot.session.replace(Default::default()).unwrap_or_default()
    }

    /// Invalidate derived history and remote continuation at a committed history
    /// rewrite. In-flight leases cannot repopulate the new generation.
    pub fn reset_conversation_context(&self) {
        drop(self.retire_conversation_context());
    }

    // ── Stream drive (Step 2) ─────────────────────────────────────────────────

    /// Drive a streaming call; connect-phase failures retry through the driver.
    ///
    /// Uses `ModelRuntime::execute_stream` which already handles the
    /// connect-phase error-drain path internally.  For the retry loop we re-prepare
    /// on each attempt so a fresh `PreparedLlmCall` (with correct auth headers) is
    /// sent even after a previous attempt fails.
    ///
    /// **Streaming rate-limit headers (3c-T1 closed):** `Transport::open_stream`
    /// now returns real `StreamingResponse{status, headers}` via the additive
    /// `stream_sse_with_meta` path added in plan 3c.  The connect-phase ≥400
    /// branch below reads `streaming.headers` and calls `resolve_retry_after`
    /// just as the non-stream path does, so 429+`retry-after` delays are
    /// honoured on the streaming path.
    // The streaming driver owns the same large provider lifecycle as the
    // non-stream driver; bound its callers' futures at the same layer.
    fn drive_stream(
        &self,
        req: LlmRequest,
    ) -> crate::BoxFuture<'_, Result<BoxStream<'static, Result<HistoryEvent, LlmError>>, LlmError>>
    {
        Box::pin(async move {
            let mut req = req;
            crate::anthropic_extra_body::capture(&mut req)?;
            let client = self.client.account_call_snapshot().await?;
            let owner = Arc::as_ptr(&self.client) as usize;
            ACCOUNT_CALL_CLIENT
                .scope((owner, client), async move {
                    let pooled = self.client().has_account_pool();
                    let scope = ModelCallRetryScope::current_or_new();
                    if pooled {
                        if let Some(error) = scope.account_replay_error() {
                            return Err(error);
                        }
                    }
                    let deadline =
                        if pooled {
                            Some(scope.account_deadline(
                                crate::model::request_timeout::non_stream_timeout()?,
                            ))
                        } else {
                            None
                        };
                    let drive = crate::model::request_trace::stream(boxed_model_future(|| {
                        self.drive_stream_inner(req)
                    }));
                    if let Some(deadline) = deadline {
                        let stream = tokio::time::timeout_at(deadline, scope.run(drive))
                            .await
                            .map_err(|_| LlmError::TransportTimeout {
                            message: "logical account call deadline exceeded".into(),
                        })??;
                        // The deadline includes response reading. Once an item has
                        // been delivered, this wrapper only ends the stream; it never
                        // re-enters account selection or replays prior output.
                        let bounded: BoxStream<'static, Result<HistoryEvent, LlmError>> =
                            Box::pin(futures::stream::unfold(
                                (stream, false, scope),
                                move |(mut stream, done, retry_scope)| async move {
                                    if done {
                                        return None;
                                    }
                                    match tokio::time::timeout_at(
                                        deadline,
                                        futures::StreamExt::next(&mut stream),
                                    )
                                    .await
                                    {
                                        Ok(Some(item)) => {
                                            Some((item, (stream, false, retry_scope)))
                                        }
                                        Ok(None) => None,
                                        Err(_) => {
                                            let error = LlmError::TransportTimeout {
                                                message: "logical account call deadline exceeded"
                                                    .into(),
                                            };
                                            retry_scope.record_account_stream_error(&error);
                                            Some((Err(error), (stream, true, retry_scope)))
                                        }
                                    }
                                },
                            ));
                        Ok(bounded)
                    } else {
                        scope.run(drive).await
                    }
                })
                .await
        })
    }

    #[allow(clippy::too_many_lines)]
    async fn drive_stream_inner(
        &self,
        mut req: LlmRequest,
    ) -> Result<BoxStream<'static, Result<HistoryEvent, LlmError>>, LlmError> {
        let retain_native_stream_frames = crate::native_stream_capture::requested();
        if req.execution.thinking_recovery_scope.is_none() {
            req.execution.thinking_recovery_scope = Some(self.thinking_recovery_scope());
        }
        // All stream retries belong to this query and use its captured Native
        // sticky-beta identity; later resets affect only fresh queries.
        let native_tbc_attempt = req
            .execution
            .thinking_recovery_scope
            .as_ref()
            .map(|scope| scope.native_thinking_binding_controls_attempt());
        self.capture_request_session_id(&mut req).await;
        if req.execution.request_credentials.is_none()
            && self.native_api_system_route(&req.input.model, req.profile.as_deref())
        {
            req.execution.request_credentials = Some(crate::RequestCredentials::default());
        }
        let mut safety = crate::safety_observation::SafetyObservation::capture(&mut req);
        if req.execution.input_protocol.is_none() {
            req.execution.input_protocol =
                Some(self.protocol_for_model(&req.input.model, req.profile.as_deref())?);
        }
        let request_id = new_telemetry_id();
        let allow_replay = allows_automatic_replay(&req);
        telemetry::emit_started(&self.analytics, &req.input.model, &request_id, true).await;
        if let Some(query_source) = req.execution.query_source.as_deref() {
            telemetry::emit_query_source(&self.analytics, &req.input.model, query_source).await;
        }

        // B6-T1: discard any 429 snapshot staged by a PRIOR drive (see the
        // non-stream drive fn) — per-error state, never carried across calls.
        self.clear_pending_429();

        // Batch-5 Task 3: live subscriber state, resolved ONCE per drive call
        // (see `drive_non_stream_seeded_with_chain` for the granularity note).
        let sub = self.effective_subscriber();
        let mut state = RetryState {
            is_subscriber: sub.is_subscriber,
            is_enterprise: sub.is_enterprise,
            // Subscription / free-tier rate limits fail fast (see non-stream drive).
            rate_limit_terminal: rate_limit_cannot_clear(req.profile.as_deref(), &req.input.model),
            ..RetryState::default()
        };
        // Stream path uses settings-based retry control (same precedence as non-stream).
        let ctl = resolve_retry_control_with_settings(
            &req.input.model,
            None, // fallback not used on stream connect-phase
            sub.is_subscriber,
            &ResolveRetryEnv::from_process_env(),
            self.settings_max_retries,
        );
        let retry_scope = ModelCallRetryScope::current_or_new();
        let mut account_coordinator = self.make_account_coordinator(&req, &retry_scope).await?;
        if account_coordinator.is_some() && req.execution.api_attempts_left.is_none() {
            req.execution.api_attempts_left = Some(retry_scope.account_api_budget());
        }

        let ctl = retry_scope.configure(&ctl, &mut state);
        let thinking_budget: u32 = reasoning_budget(req.input.thinking.as_ref());
        let context_1m_scope = req.execution.thinking_recovery_scope.clone();
        // Connection failover state — see the non-stream drive for why the chain
        // is captured once. The stream connect phase had NO fallback of any kind
        // before this, which is why `routing.fallback` never ran on desktop or
        // mobile (both drive turns through `StreamingTurnDriver`).
        let mut connection_chain: Vec<crate::ConnectionHop> = Vec::new();
        let mut connection_index = 0usize;
        let mut failover = crate::FailoverTriggers::NONE;
        let mut connections_captured = false;
        let mut max_tokens_adjusted = false;
        let mut any_dispatched = false;
        // Native `oSe` is per query, not per HTTP attempt.
        let mut server_fallback_beta_repair_attempted = false;
        let mut context_1m_ordinary_retry_attempted = false;
        let mut context_1m_repair_key: Option<crate::thinking_scope::Context1mRouteKey> = None;
        let caller_context_1m_suppressed = req.execution.context_1m_beta_suppressed;
        // Reset per-query state and classify the actual source independently
        // of stream/body policy: prompt hooks and scheduled streams are auxiliary.
        let mut dispatch =
            DispatchHeaderState::for_query_source(req.execution.query_source.as_deref());
        dispatch.context_hint_beta = req.execution.context_hint_beta;
        // The conversation's WebSocket belongs to its main turn. Every other
        // stream may run while that turn is still streaming, including a
        // subagent that carries no source label. The orchestrator's streaming
        // turn (`stream_with_system_prompt`) names its source only to the
        // prompt-cache policy, so read it there when the request has no label;
        // a subagent request records none in either place.
        let source = req.execution.query_source.as_deref().or_else(|| {
            req.execution
                .prompt_cache
                .as_ref()
                .and_then(|cache| cache.policy.query_source.as_deref())
        });
        let main_conversation = !req.execution.isolated_query
            && query_source_category(source) == Some(QuerySourceCategory::Main);
        tracing::debug!(target: "llm_runtime::continuation", main_conversation,
            query_source = source, isolated_query = req.execution.isolated_query, "conversation lease");
        let mut conversation_lease = Some(if main_conversation {
            ConversationLease::checkout(&self.responses_ws_session)
        } else {
            ConversationLease::auxiliary(&self.side_sessions)
        });
        let mut continuation_recovered = false;

        loop {
            if let Some(coordinator) = account_coordinator.as_mut() {
                if coordinator.active_scope().is_none() {
                    let selected = coordinator.select_with_scope(&retry_scope).await;
                    self.report_account_routing(coordinator.routing_event(
                        retry_scope.account_call_id(),
                        selected.as_ref().ok().map(|hop| hop.profile_name.clone()),
                    ))
                    .await;
                    let hop = selected?;
                    req.profile = Some(hop.profile_name);
                    req.input.model = hop.request_model;
                    req.execution.selected_account = coordinator.active_scope();
                    req.execution
                        .request_credentials
                        .get_or_insert_with(Default::default);
                    // SDK-owned continuation and socket state must remain tied
                    // to the selected account; ordinary token rotation is stable.
                    req.execution.account_scope = req
                        .execution
                        .selected_account
                        .as_ref()
                        .map(|scope| serde_json::to_string(scope).expect("account scope"));
                }
            }

            self.clamp_scope_output(&mut req, any_dispatched)?;
            self.apply_native_main_thinking_policy(&mut req)?;
            let context_1m_attempt_key = self.context_1m_route_key(&req);
            let mark_context_1m_latch_on_message_start = context_1m_repair_key
                .as_ref()
                .is_some_and(|key| Some(key) == context_1m_attempt_key.as_ref());
            req.execution.context_1m_beta_suppressed = caller_context_1m_suppressed
                || mark_context_1m_latch_on_message_start
                || context_1m_scope
                    .as_ref()
                    .zip(context_1m_attempt_key.as_ref())
                    .is_some_and(|(scope, key)| scope.context_1m_refused_for(key));
            // Prepare so we can inject headers, then call execute_stream via
            // a thin wrapper transport that uses our already-modified request.
            self.refresh_effort_settings(&mut req)?;
            req.execution.resolve_native_effort = true;
            self.client().bind_context_usage_for_route(&mut req)?;
            self.ensure_context_fit(&req).await?;
            let request_client = self.client();
            let mut prepared = match request_client
                .prepare_on(&req, self.transport.clone())
                .await
            {
                Ok(p) => p,
                Err(e) => {
                    if let Some(coordinator) = account_coordinator.as_mut() {
                        if self
                            .record_pool_failure(&req, coordinator, &e, None)
                            .await?
                        {
                            retry_scope.mark_account_failed(coordinator.last_failed_account_key());
                            if allows_account_switch(&req) {
                                continue;
                            }
                        }
                    }
                    return Err(e);
                }
            };
            prepared.native_thinking_binding_controls_attempt = native_tbc_attempt.clone();
            if !connections_captured {
                connections_captured = true;
                if account_coordinator.is_none() {
                    connection_chain.clone_from(&prepared.route.resolved_route.connection_chain);
                    failover = prepared.route.resolved_route.failover;
                }
            }
            Self::log_deepseek_prepared_request(&req.input.model, &prepared, true);
            tracing::debug!(model = %req.input.model, event = "request_prepared");
            self.capture_fast_account(&mut prepared).await?;
            prepared.thinking_display_probe = retry_scope.display_probe();
            let (dispatch_attempt, server_fallback_parameter_added) =
                self.inject_stream_headers(&mut prepared, dispatch)?;

            let provider = &prepared.route.resolved_route.provider_id;
            let body_bytes = prepared.provider_request.wire_body_bytes()?.len();
            let classifier_timeout = req
                .execution
                .classifier_attempt_timeout_ms
                .map(Duration::from_millis);
            let first_byte_timeout = if classifier_timeout.is_some() {
                // The absolute classifier deadline below owns both phases.
                None
            } else {
                self.stream_first_byte_timeout_override.or_else(|| {
                    crate::model::stream_watchdog::resolve_stream_first_byte_timeout(
                        provider, body_bytes,
                    )
                })
            };
            let mut classifier_attempt_deadline =
                classifier_timeout.map(|timeout| tokio::time::Instant::now() + timeout);

            let mut attempt = crate::model_attempt::WireAttempt::new(None);
            let admission = req.execution.request_dispatch_admission.clone();
            let dispatch_observer = req.execution.request_dispatch_observer.clone();
            let api_attempts_left = req.execution.api_attempts_left.clone();
            let mut admission_rejected = false;

            // Open stream through the prepared-call path so injected headers are
            // preserved while OpenAI Responses providers can reuse a WebSocket
            // session and apply previous_response_id deltas. A registered
            // attempt takes the same path: the opener marks dispatch
            // immediately before whichever transport call carries it, so a
            // WebSocket send is metered exactly like an HTTP one.
            let first_party_messages = prepared.route.protocol == crate::ProtocolFamily::AnthropicMessages
                && prepared.route.resolved_route.provider_id == crate::ProviderId::AnthropicFirstParty;
            let foundry_messages = prepared.route.protocol == crate::ProtocolFamily::FoundryClaude
                && prepared.route.resolved_route.provider_id == crate::ProviderId::FoundryClaude;
            let hosted_plan_classifier = (first_party_messages || foundry_messages)
                && prepared.native_anthropic_request_context.as_ref()
                    .is_some_and(|context| context.server_classifier.is_some())
                && prepared.provider_request.body_json.string_at("/safeguards/0/type").as_deref()
                    == Some("dangerous_tool_use")
                && prepared.provider_request.body_json.string_at("/safeguards/0/classifier_context/permission_mode").as_deref()
                    == Some("plan");
            let native_plan_classifier = if hosted_plan_classifier {
                prepared.provider_request.body_json.payload_at("/safeguards/0/classifier_context")
            } else {
                None
            };
            let forward_native_frames = retain_native_stream_frames && first_party_messages;
            let native_stream_capture = if forward_native_frames {
                Some(crate::native_stream_capture::AttemptCapture::default())
            } else if native_plan_classifier.is_some() {
                Some(crate::native_stream_capture::AttemptCapture::classifier_only())
            } else {
                None
            };
            let opened = crate::native_stream_capture::AttemptCapture::scope(native_stream_capture.as_ref(), async {
                let responses_ws_session = conversation_lease.as_mut().expect("conversation lease").session();
                let preparing = tokio::time::Instant::now();
                let prepared = crate::execution::classifier_attempt_bound(classifier_attempt_deadline, crate::execution::first_byte_bound(
                    first_byte_timeout,
                    request_client
                        .prepare_shared_stream(prepared, responses_ws_session),
                ))
                .await?;
                let remaining =
                    first_byte_timeout.map(|timeout| timeout.saturating_sub(preparing.elapsed()));
                self.validate_scope_output(&prepared)?;
                // Budget/queue admission is host work, outside the network
                // watchdog. Its wait must not masquerade as a provider timeout.
                let admission_started = tokio::time::Instant::now();
                attempt = self.begin_model_attempt(&req, &prepared).await?;
                if let Some(deadline) = classifier_attempt_deadline.as_mut() {
                    *deadline += admission_started.elapsed();
                }
                safety.inherit_if_missing(attempt.model_safety_observer());
                let cache_snapshot = crate::prompt_cache::snapshot_prepared(&prepared);
                let openai_cache_snapshot = crate::prompt_cache::openai_snapshot_prepared(&prepared);
                let mctc_header_sent = Self::request_beta_tokens(&prepared).iter().any(|beta| {
                    beta == lingxi_llm_client::providers::anthropic::beta_repair::Beta::MidConversationToolChanges.header()
                });
                let thinking_recovery_scope = prepared.thinking_recovery_scope.clone();
                crate::execution::classifier_attempt_bound(classifier_attempt_deadline, crate::execution::first_byte_bound(remaining, async {
                    if req.execution.computer_submission.is_some()
                        && admission
                            .as_ref()
                            .is_some_and(|admission| !admission.is_admitted())
                    {
                        admission_rejected = true;
                        return Err(LlmError::InvalidRequest {
                            message: "host rejected request dispatch admission".into(),
                        });
                    }
                    if let Some(quota) = &self.scope_output_quota {
                        if let Err(error) = quota.authorize_dispatch().await {
                            // Preserve unrelated host authorizer errors while
                            // normalizing revocation through attempt settlement.
                            admission_rejected |= quota.is_revoked();
                            return Err(error);
                        }
                    }
                    request_client
                        .open_shared_stream(prepared, responses_ws_session, &mut || {
                            if admission
                                .as_ref()
                                .is_some_and(|admission| !admission.is_admitted())
                                || self.scope_output_quota.as_ref().is_some_and(|quota| quota.is_revoked())
                            {
                                admission_rejected = true;
                                return Err(LlmError::InvalidRequest {
                                    message: "host rejected request dispatch admission".into(),
                                });
                            }
                            let api_attempt_reservation = match api_attempts_left.as_ref() {
                                Some(budget) => Some(
                                    budget
                                        .reserve()
                                        .ok_or(LlmError::ApiAttemptsExhausted)?,
                                ),
                                None => None,
                            };
                            let scope_reservation = self.scope_output_quota.as_ref()
                                .map(|quota| quota.reserve().ok_or(LlmError::ApiAttemptsExhausted))
                                .transpose()?;
                            attempt.mark_dispatched()?;
                            if let Some(reservation) = api_attempt_reservation {
                                reservation.commit();
                            }
                            if let Some(reservation) = scope_reservation {
                                reservation.commit();
                            }
                            if mctc_header_sent {
                                if let Some(scope) = thinking_recovery_scope.as_ref() {
                                    scope.mark_mid_conversation_tool_changes_sent();
                                }
                            }
                            if let Some(observer) = dispatch_observer.as_ref() {
                                observer.mark_dispatched();
                            }
                            any_dispatched = true;
                            crate::prompt_cache::observe_snapshot(cache_snapshot.clone());
                            crate::prompt_cache::observe_openai_snapshot(openai_cache_snapshot.clone());
                            Ok(())
                        })
                        .await
                }))
                .await
            }).await;
            match opened {
                Err(mut transport_err) => {
                    Self::classify_native_invalid_request_413(&mut transport_err);
                    self.observe_native_thinking_resumption_refusal(&transport_err);
                    safety.error(&transport_err);
                    if admission_rejected {
                        attempt.finish().await?;
                        return Err(LlmError::RequestDispatchRejected {
                            prior_dispatch: any_dispatched,
                        });
                    }
                    attempt.finish().await?;
                    if let Some(retried) = self
                        .retry_proxy_auth_helper(
                            &transport_err,
                            &retry_scope,
                            &mut state,
                            &ctl,
                            thinking_budget,
                        )
                        .await
                    {
                        if retried {
                            continue;
                        }
                        telemetry::emit_failed(
                            &self.analytics,
                            &req.input.model,
                            &request_id,
                            Self::error_kind(&transport_err),
                            Self::status_of(&transport_err),
                        )
                        .await;
                        return Err(transport_err);
                    }
                    if transport_err.is_proxy_tunnel_auth_rejection() {
                        telemetry::emit_failed(
                            &self.analytics,
                            &req.input.model,
                            &request_id,
                            Self::error_kind(&transport_err),
                            Self::status_of(&transport_err),
                        )
                        .await;
                        return Err(transport_err);
                    }
                    if !allow_replay {
                        telemetry::emit_failed(
                            &self.analytics,
                            &req.input.model,
                            &request_id,
                            Self::error_kind(&transport_err),
                            Self::status_of(&transport_err),
                        )
                        .await;
                        return Err(transport_err);
                    }
                    // The oracle permits one `StreamNoResponse` retry across the
                    // whole request, then terminates before generic retry logic.
                    // On the first occurrence it still flows through dispatch
                    // degradation and the normal retry/backoff classifier.
                    if crate::model::stream_watchdog::is_stream_no_response(&transport_err)
                        && !retry_scope.take_no_response_retry()
                    {
                        return Err(transport_err);
                    }
                    if account_coordinator.is_some()
                        && matches!(
                            transport_err.classification_source(),
                            LlmError::Transport { .. }
                                | LlmError::TransportTimeout { .. }
                                | LlmError::StreamInterrupted { .. }
                        )
                    {
                        return Err(transport_err);
                    }
                    if let Some(fallback) = Self::note_dispatch_header_failure(
                        &mut dispatch,
                        &dispatch_attempt,
                        &transport_err,
                        None,
                    ) {
                        self.report_dispatch_fallback(&req, fallback, None).await;
                        continue;
                    }
                    if let Some(coordinator) = account_coordinator.as_mut() {
                        match self
                            .refresh_pool_account(&mut req, &retry_scope, &transport_err)
                            .await
                        {
                            Ok(true) => continue,
                            Err(refresh_error) => {
                                self.record_pool_refresh_failure(&req, coordinator, &refresh_error)
                                    .await?;
                                retry_scope
                                    .mark_account_failed(coordinator.last_failed_account_key());
                                if allows_account_switch(&req) {
                                    continue;
                                }
                                return Err(refresh_error.error);
                            }
                            Ok(false) => {}
                        }
                        if self
                            .record_pool_failure(&req, coordinator, &transport_err, None)
                            .await?
                        {
                            retry_scope.mark_account_failed(coordinator.last_failed_account_key());
                            if allows_account_switch(&req) {
                                continue;
                            }
                            return Err(transport_err);
                        }
                        // Unknown transport settlement cannot be replayed under a
                        // different account or by the standalone retry driver.
                        if matches!(
                            transport_err.classification_source(),
                            LlmError::Transport { .. } | LlmError::TransportTimeout { .. }
                        ) {
                            return Err(transport_err);
                        }
                    }
                    if let Some(next) = advance_connection(
                        &mut req,
                        &mut state,
                        &connection_chain,
                        &mut connection_index,
                        failover,
                        &transport_err,
                    ) {
                        tracing::info!(
                            event = "connection_failover",
                            next_connection = %next,
                            "endpoint failed; retrying the same model on the next connection"
                        );
                        continue;
                    }
                    let step = retry_scope.next_step(
                        &mut state,
                        &ctl,
                        &transport_err,
                        thinking_budget,
                        self.settings_backoff_ms,
                    );
                    match step {
                        DriveStep::RetryAfter(delay) => {
                            self.report_and_sleep_retry(&transport_err, delay, &state, &ctl)
                                .await;
                            continue;
                        }
                        _ => return Err(transport_err),
                    }
                }
                Ok((mut prepared, streaming, continuation_rejection)) => {
                    let outgoing_client_request_id =
                        streaming.client_request_id().map(str::to_owned);
                    let response_headers: std::collections::BTreeMap<String, String> = streaming
                        .headers()
                        .iter()
                        .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
                        .collect();
                    tracing::debug!(
                        model = %req.input.model,
                        event = "stream_opened",
                        status = streaming.status()
                    );
                    // Connect-phase status ≥ 400: drain and decode as error.
                    if streaming.status() >= 400 || continuation_rejection.is_some() {
                        let response_status = streaming.status();
                        // Error responses do not enter the event watchdog below.
                        // Bound their body collection too, respecting the host's
                        // explicit watchdog-disable setting.
                        let timeout = self
                            .stream_idle_timeout_override
                            .or_else(crate::model::stream_watchdog::resolve_stream_idle_timeout);
                        let collect =
                            async { streaming.collect().await.map_err(crate::upstream::error) };
                        let result = crate::execution::classifier_attempt_bound(
                            classifier_attempt_deadline,
                            async {
                                match timeout {
                                    Some(timeout) => tokio::time::timeout(timeout, collect)
                                        .await
                                        .unwrap_or_else(|_| {
                                            Err(LlmError::TransportTimeout {
                                                message:
                                                    "Timed out reading provider error response"
                                                        .into(),
                                            })
                                        }),
                                    None => collect.await,
                                }
                            },
                        )
                        .await;
                        let collected = match result {
                            Ok(collected) => collected,
                            Err(error) => {
                                self.observe_native_thinking_resumption_refusal(&error);
                                safety.error(&error);
                                attempt.finish().await?;
                                // A classifier has not received a stream yet;
                                // its outer accumulator cannot retry this body
                                // failure. Spend the same ledger here while
                                // preserving the server's retry-decline hint.
                                if classifier_timeout.is_some()
                                    && allow_replay
                                    && !crate::model::retry_scope::http_retry_decline_is_terminal(
                                        response_status,
                                        response_headers
                                            .get("x-should-retry")
                                            .is_some_and(|value| value == "false"),
                                        false,
                                        crate::model::retry::retry_watchdog_from_env(),
                                    )
                                {
                                    if let DriveStep::RetryAfter(delay) = retry_scope.next_step(
                                        &mut state,
                                        &ctl,
                                        &error,
                                        thinking_budget,
                                        self.settings_backoff_ms,
                                    ) {
                                        self.report_and_sleep_retry(&error, delay, &state, &ctl)
                                            .await;
                                        continue;
                                    }
                                }
                                return Err(error);
                            }
                        };
                        let body_json = crate::execution::response(
                            collected.response(),
                            prepared.route.protocol,
                            crate::execution::response_provider_id(
                                &prepared.route.resolved_route.provider_id,
                            ),
                        )
                        .body_json;
                        let outgoing_client_request_id =
                            collected.client_request_id().map(str::to_owned);
                        if let Some((usage, completeness)) = crate::upstream::usage(
                            collected.usage_report(),
                            collected.inference_report(),
                        ) {
                            attempt.observe(&usage, completeness);
                        }
                        let mut decode_err = collected
                            .decode()
                            .err()
                            .map(crate::upstream::error)
                            .unwrap_or(LlmError::ProviderInternal);
                        Self::classify_native_invalid_request_413(&mut decode_err);
                        self.observe_native_thinking_resumption_refusal(&decode_err);
                        safety.error(&decode_err);
                        let recover_continuation = !continuation_recovered
                            && allow_replay
                            && conversation_lease
                                .as_mut()
                                .expect("conversation lease")
                                .session()
                                .recover(
                                    continuation_rejection
                                        .as_ref()
                                        .unwrap_or(collected.response()),
                                );
                        collected.finish().await;
                        attempt.finish().await?;
                        if recover_continuation {
                            continuation_recovered = true;
                            continue;
                        }
                        // Native streaming Kie handles an AFK-only refusal
                        // before context-1m and TBC recovery. Keep this ahead
                        // of both so an overlapping error removes AFK first.
                        if allow_replay
                            && self.probe_native_stream_afk_error(
                                &prepared,
                                response_status,
                                &body_json,
                            )
                        {
                            continue;
                        }
                        if !context_1m_ordinary_retry_attempted
                            && self.native_context_1m_ordinary_refusal(
                                &prepared,
                                response_status,
                                &body_json,
                            )
                        {
                            context_1m_ordinary_retry_attempted = true;
                            context_1m_repair_key = context_1m_attempt_key.clone();
                            req.execution.context_1m_beta_suppressed = true;
                            continue;
                        }
                        if self.record_native_thinking_type_rejection(
                            &req,
                            &prepared,
                            &decode_err,
                            response_status,
                            &retry_scope,
                        ) {
                            continue;
                        }
                        if Self::native_thinking_binding_controls_qee_refusal(
                            &prepared,
                            &decode_err,
                            response_status,
                        ) {
                            Self::refuse_native_thinking_binding_controls(&mut req, &mut prepared);
                            continue;
                        }
                        if let Some(retried) = self
                            .retry_proxy_auth_helper(
                                &decode_err,
                                &retry_scope,
                                &mut state,
                                &ctl,
                                thinking_budget,
                            )
                            .await
                        {
                            if retried {
                                continue;
                            }
                            telemetry::emit_failed(
                                &self.analytics,
                                &req.input.model,
                                &request_id,
                                Self::error_kind(&decode_err),
                                Self::status_of(&decode_err),
                            )
                            .await;
                            return Err(decode_err);
                        }
                        if decode_err.is_proxy_tunnel_auth_rejection() {
                            telemetry::emit_failed(
                                &self.analytics,
                                &req.input.model,
                                &request_id,
                                Self::error_kind(&decode_err),
                                Self::status_of(&decode_err),
                            )
                            .await;
                            return Err(decode_err);
                        }

                        // Mirror the non-stream path: for 429s, resolve the
                        // actual retry delay from the real response headers
                        // (retry-after / anthropic-ratelimit-*).  Absent hints leave delay selection to the retry policy.
                        let mut effective_err = decode_err.clone();
                        if let LlmError::RateLimited { retry_after, .. } =
                            decode_err.classification_source()
                        {
                            // Task 6 (batch 5): same 429-error-header capture
                            // as the non-stream path (errors.ts:471-516).
                            self.record_rate_limit_from_429_for_route(
                                &response_headers,
                                Some(&body_json),
                                &req.input.model,
                                outgoing_client_request_id.as_deref(),
                                prepared.route.protocol,
                                crate::execution::response_provider_id(
                                    &prepared.route.resolved_route.provider_id,
                                ),
                            );
                            self.stage_prompt_cache_overage_from_429(
                                &response_headers,
                                prepared.prompt_cache.as_ref(),
                            );
                            let delay = retry_after.or_else(|| {
                                Self::resolve_retry_after(
                                    &response_headers,
                                    prepared.route.protocol,
                                    crate::execution::response_provider_id(
                                        &prepared.route.resolved_route.provider_id,
                                    ),
                                )
                            });
                            if let LlmError::RateLimited {
                                retry_after: effective_retry_after,
                                ..
                            } = effective_err.classification_source_mut()
                            {
                                *effective_retry_after = delay;
                            }
                        }

                        if Self::repair_server_fallback_beta_rejection(
                            &prepared,
                            response_status,
                            &body_json,
                            server_fallback_parameter_added,
                            server_fallback_beta_repair_attempted,
                        ) {
                            server_fallback_beta_repair_attempted = true;
                            continue;
                        }

                        if allow_replay
                            && self.probe_thinking_display_error(
                                &prepared,
                                &retry_scope,
                                response_status,
                                &body_json,
                            )
                        {
                            continue;
                        }

                        let declined = response_headers
                            .get("x-should-retry")
                            .is_some_and(|value| value == "false");
                        // Native server/overload model gates precede retry hints.
                        // SDK stateful execution still requires an explicit host decision.
                        if allow_replay && account_coordinator.is_none() && retry_scope.request_http_model_fallback(response_status, lingxi_llm_client::providers::anthropic::response_policy::has_overload_payload(&body_json))
                        {
                            return Err(decode_err);
                        }
                        if allow_replay
                            && self.repair_fast_model_rejection(
                                &mut req,
                                &prepared,
                                response_status,
                                &body_json,
                            )
                        {
                            continue;
                        }
                        if allow_replay {
                            if let Some(fallback) = Self::note_dispatch_header_failure(
                                &mut dispatch,
                                &dispatch_attempt,
                                &decode_err,
                                Some((response_status, declined)),
                            ) {
                                self.report_dispatch_fallback(
                                    &req,
                                    fallback,
                                    crate::execution::extract_response_request_id(
                                        prepared.route.protocol,
                                        crate::execution::response_provider_id(
                                            &prepared.route.resolved_route.provider_id,
                                        ),
                                        &response_headers,
                                    )
                                    .as_deref(),
                                )
                                .await;
                                continue;
                            }
                        }
                        let model_source_units = native_request_model_identity(&req);
                        let foundry_observation = self.record_foundry_capability_observation(
                            &req.input.model,
                            &model_source_units,
                            &prepared.route.resolved_route.profile_name,
                            prepared.route.protocol,
                            &prepared.route.resolved_route.provider_id,
                            response_status,
                            &body_json,
                            decode_err.provider_message(),
                        );
                        if foundry_observation.is_some()
                            && self
                                .strip_cached_foundry_tool_features(&mut req, &model_source_units)
                        {
                            continue;
                        }
                        if self.native_thinking_binding_controls_hq_unknown_refusal(
                            &prepared,
                            &decode_err,
                            response_status,
                            &body_json,
                        ) {
                            Self::refuse_native_thinking_binding_controls(&mut req, &mut prepared);
                            continue;
                        }
                        if let Some(retried) = self
                            .repair_native_prefix_lock(
                                &mut req,
                                &prepared,
                                &decode_err,
                                response_status,
                                &retry_scope,
                            )
                            .await
                        {
                            if retried {
                                continue;
                            }
                            telemetry::emit_failed(
                                &self.analytics,
                                &req.input.model,
                                &request_id,
                                Self::error_kind(&decode_err),
                                Self::status_of(&decode_err),
                            )
                            .await;
                            return Err(decode_err);
                        }
                        if !allow_replay
                            || (account_coordinator.is_none() && crate::model::retry_scope::http_retry_decline_is_terminal(
                                response_status,
                                declined,
                                lingxi_llm_client::providers::anthropic::response_policy::has_overload_payload(&body_json),
                                crate::model::retry::retry_watchdog_from_env(),
                            ))
                        {
                            if matches!(
                                decode_err.classification_source(),
                                LlmError::RateLimited { .. }
                            ) {
                                self.promote_pending_429(prepared.prompt_cache.as_ref());
                            }
                            telemetry::emit_failed(
                                &self.analytics,
                                &req.input.model,
                                &request_id,
                                Self::error_kind(&decode_err),
                                Self::status_of(&decode_err),
                            )
                            .await;
                            return Err(decode_err);
                        }

                        // 2.1.198 `V_c`/`G_c`/`s_f` + `Ygf` — stream connect
                        // twin of the non-stream AWS auth-refresh hook (see
                        // `drive_non_stream_seeded_with_chain`).
                        if let Some(aws) = &self.aws_auth {
                            if crate::auth::external_aws::is_aws_auth_error(
                                &decode_err,
                                &prepared.route.resolved_route.provider_id,
                            ) && retry_scope.take_credential_renewal()
                            {
                                aws.refresh().await;
                                continue;
                            }
                        }

                        if let Some(coordinator) = account_coordinator.as_mut() {
                            match self
                                .refresh_pool_account(&mut req, &retry_scope, &effective_err)
                                .await
                            {
                                Ok(true) => continue,
                                Err(refresh_error) => {
                                    self.record_pool_refresh_failure(
                                        &req,
                                        coordinator,
                                        &refresh_error,
                                    )
                                    .await?;
                                    retry_scope
                                        .mark_account_failed(coordinator.last_failed_account_key());
                                    if allows_account_switch(&req) {
                                        continue;
                                    }
                                    return Err(refresh_error.error);
                                }
                                Ok(false) => {}
                            }
                            if self
                                .record_pool_failure(
                                    &req,
                                    coordinator,
                                    &effective_err,
                                    Self::resolve_retry_after(
                                        &response_headers,
                                        prepared.route.protocol,
                                        crate::execution::response_provider_id(
                                            &prepared.route.resolved_route.provider_id,
                                        ),
                                    ),
                                )
                                .await?
                            {
                                retry_scope
                                    .mark_account_failed(coordinator.last_failed_account_key());
                                if allows_account_switch(&req) {
                                    continue;
                                }
                                return Err(effective_err);
                            }
                            // Unknown transport settlement cannot be replayed under a
                            // different account or by the standalone retry driver.
                            if matches!(
                                effective_err.classification_source(),
                                LlmError::Transport { .. } | LlmError::TransportTimeout { .. }
                            ) {
                                return Err(effective_err);
                            }
                        }
                        if let Some(next) = advance_connection(
                            &mut req,
                            &mut state,
                            &connection_chain,
                            &mut connection_index,
                            failover,
                            &effective_err,
                        ) {
                            tracing::info!(
                                event = "connection_failover",
                                next_connection = %next,
                                "endpoint failed; retrying the same model on the next connection"
                            );
                            continue;
                        }
                        let step = guard_max_tokens_adjustment(
                            retry_scope.next_step(
                                &mut state,
                                &ctl,
                                &effective_err,
                                thinking_budget,
                                self.settings_backoff_ms,
                            ),
                            req.input.max_tokens,
                            max_tokens_adjusted,
                        );
                        match step {
                            DriveStep::RetryAfter(delay) => {
                                self.record_prompt_cache_overage_from_quota_wait(
                                    response_status,
                                    &response_headers,
                                    ctl.watchdog,
                                    prepared.prompt_cache.as_ref(),
                                );
                                self.report_and_sleep_retry(&effective_err, delay, &state, &ctl)
                                    .await;
                                // Re-prepare on next iteration so headers stay fresh.
                                continue;
                            }
                            DriveStep::AdjustMaxTokens(new_max) => {
                                if let LlmError::InvalidRequest { message } =
                                    decode_err.classification_source()
                                {
                                    if let Some(overflow) =
                                        crate::model::overflow::parse_overflow_message(message)
                                    {
                                        telemetry::emit_max_tokens_overflow_adjustment(
                                            &self.analytics,
                                            &req.input.model,
                                            overflow.input_tokens,
                                            overflow.context_limit,
                                            new_max,
                                            state.attempt,
                                        )
                                        .await;
                                    }
                                }
                                max_tokens_adjusted = true;
                                req.input.max_tokens = Some(new_max);
                                continue;
                            }
                            DriveStep::StripThinkingSignature => {
                                if !req.execution.resume_incomplete_thinking()
                                    && self.handle_thinking_signature_strip(&mut req).await
                                {
                                    continue;
                                }
                            }
                            _ => {}
                        }
                        // B6-T1: the stream connect DIES here — promote the
                        // 429 snapshot staged this attempt (TS terminal catch
                        // handler, claudeAiLimits.ts:487). Gated on the
                        // RateLimited discriminant so a non-429 terminal never
                        // promotes a stale slot.
                        if matches!(
                            decode_err.classification_source(),
                            LlmError::RateLimited { .. }
                        ) {
                            self.promote_pending_429(prepared.prompt_cache.as_ref());
                        }
                        // Terminal twin for the connect-phase emit_started
                        // (mirrors the non-stream terminal arms).
                        telemetry::emit_failed(
                            &self.analytics,
                            &req.input.model,
                            &request_id,
                            Self::error_kind(&decode_err),
                            Self::status_of(&decode_err),
                        )
                        .await;
                        return Err(decode_err);
                    }

                    self.record_rate_limit_from_headers_for_route(
                        &response_headers,
                        outgoing_client_request_id.as_deref(),
                        prepared.route.protocol,
                        crate::execution::response_provider_id(
                            &prepared.route.resolved_route.provider_id,
                        ),
                    );
                    self.record_prompt_cache_overage_from_headers(
                        &response_headers,
                        prepared.prompt_cache.as_ref(),
                    );
                    *self.last_retry_count.lock().unwrap() = retry_scope.retry_count();
                    let response_metadata =
                        lingxi_llm_client::providers::response_headers::stream_metadata_for_route(
                            crate::upstream::family(&prepared.route.protocol),
                            crate::execution::response_provider_id(
                                &prepared.route.resolved_route.provider_id,
                            ),
                            &response_headers
                                .iter()
                                .map(|(key, value)| (key.clone(), value.clone()))
                                .collect::<Vec<_>>(),
                        );
                    let response_metadata = lingxi_llm_client::protocol::JsonPayload::parse(
                        &response_metadata.to_string(),
                    )
                    .map_err(|error| LlmError::InvalidRequest {
                        message: error.to_string(),
                    })?;
                    let mut decoder = crate::history_projection::HistoryProjector::projection(
                        crate::upstream::family(&prepared.route.protocol),
                        response_metadata,
                    )?;
                    decoder.local_tool_search_admitted = prepared.local_tool_search_admitted;
                    decoder.classifier_only_capture =
                        native_plan_classifier.is_some() && !forward_native_frames;
                    if native_plan_classifier.is_some() {
                        decoder.plan_classifier_fallback = prepared.plan_classifier_fallback.clone();
                    }
                    decoder.native_plan_classifier = native_plan_classifier;
                    crate::history_projection::attach_output_budget(
                        &mut decoder.metadata,
                        prepared_output_budget_observation(&prepared, &req.input),
                    )?;
                    if let Some(binding) = prepared.computer_binding.as_ref() {
                        crate::history_projection::attach_computer_binding(
                            &mut decoder.metadata,
                            binding,
                        )?;
                    }
                    decoder.admit_server_fallback(
                        prepared.server_fallback_lane.clone(),
                        prepared.route.resolved_route.profile_name.clone(),
                        prepared.route.resolved_route.request_model.clone(),
                        crate::execution::extract_response_request_id(
                            prepared.route.protocol,
                            crate::execution::response_provider_id(
                                &prepared.route.resolved_route.provider_id,
                            ),
                            &response_headers,
                        ),
                    )?;
                    if forward_native_frames {
                        crate::history_projection::attach_prepared_thinking_display(
                            &mut decoder.metadata,
                            &prepared.provider_request,
                        )?;
                    }
                    let mut frames = streaming
                        .into_stream()
                        .map_err(|_| LlmError::ProviderInternal)?;
                    let pricing_model = prepared.route.resolved_route.pricing_model.clone();
                    let pricing = frames
                        .pricing_snapshot()
                        .filter(|_| {
                            self.estimator.is_some() || req.execution.model_attempt.is_some()
                        })
                        .map(|snapshot| {
                            self.estimator.as_ref().map_or_else(
                                || snapshot.clone(),
                                |estimator| estimator.capture(snapshot.clone(), &pricing_model),
                            )
                        });

                    Self::settle_thinking_display_probe(&prepared, &retry_scope);

                    // Clone analytics + metadata into the unfold state so
                    // emit_succeeded / emit_failed can fire from inside the async closure.
                    let stream_started = Instant::now();
                    let stream_analytics = self.analytics.clone();
                    let stream_model = req.input.model.clone();
                    let stream_request_id = request_id.clone();
                    // Streaming idle watchdog (cc 2.1.196 default-on): resolve
                    // the per-event idle timeout from the env once at
                    // stream-open. `None` when disabled.
                    let stream_idle_timeout = self
                        .stream_idle_timeout_override
                        .or_else(crate::model::stream_watchdog::resolve_stream_idle_timeout);

                    // Native body-phase recovery requires a carried dispatch header
                    // and a connection failure before the first forwarded event.
                    let mut seed = None;
                    if (dispatch_attempt.value.is_some() || account_coordinator.is_some())
                        && allow_replay
                    {
                        let first = crate::execution::classifier_attempt_bound(
                            classifier_attempt_deadline,
                            async {
                                match stream_idle_timeout {
                                    Some(t) => {
                                        // Wall clock across the same wait the monotonic
                                        // timeout bounds: monotonic time stops while the
                                        // machine is suspended, so the excess IS the sleep.
                                        let wall = std::time::SystemTime::now();
                                        match tokio::time::timeout(
                                            t,
                                            crate::execution::next_batch_with_capture(
                                                &mut frames,
                                                native_stream_capture.as_ref(),
                                            ),
                                        )
                                        .await
                                        {
                                            Ok(r) => r,
                                            Err(_elapsed) => Err(
                                                crate::model::stream_watchdog::watchdog_abort_error(
                                                    t,
                                                    wall.elapsed().unwrap_or(t),
                                                ),
                                            ),
                                        }
                                    }
                                    None => {
                                        crate::execution::next_batch_with_capture(
                                            &mut frames,
                                            native_stream_capture.as_ref(),
                                        )
                                        .await
                                    }
                                }
                            },
                        )
                        .await;
                        if let Ok(Some(batch)) = &first {
                            if let Some((mut usage, completeness)) =
                                crate::upstream::usage(&batch.usage, &batch.inference)
                            {
                                // An admitted server lane can still resolve to
                                // an ordinary response. Defer its quote until
                                // typed fallback iterations arrive or the
                                // terminal boundary proves there is no cNe
                                // branch; otherwise a later native quote would
                                // be preceded by a false request-model total.
                                usage.cost_estimate = if prepared.server_fallback_lane.is_none() {
                                    frozen_stream_quote(
                                        pricing.as_ref(),
                                        &pricing_model,
                                        &batch.usage,
                                        &batch.inference,
                                    )
                                } else {
                                    None
                                };
                                attempt.observe(&usage, completeness);
                            }
                        }
                        let first = match first {
                            Ok(Some(batch))
                                if batch.usage.usage.is_none()
                                    && batch.events.len() == 1
                                    && batch.events[0].is_err() =>
                            {
                                Err(crate::upstream::error(
                                    batch.events.into_iter().next().unwrap().unwrap_err(),
                                ))
                            }
                            other => other,
                        };
                        if let Err(first_err) = &first {
                            self.observe_native_thinking_resumption_refusal(first_err);
                            if let Some(coordinator) = account_coordinator.as_mut() {
                                match self
                                    .refresh_pool_account(&mut req, &retry_scope, first_err)
                                    .await
                                {
                                    Ok(true) => {
                                        attempt.finish().await?;
                                        continue;
                                    }
                                    Err(refresh_error) => {
                                        self.record_pool_refresh_failure(
                                            &req,
                                            coordinator,
                                            &refresh_error,
                                        )
                                        .await?;
                                        retry_scope.mark_account_failed(
                                            coordinator.last_failed_account_key(),
                                        );
                                        attempt.finish().await?;
                                        if allows_account_switch(&req) {
                                            continue;
                                        }
                                        return Err(refresh_error.error);
                                    }
                                    Ok(false) => {}
                                }
                                if self
                                    .record_pool_failure(
                                        &req,
                                        coordinator,
                                        first_err,
                                        Self::resolve_retry_after(
                                            &response_headers,
                                            prepared.route.protocol,
                                            crate::execution::response_provider_id(
                                                &prepared.route.resolved_route.provider_id,
                                            ),
                                        ),
                                    )
                                    .await?
                                {
                                    retry_scope
                                        .mark_account_failed(coordinator.last_failed_account_key());
                                    attempt.finish().await?;
                                    if allows_account_switch(&req) {
                                        continue;
                                    }
                                    return Err(first_err.clone());
                                }
                                // Unknown execution/settlement never authorizes
                                // the dispatch-header repair on pooled calls.
                                attempt.finish().await?;
                                if classifier_timeout.is_some() {
                                    // This private side query has not exposed
                                    // the primed body event to a caller. Its
                                    // retry budget still owns this failure.
                                    if let DriveStep::RetryAfter(delay) = retry_scope.next_step(
                                        &mut state,
                                        &ctl,
                                        first_err,
                                        thinking_budget,
                                        self.settings_backoff_ms,
                                    ) {
                                        self.report_and_sleep_retry(first_err, delay, &state, &ctl)
                                            .await;
                                        continue;
                                    }
                                }
                                return Err(first_err.clone());
                            }
                            // Native x2 body classification requires a connection cause;
                            // SDK timeout/abort errors alone do not supply that cause.
                            if matches!(
                                first_err,
                                LlmError::Transport { .. } | LlmError::TlsCert { .. }
                            ) {
                                if let Some(fallback) = dispatch.on_body_failure(&dispatch_attempt)
                                {
                                    attempt.finish().await?;
                                    self.report_dispatch_fallback(
                                        &req,
                                        fallback,
                                        crate::execution::extract_response_request_id(
                                            prepared.route.protocol,
                                            crate::execution::response_provider_id(
                                                &prepared.route.resolved_route.provider_id,
                                            ),
                                            &response_headers,
                                        )
                                        .as_deref(),
                                    )
                                    .await;
                                    continue;
                                }
                            }
                        }
                        seed = Some(first);
                    }

                    // Assemble events via a manual unfold that drives next_frame + decode.
                    // We keep a queue of pre-decoded events and drain them first.
                    let stream_state = StreamState {
                        account_derived_token: req
                            .profile
                            .as_deref()
                            .is_some_and(|profile| self.client().derives_account_bearer(profile)),
                        account_authentication: req
                            .execution
                            .selected_account
                            .as_ref()
                            .and(req.profile.as_ref())
                            .map(|profile| {
                                (
                                    self.client(),
                                    req.input.model.clone(),
                                    profile.clone(),
                                    Self::captured_request_credential_revision(&req, profile),
                                    Self::captured_request_credential(&req, profile),
                                )
                            }),
                        account_coordinator: account_coordinator.take(),
                        account_retry_scope: retry_scope.clone(),
                        account_retry_after: Self::resolve_retry_after(
                            &response_headers,
                            prepared.route.protocol,
                            crate::execution::response_provider_id(
                                &prepared.route.resolved_route.provider_id,
                            ),
                        ),
                        per_turn_effort: self.prepared_per_turn_effort(&prepared),
                        context_usage_prefix: req
                            .execution
                            .context_usage_prefix
                            .clone()
                            .filter(|prefix| prefix.matches_prompt(&req)),
                        context_1m_latch: context_1m_scope
                            .clone()
                            .zip(context_1m_attempt_key.clone()),
                        mark_context_1m_latch_on_message_start,
                        safety: safety.clone(),
                        attempt,
                        decoder,
                        frames,
                        native_stream_capture,
                        native_thinking_resumption_refused: self
                            .native_thinking_resumption_refused
                            .clone(),
                        pricing,
                        pricing_model,
                        server_fallback_lane: prepared.server_fallback_lane.clone(),
                        server_fallback_quote_finalized: false,
                        server_fallback_quote_candidate_seen: false,
                        server_fallback_quote_metadata: None,
                        server_fallback_quote_estimate: None,
                        pending_service_error: None,
                        seed,
                        queue: VecDeque::new(),
                        finished: false,
                        done: false,
                        analytics: stream_analytics,
                        model: stream_model,
                        request_id: stream_request_id,
                        started: stream_started,
                        idle_timeout: stream_idle_timeout,
                        classifier_attempt_deadline,
                        side_ws_lease: conversation_lease.take(),
                    };

                    let boxed: BoxStream<'static, Result<HistoryEvent, LlmError>> = Box::pin(
                        futures::stream::unfold(stream_state, |mut s| async move {
                            let result=async move {
                            loop {
                                if let Some(mut event) = s.queue.pop_front() {
                                    let usage = match &mut event {
                                        HistoryEvent::MessageStart { response } | HistoryEvent::Completed { response } => Some(&mut response.usage),
                                        HistoryEvent::MessageDelta { usage, .. } => usage.as_mut(),
                                        _ => None,
                                    };
                                    if let Some((prefix, usage)) = s.context_usage_prefix.as_ref().zip(usage) {
                                        if let Err(error) = prefix.attach(usage) {
                                            s.finished = true;
                                            return Some((Err(error), s));
                                        }
                                    }
                                    if let HistoryEvent::MessageStart { response }
                                    | HistoryEvent::Completed { response } = &mut event
                                    {
                                        response.usage.account_usage = s
                                            .account_coordinator
                                            .as_ref()
                                            .and_then(|coordinator| coordinator.usage_attribution());
                                        if let Err(error) =
                                            response.set_per_turn_effort(s.per_turn_effort.as_ref())
                                        {
                                            s.finished = true;
                                            return Some((Err(error), s));
                                        }
                                    }
                                    if s.mark_context_1m_latch_on_message_start
                                        && matches!(&event, HistoryEvent::MessageStart { .. })
                                    {
                                        if let Some((scope, model_key)) =
                                            s.context_1m_latch.as_ref()
                                        {
                                            scope.mark_context_1m_refused_for(model_key.clone());
                                        }
                                        s.mark_context_1m_latch_on_message_start = false;
                                    }
                                    // Emit succeed telemetry on the terminal event
                                    // (MessageStop or Completed) — once, guarded by `done`.
                                    let is_terminal = matches!(
                                        event,
                                        HistoryEvent::MessageStop | HistoryEvent::Completed { .. }
                                    );
                                    if is_terminal && !s.done {
                                        if let Err(error) = s.attempt.finish().await {
                                            s.finished = true;
                                            s.queue.clear();
                                            return Some((Err(error), s));
                                        }
                                        s.done = true;
                                        let elapsed_ms =
                                            u64::try_from(s.started.elapsed().as_millis())
                                                .unwrap_or(u64::MAX);
                                        telemetry::emit_succeeded(
                                            &s.analytics,
                                            &s.model,
                                            &s.request_id,
                                            elapsed_ms,
                                            200,
                                        )
                                        .await;
                                    }
                                    return Some((Ok(event), s));
                                }
                                if let Some(error) = s.pending_service_error.take() {
                                    let error = s.attempt.finish().await.err().unwrap_or(error);
                                    s.finished = true;
                                    if !s.done {
                                        s.done = true;
                                        telemetry::emit_failed(
                                            &s.analytics,
                                            &s.model,
                                            &s.request_id,
                                            ApiService::error_kind(&error),
                                            ApiService::status_of(&error),
                                        )
                                        .await;
                                    }
                                    return Some((Err(error), s));
                                }
                                if let Some(error) = s.decoder.take_error() {
                                    let error = s.attempt.finish().await.err().unwrap_or(error);
                                    s.finished = true;
                                    if !s.done {
                                        s.done = true;
                                        telemetry::emit_failed(
                                            &s.analytics,
                                            &s.model,
                                            &s.request_id,
                                            ApiService::error_kind(&error),
                                            ApiService::status_of(&error),
                                        )
                                        .await;
                                    }
                                    return Some((Err(error), s));
                                }
                                if s.finished {
                                    if let Err(error) = s.attempt.finish().await {
                                        return Some((Err(error), s));
                                    }
                                    return None;
                                }
                                // Watchdog: bound the blocking frame read by the
                                // configured idle timeout (reset per event). On
                                // elapse, abort the stream with a detectable
                                // idle-timeout error (binary
                                // `tengu_streaming_watchdog_retry` surface).
                                let seed_has_usage = s.server_fallback_lane.is_none()
                                    && s.seed.as_ref().is_some_and(|seed| matches!(seed, Ok(Some(batch)) if batch.usage.usage.is_some()));
                                let frame = match s.seed.take() {
                                    Some(seeded) => seeded,
                                    None => crate::execution::classifier_attempt_bound(s.classifier_attempt_deadline, async { match s.idle_timeout {
                                        Some(timeout) => tokio::time::timeout(
                                            timeout,
                                            crate::execution::next_batch_with_capture(&mut s.frames, s.native_stream_capture.as_ref()),
                                        )
                                        .await
                                        .unwrap_or_else(|_elapsed| {
                                            Err(crate::model::stream_watchdog::idle_timeout_error(
                                                timeout,
                                            ))
                                        }),
                                        None => crate::execution::next_batch_with_capture(&mut s.frames, s.native_stream_capture.as_ref()).await,
                                    }}).await,
                                };
                                match frame {
                                    Ok(Some(frame)) => {
                                        s.safety.batch(&frame);
                                        let terminal_frame = frame.events.iter().any(|event| {
                                            matches!(event, Ok(lingxi_llm_client::protocol::StreamEvent::End { .. }))
                                        });
                                        let terminal_fallback_boundary = frame.events.iter().any(|event| {
                                            let Ok(lingxi_llm_client::protocol::StreamEvent::NativeControl {
                                                protocol: lingxi_llm_client::protocol::ProtocolFamily::AnthropicMessages,
                                                control,
                                            }) = event else {
                                                return false;
                                            };
                                            matches!(
                                                control.decode::<lingxi_llm_client::providers::anthropic::fallback_response::FallbackControl>(),
                                                Ok(lingxi_llm_client::providers::anthropic::fallback_response::FallbackControl::Boundary {
                                                    stop_reason: Some(_),
                                                    ..
                                                })
                                            )
                                        });
                                        let terminal_quote_frame =
                                            terminal_frame || terminal_fallback_boundary;
                                        let iteration_array_cleared = frame.events.iter().any(|event| {
                                            let Ok(lingxi_llm_client::protocol::StreamEvent::NativeControl {
                                                protocol: lingxi_llm_client::protocol::ProtocolFamily::AnthropicMessages,
                                                control,
                                            }) = event else {
                                                return false;
                                            };
                                            let Ok(lingxi_llm_client::providers::anthropic::fallback_response::FallbackControl::Boundary {
                                                iterations,
                                                iterations_present: true,
                                                ..
                                            }) = control.decode::<lingxi_llm_client::providers::anthropic::fallback_response::FallbackControl>() else {
                                                return false;
                                            };
                                            iterations.served_fallback_model.is_none()
                                        });
                                        if iteration_array_cleared
                                            && s.server_fallback_quote_candidate_seen
                                        {
                                            // Keep the provider-facing usage snapshot clean from
                                            // this Boundary onward; the stop-reason-bearing
                                            // Boundary decides which quote branch won.
                                            if let Err(error) =
                                                s.decoder.clear_server_fallback_cost_quote()
                                            {
                                                s.pending_service_error = Some(error);
                                                s.finished = true;
                                                continue;
                                            }
                                            s.server_fallback_quote_metadata = None;
                                        }
                                        let mut quote_observation = None;
                                        let quote = if let Some(lane) =
                                            s.server_fallback_lane.as_ref()
                                        {
                                            let fallback = s.frames.anthropic_fallback();
                                            let native_branch = fallback
                                                .and_then(|facts| facts.iterations.as_ref())
                                                .is_some_and(|iterations| {
                                                    iterations.served_fallback_model.is_some()
                                                });
                                            if terminal_quote_frame
                                                && !s.server_fallback_quote_finalized
                                                && native_branch
                                            {
                                                // A typed terminal Boundary owns the final stop
                                                // reason and iteration array. Do not let an
                                                // earlier provisional observation lock the quote.
                                                if let Some(ServerFallbackQuoteProjection {
                                                    estimate,
                                                    metadata,
                                                    summary_model,
                                                }) = frozen_server_fallback_quote(
                                                    s.pricing.as_ref(),
                                                    &s.pricing_model,
                                                    &lane.model,
                                                    fallback,
                                                    &frame.inference,
                                                ) {
                                                    s.server_fallback_quote_finalized = true;
                                                    s.server_fallback_quote_estimate =
                                                        estimate.clone();
                                                    quote_observation =
                                                        Some(HistoryEvent::CostQuoteObserved {
                                                            estimate: estimate.clone(),
                                                            native_server_fallback: true,
                                                            summary_model,
                                                        });
                                                    if let Err(error) = s
                                                        .decoder
                                                        .observe_server_fallback_cost_quote(
                                                            metadata.clone(),
                                                        )
                                                    {
                                                        s.pending_service_error = Some(error);
                                                        s.finished = true;
                                                        continue;
                                                    }
                                                    s.server_fallback_quote_metadata =
                                                        Some(metadata);
                                                    estimate
                                                } else {
                                                    None
                                                }
                                            } else if terminal_frame
                                                && !s.server_fallback_quote_finalized
                                                && s.server_fallback_quote_candidate_seen
                                            {
                                                // An explicit final `iterations: []` revokes
                                                // the earlier cNe branch. Clear its reserved
                                                // marker and use the ordinary aggregate quote.
                                                let estimate = frozen_stream_quote(
                                                    s.pricing.as_ref(),
                                                    &s.pricing_model,
                                                    &frame.usage,
                                                    &frame.inference,
                                                );
                                                s.server_fallback_quote_finalized = true;
                                                s.server_fallback_quote_estimate = estimate.clone();
                                                s.server_fallback_quote_metadata = None;
                                                if let Err(error) =
                                                    s.decoder.clear_server_fallback_cost_quote()
                                                {
                                                    s.pending_service_error = Some(error);
                                                    s.finished = true;
                                                    continue;
                                                }
                                                quote_observation =
                                                    Some(HistoryEvent::CostQuoteObserved {
                                                        estimate: estimate.clone(),
                                                        native_server_fallback: false,
                                                        summary_model: None,
                                                    });
                                                estimate
                                            } else if terminal_quote_frame
                                                && s.server_fallback_quote_finalized
                                            {
                                                s.server_fallback_quote_estimate.clone()
                                            } else if !terminal_quote_frame && !native_branch {
                                                // Keep an earlier candidate until terminal facts
                                                // confirm or revoke it. A partial usage boundary
                                                // can omit the iteration array entirely.
                                                None
                                            } else if !terminal_quote_frame && native_branch {
                                                if let Some(ServerFallbackQuoteProjection {
                                                    estimate: _,
                                                    metadata,
                                                    summary_model,
                                                }) = server_fallback_quote_candidate(
                                                    &lane.model,
                                                    fallback,
                                                ) {
                                                    s.server_fallback_quote_candidate_seen = true;
                                                    if s.server_fallback_quote_metadata.as_ref()
                                                        != Some(&metadata)
                                                    {
                                                        quote_observation =
                                                            Some(HistoryEvent::CostQuoteObserved {
                                                                estimate: None,
                                                                native_server_fallback: true,
                                                                summary_model,
                                                            });
                                                        if let Err(error) = s
                                                            .decoder
                                                            .observe_server_fallback_cost_quote(
                                                                metadata.clone(),
                                                            )
                                                        {
                                                            s.pending_service_error = Some(error);
                                                            s.finished = true;
                                                            continue;
                                                        }
                                                        s.server_fallback_quote_metadata =
                                                            Some(metadata);
                                                    }
                                                }
                                                None
                                            } else {
                                                frozen_stream_quote(
                                                    s.pricing.as_ref(),
                                                    &s.pricing_model,
                                                    &frame.usage,
                                                    &frame.inference,
                                                )
                                            }
                                        } else {
                                            frozen_stream_quote(
                                                s.pricing.as_ref(),
                                                &s.pricing_model,
                                                &frame.usage,
                                                &frame.inference,
                                            )
                                        };
                                        if let Err(error) =
                                            s.decoder.observe_model_metadata(&s.frames)
                                        {
                                            s.pending_service_error = Some(error);
                                            s.finished = true;
                                            continue;
                                        }
                                        match s.decoder.project_batch(frame) {
                                            Ok(mut events) => {
                                                attach_frozen_stream_quote(
                                                    &mut events,
                                                    quote.as_ref(),
                                                );
                                                if let Some(observation) = quote_observation {
                                                    // The physical response may still carry a
                                                    // billable quote if the host session later
                                                    // declines its controller-facing hop.
                                                    let terminal = events.iter().position(|event| {
                                                        matches!(
                                                            event,
                                                            HistoryEvent::ServerFallback { .. }
                                                                | HistoryEvent::MessageDelta { .. }
                                                                | HistoryEvent::MessageStop
                                                                | HistoryEvent::Completed { .. }
                                                        )
                                                    });
                                                    events.insert(
                                                        terminal.unwrap_or(events.len()),
                                                        observation,
                                                    );
                                                }
                                                if let Some((mut usage, completeness)) =
                                                    s.decoder.observed_usage()
                                                {
                                                    usage.cost_estimate = quote.clone();
                                                    if let Some(metadata) =
                                                        &s.server_fallback_quote_metadata
                                                    {
                                                        if let Err(error) = crate::history_projection::attach_server_fallback_cost_quote(
                                                            &mut usage.provider_metadata,
                                                            metadata.clone(),
                                                        ) {
                                                            s.pending_service_error = Some(error);
                                                            s.finished = true;
                                                            continue;
                                                        }
                                                    }
                                                    if !seed_has_usage {
                                                        s.attempt.observe(&usage, completeness);
                                                    }
                                                } else {
                                                    s.attempt.observe_events(&events);
                                                }
                                                s.queue.extend(events);
                                            }
                                            Err(e) => {
                                                s.native_thinking_resumption_refused.observe(&e);
                                                s.safety.error(&e);
                                                if let Some((mut usage, completeness)) =
                                                    s.decoder.observed_usage()
                                                {
                                                    usage.cost_estimate = quote.clone();
                                                    if let Some(metadata) =
                                                        &s.server_fallback_quote_metadata
                                                    {
                                                        if let Err(error) = crate::history_projection::attach_server_fallback_cost_quote(
                                                            &mut usage.provider_metadata,
                                                            metadata.clone(),
                                                        ) {
                                                            s.pending_service_error = Some(error);
                                                            s.finished = true;
                                                            continue;
                                                        }
                                                    }
                                                    if !seed_has_usage {
                                                        s.attempt.observe(&usage, completeness);
                                                    }
                                                }
                                                let e = s.attempt.finish().await.err().unwrap_or(e);
                                                s.finished = true;
                                                if !s.done {
                                                    s.done = true;
                                                    telemetry::emit_failed(
                                                        &s.analytics,
                                                        &s.model,
                                                        &s.request_id,
                                                        ApiService::error_kind(&e),
                                                        ApiService::status_of(&e),
                                                    )
                                                    .await;
                                                }
                                                if let Some(observation) = quote_observation {
                                                    s.pending_service_error = Some(e);
                                                    return Some((Ok(observation), s));
                                                }
                                                return Some((Err(e), s));
                                            }
                                        }
                                    }
                                    Ok(None) => {
                                        s.finished = true;
                                        // EOF may follow an End frame that already
                                        // selected native per-iteration accounting.
                                        // Preserve that quote (including None for an
                                        // incomplete native quote) instead of replacing
                                        // it with the dispatched-model aggregate price.
                                        let quote = if s.server_fallback_quote_finalized
                                            || s.server_fallback_quote_candidate_seen
                                            || s.server_fallback_quote_metadata.is_some()
                                        {
                                            s.server_fallback_quote_estimate.clone()
                                        } else {
                                            frozen_stream_quote(
                                                s.pricing.as_ref(),
                                                &s.pricing_model,
                                                &s.frames.usage_report(),
                                                &s.frames.inference_report(),
                                            )
                                        };
                                        match s.decoder.finish() {
                                            Ok(mut events) => {
                                                attach_frozen_stream_quote(
                                                    &mut events,
                                                    quote.as_ref(),
                                                );
                                                if let Some((mut usage, completeness)) =
                                                    s.decoder.observed_usage()
                                                {
                                                    usage.cost_estimate = quote.clone();
                                                    if let Some(metadata) =
                                                        &s.server_fallback_quote_metadata
                                                    {
                                                        if let Err(error) = crate::history_projection::attach_server_fallback_cost_quote(
                                                            &mut usage.provider_metadata,
                                                            metadata.clone(),
                                                        ) {
                                                            s.pending_service_error = Some(error);
                                                            s.finished = true;
                                                            continue;
                                                        }
                                                    }
                                                    s.attempt.observe(&usage, completeness);
                                                } else {
                                                    s.attempt.observe_events(&events);
                                                }
                                                s.queue.extend(events);
                                            }
                                            Err(e) => {
                                                s.native_thinking_resumption_refused.observe(&e);
                                                s.safety.error(&e);
                                                if let Some((mut usage, completeness)) =
                                                    s.decoder.observed_usage()
                                                {
                                                    usage.cost_estimate = quote.clone();
                                                    if let Some(metadata) =
                                                        &s.server_fallback_quote_metadata
                                                    {
                                                        if let Err(error) = crate::history_projection::attach_server_fallback_cost_quote(
                                                            &mut usage.provider_metadata,
                                                            metadata.clone(),
                                                        ) {
                                                            s.pending_service_error = Some(error);
                                                            s.finished = true;
                                                            continue;
                                                        }
                                                    }
                                                    s.attempt.observe(&usage, completeness);
                                                }
                                                let e = s.attempt.finish().await.err().unwrap_or(e);
                                                if !s.done {
                                                    s.done = true;
                                                    telemetry::emit_failed(
                                                        &s.analytics,
                                                        &s.model,
                                                        &s.request_id,
                                                        ApiService::error_kind(&e),
                                                        ApiService::status_of(&e),
                                                    )
                                                    .await;
                                                }
                                                return Some((Err(e), s));
                                            }
                                        }
                                    }
                                    Err(e) => {
                                        s.native_thinking_resumption_refused.observe(&e);
                                        s.safety.error(&e);
                                        if let Some((usage, completeness)) =
                                            s.decoder.observed_usage()
                                        {
                                            s.attempt.observe(&usage, completeness);
                                        }
                                        let e = s.attempt.finish().await.err().unwrap_or(e);
                                        s.finished = true;
                                        if !s.done {
                                            s.done = true;
                                            telemetry::emit_failed(
                                                &s.analytics,
                                                &s.model,
                                                &s.request_id,
                                                ApiService::error_kind(&e),
                                                ApiService::status_of(&e),
                                            )
                                            .await;
                                        }
                                        return Some((Err(e), s));
                                    }
                                }
                            }
                            }.await;
                            match result {
                                Some((item, mut state)) => {
                                    if let Some(coordinator) = state.account_coordinator.as_mut() {
                                        match &item {
                                            Ok(event) => {
                                                if matches!(
                                                    event,
                                                    HistoryEvent::ContentBlockStart { .. }
                                                        | HistoryEvent::ContentBlockDelta { .. }
                                                        | HistoryEvent::WebSearch { .. }
                                                ) {
                                                    state
                                                        .account_retry_scope
                                                        .record_account_output();
                                                }
                                                if matches!(
                                                    event,
                                                    HistoryEvent::MessageStop
                                                        | HistoryEvent::Completed { .. }
                                                ) {
                                                    coordinator.succeeded().await;
                                                }
                                            }
                                            Err(error) => {
                                                state
                                                    .account_retry_scope
                                                    .record_account_stream_error(error);
                                                let authentication_current = if matches!(
                                                    error.classification_source(),
                                                    LlmError::Authentication { .. }
                                                        | LlmError::OAuthRefreshDead
                                                ) {
                                                    match state.account_authentication.as_ref() {
                                                        Some((
                                                            runtime,
                                                            model,
                                                            profile,
                                                            rejected,
                                                            material,
                                                        )) => {
                                                            let version_current=runtime
                                                            .current_account_credential_revision(
                                                                model, profile,
                                                            )
                                                            .await
                                                            .is_ok_and(|current| {
                                                                current == *rejected
                                                            });
                                                            version_current && match material {
                                                                Some(material)=>runtime.rejected_account_credential_is_current(profile,material).await.unwrap_or(false),
                                                                None=>true,
                                                            }
                                                        }
                                                        None => true,
                                                    }
                                                } else {
                                                    true
                                                };
                                                coordinator.set_rejected_credential_revision(
                                                    state.account_authentication.as_ref().and_then(
                                                        |(_, _, _, revision, _)| *revision,
                                                    ),
                                                );
                                                let recorded = if authentication_current {
                                                    if state.account_derived_token
                                                        && matches!(
                                                            error.classification_source(),
                                                            LlmError::Authentication { .. }
                                                        )
                                                    {
                                                        coordinator.derived_token_rejected().await
                                                    } else {
                                                        coordinator
                                                            .failed_with_retry_after(
                                                                error,
                                                                state.account_retry_after,
                                                            )
                                                            .await
                                                    }
                                                } else {
                                                    false
                                                };
                                                if recorded {
                                                    state.account_retry_scope.mark_account_failed(
                                                        coordinator.last_failed_account_key(),
                                                    );
                                                }
                                            }
                                        }
                                    }
                                    Some((item, state))
                                }
                                None => None,
                            }
                        }),
                    );
                    return Ok(boxed);
                }
            }
        }
    }

    // ── Inherent streaming entry points ──────────────────────────────────────

    /// Streaming call (provider-neutral). The drive logic of the orchestrator's
    /// `StreamingApiClient::stream` and the subagent's `messages_create_stream`
    /// — `profile` is `None` for the subagent path; `effort` is `None` for the
    /// `StreamingApiClient::stream` path (leaving `req.effort` at its default).
    pub async fn stream(
        &self,
        model: &str,
        profile: Option<&str>,
        system: Option<&str>,
        messages: Vec<ConversationMessage>,
        tools: Vec<crate::ToolDeclaration>,
        effort: Option<serde_json::Value>,
        speed: Option<String>,
    ) -> Result<BoxStream<'static, Result<HistoryEvent, LlmError>>, LlmError> {
        let system = custom_system_prompt(system);
        let mut req = self.build_main_request(
            model,
            profile,
            system.as_ref(),
            messages,
            tools,
            true,
            None,
            false,
            PromptCacheQuerySource::Unspecified,
            None,
            &[],
            &std::collections::HashSet::new(),
            &std::collections::HashMap::new(),
        )?;
        req.set_effort(effort)?;
        // (fast mode) `Some("fast")` from the main loop lights the fast-mode
        // beta via `beta_context`; `None` keeps the body byte-identical.
        req.set_speed(speed)?;
        self.drive_stream(req).await
    }

    /// Structured-output streaming call (provider-neutral). The drive logic of
    /// the subagent's `messages_create_stream_forced`: build the request, attach
    /// `effort`, and force `tool_choice` to the named tool so the model must emit
    /// a matching structured call.
    pub async fn stream_forced(
        &self,
        model: &str,
        profile: Option<&str>,
        system: Option<&str>,
        messages: Vec<ConversationMessage>,
        tools: Vec<crate::ToolDeclaration>,
        forced_tool: Option<&str>,
        effort: Option<serde_json::Value>,
    ) -> Result<BoxStream<'static, Result<HistoryEvent, LlmError>>, LlmError> {
        let system = custom_system_prompt(system);
        let mut req = self.build_request(
            model,
            profile,
            system.as_ref(),
            messages,
            tools,
            true,
            None,
            false,
            PromptCacheQuerySource::Subagent,
        )?;
        req.set_effort(effort)?;
        if let Some(name) = forced_tool {
            req.set_tool_choice(Some(crate::ToolChoice::Tool {
                name: name.to_string(),
            }));
        }
        self.drive_stream(req).await
    }

    /// Like [`Self::stream`], but ALSO threads a per-turn output-token ceiling
    /// and a COGS query-source label onto request execution metadata (the agent
    /// crate's `SubagentApiCallOpts` seam — Fusion panels and other opts-aware
    /// subagent callers). The cache policy receives the typed subagent role,
    /// never the COGS label. `max_tokens: None` and `query_source_label: None` keep the
    /// body byte-identical to [`Self::stream`] (auto-computed ceiling, no
    /// label).
    #[allow(clippy::too_many_arguments)]
    pub async fn stream_with_opts(
        &self,
        model: &str,
        profile: Option<&str>,
        system: Option<&str>,
        messages: Vec<ConversationMessage>,
        tools: Vec<crate::ToolDeclaration>,
        effort: Option<serde_json::Value>,
        max_tokens: Option<u32>,
        query_source_label: Option<&str>,
    ) -> Result<BoxStream<'static, Result<HistoryEvent, LlmError>>, LlmError> {
        let system = custom_system_prompt(system);
        let mut req = self.build_request(
            model,
            profile,
            system.as_ref(),
            messages,
            tools,
            true,
            max_tokens,
            false,
            PromptCacheQuerySource::Subagent,
        )?;
        req.set_effort(effort)?;
        req.execution.query_source = query_source_label.map(str::to_string);
        self.drive_stream(req).await
    }

    /// Like [`Self::stream_forced`], with the same per-turn output-token
    /// ceiling + COGS query-source label as [`Self::stream_with_opts`].
    #[allow(clippy::too_many_arguments)]
    pub async fn stream_forced_with_opts(
        &self,
        model: &str,
        profile: Option<&str>,
        system: Option<&str>,
        messages: Vec<ConversationMessage>,
        tools: Vec<crate::ToolDeclaration>,
        forced_tool: Option<&str>,
        effort: Option<serde_json::Value>,
        max_tokens: Option<u32>,
        query_source_label: Option<&str>,
    ) -> Result<BoxStream<'static, Result<HistoryEvent, LlmError>>, LlmError> {
        let system = custom_system_prompt(system);
        let mut req = self.build_request(
            model,
            profile,
            system.as_ref(),
            messages,
            tools,
            true,
            max_tokens,
            false,
            PromptCacheQuerySource::Subagent,
        )?;
        req.set_effort(effort)?;
        if let Some(name) = forced_tool {
            req.set_tool_choice(Some(crate::ToolChoice::Tool {
                name: name.to_string(),
            }));
        }
        req.execution.query_source = query_source_label.map(str::to_string);
        self.drive_stream(req).await
    }

    /// Structured-output streaming call constrained by a JSON SCHEMA rather
    /// than by a forced tool.
    ///
    /// This is claude-code's `sideQuery` shape: the model is told to emit a
    /// document matching `schema`, which on Anthropic rides the
    /// `structured-outputs` beta (`output_config`) and on OpenAI the stable
    /// `response_format` key. Both encodings live in their provider codecs.
    ///
    /// # Errors
    /// Propagates request-building and transport errors, including a provider
    /// whose codec has no encoding for structured output.
    pub async fn stream_json_schema(
        &self,
        model: &str,
        profile: Option<&str>,
        system: Option<&str>,
        messages: Vec<ConversationMessage>,
        schema: serde_json::Value,
        max_tokens: Option<u32>,
        effort: Option<serde_json::Value>,
    ) -> Result<BoxStream<'static, Result<HistoryEvent, LlmError>>, LlmError> {
        let system = custom_system_prompt(system);
        let mut req = self.build_request(
            model,
            profile,
            system.as_ref(),
            messages,
            Vec::new(),
            true,
            max_tokens,
            false,
            PromptCacheQuerySource::Unspecified,
        )?;
        // JSON-schema side queries are independent structured-output requests,
        // not forced-tool calls. A parent `--json-schema` turn may have set a
        // session-level `forced_tool_choice`; do not send that choice with the
        // empty tool list used by this request.
        req.input.tool_choice = lingxi_llm_client::protocol::ToolChoice::Auto;
        req.execution.anthropic_request_kind = lingxi_llm_client::providers::anthropic::request_policy::AnthropicRequestKind::SideQuery;
        req.set_effort(effort)?;
        req.input.output_format = lingxi_llm_client::protocol::OutputFormat::JsonSchema {
            name: "response".into(),
            schema: lingxi_llm_client::protocol::JsonPayload::from_generated_value(&schema)
                .map_err(|error| LlmError::InvalidRequest {
                    message: format!("JSON schema could not be encoded as source: {error}"),
                })?,
            strict: true,
        };
        self.drive_stream(req).await
    }

    /// [`Self::stream_json_schema`] with explicit thinking and temperature
    /// semantics (F003 round 2), mirroring
    /// [`Self::messages_create_side_query_stream_with_thinking`].
    ///
    /// Plain `stream_json_schema` never touches `req.reasoning` or
    /// `req.input.temperature` at all — it just inherits whatever `build_request`
    /// already derives from the LIVE session thinking config. That is
    /// correct for a caller (like the auto-mode propose query) that wants to
    /// inherit the session's thinking decision untouched. It is wrong for a
    /// caller that wants a specific temperature contract (e.g. the fusion
    /// analyst's `temperature: 0.0`): `build_request` defaults session
    /// thinking to `Adaptive` (ON), so setting a bare temperature override on
    /// top of that inherited config could emit BOTH a `thinking` block and a
    /// non-1.0 `temperature` — a pairing every provider that supports
    /// extended thinking rejects.
    ///
    /// Use this method whenever the caller has an opinion about `thinking`
    /// (including "none at all" — pass `None`, which clears any
    /// session-derived reasoning, exactly like the `sidequery` crate's
    /// `SideQueryRequest.thinking: None` convention) and/or a specific
    /// `temperature` contract, rather than raw `stream_json_schema`.
    #[allow(clippy::too_many_arguments)]
    pub async fn stream_json_schema_with_thinking(
        &self,
        model: &str,
        profile: Option<&str>,
        system: Option<&lingxi_core::types::utf16_json::Utf16JsonProjection>,
        system_input: Option<
            &lingxi_llm_client::providers::anthropic::system_prompt::SystemPromptInput,
        >,
        messages: Vec<ConversationMessage>,
        schema: serde_json::Value,
        max_tokens: Option<u32>,
        effort: Option<serde_json::Value>,
        thinking: Option<crate::model::thinking::ThinkingConfig>,
        temperature: Option<f32>,
        query_source: Option<&str>,
    ) -> Result<BoxStream<'static, Result<HistoryEvent, LlmError>>, LlmError> {
        let req = self.build_json_schema_request_with_thinking(
            model,
            profile,
            system,
            system_input,
            messages,
            schema,
            max_tokens,
            effort,
            thinking,
            temperature,
            query_source,
        )?;
        self.drive_stream(req).await
    }

    fn native_media_limits_for_request(
        &self,
        model: &str,
        profile: Option<&str>,
        protocol: crate::ProtocolFamily,
    ) -> Option<NativeMediaLimits> {
        let route = self.client().resolve_media_route(model, profile).ok()?.main;
        if !is_native_main_anthropic_route(&route.provider_id, protocol) {
            return None;
        }
        let constrained_endpoint = match route.provider_id {
            crate::ProviderId::AnthropicFirstParty => self
                .client()
                .prompt_cache_profile(model, Some(&route.profile_name))
                .is_some_and(|profile| {
                    native_tbc_first_party_tf(Some(std::ffi::OsStr::new(&profile.base_url)))
                }),
            crate::ProviderId::BedrockClaude => {
                std::env::var_os("ANTHROPIC_AWS_BASE_URL").is_none()
            }
            _ => false,
        };
        let context_1m_disabled = std::env::var_os("CLAUDE_CODE_DISABLE_1M_CONTEXT")
            .is_some_and(|value| !value.is_empty());
        let context_1m_beta = self
            .custom_cli_betas
            .iter()
            .any(|beta| beta == crate::model::betas::CONTEXT_1M);
        let native_model = if model.to_ascii_lowercase().contains("[1m]") {
            model
        } else {
            &route.request_model
        };
        Some(NativeMediaLimits::for_model(
            native_model,
            context_1m_disabled,
            context_1m_beta,
            constrained_endpoint,
        ))
    }

    fn build_main_request(
        &self,
        model: &str,
        profile: Option<&str>,
        system: Option<&lingxi_llm_client::providers::anthropic::system_prompt::SystemPromptInput>,
        msgs: Vec<ConversationMessage>,
        tools: Vec<crate::ToolDeclaration>,
        stream: bool,
        max_tokens: Option<u32>,
        skip_global_cache_for_system_prompt: bool,
        query_source: PromptCacheQuerySource<'_>,
        main_thinking_config: Option<crate::model::thinking::ThinkingConfig>,
        tool_result_reminder_suffixes: &[crate::convert::AnthropicToolResultReminderSuffix],
        typed_attachment_ids: &std::collections::HashSet<lingxi_core::types::MessageId>,
        task_deliveries: &std::collections::HashMap<
            lingxi_core::types::MessageId,
            lingxi_core::host::task_delivery::TaskDeliveryRequest,
        >,
    ) -> Result<LlmRequest, LlmError> {
        // Native Ovn normalizes and pairs tools before Kvn applies the media
        // count/byte budgets. Other providers retain their existing cap policy.
        // Session-scoped tool-search gate (Claude Code `$U()`), published by the
        // orchestrator. NOT inferred from whether THIS request's toolset carries
        // a `ToolSearch` declaration: `$U()` reads only the session mode +
        // provider, and the branch site `if(!$U())W=j6s(W);else W=xPy(W,a)` runs
        // for main-loop AND side-query requests alike. A side query assembled
        // with an empty toolset (compaction summarizer, recap) in a
        // tool-search-enabled session must therefore still take the ENABLED
        // branch — emitting "[…tools no longer available]" rather than the
        // disabled branch's "[…tool search not enabled]". The request's `tools`
        // remain the availability set (`a`) below.
        // Capture base and nullable max-token overlay at logical request build
        // entry. Retry preparation may be repeated, but a live settings change
        // during the call cannot change this request's session policy.
        let mut request_thinking_state = self.thinking_state();
        if let Some(thinking) = main_thinking_config {
            request_thinking_state.set_base(thinking);
        }

        let mut msgs = msgs;
        let family = self
            .client()
            .protocol_for_model(model, profile)
            .ok()
            .unwrap_or(lingxi_llm_client::protocol::ProtocolFamily::AnthropicMessages);
        apply_anthropic_tool_result_reminder_suffixes(
            family,
            &mut msgs,
            tool_result_reminder_suffixes,
        );
        let context_measurement = crate::context_usage::measurement(model, profile, &msgs);
        let context_history = crate::context_usage::HistoryPrefix::new(&msgs);
        let native_system_prefix = self
            .native_system_prefix
            .as_ref()
            .filter(|_| self.native_api_system_route(model, profile))
            .map(|prefix| {
                (
                    prefix.clone(),
                    native_prompt_attribution(&msgs, self.ua.workload.clone()),
                )
            });
        let thinking_source_message_ids: Vec<_> = msgs
            .iter()
            .filter_map(|message| {
                if let ConversationMessage::Assistant { id, content, .. } = message {
                    content
                        .iter()
                        .any(|block| {
                            matches!(
                                block,
                                lingxi_core::types::ContentBlock::Thinking { .. }
                                    | lingxi_core::types::ContentBlock::RedactedThinking { .. }
                            )
                        })
                        .then_some(*id)
                } else {
                    None
                }
            })
            .collect();
        let thinking_recovery_scope = self.thinking_recovery_scope();
        thinking_recovery_scope.capture(&thinking_source_message_ids);
        if !crate::model::thinking_signature::thinking_must_round_trip(model, profile) {
            crate::model::thinking_signature::strip_marked_conversation_thinking(
                &mut msgs,
                &thinking_recovery_scope.messages(),
            );
        }
        let source_thinking_messages =
            crate::prefix_lock_recovery::capture_source_thinking_messages(&msgs);
        if !self.native_api_system_route(model, profile) {
            for message in &mut msgs {
                if let ConversationMessage::User {
                    api_message_override,
                    ..
                } = message
                {
                    *api_message_override = None;
                }
            }
        }
        let mut per_message_effort = false;
        if self.native_per_turn_effort_route(model, profile) {
            let mut admitted = LlmRequest::new(model);
            admitted.profile = profile.map(str::to_owned);
            admitted.execution.resolve_native_effort = true;
            admitted.execution.native_anthropic_base_url_fingerprint =
                self.native_anthropic_endpoint_fingerprint(model, profile);
            self.refresh_effort_settings(&mut admitted)?;
            if let Ok(effort) = MOD_REQUEST_EFFORT.try_with(Clone::clone) {
                admitted.set_effort(Some(effort))?;
            }
            if let Some(effort) = self
                .client()
                .native_per_turn_effort_policy(&admitted)?
                .filter(|policy| policy.supported)
                .and_then(|policy| policy.value)
            {
                let effort = lingxi_core::types::utf16_json::Utf16JsonProjection::parse(
                    effort.as_json_source(),
                )
                .map_err(|error| LlmError::InvalidRequest {
                    message: format!("resolved per-turn effort is invalid JSON source: {error}"),
                })?;
                if effort.string_units("").is_none() {
                    return Err(LlmError::InvalidRequest {
                        message: "resolved per-turn effort must be a JSON string".into(),
                    });
                }
                per_message_effort = true;
                msgs = lingxi_core::types::project_per_turn_effort(msgs, &effort);
            }
        }
        if !per_message_effort {
            msgs.retain_mut(|message| {
                if let ConversationMessage::System {
                    api_system: Some(payload),
                    ..
                } = message
                {
                    payload.output_config = None;
                    return !payload.content.is_empty();
                }
                if let ConversationMessage::User {
                    api_message_override: Some(payload),
                    ..
                } = message
                {
                    payload.output_config = None;
                }
                true
            });
        }
        let local_tool_search_history = crate::local_tool_search::capture_history(&mut msgs)?;
        let tool_search_enabled = self
            .tool_search_enabled
            .load(std::sync::atomic::Ordering::Relaxed);
        let available_tool_names: std::collections::HashSet<String> =
            tools.iter().map(|tool| tool.name.clone()).collect();
        let native_media_limits = self.native_media_limits_for_request(model, profile, family);
        let messages = ConversationMessagesWithSources::new(msgs);
        let messages = if native_media_limits.is_some() {
            messages
        } else {
            strip_excess_media_with_sources(messages, MAX_MEDIA_PER_REQUEST)
        };
        let messages = ensure_tool_result_pairing_with_sources(
            normalize_messages_for_api_with_tool_search_and_sources(
                messages,
                typed_attachment_ids,
                task_deliveries,
                tool_search_enabled,
                Some(&available_tool_names),
            ),
        );
        let messages = if let Some(limits) = native_media_limits {
            strip_native_media_with_sources(messages, limits)
        } else {
            messages
        };
        let request_message_source_ids = messages.contributing_message_ids();
        let request_message_source_indices = messages
            .block_sources
            .iter()
            .enumerate()
            .flat_map(|(index, blocks)| blocks.iter().flatten().map(move |id| (*id, index)))
            .collect();
        let mut request_content_source_ids = messages.block_sources.clone();
        let mut messages = to_llm_messages(messages.messages)?;
        if request_content_source_ids.len() != messages.len() {
            request_content_source_ids.clear();
        } else {
            for (sources, message) in request_content_source_ids.iter_mut().zip(&messages) {
                if sources.len() != message.content.len() {
                    sources.clear();
                    sources.resize_with(message.content.len(), Default::default);
                }
            }
        }
        let mut req = LlmRequest::new(model);
        req.execution.local_tool_search_history =
            tool_search_enabled.then(|| Arc::new(local_tool_search_history));
        req.execution.isolated_query = crate::computer::uses_auxiliary_history_projection();
        if let Some(thinking) = main_thinking_config {
            req.execution.native_thinking_request_type_disabled =
                crate::model::thinking_binding_controls::native_request_type_disabled(thinking);
            req.execution.native_thinking_mechanically_disabled = Some(false);
        }
        req.execution.native_thinking_state_snapshot = Some(request_thinking_state);
        req.execution.native_anthropic_base_url_fingerprint =
            self.native_anthropic_endpoint_fingerprint(model, profile);
        req.execution.request_message_source_ids = request_message_source_ids;
        req.execution.request_message_source_indices = request_message_source_indices;
        req.execution.refusal_fallback_context =
            lingxi_core::host::refusal_driver::current_fallback_target();
        if let Some(p) = profile {
            req = req.with_profile(p);
        }

        use lingxi_llm_client::providers::anthropic::system_prompt as prompt_cache;
        let host_cache_ttl_settings = self
            .prompt_cache_ttl_settings_source
            .as_ref()
            .map(|source| source())
            .transpose()?
            .unwrap_or_default();
        let cache_policy = prompt_cache::CachePolicy::from_process(
            lingxi_core::host::compliance_taints::is_tainted("hipaa"),
            agent_prompt_cache_ttl_override(),
            skip_global_cache_for_system_prompt,
            query_source,
            sdk_prompt_cache_ttl_settings(host_cache_ttl_settings),
            self.prompt_cache_ttl_inputs(),
        );
        let enable_caching = prompt_cache::prompt_caching_enabled(model, family);
        let prompt_cache_overage = self.prompt_cache_overage.clone();
        let prompt_cache_epoch = prompt_cache_overage.clone();
        req.execution.prompt_cache = Some(crate::PromptCacheRequestContext {
            system: system.cloned(),
            native_system_prefix,
            policy: cache_policy,
            current_account_epoch: Arc::new(move || prompt_cache_epoch.account_epoch()),
            native_bare_mode: native_prompt_cache_bare_mode(),
            native_unix_socket: native_anthropic_unix_socket_enabled(),
            overage_for_scope: Arc::new(move |scope, account_epoch| {
                prompt_cache_overage.is_using_overage(scope, account_epoch)
            }),
            pending_overage: Arc::new(Mutex::new(None)),
        });
        req.execution.thinking_source_message_ids = thinking_source_message_ids;
        req.execution.source_thinking_messages = source_thinking_messages;
        req.execution.thinking_recovery_scope = Some(thinking_recovery_scope);

        // 1P experimental cache-editing pass (claude.ts addCacheBreakpoints,
        // 3108-3208). Gated behind `useCachedMC` (`should_use_cache_editing`):
        // when OFF (the default), this is a no-op and the request is
        // byte-identical to the pre-feature path. When ARMED it (a) re-inserts
        // previously-pinned cache_edits at their original positions, (b) inserts
        // the new cache_edits into the last user message, and (c) stamps
        // `cache_reference` onto every tool_result strictly before the last
        // cache_control marker — all with cross-block delete-ref dedup.
        if self.should_use_cache_editing() {
            apply_cache_editing(
                &mut messages,
                enable_caching,
                &self.cache_editing_inputs.new_edits,
                &self.cache_editing_inputs.pinned,
            );
        }

        if request_content_source_ids.len() == messages.len() {
            for (sources, message) in request_content_source_ids.iter_mut().zip(&messages) {
                if sources.len() < message.content.len() {
                    sources.resize_with(message.content.len(), Default::default);
                } else if sources.len() > message.content.len() {
                    sources.clear();
                    sources.resize_with(message.content.len(), Default::default);
                }
            }
        }

        let cache_enabled = !crate::computer::uses_auxiliary_history_projection()
            && matches!(query_source, PromptCacheQuerySource::Named(source)
                if query_source_category(Some(source)) == Some(QuerySourceCategory::Main));
        let mut projection_cache = cache_enabled.then(|| {
            self.history_projection_cache
                .lock()
                .expect("history projection cache")
        });
        let projection_started = Instant::now();
        let (input, overrides, request_content_source_ids) =
            crate::convert::input_projection::history_input_with_cached_sources(
                model,
                &messages,
                &request_content_source_ids,
                &[],
                &tools,
                family,
                projection_cache.as_deref_mut(),
            )?;
        if let Some(cache) = &projection_cache {
            tracing::debug!(target: "llm_runtime::history_cache", messages = messages.len(), hits = cache.hits,
                misses = cache.misses, retained_bytes = cache.retained_bytes(),
                projection_us = projection_started.elapsed().as_micros() as u64);
        }
        drop(projection_cache);
        req.input = input;
        req.execution.request_content_source_ids = request_content_source_ids;
        req.execution.input_protocol = Some(family);
        req.execution.prompt_projection_profile =
            self.client().prompt_cache_profile(model, profile);
        req.execution.message_json_string_overrides = overrides;
        crate::computer::apply_request_projection(&mut req)?;
        // No tool-array breakpoint (matches TS baseline).
        // Forced tool choice (e.g. `--json-schema` → `StructuredOutput`). Unset
        // for every normal turn, so the request carries no `tool_choice` and the
        // model chooses freely — byte-identical to the pre-feature request.
        if let Some(choice) = &self.forced_tool_choice {
            req.set_tool_choice(Some(choice.clone()));
        }
        if req.input.model.contains("deepseek") || req.profile.as_deref() == Some("deepseek") {
            tracing::debug!(
                event = "build_request",
                model = %req.input.model,
                profile = req.profile.as_deref().unwrap_or("<none>"),
                messages = messages.len(),
                tools = req.input.tools.len(),
                forced_tool_choice = self.forced_tool_choice.is_some(),
                active_tool_choice = ?req.input.tool_choice,
                stream = req.stream,
            );
        }
        req.stream = stream;

        // Keep the logical request's explicit/automatic intent. The SDK
        // resolves the effective budget on every selected connection before
        // validation/encoding; None uses the provider default where optional.
        let env_budget = std::env::var("LINGXI_MAX_OUTPUT_TOKENS")
            .ok()
            .and_then(|raw| {
                let value = lingxi_core::host::env::parse_int_env(&raw);
                (!value.is_nan() && value > 0.0).then(|| value.min(u32::MAX as f64) as u32)
            });
        req.input.max_tokens = max_tokens.or(env_budget);

        // thinking (DIV-1) + temperature (DIV-4), mirroring claude.ts:1596-1630
        // and claude.ts:1693. Computed AFTER max_tokens is known (the fixed-
        // budget cap clamps to max_tokens-1).
        {
            use crate::model::thinking::{model_sends_temperature, session_thinking_active};

            let thinking = self.main_request_thinking_config(
                model,
                profile,
                query_source,
                request_thinking_state,
            )?;
            if self.native_api_system_route(model, profile) {
                req.execution.resolve_native_effort = true;
                req.execution.anthropic_context_management = Some(
                    lingxi_llm_client::providers::anthropic::request_policy::AnthropicContextManagement {
                        has_thinking: !matches!(thinking, crate::model::thinking::ThinkingConfig::Disabled)
                            && !crate::model::thinking::is_thinking_env_disabled("LINGXI_DISABLE_THINKING"),
                        tool_clearing: None,
                    },
                );
                req.execution.native_thinking_display = self.native_thinking_display.clone();
            }
            let has_thinking = session_thinking_active(thinking);
            req.execution.automatic_thinking_budget =
                matches!(thinking, crate::model::thinking::ThinkingConfig::Adaptive);

            // SDK preparation binds automatic manual thinking to each
            // attempt's selected route and effective output ceiling. Keep the
            // logical request independent of the first connection's default.
            req.set_reasoning(crate::model::thinking::reasoning_for_request(
                thinking,
                model,
                if req.execution.automatic_thinking_budget {
                    None
                } else {
                    req.input.max_tokens
                },
            ));
            if matches!(thinking, crate::model::thinking::ThinkingConfig::Disabled)
                && !self.native_api_system_route(model, profile)
            {
                // Non-native codecs distinguish explicit Off from an omitted
                // mode, which means the provider's default reasoning policy.
                req.input.thinking = Some(lingxi_llm_client::protocol::ThinkingConfig {
                    mode: Some(lingxi_llm_client::protocol::ThinkingMode::Disabled),
                    ..Default::default()
                });
            }

            // temperature:1 ONLY when thinking is disabled AND the model is in the
            // `rhn` temperature-gate set (binary @205866168:
            // `!xs && rhn(u) ? temperatureOverride ?? 1 : void 0`). The default
            // opus-4-8 (and 4-7/fable-5/mythos-5/unknowns) are NOT in `rhn` → the
            // field is omitted. The Anthropic codec emits temperature on Some only.
            req.input.temperature = if !has_thinking
                && !matches!(thinking, crate::model::thinking::ThinkingConfig::Automatic)
                && model_sends_temperature(model)
            {
                Some(1.0)
            } else {
                None
            };
        }

        // metadata.user_id (DIV-2): claude-code always sends it. `None` (no
        // identity wired) omits the object — byte-identical to the prior request.
        req.input.metadata = if let Some(metadata) = self.request_metadata.as_ref() {
            lingxi_llm_client::protocol::JsonPayload::parse("{}")
                .expect("empty object is valid JSON")
                .with_object_field(
                    "user_id",
                    &lingxi_llm_client::protocol::JsonPayload::string(&metadata.user_id),
                )
                .map_err(crate::upstream::error)?
        } else {
            lingxi_llm_client::protocol::JsonPayload::parse("null").expect("null is valid JSON")
        };

        if let Ok(effort) = MOD_REQUEST_EFFORT.try_with(Clone::clone) {
            req.set_effort(Some(effort))?;
        }
        crate::anthropic_extra_body::capture(&mut req)?;
        req.execution.context_usage_binding = context_history.clone().map(|history| {
            crate::context_usage::ContextUsageBinding::new(history, context_measurement.clone())
        });
        req.execution.context_usage_prefix = context_history
            .and_then(|history| crate::context_usage::ContextUsagePrefix::new(&req, history));
        req.execution.context_usage_estimate =
            context_measurement.and_then(|measurement| measurement.bind(&req));
        Ok(req)
    }

    /// Use the ordinary streaming driver, admitting output only after its full
    /// assistant response completes. Native computer callers share the normal
    /// completed-response dispatcher and never act on partial stream blocks.
    pub async fn messages_create_buffered_stream(
        &self,
        request: MessagesCreateRequest,
    ) -> Result<HistoryResponse, LlmError> {
        let (req, _retry) = self.build_main_message_request(request, true)?;
        let stream = self.drive_stream(req).await?;
        crate::stream_accumulator::accumulate_stream_salvaging(stream)
            .await
            .map_err(|(_, error)| error)
    }

    fn build_main_message_request(
        &self,
        request: MessagesCreateRequest,
        stream: bool,
    ) -> Result<(LlmRequest, NonStreamingRetryOptions), LlmError> {
        let MessagesCreateRequest {
            model,
            profile,
            system,
            messages,
            tools,
            opts,
        } = request;
        let mut req = self.build_main_request(
            &model,
            profile.as_deref(),
            system.as_ref(),
            messages,
            tools,
            stream,
            opts.max_output_tokens,
            opts.skip_global_cache_for_system_prompt,
            prompt_cache_query_source(opts.query_source.as_deref()),
            None,
            &opts.tool_result_reminder_suffixes,
            &opts.typed_attachment_ids,
            &opts.task_deliveries,
        )?;
        req.execution.scalar_user_content_ids = opts.scalar_user_content_ids;
        req.input.controls.anthropic.context_hint = opts
            .context_hint
            .as_ref()
            .map(lingxi_llm_client::protocol::JsonPayload::from_generated_value)
            .transpose()
            .map_err(|error| LlmError::InvalidRequest {
                message: format!("context hint could not be encoded as source: {error}"),
            })?;
        req.input.model_source = opts
            .model_source
            .as_ref()
            .map(|source| {
                let units = source
                    .string_units("")
                    .ok_or_else(|| LlmError::InvalidRequest {
                        message: "model source must be a JSON string projection".into(),
                    })?;
                Ok::<_, LlmError>(
                    lingxi_llm_client::protocol::JsonPayload::string_from_utf16_code_units(&units),
                )
            })
            .transpose()?;
        req.execution.context_hint_beta = opts.context_hint_beta;
        req.set_effort(opts.effort)?;
        req.execution.model_attempt = opts.model_attempt;
        req.execution
            .set_request_dispatch_admission(opts.request_dispatch_admission);
        req.execution.request_dispatch_observer = opts.request_dispatch_observer;
        req.execution.native_anthropic_request_context = opts.native_anthropic_request_context;
        req.execution.query_source = opts.query_source;
        req.execution.failed_stream_outlasted_timeout = opts.failed_stream_outlasted_timeout;
        req.execution.stream_fallback = opts.initial_consecutive_overloaded.is_some();
        Ok((
            req,
            NonStreamingRetryOptions {
                initial_consecutive_overloaded: opts.initial_consecutive_overloaded,
                fallback: opts.fallback,
            },
        ))
    }

    /// Build a scheduled main turn with its own reasoning policy. The turn
    /// retains its computer scope even though scheduled wire policy is auxiliary.
    pub fn build_scheduled_request(
        &self,
        request: MessagesCreateRequest,
        thinking: crate::model::thinking::ThinkingConfig,
        effort: Option<serde_json::Value>,
    ) -> Result<LlmRequest, LlmError> {
        let model = request.model.clone();
        let (mut req, _) =
            crate::thinking_scope::isolated(|| self.build_main_message_request(request, false))?;
        // Scheduled turns provide a separate thinking config and use the
        // Auxiliary request path; do not retain the StandardMain-only Native
        // type/mechanical sidecars from the shared message builder.
        req.execution.native_thinking_request_type_disabled = None;
        req.execution.native_thinking_mechanically_disabled = None;
        if MOD_REQUEST_EFFORT.try_with(|_| ()).is_ok() {
            if let Some(thinking) = req.input.thinking.as_mut() {
                thinking.effort = None;
            }
        }
        req.set_tool_choice(None);
        req.execution.capture_retry_count = true;
        req.execution.anthropic_request_kind = lingxi_llm_client::providers::anthropic::request_policy::AnthropicRequestKind::SideQuery;
        self.apply_side_query_thinking(&mut req, &model, Some(thinking), None);
        req.set_effort(effort)?;
        crate::anthropic_extra_body::capture(&mut req)?;
        Ok(req)
    }

    /// Stream the current host-owned Native source vector without flattening
    /// marker elements or section boundaries in the orchestrator.
    /// The sanitized Native query source selects the SDK's main/subagent TTL
    /// environment branch before provider serialization.
    pub async fn stream_with_system_prompt(
        &self,
        model: &str,
        profile: Option<&str>,
        system: Option<&lingxi_llm_client::providers::anthropic::system_prompt::SystemPromptInput>,
        messages: Vec<ConversationMessage>,
        tools: Vec<crate::ToolDeclaration>,
        max_tokens: Option<u32>,
        effort: Option<serde_json::Value>,
        speed: Option<String>,
        skip_global_cache_for_system_prompt: bool,
        query_source: Option<&str>,
        request_dispatch_admission: Option<crate::RequestDispatchAdmission>,
        tool_result_reminder_suffixes: Vec<crate::convert::AnthropicToolResultReminderSuffix>,
        request_dispatch_observer: Option<crate::RequestDispatchObserver>,
        native_anthropic_request_context: Option<lingxi_llm_client::NativeAnthropicRequestContext>,
        typed_attachment_ids: std::collections::HashSet<lingxi_core::types::MessageId>,
        task_deliveries: std::collections::HashMap<
            lingxi_core::types::MessageId,
            lingxi_core::host::task_delivery::TaskDeliveryRequest,
        >,
        model_source: Option<lingxi_core::types::utf16_json::Utf16JsonProjection>,
        scalar_user_content_ids: std::collections::HashSet<lingxi_core::types::MessageId>,
    ) -> Result<BoxStream<'static, Result<HistoryEvent, LlmError>>, LlmError> {
        let mut req = self.build_main_request(
            model,
            profile,
            system,
            messages,
            tools,
            true,
            max_tokens,
            skip_global_cache_for_system_prompt,
            prompt_cache_query_source(query_source),
            None,
            &tool_result_reminder_suffixes,
            &typed_attachment_ids,
            &task_deliveries,
        )?;
        req.execution.scalar_user_content_ids = scalar_user_content_ids;
        req.input.model_source = model_source
            .as_ref()
            .map(|source| {
                let units = source
                    .string_units("")
                    .ok_or_else(|| LlmError::InvalidRequest {
                        message: "model source must be a JSON string projection".into(),
                    })?;
                Ok::<_, LlmError>(
                    lingxi_llm_client::protocol::JsonPayload::string_from_utf16_code_units(&units),
                )
            })
            .transpose()?;
        req.set_effort(effort)?;
        req.set_speed(speed)?;
        req.execution.query_source = query_source.map(str::to_owned);
        req.execution
            .set_request_dispatch_admission(request_dispatch_admission);
        req.execution.request_dispatch_observer = request_dispatch_observer;
        req.execution.native_anthropic_request_context = native_anthropic_request_context;
        self.drive_stream(req).await
    }
}

// ── Media capping (stripExcessMediaItems) ─────────────────────────────────────

/// Maximum media items (images + documents) the API accepts per request.
/// Above this we trim oldest-first. Mirrors TS `API_MAX_MEDIA_PER_REQUEST`
/// (apiLimits.ts:94).
const MAX_MEDIA_PER_REQUEST: usize = 100;

/// (cc 2.1.219) `S8s` — the dispatch-routing opt-in header name.
/// (cc 2.1.219) `Vtp` — the dispatch-routing opt-in header value.
/// `T1e`'s allow-list — the only host `Yd()` accepts as first-party.
const FIRST_PARTY_API_HOST: &str = "api.anthropic.com";

/// True when a nested `tool_result.content` block (a raw JSON value, e.g. an MCP
/// image/resource result) is a media item — `type === "image" || "document"`,
/// matching claude-code `isMedia` (`claude.ts:943`).
fn is_media_value(v: lingxi_core::types::utf16_json::JsonValueView<'_>) -> bool {
    is_nested_media_value(v)
}

fn nested_media_count(blocks: &lingxi_core::types::utf16_json::Utf16JsonProjection) -> usize {
    let Some(values) = blocks.at_pointer("") else {
        return 0;
    };
    let Some(length) = values.array_len() else {
        return 0;
    };
    (0..length)
        .filter(|index| values.get_index(*index).is_some_and(is_media_value))
        .count()
}

fn strip_nested_media(
    blocks: &mut lingxi_core::types::utf16_json::Utf16JsonProjection,
    to_remove: &mut usize,
) {
    let Some(length) = blocks.array_len("") else {
        return;
    };
    if *to_remove == 0 {
        return;
    }
    let mut retained = Vec::with_capacity(length);
    for index in 0..length {
        let item = blocks
            .subprojection(&format!("/{index}"))
            .expect("content-block array item is a valid JSON subtree");
        if *to_remove > 0 && item.at_pointer("").is_some_and(is_media_value) {
            *to_remove -= 1;
        } else {
            retained.push(item);
        }
    }
    if retained.len() != length {
        *blocks = lingxi_core::types::utf16_json::Utf16JsonProjection::array(retained)
            .expect("retained content-block items form a valid JSON array");
    }
}

/// Count media (image/document) content blocks across all messages, INCLUDING
/// media NESTED inside `tool_result.content` (the `content_blocks` array MCP
/// image/resource results populate). 1:1 with claude-code `stripExcessMediaItems`
/// counting (`claude.ts:961-971`) — top-level media that ignored the nested
/// channel let an MCP-image-heavy transcript silently exceed the API media cap.
fn count_media(msgs: &[ConversationMessage]) -> usize {
    msgs.iter()
        .map(|m| match m {
            ConversationMessage::User { content, .. }
            | ConversationMessage::Assistant { content, .. } => content
                .iter()
                .map(|b| match b {
                    ContentBlock::Image { .. } | ContentBlock::Document { .. } => 1,
                    ContentBlock::ToolResult {
                        content_blocks: Some(blocks),
                        ..
                    } => nested_media_count(blocks),
                    _ => 0,
                })
                .sum::<usize>(),
            ConversationMessage::System { .. } => 0,
        })
        .sum()
}

/// Return `msgs` with the OLDEST media items stripped until at most `limit`
/// remain. 1:1 with claude-code `stripExcessMediaItems` (`claude.ts:975-1014`):
/// for each message (oldest-first), strip media NESTED in `tool_result.content`
/// FIRST (the `.map`, `:982-999`), then TOP-LEVEL media (the `.filter`,
/// `:1000-1006`).
fn strip_excess_media(msgs: Vec<ConversationMessage>, limit: usize) -> Vec<ConversationMessage> {
    strip_excess_media_with_sources(ConversationMessagesWithSources::new(msgs), limit).messages
}

fn strip_excess_media_with_sources(
    mut msgs: ConversationMessagesWithSources,
    limit: usize,
) -> ConversationMessagesWithSources {
    let total = count_media(&msgs.messages);
    if total <= limit {
        return msgs;
    }
    let mut to_remove = total - limit;
    for (m, block_sources) in msgs.messages.iter_mut().zip(&mut msgs.block_sources) {
        if to_remove == 0 {
            break;
        }
        let content = match m {
            ConversationMessage::User { content, .. }
            | ConversationMessage::Assistant { content, .. } => content,
            ConversationMessage::System { .. } => continue,
        };
        // (1) Nested-in-tool_result media first (claude-code `.map`).
        for block in content.iter_mut() {
            if to_remove == 0 {
                break;
            }
            if let ContentBlock::ToolResult {
                content_blocks: Some(blocks),
                ..
            } = block
            {
                strip_nested_media(blocks, &mut to_remove);
            }
        }
        // (2) Top-level media (claude-code `.filter`).
        let mut retained_content = Vec::with_capacity(content.len());
        let mut retained_sources = Vec::with_capacity(block_sources.len());
        for (block, sources) in content.drain(..).zip(block_sources.drain(..)) {
            if to_remove > 0
                && (matches!(&block, ContentBlock::Image { .. })
                    || matches!(&block, ContentBlock::Document { .. }))
            {
                to_remove -= 1;
            } else {
                retained_content.push(block);
                retained_sources.push(sources);
            }
        }
        *content = retained_content;
        *block_sources = retained_sources;
    }
    msgs
}

/// Insert `block` into a content array relative to its `tool_result` blocks.
/// 1:1 port of claude-code `insertBlockAfterToolResults`
/// (`utils/contentArray.ts:21-51`):
///   - if any `tool_result` exists, insert after the LAST one; if that lands the
///     inserted block last, append a `{type:'text', text:'.'}` continuation
///     (some APIs reject a prompt ending in non-text content);
///   - otherwise insert before the last block (`max(0, len-1)`).
/// Mutates `content` in place.
fn insert_block_after_tool_results(
    content: &mut Vec<crate::ContentBlock>,
    block: crate::ContentBlock,
) {
    use crate::ContentBlock as Cb;
    let mut last_tool_result_index: isize = -1;
    for (i, item) in content.iter().enumerate() {
        if matches!(item, Cb::ToolResult { .. }) {
            last_tool_result_index = i as isize;
        }
    }
    if last_tool_result_index >= 0 {
        let insert_pos = (last_tool_result_index as usize) + 1;
        content.insert(insert_pos, block);
        // Append a text continuation if the inserted block is now last.
        if insert_pos == content.len() - 1 {
            content.push(Cb::Text {
                text: ".".to_string(),
                cache_control: None,
                citations: None,
            });
        }
    } else {
        // No tool_result blocks — insert before the last block.
        let insert_index = content.len().saturating_sub(1);
        content.insert(insert_index, block);
    }
}

/// 1P experimental cache-editing pass — the `useCachedMC` tail of claude-code
/// `addCacheBreakpoints` (`services/api/claude.ts:3108-3208`). The caller gates
/// this behind `should_use_cache_editing`; here we assume it's armed.
///
/// `enable_caching` mirrors the TS `enablePromptCaching` flag (the
/// `cache_reference`-on-tool_results pass at 3164 is additionally gated on it).
/// `new_edits` = `newCacheEdits.edits`; `pinned` = `pinnedEdits`.
fn apply_cache_editing(
    messages: &mut [crate::Message],
    enable_caching: bool,
    new_edits: &[crate::CacheEdit],
    pinned: &[PinnedCacheEdits],
) {
    use crate::ContentBlock as Cb;

    // Track all cache_references being deleted to prevent duplicates across
    // blocks (claude.ts:3112-3125 seenDeleteRefs + deduplicateEdits).
    let mut seen_delete_refs: std::collections::HashSet<String> = std::collections::HashSet::new();
    let dedup = |edits: &[crate::CacheEdit],
                 seen: &mut std::collections::HashSet<String>|
     -> Vec<crate::CacheEdit> {
        edits
            .iter()
            .filter(|e| {
                let crate::CacheEdit::Delete { cache_reference } = e;
                if seen.contains(cache_reference) {
                    false
                } else {
                    seen.insert(cache_reference.clone());
                    true
                }
            })
            .cloned()
            .collect()
    };

    // Re-insert all previously-pinned cache_edits at their original positions
    // (claude.ts:3127-3139). Only when that message is a `user` message.
    for p in pinned {
        if let Some(msg) = messages.get_mut(p.user_message_index) {
            if msg.role == "user" {
                let deduped = dedup(&p.edits, &mut seen_delete_refs);
                if !deduped.is_empty() {
                    insert_block_after_tool_results(
                        &mut msg.content,
                        Cb::CacheEdits { edits: deduped },
                    );
                }
            }
        }
    }

    // Insert new cache_edits into the LAST user message and (in TS) pin them
    // (claude.ts:3141-3162). LingXi has no cross-call pin store, so the pinning
    // side-effect is a residual — the in-request insertion is faithful.
    if !messages.is_empty() {
        let deduped_new = dedup(new_edits, &mut seen_delete_refs);
        if !deduped_new.is_empty() {
            for i in (0..messages.len()).rev() {
                if messages[i].role == "user" {
                    insert_block_after_tool_results(
                        &mut messages[i].content,
                        Cb::CacheEdits { edits: deduped_new },
                    );
                    break;
                }
            }
        }
    }

    // Add cache_reference to tool_result blocks within the cached prefix
    // (claude.ts:3164-3207). Must run AFTER cache_edits insertion since that
    // modifies content arrays.
    if enable_caching {
        // Find the last message containing a cache_control marker.
        let mut last_cc_msg: isize = -1;
        for (i, msg) in messages.iter().enumerate() {
            for block in &msg.content {
                let has_cc = match block {
                    Cb::Text { cache_control, .. } | Cb::ToolResult { cache_control, .. } => {
                        cache_control.is_some()
                    }
                    _ => false,
                };
                if has_cc {
                    last_cc_msg = i as isize;
                }
            }
        }

        // Stamp `cache_reference = tool_use_id` on tool_results in `user`
        // messages STRICTLY before the last cache_control marker. (TS uses strict
        // "before" to avoid edge cases where cache_edits splicing shifts indices;
        // it also clones rather than mutating in place to avoid contaminating
        // blocks reused by non-cache-editing secondary queries — here each
        // request owns its `messages`, so an in-place set is equivalent.)
        if last_cc_msg >= 0 {
            for i in 0..(last_cc_msg as usize) {
                if messages[i].role != "user" {
                    continue;
                }
                for block in &mut messages[i].content {
                    if let Cb::ToolResult {
                        tool_call_id,
                        cache_reference,
                        ..
                    } = block
                    {
                        *cache_reference = Some(tool_call_id.clone());
                    }
                }
            }
        }
    }
}

/// Generate a local Host telemetry ID; provider request IDs belong to the SDK.
#[must_use]
fn new_telemetry_id() -> String {
    use rand::Rng;
    const CHARSET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-";
    let mut rng = rand::rng();
    (0..16)
        .map(|_| CHARSET[rng.random_range(0..CHARSET.len())] as char)
        .collect()
}

#[cfg(test)]
#[path = "service_test.rs"]
mod service_test;

#[cfg(test)]
#[path = "service_live_web_tests.rs"]
mod live_web_tests;

#[cfg(test)]
#[path = "service_read_token_count_test.rs"]
mod read_token_count_test;

#[cfg(test)]
#[path = "service_hosted_retry_test.rs"]
mod service_hosted_retry_test;

#[cfg(test)]
#[path = "buffered_stream_test.rs"]
mod buffered_stream_test;

#[cfg(test)]
#[path = "service_native_thinking_test.rs"]
mod service_native_thinking_test;

#[cfg(test)]
#[path = "service_native_thinking_dispatch_test.rs"]
mod service_native_thinking_dispatch_test;

/// Prompt-free facts from the final prepared request. Defaults are recorded
/// only for a documented native endpoint/model; other defaults remain unknown.
fn json_payload_u64_at(
    payload: &lingxi_llm_client::protocol::JsonPayload,
    pointer: &str,
) -> Option<u64> {
    payload.raw_source_at(pointer)?.parse().ok()
}

fn prepared_output_budget_observation(
    prepared: &crate::PreparedLlmCall,
    request: &lingxi_llm_client::protocol::ChatRequest,
) -> serde_json::Value {
    let body = &prepared.provider_request.body_json;
    let mut field = None;
    let mut value = None;
    for key in ["max_tokens", "max_completion_tokens", "max_output_tokens"] {
        let pointer = format!("/{key}");
        if let Some(n) = json_payload_u64_at(body, &pointer) {
            field = Some(key);
            value = Some(n);
        }
    }
    for (parent, key) in [
        ("generationConfig", "maxOutputTokens"),
        ("generation_config", "max_output_tokens"),
    ] {
        let pointer = format!("/{parent}/{key}");
        if let Some(n) = json_payload_u64_at(body, &pointer) {
            field = Some(key);
            value = Some(n);
        }
    }
    let model = &prepared.route.resolved_route.request_model;
    let is_current_deepseek = prepared.route.protocol == crate::ProtocolFamily::OpenAiChat
        && url::Url::parse(&prepared.provider_request.url)
            .ok()
            .is_some_and(|u| u.host_str() == Some("api.deepseek.com"))
        && matches!(model.as_str(), "deepseek-flash" | "deepseek-v4-pro");
    let default = if value.is_none() && is_current_deepseek {
        Some(
            if body.string_at("/reasoning_effort").as_deref() == Some("none")
                || body.string_at("/thinking/type").as_deref() == Some("disabled")
            {
                8192
            } else if body.string_at("/reasoning_effort").as_deref() == Some("max") {
                131072
            } else {
                65536
            },
        )
    } else {
        None
    };
    let hosted_wire_tools = body.array_len("/tools").is_some_and(|length| {
        (0..length).any(|index| {
            let Some(tool) = body.array_item_at("/tools", index) else {
                return false;
            };
            tool.string_at("/type")
                .is_some_and(|kind| !matches!(kind.as_str(), "function" | "custom"))
                || tool
                    .string_at("/function/name")
                    .is_some_and(|name| name.starts_with('$'))
        })
    });
    let native_search = ["enable_search", "web_search"]
        .iter()
        .any(|key| body.bool_at(&format!("/{key}")) == Some(true));
    serde_json::json!({"field":field,"value":value,"provider_default":default,
        "can_repeat_original":request.hosted_tools.is_empty() && request.native_options.is_empty() && !hosted_wire_tools && !native_search,
        "source":if request.max_tokens.is_some() {"explicit"} else if value.is_some() {"application_default"} else {"provider_default"},
        "profile":prepared.route.resolved_route.profile_name,"model":model})
}
