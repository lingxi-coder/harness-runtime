#!/usr/bin/env python3
"""Verify LSP fixtures against a local Claude Code 2.1.358 executable.

The CLI sees a temporary plugin and a scripted loopback API. The plugin
replies with fixture server data only. The CLI produces the tool output.
"""

from __future__ import annotations

import argparse
import json
import os
import signal
import subprocess
import sys
import tempfile
import threading
from http.server import ThreadingHTTPServer
from pathlib import Path

from compact_live_oracle import dump, isolated_env
from live_requests_287_oracle import make_handler

HERE = Path(__file__).resolve()
FIXTURES = HERE.parents[2] / "crates/tools/lsp/src/lsp_tool/tests/fixtures"


def compact(value):
    return json.dumps(value, separators=(",", ":"), ensure_ascii=False)


def peer(root):
    replies = iter(json.loads((root / "rpc.json").read_text()))
    source = sys.stdin.buffer
    while True:
        header = source.readline()
        if not header:
            return
        size = int(header.split(b":", 1)[1])
        while source.readline() not in (b"", b"\r\n"):
            pass
        raw = source.read(size)
        msg = json.loads(raw)
        if "id" not in msg:
            continue
        method = msg["method"]
        if method == "initialize":
            answer = {
                "result": {
                    "capabilities": {
                        "textDocumentSync": 1,
                        "hoverProvider": True,
                        "definitionProvider": True,
                        "referencesProvider": True,
                        "implementationProvider": True,
                        "documentSymbolProvider": True,
                        "workspaceSymbolProvider": True,
                        "callHierarchyProvider": True,
                    }
                }
            }
        elif method == "shutdown":
            answer = {"result": None}
        else:
            with (root / "observed.jsonl").open("ab") as stream:
                stream.write(raw + b"\n")
            reply = next(replies)
            answer = {k: reply[k] for k in ("result", "error") if k in reply}
        data = compact({"jsonrpc": "2.0", "id": msg["id"], **answer}).encode()
        sys.stdout.buffer.write(f"Content-Length: {len(data)}\r\n\r\n".encode() + data)
        sys.stdout.buffer.flush()


def check_group(binary, name, rows, deferred=False):
    with tempfile.TemporaryDirectory(prefix="lsp-358-") as folder:
        root = Path(folder).resolve()
        for subdir in ("config", "home", "tmp", "work/dir.zz", "probe-lsp"):
            (root / subdir).mkdir(parents=True)
        work = root / "work"
        subprocess.run(
            ["git", "init", "-q"],
            cwd=work,
            check=True,
            env={
                "PATH": os.defpath,
                "HOME": str(root / "home"),
                "GIT_CONFIG_NOSYSTEM": "1",
            },
        )
        (work / ".gitignore").write_text("ignored.zz\n")
        (work / "start.txt").write_text("local fixture\n")
        with (work / "huge.zz").open("wb") as stream:
            stream.truncate(11 * 1024 * 1024 + 4096)
        cases = [
            json.loads(row.replace("file:///PROJECT/", work.as_uri() + "/"))
            for row in rows
        ]
        for case in cases:
            path = case["input"].get("filePath")
            if path and path not in ("missing.zz", "huge.zz", "dir.zz"):
                assert Path(path).name == path
                (work / path).write_text(
                    'export function alpha(): string {\n  return "test";\n}\n'
                )
        # The CLI derives the name of a manifestless plugin from its folder.
        dump(
            root / "probe-lsp/.lsp.json",
            {
                "wire": {
                    "command": sys.executable,
                    "args": [str(HERE), "--peer", str(root)],
                    "extensionToLanguage": {".zz": "zeta"},
                }
            },
        )
        rpcs = [rpc for case in cases for rpc in case["rpcs"]]
        dump(root / "rpc.json", rpcs)
        (root / "observed.jsonl").touch()
        # Plugin discovery may finish after the very first API request.
        calls = [("Read", {"file_path": "start.txt"})]
        if deferred:
            calls.append(("ToolSearch", {"query": "select:LSP"}))
        offset = len(calls)
        calls.extend(("LSP", case["input"]) for case in cases)

        def respond(body, index):
            if index > len(calls):
                return [{"type": "text", "text": "done"}], "end_turn"
            tool, args = calls[index - 1]
            return [
                {
                    "type": "tool_use",
                    "name": tool,
                    "id": f"toolu_case_{index}",
                    "input": args,
                }
            ], "tool_use"

        requests, refused = [], []
        handler = make_handler(root, name, requests, refused, responder=respond)
        with ThreadingHTTPServer(("127.0.0.1", 0), handler) as server:
            thread = threading.Thread(
                target=server.serve_forever, args=(0.05,), daemon=True
            )
            thread.start()
            env = isolated_env(root, f"http://127.0.0.1:{server.server_port}")
            env.update(
                HOME=str(root / "home"),
                CLAUDE_CODE_DISABLE_FEATURE_FLAGS="1",
                CLAUDE_CODE_DISABLE_AUTO_MEMORY="1",
                ENABLE_TOOL_SEARCH=str(deferred).lower(),
            )
            tools = "LSP,Read,ToolSearch" if deferred else "LSP,Read"
            command = [
                str(binary),
                "-p",
                "Local LSP probe",
                "--model",
                "claude-sonnet-4-6",
                "--output-format",
                "stream-json",
                "--verbose",
                "--setting-sources",
                "",
                "--strict-mcp-config",
                "--mcp-config",
                '{"mcpServers":{}}',
                "--no-session-persistence",
                "--plugin-dir",
                str(root / "probe-lsp"),
                "--tools",
                tools,
                "--allowedTools",
                tools,
            ]
            process = subprocess.Popen(
                command,
                cwd=work,
                env=env,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                start_new_session=True,
            )
            try:
                stdout, stderr = process.communicate(timeout=90)
            except subprocess.TimeoutExpired:
                os.killpg(process.pid, signal.SIGKILL)
                process.wait()
                raise
            finally:
                server.shutdown()
                thread.join()
        assert process.returncode == 0 and not refused, (name, stderr[-500:], refused)
        assert len(requests) == len(calls) + 1, name
        schema = "schema.deferred.json" if deferred else "schema.json"
        expected = (FIXTURES / schema).read_bytes().rstrip(b"\n")
        assert expected in (root / f"request-{offset+1:02}.json").read_bytes(), (
            name,
            schema,
        )
        # Compare literal JSON bytes, including field order and escaping.
        observed = (root / "observed.jsonl").read_bytes().splitlines()
        expected_requests = [
            compact(
                {
                    "jsonrpc": "2.0",
                    "id": i,
                    "method": rpc["method"],
                    "params": rpc["params"],
                }
            ).encode()
            for i, rpc in enumerate(rpcs, start=1)
        ]
        assert observed == expected_requests, (name, "RPC")
        results = []
        for line in stdout.splitlines():
            if line.strip():
                row = json.loads(line)
                if row["type"] == "user" and "tool_use_result" in row:
                    results.append((line, row))
        assert len(results) == len(calls), name
        for case, (line, res) in zip(cases, results[offset:]):
            block = res["message"]["content"][0]
            output = case["output"]
            content = case["content"] if "content" in case else output["result"]
            assert block["content"] == content, (case["id"], block["content"], content)
            assert block.get("is_error", False) == isinstance(output, str), case["id"]
            assert b'"content":' + compact(content).encode() in line, case["id"]
            assert b'"tool_use_result":' + compact(output).encode() in line, case["id"]
        print(f"PASS {name} ({len(cases)} cases, {len(rpcs)} requests)", flush=True)
        return len(rpcs)


def main():
    if not __debug__:
        raise SystemExit("Run without -O to enable fixture assertions")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("groups", nargs="*")
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    version = subprocess.check_output([binary, "--version"], env={"PATH": os.defpath})
    assert version.startswith(b"2.1.358 "), version
    groups = {}
    for row in (FIXTURES / "claude-2.1.358.jsonl").read_text().splitlines():
        group = json.loads(row)["id"].rsplit("-", 1)[0]
        groups.setdefault(group, []).append(row)
    names = args.groups or list(groups)
    requests = sum(check_group(binary, name, groups[name]) for name in names)
    check_group(binary, "deferred", groups["multi"][:1], deferred=True)
    print(
        f"Verified {sum(len(groups[n]) for n in names)} cases, {requests} RPCs and both schemas"
    )


if __name__ == "__main__":
    if sys.argv[1:2] == ["--peer"]:
        peer(Path(sys.argv[2]))
    else:
        main()
