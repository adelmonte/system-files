use std::path::PathBuf;
use std::process::ExitCode;
use system_files::clean::Cleaner;
use system_files::conf::{self, Source};
use system_files::create::Job;
use system_files::path::Root;
use system_files::rules::{self, Options};

const USAGE: &str = "usage: etmpfiles COMMAND... [OPTIONS] [LIST...]

Creates, cleans and removes files and folders as the lists in tmpfiles.d say.
With LIST, only those: a file name, a path, or - for standard input.

  --create               make what's missing, set owners and modes
  --clean                delete what's older than its line allows
  --remove               delete what lines of type r, R and D name
  --cat-config           print the lists
  --tldr                 print the lists without comments

  --boot                 also lines marked ! (only safe while booting)
  --prefix=PATH          only paths under PATH (repeatable)
  --exclude-prefix=PATH  no paths under PATH (repeatable)
  -E                     no paths under /dev, /proc, /run and /sys
  --root=PATH            work on another system's root folder
  --graceful             skip lines whose user or group doesn't exist
  --inline               LIST arguments are lines, not files
  -n, --dry-run          say what would be done, and do nothing
  --version, -h, --help";

fn main() -> ExitCode {
    let (mut create, mut clean, mut remove, mut cat, mut brief) = (false, false, false, false, false);
    let (mut dry, mut inline) = (false, false);
    let mut root = PathBuf::from("/");
    let mut opts = Options::default();
    let mut lists = vec![];
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let (flag, mut value) = match a.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f.to_string(), Some(v.to_string())),
            _ => (a.clone(), None),
        };
        if matches!(flag.as_str(), "--prefix" | "--exclude-prefix" | "--root") {
            let Some(v) = value.take().or_else(|| args.next()).filter(|v| v.starts_with('/')) else {
                return usage(&format!("{flag} needs a full path"));
            };
            match flag.as_str() {
                "--prefix" => opts.prefix.push(v),
                "--exclude-prefix" => opts.exclude.push(v),
                _ => root = v.into(),
            }
            continue;
        }
        if value.is_some() {
            return usage(&format!("{flag} takes no value"));
        }
        match flag.as_str() {
            "--create" => create = true,
            "--clean" => clean = true,
            "--remove" => remove = true,
            "--cat-config" => cat = true,
            "--tldr" => (cat, brief) = (true, true),
            "--boot" => opts.boot = true,
            "--graceful" => opts.graceful = true,
            "--inline" => inline = true,
            "--dry-run" | "-n" => dry = true,
            "-E" => opts.exclude.extend(["/dev", "/proc", "/run", "/sys"].map(String::from)),
            "--no-pager" => {}
            "--version" => {
                println!("etmpfiles {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            "--help" | "-h" => {
                println!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            f if f.starts_with('-') && f != "-" => return usage(&format!("unknown option {f}")),
            _ => lists.push(a),
        }
    }
    if !(create || clean || remove || cat) {
        return usage("say what to do: --create, --clean or --remove");
    }

    let sources = if inline {
        Ok(vec![Source { name: "command line".into(), text: lists.join("\n") }])
    } else if lists.is_empty() {
        conf::all(&root, "tmpfiles.d")
    } else {
        conf::named(&root, "tmpfiles.d", &lists)
    };
    let sources = match sources {
        Ok(s) => s,
        Err(e) => return fail(&e),
    };
    if cat {
        conf::print(&sources, brief);
        return ExitCode::SUCCESS;
    }

    rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o022));
    let top = match Root::open(&root) {
        Ok(r) => r,
        Err(e) => return fail(&format!("{}: {e}", root.display())),
    };
    let rules = rules::read(&sources, &root, &opts);
    let job = Job { root: &top, dry };
    let mut failed = false;
    let mut check = |r: &rules::Rule, result: std::io::Result<()>, forgive: bool| {
        if let Err(e) = result {
            eprintln!("{}: {}: {e}", r.origin, r.path);
            failed |= !forgive;
        }
    };
    // Deleting goes first, and from the inside out; patterns still come last.
    if remove || clean {
        let cleaner = Cleaner::new(Job { root: &top, dry }, &rules.list);
        let inside_out = |globs: bool| rules.list.iter().rev().filter(move |r| !r.idle && r.is_glob() == globs);
        for r in inside_out(false).chain(inside_out(true)) {
            if remove {
                check(r, job.remove(r).and_then(|()| cleaner.empty(r)), false);
            }
            if clean {
                check(r, cleaner.clean(r), false);
            }
        }
    }
    if create {
        for r in rules.list.iter().filter(|r| !r.idle) {
            check(r, job.create(r), r.may_fail);
        }
    }
    // The exit codes init scripts know from systemd-tmpfiles.
    if failed {
        ExitCode::from(73)
    } else if rules.bad > 0 {
        ExitCode::from(65)
    } else {
        ExitCode::SUCCESS
    }
}

fn usage(why: &str) -> ExitCode {
    eprintln!("etmpfiles: {why}\n\n{USAGE}");
    ExitCode::FAILURE
}

fn fail(why: &str) -> ExitCode {
    eprintln!("etmpfiles: {why}");
    ExitCode::FAILURE
}
