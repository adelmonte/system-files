//! etmpfiles --create and --remove: making, adjusting and deleting.

use crate::path::{Node, Root};
use crate::rules::{Perm, Rule};
use rustix::fs::{AtFlags, FileType, IFlags, Mode, OFlags, RenameFlags, Timespec, Timestamps, XattrFlags};
use rustix::io::Errno;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

pub struct Job<'a> {
    pub root: &'a Root,
    /// Only say what would be done.
    pub dry: bool,
}

fn other(s: impl Into<String>) -> io::Error {
    io::Error::other(s.into())
}

impl Job<'_> {
    pub fn create(&self, r: &Rule) -> io::Result<()> {
        match r.kind {
            'f' => self.file(r),
            'd' | 'D' | 'v' | 'q' | 'Q' => self.folder(r),
            'L' => self.link(r),
            'p' | 'c' | 'b' => self.special(r),
            'C' => self.copy(r),
            'w' => self.each(r, |p| self.write(r, p)),
            'e' => self.each(r, |p| {
                let n = self.root.walk(p, false)?;
                if !n.is_dir() {
                    return Ok(());
                }
                self.adjust(r, &n, false, None, p)
            }),
            'z' => self.each(r, |p| self.adjust(r, &self.root.walk(p, false)?, false, None, p)),
            'h' => self.each(r, |p| self.flags(r, &self.root.walk(p, false)?, p)),
            'k' => self.each(r, |p| self.caps(r, &self.root.walk(p, false)?, p)),
            'Z' => self.each(r, |p| self.tree(p, &self.root.walk(p, false)?, &|p, n| self.adjust(r, n, false, None, p))),
            'H' => self.each(r, |p| self.tree(p, &self.root.walk(p, false)?, &|p, n| self.flags(r, n, p))),
            'K' => self.each(r, |p| self.tree(p, &self.root.walk(p, false)?, &|p, n| self.caps(r, n, p))),
            _ => Ok(()),
        }
    }

    pub fn remove(&self, r: &Rule) -> io::Result<()> {
        match r.kind {
            'r' | 'R' => self.each(r, |p| {
                let (dir, name) = self.root.parent(p, false, false)?;
                if r.kind == 'R' {
                    return self.act(|| format!("delete {}", p.display()), || dir.remove(&name));
                }
                let flags = if dir.child(&name)?.is_dir() { AtFlags::REMOVEDIR } else { AtFlags::empty() };
                self.act(|| format!("delete {}", p.display()), || match rustix::fs::unlinkat(&dir.fd, &name, flags) {
                    Err(Errno::NOENT | Errno::NOTEMPTY | Errno::EXIST) => Ok(()),
                    r => Ok(r?),
                })
            }),
            _ => Ok(()),
        }
    }

    /// Does it, or with --dry-run says it.
    pub fn act(&self, say: impl FnOnce() -> String, act: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        if self.dry {
            println!("would {}", say());
            return Ok(());
        }
        act()
    }

    /// Every existing path a line means. One that vanishes meanwhile is fine.
    pub fn each(&self, r: &Rule, act: impl Fn(&Path) -> io::Result<()>) -> io::Result<()> {
        let paths = if r.is_glob() { self.root.glob(&r.path) } else { vec![r.path.clone()] };
        let mut result = Ok(());
        for p in paths {
            match act(Path::new(&p)) {
                Err(e) if !matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => result = Err(if r.is_glob() { io::Error::new(e.kind(), format!("{p}: {e}")) } else { e }),
                _ => {}
            }
        }
        result
    }

    fn tree(&self, path: &Path, node: &Node, act: &dyn Fn(&Path, &Node) -> io::Result<()>) -> io::Result<()> {
        let mut result = act(path, node);
        if node.is_dir() {
            for name in node.names()? {
                let p = path.join(&name);
                let r = node.child(&name).and_then(|n| self.tree(&p, &n, act));
                if let Err(e) = r && e.kind() != io::ErrorKind::NotFound {
                    result = Err(io::Error::new(e.kind(), format!("{}: {e}", p.display())));
                }
            }
        }
        result
    }

    /// The folder a new thing goes in and its name there; None in a dry run
    /// that hasn't made that folder.
    fn place(&self, r: &Rule) -> io::Result<Option<(Node, OsString)>> {
        match self.root.parent(Path::new(&r.path), !self.dry, r.replace) {
            Err(e) if self.dry && e.kind() == io::ErrorKind::NotFound => {
                println!("would create {}", r.path);
                Ok(None)
            }
            other => other.map(Some),
        }
    }

    /// What's at a line's place now. With "=", something of another kind goes.
    fn present(&self, r: &Rule, dir: &Node, name: &OsStr, right: impl Fn(&Node) -> bool) -> io::Result<Option<Node>> {
        match dir.child(name) {
            Ok(n) if r.replace && !right(&n) => {
                self.act(|| format!("delete {}, which is something else", r.path), || dir.remove(name))?;
                Ok(None)
            }
            Ok(n) => Ok(Some(n)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn file(&self, r: &Rule) -> io::Result<()> {
        let Some((dir, name)) = self.place(r)? else { return Ok(()) };
        let path = Path::new(&r.path);
        let is_file = |n: &Node| n.kind() == FileType::RegularFile;
        if let Some(n) = self.present(r, &dir, &name, is_file)? {
            if !is_file(&n) {
                return Err(other("is there already, and not a file"));
            }
            if r.plus {
                refuse_hard_links(&n)?;
                self.act(|| format!("write {}", r.path), || {
                    let mut f = File::from(n.open(OFlags::WRONLY)?);
                    f.set_len(0)?;
                    f.write_all(r.arg.as_deref().unwrap_or_default())
                })?;
            }
            return self.adjust(r, &n, false, None, path);
        }
        self.act(|| format!("create {}", r.path), || {
            let fd = rustix::fs::openat(&dir.fd, &name, OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::RUSR | Mode::WUSR)?;
            File::from(fd).write_all(r.arg.as_deref().unwrap_or_default())?;
            self.adjust(r, &dir.child(&name)?, true, Some(0o644), path)
        })
    }

    fn folder(&self, r: &Rule) -> io::Result<()> {
        let path = Path::new(&r.path);
        if r.path == "/" {
            return self.adjust(r, &self.root.walk(path, false)?, false, None, path);
        }
        let Some((dir, name)) = self.place(r)? else { return Ok(()) };
        if let Some(n) = self.present(r, &dir, &name, Node::is_dir)? {
            if n.is_link() && self.root.walk(path, true).is_ok_and(|n| n.is_dir()) {
                // Somebody moved the folder and left a link: theirs to look after.
                return Ok(());
            }
            if !n.is_dir() {
                return Err(other("is there already, and not a folder"));
            }
            return self.adjust(r, &n, false, None, path);
        }
        self.act(|| format!("create folder {}", r.path), || {
            rustix::fs::mkdirat(&dir.fd, &name, Mode::RWXU)?;
            self.adjust(r, &dir.child(&name)?, true, Some(0o755), path)
        })
    }

    fn link(&self, r: &Rule) -> io::Result<()> {
        let Some((dir, name)) = self.place(r)? else { return Ok(()) };
        let target = r.arg.clone().unwrap_or_else(|| format!("/usr/share/factory{}", r.path).into_bytes());
        let target = OsStr::from_bytes(&target);
        if r.only_if_source {
            let full = Path::new(&r.path).parent().unwrap_or(Path::new("/")).join(target);
            match self.root.walk(&full, true) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
                r => r?,
            };
        }
        match self.present(r, &dir, &name, Node::is_link)? {
            Some(n) if n.is_link() && n.link_target()? == target => return self.adjust(r, &n, false, None, Path::new(&r.path)),
            Some(_) if !r.plus => return Ok(()),
            old => self.act(|| format!("link {} to {}", r.path, target.display()), || {
                self.swap_in(&dir, &name, old.is_some_and(|n| n.is_dir()), |new| Ok(rustix::fs::symlinkat(target, &dir.fd, new)?), |n| self.adjust(r, n, true, None, Path::new(&r.path)))
            }),
        }
    }

    fn special(&self, r: &Rule) -> io::Result<()> {
        let (kind, dev) = match r.kind {
            'p' => (FileType::Fifo, 0),
            c => {
                let arg = String::from_utf8_lossy(r.arg.as_deref().unwrap_or_default()).into_owned();
                let nums = arg.split_once(':').and_then(|(a, b)| Some((a.trim().parse().ok()?, b.trim().parse().ok()?)));
                let (major, minor) = nums.ok_or_else(|| other(format!("{arg} isn't a device number like 10:200")))?;
                (if c == 'c' { FileType::CharacterDevice } else { FileType::BlockDevice }, rustix::fs::makedev(major, minor))
            }
        };
        let Some((dir, name)) = self.place(r)? else { return Ok(()) };
        let path = Path::new(&r.path);
        let right = |n: &Node| n.kind() == kind && (r.kind == 'p' || n.stat.st_rdev == dev);
        let old = self.present(r, &dir, &name, right)?;
        match &old {
            Some(n) if right(n) => return self.adjust(r, n, false, None, path),
            Some(_) if !r.plus => return Err(other("is there already, and something else")),
            _ => {}
        }
        self.act(|| format!("create {}", r.path), || {
            let make = |new: &OsStr| Ok(rustix::fs::mknodat(&dir.fd, new, kind, Mode::RUSR | Mode::WUSR, dev)?);
            self.swap_in(&dir, &name, old.is_some_and(|n| n.is_dir()), make, |n| self.adjust(r, n, true, Some(0o644), path))
        })
    }

    /// Makes something under another name and moves it into place finished.
    fn swap_in(&self, dir: &Node, name: &OsStr, was_dir: bool, make: impl Fn(&OsStr) -> io::Result<()>, finish: impl Fn(&Node) -> io::Result<()>) -> io::Result<()> {
        let new = temp_name(name);
        make(&new)?;
        let done = dir.child(&new).and_then(|n| finish(&n)).and_then(|()| {
            if was_dir {
                dir.remove(name)?;
            }
            Ok(rustix::fs::renameat(&dir.fd, &new, &dir.fd, name)?)
        });
        if done.is_err() {
            let _ = dir.remove(&new);
        }
        done
    }

    fn copy(&self, r: &Rule) -> io::Result<()> {
        let from = r.source();
        // Nothing to copy: the package it belongs to isn't there.
        let src = match self.root.walk(&from, true) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            r => r?,
        };
        let Some((dir, name)) = self.place(r)? else { return Ok(()) };
        let path = Path::new(&r.path);
        let old = self.present(r, &dir, &name, |n| n.kind() == src.kind())?;
        let owner = (r.uid.as_ref().map(|u| u.value), r.gid.as_ref().map(|g| g.value));
        if let Some(n) = old {
            if n.kind() != src.kind() {
                return Err(other(format!("is there already, and not the kind of thing {} is", from.display())));
            }
            let empty = n.is_dir() && n.names()?.is_empty();
            if n.is_dir() && (r.plus || empty) {
                self.act(|| format!("copy {} to {}", from.display(), r.path), || copy_into(&src, &n, owner))?;
            }
            return self.adjust(r, &n, empty, None, path);
        }
        self.act(|| format!("copy {} to {}", from.display(), r.path), || {
            copy_node(&src, &dir, &name, owner)?;
            self.adjust(r, &dir.child(&name)?, true, None, path)
        })
    }

    fn write(&self, r: &Rule, path: &Path) -> io::Result<()> {
        let n = self.root.walk(path, true)?;
        if n.is_dir() {
            return Err(Errno::ISDIR.into());
        }
        refuse_hard_links(&n)?;
        self.act(|| format!("write {}", path.display()), || {
            let mut f = File::from(n.open(OFlags::WRONLY | if r.plus { OFlags::APPEND } else { OFlags::TRUNC })?);
            // In one piece: files in /sys and /proc take a write as a whole.
            f.write_all(r.arg.as_deref().unwrap_or_default())
        })?;
        self.adjust(r, &n, false, None, path)
    }

    /// Sets the owner and mode a line asks for. `default` is the mode of new
    /// things when it asks for none.
    fn adjust(&self, r: &Rule, n: &Node, new: bool, default: Option<u32>, path: &Path) -> io::Result<()> {
        let pick = |p: &Option<Perm<u32>>| p.as_ref().filter(|p| new || !p.only_new).map(|p| p.value);
        let uid = pick(&r.uid).filter(|u| *u != n.stat.st_uid);
        let gid = pick(&r.gid).filter(|g| *g != n.stat.st_gid);
        let now = n.mode();
        // In a set-group-ID folder, new folders are that too.
        let mut mode = pick(&r.mode).or(default.map(|d| if n.is_dir() { d | now & 0o2000 } else { d })).unwrap_or(now);
        // A copy brings a mode along, something made here has none yet.
        if r.masked && default.is_none() {
            for bits in [0o111, 0o222, 0o444] {
                if now & bits == 0 {
                    mode &= !bits;
                }
            }
            if !n.is_dir() {
                mode &= 0o777;
            }
        }
        let owner = uid.is_some() || gid.is_some();
        if n.is_link() {
            mode = now;
        }
        if !owner && mode == now {
            return Ok(());
        }
        refuse_hard_links(n)?;
        self.act(|| format!("set the owner or mode of {}", path.display()), || {
            if owner {
                // Neither the old nor the new owner gets more than either mode allows.
                if mode & now & 0o777 != now && !n.is_link() {
                    n.chmod(mode & now & 0o777)?;
                }
                n.chown(uid, gid)?;
            }
            // A change of owner drops set-user-ID, so the mode comes last.
            if n.is_link() { Ok(()) } else { n.chmod(mode) }
        })
    }

    fn flags(&self, r: &Rule, n: &Node, path: &Path) -> io::Result<()> {
        if !matches!(n.kind(), FileType::RegularFile | FileType::Directory) {
            return Ok(());
        }
        let arg = String::from_utf8_lossy(r.arg.as_deref().unwrap_or_default()).into_owned();
        let (how, letters) = match arg.chars().next() {
            Some(c @ ('+' | '-' | '=')) => (c, &arg[1..]),
            _ => ('+', arg.as_str()),
        };
        let mut want = 0u32;
        for c in letters.chars() {
            want |= FLAGS.iter().find(|(l, _)| *l == c).ok_or_else(|| other(format!("unknown file attribute {c}")))?.1;
        }
        let every = FLAGS.iter().fold(0, |a, (_, f)| a | f);
        let fd = n.open(OFlags::RDONLY)?;
        // A file system without these attributes has nothing to set.
        let now = match rustix::fs::ioctl_getflags(&fd) {
            Err(Errno::NOTTY | Errno::OPNOTSUPP | Errno::INVAL | Errno::NOSYS) => return Ok(()),
            f => f?.bits(),
        };
        let next = match how {
            '+' => now | want,
            '-' => now & !want,
            _ => now & !every | want,
        };
        if next == now {
            return Ok(());
        }
        self.act(|| format!("set the attributes of {}", path.display()), || match rustix::fs::ioctl_setflags(&fd, IFlags::from_bits_retain(next)) {
            Err(Errno::OPNOTSUPP | Errno::INVAL) => Ok(()),
            r => Ok(r?),
        })
    }

    fn caps(&self, r: &Rule, n: &Node, path: &Path) -> io::Result<()> {
        if n.kind() != FileType::RegularFile {
            return Ok(());
        }
        refuse_hard_links(n)?;
        let fd = n.open(OFlags::RDONLY)?;
        let mut old = [0u8; 64];
        let old = match rustix::fs::fgetxattr(&fd, c"security.capability", &mut old[..]) {
            Ok(len) => old[..len].to_vec(),
            Err(Errno::NODATA) => vec![],
            Err(e) => return Err(e.into()),
        };
        let next = capabilities(&String::from_utf8_lossy(r.arg.as_deref().unwrap_or_default()), if r.plus { &old } else { &[] }).map_err(other)?;
        if next == old {
            return Ok(());
        }
        self.act(|| format!("set the capabilities of {}", path.display()), || Ok(rustix::fs::fsetxattr(&fd, c"security.capability", &next, XattrFlags::empty())?))
    }
}

/// chattr's letters.
const FLAGS: [(char, u32); 15] = [
    ('A', 0x80), ('S', 0x8), ('D', 0x10000), ('a', 0x20), ('c', 0x4), ('d', 0x40), ('e', 0x80000), ('i', 0x10),
    ('j', 0x4000), ('s', 0x1), ('T', 0x20000), ('t', 0x8000), ('u', 0x2), ('C', 0x800000), ('P', 0x20000000),
];

const CAPS: [&str; 41] = [
    "chown", "dac_override", "dac_read_search", "fowner", "fsetid", "kill", "setgid", "setuid", "setpcap", "linux_immutable",
    "net_bind_service", "net_broadcast", "net_admin", "net_raw", "ipc_lock", "ipc_owner", "sys_module", "sys_rawio", "sys_chroot",
    "sys_ptrace", "sys_pacct", "sys_admin", "sys_boot", "sys_nice", "sys_resource", "sys_time", "sys_tty_config", "mknod", "lease",
    "audit_write", "audit_control", "setfcap", "mac_override", "mac_admin", "syslog", "wake_alarm", "block_suspend", "audit_read",
    "perfmon", "bpf", "checkpoint_restore",
];

/// "cap_net_raw,cap_net_admin+ep" as the kernel stores it (version 2),
/// starting from what `old` has.
fn capabilities(text: &str, old: &[u8]) -> Result<Vec<u8>, String> {
    let word = |i: usize| old.get(i..i + 4).map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap()));
    let mut permitted = word(4) as u64 | (word(12) as u64) << 32;
    let mut inheritable = word(8) as u64 | (word(16) as u64) << 32;
    let mut effective = if word(0) & 1 != 0 { permitted | inheritable } else { 0 };
    for clause in text.split_whitespace() {
        let cut = clause.find(['+', '-', '=']).ok_or_else(|| format!("{clause} doesn't say what to do with the capability"))?;
        let mut names = 0u64;
        for n in clause[..cut].split(',') {
            let n = n.to_ascii_lowercase();
            names |= match n.strip_prefix("cap_").unwrap_or(&n) {
                "" | "all" => (1 << CAPS.len()) - 1,
                n => 1 << CAPS.iter().position(|c| *c == n).ok_or_else(|| format!("unknown capability {n}"))?,
            };
        }
        let mut how = '=';
        for c in clause[cut..].chars() {
            if "+-=".contains(c) {
                how = c;
                if c == '=' {
                    permitted &= !names;
                    inheritable &= !names;
                    effective &= !names;
                }
                continue;
            }
            let set = match c {
                'p' => &mut permitted,
                'i' => &mut inheritable,
                'e' => &mut effective,
                _ => return Err(format!("{clause}: {c} is none of e, i and p")),
            };
            if how == '-' { *set &= !names } else { *set |= names }
        }
    }
    let magic = 0x0200_0000 | (effective != 0) as u32;
    let words = [magic, permitted as u32, inheritable as u32, (permitted >> 32) as u32, (inheritable >> 32) as u32];
    Ok(words.iter().flat_map(|w| w.to_le_bytes()).collect())
}

/// A second name for a file can be somebody's trick to have root change a
/// file they can't, unless the kernel stops them making such names.
fn refuse_hard_links(n: &Node) -> io::Result<()> {
    if n.is_dir() || n.stat.st_nlink < 2 || std::fs::read_to_string("/proc/sys/fs/protected_hardlinks").is_ok_and(|s| s.trim() != "0") {
        return Ok(());
    }
    Err(other("has more than one name (hard links), left alone"))
}

fn temp_name(name: &OsStr) -> OsString {
    let mut b = [0u8; 8];
    if File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut b)).is_err() {
        b[..4].copy_from_slice(&std::process::id().to_ne_bytes());
    }
    let mut new = OsString::from(".#");
    new.push(&name.as_bytes().get(..200).map_or(name, OsStr::from_bytes));
    new.push(format!(".{:016x}", u64::from_ne_bytes(b)));
    new
}

/// The owner a line gives to all of a copy, or None for the source's.
type Owner = (Option<u32>, Option<u32>);

fn copy_into(src: &Node, dst: &Node, owner: Owner) -> io::Result<()> {
    for name in src.names()? {
        let s = src.child(&name)?;
        match dst.child(&name) {
            Ok(d) if d.is_dir() && s.is_dir() => copy_into(&s, &d, owner)?,
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => copy_node(&s, dst, &name, owner)?,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Copies one thing with its owner, mode and times. It gets its name once
/// it's complete, so nobody meets half a file.
fn copy_node(src: &Node, dir: &Node, name: &OsStr, owner: Owner) -> io::Result<()> {
    let new = temp_name(name);
    let copied = (|| {
        match src.kind() {
            FileType::Directory => rustix::fs::mkdirat(&dir.fd, &new, Mode::RWXU)?,
            FileType::Symlink => rustix::fs::symlinkat(src.link_target()?, &dir.fd, &new)?,
            FileType::RegularFile => {
                let to = rustix::fs::openat(&dir.fd, &new, OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::RUSR | Mode::WUSR)?;
                io::copy(&mut File::from(src.open(OFlags::RDONLY)?), &mut File::from(to))?;
            }
            kind => rustix::fs::mknodat(&dir.fd, &new, kind, Mode::RUSR | Mode::WUSR, src.stat.st_rdev)?,
        }
        let n = dir.child(&new)?;
        if src.is_dir() {
            copy_into(src, &n, owner)?;
        }
        n.chown(owner.0.or(Some(src.stat.st_uid)), owner.1.or(Some(src.stat.st_gid)))?;
        if !src.is_link() {
            n.chmod(src.mode())?;
        }
        let time = |s, ns| Timespec { tv_sec: s, tv_nsec: ns as _ };
        let times = Timestamps { last_access: time(src.stat.st_atime, src.stat.st_atime_nsec), last_modification: time(src.stat.st_mtime, src.stat.st_mtime_nsec) };
        rustix::fs::utimensat(&dir.fd, &new, &times, AtFlags::SYMLINK_NOFOLLOW)?;
        Ok(rustix::fs::renameat_with(&dir.fd, &new, &dir.fd, name, RenameFlags::NOREPLACE)?)
    })();
    if copied.is_err() {
        let _ = dir.remove(&new);
    }
    copied
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capability_bytes() {
        // What setcap cap_net_raw+ep writes.
        assert_eq!(capabilities("cap_net_raw+ep", &[]).unwrap(), [1, 0, 0, 2, 0, 0x20, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        let old = capabilities("cap_net_raw,cap_bpf=ep", &[]).unwrap();
        assert_eq!(capabilities("cap_bpf-ep", &old).unwrap(), capabilities("cap_net_raw+ep", &[]).unwrap());
        assert!(capabilities("cap_nope+p", &[]).is_err());
        assert!(capabilities("cap_bpf", &[]).is_err());
    }
}
