#!/usr/bin/env python3
"""Verify the December cargo-vet selection offline, including existing-peer additions."""
from collections import Counter
import hashlib
import json
from pathlib import Path
import sys
import tomllib

ALIAS = "curated-2026-12-23"
COMMIT = "8d16b909bc5240d47965ba172873ecd287097e11"
FOLDER = Path("supply-chain/reviews/2026-12-23")
URL = f"https://raw.githubusercontent.com/lingxi-coder/lingxi-app/{COMMIT}/{FOLDER.as_posix()}/audits.toml"
LEGACY = {"google", "mozilla", "bytecode-alliance"}
# Zero-based indices in the digest-pinned provenance for the other workspace only.
EXCLUDED = {16, 17, 18, 49, 196, 198, 199, 200, 201, 76, 77, 78, 83, 87, 88, 89, 103, 104, 254}


def read(root, path, digest=None):
    file = root / path
    if not file.is_file() or any(part.is_symlink() for part in [file, *file.parents] if part.is_relative_to(root)):
        raise ValueError(f"Missing or symlinked {path}")
    data = file.read_bytes()
    if digest and hashlib.sha256(data).hexdigest() != digest:
        raise ValueError(f"SHA-256 mismatch for {path}")
    return data.decode("utf-8")


def key(crate, record):
    return crate, json.dumps(record, sort_keys=True)


def records(section):
    if set(section) != {"audits"}:
        raise ValueError("Expected only explicit audits")
    result = Counter()
    for crate, rows in section["audits"].items():
        if not isinstance(rows, list) or not rows:
            raise ValueError(f"Missing audit array for {crate}")
        for row in rows:
            result[key(crate, row)] += 1
    return result


def validate(root):
    provenance = json.loads(read(root, FOLDER / "provenance.json",
                                 "d66e2b4e3ca8968385da622a70b2f91f99c6eaa96462b3a2d58fc3f8e1d3b072"))
    snapshot = tomllib.loads(read(root, FOLDER / "audits.toml",
                                  "c8f7a816e0aa7332087644b1296087a935b420aee788e4b0509c7795bbe2fcd6"))
    config = tomllib.loads(read(root, "supply-chain/config.toml"))
    if config["imports"].get(ALIAS) != {"url": URL}:
        raise ValueError(f"Expected only the pinned URL for {ALIAS}")
    peers = tomllib.loads(read(root, "supply-chain/imports.lock"))["audits"]
    expected = {peer: Counter() for peer in LEGACY | {ALIAS}}
    full = Counter()
    for index, entry in enumerate(provenance["records"]):
        row = entry["record"]
        criteria = row["criteria"]
        if isinstance(criteria, str):
            criteria = [criteria]
        if ("safe-to-deploy" not in criteria or not row["who"].strip()
                or len({"version", "delta"} & row.keys()) != 1
                or set(row) - {"version", "delta", "who", "criteria", "notes", "aggregated-from"}):
            raise ValueError(f"Unexpected provenance record {index}")
        peer = entry["peer"]
        if peer not in LEGACY:
            peer = ALIAS
            full[key(entry["name"], row)] += 1
        if index not in EXCLUDED:
            # Existing peers may additionally assert project-specific criteria.
            expected[peer][key(entry["name"], dict(row, criteria="safe-to-deploy"))] += 1
    if full != records(snapshot) or len(full) != 123:
        raise ValueError("Snapshot does not match provenance")
    if records(peers.get(ALIAS, {})) != expected[ALIAS]:
        raise ValueError(f"Missing, extra or changed records for {ALIAS}")
    for peer in LEGACY:
        # Existing unrelated records retain the previous policy.
        actual = records({"audits": peers[peer]["audits"]})
        if any(actual[k] != count for k, count in expected[peer].items()):
            raise ValueError(f"Missing, duplicate or changed reviewed records for {peer}")


if __name__ == "__main__":
    try:
        import verify_supplement
        root = Path(__file__).resolve().parents[1]
        validate(root)
        verify_supplement.validate(root)
    except (ValueError, TypeError, AttributeError, KeyError, OSError) as exc:
        sys.exit(f"Reviewed import verification failed — {exc}")
    print("Verified December snapshot and locked attestations")
