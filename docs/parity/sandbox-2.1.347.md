# Bash sandbox compatibility with Claude Code 2.1.347

The reference is the signed macOS arm64 CLI from the
[2.1.347 release](https://github.com/anthropics/claude-code/releases/tag/v2.1.347).
The [distribution manifest](https://downloads.claude.ai/claude-code-releases/2.1.347/manifest.json)
gives SHA-256 `5dc9dac5dede526b8c9fc7b8cceebc3c8b731f0bf705ba59b569897412894e57`.
The capture script checks these bytes before running the reference.

## What is compared

* Thirteen request profiles cover disabled, enabled, standard and disabled
  credential presets, partial read exceptions, strict allowlist, locked
  fallback, empty sockets, Apple Events with local binding, relaxed filesystem,
  lean prompts, bare sessions and sessions without Bash. The script compares
  the serialized Bash input schema, including property order, and checks that
  the sandbox reminder never appears in the Bash description.
* Ten profiles produce instructions. Standard requests carry one
  `<system-reminder>` block. For lean requests the comparison ends at the
  temporary-files bullet, before the next bundled section. The portable fixture
  replaces the filesystem line with `Filesystem: <host>` and uses the reference
  product name for the sign-in store. The live Rust replay uses the captured
  filesystem entries and product label, then checks each section's full UTF-8
  size and SHA-256. It recreates only the length of any truncated suffix.
* Eleven `allowed_domains` inputs exercise types, canonicalization, bounds,
  unavailable schema and a valid or empty list. The check covers the text inside
  the input-validation error wrapper or the exact output of `printf ok`.
  The script strips any unrelated trailing system reminder from the result.
* Two five-turn sessions start enabled and disabled respectively. The number
  of accumulated sandbox reminders must follow `1,1,2,2,3` and `0,1,1,2,3`.
  Check the disabled message, the original cached schema and both directions
  of the switch. A snapshot carries presentation state only. The permission
  gate and runner use the current session configuration.
* The sibling CLI test in `apps/cli/host/tests/cli_sandbox_347.rs` compares
  status v3 stdout, including its newline, exit status and stderr against 34
  macOS examples. It also tests an unsupported `sandbox run` invocation.

## Reproduction

Run from the Runtime root on macOS arm64 with Node, Cargo and a signed local
copy of the reference. Use a new directory for each capture. The two CLI runs
use a fixed dummy account, separate working directories and a loopback HTTP
fixture. No model account or paid request is needed. The host must permit
loopback sockets and a nested Seatbelt invocation.

```sh
work=$(mktemp -d /private/tmp/sandbox347.XXXXXX)
ref="$HOME/.local/share/claude/versions/2.1.347"
codesign --verify "$ref"
node scripts/tests/sandbox_347_oracle.mjs "$ref" "$work/reference"
cargo test --locked --offline -p tool-shell -p orchestrator -p harness-runtime \
  -p permission -p tool-skill -p tool-task -p tool-api -p core \
  --features harness-runtime/desktop --lib sandbox --no-fail-fast
cargo test --locked --offline -p sandbox -p sandbox-runtime --lib
SANDBOX_347_CAPTURE="$work/reference/live.json" cargo test --locked --offline \
  -p orchestrator --lib sandbox_347_live_reminder_digests -- --ignored
```

To compare the actual host request, point `LINGXI_CLI` at a CLI built against
the Runtime under test. A released CLI using a different Runtime revision may
produce different bytes. The capture records the tested executable digest in
`binary.json`. Only the signed reference accepts `--refresh` for replacing the
checked-in fixture in `scripts/tests/fixtures/sandbox_347.json`.

```sh
node scripts/tests/sandbox_347_oracle.mjs "$LINGXI_CLI" "$work/lingxi" --lingxi
(cd ../lingxi-app && cargo test --locked --offline -p cli --lib --test cli_sandbox_347 sandbox)
```

## Execution and limits

The default for `autoAllowBashIfSandboxed` is false. A new host list in auto
mode requires an affirmative review of the command and declaration together.
The exception uses a separate command runner, including for background work.
Existing deny rules win. Managed-only lists, strict mode and external proxies
keep the session policy. Generic provider prompts retain their existing
inline guidance. The host continues to resolve the provider and model.

The reference and host have different application directories, task paths,
session IDs, protected files and product names. These remain genuine host
values. Other Bash prose, the rest of the request, OS policy internals,
interactive approval UI, Windows provisioning, Linux execution and a real
classifier service are outside these byte comparisons. The existing backend
withholds credentials for mask rules. It does not implement credential
substitution. A synthetic file test runs through Seatbelt. The zsh startup
version diagnostic is excluded only from display for unrelated commands,
with the underlying raw violation retained.
