#!/usr/bin/env python3
"""Audit rendered PTY buffers without discarding raw output or row positions."""
from __future__ import annotations

import argparse
import hashlib
import json
import re
from collections import Counter
from pathlib import Path


def sha(data):
    return hashlib.sha256(data).hexdigest()


def frame(path):
    raw = path.read_bytes()
    info = json.loads(path.with_suffix(".json").read_bytes())
    assert raw == "\n".join(info["lines"]).encode(), path
    assert len(info["lines"]) == info["rows"], path
    return raw, info


def conversation(lines):
    """Include even a partially erased prompt. Never infer text from the API."""
    result = []
    for index, line in enumerate(lines[:-5], 1):
        if line.startswith(("❯", "⏺", "  Read ")):
            result.append((index, line))
        elif re.fullmatch(r"✻ .+ for .+ · done .+", line.rstrip(" ")):
            result.append((index, "<duration>"))
    return result


def compare_frame(paths):
    (x, a), (y, b) = map(frame, paths)
    left, right = a["lines"], b["lines"]
    assert (a["cols"], a["rows"]) == (b["cols"], b["rows"])
    item = {
        "sha256": [sha(x), sha(y)],
        "raw_equal": x == y,
        "different_rows": [i for i, (u, v) in enumerate(zip(left, right), 1) if u != v],
        "terminal_mode": a["terminal_mode"] == b["terminal_mode"],
    }
    if paths[0].name == "final.frame.txt":
        assert x.count(b"\nclaude --resume ") == 1
        item["exit_with_product_command"] = x.replace(b"\nclaude --resume ", b"\nlingxi --resume ", 1) == y
        return item
    for name, i in [("title", -4), ("prompt", -3), ("lower_rule", -2), ("permission", -1)]:
        item[name] = left[i] == right[i]
    item["footer"] = left[-4:] == right[-4:]
    effort = [re.search(r"● (\w+) · /effort *$", rows[-5]) for rows in (left, right)]
    item["effort"] = all(effort) and effort[0].group(1) == effort[1].group(1)
    item["price_visible"] = "$" in right[-5]
    item["auto_notice"] = any(s.startswith("▎ Auto mode") for s in left) == any(
        s.startswith("▎ Auto mode") for s in right)
    before, after = map(conversation, [left, right])
    item["conversation"] = before == after
    item["read"] = [(i, s) for i, s in before if s.startswith("  Read ")]
    if item["read"]:
        item["read_exact"] = item["read"] == [(i, s) for i, s in after if s.startswith("  Read ")]
    item["durations"] = sum(s == "<duration>" for _, s in before)
    if not item["conversation"]:
        item["conversation_diff"] = [before, after]
    return item


def terminal_controls(raw):
    """Compare contiguous control sequences without decoding/reordering CSI commands."""
    start = b"\x1b7\x1b[r\x1b8\x1b[?25h"
    mouse = b"\x1b[?1006h\x1b[?25l"
    restore = b"\x1b[?2031l"
    def split(data):
        first = data.find(start)
        end = data.find(mouse, max(first, 0))
        last = data.rfind(restore)
        return (data[:first] if first >= 0 else None,
                data[first:end + len(mouse)] if 0 <= first < end else None,
                data[last:] if last >= 0 else None)
    (x, a, b), (y, c, d) = map(split, raw)
    return {
        "preamble_equal": x is not None and x == y,
        "startup_controls": a is not None and a.replace(
            b"\x1b]0;Claude Code\x07", b"\x1b]0;LingXi Code\x07", 1) == c,
        "restore_controls": b is not None and b.replace(
            b"\nclaude --resume ", b"\nlingxi --resume ", 1) == d,
        "control_digests": [sha(part) if part is not None else None for part in (x, y, a, c, b, d)],
    }


def audit(roots):
    counts, cases, binaries = Counter(), {}, {}
    for root in roots:
        sides = [root / role for role in ("native", "lingxi")]
        reports = [json.loads((d / "report.json").read_bytes()) for d in sides]
        assert all(r["passed"] for r in reports)
        hashes = {r["engine"]: r["sha256"] for r in reports}
        assert not binaries or binaries == hashes
        binaries = hashes
        names = [[item["case"] for item in report["outcomes"]] for report in reports]
        assert names[0] and names[0] == names[1]
        for case in names[0]:
            dirs = [p / "captures" / case for p in sides]
            paths = [sorted(f.name for f in p.glob("*.frame.txt")) for p in dirs]
            assert paths[0] == paths[1] and {"initial.frame.txt", "final.frame.txt"} <= set(paths[0])
            raw = [(p / "terminal.raw").read_bytes() for p in dirs]
            key = root.name + "/" + case
            assert key not in cases
            item = cases[key] = {
                "pty_sha256": list(map(sha, raw)), "raw_pty_equal": raw[0] == raw[1],
                "diagnostics": b"[turn-diagnostic]" in raw[1], "frames": {},
            }
            item.update(terminal_controls(raw))
            for field in ("preamble_equal", "startup_controls", "restore_controls"):
                counts[field] += item[field]
            counts["pty"] += 1
            counts["raw_pty_equal"] += item["raw_pty_equal"]
            counts["diagnostics"] += item["diagnostics"]
            for name in paths[0]:
                check = compare_frame([p / name for p in dirs])
                item["frames"][name] = check
                counts["frames"] += 1
                counts["active"] += name != "final.frame.txt"
                counts["read_frames"] += bool(check.get("read"))
                counts["duration_rows"] += check.get("durations", 0)
                for field, value in check.items():
                    if isinstance(value, bool):
                        counts[field] += value
    return {"binaries": binaries, "counts": dict(counts), "cases": cases}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("roots", nargs="+", type=Path)
    parser.add_argument("--require-shared-frames", action="store_true")
    args = parser.parse_args()
    result = audit(args.roots)
    print(json.dumps(result, indent=2, ensure_ascii=False))
    summary = result["counts"]
    if args.require_shared_frames and (
        summary["diagnostics"] or summary["exit_with_product_command"] != summary["pty"]
        or summary["terminal_mode"] != summary["frames"]
        or any(summary[k] != summary["active"] for k in ("conversation", "footer", "auto_notice", "effort"))
    ):
        raise SystemExit(1)
