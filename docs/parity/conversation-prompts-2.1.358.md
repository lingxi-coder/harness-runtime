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
Sonnet and Opus 5.6 each have their own tail. Unchanged text continues to
come from its original versioned template.

The fixture stores native and host digests. The two provider-owned prefix
blocks stay outside the body comparison. The only body substitutions are
the product name, the project instructions filename, one absolute memory
directory with its trailing separator, the product availability line and
the model-switch clause of the fast-mode line. The host validates the
selected model before enabling fast mode. The generator leaves whitespace
intact, and the memory path check requires exactly one directory.

The tool checks cover the file and task descriptions in both styles and
33 cases for the native print catalog. The file descriptions retain
LingXi's registered-shell and provider-neutral image wording. Catalog
comparisons substitute the branded configuration directory for Agent and
Bash. The catalog records the reference shell's ten-minute default. On a
live request the registered tools retain the host's actual timeout, workflow
instructions and watch options. Default print sessions apply the shared
wording without selecting a different tool set or schema. Bash receives
Monitor guidance only when Monitor is available. Bare sessions and explicit
tool lists keep their own examples. Reminder wording follows the route's
actual support for mid-conversation system messages.

The Claude Chat role, generic provider templates, project instructions,
session appends, product-specific tools and Skills remain host-owned.
The Claude bundle version invalidates older prompt snapshots on resume.
The prior [bundle migration](conversation-prompts-2.1.319.md) documents
the alternate rewrite and component fixtures. Interactive UI, remote
feature flags, entire HTTP requests, packaged apps, dedicated compaction
prompts and live model responses are outside this comparison.

## Reproduction

Run from the Harness Runtime root. The first command requires the pinned
executable and a new output directory. It uses loopback only. Omit the
binary to verify retained captures. Pass `--write` only to refresh the fixture.

```sh
python3 -B scripts/tests/prompt_session_358.py /path/to/new-captures --binary "$HOME/.local/share/claude/versions/2.1.358"
python3 -B scripts/tests/tool_prompts_319_check.py
cargo test --locked -p core -p tool-file --lib prompt
cargo test --locked -p tool-file --test file_tool_contract_322 --test tool_prompts_319
cargo test --locked -p orchestrator --lib prompt
cargo test --locked -p orchestrator --test 'prompt_*' --test source_prompt_ingress --test queued_prompt_batch_test --test user_prompt_submit_block_test --test current_alignment_mod_tool_wire_295
cargo test --locked -p test-harness --test parity_prompt_byte_locks
```
