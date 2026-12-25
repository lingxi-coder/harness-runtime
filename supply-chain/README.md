# Dependency source review gate

`cargo audit --deny warnings` and `cargo deny check` check the complete locked
all-features dependency graph. `deny.toml` has no advisory ignores.

`cargo vet check --locked` separately requires `safe-to-deploy` source review.
The store combines published reviews, pinned third-party snapshots, local
source reviews and trusted publishers. Published reviews of different versions
do not certify the locked versions, and a vulnerability scan is not a
substitute.

## Versions without a review

On 2026-12-24, 169 locked versions had neither a review nor a trusted
publisher. `config.toml` lists them as exemptions. An exemption here means
"not reviewed yet". It is no judgement of the package, and the remarks in the
review reports still apply. The check passes for exactly these versions and
fails for every other one, so a new or updated package still needs a review.

The list may only get shorter. Do not add a version to it, and do not use an
`|| echo` fallback, to turn a failed review into success. Closing a gap
requires a source review (including justified version deltas) or an existing
trustworthy audit record.

## Trusted publishers

The store trusts a publisher for a package only if Mozilla or the Bytecode
Alliance trusts the same publisher for the same package, and it copies the
dates of that entry. See [the entries and their origin](reviews/2026-12-24/trusted-publishers.md).

## Commands

With cargo-vet 0.10:

```sh
cargo vet check --locked
cargo vet inspect <package> <version>
# After an actual review. This also takes the version off the list above.
cargo vet certify <package> <version> --criteria safe-to-deploy
# Refresh the imported records.
cargo vet check
```

The imports lock file pins the imported evidence used by CI. Do not run
`cargo vet regenerate imports`: it drops pinned records that the script below
requires.

## Reviewing evidence

Run `python3 scripts/verify_reviewed_import.py` with Python 3.11 or later
to verify the December snapshot and its locked records. See
[the selection notes](reviews/2026-12-23/README.md) for upstream provenance.
The [local review reports](reviews/) describe individual versions, delta
baselines, tests and limitations. Entries attributed to Codex (AI) or
Claude (AI) are automated-agent reviews. They carry no human sign-off.

Use `cargo vet check --locked` for the current coverage gap. Snapshot
integrity checks alone do not establish coverage of the dependency graph.
