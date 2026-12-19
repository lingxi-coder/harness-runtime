# Local file memory in Claude Code 2.1.347

The [2.1.347 release](https://github.com/anthropics/claude-code/releases/tag/v2.1.347)
matched the npm latest tag on 2026-12-15. The reference is the macOS arm64
CLI with SHA-256 `5dc9dac5dede526b8c9fc7b8cceebc3c8b731f0bf705ba59b569897412894e57`.
The comparison uses the CLI's outbound Messages requests to a loopback fixture provider.
It needs no account, API service or model output.

## What is compared

| Cases | Observed bytes | Rust coverage |
| ---: | --- | --- |
| 8 | Standard and lean memory sections, forced rewrite capability, settings, environment priority and bare mode | `native_memory_347_system_bytes_and_activation` |
| 45 | Complete automatic index reminder or its absence, including Markdown comments, frontmatter, Unicode, tags, large files and truncation | `native_memory_347_eager_index_matches_full_reminders` |
| 9 | Numbered Read results, including ranges, blank lines, EOF and age warnings inside and outside the active store | `native_memory_347_read_age_is_model_only` |
| 10 | Write and Edit advisories at both thresholds, including their placement inside a tool result or in a separate system message | `native_memory_347_write_notices_reach_their_own_result_once` |
| 18 | Main-thread named role, scope note, directory, index, overrides and tool-name order | `native_memory_347_named_role_and_resumed_scope_match_captures` |

The fixture records SHA-256 and UTF-8 byte length for long sections and exact
text for short results. The script checks strings against the serialized request
body before comparing them. Temporary path prefixes are replaced with fixed
paths, keeping the final separator. For branded prompt text it records both
the reference digest and a host digest after the existing `CLAUDE.md` to
`LINGXI.md` and `Claude Code` to `LingXi` substitutions. Model names in the
fixture select test cases. Production keeps the selected provider, profile,
model and configured home.

The general index is admitted through the 4 MiB instruction-file loader.
The named role reads its raw index separately, retaining YAML and comments.
Both use the 200-line and 25,000 UTF-16-unit limits. A named role chooses
`agent-memory/<name>/` under the configured home for user scope or the
project's branded directory for project scope. Local scope uses
`agent-memory-local/<name>/` under the latter. The host keeps its bounded
10 MiB read guard for role files. The largest role input tested is 4 MiB plus
one byte. Read age hints affect model text only. A typed post-tool notice
is projected on the outgoing request using the successful tool call ID.
Replay rebuilds its association from the stored hook attachment.

## Reproduce

Run from the runtime root with an installed reference executable and the
workspace's Rust toolchain. Node must be able to bind a loopback port.

```sh
node scripts/tests/memory_347_oracle.mjs /absolute/path/to/2.1.347 --check
cargo test --locked -p memory -p tasks -p tool-file -p orchestrator -p core -p agent -p llm-runtime --lib --no-fail-fast memory
cargo test --locked -p memory -p orchestrator --test memory_storage_319_test --test prompt_assemble_test --test prompt_memory_block_test --test memory_seed_read_state_test --test nested_memory_discovery_test
cargo check --locked -p harness-runtime --no-default-features --features desktop
```

Only `--refresh` rewrites the fixture. Two independent captures produced
`173f46aad4f915d5f3c21a0d665f298b2f389f9c4c392455246c145c1047a40f`.
The .319 storage corpus supplies some inputs. All expected request bytes in
`scripts/tests/fixtures/memory_347.json` come from 2.1.347.

## Limits

These checks cover the selected memory fields. Whole API envelopes, unrelated
token reminders, provider-specific billing text, interactive `/memory`, cloud
and team features, live model decisions and device builds are outside the
comparison. The child-role context test exercises the local Rust builder.
Native role captures use the main-thread `--agent` option. The print-mode
captures do not start automatic extraction or Dream. The separate
[2.1.347 interactive comparison](memory-workers-2.1.347.md) covers both workers.
