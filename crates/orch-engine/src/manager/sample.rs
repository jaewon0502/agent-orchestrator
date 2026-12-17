//! One local admission point (measure/mac.py, sample_mac with ps disabled).
//! Rates need a previous point. Process and VM measurements need a ps view.

use crate::admission::MacPoint;

/// Fail closed when the host is unsupported or a required measurement is missing.
#[must_use]
pub fn local() -> Option<MacPoint> {
    #[cfg(target_os = "macos")]
    {
        host::sample()
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

#[cfg(target_os = "macos")]
mod host {
    use std::io::{ErrorKind, Read};
    use std::os::fd::AsRawFd;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use super::{MacPoint, parse};

    const KEYS: &[&str] = &[
        "hw.memsize",
        "hw.pagesize",
        "hw.ncpu",
        "kern.memorystatus_vm_pressure_level",
        "vm.swapusage",
        "kern.maxprocperuid",
        "vm.compressor.segment.total",
        "vm.compressor.segment.limit",
        "vm.loadavg",
    ];

    fn run(exe: &str, args: &[&str], allow_partial: bool) -> Option<String> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut child = Command::new(exe)
            .args(args)
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let mut stdout = child.stdout.take().expect("piped stdout");
        let mut bytes = Vec::new();
        let mut block = [0; 4096];
        // SAFETY: stdout owns this read end of a new pipe. Nonblocking reads
        // keep the deadline in effect even if a command never closes stdout.
        if unsafe { libc::fcntl(stdout.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } != -1 {
            while Instant::now() < deadline {
                match stdout.read(&mut block) {
                    Ok(0) => match child.try_wait() {
                        Ok(Some(status)) => {
                            let out = String::from_utf8(bytes).ok()?;
                            return (status.success() || (allow_partial && !out.trim().is_empty()))
                                .then_some(out);
                        }
                        Ok(None) => {}
                        Err(_) => break,
                    },
                    Ok(n) if bytes.len() + n <= 64 * 1024 => {
                        bytes.extend_from_slice(&block[..n]);
                        continue;
                    }
                    Err(e)
                        if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
                    _ => break,
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        let _ = child.kill();
        let _ = child.wait();
        None
    }

    fn disk_free() -> Option<i64> {
        [c"/System/Volumes/Data", c"/"]
            .into_iter()
            .find_map(|path| {
                let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
                // SAFETY: path is NUL terminated and stat is writable. Only success
                // initializes the output. Use available blocks as shutil.disk_usage does.
                let stat = unsafe {
                    if libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) != 0 {
                        return None;
                    }
                    stat.assume_init()
                };
                i64::try_from(u128::from(stat.f_bavail) * u128::from(stat.f_frsize)).ok()
            })
    }

    pub(super) fn sample() -> Option<MacPoint> {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_secs_f64();
        let vm = run("/usr/bin/vm_stat", &[], false)?;
        // sysctl may return nonzero for one unknown oid and print all the rest.
        let sc = run("/usr/sbin/sysctl", KEYS, true)?;
        parse::point(ts, &vm, &sc, disk_free())
    }
}

#[cfg(any(test, target_os = "macos"))]
mod parse {
    use std::collections::HashMap;
    use std::sync::LazyLock;

    use regex::Regex;

    use super::MacPoint;

    fn headroom(vm: &str, total: i64) -> Option<i64> {
        static PAGE: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"page size of ([0-9]+) bytes").unwrap());
        static LINE: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r#"^\s*"?([^":]+?)"?\s*:\s*([0-9]+)\.?\s*$"#).unwrap());
        static SEP: LazyLock<Regex> = LazyLock::new(|| Regex::new("[^a-z0-9]+").unwrap());
        let page = PAGE.captures(vm)?[1]
            .parse::<i64>()
            .ok()
            .filter(|&n| n > 0)?;
        let mut counters = HashMap::new();
        for fields in vm.lines().filter_map(|line| LINE.captures(line)) {
            let key = fields[1].trim().to_ascii_lowercase();
            let key = key.strip_prefix("pages ").unwrap_or(&key);
            let key = key.strip_suffix(" pages").unwrap_or(key);
            let key = SEP.replace_all(key, "_");
            counters.insert(
                key.trim_matches('_').to_owned(),
                fields[2].parse::<i64>().ok()?,
            );
        }
        // Require the same counters as sample_mac, including those that only
        // contribute to rates or the full recorder.
        for key in [
            "active",
            "anonymous",
            "stored_in_compressor",
            "swapins",
            "swapouts",
        ] {
            counters.get(key)?;
        }
        let bytes = |key: &str| counters.get(key)?.checked_mul(page);
        let compressor =
            ((total - bytes("wired_down")?) / 2).checked_sub(bytes("occupied_by_compressor")?)?;
        let reclaimable = bytes("free")?
            .checked_add(bytes("speculative")?)?
            .checked_add(bytes("purgeable")?)?
            .checked_add(bytes("inactive")?.min(bytes("file_backed")?))?;
        Some(compressor.min(reclaimable))
    }

    fn swap_used(text: &str) -> Option<i64> {
        static SIZE: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"(total|used)\s*=\s*([0-9.]+)\s*([KMGTB]?)").unwrap());
        let size = |label: &str| {
            let m = SIZE.captures_iter(text).find(|m| &m[1] == label)?;
            let power = match &m[3] {
                "K" => 1,
                "M" => 2,
                "G" => 3,
                "T" => 4,
                _ => 0,
            };
            let value = m[2].parse::<f64>().ok()? * 1024_f64.powi(power);
            (value < i64::MAX as f64).then_some(value as i64)
        };
        size("total")?;
        size("used")
    }

    fn load(text: &str) -> Option<f64> {
        static NUM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[0-9]+(?:\.[0-9]+)?").unwrap());
        let mut numbers = NUM.find_iter(text);
        let first = numbers.next()?.as_str().parse::<f64>().ok()?;
        numbers.nth(1)?;
        first.is_finite().then_some(first)
    }

    pub(super) fn point(ts: f64, vm: &str, sc: &str, disk_free: Option<i64>) -> Option<MacPoint> {
        let fields: HashMap<_, _> = sc
            .lines()
            .filter(|s| !s.starts_with("sysctl:"))
            .filter_map(|s| s.split_once(": "))
            .map(|(k, v)| (k.trim(), v.trim()))
            .collect();
        let number = |key: &str| {
            let text = fields.get(key)?;
            text.bytes()
                .all(|c| c.is_ascii_digit())
                .then(|| text.parse::<i64>().ok())?
        };
        let pressure = match number("kern.memorystatus_vm_pressure_level") {
            Some(1) => "normal",
            Some(2) => "warn",
            Some(4) => "critical",
            _ => "unknown",
        };
        let compressor_ratio = number("vm.compressor.segment.total")
            .zip(number("vm.compressor.segment.limit"))
            .filter(|&(_, limit)| limit > 0)
            .map(|(n, limit)| n as f64 / limit as f64);
        Some(MacPoint {
            ts,
            h: headroom(vm, number("hw.memsize")?)?,
            pressure: pressure.into(),
            swap_used: match fields.get("vm.swapusage") {
                Some(text) => Some(swap_used(text)?),
                None => None,
            },
            compressor_ratio,
            disk_free,
            load1: match fields.get("vm.loadavg") {
                Some(text) => Some(load(text)?),
                None => None,
            },
            ncpu: number("hw.ncpu"),
            proc_limit: number("kern.maxprocperuid"),
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{MacPoint, parse::point};

    // The same synthetic input as tests/test_measure_mac.py. Never inspect a live host.
    const VM: &str = include_str!("../../../../tests/fixtures/mac/vm_stat_warn.txt");
    const INTEL: &str = include_str!("../../../../tests/fixtures/mac/synthetic_vm_stat_intel.txt");
    const SC: &str = include_str!("../../../../tests/fixtures/mac/sysctl_warn.txt");

    #[test]
    fn compressor_uses_occupied_pages_and_can_leave_negative_headroom() {
        assert_eq!(
            point(1234.5, VM, SC, Some(101 << 30)),
            Some(MacPoint {
                ts: 1234.5,
                h: ((32_i64 << 30) - 500_000 * 16384) / 2 - 900_000 * 16384,
                pressure: "warn".into(),
                swap_used: Some(6 << 30),
                compressor_ratio: Some(0.5),
                disk_free: Some(101 << 30),
                load1: Some(6.0),
                ncpu: Some(10),
                proc_limit: Some(4000),
                ..Default::default()
            })
        );
    }

    #[test]
    fn partial_sysctl_uses_reclaimable_memory_and_omits_unavailable_metrics() {
        let sc = "hw.memsize: 34359738368\nsysctl: unknown oid\nvm.compressor.segment.limit: 0\n";
        assert_eq!(
            point(7., INTEL, sc, None),
            Some(MacPoint {
                ts: 7.,
                h: (10_000 + 2_000 + 1_000 + 250_000) * 4096,
                pressure: "unknown".into(),
                ..Default::default()
            })
        );
        let sc = format!(
            "{sc}vm.swapusage: total = 2G used = 12.34M\nkern.memorystatus_vm_pressure_level: 4"
        );
        let p = point(8., INTEL, &sc, None).unwrap();
        assert_eq!(p.swap_used, Some(12_939_427));
        assert_eq!(p.pressure, "critical");
    }

    #[test]
    fn broken_required_inputs_and_malformed_reports_fail_closed() {
        assert!(point(1., VM, "hw.ncpu: 10", None).is_none());
        assert!(point(1., &VM.replace("page size", "size"), SC, None).is_none());
        assert!(point(1., &VM.replace("Swapins", "unknown"), SC, None).is_none());
        for field in ["vm.loadavg: { 5 2 }", "vm.swapusage: used = 2M"] {
            assert!(point(1., VM, &format!("{SC}\n{field}"), None).is_none());
        }
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn unsupported_hosts_provide_no_local_point() {
        assert_eq!(super::local(), None);
    }
}
