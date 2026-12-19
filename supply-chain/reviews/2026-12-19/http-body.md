# http-body 1.0.1

Codex (AI) reviewed the registry archive with SHA-256 `1efedce1fb8e6913f23e0c92de8e62cd5b772a67e7b3946df930a62566c93184`. This is one shared review for App and Runtime. The normalized manifest declares bytes and http. It has no build script, binary or procedural macro.

- src/frame.rs stores owned data or a header map. Conversion failure returns the original frame. Mapping leaves trailers intact and invokes caller code only on data.
- src/size_hint.rs bounds setters assert before mutation. Contradictory bounds can panic. The hint is advisory and must not be used as proof of received length.
- src/lib.rs delegates polling through mutable references, boxes and pinned pointers. String takes its buffer once and then returns end of stream. The two unsafe projections require a stable in-place body for the lifetime of a pinned request or response. In http 1.4.0 both body_mut accessors borrow the stored field directly. Neither wrapper has a custom destructor moving it. Recheck this assumption when changing http. No transport, filesystem access or background work is initiated here.

Offline verification with http 1.4.0 and bytes 1.12.1 passed both tests in tests/is_end_stream.rs and four additional host probes for a UTF-8 request polled twice, empty pinned response, trailer preservation with a panic-on-call mapper, and rejection of an upper bound below u64::MAX when the lower bound is u64::MAX.

Assessment is safe-to-deploy for this crate. The review excludes independent certification of dependencies and user-supplied Body implementations.
