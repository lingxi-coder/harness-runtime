"""Run Read through the CLI permission evaluator against a sandbox-owned file."""
from __future__ import annotations
import argparse
import hashlib
import json
from pathlib import Path

from session_bytes_348 import expected_product_body
from session_cli_321_live import (
    SESSION,
    Loopback,
    dump,
    profile,
    run_process,
    setup_lingxi_account,
    remove_lingxi_account,
)

CASES = {
    "explicit": ["--allowedTools", "Read"],
    "implicit": [],
    "matched": ["--allowedTools", "Read(./marker.txt)"],
    "unmatched": ["--allowedTools", "Read(./somewhere-else)"],
    "deny": ["--disallowedTools", "Read"],
    "deny-before-allow": ["--allowedTools", "Read", "--disallowedTools", "Read(./marker.txt)"],
}


def run_case(engine, binary, root, name, flags):
    profile(root, engine, fixed_identities=True)
    with Loopback(root / "api", root / "work") as api:
        account = None
        if engine == "lingxi":
            account = setup_lingxi_account(binary, root, api)
            if not account["passed"]:
                raise RuntimeError("Fixture setup failed")
        try:
            result, requests = run_process(
                binary,
                engine,
                root,
                api,
                name,
                [*flags, "--session-id", SESSION],
                "SESSION_TOOL_SEED",
                "Read",
                allow_tools=False,
            )
            path = next((root / "config/projects").glob("*/" + SESSION + ".jsonl"))
            transcript = list(map(json.loads, path.read_bytes().splitlines()))
            rows = [r for r in transcript if "sourceToolAssistantUUID" in r]
            frames = [
                r
                for r in map(
                    json.loads, (root / "captures" / name / "stdout.jsonl").read_bytes().splitlines()
                )
                if r.get("type") == "user" and "tool_use_result" in r
            ]
            fields = ["toolResultScreened", "permissionDecision", "toolDenialKind"]
            lines = path.read_bytes().splitlines()
            sdk = (root / "captures" / name / "stdout.jsonl").read_bytes().splitlines()

            def field_bytes(line, key):
                # Parse the value boundary but retain the original bytes, including field order.
                text = line.decode()
                marker = json.dumps(key) + ":"
                start = text.index(marker) + len(marker)
                _, end = json.JSONDecoder().raw_decode(text, start)
                return text[start:end].encode()

            def digest(data):
                return hashlib.sha256(data).hexdigest()

            def compare_frame(line):
                frame = json.loads(line)
                (row,) = [r for r in rows if r["uuid"] == frame["uuid"]]
                assert frame["timestamp"] == row["timestamp"]
                # Bind the two generated values to their actual durable row.
                for key in ("uuid", "timestamp"):
                    match = field_bytes(line, key)
                    assert line.count(match) == 1
                    line = line.replace(match, b'"<' + key.encode() + b'>"')
                return digest(line)

            result_lines = [line for line in lines if "sourceToolAssistantUUID" in json.loads(line)]
            sdk_lines = [
                line
                for line in sdk
                if json.loads(line).get("type") == "user" and "tool_use_result" in json.loads(line)
            ]
            reported = {
                "exit": result["exit_code"],
                "timeout": result["timed_out"],
                "requests": len(requests),
                "tools": [t["name"] for t in requests[0]["body"]["tools"]] if requests else [],
                "permission": [{k: r[k] for k in fields if k in r} for r in rows],
                "sdk_meta": [r.get("tool_result_meta") for r in frames],
                "sdk_frames_bound": [compare_frame(line) for line in sdk_lines],
                "request_bytes": [
                    digest(f.read_bytes()) for f in sorted((root / "api").glob("request-???.json"))
                ],
                "result_bytes": [
                    {
                        k: digest(field_bytes(line, k))
                        for k in ("message", "toolUseResult", *fields)
                        if k in json.loads(line)
                    }
                    for line in result_lines
                ],
                "disclosed": any("SESSION_TOOL_FILE_MARKER_321" in json.dumps(r) for r in requests),
            }
        finally:
            if account:
                cleanup = remove_lingxi_account(binary, root, api, account["account_id"])
                if not cleanup["passed"]:
                    raise RuntimeError("Could not remove fixture account")
    dump(root / "report.json", reported)
    return reported


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--lingxi", type=Path, required=True)
    p.add_argument("--output", type=Path, required=True)
    args = p.parse_args()
    out = args.output.resolve()
    out.mkdir(parents=True)
    native = Path.home() / ".local/share/claude/versions/2.1.348"
    baseline = Path(__file__).resolve().parents[2] / "docs/parity/headless-native-baseline-2.1.348.json"
    assert (
        hashlib.sha256(native.read_bytes()).hexdigest()
        == json.loads(baseline.read_bytes())["binary"]["sha256"]
    )
    results = {}
    for case, flags in CASES.items():
        pair = {}
        for engine, binary in (("native", native), ("lingxi", args.lingxi.resolve())):
            root = out / case / "active"
            r = run_case(engine, binary, root, case, flags)
            pair[engine] = r
            print(engine, case, r, flush=True)
            root.rename(out / case / engine)
        bodies = sorted((out / case / "native/api").glob("request-???.json"))
        expected = [hashlib.sha256(expected_product_body(f.read_bytes(), "print")).hexdigest() for f in bodies]
        pair["raw_equal"] = pair["native"]["request_bytes"] == pair["lingxi"]["request_bytes"]
        pair["product_body_equal"] = expected == pair["lingxi"]["request_bytes"]
        pair["passed"] = ({**pair["native"],"request_bytes":expected} == pair["lingxi"]
                          and not pair["native"]["timeout"])
        for run in pair["native"], pair["lingxi"]:
            count = 1 if case == "deny" else 2
            pair["passed"] &= (
                run["exit"] == 0
                and run["requests"] == len(run["request_bytes"]) == count
                and len(run["sdk_frames_bound"]) == len(run["result_bytes"]) == count - 1
                and run["disclosed"] == (not case.startswith("deny"))
            )
        results[case] = pair
        dump(out / "report.json", results)
    raise SystemExit(0 if all(c["passed"] for c in results.values()) else 1)


if __name__ == "__main__":
    main()
