//! Who ended a git that a signal ended. Every git runs in a session of its own and its runner
//! notes its own kill as a timeout, so any other such end needs the name of its sender.

/// What the system says of the end of our own child `pid`, which ended and is not reaped yet:
/// on macOS `name[pid]` of the process that sent the signal, or the numbers macOS gives for its
/// own reason (memory, a code signature). `None` when it says nothing: a child that ended by
/// itself has no sender, and Linux does not tell.
pub(super) fn by(pid: u32) -> Option<String> {
    #[cfg(target_os = "macos")]
    return macos::by(pid);
    #[cfg(not(target_os = "macos"))]
    {
        let _ = pid;
        None
    }
}

#[cfg(target_os = "macos")]
mod macos {
    /// `PROC_PIDEXITREASONINFO`. The SDK's `sys/proc_info.h` has its struct but not the number:
    /// where the kernel refuses it, nothing is told.
    const EXIT_REASON: libc::c_int = 24;
    /// The namespace of a plain signal, as `proc_pidinfo` gives it for a `kill`.
    const SIGNAL: u32 = 2;
    /// `KCDATA_TYPE_PID` and `KCDATA_TYPE_PROCNAME` of `kern/kcdata.h`: the sender.
    const PID: u32 = 0x36;
    const PROCNAME: u32 = 0x37;

    /// `struct proc_exitreasoninfo` of `sys/proc_info.h`.
    #[repr(C, packed)]
    struct ExitReason {
        namespace: u32,
        code: u64,
        flags: u64,
        size: u32,
        buffer: u64,
    }

    pub(super) fn by(pid: u32) -> Option<String> {
        let mut data = [0_u8; 4096];
        let mut reason = ExitReason {
            namespace: 0,
            code: 0,
            flags: 0,
            size: data.len() as u32,
            buffer: data.as_mut_ptr() as u64,
        };
        let size = size_of::<ExitReason>() as libc::c_int;
        // SAFETY: the kernel writes at most `size` bytes to `reason`, and at most
        // `reason.size` bytes to `data`. Both outlive the call.
        let read = unsafe {
            libc::proc_pidinfo(
                libc::pid_t::try_from(pid).ok()?,
                EXIT_REASON,
                0,
                (&raw mut reason).cast(),
                size,
            )
        };
        if read != size {
            return None;
        }
        let (namespace, code) = (reason.namespace, reason.code);
        if namespace != SIGNAL {
            return Some(format!("macOS (reason {namespace}, code {code})"));
        }
        sender(data.get(..reason.size as usize)?)
    }

    /// The sender in a `kcdata` buffer: items of a type, a size, flags and `size` bytes.
    pub(super) fn sender(mut data: &[u8]) -> Option<String> {
        let (mut pid, mut name) = (None, String::new());
        while let Some((head, rest)) = data.split_first_chunk::<16>() {
            let word = |at: usize| head[at..at + 4].try_into().map(u32::from_ne_bytes);
            let (kind, size) = (word(0).ok()?, word(4).ok()? as usize);
            let Some(item) = rest.get(..size) else { break };
            match kind {
                PID => pid = item.first_chunk().map(|b| i32::from_ne_bytes(*b)),
                PROCNAME => {
                    let text = item.split(|&b| b == 0).next().unwrap_or_default();
                    let plain = text.iter().filter(|b| b.is_ascii_graphic());
                    name = plain.map(|&b| char::from(b)).collect();
                }
                _ => {}
            }
            data = &rest[size..];
        }
        Some(format!("{name}[{}]", pid?))
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::macos::sender;

    fn item(kind: u32, data: &[u8]) -> Vec<u8> {
        let mut out = kind.to_ne_bytes().to_vec();
        out.extend((data.len() as u32).to_ne_bytes());
        out.extend([0; 8]);
        out.extend(data);
        out
    }

    #[test]
    fn a_sender_is_read_from_whole_items_alone() {
        let pid = item(0x36, &[&4242_i32.to_ne_bytes()[..], &[0; 12]].concat());
        // What lies behind the end of the name is left from before.
        let name = item(0x37, b"my\x1b[31m tool\0junk");
        let both = [item(0x53A2_0900, &[]), pid.clone(), name].concat();
        assert_eq!(sender(&both).unwrap(), "my[31mtool[4242]");
        assert_eq!(sender(&both[..both.len() - 1]).unwrap(), "[4242]");
        assert_eq!(sender(&pid[..20]), None);
        assert_eq!(sender(&[]), None);
    }
}
