# Agent and SendMessage in the native headless CLI

The [Claude Code 2.1.358 release](https://github.com/anthropics/claude-code/releases/tag/v2.1.358)
is pinned by [executable digest](agent-native-baseline-2.1.358.json) for
macOS arm64. The signed local executable matches the [prompt captures](../../scripts/tests/prompt_session_358.py).
Its digest differs from the macOS arm64 checksum in the [2.1.358 release manifest](https://downloads.claude.ai/claude-code-releases/2.1.358/manifest.json).
Replays require the captured digest. Use the App CLI built against this runtime. The fixtures use a
loopback provider, temporary directories and dummy authentication. They
exercise the execution path without making a live model call.

## Scope

The 36 [earlier scenarios](agent-2.1.348.md) retain their original fixture
IDs and digests. Nine more scenarios exercise the child request itself with
explicit Bash, Read, Glob and Grep selection, disabled and custom Git
attribution, standard and short tool descriptions, and a route where the
environment uses a system turn but the Agent listing uses reminder tags.

- The child derives its built-in role, tool descriptions and assignment
  position from the selected provider route. A Mod can change that route.
  Rerendering uses the admitted tools and does not grant new capabilities.
  A fork keeps the parent's history and Git policy.
- Model-facing tool results and the SDK event stream are separate checks.
  The foreground SDK and [session row](session-task-agent-2.1.358.md) carry
  ordered UTF-16 lengths for the indented report and its surrounding text.
  Explore and Plan can omit the continuation trailer. The checker validates
  the original sections before replacing generated identifiers and durations.
- The SDK role, built-in identity, consent filename and configuration
  directory follow the host. Agent input schemas retain the native model
  and effort examples. The host keeps its own guide, provider profiles and model
  aliases, Fusion, coordinator mode, permissions and registered tools. The
  reference-only catch-all and documentation agents stay out of its catalog.
  A fork checks the whole inherited request with that roster policy, plus
  the original launch and fork directive byte for byte.
- A legacy Task call keeps its original name in the SDK. The next native
  request replays the call as Agent when that is the registered name.
  Denying an individual role still blocks the launch and records the refusal.
  Background completions use the same public agent ID in the launch, SDK
  and model notification. The task registry retains its internal key.
- Parent comparisons cover every request with an explicit tool pool. The
  unrestricted default catalog depends on which integrations are installed.
  That probe still checks the Agent and SendMessage definitions, SDK roles
  and event stream. The checker retains raw whole-request counts for all
  scenarios, including this one.
- The [host comparison](../../scripts/tests/headless-fixtures/agent-host-358.mjs)
  predicts host bytes using the reference and branding constants. It handles
  the SDK identity, built-in role, consent filename, Agent and Bash paths,
  absent Monitor, registered-shell search, model-neutral image wording and
  the built-in guide and status line entries in the initial roster.
  User text, custom role bodies, tool parameters and schemas remain intact.
  Device identity must remain stable throughout each session. Before
  masking generated values the checker links report text across the SDK
  and provider, and checks the notification ID and duration against the SDK.
  It reports raw bytes and device-only comparisons separately. It checks
  the roster at every SDK initialization, including background wakes and
  custom roles. Other SDK inventories follow the 2.1.348 host policy.

The shared CLI compatibility version also feeds the provider header, SDK
initialization on this revision and new native session rows. Updating this
pin leaves the App package version, existing history, credentials and the
selected provider untouched. Historical replay fixtures keep their original
versions.

## Reproduce

From this repository set `NATIVE` and `CANDIDATE` to absolute executable
paths. Run the following with Bash.

```bash
set -eu
work=$(mktemp -d)
export CANDIDATE
node -e 'const c = require("./scripts/tests/headless-fixtures/harness-config.example.json")
c.command = process.env.CANDIDATE
process.stdout.write(JSON.stringify(c))' > "$work/harness.json"
ids=$(node --input-type=module -e '
import {agent358Probes} from "./scripts/tests/headless-fixtures/agent-358.mjs"
console.log(agent358Probes.map(p => p.id).join(","))')
node scripts/tests/headless_native_differential.mjs \
  --baseline docs/parity/agent-native-baseline-2.1.358.json \
  --lifecycle-probes --only "$ids" --execute "$NATIVE" \
  --harness-config "$work/harness.json" --output "$work/live" \
  --timeout-ms 60000 || test -s "$work/live/report.json"
node scripts/tests/agent_347_compare.mjs "$work/live" > "$work/agent.json"
node --test scripts/tests/headless-fixtures/*.test.mjs scripts/tests/headless-byte-compare.test.mjs
cargo test --locked -p core -p agent -p tasks -p llm-runtime -p tool-api -p tool-file -p tool-agent -p orchestrator \
  -p harness-runtime --features harness-runtime/desktop --lib -- \
  native_358_agent prompt_child_mod_rewrite headless_child headless_git \
  agent_headless_347 gate_on_removed_type split_glob_patterns
```

The generic differential reports entire process, HTTP and storage captures.
The focused checker exits nonzero on a missing scenario, a failed receipt
or a required byte difference. Use the six [local inbox checks](agent-2.1.348.md)
to exercise actual peer delivery. Interactive apps, remote peers, live
accounts, billing and model quality require separate verification.
