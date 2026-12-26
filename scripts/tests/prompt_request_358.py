#!/usr/bin/env python3
"""Exercise the public product CLI and inspect the first physical Messages request."""

import argparse
from concurrent.futures import ThreadPoolExecutor
import hashlib
from http.server import ThreadingHTTPServer
import json
from pathlib import Path
import re
import subprocess
import tempfile
import threading

from live_requests_287_oracle import make_handler
from prompt_session_319_fixture import BRANDING, MEMORY_PATH
from prompt_session_358 import DEFAULTS, FIXTURE, HOST_EDIT, MODELS, build, host_body, sha

PRODUCT = dict(BRANDING)["Claude Code"]
ENV_PREFIX = PRODUCT.upper() + "_"
NATIVE_INSTRUCTIONS, HOST_INSTRUCTIONS = next(pair for pair in BRANDING if pair[0].endswith(".md"))
NATIVE_CONFIG = "." + Path(NATIVE_INSTRUCTIONS).stem.lower() + "/"

TOOLS = "Read,Edit,Write,Glob,Grep,Bash,Agent,Skill,TaskCreate,TaskList,TaskUpdate,TaskGet"
# The SDK has no automatic Messages output budget for these request IDs.
# Use the explicit ceiling on the corresponding reference POST.
OUTPUT_BUDGETS = {"claude-sonnet-4-0": 32000, "claude-mythos-5": 64000, "claude-mythos-5-2": 128000}


def capture(cli, model, variant, output):
    mode = variant.removeprefix("read-")
    # The named synthetic account goes through the same CLI account store
    # as a normal request. No host environment or user configuration is read.
    with tempfile.TemporaryDirectory(prefix="prompt-request-") as tmp:
        root = Path(tmp).resolve()
        config, work = root / "config", root / "work"
        config.mkdir()
        work.mkdir()
        requests, refused = [], []
        with ThreadingHTTPServer(("127.0.0.1", 0), make_handler(root, "prompt-body", requests, refused)) as server:
            origin = f"http://127.0.0.1:{server.server_port}"
            env = {
                "PATH": "/usr/bin:/bin", "HOME": str(config), "TMPDIR": str(root),
                "LANG": "C.UTF-8", "TZ": "UTC", "TERM": "dumb",
                ENV_PREFIX + "CONFIG_DIR": str(config), "CLAUDE_CONFIG_DIR": str(config),
                ENV_PREFIX + "API_BASE_URL": origin, ENV_PREFIX + "NATIVE_ANTHROPIC_ENDPOINT": origin,
                "ANTHROPIC_MAX_RETRIES": "0", "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1",
                "DISABLE_TELEMETRY": "1", "DISABLE_AUTOUPDATER": "1", "DO_NOT_TRACK": "1",
                "CLAUDE_CODE_DISABLE_FEATURE_FLAGS": "1", "RUST_MIN_STACK": "33554432",
                ENV_PREFIX + "DISABLE_AUTO_MEMORY": "0" if mode == "on" else "1",
            }
            if model in OUTPUT_BUDGETS:
                env[ENV_PREFIX + "MAX_OUTPUT_TOKENS"] = str(OUTPUT_BUDGETS[model])
            if variant == "all":
                env["ENABLE_TOOL_SEARCH"] = "false"
            output_format = "json" if variant == "batch" else "stream-json"
            args = [
                "--print", "PROMPT_BODY_LOCAL_PROBE", "--output-format", output_format, "--verbose",
                "--model", model, "--setting-sources", "project", "--strict-mcp-config",
                "--no-session-persistence", "--max-turns", "1",
            ]
            if mode in ("on", "off"):
                args.extend(["--disable-slash-commands", "--tools", TOOLS])
            if variant.startswith("read-"):
                args.extend(["--allowedTools", "Read"])
            if variant == "allow-search":
                args.extend(["--allowedTools", "Glob,Grep"])
            if variant == "deny-bash":
                args.extend(["--disallowedTools", "Bash"])
            if variant == "named-default":
                args.extend(["--tools", "default"])
            if variant == "batch":
                args.append("--no-stream")
            loop = threading.Thread(target=server.serve_forever, args=(0.03,), daemon=True)
            loop.start()
            try:
                def run(argv, data=None):
                    result = subprocess.run([str(cli), *argv], input=data or b"", cwd=work, env=env,
                                            capture_output=True, timeout=90)
                    if result.returncode:
                        raise RuntimeError(f"{model}/{variant} exited {result.returncode}: "
                                           f"{result.stderr[-500:]!r} {result.stdout[-500:]!r}")
                run(["provider", "accounts", "add", "anthropic", "--name", "Loopback",
                     "--api-key-stdin"], b"prompt-358-test-dummy")
                run(args)
            finally:
                server.shutdown()
                loop.join()
        messages = [r for r in requests if "count_tokens" not in r["path"]]
        if refused or len(messages) != 1:
            raise ValueError(f"{model}/{variant}: {len(messages)} Messages requests, {len(refused)} refused")
        request = messages[0]
        raw = (root / f"request-{requests.index(request)+1:02}.json").read_bytes()
        if hashlib.sha256(raw).hexdigest() != request["body_sha256"]:
            raise ValueError("request bytes changed during capture")
        directory = output / variant / model
        directory.mkdir(parents=True)
        (directory / "request.json").write_bytes(raw)
        if request["body"]["model"] != model:
            raise ValueError(f"{model} routed to {request['body']['model']}")


def cases():
    for suffix in MODELS:
        for variant in ("off", "on"):
            yield "claude-" + suffix, variant
            if suffix in ("fable-5-2", "mythos-5-2"):
                yield "claude-" + suffix, "read-" + variant
        if suffix == "fable-5-2":
            yield "claude-" + suffix, "read-default"
        if suffix == "sonnet-4-6":
            yield "claude-" + suffix, "allow-search"
            yield "claude-" + suffix, "deny-bash"
        if suffix in DEFAULTS:
            yield "claude-" + suffix, "default"
        if suffix in ("sonnet-4-6", "opus-5-6"):
            yield "claude-" + suffix, "all"
            yield "claude-" + suffix, "named-default"
            yield "claude-" + suffix, "batch"


def request_body(request):
    blocks = request["system"]
    if len(blocks) != 3 or any(block.get("type") != "text" for block in blocks):
        raise ValueError("expected billing, identity and a single text body")
    if not blocks[0]["text"].startswith("x-anthropic-billing-header: "):
        raise ValueError("unexpected billing block")
    compare("role", blocks[1]["text"], f"You are a {PRODUCT} agent, built on {PRODUCT}'s Agent SDK.")
    return blocks[2]["text"]


def host_section(text, actual, start, end, digest):
    """Only replace a host-specific section when its own bytes match the independent lock."""
    head, tail = text.split(start)
    section = actual.split(start)[1]
    if end:
        _, tail = tail.split(end)
        section = section.split(end)[0]
    else:
        tail = ""
    if sha(section) != digest:
        raise ValueError(f"host section after {start!r} changed")
    return head + start + section + end + tail


def host_description(name, text, actual):
    if name == "Read":
        return text.replace(
            "This tool allows Claude Code to read images (eg PNG, JPG, etc). When reading an image file "
            "the contents are presented visually as Claude Code is a multimodal LLM.",
            "This tool reads images (eg PNG, JPG, etc). When reading an image file, "
            "the contents are presented visually to the selected model.",
        )
    if name == "Grep":
        return (text.replace("as a Bash command", "through a registered shell tool")
                .replace("via Bash", "via a registered shell tool")
                .replace("file links in Claude Code.", f"file links in {PRODUCT}."))
    if name in ("Agent", "Bash", "EnterWorktree"):
        text = text.replace(NATIVE_CONFIG, f".{PRODUCT.lower()}/").replace(NATIVE_INSTRUCTIONS, HOST_INSTRUCTIONS)
    if name == "Bash":
        # No platform-specific search wrappers or Monitor in the stock build.
        text = "".join(line for line in text.splitlines(keepends=True)
                       if not line.lstrip().startswith(("- `find`, `grep` and the built-in `rg` each skip ",
                                                       "- Use the Monitor tool to stream events ")))
        text = text.replace(" To wait on a condition, use Monitor with an until-loop, not a long foreground `sleep`.", "")
        return text.replace(
            "  - To poll until a condition is met, use Monitor with an until-loop (e.g. `until <check>; do sleep 2; done`), "
            "not a long foreground `sleep` — you get a notification when the loop exits.",
            "  - If you must poll an external process, use a check command (e.g. `gh run view`) rather than sleeping first.\n"
            "  - If you must sleep, keep the duration short to avoid blocking the user.")
    if name == "Skill":
        return text + ("\nWhen a skill explicitly loads reference topics through `args`, calling it with a topic "
                       "not yet loaded retrieves new material; do not repeat a topic already present.\n")
    if name == "ListAgents":
        # Only local sessions, without a cloud directory or cursor.
        head, tail = text.split("the teammates on your team, ")
        tail = tail.split(". Names are the address: ")[1].split(" A long listing comes in pages:")[0]
        return head + f"other local {PRODUCT} sessions on this machine. Names are the address: " + tail
    if name == "Workflow":
        head, _ = text.split("\n\nBefore writing a script, load the `workflow-authoring` skill")
        marker = "\n\n# Workflow authoring reference"
        # In the CLI the skill is inlined, followed by the 15-agent host guideline.
        return host_section(head + marker, actual, marker, "",
                            "48e13f8555e62b84a639ed6e2a8716465b57c441fc19fdf0d322f0e1a4daa6c2")
    if name == "ScheduleWakeup":
        # This host supports both short and long cache TTLs.
        return host_section(text, actual, "## Picking delaySeconds\n\n", "\n\nThe runtime clamps",
                            "9c55bd93fe7f855fc1780d5970630af65038d3612802bdf98d8d99e685b2c337")
    if name == "CronCreate":
        # Local persistence, no Monitor, host jitter, expiry and result schema.
        text = host_section(text, actual, "## Durability\n\n", "\n\n## Runtime behavior",
                            "e2b585b55e302289c73021cd5c6fda3def17494fcb6b00bcc227d0ec68a2901a")
        return host_section(text, actual, "## Runtime behavior\n\n", "\n\nReturns a job ID",
                            "bd26f0035769c089eda34a5d76f483f0f406fe4dd300eaa29f419a929dc13255")
    if name in ("CronList", "CronDelete"):
        return text.replace(NATIVE_CONFIG + "scheduled_tasks.json", "the branded project session-cron store")
    if name == "ExitWorktree":
        return (text.replace("directory, and its branch too unless a hook made the worktree or git refuses the delete; "
                             "the result says if the branch could not be deleted.", "directory and its branch.")
                .replace(" The tool also refuses while a task may be running in the worktree: wait for the task, "
                         "or ask the user before stopping it, then call the tool again, or use `keep`.", ""))
    if name == "WebFetch":
        return (text.replace("curl via Bash", "curl via a registered shell tool")
                .replace("For GitHub URLs, prefer using the gh CLI via Bash instead (e.g., gh pr view, gh issue view, gh api).",
                         "For GitHub URLs, prefer an authenticated GitHub tool; when available, this can be an MCP "
                         "integration or the gh CLI through a registered shell tool."))
    if name == "WebSearch":
        month, = re.findall(r"The current month is ((?:January|February|March|April|May|June|July|August|September|"
                            r"October|November|December) 20[0-9]{2})", actual)
        return (text.replace("(provided in the conversation below)", month)
                .replace(" URLs. US-only.", " URLs.").replace("Allows Claude to search", "Allows the assistant to search")
                .replace("beyond Claude's knowledge cutoff", "beyond the model's knowledge cutoff")
                .replace("Domain filtering is supported to include or block specific websites",
                         "Domain filtering can include or block specific websites when supported by the provider")
                .replace("Web search is only available in the US", "Unsupported providers or search options return an error"))
    return text


def verify_tools(actual, native, mode):
    required = set(native) - {"DeferredToolPlaceholder"}
    forbidden = {"Monitor"}
    if mode in ("off", "on"):
        forbidden.add("Skill")
    else:
        forbidden.update({"Glob", "Grep"})
        # Wakeup is deferred in this host, checked with deferral disabled.
        if mode == "default":
            required.remove("ScheduleWakeup")
        if mode == "all":
            required.remove("Monitor")
    missing, unexpected = required - actual.keys(), forbidden.intersection(actual)
    if missing or unexpected:
        raise ValueError(f"missing {sorted(missing)}, unexpected {sorted(unexpected)}")
    checked = {}
    for name in sorted(native.keys() & actual.keys()):
        expected = host_description(name, native[name], actual[name])
        length = compare(name, actual[name], expected)
        checked[name] = {"bytes": length, "sha256": sha(actual[name])}
    return checked


def normalized_body(body, memory, suffix):
    directories = MEMORY_PATH.findall(body)
    if len(directories) != int(memory):
        raise ValueError(f"unexpected memory directory count {len(directories)}")
    if directories:
        directory, = directories
        if not Path(directory).is_absolute() or not directory.endswith(suffix) or body.count(directory) != 1:
            raise ValueError("expected a single absolute memory directory with its trailing separator")
        body = body.replace(directory, "<MEMORY_DIR>/")
    return body


def compare(label, actual, expected):
    left, right = actual.encode("utf-8"), expected.encode("utf-8")
    if left != right:
        index = next((i for i, (a, b) in enumerate(zip(left, right)) if a != b), min(len(left), len(right)))
        raise ValueError(f"{label} differs at byte {index} (got {len(left)}, expected {len(right)})")
    return len(left)


def descriptions(request):
    tools = {tool["name"]: tool["description"] for tool in request["tools"]}
    if len(tools) != len(request["tools"]):
        raise ValueError("multiple tools used the same wire name")
    return tools


def verify_request(path, reference, model, variant, row):
    mode = "default" if variant in ("named-default", "batch") else variant.removeprefix("read-")
    native_variant = "default" if mode == "all" else mode
    native = json.loads((reference / mode / model / "request-01.json").read_bytes())
    raw = (path / variant / model / "request.json").read_bytes()
    request = json.loads(raw)
    if request["model"] != native["model"] or request["model"] != model:
        raise ValueError("model changed in transit")
    if model in OUTPUT_BUDGETS and request["max_tokens"] != native["max_tokens"]:
        raise ValueError("explicit Messages budget differs from the reference")
    if (request.get("stream") is True) != (variant != "batch"):
        raise ValueError("wrong provider transport")
    memory = mode == "on"
    original = normalized_body(native["system"][2]["text"], memory, "/memory/")
    expected = host_body(original, model)
    if sha(original) != row[native_variant]["native_sha256"] or sha(expected) != row[native_variant]["host_sha256"]:
        raise ValueError("reference differs from the pinned fixture")
    if HOST_EDIT in expected and not variant.startswith("read-"):
        # With no Read grant the live policy returns Ask. Only omit the
        # exception paragraph, never waive Read just to match the reference.
        paragraph, = [s for s in expected.split("\n\n") if HOST_EDIT in s]
        expected = expected.replace(paragraph + "\n\n", "", 1)
    actual = normalized_body(request_body(request), memory, "/memdir/")
    length = compare("system body", actual, expected)
    identity = row["identity"]
    texts = [block.get("text", "") for message in request["messages"] for block in message["content"]
             if isinstance(block, dict)]
    identities = re.findall(r"^You are powered by the model [^\n]+", "\n".join(texts), re.MULTILINE)
    if identities != [identity]:
        raise ValueError("expected exactly one model announcement")
    return {"model": model, "variant": variant, "body_bytes": length, "body_sha256": sha(actual),
            "request_sha256": hashlib.sha256(raw).hexdigest(),
            "tools": verify_tools(descriptions(request), descriptions(native), mode)}


def verify_all(chosen, args):
    rows = {row["model"]: row for row in json.loads(FIXTURE.read_bytes())["cases"]}
    results, errors, controls = [], [], []
    if build(args.reference, None) != json.loads(FIXTURE.read_bytes()):
        raise ValueError("native captures differ from the pinned fixture")
    for model, mode in chosen:
        try:
            if mode in ("allow-search", "deny-bash"):
                raw = (args.output / mode / model / "request.json").read_bytes()
                request = json.loads(raw)
                tools = descriptions(request)
                if request["model"] != model or not {"Glob", "Grep"} <= tools.keys():
                    raise ValueError("explicit or fallback search tools missing")
                if ("Bash" in tools) != (mode == "allow-search"):
                    raise ValueError("unexpected Bash availability")
                controls.append({"variant": mode, "request_sha256": hashlib.sha256(raw).hexdigest()})
                continue
            results.append(verify_request(args.output, args.reference, model, mode, rows[model]))
        except (ValueError, KeyError, IndexError, OSError) as exc:
            errors.append(f"{model}/{mode}: {exc}")
    if errors:
        raise SystemExit("\n".join(errors))
    report = {"controls": controls, "cases": results, "requests": len(results), "body_bytes": sum(r["body_bytes"] for r in results),
              "tool_descriptions": sum(len(r["tools"]) for r in results)}
    if args.report:
        args.report.write_text(json.dumps(report, indent=2) + "\n")
    print(f"Verified {report['requests']} physical requests, {report['body_bytes']} body bytes, "
          f"{report['tool_descriptions']} tool descriptions and {len(controls)} search controls")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument("--cli", type=Path, help="Capture new requests before checking them")
    parser.add_argument("--reference", type=Path, required=True, help="Output from prompt_session_358.py")
    parser.add_argument("--report", type=Path)
    parser.add_argument("--model", action="append")
    parser.add_argument("--variant", action="append")
    parser.add_argument("--jobs", type=int, default=2)
    args = parser.parse_args()
    chosen = [(model, mode) for model, mode in cases()
              if (not args.model or model in args.model) and (not args.variant or mode in args.variant)]
    if not chosen:
        parser.error("empty request selection")
    if args.cli:
        cli = args.cli.resolve(strict=True)
        with ThreadPoolExecutor(max_workers=args.jobs) as executor:
            tasks = [executor.submit(capture, cli, model, mode, args.output) for model, mode in chosen]
            for task in tasks:
                task.result()
    verify_all(chosen, args)


if __name__ == "__main__":
    main()
