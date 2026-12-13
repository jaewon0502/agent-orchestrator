//! Sample a single OS process. The handle is pinned to the lifetime of the process.
pub use platform::Process;

#[cfg(target_os = "macos")]
mod platform {
    use std::ffi::{c_int, c_void};

    // Darwin <sys/resource.h>, RUSAGE_INFO_V0. The seven preceding fields
    // (user time through resident size) are all uint64_t. §17.2 uses footprint.
    #[repr(C)]
    #[derive(Default)]
    struct Usage {
        uuid: [u8; 16],
        counters: [u64; 7],
        phys_footprint: u64,
        start_abstime: u64,
        exit_abstime: u64,
    }

    unsafe extern "C" {
        fn proc_pid_rusage(pid: c_int, flavor: c_int, buffer: *mut *mut c_void) -> c_int;
    }

    fn usage(pid: i32) -> Option<Usage> {
        let mut info = Usage::default();
        // SAFETY: libproc takes the address of a caller-owned rusage_info_v0
        // for flavor 0, cast to rusage_info_t*. The live, aligned C buffer
        // contains only integers. The call is synchronous and keeps no pointer.
        let result = unsafe { proc_pid_rusage(pid, 0, (&raw mut info).cast()) };
        (result == 0 && info.exit_abstime == 0 && info.start_abstime != 0).then_some(info)
    }

    pub struct Process {
        pid: i32,
        start: u64,
    }

    impl Process {
        pub fn open(pid: i32) -> Option<Self> {
            Some(Self {
                pid,
                start: usage(pid)?.start_abstime,
            })
        }

        pub(crate) fn started(&self) -> Option<u64> {
            Some(self.start)
        }

        pub fn bytes(&self) -> Option<u64> {
            let current = usage(self.pid)?;
            (current.start_abstime == self.start).then_some(current.phys_footprint)
        }
    }

    #[test]
    fn a_reused_pid_does_not_inherit_the_old_label() {
        let mut process = Process::open(std::process::id() as i32).unwrap();
        process.start = 0;
        assert_eq!(process.bytes(), None);
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use std::{fs::File, os::unix::fs::FileExt};

    // An open procfs file refers to this process even if its PID is reused.
    pub struct Process(File, File);

    impl Process {
        pub fn open(pid: i32) -> Option<Self> {
            // Recheck field 22 before accepting two handles opened across a PID rollover.
            let stat = || File::open(format!("/proc/{pid}/stat")).ok();
            let before = start_ticks(&stat()?)?;
            let status = File::open(format!("/proc/{pid}/status")).ok()?;
            let process = Self(status, stat()?);
            (process.started()? == before).then_some(process)
        }

        pub(crate) fn started(&self) -> Option<u64> {
            start_ticks(&self.1)
        }

        pub fn bytes(&self) -> Option<u64> {
            let mut buf = [0; 8192];
            let count = self.0.read_at(&mut buf, 0).ok()?;
            rss(&buf[..count])
        }
    }

    fn start_ticks(stat: &File) -> Option<u64> {
        let mut buf = [0; 4096];
        let n = stat.read_at(&mut buf, 0).ok()?;
        let bytes = &buf[..n];
        // comm may contain spaces, ')' or arbitrary bytes. The next field is #3.
        let fields = bytes.get(bytes.iter().rposition(|&b| b == b')')? + 1..)?;
        std::str::from_utf8(fields)
            .ok()?
            .split_ascii_whitespace()
            .nth(19)?
            .parse()
            .ok()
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
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod platform {
    pub struct Process;

    impl Process {
        pub fn open(_: i32) -> Option<Self> {
            None
        }

        #[cfg(unix)]
        pub(crate) fn started(&self) -> Option<u64> {
            None
        }
        pub fn bytes(&self) -> Option<u64> {
            None
        }
    }
}
