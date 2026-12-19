#!/usr/bin/env python3
"""Record the complete order of physical JSONL rows, including metadata."""
from __future__ import annotations

import argparse
import hashlib
import json
from collections import Counter
from difflib import SequenceMatcher
from pathlib import Path

from session_bytes_348 import files


def sha(raw):
    return hashlib.sha256(raw).hexdigest()


def inventory(path):
    raw = path.read_bytes()
    assert raw.endswith(b"\n"), path
    lines = raw.splitlines(keepends=True)
    orders, hashes = [], {}
    for line in lines:
        row = json.loads(line)
        kind = row["type"]
        if kind == "system":
            kind += "/" + row.get("subtype", "")
        orders.append(kind)
        hashes.setdefault(kind, []).append(sha(line))
    return {"sha256": sha(raw), "bytes": len(raw), "rows": orders, "hashes": hashes}


def check_interactive_metadata(a, b, fresh):
    """Test literal header bytes and order. Never reorder the captured rows."""
    header = ["custom-title", "agent-name", "mode", "permission-mode"]
    named = "custom-title" in a["hashes"]
    same = {k: a["hashes"].get(k, []) == b["hashes"].get(k, [])
            for k in header + ["tools-used"] if k in a["hashes"] or k in b["hashes"]}
    result = {"literal_metadata": same, "owner_first": b["rows"][0] == "fixed-session-mode"}
    if fresh and named:
        result["header"] = (a["rows"][:4] == b["rows"][1:5] == header
                            and all(same[k] for k in header))
    if not fresh:
        def fork_header(data, first):
            rows = data["rows"]
            stop = rows.index("user") if "user" in rows else len(rows)
            return [k for k in rows[first:stop] if k not in ("atis-latch", "api-request-route")]
        left, right = fork_header(a, 0), fork_header(b, 1)
        result["fork_headers"] = [left, right]
        result["fork_order"] = left == right and "file-history-snapshot" in right
    if "ai-title" in a["hashes"]:
        result["generated_title_bytes"] = a["hashes"]["ai-title"] == b["hashes"].get("ai-title")
        result["generated_title_positions"] = [
            [i + 1 for i, t in enumerate(data["rows"]) if t == "ai-title"] for data in (a, b)
        ]
    result["passed"] = (result["owner_first"] and result.get("fork_order", True) and all(same.values())
                        and result.get("header", True) and "permission-mode" in same)
    return result


def audit(roots):
    counts, results, changed = Counter(), {}, Counter()
    for root in roots:
        interactive = any((root / "native/captures" / case).is_dir() for case in ("fresh", "read"))
        left, right = [dict(files(root / role)) for role in ("native", "lingxi")]
        assert left and left.keys() == right.keys()
        for name in left:
            key = f"{root.name}/{name}"
            assert key not in results
            a, b = inventory(left[name]), inventory(right[name])
            rows, other = a["rows"], b["rows"]
            differences = []
            for opcode, i, j, m, n in SequenceMatcher(None, rows, other, autojunk=False).get_opcodes():
                if opcode == "equal":
                    continue
                changed.update(set(rows[i:j] + other[m:n]))
                differences.append({"native_at": i + 1, "native": rows[i:j],
                                    "lingxi_at": m + 1, "lingxi": other[m:n]})
            counts["files"] += 1
            counts["byte_equal"] += a["sha256"] == b["sha256"]
            counts["type_order_equal"] += rows == other
            counts["native_rows"] += len(rows)
            counts["lingxi_rows"] += len(other)
            results[key] = {"native": a, "lingxi": b, "order_edits": differences}
            if interactive:
                metadata = check_interactive_metadata(a, b, name != "fork")
                results[key]["metadata"] = metadata
                counts["interactive"] += 1
                counts["matching_metadata"] += metadata["passed"]
    return {"counts": counts, "changed_types": changed, "files": results}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("roots", nargs="+", type=Path)
    parser.add_argument("--require-raw", action="store_true")
    parser.add_argument("--require-interactive-metadata", action="store_true")
    args = parser.parse_args()
    report = audit(args.roots)
    print(json.dumps(report, indent=2))
    if args.require_interactive_metadata and (
        not report["counts"]["interactive"]
        or report["counts"]["matching_metadata"] != report["counts"]["interactive"]
    ):
        raise SystemExit(1)
    if args.require_raw and report["counts"]["files"] != report["counts"]["byte_equal"]:
        raise SystemExit(1)
