# Vendored macOS-only enigo

This directory is a macOS-only source copy of the published
[enigo 0.3.0 crate](https://crates.io/crates/enigo/0.3.0). Its upstream Git
revision is `7b2387f88fdb35f40e71099c1a6929af67ff8dc2`, as recorded in the
archive's `.cargo_vcs_info.json`. The published `enigo-0.3.0.crate` archive
has SHA-256
`0cf6f550bbbdd5fe66f39d429cb2604bcdacbf00dca0f5bbe2e9306a0009b7c6`.
The included MIT license, original manifest and upstream README come from that
archive.

`src/agent.rs` and `src/macos/mod.rs` are unchanged from the archive. The local
modifications are limited to:

- Removing the Windows and Linux modules, their dependencies and features, and
  the tests, which move the real mouse and press real keys.
- Declaring this package macOS-only in `src/lib.rs`.
- Using objc2 0.6 and objc2-app-kit 0.3, which the workspace already needs, in
  `src/macos/macos_impl.rs` instead of a second set of the older bindings. The
  `NSEvent` methods used here are safe functions there, and the typed
  `NSEvent::CGEvent` replaces a message sent by name.
- Reducing `Cargo.toml` to the common and macOS dependencies. The full original
  is preserved as `Cargo.toml.orig`.
- The version suffix `-harness.1`. It keeps the `cargo vet` record of this copy,
  which covers macOS only, apart from records of the published crate.

Harness uses enigo only from its macOS computer-control dependency. The
published crate also brings the `windows` bindings, xkbcommon and the objc2 0.5
crates into the lock file, which no build of Harness uses.

## Source review

The macOS sources were read in full on 2026-12-24 by Claude (AI). The review
carries no human sign-off. No memory-safety problem was found in the Carbon,
CoreGraphics and Accessibility calls. Three upstream properties are kept:

- `keycode_to_string` never releases the input source it copies, so looking up
  a character leaks a few small objects.
- `fast_text` writes the text to the debug log.
- The keyboard layout functions of the system are not thread safe, and Apple
  requires the main thread for them in applications with a user interface.
  Harness keeps every enigo call on one dedicated input thread, which meets
  the rule for its processes without a user interface.

Future upgrades should compare the macOS source and behavior to the published
archive, update the checksum and Cargo lock, and validate mouse and keyboard
input on macOS. This is not a cross-platform enigo distribution.
