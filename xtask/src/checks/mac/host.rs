//! The only system calls used by the opt-in macOS sample.
use std::ffi::{c_char, c_int, c_uint, c_ulong};
use std::io::{ErrorKind, Read};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use super::Tool;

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

pub(super) fn run(tool: Tool) -> Option<String> {
    let (exe, args): (_, &[&str]) = match tool {
        Tool::VmStat => ("/usr/bin/vm_stat", &[]),
        Tool::Sysctl => ("/usr/sbin/sysctl", KEYS),
        Tool::Ps => ("/bin/ps", &["-A", "-o", "pid=,ppid=,uid=,comm="]),
    };
    // A socket pair gives us nonblocking reads and a deadline even if the
    // command produces too much output to fit in one pipe buffer.
    let (reader, writer) = UnixStream::pair().ok()?;
    reader.set_nonblocking(true).ok()?;
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut child = Command::new(exe)
        .args(args)
        .env_clear()
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(OwnedFd::from(writer))
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let output = collect(&mut child, reader, deadline, tool);
    if output.is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
    output
}

fn collect(
    child: &mut Child,
    mut reader: UnixStream,
    deadline: Instant,
    tool: Tool,
) -> Option<String> {
    let mut bytes = Vec::new();
    let mut chunk = [0; 8192];
    while Instant::now() < deadline {
        match reader.read(&mut chunk) {
            Ok(0) => {
                if let Some(status) = child.try_wait().ok()? {
                    // sysctl exits nonzero when only some keys are available.
                    if status.success() || (tool == Tool::Sysctl && status.code().is_some()) {
                        return Some(String::from_utf8_lossy(&bytes).into_owned());
                    }
                    return None;
                }
            }
            Ok(n) if bytes.len() + n <= 4 * 1024 * 1024 => {
                bytes.extend_from_slice(&chunk[..n]);
                continue;
            }
            Err(e) if matches!(e.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock) => {}
            _ => return None,
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    None
}

// Darwin sys/statvfs.h. fsblkcnt_t and fsfilcnt_t are unsigned int on macOS.
#[repr(C)]
#[derive(Default)]
struct StatVfs {
    block_size: c_ulong,
    fragment_size: c_ulong,
    blocks: c_uint,
    blocks_free: c_uint,
    blocks_available: c_uint,
    files: c_uint,
    files_free: c_uint,
    files_available: c_uint,
    fsid: c_ulong,
    flags: c_ulong,
    name_max: c_ulong,
}

// Darwin sys/resource.h rusage_info_v2, grouping unused uint64_t fields.
#[repr(C)]
#[derive(Default)]
struct UsageV2 {
    uuid: [u8; 16],
    user_time_to_resident_size: [u64; 7],
    phys_footprint: u64,
    start_time_to_disk_bytes_written: [u64; 10],
}

// Keep the output buffers in sync with the 64-bit macOS SDK.
const _: () = {
    assert!(size_of::<StatVfs>() == 64);
    assert!(std::mem::offset_of!(StatVfs, blocks_available) == 24);
    assert!(size_of::<UsageV2>() == 160);
    assert!(std::mem::offset_of!(UsageV2, phys_footprint) == 72);
};

unsafe extern "C" {
    fn statvfs(path: *const c_char, stat: *mut StatVfs) -> c_int;
    fn proc_pid_rusage(pid: c_int, flavor: c_int, usage: *mut UsageV2) -> c_int;
}

pub(super) fn disk_free() -> Option<u64> {
    [c"/System/Volumes/Data", c"/"]
        .into_iter()
        .find_map(|path| {
            let mut stat = StatVfs::default();
            // SAFETY: path is NUL terminated and stat is a writable Darwin statvfs.
            if unsafe { statvfs(path.as_ptr(), &mut stat) } != 0 {
                return None;
            }
            u64::from(stat.blocks_available).checked_mul(stat.fragment_size)
        })
}

pub(super) fn footprint(pid: u32) -> Option<u64> {
    const RUSAGE_INFO_V2: c_int = 2;
    let pid = c_int::try_from(pid).ok()?;
    let mut usage = UsageV2::default();
    // SAFETY: the flavor matches the layout and size of this output buffer.
    let status = unsafe { proc_pid_rusage(pid, RUSAGE_INFO_V2, &mut usage) };
    (status == 0).then_some(usage.phys_footprint)
}
