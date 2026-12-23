//! Users and groups by name, read straight from the root's own files so that
//! it works for another root and before anything else is up.

use std::path::Path;

pub struct Accounts {
    users: Vec<(String, u32)>,
    groups: Vec<(String, u32)>,
}

impl Accounts {
    pub fn read(root: &Path) -> Accounts {
        let list = |file: &str| {
            let bytes = std::fs::read(root.join("etc").join(file)).unwrap_or_default();
            let text = String::from_utf8_lossy(&bytes);
            text.lines().filter_map(|l| {
                let mut f = l.split(':');
                Some((f.next()?.to_string(), f.nth(1)?.parse().ok()?))
            }).collect()
        };
        Accounts { users: list("passwd"), groups: list("group") }
    }

    pub fn uid(&self, name: &str) -> Option<u32> {
        find(&self.users, name)
    }

    pub fn gid(&self, name: &str) -> Option<u32> {
        find(&self.groups, name)
    }
}

fn find(list: &[(String, u32)], name: &str) -> Option<u32> {
    if name.bytes().all(|b| b.is_ascii_digit()) {
        // 65535 and 4294967295 mean "no id" to the kernel.
        return name.parse().ok().filter(|n| *n != 65535 && *n != u32::MAX);
    }
    if name == "root" {
        return Some(0);
    }
    list.iter().find(|(n, _)| n == name).map(|(_, id)| *id)
}
