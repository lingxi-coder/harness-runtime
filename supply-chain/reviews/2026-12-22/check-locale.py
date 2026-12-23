"""Emit integration tests validating the exact icu_locale_data archive."""
from pathlib import Path
import hashlib, re, sys, tarfile
src=Path(sys.argv[1])
assert hashlib.sha256(src.read_bytes()).hexdigest()=='d37d91460e362a5cf58907cd7ce871411775ee6294e49a5cc8e6cec16dfa75ea'
out=['''use zerovec::{ZeroVec,ZeroSlice,VarZeroCow,vecs::{VarZeroVec16,VarZeroSlice32}};
use tinystr::{UnvalidatedTinyAsciiStr as U,TinyAsciiStr};
use icu_locale_core::subtags::{Language,Script,Region,Variant};
use icu_collections::{codepointinvlist::CodePointInversionList,codepointinvliststringlist::CodePointInversionListAndStringList};
fn trie(bytes:&[u8], size:usize, ids:usize){
 use zerotrie::ZeroTrieSimpleAscii;
 let t=ZeroTrieSimpleAscii::from_bytes(bytes);
 let m=t.to_btreemap();
 assert_eq!(m.len(),ids);
 for (k,v) in &m{assert!(*v<size);assert_eq!(t.get(k),Some(*v));}
 assert_eq!(ZeroTrieSimpleAscii::try_from_btree_map_str(&m).unwrap().as_bytes(),t.as_bytes());
}
fn exemplar(points:&[u8],size:usize,strings:Option<&[u8]>){
 let c=CodePointInversionList::try_from_inversion_list(ZeroVec::parse_bytes(points).unwrap()).unwrap();
 assert_eq!(c.size(),size);
 let s=strings.map(|b|VarZeroVec16::<str>::parse_bytes(b).unwrap()).unwrap_or_default();
 CodePointInversionListAndStringList::try_from(c,s).unwrap();
}''']
aliases={'sgn_region':('U<3>','Language'),'language_len2':('U<2>','str'),'language_len3':('U<3>','str'),
         'script':('U<4>','Script'),'region_alpha':('U<2>','Region'),'region_num':('U<3>','Region'),
         'complex_region':('U<3>','ZeroSlice<Region>'),'variant':('U<8>','Variant'),'subdivision':('U<7>','TinyAsciiStr<7>')}
likely={'script_region':('(U<4>,U<3>)','Language'),'script':('U<4>','(Language,Region)'),'region':('U<3>','(Language,Script)'),
        'language_script':('(U<3>,U<4>)','Region'),'language_region':('(U<3>,U<3>)','Script'),'language':('U<3>','(Script,Region)')}
ids=blobs=sets=maps=0
with tarfile.open(src) as arc:
 mod=arc.extractfile('icu_locale_data-2.3.0/data/mod.rs').read().decode()
 names=re.findall(r'include!\("(\w+).rs.data"\)',mod)
 assert len(set(names))==len(names)==28
 for name in names:
    text=arc.extractfile(f'icu_locale_data-2.3.0/data/{name}.rs.data').read().decode()
    out.append('#[test] fn '+name+'(){')
    values=[]
    def sub(m):
        values.append(m[0])
        return f'B{len(values)-1}'
    text=re.sub(r'b"(?:[^"\\]|\\.)*"',sub,text)
    used=set()
    def b(i):
        i=int(i)
        assert i not in used
        used.add(i)
        return values[i]
    if 'const TRIE:' in text:
        n=int(re.search(r'(\d+) data identifiers',text)[1])
        size=int(re.search(r'(\d+) unique structs?',text)[1])
        assert re.search(r'store: B0[ ,]',text)
        ids+=n
        out.append(f'trie({b(0)},{size},{n});')
        if 'DataForVarULEs' in text:
            ty='icu_locale::provider::names::MenuNamePartsULE' if '_menu_' in name else 'str'
            out.append(f'assert_eq!(VarZeroSlice32::<{ty}>::parse_bytes({b(1)}).unwrap().len(),{size});')
        elif 'essentials' in name:
            assert size*2==len(values)-1
            for i in range(1,len(values)):
                out.append(f'VarZeroCow::<icu_pattern::DoublePlaceholderPattern>::parse_bytes({b(i)}).unwrap();')
        else:
            rows=re.findall(r'CodePointInversionList::from_parts_unchecked\(([^\n]*?), (\d+)u32\)\n +\},\n +([^\n]+),\n',text)
            assert len(rows)==size,(name,len(rows),size)
            sets+=size
            for points,count,strings in rows:
                p='b""' if points=='zerovec::ZeroVec::new()' else b(re.search(r'\(B(\d+)\)',points)[1])
                s='None' if strings=='zerovec::vecs::VarZeroVec16::new()' else 'Some('+b(re.search(r'\(B(\d+)\)',strings)[1])+')'
                out.append(f'exemplar({p},{count},{s});')
    elif 'script_direction' in name:
        for i in [0,1]:
            out.append(f'let v=ZeroVec::<U<4>>::parse_bytes({b(i)}).unwrap();assert!(v.iter().zip(v.iter().skip(1)).all(|(x,y)|x<y));')
    else:
        if 'aliases' in name:
            out.append(f'VarZeroVec16::<icu_locale::provider::LanguageStrStrPairVarULE>::parse_bytes({b(0)}).unwrap();')
        for field,i,j in re.findall(r'(\w+): unsafe \{\n +#\[allow\(unused_unsafe\)\]\n +zerovec::ZeroMap::from_parts_unchecked\(.+?\(B(\d+)\).+?\(B(\d+)\)',text):
            kt,vt=(aliases if 'aliases' in name else likely)[field]
            vec='VarZeroVec16' if vt in ('str','ZeroSlice<Region>') else 'ZeroVec'
            out.append(f'let k=ZeroVec::<{kt}>::parse_bytes({b(i)}).unwrap();let v={vec}::<{vt}>::parse_bytes({b(j)}).unwrap();assert_eq!(k.len(),v.len());assert!(k.iter().zip(k.iter().skip(1)).all(|(x,y)|x<y));')
            maps+=1
    assert len(used)==len(values),(name,len(used),len(values))
    blobs+=len(used)
    out.append('}')
assert sets==558 and maps==18
print(ids,blobs,sets,maps)
Path(sys.argv[2]).write_text('\n'.join(out))
