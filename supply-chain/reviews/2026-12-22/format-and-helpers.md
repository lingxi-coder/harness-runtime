# Formatting, type conversion and target selection

Single source review by Codex (AI), 2026-12-22. Each assessment covers a specific crates.io library or delta for its documented purpose. I checked the target archive SHA-256 values against both project Cargo.lock files and compared the contents of every archive member to Cargo's extracted registry copy. I reviewed both manifests and library sources for full audits, plus the changes to manifests and source for the delta. No package adds a build script. Dependencies, including optional proc macros, and all caller code require separate review. Local probes used rustc 1.98.1 on aarch64-apple-darwin offline. There was no second reviewer, cross-platform run, Miri run or exhaustive feature test.

## cpubits 0.1.1

Archive 15b85f9c39137c3a891689859392b1bd49812121d0d61c9caf00d46ed5ce06ae.

The no_std library defines a width constant and declarative macros. The helper appends negative conditions for earlier matches so that the caller's selected items or expressions are emitted once. Explicit 16, 32 and 64 settings take priority in that order. Fallback uses pointer width with a 64-bit preference for wasm32 and ARM v7, customizable via enable_64_bit. Unsupported cases can fail compilation. These are arithmetic implementation choices. Never infer ABI sizes from them. Use trusted macro inputs and consistent cfg settings across the build. No dependencies, runtime probing, unsafe code or host access.

Two unit tests and five doctests passed. Recompiled the library and a consumer with each override and confirmed the selected unsigned type's BITS matched CPUBITS in the full three-arm form. A separate isolated 16-only shorthand failed macro expansion with an unexpected comma. This is a compile-time limitation.

## downcast-rs 1.2.1

Archive 75b325c5dbd37f80359721ad39aca5a29fb04c89279657cffdda8736d0c0b9d2.

The blanket implementation converts Any values by identity. The generated owned conversions check type identity through Any before converting Box, Rc or the synchronized Arc. The subsequent unwrap uses the same concrete type under the blanket implementation. A failed check returns the original handle. Reference and mutable-reference conversions rely on the standard checked downcasts and preserve the borrow. Reviewed the generic, associated type, bound and concrete syntax paths. Type parameters are constrained for Any and the synchronized conversions require thread-safe values. The library denies unsafe code, uses no external dependencies and does no I/O. Use trusted macro inputs and a target supporting the required atomic pointer operations for Arc.

Both default and no-default-features builds passed 20 unit tests, two integration tests and three doctests each.

## anstyle-wincon 3.0.11

Archive 291e6a250ff86cd4a820112fb8898808a366d8f9f58ce16d1f538353ad55747d.

Reviewed the stream implementations, ANSI path, Windows bindings and examples. Delegation through Box and mutable references preserves stream ownership. ANSI output writes optional colors around a single potentially partial payload write. Returned counts refer to payload bytes. Unsanitized payloads can control terminals. Caller policy must handle untrusted bytes and errors after a partial side effect, including possible color leakage or duplication on retry.

Windows stdio uses locking and caches initial colors or failures separately per stream. The console functions borrow handles without taking ownership and reject null. GetConsoleScreenBufferInfo receives writable, properly typed zero-initialized console data and results are consumed only on success. SetConsoleTextAttribute takes the packed attributes by value. The two nibbles encode the color bits and intensity. Other console flags may be lost and cached colors may be stale after redirection. The standalone set-wincon example has an incorrect background assignment and intentionally leaks a lock on its process path. Neither example is part of the library.

A macOS consumer checked unchanged plain output, red foreground and blue background escapes with reset, and a two-byte partial write. Windows behavior was assessed from source only.

## displaydoc 0.2.5 to 0.2.6

Base 97369cbbc041bc366949bc74d34658d6cda5621039731c6310521892a3a20ae0. Target 1ac70aa55017e108007fbaf5aa0f54b021c98f92ff8af59d42eda9da96e3dd4f.

The base SHA-256 matched the local crates.io sparse index. The configured Google supply-chain main audits.toml snapshot (SHA-256 3d933832eb671c4c470ccead30df5ab4321a62f7848115206adf282a50ddb0ea) carries Manish Goregaokar's full safe-to-deploy review for 0.2.5. Only that standard criterion is needed.

Reviewed changes to attr.rs, expand.rs, lib.rs, tests and packaging. The proc macro trims lines, strips leading asterisks, preserves internal newlines within block docs and joins consecutive doc literals with spaces. A blank literal normally aborts expansion or stops collection under ignore_extra_doc_attributes. Unsupported nonliteral docs may also fail expansion. Extra text or field references can now appear in formatted errors, so review trusted source annotations for unintended sensitive output. The expansion now uses sorted map iteration and allows unused variables and assignments locally. The format parser remains unchanged. No new unsafe code, host access or runtime dependency. The added pretty_assertions dependency is for development. Release metadata does not run on dependency compilation.

An offline derive consumer checked consecutive doc lines with field substitution and truncation at a blank under ignore_extra_doc_attributes.

## itoa 1.0.18

Archive 8f42a60cbdf9a97f5d2305f08a87dc4e09308d1276d28c869c684d7777685682.

Full review of the no_std integer formatter, including lib.rs, u128_ext.rs, test cases and benchmark. The only optional library dependency is no-panic. No I/O, global mutable state or allocation is needed for conversion.

The internal sealed trait limits buffer casts to primitive integer implementations. Every associated buffer has alignment one and fits the 40-byte MaybeUninit array. Pointer-sized implementations delegate to the matching fixed width. Unsigned output needs at most decimal digits of MAX. The signed bound has room for the absolute minimum's digits and a minus sign at each supported width, including i64 where negative magnitude has at most 19 digits. unsigned_abs handles MIN. Each backwards write fills a contiguous suffix. Zero has a specific single-digit path. The suffix alone becomes a borrowed str and contains only ASCII digits and an optional minus. These bounds also justify the unchecked unreachable length branch.

Groups of four are peeled only with at least four digits, then a pair and any single remaining digit. u8 skips large constants through short-circuiting. I exhaustively checked the shift and multiplication for division by 100 against integer division for all 0 through 9999. Thus both lookup pairs are under 100 and both byte indices stay in 0 through 199. In the wide path, up to two fixed sixteen-digit chunks fill 23..39 and 7..23, including leading zeros. The remaining prefix fits its assigned space, at most seven digits after two chunks.

For division by D = 10^16, the source multiplier M satisfies M times D minus 2^179 = 630438908198912, positive and below 2^51. For n below 2^128 the upward error in n times M divided by 2^179 is below 1/D, so flooring gives the exact quotient. Consequently the subtraction yields a remainder below D. In mulhi each partial product of 64-bit halves plus a single 64-bit carry fits u128. Carrying the low product into the first cross term, then its low half into the second, yields the two carries added to the high product. Even the bound (2^64 - 1)^2 plus twice (2^64 - 1) fits u128.

A debug and optimized consumer compared formatting against standard decimal output with a reused buffer. Cases included all 8- and 16-bit values, powers of ten through 10^38 and their neighbors, wide extrema and 100000 deterministic samples cast across signed and unsigned 32-, 64-, 128-bit and pointer widths. Larger domains were sampled.
