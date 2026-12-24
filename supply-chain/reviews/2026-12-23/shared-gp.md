# Shared dependency review for search, build metadata and timeouts

2026-12-23. Codex (AI), one reviewer. For each package below I checked the registry archive SHA-256 against both workspaces' Cargo.lock and the missing-version list. I extracted the archive into an isolated directory and compared its members with the files reviewed, excluding Cargo.lock from the post-test byte comparison. I reviewed the normalized and original manifests and library code, including default trait implementations. No package here declares custom features, a build script or a procedural macro target. No direct unsafe blocks or FFI in the libraries. Dependencies, macro expansions in dependencies and downstream use require separate review. These are package-level safe-to-deploy assessments. Host tests used rustc 1.98.1 on aarch64-apple-darwin.

## grep-matcher 0.1.7

Archive SHA-256 `47a3141a10a43acfedc7c98a60a834d7ba00dfe7bec9071cbfc19b55b292ac02`.

Reviewed src/lib.rs and src/interpolate.rs. Match enforces ordered offsets, uses checked addition for translation and relies on Rust bounds and UTF-8 checks when slicing. ByteSet indexes four words with the top two bits of each byte and shifts by its low six bits. Iterators ask the supplied matcher for offsets, advance one byte on empty matches and suppress duplicate empty matches at the prior end. Replacement preserves intervening bytes and invokes user callbacks. Interpolation consumes a literal dollar or a nonempty ASCII identifier with checked brace termination, so its UTF-8 conversion is justified. Unknown groups can expand to nothing.

Use a conforming matcher and capture implementation. Invalid offsets, missing group zero or non-progressing results can panic or loop. Bounds on input and replacement output are the caller's responsibility. The library does no direct network, filesystem or process I/O. All 27 offline library unit tests passed, including malformed and escaped substitutions.

## proc-macro-crate 3.4.0

Archive SHA-256 `219cb19e96be00ab2e37d6e299658a0cfa83e52429179969b0f0121b4ac46983`.

Reviewed src/lib.rs. This ordinary library reads package and workspace manifests. In a trusted Cargo build, the CARGO executable is invoked directly with locate-project, workspace and plain-format flags, and one manifest-path argument. No shell expansion, file writes or direct network operations. The input package name only performs a map lookup. The crate reads TOML using toml_edit, follows dependency aliases including workspace and target tables, and converts hyphens to underscores. It distinguishes the current package from a test target using CARGO_TARGET_TMPDIR.

CARGO, CARGO_MANIFEST_DIR, workspace contents and subprocess output must be trusted. Do not expose this helper as a service to untrusted callers. It accepts a nonempty path from stdout without checking exit status. Parsing and subprocess output are unbounded, subprocess execution holds the cache lock, and duplicate aliases or unchanged modification times can produce unexpected or stale names. A poisoned lock can panic. These are build-context limitations.

## hyper-timeout 0.5.2

Archive SHA-256 `2b90d566bffbce6a75bd8b09a05aa8c2cb1fabb6cb348f8840c9e4c90a0d83b0`.

Reviewed src/lib.rs and src/stream.rs. The connector delegates readiness and the supplied URI to the wrapped service. Optional Tokio timeout bounds polling the connection future, with elapsed time mapped to an I/O timeout. Reader and writer use pin-project-lite projections for the inner transport and Sleep. A pending underlying operation starts or polls an active timer. A ready result clears that timer. The writer handles scalar and vectored writes, flush and shutdown. The read cursor and write buffers are forwarded without retention. There is no independent endpoint, filesystem access, command execution or payload logging in library code.

Use a Tokio runtime with time enabled and realistic durations to avoid missing timers or Instant overflow. Connect does not bound synchronous work inside Service::call. I/O timeouts measure pending operations, not an entire transaction. A ready operation can win over expiry. With reset_reader_on_write, even a ready failure, flush or shutdown may restart an active read timer. Apply a separate overall deadline where necessary.

## Offline probe scope

The bundled development lockfiles of proc-macro-crate and hyper-timeout referenced unavailable cached versions (hashbrown 0.15.2 and the remove_dir_all dependency of a legacy TLS development stack). Temporary manifests used the original dependency constraints with offline resolution and the unchanged reviewed library sources. The hyper-timeout probe omitted the unused hyper-tls development dependency. All 13 proc-macro-crate library tests passed. All five hyper-timeout stream tests passed, including the loopback TCP test. Two connector tests targeting non-loopback addresses were deliberately filtered out. These probes do not verify the downstream dependency graph or external networking.
