//! [`DesktopForkResumeGate`] — the production forked-skill resume gate.
//!
//! Wires the three pieces the check needs, which live in three different
//! places: the scoping sidecars on disk (`session::forked_skill`), the fork
//! identity the live task record carries (threaded in by the caller), and the
//! skill registry that says whether the named skill is STILL fork-capable.
//!
//! The gate is consulted by [`tasks::handlers::LocalAgentHandler`] before it
//! resumes a parked background agent. It refuses in six distinct states, each
//! carrying claude-code's byte-exact reason and message — see
//! [`session::forked_skill::check_scoping_provenance`] and
//! [`session::forked_skill::check_fork_capable`].

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use lingxi_core::host::fork_resume_gate::ForkResumeGate;
use lingxi_core::types::utf16_json::Utf16JsonProjection;

/// Resolves whether a skill name still names a FORK-CAPABLE skill.
///
/// Claude's test is `command.type === "prompt" && (context === "fork" ||
/// getContext !== undefined)` — a skill deleted, renamed, or edited to drop
/// `context: fork` no longer supplies the lists the fork ran under.
#[async_trait]
pub trait ForkCapableSkills: Send + Sync {
    /// Whether `skill_name` currently resolves to a fork-capable skill.
    async fn is_fork_capable(
        &self,
        skill_name: &Utf16JsonProjection,
        identity: Option<&lingxi_core::host::SlashSkillIdentity>,
        human: bool,
    ) -> bool;
}

/// A [`ForkCapableSkills`] backed by the live [`CommandRegistry`], bound AFTER
/// construction.
///
/// The `LocalAgentHandler` (and therefore its gate) is registered before the
/// command registry exists — the same registration cycle
/// `RegistryStatusSink` solves — so this holds a set-once cell bound at the
/// composition root once the registry is built.
///
/// An UNBOUND cell reports NOT fork-capable, which refuses the resume. That is
/// the fail-closed direction: a gate that cannot consult the registry must not
/// wave a forked skill through.
#[derive(Default)]
pub struct RegistryForkCapableSkills {
    listing: std::sync::OnceLock<super::skill_loader::BotListing>,
    registry: std::sync::OnceLock<Arc<tokio::sync::RwLock<command_api::CommandRegistry>>>,
}

impl RegistryForkCapableSkills {
    /// A new, unbound resolver.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub(super) fn bind_listing(&self, listing: super::skill_loader::BotListing) {
        let _ = self.listing.set(listing);
    }

    /// Bind the live registry. Idempotent — a second bind is ignored.
    pub fn bind(&self, registry: Arc<tokio::sync::RwLock<command_api::CommandRegistry>>) {
        let _ = self.registry.set(registry);
    }
}

#[async_trait]
impl ForkCapableSkills for RegistryForkCapableSkills {
    async fn is_fork_capable(
        &self,
        skill_name: &Utf16JsonProjection,
        identity: Option<&lingxi_core::host::SlashSkillIdentity>,
        human: bool,
    ) -> bool {
        let Some(registry) = self.registry.get() else {
            return false;
        };
        let listing = match self.listing.get() {
            Some(live) => live.current().await,
            None => Default::default(),
        };
        let reg = registry.read().await;
        // Claude's test: the command must still resolve, and still declare
        // fork execution. A renamed / deleted / edited-to-inline skill fails.
        let (cmd, explicit) = match identity {
            Some(id) => {
                let Some(saved) = super::skill_catalog::saved_command(&reg, &id.name, &id.path)
                else {
                    return false;
                };
                // The initial prompt is already expanded with the old resource path.
                // A moved ZIP must be relaunched rather than using stale assets.
                if saved.moved.is_some() {
                    return false;
                }
                let descriptor = super::skill_loader::to_descriptor(saved.command, None);
                let explicit = id.definition_sha256 == Some(descriptor.fork_digest(true));
                if !explicit && id.definition_sha256 != Some(descriptor.fork_digest(false)) {
                    return false;
                }
                (Some(saved.command), explicit)
            }
            None => (reg.resolve(skill_name), false),
        };
        cmd.filter(|cmd| {
            cmd.is_enabled
                && reg.execution_allowed(cmd)
                && ((human
                    && explicit
                    && cmd.disable_model_invocation
                    && cmd.user_invocable != Some(false))
                    || (reg.session_skill_allowed(cmd) && listing.allows(cmd)))
        })
        .and_then(|cmd| match &cmd.kind {
            command_api::SlashCommandKind::Markdown { frontmatter, .. }
            | command_api::SlashCommandKind::Plugin { frontmatter, .. }
            | command_api::SlashCommandKind::Bundled { frontmatter, .. } => {
                Some(frontmatter.context.as_deref() == Some("fork"))
            }
            _ => None,
        })
        .unwrap_or(false)
    }
}

/// The production gate.
pub struct DesktopForkResumeGate {
    /// This session's `subagents/` directory — where each background agent's
    /// transcript lives, and therefore where its scoping sidecars sit (beside
    /// `agent-<id>.jsonl`).
    pub subagents_dir: PathBuf,
    /// The live skill registry.
    pub skills: Arc<dyn ForkCapableSkills>,
}

#[async_trait]
impl ForkResumeGate for DesktopForkResumeGate {
    async fn check_resume(
        &self,
        id: lingxi_core::types::AgentId,
        name: Option<&Utf16JsonProjection>,
    ) -> Result<(), String> {
        self.check_scoped(id, name, false).await
    }

    async fn check_human_resume(
        &self,
        id: lingxi_core::types::AgentId,
        name: Option<&Utf16JsonProjection>,
    ) -> Result<(), String> {
        self.check_scoped(id, name, true).await
    }
}

impl DesktopForkResumeGate {
    async fn check_scoped(
        &self,
        agent_id: lingxi_core::types::AgentId,
        task_forked_skill_name: Option<&Utf16JsonProjection>,
        human: bool,
    ) -> Result<(), String> {
        let jsonl = session::forked_skill::agent_transcript_path(
            &self.subagents_dir,
            &agent_id.to_string(),
        );
        let status = session::forked_skill::read_scoping(&jsonl).await;

        // The provenance marker is only consulted on the COLD path (no live
        // task record to corroborate against), so read it only when it can
        // matter — a hot resume of an ordinary agent stays one stat call.
        let witness = if task_forked_skill_name.is_none()
            && matches!(status, session::forked_skill::ScopingStatus::Valid(_))
        {
            session::forked_skill::read_marker_skill_name(&jsonl).await
        } else {
            None
        };

        let label = agent_id.to_string();
        let scoping = session::forked_skill::check_scoping_provenance(
            &label,
            &status,
            task_forked_skill_name,
            witness.as_ref(),
        )
        .map_err(|r| r.message)?;

        // Not a forked skill — resume normally.
        let Some(scoping) = scoping else {
            return Ok(());
        };

        let capable = self
            .skills
            .is_fork_capable(&scoping.skill_name, scoping.identity.as_ref(), human)
            .await;
        session::forked_skill::check_fork_capable(&label, &scoping.skill_name, capable)
            .map_err(|r| r.message)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use session::forked_skill::{write_fork_records, ForkedSkillScoping};

    #[tokio::test]
    async fn manual_fork_requires_explicit_human_resume_and_unchanged_tool_policy() {
        let resolver = RegistryForkCapableSkills::new();
        let registry = Arc::new(tokio::sync::RwLock::new(command_api::CommandRegistry::new()));
        resolver.bind(registry.clone());
        let name = Utf16JsonProjection::from("manual");
        let build = |tool: &str| {
            let file = command_api::parse_skill_command_markdown(
                &format!("---\ncontext: fork\ndisable-model-invocation: true\nallowed-tools: {tool}\n---\nRun"),
                "/skills/manual/SKILL.md".into(),
                "/skills/manual".into(),
                command_api::CommandSource::Plugin,
            );
            command_api::build_skill_command(&file, command_api::CommandSource::Plugin)
        };
        let command = build("Read");
        let identity = lingxi_core::host::SlashSkillIdentity {
            name: name.clone(),
            path: command.skill_root.clone().unwrap(),
            definition_sha256: Some(
                crate::desktop::skill_loader::to_descriptor(&command, None).fork_digest(true),
            ),
        };
        registry.write().await.register_command(command);
        assert!(resolver.is_fork_capable(&name, Some(&identity), true).await);
        assert!(
            !resolver
                .is_fork_capable(&name, Some(&identity), false)
                .await
        );
        registry.write().await.register_command(build("Grep"));
        assert!(!resolver.is_fork_capable(&name, Some(&identity), true).await);
    }

    #[tokio::test]
    async fn fork_restore_uses_the_published_bot_filter_and_live_registry() {
        let resolver = RegistryForkCapableSkills::new();
        let registry = Arc::new(tokio::sync::RwLock::new(command_api::CommandRegistry::new()));
        resolver.bind(registry.clone());
        let name = Utf16JsonProjection::from("fork-sample");
        let file = command_api::parse_skill_command_markdown(
            "---\ncontext: fork\ndescription: Example\n---\nRun",
            "/skills/fork-sample/SKILL.md".into(),
            "/skills/fork-sample".into(),
            command_api::CommandSource::Plugin,
        );
        let command = command_api::build_skill_command(&file, command_api::CommandSource::Plugin);
        let mut identity = lingxi_core::host::SlashSkillIdentity {
            name: name.clone(),
            path: command.skill_root.clone().unwrap(),
            definition_sha256: Some(
                crate::desktop::skill_loader::to_descriptor(&command, None).fork_digest(false),
            ),
        };
        registry.write().await.register_command(command);
        assert!(
            resolver
                .is_fork_capable(&name, Some(&identity), false)
                .await
        );
        identity.definition_sha256 = Some([0; 32]);
        assert!(
            !resolver
                .is_fork_capable(&name, Some(&identity), false)
                .await
        );
        assert!(resolver.is_fork_capable(&name, None, false).await);
        registry.write().await.set_session_skill_filter(|_| false);
        assert!(!resolver.is_fork_capable(&name, None, false).await);
        registry.write().await.set_session_skill_filter(|_| true);
        assert!(resolver.is_fork_capable(&name, None, false).await);
    }

    struct Skills(bool);
    #[async_trait]
    impl ForkCapableSkills for Skills {
        async fn is_fork_capable(
            &self,
            _skill_name: &Utf16JsonProjection,
            _: Option<&lingxi_core::host::SlashSkillIdentity>,
            _: bool,
        ) -> bool {
            self.0
        }
    }

    fn gate(dir: &std::path::Path, capable: bool) -> DesktopForkResumeGate {
        DesktopForkResumeGate {
            subagents_dir: dir.to_path_buf(),
            skills: Arc::new(Skills(capable)),
        }
    }

    fn scoping(skill: &str) -> ForkedSkillScoping {
        ForkedSkillScoping {
            skill_name: skill.into(),
            attribution_name: skill.into(),
            effort: None,
            identity: None,
            frozen_command_denies: None,
        }
    }

    /// An agent that never forked resumes untouched — the gate must not become
    /// a tax on every background agent.
    #[tokio::test]
    async fn an_ordinary_agent_resumes() {
        let dir = tempfile::tempdir().unwrap();
        let id = lingxi_core::types::AgentId::new();
        assert!(gate(dir.path(), true).check_resume(id, None).await.is_ok());
    }

    /// The happy path: the record is on disk, the task record agrees, and the
    /// skill is still fork-capable.
    #[tokio::test]
    async fn a_corroborated_fork_resumes() {
        let dir = tempfile::tempdir().unwrap();
        let id = lingxi_core::types::AgentId::new();
        write_fork_records(
            &session::forked_skill::agent_transcript_path(dir.path(), &id.to_string()),
            &scoping("review"),
        )
        .await
        .unwrap();
        assert!(gate(dir.path(), true)
            .check_resume(id, Some(&"review".into()))
            .await
            .is_ok());
    }

    /// Deleting the scoping record does NOT downgrade the fork to an unscoped
    /// resume — the provenance marker survives and turns the deletion into a
    /// refusal. This is the whole reason the marker exists.
    #[tokio::test]
    async fn deleting_the_scoping_record_refuses_rather_than_widening() {
        let dir = tempfile::tempdir().unwrap();
        let id = lingxi_core::types::AgentId::new();
        let jsonl = session::forked_skill::agent_transcript_path(dir.path(), &id.to_string());
        write_fork_records(&jsonl, &scoping("review"))
            .await
            .unwrap();
        tokio::fs::remove_file(session::forked_skill::forked_skill_paths(&jsonl).scoping)
            .await
            .unwrap();

        let err = gate(dir.path(), true)
            .check_resume(id, Some(&"review".into()))
            .await
            .unwrap_err();
        assert!(
            err.contains("ran as a forked skill but its scoping record is missing"),
            "{err}"
        );
    }

    /// A scoping record naming a DIFFERENT skill than the task record belongs
    /// to a different fork; resuming under it would apply the wrong scoping.
    #[tokio::test]
    async fn a_mismatched_identity_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let id = lingxi_core::types::AgentId::new();
        write_fork_records(
            &session::forked_skill::agent_transcript_path(dir.path(), &id.to_string()),
            &scoping("review"),
        )
        .await
        .unwrap();
        let err = gate(dir.path(), true)
            .check_resume(id, Some(&"deploy".into()))
            .await
            .unwrap_err();
        assert!(err.contains("does not match its task record"), "{err}");
    }

    /// A skill edited to drop `context: fork` no longer supplies the lists the
    /// fork ran under, so there is nothing to re-establish.
    #[tokio::test]
    async fn a_skill_that_lost_fork_capability_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let id = lingxi_core::types::AgentId::new();
        write_fork_records(
            &session::forked_skill::agent_transcript_path(dir.path(), &id.to_string()),
            &scoping("review"),
        )
        .await
        .unwrap();
        let err = gate(dir.path(), false)
            .check_resume(id, Some(&"review".into()))
            .await
            .unwrap_err();
        assert!(
            err.contains("no longer resolves to a fork-capable skill"),
            "{err}"
        );
    }

    /// A corrupt record is a refusal, never "this agent never forked".
    #[tokio::test]
    async fn a_corrupt_record_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let id = lingxi_core::types::AgentId::new();
        let jsonl = session::forked_skill::agent_transcript_path(dir.path(), &id.to_string());
        tokio::fs::write(
            session::forked_skill::forked_skill_paths(&jsonl).scoping,
            "{ not json",
        )
        .await
        .unwrap();
        let err = gate(dir.path(), true)
            .check_resume(id, None)
            .await
            .unwrap_err();
        assert!(
            err.contains("malformed forked-skill scoping record"),
            "{err}"
        );
    }

    /// COLD path — no live task record. The provenance marker is the only
    /// witness, so a planted scoping record with no marker is refused.
    #[tokio::test]
    async fn a_cold_resume_without_a_witness_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let id = lingxi_core::types::AgentId::new();
        let jsonl = session::forked_skill::agent_transcript_path(dir.path(), &id.to_string());
        // Write ONLY the scoping record — no marker.
        tokio::fs::write(
            session::forked_skill::forked_skill_paths(&jsonl).scoping,
            serde_json::to_string(&scoping("review")).unwrap(),
        )
        .await
        .unwrap();
        let err = gate(dir.path(), true)
            .check_resume(id, None)
            .await
            .unwrap_err();
        assert!(
            err.contains("no matching provenance-marker witness"),
            "{err}"
        );
    }

    /// COLD path with a marker that agrees: the identity is corroborated, so
    /// the resume proceeds.
    #[tokio::test]
    async fn a_cold_resume_with_a_matching_witness_proceeds() {
        let dir = tempfile::tempdir().unwrap();
        let id = lingxi_core::types::AgentId::new();
        write_fork_records(
            &session::forked_skill::agent_transcript_path(dir.path(), &id.to_string()),
            &scoping("review"),
        )
        .await
        .unwrap();
        assert!(gate(dir.path(), true).check_resume(id, None).await.is_ok());
    }
}
