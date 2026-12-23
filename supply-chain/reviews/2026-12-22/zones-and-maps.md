# Time zones and map implementations

Single source review by Codex (AI), 2026-12-22. I verified each crates.io target archive against both project Cargo.lock checksums and every archive member against the local Cargo registry copy. Base checksums matched the local crates.io sparse index. I reviewed both Jiff libraries and manifests in full, and the manifest and Rust source changes including tests for the two map deltas. Development locks and revision metadata are outside the deployed graph. No new build scripts. Dependencies, application choices and platform libraries need separate review. Consumers ran offline with rustc 1.98.1 on aarch64-apple-darwin. No independent second review, Miri, alternate target or exhaustive feature testing.

The map baselines use the configured Google supply-chain main audits.toml (SHA-256 3d933832eb671c4c470ccead30df5ab4321a62f7848115206adf282a50ddb0ea) and Mozilla supply-chain main audits.toml (8387880f1b28b4b559556570ad6e2ee24502dd340dd2613bbf38ad5a7b674337). The imports retain the safe-to-deploy criterion only. For indexmap Google covers 2.7.1 through 2.8.0 and Mozilla continues through 2.11.4 to 2.14.0. For litemap Google covers 0.7.4 through 0.7.5 and Mozilla continues to 0.8.0.

## jiff-static 1.0.2

Archive e9067a0b23e5be3147d56b2dcf652b18e6b1364caca93fb157653b6fbcab23a9.

The procedure macros parse string literals. The include macro intentionally reads the provided file at compile time. The last zoneinfo/ substring is only an identifier heuristic. Paths can be arbitrary, including symlinks, and reads have no size limit. Use trusted regular files with controlled contents. The get macro uses the bundled database. Both paths parse TZif through jiff-core and attach a name before the name unwrap. The quoted transitions, times, type and designation indices, offsets, daylight rules and names use typed values and literal tokens with static slices. No subprocess, write or network operation in the crate.

The generated unsafe TZ.copy() would be dangerous for reference-counted representations. I checked jiff 1.0.2 src/tz/timezone.rs at the hidden constructor and copy safety contract. The emitted static is built directly with __internal_from_tzif and a static named zone, meeting the required static representation without duplicating a heap owner. Use the matching Jiff re-export with trusted bindings as the hidden interface lacks stability guarantees. Tested both macros with Jiff 1.0.2 and jiff-core 1.0.1. New York offsets matched between the system include and bundled get at January and August 2026 UTC instants.

## jiff-tzdb 1.0.0

Archive 12e71a1b68a875a44a33bb7a1dd84392cb77145a3367a552a3cfe6a4f5cf3afc.

The dependency-free no_std library includes a byte blob, exposes a static name iterator and binary searches the ASCII-folded names. A successful search indexes the same table and returns a checked immutable slice. No unsafe code, runtime file access or dynamic code loading. Updates require refreshing the bundled data. The documented rearguard rules can differ from system daylight labels.

I checked the generated table as a fixed header, literal name/range rows and closing delimiter. All 598 names were strictly ordered under ASCII folding. All 345 distinct nonempty ranges covered the 207040-byte file exactly without gaps or partial overlap. Its SHA-256 is f18ce0898d6f44ff21e354da0a100ff3bb4eadd2376727be57fc495879fd30be. Python zoneinfo consumed each range as TZif and the offset for every name matched the system 2026f database at noon UTC on the fifteenth of each month from 1970 through 2050. This samples offsets and leaves exact transition times and historical fidelity unproven. The package's sorting test and three doctests passed. A Rust consumer round-tripped every lowercased name and rejected an unknown name.

## indexmap 2.14.0 to 2.14.2

Base d466e9454f08e4a911e14806c24e16fba1b4c121d1ea474396f396069cf949d9. Target cc4e190f5d26ca7051642629da2c52fc03bde85a03197c99408dcd291734c855.

Reviewed the replacement for the previous raw-pointer access in map/slice.rs. Both functions in map/disjoint.rs validate every present index against the borrowed slice length and all preceding indices before forming any references. The validated arrays are by value and unchanged. The base pointer comes from that same exclusive slice. Each present index produces a unique in-bounds element for the duration of the borrow. Missing keys produce no reference and may repeat. Projection to key/value parts or mutable values preserves that exclusivity. Out-of-bounds and duplicate numeric indices return errors. Duplicate present keys panic, and the internal impossible-index branch uses a checked panic. Checking is quadratic in request length. Callers should bound requests and avoid duplicate present keys.

The remaining changes centralize checked bounds, use Eq for same-key comparisons and eliminate the macro-local CAP item. Capacity counting stringifies expressions without evaluating keys twice. Empty default-hasher construction can now be const. Choose an appropriate hasher for the key trust boundary. CI checkout, documentation, tests, benchmarks and lint edits add no dependency execution. A consumer checked all 125 index triples over 0 through 4 on a three-entry map, mutation and missing keys, caught the expected duplicate-key panic and checked CAP hygiene and const empty-set construction.

## litemap 0.8.0 to 0.8.3

Base 241eaef5fd12c88705a01fc1066c48c4b36e0dd4377dcdc7ec3942cea7a69956. Target 47d9d19d1d6efa0109d2f65ff4c85cddd50bd572e5a00127ab10987290bcefae.

The new key and value wrappers project the corresponding tuple component in next, nth, fold and reverse iteration. Size hints pass through and the exact-size, fused and reverse traits require the corresponding backing iterator traits. Direct iter and iter_mut return the store's associated iterators, preserving the borrow. No new pointer conversion or unsafe code. Custom stores remain responsible for their ordering and iterator contracts.

The optional serialization path switches to serde_core, with the key probe's 128-bit serializer methods now unconditional. The optional yoke minimum changes. Other edits include lint expectations, docs, tests, Vec qualifications and explicit entry lifetime spelling. With serde enabled a Rust consumer tested sorted iteration after reverse insertion, exact length, nth, reverse projection, mutable iteration and fold. Serialization formats and custom stores were not exercised.
