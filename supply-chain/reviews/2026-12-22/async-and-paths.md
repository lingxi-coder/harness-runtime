# Path lookup, asynchronous utilities and a foreign type macro

Single source review by Codex (AI), 2026-12-22. No independent second review. Scope is the named crates.io package or delta for normal documented use. The dependencies, callers, platform libraries, compiler, and supply chain of any deployment require their own assessment. For each named target I compared its registry archive SHA-256 with both project Cargo locks, then matched every archived file byte-for-byte against the extracted Cargo registry copy. Base archive hashes matched the local crates.io sparse index. I compared the entire file inventory, Rust sources and manifests for each delta, including changes to test sources. Cargo-generated development lockfiles, revision metadata and changelogs are not the application dependency graph or deployed code.

The base records are exact safe-to-deploy entries from the projects' existing upstream peers. I checked the Bytecode Alliance Wasmtime main supply-chain/audits.toml (SHA-256 25bcdfa9e6a41b7140d3a503a14f8530183f3affe677f7fb50fc3a19e1beaa49) and Mozilla supply-chain main audits.toml (8387880f1b28b4b559556570ad6e2ee24502dd340dd2613bbf38ad5a7b674337). Bytecode Alliance covers all four futures crates at 0.3.31. Mozilla covers foreign-types-macros at 0.2.3. No publisher trust or wildcard is required.

Validation used a small offline Rust consumer on aarch64-apple-darwin with rustc 1.98.1. The test enabled the thread-pool feature, compiled both proc macros and exercised the behaviors below. I did not test other platforms, perform a stress or model check, test all feature combinations, or certify dependencies based on these probes.

## dirs 6.0.0

Archive c3e8aa94d75141228480295a7d0e7feb620b1a5ad9f12bc40be62411e38cce4e.

I read the library and its four platform modules. No build script, procedural macro, unsafe block or native shim in this package. The public functions return optional paths. The macOS and iOS implementation joins fixed subpaths to a home directory, Windows delegates to known folder queries, wasm returns None, and the remaining platform implementation uses absolute XDG overrides, home-relative defaults, and dirs-sys user directory queries. The library neither executes a resolved path nor creates the target. Shipped tests print paths or test existence. The probe verified cache, data, config and absent runtime locations under an isolated HOME and checked that no home directory was created.

The caller must not treat resolved locations as trusted, unique or confined. HOME may be relative, and absolute paths may contain traversal components or symlinks. The separate dirs-sys dependency reads user settings on some platforms. A malformed XDG file can panic in that dependency, so this audit does not support using such input as an availability boundary. The dirs wrapper itself meets safe-to-deploy for ordinary directory discovery. No assessment of dirs-sys is implied.

## foreign-types-macros 0.2.3 to 0.2.4

Base 1a5c6c585bc94aaf2c7b51dd4c2ba22680844aba4c687be581871a6f518c5742. Target ea5190182e6915eb873ddbc16e23b711b6eb1f9c00a0d0a3a91b5f6228475225.

All three Rust files are identical. The dependency on syn with full syntax support moves from major 2 to 3. The normalized manifest makes target selection explicit and retains the std flag, the proc-macro entry point, quote and proc-macro2. I checked that no extra build target or build script is present. The probe compiled the macro with std and syn 3.0.3. Parsing semantics ultimately depend on syn. Only trusted Rust declarations should select the generated unsafe foreign type, drop and clone implementations and optional Send or Sync promises. I did not exercise live FFI. This manifest-only executable delta meets safe-to-deploy.

## futures 0.3.31 to 0.3.32

Base 65bc07b1a8bc7c85c5f2e110c476c7389b4554ba72af57d8445ea63a576b0876. Target 8b147ee9d1f6d097cef9ce628cd2ee62288d963e16fb287bd9286455b241382d.

Library sources are unchanged. The manifest raises the minimum compiler to 1.71, advances the component dependencies and forwards opt-in spin to futures-util. The default features do not turn it on. The changed tests use standard pinning, captured format arguments and try_recv in place of try_next. The consumer used join!, select! and block_on successfully. This facade delta meets safe-to-deploy. Component behavior, including possible active waiting with spin, requires separate consideration.

## futures-macro 0.3.31 to 0.3.32

Base 162ee34ebcb7c64a8abebc059ce0fee27c2262618d7b60ed8faf72fef13c3650. Target e835b70203e41293343137df5c0664546da5745f82ec9b84d40be8336958447b.

The sole source change inserts a missing space into the existing select! panic diagnostic. The compiler minimum rises to 1.71. The proc-macro implementation, dependencies, branch selection and generated polling behavior are otherwise unchanged. I exercised a ready branch and then a complete branch on the same fused future. The pre-existing panic case still requires handling exhaustion or using a complete branch. This delta meets safe-to-deploy.

## futures-executor 0.3.31 to 0.3.32

Base 1e28d1d997f585e54aebc3f97d39e72338912123a67330d723fdbb564d646c9f. Target baf29c38818342a3b26b5b923639e7b1f4a61fc5e76102d4b1981c6dc7a7579d.

The thread-local entry guard uses a constant false initializer. The local pool switches from pin_mut! to std::pin::pin! with local bindings lasting through polling. The thread pool removes num_cpus, defaults to available_parallelism with a one-thread fallback, and formats worker names by captured variables. The compiler minimum and sibling crates move together. The transition does not introduce new unsafe operations or alter the wake and cancellation paths. Automatic sizing can change resource use under quotas. Applications requiring hard bounds must set a size. The probe exercised block_on, constructed a two-worker pool and verified a spawned future returned a name with the requested prefix and valid worker index. This delta meets safe-to-deploy.

## futures-channel 0.3.31 to 0.3.32

Base 2dff15bf788c671c1934e366d07e30c1814a8ef514e1af724a602e8a2fbe1b10. Target 07bbe89c50d7a535e539b8c17bc0b49bdb77747034daa8087407d655f3f7cc1d.

I inspected the added bounded and unbounded receive paths and the changed tests. try_recv maps the existing next_message result into an item or distinct Empty and Closed errors. The deprecated try_next retains its Option result. Recv holds an exclusive borrow, pins only an Unpin stream and maps poll_next without storing raw pointers or introducing a new wake mechanism. Its FusedFuture status delegates to the stream, so callers should not use it as a one-item delivery receipt. The existing queue internals, atomics and unsafe pop operations are unchanged. The modified tests exercise closure, buffered delivery and size hints, with a worker sending a fixed sequence. I verified empty, cancellation of a pending receive, buffered delivery after sender drop, repeated closed results and unbounded delivery and closure. Backpressure and limits on unbounded queues remain application responsibilities. This delta meets safe-to-deploy.
