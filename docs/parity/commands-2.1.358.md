# Slash commands in Claude Code 2.1.358

The command registry, terminal help and SDK initialization have different consumers. Keep their projections separate. A compact menu label must not replace the detailed model prompt, and an SDK hint can require an argument that is optional in the terminal.

## Reference captures

All probes used a temporary workspace, an isolated home and config directory, strict MCP configuration, and a dummy credential. Initialization used the local response to `/agents`. Argument expansion used a loopback Messages endpoint. There was no live model or account in these comparisons.

| Surface | Evidence | Comparison |
| --- | --- | --- |
| SDK control response and system init | `crates/runtime/tests/fixtures/native_commands_358/initialize.jsonl` | 44 native descriptors, followed by the slash, terminal and skill arrays. Compare serialized objects including key order. |
| Interactive help | `crates/test-harness/src/parity/fixtures/interactive_commands_358.txt` | 80 names and labels from the Commands tab, in order. Columns are separated by a tab. The capture omits terminal styling, padding and the selection marker. |
| Positional arguments | `docs/parity/slash-arguments-2.1.358.json` | 115 calls to a local skill with indexed placeholders. Keep empty words, shell punctuation and UTF-16 code units. |
| Bundled prompts | `crates/command-api/tests/fixtures/bundled_358.tsv` | 27 cases across nine commands. Compare UTF-8 byte length and SHA-256 of the prompt body after the stated host substitutions. |
| Local review | `crates/command-api/src/builtins/bundled/code_review_358.tsv` | 98 SHA-256 digests of the first UTF-8 review prompt by effective model and arguments. The interactive test also compares six consecutive turns across both aliases. |

## Local Code Review

The reference is the signed arm64 Claude Code 2.1.358 executable with SHA-256 `3d2258f595959d3fc8034b80c91dde095774637dbaddc791b21f5013c35e1763`. For each TSV row, run `/code-review` or `/review` in print mode in a fresh Git repository with one uncommitted line. Use the model in column one and the arguments in column two. Hash the first review text block in the loopback Messages request, preserving its final newline and all internal whitespace. The expected digest is in column three. The SDK starts each invocation with default choices, even within one input stream.

In an interactive session, both aliases remember the last explicit effort and finding limit. Preloading leaves those choices alone. The comparison accounts for the host instruction filenames and config directory, and excludes the separator newline before a separate agent reminder. PR targets and flags are prompt inputs only. The stack cases cover an explicit target and a branch with no resolvable stack.

The comparison ends at the background launcher. The host fork requires a previous assistant turn and adds its own context. These tests do not exercise that fork, subsequent model passes, cloud review, or posting changes to GitHub.

## Product behavior

- The unrestricted headless CLI with `--tools default` selects the native SDK command profile. A change in the wire version does not change command selection. The native SDK profile retains the additional `lingxi-api`, `document-authoring`, `artifact-design`, `plan-artifact` and `create-bot` skills. Other profiles keep product-specific provider guidance and branding.
- The upstream heap dump and two private server launchers have no corresponding host implementation. The SDK comparison excludes exactly `heapdump`, `__remote-workflow` and `workflow-launch-exec`. Compare the remaining 41 descriptors in order. The terminal list is unchanged. The slash and skill arrays include the five product extensions.
- Product account management, provider and model choices, cron availability, approval gates and session skill policy remain host-owned. Static help uses LingXi paths and keeps host-only rows. The interactive host adds live plugins, skills and platform capabilities. Project commands named `review` take priority over the bundled alias. Removing a disk override restores the original descriptor and its order.
- File-backed prompts omit the temporary native skill directory header. The bundled comparisons cover the body and shipped resources only. The host keeps its settings paths and permission validator, and recurring jobs keep their seven-day lifetime. Doctor uses local diagnostics and a scoped prompt audit without the provider's installation and upgrade steps.

## Verification

From the Runtime root, the offline tests run without a reference installation.

```sh
cargo test --locked --offline -p command-api --features builtin-handlers
cargo test --locked --offline -p client --features slash-hints slash_argument_hint
cargo test --locked --offline -p test-harness --test parity_help_render --test parity_slash_commands
cargo test --locked --offline -p harness-runtime --features desktop --lib headless::run::init_command_projection
cargo test --locked --offline -p harness-runtime --features desktop --lib headless::run::initialize_commands
```

With the pinned local arm64 CLI, the following commands recheck the captures. The argument probe checks the binary digest in its fixture.

```sh
node scripts/tests/headless-fixtures/commands-358.mjs /path/to/claude
node scripts/tests/slash_arguments_358.mjs /path/to/claude
```
