//! Bind observations only to a live manager. The legacy launcher starts each
//! CLI as a new process group in worktrees/<attempt>. Its status protocol has
//! no PID field. Resolve that relation by directory identity, never by argv.
use super::{Card, ManagerSummary, Status, Worker, bad, blocked, harness, lease, private, valid};
use crate::{
    ClientError,
    process::{self, Process},
};
use orch_contract::{CardState, HoldKind, ids::Kind};
use serde::Deserialize;
use std::{collections::HashSet, os::unix::fs::MetadataExt, path::Path};

type Directory = (u64, u64);

#[cfg(target_os = "macos")]
fn cwd(pid: i32) -> Option<Directory> {
    let mut data = std::mem::MaybeUninit::<libc::proc_vnodepathinfo>::uninit();
    let len = std::mem::size_of_val(&data) as i32;
    // SAFETY: proc_pidinfo writes one proc_vnodepathinfo. Do not read a
    // short result. Only the device and inode of the current directory matter.
    let read = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            data.as_mut_ptr().cast(),
            len,
        )
    };
    if read != len {
        return None;
    }
    // SAFETY: the full record was supplied by the kernel.
    let stat = unsafe { data.assume_init() }.pvi_cdir.vip_vi.vi_stat;
    Some((u64::from(stat.vst_dev), stat.vst_ino))
}

#[cfg(target_os = "linux")]
fn cwd(pid: i32) -> Option<Directory> {
    let meta = std::fs::metadata(format!("/proc/{pid}/cwd")).ok()?;
    Some((meta.dev(), meta.ino()))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn cwd(_: i32) -> Option<Directory> {
    None
}

fn worktree(root: &Path, id: &str) -> Option<Directory> {
    if !valid(id, Kind::Attempt) {
        return None;
    }
    let dir = root.join("worktrees");
    if !private(&dir.symlink_metadata().ok()?, true) {
        return None;
    }
    let m = dir.join(id).symlink_metadata().ok()?;
    (m.is_dir() && m.uid() == rustix::process::getuid().as_raw()).then(|| (m.dev(), m.ino()))
}

pub(super) enum Source {
    Registered,
    Persisted(i64),
    P0Store(Option<i64>),
    Manager,
}

pub(super) struct Target {
    index: usize,
    pub(super) card: String,
    pub(super) id: String,
    pub(super) harness: String,
    source: Source,
}

impl Target {
    pub(super) fn new(index: usize, card: &str, id: &str, harness: &str, source: Source) -> Self {
        Self {
            index,
            card: card.into(),
            id: id.into(),
            harness: harness.into(),
            source,
        }
    }
}

#[derive(Deserialize)]
struct Deadline {
    version: u8,
    wrapper_pid: i32,
    child_pid: i32,
    reason: String,
    child_exit: Option<i32>,
    signal: Option<i32>,
}

// The P0 supervisor publishes this before the first worker token. It is
// never a PID authority on its own: check the locked manager, group, cwd,
// and actual parentage as well. Read no login, command or model output.
fn wrapper(root: &Path, id: &str) -> Option<i32> {
    use std::{fs::OpenOptions, io::Read, os::unix::fs::OpenOptionsExt};
    if !valid(id, Kind::Attempt) {
        return None;
    }
    let mut dir = root.join("attempts");
    if !private(&dir.symlink_metadata().ok()?, true) {
        return None;
    }
    dir.push(id);
    if !private(&dir.symlink_metadata().ok()?, true) {
        return None;
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join("selfdeadline.json"))
        .ok()?;
    let meta = file.metadata().ok()?;
    if !private(&meta, false) || meta.len() > 4096 {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(4097).read_to_end(&mut bytes).ok()?;
    if bytes.len() > 4096 {
        return None;
    }
    let d: Deadline = serde_json::from_slice(&bytes).ok()?;
    (d.version == 1
        && d.reason == "running"
        && d.child_exit.is_none()
        && d.signal.is_none()
        && d.wrapper_pid > 1
        && d.child_pid > 1
        && process::child_pids(d.wrapper_pid)?.contains(&d.child_pid))
    .then_some(d.wrapper_pid)
}

/// Detect the P0 protocol only before contacting a socket, using a live
/// supervisor in this installation. Idle installations can opt in explicitly.
#[must_use]
pub fn has_p0_worker(root: &Path) -> bool {
    fn detect(root: &Path) -> Option<bool> {
        if !private(&root.symlink_metadata().ok()?, true) {
            return None;
        }
        let owner = i32::try_from(lease::manager(root)?).ok()?;
        let trees = root.join("worktrees");
        if !private(&trees.symlink_metadata().ok()?, true) {
            return None;
        }
        Some(trees.read_dir().ok()?.take(256).flatten().any(|e| {
            let name = e.file_name();
            let Some(id) = name.to_str() else {
                return false;
            };
            wrapper(root, id)
                .and_then(|pid| Leader::open(pid, owner))
                .is_some_and(|p| p.live(owner, root, id))
        }))
    }
    detect(root) == Some(true)
}

struct Leader {
    process: Process,
    pid: i32,
    dir: Directory,
}

// The managed launcher knows the exact PID at spawn. Verify it against the
// same OS evidence as a P0 supervisor before publishing a registration.
pub(super) fn launched_worker(root: &Path, id: &str, pid: i32) -> Option<Process> {
    let manager = std::process::id().try_into().ok()?;
    let leader = Leader::open(pid, manager)?;
    leader.live(manager, root, id).then_some(leader.process)
}

impl Leader {
    fn open(pid: i32, manager: i32) -> Option<Self> {
        let process = Process::open(pid)?;
        if !process.is_group_child(manager) {
            return None;
        }
        let dir = cwd(pid)?;
        Some(Self { process, pid, dir })
    }
    fn live(&self, manager: i32, root: &Path, id: &str) -> bool {
        worktree(root, id) == Some(self.dir)
            && cwd(self.pid) == Some(self.dir)
            && self.process.is_group_child(manager)
    }
}

enum Evidence {
    Launcher(lease::Pin),
    Group(Leader),
}

impl Evidence {
    fn process(&self) -> &Process {
        match self {
            Self::Launcher(pin) => &pin.process,
            Self::Group(leader) => &leader.process,
        }
    }
}

/// Batch all roots. No measured PID is charged to two workers, including
/// agents that start their own child agents. An ambiguous join has no value.
pub(super) fn measure(root: &Path, targets: &[Target]) -> Vec<(usize, u64)> {
    if targets.is_empty() {
        return vec![];
    }
    let Some(manager) = lease::manager(root)
        .and_then(|m| i32::try_from(m).ok())
        .filter(|&m| m > 0)
    else {
        return vec![];
    };
    let mut pins = Vec::new();
    let mut used = HashSet::new();
    for t in targets {
        let proof = match t.source {
            Source::Registered => {
                lease::pin(root, &t.card, &t.id, &t.harness).map(Evidence::Launcher)
            }
            Source::Persisted(pgid) => i32::try_from(pgid)
                .ok()
                .filter(|&p| p > 1)
                .and_then(|pid| Leader::open(pid, manager))
                .filter(|g| worktree(root, &t.id) == Some(g.dir))
                .map(Evidence::Group),
            Source::Manager | Source::P0Store(_) => wrapper(root, &t.id)
                .filter(|pid| match t.source {
                    Source::P0Store(group) => group == Some(i64::from(*pid)),
                    _ => true,
                })
                .and_then(|pid| Leader::open(pid, manager))
                .filter(|g| worktree(root, &t.id) == Some(g.dir))
                .map(Evidence::Group),
        };
        if let Some(pin) = proof {
            if !used.insert(&t.id) {
                return vec![];
            }
            pins.push((t, pin));
        }
    }
    let roots: Vec<_> = pins.iter().map(|(_, proof)| proof.process()).collect();
    let samples = process::sample_trees(&roots);
    if lease::manager(root) != Some(manager as u32) {
        return vec![];
    }
    pins.iter()
        .zip(samples)
        .filter_map(|((t, proof), sum)| {
            let bytes = sum?.bytes;
            let live = match proof {
                Evidence::Launcher(pin) => pin.live(root),
                Evidence::Group(group) => {
                    group.live(manager, root, &t.id)
                        && (!matches!(t.source, Source::Manager | Source::P0Store(_))
                            || wrapper(root, &t.id) == Some(group.pid))
                }
            };
            live.then_some((t.index, bytes))
        })
        .collect()
}

// Only decode fields used for the board. In particular, do not echo text,
// model names, paths or arbitrary command output supplied by a manager.
#[derive(Deserialize)]
struct Reply {
    view: View,
}
#[derive(Deserialize)]
struct View {
    now: f64,
    merged: i64,
    judging: i64,
    merge_queue: i64,
    attempts: Vec<Attempt>,
    decisions: Vec<Decision>,
    places: Vec<Place>,
    stops: Vec<Stop>,
    paused: bool,
    #[serde(default)]
    agy_login_needed: bool,
}
#[derive(Deserialize)]
struct Attempt {
    attempt_id: String,
    card_id: String,
    card_state: CardState,
    role: String,
    offering_id: String,
    host_id: String,
    started_at: f64,
}
#[derive(Deserialize)]
struct Decision {
    kind: String,
    target_id: String,
    reason: Option<String>,
    hold_kind: Option<HoldKind>,
}
#[derive(Deserialize)]
struct Place {
    host_id: String,
    pressure: Option<String>,
    blocked_reasons_ko: Vec<serde::de::IgnoredAny>,
}
#[derive(Deserialize)]
struct Stop {
    scope: String,
    target: Option<String>,
}

/// A separate, explicitly selected protocol for the existing concurrent
/// manager. A refused request cannot be replaced by a store read. Only the
/// manager's active worker rows and decisions are available over this socket.
pub fn read_p0(root: &Path, socket: &Path) -> Result<Status, ClientError> {
    let meta = root.symlink_metadata().map_err(|_| bad())?;
    if !private(&meta, true) || socket != root.join("sockets/human/orch.sock") {
        return Err(bad());
    }
    let owner = lease::manager(root).ok_or_else(super::missing)?;
    let Reply { view } = crate::socket::read_p0_status(socket)?;
    let status = project(root, (meta.dev(), meta.ino()), view)?;
    if lease::manager(root) != Some(owner) {
        return Err(bad());
    }
    let after = root.symlink_metadata().map_err(|_| bad())?;
    if !private(&after, true) || status.installation != (after.dev(), after.ino()) {
        return Err(bad());
    }
    Ok(status)
}

fn project(root: &Path, installation: Directory, view: View) -> Result<Status, ClientError> {
    if view.merged < 0 || view.judging < 0 || view.merge_queue < 0 || !view.now.is_finite() {
        return Err(bad());
    }
    let mut cards = Vec::new();
    let mut targets = Vec::new();
    let mut seen = HashSet::new();
    let mut reported = HashSet::new();
    let mut attempts = HashSet::new();
    for a in view.attempts {
        if !valid(&a.card_id, Kind::Card)
            || !valid(&a.attempt_id, Kind::Attempt)
            || !attempts.insert(a.attempt_id.clone())
            || !reported.insert(a.card_id.clone())
        {
            return Err(bad());
        }
        if a.card_state != CardState::Running || !matches!(a.host_id.as_str(), "mac" | "local") {
            continue;
        }
        seen.insert(a.card_id.clone());
        let vendor = harness(&a.offering_id);
        if let Some(h) = vendor {
            targets.push(Target::new(
                cards.len(),
                &a.card_id,
                &a.attempt_id,
                h,
                Source::Manager,
            ));
        }
        let role = match a.role.as_str() {
            "plan" | "test" | "build" | "chore" | "verify" => a.role,
            _ => String::new(),
        };
        cards.push(Card {
            id: a.card_id,
            goal: String::new(),
            repo: String::new(),
            title: role.clone(),
            kind: role,
            state: CardState::Running,
            hold: None,
            blocked: None,
            harness: vendor.map(str::to_owned),
            worker: Some(Worker {
                attempt: a.attempt_id,
                seconds: (view.now - a.started_at).max(0.) as u64,
                bytes: None,
            }),
        });
    }
    let mut lineages = HashSet::new();
    for d in view.decisions {
        let state = match d.kind.as_str() {
            "card_held" => CardState::Held,
            "judge_waiting" => CardState::Judging,
            "lineage_held" if valid(&d.target_id, Kind::Lineage) => {
                lineages.insert(d.target_id);
                continue;
            }
            _ => continue,
        };
        if !valid(&d.target_id, Kind::Card) {
            return Err(bad());
        }
        if !seen.insert(d.target_id.clone()) {
            continue;
        }
        cards.push(Card {
            id: d.target_id,
            goal: String::new(),
            repo: String::new(),
            title: String::new(),
            kind: String::new(),
            state,
            hold: d.hold_kind,
            blocked: blocked(d.reason.as_deref()),
            harness: None,
            worker: None,
        });
    }
    let mut offers = HashSet::new();
    let mut vendors = HashSet::new();
    let mut stopped = false;
    for stop in view.stops {
        match (stop.scope.as_str(), stop.target) {
            ("all", _) => stopped = true,
            ("offering", Some(id)) => {
                offers.insert(id);
            }
            ("vendor", Some(id)) => {
                vendors.insert(id);
            }
            ("card", Some(id)) if valid(&id, Kind::Card) && seen.insert(id.clone()) => {
                cards.push(Card {
                    id,
                    goal: String::new(),
                    repo: String::new(),
                    title: String::new(),
                    kind: String::new(),
                    state: CardState::Stopped,
                    hold: None,
                    blocked: None,
                    harness: None,
                    worker: None,
                });
            }
            _ => {}
        }
    }
    for (idx, bytes) in measure(root, &targets) {
        if let Some(w) = &mut cards[idx].worker {
            w.bytes = Some(bytes);
        }
    }
    Ok(Status {
        installation,
        cards,
        paused: view.paused,
        stopped_vendors: vendors.len(),
        stopped_offerings: offers.len(),
        stopped,
        last_denial: None,
        p0: Some(ManagerSummary {
            merged: view.merged,
            judging: view.judging,
            queued: view.merge_queue,
            held_lineages: lineages.len(),
            agy_login: view.agy_login_needed,
            host_pressure: view.places.iter().any(|p| {
                matches!(p.host_id.as_str(), "mac" | "local")
                    && (!p.blocked_reasons_ko.is_empty()
                        || matches!(p.pressure.as_deref(), Some("critical" | "warn")))
            }),
        }),
    })
}
