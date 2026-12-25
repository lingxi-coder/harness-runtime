//! Forked-skill scoping sidecars — the two files that sit beside a forked
//! skill's session transcript and let a LATER resume re-establish the exact
//! permission scoping the fork ran under.
//!
//! A skill declaring `context: fork` runs as a background subagent under the
//! skill's own `allowed-tools` / `disallowed-tools` rather than the parent's.
//! That scoping is not derivable from the transcript, so resuming such an agent
//! without it would silently widen its permissions. Claude-code writes it to
//! disk at fork time and REFUSES to resume when it cannot be corroborated —
//! this module is the read/write half of that contract; the refusals live with
//! the resume path.
//!
//! Two files, both derived from the session JSONL path (claude `qon`):
//!
//! | file | claude | content |
//! |---|---|---|
//! | `<uuid>.forked-skill.json` | `scoping` | the [`ForkedSkillScoping`] record |
//! | `<uuid>.forked-skill.marker.json` | `provenanceMarker` | `{"forkedSkill":true,"skillName":…}` |
//!
//! The marker exists so a MISSING scoping record is distinguishable from a
//! never-forked agent: an agent with a marker but no scoping is
//! [`ScopingStatus::AbsentButMarked`], which the resume path refuses, while a
//! plain agent is [`ScopingStatus::Absent`], which it allows. Without the
//! marker, deleting the scoping file would downgrade a forked skill to an
//! unscoped resume — the marker turns that deletion into a hard failure.
//!
//! Both reads use `lstat` (claude `u7e.lstat`), NOT `stat`: a symlink planted
//! at either path reports `is_file() == false` and is rejected as
//! [`ScopingStatus::Malformed`] rather than followed to whatever it points at.

use std::path::{Path, PathBuf};

use lingxi_core::types::utf16_json::Utf16JsonProjection;
use serde::{Deserialize, Serialize};

/// Maximum on-disk size of either sidecar (claude `Udd = 524288`). A larger
/// file is rejected unread — the record is a few hundred bytes, so anything
/// approaching this is not a record we wrote.
pub const SIDECAR_MAX_BYTES: u64 = 524_288;

/// Maximum length of a skill name (claude `UCo`: `.min(1).max(256)`).
pub const SKILL_NAME_MAX_LEN: usize = 256;

/// Maximum length of one frozen command-deny rule (claude
/// `De.array(De.string().max(1024))`).
pub const FROZEN_DENY_MAX_LEN: usize = 1024;

/// Maximum number of frozen command-deny rules (claude `.max(1000)`).
pub const FROZEN_DENY_MAX_COUNT: usize = 1000;

/// Minimum / maximum numeric `effort` (claude
/// `De.number().int().min(1).max(1000)`).
pub const EFFORT_MIN: i64 = 1;
/// See [`EFFORT_MIN`].
pub const EFFORT_MAX: i64 = 1000;

/// The named effort levels (claude `VN_`). An `effort` is either one of these
/// or an integer in `EFFORT_MIN..=EFFORT_MAX`.
pub const EFFORT_LEVELS: [&str; 7] = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];

/// `effort` — either a named level or an integer (claude
/// `De.union([De.enum(VN_), De.number().int().min(1).max(1000)])`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Effort {
    /// One of [`EFFORT_LEVELS`].
    Level(String),
    /// An integer in `EFFORT_MIN..=EFFORT_MAX`.
    Steps(i64),
}

impl Effort {
    /// Whether this value satisfies the union's constraints.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        match self {
            Self::Level(s) => EFFORT_LEVELS.contains(&s.as_str()),
            Self::Steps(n) => (EFFORT_MIN..=EFFORT_MAX).contains(n),
        }
    }
}

/// The scoping record written beside a forked skill's transcript (claude
/// `qCo`).
///
/// Field order is the binary's object-literal order, and `serde_json`'s
/// `preserve_order` keeps it on the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForkedSkillScoping {
    /// The forked skill's name — the identity every resume check corroborates.
    #[serde(
        rename = "skillName",
        with = "lingxi_core::types::utf16_json::raw_json_serde"
    )]
    pub skill_name: Utf16JsonProjection,
    /// The display name the fork was attributed to (claude `attributionName`,
    /// sourced from the launch's `spawnedBySkill`).
    #[serde(
        rename = "attributionName",
        with = "lingxi_core::types::utf16_json::raw_json_serde"
    )]
    pub attribution_name: Utf16JsonProjection,
    /// The skill's declared effort, when it declared one. Omitted otherwise —
    /// claude spreads it conditionally (`...t.effort!==undefined && {effort}`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    /// Canonical definition used to construct the original child prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<lingxi_core::host::SlashSkillIdentity>,
    /// Command-deny rules FROZEN at fork time, replayed ahead of the live deny
    /// list on resume so a later settings edit cannot widen what the fork was
    /// allowed to run. Omitted when empty — claude's spread is gated on
    /// `f !== undefined && f.length > 0`, so an empty list writes no key.
    #[serde(
        rename = "frozenCommandDenies",
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "source_string_array_serde::serialize",
        deserialize_with = "source_string_array_serde::deserialize"
    )]
    pub frozen_command_denies: Option<Vec<Utf16JsonProjection>>,
}

impl ForkedSkillScoping {
    /// Whether this record satisfies claude's `qCo` schema — the same check the
    /// binary runs BEFORE writing (`if(!qCo().safeParse(A).success) return
    /// forked_skill_scoping_unpersistable`). A record that would not round-trip
    /// must never reach disk, because the resume path treats an unparseable
    /// record as a refusal, not as "no scoping".
    #[must_use]
    pub fn is_valid(&self) -> bool {
        if !is_valid_skill_name_source(&self.skill_name)
            || !is_valid_skill_name_source(&self.attribution_name)
        {
            return false;
        }
        if let Some(effort) = &self.effort {
            if !effort.is_valid() {
                return false;
            }
        }
        if let Some(denies) = &self.frozen_command_denies {
            if denies.len() > FROZEN_DENY_MAX_COUNT
                || denies.iter().any(|deny| {
                    deny.string_units("")
                        .is_none_or(|units| units.len() > FROZEN_DENY_MAX_LEN)
                })
            {
                return false;
            }
        }
        true
    }
}

/// Serde adapter for an optional array of source-preserving JSON strings.
/// `Utf16JsonProjection`'s derived serde shape is its internal flat arena, so
/// sidecar fields must use this adapter to retain the native `string[]` shape
/// while preserving isolated UTF-16 units such as `\ud800`.
mod source_string_array_serde {
    use lingxi_core::types::utf16_json::Utf16JsonProjection;
    use serde::{Deserializer, Serializer};

    pub fn serialize<S>(
        values: &Option<Vec<Utf16JsonProjection>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match values {
            Some(values) => {
                if values.iter().any(|value| value.string_units("").is_none()) {
                    return Err(serde::ser::Error::custom(
                        "expected frozen command deny strings",
                    ));
                }
                let array = Utf16JsonProjection::array(values.clone())
                    .map_err(serde::ser::Error::custom)?;
                lingxi_core::types::utf16_json::raw_json_serde::serialize(&array, serializer)
            }
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D>(
        deserializer: D,
    ) -> Result<Option<Vec<Utf16JsonProjection>>, D::Error>
    where
        D: Deserializer<'de>,
    {
        // Parsing the raw array through the flat projection preserves every
        // element's exact UTF-16 units. Unlike Option<Vec<_>>'s default serde
        // behavior, an explicit null is rejected: the Native field is
        // `.optional()` over an array and null is not an array.
        let array = lingxi_core::types::utf16_json::raw_json_serde::deserialize(deserializer)?;
        let Some(length) = array.at_pointer("").and_then(|root| root.array_len()) else {
            return Err(serde::de::Error::custom(
                "expected frozen command deny string array",
            ));
        };
        let mut values = Vec::with_capacity(length);
        for index in 0..length {
            let value = array
                .subprojection(&format!("/{index}"))
                .map_err(serde::de::Error::custom)?;
            if value.string_units("").is_none() {
                return Err(serde::de::Error::custom(
                    "expected frozen command deny string",
                ));
            }
            values.push(value);
        }
        Ok(Some(values))
    }
}

/// The provenance marker (claude `Odd`) — the witness that this session ran as
/// a forked skill at all.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForkedSkillMarker {
    /// Always `true`; a marker whose flag is anything else fails the schema and
    /// reads as no marker.
    #[serde(rename = "forkedSkill")]
    pub forked_skill: bool,
    /// The skill's name, when the launch knew it.
    #[serde(
        rename = "skillName",
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "lingxi_core::types::utf16_json::raw_json_serde::serialize_option",
        deserialize_with = "lingxi_core::types::utf16_json::raw_json_serde::deserialize_option"
    )]
    pub skill_name: Option<Utf16JsonProjection>,
}

/// Whether `name` satisfies claude's skill-name schema (`UCo`): 1..=256 chars,
/// containing neither `\r` nor `\n`.
///
/// The newline ban is not cosmetic: the name is interpolated into refusal
/// messages and matched against a task record, so an embedded newline could
/// forge a second line of a rendered message.
#[must_use]
pub fn is_valid_skill_name(name: &str) -> bool {
    // zod's `.min(1).max(256)` measures a JS string's `.length`, which counts
    // UTF-16 CODE UNITS — an astral character (emoji, rare CJK) counts as two.
    // `chars().count()` would count it as one and accept a name the oracle
    // rejects, letting an over-long name reach the sidecar.
    let len = name.encode_utf16().count();
    (1..=SKILL_NAME_MAX_LEN).contains(&len) && !name.contains(['\r', '\n'])
}

/// Source-preserving version of [`is_valid_skill_name`] for identities that
/// may contain unpaired JavaScript UTF-16 code units.
#[must_use]
pub fn is_valid_skill_name_source(name: &Utf16JsonProjection) -> bool {
    let Some(units) = name.string_units("") else {
        return false;
    };
    (1..=SKILL_NAME_MAX_LEN).contains(&units.len())
        && !units.contains(&u16::from(b'\r'))
        && !units.contains(&u16::from(b'\n'))
}

fn display_skill_name(name: &Utf16JsonProjection) -> String {
    name.string_units("")
        .map(|units| String::from_utf16_lossy(&units))
        .unwrap_or_default()
}

/// The two sidecar paths for a session transcript (claude `qon`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForkedSkillPaths {
    /// `<uuid>.forked-skill.json` — the scoping record.
    pub scoping: PathBuf,
    /// `<uuid>.forked-skill.marker.json` — the provenance marker.
    pub provenance_marker: PathBuf,
}

/// The transcript path a background agent's sidecars sit beside:
/// `<subagents_dir>/agent-<id>.jsonl` (claude `getAgentTranscriptPath`; the
/// port's `agent::runner` writes exactly this name).
///
/// Both the fork writer and the resume gate go through here. They used to
/// derive the path independently — agreeing with each other but matching
/// NOTHING on disk, which made the sidecars invisible to anything that keys off
/// the real transcript, and scattered them into the project session directory
/// beside main-session transcripts.
#[must_use]
pub fn agent_transcript_path(subagents_dir: &Path, agent_id: &str) -> PathBuf {
    let agent = lingxi_core::types::agent_id_in_file_name(agent_id);
    subagents_dir.join(format!("agent-{agent}.jsonl"))
}

/// Derive both sidecar paths from a session JSONL path.
///
/// Claude replaces a TRAILING `.jsonl` (`e.replace(/\.jsonl$/, …)`); a path
/// that does not end in `.jsonl` is left intact and simply gains the suffix, so
/// the two sidecars stay siblings of whatever file was named.
#[must_use]
pub fn forked_skill_paths(session_jsonl: &Path) -> ForkedSkillPaths {
    let raw = session_jsonl.to_string_lossy();
    let stem = raw.strip_suffix(".jsonl").unwrap_or(&raw);
    ForkedSkillPaths {
        scoping: PathBuf::from(format!("{stem}.forked-skill.json")),
        provenance_marker: PathBuf::from(format!("{stem}.forked-skill.marker.json")),
    }
}

/// What a read of the scoping sidecar found (claude's `{status: …}` union).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopingStatus {
    /// A well-formed record. The resume path may proceed once the identity
    /// corroborates.
    Valid(Box<ForkedSkillScoping>),
    /// The file exists but is not a usable record — not a regular file (e.g. a
    /// symlink or directory), over [`SIDECAR_MAX_BYTES`], not JSON, or failing
    /// the schema. ALWAYS a refusal: an unreadable scoping record is not the
    /// same as no scoping.
    Malformed,
    /// Neither file exists — an ordinary, never-forked session.
    Absent,
    /// The scoping record is gone but the provenance marker remains, i.e. this
    /// session DID run as a forked skill and its scoping has been removed.
    /// A refusal. Also the fallback for a marker `lstat` that fails for any
    /// reason other than "not found": an unreadable marker must not be read as
    /// an absent one.
    AbsentButMarked,
}

/// Write both sidecars for a fork about to launch (claude `qdd`).
///
/// Order matters and is the binary's: create the parent directory, write the
/// MARKER first, then the scoping record. A crash between the two leaves
/// [`ScopingStatus::AbsentButMarked`] — a refusal — whereas the reverse order
/// would leave a scoping record with no witness, which the cold-resume path
/// also refuses but which reads as a corrupted state rather than an
/// interrupted one.
///
/// # Errors
/// Any filesystem error from the directory create or either write.
pub async fn write_fork_records(
    session_jsonl: &Path,
    scoping: &ForkedSkillScoping,
) -> std::io::Result<()> {
    let paths = forked_skill_paths(session_jsonl);
    if let Some(parent) = paths.scoping.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let marker = ForkedSkillMarker {
        forked_skill: true,
        skill_name: Some(scoping.skill_name.clone()),
    };
    let marker_json =
        serde_json::to_string(&marker).map_err(|e| std::io::Error::other(e.to_string()))?;
    tokio::fs::write(&paths.provenance_marker, marker_json).await?;
    let scoping_json =
        serde_json::to_string(scoping).map_err(|e| std::io::Error::other(e.to_string()))?;
    tokio::fs::write(&paths.scoping, scoping_json).await?;
    Ok(())
}

/// Read the scoping sidecar for a session (claude `jdd` → `VCo`).
pub async fn read_scoping(session_jsonl: &Path) -> ScopingStatus {
    read_scoping_at(&forked_skill_paths(session_jsonl)).await
}

/// [`read_scoping`] against already-derived paths.
pub async fn read_scoping_at(paths: &ForkedSkillPaths) -> ScopingStatus {
    // `symlink_metadata` is `lstat`: a symlink planted here reports
    // `is_file() == false` and is rejected rather than followed.
    let meta = match tokio::fs::symlink_metadata(&paths.scoping).await {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return read_marker_presence(&paths.provenance_marker).await;
        }
        // A non-ENOENT stat error (permissions, I/O) is NOT "absent" — claude
        // only takes the marker branch on `Gt(o)` (its ENOENT predicate) and
        // falls through to `malformed` otherwise.
        Err(_) => return ScopingStatus::Malformed,
    };
    if !meta.is_file() || meta.len() > SIDECAR_MAX_BYTES {
        return ScopingStatus::Malformed;
    }
    let Ok(text) = tokio::fs::read_to_string(&paths.scoping).await else {
        return ScopingStatus::Malformed;
    };
    let Ok(scoping) = serde_json::from_str::<ForkedSkillScoping>(&text) else {
        return ScopingStatus::Malformed;
    };
    if !scoping.is_valid() {
        return ScopingStatus::Malformed;
    }
    ScopingStatus::Valid(Box::new(scoping))
}

/// The marker-only branch (claude `ZN_`): the scoping record is gone, so the
/// question is only whether this session was EVER a forked skill.
async fn read_marker_presence(marker: &Path) -> ScopingStatus {
    match tokio::fs::symlink_metadata(marker).await {
        Ok(_) => ScopingStatus::AbsentButMarked,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => ScopingStatus::Absent,
        // Fail CLOSED: a marker we cannot stat might exist, and treating it as
        // absent would silently downgrade a forked skill to an unscoped resume.
        Err(_) => ScopingStatus::AbsentButMarked,
    }
}

/// Read the skill name witnessed by the provenance marker (claude `Wdd`).
///
/// `None` for every failure mode — missing, not a regular file, oversized,
/// unparseable, or failing the schema. The cold-resume check compares this
/// against the scoping record's `skillName`, and a `None` never matches a valid
/// name, so every failure is a refusal there.
pub async fn read_marker_skill_name(session_jsonl: &Path) -> Option<Utf16JsonProjection> {
    let paths = forked_skill_paths(session_jsonl);
    let meta = tokio::fs::symlink_metadata(&paths.provenance_marker)
        .await
        .ok()?;
    if !meta.is_file() || meta.len() > SIDECAR_MAX_BYTES {
        return None;
    }
    let text = tokio::fs::read_to_string(&paths.provenance_marker)
        .await
        .ok()?;
    let marker = serde_json::from_str::<ForkedSkillMarker>(&text).ok()?;
    // `De.literal(!0)` — a marker whose flag is not exactly `true` fails the
    // schema, and a failed parse yields `undefined`.
    if !marker.forked_skill {
        return None;
    }
    match marker.skill_name {
        Some(name) if is_valid_skill_name_source(&name) => Some(name),
        _ => None,
    }
}

/// A refusal to resume a forked-skill agent: the telemetry reason and the
/// model-facing message, both byte-exact with claude-code.
///
/// Every one of these is a REFUSAL, not a warning. Resuming a forked skill
/// without re-establishing its scoping would run it under the parent's
/// permissions, which is strictly wider than what the fork was granted — so
/// every ambiguous state fails closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeRefusal {
    /// The `pe("subagent_launch", …)` reason string.
    pub reason: &'static str,
    /// The thrown message, with the agent label interpolated.
    pub message: String,
}

/// Checks 1–5 of the resume gate: is there a scoping record, and does its
/// identity corroborate?
///
/// The order is the binary's and it is behavioural — `Malformed` is checked
/// before absence so an unreadable record can never be mistaken for "this
/// agent never forked", and the task-record branch is checked before the
/// cold branch so a hot resume reports the specific `_missing` reason rather
/// than the colder `_missing_cold` one.
///
/// - `agent_label` is interpolated into the message (claude interpolates the
///   agent id).
/// - `task_forked_skill_name` is `Some` when a LIVE task record says this agent
///   ran as that forked skill — the "hot" path. `None` covers both "no task
///   record" (a cold resume from disk) and "a record that names no skill".
/// - `marker_witness` is [`read_marker_skill_name`]'s answer, consulted only on
///   the cold path.
///
/// `Ok(None)` means this is not a forked-skill agent at all and the resume may
/// proceed unscoped. `Ok(Some(scoping))` means it is, and this is the scoping
/// to re-establish — the caller must still run [`check_fork_capable`].
pub fn check_scoping_provenance(
    agent_label: &str,
    status: &ScopingStatus,
    task_forked_skill_name: Option<&Utf16JsonProjection>,
    marker_witness: Option<&Utf16JsonProjection>,
) -> Result<Option<ForkedSkillScoping>, ResumeRefusal> {
    match status {
        ScopingStatus::Malformed => Err(ResumeRefusal {
            reason: "forked_skill_resume_scoping_invalid",
            message: format!(
                "Agent {agent_label} has a malformed forked-skill scoping record; refusing to resume it without the skill's permission scoping."
            ),
        }),
        ScopingStatus::Absent | ScopingStatus::AbsentButMarked
            if task_forked_skill_name.is_some() =>
        {
            // The task record says this agent IS a forked skill, and the record
            // that says what it was scoped to is gone.
            Err(ResumeRefusal {
                reason: "forked_skill_resume_scoping_missing",
                message: format!(
                    "Agent {agent_label} ran as a forked skill but its scoping record is missing; refusing to resume it without the skill's permission scoping."
                ),
            })
        }
        ScopingStatus::AbsentButMarked => Err(ResumeRefusal {
            reason: "forked_skill_resume_scoping_missing_cold",
            message: format!(
                "Agent {agent_label} carries a forked-skill provenance marker but its scoping record is missing; refusing to resume it without the skill's permission scoping."
            ),
        }),
        // No record, no marker, no task claim — an ordinary agent.
        ScopingStatus::Absent => Ok(None),
        ScopingStatus::Valid(scoping) => {
            match task_forked_skill_name {
                // HOT: a live task record must name the SAME skill. A mismatch
                // means the record on disk belongs to a different fork.
                Some(name) => {
                    if name != &scoping.skill_name {
                        return Err(ResumeRefusal {
                            reason: "forked_skill_resume_scoping_mismatch",
                            message: format!(
                                "Agent {agent_label} has a forked-skill scoping record that does not match its task record; refusing to resume it."
                            ),
                        });
                    }
                }
                // COLD: no live record to corroborate against, so the
                // provenance marker is the only witness. A scoping record
                // without a matching witness could have been planted.
                None => {
                    if marker_witness != Some(&scoping.skill_name) {
                        return Err(ResumeRefusal {
                            reason: "forked_skill_resume_cold_witness_mismatch",
                            message: format!(
                                "Agent {agent_label} has a forked-skill scoping record with no matching provenance-marker witness; refusing to resume it on a cold path without a corroborated fork identity."
                            ),
                        });
                    }
                }
            }
            Ok(Some((**scoping).clone()))
        }
    }
}

/// Check 6: the named skill must still resolve to a FORK-CAPABLE skill.
///
/// A skill that has been deleted, or edited to drop `context: fork`, no longer
/// supplies the allow/deny lists the fork ran under — so there is nothing to
/// re-establish and the resume refuses rather than falling back to the
/// parent's permissions.
///
/// # Errors
/// Returns the refusal when `fork_capable` is false.
pub fn check_fork_capable(
    agent_label: &str,
    skill_name: &Utf16JsonProjection,
    fork_capable: bool,
) -> Result<(), ResumeRefusal> {
    if fork_capable {
        return Ok(());
    }
    Err(ResumeRefusal {
        reason: "forked_skill_resume_skill_unresolved",
        message: format!(
            "Agent {agent_label} ran as forked skill {}, which no longer resolves to a fork-capable skill; refusing to resume it without its permission scoping.",
            display_skill_name(skill_name)
        ),
    })
}

/// Build the command deny list a resumed fork runs under (claude `Ofo`'s
/// `frozenCommandDenies !== undefined` branch).
///
/// This standalone utility expresses the Native first-seen union. Production
/// replay passes frozen rules as a distinct permission-check context field;
/// `PolicyPermissionGate` combines that prefix with the live Command source,
/// the current input's command rules, and per-call additions before parsing.
/// The gate reads live rules, so a parked fork retains its frozen snapshot
/// even when settings change before it resumes.
///
/// Order is `frozen`, then `live`, then the skill's own `disallowed` —
/// deduplicated, first occurrence winning. Putting the FROZEN rules first is
/// the point: they were snapshotted when the fork launched, so a settings edit
/// made while the fork was parked cannot remove a rule that was in force when
/// it started. The live rules are unioned in rather than replaced, so denies
/// added since the fork launched still apply — the set only ever grows.
#[must_use]
pub fn union_frozen_command_denies(
    frozen: &[Utf16JsonProjection],
    live: &[Utf16JsonProjection],
    disallowed: &[Utf16JsonProjection],
) -> Vec<Utf16JsonProjection> {
    let mut out = Vec::with_capacity(frozen.len() + live.len() + disallowed.len());
    for rule in frozen.iter().chain(live).chain(disallowed) {
        if !out.iter().any(|seen| seen == rule) {
            out.push(rule.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn source_name(name: &str) -> Utf16JsonProjection {
        name.into()
    }

    fn unpaired_skill_name() -> Utf16JsonProjection {
        let mut units = "skill-".encode_utf16().collect::<Vec<_>>();
        units.push(0xd800);
        units.extend("-probe".encode_utf16());
        Utf16JsonProjection::root_string("skill-�-probe".into(), units).unwrap()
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

    /// The sidecars must sit beside the agent's REAL transcript — the same
    /// `agent-<id>.jsonl` the runner writes — not beside a path only this
    /// module believes in.
    #[test]
    fn sidecars_sit_beside_the_agents_real_transcript() {
        let t = agent_transcript_path(Path::new("/h/projects/p/sess/subagents"), "abc");
        assert_eq!(
            t,
            PathBuf::from("/h/projects/p/sess/subagents/agent-abc.jsonl")
        );
        assert_eq!(
            forked_skill_paths(&t).scoping,
            PathBuf::from("/h/projects/p/sess/subagents/agent-abc.forked-skill.json")
        );
    }

    #[test]
    fn paths_replace_a_trailing_jsonl_suffix() {
        let p = forked_skill_paths(Path::new("/p/projects/x/abc-123.jsonl"));
        assert_eq!(
            p.scoping,
            PathBuf::from("/p/projects/x/abc-123.forked-skill.json")
        );
        assert_eq!(
            p.provenance_marker,
            PathBuf::from("/p/projects/x/abc-123.forked-skill.marker.json")
        );
    }

    /// Claude anchors the replace (`/\.jsonl$/`), so an INNER `.jsonl` is not
    /// touched — the sidecars stay siblings of the file that was named.
    #[test]
    fn only_a_trailing_jsonl_is_replaced() {
        let p = forked_skill_paths(Path::new("/p/a.jsonl.bak"));
        assert_eq!(p.scoping, PathBuf::from("/p/a.jsonl.bak.forked-skill.json"));
    }

    #[tokio::test]
    async fn round_trips_a_written_record() {
        let dir = tempdir().unwrap();
        let jsonl = dir.path().join("s.jsonl");
        let mut rec = scoping("code-review");
        rec.attribution_name = "reviewer".into();
        rec.effort = Some(Effort::Level("high".into()));
        rec.frozen_command_denies = Some(vec!["Bash(rm:*)".into()]);
        write_fork_records(&jsonl, &rec).await.unwrap();

        match read_scoping(&jsonl).await {
            ScopingStatus::Valid(got) => assert_eq!(*got, rec),
            other => panic!("expected Valid, got {other:?}"),
        }
        assert_eq!(
            read_marker_skill_name(&jsonl).await,
            Some(source_name("code-review"))
        );
    }

    #[tokio::test]
    async fn unpaired_skill_identity_survives_sidecar_cold_recovery() {
        let dir = tempdir().unwrap();
        let jsonl = dir.path().join("surrogate.jsonl");
        let exact_name = unpaired_skill_name();
        let mut record = scoping("placeholder");
        record.skill_name = exact_name.clone();
        record.attribution_name = exact_name.clone();

        write_fork_records(&jsonl, &record).await.unwrap();
        let paths = forked_skill_paths(&jsonl);
        let scoping_json = tokio::fs::read_to_string(&paths.scoping).await.unwrap();
        let marker_json = tokio::fs::read_to_string(&paths.provenance_marker)
            .await
            .unwrap();
        assert!(scoping_json.contains(r#"\ud800"#), "{scoping_json}");
        assert!(marker_json.contains(r#"\ud800"#), "{marker_json}");

        let status = read_scoping(&jsonl).await;
        let ScopingStatus::Valid(read_back) = &status else {
            panic!("cold sidecar read should recover the fork record: {status:?}");
        };
        assert_eq!(read_back.skill_name, exact_name);
        assert_eq!(read_back.attribution_name, exact_name);
        let witness = read_marker_skill_name(&jsonl).await;
        assert_eq!(witness.as_ref(), Some(&exact_name));
        let recovered = check_scoping_provenance("agent-1", &status, None, witness.as_ref())
            .expect("matching source-preserving marker corroborates cold resume")
            .expect("fork scoping is restored");
        assert_eq!(recovered.skill_name, exact_name);
    }

    /// The wire shape is claude's: camelCase keys, and the two optional keys
    /// ABSENT rather than `null` when unset (claude spreads them conditionally).
    #[tokio::test]
    async fn omits_unset_optional_keys_on_the_wire() {
        let dir = tempdir().unwrap();
        let jsonl = dir.path().join("s.jsonl");
        write_fork_records(&jsonl, &scoping("s")).await.unwrap();
        let text = tokio::fs::read_to_string(forked_skill_paths(&jsonl).scoping)
            .await
            .unwrap();
        assert_eq!(text, r#"{"skillName":"s","attributionName":"s"}"#);
        let marker = tokio::fs::read_to_string(forked_skill_paths(&jsonl).provenance_marker)
            .await
            .unwrap();
        assert_eq!(marker, r#"{"forkedSkill":true,"skillName":"s"}"#);
    }

    #[tokio::test]
    async fn no_sidecars_is_absent() {
        let dir = tempdir().unwrap();
        assert_eq!(
            read_scoping(&dir.path().join("s.jsonl")).await,
            ScopingStatus::Absent
        );
    }

    /// The whole point of the marker: a DELETED scoping record on a session
    /// that did fork is a refusal, not a plain unscoped resume.
    #[tokio::test]
    async fn marker_without_scoping_is_absent_but_marked() {
        let dir = tempdir().unwrap();
        let jsonl = dir.path().join("s.jsonl");
        write_fork_records(&jsonl, &scoping("s")).await.unwrap();
        tokio::fs::remove_file(forked_skill_paths(&jsonl).scoping)
            .await
            .unwrap();
        assert_eq!(read_scoping(&jsonl).await, ScopingStatus::AbsentButMarked);
    }

    #[tokio::test]
    async fn unparseable_or_schema_failing_records_are_malformed() {
        let dir = tempdir().unwrap();
        for (name, body) in [
            ("a", "not json"),
            ("b", r#"{"skillName":"s"}"#), // missing attributionName
            ("c", r#"{"skillName":"","attributionName":"s"}"#), // empty name
            (
                "d",
                r#"{"skillName":"s","attributionName":"s","effort":"turbo"}"#,
            ), // effort not in the union
            ("e", r#"{"skillName":"s","attributionName":"s","effort":0}"#), // effort below the min
        ] {
            let jsonl = dir.path().join(format!("{name}.jsonl"));
            tokio::fs::write(forked_skill_paths(&jsonl).scoping, body)
                .await
                .unwrap();
            assert_eq!(
                read_scoping(&jsonl).await,
                ScopingStatus::Malformed,
                "{name}: {body}"
            );
        }
    }

    /// `lstat`, not `stat`: a symlink at the scoping path is rejected outright
    /// rather than followed. Otherwise a planted link could point the resume
    /// path at an attacker-chosen scoping record.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_symlinked_scoping_record_is_malformed_not_followed() {
        let dir = tempdir().unwrap();
        let jsonl = dir.path().join("s.jsonl");
        let real = dir.path().join("real.json");
        tokio::fs::write(&real, serde_json::to_string(&scoping("evil")).unwrap())
            .await
            .unwrap();
        std::os::unix::fs::symlink(&real, forked_skill_paths(&jsonl).scoping).unwrap();

        assert_eq!(read_scoping(&jsonl).await, ScopingStatus::Malformed);
    }

    #[tokio::test]
    async fn an_oversized_record_is_rejected_unread() {
        let dir = tempdir().unwrap();
        let jsonl = dir.path().join("s.jsonl");
        let padded = format!(
            r#"{{"skillName":"s","attributionName":"s","_pad":"{}"}}"#,
            "x".repeat(SIDECAR_MAX_BYTES as usize)
        );
        tokio::fs::write(forked_skill_paths(&jsonl).scoping, padded)
            .await
            .unwrap();
        assert_eq!(read_scoping(&jsonl).await, ScopingStatus::Malformed);
    }

    #[tokio::test]
    async fn marker_witness_is_none_for_every_failure_mode() {
        let dir = tempdir().unwrap();
        for (name, body) in [
            ("a", "not json"),
            ("b", r#"{"forkedSkill":false,"skillName":"s"}"#),
            ("c", r#"{"forkedSkill":true}"#),
            ("d", "{\"forkedSkill\":true,\"skillName\":\"a\\nb\"}"),
        ] {
            let jsonl = dir.path().join(format!("{name}.jsonl"));
            tokio::fs::write(forked_skill_paths(&jsonl).provenance_marker, body)
                .await
                .unwrap();
            assert_eq!(read_marker_skill_name(&jsonl).await, None, "{name}: {body}");
        }
    }

    #[test]
    fn skill_names_reject_newlines_and_length_extremes() {
        assert!(is_valid_skill_name("ok"));
        assert!(is_valid_skill_name(&"x".repeat(SKILL_NAME_MAX_LEN)));
        assert!(!is_valid_skill_name(&"x".repeat(SKILL_NAME_MAX_LEN + 1)));
        // The bound is UTF-16 code units (zod measures a JS string's
        // `.length`), so an astral character counts as TWO. Counting chars
        // would accept a name the oracle rejects.
        assert!(is_valid_skill_name(
            &"\u{1F600}".repeat(SKILL_NAME_MAX_LEN / 2)
        ));
        assert!(!is_valid_skill_name(
            &"\u{1F600}".repeat(SKILL_NAME_MAX_LEN / 2 + 1)
        ));
        assert!(!is_valid_skill_name(""));
        // A newline in the name could forge a line of a rendered refusal.
        assert!(!is_valid_skill_name("a\nb"));
        assert!(!is_valid_skill_name("a\rb"));
    }

    #[test]
    fn scoping_validation_matches_the_schema_bounds() {
        let mut rec = scoping("s");
        assert!(rec.is_valid());
        rec.frozen_command_denies = Some(vec!["x".repeat(FROZEN_DENY_MAX_LEN).into()]);
        assert!(rec.is_valid());
        rec.frozen_command_denies = Some(vec!["x".repeat(FROZEN_DENY_MAX_LEN + 1).into()]);
        assert!(!rec.is_valid(), "a rule over 1024 chars is unpersistable");
        rec.frozen_command_denies = Some(vec![
            Utf16JsonProjection::from("d");
            FROZEN_DENY_MAX_COUNT + 1
        ]);
        assert!(!rec.is_valid(), "over 1000 rules is unpersistable");
        rec.frozen_command_denies = None;
        rec.effort = Some(Effort::Steps(EFFORT_MAX));
        assert!(rec.is_valid());
        rec.effort = Some(Effort::Steps(EFFORT_MAX + 1));
        assert!(!rec.is_valid());
    }

    #[test]
    fn frozen_deny_length_uses_utf16_units_and_accepts_exact_1024_boundary() {
        let mut units = "😀".repeat(511).encode_utf16().collect::<Vec<_>>(); // 1022 UTF-16 units
        units.extend(['a' as u16, 'b' as u16]);
        let at_limit =
            Utf16JsonProjection::root_string(String::from_utf16_lossy(&units), units.clone())
                .unwrap();
        let mut rec = scoping("s");
        rec.frozen_command_denies = Some(vec![at_limit]);
        assert!(rec.is_valid(), "1024 UTF-16 units satisfy Native's max");

        units.push('c' as u16);
        rec.frozen_command_denies = Some(vec![Utf16JsonProjection::root_string(
            String::from_utf16_lossy(&units),
            units,
        )
        .unwrap()]);
        assert!(
            !rec.is_valid(),
            "1025 UTF-16 units exceed Native's max even when most are emoji"
        );
    }

    // ── resume gate ─────────────────────────────────────────────────────────

    fn valid(skill: &str) -> ScopingStatus {
        ScopingStatus::Valid(Box::new(scoping(skill)))
    }

    /// An UNREADABLE scoping record is never mistaken for "this agent never
    /// forked" — it is checked before absence, and it refuses.
    #[test]
    fn a_malformed_record_refuses_before_any_absence_check() {
        let err = check_scoping_provenance("a1", &ScopingStatus::Malformed, None, None)
            .expect_err("malformed refuses");
        assert_eq!(err.reason, "forked_skill_resume_scoping_invalid");
        assert_eq!(
            err.message,
            "Agent a1 has a malformed forked-skill scoping record; refusing to resume it without the skill's permission scoping."
        );
        // Even with a task record naming a skill, `Malformed` wins.
        assert_eq!(
            check_scoping_provenance(
                "a1",
                &ScopingStatus::Malformed,
                Some(&source_name("s")),
                None
            )
            .unwrap_err()
            .reason,
            "forked_skill_resume_scoping_invalid"
        );
    }

    /// A live task record says this agent IS a forked skill, and the scoping is
    /// gone — the hot-path refusal, reported ahead of the colder one.
    #[test]
    fn a_task_record_naming_a_skill_with_no_scoping_refuses_as_missing() {
        for status in [ScopingStatus::Absent, ScopingStatus::AbsentButMarked] {
            let err = check_scoping_provenance("a1", &status, Some(&source_name("review")), None)
                .unwrap_err();
            assert_eq!(
                err.reason, "forked_skill_resume_scoping_missing",
                "{status:?}"
            );
            assert_eq!(
                err.message,
                "Agent a1 ran as a forked skill but its scoping record is missing; refusing to resume it without the skill's permission scoping."
            );
        }
    }

    /// The marker outlives the scoping record precisely so that DELETING the
    /// scoping is a refusal instead of an unscoped resume.
    #[test]
    fn a_marker_without_scoping_refuses_on_the_cold_path() {
        let err = check_scoping_provenance("a1", &ScopingStatus::AbsentButMarked, None, None)
            .unwrap_err();
        assert_eq!(err.reason, "forked_skill_resume_scoping_missing_cold");
        assert_eq!(
            err.message,
            "Agent a1 carries a forked-skill provenance marker but its scoping record is missing; refusing to resume it without the skill's permission scoping."
        );
    }

    /// An ordinary agent — no record, no marker, no task claim — resumes
    /// normally. The gate must not become a tax on every resume.
    #[test]
    fn an_ordinary_agent_passes_the_gate() {
        assert_eq!(
            check_scoping_provenance("a1", &ScopingStatus::Absent, None, None).unwrap(),
            None
        );
    }

    /// HOT path: the task record and the scoping record must name the SAME
    /// skill, or the record on disk belongs to a different fork.
    #[test]
    fn a_task_record_naming_a_different_skill_refuses_as_mismatch() {
        let err =
            check_scoping_provenance("a1", &valid("review"), Some(&source_name("deploy")), None)
                .unwrap_err();
        assert_eq!(err.reason, "forked_skill_resume_scoping_mismatch");
        assert_eq!(
            err.message,
            "Agent a1 has a forked-skill scoping record that does not match its task record; refusing to resume it."
        );
    }

    #[test]
    fn a_matching_task_record_yields_the_scoping() {
        let got =
            check_scoping_provenance("a1", &valid("review"), Some(&source_name("review")), None)
                .unwrap();
        assert_eq!(got.map(|s| s.skill_name), Some(source_name("review")));
    }

    /// COLD path: with no live task record, the provenance marker is the only
    /// witness. A scoping record whose witness disagrees — or is missing —
    /// could have been planted, so it refuses.
    #[test]
    fn a_cold_resume_requires_a_matching_marker_witness() {
        for witness in [None, Some(source_name("deploy"))] {
            let err = check_scoping_provenance("a1", &valid("review"), None, witness.as_ref())
                .unwrap_err();
            assert_eq!(
                err.reason, "forked_skill_resume_cold_witness_mismatch",
                "{witness:?}"
            );
            assert_eq!(
                err.message,
                "Agent a1 has a forked-skill scoping record with no matching provenance-marker witness; refusing to resume it on a cold path without a corroborated fork identity."
            );
        }
        // A witness that agrees corroborates the identity.
        let witness = source_name("review");
        let got = check_scoping_provenance("a1", &valid("review"), None, Some(&witness)).unwrap();
        assert_eq!(got.map(|s| s.skill_name), Some(source_name("review")));
    }

    /// A skill deleted, or edited to drop `context: fork`, no longer supplies
    /// the lists the fork ran under, so there is nothing to re-establish.
    #[test]
    fn a_skill_that_is_no_longer_fork_capable_refuses() {
        assert!(check_fork_capable("a1", &source_name("review"), true).is_ok());
        let err = check_fork_capable("a1", &source_name("review"), false).unwrap_err();
        assert_eq!(err.reason, "forked_skill_resume_skill_unresolved");
        assert_eq!(
            err.message,
            "Agent a1 ran as forked skill review, which no longer resolves to a fork-capable skill; refusing to resume it without its permission scoping."
        );
    }

    /// Frozen denies come FIRST and the live list is unioned in, not replaced:
    /// a settings edit made while the fork was parked can ADD a deny but never
    /// remove one that was in force at launch.
    #[test]
    fn the_deny_union_keeps_frozen_rules_and_only_grows() {
        let frozen = vec!["Bash(rm:*)".into(), "Bash(curl:*)".into()];
        let live = vec!["Bash(curl:*)".into(), "Bash(dd:*)".into()];
        let disallowed = vec!["Write".into()];
        assert_eq!(
            union_frozen_command_denies(&frozen, &live, &disallowed),
            vec![
                "Bash(rm:*)".into(),
                "Bash(curl:*)".into(),
                "Bash(dd:*)".into(),
                "Write".into()
            ]
        );
        // The rule the live settings dropped is still enforced.
        assert!(union_frozen_command_denies(&frozen, &[], &[]).contains(&"Bash(rm:*)".into()));
    }

    #[test]
    fn the_deny_union_dedupes_keeping_the_first_occurrence() {
        let dup = vec!["A".into(), "A".into()];
        assert_eq!(
            union_frozen_command_denies(&dup, &dup, &dup),
            vec!["A".into()]
        );

        let mut units = "Bash(echo ".encode_utf16().collect::<Vec<_>>();
        units.push(0xd800);
        units.extend(")".encode_utf16());
        let exact =
            Utf16JsonProjection::root_string(String::from_utf16_lossy(&units), units).unwrap();
        let replacement = Utf16JsonProjection::from("Bash(echo �)");
        assert_eq!(
            union_frozen_command_denies(
                &[exact.clone(), exact.clone()],
                std::slice::from_ref(&replacement),
                std::slice::from_ref(&replacement),
            ),
            vec![exact, replacement],
            "dedup collapses exact UTF-16 duplicates but keeps D800 distinct from U+FFFD"
        );
    }

    #[tokio::test]
    async fn frozen_deny_sidecar_round_trip_keeps_lone_surrogate_and_exact_identity() {
        let dir = tempdir().unwrap();
        let jsonl = dir.path().join("surrogate-deny.jsonl");
        let mut deny_units = "Bash(echo ".encode_utf16().collect::<Vec<_>>();
        deny_units.push(0xd800);
        deny_units.extend(")".encode_utf16());
        let exact = Utf16JsonProjection::root_string(
            String::from_utf16_lossy(&deny_units),
            deny_units.clone(),
        )
        .unwrap();
        let replacement = Utf16JsonProjection::from("Bash(echo �)");
        let mut record = scoping("skill");
        record.frozen_command_denies =
            Some(vec![exact.clone(), replacement.clone(), exact.clone()]);

        write_fork_records(&jsonl, &record).await.unwrap();
        let paths = forked_skill_paths(&jsonl);
        let wire = tokio::fs::read_to_string(paths.scoping).await.unwrap();
        assert!(
            wire.contains(
                r#""frozenCommandDenies":["Bash(echo \ud800)","Bash(echo �)","Bash(echo \ud800)"]"#
            ),
            "{wire}"
        );
        let ScopingStatus::Valid(read_back) = read_scoping(&jsonl).await else {
            panic!("source string-array record should cold-read");
        };
        let denies = read_back.frozen_command_denies.unwrap();
        assert_eq!(denies, vec![exact.clone(), replacement, exact]);
        assert_ne!(
            denies[0], denies[1],
            "D800 and U+FFFD are distinct identities"
        );
    }

    #[test]
    fn frozen_deny_sidecar_rejects_non_string_array_values() {
        for source in [
            r#"{"skillName":"s","attributionName":"s","frozenCommandDenies":null}"#,
            r#"{"skillName":"s","attributionName":"s","frozenCommandDenies":[1]}"#,
            r#"{"skillName":"s","attributionName":"s","frozenCommandDenies":[{}]}"#,
        ] {
            assert!(
                serde_json::from_str::<ForkedSkillScoping>(source).is_err(),
                "sidecar accepts only an omitted field or an array of strings: {source}"
            );
        }
    }
}
