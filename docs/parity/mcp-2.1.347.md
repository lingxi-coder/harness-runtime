# MCP compatibility with Claude Code 2.1.347

The reference is the [December 14 release](https://github.com/anthropics/claude-code/releases/tag/v2.1.347).
The [pinned baseline](headless-native-baseline-2.1.347.json) records the Darwin arm64 executable and the checksum of its [release manifest](https://downloads.claude.ai/claude-code-releases/2.1.347/manifest.json).

## Wire behavior

* The ordinary MCP transports share a serializer for numeric requests, raw probe and listen frames, and the initialized notification. It retains the original JSON parameters, including lone UTF-16 units. The generic JSON-RPC codec and embedded SDK controls keep their own representations.
* Stdio and HTTP default to protocol discovery. The explicit legacy setting, feature flags and denylist still apply. Subscriptions have independent `listen:N` IDs. Tool progress uses the router's numeric request ID.
* Startup discovery and later refreshes share cursor tracking and bounded list retries. A failed later page discards the accumulated prefix before retrying. A non-resumable HTTP stream that ends without answering `tools/list` releases that request and cancels it after replacement. The retry path accepts only catalog methods.
* Each live connection subscribes before the initial lists. Its receiver transfers with the connection generation at publication. This includes lazy upgrades. Resource helpers on the headless route read the current connected catalog.
* The native headless projection groups typed server instructions and deferred names with the initial environment, projects the ToolSearch schema and reference result, and orders builtins before MCP tools. The original transcript remains available for resume. The strict CLI catalog excludes the implicit macOS computer server unless the user selects its owner.
* The companion CLI change forwards explicit MCP allow and deny rules through the normal permission gate. The rules are local to the invocation. Managed-only and restricted sessions ignore CLI grants.
* Stream-JSON hosts can answer SDK controls while CLI servers connect. Startup exposes actual pending states, waits for publication of the tool and prompt catalogs on the first user turn, and refreshes the init frame. Its server rows use the same provenance and status as `mcp_status`. Text resource controls place `mimeType` before `text`.

## Reproduce

Build the matching LingXi App CLI against this runtime. Use a new output directory for each run. The runner accepts optional case names after that directory.

```sh
node scripts/tests/mcp_347_live.mjs "$CLAUDE_347" "$LINGXI_CLI" "$OUTPUT"
```

The runner verifies the reference hash. For each case it starts two reference processes followed by the candidate with an isolated home, the same working directory and a dummy loopback provider. The local peer records incoming stdio bytes or HTTP body bytes. The runner checks that the expected call reaches the peer once and compares the captured messages, definitions, results and server instructions. It also checks the SDK server rows, ordered MCP tool names and the connected resource response. It saves complete request bodies and first differing byte offsets.

The report retains the original peer and provider byte differences. A second peer comparison substitutes only the known product identity in `clientInfo`. A second provider comparison omits the generated device ID. LingXi continues to identify itself to MCP servers. The default-tool case also records the wider differences in host tools and agent or skill descriptions. Its MCP checks cover every MCP definition, the instructions, results and peer exchange.

Coverage is limited to the recorded cases. HTTP headers, other process output, OAuth exchanges, external providers, other platforms and interactive host features are outside this live byte comparison.
