# windows-targets 0.52.6

Codex (AI), single review on 2026-12-18. Registry SHA-256 `9b724f72796e036ab90c1021d4780d4d3d648aca59e491e6b98e725b84e99973` matched both lockfiles. Reviewed the archive inventory, normalized Cargo manifest and all Rust code in src/lib.rs. The package has no build script or native payload. Cargo selects import packages by architecture and ABI including GNU LLVM triples and ARM64EC via x86_64 MSVC.

The no_std macro only declares external functions. Regular Windows uses the fixed windows.0.52.0 import library and preserves the ABI and optional symbol name. Other regular targets discard link metadata. The raw-dylib variant uses verbatim DLL names. On x86 it requests undecorated imports and forwards the ABI. On other architectures that variant hardcodes the C ABI, so callers must use C-compatible declarations there. Neither workspace enables windows_raw_dylib in its Cargo or workflow configuration.

Both graphs consume this through windows, windows-core, windows-result, windows-strings and windows-sys. An offline consumer using the system ABI and a renamed GetCurrentProcessId declaration type-checked against an unsafe system function pointer on the Mac host and x86_64-pc-windows-gnu. No native calls or Windows execution were tested.

Assessment is safe-to-deploy for this declaration package. Consumers must provide trusted libraries, correct ABI and signatures. Separate target import archives and dependent crates are outside this review.
