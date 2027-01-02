//! Devices that the host plugs in: their files in /dev and /sys, and what
//! udevd would say about them in /run/udev, since none runs here.

use crate::abi::*;
use crate::file::FileKind;
use crate::fs::{parent_of, Inode, InodeRef, Kind};
use crate::kernel::{Kernel, Res, Task};
use crate::{drm, input};

pub struct Device<'a> {
    /// Path below /sys
    pub path: &'a str,
    /// Where its kind is listed: `bus/...` or `class/...`
    pub subsystem: &'a str,
    /// Path below /dev, major and minor number, permissions
    pub node: Option<(&'a str, u32, u32, u32)>,
    /// Lines of its `uevent` file
    pub uevent: &'a str,
    /// Other files in /sys
    pub files: &'a [(&'a str, &'a str)],
    /// Properties that udevd would add, and tags
    pub properties: &'a [&'a str],
    pub tags: &'a [&'a str],
}

impl Kernel {
    fn put_link(&mut self, path: &str, target: &str) {
        if let Some((d, n)) = parent_of(&self.root, path.as_bytes()) {
            let _ = d.link(n, &Inode::symlink(target.as_bytes()));
        }
    }
    /// A link from one place in /sys to another.
    fn sys_link(&mut self, from: &str, to: &str) {
        let up = "../".repeat(from.split('/').count() - 1);
        self.put_link(&format!("/sys/{from}"), &format!("{up}{to}"));
    }

    pub fn add_device(&mut self, d: &Device) {
        let name = d.path.rsplit('/').next().unwrap();
        let dir = format!("/sys/{}", d.path);
        let mut uevent = String::new();
        if let Some((node, major, minor, mode)) = d.node {
            uevent = format!("MAJOR={major}\nMINOR={minor}\nDEVNAME={node}\n");
            self.put_file(format!("{dir}/dev").as_bytes(), format!("{major}:{minor}\n").as_bytes(), 0o444);
            self.sys_link(&format!("dev/char/{major}:{minor}"), d.path);
            if let Some((p, n)) = parent_of(&self.root, format!("/dev/{node}").as_bytes()) {
                let _ = p.link(n, &Inode::new(S_IFCHR | mode, (major << 8 | minor) as u64, Kind::Dev));
            }
        }
        uevent += d.uevent;
        self.put_file(format!("{dir}/uevent").as_bytes(), uevent.as_bytes(), 0o644);
        for (n, text) in d.files {
            self.put_file(format!("{dir}/{n}").as_bytes(), text.as_bytes(), 0o444);
        }
        self.sys_link(&format!("{}/subsystem", d.path), d.subsystem);
        let list = if d.subsystem.starts_with("bus/") { "/devices" } else { "" };
        self.sys_link(&format!("{}{list}/{name}", d.subsystem), d.path);

        let kind = d.subsystem.rsplit('/').next().unwrap();
        let id = d.node.map_or(format!("+{kind}:{name}"), |(_, major, minor, _)| format!("c{major}:{minor}"));
        let mut data = String::from("I:1\n");
        for p in d.properties {
            data += &format!("E:{p}\n");
        }
        for t in d.tags {
            data += &format!("G:{t}\nQ:{t}\n");
            self.put_file(format!("/run/udev/tags/{t}/{id}").as_bytes(), b"", 0o644);
        }
        data += "V:1\n";
        self.put_file(format!("/run/udev/data/{id}").as_bytes(), data.as_bytes(), 0o644);
    }

    /// Tell programs that a device changed.
    pub fn device_changed(&mut self, path: &str, subsystem: &str, properties: &str) {
        let Ok(more) = self.get_file(format!("/sys/{path}/uevent").as_bytes()) else { return };
        let text = format!("ACTION=change\nDEVPATH=/{path}\nSUBSYSTEM={subsystem}\n{properties}SEQNUM={}\n{}", self.next_event(), String::from_utf8_lossy(&more));
        self.net.uevent(&format!("change@/{path}"), &text.replace('\n', "\0"));
    }
    fn next_event(&mut self) -> u32 {
        self.net.events += 1;
        self.net.events
    }

    /// Give the machine a display of this size, with keyboard and pointer, or
    /// change its size.
    pub fn plug_display(&mut self, width: u32, height: u32) {
        if drm::card().is_none() {
            // libudev only listens for changes if udevd seems to run.
            if let Some((d, n)) = parent_of(&self.root, b"/run/udev/control") {
                let _ = d.link(n, &Inode::new(S_IFSOCK | 0o600, 0, Kind::Sock));
            }
            drm::plug(self);
            input::plug(self);
        }
        drm::resize(self, width, height);
    }

    /// Open a file of a device that is not built in.
    pub fn open_device(&mut self, t: &Task, n: &InodeRef) -> Res<FileKind> {
        Ok(match (n.rdev >> 8, n.rdev as u32 & 255) {
            (226, minor) => FileKind::Card(drm::Client::open(n, minor, self.proc(t).uid[1] == 0)?),
            (13, minor) => FileKind::Input(input::Client::open(n, minor)?),
            _ => return Err(ENXIO.into()),
        })
    }
}
