//! Runs the programs on throwaway roots, as whoever runs the tests.

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

struct Place(PathBuf);

impl Place {
    fn new(name: &str) -> Place {
        let p = std::env::temp_dir().join(format!("system-files-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(p.join("etc")).unwrap();
        Place(p)
    }

    fn at(&self, p: &str) -> PathBuf {
        self.0.join(p)
    }

    fn put(&self, p: &str, text: &str) {
        fs::create_dir_all(self.at(p).parent().unwrap()).unwrap();
        fs::write(self.at(p), text).unwrap();
    }

    fn read(&self, p: &str) -> String {
        fs::read_to_string(self.at(p)).unwrap()
    }

    /// Runs etmpfiles with these lines; its exit code.
    fn run(&self, args: &[&str], lines: &str) -> i32 {
        let out = Command::new(env!("CARGO_BIN_EXE_etmpfiles")).arg(format!("--root={}", self.0.display())).args(args).arg("--inline").arg(lines).output().unwrap();
        eprint!("{}", String::from_utf8_lossy(&out.stderr));
        out.status.code().unwrap()
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn mode(p: &Path) -> u32 {
    fs::symlink_metadata(p).unwrap().permissions().mode() & 0o7777
}

fn age(p: &Path, days: i64) {
    let then = std::time::SystemTime::now() - std::time::Duration::from_secs(days as u64 * 86400);
    fs::File::open(p).unwrap().set_times(fs::FileTimes::new().set_accessed(then).set_modified(then)).unwrap();
}

#[test]
fn creates() {
    let p = Place::new("creates");
    p.put("usr/share/factory/etc/thing/one", "1");
    let lines = "f /a/b/file 0640 - - - two\\nlines\nd /dir 1770\nL /link - - - - a/b\nC /etc/thing\np /pipe 0600\nw /a/b/file - - - - now";
    assert_eq!(p.run(&["--create"], lines), 0);
    assert_eq!(p.read("a/b/file"), "now");
    assert_eq!((mode(&p.at("a/b/file")), mode(&p.at("dir")), mode(&p.at("a")), mode(&p.at("pipe"))), (0o640, 0o1770, 0o755, 0o600));
    assert_eq!(fs::read_link(p.at("link")).unwrap(), Path::new("a/b"));
    assert_eq!(p.read("etc/thing/one"), "1");
    // Again: nothing that's there is written over.
    p.put("etc/thing/one", "mine");
    assert_eq!(p.run(&["--create"], &lines.replace("w /", "#")), 0);
    assert_eq!((p.read("a/b/file"), p.read("etc/thing/one")), ("now".into(), "mine".into()));
}

#[test]
fn says_when_something_else_is_there() {
    let p = Place::new("else");
    p.put("x", "mine");
    assert_eq!(p.run(&["--create"], "d /x"), 73);
    assert_eq!(p.run(&["--create"], "d- /x"), 0);
    assert_eq!(p.read("x"), "mine");
    assert_eq!(p.run(&["--create"], "d= /x"), 0);
    assert!(p.at("x").is_dir());
    assert_eq!(p.run(&["--create"], "d /y - no-such-user"), 65);
    assert_eq!(p.run(&["--create", "--graceful"], "d /y - no-such-user"), 0);
    assert!(!p.at("y").exists());
}

#[test]
fn links_never_lead_out() {
    let p = Place::new("links");
    let out = Place::new("outside");
    out.put("keep/file", "safe");
    fs::set_permissions(out.at("keep/file"), fs::Permissions::from_mode(0o600)).unwrap();
    fs::create_dir(p.at("tmp")).unwrap();
    symlink(out.at("keep"), p.at("tmp/evil")).unwrap();
    symlink("../../../../../../../../../../..", p.at("tmp/up")).unwrap();
    p.run(&["--create", "--remove"], "R /tmp/evil/*\nR /tmp/up/tmp\nZ /tmp/evil 0777\nz /tmp/evil/file 0777\nw /tmp/evil/file - - - - x\nf+ /tmp/evil/file - - - - x");
    p.run(&["--clean"], "d /tmp - - - 0");
    assert_eq!(out.read("keep/file"), "safe");
    assert_eq!(mode(&out.at("keep/file")), 0o600);
}

#[test]
fn cleans_only_what_is_old() {
    let p = Place::new("cleans");
    for f in ["tmp/old", "tmp/new", "tmp/d/old", "tmp/kept/old", "tmp/named/old", "tmp/half/old", "tmp/half/new"] {
        p.put(f, "");
    }
    for f in ["old", "d/old", "kept/old", "named/old", "half/old", "d", "kept", "named", "half"] {
        age(&p.at("tmp").join(f), 20);
    }
    // Birth and change times can't be set back, so only these two count.
    let lines = "d /tmp - - - amAM:10d\nx /tmp/ke*\nd /tmp/named";
    assert_eq!(p.run(&["--clean", "--dry-run"], lines), 0);
    assert!(p.at("tmp/old").exists());
    assert_eq!(p.run(&["--clean"], lines), 0);
    for (f, there) in [("old", false), ("new", true), ("d", false), ("kept/old", true), ("named/old", true), ("half/old", false), ("half/new", true)] {
        assert_eq!(p.at("tmp").join(f).exists(), there, "{f}");
    }
    // Anything touched since stays by default.
    p.put("tmp/again", "");
    age(&p.at("tmp/again"), 20);
    p.run(&["--clean"], "d /tmp - - - 10d");
    assert!(p.at("tmp/again").exists());
}

#[test]
fn locked_folders_are_left_alone() {
    let p = Place::new("locked");
    p.put("tmp/busy/x", "");
    p.put("tmp/idle/x", "");
    let f = fs::File::open(p.at("tmp/busy")).unwrap();
    f.lock_shared().unwrap();
    assert_eq!(p.run(&["--clean"], "d /tmp - - - 0"), 0);
    assert!(p.at("tmp/busy/x").exists());
    assert!(!p.at("tmp/idle").exists());
}

#[test]
fn removes() {
    let p = Place::new("removes");
    for f in ["run/a/x", "run/b/x", "run/c/keep", "run/c/x", "run/.lock0"] {
        p.put(f, "");
    }
    assert_eq!(p.run(&["--remove"], "R /run/a\nr /run/b\nD /run/c\nf /run/c/keep\nr! /run/.lock[0-9]"), 0);
    let there = |f: &str| p.at(f).exists();
    assert!(!there("run/a") && there("run/b/x") && there("run/c/keep") && !there("run/c/x") && there("run/.lock0"));
    assert_eq!(p.run(&["--remove", "--boot"], "r! /run/.lock[0-9]"), 0);
    assert!(!there("run/.lock0"));
}

#[test]
fn lists_hide_each_other() {
    let p = Place::new("lists");
    p.put("usr/lib/tmpfiles.d/a.conf", "d /from-package\n");
    p.put("usr/lib/tmpfiles.d/b.conf", "d /off\n");
    p.put("etc/tmpfiles.d/a.conf", "d /from-me\n");
    symlink("/dev/null", p.at("etc/tmpfiles.d/b.conf")).unwrap();
    let s = Command::new(env!("CARGO_BIN_EXE_etmpfiles")).args(["--create", "--root"]).arg(&p.0).status().unwrap();
    assert!(s.success() && p.at("from-me").exists() && !p.at("from-package").exists() && !p.at("off").exists());
}

#[test]
fn our_own_lists_are_fine() {
    let p = Place::new("own");
    let here = Path::new(env!("CARGO_MANIFEST_DIR"));
    for f in ["passwd", "group"] {
        p.put(&format!("etc/{f}"), "");
    }
    let run = |bin: &str, dir: &str| {
        let lists = fs::read_dir(here.join(dir)).unwrap().map(|e| e.unwrap().path());
        let c = if bin.ends_with("etmpfiles") { vec!["--create", "--boot"] } else { vec![] };
        Command::new(bin).args(["--dry-run", "--root"]).arg(&p.0).args(c).args(lists).output().unwrap()
    };
    let o = run(env!("CARGO_BIN_EXE_esysusers"), "sysusers.d");
    assert!(o.status.success() && o.stderr.is_empty());
    p.put("etc/group", "kvm:x:1:\ndisk:x:2:\naudio:x:3:\n");
    let o = run(env!("CARGO_BIN_EXE_etmpfiles"), "tmpfiles.d");
    assert!(o.status.success() && o.stderr.is_empty(), "{}", String::from_utf8_lossy(&o.stderr));
}
