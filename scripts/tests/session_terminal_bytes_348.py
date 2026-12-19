#!/usr/bin/env python3
"""Compare complete PTY lane captures and report the first different literal byte."""
from __future__ import annotations
import argparse
import hashlib
import json
from itertools import zip_longest
from pathlib import Path

from session_cli_321_live import MODEL
from session_bytes_348 import difference, expected_product_body, files, request_messages, shared_rows
from session_terminal_348 import REFERENCE


def sha(data):
    return hashlib.sha256(data).hexdigest()


def compare(root):
    inputs = [root / role for role in ("native", "lingxi")]
    reports = [json.loads((lane / "report.json").read_bytes()) for lane in inputs]
    assert reports[0]["sha256"] == json.loads(REFERENCE.read_bytes())["binary"]["sha256"]
    assert all(r["passed"] for r in reports)
    cases = [item["case"] for item in reports[0]["outcomes"]]
    assert cases == [item["case"] for item in reports[1]["outcomes"]]
    result = {
        "binaries": {r["engine"]: r["sha256"] for r in reports},
        "cases": cases,
        "requests": [],
        "auxiliary": [],
        "dispatch_order": {},
        "terminal": {},
        "transcripts": {},
    }
    for case in cases:
        paths = [lane / "captures" / case for lane in inputs]
        terminals = [(p / "terminal.raw").read_bytes() for p in paths]
        result["terminal"][case] = {
            "sha256": list(map(sha, terminals)),
            "equal": terminals[0] == terminals[1],
        }
        # Keep the physical arrival order as well. Title requests are
        # concurrent with main turns, so completion can race the main stream.
        actual = [[sha(p.read_bytes()) for p in sorted(path.glob("request-???.json"))] for path in paths]
        result["dispatch_order"][case] = {
            "native": actual[0],
            "lingxi": actual[1],
            "equal": actual[0] == actual[1],
        }
        for group in ("requests", "auxiliary"):
            pair = []
            for path in paths:
                pair.append(
                    [
                        f
                        for f in sorted(path.glob("request-[0-9][0-9][0-9].json"))
                        if (json.loads(f.read_bytes())["model"] == MODEL) == (group == "requests")
                    ]
                )
            if group == "requests":
                assert all(pair)
            for i, (a, b) in enumerate(zip_longest(*pair), 1):
                raw = [p.read_bytes() if p else b"" for p in (a, b)]
                messages = [request_messages(p) if p else b"" for p in (a, b)]
                expected = expected_product_body(raw[0], "interactive") if a else b""
                result[group].append(
                    {
                        "case": case,
                        "ordinal": i,
                        "bodies": list(map(sha, raw)),
                        "raw_equal": raw[0] == raw[1],
                        "product_body_equal": expected == raw[1],
                        "product_difference": difference(expected, raw[1]),
                        "messages_equal": messages[0] == messages[1],
                        "difference": difference(*raw),
                        "message_difference": difference(*messages),
                    }
                )
    lanes = []
    for lane in inputs:
        rows = list(shared_rows(lane, product=lane.name == "lingxi"))
        result[lane.name + "_other_records"] = rows.pop()[2]
        lanes.append(rows)
    for case, _ in files(inputs[0]):
        a, b = [[r for r in lane if r[0] == case] for lane in lanes]
        left, right = [dict(files(root))[case].read_bytes() for root in inputs]
        details = []
        for i, (x, y) in enumerate(zip_longest(a, b), 1):
            x, y = x or (case, b"", b""), y or (case, b"", b"")
            details.append({"row": i, "raw_equal": x[1] == y[1], "difference": difference(x[2], y[2])})
        result["transcripts"][case] = {
            "rows": details,
            "equal": left == right,
            "sha256": [sha(left), sha(right)],
        }
    rows = [row for group in result["transcripts"].values() for row in group["rows"]]
    result["summary"] = {
        "requests": len(result["requests"]),
        "raw_bodies": sum(v["raw_equal"] for v in result["requests"]),
        "raw_messages": sum(v["messages_equal"] for v in result["requests"]),
        "product_bodies": sum(v["product_body_equal"] for v in result["requests"]),
        "product_auxiliary": sum(v["product_body_equal"] for v in result["auxiliary"]),
        "auxiliary": len(result["auxiliary"]),
        "raw_auxiliary": sum(v["raw_equal"] for v in result["auxiliary"]),
        "chain_rows": len(rows),
        "shared_rows": sum(v["difference"] is None for v in rows),
        "raw_rows": sum(v["raw_equal"] for v in rows),
        "raw_files": sum(v["equal"] for v in result["transcripts"].values()),
        "identical_ordered_cases": sum(v["equal"] for v in result["dispatch_order"].values()),
        "raw_terminal": sum(v["equal"] for v in result["terminal"].values()),
    }
    return result


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=Path)
    parser.add_argument("--require-product-bodies", action="store_true")
    parser.add_argument("--require-raw-bodies", action="store_true")
    parser.add_argument("--require-shared-rows", action="store_true")
    args = parser.parse_args()
    data = compare(args.root.resolve())
    print(json.dumps(data, indent=2))
    summary = data["summary"]
    if args.require_product_bodies and (
        summary["requests"] != summary["product_bodies"] or summary["auxiliary"] != summary["product_auxiliary"]
    ):
        raise SystemExit(1)
    if args.require_raw_bodies and (
        summary["requests"] != summary["raw_bodies"] or summary["auxiliary"] != summary["raw_auxiliary"]
    ):
        raise SystemExit(1)
    if args.require_shared_rows and summary["shared_rows"] != summary["chain_rows"]:
        raise SystemExit(1)
