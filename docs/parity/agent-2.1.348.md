# Agent, SendMessage and SDK events

The [Darwin arm64 pin](headless-native-baseline-2.1.348.json) identifies
[Claude Code 2.1.348](https://github.com/anthropics/claude-code/releases/tag/v2.1.348).
Verify the executable against the [release manifest](https://downloads.claude.ai/claude-code-releases/2.1.348/manifest.json).
The 32 [Agent scenarios](agent-2.1.347.md) are unchanged. Four more
exercise missing, mistyped and empty recipients and a mistyped idle
subscription. The probes use an isolated workspace and a scripted local
provider. No existing user credential or peer is required.

## Runtime behavior

Build the CLI with the matching App changes in
`apps/cli/host/src/init.rs`, `apps/cli/host/src/headless_host.rs` and `apps/cli/host/src/agents_registry.rs`.
The accompanying App test fixture in `headless_host_mcp_test.rs` uses the
same service fields. The native Unix CLI registers a session and opens its
permission-gated inbox for SendMessage or an explicit socket path. The CLI
owns cleanup. Embedded hosts opt out by default.
The selected provider and profile determine native prompt eligibility.
A new turn rechecks the route after a model selection.

An explicitly addressed SDK socket acknowledges stdin prompts with the
original UUID or the generated history ID. An admitted peer can wake an idle
receiver. Only the socket transport can attest the peer PID. The inbox
checks the bound session, receipt ID, peer policy and Mod gate. A serialized
message cannot assert local verification or approval. An idle wake has
its own command lifecycle and a synthetic user row. The result carries
the same origin. File fallback retains ordinary inbox processing.

The sender's assistant event includes a 50-column preview. The receipt
uses the supplied or derived summary, capped at 200 UTF-16 units. SDK
display fields stay out of model history. Delivery and subscription-only
calls use the same input schema before and after hooks.

Child assignments and accepted assistant messages supply the SDK's
transcript identifiers. Background starts and completions also publish the
live task list. The task ID links the child, launch result and completion.
The run ID links the task to its notification turn. Parent query usage
excludes child calls on the native stream. Session costs, per-model totals
and usage since the previous result retain child calls.

An explicitly granted Agent tool may still reject a specific role. The
permission gate blocks execution and the internal record retains the denial.
For this combination of CLI rules the SDK shows the tool grant alongside
the role error. The tests require zero child requests and zero task starts
for both Agent and its Task alias.

## Reproduce the comparison

Use a matching reference binary and a candidate CLI built against this
runtime. From the runtime repository, set `NATIVE` and `CANDIDATE` to
the absolute executable paths, then run the following in Bash.

```bash
set -eu
work=$(mktemp -d)
export CANDIDATE
node -e 'const c = require("./scripts/tests/headless-fixtures/harness-config.example.json")
c.command = process.env.CANDIDATE
process.stdout.write(JSON.stringify(c))' > "$work/harness.json"
ids=$(node --input-type=module -e '
import {agent348Probes} from "./scripts/tests/headless-fixtures/agent-348.mjs"
console.log(agent348Probes.map(p => p.id).join(","))')
node scripts/tests/headless_native_differential.mjs \
  --baseline docs/parity/headless-native-baseline-2.1.348.json \
  --lifecycle-probes --only "$ids" --execute "$NATIVE" \
  --harness-config "$work/harness.json" --output "$work/live" \
  --timeout-ms 60000 || test -s "$work/live/report.json"
node scripts/tests/agent_347_compare.mjs "$work/live" > "$work/agent.json"
for mode in send deny summary long both subscribe
do
  node scripts/tests/agent_inbox_smoke.mjs "$NATIVE" "$work/ref-$mode" "$mode" --reference
  node scripts/tests/agent_inbox_smoke.mjs "$CANDIDATE" "$work/cli-$mode" "$mode"
  node scripts/tests/agent_inbox_compare.mjs "$work/ref-$mode" "$work/cli-$mode"
done
node --test scripts/tests/headless-fixtures/*.test.mjs scripts/tests/headless-byte-compare.test.mjs
cat "$work/agent.json"
```

The two-process smoke test uses disposable configuration, sockets and
dummy accounts. For sends, it requires the receiver to wake without a
follow-up human prompt. Denial must prevent delivery and subscription alone
must cost the receiver no model turn. Both processes must exit and remove
their registrations and sockets. The peer comparator checks both SDK streams
and the relevant final provider messages. Independent runs have distinct
temporary folders, session IDs, peer names, process IDs and message nonces.
The smoke test checks the actual identities before they are replaced in
the comparison. It requires a Unix host.

## Interpret the measurements

The generic differential records all output, including extra frames, and
its own whole-process verdict. The focused checker accepts only a pinned
report with both reference runs completed first. Every declared scenario
must have a valid receipt and the expected sequence of requests.

* Agent and SendMessage tool definitions are compared as original bytes.
  Every non-fork child body must match after replacing only the device ID.
  The inherited fork roster is product-specific. The launching assistant,
  fork directive and system prompt are independently required.
* The SDK checker rejects noncanonical or truncated JSON lines. It compares
  the complete ordered sequence including repeated init and result events.
  It checks ID relationships before replacing generated UUIDs, agent and run
  IDs, timestamps, durations, task paths, memory paths and socket paths.
  Session and tool-use IDs are fixed in the fixtures. Costs, model names,
  content, tool inputs, permission facts and key order remain significant.
* Init also reports deployment-specific agents, skills, slash commands,
  plugins, capabilities, credential provenance and default tool inventory.
  The checker scores these separately and still checks explicit tool lists,
  model, flags and the advertised inbox for SendMessage. Sessions that omit
  SendMessage need no listening socket for the focused check.
* Raw streams, raw request bodies and whole-process comparison retain their
  own results. A focused pass covers only the recorded scenarios. Keep
  the host's configured role inventory, aliases, provider and profile.
