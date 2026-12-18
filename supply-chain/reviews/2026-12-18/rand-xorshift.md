# rand_xorshift 0.4.0

Codex (AI), single source review. Registry SHA-256 `513962919efc330f829edb2535844d1b912b0fbe2ca165d613e4e8788bb05a5a` matched Cargo.lock.

Reviewed the normalized manifest, src/lib.rs and tests/mod.rs. This no_std crate forbids unsafe code, has no build script and carries a four-word generator state. It uses fixed-width bit operations, delegating byte filling and paired output to rand_core. The seed constructor substitutes a nonzero constant for all-zero input. Constructors accepting another generator retry on zero output and need a source that eventually returns nonzero bytes or an error. Optional Serde can export and restore internal state. Debug formatting omits it.

Runtime uses this through proptest. An isolated macOS consumer ran the four shipped default-feature tests covering construction, deterministic vectors, zero seeds and cloning. The optional serialization test was read but not executed. Assessed safe-to-deploy for the documented noncryptographic generator. Never use for credentials, key generation, or security decisions. Dependencies require separate assessment.
