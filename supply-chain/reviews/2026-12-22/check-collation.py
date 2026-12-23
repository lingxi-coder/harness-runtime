"""Emit checked Rust tests from the pinned icu_collator_data archive."""
from pathlib import Path
import hashlib, re, sys, tarfile

src = Path(sys.argv[1])
assert hashlib.sha256(src.read_bytes()).hexdigest() == "f7d7e54efdddeb1208c08dd5d32b53a879ac00d2d3d051b2255fd26821d16368"
out=['use icu_collections::codepointtrie::{CodePointTrie, CodePointTrieHeader, TrieType};',
     'use zerovec::ZeroVec;', 'use zerotrie::ZeroTrieSimpleAscii;']
field_types = {'ces':'u64','ce32s':'u32','contexts':'u16','last_primaries':'u16',
               'compressible_bytes':'u16','secondaries':'u16','reorder_table':'u8','reorder_ranges':'u32'}
lookup = {'diacritics':(4,3), 'metadata':(112,9), 'reordering':(59,30), 'tailoring':(102,93)}
counts = {'trie':0,'vec':0}
with tarfile.open(src) as arc:
    for kind in ['diacritics','metadata','reordering','tailoring','root','jamo','special_primaries']:
        file = f'icu_collator_data-2.3.0/data/collation_{kind}_v1.rs.data'
        text=arc.extractfile(file).read().decode()
        literals=[]
        def sub(m):
            literals.append(m[0])
            return f'B{len(literals)-1}'
        text=re.sub(r'b"(?:[^"\\]|\\.)*"',sub,text)
        used=set()
        def data(i):
            assert i not in used
            used.add(i)
            return literals[int(i)]
        out.append('#[test] fn '+kind+'(){')
        if kind in lookup:
            ids,size=lookup[kind]
            store,=re.findall(r'ZeroTrieSimpleAscii \{ store: B(\d+) \}',text)
            if 'from_trie_and_refs_unchecked' in text:
                refs,=re.findall(r'from_trie_and_refs_unchecked\(.+?, &\[([^\]]+)\]\)',text)
                assert len(refs.split(', '))==size
            else:
                assert 'from_trie_and_values_unchecked(TRIE, VALUES)' in text
                assert text.count('icu::collator::provider::CollationData {')+text.count('icu::collator::provider::CollationReordering {')==size
            out.extend([f'let t=ZeroTrieSimpleAscii::from_bytes({data(store)});',
                        'let m=t.to_btreemap();',f'assert_eq!(m.len(),{ids});',
                        f'assert!(m.values().all(|v|*v<{size}));',
                        'for (k,v) in &m {assert_eq!(t.get(k),Some(*v));}',
                        'let t2=ZeroTrieSimpleAscii::try_from_btree_map_str(&m).unwrap();',
                        'assert_eq!(t2.as_bytes(),t.as_bytes());'])
            if kind=='metadata':
                out.append("""
                for key in m.keys(){
                    let locale=key.replace(char::from(30),"-u-co-").parse::<icu_locale_core::Locale>().unwrap();
                    let coll=icu_collator::Collator::try_new(locale.into(),Default::default()).unwrap();
                    for (a,b) in [("A","B"),("a","à"),("ø","ö"),("ß","ss"),("中文","日文"),("글","한"),("","ü"),("🐚","🦀")]{
                        assert_eq!(coll.compare(a,b),coll.compare(b,a).reverse());
                    }
                    assert_eq!(coll.compare("é","e\\u{301}"),std::cmp::Ordering::Equal);
                }
                """)
        vec=r'unsafe \{ zerovec::ZeroVec::from_bytes_unchecked\(B(\d+)\) \}'
        for field,i in re.findall(r'(\w+): '+vec,text):
            counts['vec']+=1
            ty=field_types[field]
            out.append(f'let _v=ZeroVec::<{ty}>::parse_bytes({data(i)}).unwrap();')
            if field=='reorder_table':
                out.append('assert_eq!(_v.len(),256);')
        for h,i,j,err in re.findall(r'CodePointTrieHeader (\{[^}]+\}), '+vec+', '+vec+r', (\d+u32)\)',text):
            h=h.replace('icu::collections::codepointtrie::','')
            assert re.fullmatch(r'\{ high_start: \d+u32, shifted12_high_start: \d+u16, index3_null_offset: \d+u16, data_null_offset: \d+u32, null_value: \d+u32, trie_type: TrieType::(Fast|Small) \}',h)
            counts['trie']+=1
            counts['vec']+=2
            out.extend(['{',f'let ix=ZeroVec::<u16>::parse_bytes({data(i)}).unwrap();',
                        f'let d=ZeroVec::<u32>::parse_bytes({data(j)}).unwrap();',
                        f'let t=CodePointTrie::try_new(CodePointTrieHeader {h},ix,d).unwrap();',
                        f'assert_eq!(t.error_value(),{err});',
                        'for u in 0..=0x10ffff {std::hint::black_box(t.get32(u));}','}'])
        assert len(used)==len(literals), (kind,len(used),len(literals))
        out.append('}')
assert counts=={'trie':94,'vec':383},counts
Path(sys.argv[2]).write_text('\n'.join(out))
