# ICU4X text and derive changes

Single source review by Codex (AI), 2026-12-22. No independent second review. I compared the published crates.io archives for each pair, including library, macro, test and manifest changes. No new build scripts. Development lockfiles and release metadata do not control the projects' installed dependency graph. The target SHA-256 values matched both project Cargo locks. I matched every target archive member to the local Cargo registry extraction and verified the base checksums against the local crates.io sparse index.

The baselines use the configured Google supply-chain main audits.toml (SHA-256 3d933832eb671c4c470ccead30df5ab4321a62f7848115206adf282a50ddb0ea) and Mozilla supply-chain main audits.toml (8387880f1b28b4b559556570ad6e2ee24502dd340dd2613bbf38ad5a7b674337). Only the safe-to-deploy criterion is imported. These delta assessments rely on those prior reviews. They do not independently certify prior releases, dependencies, custom implementations or applications.

An isolated consumer seeded with the Runtime lock passed five focused tests in debug and release using rustc 1.98.1 on aarch64-apple-darwin offline. The named package versions matched both applications. This is a focused source review and functional check, without Miri, alternate targets or all feature permutations.

## potential_utf 0.1.4 to 0.1.6

Base b73949432f5e2a09657003c25bca5e19a0e9c84f8058ca374f49e0ebe605af77. Target d83eb9bc6d8e5cf568e7a1101d60ee05e81ed50ea106026f3d18deeb046d7661. Google covers 0.1.0 to 0.1.2 and Mozilla continues to 0.1.4.

The shared slice conversions now cast through raw pointers. PotentialUtf8 and PotentialUtf16 each have one transparent slice field, the same element type as their input, no validity restriction beyond the slice, matching alignment and unchanged length metadata. Results borrow the original view. The boxed conversion consumes the input with Box::into_raw and reconstructs one owner with Box::from_raw after the same transparent cast. This preserves allocator, allocation layout and metadata even for an empty box. No independent assumption about the layout of the Box container is needed.

The decode_utf16 path qualification change leaves the decoder unchanged. The optional writeable and zerovec minima increase. Tests checked pointer identity, empty and invalid data, multibyte text, checked UTF-8 conversion and UTF-16 loss handling with paired and isolated surrogates. Treat these types as unvalidated until checked.

## tinystr 0.8.1 to 0.8.4

Base 5d4f6d1145dcb577acf783d4e601bc1d76a13337bb54e6233add580b07344c8b. Target b1e27c91459209c2986af3dcf603a5a74a4368754ce37414f59acc971167f643. Mozilla's chain runs from 0.7.0 via 0.7.1, 0.7.4 and 0.7.6 to 0.8.1.

The lossy UTF-8 and UTF-16 constructors now assert that replacement is in 1 through 127 before creating an AsciiByte array, preventing an invalid discriminant or interior terminator. Supply a fixed valid replacement. Invalid replacements panic even if unused. The scalar case operations map ASCII to ASCII and the repr(u8) enum covers 0 through 127. For the parallel 32- and 64-bit paths, lanes start below 128 and each test adds at most 63 per lane, so no carries cross lanes. The masks change only bit 5. Titlecase converts through little endian to select the initial byte and then restores native order. Thus all output lanes remain valid for the unsafe byte-array conversion, including zero padding. The optional serde_core string visitor passes through checked parsing. UnvalidatedTinyAsciiStr's new bounded copy only enforces capacity and pads with zero. Validate before treating it as text.

The new decimal conversion uses modulus ten, a bounded backwards write, internal copy and zero fill. Overflow returns low digits in Err. A zero-width buffer formats zero as Ok of the empty string, so use positive capacities for numbers. Tests checked widths 0, 1, 3, 4, 6, 8 and 12, each nonzero ASCII value in each position for case conversion, decimal truncation and extrema, invalid replacement panics, raw validation and JSON acceptance and rejection. The build.rs include pattern is inert with build disabled.

## writeable 0.6.2 to 0.6.4

Base 9edde0db4769d2dc68579893f2306b26c6ecfbe0ef499b013d731b7b9247e0b9. Target 3ad82d2a33cdc9674dc7465672f271e096168fcdbe0f799d9e6db8c5892679dc. Google covers 0.6.0 to 0.6.1 and Mozilla continues to 0.6.2.

Concat delegates in order and stops on the first formatting or inner error. Either preserves the side of a fallible write. Borrowed outputs use lifetimes tied to the original value and the lossy adapter deliberately drops inner errors while preserving sink failures. Delegation and display macros forward trusted expressions and bounds. No new unsafe code. Errors can leave a partial result.

The streaming Replace adapter carries unmatched prefixes between fragments. Successful matches consume complete characters before reset. On mismatch the fallback considers strictly shorter prefixes, compares byte suffixes and uses checked string boundaries when emitting the discarded portion. Empty needles pass through. Finalization writes any pending partial match. Length hints can be loose. Prefix search recomputes comparisons on mismatch, so bound input and needle sizes when externally controlled. Tests compared 9720 split-source cases containing ASCII, accented and supplementary characters with standard non-overlapping replacement or empty-needle passthrough. Also checked Concat early exit and Either error tagging.

## zerofrom-derive 0.1.6 to 0.1.8

Base d71e5d6e06ab090c67b5e44993ec16b72dcbaabc526db883a360057678b48502. Target f75b4683f6c7f45248d4d64056a24298c6281e0993356d7d1b4a1a962ef10d4a. Google covers 0.1.5 to 0.1.6.

The proc macro adapts type parameter defaults and bound handling to syn 3, including direct bound popping and recognition of the optional Sized marker when deriving borrowing conversions. Defaults are removed from generated impl parameters. The identifier exchange uses the fully qualified core function. The generated conversions remain subject to Rust trait and lifetime checks. No new unsafe code, host reads or process execution in this change. Use trusted derive input. Reviewed the synstructure and quote upgrades and syn feature changes at the manifest level. The published example with borrowed, generic, unsized and defaulted parameters compiled using syn 3.0.3 and synstructure 0.14.0. A runtime test also checked values through the defaulted generic conversion.
