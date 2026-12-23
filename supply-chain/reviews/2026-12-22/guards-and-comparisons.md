# Guard and comparison package review, 2026-12-22

Codex (AI), single reviewer. I checked each exact registry archive SHA-256 against both projects' Cargo.lock files and matched the complete regular file set and contents against Cargo's extracted source excluding .cargo-ok. I reviewed the manifests, Rust implementations and test paths. The libraries have no dependency, build script, network, file or process access, or FFI. The conclusion for each is safe-to-deploy subject to the specific limitations below. Testing used rustc 1.98.1 on macOS ARM64 and does not establish every target, application behavior or compiler correctness.

## scopeguard 1.2.0

Archive SHA-256 `94143f37725109f92c262ed2cf5e59bce7498c01bcc1502d7b9afe439a4e9f49`.

I inspected src/lib.rs with and without use_std, both manifests, the in-module tests and the example. The example includes panic and a local file write in a separate function, outside the library. The defer macros create local guards and evaluate the body when the matching strategy runs. The standard library strategies check thread panic status at drop. A custom strategy can execute arbitrary consumer code.

The private value and closure fields use ManuallyDrop. In Drop both ptr::read operations move initialized fields out into local variables before calling strategy code. No intervening user operation can unwind midway through extraction. Manual storage prevents duplicate field destruction. On a false decision or a strategy panic, ordinary local destruction cleans up both. On a true decision FnOnce takes ownership. into_inner suppresses the containing destructor before reading the value and destroying the closure, so a panic during closure destruction leaves the local value to unwind. The unsafe Sync implementation requires a Sync value. Shared references expose only that value via Deref and Debug, with no shared access to closure state and no stored strategy instance. Debug can expose the guarded value. Mutation requires exclusive access.

All eight standard-feature and three feature-disabled unit tests passed. I also linked separate std and no_std library builds into a consumer with a deliberately panicking strategy caught via catch_unwind. The value and captured resource dropped once each. I tested sharing a guard by reference across a scoped thread with a closure capturing a non-Sync Cell by reference, then disarming it by consuming the guard. No Miri run. Guards may be forgotten, abort skips unwinding, and a panic during cleanup while unwinding can abort. Consumers cannot make memory safety depend on the cleanup running.

## num-cmp 0.1.0

Archive SHA-256 `63335b2e2c34fae2fb0aa2cecfd9f0832a1e24b3b32ecec612c3426d46dc8aaa`.

I reviewed Cargo.toml, src/lib.rs, and the ordering harness in src/tests.rs. No unsafe code. The five implementation families are direct primitive comparisons, pointer-width delegation, lossless widening, mixed signedness with a sign guard, and bounds-checked integer versus floating point. I checked the cast pair tables and macro branches in both directions. Where an integer cannot always round trip through a float, an exclusive power-of-two upper bound and inclusive lower bound protect conversion of the truncated float. The tuple comparison first compares integer values, then resolves any fractional part against the truncated float. NaN is unordered and unequal. The optional u128 versus f32 case uses positive infinity as the exclusive upper bound because all finite positive f32 values fit.

The normal default library built without lint overrides. The upstream tests declare an undocumented test-only method under deny(missing_docs) and failed to compile as-is. I capped lints at warn solely for the test binary, without changing source or project CI. The subnormal test and the pairwise equivalence-class ordering test then passed, including signed zeros, NaNs, infinities, precision boundaries and integer limits. The optional i128 feature retains a legacy compiler feature attribute. Its source was inspected but neither that configuration nor the 32-bit branch was exercised.
