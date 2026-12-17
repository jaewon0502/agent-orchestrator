//! Exhaustive model of the merge queue's two-phase commit and crash recovery.
//!
//! The protocol decisions (DESIGN §2.1 and §9.1 item 4) are not copied here: the model
//! drives `orch-mergeq`'s state machines, the same code the engine runs ([`Commit`] for
//! `commit_merge`, [`Settle`] for `recover` and `_settle`). The model supplies the world
//! around them: git commits and main, the durable rows, the repository lock, crashes, and
//! one fact from `src/orch/manager/merging.py`: `_dispatch_merges` keeps moving the queue
//! while a row that recovery skipped (lock busy) stays COMMITTING. One manager, one
//! repository, `CARDS` cards. The explorer visits every interleaving of builds, commits, a
//! crash at any step, an outside lock holder and a human commit on main, and checks the
//! invariants in each reachable state.
//!
//! Two guards keep a passing run meaningful: every witness must be reached (an invariant
//! that holds only because nothing happens proves nothing), and every `Bug` must be
//! caught (a check that cannot fail is not a check). The bugs live on the model's side,
//! where it carries out the machines' records and answers their requests, so nothing of
//! them is in the engine's build of `orch-mergeq`.

use std::collections::{HashMap, VecDeque};

use orch_mergeq::{
    CasResult, Commit, CommitOutcome, Next, Observation, Record, RecoveryKind, Request, Settle,
};

pub const CARDS: usize = 2;
const MAX_COMMITS: usize = 8;
const MAX_CRASHES: u8 = 2;

pub const INV_FORWARD: &str = "main only moves forward";
pub const INV_SINGLE: &str = "a card lands in main at most once";
pub const INV_MERGED_IN_MAIN: &str = "a merged row is in main";
pub const INV_RECORDED: &str = "a card in main has a durable commit record";

pub const W_RECOVER_MERGED: u32 = 1 << 0;
pub const W_RECOVER_RETRY: u32 = 1 << 1;
pub const W_RECOVER_REBUILD: u32 = 1 << 2;
pub const W_RECOVER_SKIPPED: u32 = 1 << 3;
pub const W_CAS_LOST: u32 = 1 << 4;
pub const W_MERGED_PAST_COMMITTING: u32 = 1 << 5;
pub const W_ALL_MERGED: u32 = 1 << 6;
pub const ALL_WITNESSES: u32 = (1 << 7) - 1;
const WITNESS_NAMES: [&str; 7] = [
    "recovery finds the candidate in main and marks it merged",
    "recovery finds main unchanged and retries",
    "recovery finds main moved elsewhere and rebuilds",
    "recovery skips a row while another process holds the lock",
    "the compare-and-swap loses to a moved main",
    "a card merges while another row is still COMMITTING",
    "every card merges",
];

/// Re-injected defects. Each must make the explorer report a violation. Each is injected
/// where the model carries out a machine's output or answers its request.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Bug {
    None,
    /// The COMMITTING record is not written before `update-ref` (the executor drops it).
    RecordAfterCas,
    /// Recovery marks a row merged only when main equals the candidate (the ancestor
    /// check always answers no).
    NoAncestorCheck,
    /// Recovery treats "main still equals expected_old" as merged (the executor writes
    /// MERGED for a retry).
    MergedOnOld,
    /// main is set without compare-and-swap (`update-ref` always swaps).
    PlainUpdateRef,
    /// A skipped recovery (busy lock) carries a MERGED record. The model writes every
    /// step's record whatever its outcome, so this is caught; a model that dropped the
    /// record of a skipped step would miss it.
    RecordOnSkipped,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Author {
    Root,
    Card(u8),
    Human,
}

/// The durable `merges` row of a card (SQLite).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Row {
    Queued,
    Committing { cand: u8, old: u8 },
    Merged,
}

/// The manager's in-flight step under the repository lock; lost on a crash.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum Pc {
    Idle,
    /// COMMITTING is on disk; the machine asks for the compare-and-swap.
    Recorded {
        card: u8,
        commit: Commit<u8>,
    },
    /// main moved; the machine's MERGED record is not written yet.
    Swapped {
        card: u8,
        record: Record<u8>,
    },
}

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct State {
    /// Git commits as (parent, author); index 0 is the root.
    pub commits: Vec<(Option<u8>, Author)>,
    pub main: u8,
    pub rows: [Row; CARDS],
    /// Candidate commits the running manager holds in memory.
    pub candidates: [Option<u8>; CARDS],
    pub pc: Pc,
    /// Recovery ran since the manager (re)started; the queue waits for it.
    pub recovered: bool,
    /// Another process holds the repository lock.
    pub lock_busy: bool,
    pub crashes: u8,
    pub human_commits: u8,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Action {
    Recover,
    Build(u8),
    StartCommit(u8),
    Cas,
    MarkMerged,
    Crash,
    LockTake,
    LockRelease,
    HumanCommit,
}

impl State {
    fn is_ancestor(&self, older: u8, newer: u8) -> bool {
        let mut c = Some(newer);
        while let Some(i) = c {
            if i == older {
                return true;
            }
            c = self.commits[i as usize].0;
        }
        false
    }

    /// How many commits of `card` main contains.
    fn landed(&self, card: u8) -> usize {
        let mut n = 0;
        let mut c = Some(self.main);
        while let Some(i) = c {
            if self.commits[i as usize].1 == Author::Card(card) {
                n += 1;
            }
            c = self.commits[i as usize].0;
        }
        n
    }

    fn add_commit(&mut self, parent: u8, author: Author) -> u8 {
        self.commits.push((Some(parent), author));
        (self.commits.len() - 1) as u8
    }

    fn has_committing(&self) -> bool {
        self.rows
            .iter()
            .any(|r| matches!(r, Row::Committing { .. }))
    }
}

pub struct Model {
    pub bug: Bug,
    /// Human commits on main the explorer may add (bounded to keep the search finite).
    pub human_commits: u8,
}

impl Model {
    pub fn init(&self) -> State {
        State {
            commits: vec![(None, Author::Root)],
            main: 0,
            rows: [Row::Queued; CARDS],
            candidates: [None; CARDS],
            pc: Pc::Idle,
            recovered: false,
            lock_busy: false,
            crashes: 0,
            human_commits: 0,
        }
    }

    pub fn actions(&self, s: &State) -> Vec<Action> {
        let mut out = vec![
            Action::Recover,
            Action::Cas,
            Action::MarkMerged,
            Action::Crash,
        ];
        out.extend([Action::LockTake, Action::LockRelease, Action::HumanCommit]);
        for i in 0..CARDS as u8 {
            out.push(Action::Build(i));
            out.push(Action::StartCommit(i));
        }
        out.retain(|a| self.next(s, *a).is_some());
        out
    }

    /// The successor state and the witness bits the step reaches, or `None` when the
    /// action is not enabled.
    pub fn next(&self, s: &State, a: Action) -> Option<(State, u32)> {
        let mut t = s.clone();
        let mut w = 0;
        match a {
            // mergeq.recover: at start before the queue moves, and on every dispatch
            // while a row is COMMITTING. A busy lock leaves the rows COMMITTING (SKIPPED).
            Action::Recover => {
                if s.pc != Pc::Idle || (s.recovered && !s.has_committing()) {
                    return None;
                }
                for i in 0..CARDS {
                    let Row::Committing { cand, old } = t.rows[i] else {
                        continue;
                    };
                    let (kind, record) = self.settle(&t, cand, old);
                    let wrong = (kind == RecoveryKind::Retry && self.bug == Bug::MergedOnOld)
                        || (kind == RecoveryKind::Skipped && self.bug == Bug::RecordOnSkipped);
                    let record = if wrong {
                        Some(Record::Merged {
                            commit: cand,
                            main_old: Some(old),
                            recovered: true,
                        })
                    } else {
                        record
                    };
                    // Whatever the outcome, the step's record is written before anything else.
                    if let Some(r) = record {
                        self.write(&mut t, i, &r);
                    }
                    w |= match kind {
                        RecoveryKind::Skipped => W_RECOVER_SKIPPED,
                        RecoveryKind::Merged => W_RECOVER_MERGED,
                        RecoveryKind::Retry => W_RECOVER_RETRY,
                        RecoveryKind::Rebuild => W_RECOVER_REBUILD,
                    };
                    if kind != RecoveryKind::Skipped {
                        t.candidates[i] = None;
                    }
                }
                t.recovered = true;
            }
            // build_candidate: one commit on top of the current main.
            Action::Build(i) => {
                let k = i as usize;
                if !s.recovered
                    || s.pc != Pc::Idle
                    || s.rows[k] != Row::Queued
                    || s.candidates[k].is_some()
                    || s.commits.len() >= MAX_COMMITS
                {
                    return None;
                }
                t.candidates[k] = Some(t.add_commit(s.main, Author::Card(i)));
            }
            // commit_merge: the Commit machine up to the COMMITTING record (or BUSY, or
            // back to QUEUED when main moved since the candidate was built).
            Action::StartCommit(i) => {
                let k = i as usize;
                let cand = s.candidates[k]?;
                if !s.recovered || s.pc != Pc::Idle || s.rows[k] != Row::Queued {
                    return None;
                }
                let old = s.commits[cand as usize]
                    .0
                    .expect("a candidate has a parent");
                // Every step's record is written before its next action, as Step says.
                let (mut m, first) = Commit::start(cand, old);
                if let Some(r) = &first.record {
                    self.write(&mut t, k, r);
                }
                assert_eq!(first.next, Next::Ask(Request::TakeLock));
                if s.lock_busy {
                    let step = answer(m.observe(Observation::LockBusy));
                    if let Some(r) = &step.record {
                        self.write(&mut t, k, r);
                    }
                    assert_eq!(step.next, Next::Done(CommitOutcome::Busy));
                    return Some((t, w)); // BUSY
                }
                let step = answer(m.observe(Observation::LockTaken));
                if let Some(r) = &step.record {
                    self.write(&mut t, k, r);
                }
                assert_eq!(step.next, Next::Ask(Request::ReadMain));
                let step = answer(m.observe(Observation::Main(Some(s.main))));
                if let Some(r) = &step.record {
                    self.write(&mut t, k, r);
                }
                match step.next {
                    Next::Done(CommitOutcome::Requeued) => t.candidates[k] = None,
                    Next::Ask(Request::CompareAndSwap { .. }) => {
                        t.pc = Pc::Recorded { card: i, commit: m };
                    }
                    other => panic!("StartCommit: unexpected {other:?}"),
                }
            }
            // The Commit machine's compare-and-swap request: canonical.update_ref_cas.
            Action::Cas => {
                let Pc::Recorded { card, commit } = &s.pc else {
                    return None;
                };
                let (card, mut m) = (*card, commit.clone());
                let (new, old) = (*m.candidate(), *m.expected_old());
                let result = if s.main == old || self.bug == Bug::PlainUpdateRef {
                    t.main = new;
                    CasResult::Swapped
                } else {
                    CasResult::Lost
                };
                let step = answer(m.observe(Observation::Cas(result)));
                match (result, step.next, step.record) {
                    (CasResult::Swapped, Next::Done(CommitOutcome::Merged), Some(record)) => {
                        t.pc = Pc::Swapped { card, record };
                    }
                    (CasResult::Lost, Next::Done(CommitOutcome::Requeued), Some(record)) => {
                        w |= W_CAS_LOST;
                        self.write(&mut t, card as usize, &record);
                        t.candidates[card as usize] = None;
                        t.pc = Pc::Idle;
                    }
                    other => panic!("Cas: unexpected {other:?}"),
                }
            }
            // The Commit machine's MERGED record (_mark_merged).
            Action::MarkMerged => {
                let Pc::Swapped { card, record } = &s.pc else {
                    return None;
                };
                let card = *card;
                if s.has_committing()
                    && s.rows
                        .iter()
                        .enumerate()
                        .any(|(j, r)| j != card as usize && matches!(r, Row::Committing { .. }))
                {
                    w |= W_MERGED_PAST_COMMITTING;
                }
                self.write(&mut t, card as usize, record);
                t.candidates[card as usize] = None;
                t.pc = Pc::Idle;
            }
            // The manager dies: memory and its own lock are gone; SQLite and git stay.
            Action::Crash => {
                if s.crashes >= MAX_CRASHES {
                    return None;
                }
                t.pc = Pc::Idle;
                t.candidates = [None; CARDS];
                t.recovered = false;
                t.crashes += 1;
            }
            Action::LockTake => {
                if s.lock_busy || s.pc != Pc::Idle {
                    return None; // the manager holds the lock between StartCommit and MarkMerged
                }
                t.lock_busy = true;
            }
            Action::LockRelease => {
                if !s.lock_busy {
                    return None;
                }
                t.lock_busy = false;
            }
            // Someone commits on main without the manager's lock.
            Action::HumanCommit => {
                if s.human_commits >= self.human_commits || s.commits.len() >= MAX_COMMITS {
                    return None;
                }
                t.main = t.add_commit(s.main, Author::Human);
                t.human_commits += 1;
            }
        }
        Some((t, w))
    }

    /// Carries out a machine's durable record on the card's row (Bug::RecordAfterCas drops
    /// the COMMITTING record).
    fn write(&self, t: &mut State, card: usize, record: &Record<u8>) {
        t.rows[card] = match *record {
            Record::Committing {
                candidate,
                expected_old,
            } => {
                if self.bug == Bug::RecordAfterCas {
                    return;
                }
                Row::Committing {
                    cand: candidate,
                    old: expected_old,
                }
            }
            Record::Requeued { .. } => Row::Queued,
            Record::Merged { .. } => Row::Merged,
        };
    }

    /// Runs the Settle machine for one COMMITTING row against the state's lock and git
    /// (Bug::NoAncestorCheck answers every ancestor check with no). Returns the kind and
    /// the record to write.
    fn settle(&self, s: &State, cand: u8, old: u8) -> (RecoveryKind, Option<Record<u8>>) {
        let (mut m, mut step) = Settle::start(Some(cand), Some(old), true);
        loop {
            let obs = match step.next {
                Next::Done(kind) => return (kind, step.record),
                Next::Ask(Request::TakeLock) if s.lock_busy => Observation::LockBusy,
                Next::Ask(Request::TakeLock) => Observation::LockTaken,
                Next::Ask(Request::ReadMain) => Observation::Main(Some(s.main)),
                Next::Ask(Request::IsAncestor { older, newer }) => Observation::Ancestor(
                    self.bug != Bug::NoAncestorCheck && s.is_ancestor(older, newer),
                ),
                other => panic!("Settle: unexpected {other:?}"),
            };
            assert_eq!(step.record, None, "Settle writes only with its outcome");
            step = answer(m.observe(obs));
        }
    }

    /// The first invariant the step from `from` to `to` breaks.
    pub fn violation(&self, from: Option<&State>, to: &State) -> Option<&'static str> {
        if let Some(f) = from
            && f.main != to.main
            && !to.is_ancestor(f.main, to.main)
        {
            return Some(INV_FORWARD);
        }
        for i in 0..CARDS as u8 {
            let landed = to.landed(i);
            if landed > 1 {
                return Some(INV_SINGLE);
            }
            let row = to.rows[i as usize];
            if row == Row::Merged && landed == 0 {
                return Some(INV_MERGED_IN_MAIN);
            }
            if landed == 1 && row == Row::Queued {
                return Some(INV_RECORDED);
            }
        }
        None
    }
}

/// The model answers exactly what a machine asks, so an `Unexpected` is a model bug.
fn answer<K>(
    r: Result<orch_mergeq::Step<u8, K>, orch_mergeq::Unexpected>,
) -> orch_mergeq::Step<u8, K> {
    r.unwrap_or_else(|e| panic!("{e}"))
}

#[derive(Debug)]
pub struct Violation {
    pub invariant: &'static str,
    pub trace: Vec<Action>,
}

#[derive(Debug)]
pub struct Report {
    pub states: usize,
    pub witnesses: u32,
    pub violation: Option<Violation>,
}

pub fn missing_witnesses(bits: u32) -> Vec<&'static str> {
    (0..WITNESS_NAMES.len())
        .filter(|i| bits & (1 << i) == 0)
        .map(|i| WITNESS_NAMES[i])
        .collect()
}

/// Breadth-first search over every reachable state; stops at the first violation, so a
/// reported trace is a shortest one.
pub fn explore(bug: Bug) -> Report {
    explore_model(&Model {
        bug,
        human_commits: 1,
    })
}

pub fn explore_model(model: &Model) -> Report {
    let init = model.init();
    let mut states = vec![init.clone()];
    let mut parent: Vec<Option<(usize, Action)>> = vec![None];
    let mut index: HashMap<State, usize> = HashMap::from([(init.clone(), 0)]);
    let mut queue = VecDeque::from([0usize]);
    let mut witnesses = 0;

    let trace_to = |parent: &[Option<(usize, Action)>], mut i: usize| {
        let mut out = Vec::new();
        while let Some((p, a)) = parent[i] {
            out.push(a);
            i = p;
        }
        out.reverse();
        out
    };

    if let Some(inv) = model.violation(None, &init) {
        let violation = Some(Violation {
            invariant: inv,
            trace: vec![],
        });
        return Report {
            states: 1,
            witnesses,
            violation,
        };
    }
    while let Some(i) = queue.pop_front() {
        let s = states[i].clone();
        for a in model.actions(&s) {
            let (t, w) = model.next(&s, a).expect("listed actions are enabled");
            witnesses |= w;
            if t.rows.iter().all(|r| *r == Row::Merged) {
                witnesses |= W_ALL_MERGED;
            }
            if let Some(inv) = model.violation(Some(&s), &t) {
                let mut trace = trace_to(&parent, i);
                trace.push(a);
                let violation = Some(Violation {
                    invariant: inv,
                    trace,
                });
                return Report {
                    states: states.len(),
                    witnesses,
                    violation,
                };
            }
            if !index.contains_key(&t) {
                index.insert(t.clone(), states.len());
                states.push(t);
                parent.push(Some((i, a)));
                queue.push_back(states.len() - 1);
            }
        }
    }
    Report {
        states: states.len(),
        witnesses,
        violation: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_holds_and_every_witness_is_reached() {
        let r = explore(Bug::None);
        eprintln!("explored {} states", r.states);
        assert!(r.violation.is_none(), "{:?}", r.violation);
        assert_eq!(
            r.witnesses,
            ALL_WITNESSES,
            "unreached: {:?}",
            missing_witnesses(r.witnesses)
        );
    }

    #[test]
    fn each_reinjected_bug_is_caught() {
        let cases = [
            (Bug::RecordAfterCas, INV_RECORDED),
            (Bug::NoAncestorCheck, INV_RECORDED),
            (Bug::MergedOnOld, INV_MERGED_IN_MAIN),
            (Bug::PlainUpdateRef, INV_FORWARD),
            (Bug::RecordOnSkipped, INV_MERGED_IN_MAIN),
        ];
        for (bug, expected) in cases {
            let v = explore(bug)
                .violation
                .unwrap_or_else(|| panic!("{bug:?} was not caught"));
            eprintln!("{bug:?}: {} after {:?}", v.invariant, v.trace);
            assert_eq!(v.invariant, expected, "{bug:?}: {:?}", v.trace);
        }
    }

    /// Without any human commit, the queue moving past a row that recovery skipped is
    /// enough to need the ancestor check (`_dispatch_merges` does not wait for that row).
    #[test]
    fn skipped_recovery_alone_needs_the_ancestor_check() {
        let quiet = |bug| {
            explore_model(&Model {
                bug,
                human_commits: 0,
            })
        };
        assert!(quiet(Bug::None).violation.is_none());
        let v = quiet(Bug::NoAncestorCheck)
            .violation
            .expect("caught without human commits");
        eprintln!(
            "NoAncestorCheck without human commits: {} after {:?}",
            v.invariant, v.trace
        );
        assert!(v.trace.contains(&Action::LockTake), "{:?}", v.trace);
    }
}
