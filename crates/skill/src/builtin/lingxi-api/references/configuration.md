# Settings, permissions, MCP and skills

## Pick the right store

Use the registered `update-config` skill for settings and hooks when available.
It includes the loader's schema. `/config` opens the resolved Harness user
file. Desktop appearance preferences live separately in `userData/settings.v1.json`.
For provider metadata and credentials see [Accounts](accounts.md). For Bot
grants use the Bot's settings.

| Scope | Default Harness settings |
| --- | --- |
| User | `~/{{config_dir}}/settings.json` |
| Shared project | `<project>/{{config_dir}}/settings.json` |
| Private project | `<project>/{{config_dir}}/settings.local.json` |

Use the [resolved home](sessions.md) for relocated installations. Merge
requested changes with existing settings. On malformed data or concurrent
edits, resolve the conflict before writing. Use hooks for actions triggered
by events. A memory entry alone cannot run a hook.

## Add or diagnose an MCP server

Desktop → Settings → MCP Servers has its own scope selector, separate from
the general settings layer. On Mobile check the scope offered by the native
MCP page. On the CLI, `lingxi mcp add` defaults to local scope and stdio.
For a requested HTTP server, the command shape is
`lingxi mcp add --scope user --transport http NAME URL`. Choose the scope
the user requested.

| CLI scope | Default MCP store |
| --- | --- |
| `local` | `~/{{global_config_file}}` under `projects[<project-key>].mcpServers` |
| `user` | `~/{{global_config_file}}` under top-level `mcpServers` |
| `project` | `<project>/.mcp.json` under `mcpServers` |

MCP definitions live outside `settings.json`. The host can pin a different
global file. Keep credentials out of shared files and preserve managed
and plugin-owned entries. `lingxi mcp add-from-claude-desktop` imports that
app's saved servers on macOS and WSL.

Use `lingxi mcp list` or `lingxi mcp get NAME` where available. Check scope,
project approval, enabled state, authentication (`lingxi mcp login NAME`
for OAuth), connection and finally tools visible to this caller. A saved
server can still be pending approval.

## Skills and launch options

A file skill is a directory with `SKILL.md`. Keep its frontmatter and linked
resources together. Project discovery walks upward from cwd looking for
`{{config_dir}}/skills`. The walk ends at the git root when that root is below the home directory, and at the home directory when there is no such root.
User skills default to `~/{{config_dir}}/skills`. `lingxi plugin init NAME`
scaffolds a skill plugin there. Check loader refresh separately from creation.

Bundled `lingxi-api` topics are compiled into Harness. Call `Skill` with
a topic ID. They need no CLI executable or private directory scan.
Installing a skill does not install dependencies or grant tools.

- `--disable-slash-commands` disables the slash-command and skill registry.
- For automatic discovery, `--bare` and `--safe-mode` both disable settings hooks, plugins, skills, and custom agents.
- `--bare` skips instruction auto-discovery unless `--add-dir` is set.
  MCP discovery remains. Explicit `--plugin-dir` and `--agents` inputs
  can still apply. Managed policy hooks are skipped.
- `--safe-mode` skips instruction files, discovered `.mcp.json` servers
  and those explicit plugin and agent inputs. It still runs managed policy hooks.
  Servers passed via `--mcp-config` remain.

## Desktop Decision

In Settings → Models & services → Decision, add a provider, save it and
check which provider is **Active**. **Set active** selects a saved service.
**Run test** uses the selected provider's saved configuration and returns
a judgment without performing the action. The bundled `decision` skill
is gated on a configured service. Refresh the catalog after a change.
For replies without @, also check the [Bot and conversation switches](teams.md).

## Permission mode

The default is manual (ask first). It prints no mode line. Shift+Tab cycles
modes in the terminal. `--permission-mode` selects one launch. The hidden
alias `default` means `manual`. Tool permission and OS sandboxing are separate.
Planning uses the current permission mode. In the terminal, use `/plan`
to enter planning and `/plan off` to leave.

| Mode | Behavior |
| --- | --- |
| `acceptEdits` | Allows file edits without asking |
| `dontAsk` | Denies unmatched actions |
| `auto` | Uses the classifier when available |
| `bypassPermissions` | Skips ordinary prompts subject to policy and its kill switch |

Use `permissions.defaultMode` in settings. With no `--setting-sources`
override, the session policy reads the user file, the project `settings.json`,
then `settings.local.json`, then `--settings`, then managed policy. Later
allowed values win. Project and private project settings may select
`default` (alias `manual`), `acceptEdits` or `dontAsk`. They cannot grant `auto` or `bypassPermissions`.
User settings, `--settings`, and managed policy can. If auto mode is
unavailable, a stored auto preference can leave the session in manual.
`--restricted` skips the three files for this selection, refuses
`bypassPermissions` and confines file tools to working directories.
`--settings` and managed settings still apply. Hook loading has its own rules.

Check Harness `crates/configuration-admin/src/mcp_bridge.rs`,
`crates/skill/src/listing.rs`, `crates/runtime/src/desktop/assembly.rs`
and product `apps/cli/host/src/commands/{mcp,plugin_init}.rs`.
