//! Account routing preferences belong to a conversation, never the global
//! credential store. One mobile runtime can mount multiple sessions in turn.
use super::{
    mobile_cron_session_gate, split_model_selection_source, MobileEngineError, MobileEngineHandle,
};
use lingxi_core::host::provider_accounts::{
    AccountAuthKind, AccountSnapshot, SessionAccountSelection, SharedSessionAccountSelection,
};
use lingxi_core::host::{
    qualified_model_ref, rooted_fs, ModelSelectionOrigin, ModelSelectionRequest,
    ModelValidationMode, OrchestratorHandle,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Command {
    SetSessionAccount,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Request {
    #[serde(rename = "action")]
    _action: Command,
    expected_revision: u64,
    store_scope: String,
    expected_model: String,
    target_model: String,
    confirm_metered: bool,
    // Only an explicit JSON null clears the preference.
    #[serde(deserialize_with = "deserialize_selection")]
    selection: Option<SessionAccountSelection>,
}

/// The shared account registry has its own wire format. On mobile every
/// property must be present, even when pinned is null or order is empty.
fn deserialize_selection<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<SessionAccountSelection>, D::Error> {
    use lingxi_core::host::provider_accounts::SessionAccountIdentity;

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields, rename_all = "camelCase")]
    struct Selection {
        store_scope: String,
        provider_id: String,
        execution_binding_id: String,
        #[serde(deserialize_with = "Option::deserialize")]
        pinned: Option<SessionAccountIdentity>,
        order: Vec<SessionAccountIdentity>,
    }

    Ok(
        Option::<Selection>::deserialize(deserializer)?.map(|value| SessionAccountSelection {
            store_scope: value.store_scope,
            provider_id: value.provider_id,
            execution_binding_id: value.execution_binding_id,
            pinned: value.pinned,
            order: value.order,
        }),
    )
}

impl Request {
    fn validate(&self, snapshot: &AccountSnapshot, current: &str) -> Result<(), String> {
        if self.expected_revision != snapshot.config_revision
            || self.store_scope != snapshot.store_scope
            || self.expected_model != current
            || self.expected_model.trim().is_empty()
            || self.target_model.trim().is_empty()
        {
            return Err("session account or model changed".into());
        }
        let target = self.target_model.as_str();
        if target != current
            && self
                .selection
                .as_ref()
                .and_then(|s| s.pinned.as_ref())
                .is_none()
        {
            return Err("changing model requires an explicit account".into());
        }
        let Some(selection) = &self.selection else {
            return Ok(());
        };
        selection.validate(snapshot)?;
        let (profile, model) = target
            .split_once('/')
            .ok_or("a provider-qualified model is required")?;
        let binding = if profile == "builtin" {
            "anthropic"
        } else {
            profile
        };
        if model.is_empty() || target.len() > 1024 || selection.execution_binding_id != binding {
            return Err("account does not serve this model route".into());
        }
        if let Some(pin) = &selection.pinned {
            let account = snapshot
                .accounts
                .iter()
                .find(|row| pin.matches(row))
                .ok_or("account unavailable")?;
            if account.auth_kind == AccountAuthKind::ApiKey && !self.confirm_metered {
                return Err("metered account confirmation required".into());
            }
        }
        // A preference may become unavailable without changing the directory
        // revision. Check the actual requested account, including a reorder.
        let selected = selection
            .pinned
            .as_ref()
            .or_else(|| selection.order.first())
            .ok_or("missing session account selection")?;
        if !snapshot.model_availability.iter().any(|row| {
            row.model_id == model
                && row.execution_binding_id == binding
                && row.provider_id == selection.provider_id
                && row.eligible_account_ids.contains(&selected.account_id)
                && !row.forbidden_account_ids.contains(&selected.account_id)
        }) {
            return Err("account is not eligible for this model".into());
        }
        if selection.order.iter().any(|item| {
            !snapshot.accounts.iter().any(|row| {
                item.matches(row)
                    && row.auth_kind == AccountAuthKind::OAuth
                    && row.execution_binding_id == "openai-chatgpt"
            })
        }) {
            return Err("only subscription accounts may be reordered".into());
        }
        Ok(())
    }
}

/// An expired secondary subscription cannot revoke an independent, valid pin.
/// A stale pin itself must never silently turn into a different pinned account.
fn reconcile_choice(
    mut choice: SessionAccountSelection,
    snapshot: &AccountSnapshot,
) -> Option<SessionAccountSelection> {
    choice.order.retain(|item| {
        snapshot.accounts.iter().any(|row| {
            item.matches(row)
                && row.enabled
                && row.credential_ref.store_scope == choice.store_scope
                && row.provider_id == choice.provider_id
                && row.execution_binding_id == choice.execution_binding_id
                && row.execution_binding_id == "openai-chatgpt"
                && row.auth_kind == AccountAuthKind::OAuth
        })
    });
    if choice.pinned.is_none() && choice.order.is_empty() {
        return None;
    }
    choice.validate(snapshot).ok().map(|()| choice)
}

/// Keep only opaque, generation-fenced identities. The workspace component is
/// hashed so neither a host path nor a user-supplied path becomes a filename.
fn preference_path(
    fs: &dyn lingxi_core::host::FileSystem,
    session: Uuid,
    workspace: &Path,
) -> Option<PathBuf> {
    // A guest path may be remounted over a different native directory.
    let host = fs
        .translate_model_path(workspace.to_str()?, false)
        .ok()?
        .map(PathBuf::from)
        .unwrap_or_else(|| workspace.to_owned());
    if !host.is_absolute() {
        return None;
    }
    let host = host.canonicalize().ok()?;
    let opened = rooted_fs::root_identity(&host).ok()?;
    let durable = rooted_fs::persistent_root_identity_pinned(&host, &opened).ok()?;
    let mut key = Sha256::new();
    key.update(workspace.as_os_str().as_encoded_bytes());
    key.update(serde_json::to_vec(&durable).ok()?);
    Some(
        PathBuf::from("provider-accounts/sessions")
            .join(format!("{:x}", key.finalize()))
            .join(format!("{session}.json")),
    )
}

#[derive(Clone)]
pub(super) struct SessionAccounts {
    fs: Arc<dyn lingxi_core::host::FileSystem>,
    live: SharedSessionAccountSelection,
    pool: Arc<llm_runtime::accounts::AccountPool>,
}

impl SessionAccounts {
    pub(super) fn bind(
        pool: Arc<llm_runtime::accounts::AccountPool>,
        fs: Arc<dyn lingxi_core::host::FileSystem>,
    ) -> Self {
        let live = SharedSessionAccountSelection::default();
        pool.bind_session_account(live.clone());
        Self { fs, live, pool }
    }

    pub(super) fn replace(
        &self,
        selection: Option<SessionAccountSelection>,
    ) -> Option<SessionAccountSelection> {
        std::mem::replace(
            &mut *self
                .live
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            selection,
        )
    }

    pub(super) fn restore(&self, home: &Path, session: Uuid, workspace: &Path) {
        let choice = preference_path(self.fs.as_ref(), session, workspace).and_then(|path| {
            let previous = read_choice(home, &path)?;
            let snapshot = self.pool.snapshot();
            let cleaned = reconcile_choice(previous.clone(), &snapshot);
            if cleaned.as_ref() != Some(&previous) {
                persist_cleanup(home, &path, &snapshot, &previous, &cleaned);
            }
            cleaned
        });
        self.replace(choice);
    }

    fn invalidate_stale(
        &self,
        snapshot: &AccountSnapshot,
        home: &Path,
        session: Uuid,
        workspace: &Path,
    ) {
        let mut current = self
            .live
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(previous) = current.clone() else {
            return;
        };
        let cleaned = reconcile_choice(previous.clone(), snapshot);
        if cleaned.as_ref() == Some(&previous) {
            return;
        }
        *current = cleaned.clone();
        drop(current);
        if let Some(path) = preference_path(self.fs.as_ref(), session, workspace) {
            persist_cleanup(home, &path, snapshot, &previous, &cleaned);
        }
    }
}

fn read_choice(home: &Path, preference: &Path) -> Option<SessionAccountSelection> {
    let bytes = rooted_fs::read_to_string_limited(home, preference, 64 * 1024).ok()?;
    let mut decoder = serde_json::Deserializer::from_str(&bytes);
    let choice = deserialize_selection(&mut decoder).ok()?;
    decoder.end().ok()?;
    choice
}

fn persist_cleanup(
    home: &Path,
    preference: &Path,
    snapshot: &AccountSnapshot,
    previous: &SessionAccountSelection,
    cleaned: &Option<SessionAccountSelection>,
) {
    // Keep a preference from another credential store isolated. A delayed
    // cleanup cannot overwrite a newer choice made from a different handle.
    if previous.store_scope == snapshot.store_scope
        && persist_if_current(home, preference, snapshot, cleaned, Some(previous)).is_err()
    {
        tracing::warn!("stale session account preference could not be retired");
    }
}

fn persist(
    home: &Path,
    preference: &Path,
    snapshot: &AccountSnapshot,
    selection: &Option<SessionAccountSelection>,
) -> Result<(), String> {
    persist_if_current(home, preference, snapshot, selection, None)
}

fn persist_if_current(
    home: &Path,
    preference: &Path,
    snapshot: &AccountSnapshot,
    selection: &Option<SessionAccountSelection>,
    expected: Option<&SessionAccountSelection>,
) -> Result<(), String> {
    // Validate under the same lock as the account writer, after any asynchronous
    // model validation. No provider health, priority or secret is rewritten.
    let _lease = rooted_fs::lock_exclusive(
        home,
        &PathBuf::from("provider-accounts").join(format!("{}.lock", snapshot.store_scope)),
        0o700,
        0o600,
    )
    .map_err(|_| "account directory lock unavailable")?;
    let latest = crate::provider_accounts::load_account_directory(home, &snapshot.store_scope)?;
    if latest.config_revision != snapshot.config_revision {
        return Err("account configuration changed".into());
    }
    if expected.is_some() && read_choice(home, preference).as_ref() != expected {
        return Ok(());
    }
    if let Some(choice) = selection {
        choice.validate(&latest)?;
    }
    let bytes = serde_json::to_vec(selection).map_err(|_| "invalid session account preference")?;
    rooted_fs::atomic_write(home, preference, &bytes, Default::default())
        .map_err(|_| "session account preference unavailable".into())
}

fn failed(message: impl Into<String>) -> MobileEngineError {
    MobileEngineError::Internal(message.into())
}

impl MobileEngineHandle {
    pub(super) fn invalidate_session_account(&self, snapshot: &AccountSnapshot) {
        if let Ok(owner) = Uuid::parse_str(&self.active_session_id()) {
            self.inner.session_accounts.invalidate_stale(
                snapshot,
                &self.lingxi_home,
                owner,
                &self.inner.session_cwd.project_root(),
            );
        }
    }

    async fn session_account_owner(&self, id: &str) -> Result<Uuid, MobileEngineError> {
        let owner = Uuid::parse_str(id).map_err(|_| failed("invalid session account owner"))?;
        if owner.is_nil()
            || !self.inner.interactive_launch
            || self.firer_cfg.app_agent_host
            || self.firer_cfg.scheduler_controller
            || self.active_session_id() != id
            || self.inner.orchestrator.current_session_id().await.as_uuid() != owner
        {
            return Err(failed("session account owner changed"));
        }
        Ok(owner)
    }
}

#[cfg_attr(feature = "uniffi", uniffi::export(async_runtime = "tokio"))]
impl MobileEngineHandle {
    pub async fn session_account(
        &self,
        expected_session_id: String,
    ) -> Result<String, MobileEngineError> {
        let _transition = self.loop_transition.lock().await;
        self.session_account_owner(&expected_session_id).await?;
        let snapshot = crate::account_pool_store::load_native_account_snapshot(
            self.lingxi_home.clone(),
            self.inner.credentials.clone(),
        )
        .await
        .map_err(failed)?;
        let accounts = &self.inner.session_accounts;
        self.invalidate_session_account(&snapshot);
        let selection = accounts
            .live
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        serde_json::to_string(&*selection).map_err(|_| failed("session account encoding failed"))
    }

    pub async fn set_session_account(
        &self,
        expected_session_id: String,
        request_json: String,
    ) -> Result<(), MobileEngineError> {
        if request_json.len() > 64 * 1024 {
            return Err(failed("session account request too large"));
        }
        let request: Request = serde_json::from_str(&request_json)
            .map_err(|_| failed("invalid session account request"))?;
        let transition = self
            .loop_transition
            .clone()
            .try_lock_owned()
            .map_err(|_| failed("session busy"))?;
        let owner = self.session_account_owner(&expected_session_id).await?;
        let scheduled = mobile_cron_session_gate(&self.session_cwd(), &expected_session_id)
            .try_lock_owned()
            .map_err(|_| failed("session busy"))?;
        let active = self
            .active_cancel
            .clone()
            .try_lock_owned()
            .map_err(|_| failed("session busy"))?;
        if active.is_some() || !self.message_queue.is_empty().await {
            return Err(failed("session busy"));
        }

        // All turn admission paths, including the background queue, require
        // loop_transition. Release the observer slot before model hooks emit.
        drop(active);
        let home = self.lingxi_home.clone();
        let workspace = self.inner.session_cwd.project_root();
        let accounts = self.inner.session_accounts.clone();
        let preference = preference_path(accounts.fs.as_ref(), owner, &workspace)
            .ok_or_else(|| failed("session workspace unavailable"))?;
        let scope = crate::provider_accounts::account_store_scope(
            &home,
            &format!("{:?}", self.inner.credentials.account_storage_backend()),
        );
        let snapshot = crate::provider_accounts::ProviderAccountStore::new(
            home.clone(),
            scope,
            self.inner.credentials.clone(),
        )
        .with_catalog(self.inner.provider_account_catalog.clone())
        .snapshot()
        .await
        .map_err(failed)?;
        let orch: Arc<dyn OrchestratorHandle> = self.inner.orchestrator.clone();
        let previous = orch.get_status_snapshot().await;
        let current = qualified_model_ref(&previous.model, previous.model_profile.as_deref());
        request.validate(&snapshot, &current).map_err(failed)?;
        self.inner
            .account_runtime
            .refresh(snapshot.clone())
            .map_err(failed)?;
        let target = (request.target_model != current).then_some(request.target_model);
        let switching = target.is_some();
        let switch = if let Some(target) = target {
            let listings = orch.list_model_listings().await;
            let (source, route_hint) =
                split_model_selection_source(target.clone().into(), &listings);
            if route_hint.is_none() {
                return Err(failed("unknown target model"));
            }
            Some((
                target,
                ModelSelectionRequest::Select {
                    source,
                    route_hint,
                    origin: ModelSelectionOrigin::Sdk,
                    validation: ModelValidationMode::GzrAbortAfterFiveSeconds,
                },
            ))
        } else {
            None
        };

        // The foreign future can be dropped during provider validation. Keep
        // ownership through publication or rollback even if its UI has closed.
        let (_transition, _scheduled) = self
            .runtime()
            .spawn(async move {
                let lease = (transition, scheduled);
                let old_choice = accounts.replace(request.selection.clone());
                let change = async {
                    if let Some((target, selection)) = switch {
                        orch.select_model(selection)
                            .await
                            .map_err(|_| "model selection failed".to_string())?;
                        let mounted = orch.get_status_snapshot().await;
                        if qualified_model_ref(&mounted.model, mounted.model_profile.as_deref())
                            != target
                        {
                            return Err("model selection changed".to_string());
                        }
                    }
                    let fs = accounts.fs.clone();
                    tokio::task::spawn_blocking(move || {
                        if preference_path(fs.as_ref(), owner, &workspace).as_ref()
                            != Some(&preference)
                        {
                            return Err("session workspace changed".to_string());
                        }
                        persist(&home, &preference, &snapshot, &request.selection)
                    })
                    .await
                    .map_err(|_| "session preference worker failed".to_string())?
                }
                .await;
                if let Err(error) = change {
                    accounts.replace(old_choice);
                    if switching {
                        orch.switch_model(&previous.model, previous.model_profile.as_deref())
                            .await
                            .map_err(|_| failed("could not restore previous model"))?;
                    }
                    return Err(failed(error));
                }
                Ok(lease)
            })
            .await
            .map_err(|_| failed("session account worker failed"))??;
        if switching {
            self.restore_preferred_reasoning_selection().await;
            self.emit_resumed_controls().await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lingxi_core::host::provider_accounts::{
        AccountMetadata, AccountModelAvailability, CredentialRef,
    };
    use llm_runtime::accounts::{AccountPool, MemoryAccountPoolStore};
    use serde_json::json;

    fn fixture() -> (AccountSnapshot, serde_json::Value) {
        let mut registry = provider_config::AccountRegistry::new("test_scope".into());
        for n in 0..2 {
            let account_id = Uuid::new_v4().to_string();
            registry
                .add(
                    AccountMetadata {
                        credential_ref: CredentialRef {
                            store_scope: "test_scope".into(),
                            secret_ref: format!("acct.{account_id}"),
                        },
                        account_id,
                        enabled: true,
                        display_name: "fixture".into(),
                        auth_kind: AccountAuthKind::OAuth,
                        execution_binding_id: "openai-chatgpt".into(),
                        provider_id: "openai".into(),
                        config_revision: 0,
                        user_priority: 0,
                        identity_generation: 5,
                        additional_openai_models: false,
                    },
                    n,
                )
                .unwrap();
        }
        let mut snapshot = registry.into_snapshot();
        let id = snapshot.accounts[1].account_id.clone();
        snapshot.model_availability.push(AccountModelAvailability {
            provider_id: "openai".into(),
            execution_binding_id: "openai-chatgpt".into(),
            model_id: "example".into(),
            eligible_account_ids: vec![id.clone()],
            confirmed_account_ids: vec![],
            unverified_account_ids: vec![],
            forbidden_account_ids: vec![],
        });
        let request = json!({
            "action": "set_session_account", "expectedRevision": snapshot.config_revision,
            "storeScope": snapshot.store_scope, "expectedModel": "openai-chatgpt/example",
            "targetModel": "openai-chatgpt/example", "confirmMetered": false,
            "selection": {
                "storeScope":"test_scope", "providerId":"openai", "executionBindingId":"openai-chatgpt",
                "pinned": {"accountId":id,"identityGeneration":5}, "order":[{"accountId":id,"identityGeneration":5}]
            }
        });
        (snapshot, request)
    }

    #[test]
    fn mobile_session_account_requires_every_wire_field_and_explicit_nulls() {
        let (_, original) = fixture();
        for key in original.as_object().unwrap().keys() {
            let mut missing = original.clone();
            missing.as_object_mut().unwrap().remove(key);
            assert!(
                serde_json::from_value::<Request>(missing).is_err(),
                "missing {key}"
            );
        }
        for key in original["selection"].as_object().unwrap().keys() {
            let mut missing = original.clone();
            missing["selection"].as_object_mut().unwrap().remove(key);
            assert!(
                serde_json::from_value::<Request>(missing).is_err(),
                "missing selection.{key}"
            );
        }
        let mut explicit = original;
        explicit["selection"]["pinned"] = serde_json::Value::Null;
        assert!(serde_json::from_value::<Request>(explicit.clone()).is_ok());
        explicit["selection"] = serde_json::Value::Null;
        assert!(serde_json::from_value::<Request>(explicit.clone()).is_ok());
        explicit["targetModel"] = serde_json::Value::Null;
        assert!(serde_json::from_value::<Request>(explicit).is_err());
    }

    #[test]
    fn mobile_session_account_requires_eligible_current_identity_and_billing_confirmation() {
        let (mut snapshot, mut value) = fixture();
        let valid = |value: &serde_json::Value, snapshot: &AccountSnapshot| {
            serde_json::from_value::<Request>(value.clone())
                .is_ok_and(|request| request.validate(snapshot, "openai-chatgpt/example").is_ok())
        };
        assert!(valid(&value, &snapshot));
        for (field, invalid) in [
            ("expectedRevision", json!(0)),
            ("expectedModel", json!("other/example")),
            ("storeScope", json!("different")),
            ("targetModel", json!("openai-chatgpt/unknown")),
            ("action", json!("reorder")),
            ("credential", json!("rejected")),
        ] {
            let mut bad = value.clone();
            bad[field] = invalid;
            assert!(!valid(&bad, &snapshot));
        }
        let mut missing = value.clone();
        missing.as_object_mut().unwrap().remove("selection");
        assert!(!valid(&missing, &snapshot));
        missing["selection"] = serde_json::Value::Null;
        assert!(valid(&missing, &snapshot));
        let mut stale = value.clone();
        stale["selection"]["pinned"]["identityGeneration"] = json!(4);
        assert!(!valid(&stale, &snapshot));
        snapshot.accounts[1].enabled = false;
        assert!(!valid(&value, &snapshot));
        snapshot.accounts[1].enabled = true;
        snapshot.accounts[1].auth_kind = AccountAuthKind::ApiKey;
        snapshot.accounts[1].execution_binding_id = "openai".into();
        snapshot.model_availability[0].execution_binding_id = "openai".into();
        value["targetModel"] = json!("openai/example");
        value["selection"]["executionBindingId"] = json!("openai");
        value["selection"]["order"] = json!([]);
        assert!(!valid(&value, &snapshot));
        value["confirmMetered"] = json!(true);
        assert!(valid(&value, &snapshot));
    }

    #[test]
    fn mobile_order_requires_the_first_subscription_to_still_serve_this_model() {
        let (mut snapshot, mut value) = fixture();
        value["selection"]["pinned"] = serde_json::Value::Null;
        let request: Request = serde_json::from_value(value.clone()).unwrap();
        let current = "openai-chatgpt/example";
        request.validate(&snapshot, current).unwrap();
        let selected = snapshot.accounts[1].account_id.clone();
        snapshot.model_availability[0]
            .forbidden_account_ids
            .push(selected);
        assert!(request.validate(&snapshot, current).is_err());
        snapshot.model_availability[0].forbidden_account_ids.clear();
        snapshot.model_availability[0].eligible_account_ids =
            vec![snapshot.accounts[0].account_id.clone()];
        assert!(request.validate(&snapshot, current).is_err());
        value["selection"]["order"] = json!([]);
        let empty: Request = serde_json::from_value(value).unwrap();
        assert!(empty.validate(&snapshot, current).is_err());
    }

    #[test]
    fn mobile_cleanup_preserves_independent_pin_and_does_not_resurrect_disabled_accounts() {
        let (mut snapshot, value) = fixture();
        let mut choice = serde_json::from_value::<Request>(value)
            .unwrap()
            .selection
            .unwrap();
        choice.order[0].account_id = snapshot.accounts[0].account_id.clone();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let workspace = home.join("project");
        std::fs::create_dir(&workspace).unwrap();
        let id = Uuid::new_v4();
        let accounts = SessionAccounts::bind(
            Arc::new(AccountPool::new(
                snapshot.accounts.clone(),
                Arc::new(MemoryAccountPoolStore::default()),
            )),
            Arc::new(platform_posix_minimal::fs::PosixFileSystem::new(
                home.to_path_buf(),
            )),
        );
        let path = preference_path(accounts.fs.as_ref(), id, &workspace).unwrap();
        let write_directory = |state: &AccountSnapshot| {
            let bytes = crate::provider_accounts::encode_account_directory(
                &crate::provider_accounts::account_directory_metadata(state),
            )
            .unwrap();
            rooted_fs::atomic_write(
                home,
                Path::new("provider-accounts/test_scope.json"),
                &bytes,
                Default::default(),
            )
            .unwrap();
            accounts.pool.refresh(state.clone()).unwrap();
        };
        write_directory(&snapshot);
        persist(home, &path, &snapshot, &Some(choice.clone())).unwrap();
        snapshot.config_revision += 1;
        snapshot.accounts[0].enabled = false;
        write_directory(&snapshot);
        accounts.restore(home, id, &workspace);
        let mut pinned = choice.clone();
        pinned.order.clear();
        assert_eq!(read_choice(home, &path).as_ref(), Some(&pinned));
        assert_eq!(accounts.live.read().unwrap().as_ref(), Some(&pinned));
        // A competing writer already installed the cleaned selection.
        persist_cleanup(home, &path, &snapshot, &choice, &None);
        assert_eq!(read_choice(home, &path).as_ref(), Some(&pinned));
        snapshot.config_revision += 1;
        snapshot.accounts[1].enabled = false;
        write_directory(&snapshot);
        accounts.invalidate_stale(&snapshot, home, id, &workspace);
        assert!(accounts.live.read().unwrap().is_none());
        assert!(read_choice(home, &path).is_none());
        snapshot.config_revision += 1;
        snapshot.accounts[1].enabled = true;
        write_directory(&snapshot);
        accounts.restore(home, id, &workspace);
        assert!(accounts.live.read().unwrap().is_none());
    }

    #[test]
    fn mobile_session_account_restores_only_for_exact_owner_without_reordering_directory() {
        let (snapshot, value) = fixture();
        let request: Request = serde_json::from_value(value).unwrap();
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let project = home.join("a");
        std::fs::create_dir(&project).unwrap();
        let workspace = project.as_path();
        let id = Uuid::new_v4();
        let pool = Arc::new(AccountPool::new(
            snapshot.accounts.clone(),
            Arc::new(MemoryAccountPoolStore::default()),
        ));
        let accounts = SessionAccounts::bind(
            pool,
            Arc::new(platform_posix_minimal::fs::PosixFileSystem::new(
                home.to_path_buf(),
            )),
        );
        let preference = preference_path(accounts.fs.as_ref(), id, workspace).unwrap();
        let directory = Path::new("provider-accounts/test_scope.json");
        let bytes = crate::provider_accounts::encode_account_directory(
            &crate::provider_accounts::account_directory_metadata(&snapshot),
        )
        .unwrap();
        rooted_fs::atomic_write(home, directory, &bytes, Default::default()).unwrap();
        persist(home, &preference, &snapshot, &request.selection).unwrap();
        let saved = std::fs::read_to_string(home.join(&preference)).unwrap();
        assert!(
            !saved.contains("secretRef") && !saved.contains("acct.") && !saved.contains("fixture")
        );
        accounts.restore(home, id, workspace);
        assert_eq!(*accounts.live.read().unwrap(), request.selection);
        accounts.restore(home, Uuid::new_v4(), workspace);
        assert!(accounts.live.read().unwrap().is_none());
        let other = home.join("b");
        std::fs::rename(workspace, &other).unwrap();
        std::fs::create_dir(workspace).unwrap();
        accounts.restore(home, id, workspace);
        assert!(
            accounts.live.read().unwrap().is_none(),
            "a replacement directory must not inherit the pin"
        );
        accounts.restore(home, id, &other);
        assert!(
            accounts.live.read().unwrap().is_none(),
            "a relocated project must not inherit the pin"
        );
        std::fs::rename(workspace, home.join("new")).unwrap();
        std::fs::rename(&other, workspace).unwrap();
        accounts.restore(home, id, workspace);
        assert_eq!(*accounts.live.read().unwrap(), request.selection);
        let mut updated = snapshot.clone();
        updated.config_revision += 1;
        updated.accounts[1].identity_generation += 1;
        accounts.invalidate_stale(&updated, home, id, workspace);
        assert!(accounts.live.read().unwrap().is_none());
        assert!(persist(home, &preference, &updated, &request.selection).is_err());
        persist(home, &preference, &snapshot, &None).unwrap();
        accounts.restore(home, id, workspace);
        assert!(accounts.live.read().unwrap().is_none());
        assert_eq!(std::fs::read(home.join(directory)).unwrap(), bytes);
        assert_eq!(accounts.pool.snapshot().accounts, snapshot.accounts);
    }
}
