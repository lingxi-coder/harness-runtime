# Headless browser compatibility with Claude Code 2.1.358

The [2.1.358 release](https://github.com/anthropics/claude-code/releases/tag/v2.1.358)
and its [standalone manifest](https://downloads.claude.ai/claude-code-releases/2.1.358/manifest.json)
provide the reference. The oracle accepts two macOS arm64 builds of that version.
The standalone binary has SHA-256
`82c0947e258f28cc8531d6d37fb367f06f2731c9bc06368a54038250c34b8d89`.
The signed app's executable has SHA-256
`3d2258f595959d3fc8034b80c91dde095774637dbaddc791b21f5013c35e1763`.

## Measured surfaces

| Browser data | UTF-8 bytes | SHA-256 |
| --- | ---: | --- |
| Server tools/list array, 20 tools | 26,964 | `1ca002c3ea61a4a9b7609a8551aa7c8e45683713ef5329a708d6b45f4b50c74b` |
| Local tools, direct | 20,857 | `6c414628d50b6c3f3f22f36bc20429fe69fc10e7066de4397c6759cd098a4cca` |
| Local tools, after ToolSearch | 21,172 | `a6064cce222e7742a0fb91f832555eaca2db5db7de6b5b2293c27ace23cb5fe7` |
| Applicable guidance, direct | 3,221 | `7477a50d77b24afd869d5ad7462b87e4cccba4f999f1027b2c20620baa678934` |
| Applicable guidance, deferred | 3,754 | `835ac0e388c484c16bd9ddce6ee2e26c57636cf4c57a5e43cb8051a05575db6f` |

The server list and deferred core query are unchanged since 2.1.347. Reusing
those fixtures keeps the tool identities stable. The new guidance covers
console filtering, blocked dialogs, starting with an empty tab or a standalone
navigation, and preserving tabs that are in use. A new tab is published only
after Chrome commits the blank page in its session group.

The official MCP server runs under the test alias `browser-oracle` because the
CLI reserves `claude-in-chrome`. The oracle checks the original HTTP request
bytes under that alias. It then checks the local CLI's canonical browser
objects and their order against the same descriptors. The table counts just
the browser objects with array delimiters, excluding any intervening non-browser
placeholder. In deferred mode the first request has zero browser definitions.
The guidance measurements exclude the server heading and reminder wrapper.

## Host boundary

With the fixture API key and no eligible Chrome OAuth session, the reference
accepts `-p --chrome` and completes the turn without browser tools. LingXi can
use a browser descriptor supplied by its own host. The final browser switch
wins within one invocation. An inherited `LINGXI_DISABLE_CHROME` opt-out also
removes the descriptor. The switches never install an extension, change the
selected browser, or grant site access. The interactive setup flow is outside
this headless path.

The [existing local browser profile](computer-use-browser-2.1.347.md) exposes
15 tools on native prompt routes. Other routes keep the portable browser tool.
Pairing, switching, file and image uploads, and GIF recording remain unavailable.
Site grants, full-CDP opt-in, tab ownership and cancellation still apply.
These comparisons exclude authenticated Claude extension replies, full prompts
and requests, and packaged Desktop acceptance.

## Replay

Run from the Runtime root against the pinned binary. Pass a LingXi CLI built
with this Runtime to check both sides. The wire checks use temporary homes,
a loopback provider and a dummy account. The three malformed batch inputs
must fail before any browser operation.

```sh
ref="$HOME/.local/share/claude/versions/2.1.358"
node scripts/tests/browser_oracle.mjs "$ref" --check --wire
node scripts/tests/browser_oracle.mjs "$ref" --check --wire --harness /path/to/lingxi-cli
cargo test --offline --locked -p tool-computer-use --lib -- browser::
```

Run the CLI flag tests from the App root with
`cargo test --offline --locked -p cli --lib --test cli_print --test cli_subcommand_stubs -- chrome`.
The real extension test in `apps/electron/scripts/browser-real-acceptance.mjs`
uses an isolated Chrome for Testing profile and the native messaging relay.
Its rendering switches apply only to the test browser.
