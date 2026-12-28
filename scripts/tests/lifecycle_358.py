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
from prompt_session_358 import SHA256, VERSION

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


REPORT = "Report 🌿\nsecond line"
REMINDER = (
    "<system-reminder>\n<total_tokens>14999890 tokens left</total_tokens>\n</system-reminder>"
)


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


def result_blocks(messages):
    return [
        block
        for message in messages
        if message["role"] == "user" and isinstance(message["content"], list)
        for block in message["content"]
        if block.get("type") == "tool_result"
    ]


def user_texts(message):
    if message["role"] != "user":
        return []
    content = message["content"]
    if isinstance(content, str):
        return [content]
    return [b["text"] for b in content if b.get("type") == "text"]


def respond(body, calls):
    messages = body["messages"]
    # Look at user prompts only. Agent tool input also contains CHILD_PROBE.
    prompts = "\n".join(text for message in messages for text in user_texts(message))
    if "CHILD_PROBE" in prompts and "ROOT_PROBE" not in prompts:
        return [{"type": "text", "text": REPORT}], "end_turn"
    # Token counts, retries and child calls share the HTTP request counter.
    # Only completed parent tool calls advance this scripted sequence.
    index = len(result_blocks(messages)) + 1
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
    digest = hashlib.sha256()
    with binary.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    require(digest.hexdigest() == SHA256, "unexpected reference executable")
    root.mkdir()
    for name in ["work", "tmp", "config"]:
        (root / name).mkdir()
    requests, refused = [], []
    handler = make_handler(
        root,
        "lifecycle",
        requests,
        refused,
        responder=lambda body, _index: respond(body, calls),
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
            json.dumps({"wire-child": {"description": "Probe", "prompt": "Probe", "tools": []}}),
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
                        stdin=subprocess.DEVNULL,
                        stdout=out,
                        check=True,
                        timeout=60,
                    )
        finally:
            server.shutdown()
            thread.join()
    require(not refused, "unexpected request outside the loopback API")
    extract(root, foreground)


def encoded(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":")).encode()


def check_turn(row, index, source):
    require(
        row["type"] == "user"
        and row["turnPosition"] == {"promptIndex": 0, "turnIndex": index}
        and row["promptId"] == row["turnPromptId"]
        and row["promptSource"] == source
        and row["turnOrigin"] == ("sdk" if source == "sdk" else "task_notification"),
        f"unexpected prompt identity or position for turn {index}",
    )


def check_history(parent, child, foreground):
    # Only the scripted tool exchanges are adjacent. Other parent pointers
    # can reference attachments intentionally excluded from the fixtures.
    rows = parent + child
    require(all(r["version"] == VERSION for r in rows), "unexpected version")
    require(len({r["sessionId"] for r in rows}) == 1, "mixed sessions")
    require(len({r["uuid"] for r in rows}) == len(rows), "duplicate row UUID")
    require(all(r["isSidechain"] is False for r in parent), "sidechain in parent")
    require(len(child) == 2 and all(r["isSidechain"] is True for r in child), "child chain")
    turns = [r for r in parent if "turnPosition" in r]
    require(len(turns) == (2 if foreground else 3), "unexpected turn count")
    require(len(parent) == 2 * (len(CALLS) + len(turns)), "unexpected parent row count")
    check_turn(turns[0], 1, "sdk")
    check_turn(turns[-1], len(turns), "sdk")
    require(len({r["promptId"] for r in turns}) == len(turns), "reused prompt ID")
    require(
        turns[0]["message"]["content"] == "ROOT_PROBE"
        and turns[-1]["message"]["content"] == "RESUME_PROBE",
        "wrong session prompts",
    )
    results = []
    for index, (name, data) in enumerate(scenario(foreground), 1):
        assistant, result = parent[2 * index - 1 : 2 * index + 1]
        (call,) = assistant["message"]["content"]
        (block,) = result["message"]["content"]
        require(
            assistant["type"] == "assistant"
            and "toolInputStreamMs" in assistant
            and call["type"] == "tool_use"
            and (call["name"], call["input"]) == (name, data)
            and result["type"] == "user"
            and block["type"] == "tool_result"
            and block["tool_use_id"] == call["id"] == f"toolu_probe_{index}"
            and result["parentUuid"] == result["sourceToolAssistantUUID"] == assistant["uuid"]
            and result["promptId"] == turns[0]["promptId"],
            f"unpaired {name} result at call {index}",
        )
        results.append(result)
    require(results == [r for r in parent if "toolUseResult" in r], "extra tool result")
    for row in parent[2 * len(CALLS) + 1 :: 2]:
        require(
            row["type"] == "assistant"
            and row["message"]["content"] == [{"type": "text", "text": "DONE"}],
            "unexpected final assistant message",
        )
    launch = results[-1]["toolUseResult"]
    require(
        all(r["agentId"] == launch["agentId"] for r in child)
        and child[0]["promptId"] == results[-1]["promptId"]
        and child[0]["message"]["content"] == launch["prompt"] == "CHILD_PROBE"
        and child[1]["attributionAgent"] == "wire-child"
        and child[1]["message"]["content"] == [{"type": "text", "text": REPORT}],
        "child does not belong to the recorded Agent launch",
    )
    if foreground:
        check_handback(results[-1])
    else:
        require(
            launch["isAsync"] is True and launch["status"] == "async_launched",
            "expected async launch",
        )
        check_turn(turns[1], 2, "system")
    return results


def check_handback(row):
    # The stored lengths count JS code units, including both halves of 🌿.
    result = row["toolUseResult"]
    require(
        result["status"] == "completed"
        and result["content"] == [{"type": "text", "text": REPORT}],
        "invalid foreground hand-back",
    )
    (block,) = row["message"]["content"]
    (text,) = block["content"]
    parts = row["toolResultParts"]
    require(
        [p["kind"] for p in parts] == ["note", "wording", "report", "other", "wording"],
        "unexpected report sections",
    )
    data = text["text"].encode("utf-16-le")
    sections = []
    offset = 0
    for part in parts:
        end = offset + 2 * part["length"]
        require(offset <= end <= len(data), "invalid section length")
        sections.append(data[offset:end].decode("utf-16-le"))
        offset = end
    require(
        offset == len(data)
        and sections[0] == ""
        and sections[1].endswith("\n")
        and sections[2] == "  " + REPORT.replace("\n", "\n  ")
        and sections[3] == "\n"
        and sections[4].startswith(f"agentId: {result['agentId']}\n")
        and sections[4].endswith(f"duration_ms: {result['totalDurationMs']}</usage>"),
        "incorrect UTF-16 hand-back boundaries",
    )


def check_notification(note, result, wire, duration):
    origin = note["origin"]
    require(
        note["turnOrigin"] == "task_notification"
        and note["queueSkipAttachments"] is True
        and origin["kind"] == "task-notification"
        and origin["producer"] == "session-task"
        and bool(origin["runId"]),
        "invalid completion provenance",
    )
    body = note["message"]["content"]
    for tag, value in (
        ("task-id", result["toolUseResult"]["agentId"]),
        ("tool-use-id", result["message"]["content"][0]["tool_use_id"]),
        ("status", "completed"),
        ("result", REPORT),
        ("duration_ms", duration),
    ):
        require(
            body.count(f"<{tag}>") == 1 and f"<{tag}>{value}</{tag}>" in body,
            f"unexpected notification {tag}",
        )
    require(
        wire.startswith("<system-reminder>\n[SYSTEM NOTIFICATION - NOT USER INPUT]\n")
        and wire.endswith(f"\n\n{body}\n</system-reminder>")
        and wire.count("<task-notification>") == 1,
        "invalid resumed notification envelope",
    )


def resumed_bytes(results, blocks):
    require(len(results) == len(blocks), "unexpected resumed result count")
    for row, block in zip(results, blocks):
        (original,) = row["message"]["content"]
        content = original["content"]
        if isinstance(content, str):
            expected = content + "\n\n" + REMINDER
        else:
            (text,) = content
            expected = [dict(text, text=text["text"] + "\n"), {"type": "text", "text": REMINDER}]
        require(
            encoded(block) == encoded(dict(original, content=expected)),
            f"changed resumed bytes for {original['tool_use_id']}",
        )
    return [encoded(block) for block in blocks]


def check_request(raw, results, note):
    resumed = json.loads(raw)["messages"]
    blocks = result_blocks(resumed)
    encoded_blocks = resumed_bytes(results, blocks)
    require(all(raw.count(b) == 1 for b in encoded_blocks), "non-exact result in raw request")
    require("RESUME_PROBE" in user_texts(resumed[-1]), "missing resume prompt")
    (wire,) = [
        m["content"] for m in resumed if m["role"] == "user" and "<task-id>" in str(m["content"])
    ]
    duration = int(
        re.search(r"<duration_ms>([0-9]+)</duration_ms>", note["message"]["content"])[1]
    )
    check_notification(note, results[-1], wire, duration)
    require(raw.count(encoded(wire)) == 1, "non-exact notification in raw request")
    return encoded_blocks, {"duration_ms": duration, "wire": wire}


def extract(root, foreground):
    # Keep complete envelope bytes, including generated IDs and timing. Exclude
    # request journals and system snapshots, which contain machine-local context.
    (parent,) = (root / "config/projects").glob("*/*.jsonl")
    (child,) = parent.with_suffix("").glob("subagents/*.jsonl")

    def read_rows(path):
        return [
            (line, row)
            for line in path.read_bytes().splitlines(keepends=True)
            if (row := json.loads(line))["type"] in ("user", "assistant")
        ]

    main_rows, child_rows = read_rows(parent), read_rows(child)
    results = check_history([r for _, r in main_rows], [r for _, r in child_rows], foreground)
    if foreground:
        (result,) = [line for line, row in main_rows if row is results[-1]]
        (root / "foreground_358.jsonl").write_bytes(result)
        return
    (note,) = [r for _, r in main_rows if r.get("turnOrigin") == "task_notification"]
    # count_tokens requests share the capture index but are not model turns.
    calls = json.loads((root / "requests.json").read_bytes())
    index = max(i for i, req in enumerate(calls, 1) if req["path"].split("?")[0] == "/v1/messages")
    raw = (root / f"request-{index:02}.json").read_bytes()
    encoded_blocks, notification = check_request(raw, results, note)
    (root / "resumed_results_358.jsonl").write_bytes(b"".join(b + b"\n" for b in encoded_blocks))
    (root / "lifecycle_358.jsonl").write_bytes(
        b"".join(line for line, _ in main_rows + child_rows)
    )
    (root / "notification_358.json").write_text(
        json.dumps(notification, ensure_ascii=False, indent=2) + "\n"
    )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("root", type=Path)
    parser.add_argument("--foreground", action="store_true")
    args = parser.parse_args()
    capture(args.binary.resolve(), args.root.resolve(), args.foreground)
