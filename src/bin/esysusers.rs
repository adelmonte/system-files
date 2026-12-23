use std::path::PathBuf;
use std::process::ExitCode;
use system_files::conf::{self, Source};
use system_files::sysusers;

const USAGE: &str = "usage: esysusers [OPTIONS] [LIST...]

Creates the system users and groups the lists in sysusers.d name. Those that
exist are left alone. With LIST, only those: a file name, a path, or - for
standard input.

  --cat-config           print the lists
  --tldr                 print the lists without comments
  --root=PATH            work on another system's root folder
  --inline               LIST arguments are lines, not files
  -n, --dry-run          say what would be done, and do nothing
  --version, -h, --help";

fn main() -> ExitCode {
    let (mut cat, mut brief, mut dry, mut inline) = (false, false, false, false);
    let mut root = PathBuf::from("/");
    let mut lists = vec![];
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--cat-config" => cat = true,
            "--tldr" => (cat, brief) = (true, true),
            "--inline" => inline = true,
            "--dry-run" | "-n" => dry = true,
            "--no-pager" => {}
            "--version" => {
                println!("esysusers {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            "--help" | "-h" => {
                println!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            f if f == "--root" || f.starts_with("--root=") => {
                let v = f.strip_prefix("--root=").map(String::from).or_else(|| args.next());
                let Some(v) = v.filter(|v| v.starts_with('/')) else { return usage("--root needs a full path") };
                root = v.into();
            }
            f if f.starts_with('-') && f != "-" => return usage(&format!("unknown option {f}")),
            _ => lists.push(a),
        }
    }
    let sources = if inline {
        Ok(vec![Source { name: "command line".into(), text: lists.join("\n") }])
    } else if lists.is_empty() {
        conf::all(&root, "sysusers.d")
    } else {
        conf::named(&root, "sysusers.d", &lists)
    };
    let sources = match sources {
        Ok(s) => s,
        Err(e) => return fail(&e),
    };
    if cat {
        conf::print(&sources, brief);
        return ExitCode::SUCCESS;
    }
    let wanted = sysusers::read(&sources, &root);
    let change = match sysusers::run(&wanted, &root, dry) {
        Ok(c) => c,
        Err(e) => return fail(&e),
    };
    change.said.iter().for_each(|s| println!("{}{s}", if dry { "dry run: " } else { "" }));
    change.failed.iter().for_each(|s| eprintln!("esysusers: {s}"));
    if wanted.bad > 0 || !change.failed.is_empty() { ExitCode::from(65) } else { ExitCode::SUCCESS }
}

fn usage(why: &str) -> ExitCode {
    eprintln!("esysusers: {why}\n\n{USAGE}");
    ExitCode::FAILURE
}

fn fail(why: &str) -> ExitCode {
    eprintln!("esysusers: {why}");
    ExitCode::FAILURE
}
