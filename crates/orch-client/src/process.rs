//! Pinned local process observations. Sample an entire batch so that a nested
//! worker owns its own subtree. No executable names or arguments are used.

use std::collections::{HashMap, HashSet};

pub use platform::Process;

#[cfg(target_os = "macos")]
#[path = "process/macos.rs"]
mod platform;
#[cfg(target_os = "linux")]
#[path = "process/linux.rs"]
mod platform;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TreeMemory {
    /// Sum of physical footprints (macOS) or resident sets (Linux). Shared
    /// pages may contribute to more than one process's OS-reported value.
    pub bytes: u64,
    /// Number of processes charged to this worker, including its root.
    pub processes: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Identity {
    start: u64,
    parent: i32,
    group: i32,
}

// Bound traversal even if a worker forks faster than the observer can walk.
const MAX_PROCESSES: usize = 4096;

/// Direct children only. Callers must pin and revalidate each candidate.
pub(crate) fn child_pids(manager: i32) -> Option<Vec<i32>> {
    if manager <= 0 {
        return None;
    }
    platform::children(manager)
}

impl Process {
    /// Verify the pinned manager child is a new process-group leader.
    #[must_use]
    pub fn is_group_child(&self, manager: i32) -> bool {
        manager > 0
            && self
                .identity()
                .is_some_and(|id| id.parent == manager && id.group == self.pid)
    }
}

/// How a supervisor asks a worker to end. `Interrupt` reaches only the leader,
/// as the reference's first stop step does; the others reach the whole group.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Stop {
    Interrupt,
    Terminate,
    Kill,
}

/// Signal a worker that leads its own process group. The caller must keep the
/// leader unreaped while it calls this, so the id cannot have been reused.
/// Ids that would reach init, this process or its own group are refused.
/// Returns whether the signal was delivered.
#[must_use]
pub fn signal_worker(leader: i32, stop: Stop) -> bool {
    use rustix::process::{Pid, Signal, getpgrp, getpid, kill_process, kill_process_group};
    if leader <= 1 {
        return false;
    }
    let Some(pid) = Pid::from_raw(leader) else {
        return false;
    };
    if pid == getpid() || pid == getpgrp() {
        return false;
    }
    match stop {
        Stop::Interrupt => kill_process(pid, Signal::INT),
        Stop::Terminate => kill_process_group(pid, Signal::TERM),
        Stop::Kill => kill_process_group(pid, Signal::KILL),
    }
    .is_ok()
}

/// Return one result per supplied pin, in input order. Duplicated roots have
/// ambiguous owners. Unknown or changing trees do not yield partial totals.
#[must_use]
pub fn sample_trees(roots: &[&Process]) -> Vec<Option<TreeMemory>> {
    let mut boundaries = HashSet::new();
    let mut duplicates = HashSet::new();
    for root in roots {
        if !boundaries.insert(root.pid) {
            duplicates.insert(root.pid);
        }
    }

    let mut owners = HashMap::new();
    let mut result = vec![None; roots.len()];
    for (index, root) in roots.iter().enumerate() {
        if duplicates.contains(&root.pid) {
            continue;
        }
        let Some((members, total)) = tree(root, &boundaries) else {
            continue;
        };
        result[index] = Some(total);
        for pid in members.into_keys() {
            // A reparenting between workers in the same batch must not
            // charge the same PID twice, even across separate walks.
            if let Some(previous) = owners.insert(pid, index) {
                result[previous] = None;
                result[index] = None;
            }
        }
    }
    result
}

fn tree(root: &Process, boundaries: &HashSet<i32>) -> Option<(HashMap<i32, Identity>, TreeMemory)> {
    let mut members = HashMap::from([(root.pid, root.identity()?)]);
    let mut stack = vec![root.pid];
    while let Some(parent) = stack.pop() {
        for pid in child_pids(parent)? {
            if boundaries.contains(&pid) {
                continue;
            }
            if members.len() >= MAX_PROCESSES || members.contains_key(&pid) {
                return None;
            }
            let id = Process::open(pid)?.identity()?;
            if id.parent != parent || id.start < members[&parent].start {
                return None;
            }
            members.insert(pid, id);
            stack.push(pid);
        }
    }

    // A process may exit, change parent or be replaced between discovery and
    // accounting. Check each edge and birth again and keep no child handles
    // across iterations (a large process tree must not exhaust file handles).
    let mut bytes = 0_u64;
    let mut confirmed = HashSet::from([root.pid]);
    for (&pid, &id) in &members {
        let process = Process::open(pid)?;
        if process.identity()? != id {
            return None;
        }
        bytes = bytes.checked_add(process.bytes()?)?;
        for child in child_pids(pid)? {
            if boundaries.contains(&child) {
                continue;
            }
            // New children, duplicate links and reparented processes all
            // invalidate this worker's observation until the next refresh.
            if members.get(&child)?.parent != pid || !confirmed.insert(child) {
                return None;
            }
        }
    }
    if confirmed.len() != members.len() || root.identity()? != members[&root.pid] {
        return None;
    }
    let processes = members.len();
    Some((members, TreeMemory { bytes, processes }))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod platform {
    pub struct Process {
        pub(super) pid: i32,
    }
    pub(super) fn children(_: i32) -> Option<Vec<i32>> {
        None
    }
    impl Process {
        pub fn open(_: i32) -> Option<Self> {
            None
        }
        pub(super) fn identity(&self) -> Option<super::Identity> {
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

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests;
