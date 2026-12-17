//! DESIGN §17.2, corresponding to dev/checks.py's one-shot Mac sample.
//! The probe reports counters and recognized VM kinds, never raw command output.
use std::collections::{BTreeSet, HashMap, HashSet};

use serde_json::{Value, json};

#[cfg(target_os = "macos")]
mod host;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tool {
    VmStat,
    Sysctl,
    Ps,
}

#[cfg(target_os = "macos")]
pub(super) fn probe() -> (bool, Value) {
    sample(
        host::run,
        host::disk_free,
        std::process::id(),
        host::footprint,
    )
}

fn sample(
    mut run: impl FnMut(Tool) -> Option<String>,
    disk_free: impl FnOnce() -> Option<u64>,
    pid: u32,
    footprint: impl FnMut(u32) -> Option<u64>,
) -> (bool, Value) {
    let Some(vm) = run(Tool::VmStat) else {
        return (false, json!({"error":"vm_stat"}));
    };
    let Some(sc) = run(Tool::Sysctl) else {
        return (false, json!({"error":"sysctl"}));
    };
    let Some(mut data) = memory(&vm, &sc) else {
        return (false, json!({"error":"invalid_memory_sample"}));
    };
    // Reuse a single process table for the VM list and our process tree. A
    // failed ps still lets us measure the root, as in measure/mac.py.
    let ps = run(Tool::Ps).unwrap_or_default();
    let (kinds, total) = processes(&ps, pid, footprint);
    data["commands"] = json!(["vm_stat", "sysctl", "ps"]);
    data["vm_processes"] = json!(kinds);
    data["disk_free_bytes"] = json!(disk_free());
    data["self_tree_footprint_bytes"] = json!(total);
    (true, data)
}

fn counters(vm: &str) -> Option<(i64, HashMap<String, i64>)> {
    let (_, header) = vm.split_once("page size of ")?;
    let page = header
        .split_once(" bytes")?
        .0
        .parse::<i64>()
        .ok()
        .filter(|n| *n > 0)?;
    let mut counters = HashMap::new();
    for (key, raw) in vm.lines().filter_map(|s| s.split_once(':')) {
        let raw = raw.trim();
        let Ok(count) = raw.strip_suffix('.').unwrap_or(raw).parse::<u64>() else {
            continue;
        };
        let key = key.trim().trim_matches('"').to_ascii_lowercase();
        let key = key.strip_prefix("pages ").unwrap_or(&key);
        let key = key.strip_suffix(" pages").unwrap_or(key);
        let key = key
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("_");
        counters.insert(key, i64::try_from(count).ok()?);
    }
    // Required even for counters only used by the full recorder.
    for key in ["active", "stored_in_compressor", "swapins", "swapouts"] {
        counters.get(key)?;
    }
    Some((page, counters))
}

fn swap_size(text: &str, label: &str) -> Option<i64> {
    let raw = text
        .split_once(label)?
        .1
        .trim_start()
        .strip_prefix('=')?
        .trim_start();
    let end = raw
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(raw.len());
    let number = raw[..end].parse::<f64>().ok()?;
    let suffix = raw[end..].trim_start();
    let power = match suffix.chars().next() {
        Some('K') => 1,
        Some('M') => 2,
        Some('G') => 3,
        Some('T') => 4,
        Some('B') | None => 0,
        _ if raw[end..].starts_with(char::is_whitespace) => 0,
        _ => return None,
    };
    let bytes = number * 1024_f64.powi(power);
    (bytes < i64::MAX as f64).then_some(bytes as i64)
}

fn memory(vm: &str, sc: &str) -> Option<Value> {
    let fields: HashMap<_, _> = sc
        .lines()
        .filter(|s| !s.starts_with("sysctl:"))
        .filter_map(|s| s.split_once(": "))
        .map(|(k, v)| (k.trim(), v.trim()))
        .collect();
    let number = |key| fields.get(key)?.parse::<i64>().ok().filter(|n| *n >= 0);
    let total = number("hw.memsize")?;
    let (page, counts) = counters(vm)?;
    let bytes = |key| counts.get(key)?.checked_mul(page);
    let occupied = bytes("occupied_by_compressor")?;
    // Headroom is signed. A negative compressor margin is a valid measurement.
    let compressor = ((total - bytes("wired_down")?) / 2).checked_sub(occupied)?;
    let reclaimable = bytes("free")?
        .checked_add(bytes("speculative")?)?
        .checked_add(bytes("purgeable")?)?
        .checked_add(bytes("inactive")?.min(bytes("file_backed")?))?;
    let pressure = match number("kern.memorystatus_vm_pressure_level") {
        Some(1) => "normal",
        Some(2) => "warn",
        Some(4) => "critical",
        _ => "unknown",
    };
    let ratio = number("vm.compressor.segment.total")
        .zip(number("vm.compressor.segment.limit"))
        .filter(|(_, limit)| *limit > 0)
        .map(|(n, limit)| n as f64 / limit as f64);
    let swap = match fields.get("vm.swapusage") {
        Some(line) => {
            swap_size(line, "total")?;
            Some(swap_size(line, "used")?)
        }
        None => None,
    };
    if let Some(load) = fields.get("vm.loadavg") {
        let mut values = load.trim_matches(['{', '}']).split_whitespace();
        for _ in 0..3 {
            values
                .next()?
                .parse::<f64>()
                .ok()
                .filter(|n| n.is_finite() && *n >= 0.0)?;
        }
    }
    Some(json!({
        "h_bytes": compressor.min(reclaimable),
        "compressor_headroom_bytes": compressor,
        "reclaimable_headroom_bytes": reclaimable,
        "pressure": pressure,
        "anonymous_bytes": bytes("anonymous")?,
        "compressor_occupied_bytes": occupied,
        "compressor_segment_ratio": ratio,
        "swap_used_bytes": swap,
    }))
}

fn vm_kind(comm: &str) -> Option<&'static str> {
    let name = comm
        .trim_end_matches('/')
        .rsplit('/')
        .next()?
        .trim()
        .to_ascii_lowercase();
    Some(match name.as_str() {
        "com.docker.virtualization" => "docker-vz",
        "com.docker.krun" => "docker-krun",
        "com.docker.hyperkit" | "hyperkit" => "hyperkit",
        "krunkit" => "krunkit",
        "vfkit" => "vfkit",
        "com.apple.virtualization.virtualmachine" => "vz",
        "orbstack helper" => "orbstack",
        "limactl" | "colima" => "lima",
        "prl_vm_app" => "parallels",
        "vmware-vmx" => "vmware",
        s if s.starts_with("qemu-system-") => "qemu",
        _ => return None,
    })
}

fn processes(
    ps: &str,
    root: u32,
    mut footprint: impl FnMut(u32) -> Option<u64>,
) -> (BTreeSet<&'static str>, Option<u64>) {
    let mut kinds = BTreeSet::new();
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for row in ps.lines() {
        let mut fields = row.split_whitespace();
        let mut id = || fields.next()?.parse::<u32>().ok();
        let (Some(pid), Some(ppid), Some(_uid)) = (id(), id(), id()) else {
            continue;
        };
        if pid > 0 && pid != ppid {
            children.entry(ppid).or_default().push(pid);
        }
        if let Some(kind) = vm_kind(&fields.collect::<Vec<_>>().join(" ")) {
            kinds.insert(kind);
        }
    }
    let mut stack = vec![root];
    let mut seen = HashSet::new();
    let mut total = Some(0_u64);
    while let Some(pid) = stack.pop() {
        if seen.insert(pid) {
            if let Some(bytes) = footprint(pid) {
                total = total.and_then(|sum| sum.checked_add(bytes));
            }
            if let Some(kids) = children.get(&pid) {
                stack.extend(kids);
            }
        }
    }
    (kinds, total)
}

#[cfg(test)]
mod tests {
    use super::*;

    const VM: &str = include_str!("../../../tests/fixtures/mac/vm_stat_warn.txt");
    const INTEL: &str = include_str!("../../../tests/fixtures/mac/synthetic_vm_stat_intel.txt");
    const SC: &str = include_str!("../../../tests/fixtures/mac/sysctl_warn.txt");
    const PS: &str = include_str!("../../../tests/fixtures/mac/synthetic_ps_vms.txt");
    const IDLE: &str = include_str!("../../../tests/fixtures/mac/ps_docker_idle.txt");
    const MINIMAL: &str = "sysctl: unknown oid\nhw.memsize: 34359738368";

    #[test]
    fn negative_headroom_and_aggregate_process_metrics_match_the_reference() {
        let mut calls = Vec::new();
        let (ok, ev) = sample(
            |tool| {
                calls.push(tool);
                Some(
                    match tool {
                        Tool::VmStat => VM,
                        Tool::Sysctl => SC,
                        Tool::Ps => PS,
                    }
                    .to_owned(),
                )
            },
            || Some(120 << 30),
            3000,
            |pid| match pid {
                3000 => Some(1000),
                3021 => None,
                50001 | 50003 => Some(200),
                _ => panic!("unrelated process"),
            },
        );
        assert_eq!(calls, [Tool::VmStat, Tool::Sysctl, Tool::Ps]);
        assert!(ok);
        let compressor = ((32_i64 << 30) - 500_000 * 16384) / 2 - 900_000 * 16384;
        assert!(compressor < 0);
        assert_eq!(
            ev,
            json!({
                "commands": ["vm_stat","sysctl","ps"],
                "h_bytes": compressor,
                "compressor_headroom_bytes": compressor,
                "reclaimable_headroom_bytes": 228_100_i64 * 16384,
                "pressure": "warn",
                "anonymous_bytes": 370_000_i64 * 16384,
                "compressor_occupied_bytes": 900_000_i64 * 16384,
                "compressor_segment_ratio": 0.5,
                "swap_used_bytes": 6_i64 << 30,
                "disk_free_bytes": 120_i64 << 30,
                "vm_processes": ["docker-krun","docker-vz","hyperkit","krunkit","lima","orbstack","qemu","vfkit","vz"],
                "self_tree_footprint_bytes": 1400,
            })
        );
        assert!(!ev.to_string().contains('/'));
    }

    #[test]
    fn intel_page_size_and_missing_optional_values_keep_the_sample_usable() {
        let (ok, ev) = sample(
            |tool| match tool {
                Tool::VmStat => Some(INTEL.into()),
                Tool::Sysctl => Some(MINIMAL.into()),
                Tool::Ps => None,
            },
            || None,
            10,
            |pid| {
                assert_eq!(pid, 10);
                Some(64)
            },
        );
        assert!(ok);
        assert_eq!(ev["h_bytes"], 263_000 * 4096);
        assert_eq!(ev["pressure"], "unknown");
        assert_eq!(ev["vm_processes"], json!([]));
        assert_eq!(ev["self_tree_footprint_bytes"], 64);
        for field in [
            "swap_used_bytes",
            "compressor_segment_ratio",
            "disk_free_bytes",
        ] {
            assert_eq!(ev.get(field), Some(&Value::Null));
        }
    }

    #[test]
    fn bad_required_fields_and_malformed_optional_values_fail_closed() {
        for vm in [
            VM.replace("Swapins:", "other:"),
            VM.replace("16384 bytes", "0 bytes"),
            VM.replace("16384 bytes", "-1 bytes"),
            VM.replace("900000.", "9223372036854775807."),
            VM.replace("Anonymous pages:", "other:"),
        ] {
            assert!(memory(&vm, SC).is_none());
        }
        for sc in [
            SC.replace("hw.memsize", "other"),
            SC.replace("34359738368", "-1"),
            SC.replace("6144.00M", "bad"),
            SC.replace("8192.00M", "bad"),
            SC.replace("6.00 5.00 4.00", "1.0 2.0"),
        ] {
            assert!(memory(VM, &sc).is_none());
        }
        assert_eq!(swap_size("total=9G used = 1.5 G", "used"), Some(3 << 29));
        assert_eq!(swap_size("used = 123B", "used"), Some(123));
        assert_eq!(swap_size("total=5 used=1", "total"), Some(5));
    }

    #[test]
    fn a_failed_required_command_never_runs_ps_or_leaks_raw_text() {
        for (vm, sc, error) in [
            (None, None, "vm_stat"),
            (Some(VM), None, "sysctl"),
            (Some(VM), Some("private"), "invalid_memory_sample"),
        ] {
            let (ok, ev) = sample(
                |tool| match tool {
                    Tool::VmStat => vm.map(String::from),
                    Tool::Sysctl => sc.map(String::from),
                    Tool::Ps => panic!("unexpected ps"),
                },
                || panic!("unexpected disk read"),
                1,
                |_| panic!("unexpected footprint"),
            );
            assert!(!ok);
            assert_eq!(ev, json!({"error":error}));
        }
    }

    #[test]
    fn idle_docker_helpers_are_not_vms_and_a_pid_is_measured_once() {
        let (kinds, bytes) = processes(IDLE, 3000, |_| Some(2));
        assert!(kinds.is_empty());
        // The root and seven descendants, including four grandchildren.
        assert_eq!(bytes, Some(16));
        let ps = "8 9 1 /private/path\n9 8 1 /private/path\n9 8 1 /private/path";
        let (kinds, bytes) = processes(ps, 8, |_| Some(1));
        assert!(kinds.is_empty());
        assert_eq!(bytes, Some(2));
    }
}
