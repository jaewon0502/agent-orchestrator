//! The live process table row of one pid, read from the kernel, and the watchdog's
//! [`Runtime`] on it (DESIGN.md §2.1, §19.4).
//!
//! `ps` joins the arguments of a process with spaces, so a path that holds one cannot be told
//! from two arguments. The kernel gives them one by one: here a space inside an argument is
//! written as [`SPACE`], and the words of [`ProcRow::args`] are the arguments.

use std::io;
use std::time::{Duration, Instant};

use crate::manager::ports::Clock;
use crate::manager::watch::{Runtime, Signal};
use crate::peercheck::ProcRow;
use crate::state::epoch_now;

/// Stands for a white space inside one argument.
const SPACE: char = '\u{2423}';

fn joined(args: impl IntoIterator<Item = Vec<u8>>) -> String {
    let words: Vec<String> = args
        .into_iter()
        .map(|arg| {
            let text = String::from_utf8_lossy(&arg);
            text.chars()
                .map(|c| {
                    if c.is_whitespace() || c.is_control() {
                        SPACE
                    } else {
                        c
                    }
                })
                .collect()
        })
        .collect();
    words.join(" ")
}

/// The arguments in what `KERN_PROCARGS2` gives: their count, the executable's path, padding,
/// then each argument, all ended by a zero byte. The environment that follows is not read.
#[cfg(any(target_os = "macos", test))]
fn counted_args(bytes: &[u8]) -> Option<Vec<Vec<u8>>> {
    let (count, rest) = bytes.split_first_chunk::<4>()?;
    let count = usize::try_from(i32::from_ne_bytes(*count)).ok()?;
    let path = rest.iter().position(|&b| b == 0)?;
    let args = path + rest[path..].iter().position(|&b| b != 0)?;
    let found: Vec<Vec<u8>> = rest[args..]
        .split(|&b| b == 0)
        .take(count)
        .map(<[u8]>::to_vec)
        .collect();
    (found.len() == count).then_some(found)
}

#[cfg(target_os = "macos")]
fn arguments(pid: i32) -> Option<Vec<Vec<u8>>> {
    let mut name = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut size: libc::size_t = 0;
    let mut call = |out: *mut libc::c_void, size: &mut libc::size_t| {
        // SAFETY: `name` holds three integers, and `out` is null or has room for `size` bytes.
        unsafe { libc::sysctl(name.as_mut_ptr(), 3, out, size, std::ptr::null_mut(), 0) == 0 }
    };
    if !call(std::ptr::null_mut(), &mut size) {
        return None;
    }
    let mut bytes = vec![0_u8; size];
    if !call(bytes.as_mut_ptr().cast(), &mut size) {
        return None;
    }
    bytes.truncate(size);
    counted_args(&bytes)
}

/// The row of a live process of `pid`. `None` if there is none or it cannot be read.
#[cfg(target_os = "macos")]
fn row(pid: i32) -> Option<ProcRow> {
    // SAFETY: proc_bsdinfo holds only integers and byte arrays: all zeroes is valid.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = libc::c_int::try_from(size_of_val(&info)).ok()?;
    // SAFETY: flavor PROC_PIDTBSDINFO writes at most `size` bytes into this local record and
    // keeps no pointer. A short result is rejected before any field is read.
    let read =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size) };
    if read != size || info.pbi_status == libc::SZOMB {
        return None;
    }
    let comm: Vec<u8> = info
        .pbi_comm
        .iter()
        .map(|&c| c as u8)
        .take_while(|&b| b != 0)
        .collect();
    Some(ProcRow {
        pid: i64::from(info.pbi_pid),
        ppid: i64::from(info.pbi_ppid),
        pgid: i64::from(info.pbi_pgid),
        uid: i64::from(info.pbi_uid),
        tty: None,
        comm: String::from_utf8_lossy(&comm).into_owned(),
        args: joined(arguments(pid)?),
        tpgid: None,
    })
}

/// The row of a live process of `pid`. `None` if there is none or it cannot be read.
#[cfg(not(target_os = "macos"))]
fn row(pid: i32) -> Option<ProcRow> {
    use std::os::unix::fs::MetadataExt as _;
    let dir = std::path::PathBuf::from(format!("/proc/{pid}"));
    // `pid (comm) state ppid pgrp ...`: the name may hold spaces and brackets.
    let stat = std::fs::read_to_string(dir.join("stat")).ok()?;
    let (head, tail) = stat.rsplit_once(')')?;
    let (_, comm) = head.split_once('(')?;
    let fields: Vec<&str> = tail.split_whitespace().collect();
    if matches!(fields.first(), None | Some(&"Z" | &"X")) {
        return None;
    }
    let cmdline = std::fs::read(dir.join("cmdline")).ok()?;
    if cmdline.is_empty() {
        // The kernel sets the arguments a moment after the program is in place.
        return None;
    }
    let args = cmdline.strip_suffix(&[0]).unwrap_or(&cmdline);
    Some(ProcRow {
        pid: i64::from(pid),
        ppid: fields.get(1)?.parse().ok()?,
        pgid: fields.get(2)?.parse().ok()?,
        uid: i64::from(dir.metadata().ok()?.uid()),
        tty: None,
        comm: comm.to_owned(),
        args: joined(args.split(|&b| b == 0).map(<[u8]>::to_vec)),
        tpgid: None,
    })
}

/// The machine the watchdog runs on.
pub struct Live {
    begun: Instant,
}

impl Default for Live {
    fn default() -> Self {
        Self {
            begun: Instant::now(),
        }
    }
}

impl Clock for Live {
    fn now(&self) -> f64 {
        epoch_now()
    }
}

impl Runtime for Live {
    fn uid(&self) -> i64 {
        // SAFETY: geteuid has no preconditions.
        i64::from(unsafe { libc::geteuid() })
    }

    fn process(&mut self, pid: i32) -> Option<ProcRow> {
        row(pid)
    }

    /// The manager leads a group of its own, as a background job and as `orch` starts it: the
    /// whole group ends (§19.4), and with it the git and checks it started there. Workers have
    /// groups of their own; the next manager settles them (§2.1).
    fn signal(&mut self, pid: i32, signal: Signal) -> io::Result<bool> {
        let number = match signal {
            Signal::Term => libc::SIGTERM,
            Signal::Kill => libc::SIGKILL,
        };
        // SAFETY: getpgid only reads. `pid` is above 1 (`is_our_manager`), so neither it nor
        // its negative names every process or this one's group.
        let sent = unsafe {
            let leads = libc::getpgid(pid) == pid;
            libc::kill(if leads { -pid } else { pid }, number)
        };
        if sent == 0 {
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            Ok(false)
        } else {
            Err(error)
        }
    }

    fn monotonic(&self) -> f64 {
        self.begun.elapsed().as_secs_f64()
    }

    fn sleep(&mut self, seconds: f64) {
        std::thread::sleep(Duration::from_secs_f64(seconds));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt as _;
    use std::process::{Command, Stdio};

    #[test]
    fn the_kernels_arguments_are_told_apart() {
        let mut bytes = 3_i32.to_ne_bytes().to_vec();
        bytes.extend(b"/opt/my tools/orch\0\0\0\0orch\0a b\0\0HOME=/x\0");
        let args = counted_args(&bytes).unwrap();
        assert_eq!(args, [b"orch".to_vec(), b"a b".to_vec(), Vec::new()]);
        assert_eq!(joined(args), "orch a\u{2423}b ");
        // Cut short: fewer arguments than it counts.
        assert_eq!(counted_args(&bytes[..28]), None);
        assert_eq!(counted_args(&[1, 0]), None);
    }

    /// A manager in a folder with a space in its name is known, and ends with its group.
    #[test]
    fn a_process_is_read_and_ends_with_its_group() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("my tools");
        std::fs::create_dir(&folder).unwrap();
        let exe = folder.join("orch");
        // A link, not a copy: macOS runs no copy of a system program. Not `sleep`: where one
        // file holds all the core utilities, it goes by its name and ends at once under another.
        std::os::unix::fs::symlink("/bin/sh", &exe).unwrap();
        let mut child = Command::new(&exe)
            .args(["-c", "read line"])
            .stdin(Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = i32::try_from(child.id()).unwrap();
        let mut live = Live::default();
        let end = Instant::now() + Duration::from_secs(10);
        let row = loop {
            if let Some(row) = live.process(pid) {
                break row;
            }
            assert!(Instant::now() < end, "never read");
            std::thread::sleep(Duration::from_millis(1));
        };
        assert_eq!((row.pid, row.pgid), (i64::from(pid), i64::from(pid)));
        assert_eq!(row.ppid, i64::from(std::process::id()));
        assert_eq!(row.uid, live.uid());
        let words: Vec<&str> = row.args.split(' ').collect();
        assert_eq!(words.len(), 3, "{}", row.args);
        assert!(words[0].ends_with("my\u{2423}tools/orch"), "{}", row.args);
        assert_eq!(words[1..], ["-c", "read\u{2423}line"]);
        assert!(live.signal(pid, Signal::Term).unwrap());
        assert!(!child.wait().unwrap().success());
        assert_eq!(live.process(pid), None);
        assert!(!live.signal(pid, Signal::Kill).unwrap());
    }
}
