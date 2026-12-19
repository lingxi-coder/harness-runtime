# icu_locale_fallback_data 2.3.0

Codex (AI) performed one source review shared by App and Runtime. The crates.io archive SHA-256 decf2a22ec8fa68f1a0c1129a3f8583f8f8bc24e8b9ccbe98ead99f62a4dc3a8 matched both Cargo locks. Every extracted file matched the archive.

The manifest declares no dependencies. The build script checks ICU4X_DATA_DIR, emits a configuration flag, a rerun directive and a check-cfg directive. The no_std library includes data/mod.rs by default. Setting ICU4X_DATA_DIR instead includes external Rust source from that directory at compile time. Keep that variable unset for packaged data and treat any custom data directory as trusted build input outside this review.

Reviewed the provider macro and both generated .rs.data implementations, including dry load and iteration. The generated loaders return static payloads for an unknown locale, reject other requests and enumerate only the default identifier. The only unsafe construction creates maps and vectors from embedded literals. I extracted all eight byte strings from the locked archive and parsed them independently using ZeroVec::parse_bytes and VarZeroVec16::parse_bytes with the key and value types declared by icu_locale_fallback 2.3.0. I checked strictly increasing keys and equal key/value counts for each map. Language-script had 21 entries, language-region 46, language 161 and parents 152. All checks passed with Rust 1.94.0 on macOS.

Assessment is safe-to-deploy for the distributed source and built-in data. This checks representation and map invariants. It does not establish the linguistic correctness of the locale tables or review downstream ICU consumers.
