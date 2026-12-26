# Sessions, context and memory

Chat and Code have separate navigation. Each conversation keeps its mode
and logical Project owner. Switching tabs leaves the original conversation
unchanged. Even a no-Project session has a working directory.

| Intent | Supported path |
| --- | --- |
| Continue here | Select the conversation in history. In the CLI, `lingxi --continue` reopens the latest session here. `lingxi --resume` offers a picker and `--resume ID` selects an ID. |
| Branch history | Use `lingxi --resume ID --fork-session` for a new session ID. On Mobile, select the source and wait for an idle turn. `ForkSession` requires the source mode and a readable, consistent transcript. |
| Move work between Chat and Code | Native handoff prepares a summary and draft in the other space. The user sends the first message. Keep the source backlink. Live tools and approvals stay with their original owner. |
| Continue on another device | [Remote Control](webrtc.md) attaches to the host's existing session. |
| Keep working toward a condition | See [Goals](automation.md). For the separate agent-view `/fork` command see [Agents](agents.md). |

On a terminal, `lingxi` opens the interactive UI. A positional prompt or
`lingxi -p "…"` runs one turn. `--no-tui` or non-terminal input/output
uses the line-based interface when no prompt is supplied.

## Instructions and context

Use `/init` for project instructions and `/memory` to inspect loaded files.
The branded hierarchy includes project `{{memory_file}}`,
`{{config_dir}}/{{memory_file}}` and `{{memory_local_file}}`, plus user
`~/{{config_dir}}/{{memory_file}}`. The default mode falls back to
`AGENTS.md` or `{{config_dir}}/AGENTS.md` when the project has no branded
instructions. A trusted instruction-file option can select a different
combination. Check outside-project import approval if a file is missing.

[Compaction](models.md) reduces the active context. Session history, durable
memory, Bot memory and App data have separate owners. An image identifier
does not put its pixels into context. A pending question or permission
indicates a wait. Use the original interaction to resume.

## Paths and missing conversations

Resolve the active home from the host. The default is `~/{{config_dir}}`.
The CLI home resolver honors `{{config_dir_env}}` even when empty and resolves
relative paths against cwd. The shared settings loader treats an empty
override as unset. Check `/doctor` and the launch environment when paths differ.

The workspace root is a sibling formed by appending `-workspaces` to the
config directory name. No-Project Chat and Code use `chat/` and `code/`.
Preserved Local App sources use `apps/`. Public builds keep execution disabled. Explicit Projects keep their selected cwd.
On Mobile these defaults are under the managed Linux account's home.

After a rename or cwd change, check the session UUID, mode, original
transcript location, relocation links and catalog scope. A title is not a
stable identifier. Preserve the transcript and use host recovery without
editing JSONL or broadening private folder grants.

Check product `docs/WORKSPACE_STORAGE.md` and `apps/cli/host/src/run/resume.rs`,
Harness `crates/runtime/src/mobile/host.rs`, `crates/session`,
`crates/core/src/settings/loader.rs` and `crates/memory/src/lingxi_md`.
