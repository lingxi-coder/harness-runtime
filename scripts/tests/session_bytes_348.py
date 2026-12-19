#!/usr/bin/env python3
"""Compare the session_cli_321_live.py --reference-version 2.1.348 captures.

Keep raw counts alongside the explicitly projected comparisons. Do not sort
keys, collapse arrays, discard unmatched rows, or rewrite message values.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import re
import uuid
from collections import Counter
from itertools import zip_longest
from pathlib import Path


def encoded(value):
    return json.dumps(value, separators=(",", ":"), ensure_ascii=False).encode()


# Exact role substitutions for controlled fixtures only. No global string,
# header, model, metadata, timestamp or user-content normalization.
ROLES = {
    "interactive": ("You are Claude Code, Anthropic's official CLI for Claude.",
                    "You are LingXi, an agentic command-line coding assistant."),
    "print": ("You are a Claude agent, built on Anthropic's Claude Agent SDK.",
              "You are a LingXi agent, built on LingXi's Agent SDK."),
}
CAVEAT = ("<local-command-caveat>The command below was run directly in Claude Code, "
          "not sent to you as a request, and its output goes straight to the user. "
          "It's recorded here as context for later messages.</local-command-caveat>")
PRODUCT_CAVEAT = CAVEAT.replace("Claude Code", "LingXi")


def expected_product_body(native, role, case=None):
    reference, product = ROLES[role]
    data = json.loads(native)
    assert data["system"][1]["text"] == reference
    source = encoded(reference)
    assert native.count(source) == 1
    expected = native.replace(source, encoded(product), 1)
    if case == "compact-resume":
        block = data["messages"][2]["content"][0]
        assert block == {"type":"text","text": CAVEAT + "\n"}
        source = encoded(block)
        assert expected.count(source) == 1
        expected = expected.replace(source, encoded({**block, "text": PRODUCT_CAVEAT + "\n"}), 1)
    return expected


def difference(left, right):
    if left == right:
        return None
    offset = next(i for i, (a, b) in enumerate(zip_longest(left, right)) if a != b)
    return {
        "offset": offset,
        "native": left[offset : offset + 96].decode(errors="replace"),
        "lingxi": right[offset : offset + 96].decode(errors="replace"),
    }


def execution_root(root):
    # --same-paths archives each finished lane before creating the next.
    seed = next(name for name in ("fresh", "seed", "read") if (root / "captures" / name).is_dir())
    invocation = json.loads((root / "captures" / seed / "invocation.json").read_bytes())
    return Path(invocation["cwd"]).parent


def paths(data, root):
    work = str(root / "work")
    slug = re.sub("[^a-zA-Z0-9]", "-", work)
    return (
        data.replace(slug.encode(), b"-workspace")
        .replace(work.encode(), b"/workspace")
        .replace(str(root / "config").encode(), b"/fixture")
    )


def request_messages(path):
    body = path.read_text()
    # Slice the provider's actual serialized field, not a JSON re-encoding.
    start = body.index('"messages":') + len('"messages":')
    value, end = json.JSONDecoder().raw_decode(body, start)
    assert value == json.loads(body)["messages"]
    return body[start:end].encode()


def files(root):
    if (root / "captures/fresh").is_dir() or (root / "captures/read").is_dir():
        for name, key, case in [
            ("main", "11111111-*", "fresh"),
            ("fork", "55555555-*", "fork"),
            ("tool", "44444444-*", "read"),
        ]:
            if not (root / "captures" / case).is_dir():
                continue
            (file,) = (root / "config/projects").glob("*/" + key + ".jsonl")
            yield name, file
        return
    fork = json.loads((root / "captures/fork/result.json").read_bytes())["session_ids"][-1]
    for name, key in [
        ("main", "11111111-*"),
        ("fork", fork),
        ("tool", "44444444-*"),
        ("array", "66666666-*"),
        ("compact", "33333333-*"),
    ]:
        (file,) = (root / "config/projects").glob("*/" + key + ".jsonl")
        yield name, file


def fixture_rows(native):
    """First native occurrence of each envelope shape, using path-only replacements."""
    seen = set()
    original = execution_root(native)
    for file in sorted((native / "config/projects").glob("*/*.jsonl")):
        for line in file.read_bytes().splitlines(keepends=True):
            row = json.loads(line)
            if "parentUuid" not in row:
                continue
            shape = (tuple(row), row.get("attachment", {}).get("type"))
            if shape not in seen:
                seen.add(shape)
                yield paths(line, original)


def shared_rows(root, *, product):
    ids, counts, generated = {}, Counter(), Counter()
    original = execution_root(root)
    # Label durable rows before following any references. A dangling ID in
    # one boundary must not change the names of every row after it. A copied
    # row still keeps its original identity across a fork.
    transcripts = list(files(root))
    for case, file in transcripts:
        index = 0
        for row in map(json.loads, file.read_bytes().splitlines()):
            if "parentUuid" in row:
                index += 1
                ids.setdefault(row["uuid"], f"<{case}-row-{index}>")
    for case, file in transcripts:
        data = file.read_bytes()
        assert data.endswith(b"\n")
        plan_slug = None
        for line in data.splitlines():
            row = json.loads(line)
            if "parentUuid" not in row:
                counts[row["type"]] += 1
                continue
            # Strictly require original compact serialization, including
            # insertion order, before substituting any dynamic values.
            assert encoded(row) == line
            assert row["sessionId"] == file.stem
            projected = json.loads(paths(line, original))

            # Retain relationships across files, including fork ancestors,
            # request ownership, prompt IDs, and preserved message segments.
            def identity(value, field=None):
                if isinstance(value, list):
                    return [identity(v, field) for v in value]
                if isinstance(value, dict):
                    return {
                        k: v
                        if k in {"message", "attachment", "toolUseResult", "rendered"}
                        else identity(v, k)
                        for k, v in value.items()
                    }
                if isinstance(value, str) and re.fullmatch(r"[a-f0-9-]{36}", value):
                    uuid.UUID(value)
                    if value in {
                        d * 8 + "-" + d * 4 + "-4" + d * 3 + "-8" + d * 3 + "-" + d * 12 for d in "1346"
                    }:
                        return value
                    if value not in ids:
                        kind = "prompt" if field in {"promptId", "turnPromptId"} else field
                        generated[kind] += 1
                        ids[value] = f"<{kind}-{generated[kind]}>"
                    return ids[value]
                return value

            if product:
                for field in (
                    "requestedModelProfile",
                    "modelProfile",
                    "logicalMessageId",
                    "reasoningSelection",
                    "forkedFrom",
                ):
                    projected.pop(field, None)
                if (
                    projected.get("type") == "attachment"
                    and projected.get("isModelContextExcluded") is True
                ):
                    del projected["isModelContextExcluded"]
                usage = projected.get("message", {}).get("usage")
                if isinstance(usage, dict):
                    usage.pop("lingxi_context_usage_prefix", None)
            if (case == "compact" and projected.get("rowSource") == "harness"
                    and projected.get("isMeta") and projected.get("message", {}).get("content")
                    == (PRODUCT_CAVEAT if product else CAVEAT)):
                projected["message"]["content"] = PRODUCT_CAVEAT
            if projected.get("subtype") == "turn_duration":
                assert isinstance(projected["durationMs"], int) and projected["durationMs"] >= 0
                projected["durationMs"] = 0
            for key in ("sentAtMs", "toolInputStreamMs"):
                if key in projected:
                    assert isinstance(projected[key], int) and projected[key] >= 0
                    projected[key] = 0
            assert re.fullmatch(r"\d\d\d\d-\d\d-\d\dT\d\d:\d\d:\d\d\.\d\d\dZ", projected["timestamp"])
            projected["timestamp"] = "<time>"
            if "compactMetadata" in projected and "durationMs" in projected["compactMetadata"]:
                projected["compactMetadata"]["durationMs"] = 0
            # Compare the first publication and every later use. Only the
            # randomly chosen filename stem varies between independent hosts.
            if "slug" in projected:
                slug = projected["slug"]
                assert re.fullmatch(r"[A-Za-z0-9_-]+", slug)
                if plan_slug is None:
                    plan_slug = slug
                assert slug == plan_slug
                projected["slug"] = "<plan-slug>"
            yield case, line, encoded(identity(projected))
    yield "sidecars", b"", dict(counts)


def compare(native, product):
    left_root, right_root = execution_root(native), execution_root(product)
    report = {"same_execution_paths": left_root == right_root}
    for lane, root in (("native", native), ("lingxi", product)):
        receipt = json.loads((root.parent / "report.json").read_bytes())
        assert receipt["version"] == "2.1.348"
        baseline = Path(__file__).resolve().parents[2] / "docs/parity/headless-native-baseline-2.1.348.json"
        assert receipt["native_sha256"] == json.loads(baseline.read_bytes())["binary"]["sha256"]
        assert json.loads((root / "report.json").read_bytes())["passed"]
        report[lane + "_sha256"] = receipt["binary_hashes"][lane]
        report[lane + "_files"] = {
            case: hashlib.sha256(file.read_bytes()).hexdigest() for case, file in files(root)
        }
    requests = []
    for case in (
        "seed",
        "resume-uuid",
        "continue",
        "fork",
        "resume-file",
        "resume-name",
        "resume-at",
        "tool-seed",
        "tool-resume",
        "array-seed",
        "array-resume",
        "compact-stream",
        "compact-resume",
    ):
        left, right = (
            sorted((root / "captures" / case).glob("request-*.json")) for root in (native, product)
        )
        left = [p for p in left if p.stem[-3:].isdigit()]
        right = [p for p in right if p.stem[-3:].isdigit()]
        assert left and [p.name for p in left] == [p.name for p in right], case
        for a, b in zip(left, right):
            x, y = request_messages(a), request_messages(b)
            raw_a, raw_b = a.read_bytes(), b.read_bytes()
            requests.append(
                {
                    "case": case,
                    "request": a.name,
                    "native_body_sha256": hashlib.sha256(raw_a).hexdigest(),
                    "lingxi_body_sha256": hashlib.sha256(raw_b).hexdigest(),
                    "native_sha256": hashlib.sha256(x).hexdigest(),
                    "lingxi_sha256": hashlib.sha256(y).hexdigest(),
                    "raw_equal": x == y,
                    "whole_body_equal": raw_a == raw_b,
                    "product_body_equal": expected_product_body(raw_a, "print", case) == raw_b,
                    "product_difference": difference(expected_product_body(raw_a, "print", case),raw_b),
                    "difference_after_paths": difference(paths(x, left_root), paths(y, right_root)),
                }
            )
    report["messages"] = requests
    by_lane = []
    for lane, root in (("native", native), ("lingxi", product)):
        rows = list(shared_rows(root, product=lane == "lingxi"))
        report[lane + "_other_records"] = rows.pop()[2]
        by_lane.append(rows)
    report["transcripts"] = {}
    for case in ("main", "fork", "tool", "array", "compact"):
        left, right = [[r for r in rows if r[0] == case] for rows in by_lane]
        assert left and right, case
        details = []
        for i, (a, b) in enumerate(zip_longest(left, right)):
            a, b = a or (case, b"", b""), b or (case, b"", b"")
            details.append({"row": i + 1, "raw_equal": a[1] == b[1], "difference": difference(a[2], b[2])})
        report["transcripts"][case] = details
    report["full_transcript_equal"] = {
        name: path.read_bytes() == dict(files(product))[name].read_bytes() for name, path in files(native)
    }
    all_rows = [row for group in report["transcripts"].values() for row in group]
    report["summary"] = {
        "message_arrays": len(requests),
        "raw_messages_equal": sum(row["raw_equal"] for row in requests),
        "whole_bodies_equal": sum(row["whole_body_equal"] for row in requests),
        "product_bodies_equal": sum(row["product_body_equal"] for row in requests),
        "messages_equal_after_paths": sum(not row["difference_after_paths"] for row in requests),
        "chain_rows": len(all_rows),
        "raw_chain_rows_equal": sum(row["raw_equal"] for row in all_rows),
        "shared_rows_equal": sum(not row["difference"] for row in all_rows),
        "whole_files_equal": sum(report["full_transcript_equal"].values()),
    }
    return report


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("native", type=Path)
    parser.add_argument("lingxi", type=Path, nargs="?")
    parser.add_argument("--require-product-bodies", action="store_true")
    parser.add_argument(
        "--require-shared-rows",
        action="store_true",
        help="Fail on any shared JSONL chain-row difference after declared projections.",
    )
    parser.add_argument(
        "--require-raw-bodies",
        action="store_true",
        help="Fail on any byte change in a full provider request body, including metadata.",
    )
    parser.add_argument(
        "--require-raw-messages",
        action="store_true",
        help="Fail if any complete messages field differs, even when only file paths differ.",
    )
    parser.add_argument(
        "--extract-rows",
        action="store_true",
        help="Print native fixture rows for review, keeping all original generated IDs and times.",
    )
    args = parser.parse_args()
    if args.extract_rows:
        import sys

        receipt = json.loads((args.native.resolve().parent / "report.json").read_bytes())
        baseline = Path(__file__).resolve().parents[2] / "docs/parity/headless-native-baseline-2.1.348.json"
        assert receipt["binary_hashes"]["native"] == json.loads(baseline.read_bytes())["binary"]["sha256"]
        sys.stdout.buffer.write(b"".join(fixture_rows(args.native.resolve())))
    elif args.lingxi:
        result = compare(args.native.resolve(), args.lingxi.resolve())
        print(json.dumps(result, indent=2))
        if (
            args.require_shared_rows
            and result["summary"]["shared_rows_equal"] != result["summary"]["chain_rows"]
        ):
            raise SystemExit(1)
        if args.require_product_bodies and any(not row["product_body_equal"] for row in result["messages"]):
            raise SystemExit(1)
        if args.require_raw_bodies and any(not row["whole_body_equal"] for row in result["messages"]):
            raise SystemExit(1)
        if args.require_raw_messages and any(not row["raw_equal"] for row in result["messages"]):
            raise SystemExit(1)
    else:
        parser.error("provide the LingXi capture directory or --extract-rows")
