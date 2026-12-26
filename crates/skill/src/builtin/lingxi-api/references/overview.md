# Which LingXi host owns the work?

For “what can you do?”, identify the current host and use its visible catalog
or discovery tools. Describe a few relevant actions. For availability, check
the selected service, grant and returned status separately.

| User's goal | Where to start |
| --- | --- |
| Work on code or files | Current session, workspace and folder grants. [Sessions](sessions.md) explains Chat and Code. |
| Create a document or inline visual | `document-authoring` or `visualize` with the actual file, document or `Visualization` tools |
| Install an app with persistent data | Public releases keep existing [Local Apps](local-app.md) disabled. For shared records use [conversation data](datasets.md). |
| Talk to a person | [Friends](friends.md) for private chats, [Teams](teams.md) for groups and channels |
| Keep a personal assistant | [Desktop Bots](bots.md) for persistent workspaces and routines |
| Work with records | [Datasets](datasets.md) for a shared Bot table, permissions and card saves |
| Continue on another device | [Remote Control](webrtc.md) to use the original host, its files and available tools |
| Schedule work or delegate | [Automation](automation.md) for timing and Goals, [Agents](agents.md) for subagents |
| Use a camera or control a device | The selected host's [Media](media.md) or [device tools](devices.md) |
| Connect a model or tool | [Provider accounts](accounts.md) for model access, [Configuration](configuration.md) for MCP and skills |

Desktop hosts the runtime locally. A browser viewing a remote session works
on the selected host. Web Chat has its own capabilities. Teams and Remote
Control use a signed-in LingXi account. Model provider access is separate.

The npm command is `lingxi`. Help and diagnostics also use the executable
name `lingxi-cli`. Use the user's installed version and distribution channel
for build-specific instructions. For host integrations see
[SDK and protocol ownership](integrations.md).
