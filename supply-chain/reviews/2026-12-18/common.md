# Registry source review, 2026-12-18

Reviewer is Codex (AI). This is a single review. No independent second review was performed. The scope is the exact crates.io archives below, their Cargo manifests, shipped Rust entry points, and documented API behavior. The SHA-256 of each archive was checked against both Cargo locks. Dependencies, compiler, host and consumer code require their own review. The probes used rustc 1.98.1 on macOS ARM64.

## jiff-tzdb-platform 1.0.0

Archive SHA-256 `dc65b284afcfa8f6cf189c7274c805505314a7ab975c60e1f548bff56525420e`.

The package has a single library target, no build script, and no other executable source. Its entire implementation in lib.rs declares no_std and publicly re-exports jiff_tzdb. Cargo's dependency selection controls whether the proxy is present. No wrapper code parses dates or handles files, environment variables, system time, memory or native interfaces. I compiled the library against locked jiff-tzdb 1.0.0 and exercised both a UTC lookup and a missing zone via the public re-export. Both behaved as expected. Time zone contents and lookup implementation belong to the separate jiff-tzdb package. The proxy supports safe-to-deploy within that boundary.

## new_debug_unreachable 1.0.6

Archive SHA-256 `650eef8c711430f1a879fdd01d4745a7deea475becfb90269c06775983bbf086`.

I inspected src/lib.rs, examples/simple.rs and tests/check.rs. There are no dependencies or build script. This no_std macro selects a debug panic or an unsafe call to core::hint::unreachable_unchecked. Both branches are type checked. The macro does not insert an unsafe block. The hidden re-export keeps the underlying function unsafe. The empty arm recurses through an unqualified macro name, so consumers must keep the intended macro in scope. The message expression is only evaluated on the debug branch. In optimized code a reachable call is undefined behavior. The consumer must prove unreachability and cannot rely on message side effects. The debug panic test passed, the optimized example took the reachable branch, and a separate optimized compile without an unsafe block was rejected with E0133. I did not execute an invalid unchecked call. The package supports safe-to-deploy under the documented unsafe contract. This does not establish that a particular downstream call site satisfies it.

## num 0.4.3

Archive SHA-256 `35bd024e8b2ff75562e5f34e7f4905839deb4b22955ef5e73d2fea1b9813cb23`.

I inspected src/lib.rs and all manifest feature branches. There is no build script. This no_std facade contains only public re-exports. The bigint and BigRational public names depend on alloc or std, and Float on libm or std. Re-export modules forward items from the six component crates. The serde, rand and math features affect those dependencies. No arithmetic, memory management, FFI, filesystem or runtime initialization is implemented by the facade. An offline consumer checked integer overflow via checked_pow, range summation and BigInt addition. The facade supports safe-to-deploy. Its dependencies require separate assessment including arithmetic and resource bounds.

## visibility 0.1.1

Archive SHA-256 `d674d135b4a8c1d7e813e2f8d1c9a58308aee4a680323066025e53132218bd91`.

I inspected src/lib.rs, tests/downstream.rs and the normalized manifest. The proc macro forbids unsafe code. It parses one visibility and one item with syn, rewrites only vis on twelve enumerated item kinds, then emits that item. Other kinds return a compile error. The optional nightly feature includes the shipped README as documentation. No external process or additional input is used by the macro itself. As designed, a caller can expose an item to a wider audience, so visibility changes and enabled feature sets must be reviewed at call sites. An offline consumer successfully called a private function annotated pub(crate), and applying the attribute to an impl produced the expected rejection. The separate packaged downstream test invokes Cargo with fixed arguments in downstream_crate, a directory absent in the archive. That test cannot run there and was not used as evidence. The library supports safe-to-deploy for trusted source inputs. Treat the downstream test as requiring a trusted Cargo executable and fixture directory.
