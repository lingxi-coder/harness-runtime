# MCP and plugin compatibility with Claude Code 2.1.358

Use the [2.1.358 release](https://github.com/anthropics/claude-code/releases/tag/v2.1.358).
The Darwin arm64 binary is the app bundle executable identified by the SHA-256
in [the conversation fixture](../../scripts/tests/prompt_session_358.py).
The MCP runner accepts that executable and the previous pinned 2.1.347
reference. The extra cases apply only to 2.1.358.

## Run the comparison

Build the App CLI and Runtime together. A published App build needs the Runtime
revision containing these changes. For local work, apply the same development
patch to all Runtime packages in a disposable Cargo workspace. Keep the
release pins unchanged until that revision has been published.

~~~sh
node --test scripts/tests/headless-fixtures/mcp-347-server.test.mjs
node scripts/tests/mcp_347_live.mjs "$CLAUDE_358" "$LINGXI_CLI" "$NEW_DIR" --mcp-only
~~~

For a shorter run append case names, for example `visibility plugin-mixed`.
Each case launches the reference twice and the candidate once. The peer,
dummy model, CLI account and workspace are local to the test. Use a new output
directory. The captures contain local paths and are intended for local use.

* Stdio and HTTP comparisons cover the peer request lines or bodies, including
  request IDs, parameter order, protocol negotiation and progress metadata.
  The report shows both raw offsets and a second comparison that substitutes
  only LingXi's known client identity in the two MCP handshake fields.
* Model checks cover MCP tool descriptions, input schemas, tool results,
  deferred names and server instructions. The runner verifies literal field
  encoding before selecting the relevant entries. The default tool pool can
  also contain LingXi tools.
* SDK checks cover server names, provenance, status, ordered tool names,
  resource controls, and tool UI metadata. A tool without a model audience
  stays visible in the host status response. Invalid optional UI fields cannot
  grant model access.
* Plugin cases use file-based and embedded server declarations, a manifestless
  directory, duplicate manual registration, mixed caller-owned and ordinary
  directories, and strict MCP configuration. They check the inline source,
  optional version, path, command descriptions, slash names and skill names.
  Suppressed peers must receive no traffic.
* `--mcp-only` excludes unrelated prompt text, system fields, complete request
  bodies and the non-MCP portion of the default tool pool from the exit code.
  All those comparisons remain in `report.json`. Omitting that option keeps
  the wider comparison. A complete run has `complete: true`. A capture error
  or any failed comparison in the chosen scope gives a nonzero exit code.

## Product boundaries

The CLI retains its own command name, config roots, credential storage, policy
checks and host capabilities. The SDK can display the original inline path
while executable paths use the validated directory. Configuration inspection
redacts potentially sensitive substitutions even when the upstream CLI prints
an expanded value. Installed plugin configuration writes target user-scope
installs and use the shared credential manager for sensitive fields.

These fixtures do not establish equivalence for the full interactive plugin
marketplace, all Mods APIs, live third-party OAuth servers, mobile clients,
provider-specific extensions, HTTP headers or the complete CLI output stream.
