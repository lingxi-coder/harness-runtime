# num-conv 0.2.2

Codex (AI) reviewed the registry archive inventory, normalized manifest, and all of src/lib.rs on 2026-12-19. Single reviewer. SHA-256 `521739c6d2bac4aa25192232afe6841231376b2b26d4d9fae5ecf8ca5772e441` matches both lockfiles.

The package has no dependencies, build script or procedural macros. Its no_std library seals conversion traits to primitive integers. The exported traits delegate to implementations generated from explicit same-signedness pairs. Compile-time size checks constrain widening and narrowing. Widening uses a representable cast. Truncation intentionally discards high bits. The checked and saturating paths compare against destination bounds represented in the source type. Pointer-sized pairs cover identity and conversions with 8- and 16-bit types. The deprecated extension trait delegates to the same widening cast. There is no unsafe code, IO or mutable global state.

An offline consumer checked every i16 and u16 input against standard casts, TryFrom and clamping for 8-bit targets, plus i128 and usize widening respectively. Both tests passed. Assessment is safe-to-deploy. Callers choose the checked path when data loss is unacceptable.
