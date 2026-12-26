//! The pure reducer `reduce(snapshot, event) -> snapshot` (DESIGN.md §27.6). The TUI and the Mock
//! engine apply events with it, and the coupling tests check that snapshot N plus the events
//! after it equals the next snapshot the engine sends. So it refuses, instead of guessing, any
//! event that does not follow from the snapshot: another run, a skipped or repeated `seq`, a row
//! it does not have. The caller then asks for a fresh `snapshot` (§27.6 "이어 받기").

use std::fmt;

use crate::{
    Banner, GoalPhase, LimitRow, Phase0Session, PrepareProgress, Snapshot, StepStatus, TodoItem,
    Urgency, UxEvent, UxEventBody,
};

/// Why an event cannot be applied. Every case means: fetch a new snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ReduceError {
    /// The engine asked for it (`resync_required`).
    Resync { reason: String },
    /// The event is from another engine run.
    OtherRun { snapshot: String, event: String },
    /// The event's `seq` is not the snapshot's `seq + 1`. `got <= have` is a repeat, more is a gap.
    Seq { have: i64, got: i64 },
    /// The event names a goal, card, to-do item or phase-0 session the snapshot does not have.
    Unknown { what: &'static str, id: String },
    /// `goal_phase.prev` is not the goal's phase in the snapshot.
    PhaseMismatch {
        goal_id: String,
        have: GoalPhase,
        prev: GoalPhase,
    },
    /// A `goal_upsert` would change the phase of a goal the snapshot has. Only `goal_phase`
    /// moves a goal: it checks `prev` and keeps the phase-0 session in step.
    PhaseViaUpsert {
        goal_id: String,
        have: GoalPhase,
        got: GoalPhase,
    },
    /// `activity` for an attempt that is neither the card's attempt nor its arena peer.
    OtherAttempt { card_id: String, attempt_id: String },
    /// A `todo_upsert` older than the item it would replace.
    StaleItem {
        item_id: String,
        have: i64,
        got: i64,
    },
}

impl fmt::Display for ReduceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Resync { reason } => write!(f, "the engine asks for a resync: {reason}"),
            Self::OtherRun { snapshot, event } => {
                write!(f, "event from run {event}, snapshot from run {snapshot}")
            }
            Self::Seq { have, got } => write!(f, "snapshot is at seq {have}, event has seq {got}"),
            Self::Unknown { what, id } => write!(f, "no {what} {id} in the snapshot"),
            Self::PhaseMismatch {
                goal_id,
                have,
                prev,
            } => write!(
                f,
                "goal {goal_id} is {} in the snapshot, the event says it was {}",
                have.as_str(),
                prev.as_str()
            ),
            Self::PhaseViaUpsert { goal_id, have, got } => write!(
                f,
                "goal {goal_id} is {} in the snapshot, a goal_upsert would make it {}; a phase \
                 change comes as goal_phase",
                have.as_str(),
                got.as_str()
            ),
            Self::OtherAttempt {
                card_id,
                attempt_id,
            } => write!(
                f,
                "activity of attempt {attempt_id}, not one of card {card_id}"
            ),
            Self::StaleItem { item_id, have, got } => {
                write!(
                    f,
                    "to-do item {item_id} is at version {have}, event has {got}"
                )
            }
        }
    }
}

impl std::error::Error for ReduceError {}

/// Phases in which a goal is still on screens 0 to 3 and so has a `phase0` session (§27.3
/// `Snapshot.phase0`). A `goal_phase` to any other phase drops the session.
#[must_use]
pub fn is_phase0(phase: GoalPhase) -> bool {
    matches!(
        phase,
        GoalPhase::Intake
            | GoalPhase::Questioning
            | GoalPhase::Blueprint
            | GoalPhase::Preparing
            | GoalPhase::PrepFailed
            | GoalPhase::Planning
            | GoalPhase::Launching
    )
}

/// Apply one event. On success the result has the event's `seq` and `at`; on error the snapshot
/// is unchanged (it is borrowed) and the caller should resync. After the event, every banner
/// that has expired by the event's `at` leaves the snapshot ([`prune_expired_banners`]).
///
/// A `goal_upsert` keeps the phase of a goal the snapshot has: only `goal_phase` moves a goal,
/// because only it checks `prev` and keeps the goal's phase-0 session in step.
///
/// Signals whose lasting content arrives in other events change only `seq` and `at`: the quality
/// signals (§27.6), `receipt` (its banner comes as `banner`), `merged` (as `card_upsert` and
/// `counters`), `landing` and `undo` (as `goal_upsert`, `todo_upsert` and `banner`).
///
/// A signal must still name a goal the snapshot has (`receipt`, `merged`, `landing`, `undo`,
/// `proof_ready`, `arena_started`, `arena_decided`): §27.1 bounds only the snapshot's cards and no
/// event removes a goal. So must the card of `premise_review_started` and `arena_started`, which
/// are sent while the card is unfinished. Not checked, because the engine may send them after
/// the row left the snapshot or before it arrives: `merged.card_id` (a goal cancel can drop the
/// card while its merge still settles), `arena_decided.card_id` (`arena_pick` may come after the
/// merge, when the card has left the last-20-merges window), `receipt.affected_cards`,
/// `arena_decided.graft_card_id`, `proof_ready.card_id` and attempt ids.
pub fn reduce(snapshot: &Snapshot, event: &UxEvent) -> Result<Snapshot, ReduceError> {
    if let UxEventBody::ResyncRequired { reason } = &event.body {
        return Err(ReduceError::Resync {
            reason: reason.clone(),
        });
    }
    if event.run_id != snapshot.run_id {
        return Err(ReduceError::OtherRun {
            snapshot: snapshot.run_id.clone(),
            event: event.run_id.clone(),
        });
    }
    if snapshot.seq.checked_add(1) != Some(event.seq) {
        return Err(ReduceError::Seq {
            have: snapshot.seq,
            got: event.seq,
        });
    }
    let mut s = snapshot.clone();
    apply(&mut s, &event.body)?;
    s.seq = event.seq;
    s.at = event.at;
    prune_expired_banners(&mut s, event.at);
    Ok(s)
}

/// Drop every banner whose `expires_at` is at or before `at` (DESIGN.md §27.3 `Banner`, §27.6):
/// at its `expires_at` a banner has expired, as a confirm challenge has (§27.5). A banner
/// without `expires_at` stays until the engine sends it again with one; the engine removes a
/// banner by sending it with `expires_at` = now.
///
/// [`reduce`] calls it after every event with the event's `at`, never a wall clock, so the
/// result does not depend on when or where the events are applied. The engine calls it on every
/// snapshot it builds, with the `at` of the snapshot's last event (`seq`), so that snapshot N
/// plus the events after it still equals snapshot N+1 (§27.6).
pub fn prune_expired_banners(snapshot: &mut Snapshot, at: f64) {
    snapshot.banners.retain(|b| !expired(b, at));
}

fn expired(banner: &Banner, at: f64) -> bool {
    banner.expires_at.is_some_and(|t| t <= at)
}

/// Apply events in order, stopping at the first that does not apply.
pub fn reduce_all<'a, I>(snapshot: &Snapshot, events: I) -> Result<Snapshot, ReduceError>
where
    I: IntoIterator<Item = &'a UxEvent>,
{
    let mut s = snapshot.clone();
    for e in events {
        s = reduce(&s, e)?;
    }
    Ok(s)
}

fn unknown(what: &'static str, id: &str) -> ReduceError {
    ReduceError::Unknown {
        what,
        id: id.to_owned(),
    }
}

/// Replace the element with the same key, or append.
fn upsert<T>(rows: &mut Vec<T>, row: T, same: impl Fn(&T, &T) -> bool) {
    match rows.iter_mut().find(|r| same(r, &row)) {
        Some(r) => *r = row,
        None => rows.push(row),
    }
}

fn apply(s: &mut Snapshot, body: &UxEventBody) -> Result<(), ReduceError> {
    match body {
        UxEventBody::EngineHealth { engine } => s.engine = engine.clone(),
        UxEventBody::ModesChanged { modes } => s.modes = modes.clone(),
        UxEventBody::Orchestration { orchestration } => s.orchestration = orchestration.clone(),
        UxEventBody::Counters { counters } => s.counters = counters.clone(),
        UxEventBody::Limits { limits } => s.limits.clone_from(limits),
        UxEventBody::LimitUpsert { limit } => {
            upsert(&mut s.limits, limit.clone(), |a: &LimitRow, b| {
                a.account == b.account && a.window == b.window
            });
        }
        UxEventBody::Places { places } => s.places.clone_from(places),
        UxEventBody::GoalUpsert { goal } => {
            if let Some(held) = s.goals.iter().find(|g| g.goal_id == goal.goal_id)
                && held.phase != goal.phase
            {
                return Err(ReduceError::PhaseViaUpsert {
                    goal_id: goal.goal_id.clone(),
                    have: held.phase,
                    got: goal.phase,
                });
            }
            upsert(&mut s.goals, goal.clone(), |a, b| a.goal_id == b.goal_id);
        }
        UxEventBody::GoalPhase {
            goal_id,
            phase,
            prev,
        } => goal_phase(s, goal_id, *phase, *prev)?,
        UxEventBody::CardUpsert { card } => {
            upsert(&mut s.cards, card.clone(), |a, b| a.card_id == b.card_id);
        }
        UxEventBody::CardRemoved { card_id } => {
            let before = s.cards.len();
            s.cards.retain(|c| &c.card_id != card_id);
            if s.cards.len() == before {
                return Err(unknown("card", card_id));
            }
        }
        UxEventBody::Activity {
            card_id,
            attempt_id,
            line,
        } => {
            let card = s
                .cards
                .iter_mut()
                .find(|c| &c.card_id == card_id)
                .ok_or_else(|| unknown("card", card_id))?;
            let ours = card.attempt_id.as_ref() == Some(attempt_id)
                || card.arena_peer.as_ref() == Some(attempt_id);
            if !ours {
                return Err(ReduceError::OtherAttempt {
                    card_id: card_id.clone(),
                    attempt_id: attempt_id.clone(),
                });
            }
            card.activity = Some(line.clone());
        }
        UxEventBody::TodoUpsert { item } => todo_upsert(s, item)?,
        UxEventBody::TodoRemoved { item_id } => {
            let before = s.todo.decide_now.len() + s.todo.fyi.len();
            s.todo.decide_now.retain(|i| &i.item_id != item_id);
            s.todo.fyi.retain(|i| &i.item_id != item_id);
            if s.todo.decide_now.len() + s.todo.fyi.len() == before {
                return Err(unknown("to-do item", item_id));
            }
        }
        UxEventBody::Phase0Update { session } => {
            upsert(&mut s.phase0, session.clone(), |a: &Phase0Session, b| {
                a.goal_id == b.goal_id
            });
        }
        UxEventBody::Countdown {
            goal_id,
            deadline_at,
            ..
        } => session(s, goal_id)?.countdown_deadline = *deadline_at,
        UxEventBody::PrepareProgress {
            goal_id,
            step,
            status,
            detail,
            suites_left_out,
        } => {
            let prepare = session(s, goal_id)?
                .prepare
                .get_or_insert_with(|| PrepareProgress {
                    steps: Vec::new(),
                    failed_detail: None,
                    log_tail: Vec::new(),
                    skipped_detail: None,
                    suites_left_out: None,
                });
            match prepare.steps.iter_mut().find(|(st, _)| st == step) {
                Some(entry) => entry.1 = *status,
                None => prepare.steps.push((*step, *status)),
            }
            match status {
                StepStatus::Failed => prepare.failed_detail.clone_from(detail),
                // Without a reason it says nothing new of the step that had one.
                StepStatus::Skipped if detail.is_some() => {
                    prepare.skipped_detail.clone_from(detail);
                }
                _ => {}
            }
            if suites_left_out.is_some() {
                prepare.suites_left_out.clone_from(suites_left_out);
            }
        }
        UxEventBody::M1PreviewReady { goal_id, .. } => goal(s, goal_id)?.preview_ready = true,
        UxEventBody::BriefingReady {
            briefing_id,
            goal_id,
            ..
        } => {
            if let Some(goal_id) = goal_id {
                goal(s, goal_id)?.briefing_id = Some(briefing_id.clone());
            }
            s.unread_briefings = s.unread_briefings.saturating_add(1);
        }
        UxEventBody::Banner { banner } => {
            upsert(&mut s.banners, banner.clone(), |a: &Banner, b| {
                a.banner_id == b.banner_id
            });
        }
        // Signals: nothing to keep beyond seq and at, but the goal and card they are about must
        // be in the snapshot (see `reduce` for which ids are checked and why).
        UxEventBody::Receipt { goal_id, .. }
        | UxEventBody::Merged { goal_id, .. }
        | UxEventBody::Landing { goal_id, .. }
        | UxEventBody::Undo { goal_id, .. }
        | UxEventBody::ProofReady { goal_id, .. }
        | UxEventBody::ArenaDecided { goal_id, .. } => has_goal(s, goal_id)?,
        UxEventBody::ArenaStarted {
            goal_id, card_id, ..
        } => {
            has_goal(s, goal_id)?;
            has_card(s, card_id)?;
        }
        UxEventBody::PremiseReviewStarted { card_id, .. } => has_card(s, card_id)?,
        UxEventBody::Heartbeat {} | UxEventBody::LessonSuggested { .. } => {}
        // Handled in `reduce` before any change.
        UxEventBody::ResyncRequired { reason } => {
            return Err(ReduceError::Resync {
                reason: reason.clone(),
            });
        }
    }
    Ok(())
}

fn has_goal(s: &Snapshot, goal_id: &str) -> Result<(), ReduceError> {
    if s.goals.iter().any(|g| g.goal_id == goal_id) {
        Ok(())
    } else {
        Err(unknown("goal", goal_id))
    }
}

fn has_card(s: &Snapshot, card_id: &str) -> Result<(), ReduceError> {
    if s.cards.iter().any(|c| c.card_id == card_id) {
        Ok(())
    } else {
        Err(unknown("card", card_id))
    }
}

fn goal<'s>(s: &'s mut Snapshot, goal_id: &str) -> Result<&'s mut crate::GoalRow, ReduceError> {
    s.goals
        .iter_mut()
        .find(|g| g.goal_id == goal_id)
        .ok_or_else(|| unknown("goal", goal_id))
}

fn session<'s>(s: &'s mut Snapshot, goal_id: &str) -> Result<&'s mut Phase0Session, ReduceError> {
    s.phase0
        .iter_mut()
        .find(|p| p.goal_id == goal_id)
        .ok_or_else(|| unknown("phase-0 session", goal_id))
}

/// The goal row must exist and be in `prev`. Its phase-0 session, if any, follows; it is dropped
/// when the goal leaves screens 0 to 3.
fn goal_phase(
    s: &mut Snapshot,
    goal_id: &str,
    phase: GoalPhase,
    prev: GoalPhase,
) -> Result<(), ReduceError> {
    let row = goal(s, goal_id)?;
    if row.phase != prev {
        return Err(ReduceError::PhaseMismatch {
            goal_id: goal_id.to_owned(),
            have: row.phase,
            prev,
        });
    }
    row.phase = phase;
    if is_phase0(phase) {
        if let Some(p) = s.phase0.iter_mut().find(|p| p.goal_id == goal_id) {
            p.phase = phase;
        }
    } else {
        s.phase0.retain(|p| p.goal_id != goal_id);
    }
    Ok(())
}

/// Replace in place when the urgency is unchanged, otherwise move to the end of the other list;
/// a new item goes to the end of its list. A lower `version` than the one held is refused.
fn todo_upsert(s: &mut Snapshot, item: &TodoItem) -> Result<(), ReduceError> {
    let lists = [&s.todo.decide_now, &s.todo.fyi];
    let held = lists
        .iter()
        .flat_map(|l| l.iter())
        .find(|i| i.item_id == item.item_id);
    if let Some(old) = held
        && item.version < old.version
    {
        return Err(ReduceError::StaleItem {
            item_id: item.item_id.clone(),
            have: old.version,
            got: item.version,
        });
    }
    let (own, other) = match item.urgency {
        Urgency::DecideNow => (&mut s.todo.decide_now, &mut s.todo.fyi),
        Urgency::Fyi => (&mut s.todo.fyi, &mut s.todo.decide_now),
    };
    other.retain(|i| i.item_id != item.item_id);
    upsert(own, item.clone(), |a, b| a.item_id == b.item_id);
    Ok(())
}
