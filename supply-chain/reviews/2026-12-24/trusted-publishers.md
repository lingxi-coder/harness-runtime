# Trusted publishers

`cargo vet` accepts a version without a source review if its publisher is trusted for that
package. This store trusts a publisher for a package only if Mozilla or the Bytecode
Alliance, whose audits it imports, trusts the same publisher for the same package. The
entries in `audits.toml` copy the dates too: a version counts only if it was published on
or after the start and before the end.

Such an entry says who may publish. It is not a review of the code, and it also covers
later versions until the end date.

The entries were taken on 2026-12-24 from these files:

- Bytecode Alliance, Wasmtime: <https://github.com/bytecodealliance/wasmtime/blob/2984ebe33cde25d67ea118063785fd101690c13b/supply-chain/audits.toml>,
  SHA-256 `25bcdfa9e6a41b7140d3a503a14f8530183f3affe677f7fb50fc3a19e1beaa49`
- Mozilla, Firefox: <https://github.com/mozilla-firefox/firefox/blob/878c1c96d85577adc5109424749cafb2035bdb83/supply-chain/audits.toml>,
  SHA-256 `e95cad436aef217d114d50c55a5342286b10d91aaaa427728d99712a87502d15`
- Mozilla, cargo-vet: <https://github.com/mozilla/cargo-vet/blob/540fa98fcd22e9a4b5af77fc8be75ddaa4408145/supply-chain/audits.toml>,
  SHA-256 `d7129b43ece35764f96e8962eea99acdc590f0367139a7b9a6d295ba589d45b0`
- Mozilla, Glean: <https://github.com/mozilla/glean/blob/5be320cc640cfd438166f6b72bdacc6e4346dd13/supply-chain/audits.toml>,
  SHA-256 `3053e18c1cac073330aa8691e3711b09a7cb3004cf7a13fca5ac6ce2dcd6a19c`

Google's audit file has no trusted publishers. Entries of other projects, and entries
whose dates leave out the version in use, were not taken.

They cover 45 versions that had no review:

| Package | Version | Published | Publisher | Start | End | Trusted by |
| --- | --- | --- | --- | --- | --- | --- |
| anstream | 0.6.21 | 2025-10-02 | epage | 2023-03-16 | 2026-10-08 | Bytecode Alliance, Wasmtime |
| anstyle-parse | 0.2.7 | 2025-06-04 | epage | 2023-03-08 | 2026-10-08 | Bytecode Alliance, Wasmtime |
| async-trait | 0.1.89 | 2025-08-14 | dtolnay | 2019-07-23 | 2026-10-10 | Bytecode Alliance, Wasmtime |
| bytes | 1.12.1 | 2026-07-08 | Darksonn | 2021-01-11 | 2027-02-14 | Bytecode Alliance, Wasmtime |
| cc | 1.2.62 | 2026-05-08 | github:rust-lang/cc-rs | 2025-09-01 | 2027-10-22 | Mozilla, cargo-vet |
| clap_derive | 4.5.18 | 2024-09-20 | epage | 2021-12-08 | 2027-11-18 | Bytecode Alliance, Wasmtime |
| clap_lex | 0.7.7 | 2026-01-12 | epage | 2022-04-15 | 2027-11-18 | Bytecode Alliance, Wasmtime |
| cmake | 0.1.58 | 2026-03-26 | rust-lang-owner | 2022-10-29 | 2027-12-09 | Bytecode Alliance, Wasmtime |
| filetime | 0.2.29 | 2026-05-12 | alexcrichton | 2019-04-23 | 2027-10-21 | Mozilla, cargo-vet |
| h2 | 0.4.19 | 2026-08-24 | seanmonstar | 2019-03-13 | 2027-05-01 | Mozilla, Firefox |
| hashbrown | 0.14.5 | 2024-04-28 | Amanieu | 2019-04-02 | 2025-12-02 | Bytecode Alliance, Wasmtime |
| hashbrown | 0.16.1 | 2025-11-20 | rust-lang-owner | 2025-04-30 | 2027-01-24 | Bytecode Alliance, Wasmtime |
| hashbrown | 0.17.1 | 2026-05-09 | rust-lang-owner | 2025-04-30 | 2027-01-24 | Bytecode Alliance, Wasmtime |
| http | 1.4.0 | 2025-11-24 | seanmonstar | 2019-04-05 | 2027-12-07 | Bytecode Alliance, Wasmtime |
| httparse | 1.10.1 | 2025-03-03 | seanmonstar | 2019-07-03 | 2027-10-21 | Mozilla, cargo-vet |
| hyper | 1.9.0 | 2026-03-31 | seanmonstar | 2019-03-01 | 2027-10-21 | Mozilla, cargo-vet |
| hyper-util | 0.1.20 | 2026-02-02 | seanmonstar | 2022-01-15 | 2027-10-21 | Mozilla, cargo-vet |
| jiff | 1.0.2 | 2026-11-21 | github:BurntSushi/jiff | 2026-11-02 | 2027-11-18 | Bytecode Alliance, Wasmtime |
| jiff-core | 1.0.1 | 2026-11-18 | github:BurntSushi/jiff | 2026-11-02 | 2027-11-18 | Bytecode Alliance, Wasmtime |
| js-sys | 0.3.99 | 2026-05-22 | github:wasm-bindgen/wasm-bindgen | 2026-04-28 | 2027-10-22 | Mozilla, cargo-vet |
| libc | 0.2.186 | 2026-04-23 | rust-lang-owner | 2024-08-15 | 2026-10-10 | Bytecode Alliance, Wasmtime |
| linux-raw-sys | 0.12.1 | 2025-12-23 | sunfishcode | 2021-06-12 | 2027-09-08 | Mozilla, Firefox |
| mio | 1.2.0 | 2026-03-27 | Thomasdezeeuw | 2019-12-17 | 2027-04-27 | Mozilla, Firefox |
| parking_lot | 0.12.5 | 2025-10-03 | Amanieu | 2019-05-04 | 2026-04-29 | Mozilla, Firefox |
| quinn | 0.11.9 | 2025-08-27 | djc | 2019-09-09 | 2027-10-22 | Mozilla, cargo-vet |
| quinn-proto | 0.11.19 | 2026-09-30 | djc | 2019-09-09 | 2027-10-22 | Mozilla, cargo-vet |
| reqwest | 0.12.28 | 2025-12-22 | seanmonstar | 2019-03-04 | 2027-10-21 | Mozilla, cargo-vet |
| rustix | 1.1.6 | 2026-10-27 | sunfishcode | 2021-10-29 | 2027-10-11 | Bytecode Alliance, Wasmtime |
| rustls | 0.23.46 | 2026-10-14 | ctz | 2019-04-02 | 2027-12-09 | Bytecode Alliance, Wasmtime |
| rustls-pki-types | 1.14.1 | 2026-04-24 | djc | 2023-08-31 | 2027-10-22 | Mozilla, cargo-vet |
| rustls-webpki | 0.103.16 | 2026-10-20 | ctz | 2023-01-09 | 2027-10-22 | Mozilla, cargo-vet |
| ryu | 1.0.23 | 2026-02-08 | dtolnay | 2019-05-02 | 2026-06-18 | Mozilla, Glean |
| socket2 | 0.6.3 | 2026-03-06 | Thomasdezeeuw | 2020-09-09 | 2027-04-15 | Bytecode Alliance, Wasmtime |
| tokio | 1.53.3 | 2026-10-13 | Darksonn | 2020-12-25 | 2027-10-26 | Bytecode Alliance, Wasmtime |
| toml | 1.1.3+spec-1.1.0 | 2026-07-14 | epage | 2022-12-14 | 2027-01-08 | Mozilla, Glean |
| toml_write | 0.1.2 | 2025-06-06 | epage | 2025-04-25 | 2027-07-20 | Bytecode Alliance, Wasmtime |
| tower | 0.5.3 | 2026-01-12 | seanmonstar | 2024-09-09 | 2027-10-21 | Mozilla, cargo-vet |
| tower-http | 0.6.11 | 2026-05-18 | seanmonstar | 2024-09-23 | 2027-10-21 | Mozilla, cargo-vet |
| walkdir | 2.5.0 | 2024-03-01 | BurntSushi | 2019-06-09 | 2024-07-15 | Bytecode Alliance, Wasmtime |
| wasi | 0.11.1+wasi-snapshot-preview1 | 2025-06-10 | alexcrichton | 2020-06-03 | 2026-06-02 | Mozilla, cargo-vet |
| wasm-bindgen | 0.2.122 | 2026-05-22 | github:wasm-bindgen/wasm-bindgen | 2026-04-28 | 2027-10-22 | Mozilla, cargo-vet |
| wasm-bindgen-macro-support | 0.2.122 | 2026-05-22 | github:wasm-bindgen/wasm-bindgen | 2026-04-28 | 2027-10-22 | Mozilla, cargo-vet |
| webpki-roots | 1.0.11 | 2026-10-23 | ctz | 2019-07-21 | 2027-10-22 | Mozilla, cargo-vet |
| windows-sys | 0.52.0 | 2023-11-15 | kennykerr | 2021-11-15 | 2027-12-09 | Bytecode Alliance, Wasmtime |
| windows-sys | 0.60.2 | 2025-06-12 | kennykerr | 2021-11-15 | 2027-12-09 | Bytecode Alliance, Wasmtime |
