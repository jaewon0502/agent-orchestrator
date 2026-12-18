use super::{Identity, MAX_PROCESSES};
use std::ffi::c_int;

fn usage(pid: i32) -> Option<libc::rusage_info_v0> {
    // SAFETY: rusage_info_v0 contains only integers and a byte array. libproc
    // accepts a caller-owned rusage_info_v0 cast to rusage_info_t* for flavor 0
    // and does not keep any pointer after the call.
    let (result, info) = unsafe {
        let mut info: libc::rusage_info_v0 = std::mem::zeroed();
        let result = libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V0, (&raw mut info).cast());
        (result, info)
    };
    (result == 0 && info.ri_proc_exit_abstime == 0 && info.ri_proc_start_abstime != 0)
        .then_some(info)
}

pub(super) fn children(pid: i32) -> Option<Vec<i32>> {
    let mut ids = vec![0_i32; 16];
    loop {
        let bytes = size_of_val(ids.as_slice()).try_into().ok()?;
        // SAFETY: proc_listchildpids takes a writable buffer sized in bytes
        // and returns a count of pid_t entries. No pointer is retained.
        let n = unsafe { libc::proc_listchildpids(pid, ids.as_mut_ptr().cast(), bytes) };
        let n = usize::try_from(n).ok()?;
        if n < ids.len() {
            ids.truncate(n);
            return Some(ids);
        }
        // A full buffer is indistinguishable from a truncated one.
        if ids.len() >= MAX_PROCESSES {
            return None;
        }
        ids.resize(ids.len() * 2, 0);
    }
}

pub struct Process {
    pub(super) pid: i32,
    start: u64,
}

impl Process {
    pub fn open(pid: i32) -> Option<Self> {
        if pid <= 0 {
            return None;
        }
        Some(Self {
            pid,
            start: usage(pid)?.ri_proc_start_abstime,
        })
    }

    pub(crate) fn started(&self) -> Option<u64> {
        Some(self.start)
    }

    pub(super) fn identity(&self) -> Option<Identity> {
        let size = size_of::<libc::proc_bsdshortinfo>() as c_int;
        // SAFETY: proc_bsdshortinfo contains only integers. Flavor
        // PROC_PIDT_SHORTBSDINFO writes at most size bytes to this aligned
        // local struct. Reject a short result before reading any fields.
        let info = unsafe {
            let mut info: libc::proc_bsdshortinfo = std::mem::zeroed();
            let n = libc::proc_pidinfo(
                self.pid,
                libc::PROC_PIDT_SHORTBSDINFO,
                0,
                (&raw mut info).cast(),
                size,
            );
            if n != size {
                return None;
            }
            info
        };
        if info.pbsi_pid != self.pid as u32
            || info.pbsi_status == libc::SZOMB
            || usage(self.pid)?.ri_proc_start_abstime != self.start
        {
            return None;
        }
        Some(Identity {
            start: self.start,
            parent: info.pbsi_ppid.try_into().ok()?,
            group: info.pbsi_pgid.try_into().ok()?,
        })
    }

    pub fn bytes(&self) -> Option<u64> {
        let current = usage(self.pid)?;
        (current.ri_proc_start_abstime == self.start).then_some(current.ri_phys_footprint)
    }
}

#[test]
fn a_reused_pid_does_not_inherit_the_old_label() {
    let mut process = Process::open(std::process::id() as i32).unwrap();
    process.start = 0;
    assert_eq!(process.bytes(), None);
}
