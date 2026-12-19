# Model selection, context and llm-client

Use the current session's model picker. Check the selected profile, its
catalog, allowed models and eligible [accounts](accounts.md). A model label
alone does not identify a route. Keep the requested provider, model and
profile when resolving an error or selecting a helper model.

## Choose a model

- In the CLI, `/model` lists choices. Where several profiles offer the same
  ID, use the displayed `profile/model` with `/model`. `--model` selects a
  model for one launch.
- The interactive CLI picker saves `model` in user settings. A qualified
  pick also updates `recentModels` with up to eight entries, newest first.
  A session switch can succeed even if saving fails.
- Desktop owns its picker state. Check the existing session separately
  from the default for a new chat, personal Bot or App Agent. Check actual
  route support before promising Fast, reasoning effort, media or hosted
  search. For Decision setup see [Configuration](configuration.md).

## Context and tool behavior

Automatic compaction uses the active route's input budget. Check the model's
input limit, reserved output, current context usage and compaction status.
Generic routes bound the safety buffer for small windows. Native Anthropic
thresholds are route-specific. Avoid borrowing another provider's limits or
disabling compaction to work around a mismatch. A summary helps continue
work within a window. History and long-term memory have separate lifetimes.

Local ToolSearch selects permitted tools without switching providers.
Generic routes receive function schemas. Anthropic-native deferred tools and
references belong only on the matching wire route.

## SDK work

`lingxi-llm-client` owns requests, streaming, provider adapters and supported
model operations. Check `ChatRequest`, `RequestOptions` and stream/result
types at the pinned revision. Hosted services and realtime modalities vary
by connector. Harness owns sessions, tool execution, hooks, permissions and
compaction. A library method alone gives no model access to a tool.

Check product `apps/cli/host/src/model_selection.rs`, Harness
`crates/command-api/src/builtins/model.rs`, `crates/compaction/src/thresholds.rs`,
`crates/llm-runtime/src` and llm-client `src/{client,protocol,providers}`.
