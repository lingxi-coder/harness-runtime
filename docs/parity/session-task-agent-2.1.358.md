# Session, Task and Agent delivery in Claude Code 2.1.358

The [2.1.358 release](https://github.com/anthropics/claude-code/releases/tag/v2.1.358)
was exercised on macOS arm64 using the app executable pinned in
[the prompt capture](../../scripts/tests/prompt_session_358.py).
The mock provider runs on loopback. The capture uses a disposable home,
a fake credential, a tool-free child, and an explicit list of five allowed tools.

Run each capture with a new output directory. Only the four named fixtures
under scripts/tests/fixtures belong in source control. The temporary directories
also contain raw HTTP headers, prompts and machine-specific context.

~~~sh
python3 scripts/tests/lifecycle_358.py "$(command -v claude)" /tmp/lifecycle-bg
python3 scripts/tests/lifecycle_358.py "$(command -v claude)" /tmp/lifecycle-fg --foreground
cargo test --locked -p session --test session_rows_348_test
cargo test --locked -p tool-task -p tool-agent -p orchestrator --lib 358
~~~

## Comparisons

- lifecycle_358.jsonl contains the parent and child user and assistant rows
  from the default background launch and cold continuation. foreground_358.jsonl
  contains the foreground result. The session test reserializes all 33 lines
  both with the original key order and after deleting the order receipt and
  reversing the extension fields. Dynamic values are inputs to that comparison.
- The task test executes eleven calls in one store, including an owner,
  a dependency, completion, and missing IDs. It compares the ordered structured
  results and exact model text before request-specific reminders.
- Agent tests render launch and completion messages using recorded IDs and
  durations. The foreground report includes a supplementary character and a
  line break. The transcript records UTF-16 section lengths only when the
  structured single report and the rendered frame agree.
- resumed_results_358.jsonl contains twelve tool results checked against raw
  byte spans of the resumed HTTP request. The replay test compares the content
  after applying the observed token reminder. This tests placement and
  separators independently of the selected provider's budget.
- notification_358.json contains the resumed notification text and its duration.
  Both a registry wake and cold replay check the non-human provenance header.
  A recorded task turn advances the turn counter without replacing the last
  human prompt. Matching text alone cannot establish task provenance.

## Boundaries

LingXi keeps its branded storage, IDs, tool and permission policy, provider
profiles, Fusion, TaskOutput, Mods, and queued attachment delivery. Native
standalone rows are recognized during replay. The existing delivery sidecar
continues to carry product-specific state. These checks do not compare entire
independent sessions, request journals, the CLI event stream, UI, remote
agents, or provider-specific usage fields. The fixtures are selected rows,
not complete transcripts for external import.

## Full capture and import check

Pass a platform-separated list of the parent JSONL paths from the disposable
captures to the existing session integration test. On macOS, use the following
after the two capture commands above.

~~~sh
SESSION_348_JSONL="$(printf '%s:' /tmp/lifecycle-{bg,fg}/config/projects/*/*.jsonl | sed 's/:$//')" \
  cargo test --locked -p session --test session_rows_348_test -- --ignored --nocapture
~~~

The five local captures (three default and two explicit foreground) had
251 typed messages and 311 side records in total. The check re-encodes each
original file byte for byte, then imports an independent history copy and
checks the selected chain, message bodies, tool receipts and source immutability.

On import, prompt snapshots, environment, model, agent listing and token
reminder attachments become inert markers retaining the original row identity
and attachment type. Unknown attachments remain ineligible. A standalone
task notification retains non-human provenance without the source run ID.
It cannot establish a user conversation on its own. An imported history
intentionally differs from the source file.
