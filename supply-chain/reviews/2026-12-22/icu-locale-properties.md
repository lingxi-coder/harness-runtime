# ICU4X locale and property tables

Single source review by Codex (AI), 2026-12-22. No independent second reviewer. Each published archive SHA-256 matched both project Cargo locks and every member matched Cargo's local registry extraction. I compared the manifests, build scripts, library entry points, generated registration code, repeated provider templates and the distinct payload expressions. For the generated files I normalized marker names and payload declarations to inspect the common code, examined the distinct declaration forms and checked the embedded data through typed Rust parsers. The review does not independently reproduce each CLDR value or certify upstream dependencies.

Both crates have a no_std library and use build.rs to set a cfg when the ICU4X_DATA_DIR environment variable is present. It redirects include! to an external mod.rs. Trust that build input as executable source. This assessment covers the bundled modules with ICU4X_DATA_DIR absent. The build scripts use environment detection and Cargo directives without direct networking or subprocess invocation.

I found two shared provider templates. Singleton requests serve static payloads for the unknown locale, otherwise reporting an invalid request. Their optional ITER expansion uses the spelling BtreeSet, which can fail to compile. The tested default providers omit that arm. Locale-indexed providers attempt a direct lookup then walk fallback locales retaining the marker attributes until a match or the unknown locale, relying on trusted acyclic fallback data. A DRY-only arm in this latter template is empty. The default generated providers built successfully.

Validation used rustc 1.98.1 on aarch64-apple-darwin in an offline release consumer, with a lock seeded from Runtime. Each companion Python script accepts the exact registry archive path followed by an output Rust integration test path. Run with assertions enabled. The checked constructors use icu_collections 2.3.0, icu_locale_core 2.3.0, zerovec 0.11.8 with alloc and derive, and zerotrie 0.2.5 with alloc. No Miri, alternate targets or external data overlays were tested.

## icu_properties_data 2.3.0

Archive e590f038c1464a96894fd6d10127e90a8be4509f56ff7ecef851b15cee0b7caa. Script check-properties.py SHA-256 a91ada797d0d0d118e39005dcc742ade0e569174fe084479c21df09344684289.

All 137 provider tests passed with icu_properties 2.3.0. The registration list and individual module set agree. I matched the data constructors to their actual field types, including NichedOption for locale script codes. All 159 vector byte literals went through checked parsing. For the 70 inversion lists the checked constructor verifies valid range endpoints and recomputes the cardinality, which matched each stored size. The emoji set also passed checked string-list construction.

The 18 code point trie payloads passed CodePointTrie::try_new with their declared headers and typed index and data vectors. This checks the lengths and offsets needed for the unchecked fast path. Each error value matched. I exercised reads for every code point and checked that all referenced script-extension rows exist and are nonempty. Checked the two sparse property maps for equal key and value lengths and strictly sorted keys. The 17 ASCII property-name tries round-tripped every enumerated mapping and reproduced their encodings when rebuilt. This does not establish that every assigned name matches a particular locale policy.

## icu_locale_data 2.3.0

Archive d37d91460e362a5cf58907cd7ce871411775ee6294e49a5cc8e6cec16dfa75ea. Script check-locale.py SHA-256 e96ffd9edc0b639f3dff0a9f68ac7f4aafc0ab4dac45383d71b8dfb96fb79a78.

All 28 provider tests passed. To also check the display-name tables I enabled the optional unstable feature of icu_locale 2.3.1. The isolated consumer used icu_pattern 0.5.0 from a local extraction of the registry archive verified against the sparse index (SHA-256 2b3db611446bd92c246b03e4aa0bafa71ddb194af431ddbb42b9d70e4bfce1a0). No project dependency was changed.

The 759 byte literals include four singleton providers' data and 24 locale-indexed sets. Checked the concrete language, script, region, alias pair and identifier types against icu_locale's provider declarations. All 18 ZeroMap inputs had the same number of keys and values with strictly ascending keys. The script direction lists were sorted. Checked all 558 exemplar sets, including empty lists, through typed inversion-list and string-list constructors and compared cardinalities. I parsed the 24 pattern values as DoublePlaceholderPattern. The name tables used checked VarZeroSlice32 parsing with string or menu-part records as applicable.

The baked Data and DataForVarULEs lookup contracts require every trie value to be in bounds for the corresponding values array. I checked actual array or decoded record counts, enumerated all 137857 identifiers across the 24 tries, verified each index, required direct lookup agreement and rebuilt every trie with byte-identical results. These tests verify structure and indexing without exhaustively checking translations, alias semantics or every fallback chain.
