# Automatic file extraction and Dream in Claude Code 2.1.347

The [2.1.347 release](https://github.com/anthropics/claude-code/releases/tag/v2.1.347)
was run on macOS arm64. The capture script checks the executable against
SHA-256 `5dc9dac5dede526b8c9fc7b8cceebc3c8b731f0bf705ba59b569897412894e57`
before executing it.

## What was compared

The CLI runs in a pseudo-terminal with a temporary home, trusted fixture project,
synthetic session files and a scripted Messages provider on loopback. One control
uses print mode. The 64 scenarios cover the following overlapping observations.

| Observations | Reference | Rust comparison |
| ---: | --- | --- |
| 32 | Extraction directives, including follow-up turns | Byte lengths and SHA-256 after real file scans, turn selection and cursor advancement |
| 21 | Dream directives | Session list in captured order, both directory spellings, native and branded byte lengths and SHA-256 |
| 7 | Notices on the next user turn | Role, wrapper, line endings, topic escaping, index staleness and Dream removals |
| 4 | Worker policy denials | Full tool-result text, including shell restrictions |
| 4 | Successful index writes near or above the cap | Exact extra text and role for standard and lean routes |

The script checks that the native worker inherits the parent's model, system
and tools, and that the serialized directive occurs on the request. It replaces
only the two temporary directory prefixes with `/fixture/memory` and
`/fixture/transcripts`. Topic modification times are fixed before the next
turn. Rust checks the Dream text with `LINGXI.md` and reverses that spelling
to verify the original `CLAUDE.md` digest as well. Whitespace and Unicode
are significant. The Dream renderer test uses the observed list of IDs. The
scheduler test scans real temporary JSONL files, verifies the selected session
IDs and exercises admission with a test clock and a controlled lock store.

## Activation and outcomes

* An ordinary unconfigured session starts neither worker. The host reads its
  own rollout snapshot. Set `LINGXI_GB_DISK_CACHE_WHEN_TELEMETRY_OFF=1` to
  admit missing values from the active configuration's `cachedGrowthBookFeatures`
  or `cachedFeatureFlags`. The `CLAUDE_CODE_` alias works when the product
  variable is absent. The cache is read only, scoped to the session home and
  never copied into the global snapshot. `LINGXI_DISABLE_FEATURE_FLAGS=1`
  disables both workers.
* Extraction uses the truthiness of `tengu_passport_quail` and the cadence in
  `tengu_bramble_lintel`. The captures distinguish two and three words,
  an unsegmented Chinese prompt, main-thread reads and writes, and the newest
  200 topics. Read-only inventory membership grants no mutation authority.
* Dream requires a strictly boolean `enabled` or `available` in
  `tengu_onyx_plover`. The setting `autoDreamEnabled` can opt in when only
  available, or opt out when enabled. Default thresholds are 24 hours and
  five other sessions. Captures exercise recent and stale sessions, live and
  abandoned owners, fractional thresholds and immediate scan throttling.
  The Rust suite covers the ten-minute throttle and one-hour live lock window.
* The CLI's print control emits neither worker. Interactive `sdk-cli` admits
  extraction only. The scripted tool loops stop at five calls for extraction
  and 50 for Dream.
* An HTTP 400 invalid request produced a terminal assistant error in both
  native forks. The next extraction counted only the new turn and Dream
  retained its lock timestamp. Rust limits this settlement to a provider
  rejection with an empty response in a private memory fork. Hard failures,
  cancellation and rollback have separate Rust tests.

## Reproduce

From the runtime repository, run the following commands with the pinned CLI,
Node, Python 3 and the Rust workspace dependencies available.

```sh
node scripts/tests/memory_workers_347_oracle.mjs /path/to/2.1.347 --check
cargo test --locked -p memory -p tasks -p orchestrator -p agent -p core -p llm-runtime --lib --no-fail-fast -- memory dream tool_result_reminder loop_api_error midstream
cargo check --locked -p harness-runtime --no-default-features --features desktop
```

Use `--refresh` to replace the fixture deliberately. Two independent runs
produced SHA-256 `83652ff48adeb31cfa707790236a9b3ca6b28b07d9a34725e67a3c5e76e602be`
for `scripts/tests/fixtures/memory_workers_347.json`. The
[90 foreground captures](memory-2.1.347.md) use a separate oracle.

## Boundaries

These checks compare selected model-facing fields and the observed worker
lifecycle. They do not compare entire HTTP envelopes, transport retry counts,
the private error's display copy, live model decisions, cloud or team stores,
Windows shell behavior or packaged clients. Hard failure rollback is tested
locally and has no new 2.1.347 cancellation capture.
