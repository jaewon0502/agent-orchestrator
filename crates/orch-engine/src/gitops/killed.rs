//! Who ended a git that a signal ended. Every git runs in a session of its own and its runner
//! notes its own kill as a timeout, so any other such end needs the name of its sender.

/// What the system says of the end of our own child `pid`, which ended and is not reaped yet:
/// on macOS `name[pid]` of the process that sent the signal, or the numbers and the words of a
/// reason (memory, a code signature, a system library that gave up). `None` when it says
/// nothing: a child that ended by itself has no sender, and Linux does not tell.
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
    /// The namespace of a plain signal, as `proc_pidinfo` gives it for a `kill`. The others are
    /// in `bsd/sys/reason.h` of Apple's xnu: 1 is memory, 3 a code signature, 19 Foundation.
    const SIGNAL: u32 = 2;
    /// `OS_REASON_BUFFER_MAX_SIZE` there. The kernel tells nothing to a buffer that is too small.
    const MOST: usize = 5120;
    /// `KCDATA_TYPE_PID` and `KCDATA_TYPE_PROCNAME` of `kern/kcdata.h`: the sender.
    const PID: u32 = 0x36;
    const PROCNAME: u32 = 0x37;
    /// `EXIT_REASON_USER_DESC`: what the program that gave the reason wrote with it.
    const WORDS: u32 = 0x1002;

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
        let mut data = [0_u8; MOST];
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
        let data = data.get(..reason.size as usize)?;
        let (namespace, code, flags) = (reason.namespace, reason.code, reason.flags);
        if namespace == SIGNAL {
            return sender(data);
        }
        let words = item(data, WORDS).map(|words| plain(words, |b| b == b' '));
        let words = words.map_or_else(String::new, |words| format!(": {words}"));
        Some(format!(
            "macOS (reason {namespace}, code {code}, flags {flags:#x}{words})"
        ))
    }

    pub(super) fn sender(data: &[u8]) -> Option<String> {
        let pid = i32::from_ne_bytes(*item(data, PID)?.first_chunk()?);
        let name = item(data, PROCNAME).map(|name| plain(name, |_| false));
        Some(format!("{}[{pid}]", name.unwrap_or_default()))
    }

    /// The item of this kind in a `kcdata` buffer: each has a type, a size, flags and `size`
    /// bytes.
    fn item(mut data: &[u8], wanted: u32) -> Option<&[u8]> {
        while let Some((head, rest)) = data.split_first_chunk::<16>() {
            let word = |at: usize| head[at..at + 4].try_into().map(u32::from_ne_bytes);
            let (kind, size) = (word(0).ok()?, word(4).ok()? as usize);
            let item = rest.get(..size)?;
            if kind == wanted {
                return Some(item);
            }
            data = &rest[size..];
        }
        None
    }

    /// The printed letters of a C string, and what else is `kept`.
    fn plain(text: &[u8], kept: fn(u8) -> bool) -> String {
        let text = text.split(|&b| b == 0).next().unwrap_or_default();
        let plain = text.iter().filter(|&&b| b.is_ascii_graphic() || kept(b));
        plain.map(|&b| char::from(b)).collect()
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::{by, macos::sender};
    use std::{ffi::CStr, process::Command};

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

    /// A system library ends a program in this way, with words that say why (seen in CI with
    /// reason 19 on 2027-01-01, when the numbers alone were kept).
    #[test]
    fn the_words_of_a_reason_are_kept() {
        type Terminate =
            unsafe extern "C" fn(libc::c_int, u32, u64, *const libc::c_char, u64) -> libc::c_int;
        let name: &CStr = c"terminate_with_reason";
        // SAFETY: looks a name up among the libraries of this process.
        let found = unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) };
        assert!(!found.is_null());
        // SAFETY: `bsd/sys/reason.h` declares it with these arguments.
        let terminate: Terminate = unsafe { std::mem::transmute(found) };
        let mut child = Command::new("/bin/sleep").arg("60").spawn().unwrap();
        let pid = child.id();
        let words = c"gave up\x1b on its own\n";
        // SAFETY: our own child, which is not reaped yet, and a C string that outlives the call.
        let sent = unsafe { terminate(pid.cast_signed(), 19, 1, words.as_ptr(), 0) };
        assert_eq!(sent, 0);
        // SAFETY: an all-zero siginfo_t is valid input, and WNOWAIT leaves the child to `wait`.
        let waited = unsafe {
            let mut info = std::mem::zeroed();
            libc::waitid(
                libc::P_PID,
                pid,
                &raw mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        assert_eq!(waited, 0);
        let said = by(pid).unwrap();
        child.wait().unwrap();
        assert!(
            said.starts_with("macOS (reason 19, code 1, flags 0x"),
            "{said}"
        );
        assert!(said.ends_with(": gave up on its own)"), "{said}");
    }
}
