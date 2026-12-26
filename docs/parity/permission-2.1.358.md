# Chat permissions in Claude Code 2.1.358

The three Chat choices use the existing wire modes.

| LingXi | Wire mode | Observed behavior |
| --- | --- | --- |
| Ask for approval | `default` | An ordinary read and literal printf run locally. A write or unapproved shell invocation asks. |
| Approve for me | `auto` | The classifier can approve or flag eligible calls. An explicit ask remains a user decision. |
| Full access | `bypassPermissions` | Ordinary writes, protected writes and shell commands can run. Explicit deny and ask rules still apply. |

This comparison does not change the Plan workflow, the other permission modes,
sandbox settings, or the selected provider, account, profile and model.

## Evidence

The [release](https://github.com/anthropics/claude-code/releases/tag/v2.1.358)
and the npm latest tag both identified 2.1.358 when checked. The reference
executable is the macOS arm64 release, SHA-256
`3d2258f595959d3fc8034b80c91dde095774637dbaddc791b21f5013c35e1763`.
The [permission modes](https://code.claude.com/docs/en/permission-modes)
and [permission rules](https://code.claude.com/docs/en/permissions)
describe the public behavior.

Run from the runtime repository with Node 25 and the matching executable.

```sh
node scripts/tests/permission_358_oracle.mjs /path/to/claude
node scripts/tests/permission_358_oracle.mjs --candidate /path/to/lingxi-cli
cargo test --locked --offline -p permission
cargo test --locked --offline -p permission --features bash-ast
cargo test --locked --offline -p orchestrator --lib -- classifier permission denial_kind
cargo test --locked --offline -p orchestrator --test permission_hooks_test
cargo test --locked --offline -p llm-runtime --lib -- classifier safeguard
cargo test --locked --offline -p llm-runtime --test classifier_route_facts
```

The oracle creates a fresh home and work directory for each case, uses a
loopback Messages API fixture and a dummy key, and checks the executable digest
before launching the reference. The candidate uses the same calls and a disposable
provider account. It cannot rewrite the fixture. Each case has its own
provider, working directory, settings, and temporary state. The 52 cases
record the requested rules and tool inputs, synthetic review responses, outcomes
and the model-facing denial text. Paths in the capture are replaced with stable
tokens. The noninteractive CLI denies an unanswered ask. The Rust replay checks
that such a call still reaches Ask, while policy and classifier denials remain
Deny. Explicit `--permission-prompts none` has a separate diagnostic.

The candidate check compares serialized permission fields in insertion order,
including the optional `permission_denied` event, `tool_result_meta`, the
final `permission_denials` list, and the denial sent back to the model on the
next request. It validates generated IDs and timestamps before substituting
stable tokens. The reference emits no denial event for a file rejected by a
path rule. Its error wrapper belongs only on the tool result that the model
receives. An unanswered prompt has `user-rejected` provenance. Disabling
prompts explicitly changes that to a configuration denial with reason
`asyncAgent`. The print transport never requests input or offers a question
tool just because it can publish a denial.

For an unavailable classifier, the result records `auto_mode_unchecked`
on the affected tool call. A missing, skipped, or unavailable verdict uses
`no_verdict`. A session without a check uses `no_check_in_session` and
adds `decision_reason_code` to that call's denial event. A classifier
block or an explicit rule denial carries neither marker.

The two local-review cases set `CLAUDE_CODE_AUTO_MODE_SERVER=0` on the
reference process. Both the fast and thinking requests are captured, with
and without user rules, a deny rule and a session identity. The shipped policy
at bytes `327794672..327826946` decompresses to 97,412 bytes. Removing its
slot markers must reproduce a contiguous portion of the actual system block.
The local template restores those markers to support live trusted settings.
The defaults used in the setup preview come from these slots. The CLI
`auto-mode defaults` command preserves the original external vocabulary.

## Comparison boundaries

The system block is compared after the established `Claude Code` to `LingXi`
and `.claude` to `.lingxi` substitutions. Both the original and the normalized
hash are stored. Approval messages use the local product name. The Rust context
test substitutes host paths, platform and the case-sensitivity flag. The
CLI comparison runs on macOS and substitutes only the varying paths in that
context, including the settings flag root. The default CLI rules JSON is
checked without product-name substitutions. The
reference behavior covers the declared calls and synthetic server verdicts.
It does not test a live classifier's judgment, all possible commands, terminal
rendering, or a packaged desktop or mobile application.
