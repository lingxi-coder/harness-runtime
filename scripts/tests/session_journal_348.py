"""Verify the local CLI request journal against the actual HTTP capture."""
from __future__ import annotations
import argparse
import hashlib
import json
from itertools import zip_longest
from pathlib import Path

from session_bytes_348 import CAVEAT, PRODUCT_CAVEAT, ROLES, encoded, difference, expected_product_body, files


def digest(value):
    raw = json.dumps(value, sort_keys=True, ensure_ascii=False, separators=(",", ":")).encode()
    return hashlib.sha256(raw).hexdigest()


def request_hash(body, betas):
    body = {k: v for k, v in body.items() if k not in {"metadata", "stream", "safeguards"}}
    body["system"] = body["system"][1:]
    body["messages"] = [
        {**m, "content": [{"type": "text", "text": m["content"]}]}
        if isinstance(m["content"], str)
        else m
        for m in body["messages"]
    ]
    body["betas"] = betas
    return digest(body)


def journal_messages(body):
    for message in body["messages"]:
        content = message["content"]
        if isinstance(content, str):
            content = [{"type": "text", "text": content}]
        blocks = [{k: v for k, v in block.items() if k != "cache_control"} for block in content]
        yield {**message, "content": blocks}


def message_hashes(body):
    return [digest(message) for message in journal_messages(body)]


def verify_read_schedule(root, *, require_receipt=False):
    """Verify the raw denied-Read rows before any ID or brand projection."""
    capture = root / "captures/read"
    invocation = json.loads((capture / "invocation.json").read_bytes())
    assert "Read(./marker.txt)" in invocation["argv"]
    path = dict(files(root))["tool"]
    raw = path.read_bytes()
    assert raw.endswith(b"\n") and b"SESSION_TOOL_FILE_MARKER_321" not in raw
    lines = raw.splitlines(keepends=True)
    rows = [json.loads(line) for line in lines]

    def positions(kind):
        return [i for i, row in enumerate(rows) if row["type"] == kind]

    shape, = positions("api-request-shape")
    q1, q2, *later = positions("api-request")
    call, answer, *resumed = positions("assistant")
    prompt, denial, *followup = positions("user")
    blobs = positions("api-request-blob")
    assert prompt < shape and shape + 1 == q1 < call
    assert denial == call + 1
    assert rows[call]["requestRef"] == rows[q1]["id"]
    assert rows[answer]["requestRef"] == rows[q2]["id"]
    assert rows[answer]["parentUuid"] == rows[denial]["uuid"]
    assert rows[denial]["sourceToolAssistantUUID"] == rows[denial]["parentUuid"] == rows[call]["uuid"]
    assert encoded(rows[denial]["permissionDecision"]) == encoded({
        "decision": "reject", "source": "config", "reasonType": "rule",
        "ruleSource": "cliArg", "reasonCode": "rule:cliArg",
    })
    read, = rows[call]["message"]["content"]
    assert read["type"] == "tool_use" and read["name"] == "Read"
    assert read["input"] == {"file_path": str(Path(invocation["cwd"]) / "marker.txt")}
    error = "File is in a directory that is denied by your permission settings."
    assert rows[denial]["toolUseResult"] == "Error: " + error
    assert rows[denial]["message"] == {"role": "user", "content": [{
        "type": "tool_result", "content": f"<tool_use_error>{error}</tool_use_error>",
        "is_error": True, "tool_use_id": read["id"],
    }]}

    read_files = sorted(capture.glob("request-???.json"))
    resume_files = sorted((root / "captures/read-resume").glob("request-???.json"))
    assert len(read_files) == 2 and len(resume_files) == len(later) == len(resumed) == len(followup) <= 1
    if later:
        assert answer < followup[0] < later[0] < resumed[0]
        assert rows[resumed[0]]["requestRef"] == rows[later[0]]["id"]
    bodies = [json.loads(p.read_bytes()) for p in read_files + resume_files]
    for index, body in zip([q1, q2] + later, bodies):
        row = rows[index]
        assert row["sessionId"] == path.stem
        assert row["requestDigest"] == request_hash(body, row["params"]["betas"])
        assert row["shapeHash"] == rows[shape]["shapeHash"]
        keep = 1 if index == q2 and not blobs else 0
        assert type(row["keep"]) is int and row["keep"] == keep
        if keep:
            assert row["base"] == rows[q1]["id"]
        else:
            assert "base" not in row
        assert row["tail"] == message_hashes(body)[keep:]
    first, = journal_messages(bodies[0])
    seed, tool, result = journal_messages(bodies[1])
    assert first == seed
    assert tool == {"role": "assistant", "content": [read]}
    assert result == rows[denial]["message"]
    if blobs:
        # When the follow-up request wins the race, the exact missing
        # messages precede it as blobs. The normal rows arrive afterwards.
        assert blobs == [q2 - 2, q2 - 1] and q1 < blobs[0] and q2 < call
        assert denial < answer
        for index, message in zip(blobs, [tool, result]):
            assert lines[index] == encoded({
                "type": "api-request-blob", "sessionId": path.stem,
                "hash": digest(message), "message": message,
            }) + b"\n"
        schedule = "blobs-before-request"
    else:
        assert denial < q2 < answer
        schedule = "committed-prefix"

    inventory, = positions("tools-used")
    assert lines[inventory] == encoded({
        "type": "tools-used", "tools": ["Read"], "sessionId": path.stem,
    }) + b"\n"
    # Discovery can race the prompt. Once the overlapping request starts
    # writing its blobs, no separate inventory may split that record group.
    assert inventory < call
    if blobs:
        assert inventory < q1 or q2 < inventory
    receipt_path = root / "read-receipt.json"
    if require_receipt or receipt_path.exists():
        assert receipt_path.exists(), "Read receipt barrier was not observed"
        receipt = json.loads(receipt_path.read_bytes())
        assert receipt["observed"] is True and receipt["request"] == rows[q1]["id"]
        length = receipt["prefix_bytes"]
        assert sum(map(len, lines[: q1 + 1])) <= length <= sum(map(len, lines[:call]))
        assert hashlib.sha256(raw[:length]).hexdigest() == receipt["prefix_sha256"]
        assert schedule == "committed-prefix"
    return {"schedule": schedule, "receipt_verified": receipt_path.exists(),
            "q1_line": q1 + 1, "read_line": call + 1, "denial_line": denial + 1,
            "q2_line": q2 + 1, "blob_lines": [i + 1 for i in blobs],
            "tools_line": inventory + 1}


def load_lane(root, *, product_identity=False):
    # Validate each journal against its own actual requests before recomputing
    # any expected hash. An opaque digest is never a field we simply drop.
    role = "print" if (root / "captures/seed").is_dir() else "interactive"
    captures = list((root / "captures").glob("*/request-???.json"))
    bodies = [json.loads(p.read_bytes()) for p in captures]
    if product_identity:
        expected = [json.loads(expected_product_body(p.read_bytes(), role, p.parent.name))
                    for p in captures]
        message_map = {}
        for native, product in zip(bodies, expected):
            for a,b in zip(message_hashes(native),message_hashes(product)):
                assert message_map.setdefault(a,b) == b
    result = {}
    for name, path in files(root):
        rows = list(map(json.loads, path.read_bytes().splitlines()))
        keys = {}
        sessions = {}
        for row in rows:
            if row["type"] == "api-request":
                assert row["id"] not in keys
                keys[row["id"]] = f"request-{len(keys)+1}"
        shapes = []
        shape_map = {}
        blobs = []
        order = []
        requests = []
        for row in rows:
            kind = row["type"]
            if kind not in ("api-request", "api-request-shape", "api-request-blob"):
                continue
            order.append(kind)
            assert row["sessionId"] == path.stem
            if kind == "api-request-blob":
                message = row["message"]
                if isinstance(message["content"], str):
                    message = {**message, "content": [{"type": "text", "text": message["content"]}]}
                assert digest(message) == row["hash"]
                if product_identity:
                    if (name == "compact" and message["content"] and
                            message["content"][0] == {"type":"text","text":CAVEAT + "\n"}):
                        message["content"][0]["text"] = PRODUCT_CAVEAT + "\n"
                    row["hash"] = message_map[row["hash"]]
                    assert digest(message) == row["hash"]
                blobs.append(row)
                continue
            assert row["timestamp"]
            row["timestamp"] = "<time>"
            if kind == "api-request-shape":
                assert digest(row["shape"]) == row["shapeHash"]
                if product_identity:
                    old = row["shapeHash"]
                    reference, product = ROLES[role]
                    assert row["shape"]["system"][0]["text"] == reference
                    row["shape"]["system"][0]["text"] = product
                    row["shapeHash"] = shape_map[old] = digest(row["shape"])
                shapes.append(row)
                continue
            if product_identity:
                row["shapeHash"] = shape_map[row["shapeHash"]]
                betas = row["params"]["betas"]
                candidates = {request_hash(product,betas) for native,product in zip(bodies,expected)
                              if request_hash(native,betas) == row["requestDigest"]}
                assert len(candidates) == 1
                row["requestDigest"] = candidates.pop()
                row["tail"] = [message_map[h] for h in row["tail"]]
            assert row["shapeHash"] in {s["shapeHash"] for s in shapes}
            if "base" in row:
                assert row["base"] in sessions
                prefix = sessions[row["base"]][: row["keep"]]
                row["base"] = keys[row["base"]]
            else:
                prefix = []
            assert len(prefix) == row["keep"]
            chain = prefix + row["tail"]
            sessions[row["id"]] = chain
            row["id"] = keys[row["id"]]
            matches = [
                b for b in (expected if product_identity else bodies)
                if request_hash(b, row["params"]["betas"]) == row["requestDigest"]
            ]
            requests.append(
                {
                    "record": row,
                    "matches_body": bool(matches),
                    "matches_chain": any(message_hashes(body) == chain for body in matches),
                }
            )
        refs = [
            row["requestRef"]
            for row in rows
            if row.get("requestRef") and not row.get("requestSessionId")
        ]
        assert all(any(b["hash"] in chain for chain in sessions.values()) for b in blobs)
        result[name] = {
            "expanded": list(sessions.values()),
            "order": order,
            "blobs": blobs,
            "shapes": shapes,
            "requests": requests,
            "references": [keys.get(r) for r in refs],
        }
    return result


def compare(root):
    left, right = [load_lane(root / lane) for lane in ["native", "lingxi"]]
    branded = load_lane(root / "native", product_identity=True)
    assert list(left) == list(right) == list(branded)
    out = {}
    for name, a in left.items():
        b = right[name]
        diffs = []
        for kind in ("order", "blobs", "shapes", "requests", "references", "expanded"):
            for i, (x, y) in enumerate(zip_longest(a[kind], b[kind]), 1):
                if encoded(x) != encoded(y):
                    diffs.append(
                        {"kind": kind, "index": i, "first": difference(encoded(x), encoded(y))}
                    )
        projected = branded[name]
        product_differences = []
        for kind in ("order", "blobs", "shapes", "requests", "references", "expanded"):
            for i,(x,y) in enumerate(zip_longest(projected[kind],b[kind]),1):
                if encoded(x) != encoded(y):
                    product_differences.append({"kind":kind, "index":i,
                                                "first":difference(encoded(x),encoded(y))})
        out[name] = {"differences": diffs,"product_differences":product_differences,
                     "same_reconstructed_history": projected["expanded"] == b["expanded"]}
        for role, side in [("native", a), ("lingxi", b)]:
            out[name][role] = {
                "blobs": len(side["blobs"]),
                "shapes": len(side["shapes"]),
                "requests": len(side["requests"]),
                "body_digests": sum(i["matches_body"] for i in side["requests"]),
                "expanded_chains": sum(i["matches_chain"] for i in side["requests"]),
                "missing_references": side["references"].count(None),
            }
    return out


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=Path)
    parser.add_argument("--product-identity",action="store_true")
    parser.add_argument("--verify-read-schedule", action="store_true",
                        help="Check raw denied Read row order against each lane's own HTTP capture.")
    parser.add_argument("--require-read-receipt", action="store_true",
                        help="Also verify that each lane published Q1 before the Read block.")
    args = parser.parse_args()
    report = compare(args.root.resolve())
    if args.verify_read_schedule or args.require_read_receipt:
        for lane in ("native", "lingxi"):
            report["tool"][lane]["read_schedule"] = verify_read_schedule(
                args.root.resolve() / lane, require_receipt=args.require_read_receipt
            )
    print(json.dumps(report, indent=2))
    if not report or any(
        v["product_differences" if args.product_identity else "differences"]
        or v["lingxi"]["missing_references"]
        or not v["lingxi"]["requests"]
        or any(
            side["requests"] != side["body_digests"] or side["requests"] != side["expanded_chains"]
            for side in (v["native"], v["lingxi"])
        )
        for v in report.values()
    ):
        raise SystemExit(1)
