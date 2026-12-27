# Remote Agent and command hook checks for Claude Code 2.1.358

These results predate LingXi's cloud Agent availability guard. The
[current checks](agent-availability-and-hook-races-2.1.358.md) cover that
guard and the overlapping hook and host decisions described below.

The reference is the [2.1.358 release](https://github.com/anthropics/claude-code/releases/tag/v2.1.358)
on macOS arm64, with SHA-256 pinned in
[agent-358.mjs](../../scripts/tests/headless-fixtures/agent-358.mjs).
The local candidate uses LingXi App at
`be9b907746e8e2376da9315c3b43ca26dd083530` built against this Runtime in
a separate copy. Device access is unnecessary.

## What the remote evidence establishes

| Path | Observation | Boundary |
| --- | --- | --- |
| Signed-in CLI, Agent requested with remote isolation | The tool input preserved `remote`. The correlated task started as `local_agent` and completed with `RC_OK_358`. | The isolated workspace had no Git repository. Authentication alone did not trigger a cloud Agent. |
| Claude Code cloud session | A new empty session returned `CLOUD_OK_358`. | No checkout was copied. This tests the cloud session service. |
| Cancellation inside a second cloud session | A background Agent named `bounded wait 358` started. TaskStop reported it stopped and the task notification confirmed the stop. | This was cancellation of the cloud session's child. No external client cancelled the cloud session itself. |
| Two history fetches | Two independent `--teleport` invocations returned the same 613-byte terminal span from the first assistant response through `STOP_CONFIRMED_358`, including cursor and color sequences. | The SHA-256 is `777b8e5307636abc1baed05a83ef29cf404bd1e82e959d4747e2fdfcfb24c070`. This compares two reference replays. |
| Live attachment | `--cloud <session-id>` reported that the account did not have existing-session attachment enabled. | [Teleport](https://code.claude.com/docs/en/claude-code-on-the-web) copies history to a local session. A live cloud reconnection remains unverified. |
| LingXi remote registry | Pending remote rows retain their type and endpoint. Local placeholder cancellation is idempotent. A bound session without a cancellation owner returns Unsupported. | The remote Agent handler has no cloud transport. Never infer a server acknowledgement from a local status change. |
| LingXi stop retry | After a failed stop, a replacement handler receives one request for two simultaneous callers using a restored alias and a task ID. The registry publishes the killed patch once, after acknowledgement. | This uses in-memory test handlers and the actual registry. |
| LingXi remote bridge | Seven client tests and four gateway/tunnel tests passed with an in-memory backend, covering cancellation, reconnect, replay suppression and delta recovery. | The gateway tests use a scripted engine. They do not exercise Anthropic infrastructure. |

### Rechecking the cloud recording

Use `node scripts/tests/cloud_358_compare.mjs "$PRIVATE_CAPTURE"` on an
existing set of private captures. The command is read-only and only reports
classifications, a byte count and a digest. Keep authenticated traces and
session URLs outside Git. The command rejects cross-session history, copied
recordings, absent tool evidence and changes within the compared byte span.

These are the inputs used for this run. Live cloud sessions consume account
usage. Use an empty, non-Git directory and a dedicated session for each
cloud check. Never give a cancellation probe an existing task ID.

* `agent.stdout` is verbose stream-json from a signed-in print run. The
  request asks for one Agent with remote isolation, background execution
  and the instruction to return only `RC_OK_358` without tools.
* `cloud-ref.tty` records creating an empty session with `claude --cloud`
  asking for only `CLOUD_OK_358` without tools or changes. `connect1.tty`
  records the attempted live attachment. `teleport1.tty` records
  `claude --teleport` with the returned ID.
* `child-stop.tty` records creating a second empty cloud session. The
  prompt asks for one background Agent with description `bounded wait 358`
  to run only `sleep 45`, followed immediately by TaskStop on the newly
  returned child ID. A confirmed stop must return `STOP_CONFIRMED_358`.
  `teleport-stop1.tty` and `teleport-stop2.tty` record two separate
  retrievals of this history. The terminal used 112 columns, 32 rows
  and `TERM=xterm-256color`. The digest is specific to these recordings.

## Local command and permission fixtures

Run from the Runtime root. Set NATIVE and CANDIDATE to absolute executable
paths. Set OUT to a new short path outside Git. The fixtures supply their
own dummy accounts and loopback provider. Each suite captures the native CLI
twice before running the candidate in an independent state directory.

~~~sh
node --test --test-concurrency=1 scripts/tests/headless-fixtures/hook-sdk-358.test.mjs
for suite in hook-paths hook-host hook-grant; do
  node scripts/tests/agent_358_capture.mjs native "$NATIVE" "$OUT-$suite" "--$suite"
  node scripts/tests/agent_358_compare.mjs "$OUT-$suite" "--$suite" --reference-only
  node scripts/tests/agent_358_capture.mjs harness "$CANDIDATE" "$OUT-$suite" "--$suite"
  node scripts/tests/agent_358_compare.mjs "$OUT-$suite" "--$suite"
done
~~~

Use `--candidate=harness-r2` on both candidate commands to retry without
overwriting any capture. See [the Agent suite](cli-agent-hooks-2.1.358.md)
for generated fields and host-specific initialization data.

* `--hook-paths` covers unsuccessful UserPromptSubmit (exit 1), a silent
  one-second deadline, PreToolUse blocking (exit 2), PermissionRequest
  allow and deny, and three PostToolUseFailure runs. The command `false`
  fails under default read-only evaluation and two separate settings
  grants, `Bash(false)` and `Bash`. The tests check the actual startup
  arguments, SDK explanation and persisted rule owner for each variant.
* `--hook-host` runs a continuing PreToolUse command followed by a real
  stdio `can_use_tool` request and a matching allow or deny response. The
  host callback and PermissionRequest command cases are separate. When both
  compete to decide the same prompt, the reference can return the host
  decision before a command finishes. This overlapping path has no stable
  ordering assertion here.
* `--hook-grant` preserves a separate failing comparison with
  `--allowedTools=Bash`. The candidate comparison exits nonzero. Claude Code
  records `rule` and a durable `cliArg` source. LingXi's CLI filters the
  whole-tool Bash grant in `cli_tool_permission_rules`. Runtime also filters it
  when assembling the headless policy. The command runs under the existing
  read-only check and the receipt records `subcommandResults`. An exploratory
  `exit 7` hit the same policy before execution. The comparison keeps both
  sources significant. No grant or bypass was added to force these paths
  through.

The checker validates compact UTF-8 with final LF, ordered frames, command
input bytes, hook identity and output, deadline timing, host request and
reply ownership, tool input and receipt, refusal provenance and the
model-facing tool result. The saved JSONL checks cover the linked tool
message, result, permission decision, denial kind and screening flag in
their original relative order.
For blockers only the verified per-run recording path in the echoed
command changes. Complete HTTP bodies and complete session files are outside
the byte comparison.

## Differential results

The final LingXi binary had SHA-256
`5d0584bbf4f9c74373759cb91a84af84e143403c3d1f552fe3ec4f24fbf9062f`.
Each row compares that binary with two independent native CLI captures.
Stream and frame counts below use checked generated values and the same
host inventory exceptions as the Agent suite. The hook frames are a subset
of the other frames.

| Suite | Streams | Init frames | Other frames | Command inputs | Hook frames | Durable tool receipts |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Agent, background disabled and successful command hooks | 11/11 | 15/15 | 110/110 | 8/8 | 14/14 | — |
| Failure, timeout, blocking, settings and PermissionRequest | 8/8 | 8/8 | 45/45 | 8/8 | 16/16 | 6/6 |
| Host permission requests and replies | 2/2 | 2/2 | 14/14 | 2/2 | 4/4 | 2/2 |
| Whole-tool CLI grant | 0/1 | 1/1 | 5/6 | 1/1 | 2/2 | 0/1 |
| Total | 21/22 | 26/26 | 174/175 | 19/19 | 36/36 | 8/9 |

Event order matched in all 22 scenarios. All 11 Agent scheduling projections,
9 provider tool receipts and 2 host replies matched. With generated values
intact, 0/22 streams, 0/201 frames and 0/19 command inputs were equal.
Keeping the hosts' own inventories after replacing generated values left
0/26 matching init frames. The grant mismatch first appears at byte 422
of the normalized user frame and byte 244 of the selected JSONL fields.
Both hosts report the same `Error: Exit code 1` and deliver the same tool
result to the model.
