# Local Apps, sharing and Agent interfaces

## Availability comes first

Public builds disable Local Apps on Desktop, Web, iOS and Android, including
launch, authoring, marketplace actions, background execution and paired access.
Existing projects, settings and data stay on their host. Switching to Code
or pairing another device cannot enable them. For a shared record tracker,
offer [a cloud table in the conversation](datasets.md) and a Visualize card.

## Internal builds with an enabled Local App host only

The procedures below require an enabled host and the matching controls.
For a how-to question, first identify whether the user needs an installed
copy, source code or access to an existing backend. Users can browse and
open installed apps in Chat. Source development, preview, publication and
recovery require the user's Code session. If asked in Chat, explain how
to switch. In Code, use the available `local-app` skill for authoring.
For inline results use `visualize` when appropriate.

## Publish or update locally

1. Choose the host that should run the app. Desktop supports native processes,
   scripts and services. Mobile uses its supported Mobile Linux runtime.
   Schema 2 supports `static` and `server` entries. The Desktop `native`
   execution target alone cannot publish a standalone native window or tray app.
2. For a new app, open its source Project in Code. For an update, use **Modify**
   on the existing app. Use `LocalApp` with `list` and `read` to identify
   its ID, bound Project and revision. A market copy may restrict modification.
3. Publish the source with `publish`. For updates keep the ID and pass the
   observed `expectedRevision`. On conflict, inspect the newer source and
   reconcile changes before resubmitting.
4. Check the returned revision and open it from Apps. The tool also supports
   `start`, `stop`, `status`, `logs` and `agent_catalog` where exposed. Check
   the **running** revision if the UI still shows old behavior. On Desktop
   use Apps → ••• → **Logs** for the release, grants and process output.

Keep the bound source Project, immutable releases, current run and durable
business data separate. A source export does not back up business data.
Use the host's backup and migration transaction for business schema changes.

## Share a copy

### Market listing

Sign in on the device holding the release and use Code mode. On Desktop
choose Apps → ••• → **Publish to market**, fill in the listing and release
notes, then **Review source and publish**. On iOS or Android choose **Publish
to market** in app details. Review the file list before confirming submission.

A new listing starts hidden. In the publication manager (**Manage publications**
on Desktop), check the release status. After approval choose **Make public**
(上架应用). Share the public detail link with the intended audience. The recipient
installs a compatible copy with their own permissions and data.

### Private source transfer

The **Export source ZIP** entry is available only on iOS and Android.
Make that clear when the device is unspecified or the user is on Desktop.
On the mobile device holding the release, open Apps → app details → **Export
source ZIP**. Save with the file picker. The ZIP contains the release source.
Runtime databases, browser state and grants stay on the original device.

Use a private file transfer such as AirDrop or email. LingXi chat attachments
do not accept ZIP. A recipient-restricted download link can go in a Friends
chat or another appropriate conversation. The recipient opens Code → Apps,
chooses **+ → Import source folder** on iOS or **Import source** on Android,
selects the ZIP and opens the imported app.

## Use the same running app

For your own devices, enable [Remote Control](webrtc.md) on Desktop,
configure the remote app gateway and enable **Allow access from paired
devices** for this app under •••. Pair with the same account. Under the
connected computer open Apps and select the app.

The backend and its records stay on Desktop. A single-use launch ticket is
bound to the viewer. Every opening has a new browser origin, so cookies,
`localStorage` and `IndexedDB` start fresh, even on the same phone. Store
records that must survive reopening in durable backend storage. Team or
friend membership alone grants no access to the running app.

If something is missing, keep the original tab open if possible. Check the
same app on the hosting computer and use its task or Chat history if offered.
A fresh opening cannot recover browser-only data. Closing a remote tab alone
does not cancel a durable task. Revoking that remote session cancels its
Agent requests. Check the host record before submitting anything again.

Desktop uses app windows. Mobile defaults to the system's resolved external
browser and may offer other openers. The choice of browser is independent
of the execution host. Use browser camera and file controls for app UI.
Mobile can host long tasks within OS lifecycle and background limits.
Recommend Desktop for sustained work while preserving the user's host choice.

## Choose the interface

| Caller | Contract |
| --- | --- |
| Agent calling Desktop app operations | App-owned standard MCP via stdio or process-bound Streamable HTTP |
| Agent using actions on a Mobile page | Optional WebMCP through a supported browser and page bridge |
| App requesting host Agent work | Official AG-UI 1.0 profile via `window.localApp.agent` |
| App reading bound data | Native `dataBindings` aliases and `localApp.data`. See [Datasets](datasets.md). |

Desktop app-owned `mcpServers` need `mcp` and `process` capabilities, native
targets and consent for the release. The host manages the `lingxi-local-apps`
MCP connection without editing personal MCP settings. It exposes ordinary
tools, reconnects without replaying calls and removes run-owned connections
on stop or revocation. Rediscover tools after changes. A browser gateway
URL is for opening the app. For independent MCP servers see
[Configuration](configuration.md). Mobile lacks app-owned MCP process
management. Check WebMCP support on the actual page.

## App Agent authorization and recovery

The schema-2 manifest requests `agent` capability and declares `agent.tools`.
Exporting MCP tools does not grant them to the App Agent. On Desktop open
the app's **Agent** button, enable Agent, pick an available model and approve
the requested tools and skills. Updating permissions cancels running tasks.
Closing the app cancels the Agent task unless background completion is
enabled. Mobile permissions are also native. Keep credentials, approvals
and administration outside the page.

| Situation | What to preserve and how to continue |
| --- | --- |
| Create a persistent Chat | Save a UUIDv4 `requestId` and the exact creation options before `chats.create`. For a lost response use `chats.pendingCreations()` and `chats.creationStatus` with the saved options on the same origin and revision. A null result is inconclusive. Only an explicit retry may repeat creation with the original ID and identical options. |
| Continue a Chat | Use the Chat handle ID as `threadId` and a fresh `runId` per turn. Send only the new user Message, with `agent.file(file)` for supported attachments. The host keeps successful history and assets. Choose approved skills per run. |
| Independent recoverable task | Save thread and run IDs before `tasks.start`. Use `tasks.get`, `list`, `events`, `subscribe` or `cancel` under `tasks` for that task. Prefer this flow on Mobile. |
| Page reconnect or native handoff | Preserve pending state. Reopen a Chat with `chats.open(threadId)` or inspect an independent task. Use `createClient({threadId}).connectAgent({runId})` to observe the same run. For an immediate `task_not_found`, retry only the lookup. Check `RUN_FINISHED` and its outcome or `RUN_ERROR`. Never replay work on reload. |

App Agent accepts supported images, PDF and UTF-8 documents. Do not assume
audio, video, remote URLs or main-chat Media grants. Preserve unavailable
Chats and original identifiers. In a multi-user app enforce identity and data
access in the app itself. A thread ID is a conversation identifier.

On macOS Desktop, check `agent_catalog` for `sdk.voice` and inspect
`await window.localApp.agent.voice?.capabilities()` before enabling voice.
Dictation needs both `agent` and `microphone` grants and a user gesture.
Keep the transcript editable before sending. For a disposable text turn on
hosts with `sdk.ask`, use `await localApp.agent.ask(text)`. Readback via
`voice.speak` requires Agent access. Keep text controls available in remote
browsers and when voice fails. Live pronunciation practice uses a dedicated
`MessagePort` to a local speech model via `voice.openRealtime` when supported.
See product `docs/LOCAL_APP_AGENT.md` for capture and cancellation details.

Check Harness `crates/local-app/assets/skill/SKILL.md`,
`crates/tools/ui/src/desktop_local_app.rs` and `crates/runtime/src/app_agent_input.rs`.
For platform details see product
`docs/{LOCAL_APP_AGENT_PROTOCOL,MOBILE_LOCAL_APP_AGENT,LOCAL_APP_REMOTE_ACCESS}.md`
and `apps/electron/src/renderer/components/LocalApps.tsx`.
