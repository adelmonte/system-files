//! Reading *.conf lists: which files, in which order, and splitting their lines.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

/// A list and where it came from ("/usr/lib/tmpfiles.d/x.conf", "command line").
pub struct Source {
    pub name: String,
    pub text: String,
}

/// Highest priority first. A file hides those of the same name further down,
/// so an empty one, or a link to /dev/null, turns a packaged list off.
const DIRS: [&str; 4] = ["etc", "run", "usr/local/lib", "usr/lib"];

/// Every list of `kind` ("tmpfiles.d"), in the order of their file names.
pub fn all(root: &Path, kind: &str) -> Result<Vec<Source>, String> {
    let mut found: BTreeMap<String, PathBuf> = BTreeMap::new();
    for dir in DIRS {
        let dir = root.join(dir).join(kind);
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{}: {e}", dir.display())),
        };
        for e in entries {
            let e = e.map_err(|e| format!("{}: {e}", dir.display()))?;
            let name = e.file_name().to_string_lossy().into_owned();
            if name.ends_with(".conf") {
                found.entry(name).or_insert(e.path());
            }
        }
    }
    found.into_values().map(|p| read(root, &p)).collect()
}

/// The lists named on the command line: "-" is standard input, a bare name is
/// looked for where lists live, anything else is a path.
pub fn named(root: &Path, kind: &str, names: &[String]) -> Result<Vec<Source>, String> {
    let mut out = vec![];
    for n in names {
        if n == "-" {
            let mut text = String::new();
            std::io::stdin().read_to_string(&mut text).map_err(|e| format!("standard input: {e}"))?;
            out.push(Source { name: "standard input".into(), text });
        } else if n.contains('/') {
            out.push(read(root, Path::new(n))?);
        } else {
            let p = DIRS.iter().map(|d| root.join(d).join(kind).join(n)).find(|p| p.exists());
            out.push(read(root, &p.ok_or_else(|| format!("no {kind} list called {n}"))?)?);
        }
    }
    Ok(out)
}

fn read(root: &Path, p: &Path) -> Result<Source, String> {
    let bytes = std::fs::read(p).map_err(|e| format!("{}: {e}", p.display()))?;
    let name = match p.strip_prefix(root) {
        Ok(rel) => Path::new("/").join(rel),
        Err(_) => p.to_path_buf(),
    };
    Ok(Source { name: name.display().to_string(), text: String::from_utf8_lossy(&bytes).into_owned() })
}

pub fn print(sources: &[Source], brief: bool) {
    use std::io::Write;
    let mut out = String::new();
    for (i, s) in sources.iter().enumerate() {
        if !brief {
            out += &format!("{}# {}\n{}", if i > 0 { "\n" } else { "" }, s.name, s.text);
            continue;
        }
        for (_, l) in lines(&s.text) {
            out += &format!("{l}\n");
        }
    }
    // A reader that has seen enough (`| head`) is no error.
    let _ = std::io::stdout().write_all(out.as_bytes());
}

/// The lines that say something, with their numbers.
pub fn lines(text: &str) -> impl Iterator<Item = (usize, &str)> {
    text.lines().enumerate().map(|(i, l)| (i + 1, l.trim())).filter(|(_, l)| !l.is_empty() && !l.starts_with('#'))
}

/// Up to `max` fields, unquoted and unescaped, and the untouched rest of the line.
pub fn fields(line: &str, max: usize) -> Result<(Vec<String>, &str), String> {
    let mut out = vec![];
    let mut rest = line.trim_start();
    while out.len() < max && !rest.is_empty() {
        let mut raw = String::new();
        let mut quote = None;
        let mut end = rest.len();
        let mut chars = rest.char_indices();
        while let Some((i, c)) = chars.next() {
            match (quote, c) {
                (_, '\\') => {
                    raw.push(c);
                    raw.push(chars.next().ok_or("ends in a backslash")?.1);
                }
                (Some(q), c) if c == q => quote = None,
                (None, '"' | '\'') => quote = Some(c),
                (None, c) if c.is_whitespace() => {
                    end = i;
                    break;
                }
                _ => raw.push(c),
            }
        }
        if quote.is_some() {
            return Err("a quote is never closed".into());
        }
        out.push(String::from_utf8(unescape(&raw)?).map_err(|_| "not valid UTF-8")?);
        rest = rest[end..].trim_start();
    }
    Ok((out, rest))
}

/// C escapes: \n, \t, \x20, \040, \u00e9 and the like.
pub fn unescape(s: &str) -> Result<Vec<u8>, String> {
    let mut out = vec![];
    let mut rest = s;
    while let Some(i) = rest.find('\\') {
        out.extend_from_slice(&rest.as_bytes()[..i]);
        rest = &rest[i + 1..];
        let c = rest.chars().next().ok_or("ends in a backslash")?;
        let mut used = c.len_utf8();
        let mut number = |from: usize, len: usize, radix: u32| -> Result<u32, String> {
            let bad = || format!("unknown escape \\{}", rest.chars().take(from + len).collect::<String>());
            let digits = rest.get(from..from + len).filter(|d| d.chars().all(|c| c.is_digit(radix))).ok_or_else(bad)?;
            used = from + len;
            u32::from_str_radix(digits, radix).map_err(|_| bad())
        };
        match c {
            'a' => out.push(7),
            'b' => out.push(8),
            'f' => out.push(12),
            'n' => out.push(b'\n'),
            'r' => out.push(b'\r'),
            't' => out.push(b'\t'),
            'v' => out.push(11),
            's' => out.push(b' '),
            '\\' | '"' | '\'' => out.push(c as u8),
            'x' => out.push(number(1, 2, 16)? as u8),
            '0'..='3' => out.push(number(0, 3, 8)? as u8),
            'u' | 'U' => {
                let n = number(1, if c == 'u' { 4 } else { 8 }, 16)?;
                let ch = char::from_u32(n).ok_or("not a Unicode character")?;
                out.extend_from_slice(ch.encode_utf8(&mut [0; 4]).as_bytes());
            }
            _ => return Err(format!("unknown escape \\{c}")),
        }
        rest = &rest[used..];
    }
    out.extend_from_slice(rest.as_bytes());
    Ok(out)
}

/// Fills in %m, %b, %H and the other specifiers.
pub fn expand(s: &str, root: &Path) -> Result<String, String> {
    if !s.contains('%') {
        return Ok(s.into());
    }
    let first_line = |p: &str| -> Result<String, String> {
        std::fs::read_to_string(p).map(|t| t.trim().to_string()).map_err(|e| format!("{p}: {e}"))
    };
    let in_root = |p: &str| root.join(p).display().to_string();
    let release = |key: &str| -> String {
        let text = ["etc/os-release", "usr/lib/os-release"].iter().find_map(|p| std::fs::read_to_string(root.join(p)).ok()).unwrap_or_default();
        let value = text.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('='));
        value.map(|v| v.trim_matches(['"', '\'']).to_string()).unwrap_or_default()
    };
    let temp = |fallback: &str| ["TMPDIR", "TEMP", "TMP"].iter().find_map(|v| std::env::var(v).ok().filter(|p| p.starts_with('/'))).unwrap_or(fallback.into());
    let mut out = String::new();
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        let c = chars.next().ok_or("ends in a single %")?;
        out.push_str(&match c {
            '%' => "%".into(),
            't' => "/run".into(),
            'S' => "/var/lib".into(),
            'C' => "/var/cache".into(),
            'L' => "/var/log".into(),
            'h' => "/root".into(),
            'u' | 'g' => "root".into(),
            'U' | 'G' => "0".into(),
            'T' => temp("/tmp"),
            'V' => temp("/var/tmp"),
            'b' => first_line("/proc/sys/kernel/random/boot_id")?.replace('-', ""),
            'm' => first_line(&in_root("etc/machine-id"))?,
            'v' => first_line("/proc/sys/kernel/osrelease")?,
            'H' => first_line("/proc/sys/kernel/hostname")?,
            'l' => first_line("/proc/sys/kernel/hostname")?.split('.').next().unwrap_or("").into(),
            'a' => match std::env::consts::ARCH {
                "x86_64" => "x86-64".into(),
                "aarch64" => "arm64".into(),
                other => other.into(),
            },
            'o' => release("ID"),
            'w' => release("VERSION_ID"),
            'B' => release("BUILD_ID"),
            'W' => release("VARIANT_ID"),
            'M' => release("IMAGE_ID"),
            'A' => release("IMAGE_VERSION"),
            _ => return Err(format!("unknown specifier %{c}")),
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fields_unquote_and_leave_the_rest() {
        let (f, rest) = fields("u  root 0:0 \"Super User\"   /root", 4).unwrap();
        assert_eq!(f, ["u", "root", "0:0", "Super User"]);
        assert_eq!(rest, "/root");
        let (f, rest) = fields("f /a\\x20b - - - - \"kept as is\"  ", 6).unwrap();
        assert_eq!(f[1], "/a b");
        assert_eq!(rest, "\"kept as is\"  ");
        assert!(fields("u 'open", 3).is_err());
    }

    #[test]
    fn escapes() {
        assert_eq!(unescape("a\\n\\t\\x41\\101\\\\").unwrap(), b"a\n\tAA\\");
        assert_eq!(unescape("\\u00e9").unwrap(), "é".as_bytes());
        assert!(unescape("\\q").is_err());
        assert!(unescape("\\xé").is_err());
        assert!(unescape("end\\").is_err());
    }

    #[test]
    fn specifiers() {
        let root = Path::new("/");
        assert_eq!(expand("%S/x%%", root).unwrap(), "/var/lib/x%");
        assert!(expand("%Q", root).is_err());
        assert!(expand("50%", root).is_err());
    }
}
