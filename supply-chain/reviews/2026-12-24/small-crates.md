# Small crates and version differences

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

### appendlist 1.4.0

Archive `e149dc73cd30538307e7ffa2acd3d2221148eaeed4871f246657b1c3eaa1cbd2`.

push(&self) never reallocates a chunk, only the outer list of chunk headers, so element
references stay valid; UnsafeCell and Cell keep the type !Sync. Iter::size_hint after
the end subtracts below zero: panic in debug builds, a huge hint in release builds.

Held back earlier: the review of 2026-12-23 found the size hint and asked for a closer
look at the chunk storage and at overflow. The size hint is wrong as described, but the
standard library treats hints as untrusted, so the worst result is a panic about
capacity. Only the last chunk is ever written, always within the capacity it was created
with, and no caller code runs while it is borrowed mutably. The index arithmetic
overflows only near usize::MAX elements. The only user here, boon, calls push, get and
len. I accept the package with this known fault.

### block-padding 0.3.3

Archive `a8894febbff9f758034a5b8e12d87918f56dfc64a8e1fe757d65e29041538d93`.

One unsafe block in unpad_blocks: the slice length is the block count times the block
size, or less after an assert. PKCS#7 checks stop at the first mismatch, so they are not
constant time; authenticate CBC data before unpadding.

### block-padding 0.4.2

Archive `710f1dd022ef4e93f8a438b4ba958de7f64308434fa6a87104481645cc30068b`.

deny(unsafe_code). Same schemes on hybrid-array; the remark about timing applies here
too.

### cbc 0.1.2

Archive `26b52a9543ae338f279b96b0b9fed9c8093744685043739079ce85cd58f289a6`.

forbid(unsafe_code). Encryption chains the last output block, decryption the last input
block, also in the parallel path. No authentication by design.

### cbc 0.2.1

Archive `ce2dc9ee5f88d11e0beb842c88b33c8a5cf0d1329c4b19494af42b07dbfe8896`.

Safe chaining without unsafe code; the IV is cleared on drop with the zeroize feature.
No authentication by design.

### ecb 0.2.1

Archive `26f2a8b3e564eba0877223dc343703ad0385794e882e6d13f3a4dd5c6b1f41ac`.

Safe forwarding to the block cipher. ECB reveals equal blocks by design.

### fsevent-sys 4.1.0

Archive `76ee7a02da4d231650c7cea31349b889be2f45ddb3ef3032d2ec8185f6313fd2`.

Declarations match the CoreServices and CoreFoundation headers. str_path_to_cfstring_ref
releases every reference on all paths and panics on a path with a NUL byte.

### futf 0.1.5

Archive `df420e2e84819663797d1ec6544b13c5be84629e7bb00dc960d6917db2987843`.

All unchecked reads are behind length checks; decode only sees 2 to 4 bytes. A stray
continuation byte after a complete sequence is reported as part of it with rewind >=
bytes.len().

Held back earlier: the review of 2026-12-23 found the same classification fault (C2 80
80 at index 2). It gives a wrong answer about invalid input, not a wrong memory access.
The only user here, tendril, asks for UTF-8 only at the ends of parts of valid text,
where such a byte cannot occur. WTF8::validate in tendril would accept these bytes, but
WTF-8 text is not used here and tendril offers no str access to it. I accept the package
with this known fault.

### inotify-sys 0.1.5

Archive `e05c02b5e89bff3b946cedeca278abc628fe811e604f027c45a8aa3cf793d0eb`.

Constants, struct and four functions match inotify(7).

### outref 0.5.2

Archive `1a80800c0488c3a21695ea981a54918fbb37abf04f4d0720c453632255e2ff0e`.

Write-only reference around NonNull. from_mut, from_slice and AsOut need T: Copy or
MaybeUninit; reading or converting back is unsafe and documented. Send, Sync and
invariance match &mut T.

Held back earlier: the reviews of 2026-11-03 and 2026-12-23 found that the safety text
of Out::new does not name the non-null pointer, exclusive access and the lifetime. That
is so, but Out::new is an unsafe function, so safe code cannot break these rules. The
only caller here, uuid-simd, passes a pointer to a local value and uses it at once. I
accept the package with this known fault.

### pbkdf2 0.12.2

Archive `f8ed6a7761f76e3b9f92dfb0a60a6a6477c61024b775147ff0973a02653abaf2`.

Safe code. rounds = 0 behaves like 1; with the simple feature the iteration count comes
from the hash string, so do not verify hash strings from strangers.

### salsa20 0.10.2

Archive `97a22f5af31f73a954c10289c93e8a50cc23d971e80ee446f1f6f7137a088213`.

forbid(unsafe_code). Constants, counter words and round schedule match the
specification, also for HSalsa20.

### scrypt 0.11.0

Archive `0516a385866c09368f0b5bcd1caff3366aace790fcd46e2bb032697bb172fd1f`.

Safe code. Parameter products are checked for overflow, but memory of 128*r*N bytes
follows the parameters, so do not take them from strangers.

### shared_library 0.1.9

Archive `5a9e7e0f2bfae24d8a5b5a66c5b257a83c7412304311512a0c054cd5e619da11`.

Loads the library its caller names and transmutes symbols to the types its caller
declares. On Windows it calls LoadLibraryW with that name, so a bare name follows the
search order of Windows, which includes the current folder: callers must pass absolute
paths.

### string_cache_codegen 0.5.4

Archive `c711928715f1fe0fe509c53b43e993a9a557babc2d0a3567d0a3006f1ac931a0`.

Build-time generator. Writes only the file its caller names; atoms become quoted
literals and hex identifiers.

Held back earlier: the reviews of 2026-11-03 and 2026-12-23 found that write_to replaces
whitespace also inside string literals, so an atom such as "a; b" is generated with a
newline. The result is a wrong name at build time, not unsafe code: the string cache
compares the text after the hash. The only user here, markup5ever, generates fixed
names, and the earlier review compared all 1,132 of them with the result. I accept the
package with this known fault.

## Differences between two versions

### asn1-rs-derive 0.6.0 to 0.5.1

Base `3109e49b1e4909e9db6515a30c633684d68cdeaa252f215214cb4fa1a5bfee2c`,
target `965c2d33e53cb6b267e148a4cb0760bc01f4904c1cd4bb4002a085bb016d1490`.

Procedural macro without the ToStatic and ToDerSequence derives. No other generated code
changes.

### bstr 1.11.3 to 1.12.1

Base `531a9155a481e2ee699d4f98f43c0ca4ff8ee1bfd55c31e9e98fb29d2b176fe0`,
target `63044e1ae8e69f3b5a92c736ca6269b8d12fa7efe39bf34ddb06d102cf0e2cab`.

Adds `Default` for `Box<BStr>` in safe code. The binary tables in src/unicode are byte
for byte the same.

### ciborium 0.2.0 to 0.2.2

Base `b0c137568cc60b904a7724001b35ce2630fd00d5d84805fbb608ab89509d788f`,
target `42e69ffd6f0917f5c029256a24d0161db17cea3997d185db0d35926308770f0e`.

Safe code. from_reader now needs DeserializeOwned, byte strings can be read as sequences
and the other way round, and the recursion limit of 256 stays the default.

### clap_builder 4.5.18 to 4.5.20

Base `4d72166dd41634086d5803a47eb71ae740e61d84709c36f3c34110173db3961b`,
target `19bc80abd44e4bed93ca373a0704ccbd1b710dc5749406201bb018272808dc54`.

Safe code. A typed extension store on Command behind the feature unstable-ext, and newer
terminal_size and unicode-width.

### core-foundation 0.10.0 to 0.10.1

Base `b55271e5c8c478ad3f38ad24ef34923091e0548492a266d19b3c0b4d82574c63`,
target `b2a6cd9ae233e7f62ba4e9353e81a88df7fc8a5987b8d445b4d90c879bd156f6`.

The type macros accept generic parameters and C types come from core::ffi. The
CFRelease, CFRetain and comparison calls are the same.

### cpufeatures 0.3.1 to 0.2.17

Base `5ca28b0ae3115b884660db4118d803791fd6756b6e88f39c0f3f7859060d7566`,
target `59ed5838eebb26a2bb2e58f6d5b5316989ae9d08bab10e0e6d103e656d1b0280`.

Older branch: cpuid behind non-inlined wrappers, two leaves instead of three, so no
sha512, sm3 and sm4 detection. avx only asks for xmm state here; ymm features check
their own state bits.

### crc32fast 1.4.2 to 1.5.0

Base `a97769d94ddab943e4510d138150169a2758b5ef3eb191a9ee688de3e23ef7b3`,
target `9481c1c90cbf2ac953f07c8d4a58aa3945c425b7185c9154d67a65e4230da511`.

The new build script only runs "$RUSTC --version" and sets one cfg. The aarch64 CRC code
is used only after runtime detection of the crc feature; align_to::<u64> on bytes is
sound. combine works from a table that build-time code fills.

### crypto-common 0.1.7 to 0.2.2

Base `78c8292055d1c1df0cce5d180393dc8cce0abec0a7102adb6c7b1eef6016d60a`,
target `ce6e4c961d6cd6c9a86db418387425e8bdeaf05b3c8bc1411e6dca4c252f1453`.

forbid(unsafe_code). Moves to hybrid-array; new key, IV, random generation and state
serialisation traits. Serialising a `[u128; N]` state would panic, because the element
size is given as 8 bytes; only types that opt in are affected.

### der-parser 10.0.0 to 9.0.0

Base `07da5016415d5a3c4dd39b11ed26f915f52fc4e0dc197d87908bc916e51bc1a6`,
target `5cd0a5c643689626bec213c4d8bd4d96acc8ffdb4ad4bb6bc16abf27d5f4b553`.

Safe parser code. Two known defects are fixed only in 10.0.0: BMPString content is held
as &str, so UTF-16 text that is not UTF-8 is rejected, and the optional serializer
writes a length of exactly 128 in the short form.

### fastrand 2.3.0 to 2.4.1

Base `37909eebbb50d72f9059c3b6d82c0463f2ff062c9e95845c43a6c9c0355411be`,
target `9f1f227452a390804cdb637b74a86990f2a7d7ba4b7d5693aac9b4dd6defd8d6`.

Safe code. Different float generation and new helpers; not a cryptographic generator by
design.

### flate2 1.1.4 to 1.1.9

Base `dc5a4e564e38c699f2880d3fda590bedc2e69f3f84cd48b457bd892ce61d0aa9`,
target `843fba2746e448b37e26a819579957415c8cef339bf08564fe8b7ddbd959573c`.

The zlib-rs back end now uses the safe Rust interface of zlib-rs instead of its C
interface; checksums come from zlib-rs too. The miniz_oxide file was only renamed. The C
back ends are not enabled here and were read only as far as they changed.

### icu_collections 2.1.1 to 2.3.0

Base `4c6b649701667bbe825c3b7e6388cb521c23d88644678e83c0c4d0a621a34b43`,
target `fa68d21081c4a05d5a901a1c62add574c77048b6a1c67be3b50ce0b60d4ca513`.

Casts between transparent wrappers go through pointers instead of transmute.
contains_set now checks several ranges inside one range. Trie lookups keep their bounds
checks.

### icu_provider 2.1.1 to 2.3.1

Base `85962cf0ce02e1e0a629cc34e7ca3e373ce20dda4c4d7294bbd0bf1fdb59e614`,
target `d27bbb9d3abbefac45d55f647c9de1d44aafcd1186eb91879afef17c396c3e73`.

Marker attributes may contain single slashes inside; the check runs before the unchecked
cast. Boxed values are cast with into_raw and from_raw instead of transmute. Baked data
tables use 32-bit indexes.

### md-5 0.10.5 to 0.11.0

Base `6365506850d44bff6e2fbcb5176cf63650e48bd45ef2fe2665ae1570e0f4b9ca`,
target `69b6441f590336821bb897fb28fc622898ccceb1d6cea3fde5ea86b090c4de98`.

The portable code has the same constants and 64 steps as before (compared by script).
New LoongArch assembly reads the blocks and the table only and declares its clobbers; no
other target uses it. MD5 is broken for security purposes by design.

### oid-registry 0.8.1 to 0.7.1

Base `12f40cff3dde1b6087cc5d5f5d4d65712f34016a03ed60e9c08dcc392736b5b7`,
target `a8d8034d9489cdaf79228eb9f6a3b8d7bb32ba00d6645ebd48eef4077ceb5bd9`.

Safe code. The older release lacks one PKIX entry and uses the constant name
INHIBITANT_ANY_POLICY. Its build script only writes the table generated from the bundled
assets/oid_db.txt to OUT_DIR, as in 0.8.1.

### signal-hook-registry 1.4.1 to 1.4.8

Base `d8229b473baa5980ac72ef434c4415e70c4b5e71b423043adb4ba059f89c99a1`,
target `c4db69cba1110affc0e9f7bcd48bbf87b3f4fc7c61fc9155afd4c469eb3d6c1b`.

The global state moved from static mut to an AtomicPtr set once and never freed; the
handler now saves and restores errno. Maps became small vectors, so the handler still
does not allocate. Registration order is kept.

### simd-adler32 0.3.7 to 0.3.9

Base `d66dc143e6b11c1eddc06d5c423cfc97062865baf299914ab64caa38182078fe`,
target `703d5c7ef118737c72f1af64ad2f6f8c5e1921f818cdcb97b8fe6fc69bf66214`.

New NEON and changed SIMD paths. Every load stays inside a 32-byte chunk, and the 16-
and 32-bit sums cannot overflow at the block size of 173 chunks. Runtime or compile-time
feature checks guard each path.

### subtle 2.5.0 to 2.6.1

Base `81cdd64d312baedb58e21336b31bc043b77e01cc99033ce76ef539f78e965ebc`,
target `13c2bddecc57b384dee18652358fb23172facb8a2c51ccc10d74c157bdea3292`.

The optimisation barrier became generic over Copy types and is still a volatile read of
an owned value; new BlackBox wrapper. BlackBox derives Debug, so it can print what it
holds.

### sys-locale 0.3.1 to 0.3.2

Base `e801cf239ecd6ccd71f03d270d67dd53d13e90aab208bf4b8fe4ad957ea949b0`,
target `8eab9a99a024a169fe8a903cf9d4a3b3601109bcc13bd9e3c6fff259138626c4`.

Unix part now reads LANGUAGE, LC_ALL, LC_MESSAGES and LANG and strips encoding and
modifier. The Windows part only trims at the first NUL inside its buffer.

### thread_local 1.1.4 to 1.1.9

Base `5516c27b78311c50bf42c071425c560ac799b11c30b31f87e3081965fe5e0180`,
target `f60246a4944f24f6e018aa17cdeffb7818b76356965d03b07d6a9886e8962185`.

Bucket n now holds 2^n entries, id + 1 selects the bucket, so index and size agree with
every allocation and release. A lost race for a new bucket frees the own allocation
after compare_exchange. The thread id is a const thread-local plus a guard that returns
the id.

### tokio-stream 0.1.14 to 0.1.18

Base `397c988d37662c7dda6d2208364a706264bf3d6138b11d436cbac0ad38832842`,
target `32da49809aab5c3bc678af03902d4ccddea2a87d028d86392a4b1560c6906c70`.

Safe code. New peekable, next_many and chunks remainder; size hints of the receiver
wrappers. No timer or pinning logic changed.

### try-lock 0.2.4 to 0.2.5

Base `3528ecfd12c466c6f163363caf2d02a71161dd5e1cc6ae7b34207ea2d42d81ed`,
target `e421abadd41a4225275504ea4d6566923418b7f05506fbc9c0fe86ba7396114b`.

new() became const, and into_inner no longer needs an unsafe block. Locking is
unchanged.

Held back earlier: the reviews of 2026-11-03 and 2026-12-23 found that the deprecated
safe method try_lock_order accepts orderings that are too weak and so permits a data
race. The same method is in 0.2.4. Its deprecation notice names this fault, and a
program is affected only if it chooses the weak ordering itself. The only user here,
want, calls try_lock_explicit with SeqCst. I accept the package with this known fault.

### unicase 2.8.1 to 2.9.0

Base `75b844d17643ee918803943289730bec8aac480150456169e647ed0b576ba539`,
target `dbc4bc3a9f746d862c45cb89d705aa10f187bb96c76001afab07a0d35ce60142`.

From picks the ASCII or Unicode comparison by content instead of always Unicode. The
folding table gained the new letters of the Unicode update; ranges and offsets in the
added lines agree with their neighbours.

### winnow 1.0.3 to 1.0.4

Base `0592e1c9d151f854e6fd382574c3a0855250e1d9b2f99d9281c6e6391af352f1`,
target `23b97319f7b8343df12cc98938e5c3eb436064524c8d2b4e30a1d3a36eecdf81`.

Renamed type parameters, and seq! takes up to 32 fields. No new unsafe code.

### yoke 0.8.0 to 0.8.3

Base `5f41bb01b8226ef4bfd589436a297c53d118f65921786300e427be8d487695cc`,
target `709fe23a0424b6a435d82152b1bd3fdfb0833487d5fa90d05d42762a9891fef5`.

CartableOptionPointer is Send and Sync only if its cart is. replace_cart keeps the
borrowed value in ManuallyDrop while foreign code runs. References are cast through
pointers instead of transmute; new map_with_cart functions keep the cart that the result
borrows from.

### zerovec-derive 0.11.1 to 0.11.6

Base `5b96237efa0c878c64bd89c436f661be4e46b2f3eff1ebb976f7ef2321d2f58f`,
target `34df6fc39dbd26ddc9c10e6a2984476e13acce22e64e4487636ef494369225da`.

Fixes a hole: make_ule on enums accepted some byte values without a matching variant
when the discriminants had gaps and did not start at zero, and then transmuted them. Now
every value is matched exactly. Fat pointers are built with slice_from_raw_parts instead
of a slice reference of the wrong length.
