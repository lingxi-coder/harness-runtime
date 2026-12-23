# File notification helper review, 2026-12-22

Codex (AI), one reviewer. I matched the exact registry archive SHA-256 checksums against both Cargo.lock files and verified every packaged file byte-for-byte against the extracted sources, excluding Cargo's local .cargo-ok marker. I inspected both versions of each manifest and all Rust sources. No build scripts, unsafe Rust, native code, network access or subprocess execution in either package. I judge the two helpers safe-to-deploy with the limitations below. Dependencies, in particular the native watcher backends in notify, and downstream path handling are separate reviews.

I ran an offline downstream consumer with rustc 1.98.1 on macOS ARM64 against notify 8.2.0 and the exact versions below. It ran twice, with serde enabled and serialization-compat-6 off then on. It used synthetic events and the real helper thread. No OS event delivery or upstream snapshot tests are claimed.

## notify-types 2.0.0

Archive SHA-256 `5e0826a989adedc2a244799e823aece04662b66609d96af8dff7ac6df9a8925d`.

I read src/lib.rs, event.rs, debouncer_full.rs and debouncer_mini.rs. The full wrapper stores an owned Event and Instant with direct borrowed access to the former. The web-time feature substitutes the clock type. The mini wrapper owns a path and event kind. Event holds an enum describing the action, a vector of paths and optional boxed metadata allocated on demand. Equality and hashing use the same fields, excluding process ID. Event debug output shows paths, tracker, flag, info and source. Serde skips process ID on input and output. Compatibility mode changes kind nesting and flag names. Paths are opaque values, with no file operations or validation. Bound serialized input, treat metadata as untrusted, and do not use event equality to authenticate the reporting process.

The consumer round-tripped a file creation with a tracker, info, path, process ID and rescan flag through JSON in both formats. I verified equality despite the omitted process ID, the rescan signal and rejection of an empty JSON object. The web-time branch was inspected only.

## notify-debouncer-mini 0.6.0

Archive SHA-256 `a689eb4262184d9a1727f9087cd03883ea716682ab03ed24efec57d7716dccb8`.

The single src/lib.rs starts a named worker thread and constructs a configurable watcher. The watcher sends events to a standard unbounded channel. The worker forwards errors to the handler and merges paths by original insertion and latest update timestamps. Expired updates produce Any and are removed. Continuously updated entries can yield AnyContinuous and remain in the map. Per-path event details and pathless notifications are lost. The next deadline uses a retained candidate in batch mode and the minimum candidate otherwise. Drop sends shutdown without joining or flushing. Disconnection also terminates the loop. The integration test writes a temporary file, outside deployed library behavior.

Use this as a best-effort change hint with a representable timeout and a responsive trusted handler. Extreme timeouts can panic on Instant addition. Raw trace logs can reveal paths and metadata. Bursts and blocked consumers can increase queue and map memory without a fixed bound. A sustained backlog can delay timeout delivery. Optional crossbeam sends may block on bounded channels. Handler panic or receiver loss can stop delivery. Neither timing nor completeness is guaranteed.

For each serialization mode I tested both batch settings with a synthetic Watcher using a 200 ms timeout. Two immediate events for one path and a watcher error yielded the error first, then one Any for the expected path. After dropping the guard I verified receiver disconnection within three seconds. I did not exercise crossbeam channels, sustained traffic, native backends or all thread interleavings.
