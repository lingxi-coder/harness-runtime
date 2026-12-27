//! Overlap SDK prompt delivery with PermissionRequest without allowing a fast
//! host reply to execute the tool or persist a grant before the hook settles.
use hooks::response::{AggregateHookResult, HookDecision};
use lingxi_core::host::permission_gate::PermissionOutcome;
use std::sync::{Arc, OnceLock};
use tokio::sync::oneshot;

#[derive(Clone, Copy)]
enum Vote {
    Host,
    FirstReply,
    Hook,
}

fn vote(hook: &AggregateHookResult, protected: bool) -> Vote {
    match hook.decision {
        Some(HookDecision::Block) => Vote::Hook,
        Some(HookDecision::Approve | HookDecision::Allow) if !protected => {
            // A rewritten input or standing rule update is still an approval.
            // It may not supersede a host that already rejected the request.
            Vote::FirstReply
        }
        _ => Vote::Host,
    }
}

struct Prompt {
    vote: oneshot::Receiver<Vote>,
    hook_owns: Arc<OnceLock<()>>,
}

tokio::task_local! {
    // Scoped only around the transport future, never the hook or a sibling prompt.
    static STDIO_HOOK: std::cell::RefCell<Option<Prompt>>;
}

/// Called by the stdio prompt immediately after enqueueing can_use_tool.
/// Keep a reply buffered until this resolves, including any permission updates.
pub async fn stdio_hook_owns_prompt(
    withdraw_pending: impl std::future::Future<Output = bool>,
) -> bool {
    let Some(prompt) = STDIO_HOOK.try_with(|slot| slot.take()).ok().flatten() else {
        return false;
    };
    let owns = match prompt.vote.await {
        Ok(Vote::Host) => false,
        Ok(Vote::FirstReply) => withdraw_pending.await,
        Ok(Vote::Hook) | Err(_) => {
            let _ = withdraw_pending.await;
            true
        }
    };
    if owns {
        let _ = prompt.hook_owns.set(());
    }
    owns
}

pub(super) async fn resolve(
    concurrent: bool,
    protected: bool,
    hook: impl std::future::Future<Output = AggregateHookResult>,
    host: impl std::future::Future<Output = PermissionOutcome>,
) -> (AggregateHookResult, Option<PermissionOutcome>) {
    if !concurrent {
        let result = hook.await;
        let outcome = if matches!(vote(&result, protected), Vote::Host) {
            Some(host.await)
        } else {
            None
        };
        return (result, outcome);
    }
    let (tx, rx) = oneshot::channel();
    let hook_owns = Arc::new(OnceLock::new());
    let prompt = Prompt {
        vote: rx,
        hook_owns: hook_owns.clone(),
    };
    let (outcome, result) = tokio::join!(
        biased;
        STDIO_HOOK.scope(std::cell::RefCell::new(Some(prompt)), host),
        async {
            let result = hook.await;
            let _ = tx.send(vote(&result, protected));
            result
        }
    );
    (result, hook_owns.get().is_none().then_some(outcome))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(decision: HookDecision) -> AggregateHookResult {
        AggregateHookResult {
            decision: Some(decision),
            ..Default::default()
        }
    }

    fn host_answer() -> PermissionOutcome {
        PermissionOutcome::Deny {
            reason: "host".into(),
        }
    }

    #[tokio::test]
    async fn native_358_permission_request_holds_host_updates_until_hook_settles() {
        for (decision, unanswered, hook_wins) in [
            (HookDecision::Approve, true, true),
            (HookDecision::Approve, false, false),
            (HookDecision::Block, false, true),
            (HookDecision::Block, true, true),
            (HookDecision::Continue, false, false),
        ] {
            let mut mapped = false;
            let (sent, sent_rx) = oneshot::channel();
            let (done, mut done_rx) = oneshot::channel();
            let hook = async {
                sent_rx.await.unwrap();
                done.send(()).unwrap();
                answer(decision)
            };
            let host = async {
                sent.send(()).unwrap();
                let owned = stdio_hook_owns_prompt(async { unanswered }).await;
                done_rx.try_recv().expect("hook must settle before mapping");
                if !owned {
                    mapped = true;
                }
                host_answer()
            };
            let (_, outcome) = resolve(true, false, hook, host).await;
            assert_eq!(outcome.is_none(), hook_wins);
            assert_eq!(mapped, !hook_wins);
        }
        assert!(!stdio_hook_owns_prompt(async { true }).await);
    }

    #[tokio::test]
    async fn native_358_permission_request_rewrite_cannot_revive_a_host_denial() {
        let mut approval = answer(HookDecision::Allow);
        approval.modified_input = Some("updated".into());
        approval.permission_updates.push("grant".into());
        let host = async {
            assert!(!stdio_hook_owns_prompt(async { false }).await);
            host_answer()
        };
        let (_, outcome) = resolve(true, false, async { approval.clone() }, host).await;
        assert!(matches!(outcome, Some(PermissionOutcome::Deny { .. })));
        // A wrapper that denied before entering stdio owns its outcome too.
        let (_, outcome) = resolve(true, false, async { approval }, async { host_answer() }).await;
        assert!(matches!(outcome, Some(PermissionOutcome::Deny { .. })));
    }

    #[tokio::test]
    async fn native_358_permission_request_keeps_other_transports_hook_first() {
        let hook = async { answer(HookDecision::Approve) };
        let host = async { panic!("a standing hook allow must not prompt a legacy host") };
        assert!(resolve(false, false, hook, host).await.1.is_none());
        let hook = async { answer(HookDecision::Approve) };
        let host = async { host_answer() };
        assert!(resolve(false, true, hook, host).await.1.is_some());
    }
}
