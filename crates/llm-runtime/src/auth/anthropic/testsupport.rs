//! Shared test doubles for the OAuth crate's unit tests.
//!
//! All seams the OAuth flow touches — HTTP transport, wall-clock, secure
//! storage, and the background spawner — are mocked here so the token
//! exchange, refresh, and login flows run fully offline (no network, no
//! browser, no real keychain).

pub use super::super::testsupport::{Canned, InstantSpawner, MemStorage, TestClock};
use async_trait::async_trait;
use futures::stream;
use lingxi_core::host::http::SseStream;
use lingxi_core::host::{Clock, HttpError, HttpTransport, SecureStorage};
use lingxi_core::types::{HttpRequest, HttpResponse};
use lingxi_llm_client::protocol::LlmError;
use lingxi_llm_client::transport::{HttpRequest as SdkHttpRequest, StreamResponse, Transport};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Serializes tests that WRITE the process-global subscription cache
/// (`lingxi_core::host::subscription::set_current_subscription`) so one test's write
/// can't interleave with another's assertion. Poison-tolerant.
pub static SUBSCRIPTION_CACHE_LOCK: Mutex<()> = Mutex::new(());

/// HTTP transport that records every request and replies with a canned
/// response chosen by matching a substring of the request URL. Falls back to
/// the first registered response when nothing matches (single-endpoint tests).
pub struct MockHttp {
    routes: Vec<(String, Canned)>,
    pub requests: Mutex<Vec<HttpRequest>>,
    pub sdk_requests: Mutex<Vec<SdkHttpRequest>>,
    pub calls: AtomicU64,
}

impl MockHttp {
    /// Build a transport from `(url_substring, response)` routes.
    pub fn new(routes: Vec<(&str, Canned)>) -> Arc<Self> {
        Arc::new(Self {
            routes: routes
                .into_iter()
                .map(|(u, c)| (u.to_string(), c))
                .collect(),
            requests: Mutex::new(Vec::new()),
            sdk_requests: Mutex::new(Vec::new()),
            calls: AtomicU64::new(0),
        })
    }

    /// Number of `request` invocations observed.
    pub fn call_count(&self) -> u64 {
        self.calls.load(Ordering::SeqCst)
    }

    /// Clone of the last request body observed (for body assertions).
    pub fn last_request(&self) -> Option<HttpRequest> {
        self.requests.lock().unwrap().last().cloned().or_else(|| {
            self.sdk_requests
                .lock()
                .unwrap()
                .last()
                .map(|r| HttpRequest {
                    method: if r.method == "POST" {
                        lingxi_core::types::HttpMethod::Post
                    } else {
                        lingxi_core::types::HttpMethod::Get
                    },
                    url: r.url.clone(),
                    headers: r.headers.clone(),
                    body: Some(String::from_utf8_lossy(&r.body).into_owned()),
                    body_bytes: None,
                    timeout: r.timeout,
                })
        })
    }
}

#[async_trait]
impl Transport for MockHttp {
    async fn send(&self, req: SdkHttpRequest) -> Result<StreamResponse, LlmError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.sdk_requests.lock().unwrap().push(req.clone());
        let canned = self
            .routes
            .iter()
            .find(|(url, _)| req.url.contains(url))
            .map(|(_, canned)| canned.clone())
            .or_else(|| self.routes.first().map(|(_, canned)| canned.clone()))
            .ok_or_else(|| LlmError::InvalidRequest {
                message: "no canned route".into(),
            })?;
        Ok(StreamResponse {
            status: canned.status,
            headers: vec![],
            body: Box::pin(stream::once(
                async move { Ok(canned.body.into_bytes().into()) },
            )),
        })
    }
}

#[async_trait]
impl HttpTransport for MockHttp {
    async fn request(&self, req: HttpRequest) -> Result<HttpResponse, HttpError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.requests.lock().unwrap().push(req.clone());
        let canned = self
            .routes
            .iter()
            .find(|(u, _)| req.url.contains(u.as_str()))
            .map(|(_, c)| c.clone())
            .or_else(|| self.routes.first().map(|(_, c)| c.clone()))
            .ok_or_else(|| HttpError::InvalidRequest("no canned route".into()))?;
        Ok(HttpResponse {
            status: canned.status,
            headers: vec![],
            body: canned.body,
            body_bytes: Vec::new(),
        })
    }

    async fn stream_sse(&self, _req: HttpRequest) -> Result<SseStream, HttpError> {
        Err(HttpError::InvalidRequest("sse unsupported in mock".into()))
    }
}

/// Build a `CredentialManager` over an in-memory store + fixed clock.
pub fn mem_credential_manager(
    storage: Arc<MemStorage>,
    clock: Arc<dyn Clock>,
) -> Arc<secret::CredentialManager> {
    // Re-use a never-called HTTP mock for the credential manager's http field.
    let http = MockHttp::new(vec![(
        "__never__",
        Canned {
            status: 500,
            body: String::new(),
        },
    )]);
    Arc::new(secret::CredentialManager::new(
        storage as Arc<dyn SecureStorage>,
        clock,
        http as Arc<dyn HttpTransport>,
    ))
}
