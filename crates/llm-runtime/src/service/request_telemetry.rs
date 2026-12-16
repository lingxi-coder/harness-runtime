//! One lifecycle per logical request, outside physical retries and deadlines.
use super::{attempt::new_telemetry_id, ApiService};
use crate::{model::telemetry, HistoryEvent, LlmError};
use ::telemetry::AnalyticsBus;
use futures::{stream::BoxStream, StreamExt};
use std::{sync::Arc, time::Instant};

pub(super) struct RequestTelemetry {
    bus: Option<Arc<AnalyticsBus>>,
    model: String,
    id: String,
    started: Instant,
    status: Option<u16>,
}

impl RequestTelemetry {
    pub(super) async fn start(
        bus: &Option<Arc<AnalyticsBus>>,
        model: &str,
        stream: bool,
    ) -> Option<Self> {
        bus.as_ref().filter(|bus| bus.is_recording())?;
        let id = new_telemetry_id();
        let started = Instant::now();
        telemetry::emit_started(bus, model, &id, stream).await;
        Some(Self {
            bus: bus.clone(),
            model: model.to_owned(),
            id,
            started,
            status: None,
        })
    }

    pub(super) fn response(&mut self, model: &str, status: u16) {
        model.clone_into(&mut self.model);
        self.status = Some(status);
    }

    pub(super) async fn finish(mut self, result: Result<(), &LlmError>) {
        let bus = self.bus.take();
        match (result, self.status) {
            (Ok(()), Some(status)) => {
                let elapsed = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
                telemetry::emit_succeeded(&bus, &self.model, &self.id, elapsed, status).await;
            }
            (Ok(()), None) => {
                telemetry::emit_failed(&bus, &self.model, &self.id, "missing_response", None).await
            }
            (Err(error), _) => {
                telemetry::emit_failed(
                    &bus,
                    &self.model,
                    &self.id,
                    ApiService::error_kind(error),
                    ApiService::status_of(error),
                )
                .await
            }
        }
    }

    pub(super) fn observe(
        self,
        stream: BoxStream<'static, Result<HistoryEvent, LlmError>>,
    ) -> BoxStream<'static, Result<HistoryEvent, LlmError>> {
        futures::stream::unfold(
            (stream, Some(self)),
            |(mut stream, mut pending)| async move {
                let item = stream.next().await;
                match &item {
                    Some(Ok(HistoryEvent::MessageStop | HistoryEvent::Completed { .. })) => {
                        if let Some(request) = pending.take() {
                            request.finish(Ok(())).await;
                        }
                    }
                    Some(Err(error)) => {
                        if let Some(request) = pending.take() {
                            request.finish(Err(error)).await;
                        }
                    }
                    None => {
                        if let Some(mut request) = pending.take() {
                            telemetry::emit_failed(
                                &request.bus.take(),
                                &request.model,
                                &request.id,
                                "malformed_stream",
                                None,
                            )
                            .await;
                        }
                    }
                    _ => {}
                }
                item.map(|item| (item, (stream, pending)))
            },
        )
        .boxed()
    }
}

impl Drop for RequestTelemetry {
    fn drop(&mut self) {
        // Consumer cancellation has no future left to await the sink.
        if let (Some(bus), Ok(runtime)) = (self.bus.take(), tokio::runtime::Handle::try_current()) {
            let model = std::mem::take(&mut self.model);
            let id = std::mem::take(&mut self.id);
            runtime.spawn(async move {
                telemetry::emit_failed(&Some(bus), &model, &id, "cancelled", None).await;
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ::telemetry::{AnalyticsValue, InMemorySink};

    async fn request() -> (RequestTelemetry, Arc<InMemorySink>) {
        let bus = Arc::new(AnalyticsBus::new());
        let sink = Arc::new(InMemorySink::new());
        bus.attach_sink(sink.clone()).await;
        let mut request = RequestTelemetry::start(&Some(bus), "model", true)
            .await
            .unwrap();
        request.response("model", 202);
        (request, sink)
    }

    async fn assert_failure(sink: &InMemorySink, kind: &str) {
        let events = sink.events().await;
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].name, "tengu_api_request_started");
        assert_eq!(events[1].name, "tengu_api_request_failed");
        assert!(
            matches!((&events[0].metadata["request_id"], &events[1].metadata["request_id"]), (AnalyticsValue::String(a), AnalyticsValue::String(b)) if a == b)
        );
        assert!(
            matches!(&events[1].metadata["error_kind"], AnalyticsValue::String(label) if label == kind)
        );
    }

    #[tokio::test]
    async fn settlement_failure_wins_over_later_terminal_events() {
        let (request, sink) = request().await;
        let stream = futures::stream::iter([
            Err(LlmError::AccountStorageUnavailable),
            Ok(HistoryEvent::MessageStop),
        ])
        .boxed();
        let items = request.observe(stream).collect::<Vec<_>>().await;
        assert_eq!(items.len(), 2);
        assert_failure(&sink, "account_storage_unavailable").await;
    }

    #[tokio::test]
    async fn premature_eof_is_terminal() {
        let (request, sink) = request().await;
        assert!(request
            .observe(futures::stream::empty().boxed())
            .next()
            .await
            .is_none());
        assert_failure(&sink, "malformed_stream").await;
    }

    #[tokio::test]
    async fn abandoned_stream_reports_cancellation() {
        let (request, sink) = request().await;
        drop(request.observe(futures::stream::pending().boxed()));
        tokio::task::yield_now().await;
        assert_failure(&sink, "cancelled").await;
    }
}
