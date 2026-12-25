# More small crates and version differences

Single source review by Claude (AI), 2026-12-24. No independent second review and no
human sign-off.

For every version named here, base versions included, I compared the SHA-256 of the
crates.io archive with `Cargo.lock` or the crates.io index, and the extracted source
with the files of that archive. Then I read the Rust code, the manifest and the build
script, either of the whole package or, where two versions are given, of their
difference. I left out comments, documentation, tests, benches and examples, and I did
not run the packages by themselves. The result is `safe-to-deploy` for documented use of
the package itself, not for its dependencies.

The base versions have explicit audits of Mozilla, Google, the Bytecode Alliance or the
pinned snapshots, or are reviewed here. `cargo vet` checks that each chain is complete.

## Whole packages

### alloc-no-stdlib 2.0.4

Archive `cc7bb162ec39d46ab1ca8c77bf72e890535becd1751bb45f64c597edb4c8c6b3`.

The allocator hands out and splits slices in safe code. Only CallocBackingStore has
unsafe code: its unsafe constructor multiplies the size for malloc without an overflow
check, and safe code can change its public pointer before the memory is freed. brotli
and brotli-decompressor do not use that type.

### alloc-stdlib 0.2.4

Archive `0e76a019e91224d279006ff972f1e984179a6e9feb050adba6ce8274aef23195`.

Boxed slices filled with a default value, in safe code. The feature unsafe adds one
unsafe function that returns uninitialized elements.

Held back earlier: the review of 2026-12-23 names the function
HeapPrealloc::new_uninitialized_memory_pool, which does not document what its caller
must ensure. That is so. It is an unsafe function, and no package in Cargo.lock enables
the feature it needs. I accept the package with this known fault.

### block-buffer 0.10.4

Archive `3078c7629b62d3f0439517fa394996acacc5cbc91c5a20d8c658e77abd503a71`.

The position stays below the block size, or equal to it for the lazy kind, on every
path, also when the compression function panics, so the unreachable hint in get_pos
cannot be reached. Block casts divide by the size first and have alignment 1.

### block-buffer 0.12.1

Archive `d2f6c7dbe95a6ed67ad9f18e57daf93a2f034c524b99fd2b76d18fdfeb6660aa`.

The eager kind keeps the position in the last byte of the buffer. Every write leaves
that byte outside the data or is followed by a reset, and a guard resets it if the
compression function panics. Bytes count as initialized only after they were copied in.
Stored states are checked before use.

### dirs-sys 0.5.0

Archive `e01a3366d27ee9890022452ee61b2b63a67e6f13f58900b651ff5665f0bb1fab`.

The password entry is read from a buffer that outlives it, with the length passed to
getpwuid_r; a missing entry gives None. The Windows part measures the string and frees
it on both paths. A line whose key is XDG_DIR, or a value of a single quotation mark, in
the user's own user-dirs.dirs makes the parser panic.

Held back earlier: the review of 2026-12-23 left out a foreign record for it, and the
one of 2026-12-22 warns of the panic named above. dirs reads that file only for folders
such as downloads and documents. Harness asks only for the home and the config folder. I
accept the package with this known fault.

### kqueue-sys 1.1.2

Archive `07293a4e297ac234359b510362495713f75ea345d5307140414f20c69ffeb087`.

Constants, one structure and three C declarations. I compared the structure and the
constants with the header of macOS; only EVFILT_SYSCOUNT and NOTE_PCTRLMASK differ, and
no call depends on them. I did not compare the BSD variants. The filter of a returned
event is a Rust enum, which is valid because the kernel returns only filters that were
registered through it.

### pkcs8 0.10.2

Archive `f950b2377845cebe5cf8b5165cb3cc1a5e0fa5cfa3e1f7f55707d8fd82e0a7b7`.

Safe code only, unsafe is forbidden. The version must agree with the presence of a
public key. Debug output leaves the private key out, private keys are compared in
constant time, and encryption uses scrypt and AES-256-CBC with a random salt and IV of
16 bytes. Weak algorithms need features of their own.

### spki 0.7.3

Archive `d91ed6c858b01f942cd56b37a94b3e0a1798290327d1236e4d9cf4eaca44d29d`.

Safe code only, unsafe is forbidden. Structures for algorithm identifiers and public
keys; der does all parsing.

### tree-sitter-language 0.1.7

Archive `009994f150cc0cd50ff54917d5bc8bffe8cad10ca10d81c34da2ec421ae61782`.

The Rust part is a wrapper around a function pointer with an unsafe constructor. The C
files are compiled only by grammars built for wasm32-unknown, which Harness does not
build. Their snprintf overflows a stack buffer if a %s conversion has a precision above
63, and their calloc does not check for overflow.

### windowfunctions 0.1.1

Archive `90628d739333b7c5d2ee0b70210b97b8cddc38440c682c96fd9e2c24c2db5f3a`.

Arithmetic without unsafe code. For a symmetric window of length 0 it computes 0 - 1,
which panics if overflow checks are on; otherwise the window is empty.

Held back earlier: the review of 2026-12-23 found that len() of the iterator returns the
full length also after items were taken. That is so. Nothing unsafe depends on it, and
the only user here, rubato, builds each window from a fresh iterator. I accept the
package with this known fault.

## Differences between two versions

### icu_normalizer 2.1.1 to 2.3.0

Base `5f6c8828b67bf8908d82127b2054ea1b4427ff0230ee9141c54251934ab1b599`,
target `12f9cf5f235641ed274641dd81c3f28d870e276763d0797aeeab72317b1c646f`.

Mostly renames; the unsafe conversions are the same as before. New are trait
implementations for harfbuzz-traits behind a feature that nothing here enables, and
is_virama. The combining class of a char is read with the lookup function for char.
