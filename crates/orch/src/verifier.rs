//! Bind one R0 verifier to the selected subscription offering.
//! Authentication, leasing, process supervision and rollout checks are
//! shared with the worker. Only the verifier uses the read-only role.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use orch_engine::manager::blind::{self, Details};
use orch_engine::manager::cli::{Adapter, Usage};
use orch_engine::manager::ports::{LiveJudge, Review, Verdict, WorkerFailure};
use orch_engine::manager::resident::Groups;
use orch_engine::state::StatePaths;

use crate::codex::Codex;
use crate::workers::Bindings;
use crate::workers::group::Group;

// The reference polls its stop event about every 0.2 s (proc.run).
const STOP_POLL: Duration = Duration::from_millis(200);

/// A fresh binding for each blind review, independent of the builder's route.
pub struct ManagedJudge<'a> {
    paths: &'a StatePaths,
    bindings: Bindings,
    details: Details,
    spend: Option<Usage>,
    groups: Option<Groups>,
}

impl<'a> ManagedJudge<'a> {
    #[must_use]
    pub fn new(paths: &'a StatePaths) -> Self {
        Self::with_bindings(paths, Bindings::managed())
    }

    /// Count the review's CLI among the manager's groups while it runs, so that the human
    /// socket's peer check refuses it (DESIGN.md §2.1).
    #[must_use]
    pub fn with_groups(mut self, groups: Groups) -> Self {
        self.groups = Some(groups);
        self
    }

    /// As for `ManagedPool`: tests bind synthetic CLIs.
    #[must_use]
    pub fn with_bindings(paths: &'a StatePaths, bindings: Bindings) -> Self {
        Self {
            paths,
            bindings,
            details: Details::default(),
            spend: None,
            groups: None,
        }
    }
}

impl LiveJudge for ManagedJudge<'_> {
    fn try_judge(&mut self, job: Review<'_>, summary: &str) -> Result<Verdict, WorkerFailure> {
        self.details = Details::default();
        self.spend = None;
        let mut bound = self
            .bindings
            .bind(self.paths, &job.card.id, job.offering)?
            .ok_or(WorkerFailure::Transient)?;
        let workspace = bound.workspace(job.offering)?;
        // As for `Verifier`: a stop ends the running review's group (§11.2).
        // `Bound` refuses each launch once a stop is pending or requested.
        let group = bound.group();
        if let Some(groups) = &self.groups {
            group.count_in(groups.clone());
        }
        let stopped = || orch_engine::manager::runtime::pending_stop(self.paths);
        let (result, usage) = while_watching(Some(&stopped), &group, || {
            blind::run_measured(job, summary, &workspace, |req| bound.invoke_verifier(req))
        });
        // Before the error returns: a refused answer still has its ledger row (§12).
        self.spend = spent(usage, &group, &result);
        let (verdict, details) = result?;
        self.details = details;
        Ok(verdict)
    }

    fn details(&self) -> Details {
        self.details.clone()
    }

    fn spend(&self) -> Option<Usage> {
        self.spend.clone()
    }
}

pub struct Verifier {
    executable: PathBuf,
    homes: Vec<PathBuf>,
    details: Details,
    spend: Option<Usage>,
    stop: Option<orch_engine::state::StatePaths>,
    groups: Option<Groups>,
}

impl Verifier {
    /// The caller resolves a managed pin and supplies seats for one account.
    #[must_use]
    pub fn new(executable: &Path, homes: &[PathBuf]) -> Self {
        Self {
            executable: executable.to_owned(),
            homes: homes.to_vec(),
            details: Details::default(),
            spend: None,
            stop: None,
            groups: None,
        }
    }

    #[must_use]
    pub fn with_stop(mut self, paths: &orch_engine::state::StatePaths) -> Self {
        self.stop = Some(paths.clone());
        self
    }

    /// As [`ManagedJudge::with_groups`].
    #[must_use]
    pub fn with_groups(mut self, groups: Groups) -> Self {
        self.groups = Some(groups);
        self
    }
}

impl LiveJudge for Verifier {
    fn try_judge(&mut self, job: Review<'_>, summary: &str) -> Result<Verdict, WorkerFailure> {
        self.details = Details::default();
        self.spend = None;
        if job.offering.harness != "codex" || job.offering.route != "codex_chatgpt" {
            return Err(WorkerFailure::Drift);
        }
        let group = Arc::new(Group::default());
        if let Some(groups) = &self.groups {
            group.count_in(groups.clone());
        }
        let binding =
            Codex::new(&self.executable, job.offering, &self.homes)?.with_group(Arc::clone(&group));
        let workspace = binding.workspace(job.offering)?;
        let mut binding = binding
            .try_reserve_home()?
            .ok_or(WorkerFailure::Transient)?;
        let stopped = || {
            self.stop
                .as_ref()
                .is_some_and(orch_engine::manager::runtime::pending_stop)
        };
        let watched = self.stop.is_some();
        let (result, usage) = while_watching(watched.then_some(&stopped), &group, || {
            blind::run_measured(job, summary, &workspace, |req| {
                if stopped() || group.stop_requested() {
                    return Err(orch_engine::manager::cli::Failure::Infra(
                        WorkerFailure::Transient,
                    ));
                }
                binding.invoke_verifier(req)
            })
        });
        self.spend = spent(usage, &group, &result);
        let (verdict, details) = result?;
        self.details = details;
        Ok(verdict)
    }

    fn details(&self) -> Details {
        self.details.clone()
    }

    fn spend(&self) -> Option<Usage> {
        self.spend.clone()
    }
}

/// A judge run's usage for its ledger row (§12), as `_record_judge_run` in
/// src/orch/manager/judging.py writes one for `jr.started`, the CLI spawned:
/// the answer's usage, a refused answer or a Codex turn refused after its
/// `turn.completed` included; 0 tokens when the leader entered but reported
/// none, a Claude or agy init refused or never sent included; none when no
/// leader entered, or only the one that could not start the CLI. The group is
/// the run's own, so an earlier run never counts. Reading it takes neither of
/// the group's reports.
pub(crate) fn spent<T>(
    usage: Option<Usage>,
    group: &Group,
    result: &Result<T, WorkerFailure>,
) -> Option<Usage> {
    let ran = group.entered() && !matches!(result, Err(WorkerFailure::NotStarted));
    usage.or_else(|| ran.then(Usage::default))
}

/// A review runs on the manager thread. Without this watch, `orch stop` would
/// wait for the whole review instead of ending it (§11.2), as the reference's
/// stop of side jobs does. The watch ends as soon as `run` returns or panics.
pub(crate) fn while_watching<T>(
    stopped: Option<&(dyn Fn() -> bool + Sync)>,
    group: &Arc<Group>,
    run: impl FnOnce() -> T,
) -> T {
    let Some(stopped) = stopped else {
        return run();
    };
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let watch = scope.spawn(|| {
            while !done.load(Ordering::Acquire) {
                if stopped() {
                    group.stop();
                    return;
                }
                std::thread::park_timeout(STOP_POLL);
            }
        });
        // The scope joins the watch before it passes a panic of `run` on, so
        // only a guard can end the watch then; otherwise the manager hangs.
        let _end = EndWatch(&done, watch.thread());
        run()
    })
}

struct EndWatch<'a>(&'a AtomicBool, &'a std::thread::Thread);

impl Drop for EndWatch<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
        self.1.unpark();
    }
}

#[cfg(test)]
mod tests {
    use super::{Group, STOP_POLL, while_watching};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    #[test]
    fn a_stop_during_a_review_reaches_its_group() {
        let group = Arc::new(Group::default());
        let flag = AtomicBool::new(false);
        let stopped = || flag.load(Ordering::Acquire);
        let seen = while_watching(Some(&stopped), &group, || {
            flag.store(true, Ordering::Release);
            let until = Instant::now() + Duration::from_secs(5);
            while !group.stop_requested() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(5));
            }
            group.stop_requested()
        });
        assert!(seen);
    }

    #[test]
    fn a_review_that_ends_first_neither_stops_nor_waits_for_the_poll() {
        let group = Arc::new(Group::default());
        let stopped = || false;
        // Each review outlasts the watcher's first check, so it is parked when
        // the review ends. An unwoken watcher holds every call for a whole
        // poll, so one fast call tells the two apart however slow a loaded
        // runner makes the others.
        let enough = STOP_POLL * 3 / 4;
        let mut fastest = Duration::MAX;
        for _ in 0..50 {
            let review = || {
                std::thread::sleep(Duration::from_millis(20));
                7
            };
            let start = Instant::now();
            assert_eq!(while_watching(Some(&stopped), &group, review), 7);
            fastest = fastest.min(start.elapsed());
            if fastest < enough {
                break;
            }
        }
        assert!(fastest < enough, "fastest call took {fastest:?}");
        assert!(!group.stop_requested());
        assert_eq!(while_watching(None, &group, || 8), 8);
    }

    #[test]
    fn a_review_that_panics_ends_the_watch_and_passes_the_panic_on() {
        let (sent, received) = std::sync::mpsc::channel();
        // A hung scope never returns, so the call runs on its own thread.
        std::thread::spawn(move || {
            let group = Arc::new(Group::default());
            let stopped = || false;
            let review = || -> u8 { panic!("the review failed") };
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                while_watching(Some(&stopped), &group, review)
            }));
            let _ = sent.send(outcome.is_err());
        });
        assert_eq!(received.recv_timeout(Duration::from_secs(10)), Ok(true));
    }
}
