# Agent availability and permission races in 2.1.358

## Local Agent execution

This LingXi build has no cloud Agent transport. `REMOTE_AGENT_AVAILABLE`
is false. The model sees worktree isolation in both live and pinned schemas.
The role catalog resolves precedence before filtering unavailable definitions.
A remote override shadows any same-named local role. An explicit remote
request, a remote definition selected by a plugin, or a remote session
snapshot must fail before a local worker can execute the assignment.

Existing definitions and history remain readable. Local agents, teams,
Fusion, worktrees, remote UI connections and task receipts are independent
of this capability. Enabling cloud execution in a future build requires a
transport, an authenticated cancellation owner and live reconnection tests.
Changing a schema alone would allow a remote request to run locally.

From the Runtime root, use the pinned 2.1.358 macOS arm64 executable,
a LingXi CLI built from this source and a new short path outside Git.
The captures use local accounts with dummy credentials and a loopback model.

~~~sh
node scripts/tests/agent_358_capture.mjs harness "$CANDIDATE" "$OUT-off" --cloud-off
node scripts/tests/agent_358_compare.mjs "$OUT-off" --cloud-off
~~~

This is a product check. It has no native baseline. It sends a foreground
request, a background request with the default tool inventory, and a request
for an unavailable role. Each case requires an error returned to the parent
model, no child transcript, no extra model request and no task lifecycle.

Ordinary Agent and `--hooks` probes now use local requests. The comparison
reports both the full scheduling bytes and the common fields after validating
and removing the exact native cloud suffix and enum choice. Archived
comparisons against builds that accepted remote fallback use
`--legacy-remote` with the [original suite](cli-agent-hooks-2.1.358.md).

## Overlapping PermissionRequest and SDK host callbacks

The stdio host can receive `can_use_tool` before a PermissionRequest
command finishes. The gate buffers the reply until the hook settles.
A hook denial vetoes an early host approval. A hook approval, including
one with input or permission changes, can supersede the host only while
the matching prompt is still pending. Withdrawal retires the request
and records the tool ID for duplicate suppression before emitting the
cancel frame. Other transports and protected prompts keep their original
admission order.

~~~sh
node --test --test-concurrency=1 scripts/tests/headless-fixtures/{agent-sdk-348,agent-sdk-358,hook-sdk-358}.test.mjs
node scripts/tests/agent_358_capture.mjs native "$NATIVE" "$OUT-race" --hook-race
node scripts/tests/agent_358_compare.mjs "$OUT-race" --hook-race --reference-only
node scripts/tests/agent_358_capture.mjs harness "$CANDIDATE" "$OUT-race" --hook-race
node scripts/tests/agent_358_compare.mjs "$OUT-race" --hook-race
~~~

The hook-first probes reply with the opposing host decision after
`control_cancel_request`. In host-first probes the host answers immediately
and releases the hook on receipt of the tool result or after a bounded wait.
The checker verifies the request IDs, timestamps, event positions, selected
JSONL fields, command input, model-facing receipts and final denials.

| First reply | Opposing decision | Native observation | LingXi policy |
| --- | --- | --- | --- |
| Hook allows | Late host denial | Cancel the outstanding prompt and run | Same |
| Hook denies | Late host approval | Cancel the outstanding prompt and deny | Same |
| Host allows | Hook denies | Tool result precedes hook response | Wait for hook and deny |
| Host denies | Hook allows | Refusal precedes hook response | Keep the refusal and wait for hook |

The last column states required behavior. The comparator reports actual
ordering and verdict differences as failures. The positional frame count
includes shifted frames when the event order differs.

## Evidence and limits

Two independent native CLI runs matched on all four normalized streams
and 34 frames, including 8 hook frames and 2 cancellation frames. Raw
streams matched in 0 of 4 cases. The prior LingXi binary from the
[previous run](remote-and-hook-failures-2.1.358.md) failed all four
ordering checks. Replay through the isolated LingXi request broker
reproduced the request and cancellation lines from the eight reference
captures after substituting the generated request ID. This covers the
broker envelope with the captured request payload.

The focused checks used cached Rust dependencies, including isolated
tests of the Agent tool, pool, permission decision logic and broker.
High system load prevented rebuilding the new CLI. Full candidate runs
of the cloud-off and concurrent permission suites remain pending.
