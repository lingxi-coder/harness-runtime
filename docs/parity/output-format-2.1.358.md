# CLI output compatibility with Claude Code 2.1.358

The comparison covers the shared stdout contract of `-p`. The CLI and SDK
version identifies this contract independently of provider HTTP attribution.
LingXi retains its own tool, command, skill, agent, plugin, account and model
inventories. It reports the capabilities, permission mode, sandbox, privacy
settings and running work of the actual host. The interactive CLI and its
separate `--json` event format keep their existing contracts.

## Output rules

- Text is compared as raw bytes. JSON emits a single result or a compact
  verbose array with the result at the end. Streaming JSON emits one compact
  record per line. Each output ends with LF.
- A streamed init reports the provider and sandbox facts independently of
  native Agent support. Transport timestamps stay out of verbose init and
  result objects. Only the streaming result reports interval usage.
- The first marked partial message includes the client IDs and `owed_rows`.
  Partial results report the API message IDs in start order for the current
  query. A schema retry failure places these fields before `type`. Other
  failures place the IDs after `uuid`.
- A client-marked successful request reports the first input count including
  cache reads and writes, followed by the cache-read count. Later tool
  requests in the query do not replace the first observation.
- Permission denials are scoped to a query in stdout. The session record stays
  append-only. With a refusal, a success envelope includes the refused and
  other call counts by effect. Tool failures alone do not imply refusal.
- A held result retains its originating client IDs, provider information and
  exact UTF-16 units. Interval accounting advances only after successful
  outbound admission. Session/model cost and per-account charges retain their
  original owners.

## Reproduction

Build the CLI against the runtime under test. Use the comparison build profile
in `scripts/tests/output_format_322_profile.toml` and set the executable path
in a copy of `scripts/tests/headless-fixtures/harness-config.example.json`.
In that host configuration, set `env.LINGXI_MOD_BUN_EXECUTABLE` to the absolute
path of the local Bun executable for JSON Schema validation. The recorder
intentionally supplies a minimal PATH.
Use a fresh capture directory, an isolated working directory and the pinned
macOS arm64 reference. The recorder supplies a loopback provider and dummy
credentials. It runs both native controls before the candidate.

```sh
cases=print-text,stdin-text,print-json,print-json-verbose,print-stream-json,partial-stream,unicode-json,sdk-initialize,sdk-replay,sdk-multi-turn,sdk-resume,schema-success,schema-retry-exhausted,max-turns,budget-limit,permission-deny-none,print-json-verbose-tools,no-persistence
node scripts/tests/headless_native_differential.mjs \
  --baseline docs/parity/headless-native-baseline-2.1.358.json \
  --execute "$CLAUDE_BIN" --harness-config "$HOST_CONFIG" \
  --only "$cases" --output "$CAPTURES"
python3 -B scripts/tests/output_format_358.py "$CAPTURES"
```

The focused checker reads original stdout bytes and verifies framing, field
order, payload spelling, session IDs and exits. UUIDs and clocks are generated
per process and checked for format. The report lists permitted differences in
host-owned fields. The recorder's broader verdict also covers HTTP, stderr,
and session files. It remains independent of the stdout comparison. These
fixtures do not exercise live provider accounts or packaged apps.

## Permission and SDK marker probes

The original `max-turns` case and both client-marker cases request a blanket
`--allowedTools=Bash`. The LingXi CLI deliberately does not forward this as
a grant. For the fixture's read-only `printf`, both hosts return an accepted
decision. Claude Code cites `rule` and LingXi cites `subcommandResults`.
The strict checker reports that byte difference. No authorization or audit
fact is rewritten by the comparison.

The following supplemental cases run the same commands with no blanket grant,
including the successful tool continuation and the turn-limit error.

```sh
cases=max-turns-read-only,probe-client-markers-max-turns-read-only,probe-client-markers-success-read-only
node scripts/tests/headless_native_differential.mjs --lifecycle-probes \
  --baseline docs/parity/headless-native-baseline-2.1.358.json \
  --execute "$CLAUDE_BIN" --harness-config "$HOST_CONFIG" \
  --only "$cases" --output "$MARKER_CAPTURES"
python3 -B scripts/tests/output_format_358.py "$MARKER_CAPTURES" --only "$cases"
```
