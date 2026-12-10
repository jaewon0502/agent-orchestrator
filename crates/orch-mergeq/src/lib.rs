//! The merge queue's two-phase record (COMMITTING, then the `update-ref` compare-and-swap,
//! then MERGED) and crash recovery, as a state machine without input or output.
//!
//! Standard library only: no files, processes, clock or git (docs/RUST_ARCHITECTURE.md §5
//! rule 3). The engine and `orch-mergeq-model` drive the same code.
//!
//! DESIGN.md §2.1 and §9.1 item 4; the reference is `src/orch/mergeq.py` (`commit_merge`,
//! `_commit_locked`, `recover`, `_settle`). The caller feeds what it observed (the lock, the
//! value of main, the result of the compare-and-swap, an ancestor check) and gets back a
//! [`Step`]: a durable [`Record`] to write first, if any, then what to do next. A record
//! moves the merge row and its card together, in one transaction, so a crash never leaves
//! the two apart. Record kinds and outcome names follow the reference.
//!
//! [`Commit`] fast-forwards main to a candidate commit; [`Settle`] settles one merge row a
//! crash left COMMITTING. The caller holds the repository lock from a granted
//! [`Request::TakeLock`] until the machine is done or unsettled.

use std::fmt;

/// Result of [`Commit`] (`mergeq.OutcomeKind`).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum CommitOutcome {
    /// main is the candidate; the row and the card are MERGED.
    Merged,
    /// main moved: the row and the card are back to QUEUED and the candidate is rebuilt.
    Requeued,
    /// The repository lock is busy: nothing was written, try again later.
    Busy,
    /// `update-ref` failed and main did not move: back to QUEUED like `Requeued`, but the
    /// caller counts it as an infrastructure failure so a persistent git fault holds the
    /// card instead of looping.
    GitError,
}

impl CommitOutcome {
    /// The reference's value (`merged`, `requeued`, `busy`, `git_error`).
    pub fn as_str(self) -> &'static str {
        match self {
            CommitOutcome::Merged => "merged",
            CommitOutcome::Requeued => "requeued",
            CommitOutcome::Busy => "busy",
            CommitOutcome::GitError => "git_error",
        }
    }
}

/// Result of [`Settle`] (`mergeq.RecoveryKind`).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum RecoveryKind {
    /// main already holds the candidate: MERGED.
    Merged,
    /// main is still the expected old value: QUEUED, to retry on the same main.
    Retry,
    /// main is elsewhere (or unreadable as a ref): QUEUED, to rebuild the candidate.
    Rebuild,
    /// No canonical repository or the lock is busy: the row stays COMMITTING.
    Skipped,
}

impl RecoveryKind {
    /// The reference's value (`merged`, `retry`, `rebuild`, `skipped`).
    pub fn as_str(self) -> &'static str {
        match self {
            RecoveryKind::Merged => "merged",
            RecoveryKind::Retry => "retry",
            RecoveryKind::Rebuild => "rebuild",
            RecoveryKind::Skipped => "skipped",
        }
    }
}

/// Why a row went back to QUEUED; the engine turns it into the person's text.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum RequeueReason {
    /// main moved after the candidate was built, before the COMMITTING record.
    MainMoved,
    /// The compare-and-swap lost to a main that moved after the COMMITTING record.
    CasLost,
    /// `update-ref` failed and main is still the expected old value.
    GitError,
    /// Recovery: the manager stopped mid-merge and main is still the expected old value.
    RecoveredRetry,
    /// Recovery: main is elsewhere; `main_missing` when the branch could not be read.
    RecoveredRebuild { main_missing: bool },
}

/// A durable write, committed before the machine's next request is carried out. Each moves
/// the merge row and its card in one transaction.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum Record<O> {
    /// Row COMMITTING with the candidate and the expected old main (the card stays
    /// MERGING). Must be on disk before main moves.
    Committing { candidate: O, expected_old: O },
    /// Row and card back to QUEUED.
    Requeued { reason: RequeueReason },
    /// Row and card MERGED (`recovered` when recovery found the candidate in main).
    Merged {
        commit: O,
        main_old: Option<O>,
        recovered: bool,
    },
}

/// What the machine needs observed next.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum Request<O> {
    /// Take the repository lock (with a short timeout).
    TakeLock,
    /// Read main's current value.
    ReadMain,
    /// `update-ref` main from `expected_old` to `new`, as a compare-and-swap.
    CompareAndSwap { new: O, expected_old: O },
    /// Whether `older` is an ancestor of `newer` (an error counts as no).
    IsAncestor { older: O, newer: O },
}

/// What the caller observed for the last request.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum Observation<O> {
    LockTaken,
    LockBusy,
    /// main's value; `None` when the ref does not exist.
    Main(Option<O>),
    Cas(CasResult),
    Ancestor(bool),
    /// git could not answer (it failed to run, or reading a ref failed). Nothing is
    /// written; a COMMITTING row stays for recovery. Not an answer to the
    /// compare-and-swap: a swap that fails in any way is `Cas(CasResult::Failed)`, so
    /// that main is read again before the row is left COMMITTING.
    GitFailed,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum CasResult {
    /// main was the expected old value and is now the new one.
    Swapped,
    /// main was not the expected old value; nothing changed.
    Lost,
    /// `update-ref` failed for another reason; main has to be read back.
    Failed,
}

/// What comes after a [`Step`]'s record is written.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum Next<O, K> {
    Ask(Request<O>),
    Done(K),
    /// Stop without settling: the reference raises here. A row already COMMITTING stays so
    /// for recovery; nothing else changed.
    Unsettled,
}

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct Step<O, K> {
    /// Write this first, in one transaction, before doing what `next` says.
    pub record: Option<Record<O>>,
    pub next: Next<O, K>,
}

impl<O, K> Step<O, K> {
    fn ask(request: Request<O>) -> Self {
        Step {
            record: None,
            next: Next::Ask(request),
        }
    }

    fn done(record: Option<Record<O>>, outcome: K) -> Self {
        Step {
            record,
            next: Next::Done(outcome),
        }
    }

    fn unsettled() -> Self {
        Step {
            record: None,
            next: Next::Unsettled,
        }
    }
}

/// An observation that does not answer the machine's pending request (a caller bug).
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Unexpected {
    pub machine: &'static str,
    pub phase: &'static str,
    pub observation: &'static str,
}

impl fmt::Display for Unexpected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: observation {} does not answer phase {}",
            self.machine, self.observation, self.phase
        )
    }
}

impl std::error::Error for Unexpected {}

fn name<O>(o: &Observation<O>) -> &'static str {
    match o {
        Observation::LockTaken => "LockTaken",
        Observation::LockBusy => "LockBusy",
        Observation::Main(_) => "Main",
        Observation::Cas(_) => "Cas",
        Observation::Ancestor(_) => "Ancestor",
        Observation::GitFailed => "GitFailed",
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum CommitPhase {
    WaitLock,
    ReadMain,
    WaitCas,
    ReadMainAfterFailure,
    Finished,
}

/// `commit_merge` for one candidate: a single commit whose parent is `expected_old`, the
/// value of main the candidate was built on.
///
/// Under the lock: if main moved, back to QUEUED without touching git; otherwise the row is
/// set COMMITTING and that record is committed, then main is compare-and-swapped, then
/// MERGED (or back to QUEUED when the swap lost). When `update-ref` fails, main is read back
/// and settles the row: the candidate means MERGED, the old value means `GitError`, anything
/// else leaves the row COMMITTING for [`Settle`].
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct Commit<O> {
    candidate: O,
    expected_old: O,
    phase: CommitPhase,
}

impl<O: Clone + Eq> Commit<O> {
    /// The machine and its first step (take the lock).
    pub fn start(candidate: O, expected_old: O) -> (Self, Step<O, CommitOutcome>) {
        let m = Commit {
            candidate,
            expected_old,
            phase: CommitPhase::WaitLock,
        };
        (m, Step::ask(Request::TakeLock))
    }

    pub fn candidate(&self) -> &O {
        &self.candidate
    }

    pub fn expected_old(&self) -> &O {
        &self.expected_old
    }

    /// Feed the observation for the pending request.
    pub fn observe(&mut self, obs: Observation<O>) -> Result<Step<O, CommitOutcome>, Unexpected> {
        use CommitPhase as P;
        let step = match (self.phase, obs) {
            (P::WaitLock, Observation::LockBusy) => Step::done(None, CommitOutcome::Busy),
            (P::WaitLock, Observation::LockTaken) => {
                self.phase = P::ReadMain;
                return Ok(Step::ask(Request::ReadMain));
            }
            (P::ReadMain, Observation::Main(main)) => {
                if main.as_ref() != Some(&self.expected_old) {
                    let reason = RequeueReason::MainMoved;
                    Step::done(Some(Record::Requeued { reason }), CommitOutcome::Requeued)
                } else {
                    self.phase = P::WaitCas;
                    return Ok(Step {
                        record: Some(Record::Committing {
                            candidate: self.candidate.clone(),
                            expected_old: self.expected_old.clone(),
                        }),
                        next: Next::Ask(Request::CompareAndSwap {
                            new: self.candidate.clone(),
                            expected_old: self.expected_old.clone(),
                        }),
                    });
                }
            }
            (P::WaitCas, Observation::Cas(CasResult::Swapped)) => {
                Step::done(Some(self.merged()), CommitOutcome::Merged)
            }
            (P::WaitCas, Observation::Cas(CasResult::Lost)) => {
                let reason = RequeueReason::CasLost;
                Step::done(Some(Record::Requeued { reason }), CommitOutcome::Requeued)
            }
            (P::WaitCas, Observation::Cas(CasResult::Failed)) => {
                self.phase = P::ReadMainAfterFailure;
                return Ok(Step::ask(Request::ReadMain));
            }
            (P::ReadMainAfterFailure, Observation::Main(main)) => {
                if main.as_ref() == Some(&self.candidate) {
                    Step::done(Some(self.merged()), CommitOutcome::Merged)
                } else if main.as_ref() == Some(&self.expected_old) {
                    let reason = RequeueReason::GitError;
                    Step::done(Some(Record::Requeued { reason }), CommitOutcome::GitError)
                } else {
                    Step::unsettled()
                }
            }
            (P::Finished | P::WaitCas, obs) => return Err(self.unexpected(&obs)),
            (_, Observation::GitFailed) => Step::unsettled(),
            (_, obs) => return Err(self.unexpected(&obs)),
        };
        self.phase = P::Finished;
        Ok(step)
    }

    fn merged(&self) -> Record<O> {
        Record::Merged {
            commit: self.candidate.clone(),
            main_old: Some(self.expected_old.clone()),
            recovered: false,
        }
    }

    fn unexpected(&self, obs: &Observation<O>) -> Unexpected {
        Unexpected {
            machine: "Commit",
            phase: match self.phase {
                CommitPhase::WaitLock => "WaitLock",
                CommitPhase::ReadMain => "ReadMain",
                CommitPhase::WaitCas => "WaitCas",
                CommitPhase::ReadMainAfterFailure => "ReadMainAfterFailure",
                CommitPhase::Finished => "Finished",
            },
            observation: name(obs),
        }
    }
}

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
enum SettlePhase<O> {
    WaitLock,
    ReadMain,
    WaitAncestor { main: O },
    Finished,
}

/// `recover` and `_settle` for one merge row left COMMITTING.
///
/// Under the repository's lock: main is the candidate or contains it, MERGED; main is the
/// expected old value, QUEUED to retry; anything else, QUEUED to rebuild. Without a canonical
/// repository or with the lock busy the row is skipped and stays COMMITTING.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct Settle<O> {
    candidate: Option<O>,
    expected_old: Option<O>,
    phase: SettlePhase<O>,
}

impl<O: Clone + Eq> Settle<O> {
    /// The machine for a COMMITTING row (`candidate_sha`, `expected_old_sha`) and its first
    /// step: skipped when `repo_known` is false, otherwise take the lock.
    pub fn start(
        candidate: Option<O>,
        expected_old: Option<O>,
        repo_known: bool,
    ) -> (Self, Step<O, RecoveryKind>) {
        let mut m = Settle {
            candidate,
            expected_old,
            phase: SettlePhase::WaitLock,
        };
        if !repo_known {
            m.phase = SettlePhase::Finished;
            return (m, Step::done(None, RecoveryKind::Skipped));
        }
        (m, Step::ask(Request::TakeLock))
    }

    pub fn observe(&mut self, obs: Observation<O>) -> Result<Step<O, RecoveryKind>, Unexpected> {
        let phase = std::mem::replace(&mut self.phase, SettlePhase::Finished);
        let step = match (phase, obs) {
            (SettlePhase::WaitLock, Observation::LockBusy) => {
                Step::done(None, RecoveryKind::Skipped)
            }
            (SettlePhase::WaitLock, Observation::LockTaken) => {
                self.phase = SettlePhase::ReadMain;
                Step::ask(Request::ReadMain)
            }
            (SettlePhase::ReadMain, Observation::Main(main)) => match (main, &self.candidate) {
                (Some(main), Some(cand)) if main == *cand => self.merged(),
                (Some(main), Some(cand)) => {
                    let request = Request::IsAncestor {
                        older: cand.clone(),
                        newer: main.clone(),
                    };
                    self.phase = SettlePhase::WaitAncestor { main };
                    Step::ask(request)
                }
                (main, _) => self.requeue(main.as_ref()),
            },
            (SettlePhase::WaitAncestor { .. }, Observation::Ancestor(true)) => self.merged(),
            (SettlePhase::WaitAncestor { main }, Observation::Ancestor(false)) => {
                self.requeue(Some(&main))
            }
            (SettlePhase::Finished, obs) => return Err(self.unexpected("Finished", &obs)),
            (_, Observation::GitFailed) => Step::unsettled(),
            (phase, obs) => {
                let name = match phase {
                    SettlePhase::WaitLock => "WaitLock",
                    SettlePhase::ReadMain => "ReadMain",
                    SettlePhase::WaitAncestor { .. } => "WaitAncestor",
                    SettlePhase::Finished => "Finished",
                };
                self.phase = phase;
                return Err(self.unexpected(name, &obs));
            }
        };
        Ok(step)
    }

    fn merged(&self) -> Step<O, RecoveryKind> {
        let commit = self
            .candidate
            .clone()
            .expect("merged only with a candidate");
        let record = Record::Merged {
            commit,
            main_old: self.expected_old.clone(),
            recovered: true,
        };
        Step::done(Some(record), RecoveryKind::Merged)
    }

    fn requeue(&self, main: Option<&O>) -> Step<O, RecoveryKind> {
        if main.is_some() && main == self.expected_old.as_ref() {
            let reason = RequeueReason::RecoveredRetry;
            return Step::done(Some(Record::Requeued { reason }), RecoveryKind::Retry);
        }
        let reason = RequeueReason::RecoveredRebuild {
            main_missing: main.is_none(),
        };
        Step::done(Some(Record::Requeued { reason }), RecoveryKind::Rebuild)
    }

    fn unexpected(&self, phase: &'static str, obs: &Observation<O>) -> Unexpected {
        Unexpected {
            machine: "Settle",
            phase,
            observation: name(obs),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type C = Commit<&'static str>;
    /// A run of a machine (`A`) and the record and next step it ends with.
    type Case<A, K> = (A, Option<Record<&'static str>>, Next<&'static str, K>);

    fn run_commit(obs: &[Observation<&'static str>]) -> Vec<Step<&'static str, CommitOutcome>> {
        let (mut m, first) = C::start("cand", "old");
        let mut steps = vec![first];
        for o in obs {
            steps.push(m.observe(o.clone()).unwrap());
        }
        steps
    }

    fn last<O: Clone, K: Clone>(steps: &[Step<O, K>]) -> Step<O, K> {
        steps.last().unwrap().clone()
    }

    #[test]
    fn commit_records_before_the_swap_then_merges() {
        use Observation::*;
        let s = run_commit(&[LockTaken, Main(Some("old")), Cas(CasResult::Swapped)]);
        assert_eq!(s[0].next, Next::Ask(Request::TakeLock));
        assert_eq!(s[1].next, Next::Ask(Request::ReadMain));
        assert_eq!(
            s[2],
            Step {
                record: Some(Record::Committing {
                    candidate: "cand",
                    expected_old: "old"
                }),
                next: Next::Ask(Request::CompareAndSwap {
                    new: "cand",
                    expected_old: "old"
                }),
            }
        );
        assert_eq!(
            s[3],
            Step {
                record: Some(Record::Merged {
                    commit: "cand",
                    main_old: Some("old"),
                    recovered: false
                }),
                next: Next::Done(CommitOutcome::Merged),
            }
        );
    }

    #[test]
    fn commit_outcomes() {
        use CommitOutcome as K;
        use Observation::*;
        let requeued = |reason| Some(Record::Requeued { reason });
        let cases: Vec<Case<Vec<Observation<&str>>, K>> = vec![
            (vec![LockBusy], None, Next::Done(K::Busy)),
            (
                vec![LockTaken, Main(Some("other"))],
                requeued(RequeueReason::MainMoved),
                Next::Done(K::Requeued),
            ),
            (
                vec![LockTaken, Main(None)],
                requeued(RequeueReason::MainMoved),
                Next::Done(K::Requeued),
            ),
            (
                vec![LockTaken, Main(Some("old")), Cas(CasResult::Lost)],
                requeued(RequeueReason::CasLost),
                Next::Done(K::Requeued),
            ),
            (
                vec![
                    LockTaken,
                    Main(Some("old")),
                    Cas(CasResult::Failed),
                    Main(Some("old")),
                ],
                requeued(RequeueReason::GitError),
                Next::Done(K::GitError),
            ),
            (
                vec![
                    LockTaken,
                    Main(Some("old")),
                    Cas(CasResult::Failed),
                    Main(Some("cand")),
                ],
                Some(Record::Merged {
                    commit: "cand",
                    main_old: Some("old"),
                    recovered: false,
                }),
                Next::Done(K::Merged),
            ),
            (
                vec![
                    LockTaken,
                    Main(Some("old")),
                    Cas(CasResult::Failed),
                    Main(Some("other")),
                ],
                None,
                Next::Unsettled,
            ),
            (
                vec![
                    LockTaken,
                    Main(Some("old")),
                    Cas(CasResult::Failed),
                    GitFailed,
                ],
                None,
                Next::Unsettled,
            ),
            (vec![LockTaken, GitFailed], None, Next::Unsettled),
        ];
        for (obs, record, next) in cases {
            let s = last(&run_commit(&obs));
            assert_eq!((s.record, s.next), (record, next), "{obs:?}");
        }
    }

    #[test]
    fn commit_refuses_an_observation_that_answers_nothing() {
        let (mut m, _) = C::start("cand", "old");
        assert!(m.observe(Observation::Main(Some("old"))).is_err());
        assert!(m.observe(Observation::LockBusy).is_ok());
        let e = m.observe(Observation::LockTaken).unwrap_err();
        assert_eq!(e.phase, "Finished");

        // A failed swap is `Cas(Failed)`, never `GitFailed`: main must be read again.
        let (mut m, _) = C::start("cand", "old");
        m.observe(Observation::LockTaken).unwrap();
        m.observe(Observation::Main(Some("old"))).unwrap();
        let e = m.observe(Observation::GitFailed).unwrap_err();
        assert_eq!(e.phase, "WaitCas");
        let s = m.observe(Observation::Cas(CasResult::Failed)).unwrap();
        assert_eq!(s.next, Next::Ask(Request::ReadMain));
    }

    fn run_settle(
        cand: Option<&'static str>,
        old: Option<&'static str>,
        repo_known: bool,
        obs: &[Observation<&'static str>],
    ) -> Step<&'static str, RecoveryKind> {
        let (mut m, mut step) = Settle::start(cand, old, repo_known);
        for o in obs {
            step = m.observe(o.clone()).unwrap();
        }
        step
    }

    #[test]
    fn settle_outcomes() {
        use Observation::*;
        use RecoveryKind as K;
        let merged = Some(Record::Merged {
            commit: "cand",
            main_old: Some("old"),
            recovered: true,
        });
        let c = Some("cand");
        let o = Some("old");
        let cases: Vec<Case<Step<&str, K>, K>> = vec![
            (run_settle(c, o, false, &[]), None, Next::Done(K::Skipped)),
            (
                run_settle(c, o, true, &[LockBusy]),
                None,
                Next::Done(K::Skipped),
            ),
            (
                run_settle(c, o, true, &[LockTaken, Main(Some("cand"))]),
                merged.clone(),
                Next::Done(K::Merged),
            ),
            (
                run_settle(
                    c,
                    o,
                    true,
                    &[LockTaken, Main(Some("later")), Ancestor(true)],
                ),
                merged,
                Next::Done(K::Merged),
            ),
            (
                run_settle(c, o, true, &[LockTaken, Main(Some("old")), Ancestor(false)]),
                Some(Record::Requeued {
                    reason: RequeueReason::RecoveredRetry,
                }),
                Next::Done(K::Retry),
            ),
            (
                run_settle(
                    c,
                    o,
                    true,
                    &[LockTaken, Main(Some("else")), Ancestor(false)],
                ),
                Some(Record::Requeued {
                    reason: RequeueReason::RecoveredRebuild {
                        main_missing: false,
                    },
                }),
                Next::Done(K::Rebuild),
            ),
            (
                run_settle(c, o, true, &[LockTaken, Main(None)]),
                Some(Record::Requeued {
                    reason: RequeueReason::RecoveredRebuild { main_missing: true },
                }),
                Next::Done(K::Rebuild),
            ),
            // A row without a candidate can only be retried or rebuilt.
            (
                run_settle(None, o, true, &[LockTaken, Main(Some("old"))]),
                Some(Record::Requeued {
                    reason: RequeueReason::RecoveredRetry,
                }),
                Next::Done(K::Retry),
            ),
            (
                run_settle(c, o, true, &[LockTaken, GitFailed]),
                None,
                Next::Unsettled,
            ),
        ];
        for (step, record, next) in cases {
            assert_eq!((step.record, step.next), (record, next));
        }
    }

    #[test]
    fn settle_asks_for_the_ancestor_check_only_when_main_is_not_the_candidate() {
        let (mut m, _) = Settle::start(Some("cand"), Some("old"), true);
        m.observe(Observation::LockTaken).unwrap();
        let s = m.observe(Observation::Main(Some("later"))).unwrap();
        assert_eq!(
            s.next,
            Next::Ask(Request::IsAncestor {
                older: "cand",
                newer: "later"
            })
        );
        assert!(m.observe(Observation::Main(Some("x"))).is_err());
    }

    #[test]
    fn outcome_names_follow_the_reference() {
        let c: Vec<_> = [
            CommitOutcome::Merged,
            CommitOutcome::Requeued,
            CommitOutcome::Busy,
            CommitOutcome::GitError,
        ]
        .map(CommitOutcome::as_str)
        .into();
        assert_eq!(c, ["merged", "requeued", "busy", "git_error"]);
        let r: Vec<_> = [
            RecoveryKind::Merged,
            RecoveryKind::Retry,
            RecoveryKind::Rebuild,
            RecoveryKind::Skipped,
        ]
        .map(RecoveryKind::as_str)
        .into();
        assert_eq!(r, ["merged", "retry", "rebuild", "skipped"]);
    }
}
