# Agent availability and permission races in 2.1.358

## Local Agent execution

This LingXi build has no cloud Agent transport. `REMOTE_AGENT_AVAILABLE`
is false. The model sees worktree isolation in both live and pinned schemas.
The role catalog resolves precedence before filtering unavailable definitions.
A remote override shadows any same-named local role. Before resolving a
normalized alias, the dispatcher checks whether the original spelling
belongs to a hidden cloud role. For example, a request for cloud-only
`build-job` cannot fall through to local `build_job`. A direct request
for `build_job` still works. The in-process teammate handler checks the
request and the live definition before allocating a slot or output file.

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

This LingXi-only suite has five cases. Four exercise the Agent tool in
the foreground, in the background with the default tool inventory, with
a cloud-only definition, and with a cloud-only definition alongside a
similarly named local role. Each requires a refusal delivered to the
parent model, no child transcript, no extra model request and no task
lifecycle. The fifth selects a remote main role through `--agent` and
checks exit code 1, empty stdout and the exact diagnostic line on stderr
before any model request.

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
`control_cancel_request`. Each reply contains the original `toolUseID`
so that a late answer exercises the duplicate and orphan checks. Generate
fresh references for this suite when upgrading from captures without that
field. In host-first probes the host answers immediately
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

The original turn owns each prompt even when the active turn changes.
Interrupting that turn invalidates a buffered approval. Closing the
input while the hook is pending does the same. Ordinary answers
completed before EOF remain valid. Dropping a prompt that already
received its answer must not send a second cancellation.

## Evidence and limits

Two independent native CLI runs matched on all four normalized streams
and 34 frames, including 8 hook frames and 2 cancellation frames. Raw
streams matched in 0 of 4 cases. The prior LingXi binary from the
[previous run](remote-and-hook-failures-2.1.358.md) failed all four
ordering checks. The focused replay uses the LingXi request builder,
broker and orchestrator decision code with a local Bash input, a flag
rule and the recorded hook and host replies. The eight request lines
and four cancellation lines matched the native captures after replacing
the generated request ID. Redelivering each answer produced no orphan
recovery. These comparisons cover the control frames only.

The latest focused runs used cached Rust dependencies. Ten Agent tool
tests, nine teammate, workflow and registry tests, and fourteen permission
checks passed. These include an isolated replay using the permission
gate, hook response parser and broker. The loopback model and CLI startup
are outside this replay. The 19 Node checks include synthetic refusals
that test the comparator. Disk space fell to 2.4 GiB during the rebuild
preflight. The new CLI was not built. All five cloud-off cases and four
concurrent permission cases still need to run against the new binary.
