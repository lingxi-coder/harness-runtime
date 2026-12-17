//! MCP server definition read/write.
//!
//! MCP does **not** use the settings-layer machinery in
//! [`crate::settings_bridge`] — it has its own three storage locations
//! (`mcp/src/json_config.rs` is the parser for all of them):
//!
//! | scope     | location                                          |
//! |-----------|----------------------------------------------------|
//! | `User`    | `~/.lingxi.json`, top-level `mcpServers`            |
//! | `Local`   | `~/.lingxi.json`, under `projects[<cwd>].mcpServers`|
//! | `Project` | `<project>/.mcp.json`                               |
//!
//! (plus read-only `Dynamic` (plugins) and `Enterprise` (managed policy) —
//! [`WritableScopeDto`] omits both since nothing user-initiated ever writes them.)
//!
//! The read side (`RefreshListings{Mcp}` → `ClientEvent::McpServers`) is
//! already wired through the live `McpRegistry` snapshot
//! (`router.rs`'s `ClientCommand::RefreshListings` arm calling
//! `handle.list_mcp_servers()`); this module is the WRITE side only —
//! [`upsert_server`] / [`remove_server`], routed from
//! [`client::protocol::commands::ClientCommand::UpsertMcpServer`] /
//! `RemoveMcpServer`.
//!
//! CLI and admin edits use the same file locks. Revision and shape checks
//! run inside the lock before publishing a replacement.
//!
//! ## Internal-write marking
//!
//! `settings_bridge::apply_patch` calls `permission::mark_internal_write`
//! before writing because `runtime/src/desktop/settings_watch.rs` watches
//! `<lingxi_home>/settings.json` / `<project>/.lingxi/settings.json` /
//! `settings.local.json` and would otherwise mistake the desktop's own save
//! for an external edit. **Neither `~/.lingxi.json` nor `<project>/.mcp.json`
//! is watched by that (or any other) watcher in this workspace** — confirmed
//! by reading `settings_watch.rs`'s path→source mapping and grepping the repo
//! for any other `notify`/`FileSystem::watch` consumer of either path. No
//! `mark_internal_write` call would do anything here, so none is made; if a
//! watcher is ever added for these files, this comment is the reminder to
//! wire it.

use std::path::{Path, PathBuf};

use client::protocol::commands::WritableScopeDto;
use mcp::{ConfigScope, McpRegistry};
use migrations::global_config::{
    edit_project_document, project_path_for_config, save_map, save_project_config,
};
use serde_json::{Map, Value};

/// The two roots every writable MCP scope's file path is resolved from.
pub struct McpPaths {
    /// The current project's root directory — holds `<project_dir>/.mcp.json`
    /// (`Project` scope) and supplies the canonical project key for `Local`
    /// scope (`projects[<key>]` in the global config).
    pub project_dir: PathBuf,
    /// `~/.lingxi.json` (or its env-relocated / legacy equivalent — see
    /// [`migrations::global_config::global_config_path`]). Backs both `User`
    /// and `Local` scope.
    pub global_config_path: PathBuf,
}

/// `<project_dir>/.mcp.json` — the `Project`-scope file.
fn project_mcp_path(project_dir: &Path) -> PathBuf {
    project_dir.join(".mcp.json")
}

/// Read a JSON object file for the `Project` scope. Missing file ⇒ empty
/// object (nothing written yet). Empty-but-existing file ⇒ empty object
/// (matches `migrations::global_config::read_map`'s own empty-is-absent
/// convention). A file that exists but does not parse as a JSON object is
/// refused — the caller must never overwrite a broken file.
fn read_json_object(path: &Path) -> Result<Map<String, Value>, String> {
    match std::fs::read_to_string(path) {
        Ok(raw) if raw.trim().is_empty() => Ok(Map::new()),
        Ok(raw) => serde_json::from_str::<Value>(&raw)
            .map_err(|e| format!("{} is not valid JSON: {e}; not overwriting", path.display()))?
            .as_object()
            .cloned()
            .ok_or_else(|| format!("{} is not a JSON object; not overwriting", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
        Err(e) => Err(format!("failed to read {}: {e}", path.display())),
    }
}

/// Refuse to touch a `mcpServers` value that already exists but is not a JSON
/// object — coercing it (e.g. replacing a string with an object) would
/// silently destroy whatever was actually there. An ABSENT key is fine (it
/// will be created as an object on first write).
fn ensure_servers_key_is_object_or_absent(map: &Map<String, Value>) -> Result<(), String> {
    match map.get("mcpServers") {
        None | Some(Value::Object(_)) => Ok(()),
        Some(_) => Err("`mcpServers` is not a JSON object; not overwriting".to_string()),
    }
}

/// `.mcp.json` supports a legacy bare `{name: entry}` shape with NO
/// `mcpServers` wrapper (`mcp::json_config::parse_mcp_json_string`'s
/// `parsed.mcpServers || parsed` precedence: the wrapper, when present, wins
/// OUTRIGHT — sibling top-level keys are never merged with it). Adding a
/// `mcpServers` key to such a file would make every existing bare entry
/// invisible to every reader — the bytes stay on disk but no reader ever
/// looks at them again. An empty object (new/blank file) or one that already
/// carries a `mcpServers` key is safe; anything else is refused rather than
/// guessed at.
fn ensure_project_file_is_wrapped_or_empty(map: &Map<String, Value>) -> Result<(), String> {
    if map.is_empty() || map.contains_key("mcpServers") {
        return Ok(());
    }
    Err(
        "this .mcp.json has no `mcpServers` wrapper (legacy bare-map format); wrap its \
         existing servers under a `mcpServers` key before editing it here"
            .to_string(),
    )
}

pub enum ServerEdit {
    Add(Value),
    Save(Value),
    Remove,
}

/// Returns false for an add collision or an absent removal.
pub fn edit_server(
    paths: &McpPaths,
    scope: WritableScopeDto,
    name: &str,
    edit: ServerEdit,
    revision: Option<&str>,
) -> Result<bool, String> {
    edit_servers(paths, scope, vec![(name, edit)], revision).map(|values| values[0])
}

/// Apply edits in order against one locked document. Duplicates and missing
/// removals return false in the corresponding position.
pub fn edit_servers(
    paths: &McpPaths,
    scope: WritableScopeDto,
    edits: Vec<(&str, ServerEdit)>,
    revision: Option<&str>,
) -> Result<Vec<bool>, String> {
    use WritableScopeDto::{Local, Project, User};
    let Some(&(name, _)) = edits.first() else {
        return Ok(Vec::new());
    };
    let label = match scope {
        Local => "local",
        User => "user",
        Project => "project",
    };
    let mutate = |map: &mut Map<String, Value>| -> Result<Vec<bool>, String> {
        if let Some(expected) = revision {
            crate::mcp_admin::ensure_scope_revision(paths, label, expected)?;
        }
        ensure_servers_key_is_object_or_absent(map).map_err(|e| format!("{name}: {e}"))?;
        Ok(edits
            .into_iter()
            .map(|(name, edit)| {
                if matches!(edit, ServerEdit::Remove) {
                    return map
                        .get_mut("mcpServers")
                        .and_then(Value::as_object_mut)
                        .and_then(|servers| servers.remove(name))
                        .is_some();
                }
                let servers = map
                    .entry("mcpServers")
                    .or_insert_with(|| Value::Object(Map::new()))
                    .as_object_mut()
                    .expect("validated mcpServers");
                match edit {
                    ServerEdit::Add(_) if servers.contains_key(name) => false,
                    ServerEdit::Save(value) | ServerEdit::Add(value) => {
                        servers.insert(name.to_owned(), value);
                        true
                    }
                    ServerEdit::Remove => unreachable!(),
                }
            })
            .collect())
    };
    if matches!(scope, Project) {
        return edit_project_document(&project_mcp_path(&paths.project_dir), |path| {
            let mut map = read_json_object(path)?;
            ensure_project_file_is_wrapped_or_empty(&map)?;
            let before = map.clone();
            let changed = mutate(&mut map)?;
            let text = if before == map {
                None
            } else {
                Some(serde_json::to_string_pretty(&map).map_err(|e| e.to_string())?)
            };
            Ok((changed, text))
        });
    }
    let mut outcome = Ok(Vec::new());
    let key = project_path_for_config(&paths.project_dir);
    let apply = |mut map: Map<String, Value>| {
        outcome = mutate(&mut map);
        map
    };
    if matches!(scope, User) {
        save_map(&paths.global_config_path, apply)
    } else {
        save_project_config(&paths.global_config_path, &key, apply)
    }
    .map_err(|e| format!("cannot edit mcpServers.{name}: {e}"))?;
    outcome
}

pub fn upsert_server(
    paths: &McpPaths,
    scope: WritableScopeDto,
    name: &str,
    config: Value,
) -> Result<(), String> {
    let label = match scope {
        WritableScopeDto::User => "user",
        WritableScopeDto::Local => "local",
        WritableScopeDto::Project => "project",
    };
    crate::mcp_admin::validate_single_server(label, name, &config)?;
    edit_server(paths, scope, name, ServerEdit::Save(config), None).map(|_| ())
}

pub fn remove_server(paths: &McpPaths, scope: WritableScopeDto, name: &str) -> Result<(), String> {
    edit_server(paths, scope, name, ServerEdit::Remove, None).map(|_| ())
}

/// Reconcile the live registry against the three writable on-disk MCP scopes.
///
/// Plugin/managed/agent registrations are preserved by scope and are never
/// removed here.
pub async fn reconcile_writable_servers(
    registry: &McpRegistry,
    paths: &McpPaths,
) -> Result<(), String> {
    let desired = mcp::json_config::load_writable_snapshot(
        &project_mcp_path(&paths.project_dir),
        &paths.global_config_path,
        &paths.project_dir,
    )?;
    let desired_names: std::collections::BTreeSet<String> =
        desired.iter().map(|config| config.name.clone()).collect();

    let mut failures = Vec::new();
    for config in desired {
        if let Some(current) = registry.get_config(&config.name).await {
            if !matches!(
                current.scope,
                ConfigScope::Settings(lingxi_core::types::SettingsScope::User)
                    | ConfigScope::Settings(lingxi_core::types::SettingsScope::Local)
                    | ConfigScope::Settings(lingxi_core::types::SettingsScope::Project)
            ) {
                // Plugin/managed/agent/dynamic servers own their registry slot.
                // A writable definition with the same name stays on disk but
                // cannot displace the runtime-injected owner.
                continue;
            }
        }
        if let Err(error) = registry.replace_config_atomically(config.clone()).await {
            failures.push(format!("{}: {error}", config.name));
        }
    }
    let mut removed = Vec::new();
    for name in registry.server_names().await {
        let Some(current) = registry.get_config(&name).await else {
            continue;
        };
        if matches!(
            current.scope,
            ConfigScope::Settings(lingxi_core::types::SettingsScope::User)
                | ConfigScope::Settings(lingxi_core::types::SettingsScope::Local)
                | ConfigScope::Settings(lingxi_core::types::SettingsScope::Project)
        ) && !desired_names.contains(&name)
        {
            removed.push((name, current));
        }
    }
    failures.extend(registry.retire_settings_batch(removed).await);

    if failures.is_empty() {
        Ok(())
    } else {
        Err(format!("MCP refresh incomplete: {}", failures.join("; ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::tempdir;

    fn paths(dir: &Path) -> McpPaths {
        McpPaths {
            project_dir: dir.to_path_buf(),
            global_config_path: dir.join(".lingxi.json"),
        }
    }

    #[test]
    fn batch_edits_preserve_order_and_never_replace_duplicates() {
        let dir = tempdir().unwrap();
        let paths = paths(dir.path());
        let add = |cmd| ServerEdit::Add(json!({"command":cmd}));
        let results = edit_servers(
            &paths,
            WritableScopeDto::Project,
            vec![
                ("a", add("first")),
                ("a", add("duplicate")),
                ("b", add("second")),
            ],
            None,
        )
        .unwrap();
        assert_eq!(results, [true, false, true]);
        let doc = read_json_object(&project_mcp_path(dir.path())).unwrap();
        assert_eq!(doc["mcpServers"]["a"]["command"], "first");
        assert_eq!(doc["mcpServers"]["b"]["command"], "second");
    }

    #[test]
    fn concurrent_project_edits_preserve_both_changes_and_reject_stale_revisions() {
        let dir = tempdir().unwrap();
        let p = paths(dir.path());
        let path = project_mcp_path(&p.project_dir);
        let race = |ops: [(&str, ServerEdit); 2], rev: Option<&str>| {
            let barrier = std::sync::Barrier::new(2);
            std::thread::scope(|scope| {
                let tasks = ops.map(|(name, op)| {
                    let (p, b) = (&p, &barrier);
                    scope.spawn(move || {
                        b.wait();
                        edit_server(p, WritableScopeDto::Project, name, op, rev)
                    })
                });
                tasks.map(|t| t.join().unwrap())
            })
        };
        let add = || ServerEdit::Add(json!({"command":"echo"}));
        assert_eq!(
            race([("a", add()), ("b", add())], None),
            [Ok(true), Ok(true)]
        );
        assert_eq!(
            race([("a", ServerEdit::Remove), ("c", add())], None),
            [Ok(true), Ok(true)]
        );
        let doc = read_json_object(&path).unwrap();
        assert_eq!(
            doc["mcpServers"],
            json!({"b":{"command":"echo"},"c":{"command":"echo"}})
        );
        let rev = plugin::plugin_source_sha256(&std::fs::read(path).unwrap());
        let results = race([("d", add()), ("e", add())], Some(&rev));
        assert_eq!(results.iter().filter(|r| matches!(r, Ok(true))).count(), 1);
        assert!(results
            .iter()
            .any(|r| matches!(r,Err(e) if e.contains("revision conflict"))));
    }

    #[test]
    fn mcp_invalid_upsert_and_duplicate_creation_preserve_working_entry() {
        let dir = tempdir().unwrap();
        let p = paths(dir.path());
        let file = project_mcp_path(dir.path());
        upsert_server(
            &p,
            WritableScopeDto::Project,
            "one",
            json!({"command":"first"}),
        )
        .unwrap();
        let before = std::fs::read(&file).unwrap();
        assert!(upsert_server(&p, WritableScopeDto::Project, "one", json!({})).is_err());
        let revision = plugin::plugin_source_sha256(&before);
        let change = json!({"scope":"project","name":"one","config":{"command":"second"},"create_only":true});
        assert!(crate::mcp_admin::save_server_entry(&p, &revision, &change.to_string()).is_err());
        assert_eq!(std::fs::read(file).unwrap(), before);
    }

    /// Brief's canonical Project-scope round-trip: write lands in
    /// `<project>/.mcp.json` under `mcpServers`, and removal deletes the
    /// entry. Also confirms the REAL `mcp::json_config` parser (not this
    /// module's own reader) accepts what was written and resolves the same
    /// `command`/`args` — a round-trip through only this module's own reader
    /// would prove the two halves agree with each other, not that either
    /// matches what the reader oracle expects.
    #[test]
    fn project_scope_servers_round_trip_through_dot_mcp_json() {
        let dir = tempdir().unwrap();
        let p = paths(dir.path());
        upsert_server(
            &p,
            WritableScopeDto::Project,
            "linear",
            json!({ "command": "npx", "args": ["-y", "linear-mcp"] }),
        )
        .unwrap();

        let raw = std::fs::read_to_string(dir.path().join(".mcp.json")).unwrap();
        let parsed: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            parsed["mcpServers"]["linear"]["command"], "npx",
            "a project-scope server must land in <project>/.mcp.json under mcpServers"
        );

        let cfgs = mcp::parse_mcp_json_string(
            &raw,
            mcp::ConfigScope::Settings(lingxi_core::types::SettingsScope::Project),
        )
        .unwrap();
        assert_eq!(cfgs.len(), 1);
        assert_eq!(cfgs[0].name, "linear");
        match &cfgs[0].spec {
            lingxi_core::host::McpTransportSpec::Stdio { command, args, .. } => {
                assert_eq!(command, "npx");
                assert_eq!(args, &vec!["-y".to_string(), "linear-mcp".to_string()]);
            }
            other => panic!("expected Stdio, got {other:?}"),
        }

        remove_server(&p, WritableScopeDto::Project, "linear").unwrap();
        let after: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join(".mcp.json")).unwrap())
                .unwrap();
        assert!(
            after["mcpServers"].get("linear").is_none(),
            "removal must delete the entry, got: {after}"
        );
    }

    /// `User` scope lands in `~/.lingxi.json`'s TOP-LEVEL `mcpServers`, and a
    /// pre-existing unrelated key (`numStartups`) — the exact shape a real
    /// global config carries — survives verbatim. Also confirmed against the
    /// real global-config-only parser (`parse_global_config_mcp_servers`,
    /// which has NO bare-map fallback).
    #[test]
    fn user_scope_servers_round_trip_through_global_config_and_preserves_siblings() {
        let dir = tempdir().unwrap();
        let p = paths(dir.path());
        std::fs::write(
            &p.global_config_path,
            r#"{"numStartups":7,"oauthAccount":{"emailAddress":"x@y.z"}}"#,
        )
        .unwrap();

        upsert_server(
            &p,
            WritableScopeDto::User,
            "mem",
            json!({ "command": "mcp-memory" }),
        )
        .unwrap();

        let raw = std::fs::read_to_string(&p.global_config_path).unwrap();
        let parsed: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["mcpServers"]["mem"]["command"], "mcp-memory");
        assert_eq!(
            parsed["numStartups"], 7,
            "an unrelated top-level key must survive the write verbatim"
        );
        assert_eq!(parsed["oauthAccount"]["emailAddress"], "x@y.z");

        let cfgs = mcp::parse_global_config_mcp_servers(
            &raw,
            mcp::ConfigScope::Settings(lingxi_core::types::SettingsScope::User),
        )
        .unwrap();
        assert_eq!(cfgs.len(), 1);
        assert_eq!(cfgs[0].name, "mem");

        remove_server(&p, WritableScopeDto::User, "mem").unwrap();
        let after: Value =
            serde_json::from_str(&std::fs::read_to_string(&p.global_config_path).unwrap()).unwrap();
        assert!(after["mcpServers"].get("mem").is_none());
        assert_eq!(
            after["numStartups"], 7,
            "removal must also leave unrelated keys untouched"
        );
    }

    /// `Local` scope lands under `projects[<canonical-key>].mcpServers` in
    /// `~/.lingxi.json` — NOT the top level (a scope-mapping bug — e.g. Local
    /// writing to the User location — is invisible to a test that only
    /// exercises one scope, so this scope is asserted on its own, at its own
    /// path within the file).
    #[test]
    fn local_scope_servers_round_trip_under_projects_key() {
        let dir = tempdir().unwrap();
        let p = paths(dir.path());

        upsert_server(
            &p,
            WritableScopeDto::Local,
            "loc",
            json!({ "command": "loc-cmd" }),
        )
        .unwrap();

        let raw = std::fs::read_to_string(&p.global_config_path).unwrap();
        let parsed: Value = serde_json::from_str(&raw).unwrap();
        let key = project_path_for_config(dir.path());
        assert_eq!(
            parsed["projects"][&key]["mcpServers"]["loc"]["command"], "loc-cmd",
            "a Local-scope server must land under projects[<key>].mcpServers, got: {parsed}"
        );
        assert!(
            parsed.get("mcpServers").is_none(),
            "Local scope must NOT write the top-level mcpServers (that's User's location)"
        );

        let cfgs = mcp::parse_local_config_mcp_servers(
            &raw,
            &key,
            mcp::ConfigScope::Settings(lingxi_core::types::SettingsScope::Local),
        )
        .unwrap();
        assert_eq!(cfgs.len(), 1);
        assert_eq!(cfgs[0].name, "loc");

        remove_server(&p, WritableScopeDto::Local, "loc").unwrap();
        let after: Value =
            serde_json::from_str(&std::fs::read_to_string(&p.global_config_path).unwrap()).unwrap();
        assert!(after["projects"][&key]["mcpServers"].get("loc").is_none());
    }

    /// The scope-mapping regression this suite exists to catch: writing the
    /// SAME server name to all three scopes must produce three DISTINCT
    /// on-disk locations, never collapsing two of them together. A swapped
    /// `Project`/`User` (or any other pairwise swap) branch would make one of
    /// these three assertions fail.
    #[test]
    fn all_three_scopes_land_at_distinct_paths_for_the_same_name() {
        let dir = tempdir().unwrap();
        let p = paths(dir.path());
        for (scope, marker) in [
            (WritableScopeDto::User, "user-cmd"),
            (WritableScopeDto::Local, "local-cmd"),
            (WritableScopeDto::Project, "project-cmd"),
        ] {
            upsert_server(&p, scope, "shared-name", json!({ "command": marker })).unwrap();
        }

        let project_raw = std::fs::read_to_string(dir.path().join(".mcp.json")).unwrap();
        let project: Value = serde_json::from_str(&project_raw).unwrap();
        assert_eq!(
            project["mcpServers"]["shared-name"]["command"],
            "project-cmd"
        );

        let global_raw = std::fs::read_to_string(&p.global_config_path).unwrap();
        let global: Value = serde_json::from_str(&global_raw).unwrap();
        assert_eq!(
            global["mcpServers"]["shared-name"]["command"], "user-cmd",
            "User scope must be the global config's TOP LEVEL"
        );
        let key = project_path_for_config(dir.path());
        assert_eq!(
            global["projects"][&key]["mcpServers"]["shared-name"]["command"], "local-cmd",
            "Local scope must be the global config's projects[<key>] sub-object"
        );
    }

    /// Global constraint: a non-empty, invalid-JSON target file must never be
    /// overwritten by any of the three scopes.
    #[test]
    fn a_broken_target_file_is_never_overwritten_in_any_scope() {
        let dir = tempdir().unwrap();
        let p = paths(dir.path());

        std::fs::write(project_mcp_path(dir.path()), "{ not json").unwrap();
        std::fs::write(&p.global_config_path, "{ not json").unwrap();

        for scope in [
            WritableScopeDto::Project,
            WritableScopeDto::User,
            WritableScopeDto::Local,
        ] {
            let err = upsert_server(&p, scope, "x", json!({ "command": "x" })).unwrap_err();
            assert!(
                err.contains("not valid JSON") || err.to_lowercase().contains("invalid"),
                "expected a broken-JSON refusal for {scope:?}, got: {err}"
            );
        }

        assert_eq!(
            std::fs::read_to_string(project_mcp_path(dir.path())).unwrap(),
            "{ not json",
            "the broken project file must survive byte-for-byte"
        );
        assert_eq!(
            std::fs::read_to_string(&p.global_config_path).unwrap(),
            "{ not json",
            "the broken global config file must survive byte-for-byte"
        );
    }

    /// Removing a name that was never present is a successful no-op, not an
    /// error — matching the brief's idempotent-removal contract. Critically,
    /// "no-op" must mean NO FILE IS CREATED: a naive implementation that
    /// unconditionally writes back the (unchanged) in-memory map after a
    /// no-op removal would materialize `<project>/.mcp.json` — or
    /// `~/.lingxi.json` — purely as a side effect of doing nothing, which is
    /// exactly the Minor-1 regression this test now pins.
    #[test]
    fn removing_an_absent_server_is_not_an_error_and_creates_no_file() {
        let dir = tempdir().unwrap();
        let p = paths(dir.path());
        remove_server(&p, WritableScopeDto::Project, "never-existed").unwrap();
        remove_server(&p, WritableScopeDto::User, "never-existed").unwrap();
        remove_server(&p, WritableScopeDto::Local, "never-existed").unwrap();

        assert!(
            !project_mcp_path(dir.path()).exists(),
            "a no-op Project removal must not create .mcp.json"
        );
        assert!(
            !p.global_config_path.exists(),
            "a no-op User/Local removal must not create ~/.lingxi.json"
        );
    }

    /// The removal counterpart: removing a name that IS present, from a file
    /// that already existed with unrelated content, must still write (the
    /// no-write skip above must not swallow a REAL removal too).
    #[test]
    fn removing_a_present_server_still_writes() {
        let dir = tempdir().unwrap();
        let p = paths(dir.path());
        upsert_server(
            &p,
            WritableScopeDto::Project,
            "linear",
            json!({ "command": "npx" }),
        )
        .unwrap();
        remove_server(&p, WritableScopeDto::Project, "linear").unwrap();
        let raw = std::fs::read_to_string(project_mcp_path(dir.path())).unwrap();
        let parsed: Value = serde_json::from_str(&raw).unwrap();
        assert!(parsed["mcpServers"].get("linear").is_none());
    }

    /// Minor-2 (race proxy): if `mcpServers` is a non-object at write time —
    /// whether it was already malformed, or a concurrent writer replaced it
    /// between two reads — the shared `save_map` writer's mutator silently
    /// no-ops and reports `Ok(false)` (indistinguishable from "already had
    /// these bytes"). The post-write verification must turn that into an
    /// Err rather than letting the caller believe the server was added, AND
    /// the malformed value must survive untouched (never coerced).
    #[test]
    fn user_scope_non_object_mcp_servers_value_is_never_reported_as_success() {
        let dir = tempdir().unwrap();
        let p = paths(dir.path());
        std::fs::write(&p.global_config_path, r#"{"mcpServers":"oops"}"#).unwrap();

        let err = upsert_server(&p, WritableScopeDto::User, "new", json!({ "command": "n" }))
            .unwrap_err();
        assert!(
            err.contains("mcpServers") && err.contains("new"),
            "expected a refusal naming the key and server, got: {err}"
        );
        assert_eq!(
            std::fs::read_to_string(&p.global_config_path).unwrap(),
            r#"{"mcpServers":"oops"}"#,
            "the malformed value must never be coerced or overwritten"
        );
    }

    /// Minor-2b: `migrations::global_config::save_project_config` silently
    /// fails to insert (and still returns `Ok(true)`) when the global
    /// config's `projects` key exists but is not an object — this module
    /// cannot change that shared writer, so it must detect the condition
    /// itself via post-write verification and report failure rather than
    /// passing the shared writer's `Ok(true)` straight through.
    #[test]
    fn local_scope_reports_failure_when_projects_key_is_not_an_object() {
        let dir = tempdir().unwrap();
        let p = paths(dir.path());
        std::fs::write(&p.global_config_path, r#"{"projects":"oops"}"#).unwrap();

        let err = upsert_server(
            &p,
            WritableScopeDto::Local,
            "new",
            json!({ "command": "n" }),
        )
        .unwrap_err();
        assert!(
            err.contains("new") || err.contains("mcpServers"),
            "expected a refusal naming what could not be confirmed, got: {err}"
        );
    }

    /// Same Minor-2 race-proxy as the `User`-scope test above, but for
    /// `Local` scope's `projects[<key>].mcpServers`.
    #[test]
    fn local_scope_non_object_mcp_servers_value_is_never_reported_as_success() {
        let dir = tempdir().unwrap();
        let p = paths(dir.path());
        let key = project_path_for_config(dir.path());
        let mut projects = Map::new();
        projects.insert(key, json!({ "mcpServers": "oops" }));
        let mut global = Map::new();
        global.insert("projects".to_string(), Value::Object(projects));
        std::fs::write(
            &p.global_config_path,
            serde_json::to_string(&Value::Object(global)).unwrap(),
        )
        .unwrap();

        let err = upsert_server(
            &p,
            WritableScopeDto::Local,
            "new",
            json!({ "command": "n" }),
        )
        .unwrap_err();
        assert!(
            err.contains("mcpServers") && err.contains("new"),
            "expected a refusal naming the key and server, got: {err}"
        );
    }

    /// A legacy bare-map `.mcp.json` (no `mcpServers` wrapper) must be
    /// refused rather than silently shadowed: `json_config`'s
    /// `parsed.mcpServers || parsed` precedence means adding a `mcpServers`
    /// key would make the existing bare entry invisible to every reader.
    #[test]
    fn bare_map_project_file_is_refused_not_silently_shadowed() {
        let dir = tempdir().unwrap();
        let p = paths(dir.path());
        std::fs::write(
            project_mcp_path(dir.path()),
            r#"{"legacy":{"command":"legacy-cmd"}}"#,
        )
        .unwrap();

        let err = upsert_server(
            &p,
            WritableScopeDto::Project,
            "new",
            json!({ "command": "n" }),
        )
        .unwrap_err();
        assert!(
            err.contains("bare-map"),
            "expected a bare-map refusal, got: {err}"
        );
        assert_eq!(
            std::fs::read_to_string(project_mcp_path(dir.path())).unwrap(),
            r#"{"legacy":{"command":"legacy-cmd"}}"#,
            "the bare-map file must survive untouched"
        );
    }

    /// A `mcpServers` value that exists but is not a JSON object (e.g. a
    /// string) must never be silently coerced into an object.
    #[test]
    fn non_object_mcp_servers_value_is_refused() {
        let dir = tempdir().unwrap();
        let p = paths(dir.path());
        std::fs::write(project_mcp_path(dir.path()), r#"{"mcpServers":"oops"}"#).unwrap();

        let err = upsert_server(
            &p,
            WritableScopeDto::Project,
            "new",
            json!({ "command": "n" }),
        )
        .unwrap_err();
        assert!(
            err.contains("not a JSON object"),
            "expected a non-object refusal, got: {err}"
        );
    }
}
