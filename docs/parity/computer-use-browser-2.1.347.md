# Computer Use and Harness Browser compatibility with Claude Code 2.1.347

The reference is the [December 14, 2026 release](https://github.com/anthropics/claude-code/releases/tag/v2.1.347).
The [release manifest](https://downloads.claude.ai/claude-code-releases/2.1.347/manifest.json)
lists 325,017,088 bytes for Darwin arm64. The local binary matched SHA-256
`5dc9dac5dede526b8c9fc7b8cceebc3c8b731f0bf705ba59b569897412894e57`.

## What was compared

| Surface | Reference and checks | Limits |
| --- | --- | --- |
| Browser | The signed executable returned 20 MCP descriptors over stdio. A local dummy provider observed those 20 tools sent by the CLI in locale order. A second configuration matched the 15 supported tools, both directly and through ToolSearch. The Rust test checks the encoded object bytes and their order for both modes. | The loopback test registers the official server as `browser-oracle` because the builtin name is reserved. The canonical name is tested separately. |
| Computer Use | The 2.1.347 binary supplied instruction text, tool and result strings, and policy identifiers. The descriptor generator checks 555 unchanged fragments and five replacements or splits. It generates 76 distinct descriptors across 36 profiles. | This executable uses Bun AOT. The unbound `--computer-use-mcp` returned an empty list. Object layout, ordering and helper behavior are reconstructed using the last available JS builder from pinned 2.1.337. This is weaker evidence than an authenticated 2.1.347 capture. |
| Native images | Independent Swift/AppKit encodes of eight synthetic PNGs exercise the display and window encoder paths and window zoom. A real ScreenCaptureKit test compares two 8×8 marker patches and the full static fractional zoom JPEG. | The controlled reference is a local implementation. Dynamic desktop pixels and all possible color profiles remain outside the comparison. |

The serialized Chrome MCP list has SHA-256
`1ca002c3ea61a4a9b7609a8551aa7c8e45683713ef5329a708d6b45f4b50c74b`.
The exact tool array sent under the test name hashes to
`801900dbc9258338b032d38ae71b6fd3722d524b8ab9c624b85aa0d7732ed0a1`.
The corresponding 20 entries using the canonical prefix hash to
`cd60a7d4dbe6ee68f52c989fb84c24f597bfe74234eeafe93650a67b3f81bdab`.
These are hashes of tool arrays only.

The 15-tool comparison excludes the five unavailable names with the CLI's
`--disallowedTools` option. With tool search enabled, the first request has
zero browser definitions. The loopback provider then asks ToolSearch for all
15 names. The next request contains all 15 definitions with
`defer_loading: true`. The CLI may interleave a `DeferredToolPlaceholder` with
these entries. The oracle checks the original bytes in order and hashes the
browser objects alone, joined with commas inside JSON array brackets.
The Rust codec test requires the following hashes using the canonical prefix.

| Browser definitions | UTF-8 bytes | SHA-256 |
| --- | ---: | --- |
| Direct | 20,857 | `6c414628d50b6c3f3f22f36bc20429fe69fc10e7066de4397c6759cd098a4cca` |
| After ToolSearch | 21,172 | `a6064cce222e7742a0fb91f832555eaca2db5db7de6b5b2293c27ace23cb5fe7` |

## Runtime behavior

The selected prompt policy controls browser discovery. Claude-native requests
receive the supported `mcp__claude-in-chrome__*` members. Other requests retain
the portable `browser` tool. ToolSearch uses the same request context. The
in-process owner retains the browser selected by the user and checks session,
tab and site permissions for each operation, including every step of a batch.
The browser owner never supplies native desktop capabilities.

Desktop exposes 15 browser tools. These cover session tabs, navigation,
page text, accessibility trees, element lookup, forms, pointer and keyboard
actions, screenshots, batches, connection status, page JavaScript, diagnostics
and viewport resizing. JavaScript, console and network diagnostics and viewport
emulation require the existing full-CDP opt-in. Diagnostics start on the first
read. Element search uses accessibility names and roles. Coordinates refer to
the full CSS viewport. The adapter reports an inline-only screenshot when
`save_to_disk` is requested.

The selected local browser host has no account-wide pairing or upload and
recording flow. `switch_browser`, `select_browser`, `file_upload`,
`upload_image` and `gif_creator` remain in the reference fixture only. Browser
guidance uses the applicable sections from the binary. It omits unavailable
recording instructions and references to an assumed browser. Forced navigation
that discards edits, modifier clicks, and sensitive form fields remain blocked.
Extension-dependent output and the complete system prompt were not matched
against a signed-in Claude session.

The full macOS Computer Use profile has 41 members. The AX-only profile has
39, and foreground-only has 24. Newly advertised `app_zoom` retains the last
full frame for later actions. `app_focus` requires a full grant. Drag accepts
a bounded path and validates the points before input. The 30- and 50-result
Computer Use instruction variants are each 5,072 UTF-8 bytes. Host-specific
app lists, preferred-mode suffixes and other platforms were not live-tested.

## Reproduce the checks

Run from the Runtime root. The three Computer Use oracles verify the full
hashes of both binaries before evaluating isolated JS or reading native
literals. The Chrome wire check uses a fresh home directory and a loopback
provider. It enumerates tools without operating a browser.

```sh
ref="$HOME/.local/share/claude/versions/2.1.347"
support="$HOME/.local/share/claude/versions/2.1.337"
node scripts/tests/browser_347_oracle.mjs "$ref" --check --wire
node scripts/tests/computer_use_protocol_347_oracle.mjs "$ref" "$support" --check
node scripts/tests/computer_use_permissions_347_oracle.mjs "$ref" "$support" --check
node scripts/tests/computer_use_outcomes_347_oracle.mjs "$ref" "$support" --check
cargo test --locked --offline -p tool-computer-use --lib
cargo test --locked --offline -p platform-macos-computer-control --lib
cargo test --locked --offline -p harness-runtime -p tool-api -p llm-runtime -p orchestrator \
  --features harness-runtime/desktop --lib -- computer_permission_rules registry::tests:: \
  tool_search_view_ mcp_instructions connected_computer_use native_computer_descriptors prompt_policy_tests::
```

Use the [Swift image reference](../../crates/platforms/macos-computer-control/examples/fixtures/native-jpeg/README.md),
[owned window fixtures](../../crates/platforms/macos-computer-control/examples/fixtures/raw-background/README.md)
and [controlled display comparison](../../crates/platforms/macos-computer-control/examples/fixtures/native-capture/README.md)
for the four opt-in checks. The real fixture run verified background drag,
keyboard input, window focus, zoom, a move from a disposable Space and balanced
mouse events. The foreground app, cursor and fixture text remained unchanged.
The static 381×240 zoom matched all 8,679 bytes, SHA-256
`232ad19b4849bba507c76f530fdd8e521c2a58c24e300c8a7b07b6086adb6bde`.

In the App checkout, the Electron host tests run from `apps/electron`.

```sh
node --import ../../packages/bridge-client/node_modules/tsx/dist/loader.mjs --test \
  test/browser-extension.test.ts test/browser-integration.test.ts test/browser-diagnostics.test.ts
npm run typecheck:node
```

The real browser runner is `apps/electron/scripts/browser-real-acceptance.mjs`.
The two runs used Chrome for Testing 156.0.8078.4, the unpacked extension and
the native relay with fresh temporary profiles at scale factors 1 and 2.
Each passed 14 checks. The relay, extension and Rust tool tests are separate
from signed Desktop package acceptance.
