#!/usr/bin/env python3
"""Exercise both interactive readers against the other writer in a fresh test profile."""
from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path

import session_terminal_348 as ui
from session_cli_321_live import run_process

READ = next(case for case in ui.CASES if case[0] == "read")
RESUME = next(case for case in ui.CASES if case[0] == "read-resume")
SESSION = READ[1][1]


def observe(root, api, role, binary, case, before):
    begin = len(api.requests)
    status = ui.exercise(root, role, binary, api, *case, "default", True, "allow")
    (path,) = (root / "config/projects").glob("*/" + SESSION + ".jsonl")
    raw = path.read_bytes()
    bodies = [r["body"] for r in api.requests[begin:] if r["body"]["model"] == ui.MODEL]
    history = json.dumps(bodies[-1]["messages"]) if bodies else ""
    report = {
        "host": role,
        "case": case[0],
        "completed": status["passed"],
        "exit": status["exit_code"],
        "requests": len(bodies),
        "prior_bytes_untouched": raw.startswith(before),
        "sha256": hashlib.sha256(raw).hexdigest(),
        "has_read_history": all(
            s in history
            for s in (
                "SESSION_TOOL_SEED",
                "toolu_live_read",
                "SESSION_TOOL_FILE_MARKER_321",
            )
        ),
        "has_resumed_turn": "SESSION_UI_READ_AGAIN" in history,
    }
    return report, raw, path


def run(root, first, bins, header):
    # The directory, profile and transcripts must be created by this test.
    root.mkdir()
    for role in bins:
        ui.seed(root, role, False, fixed_device=ui.FIXTURE_DEVICE_ID)
    info = {"steps": []}
    with ui.Loopback(root / "api", root / "work") as api:
        account = ui.setup_lingxi_account(bins["lingxi"], root, api)
        assert account["passed"]
        try:

            def step(role, case, before=b""):
                result, data, file = observe(root, api, role, bins[role], case, before)
                info["steps"].append(result)
                return data, file

            initial, path = step(first, READ)
            if first == "lingxi":
                header = initial.split(b"\n", 1)[0]
                assert json.loads(header) == {
                    "type": "fixed-session-mode",
                    "sessionId": SESSION,
                    "sessionMode": "code",
                    "instructionEpoch": 0,
                }
                extended, _ = step("native", RESUME, initial)
                if info["steps"][-1]["completed"]:
                    step("lingxi", ("read-back", RESUME[1], ["SESSION_UI_RETURN"]), extended)
            else:
                # Direct adoption of a file with no mode receipt must fail closed.
                unchanged, _ = step("lingxi", RESUME, initial)
                denial = info["steps"].pop()
                reason = (root / "captures/read-resume/terminal.plain.txt").read_bytes()
                info["unmarked"] = denial
                info["guard"] = (
                    unchanged == initial
                    and denial["requests"] == 0
                    and denial["exit"] == 1
                    and b"fixed session mode" in reason
                )
                if info["guard"]:
                    # Keep the selected file completely native in a separate profile.
                    external = root / "external" / path.relative_to(root / "config")
                    external.parent.mkdir(parents=True)
                    path.rename(external)
                    original = root / "original-native.jsonl"
                    original.write_bytes(initial)
                    flags = ["--resume", str(external)]
                    cli = bins["lingxi"]

                    def invoke(name, extra, prompt="SESSION_UI_READ_AGAIN"):
                        return run_process(cli, "lingxi", root, api, name,
                                           flags + extra, prompt, "Read")

                    status, calls = invoke("import-ephemeral", ["--no-session-persistence"])
                    assert status["exit_code"] and not calls and not path.exists()
                    imported, _ = step("lingxi", ("read-import", flags, RESUME[2]))
                    assert json.loads(imported.splitlines()[0]) == json.loads(header)
                    assert external.read_bytes() == initial
                    status, calls = invoke("import-occupied", [])
                    assert status["exit_code"] and not calls and path.read_bytes() == imported
                    continued, _ = step("lingxi", ("read-continued", RESUME[1], ["SESSION_UI_RETURN"]), imported)
                    status, calls = invoke("import-fork", ["--fork-session", "--session-id", ui.FORK_ID])
                    history = json.dumps(calls[-1]["body"]["messages"]) if calls else ""
                    branch = path.with_name(ui.FORK_ID + ".jsonl").read_bytes()
                    assert status["exit_code"] == 0 and len(calls) == 1
                    assert "SESSION_TOOL_FILE_MARKER_321" in history and "SESSION_UI_RETURN" not in history
                    assert json.loads(branch.splitlines()[0])["sessionId"] == ui.FORK_ID
                    assert path.read_bytes() == continued and external.read_bytes() == initial
                    result = lambda data: next(r for r in map(json.loads, data.splitlines())
                                               if r.get("sourceToolAssistantUUID"))
                    keys = ["message","toolUseResult","permissionDecision","toolResultScreened",
                            "sourceToolAssistantUUID","uuid","timestamp"]
                    for data in [imported, continued, branch]:
                        assert all(result(data).get(k) == result(initial).get(k) for k in keys)
                    info["import"] = {
                        "original_sha256": hashlib.sha256(initial).hexdigest(),
                        "after_sha256": hashlib.sha256(external.read_bytes()).hexdigest(),
                        "interactive": True, "resume_by_id": True, "print_fork": True,
                        "refused_occupied": True, "refused_ephemeral": True,
                        "read_fields": keys,
                    }
        finally:
            cleanup = ui.remove_lingxi_account(bins["lingxi"], root, api, account["account_id"])
            info["account_removed"] = cleanup["passed"]
        info["proxy_refusals"] = len(api.refused)
    info["passed"] = (
        info["account_removed"]
        and info.get("guard", True)
        and len(info["steps"]) == 3
        and all(
            step["completed"]
            and step["prior_bytes_untouched"]
            and step["has_read_history"]
            and (i == 0 or step["has_resumed_turn"])
            for i, step in enumerate(info["steps"])
        )
    )
    return info, header


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--native", type=Path, default=Path.home() / ".local/share/claude/versions/2.1.348"
    )
    parser.add_argument("--lingxi", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    out = args.output.resolve()
    out.mkdir(parents=True)
    bins = {"native": args.native.resolve(), "lingxi": args.lingxi.resolve()}
    results = {"binaries": {k: hashlib.sha256(v.read_bytes()).hexdigest() for k, v in bins.items()}}
    if results["binaries"]["native"] != json.loads(ui.REFERENCE.read_bytes())["binary"]["sha256"]:
        raise SystemExit("Reference digest mismatch")
    header = None
    for first in ("lingxi", "native"):
        results[first], header = run(out / first, first, bins, header)
        ui.dump(out / "results.json", results)
    raise SystemExit(0 if all(results[k]["passed"] for k in bins) else 1)


if __name__ == "__main__":
    main()
