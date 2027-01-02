//! The parts of /proc that programs actually read.

use crate::smp::smp;
use crate::abi::*;
use crate::file::{FileKind, FileRef};
use crate::frames::{pool, PAGE};
use crate::fs::{Inode, InodeRef, Kind};
use crate::kernel::{mono_ns, Kernel, Task};
use std::fmt::Write;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcNode {
    Root,
    /// Symlink to the directory of the calling process.
    SelfLink,
    Pid(i32),
    TaskDir(i32),
    /// Process and thread. Files show the process.
    Thread(i32, i32),
    FdDir(i32),
    Fd(i32, i32),
    Exe(i32),
    Cwd(i32),
    RootLink(i32),
    File(&'static str, i32),
    /// /proc/sys and below; static directories.
    Sys(&'static str),
}
use ProcNode::*;

const ROOT: &[&str] = &["cpuinfo", "meminfo", "stat", "uptime", "version", "loadavg", "filesystems", "mounts"];
const PID: &[&str] = &["cmdline", "comm", "environ", "auxv", "maps", "stat", "statm", "status", "mounts", "mountinfo", "cgroup", "oom_score_adj", "limits"];
const SYS: &[(&str, &str, &str)] = &[
    ("kernel", "ostype", "Linux\n"),
    ("kernel", "osrelease", "6.17.0-wasmos\n"),
    ("kernel", "hostname", "wasmos\n"),
    ("kernel", "ngroups_max", "65536\n"),
    ("kernel", "cap_last_cap", "40\n"),
    ("kernel", "pid_max", "4194304\n"),
    ("kernel", "threads-max", "4096\n"),
    ("kernel", "overflowuid", "65534\n"),
    ("vm", "overcommit_memory", "1\n"),
    ("vm", "max_map_count", "65530\n"),
    ("vm", "mmap_min_addr", "65536\n"),
    ("fs", "file-max", "1048576\n"),
    ("fs", "nr_open", "1048576\n"),
    ("fs", "pipe-max-size", "1048576\n"),
];

impl ProcNode {
    /// Path of a directory node.
    pub fn path(&self) -> Vec<u8> {
        match self {
            Root => "proc".into(),
            Pid(p) => format!("proc/{p}"),
            TaskDir(p) => format!("proc/{p}/task"),
            Thread(p, t) => format!("proc/{p}/task/{t}"),
            FdDir(p) => format!("proc/{p}/fd"),
            Sys("") => "proc/sys".into(),
            Sys(d) => format!("proc/sys/{d}"),
            _ => String::new(),
        }.into_bytes()
    }
    fn inode(self) -> InodeRef {
        let mode = match self {
            Root | Pid(_) | TaskDir(_) | Thread(..) | FdDir(_) | Sys(_) => S_IFDIR | 0o555,
            SelfLink | Fd(..) | Exe(_) | Cwd(_) | RootLink(_) => S_IFLNK | 0o777,
            File(..) => S_IFREG | 0o644,
        };
        Inode::new(mode, 0, Kind::Proc(self))
    }
}

impl Kernel {
    pub fn proc_lookup(&self, n: ProcNode, name: &[u8]) -> Option<InodeRef> {
        let s = core::str::from_utf8(name).ok()?;
        let fixed = |l: &'static [&'static str], p| l.iter().find(|f| **f == s).map(|f| File(f, p));
        Some(match n {
            Root => match s {
                "self" | "thread-self" => SelfLink,
                "sys" => Sys(""),
                _ => match s.parse::<i32>() {
                    Ok(p) if self.procs.contains_key(&p) => Pid(p),
                    _ => fixed(ROOT, 0)?,
                },
            },
            TaskDir(p) => {
                let t = s.parse::<i32>().ok()?;
                if t != p && !self.others().any(|x| x.tid == t && x.pid == p) {
                    return None;
                }
                Thread(p, t)
            }
            Pid(p) if s == "task" => TaskDir(p),
            Pid(p) | Thread(p, _) => match s {
                "fd" => FdDir(p),
                "exe" => Exe(p),
                "cwd" => Cwd(p),
                "root" => RootLink(p),
                _ => fixed(PID, p)?,
            },
            FdDir(p) => Fd(p, s.parse().ok()?),
            Sys("") => Sys(SYS.iter().find(|x| x.0 == s)?.0),
            Sys(d) => File(SYS.iter().find(|x| x.0 == d && x.1 == s)?.1, -1),
            _ => return None,
        }.inode())
    }

    pub fn proc_list(&self, t: &Task, n: ProcNode) -> Vec<Vec<u8>> {
        let v: Vec<String> = match n {
            Root => ROOT.iter().map(|s| s.to_string()).chain(["self".into(), "sys".into()]).chain(self.procs.keys().map(|p| p.to_string())).collect(),
            Pid(_) | Thread(..) => {
                let task = matches!(n, Pid(_)).then_some(&"task");
                PID.iter().chain(&["fd", "exe", "cwd", "root"]).chain(task).map(|s| s.to_string()).collect()
            }
            TaskDir(p) => self.others().filter(|x| x.pid == p).map(|x| x.tid).chain((t.pid == p).then_some(t.tid)).map(|x| x.to_string()).collect(),
            FdDir(p) => match self.proc_files(t, p) {
                Some(f) => f.borrow().fds.iter().enumerate().filter(|(_, f)| f.is_some()).map(|(i, _)| i.to_string()).collect(),
                None => vec![],
            },
            Sys("") => vec!["kernel".into(), "vm".into(), "fs".into()],
            Sys(d) => SYS.iter().filter(|s| s.0 == d).map(|s| s.1.to_string()).collect(),
            _ => vec![],
        };
        v.into_iter().map(String::into_bytes).collect()
    }

    fn proc_files<'a>(&'a self, t: &'a Task, p: i32) -> Option<&'a std::rc::Rc<std::cell::RefCell<crate::file::FdTable>>> {
        if t.pid == p { Some(&t.files) } else { self.others().find(|x| x.pid == p).map(|x| &x.files) }
    }

    pub fn proc_fd(&self, t: &Task, p: i32, fd: i32) -> Option<FileRef> {
        self.proc_files(t, p)?.borrow().get(fd).ok()
    }

    pub fn proc_readlink(&self, t: &Task, n: ProcNode) -> Option<Vec<u8>> {
        Some(match n {
            SelfLink => t.pid.to_string().into_bytes(),
            Exe(p) => self.procs.get(&p)?.exe.clone(),
            Cwd(p) => {
                let d = if p == t.pid { t.fs.borrow().cwd.clone() } else { self.others().find(|x| x.pid == p)?.fs.borrow().cwd.clone() };
                crate::fs::dir_path(&d)
            }
            RootLink(_) => b"/".to_vec(),
            Fd(p, fd) => self.proc_fd(t, p, fd)?.path.clone(),
            _ => return None,
        })
    }

    pub fn proc_open(&self, t: &Task, ino: &InodeRef, name: &'static str, p: i32, flags: u32) -> Result<FileRef, i32> {
        if p == -1 {
            let s = SYS.iter().find(|x| x.1 == name).unwrap().2;
            return Ok(crate::file::File::new(FileKind::Bytes(s.into(), ino.clone()), flags, b"/proc/sys"));
        }
        let mut s = String::new();
        let task = if p == t.pid || p == 0 {
            Some(t)
        } else {
            self.others().find(|x| x.pid == p)
        };
        let up = mono_ns() - self.boot_ns;
        let raw: Option<Vec<u8>> = match (name, p) {
            ("cpuinfo", _) => {
                for n in 0..smp().count {
                    let _ = write!(s, "processor\t: {n}\nhart\t\t: {n}\nisa\t\t: rv64imafdcv_zicbom_zicboz_zicond_zba_zbb_zbs\nmmu\t\t: sv39\nuarch\t\t: wasmos\n\n");
                }
                None
            }
            ("meminfo", _) => {
                let used = (pool().used() + pool().extra) * (PAGE / 1024);
                let total = pool().limit.min(1 << 20) * (PAGE / 1024);
                let free = total.saturating_sub(used);
                let _ = write!(s, "MemTotal:       {total} kB\nMemFree:        {free} kB\nMemAvailable:   {free} kB\nBuffers:        0 kB\nCached:         0 kB\nSwapTotal:      0 kB\nSwapFree:       0 kB\n");
                None
            }
            ("stat", 0) => {
                let j = up / 10_000_000;
                let n = smp().count as u64;
                let _ = writeln!(s, "cpu  {} 0 0 0 0 0 0 0 0 0", j * n);
                for i in 0..n {
                    let _ = writeln!(s, "cpu{i} {j} 0 0 0 0 0 0 0 0 0");
                }
                let _ = write!(s, "btime {}\nprocesses {}\n", (crate::kernel::real_ns() - up) / 1_000_000_000, self.next_pid);
                None
            }
            ("uptime", _) => {
                let _ = writeln!(s, "{:.2} 0.00", up as f64 / 1e9);
                None
            }
            ("version", _) => {
                s.push_str("Linux version 6.17.0-wasmos (wasmos)\n");
                None
            }
            ("loadavg", _) => {
                let _ = writeln!(s, "0.00 0.00 0.00 1/{} {}", self.others().count() + 1, self.next_pid);
                None
            }
            ("filesystems", _) => {
                s.push_str("nodev\tproc\nnodev\ttmpfs\n\text4\n");
                None
            }
            ("mounts", _) => {
                s.push_str("rootfs / ext4 rw,relatime 0 0\nproc /proc proc rw 0 0\n");
                None
            }
            ("mountinfo", _) => {
                s.push_str("1 0 0:1 / / rw,relatime - ext4 rootfs rw\n2 1 0:2 / /proc rw - proc proc rw\n");
                None
            }
            ("cgroup", _) => {
                s.push_str("0::/\n");
                None
            }
            ("oom_score_adj", _) => {
                s.push_str("0\n");
                None
            }
            ("limits", _) => {
                s.push_str("Limit                     Soft Limit           Hard Limit           Units\n");
                None
            }
            _ => {
                let pr = self.procs.get(&p).ok_or(ESRCH)?;
                let comm = task.map_or("zombie".into(), |t| String::from_utf8_lossy(t.name.split(|b| *b == 0).next().unwrap()).into_owned());
                let (rss, vsz) = task.map_or((0, 0), |t| {
                    let m = t.mm.get();
                    (m.rss_pages(), m.vmas.iter().map(|(s, v)| v.end - s).sum::<u64>())
                });
                let st = if pr.exit.is_some() { 'Z' } else if p == t.pid { 'R' } else { 'S' };
                let j = pr.cpu_ns / 10_000_000;
                match name {
                    "cmdline" => Some(pr.cmdline.clone()),
                    "environ" => Some(pr.environ.clone()),
                    "auxv" => Some(pr.auxv.clone()),
                    "comm" => {
                        let _ = writeln!(s, "{comm}");
                        None
                    }
                    "stat" => {
                        let tty = if pr.console.as_ref().is_some_and(|c| c.tty) { 34816 + pr.console.as_ref().map_or(0, |c| c.number.get()) } else { 0 };
                        let fg = pr.console.as_ref().map_or(-1, |c| c.pgrp.get());
                        let start = (pr.start - self.boot_ns) / 10_000_000;
                        let _ = writeln!(s, "{p} ({comm}) {st} {} {} {} {tty} {fg} 0 0 0 0 0 {j} 0 {} 0 20 0 {} 0 {start} {vsz} {rss} 18446744073709551615 0 0 0 0 0 0 0 0 0 0 0 0 17 0 0 0 0 0 0 0 0 0 0 0 0 0 0", pr.ppid, pr.pgid, pr.sid, pr.child_cpu_ns / 10_000_000, pr.threads);
                        None
                    }
                    "statm" => {
                        let _ = writeln!(s, "{} {rss} 0 0 0 {rss} 0", vsz / 4096);
                        None
                    }
                    "status" => {
                        let _ = write!(s, "Name:\t{comm}\nUmask:\t0022\nState:\t{st}\nTgid:\t{p}\nPid:\t{p}\nPPid:\t{}\nTracerPid:\t0\nUid:\t{}\t{}\t{}\t{}\nGid:\t{}\t{}\t{}\t{}\nVmSize:\t{} kB\nVmRSS:\t{} kB\nThreads:\t{}\nCapEff:\t000001ffffffffff\nSeccomp:\t0\nCpus_allowed:\t1\nCpus_allowed_list:\t0\n",
                            pr.ppid, pr.uid[0], pr.uid[1], pr.uid[2], pr.uid[1], pr.gid[0], pr.gid[1], pr.gid[2], pr.gid[1], vsz / 1024, rss * 4, pr.threads);
                        None
                    }
                    "maps" => {
                        if let Some(t) = task {
                            for (a, v) in &t.mm.get().vmas {
                                let f = |b, c| if v.prot & b != 0 { c } else { '-' };
                                let (off, ino) = v.file.as_ref().map_or((0, 0), |(i, o)| (*o, i.ino));
                                let _ = write!(s, "{a:x}-{:x} {}{}{}{} {off:08x} 00:01 {ino}", v.end, f(1, 'r'), f(2, 'w'), f(4, 'x'), if v.shared { 's' } else { 'p' });
                                let _ = if v.name.is_empty() { writeln!(s) } else { writeln!(s, "                 {}", v.name) };
                            }
                        }
                        None
                    }
                    _ => return Err(ENOENT),
                }
            }
        };
        let path = format!("/proc/{}{name}", if p == 0 { String::new() } else { format!("{p}/") });
        Ok(crate::file::File::new(FileKind::Bytes(raw.unwrap_or_else(|| s.into_bytes()), ino.clone()), flags, path.as_bytes()))
    }
}
