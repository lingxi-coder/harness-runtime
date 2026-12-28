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

## Opting in to Claude Code SDK output

By default, `permission_decision.reason_type` reports how LingXi approved a
command. For SDK clients that expect the Claude Code label, launch the CLI
with `--sdk-output-compatibility=claude-code` or set
`LINGXI_SDK_OUTPUT_COMPATIBILITY=claude-code` for that invocation. Pass
`--sdk-output-compatibility=lingxi` to override the environment and return to
the default. The CLI resolves this preference at startup.

This option applies to `--print --verbose --output-format stream-json`. If the caller
supplies a bare `Bash` entry in `--allowedTools`, an independently approved
read-only Bash call with the configuration reason `subcommandResults` emits
`rule` in `tool_result_meta`. An explicit whole-tool denial disables the
projection. Patterns such as `Bash(git *)`, `--tools Bash`, nested names,
unclassified or potentially mutating calls, and rejected calls keep their
original labels. If a hook, permission handler or Mod replaces the input,
the original classification cannot trigger the projection. No rules are added
to the permission gate.

Use the saved session's `permissionDecision` for auditing. It retains the
actual approval reason even when a client requests compatibility labels.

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

### Record 23 stdout cases and 30 provider requests

Set `LINGXI_SDK_OUTPUT_COMPATIBILITY` to `claude-code` in the host configuration's
`env` object. Use a new output directory. The following command runs the
ordinary 18 cases and the five lifecycle probes sequentially.

```sh
python3 -B scripts/tests/output_format_358_suite.py --execute "$CLAUDE_BIN" \
  --harness-config "$HOST_CONFIG" --output "$RUN"
```

The command writes `shared/`, `markers/` and `stdout-suite.json`. The summary
retains the recorder exit and raw verdict for each group. The recorder
returns 1 for these partial matrices, even when the focused stdout check
passes. A recorder crash, missing evidence, unexpected schedule, changed
binary or configuration across groups, or a failed stdout or provider
comparison fails the suite. The two raw reports retain the original
HTTP, session file and stderr differences.

The provider check reconstructs the expected request from the first native
control. It validates the generated device ID, uses the declared SDK host
role for the CLI and checks the corresponding HTTP content length. Every
other header and body byte must match, including caller messages, tool
definitions, schema and retries. For `--bare --print --json-schema`, the CLI
advertises the short StructuredOutput description without forcing
`tool_choice`. The query loop still validates the schema and enforces
the retry limit.

Recheck saved captures without launching either executable or writing files.

```sh
python3 -B scripts/tests/output_format_358_suite.py --check "$RUN/shared" "$RUN/markers"
```

The ordinary group keeps the default immediate submission. The lifecycle
group waits 1500 ms before the first stdin turn for both native controls
and the candidate. With immediate input, the pinned native process can
emit `system/ui_invalidate` (`ui.render`) and `command_lifecycle` (`queued`)
in either order before `started`. A native-b frame mismatch is reported as
a disagreement between controls and still fails the case. The checker never
sorts or drops frames. To exercise startup under immediate input, omit
`--startup-settle-ms` from the separate marker recording below and retain
that run as a stress capture.

### Record the ordinary group separately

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

With default output, the original `max-turns` case and both client-marker cases request a blanket
`--allowedTools=Bash`. The LingXi CLI deliberately does not forward this as
a grant. For the fixture's read-only `printf`, both hosts return an accepted
decision. Claude Code cites `rule` and LingXi cites `subcommandResults`.
The strict checker reports that byte difference. No authorization or audit
fact is rewritten by the comparison.

For the full 23-case stdout check, add
`"LINGXI_SDK_OUTPUT_COMPATIBILITY": "claude-code"` to the harness configuration's
`env` object before running the 18 cases above. Then run the five lifecycle
cases below in a separate directory with the same host configuration. The
recorder does not inherit the invoking shell's environment. The native
controls and the candidate receive identical argument lists.

```sh
cases=max-turns-read-only,probe-client-markers-max-turns-read-only,probe-client-markers-success-read-only,probe-client-markers-max-turns,probe-client-markers-success
node scripts/tests/headless_native_differential.mjs --lifecycle-probes --startup-settle-ms 1500 \
  --baseline docs/parity/headless-native-baseline-2.1.358.json \
  --execute "$CLAUDE_BIN" --harness-config "$HOST_CONFIG" \
  --only "$cases" --output "$MARKER_CAPTURES"
python3 -B scripts/tests/output_format_358.py "$MARKER_CAPTURES" --only "$cases"
```

To check the audit trail independently, capture the same cases with the same
binary and the opt-in variable unset. The default primary capture only needs
`max-turns,permission-deny-none,print-json-verbose-tools`. Keep all five
lifecycle probes. For a separate denial control, capture `permission-deny-none`
in each mode with `"--allowedTools=Bash"` added to the host configuration's
`flags` array. This exercises the denial path with the display preference
active. Keep these two additional captures outside the 23-case comparison.
Run the audit check against all six unmodified capture directories.

```sh
python3 -B scripts/tests/check_sdk_output_audit.py \
  --default "$DEFAULT_CAPTURES" "$DEFAULT_MARKER_CAPTURES" "$DEFAULT_DENIAL" \
  --opt-in "$CAPTURES" "$MARKER_CAPTURES" "$OPT_IN_DENIAL"
```

The audit check validates the three explicit requests, three controls without
a grant, and three denied writes. All denied writes must leave the workspace
marker absent. The strict stdout checker runs separately and reads the
original captured bytes.

## Replaying a full protocol capture

For the 28 standard fixtures omit both `--only` and the research switches.
The replay below reads the saved schedule and both native controls. If the
original run included the CLI, it checks its files and receipts too. Replay
never launches a host or overwrites the original report.

```sh
node scripts/tests/headless_native_differential.mjs \
  --baseline docs/parity/headless-native-baseline-2.1.358.json \
  --compare-existing "$CAPTURES" > replay.json
```

The CLI comparison exits nonzero for an incomplete matrix, unstable native
controls, invalid receipts or any unresolved difference. Inspect
`nativeNative` and `nativeHarness` separately. A repeated native difference
does not waive a candidate difference. The focused output and provider
checks have their own verdicts and cannot override this one.
