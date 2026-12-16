//! One host-level sample, matching measure/linux.py without a cgroup limit.
//! Only numeric fields leave the parser. A missing optional file is not a zero.
use serde_json::{Value, json};

#[cfg(target_os = "linux")]
pub(super) fn probe() -> (bool, Value) {
    probe_with(|path| std::fs::read_to_string(path))
}

fn probe_with(read: impl Fn(&str) -> std::io::Result<String>) -> (bool, Value) {
    sample(
        &read("/proc/meminfo").unwrap_or_default(),
        &read("/proc/pressure/memory").unwrap_or_default(),
        &read("/proc/vmstat").unwrap_or_default(),
    )
}

fn sample(meminfo: &str, pressure: &str, vmstat: &str) -> (bool, Value) {
    let available = meminfo.lines().find_map(|line| {
        let (key, raw) = line.split_once(':')?;
        if key.trim() != "MemAvailable" {
            return None;
        }
        let mut fields = raw.split_whitespace();
        let n = fields.next()?.parse::<u64>().ok()?;
        match fields.next() {
            Some("kB") => n.checked_mul(1024),
            None => Some(n),
            _ => None,
        }
    });
    let psi = pressure.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        if fields.next()? != "some" {
            return None;
        }
        fields
            .find_map(|field| field.strip_prefix("avg10="))?
            .parse::<f64>()
            .ok()
            .filter(|n| (0.0..=100.0).contains(n))
    });
    let oom = vmstat.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        if fields.next()? != "oom_kill" {
            return None;
        }
        let count = fields.next()?.parse::<u64>().ok()?;
        fields.next().is_none().then_some(count)
    });
    (
        available.is_some(),
        json!({
            "mem_available": available,
            "mem_available_effective": available,
            "psi_memory_some_avg10": psi,
            "oom_kill": oom,
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unreadable_proc_files_are_unknown_and_only_meminfo_is_required() {
        for missing in ["/proc/meminfo", "/proc/pressure/memory", "/proc/vmstat"] {
            let (ok, ev) = probe_with(|path| {
                if path == missing {
                    return Err(std::io::ErrorKind::PermissionDenied.into());
                }
                Ok(match path {
                    "/proc/meminfo" => "MemAvailable: 0 kB",
                    "/proc/pressure/memory" => "some avg10=100.00",
                    "/proc/vmstat" => "oom_kill 7",
                    _ => panic!("unexpected proc path"),
                }
                .to_owned())
            });
            let available = (missing != "/proc/meminfo").then_some(0);
            assert_eq!(ok, available.is_some());
            assert_eq!(
                ev,
                json!({
                    "mem_available": available,
                    "mem_available_effective": available,
                    "psi_memory_some_avg10": (missing != "/proc/pressure/memory").then_some(100.0),
                    "oom_kill": (missing != "/proc/vmstat").then_some(7),
                })
            );
        }
    }

    #[test]
    fn both_kernel_samples_preserve_bytes_percentages_and_zero_counts() {
        let (ok, ev) = sample(
            include_str!("../../../tests/fixtures/linux/synthetic_k6_8/proc/meminfo"),
            include_str!("../../../tests/fixtures/linux/synthetic_k6_8/proc/pressure/memory"),
            include_str!("../../../tests/fixtures/linux/synthetic_k6_8/proc/vmstat"),
        );
        assert!(ok);
        assert_eq!(
            ev,
            json!({
                "mem_available": 9_876_540_u64 * 1024,
                "mem_available_effective": 9_876_540_u64 * 1024,
                "psi_memory_some_avg10": 0.0, "oom_kill": 0,
            })
        );
        let (ok, ev) = sample(
            include_str!("../../../tests/fixtures/linux/synthetic_k5_10/proc/meminfo"),
            include_str!("../../../tests/fixtures/linux/synthetic_k5_10/proc/pressure/memory"),
            include_str!("../../../tests/fixtures/linux/synthetic_k5_10/proc/vmstat"),
        );
        assert!(ok);
        assert_eq!(ev["mem_available"], 1_123_456 * 1024);
        assert_eq!(ev["psi_memory_some_avg10"], 6.2);
        assert_eq!(ev["oom_kill"], 3);
    }

    #[test]
    fn missing_or_invalid_pressure_and_oom_are_unknown() {
        for (psi, vm) in [("", ""), ("some avg10=NaN\nfull avg10=1.0", "oom_kill -2")] {
            let (ok, ev) = sample(
                include_str!("../../../tests/fixtures/linux/synthetic_container/proc/meminfo"),
                psi,
                vm,
            );
            assert!(ok);
            assert_eq!(
                ev,
                json!({
                    "mem_available": 40_u64 << 30,
                    "mem_available_effective": 40_u64 << 30,
                    "psi_memory_some_avg10": null, "oom_kill": null,
                })
            );
        }
    }

    #[test]
    fn missing_or_invalid_available_memory_fails_without_echoing_input() {
        for mem in [
            "",
            "MemFree: 20 kB",
            "MemAvailable: private",
            "MemAvailable: -1 kB",
            "MemAvailable: 18446744073709551615 kB",
        ] {
            let (ok, ev) = sample(mem, "some avg60=0.5 avg10=0.3", "oom_kill 9");
            assert!(!ok);
            assert_eq!(
                ev,
                json!({
                    "mem_available": null, "mem_available_effective": null,
                    "psi_memory_some_avg10": 0.3, "oom_kill": 9,
                })
            );
        }
    }
}
