# Two traversal findings

Codex (AI), 2026-12-23. These are targeted holds based on source inspection and local reproduction using Rust 1.95.0 on aarch64-apple-darwin. Archive hashes matched both project locks. No audit proposed. Application reachability has not been established.

## walkdir 2.5.0

Archive SHA-256 29790946404f91d9c5d06f9874efddea1dc06c5efe94541a7d6863108e3a5e4b. In src/lib.rs, handle_entry pushes a symlinked root directory under default follow_root_links while keeping the original link type. FilterEntry skips descent only for rejected directory entries. With a local directory containing one file and a symlink to that directory as root, a filter rejecting path_is_symlink still yielded the file under the link. Setting follow_root_links(false) alone yielded only the root, but enabling follow_links(true) too yielded both entries. A root filter cannot provide path containment.

## streaming-iterator 0.1.9

Archive SHA-256 2b2231b7c3057d5e4ad0156fb3dc807d900806020c5ffa3ee6ff2c8c76fb8520. In src/lib.rs the optimized Flatten::fold advances the outer iterator without finishing the current inner iterator. For convert([convert(1..4), convert(4..7)]).flatten(), the first next produced 1. Folding into a vector then returned [4, 5, 6]. With identical input and first step, repeated next calls returned [2, 3, 4, 5, 6]. This is silent data loss for a mixed-consumption pattern.
