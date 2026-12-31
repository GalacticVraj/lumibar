//! Embeds the app icon (assets/lumibar.ico) and version info into LumiBar.exe.
//! The GNU toolchain here ships no windres, so this writes the COFF `.rsrc` object itself
//! (what windres/cvtres would emit) and hands it to the linker.

use std::collections::BTreeMap;

const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
const RT_VERSION: u16 = 16;
const LANG: u32 = 0x0409;

fn main() {
    println!("cargo:rerun-if-changed=assets/lumibar.ico");
    println!("cargo:rerun-if-changed=Cargo.toml");
    // Orbit and Obsidot travel inside LumiBar.exe when they've been built (build.ps1 companions).
    println!("cargo:rerun-if-changed=companions");
    if ["orbit.exe", "Obsidot.exe"].iter().all(|f| std::path::Path::new("companions").join(f).exists()) {
        println!("cargo:rustc-cfg=companions");
    }
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let ico = std::fs::read("assets/lumibar.ico").expect("assets/lumibar.ico");
    let mut res: BTreeMap<u16, BTreeMap<u16, Vec<u8>>> = BTreeMap::new();

    // ICO → one RT_ICON per image + an RT_GROUP_ICON (id 1) indexing them.
    let n = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    let mut group = ico[..6].to_vec();
    for i in 0..n {
        let e = &ico[6 + 16 * i..6 + 16 * (i + 1)];
        let len = u32::from_le_bytes(e[8..12].try_into().unwrap()) as usize;
        let off = u32::from_le_bytes(e[12..16].try_into().unwrap()) as usize;
        res.entry(RT_ICON).or_default().insert(i as u16 + 1, ico[off..off + len].to_vec());
        group.extend_from_slice(&e[..12]);
        group.extend_from_slice(&(i as u16 + 1).to_le_bytes());
    }
    res.entry(RT_GROUP_ICON).or_default().insert(1, group);
    res.entry(RT_VERSION).or_default().insert(1, version_info());

    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("lumibar-res.o");
    std::fs::write(&out, coff(&rsrc(&res))).unwrap();
    println!("cargo:rustc-link-arg-bins={}", out.display());
}

fn utf16z(s: &str) -> Vec<u8> {
    s.encode_utf16().chain(Some(0)).flat_map(u16::to_le_bytes).collect()
}

fn pad4(b: &mut Vec<u8>) {
    while b.len() % 4 != 0 {
        b.push(0);
    }
}

/// One VS_VERSIONINFO-style node: wLength, wValueLength, wType, key, value, children.
fn node(key: &str, value: &[u8], value_len: u16, text: bool, children: &[Vec<u8>]) -> Vec<u8> {
    let mut b = vec![0; 6];
    b.extend(utf16z(key));
    pad4(&mut b);
    b.extend_from_slice(value);
    for c in children {
        pad4(&mut b);
        b.extend_from_slice(c);
    }
    let len = b.len() as u16;
    b[0..2].copy_from_slice(&len.to_le_bytes());
    b[2..4].copy_from_slice(&value_len.to_le_bytes());
    b[4..6].copy_from_slice(&(text as u16).to_le_bytes());
    b
}

fn version_info() -> Vec<u8> {
    let ver = std::env::var("CARGO_PKG_VERSION").unwrap();
    let p: Vec<u32> = ver.split(['.', '-']).take(3).map(|x| x.parse().unwrap_or(0)).collect();
    let (ms, ls) = (p[0] << 16 | p[1], p[2] << 16);
    let fixed: Vec<u8> = [0xFEEF04BD, 0x0001_0000, ms, ls, ms, ls, 0x3F, 0, 0x0004_0004, 1, 0, 0, 0].iter().flat_map(|v: &u32| v.to_le_bytes()).collect();
    let strings: Vec<Vec<u8>> = [
        ("CompanyName", "LumiBar"),
        ("FileDescription", "LumiBar"),
        ("FileVersion", ver.as_str()),
        ("InternalName", "LumiBar"),
        ("OriginalFilename", "LumiBar.exe"),
        ("ProductName", "LumiBar"),
        ("ProductVersion", ver.as_str()),
    ]
    .iter()
    .map(|(k, v)| node(k, &utf16z(v), v.encode_utf16().count() as u16 + 1, true, &[]))
    .collect();
    let table = node("040904B0", &[], 0, true, &strings);
    let sfi = node("StringFileInfo", &[], 0, true, &[table]);
    let translation = [0x09u8, 0x04, 0xB0, 0x04];
    let var = node("Translation", &translation, 4, false, &[]);
    let vfi = node("VarFileInfo", &[], 0, true, &[var]);
    node("VS_VERSION_INFO", &fixed, fixed.len() as u16, false, &[sfi, vfi])
}

/// Lay out a resource tree (type → id → language → data). Returns the section bytes and the
/// offsets of the RVA fields that need an IMAGE_REL_AMD64_ADDR32NB relocation.
fn rsrc(res: &BTreeMap<u16, BTreeMap<u16, Vec<u8>>>) -> (Vec<u8>, Vec<u32>) {
    let dir = |b: &mut Vec<u8>, ids: usize| {
        b.extend_from_slice(&[0; 12]);
        b.extend_from_slice(&0u16.to_le_bytes());
        b.extend_from_slice(&(ids as u16).to_le_bytes());
    };
    let ent = |b: &mut Vec<u8>, id: u32, off: usize, sub: bool| {
        b.extend_from_slice(&id.to_le_bytes());
        b.extend_from_slice(&(off as u32 | if sub { 0x8000_0000 } else { 0 }).to_le_bytes());
    };
    let leaves: Vec<(u16, u16, &Vec<u8>)> = res.iter().flat_map(|(t, m)| m.iter().map(move |(i, d)| (*t, *i, d))).collect();
    let mut off = 16 + 8 * res.len();
    let mut type_dir = Vec::new();
    for m in res.values() {
        type_dir.push(off);
        off += 16 + 8 * m.len();
    }
    let name_dir: Vec<usize> = (0..leaves.len()).map(|i| off + 24 * i).collect();
    off += 24 * leaves.len();
    let entry: Vec<usize> = (0..leaves.len()).map(|i| off + 16 * i).collect();
    off += 16 * leaves.len();
    let mut data = Vec::new();
    for (_, _, d) in &leaves {
        off = (off + 7) & !7;
        data.push(off);
        off += d.len();
    }

    let mut b = Vec::new();
    dir(&mut b, res.len());
    for ((t, _), o) in res.iter().zip(&type_dir) {
        ent(&mut b, *t as u32, *o, true);
    }
    let mut k = 0;
    for m in res.values() {
        dir(&mut b, m.len());
        for id in m.keys() {
            ent(&mut b, *id as u32, name_dir[k], true);
            k += 1;
        }
    }
    for e in &entry {
        dir(&mut b, 1);
        ent(&mut b, LANG, *e, false);
    }
    let mut relocs = Vec::new();
    for ((_, _, d), o) in leaves.iter().zip(&data) {
        relocs.push(b.len() as u32);
        for v in [*o as u32, d.len() as u32, 0, 0] {
            b.extend_from_slice(&v.to_le_bytes());
        }
    }
    for ((_, _, d), o) in leaves.iter().zip(&data) {
        b.resize(*o, 0);
        b.extend_from_slice(d);
    }
    pad4(&mut b);
    (b, relocs)
}

/// Wrap a `.rsrc` section in an x86-64 COFF object with one section symbol.
fn coff((sec, relocs): &(Vec<u8>, Vec<u32>)) -> Vec<u8> {
    let raw = 20 + 40;
    let rel = raw + sec.len();
    let sym = rel + 10 * relocs.len();
    let mut b = Vec::new();
    b.extend_from_slice(&0x8664u16.to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes());
    b.extend_from_slice(&0u32.to_le_bytes());
    b.extend_from_slice(&(sym as u32).to_le_bytes());
    b.extend_from_slice(&1u32.to_le_bytes());
    b.extend_from_slice(&0u32.to_le_bytes()); // optional header size + characteristics
    b.extend_from_slice(b".rsrc\0\0\0");
    for v in [0u32, 0, sec.len() as u32, raw as u32, rel as u32, 0] {
        b.extend_from_slice(&v.to_le_bytes());
    }
    b.extend_from_slice(&(relocs.len() as u16).to_le_bytes());
    b.extend_from_slice(&0u16.to_le_bytes());
    b.extend_from_slice(&0x4000_0040u32.to_le_bytes()); // initialized data, readable
    b.extend_from_slice(sec);
    for r in relocs {
        b.extend_from_slice(&r.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes()); // symbol 0 (.rsrc)
        b.extend_from_slice(&3u16.to_le_bytes()); // IMAGE_REL_AMD64_ADDR32NB
    }
    b.extend_from_slice(b".rsrc\0\0\0");
    b.extend_from_slice(&0u32.to_le_bytes());
    b.extend_from_slice(&1i16.to_le_bytes());
    b.extend_from_slice(&0u16.to_le_bytes());
    b.extend_from_slice(&[3, 0]); // IMAGE_SYM_CLASS_STATIC, no aux
    b.extend_from_slice(&4u32.to_le_bytes()); // empty string table
    b
}
