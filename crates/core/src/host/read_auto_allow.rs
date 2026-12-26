//! Read waivers use the policy of the session that owns the file tools and
//! the tool list of the request that produced the call. A process may have
//! multiple concurrent sessions with different policies for the same path.
use super::permission_gate::PermissionGate;
use crate::types::utf16_json::Utf16JsonProjection;
use std::path::Path;

/// Native `mh`: a session holding Edit without a reader cannot waive a read.
pub fn edits_without_a_reader<'a>(names: impl IntoIterator<Item = &'a str>) -> bool {
    let mut edit = false;
    for name in names {
        match name {
            "Edit" => edit = true,
            "Read" | "REPL" => return false,
            _ => {}
        }
    }
    edit
}

/// Re-evaluate the exact target. Neither a missing policy nor an unknown
/// tool list is evidence that this caller could have read the file.
#[must_use]
pub fn read_auto_allowed(
    gate: Option<&dyn PermissionGate>,
    names: Option<&[Utf16JsonProjection]>,
    path: &Path,
) -> bool {
    let (Some(gate), Some(names)) = (gate, names) else {
        return false;
    };
    !edits_without_a_reader(names.iter().filter_map(|name| name.string_at("")))
        && gate.allows_unprompted_read(path)
}
