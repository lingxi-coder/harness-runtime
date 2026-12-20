//! Session-owned gate. A host approval releases one parked future, never an
//! application grant, permission rule, model-provided ID, or subsequent call.
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{oneshot, watch};
use tokio::time::Instant;

// The authenticated execution host renews the turn with a dedicated heartbeat.
// This deadline is independent of the viewer-to-host connection and the
// individual action timeout. A late heartbeat cannot revive an expired turn.
const HOST_TTL: Duration = Duration::from_secs(12);
const REVIEW_TTL: Duration = Duration::from_secs(90);
use tokio_util::sync::CancellationToken;

#[derive(Default, Clone)]
pub struct DesktopAssistance(Arc<Mutex<Option<Arc<Turn>>>>);

pub struct DesktopLease {
    session: DesktopAssistance,
    turn: Arc<Turn>,
}

struct Review {
    id: u64,
    action: String,
    input: String,
    deadline: Instant,
    reply: oneshot::Sender<bool>,
}

pub(super) struct Turn {
    id: u64,
    observe_only: bool,
    cancel: CancellationToken,
    pending: Mutex<Option<Review>>,
    blocked: AtomicU64,
    deadline: Mutex<Instant>,
    changes: watch::Sender<()>,
}

static NEXT: AtomicU64 = AtomicU64::new(1);

impl DesktopAssistance {
    pub fn begin(
        &self,
        id: u64,
        observe_only: bool,
        cancel: CancellationToken,
    ) -> Option<DesktopLease> {
        let mut active = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if active.is_some() || id == 0 || cancel.is_cancelled() {
            return None;
        }
        let runtime = tokio::runtime::Handle::try_current().ok()?;
        let turn = Arc::new(Turn {
            id,
            observe_only,
            cancel,
            pending: Mutex::default(),
            changes: watch::channel(()).0,
            blocked: AtomicU64::new(0),
            deadline: Mutex::new(Instant::now() + HOST_TTL),
        });
        let watch = turn.clone();
        runtime.spawn(async move {
            loop {
                let deadline = *watch.deadline.lock().unwrap_or_else(|e| e.into_inner());
                tokio::select! {
                    () = watch.cancel.cancelled() => break,
                    () = tokio::time::sleep_until(deadline) => {
                        if !watch.live() { break; }
                    }
                }
            }
        });
        *active = Some(turn.clone());
        Some(DesktopLease {
            session: self.clone(),
            turn,
        })
    }

    pub(super) fn current(&self) -> Option<Arc<Turn>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn is_active(&self) -> bool {
        self.current().is_some()
    }

    /// A heartbeat acknowledges supervision but carries no approval payload.
    pub fn renew(&self, turn_id: u64) -> bool {
        self.current()
            .is_some_and(|t| t.id == turn_id && t.host_present(true))
    }

    /// The caller must serialize this with admission on the same connection.
    /// A cancellation request is not proof of termination.
    pub fn request_stop(&self, turn_id: u64) -> bool {
        if let Some(turn) = self.current().filter(|t| t.id == turn_id) {
            turn.cancel.cancel();
            true
        } else {
            false
        }
    }

    #[cfg(test)]
    pub fn status(&self, turn_id: u64) -> Option<Value> {
        self.current()
            .filter(|t| t.id == turn_id && t.live())
            .map(|t| t.snapshot())
    }

    pub fn decide(&self, turn_id: u64, id: u64, allow: bool) -> bool {
        let Some(turn) = self.current().filter(|t| t.id == turn_id && t.live()) else {
            return false;
        };
        let mut pending = turn.pending.lock().unwrap_or_else(|e| e.into_inner());
        let Some(request) = pending.take_if(|r| r.id == id) else {
            return false;
        };
        turn.changes.send_replace(());
        if Instant::now() >= request.deadline {
            turn.cancel.cancel();
            return false;
        }
        if !allow {
            turn.cancel.cancel();
        }
        request.reply.send(allow).is_ok()
    }
}

/// Only the supervising host receives this stream. A slow consumer reads the
/// latest snapshot, never a backlog of superseded approvals. Reading a change
/// cannot renew a lease or transfer ownership to a subsequent turn.
pub struct DesktopUpdates {
    turn: std::sync::Weak<Turn>,
    rx: watch::Receiver<()>,
}

impl DesktopLease {
    pub fn subscribe(&self) -> DesktopUpdates {
        let mut rx = self.turn.changes.subscribe();
        rx.mark_changed();
        DesktopUpdates {
            turn: Arc::downgrade(&self.turn),
            rx,
        }
    }
}

impl DesktopUpdates {
    pub async fn next(&mut self) -> Option<Value> {
        let turn = self.turn.upgrade()?;
        tokio::select! {
            biased;
            () = turn.cancel.cancelled() => None,
            change = self.rx.changed() => {
                change.ok()?;
                turn.live().then(|| turn.snapshot())
            }
        }
    }
}

impl Drop for DesktopLease {
    fn drop(&mut self) {
        let mut slot = self.session.0.lock().unwrap_or_else(|e| e.into_inner());
        self.turn.cancel.cancel();
        slot.take_if(|current| Arc::ptr_eq(current, &self.turn));
    }
}

struct Waiting<'a>(&'a Turn, u64);
impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        if self
            .0
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take_if(|r| r.id == self.1)
            .is_some()
        {
            self.0.changes.send_replace(());
        }
    }
}

#[derive(PartialEq, Debug)]
pub(super) enum Disposition {
    Read,
    Review,
    Deny,
}

fn safe_label(s: &str) -> bool {
    !s.trim().is_empty() && !s.chars().any(|c| c.is_control() || matches!(c,
        '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}'))
}

// The host shows the complete final arguments. No executable batch, clipboard,
// system key, foreground input, menu command or implicit keyboard target.
fn classify(action: &str, raw: &str, observe: bool) -> Disposition {
    use Disposition::{Deny, Read, Review};
    if raw.len() > 4096 {
        return Deny;
    }
    let Ok(Value::Object(args)) = serde_json::from_str(raw) else {
        return Deny;
    };
    // A null selector or an implicit focus must never turn into keystrokes
    // in whatever field happened to be focused after the confirmation dialog.
    let point = |v: &Value| {
        v.as_array().is_some_and(|xy| {
            xy.len() == 2
                && xy
                    .iter()
                    .all(|x| x.as_f64().is_some_and(|n| (0.0..=1_000_000.0).contains(&n)))
        })
    };
    let coordinate =
        args.get("coordinate").is_some_and(point) && !args.contains_key("element_index");
    let element = args
        .get("element_index")
        .and_then(Value::as_u64)
        .is_some_and(|n| n <= u64::from(u32::MAX))
        && !args.contains_key("coordinate");
    let anchored = coordinate || element;
    let fields = |extra: &[&str]| {
        args.keys().all(|k| {
            matches!(
                k.as_str(),
                "app" | "window_id" | "coordinate" | "element_index"
            ) || extra.contains(&k.as_str())
        })
    };
    match action {
        "ToolSearch"
        | "list_granted_applications"
        | "app_list_windows"
        | "app_ax_find"
        | "app_screenshot"
        | "app_zoom"
        | "app_release"
        | "wait"
        | "cursor_position" => Read,
        "request_access"
            if args.contains_key("reason")
                && args.contains_key("apps")
                && args.iter().all(|(k, v)| match k.as_str() {
                    "reason" => v.is_string(),
                    "apps" => v.as_array().is_some_and(|apps| {
                        apps.iter().all(|a| a.as_str().is_some_and(safe_label))
                    }),
                    "clipboardRead" | "clipboardWrite" | "systemKeyCombos" => v == false,
                    _ => false,
                }) =>
        {
            Read
        } // native grant/TCC checks still run
        "screenshot" | "zoom" if raw.len() <= 512 => Review,
        _ if observe
            || raw.len() > 768
            || !args
                .get("app")
                .and_then(Value::as_str)
                .is_some_and(safe_label) =>
        {
            Deny
        }
        "open_application"
            if args.len() == 1
                && args["app"]
                    .as_str()
                    .is_some_and(|name| !name.contains([':', '/', '\\'])) =>
        {
            Review
        }
        _ if args
            .get("window_id")
            .and_then(Value::as_u64)
            .is_none_or(|id| id == 0 || id > u64::from(u32::MAX)) =>
        {
            Deny
        }
        "app_click"
            if anchored
                && fields(&["button", "count"])
                && args.get("button").is_none_or(|v| v == "left")
                && args
                    .get("count")
                    .is_none_or(|v| matches!(v.as_u64(), Some(1..=3))) =>
        {
            Review
        }
        "app_scroll"
            if coordinate && fields(&["dy"]) && args.get("dy").is_some_and(Value::is_number) =>
        {
            Review
        }
        "app_focus" if anchored && fields(&[]) => Review,
        "app_drag"
            if coordinate
                && fields(&["to_coordinate"])
                && args.get("to_coordinate").is_some_and(point) =>
        {
            Review
        }
        "app_type"
            if args
                .get("text")
                .and_then(Value::as_str)
                .is_some_and(safe_label)
                && anchored
                && fields(&[
                    "text",
                    "overwrite_existing",
                    "disable_substitutions",
                    "mode",
                ])
                && args
                    .get("mode")
                    .is_none_or(|v| v == "insert" || v == "replace")
                && ["overwrite_existing", "disable_substitutions"]
                    .iter()
                    .all(|k| args.get(*k).is_none_or(Value::is_boolean)) =>
        {
            Review
        }
        "app_key"
            if coordinate
                && fields(&["combo"])
                && matches!(
                    args.get("combo").and_then(Value::as_str),
                    Some("Tab" | "Left" | "Right" | "Up" | "Down" | "Escape")
                ) =>
        {
            Review
        }
        _ => Deny,
    }
}

impl Turn {
    fn snapshot(&self) -> Value {
        let pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let review = pending
            .as_ref()
            .filter(|r| !r.reply.is_closed() && Instant::now() < r.deadline)
            .map(|r| json!({"id": r.id, "action": r.action, "input": r.input}));
        json!({"turn_id": self.id, "review": review, "blocked": self.blocked.load(Ordering::Relaxed)})
    }

    pub(super) fn offers(&self, action: &str) -> bool {
        matches!(
            action,
            "ToolSearch"
                | "request_access"
                | "list_granted_applications"
                | "app_list_windows"
                | "app_ax_find"
                | "app_screenshot"
                | "app_zoom"
                | "app_release"
                | "wait"
                | "cursor_position"
                | "screenshot"
                | "zoom"
        ) || (!self.observe_only
            && matches!(
                action,
                "app_click"
                    | "app_focus"
                    | "app_scroll"
                    | "app_drag"
                    | "app_type"
                    | "app_key"
                    | "open_application"
            ))
    }
    pub(super) fn block(&self) {
        self.blocked.fetch_add(1, Ordering::Relaxed);
        self.changes.send_replace(());
    }
    pub(super) fn live(&self) -> bool {
        self.host_present(false)
    }
    fn host_present(&self, renew: bool) -> bool {
        let mut deadline = self.deadline.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if now >= *deadline {
            drop(deadline);
            self.cancel.cancel();
            return false;
        }
        if self.cancel.is_cancelled() {
            return false;
        }
        if renew {
            *deadline = now + HOST_TTL;
        }
        !self.cancel.is_cancelled()
    }
    pub(super) fn permits(&self, action: &str, raw: &str) -> bool {
        self.live()
            && self.offers(action)
            && classify(action, raw, self.observe_only) != Disposition::Deny
    }
    pub(super) async fn authorize(
        &self,
        action: &str,
        raw: String,
        call_cancel: Option<&CancellationToken>,
    ) -> bool {
        let cancelled = || !self.live() || call_cancel.is_some_and(CancellationToken::is_cancelled);
        if cancelled() {
            return false;
        }
        match classify(action, &raw, self.observe_only) {
            Disposition::Read => return true,
            Disposition::Deny => return false,
            Disposition::Review => {}
        }
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let (reply, rx) = oneshot::channel();
        let deadline = Instant::now() + REVIEW_TTL;
        {
            let mut slot = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            if slot.is_some() || cancelled() {
                return false;
            }
            *slot = Some(Review {
                id,
                action: action.to_owned(),
                input: raw,
                deadline,
                reply,
            });
        }
        let _waiting = Waiting(self, id);
        self.changes.send_replace(());
        let allowed = tokio::select! {
            biased;
            () = self.cancel.cancelled() => false,
            () = call_cancel.unwrap_or(&self.cancel).cancelled() => false,
            () = tokio::time::sleep_until(deadline) => { self.cancel.cancel(); false },
            result = rx => result.unwrap_or(false),
        };
        allowed && !cancelled()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLICK: &str = r#"{"app":"Mock","window_id":7,"coordinate":[10,20]}"#;
    #[test]
    fn observe_and_control_have_closed_action_sets() {
        for observe in [true, false] {
            for denied in [
                "computer_batch",
                "app_batch",
                "teach_batch",
                "teach_step",
                "request_full_control",
                "browser",
                "computer",
                "Bash",
                "Agent",
                "left_click",
                "read_clipboard",
                "write_clipboard",
                "key",
                "type",
                "app_menu",
                "unknown",
            ] {
                assert_eq!(
                    classify(denied, CLICK, observe),
                    Disposition::Deny,
                    "{denied}"
                );
            }
            assert_eq!(
                classify("request_access", r#"{"clipboardRead":true}"#, observe),
                Disposition::Deny
            );
            assert_eq!(
                classify("app_screenshot", CLICK, observe),
                Disposition::Read
            );
            assert_eq!(classify("screenshot", "{}", observe), Disposition::Review);
            assert_eq!(
                classify("app_click", CLICK, observe),
                if observe {
                    Disposition::Deny
                } else {
                    Disposition::Review
                }
            );
        }
        for raw in [
            r#"{"app":"Mock","window_id":7,"text":"unbound"}"#,
            r#"{"app":"Mock","window_id":7,"coordinate":null,"text":"unbound"}"#,
            r#"{"app":"Mock","window_id":7,"target":"focused","element_index":0,"text":"ambiguous"}"#,
            r#"{"app":"Mock","window_id":7,"element_index":3,"text":"a\nb"}"#,
            r#"{"app":"Mock","window_id":7,"element_index":3,"text":"x\u202ey"}"#,
            r#"{"app":"Mock","text":"abc","element_index":1}"#,
        ] {
            assert_eq!(classify("app_type", raw, false), Disposition::Deny);
        }
        assert_eq!(
            classify(
                "app_key",
                r#"{"app":"Mock","window_id":7,"combo":"Return"}"#,
                false
            ),
            Disposition::Deny
        );
    }

    #[test]
    fn mutations_are_targeted_and_require_explicit_review() {
        for action in ["app_click", "app_focus", "app_scroll", "app_drag"] {
            let mut args: Value = serde_json::from_str(CLICK).unwrap();
            if action == "app_scroll" {
                args["dy"] = json!(1);
            }
            if action == "app_drag" {
                args["to_coordinate"] = json!([3, 4]);
            }
            assert_eq!(
                classify(action, &args.to_string(), false),
                Disposition::Review
            );
            assert_eq!(
                classify(
                    action,
                    r#"{"app":"Mock","window_id":7,"target":"focused"}"#,
                    false
                ),
                Disposition::Deny
            );
        }
        let input = r#"{"app":"Mock","window_id":7,"element_index":3,"text":"demo"}"#;
        assert_eq!(classify("app_type", input, false), Disposition::Review);
        assert_eq!(classify("app_type", input, true), Disposition::Deny);
        assert_eq!(
            classify("open_application", r#"{"app":"mock://action"}"#, false),
            Disposition::Deny
        );
    }

    #[test]
    fn reject_ambiguous_or_extended_inputs() {
        for extra in [
            json!({"element_index":-1}),
            json!({"target":"focused"}),
            json!({"count":4}),
            json!({"button":"right"}),
            json!({"actions":[]}),
            json!({"coordinate":[-1,2]}),
            json!({"window_id":0}),
        ] {
            let mut args: Value = serde_json::from_str(CLICK).unwrap();
            args.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            assert_eq!(
                classify("app_click", &args.to_string(), false),
                Disposition::Deny
            );
        }
        assert_eq!(
            classify(
                "app_key",
                r#"{"app":"a","coordinate":[1,1],"window_id":1,"combo":"Tab","path":[]}"#,
                false
            ),
            Disposition::Deny
        );
    }

    #[tokio::test(start_paused = true)]
    async fn supervision_expires_even_without_a_tool_and_late_status_cannot_renew() {
        let gate = DesktopAssistance::default();
        let cancel = CancellationToken::new();
        let _lease = gate.begin(42, true, cancel.clone()).unwrap();
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(9)).await;
        assert!(gate.renew(42));
        tokio::time::advance(Duration::from_secs(9)).await;
        assert!(gate.status(7).is_none());
        assert!(!cancel.is_cancelled());
        tokio::time::advance(Duration::from_secs(4)).await;
        tokio::task::yield_now().await;
        assert!(cancel.is_cancelled());
        assert!(gate.status(42).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn status_does_not_extend_action_approval() {
        let gate = DesktopAssistance::default();
        let _lease = gate.begin(42, false, CancellationToken::new()).unwrap();
        let turn = gate.current().unwrap();
        let worker =
            tokio::spawn(async move { turn.authorize("app_click", CLICK.into(), None).await });
        tokio::task::yield_now().await;
        let id = gate.status(42).unwrap()["review"]["id"].as_u64().unwrap();
        for _ in 0..9 {
            assert!(gate.renew(42));
            tokio::time::advance(Duration::from_secs(10)).await;
        }
        assert!(!gate.decide(42, id, true));
        assert!(!worker.await.unwrap());
    }

    #[tokio::test]
    async fn exact_final_input_and_one_off_answer() {
        let gate = DesktopAssistance::default();
        let lease = gate.begin(42, false, CancellationToken::new()).unwrap();
        assert!(gate.begin(43, false, CancellationToken::new()).is_none());
        let turn = gate.current().unwrap();
        let worker =
            tokio::spawn(async move { turn.authorize("app_click", CLICK.into(), None).await });
        tokio::task::yield_now().await;
        let status = gate.status(42).unwrap();
        assert_eq!(status["review"]["input"], CLICK);
        let id = status["review"]["id"].as_u64().unwrap();
        assert!(!gate.decide(43, id, true));
        assert!(!gate.decide(42, id + 1, true));
        assert!(!worker.is_finished());
        assert!(gate.decide(42, id, true));
        assert!(!gate.decide(42, id, true));
        assert!(worker.await.unwrap());
        drop(lease);
        assert!(gate.status(42).is_none());
        let _second = gate.begin(42, true, CancellationToken::new()).unwrap();
        assert!(!gate.decide(42, id, true));
        assert!(
            !gate
                .current()
                .unwrap()
                .authorize("app_click", CLICK.into(), None)
                .await
        );
    }

    #[tokio::test(start_paused = true)]
    async fn cancel_timeout_refusal_and_revocation_close_pending_input() {
        for reason in ["cancel", "timeout", "refuse", "drop", "race", "dispatch"] {
            let gate = DesktopAssistance::default();
            let cancel = CancellationToken::new();
            let lease = gate.begin(1, false, cancel.clone()).unwrap();
            let turn = gate.current().unwrap();
            let dispatch = CancellationToken::new();
            let token = dispatch.clone();
            let task = tokio::spawn(async move {
                turn.authorize("app_click", CLICK.into(), Some(&token))
                    .await
            });
            tokio::task::yield_now().await;
            let id = gate.status(1).unwrap()["review"]["id"].as_u64().unwrap();
            match reason {
                "cancel" => cancel.cancel(),
                "dispatch" => dispatch.cancel(),
                "timeout" => tokio::time::advance(Duration::from_secs(91)).await,
                "drop" => drop(lease),
                "race" => {
                    assert!(gate.decide(1, id, true));
                    cancel.cancel();
                }
                _ => assert!(gate.decide(1, id, false)),
            }
            assert!(!task.await.unwrap(), "{reason}");
            assert!(!gate.decide(1, id, true));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn ordered_stop_retires_review_without_claiming_early_completion() {
        let gate = DesktopAssistance::default();
        let lease = gate.begin(50, false, CancellationToken::new()).unwrap();
        let mut stream = lease.subscribe();
        stream.next().await.unwrap();
        let turn = gate.current().unwrap();
        let worker =
            tokio::spawn(async move { turn.authorize("app_click", CLICK.into(), None).await });
        let request = stream.next().await.unwrap()["review"]["id"]
            .as_u64()
            .unwrap();
        assert!(!gate.request_stop(49));
        assert!(gate.renew(50));
        assert!(gate.request_stop(50));
        assert!(!gate.renew(50));
        assert!(!gate.decide(50, request, true));
        assert!(stream.next().await.is_none());
        assert!(!worker.await.unwrap());
        // The driver still holds the lease while finishing cleanup.
        assert!(gate.request_stop(50));
        assert!(gate.begin(51, true, CancellationToken::new()).is_none());
        drop(lease);
        assert!(!gate.request_stop(50));
        let _next = gate.begin(51, true, CancellationToken::new()).unwrap();
        assert!(!gate.request_stop(50));
        assert!(gate.renew(51));
    }

    #[tokio::test(start_paused = true)]
    async fn snapshots_coalesce_and_never_renew_supervision() {
        let gate = DesktopAssistance::default();
        let lease = gate.begin(41, false, CancellationToken::new()).unwrap();
        let mut stream = lease.subscribe();
        assert_eq!(stream.next().await.unwrap()["blocked"], 0);
        let turn = gate.current().unwrap();
        tokio::time::advance(Duration::from_secs(9)).await;
        turn.block();
        turn.block();
        assert_eq!(stream.next().await.unwrap()["blocked"], 2);
        tokio::time::advance(Duration::from_secs(4)).await;
        assert!(!gate.renew(41));
        assert!(stream.next().await.is_none());
        assert!(!gate.request_stop(9));
        assert!(gate.request_stop(41));
        drop(lease);
        assert!(!gate.request_stop(41));
    }

    #[tokio::test(start_paused = true)]
    async fn review_open_and_withdrawal_are_pushed_but_heartbeats_are_silent() {
        let gate = DesktopAssistance::default();
        let lease = gate.begin(17, false, CancellationToken::new()).unwrap();
        let mut stream = lease.subscribe();
        stream.next().await.unwrap();
        assert!(gate.renew(17));
        assert!(tokio::time::timeout(Duration::from_secs(1), stream.next())
            .await
            .is_err());
        let turn = gate.current().unwrap();
        let worker =
            tokio::spawn(async move { turn.authorize("app_click", CLICK.into(), None).await });
        let review = stream.next().await.unwrap();
        assert_eq!(review["review"]["input"], CLICK);
        worker.abort();
        let _ = worker.await;
        assert!(stream.next().await.unwrap()["review"].is_null());
        drop(lease);
        let _next = gate.begin(18, false, CancellationToken::new()).unwrap();
        assert!(stream.next().await.is_none());
        assert!(!gate.request_stop(17));
        assert!(gate.renew(18));
    }
}
