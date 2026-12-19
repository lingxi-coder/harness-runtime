# Agent in the native headless CLI

The [pinned Darwin arm64 reference](headless-native-baseline-2.1.347.json)
identifies the Claude Code executable by SHA-256. See the
[release](https://github.com/anthropics/claude-code/releases/tag/v2.1.347)
and [binary manifest](https://downloads.claude.ai/claude-code-releases/2.1.347/manifest.json).
The probe set exercises the Agent tool and the child requests observed by
a scripted loopback provider. It uses an isolated workspace and synthetic
account data for each run.

## Scope

The provider-facing Agent definition follows the selected headless
template, available tools, and deployment settings. The SDK reports the
legacy name `Task`. The dispatcher resolves it to Agent before hooks and
permissions while preserving the assistant's original tool call. The App
CLI must pass Agent and Task rules to the runtime with their CLI source.
Include the corresponding change to `apps/cli/host/src/init.rs` when
building the candidate.

Foreground, background, Explore, Plan, custom agents and forks all have to
reach the child provider. Missing fields, reserved names, bad model,
effort and background values, unavailable tools, bare mode, and denied
roles must produce an error without a child request or task start.
The two background scenarios use response routing so that a parent
continuation and a child request may arrive in either order. The child
returns CRLF, a combining character and a supplementary Unicode character.

Model selection still uses the host's configured providers, profiles and
aliases. Host-specific model inputs, custom prompts and the Fusion and
coordinator modes retain their own contracts. The two Claude-specific
roles excluded by the product's catalog policy stay excluded. The parent
roster is inherited by a fork, so the comparator checks its final assistant
and synthetic directive independently of the full history. The companion
SendMessage tool has a separate cross-session feature gate and description.

## Run the 32 scenarios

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
import {agentProbes} from "./scripts/tests/headless-fixtures/agent-347.mjs"
console.log(agentProbes.map(p => p.id).join(","))')
node scripts/tests/headless_native_differential.mjs \
  --baseline docs/parity/headless-native-baseline-2.1.347.json \
  --lifecycle-probes --only "$ids" --execute "$NATIVE" \
  --harness-config "$work/harness.json" --output "$work/live" \
  --timeout-ms 45000 || test -s "$work/live/report.json"
node scripts/tests/agent_347_compare.mjs "$work/live" > "$work/agent.json"
cat "$work/agent.json"
```

The generic differential always records its full-process verdict in
`live/report.json`. An incomplete run without a report stops the recipe.
The focused checker verifies the reference digest, the two native runs
before candidate execution, each fixture digest, capture completion,
request counts and task outcomes. It requires each serialized field to
appear verbatim on the wire, preserving key order, whitespace and escaping.
It exits nonzero on a missing capture or a failed required check.

## Read the results

| Measurement | Requirement |
| --- | --- |
| Agent definitions and omissions | Exact bytes for every occurrence and correct absence for hidden tools |
| Child system and messages | Exact bytes, with inherited fork history reported separately and the fork tail required |
| Error blocks | Exact bytes, including error flags and tool use IDs |
| Successful tool results | Raw match count plus a required comparison excluding the SDK-reported agent ID and elapsed time |
| SDK task lifecycle | A correlated start, one completed update and one receipt with the expected summary and token counts |
| SDK result object | Raw match count plus a required comparison excluding the generated agent ID, duration and output path |
| Background completion | Raw match count plus a required comparison excluding the task ID and duration |
| Whole provider bodies | Raw match count and a diagnostic count excluding only device identity |

A green focused comparison does not establish full-process byte parity.
The complete request, SDK event sequence, local task storage, transcript
and IDs remain visible in the original captures. Live service behavior,
interactive UI, and real cross-session delivery are outside this test.
