use super::{Identity, MAX_PROCESSES};
use std::{
    fs::{self, File},
    io::Read,
    os::unix::fs::FileExt,
};

// /proc/<pid>/task/<tid>/children lists only the children created by
// that thread. A worker can launch helpers from any of its threads.
pub(super) fn children(pid: i32) -> Option<Vec<i32>> {
    const MAX_BYTES: u64 = 12 * MAX_PROCESSES as u64;
    let mut ids = Vec::new();
    for (n, entry) in fs::read_dir(format!("/proc/{pid}/task")).ok()?.enumerate() {
        if n >= MAX_PROCESSES {
            return None;
        }
        let mut text = String::new();
        let file = File::open(entry.ok()?.path().join("children")).ok()?;
        let count = file.take(MAX_BYTES).read_to_string(&mut text).ok()?;
        if count >= MAX_BYTES as usize {
            return None;
        }
        for field in text.split_ascii_whitespace() {
            if ids.len() >= MAX_PROCESSES {
                return None;
            }
            ids.push(field.parse().ok()?);
        }
    }
    Some(ids)
}

// An open procfs file refers to this process even if its PID is reused.
pub struct Process {
    pub(super) pid: i32,
    status: File,
    stat: File,
}

impl Process {
    pub fn open(pid: i32) -> Option<Self> {
        if pid <= 0 {
            return None;
        }
        // Recheck the pinned stat file after opening status. The original
        // procfs file stops serving data once its process disappears.
        let stat = File::open(format!("/proc/{pid}/stat")).ok()?;
        let status = File::open(format!("/proc/{pid}/status")).ok()?;
        let process = Self { pid, status, stat };
        process.identity()?;
        Some(process)
    }

    pub(crate) fn started(&self) -> Option<u64> {
        Some(self.identity()?.start)
    }

    pub(super) fn identity(&self) -> Option<Identity> {
        let mut buf = [0; 4096];
        let n = self.stat.read_at(&mut buf, 0).ok()?;
        parse_stat(&buf[..n])
    }

    pub fn bytes(&self) -> Option<u64> {
        let mut buf = [0; 8192];
        let count = self.status.read_at(&mut buf, 0).ok()?;
        rss(&buf[..count])
    }
}

fn parse_stat(bytes: &[u8]) -> Option<Identity> {
    // comm may contain spaces, ')' or arbitrary bytes. The next field is #3.
    let fields = bytes.get(bytes.iter().rposition(|&b| b == b')')? + 1..)?;
    let mut fields = std::str::from_utf8(fields).ok()?.split_ascii_whitespace();
    if matches!(fields.next()?, "Z" | "X" | "x") {
        return None;
    }
    let parent = fields.next()?.parse().ok()?; // field 4
    let group = fields.next()?.parse().ok()?; // field 5
    let start = fields.nth(16)?.parse().ok()?; // field 22
    Some(Identity {
        start,
        parent,
        group,
    })
}

#[test]
fn stat_fields_ignore_arbitrary_command_bytes_and_reject_zombies() {
    assert_eq!(
        parse_stat(b"37 (foo ) \xff ) S 2 37 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 345 23"),
        Some(Identity {
            parent: 2,
            group: 37,
            start: 345
        })
    );
    assert!(
        parse_stat(b"37 (z) Z 2 37 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 345 23").is_none()
    );
    assert!(parse_stat(b"37 (z) S 2").is_none());
}

fn rss(status: &[u8]) -> Option<u64> {
    let row = status
        .split(|&b| b == b'\n')
        .find_map(|line| line.strip_prefix(b"VmRSS:"))?;
    let mut fields = std::str::from_utf8(row).ok()?.split_ascii_whitespace();
    let kib = fields.next()?.parse::<u64>().ok()?;
    if fields.next()? != "kB" || fields.next().is_some() {
        return None;
    }
    kib.checked_mul(1024)
}

#[test]
fn only_the_resident_size_in_kib_is_counted() {
    assert_eq!(
        rss(b"Name:\t\xff\nVmSize: 9876 kB\nVmRSS:\t 42 kB\n"),
        Some(42 * 1024)
    );
    assert_eq!(rss(b"VmSize: 128 kB"), None);
    assert_eq!(rss(b"VmRSS: 42 MB"), None);
    assert_eq!(rss(b"VmRSS: 18446744073709551615 kB"), None);
}
