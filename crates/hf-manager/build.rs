//! Puts the icon into the program's file, as a compiled Windows resource
//! (`.res`), which Microsoft's linker takes as it is.

#[path = "src/logo.rs"]
mod logo;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/logo.rs");
    let var = |k: &str| std::env::var(k).unwrap_or_default();
    if var("CARGO_CFG_TARGET_OS") != "windows" || var("CARGO_CFG_TARGET_ENV") != "msvc" {
        return;
    }
    let sizes = [16usize, 20, 24, 32, 48, 64, 128, 256];
    // An empty resource marks the format.
    let mut res = resource(0, 0, &[]);
    let mut group = [0u16, 1, sizes.len() as u16].map(u16::to_le_bytes).concat();
    for (k, &n) in sizes.iter().enumerate() {
        let (id, image) = (k as u16 + 1, bitmap(n));
        res.extend(resource(3, id, &image));
        // (A side of 256 is written as 0.)
        group.extend([n as u8, n as u8, 0, 0, 1, 0, 32, 0]);
        group.extend((image.len() as u32).to_le_bytes());
        group.extend(id.to_le_bytes());
    }
    res.extend(resource(14, 1, &group));
    let to = std::path::Path::new(&var("OUT_DIR")).join("icon.res");
    std::fs::write(&to, res).unwrap();
    println!("cargo:rustc-link-arg-bins={}", to.display());
}

/// One entry of a `.res` file: its header, then `data`, filled up to 4 bytes.
fn resource(kind: u16, id: u16, data: &[u8]) -> Vec<u8> {
    let mut v = [data.len() as u32, 32].map(u32::to_le_bytes).concat();
    v.extend([0xffff, kind, 0xffff, id].map(u16::to_le_bytes).concat());
    // Data version; flags, language; version, characteristics.
    v.extend([0u8; 16]);
    v.extend(data);
    v.resize(v.len().next_multiple_of(4), 0);
    v
}

/// An icon's picture: a header, the rows from the bottom, an empty mask.
fn bitmap(n: usize) -> Vec<u8> {
    let mut v = [40, n as u32, 2 * n as u32, 1 | 32 << 16, 0, 0, 0, 0, 0, 0].map(u32::to_le_bytes).concat();
    logo::pixels(n).chunks_exact(n * 4).rev().for_each(|row| v.extend(row));
    v.resize(v.len() + n.div_ceil(32) * 4 * n, 0);
    v
}
