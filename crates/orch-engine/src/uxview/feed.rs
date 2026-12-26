//! The event feed (DESIGN.md §27.6, PORTING.md O4): the snapshot a screen starts from and the
//! events after it, numbered in the order the engine sends them.
//!
//! The manager calls [`Feed::refresh`] after each step that may have written: a tick, a card
//! file, a person's action. A refresh that finds no new write, the same [`EngineFacts`] and the
//! same day reads no table: it asks SQLite for this connection's `total_changes` and for
//! `PRAGMA data_version`, which moves when another connection (the socket thread's, an `orch`
//! command's) commits. Otherwise it builds the next snapshot from the
//! database and sends the events that take the last snapshot to it, checked with the contract's
//! own reducer: if `reduce_all(last, events)` is not the next snapshot, the screens get
//! `resync_required` instead. Building from the database is the v0 of PORTING O3; a memory
//! projection can take its place inside `refresh` without changing callers.

use std::collections::VecDeque;

use orch_contract::limits::EXACT_FOR_S;
use orch_contract::{
    Banner, LimitRow, QuotaKnowledge, Snapshot, UxEvent, UxEventBody, prune_expired_banners,
    reduce_all,
};
use orch_store::{Connection, StoreError};

use super::diff::{Unsent, diff};
use super::signals::{self, Marks};
use super::snapshot::explained_since;
use super::{EngineFacts, SnapshotError, TodoVersions, day_start};
use crate::estimate::GoesOn;
use crate::manager::stall;

/// §27.6: the events the engine keeps for a screen catching up; one further behind resyncs.
pub const RING: usize = 1_000;
/// How often an estimate of what is left moves on with nothing written (§26.13).
const LEFT_EVERY_S: f64 = 60.0;
/// §27.6: a subscribed screen hears from the engine at least this often.
pub const HEARTBEAT_S: f64 = 5.0;

/// What a screen that has seen up to some `seq` gets next.
#[derive(Clone, Debug, PartialEq)]
pub enum Catchup {
    /// The events after that `seq`, in order (none if it is current).
    Events(Vec<UxEvent>),
    /// The screen must fetch a snapshot: it is further behind than [`RING`] events, or ahead
    /// of this run.
    Resync(Box<UxEvent>),
}

/// Earliest time at which a quota row can change without any database write (an `Exact`
/// window aging past [`EXACT_FOR_S`], a window passing `resets_at`, or a future-dated
/// observation becoming active).
#[derive(Clone, Copy, Debug, PartialEq)]
struct QuotaDeadline {
    at: f64,
    /// `true` when the transition occurs strictly after `at` (`now > at`, e.g. `Exact` expiry);
    /// `false` when it occurs at or after `at` (`now >= at`, e.g. `resets_at`).
    strict: bool,
}

impl QuotaDeadline {
    fn due(self, now: f64) -> bool {
        if !now.is_finite() {
            return false;
        }
        if self.strict {
            now > self.at
        } else {
            now >= self.at
        }
    }

    fn earlier(a: Self, b: Self) -> Self {
        if a.at < b.at {
            a
        } else if b.at < a.at {
            b
        } else if !a.strict {
            a
        } else {
            b
        }
    }
}

/// One manager run's snapshot and the events sent since it started.
#[derive(Debug)]
pub struct Feed {
    current: Snapshot,
    versions: TodoVersions,
    ring: VecDeque<UxEvent>,
    seen: Seen,
    /// What the signals told of last.
    marks: Marks,
    quota_deadline: Option<QuotaDeadline>,
    /// Since when the cards and goals that go on do so.
    goes_on: GoesOn,
    /// When a card's reason changes with nothing written ([`stall::next_retry`]).
    retry_deadline: Option<f64>,
    last_checked_at: f64,
    /// Ephemeral live banners emitted via [`Feed::emit`] (e.g. feedback receipts), kept separate
    /// from DB-derived banners such as unread briefings so DB updates still clear briefing banners.
    live_banners: Vec<Banner>,
}

/// What a refresh compares to skip the database: writes on this connection and on others,
/// the manager's facts and the day `merged_today` counts.
#[derive(Clone, Debug, PartialEq)]
struct Seen {
    changes: u64,
    others: i64,
    facts: EngineFacts,
    day: f64,
}

impl Seen {
    fn of(conn: &Connection, facts: &EngineFacts, now: f64) -> Result<Self, StoreError> {
        let mut facts = facts.clone();
        facts.seq = 0;
        Ok(Self {
            changes: conn.total_changes(),
            others: conn.query_row("PRAGMA data_version", [], |r| r.get(0))?,
            facts,
            day: day_start(now),
        })
    }
}

impl Feed {
    /// The run's first snapshot, at `seq` 0.
    ///
    /// # Errors
    /// A database failure or [`SnapshotError::TooLarge`].
    pub fn start(conn: &Connection, facts: &EngineFacts, now: f64) -> Result<Self, SnapshotError> {
        let mut goes_on = GoesOn::new();
        let mut feed = Self::start_with(conn, facts, now, |conn, facts, now, versions| {
            explained_since(conn, facts, now, versions, &mut goes_on)
        })?;
        feed.goes_on = goes_on;
        Ok(feed)
    }

    fn start_with(
        conn: &Connection,
        facts: &EngineFacts,
        now: f64,
        build: impl FnOnce(
            &Connection,
            &EngineFacts,
            f64,
            &mut TodoVersions,
        ) -> Result<Snapshot, SnapshotError>,
    ) -> Result<Self, SnapshotError> {
        let mut versions = TodoVersions::new();
        let mut first = facts.clone();
        first.seq = 0;
        // Record the database change counters before reading the initial snapshot, matching
        // `refresh`, so any concurrent write committed during `start` advances `data_version`
        // past `self.seen` and is picked up by the next `refresh`.
        let seen = Seen::of(conn, facts, now)?;
        let marks = Marks::read(conn)?;
        let mut current = build(conn, &first, now, &mut versions)?;
        prune_expired_banners(&mut current, now);
        let quota_deadline = next_quota_deadline(conn, facts, &current.limits, now)?;
        let retry_deadline = stall::next_retry(conn, now)?;
        Ok(Self {
            current,
            versions,
            ring: VecDeque::new(),
            seen,
            marks,
            quota_deadline,
            goes_on: GoesOn::new(),
            retry_deadline,
            last_checked_at: now,
            live_banners: Vec::new(),
        })
    }

    fn quota_due(&self, facts: &EngineFacts, now: f64) -> bool {
        if facts.quota_accounts.is_empty() {
            return false;
        }
        if !now.is_finite() {
            return self.last_checked_at.is_finite();
        }
        if self.last_checked_at.is_finite() && now < self.last_checked_at {
            return true;
        }
        self.quota_deadline.is_some_and(|d| d.due(now))
    }

    /// Whether an estimate on the screens is a minute old.
    fn left_due(&self, now: f64) -> bool {
        let goals = self.current.goals.iter().map(|g| &g.eta);
        let mut left = goals.chain(self.current.cards.iter().map(|c| &c.eta));
        now - self.last_checked_at >= LEFT_EVERY_S && left.any(Option::is_some)
    }

    /// The snapshot after the last event sent.
    #[must_use]
    pub fn snapshot(&self) -> &Snapshot {
        &self.current
    }

    /// The `seq` of the last event sent (0 before any).
    #[must_use]
    pub fn seq(&self) -> i64 {
        self.current.seq
    }

    /// Send what changed since the last refresh. Returns how many events were sent.
    ///
    /// # Errors
    /// A database failure or [`SnapshotError::TooLarge`]; nothing is sent and the next refresh
    /// tries again.
    pub fn refresh(
        &mut self,
        conn: &Connection,
        facts: &EngineFacts,
        now: f64,
    ) -> Result<usize, SnapshotError> {
        let seen = Seen::of(conn, facts, now)?;
        let retry_due = self.retry_deadline.is_some_and(|at| now >= at);
        let waited = retry_due || self.left_due(now);
        if seen == self.seen && !self.quota_due(facts, now) && !waited {
            return Ok(0);
        }
        let marks = Marks::read(conn)?;
        let mut facts_seq = facts.clone();
        facts_seq.seq = self.current.seq;
        let (versions, goes_on) = (&mut self.versions, &mut self.goes_on);
        let mut next = explained_since(conn, &facts_seq, now, versions, goes_on)?;
        self.live_banners
            .retain(|b| b.expires_at.is_none_or(|t| t > now));
        for banner in &self.live_banners {
            if !next.banners.iter().any(|b| b.banner_id == banner.banner_id) {
                next.banners.push(banner.clone());
            }
        }
        // A screen keeps the banners it has in their places and puts a new one last.
        let place = |b: &Banner| {
            let mut shown = self.current.banners.iter();
            shown
                .position(|a| a.banner_id == b.banner_id)
                .unwrap_or(usize::MAX)
        };
        next.banners.sort_by_key(place);
        // The database holds nothing a worker told: its last line stays while the attempt does.
        for card in next.cards.iter_mut().filter(|c| c.attempt_id.is_some()) {
            let shown = self
                .current
                .cards
                .iter()
                .find(|c| c.card_id == card.card_id);
            let told = shown
                .filter(|c| c.attempt_id == card.attempt_id)
                .and_then(|c| c.activity.clone());
            card.activity = told.or(card.activity.take());
        }
        let quota_deadline = next_quota_deadline(conn, facts, &next.limits, now)?;
        let retry_deadline = stall::next_retry(conn, now)?;
        let signals = signals::between(conn, &self.current, &next, (self.marks, marks))?;
        let mut seq = self.current.seq;
        let mut stamp = |body| {
            seq += 1;
            UxEvent {
                run_id: self.current.run_id.clone(),
                seq,
                at: now,
                body,
            }
        };
        let mut events: Vec<UxEvent> = signals.into_iter().map(&mut stamp).collect();
        // What the signals leave to say.
        let told = reduce_all(&self.current, &events).map_err(|_| Unsent("engine_diff"));
        let rest = told.and_then(|mut told| {
            prune_expired_banners(&mut told, now);
            diff(&told, &next)
        });
        match rest {
            Ok(mut bodies) => {
                bodies.extend(signals::reviews(&self.current, &next));
                events.extend(bodies.into_iter().map(&mut stamp));
            }
            Err(Unsent(reason)) => events.push(stamp(resync(reason))),
        }
        self.seen = seen;
        self.marks = marks;
        self.quota_deadline = quota_deadline;
        self.retry_deadline = retry_deadline;
        self.last_checked_at = now;
        if events.is_empty() {
            return Ok(0);
        }
        next.seq = seq;
        next.at = now;
        prune_expired_banners(&mut next, now);
        let events = checked(&self.current, events, &mut next);
        let sent = events.len();
        for e in events {
            self.push(e);
        }
        self.current = next;
        Ok(sent)
    }

    /// Emit one or more live events (such as `Receipt` or `Banner`) directly onto the feed,
    /// advancing `seq`, reducing into the current snapshot, and appending to the replay ring.
    /// Returns how many events were accepted by the contract reducer.
    pub fn emit(&mut self, bodies: Vec<UxEventBody>, now: f64) -> usize {
        let mut sent = 0;
        let at = if now.is_finite() {
            now.max(self.current.at)
        } else {
            self.current.at
        };
        for body in bodies {
            let banner_to_keep = match &body {
                UxEventBody::Banner { banner } => Some(banner.clone()),
                _ => None,
            };
            let event = UxEvent {
                run_id: self.current.run_id.clone(),
                seq: self.current.seq + 1,
                at,
                body,
            };
            if let Ok(next) = orch_contract::reduce(&self.current, &event) {
                if let Some(banner) = banner_to_keep {
                    if let Some(slot) = self
                        .live_banners
                        .iter_mut()
                        .find(|b| b.banner_id == banner.banner_id)
                    {
                        *slot = banner;
                    } else {
                        self.live_banners.push(banner);
                    }
                    self.live_banners
                        .retain(|b| b.expires_at.is_none_or(|t| t > at));
                }
                self.push(event);
                self.current = next;
                sent += 1;
            }
        }
        sent
    }

    /// Send a `heartbeat` at `at` (no earlier than the last event): it raises only `seq` and
    /// drops the banners expired by then (§27.6), so a screen that hears nothing else still
    /// hears that the engine is there, and every screen hears the same one.
    pub fn beat(&mut self, at: f64) {
        let event = UxEvent {
            run_id: self.current.run_id.clone(),
            seq: self.current.seq + 1,
            at: at.max(self.current.at),
            body: UxEventBody::Heartbeat {},
        };
        // A heartbeat always applies; the reducer is the screens' own, so the snapshot
        // stays the one they reach.
        if let Ok(next) = orch_contract::reduce(&self.current, &event) {
            self.live_banners
                .retain(|b| b.expires_at.is_none_or(|t| t > event.at));
            self.push(event);
            self.current = next;
        }
    }

    fn push(&mut self, event: UxEvent) {
        self.ring.push_back(event);
        while self.ring.len() > RING {
            self.ring.pop_front();
        }
    }

    /// The events after `seq` for a screen that has applied up to it (§27.6 "이어 받기").
    #[must_use]
    pub fn since(&self, seq: i64) -> Catchup {
        let last = self.current.seq;
        if seq > last {
            return Catchup::Resync(self.resync_event("ahead"));
        }
        if seq == last {
            return Catchup::Events(Vec::new());
        }
        match self.ring.front() {
            Some(first) if first.seq <= seq + 1 => {
                Catchup::Events(self.ring.iter().filter(|e| e.seq > seq).cloned().collect())
            }
            _ => Catchup::Resync(self.resync_event("ring_overflow")),
        }
    }

    /// Not a sent event: it carries the current `seq`, and the reducer refuses it before
    /// looking at `seq`.
    fn resync_event(&self, reason: &'static str) -> Box<UxEvent> {
        Box::new(UxEvent {
            run_id: self.current.run_id.clone(),
            seq: self.current.seq,
            at: self.current.at,
            body: resync(reason),
        })
    }
}

/// Compute the earliest time after `now` at which `Snapshot.limits` can change without a
/// database write.
fn next_quota_deadline(
    conn: &Connection,
    facts: &EngineFacts,
    limits: &[LimitRow],
    now: f64,
) -> Result<Option<QuotaDeadline>, StoreError> {
    if facts.quota_accounts.is_empty() || !now.is_finite() {
        return Ok(None);
    }
    let mut best: Option<QuotaDeadline> = None;
    let mut consider = |candidate: QuotaDeadline| {
        if !candidate.at.is_finite() {
            return;
        }
        best = Some(match best {
            None => candidate,
            Some(prev) => QuotaDeadline::earlier(prev, candidate),
        });
    };
    for row in limits {
        if row.knowledge == QuotaKnowledge::Exact
            && let Some(obs_at) = row.observed_at
            && obs_at.is_finite()
        {
            consider(QuotaDeadline {
                at: obs_at + EXACT_FOR_S,
                strict: true,
            });
        }
        if matches!(
            row.knowledge,
            QuotaKnowledge::Exact | QuotaKnowledge::LowerBound
        ) && let Some(resets_at) = row.resets_at
            && resets_at.is_finite()
            && resets_at > now
        {
            consider(QuotaDeadline {
                at: resets_at,
                strict: false,
            });
        }
    }
    if orch_store::user_version(conn)? >= 4 {
        let next_obs: Option<f64> = conn.query_row(
            "SELECT MIN(observed_at) FROM quota_observations WHERE observed_at > ?1",
            [now],
            |r| r.get(0),
        )?;
        if let Some(obs_at) = next_obs.filter(|t| t.is_finite()) {
            consider(QuotaDeadline {
                at: obs_at,
                strict: false,
            });
        }
    }
    Ok(best)
}

/// The diff checked with the reducer the screens use (§27.6): if `events` do not take
/// `current` to `next`, the screens get one `resync_required` instead of drifting.
fn checked(current: &Snapshot, events: Vec<UxEvent>, next: &mut Snapshot) -> Vec<UxEvent> {
    let asked = events
        .last()
        .is_some_and(|e| matches!(e.body, UxEventBody::ResyncRequired { .. }));
    if asked || reduce_all(current, &events).is_ok_and(|r| &r == next) {
        return events;
    }
    next.seq = current.seq + 1;
    vec![UxEvent {
        run_id: current.run_id.clone(),
        seq: next.seq,
        at: next.at,
        body: resync("engine_diff"),
    }]
}

fn resync(reason: &str) -> UxEventBody {
    UxEventBody::ResyncRequired {
        reason: reason.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::uxview::snapshot;
    use orch_contract::Counters;

    fn base() -> Snapshot {
        let db = tempfile::tempdir().expect("tempdir");
        let mut conn = orch_store::open(db.path().join("orch.db")).expect("open");
        orch_store::migrate(&mut conn).expect("migrate");
        let facts = EngineFacts::new("run-1", 10.0);
        snapshot(&conn, &facts, 20.0, &mut TodoVersions::new()).expect("snapshot")
    }

    fn event(seq: i64, body: UxEventBody) -> UxEvent {
        UxEvent {
            run_id: "run-1".to_owned(),
            seq,
            at: 30.0,
            body,
        }
    }

    #[test]
    fn events_that_reach_the_next_snapshot_pass() {
        let current = base();
        let mut next = current.clone();
        next.counters.running = 2;
        next.seq = 1;
        next.at = 30.0;
        let counters = Counters {
            running: 2,
            ..current.counters.clone()
        };
        let sent = vec![event(1, UxEventBody::Counters { counters })];
        assert_eq!(checked(&current, sent.clone(), &mut next), sent);
        assert_eq!(next.seq, 1);
    }

    #[test]
    fn events_that_miss_a_change_become_one_resync() {
        let current = base();
        let mut next = current.clone();
        next.counters.running = 2;
        next.counters.held = 1;
        next.seq = 2;
        next.at = 30.0;
        let counters = Counters {
            running: 2,
            ..current.counters.clone()
        };
        let sent = vec![
            event(1, UxEventBody::Counters { counters }),
            event(2, UxEventBody::Heartbeat {}),
        ];
        let out = checked(&current, sent, &mut next);
        assert_eq!(
            out,
            [event(
                1,
                UxEventBody::ResyncRequired {
                    reason: "engine_diff".to_owned()
                }
            )]
        );
        assert_eq!(next.seq, 1, "the resync is the one event sent");
    }

    #[test]
    fn a_heartbeat_raises_only_seq_and_is_kept_for_catching_up() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("orch.db");
        let mut conn = orch_store::open(&path).expect("open");
        orch_store::migrate(&mut conn).expect("migrate");
        let facts = EngineFacts::new("run-1", 10.0);
        let mut feed = Feed::start(&conn, &facts, 20.0).expect("start");
        let before = feed.snapshot().clone();
        // A clock behind the feed's does not take its time back.
        feed.beat(5.0);
        feed.beat(25.0);
        let Catchup::Events(sent) = feed.since(0) else {
            panic!("the heartbeats are kept");
        };
        assert_eq!(
            sent.iter().map(|e| (e.seq, e.at)).collect::<Vec<_>>(),
            [(1, 20.0), (2, 25.0)]
        );
        assert!(sent.iter().all(|e| e.body == UxEventBody::Heartbeat {}));
        assert_eq!(feed.seq(), 2);
        assert_eq!(
            reduce_all(&before, &sent).expect("reduce"),
            *feed.snapshot()
        );
        // Nothing else changed, so a refresh sends nothing after them.
        assert_eq!(feed.refresh(&conn, &facts, 26.0).expect("refresh"), 0);
    }

    #[test]
    fn external_stop_committed_mid_start_is_picked_up_on_refresh() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("orch.db");
        let mut conn_a = orch_store::open(&path).expect("open a");
        orch_store::migrate(&mut conn_a).expect("migrate");
        let conn_b = orch_store::open(&path).expect("open b");
        let facts = EngineFacts::new("run-1", 10.0);

        let mut feed = Feed::start_with(&conn_a, &facts, 20.0, |conn, f, now, versions| {
            // 1. Initial read sees no stops yet.
            let initial = snapshot(conn, f, now, versions)?;
            assert!(initial.todo.decide_now.is_empty());
            // 2. While `start` is still running (before a later query like merges count),
            // another connection commits a full stop, and connection A observes the new WAL
            // state during a subsequent query inside `start`.
            let inserted = conn_b
                .execute(
                    "INSERT INTO stops(scope, target, created_at) VALUES ('all', NULL, 5.0)",
                    [],
                )
                .map_err(StoreError::from)?;
            assert_eq!(inserted, 1);
            let _merges: i64 = conn
                .query_row("SELECT COUNT(*) FROM merges", [], |r| r.get(0))
                .map_err(StoreError::from)?;
            Ok(initial)
        })
        .expect("start");

        // 3. Same day, same facts: the next refresh must see the concurrent stop and converge
        // to a freshly built snapshot from the same connection.
        let sent = feed.refresh(&conn_a, &facts, 21.0).expect("refresh 1");
        assert!(sent > 0, "concurrent stop during start must emit events");
        let decide_ids: Vec<&str> = feed
            .snapshot()
            .todo
            .decide_now
            .iter()
            .map(|i| i.item_id.as_str())
            .collect();
        assert_eq!(decide_ids, ["resume_all:all"]);

        let mut direct_facts = facts.clone();
        direct_facts.seq = feed.seq();
        let direct = snapshot(&conn_a, &direct_facts, 21.0, &mut TodoVersions::new())
            .expect("direct snapshot");
        assert_eq!(feed.snapshot(), &direct);

        // Once caught up, a follow-up refresh with no further writes sends nothing.
        assert_eq!(feed.refresh(&conn_a, &facts, 22.0).expect("refresh 2"), 0);
    }
}
