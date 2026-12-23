"""Generate checked tests from a local icu_normalizer_data-2.3.0 archive."""
import hashlib, re, sys, tarfile
from pathlib import Path

src = Path(sys.argv[1])
assert hashlib.sha256(src.read_bytes()).hexdigest() == "1563da1ed3e0b3bf3d74c9b85917ac9c56464d2f57242270c09c9e752f8021a0"
fields = {"nfc": ["u16"], "nfd_data": ["u16","u32"], "nfd_supplement": ["u16","u32","char"],
          "nfd_tables": ["u16","char"], "nfkd_data": ["u16","u32"],
          "nfkd_tables": ["u16","char"], "uts46_data": ["u16","u32"]}
out = ['use icu_collections::codepointtrie::{CodePointTrie, CodePointTrieHeader, TrieType};',
       'use zerovec::ZeroVec;', '#[test] fn check_vectors_and_tries(){']
templates=set()
with tarfile.open(src) as arc:
    for name, types in fields.items():
        file = f"icu_normalizer_data-2.3.0/data/normalizer_{name}_v1.rs.data"
        text=arc.extractfile(file).read().decode()
        literals=re.findall(r'b"(?:[^"\\]|\\.)*"',text)
        assert len(literals)==len(types)==text.count('from_bytes_unchecked(')
        out.append('{')
        for i,(t,b) in enumerate(zip(types,literals)):
            assert 'from_bytes_unchecked('+b+')' in text
            out.append(f'let v{i}=ZeroVec::<{t}>::parse_bytes({b}).unwrap();')
            out.append(f'assert_eq!(v{i}.as_bytes(), {b});')
        if types[:2]==['u16','u32']:
            header, = re.findall(r'CodePointTrieHeader (\{[^}]+\})',text)
            header=header.replace('icu::collections::codepointtrie::','')
            assert re.fullmatch(r'\{ high_start: \d+u32, shifted12_high_start: \d+u16, index3_null_offset: \d+u16, data_null_offset: \d+u32, null_value: \d+u32, trie_type: TrieType::(Fast|Small) \}',header)
            assert 'from_bytes_unchecked('+literals[1]+') }, 0u32)' in text
            out.append('let t=CodePointTrie::try_new(CodePointTrieHeader '+header+',v0,v1).unwrap();')
            out.append('assert_eq!(t.error_value(),0); for u in 0..=0x10ffff { std::hint::black_box(t.get32(u)); }')
        if name.endswith('tables'):
            out.append('for u in v0.iter(){assert!(char::from_u32(u.into()).is_some());}')
        out.append('}')
        marker='normalizer_'+name+'_v1'
        template=re.sub(r'pub const SINGLETON.*?;\n        \}', 'PAYLOAD', text, flags=re.S)
        template=template.replace(marker,'#').replace(marker.upper(),'#').replace(''.join(w.capitalize() for w in marker.split('_')),'#')
        templates.add(re.sub(r'\d+B\[','N[', template))
assert len(templates)==1, len(templates)
out.append('}')
out.append("""
#[test] fn compare_unicode17() {
 use unicode_normalization::UnicodeNormalization;
 use icu_normalizer::{ComposingNormalizer,DecomposingNormalizer};
 let (nfc,nfkc)=(ComposingNormalizer::new_nfc(),ComposingNormalizer::new_nfkc());
 let (nfd,nfkd)=(DecomposingNormalizer::new_nfd(),DecomposingNormalizer::new_nfkd());
 assert_eq!(unicode_normalization::UNICODE_VERSION,(17,0,0));
 let mut buf=[0u8;4];
 for c in (0..=0x10ffff).filter_map(char::from_u32){
    let s:&str=c.encode_utf8(&mut buf);
    assert!(nfd.normalize(s).chars().eq(s.nfd()),"nfd {c:?}");
    assert!(nfkd.normalize(s).chars().eq(s.nfkd()),"nfkd {c:?}");
    assert!(nfc.normalize(s).chars().eq(s.nfc()),"nfc {c:?}");
    assert!(nfkc.normalize(s).chars().eq(s.nfkc()),"nfkc {c:?}");
    let parts:String=s.nfd().collect();
    if parts!=s {assert!(nfc.normalize(&parts).chars().eq(parts.nfc()),"compose {c:?}");}
 }
}
""")
Path(sys.argv[2]).write_text('\n'.join(out))
