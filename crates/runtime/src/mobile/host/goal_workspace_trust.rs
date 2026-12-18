//! Native mobile approval for the built-in Goal evaluator.

use lingxi_core::host::{goal::GoalWorkspaceTrust, CancellationToken, FileSystem, SecureStorage};
use lingxi_core::types::{SecretKindDto, SecureStorageData, SecureStorageMetadata};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;
use tool_ui::ask_user_question::{
    AskUserQuestionResolver, AskUserQuestionTimeout, Question, QuestionOption, TuiBridgeResolver,
};

const SERVICE: &str = "mobile-goal-workspace-trust";
const APPROVE: &str = "Trust for Goal";

pub(super) struct MobileGoalWorkspaceTrust {
    filesystem: Arc<dyn FileSystem>,
    cwd: Arc<tool_api::SessionCwd>,
    config_home: PathBuf,
    storage: Arc<dyn SecureStorage>,
    questions: Option<TuiBridgeResolver>,
    approved_here: Mutex<HashSet<String>>,
}

impl MobileGoalWorkspaceTrust {
    pub(super) fn new(
        filesystem: Arc<dyn FileSystem>,
        cwd: Arc<tool_api::SessionCwd>,
        config_home: PathBuf,
        storage: Arc<dyn SecureStorage>,
        questions: Option<tokio::sync::mpsc::Sender<tool_ui::AskUserQuestionExchange>>,
    ) -> Self {
        Self {
            filesystem,
            cwd,
            config_home,
            storage,
            questions: questions
                .map(|sender| TuiBridgeResolver::new(AskUserQuestionTimeout::Never, sender)),
            approved_here: Mutex::default(),
        }
    }

    async fn workspace(&self) -> Option<(PathBuf, String)> {
        let filesystem = self.filesystem.clone();
        let cwd = self.cwd.clone();
        let config_home = self.config_home.clone();
        tokio::task::spawn_blocking(move || {
            let logical = cwd.cwd();
            let translated = filesystem
                .translate_model_path(logical.to_str()?, false)
                .ok()?;
            let host =
                std::fs::canonicalize(translated.map_or_else(|| logical.clone(), PathBuf::from))
                    .ok()?;
            let metadata = host.metadata().ok()?;
            if !metadata.is_dir() {
                return None;
            }
            let mut key = Sha256::new();
            // Bind approval to this brand, exact path, and directory identity.
            for path in [&config_home, &host] {
                let bytes = path.as_os_str().as_bytes();
                key.update(bytes.len().to_le_bytes());
                key.update(bytes);
            }
            key.update(metadata.dev().to_le_bytes());
            key.update(metadata.ino().to_le_bytes());
            Some((logical, format!("{:x}", key.finalize())))
        })
        .await
        .ok()
        .flatten()
        .filter(|(logical, _)| *logical == self.cwd.cwd())
    }
}

#[async_trait::async_trait]
impl GoalWorkspaceTrust for MobileGoalWorkspaceTrust {
    async fn is_trusted(&self) -> bool {
        let Some((_, key)) = self.workspace().await else {
            return false;
        };
        if self
            .approved_here
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&key)
        {
            return true;
        }
        let approved = self.storage.is_encrypted()
            && self
                .storage
                .retrieve(SERVICE, &key)
                .await
                .is_ok_and(|grant| {
                    grant.is_some_and(|grant| grant.expose_secret_bytes() == b"approved")
                })
            && self
                .workspace()
                .await
                .is_some_and(|(_, current)| current == key);
        if approved {
            self.approved_here
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(key);
        }
        approved
    }

    async fn confirm(&self, cancel: CancellationToken) -> bool {
        let Some((workspace, key)) = self.workspace().await else {
            return false;
        };
        let Some(questions) = &self.questions else {
            return false;
        };
        let question = Question {
            question: format!("Trust {workspace:?} for Goal?").into(),
            header: "Workspace trust".into(),
            multi_select: false,
            options: vec![
                QuestionOption {
                    label: APPROVE.into(),
                    description:
                        "Allow the built-in Goal evaluator to keep working in this workspace."
                            .into(),
                    preview: None,
                },
                QuestionOption {
                    label: "Decline".into(),
                    description: "Leave the workspace untrusted for Goal.".into(),
                    preview: None,
                },
            ],
        };
        let answers = tokio::select! {
            biased;
            () = cancel.cancelled() => return false,
            answers = questions.resolve(std::slice::from_ref(&question), false) => answers,
        };
        let approved = answers.is_ok_and(|answers| {
            answers.iter().any(|(prompt, answer)| {
                prompt == &question.question && answer.string_at("") == Some(APPROVE)
            })
        });
        if !approved
            || cancel.is_cancelled()
            || self
                .workspace()
                .await
                .is_none_or(|(_, current)| current != key)
        {
            return false;
        }
        if self.storage.is_encrypted() {
            let data = SecureStorageData::new(
                b"approved".to_vec(),
                SecureStorageMetadata {
                    created_at: SystemTime::now(),
                    last_accessed: None,
                    kind: SecretKindDto(SERVICE.into()),
                },
            );
            if let Err(error) = self.storage.store(SERVICE, &key, data).await {
                tracing::warn!(%error, "could not retain Goal workspace trust across launches");
            }
        }
        if cancel.is_cancelled()
            || self
                .workspace()
                .await
                .is_none_or(|(_, current)| current != key)
        {
            return false;
        }
        self.approved_here
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key);
        true
    }
}
