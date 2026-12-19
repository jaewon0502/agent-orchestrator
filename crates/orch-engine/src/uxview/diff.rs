//! The events that take one snapshot to the next (DESIGN.md §27.6), so that `reduce_all(prev,
//! diff(prev, next)) == next`. Rows keep their order: a row the next snapshot has in another
//! place, or a new row before an old one, is removed and sent again from that place on.

use std::collections::HashSet;

use orch_contract::{GoalRow, Snapshot, TodoItem, UxEventBody};

/// What no event can carry: the screen needs a new snapshot (`resync_required`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Unsent(pub &'static str);

/// The events from `prev` to `next`, in the order the reducer needs them.
///
/// # Errors
/// [`Unsent`] when a change has no event: a goal left (no event removes a goal), a new goal
/// came before one the screen has, or places, recovery, phase-0 sessions, banners or unread
/// briefings changed (nothing in this version sends those).
pub(super) fn diff(prev: &Snapshot, next: &Snapshot) -> Result<Vec<UxEventBody>, Unsent> {
    if prev.places != next.places {
        return Err(Unsent("places"));
    }
    if prev.recovery != next.recovery {
        return Err(Unsent("recovery"));
    }
    if prev.phase0 != next.phase0 {
        return Err(Unsent("phase0"));
    }
    if prev.banners != next.banners || prev.unread_briefings != next.unread_briefings {
        return Err(Unsent("banners"));
    }
    let mut out = Vec::new();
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
    Ok(out)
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
