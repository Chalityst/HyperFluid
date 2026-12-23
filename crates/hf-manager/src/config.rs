//! Instances: what each is set to, where it is kept, and how it is started.
//!
//! An instance is a folder in the manager's home: `instance.cfg` (lines of
//! `name=value`), `data` (that phone's own files; see `HF_DATA`), `log.txt`
//! of the last run and `running` (its process, while it runs). Android's
//! system files are shared by all.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

pub const CORES: [u32; 4] = [1, 2, 4, 8];
pub const RAM_GB: [u32; 5] = [2, 4, 6, 8, 12];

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
    pub cores: u32,
    pub ram_gb: u32,
    pub gpu: Gpu,
    pub desktop: bool,
    /// The full number of pixels, rather than fewer and faster.
    pub sharp: bool,
}

impl Default for Instance {
    fn default() -> Self {
        Instance { name: String::new(), cores: 1, ram_gb: 4, gpu: Gpu::Auto, desktop: false, sharp: false }
    }
}

impl Instance {
    pub fn to_text(&self) -> String {
        let gpu = match &self.gpu {
            Gpu::Auto => "auto".into(),
            Gpu::Software => "software".into(),
            Gpu::Card(c) => format!("card:{c}"),
        };
        format!("name={}\ncores={}\nram_gb={}\ngpu={gpu}\nmode={}\nscreen={}\n", self.name, self.cores, self.ram_gb, if self.desktop { "desktop" } else { "phone" }, if self.sharp { "sharp" } else { "fast" })
    }

    /// (What is missing or unreadable keeps its default.)
    pub fn from_text(text: &str) -> Instance {
        let mut i = Instance::default();
        for (k, v) in text.lines().filter_map(|l| l.split_once('=')) {
            match k {
                "name" => i.name = v.trim().into(),
                "cores" => i.cores = v.parse().ok().filter(|c| CORES.contains(c)).unwrap_or(i.cores),
                "ram_gb" => i.ram_gb = v.parse().ok().filter(|r| RAM_GB.contains(r)).unwrap_or(i.ram_gb),
                "gpu" => {
                    i.gpu = match (v, v.strip_prefix("card:")) {
                        (_, Some(c)) => Gpu::Card(c.into()),
                        ("software", _) => Gpu::Software,
                        _ => Gpu::Auto,
                    }
                }
                "mode" => i.desktop = v == "desktop",
                "screen" => i.sharp = v == "sharp",
                _ => {}
            }
        }
        i
    }

    /// Size and density of its screen, for `HF_SCREEN`.
    pub fn screen(&self) -> &'static str {
        match (self.desktop, self.sharp) {
            (false, false) => "720x1560@280",
            (false, true) => "1080x2340@420",
            (true, false) => "1440x810@120",
            (true, true) => "1920x1080@160",
        }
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
    /// Where ANGLE's two files are, if not beside `hf.exe`.
    pub angle: Option<PathBuf>,
}

/// A folder with Android in it?
pub fn is_android(dir: &Path) -> bool {
    dir.join("system/bin/init").is_file()
}

/// A folder with ANGLE in it?
pub fn is_angle(dir: &Path) -> bool {
    ["libEGL.dll", "libGLESv2.dll"].iter().all(|f| dir.join(f).is_file())
}

/// "Android 17", from the image itself.
pub fn android_version(dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(dir.join("system/build.prop")).ok()?;
    let v = text.lines().find_map(|l| l.strip_prefix("ro.build.version.release=").or(l.strip_prefix("ro.system.build.version.release=")))?;
    Some(format!("Android {}", v.trim()))
}

/// The program's arguments and environment for an instance kept in `dir`.
/// `card`: the graphics card it names, as this start of Windows numbers it.
pub fn command(i: &Instance, dir: &Path, s: &Settings, card: Option<u64>) -> Result<(Vec<OsString>, Vec<(&'static str, OsString)>), String> {
    let root = s.android.as_ref().filter(|r| is_android(r)).ok_or("Choose the folder with Android's files first (Settings).")?;
    let args: Vec<OsString> = vec!["run".into(), "--mem".into(), (i.ram_gb * 1024).to_string().into(), "--root".into(), root.into(), "/system/bin/init".into(), "--".into(), "second_stage".into()];
    let mut env: Vec<(&str, OsString)> = vec![
        ("HF_DATA", dir.join("data").into()),
        ("HF_TITLE", i.name.clone().into()),
        ("HF_SCREEN", i.screen().into()),
        ("HF_MODE", if i.desktop { "desktop" } else { "phone" }.into()),
        ("HF_CPUS", i.cores.to_string().into()),
    ];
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
    /// `HF_MANAGER_HOME`, or in the user's local application data.
    pub fn find() -> Home {
        let own = std::env::var_os("HF_MANAGER_HOME").map(PathBuf::from);
        Home(own.unwrap_or_else(|| PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_default()).join("HyperFluid")))
    }

    pub fn settings(&self) -> Settings {
        let text = std::fs::read_to_string(self.0.join("settings.cfg")).unwrap_or_default();
        let get = |k: &str| text.lines().find_map(|l| l.strip_prefix(k)?.strip_prefix('=')).filter(|v| !v.is_empty()).map(PathBuf::from);
        Settings { android: get("android"), angle: get("angle") }
    }

    pub fn save_settings(&self, s: &Settings) -> io::Result<()> {
        std::fs::create_dir_all(&self.0)?;
        let show = |p: &Option<PathBuf>| p.as_ref().map_or(String::new(), |p| p.display().to_string());
        write(&self.0.join("settings.cfg"), &format!("android={}\nangle={}\n", show(&s.android), show(&s.angle)))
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
        let a = Instance { name: "Work = play".into(), cores: 4, ram_gb: 8, gpu: Gpu::Card("Some GPU 9000".into()), desktop: true, sharp: true };
        let b = Instance { name: "b".into(), ..Default::default() };
        let dir = h.create(&a).unwrap();
        assert_ne!(h.create(&b).unwrap(), dir);
        assert_eq!(h.instances().iter().map(|i| &i.1).collect::<Vec<_>>(), [&b, &a]);
        save(&dir, &Instance { name: "A".into(), ..b.clone() }).unwrap();
        assert_eq!(h.instances()[0].1.name, "A");
        // Damaged settings are the defaults.
        assert_eq!(Instance::from_text("name=x\ncores=3\nram_gb=-1\nnonsense"), Instance { name: "x".into(), ..Default::default() });
        let s = Settings { android: Some("C:/a b".into()), angle: None };
        h.save_settings(&s).unwrap();
        assert_eq!(h.settings(), s);
        std::fs::remove_dir_all(&h.0).unwrap();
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
        let mut s = Settings { android: Some(root.clone()), angle: None };
        let i = Instance { name: "P".into(), ram_gb: 6, gpu: Gpu::Card("X".into()), ..Default::default() };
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
        std::fs::remove_dir_all(&h.0).unwrap();
    }
}
