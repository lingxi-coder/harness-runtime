# Local memory and Dream in Claude Code 2.1.358

The signed macOS arm64 executable has SHA-256
`3d2258f595959d3fc8034b80c91dde095774637dbaddc791b21f5013c35e1763`.
The capture scripts check the executable before running it. The tests use
disposable homes, synthetic files, fake credentials and a loopback Messages
provider. Rust tests read the checked-in captures offline.

## Coverage

| Fixture in `scripts/tests/fixtures` | Observations |
| --- | --- |
| `memory_358.json` | 106 foreground requests. Eight prompt and activation cases, 49 index cases, nine Reads, ten Write/Edit notices, 18 named roles and 12 requests in two resumed sessions. |
| `memory_workers_358.json` | 64 scenarios, including 32 extraction directives and 21 Dream directives. Also checks activation, cadence, locks, turn limits, tool errors, update notices and index writes. |
| `memory_worker_read_358.json` | Six Read refusals, each observed in both extraction and Dream. |
| `memory_selector_358.json` | Three scenarios with three relevance requests, two post-tool reminders and single-word controls. |
| `memory_toggle_358.json` | Four sessions of four turns each. Live settings changes and restarts use the same expected switch notices. |

The [2.1.347 comparison](memory-2.1.347.md) describes the original
foreground cases. New captures include pre-quoted Markdown, empty lines,
control characters, mixed project instructions and memory, replacement,
removal, unchanged state and re-adding an index. One persisted instructions
attachment can render two separate text blocks. The index is quoted after
truncation and sanitation. Its stored contents stay unquoted. The Rust
comparison checks the line break introduced by an adjacent user message
on resume as well as the absence of one between the two blocks.

The 64 [previous worker scenarios](memory-workers-2.1.347.md) produced the
same records on 2.1.358. In particular, the local Dream body still uses the
2.1.319 template. Rendering tests use captured session order. Filesystem
admission tests compare session membership because directory enumeration
order is platform dependent. Read refusal tests preserve the permission
decision and check the model text for disabled tools, blanket rules and
path rules.

The selector sends the file inventory and the user query separately on
Anthropic Messages. It reuses consumed query/answer pairs within the same
session, model, profile and inventory. The tests cover the schema, 2,560
output-token budget, independent cache breakpoints and exact post-tool
placement on standard and system-message routes. The selected filename
must resolve to a unique scanned candidate. The host rechecks the root
and file identity and redacts secrets before surfacing file content.

For a native session with a saved prompt and an unchanged memory directory,
a toggle preserves the initial system instructions. A change relative to
the last announced state produces a typed critical reminder when the
original prompt included memory. Live store access and worker cancellation
still follow the current setting. Repeated settings produce no duplicate.
The restart test compares switch notices with an empty index. The separate
foreground resume cases exercise index deltas.

## Reproduce

Run from the runtime checkout. Pass the absolute path of the reference
executable in `CLI`. Node and Python 3 need a local loopback port and a
pseudo-terminal. The plugin tests also require Bun on the search path.
The two original script names retain their 347 suffix for
the older captures. The verified binary selects the fixture version.
Only `--refresh` updates captures.

```sh
node scripts/tests/memory_347_oracle.mjs "$CLI" --check
node scripts/tests/memory_workers_347_oracle.mjs "$CLI" --check
node scripts/tests/memory_workers_347_oracle.mjs "$CLI" --check --worker-read
node scripts/tests/memory_workers_347_oracle.mjs "$CLI" --check --selector
node scripts/tests/memory_toggle_358_oracle.mjs "$CLI" --check --resume
cargo test --locked -p memory -p tasks -p core -p orchestrator -p agent -p tool-file -p llm-runtime -p permission -p sidequery --lib --no-fail-fast -- memory dream inventory instruction_announcement tool_result_reminder selector pending_reminders context_announcements consumed_reminder_recovery
cargo test --locked -p memory -p tasks -p orchestrator --test memory_storage_319_test --test prompt_assemble_test --test prompt_memory_block_test --test memory_seed_read_state_test --test nested_memory_discovery_test --test streaming_vs_batched_equivalence_test --test auto_dream_registry
```

## Boundaries

The comparison checks the named fields, roles and block boundaries. It
preserves whitespace, Unicode and trailing separators. Temporary paths are
replaced by fixed fixture paths. Product and project-instruction names use
the host branding where applicable. Provider-specific metadata, full HTTP
envelopes, live model choices, the interactive memory editor, cloud stores,
team services, Windows shells and packaged clients are outside this check.

The host keeps its configured memory activation policy, selected provider
and model, general tool permissions, and transient recall policy. The
selector probe explicitly enables the reference rollout. Subsequent
requests may differ because the host does not persist recalled file bodies
in the main transcript. Other provider protocols retain their own message
normalization and schema support. Split system prompts, named agents and
store changes retain their host-specific prompt refresh behavior.
