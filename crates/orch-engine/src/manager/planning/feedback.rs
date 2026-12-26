//! What a person writes about a running goal (`feedback_submit`, DESIGN.md §25.5): one planning
//! call turns the waiting feedback into changed and new cards. Only cards that have not started
//! change, and the whole open part of the plan passes intake again (§3.2) before one is stored.
//! The cards and what became of the feedback are stored together, so each piece is handled once.

use std::collections::{HashMap, HashSet};

use orch_contract::ids::Kind as Id;
use orch_contract::{CardState, GoalPhase, UxEventBody};
use orch_store::v4::{self, FeedbackRow};
use orch_store::write::kv_set;
use orch_store::{Connection, StoreError, Transaction, read, work};
use serde_json::{Value, json};

use super::super::engine::{Result, event, hold_overlap, insert_batch, test_ids};
use super::super::premise;
use super::{Context, Goal, PLAN_ROUNDS, draft, main_paths, malformed, note, reason};
use crate::events::Level;
use crate::feedback::{self, TransitionOutcome};
use crate::hold_actions::{asked_change, tests_of};
use crate::intake::{self, IntakeInput, IntakeResult};
use crate::manager::chosen::difficulty;
use crate::manager::codec::{goal_from_row, spec_to_value};
use crate::model::{Card, CardKind, CardSpec};
use crate::phase0::drive::{self, Drive, Step};
use crate::phase0::{plan_cards, session};
use crate::stacks::Stack;

/// Characters of feedback one call takes, or one longer piece. What comes after waits for the
/// next call.
const BATCH_MAX: usize = 24_000;

/// What was stored, or what is wrong with the cards and nothing was.
type Checked<T> = std::result::Result<std::result::Result<T, Vec<String>>, StoreError>;

/// What happens next to the feedback that waits on a goal.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Next {
    /// The goal has not started, or new cards are being planned for it.
    Wait,
    Ask,
    /// No card is left that could take it in: it is kept for a later goal.
    Keep,
}

/// The cards of the goal: the ones that have not started and may change, and the others. A test
/// card with a held build stays as that build knows it, and a card that a new plan takes the
/// place of stays as that plan knows it.
fn cards_of(
    conn: &Connection,
    goal_id: &str,
) -> std::result::Result<(Vec<Card>, Vec<Card>), StoreError> {
    let goal = read::get_goal(conn, goal_id)?.ok_or(StoreError::Invalid("missing_goal"))?;
    let mut cards = session::stored(conn, &goal)?.0;
    cards.retain(|c| c.goal_id == goal_id && c.state != CardState::Cancelled);
    Ok(split(cards, &premise::replaced(conn, goal_id)?))
}

fn split(cards: Vec<Card>, replaced: &HashSet<String>) -> (Vec<Card>, Vec<Card>) {
    let waits = |c: &Card| {
        matches!(c.state, CardState::Waiting | CardState::Ready) && !replaced.contains(&c.id)
    };
    let test_card = |c: &Card| c.spec.acceptance.as_ref().map(|a| a.card.clone());
    let live = |c: &&Card| c.spec.kind == CardKind::Build && c.state != CardState::Cancelled;
    let (open, fixed): (Vec<_>, Vec<_>) = cards.iter().filter(live).partition(|c| waits(c));
    let mut tested: HashSet<String> = open.into_iter().filter_map(test_card).collect();
    for id in fixed.into_iter().filter_map(test_card) {
        tested.remove(&id);
    }
    cards.into_iter().partition(|c| {
        let alone = c.spec.kind == CardKind::Test && !c.spec.end_to_end;
        waits(c) && (!alone || tested.contains(&c.id))
    })
}

pub(super) fn next(conn: &Connection, goal_id: &str, goal: Option<&Goal>) -> Result<Next> {
    let active = read::get_goal(conn, goal_id)?.is_some_and(|g| g.state == "active");
    if active && goal.is_some_and(|g| g.session.phase != GoalPhase::Running) {
        return Ok(Next::Wait);
    }
    // The cards of a plan that is being made can take it in once they are there.
    if premise::plans_go_on(conn, |c| c.goal_id == goal_id)? {
        return Ok(Next::Wait);
    }
    let takes = active
        && goal.is_some_and(|g| g.blueprint.is_some())
        && !cards_of(conn, goal_id)?.0.is_empty();
    Ok(if takes { Next::Ask } else { Next::Keep })
}

/// The feedback the next call is about, kept in `state` with the tries it took: what comes in
/// meanwhile waits for the call after it.
pub(super) fn batch(
    conn: &mut Connection,
    goal_id: &str,
    state: &mut Drive,
    now: f64,
) -> Result<Vec<FeedbackRow>> {
    let asked = asked(conn, goal_id, state)?;
    if !asked.is_empty() {
        return Ok(asked);
    }
    let mut size = 0;
    let mut batch = feedback::waiting(conn, goal_id)?;
    batch.retain(|f| {
        let first = size == 0;
        size += f.text.chars().count();
        first || size <= BATCH_MAX
    });
    let ids: Vec<&str> = batch.iter().map(|f| f.id.as_str()).collect();
    *state = Drive {
        ask: Some(ids.join(" ")),
        ..Drive::new(Step::Feedback)
    };
    orch_store::write(conn, |tx| drive::save(tx, goal_id, state, now))?;
    Ok(batch)
}

fn asked(conn: &Connection, goal_id: &str, state: &Drive) -> Result<Vec<FeedbackRow>> {
    let mut waiting = feedback::waiting(conn, goal_id)?;
    let ids = state.ask.as_deref().unwrap_or("");
    waiting.retain(|f| ids.split(' ').any(|id| id == f.id));
    Ok(waiting)
}

/// The cards as the planner reads and writes them: the open ones whole, and of each other one
/// what a new card has to know.
pub(super) fn shown(conn: &Connection, goal_id: &str) -> Result<(Value, Value)> {
    let (open, started) = cards_of(conn, goal_id)?;
    let slugs = slugs(open.iter().chain(&started));
    let whole = |c: &Card| draft::card(&by_slug(&c.spec, &slugs));
    let started = started.iter().map(|c| {
        let mut card = whole(c);
        if let Some(fields) = card.as_object_mut() {
            fields.retain(|k, _| {
                let known = [
                    "slug",
                    "kind",
                    "title",
                    "milestone",
                    "depends_on",
                    "owns_paths",
                    "tests",
                ];
                known.contains(&k.as_str())
            });
        }
        card["state"] = json!(c.state);
        card
    });
    let started = started.collect();
    Ok((open.iter().map(whole).collect(), started))
}

fn slugs<'a>(cards: impl Iterator<Item = &'a Card>) -> HashMap<String, String> {
    cards.map(|c| (c.id.clone(), c.spec.slug.clone())).collect()
}

/// `spec` as a card file has it: other cards by their slugs instead of their ids.
fn by_slug(spec: &CardSpec, slugs: &HashMap<String, String>) -> CardSpec {
    let named = |id: &String| slugs.get(id).unwrap_or(id).clone();
    let mut spec = spec.clone();
    spec.depends_on = spec.depends_on.iter().map(named).collect();
    if let Some(tests) = &mut spec.acceptance {
        tests.card = named(&tests.card);
    }
    spec
}

/// Take the planner's answer in. After the last refused one the feedback is kept for a later
/// goal, as it was written.
pub(super) fn take(
    conn: &mut Connection,
    cx: &Context<'_>,
    goal: &Goal,
    answer: &str,
    now: f64,
) -> Result<Vec<UxEventBody>> {
    let id = &goal.session.goal_id;
    let Some(bp) = &goal.blueprint else {
        return Ok(Vec::new());
    };
    let state = drive::load(conn, id, Step::Feedback)?;
    let batch = asked(conn, id, &state)?;
    let stack = Stack::designed(bp);
    let problems = match draft::feedback(answer, stack, &bp.contracts.verification.proofs) {
        Err(why) => malformed(&why),
        Ok((Err(errors), _)) => errors.iter().map(reason).collect(),
        Ok((Ok(specs), taken)) => {
            let wrong = misnamed(&batch, &specs, &taken);
            if wrong.is_empty() {
                let paths = main_paths(cx.git);
                let stored = orch_store::write(conn, |tx| {
                    store(tx, id, specs, paths.as_deref(), &taken, now)
                })?;
                match stored {
                    Ok(told) => return Ok(told),
                    Err(problems) => problems,
                }
            } else {
                wrong
            }
        }
    };
    if state.tries + 1 < PLAN_ROUNDS {
        note(conn, id, state, problems, now)?;
        return Ok(Vec::new());
    }
    keep(conn, id, &batch, "no usable answer of the planner", now)
}

/// Every piece of feedback has its answer, and every card is for one.
fn misnamed(batch: &[FeedbackRow], specs: &[CardSpec], taken: &draft::Taken) -> Vec<String> {
    let mut problems = Vec::new();
    for f in batch {
        if taken.iter().filter(|(id, _)| *id == f.id).count() != 1 {
            problems.push(format!("{} needs exactly one entry in feedback", f.id));
        }
    }
    for (id, cards) in taken {
        if !batch.iter().any(|f| f.id == *id) {
            problems.push(format!("there is no feedback {id}"));
        }
        let unknown = cards
            .iter()
            .filter(|c| !specs.iter().any(|s| s.slug == **c));
        problems.extend(unknown.map(|c| format!("{id} names {c}, which is not in cards")));
    }
    let idle = specs
        .iter()
        .filter(|s| !taken.iter().any(|(_, cards)| cards.contains(&s.slug)));
    problems.extend(idle.map(|s| format!("no feedback names the card {}", s.slug)));
    problems
}

/// Store the changed and new cards and what became of each piece of feedback, all or nothing.
fn store(
    tx: &Transaction<'_>,
    goal_id: &str,
    specs: Vec<CardSpec>,
    paths: Option<&[String]>,
    taken: &draft::Taken,
    now: f64,
) -> Checked<Vec<UxEventBody>> {
    let left = cards_of(tx, goal_id)?.1;
    let left: Vec<&String> = left.iter().map(|c| &c.id).collect();
    let mut ids: HashMap<String, String> = HashMap::new();
    if !specs.is_empty() {
        match revise(tx, goal_id, specs, paths, now)? {
            Ok(cards) => ids.extend(cards),
            Err(problems) => return Ok(Err(problems)),
        }
    }
    let kept: Vec<String> = {
        let mut stmt = tx.prepare(
            "SELECT id FROM cards WHERE goal_id = ?1 AND state IN \
             ('running', 'checking', 'red_check', 'judging', 'queued', 'merging') ORDER BY id",
        )?;
        let rows = stmt.query_map([goal_id], |r| r.get(0))?;
        rows.collect::<std::result::Result<_, _>>()?
    };
    let mut told = Vec::new();
    for (id, cards) in taken {
        if cards.is_empty() {
            told.extend(keep_one(
                tx,
                goal_id,
                id,
                "nothing in this goal to change for it",
                now,
            )?);
            continue;
        }
        let mut cards: Vec<String> = cards.iter().map(|slug| ids[slug].clone()).collect();
        cards.sort();
        cards.dedup();
        told.extend(events(feedback::apply_in(tx, id, &cards, &kept, now)?)?);
        kv_set(tx, &feedback::left_key(id), &json!(left), now)?;
        event(
            tx,
            "goal_state",
            Level::Info,
            &[("goal", goal_id)],
            json!({"reason": "feedback taken in", "feedback": id, "cards": cards}),
            now,
        )?;
    }
    drive::clear_feedback(tx, goal_id)?;
    Ok(Ok(told))
}

fn events(outcome: TransitionOutcome) -> std::result::Result<Vec<UxEventBody>, StoreError> {
    match outcome {
        TransitionOutcome::Updated(e) => Ok(vec![e.receipt_event, e.banner_event]),
        _ => Err(StoreError::Invalid("feedback that does not wait")),
    }
}

/// Keep `batch` for a later goal and say why in the log, which also shows the text.
pub(super) fn keep(
    conn: &mut Connection,
    goal_id: &str,
    batch: &[FeedbackRow],
    why: &str,
    now: f64,
) -> Result<Vec<UxEventBody>> {
    Ok(orch_store::write(conn, |tx| {
        let mut told = Vec::new();
        for f in batch {
            told.extend(keep_one(tx, goal_id, &f.id, why, now)?);
        }
        drive::clear_feedback(tx, goal_id)?;
        Ok(told)
    })?)
}

fn keep_one(
    tx: &Transaction<'_>,
    goal_id: &str,
    id: &str,
    why: &str,
    now: f64,
) -> std::result::Result<Vec<UxEventBody>, StoreError> {
    let text: String = tx.query_row("SELECT text FROM feedbacks WHERE id = ?1", [id], |r| {
        r.get(0)
    })?;
    event(
        tx,
        "goal_state",
        Level::Info,
        &[("goal", goal_id)],
        json!({"reason": "feedback kept for a later goal", "why": why, "feedback": id, "text": text}),
        now,
    )?;
    events(feedback::archive_in(tx, id, now)?)
}

/// Put `changes` in the place of the open cards with their slugs and add the others. Gives the
/// slug and id of each. Intake looks at the open cards of the goal as one file, the unchanged
/// ones too: a test card and its build cards lie on either side of a change.
#[allow(clippy::too_many_lines)]
fn revise(
    tx: &Transaction<'_>,
    goal_id: &str,
    mut changes: Vec<CardSpec>,
    paths: Option<&[String]>,
    now: f64,
) -> Checked<Vec<(String, String)>> {
    let row = read::get_goal(tx, goal_id)?.ok_or(StoreError::Invalid("missing_goal"))?;
    let (cards, mut lineages) = session::stored(tx, &row)?;
    let slugs = slugs(cards.iter());
    let (own, others): (Vec<_>, Vec<_>) = cards.into_iter().partition(|c| c.goal_id == goal_id);
    let (before, mut rest) = split(own, &premise::replaced(tx, goal_id)?);
    rest.extend(others);

    let mut problems = Vec::new();
    let mut file = Vec::new();
    let mut changed = Vec::new();
    for card in &before {
        let old = by_slug(&card.spec, &slugs);
        let new = changes.iter().position(|s| s.slug == old.slug);
        changed.push(new.is_some());
        let spec = match new.map(|at| changes.remove(at)) {
            None => old,
            Some(new) => {
                // The tests of a build card are written once its test card started.
                let fixed = card.acceptance_ref.is_some()
                    || card.spec.kind == CardKind::Build
                        && (card.spec.acceptance.as_ref())
                            .is_some_and(|a| !before.iter().any(|c| c.id == a.card));
                changed_card(&old, new, fixed).unwrap_or_else(|why| {
                    problems.push(format!("{} {why}", old.slug));
                    old
                })
            }
        };
        // A changed card stays in its line of work, wherever it now writes (§3.1).
        if let Some(own) = lineages.iter_mut().find(|l| l.id == card.lineage_id) {
            own.owns_paths.extend(spec.owns_paths.iter().cloned());
        }
        file.push(spec);
    }
    if !problems.is_empty() {
        return Ok(Err(problems));
    }
    for mut new in changes {
        new.end_to_end = false;
        file.push(new);
    }
    // Intake follows the dependencies within one file. Here a held card can lie between two.
    let own = rest.iter().filter(|c| c.goal_id == goal_id);
    let all = file.iter().chain(own.map(|c| &c.spec));
    let all: Vec<CardSpec> = all.map(|s| by_slug(s, &slugs)).collect();
    if let Some(ring) = intake::cycle(&all) {
        return Ok(Err(vec![reason(&ring)]));
    }

    let unreadable = |_| StoreError::Invalid("unreadable goal or card");
    let goal = goal_from_row(&row).map_err(unreadable)?;
    let input = IntakeInput {
        goal: &goal,
        existing_cards: &rest,
        lineages: &lineages,
        now,
        base_paths: paths,
        repair: true,
    };
    let mut failure = None;
    let mut known = before.iter().map(|c| c.id.clone());
    let mut result = intake::intake(&file, &input, &mut |kind| {
        let id = match kind {
            Id::Card => known.next().map_or_else(|| plan_cards::new_card_id(tx), Ok),
            _ => plan_cards::new_lineage_id(tx),
        };
        id.unwrap_or_else(|e| {
            failure = Some(e);
            String::new()
        })
    });
    if let Some(e) = failure {
        return Err(e);
    }
    if !result.ok() {
        return Ok(Err(result.errors.iter().map(reason).collect()));
    }

    let added = IntakeResult {
        cards: result.cards.split_off(before.len()),
        ..IntakeResult::default()
    };
    let of_added = |id: &String| added.cards.iter().any(|a| a.card.lineage_id == *id);
    result.new_lineages.retain(|l| of_added(&l.id));
    let added = IntakeResult {
        new_lineages: result.new_lineages,
        ..added
    };
    let mut stored = Vec::new();
    for ((mut a, card), _) in (result.cards.into_iter())
        .zip(&before)
        .zip(&changed)
        .filter(|(_, changed)| **changed)
    {
        a.card.lineage_id.clone_from(&card.lineage_id);
        rewrite(tx, &a.card, now)?;
        if a.blocked_by_hold {
            hold_overlap(tx, &a, now)?;
        }
        stored.push((card.spec.slug.clone(), card.id.clone()));
    }
    insert_batch(tx, &added, &row.repo_id, now)?;
    let playbook = v4::get_goal_v4_meta(tx, goal_id)?.and_then(|m| m.playbook);
    for a in &added.cards {
        tx.execute(
            "UPDATE cards SET milestone = ?1, playbook = ?2, difficulty = ?3 WHERE id = ?4",
            (
                &a.card.spec.milestone,
                &playbook,
                difficulty(a.card.spec.size_planned).as_str(),
                &a.card.id,
            ),
        )?;
        stored.push((a.card.spec.slug.clone(), a.card.id.clone()));
    }
    Ok(Ok(stored))
}

/// `new` in the place of `old`, with what the planner does not write kept. It may ask for more
/// than `old` and never for less: only a person lowers what shows a card done (§27.8 rule 5).
/// `fixed`: its tests are written already.
fn changed_card(
    old: &CardSpec,
    mut new: CardSpec,
    fixed: bool,
) -> std::result::Result<CardSpec, &'static str> {
    if new.kind != old.kind {
        return Err("keeps its kind");
    }
    if fixed && new.acceptance != old.acceptance {
        return Err("keeps its tests: they are fixed already");
    }
    let has = tests_of(&new);
    if tests_of(old).iter().any(|t| !has.contains(t))
        || old.proofs.iter().any(|p| !new.proofs.contains(p))
    {
        return Err("keeps every test id and proof it has: only the person takes one away");
    }
    if new.acceptance == old.acceptance {
        new.done_criteria.clone_from(&old.done_criteria);
    } else {
        let lost = old.done_criteria.iter();
        let lost = lost.filter(|c| !new.done_criteria.iter().any(|n| n.covers(c)));
        let lost: Vec<_> = lost.cloned().collect();
        new.done_criteria.extend(lost);
    }
    new.end_to_end = old.end_to_end;
    new.effect_request = old.effect_request;
    new.timeout_min = old.timeout_min;
    new.artifact_out_est_gb = old.artifact_out_est_gb;
    new.input_refs.clone_from(&old.input_refs);
    if new == *old {
        return Err("is as it was: leave it out, or change it");
    }
    Ok(new)
}

/// Store the changed spec of a card that has not started. It waits for its dependencies again.
fn rewrite(tx: &Transaction<'_>, card: &Card, now: f64) -> std::result::Result<(), StoreError> {
    let old = read::get_card(tx, &card.id)?.ok_or(StoreError::Invalid("missing card"))?;
    let spec = spec_to_value(&card.spec);
    tx.execute(
        "UPDATE cards SET spec = ?1, state = 'waiting', milestone = ?2, updated_at = ?3, \
         difficulty = ?4 WHERE id = ?5",
        (
            spec.to_string(),
            &card.spec.milestone,
            now,
            difficulty(card.spec.size_planned).as_str(),
            &card.id,
        ),
    )?;
    tx.execute("DELETE FROM card_deps WHERE card_id = ?1", [&card.id])?;
    for on in &card.spec.depends_on {
        tx.execute(
            "INSERT INTO card_deps (card_id, depends_on) VALUES (?1, ?2)",
            (&card.id, on),
        )?;
    }
    let owns = &card.spec.owns_paths;
    work::extend_lineage(tx, &card.lineage_id, owns, test_ids(card), now)?;
    let mut payload = asked_change(&old, Some(&card.spec));
    payload["state"] = json!("waiting");
    payload["reason"] = json!("changed by feedback");
    event(
        tx,
        "card_state",
        Level::Info,
        &[("card", &card.id), ("goal", &card.goal_id)],
        payload,
        now,
    )
}
