//! Why each unfinished card is not moving, from one fixed list.
//!
//! It asks the questions the manager asks before it takes a card on, of the database alone, so
//! that the screens can say what the manager would not do. [`Stall::Next`] is the one answer
//! that explains nothing: the manager takes such a card on at a next step, so with nothing
//! running, a card that stays in it has stalled unexplained.

use std::collections::{BTreeMap, HashMap, HashSet};

use orch_contract::{StallClass, StallCode, StallReason};
use orch_store::read::{self, CardFilter, CardRow, StopRow};
use orch_store::routes::Unavailable;
use orch_store::{Connection, StoreError, work};

use super::codec::{card_from_row, enum_text};
use super::judging::single::{self, Judged};
use super::{applied, backpressure, claim, engine, oneway, premise, rules};
use crate::mergeq;
use crate::model::{Card, CardKind, CardState, HoldKind, kind_str};
use crate::router;

/// The `kv` key under which the manager keeps why it last could not start a ready card, when
/// the database does not show it otherwise.
#[must_use]
pub fn dispatch_block_key(repo: &str) -> String {
    format!("repo:{repo}:dispatch_block")
}

/// The applied workers of builds, and their judges.
pub(crate) fn build_routes(
    conn: &Connection,
) -> Option<(Vec<router::Offering>, Vec<router::Offering>)> {
    let config = applied::routes(conn, "build").ok()?;
    Some((config.workers, config.verifiers))
}

/// The note of a repository whose own tests cannot run on its main branch.
pub(super) const BASELINE_UNUSABLE: &str = "baseline_unusable";

/// The repositories whose baseline cannot run while a card waits to start in them, and since
/// when. The manager looks at a baseline again only for such a card.
///
/// # Errors
/// A database failure.
pub(crate) fn unusable_baselines(conn: &Connection) -> Result<Vec<(String, f64)>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT r.id, k.updated_at FROM repos r \
         JOIN kv k ON k.key = 'repo:' || r.id || ':dispatch_block' WHERE k.value = ?1 \
         AND EXISTS (SELECT 1 FROM cards c JOIN goals g ON g.id = c.goal_id \
         WHERE c.repo_id = r.id AND c.state = 'ready' AND g.state = 'active')",
    )?;
    let rows = stmt.query_map([serde_json::json!(BASELINE_UNUSABLE).to_string()], |r| {
        Ok((r.get(0)?, r.get(1)?))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The `kv` key under which the manager keeps why this card alone could not go on.
#[must_use]
pub fn card_block_key(card: &str) -> String {
    format!("card:{card}:dispatch_block")
}

/// What the manager notes under [`merge_block_key`] while an undo a person asked for runs its
/// checks: it is made for the main there is now.
pub(super) const UNDO_CHECKS: &str = "undo_checks";

/// The `kv` key under which the manager keeps why the repository's merge queue waits.
#[must_use]
pub fn merge_block_key(repo: &str) -> String {
    format!("repo:{repo}:merge_block")
}

/// The reason a card is where it is.
#[derive(Clone, Debug, PartialEq)]
pub enum Stall {
    /// A worker is on it.
    Running,
    /// A person decides; the card's hold keeps the reason.
    Held(HoldKind),
    /// Held for a person because this card, which it waited for, was skipped. No worker
    /// reported anything.
    DependencySkipped(String),
    /// A full stop or a stop of this card.
    Stopped,
    /// The person paused the queue.
    Paused,
    /// The queue paused itself when the screen that held its lease was lost (§26.6).
    LeaseLost,
    /// Its goal is not being worked on.
    GoalNotActive,
    /// Backing off after a failure, until this time.
    Retry { until: f64 },
    /// Waits for this card to merge.
    Dependency(String),
    /// A test card that merges with its builds. `None` when it has no build left.
    AwaitsBuild(Option<String>),
    /// Another card of its lineage is held.
    LineageHeld,
    /// Waits for this card, of its lineage or of overlapping paths, to leave review.
    Behind(String),
    /// Every route it could use is off, resting after infra failures, out of quota or down to
    /// the share that is kept.
    NoRoute,
    /// No model but the one that builds is left to judge, and the person has not accepted
    /// that for the goal (§8.4, §23.1).
    NoCrossVerifier,
    /// Too many changes wait to be merged.
    MergeQueueFull,
    /// As many workers run as the person set (§7.4): it waits for one of them to end.
    WorkerLimit,
    /// The person switched the Mac off for workers (`hosts.toml`).
    MacOff,
    /// Merging waits for the checks of an undo a person asked for.
    UndoChecks,
    /// A person has to let its hard-to-undo change merge (§25.5).
    OneWayReview,
    /// It asked for a package and waits for the environment.
    WaitingEnv,
    /// What the manager noted: `environment_check_failed`, `baseline_unusable`,
    /// `worker_unavailable` or `admission` (memory or disk) keep it from starting, its checks
    /// or its judge, `merge_queue_stopped` keeps it from merging until main can be updated,
    /// and `repository_changed` keeps it from everything until a person resumes.
    Dispatch(String),
    /// Its stored definition cannot be read.
    Unreadable,
    /// Nothing is in its way: its turn comes at a next step.
    Next,
}

impl Stall {
    /// A fixed code, `<whose matter it is>:<reason> [id or time]`: `environment` for the
    /// machine, the accounts and the tools, `implementation` for work that failed, `card` for
    /// what the card asks, `order` for waiting on other work and `person` for a person's own
    /// choice.
    #[must_use]
    pub fn code(&self) -> String {
        match self {
            Self::Running => "working".into(),
            Self::Held(kind) => {
                let class = match kind {
                    HoldKind::Strikes => "implementation",
                    HoldKind::Infra => "environment",
                    HoldKind::Overlap => "order",
                    HoldKind::HumanUndo | HoldKind::OneWay => "person",
                    _ => "card",
                };
                format!("{class}:held_{}", enum_text(kind))
            }
            Self::DependencySkipped(id) => format!("card:dependency_skipped {id}"),
            Self::Stopped => "person:stopped".into(),
            Self::Paused => "person:paused".into(),
            Self::LeaseLost => "environment:lease_lost".into(),
            Self::GoalNotActive => "order:goal_not_active".into(),
            Self::Retry { until } => format!("environment:retry_at {until:.0}"),
            Self::Dependency(id) => format!("order:dependency {id}"),
            Self::AwaitsBuild(Some(id)) => format!("order:awaits_build {id}"),
            Self::AwaitsBuild(None) => "card:no_build".into(),
            Self::LineageHeld => "order:lineage_held".into(),
            Self::Behind(id) => format!("order:behind {id}"),
            Self::NoRoute => "environment:no_route".into(),
            Self::NoCrossVerifier => "environment:no_cross_verifier".into(),
            Self::MergeQueueFull => "order:merge_queue_full".into(),
            Self::WorkerLimit => "order:worker_limit".into(),
            Self::MacOff => "person:mac_off".into(),
            Self::UndoChecks => "order:undo_checks".into(),
            Self::OneWayReview => "person:one_way_review".into(),
            Self::WaitingEnv => "environment:waiting_env".into(),
            Self::Dispatch(why) => format!("environment:{why}"),
            Self::Unreadable => "card:unreadable".into(),
            Self::Next => "order:next_step".into(),
        }
    }
}

impl Stall {
    /// [`Self::code`] as `CardRow.stall` has it (DESIGN.md §27.3). `None` for a card that a
    /// worker is on or whose turn is next.
    #[must_use]
    pub fn reason(&self) -> Option<StallReason> {
        let other = |word: &str| StallCode::Other(word.to_owned());
        let reason = match self {
            Self::Running | Self::Next => return None,
            Self::Held(kind) => match kind {
                HoldKind::Strikes => StallCode::HeldStrikes,
                HoldKind::Infra => StallCode::HeldInfra,
                HoldKind::Overlap => StallCode::HeldOverlap,
                HoldKind::HumanUndo => StallCode::HeldHumanUndo,
                HoldKind::OneWay => StallCode::HeldOneWay,
                HoldKind::Blocked => StallCode::HeldBlocked,
                _ => StallCode::HeldCardProblem,
            },
            Self::DependencySkipped(_) => StallCode::DependencySkipped,
            Self::Stopped => StallCode::Stopped,
            Self::Paused => StallCode::Paused,
            Self::LeaseLost => StallCode::LeaseLost,
            Self::GoalNotActive => StallCode::GoalNotActive,
            Self::Retry { .. } => StallCode::RetryAt,
            Self::Dependency(_) => StallCode::Dependency,
            Self::AwaitsBuild(Some(_)) => StallCode::AwaitsBuild,
            Self::AwaitsBuild(None) => StallCode::NoBuild,
            Self::LineageHeld => StallCode::LineageHeld,
            Self::Behind(_) => StallCode::Behind,
            Self::NoRoute => StallCode::NoRoute,
            Self::NoCrossVerifier => StallCode::NoCrossVerifier,
            Self::MergeQueueFull => StallCode::MergeQueueFull,
            Self::WorkerLimit => StallCode::WorkerLimit,
            Self::MacOff => StallCode::MacOff,
            Self::UndoChecks => StallCode::UndoChecks,
            Self::OneWayReview => StallCode::OneWayReview,
            Self::WaitingEnv => StallCode::WaitingEnv,
            Self::Dispatch(why) => match why.as_str() {
                "environment_check_failed" => StallCode::EnvironmentCheckFailed,
                BASELINE_UNUSABLE => StallCode::BaselineUnusable,
                "worker_unavailable" => StallCode::WorkerUnavailable,
                "admission" => StallCode::Admission,
                "merge_queue_stopped" => StallCode::MergeQueueStopped,
                crate::control::REPOSITORY_CHANGED_REASON => StallCode::RepoChanged,
                why => other(why),
            },
            Self::Unreadable => StallCode::Unreadable,
        };
        let blocked_by = match self {
            Self::DependencySkipped(id)
            | Self::Dependency(id)
            | Self::AwaitsBuild(Some(id))
            | Self::Behind(id) => Some(id.clone()),
            _ => None,
        };
        // Its own words name what the contract has none for: the machine.
        let class = reason.class().unwrap_or(StallClass::Environment);
        Some(StallReason {
            class,
            reason,
            blocked_by,
        })
    }

    /// Whether the manager takes the card on without a person, now or later. One that waits
    /// for another card does not count: that other card does if it goes on. `limit_ends`:
    /// an account's limit that is used up now has a reset ahead.
    pub(crate) fn goes_on(&self, limit_ends: bool) -> bool {
        match self {
            // The checks of an undo end by themselves.
            Self::Running | Self::Retry { .. } | Self::UndoChecks | Self::Next => true,
            Self::NoRoute => limit_ends,
            // Room for a worker comes back, and main is tried again (§9.1).
            Self::Dispatch(why) => matches!(why.as_str(), "admission" | "merge_queue_stopped"),
            Self::Held(_)
            | Self::DependencySkipped(_)
            | Self::Stopped
            | Self::Paused
            | Self::LeaseLost
            | Self::GoalNotActive
            | Self::Dependency(_)
            | Self::AwaitsBuild(_)
            | Self::LineageHeld
            | Self::Behind(_)
            | Self::NoCrossVerifier
            | Self::MergeQueueFull
            | Self::WorkerLimit
            | Self::OneWayReview
            | Self::MacOff
            | Self::WaitingEnv
            | Self::Unreadable => false,
        }
    }
}

/// A card's reason and when the card last changed.
#[derive(Clone, Debug, PartialEq)]
pub struct Stalled {
    pub why: Stall,
    pub since: f64,
}

/// The next time a reason changes with nothing written: a card's back-off, a verifier's
/// exclusion, a quota block or a route's rest running out, or a limit window starting anew.
///
/// # Errors
/// A database failure.
pub fn next_retry(conn: &Connection, now: f64) -> Result<Option<f64>, StoreError> {
    let mut stmt = conn.prepare("SELECT not_before, judge_excluded FROM card_retry")?;
    let mut rows = stmt.query([])?;
    let mut next: Option<f64> = None;
    while let Some(row) = rows.next()? {
        let excluded: String = row.get(1)?;
        let excluded: BTreeMap<String, f64> = serde_json::from_str(&excluded).unwrap_or_default();
        next = std::iter::once(row.get(0)?)
            .chain(excluded.into_values())
            .chain(next)
            .filter(|at| *at > now)
            .reduce(f64::min);
    }
    let reset: Option<f64> = conn.query_row(
        "SELECT MIN(exhausted_until) FROM limit_state WHERE exhausted_until > ?",
        [now],
        |r| r.get(0),
    )?;
    let tried = orch_store::routes::unavailable(conn, now)?.next_try();
    let window: Option<f64> = if orch_store::user_version(conn)? < 4 {
        None
    } else {
        conn.query_row(
            "SELECT MIN(resets_at) FROM quota_observations WHERE resets_at > ?",
            [now],
            |r| r.get(0),
        )?
    };
    let times = next.into_iter().chain(reset).chain(tried).chain(window);
    Ok(times.reduce(f64::min))
}

struct World<'a> {
    conn: &'a Connection,
    now: f64,
    paused: Option<Stall>,
    stops: Vec<StopRow>,
    unavailable: Unavailable,
}

/// The reason of every card that is neither merged nor cancelled.
///
/// # Errors
/// A database failure.
pub fn stalls(conn: &Connection, now: f64) -> Result<HashMap<String, Stalled>, StoreError> {
    let rows = read::list_cards(conn, CardFilter::default())?;
    let open: HashSet<&str> = rows
        .iter()
        .filter(|r| !matches!(r.state.as_str(), "merged" | "cancelled"))
        .map(|r| r.goal_id.as_str())
        .collect();
    if open.is_empty() {
        return Ok(HashMap::new());
    }
    let world = World {
        conn,
        now,
        paused: if crate::control::repository_changed(conn)? {
            Some(Stall::Dispatch(
                crate::control::REPOSITORY_CHANGED_REASON.to_owned(),
            ))
        } else {
            crate::control::pause_reason(conn)?.map(|reason| match reason.as_str() {
                crate::control::LEASE_LOST_PAUSE_REASON => Stall::LeaseLost,
                _ => Stall::Paused,
            })
        },
        stops: read::active_stops(conn)?,
        unavailable: applied::unavailable(conn, now)?,
    };
    let goals = read::list_goals(conn, None, None)?;
    let mut found = HashMap::new();
    let mut cards = Vec::new();
    for row in rows.iter().filter(|r| open.contains(r.goal_id.as_str())) {
        match card_from_row(row) {
            Ok(card) => cards.push((card, row)),
            Err(_) if !matches!(row.state.as_str(), "merged" | "cancelled") => {
                found.insert(row.id.clone(), stalled(Stall::Unreadable, row));
            }
            Err(_) => {}
        }
    }
    let all: Vec<Card> = cards.iter().map(|(c, _)| c.clone()).collect();
    for (card, row) in &cards {
        if matches!(card.state, CardState::Merged | CardState::Cancelled) {
            continue;
        }
        let active = goals
            .iter()
            .any(|g| g.id == card.goal_id && g.state == "active");
        let why = world.why(card, &all, active)?;
        found.insert(card.id.clone(), stalled(why, row));
    }
    Ok(found)
}

fn stalled(why: Stall, row: &CardRow) -> Stalled {
    Stalled {
        why,
        since: row.updated_at,
    }
}

impl World<'_> {
    fn why(&self, card: &Card, cards: &[Card], active: bool) -> Result<Stall, StoreError> {
        match card.state {
            CardState::Running => return Ok(Stall::Running),
            CardState::Held => {
                let lineage = read::get_lineage(self.conn, &card.lineage_id)?;
                let kind = card.hold_kind.unwrap_or_else(|| {
                    if lineage.is_some_and(|l| l.held) {
                        HoldKind::Strikes
                    } else {
                        HoldKind::CardProblem
                    }
                });
                if kind == HoldKind::Blocked
                    && let Some(gone) = self.skipped_dependency(&card.id)?
                {
                    return Ok(Stall::DependencySkipped(gone));
                }
                return Ok(Stall::Held(kind));
            }
            _ => {}
        }
        if !active {
            return Ok(Stall::GoalNotActive);
        }
        if self.stopped("card", &card.id) || card.state == CardState::Stopped {
            return Ok(Stall::Stopped);
        }
        // Checks go on while the queue is paused, unless the repository itself is why.
        if let Some(paused) = &self.paused
            && (matches!(paused, Stall::Dispatch(_))
                || !matches!(card.state, CardState::Checking | CardState::RedCheck))
        {
            return Ok(paused.clone());
        }
        let retry = work::get_card_retry(self.conn, &card.id)?.unwrap_or_default();
        if retry.not_before > self.now {
            return Ok(Stall::Retry {
                until: retry.not_before,
            });
        }
        let lineage_held =
            || read::get_lineage(self.conn, &card.lineage_id).map(|l| l.is_some_and(|l| l.held));
        let why = match card.state {
            CardState::Waiting => match rules::unmet_dependency(card, cards) {
                Some(id) => Some(Stall::Dependency(id.to_owned())),
                None => lineage_held()?.then_some(Stall::LineageHeld),
            },
            CardState::Ready => {
                // Ready before the card it needs was undone.
                if let Some(id) = rules::unmet_dependency(card, cards) {
                    Some(Stall::Dependency(id.to_owned()))
                } else if let Some(id) = premise::replanned(self.conn, &card.lineage_id)? {
                    // The card itself moves once its new plan is there.
                    (id != card.id).then_some(Stall::LineageHeld)
                } else if lineage_held()? {
                    Some(Stall::LineageHeld)
                } else if let Some(other) = in_the_way(card, cards) {
                    Some(Stall::Behind(other.to_owned()))
                } else {
                    self.ready(card, cards, &retry)?
                }
            }
            CardState::Pinned => awaits_build(card, cards),
            CardState::Judging => self.judging(card, &retry)?,
            CardState::Queued | CardState::Merging => {
                let goal: Vec<Card> = cards
                    .iter()
                    .filter(|c| c.goal_id == card.goal_id)
                    .cloned()
                    .collect();
                // Nothing merges while main cannot be updated, whatever else it waits for.
                match self.noted(&merge_block_key(&card.repo_id))? {
                    Some(Stall::Dispatch(why)) if why == UNDO_CHECKS => Some(Stall::UndoChecks),
                    Some(why) => Some(why),
                    None if oneway::asks(self.conn, &card.goal_id, &card.id)?.is_some() => {
                        Some(Stall::OneWayReview)
                    }
                    None => match mergeq::merge_blockers(card, &goal).into_iter().next() {
                        Some(id) => Some(Stall::Dependency(id)),
                        None => self.noted(&card_block_key(&card.id))?,
                    },
                }
            }
            CardState::Checking | CardState::RedCheck => self.noted(&card_block_key(&card.id))?,
            CardState::WaitingEnv => Some(Stall::WaitingEnv),
            _ => None,
        };
        Ok(why.unwrap_or(Stall::Next))
    }

    /// The judge's own choice of verifier (judging.rs, `review`), asked without judging: one
    /// that is on, not set aside and not the model that built the card.
    fn judging(&self, card: &Card, retry: &work::CardRetry) -> Result<Option<Stall>, StoreError> {
        let Ok(config) = applied::routes(self.conn, kind_str(card.spec.kind)) else {
            return Ok(None);
        };
        let Some(attempt) = read::list_attempts_for_card(self.conn, &card.id)?.pop() else {
            return Ok(None);
        };
        let saved = read::kv_get(self.conn, &format!("attempt:{}:builder", attempt.id))?;
        let requested = match &saved {
            Some(saved) => saved
                .get("model_vendor")
                .and_then(|v| v.as_str())
                .zip(saved.get("model").and_then(|v| v.as_str())),
            None => config
                .all
                .iter()
                .find(|o| o.id == attempt.offering_id)
                .map(|o| (o.model_vendor.as_str(), o.model.as_str())),
        };
        let (vendor, model) = requested.unwrap_or_default();
        let mut builds = Vec::new();
        let served = attempt
            .served_model
            .as_deref()
            .or_else(|| saved.as_ref()?.get("served_model")?.as_str());
        if let Some(served) = served.filter(|m| !m.is_empty()) {
            builds.push((vendor, served));
        }
        if !model.is_empty() {
            builds.push((vendor, model));
        }
        let judged = self.judged(card, &builds, &config.verifiers)?;
        if judged == Judged::Ask {
            return Ok(Some(Stall::NoCrossVerifier));
        }
        let independent = |verifiers: &[&router::Offering]| {
            router::select_verify(verifiers.iter().copied(), &builds).is_some_and(|(_, rank)| {
                judged == Judged::Same || rank != router::Diversity::SameModelFresh
            })
        };
        let on: Vec<_> = config
            .verifiers
            .iter()
            .filter(|v| self.available(v))
            .collect();
        let aside = |v: &router::Offering| {
            retry
                .judge_excluded
                .get(&v.id)
                .copied()
                .filter(|until| *until > self.now)
        };
        let usable: Vec<_> = on.iter().copied().filter(|v| aside(v).is_none()).collect();
        if independent(&usable) {
            return self.noted(&card_block_key(&card.id));
        }
        Ok(Some(
            match on.iter().filter_map(|v| aside(v)).reduce(f64::min) {
                Some(until) if independent(&on) => Stall::Retry { until },
                _ => Stall::NoRoute,
            },
        ))
    }

    fn ready(
        &self,
        card: &Card,
        cards: &[Card],
        retry: &work::CardRetry,
    ) -> Result<Option<Stall>, StoreError> {
        if let Ok(mut config) = applied::routes(self.conn, kind_str(card.spec.kind)) {
            if !config.mac_enabled {
                return Ok(Some(Stall::MacOff));
            }
            let build = card.spec.kind == CardKind::Build;
            premise::add_reviewers(self.conn, card, &mut config)?;
            match claim::pinned(self.conn, card)? {
                Some(id) => config.workers.retain(|o| o.id == id),
                None => {
                    let off = &self.unavailable;
                    applied::keep_shares(
                        self.conn,
                        Some(&card.goal_id),
                        &mut config.workers,
                        &config.quota,
                        off,
                        self.now,
                    )?;
                }
            }
            let judged = routed(
                self.conn,
                card,
                &config.workers,
                &config.verifiers,
                retry,
                &self.stops,
                &self.unavailable,
            )?;
            if judged == Judged::Ask {
                return Ok(Some(Stall::NoCrossVerifier));
            }
            if !judged.possible() {
                return Ok(Some(Stall::NoRoute));
            }
            let policy = config
                .snapshot
                .files
                .get("policy.toml")
                .map_or("", String::as_str);
            if build && backpressure::blocked(self.conn, &card.repo_id, policy) != Some(false) {
                return Ok(Some(Stall::MergeQueueFull));
            }
            let running = cards.iter().filter(|c| c.state == CardState::Running);
            if config
                .max_workers
                .is_some_and(|max| running.count() >= max as usize)
            {
                return Ok(Some(Stall::WorkerLimit));
            }
        }
        // What stops every card of the repository, else what stopped this card alone. The
        // manager clears the first once its checks pass; a card's own note lasts until the
        // card starts.
        match self.noted(&dispatch_block_key(&card.repo_id))? {
            Some(why) => Ok(Some(why)),
            None => self.noted(&card_block_key(&card.id)),
        }
    }

    fn judged(
        &self,
        card: &Card,
        builds: &[(&str, &str)],
        verifiers: &[router::Offering],
    ) -> Result<Judged, StoreError> {
        single::judged(
            self.conn,
            &card.goal_id,
            builds,
            verifiers,
            &self.stops,
            &self.unavailable,
        )
    }

    fn skipped_dependency(&self, card: &str) -> Result<Option<String>, StoreError> {
        Ok(read::card_hold(self.conn, card)?
            .and_then(|h| h.facts)
            .filter(|f| {
                f.get("blocker").and_then(|v| v.as_str()) == Some(rules::DEPENDENCY_CANCELLED)
            })
            .and_then(|f| f.get("card").and_then(|v| v.as_str()).map(str::to_owned)))
    }

    fn noted(&self, key: &str) -> Result<Option<Stall>, StoreError> {
        Ok(read::kv_get(self.conn, key)?
            .and_then(|v| v.as_str().map(|why| Stall::Dispatch(why.to_owned()))))
    }

    fn stopped(&self, scope: &str, id: &str) -> bool {
        engine::stopped(&self.stops, scope, id)
    }

    fn available(&self, o: &router::Offering) -> bool {
        engine::offering_available(o, &self.stops, &self.unavailable)
    }
}

/// Who judges what one of `workers` that is on, and whose vendor has not refused the card,
/// would make of it (§8.4). A card that is no build needs no judge for its start, and
/// [`Judged::Later`] also says that no worker is there.
pub(super) fn routed(
    conn: &Connection,
    card: &Card,
    workers: &[router::Offering],
    verifiers: &[router::Offering],
    retry: &work::CardRetry,
    stops: &[read::StopRow],
    off: &Unavailable,
) -> Result<Judged, StoreError> {
    let mut found = Judged::Later;
    for o in workers {
        if !engine::offering_available(o, stops, off)
            || retry.blocked_vendors.contains(&o.model_vendor)
        {
            continue;
        }
        let judged = if card.spec.kind == CardKind::Build {
            let builds = [(o.model_vendor.as_str(), o.model.as_str())];
            single::judged(conn, &card.goal_id, &builds, verifiers, stops, off)?
        } else {
            Judged::Other
        };
        if judged.possible() {
            return Ok(judged);
        }
        if judged == Judged::Ask {
            found = judged;
        }
    }
    Ok(found)
}

/// The card that keeps a ready card from its turn: one in work or review that shares its
/// lineage or could write the same paths. A queued card that depends on the ready one does not:
/// the queue passes over it until that one is done, so each would wait for the other.
pub(super) fn in_the_way<'a>(card: &Card, cards: &'a [Card]) -> Option<&'a str> {
    cards
        .iter()
        .find(|c| {
            // The state first: most cards are merged, and the glob test is not cheap.
            c.repo_id == card.repo_id
                && matches!(
                    c.state,
                    CardState::Running
                        | CardState::Checking
                        | CardState::RedCheck
                        | CardState::Judging
                        | CardState::Queued
                        | CardState::Merging
                )
                && !(c.state == CardState::Queued
                    && rules::dependencies(c).any(|id| *id == card.id))
                && (c.lineage_id == card.lineage_id
                    || c.spec.owns_paths.iter().any(|p| {
                        card.spec
                            .owns_paths
                            .iter()
                            .any(|q| crate::protected::globs_may_overlap(p, q, true))
                    }))
        })
        .map(|c| c.id.as_str())
}

fn awaits_build(card: &Card, cards: &[Card]) -> Option<Stall> {
    if card.spec.end_to_end {
        return mergeq::e2e_gate(card, cards.iter().filter(|c| c.goal_id == card.goal_id))
            .ok()
            .and_then(|gate| gate.waiting_on.into_iter().next())
            .map(|id| Stall::AwaitsBuild(Some(id)));
    }
    let builds = rules::build_cards_of(card, cards);
    let unmerged = builds.iter().find(|b| b.state != CardState::Merged);
    match unmerged {
        Some(build) => Some(Stall::AwaitsBuild(Some(build.id.clone()))),
        None => builds.is_empty().then_some(Stall::AwaitsBuild(None)),
    }
}
