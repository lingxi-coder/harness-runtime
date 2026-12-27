# LSP compatibility with Claude Code 2.1.358

The [reference release](https://registry.npmjs.org/@anthropic-ai/claude-code/2.1.358)
was the npm `latest` version at capture time. The macOS arm64 executable used
for the captures had SHA-256
`3d2258f595959d3fc8034b80c91dde095774637dbaddc791b21f5013c35e1763`.

## Reproduce the comparison

Run from the Runtime workspace with Git on PATH. The Rust replay runs offline
once Cargo has the required dependencies. The child process tests also need
the mock language server in the debug output directory.

~~~sh
cargo build --locked -p test-harness --bin mock_lsp_server
cargo test --locked -p tool-lsp -p lsp --lib --tests
cargo test --locked -p jsonrpc --lib --test integration
cargo check --locked -p harness-runtime --features desktop --lib
~~~

To check the [fixtures](../../crates/tools/lsp/src/lsp_tool/tests/fixtures)
against the original executable, set `CLAUDE_358` to its path and run the
following command. Append one or more group names such as `multi hoveredge`
to run a subset. The deferred loading check runs in both modes.

~~~sh
python3 scripts/tests/lsp_358_oracle.py "$CLAUDE_358"
~~~

The Python runner uses disposable configuration, fake credentials, a loopback
model endpoint and a stdio plugin. The plugin returns only the recorded
language server replies. It never supplies the expected tool text. An initial
Read allows the plugin to load. The deferred check also calls ToolSearch.

## Compared bytes

* The ordinary and deferred LSP definitions occupy 2,333 and 2,354 bytes
  respectively in the reference request. Both include the description and
  ordered input schema. The newline at the end of each fixture is a file
  separator.
* The 272 calls cover the nine operations, invalid inputs, server errors,
  empty and malformed replies, ignored files and two-step call hierarchy
  lookups. They produce 302 operation requests. The sole path substitution
  in these rows is the temporary workspace URI `file:///PROJECT/`.
* The Python runner checks the raw JSON-RPC requests in each group, both
  definition fragments and the stream's tool content and `tool_use_result`.
  The [Rust replay](../../crates/tools/lsp/src/lsp_tool/tests/replay.rs)
  compares the ordered methods and parameter JSON, the tool text before
  conversation reminders and the serialized SDK result. It wraps validation
  errors with the same prefixes used at dispatch. The Rust peer shares a
  connection across groups, so request IDs are checked separately in the
  protocol tests.
* Lifecycle and diagnostic tests cover initialization, configuration,
  registration replies, document synchronization, shutdown, passive
  diagnostics and edit invalidation. The diagnostic queue bounds unsent
  publications per file and favors earlier findings at the same severity.

## Scope

The LSP handshake keeps the configured product name. Process IDs, workspace
paths and host path mappings depend on the running session. The reference
version applies to LSP only. Desktop honors its own trust, managed read and
private directory policies. Mobile retains its host transport and shell name.

These checks do not compare entire provider requests, unrelated conversation
reminders, real third-party language servers, installed applications or live
inference. The App uses its pinned Runtime revision until that pin is updated.
