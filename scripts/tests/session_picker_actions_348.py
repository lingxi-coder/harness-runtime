"""Compare extended startup picker actions in isolated real terminals."""
import argparse
import hashlib
import json
import os
import re
from pathlib import Path

from session_terminal_348 import REFERENCE
from session_ui_321_live import (
    IDS, Loopback, Terminal, dump, remove_lingxi_account, seed, setup_lingxi_account,
)


def run(root, engine, binary):
    root.mkdir()
    seed(root, engine)
    projects = root / "config/projects"
    alpha, beta = [next(projects.glob("*/" + sid + ".jsonl")) for sid in IDS.values()]
    # Current-branch filter must distinguish a real match from an empty list.
    alpha.write_text(alpha.read_text().replace('"gitBranch":""', '"gitBranch":"HEAD"'))
    os.utime(alpha, (1794225600, 1794225600))
    elsewhere = root / "other"
    elsewhere.mkdir()
    sid = "77777777-7777-4777-8777-777777777777"
    extra = projects / re.sub("[^a-zA-Z0-9]", "-", str(elsewhere)) / (sid + ".jsonl")
    extra.parent.mkdir()
    extra.write_text(alpha.read_text().replace(str(root / "work"), str(elsewhere))
                     .replace(IDS["Alpha"], sid).replace("Session321 UI Alpha", "Session321 UI Other"))
    os.utime(extra, (1794225599, 1794225599))
    initial = {p: p.read_bytes() for p in [alpha, beta, extra]}
    facts = {}
    with Loopback(root / "api", root / "work") as api:
        account = None
        if engine == "lingxi":
            account = setup_lingxi_account(binary, root, api)
            assert account["passed"]
        term = None
        try:
            term = Terminal(binary, engine, root, api, 100)

            def press(key, name):
                term.send(key, name)
                term.read(0.9)
                return term.snapshot(name)

            term.read(3)
            main = term.snapshot("initial")
            preview = press(b" ", "preview")
            facts["selected_preview"] = all(x in preview for x in
                ("SESSION_UI_BETA_REQUEST", "SESSION_UI_BETA_ANSWER", "esc to go back"))
            if engine == "lingxi":
                facts["preview_brand"] = "LingXi" in preview and "Claude Code" not in preview
            facts["close_preview"] = "Resume session" in press(b"\x1b", "back")
            all_rows = press(b"\x01", "all")
            facts["show_all_projects"] = "Session321 UI Other" in all_rows and "Session321 UI Other" not in main
            facts["current_project"] = "Session321 UI Other" not in press(b"\x01", "current")
            rows = press(b"\x02", "branch")
            facts["current_branch"] = "Session321 UI Alpha" in rows and "Session321 UI Beta" not in rows
            rows = press(b"\x02", "all-branches")
            facts["all_branches"] = all("Session321 UI " + n in rows for n in IDS)
            if not re.search("[❯>] Session321 UI Beta", rows):
                rows = press(b"\x1b[A", "select-beta")
            assert re.search("[❯>] Session321 UI Beta", rows)
            cancel = press(b"\x12", "rename")
            back = press(b"\x1b", "cancel-rename")
            facts["rename_cancel"] = ("New session name" in cancel and "Resume session" in back
                                      and all(p.read_bytes() == data for p, data in initial.items()))
            press(b"\x12", "rename-again")
            press(b"\x15", "clear")
            term.type("Review notes", "new name")
            term.read(0.4)
            saved = press(b"\r", "saved")
            facts["rename_commit"] = ("Review notes" in saved and beta.read_bytes().startswith(initial[beta])
                                      and any(json.loads(x).get("customTitle") == "Review notes"
                                              for x in beta.read_bytes().splitlines()))
            term.send(b"\x1b", "exit")
            term.read(2)
            facts["only_selected_changed"] = all(p.read_bytes() == initial[p] for p in [alpha, extra])
            facts["no_model_request"] = not api.requests
        finally:
            if term:
                outcome = term.close()
                facts["clean_exit"] = outcome["exit_code"] == 1 and not outcome["forced_cleanup"]
            if account:
                facts["account_removed"] = remove_lingxi_account(binary, root, api, account["account_id"])["passed"]
    return {"facts":facts, "passed":all(facts.values()), "sha256":hashlib.sha256(binary.read_bytes()).hexdigest()}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--lingxi", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()
    root = args.output.resolve()
    root.mkdir(parents=True)
    native = Path.home() / ".local/share/claude/versions/2.1.348"
    assert hashlib.sha256(native.read_bytes()).hexdigest() == json.loads(REFERENCE.read_bytes())["binary"]["sha256"]
    report = {}
    for engine, binary in [("native",native),("lingxi",args.lingxi.resolve())]:
        report[engine] = run(root / engine, engine, binary)
        print(engine, report[engine], flush=True)
        dump(root / "results.json", report)
    raise SystemExit(0 if all(r["passed"] for r in report.values()) else 1)
