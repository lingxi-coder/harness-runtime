# December 2026 cargo-vet evidence

This selection reuses third-party attestations. It does not constitute an
independent source review by this project. Some authors disclose AI assistance
in their notes. The upstream files can contain other records and policies that
this selection does not endorse.

## Reproducing the selection

The immutable App snapshot is commit
`8d16b909bc5240d47965ba172873ecd287097e11`. Each of the 22 source files in
`provenance.json` has a commit-pinned URL, SHA-256 and Git blob ID. Compare
the upstream TOML starting at each one-based `line` with the recorded crate
and fields. The target lists record the applicable crates.io versions and
checksums at selection time. They are historical evidence, not instructions
to pin these dependencies indefinitely.

The 262 original records comprise 139 from the existing Google, Mozilla and
Bytecode Alliance peers and 123 in the new snapshot. Existing peers keep
only the explicit built-in `safe-to-deploy` criterion from the selected
records, without translating their project-specific criteria. The new peer
retains the exact fields of its records. App uses 117 new-peer records and
139 existing-peer records. Runtime uses 115 and 131 respectively. Other
rows in the shared snapshot serve the other workspace. The verifier's
excluded indices refer to the zero-based provenance record array.

For each target, a full version audit and zero or more directed delta audits
reach the exact target version. Existing records may supply part of a chain.
Run `python3 scripts/verify_reviewed_import.py` for the offline integrity
check and `python3 scripts/tests/test_reviewed_import.py` for rejection tests.
Run `cargo vet check --locked --frozen` to evaluate the dependency graph.
The original comparison reduced missing App versions from 587 to 503 and
Runtime versions from 455 to 375. Both checks still failed for the remaining
gaps. New dependencies and subsequent reviews can change these counts.

## Limits and exclusions

No new publisher trust, wildcard, exemption or criteria mapping is included.
No safe-to-run assertion is promoted. Unattributed records, unsupported
criteria, incomplete chains and project-specific assurances were excluded.
Conservative exclusions include try-lock, dirs-sys, hashbrown, clap_builder,
salsa20, sha2, subtle, thread_local, litrs and the two winapi GNU platform
crates. This is not a finding that these packages are unsafe.

No source violation was found for any selected target crate in the reviewed
peer data. The earlier Embark Studios snapshot's epaint violation for
versions below 0.20.0 remains in force under the existing App checks.
An unrelated tari_core violation in an unselected source was outside this
dependency set. Existing peer records unrelated to this selection retain
their prior checks. No check here guarantees that an upstream review is
correct or that subsequent upstream changes are covered.

If the graph changes, refresh the selection after reviewing provenance and
any applicable violations. A missing or additional new-peer record, or a
missing or duplicated selected existing-peer record, fails verification.
