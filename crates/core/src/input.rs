//! Keyboard and pointer as /dev/input/event* (evdev). The host sends events;
//! nothing exists before it plugs them in.

use crate::abi::*;
use crate::devices::Device;
use crate::fs::InodeRef;
use crate::kernel::{bump, mono_ns, real_ns, Kernel, Res, Task};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::{Rc, Weak};

const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_REL: u16 = 2;
const EV_ABS: u16 = 3;
const EV_LED: u16 = 0x11;
/// Largest value of both axes of the pointer
const ABS_MAX: i32 = 32767;
/// Events that wait for a program that does not read them
const QUEUE: usize = 512;

type Bits = [u8; 96];

struct Board {
    name: &'static str,
    /// bus, vendor, product, version
    id: [u16; 4],
    properties: &'static [&'static str],
    /// Ranges of codes that it has, by type of event
    codes: &'static [(u16, u16, u16)],
    /// Keys that are down
    keys: Bits,
    abs: [i32; 2],
    /// Events since the last report
    report: Vec<(u16, u16, i32)>,
    readers: Vec<Weak<Reader>>,
    /// Who gets all events
    grab: Weak<Reader>,
}

const KEYBOARD: &[(u16, u16, u16)] = &[(EV_SYN, 0, 0), (EV_KEY, 1, 248), (EV_LED, 0, 2)];
const POINTER: &[(u16, u16, u16)] = &[(EV_SYN, 0, 0), (EV_KEY, 0x110, 0x114), (EV_REL, 6, 6), (EV_REL, 8, 8), (EV_REL, 11, 12), (EV_ABS, 0, 1)];

static mut BOARDS: Vec<Board> = Vec::new();
fn boards() -> &'static mut Vec<Board> {
    // SAFETY: only used with the lock.
    unsafe { &mut *core::ptr::addr_of_mut!(BOARDS) }
}

/// Events of one open file
#[derive(Default)]
struct Reader {
    /// Monotonic and real time, type, code, value
    queue: RefCell<VecDeque<(u64, u64, u16, u16, i32)>>,
    monotonic: Cell<bool>,
    revoked: Cell<bool>,
}

pub struct Client {
    pub node: InodeRef,
    board: usize,
    reader: Rc<Reader>,
}

fn set_bit(b: &mut Bits, i: u16, on: bool) {
    let m = 1 << (i % 8);
    b[i as usize / 8] = b[i as usize / 8] & !m | if on { m } else { 0 };
}
fn bit(b: &Bits, i: u16) -> bool {
    b[i as usize / 8] >> (i % 8) & 1 == 1
}

impl Board {
    fn new(name: &'static str, product: u16, codes: &'static [(u16, u16, u16)], properties: &'static [&'static str]) -> Board {
        Board { name, id: [6, 0x0627, product, 1], properties, codes, keys: [0; 96], abs: [ABS_MAX / 2; 2], report: Vec::new(), readers: Vec::new(), grab: Weak::new() }
    }
    fn has(&self, ty: u16, code: u16) -> bool {
        self.codes.iter().any(|c| c.0 == ty && code >= c.1 && code <= c.2)
    }
    /// Codes of a type, or for 0 the types.
    fn bits(&self, ty: u16) -> Bits {
        let mut b = [0; 96];
        for (t, first, last) in self.codes {
            if ty == 0 {
                set_bit(&mut b, *t, true);
            } else if *t == ty {
                (*first..=*last).for_each(|c| set_bit(&mut b, c, true));
            }
        }
        b
    }

    fn event(&mut self, ty: u16, code: u16, value: i32) {
        // As in Linux, only changes are events.
        let news = match ty {
            EV_SYN => {
                if !self.report.is_empty() {
                    self.send();
                }
                return;
            }
            EV_KEY => self.has(ty, code) && bit(&self.keys, code) != (value != 0),
            EV_ABS => self.has(ty, code) && self.abs[code as usize] != value.clamp(0, ABS_MAX),
            _ => self.has(ty, code) && value != 0,
        };
        if news {
            let value = match ty {
                EV_KEY => (value != 0) as i32,
                EV_ABS => value.clamp(0, ABS_MAX),
                _ => value,
            };
            match ty {
                EV_KEY => set_bit(&mut self.keys, code, value != 0),
                EV_ABS => self.abs[code as usize] = value,
                _ => {}
            }
            self.report.push((ty, code, value));
        }
    }

    /// Complete a report.
    fn send(&mut self) {
        let (mono, real) = (mono_ns(), real_ns());
        self.report.push((EV_SYN, 0, 0));
        self.readers.retain(|r| r.strong_count() > 0);
        let grab = self.grab.upgrade();
        for r in self.readers.iter().filter_map(|r| r.upgrade()) {
            if r.revoked.get() || grab.as_ref().is_some_and(|g| !Rc::ptr_eq(g, &r)) {
                continue;
            }
            let mut q = r.queue.borrow_mut();
            if q.len() + self.report.len() > QUEUE {
                // SYN_DROPPED: the program has to ask for the state.
                q.clear();
                q.push_back((mono, real, EV_SYN, 3, 0));
            }
            q.extend(self.report.iter().map(|e| (mono, real, e.0, e.1, e.2)));
        }
        self.report.clear();
        bump();
    }
}

/// An event from the host: device 0 is the keyboard, 1 the pointer. Type 0
/// ends a report.
pub fn event(board: u32, ty: u32, code: u32, value: i32) {
    if let Some(b) = boards().get_mut(board as usize) {
        b.event(ty as u16, code as u16, value);
    }
}

pub fn plug(k: &mut Kernel) {
    *boards() = vec![
        Board::new("wasmos keyboard", 1, KEYBOARD, &["ID_INPUT=1", "ID_INPUT_KEY=1", "ID_INPUT_KEYBOARD=1"]),
        Board::new("wasmos pointer", 2, POINTER, &["ID_INPUT=1", "ID_INPUT_MOUSE=1"]),
    ];
    for (i, b) in boards().iter().enumerate() {
        let platform = format!("devices/platform/virtio-mmio.{}", i + 1);
        k.add_device(&Device { path: &platform, subsystem: "bus/platform", node: None, uevent: "DRIVER=virtio-mmio\n", files: &[], properties: &[], tags: &[] });
        let virtio = format!("{platform}/virtio{}", i + 1);
        k.add_device(&Device { path: &virtio, subsystem: "bus/virtio", node: None, uevent: "DRIVER=virtio_input\n", files: &[], properties: &[], tags: &[] });

        let hex = |ty| {
            let words: Vec<String> = b.bits(ty).chunks(8).map(|w| format!("{:x}", u64::from_le_bytes(w.try_into().unwrap()))).collect();
            let used = words.iter().rposition(|w| w != "0").unwrap_or(0);
            words[..=used].iter().rev().cloned().collect::<Vec<_>>().join(" ")
        };
        let [bus, vendor, product, version] = b.id;
        let ids = b.id.map(|v| format!("{v:04x}\n"));
        let bits: Vec<(String, String)> = [("ev", 0), ("key", EV_KEY), ("rel", EV_REL), ("abs", EV_ABS), ("msc", 4), ("sw", 5), ("led", EV_LED), ("snd", 0x12), ("ff", 0x15)]
            .iter().map(|(n, ty)| (format!("capabilities/{n}"), hex(*ty) + "\n")).collect();
        let name = format!("{}\n", b.name);
        let mut files = vec![("name", name.as_str()), ("phys", "\n"), ("uniq", "\n"), ("properties", "0\n"), ("id/bustype", &ids[0]), ("id/vendor", &ids[1]), ("id/product", &ids[2]), ("id/version", &ids[3])];
        files.extend(bits.iter().map(|(n, v)| (n.as_str(), v.as_str())));
        let path = format!("{virtio}/input/input{i}");
        let uevent = format!("PRODUCT={bus:x}/{vendor:x}/{product:x}/{version:x}\nNAME=\"{}\"\nPROP=0\nEV={}\n", b.name, hex(0));
        k.add_device(&Device { path: &path, subsystem: "class/input", node: None, uevent: &uevent, files: &files, properties: b.properties, tags: &["seat"] });
        let node = format!("input/event{i}");
        k.add_device(&Device { path: &format!("{path}/event{i}"), subsystem: "class/input", node: Some((&node, 13, 64 + i as u32, 0o660)), uevent: "", files: &[], properties: b.properties, tags: &["seat", "uaccess"] });
    }
}

impl Client {
    pub fn open(node: &InodeRef, minor: u32) -> Result<Client, i32> {
        let board = minor.wrapping_sub(64) as usize;
        let b = boards().get_mut(board).ok_or(ENXIO)?;
        let reader = Rc::new(Reader::default());
        b.readers.push(Rc::downgrade(&reader));
        Ok(Client { node: node.clone(), board, reader })
    }

    pub fn poll(&self) -> u32 {
        if self.reader.revoked.get() {
            return POLLHUP | POLLERR;
        }
        POLLOUT | if self.reader.queue.borrow().is_empty() { 0 } else { POLLIN }
    }

    pub fn read(&self, max: usize) -> Result<Vec<u8>, i32> {
        if self.reader.revoked.get() {
            return Err(ENODEV);
        }
        if max < 24 {
            return Err(EINVAL);
        }
        let mut q = self.reader.queue.borrow_mut();
        if q.is_empty() {
            return Err(EAGAIN);
        }
        let n = q.len().min(max / 24);
        let mut out = Vec::with_capacity(n * 24);
        for (mono, real, ty, code, value) in q.drain(..n) {
            let t = if self.reader.monotonic.get() { mono } else { real };
            out.extend((t / 1_000_000_000).to_le_bytes());
            out.extend((t % 1_000_000_000 / 1000).to_le_bytes());
            out.extend(ty.to_le_bytes());
            out.extend(code.to_le_bytes());
            out.extend(value.to_le_bytes());
        }
        Ok(out)
    }

    pub fn ioctl(&self, t: &Task, cmd: u32, arg: u64) -> Res<i64> {
        let mm = t.mm.get();
        let b = &mut boards()[self.board];
        if self.reader.revoked.get() {
            return Err(ENODEV.into());
        }
        if cmd >> 8 & 255 != 0x45 {
            return Err(ENOTTY.into());
        }
        let (nr, size) = (cmd & 255, (cmd >> 16 & 0x3fff) as usize);
        let mut out = |d: &[u8]| -> Res<i64> {
            let n = d.len().min(size);
            mm.write(arg, &d[..n])?;
            Ok(n as i64)
        };
        let text = |s: &str| [s.as_bytes(), b"\0"].concat();
        match (cmd >> 30, nr) {
            (2, 0x01) => out(&0x01_0001u32.to_le_bytes()).map(|_| 0),
            (2, 0x02) => out(&b.id.map(u16::to_le_bytes).concat()).map(|_| 0),
            (2, 0x06) => out(&text(b.name)),
            // No physical place, no serial number
            (2, 0x07 | 0x08) => Err(ENOENT.into()),
            // Properties, LEDs, sounds and switches: none is set.
            (2, 0x09 | 0x19..=0x1b) => out(&[0; 8]),
            (2, 0x18) => out(&b.keys),
            (2, 0x20..=0x3f) => out(&b.bits(nr as u16 - 0x20)),
            (2, 0x40..=0x7f) => {
                if !b.has(EV_ABS, nr as u16 - 0x40) {
                    return Err(EINVAL.into());
                }
                let v = [b.abs[nr as usize - 0x40], 0, ABS_MAX, 0, 0, 0];
                out(&v.map(i32::to_le_bytes).concat()).map(|_| 0)
            }
            (1, 0x90) => {
                let other = b.grab.upgrade().filter(|g| !Rc::ptr_eq(g, &self.reader));
                match (other, arg != 0) {
                    (Some(_), true) => return Err(EBUSY.into()),
                    (Some(_), false) => return Err(EINVAL.into()),
                    (None, on) => b.grab = if on { Rc::downgrade(&self.reader) } else { Weak::new() },
                }
                Ok(0)
            }
            (1, 0x91) => {
                if arg != 0 {
                    return Err(EINVAL.into());
                }
                self.reader.revoked.set(true);
                self.reader.queue.borrow_mut().clear();
                bump();
                Ok(0)
            }
            (1, 0xa0) => {
                match mm.r32(arg)? {
                    0 => self.reader.monotonic.set(false),
                    1 | 7 => self.reader.monotonic.set(true),
                    _ => return Err(EINVAL.into()),
                }
                self.reader.queue.borrow_mut().clear();
                Ok(0)
            }
            _ => Err(EINVAL.into()),
        }
    }
}
