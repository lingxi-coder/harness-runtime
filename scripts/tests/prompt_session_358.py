#!/usr/bin/env python3
"""Capture 2.1.358 on loopback and check the complete conversation-body digests."""

import argparse
import hashlib
import json
from pathlib import Path
import re

from prompt_session_319_fixture import BRANDING, MEMORY_PATH, expected_host_body
from prompt_session_319_live_oracle import capture

VERSION = "2.1.358"
# Signed macOS arm64 app bundle executable (not the standalone distribution).
SHA256 = "3d2258f595959d3fc8034b80c91dde095774637dbaddc791b21f5013c35e1763"
FIXTURE = Path(__file__).resolve().parents[2] / "crates/orchestrator/tests/fixtures/prompt_session_2_1_358.json"
MODELS = (
    "3-5-haiku", "3-5-sonnet", "3-7-sonnet", "haiku-4-5", "haiku-5-5",
    "sonnet-4-0", "sonnet-4-5", "sonnet-4-6", "sonnet-5", "sonnet-5-5", "sonnet-5-6",
    "opus-4-5", "opus-4-6", "opus-4-7", "opus-4-8", "opus-5", "opus-5-5", "opus-5-6",
    "fable-5", "fable-5-1", "fable-5-2", "mythos-5", "mythos-5-1", "mythos-5-2",
)
DEFAULTS = ("sonnet-4-6", "sonnet-5-6", "opus-4-8", "opus-5-5", "opus-5-6", "fable-5-2")
FAST_SWITCH = ", and otherwise switches the session to Claude Opus. It can be toggled with /fast."
NATIVE_EDIT = "That no longer holds for files inside the working directory: Edit works there without a prior Read."
HOST_EDIT = ("For ordinary files inside the working directory that this session may read without asking, "
             "Edit works there without a prior Read. This exception does not apply to notebooks or files with Read restrictions.")


def sha(text):
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


def host_body(body, model):
    """Apply only the documented host differences to a native capture."""
    for source, target in BRANDING:
        body = body.replace(source, target)
    body = expected_host_body(body)
    body = body.replace("the Agent tool, workflows, or deep-research", "the Agent tool")
    assert body.count(FAST_SWITCH) == 1
    body = body.replace(FAST_SWITCH, ". It can be toggled with /fast.")
    assert body.count(NATIVE_EDIT) == int(model in {"claude-fable-5-2", "claude-mythos-5-2"})
    body = body.replace(NATIVE_EDIT, HOST_EDIT)
    return body


def check_request(root, model, variant):
    directory = root / variant / model
    report = json.loads((directory / "report.json").read_bytes())
    assert report["passed"] and not report["refused_paths"] and report["requests"] == 1
    assert report["memory_enabled"] == (variant == "on") and not report["child"]
    request = json.loads((directory / "request-01.json").read_bytes())
    assert model == request["model"] == report["model"], "reference rerouted " + model
    blocks = request["system"]
    assert len(blocks) == 3 and all(block["type"] == "text" for block in blocks)
    body = blocks[2]["text"]
    paths = MEMORY_PATH.findall(body)
    if variant == "on":
        assert len(paths) == 1 and paths[0].endswith("/memory/") and body.count(paths[0]) == 1
        body = body.replace(paths[0], "<MEMORY_DIR>/")
    else:
        assert not paths
    original = sha(body)
    body = host_body(body, model)
    messages = "\n".join(
        block.get("text", "") for row in request["messages"] for block in row["content"]
    )
    identities = re.findall(r"^You are powered by the model [^\n]+", messages, re.MULTILINE)
    assert len(identities) == 1 and model in identities[0]
    tools = {tool["name"] for tool in request["tools"]}
    # TaskCreate can be deferred by the default CLI. Only its availability
    # (not the rest of the discovery list) enters the standard system body.
    if "\nTaskCreate\n" in messages:
        tools.add("TaskCreate")
    assert ("Skill" in tools) == (variant == "default")
    assert {"Bash", "Read", "Edit", "Write", "Agent"} <= tools
    assert ("Grep" in tools) == ("Glob" in tools) == (variant != "default")
    if "# Using your tools" in body:
        assert "TaskCreate" in tools
    return identities[0], {"native_sha256": original, "host_sha256": sha(body)}


def tool_cases(root, binary):
    files = []
    catalog = {}
    for model, lean in (("claude-sonnet-4-6", False), ("claude-opus-5-6", True)):
        if binary:
            capture(binary, root / "all", model, 40, False, False, default_tools=True, defer=False)
        def descriptions(variant):
            request = json.loads((root / variant / model / "request-01.json").read_bytes())
            assert request["model"] == model
            return {t["name"]: t["description"] for t in request["tools"]}
        explicit = descriptions("off")
        for tool in ("Read", "Glob", "Grep", "Edit", "Write", "TaskCreate", "TaskGet", "TaskList", "TaskUpdate"):
            files.append({"tool": tool, "lean": lean, "output": explicit[tool]})
        full = descriptions("all")
        default = descriptions("default")
        for name in ("Agent", "Bash", "ListAgents", "ScheduleWakeup", "Skill"):
            assert full[name] == default[name]
        full["ToolSearch"] = default["ToolSearch"]
        catalog[model] = {name: sha(full[name]) for name in (
            "Agent", "Bash", "CronCreate", "CronDelete", "CronList", "EnterWorktree",
            "ExitWorktree", "ListAgents", "Monitor", "ScheduleWakeup", "SendMessage",
            "Skill", "ToolSearch",
        )}
    # Lean with reminder tags instead of system turns.
    catalog["claude-opus-4-8"] = {
        item["name"]: sha(item["description"]) for item in json.loads(
            (root / "default/claude-opus-4-8/request-01.json").read_bytes()
        )["tools"] if item["name"] in ("Agent", "Bash", "Skill", "ToolSearch")
    }
    return {"file_and_task": files, "catalog": catalog}


def build(root, binary):
    if binary:
        if hashlib.sha256(binary.read_bytes()).hexdigest() != SHA256:
            raise ValueError("Unexpected reference executable")
        for variant in ("off", "on", "default", "all"):
            (root / variant).mkdir(parents=True)
    cases = []
    for suffix in MODELS:
        model = "claude-" + suffix
        row = {"model": model}
        variants = ("off", "on", "default") if suffix in DEFAULTS else ("off", "on")
        for variant in variants:
            if binary:
                capture(binary, root / variant, model, 40, variant == "on", False,
                        default_tools=variant == "default")
            identity, digests = check_request(root, model, variant)
            prior = row.setdefault("identity", identity)
            assert prior == identity
            row[variant] = digests
        cases.append(row)
    return {"version": VERSION, "binary_sha256": SHA256, "cases": cases,
            "tools": tool_cases(root, binary)}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("captures", type=Path)
    parser.add_argument("--binary", type=Path, help="Capture fresh requests into an empty directory")
    parser.add_argument("--write", action="store_true", help="Replace the checked-in digest fixture")
    args = parser.parse_args()
    fixture = build(args.captures.resolve(), args.binary.resolve(strict=True) if args.binary else None)
    data = (json.dumps(fixture, ensure_ascii=False, indent=2) + "\n").encode("utf-8")
    if args.write:
        FIXTURE.write_bytes(data)
    elif FIXTURE.read_bytes() != data:
        raise SystemExit("2.1.358 conversation fixture differs")
    print(f"Verified {len(MODELS) * 2 + len(DEFAULTS)} complete 2.1.358 conversation prompts")


if __name__ == "__main__":
    main()
