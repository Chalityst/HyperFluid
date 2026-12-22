//! `/proc/config.gz`: the kernel configuration Android asks for.
//!
//! At each boot Android checks that the kernel suits the image: its
//! release, and the options listed for that release in the image's
//! compatibility matrix. HyperFluid is no Linux build and has no options.
//! What they stand for it either does itself or an app finds missing when
//! it asks, so it answers with the list. Otherwise every boot ends with
//! "There's an internal problem with your device".

use std::collections::BTreeMap;

/// The kernel the image is made for.
pub struct Kernel {
    /// Its release, as `uname` reports it.
    pub release: String,
    /// The API level of the image (0: not Android).
    pub sdk: u32,
    /// The text of the compatibility matrices that apply to it.
    pub matrix: String,
}

/// The release of choice: Android 14 accepts it, and so does 17 for a vendor
/// partition of level 8 (its network BPF loader wants 5.15.136 or later).
pub const RELEASE: &str = "5.15.148-hyperfluid";

impl Kernel {
    /// Choose from the image's files; `read` returns a file's text.
    pub fn of_image(read: impl Fn(&str) -> Option<String>) -> Kernel {
        let matrix = |level: &str| read(&format!("/system/etc/vintf/compatibility_matrix.{level}.xml"));
        let props = read("/system/build.prop").unwrap_or_default();
        let sdk = props.lines().find_map(|l| l.strip_prefix("ro.build.version.sdk=")?.trim().parse().ok()).unwrap_or(0);
        // Level 7 (Android 13) is what Android 14 was brought up on. Later
        // images also state the level their vendor partition is made for.
        let mut text = matrix("7").unwrap_or_default();
        let mut release = RELEASE.to_string();
        if sdk > 34 {
            let manifest = read("/vendor/etc/vintf/manifest.xml").unwrap_or_default();
            let target = between(&manifest, "target-level=\"", "\"").map_or("7", |(l, _)| l);
            if let Some(own) = matrix(target).filter(|_| target != "7") {
                if !versions(&own).iter().any(|v| v.starts_with("5.15.")) {
                    // The oldest kernel that level still takes.
                    let number = |v: &String| v.split('.').map(|n| n.parse::<u32>().unwrap_or(0)).collect::<Vec<_>>();
                    if let Some(v) = versions(&own).into_iter().min_by_key(number) {
                        release = format!("{v}-hyperfluid");
                    }
                }
                text.push_str(&own);
            }
        }
        Kernel { release, sdk, matrix: text }
    }
}

/// The kernel versions a matrix lists.
fn versions(mut s: &str) -> Vec<String> {
    let mut v = Vec::new();
    while let Some((version, rest)) = between(s, "<kernel version=\"", "\"") {
        v.push(version.to_string());
        s = rest;
    }
    v
}

/// The text between `open` and `close`, and what follows.
fn between<'a>(s: &'a str, open: &str, close: &str) -> Option<(&'a str, &'a str)> {
    let s = &s[s.find(open)? + open.len()..];
    let end = s.find(close)?;
    Some((&s[..end], &s[end + close.len()..]))
}

/// (option, value) pairs of a run of `<config>` elements.
fn options(mut s: &str) -> Vec<(String, String)> {
    let mut v = Vec::new();
    while let Some((c, rest)) = between(s, "<config>", "</config>") {
        s = rest;
        let (Some((key, _)), Some((value, _))) = (between(c, "<key>", "</key>"), between(c, "<value", "</value>")) else { continue };
        let Some((kind, value)) = value.split_once('>') else { continue };
        let value = value.trim();
        let value = match kind {
            k if k.contains("string") => format!("\"{value}\""),
            k if k.contains("range") => value.split('-').next().unwrap_or(value).to_string(),
            _ => value.to_string(),
        };
        v.push((key.trim().to_string(), value));
    }
    v
}

/// The configuration `matrix` wants of kernel `release` on x86-64.
pub fn config(matrix: &str, release: &str) -> String {
    let branch: String = release.split('.').take(2).map(|p| format!("{p}.")).collect();
    let mut all: BTreeMap<String, String> = [("CONFIG_X86", "y"), ("CONFIG_X86_64", "y")].map(|(k, v)| (k.to_string(), v.to_string())).into();
    // Blocks: those for all kernels of the branch, then those that hold
    // only with certain options (the processor's, mostly).
    let mut conditional = Vec::new();
    let mut s = matrix;
    while let Some((k, rest)) = between(s, "<kernel ", "</kernel>") {
        s = rest;
        if !between(k, "version=\"", "\"").is_some_and(|(v, _)| v.starts_with(&branch)) {
            continue;
        }
        match between(k, "<conditions>", "</conditions>") {
            Some((c, rest)) => conditional.push((options(c), options(rest))),
            None => all.extend(options(k)),
        }
    }
    for _ in 0..3 {
        // (One block's options may be another's condition.)
        for (when, then) in &conditional {
            if when.iter().all(|(k, v)| all.get(k).map_or("n", |x| x) == v) {
                all.extend(then.iter().cloned());
            }
        }
    }
    all.into_iter().map(|(k, v)| if v == "n" { format!("# {k} is not set\n") } else { format!("{k}={v}\n") }).collect()
}

/// A gzip file of `data`, not compressed.
pub fn gzip(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];
    let mut blocks = data.chunks(0xffff).peekable();
    if data.is_empty() {
        out.extend([1, 0, 0, 0xff, 0xff]);
    }
    while let Some(b) = blocks.next() {
        out.push(blocks.peek().is_none() as u8);
        out.extend((b.len() as u16).to_le_bytes());
        out.extend((!(b.len() as u16)).to_le_bytes());
        out.extend(b);
    }
    let crc = !data.iter().fold(!0u32, |c, &b| (0..8).fold(c ^ b as u32, |c, _| c >> 1 ^ if c & 1 != 0 { 0xedb8_8320 } else { 0 }));
    out.extend(crc.to_le_bytes());
    out.extend((data.len() as u32).to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_the_matrix() {
        let c = |k: &str, t: &str, v: &str| format!("<config>\n<key>{k}</key>\n<value type=\"{t}\">{v}</value>\n</config>\n");
        let m = format!(
            "<kernel version=\"5.10.107\" level=\"7\">{}</kernel><kernel version=\"5.15.41\">{}{}{}{}</kernel>\
             <kernel version=\"5.15.41\"><conditions>{}</conditions>{}</kernel><kernel version=\"5.15.41\"><conditions>{}</conditions>{}</kernel>",
            c("CONFIG_OLD", "tristate", "y"),
            c("CONFIG_AIO", "tristate", "y"),
            c("CONFIG_BAD", "tristate", "n"),
            c("CONFIG_DEV", "string", "a,b"),
            c("CONFIG_BITS", "range", "18-24"),
            c("CONFIG_ARM64", "tristate", "y"),
            c("CONFIG_NEON", "tristate", "y"),
            c("CONFIG_X86", "tristate", "y"),
            c("CONFIG_SMAP", "tristate", "y"),
        );
        let got = config(&m, "5.15.148-hyperfluid");
        assert_eq!(got, "CONFIG_AIO=y\n# CONFIG_BAD is not set\nCONFIG_BITS=18\nCONFIG_DEV=\"a,b\"\nCONFIG_SMAP=y\nCONFIG_X86=y\nCONFIG_X86_64=y\n");
        assert_eq!(config("", "5.15.0"), "CONFIG_X86=y\nCONFIG_X86_64=y\n");
    }

    #[test]
    fn the_image_chooses_its_kernel() {
        let image = |sdk: u32, target: &'static str| {
            Kernel::of_image(move |p| match p {
                "/system/build.prop" => Some(format!("ro.x=1\nro.build.version.sdk={sdk}\n")),
                "/vendor/etc/vintf/manifest.xml" => Some(format!("<manifest version=\"1.0\" type=\"device\" target-level=\"{target}\">")),
                "/system/etc/vintf/compatibility_matrix.7.xml" => Some("<kernel version=\"5.10.107\" level=\"7\"/>".into()),
                "/system/etc/vintf/compatibility_matrix.8.xml" => Some("<kernel version=\"5.15.0\" level=\"8\"/><kernel version=\"6.1.0\" level=\"8\"/>".into()),
                "/system/etc/vintf/compatibility_matrix.202504.xml" => Some("<kernel version=\"6.12.0\" level=\"202504\"/>".into()),
                _ => None,
            })
        };
        let k = image(34, "8");
        assert_eq!((k.release.as_str(), k.sdk), (RELEASE, 34));
        assert!(!k.matrix.contains("level=\"8\""));
        let k = image(37, "8");
        assert_eq!((k.release.as_str(), k.sdk), (RELEASE, 37));
        assert!(k.matrix.contains("level=\"7\"") && k.matrix.contains("level=\"8\""));
        assert_eq!(image(37, "202504").release, "6.12.0-hyperfluid");
        assert_eq!(Kernel::of_image(|_| None).release, RELEASE);
    }

    #[test]
    fn gzips() {
        let big: Vec<u8> = (0..150_000u32).map(|i| (i * 7 >> 3) as u8).collect();
        for d in [&b"123456789"[..], &big, b""] {
            let z = gzip(d);
            assert_eq!(crate::inflate::inflate(&z[10..z.len() - 8], d.len()).unwrap(), d);
        }
        let z = gzip(b"123456789");
        assert_eq!(z[z.len() - 8..], [0x26, 0x39, 0xf4, 0xcb, 9, 0, 0, 0]);
    }
}
