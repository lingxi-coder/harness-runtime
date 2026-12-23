# Dependency source review gate

`cargo audit --deny warnings` and `cargo deny check` check the complete locked
all-features dependency graph. `deny.toml` has no advisory ignores.

`cargo vet check --locked` separately requires `safe-to-deploy` source review.
The store combines published reviews, pinned third-party snapshots and
local source reviews. The store has no exemptions or publisher-trust rules.

On 2026-09-29 the locked check reports 608 unvetted dependencies. Published
reviews of different versions do not certify these locked versions. Resolving
that gate requires source reviews (including justified version deltas) or
existing trustworthy audit records; a vulnerability scan is not a substitute.

Commands (cargo-vet 0.10.2):

```sh
cargo vet regenerate imports
cargo vet check --locked
cargo vet inspect <package> <version>
# After an actual review:
cargo vet certify <package> <version> --criteria safe-to-deploy
```

The imports lock file pins the imported evidence used by CI. Do not generate
exemptions or use an `|| echo` fallback to turn a failed review into success.

## Reviewing evidence

Run `python3 scripts/verify_reviewed_import.py` with Python 3.11 or later
to verify the December snapshot and its locked records. See
[the selection notes](reviews/2026-12-23/README.md) for upstream provenance.
The [local review reports](reviews/2026-12-22/) describe individual versions,
delta baselines, tests and limitations. Entries attributed to Codex (AI)
are automated-agent reviews. They carry no human sign-off.

Use `cargo vet check --locked` for the current coverage gap. Snapshot
integrity checks alone do not establish coverage of the dependency graph.
