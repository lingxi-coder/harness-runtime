# Supplemental dependency review

The immutable source for this peer is lingxi-coder/lingxi-app commit
`63247ed192d0137a4b50dcc974da12e796815fff`. Its 60 explicit audit
records come from 13 pinned sources in provenance.json. The snapshot retains
only the explicit safe-to-deploy criterion. The original notes, identity,
version or delta and provenance distinguish this evidence from local audits.
The App uses 58 records and Runtime uses 55. Some overlapping baseline
records may also be available from existing peers.

Run `python3 scripts/verify_reviewed_import.py` for offline verification of
the snapshots and locked records. Run `python3 scripts/tests/test_reviewed_import.py`
for negative tests and `cargo vet check --locked` for current coverage.
The two workspaces have separate lockfiles and must be checked separately.
For updates compare each source archive hash and review any new violation,
changed criteria or incomplete chain before altering the pinned selection.

The 2026-12-23 review folder includes local AI review reports, their tests
and limitations, and findings held back from certification. The local entries
do not imply human sign-off or certify transitive dependencies.
