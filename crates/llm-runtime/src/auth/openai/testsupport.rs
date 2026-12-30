//! Shared test doubles for the openai-oauth crate's unit tests.
//!
//! All seams the OAuth flow touches — HTTP transport, wall-clock, secure
//! storage, and the background spawner — are mocked here so the token
//! exchange, refresh, and login flows run fully offline (no network, no
//! browser, no real keychain).

pub use super::super::testsupport::{Canned, InstantSpawner, MemStorage, TestClock};
use async_trait::async_trait;
use bytes::Bytes;
use futures::stream;
use lingxi_core::host::{Clock, SecureStorage};
use lingxi_llm_client::{HttpRequest, StreamResponse, Transport};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// HTTP transport that records every request and replies with a canned
/// response chosen by matching a substring of the request URL. Falls back to
/// the first registered response when nothing matches (single-endpoint tests).
pub struct MockHttp {
    routes: Vec<(String, Canned)>,
    body_routes: Vec<(String, Canned)>,
    pub requests: Mutex<Vec<HttpRequest>>,
    pub calls: AtomicU64,
}

impl MockHttp {
    /// Build a transport from `(url_substring, response)` routes.
    pub fn new(routes: Vec<(&str, Canned)>) -> Arc<Self> {
        Self::with_body_routes(routes, Vec::new())
    }

    /// Build a transport that can also discriminate on the request BODY.
    ///
    /// `body_routes` are matched first, by substring against `req.body`. The
    /// OpenAI token endpoint serves two different exchanges at one URL — the
    /// authorization-code grant and the RFC-8693 API-key mint — so a
    /// URL-keyed route cannot make one succeed and the other fail.
    pub fn with_body_routes(
        routes: Vec<(&str, Canned)>,
        body_routes: Vec<(&str, Canned)>,
    ) -> Arc<Self> {
        Arc::new(Self {
            routes: routes
                .into_iter()
                .map(|(u, c)| (u.to_string(), c))
                .collect(),
            body_routes: body_routes
                .into_iter()
                .map(|(b, c)| (b.to_string(), c))
                .collect(),
            requests: Mutex::new(Vec::new()),
            calls: AtomicU64::new(0),
        })
    }

    /// Number of `request` invocations observed.
    pub fn call_count(&self) -> u64 {
        self.calls.load(Ordering::SeqCst)
    }

    /// Clone of the last request body observed (for body assertions).
    pub fn last_request(&self) -> Option<HttpRequest> {
        self.requests.lock().unwrap().last().cloned()
    }
}

#[async_trait]
impl Transport for MockHttp {
    async fn send(
        &self,
        req: HttpRequest,
    ) -> Result<StreamResponse, lingxi_llm_client::protocol::LlmError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.requests.lock().unwrap().push(req.clone());
        let body_match = self
            .body_routes
            .iter()
            .find(|(needle, _)| String::from_utf8_lossy(&req.body).contains(needle.as_str()))
            .map(|(_, c)| c.clone());
        let canned = body_match
            .or_else(|| {
                self.routes
                    .iter()
                    .find(|(url, _)| req.url.contains(url.as_str()))
                    .map(|(_, c)| c.clone())
            })
            .or_else(|| self.routes.first().map(|(_, c)| c.clone()))
            .expect("no canned route");
        Ok(StreamResponse {
            status: canned.status,
            headers: vec![],
            body: Box::pin(stream::once(async move { Ok(Bytes::from(canned.body)) })),
        })
    }
}

/// Serialize tests that compete for a FIXED loopback port (OpenAI 1455/1457,
/// Anthropic 45321).
///
/// The guard is deliberately two-layered, because the resource is:
///
/// - a `static` mutex, so tests inside one binary queue rather than spin; and
/// - a LOCK FILE, because a TCP port is machine-global and `cargo test
///   --workspace` runs many test binaries at once. An in-process mutex is
///   simply the wrong scope for a machine-global resource — that mismatch is
///   what produced the intermittent `both fixed ports 1455 and 1457 are
///   already in use` failure, which reproduced only under a saturated
///   full-workspace run and passed every time in isolation.
///
/// The file lock is an `O_EXCL` create with a stale-takeover timeout rather
/// than `flock`, so it needs no new dependency and cannot wedge the suite if a
/// holder is killed mid-test.
pub async fn port_guard() -> PortGuard {
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let in_process = LOCK.lock().await;
    let path = std::env::temp_dir().join("lingxi-oauth-fixed-port.lock");
    // Takeover is keyed ONLY on staleness — a lock file whose holder has been
    // gone for STALE_AFTER. There is deliberately no wall-clock deadline that
    // steals a LIVE lock: the first version of this had one (60s), and under a
    // saturated full-workspace run a legitimate holder exceeded it, so a waiter
    // stole the lock, both ran, both bound 1455, and the loser failed with
    // "both fixed ports are already in use" — the exact symptom the lock
    // exists to prevent. A safety valve that breaks the invariant it guards is
    // worse than a hang, because a hang is diagnosable.
    const STALE_AFTER: std::time::Duration = std::time::Duration::from_secs(300);
    loop {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(_) => break,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let stale = std::fs::metadata(&path)
                    .and_then(|m| m.modified())
                    .map(|t| t.elapsed().unwrap_or_default() > STALE_AFTER)
                    // Un-stat-able: treat as stale, else an unreadable lock file
                    // wedges the suite forever.
                    .unwrap_or(true);
                if stale {
                    let _ = std::fs::remove_file(&path);
                    continue;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            // An unusable temp dir leaves only the in-process mutex. That still
            // covers same-binary contention, which is where these tests
            // actually collide.
            Err(_) => break,
        }
    }
    PortGuard {
        _in_process: in_process,
        path,
    }
}

/// Bind the fixed callback ports for a TEST, retrying briefly if both are
/// momentarily occupied.
///
/// Every in-binary binder already holds [`port_guard`], and `SO_REUSEADDR`
/// removed the `TIME_WAIT` rebind failure, yet
/// "both fixed ports 1455 and 1457 are already in use" still appeared
/// occasionally with nothing listening at rest. 1455/1457 are ordinary
/// registered ports on a shared developer machine: any other process can hold
/// them for a moment, and no amount of in-suite locking makes the machine
/// exclusive.
///
/// These tests are about the callback PROTOCOL — state validation, param
/// parsing, the success page — not about winning a port race. Retrying here
/// keeps the production `bind()` faithful (fixed ports, no retry, which IS the
/// parity behaviour) while stopping an unrelated machine condition from
/// failing an unrelated assertion.
///
/// # Panics
/// After `ATTEMPTS` failures, with the underlying bind error — a genuinely
/// wedged port still fails loudly rather than silently skipping.
pub async fn bind_fixed_ports_for_test() -> super::callback::CallbackListener {
    const ATTEMPTS: usize = 20;
    let mut last = None;
    for _ in 0..ATTEMPTS {
        match super::callback::CallbackListener::bind().await {
            Ok(l) => return l,
            Err(e) => {
                last = Some(e);
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }
    }
    panic!("bind: {last:?} after {ATTEMPTS} attempts");
}

/// Held for the duration of a fixed-port test; releases both layers on drop.
pub struct PortGuard {
    _in_process: tokio::sync::MutexGuard<'static, ()>,
    path: std::path::PathBuf,
}

impl Drop for PortGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Build a `CredentialManager` over an in-memory store + fixed clock.
pub fn mem_credential_manager(
    storage: Arc<MemStorage>,
    clock: Arc<dyn Clock>,
) -> Arc<secret::CredentialManager> {
    struct CredentialHttp;
    #[async_trait]
    impl lingxi_core::host::HttpTransport for CredentialHttp {
        async fn request(
            &self,
            _req: lingxi_core::types::HttpRequest,
        ) -> Result<lingxi_core::types::HttpResponse, lingxi_core::host::HttpError> {
            panic!("CredentialManager network request was not expected in OAuth test")
        }
        async fn stream_sse(
            &self,
            _req: lingxi_core::types::HttpRequest,
        ) -> Result<lingxi_core::host::http::SseStream, lingxi_core::host::HttpError> {
            panic!("CredentialManager stream request was not expected in OAuth test")
        }
    }
    Arc::new(secret::CredentialManager::new(
        storage as Arc<dyn SecureStorage>,
        clock,
        Arc::new(CredentialHttp) as Arc<dyn lingxi_core::host::HttpTransport>,
    ))
}
