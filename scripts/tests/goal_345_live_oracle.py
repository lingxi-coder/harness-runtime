#!/usr/bin/env python3
"""Capture Goal command and model payloads from the shipped 2.1.345 CLI."""

import argparse
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import subprocess
import tempfile
import threading

from compact_live_oracle import isolated_env

SHA256 = "5aa4a299fe6fc9d03003c1e98684b2f27ccb9ebf0f29fd0467e98eacd5ab737c"
FIXTURE = Path(__file__).parents[2] / "crates/command-api/tests/fixtures/goal_2_1_345_live.json"


def stream_message(message):
    """Return the SSE equivalent of a one-text-block Messages response."""
    block = message["content"][0]
    events = [
        ("message_start", {"message": {**message, "content": [], "stop_reason": None}}),
        ("content_block_start", {"index": 0, "content_block": {"type": "text", "text": ""}}),
        ("content_block_delta", {"index": 0, "delta": {"type": "text_delta", "text": block["text"]}}),
        ("content_block_stop", {"index": 0}),
        ("message_delta", {"delta": {"stop_reason": "end_turn", "stop_sequence": None},
                           "usage": {"output_tokens": 5}}),
        ("message_stop", {}),
    ]
    return "".join(
        f"event: {event}\ndata: {json.dumps(dict(payload, type=event))}\n\n"
        for event, payload in events
    ).encode()


def local_frames(rows):
    """Keep field order and remove only values specific to this execution."""
    output = []
    for row in rows:
        if row.get("subtype") == "init":
            continue
        for key in ("session_id", "uuid", "timestamp", "written_at", "duration_ms"):
            if key in row:
                row[key] = f"<{key}>"
        if row.get("message", {}).get("model") == "<synthetic>":
            row["message"]["id"] = "<message_id>"
        output.append(json.dumps(row, ensure_ascii=False, separators=(",", ":")))
    return output


def run_probe(binary, root):
    requests = []
    verdicts = iter([{"ok": False, "reason": "First reason.\nSecond reason."},
                     {"ok": True, "reason": "Fixture verified."}])

    class MockAPI(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def do_CONNECT(self):
            self.send_error(403, "Only the loopback oracle is available")

        def do_POST(self):
            request = json.loads(self.rfile.read(int(self.headers.get("Content-Length", "0"))))
            endpoint = self.path.partition("?")[0]
            if endpoint == "/v1/messages/count_tokens":
                return self.reply(b'{"input_tokens":100}')
            if endpoint != "/v1/messages":
                self.send_error(403, "Unexpected endpoint")
                return
            requests.append(request)
            evaluator = "haiku" in request["model"]
            text = json.dumps(next(verdicts)) if evaluator else "Fixture progress."
            message = {
                "id": f"msg_fixture_{len(requests)}", "type": "message", "role": "assistant",
                "model": request["model"], "content": [{"type": "text", "text": text}],
                "stop_reason": "end_turn", "stop_sequence": None,
                "usage": {"input_tokens": 100, "output_tokens": 5},
            }
            if request.get("stream"):
                return self.reply(stream_message(message), "text/event-stream")
            self.reply(json.dumps(message).encode())

        def reply(self, payload, content_type="application/json"):
            self.send_response(200)
            self.send_header("Content-Type", content_type)
            self.end_headers()
            self.wfile.write(payload)

    for directory in ("config", "work", "tmp"):
        (root / directory).mkdir()
    (root / "config/.claude.json").write_text('{"hasCompletedOnboarding":true}')
    with ThreadingHTTPServer(("127.0.0.1", 0), MockAPI) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            env = isolated_env(root, f"http://127.0.0.1:{server.server_port}")
            env.update(CLAUDE_CODE_DISABLE_FEATURE_FLAGS="1", CLAUDE_CODE_DISABLE_AUTO_MEMORY="1")
            base = [
                str(binary), "--bare", "-p", "--model", "claude-sonnet-4-6",
                "--output-format", "stream-json", "--verbose", "--setting-sources", "",
                "--strict-mcp-config", "--mcp-config", '{"mcpServers":{}}', "--tools", "", "--",
            ]

            def invoke(prompt, *options):
                result = subprocess.run(
                    [*base[:-1], *options, "--", prompt], cwd=root / "work", env=env,
                    stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=30, check=True,
                )
                return [json.loads(line) for line in result.stdout.splitlines()]

            cases = {"status": "/goal", "clear": "/goal clear", "clear_alias": "/goal STOP",
                     "too_long": "/goal " + "😀" * 2001}
            local = {name: invoke(prompt) for name, prompt in cases.items()}
            local["disabled"] = invoke("/goal make it work", "--disable-slash-commands")
            outputs = {
                name: next(event["result"] for event in rows if event["type"] == "result")
                for name, rows in local.items()
            }
            assert not requests, "A local-only command unexpectedly queried the model"
            events = invoke("/goal make it work")
            assert len(requests) == 4, "Expected an unmet verdict followed by a met verdict"
            session_id = next(row["session_id"] for row in events if row["type"] == "result")
            attachments = [
                row["attachment"]
                for path in (root / "config").rglob(f"{session_id}.jsonl")
                for row in map(json.loads, path.read_text().splitlines())
                if row.get("attachment", {}).get("type") == "goal_status"
            ]
            assert len(attachments) == 3
            started, not_met, achieved = attachments
            assert started["sentinel"] and not started["met"]
            assert not not_met["met"] and not not_met.get("sentinel")
            assert achieved["met"] and not achieved.get("sentinel")
            achieved["durationMs"] = "<duration_ms>"
            resumed = invoke("/goal", "--resume", session_id)
            outputs["resumed_after_achievement"] = next(
                row["result"] for row in resumed if row["type"] == "result"
            )
            assert len(requests) == 4, "Resumed Goal status unexpectedly queried the model"
            kickoff = [block["text"] for block in requests[0]["messages"][-1]["content"]]
            evaluation = requests[1]["messages"][-1]["content"][-1]["text"]
            feedback = requests[2]["messages"][-1]["content"][-1]["text"]
            arg_prefix, arguments = evaluation.split("\n\nARGUMENTS: ", 1)
            argument_values = json.loads(arguments)
            for key in ("session_id", "transcript_path", "cwd", "prompt_id"):
                arguments = arguments.replace(
                    f'{json.dumps(key)}:{json.dumps(argument_values[key])}',
                    f'{json.dumps(key)}:{json.dumps(f"<{key}>")}',
                )
            return {
                "reference_sha256": SHA256,
                "command_outputs": outputs,
                "local_frames": {name: local_frames(local[name]) for name in ("status", "disabled")},
                "set_notice": next(row["message"]["content"][0]["text"] for row in events
                                   if row.get("local_command_run", {}).get("command") == "goal"),
                "kickoff_blocks": kickoff,
                "evaluator_prompt": arg_prefix,
                "evaluator_system": requests[1]["system"][-1]["text"],
                "evaluator_arguments": arguments,
                "unmet_continuation": feedback,
                "set_attachment": started,
                "unmet_attachment": not_met,
                "achieved_attachment": achieved,
            }
        finally:
            server.shutdown()
            thread.join(timeout=2)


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
    with tempfile.TemporaryDirectory(prefix="goal-345-oracle-") as tmp:
        fixture = run_probe(binary, Path(tmp))
    output = json.dumps(fixture, ensure_ascii=False, indent=2) + "\n"
    if args.check:
        assert FIXTURE.read_text() == output, "The captured Goal payload bytes changed"
        print("Claude Code 2.1.345 Goal fixture matches")
    else:
        FIXTURE.write_text(output)


if __name__ == "__main__":
    main()
