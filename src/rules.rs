//! One line of a tmpfiles.d list, and which of them apply.

use crate::accounts::Accounts;
use crate::conf::{self, Source};
use crate::path::{braces, fnmatch, is_glob};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq)]
pub struct Perm<T> {
    pub value: T,
    /// ":" in front: only for what gets created, not for what's there already.
    pub only_new: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Age {
    pub ns: i128,
    /// "~" in front: what lies directly in the folder stays.
    pub keep_first: bool,
    /// Which times count, of "abcm" for files and "ABCM" for folders.
    pub by: String,
}

#[derive(Clone, Debug)]
pub struct Rule {
    pub kind: char,
    pub plus: bool,
    pub only_if_source: bool,
    pub may_fail: bool,
    pub replace: bool,
    pub path: String,
    pub mode: Option<Perm<u32>>,
    /// "~" in front of the mode: leave out what the file doesn't have now.
    pub masked: bool,
    pub uid: Option<Perm<u32>>,
    pub gid: Option<Perm<u32>>,
    pub age: Option<Age>,
    pub arg: Option<Vec<u8>>,
    pub origin: String,
    /// Outside what --prefix asks for: only keeps its path from being cleaned.
    pub idle: bool,
}

impl Rule {
    pub fn takes_glob(&self) -> bool {
        "wexXrRzZhHkK".contains(self.kind)
    }

    pub fn is_glob(&self) -> bool {
        self.takes_glob() && is_glob(&self.path)
    }

    pub fn covers(&self, path: &str) -> bool {
        self.path == path || self.is_glob() && braces(&self.path).iter().any(|p| fnmatch(p, path))
    }

    /// What a C line copies.
    pub fn source(&self) -> PathBuf {
        match &self.arg {
            Some(a) => PathBuf::from(OsStr::from_bytes(a)),
            None => PathBuf::from(format!("/usr/share/factory{}", self.path)),
        }
    }

    /// Lines that say what a path is, of which there can be only one.
    fn owns(&self) -> bool {
        "fdDvqQpLcbCwerR".contains(self.kind)
    }

    fn same_as(&self, o: &Rule) -> bool {
        self.kind == o.kind && self.plus == o.plus && self.mode == o.mode && self.masked == o.masked && self.uid == o.uid && self.gid == o.gid && self.age == o.age && self.arg == o.arg
    }

    /// The order of several lines for one path: made first, adjusted last.
    fn rank(&self) -> u8 {
        match self.kind {
            'w' | 'e' => 1,
            'h' | 'H' => 2,
            'x' | 'X' | 'r' | 'R' => 3,
            'z' | 'Z' => 4,
            'k' | 'K' => 5,
            _ => 0,
        }
    }
}

#[derive(Default)]
pub struct Options {
    pub boot: bool,
    pub graceful: bool,
    pub prefix: Vec<String>,
    pub exclude: Vec<String>,
}

pub struct Rules {
    pub list: Vec<Rule>,
    /// Lines that couldn't be used.
    pub bad: usize,
}

/// Reads the lists. What's wrong with a line goes to stderr and the line is
/// left out; the others still count.
pub fn read(sources: &[Source], root: &Path, opts: &Options) -> Rules {
    let accounts = Accounts::read(root);
    let mut list: Vec<Rule> = vec![];
    let mut bad = 0;
    for s in sources {
        for (n, line) in conf::lines(&s.text) {
            let origin = format!("{}:{n}", s.name);
            let mut rule = match parse(line, root, &accounts, opts, &origin) {
                Ok(Some(r)) => r,
                Ok(None) => continue,
                Err(e) => {
                    eprintln!("{origin}: {e}");
                    bad += 1;
                    continue;
                }
            };
            rule.idle = (!opts.prefix.is_empty() && !opts.prefix.iter().any(|p| under(&rule.path, p))) || opts.exclude.iter().any(|p| under(&rule.path, p));
            if let Some(first) = list.iter().find(|r| r.path == rule.path && r.owns() && rule.owns() && r.takes_glob() == rule.takes_glob()) {
                // w+ lines add to a file one after the other.
                let adds = rule.kind == 'w' && rule.plus;
                if !adds && !rule.same_as(first) {
                    eprintln!("{origin}: {} is already set by {}, line ignored", rule.path, first.origin);
                    continue;
                }
                if !adds {
                    continue;
                }
            }
            list.push(rule);
        }
    }
    Rules { list: order(list), bad }
}

fn under(path: &str, prefix: &str) -> bool {
    Path::new(path).starts_with(prefix)
}

/// As listed, but folders before what's in them, one path's lines together,
/// and patterns last.
fn order(list: Vec<Rule>) -> Vec<Rule> {
    let (globs, plain): (Vec<Rule>, Vec<Rule>) = list.into_iter().partition(|r| r.is_glob());
    let mut out = vec![];
    for part in [plain, globs] {
        let mut left: Vec<Option<Rule>> = part.into_iter().map(Some).collect();
        for i in 0..left.len() {
            let Some(path) = left[i].as_ref().map(|r| r.path.clone()) else { continue };
            let mut parents: Vec<Rule> = left.iter_mut().filter(|r| r.as_ref().is_some_and(|r| under(&path, &r.path))).filter_map(Option::take).collect();
            parents.sort_by_key(|r| (Path::new(&r.path).components().count(), r.rank()));
            out.extend(parents);
        }
    }
    out
}

fn parse(line: &str, root: &Path, accounts: &Accounts, opts: &Options, origin: &str) -> Result<Option<Rule>, String> {
    let (f, rest) = conf::fields(line, 6)?;
    if f.len() < 2 {
        return Err("a line needs at least a type and a path".into());
    }
    let mut chars = f[0].chars();
    let kind = chars.next().unwrap();
    let mods = chars.as_str();
    if let Some(c) = mods.chars().find(|c| !"+!-=~^$?".contains(*c)) {
        return Err(format!("unknown modifier {c} in {}", f[0]));
    }
    let has = |c| mods.contains(c);
    if "tTaA".contains(kind) {
        return Err(format!("{kind} lines (extended attributes and access lists) aren't supported"));
    }
    // F is the old way to write f+.
    let (kind, plus) = if kind == 'F' { ('f', true) } else { (kind, has('+')) };
    if !"fwdDevqQpLcbCxXrRzZhHkK".contains(kind) {
        return Err(format!("unknown type {kind}"));
    }
    if plus && !"fwpLcbCkK".contains(kind) {
        return Err(format!("{kind} lines don't take +"));
    }
    if has('?') && kind != 'L' {
        return Err(format!("{kind} lines don't take ?"));
    }
    if (has('~') || has('^')) && !"fw".contains(kind) {
        return Err(format!("{kind} lines don't take ~ or ^"));
    }
    if has('!') && !opts.boot {
        return Ok(None);
    }

    let field = |i: usize| f.get(i).map(String::as_str).filter(|v| !v.is_empty() && *v != "-");
    let path = clean_path(&conf::expand(&f[1], root)?)?;

    let mut masked = false;
    let mut mode = None;
    if let Some(m) = field(2) {
        let digits = m.trim_start_matches([':', '~']);
        let prefix = &m[..m.len() - digits.len()];
        masked = prefix.contains('~');
        let value = u32::from_str_radix(digits, 8).ok().filter(|v| *v <= 0o7777).ok_or_else(|| format!("{m} isn't a file mode"))?;
        mode = Some(Perm { value, only_new: prefix.contains(':') });
    }
    let id = |i: usize, what: &str, find: &dyn Fn(&str) -> Option<u32>| -> Result<Option<Perm<u32>>, String> {
        let Some(v) = field(i) else { return Ok(None) };
        let name = conf::expand(v.strip_prefix(':').unwrap_or(v), root)?;
        let value = find(&name).ok_or_else(|| format!("there is no {what} {name}"))?;
        Ok(Some(Perm { value, only_new: v.starts_with(':') }))
    };
    let ids = id(3, "user", &|n| accounts.uid(n)).and_then(|u| Ok((u, id(4, "group", &|n| accounts.gid(n))?)));
    let (uid, gid) = match ids {
        Ok(v) => v,
        Err(_) if opts.graceful => return Ok(None),
        Err(e) => return Err(e),
    };

    let mut age = field(5).map(parse_age).transpose()?;
    if age.is_some() && !(kind == 'C' || "dDevqQrRxX".contains(kind)) {
        eprintln!("{origin}: {kind} lines take no age, ignored");
        age = None;
    }

    if kind == 'r' && age.as_ref().is_some_and(|a| a.keep_first) {
        return Err("r lines don't take ~ in the age".into());
    }

    let mut arg = None;
    let rest = rest.trim_end();
    if has('^') {
        // Credentials come from whatever started this; without one, no line.
        let Some(dir) = std::env::var_os("CREDENTIALS_DIRECTORY") else { return Ok(None) };
        if rest.is_empty() || rest.contains('/') || rest.starts_with('.') {
            return Err("no credential name".into());
        }
        let Ok(value) = std::fs::read(Path::new(&dir).join(rest)) else { return Ok(None) };
        arg = Some(if has('~') { base64(&value)? } else { value });
    } else if !rest.is_empty() && rest != "-" {
        arg = Some(if has('~') {
            base64(rest.as_bytes())?
        } else {
            let text = conf::expand(rest, root)?;
            if "fw".contains(kind) { conf::unescape(&text)? } else { text.into_bytes() }
        });
        if !"fwLcbChHkK".contains(kind) {
            eprintln!("{origin}: {kind} lines take no argument, ignored");
            arg = None;
        }
    }
    match kind {
        'w' | 'c' | 'b' | 'h' | 'H' | 'k' | 'K' if arg.is_none() => return Err(format!("{kind} lines need an argument")),
        'C' if arg.as_ref().is_some_and(|a| a[0] != b'/') => return Err("what to copy has to be a full path".into()),
        'r' | 'R' | 'D' | 'e' if path == "/" => return Err("not deleting from the root folder".into()),
        _ if path == "/" && age.is_some() => return Err("not cleaning the root folder".into()),
        _ => {}
    }
    let rule = Rule { kind, plus, only_if_source: has('?'), may_fail: has('-'), replace: has('='), path, mode, masked, uid, gid, age, arg, origin: origin.into(), idle: false };
    // Nothing to copy: what it belongs to isn't installed. A later line for
    // the path may still have something.
    if kind == 'C' && root.join(rule.source().strip_prefix("/").unwrap()).symlink_metadata().is_err() {
        return Ok(None);
    }
    Ok(Some(rule))
}

fn clean_path(p: &str) -> Result<String, String> {
    if !p.starts_with('/') {
        return Err(format!("{p} isn't a full path"));
    }
    if p.contains('\0') || p.split('/').any(|c| c == "..") {
        return Err(format!("{p} isn't a plain path"));
    }
    let parts: Vec<&str> = p.split('/').filter(|c| !c.is_empty() && *c != ".").collect();
    // /var/run is a link to /run, which may not be there yet.
    let parts = if parts.starts_with(&["var", "run"]) && parts.len() > 2 { &parts[1..] } else { &parts[..] };
    Ok(format!("/{}", parts.join("/")))
}

/// "10d", "1h30m", "a:1w", "~abmA:2h", "0".
pub fn parse_age(s: &str) -> Result<Age, String> {
    let bad = || format!("{s} isn't an age");
    let (keep_first, t) = match s.strip_prefix('~') {
        Some(t) => (true, t),
        None => (false, s),
    };
    let (by, mut t) = match t.split_once(':') {
        Some((by, t)) if !by.is_empty() && by.chars().all(|c| "abcmABCM".contains(c)) => (by, t),
        Some(_) => return Err(bad()),
        None => ("abcmABM", t),
    };
    if t.is_empty() {
        return Err(bad());
    }
    let mut ns = 0i128;
    while !t.is_empty() {
        let digits = t.len() - t.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        let n: u64 = t[..digits].parse().map_err(|_| bad())?;
        t = t[digits..].trim_start();
        let letters = t.len() - t.trim_start_matches(|c: char| c.is_ascii_alphabetic()).len();
        let unit: i128 = match &t[..letters] {
            "us" | "usec" => 1_000,
            "ms" | "msec" => 1_000_000,
            "" | "s" | "sec" | "second" | "seconds" => 1_000_000_000,
            "m" | "min" | "minute" | "minutes" => 60_000_000_000,
            "h" | "hr" | "hour" | "hours" => 3_600_000_000_000,
            "d" | "day" | "days" => 86_400_000_000_000,
            "w" | "week" | "weeks" => 604_800_000_000_000,
            "M" | "month" | "months" => 2_629_800_000_000_000,
            "y" | "year" | "years" => 31_557_600_000_000_000,
            _ => return Err(bad()),
        };
        ns += n as i128 * unit;
        t = t[letters..].trim_start();
    }
    Ok(Age { ns, keep_first, by: by.into() })
}

fn base64(s: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = vec![];
    let (mut bits, mut have) = (0u32, 0);
    for c in s.iter().filter(|c| !c.is_ascii_whitespace() && **c != b'=') {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return Err("not valid Base64".into()),
        };
        bits = bits << 6 | v as u32;
        have += 6;
        if have >= 8 {
            have -= 8;
            out.push((bits >> have) as u8);
            bits &= (1 << have) - 1;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(text: &str) -> Rules {
        read(&[Source { name: "test".into(), text: text.into() }], Path::new("/"), &Options::default())
    }

    #[test]
    fn ages() {
        assert_eq!(parse_age("1h30m").unwrap().ns, 5_400_000_000_000);
        assert_eq!(parse_age("0").unwrap().ns, 0);
        let a = parse_age("~aB:1w").unwrap();
        assert!(a.keep_first && a.by == "aB" && a.ns == 604_800_000_000_000);
        for s in ["", "d", "-1d", "1x", "q:1d", ":1d"] {
            assert!(parse_age(s).is_err(), "{s}");
        }
    }

    #[test]
    fn first_line_for_a_path_wins() {
        let r = rules("d /a 0755\nd /a 0700\nd /a 0755\nz /a 0711");
        assert_eq!(r.list.len(), 2);
        assert_eq!(r.list[0].mode.as_ref().unwrap().value, 0o755);
        assert_eq!(r.list[1].kind, 'z');
        assert_eq!(r.bad, 0);
    }

    #[test]
    fn folders_come_before_what_is_in_them() {
        let r = rules("z /a/*\nf /a/b/c\nd /x\nd /a/b\nd /a\nd /ab");
        let paths: Vec<&str> = r.list.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(paths, ["/a", "/a/b", "/a/b/c", "/x", "/ab", "/a/*"]);
    }

    #[test]
    fn modes_and_owners() {
        let r = rules("d /a :~2750 :root 5");
        let r = &r.list[0];
        assert!(r.masked && r.mode == Some(Perm { value: 0o2750, only_new: true }));
        assert_eq!((r.uid.clone(), r.gid.clone()), (Some(Perm { value: 0, only_new: true }), Some(Perm { value: 5, only_new: false })));
    }

    #[test]
    fn bad_lines_are_counted_and_skipped() {
        let r = rules("d relative\nd /a/../b\nY /a\nd /a 999\nd /b - no-such-user\nw /c\nR /\nd / - - - 1d\nC /d - - - - rel\na /e - - - - u:x:r\nd /ok");
        assert_eq!(r.bad, 10);
        assert_eq!(r.list.len(), 1);
    }

    #[test]
    fn boot_lines_need_boot() {
        assert!(rules("r! /tmp/x").list.is_empty());
        let r = read(&[Source { name: "t".into(), text: "r! /tmp/x".into() }], Path::new("/"), &Options { boot: true, ..Default::default() });
        assert_eq!(r.list.len(), 1);
    }

    #[test]
    fn var_run_is_run() {
        assert_eq!(rules("d /var/run/x").list[0].path, "/run/x");
        assert_eq!(rules("L /var/run - - - - ../run").list[0].path, "/var/run");
    }

    #[test]
    fn base64_text() {
        assert_eq!(base64(b"aGVsbG8K").unwrap(), b"hello\n");
        assert_eq!(base64(b"aGk=").unwrap(), b"hi");
        assert!(base64(b"a*").is_err());
    }
}
