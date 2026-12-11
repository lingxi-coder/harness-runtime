#!/usr/bin/env python3
"""Replay the shipped Claude Code 2.1.345 goal tools in an isolated terminal."""

import argparse
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import tempfile
import threading
import time

import pexpect

from compact_live_oracle import isolated_env
from goal_345_live_oracle import SHA256, stream_message

NAMES = ("GetGoal", "PauseGoal", "SetGoal")
CONDITION = "Fixture completion requires verified evidence."
FIXTURE = Path(__file__).parents[2] / "crates/tools/ui/tests/fixtures/goal-tools-2.1.345.json"


def tool_message(message, name, arguments, number):
    tool_id = f"toolu_goal_{number:03d}"
    block = {"type": "tool_use", "id": tool_id, "name": name, "input": arguments}
    events = [
        ("message_start", {"message": {**message, "content": [], "stop_reason": None}}),
        ("content_block_start", {"index": 0, "content_block": {**block, "input": {}}}),
        ("content_block_delta", {"index": 0, "delta": {
            "type": "input_json_delta", "partial_json": json.dumps(arguments),
        }}),
        ("content_block_stop", {"index": 0}),
        ("message_delta", {"delta": {"stop_reason": "tool_use", "stop_sequence": None},
                           "usage": {"output_tokens": 5}}),
        ("message_stop", {}),
    ]
    return "".join(
        f"event: {event}\ndata: {json.dumps(dict(payload, type=event))}\n\n"
        for event, payload in events
    ).encode()


def capture(binary, root, scenario):
    deferred = scenario == "deferred"
    replacement = scenario == "replacement"
    manual = scenario == "manual" or replacement
    requests = []
    finished = threading.Event()
    main_requests = 0
    if deferred:
        calls = [("ToolSearch", {"query": "select:GetGoal,PauseGoal,SetGoal", "max_results": 3})]
    elif replacement:
        calls = [("SetGoal", {"condition": "The replacement fixture is verified.", "ask_user": False}),
                 ("GetGoal", {})]
    elif manual:
        calls = [("PauseGoal", {"reason": "Provide the missing fixture evidence."}), ("GetGoal", {})]
    else:
        calls = [
            ("GetGoal", {}),
            ("SetGoal", {"condition": CONDITION, "ask_user": False}),
            ("GetGoal", {}),
            ("PauseGoal", {"reason": "Provide the missing fixture evidence."}),
            ("GetGoal", {}),
        ]

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def do_CONNECT(self):
            self.send_error(403, "Only the loopback oracle is available")

        def do_POST(self):
            nonlocal main_requests
            request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            endpoint = self.path.partition("?")[0]
            if endpoint == "/v1/messages/count_tokens":
                return self.reply(b'{"input_tokens":100}')
            if endpoint != "/v1/messages":
                return self.send_error(403, "Unexpected endpoint")
            requests.append(request)
            main = request["model"] == "claude-sonnet-4-6"
            message = {
                "id": f"msg_goal_tools_{len(requests)}", "type": "message", "role": "assistant",
                "model": request["model"], "stop_reason": "end_turn", "stop_sequence": None,
                "usage": {"input_tokens": 100, "output_tokens": 5},
                "content": [{"type": "text", "text": (
                    "Fixture progress." if main else '{"ok":true,"reason":"Fixture complete."}'
                )}],
            }
            if main:
                main_requests += 1
                if main_requests <= len(calls):
                    assert request.get("stream"), "Interactive tool requests must be streaming"
                    self.reply(tool_message(message, *calls[main_requests - 1], main_requests), True)
                    return
            streaming = request.get("stream", False)
            self.reply(stream_message(message) if streaming else json.dumps(message).encode(), streaming)
            if main:
                finished.set()

        def reply(self, payload, streaming=False):
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream" if streaming else "application/json")
            self.end_headers()
            self.wfile.write(payload)

    root = root.resolve()
    for name in ("config", "work", "tmp"):
        (root / name).mkdir(parents=True)
    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        env = isolated_env(root, f"http://127.0.0.1:{server.server_port}")
        env.update(
            CLAUDE_CODE_GB_DISK_CACHE_WHEN_TELEMETRY_OFF="1", CLAUDE_CODE_DISABLE_AUTO_MEMORY="1",
            ENABLE_TOOL_SEARCH="1" if deferred else "0", GIT_SSH_COMMAND="/usr/bin/false",
            TERM="xterm-256color",
        )
        seeded_at = int(time.time() * 1000)
        flags = {"tengu_propose_goal": True}
        global_config = {
            "hasCompletedOnboarding": True,
            "customApiKeyResponses": {"approved": [env["ANTHROPIC_API_KEY"][-20:]], "rejected": []},
            "projects": {str(root / "work"): {"hasTrustDialogAccepted": True,
                          "hasCompletedProjectOnboarding": True, "projectOnboardingSeenCount": 1}},
            "cachedFeatureFlags": flags, "cachedFeatureFlagsAt": seeded_at,
            "cachedGrowthBookFeatures": flags, "cachedGrowthBookFeaturesAt": seeded_at,
        }
        (root / "config/.claude.json").write_text(json.dumps(global_config))
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        terminal = pexpect.spawn(str(binary), [
            "--permission-mode", "default", "--model", "claude-sonnet-4-6",
            "--setting-sources", "", "--strict-mcp-config", "--mcp-config", '{"mcpServers":{}}',
            "--", f"/goal {CONDITION}" if manual else f"Set a goal with this exact condition: {CONDITION}",
        ], cwd=str(root / "work"), env=env, dimensions=(32, 112))
        approved = None
        try:
            terminal_output = bytearray()
            deadline = time.monotonic() + 30
            while not finished.is_set() and time.monotonic() < deadline:
                try:
                    terminal_output.extend(terminal.read_nonblocking(65536, timeout=0.25))
                except pexpect.TIMEOUT:
                    pass
                except pexpect.EOF:
                    break
            assert finished.is_set(), f"Native tool replay stopped after {main_requests} model requests"
            if replacement:
                waiting = b"esc to dismiss without setting it"
                if waiting not in terminal_output:
                    terminal.expect_exact(waiting, timeout=10)
                # Let the last repaint settle after the prior goal finishes.
                time.sleep(0.3)
                # The prompt defaults to declining. Ctrl-N selects approval.
                terminal.send(b"\x0e")
                try:
                    terminal.read_nonblocking(65536, timeout=0.5)
                except pexpect.TIMEOUT:
                    pass
                finished.clear()
                terminal.send(b"\r")
                deadline = time.monotonic() + 10
                while not finished.is_set() and time.monotonic() < deadline:
                    try:
                        terminal.read_nonblocking(65536, timeout=0.25)
                    except pexpect.TIMEOUT:
                        pass
                assert finished.is_set(), "Goal approval did not start a model request"
                approved = [row for row in requests if row["model"] == "claude-sonnet-4-6"][-1]["messages"][-1]
        finally:
            terminal.terminate(force=True)
            terminal.close()
            server.shutdown()
            thread.join(timeout=2)

    main = [request for request in requests if request["model"] == "claude-sonnet-4-6"]
    definitions = [tool for tool in main[-1]["tools"] if tool["name"] in NAMES]
    assert tuple(tool["name"] for tool in definitions) == NAMES
    results = {}
    for message in main[-1]["messages"]:
        blocks = message["content"]
        for block in blocks if isinstance(blocks, list) else []:
            if block["type"] != "tool_result" or not block["tool_use_id"].startswith("toolu_goal_"):
                continue
            content = block["content"]
            if isinstance(content, str):
                # Request assembly appends environment, context, or budget reminders
                # after the tool's exact model-facing result.
                content = content.partition("\n\n<system-reminder>")[0]
            results[block["tool_use_id"]] = {"content": content, "is_error": block.get("is_error", False)}
    assert len(results) == len(calls)
    return definitions, list(results.values()), approved


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, nargs="?",
                        default=Path.home() / ".local/share/claude/versions/2.1.345")
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    with binary.open("rb") as stream:
        digest = hashlib.sha256()
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    assert digest.hexdigest() == SHA256, "Expected the pinned macOS arm64 Claude Code 2.1.345"
    with tempfile.TemporaryDirectory(prefix="goal-345-tools-") as tmp:
        definitions, results, _ = capture(binary, Path(tmp) / "ordinary", "ordinary")
        deferred, search, _ = capture(binary, Path(tmp) / "deferred", "deferred")
        _, paused, _ = capture(binary, Path(tmp) / "manual", "manual")
        _, replacement, approved = capture(binary, Path(tmp) / "replacement", "replacement")
    assert json.dumps([dict(tool, defer_loading=True) for tool in definitions]) == json.dumps(deferred)
    output = json.dumps({"reference_sha256": SHA256, "definitions": definitions,
                         "results": results, "search": search, "paused": paused, "replacement": replacement, "approved_kickoff": approved}, ensure_ascii=False, indent=2) + "\n"
    if args.check:
        assert FIXTURE.read_text() == output, "The captured goal tool bytes changed"
        print("Claude Code 2.1.345 goal tool fixture matches")
    else:
        FIXTURE.write_text(output)


if __name__ == "__main__":
    main()
