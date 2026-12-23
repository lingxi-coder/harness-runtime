# toml_writer quote counters

Single AI delta review by Codex against the Mozilla import chain.
Both archives matched the registry index or both project locks respectively.
Every archived file matched its extracted copy.

- 1.1.1+spec-1.1.0 SHA-256 756daf9b1013ebe47a8776667b466417e2d4c5679d441c26230efd9ef78692db
- 1.1.2+spec-1.1.0 SHA-256 7d56353a2a665ad0f41a421187180aab746c8c325620617ad883a99a1cbe66d2

Compared package trees. Only src/string.rs changed among compiled sources.
It now uses core Saturating for both u8 counters and resets them on
nonmatching bytes. The maxima only inform tests against 0 and 2, so
saturation preserves the needed distinction while avoiding overflow.
No unsafe code or side effects were added. Manifest changes cover version,
anchored include patterns and a Clippy setting. No new build hook or
dependency. The packaged standalone lockfile and VCS metadata do not
control the consuming workspaces.

A debug offline consumer formatted single quotes, double quotes, both
together, newline-prefixed runs of either quote and plain text at lengths
0, 1, 2, 3, 254, 255, 256, 257 and 10000. All 54 values round-tripped
through toml 1.1.3. This checks default formatting on macOS only.
