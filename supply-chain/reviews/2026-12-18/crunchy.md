# crunchy 0.2.4

Codex (AI) reviewed the registry archive inventory, normalized manifest, build.rs and src/lib.rs on 2026-12-18. Single reviewer. SHA-256 `460fbee9c2c2f33933d720630a6a0bac33ba7053db5344fac858d4b8952d77d5` matches both lockfiles.

The library includes the macro generated in Cargo's OUT_DIR. The build script reads OUT_DIR, chooses a feature-bounded limit of 64 through 2048, writes lib.rs inside that directory and emits a path suffix for inclusion. Code generation uses fixed templates and integer indices. The generator emits direct repetitions through 16 and recursively splits larger bounds. It performs no network access or external execution. Expansion executes the caller's own block.

Both dependency graphs reach this through half 2.7.1. Its leading-zero loop uses the fixed range 0..16. An offline macro consumer compared a 16-step leading-zero count with u16::leading_zeros for all 65,536 inputs and verified the exact 0..127 sequence. A boundary probe confirmed the stepped form uses floor division and omits the final partial step for (0..5).step_by(2). Avoid uneven ranges and zero steps. The internal zero arm should not be called directly. The observed consumer uses neither feature.

Assessment is safe-to-deploy for the reviewed macro package with trusted Cargo build directories and fixed consumer bounds. This review excludes half itself and arbitrary code supplied by callers.
