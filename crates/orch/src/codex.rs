//! R1 binding for a single configured ChatGPT offering (§6.3, §17.6).
//! No executable discovery or login selection from worker input.

use std::collections::BTreeMap;
use std::fs::{File, TryLockError};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use orch_adapter_codex::{
    Cancel, CodexAdapter, Failure as Refusal, LaunchSpec, Limit, LiveTurn, LoginLease, PlanTurn,
    Report, Role, RunFailure, Stop as CodexStop, UntrustedText, Usage as Counts,
};
use orch_engine::manager::cli::{
    Adapter, Failure, Request, Response, Usage, Workspace, workspace_for,
};
use orch_engine::manager::live::Output;
use orch_engine::manager::pinned;
use orch_engine::manager::ports::WorkerFailure;
use orch_engine::router::Offering;

use crate::workers::group::{Entered, Group};
use WorkerFailure::{Drift, LoginRequired, Timeout, Transient};

/// The trusted manager selects the pinned executable and provisions these seats
/// for the same account. Neither paths nor responses belong in diagnostics.
pub struct Codex {
    offering: Offering,
    executable: PathBuf,
    /// Keeps the manager's copy `executable` in its place (§4.7).
    _copy: File,
    revision: Revision,
    seats: Vec<Seat>,
    reservation: Mutex<Option<(usize, LoginLease)>>,
    monitor: Option<(PathBuf, String)>,
    group: Option<Arc<Group>>,
}

struct Seat {
    path: PathBuf,
    identity: (u64, u64),
}

// Extend the adapter's executable revision check across turns.
type Revision = (u64, u64, u64, i64, i64);

fn revision(path: &Path) -> Result<Revision, WorkerFailure> {
    let m = path.symlink_metadata().map_err(|_| Drift)?;
    if !m.is_file() || m.mode() & 0o111 == 0 {
        return Err(Drift);
    }
    Ok((m.dev(), m.ino(), m.len(), m.mtime(), m.mtime_nsec()))
}

// The adapter checks ownership under its directory lease. A successful
// turn may change the directory's contents and mtime.
fn seat_identity(path: &Path) -> Result<(u64, u64), WorkerFailure> {
    let m = path.symlink_metadata().map_err(|_| LoginRequired)?;
    if !m.is_dir() || m.mode() & 0o077 != 0 {
        return Err(LoginRequired);
    }
    Ok((m.dev(), m.ino()))
}

/// The homes that the free login check found logged out, each with its login file at that time.
/// A binding lives for one turn, and the next one must not take such a home for a free seat.
static LOGGED_OUT: Mutex<BTreeMap<PathBuf, LoginFile>> = Mutex::new(BTreeMap::new());

/// What changes when a person logs in to a home; its contents belong to the CLI.
type LoginFile = Option<(u64, u64, i64, i64)>;

fn login_file(home: &Path) -> LoginFile {
    let m = home.join("auth.json").symlink_metadata().ok()?;
    Some((m.ino(), m.len(), m.mtime(), m.mtime_nsec()))
}

fn known_logged_out(home: &Path) -> bool {
    let known = LOGGED_OUT.lock().unwrap_or_else(PoisonError::into_inner);
    known
        .get(home)
        .is_some_and(|then| *then == login_file(home))
}

fn overlaps(left: &Path, right: &Path) -> bool {
    left.starts_with(right) || right.starts_with(left)
}

impl Codex {
    /// Bind one trusted offering. Supply all private login directories for this
    /// account, in preference order. No process is launched during registration.
    pub fn new(
        executable: &Path,
        offering: &Offering,
        homes: &[PathBuf],
    ) -> Result<Self, WorkerFailure> {
        if !executable.is_absolute()
            || executable.is_symlink()
            || offering.route.trim().is_empty()
            || offering.limit_owner.trim().is_empty()
            || offering.id
                != Offering::make_id(
                    &offering.harness,
                    &offering.route,
                    &offering.model_alias,
                    offering.effort.as_deref(),
                )
        {
            return Err(Drift);
        }
        if homes.is_empty() {
            return Err(LoginRequired);
        }
        let executable = executable.canonicalize().map_err(|_| Drift)?;
        let revision = revision(&executable)?;
        let mut seats: Vec<Seat> = Vec::new();
        for home in homes {
            // Inspect the leaf before resolving it. A symlink must not become a
            // valid seat merely because its target is private.
            let home: PathBuf = home.components().collect();
            if !home.is_absolute() || home.is_symlink() {
                return Err(LoginRequired);
            }
            let path = home.canonicalize().map_err(|_| LoginRequired)?;
            let identity = seat_identity(&path)?;
            if executable.starts_with(&path)
                || seats
                    .iter()
                    .any(|s| s.identity == identity || overlaps(&s.path, &path))
            {
                return Err(LoginRequired);
            }
            seats.push(Seat { path, identity });
        }
        workspace_for(&CodexAdapter, offering, Vec::new())?;
        Ok(Self {
            offering: offering.clone(),
            _copy: pinned::hold(&executable)?,
            executable,
            revision,
            seats,
            reservation: Mutex::new(None),
            monitor: None,
            group: None,
        })
    }

    /// Bind only manager-owned state and the explicitly dispatched card.
    /// Observability is optional and cannot select a different seat or turn.
    #[must_use]
    pub fn with_monitor(mut self, root: &Path, card: &str) -> Self {
        self.monitor = Some((root.to_owned(), card.to_owned()));
        self
    }

    /// Record each launched turn's process group so the supervisor can end it.
    #[must_use]
    pub fn with_group(mut self, group: Arc<Group>) -> Self {
        self.group = Some(group);
        self
    }

    fn check(&self, offering: &Offering) -> Result<(), WorkerFailure> {
        if offering != &self.offering {
            return Err(Transient);
        }
        if revision(&self.executable)? != self.revision {
            return Err(Drift);
        }
        for seat in &self.seats {
            if seat_identity(&seat.path)? != seat.identity {
                return Err(LoginRequired);
            }
        }
        Ok(())
    }

    /// Reserve one home for the next worker or verifier. A busy account
    /// defers admission, and a home known to be logged out does not count as free, unless they
    /// all are: then the turn has to tell. Dropping the binding cancels an unused reservation.
    pub fn try_reserve_home(mut self) -> Result<Option<Self>, WorkerFailure> {
        self.check(&self.offering)?;
        let reservation = self.reservation.get_mut().map_err(|_| Transient)?;
        if reservation.is_some() {
            return Ok(Some(self));
        }
        let logged_out: Vec<_> = self
            .seats
            .iter()
            .map(|s| known_logged_out(&s.path))
            .collect();
        let none_left = logged_out.iter().all(|out| *out);
        for (index, seat) in self.seats.iter().enumerate() {
            if logged_out[index] && !none_left {
                continue;
            }
            match LoginLease::try_reserve(&seat.path, seat.identity) {
                Ok(lease) => {
                    *reservation = Some((index, lease));
                    return Ok(Some(self));
                }
                Err(Refusal::HomeBusy) => continue,
                Err(_) => return Err(LoginRequired),
            }
        }
        Ok(None)
    }

    // The verifier invokes through a shared reference. Take ownership before
    // validation so every exit releases the lease, even if the binding survives.
    fn take_reservation(&self) -> Result<Option<(usize, LoginLease)>, WorkerFailure> {
        Ok(self.reservation.lock().map_err(|_| Transient)?.take())
    }

    /// An availability probe only. To claim a seat use try_reserve_home.
    pub fn has_free_home(&self) -> Result<bool, WorkerFailure> {
        self.check(&self.offering)?;
        for seat in &self.seats {
            let dir = File::open(&seat.path).map_err(|_| LoginRequired)?;
            let meta = dir.metadata().map_err(|_| LoginRequired)?;
            if (meta.dev(), meta.ino()) != seat.identity {
                return Err(LoginRequired);
            }
            match dir.try_lock() {
                Ok(()) => {
                    let current = seat_identity(&seat.path);
                    dir.unlock().map_err(|_| Transient)?;
                    if current? != seat.identity {
                        return Err(LoginRequired);
                    }
                    return Ok(true);
                }
                Err(TryLockError::WouldBlock) => continue,
                Err(TryLockError::Error(_)) => return Err(LoginRequired),
            }
        }
        Ok(false)
    }

    fn control(&self) -> (Cancel, CodexStop) {
        match &self.group {
            Some(group) => (group.cancel_handle(), group.stop_policy()),
            None => (Cancel::new(), CodexStop::default()),
        }
    }

    /// Register the group of a turn that began. The leader leads its own group
    /// (process_group(0)), so its pid is the group id, and the guard drops before it is reaped.
    /// The adapter owns cancellation. Only the spawn after the login checks counts as
    /// initialization for admission.
    fn enter(&self, pid: u32) -> Option<Entered> {
        let group = self.group.as_ref()?;
        let entered = group.enter_controlled(pid)?;
        group.mark_initialized();
        Some(entered)
    }

    fn invoke_role(&self, req: Request<'_>, role: Role) -> Result<Response, Failure> {
        let start = Instant::now();
        let (cancel, stop) = self.control();
        self.run(
            req,
            role,
            || start.elapsed(),
            |spec, lease, prompt, remaining, began| {
                // Only a worker's lines go to its card. They are untrusted: `PeekStore`
                // redacts and cleans them before a screen reads them.
                let heard = &mut |line: &str, events| {
                    if let (Some(group), Role::WorkspaceWrite) = (&self.group, role) {
                        group.hear(Output::now(line, events));
                    }
                };
                let turn = LiveTurn { prompt, heard };
                spec.run_reserved_live(lease, turn, remaining, &cancel, stop, |pid| {
                    *began = true;
                    let entered = self.enter(pid);
                    let observed = match role {
                        Role::ReadOnly => None,
                        Role::WorkspaceWrite => self.monitor.as_ref().and_then(|(root, card)| {
                            orch_client::local::observe_worker(root, card, spec.workdir, pid)
                        }),
                    };
                    (observed, entered)
                })
                .inspect(|report| self.tell_limits(role, &report.limits))
                .inspect_err(|failure| self.tell_limits(role, &failure.limits))
                .map(answered)
            },
        )
    }

    /// Codex tells the account's limits once, with the turn's end (§27.3).
    fn tell_limits(&self, role: Role, limits: &[Limit]) {
        if let Some(group) = &self.group
            && matches!(role, Role::WorkspaceWrite)
            && !limits.is_empty()
        {
            group.outbox().put(limits_heard(limits));
        }
    }

    /// One turn in the reserved home, else in the first free one. A home that is busy or that
    /// the free login check finds logged out leaves it to the next. `launch` tells through its
    /// last argument that the turn itself began.
    fn run(
        &self,
        req: Request<'_>,
        role: Role,
        mut elapsed: impl FnMut() -> Duration,
        mut launch: impl FnMut(
            LaunchSpec<'_>,
            LoginLease,
            &str,
            Duration,
            &mut bool,
        ) -> Result<Report, RunFailure>,
    ) -> Result<Response, Failure> {
        let mut reservation = self.take_reservation().map_err(Failure::Infra)?;
        let selected = reservation.as_ref().map(|(index, _)| *index);
        // The effort ladder can change the selected effort without changing
        // the configured offering or its quota owner.
        let effort = req.effort.ok_or(Failure::Infra(Drift))?;
        let workdir = req
            .workdir
            .canonicalize()
            .map_err(|_| Failure::Infra(Drift))?;
        if !req.workdir.is_absolute()
            || self.executable.starts_with(&workdir)
            || self.seats.iter().any(|s| overlaps(&workdir, &s.path))
        {
            return Err(Failure::Infra(Drift));
        }
        let others = (0..self.seats.len()).filter(|i| Some(*i) != selected);
        let mut logged_out = 0;
        for seat in selected.into_iter().chain(others).map(|i| &self.seats[i]) {
            self.check(req.offering).map_err(Failure::Infra)?;
            let lease = match reservation.take() {
                Some((_, lease)) => Ok(lease),
                None => LoginLease::try_reserve(&seat.path, seat.identity),
            };
            let remaining = req.timeout.saturating_sub(elapsed());
            if remaining.is_zero() {
                return Err(Failure::Infra(Timeout));
            }
            let spec = LaunchSpec {
                executable: &self.executable,
                workdir: &workdir,
                login_home: &seat.path,
                role,
                model: &self.offering.model,
                effort,
            };
            let mut began = false;
            let login = login_file(&seat.path);
            match lease
                .map_err(RunFailure::from)
                .and_then(|lease| launch(spec, lease, req.prompt, remaining, &mut began))
            {
                Ok(report) => return response(report),
                // Never replay a turn on another seat after an execution failure.
                Err(e) if !began && e.reason == Refusal::HomeBusy => {}
                Err(e) if !began && e.reason == Refusal::LoginRequired => {
                    logged_out += 1;
                    LOGGED_OUT
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .insert(seat.path.clone(), login);
                }
                Err(e) => return Err(refused(e)),
            }
        }
        // A busy home may still be logged in.
        Err(Failure::Infra(if logged_out == self.seats.len() {
            LoginRequired
        } else {
            Transient
        }))
    }
}

impl Adapter for Codex {
    fn workspace(&self, offering: &Offering) -> Result<Workspace, WorkerFailure> {
        let result = self.check(offering).and_then(|()| {
            let roots = self.seats.iter().map(|s| s.path.clone()).collect();
            workspace_for(&CodexAdapter, offering, roots)
        });
        if result.is_err() {
            drop(self.take_reservation()?);
        }
        result
    }

    fn invoke(&mut self, req: Request<'_>) -> Result<Response, Failure> {
        self.invoke_role(req, Role::WorkspaceWrite)
    }

    fn invoke_verifier(&mut self, req: Request<'_>) -> Result<Response, Failure> {
        self.invoke_role(req, Role::ReadOnly)
    }

    fn invoke_plan(&mut self, req: Request<'_>, schema: &str) -> Result<Response, Failure> {
        let start = Instant::now();
        let (cancel, stop) = self.control();
        self.run(
            req,
            Role::ReadOnly,
            || start.elapsed(),
            |spec, lease, prompt, remaining, began| {
                let plan = PlanTurn { prompt, schema };
                spec.run_reserved_plan(lease, plan, remaining, &cancel, stop, |pid| {
                    *began = true;
                    self.enter(pid)
                })
                .map(answered)
            },
        )
    }
}

/// The caller checks the text of an answer, whatever the role.
fn answered(report: Report<UntrustedText>) -> Report {
    Report {
        text: report.text.into_untrusted(),
        usage: report.usage,
        rollout_usage: report.rollout_usage,
        limits: report.limits,
        rollout_reports_chatgpt: report.rollout_reports_chatgpt,
    }
}

/// The two windows of the plan by the names Claude Code gives them, any other by its length.
fn limits_heard(limits: &[Limit]) -> Output {
    Output::limits(
        "codex",
        limits.iter().map(|l| {
            let window = match l.window_minutes {
                300 => "five_hour".to_owned(),
                10_080 => "seven_day".to_owned(),
                minutes => format!("{minutes}m"),
            };
            (
                window,
                l.used_percent / 100.0,
                l.resets_at.map(|t| t as f64),
            )
        }),
    )
}

// Reasoning is part of output, and this CLI has no evidence of the serving model.
// Each count must fit the ledger's columns, SQLite INTEGERs written as i64: a
// larger one is no measurement of a real turn, and no row could hold it.
fn counts(u: Counts) -> Option<Usage> {
    let stored = |n: u64| i64::try_from(n).is_ok().then_some(n);
    Some(Usage {
        input: stored(u.input.checked_sub(u.cached_input)?)?,
        cache_read: stored(u.cached_input)?,
        output: stored(u.output)?,
        ..Usage::default()
    })
}

fn response(report: Report) -> Result<Response, Failure> {
    // Report.usage already falls back to rollout totals. A CLI that reports
    // no usage leaves every count at 0, as the reference records it
    // (`attempt.py` and `_record_judge_run` write 0 for no usage); the
    // ledger's token columns are NOT NULL and cannot say "not reported".
    // Counts that cannot be measured (cached input past input, or a count
    // the ledger cannot hold) refuse the answer as drift, as `CliWorker` and
    // the stream-json turn refuse an answer whose usage has no ledger row.
    let usage = match report.usage {
        Some(u) => counts(u).ok_or(Failure::Infra(Drift))?,
        None => Usage::default(),
    };
    Ok(Response {
        message: report.text,
        usage,
        // Codex reports no file reads (DN-26).
        files_read: Default::default(),
    })
}

// RunFailure.usage is only stdout's turn.completed, never rollout totals.
// Take it before classifying so a refused run's ledger row has the tokens, as
// judge.py keeps `final.usage` on every started outcome. Counts that cannot be
// measured leave the plain refusal, so a started run still gets its one
// 0-token row (verifier.rs `spent` for a judge).
fn refused(err: RunFailure) -> Failure {
    let usage = err.usage.and_then(counts);
    let failure = classify(err);
    match usage {
        Some(usage) => Failure::Spent(Box::new(failure), usage),
        None => failure,
    }
}

fn classify(err: RunFailure) -> Failure {
    Failure::Infra(match err.reason {
        _ if err.not_started => WorkerFailure::NotStarted,
        Refusal::LoginRequired | Refusal::InvalidHome => LoginRequired,
        Refusal::ModelUnavailable => WorkerFailure::ModelUnavailable,
        Refusal::HomeBusy | Refusal::Io | Refusal::Transient => Transient,
        Refusal::InvalidLaunch
        | Refusal::Drift
        | Refusal::MalformedOutput
        | Refusal::OutputTooLarge => Drift,
        Refusal::Timeout => Timeout,
        Refusal::TaskFailed if err.killed => WorkerFailure::Killed,
        Refusal::TaskFailed => return Failure::Task,
        Refusal::LimitReached => err
            .limits
            .iter()
            .filter(|w| w.used_percent >= 100.)
            .filter_map(|w| w.resets_at)
            .max()
            .map_or(WorkerFailure::LimitReached, WorkerFailure::LimitUntil),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use orch_engine::manager::envcache::Project;
    use std::fs;
    use std::hash::{BuildHasher, RandomState};
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};

    // An empty file stands in for the pinned executable. Every launch is injected.
    struct Fixture {
        root: PathBuf,
        exe: PathBuf,
        work: PathBuf,
        seats: [PathBuf; 2],
        route: Offering,
        project: Project,
    }

    impl Fixture {
        fn new() -> Self {
            let id = RandomState::new().hash_one(());
            let root = std::env::temp_dir().join(format!("orch-binding-{id:016x}"));
            let mut private = fs::DirBuilder::new();
            private.mode(0o700).create(&root).unwrap();
            let root = root.canonicalize().unwrap();
            let exe = root.join("fake");
            fs::File::create_new(&exe)
                .unwrap()
                .set_permissions(fs::Permissions::from_mode(0o700))
                .unwrap();
            let work = root.join("work");
            private.create(&work).unwrap();
            let seats = ["first", "second"].map(|name| root.join(name));
            for path in &seats {
                private.create(path).unwrap();
            }
            let route = Offering {
                id: Offering::make_id("codex", "local", "writer", Some("high")),
                harness: "codex".into(),
                route: "local".into(),
                model_alias: "writer".into(),
                model: "test-model".into(),
                effort: Some("high".into()),
                model_vendor: "one".into(),
                limit_owner: "account".into(),
            };
            Self {
                root,
                exe,
                work,
                seats,
                route,
                project: Project::default(),
            }
        }

        fn bind(&self) -> Codex {
            Codex::new(&self.exe, &self.route, &self.seats).unwrap()
        }

        fn request(&self) -> Request<'_> {
            Request {
                workdir: &self.work,
                offering: &self.route,
                effort: Some("medium"),
                prompt: "task",
                write_deny: &[],
                project: &self.project,
                timeout: Duration::from_secs(10),
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn a_binding_keeps_its_copy_from_being_removed() {
        let f = Fixture::new();
        let binding = f.bind();
        let copy = File::open(&f.exe).unwrap();
        assert!(matches!(copy.try_lock(), Err(TryLockError::WouldBlock)));
        drop(binding);
        copy.lock().unwrap();
    }

    #[test]
    fn availability_does_not_reserve_a_seat() {
        let f = Fixture::new();
        let binding = f.bind();
        let [first, second] = f.seats.each_ref().map(|p| File::open(p).unwrap());
        assert_eq!(binding.has_free_home(), Ok(true));
        first.try_lock().unwrap();
        assert_eq!(binding.has_free_home(), Ok(true));
        second.try_lock().unwrap();
        assert_eq!(binding.has_free_home(), Ok(false));
        first.unlock().unwrap();
        assert_eq!(binding.has_free_home(), Ok(true));
        first.try_lock().unwrap();
        first.unlock().unwrap();
        second.unlock().unwrap();
    }

    #[test]
    fn simultaneous_admissions_cannot_claim_the_same_home() {
        let f = Fixture::new();
        let bind = || Codex::new(&f.exe, &f.route, &f.seats[..1]).unwrap();
        let gate = std::sync::Barrier::new(2);
        let results = std::thread::scope(|scope| {
            let contenders = [(), ()].map(|()| {
                scope.spawn(|| {
                    let binding = bind();
                    gate.wait();
                    binding.try_reserve_home().unwrap()
                })
            });
            // Each handle owns its reservation until the other attempt finishes.
            contenders.map(|handle| handle.join().unwrap())
        });
        let mut winners = results.into_iter().flatten();
        let mut winner = winners.next().unwrap();
        assert!(winners.next().is_none());
        assert!(bind().try_reserve_home().unwrap().is_none());
        assert!(!f.seats[0].join("config.toml").exists());
        assert!(matches!(
            winner.invoke(Request {
                timeout: Duration::ZERO,
                ..f.request()
            }),
            Err(Failure::Infra(Timeout))
        ));
        // The binding is still alive. Timeout and cancellation both free its seat.
        let next = bind().try_reserve_home().unwrap().unwrap();
        drop(next);
        assert_eq!(winner.has_free_home(), Ok(true));
    }

    #[test]
    fn admission_sticks_to_the_selected_seat_and_releases_on_refusal() {
        let f = Fixture::new();
        let first = File::open(&f.seats[0]).unwrap();
        first.try_lock().unwrap();
        let reserved = f.bind().try_reserve_home().unwrap().unwrap();
        assert!(f.bind().try_reserve_home().unwrap().is_none());
        first.unlock().unwrap();
        let second = File::open(&f.seats[1]).unwrap();
        let workspace = reserved.workspace(&f.route).unwrap();
        assert_eq!(workspace.refuse_links_into, f.seats);
        let result = reserved.run(
            f.request(),
            Role::ReadOnly,
            || Duration::ZERO,
            |spec, _lease, _, _, began| {
                *began = true;
                assert!(matches!(spec.role, Role::ReadOnly));
                assert_eq!(spec.login_home, f.seats[1]);
                assert!(matches!(second.try_lock(), Err(TryLockError::WouldBlock)));
                Err(Refusal::LoginRequired.into())
            },
        );
        assert!(matches!(result, Err(Failure::Infra(LoginRequired))));
        second.try_lock().unwrap();
        let mut wrong = f.route.clone();
        wrong.limit_owner = "another".into();
        let cancelled = f.bind().try_reserve_home().unwrap().unwrap();
        assert!(cancelled.workspace(&wrong).is_err());
        first.try_lock().unwrap();
    }

    #[test]
    fn guard_every_seat_and_refuse_aliases_overlaps_and_shared_directories() {
        let f = Fixture::new();
        let workspace = f.bind().workspace(&f.route).unwrap();
        assert!(workspace.rule_names.contains(&"AGENTS.md"));
        assert!(workspace.refuse_links_into == f.seats);
        let alias = f.root.join("alias");
        symlink(&f.seats[0], &alias).unwrap();
        let nested = f.seats[0].join("nested");
        fs::DirBuilder::new().mode(0o700).create(&nested).unwrap();
        for second in [alias, nested, f.seats[0].clone()] {
            assert!(Codex::new(&f.exe, &f.route, &[f.seats[0].clone(), second]).is_err());
        }
        assert!(Codex::new(&f.exe, &f.route, &[]).is_err());
        fs::set_permissions(&f.seats[0], fs::Permissions::from_mode(0o750)).unwrap();
        assert!(Codex::new(&f.exe, &f.route, &f.seats).is_err());
    }

    #[test]
    fn revalidate_the_offering_program_and_seats_before_launch() {
        let f = Fixture::new();
        let binding = f.bind();
        let mut other = f.route.clone();
        other.limit_owner = "another".into();
        assert!(binding.workspace(&other).is_err());
        let refused = |request| {
            binding.run(
                request,
                Role::WorkspaceWrite,
                || Duration::ZERO,
                |_, _, _, _, _| panic!("unexpected launch"),
            )
        };
        assert!(matches!(
            refused(Request {
                offering: &other,
                ..f.request()
            }),
            Err(Failure::Infra(Transient))
        ));
        assert!(matches!(
            refused(Request {
                workdir: &f.seats[1],
                ..f.request()
            }),
            Err(Failure::Infra(Drift))
        ));
        fs::rename(&f.seats[1], f.root.join("old")).unwrap();
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&f.seats[1])
            .unwrap();
        assert!(matches!(
            refused(f.request()),
            Err(Failure::Infra(LoginRequired))
        ));
        fs::write(&f.exe, "changed").unwrap();
        assert!(matches!(refused(f.request()), Err(Failure::Infra(Drift))));
    }

    #[test]
    fn only_a_turn_that_did_not_begin_moves_to_the_next_seat_with_the_remaining_budget() {
        let f = Fixture::new();
        let binding = f.bind();
        for (reason, turn, elapsed, calls, expected) in [
            (Refusal::HomeBusy, false, 3, 2, Transient),
            (Refusal::HomeBusy, false, 10, 1, Timeout),
            (Refusal::Transient, true, 3, 1, Transient),
            (Refusal::LoginRequired, false, 3, 2, LoginRequired),
            (Refusal::LoginRequired, true, 3, 1, LoginRequired),
            (Refusal::MalformedOutput, true, 3, 1, Drift),
        ] {
            let mut n = 0;
            let mut times = [0, elapsed].into_iter();
            let result = binding.run(
                f.request(),
                Role::WorkspaceWrite,
                || Duration::from_secs(times.next().unwrap()),
                |spec, _lease, prompt, remaining, began| {
                    *began = turn;
                    assert!(spec.login_home == f.seats[n]);
                    assert!(matches!(spec.role, Role::WorkspaceWrite));
                    assert_eq!(
                        (spec.effort, spec.model, prompt),
                        ("medium", "test-model", "task")
                    );
                    assert_eq!(remaining.as_secs(), if n == 0 { 10 } else { 7 });
                    n += 1;
                    Err(reason.into())
                },
            );
            assert_eq!(n, calls);
            assert!(matches!(result, Err(Failure::Infra(failure)) if failure == expected));
        }
    }

    /// A home that another turn holds may be logged in, so the route is not turned off for it.
    /// The next card waits for that home instead of failing in the one without a login.
    #[test]
    fn a_logged_out_home_beside_a_busy_one_is_no_lost_login() {
        let f = Fixture::new();
        let reserved = f.bind().try_reserve_home().unwrap().unwrap();
        let second = File::open(&f.seats[1]).unwrap();
        second.try_lock().unwrap();
        let mut n = 0;
        let result = reserved.run(
            f.request(),
            Role::WorkspaceWrite,
            || Duration::ZERO,
            |spec, _, _, _, _| {
                assert_eq!(spec.login_home, f.seats[0]);
                n += 1;
                Err(Refusal::LoginRequired.into())
            },
        );
        assert_eq!(n, 1);
        assert!(matches!(result, Err(Failure::Infra(Transient))));

        let reserved = || {
            let binding = f.bind().try_reserve_home().unwrap()?;
            let index = binding.reservation.lock().unwrap().as_ref().unwrap().0;
            Some((index, binding))
        };
        assert!(reserved().is_none());
        second.unlock().unwrap();
        let (index, binding) = reserved().unwrap();
        assert_eq!(index, 1);
        // With no login left anywhere the next card is taken, and its turn says so.
        let lost = binding.run(
            f.request(),
            Role::WorkspaceWrite,
            || Duration::ZERO,
            |_, _, _, _, _| Err(Refusal::LoginRequired.into()),
        );
        assert!(matches!(lost, Err(Failure::Infra(LoginRequired))));
        assert_eq!(reserved().unwrap().0, 0);
        // A person logged in to the second home, then to the first.
        fs::write(f.seats[1].join("auth.json"), "").unwrap();
        assert_eq!(reserved().unwrap().0, 1);
        fs::write(f.seats[0].join("auth.json"), "").unwrap();
        assert_eq!(reserved().unwrap().0, 0);
    }

    #[test]
    fn a_refusal_keeps_its_reason_and_only_the_judge_reports_the_counts() {
        let f = Fixture::new();
        let binding = f.bind();
        let refuse = |role, reason: Refusal, usage| {
            binding.run(
                f.request(),
                role,
                || Duration::ZERO,
                |_, _, _, _, _| {
                    Err(RunFailure {
                        usage,
                        ..reason.into()
                    })
                },
            )
        };
        let counts = Some(Counts {
            input: 12,
            cached_input: 5,
            output: 4,
            reasoning_output: Some(2),
        });
        let spent = Usage {
            input: 7,
            cache_read: 5,
            output: 4,
            ..Usage::default()
        };
        assert!(matches!(
            refuse(Role::WorkspaceWrite, Refusal::Timeout, counts),
            Err(Failure::Spent(failure, usage))
                if usage == spent && matches!(*failure, Failure::Infra(Timeout))
        ));
        assert!(matches!(
            refuse(Role::ReadOnly, Refusal::Timeout, counts),
            Err(Failure::Spent(failure, usage))
                if usage == spent && matches!(*failure, Failure::Infra(Timeout))
        ));
        assert!(matches!(
            refuse(Role::ReadOnly, Refusal::Drift, counts),
            Err(Failure::Spent(failure, usage))
                if usage == spent && matches!(*failure, Failure::Infra(Drift))
        ));
        assert!(matches!(
            refuse(Role::ReadOnly, Refusal::TaskFailed, counts),
            Err(Failure::Spent(failure, usage))
                if usage == spent && matches!(*failure, Failure::Task)
        ));
        assert!(matches!(
            refuse(Role::ReadOnly, Refusal::Drift, None),
            Err(Failure::Infra(Drift))
        ));
    }

    // Team B's #146 review: a count past the ledger's i64 range cannot be written, so
    // a refused judge run that carried one lost its only ledger row.
    #[test]
    fn only_counts_the_ledger_can_hold_are_measured() {
        const MAX: u64 = i64::MAX.unsigned_abs();
        let usage = |(input, cache_read, output)| Usage {
            input,
            cache_read,
            output,
            ..Usage::default()
        };
        // The CLI's inclusive (input, cached input, output), and the disjoint counts
        // measured from them: input after cache, the cache read and the output, each
        // at the edge and one past it. Raw input above the edge is fine.
        for ((input, cached_input, output), measured) in [
            ((MAX + 5, 5, 4), Some((MAX, 5, 4))),
            ((MAX + 6, 5, 4), None),
            ((MAX, MAX, 4), Some((0, MAX, 4))),
            ((MAX + 1, MAX + 1, 4), None),
            ((12, 5, MAX), Some((7, 5, MAX))),
            ((12, 5, MAX + 1), None),
            ((u64::MAX, 0, 4), None),
        ] {
            let counts = Counts {
                input,
                cached_input,
                output,
                reasoning_output: Some(2),
            };
            let measured = measured.map(usage);
            let refusal = refused(RunFailure {
                usage: Some(counts),
                ..Refusal::TaskFailed.into()
            });
            // Out of range, the plain classified refusal: the verifier gives a started
            // run its 0-token row, as for a turn that reported nothing.
            match &measured {
                Some(spent) => assert!(matches!(
                    refusal,
                    Failure::Spent(failure, usage)
                        if usage == *spent && matches!(*failure, Failure::Task)
                )),
                None => assert!(matches!(refusal, Failure::Task)),
            }
            // An answer with such counts is drift, as one with cached input past input.
            let answer = response(Report {
                text: String::new(),
                usage: Some(counts),
                rollout_usage: None,
                limits: vec![],
                rollout_reports_chatgpt: false,
            });
            match &measured {
                Some(spent) => assert!(matches!(answer, Ok(r) if r.usage == *spent)),
                None => assert!(matches!(answer, Err(Failure::Infra(Drift)))),
            }
        }
    }

    #[test]
    fn split_cached_input_and_use_only_exhausted_windows_for_reset() {
        let report = |cached_input| Report {
            text: String::new(),
            usage: Some(Counts {
                input: 12,
                cached_input,
                output: 4,
                reasoning_output: Some(2),
            }),
            rollout_usage: None,
            limits: vec![],
            rollout_reports_chatgpt: false,
        };
        let usage = response(report(5)).ok().unwrap().usage;
        assert_eq!(
            usage,
            Usage {
                input: 7,
                output: 4,
                cache_read: 5,
                ..Usage::default()
            }
        );
        assert!(matches!(response(report(13)), Err(Failure::Infra(Drift))));
        let mut limited = RunFailure::from(Refusal::LimitReached);
        limited.limits = [(75., 500), (100., 400), (100., 300)]
            .map(|(used_percent, reset)| Limit {
                window_minutes: 300,
                used_percent,
                resets_at: Some(reset),
            })
            .into();
        assert!(matches!(
            classify(limited),
            Failure::Infra(WorkerFailure::LimitUntil(400))
        ));
        assert!(matches!(
            classify(Refusal::TaskFailed.into()),
            Failure::Task
        ));
        let killed = RunFailure {
            killed: true,
            ..Refusal::TaskFailed.into()
        };
        assert!(matches!(
            classify(killed),
            Failure::Infra(WorkerFailure::Killed)
        ));
        let unstarted = RunFailure {
            not_started: true,
            ..Refusal::TaskFailed.into()
        };
        assert!(matches!(
            classify(unstarted),
            Failure::Infra(WorkerFailure::NotStarted)
        ));
        // DESIGN.md §5: an unavailable model blocks the offering, not the task.
        assert!(matches!(
            classify(Refusal::ModelUnavailable.into()),
            Failure::Infra(WorkerFailure::ModelUnavailable)
        ));
    }

    #[test]
    fn cancelling_during_login_aborts_promptly_and_never_spawns_worker() {
        for delayed_success in [false, true] {
            let f = Fixture::new();
            let started = f.root.join("login-started");
            let release = f.root.join("login-release");
            let exec_ran = f.root.join("exec-ran");
            let script = if delayed_success {
                // Wait for an explicit release file written only after `group.stop()`, so
                // ordering is deterministic regardless of CI load.
                format!(
                    "#!/bin/sh\nif [ \"$1\" = \"login\" ]; then\n  : > '{}'\n  while [ ! -f '{}' ]; do sleep 0.01; done\n  printf 'Logged in using ChatGPT\\n'\n  exit 0\nfi\n: > '{}'\nexit 0\n",
                    started.display(),
                    release.display(),
                    exec_ran.display()
                )
            } else {
                // A stalled login probe must end promptly instead of waiting out the turn timeout.
                format!(
                    "#!/bin/sh\nif [ \"$1\" = \"login\" ]; then\n  : > '{}'\n  exec sleep 30\nfi\n: > '{}'\nexit 0\n",
                    started.display(),
                    exec_ran.display()
                )
            };
            fs::write(&f.exe, script).unwrap();
            fs::set_permissions(&f.exe, fs::Permissions::from_mode(0o700)).unwrap();

            let group = Arc::new(Group::with_graces(
                Duration::from_millis(50),
                Duration::from_millis(50),
            ));
            let mut binding = Codex::new(&f.exe, &f.route, &f.seats[..1])
                .unwrap()
                .with_group(Arc::clone(&group))
                .try_reserve_home()
                .unwrap()
                .expect("reserved seat");
            let work = f.work.clone();
            let route = f.route.clone();
            let started_at = Instant::now();
            let handle = std::thread::spawn(move || {
                binding.invoke(Request {
                    workdir: &work,
                    offering: &route,
                    effort: Some("medium"),
                    prompt: "task",
                    write_deny: &[],
                    project: &Default::default(),
                    timeout: Duration::from_secs(4),
                })
            });

            let wait_until = Instant::now() + Duration::from_secs(3);
            while !started.exists() {
                assert!(Instant::now() < wait_until, "login probe did not start");
                std::thread::sleep(Duration::from_millis(5));
            }
            group.stop();
            if delayed_success {
                fs::write(&release, "").unwrap();
            }
            let result = handle.join().unwrap();
            let elapsed = started_at.elapsed();

            assert!(
                matches!(result, Err(Failure::Infra(Timeout))),
                "expected Timeout for delayed_success={delayed_success}"
            );
            assert!(
                elapsed < Duration::from_secs(2),
                "cancellation waited too long: {elapsed:?}"
            );
            assert_eq!(group.take_spawned(), None);
            assert!(!exec_ran.exists(), "worker exec should never have spawned");
            assert!(
                Codex::new(&f.exe, &f.route, &f.seats[..1])
                    .unwrap()
                    .has_free_home()
                    .unwrap(),
                "seat lease must be released after cancelled login"
            );
        }
    }
}
