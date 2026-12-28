//! Explicit macOS print invocation using one Desktop-owned API-key account.
//! The account directory, health store and revision authority stay with Desktop.
//! The CLI owns only a process-local credential and its session selection.
use super::{current_credential_user, BuildError, DesktopConfig, SharedCredentialStack};
use crate::desktop::DesktopSessionComposition;
use crate::provider_accounts::{account_store_scope, load_account_snapshot};
use lingxi_core::host::provider_accounts::{
    AccountAuthKind, AccountMetadata, AccountSnapshot, SessionAccountIdentity,
    SessionAccountSelection,
};
use lingxi_core::host::CredentialStoragePolicy;
use platform_posix::secure_storage::macos::{broker_channel, MacOsKeychainStorage};
use secret::{AccountCredential, AccountCredentialKind};
use uuid::Uuid;

fn unavailable() -> BuildError {
    BuildError::SecureStorage("selected Desktop API-key account unavailable or changed".into())
}

pub(super) fn check_invocation(cfg: &DesktopConfig) -> Result<(), BuildError> {
    if cfg.composition != Some(DesktopSessionComposition::HeadlessCli)
        || cfg.team_invocation.is_some()
        || cfg.app_invocation.is_some()
        || cfg.isolated_credential_storage
        || super::credential_root_is_ephemeral(&cfg.lingxi_home)
        || cfg.credential_storage_policy != CredentialStoragePolicy::NativeOrMemory
        || !cfg.default_model_explicit
        || cfg.fallback_model.is_some()
        || cfg.api_base != "https://api.anthropic.com"
        || cfg
            .provider_profiles
            .as_ref()
            .is_some_and(|p| !p.is_empty())
        || cfg.routing.is_some()
        || cfg.startup_catalog.is_some()
    {
        return Err(BuildError::SecureStorage(
            "Desktop accounts require a native print session with an explicit built-in model and no custom routing".into(),
        ));
    }
    Ok(())
}

fn selected<'a>(
    snapshot: &'a AccountSnapshot,
    id: Uuid,
    model: &str,
) -> Result<&'a AccountMetadata, BuildError> {
    let (binding, model) = model.split_once('/').ok_or_else(unavailable)?;
    let id = id.to_string();
    snapshot
        .accounts
        .iter()
        .find(|a| {
            a.account_id == id
                && a.enabled
                && a.auth_kind == AccountAuthKind::ApiKey
                && a.execution_binding_id == binding
                && !model.trim().is_empty()
                && a.credential_ref.store_scope == snapshot.store_scope
                && a.credential_ref.secret_ref == format!("acct.{id}")
                && !snapshot.health.iter().any(|h| {
                    h.account_id == id
                        && h.identity_generation == a.identity_generation
                        && h.reason.as_deref() == Some("credential_commit_pending")
                })
        })
        .ok_or_else(unavailable)
}

fn checked_record(
    account: &AccountMetadata,
    payload: &str,
    revision: Option<u64>,
) -> Result<AccountCredential, BuildError> {
    // Decoder diagnostics may include private record contents.
    let record: AccountCredential = serde_json::from_str(payload).map_err(|_| unavailable())?;
    if record.identity_generation != account.identity_generation
        || revision != Some(record.credential_revision)
        || !matches!(&record.kind, AccountCredentialKind::ApiKey { key } if !key.expose_secret().is_empty())
    {
        return Err(unavailable());
    }
    Ok(record)
}

// Do not advertise unrelated Desktop identities to the SDK or let secondary
// model lookups claim their health leases. Availability is a derived UI view.
fn isolate(snapshot: &mut AccountSnapshot, id: Uuid) {
    let id = id.to_string();
    snapshot.accounts.retain(|a| a.account_id == id);
    snapshot.health.retain(|h| h.account_id == id);
    snapshot.scoped_health.retain(|h| h.account_id == id);
    snapshot.model_entitlements.retain(|m| m.account_id == id);
    snapshot.model_availability.clear();
}

pub(super) async fn attach(
    cfg: &DesktopConfig,
    id: Uuid,
    shared: &mut SharedCredentialStack,
) -> Result<(), BuildError> {
    // A CLI config override selects session storage, never a different broker
    // authority, account namespace, channel or credential client.
    let home = dirs::home_dir()
        .ok_or_else(unavailable)?
        .join(branding::DOT_DIR);
    let scope = account_store_scope(&home, &format!("desktop-broker:{}", broker_channel()));
    let mut snapshot = load_account_snapshot(&home, &scope).map_err(|_| unavailable())?;
    isolate(&mut snapshot, id);
    let account = selected(&snapshot, id, &cfg.default_model)?;
    let broker = MacOsKeychainStorage::new_default_oauth_suffix(
        current_credential_user(),
        home.clone(),
        home.clone(),
    )
    .map_err(|_| unavailable())?;
    let payload = broker
        .desktop_account_record(account)
        .await
        .map_err(|_| unavailable())?;
    let version = provider_config::read_account_credential_version(&home, account)
        .map_err(|_| unavailable())?;
    let record = checked_record(account, payload.expose_secret(), version)?;
    let selection = SessionAccountSelection {
        store_scope: scope,
        provider_id: account.provider_id.clone(),
        execution_binding_id: account.execution_binding_id.clone(),
        pinned: Some(SessionAccountIdentity {
            account_id: account.account_id.clone(),
            identity_generation: account.identity_generation,
        }),
        order: Vec::new(),
    };
    selection.validate(&snapshot).map_err(|_| unavailable())?;
    shared.credentials.use_host_managed_provider_keys();
    shared
        .credentials
        .set_account_credential_ephemeral(&account.credential_ref, Some(record))
        .await
        .map_err(|_| unavailable())?;
    let session = shared
        .credentials
        .session_account_selection()
        .ok_or_else(unavailable)?;
    *session.write().unwrap_or_else(|e| e.into_inner()) = Some(selection);
    shared.provider_account_home = Some(home);
    shared.provider_accounts = Some(snapshot);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lingxi_core::host::provider_accounts::{AccountHealth, AccountHealthStatus, CredentialRef};

    fn snapshot(id: Uuid) -> AccountSnapshot {
        let mut registry = provider_config::AccountRegistry::new("desktop".into());
        registry
            .add(
                AccountMetadata {
                    account_id: id.to_string(),
                    provider_id: "openai".into(),
                    display_name: "Test".into(),
                    auth_kind: AccountAuthKind::ApiKey,
                    execution_binding_id: "openai".into(),
                    credential_ref: CredentialRef {
                        store_scope: "desktop".into(),
                        secret_ref: format!("acct.{id}"),
                    },
                    enabled: true,
                    additional_openai_models: false,
                    user_priority: 0,
                    config_revision: 1,
                    identity_generation: 1,
                },
                0,
            )
            .unwrap();
        registry.into_snapshot()
    }

    #[test]
    fn desktop_selection_requires_enabled_exact_account_and_binding() {
        let id = Uuid::new_v4();
        let mut directory = snapshot(id);
        let mut second = snapshot(Uuid::new_v4());
        directory.accounts.append(&mut second.accounts);
        isolate(&mut directory, id);
        assert_eq!(directory.accounts.len(), 1);
        let model = "openai/model";
        assert!(selected(&directory, id, model).is_ok());
        assert!(selected(&directory, Uuid::new_v4(), model).is_err());
        assert!(selected(&directory, id, "other/model").is_err());
        assert!(selected(&directory, id, "model").is_err());
        directory.accounts[0].enabled = false;
        assert!(selected(&directory, id, model).is_err());
        directory.accounts[0].enabled = true;
        directory.accounts[0].auth_kind = AccountAuthKind::OAuth;
        assert!(selected(&directory, id, model).is_err());
        directory.accounts[0].auth_kind = AccountAuthKind::ApiKey;
        directory.health.push(AccountHealth {
            account_id: id.to_string(),
            identity_generation: 1,
            status: AccountHealthStatus::StorageUnavailable,
            reason: Some("credential_commit_pending".into()),
            cooldown_until_ms: None,
            health_revision: 1,
        });
        assert!(selected(&directory, id, model).is_err());
    }

    #[test]
    fn desktop_record_revision_and_generation_must_match() {
        let directory = snapshot(Uuid::new_v4());
        let account = &directory.accounts[0];
        let payload = r#"{"credential_revision":4,"identity_generation":1,"kind":{"kind":"api_key","key":"fixture"}}"#;
        assert!(checked_record(account, payload, Some(4)).is_ok());
        assert!(checked_record(account, payload, None).is_err());
        assert!(checked_record(account, payload, Some(5)).is_err());
        let mut rotated = account.clone();
        rotated.identity_generation += 1;
        assert!(checked_record(&rotated, payload, Some(4)).is_err());
        let error = checked_record(account, "private diagnostic", Some(4)).unwrap_err();
        assert!(!error.to_string().contains("private diagnostic"));
    }

    #[test]
    fn desktop_invocation_rejects_fixture_storage_and_custom_routes() {
        let mut cfg = DesktopConfig::default();
        cfg.lingxi_home = std::path::Path::new("/Users/test").join(branding::DOT_DIR);
        cfg.composition = Some(DesktopSessionComposition::HeadlessCli);
        cfg.credential_storage_policy = CredentialStoragePolicy::NativeOrMemory;
        cfg.default_model_explicit = true;
        assert!(check_invocation(&cfg).is_ok());
        cfg.isolated_credential_storage = true;
        assert!(check_invocation(&cfg).is_err());
        cfg.isolated_credential_storage = false;
        cfg.api_base = "https://example.invalid".into();
        assert!(check_invocation(&cfg).is_err());
        cfg.api_base = DesktopConfig::default().api_base;
        cfg.routing = Some(serde_json::json!({}));
        assert!(check_invocation(&cfg).is_err());
        cfg.routing = None;
        cfg.lingxi_home = "/tmp/fixture".into();
        assert!(check_invocation(&cfg).is_err());
    }
}
