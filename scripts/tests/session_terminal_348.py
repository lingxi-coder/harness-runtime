#!/usr/bin/env python3
"""Run the installed macOS reference and LingXi in real PTYs with owned test profiles."""
from __future__ import annotations
import argparse
import hashlib
import json
import os
import time
from pathlib import Path

from session_cli_321_live import (
    FIXTURE_DEVICE_ID,
    FORK_ID,
    MODEL,
    SESSION,
    Loopback,
    dump,
    remove_lingxi_account,
    setup_lingxi_account,
    snapshot_requests,
    snapshot_transcripts,
)
from session_ui_321_live import Terminal, seed

REFERENCE = Path(__file__).resolve().parents[2] / "docs/parity/headless-native-baseline-2.1.348.json"
CASES = [
    ("fresh", ["--session-id", SESSION], ["SESSION_UI_FIRST", "SESSION_UI_SECOND"]),
    ("continue", ["--continue"], ["SESSION_UI_CONTINUE"]),
    ("resume", ["--resume", SESSION], ["SESSION_UI_RESUME"]),
    ("fork", ["--resume", SESSION, "--fork-session", "--session-id", FORK_ID], ["SESSION_UI_FORK"]),
    ("read", ["--session-id", "44444444-4444-4444-8444-444444444444"], ["SESSION_TOOL_SEED"]),
    ("read-resume", ["--resume", "44444444-4444-4444-8444-444444444444"], ["SESSION_UI_READ_AGAIN"]),
]


def exercise(root, engine, binary, api, name, flags, prompts, mode, named, read_access):
    capture = root / "captures" / name
    capture.mkdir()
    args = [
        "--bare",
        "--model",
        MODEL,
        "--system-prompt",
        "You are a deterministic local session fixture.",
        "--setting-sources",
        "",
        "--strict-mcp-config",
        "--mcp-config",
        '{"mcpServers":{}}',
        "--tools",
        "Read" if name.startswith("read") else "",
        *flags,
    ]
    if named and name in ("fresh", "read"):
        args.extend(["--name", "Local session"])
    if mode:
        args.extend(["--permission-mode", mode])
    if name.startswith("read"):
        args.extend(
            {
                "allow": ["--allowedTools", "Read"],
                "implicit": [],
                "deny": ["--disallowedTools", "Read"],
                "deny-path": ["--allowedTools", "Read", "--disallowedTools", "Read(./marker.txt)"],
            }[read_access]
        )
    begin = len(api.requests)
    term = Terminal(binary, engine, root, api, 110, args=args)
    term.child.delaybeforesend = 0.03
    failure = None
    try:
        term.wait_for("❯".encode())
        term.read(0.5)
        term.snapshot("initial")
        for index, prompt in enumerate(prompts):
            start = len(api.requests)
            term.type(prompt, "type " + prompt)
            term.send(b"\r", "submit")
            turns = []
            last = time.monotonic() + 22
            while time.monotonic() < last and term.child.isalive():
                term.read(0.35)
                turns = [r for r in api.requests[start:] if r["body"]["model"] == MODEL]
                if len(turns) >= (2 if name == "read" and read_access != "deny" else 1):
                    term.read(1)
                    break
            screen = term.snapshot(f"turn-{index}")
            if not turns or "MOCK_OK" not in screen:
                raise RuntimeError(f"no completed reply for {prompt}")
            if name == "read":
                exposed = any("SESSION_TOOL_FILE_MARKER_321" in json.dumps(t["body"]) for t in turns)
                if exposed != (read_access in ("allow", "implicit")):
                    raise RuntimeError(f"Read disclosure differs from policy for {read_access}")
        term.type("/exit", "exit")
        term.send(b"\r", "submit exit")
        term.read(3)
    except Exception as exc:
        failure = str(exc)
    finally:
        term.snapshot("final")
        result = term.close()
        for path in [
            *root.glob("*.frame.*"),
            *[
                root / item
                for item in ("events.json", "terminal.raw", "terminal.plain.txt", "invocation.json")
            ],
        ]:
            path.rename(capture / path.name)
    snapshot_requests(api, begin, capture)
    snapshot_transcripts(root, capture)
    result.update(
        case=name,
        failure=failure,
        requests=len(api.requests) - begin,
        passed=failure is None and result["exit_code"] == 0 and not result["forced_cleanup"],
    )
    dump(capture / "result.json", result)
    print(engine, name, result["passed"], result["requests"], failure, flush=True)
    return result


def wait_for_read_receipt(root, body):
    """Observe the first complete request on disk before sending the tool block."""
    import threading
    from session_journal_348 import request_hash

    sid = next(case for case in CASES if case[0] == "read")[1][1]
    deadline = time.monotonic() + 5
    poll = threading.Event()
    while time.monotonic() < deadline:
        for file in (root / "config/projects").glob(f"*/{sid}.jsonl"):
            raw = file.read_bytes()
            for line in raw.split(b"\n")[:-1]:
                if b'"api-request"' not in line:
                    continue
                receipt = json.loads(line)
                if (receipt["type"] == "api-request" and receipt["sessionId"] == sid
                        and request_hash(body, receipt["params"]["betas"]) == receipt["requestDigest"]):
                    dump(root / "read-receipt.json", {
                        "observed": True, "request": receipt["id"],
                        "prefix_bytes": len(raw), "prefix_sha256": hashlib.sha256(raw).hexdigest(),
                    })
                    return
        # Bounded polling for a completed write, never a fixed response delay.
        poll.wait(0.002)
    dump(root / "read-receipt.json", {"observed": False})


def lane(root, engine, binary, cases, mode, named, read_access, *, wait_for_receipt=False):
    root.mkdir()
    seed(root, engine, False, fixed_device=FIXTURE_DEVICE_ID)
    outcomes = []
    with Loopback(root / "api", root / "work") as api:
        if wait_for_receipt:
            api.before_read_block = lambda body: wait_for_read_receipt(root, body)
        account = cleanup = None
        if engine == "lingxi":
            account = setup_lingxi_account(binary, root, api)
            if not account["passed"]:
                raise RuntimeError("disposable account setup failed")
        try:
            for case in cases:
                result = exercise(root, engine, binary, api, *case, mode, named, read_access)
                outcomes.append(result)
                if not result["passed"]:
                    break
        finally:
            if account:
                cleanup = remove_lingxi_account(binary, root, api, account["account_id"])
    result = {
        "engine": engine,
        "sha256": hashlib.sha256(binary.read_bytes()).hexdigest(),
        "outcomes": outcomes,
        "proxy_refusals": api.refused,
        "cleanup": cleanup,
        "passed": all(r["passed"] for r in outcomes) and (not account or cleanup["passed"]),
    }
    if wait_for_receipt:
        receipt = root / "read-receipt.json"
        result["read_receipt"] = json.loads(receipt.read_bytes()) if receipt.exists() else {"observed":False}
        result["passed"] &= result["read_receipt"]["observed"]
    dump(root / "report.json", result)
    return result


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--native", type=Path, default=Path.home() / ".local/share/claude/versions/2.1.348")
    p.add_argument("--lingxi", type=Path, required=True)
    p.add_argument("--output", type=Path, required=True)
    p.add_argument("--mode", default="default")
    p.add_argument("--read-access", choices=("allow", "implicit", "deny", "deny-path"), default="allow")
    p.add_argument(
        "--named", action="store_true", help="Provide session names to both CLIs before startup."
    )
    lanes = p.add_mutually_exclusive_group()
    lanes.add_argument("--cases", nargs="+", choices=[x[0] for x in CASES])
    lanes.add_argument("--provenance", action="store_true",
                       help="Exercise repeated text and Unicode across a cold CLI resume.")
    p.add_argument("--wait-for-read-receipt", action="store_true",
                   help="Release the Read SSE block after the first request appears on disk.")
    args = p.parse_args()
    if (
        hashlib.sha256(args.native.read_bytes()).hexdigest()
        != json.loads(REFERENCE.read_bytes())["binary"]["sha256"]
    ):
        raise SystemExit("Reference digest mismatch")
    if args.wait_for_read_receipt and (args.read_access != "deny-path" or
                                       not args.cases or "read" not in args.cases):
        p.error("--wait-for-read-receipt requires --cases read and --read-access deny-path")
    out = args.output.resolve()
    out.mkdir(parents=True)
    cases = [c for c in CASES if not args.cases or c[0] in args.cases]
    if args.provenance:
        cases = [
            ("fresh", ["--session-id", SESSION], ["hello", "你好世界", "hello"]),
            ("resume", ["--resume", SESSION], ["hello", "hello", "再见", "文档 [id:0]"]),
        ]
    runs = []
    for role, binary in (("native", args.native), ("lingxi", args.lingxi)):
        runs.append(
            lane(out / "active", role, binary.resolve(), cases, args.mode, args.named, args.read_access,
                 wait_for_receipt=args.wait_for_read_receipt)
        )
        (out / "active").rename(out / role)
    dump(out / "report.json", runs)
    raise SystemExit(0 if all(r["passed"] for r in runs) else 1)


if __name__ == "__main__":
    main()
