# Claude Code 2.1.358 conversation prompts

The reference is the [2.1.358 release](https://github.com/anthropics/claude-code/releases/tag/v2.1.358).
The signed macOS arm64 app bundle's executable reports `2.1.358 (Claude Code)`.
Its SHA-256 is `3d2258f595959d3fc8034b80c91dde095774637dbaddc791b21f5013c35e1763`.
The standalone download has a different digest. The capture script accepts
only the app executable above.

## What the comparison checks

The [fixture](../../crates/orchestrator/tests/fixtures/prompt_session_2_1_358.json)
comes from the CLI's first Messages request with a fresh configuration, a fake
key, disabled feature flags and an isolated loopback server. Each of 24
request model IDs runs with memory off and on. Six models also use the CLI's
default tools and Skills. Two additional captures disable tool deferral to
expose descriptions. The generator rejects unexpected model changes.
The CLI rewrote Opus 4.0 and 4.1 requests to 5.6 during probing, so neither
redirect is treated as a capture for the older ID. LingXi keeps the caller's
selected model, provider and profile.

The Rust tests render the complete Code body, verify the order after Mod
slot projection, and compare SHA-256 over the UTF-8 bytes, including the
initial newline, every separator and the final byte. They also check the
model announcement. The available tools determine the guidance about
dedicated search. The standard and lean bodies share a privacy section.
Fable and Mythos 5.2 share the finishing-work and memory feedback sections.
The captures include Read and Edit in a readable working directory. The
instruction to edit without a prior Read requires a reader, Edit, a request
model that permits it and a positive read-policy decision for the directory.
The wording excludes notebooks and files requiring separate permission.
Edit and Write check the exact canonical path against the owning session's
live Read policy and the tools available on that request. These decisions
are independent across sessions in the same process.
Sonnet and Opus 5.6 each have their own tail. Unchanged text continues to
come from its original versioned template.

The fixture stores native and host digests. The two provider-owned prefix
blocks stay outside the body comparison. The only body substitutions are
the product name, the project instructions filename, one absolute memory
directory with its trailing separator, the product availability line,
the model-switch clause of the fast-mode line and the narrower Edit
exception on Fable and Mythos 5.2. The host validates the
selected model before enabling fast mode. The generator leaves whitespace
intact, and the memory path check requires exactly one directory.

The tool checks cover the file and task descriptions in both styles and
33 cases for the reference catalog. These metadata tests are independent
of the CLI's registered tool set. The file descriptions retain
LingXi's registered-shell and provider-neutral image wording. Catalog
comparisons substitute the branded configuration directory for Agent and
Bash. The catalog records the reference shell's ten-minute default. On a
live request the registered tools retain the host's actual timeout, workflow
instructions and watch options. Native Unix print sessions with the default
tool selection and an available Bash tool use shell search. The system body
and advertised tools share that decision. Explicit search opt-ins, restricted
registries, main agent definitions, bare sessions and sessions without Bash
keep their search tools. Monitor instructions require an available Monitor.
The live Workflow example assigns one verifier per reviewer while preserving
the host's authoring guide and size setting. Reminder wording follows the
route's support for mid-conversation system messages in print, embedded
and Side Chat sessions.

The Claude Chat role, generic provider templates, project instructions,
session appends, product-specific tools and Skills remain host-owned.
The Claude bundle version invalidates older prompt snapshots on resume.
The prior [bundle migration](conversation-prompts-2.1.319.md) documents
the alternate rewrite and component fixtures. Interactive UI, remote
feature flags, entire HTTP requests, packaged apps, dedicated compaction
prompts and live model responses are outside this comparison.

## Production request comparison

The [request check](../../scripts/tests/prompt_request_358.py) starts the
App CLI against a loopback Messages server, using an isolated home and a
temporary provider account. It records the first POST after CLI parsing,
account and model selection, tool registration, prompt assembly, deferral
and provider serialization. The server supplies a scripted response.
The check requires one Messages request per run, the requested model ID,
the expected role and one model announcement. It compares the complete
decoded prompt as UTF-8, without trimming or reflow. Only the single
absolute memory path can vary, ending in `/memory/` in the reference and
`/memdir/` in the host.

The SDK requires an explicit output budget for the Sonnet 4.0, Mythos 5
and Mythos 5.2 IDs used here. The harness sets 32,000, 64,000 and 128,000
tokens respectively through the CLI environment and checks the values
against the reference POST. It does not change provider defaults.

The 65 body comparisons include 48 explicit tool requests, six defaults,
two `--tools default` requests, two with deferral disabled, two batched
requests with `--no-stream` and five with Read explicitly allowed.
For Fable and Mythos 5.2 the default policy
requires a Read, so the entire exception paragraph is absent. The five
additional runs require the qualified paragraph. Two further requests
check that explicitly selected search tools survive and that denying Bash
leaves Glob and Grep available. Disabling slash commands also excludes the
empty Skill tool from the print catalog.

Every shared tool description in each pair is checked. Only shared prompts
are compared across products. The host keeps its local agent directory,
provider-specific web and file behavior, Skill topic loading, shell
capabilities, scheduling policy, worktree behavior and inline workflow
guide. Host-specific workflow and scheduling sections have separate byte
locks. The default host defers ScheduleWakeup and does not enable Monitor.
The comparison with deferral disabled covers ScheduleWakeup. The Monitor
description and its conditional Bash hints have separate Rust tests.

## Reproduction

Run from the Harness Runtime root. The first command requires the pinned
executable and a new output directory. It uses loopback only. Omit the
binary to verify retained captures. Pass `--write` only to refresh the fixture.

```sh
python3 -B scripts/tests/prompt_session_358.py /path/to/new-captures --binary "$HOME/.local/share/claude/versions/2.1.358"
python3 -B scripts/tests/prompt_request_358.py /path/to/new-product-captures --reference /path/to/new-captures --cli "$APP_CLI" --report /path/to/verification.json
python3 -B scripts/tests/tool_prompts_319_check.py
cargo test --locked -p core -p permission -p tool-file -p tool-shell --lib -- prompt read_auto_allow read_waiver stale_recovery read_requirement
cargo test --locked -p tool-file --test file_tool_contract_322 --test tool_prompts_319
cargo test --locked -p orchestrator --lib prompt
cargo test --locked -p orchestrator --test 'prompt_*' --test source_prompt_ingress --test queued_prompt_batch_test --test user_prompt_submit_block_test --test current_alignment_mod_tool_wire_295 --test file_read_state_authority_test
cargo test --locked -p test-harness --test parity_prompt_byte_locks
```

Set `APP_CLI` to the executable built with this Runtime revision. Omit
`--cli` to replay a retained set of product requests.
