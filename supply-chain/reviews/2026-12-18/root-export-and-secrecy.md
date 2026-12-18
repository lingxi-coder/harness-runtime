# Registry reviews for the root export and secret wrapper

Codex (AI) performed a single source review of each exact archive. Checked the registry hashes against the lockfiles, normalized manifests, Rust targets, and offline macOS ARM64 consumer probes. Both packages have build scripts disabled. Their dependencies require separate review.

## webpki-roots 0.26.11

SHA-256 `521bc38abb08001b01866da9f51eb7c5d647a19260e00054a8c7fd5f9e57f7a9`.

The no_std library forbids unsafe code and exports only the parent webpki-roots 1.x TLS_SERVER_ROOTS slice. It adds no trust anchors or validation logic. The verification test constructs local certificates for permitted and forbidden DNS names and checks bundled DER test data at a fixed time. Those fixtures are outside the library target. A host probe asserted that the re-export was nonempty and pointer-equal to the direct 1.0.11 slice. Assessed safe-to-deploy for the re-export. This record does not certify any root data, the parent package or the certificate verifier.

## secrecy 0.10.3

SHA-256 `e891af845473308773346dc847b2c23ee78fe442e0472ac50e22a18a93d3ae5a`.

Reviewed the sole no_std library including optional serde. It forbids unsafe code. SecretBox owns a Box, exposes references through explicit traits, prints a type name and redaction marker, and calls the underlying Zeroize implementation on drop. Generic cloning requires CloneableSecret. String cloning and slice conversions can allocate independent copies. The clone-based constructors clear the intermediate on normal success. Deserialization can allocate and serialization requires a sized type opting into SerializableSecret. No network, filesystem or process APIs are used.

A synthetic JSON string probe checked explicit access and debug redaction. A sentinel verified the call to Zeroize during drop. Callers must handle input buffers, intermediate copies, early termination, panics, and custom implementations separately. The probe makes no claim about physical memory erasure. Assessed safe-to-deploy for the wrapper.
