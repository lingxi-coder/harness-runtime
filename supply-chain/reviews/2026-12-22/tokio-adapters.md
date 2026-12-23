# Tokio procedural macros and protocol adapters

Single AI source review by Codex, 2026-12-22. The SHA-256 of each crates.io archive matched both Cargo.lock files. I compared each regular archive member byte for byte with its local registry source and reviewed the original and normalized manifests and the executable library and procedural macro source extracted from the archives. These are full version reviews. None has a build script or requires unsafe code in its own implementation. Separate reviews are needed for transitive dependencies. Standalone examples, external test suites and documentation are outside the dependency execution path.

I used an offline consumer on aarch64-apple-darwin with rustc 1.95.0, Tokio 1.53.3, Rustls 0.23.46 and the three local copies below. Both workspaces' all-target feature trees included logging, ring and tls12 for tokio-rustls, and rustls-tls-webpki-roots for tokio-tungstenite. The tests used these features and in-memory transports. They do not cover all platforms, optional backends or schedules.

## tokio-macros 2.7.0

Archive 385a6cb71ab9ab790c5fe8d67f1645e6c450a7ce006a33de03daa956cf70a496.

Reviewed lib.rs, entry.rs and select.rs. The macro entry points parse compiler-provided tokens. Configuration values are typed literals, with a parsed path for the crate override. Expansion reuses the supplied function body in an async block, chooses a Tokio runtime builder and blocks on the future. Tests pin the future and use a dynamic future reference. The error path emits diagnostics even when it produces a fallback expansion. No filesystem, environment, subprocess or network access. Treat source and crate bindings as trusted build inputs. Positive worker counts have no resource cap here and runtime initialization failure can panic.

The select helpers count branch tokens to choose a mask up to 64 bits and strip ref and mut from supported pattern bindings for matching. Overlarge or malformed internal input can fail compilation. Checked a two-worker main returning a Result and joining a spawned task, a paused-clock sleep, and a one-worker test with crate override and mutable select binding. Separate compiler checks rejected zero workers, workers on current_thread and duplicate flavor with the expected diagnostics.

## tokio-rustls 0.26.4

Archive 1729aa945f29d91ba541258c8df89027d5792d85a8841fb65e8bf0f4ede4ef61.

Reviewed lib.rs, client.rs, server.rs and common including the handshake state machine. The connector passes configuration, server name and selected ALPN list to Rustls. The lazy server obtains a ClientHello for configuration selection before completing authentication. Treat this data as untrusted. Handshake errors propagate through the futures, with optional recovery of the underlying transport. Keep raw handles and recovered streams separate from authenticated data. Alert delivery is best effort. Pending handshakes retain state and flush requirements. Re-polling completed handshake futures can panic.

Reads process packets through Rustls, expose decrypted slices and copy at most the remaining ReadBuf space. Sync adapters report only filled bytes and translate Pending into WouldBlock. Scalar and vectored writes can accept data into a buffer before delivery. Flush explicitly and bound connection duration. Shutdown requests close_notify and drains queued writes. Use transports that wake on progress and report closure appropriately. Set trusted roots, peer verification, provider and timeouts in the calling code. Opt-in early data can return before authentication finishes, buffers accepted writes and resends if rejected. Keep it off for replay-sensitive operations. Neither project feature tree selected it.

All 11 common stream unit tests passed using the original src/lib.rs with a separate test manifest, covering buffered and vectored I/O, partial progress, handshake failures, EOF and zero writes. A local consumer with a temporary localhost certificate verified lazy acceptance, SNI, negotiated ALPN, 76800 bytes transferred over a 2048-byte duplex and clean EOF. A mismatched hostname produced the expected Rustls certificate error. Early transport EOF returned UnexpectedEof with the transport.

## tokio-tungstenite 0.24.0

Archive edc5f74e248dc973e0dbb7b74c7e0d6fcc301c694ff50049504004ef4d0cdcd9.

Reviewed lib.rs, compat.rs, handshake.rs, connect.rs, stream.rs and tls.rs. The adapter supplies a synchronous tungstenite interface over Tokio I/O, reports initialized byte counts, maintains read and write wakeups and resumes incomplete handshakes after WouldBlock. A buffered send can be accepted pending a later flush. Close tracks pending progress and the stream terminates after a terminal error. Keep polling and enforce idle and handshake deadlines.

The connect helpers may resolve a name and open TCP before full scheme validation when a port is supplied. Validate schemes, destinations and ports before use. The TLS-aware client path selects by URI mode and rejects Plain for wss. Rustls uses the supplied configuration or builds one from feature-selected roots and a converted server name. Native TLS can take precedence when both backends are enabled. Plain streams and raw or pre-established client and server adapters rely on caller-provided transport protection. Require an appropriate provider, trusted configuration, authentication and authorization checks, bounded message sizes and care with debug logs.

A consumer completed a 101 handshake over a 23-byte duplex, passed a 16383-byte binary message and text reply under backpressure, then saw the expected Close frame. Plain was rejected for wss. An abruptly disconnected raw stream returned an error once, became fused and yielded no further item.
