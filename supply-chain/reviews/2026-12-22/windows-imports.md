# Windows target import libraries, 2026-12-22

Reviewer: Codex (AI), one review. These assessments apply only to the individual crates.io archives in the table. Both Cargo graphs use these exact packages. I checked every archive checksum against both locks and compared its complete regular-file inventory and contents to the local unpacked sources, excluding Cargo's own extraction marker. I reviewed the Rust sources, both Cargo manifests per release, native archive structure, import bindings and machine-code templates. Neither the source of the operating system libraries nor their consumers are certified here.

## Source and build behavior

All sixteen packages share byte-identical build.rs and src/lib.rs. I compared the original and Cargo-normalized manifests within each version after replacing only the crate name. The only targets are the library and build script. There are no dependencies, features, build helpers or procedural macros. The 0.53.1 manifests add documentation and lint metadata and include a lockfile with the package itself. In both versions the library is only a no_std attribute. The script reads CARGO_MANIFEST_DIR and prints one native link search directive for its lib child. There are no other Rust operations. The directory contains only the single expected target-specific archive. The script relies on Cargo providing a trusted Unicode package path free of line breaks, and the build process must prevent modification of the cached files or search path. A missing or non-Unicode variable fails the build.

I compiled the shared build script with rustc 1.98.1 on macOS ARM64 and executed it with each package's actual manifest path. Each output matched the expected directive. I separately built all sixteen library roots as Rust 2021 rlibs on that host. These checks exercise the Rust portions, not a Windows link or execution.

## Import records

I decoded the archive formats and reviewed every distinct class of COFF sections, symbol declarations, relocation patterns and thunk instructions, then checked their instances over **345,334 object members**. The verification aid beside this report can reproduce the structural checks with Python 3.11+ and each locked package unpacked in the standard crates.io cache. Run with assertions enabled.

```sh
python3 windows-import-check.py /path/to/harness-runtime /path/to/lingxi-app
```

Verifier SHA-256: `d950d51cc6a0246b0b552e1833bcdaa63026b8a32e7b86b6bd77333163e17280`.

- The MSVC and GNU LLVM archives use short import records. I checked machine IDs, zero timestamps, record lengths, the type/name flags, ASCII names and matching DLL filenames. On x86 the flags request prefix removal or undecoration of the leading underscore and trailing byte count. Other targets import by name. There are no ordinal-only imports. Three conventional objects per library supply a descriptor, null descriptor and null thunk. Their import sections contain zeroed slots, the library basename, and the three descriptor RVA relocations. MSVC also includes a non-executable CodeView section identifying the library and Microsoft linker. These archives have no executable sections.
- GNU x86 and x86-64 archives use two metadata objects per DLL and one import object per function. The only nonempty executable section is always exactly `ff 25 00 00 00 00 90 90`, an indirect jump with a relocatable operand and two NOPs. I checked the operand relocation to the import address table section on x86 and the corresponding import pointer symbol on x86-64. I traced the zero-initialized address and lookup slots to their hint/name entries and the references through the descriptor to each DLL name. I checked the three descriptor relocations and the null entries. No other branch, initialization code or linker directive section appeared.
- The first archive symbol indexes point to members declaring those names and cover the defined name sets. Where present, the second indexes resolve via their member tables to the same symbol sets. Distinct linker names can be fewer than total records, including repeated null descriptors. Every target has the same function/library pairs for its release after removing 32-bit calling-convention decorations. The three 32-bit archives also agree on decorated names. Across each ABI, 0.52.6 contains 20,551 imports from 371 libraries and 0.53.1 contains 20,567 from 374.
- I compared the decoded pairs to the union of published Rust link declarations in the independently packaged, lock-verified windows 0.58.0 and windows-sys 0.52.0, 0.60.2 and 0.61.2. This accounts for explicit link names such as the SystemFunction aliases in advapi32.dll. Three additional pairs in each release do not occur in that extracted declaration set. They are DoPrivacyDlg in shdocvw.dll and InitializeXamlDiagnostic and InitializeXamlDiagnosticsEx in windows.ui.xaml.dll. I confirmed the same entries in the older 0.48.5 MSVC archives and the x86-64 and ARM64 GNU LLVM archives. No tracked Rust file in either product directly names them. They are plain import records with the same constraints as the rest.
- The verifier is specific to these files. It checks the executable and import semantics described above, not byte-for-byte reproducibility of the upstream generator, symbol signatures, compiler provenance or every field of debugging metadata. A caller must supply correct FFI signatures, use the matching architecture and ABI, and ensure trusted DLL resolution. Existence of any particular export on a given Windows installation is outside this assessment. No Windows process was run. An import stub provides no guarantee of the target API's safety.

I assess each of the following exact packages as safe-to-deploy for its documented import-library role. The count columns exclude the archive indexing and long-name tables.

| Crate | Version | Archive SHA-256 | Native library SHA-256 | Object members | Indexed names | Imports |
|---|---|---|---|---:|---:|---:|
| `windows_aarch64_gnullvm` | 0.52.6 | `32a4622180e7a0ec044bb555404c800bc9fd9ec262ec147edd5989ccd0c02cd3` | `cd18bd02383f76d06385b08252519dc0244b56db48f40ac3f5a30dbc376156bc` | 21664 | 41843 | 20551 |
| `windows_aarch64_gnullvm` | 0.53.1 | `a9d8416fa8b42f5c947f8482c43e7d89e73a173cead56d044f6a56104a6d1b53` | `ae641992d5e3482c197440243af6a68e1292b3d52fad1ca0a0f636f3b43cfc16` | 21689 | 41881 | 20567 |
| `windows_aarch64_msvc` | 0.52.6 | `09ec2a7bb152e2252b53fa7803150007879548bc709c039df7627cabbd05d469` | `ca85dd7757f338ba00d0bc19229f176ee426a707425ee4fcf205ec491a95bd5a` | 21664 | 41843 | 20551 |
| `windows_aarch64_msvc` | 0.53.1 | `b9d782e804c2f632e395708e99a94275910eb9100b2114651e04744e9b125006` | `823c9f94849453e83268d226660c74a9d655c8891ce95331054c40da5ae02a04` | 21689 | 41881 | 20567 |
| `windows_i686_gnu` | 0.52.6 | `8e9b5ad5ab802e97eb8e295ac6720e509ee4c243f69d781394014ebfe8bbfa0b` | `5a94ca1fca8c0f897380a2c857f246c0a34a0796218f2700d70cd724b5fe127c` | 21293 | 41844 | 20551 |
| `windows_i686_gnu` | 0.53.1 | `960e6da069d81e09becb0ca57a65220ddff016ff2d6af6a223cf372a506593a3` | `d6183a5af92b7d791c606f7051a2b5ba1580686c965fb8c0b9ae8dbfa62d17a1` | 21315 | 41882 | 20567 |
| `windows_i686_gnullvm` | 0.52.6 | `0eee52d38c090b3caa76c563b86c3a4bd71ef1a819287c19d586d7334ae8ed66` | `3c4f19addd23d359f1ec7664e902ce3cc587e526cd24c6e6f9ed183678295e1f` | 21664 | 41845 | 20551 |
| `windows_i686_gnullvm` | 0.53.1 | `fa7359d10048f68ab8b09fa71c3daccfb0e9b559aed648a8f95469c27057180c` | `8e6bef2a6176b802d7ba432ac65958f80297730ad70e1efbeb766ea5511835a0` | 21689 | 41883 | 20567 |
| `windows_i686_msvc` | 0.52.6 | `240948bc05c5e7c6dabba28bf89d89ffce3e303022809e73deaefe4f6ec56c66` | `820506ebd44db30b5f429891fe629f31be412e583001b13df7ed8847886ad178` | 21664 | 41845 | 20551 |
| `windows_i686_msvc` | 0.53.1 | `1e7ac75179f18232fe9c285163565a57ef8d3c89254a30685b57d83a38d326c2` | `4ce4971b921e64003d091dd6dc75fb58662b39e4751c69058cc1482463c41839` | 21689 | 41883 | 20567 |
| `windows_x86_64_gnu` | 0.52.6 | `147a5c80aabfbf0c7d901cb5895d1de30ef2907eb21fbbab29ca94c5b08b1a78` | `33f0f658b3d2108a4b7ba7809e2dcb5ad0431d9c474be5adc5efa2944f24f665` | 21293 | 41842 | 20551 |
| `windows_x86_64_gnu` | 0.53.1 | `9c3842cdd74a865a8066ab39c8a7a473c0778a3f29370b5fd6b4b9aa7df4a499` | `95b200f691fd75e562be82c3c07feddc06d92bb093dbc396e2294fe8bfb84341` | 21315 | 41880 | 20567 |
| `windows_x86_64_gnullvm` | 0.52.6 | `24d5b23dc417412679681396f2b49f3de8c1473deb516bd34410872eff51ed0d` | `7d7617eae9e20e8026c39861f3c59906772bc8370996b9de45d12f53e4c78465` | 21664 | 41843 | 20551 |
| `windows_x86_64_gnullvm` | 0.53.1 | `0ffa179e2d07eee8ad8f57493436566c7cc30ac536a3379fdf008f47f6bb7ae1` | `0d86a468e1b9b36fddd4f2987dea4c29308ab0ea8adb9e847ed9d11b41f7af0c` | 21689 | 41881 | 20567 |
| `windows_x86_64_msvc` | 0.52.6 | `589f6da84c646204747d1270a2a5661ea66ed1cced2631d546fdfb155959f9ec` | `24d8cbc445955b0d48041948a3c71ce2cddb948c089b25ec7106fadd9f3efde0` | 21664 | 41843 | 20551 |
| `windows_x86_64_msvc` | 0.53.1 | `d6bbff5f0aada427a1e5a6da5f1f98158182f26556f345ac9e04d36d0ebed650` | `34b8a86432177dc82c1fe0d34a941502e27a3b3f36bd7e54d6b96a70530bb285` | 21689 | 41881 | 20567 |
