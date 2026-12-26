#!/usr/bin/env python3
"""Synthetic credential broker, invoked through a link in each test's tempdir."""

import json
from pathlib import Path
import sys
import time


client = Path(__file__)
if not client.is_symlink():
    sys.exit("expected an isolated broker symlink")
root = client.parent
if (root / "block-stdin").exists():
    (root / "store-entered").touch()
    time.sleep(60)
    sys.exit("unreleased stdin test")

request = json.load(sys.stdin)
op = request["op"]
account = request["account"]
if op not in ("store", "retrieve", "delete") or account not in ("key", "other"):
    sys.exit("unexpected fixture request")
with (root / "calls").open("a") as calls:
    print(op, file=calls)
if (root / f"{op}-block").exists():
    (root / f"{op}-entered").touch()
    while not (root / f"{op}-release").exists():
        time.sleep(0.005)

state = root / account
reply = {"ok": True, "protocol_version": 1}
if (root / "fail").exists():
    reply.update(ok=False, error_kind="unavailable", error="fixture offline")
elif op == "store":
    state.write_text(request["payload"])
elif op == "delete":
    state.unlink(missing_ok=True)
elif state.exists():
    reply["payload"] = state.read_text()
json.dump(reply, sys.stdout)
