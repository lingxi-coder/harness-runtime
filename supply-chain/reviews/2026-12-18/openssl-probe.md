# openssl-probe 0.2.1

Single source review by Codex (AI). Registry SHA-256 `7c87def4c32ab89d880effc9e097653c8da5d6ef28e6b539d313baaacfbafcbe` checked against both lockfiles.

Reviewed the normalized manifest, library and example. There is no build script or external dependency. The library probes existing paths from SSL_CERT_FILE and SSL_CERT_DIR and target-specific candidate lists. It checks existence only. It does not parse certificates, establish trust or open network connections. The example prints paths. The unsafe initialization API writes process environment variables, is explicitly documented as unsafe, and requires the caller to satisfy the standard environment mutation preconditions. Runtime's direct use in mcp_system_roots.rs iterates candidate directories.

A macOS ARM64 consumer ran in separate processes with dummy existing and nonexistent paths. Both cases verified environment detection, file and directory selection, candidate existence and unchanged environment values. The unsafe initializer was not invoked. Assessed safe-to-deploy for path discovery. Callers must control the environment and validate path contents and trust policy. A directory list with separators is treated as one path during environment lookup.
