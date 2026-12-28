---
name: lingxi-api
description: Help with LingXi (灵犀) Teams, Friends, Bot replies, Datasets, Local Apps, Computer Use (应用控制), Remote Control, MCP, CLI and SDKs. For a new personal Bot use create-bot.
---

# LingXi API guide

Answer in the user's language. For a product question, give the shortest path
from their current screen to the requested result. For an integration, identify
the caller, owning interface and version before giving code.

## Read the matching topic before answering

The bundled guide works offline in Chat and Code. Use `/lingxi-api <topic> [question]`
or pass the question to `Skill` as `args`. Use the attached **Bundled resource**
when it answers the question. If only this menu appears, call `Skill` with
the matching topic ID, for example `{"skill":"lingxi-api","args":"configuration"}`
for MCP setup. These IDs work without a handbook match. Load another topic
only for a missing detail. File-based copies can use the relative links.

| Topic | What it covers |
| --- | --- |
| [overview](references/overview.md) | Which host runs a task, product surfaces, CLI entry |
| [teams](references/teams.md) | Team membership, channels, groups, DMs, sending messages and Bot replies without @ |
| [friends](references/friends.md) | Private chats, username search, requests, links, blocking and sharing a Bot with a friend |
| [bots](references/bots.md) | Personal Bot setup, folders, scope, delegation, sharing and missing replies |
| [datasets](references/datasets.md) | Cloud tables in Bot DMs and channels, approvals, Data permissions, fixed/latest/edit grants and card forms |
| [local-app](references/local-app.md) | Public release limits, preserved data and internal authoring |
| [remote-control](references/webrtc.md) | Pair devices, find a host session or Bot, WebRTC transport (`webrtc` also works) |
| [configuration](references/configuration.md) | Settings layers, permission modes, skills, hooks, plugins and MCP |
| [accounts](references/accounts.md) | Provider sign-in, account selection and execution routes |
| [models](references/models.md) | Model picker, provider profiles, context limits and llm-client |
| [sessions](references/sessions.md) | Chat/Code, resume, handoff, instructions, memory and workspaces |
| [automation](references/automation.md) | Goals, Scheduled, Bot schedules, Cron, Workflow and wakeups |
| [agents](references/agents.md) | Subagents, agent view, `/fork`, `/subtask` and Fusion |
| [devices](references/devices.md) | Computer Use (应用控制), browser and native tools on Android Direct/Play, iOS, Desktop, Web and CLI |
| [media](references/media.md) | Capture, transcription, speech and live assistance |
| [mobile-linux](references/mobile-linux.md) | Mobile shell, Git, guest paths and rootfs |
| [integrations](references/integrations.md) | Rust SDKs, Bridge, FFI and protocol boundaries |
| [troubleshooting](references/troubleshooting.md) | Missing capabilities, errors, logs and version checks |

## Public releases

Keep cloud data in the conversation. For a shared Bot table, approvals or
a Visualize card, read `datasets`. Standalone Dataset management, Local Apps
and local providers are disabled. Do not suggest reopening them through
another client. Existing data is retained.

## Apply the answer to the current host

A handbook link locates a topic. If names or controls differ, follow the
selected build, signed-in role, tool schemas and returned state. Use the host's
resolved paths and selected provider. For source questions, check the app's
pinned dependency revision. Distinguish source findings from live results.

A how-to question needs guidance only. For requested actions, use the tools
and domain skills this session actually offers. A skill grants no access.
Use Friends or Teams for human messages. Coordinator `SendMessage` reaches
agent workers. When work is pending, keep the original task ID and approval
or question open. Check the result before resubmitting anything.
