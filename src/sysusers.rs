//! esysusers: adding system users and groups to the account files.
//!
//! Only ever adds: a user or group that exists is left as it is, and lines
//! this doesn't understand are carried over untouched.

use crate::conf::{self, Source};
use std::collections::BTreeSet;
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt, fchown};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq)]
enum Id {
    Any,
    Number(u32),
    /// The owner of this file.
    Path(String),
}

#[derive(Clone, Debug, PartialEq)]
enum Group {
    Own,
    Id(u32),
    Name(String),
}

#[derive(Clone, Debug, PartialEq)]
struct User {
    name: String,
    id: Id,
    group: Group,
    comment: String,
    home: String,
    shell: String,
    locked: bool,
}

#[derive(Default)]
pub struct Wanted {
    users: Vec<User>,
    groups: Vec<(String, Id)>,
    members: Vec<(String, String)>,
    ranges: Vec<(u32, u32)>,
    pub bad: usize,
}

/// The four account files. A missing one is None.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Files {
    pub passwd: Option<String>,
    pub shadow: Option<String>,
    pub group: Option<String>,
    pub gshadow: Option<String>,
}

/// What came out of the lists: the new files, what changed, what couldn't.
pub struct Change {
    pub files: Files,
    pub said: Vec<String>,
    pub failed: Vec<String>,
}

pub fn read(sources: &[Source], root: &Path) -> Wanted {
    let mut w = Wanted::default();
    for s in sources {
        for (n, line) in conf::lines(&s.text) {
            if let Err(e) = w.line(line, root, &format!("{}:{n}", s.name)) {
                eprintln!("{}:{n}: {e}", s.name);
                w.bad += 1;
            }
        }
    }
    // Users and groups only named in m lines are wanted too.
    for (user, group) in w.members.clone() {
        if !w.users.iter().any(|u| u.name == user) {
            w.users.push(User { name: user, id: Id::Any, group: Group::Own, comment: String::new(), home: String::new(), shell: String::new(), locked: false });
        }
        if !w.groups.iter().any(|(g, _)| *g == group) && !w.users.iter().any(|u| u.name == group && u.group == Group::Own) {
            w.groups.push((group, Id::Any));
        }
    }
    w
}

impl Wanted {
    fn line(&mut self, line: &str, root: &Path, origin: &str) -> Result<(), String> {
        let (f, rest) = conf::fields(line, 6)?;
        if !rest.is_empty() {
            return Err("too many fields".into());
        }
        let field = |i: usize| f.get(i).map(String::as_str).filter(|v| !v.is_empty() && *v != "-").map(|v| conf::expand(v, root)).transpose();
        let name = field(1)?;
        let id = field(2)?;
        if !f[0].starts_with('u') && (3..6).any(|i| f.get(i).is_some_and(|v| !v.is_empty() && v != "-")) {
            return Err(format!("{} lines take no comment, home or shell", f[0]));
        }
        let named = || {
            let n = name.clone().ok_or("no name")?;
            if valid_name(&n) { Ok(n) } else { Err(format!("{n} isn't a valid name")) }
        };
        match f[0].as_str() {
            "u" | "u!" => {
                let (id, group) = match id {
                    Some(v) if !v.starts_with('/') && v.contains(':') => {
                        let (u, g) = v.split_once(':').unwrap();
                        let group = match g.parse() {
                            Ok(n) => Group::Id(checked(n)?),
                            Err(_) if valid_name(g) => Group::Name(g.into()),
                            Err(_) => return Err(format!("{g} isn't a group")),
                        };
                        (if u == "-" { Id::Any } else { number(u)? }, group)
                    }
                    v => (one_id(v)?, Group::Own),
                };
                let text = |i: usize, what: &str| -> Result<String, String> {
                    let v = field(i)?.unwrap_or_default();
                    if v.contains([':', '\n', '\0']) { Err(format!("the {what} can't contain that")) } else { Ok(v) }
                };
                let u = User { name: named()?, id, group, comment: text(3, "comment")?, home: text(4, "home")?, shell: text(5, "shell")?, locked: f[0] == "u!" };
                if [&u.home, &u.shell].iter().any(|p| !p.is_empty() && !p.starts_with('/')) {
                    return Err("home and shell have to be full paths".into());
                }
                match self.users.iter().find(|o| o.name == u.name) {
                    Some(o) if *o != u => eprintln!("{origin}: user {} is already set by an earlier line, ignored", u.name),
                    Some(_) => {}
                    None => self.users.push(u),
                }
            }
            "g" => {
                let g = (named()?, one_id(id)?);
                match self.groups.iter().find(|o| o.0 == g.0) {
                    Some(o) if *o != g => eprintln!("{origin}: group {} is already set by an earlier line, ignored", g.0),
                    Some(_) => {}
                    None => self.groups.push(g),
                }
            }
            "m" => {
                let g = id.filter(|g| valid_name(g)).ok_or("no valid group to join")?;
                let m = (named()?, g);
                if !self.members.contains(&m) {
                    self.members.push(m);
                }
            }
            "r" => {
                let r = id.ok_or("no range")?;
                let (a, b) = r.split_once('-').unwrap_or((&r, &r));
                let (a, b) = (a.parse().map_err(|_| "not a range")?, b.parse().map_err(|_| "not a range")?);
                if a > b || checked(b).is_err() || name.is_some() {
                    return Err("not a range".into());
                }
                self.ranges.push((a, b));
            }
            t => return Err(format!("unknown type {t}")),
        }
        Ok(())
    }

    /// What the files should become. `owner` gives a path's user and group;
    /// `today` is in days since 1970, as shadow counts them.
    pub fn apply(&self, old: &Files, owner: &dyn Fn(&str) -> Option<(u32, u32)>, today: i64) -> Result<Change, String> {
        let mut said = vec![];
        let mut failed = vec![];
        let mut users = entries(old.passwd.as_deref());
        let mut groups = entries(old.group.as_deref());
        let mut new = old.clone();
        let asked = self.groups.iter().map(|g| &g.1).chain(self.users.iter().map(|u| &u.id)).filter_map(|id| if let Id::Number(n) = id { Some(*n) } else { None }).collect();
        let pool = Pool { ranges: if self.ranges.is_empty() { vec![(100, 999)] } else { self.ranges.clone() }, asked };

        let add_group = |name: &str, id: &Id, users: &[(String, u32)], groups: &mut Vec<(String, u32)>, new: &mut Files, said: &mut Vec<String>| -> Result<u32, String> {
            if let Some((_, gid)) = groups.iter().find(|(n, _)| n == name) {
                return Ok(*gid);
            }
            let free = |g: u32| !groups.iter().any(|(_, o)| *o == g);
            let wanted = match id {
                Id::Number(n) => Some(*n),
                Id::Path(p) => owner(p).map(|o| o.1).filter(|g| *g != 0),
                // The number its user has.
                Id::Any => users.iter().find(|(n, _)| n == name).map(|(_, u)| *u),
            };
            let gid = match wanted {
                Some(g) if free(g) => g,
                w => {
                    if let (Some(g), false) = (w, *id == Id::Any) {
                        said.push(format!("group {name} should be {g}, but that's taken"));
                    }
                    pool.pick(users, groups).ok_or_else(|| format!("no free number for group {name}"))?
                }
            };
            groups.push((name.into(), gid));
            add(&mut new.group, name, &format!("{name}:x:{gid}:"));
            add(&mut new.gshadow, name, &format!("{name}:!*::"));
            said.push(format!("group {name} ({gid}) created"));
            Ok(gid)
        };

        // Groups with a number of their own go before those that take any.
        let mut order: Vec<&(String, Id)> = self.groups.iter().collect();
        order.sort_by_key(|(_, id)| *id == Id::Any);
        for (name, id) in order {
            add_group(name, id, &users, &mut groups, &mut new, &mut said)?;
        }
        let mut order: Vec<&User> = self.users.iter().collect();
        order.sort_by_key(|u| u.id == Id::Any);
        for u in order {
            if users.iter().any(|(n, _)| *n == u.name) {
                continue;
            }
            let wanted = match &u.id {
                Id::Number(n) => Some(*n),
                Id::Path(p) => owner(p).map(|o| o.0).filter(|n| *n != 0),
                Id::Any => None,
            };
            let gid = match &u.group {
                Group::Own => {
                    let id = match (&u.id, wanted) {
                        (Id::Path(p), _) => Id::Path(p.clone()),
                        (_, Some(n)) => Id::Number(n),
                        _ => Id::Any,
                    };
                    add_group(&u.name, &id, &users, &mut groups, &mut new, &mut said)?
                }
                Group::Id(g) if groups.iter().any(|(_, o)| o == g) => *g,
                Group::Name(g) if groups.iter().any(|(n, _)| n == g) => groups.iter().find(|(n, _)| n == g).unwrap().1,
                Group::Id(_) | Group::Name(_) => {
                    failed.push(format!("user {} not created: its group doesn't exist", u.name));
                    continue;
                }
            };
            let free = |n: u32| !users.iter().any(|(_, o)| *o == n);
            // Without a number asked for, the group's, so the two match.
            let uid = match wanted {
                Some(n) if free(n) => n,
                w => {
                    if let Some(n) = w {
                        said.push(format!("user {} should be {n}, but that's taken", u.name));
                    }
                    let own = u.group == Group::Own && gid != 0 && free(gid);
                    if own { gid } else { pool.pick(&users, &groups).ok_or_else(|| format!("no free number for user {}", u.name))? }
                }
            };
            let or = |v: &str, d: &str| if v.is_empty() { d.to_string() } else { v.to_string() };
            let home = or(&u.home, "/");
            let shell = or(&u.shell, if uid == 0 { "/bin/sh" } else { "/usr/bin/nologin" });
            users.push((u.name.clone(), uid));
            add(&mut new.passwd, &u.name, &format!("{}:x:{uid}:{gid}:{}:{home}:{shell}", u.name, u.comment));
            add(&mut new.shadow, &u.name, &format!("{}:!*:{today}::::{}:", u.name, if u.locked { ":1" } else { ":" }));
            said.push(format!("user {} ({uid}) created", u.name));
        }
        for (user, group) in &self.members {
            let joined = join(&mut new.group, group, user);
            join(&mut new.gshadow, group, user);
            if joined {
                said.push(format!("user {user} added to group {group}"));
            }
        }
        Ok(Change { files: new, said, failed })
    }
}

struct Pool {
    ranges: Vec<(u32, u32)>,
    /// Numbers some line asks for by name.
    asked: BTreeSet<u32>,
}

impl Pool {
    /// The highest number no user and no group has.
    fn pick(&self, users: &[(String, u32)], groups: &[(String, u32)]) -> Option<u32> {
        let taken: BTreeSet<u32> = users.iter().chain(groups).map(|(_, n)| *n).chain(self.asked.iter().copied()).collect();
        self.ranges.iter().rev().find_map(|(a, b)| (*a..=*b).rev().find(|n| *n != 0 && checked(*n).is_ok() && !taken.contains(n)))
    }
}

fn valid_name(n: &str) -> bool {
    let first = n.bytes().next().is_some_and(|b| b.is_ascii_alphabetic() || b == b'_');
    first && n.len() <= 31 && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// 65535 and 4294967295 mean "no id" to the kernel.
fn checked(n: u32) -> Result<u32, String> {
    if n == 65535 || n == u32::MAX { Err(format!("{n} can't be used")) } else { Ok(n) }
}

fn number(s: &str) -> Result<Id, String> {
    Ok(Id::Number(checked(s.parse().map_err(|_| format!("{s} isn't a number"))?)?))
}

fn one_id(v: Option<String>) -> Result<Id, String> {
    match v {
        None => Ok(Id::Any),
        Some(p) if p.starts_with('/') => Ok(Id::Path(p)),
        Some(n) => number(&n),
    }
}

/// Names and numbers of a passwd or group file.
fn entries(text: Option<&str>) -> Vec<(String, u32)> {
    text.unwrap_or_default().lines().filter_map(|l| {
        let mut f = l.split(':');
        Some((f.next()?.to_string(), f.nth(1)?.parse().ok()?))
    }).collect()
}

/// Puts a line in, instead of a leftover one for the same name, and before
/// NIS lines ("+"), which have to stay last.
fn add(file: &mut Option<String>, name: &str, line: &str) {
    let text = file.take().unwrap_or_default();
    let mut lines: Vec<&str> = text.lines().filter(|l| l.split(':').next() != Some(name)).collect();
    let at = lines.iter().position(|l| l.starts_with(['+', '-'])).unwrap_or(lines.len());
    lines.insert(at, line);
    *file = Some(lines.join("\n") + "\n");
}

fn join(file: &mut Option<String>, group: &str, user: &str) -> bool {
    let Some(text) = file else { return false };
    let mut changed = false;
    let lines: Vec<String> = text.lines().map(|l| {
        let mut f: Vec<&str> = l.split(':').collect();
        if f.len() != 4 || f[0] != group || f[3].split(',').any(|m| m == user) {
            return l.to_string();
        }
        changed = true;
        let all = if f[3].is_empty() { user.to_string() } else { format!("{},{user}", f[3]) };
        f[3] = &all;
        f.join(":")
    }).collect();
    if changed {
        *text = lines.join("\n") + "\n";
    }
    changed
}

/// Reads, changes and writes the files under `root`, holding the lock that
/// useradd and passwd take too.
pub fn run(w: &Wanted, root: &Path, dry: bool) -> Result<Change, String> {
    let etc = root.join("etc");
    let _lock = if dry { None } else { Some(lock(&etc)?) };
    let get = |n: &str| match std::fs::read_to_string(etc.join(n)) {
        Ok(t) => Ok(Some(t)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) if dry && n.contains("shadow") => Ok(None),
        Err(e) => Err(format!("{}: {e}", etc.join(n).display())),
    };
    let old = Files { passwd: get("passwd")?, shadow: get("shadow")?, group: get("group")?, gshadow: get("gshadow")? };
    let owner = |p: &str| std::fs::symlink_metadata(root.join(p.trim_start_matches('/'))).ok().map(|m| (m.uid(), m.gid()));
    let now = std::env::var("SOURCE_DATE_EPOCH").ok().and_then(|s| s.parse().ok());
    let now = now.unwrap_or_else(|| std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64));
    let change = w.apply(&old, &owner, now / 86400)?;
    if dry {
        return Ok(change);
    }
    let new = &change.files;
    // All four are written out in full before the first is put in place, and
    // groups go first so that no user points to a missing one.
    let mut ready = vec![];
    for (name, old, new, mode) in [("group", &old.group, &new.group, 0o644), ("gshadow", &old.gshadow, &new.gshadow, 0o600), ("passwd", &old.passwd, &new.passwd, 0o644), ("shadow", &old.shadow, &new.shadow, 0o600)] {
        if let Some(text) = new.as_ref().filter(|_| old != new) {
            let to = etc.join(name);
            let made = replacement(&to, text.as_bytes(), mode).and_then(|tmp| {
                let backup = match std::fs::read(&to) {
                    Ok(b) => Some(replacement(&to, &b, mode)?),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                    Err(e) => return Err(e),
                };
                Ok((tmp, backup))
            });
            match made {
                Ok((tmp, backup)) => ready.push((to, tmp, backup)),
                Err(e) => {
                    for (_, tmp, backup) in &ready {
                        for p in std::iter::once(tmp).chain(backup) {
                            let _ = std::fs::remove_file(p);
                        }
                    }
                    return Err(format!("{}: {e}", to.display()));
                }
            }
        }
    }
    for (to, tmp, backup) in &ready {
        let mut keep = to.clone().into_os_string();
        keep.push("-");
        let moved = match backup {
            Some(b) => std::fs::rename(b, keep),
            None => Ok(()),
        };
        moved.and_then(|()| std::fs::rename(tmp, to)).map_err(|e| format!("{}: {e}", to.display()))?;
    }
    if !ready.is_empty() {
        let _ = std::fs::File::open(&etc).and_then(|d| d.sync_all());
    }
    Ok(change)
}

/// A finished file next to `to`, with its owner and mode.
fn replacement(to: &Path, bytes: &[u8], mode: u32) -> io::Result<PathBuf> {
    let mut n = 0;
    let (path, mut f) = loop {
        let mut p = to.to_path_buf().into_os_string();
        p.push(format!(".new{}.{n}", std::process::id()));
        match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&p) {
            Ok(f) => break (PathBuf::from(p), f),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && n < 100 => n += 1,
            Err(e) => return Err(e),
        }
    };
    let done = (|| {
        f.write_all(bytes)?;
        let (uid, gid, mode) = match std::fs::metadata(to) {
            Ok(m) => (m.uid(), m.gid(), m.mode() & 0o7777),
            Err(_) => (0, 0, mode),
        };
        fchown(&f, Some(uid), Some(gid))?;
        f.set_permissions(std::fs::Permissions::from_mode(mode))?;
        f.sync_all()
    })();
    if let Err(e) = done {
        let _ = std::fs::remove_file(&path);
        return Err(e);
    }
    Ok(path)
}

fn lock(etc: &Path) -> Result<std::fs::File, String> {
    let path = etc.join(".pwd.lock");
    let f = std::fs::OpenOptions::new().write(true).create(true).truncate(false).mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC).open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut l: libc::flock = unsafe { std::mem::zeroed() };
    l.l_type = libc::F_WRLCK as _;
    l.l_whence = libc::SEEK_SET as _;
    for _ in 0..150 {
        if unsafe { libc::fcntl(f.as_raw_fd(), libc::F_SETLK, &l) } == 0 {
            return Ok(f);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    Err("another program is changing the accounts and hasn't finished in 15 seconds".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files() -> Files {
        Files {
            passwd: Some("root:x:0:0::/root:/usr/bin/bash\nuser:x:1000:1000::/home/user:/usr/bin/fish\n".into()),
            shadow: Some("root:hash:1::::::\nuser:hash:1::::::\n".into()),
            group: Some("root:x:0:root\nuser:x:1000:\nwheel:x:998:user\n".into()),
            gshadow: Some("root:::root\nuser:!::\nwheel:!::user\n".into()),
        }
    }

    fn apply(text: &str, old: &Files) -> Files {
        let w = read(&[Source { name: "test".into(), text: text.into() }], Path::new("/"));
        assert_eq!(w.bad, 0);
        w.apply(old, &|p| (p == "/owned").then_some((77, 78)), 20000).unwrap().files
    }

    fn line(file: &Option<String>, name: &str) -> String {
        file.as_ref().unwrap().lines().find(|l| l.starts_with(&format!("{name}:"))).unwrap_or_else(|| panic!("no {name}")).to_string()
    }

    #[test]
    fn what_exists_stays_exactly() {
        assert_eq!(apply("u root 0:0 \"Super User\" /root /bin/zsh\ng wheel 10\nm user wheel", &files()), files());
    }

    #[test]
    fn a_new_user_gets_everything() {
        let f = apply("u! web 33 \"Web server\" /srv/http\nu job", &files());
        assert_eq!(line(&f.passwd, "web"), "web:x:33:33:Web server:/srv/http:/usr/bin/nologin");
        assert_eq!(line(&f.shadow, "web"), "web:!*:20000:::::1:");
        assert_eq!(line(&f.group, "web"), "web:x:33:");
        assert_eq!(line(&f.gshadow, "web"), "web:!*::");
        // 998 is wheel's, 999 is free.
        assert_eq!(line(&f.passwd, "job"), "job:x:999:999::/:/usr/bin/nologin");
        assert_eq!(line(&f.shadow, "job"), "job:!*:20000::::::");
        assert_eq!(f.passwd.unwrap().lines().next(), files().passwd.unwrap().lines().next());
    }

    #[test]
    fn numbers_are_never_shared() {
        let f = apply("u a\nu b\ng c 999\ng d 1000\nu e 1000", &files());
        assert_eq!(line(&f.group, "c"), "c:x:999:");
        let mut ids: Vec<u32> = entries(f.passwd.as_deref()).iter().map(|e| e.1).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), 5);
        let mut ids: Vec<u32> = entries(f.group.as_deref()).iter().map(|e| e.1).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), 8);
    }

    #[test]
    fn groups_by_number_name_and_path() {
        let f = apply("g build 30000\nu b1 -:build\nu b2 401:30000\nu o /owned\nr - 500-510", &files());
        assert_eq!(line(&f.passwd, "b1"), "b1:x:510:30000::/:/usr/bin/nologin");
        assert_eq!(line(&f.passwd, "b2"), "b2:x:401:30000::/:/usr/bin/nologin");
        assert_eq!(line(&f.passwd, "o"), "o:x:77:78::/:/usr/bin/nologin");
        let w = read(&[Source { name: "test".into(), text: "u x -:missing".into() }], Path::new("/"));
        let c = w.apply(&files(), &|_| None, 0).unwrap();
        assert_eq!((c.failed.len(), c.files), (1, files()));
    }

    #[test]
    fn members() {
        let f = apply("m user audio\nm new wheel\nm user wheel", &files());
        assert_eq!(line(&f.group, "audio").rsplit(':').next(), Some("user"));
        assert_eq!(line(&f.group, "wheel"), "wheel:x:998:user,new");
        assert_eq!(line(&f.gshadow, "wheel"), "wheel:!::user,new");
        line(&f.passwd, "new");
    }

    #[test]
    fn odd_lines_survive() {
        let mut old = files();
        old.passwd = Some("root:x:0:0::/root:/bin/sh\n# mine\n+::::::\n".into());
        old.shadow = Some("web:stale:1::::::\n".into());
        let f = apply("u web", &old);
        assert_eq!(f.passwd.unwrap(), "root:x:0:0::/root:/bin/sh\n# mine\nweb:x:999:999::/:/usr/bin/nologin\n+::::::\n");
        assert_eq!(f.shadow.unwrap(), "web:!*:20000::::::\n");
    }

    #[test]
    fn missing_files_are_made() {
        let f = apply("u root 0 - /root\ng tty 5", &Files::default());
        assert_eq!(f.passwd.unwrap(), "root:x:0:0::/root:/bin/sh\n");
        assert_eq!(f.group.unwrap(), "tty:x:5:\nroot:x:0:\n");
    }

    #[test]
    fn bad_lines() {
        for l in ["u", "u 1abc", "u a:b", "g x 65535", "u x 12x", "u x - \"a:b\"", "u x - - relative", "m x", "r - 9-1", "q x", "g x - comment", "u x - - - - -"] {
            assert_eq!(read(&[Source { name: "test".into(), text: l.into() }], Path::new("/")).bad, 1, "{l}");
        }
    }
}
