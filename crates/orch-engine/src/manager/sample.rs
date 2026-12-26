//! One local admission point: of a Mac (measure/mac.py, sample_mac), or of Linux
//! (measure/linux.py). A Mac's rates need a previous point, which this process keeps.
//! The point is read from the kernel without starting a process (PORTING.md O2): `reading` gives
//! the point `parse` got from the text `vm_stat` and `sysctl` print, and `parse` stays as the
//! reference the tests compare it with.

#[cfg(any(debug_assertions, test, target_os = "macos"))]
use crate::admission::MacPoint;
use crate::admission::Point;

/// Fail closed when the host is unsupported or a required measurement is missing.
#[must_use]
pub fn local() -> Option<Point> {
    #[cfg(debug_assertions)]
    if let Some(idle) = pretended() {
        return Some(Point::Mac(idle));
    }
    #[cfg(target_os = "macos")]
    {
        host::sample().map(Point::Mac)
    }
    #[cfg(target_os = "linux")]
    {
        linux::sample().map(Point::Linux)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

/// An idle machine for the tests that run the built `orch`: how busy the real one is, and
/// whether it is a Mac, must not decide them. A release build has no such switch.
#[cfg(debug_assertions)]
fn pretended() -> Option<MacPoint> {
    std::env::var_os("ORCH_TEST_IDLE_HOST")?;
    let now = std::time::UNIX_EPOCH.elapsed().ok()?;
    Some(MacPoint {
        ts: now.as_secs_f64(),
        h: 64 << 30,
        pressure: "normal".to_owned(),
        disk_free: Some(120 << 30),
        ..MacPoint::default()
    })
}

/// What Linux says of itself in files (measure/linux.py). A file that is missing or does not
/// read leaves its value out, and admission skips that check, but for the memory.
#[cfg(any(test, target_os = "linux"))]
mod linux {
    use std::fs;
    use std::os::unix::fs::MetadataExt as _;
    use std::path::{Path, PathBuf};
    use std::time::{SystemTime, UNIX_EPOCH};

    use crate::admission::LinuxPoint;

    fn read(root: &Path, file: &str) -> Option<String> {
        let bytes = fs::read(root.join(file)).ok()?;
        Some(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// The number of `name` among lines of `name: 12 kB` or `name 12`, a kB one in bytes.
    fn number(text: &str, name: &str) -> Option<i64> {
        let rest = text
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix([':', ' ']))?;
        let mut words = rest.split_whitespace();
        let n: i64 = words.next()?.parse().ok()?;
        match words.next() {
            Some("kB") => n.checked_mul(1024),
            _ => Some(n),
        }
    }

    /// The share of the last ten seconds in the `some` or `full` line of a pressure file.
    fn pressure(text: &str, line: &str) -> Option<f64> {
        let rest = text
            .lines()
            .find_map(|l| l.strip_prefix(line)?.strip_prefix(" avg10="))?;
        let percent: f64 = rest.split(' ').next()?.parse().ok()?;
        percent.is_finite().then_some(percent)
    }

    /// `MemAvailable`, which knows no cgroup. The manager and its workers may run in one with
    /// a limit (a container, a service, a slice), or in one below it: what each of those
    /// leaves counts too, with the file pages that go first when memory runs short.
    fn available(root: &Path, meminfo: &str) -> Option<i64> {
        let left = |group: &Path| {
            let file = |name: &str| read(root, group.join(name).to_str()?);
            // "max" is no limit.
            let limit: i64 = file("memory.max")?.trim().parse().ok()?;
            let used: i64 = file("memory.current")?.trim().parse().ok()?;
            let cache = file("memory.stat").and_then(|stat| number(&stat, "inactive_file"));
            Some((limit - used + cache.unwrap_or(0)).clamp(0, limit.max(0)))
        };
        let mount = Path::new("sys/fs/cgroup");
        let own = read(root, "proc/self/cgroup").unwrap_or_default();
        // A container's own group is the root of its mount. One outside it shows with "..".
        let own = own
            .lines()
            .find_map(|line| line.strip_prefix("0::/"))
            .filter(|path| !path.split('/').any(|part| part == ".."))
            .unwrap_or("");
        mount
            .join(own)
            .ancestors()
            .take_while(|group| group.starts_with(mount))
            .filter_map(left)
            .chain(number(meminfo, "MemAvailable"))
            .min()
    }

    /// The threads of the processes of `uid`: the kernel's process limit counts those.
    fn tasks(root: &Path, uid: u32) -> Option<i64> {
        let mut tasks = 0;
        for entry in fs::read_dir(root.join("proc")).ok()?.flatten() {
            let name = entry.file_name();
            let Some(pid) = name.to_str().filter(|n| n.parse::<u32>().is_ok()) else {
                continue;
            };
            if entry.metadata().is_ok_and(|m| m.uid() == uid)
                && let Some(stat) = read(root, &format!("proc/{pid}/stat"))
            {
                // The program's name, in parentheses, may hold anything; num_threads is the
                // eighteenth field after it.
                let threads = stat
                    .rsplit_once(") ")
                    .and_then(|(_, rest)| rest.split(' ').nth(17)?.parse::<i64>().ok());
                tasks += threads.unwrap_or(1);
            }
        }
        (tasks > 0).then_some(tasks)
    }

    /// The point that the files under `root` give.
    pub(super) fn point(root: &Path, ts: f64, uid: u32) -> LinuxPoint {
        let file = |name: &str| read(root, name).unwrap_or_default();
        let (meminfo, stat) = (file("proc/meminfo"), file("proc/stat"));
        let (memory, cpu) = (file("proc/pressure/memory"), file("proc/pressure/cpu"));
        let cpus = stat
            .lines()
            .filter_map(|line| line.strip_prefix("cpu"))
            .filter(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
            .count();
        let load1 = file("proc/loadavg")
            .split(' ')
            .next()
            .and_then(|load| load.parse::<f64>().ok());
        LinuxPoint {
            ts,
            mem_available: available(root, &meminfo),
            mem_total: number(&meminfo, "MemTotal"),
            swap_total: number(&meminfo, "SwapTotal"),
            psi_mem_some: pressure(&memory, "some"),
            psi_mem_full: pressure(&memory, "full"),
            psi_cpu_some: pressure(&cpu, "some"),
            oom_kill: number(&file("proc/vmstat"), "oom_kill"),
            load1: load1.filter(|load| load.is_finite()),
            ncpu: i64::try_from(cpus).ok().filter(|&n| n > 0),
            user_procs: tasks(root, uid),
            ..LinuxPoint::default()
        }
    }

    /// The disk of the person's home, where the state directory is, and the process limit.
    pub(super) fn sample() -> Option<LinuxPoint> {
        use std::os::unix::ffi::OsStrExt as _;

        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_secs_f64();
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let home = home.filter(|h| h.is_absolute() && h.exists());
        let home = home.unwrap_or_else(|| "/".into());
        let home = std::ffi::CString::new(home.as_os_str().as_bytes()).ok()?;
        // SAFETY: getuid has no preconditions, and all zero is a valid value of both structs.
        let (uid, mut disk, mut limit) = unsafe {
            (
                libc::getuid(),
                std::mem::zeroed::<libc::statvfs>(),
                std::mem::zeroed::<libc::rlimit>(),
            )
        };
        // SAFETY: the path is NUL terminated, and both calls write one struct of their type.
        let (disk_read, limit_read) = unsafe {
            (
                libc::statvfs(home.as_ptr(), &raw mut disk) == 0,
                libc::getrlimit(libc::RLIMIT_NPROC, &raw mut limit) == 0,
            )
        };
        let free = u128::from(disk.f_bavail) * u128::from(disk.f_frsize);
        let limited = limit_read && limit.rlim_cur != libc::RLIM_INFINITY;
        Some(LinuxPoint {
            disk_free: i64::try_from(free).ok().filter(|_| disk_read),
            proc_limit: i64::try_from(limit.rlim_cur).ok().filter(|_| limited),
            ..point(Path::new("/"), ts, uid)
        })
    }
}

#[cfg(target_os = "macos")]
mod host {
    use std::ffi::CStr;
    use std::sync::{Mutex, PoisonError};
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::MacPoint;
    use super::reading::{self, Reading, Swapped};

    fn disk_free() -> Option<i64> {
        [c"/System/Volumes/Data", c"/"]
            .into_iter()
            .find_map(|path| {
                // Use available blocks as shutil.disk_usage does.
                let stat = sys::statvfs(path)?;
                i64::try_from(u128::from(stat.f_bavail) * u128::from(stat.f_frsize)).ok()
            })
    }

    /// What `vm_stat` and `sysctl <keys>` would print now, read without starting either.
    pub(super) fn read() -> Option<Reading> {
        // vm_stat fails when host_statistics64 does.
        let vm = sys::vm_statistics()?;
        // sysctl(8) prints Q and I values signed and IU values unsigned, and nothing for a name
        // it cannot read. The parser takes only digits.
        let quad = |name: &CStr| sys::sysctl::<i64>(name).ok().flatten().filter(|&n| n >= 0);
        let int = |name: &CStr| {
            sys::sysctl::<i32>(name)
                .ok()
                .flatten()
                .filter(|&n| n >= 0)
                .map(i64::from)
        };
        let uint = |name: &CStr| sys::sysctl::<u32>(name).ok().flatten().map(i64::from);
        // A struct of another size prints as text the parser rejects, which fails the point.
        let swap = sys::sysctl::<libc::xsw_usage>(c"vm.swapusage").ok()?;
        let load = sys::sysctl::<sys::Loadavg>(c"vm.loadavg").ok()?;
        Some(Reading {
            page: sys::page_size(),
            // vm_stat prints "Pages free" as free_count - speculative_count in natural_t.
            free: vm.free_count.wrapping_sub(vm.speculative_count),
            speculative: vm.speculative_count,
            inactive: vm.inactive_count,
            file_backed: vm.external_page_count,
            purgeable: vm.purgeable_count,
            wired: vm.wire_count,
            occupied: vm.compressor_page_count,
            memsize: quad(c"hw.memsize"),
            pressure: int(c"kern.memorystatus_vm_pressure_level"),
            ncpu: int(c"hw.ncpu"),
            proc_limit: int(c"kern.maxprocperuid"),
            segments: uint(c"vm.compressor.segment.total"),
            segment_limit: uint(c"vm.compressor.segment.limit"),
            swapins: vm.swapins,
            swapouts: vm.swapouts,
            swap: swap.map(|s| (s.xsu_total, s.xsu_used)),
            load: load.map(|l| (l.ldavg[0], l.fscale)),
        })
    }

    /// What one point keeps for the next.
    struct Last {
        swap: Swapped,
        /// The machines inside this Mac, and when they were looked up: each path is a system
        /// call, and there are hundreds.
        vms: Vec<i32>,
        looked_at: f64,
    }
    static LAST: Mutex<Option<Last>> = Mutex::new(None);
    const LOOK_EVERY_S: f64 = 30.0;

    pub(super) fn sample() -> Option<MacPoint> {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_secs_f64();
        let read = read()?;
        let mut point = reading::point(ts, &read, disk_free())?;
        let swap = Swapped {
            ts,
            pages_in: read.swapins,
            pages_out: read.swapouts,
            used: point.swap_used,
        };
        let mut last = LAST.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(last) = &*last {
            reading::rates(&last.swap, &swap, read.page, &mut point);
        }
        let pids = sys::own_processes();
        point.user_procs = pids
            .as_ref()
            .and_then(|pids| i64::try_from(pids.len()).ok());
        let (vms, looked_at) = match last.take() {
            Some(last) if (0.0..LOOK_EVERY_S).contains(&(ts - last.looked_at)) => {
                (last.vms, last.looked_at)
            }
            _ => {
                let vm = |pid: &i32| sys::path(*pid).is_some_and(|path| reading::holds_vm(&path));
                (pids.into_iter().flatten().filter(vm).collect(), ts)
            }
        };
        point.vm_running = Some(!vms.is_empty());
        let footprints: Vec<i64> = vms.iter().filter_map(|&pid| sys::footprint(pid)).collect();
        point.vm_footprint = (!footprints.is_empty()).then(|| footprints.iter().sum());
        *last = Some(Last {
            swap,
            vms,
            looked_at,
        });
        Some(point)
    }

    /// Every unsafe call of the sampler, each behind a function that returns plain data.
    mod sys {
        use std::ffi::CStr;
        use std::mem::MaybeUninit;

        unsafe extern "C" {
            /// <mach/vm_page_size.h>: the kernel page size, which vm_stat prints and the page
            /// counts are in. vm_page_size can differ (4096 in an x86_64 process under Rosetta).
            static vm_kernel_page_size: libc::vm_size_t;
            /// <mach/mach_port.h>, not in libc. ipc_space_t and mach_port_name_t are both
            /// mach_port_t in user space.
            fn mach_port_deallocate(
                task: libc::mach_port_t,
                name: libc::mach_port_t,
            ) -> libc::kern_return_t;
        }

        /// <sys/sysctl.h> `struct loadavg`, the value of vm.loadavg. Not in libc.
        #[repr(C)]
        #[derive(Clone, Copy)]
        pub(super) struct Loadavg {
            /// fixpt_t (u_int32_t), in units of fscale.
            pub(super) ldavg: [u32; 3],
            pub(super) fscale: libc::c_long,
        }

        /// A value for which any bytes of its size are valid.
        ///
        /// # Safety
        ///
        /// Implement only for integers and `repr(C)` structs of integers.
        pub(super) unsafe trait Plain: Copy {}
        // SAFETY: integers, and repr(C) structs of integers (boolean_t is an int).
        unsafe impl Plain for i32 {}
        // SAFETY: as above.
        unsafe impl Plain for u32 {}
        // SAFETY: as above.
        unsafe impl Plain for i64 {}
        // SAFETY: as above.
        unsafe impl Plain for libc::xsw_usage {}
        // SAFETY: as above.
        unsafe impl Plain for Loadavg {}

        /// The value has another size than asked for: sysctl(8) prints text the parser rejects.
        pub(super) struct Malformed;

        /// One sysctl by name. `Ok(None)` when sysctl(8) would print nothing for it (an unknown
        /// name or another error).
        pub(super) fn sysctl<T: Plain>(name: &CStr) -> Result<Option<T>, Malformed> {
            let mut value = MaybeUninit::<T>::uninit();
            let mut len = size_of::<T>();
            // SAFETY: name is NUL terminated and value has room for len bytes. newp is null, so
            // nothing is set.
            let rc = unsafe {
                libc::sysctlbyname(
                    name.as_ptr(),
                    value.as_mut_ptr().cast(),
                    &mut len,
                    std::ptr::null_mut(),
                    0,
                )
            };
            if rc != 0 {
                // ENOMEM: the value is larger than T.
                return match std::io::Error::last_os_error().raw_os_error() {
                    Some(libc::ENOMEM) => Err(Malformed),
                    _ => Ok(None),
                };
            }
            if len != size_of::<T>() {
                return Err(Malformed);
            }
            // SAFETY: the kernel wrote all size_of::<T>() bytes, and any bytes are a valid T.
            Ok(Some(unsafe { value.assume_init() }))
        }

        /// The kernel page counters vm_stat prints. The kernel rate-limits this call for
        /// processes that are not platform binaries (xnu `rate_limit_host_statistics`): after
        /// 2 to 10 calls a second, counted across all such processes, it returns the last
        /// result, which can be up to a second old. vm_stat is a platform binary and always
        /// reads fresh counters. The manager measures at most once per `MAC_PERIOD_S` (2 s,
        /// `Places::sample`) while its samples succeed, so its own calls never reach the limit;
        /// only other processes polling can make it read a cached answer, and that is at most a
        /// second old, inside the 2 s period admission already accepts.
        // libc deprecates its Mach calls in favour of the mach2 crate, which is not a dependency.
        #[allow(deprecated)]
        pub(super) fn vm_statistics() -> Option<libc::vm_statistics64> {
            let mut stat = MaybeUninit::<libc::vm_statistics64>::zeroed();
            let mut count = libc::HOST_VM_INFO64_COUNT;
            // SAFETY: count is the size of stat in integer_t, so the kernel writes only inside
            // it. All zero is a valid vm_statistics64, so fields the kernel leaves are zero (as
            // in vm_stat). The send right mach_host_self adds is released after use.
            unsafe {
                let host = libc::mach_host_self();
                let kr = libc::host_statistics64(
                    host,
                    libc::HOST_VM_INFO64,
                    stat.as_mut_ptr().cast(),
                    &mut count,
                );
                mach_port_deallocate(libc::mach_task_self(), host);
                (kr == libc::KERN_SUCCESS).then(|| stat.assume_init())
            }
        }

        pub(super) fn page_size() -> usize {
            // SAFETY: libsystem_kernel sets this integer before main and never changes it.
            unsafe { vm_kernel_page_size }
        }

        /// The ids of the processes of this user, as `ps -U` lists them.
        pub(super) fn own_processes() -> Option<Vec<i32>> {
            /// <sys/proc_info.h>, not in libc.
            const PROC_UID_ONLY: u32 = 4;
            // SAFETY: geteuid has no preconditions. Without a buffer the kernel only says how
            // many bytes it would fill, with room for some more processes.
            let (uid, bytes) = unsafe {
                let uid = libc::geteuid();
                let none = std::ptr::null_mut();
                (uid, libc::proc_listpids(PROC_UID_ONLY, uid, none, 0))
            };
            let mut pids = vec![0_i32; usize::try_from(bytes).ok()? / size_of::<i32>()];
            let room = i32::try_from(size_of_val(pids.as_slice())).ok()?;
            // SAFETY: the buffer is writable and holds `room` bytes.
            let filled =
                unsafe { libc::proc_listpids(PROC_UID_ONLY, uid, pids.as_mut_ptr().cast(), room) };
            let filled = usize::try_from(filled).ok().filter(|&n| n > 0)?;
            pids.truncate(filled / size_of::<i32>());
            Some(pids)
        }

        /// The executable of a process, `None` when it ended or is not this user's to see.
        pub(super) fn path(pid: i32) -> Option<String> {
            const MAX: usize = 4 * libc::MAXPATHLEN as usize;
            let mut path = vec![0_u8; MAX];
            // SAFETY: the buffer is writable and holds MAX bytes, the most the call takes.
            let n = unsafe { libc::proc_pidpath(pid, path.as_mut_ptr().cast(), MAX as u32) };
            path.truncate(usize::try_from(n).ok().filter(|&n| n > 0)?);
            String::from_utf8(path).ok()
        }

        /// The memory a process holds, as the pressure of the Mac counts it.
        pub(super) fn footprint(pid: i32) -> Option<i64> {
            let mut info = MaybeUninit::<libc::rusage_info_v0>::zeroed();
            // SAFETY: the buffer is a rusage_info_v0, which this flavor fills; all zero is valid.
            let info = unsafe {
                (libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V0, info.as_mut_ptr().cast()) == 0)
                    .then(|| info.assume_init())
            }?;
            i64::try_from(info.ri_phys_footprint).ok()
        }

        pub(super) fn statvfs(path: &CStr) -> Option<libc::statvfs> {
            let mut stat = MaybeUninit::<libc::statvfs>::uninit();
            // SAFETY: path is NUL terminated and stat is writable. Only success initializes the
            // output.
            unsafe {
                (libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) == 0).then(|| stat.assume_init())
            }
        }
    }
}

/// The values behind one point as the kernel holds them, before `vm_stat` and `sysctl` print
/// them. `point` gives what `parse::point` gets from that text.
#[cfg(any(test, target_os = "macos"))]
mod reading {
    use super::MacPoint;

    #[derive(Clone, Copy, Debug, Default, PartialEq)]
    pub(super) struct Reading {
        /// The page size in vm_stat's header.
        pub(super) page: usize,
        /// vm_stat's "Pages free", "Pages speculative", "Pages inactive", "File-backed pages",
        /// "Pages purgeable", "Pages wired down" and "Pages occupied by compressor".
        pub(super) free: u32,
        pub(super) speculative: u32,
        pub(super) inactive: u32,
        pub(super) file_backed: u32,
        pub(super) purgeable: u32,
        pub(super) wired: u32,
        pub(super) occupied: u32,
        /// hw.memsize, kern.memorystatus_vm_pressure_level, hw.ncpu, kern.maxprocperuid,
        /// vm.compressor.segment.total and vm.compressor.segment.limit. None when sysctl prints
        /// nothing or something other than digits.
        pub(super) memsize: Option<i64>,
        pub(super) pressure: Option<i64>,
        pub(super) ncpu: Option<i64>,
        pub(super) proc_limit: Option<i64>,
        pub(super) segments: Option<i64>,
        pub(super) segment_limit: Option<i64>,
        /// vm.swapusage xsu_total and xsu_used, in bytes.
        pub(super) swap: Option<(u64, u64)>,
        /// vm.loadavg ldavg[0] and fscale.
        pub(super) load: Option<(u32, i64)>,
        /// vm_stat's "Swapins" and "Swapouts": pages since the Mac started.
        pub(super) swapins: u64,
        pub(super) swapouts: u64,
    }

    /// The swap counters of one point.
    #[derive(Clone, Copy, Debug)]
    pub(super) struct Swapped {
        pub(super) ts: f64,
        pub(super) pages_in: u64,
        pub(super) pages_out: u64,
        pub(super) used: Option<i64>,
    }

    /// Put into `point` how fast the Mac swapped from `before` to `now`. A counter that went
    /// back says nothing.
    pub(super) fn rates(before: &Swapped, now: &Swapped, page: usize, point: &mut MacPoint) {
        let seconds = now.ts - before.ts;
        if seconds <= 0.0 {
            return;
        }
        let rate = |before: u64, now: u64| {
            let pages = now.checked_sub(before)?;
            Some(pages as f64 * page as f64 / seconds)
        };
        point.swapin_bps = rate(before.pages_in, now.pages_in);
        point.swapout_bps = rate(before.pages_out, now.pages_out);
        point.swap_growth_per_min = before
            .used
            .zip(now.used)
            .map(|(before, now)| (now - before) as f64 / seconds * 60.0);
    }

    /// Whether a program holds the memory of a machine inside this Mac, or runs only while one
    /// is up (measure/mac.py `_VM_NAMES`). Docker's other programs run while it sleeps.
    pub(super) fn holds_vm(path: &str) -> bool {
        let name = path.rsplit('/').next().unwrap_or(path).to_lowercase();
        name.starts_with("qemu-system-")
            || matches!(
                name.as_str(),
                "com.docker.virtualization"
                    | "com.docker.krun"
                    | "com.docker.hyperkit"
                    | "hyperkit"
                    | "krunkit"
                    | "vfkit"
                    | "com.apple.virtualization.virtualmachine"
                    | "orbstack helper"
                    | "limactl"
                    | "colima"
                    | "prl_vm_app"
                    | "vmware-vmx"
            )
    }

    fn headroom(r: &Reading, total: i64) -> Option<i64> {
        let page = i64::try_from(r.page).ok().filter(|&n| n > 0)?;
        let bytes = |pages: u32| i64::from(pages).checked_mul(page);
        let compressor = ((total - bytes(r.wired)?) / 2).checked_sub(bytes(r.occupied)?)?;
        let reclaimable = bytes(r.free)?
            .checked_add(bytes(r.speculative)?)?
            .checked_add(bytes(r.purgeable)?)?
            .checked_add(bytes(r.inactive)?.min(bytes(r.file_backed)?))?;
        Some(compressor.min(reclaimable))
    }

    /// `x` as `%.2f` prints it and `str::parse` reads it back. Rust's `{:.2}` rounds the exact
    /// value half to even, as printf does. sysctl(8) prints swap sizes and load averages so.
    fn printed(x: f64) -> Option<f64> {
        format!("{x:.2}").parse().ok()
    }

    /// sysctl(8) prints a swap size in MiB (`%.2fM`). The parser reads it back in bytes.
    fn swap_bytes(bytes: u64) -> Option<i64> {
        let value = printed(bytes as f64 / (1024.0 * 1024.0))? * 1024_f64.powi(2);
        (value < i64::MAX as f64).then_some(value as i64)
    }

    pub(super) fn point(ts: f64, r: &Reading, disk_free: Option<i64>) -> Option<MacPoint> {
        let pressure = match r.pressure {
            Some(1) => "normal",
            Some(2) => "warn",
            Some(4) => "critical",
            _ => "unknown",
        };
        let compressor_ratio = r
            .segments
            .zip(r.segment_limit)
            .filter(|&(_, limit)| limit > 0)
            .map(|(n, limit)| n as f64 / limit as f64);
        Some(MacPoint {
            ts,
            h: headroom(r, r.memsize?)?,
            pressure: pressure.into(),
            swap_used: match r.swap {
                Some((total, used)) => {
                    swap_bytes(total)?;
                    Some(swap_bytes(used)?)
                }
                None => None,
            },
            compressor_ratio,
            disk_free,
            // sysctl(8) prints ldavg[0] / fscale.
            load1: match r.load {
                Some((avg, fscale)) => {
                    Some(printed(f64::from(avg) / fscale as f64).filter(|x| x.is_finite())?)
                }
                None => None,
            },
            ncpu: r.ncpu,
            proc_limit: r.proc_limit,
            ..Default::default()
        })
    }
}

/// The text path the sampler used before it read the kernel directly. Tests compare with it.
#[cfg(test)]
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
    use super::reading::{self, Reading, Swapped};
    use super::{MacPoint, parse::point};
    use crate::admission::LinuxPoint;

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

    #[test]
    fn direct_reading_gives_the_parsed_point_of_recorded_outputs() {
        // The kernel values behind VM and SC. vm_stat prints free_count - speculative_count.
        let warn = Reading {
            page: 16384,
            free: 8000,
            speculative: 20_000,
            inactive: 250_000,
            file_backed: 200_000,
            purgeable: 100,
            wired: 500_000,
            occupied: 900_000,
            memsize: Some(32 << 30),
            pressure: Some(2),
            ncpu: Some(10),
            proc_limit: Some(4000),
            segments: Some(400_000),
            segment_limit: Some(800_000),
            swap: Some((8192 << 20, 6144 << 20)),
            load: Some((6 << 11, 1 << 11)),
            ..Default::default()
        };
        let disk = Some(101 << 30);
        assert_eq!(
            reading::point(1234.5, &warn, disk),
            point(1234.5, VM, SC, disk)
        );
        let intel = Reading {
            page: 4096,
            free: 10_000,
            speculative: 2000,
            inactive: 400_000,
            file_backed: 250_000,
            purgeable: 1000,
            wired: 300_000,
            occupied: 300_000,
            memsize: Some(32 << 30),
            segment_limit: Some(0),
            ..Default::default()
        };
        let sc = "hw.memsize: 34359738368\nsysctl: unknown oid\nvm.compressor.segment.limit: 0\n";
        assert_eq!(reading::point(7., &intel, None), point(7., INTEL, sc, None));
        for broken in [
            Reading {
                memsize: None,
                ..warn
            },
            Reading { page: 0, ..warn },
        ] {
            assert_eq!(reading::point(1., &broken, None), None);
        }
    }

    #[test]
    fn swap_rates_come_from_two_points() {
        let before = Swapped {
            ts: 10.0,
            pages_in: 1000,
            pages_out: 500,
            used: Some(1 << 30),
        };
        let now = Swapped {
            ts: 12.0,
            pages_in: 3000,
            pages_out: 400,
            used: Some((1 << 30) + (1 << 20)),
        };
        let mut point = MacPoint::default();
        reading::rates(&before, &now, 16384, &mut point);
        assert_eq!(point.swapin_bps, Some(2000.0 * 16384.0 / 2.0));
        assert_eq!(point.swapout_bps, None, "the counter went back");
        assert_eq!(point.swap_growth_per_min, Some(30.0 * f64::from(1 << 20)));
        let mut same = MacPoint::default();
        reading::rates(&now, &now, 16384, &mut same);
        assert_eq!(same, MacPoint::default());
    }

    #[test]
    fn a_machine_inside_the_mac_is_told_by_its_program() {
        let service = "/System/Library/Frameworks/Virtualization.framework/Versions/A/XPCServices\
            /com.apple.Virtualization.VirtualMachine.xpc/Contents/MacOS\
            /com.apple.Virtualization.VirtualMachine";
        for path in [
            service,
            "/opt/homebrew/bin/qemu-system-aarch64",
            "/opt/x/limactl",
        ] {
            assert!(reading::holds_vm(path), "{path}");
        }
        // Docker's helpers run while its machine sleeps.
        for path in [
            "/Applications/Docker.app/Contents/MacOS/com.docker.backend",
            "/bin/zsh",
        ] {
            assert!(!reading::holds_vm(path), "{path}");
        }
    }

    #[test]
    fn swap_and_load_round_half_to_even_as_sysctl_prints_them() {
        // printf("%.2f") prints 0.125, 0.375, 0.625 and 1.125 as 0.12, 0.38, 0.62 and 1.12.
        let base = Reading {
            page: 16384,
            memsize: Some(16 << 30),
            ..Default::default()
        };
        for (fixed, bytes, want) in [
            (256, 1 << 17, 0.12),
            (768, 3 << 17, 0.38),
            (1280, 5 << 17, 0.62),
            (2304, 9 << 17, 1.12),
        ] {
            let r = Reading {
                swap: Some((1 << 30, bytes)),
                load: Some((fixed, 2048)),
                ..base
            };
            let p = reading::point(0., &r, None).unwrap();
            assert_eq!(p.load1, Some(want));
            assert_eq!(p.swap_used, Some((want * 1024. * 1024.) as i64));
        }
    }

    /// The text vm_stat and sysctl print for `r` (system_cmds-1071: `%-35s %16llu.`, `%.2f`).
    fn printed_by_tools(r: &Reading) -> (String, String) {
        let mut vm = format!(
            "Mach Virtual Memory Statistics: (page size of {} bytes)\n",
            r.page
        );
        let counts = [
            ("Pages free:", r.free),
            ("Pages active:", 1),
            ("Pages inactive:", r.inactive),
            ("Pages speculative:", r.speculative),
            ("Pages throttled:", 0),
            ("Pages wired down:", r.wired),
            ("Pages purgeable:", r.purgeable),
            ("\"Translation faults\":", 2),
            ("Pages copy-on-write:", 3),
            ("Pages zero filled:", 4),
            ("Pages reactivated:", 5),
            ("Pages purged:", 6),
            ("File-backed pages:", r.file_backed),
            ("Anonymous pages:", 7),
            ("Pages stored in compressor:", 8),
            ("Pages occupied by compressor:", r.occupied),
            ("Decompressions:", 9),
            ("Compressions:", 10),
            ("Pageins:", 11),
            ("Pageouts:", 12),
            ("Swapins:", 13),
            ("Swapouts:", 14),
        ];
        for (label, n) in counts {
            vm += &format!("{label:<35} {n:>16}.\n");
        }
        let mut sc = String::new();
        for (key, n) in [
            ("hw.memsize", r.memsize),
            ("hw.ncpu", r.ncpu),
            ("kern.memorystatus_vm_pressure_level", r.pressure),
            ("kern.maxprocperuid", r.proc_limit),
            ("vm.compressor.segment.total", r.segments),
            ("vm.compressor.segment.limit", r.segment_limit),
        ] {
            // An unknown name goes to stderr, which the text path did not read.
            if let Some(n) = n {
                sc += &format!("{key}: {n}\n");
            }
        }
        if let Some((total, used)) = r.swap {
            let mib = |bytes: u64| bytes as f64 / (1024.0 * 1024.0);
            sc += &format!(
                "vm.swapusage: total = {:.2}M  used = {:.2}M  free = {:.2}M  (encrypted)\n",
                mib(total),
                mib(used),
                mib(total.saturating_sub(used))
            );
        }
        if let Some((avg, fscale)) = r.load {
            let x = f64::from(avg) / fscale as f64;
            sc += &format!("vm.loadavg: {{ {x:.2} {x:.2} {x:.2} }}\n");
        }
        (vm, sc)
    }

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }

        /// Mostly what a Mac holds, sometimes any count.
        fn pages(&mut self) -> u32 {
            let n = self.next();
            (if n.is_multiple_of(8) { n } else { n >> 44 }) as u32
        }

        /// One in ten absent.
        fn some<T>(&mut self, value: impl FnOnce(&mut Self) -> T) -> Option<T> {
            if self.below(10) == 0 {
                None
            } else {
                Some(value(self))
            }
        }
    }

    #[test]
    fn direct_reading_gives_the_parsed_point_of_what_the_tools_print() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        for _ in 0..4000 {
            let page = [0, 4096, 4096, 16384, 16384, 16384][rng.below(6) as usize];
            let swap_total = match rng.below(16) {
                0 => rng.next(),
                _ => rng.next() >> 28,
            };
            let swap_used = match rng.below(2) {
                0 => rng.below(swap_total / 16384 + 1) * 16384,
                _ => rng.below(swap_total.saturating_add(1)),
            };
            let r = Reading {
                page,
                free: rng.pages(),
                speculative: rng.pages(),
                inactive: rng.pages(),
                file_backed: rng.pages(),
                purgeable: rng.pages(),
                wired: rng.pages(),
                occupied: rng.pages(),
                memsize: rng.some(|r| (r.next() >> 26) as i64),
                pressure: rng.some(|r| r.below(6) as i64),
                ncpu: rng.some(|r| r.below(64) as i64),
                proc_limit: rng.some(|r| r.below(10_000) as i64),
                segments: rng.some(|r| r.below(1 << 20) as i64),
                segment_limit: rng.some(|r| [0, r.below(1 << 20) as i64][r.below(2) as usize]),
                swap: rng.some(|_| (swap_total, swap_used)),
                load: rng.some(|r| {
                    let fscale = [2048, 2048, 1000, 0][r.below(4) as usize];
                    (r.below(1 << 20) as u32, fscale)
                }),
                ..Default::default()
            };
            let (vm, sc) = printed_by_tools(&r);
            let disk = rng.some(|r| (r.next() >> 1) as i64);
            assert_eq!(
                reading::point(5., &r, disk),
                point(5., &vm, &sc, disk),
                "{r:?}\n{vm}{sc}"
            );
        }
    }

    /// The trees of tests/test_measure_linux.py, written by hand after the kernel's documents.
    fn linux_tree(name: &str) -> std::path::PathBuf {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        root.join("../../tests/fixtures/linux").join(name)
    }

    #[test]
    fn linux_files_give_the_values_of_the_reference() {
        let k = 1024;
        assert_eq!(
            super::linux::point(&linux_tree("synthetic_k5_10"), 5.0, u32::MAX),
            LinuxPoint {
                ts: 5.0,
                mem_available: Some(1_123_456 * k),
                mem_total: Some(8_148_960 * k),
                swap_total: Some(2_097_148 * k),
                psi_mem_some: Some(6.2),
                psi_mem_full: Some(0.8),
                psi_cpu_some: Some(12.5),
                oom_kill: Some(3),
                load1: Some(2.85),
                ncpu: Some(2),
                ..LinuxPoint::default()
            }
        );
        // A host's own cgroup root has no limit file; its workers' groups are below it.
        let quiet = super::linux::point(&linux_tree("synthetic_k6_8"), 5.0, u32::MAX);
        assert_eq!(quiet.swap_total, Some(0));
        assert_eq!(quiet.ncpu, Some(4));
        // Inside a container the files show the host, and its limit counts.
        let inside = super::linux::point(&linux_tree("synthetic_container"), 5.0, u32::MAX);
        let group = linux_tree("synthetic_container").join("sys/fs/cgroup/memory.stat");
        let stat = std::fs::read_to_string(group).unwrap();
        let cache: i64 = stat
            .lines()
            .find_map(|line| line.strip_prefix("inactive_file "))
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(
            inside.mem_available,
            Some((4 << 30) - 3_758_096_384 + cache)
        );
        assert_eq!(inside.psi_mem_some, None);
        let nothing = super::linux::point(&linux_tree("none"), 5.0, u32::MAX);
        let only_time = LinuxPoint {
            ts: 5.0,
            ..LinuxPoint::default()
        };
        assert_eq!(nothing, only_time);
    }

    /// A service or a slice with a limit has no namespace of its own: its limit is not at the
    /// root of the mount.
    #[test]
    fn linux_takes_the_smallest_limit_over_the_managers_own_group() {
        let tmp = tempfile::tempdir().unwrap();
        let write = |file: &str, text: &str| {
            let path = tmp.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        let left = || super::linux::point(tmp.path(), 1.0, u32::MAX).mem_available;
        write("proc/meminfo", "MemAvailable: 8388608 kB\n");
        let group = |dir: &str, limit: &str, used: i64, cache: i64| {
            write(&format!("sys/fs/cgroup/{dir}/memory.max"), limit);
            write(
                &format!("sys/fs/cgroup/{dir}/memory.current"),
                &format!("{used}\n"),
            );
            let stat = format!("anon 1\ninactive_file {cache}\n");
            write(&format!("sys/fs/cgroup/{dir}/memory.stat"), &stat);
        };
        group("a.slice", "4294967296\n", 3 << 30, 1 << 29);
        group("a.slice/orch.service", "max\n", 1 << 30, 0);
        group("b.slice", "1000\n", 1000, 0);
        assert_eq!(left(), Some(8 << 30), "no group is known");
        write("proc/self/cgroup", "0::/a.slice/orch.service\n");
        assert_eq!(left(), Some(3 << 29));
        group("a.slice/orch.service", "1073741824\n", 1 << 29, 0);
        assert_eq!(left(), Some(1 << 29));
        // A group outside the namespace has no place under the mount.
        write("proc/self/cgroup", "0::/../b.slice\n");
        assert_eq!(left(), Some(8 << 30));
    }

    #[test]
    fn linux_counts_the_threads_of_the_users_processes() {
        let tmp = tempfile::tempdir().unwrap();
        for (pid, name, threads) in [(7, "sh", 1), (8, "a) (b 1 2", 12)] {
            let dir = tmp.path().join(format!("proc/{pid}"));
            std::fs::create_dir_all(&dir).unwrap();
            let before = "S 1 7 7 0 -1 4194304 1 0 0 0 0 0 0 0 20 0";
            let stat = format!("{pid} ({name}) {before} {threads} 0 100 0 0\n");
            std::fs::write(dir.join("stat"), stat).unwrap();
        }
        std::fs::create_dir(tmp.path().join("proc/sys")).unwrap();
        // SAFETY: getuid has no preconditions.
        let uid = unsafe { libc::getuid() };
        let count = |uid| super::linux::point(tmp.path(), 1.0, uid).user_procs;
        assert_eq!(count(uid), Some(13));
        assert_eq!(count(uid + 1), None);
    }

    #[test]
    fn a_linux_sample_has_the_disk_of_the_home() {
        let live = super::linux::sample().unwrap();
        assert!(live.disk_free.is_some_and(|free| free > 0));
        #[cfg(target_os = "linux")]
        {
            let total = live.mem_total.unwrap();
            let free = live.mem_available.unwrap();
            assert!((1..=total).contains(&free), "{free} of {total}");
            assert!(live.ncpu.unwrap() > 0 && live.user_procs.unwrap() > 0);
            assert!(live.load1.is_some() && live.oom_kill.is_some());
            assert!(matches!(super::local(), Some(super::Point::Linux(_))));
        }
    }

    /// Unlike the tests above, these read the live host: they compare the direct reading with the
    /// tools it replaced, and check that a sample starts no process.
    #[cfg(target_os = "macos")]
    mod live {
        use std::process::Command;
        use std::time::Duration;

        use super::super::reading::{self, Reading};
        use super::super::{host, local, parse};

        /// What the text path asked sysctl for.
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
        /// Pages a count may move while vm_stat starts, reads and exits between two direct reads
        /// (at most 292 in 8 runs on a 16 GiB Mac under memory pressure).
        const PAGES: i64 = 512;
        /// Compressor segments that may be filled or freed meanwhile.
        const SEGMENTS: i64 = 256;
        /// Longer than the kernel's host_statistics rate-limit window (one second).
        const WINDOW: Duration = Duration::from_millis(1100);

        /// A vm_stat label and the same count in the direct reading.
        type Count = (&'static str, fn(&Reading) -> u32);

        fn printed(exe: &str, args: &[&str]) -> String {
            let out = Command::new(exe)
                .args(args)
                .env_clear()
                .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
                .env("LC_ALL", "C")
                .output()
                .unwrap();
            String::from_utf8(out.stdout).unwrap()
        }

        fn sysctl_number(sc: &str, key: &str) -> Option<i64> {
            sc.lines()
                .find_map(|line| line.strip_prefix(key)?.strip_prefix(": "))
                .and_then(|value| value.parse().ok())
        }

        fn vm_stat_number(vm: &str, label: &str) -> i64 {
            vm.lines()
                .find_map(|line| line.strip_prefix(label))
                .and_then(|value| value.trim().strip_suffix('.')?.parse().ok())
                .unwrap_or_else(|| panic!("no {label} in {vm}"))
        }

        fn outside(what: &str, text: i64, [before, after]: [i64; 2], slack: i64) -> Option<String> {
            (text < before.min(after) - slack || text > before.max(after) + slack)
                .then(|| format!("{what} {text}: direct {before} then {after}, slack {slack}"))
        }

        #[test]
        fn direct_reading_agrees_with_vm_stat_and_sysctl() {
            let counts: [Count; 7] = [
                ("Pages free:", |r| r.free),
                ("Pages speculative:", |r| r.speculative),
                ("Pages inactive:", |r| r.inactive),
                ("File-backed pages:", |r| r.file_backed),
                ("Pages purgeable:", |r| r.purgeable),
                ("Pages wired down:", |r| r.wired),
                ("Pages occupied by compressor:", |r| r.occupied),
            ];
            let mut off = Vec::new();
            let mut compared = false;
            // Moving values may jump while the tools run; a wrong mapping fails every try.
            for _ in 0..5 {
                // Start a new window so the direct reads get fresh counters, not the kernel's
                // cached copy (see sys::vm_statistics). Equal counts mean the cache answered.
                std::thread::sleep(WINDOW);
                let before = host::read().expect("direct reading");
                let vm = printed("/usr/bin/vm_stat", &[]);
                let sc = printed("/usr/sbin/sysctl", KEYS);
                let after = host::read().expect("direct reading");
                let page = vm
                    .split_once("page size of ")
                    .and_then(|(_, rest)| rest.split_once(" bytes")?.0.parse().ok());
                for r in [&before, &after] {
                    assert_eq!(Some(r.page), page, "{vm}");
                    for (key, value) in [
                        ("hw.memsize", r.memsize),
                        ("hw.ncpu", r.ncpu),
                        ("kern.maxprocperuid", r.proc_limit),
                        ("vm.compressor.segment.limit", r.segment_limit),
                    ] {
                        assert_eq!(value, sysctl_number(&sc, key), "{key} in {sc}");
                    }
                }
                if counts
                    .iter()
                    .all(|(_, count)| count(&before) == count(&after))
                {
                    continue;
                }
                compared = true;
                off.clear();
                for (label, count) in counts {
                    let direct = [count(&before), count(&after)].map(i64::from);
                    off.extend(outside(label, vm_stat_number(&vm, label), direct, PAGES));
                }
                off.extend(outside(
                    "vm.compressor.segment.total",
                    sysctl_number(&sc, "vm.compressor.segment.total").unwrap(),
                    [&before, &after].map(|r| r.segments.unwrap()),
                    SEGMENTS,
                ));
                let text = parse::point(0., &vm, &sc, None).expect("parsed point");
                let [b, a] = [&before, &after].map(|r| reading::point(0., r, None).unwrap());
                let page = i64::try_from(before.page).unwrap();
                off.extend(outside("h", text.h, [b.h, a.h], PAGES * page));
                let swap = [b.swap_used.unwrap(), a.swap_used.unwrap()];
                off.extend(outside("swap_used", text.swap_used.unwrap(), swap, 0));
                // The load average changes every 5 seconds and pressure rarely: one read sees it.
                if text.load1 != b.load1 && text.load1 != a.load1 {
                    off.push(format!(
                        "load1 {:?}: direct {:?} then {:?}",
                        text.load1, b.load1, a.load1
                    ));
                }
                if text.pressure != b.pressure && text.pressure != a.pressure {
                    off.push(format!(
                        "pressure {}: direct {} then {}",
                        text.pressure, b.pressure, a.pressure
                    ));
                }
                if off.is_empty() {
                    return;
                }
            }
            if !compared {
                // Another process polls host_statistics64 (a monitoring agent, say): the
                // environment, not the mapping. The static values were still checked.
                eprintln!("the kernel cache answered every try: moving values not compared");
                return;
            }
            panic!(
                "direct reading disagrees with vm_stat and sysctl:\n{}",
                off.join("\n")
            );
        }

        #[test]
        fn a_sample_counts_the_users_processes_and_a_second_one_has_rates() {
            let first = host::sample().unwrap();
            // SAFETY: geteuid has no preconditions.
            let uid = unsafe { libc::geteuid() }.to_string();
            let ps = printed("/bin/ps", &["-A", "-o", "uid="]);
            let ps = ps.lines().filter(|line| line.trim() == uid).count();
            let counted = first.user_procs.unwrap();
            // Others start and end meanwhile, on a busy Mac by the dozen.
            assert!((counted - ps as i64).abs() <= 100, "{counted} and {ps}");
            std::thread::sleep(Duration::from_millis(5));
            let second = host::sample().unwrap();
            assert!(second.swapin_bps.is_some_and(|rate| rate >= 0.0));
            assert!(second.vm_running.is_some());
        }

        /// Rerun in a child that may not create processes (`ulimit -u 0`, then exec): if a sample
        /// started one, it would fail there and the sample would be None.
        #[test]
        fn a_sample_starts_no_process() {
            const CHILD: &str = "ORCH_SAMPLE_NO_PROCESSES";
            if std::env::var_os(CHILD).is_some() {
                let err = Command::new("/usr/bin/true").status().unwrap_err();
                assert_eq!(err.raw_os_error(), Some(libc::EAGAIN), "{err}");
                assert!(local().is_some());
                return;
            }
            let test = module_path!().split_once("::").unwrap().1;
            let out = Command::new("/bin/sh")
                .args(["-c", r#"ulimit -S -u 0 && exec "$@""#, "sh"])
                .arg(std::env::current_exe().unwrap())
                .args(["--exact", &format!("{test}::a_sample_starts_no_process")])
                .args(["--nocapture", "--test-threads=1"])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success() && stdout.contains("test result: ok. 1 passed"),
                "{stdout}{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
}
