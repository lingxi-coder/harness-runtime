# URL parser and slab storage changes

Codex (AI), single delta reviews using existing imported baselines.
Both sides of each comparison matched the local crates.io index and the
targets matched both workspace locks. I compared packaged trees including
the library and manifest changes. Development locks and upstream tests are
outside consuming builds. Tests below ran on macOS.

## url 2.5.7 to 2.5.9

Base 08bc136a29a3d1758e07a9cca267be308aeebf5cfd5a10f3f67ab2097683ef5b
and target f00cd2407bb42c0ef17be88d4cf020f5cceffd121665bac9b8b9493a369b3b1a.

Opaque host parsing now owns a changed borrowed encoding result and reuses
input only for equal contents. Blob origin delegation is limited to HTTP,
HTTPS and file schemes, terminating nested blob recursion. The new path
escape set includes caret. Port parsing no longer treats a backslash as a
delimiter for schemes without a default port. File parsing retains a host
when a drive letter follows, so callers must not assume file URLs identify
local paths. The slash search is relative to the path, guarded by an
existing trailing slash and a start boundary check. Its offsets come from
ASCII separators. No new unsafe operation, network access or build hook.
The serde derive feature is separate and form_urlencoded minimum changes.
The default plus serde suite passed 72 unit and integration cases, WPT and
67 doc tests. The optional debugger_visualizer still references an absent
natvis file in this published archive, preventing the all-features build.
That feature is outside the deployed configuration. This review does not
establish an application origin policy.

## slab 0.4.8 to 0.4.12

Base 6528351c9bc8ab22353f9d776db39a20288e8d6c37ef8cfe3317cf875eecfc2d
and target 0c790de23124f9ab44544d7ac05d60440adc586479ce501c1d6d7da3cd8c9cf5.

The update removes the autocfg build script, raises the Rust minimum,
makes new const unconditionally, and checks occupancy before replacing a
removed entry. The new disjoint borrow API rejects duplicates before
forming references. Keys are bounded against the underlying vector length,
the exclusive slab borrow prevents reallocation, and pointer offsets select
distinct initialized entries. Vacant or invalid keys return early with only
references in the partially initialized array, requiring no drop. Each slot
is written once before assume_init, including the vacuous zero-length case.
The new clone_from copies entry storage before updating length and free-list
metadata. A panic from element cloning may leave inconsistent logical state.
Discard that destination after unwinding. The new unsafe path checks actual
storage rather than relying on this metadata. All-features tests passed
49 integration cases and 38 doc tests. No Miri or cross-target run.
