//! The premise review (DESIGN.md §25.5 U54, §27.14, §30 X31): after two counted failures at one
//! gate the third attempt goes to a model that made neither of them, which looks at what both
//! took for granted before it writes anything. When it reports that a premise is broken, the
//! planner makes a new plan for the card ([`super::planning`]).
//!
//! That plan is asked for in one `kv` row per lineage, so a restart goes on where it was.

use std::collections::HashSet;

use orch_contract::{ApprovalMode, PremiseBroken, PremiseReport};
use orch_store::read::{self, AttemptRow, CardRow};
use orch_store::write::kv_set;
use orch_store::{Connection, StoreError, Transaction, v4, work};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::applied;
use super::engine::state;
use super::holds::{self, count, hold_struck};
use crate::hold_actions::{premise_report, replaced_with};
use crate::model::Card;
use crate::router::{self, Diversity, Offering};
use crate::uxview::diagnosis;

/// What the review of one card starts from.
pub(super) struct Review {
    /// What each of the two failed attempts left for the next worker, oldest first.
    pub failed: Vec<Value>,
    /// The vendor and the model of both.
    makers: Vec<(String, String)>,
}

impl Review {
    pub fn makers(&self) -> Vec<(&str, &str)> {
        let makers = self.makers.iter();
        makers.map(|(v, m)| (v.as_str(), m.as_str())).collect()
    }
}

fn after_key(goal: &str) -> String {
    format!("goal:{goal}:premise_review_after")
}

/// Keep `quality.premise_review_after` as it is when a goal starts: a change of it is for the
/// goals after that (§23.3).
pub(crate) fn fix_setting(tx: &Transaction<'_>, goal: &str, now: f64) -> Result<(), StoreError> {
    match applied::control_of(tx) {
        Some(control) => {
            let after = control.policy.quality.premise_review_after;
            kv_set(tx, &after_key(goal), &json!(after), now)
        }
        None => Ok(()),
    }
}

/// Failures at one gate before a review; 0 when it is off.
fn after(conn: &Connection, goal: &str) -> Result<i64, StoreError> {
    let fixed = read::kv_get(conn, &after_key(goal))?.and_then(|v| v.as_i64());
    let applied = || applied::control_of(conn).map(|c| c.policy.quality.premise_review_after);
    Ok(fixed.or_else(applied).unwrap_or(0))
}

/// Whether the next attempt of `card` is a premise review: the open failures of its lineage are
/// two at one gate, and no review since then got as far as a judge. After one that did, what is
/// left is the fix of a conditional pass or a merge conflict, and that is ordinary work.
pub(super) fn due(conn: &Connection, card: &Card) -> Result<Option<Review>, StoreError> {
    if orch_store::user_version(conn)? < 4 {
        return Ok(None);
    }
    let strikes = work::open_strikes(conn, &card.lineage_id)?;
    let [first, second] = strikes.as_slice() else {
        return Ok(None);
    };
    let own = |s: &work::StrikeRow| s.card_id.as_deref() == Some(card.id.as_str());
    if !(own(first) || own(second)) || after(conn, &card.goal_id)? != 2 {
        return Ok(None);
    }
    let (Some(a), Some(b)) = (
        diagnosis::struck(conn, first)?,
        diagnosis::struck(conn, second)?,
    ) else {
        return Ok(None);
    };
    if !diagnosis::same_gate(conn, &a, &b)? {
        return Ok(None);
    }
    let judged: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM verdicts v JOIN attempts a ON a.id = v.attempt_id \
         WHERE a.card_id = ?1 AND a.mode = 'premise_review' AND a.started_at >= ?2)",
        (&card.id, second.created_at),
        |r| r.get(0),
    )?;
    if judged {
        return Ok(None);
    }
    let mut review = Review {
        failed: Vec::new(),
        makers: Vec::new(),
    };
    for (failure, strike) in [(&a, first), (&b, second)] {
        let left = read::kv_get(conn, &left_key(&failure.attempt().id))?;
        let why = || json!({"last_outcome": {"reason": strike.reason}});
        review
            .failed
            .push(left.filter(Value::is_object).unwrap_or_else(why));
        review.makers.extend(makers(conn, failure.attempt())?);
    }
    Ok(Some(review))
}

/// Let the models that judge review `card` too, when its next attempt is a review: the ones that
/// build may all be the one that failed. A model that made one of the failures is not added, so
/// the card gets none of these for any other attempt. A card the person pinned goes where they
/// sent it.
pub(super) fn add_reviewers(
    conn: &Connection,
    card: &Card,
    config: &mut applied::Config,
) -> Result<(), StoreError> {
    if super::claim::pinned(conn, card)?.is_some() {
        return Ok(());
    }
    let Some(review) = due(conn, card)? else {
        return Ok(());
    };
    let makers = review.makers();
    let far = |o: &&Offering| {
        router::least_diversity(&makers, (&o.model_vendor, &o.model))
            .is_some_and(|rank| rank != Diversity::SameModelFresh)
    };
    for o in config.verifiers.iter().filter(far) {
        if !config.workers.iter().any(|w| w.id == o.id) {
            config.workers.push(o.clone());
        }
    }
    Ok(())
}

/// The names the model behind an attempt goes by.
fn makers(conn: &Connection, attempt: &AttemptRow) -> Result<Vec<(String, String)>, StoreError> {
    let saved = read::kv_get(conn, &format!("attempt:{}:builder", attempt.id))?.unwrap_or_default();
    let vendor = saved["model_vendor"].as_str().unwrap_or_default();
    let names = [attempt.served_model.as_deref(), saved["model"].as_str()];
    let names = names.into_iter().flatten().filter(|m| !m.is_empty());
    Ok(names.map(|m| (vendor.to_owned(), m.to_owned())).collect())
}

pub(super) fn left_key(attempt: &str) -> String {
    format!("attempt:{attempt}:handoff")
}

/// Keep the handoff of a failed attempt beside the one of its card, which the next failure
/// writes over. `attempt` is none for a failure at the merge.
pub(super) fn keep_handoff(
    tx: &Transaction<'_>,
    card: &str,
    attempt: Option<&str>,
    now: f64,
) -> Result<(), StoreError> {
    let last;
    let attempt = match attempt {
        Some(id) => id,
        None => {
            last = read::list_attempts_for_card(tx, card)?.pop();
            let Some(last) = &last else { return Ok(()) };
            &last.id
        }
    };
    match read::kv_get(tx, &format!("card:{card}:handoff"))? {
        Some(left) => kv_set(tx, &left_key(attempt), &left, now),
        None => Ok(()),
    }
}

/// A new plan the planner is to make.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Wanted {
    pub card: String,
    pub lineage: String,
    /// The review that asks for it.
    pub attempt: String,
    pub broken: PremiseBroken,
    /// Auto takes the plan by itself, so the card is not held yet (§24.3, §30 X10).
    pub alone: bool,
    /// Answers refused so far, and what was wrong with the last one.
    pub tries: u32,
    pub problems: Vec<String>,
}

fn wanted_key(lineage: &str) -> String {
    format!("lineage:{lineage}:replan")
}

impl Wanted {
    pub fn save(&self, tx: &Transaction<'_>, now: f64) -> Result<(), StoreError> {
        kv_set(tx, &wanted_key(&self.lineage), &json!(self), now)
    }

    pub fn forget(&self, tx: &Transaction<'_>) -> Result<(), StoreError> {
        tx.execute("DELETE FROM kv WHERE key = ?1", [wanted_key(&self.lineage)])?;
        Ok(())
    }

    /// The card, unless something else happened to it since the review.
    pub fn card(&self, conn: &Connection) -> Result<Option<CardRow>, StoreError> {
        let Some(card) = read::get_card(conn, &self.card)? else {
            return Ok(None);
        };
        let waits = if self.alone {
            card.state == "ready"
        } else {
            card.state == "held" && card.hold_kind.as_deref() == Some("strikes")
        };
        let last = read::list_attempts_for_card(conn, &card.id)?.pop();
        let open = read::get_goal(conn, &card.goal_id)?.is_some_and(|g| g.state == "active");
        Ok((waits && open && last.is_some_and(|a| a.id == self.attempt)).then_some(card))
    }

    /// No plan comes of it. A card that Auto kept from its hold is held now.
    pub fn give_up(&self, tx: &Transaction<'_>, now: f64) -> Result<(), StoreError> {
        self.forget(tx)?;
        if !self.alone {
            return Ok(());
        }
        let last = work::open_strikes(tx, &self.lineage)?.pop();
        let why = last.and_then(|s| s.reason).unwrap_or_default();
        let strikes = read::get_lineage(tx, &self.lineage)?.map_or(0, |l| l.strikes);
        hold_struck(tx, (&self.card, &self.lineage), &why, strikes, now)
    }
}

/// Whether the person stopped `card`, or another card its new plan takes the place of. The
/// plan waits then: a stop of a card says nothing about the cards that come after it.
pub(crate) fn stopped(conn: &Connection, card: &CardRow) -> Result<bool, StoreError> {
    let stops = read::active_stops(conn)?;
    let stopped = |c: &CardRow| {
        let mut stops = stops.iter();
        stops.any(|s| s.scope == "card" && s.target.as_deref() == Some(&c.id))
    };
    Ok(replaced_with(conn, card)?.iter().any(stopped))
}

/// Whether a plan for one of the cards `of` is made without a person.
pub(super) fn plans_go_on(
    conn: &Connection,
    of: impl Fn(&CardRow) -> bool,
) -> Result<bool, StoreError> {
    for wanted in wanted(conn)? {
        if let Some(card) = wanted.card(conn)?
            && of(&card)
            && !stopped(conn, &card)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The cards of `goal` whose place a new plan takes: one still to be made, or one that waits for
/// the person. Whatever else changed in them would be gone with them.
pub(super) fn replaced(conn: &Connection, goal: &str) -> Result<HashSet<String>, StoreError> {
    let filter = read::CardFilter {
        goal_id: Some(goal),
        states: Some(&["held"]),
        ..read::CardFilter::default()
    };
    let mut planned = Vec::new();
    for card in read::list_cards(conn, filter)? {
        if premise_report(conn, &card.id)?.is_some_and(|r| r.replan.is_some()) {
            planned.push(card);
        }
    }
    for wanted in wanted(conn)? {
        planned.extend(wanted.card(conn)?.filter(|c| c.goal_id == goal));
    }
    let mut ids = HashSet::new();
    for card in &planned {
        ids.extend(replaced_with(conn, card)?.into_iter().map(|c| c.id));
    }
    Ok(ids)
}

/// The plans still to be made, oldest first.
pub(super) fn wanted(conn: &Connection) -> Result<Vec<Wanted>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT value FROM kv WHERE key GLOB 'lineage:*:replan' ORDER BY updated_at, key",
    )?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    let rows = rows.collect::<Result<Vec<_>, _>>()?;
    Ok(rows
        .iter()
        .filter_map(|r| serde_json::from_str(r).ok())
        .collect())
}

/// The card of `lineage` a new plan is made for. No card of that lineage starts meanwhile: the
/// plan may take the place of what it would build on.
pub(crate) fn replanned(conn: &Connection, lineage: &str) -> Result<Option<String>, StoreError> {
    let wanted = read::kv_get(conn, &wanted_key(lineage))?;
    Ok(wanted.and_then(|w| w["card"].as_str().map(str::to_owned)))
}

fn taken_key(lineage: &str) -> String {
    format!("lineage:{lineage}:replan_taken")
}

/// Whether Auto may take a new plan for the lineage of `card` by itself: once (§30 X10).
pub(super) fn takes_alone(
    conn: &Connection,
    goal: &str,
    lineage: &str,
) -> Result<bool, StoreError> {
    let mode = v4::get_goal_v4_meta(conn, goal)?.and_then(|m| m.approval_mode);
    Ok(mode.as_deref() == Some(ApprovalMode::Auto.as_str())
        && read::kv_get(conn, &taken_key(lineage))?.is_none())
}

pub(super) fn took_alone(tx: &Transaction<'_>, lineage: &str, now: f64) -> Result<(), StoreError> {
    kv_set(tx, &taken_key(lineage), &json!(true), now)
}

/// A review ended with a broken premise. It counts as a failure like any other (§30 X10); the
/// report stays with the attempt and the planner is asked for a new plan. The person is asked
/// at once, unless Auto still has a plan to take.
pub(super) fn broken(
    tx: &Transaction<'_>,
    card: &Card,
    cards: &[Card],
    attempt: &str,
    said: &PremiseBroken,
    why: &str,
    now: f64,
) -> Result<(), StoreError> {
    let row = read::get_attempt(tx, attempt)?.ok_or(StoreError::Invalid("missing attempt"))?;
    let report = PremiseReport {
        card_id: card.id.clone(),
        attempt_id: attempt.to_owned(),
        premise: said.premise.clone(),
        evidence: said.evidence.clone(),
        proposal: said.proposal.clone(),
        reviewer: Some(diagnosis::attempt_model(tx, &row)?),
        replan: None,
        weakens_acceptance: false,
    };
    v4::set_attempt_premise(tx, attempt, &json!(report))?;
    let strikes = count(tx, card, cards, why, Some(attempt), None, now)?;
    if strikes < holds::LIMIT {
        return state(tx, card, "ready", now);
    }
    let wanted = Wanted {
        card: card.id.clone(),
        lineage: card.lineage_id.clone(),
        attempt: attempt.to_owned(),
        broken: said.clone(),
        alone: takes_alone(tx, &card.goal_id, &card.lineage_id)?,
        tries: 0,
        problems: Vec::new(),
    };
    wanted.save(tx, now)?;
    if wanted.alone {
        return state(tx, card, "ready", now);
    }
    hold_struck(tx, (&card.id, &card.lineage_id), why, strikes, now)
}

#[cfg(test)]
mod tests {
    use super::super::codec::card_from_row;
    use super::super::ports::Clock;
    use super::*;
    use crate::gitops::{Canonical, Git, GitOptions};
    use crate::hold_actions::retry_with_route;

    struct At(f64);
    impl Clock for At {
        fn now(&self) -> f64 {
            self.0
        }
    }

    fn offering(id: &str, vendor: &str, model: &str) -> Offering {
        Offering {
            id: id.into(),
            harness: "fake".into(),
            route: "sub".into(),
            model_alias: model.into(),
            model: model.into(),
            effort: None,
            model_vendor: vendor.into(),
            limit_owner: id.into(),
        }
    }

    struct Rig {
        dir: tempfile::TempDir,
        conn: Connection,
    }

    impl Rig {
        /// The card C00001 of a goal that starts reviews after two failures.
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let mut conn = orch_store::open(dir.path().join("orch.db")).unwrap();
            orch_store::migrate(&mut conn).unwrap();
            conn.execute_batch(
                r#"INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at)
                     VALUES ('R1', '/s', '/c', 'main', 1);
                   INSERT INTO offerings (id, harness, route, model_alias, model, model_vendor,
                     limit_owner, updated_at)
                     VALUES ('b', 'fake', 'sub', 'near', 'near', 'one', 'b', 1);
                   INSERT INTO goals (id, repo_id, prompt, state, allowed_effects, created_at, updated_at)
                     VALUES ('G1', 'R1', 'p', 'active', '[]', 1, 1);
                   INSERT INTO lineages (id, repo_id, owns_paths, test_ids, strikes, held,
                     created_at, updated_at) VALUES ('L1', 'R1', '[]', '[]', 0, 0, 1, 1);
                   INSERT INTO cards (id, goal_id, repo_id, lineage_id, slug, kind, spec, state,
                     created_at, updated_at) VALUES ('C00001', 'G1', 'R1', 'L1', 'a', 'chore',
                     '{"slug":"a","kind":"chore","title":"A","instructions":"Do it"}', 'ready', 1, 1);
                   INSERT INTO kv (key, value, updated_at)
                     VALUES ('goal:G1:premise_review_after', '2', 1);"#,
            )
            .unwrap();
            Self { dir, conn }
        }

        fn card(&self) -> Card {
            card_from_row(&read::get_card(&self.conn, "C00001").unwrap().unwrap()).unwrap()
        }

        /// The attempt `id` by `model` of `vendor`, and what its handoff said.
        fn attempt(&mut self, id: &str, at: f64, (vendor, model): (&str, &str), mode: &str) {
            orch_store::write(&mut self.conn, |tx| {
                tx.execute(
                    "INSERT INTO attempts (id, card_id, lineage_id, role, offering_id, host_id, \
                         base_sha, start_tree, result_tree, started_at, ended_at, outcome, mode) \
                     VALUES (?1, 'C00001', 'L1', 'chore', 'b', 'local', 'b', 's', ?1, ?2, ?2, \
                         'succeeded', ?3)",
                    (id, at, mode),
                )?;
                let builder = json!({"model_vendor": vendor, "model": model});
                kv_set(tx, &format!("attempt:{id}:builder"), &builder, at)?;
                let left = json!({"attempt": id});
                kv_set(tx, "card:C00001:handoff", &left, at)
            })
            .unwrap();
        }

        /// It failed its check at `stage`, on `test`.
        fn fails(&mut self, id: &str, at: f64, stage: &str, test: &str) {
            let card = self.card();
            orch_store::write(&mut self.conn, |tx| {
                let report = json!({"stage": stage, "failed_tests": [test]}).to_string();
                tx.execute(
                    "INSERT INTO check_results (repo_id, card_id, attempt_id, purpose, from_tree, \
                         tree, config_key, outcome, report, checked_at) \
                     VALUES ('R1', 'C00001', ?1, 'attempt', 's', ?1, 'k', 'fail', ?2, ?3)",
                    (id, report, at),
                )?;
                holds::strike(
                    tx,
                    &card,
                    std::slice::from_ref(&card),
                    stage,
                    Some(id),
                    None,
                    at,
                )
            })
            .unwrap();
        }

        /// Two failures of the model `near` of the vendor `one`.
        fn twice(first: (&str, &str), second: (&str, &str)) -> Self {
            let mut rig = Self::new();
            for (id, at, (stage, test)) in [("A00001", 10.0, first), ("A00002", 20.0, second)] {
                rig.attempt(id, at, ("one", "near"), "normal");
                rig.fails(id, at + 1.0, stage, test);
            }
            rig
        }

        fn routed(&mut self, offerings: &[Offering]) -> Option<String> {
            let config = self.dir.path().join("gitconfig");
            let git = Git::new(&config, GitOptions::default()).unwrap();
            let git = Canonical::new(git, &self.dir.path().join("can.git"));
            let (card, clock) = (self.card(), At(100.0));
            let engine = crate::manager::Engine::for_phase_test(
                &mut self.conn,
                "R1",
                &git,
                offerings,
                offerings,
                &clock,
            );
            let picked = engine.planned_route_for_test(std::slice::from_ref(&card), &card);
            picked.unwrap().map(|(o, _)| o.id)
        }
    }

    const TEST: &str = "tests/test_a.py::test_it";
    const SAME: (&str, &str) = ("acceptance", TEST);

    /// The ladder goes up two efforts of the first and then to the second (§4.3).
    fn all() -> Vec<Offering> {
        let near = Offering {
            effort: Some("high".into()),
            ..offering("a", "one", "near")
        };
        vec![
            near,
            offering("b", "one", "beside"),
            offering("c", "one", "last"),
            offering("d", "two", "far"),
        ]
    }

    #[test]
    fn two_failures_at_one_gate_send_the_card_to_another_vendor_with_both_handoffs() {
        let mut rig = Rig::twice(SAME, SAME);
        let review = due(&rig.conn, &rig.card()).unwrap().unwrap();
        assert_eq!(
            review.failed,
            [json!({"attempt": "A00001"}), json!({"attempt": "A00002"})]
        );
        assert_eq!(rig.routed(&all()).as_deref(), Some("d"));
        // Without another vendor another model has to do, and without one nothing is reviewed.
        assert_eq!(rig.routed(&all()[..3]).as_deref(), Some("b"));
        let same = [offering("a", "one", "near"), offering("e", "one", "near-2")];
        assert!(rig.routed(&same).is_some());
    }

    #[test]
    fn failures_at_different_gates_take_the_ladder() {
        for second in [
            ("full_test", TEST),
            ("acceptance", "tests/test_a.py::test_other"),
        ] {
            let mut rig = Rig::twice(SAME, second);
            assert!(due(&rig.conn, &rig.card()).unwrap().is_none(), "{second:?}");
            assert_eq!(rig.routed(&all()).as_deref(), Some("b"));
        }
        let mut rig = Rig::new();
        rig.attempt("A00001", 10.0, ("one", "near"), "normal");
        rig.fails("A00001", 11.0, "acceptance", TEST);
        assert!(due(&rig.conn, &rig.card()).unwrap().is_none(), "only once");
    }

    #[test]
    fn a_goal_that_started_with_the_setting_off_has_no_review() {
        let mut rig = Rig::twice(SAME, SAME);
        rig.conn
            .execute("UPDATE kv SET value = '0' WHERE key LIKE 'goal:%'", [])
            .unwrap();
        assert!(due(&rig.conn, &rig.card()).unwrap().is_none());
        assert_eq!(rig.routed(&all()).as_deref(), Some("b"));
    }

    /// A review cut short is made again. What a judge sent back is its fix, not a new review.
    #[test]
    fn a_review_is_over_once_a_judge_saw_it() {
        let mut rig = Rig::twice(SAME, SAME);
        rig.attempt("A00003", 30.0, ("two", "far"), "premise_review");
        assert!(due(&rig.conn, &rig.card()).unwrap().is_some());
        rig.conn
            .execute(
                "INSERT INTO verdicts (id, card_id, attempt_id, head_sha, patch_id, diff_sha256, \
                     verifier_offering, diversity, rubric_version, verdict, findings, repro_tests, \
                     created_at) VALUES ('V1', 'C00001', 'A00003', 'h', 'p', 'd', 'b', \
                     'cross_vendor', '1', 'PASS_CONDITIONAL', '[]', '[]', 40)",
                [],
            )
            .unwrap();
        assert!(due(&rig.conn, &rig.card()).unwrap().is_none());
    }

    #[test]
    fn a_card_the_person_pinned_goes_only_where_they_sent_it() {
        let mut rig = Rig::twice(SAME, SAME);
        rig.conn
            .execute("UPDATE cards SET pinned_offering = 'a'", [])
            .unwrap();
        assert_eq!(rig.routed(&all()).as_deref(), Some("a"));
        // And picking a route starts the count again, so the next attempt is no review.
        rig.conn
            .execute("UPDATE cards SET state = 'held', hold_kind = 'strikes'", [])
            .unwrap();
        retry_with_route(&mut rig.conn, "C00001", "b", 50.0).unwrap();
        assert!(due(&rig.conn, &rig.card()).unwrap().is_none());
    }

    #[test]
    fn no_card_of_a_lineage_starts_while_its_new_plan_is_made() {
        let mut rig = Rig::twice(SAME, SAME);
        orch_store::write(&mut rig.conn, |tx| {
            kv_set(tx, &wanted_key("L1"), &json!({"card": "C00001"}), 40.0)
        })
        .unwrap();
        assert_eq!(rig.routed(&all()), None);
    }
}
