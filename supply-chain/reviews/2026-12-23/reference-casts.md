# Reference cast support

Single source review by Codex (AI), 2026-12-23. No human sign-off. I read both manifests, build.rs, all five modules under src, and the shipped integration and UI test sources extracted from the crates.io archive. I assessed the Cargo Vet safe-to-deploy criterion including build behavior and code emitted through the derive interface. Neither repository had a local or imported record for this name when checked.

## ref-cast 1.0.25

Archive SHA-256 f354300ae66f76f1c85c5f84693f0ce81d747e2c3f21a45fef496d89c960bf7d. Both Cargo.lock files agree on this registry version and checksum.

The build script writes a private re-export module into OUT_DIR/private.rs using the Cargo patch version. The observed module was __private25. It invokes RUSTC with the single argument --version, parses the minor number and sets compatibility configuration for the compiler. Missing or unrecognized version output skips those switches. This requires a trusted Cargo environment, toolchain and build directory. No network, shell or additional file access appeared in this code. The library is no_std and pins its separate proc-macro dependency ref-cast-impl to exactly 1.0.25.

The public RefCast methods tie the result borrow to the input and preserve mutability. The private helpers expose layout comparisons and an unsafe transmute primitive to generated code. In custom.rs both unsafe RefCastOkay implementations require the unsafe mapping RefCastCustom for the actual source and destination pointees, carry the corresponding crate marker, and map like references with the same lifetime. The hidden check function has an empty body. Its generic bounds constrain the generated cast. The trivial-field constraint recognizes unit, PhantomData and PhantomPinned. The sized layout checks compare size and alignment. The unsized fallback uses sentinels, so the debug check alone cannot prove compatibility.

For context I examined the matching derive expansion paths in ref-cast-impl. They check representation and the backing field, type-check trivial fields, and use pointer conversion for ordinary casts. Custom casts use the marker and lifetime check before the reference transmute. Both locked fluent-uri callers, 0.3.2 and 0.4.1, use private custom constructors for transparent Scheme and EStr wrappers over str, the latter with a phantom marker. This preserves the slice metadata. Callers must validate any extra semantic invariants before exposing such a wrapper. The assessment assumes the documented transparent representation, correct derive output and no unsound manual unsafe trait implementations. It gives no independent certification to the derive crate or URI parsing.

On aarch64-apple-darwin I used an isolated offline consumer with extracted source, the matching derive and the App lock as the registry dependency baseline. The two shipped positive integration tests passed, as did a separate dynamically sized slice check for pointer identity, length and mutation through the exclusive view. These ran under Rust 1.95.0 in debug and 1.98.1 in debug and release. Two compile-only negative cases rejected an absent representation and widening a custom borrowed result to a static lifetime on both compilers. I did not run the complete nightly UI suite, Miri or other platforms.

Conclusion for this package and version is safe-to-deploy under the stated assumptions.
