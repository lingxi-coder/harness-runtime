# Persistent Desktop Bots

A personal Bot keeps its own persona, configuration, workspace, memory, skills,
routines and chats. Distinguish the Bot ID, chat session ID and delegated task
ID. Check Desktop's Bot availability and sandbox status separately. Windows
reports Bots unavailable. A remote viewer uses the selected computer's Bot.

## Set up a personal Bot

For conversational setup, use `create-bot` or `/create-bot` with the desired
role. **Review & create** opens a draft. The owner checks the model, folders
and permissions and chooses **Create Bot**. If the proposal card is unavailable,
use Desktop → Bots → **New Bot** → **Set up manually**. A proposal alone
creates nothing.

| Bot settings | Effect |
| --- | --- |
| General, Persona | Choose the default model for new chats and the Bot's role. Confirm the actual account and model in use when troubleshooting. |
| Skills, Memory | Importing a skill copies it once. The owner's personal skills and memory stay separate. Check what is installed for this Bot. |
| Folders | Bind read or write access and review pending folder requests. The Bot's own settings govern its sessions in a bound folder. |
| Permissions | Set the permission mode, remote access and which other local Bots may delegate to this Bot. The computer's Remote Control switch and device approval also apply. |
| Sandbox | Check whether the host can confine shell commands. A Bot requiring an unavailable sandbox cannot start. File tool limits alone do not confine an unsandboxed shell. |
| Data | Check the current conversation and the tools offered for this task. A personal Bot setting cannot grant access to a shared table. |
| Auto-reply | Set policy, keywords, quiet hours, cooldown, decision thresholds and approval before posting. Publication and conversation controls still apply. |
| Routines, Tasks | Routines run as this Bot. Tasks shows work it received or delegated. Check the task's chat for questions or pending approvals. |

Some builds expose extra tools or session grants. Verify the installed
catalog before suggesting controls for other sessions or Computer use.
Keep the Bot's configuration, credentials and grants with its owner.

## Local Bot router

Use the `bots` MCP tools only when exposed in this session. The names below
take the `mcp__bots__` prefix.

For a needed folder, `request_workspace` takes an absolute `path`, `mode`
(`read` or `write`) and `reason`. Keep the `request_id`. The owner decides
under Folders. Approved access starts on the next turn.

1. For delegation, `list_bots` shows `accepts_tasks_from_you`. Pass `bot`
   and `goal` to `delegate_task`. Optional `inputs` are copied from the
   sender's workspace. Reuse an `idempotency_key` only with identical input.
2. Retain `task_id`. Use `get_task` with optional `wait_seconds` (up to 120).
   `submitted` and `working` are pending. For `input-required` the owner
   responds in the receiving Bot's chat. The recipient uses its own permissions
   and can return a workspace file with `attach_artifact`.
3. Use `cancel_task` for unfinished work. Report the returned state, including
   `canceled` or `rejected`. Only `completed` or `failed` tasks accept a
   `message_bot` follow-up. This restarts work in the same session.

## Sharing and team access

- **My own device** — enable Remote Control and Bot remote access on the
  computer, then connect from the approved viewer. See [Remote Control](webrtc.md).
- **One friend** — in the friend chat on the hosting Desktop, open **Shared
  Bots** → **Share a Bot with** the friend. Load the Bot, review the published
  role, examples, selected resources and daily quotas. Use **Review publication**
  and **Confirm publication**. Only share the intended resources. The maintainer
  runs the Bot, pays the model cost and can read its conversations.
- **A team** — for an ordinary member use **Bot chats** → + to find usable
  Bots. With management access open **Team members & settings** →
  **Manage team** → **Bots**. Check the maintainer, availability, limits and audience
  (**All current and future members** or selected memberships). Choose
  **Message Bot** if allowed. This directory does not expose the **Publish a
  Desktop Bot** wizard. Do not promise a new team publication from this screen.
- **Service or copy** — a hosted Bot service has its own audience. A Bot Market
  installation gives the recipient a separate Bot using their own resources.

**Stop sharing** blocks new requests and keeps history. A team Bot's
**Hand over…** offer sends the published role and shared files. The recipient
has seven days to **Take over** on their own Desktop with a local Bot and model
account. Until acceptance the original maintainer remains responsible and
can withdraw the offer. Handing over team ownership leaves Bot ownership alone.

In a group or channel, shared Bot delegation requires compatible published
rules on both Bots, participation in the same chat and the requester's access
to the recipient. A Bot's written @mention cannot delegate. Check the task
card and any waiting child task. For missing replies, see [Teams](teams.md)
for offline behavior and Decision switches. If triage has no verdict, a Bot
DM proceeds while an unaddressed group message stays quiet. Check UTC quotas
and replies awaiting approval. For a cloud table in a shared Bot DM the requester
owns and confirms it. In a channel the team owns it and its owner approves
each table. Bot edits need the requester's confirmation. The maintainer's
**Bot Dataset permission**, where available for a task plan, cannot approve
these operations. See [Datasets](datasets.md).

Check Desktop `apps/electron/src/renderer/components/BotDetail.tsx`,
`apps/electron/src/main/bots/{service,routerTools,workspaceRequests}.ts`,
`apps/electron/src/main/teams/replyTriage.ts` and
`packages/teams/{BotDirectory,TeamSettingsPage,BotHandover,FriendBotsPanel}.tsx`.
