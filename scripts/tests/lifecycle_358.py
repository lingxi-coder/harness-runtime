"""Capture a native task sequence, background agent and cold resume on loopback."""
import argparse
import hashlib
import json
import re
import subprocess
import threading
from http.server import ThreadingHTTPServer
from pathlib import Path

from compact_live_oracle import isolated_env
from live_requests_287_oracle import make_handler
from prompt_session_358 import SHA256

CALLS = [
    ("TaskList", {}),
    ("TaskCreate", {"subject": "检查 🌿", "description": "line 1\nline 2"}),
    ("TaskCreate", {"subject": "Second", "description": "next"}),
    ("TaskUpdate", {"taskId": "2", "addBlockedBy": ["1"], "owner": "abc"}),
    ("TaskList", {}),
    ("TaskGet", {"taskId": "1"}),
    ("TaskGet", {"taskId": "2"}),
    ("TaskUpdate", {"taskId": "1", "status": "completed"}),
    ("TaskList", {}),
    ("TaskGet", {"taskId": "99"}),
    ("TaskUpdate", {"taskId": "99", "status": "completed"}),
    (
        "Agent",
        {
            "description": "Probe",
            "prompt": "CHILD_PROBE",
            "subagent_type": "wire-child",
        },
    ),
]


def respond(body, index, calls):
    if "CHILD_PROBE" in json.dumps(body["messages"]) and "ROOT_PROBE" not in json.dumps(
        body["messages"]
    ):
        return [{"type": "text", "text": "Report 🌿\nsecond line"}], "end_turn"
    if index <= len(calls):
        name, data = calls[index - 1]
        return [
            {
                "type": "tool_use",
                "id": f"toolu_probe_{index}",
                "name": name,
                "input": data,
            }
        ], "tool_use"
    return [{"type": "text", "text": "DONE"}], "end_turn"


def scenario(foreground):
    if not foreground:
        return CALLS
    return CALLS[:-1] + [("Agent", dict(CALLS[-1][1], run_in_background=False))]


def capture(binary, root, foreground):
    calls = scenario(foreground)
    assert hashlib.sha256(binary.read_bytes()).hexdigest() == SHA256
    root.mkdir()
    for name in ["work", "tmp", "config"]:
        (root / name).mkdir()
    requests, refused = [], []
    handler = make_handler(
        root,
        "lifecycle",
        requests,
        refused,
        responder=lambda body, index: respond(body, index, calls),
    )
    with ThreadingHTTPServer(("127.0.0.1", 0), handler) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        env = isolated_env(root, f"http://127.0.0.1:{server.server_port}")
        env.update(
            HOME=str(root),
            CLAUDE_CODE_DISABLE_FEATURE_FLAGS="1",
            CLAUDE_CODE_DISABLE_AUTO_MEMORY="1",
            ENABLE_TOOL_SEARCH="false",
        )
        tools = ",".join(dict.fromkeys(name for name, _ in CALLS))
        command = [
            str(binary),
            "--model",
            "claude-sonnet-4-6",
            "--verbose",
            "--output-format",
            "stream-json",
            "--setting-sources",
            "",
            "--strict-mcp-config",
            "--mcp-config",
            '{"mcpServers":{}}',
            "--disable-slash-commands",
            "--tools",
            tools,
            "--allowedTools",
            tools,
            "--agents",
            json.dumps(
                {"wire-child": {"description": "Probe", "prompt": "Probe", "tools": []}}
            ),
        ]
        try:
            for label, args in [
                ("start", ["-p", "ROOT_PROBE"]),
                ("resume", ["--continue", "-p", "RESUME_PROBE"]),
            ]:
                with (root / (label + ".jsonl")).open("wb") as out:
                    subprocess.run(
                        command + args,
                        cwd=root / "work",
                        env=env,
                        stdout=out,
                        check=True,
                        timeout=60,
                    )
        finally:
            server.shutdown()
            thread.join()
    assert not refused
    extract(root, foreground)


def extract(root, foreground):
    # Keep complete envelope bytes, including generated IDs and timing. Exclude
    # request journals and system snapshots, which contain machine-local context.
    (parent,) = (root / "config/projects").glob("*/*.jsonl")
    (child,) = parent.with_suffix("").glob("subagents/*.jsonl")
    lines = []
    for path in (parent, child):
        for line in path.read_bytes().splitlines(keepends=True):
            row = json.loads(line)
            if row["type"] in ("user", "assistant"):
                assert row["version"] == "2.1.358"
                lines.append(line)
    rows = list(map(json.loads, lines))
    calls = [r["message"]["content"][0] for r in rows if "toolInputStreamMs" in r]
    assert [(c["name"], c["input"]) for c in calls] == scenario(foreground)
    results = [r for r in rows if "toolUseResult" in r]
    assert len(results) == len(CALLS)
    launch = results[-1]["toolUseResult"]
    assert rows[-1]["agentId"] == launch["agentId"]
    if foreground:
        assert launch["status"] == "completed"
        (result,) = [
            line for line in lines if json.loads(line).get("toolUseResult") == launch
        ]
        (root / "foreground_358.jsonl").write_bytes(result)
        return
    assert launch["isAsync"]
    (note,) = [r for r in rows if r.get("turnOrigin") == "task_notification"]
    body = note["message"]["content"]
    duration = int(re.search(r"<duration_ms>([0-9]+)</duration_ms>", body)[1])
    raw = sorted(root.glob("request-*.json"))[-1].read_bytes()
    resumed = json.loads(raw)["messages"]
    blocks = [
        b
        for message in resumed
        if isinstance(message["content"], list)
        for b in message["content"]
        if b.get("type") == "tool_result"
    ]
    assert [b["tool_use_id"] for b in blocks] == [c["id"] for c in calls]
    # Reject any change to key order, escaping or whitespace at extraction.
    encoded = [
        json.dumps(b, ensure_ascii=False, separators=(",", ":")).encode()
        for b in blocks
    ]
    assert all(raw.count(b) == 1 for b in encoded)
    (root / "resumed_results_358.jsonl").write_bytes(
        b"".join(b + b"\n" for b in encoded)
    )
    assert "RESUME_PROBE" in str(resumed[-1])
    (wire,) = [m["content"] for m in resumed if "<task-id>" in str(m)]
    assert body in wire
    assert rows[-4]["turnPosition"]["turnIndex"] == 3
    (root / "lifecycle_358.jsonl").write_bytes(b"".join(lines))
    (root / "notification_358.json").write_text(
        json.dumps(
            {"duration_ms": duration, "wire": wire}, ensure_ascii=False, indent=2
        )
        + "\n"
    )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("root", type=Path)
    parser.add_argument("--foreground", action="store_true")
    args = parser.parse_args()
    capture(args.binary.resolve(), args.root.resolve(), args.foreground)
