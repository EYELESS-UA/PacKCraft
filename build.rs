//! Embeds the application icon and version info into the Windows executable.
//!
//! No resource compiler (windres / rc.exe) is required: the `.res` file is written
//! directly in the binary resource format and passed to the linker (lld and
//! link.exe both accept `.res` inputs).

use std::env;
use std::fs;
use std::path::PathBuf;

const ICON: &str = "src/ICON.ico";
const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
const RT_VERSION: u16 = 16;

fn main() {
    println!("cargo:rerun-if-changed={ICON}");
    println!("cargo:rerun-if-changed=build.rs");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let ico = match fs::read(ICON) {
        Ok(b) => b,
        Err(e) => {
            println!("cargo:warning=icon not embedded: cannot read {ICON}: {e}");
            return;
        }
    };
    let Some(res) = build_res(&ico) else {
        println!("cargo:warning=icon not embedded: {ICON} is not a valid .ico file");
        return;
    };
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR is set by cargo")).join("packcraft.res");
    fs::write(&out, res).expect("write .res file");
    println!("cargo:rustc-link-arg-bins={}", out.display());
}

fn push_u16(v: &mut Vec<u8>, x: u16) {
    v.extend_from_slice(&x.to_le_bytes());
}

fn push_u32(v: &mut Vec<u8>, x: u32) {
    v.extend_from_slice(&x.to_le_bytes());
}

fn align4(v: &mut Vec<u8>) {
    while v.len() % 4 != 0 {
        v.push(0);
    }
}

/// One resource entry with numeric type and name.
fn push_resource(res: &mut Vec<u8>, kind: u16, id: u16, lang: u16, data: &[u8]) {
    push_u32(res, data.len() as u32); // DataSize
    push_u32(res, 32); // HeaderSize
    push_u16(res, 0xFFFF);
    push_u16(res, kind);
    push_u16(res, 0xFFFF);
    push_u16(res, id);
    push_u32(res, 0); // DataVersion
    push_u16(res, 0x1030); // MemoryFlags: MOVEABLE | PURE | DISCARDABLE
    push_u16(res, lang);
    push_u32(res, 0); // Version
    push_u32(res, 0); // Characteristics
    res.extend_from_slice(data);
    align4(res);
}

fn build_res(ico: &[u8]) -> Option<Vec<u8>> {
    if ico.len() < 6 || ico[2] != 1 || ico[3] != 0 {
        return None;
    }
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    let mut res = Vec::new();
    // Empty leading resource, required by the .res format.
    push_u32(&mut res, 0);
    push_u32(&mut res, 32);
    push_u32(&mut res, 0xFFFF);
    push_u32(&mut res, 0xFFFF);
    res.extend_from_slice(&[0u8; 16]);

    let mut group = Vec::new();
    push_u16(&mut group, 0); // reserved
    push_u16(&mut group, 1); // type: icon
    push_u16(&mut group, count as u16);
    for i in 0..count {
        let e = ico.get(6 + i * 16..6 + i * 16 + 16)?;
        let size = u32::from_le_bytes([e[8], e[9], e[10], e[11]]) as usize;
        let off = u32::from_le_bytes([e[12], e[13], e[14], e[15]]) as usize;
        let data = ico.get(off..off + size)?;
        let id = (i + 1) as u16;
        push_resource(&mut res, RT_ICON, id, 0x0409, data);
        group.extend_from_slice(&e[0..8]); // width, height, colors, reserved, planes, bitcount
        push_u32(&mut group, size as u32);
        push_u16(&mut group, id);
    }
    push_resource(&mut res, RT_GROUP_ICON, 1, 0x0409, &group);
    push_resource(&mut res, RT_VERSION, 1, 0x0409, &version_info());
    Some(res)
}

fn utf16z(s: &str) -> Vec<u8> {
    s.encode_utf16().chain(std::iter::once(0)).flat_map(u16::to_le_bytes).collect()
}

/// VS_VERSIONINFO-style block: wLength, wValueLength, wType, szKey, padding, value, children.
fn block(key: &str, value: &[u8], value_len: u16, is_text: bool, children: &[Vec<u8>]) -> Vec<u8> {
    let mut b = vec![0, 0];
    push_u16(&mut b, value_len);
    push_u16(&mut b, is_text as u16);
    b.extend_from_slice(&utf16z(key));
    align4(&mut b);
    b.extend_from_slice(value);
    for c in children {
        align4(&mut b);
        b.extend_from_slice(c);
    }
    let len = b.len() as u16;
    b[0..2].copy_from_slice(&len.to_le_bytes());
    b
}

fn version_info() -> Vec<u8> {
    let ver = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.1.0".into());
    let mut parts = ver.split('.').map(|p| p.parse::<u16>().unwrap_or(0));
    let (ma, mi, pa) = (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    );
    let mut fixed = Vec::new();
    push_u32(&mut fixed, 0xFEEF04BD);
    push_u32(&mut fixed, 0x0001_0000);
    for _ in 0..2 {
        push_u32(&mut fixed, ((ma as u32) << 16) | mi as u32);
        push_u32(&mut fixed, (pa as u32) << 16);
    }
    push_u32(&mut fixed, 0x3F); // FileFlagsMask
    push_u32(&mut fixed, 0); // FileFlags
    push_u32(&mut fixed, 0x0004_0004); // VOS_NT_WINDOWS32
    push_u32(&mut fixed, 1); // VFT_APP
    push_u32(&mut fixed, 0);
    push_u32(&mut fixed, 0);
    push_u32(&mut fixed, 0);

    let strings: Vec<Vec<u8>> = [
        ("ProductName", "PackCraft"),
        ("FileDescription", "PackCraft — архіватор"),
        ("InternalName", "PackCraft"),
        ("OriginalFilename", "packcraft.exe"),
        ("ProductVersion", ver.as_str()),
        ("FileVersion", ver.as_str()),
    ]
    .iter()
    .map(|(k, v)| {
        let val = utf16z(v);
        block(k, &val, (val.len() / 2) as u16, true, &[])
    })
    .collect();
    let table = block("040904B0", &[], 0, true, &strings);
    let sfi = block("StringFileInfo", &[], 0, true, &[table]);
    let mut translation = Vec::new();
    push_u16(&mut translation, 0x0409);
    push_u16(&mut translation, 0x04B0);
    let var = block("Translation", &translation, 4, false, &[]);
    let vfi = block("VarFileInfo", &[], 0, true, &[var]);
    block("VS_VERSION_INFO", &fixed, fixed.len() as u16, false, &[sfi, vfi])
}
