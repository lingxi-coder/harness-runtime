"""Offline verification aid for the 2026-12-22 Windows import-library review.
Run on trusted local crate caches using Python 3.11+ with assertions enabled.
The target set and COFF layouts are deliberately version-specific.
"""
from pathlib import Path as P
import struct, re, tomllib, tarfile, hashlib, sys, os

if not __debug__ or len(sys.argv) != 3:
    raise SystemExit(
        "Usage: python3 windows-import-check.py /path/to/harness-runtime /path/to/lingxi-app (assertions required)"
    )
src = next((P(os.environ.get("CARGO_HOME", P.home() / ".cargo")) / "registry/src").glob("index.*"))
cache = src.parent.parent / "cache" / src.name
locks = [tomllib.loads((P(repo) / "Cargo.lock").read_text())["package"] for repo in sys.argv[1:]]
sha = lambda b: hashlib.sha256(b).hexdigest()


def verify(name, ver):
    namever = f"{name}-{ver}"
    data = (cache / (namever + ".crate")).read_bytes()
    digest = sha(data)
    for lock in locks:
        assert any((p["name"], p["version"], p.get("checksum")) == (name, ver, digest) for p in lock)
    with tarfile.open(cache / (namever + ".crate")) as t:
        contents = {}
        for member in t:
            assert (
                member.isfile()
                and member.name.startswith(namever + "/")
                and not ".." in member.name.split("/")
            )
            assert member.name not in contents
            archived = t.extractfile(member).read()
            assert archived == (src / member.name).read_bytes()
            contents[member.name] = archived
        assert {
            str(f.relative_to(src))
            for f in (src / namever).rglob("*")
            if f.is_file() and f.name != ".cargo-ok"
        } == set(contents)
    return sha(data)


def ar(b):
    assert b[:8] == b"!<arch>\n"
    p = 8
    while p < len(b):
        h = b[p : p + 60]
        assert len(h) == 60 and h[-2:] == b"`\n"
        k = h[:16].rstrip()
        n = int(h[48:58])
        assert p + 60 + n <= len(b)
        yield p, k, b[p + 60 : p + 60 + n]
        p += 60 + n
        if p % 2:
            p += 1
    assert p == len(b)


def coff(m):
    arch, num, ts, pos, n, oh, c = struct.unpack_from("<HHIIIHH", m)
    assert not (ts or oh)
    sections = {}
    for i in range(num):
        name, ps, va, size, raw, rel, ln, nr, nl, flags = struct.unpack_from("<8sIIIIIIHHI", m, 20 + 40 * i)
        assert not (ps or va or ln or nl)
        sections[name.rstrip(b"\0")] = (
            flags,
            m[raw : raw + size],
            list(struct.iter_unpack("<IIH", m[rel : rel + nr * 10])),
        )
    ss = m[pos + 18 * n :]
    assert len(ss) == int.from_bytes(ss[:4], "little")
    sym = []
    i = 0
    while i < n:
        name, off, sid, typ, kind, naux = struct.unpack_from("<8sIhHBB", m, pos + 18 * i)
        if name.startswith(b"\0" * 4):
            name = ss[int.from_bytes(name[4:], "little") :].split(b"\0")[0]
        sym.append((i, name.rstrip(b"\0"), off, sid, typ, kind, naux))
        i += 1 + naux
    return arch, c, sections, sym


from collections import Counter
from struct import unpack_from as dec


def words(b, n, off, endian=">", width="I"):
    return dec(endian + str(n) + width, b, off)


def check_index(index, expected):
    (n,) = words(index, 1, 0)
    offsets = words(index, n, 4)
    names = index[4 * (n + 1) :].rstrip(b"\0").split(b"\0")
    assert len(names) == n
    for name, offset in zip(names, offsets):
        assert name in expected[offset], (name, offset, expected[offset])
    assert set(names) == set().union(*expected.values()), set().union(*expected.values()) - set(names)
    return set(names)


def check_second(index, expected):
    (n,) = words(index, 1, 0, "<")
    offsets = words(index, n, 4, "<")
    assert set(offsets) <= set(expected)
    (n2,) = words(index, 1, 4 * (n + 1), "<")
    refs = words(index, n2, 4 * (n + 2), "<", "H")
    names = index[4 * (n + 2) + 2 * n2 :].rstrip(b"\0").split(b"\0")
    assert len(names) == n2
    for name, ref in zip(names, refs):
        assert 1 <= ref <= n and name in expected[offsets[ref - 1]], (name, ref)
    return set(names)


def validate(d):
    name, v = d.name.rsplit("-", 1)
    x = name.startswith("windows_i686")
    arm = name.startswith("windows_aarch64")
    gnu = name.endswith("_gnu")
    ms = name.endswith("_msvc")
    mach = 0x14C if x else (0xAA64 if arm else 0x8664)
    w = 4 if x else 8
    rva = 7 if x else (2 if arm else 3)
    saved = verify(name, v)
    assert (d / "src/lib.rs").read_text() == "#![no_std]\n"
    assert (d / "build.rs").read_bytes() == (src / "windows_aarch64_gnullvm-0.53.1/build.rs").read_bytes()
    assert set(tomllib.loads((d / "Cargo.toml").read_text())) <= set(["package", "lib", "lints"])
    lib = next((d / "lib").glob("*"))
    assert lib.name == ("windows" if ms else "libwindows") + "." + v.rsplit(".", 1)[0] + ".0" + (
        ".lib" if ms else ".a"
    )
    b = lib.read_bytes()
    members = list(ar(b))
    expected = {}
    imports = set()
    heads = {}
    names = {}
    specials = []
    index = []
    descriptors = Counter()
    nulls = Counter()
    thunks = Counter()
    debug = set()
    for p, k, m in members:
        if k == b"/":
            index.append(m)
            continue
        if k == b"//":
            long = m
            continue
        if k.startswith(b"/"):
            label = re.split(rb"\x00|/\n", long[int(k[1:]) : int(k[1:]) + 256], maxsplit=1)[0]
        else:
            label = k.rstrip(b"/")
        if not gnu:
            assert re.fullmatch(rb"[A-Za-z0-9_.-]+", label), label
        if m[:4] == b"\0\0\xff\xff":
            assert not gnu
            ver, a, t, sz, hint, typ = dec("<HHIIHH", m, 4)
            assert (ver, a, t, sz) == (0, mach, 0, len(m) - 20)
            symbol, dll, empty = m[20:].split(b"\0")
            assert empty == b"" and dll == label
            assert typ == ((12 if b"@" in symbol else 8) if x else 4)
            assert re.fullmatch(rb"_[A-Za-z0-9_]+(?:@\d+)?" if x else rb"[A-Za-z0-9_]+", symbol), symbol
            expected[p] = {symbol, b"__imp_" + symbol}
            imports.add((symbol, dll))
            continue
        a, c, s, y = coff(m)
        assert (
            a == mach and c in ((0x104, 0x105) if x else (4, 5))
            if gnu
            else a == mach and c == (0x100 if x else 0)
        )
        assert len(s) == int.from_bytes(m[2:4], "little")
        assert all(k in (b".debug$S", b".text") or re.fullmatch(rb"\.idata\$[2-7]", k) for k in s)
        for section, (flags, data, relocs) in s.items():
            assert bool(flags & 0x20000000) == (section == b".text")
            if section == b".debug$S":
                assert flags == 0x42100040
            elif section == b".text":
                assert flags in (0x60300020, 0x60500020)
            else:
                assert flags in (0xC0200000, 0xC0300000, 0xC0200040, 0xC0300040, 0xC0400040)
        expected[p] = {sym for i, sym, o, sid, t, kind, h in y if sid > 0 and kind == 2}
        assert all(
            not t and (o == 0 or (ms and o == 0xC0000040 and kind == 104)) for i, n, o, sid, t, kind, h in y
        )
        if ms:
            _, chunk, rl = s.pop(b".debug$S")
            assert (
                not rl
                and chunk[:4] == b"\x02\0\0\0"
                and chunk[12] == len(label)
                and chunk[13 : 13 + len(label)] == label
            )
            debug.add(chunk[13 + len(label) :])
            assert y.pop(0)[1] == b"@comp.id"
        sy = [j[1] for j in y]
        q = {k: (v, r) for k, (f, v, r) in s.items()}
        b4, b5, b6, b7 = b".idata$4", b".idata$5", b".idata$6", b".idata$7"
        b2, b3 = b".idata$2", b".idata$3"
        zw = (bytes(w), [])
        if not gnu:
            stem = label.rsplit(b".", 1)[0]
            null = b"__NULL_IMPORT_DESCRIPTOR"
            th = b"\x7f" + stem + b"_NULL_THUNK_DATA"
            head = b"__IMPORT_DESCRIPTOR_" + stem
            if b2 in s:
                assert sy == [head, b2, b6, b4, b5, null, th], (label, sy)
                assert q[b6][0].rstrip(b"\0") == label and q[b6][0].endswith(b"\0") and not q[b6][1]
                assert q == {
                    b2: (bytes(20), [(12, 2 + ms, rva), (0, 3 + ms, rva), (16, 4 + ms, rva)]),
                    b6: q[b6],
                }
                descriptors[label] += 1
            elif b3 in s:
                assert q == {b3: (bytes(20), [])} and sy == [null]
                nulls[label] += 1
            else:
                assert q == {b5: zw, b4: zw} and sy == [th]
                thunks[label] += 1
            continue
        text = q.pop(b".text")
        if b6 in q:
            assert text == (b"\xff%\0\0\0\0\x90\x90", [(2, 0, 6)] if x else [(2, 2, 4)])
            symbol = sy[-3]
            imp = sy[-2]
            head = sy[-1]
            assert sy[:-3] == ([b5, b6] if x else [b6]) and imp == b"__imp_" + symbol
            raw = q[b6][0]
            assert not q[b6][1] and raw[2:].rstrip(b"\0") == (symbol[1:].split(b"@")[0] if x else symbol)
            assert raw.endswith(b"\0")
            entry = (bytes(w), [(0, int(x), rva)])
            assert q == {b7: (bytes(4), [(0, 3 + x, rva)]), b5: entry, b4: entry, b6: q[b6]}
            specials.append((symbol, head))
        elif b2 in q:
            assert text == (b"", []) and sy[:-2] == [b".file", b2, b4, b5]
            assert q == {
                b2: (bytes(20), [(0, 4, rva), (12, 7, rva), (16, 5, rva)]),
                b5: (b"", []),
                b4: (b"", []),
            }
            assert sy[-2] not in heads
            heads[sy[-2]] = sy[-1]
        else:
            assert text == (b"", []) and len(sy) == 2 and sy[0] == b".file"
            assert not q[b7][1] and q[b7][0].endswith(b"\0")
            assert q == {b4: zw, b5: zw, b7: q[b7]}
            assert sy[-1] not in names
            names[sy[-1]] = q[b7][0].rstrip(b"\0")
    if gnu:
        assert len(heads) == len(names) and set(heads.values()) == set(names)
        for symbol, head in specials:
            imports.add((symbol, names[heads[head]]))
    else:
        assert set(descriptors) == set(thunks) == set(nulls) == {dll for name, dll in imports}
        assert set(descriptors.values()) == set(thunks.values()) == set(nulls.values()) == {1}
        if ms:
            assert len(debug) == 1 and next(iter(debug)).endswith(b"Microsoft (R) LINK")
    assert len(imports) == (20551 if v == "0.52.6" else 20567)
    assert len({d for f, d in imports}) == (371 if v == "0.52.6" else 374)
    assert 1 <= len(index) <= 2
    sym = check_index(index[0], expected)
    if len(index) > 1:
        assert check_second(index[1], expected) == sym
    print(name, v, saved, sha(b), len(expected), len(sym), len(imports), flush=True)
    return imports


if __name__ == "__main__":
    refs = {}
    for d in sorted(
        src / ident
        for ident in [
            "windows_aarch64_gnullvm-0.52.6",
            "windows_aarch64_gnullvm-0.53.1",
            "windows_aarch64_msvc-0.52.6",
            "windows_aarch64_msvc-0.53.1",
            "windows_i686_gnu-0.52.6",
            "windows_i686_gnu-0.53.1",
            "windows_i686_gnullvm-0.52.6",
            "windows_i686_gnullvm-0.53.1",
            "windows_i686_msvc-0.52.6",
            "windows_i686_msvc-0.53.1",
            "windows_x86_64_gnu-0.52.6",
            "windows_x86_64_gnu-0.53.1",
            "windows_x86_64_gnullvm-0.52.6",
            "windows_x86_64_gnullvm-0.53.1",
            "windows_x86_64_msvc-0.52.6",
            "windows_x86_64_msvc-0.53.1",
        ]
    ):
        name, v = d.name.rsplit("-", 1)
        for f in ["Cargo.toml", "Cargo.toml.orig"]:
            assert (d / f).read_text().replace(name, "NAME") == (
                src / ("windows_aarch64_gnullvm-" + v) / f
            ).read_text().replace("windows_aarch64_gnullvm", "NAME")
        val = validate(d)
        key = ("i686" in d.name, d.name[-6:])
        assert val == refs.setdefault(key, val)
    for v in ["0.52.6", "0.53.1"]:
        assert {(k[1:].split(b"@")[0], dll) for k, dll in refs[True, v]} == refs[False, v]

    found = set()
    for n, v in [
        ("windows", "0.58.0"),
        ("windows-sys", "0.60.2"),
        ("windows-sys", "0.61.2"),
        ("windows-sys", "0.52.0"),
    ]:
        folder = src / f"{n}-{v}"
        accepted = set()
        for f in (folder / "src").rglob("*.rs"):
            for dll, sym, func in re.findall(
                rb'link!\(\s*"([^"]+)"\s+"[^"]+"(?:\s+"([^"]+)")?\s+fn\s+(\w+)\s*\(', f.read_bytes()
            ):
                accepted.add((sym or func, dll.lower()))
        found.update(accepted)
        print(n, v, len(accepted), verify(n, v), flush=True)
    for v in ["0.52.6", "0.53.1"]:
        pairs = refs[False, v]
        assert pairs - found == {
            (b"DoPrivacyDlg", b"shdocvw.dll"),
            (b"InitializeXamlDiagnostic", b"windows.ui.xaml.dll"),
            (b"InitializeXamlDiagnosticsEx", b"windows.ui.xaml.dll"),
        }
        print(v, len(pairs), len(pairs - found), sorted(pairs - found))
