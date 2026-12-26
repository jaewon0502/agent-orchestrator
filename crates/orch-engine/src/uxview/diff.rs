//! The events that take one snapshot to the next (DESIGN.md §27.6), so that `reduce_all(prev,
//! diff(prev, next)) == next`. Rows keep their order: a row the next snapshot has in another
//! place, or a new row before an old one, is removed and sent again from that place on.

use std::collections::{HashMap, HashSet};

use orch_contract::{
    Banner, GoalPhase, GoalRow, Phase0Session, Snapshot, TodoItem, UxEventBody, is_phase0,
};

/// What no event can carry: the screen needs a new snapshot (`resync_required`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Unsent(pub &'static str);

/// The events from `prev` to `next`, in the order the reducer needs them.
///
/// # Errors
/// [`Unsent`] when a change has no event: a goal left (no event removes a goal), a new goal
/// came before one the screen has, recovery or the order of the phase-0 sessions changed, or
/// a briefing was read (`briefing_ready` only adds one).
pub(super) fn diff(prev: &Snapshot, next: &Snapshot) -> Result<Vec<UxEventBody>, Unsent> {
    if prev.recovery != next.recovery {
        return Err(Unsent("recovery"));
    }
    if prev.unread_briefings != next.unread_briefings {
        return Err(Unsent("banners"));
    }
    let mut out = Vec::new();
    if prev.places != next.places {
        out.push(UxEventBody::Places {
            places: next.places.clone(),
        });
    }
    if prev.engine != next.engine {
        out.push(UxEventBody::EngineHealth {
            engine: next.engine.clone(),
        });
    }
    if prev.modes != next.modes {
        out.push(UxEventBody::ModesChanged {
            modes: next.modes.clone(),
        });
    }
    if prev.orchestration != next.orchestration {
        out.push(UxEventBody::Orchestration {
            orchestration: next.orchestration.clone(),
        });
    }
    if prev.limits != next.limits {
        let mut seen_keys = HashSet::with_capacity(prev.limits.len());
        let unique_same_keys = prev.limits.len() == next.limits.len()
            && prev.limits.iter().zip(&next.limits).all(|(a, b)| {
                a.account == b.account
                    && a.window == b.window
                    && seen_keys.insert((a.account.as_str(), a.window.as_deref()))
            });
        if unique_same_keys {
            for (old, new) in prev.limits.iter().zip(&next.limits) {
                if old != new {
                    out.push(UxEventBody::LimitUpsert { limit: new.clone() });
                }
            }
        } else {
            out.push(UxEventBody::Limits {
                limits: next.limits.clone(),
            });
        }
    }
    goals(&prev.goals, &next.goals, &mut out)?;
    phase0_sessions(
        &prev.goals,
        &next.goals,
        &prev.phase0,
        &next.phase0,
        &mut out,
    )?;
    countdowns(&prev.phase0, &next.phase0, &mut out);
    sync(
        &prev.cards,
        &next.cards,
        |c| &c.card_id,
        |c| UxEventBody::CardUpsert { card: c.clone() },
        |id| UxEventBody::CardRemoved {
            card_id: id.to_owned(),
        },
        &mut out,
    );
    // An upsert into `decide_now` takes the row out of `fyi` (the reducer moves it), so the
    // `fyi` pass starts from what is left there.
    let now_ids: HashSet<&str> = next
        .todo
        .decide_now
        .iter()
        .map(|i| i.item_id.as_str())
        .collect();
    let fyi_left: Vec<TodoItem> = prev
        .todo
        .fyi
        .iter()
        .filter(|i| !now_ids.contains(i.item_id.as_str()))
        .cloned()
        .collect();
    for (old, new) in [
        (
            prev.todo.decide_now.as_slice(),
            next.todo.decide_now.as_slice(),
        ),
        (fyi_left.as_slice(), next.todo.fyi.as_slice()),
    ] {
        sync(
            old,
            new,
            |i| &i.item_id,
            |i| UxEventBody::TodoUpsert { item: i.clone() },
            |id| UxEventBody::TodoRemoved {
                item_id: id.to_owned(),
            },
            &mut out,
        );
    }
    if prev.counters != next.counters {
        out.push(UxEventBody::Counters {
            counters: next.counters.clone(),
        });
    }
    banners(prev, next, &mut out);
    Ok(out)
}

/// A countdown that starts, moves or stops, told apart from the session that carries it.
fn countdowns(prev: &[Phase0Session], next: &[Phase0Session], out: &mut Vec<UxEventBody>) {
    for new in next {
        let old = prev.iter().find(|s| s.goal_id == new.goal_id);
        let purpose = match new.phase {
            GoalPhase::Blueprint => "blueprint",
            GoalPhase::Launching => "launch",
            _ => continue,
        };
        if old.and_then(|s| s.countdown_deadline) != new.countdown_deadline {
            out.push(UxEventBody::Countdown {
                goal_id: new.goal_id.clone(),
                purpose: purpose.to_owned(),
                deadline_at: new.countdown_deadline,
            });
        }
    }
}

/// No event removes a banner: one that is gone is sent again as expired (§27.6). The new ones
/// go last, where `next` has them ([`super::Feed::refresh`]).
fn banners(prev: &Snapshot, next: &Snapshot, out: &mut Vec<UxEventBody>) {
    for old in &prev.banners {
        if !next.banners.iter().any(|b| b.banner_id == old.banner_id) {
            let expires_at = Some(next.at);
            out.push(UxEventBody::Banner {
                banner: Banner {
                    expires_at,
                    ..old.clone()
                },
            });
        }
    }
    for new in &next.banners {
        if !prev.banners.contains(new) {
            out.push(UxEventBody::Banner {
                banner: new.clone(),
            });
        }
    }
}

/// Goals are never removed and a new one goes last, so `next` must hold `prev` as its prefix.
/// A phase moves only by `goal_phase`; the rest of a changed row follows as `goal_upsert`.
fn goals(prev: &[GoalRow], next: &[GoalRow], out: &mut Vec<UxEventBody>) -> Result<(), Unsent> {
    if next.len() < prev.len() {
        return Err(Unsent("goal_removed"));
    }
    for (old, new) in prev.iter().zip(next) {
        if old.goal_id != new.goal_id {
            return Err(Unsent("goal_order"));
        }
        if old.phase != new.phase {
            out.push(UxEventBody::GoalPhase {
                goal_id: new.goal_id.clone(),
                phase: new.phase,
                prev: old.phase,
            });
        }
        let moved = GoalRow {
            phase: new.phase,
            ..old.clone()
        };
        if &moved != new {
            out.push(UxEventBody::GoalUpsert { goal: new.clone() });
        }
    }
    for new in &next[prev.len()..] {
        out.push(UxEventBody::GoalUpsert { goal: new.clone() });
    }
    Ok(())
}

/// Apply the exact `phase0` mutations that `goals()`'s `GoalPhase` events already perform in the
/// contract reducer, then emit `Phase0Update` for any modified or appended sessions. Falls back
/// to `Unsent("phase0")` if a session disappeared without a phase exit or reordered.
fn phase0_sessions(
    prev_goals: &[GoalRow],
    next_goals: &[GoalRow],
    prev_sessions: &[Phase0Session],
    next_sessions: &[Phase0Session],
    out: &mut Vec<UxEventBody>,
) -> Result<(), Unsent> {
    if prev_sessions == next_sessions {
        return Ok(());
    }
    let phase_moves: HashMap<&str, GoalPhase> = prev_goals
        .iter()
        .zip(next_goals)
        .filter(|(old, new)| old.goal_id == new.goal_id && old.phase != new.phase)
        .map(|(_, new)| (new.goal_id.as_str(), new.phase))
        .collect();
    let mut after_goals = Vec::with_capacity(prev_sessions.len());
    for s in prev_sessions {
        if let Some(&moved) = phase_moves.get(s.goal_id.as_str()) {
            if is_phase0(moved) {
                let mut updated = s.clone();
                updated.phase = moved;
                after_goals.push(updated);
            }
        } else {
            after_goals.push(s.clone());
        }
    }
    if next_sessions.len() < after_goals.len() {
        return Err(Unsent("phase0"));
    }
    for (old, new) in after_goals.iter().zip(next_sessions) {
        if old.goal_id != new.goal_id {
            return Err(Unsent("phase0"));
        }
        if old != new {
            out.push(UxEventBody::Phase0Update {
                session: new.clone(),
            });
        }
    }
    for new in &next_sessions[after_goals.len()..] {
        out.push(UxEventBody::Phase0Update {
            session: new.clone(),
        });
    }
    Ok(())
}

/// Make `prev` into `next` with upserts (replace in place, or append) and removals: drop the
/// rows `next` lacks, replace the changed rows of the longest common prefix, then remove the
/// rest of `prev` and append the rest of `next` in order.
fn sync<T: Clone + PartialEq>(
    prev: &[T],
    next: &[T],
    id: impl Fn(&T) -> &str,
    upsert: impl Fn(&T) -> UxEventBody,
    remove: impl Fn(&str) -> UxEventBody,
    out: &mut Vec<UxEventBody>,
) {
    let wanted: HashSet<&str> = next.iter().map(&id).collect();
    let mut kept = Vec::with_capacity(prev.len());
    for row in prev {
        if wanted.contains(id(row)) {
            kept.push(row);
        } else {
            out.push(remove(id(row)));
        }
    }
    let same = kept
        .iter()
        .zip(next)
        .take_while(|(a, b)| id(a) == id(b))
        .count();
    for (old, new) in kept.iter().zip(next).take(same) {
        if *old != new {
            out.push(upsert(new));
        }
    }
    for old in &kept[same..] {
        out.push(remove(id(old)));
    }
    for new in &next[same..] {
        out.push(upsert(new));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::uxview::{EngineFacts, TodoVersions, snapshot};
    use orch_contract::{UxEvent, reduce_all};

    /// A snapshot with one to-do row (a full stop's `resume_all`).
    fn stopped() -> Snapshot {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut conn = orch_store::open(dir.path().join("orch.db")).expect("open");
        orch_store::migrate(&mut conn).expect("migrate");
        conn.execute(
            "INSERT INTO stops(scope, target, created_at) VALUES ('all', NULL, 5.0)",
            [],
        )
        .expect("stop");
        let facts = EngineFacts::new("run-1", 1.0);
        snapshot(&conn, &facts, 10.0, &mut TodoVersions::new()).expect("snapshot")
    }

    /// `reduce_all(prev, diff(prev, next))`, numbered as the feed numbers them.
    fn replay(prev: &Snapshot, next: &mut Snapshot) -> Snapshot {
        let events: Vec<UxEvent> = diff(prev, next)
            .expect("sendable")
            .into_iter()
            .zip(prev.seq + 1..)
            .map(|(body, seq)| UxEvent {
                run_id: prev.run_id.clone(),
                seq,
                at: next.at,
                body,
            })
            .collect();
        next.seq = prev.seq + i64::try_from(events.len()).unwrap();
        reduce_all(prev, &events).expect("applies")
    }

    #[test]
    fn a_row_moves_between_the_lists_in_both_directions() {
        let decide = stopped();
        assert_eq!(decide.todo.decide_now.len(), 1);
        let mut fyi = decide.clone();
        let mut item = fyi.todo.decide_now.remove(0);
        item.urgency = orch_contract::Urgency::Fyi;
        fyi.todo.fyi.push(item);

        let mut next = decide.clone();
        assert_eq!(replay(&fyi, &mut next), next, "fyi to decide_now");
        let mut next = fyi.clone();
        assert_eq!(replay(&decide, &mut next), next, "decide_now to fyi");
    }

    /// The memory row of the machine changes often: a screen that had to start over for it would
    /// drop the question the person is reading.
    #[test]
    fn a_change_of_a_place_is_told_without_a_new_snapshot() {
        let file = include_str!("../../../orch-mock/scenarios/home_running.json");
        let mut file: serde_json::Value = serde_json::from_str(file).unwrap();
        let prev: Snapshot = serde_json::from_value(file["snapshot"].take()).unwrap();
        let mut next = prev.clone();
        next.places[0].free_gib = next.places[0].free_gib.map(|gib| gib / 2.0);
        assert_ne!(prev.places, next.places);
        let places = next.places.clone();
        assert_eq!(diff(&prev, &next), Ok(vec![UxEventBody::Places { places }]));
        assert_eq!(replay(&prev, &mut next), next);
    }

    /// §27.6: a countdown that starts, moves or stops is told as such.
    #[test]
    fn a_countdown_is_told_with_what_it_ends_in() {
        let file = include_str!("../../../orch-mock/scenarios/s1_auto_countdown.json");
        let mut file: serde_json::Value = serde_json::from_str(file).unwrap();
        let mut prev: Snapshot = serde_json::from_value(file["snapshot"].take()).unwrap();
        assert_eq!(prev.phase0[0].phase, GoalPhase::Blueprint);
        for at in [Some(prev.at + 60.0), Some(prev.at + 90.0), None] {
            let mut next = prev.clone();
            next.phase0[0].countdown_deadline = at;
            let told = diff(&prev, &next).unwrap();
            assert!(
                told.contains(&UxEventBody::Countdown {
                    goal_id: next.phase0[0].goal_id.clone(),
                    purpose: "blueprint".to_owned(),
                    deadline_at: at,
                }),
                "{told:?}"
            );
            assert_eq!(replay(&prev, &mut next), next);
            prev = next;
        }
    }

    #[test]
    fn a_change_no_event_carries_is_unsent() {
        let prev = stopped();
        let mut next = prev.clone();
        next.unread_briefings = 1;
        assert_eq!(diff(&prev, &next), Err(Unsent("banners")));
        let mut next = prev.clone();
        next.goals.push(orch_contract::GoalRow {
            goal_id: "G00009".to_owned(),
            ..first_goal()
        });
        let mut before = next.clone();
        before.goals.clear();
        assert!(diff(&next, &before).is_err(), "a goal left");
    }

    fn first_goal() -> orch_contract::GoalRow {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut conn = orch_store::open(dir.path().join("orch.db")).expect("open");
        orch_store::migrate(&mut conn).expect("migrate");
        conn.execute_batch(
            "INSERT INTO repos(id, source_path, canonical_path, default_branch, created_at) \
             VALUES ('R00001', '/s', '/c', 'main', 1.0); \
             INSERT INTO goals(id, repo_id, prompt, state, allowed_effects, created_at, \
             updated_at) VALUES ('G00001', 'R00001', 'Goal', 'active', '[]', 1.0, 1.0);",
        )
        .expect("goal");
        let facts = EngineFacts::new("run-1", 1.0);
        let st = snapshot(&conn, &facts, 10.0, &mut TodoVersions::new()).expect("snapshot");
        st.goals[0].clone()
    }
}
