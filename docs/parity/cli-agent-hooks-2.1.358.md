# CLI Agent and command hooks in Claude Code 2.1.358

The [2.1.358 release](https://github.com/anthropics/claude-code/releases/tag/v2.1.358)
is pinned by executable SHA-256 in
[agent-358.mjs](../../scripts/tests/headless-fixtures/agent-358.mjs). Both
reference runs use the macOS arm64 app executable, a dummy API key, a scripted
loopback provider, a fresh configuration directory and a non-Git workspace.
The candidate uses the local CLI and a separate dummy account. The caller
chooses a fresh output directory for each suite. No capture is cleaned up.

## Coverage

The eight Agent scenarios pair ordinary and remote isolation requests for
foreground, background, implicit background and a denied Explore role.
The native reference preserves the remote request in the assistant event.
In this configuration it starts a local agent. The denial admits no child.
Cloud launch, a logged-in account, Git worktree fallback, remote cancellation
and reconnection require separate evidence.

The checker requires canonical UTF-8 NDJSON including the final LF. It
verifies the requested session, input, role, tool ID, child row, report UUID,
run, background snapshots and completion origin before comparing the stream.
The foreground SDK exposes the assignment, while its report UUID comes from
the child transcript. The background SDK exposes the report. The checker
verifies all five original UTF-16 spans before adjusting the length of the
trailer for generated Agent IDs and durations. Output, tool arguments, key
order, report text, accounting and repeated events remain significant.

The hook scenario uses remote isolation with a foreground child. It records
the original stdin bytes for SessionStart, UserPromptSubmit, PreToolUse,
SubagentStart, SubagentStop, PostToolUse, Stop and SessionEnd. The first seven
have started and response frames on the reference stream. SessionEnd runs at
shutdown. The check distinguishes the order of the hook frames from the order
of the other SDK frames and checks the Unicode additional context in the
initial provider request. It covers command hooks on this successful path.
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
~~~

## Interpreting results

Raw equality includes UUIDs, clocks, durations and file paths. The second
comparison replaces those generated values after checking their identities.
The Agent checker also reports a separate comparison with the documented
[host inventory exceptions](agent-2.1.348.md). Credential source, agents,
plugins, skills, capabilities and commands remain host-owned. The SDK version
does not change HTTP attribution, provider selection, permissions or storage.
A reference-only pass establishes repeatability of the probe.

The offline fixtures contain three complete reference streams, selected child
row identities, the command inputs and the hook and task-start frames from a
separate capture. The offline context check uses a synthetic request container.
Only the live run checks delivery in an actual provider request.

## Local evidence and limits

Two independent reference passes gave the same event order for all eight
Agent scenarios. Across the paired runs, 84 of 84 frame comparisons matched
after generated fields were accounted for. This includes twelve init frames
with their original inventories. For the hook scenario, eight command inputs
and fourteen hook event frames matched after accounting for generated values.
No independent raw stream matched with UUIDs, times and absolute paths intact.

The focused Rust checks used the captured inputs and existing dependencies
to exercise the hook serializers and the task and child event projector.
The remote task transport test uses synthetic host events. Neither a cloud
execution nor full candidate CLI parity follows from the component tests.
The local CLI build was interrupted under high system load before a candidate
comparison could be made. Use the two harness commands above when resources
permit.
