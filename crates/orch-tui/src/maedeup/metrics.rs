//! Opt-in measurements for local PIDs named by the operator. Each value covers
//! one process only. No discovery, association with engine rows or admission logic.

pub use platform::METRIC;

/// An unavailable or exited process must not keep its last known measurement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentMemory {
    pub label: String,
    pub bytes: Option<u64>,
}

struct Target {
    label: String,
    pid: i32,
    process: Option<platform::Process>,
}

/// Session-local handles. The owner samples these outside the render loop.
#[derive(Default)]
pub struct LocalAgents(Vec<Target>);

impl LocalAgents {
    /// Pin the supplied process now. A PID that is unavailable at registration
    /// must not start reporting a different process if the system reuses it.
    pub fn add(&mut self, spec: &str) -> Result<(), &'static str> {
        const FORMAT: &str = "에이전트 이름과 PID를 X1=1234 형식으로 입력하세요.";
        let (label, raw) = spec.split_once('=').ok_or(FORMAT)?;
        if !(1..=12).contains(&label.len())
            || !label
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
            || !raw.bytes().all(|c| c.is_ascii_digit())
        {
            return Err(FORMAT);
        }
        let pid = raw.parse::<i32>().ok().filter(|n| *n > 0).ok_or(FORMAT)?;
        if self
            .0
            .iter()
            .any(|t| t.label.eq_ignore_ascii_case(label) || t.pid == pid)
        {
            return Err("같은 에이전트 이름이나 PID를 두 번 지정할 수 없습니다.");
        }
        self.0.push(Target {
            label: label.to_owned(),
            pid,
            process: platform::Process::open(pid),
        });
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn sample(&self) -> Vec<AgentMemory> {
        self.0
            .iter()
            .map(|t| AgentMemory {
                label: t.label.clone(),
                bytes: t.process.as_ref().and_then(platform::Process::bytes),
            })
            .collect()
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::ffi::{c_int, c_void};

    pub const METRIC: &str = "실제 점유";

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

    pub(super) struct Process {
        pid: i32,
        start: u64,
    }

    impl Process {
        pub(super) fn open(pid: i32) -> Option<Self> {
            Some(Self {
                pid,
                start: usage(pid)?.start_abstime,
            })
        }

        pub(super) fn bytes(&self) -> Option<u64> {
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

    pub const METRIC: &str = "RSS";

    // An open procfs file refers to this process even if its PID is reused.
    pub(super) struct Process(File);

    impl Process {
        pub(super) fn open(pid: i32) -> Option<Self> {
            File::open(format!("/proc/{pid}/status")).ok().map(Self)
        }

        pub(super) fn bytes(&self) -> Option<u64> {
            let mut buf = [0; 8192];
            let count = self.0.read_at(&mut buf, 0).ok()?;
            rss(&buf[..count])
        }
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
    pub const METRIC: &str = "메모리";
    pub(super) struct Process;

    impl Process {
        pub(super) fn open(_: i32) -> Option<Self> {
            None
        }

        pub(super) fn bytes(&self) -> Option<u64> {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_explicit_distinct_targets_are_registered() {
        let mut agents = LocalAgents::default();
        for spec in [
            "",
            "=12",
            "A=0",
            "A=-1",
            "X=+9",
            "X=2147483648",
            "C\x1b=42",
            "A=B=12",
            "A=9,8",
            "A B=2",
            "1234567890123=2",
        ] {
            assert!(agents.add(spec).is_err());
        }
        assert!(agents.is_empty());
        assert!(agents.sample().is_empty());
        agents.add("X1=2147483647").unwrap();
        assert!(agents.add("x1=2").is_err());
        assert!(agents.add("C2=2147483647").is_err());
        assert_eq!(
            agents.sample(),
            [AgentMemory {
                label: "X1".into(),
                bytes: None
            }]
        );
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn reads_the_current_test_process_without_invoking_an_agent() {
        let mut agents = LocalAgents::default();
        agents
            .add(&format!("probe={}", std::process::id()))
            .unwrap();
        for _ in 0..2 {
            let sample = agents.sample();
            assert_eq!(sample[0].label, "probe");
            assert!(sample[0].bytes.is_some_and(|n| n > 0));
        }
    }
}
