# CLI Agent and command hooks in Claude Code 2.1.358

The remote fallback below describes historical builds. Current LingXi
builds hide cloud isolation and reject direct remote requests. See
[the availability and permission checks](agent-availability-and-hook-races-2.1.358.md)
for the current suite. Pass `--legacy-remote` to the capture and comparison
commands only when reproducing the earlier local fallback results.

The [2.1.358 release](https://github.com/anthropics/claude-code/releases/tag/v2.1.358)
is pinned by executable SHA-256 in
[agent-358.mjs](../../scripts/tests/headless-fixtures/agent-358.mjs). Both
reference runs use the macOS arm64 app executable, a dummy API key, a scripted
loopback provider, a fresh configuration directory and a non-Git workspace.
The candidate uses the local CLI and a separate dummy account. The caller
chooses a fresh output directory for each suite. No capture is cleaned up.

## Coverage

Ten Agent scenarios pair ordinary and remote isolation requests for
foreground, background, implicit background, a denied Explore role and
explicit background with background tasks disabled. In the last pair
both CLIs receive a scripted request with `run_in_background: true` even
though the reference removes that field from the advertised schema.
The checker compares the serialized isolation and background properties in
each first request, including their descriptions, presence and order.
The native reference preserves the remote request in the assistant event.
In this configuration it starts a local agent. The denial admits no child.
Cloud launch, a logged-in account, Git worktree fallback, remote cancellation
and reconnection require separate evidence.

The checker requires canonical UTF-8 NDJSON including the final LF. It
verifies the requested session, input, role, tool ID, child row, report UUID,
run, background snapshots and completion origin before comparing the stream.
The two stores keep their own JSONL layout. The reference supplies envelope
IDs. LingXi supplies the durable message ID, the owning agent on the row
and the session directory. Both checks validate the file owner and exact
assignment and report text independently of stdout.
The foreground SDK exposes the assignment, while its report UUID comes from
the child transcript. The background SDK exposes the report. The checker
verifies all five original UTF-16 spans before adjusting the length of the
trailer for generated Agent IDs and durations. Output, tool arguments, key
order, report text, accounting and repeated events remain significant.

The hook scenario uses remote isolation with a foreground child. It records
the original stdin bytes for SessionStart, UserPromptSubmit, PreToolUse,
SubagentStart, SubagentStop, PostToolUse, Stop and SessionEnd. The first seven
have started and response frames on the reference stream. SessionEnd runs at
shutdown. The checker compares all 23 interleaved SDK frames. The child
assignment is between the start and response of SubagentStart. The Unicode
additional context must occur exactly once in each parent request's system
message and must stay out of the child request. The loopback health check
does not count as a model request. This covers command hooks on a successful path.
HTTP, function, prompt, failure, timeout and permission callbacks are outside
this capture.

## Reproduction

Run from the Runtime root. Set NATIVE and CANDIDATE to absolute paths for
the pinned executable and a LingXi CLI built with this Runtime. Set OUT to a
new path outside a Git repository with an existing parent. Use a short path
for Unix sockets. The capture settings and the provider are local to each run.

~~~sh
node --test --test-concurrency=1 scripts/tests/headless-fixtures/agent-sdk-{348,358}.test.mjs
node scripts/tests/agent_358_capture.mjs native "$NATIVE" "$OUT"
node scripts/tests/agent_358_compare.mjs "$OUT" --reference-only
node scripts/tests/agent_358_capture.mjs harness "$CANDIDATE" "$OUT"
node scripts/tests/agent_358_compare.mjs "$OUT"

node scripts/tests/agent_358_capture.mjs native "$NATIVE" "$OUT-hooks" --hooks
node scripts/tests/agent_358_compare.mjs "$OUT-hooks" --hooks --reference-only
node scripts/tests/agent_358_capture.mjs harness "$CANDIDATE" "$OUT-hooks" --hooks
node scripts/tests/agent_358_compare.mjs "$OUT-hooks" --hooks

node scripts/tests/agent_358_capture.mjs native "$NATIVE" "$OUT-disabled" --no-background
node scripts/tests/agent_358_compare.mjs "$OUT-disabled" --no-background --reference-only
node scripts/tests/agent_358_capture.mjs harness "$CANDIDATE" "$OUT-disabled" --no-background
node scripts/tests/agent_358_compare.mjs "$OUT-disabled" --no-background
~~~

To retain the first candidate and compare another build against the same
two references, append `--candidate=harness-r2` to the harness capture and
its matching comparison. Each candidate has its own executable digest,
configuration, account, request log, command records and transcripts.

## Interpreting results

Raw equality includes UUIDs, clocks, durations and file paths. The second
comparison replaces those generated values after checking their identities.
The Agent checker also reports a separate comparison with the documented
[host inventory exceptions](agent-2.1.348.md). Credential source, agents,
plugins, skills, capabilities and commands remain host-owned. The SDK version
does not change HTTP attribution, provider selection, permissions or storage.
A reference-only pass establishes repeatability of the probe.

The offline fixtures contain three Agent streams, selected child row
identities, the command inputs and the complete interleaved hook stream.
The offline context check uses synthetic requests. Only live runs check
delivery in actual provider requests.

## Local evidence and limits

The candidate was built offline from LingXi App
`be9b907746e8e2376da9315c3b43ca26dd083530` in an isolated source copy
with the Runtime dependencies redirected to this worktree. Its executable
SHA-256 was `0bcbb0eac58061a4e7b0f2358d83fb298dd7935d5ce3c14b5c12f7443ae49b82`.
The fixture disables automatic memory using each CLI's own environment
variable. This leaves product defaults intact.

Each row compares two independent 2.1.358 captures and the candidate.
The frame columns apply the generated-value checks above. Only the init
column also excludes the documented host inventory.

| Suite | Ordered streams | Scheduling fields | Init frames | Other frames |
| --- | ---: | ---: | ---: | ---: |
| Foreground, explicit and implicit background, denied role | 8/8 | 8/8 | 12/12 | 72/72 |
| Background disabled | 2/2 | 2/2 | 2/2 | 16/16 |
| Foreground remote request with command hooks | 1/1 | 1/1 | 1/1 | 22/22 |

The 14 hook frames are part of the 125 frames above. All 8 command inputs
also matched after validation of generated values. A second candidate hook
run reproduced the same results. The parent-only additional context was
verified in the three actual model requests. With all generated values
intact, raw equality was 0/11 streams, 0/125 frames and 0/8 command inputs.
Keeping host inventories while normalizing generated values gave 0/15
matching init frames.

The tests cover the anonymous non-Git fallback and role refusal. The
separate remote task transport test uses synthetic host events. The HTTP
checks cover the scheduling fields and context delivery described above.
They make no claim about entire request bodies or authenticated cloud runs.

The 18 focused orchestrator regressions used Bun 1.4.3 through
`LINGXI_MOD_BUN_EXECUTABLE` and `RUST_MIN_STACK=67108864` in the test
process. They cover Mod prompt rewriting, typed context admission, replay,
notification ownership and permission callbacks. The command and SDK
fixture checks also run independently of the full CLI build.
