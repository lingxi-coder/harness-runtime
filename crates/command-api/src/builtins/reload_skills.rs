//! `/reload-skills` — re-scan disk skill directories and refresh the live
//! command registry's skill-sourced entries.
//!
//! Ported from the claude-code TS `local` / `post-text` command
//! `reload-skills/index.ts` (binary v2.1.198: name registered as `Xtf` /
//! `gur`, handler body `Qtf` in module `zrc`):
//!
//! ```js
//! Jtf = async (e, t) => {
//!   let n = Lt(), r = await ZR(n), o = new Set(r.map((p) => p.name));
//!   GI(), Bj();
//!   let s = await ZR(n), i = new Set(s.map((p) => p.name));
//!   T2.emit();
//!   a = Un(s, (p) => !o.has(p.name)),
//!   l = Un(r, (p) => !i.has(p.name)),
//!   c = [];
//!   if (a > 0) c.push(`${a} added`);
//!   if (l > 0) c.push(`${l} removed`);
//!   let u = c.length > 0 ? c.join(", ") : "no changes",
//!       d = Ql() ? " (custom skills are disabled in safe mode)" : "";
//!   return { type: "text", value: `Reloaded skills: ${s.length} ${un(s.length,"skill")} available (${u})${d}` };
//! };
//! ```
//!
//! `ZR(n)` reads the current *live* skill-command list (cached), `GI()`
//! invalidates that cache, and `Bj()` re-populates it from disk — the second
//! `ZR(n)` call then reflects the fresh on-disk state. `Un` is a count-matching
//! filter (added = names in the new set absent from the old one; removed =
//! names in the old set absent from the new one), `un` is the singular/plural
//! word helper, and `Ql()` is the CLI `--safe-mode` flag.
//!
//! ## Port mapping
//!
//! Explicit reloads always read a fresh disk snapshot. Nested discovery can
//! extend the last snapshot from this conversation when only roots were
//! appended. Files are read off-lock. Recheck the registry generation before
//! atomically resolving collisions, replacing disk rows and publishing the
//! current handlers. The user-facing delta is computed from registry names.

use crate::model::{BuiltinCommandHandler, CommandResult};
use crate::parser::ParsedSlashCommand;
use crate::CommandRegistry;
use async_trait::async_trait;
use std::path::PathBuf;
use std::sync::{Arc, Weak};
use tokio::sync::RwLock;

type PostReloadFinalizer = Arc<dyn Fn(&mut CommandRegistry) + Send + Sync>;
/// Read descriptors before publication, then install them in the same mutation as disk skills.
pub type PrepareReload =
    Arc<dyn Fn() -> Box<dyn FnOnce(&mut CommandRegistry) + Send> + Send + Sync>;

/// Verbatim TS metadata (`reload-skills/index.ts`, v2.1.198).
const DESCRIPTION: &str = "Pick up skills added or changed on disk during this session";

/// Filesystem roots the skill loader re-scans on every invocation. Mirrors
/// [`crate::builtins::skills::SkillsHandler`]'s `SkillsRoots`, plus `home` — the
/// upward-walk boundary [`crate::markdown_loader::load_skill_markdown_files_with_roots`]
/// requires that the `/skills` viewer doesn't need (it only lists, it doesn't
/// call the registry-mutating loader).
#[derive(Debug, Clone, Default)]
struct ReloadSkillsRoots {
    cwd: PathBuf,
    lingxi_home: PathBuf,
    managed_dir: Option<PathBuf>,
    home: PathBuf,
    additional_skill_dirs: Vec<PathBuf>,
    additional_command_dirs: Vec<PathBuf>,
}

/// Parsed inputs retained by one live conversation during nested discovery.
/// Never reused across a policy change, an explicit reload or a new registry.
#[derive(Default)]
pub struct NestedSkillSnapshot {
    revision: Weak<()>,
    roots: ReloadSkillsRoots,
    legacy: Vec<crate::markdown_loader::MarkdownCommandFile>,
    skills: Vec<crate::markdown_loader::SkillMarkdownCommandFile>,
    physical_files: std::collections::HashSet<(u64, u64)>,
    reload_legacy: bool,
}

impl NestedSkillSnapshot {
    fn extends(&self, handler: &ReloadSkillsHandler, revision: &Weak<()>) -> bool {
        let roots = &handler.roots;
        self.revision.ptr_eq(revision)
            && self.reload_legacy == handler.reload_legacy_commands
            && self.roots.cwd == roots.cwd
            && self.roots.home == roots.home
            && self.roots.lingxi_home == roots.lingxi_home
            && self.roots.managed_dir == roots.managed_dir
            && self.roots.additional_command_dirs == roots.additional_command_dirs
            && roots.additional_skill_dirs.len() > self.roots.additional_skill_dirs.len()
            && roots
                .additional_skill_dirs
                .starts_with(&self.roots.additional_skill_dirs)
    }
}

/// `/reload-skills` handler — a 1:1 port of `Jtf` (`reload-skills/index.ts`).
///
/// Holds a weak handle to the live command registry so a registry-owned
/// handler does not keep its own registry alive after the session shuts down.
pub struct ReloadSkillsHandler {
    registry: Weak<RwLock<CommandRegistry>>,
    roots: ReloadSkillsRoots,
    /// `Ql()` — the CLI `--safe-mode` flag. When set, the skill partition stays
    /// empty: reload may invalidate stale entries but must not rediscover
    /// on-disk customization that boot intentionally disabled.
    safe_mode: bool,
    /// Native bare mode admits only skills from explicit additional roots.
    additional_skills_only: bool,
    managed_only: bool,
    /// Host opt-in: also reload legacy `.lingxi/commands/*.md` entries
    /// inside the same locked mutation so decoy command names cannot surface
    /// between disk reload and bundled restoration.
    reload_legacy_commands: bool,
    /// Optional synchronous finalizer that runs while the registry write lock is
    /// still held, after disk-backed prompt commands have been reloaded.
    post_reload_finalizer: Option<PrepareReload>,
}

impl ReloadSkillsHandler {
    /// Construct a handler with default roots (current working directory /
    /// `$LINGXI_CONFIG_DIR` or `~/.claude` / no managed dir / no additional
    /// dirs / safe mode off). Mirrors [`crate::builtins::skills::SkillsHandler::new`].
    #[must_use]
    pub fn new(registry: Arc<RwLock<CommandRegistry>>) -> Self {
        Self {
            registry: Arc::downgrade(&registry),
            roots: ReloadSkillsRoots {
                cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
                lingxi_home: lingxi_home_dir(),
                managed_dir: None,
                home: home_dir(),
                additional_skill_dirs: Vec::new(),
                additional_command_dirs: Vec::new(),
            },
            safe_mode: false,
            additional_skills_only: false,
            managed_only: false,
            reload_legacy_commands: false,
            post_reload_finalizer: None,
        }
    }

    /// Construct a handler pinned to explicit roots, including the managed
    /// dir, additional skill dirs, and the safe-mode display gate. Mirrors
    /// [`crate::builtins::skills::SkillsHandler::with_all_roots`] with the extra `home`
    /// boundary the registry-mutating loader needs, and `safe_mode` for the
    /// `Ql()` note.
    #[must_use]
    pub fn with_all_roots(
        registry: Arc<RwLock<CommandRegistry>>,
        cwd: PathBuf,
        lingxi_home: PathBuf,
        managed_dir: Option<PathBuf>,
        home: PathBuf,
        additional_skill_dirs: Vec<PathBuf>,
        safe_mode: bool,
    ) -> Self {
        Self {
            registry: Arc::downgrade(&registry),
            roots: ReloadSkillsRoots {
                cwd,
                lingxi_home,
                managed_dir,
                home,
                additional_skill_dirs,
                additional_command_dirs: Vec::new(),
            },
            safe_mode,
            additional_skills_only: false,
            managed_only: false,
            reload_legacy_commands: false,
            post_reload_finalizer: None,
        }
    }

    /// Opt into reloading legacy `.lingxi/commands/*.md` entries and then run a
    /// synchronous finalizer before releasing the registry write lock.
    #[must_use]
    pub fn with_locked_post_reload_finalizer(
        mut self,
        reload_legacy_commands: bool,
        finalizer: PostReloadFinalizer,
    ) -> Self {
        self.reload_legacy_commands = reload_legacy_commands;
        self.post_reload_finalizer = Some(Arc::new(move || {
            let finish = finalizer.clone();
            Box::new(move |reg| finish(reg))
        }));
        self
    }

    /// Use the host's lock-free preparation step on startup and explicit reloads.
    #[must_use]
    pub fn with_reload_preparation(mut self, prepare: PrepareReload) -> Self {
        self.reload_legacy_commands = true;
        self.post_reload_finalizer = Some(prepare);
        self
    }

    /// Retain live legacy-command roots along with the skill roots on reload.
    #[must_use]
    pub fn with_additional_command_dirs(mut self, directories: Vec<PathBuf>) -> Self {
        self.reload_legacy_commands = true;
        self.roots.additional_command_dirs = directories;
        self
    }

    /// Keep bare-mode reloads on the explicitly registered skills producer.
    #[must_use]
    pub fn with_additional_skills_only(mut self, additional_only: bool) -> Self {
        self.additional_skills_only = additional_only;
        self
    }

    /// Preserve strict plugin policy on all reload paths.
    #[must_use]
    pub fn with_managed_only(mut self, managed_only: bool) -> Self {
        self.managed_only = managed_only;
        self
    }
}

/// `$LINGXI_CONFIG_DIR` when set (claude-code `tr()` `??`: an empty value is
/// honored verbatim), else `$HOME/.claude` (`$USERPROFILE` fallback for
/// Windows) — byte-identical helper to [`crate::builtins::skills::lingxi_home_dir`]
/// (private to that module, so duplicated here per the existing per-module
/// convention).
fn lingxi_home_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os(branding::CONFIG_DIR_ENV) {
        return PathBuf::from(dir);
    }
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map_or_else(
            || PathBuf::from(".").join(branding::DOT_DIR),
            |h| PathBuf::from(h).join(branding::DOT_DIR),
        )
}

/// The bare home directory (upward-walk stop boundary for the project skill
/// layer), independent of `lingxi_home`'s `.lingxi`/`$LINGXI_CONFIG_DIR`
/// suffix. No `dirs` crate dependency in this crate, so resolved the same way
/// `lingxi_home_dir` falls back — from `$HOME` / `$USERPROFILE`.
fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map_or_else(|| PathBuf::from("."), PathBuf::from)
}

/// Snapshot the names of every registry entry loaded from the skills layer
/// (`SlashCommand.loaded_from == Some("skills")`) — the Rust analog of the TS
/// `new Set(r.map((p) => p.name))` over `ZR(n)`'s result.
fn skill_loaded_names(reg: &CommandRegistry) -> std::collections::HashSet<Vec<u16>> {
    reg.list_all()
        .into_iter()
        .filter(|c| c.loaded_from.as_deref() == Some("skills"))
        .filter_map(|c| c.name.string_units(""))
        .collect()
}

/// Port of `Jtf`'s final template (v2.1.198):
/// `` `Reloaded skills: ${s.length} ${un(s.length,"skill")} available (${u})${d}` ``
/// where `u` is the added/removed summary (or `"no changes"`) and `d` is the
/// safe-mode note. `total` drives both the count and the `un()` pluralization
/// (singular only at exactly `1`).
fn format_reload_message(total: usize, added: usize, removed: usize, safe_mode: bool) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(2);
    if added > 0 {
        parts.push(format!("{added} added"));
    }
    if removed > 0 {
        parts.push(format!("{removed} removed"));
    }
    let changes = if parts.is_empty() {
        "no changes".to_string()
    } else {
        parts.join(", ")
    };
    let word = if total == 1 { "skill" } else { "skills" };
    let safe_suffix = if safe_mode {
        " (custom skills are disabled in safe mode)"
    } else {
        ""
    };
    format!("Reloaded skills: {total} {word} available ({changes}){safe_suffix}")
}

impl ReloadSkillsHandler {
    /// Only implicit discovery may reuse parsed files. Explicit user reloads
    /// and updates from the desktop host always call the normal handler.
    pub async fn discover_nested(
        &self,
        cache: &mut NestedSkillSnapshot,
        install: impl FnOnce(&mut CommandRegistry) + Send,
    ) -> CommandResult {
        let eligible = !self.safe_mode && !self.managed_only && !self.additional_skills_only;
        self.reload(eligible.then_some(cache), install, None).await
    }

    /// Replace the configured roots. The caller is deliberately installing a
    /// new handler, unlike a command previously fetched from the registry.
    pub async fn reload_configured(&self) -> CommandResult {
        self.reload(None, |_| {}, None).await
    }

    async fn reload(
        &self,
        mut cache: Option<&mut NestedSkillSnapshot>,
        install: impl FnOnce(&mut CommandRegistry) + Send,
        dispatched: Option<&ParsedSlashCommand>,
    ) -> CommandResult {
        let Some(registry) = self.registry.upgrade() else {
            return CommandResult::Done {
                display: Some(
                    "Could not reload skills because the live command registry is unavailable."
                        .into(),
                ),
            };
        };

        // Load disk files without holding up live listing and tool readers.
        // If another reload published while scanning, re-read against its roots.
        use crate::{builtins::custom_commands, markdown_loader as disk};
        let before = loop {
            let (revision, owned, live) = {
                let reg = registry.read().await;
                (
                    reg.snapshot_revision(),
                    reg.has_session_skill_filter(),
                    dispatched.and_then(|args| reg.get_handler(&args.name)),
                )
            };
            if let (Some(args), Some(handler)) = (dispatched, live) {
                // A sibling directory may have installed a newer handler after
                // dispatch released the read lock, or during the previous scan.
                if !std::ptr::addr_eq(Arc::as_ptr(&handler), self) {
                    return handler.handle(args).await;
                }
            }
            let roots = &self.roots;
            let mut legacy = Vec::new();
            let mut skills = Vec::new();
            let mut identities = None;
            if let Some(prior) = cache.as_deref_mut().filter(|c| c.extends(self, &revision)) {
                let extra = &roots.additional_skill_dirs[prior.roots.additional_skill_dirs.len()..];
                let added = disk::load_additional_skill_markdown_files(extra).await;
                legacy = std::mem::take(&mut prior.legacy);
                skills = std::mem::take(&mut prior.skills);
                prior.revision = Weak::new();
                // This branch can only extend the same immutable snapshot. New
                // directories need identity checks, earlier ones were deduplicated at load.
                let mut seen = std::mem::take(&mut prior.physical_files);
                skills.extend(added.into_iter().filter(|file| {
                    disk::file_identity(&file.file_path).is_none_or(|id| seen.insert(id))
                }));
                identities = Some(seen);
            } else if !self.safe_mode {
                if self.managed_only {
                    if let Some(dir) = roots
                        .managed_dir
                        .as_deref()
                        .filter(|_| !self.additional_skills_only)
                    {
                        if self.reload_legacy_commands {
                            legacy = disk::load_managed_command_markdown_files(dir).await;
                        }
                        skills = disk::load_managed_skill_markdown_files(dir).await;
                    }
                } else if self.additional_skills_only {
                    skills =
                        disk::load_additional_skill_markdown_files(&roots.additional_skill_dirs)
                            .await;
                } else {
                    if self.reload_legacy_commands {
                        let empty = roots.lingxi_home.join("__lingxi_no_managed_settings__");
                        legacy = disk::load_command_markdown_files_with_roots(
                            &roots.cwd,
                            &roots.lingxi_home,
                            roots.managed_dir.as_deref().unwrap_or(&empty),
                            &roots.home,
                            &roots.additional_command_dirs,
                        )
                        .await;
                    }
                    skills = disk::SkillDiskBatch::new(owned)
                        .files(
                            &roots.cwd,
                            &roots.lingxi_home,
                            roots.managed_dir.as_deref(),
                            &roots.home,
                            &roots.additional_skill_dirs,
                        )
                        .await;
                }
            }
            if cache.is_some() && identities.is_none() {
                identities = Some(
                    skills
                        .iter()
                        .filter_map(|f| disk::file_identity(&f.file_path))
                        .collect(),
                );
            }
            let publish = self.post_reload_finalizer.as_ref().map(|prepare| prepare());
            let mut reg = registry.write().await;
            if !revision.ptr_eq(&reg.snapshot_revision()) {
                continue;
            }
            let before = skill_loaded_names(&reg);
            // Also invalidate negative nested-directory lookups on an empty reload.
            reg.invalidate_snapshot();
            // Match cold-start precedence. The finalizer republishes workflows
            // under this same write lock, after static names are resolved.
            if self.post_reload_finalizer.is_some() {
                reg.replace_native_workflow_commands(Vec::new());
            }
            reg.unregister_loaded_from("skills");
            if self.reload_legacy_commands {
                reg.unregister_loaded_from("commands_DEPRECATED");
            }
            custom_commands::register_legacy_files(&mut reg, &legacy);
            if self.managed_only {
                custom_commands::register_managed_skills(&mut reg, &skills);
            } else {
                custom_commands::register_skill_files(&mut reg, &roots.cwd, &skills);
            }
            if let Some(finalizer) = publish {
                finalizer(&mut reg);
            }
            install(&mut reg);
            if let Some(snapshot) = cache {
                *snapshot = NestedSkillSnapshot {
                    revision: reg.snapshot_revision(),
                    roots: roots.clone(),
                    legacy,
                    skills,
                    physical_files: identities.unwrap_or_default(),
                    reload_legacy: self.reload_legacy_commands,
                };
            }
            break before;
        };

        // `s = await ZR(n)`, `i = new Set(s.map(name))` — snapshot after reload.
        let after = {
            let reg = registry.read().await;
            skill_loaded_names(&reg)
        };

        // `a = Un(s, (p) => !o.has(p.name))`, `l = Un(r, (p) => !i.has(p.name))`.
        let added = after.difference(&before).count();
        let removed = before.difference(&after).count();

        CommandResult::Done {
            display: Some(
                (format_reload_message(after.len(), added, removed, self.safe_mode)).into(),
            ),
        }
    }
}

#[async_trait]
impl BuiltinCommandHandler for ReloadSkillsHandler {
    async fn handle(&self, args: &ParsedSlashCommand) -> CommandResult {
        self.reload(None, |_| {}, Some(args)).await
    }

    fn name(&self) -> &str {
        "reload-skills"
    }

    fn description(&self) -> &str {
        DESCRIPTION
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{CommandFrontmatter, CommandSource, SlashCommand, SlashCommandKind};
    use std::fs;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Condvar, Mutex};
    use std::time::Duration;

    fn tmp_root(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock before epoch")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "lingxi-reload-skills-{name}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp root");
        dir
    }

    fn write_skill(base: &std::path::Path, name: &str, description: &str) {
        let dir = base.join(name);
        fs::create_dir_all(&dir).expect("create skill dir");
        fs::write(
            dir.join("SKILL.md"),
            format!("---\ndescription: {description}\n---\nBody\n"),
        )
        .expect("write skill");
    }

    fn args() -> ParsedSlashCommand {
        ParsedSlashCommand {
            name: "reload-skills".into(),
            raw_args: String::new().into(),
            positional_args: Vec::new(),
        }
    }

    fn bundled_cmd(name: &str) -> SlashCommand {
        SlashCommand {
            name: name.into(),
            description: format!("{name} bundled").into(),
            source: CommandSource::Bundled,
            kind: SlashCommandKind::Bundled {
                frontmatter: CommandFrontmatter::default(),
                prompt_fn: None,
            },
            loaded_from: Some("bundled".into()),
            ..SlashCommand::default()
        }
    }

    async fn run(h: &ReloadSkillsHandler) -> String {
        match h.handle(&args()).await {
            CommandResult::Done { display: Some(s) } => s
                .string_at("")
                .expect("generated reload display")
                .to_owned(),
            other => panic!("expected Done with display, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn handler_name_and_description() {
        let h = ReloadSkillsHandler::new(Arc::new(RwLock::new(CommandRegistry::new())));
        assert_eq!(h.name(), "reload-skills");
        assert_eq!(
            h.description(),
            "Pick up skills added or changed on disk during this session"
        );
    }

    #[tokio::test]
    async fn registry_owned_reload_handler_does_not_retain_registry() {
        let registry = Arc::new(RwLock::new(CommandRegistry::new()));
        let weak_registry = Arc::downgrade(&registry);
        let handler = Arc::new(ReloadSkillsHandler::new(registry.clone()));
        registry
            .write()
            .await
            .register_builtin_handler(handler.clone());

        drop(registry);
        assert!(weak_registry.upgrade().is_none());
        assert_eq!(
            run(&handler).await,
            "Could not reload skills because the live command registry is unavailable."
        );
    }

    // ---- format_reload_message: byte-exact against the binary's 4 shapes ----

    #[test]
    fn format_no_changes_zero_skills() {
        assert_eq!(
            format_reload_message(0, 0, 0, false),
            "Reloaded skills: 0 skills available (no changes)"
        );
    }

    #[test]
    fn format_one_added_singular() {
        assert_eq!(
            format_reload_message(1, 1, 0, false),
            "Reloaded skills: 1 skill available (1 added)"
        );
    }

    #[test]
    fn format_added_and_removed() {
        assert_eq!(
            format_reload_message(3, 1, 1, false),
            "Reloaded skills: 3 skills available (1 added, 1 removed)"
        );
    }

    #[test]
    fn format_no_changes_with_safe_mode_suffix() {
        assert_eq!(
            format_reload_message(2, 0, 0, true),
            "Reloaded skills: 2 skills available (no changes) (custom skills are disabled in safe mode)"
        );
    }

    // ---- end-to-end: real disk + registry ----

    #[tokio::test]
    async fn no_skills_on_disk_reports_no_changes() {
        let root = tmp_root("empty");
        let cwd = root.join("repo");
        let home = root.join("home");
        let lingxi_home = home.join(".lingxi");
        fs::create_dir_all(cwd.join(".git")).expect("git marker");
        fs::create_dir_all(&lingxi_home).expect("lingxi home");

        let registry = Arc::new(RwLock::new(CommandRegistry::new()));
        let h = ReloadSkillsHandler::with_all_roots(
            registry.clone(),
            cwd,
            lingxi_home,
            None,
            home,
            Vec::new(),
            false,
        );
        assert_eq!(
            run(&h).await,
            "Reloaded skills: 0 skills available (no changes)"
        );
        fs::remove_dir_all(root).ok();
    }

    #[tokio::test]
    async fn managed_only_reload_excludes_disk_and_additional_sources() {
        let root = tmp_root("managed-only");
        let home = root.join("home");
        let cwd = root.join("repo");
        let user = home.join(branding::DOT_DIR);
        let managed = root.join("policy");
        let extra = root.join("extra").join(branding::DOT_DIR).join("skills");
        write_skill(&user.join("skills"), "personal", "Personal");
        write_skill(
            &cwd.join(branding::DOT_DIR).join("skills"),
            "local",
            "Local",
        );
        write_skill(&extra, "additional", "Additional");
        write_skill(
            &managed.join(branding::DOT_DIR).join("skills"),
            "policy",
            "Policy",
        );
        let registry = Arc::new(RwLock::new(CommandRegistry::new()));
        let h = ReloadSkillsHandler::with_all_roots(
            registry.clone(),
            cwd,
            user,
            Some(managed),
            home,
            vec![extra],
            false,
        )
        .with_managed_only(true)
        .with_locked_post_reload_finalizer(true, Arc::new(|_| {}));
        run(&h).await;
        let reg = registry.read().await;
        assert!(reg.resolve(&"policy".into()).is_some());
        for name in ["personal", "local", "additional"] {
            assert!(reg.resolve(&name.into()).is_none());
        }
        fs::remove_dir_all(root).ok();
    }

    #[tokio::test]
    async fn discovers_new_skill_added_since_construction() {
        let root = tmp_root("added");
        let cwd = root.join("repo");
        let home = root.join("home");
        let lingxi_home = home.join(".lingxi");
        fs::create_dir_all(cwd.join(".git")).expect("git marker");
        fs::create_dir_all(&lingxi_home).expect("lingxi home");
        write_skill(&cwd.join(".lingxi").join("skills"), "demo", "Demo skill");

        let registry = Arc::new(RwLock::new(CommandRegistry::new()));
        let h = ReloadSkillsHandler::with_all_roots(
            registry.clone(),
            cwd,
            lingxi_home,
            None,
            home,
            Vec::new(),
            false,
        );
        assert_eq!(
            run(&h).await,
            "Reloaded skills: 1 skill available (1 added)"
        );
        fs::remove_dir_all(root).ok();
    }

    #[tokio::test]
    async fn nested_skill_discovery_extends_one_snapshot_and_explicit_reload_invalidates_it() {
        let root = tmp_root("discovery");
        let cwd = root.join("workspace");
        let home = root.join("config");
        let first = cwd.join("frontend/.lingxi/skills");
        let second = cwd.join("backend/.lingxi/skills");
        let third = cwd.join("third/.lingxi/skills");
        write_skill(&first, "notes", "frontend");
        write_skill(&second, "notes", "backend");
        write_skill(&third, "extra", "third");
        write_skill(&home.join("skills"), "base", "initial");
        let registry = Arc::new(RwLock::new(CommandRegistry::new()));
        let handler = |dirs| {
            ReloadSkillsHandler::with_all_roots(
                registry.clone(),
                cwd.clone(),
                home.clone(),
                None,
                root.clone(),
                dirs,
                false,
            )
        };
        let mut cache = NestedSkillSnapshot::default();
        let one = Arc::new(handler(vec![first.clone()]));
        one.discover_nested(&mut cache, |reg| reg.register_builtin_handler(one.clone()))
            .await;
        let delayed = registry
            .read()
            .await
            .get_handler(&"reload-skills".into())
            .unwrap();
        assert!(registry.read().await.resolve(&"notes".into()).is_some());
        write_skill(&home.join("skills"), "base", "edited");
        #[cfg(unix)]
        crate::markdown_loader::CHECKED_FILES.set(Some(Vec::new()));
        let two = Arc::new(handler(vec![first.clone(), second.clone()]));
        two.discover_nested(&mut cache, |reg| reg.register_builtin_handler(two.clone()))
            .await;
        #[cfg(unix)]
        {
            let calls = crate::markdown_loader::CHECKED_FILES.take().unwrap();
            assert!(!calls.is_empty());
            assert!(
                calls.iter().all(|path| path.starts_with(&second)),
                "{calls:?}"
            );
        }
        {
            let reg = registry.read().await;
            assert!(reg.resolve(&"frontend:notes".into()).is_some());
            assert!(reg.resolve(&"backend:notes".into()).is_some());
            assert_eq!(
                reg.resolve(&"base".into())
                    .unwrap()
                    .description
                    .string_at(""),
                Some("initial")
            );
        }
        delayed.handle(&args()).await;
        assert!(registry
            .read()
            .await
            .resolve(&"backend:notes".into())
            .is_some());
        handler(vec![first, second, third])
            .discover_nested(&mut cache, |_| {})
            .await;
        let reg = registry.read().await;
        assert!(reg.resolve(&"extra".into()).is_some());
        assert_eq!(
            reg.resolve(&"base".into())
                .unwrap()
                .description
                .string_at(""),
            Some("edited")
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn second_reload_with_unchanged_disk_reports_no_changes() {
        let root = tmp_root("stable");
        let cwd = root.join("repo");
        let home = root.join("home");
        let lingxi_home = home.join(".lingxi");
        fs::create_dir_all(cwd.join(".git")).expect("git marker");
        fs::create_dir_all(&lingxi_home).expect("lingxi home");
        write_skill(&cwd.join(".lingxi").join("skills"), "demo", "Demo skill");

        let registry = Arc::new(RwLock::new(CommandRegistry::new()));
        let h = ReloadSkillsHandler::with_all_roots(
            registry.clone(),
            cwd,
            lingxi_home,
            None,
            home,
            Vec::new(),
            false,
        );
        assert_eq!(
            run(&h).await,
            "Reloaded skills: 1 skill available (1 added)"
        );
        // Nothing changed on disk between calls -> the second reload sees the
        // same name in `before` and `after`.
        assert_eq!(
            run(&h).await,
            "Reloaded skills: 1 skill available (no changes)"
        );
        fs::remove_dir_all(root).ok();
    }

    #[tokio::test]
    async fn deleted_skill_is_removed_from_live_registry() {
        let root = tmp_root("removed");
        let cwd = root.join("repo");
        let home = root.join("home");
        let lingxi_home = home.join(".lingxi");
        let skills = cwd.join(".lingxi").join("skills");
        fs::create_dir_all(cwd.join(".git")).expect("git marker");
        fs::create_dir_all(&lingxi_home).expect("lingxi home");
        write_skill(&skills, "demo", "Demo skill");

        let registry = Arc::new(RwLock::new(CommandRegistry::new()));
        let h = ReloadSkillsHandler::with_all_roots(
            registry.clone(),
            cwd,
            lingxi_home,
            None,
            home,
            Vec::new(),
            false,
        );
        assert_eq!(
            run(&h).await,
            "Reloaded skills: 1 skill available (1 added)"
        );
        fs::remove_dir_all(skills.join("demo")).expect("remove skill");
        assert_eq!(
            run(&h).await,
            "Reloaded skills: 0 skills available (1 removed)"
        );
        assert!(registry.read().await.resolve(&"demo".into()).is_none());
        fs::remove_dir_all(root).ok();
    }

    #[tokio::test]
    async fn safe_mode_appends_suffix_end_to_end() {
        let root = tmp_root("safe");
        let cwd = root.join("repo");
        let home = root.join("home");
        let lingxi_home = home.join(".lingxi");
        fs::create_dir_all(cwd.join(".git")).expect("git marker");
        fs::create_dir_all(&lingxi_home).expect("lingxi home");
        write_skill(&cwd.join(".lingxi").join("skills"), "a", "A");
        write_skill(&cwd.join(".lingxi").join("skills"), "b", "B");

        let registry = Arc::new(RwLock::new(CommandRegistry::new()));
        let h = ReloadSkillsHandler::with_all_roots(
            registry.clone(),
            cwd,
            lingxi_home,
            None,
            home,
            Vec::new(),
            true,
        );
        assert_eq!(
            run(&h).await,
            "Reloaded skills: 0 skills available (no changes) (custom skills are disabled in safe mode)"
        );
        fs::remove_dir_all(root).ok();
    }

    #[tokio::test]
    async fn new_uses_default_roots_without_panicking() {
        // Smoke test for the zero-arg constructor's fallback roots (whatever
        // the real cwd/HOME happen to be in the test environment) — just
        // asserts it runs and returns a well-formed message shape.
        let registry = Arc::new(RwLock::new(CommandRegistry::new()));
        let h = ReloadSkillsHandler::new(registry.clone());
        let out = run(&h).await;
        assert!(out.starts_with("Reloaded skills: "));
        assert!(out.contains(" available ("));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn locked_post_reload_finalizer_blocks_readers_until_bundled_restore_finishes() {
        let root = tmp_root("atomic");
        let cwd = root.join("repo");
        let home = root.join("home");
        let lingxi_home = home.join(".lingxi");
        let commands = cwd.join(".lingxi").join("commands");
        let skills = cwd.join(".lingxi").join("skills");
        fs::create_dir_all(cwd.join(".git")).expect("git marker");
        fs::create_dir_all(&lingxi_home).expect("lingxi home");
        fs::create_dir_all(&commands).expect("commands dir");
        fs::write(
            commands.join("demo.md"),
            "---\ndescription: decoy command\n---\nDECOY\n",
        )
        .expect("write decoy command");
        write_skill(&skills, "demo", "Demo skill");

        let registry = Arc::new(RwLock::new(CommandRegistry::new()));
        let finalizer_entered = Arc::new((Mutex::new(false), Condvar::new()));
        let finalizer_release = Arc::new((Mutex::new(false), Condvar::new()));
        let reader_finished = Arc::new(AtomicBool::new(false));
        let reader_finished_flag = reader_finished.clone();
        let entered_wait = finalizer_entered.clone();
        let release_wait = finalizer_release.clone();
        let handler = ReloadSkillsHandler::with_all_roots(
            registry.clone(),
            cwd,
            lingxi_home,
            None,
            home,
            Vec::new(),
            false,
        )
        .with_locked_post_reload_finalizer(
            true,
            Arc::new(move |reg| {
                reg.register_command(bundled_cmd("demo"));
                let (entered_lock, entered_cv) = &*entered_wait;
                *entered_lock.lock().expect("entered lock") = true;
                entered_cv.notify_one();

                let (release_lock, release_cv) = &*release_wait;
                let mut released = release_lock.lock().expect("release lock");
                while !*released {
                    released = release_cv.wait(released).expect("release wait");
                }
            }),
        );

        let handler_task = tokio::spawn(async move { run(&handler).await });
        tokio::task::spawn_blocking(move || {
            let (entered_lock, entered_cv) = &*finalizer_entered;
            let entered = entered_lock.lock().expect("entered lock");
            let (_entered, timeout) = entered_cv
                .wait_timeout_while(entered, Duration::from_secs(5), |entered| !*entered)
                .expect("wait finalizer entered");
            assert!(
                !timeout.timed_out(),
                "finalizer did not enter within the timeout"
            );
        })
        .await
        .expect("wait for finalizer");

        let read_registry = registry.clone();
        let reader = tokio::spawn(async move {
            let reg = read_registry.read().await;
            reader_finished_flag.store(true, Ordering::SeqCst);
            reg.resolve(&"demo".into())
                .and_then(|cmd| cmd.loaded_from.clone())
                .expect("demo resolves")
        });
        tokio::task::yield_now().await;
        assert!(
            !reader_finished.load(Ordering::SeqCst),
            "reader must stay blocked until the locked finalizer returns"
        );

        let (release_lock, release_cv) = &*finalizer_release;
        *release_lock.lock().expect("release lock") = true;
        release_cv.notify_one();
        assert_eq!(
            handler_task.await.expect("handler task"),
            "Reloaded skills: 0 skills available (no changes)"
        );
        assert_eq!(
            reader.await.expect("reader task"),
            "bundled".to_string(),
            "reader must only observe the post-finalizer bundled winner"
        );
        fs::remove_dir_all(root).ok();
    }
}
