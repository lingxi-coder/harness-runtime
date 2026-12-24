# Two package holds

Codex (AI), 2026-12-23. Archive SHA-256 matched both project locks. These targeted findings do not establish application reachability. No audit proposed for either package.

- windowfunctions 0.1.1, 90628d739333b7c5d2ee0b70210b97b8cddc38440c682c96fd9e2c24c2db5f3a. GenericWindowIter implements ExactSizeIterator but returns the original length. After one next on a periodic Hann window of four f64 samples, size_hint was (3, Some(3)) while len was 4 in debug and release. Code relying on remaining length can make wrong decisions. I found no evidence of memory unsafety here.
- toml_write 0.1.2, 5d99f8c9a7727884afe522e9bd5edbfc91a3312b36a77b5fb8926e4c31a41801. ValueMetrics::calculate in src/string.rs increments consecutive quote counters inferred as u8. In a debug consumer TomlStringBuilder::new on a string of 256 consecutive apostrophes panicked with overflow. I did not assess all formatting paths or claim the same behavior without overflow checks.

Both probes used Rust 1.95.0 on aarch64-apple-darwin.
