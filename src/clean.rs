//! etmpfiles --clean: deleting what hasn't been used for a while.

use crate::create::Job;
use crate::path::{Node, now_ns};
use crate::rules::{Age, Rule};
use rustix::fs::{AtFlags, FileType, FlockOperation, Statx, StatxAttributes, StatxFlags, StatxTimestamp, Timespec, Timestamps};
use rustix::io::Errno;
use std::ffi::OsStr;
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::path::Path;

pub struct Cleaner<'a> {
    pub job: Job<'a>,
    pub rules: &'a [Rule],
    /// Sockets a program listens on; None when that can't be known.
    sockets: Option<Vec<String>>,
    now: i128,
}

/// How far down folders are followed.
const DEPTH: usize = 256;

impl<'a> Cleaner<'a> {
    pub fn new(job: Job<'a>, rules: &'a [Rule]) -> Cleaner<'a> {
        let sockets = std::fs::read("/proc/net/unix").ok().map(|b| String::from_utf8_lossy(&b).lines().filter_map(|l| l.find(" /").map(|i| l[i + 1..].to_string())).collect());
        Cleaner { job, rules, sockets, now: now_ns() }
    }

    /// Empties the folder of a D line, except for what other lines name.
    pub fn empty(&self, r: &Rule) -> io::Result<()> {
        if r.kind != 'D' {
            return Ok(());
        }
        let any = Age { ns: i128::MIN / 2, keep_first: false, by: "mM".into() };
        self.job.each(r, |p| {
            let n = self.job.root.entry(p)?;
            if n.is_dir() { self.folder(&n, p, &any, false, 0) } else { Ok(()) }
        })
    }

    pub fn clean(&self, r: &Rule) -> io::Result<()> {
        let Some(age) = &r.age else { return Ok(()) };
        match r.kind {
            'r' | 'R' => self.job.each(r, |p| {
                if self.rules.iter().any(|r| r.kind == 'x' && r.covers(&p.to_string_lossy())) {
                    return Ok(());
                }
                let (dir, name) = self.job.root.parent(p, false, false)?;
                let n = dir.child(&name)?;
                if n.is_dir() && r.kind == 'R' {
                    self.folder(&n, p, age, age.keep_first, 0)?;
                }
                if age.keep_first && n.is_dir() || !self.old(&stamps(&n)?, n.is_dir(), age) {
                    return Ok(());
                }
                let flags = if n.is_dir() { AtFlags::REMOVEDIR } else { AtFlags::empty() };
                self.delete(&dir, &name, flags, p)
            }),
            'd' | 'D' | 'v' | 'q' | 'Q' | 'C' | 'e' | 'x' | 'X' => self.job.each(r, |p| {
                let n = self.job.root.entry(p)?;
                if n.is_dir() { self.folder(&n, p, age, age.keep_first, 0) } else { Ok(()) }
            }),
            _ => Ok(()),
        }
    }

    fn folder(&self, dir: &Node, path: &Path, age: &Age, keep_level: bool, depth: usize) -> io::Result<()> {
        if depth > DEPTH {
            return Err(io::Error::other(format!("{}: nested too deeply", path.display())));
        }
        let fd = dir.open_quietly()?;
        // A program that locks a folder keeps it from being cleaned.
        if locked(&fd) {
            return Ok(());
        }
        let before = stamps(dir)?;
        let mut result = Ok(());
        let mut deleted = false;
        for name in crate::path::names(fd.as_fd())? {
            let p = path.join(&name);
            match self.entry(dir, &name, &p, age, keep_level, depth) {
                Ok(gone) => deleted |= gone,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => {
                    eprintln!("{}: {e}", p.display());
                    result = Err(io::Error::other("not everything could be cleaned"));
                }
            }
        }
        if deleted && !self.job.dry {
            // Our own deleting shouldn't make the folder look used.
            let t = |t: StatxTimestamp| Timespec { tv_sec: t.tv_sec, tv_nsec: t.tv_nsec as _ };
            let _ = rustix::fs::futimens(&fd, &Timestamps { last_access: t(before.stx_atime), last_modification: t(before.stx_mtime) });
        }
        result
    }

    /// Cleans one entry; true if it's gone.
    fn entry(&self, dir: &Node, name: &OsStr, path: &Path, age: &Age, keep: bool, depth: usize) -> io::Result<bool> {
        // A path with a line of its own is that line's business. X only
        // protects the folder itself, not what's in it.
        let text = path.to_string_lossy();
        let mut keep_dir = keep;
        for r in self.rules.iter().filter(|r| r.covers(&text)) {
            if r.kind != 'X' {
                return Ok(false);
            }
            keep_dir = true;
        }
        let n = dir.child(name)?;
        let st = stamps(&n)?;
        if n.stat.st_dev != dir.stat.st_dev || st.stx_attributes.contains(StatxAttributes::MOUNT_ROOT) {
            return Ok(false);
        }
        if n.is_dir() {
            if depth == 0 && name == "lost+found" && n.stat.st_uid == 0 {
                return Ok(false);
            }
            self.folder(&n, path, age, false, depth + 1)?;
            // The times from before we emptied it.
            if keep_dir || !self.old(&st, true, age) || locked(&n.open_quietly()?) {
                return Ok(false);
            }
            if self.job.dry && !n.names()?.is_empty() {
                return Ok(false);
            }
            return self.delete(dir, name, AtFlags::REMOVEDIR, path).map(|()| true);
        }
        // The sticky bit on a file means keep it.
        if keep_dir || n.mode() & 0o1000 != 0 {
            return Ok(false);
        }
        match n.kind() {
            FileType::CharacterDevice | FileType::BlockDevice => return Ok(false),
            FileType::Socket if self.sockets.as_ref().is_none_or(|s| s.iter().any(|s| *s == text)) => return Ok(false),
            _ => {}
        }
        if !self.old(&st, false, age) {
            return Ok(false);
        }
        if n.kind() == FileType::RegularFile && locked(&n.open_quietly()?) {
            return Ok(false);
        }
        self.delete(dir, name, AtFlags::empty(), path).map(|()| true)
    }

    fn delete(&self, dir: &Node, name: &OsStr, flags: AtFlags, path: &Path) -> io::Result<()> {
        self.job.act(|| format!("delete {}", path.display()), || match rustix::fs::unlinkat(&dir.fd, name, flags) {
            Err(Errno::NOENT | Errno::NOTEMPTY | Errno::EXIST | Errno::BUSY) => Ok(()),
            r => Ok(r?),
        })
    }

    /// Whether every time that counts is further back than the age.
    fn old(&self, st: &Statx, dir: bool, age: &Age) -> bool {
        let limit = self.now - age.ns;
        let times = [('a', st.stx_atime, StatxFlags::ATIME), ('b', st.stx_btime, StatxFlags::BTIME), ('c', st.stx_ctime, StatxFlags::CTIME), ('m', st.stx_mtime, StatxFlags::MTIME)];
        let mut count = times.iter().filter(|(c, _, flag)| age.by.contains(if dir { c.to_ascii_uppercase() } else { *c }) && st.stx_mask & flag.bits() != 0).peekable();
        // "a:1w" names no time for folders, so those stay.
        count.peek().is_some() && count.all(|(_, t, _)| (t.tv_sec as i128 * 1_000_000_000 + t.tv_nsec as i128) < limit)
    }
}

fn stamps(n: &Node) -> io::Result<Statx> {
    Ok(rustix::fs::statx(&n.fd, c"", AtFlags::EMPTY_PATH | AtFlags::NO_AUTOMOUNT, StatxFlags::BASIC_STATS | StatxFlags::BTIME)?)
}

/// Whether some program holds a lock on it. Ours lasts until `fd` closes.
fn locked(fd: &OwnedFd) -> bool {
    rustix::fs::flock(fd, FlockOperation::NonBlockingLockExclusive) == Err(Errno::WOULDBLOCK)
}
