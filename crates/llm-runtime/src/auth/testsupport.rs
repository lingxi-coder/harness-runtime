//! In-memory fixtures shared by the OAuth provider tests.
use async_trait::async_trait;
use lingxi_core::host::{
    BackgroundTaskHandle, Clock, RuntimeError, RuntimeSpawner, SecureStorage, SecureStorageBackend,
    SecureStorageError,
};
use lingxi_core::types::SecureStorageData;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

/// One canned response keyed loosely by a URL substring + method.
#[derive(Clone)]
pub struct Canned {
    pub status: u16,
    pub body: String,
}

/// Clock returning a fixed instant; `set` advances it for proactive tests.
pub struct TestClock {
    secs: AtomicU64,
}

impl TestClock {
    pub fn new(secs: u64) -> Arc<Self> {
        Arc::new(Self {
            secs: AtomicU64::new(secs),
        })
    }
    pub fn set(&self, secs: u64) {
        self.secs.store(secs, Ordering::SeqCst);
    }
}

impl Clock for TestClock {
    fn now(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(self.secs.load(Ordering::SeqCst))
    }
}

/// In-memory secure storage map.
#[derive(Default)]
pub struct MemStorage {
    map: Mutex<HashMap<(String, String), SecureStorageData>>,
}

impl MemStorage {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }
    /// Number of entries currently stored under `service`.
    pub fn count(&self, service: &str) -> usize {
        self.map
            .lock()
            .unwrap()
            .keys()
            .filter(|(s, _)| s == service)
            .count()
    }

    /// The account names stored under `service`, sorted.
    ///
    /// [`Self::count`] is slot-blind: a write that lands in the wrong
    /// provider's slot keeps the total identical, which is how the ChatGPT
    /// refresh driver came to overwrite the Anthropic session while its tests
    /// stayed green. Assert against this instead whenever WHICH slot was
    /// written is the thing under test.
    pub fn accounts(&self, service: &str) -> Vec<String> {
        let mut names: Vec<String> = self
            .map
            .lock()
            .unwrap()
            .keys()
            .filter(|(s, _)| s == service)
            .map(|(_, a)| a.clone())
            .collect();
        names.sort();
        names
    }
}

#[async_trait]
impl SecureStorage for MemStorage {
    async fn store(
        &self,
        service: &str,
        account: &str,
        data: SecureStorageData,
    ) -> Result<(), SecureStorageError> {
        self.map
            .lock()
            .unwrap()
            .insert((service.into(), account.into()), data);
        Ok(())
    }
    async fn retrieve(
        &self,
        service: &str,
        account: &str,
    ) -> Result<Option<SecureStorageData>, SecureStorageError> {
        Ok(self
            .map
            .lock()
            .unwrap()
            .get(&(service.into(), account.into()))
            .cloned())
    }
    async fn delete(&self, service: &str, account: &str) -> Result<(), SecureStorageError> {
        self.map
            .lock()
            .unwrap()
            .remove(&(service.into(), account.into()));
        Ok(())
    }
    async fn list(&self, service: &str) -> Result<Vec<String>, SecureStorageError> {
        Ok(self
            .map
            .lock()
            .unwrap()
            .keys()
            .filter(|(s, _)| s == service)
            .map(|(_, a)| a.clone())
            .collect())
    }
    fn is_encrypted(&self) -> bool {
        false
    }
    fn backend(&self) -> SecureStorageBackend {
        SecureStorageBackend::PlainText
    }
}

/// Spawner whose `sleep` resolves immediately (no real delay) so proactive
/// timer loops can be driven deterministically. Tracks spawn + cancel.
pub struct InstantSpawner {
    next_id: AtomicU64,
    pub canceled: Mutex<Vec<u64>>,
}

impl InstantSpawner {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            next_id: AtomicU64::new(1),
            canceled: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait]
impl RuntimeSpawner for InstantSpawner {
    async fn spawn(
        &self,
        name: &str,
        task: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'static>>,
    ) -> Result<BackgroundTaskHandle, RuntimeError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        tokio::spawn(task);
        Ok(BackgroundTaskHandle {
            task_name: name.to_string(),
            task_id: id,
        })
    }
    async fn sleep(&self, _duration: Duration) {
        // Resolve immediately; yield once so other tasks can make progress.
        tokio::task::yield_now().await;
    }
    async fn cancel(&self, handle: &BackgroundTaskHandle) -> Result<(), RuntimeError> {
        self.canceled.lock().unwrap().push(handle.task_id);
        Ok(())
    }
}
