//! The PC's side of [`super`]: its Vulkan library, apps' objects, and the
//! calls that need more than being passed on.

use super::table::{COMMANDS, HANDLES};
use super::wire::{pack, unpack, Arena, Reader, Ret, C, IMPORT_COLOR};
use super::{Answer, Post, AREA, POSTS};
use std::collections::{BTreeMap, HashMap};
use std::ffi::{c_char, c_void, CStr, CString};
use std::sync::{Arc, Mutex, OnceLock};

#[link(name = "kernel32")]
extern "system" {
    fn LoadLibraryExW(name: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
    fn GetProcAddress(m: *mut c_void, name: *const u8) -> *const c_void;
    fn VirtualAlloc(at: *mut c_void, size: usize, kind: u32, prot: u32) -> *mut c_void;
    fn VirtualFree(at: *mut c_void, size: usize, kind: u32) -> i32;
}

type Call = usize;
const LOST: i32 = -4;

/// `vkGetInstanceProcAddr` of the PC's Vulkan.
pub fn library() -> Option<Call> {
    static LIBRARY: OnceLock<Option<Call>> = OnceLock::new();
    *LIBRARY.get_or_init(|| {
        // Other programs' additions to every Vulkan program (recorders,
        // overlays) have made even plain questions crash.
        std::env::set_var("VK_LOADER_LAYERS_DISABLE", "~implicit~");
        let name: Vec<u16> = "vulkan-1.dll\0".encode_utf16().collect();
        // SAFETY: the system's own copy (0x800) of the library.
        let p = unsafe {
            let m = LoadLibraryExW(name.as_ptr(), std::ptr::null_mut(), 0x800);
            if m.is_null() {
                return None;
            }
            GetProcAddress(m, c"vkGetInstanceProcAddr".as_ptr() as *const u8)
        };
        (!p.is_null()).then_some(p as usize)
    })
}

/// Call a function of Vulkan with `a`, up to 12 values.
///
/// # Safety
/// They must be what `f` takes; none may be a `float`.
unsafe fn call(f: Call, a: &[u64]) -> u64 {
    let mut v = [0u64; 12];
    v[..a.len()].copy_from_slice(a);
    type Any = unsafe extern "system" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
    // SAFETY: on Windows whoever calls cleans up, so more than a function
    // takes does no harm.
    unsafe { std::mem::transmute::<Call, Any>(f)(v[0], v[1], v[2], v[3], v[4], v[5], v[6], v[7], v[8], v[9], v[10], v[11]) }
}

/// The same for the few that take `float`s, all of them within the first
/// four values.
///
/// # Safety
/// As [`call`]; `floats` has a bit for each.
unsafe fn call_floats(f: Call, a: &[u64], floats: u32) -> Result<u64, String> {
    let x = |i: usize| f32::from_bits(a[i] as u32);
    unsafe {
        match (floats, a.len()) {
            (0b10, 2) => std::mem::transmute::<Call, unsafe extern "system" fn(u64, f32)>(f)(a[0], x(1)),
            (0b110, 3) => std::mem::transmute::<Call, unsafe extern "system" fn(u64, f32, f32)>(f)(a[0], x(1), x(2)),
            (0b1110, 4) => std::mem::transmute::<Call, unsafe extern "system" fn(u64, f32, f32, f32)>(f)(a[0], x(1), x(2), x(3)),
            _ => return Err("a call with other floats".into()),
        }
    }
    Ok(0)
}

/// An instance of Vulkan, and its functions.
struct Instance {
    raw: u64,
    known: Mutex<HashMap<&'static str, Option<Call>>>,
}

impl Instance {
    fn get(&self, name: &'static str) -> Option<Call> {
        *self.known.lock().unwrap().entry(name).or_insert_with(|| {
            // (What became part of Vulkan itself has two names.)
            look(self.raw, name).or_else(|| name.strip_suffix("KHR").and_then(|n| look(self.raw, n))).or_else(|| look(self.raw, &format!("{name}KHR")))
        })
    }

    fn need(&self, name: &'static str) -> Result<Call, String> {
        self.get(name).ok_or_else(|| format!("this PC has no {name}"))
    }
}

fn look(instance: u64, name: &str) -> Option<Call> {
    let name = CString::new(name).ok()?;
    // SAFETY: vkGetInstanceProcAddr(instance, name).
    let p = unsafe { call(library()?, &[instance, name.as_ptr() as u64]) };
    (p != 0).then_some(p as usize)
}

struct Device {
    raw: u64,
    physical: u64,
    /// Queues are used by one thread at a time.
    queues: Mutex<()>,
    /// The first queue, and its family.
    queue: u64,
    family: u32,
    /// Its functions: none for what it can't do.
    known: Mutex<HashMap<&'static str, Option<Call>>>,
}

impl Device {
    fn get(&self, i: &Instance, name: &'static str) -> Option<Call> {
        *self.known.lock().unwrap().entry(name).or_insert_with(|| {
            let ask = i.get("vkGetDeviceProcAddr")?;
            let one = |n: &str| {
                let n = CString::new(n).ok()?;
                // SAFETY: vkGetDeviceProcAddr(device, name).
                let p = unsafe { call(ask, &[self.raw, n.as_ptr() as u64]) };
                (p != 0).then_some(p as usize)
            };
            one(name).or_else(|| name.strip_suffix("KHR").and_then(one)).or_else(|| one(&format!("{name}KHR")))
        })
    }
}

/// An image that is a buffer of Android's screen.
struct Shown {
    buffer: u32,
    width: u32,
    height: u32,
    format: u32,
    memory: u64,
    /// To copy it out: a buffer, its memory and where that is; pool,
    /// commands and fence.
    copy: Mutex<Option<[u64; 6]>>,
}

/// Memory that the guest sees too.
struct Seen {
    host: usize,
    size: u64,
    /// Where in the guest, once it is mapped.
    gpa: Mutex<Option<u64>>,
}

impl Drop for Seen {
    fn drop(&mut self) {
        if let (Some(gpa), Some(area)) = (self.gpa.lock().unwrap().take(), AREA.get()) {
            // What was there before.
            // SAFETY: the area is never given back.
            if let Err(e) = unsafe { area.mapper.map((area.host as u64 + gpa - area.gpa) as *mut u8, gpa, self.size) } {
                eprintln!("[vulkan] {e}");
                return;
            }
        }
        // SAFETY: from VirtualAlloc, and nobody sees it any more.
        unsafe { VirtualFree(self.host as *mut c_void, 0, 0x8000) };
    }
}

/// How an app's bytes become descriptors: type, count, offset, stride.
type Template = Vec<(u32, u32, usize, usize)>;

#[derive(Clone)]
enum More {
    None,
    Device(Arc<Device>),
    Image(Arc<Shown>),
    Memory(Arc<Seen>),
    Template(Arc<Template>),
}

#[derive(Clone)]
struct Object {
    kind: u8,
    raw: u64,
    instance: Arc<Instance>,
    /// The device's number (0: not of one), and the pool's.
    device: u64,
    pool: u64,
    more: More,
}

/// An app's objects, by the numbers it has for them.
#[derive(Default)]
pub struct Objects {
    all: Mutex<(u64, BTreeMap<u64, Object>)>,
}

fn kind(name: &str) -> u8 {
    HANDLES.iter().position(|h| *h == name).map_or(255, |k| k as u8)
}

fn command(op: u32) -> Option<&'static C> {
    COMMANDS.binary_search_by_key(&op, |c| c.op).ok().map(|i| &COMMANDS[i])
}

/// A structure of a chain, by its tag.
///
/// # Safety
/// `p` must be null or the first of a chain.
unsafe fn chained(mut p: *mut u32, tag: u32) -> Option<*mut u32> {
    while !p.is_null() {
        if unsafe { p.read() } == tag {
            return Some(p);
        }
        p = unsafe { (p as *const *mut u32).add(1).read() };
    }
    None
}

/// Take the structures with these tags out of the chain of `first`.
///
/// # Safety
/// As [`chained`], and not null.
unsafe fn unchain(first: *mut u32, tags: &[u32]) {
    let mut link = unsafe { (first as *mut *mut u32).add(1) };
    unsafe {
        while !link.read().is_null() {
            let p = link.read();
            let next = (p as *mut *mut u32).add(1);
            if tags.contains(&p.read()) {
                link.write(next.read());
            } else {
                link = next;
            }
        }
    }
}

const NATIVE_BUFFER: u32 = 1_000_010_000;
const SWAPCHAIN_IMAGE: u32 = 1_000_010_001;
const IMPORT_HOST: u32 = 1_000_178_000;
const HOST_MEMORY: u32 = 0x80;
/// Extensions that this needs of a device, if it has them.
const OURS: [&CStr; 3] = [c"VK_EXT_external_memory_host", c"VK_KHR_external_memory", c"VK_KHR_swapchain"];

impl Objects {
    fn add(&self, o: Object) -> u64 {
        let mut all = self.all.lock().unwrap();
        // The card and its queues are asked for again and again.
        if [kind("VkPhysicalDevice"), kind("VkQueue")].contains(&o.kind) {
            if let Some((n, _)) = all.1.iter().find(|(_, x)| x.kind == o.kind && x.raw == o.raw) {
                return *n;
            }
        }
        all.0 += 1;
        let n = 0x1000 + all.0;
        all.1.insert(n, o);
        n
    }

    fn get(&self, n: u64) -> Option<Object> {
        self.all.lock().unwrap().1.get(&n).cloned()
    }

    /// The object that a call is about: the first of its values.
    fn about(&self, call: &Reader) -> Result<(u64, Object), String> {
        let n = Reader { b: call.b, at: call.at }.u64()?;
        Ok((n, self.get(n).ok_or_else(|| format!("no object {n:#x}"))?))
    }

    fn device(&self, o: &Object) -> Result<Arc<Device>, String> {
        let d = if let More::Device(_) = o.more { Some(o.clone()) } else { self.get(o.device) };
        match d.map(|d| d.more) {
            Some(More::Device(d)) => Ok(d),
            _ => Err("no device".into()),
        }
    }

    /// Run call `op`, whose values `r` is at; `next` lets the app's next
    /// call begin.
    pub fn run(&self, op: u32, r: &mut Reader, answer: &Answer, next: &dyn Fn()) -> Result<(), String> {
        let c = command(op).ok_or_else(|| format!("no call {op}"))?;
        if std::env::var_os("HF_GPU").is_some() {
            eprintln!("[vulkan] {} ({} bytes)", c.name, r.left());
        }
        // (May wait long, or for what another thread does.)
        let early = c.name.contains("Wait") && !c.name.starts_with("vkCmd") || c.name.starts_with("vkCreate") && c.name.ends_with("Pipelines") || c.name == "vkQueueFlushCommandsGOOGLE";
        let mut a = Arena::default();
        let mut went = false;
        let mut to = Vec::new();
        let done = self.one(c, r, &mut a, None, &mut to, &mut || {
            if early {
                went = true;
                next();
            }
        });
        if !to.is_empty() {
            answer(to);
        }
        if done.is_ok() && !went {
            next();
        }
        // (Whoever calls lets the next begin after an error.)
        match done {
            Err(e) if went => {
                eprintln!("[vulkan] {}: {e}", c.name);
                Ok(())
            }
            Err(e) => Err(format!("{}: {e}", c.name)),
            Ok(()) => Ok(()),
        }
    }

    /// Unpack a call, run it and pack the answer. `into`: these are the
    /// commands of this buffer, which does not name itself.
    fn one(&self, c: &'static C, r: &mut Reader, a: &mut Arena, into: Option<&(u64, Object)>, to: &mut Vec<u8>, ready: &mut dyn FnMut()) -> Result<(), String> {
        let mut v = vec![0u64; c.args.len()];
        // Handles that a call does not use may be anything: they become 0.
        // (Of calls that give an object back only its number is of use.)
        let unbox = |k: u8, n: u64| -> Result<u64, String> { Ok(if n == 0 { 0 } else { self.get(n).filter(|o| o.kind == k).map_or(0, |o| o.raw) }) };
        let about = match into {
            Some(o) => Some(o.clone()),
            None if c.args.first().is_some_and(|f| matches!(f.k, super::wire::What::Handle(_))) => Some(self.about(r)?),
            None => None,
        };
        // The numbers of handles among the values, for those that need them.
        let mut names = Reader { b: r.b, at: r.at };
        let skip = into.is_some() as usize;
        if let Some((_, o)) = into {
            v[0] = o.raw;
        }
        // SAFETY: 8 bytes for each value.
        unsafe { unpack(&c.args[skip..], v.as_mut_ptr() as *mut u8, c.out >> skip, r, a, &unbox)? };
        if r.left() != 0 {
            return Err(format!("{} bytes too many", r.left()));
        }
        ready();
        let mut second = || {
            let _ = names.u64();
            names.u64().unwrap_or(0)
        };
        let (n, o) = about.unwrap_or_else(|| (0, Object { kind: 255, raw: 0, instance: Arc::new(Instance { raw: 0, known: Default::default() }), device: 0, pool: 0, more: More::None }));
        let given = |at: usize| v[at] as *mut u64;
        // SAFETY (all below): the values are those of the call's
        // description, unpacked and checked, with lengths that are true.
        let ret = unsafe {
            match c.name {
                "vkCreateInstance" => self.create_instance(&v, a)?,
                "vkEnumeratePhysicalDevices" => self.cards(n, &o, &v)?,
                "vkEnumeratePhysicalDeviceGroups" | "vkEnumeratePhysicalDeviceGroupsKHR" => {
                    let (count, list) = (v[1] as *mut u32, v[2] as *mut u8);
                    if !list.is_null() && count.read() > 0 {
                        let mut one = [0u64];
                        let mut k = 1u32;
                        self.cards(n, &o, &[v[0], &mut k as *mut u32 as u64, one.as_mut_ptr() as u64])?;
                        (list.add(16) as *mut u32).write(1);
                        (list.add(24) as *mut u64).write(one[0]);
                    }
                    if list.is_null() || count.read() > 0 {
                        count.write(1);
                    }
                    0
                }
                "vkGetPhysicalDeviceMemoryProperties" => {
                    self.pass(c, &o, &v)?;
                    honest_memory(&o, v[0], v[1] as *mut u32)?;
                    0
                }
                "vkGetPhysicalDeviceMemoryProperties2" | "vkGetPhysicalDeviceMemoryProperties2KHR" => {
                    self.pass(c, &o, &v)?;
                    honest_memory(&o, v[0], (v[1] as *mut u32).add(4))?;
                    0
                }
                "vkCreateDevice" => self.create_device(&o, &v, a)?,
                "vkGetDeviceQueue" | "vkGetDeviceQueue2" => {
                    self.pass(c, &o, &v)?;
                    let at = c.args.len() - 1;
                    self.name(c, at, 1, &v, &o, n, 0);
                    0
                }
                "vkAllocateMemory" => self.allocate(&o, n, &v, a)?,
                "vkFreeMemory" | "vkFreeMemorySyncGOOGLE" => {
                    let which = second();
                    if v[1] != 0 {
                        call(o.instance.need("vkFreeMemory")?, &[v[0], v[1], 0]);
                    }
                    self.all.lock().unwrap().1.remove(&which);
                    0
                }
                "vkMapMemoryIntoAddressSpaceGOOGLE" => self.map(second(), given(2)),
                "vkCreateImage" | "vkCreateImageWithRequirementsGOOGLE" => {
                    let ret = self.create_image(&o, n, &v, a)?;
                    if ret == 0 && v.len() > 4 {
                        let raw = self.get(given(3).read()).map_or(0, |i| i.raw);
                        call(o.instance.need("vkGetImageMemoryRequirements")?, &[v[0], raw, v[4]]);
                    }
                    ret
                }
                "vkCreateBufferWithRequirementsGOOGLE" => {
                    let ret = call(o.instance.need("vkCreateBuffer")?, &v[..4]);
                    if ret as i32 == 0 {
                        call(o.instance.need("vkGetBufferMemoryRequirements")?, &[v[0], given(3).read(), v[4]]);
                        self.name(c, 3, 1, &v, &o, n, 0);
                    }
                    ret
                }
                "vkDestroyImage" => {
                    let which = second();
                    self.destroy_image(which, &o)?;
                    0
                }
                "vkDestroyDevice" => {
                    self.close(Some(n));
                    0
                }
                "vkDestroyInstance" => {
                    self.close(None);
                    0
                }
                "vkCreateDescriptorUpdateTemplate" | "vkCreateDescriptorUpdateTemplateKHR" => {
                    let ret = self.pass(c, &o, &v)?;
                    if ret as i32 == 0 {
                        let info = v[1] as *const u8;
                        let (count, list) = ((info.add(20) as *const u32).read(), (info.add(24) as *const *const u8).read());
                        let entries = (0..count as usize).map(|i| {
                            let e = list.add(32 * i);
                            let w = |k: usize| (e.add(4 * k) as *const u32).read();
                            (w(3), w(2), (e.add(16) as *const u64).read() as usize, (e.add(24) as *const u64).read() as usize)
                        });
                        let more = More::Template(Arc::new(entries.collect()));
                        given(3).write(self.add(Object { kind: kind("VkDescriptorUpdateTemplate"), raw: given(3).read(), instance: o.instance.clone(), device: n, pool: 0, more }));
                    }
                    ret
                }
                "vkUpdateDescriptorSetWithTemplateSizedGOOGLE" => {
                    let which = Reader { b: names.b, at: names.at + 16 }.u64()?;
                    self.update_with(&o, which, &v, a)?;
                    0
                }
                "vkQueueSubmitAsyncGOOGLE" | "vkQueueSubmit" | "vkQueueWaitIdleAsyncGOOGLE" | "vkQueueWaitIdle" | "vkQueueSubmit2" | "vkQueueSubmit2KHR" | "vkQueueBindSparse" => {
                    let d = self.device(&o)?;
                    let _one = d.queues.lock().unwrap();
                    let f = match c.name {
                        "vkQueueSubmitAsyncGOOGLE" => "vkQueueSubmit",
                        "vkQueueWaitIdleAsyncGOOGLE" => "vkQueueWaitIdle",
                        n => n,
                    };
                    let ret = call(o.instance.need(f)?, &v);
                    if c.ret == Ret::Void && ret as i32 != 0 {
                        eprintln!("[vulkan] {f}: {}", ret as i32);
                    }
                    ret
                }
                "vkDeviceWaitIdle" => {
                    let d = self.device(&o)?;
                    let _one = d.queues.lock().unwrap();
                    self.pass(c, &o, &v)?
                }
                "vkBeginCommandBufferAsyncGOOGLE" => call(o.instance.need("vkBeginCommandBuffer")?, &v),
                "vkEndCommandBufferAsyncGOOGLE" => call(o.instance.need("vkEndCommandBuffer")?, &v),
                "vkResetCommandBufferAsyncGOOGLE" => call(o.instance.need("vkResetCommandBuffer")?, &v),
                "vkCommandBufferHostSyncGOOGLE" | "vkQueueHostSyncGOOGLE" => 0,
                "vkQueueFlushCommandsGOOGLE" => {
                    let which = Reader { b: names.b, at: names.at + 8 }.u64()?;
                    let buffer = self.get(which).filter(|b| b.kind == kind("VkCommandBuffer")).ok_or("no command buffer")?;
                    let data = std::slice::from_raw_parts(v[3] as *const u8, v[2] as usize);
                    self.record(&(which, buffer), data, a)?;
                    0
                }
                "vkGetSwapchainGrallocUsageANDROID" => {
                    // (Drawn by the graphics card, and shown.)
                    (v[3] as *mut u32).write(0xb00);
                    0
                }
                "vkGetSwapchainGrallocUsage2ANDROID" => {
                    given(4).write(0x900);
                    given(5).write(0x200);
                    0
                }
                "vkAcquireImageANDROID" => self.acquire(&o, v[3], v[4])? as u64,
                "vkQueueSignalReleaseImageANDROID" => {
                    (v[4] as *mut i32).write(-1);
                    // (queue, count, whether there are any, those)
                    let k = if v[2] == 0 { 20 } else { 20 + 8 * v[1] as usize };
                    let which = Reader { b: names.b, at: names.at + k }.u64()?;
                    self.show(&o, &v, which)? as u64
                }
                "vkGetLinearImageLayoutGOOGLE" | "vkGetLinearImageLayout2GOOGLE" => {
                    given(2).write(0);
                    given(3).write(256);
                    0
                }
                _ => {
                    let ret = self.pass(c, &o, &v)?;
                    let gone = c.name.starts_with("vkDestroy") || c.name.starts_with("vkFree");
                    if gone {
                        self.forget(c, &v, &mut second);
                    } else if ret as i32 >= 0 || c.ret == Ret::Void {
                        self.name_all(c, &v, &o, n);
                    }
                    ret
                }
            }
        };
        if into.is_some() {
            return Ok(());
        }
        if c.out != 0 {
            // SAFETY: as above.
            unsafe { pack(c.args, v.as_ptr() as *const u8, c.out, to) };
        }
        match c.ret {
            Ret::Void => {}
            Ret::Result | Ret::Word => to.extend((ret as u32).to_le_bytes()),
            Ret::Long => to.extend(ret.to_le_bytes()),
        }
        Ok(())
    }

    /// Pass a call on as it is.
    unsafe fn pass(&self, c: &'static C, o: &Object, v: &[u64]) -> Result<u64, String> {
        // (Asked of the device: what it lacks would crash, not fail.)
        let f = match self.device(o) {
            Ok(d) => d.get(&o.instance, c.name).ok_or_else(|| format!("this PC has no {}", c.name))?,
            Err(_) => o.instance.need(c.name)?,
        };
        unsafe {
            if c.floats != 0 {
                return call_floats(f, v, c.floats);
            }
            Ok(call(f, v))
        }
    }

    /// Give numbers to the new objects of a call.
    unsafe fn name_all(&self, c: &'static C, v: &[u64], o: &Object, n: u64) {
        use super::wire::{Len, What, E};
        for (i, f) in c.args.iter().enumerate().filter(|(i, _)| c.out >> i & 1 != 0) {
            if let What::Ptr(E::Handle(_), l, _) = f.k {
                let (count, pool) = match l {
                    Len::At(at, _) => (v[at as usize / 8] as u32, 0),
                    // (From a pool, which the info names at 16; its number
                    // is found by what it is here.)
                    Len::Via(at, inner) => unsafe {
                        let info = v[at as usize / 8] as *const u8;
                        ((info.add(inner as usize) as *const u32).read(), (info.add(16) as *const u64).read())
                    },
                    _ => (1, 0),
                };
                unsafe { self.name(c, i, count, v, o, n, pool) };
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn name(&self, c: &'static C, at: usize, count: u32, v: &[u64], o: &Object, n: u64, pool: u64) {
        let super::wire::What::Ptr(super::wire::E::Handle(k), ..) = c.args[at].k else { return };
        let device = if let More::Device(_) = o.more { n } else { o.device };
        for i in 0..count as usize {
            let p = unsafe { (v[at] as *mut u64).add(i) };
            let raw = unsafe { p.read() };
            if raw != 0 {
                unsafe { p.write(self.add(Object { kind: k, raw, instance: o.instance.clone(), device, pool, more: More::None })) };
            }
        }
    }

    /// The objects that this call has destroyed.
    fn forget(&self, c: &'static C, v: &[u64], second: &mut dyn FnMut() -> u64) {
        let mut all = self.all.lock().unwrap();
        if c.name.starts_with("vkFree") {
            // (`vkFree...(device, pool, count, list)`)
            let list = v[3] as *const u64;
            let raws: Vec<u64> = if list.is_null() { vec![] } else { (0..v[2] as usize).map(|i| unsafe { list.add(i).read() }).collect() };
            all.1.retain(|_, o| o.pool != v[1] || !raws.contains(&o.raw));
        } else {
            all.1.remove(&second());
            if c.name.ends_with("Pool") {
                all.1.retain(|_, o| o.pool != v[1] || v[1] == 0);
            }
        }
    }

    unsafe fn create_instance(&self, v: &[u64], a: &mut Arena) -> Result<u64, String> {
        unsafe {
            let info = v[0] as *mut u8;
            let has = extensions(look(0, "vkEnumerateInstanceExtensionProperties").ok_or("no Vulkan")?, None);
            keep(info.add(48), &has, &[], a)?;
            (info.add(32) as *mut u32).write(0); // no layers
            let ret = call(look(0, "vkCreateInstance").ok_or("no Vulkan")?, &[v[0], 0, v[2]]);
            let to = v[2] as *mut u64;
            if ret as i32 == 0 {
                let raw = to.read();
                let instance = Arc::new(Instance { raw, known: Default::default() });
                to.write(self.add(Object { kind: kind("VkInstance"), raw, instance, device: 0, pool: 0, more: More::None }));
            }
            Ok(ret)
        }
    }

    /// The one graphics card that apps see: the one that draws the screen,
    /// if it can be told, else the first.
    unsafe fn cards(&self, _n: u64, o: &Object, v: &[u64]) -> Result<u64, String> {
        unsafe {
            let (count, list) = (v[1] as *mut u32, v[2] as *mut u64);
            if list.is_null() {
                count.write(1);
                return Ok(0);
            }
            if count.read() == 0 {
                return Ok(5); // VK_INCOMPLETE
            }
            let f = o.instance.need("vkEnumeratePhysicalDevices")?;
            let mut k = 0u32;
            call(f, &[o.raw, &mut k as *mut u32 as u64, 0]);
            let mut all = vec![0u64; k as usize];
            call(f, &[o.raw, &mut k as *mut u32 as u64, all.as_mut_ptr() as u64]);
            all.truncate(k as usize);
            let want = std::env::var("HF_GPU_CARD").ok().and_then(|c| u64::from_str_radix(&c, 16).ok());
            let raw = all.iter().copied().find(|c| want.is_some() && luid(o, *c) == want).or(all.first().copied());
            let Some(raw) = raw else { return Ok(-3i32 as u32 as u64) };
            count.write(1);
            list.write(self.add(Object { kind: kind("VkPhysicalDevice"), raw, instance: o.instance.clone(), device: 0, pool: 0, more: More::None }));
            Ok(0)
        }
    }

    unsafe fn create_device(&self, o: &Object, v: &[u64], a: &mut Arena) -> Result<u64, String> {
        unsafe {
            let info = v[1] as *mut u8;
            let has = extensions(o.instance.need("vkEnumerateDeviceExtensionProperties")?, Some(o.raw));
            keep(info.add(48), &has, &OURS, a)?;
            (info.add(32) as *mut u32).write(0);
            let ret = call(o.instance.need("vkCreateDevice")?, &[v[0], v[1], 0, v[3]]);
            if ret as i32 != 0 {
                eprintln!("[vulkan] vkCreateDevice: {}", ret as i32);
                return Ok(ret);
            }
            let to = v[3] as *mut u64;
            let raw = to.read();
            let queues = (info.add(24) as *const *const u8).read();
            let family = (queues.add(20) as *const u32).read();
            let mut queue = 0u64;
            call(o.instance.need("vkGetDeviceQueue")?, &[raw, family as u64, 0, &mut queue as *mut u64 as u64]);
            let more = More::Device(Arc::new(Device { raw, physical: o.raw, queues: Mutex::new(()), queue, family, known: Default::default() }));
            to.write(self.add(Object { kind: kind("VkDevice"), raw, instance: o.instance.clone(), device: 0, pool: 0, more }));
            Ok(ret)
        }
    }

    unsafe fn allocate(&self, o: &Object, n: u64, v: &[u64], a: &mut Arena) -> Result<u64, String> {
        unsafe {
            let (info, to) = (v[1] as *mut u8, v[3] as *mut u64);
            unchain(info as *mut u32, &[IMPORT_COLOR]);
            let (size, ty) = ((info.add(16) as *const u64).read(), (info.add(24) as *const u32).read());
            let d = self.device(o)?;
            let mut more = More::None;
            if visible(o, d.physical, ty)? {
                // (Whole blocks of Windows' own, which every card takes.)
                let whole = size.max(1).div_ceil(0x1_0000).checked_mul(0x1_0000).ok_or("too much memory")?;
                let p = VirtualAlloc(std::ptr::null_mut(), whole as usize, 0x3000, 0x04);
                if p.is_null() {
                    return Ok(-1i32 as u32 as u64);
                }
                more = More::Memory(Arc::new(Seen { host: p as usize, size: size.max(1).div_ceil(4096) * 4096, gpa: Mutex::new(None) }));
                let next = (info as *const u64).add(1).read();
                let import = a.put([IMPORT_HOST as u64, next, HOST_MEMORY as u64, p as u64])?;
                (info as *mut u64).add(1).write(import as u64);
                (info.add(16) as *mut u64).write(whole);
            }
            let ret = call(o.instance.need("vkAllocateMemory")?, &[v[0], v[1], 0, v[3]]);
            if ret as i32 != 0 {
                eprintln!("[vulkan] vkAllocateMemory of {size} bytes, type {ty}: {}", ret as i32);
                return Ok(ret);
            }
            to.write(self.add(Object { kind: kind("VkDeviceMemory"), raw: to.read(), instance: o.instance.clone(), device: n, pool: 0, more }));
            Ok(ret)
        }
    }

    /// Put memory where the app has kept a place for it.
    unsafe fn map(&self, which: u64, to: *mut u64) -> u64 {
        const NO: u64 = -5i32 as u32 as u64;
        let (Some(Object { more: More::Memory(m), .. }), Some(area), false) = (self.get(which), AREA.get(), to.is_null()) else { return NO };
        let gpa = unsafe { to.read() };
        let inside = gpa % 4096 == 0 && gpa >= area.gpa && gpa.checked_add(m.size).is_some_and(|e| e <= area.gpa + area.size);
        let mut at = m.gpa.lock().unwrap();
        if !inside || at.is_some() {
            return NO;
        }
        // SAFETY: it stays until `Seen` is dropped, which takes it out.
        if let Err(e) = unsafe { area.mapper.map(m.host as *mut u8, gpa, m.size) } {
            eprintln!("[vulkan] {e}");
            return NO;
        }
        *at = Some(gpa);
        unsafe { to.write(m.host as u64 & 0xfff) };
        0
    }

    unsafe fn create_image(&self, o: &Object, n: u64, v: &[u64], a: &mut Arena) -> Result<u64, String> {
        unsafe {
            let (info, to) = (v[1] as *mut u8, v[3] as *mut u64);
            let w = |at: usize| (info.add(at) as *const u32).read();
            let native = chained((info as *const *mut u32).add(1).read(), NATIVE_BUFFER).map(|p| (p as *const *const u32).add(2).read());
            unchain(info as *mut u32, &[NATIVE_BUFFER, SWAPCHAIN_IMAGE]);
            let native = native.filter(|p| !p.is_null()).map(|p| p.read());
            if native.is_some() {
                // (It is copied out.)
                (info.add(56) as *mut u32).write(w(56) | 1);
            }
            let ret = call(o.instance.need("vkCreateImage")?, &[v[0], v[1], 0, v[3]]);
            if ret as i32 != 0 {
                eprintln!("[vulkan] vkCreateImage: {}", ret as i32);
                return Ok(ret);
            }
            let raw = to.read();
            let mut more = More::None;
            if let Some(buffer) = native {
                let need = a.take(24)?;
                call(o.instance.need("vkGetImageMemoryRequirements")?, &[v[0], raw, need as u64]);
                let (size, types) = ((need as *const u64).read(), (need.add(16) as *const u32).read());
                let d = self.device(o)?;
                let ty = memory_type(o, d.physical, types, 1)?;
                let mut memory = 0u64;
                let get = [5u64, 0, size, ty as u64];
                let ok = call(o.instance.need("vkAllocateMemory")?, &[v[0], get.as_ptr() as u64, 0, &mut memory as *mut u64 as u64]) as i32;
                if ok != 0 || call(o.instance.need("vkBindImageMemory")?, &[v[0], raw, memory, 0]) as i32 != 0 {
                    return Err("no memory for a picture of the screen".into());
                }
                more = More::Image(Arc::new(Shown { buffer, width: w(28), height: w(32), format: w(24), memory, copy: Mutex::new(None) }));
            }
            to.write(self.add(Object { kind: kind("VkImage"), raw, instance: o.instance.clone(), device: n, pool: 0, more }));
            Ok(ret)
        }
    }

    unsafe fn destroy_image(&self, which: u64, o: &Object) -> Result<(), String> {
        let Some(i) = self.get(which).filter(|i| i.kind == kind("VkImage")) else { return Ok(()) };
        let d = self.device(o)?;
        self.all.lock().unwrap().1.remove(&which);
        unsafe {
            call(o.instance.need("vkDestroyImage")?, &[d.raw, i.raw, 0]);
            if let More::Image(s) = &i.more {
                release_shown(&i, &d, s);
            }
        }
        Ok(())
    }

    /// The picture is the app's again: say so to what waits for it. (The
    /// guest has waited for the screen itself.)
    unsafe fn acquire(&self, o: &Object, semaphore: u64, fence: u64) -> Result<i32, String> {
        let d = self.device(o)?;
        let _one = d.queues.lock().unwrap();
        // VkSubmitInfo
        let s = [4u64, 0, 0, 0, 0, 0, 0, (semaphore != 0) as u64, &semaphore as *const u64 as u64];
        Ok(unsafe { call(o.instance.need("vkQueueSubmit")?, &[d.queue, 1, s.as_ptr() as u64, fence]) } as i32)
    }

    /// The app has drawn a picture: copy it to the screen's buffer.
    unsafe fn show(&self, o: &Object, v: &[u64], which: u64) -> Result<i32, String> {
        let Some(Object { raw: image, more: More::Image(s), .. }) = self.get(which) else { return Err("not a picture of the screen".into()) };
        let d = self.device(o)?;
        let f = |name| o.instance.need(name);
        let (w, h) = (s.width as usize, s.height as usize);
        let mut copy = s.copy.lock().unwrap();
        unsafe {
            if copy.is_none() {
                *copy = Some(prepare(o, &d, &s, image)?);
            }
            let [_, memory, mapped, _, commands, fence] = copy.unwrap();
            let stages = vec![0x1_0000u32; v[1] as usize];
            // VkSubmitInfo: the app's semaphores, then the copy.
            let waits = if v[2] == 0 { 0 } else { v[1] };
            let submit = [4u64, 0, waits, v[2], stages.as_ptr() as u64, 1, &commands as *const u64 as u64, 0, 0];
            let ret = {
                let _one = d.queues.lock().unwrap();
                call(f("vkQueueSubmit")?, &[v[0], 1, submit.as_ptr() as u64, fence]) as i32
            };
            if ret != 0 {
                return Ok(ret);
            }
            let list = &fence as *const u64 as u64;
            if call(f("vkWaitForFences")?, &[d.raw, 1, list, 1, 5_000_000_000]) as i32 != 0 {
                return Ok(LOST);
            }
            call(f("vkResetFences")?, &[d.raw, 1, list]);
            let range = [6u64, 0, memory, 0, u64::MAX]; // VkMappedMemoryRange
            call(f("vkInvalidateMappedMemoryRanges")?, &[d.raw, 1, range.as_ptr() as u64]);
            let mut pixels = std::slice::from_raw_parts(mapped as *const u8, w * h * 4).to_vec();
            if matches!(s.format, 44 | 50) {
                pixels.chunks_exact_mut(4).for_each(|p| p.swap(0, 2));
            }
            let mut posts = POSTS.lock().unwrap();
            // (Of the same buffer only the newest is of use.)
            posts.retain(|p| p.buffer != s.buffer);
            posts.push_back(Post { buffer: s.buffer, width: s.width, height: s.height, pixels });
            drop(posts);
            crate::hv::wake();
        }
        Ok(0)
    }

    /// The commands that an app has collected for this buffer.
    fn record(&self, buffer: &(u64, Object), data: &[u8], a: &mut Arena) -> Result<(), String> {
        let mut at = 0;
        while data.len() - at >= 8 {
            let w = |i: usize| u32::from_le_bytes(data[i..i + 4].try_into().unwrap());
            let (op, size) = (w(at), w(at + 4) as usize);
            if size < 8 || size > data.len() - at {
                return Err(format!("a command of {size} bytes"));
            }
            let c = command(op).filter(|c| c.name.starts_with("vkCmd") || c.name.contains("CommandBuffer")).ok_or_else(|| format!("no command {op}"))?;
            let mut r = Reader { b: &data[at + 8..at + size], at: 0 };
            self.one(c, &mut r, a, Some(buffer), &mut Vec::new(), &mut || {}).map_err(|e| format!("{}: {e}", c.name))?;
            at += size;
        }
        Ok(())
    }

    unsafe fn update_with(&self, o: &Object, which: u64, v: &[u64], a: &mut Arena) -> Result<(), String> {
        let Some(Object { raw, more: More::Template(t), .. }) = self.get(which) else { return Err("no template".into()) };
        // Images, buffers, views: how many there are, how long each is,
        // and how many are taken already.
        let lists = [(v[3] as usize, v[9], 24), (v[4] as usize, v[10], 24), (v[5] as usize, v[11], 8)];
        let mut taken = [0usize; 3];
        let size = t.iter().map(|&(_, n, off, stride)| off.saturating_add(stride.saturating_mul(n as usize)).saturating_add(24)).max().unwrap_or(0);
        let data = a.take(size)?;
        for &(ty, n, off, stride) in t.iter() {
            let k = match ty {
                0..=3 | 10 => 0,
                6..=9 => 1,
                4 | 5 => 2,
                _ => return Err(format!("descriptors of type {ty}")),
            };
            let (count, list, w) = lists[k];
            for i in 0..n as usize {
                if taken[k] >= count || list == 0 {
                    return Err("too few descriptors".into());
                }
                unsafe { std::ptr::copy_nonoverlapping((list as *const u8).add(taken[k] * w), data.add(off + i * stride), w) };
                taken[k] += 1;
            }
        }
        unsafe { call(o.instance.need("vkUpdateDescriptorSetWithTemplate")?, &[v[0], v[1], raw, data as u64]) };
        Ok(())
    }

    /// Destroy what is left of a device, or of everything.
    fn close(&self, device: Option<u64>) {
        let gone: Vec<(u64, Object)> = {
            let mut all = self.all.lock().unwrap();
            let which: Vec<u64> = all.1.iter().filter(|(n, o)| device.is_none_or(|d| **n == d || o.device == d)).map(|(n, _)| *n).collect();
            which.iter().filter_map(|n| all.1.remove(n).map(|o| (*n, o))).collect()
        };
        let devices: HashMap<u64, Arc<Device>> = gone.iter().filter_map(|(n, o)| if let More::Device(d) = &o.more { Some((*n, d.clone())) } else { None }).collect();
        // SAFETY: each was created by this app and is not destroyed yet;
        // nothing uses them once their device is idle.
        unsafe {
            for (n, o) in gone.iter().filter(|x| devices.contains_key(&x.0)) {
                let _one = devices[n].queues.lock().unwrap();
                o.instance.get("vkDeviceWaitIdle").map(|f| call(f, &[o.raw]));
            }
            // The newest first: nothing is older than what it is made of.
            for (n, o) in gone.iter().rev() {
                let name = HANDLES[o.kind as usize];
                if let Some(d) = devices.get(&o.device) {
                    // (Pools take what is from them along.)
                    if o.pool != 0 || name == "VkQueue" {
                        continue;
                    }
                    let f = if name == "VkDeviceMemory" { "vkFreeMemory" } else { destroyer(name) };
                    o.instance.get(f).map(|f| call(f, &[d.raw, o.raw, 0]));
                    if let More::Image(s) = &o.more {
                        release_shown(o, d, s);
                    }
                } else if devices.contains_key(n) {
                    o.instance.get("vkDestroyDevice").map(|f| call(f, &[o.raw, 0]));
                } else if name == "VkInstance" {
                    o.instance.get("vkDestroyInstance").map(|f| call(f, &[o.raw, 0]));
                }
            }
        }
    }
}

impl Drop for Objects {
    /// The app has ended.
    fn drop(&mut self) {
        self.close(None);
    }
}

/// `vkDestroyX` for `VkX`.
fn destroyer(name: &str) -> &'static str {
    COMMANDS.iter().map(|c| c.name).find(|c| c.strip_prefix("vkDestroy") == name.strip_prefix("Vk")).unwrap_or("vkDestroy?")
}

unsafe fn luid(o: &Object, card: u64) -> Option<u64> {
    // VkPhysicalDeviceIDProperties, then VkPhysicalDeviceProperties2.
    let mut id = [0u64; 8];
    id[0] = 1_000_071_004;
    let mut p = [0u64; 128];
    (p[0], p[1]) = (1_000_059_001, id.as_mut_ptr() as u64);
    unsafe { call(o.instance.get("vkGetPhysicalDeviceProperties2")?, &[card, p.as_mut_ptr() as u64]) };
    let b = id.map(u64::to_le_bytes).concat();
    // (16 device, 16 driver, 8 LUID, mask, valid)
    (b[60] != 0).then(|| u64::from_le_bytes(b[48..56].try_into().unwrap()))
}

/// The names of all extensions, of a card or in general.
unsafe fn extensions(f: Call, card: Option<u64>) -> Vec<CString> {
    let ask = |n: *mut u32, to: *mut u8| unsafe {
        match card {
            Some(c) => call(f, &[c, 0, n as u64, to as u64]),
            None => call(f, &[0, n as u64, to as u64]),
        }
    };
    let mut n = 0u32;
    ask(&mut n, std::ptr::null_mut());
    // VkExtensionProperties: 256 bytes of name, 4 of version.
    let mut b = vec![0u8; n as usize * 260];
    ask(&mut n, b.as_mut_ptr());
    b.chunks_exact(260).take(n as usize).filter_map(|e| CStr::from_bytes_until_nul(e).ok()).map(CStr::to_owned).collect()
}

/// Of the names that `at` lists (count, then the list) keep those in `has`,
/// and add `more` that are.
unsafe fn keep(at: *mut u8, has: &[CString], more: &[&CStr], a: &mut Arena) -> Result<(), String> {
    unsafe {
        let (n, list) = ((at as *const u32).read() as usize, (at.add(8) as *const *const *const c_char).read());
        let mut names: Vec<&CStr> = (0..n).map(|i| CStr::from_ptr(list.add(i).read())).collect();
        names.extend(more);
        names.retain(|n| has.iter().any(|h| h.as_c_str() == *n));
        names.sort();
        names.dedup();
        let to = a.take(8 * names.len())? as *mut *const c_char;
        for (i, n) in names.iter().enumerate() {
            // (`more` and the app's own live longer than the call.)
            to.add(i).write(n.as_ptr());
        }
        (at as *mut u32).write(names.len() as u32);
        (at.add(8) as *mut *mut *const c_char).write(to);
    }
    Ok(())
}

/// Memory of a separate card that the PC sees too can't be given to the
/// guest: tell of it as the card's own only.
unsafe fn honest_memory(o: &Object, card: u64, p: *mut u32) -> Result<(), String> {
    unsafe {
        let props = std::slice::from_raw_parts_mut(p, 65);
        let own = discrete(o, card)?;
        for t in 0..props[0].min(32) as usize {
            let flags = &mut props[1 + 2 * t];
            if own && *flags & 3 == 3 {
                *flags = 1;
            }
        }
    }
    Ok(())
}

unsafe fn discrete(o: &Object, card: u64) -> Result<bool, String> {
    let mut p = [0u32; 256];
    unsafe { call(o.instance.need("vkGetPhysicalDeviceProperties")?, &[card, p.as_mut_ptr() as u64]) };
    Ok(p[4] == 2)
}

unsafe fn types(o: &Object, card: u64) -> Result<Vec<u32>, String> {
    let mut p = [0u32; 130];
    unsafe {
        call(o.instance.need("vkGetPhysicalDeviceMemoryProperties")?, &[card, p.as_mut_ptr() as u64]);
        honest_memory(o, card, p.as_mut_ptr())?;
    }
    Ok((0..p[0].min(32) as usize).map(|t| p[1 + 2 * t]).collect())
}

unsafe fn visible(o: &Object, card: u64, ty: u32) -> Result<bool, String> {
    let t = unsafe { types(o, card)? };
    Ok(t.get(ty as usize).ok_or("no such kind of memory")? & 2 != 0)
}

/// A kind of memory out of `of` with `flags`, or else any of them.
unsafe fn memory_type(o: &Object, card: u64, of: u32, flags: u32) -> Result<u32, String> {
    let t = unsafe { types(o, card)? };
    let fits = |f: u32| (0..t.len()).find(|i| of >> i & 1 != 0 && t[*i] & f == f).map(|i| i as u32);
    fits(flags).or(fits(0)).ok_or_else(|| "no memory fits".into())
}

/// What [`Objects::show`] needs for a picture: see [`Shown::copy`].
unsafe fn prepare(o: &Object, d: &Device, s: &Shown, image: u64) -> Result<[u64; 6], String> {
    let f = |name| o.instance.need(name);
    let ok = |what: &str, r: u64| if r as i32 == 0 { Ok(()) } else { Err(format!("{what}: {}", r as i32)) };
    if !matches!(s.format, 37 | 43 | 44 | 50) {
        return Err(format!("a picture in format {}", s.format));
    }
    let (mut buffer, mut memory, mut mapped, mut pool, mut commands, mut fence) = (0u64, 0u64, 0u64, 0u64, 0u64, 0u64);
    unsafe {
        let size = s.width as u64 * s.height as u64 * 4;
        let info = [12u64, 0, 0, size, 2, 0, 0]; // VkBufferCreateInfo: transfer to it
        ok("vkCreateBuffer", call(f("vkCreateBuffer")?, &[d.raw, info.as_ptr() as u64, 0, &mut buffer as *mut u64 as u64]))?;
        let mut need = [0u64; 3];
        call(f("vkGetBufferMemoryRequirements")?, &[d.raw, buffer, need.as_mut_ptr() as u64]);
        // (Cached, if there is any: it is read.)
        let all = types(o, d.physical)?;
        let kind = (0..all.len()).filter(|i| need[2] >> i & 1 != 0 && all[*i] & 2 != 0).max_by_key(|i| all[*i] & 8).ok_or("no memory to copy to")?;
        let get = [5u64, 0, need[0], kind as u64];
        ok("vkAllocateMemory", call(f("vkAllocateMemory")?, &[d.raw, get.as_ptr() as u64, 0, &mut memory as *mut u64 as u64]))?;
        ok("vkBindBufferMemory", call(f("vkBindBufferMemory")?, &[d.raw, buffer, memory, 0]))?;
        ok("vkMapMemory", call(f("vkMapMemory")?, &[d.raw, memory, 0, u64::MAX, 0, &mut mapped as *mut u64 as u64]))?;
        let info = [39u64, 0, (d.family as u64) << 32]; // VkCommandPoolCreateInfo
        ok("vkCreateCommandPool", call(f("vkCreateCommandPool")?, &[d.raw, info.as_ptr() as u64, 0, &mut pool as *mut u64 as u64]))?;
        let info = [40u64, 0, pool, 1 << 32]; // VkCommandBufferAllocateInfo
        ok("vkAllocateCommandBuffers", call(f("vkAllocateCommandBuffers")?, &[d.raw, info.as_ptr() as u64, &mut commands as *mut u64 as u64]))?;
        let info = [8u64, 0, 0];
        ok("vkCreateFence", call(f("vkCreateFence")?, &[d.raw, info.as_ptr() as u64, 0, &mut fence as *mut u64 as u64]))?;
        let info = [42u64, 0, 0, 0];
        ok("vkBeginCommandBuffer", call(f("vkBeginCommandBuffer")?, &[commands, info.as_ptr() as u64]))?;
        // VkImageMemoryBarrier, there and back.
        const SHOWN: u64 = 1_000_001_002;
        const SOURCE: u64 = 6;
        let none = u32::MAX as u64;
        let barrier = |from: u64, to: u64, was: u64, will: u64| [45u64, 0, was | will << 32, from | to << 32, none | none << 32, image, 1 | 0 << 32, 1, 1];
        let there = barrier(SHOWN, SOURCE, 0x8000, 0x800);
        let pipe = f("vkCmdPipelineBarrier")?;
        call(pipe, &[commands, 0x1_0000, 0x1000, 0, 0, 0, 0, 0, 1, there.as_ptr() as u64]);
        // VkBufferImageCopy
        let area = [0u64, 0, 1, 1 << 32, 0, (s.width as u64) << 32, s.height as u64 | 1 << 32];
        call(f("vkCmdCopyImageToBuffer")?, &[commands, image, SOURCE, buffer, 1, area.as_ptr() as u64]);
        let back = barrier(SOURCE, SHOWN, 0x800, 0x8000);
        call(pipe, &[commands, 0x1000, 0x1_0000, 0, 0, 0, 0, 0, 1, back.as_ptr() as u64]);
        ok("vkEndCommandBuffer", call(f("vkEndCommandBuffer")?, &[commands]))?;
    }
    Ok([buffer, memory, mapped, pool, commands, fence])
}

unsafe fn release_shown(o: &Object, d: &Device, s: &Shown) {
    let end = |name, what: u64| unsafe { o.instance.get(name).map(|f| call(f, &[d.raw, what, 0])) };
    if let Some([buffer, memory, _, pool, _, fence]) = s.copy.lock().unwrap().take() {
        end("vkDestroyFence", fence);
        end("vkDestroyCommandPool", pool);
        end("vkDestroyBuffer", buffer);
        end("vkFreeMemory", memory);
    }
    end("vkFreeMemory", s.memory);
}
