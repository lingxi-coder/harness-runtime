# Windows link declaration review, 2026-12-18

Codex (AI) reviewed the exact registry archives, including the Cargo targets, conditional dependencies and all shipped Rust source. No independent second review was performed. The hashes below match both product lockfiles. Each of these two packages has only src/lib.rs as executable source. Neither has a build script, procedural macro, object library or runtime initialization.

## windows-link 0.2.1

SHA-256 `f0805222e57f7521d6a62e36fa9163bc891acd422f971defe97d64e70d0a4fe5`.

The exported declaration macro requires literal library and ABI arguments. Its two Windows branches forward the ABI, optional symbol name and caller declaration, using verbatim raw-dylib linkage. Only x86 requests undecorated imports. The non-Windows branch drops the library and link name and emits only the external declaration. This is appropriate for type checking and does not provide a non-Windows implementation. There is no library lookup or external call by the crate itself. The caller must choose trusted DLLs and supply correct symbols, calling conventions and types. The exact declaration helper supports safe-to-deploy within this scope.

## windows-targets 0.53.5

SHA-256 `4945f9f551b88e0d65f3db0bc25c33b8acea4d9e41163edf90dcd0b19f9069f3`.

Under windows_raw_dylib, this package delegates to windows-link. For regular Windows builds it emits declarations against the fixed windows.0.53.0 import library, preserving the ABI and optional link name. The non-Windows branch discards link metadata and retains the ABI. Cargo selects target support by architecture, environment and LLVM ABI, with ARM64EC using the x86_64 MSVC package. The facade has no code for validating native declarations. The exact macro package supports safe-to-deploy under the caller requirements above. Architecture-specific archive contents and their build scripts require separate audits.

## Checks and exclusions

On rustc 1.98.1, I built the libraries and type checked a no_std consumer using the following declaration and assignment against each. Targets were x86_64-pc-windows-gnu, x86_64-pc-windows-msvc and aarch64-pc-windows-msvc in ordinary and raw mode, plus aarch64-apple-darwin in ordinary mode.

```rust
dependency::link!("kernel32.dll" "system" fn GetCurrentProcessId() -> u32);
pub fn declaration() -> unsafe extern "system" fn() -> u32 { GetCurrentProcessId }
```

These are compiler metadata checks. They do not exercise the Windows loader or test the x86 branch at runtime. As controls, windows-targets 0.48.5 and 0.52.6 yielded E0308 in the raw mode probe on all three Windows targets. Their non-x86 raw branches hardcode extern "C". Those versions are excluded from these records.
