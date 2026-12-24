//! Session ownership for nonblocking Goal proposals and their queued kickoff.

use super::ConversationOrchestrator;
use lingxi_core::session::GoalOrigin;
use lingxi_core::types::utf16_json::Utf16JsonProjection;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::SystemTime;
use tokio_util::sync::CancellationToken;

pub(crate) struct GoalProposalRuntime {
    state: Mutex<ProposalGeneration>,
    pub(crate) workspace_trust:
        std::sync::OnceLock<std::sync::Arc<dyn lingxi_core::host::goal::GoalWorkspaceTrust>>,
}

struct ProposalGeneration {
    epoch: u64,
    closed: bool,
    cancel: CancellationToken,
    queued_origin: Option<(Utf16JsonProjection, GoalOrigin, String)>,
    queued_ids: HashMap<String, Option<SystemTime>>,
}

impl Default for GoalProposalRuntime {
    fn default() -> Self {
        Self {
            workspace_trust: std::sync::OnceLock::new(),
            state: Mutex::new(ProposalGeneration {
                epoch: 0,
                closed: false,
                cancel: CancellationToken::new(),
                queued_origin: None,
                queued_ids: HashMap::new(),
            }),
        }
    }
}

impl Drop for GoalProposalRuntime {
    fn drop(&mut self) {
        self.state
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .cancel
            .cancel();
    }
}

impl ConversationOrchestrator {
    /// Bind native workspace trust for Goal before restoring a conversation.
    pub fn bind_goal_workspace_trust(
        &self,
        trust: std::sync::Arc<dyn lingxi_core::host::goal::GoalWorkspaceTrust>,
    ) {
        let _ = self
            .lifecycle_runtime
            .goal_proposal
            .workspace_trust
            .set(trust);
    }

    pub(crate) async fn goal_workspace_allows_continuation(&self) -> bool {
        use lingxi_core::host::OrchestratorHandle;
        self.goal_workspace_trust().is_none() || self.goal_workspace_trusted().await
    }

    /// Whether the owning host can enqueue a proposal through its ordinary
    /// between-turn slash-command lifecycle.
    #[must_use]
    pub fn goal_proposal_queue_available(&self) -> bool {
        !self
            .lifecycle_runtime
            .goal_proposal
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .closed
            && self
                .mid_turn_input
                .get()
                .is_some_and(|source| source.supports_goal_proposals())
    }

    /// Capture the mounted session generation without retaining the session.
    #[must_use]
    pub fn goal_proposal_scope(&self) -> (u64, CancellationToken) {
        let state = self
            .lifecycle_runtime
            .goal_proposal
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (state.epoch, state.cancel.clone())
    }

    pub(crate) fn invalidate_goal_proposals(&self) {
        let mut state = self
            .lifecycle_runtime
            .goal_proposal
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.cancel.cancel();
        state.epoch = state.epoch.wrapping_add(1);
        state.cancel = CancellationToken::new();
        if state.closed {
            state.cancel.cancel();
        }
        state.queued_origin = None;
        state.queued_ids.clear();
    }

    /// Permanently retire proposal approval and queue admission before host
    /// teardown starts. Retained handles and later session resets cannot reopen it.
    pub fn close_goal_proposal_admission(&self) {
        let mut state = self
            .lifecycle_runtime
            .goal_proposal
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !state.closed {
            state.closed = true;
            state.epoch = state.epoch.wrapping_add(1);
        }
        state.cancel.cancel();
        state.queued_origin = None;
        state.queued_ids.clear();
    }

    /// Claim an internally queued proposal exactly once in the host's owned
    /// slash-dispatch slot. Retired session generations cannot claim a kickoff.
    #[must_use]
    pub async fn claim_queued_goal_proposal(&self, id: &str) -> bool {
        let session = self.session.lock().await;
        let mut state = self
            .lifecycle_runtime
            .goal_proposal
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        !state.closed
            && !state.cancel.is_cancelled()
            && state.queued_ids.remove(id).is_some_and(|expected| {
                expected.is_none_or(|expected| {
                    session
                        .active_goal
                        .as_ref()
                        .is_some_and(|goal| goal.set_at == expected)
                })
            })
    }

    pub(crate) fn take_queued_goal_origin(&self, condition: &Utf16JsonProjection) -> GoalOrigin {
        let mut state = self
            .lifecycle_runtime
            .goal_proposal
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state
            .queued_origin
            .as_ref()
            .is_some_and(|(queued, _, _)| queued == condition)
        {
            state
                .queued_origin
                .take()
                .expect("matching queued origin exists")
                .1
        } else {
            GoalOrigin::User
        }
    }

    /// Pause the session's current goal without removing its Stop evaluator.
    ///
    /// # Errors
    /// Fails when the active goal cannot be paused by this model turn.
    pub async fn pause_active_goal(
        &self,
        reason: &Utf16JsonProjection,
        expected_epoch: u64,
    ) -> Result<Utf16JsonProjection, String> {
        let reason = normalize_pause_reason(reason);
        let condition = {
            let _transition = self.lifecycle_runtime.goal_transition.lock().await;
            let mut session = self.session.lock().await;
            let (epoch, cancel) = self.goal_proposal_scope();
            if epoch != expected_epoch || cancel.is_cancelled() {
                return Err("The goal belongs to a previous session.".into());
            }
            let goal = session
                .active_goal
                .as_mut()
                .ok_or("No session goal is active, so there is nothing to pause.")?;
            if goal.paused_reason.is_some() {
                return Err("The goal is already paused.".into());
            }
            let turn_started_at = *self.lifecycle_runtime.goal_turn_started_at.lock().unwrap();
            if goal.iterations == 0 && goal.set_at > turn_started_at {
                return Err("The goal was set during this turn and has not been checked yet, so it was not paused. GetGoal shows it.".into());
            }
            if reason.is_empty() {
                return Err("The reason is empty once whitespace and invisible characters are removed. Give a visible reason.".into());
            }
            goal.paused_reason = Some(lingxi_core::session::GoalPause::Model(reason.clone()));
            self.reset_goal_interruption();
            goal.condition.clone()
        };
        self.emit_goal_detail_notice(
            "Goal paused · send a message to continue, or run /goal clear",
            &format!("Claude's reason: {reason}"),
        )
        .await;
        Ok(condition)
    }

    /// Publish the short notice and wrapped detail for a model-owned Goal operation.
    pub async fn emit_goal_detail_notice(&self, heading: &str, detail: &str) {
        let mut notice = heading.to_owned();
        for line in wrap_goal_notice(detail) {
            notice.push_str("\n│ ");
            notice.push_str(&line);
        }
        self.output.emit_system_notice(&notice.into(), false).await;
    }

    /// Publish an already activated proposal as an ordinary automatic prompt.
    ///
    /// # Errors
    /// Fails when the session queue is unavailable or its generation was retired.
    pub async fn queue_goal_approval_message(
        &self,
        condition: Utf16JsonProjection,
        set_at: SystemTime,
        epoch: u64,
    ) -> Result<(), String> {
        self.enqueue_goal_proposal_message(
            condition,
            GoalOrigin::ProposalApproved,
            epoch,
            Some(set_at),
        )
        .await
    }

    /// Whether a queued manual goal command requires asking before direct set.
    pub async fn has_queued_manual_goal(&self) -> bool {
        if let Some(source) = self.mid_turn_input.get() {
            source.has_queued_manual_goal().await
        } else {
            false
        }
    }

    /// Queue the ordinary `/goal` command. This does not mutate the active goal;
    /// the normal command dispatcher owns activation, hooks and persistence.
    ///
    /// # Errors
    /// Fails when the session has no real queue, or its generation was retired.
    pub async fn queue_goal_proposal_kickoff(
        &self,
        condition: Utf16JsonProjection,
        origin: GoalOrigin,
        epoch: u64,
    ) -> Result<(), String> {
        self.enqueue_goal_proposal_message(condition, origin, epoch, None)
            .await
    }

    async fn enqueue_goal_proposal_message(
        &self,
        condition: Utf16JsonProjection,
        origin: GoalOrigin,
        epoch: u64,
        activated_at: Option<SystemTime>,
    ) -> Result<(), String> {
        let source = self
            .mid_turn_input
            .get()
            .filter(|source| source.supports_goal_proposals())
            .ok_or_else(|| "Goal proposals need an interactive session to render the approval prompt; none is available here.".to_owned())?;
        let id = format!("goal-proposal:{}", uuid::Uuid::new_v4());
        let cancel = {
            let mut state = self
                .lifecycle_runtime
                .goal_proposal
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.closed || state.epoch != epoch || state.cancel.is_cancelled() {
                return Err("The goal proposal belongs to a previous session.".into());
            }
            if activated_at.is_none() {
                state.queued_origin = Some((condition.clone(), origin, id.clone()));
            }
            state.queued_ids.insert(id.clone(), activated_at);
            state.cancel.clone()
        };
        let prefix = if activated_at.is_some() {
            "Goal set: "
        } else {
            "/goal "
        };
        let mut units = prefix.encode_utf16().collect::<Vec<_>>();
        units.extend(condition.string_units("").unwrap_or_default());
        let body = Utf16JsonProjection::root_string(String::from_utf16_lossy(&units), units)
            .expect("goal command is a source string");
        let result = source
            .enqueue_goal_proposal(id.clone(), body, origin, cancel)
            .await;
        if result.is_err() {
            let mut state = self
                .lifecycle_runtime
                .goal_proposal
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.queued_ids.remove(&id);
            if state
                .queued_origin
                .as_ref()
                .is_some_and(|(_, _, queued)| queued == &id)
            {
                state.queued_origin = None;
            }
        }
        result
    }
}

fn normalize_pause_reason(reason: &Utf16JsonProjection) -> String {
    let cleaned = lingxi_core::host::goal::canonicalize_goal_proposal_condition(
        &reason.string_units("").unwrap_or_default(),
    );
    let mut normalized = String::with_capacity(cleaned.len());
    for word in cleaned.split(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{2800}') {
        if word.is_empty() {
            continue;
        }
        if !normalized.is_empty() {
            normalized.push(' ');
        }
        normalized.push_str(word);
    }
    normalized
}

fn wrap_goal_notice(text: &str) -> Vec<String> {
    use unicode_segmentation::UnicodeSegmentation;
    use unicode_width::UnicodeWidthStr;
    const COLUMNS: usize = 48;
    let mut lines = Vec::new();
    let mut line = String::new();
    let mut width = 0;
    for word in text.split(' ') {
        let word_width = word.width();
        if width != 0 && width + 1 + word_width > COLUMNS {
            lines.push(std::mem::take(&mut line));
            width = 0;
        }
        if width != 0 {
            line.push(' ');
            width += 1;
        }
        for cluster in word.graphemes(true) {
            let next = cluster.width();
            if width + next > COLUMNS {
                lines.push(std::mem::take(&mut line));
                width = 0;
            }
            line.push_str(cluster);
            width += next;
        }
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{
        noop_hook_executor, MockApiClient, MockOutputStream, NoOpPermissionGate,
        StaticMemoryProvider,
    };
    use lingxi_core::host::OrchestratorHandle;
    use std::sync::Arc;

    #[test]
    fn pause_reason_collapses_only_visible_word_boundaries() {
        let reason = Utf16JsonProjection::from(" \tfirst\u{2800}\n  second\u{200b}  ");
        assert_eq!(normalize_pause_reason(&reason), "first second");
        assert!(normalize_pause_reason(&Utf16JsonProjection::from("\u{200b}\u{2800} ")).is_empty());
    }

    #[derive(Default)]
    struct Queue(Mutex<Vec<(String, Utf16JsonProjection, GoalOrigin, CancellationToken)>>);

    #[async_trait::async_trait]
    impl crate::prompt::mid_turn_input::MidTurnInputSource for Queue {
        fn supports_goal_proposals(&self) -> bool {
            true
        }
        async fn enqueue_goal_proposal(
            &self,
            id: String,
            body: Utf16JsonProjection,
            origin: GoalOrigin,
            cancel: CancellationToken,
        ) -> Result<(), String> {
            self.0.lock().unwrap().push((id, body, origin, cancel));
            Ok(())
        }
        async fn take_mid_turn_input(&self) -> Option<Utf16JsonProjection> {
            None
        }
    }

    fn fixture() -> (Arc<ConversationOrchestrator>, Arc<Queue>) {
        let queue = Arc::new(Queue::default());
        let owner = ConversationOrchestrator::new(
            crate::OrchestratorConfig {
                interactive_session: true,
                ..Default::default()
            },
            Arc::new(MockApiClient::new(vec![])),
            Arc::new(tool_api::ToolRegistry::new()),
            noop_hook_executor(),
            Arc::new(NoOpPermissionGate),
            Arc::new(MockOutputStream::new()),
            Arc::new(StaticMemoryProvider::empty()),
            std::env::temp_dir(),
        )
        .with_mid_turn_input(queue.clone());
        (ConversationOrchestrator::into_shared(owner), queue)
    }

    #[tokio::test]
    async fn proposal_kickoff_keeps_existing_goal_until_claimed_command_runs() {
        let (owner, queue) = fixture();
        owner.set_active_goal(&"old goal".into()).await;
        let (epoch, _) = owner.goal_proposal_scope();
        owner
            .queue_goal_proposal_kickoff("new goal".into(), GoalOrigin::ProposalDirect, epoch)
            .await
            .unwrap();
        assert_eq!(
            owner
                .get_active_goal()
                .await
                .unwrap()
                .condition
                .string_at(""),
            Some("old goal")
        );
        let queued = queue.0.lock().unwrap();
        assert_eq!(queued[0].1.string_at(""), Some("/goal new goal"));
        assert_eq!(queued[0].2, GoalOrigin::ProposalDirect);
        let id = queued[0].0.clone();
        drop(queued);
        assert!(owner.claim_goal_proposal(&id).await);
        assert!(!owner.claim_goal_proposal(&id).await);
        owner.set_active_goal(&"new goal".into()).await;
        assert_eq!(
            owner
                .session
                .lock()
                .await
                .active_goal
                .as_ref()
                .unwrap()
                .origin,
            GoalOrigin::ProposalDirect
        );
        owner.set_active_goal(&"new goal".into()).await;
        assert_eq!(
            owner
                .session
                .lock()
                .await
                .active_goal
                .as_ref()
                .unwrap()
                .origin,
            GoalOrigin::User,
            "the staged origin is consumed once for the matching condition"
        );
    }

    #[tokio::test]
    async fn session_retirement_invalidates_dequeued_proposal_identity_and_timer() {
        let (owner, queue) = fixture();
        let (epoch, token) = owner.goal_proposal_scope();
        owner
            .queue_goal_proposal_kickoff("goal".into(), GoalOrigin::ProposalApproved, epoch)
            .await
            .unwrap();
        let id = queue.0.lock().unwrap()[0].0.clone();
        owner.invalidate_goal_proposals();
        assert!(token.is_cancelled());
        assert!(!owner.claim_goal_proposal(&id).await);
        assert_eq!(
            owner.take_queued_goal_origin(&"goal".into()),
            GoalOrigin::User
        );
        assert!(owner
            .queue_goal_proposal_kickoff("stale".into(), GoalOrigin::ProposalApproved, epoch)
            .await
            .is_err());
        assert_eq!(queue.0.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn rejected_goal_set_consumes_only_the_matching_proposal_origin() {
        let (owner, _) = fixture();
        let (epoch, _) = owner.goal_proposal_scope();
        owner
            .queue_goal_proposal_kickoff(
                "approved condition".into(),
                GoalOrigin::ProposalApproved,
                epoch,
            )
            .await
            .unwrap();
        owner.retire_goal_set_origin(&"unrelated".into()).await;
        owner
            .retire_goal_set_origin(&"approved condition".into())
            .await;
        owner.set_active_goal(&"approved condition".into()).await;
        assert_eq!(
            owner
                .session
                .lock()
                .await
                .active_goal
                .as_ref()
                .unwrap()
                .origin,
            GoalOrigin::User
        );
    }

    #[tokio::test]
    async fn ordinary_goal_clear_keeps_pending_proposal_valid() {
        let (owner, queue) = fixture();
        owner.set_active_goal(&"old".into()).await;
        let (epoch, token) = owner.goal_proposal_scope();
        owner
            .queue_goal_proposal_kickoff("new".into(), GoalOrigin::ProposalApproved, epoch)
            .await
            .unwrap();
        owner.clear_active_goal().await;
        assert!(!token.is_cancelled());
        let id = queue.0.lock().unwrap()[0].0.clone();
        assert!(owner.claim_goal_proposal(&id).await);
        owner.set_active_goal(&"new".into()).await;
        assert_eq!(
            owner
                .session
                .lock()
                .await
                .active_goal
                .as_ref()
                .unwrap()
                .origin,
            GoalOrigin::ProposalApproved
        );
    }

    #[tokio::test]
    async fn host_teardown_permanently_closes_proposals_even_after_a_session_reset() {
        let (owner, queue) = fixture();
        let (epoch, cancel) = owner.goal_proposal_scope();
        owner
            .queue_goal_proposal_kickoff(
                "before teardown".into(),
                GoalOrigin::ProposalDirect,
                epoch,
            )
            .await
            .unwrap();
        let id = queue.0.lock().unwrap()[0].0.clone();
        owner.close_background_producer_admission();
        assert!(cancel.is_cancelled());
        assert!(!owner.goal_proposal_queue_available());
        assert!(!owner.claim_goal_proposal(&id).await);
        owner.clear_session().await.unwrap();
        let (new_epoch, new_cancel) = owner.goal_proposal_scope();
        assert!(new_cancel.is_cancelled());
        assert!(!owner.goal_proposal_queue_available());
        assert!(owner
            .queue_goal_proposal_kickoff(
                "after teardown".into(),
                GoalOrigin::ProposalApproved,
                new_epoch
            )
            .await
            .is_err());
        assert_eq!(queue.0.lock().unwrap().len(), 1);
    }
}
