//! The SDK emits one response.done as a completion, optional usage, then
//! the native frame. Only the last part carries the provider error.
use lingxi_llm_client::realtime::{RealtimeEvent, RealtimeOrderedEvent};
use std::time::Duration;
use tokio::time::Instant;

/// Bounded decoder for the remaining events of a failed explicit response.
/// Create only after matching the response to the active turn.
pub struct FailedRealtimeResponse {
    id: Option<String>,
    saw_usage: bool,
    /// Deadline for the optional usage and raw parts of the same frame.
    pub deadline: Instant,
}

impl FailedRealtimeResponse {
    /// Begin decoding the tail for this one response.
    pub fn new(id: Option<String>) -> Self {
        Self {
            id,
            saw_usage: false,
            // These are parts of one already received frame, not a network
            // round trip. Never wait for the general session idle timeout.
            deadline: Instant::now() + Duration::from_millis(250),
        }
    }

    /// Consume a provider event without input fences. A timeout is represented by None.
    pub fn consume_provider(&mut self, event: Option<RealtimeEvent>) -> RealtimeEvent {
        self.consume(event.map(RealtimeOrderedEvent::Provider))
    }

    /// Forward matching usage once. Anything else ends with a structured failure.
    pub(super) fn consume(&mut self, next: Option<RealtimeOrderedEvent>) -> RealtimeEvent {
        match next {
            Some(RealtimeOrderedEvent::Provider(event @ RealtimeEvent::Usage { .. }))
                if !self.saw_usage
                    && matches!(&event, RealtimeEvent::Usage { turn_id, .. } if *turn_id == self.id) =>
            {
                self.saw_usage = true;
                return event;
            }
            Some(RealtimeOrderedEvent::Provider(RealtimeEvent::ProviderEvent { name, native }))
                if name == "response.done" =>
            {
                let id = native
                    .get("response_id")
                    .and_then(|s| s.as_str())
                    .or_else(|| native.pointer("/response/id")?.as_str());
                if id == self.id.as_deref()
                    && native.pointer("/response/status").and_then(|s| s.as_str()) == Some("failed")
                {
                    if let Some(error) = native
                        .pointer("/response/status_details/error")
                        .or_else(|| native.pointer("/response/error"))
                    {
                        return RealtimeEvent::ProviderError {
                            code: error
                                .get("code")
                                .and_then(|v| v.as_str())
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned),
                            message: error
                                .get("message")
                                .and_then(|v| v.as_str())
                                .unwrap_or("realtime response failed")
                                .to_owned(),
                        };
                    }
                }
            }
            _ => {}
        }
        RealtimeEvent::ProviderError {
            code: None,
            message: "realtime response failed".into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lingxi_llm_client::{
        providers::openai::realtime::OpenAiRealtimeCodec,
        realtime::{RealtimeCodec, RealtimeFrame},
    };

    fn decode(text: &str) -> Vec<RealtimeEvent> {
        OpenAiRealtimeCodec::default()
            .decode(RealtimeFrame::Text(text.to_owned().into()))
            .unwrap()
    }

    #[test]
    fn failed_turn_keeps_usage_and_error_from_the_same_frame() {
        for code in [
            "insufficient_quota",
            "rate_limit_exceeded",
            "invalid_api_key",
        ] {
            let frame = format!(
                r#"{{"type":"response.done","response":{{"id":"r","status":"failed","usage":{{"total_tokens":2}},"status_details":{{"error":{{"code":"{code}","message":"declined"}}}}}}}}"#
            );
            let mut events = decode(&frame).into_iter();
            let Some(RealtimeEvent::TurnCompleted { turn_id, status }) = events.next() else {
                panic!("missing terminal")
            };
            assert_eq!(status.as_deref(), Some("failed"));
            let mut tail = FailedRealtimeResponse::new(turn_id);
            let usage = tail.consume(events.next().map(RealtimeOrderedEvent::Provider));
            assert!(matches!(
                usage,
                RealtimeEvent::Usage {
                    total_tokens: Some(2),
                    ..
                }
            ));
            let failure = tail.consume(events.next().map(RealtimeOrderedEvent::Provider));
            assert!(
                matches!(failure, RealtimeEvent::ProviderError {code:Some(ref actual),..} if actual==code)
            );
            assert!(events.next().is_none());
        }
    }

    #[test]
    fn raw_quota_code_survives_without_usage_or_message() {
        let mut events = decode(r#"{"type":"response.done","response":{"id":"r","status":"failed","status_details":{"error":{"code":"insufficient_quota"}}}}"#).into_iter();
        let Some(RealtimeEvent::TurnCompleted { turn_id, .. }) = events.next() else {
            panic!("missing terminal")
        };
        let mut tail = FailedRealtimeResponse::new(turn_id);
        assert!(tail.deadline > Instant::now());
        assert!(matches!(tail.consume_provider(events.next()),
            RealtimeEvent::ProviderError { code: Some(code), .. } if code == "insufficient_quota"));
    }

    #[test]
    fn truncated_and_wrong_turn_frames_never_supply_another_accounts_quota() {
        let wrong = decode(r#"{"type":"response.done","response":{"id":"old","status":"failed","status_details":{"error":{"code":"insufficient_quota"}}}}"#).pop();
        for event in [
            wrong.map(RealtimeOrderedEvent::Provider),
            None,
            Some(RealtimeOrderedEvent::InputSent { id: 1 }),
        ] {
            let mut tail = FailedRealtimeResponse::new(Some("current".into()));
            assert!(matches!(
                tail.consume(event),
                RealtimeEvent::ProviderError { code: None, .. }
            ));
        }
    }
}
