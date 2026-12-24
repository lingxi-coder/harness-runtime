#!/usr/bin/env python3
"""Verify the pinned supplementary cargo-vet evidence without network access."""
from collections import Counter
from hashlib import sha256
import json
from pathlib import Path
import tomllib

ALIAS = "curated-supplement-2026-12-23"
COMMIT = "63247ed192d0137a4b50dcc974da12e796815fff"
FOLDER = Path("supply-chain/reviews/2026-12-24")
URL = f"https://raw.githubusercontent.com/lingxi-coder/lingxi-app/{COMMIT}/{FOLDER}/audits.toml"
WORKSPACE = "harness-runtime"


def read(root, filename, digest=None):
    path = root / filename
    if not path.is_file() or any(p.is_symlink() for p in [path, *path.parents] if p.is_relative_to(root)):
        raise ValueError(f"Missing or symlinked {filename}")
    data = path.read_bytes()
    if digest and sha256(data).hexdigest() != digest:
        raise ValueError(f"Unexpected digest for {filename}")
    return data.decode("utf-8")


def key(name, entry):
    return name, json.dumps(entry, sort_keys=True)


def records(section):
    if set(section) != {"audits"}:
        raise ValueError("Expected explicit audits only")
    rows = Counter()
    for name, entries in section["audits"].items():
        if not isinstance(entries, list) or not entries:
            raise ValueError(f"Missing audit array for {name}")
        rows.update(key(name, entry) for entry in entries)
    return rows


def validate(root):
    evidence = json.loads(read(root, FOLDER / "provenance.json",
                               "1f6d2c08c14ac36d05c589d57f412518663d5bb27bdbc9e5ed7ec22ba82b913f"))
    snapshot = tomllib.loads(read(root, FOLDER / "audits.toml",
                                  "d0b22235b20267bd631d227dcffd9dea7f5adb4e0e20005e9905072b980cf346"))
    config = tomllib.loads(read(root, "supply-chain/config.toml"))
    if config["imports"].get(ALIAS) != {"url": URL}:
        raise ValueError(f"Expected only the pinned URL for {ALIAS}")
    peers = tomllib.loads(read(root, "supply-chain/imports.lock"))["audits"]
    items = []
    for row in evidence["records"]:
        entry = row["entry"]
        criteria = entry["criteria"]
        if isinstance(criteria, str):
            criteria = [criteria]
        if ("safe-to-deploy" not in criteria or not entry["who"].strip()
                or len({"version", "delta"} & entry.keys()) != 1
                or set(entry) - {"who", "criteria", "version", "delta", "notes", "aggregated-from"}):
            raise ValueError(f"Bad source record for {row['name']}")
        items.append(key(row["name"], dict(entry, criteria="safe-to-deploy")))
    if len(set(items)) != 60 or Counter(items) != records(snapshot):
        raise ValueError("Unexpected snapshot records")
    selected = set()
    for target in evidence["targets"][WORKSPACE]:
        cursor = None
        for step in target["chain"]:
            if isinstance(step, int):
                row = evidence["records"][step]
                if row["name"] != target["name"]:
                    raise ValueError("Mismatched crate in chain")
                selected.add(step)
                entry = row["entry"]
            else:
                peer = step["existing"].split("/", 1)[1]
                entry = step["entry"]
                if entry not in peers[peer]["audits"][target["name"]]:
                    raise ValueError("Missing existing peer record")
            if cursor is None:
                cursor = entry["version"]
            else:
                start, end = map(str.strip, entry["delta"].split("->"))
                if cursor != start:
                    raise ValueError("Incomplete chain")
                cursor = end
        if cursor != target["version"]:
            raise ValueError("Wrong chain target")
    if Counter(items[i] for i in selected) != records(peers[ALIAS]):
        raise ValueError(f"Missing, extra or changed records for {ALIAS}")


if __name__ == "__main__":
    validate(Path(__file__).resolve().parents[1])
