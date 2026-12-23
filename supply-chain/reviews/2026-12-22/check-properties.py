"""Generate checked Rust tests for the exact icu_properties_data archive."""
from pathlib import Path
import hashlib,re,sys,tarfile
src=Path(sys.argv[1])
assert hashlib.sha256(src.read_bytes()).hexdigest()=='e590f038c1464a96894fd6d10127e90a8be4509f56ff7ecef851b15cee0b7caa'
out=['use icu_collections::{codepointtrie::{CodePointTrie,CodePointTrieHeader,TrieType},codepointinvlist::CodePointInversionList,codepointinvliststringlist::CodePointInversionListAndStringList};',
     'use zerovec::{ZeroVec,ZeroSlice,vecs::VarZeroVec16,ule::NichedOption};',
     'use zerotrie::ZeroTrieSimpleAscii;']
templates=set()
total=0
with tarfile.open(src) as arc:
    mod=arc.extractfile('icu_properties_data-2.3.0/data/mod.rs').read().decode()
    names=re.findall(r'include!\("(\w+).rs.data"\)',mod)
    assert len(set(names))==len(names)==137
    assert sorted(names)==sorted(re.findall(r'impl_(property_\w+)!\(\$provider\)',mod))
    for name in names:
        text=arc.extractfile(f'icu_properties_data-2.3.0/data/{name}.rs.data').read().decode()
        vecs=re.findall(r'b"(?:[^"\\]|\\.)*"',text)
        assert len(vecs)==text.count('from_bytes_unchecked(')
        for v in vecs:
            assert 'from_bytes_unchecked('+v+')' in text
        total+=len(vecs)
        text=re.sub(r'b"(?:[^"\\]|\\.)*"','LITERAL',text)
        cls,=re.findall(r'pub const SINGLETON_\w+: .*?<icu::properties::provider::(\w+) as',text)
        tpl=re.sub(r'(?s)pub const SINGLETON.*?;\n        \}', 'PAYLOAD', text)
        tpl=tpl.replace(name,'#').replace(name.upper(),'#').replace(cls,'#')
        templates.add('\n'.join(line for line in tpl.splitlines() if not line.startswith('///')))
        out.append('#[test] fn '+name+'(){')
        if 'CodePointInversionList::from_parts_unchecked' in text:
            n,=re.findall(r'from_bytes_unchecked\(LITERAL\) \}, (\d+)u32\)',text)
            out.append(f'let c=CodePointInversionList::try_from_inversion_list(ZeroVec::parse_bytes({vecs[0]}).unwrap()).unwrap();assert_eq!(c.size(),{n});')
            if len(vecs)==2:
                out.append(f'CodePointInversionListAndStringList::try_from(c,VarZeroVec16::<str>::parse_bytes({vecs[1]}).unwrap()).unwrap();')
        elif 'CodePointTrie::from_parts_unstable_unchecked_v1' in text:
            h,err=re.findall(r'CodePointTrieHeader (\{[^}]+\}), .+?from_bytes_unchecked\(LITERAL\) \}, unsafe \{ zerovec::ZeroVec::from_bytes_unchecked\(LITERAL\) \}, (.+)\)',text)[0]
            h=h.replace('icu::collections::codepointtrie::','')
            assert re.fullmatch(r'\{ high_start: \d+u32, shifted12_high_start: \d+u16, index3_null_offset: \d+u16, data_null_offset: \d+u32, null_value: \d+u32, trie_type: TrieType::(Fast|Small) \}',h)
            err=err.replace('icu::properties::','icu_properties::')
            ty=re.match(r'(icu_properties::\w+::\w+)',err)[1]
            out.append(f'let t=CodePointTrie::<{ty}>::try_new(CodePointTrieHeader {h},ZeroVec::parse_bytes({vecs[0]}).unwrap(),ZeroVec::parse_bytes({vecs[1]}).unwrap()).unwrap();assert_eq!(t.error_value(),{err});')
            if len(vecs)==3:
                out.append(f'let ext=VarZeroVec16::<ZeroSlice<icu_properties::props::Script>>::parse_bytes({vecs[2]}).unwrap();')
                out.append('for u in 0..=0x10ffff {let raw=t.get32(u).0;assert!(raw<4096);if raw>=1024{let row=ext.get(usize::from(raw&1023)).unwrap(); assert!(!row.is_empty());}}')
            else:
                out.append('for u in 0..=0x10ffff {std::hint::black_box(t.get32(u));}')
        elif 'PropertyEnumToValueNameSparseMap' in text:
            out.append(f'let k=ZeroVec::<u16>::parse_bytes({vecs[0]}).unwrap();let v=VarZeroVec16::<str>::parse_bytes({vecs[1]}).unwrap();assert_eq!(k.len(),v.len());assert!(k.iter().zip(k.iter().skip(1)).all(|(x,y)|x<y));')
        elif 'PropertyEnumToValueNameLinearMap' in text:
            out.append(f'VarZeroVec16::<str>::parse_bytes({vecs[0]}).unwrap();')
        elif 'PropertyScriptToIcuScriptMap' in text:
            out.append(f'ZeroVec::<NichedOption<icu_locale_core::subtags::Script,4>>::parse_bytes({vecs[0]}).unwrap();')
        elif 'PropertyValueNameToEnumMap' in text:
            out.append(f'let t=ZeroTrieSimpleAscii::from_store(ZeroVec::<u8>::parse_bytes({vecs[0]}).unwrap());')
            out.append('let m=t.to_btreemap();for (k,v) in &m{assert_eq!(t.get(k),Some(*v));}assert_eq!(ZeroTrieSimpleAscii::try_from_btree_map_str(&m).unwrap().as_bytes(),t.as_bytes());')
        else:
            raise ValueError(name)
        out.append('}')
assert total==159 and len(templates)==1,(total,len(templates))
Path(sys.argv[2]).write_text('\n'.join(out))
