# Diagnose the failed operation

Start with the host, build, operation, exact error and last confirmed state.
If a feature is missing, check the current caller's catalog, mode and policy
before proposing changes.

| Symptom | First check |
| --- | --- |
| Missing skill, MCP server or tool | [Configuration](configuration.md) — scope, launch flags, approval, login, connection and discovery |
| Model request fails | [Accounts](accounts.md) for eligibility and storage. [Models](models.md) for route, input budget and modality. Distinguish a local encoding error from a provider response. |
| Missing or renamed conversation | [Sessions](sessions.md) — UUID, fixed mode, catalog scope and transcript source |
| Bot silent | [Teams](teams.md) for explicit mentions, Decision settings and pending replies. [Bots](bots.md) for availability, delegation, access and quota. |
| Private chat refused | [Friends](friends.md) — check for an accepted friendship |
| Dataset read or edit fails | [Datasets](datasets.md) — current Bot and conversation, pending approval, field scope, access mode and row revision |
| App or Agent interrupted | [Local Apps](local-app.md) — check build availability first. Execution is disabled in public releases |
| Browser or device unavailable | [Devices](devices.md) for backend and approvals, [Media](media.md) for sources, [Mobile Linux](mobile-linux.md) for guest status and mounts |
| Job pending | [Automation](automation.md) — controller, host queue, schedule, run record and unresolved approvals |
| SDK mismatch | [Integrations](integrations.md) — pinned source, features, exported type and actual host registration |

## Evidence and recovery

The CLI's interactive `/doctor` can show version, config home, cwd and
configured versus connected MCP counts. Other hosts can render individual
checks. If the path is unexpected, check `{{config_dir_env}}` in the launch
environment. `/debug` can help interpret logs from a debug-enabled run.
Invoking a prompt cannot retroactively enable logging.

On Desktop check `userData/logs/desktop.jsonl` and the resolved config
home's `projects/<encoded-project>/` when permitted. Match session, task
and tool-use IDs, time and package revision. Read only relevant records.
Redact credentials and opaque provider reasoning. A denied file read calls
for the exact registered root, never blanket access to the config home.
For bundled help, `Skill` with `{"skill":"lingxi-api","args":"configuration"}`
works offline.

An unanswered permission or question means the task is waiting. Preserve
the original interaction. A classifier outage differs from a denial.
Respect a denial's scope. For a disputed confirmation, check the recorded
host answer and corresponding tool-use ID. An assistant-provided answer
field carries no consent. For subagent delivery check the host's handback
receipt. Before repeating a write, verify whether the first one took effect.

Prefer a targeted reversible fix. Avoid clearing data, resetting rootfs,
removing accounts or loosening permissions as generic recovery. Report
what was checked and what still requires a device or live service.
