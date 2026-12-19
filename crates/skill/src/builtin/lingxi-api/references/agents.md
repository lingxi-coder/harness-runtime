# Subagents, agent view and Fusion

Use a subagent for a bounded execution with its own tools and result. For a
persistent personal assistant see [Bots](bots.md). For later runs see
[Automation](automation.md). Check the caller's actual agent catalog.

## Define or select an agent

Definitions are Markdown files in project `{{config_dir}}/agents/` or user
`~/{{config_dir}}/agents/`, including nested directories. A deeper project
definition wins over a shallower one. Project definitions precede user ones.
`/agents` explains how to edit those files. `lingxi agents` opens the
background-session view in a terminal. `lingxi agents --json` prints that listing.
Use `--all` to include completed jobs and `--cwd` to filter by directory.
`--agent NAME` selects an agent at launch. `--agents` accepts JSON overrides
for that launch. Safe mode ignores those overrides.

## Fork or delegate

Agent view defaults on. Either `disableAgentView: true` in settings or
`LINGXI_DISABLE_AGENT_VIEW` set to `1`, `true`, `yes` or `on` turns it off.

- With agent view on, `/fork` copies the conversation into a background
  session. `/subtask` takes a task, runs only after the first assistant turn
  and is unavailable in coordinator sessions. Its result returns later.
- With agent view off, `/fork` spawns in-session and `/subtask` is not registered.

Pass only the context the child needs. Check the child's own grants and
workspace. Keep the agent, task and session IDs distinct. A turn interruption
does not prove child work stopped. On `recipient not found`, check whether
the original worker still has a live mailbox. Agent and background task
lists can cover different populations.

Where the host uses handback receipts, confirm delivery from the receipt.
A completed child can still have a pending or withheld report.
`lingxi-code-guide` is a read-only agent with Read, Grep and Glob. It
receives this same reference corpus. Its answer alone cannot independently
verify implementation or another session's tools.

## Fusion

Where available, `fusion` is an Agent type. A panel uses extra model calls.
Check `/fusion` and the settings schema. Use named `fusion.strategies`,
`fusion.defaultStrategyId` and each strategy's `config` for model roles.
Root-level `fusion.panelModels` is rejected. Preserve the user's selected
strategy, provider, models and profiles. A panel opinion alone cannot
confirm external execution.

Check Harness `crates/agent/src/builtins.rs`,
`crates/command-api/src/builtins/register.rs`, `crates/fusion` and
`crates/runtime/src/desktop/background_agent.rs`.
