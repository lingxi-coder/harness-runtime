# rquickjs 0.15.0 facade

Single AI source review by Codex. The crates.io archive SHA-256 is
7a4dcc7db1e888829a16605ecec1c3a9a77aced8f768f2edd8206aabfeeef5eb.
Both workspace lockfiles agreed. All 50 archive members were regular files
and matched the extracted registry copies byte for byte.

Reviewed the normalized manifest and the complete library target. Cargo
disables automatic targets and the build script. The only library entry
is src/lib.rs. It uses no_std outside tests, reexports core and its class
namespace, conditionally reexports procedural macros and Trace, and
imports two renamed optional crates for documentation links. It adds no
executable initializers, unsafe code, data access or other behavior.
The separate compile test target and its trybuild cases do not enter
dependent builds. The default std feature forwards to core. bindgen on
mobile forwards to core and, when present, the macro package. Neither
bindgen nor engine sources are implemented by this package.

A local offline macOS consumer using the exact default-feature dependency
created a runtime and context, evaluated 6*7 as 42, caught a thrown JS
error and then evaluated a string concatenation in the same context.
No mobile execution or sandbox guarantee is implied. This decision covers
only the facade. The underlying core, macro and sys packages including
the C engine require their own audits.
