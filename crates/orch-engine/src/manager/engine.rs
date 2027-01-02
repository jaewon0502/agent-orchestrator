//! One repo, one writer. Commit the inputs to each external operation before
//! handing it to a port. A later phase reads the result back from the store.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fmt;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use orch_contract::ids::Kind;
use orch_store::read::{self, AttemptRow, CardFilter, StopRow};
use orch_store::work::{self, NewCard};
use orch_store::write::{IdKind, kv_set};
use orch_store::{Connection, StoreError, Transaction, write};
use serde_json::{Value, json};

use super::codec::{self, card_from_row, goal_from_row, spec_to_value};
use super::ports::{Checker, Clock, Judge, Ports, Worker};
use super::{CommitError, holds, integrity, rules};
use crate::acceptance::{self, Pin, PinError};
use crate::decisions;
use crate::events::{self, EmitError, Level};
use crate::gitops::{Canonical, CanonicalError, glob_text};
use crate::intake::{self, Base, IntakeInput, IntakeResult, LineageInfo};
use crate::mergeq::{CandidateError, MAIN_REF};
use crate::model::{Card, CardKind, CardSpec, CardState, GoalState, HoldKind, kind_str};
use crate::router::Offering;

pub(super) const LOCK: Duration = Duration::from_secs(2);

#[derive(Debug)]
pub enum Error {
    Store(StoreError),
    Row(codec::Unreadable),
    Git(CanonicalError),
    Pin(PinError),
    Candidate(CandidateError),
    Commit(CommitError),
    Invalid(&'static str),
    NoteRequired,
    Unchanged,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(e) => e.fmt(f),
            Self::Row(e) => e.fmt(f),
            Self::Git(e) => e.fmt(f),
            Self::Pin(e) => e.fmt(f),
            Self::Candidate(e) => e.fmt(f),
            Self::Commit(e) => e.fmt(f),
            Self::Invalid(s) => f.write_str(s),
            Self::NoteRequired => f.write_str("forcing a release requires a note"),
            Self::Unchanged => f.write_str("the inputs to the card problem have not changed"),
        }
    }
}
impl std::error::Error for Error {}

macro_rules! convert {
    ($ty:ty, $variant:ident) => {
        impl From<$ty> for Error {
            fn from(e: $ty) -> Self {
                Self::$variant(e)
            }
        }
    };
}
convert!(StoreError, Store);
convert!(codec::Unreadable, Row);
convert!(CanonicalError, Git);
convert!(PinError, Pin);
convert!(CandidateError, Candidate);
convert!(CommitError, Commit);

pub(super) type Result<T> = std::result::Result<T, Error>;

/// Writes on this connection and commits by other connections, as the screen feed counts them.
type Seen = (u64, i64);

/// The repo's cards as last read, and when. The stamp only holds for the connection that
/// took it, so engines share one only if they use the same connection and repo.
pub(super) type CardCache = Rc<RefCell<Option<(Seen, Arc<[Card]>)>>>;

#[cfg(test)]
thread_local! {
    /// Card reads on this thread, for tests that count them.
    pub(super) static CARD_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// A synchronous manager for an already registered repository and applied routes.
/// A tick gives work already in progress priority over new attempts.
pub struct Engine<'a> {
    pub(super) conn: &'a mut Connection,
    pub(super) repo: &'a str,
    pub(super) git: &'a Canonical,
    pub(super) offerings: &'a [Offering],
    pub(super) verifiers: &'a [Offering],
    pub(super) all_offerings: &'a [Offering],
    pub(super) worker: Option<&'a mut dyn Worker>,
    pub(super) checker: Option<&'a mut dyn Checker>,
    pub(super) judge: Option<&'a mut dyn Judge>,
    pub(super) live_judge: Option<&'a mut dyn super::ports::LiveJudge>,
    /// Answers people while a check or a verifier runs on a helper thread (resident only).
    pub(super) pump: Option<&'a mut dyn super::ports::Pump>,
    /// Explicit local turns must not pick another card or verifier.
    pub(super) local: Option<&'a super::checker::Checks<'a>>,
    pub(super) expected_verifier: Option<&'a str>,
    clock: &'a dyn Clock,
    pub(super) places: Option<super::places::Places<'a>>,
    pub(super) admission: Option<&'a mut dyn super::places::Admission>,
    pub(super) worktrees: Option<&'a std::path::Path>,
    /// The person's home, whose git config names them when a merge is committed.
    pub(super) home: Option<&'a std::path::Path>,
    pub(super) retry_at: BTreeMap<String, f64>,
    pub(super) stops: Vec<StopRow>,
    pub(super) unavailable: orch_store::routes::Unavailable,
    pub(super) setup: super::setup::Setup,
    pub(super) recovered: bool,
    pub(super) git_failures: u32,
    pub(super) probe_after: Option<f64>,
    pub(super) overlaps: super::merging::Overlaps,
    /// See [`super::runtime::Delays`].
    pub(super) no_login: Option<String>,
    /// A resident lends its own so that the read outlives this engine.
    pub(super) read_cards: CardCache,
}

impl<'a> Engine<'a> {
    pub fn new(
        conn: &'a mut Connection,
        repo: &'a str,
        git: &'a Canonical,
        offerings: &'a [Offering],
        ports: Ports<'a>,
    ) -> Self {
        let mut engine =
            Self::for_phase(conn, repo, git, offerings, Some(ports.worker), ports.clock);
        engine.checker = Some(ports.checker);
        engine.judge = Some(ports.judge);
        engine
    }

    pub(super) fn for_phase(
        conn: &'a mut Connection,
        repo: &'a str,
        git: &'a Canonical,
        offerings: &'a [Offering],
        worker: Option<&'a mut dyn Worker>,
        clock: &'a dyn Clock,
    ) -> Self {
        Self {
            conn,
            repo,
            git,
            offerings,
            verifiers: offerings,
            all_offerings: &[],
            worker,
            checker: None,
            judge: None,
            live_judge: None,
            pump: None,
            local: None,
            expected_verifier: None,
            clock,
            places: None,
            admission: None,
            worktrees: None,
            home: None,
            retry_at: BTreeMap::new(),
            stops: Vec::new(),
            unavailable: Default::default(),
            setup: Default::default(),
            recovered: false,
            git_failures: 0,
            probe_after: None,
            overlaps: super::merging::Overlaps::default(),
            no_login: None,
            read_cards: CardCache::default(),
        }
    }

    /// Supply a separate verify route. By default both roles use the same ordered list.
    #[must_use]
    pub fn with_verifiers(mut self, verifiers: &'a [Offering]) -> Self {
        self.verifiers = verifiers;
        self
    }

    #[cfg(test)]
    pub(crate) fn for_phase_test(
        conn: &'a mut Connection,
        repo: &'a str,
        git: &'a Canonical,
        offerings: &'a [Offering],
        verifiers: &'a [Offering],
        clock: &'a dyn Clock,
    ) -> Self {
        Self::for_phase(conn, repo, git, offerings, None, clock).with_verifiers(verifiers)
    }

    /// Supply all distinct offerings in the validated active configuration so harness-wide
    /// disables (`harness_drift`) reach offerings configured only in other roles.
    #[must_use]
    pub fn with_all_offerings(mut self, all_offerings: &'a [Offering]) -> Self {
        self.all_offerings = all_offerings;
        self
    }

    #[must_use]
    pub fn connection(&self) -> &Connection {
        self.conn
    }

    pub(super) fn now(&self) -> f64 {
        self.clock.now()
    }

    /// All of the repo's cards, merged ones included. Read again only after a write on this
    /// connection or a commit by another one.
    pub(super) fn cards(&self) -> Result<Arc<[Card]>> {
        // Counted before the read: a commit during it only costs another read.
        let seen = (
            self.conn.total_changes(),
            self.conn
                .query_row("PRAGMA data_version", [], |r| r.get(0))
                .map_err(StoreError::from)?,
        );
        if let Some((at, cards)) = &*self.read_cards.borrow()
            && *at == seen
        {
            return Ok(Arc::clone(cards));
        }
        #[cfg(test)]
        CARD_READS.with(|n| n.set(n.get() + 1));
        let cards: Arc<[Card]> = read::list_cards(
            self.conn,
            CardFilter {
                repo_id: Some(self.repo),
                ..CardFilter::default()
            },
        )?
        .iter()
        .map(|r| Ok(card_from_row(r)?))
        .collect::<Result<_>>()?;
        *self.read_cards.borrow_mut() = Some((seen, Arc::clone(&cards)));
        Ok(cards)
    }

    pub(super) fn stopped(&self, scope: &str, id: &str) -> bool {
        stopped(&self.stops, scope, id)
    }

    pub(super) fn refresh_routes(&mut self) -> Result<()> {
        self.stops = read::active_stops(self.conn)?;
        self.unavailable = super::applied::unavailable(self.conn, self.now())?;
        Ok(())
    }

    pub(super) fn interrupted(&self) -> bool {
        self.local
            .is_some_and(|checks| super::runtime::pending_stop(checks.paths))
    }

    pub(super) fn available(&self, o: &Offering) -> bool {
        offering_available(o, &self.stops, &self.unavailable)
    }

    /// Whether work on `o` would cost bought credits (§12): it comes after every other route.
    pub(super) fn on_credits(&self, o: &Offering) -> bool {
        self.unavailable.on_credits(&o.limit_owner, &o.model)
    }

    pub(super) fn due(&self, id: &str) -> bool {
        !self.stopped("card", id) && self.retry_at.get(id).is_none_or(|at| *at <= self.now())
    }

    pub(super) fn check_repo(&self) -> Result<()> {
        let registered = work::get_repo(self.conn, self.repo)?
            .ok_or(Error::Invalid("unregistered repository"))?;
        if std::path::Path::new(&registered.canonical_path) != self.git.path {
            return Err(Error::Invalid(
                "canonical repository does not match registration",
            ));
        }
        Ok(())
    }

    /// Validate a parsed card file and insert the whole batch, including dependencies
    /// and lineage attachments. A refused file has errors and consumes no ids.
    ///
    /// # Errors
    /// An unknown goal, an unreadable row or a store failure.
    pub fn add_cards(&mut self, goal_id: &str, specs: &[CardSpec]) -> Result<IntakeResult> {
        self.check_repo()?;
        let row = read::get_goal(self.conn, goal_id)?
            .filter(|g| g.repo_id == self.repo)
            .ok_or(Error::Invalid("unknown goal in this repository"))?;
        let goal = goal_from_row(&row)?;
        let cards = self.cards()?;
        let lineages = read::list_lineages(self.conn, self.repo, None)?
            .into_iter()
            .map(|l| LineageInfo {
                id: l.id,
                owns_paths: l.owns_paths,
                test_ids: l.test_ids,
                held: l.held,
            })
            .collect::<Vec<_>>();
        // DN-14: the start tree is checked again even if main was unavailable here.
        let now = self.now();
        let base = base(self.git, MAIN_REF, now).ok();
        let input = IntakeInput {
            goal: &goal,
            existing_cards: &cards,
            lineages: &lineages,
            now,
            base: base.as_ref(),
            repair: false,
        };
        Ok(write(self.conn, |tx| {
            // Intake's id source is infallible. Discard all provisional ids on a
            // store error and roll the transaction back before writing any cards.
            let mut failure = None;
            let result = intake::intake(specs, &input, &mut |kind| {
                let k = if kind == Kind::Card {
                    IdKind::Card
                } else {
                    IdKind::Lineage
                };
                work::issue_id(tx, k).unwrap_or_else(|err| {
                    failure = Some(err);
                    String::new()
                })
            });
            if let Some(err) = failure {
                return Err(err);
            }
            if !result.ok() {
                return Ok(result);
            }
            insert_batch(tx, &result, self.repo, now)?;
            let subjects = [("goal", goal_id), ("repo", self.repo)];
            let ids: Vec<_> = result.cards.iter().map(|a| &a.card.id).collect();
            event(
                tx,
                "card_added",
                Level::Info,
                &subjects,
                json!({"cards":ids}),
                now,
            )?;
            if goal.state == GoalState::NeedsCards {
                work::set_goal_state(tx, goal_id, "active", now)?;
                event(
                    tx,
                    "goal_state",
                    Level::Info,
                    &subjects,
                    json!({"state":"active"}),
                    now,
                )?;
            }
            Ok(result)
        })?)
    }

    /// A single explicit dispatch ends at the durable worker boundary. It
    /// never consumes pending checks, verdicts or merge rows for any card.
    pub(super) fn dispatch_worker(
        &mut self,
        card: &str,
        offering: &str,
        paths: &crate::state::StatePaths,
    ) -> Result<bool> {
        self.check_repo()?;
        self.stops = read::active_stops(self.conn)?;
        if !self.due(card) || crate::control::paused(self.conn)? {
            return Ok(false);
        }
        self.unavailable = super::applied::unavailable(self.conn, self.now())?;
        let now = self.now();
        if let Some(places) = &mut self.places {
            places.sample(now, &[]);
        }
        if super::runtime::pending_stop(paths) {
            return Ok(false);
        }
        self.promote(Some(card))?;
        self.schedule(Some((card, offering)))
    }

    /// Run each phase once. Returns whether any work advanced. A pause still
    /// allows deterministic checks, but no new worker, judge or merge.
    ///
    /// # Errors
    /// A stop read fails closed. Otherwise the first phase error is returned
    /// after the remaining phases have had a chance to run.
    pub fn tick(&mut self) -> Result<bool> {
        let mut progress = if self.recovered {
            self.stops = read::active_stops(self.conn)?;
            self.check_repo()?;
            false
        } else {
            self.recover()?
        };
        if self.stops.iter().any(|s| s.scope == "all") {
            return Ok(progress);
        }
        // A repo imported by the manager already has a baseline. For a newly
        // registered local canonical, take it before any worker has run.
        let now = self.now();
        integrity::first_baseline(self.conn, self.git, self.repo, now)?;
        if !integrity::intact(self.conn, self.git, self.repo, now)? {
            return Ok(progress);
        }
        self.unavailable = super::applied::unavailable(self.conn, self.now())?;
        let pause = crate::control::paused(self.conn);
        let paused = pause.as_ref().copied().unwrap_or(true);
        let mut first = pause.err().map(Error::Store);
        let mut phase = |result| match result {
            Ok(changed) => progress |= changed,
            Err(e) => {
                first.get_or_insert(e);
            }
        };
        let now = self.now();
        if let Some(places) = &mut self.places {
            places.sample(now, &[]);
        }
        phase(self.setup_tick());
        phase(self.promote(None));
        if !paused {
            phase(self.dispatch(&[CardState::Judging], Self::dispatch_judge));
            phase(self.schedule(None));
        }
        phase(self.dispatch(
            &[CardState::Checking, CardState::RedCheck],
            Self::dispatch_check,
        ));
        if !paused {
            phase(self.dispatch_merges());
        }
        first.map_or(Ok(progress), Err)
    }

    /// Keep unrelated cards moving when one card's git or store read fails.
    pub(super) fn dispatch(
        &mut self,
        states: &[CardState],
        run: fn(&mut Self, &Card, &[Card], &AttemptRow) -> Result<bool>,
    ) -> Result<bool> {
        let cards = self.cards()?;
        let mut first = None;
        let mut changed = false;
        for c in cards.iter().filter(|c| states.contains(&c.state)) {
            if !self.due(&c.id) {
                continue;
            }
            let result = match last_success(self.conn, &c.id) {
                Ok(Some(a)) => run(self, c, &cards, &a),
                Ok(None) => {
                    let now = self.now();
                    write(self.conn, |tx| state(tx, c, "ready", now))
                        .map(|()| true)
                        .map_err(Error::from)
                }
                Err(e) => Err(e),
            };
            match result {
                Ok(done) => changed |= done,
                Err(err) => {
                    first.get_or_insert(err);
                }
            }
        }
        first.map_or(Ok(changed), Err)
    }

    pub(super) fn promote(&mut self, target: Option<&str>) -> Result<bool> {
        if target.is_none() {
            self.sweep_kept_worktrees(false)?;
        }
        let cards = self.cards()?;
        let mut advanced = self.hold_orphans(target, &cards)?;
        for c in cards.iter().filter(|c| c.state == CardState::Waiting) {
            if target.is_none_or(|id| c.id == id)
                && self.due(&c.id)
                && rules::deps_ready(c, &cards)
                && read::get_goal(self.conn, &c.goal_id)?.is_some_and(|g| g.state == "active")
                && read::get_lineage(self.conn, &c.lineage_id)?.is_some_and(|l| !l.held)
            {
                let now = self.now();
                write(self.conn, |tx| state(tx, c, "ready", now))?;
                advanced = true;
            }
        }
        Ok(advanced)
    }

    /// Hand a card that waits on a skipped card to the person: it would wait forever, and
    /// what it should do without that work is not the manager's call (§25.5).
    fn hold_orphans(&mut self, target: Option<&str>, cards: &[Card]) -> Result<bool> {
        let mut held = false;
        for c in cards {
            if target.is_some_and(|id| c.id != id) {
                continue;
            }
            let gone = match c.state {
                CardState::Waiting | CardState::Ready => rules::cancelled_dependency(c, cards),
                // Started before the dependency was undone and skipped. The merge queue asks
                // only about `depends_on`, and would pass over it for good.
                CardState::Queued => c.spec.depends_on.iter().map(String::as_str).find(|id| {
                    cards
                        .iter()
                        .any(|dep| dep.id == *id && dep.state == CardState::Cancelled)
                }),
                _ => None,
            };
            let Some(gone) = gone else {
                continue;
            };
            if read::get_goal(self.conn, &c.goal_id)?.is_none_or(|g| g.state != "active") {
                continue;
            }
            let why = format!(
                "depends on {gone}, which was skipped and will never merge; skip this card \
                 too, or edit what it depends on"
            );
            let facts = json!({ "blocker": rules::DEPENDENCY_CANCELLED, "card": gone });
            let now = self.now();
            let queued = work::list_queued_merges(self.conn, self.repo)?;
            write(self.conn, |tx| {
                holds::hold(tx, c, HoldKind::Blocked, &why, None, Some(&facts), now)?;
                // The queue is asked about one card at a time and would keep this row.
                for row in queued.iter().filter(|m| m.card_id == c.id) {
                    let left = work::MergeMove {
                        status: "failed",
                        reason: Some(rules::DEPENDENCY_CANCELLED),
                        ..work::MergeMove::default()
                    };
                    work::set_merge_status(tx, &row.id, &left, now)?;
                }
                Ok(())
            })?;
            held = true;
        }
        Ok(held)
    }

    /// Return both AP(T) (excluded from patch identity) and the build's own
    /// tests plus shared helpers (laid over main on start and on merge).
    pub(super) fn pins(&self, card: &Card, cards: &[Card]) -> Result<Option<(Pin, Pin)>> {
        let test = if card.spec.kind == CardKind::Build {
            let Some(a) = &card.spec.acceptance else {
                return Err(Error::Invalid("build without acceptance"));
            };
            let Some(t) = cards.iter().find(|t| t.id == a.card) else {
                return Ok(None);
            };
            t
        } else if card.spec.end_to_end {
            card
        } else {
            return Ok(None);
        };
        if test.acceptance_ref.as_deref().is_none_or(str::is_empty) {
            return Ok(None);
        }
        let paths = rules::test_card_paths(test, cards);
        let hashes = test.acceptance_hashes.iter().cloned().collect();
        let Some(full) = acceptance::load_pin(self.git, &test.id, &paths, &hashes)? else {
            return Ok(None);
        };
        let own = if card.spec.kind == CardKind::Build {
            rules::build_card_pin(&full, card, test, cards)
                .map_err(|_| Error::Invalid("invalid acceptance paths"))?
        } else {
            full.clone()
        };
        Ok(Some((full, own)))
    }

    /// The tests of this build are being made again, or were since its attempt `a` started on
    /// them (§10): the attempt is about tests that no longer count. `own` is its pin now.
    pub(super) fn tests_remade(
        &self,
        card: &Card,
        cards: &[Card],
        a: &AttemptRow,
        own: Option<&Pin>,
    ) -> Result<bool> {
        let Some(tests) = (card.spec.acceptance.as_ref())
            .filter(|_| card.spec.kind == CardKind::Build)
            .and_then(|a| cards.iter().find(|t| t.id == a.card))
        else {
            return Ok(false);
        };
        let Some(own) = own else {
            return Ok(tests.acceptance_ref.is_none());
        };
        // A start tree that never had its tests is trouble of the manager, which the checks report.
        if last_success(self.conn, &tests.id)?.is_none_or(|t| t.started_at < a.started_at) {
            return Ok(false);
        }
        let (hashes, paths) = (&own.file_hashes, Some(own.paths.as_slice()));
        Ok(!acceptance::verify_hashes(self.git, &a.start_tree, hashes, paths)?.is_empty())
    }
}

pub(crate) fn insert_batch(
    tx: &Transaction<'_>,
    result: &IntakeResult,
    repo: &str,
    now: f64,
) -> std::result::Result<(), StoreError> {
    for l in &result.new_lineages {
        work::insert_lineage(tx, &l.id, repo, &l.owns_paths, &l.test_ids, now)?;
    }
    let specs: Vec<_> = result
        .cards
        .iter()
        .map(|a| spec_to_value(&a.card.spec))
        .collect();
    let mut rows = Vec::new();
    for (a, spec) in result.cards.iter().zip(&specs) {
        let c = &a.card;
        if !a.new_lineage {
            work::extend_lineage(tx, &c.lineage_id, &c.spec.owns_paths, test_ids(c), now)?;
        }
        rows.push(NewCard {
            id: &c.id,
            goal_id: &c.goal_id,
            repo_id: repo,
            lineage_id: &c.lineage_id,
            slug: &c.spec.slug,
            kind: kind_str(c.spec.kind),
            spec,
            depends_on: &c.spec.depends_on,
            state: "waiting",
            acceptance_ref: None,
            acceptance_hashes: &[],
            hold_reason: None,
            hold_kind: None,
            created_at: Some(c.created_at),
        });
    }
    work::insert_cards(tx, &rows, now)?;
    for a in result.cards.iter().filter(|a| !a.notes.is_empty()) {
        event(
            tx,
            "card_added",
            Level::Info,
            &[("goal", &a.card.goal_id), ("card", &a.card.id)],
            json!({"notes": a.notes}),
            now,
        )?;
    }
    for a in result.cards.iter().filter(|a| a.blocked_by_hold) {
        hold_overlap(tx, a, now)?;
    }
    Ok(())
}

/// Hold a card that overlaps held lineages until they are released (§3.1).
pub(super) fn hold_overlap(
    tx: &Transaction<'_>,
    a: &intake::AcceptedCard,
    now: f64,
) -> std::result::Result<(), StoreError> {
    let reason = format!("overlaps held lineages: {}", a.held_lineages.join(", "));
    work::hold_card(
        tx,
        &a.card.id,
        &reason,
        &work::Hold {
            kind: Some("overlap"),
            ..Default::default()
        },
        now,
    )?;
    kv_set(
        tx,
        &key(&a.card, "hold_lineages"),
        &json!(a.held_lineages),
        now,
    )
}

pub(super) fn key(card: &Card, name: &str) -> String {
    format!("card:{}:{name}", card.id)
}
pub(super) fn test_ids(card: &Card) -> &[String] {
    card.spec.acceptance.as_ref().map_or(&[], |a| &a.test_ids)
}

/// The tests that the check of `card` needs: for a test card those of its builds too.
pub(super) fn required_ids(card: &Card, cards: &[Card]) -> Vec<String> {
    if card.spec.kind == CardKind::Test {
        super::rules::test_card_ids(card, cards)
    } else {
        test_ids(card).to_vec()
    }
}

/// A completed check or counted failure ends infra avoidance. Vendor
/// refusals and outstanding verifier exclusions have separate lifetimes.
pub(super) fn reset_infra(
    tx: &Transaction<'_>,
    c: &Card,
    now: f64,
) -> std::result::Result<(), StoreError> {
    kv_set(tx, &key(c, "infra_streak"), &json!(0), now)?;
    if let Some(mut retry) = work::get_card_retry(tx, &c.id)?
        && (retry.not_before != 0.0 || !retry.avoid.is_empty())
    {
        retry.avoid.clear();
        retry.not_before = 0.0;
        work::save_card_retry(tx, &c.id, &retry, now)?;
    }
    Ok(())
}

pub(super) fn last_success(conn: &Connection, id: &str) -> Result<Option<AttemptRow>> {
    Ok(read::list_attempts_for_card(conn, id)?
        .into_iter()
        .rev()
        .find(|a| {
            a.outcome.as_deref() == Some("succeeded")
                && a.result_tree.as_ref().is_some_and(|t| !t.is_empty())
        }))
}

/// What intake reads of the tree of `rev`.
pub(super) fn base(git: &Canonical, rev: &str, now: f64) -> Result<Base> {
    Ok(Base {
        paths: tree_paths(git, rev)?,
        decisions: decisions::load(git, rev)?.in_force(now),
    })
}

pub(super) fn tree_paths(git: &Canonical, rev: &str) -> Result<Vec<String>> {
    Ok(git
        .ls_tree(&git.tree_of(rev)?)?
        .keys()
        .map(|s| glob_text(s).into_owned())
        .collect())
}

pub(super) fn stopped(stops: &[StopRow], scope: &str, id: &str) -> bool {
    stops
        .iter()
        .any(|s| s.scope == "all" || (s.scope == scope && s.target.as_deref() == Some(id)))
}

/// Whether a route may take work: not stopped, off, resting or out of quota.
pub(super) fn offering_available(
    o: &Offering,
    stops: &[StopRow],
    off: &orch_store::routes::Unavailable,
) -> bool {
    !stopped(stops, "offering", &o.id)
        && !stopped(stops, "vendor", &o.model_vendor)
        && !off.disabled.contains(&o.id)
        && (off.credits.contains(&o.limit_owner) || !off.used_up(&o.limit_owner, &o.model))
        && off.rests(&o.harness, &o.route, &o.limit_owner).is_none()
}

pub(super) fn event(
    tx: &Transaction<'_>,
    kind: &str,
    level: Level,
    ids: &[(&str, &str)],
    payload: Value,
    now: f64,
) -> std::result::Result<(), StoreError> {
    let subjects = ids
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    events::emit(
        tx,
        kind,
        level,
        &subjects,
        payload
            .as_object()
            .ok_or(StoreError::Invalid("event payload"))?,
        now,
    )
    .map_err(|e| match e {
        EmitError::Store(e) => e,
        _ => StoreError::Invalid("invalid manager event"),
    })?;
    Ok(())
}

pub(super) fn state(
    tx: &Transaction<'_>,
    card: &Card,
    to: &str,
    now: f64,
) -> std::result::Result<(), StoreError> {
    work::set_card_state(tx, &card.id, to, None, now)?;
    event(
        tx,
        "card_state",
        Level::Info,
        &[
            ("card", &card.id),
            ("goal", &card.goal_id),
            ("repo", &card.repo_id),
            ("lineage", &card.lineage_id),
        ],
        json!({"state":to}),
        now,
    )
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::gitops::{Git, GitOptions};

    type Test<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    struct At;
    impl Clock for At {
        fn now(&self) -> f64 {
            2.0
        }
    }

    /// A file database: another connection's commits only show up there.
    fn fixture(root: &Path) -> Test<(Connection, Canonical)> {
        let git = Git::new(&root.join("gitconfig"), GitOptions::default())?;
        let git = Canonical::new(git, &root.join("r.git"));
        let mut db = orch_store::open(root.join("db"))?;
        orch_store::migrate(&mut db)?;
        write(&mut db, |tx| {
            tx.execute_batch(r#"
                INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at)
                    VALUES ('R1', 'src', 'r.git', 'main', 1);
                INSERT INTO goals (id, repo_id, prompt, state, allowed_effects, created_at, updated_at)
                    VALUES ('G1', 'R1', 'goal', 'active', '[]', 1, 1);
                INSERT INTO lineages (id, repo_id, owns_paths, test_ids, created_at, updated_at)
                    VALUES ('L1', 'R1', '[]', '[]', 1, 1);
                INSERT INTO cards (id, goal_id, repo_id, lineage_id, slug, kind, spec, state, created_at, updated_at)
                    VALUES ('C00001', 'G1', 'R1', 'L1', 'a', 'chore',
                            '{"slug":"a","kind":"chore","title":"A","instructions":"Edit a.txt"}',
                            'merged', 1, 1),
                           ('C00002', 'G1', 'R1', 'L1', 'b', 'chore',
                            '{"slug":"b","kind":"chore","title":"B","instructions":"Edit b.txt"}',
                            'waiting', 1, 1);"#)?;
            Ok(())
        })?;
        Ok((db, git))
    }

    fn ready(tx: &Transaction<'_>) -> std::result::Result<(), StoreError> {
        work::set_card_state(tx, "C00002", "ready", None, 2.0).map(drop)
    }

    #[test]
    fn cards_are_read_once_until_this_connection_writes() -> Test {
        let tmp = tempfile::tempdir()?;
        let (mut db, git) = fixture(tmp.path())?;
        let engine = Engine::for_phase(&mut db, "R1", &git, &[], None, &At);
        let first = engine.cards()?;
        assert_eq!(first.len(), 2);
        assert!(Arc::ptr_eq(&first, &engine.cards()?));
        write(engine.conn, ready)?;
        let after = engine.cards()?;
        assert!(!Arc::ptr_eq(&first, &after));
        assert_eq!(after[0].state, CardState::Merged);
        assert_eq!(after[1].state, CardState::Ready);
        assert!(Arc::ptr_eq(&after, &engine.cards()?));
        Ok(())
    }

    #[test]
    fn cards_see_a_commit_by_another_connection() -> Test {
        let tmp = tempfile::tempdir()?;
        let (mut db, git) = fixture(tmp.path())?;
        let mut other = orch_store::open(tmp.path().join("db"))?;
        let engine = Engine::for_phase(&mut db, "R1", &git, &[], None, &At);
        assert_eq!(engine.cards()?[1].state, CardState::Waiting);
        write(&mut other, ready)?;
        assert_eq!(engine.cards()?[1].state, CardState::Ready);
        Ok(())
    }
}
