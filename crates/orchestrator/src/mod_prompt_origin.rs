//! Host-stamped provenance for the prompt currently entering a model turn.

use std::cell::RefCell;
use std::future::Future;
use std::pin::Pin;

use serde_json::{json, Value};

tokio::task_local! {
    static PROMPT_ORIGIN: Value;
    static PROMPT_ADMITTED: RefCell<Option<Pin<Box<dyn Future<Output = ()> + Send>>>>;
}

/// Scope a host-authenticated prompt origin to one turn dispatch. The value
/// crosses no persisted boundary; the prompt admission site reads it before
/// the model turn starts.
pub async fn with_origin<F: Future>(origin: Value, future: F) -> F::Output {
    PROMPT_ORIGIN.scope(origin, future).await
}

/// Publish a host notification after UserPromptSubmit accepts this input.
pub async fn with_prompt_admitted<F: Future>(
    notification: impl Future<Output = ()> + Send + 'static,
    turn: F,
) -> F::Output {
    PROMPT_ADMITTED
        .scope(RefCell::new(Some(Box::pin(notification))), turn)
        .await
}

pub(crate) async fn notify_prompt_admitted() {
    let notification = PROMPT_ADMITTED
        .try_with(|notification| notification.borrow_mut().take())
        .ok()
        .flatten();
    if let Some(notification) = notification {
        notification.await;
    }
}

/// Read the current host origin, using `unclassified` for callers that have
/// not yet stamped their ingress.
#[must_use]
pub fn current() -> Value {
    PROMPT_ORIGIN
        .try_with(Clone::clone)
        .unwrap_or_else(|_| json!({"kind":"unclassified"}))
}
