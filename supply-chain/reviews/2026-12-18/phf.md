# Static table source reviews

Single reviewer Codex (AI). Each entry covers the normalized manifest and shipped Rust sources of one exact registry archive. None has a build script. The macOS ARM64 offline consumer pinned all four archives and compiled the generated Rust tables. Other dependencies and user implementations require their own review.

## phf_shared 0.11.3

SHA-256 `67eabc2ef2a60eb7faa00097bd1ffdb5bd28e62bf39990626a582201b7a754e5`.

Reviewed src/lib.rs including the conditional string case adapters. The library implements typed borrowing, constant formatting, wrapping arithmetic, hashing and indexing. String and byte implementations delegate to borrowed views. Numeric hashing uses explicit byte order for multibyte integers. Constant generation for built-in strings uses Rust debug formatting. Index calculation expects nonempty displacement and entry arrays with sizes representable as positive u32. A direct consumer checked wrapping at u32::MAX and recovered the original key indices through generated tables. Assessed safe-to-deploy for static table support.

## phf_generator 0.11.3

SHA-256 `3c80231409c20246a13fddb31776fb942c38553c51e871f8cbd687a4cfb5843d`.

Reviewed the library, Criterion benchmark and feature-gated generation binary. The latter two use seeded synthetic inputs. The library resets buckets and placement state per key attempt, tries larger buckets first, checks both previous placements and current trial collisions and commits a bucket only after finding distinct slots. Table indexing is checked. The outer seeded search has no fixed retry limit. Duplicate inputs or unsuitable custom hash functions can prevent termination. Use bounded unique build inputs with lengths fitting u32. Never use this search on arbitrary request data.

Both all-feature dependency trees lead to markup5ever 0.12.1 build inputs through phf_codegen and string_cache_codegen. The former checks duplicates, the latter uses a BTreeSet for atoms. Inspected the build call sites for packaged names and entity data. The consumer round-tripped unique integers for nine sizes from zero through 4096. Assessed safe-to-deploy for the intended static generation API. No termination claim for invalid inputs.

## phf_codegen 0.11.3

SHA-256 `aef8048c789fa5e851558d709946d6d79a8ff88c0440c587967f8e94bfb1216a`.

Reviewed src/lib.rs. Both map builders reject repeated keys via a HashSet before searching. Sets wrap the map with unit values. Ordered output preserves insertion order and includes a separate index table. Formatting delegates keys to FmtConst. The path and value expressions are Rust source supplied by the build author. They require trusted input, as do custom formatting implementations. The library returns formatting objects and does not execute the emitted source. Verified duplicate rejection and compiled all four generated table kinds with quote, newline, empty and Unicode keys. Assessed safe-to-deploy for trusted build-time code generation.

## phf 0.11.3

SHA-256 `1fd6780a80ae0c52cc120a26a1a42c1ae51b247a253e4e06113d23d2c2edd078`.

Reviewed lib.rs and the four map and set modules. Empty displacement tables return no match. Both lookup paths check equality of the selected key before returning data. Ordered lookup follows the generated index permutation. Iteration and serialization use borrowed entries. The optional macros are separate re-exports. Missing-key indexing and inconsistent hand-built tables can panic. Use the fallible APIs for absent keys and matching generated tables. The consumer verified lookups, misses, reverse iteration, insertion order and an empty map. Assessed safe-to-deploy.
