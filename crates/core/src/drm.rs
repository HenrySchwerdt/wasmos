//! A display card: /dev/dri with the interface of the virtio-gpu driver,
//! without 3D. One screen with a picture and a mouse pointer on top.
//!
//! Buffers are files without a name, so mapping them needs nothing special.
//! The host asks for what changed (`Card::update`); nothing exists before it
//! plugs the display in.

use crate::abi::*;
use crate::devices::Device;
use crate::file::{File, FileKind, FileRef};
use crate::frames::{pool, PAGE};
use crate::fs::{Inode, InodeRef};
use crate::kernel::{bump, mono_ns, Kernel, Res, Stop, Task};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::rc::{Rc, Weak};

/// Nanoseconds between two pictures
const FRAME: u64 = 16_666_667;
const MAX_SIZE: u32 = 8192;
const CURSOR_SIZE: u32 = 64;
const XRGB: u32 = u32::from_le_bytes(*b"XR24");
const ARGB: u32 = u32::from_le_bytes(*b"AR24");

// Objects that always exist. Properties have smaller numbers, all others
// larger ones.
const CRTC: u32 = 40;
const ENCODER: u32 = 41;
const CONNECTOR: u32 = 42;
/// The picture, and the mouse pointer after it
const PLANES: [u32; 2] = [43, 44];
const FIRST_ID: u32 = 50;

const CONNECTOR_PATH: &str = "devices/platform/virtio-mmio.0/virtio0/drm/card0";

// --- properties ----------------------------------------------------------------

const RANGE: u32 = 2;
const IMMUTABLE: u32 = 4;
const ENUM: u32 = 8;
const BLOB: u32 = 16;
const OBJECT: u32 = 1 << 6;
const SIGNED: u32 = 2 << 6;
const ATOMIC: u32 = 1 << 31;

struct Prop {
    name: &'static str,
    flags: u32,
    /// Range, or type of object
    values: &'static [u64],
    names: &'static [(u64, &'static str)],
}
macro_rules! props {
    ($($id:ident = $n:literal: $name:literal, $flags:expr, $values:expr, $names:expr;)*) => {
        $(const $id: u32 = $n;)*
        fn prop(id: u32) -> Option<&'static Prop> {
            match id {
                $($n => Some(&Prop { name: $name, flags: $flags, values: $values, names: $names }),)*
                _ => None,
            }
        }
    };
}
const ANY_SIGNED: &[u64] = &[i32::MIN as i64 as u64, i32::MAX as u64];
const ANY: &[u64] = &[0, u32::MAX as u64];
props! {
    EDID = 1: "EDID", BLOB | IMMUTABLE, &[], &[];
    DPMS = 2: "DPMS", ENUM, &[], &[(0, "On"), (1, "Standby"), (2, "Suspend"), (3, "Off")];
    LINK_STATUS = 3: "link-status", ENUM, &[], &[(0, "Good"), (1, "Bad")];
    NON_DESKTOP = 4: "non-desktop", RANGE | IMMUTABLE, &[0, 1], &[];
    CRTC_ID = 5: "CRTC_ID", OBJECT | ATOMIC, &[0xcccc_cccc], &[];
    ACTIVE = 6: "ACTIVE", RANGE | ATOMIC, &[0, 1], &[];
    MODE_ID = 7: "MODE_ID", BLOB | ATOMIC, &[], &[];
    TYPE = 8: "type", ENUM | IMMUTABLE, &[], &[(0, "Overlay"), (1, "Primary"), (2, "Cursor")];
    FB_ID = 9: "FB_ID", OBJECT | ATOMIC, &[0xfbfb_fbfb], &[];
    CRTC_X = 10: "CRTC_X", SIGNED | ATOMIC, ANY_SIGNED, &[];
    CRTC_Y = 11: "CRTC_Y", SIGNED | ATOMIC, ANY_SIGNED, &[];
    CRTC_W = 12: "CRTC_W", RANGE | ATOMIC, ANY, &[];
    CRTC_H = 13: "CRTC_H", RANGE | ATOMIC, ANY, &[];
    SRC_X = 14: "SRC_X", RANGE | ATOMIC, ANY, &[];
    SRC_Y = 15: "SRC_Y", RANGE | ATOMIC, ANY, &[];
    SRC_W = 16: "SRC_W", RANGE | ATOMIC, ANY, &[];
    SRC_H = 17: "SRC_H", RANGE | ATOMIC, ANY, &[];
    DAMAGE = 18: "FB_DAMAGE_CLIPS", BLOB | ATOMIC, &[], &[];
}
const OF_CONNECTOR: &[u32] = &[EDID, DPMS, LINK_STATUS, NON_DESKTOP, CRTC_ID];
const OF_CRTC: &[u32] = &[ACTIVE, MODE_ID];
const OF_PLANE: &[u32] = &[TYPE, FB_ID, CRTC_ID, CRTC_X, CRTC_Y, CRTC_W, CRTC_H, SRC_X, SRC_Y, SRC_W, SRC_H, DAMAGE];

fn props_of(object: u32) -> Option<&'static [u32]> {
    Some(match object {
        CONNECTOR => OF_CONNECTOR,
        CRTC => OF_CRTC,
        o if PLANES.contains(&o) => OF_PLANE,
        // Encoders and framebuffers have none.
        _ => return None,
    })
}

// --- state -----------------------------------------------------------------------

/// Memory for pixels
struct Buffer {
    mem: InodeRef,
    /// Where programs find it in the file of the card
    offset: u64,
}

struct Frame {
    id: u32,
    buffer: Rc<Buffer>,
    width: u32,
    height: u32,
    pitch: u32,
    offset: u32,
    format: u32,
}

/// What the host shows: left, top, right, bottom
type Rect = [i32; 4];
type Blob = Rc<(u32, Vec<u8>)>;

#[derive(Clone, Default)]
struct Plane {
    frame: Option<Rc<Frame>>,
    on: bool,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    /// Part of the frame: x, y, width, height in 1/65536 pixels
    src: [u32; 4],
}

#[derive(Clone, Default)]
struct State {
    active: bool,
    mode: Option<Blob>,
    /// The connector belongs to the CRTC.
    wired: bool,
    planes: [Plane; 2],
}

/// An event that a program gets with the next picture
struct Event {
    kind: u32,
    at: u64,
    user: u64,
    to: Weak<Inner>,
}

pub struct Card {
    /// Size that the host would like
    size: (u32, u32),
    next_id: u32,
    next_offset: u64,
    next_client: u32,
    /// Which open file may change the picture
    master: u32,
    opens: u32,
    buffers: Vec<Weak<Buffer>>,
    frames: BTreeMap<u32, Rc<Frame>>,
    blobs: BTreeMap<u32, Blob>,
    state: State,
    /// When the last change is on the screen
    busy: u64,
    events: Vec<Event>,

    /// What the host has not seen yet
    damage: Vec<Rect>,
    resized: bool,
    cursor_image: bool,
    cursor_moved: bool,
    out: Vec<u32>,
    update: Update,
}

/// Message to the host
#[repr(C)]
#[derive(Default, Clone, Copy)]
pub struct Update {
    /// 0: nothing new, 1: the screen has another size (0 by 0 if it is off),
    /// 2: pixels, 3: image of the mouse pointer (0 by 0: none), 4: its place
    pub kind: u32,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    /// RGBA without gaps
    pub data: usize,
}

static mut CARD: Option<Box<Card>> = None;

pub fn card() -> Option<&'static mut Card> {
    // SAFETY: only used with the lock.
    unsafe { (*core::ptr::addr_of_mut!(CARD)).as_deref_mut() }
}

/// An open file of the card
pub struct Client {
    pub node: InodeRef,
    inner: Rc<Inner>,
}

struct Inner {
    id: u32,
    /// Opened as /dev/dri/renderD*: no access to the screen
    render: bool,
    root: bool,
    was_master: Cell<bool>,
    handles: RefCell<BTreeMap<u32, Rc<Buffer>>>,
    frames: RefCell<Vec<u32>>,
    blobs: RefCell<Vec<u32>>,
    queue: RefCell<VecDeque<[u8; 32]>>,
    all_planes: Cell<bool>,
    atomic: Cell<bool>,
}

impl Drop for Client {
    fn drop(&mut self) {
        let Some(c) = card() else { return };
        let me = &self.inner;
        c.opens -= 1;
        if c.master == me.id {
            c.master = 0;
            // Its mouse pointer, if there is no framebuffer to remove
            if c.state.planes[1].frame.as_ref().is_some_and(|f| f.id == 0) {
                let mut s = c.state.clone();
                s.planes[1] = Plane::default();
                c.install(s, [None, Some(Vec::new())]);
            }
        }
        for id in me.frames.take() {
            c.remove_frame(id, true);
        }
        for id in me.blobs.take() {
            c.blobs.remove(&id);
        }
        if c.opens == 0 {
            c.out = Vec::new();
        }
        bump();
    }
}

// --- argument of an ioctl call ---------------------------------------------------

/// Structure with fields at byte offsets
struct Arg([u8; 128]);
impl Arg {
    fn get(&self, o: usize) -> u32 {
        u32::from_le_bytes(self.0[o..o + 4].try_into().unwrap())
    }
    fn get64(&self, o: usize) -> u64 {
        u64::from_le_bytes(self.0[o..o + 8].try_into().unwrap())
    }
    fn set(&mut self, o: usize, v: u32) {
        self.0[o..o + 4].copy_from_slice(&v.to_le_bytes());
    }
    fn set64(&mut self, o: usize, v: u64) {
        self.0[o..o + 8].copy_from_slice(&v.to_le_bytes());
    }
    /// Give a list to a program: a pointer at `ptr` and its length at `len`,
    /// which becomes the full length.
    fn list<const N: usize>(&mut self, t: &Task, ptr: usize, len: usize, items: impl IntoIterator<Item = [u8; N]>) -> Res<()> {
        let (to, room) = (self.get64(ptr), self.get(len));
        let mut n = 0;
        for i in items {
            if n < room && to != 0 {
                t.mm.get().write(to + n as u64 * N as u64, &i)?;
            }
            n += 1;
        }
        self.set(len, n);
        Ok(())
    }
    /// The same for a text.
    fn text(&mut self, t: &Task, len: usize, text: &str) -> Res<()> {
        let (room, to) = (self.get64(len) as usize, self.get64(len + 8));
        if to != 0 {
            t.mm.get().write(to, &text.as_bytes()[..text.len().min(room)])?;
        }
        self.set64(len, text.len() as u64);
        Ok(())
    }
}

/// struct drm_mode_modeinfo for 60 pictures per second
fn mode(w: u32, h: u32, preferred: bool) -> [u8; 68] {
    let mut b = [0u8; 68];
    let (total_w, total_h) = (w + 160, h + 30);
    b[..4].copy_from_slice(&((total_w as u64 * total_h as u64 * 60 / 1000) as u32).to_le_bytes());
    for (i, v) in [w, w + 48, w + 80, total_w, 0, h, h + 3, h + 8, total_h, 0].iter().enumerate() {
        b[4 + i * 2..6 + i * 2].copy_from_slice(&(*v as u16).to_le_bytes());
    }
    b[24..28].copy_from_slice(&60u32.to_le_bytes());
    // Sync: positive, negative
    b[28..32].copy_from_slice(&9u32.to_le_bytes());
    // DRIVER, and PREFERRED
    b[32..36].copy_from_slice(&(0x40 | if preferred { 8u32 } else { 0 }).to_le_bytes());
    let name = format!("{w}x{h}");
    b[36..36 + name.len()].copy_from_slice(name.as_bytes());
    b
}
fn mode_size(m: &[u8]) -> (u32, u32) {
    let v = |o| u16::from_le_bytes([m[o], m[o + 1]]) as u32;
    (v(4), v(14))
}

const COMMON: [(u32, u32); 8] = [(640, 480), (800, 600), (1024, 768), (1280, 720), (1280, 800), (1440, 900), (1600, 900), (1920, 1080)];

impl State {
    fn size(&self) -> (u32, u32) {
        match &self.mode {
            Some(m) if self.active => mode_size(&m.1),
            _ => (0, 0),
        }
    }
    /// Is this something that the card can show?
    fn check(&self) -> Result<(), i32> {
        if self.active && self.mode.is_none() || self.wired != self.mode.is_some() {
            return Err(EINVAL);
        }
        for (i, p) in self.planes.iter().enumerate() {
            let Some(f) = &p.frame else {
                if p.on {
                    return Err(EINVAL);
                }
                continue;
            };
            let [x, y, w, h] = p.src.map(|v| v >> 16);
            if !p.on || w != p.w || h != p.h {
                return Err(EINVAL);
            }
            if x as u64 + w as u64 > f.width as u64 || y as u64 + h as u64 > f.height as u64 {
                return Err(ENOSPC);
            }
            // The picture fills the screen; only the pointer moves.
            let ok = if i == 0 { !self.active || (p.x, p.y) == (0, 0) && (w, h) == self.size() } else { w <= CURSOR_SIZE && h <= CURSOR_SIZE && f.format == ARGB };
            if !ok {
                return Err(EINVAL);
            }
        }
        Ok(())
    }
    fn set_frame(&mut self, plane: usize, f: &Rc<Frame>, x: i32, y: i32, src: [u32; 4]) {
        self.planes[plane] = Plane { frame: Some(f.clone()), on: true, x, y, w: src[2], h: src[3], src: src.map(|v| v << 16) };
    }
}

// --- card ------------------------------------------------------------------------

impl Card {
    fn id(&mut self) -> u32 {
        self.next_id += 1;
        self.next_id
    }
    fn add_blob(&mut self, d: Vec<u8>) -> Blob {
        let id = self.id();
        let b = Rc::new((id, d));
        self.blobs.insert(id, b.clone());
        b
    }

    fn create(&mut self, size: u64) -> Rc<Buffer> {
        let mem = Inode::file(0o600);
        mem.size.set(size);
        let b = Rc::new(Buffer { mem, offset: self.next_offset });
        self.next_offset += size + PAGE as u64;
        self.buffers.retain(|b| b.strong_count() > 0);
        self.buffers.push(Rc::downgrade(&b));
        b
    }
    fn find(&self, hit: impl Fn(&Buffer) -> bool) -> Option<Rc<Buffer>> {
        self.buffers.iter().filter_map(|b| b.upgrade()).find(|b| hit(b))
    }

    /// Forget a framebuffer. `hide` also takes it off the screen.
    fn remove_frame(&mut self, id: u32, hide: bool) -> bool {
        if self.frames.remove(&id).is_none() {
            return false;
        }
        let mut s = self.state.clone();
        let mut hit = false;
        for (i, p) in s.planes.iter_mut().enumerate() {
            if hide && p.frame.as_ref().is_some_and(|f| f.id == id) {
                *p = Plane::default();
                hit = true;
                if i == 0 {
                    (s.active, s.wired, s.mode) = (false, false, None);
                }
            }
        }
        if hit {
            self.install(s, [Some(Vec::new()), Some(Vec::new())]);
        }
        true
    }

    /// Show a state that passed `check`. `damage`: for planes with a new frame
    /// the parts that changed; an empty list means everything.
    fn install(&mut self, s: State, damage: [Option<Vec<Rect>>; 2]) {
        let (old, new) = (self.state.size(), s.size());
        let [picture, pointer] = damage;
        let (a, b) = (&self.state.planes[1], &s.planes[1]);
        self.cursor_moved |= (a.x, a.y) != (b.x, b.y);
        self.cursor_image |= pointer.is_some() || a.frame.is_some() != b.frame.is_some() || a.src != b.src;
        let moved = self.state.planes[0].src != s.planes[0].src;
        self.state = s;
        if old != new {
            self.resized = true;
            self.cursor_image = true;
            self.cursor_moved = true;
        }
        if let Some(d) = picture {
            let x = (self.state.planes[0].src[0] >> 16) as i32;
            let y = (self.state.planes[0].src[1] >> 16) as i32;
            if d.is_empty() || old != new || moved {
                self.damage = vec![[0, 0, new.0 as i32, new.1 as i32]];
            } else {
                for r in d {
                    self.add_damage([r[0] - x, r[1] - y, r[2] - x, r[3] - y]);
                }
            }
        }
    }

    fn add_damage(&mut self, r: Rect) {
        let (w, h) = self.state.size();
        let r = [r[0].max(0), r[1].max(0), r[2].min(w as i32), r[3].min(h as i32)];
        if r[0] >= r[2] || r[1] >= r[3] {
            return;
        }
        let join = |a: &Rect, b: &Rect| [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])];
        let area = |r: &Rect| (r[2] - r[0]) as i64 * (r[3] - r[1]) as i64;
        // Join parts if that adds little.
        let full = self.damage.len() >= 16;
        match self.damage.iter_mut().find(|d| full || area(&join(d, &r)) <= area(d) + area(&r)) {
            Some(d) => *d = join(d, &r),
            None => self.damage.push(r),
        }
    }

    /// Time of the next picture
    fn next_frame(&self) -> u64 {
        (mono_ns() / FRAME + 1) * FRAME
    }
    /// A change that is visible with the next picture
    fn flip(&mut self, event: Option<(u64, &Client)>) {
        self.busy = self.next_frame();
        if let Some((user, c)) = event {
            self.events.push(Event { kind: 2, at: self.busy, user, to: Rc::downgrade(&c.inner) });
        }
    }
    fn is_busy(&self) -> bool {
        self.busy > mono_ns()
    }

    /// When something happens next
    pub fn deadline(&self) -> Option<u64> {
        let busy = Some(self.busy).filter(|b| *b != 0);
        self.events.iter().map(|e| e.at).chain(busy).min()
    }

    /// Deliver events that are due.
    pub fn tick(&mut self, now: u64) {
        if self.deadline().is_none_or(|d| d > now) {
            return;
        }
        if self.busy <= now {
            self.busy = 0;
        }
        self.events.retain(|e| {
            if e.at > now {
                return true;
            }
            if let Some(c) = e.to.upgrade() {
                let mut b = Arg([0; 128]);
                b.set(0, e.kind);
                b.set(4, 32);
                b.set64(8, e.user);
                if e.kind == 3 {
                    b.set64(16, e.at);
                    b.set64(24, e.at / FRAME);
                } else {
                    b.set(16, (e.at / 1_000_000_000) as u32);
                    b.set(20, (e.at % 1_000_000_000 / 1000) as u32);
                    b.set(24, (e.at / FRAME) as u32);
                    b.set(28, CRTC);
                }
                c.queue.borrow_mut().push_back(b.0[..32].try_into().unwrap());
            }
            false
        });
        bump();
    }

    // --- host side -----------------------------------------------------------------

    /// Show everything again, for a host that was not there before.
    pub fn refresh(&mut self) {
        let (w, h) = self.state.size();
        self.damage = vec![[0, 0, w as i32, h as i32]];
        (self.resized, self.cursor_image, self.cursor_moved) = (true, true, true);
    }

    /// What is new for the host. Call it until `kind` is 0.
    pub fn update(&mut self) -> &Update {
        self.update = self.next_update();
        &self.update
    }

    fn next_update(&mut self) -> Update {
        let (width, height) = self.state.size();
        if core::mem::take(&mut self.resized) {
            return Update { kind: 1, width, height, ..Update::default() };
        }
        while let Some(r) = self.damage.pop() {
            let Some(f) = self.state.planes[0].frame.clone() else { continue };
            let (w, mut h) = ((r[2] - r[0]) as u32, (r[3] - r[1]) as u32);
            if r[0] >= r[2] || r[1] >= r[3] || !self.state.active {
                continue;
            }
            // In parts, so that this needs little memory.
            let rows = (65536 / w).max(1);
            if h > rows {
                self.damage.push([r[0], r[1] + rows as i32, r[2], r[3]]);
                h = rows;
            }
            let [x, y, ..] = self.state.planes[0].src.map(|v| v >> 16);
            self.copy(&f, x + r[0] as u32, y + r[1] as u32, w, h, false);
            return Update { kind: 2, x: r[0], y: r[1], width: w, height: h, data: self.out.as_ptr() as usize };
        }
        let p = self.state.planes[1].clone();
        if core::mem::take(&mut self.cursor_image) {
            let Some(f) = p.frame.filter(|_| self.state.active) else { return Update { kind: 3, ..Update::default() } };
            let [x, y, w, h] = p.src.map(|v| v >> 16);
            self.copy(&f, x, y, w, h, true);
            return Update { kind: 3, x: p.x, y: p.y, width: w, height: h, data: self.out.as_ptr() as usize };
        }
        if core::mem::take(&mut self.cursor_moved) {
            return Update { kind: 4, x: p.x, y: p.y, ..Update::default() };
        }
        Update::default()
    }

    /// Copy a part of a frame to `out` in the order of a canvas.
    fn copy(&mut self, f: &Frame, x: u32, y: u32, w: u32, h: u32, alpha: bool) {
        self.out.clear();
        for row in y..y + h {
            let mut at = f.offset as u64 + row as u64 * f.pitch as u64 + x as u64 * 4;
            let end = at + w as u64 * 4;
            while at < end {
                let o = at as usize % PAGE;
                let n = ((end - at) as usize).min(PAGE - o);
                match f.buffer.mem.page_for_read((at / PAGE as u64) as usize) {
                    Ok(p) => {
                        let s = &pool().slice(p)[o..o + n];
                        let pixels = s.chunks_exact(4).map(|p| u32::from_le_bytes(p.try_into().unwrap()));
                        // Blue and red change places.
                        let turned = pixels.map(|v| v & 0xff00_ff00 | v >> 16 & 0xff | (v & 0xff) << 16);
                        if alpha { self.out.extend(turned.map(straight)) } else { self.out.extend(turned.map(|v| v | 0xff00_0000)) }
                    }
                    Err(_) => self.out.resize(self.out.len() + n / 4, 0),
                }
                at += n as u64;
            }
        }
    }
}

/// Colors that were multiplied with the alpha value, back to normal
fn straight(v: u32) -> u32 {
    let a = v >> 24;
    if a == 0 || a == 255 {
        return v;
    }
    let c = |s: u32| ((v >> s & 255) * 255 / a).min(255) << s;
    a << 24 | c(16) | c(8) | c(0)
}

// --- plugging in -----------------------------------------------------------------

pub fn plug(k: &mut Kernel) {
    // SAFETY: as in `card`
    unsafe {
        CARD = Some(Box::new(Card {
            size: (0, 0),
            next_id: FIRST_ID,
            next_offset: 1 << 32,
            next_client: 0,
            master: 0,
            opens: 0,
            buffers: Vec::new(),
            frames: BTreeMap::new(),
            blobs: BTreeMap::new(),
            state: State::default(),
            busy: 0,
            events: Vec::new(),
            damage: Vec::new(),
            resized: false,
            cursor_image: false,
            cursor_moved: false,
            out: Vec::new(),
            update: Update::default(),
        }))
    };
    let platform = "devices/platform/virtio-mmio.0";
    let none = Device { path: platform, subsystem: "bus/platform", node: None, uevent: "DRIVER=virtio-mmio\nMODALIAS=platform:virtio-mmio\n", files: &[], properties: &[], tags: &[] };
    k.add_device(&none);
    let virtio = &format!("{platform}/virtio0");
    let ids = [("vendor", "0x554d4551\n"), ("device", "0x0010\n")];
    k.add_device(&Device { path: virtio, subsystem: "bus/virtio", uevent: "DRIVER=virtio_gpu\nMODALIAS=virtio:d00000010v554D4551\n", files: &ids, ..none });
    k.put_file(b"/sys/class/drm/version", b"drm 1.1.0 20060810\n", 0o444);
    for (name, minor, mode, tags) in [("card0", 0, 0o660, &["seat", "master-of-seat", "uaccess"][..]), ("renderD128", 128, 0o666, &["uaccess"])] {
        let path = format!("{virtio}/drm/{name}");
        k.add_device(&Device { path: &path, subsystem: "class/drm", node: Some((&format!("dri/{name}"), 226, minor, mode)), uevent: "DEVTYPE=drm_minor\n", files: &[], properties: &["ID_PATH=platform-virtio-mmio.0", "ID_PATH_TAG=platform-virtio-mmio_0"], tags });
        for (from, to) in [(format!("/sys/{path}/device"), "../../../virtio0"), (format!("/sys/{virtio}/driver"), "../../../../bus/virtio/drivers/virtio_gpu")] {
            if let Some((d, n)) = crate::fs::parent_of(&k.root, from.as_bytes()) {
                let _ = d.link(n, &Inode::symlink(to.as_bytes()));
            }
        }
    }
    k.put_file(b"/sys/bus/virtio/drivers/virtio_gpu/uevent", b"", 0o200);
}

pub fn resize(k: &mut Kernel, width: u32, height: u32) {
    let Some(c) = card() else { return };
    let new = (width.clamp(320, MAX_SIZE), height.clamp(200, MAX_SIZE));
    if c.size == new {
        return;
    }
    let first = c.size.0 == 0;
    c.size = new;
    let modes: String = c.modes().iter().map(|m| format!("{}x{}\n", m.0, m.1)).collect();
    let path = &format!("{CONNECTOR_PATH}/card0-Virtual-1");
    k.add_device(&Device { path, subsystem: "class/drm", node: None, uevent: "DEVTYPE=drm_connector\n", files: &[("status", "connected\n"), ("enabled", "enabled\n"), ("dpms", "On\n"), ("modes", &modes), ("connector_id", &format!("{CONNECTOR}\n"))], properties: &[], tags: &[] });
    if !first {
        k.device_changed(CONNECTOR_PATH, "drm", &format!("HOTPLUG=1\nCONNECTOR={CONNECTOR}\n"));
    }
}

impl Card {
    /// Sizes that programs can choose from, the wanted one first
    fn modes(&self) -> Vec<(u32, u32)> {
        let rest = COMMON.iter().rev().copied().filter(|m| *m != self.size);
        [self.size].into_iter().chain(rest).collect()
    }
}

// --- programs ----------------------------------------------------------------------

impl Client {
    pub fn open(node: &InodeRef, minor: u32, root: bool) -> Result<Client, i32> {
        let c = card().filter(|_| minor == 0 || minor == 128).ok_or(ENXIO)?;
        c.next_client += 1;
        c.opens += 1;
        let (id, render) = (c.next_client, minor == 128);
        let master = !render && c.master == 0;
        if master {
            c.master = id;
        }
        let inner = Inner {
            id,
            render,
            root,
            was_master: Cell::new(master),
            handles: Default::default(),
            frames: Default::default(),
            blobs: Default::default(),
            queue: Default::default(),
            all_planes: Cell::new(false),
            atomic: Cell::new(false),
        };
        Ok(Client { node: node.clone(), inner: Rc::new(inner) })
    }

    pub fn poll(&self) -> u32 {
        if self.inner.queue.borrow().is_empty() { 0 } else { POLLIN }
    }

    /// Only whole events
    pub fn read(&self, max: usize) -> Result<Vec<u8>, i32> {
        let mut q = self.inner.queue.borrow_mut();
        if q.is_empty() {
            return Err(EAGAIN);
        }
        let n = q.len().min(max / 32);
        Ok(q.drain(..n).flatten().collect())
    }

    /// The memory behind a place in the file
    pub fn map(&self, offset: u64) -> Result<(InodeRef, u64), i32> {
        let b = card().and_then(|c| c.find(|b| offset >= b.offset && offset < b.offset + b.mem.size.get())).ok_or(EINVAL)?;
        if !self.inner.handles.borrow().values().any(|h| Rc::ptr_eq(h, &b)) {
            return Err(EACCES);
        }
        Ok((b.mem.clone(), offset - b.offset))
    }

    fn buffer(&self, handle: u32) -> Result<Rc<Buffer>, i32> {
        self.inner.handles.borrow().get(&handle).cloned().ok_or(ENOENT)
    }
    /// Number of a buffer in this file; a buffer never has two.
    fn handle(&self, b: &Rc<Buffer>) -> u32 {
        let mut h = self.inner.handles.borrow_mut();
        if let Some((i, _)) = h.iter().find(|(_, x)| Rc::ptr_eq(x, b)) {
            return *i;
        }
        let i = (1..).find(|i| !h.contains_key(i)).unwrap();
        h.insert(i, b.clone());
        i
    }

    fn frame(&self, c: &Card, id: u32) -> Result<Rc<Frame>, i32> {
        c.frames.get(&id).cloned().ok_or(ENOENT)
    }

    fn add_frame(&self, c: &mut Card, a: [u32; 4], handle: u32, offset: u32, format: u32) -> Result<u32, i32> {
        let [width, height, pitch, _] = a;
        let buffer = self.buffer(handle)?;
        let fits = offset as u64 + pitch as u64 * height as u64 <= buffer.mem.size.get();
        if format != XRGB && format != ARGB || width == 0 || height == 0 || width > MAX_SIZE || height > MAX_SIZE || (pitch as u64) < width as u64 * 4 || (pitch | offset) & 3 != 0 || !fits {
            return Err(EINVAL);
        }
        let id = c.id();
        c.frames.insert(id, Rc::new(Frame { id, buffer, width, height, pitch, offset, format }));
        self.inner.frames.borrow_mut().push(id);
        Ok(id)
    }

    /// Value of a property
    fn value(&self, c: &Card, object: u32, p: u32) -> u64 {
        let s = &c.state;
        if let Some(i) = PLANES.iter().position(|o| *o == object) {
            let v = &s.planes[i];
            return match p {
                TYPE => 1 + i as u64,
                FB_ID => v.frame.as_ref().map_or(0, |f| f.id as u64),
                CRTC_ID => if v.on { CRTC as u64 } else { 0 },
                CRTC_X => v.x as i64 as u64,
                CRTC_Y => v.y as i64 as u64,
                CRTC_W => v.w as u64,
                CRTC_H => v.h as u64,
                SRC_X..=SRC_H => v.src[(p - SRC_X) as usize] as u64,
                _ => 0,
            };
        }
        match p {
            DPMS => if s.active { 0 } else { 3 },
            CRTC_ID => if s.wired { CRTC as u64 } else { 0 },
            ACTIVE => s.active as u64,
            MODE_ID => s.mode.as_ref().map_or(0, |m| m.0 as u64),
            _ => 0,
        }
    }
    fn visible(&self, object: u32) -> impl Iterator<Item = u32> + '_ {
        let all = self.inner.atomic.get();
        props_of(object).unwrap_or_default().iter().copied().filter(move |p| all || prop(*p).unwrap().flags & ATOMIC == 0)
    }

    /// Change a property in a state that is not in use yet.
    fn change(&self, c: &Card, s: &mut State, damage: &mut [Option<Vec<Rect>>; 2], object: u32, p: u32, v: u64) -> Result<(), i32> {
        if !props_of(object).ok_or(ENOENT)?.contains(&p) {
            return Err(ENOENT);
        }
        let d = prop(p).unwrap();
        let bad = match d.flags & !ATOMIC {
            RANGE => v < d.values[0] || v > d.values[1],
            SIGNED => (v as i64) < d.values[0] as i64 || v as i64 > d.values[1] as i64,
            ENUM => !d.names.iter().any(|n| n.0 == v),
            f => f & IMMUTABLE != 0,
        };
        if bad {
            return Err(EINVAL);
        }
        let blob = |size: usize| match v {
            0 => Ok(None),
            _ => c.blobs.get(&(v as u32)).filter(|b| b.1.len() % size == 0 && !b.1.is_empty()).cloned().map(Some).ok_or(EINVAL),
        };
        let crtc = || match v as u32 {
            0 => Ok(false),
            CRTC => Ok(true),
            _ => Err(EINVAL),
        };
        if let Some(i) = PLANES.iter().position(|o| *o == object) {
            let n = &mut s.planes[i];
            match p {
                FB_ID => {
                    n.frame = if v == 0 { None } else { Some(c.frames.get(&(v as u32)).cloned().ok_or(EINVAL)?) };
                    damage[i].get_or_insert_default();
                }
                CRTC_ID => n.on = crtc()?,
                CRTC_X => n.x = v as i32,
                CRTC_Y => n.y = v as i32,
                CRTC_W => n.w = v as u32,
                CRTC_H => n.h = v as u32,
                DAMAGE => {
                    if let Some(b) = blob(16)? {
                        let rects = b.1.chunks(16).map(|r| core::array::from_fn(|i| i32::from_le_bytes(r[i * 4..i * 4 + 4].try_into().unwrap())));
                        damage[i].get_or_insert_default().extend(rects);
                    }
                }
                _ => n.src[(p - SRC_X) as usize] = v as u32,
            }
            return Ok(());
        }
        match p {
            CRTC_ID => s.wired = crtc()?,
            ACTIVE => s.active = v != 0,
            DPMS => s.active = v == 0 && s.mode.is_some(),
            MODE_ID => s.mode = blob(68)?.filter(|b| b.1.len() == 68),
            _ => {}
        }
        if let Some(m) = &s.mode {
            let (w, h) = mode_size(&m.1);
            if w == 0 || h == 0 || w > MAX_SIZE || h > MAX_SIZE {
                return Err(EINVAL);
            }
        }
        Ok(())
    }

    fn atomic(&self, t: &Task, c: &mut Card, a: &Arg) -> Res<()> {
        const EVENT: u32 = 1;
        const TEST: u32 = 0x100;
        const NONBLOCK: u32 = 0x200;
        const MODESET: u32 = 0x400;
        let (flags, n) = (a.get(0), a.get(4));
        if !self.inner.atomic.get() || flags & !(EVENT | TEST | NONBLOCK | MODESET) != 0 || flags & (EVENT | TEST) == EVENT | TEST || n > 64 {
            return Err(EINVAL.into());
        }
        let mm = t.mm.get();
        let [objects, counts, props, values] = [8, 16, 24, 32].map(|o| a.get64(o));
        let mut s = c.state.clone();
        let mut damage = [None, None];
        let mut k = 0;
        for i in 0..n as u64 {
            let object = mm.r32(objects + i * 4)?;
            for _ in 0..mm.r32(counts + i * 4)?.min(64) {
                let (p, v) = (mm.r32(props + k * 4)?, mm.r64(values + k * 8)?);
                self.change(c, &mut s, &mut damage, object, p, v)?;
                k += 1;
            }
        }
        s.check()?;
        let content = |s: &State| s.mode.as_ref().map(|m| m.1.clone());
        let modeset = (s.active, s.wired) != (c.state.active, c.state.wired) || content(&s) != content(&c.state);
        if modeset && flags & MODESET == 0 || flags & EVENT != 0 && !s.active && !c.state.active {
            return Err(EINVAL.into());
        }
        if flags & TEST != 0 {
            return Ok(());
        }
        if c.is_busy() {
            return Err(if flags & NONBLOCK != 0 { Stop::Err(EBUSY) } else { Stop::Block });
        }
        c.install(s, damage);
        c.flip((flags & EVENT != 0).then(|| (a.get64(48), self)));
        Ok(())
    }

    /// Change the state the old way, without events.
    fn replace(&self, c: &mut Card, s: State, damage: [Option<Vec<Rect>>; 2]) -> Res<()> {
        s.check()?;
        c.install(s, damage);
        Ok(())
    }

    fn cursor(&self, c: &mut Card, a: &Arg) -> Res<()> {
        let mut s = c.state.clone();
        let mut damage = [None, None];
        if a.get(4) != CRTC {
            return Err(ENOENT.into());
        }
        let p = &mut s.planes[1];
        if a.get(0) & 1 != 0 {
            let (w, h) = (a.get(16), a.get(20));
            let (x, y) = (p.x, p.y);
            damage[1] = Some(Vec::new());
            if a.get(24) == 0 {
                *p = Plane { x, y, ..Plane::default() };
            } else {
                let buffer = self.buffer(a.get(24))?;
                if w == 0 || h == 0 || w > CURSOR_SIZE || h > CURSOR_SIZE || (w * h * 4) as u64 > buffer.mem.size.get() {
                    return Err(EINVAL.into());
                }
                let f = Rc::new(Frame { id: 0, buffer, width: w, height: h, pitch: w * 4, offset: 0, format: ARGB });
                s.set_frame(1, &f, x, y, [0, 0, w, h]);
            }
        }
        if a.get(0) & 2 != 0 {
            (s.planes[1].x, s.planes[1].y) = (a.get(8) as i32, a.get(12) as i32);
        }
        self.replace(c, s, damage)
    }

    fn set_crtc(&self, t: &Task, c: &mut Card, a: &Arg) -> Res<()> {
        if a.get(12) != CRTC {
            return Err(ENOENT.into());
        }
        if c.is_busy() {
            return Err(Stop::Block);
        }
        let mut s = c.state.clone();
        if a.get(32) == 0 {
            s = State { planes: [Plane::default(), s.planes[1].clone()], ..State::default() };
        } else {
            let f = match a.get(16) {
                u32::MAX => s.planes[0].frame.clone().ok_or(EINVAL)?,
                id => self.frame(c, id)?,
            };
            if a.get(8) != 1 || t.mm.get().r32(a.get64(0))? != CONNECTOR {
                return Err(EINVAL.into());
            }
            let m = a.0[36..104].to_vec();
            let (w, h) = mode_size(&m);
            if s.mode.as_ref().is_none_or(|o| o.1 != m) {
                s.mode = Some(Rc::new((c.id(), m)));
            }
            (s.active, s.wired) = (true, true);
            s.set_frame(0, &f, 0, 0, [a.get(20), a.get(24), w, h]);
        }
        self.replace(c, s, [Some(Vec::new()), None])
    }

    pub fn ioctl(&self, t: &mut Task, cmd: u32, arg: u64) -> Res<i64> {
        let mm = t.mm.clone();
        let mm = mm.get();
        let c = card().unwrap();
        let (nr, size) = (cmd & 255, (cmd >> 16 & 0x3fff) as usize);
        if cmd >> 8 & 255 != 0x64 {
            return Err(ENOTTY.into());
        }
        let mut a = Arg([0; 128]);
        let size = size.min(128);
        if cmd >> 30 & 1 != 0 {
            mm.read(arg, &mut a.0[..size])?;
        }
        let me = &self.inner;
        // Of the calls about the screen, a render node only knows those for
        // buffers; who changes something must be the master.
        if me.render && !matches!(nr, 0 | 1 | 9 | 0xc | 0xd | 0x2d | 0x2e | 0x40..=0x9f) {
            return Err(EACCES.into());
        }
        if matches!(nr, 0x11 | 0xa2 | 0xa3 | 0xa5 | 0xab | 0xb0 | 0xb1 | 0xb7 | 0xba..=0xbc) && c.master != me.id {
            return Err(EACCES.into());
        }
        // Nobody waits for that many events.
        if matches!(nr, 0x3a | 0x3c) && c.events.len() >= 256 {
            return Err(ENOMEM.into());
        }
        let u32s = |v: &[u32]| -> Vec<[u8; 4]> { v.iter().map(|v| v.to_le_bytes()).collect() };
        match nr {
            // --- general
            0x00 => {
                a.set(0, 0);
                a.set(4, 1);
                a.set(8, 0);
                for (o, s) in [(16, "virtio_gpu"), (32, "0"), (48, "virtio GPU")] {
                    a.text(t, o, s)?;
                }
            }
            0x01 => a.text(t, 0, "virtio0")?,
            0x02 => a.set(0, me.id),
            0x07 | 0x11 => {}
            0x09 => {
                let b = me.handles.borrow_mut().remove(&a.get(0));
                b.ok_or(EINVAL)?;
            }
            // Names for everybody: the offset is one already.
            0x0a => {
                let b = self.buffer(a.get(0))?;
                a.set(4, (b.offset >> 12) as u32);
            }
            0x0b => {
                let b = c.find(|b| (b.offset >> 12) as u32 == a.get(0)).ok_or(ENOENT)?;
                a.set(4, self.handle(&b));
                a.set64(8, b.mem.size.get());
            }
            0x0c => {
                let v = match a.get64(0) {
                    // Dumb buffers, second CRTC number, depth, no shadow copy,
                    // PRIME, monotonic time
                    1 | 2 | 6 => 1,
                    3 => 24,
                    4 | 7 | 0x10 | 0x11 | 0x13..=0x15 => 0,
                    5 => 3,
                    8 | 9 => CURSOR_SIZE as u64,
                    0x12 => 1,
                    _ => return Err(EINVAL.into()),
                };
                a.set64(8, v);
            }
            0x0d => match (a.get64(0), a.get64(8)) {
                (1, 0 | 1) | (4, 0 | 1) => {}
                (2, v @ (0 | 1)) => me.all_planes.set(v == 1),
                (3, v @ 0..=2) => {
                    me.atomic.set(v != 0);
                    me.all_planes.set(v != 0);
                }
                _ => return Err(EINVAL.into()),
            },
            0x1e => {
                if c.master != me.id {
                    if c.master != 0 {
                        return Err(EBUSY.into());
                    }
                    if !me.root && !me.was_master.get() {
                        return Err(EACCES.into());
                    }
                    c.master = me.id;
                    me.was_master.set(true);
                }
            }
            0x1f => {
                if c.master != me.id {
                    return Err(EINVAL.into());
                }
                c.master = 0;
            }
            0x2d => {
                let b = self.buffer(a.get(0))?;
                let fl = a.get(4);
                let f = File::new(FileKind::Inode(b.mem.clone()), fl & O_ACCMODE, b"/dmabuf:");
                a.set(8, t.files.borrow_mut().add(f, 0, fl & O_CLOEXEC != 0)? as u32);
            }
            0x2e => {
                let f: FileRef = t.files.borrow().get(a.get(8) as i32)?;
                let b = f.inode().and_then(|i| c.find(|b| Rc::ptr_eq(&b.mem, i))).ok_or(EINVAL)?;
                a.set(0, self.handle(&b));
            }

            // --- time
            0x3a => {
                let (kind, n) = (a.get(0), a.get(4));
                let now = mono_ns() / FRAME;
                let wait = if kind & 1 != 0 { n } else { n.wrapping_sub(now as u32) };
                // Large numbers are in the past.
                let mut at = (now + if wait > 1 << 23 { 0 } else { wait as u64 }) * FRAME;
                if kind & 0x0400_0000 != 0 {
                    c.events.push(Event { kind: 1, at, user: a.get64(8), to: Rc::downgrade(me) });
                } else {
                    at = *t.deadline.get_or_insert(at);
                    if at > mono_ns() {
                        return Err(Stop::Block);
                    }
                }
                a.set(4, (at / FRAME) as u32);
                a.set64(8, at / 1_000_000_000);
                a.set64(16, at % 1_000_000_000 / 1000);
            }
            0x3b => {
                let n = mono_ns() / FRAME;
                a.set(4, c.state.active as u32);
                a.set64(8, n);
                a.set64(16, n * FRAME);
            }
            0x3c => {
                let now = mono_ns() / FRAME;
                let n = a.get64(8).saturating_add(if a.get(4) & 1 != 0 { now } else { 0 });
                let n = if a.get(4) & 2 != 0 { n.max(now + 1) } else { n };
                c.events.push(Event { kind: 3, at: n.max(now).saturating_mul(FRAME), user: a.get64(16), to: Rc::downgrade(me) });
                a.set64(8, n);
            }

            // --- virtio-gpu
            0x41 => a.set64(0, self.buffer(a.get(8))?.offset),
            0x43 => {
                let v = match a.get64(0) {
                    // 3D, shared memory and contexts are missing.
                    1 | 3..=8 => 0,
                    2 => 1,
                    _ => return Err(EINVAL.into()),
                };
                mm.w32(a.get64(8), v)?;
            }
            0x45 => {
                let b = self.buffer(a.get(0))?;
                a.set(4, a.get(0));
                a.set(8, b.mem.size.get() as u32);
                a.set(12, 0);
            }
            // The processor draws, so nobody has to wait for a buffer.
            0x46..=0x48 => drop(self.buffer(a.get(0))?),
            0x42 | 0x44 | 0x49..=0x4b => return Err(ENOSYS.into()),

            // --- screen
            0xa0 => {
                let frames = me.frames.borrow().clone();
                a.list(t, 0, 32, u32s(&frames))?;
                a.list(t, 8, 36, u32s(&[CRTC]))?;
                a.list(t, 16, 40, u32s(&[CONNECTOR]))?;
                a.list(t, 24, 44, u32s(&[ENCODER]))?;
                for (o, v) in [(48, 32), (52, MAX_SIZE), (56, 32), (60, MAX_SIZE)] {
                    a.set(o, v);
                }
            }
            0xa1 => {
                if a.get(12) != CRTC {
                    return Err(ENOENT.into());
                }
                let p = &c.state.planes[0];
                a.set(16, p.frame.as_ref().map_or(0, |f| f.id));
                a.set(20, p.src[0] >> 16);
                a.set(24, p.src[1] >> 16);
                a.set(28, 0);
                a.set(32, c.state.mode.is_some() as u32);
                if let Some(m) = &c.state.mode {
                    a.0[36..104].copy_from_slice(&m.1);
                }
            }
            0xa2 => self.set_crtc(t, c, &a)?,
            0xa3 | 0xbb => self.cursor(c, &a)?,
            0xa4 | 0xa5 => return Err(ENOSYS.into()),
            0xa6 => {
                if a.get(0) != ENCODER {
                    return Err(ENOENT.into());
                }
                // Virtual
                a.set(4, 5);
                a.set(8, if c.state.wired { CRTC } else { 0 });
                a.set(12, 1);
                a.set(16, 1);
            }
            0xa7 => {
                if a.get(48) != CONNECTOR {
                    return Err(ENOENT.into());
                }
                a.list(t, 0, 40, u32s(&[ENCODER]))?;
                let first = c.size;
                a.list(t, 8, 32, c.modes().into_iter().map(|m| mode(m.0, m.1, m == first)))?;
                let props: Vec<u32> = self.visible(CONNECTOR).collect();
                let room = a.get(36);
                a.list(t, 16, 36, u32s(&props))?;
                a.set(36, room);
                a.list(t, 24, 36, props.iter().map(|p| self.value(c, CONNECTOR, *p).to_le_bytes()))?;
                a.set(44, if c.state.wired { ENCODER } else { 0 });
                // Virtual, number 1, connected
                a.set(52, 15);
                a.set(56, 1);
                a.set(60, 1);
                // Its size in millimeters is unknown.
                a.set(64, 0);
                a.set(68, 0);
                a.set(72, 1);
            }
            0xaa => {
                let p = prop(a.get(16)).ok_or(ENOENT)?;
                a.set(20, p.flags);
                a.0[24..56].fill(0);
                a.0[24..24 + p.name.len()].copy_from_slice(p.name.as_bytes());
                let values = p.values.iter().copied().chain(p.names.iter().map(|n| n.0));
                a.list(t, 0, 56, values.map(u64::to_le_bytes))?;
                a.list(t, 8, 60, p.names.iter().map(|(v, name)| {
                    let mut b = [0u8; 40];
                    b[..8].copy_from_slice(&v.to_le_bytes());
                    b[8..8 + name.len()].copy_from_slice(name.as_bytes());
                    b
                }))?;
            }
            0xab | 0xba => {
                let (object, p) = (a.get(12), a.get(8));
                let mut s = c.state.clone();
                let mut damage = [None, None];
                if prop(p).is_some_and(|p| p.flags & ATOMIC != 0) {
                    return Err(EINVAL.into());
                }
                self.change(c, &mut s, &mut damage, object, p, a.get64(0))?;
                if s.active != c.state.active {
                    damage = [Some(Vec::new()), Some(Vec::new())];
                }
                self.replace(c, s, damage)?;
            }
            0xac => {
                let b = c.blobs.get(&a.get(0)).or(c.state.mode.as_ref().filter(|m| m.0 == a.get(0))).cloned().ok_or(ENOENT)?;
                if a.get(4) as usize == b.1.len() {
                    mm.write(a.get64(8), &b.1)?;
                }
                a.set(4, b.1.len() as u32);
            }
            0xad | 0xce => {
                let f = self.frame(c, a.get(0))?;
                let may = c.master == me.id || me.root;
                let handle = if may { self.handle(&f.buffer) } else { 0 };
                a.set(4, f.width);
                a.set(8, f.height);
                if nr == 0xad {
                    for (o, v) in [(12, f.pitch), (16, 32), (20, if f.format == ARGB { 32 } else { 24 }), (24, handle)] {
                        a.set(o, v);
                    }
                } else {
                    a.0[20..104].fill(0);
                    for (o, v) in [(12, f.format), (16, 0), (20, handle), (36, f.pitch), (52, f.offset)] {
                        a.set(o, v);
                    }
                }
            }
            0xae => {
                let format = match (a.get(16), a.get(20)) {
                    (32, 24) => XRGB,
                    (32, 32) => ARGB,
                    _ => return Err(EINVAL.into()),
                };
                a.set(0, self.add_frame(c, [a.get(4), a.get(8), a.get(12), 0], a.get(24), 0, format)?);
            }
            0xb8 => {
                // Interlaced pictures and modifiers are unknown here.
                if a.get(16) != 0 || a.get(24) != 0 {
                    return Err(EINVAL.into());
                }
                a.set(0, self.add_frame(c, [a.get(4), a.get(8), a.get(36), 0], a.get(20), a.get(52), a.get(12))?);
            }
            0xaf | 0xd0 => {
                let id = a.get(0);
                if !me.frames.borrow().contains(&id) {
                    return Err(ENOENT.into());
                }
                me.frames.borrow_mut().retain(|f| *f != id);
                c.remove_frame(id, nr == 0xaf);
            }
            0xb0 => {
                let f = self.frame(c, a.get(4))?;
                let flags = a.get(8);
                if a.get(0) != CRTC {
                    return Err(ENOENT.into());
                }
                if flags & !1 != 0 || a.get(12) != 0 {
                    return Err(EINVAL.into());
                }
                let mut s = c.state.clone();
                let Some(old) = s.planes[0].frame.clone().filter(|_| s.active) else { return Err(EBUSY.into()) };
                if old.format != f.format {
                    return Err(EINVAL.into());
                }
                if c.is_busy() {
                    return Err(EBUSY.into());
                }
                s.planes[0].frame = Some(f);
                self.replace(c, s, [Some(Vec::new()), None])?;
                c.flip((flags & 1 != 0).then(|| (a.get64(16), self)));
            }
            0xb1 => {
                let f = self.frame(c, a.get(0))?;
                let n = a.get(12).min(256) as u64;
                let shows = |p: &Plane| p.frame.as_ref().is_some_and(|x| Rc::ptr_eq(x, &f));
                if shows(&c.state.planes[0]) {
                    let mut rects = Vec::new();
                    for i in 0..n {
                        let v = mm.r64(a.get64(16) + i * 8)?;
                        rects.push(core::array::from_fn(|k| (v >> (k * 16) & 0xffff) as i32));
                    }
                    c.install(c.state.clone(), [Some(rects), None]);
                }
                if shows(&c.state.planes[1]) {
                    c.cursor_image = true;
                }
            }
            0xb2 => {
                let (h, w, bpp) = (a.get(0), a.get(4), a.get(8));
                if h == 0 || w == 0 || h > MAX_SIZE || w > MAX_SIZE || !matches!(bpp, 8 | 16 | 24 | 32) || a.get(12) != 0 {
                    return Err(EINVAL.into());
                }
                let pitch = (w * bpp / 8).next_multiple_of(64);
                let size = (pitch as u64 * h as u64).next_multiple_of(PAGE as u64);
                if size / PAGE as u64 > pool().limit as u64 {
                    return Err(ENOMEM.into());
                }
                let b = c.create(size);
                a.set(16, self.handle(&b));
                a.set(20, pitch);
                a.set64(24, size);
            }
            0xb3 => a.set64(8, self.buffer(a.get(0))?.offset),
            0xb4 => {
                let b = me.handles.borrow_mut().remove(&a.get(0));
                b.ok_or(ENOENT)?;
            }
            0xb5 => a.list(t, 0, 8, u32s(if me.all_planes.get() { &PLANES } else { &[] }))?,
            0xb6 => {
                let i = PLANES.iter().position(|p| *p == a.get(0)).ok_or(ENOENT)?;
                let p = &c.state.planes[i];
                a.set(4, if p.on { CRTC } else { 0 });
                a.set(8, p.frame.as_ref().map_or(0, |f| f.id));
                a.set(12, 1);
                a.set(16, 0);
                a.list(t, 24, 20, u32s(if i == 0 { &[XRGB, ARGB] } else { &[ARGB] }))?;
            }
            0xb7 => {
                let i = PLANES.iter().position(|p| *p == a.get(0)).ok_or(ENOENT)?;
                let mut s = c.state.clone();
                if a.get(8) == 0 {
                    s.planes[i] = Plane::default();
                } else {
                    let f = self.frame(c, a.get(8))?;
                    if a.get(4) != CRTC {
                        return Err(ENOENT.into());
                    }
                    // Here the height comes before the width.
                    let src = [a.get(32), a.get(36), a.get(44), a.get(40)];
                    s.planes[i] = Plane { frame: Some(f), on: true, x: a.get(16) as i32, y: a.get(20) as i32, w: a.get(24), h: a.get(28), src };
                }
                let mut damage = [None, None];
                damage[i] = Some(Vec::new());
                self.replace(c, s, damage)?;
            }
            0xb9 => {
                let object = a.get(20);
                let known = props_of(object).is_some() && (me.all_planes.get() || !PLANES.contains(&object));
                if !known {
                    // Objects without properties are an error, too.
                    return Err(if object == ENCODER || c.frames.contains_key(&object) { EINVAL } else { ENOENT }.into());
                }
                let props: Vec<u32> = self.visible(object).collect();
                let room = a.get(16);
                a.list(t, 0, 16, u32s(&props))?;
                a.set(16, room);
                a.list(t, 8, 16, props.iter().map(|p| self.value(c, object, *p).to_le_bytes()))?;
            }
            0xbc => self.atomic(t, c, &a)?,
            0xbd => {
                let n = a.get(8) as usize;
                if n == 0 || n > 1 << 16 {
                    return Err(EINVAL.into());
                }
                let d = mm.bytes(a.get64(0), n)?;
                let b = c.add_blob(d);
                me.blobs.borrow_mut().push(b.0);
                a.set(12, b.0);
            }
            0xbe => {
                let id = a.get(0);
                if c.blobs.get(&id).is_none() {
                    return Err(ENOENT.into());
                }
                if !me.blobs.borrow().contains(&id) {
                    return Err(EPERM.into());
                }
                me.blobs.borrow_mut().retain(|b| *b != id);
                c.blobs.remove(&id);
            }
            // Sync objects and leases
            0xbf..=0xcd | 0xcf => return Err(EOPNOTSUPP.into()),
            _ => return Err(EINVAL.into()),
        }
        if cmd >> 31 != 0 {
            mm.write(arg, &a.0[..size])?;
        }
        Ok(0)
    }
}

/// Is this file memory of a buffer?
pub fn is_buffer(i: &InodeRef) -> bool {
    card().is_some_and(|c| c.find(|b| Rc::ptr_eq(&b.mem, i)).is_some())
}
