# SDK and protocol ownership

Identify the caller, host and dependency revision first. In the product
checkout use `Cargo.lock` and `scripts/lib/runtime_source.py` to locate the
actual Harness, llm-client and Mobile Linux sources. A neighboring checkout
can be on a different revision. Check exported symbols, enabled features
and a matching example before giving imports or signatures.

## Embedding a Rust Agent

The Cargo package is `harness-runtime`. With the `engine` feature its public
API includes `Harness`, `HarnessBuilder`, `SessionService` and `LifecycleService`.

- If the host already implements both services, use
  `HarnessBuilder::new(session, lifecycle).build()`. The builder wraps the
  supplied services. Runtime startup remains the host's responsibility.
- With the `desktop` feature, the re-exported async
  `build_harness(config, output, permissions)` assembles Desktop services
  from `DesktopConfig`, `Arc<dyn OutputStream>` and `Arc<dyn PermissionGate>`.
- Use `harness.session()` to get a handle. `run(input, cancel).await` takes
  `RunInput` and a `CancellationToken`. Handle events, questions, permission
  decisions and the returned turn outcome. Stop admitting work, finish
  outstanding turns and inspect `harness.shutdown().await`.

Verify against `crates/runtime/{Cargo.toml,src/lib.rs,src/api.rs,src/desktop/sdk.rs}`.

## Other callers

| Need | Contract to inspect |
| --- | --- |
| Model requests and streaming | [Models](models.md) and the pinned `lingxi-llm-client` provider interfaces |
| Native product client | Harness `crates/client/src/protocol` with product `packages/bridge-client` or `packages/mobile-ffi` |
| Guest process on Mobile | [Mobile Linux](mobile-linux.md) and its platform wrappers |
| Internal Local App requesting Agent work | [Local Apps](local-app.md), official AG-UI 1.0 profile, native grants and `crates/local-app/src/v2/agent/protocol.rs` |
| Agent calling app operations | Desktop app-owned MCP or optional Mobile WebMCP |
| Connected service or reusable instructions | MCP for tools, Agent Skills for instructions and resources |
| Data integration | [Datasets](datasets.md), versioned Data service contract and typed resource references |
| Inter-Bot work | [Bot router](bots.md) for local tasks, published delegation rules for team Bots |

Bridge and native FFI are host interfaces. Their presence in source does
not make them public network endpoints or grant a model the corresponding
tools. Keep credential capture, trusted approval and lifecycle with the host.
