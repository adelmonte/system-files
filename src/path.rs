//! Getting to a file without being led astray.
//!
//! These programs run as root in folders others can write to. Every path is
//! opened one part at a time, relative to the folder before it, and a step
//! from something an ordinary user owns to something another user owns is
//! refused: that user could have put a link there to steer us.

use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, RawMode, Stat, StatxAttributes, StatxFlags};
use rustix::io::Errno;
use std::ffi::{CStr, CString, OsStr, OsString};
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::Path;
use std::rc::Rc;

/// Something that exists, held open so it can't be swapped for another.
#[derive(Clone)]
pub struct Node {
    pub fd: Rc<OwnedFd>,
    pub stat: Stat,
    from: Option<(Rc<OwnedFd>, OsString)>,
}

pub struct Root {
    top: Node,
}

const HOLD: OFlags = OFlags::PATH.union(OFlags::NOFOLLOW).union(OFlags::CLOEXEC);

pub fn unsafe_step(what: &OsStr) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, format!("not going from another user's folder or link to {}", what.display()))
}

fn safe(from: u32, to: u32) -> bool {
    from == 0 || from == to
}

impl Root {
    pub fn open(path: &Path) -> io::Result<Root> {
        let fd = rustix::fs::open(path, OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty())?;
        let stat = rustix::fs::fstat(&fd)?;
        Ok(Root { top: Node { fd: Rc::new(fd), stat, from: None } })
    }

    /// Opens `path`. With `follow`, a link at its very end is followed too.
    pub fn walk(&self, path: &Path, follow: bool) -> io::Result<Node> {
        self.go(path, follow, None)
    }

    /// Opens `path` itself, whoever owns it, as long as the way there is safe.
    pub fn entry(&self, path: &Path) -> io::Result<Node> {
        if path == Path::new("/") {
            return Ok(self.top.clone());
        }
        let (dir, name) = self.parent(path, false, false)?;
        dir.child(&name)
    }

    /// The folder `path` is in, and its name there. `make` creates missing
    /// folders on the way, and `replace` also those with a file in their place.
    pub fn parent(&self, path: &Path, make: bool, replace: bool) -> io::Result<(Node, OsString)> {
        let name = path.file_name().ok_or_else(|| io::Error::other("the root folder itself"))?.to_owned();
        let dir = self.go(path.parent().unwrap_or(Path::new("/")), true, make.then_some(replace))?;
        if !dir.is_dir() {
            return Err(Errno::NOTDIR.into());
        }
        Ok((dir, name))
    }

    fn go(&self, path: &Path, follow: bool, make: Option<bool>) -> io::Result<Node> {
        let split = |p: &[u8]| p.split(|b| *b == b'/').filter(|c| !c.is_empty() && *c != b".").map(|c| OsString::from_vec(c.to_vec())).rev().collect::<Vec<_>>();
        let mut todo = split(path.as_os_str().as_bytes());
        // How much of `todo` is the path's own, and not from a link: only that
        // may be created.
        let mut own = todo.len();
        let mut stack = vec![self.top.clone()];
        // Who owns the last thing passed, a followed link included.
        let mut owner = self.top.stat.st_uid;
        let mut links = 0;
        while let Some(name) = todo.pop() {
            let ours = todo.len() < own;
            own = own.min(todo.len());
            let here = stack.last().unwrap();
            if name == ".." {
                if stack.len() > 1 {
                    stack.pop();
                }
                let uid = stack.last().unwrap().stat.st_uid;
                if !safe(owner, uid) {
                    return Err(unsafe_step(&name));
                }
                owner = uid;
                continue;
            }
            let mut next = here.child(&name);
            if let Some(replace) = make.filter(|_| ours) {
                let me = rustix::process::geteuid().as_raw();
                if replace && next.as_ref().is_ok_and(|n| !n.is_dir()) && !here.leads_to_dir(&name) {
                    if !safe(owner, me) {
                        return Err(unsafe_step(&name));
                    }
                    here.remove(&name)?;
                    next = here.child(&name);
                }
                if next.as_ref().is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
                    // It would be ours, in a folder that isn't.
                    if !safe(owner, me) {
                        return Err(unsafe_step(&name));
                    }
                    match rustix::fs::mkdirat(&here.fd, &name, Mode::from_raw_mode(0o755)) {
                        Ok(()) => {
                            // Root's and 0755, whatever a set-group-ID parent makes of it.
                            next = here.child(&name);
                            if let Ok(n) = &next {
                                n.chown(Some(me), Some(rustix::process::getegid().as_raw()))?;
                                n.chmod(0o755)?;
                            }
                        }
                        Err(Errno::EXIST) => next = here.child(&name),
                        Err(e) => return Err(e.into()),
                    }
                }
            }
            let next = next?;
            if !safe(owner, next.stat.st_uid) {
                return Err(unsafe_step(&name));
            }
            owner = next.stat.st_uid;
            if next.is_link() && (follow || !todo.is_empty()) {
                links += 1;
                if links > 40 {
                    return Err(Errno::LOOP.into());
                }
                let target = next.link_target()?;
                if target.as_bytes().starts_with(b"/") {
                    stack.truncate(1);
                    if !safe(owner, self.top.stat.st_uid) && split(target.as_bytes()).is_empty() {
                        return Err(unsafe_step(&name));
                    }
                }
                todo.extend(split(target.as_bytes()));
                continue;
            }
            stack.push(next);
        }
        Ok(stack.pop().unwrap())
    }

    /// Everything that matches a shell-style pattern.
    pub fn glob(&self, pattern: &str) -> Vec<String> {
        let mut out = vec![];
        for p in braces(pattern) {
            let parts: Vec<&str> = p.split('/').filter(|c| !c.is_empty()).collect();
            self.glob_from(String::new(), &parts, &mut out);
        }
        out.sort();
        out.dedup();
        out
    }

    fn glob_from(&self, so_far: String, parts: &[&str], out: &mut Vec<String>) {
        let Some((part, rest)) = parts.split_first() else {
            // Only whether it's there: whoever uses it checks who owns it.
            if so_far.is_empty() || self.parent(Path::new(&so_far), false, false).is_ok_and(|(dir, name)| dir.child(&name).is_ok()) {
                out.push(if so_far.is_empty() { "/".into() } else { so_far });
            }
            return;
        };
        if !is_glob(part) {
            return self.glob_from(format!("{so_far}/{part}"), rest, out);
        }
        let Ok(dir) = self.walk(Path::new(if so_far.is_empty() { "/" } else { &so_far }), true) else { return };
        let Ok(names) = dir.names() else { return };
        for n in names.iter().filter_map(|n| n.to_str()).filter(|n| fnmatch(part, n)) {
            self.glob_from(format!("{so_far}/{n}"), rest, out);
        }
    }
}

impl Node {
    pub fn kind(&self) -> FileType {
        FileType::from_raw_mode(self.stat.st_mode)
    }

    pub fn is_dir(&self) -> bool {
        self.kind() == FileType::Directory
    }

    pub fn is_link(&self) -> bool {
        self.kind() == FileType::Symlink
    }

    fn leads_to_dir(&self, name: &OsStr) -> bool {
        rustix::fs::openat(&self.fd, name, OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty()).is_ok()
    }

    pub fn mode(&self) -> RawMode {
        self.stat.st_mode & 0o7777
    }

    /// An entry of this folder, itself even when it's a link.
    pub fn child(&self, name: &OsStr) -> io::Result<Node> {
        let fd = rustix::fs::openat(&self.fd, name, HOLD, Mode::empty())?;
        let stat = rustix::fs::fstat(&fd)?;
        Ok(Node { fd: Rc::new(fd), stat, from: Some((self.fd.clone(), name.to_owned())) })
    }

    pub fn link_target(&self) -> io::Result<OsString> {
        let t = rustix::fs::readlinkat(&self.fd, c"", vec![])?;
        Ok(OsString::from_vec(t.into_bytes()))
    }

    /// Opens it for reading or writing: a held one can only be looked at.
    pub fn open(&self, flags: OFlags) -> io::Result<OwnedFd> {
        let flags = flags | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY;
        if self.is_dir() {
            return Ok(rustix::fs::openat(&self.fd, c".", flags | OFlags::DIRECTORY, Mode::empty())?);
        }
        let (dir, name) = self.from.as_ref().ok_or(Errno::ISDIR)?;
        let fd = rustix::fs::openat(dir, name, flags, Mode::empty())?;
        let st = rustix::fs::fstat(&fd)?;
        if (st.st_dev, st.st_ino) != (self.stat.st_dev, self.stat.st_ino) {
            return Err(io::Error::other("was replaced while it was being opened"));
        }
        Ok(fd)
    }

    pub fn names(&self) -> io::Result<Vec<OsString>> {
        names(self.open_quietly()?.as_fd())
    }

    /// Opened without counting as a use, where that's allowed.
    pub fn open_quietly(&self) -> io::Result<OwnedFd> {
        self.open(OFlags::RDONLY | OFlags::NOATIME).or_else(|_| self.open(OFlags::RDONLY))
    }

    /// Whether another file system starts here.
    pub fn is_mount(&self) -> io::Result<bool> {
        let st = rustix::fs::statx(&self.fd, c"", AtFlags::EMPTY_PATH | AtFlags::NO_AUTOMOUNT, StatxFlags::BASIC_STATS)?;
        Ok(st.stx_attributes_mask.contains(StatxAttributes::MOUNT_ROOT) && st.stx_attributes.contains(StatxAttributes::MOUNT_ROOT))
    }

    pub fn chown(&self, uid: Option<u32>, gid: Option<u32>) -> io::Result<()> {
        let uid = uid.map(rustix::fs::Uid::from_raw);
        let gid = gid.map(rustix::fs::Gid::from_raw);
        Ok(rustix::fs::chownat(&self.fd, c"", uid, gid, AtFlags::EMPTY_PATH)?)
    }

    pub fn chmod(&self, mode: RawMode) -> io::Result<()> {
        // fchmodat2 (Linux 6.6), so that /proc needn't be mounted.
        let r = unsafe { libc::syscall(452, self.fd.as_raw_fd(), c"".as_ptr(), mode, libc::AT_EMPTY_PATH) };
        if r == 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        if !matches!(e.raw_os_error(), Some(libc::ENOSYS | libc::EPERM)) {
            return Err(e);
        }
        Ok(rustix::fs::chmod(format!("/proc/self/fd/{}", self.fd.as_raw_fd()), Mode::from_raw_mode(mode))?)
    }

    /// Deletes an entry of this folder and everything in it, never crossing
    /// into another file system.
    pub fn remove(&self, name: &OsStr) -> io::Result<()> {
        match rustix::fs::unlinkat(&self.fd, name, AtFlags::empty()) {
            Ok(()) | Err(Errno::NOENT) => return Ok(()),
            Err(Errno::ISDIR | Errno::PERM) => {}
            Err(e) => return Err(e.into()),
        }
        let node = self.child(name)?;
        if !node.is_dir() {
            return Err(Errno::PERM.into());
        }
        if node.stat.st_dev != self.stat.st_dev || node.is_mount()? {
            return Err(Errno::BUSY.into());
        }
        node.empty()?;
        match rustix::fs::unlinkat(&self.fd, name, AtFlags::REMOVEDIR) {
            Ok(()) | Err(Errno::NOENT) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    /// Deletes everything in this folder. One failure doesn't stop the rest.
    pub fn empty(&self) -> io::Result<()> {
        let mut result = Ok(());
        for n in self.names()? {
            if let Err(e) = self.remove(&n) {
                result = Err(io::Error::new(e.kind(), format!("{}: {e}", n.display())));
            }
        }
        result
    }
}

pub fn names(dir: BorrowedFd) -> io::Result<Vec<OsString>> {
    let mut out = vec![];
    for e in Dir::read_from(dir)? {
        let e = e?;
        let n = e.file_name().to_bytes();
        if n != b"." && n != b".." {
            out.push(OsString::from_vec(n.to_vec()));
        }
    }
    out.sort();
    Ok(out)
}

pub fn is_glob(s: &str) -> bool {
    s.contains(['*', '?', '[', '{'])
}

/// One path (or part of one) against one pattern without braces.
pub fn fnmatch(pattern: &str, name: &str) -> bool {
    let (Ok(p), Ok(n)) = (CString::new(pattern), CString::new(name)) else { return false };
    let m = |p: &CStr, n: &CStr| unsafe { libc::fnmatch(p.as_ptr(), n.as_ptr(), libc::FNM_PATHNAME | libc::FNM_PERIOD) == 0 };
    m(&p, &n)
}

/// "/a/{b,c}" is "/a/b" and "/a/c".
pub fn braces(pattern: &str) -> Vec<String> {
    let whole = || vec![pattern.to_string()];
    let Some(open) = pattern.find('{') else { return whole() };
    let (mut depth, mut cuts, mut close) = (0, vec![open], None);
    for (i, c) in pattern.char_indices().skip_while(|(i, _)| *i < open) {
        match c {
            '{' => depth += 1,
            '}' => depth -= 1,
            ',' if depth == 1 => cuts.push(i),
            _ => {}
        }
        if depth == 0 {
            close = Some(i);
            break;
        }
    }
    let Some(close) = close else { return whole() };
    cuts.push(close);
    let (before, after) = (&pattern[..open], &pattern[close + 1..]);
    cuts.windows(2).flat_map(|w| braces(&format!("{before}{}{after}", &pattern[w[0] + 1..w[1]]))).collect()
}

/// The current time as the file system counts it.
pub fn now_ns() -> i128 {
    let t = rustix::time::clock_gettime(rustix::time::ClockId::Realtime);
    t.tv_sec as i128 * 1_000_000_000 + t.tv_nsec as i128
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brace_patterns() {
        assert_eq!(braces("/a/{b,c}/d"), ["/a/b/d", "/a/c/d"]);
        assert_eq!(braces("/{a,b{1,2}}"), ["/a", "/b1", "/b2"]);
        assert_eq!(braces("/a{b"), ["/a{b"]);
    }

    #[test]
    fn stars_stop_at_slashes_and_dots() {
        assert!(fnmatch("/tmp/.X[0-9]*-lock", "/tmp/.X0-lock"));
        assert!(!fnmatch("/tmp/*", "/tmp/a/b"));
        assert!(!fnmatch("/tmp/*", "/tmp/.hidden"));
    }
}
