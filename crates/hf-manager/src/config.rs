//! Instances: what each is set to, where it is kept, and how it is started.
//!
//! An instance is a folder in the manager's home: `instance.cfg` (lines of
//! `name=value`), `data` (that phone's own files; see `HF_DATA`), `log.txt`
//! of the last run and `running` (its process, while it runs). Android's
//! system files are shared by all.
//!
//! A light instance runs Android's own Linux kernel (`hf linux`) from
//! Google's image as it is; its `data` holds disks. The others run on
//! HyperFluid's own Linux, from unpacked files. Neither can become the other.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

/// The phones it can be: the word for `HF_DEVICE`, the maker, the name and
/// model (as hf-core's `device.rs` has them), and its screen: fast, sharp.
pub struct Model {
    pub id: &'static str,
    pub maker: &'static str,
    pub name: &'static str,
    pub model: &'static str,
    screens: [&'static str; 2],
}

const fn model(id: &'static str, maker: &'static str, name: &'static str, model: &'static str, screens: [&'static str; 2]) -> Model {
    Model { id, maker, name, model, screens }
}

const GALAXY: [&str; 2] = ["720x1560@280", "1080x2340@420"];

pub const MODELS: [Model; 9] = [
    model("s26ultra", "Samsung", "Galaxy S26 Ultra", "SM-S948B", GALAXY),
    model("s25", "Samsung", "Galaxy S25", "SM-S931B", GALAXY),
    model("s24ultra", "Samsung", "Galaxy S24 Ultra", "SM-S928B", GALAXY),
    model("a55", "Samsung", "Galaxy A55", "SM-A556B", GALAXY),
    model("tabs9", "Samsung", "Galaxy Tab S9", "SM-X710", ["800x1280@160", "1200x1920@240"]),
    model("pixel9pro", "Google", "Pixel 9 Pro", "Pixel 9 Pro", ["720x1608@280", "1080x2408@420"]),
    model("xiaomi14", "Xiaomi", "Xiaomi 14", "23127PN0CG", ["720x1600@280", "1080x2400@420"]),
    model("oneplus12", "OnePlus", "OnePlus 12", "CPH2581", ["720x1584@280", "1080x2376@420"]),
    model("generic", "Android", "Android's own", "as the image says", GALAXY),
];

/// Names, what they mean, and their cores, memory, frames and pixels.
pub const POWERS: [(&str, &str, (u32, u32, u32, usize)); 3] = [
    ("Eco", "Half the frames on 2 cores: for many phones at once, or on battery", (2, 1536, 30, 0)),
    ("Balanced", "Everyday apps", (4, 1536, 60, 0)),
    ("High performance", "More memory and up to 120 frames a second, for games", (4, 3000, 120, 1)),
];

/// The last is the user's own.
pub const SIZES: [&str; 5] = ["fast", "sharp", "2k", "4k", "custom"];
pub const CUSTOM: usize = 4;
/// As the phone (or a common monitor) is, wide, and very wide.
pub const SHAPES: [&str; 3] = ["own", "landscape", "ultrawide"];
pub const SCALES: [u32; 4] = [80, 100, 125, 150];
pub const FPS: [u32; 6] = [30, 60, 90, 120, 144, 240];

/// A screen as `HF_SCREEN` takes it (see hf-core's `device.rs`).
pub fn parse_screen(s: &str) -> Option<(u32, u32, u32)> {
    let (size, dpi) = s.trim().split_once('@')?;
    let (w, h) = size.split_once('x')?;
    let (w, h, dpi) = (w.parse().ok()?, h.parse().ok()?, dpi.parse().ok()?);
    ((320..=5120).contains(&w) && (320..=5120).contains(&h) && (72..=999).contains(&dpi)).then_some((w, h, dpi))
}

pub const CORES: [u32; 4] = [1, 2, 4, 8];
pub const RAM_MB: [u32; 5] = [2048, 4096, 6144, 8192, 12288];
/// For light ones (the kernel's devices leave room for 3 GB).
pub const LIGHT_CORES: [u32; 3] = [1, 2, 4];

/// What `hf linux --light` takes too: four start a phone soonest.
fn light_cores() -> u32 {
    if std::thread::available_parallelism().map_or(1, |n| n.get()) < 4 { 2 } else { 4 }
}
pub const LIGHT_RAM_MB: [u32; 3] = [1536, 2048, 3000];

#[derive(Clone, Debug, PartialEq)]
pub enum Gpu {
    /// The one Windows prefers.
    Auto,
    /// By name: its number changes from one start of Windows to the next.
    Card(String),
    /// Direct3D's own renderer, on the CPU.
    Software,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Instance {
    pub name: String,
    /// Which phone it is: one of [`MODELS`].
    pub model: &'static str,
    pub light: bool,
    pub cores: u32,
    pub ram_mb: u32,
    pub gpu: Gpu,
    pub desktop: bool,
    /// How many pixels: one of [`SIZES`].
    pub size: usize,
    /// Its own sizes, as a phone and as a desktop (`<w>x<h>@<dpi>`).
    pub custom: [String; 2],
    /// One of [`SHAPES`].
    pub shape: usize,
    /// How large things are on it, in percent.
    pub scale: u32,
    /// Pictures a second, whether they are counted, and whether they wait
    /// for the monitor.
    pub fps: u32,
    pub counter: bool,
    pub vsync: bool,
    /// Closing its window only pauses it, so that it is there at once (light
    /// ones only).
    pub keep: bool,
    /// Apps may draw with Vulkan (light ones only; an early version).
    pub vulkan: bool,
}

impl Default for Instance {
    fn default() -> Self {
        Instance { name: String::new(), model: MODELS[0].id, light: false, cores: 1, ram_mb: 4096, gpu: Gpu::Auto, desktop: false, size: 0, custom: Default::default(), shape: 0, scale: 100, fps: 60, counter: false, vsync: false, keep: true, vulkan: false }
    }
}

impl Instance {
    /// With what suits its kind.
    pub fn of_kind(self, light: bool, ram_mb: u32) -> Instance {
        let (cores, ram_mb) = if light { (light_cores(), 1536) } else { (1, ram_mb) };
        Instance { light, cores, ram_mb, ..self }
    }

    pub fn all_cores(&self) -> &'static [u32] {
        if self.light { &LIGHT_CORES } else { &CORES }
    }

    pub fn all_ram(&self) -> &'static [u32] {
        if self.light { &LIGHT_RAM_MB } else { &RAM_MB }
    }

    /// All the memory it may take from the PC: drawing needs some besides
    /// a light one's own.
    pub fn most_mb(&self) -> u32 {
        self.ram_mb + if self.light { 512 } else { 0 }
    }

    pub fn to_text(&self) -> String {
        let yes = |b| if b { "yes" } else { "no" };
        let gpu = match &self.gpu {
            Gpu::Auto => "auto".into(),
            Gpu::Software => "software".into(),
            Gpu::Card(c) => format!("card:{c}"),
        };
        format!("name={}\nmodel={}\nkind={}\ncores={}\nram_mb={}\ngpu={gpu}\nmode={}\nscreen={}\ncustom_phone={}\ncustom_desktop={}\nshape={}\nscale={}\nfps={}\ncounter={}\nvsync={}\nkeep={}\nvulkan={}\n", self.name, self.model, if self.light { "light" } else { "classic" }, self.cores, self.ram_mb, if self.desktop { "desktop" } else { "phone" }, SIZES[self.size], self.custom[0], self.custom[1], SHAPES[self.shape], self.scale, self.fps, yes(self.counter), yes(self.vsync), yes(self.keep), yes(self.vulkan))
    }

    /// (What is missing or unreadable keeps its default.)
    pub fn from_text(text: &str) -> Instance {
        let mut i = Instance::default();
        if text.lines().any(|l| l.trim() == "kind=light") {
            i = i.of_kind(true, 0);
        }
        // (Older ones have whole GB.)
        let ram = |v: Option<u32>, i: &Instance| v.filter(|r| i.all_ram().contains(r)).unwrap_or(i.ram_mb);
        for (k, v) in text.lines().filter_map(|l| l.split_once('=')) {
            match k {
                "name" => i.name = v.trim().into(),
                "model" => i.model = MODELS.iter().find(|m| m.id == v).map_or(i.model, |m| m.id),
                "cores" => i.cores = v.parse().ok().filter(|c| i.all_cores().contains(c)).unwrap_or(i.cores),
                "ram_gb" => i.ram_mb = ram(v.parse::<u32>().ok().and_then(|g| g.checked_mul(1024)), &i),
                "ram_mb" => i.ram_mb = ram(v.parse().ok(), &i),
                "gpu" => {
                    i.gpu = match (v, v.strip_prefix("card:")) {
                        (_, Some(c)) => Gpu::Card(c.into()),
                        ("software", _) => Gpu::Software,
                        _ => Gpu::Auto,
                    }
                }
                "mode" => i.desktop = v == "desktop",
                "screen" => i.size = SIZES.iter().position(|s| *s == v).unwrap_or(0),
                "custom_phone" => i.custom[0] = v.trim().into(),
                "custom_desktop" => i.custom[1] = v.trim().into(),
                "shape" => i.shape = SHAPES.iter().position(|s| *s == v).unwrap_or(0),
                "scale" => i.scale = v.parse().ok().filter(|s| SCALES.contains(s)).unwrap_or(100),
                "fps" => i.fps = v.parse().ok().filter(|f| FPS.contains(f)).unwrap_or(60),
                "counter" => i.counter = v == "yes",
                "vsync" => i.vsync = v == "yes",
                "keep" => i.keep = v != "no",
                "vulkan" => i.vulkan = v == "yes",
                _ => {}
            }
        }
        i
    }

    pub fn phone(&self) -> &'static Model {
        MODELS.iter().find(|m| m.id == self.model).unwrap_or(&MODELS[0])
    }

    /// Size and density of its screen, for `HF_SCREEN`.
    pub fn screen(&self) -> String {
        let own = &self.custom[self.desktop as usize];
        if self.size == CUSTOM && parse_screen(own).is_some() {
            return own.trim().into();
        }
        let size = if self.size == CUSTOM { 0 } else { self.size };
        // (Pixels across the short side; whole blocks of 8.)
        let round = |v: f32| (v / 8.0).round() as u32 * 8;
        let (mut w, mut h, mut dpi) = if self.desktop {
            [(1440, 810, 120), (1920, 1080, 160), (2560, 1440, 213), (3840, 2160, 320)][size]
        } else {
            let of = |s: &str| parse_screen(s).unwrap_or((720, 1560, 280));
            let all = self.phone().screens;
            match size {
                0 | 1 => of(all[size]),
                _ => {
                    let (w, h, dpi) = of(all[1]);
                    let long = [3120.0, 3840.0][size - 2];
                    let k = long / h as f32;
                    (round(w as f32 * k), long as u32, (dpi as f32 * k).round() as u32)
                }
            }
        };
        match self.shape {
            1 if w < h => (w, h) = (h, w),
            2 => {
                // (No wider than Android is given here.)
                h = w.min(h).min(2160);
                w = round(h as f32 * 64.0 / 27.0);
            }
            _ => {}
        }
        dpi = (dpi * self.scale / 100).clamp(72, 999);
        format!("{w}x{h}@{dpi}")
    }
}

/// Is `name` one an instance can have? If not, why.
pub fn check_name(name: &str, others: &[String]) -> Result<(), &'static str> {
    if name.trim().is_empty() {
        return Err("Give the instance a name.");
    }
    if name.chars().count() > 40 {
        return Err("The name is too long (40 characters at most).");
    }
    if others.iter().any(|o| o.trim().eq_ignore_ascii_case(name.trim())) {
        return Err("Another instance has this name.");
    }
    Ok(())
}

/// What all instances share.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Settings {
    /// Android's unpacked system.
    pub android: Option<PathBuf>,
    /// Google's image as downloaded (`system.img` and more), for light ones.
    pub image: Option<PathBuf>,
    /// Where ANGLE's two files are, if not beside `hf.exe`.
    pub angle: Option<PathBuf>,
}

/// A folder with Android in it?
pub fn is_android(dir: &Path) -> bool {
    dir.join("system/bin/init").is_file()
}

/// A folder with Google's image in it?
pub fn is_image(dir: &Path) -> bool {
    ["kernel-ranchu", "ramdisk.img", "system.img", "encryptionkey.img"].iter().all(|f| dir.join(f).is_file())
}

/// A folder with ANGLE in it?
pub fn is_angle(dir: &Path) -> bool {
    ["libEGL.dll", "libGLESv2.dll"].iter().all(|f| dir.join(f).is_file())
}

/// "Android 17", from the files or the image itself.
pub fn android_version(dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(dir.join("system/build.prop")).or_else(|_| std::fs::read_to_string(dir.join("build.prop"))).ok()?;
    let v = text.lines().find_map(|l| l.strip_prefix("ro.build.version.release=").or(l.strip_prefix("ro.system.build.version.release=")))?;
    Some(format!("Android {}", v.trim()))
}

/// The program's arguments and environment for an instance kept in `dir`.
/// `card`: the graphics card it names, as this start of Windows numbers it.
pub fn command(i: &Instance, dir: &Path, s: &Settings, card: Option<u64>) -> Result<(Vec<OsString>, Vec<(&'static str, OsString)>), String> {
    let ram = i.ram_mb.to_string();
    let args: Vec<OsString> = if i.light {
        let image = s.image.as_ref().filter(|r| is_image(r)).ok_or("Choose the folder with Android's image first (Settings).")?;
        vec!["linux".into(), "--image".into(), image.into(), "--phone".into(), dir.join("data").into(), "--cpus".into(), i.cores.to_string().into(), "--mb".into(), ram.into()]
    } else {
        let root = s.android.as_ref().filter(|r| is_android(r)).ok_or("Choose the folder with Android's files first (Settings).")?;
        vec!["run".into(), "--mem".into(), ram.into(), "--root".into(), root.into(), "/system/bin/init".into(), "--".into(), "second_stage".into()]
    };
    let mut env: Vec<(&str, OsString)> = vec![
        ("HF_DATA", dir.join("data").into()),
        ("HF_TITLE", i.name.clone().into()),
        ("HF_DEVICE", i.model.into()),
        ("HF_SCREEN", i.screen().into()),
        // (For when it is changed to the other mode in its window.)
        (if i.desktop { "HF_SCREEN_PHONE" } else { "HF_SCREEN_DESKTOP" }, Instance { desktop: !i.desktop, ..i.clone() }.screen().into()),
        ("HF_MODE", if i.desktop { "desktop" } else { "phone" }.into()),
        ("HF_FPS", i.fps.to_string().into()),
        ("HF_SHOW_FPS", (i.counter as u32).to_string().into()),
        ("HF_VSYNC", (i.vsync as u32).to_string().into()),
        ("HF_CPUS", i.cores.to_string().into()),
    ];
    // (It draws on a real card only.)
    env.push(("HF_VULKAN", ((i.light && i.vulkan && i.gpu != Gpu::Software) as u32).to_string().into()));
    if i.light && i.keep {
        env.push(("HF_KEEP", "1".into()));
    }
    if let Some(a) = &s.angle {
        env.push(("HF_ANGLE_DIR", a.into()));
    }
    match (&i.gpu, card) {
        (Gpu::Software, _) => env.push(("HF_GPU_BACKEND", "warp".into())),
        (Gpu::Card(_), Some(luid)) => env.push(("HF_GPU_CARD", format!("{luid:x}").into())),
        (Gpu::Card(c), None) => return Err(format!("The graphics card \"{c}\" isn't there any more. Choose another one.")),
        (Gpu::Auto, _) => {}
    }
    Ok((args, env))
}

/// The manager's folder.
pub struct Home(pub PathBuf);

impl Home {
    /// `HF_MANAGER_HOME`, or the folder `home` beside this program if there
    /// is one, or in the user's local application data.
    pub fn find() -> Home {
        let own = std::env::var_os("HF_MANAGER_HOME").map(PathBuf::from);
        let near = || Some(std::env::current_exe().ok()?.with_file_name("home")).filter(|d| d.is_dir());
        Home(own.or_else(near).unwrap_or_else(|| PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_default()).join("HyperFluid")))
    }

    pub fn settings(&self) -> Settings {
        let text = std::fs::read_to_string(self.0.join("settings.cfg")).unwrap_or_default();
        let get = |k: &str| text.lines().find_map(|l| l.strip_prefix(k)?.strip_prefix('=')).filter(|v| !v.is_empty()).map(PathBuf::from);
        Settings { android: get("android"), image: get("image"), angle: get("angle") }
    }

    pub fn save_settings(&self, s: &Settings) -> io::Result<()> {
        std::fs::create_dir_all(&self.0)?;
        let show = |p: &Option<PathBuf>| p.as_ref().map_or(String::new(), |p| p.display().to_string());
        write(&self.0.join("settings.cfg"), &format!("android={}\nimage={}\nangle={}\n", show(&s.android), show(&s.image), show(&s.angle)))
    }

    /// Every instance: its folder and settings, by name.
    pub fn instances(&self) -> Vec<(PathBuf, Instance)> {
        let dirs = std::fs::read_dir(self.0.join("instances")).into_iter().flatten().flatten();
        let mut v: Vec<_> = dirs.filter_map(|d| Some((d.path(), Instance::from_text(&std::fs::read_to_string(d.path().join("instance.cfg")).ok()?)))).collect();
        v.sort_by_key(|(d, i)| (i.name.to_lowercase(), d.clone()));
        v
    }

    /// Keep a new instance: its folder.
    pub fn create(&self, i: &Instance) -> io::Result<PathBuf> {
        let all = self.0.join("instances");
        std::fs::create_dir_all(&all)?;
        // (Named by number: any name can be given and changed later.)
        for n in 1.. {
            let dir = all.join(n.to_string());
            match std::fs::create_dir(&dir) {
                Ok(()) => {
                    save(&dir, i)?;
                    return Ok(dir);
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
        unreachable!()
    }
}

pub fn save(dir: &Path, i: &Instance) -> io::Result<()> {
    write(&dir.join("instance.cfg"), &i.to_text())
}

/// Replace a file in one step, so that it is never half written.
fn write(path: &Path, text: &str) -> io::Result<()> {
    let new = path.with_extension("new");
    std::fs::write(&new, text)?;
    std::fs::rename(new, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home(name: &str) -> Home {
        let d = std::env::temp_dir().join(format!("hfm-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        Home(d)
    }

    #[test]
    fn instances_are_kept() {
        let h = home("kept");
        assert!(h.instances().is_empty());
        let a = Instance { name: "Work = play".into(), model: "pixel9pro", light: false, cores: 4, ram_mb: 8192, gpu: Gpu::Card("Some GPU 9000".into()), desktop: true, size: CUSTOM, custom: ["".into(), "1600x900@150".into()], shape: 2, scale: 125, fps: 144, counter: true, vsync: true, keep: false, vulkan: true };
        let b = Instance { name: "b".into(), ..Default::default() }.of_kind(true, 0);
        let dir = h.create(&a).unwrap();
        assert_ne!(h.create(&b).unwrap(), dir);
        assert_eq!(h.instances().iter().map(|i| &i.1).collect::<Vec<_>>(), [&b, &a]);
        save(&dir, &Instance { name: "A".into(), ..b.clone() }).unwrap();
        assert_eq!(h.instances()[0].1.name, "A");
        // Damaged settings are the defaults.
        assert_eq!(Instance::from_text("name=x\ncores=3\nram_gb=-1\nnonsense"), Instance { name: "x".into(), ..Default::default() });
        assert_eq!(Instance::from_text("name=x\nram_gb=8").ram_mb, 8192, "from before");
        assert_eq!(Instance::from_text("ram_mb=8192\nkind=light"), Instance::default().of_kind(true, 0), "too much for a light one");
        let s = Settings { android: Some("C:/a b".into()), image: Some("D:/i".into()), angle: None };
        h.save_settings(&s).unwrap();
        assert_eq!(h.settings(), s);
        std::fs::remove_dir_all(&h.0).unwrap();
    }

    #[test]
    fn screens() {
        let i = Instance::default().of_kind(true, 0);
        let s = |size, shape, scale, desktop| Instance { size, shape, scale, desktop, ..i.clone() }.screen();
        assert_eq!([s(0, 0, 100, false), s(1, 0, 100, false), s(2, 0, 100, false)], ["720x1560@280", "1080x2340@420", "1440x3120@560"]);
        assert_eq!([s(0, 1, 100, false), s(0, 0, 100, true), s(1, 0, 125, true)], ["1560x720@280", "1440x810@120", "1920x1080@200"]);
        assert_eq!([s(2, 2, 100, true), s(3, 0, 100, true)], ["3416x1440@213", "3840x2160@320"]);
        // Every one is a screen that can be, and a damaged one of the user's isn't used.
        for m in &MODELS {
            for (size, shape, scale, desktop) in (0..4).flat_map(|a| (0..3).flat_map(move |b| SCALES.into_iter().flat_map(move |c| [(a, b, c, false), (a, b, c, true)]))) {
                let t = Instance { model: m.id, size, shape, scale, desktop, ..i.clone() }.screen();
                let (w, h, _) = parse_screen(&t).unwrap_or_else(|| panic!("{} {t}", m.id));
                assert!(w % 2 == 0 && h % 2 == 0, "{t}");
            }
        }
        let own = |t: &str| Instance { size: CUSTOM, custom: [t.into(), "".into()], ..i.clone() }.screen();
        assert_eq!([own("800x600@160"), own("8x600@160"), own("")], ["800x600@160", "720x1560@280", "720x1560@280"]);
    }

    #[test]
    fn names() {
        let others = ["Phone".to_string()];
        assert!(check_name("Phone 2", &others).is_ok());
        for bad in ["", "  ", "phone ", &"x".repeat(41)] {
            assert!(check_name(bad, &others).is_err(), "{bad}");
        }
    }

    #[test]
    fn how_one_is_started() {
        let h = home("start");
        let root = h.0.join("android");
        let mut s = Settings { android: Some(root.clone()), ..Default::default() };
        let i = Instance { name: "P".into(), ram_mb: 6144, gpu: Gpu::Card("X".into()), ..Default::default() };
        assert!(command(&i, &h.0, &s, Some(1)).is_err(), "no Android there");
        std::fs::create_dir_all(root.join("system/bin")).unwrap();
        std::fs::write(root.join("system/bin/init"), "").unwrap();
        std::fs::write(root.join("system/build.prop"), "ro.x=1\nro.system.build.version.release=17\n").unwrap();
        assert_eq!(android_version(&root).unwrap(), "Android 17");
        assert!(command(&i, &h.0, &s, None).is_err(), "the card is gone");
        s.angle = Some("C:/angle".into());
        let (args, env) = command(&i, &h.0, &s, Some(0x1234)).unwrap();
        assert_eq!(args[..3], ["run", "--mem", "6144"]);
        let get = |k: &str| env.iter().find(|e| e.0 == k).map(|e| e.1.to_str().unwrap().to_string());
        assert_eq!(get("HF_GPU_CARD").unwrap(), "1234");
        assert_eq!((get("HF_SCREEN").unwrap(), get("HF_ANGLE_DIR").unwrap()), ("720x1560@280".into(), "C:/angle".into()));
        assert!(get("HF_DATA").unwrap().ends_with("data"));
        assert_eq!((get("HF_DEVICE").unwrap(), get("HF_SCREEN_DESKTOP").unwrap()), ("s26ultra".into(), "1440x810@120".into()));
        let i = i.of_kind(true, 0);
        assert!(command(&i, &h.0, &s, Some(1)).is_err(), "no image");
        for f in ["kernel-ranchu", "ramdisk.img", "system.img", "encryptionkey.img"] {
            std::fs::write(root.join(f), "").unwrap();
        }
        s.image = Some(root);
        let (args, env) = command(&i, &h.0, &s, Some(1)).unwrap();
        assert!(env.iter().any(|e| e.0 == "HF_KEEP"));
        let vulkan = |i: Instance| command(&i, &h.0, &s, Some(1)).unwrap().1.iter().any(|e| *e == ("HF_VULKAN", "1".into()));
        assert!(!vulkan(i.clone()), "off unless asked for");
        assert!(vulkan(Instance { vulkan: true, ..i.clone() }));
        assert!(!vulkan(Instance { vulkan: true, gpu: Gpu::Software, ..i.clone() }));
        assert!(!vulkan(Instance { vulkan: true, light: false, ..i.clone() }));
        assert!(!command(&Instance { keep: false, ..i.clone() }, &h.0, &s, Some(1)).unwrap().1.iter().any(|e| e.0 == "HF_KEEP"));
        assert_eq!((&args[0], &args[5..]), (&"linux".into(), &["--cpus", &light_cores().to_string(), "--mb", "1536"].map(OsString::from)[..]));
        std::fs::remove_dir_all(&h.0).unwrap();
    }
}
