# Search and HTTP adapter review

2026-12-23. Codex (AI), one reviewer. Full package reviews for both projects. I verified the registry archive SHA-256 against each Cargo.lock and the shared missing list, reviewed the original and normalized manifests and library implementations, and checked the extracted members against the archives after the probes, except Cargo.lock. I found no build script, procedural macro target, FFI, direct file access, process launch or network access in these libraries. The findings cover these versions and their declared library options. They do not certify dependencies, external macro implementations, application policy, or equivalence of all platform behavior.

## grep-regex 0.1.13

Archive SHA-256 `9edd147c7e3296e7a26bd3a81345ce849557d5a8e48ed88f736074e760f91f7e`.

Reviewed lib, ast, ban, config, error, literal, matcher, non_matching and strip in src. No unsafe code. The builder assembles literal or grouped patterns, uses regex-syntax for parsing and translation and delegates search over byte spans to regex-automata. Smart case considers literal case in the syntax tree. ASCII line stripping rejects literal conflicts and removes terminators from classes. Nonmatching-byte analysis accounts for bytes in UTF-8 ranges. The optional literal prefilter limits class sizes and repeat expansion to 10, literal length to 100 and sequence count to 64. It reports candidates requiring verification. Match callbacks can stop or return errors and capture offsets must be used on the original bytes.

Require valid starting offsets, conservative pattern and nesting limits, and bounded haystacks. Parsing and recursive tree analysis precede some engine limits. Default NFA and hybrid cache ceilings are substantial. Trace and debug logging can expose patterns and literals. Treat ban_byte as a search diagnostic only. It asserts ASCII in the HIR checker, does not reject every general class containing the byte, and the direct fixed-literal path bypasses that check. Do not rely on it for input validation or access control. Safe-to-deploy for bounded search.

## globset 0.4.15

Archive SHA-256 `15f1ce686646e7f1e19bf7d5533fe443a45dbfb990e00629110797578b42fb19`.

Reviewed lib, glob, pathutil, fnv and serde_impl in src with logging and serialization options. simd-accel is a compatibility flag. No unsafe code. The parser walks characters, restricts nested alternates, checks ranges, and translates tokens to anchored byte regexes. Literal bytes are escaped, including non-ASCII bytes as hex. Exact, basename and extension maps use a local deterministic FNV hasher. Prefix and suffix strategies use overlapping Aho-Corasick matches and check the relevant boundary. The regex set resets its pooled pattern set before use, maps hits to original indices and combines sorted, deduplicated hits. Serde reconstructs patterns through the parser and builder. Serialized globs omit nondefault options.

Bound pattern sizes and counts, including during deserialization. Predictable hashing can degrade under adversarial input. Single matcher compilation and prefix or suffix builds can panic on compilation limits. Logs and errors can include patterns. Path matching is lexical, can use lossy conversion and normalizes platform separators. Wildcards can cross separators by default, trailing dots affect basename extraction, and escape does not quote every construct such as brace alternatives. Do not use this as a filesystem containment or authorization check. Safe-to-deploy for bounded matching.

## http-body-util 0.1.3

Archive SHA-256 `b021d93e26becf5dc7e1b75b1bed1fd93124b374ceb73f43d4d4eafec896a64a`.

Reviewed src/lib.rs, all body implementations and combinators, including the optional channel. The single direct unsafe block projects a pinned Either by matching its active variant through get_unchecked_mut and pinning only the contained field for the same borrow. The match does not replace or move the value. Unpin requires both alternatives to be Unpin via the origin type, and conflicting trait implementations prevent adding Drop. The owning into_inner requires the value by move. Collected never projects pinned references to the buffers it moves out. Other projections use pin-project-lite, boxed bodies use Box::pin, and the synchronized box additionally requires Sync.

Full suppresses empty buffers. Collected queues nonempty data and merges trailers. The channel uses a bounded queue of frames and separate one-shot error delivery, polling buffered frames first. WithTrailers transitions on the first trailer or end of body and combines maps. Data-only streams discard nondata frames. Stop polling after end or error. Limit data before collection, and independently cap trailer sizes, frame counts, durations and producer allocations. Limited checks Buf::remaining against the residual budget before subtraction but cannot bound an already allocated frame. BufList sums lengths as usize. Unbounded buffering, oversized repeated shared buffers, malformed Buf implementations or endlessly ready streams risk overflow, panic, exhaustion or starvation. Safe-to-deploy for bounded conforming bodies.

## Verification

With rustc 1.98.1 on aarch64-apple-darwin I ran the library tests offline with all features. globset passed 264 tests and grep-regex passed 25 tests by default. I also ran the upstream-ignored candidate_lines test separately and it passed. The source archives and normalized manifests were unmodified. These results reflect locally resolved compatible dependencies rather than independent verification of the workspace dependency graph.

The bundled http-body-util lockfile refers to an uncached bytes 1.0.0. I used a temporary copy of the published src tree and normalized manifest with fresh offline resolution. The crate's test-only deny(warnings) flagged an unused compile-time Drop guard trait and an elided lifetime in EitherProj. I used cargo rustc --tests --all-features -- --cap-lints warn for this isolated test binary only. The repository build and CI configuration were unchanged.
All 33 http-body-util tests passed, including channel, limit and trailer cases.
