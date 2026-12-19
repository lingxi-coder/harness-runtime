# shell-words 1.1.1

Codex (AI) reviewed the registry archive with SHA-256 `dc6fe69c597f9c37bfeeeeeb33da3530379845f10be461a66d16d03eca2ded77`. This is one shared review for App and Runtime. The published manifest declares a library with a default std feature, no dependencies and no build script. The only Rust source file, src/lib.rs, forbids unsafe code.

split advances a character iterator through delimiter, comment, quote and backslash states. Missing closing quotes return ParseError. A trailing unquoted backslash is retained. quote borrows plain input, surrounds empty words with quotes, and separates embedded apostrophes from single-quoted runs. join separates words with spaces and removes the final separator. Work and storage grow with the input and output size. There is no process launch, expansion, environment lookup or file access.

portable-pty 0.9.0 uses join on UTF-8 arguments in cmdbuilder.rs. Treat this as Unix-style text formatting. Preserve argument vectors for execution. This API cannot validate command policy or guarantee equivalent interpretation by other shell dialects.

All 13 offline upstream library tests passed, including comment boundaries, escaped newlines, Unicode, malformed quotes, empty arguments and round trips. The no-default-features check passed. Cargo reported an implicit 2015 edition and rustc reported an elided Cow lifetime. Assessment is safe-to-deploy within this scope. No shell or PTY implementation is certified here.
