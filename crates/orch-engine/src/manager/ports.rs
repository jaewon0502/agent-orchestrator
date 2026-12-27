//! Synchronous boundaries of the manager. Implementations do not own the database.
//! The worker and checker exchange git tree ids with the manager, never working directories.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, Ordering};

use orch_contract::{BasePolarity, VerdictValue};
use orch_harness::event::Problem;

use super::scope::Scope;
use crate::{decisions::Decision, gitops::Canonical, model::Card, router::Offering};

#[derive(Clone, Copy)]
pub struct Work<'a> {
    pub git: &'a Canonical,
    pub card: &'a Card,
    pub cards: &'a [Card],
    pub goal_prompt: &'a str,
    pub full_test: Option<&'a crate::model::DoneCriterion>,
    /// The services with a stand-in, for the tests a worker runs itself (§24.2).
    pub mocks: &'a [orch_contract::MockBoundary],
    pub handoff: Option<&'a serde_json::Value>,
    /// The person's own skills for this card as text; empty for none (§24.4).
    pub skills: &'a str,
    /// The decisions of the project the card has to keep to (§10).
    pub decisions: &'a [Decision],
    /// A premise review (§25.5 U54): what the two attempts that failed at one gate left.
    /// Empty for every other attempt.
    pub review: &'a [serde_json::Value],
    /// A test card that starts after a build of its goal merged.
    pub test_after_build: bool,
    /// How the tests the card writes go on the base tree (§27.8 rule 11).
    pub on_base: BasePolarity,
    pub attempt_id: &'a str,
    pub offering: &'a Offering,
    pub effort: Option<&'a str>,
    pub base_sha: &'a str,
    /// Main with the build's own acceptance files. Checks always compare against this.
    pub start_tree: &'a str,
    /// Continue blocked work only when the original start tree still matches.
    pub seed_tree: Option<&'a str>,
    /// Set by the manager when it ends this attempt: a person's full stop or memory
    /// shedding. Zero while the attempt may run.
    pub stop: Option<&'a AtomicU8>,
    /// Where the snapshots of a running worker leave the path rules they break, for the
    /// manager to record at once. Without it they come with the result alone.
    pub scope: Option<&'a Mutex<Option<Scope>>>,
}

impl Work<'_> {
    /// Whether the manager ended this attempt (§11.2, §17.5).
    #[must_use]
    pub fn stop_requested(&self) -> bool {
        self.stop
            .is_some_and(|flag| flag.load(Ordering::Acquire) != 0)
    }
}

/// The provider's name of a limit window that one model has to itself, such as
/// `seven_day_opus` (§4.4). Kept inline, so that a failure stays `Copy`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ModelWindow {
    name: [u8; Self::MAX],
    len: usize,
    family: usize,
}

impl ModelWindow {
    const MAX: usize = 48;

    /// `None` for a window of the whole plan (`five_hour`, `seven_day`) and for a name this
    /// does not know: those limit the account.
    #[must_use]
    pub fn new(name: &str) -> Option<Self> {
        let family = ["five_hour_", "seven_day_", "weekly_"]
            .into_iter()
            .find(|plan| name.len() > plan.len() && name.starts_with(plan))?
            .len();
        let plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_';
        if name.len() > Self::MAX || !name.bytes().all(plain) {
            return None;
        }
        let mut kept = [0; Self::MAX];
        kept[..name.len()].copy_from_slice(name.as_bytes());
        Some(Self {
            name: kept,
            len: name.len(),
            family,
        })
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.name[..self.len]).unwrap_or_default()
    }

    /// Whether the window names the model of `o`, its vendor or its quota group: a name of
    /// another model, or of none, says nothing about how far the limit reaches.
    #[must_use]
    pub fn covers(&self, o: &Offering) -> bool {
        let family = &self.as_str()[self.family..];
        if family == super::live::OTHER_VENDORS {
            return super::live::other_vendor(o);
        }
        [&o.model, &o.model_alias, &o.model_vendor]
            .iter()
            .any(|m| m.to_ascii_lowercase().contains(family))
    }
}

impl std::fmt::Debug for ModelWindow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl WorkerFailure {
    /// Whether the CLI did not do what it was launched for.
    #[must_use]
    pub const fn is_drift(self) -> bool {
        matches!(self, Self::Drift | Self::WrongVersion)
    }
}

/// The adapter reports categories only. Never store raw CLI diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerFailure {
    Transient,
    Timeout,
    /// A turn past its time limit on a machine that was under pressure for much of it (§5).
    Overloaded,
    /// The CLI ended by a SIGKILL and left no other reason. Under memory pressure that is the
    /// system's (§5).
    Killed,
    /// The CLI could not be started: nothing ran, so nothing was used either.
    NotStarted,
    /// No login home of the account is free, or a stop is pending: nothing was tried.
    SeatBusy,
    LoginRequired,
    ModelUnavailable,
    BillingBlocked,
    Drift,
    /// A drift that only the CLI's version explains: its init event is not what it was
    /// launched with, or it refused the command line itself (§4.7).
    WrongVersion,
    /// The vendor does not serve this version of the CLI any more (§4.7).
    UpgradeRequired,
    /// The turn printed past the supervisor's line or output cap: a runaway task (§5),
    /// not a changed CLI.
    OutputCap,
    LimitReached,
    /// Account-wide reset in seconds since the Unix epoch.
    LimitUntil(i64),
    /// One model's own window is used up, until its reset where the CLI named one.
    ModelLimit(ModelWindow, Option<i64>),
    /// A 429 with an affirmative quota probe. The manager counts prior
    /// worker and judge refusals for this card before choosing the retry.
    AgyQuotaLeft,
    /// Explicit provider content refusal. Never counts as a task strike.
    PolicyBlock,
    Snapshot,
    SensitiveOutput,
    /// Deterministic verifier failure (post-tool timeout, tool cap, runaway,
    /// R0 refusal, or missing structured verdict): exclude the verifier route
    /// for 15 minutes (`JUDGE_EXCLUDE_S`) instead of retrying every 60 seconds.
    VerifierError,
}

#[derive(Debug, Clone, PartialEq)]
pub enum WorkResult {
    /// A CLI turn, with validated status (if any) and independent usage evidence.
    Collected(Box<super::cli::Collected>),
    Succeeded {
        tree: String,
        served_model: Option<String>,
    },
    Blocked {
        tree: Option<String>,
        reason: String,
    },
    /// A counted task failure.
    Failed(String),
    /// A refusal or infrastructure failure never spends a task strike.
    Infra(WorkerFailure),
    /// The manager ended the turn (a full stop or memory shedding). The tree is the
    /// final snapshot of the partial work, if one could be taken; the next attempt
    /// continues from it.
    Stopped { tree: Option<String> },
    /// Any of the above, with what its run left beside it.
    Observed(Box<WorkResult>, Box<Facts>),
}

/// What is known of a run, whatever its result is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Facts {
    /// What its CLI used. `None` when none was started or the result says it itself, zeros
    /// when it did not say (§10).
    pub usage: Option<super::cli::Usage>,
    /// The failure is that its time limit came, not one of the turn's own.
    pub timed_out: bool,
    pub pressure: Pressure,
    /// The path rules its snapshots broke, if any (§7.3).
    pub scope: Option<Scope>,
    /// Files under the card's paths that the last one left out, if any.
    pub uncollected: Option<crate::gitops::Uncollected>,
}

/// The machine under one run, by the manager's measurements while it ran (§5, §17.3).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Pressure {
    pub samples: u32,
    /// How many of them found its memory under pressure or its CPU overloaded.
    pub pressed: u32,
    /// Whether its memory was under pressure at the last one.
    pub now: bool,
}

impl Pressure {
    pub(super) fn sampled(&mut self, memory: bool, cpu: bool) {
        self.samples += 1;
        self.pressed += u32::from(memory || cpu);
        self.now = memory;
    }

    /// More than a quarter of the run: a time limit then says nothing about the task.
    pub(super) fn long(self) -> bool {
        self.pressed * 4 > self.samples
    }
}

impl WorkResult {
    pub(super) fn observed(self, facts: Facts) -> Self {
        if facts == Facts::default() {
            self
        } else {
            Self::Observed(Box::new(self), Box::new(facts))
        }
    }

    /// The result itself, and the facts of its run.
    #[must_use]
    pub fn split(self) -> (Self, Facts) {
        match self {
            Self::Observed(result, facts) => (*result, *facts),
            result => (result, Facts::default()),
        }
    }

    /// Whether the worker came to its own end, rather than being stopped or cut short by its
    /// time limit, its CLI, its login or the machine. A turn past its deadline or its output
    /// cap is a [`Self::Failed`] like one whose CLI failed, so none of those counts.
    pub(super) fn ran_out(&self) -> bool {
        match self {
            Self::Observed(result, _) => result.ran_out(),
            Self::Collected(turn) => !turn.stopped,
            Self::Succeeded { .. } | Self::Blocked { .. } => true,
            Self::Failed(_) | Self::Infra(_) | Self::Stopped { .. } => false,
        }
    }
}

pub trait Worker {
    /// The manager-owned directory for retained CLI attempts, if any.
    fn worktree_root(&self) -> Option<&std::path::Path> {
        None
    }

    fn run(&mut self, job: Work<'_>) -> WorkResult;
}

pub struct Check<'a> {
    pub git: &'a Canonical,
    pub card: &'a Card,
    pub attempt_id: &'a str,
    /// Main at the start of this attempt or recheck, before laying over the pin.
    pub base_tree: &'a str,
    pub pin: Option<&'a crate::acceptance::Pin>,
    /// Red checks after an earlier build use main with this goal's builds undone.
    pub red_base_tree: Option<&'a str>,
    /// How the tests the card writes go on the base tree (§27.8 rule 11).
    pub on_base: BasePolarity,
    pub from_tree: &'a str,
    pub tree: &'a str,
    /// False for an attempt (including a test card's red check), true before a merge.
    pub recheck: bool,
    pub acceptance_paths: &'a [String],
    /// Those its attempt had to keep to, whatever `main` says by now (§10).
    pub decisions: &'a [Decision],
    pub test_ids: &'a [String],
    pub required_test_ids: &'a [String],
    /// The driving proofs the card names, to be shown on `tree` once its tests pass.
    pub proofs: Option<&'a super::proofs::CardProofs>,
    /// The guardrails of its goal, which come before its tests.
    pub guards: Option<&'a super::guards::Guards>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckResult {
    Pass,
    Fail(String),
    CardProblem(String),
    Infra(String),
}

pub trait Checker {
    fn check(&mut self, job: Check<'_>) -> CheckResult;
}

pub struct Review<'a> {
    pub git: &'a Canonical,
    pub card: &'a Card,
    pub goal_prompt: &'a str,
    pub attempt_id: &'a str,
    pub offering: &'a Offering,
    pub from_tree: &'a str,
    pub tree: &'a str,
    /// The exact patch being judged, with the build's pinned tests left out.
    pub diff: &'a [u8],
    /// The applied default rubric (control `rubrics/default.md`).
    pub rubric: &'a str,
    /// The pinned acceptance tests of the card, which none of its workers may change.
    pub acceptance_paths: &'a [String],
    /// The decisions that a worker who starts now has to keep to (§10).
    pub decisions: &'a [Decision],
    /// Set when the one fix of a conditional pass is judged on what it changed.
    pub fix: Option<&'a FixDelta>,
}

/// What the judge of a fix is shown instead of the whole change (§8.5).
#[derive(Debug, Clone, PartialEq)]
pub struct FixDelta {
    /// The numbered `fix_list` the fix's worker had. A judge wrote its texts.
    pub list: Vec<serde_json::Value>,
    /// From the judged candidate to the fixed one, the pinned tests left out.
    pub diff: Vec<u8>,
    /// The files that `diff` changes.
    pub changed: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    /// `Error` when a rule refused the judge's answer, for a reason in `problems`.
    pub value: VerdictValue,
    /// What the rules found in the answer (§8.6), by `problem_codes::JUDGE_*`.
    pub problems: Vec<Problem>,
    pub served_model: Option<String>,
}

impl Verdict {
    /// An answer that no rule has anything against.
    #[must_use]
    pub fn new(value: VerdictValue, served_model: Option<String>) -> Self {
        Self {
            value,
            problems: Vec::new(),
            served_model,
        }
    }
}

pub trait Judge {
    fn judge(&mut self, job: Review<'_>) -> Verdict;
}

pub trait LiveJudge: Send {
    /// Infrastructure failure is never a negative verdict.
    ///
    /// # Errors
    /// The verifier failed to produce a trusted decision.
    fn try_judge(&mut self, job: Review<'_>, check_summary: &str)
    -> Result<Verdict, WorkerFailure>;

    fn details(&self) -> (Vec<serde_json::Value>, Vec<String>) {
        (Vec::new(), Vec::new())
    }

    /// The model usage of the run `try_judge` just made, for its ledger row (§12): what the
    /// verifier reported when it answered, an answer or a measured turn that was then
    /// refused included, and 0 tokens when its CLI was spawned but reported none, whether
    /// or not its init passed.
    /// `None` only for a run whose CLI was never spawned, never an earlier run's usage.
    fn spend(&self) -> Option<super::cli::Usage> {
        None
    }
}

impl<T: Judge + Send + ?Sized> LiveJudge for T {
    fn try_judge(
        &mut self,
        job: Review<'_>,
        _check_summary: &str,
    ) -> Result<Verdict, WorkerFailure> {
        Ok(self.judge(job))
    }
}

pub trait Clock {
    /// Seconds since the Unix epoch.
    fn now(&self) -> f64;
}

pub struct Ports<'a> {
    pub worker: &'a mut dyn Worker,
    pub checker: &'a mut dyn Checker,
    pub judge: &'a mut dyn Judge,
    pub clock: &'a dyn Clock,
}

/// Goes on with the manager's work while a check or a verifier runs (PORTING.md R3, decision
/// 29 of the S5b plan): the slow part runs on a helper thread, the manager thread keeps the
/// only database writer, serves the human inbox and looks after the workers until it returns.
pub(super) trait Pump {
    /// Before the slow part starts: show the screens the state it runs in.
    fn begin(&mut self, conn: &mut orch_store::Connection);
    /// Answer what arrives within `wait`, on `conn`. No transaction is open.
    fn serve(&mut self, conn: &mut orch_store::Connection, wait: std::time::Duration);
    /// Whether what a person asked for meanwhile needs main to stay as it is for now.
    fn needs_main(&self) -> bool {
        false
    }
    /// Whether the memory rules let a judge of `card` that may take `peak` start now, and
    /// whether the disk is short.
    fn admit(
        &mut self,
        _conn: &mut orch_store::Connection,
        _now: f64,
        _card: &str,
        _peak: i64,
    ) -> super::engine::Result<(bool, bool)> {
        Ok((true, false))
    }
}

/// How long the manager thread waits on its inbox between looks at the helper thread.
const ASIDE_POLL: std::time::Duration = std::time::Duration::from_millis(20);

/// Runs `work` on a helper thread while `pump` answers people on this one; without a pump,
/// or when no thread can be started, runs it here. A panic in `work` is this thread's.
pub(super) fn aside<'p, T: Send>(
    pump: Option<&mut (dyn Pump + 'p)>,
    conn: &mut orch_store::Connection,
    work: impl FnOnce() -> T + Send,
) -> T {
    let Some(pump) = pump else {
        return work();
    };
    pump.begin(conn);
    let slot = std::sync::Mutex::new(Some(work));
    let take = || {
        slot.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .expect("the work runs once")
    };
    std::thread::scope(|s| {
        let helper = std::thread::Builder::new()
            .name("orch-aside".into())
            .spawn_scoped(s, || take()());
        let Ok(helper) = helper else {
            return take()();
        };
        while !helper.is_finished() {
            pump.serve(conn, ASIDE_POLL);
        }
        helper
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}
