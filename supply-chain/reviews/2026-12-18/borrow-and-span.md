# Borrowed values and source spans

Single source reviews by Codex (AI) of the normalized Cargo manifests and all shipped Rust source files. The exact archive hashes match both lockfiles. Neither package has a build script. The probes ran offline on macOS ARM64. Dependency code and user-defined trait implementations have separate review requirements.

## zerofrom 0.1.8

SHA-256 `0ec05a11813ea801ff6d75110ad09cd0824ddba17dfe17128ea0d5f68e6c5272`.

Reviewed lib.rs, macro_impls.rs and zero_from.rs. Implementations copy primitives and PhantomData or borrow strings, references, Cow and slices for the input lifetime. Option maps the inner value. The fixed array expansions use indices 0 through N-1 for lengths 1 to 16 and tuple expansions forward each component for arities 2 to 10. No raw pointer manipulation, lifetime casts or host I/O. The optional derive feature re-exports a separate macro. A probe verified pointer identity through an optional string inside a tuple, the full 16-element conversion and borrowed Cow output. Assessed safe-to-deploy for this crate.

## serde_spanned 0.6.9

SHA-256 `bf41e0cfaf7226dca15e8197172c295a782857fcb97fad1808a166870dee75a3`.

Reviewed lib.rs and spanned.rs including the optional Serde implementation. Unsafe code is forbidden. The wrapper stores a range and value without dereferencing the range. Comparison, hashing and serialization use the contained value only. The visitor accepts required start, end and value fields, rejecting duplicates, missing keys and unknown keys. Deserialized offsets have no source-bound or order guarantee. Callers must validate ranges before indexing. An offline probe covered span retrieval, value equality across spans, value-only JSON output and all three malformed map cases. Assessed safe-to-deploy for the wrapper.
