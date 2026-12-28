# Bash sandbox compatibility with Claude Code 2.1.358

The oracle pins the signed macOS arm64 app executable for the
[2.1.358 release](https://github.com/anthropics/claude-code/releases/tag/v2.1.358).
It verifies the signature and the executable SHA-256
`3d2258f595959d3fc8034b80c91dde095774637dbaddc791b21f5013c35e1763`
before capturing requests. The standalone download has a different digest.

## What changed

* The reminder renders the network deny list as `denied`. Internal host facts
  still use `deniedHosts`. Allowed domains stay out of the network row.
  An empty deny list is omitted, while an explicitly empty socket list appears.
* Desktop folds `sandbox.filesystem.ask` into the initial read restrictions.
  The backend cannot prompt to reopen individual paths. A restricted path
  remains subject to the existing read rules for the session. In relaxed mode
  the reminder describes configured read restrictions as unenforced.
  In native macOS Bash results a matching Seatbelt file-read event and
  reported failure identify the pending path. The outermost matching ask
  directory supplies the message, independent of declaration order. A deny
  on that directory or an ancestor suppresses the message. Denying a child
  still leaves the parent pending. The read remains blocked in all cases.
  The diagnostics store retains raw events, including the compatibility
  probe from `cat` which is omitted from the model output.
* Bash validates host spellings before a command can request a network grant.
  Numeric shorthand, IPv4 aliases, NAT64, and unspecified addresses have
  distinct diagnostics. The schema itself is unchanged. Refinement errors
  alone retain their formatted JSON through 4,000 UTF-16 units. Beyond that
  point they use a grouped display. Parameter errors and refinements have
  independent display limits.
* On macOS the standalone CLI returns status version 3. The sibling
  `apps/cli/host/tests/cli_sandbox_358.rs` checks 34 status configurations,
  19 unsupported operations and argument errors, and 16 help invocations.
  The tests check both streams including final newlines and exit codes.
  Help uses the host's executable name. The refusal message uses the host's
  temporary-directory variable. Unsupported commands never run the payload.

## Request checks

The loopback fixture receives 83 requests per binary. It uses a disposable
home, a dummy account, a fixed response sequence, `printf ok` and reads of
disposable files. No model account or remote inference is required.

* 23 profiles include disabled, bare and no-Bash sessions, credential presets,
  read exceptions, pending file access, network and socket policies, Apple
  Events, local binding, relaxed filesystem mode and lean prompts including
  Sonnet and Opus 5.6. Check the serialized input schema, property order, tool
  presence, and absence of inline sandbox guidance in the Bash description.
* 20 profiles have an active reminder. Standard requests check placement and
  the complete wrapper. Lean requests check the sandbox section through its
  temporary-files bullet. The portable comparison hashes the section and the
  filesystem row separately. It substitutes known home, configuration, debug
  and per-user temporary paths, the product name in two fixed phrases, and
  the host-owned write-deny list. It checks the read restrictions, read
  exceptions and writable paths in order. The optional live Rust replay
  instead supplies the captured host facts and product label and checks
  the full section's UTF-8 length and SHA-256. It reconstructs only the number
  of entries omitted by the reference's 50-item truncation.
* 19 `allowed_domains` cases check the error flag, the exact input-validation
  wrapper and its contents or the output of `printf ok`. A separate trailing
  system reminder is excluded.
* Six file reads cover a control, an ask path with and without stderr,
  an explicit deny, both on
  the same path, and a child of an ask directory. They compare the error
  flag and text with only the temporary working directory replaced.
  Use absolute paths for cross-host comparisons. Relative paths in inline
  settings resolve from LingXi's settings directory (the working directory
  here). The reference stages inline settings under its own temporary root.
* Two five-turn resume sequences check the original cached schema, reminder
  placement, the disabled text and counts of `1,1,2,2,3` and `0,1,1,2,3`.
  Permission decisions continue to use the current policy.

## Reproduction

Run from the Runtime root with Node and Cargo. Use a CLI built against the
Runtime under test. The host must permit loopback sockets and nested Seatbelt.
Only the pinned reference can refresh `scripts/tests/fixtures/sandbox_358.json`
by appending `--refresh` to the first Node command.

```sh
work=$(mktemp -d /private/tmp/sandbox358.XXXXXX)
ref="$HOME/.local/share/claude/versions/2.1.358"
node scripts/tests/sandbox_358_oracle.mjs "$ref" "$work/reference"
node scripts/tests/sandbox_358_oracle.mjs "$LINGXI_CLI" "$work/lingxi" --lingxi
cargo test --locked --offline -p tool-shell -p orchestrator -p harness-runtime \
  -p tool-api --features harness-runtime/desktop --lib sandbox --no-fail-fast
cargo test --locked --offline -p sandbox -p sandbox-runtime --lib
SANDBOX_358_CAPTURE="$work/reference/live.json" cargo test --locked --offline \
  -p orchestrator --lib sandbox_358_live_reminder_digests -- --ignored
(cd ../lingxi-app && SANDBOX_358_CLAUDE="$ref" cargo test --locked --offline \
  -p cli --test cli_sandbox_358 -- --include-ignored)
```

These comparisons cover the macOS headless contract. Host-specific files and
application identities, the rest of the request, interactive approval,
Windows provisioning, Linux execution and live classifier service behavior
are outside the byte comparison.

A literal trailing `2>/dev/null` on a simple read-only command leaves its
read-only classification intact. The permission policy still checks the
original command for explicit denials and approval rules. The sandbox still
blocks the pending read. With stderr discarded, the model receives only
`Exit code 1`.
