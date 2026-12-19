# LingXi CLI sessions and Claude Code 2.1.348

The reference is the [macOS arm64 release](https://github.com/anthropics/claude-code/releases/tag/v2.1.348).
The [pinned binary record](headless-native-baseline-2.1.348.json) includes its SHA-256 and the digest of the [official manifest](https://downloads.claude.ai/claude-code-releases/2.1.348/manifest.json).
The live runner checks the executable digest before launching the reference.

## Opening external history

From the project that produced the transcript, pass its full path to the LingXi CLI.

~~~sh
lingxi --resume /path/to/config/projects/PROJECT/UUID.jsonl
lingxi --resume /path/to/config/projects/PROJECT/UUID.jsonl --fork-session
~~~

The first form creates an independent code session in the active product catalog with the original UUID. Resume the local copy by UUID on subsequent launches. The second form uses a fresh UUID. Both print and interactive modes keep the external file read-only. An occupied destination fails before the first model request. An unmarked file already in the managed catalog remains ineligible for ordinary resume.

The importer checks the project bucket, current workspace, physical file identity, message IDs, parents, tool pairs and code-session ownership. It accepts the tested 2.1.x CLI and SDK envelopes, date and session-context attachments, turn durations and compact boundaries. It rejects unsupported attachments or system entries, mixed sessions, sidechains, unfinished tool calls, conflicting mode records, file rewind and nonpersistent import. Import before creating a truncated fork. File backups, external permissions, live agent state and provider choices never transfer. The local provider and permission settings remain authoritative. The stored historical model and Read decision describe past turns.

## What the comparisons measure

The two executables run separately with disposable configurations, a synthetic account, a scripted HTTP server on loopback, a fixed system prompt and explicit default permission mode.
They use the same model and bare settings in print mode and in real pseudo-terminals.
The suite covers creation, UUID, path and title lookup, ambiguous titles, missing sessions, continuation, branching, resume at a selected message, a real local Read, array input, manual compaction and cold resume.

The strict comparison uses the original serialized HTTP bodies saved by the fixture server.
The optional identity settings are inputs to each CLI before startup.
They never edit a captured request.
The raw comparisons still include every byte of the original identity block.
The product comparison replaces the one exact SDK or terminal role string in the reference and, on the post-compact fixture, the product name in the generated local command notice.
It does not rewrite arbitrary user input. The fixture reports both scores.
The journal test checks the raw hashes on each side and separately recomputes every affected shape, request, message and blob digest from the expected branded inputs.
The SDK greeting reports no inferred subscription. The Anthropic transport fields, active provider selection, automatic compaction and model-specific limits are unchanged by the brand comparison.
A separate report lists the other records by type and the first different byte of each projected message row.

| Check | What is held constant |
| --- | --- |
| Whole HTTP body | The same absolute paths, synthetic installation ID and explicit fork session ID |
| Provider `messages` | The same absolute paths with independently generated installation and fork IDs |
| Native row encoder | 17 print fixtures and 10 additional interactive, Auto and denied Read fixtures, with workspace and config path aliases |
| Live transcript | Raw file and row bytes first, then a separate comparison of shared fields |
| Diagnostics | Exact exit status and raw output, with generated UUID and executable branding differences itemized |

The two identity-controlled runs use an empty directory named `active` for each lane.
After each CLI finishes, the runner archives that directory as `native` or `lingxi`.
The original invocation paths in those archives refer to the temporary directory at execution time.

## Reproduce the checks

Run from the Runtime root with `LINGXI_CLI` pointing to the matching CLI build and `OUT` set to a fresh evidence root.
The native executable defaults to the installed version under `~/.local/share/claude/versions`.
Supply `--native` to select a different path to the same pinned binary.

```sh
python3 -B scripts/tests/session_cli_321_live.py --reference-version 2.1.348 \
  --engine both --lingxi "$LINGXI_CLI" --setup-fake-account \
  --same-paths --fixed-identities --output "$OUT/direct"
python3 -B scripts/tests/session_bytes_348.py --require-product-bodies \
  "$OUT/direct/native" "$OUT/direct/lingxi"

python3 -B scripts/tests/session_cli_321_live.py --reference-version 2.1.348 \
  --engine both --lingxi "$LINGXI_CLI" --setup-fake-account \
  --same-paths --output "$OUT/independent"
python3 -B scripts/tests/session_bytes_348.py --require-shared-rows \
  "$OUT/independent/native" "$OUT/independent/lingxi"

for suite in errors error-formats; do
  python3 -B scripts/tests/session_cli_321_live.py --reference-version 2.1.348 \
    --engine both --lingxi "$LINGXI_CLI" --setup-fake-account \
    --suite "$suite" --output "$OUT/$suite"
done

cargo test --locked -p session
cargo test --locked -p compaction --lib -- autocompact:: prompt::tests::
cargo test --locked -p harness-runtime --features desktop --lib -- \
  headless::session:: headless::stream_json::tests::compact_ headless::queued_commands::tests::
```

## Transcript scope

The [row test](../../crates/session/tests/session_rows_348_test.rs) verifies exact replay, then drops reader key order and reverses the extra fields to exercise the fresh writer.
The nested-fork test checks the original request owner through two generations.
To inspect candidate fixtures from a fresh native capture, run `session_bytes_348.py --extract-rows "$OUT/direct/native"`.
Generated UUIDs and timestamps change on each run.

The [comparison script](../../scripts/tests/session_bytes_348.py) preserves message content and key order.
It reports raw equality separately from a projection that substitutes workspace paths, consistently relabels generated UUIDs across forks and replaces clocks and durations.
The projection omits the generated plan slug, LingXi model profile fields, reasoning selection, logical message ID, fork provenance, attachment exclusion flag and the context usage checkpoint.
The rows themselves retain these fields.
The Read comparison checks the actual permission decision, reason and source, the screening flag, denial fields, model-facing result and raw SDK metadata. The SDK row UUID and timestamp must agree with the durable transcript before either is bound for the separate frame comparison. A missing permission fact stays absent.

Native manual compaction of bare text conversations replays the complete conversation on the first ordinary attempt.
The retained segment uses durable assistant block IDs.
The existing overflow recovery, provider selection and host-specific instructions for injected context are preserved.
The tests use only synthetic profiles and loopback HTTP. Subscription transitions, remote storage and live inference services are outside these checks.

## Read and interactive sessions

Use Python with pexpect and point LINGXI_TEST_XTERM to the local xterm.js entry point. The terminal test types one key at a time and waits for the actual input prompt. It starts new sessions, continues, resumes by UUID, forks, reads a local file and resumes the resulting tool history. It compares the physical HTTP request bytes without rewriting the payload. The report keeps the chronological order separately because the first title request can run concurrently with a turn. The title request uses the selected profile and its small-model role. A user-supplied name suppresses this request.

~~~sh
python3 -B scripts/tests/session_read_348.py --lingxi "$LINGXI_CLI" --output "$OUT/read"
python3 -B scripts/tests/session_terminal_348.py --lingxi "$LINGXI_CLI" --output "$OUT/terminal"
python3 -B scripts/tests/session_terminal_348.py --lingxi "$LINGXI_CLI" --named --output "$OUT/named"
for run in terminal named; do
  python3 -B scripts/tests/session_terminal_bytes_348.py "$OUT/$run" --require-product-bodies --require-shared-rows
  python3 -B scripts/tests/session_journal_348.py --product-identity "$OUT/$run"
done
for access in implicit deny deny-path; do
  python3 -B scripts/tests/session_terminal_348.py --lingxi "$LINGXI_CLI" --output "$OUT/$access" \
    --named --read-access "$access" --cases read read-resume
  python3 -B scripts/tests/session_terminal_bytes_348.py "$OUT/$access" --require-product-bodies --require-shared-rows
done
~~~

Inspect the terminal and the complete physical order separately from the HTTP and message-chain checks.

~~~sh
python3 -B scripts/tests/session_frames_348.py --require-shared-frames \
  "$OUT/terminal" "$OUT/named" "$OUT/implicit" "$OUT/deny" "$OUT/deny-path"
python3 -B scripts/tests/session_order_348.py --require-interactive-metadata "$OUT/terminal" "$OUT/named" "$OUT/deny-path"
~~~

The fork check compares the metadata and checkpoint sequence before the first copied user message. The fixed product owner is checked separately, as are the reference-only route and latch rows. Generated title positions and exact bytes remain visible even when a provider completion races the first prompt. On an initially unnamed session the committed title event moves to the opening header exactly once. A title received after tool discovery stays after the mode records. The comparison counts repeated reference callbacks separately. Existing history and user renames are excluded from this initial publication. Terminal control comparisons record the leading bytes separately, then compare the contiguous startup span through mouse activation and the final restore span through the resume command. Product title and executable substitutions are limited to their respective fields.

The frame report hashes the raw PTY stream and every rendered text buffer. It compares the exact idle editor, permission bar, user input, tool summary and assistant text at their screen coordinates. For completed turns it checks the location of the duration row. Verbs, elapsed time and wall clocks vary between runs. The exit comparison changes only the executable name on the resume command. The inventory keeps the side rows, including mode, title, accounting and file checkpoints. For new named interactive sessions it checks the four consecutive custom title, agent name, mode and permission rows immediately after the fixed product owner. It also compares the exact metadata and tool list bytes on resumed files and forks. Generated titles are reported in the full row inventory. Pass `--require-raw` to the order check to fail on any byte difference.

The interactive CLI selects the alternate screen when supported. Set `LINGXI_TUI_INLINE=1` or `LINGXI_TUI_FULLSCREEN=0` to keep inline scrollback. The product provider, cost, Fusion setup and permission controls stay available. The first fresh Auto terminal records `hasSeenAutoDefaultNotice` in its own configuration without modifying a permission rule.

To check the CLI-selected permission mode, omit the mode value. This lane reports complete raw differences in the Auto classifier context, including text provenance and human-reply identifiers.

~~~sh
python3 -B scripts/tests/session_terminal_348.py --lingxi "$LINGXI_CLI" --output "$OUT/automatic" \
  --named --mode "" --read-access implicit
python3 -B scripts/tests/session_terminal_bytes_348.py "$OUT/automatic" --require-shared-rows --require-product-bodies
python3 -B scripts/tests/session_terminal_348.py --lingxi "$LINGXI_CLI" --output "$OUT/provenance" \
  --provenance --named --mode ""
python3 -B scripts/tests/session_terminal_bytes_348.py "$OUT/provenance" --require-product-bodies --require-shared-rows
~~~

In Auto mode, the CLI uses the committed human prompt and its matching model-visible text. Cold history contributes to the ordered authors. Only prompts from the present launch enter the typed list. Duplicate ordinals are recomputed for the selected history, scoped to the latest tool call. The comparison keeps every byte of the resulting classifier fields.

A quick Read can already be in the event stream when the first request begins recording. A physical dispatch with a server classifier keeps its recorded prefix for the provenance chain, even if the Read event is already buffered. For an unclassified dispatch the CLI peeks without waiting and replays the buffered events. If a real follow-up request has the two expected content hashes and a matching rule rejection, the durable writer can publish both message blobs and the full second request before the tool exchange in the final file. It preserves the original bytes of the exchange and tool inventory. When the first Read belongs to an unbroken initial batch, the tool inventory can precede the typed prompt. The writer checks the prompt digest, attachment parents, owner and request shape before moving that one row. An immediately available complete response includes its empty initial checkpoint in this batch. A complete tool block with the response still open preserves the checkpoint ahead of the inventory. A partial block leaves the committed prefix intact. An unrelated row leaves the inventory next to the call. An observer following the previous file descriptor may already have seen the committed exchange. A changed tail, a different owner or an oversized transcript uses ordinary prefix encoding. This mechanism never changes the permission decision.

The denied Read test has two schedules in the reference. The unmodified run checks both streams and reports a nonzero status on any remaining difference. The receipt-controlled run holds the first tool block at the local HTTP fixture until the initial request is visible in the actual journal. The checker verifies that receipt against the saved prefix, the permission reason, both requests and the referenced message bytes.

~~~sh
python3 -B scripts/tests/test_session_read_journal_348.py -v
python3 -B scripts/tests/session_terminal_348.py --lingxi "$LINGXI_CLI" --output "$OUT/receipt" \
  --named --read-access deny-path --cases read read-resume --wait-for-read-receipt
python3 -B scripts/tests/session_journal_348.py --product-identity --require-read-receipt "$OUT/receipt"
python3 -B scripts/tests/session_terminal_348.py --lingxi "$LINGXI_CLI" --output "$OUT/auto-deny" \
  --named --mode "" --read-access deny-path --cases read read-resume
python3 -B scripts/tests/session_journal_348.py --product-identity --verify-read-schedule "$OUT/auto-deny"
python3 -B scripts/tests/session_journal_348.py --product-identity --verify-read-schedule "$OUT/deny-path"
python3 -B scripts/tests/session_journal_348.py --product-identity "$OUT/automatic"
python3 -B scripts/tests/session_handoff_348.py --lingxi "$LINGXI_CLI" --output "$OUT/handoff"
python3 -B scripts/tests/session_picker_actions_348.py --lingxi "$LINGXI_CLI" --output "$OUT/actions"
~~~

The handoff driver verifies both directions. It continues a LingXi session in the reference client and reopens it in LingXi. It also imports an untouched native file by path, resumes the managed copy by UUID and creates a separate print-mode fork. It checks rejection of unmarked managed files and occupied destinations, original file hashes, historical Read values and the current reply.

Space in the startup picker previews the selected transcript using the product renderer. Enter uses the captured file, and Escape returns to the list. Ctrl+A toggles project scope, Ctrl+B filters by the current branch and Ctrl+R renames the selected session under its writer lease. The extended PTY test includes a second project, two distinct branch values, cancellation, an actual rename and a check that browsing made no provider calls. Sizes reflect real file lengths, including LingXi's mode header.

File-history snapshots in native CLI sessions use the nested record format. Older flat snapshots remain readable. A same-workspace interactive fork carries the selected, empty conversation checkpoints verbatim. Backup authority stays with its source. A nonempty update disqualifies an earlier empty checkpoint. An edited file must have its original source authority before it can participate in rewind. CLI exit metadata is derived from the committed prompt, tool names and current leaf. Additional recovery and accounting records, terminal drawing commands and variable timing can still differ between clients.

The picker driver is `session_ui_321_live.py --reference-version 2.1.348`. Run both engines with separate output directories. The LingXi engine needs `--binary "$LINGXI_CLI" --setup-fake-account`. The ten cases cover navigation, search, committed selection, cancellation, Ctrl-C and empty session stores. Captured terminal bytes retain each renderer's drawing commands, model labels and branding.

For a complete read and rewrite check, set SESSION_348_JSONL to a platform-separated list of untouched fixture file paths and run the following command. Use the main transcript from the resume-file snapshot, before the test inserts a synthetic title with a different whitespace convention.

~~~sh
cargo test --locked -p session --test session_rows_348_test -- --include-ignored --nocapture
~~~

The test routes the file through the typed reader, serializes each chain message, parses and serializes each side record with exact string units and compares the complete byte stream including newline delimiters. The same test publishes a separate mode-bound copy of each capture and compares the selected chain, original messages, parent links and Read permission metadata. This measures preservation of an existing session. Independent sessions have their own timestamps, random UUIDs, product recovery records and host accounting.

The local request journal is scoped to bare CLI calls with an explicit system prompt and an admitted Anthropic Messages route. Its shape includes that system prompt and the tool schemas. It records generation settings, cache breakpoints and content hashes. Local api-request-blob records can contain text from a compaction checkpoint or the exact Read invocation and its denial when the second request overlaps the exchange. The journal excludes provider identity metadata, classifier context and authentication headers. The journal test validates each checkpoint digest, its request membership, and the order of all three record types. The digest check uses sorted object keys, expands scalar message content into text blocks, removes the billing preamble and includes the beta list. Message receipts are linked to the assistant requestRef. Automatic compaction and model routing continue to use the selected provider's limits.


## Independent repeats

Use the same two binaries with separate capture directories for every round. Pass one
\`--round\` group per run to \`scripts/tests/session_repeat_348.py\`. Each group takes
the print session suite, named and unnamed full interactive suites, followed by
manual denied Read, Auto denied Read and manual receipt-controlled Read suites.
The three Read suites include the resume case.

~~~sh
python3 -B scripts/tests/session_repeat_348.py \
  --round "$A/print" "$A/named" "$A/unnamed" "$A/manual" "$A/auto" "$A/receipt" \
  --round "$B/print" "$B/named" "$B/unnamed" "$B/manual" "$B/auto" "$B/receipt" \
  --round "$C/print" "$C/named" "$C/unnamed" "$C/manual" "$C/auto" "$C/receipt"
~~~

The print comparison keeps the order of user rows, request shapes, blobs, receipts,
context and date attachments, and assistant replies. Only SDK context rows with a
verified same-owner parent chain can move behind a plain request. A request carrying compaction checkpoint blobs keeps its attachments before the shape and blobs. Rendering checks
preserve raw PTY hashes, draw counts and screen content. The fixed checks and the
per-run scheduling comparisons are reported separately. Read \`journal_equal\` for
each independent clock race before claiming request-order equality.
