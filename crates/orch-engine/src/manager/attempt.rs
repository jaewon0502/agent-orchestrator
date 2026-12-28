//! READY -> RUNNING -> CHECKING (or RED_CHECK) -> JUDGING.
//! Hold blocked changes only after their checks and retain the snapshot for resume.

use std::sync::atomic::AtomicU8;
use std::sync::{Arc, Mutex};

use orch_contract::{AttemptMode, Outcome};
use orch_store::read::{self, AttemptRow};
use orch_store::work::{self, NewAttempt};
use orch_store::write;
use orch_store::write::{IdKind, kv_set};
use serde_json::{Value, json};

use super::checker::{Checks, Evidence};
use super::claim::{self, Claim, Inputs, StopKind};
use super::cli::Usage;
use super::end_mark::{EndMark, Source};
use super::engine::{
    Engine, Error, LOCK, Result, event, key, last_success, required_ids, state, test_ids,
    tree_paths,
};
use super::holds::{hold, strike};
use super::judging::single::{self, Judged};
use super::ports::{Check, CheckResult, Facts, Work, WorkResult, WorkerFailure};
use super::premise::{self, Review};
use super::proofs::CardProofs;
use super::snapshot::restart_seed;
use super::stopped::KILLED;
use super::{integrity, oneway, rules};
use crate::decisions;
use crate::events::Level;
use crate::gitops::{Canonical, LockError, WIP_PREFIX, content_id, glob_text};
use crate::mergeq::MAIN_REF;
use crate::model::{Card, CardKind, CardState, HoldKind, kind_str};
use crate::pystr::py_prefix;
use crate::redact::redact;
use crate::router::{self, Diversity, Offering};
use crate::sizing::SizeAssessment;
use crate::{acceptance, intake, sizing};

pub(super) const INFRA_LIMIT: u32 = 5;

struct Completion<'a> {
    result: Result<CheckResult>,
    evidence: Option<Evidence>,
    /// What the counterexamples of earlier reviews say of the change.
    earlier: String,
    paths: Option<&'a crate::state::StatePaths>,
}

/// What the scheduler gives a card that may start.
struct Route {
    offering: Offering,
    effort: Option<String>,
    /// The attempt is a premise review, by a model at least this far from both failures.
    review: Option<(Review, Diversity)>,
}

enum Scheduled {
    Idle,
    Held,
    Issued(Box<Inputs>),
}

impl Engine<'_> {
    pub(super) fn schedule(&mut self, target: Option<(&str, &str)>) -> Result<bool> {
        let scheduled = self.issue_worker(
            self.cards()?,
            target.map(|(card, _)| card),
            target.map(|(_, offering)| offering),
            |_| true,
        )?;
        let inputs = match scheduled {
            Scheduled::Idle => return Ok(false),
            Scheduled::Held => return Ok(true),
            Scheduled::Issued(inputs) => inputs,
        };
        let job = inputs.work(self.git);
        let result = self
            .worker
            .as_deref_mut()
            .ok_or(Error::Invalid("worker is not connected"))?
            .run(job);
        if let Some(places) = &mut self.places {
            places.gate.record_ended(job.attempt_id);
        }
        let (result, facts) = result.split();
        if let Err(e) = self
            .record_facts(job.card, job.attempt_id, &job.offering.id, &facts)
            .and_then(|()| self.finish(job, result, &facts))
        {
            // A failed store write may leave a live row even without a process restart.
            self.recovered = false;
            return Err(e);
        }
        let now = self.now();
        integrity::intact(self.conn, self.git, self.repo, now)?;
        Ok(true)
    }

    /// Reserve the selected route before issuing an attempt. A busy seat
    /// consumes no id, admission or retry budget.
    pub(super) fn claim_worker(
        &mut self,
        git: &Arc<Canonical>,
        card: &str,
        bind: impl FnMut(&Offering) -> bool,
    ) -> Result<Option<Claim>> {
        let Some((cards, _)) = self.claimable(git, card)? else {
            return Ok(None);
        };
        Ok(match self.issue_worker(cards, Some(card), None, bind)? {
            Scheduled::Issued(inputs) => Some(Claim {
                git: Arc::clone(git),
                inputs,
                stop: AtomicU8::new(0),
                scope: Mutex::default(),
            }),
            Scheduled::Idle | Scheduled::Held => None,
        })
    }

    /// Whether [`Self::claim_worker`] would take `card` as far as admission now, and then
    /// whether admission lets it in by the last measurement. It asks the claim's own
    /// questions, in the same code, and stops before the attempt's preparation, which may
    /// hold the card. A resident asks first, so that only a card that may start pays for the
    /// integrity check and the measurement before its claim; the claim then asks again. True
    /// promises nothing: a fresh measurement, a hold or a busy seat may still keep the card
    /// waiting.
    pub(super) fn may_claim(&mut self, git: &Arc<Canonical>, card: &str) -> Result<Option<bool>> {
        let Some((cards, index)) = self.claimable(git, card)? else {
            return Ok(None);
        };
        let Some(route) = self.route(&cards, &cards[index])? else {
            return Ok(None);
        };
        self.admits(&cards[index], &route.offering).map(Some)
    }

    /// Whether admission lets in a worker on `card` with `route` now.
    fn admits(&mut self, card: &Card, route: &Offering) -> Result<bool> {
        let peak = super::peaks::expected(self.conn, &route.harness, card.spec.kind)?;
        let alone = super::peaks::alone(peak, &route.harness, card.spec.kind);
        self.may_start_worker(&card.id, peak, alone)
    }

    /// The claim's questions about `card` alone: the repository, the stops and the pause,
    /// the card's state, dependencies and goal, and no attempt of it running. They write
    /// nothing. The cards and the index of this one, when it may be claimed.
    fn claimable(
        &mut self,
        git: &Arc<Canonical>,
        card: &str,
    ) -> Result<Option<(Arc<[Card]>, usize)>> {
        self.check_repo()?;
        if !std::ptr::eq(self.git, git.as_ref()) {
            return Err(Error::Invalid("claim repository mismatch"));
        }
        self.refresh_routes()?;
        if !self.due(card) || self.interrupted() || crate::control::paused(self.conn)? {
            return Ok(None);
        }
        let cards = self.cards()?;
        let Some(index) = cards
            .iter()
            .position(|c| c.id == card && c.state == CardState::Ready)
        else {
            return Ok(None);
        };
        let c = &cards[index];
        if !rules::deps_ready(c, &cards)
            || !read::get_goal(self.conn, &c.goal_id)?
                .is_some_and(|g| g.repo_id == self.repo && g.state == "active")
            || read::list_running_attempts(self.conn)?
                .iter()
                .any(|a| a.card_id == card)
        {
            return Ok(None);
        }
        Ok(Some((cards, index)))
    }

    fn issue_worker(
        &mut self,
        cards: Arc<[Card]>,
        target: Option<&str>,
        expected: Option<&str>,
        mut bind: impl FnMut(&Offering) -> bool,
    ) -> Result<Scheduled> {
        let mut ready: Vec<_> = cards
            .iter()
            .enumerate()
            .filter(|(_, c)| c.state == CardState::Ready && target.is_none_or(|id| id == c.id))
            .collect();
        ready.sort_by(|(_, a), (_, b)| a.created_at.total_cmp(&b.created_at).then(a.id.cmp(&b.id)));
        for (index, card) in ready {
            let Some(route) = self.route(&cards, card)? else {
                continue;
            };
            let o = &route.offering;
            // The requested id is an assertion about the normal scheduler's
            // choice, never an override of policy, blocked routes or effort.
            if expected.is_some_and(|id| id != o.id) {
                return Ok(Scheduled::Idle);
            }
            if !self.admits(card, o)? {
                break;
            }
            match self.attempt(index, &cards, route, &mut bind)? {
                Scheduled::Idle => continue,
                issued => return Ok(issued),
            }
        }
        Ok(Scheduled::Idle)
    }

    /// The route and effort the scheduler gives the Ready `card` now, or None while it
    /// waits: on a retry delay or a stop of it, behind a busy card of its lineage or of
    /// overlapping paths, on a held lineage, or for want of an available route. It writes
    /// nothing, so [`Self::may_claim`] can ask it too.
    fn route(&self, cards: &[Card], card: &Card) -> Result<Option<Route>> {
        if !self.due(&card.id) || super::stall::in_the_way(card, cards).is_some() {
            return Ok(None);
        }
        let Some(lin) = read::get_lineage(self.conn, &card.lineage_id)? else {
            return Ok(None);
        };
        if lin.held || premise::replanned(self.conn, &card.lineage_id)?.is_some() {
            return Ok(None);
        }
        let retry = work::get_card_retry(self.conn, &card.id)?.unwrap_or_default();
        if retry.not_before > self.now() {
            return Ok(None);
        }
        // The route a person picked for the card stands over the two preferences below.
        let pin = claim::pinned(self.conn, card)?;
        let mut routes = Vec::new();
        for o in self.offerings {
            if pin.as_ref().is_none_or(|id| *id == o.id)
                && self.available(o)
                && !retry.blocked_vendors.contains(&o.model_vendor)
                && (card.spec.kind != CardKind::Build
                    || self.judge_of(&card.goal_id, o)?.possible())
            {
                routes.push(o.clone());
            }
        }
        let author = match &card.spec.acceptance {
            Some(a) if card.spec.kind == CardKind::Build => last_success(self.conn, &a.card)?,
            _ => None,
        };
        let wrote_tests = |o: &Offering| {
            let author = author.as_ref();
            author.is_some_and(|author| o.id == author.offering_id)
        };
        // For a review another vendor counts before those two preferences (§30 X31).
        if let Some(review) = premise::due(self.conn, card)? {
            let mut routes: Vec<_> = routes.iter().collect();
            routes.sort_by_key(|o| (wrote_tests(o), retry.avoid.contains(&o.id)));
            let found = router::select_verify(routes, &review.makers());
            if let Some((o, rank)) = found.filter(|(_, rank)| *rank != Diversity::SameModelFresh) {
                return Ok(Some(Route {
                    offering: o.clone(),
                    effort: o.effort.clone(),
                    review: Some((review, rank)),
                }));
            }
        }
        if routes.iter().any(|o| !wrote_tests(o)) {
            routes.retain(|o| !wrote_tests(o));
        }
        // When both preferences cannot hold, avoid the test author first.
        if routes.iter().any(|o| !retry.avoid.contains(&o.id)) {
            routes.retain(|o| !retry.avoid.contains(&o.id));
        }
        let ladder = router::effort_ladder(&routes, card.spec.size_planned);
        let step = router::ladder_step(&ladder, lin.strikes as usize).cloned();
        Ok(step.map(|(offering, effort)| Route {
            offering,
            effort,
            review: None,
        }))
    }

    /// Who could judge what this route builds for the goal (§8.4).
    fn judge_of(&self, goal: &str, o: &Offering) -> Result<Judged> {
        Ok(single::judged(
            self.conn,
            goal,
            &[(&o.model_vendor, &o.model)],
            self.verifiers,
            &self.stops,
            &self.unavailable,
        )?)
    }

    #[cfg(test)]
    pub(crate) fn planned_route_for_test(
        &self,
        cards: &[Card],
        card: &Card,
    ) -> Result<Option<(Offering, Option<String>)>> {
        let route = self.route(cards, card)?;
        Ok(route.map(|r| (r.offering, r.effort)))
    }

    fn attempt(
        &mut self,
        index: usize,
        cards: &Arc<[Card]>,
        route: Route,
        bind: &mut impl FnMut(&Offering) -> bool,
    ) -> Result<Scheduled> {
        let c = &cards[index];
        let (o, effort) = (&route.offering, route.effort.as_deref());
        let pins = if c.spec.kind == CardKind::Build {
            match self.pins(c, cards) {
                Ok(Some((_, own))) => vec![own],
                Ok(None) => return Ok(Scheduled::Idle),
                Err(e) => {
                    self.hold(c, HoldKind::Infra, &format!("cannot load acceptance: {e}"))?;
                    return Ok(Scheduled::Held);
                }
            }
        } else {
            vec![]
        };
        let (base, start, seed) = {
            let _lock = match self.git.lock(LOCK) {
                Ok(l) => l,
                Err(LockError::Busy(_)) => return Ok(Scheduled::Idle),
                Err(e) => return Err(Error::Candidate(e.into())),
            };
            let base = self.git.rev_parse(MAIN_REF)?;
            let start = if pins.is_empty() {
                self.git.tree_of(&base)?
            } else {
                acceptance::build_start_tree(self.git, &base, &pins, None)?
            };
            let seed = read::kv_get(self.conn, &key(c, "resume_seed"))?
                .and_then(|seed| super::seed::tree(self.git, &seed, &start));
            (base, start, seed)
        };
        let problems = intake::base_tree_problems(&c.spec, &tree_paths(self.git, &start)?);
        if !problems.is_empty() {
            self.hold(
                c,
                HoldKind::CardProblem,
                &format!("invalid start tree: {problems:?}"),
            )?;
            return Ok(Scheduled::Held);
        }
        if self.owns_only_ignored(c, &start) {
            self.hold(
                c,
                HoldKind::CardProblem,
                "git ignores every path the card may change, so its work could not be collected",
            )?;
            return Ok(Scheduled::Held);
        }
        // What the attempt is told and what it is checked against: see `decisions::for_attempt`.
        let now = self.now();
        let records = decisions::load(self.git, &base)?;
        self.note_broken_decisions(&records.broken, now)?;
        let decisions = decisions::applying(&records.in_force(now), &c.spec);
        if let Some(numbers) = decisions::leaving_nothing(&decisions, &c.spec) {
            self.hold(
                c,
                HoldKind::CardProblem,
                &format!("decision {numbers} forbids every path the card may change"),
            )?;
            return Ok(Scheduled::Held);
        }
        let goal = read::get_goal(self.conn, &c.goal_id)?.ok_or(Error::Invalid("missing goal"))?;
        let full_test = read::kv_get(self.conn, &format!("repo:{}:full_test", self.repo))?
            .filter(Value::is_object)
            .as_ref()
            .map(super::codec::criterion)
            .transpose()
            .map_err(|_| Error::Invalid("invalid full test criterion"))?;
        let mut handoff = read::kv_get(self.conn, &key(c, "handoff"))?.filter(|v| !v.is_null());
        let hint = crate::hold_actions::pending_hint(self.conn, &c.id)?;
        if let Some(hint_text) = &hint {
            match handoff.as_mut() {
                Some(Value::Object(map)) => {
                    map.insert("human_hint".to_owned(), Value::String(hint_text.clone()));
                }
                _ => {
                    handoff = Some(json!({ "human_hint": hint_text }));
                }
            }
        }
        let test_after_build = c.spec.kind == CardKind::Test
            && self.red_base(c, cards, &base).ok().flatten().is_some();
        let on_base = super::planning::on_base(self.conn, c)?;
        let (skills, skills_used) = crate::skills::of_card(self.conn, c)?;
        if self.interrupted() || !bind(o) || self.interrupted() {
            return Ok(Scheduled::Idle);
        }
        let id = write(self.conn, |tx| {
            let id = work::issue_id(tx, IdKind::Attempt)?;
            work::insert_attempt(
                tx,
                &NewAttempt {
                    id: &id,
                    card_id: &c.id,
                    lineage_id: &c.lineage_id,
                    role: kind_str(c.spec.kind),
                    offering_id: &o.id,
                    host_id: "local",
                    base_sha: &base,
                    start_tree: &start,
                    started_at: now,
                    pgid: None,
                },
            )?;
            let mut builder = json!({"model_vendor":o.model_vendor, "model":o.model});
            let mut started = json!({"effort":effort});
            if let Some((_, rank)) = &route.review {
                let mode = AttemptMode::PremiseReview.as_str();
                orch_store::v4::set_attempt_mode(tx, &id, mode)?;
                builder["review"] = json!(rank.as_str());
                started["mode"] = json!(mode);
            }
            kv_set(tx, &format!("attempt:{id}:builder"), &builder, now)?;
            if !skills_used.is_empty() {
                orch_store::v4::set_attempt_skills(tx, &id, &skills_used)?;
            }
            if let Some(hint_text) = &hint {
                crate::hold_actions::record_hint_carrier(tx, &c.id, hint_text, &id, now)?;
            }
            state(tx, c, "running", now)?;
            event(
                tx,
                "attempt_started",
                Level::Info,
                &[("card", &c.id), ("attempt", &id)],
                started,
                now,
            )?;
            Ok(id)
        })?;
        if let Some(places) = &mut self.places {
            places.started(&id, now);
        }
        Ok(Scheduled::Issued(Box::new(Inputs {
            cards: Arc::clone(cards),
            index,
            goal_prompt: super::planning::goal_brief(self.conn, &goal, &c.id)?,
            full_test,
            mocks: crate::loopback::mocks(self.conn, self.repo)?,
            handoff,
            skills,
            decisions,
            review: match &route.review {
                Some((review, _)) => review.failed.clone(),
                None => Vec::new(),
            },
            test_after_build,
            on_base,
            attempt_id: id,
            started_at: now,
            offering: o.clone(),
            effort: effort.map(str::to_owned),
            base_sha: base,
            start_tree: start,
            seed_tree: seed,
        })))
    }

    /// Say once of each version of a file that it is no decision record, though it is named like
    /// one: no worker is told of it (§10).
    fn note_broken_decisions(&mut self, broken: &[(String, String)], now: f64) -> Result<()> {
        const NAMED: usize = 10;
        let key = format!("repo:{}:broken_decisions", self.repo);
        let told = read::kv_get(self.conn, &key)?.unwrap_or_else(|| json!([]));
        if told == json!(broken) {
            return Ok(());
        }
        let new: Vec<_> = broken
            .iter()
            .filter(|file| {
                !told
                    .as_array()
                    .is_some_and(|told| told.contains(&json!(file)))
            })
            .map(|(path, _)| path)
            .collect();
        write(self.conn, |tx| {
            kv_set(tx, &key, &json!(broken), now)?;
            if new.is_empty() {
                return Ok(());
            }
            event(
                tx,
                "source_repo",
                Level::Warn,
                &[("repo", self.repo)],
                json!({
                    "about":"unreadable decision records", "count":new.len(),
                    "paths":new.iter().take(NAMED).collect::<Vec<_>>(),
                }),
                now,
            )
        })?;
        Ok(())
    }

    /// Only a still-current running attempt can consume a completion. An
    /// existing end mark belongs to recovery, even if the row is still open.
    pub(super) fn finish_claim(&mut self, claim: &Claim, result: WorkResult) -> Result<()> {
        let job = claim.work();
        let stale = || Error::Invalid("stale worker completion");
        if !std::ptr::eq(self.git, job.git) || job.card.repo_id != self.repo {
            return Err(stale());
        }
        let cards = self.cards()?;
        let card = cards
            .iter()
            .find(|c| c.id == job.card.id)
            .ok_or_else(stale)?;
        let mut attempts = read::list_attempts_for_card(self.conn, &card.id)?;
        let a = attempts.pop().ok_or_else(stale)?;
        if card.state != CardState::Running
            || card.goal_id != job.card.goal_id
            || card.lineage_id != job.card.lineage_id
            || card.spec != job.card.spec
            || a.id != job.attempt_id
            || a.lineage_id != card.lineage_id
            || a.role != kind_str(card.spec.kind)
            || a.offering_id != job.offering.id
            || a.host_id != "local"
            || a.base_sha != job.base_sha
            || a.start_tree != job.start_tree
            || a.started_at != claim.inputs.started_at
            || a.ended_at.is_some()
            || a.outcome.is_some()
            || attempts.iter().any(|other| other.ended_at.is_none())
            || work::attempt_end_mark(self.conn, job.attempt_id)?.is_some()
        {
            return Err(stale());
        }
        let (result, facts) = result.split();
        self.record_facts(card, &a.id, &job.offering.id, &facts)?;
        // A worker the manager ended may report the kill as a failure; it is never the
        // card's fault (§11.2, §17.5), as the reference treats an external stop.
        // Preserve critical/route failures (leaks, auth, drift, quota) that a stop
        // cannot manufacture and that already happened before the stop took effect.
        let spent = facts.usage.as_ref();
        if let Some(kind) = claim.stop_kind() {
            match result {
                WorkResult::Stopped { tree } => {
                    return self.finish_stopped(
                        card,
                        &a.id,
                        job.base_sha,
                        tree,
                        kind.into(),
                        spent,
                    );
                }
                WorkResult::Infra(
                    WorkerFailure::Transient
                    | WorkerFailure::Killed
                    | WorkerFailure::NotStarted
                    | WorkerFailure::Timeout
                    | WorkerFailure::Snapshot,
                )
                | WorkResult::Failed(_) => {
                    return self.finish_stopped(
                        card,
                        &a.id,
                        job.base_sha,
                        None,
                        kind.into(),
                        spent,
                    );
                }
                _ => {}
            }
        }
        // §5: the machine, and not the task, may have ended it.
        let result = match result {
            WorkResult::Failed(_) if facts.timed_out && facts.pressure.long() => {
                WorkResult::Infra(WorkerFailure::Overloaded)
            }
            WorkResult::Infra(WorkerFailure::Killed) if facts.pressure.now => {
                let tree = restart_seed(self.git, &a);
                return self.finish_stopped(card, &a.id, job.base_sha, tree, KILLED, spent);
            }
            result => result,
        };
        // The worker's immutable input may predate changes to siblings. Use
        // their current states when a strike could hold a whole lineage.
        self.finish(
            Work {
                card,
                cards: &cards,
                ..job
            },
            result,
            &facts,
        )
    }

    fn finish(&mut self, job: Work<'_>, result: WorkResult, facts: &Facts) -> Result<()> {
        let Work {
            card: c,
            cards,
            attempt_id: id,
            base_sha: base,
            start_tree: start,
            offering,
            ..
        } = job;
        // What the run used: nothing when its CLI never started, zeros when it did not say.
        let mut spent = facts.usage.clone();
        let infra = |engine: &mut Self, failure, spent: Option<&Usage>| {
            engine.worker_failure(c, cards, id, offering, failure, spent)
        };
        let mut status = None;
        let mut claims = Value::Null;
        let mut blocked = None;
        let mut package = None;
        let mut premise = None;
        let mut failed = None;
        let anchored = matches!(result, WorkResult::Collected(_));
        let tree = match result {
            WorkResult::Succeeded { tree, served_model } => {
                spent = Some(Usage {
                    served_model,
                    ..Usage::default()
                });
                status = Some("done".to_owned());
                Some(tree)
            }
            WorkResult::Blocked { tree, reason } => {
                spent = Some(Usage::default());
                status = Some("blocked".to_owned());
                blocked = Some(redact(&reason));
                tree
            }
            WorkResult::Failed(reason) => {
                failed = Some(redact(&reason));
                None
            }
            WorkResult::Infra(failure) => return infra(self, failure, spent.as_ref()),
            WorkResult::Observed(..) => return Err(Error::Invalid("nested worker result")),
            WorkResult::Stopped { tree } => {
                return self.finish_stopped(
                    c,
                    id,
                    base,
                    tree,
                    StopKind::All.into(),
                    spent.as_ref(),
                );
            }
            WorkResult::Collected(turn) => {
                spent = Some(turn.usage);
                if let Some(report) = turn.status {
                    let report = match job.review {
                        [] => report.of_no_review(),
                        _ => report,
                    };
                    status = Some(report.status);
                    claims = report.claims;
                    blocked = report.blocked_reason;
                    package = report.missing_dependency;
                    premise = report.premise_broken;
                    if let Some(said) = &premise {
                        failed = Some(format!("premise broken: {}", said.premise.text()));
                    }
                }
                if turn.tree.is_none() && blocked.is_none() && premise.is_none() {
                    if turn.refused {
                        failed = Some("worker tree refused".into());
                    } else if status.is_none() {
                        failed = Some("missing worker report".into());
                    } else {
                        return infra(self, WorkerFailure::Snapshot, spent.as_ref());
                    }
                }
                turn.tree
            }
        };
        let used = spent.as_ref().map(Usage::ledger);
        if used == Some(None) {
            return infra(self, WorkerFailure::Drift, spent.as_ref());
        }
        // Anchor the snapshot so git gc cannot remove a pending check or resume seed.
        let snapshot = tree
            .map(|tree| {
                if anchored {
                    return Ok(tree);
                }
                let _lock = self
                    .git
                    .lock(LOCK)
                    .map_err(|e| Error::Candidate(e.into()))?;
                let tree = self.git.tree_of(&tree)?;
                let head = self.git.commit_for_tree(&tree, Some(base))?;
                self.git.set_ref(&format!("{WIP_PREFIX}{id}"), &head)?;
                Ok::<_, Error>(tree)
            })
            .transpose();
        let Ok(tree) = snapshot else {
            return infra(self, WorkerFailure::Snapshot, spent.as_ref());
        };
        let changed = tree.as_deref().is_some_and(|t| t != start);
        let mut reason = blocked.as_deref().map(|s| format!("worker blocked: {s}"));
        if blocked.is_none() && premise.is_none() && tree.is_some() {
            // DN-17(a): a clean turn without a valid report can only advance
            // on a visible change. Keep status absent in the durable mark.
            if status.is_none() {
                if changed {
                    reason = Some("missing worker report, checking changes".into());
                } else {
                    failed = Some("missing worker report".into());
                }
            } else if !changed {
                failed = Some(super::scope::no_change(facts));
            }
            if let Some(tree) = tree.as_deref().filter(|_| failed.is_none())
                && self.fix_changed_nothing(c, start, tree)?
            {
                failed = Some("the fix left the judged change as it was".into());
            }
        }
        let now = self.now();
        let mark = EndMark {
            outcome: if failed.is_some() {
                Outcome::TaskFail
            } else {
                Outcome::Succeeded
            },
            counts_as_failure: failed.is_some(),
            reason: failed.or(reason).map(|s| py_prefix(&s, 500).to_owned()),
            worker_status: status,
            blocked_reason: blocked,
            leaked: false,
            result_tree: tree,
            changed,
            claims,
            package,
            premise,
            at: now,
        };
        // DN-15: the mark must survive a rollback of the second transaction.
        write(self.conn, |tx| {
            work::set_attempt_end_mark(tx, id, &json!(mark))
        })?;
        let handoff = self.end_handoff(c, id, &mark, false)?;
        write(self.conn, |tx| {
            let source = Source::Worker(used.flatten());
            mark.apply(tx, c, cards, id, source, handoff, now)
        })?;
        Ok(())
    }

    pub(super) fn dispatch_check(
        &mut self,
        c: &Card,
        cards: &[Card],
        a: &AttemptRow,
    ) -> Result<bool> {
        self.check_attempt(c, cards, a, None)?;
        Ok(true)
    }

    pub(super) fn check_attempt(
        &mut self,
        c: &Card,
        cards: &[Card],
        a: &AttemptRow,
        local: Option<&Checks<'_>>,
    ) -> Result<()> {
        let now = self.now();
        let tree = a
            .result_tree
            .as_deref()
            .ok_or(Error::Invalid("missing worker tree"))?;
        let decisions = decisions::for_attempt(self.git, &a.base_sha, a.started_at, &c.spec)?;
        if let Some(checks) = local
            && checks.place.is_none()
        {
            let (paths, ids) = goal_inputs(c, cards);
            // A failed preliminary scan defers to the full check when a place is ready.
            if let Ok(Some(fail)) = checks.early_failure(
                self.git,
                &c.spec,
                (&a.start_tree, tree),
                &paths,
                &ids,
                &decisions,
            ) && !super::runtime::pending_stop(checks.paths)
            {
                let mark = EndMark::load(self.conn, &a.id)?;
                self.checked(
                    c,
                    cards,
                    a,
                    mark.as_ref(),
                    Completion {
                        result: Ok(fail),
                        evidence: None,
                        earlier: String::new(),
                        paths: Some(checks.paths),
                    },
                )?;
            }
            return Ok(());
        }
        let pins = if c.spec.kind == CardKind::Build {
            match self.pins(c, cards) {
                Ok(Some(pins)) if !self.tests_remade(c, cards, a, Some(&pins.1))? => Some(pins),
                Ok(_) => {
                    write(self.conn, |tx| state(tx, c, "waiting", now))?;
                    return Ok(());
                }
                Err(e) => {
                    return self.hold(c, HoldKind::Infra, &format!("cannot load acceptance: {e}"));
                }
            }
        } else {
            None
        };
        let globs = pins
            .as_ref()
            .map_or(&[][..], |(full, _)| full.paths.as_slice());
        if c.spec.kind == CardKind::Test && c.state == CardState::Checking {
            write(self.conn, |tx| state(tx, c, "red_check", now))?;
        }
        let mark = EndMark::load(self.conn, &a.id)?;
        let blocked = mark.as_ref().filter(|m| m.blocked());
        let cid = self
            .git
            .diff_text(&a.start_tree, tree, globs)
            .ok()
            .map(|d| content_id(&d))
            .filter(|s| !s.is_empty());
        let size_globs = pins.as_ref().map_or_else(
            || {
                c.spec
                    .acceptance
                    .as_ref()
                    .map_or(&[][..], |a| a.paths.as_slice())
            },
            |(_, own)| own.paths.as_slice(),
        );
        // Tests keep nothing that would be hard to undo.
        let one_way = (c.spec.kind != CardKind::Test)
            .then(|| oneway::of_change(self.git, &a.start_tree, tree, size_globs))
            .transpose()?
            .unwrap_or_default();
        let size = actual_size(self.git, &a.start_tree, tree, size_globs)
            .ok()
            .map(|size| size.with_one_way(&one_way));
        // A raise goes on the verdict record and on the card's row (§8.3).
        let raise = size.as_ref().and_then(|size| {
            sizing::raise_note(c.spec.size_planned, size, c.spec.untrusted_inputs)
        });
        let raised = key(c, "size_raised");
        let was_raised = read::kv_get(self.conn, &raised)?.is_some_and(|v| !v.is_null());
        if local.is_some_and(|checks| super::runtime::pending_stop(checks.paths)) {
            return Ok(());
        }
        write(self.conn, |tx| {
            work::set_attempt_content_id(tx, &a.id, cid.as_deref())?;
            work::set_attempt_size(tx, &a.id, size.as_ref().map(|s| s.size.as_str()))?;
            oneway::store(tx, &a.id, one_way)?;
            if raise.is_some() || was_raised {
                kv_set(tx, &raised, &json!(raise.as_ref().map(|r| r.view())), now)?;
            }
            Ok(())
        })?;
        if blocked.is_none()
            && cid.is_some()
            // DN-01 uses only exact, nonempty content IDs. A legacy verdict
            // with a missing content ID can also match the empty patch key.
            && let Some(fail) = work::lineage_fails_by_patch_id(self.conn, &c.id, "", cid.as_deref())?
                .into_iter().rev().find(|v| v.content_id == cid)
        {
            // Hand over the earlier FAIL's findings: the worker repeated that change (DN-01).
            let mut feedback = self.handoff(c, a, "verifier_fail")?;
            feedback.verdict(&fail.verdict, &fail.findings, &fail.repro_tests);
            feedback.counterexamples(&super::repro::load(self.conn, &fail.id)?);
            write(self.conn, |tx| {
                if local.is_some_and(|checks| super::runtime::pending_stop(checks.paths)) {
                    return Ok(());
                }
                feedback.save(tx, "same change as a failed verdict", now)?;
                strike(
                    tx,
                    c,
                    cards,
                    "same change as a failed verdict",
                    Some(&a.id),
                    Some(&fail.id),
                    now,
                )
            })?;
            return Ok(());
        }
        let (paths, ids) = goal_inputs(c, cards);
        let required = required_ids(c, cards);
        let red_base = if matches!(c.spec.kind, CardKind::Test | CardKind::Chore) {
            self.red_base(c, cards, &a.base_sha)?
        } else {
            None
        };
        let proofs = match local {
            Some(checks) => {
                let from = (tree, a.base_sha.as_str());
                CardProofs::of(self.conn, self.git, checks.paths, c, from, now)?
            }
            None => None,
        };
        let job = Check {
            git: self.git,
            card: c,
            attempt_id: &a.id,
            base_tree: &self.git.tree_of(&a.base_sha)?,
            red_base_tree: red_base.as_deref(),
            on_base: super::planning::on_base(self.conn, c)?,
            pin: pins.as_ref().map(|(_, own)| own),
            from_tree: &a.start_tree,
            tree,
            recheck: false,
            acceptance_paths: &paths,
            decisions: &decisions,
            test_ids: &ids,
            required_test_ids: &required,
            proofs: proofs.as_ref(),
        };
        let mut told = String::new();
        let (result, evidence) = if let Some(checks) = local {
            let Some(place) = checks.place.as_ref() else {
                return Ok(());
            };
            let builds = rules::red_check_builds(c, cards);
            checks.load_baseline(self.conn, &c.repo_id, job.base_tree)?;
            let earlier = match blocked {
                None => self.earlier_counterexamples(c, cards, checks)?,
                Some(_) => None,
            };
            // Local checks run aside while the manager thread answers people.
            let outcome = super::ports::aside(self.pump.as_deref_mut(), self.conn, || {
                checks.run(&job, place, &builds)
            });
            if let Some(earlier) = earlier
                && matches!(&outcome, Ok(Some(r)) if r.result == CheckResult::Pass)
            {
                told = self.run_again(c, earlier, tree);
            }
            let now = self.now();
            checks.save_baselines(self.conn, &c.repo_id, now)?;
            // A stop of the card (or of everything) answered while the checks ran leaves the
            // card where it is: its result neither moves it nor counts (§11.2).
            self.refresh_routes()?;
            if super::runtime::pending_stop(checks.paths) || self.stopped("card", &c.id) {
                return Ok(());
            }
            // So does a policy applied from the socket meanwhile (§27.4): the result is the
            // old policy's, and the next step checks the same attempt with the new one.
            if self.pump.is_some()
                && checks
                    .policy
                    .is_some_and(|policy| !super::runtime::policy_current(self.conn, policy))
            {
                return Ok(());
            }
            if let Some(proofs) = &proofs {
                proofs.store(self.conn)?;
            }
            match outcome {
                Ok(None) | Err(Error::Pin(acceptance::PinError::Lock(LockError::Busy(_)))) => {
                    return Ok(());
                }
                Ok(Some(report)) => {
                    let evidence =
                        Evidence::new(&report, &job, place, checks.full_test.as_ref(), &builds);
                    (Ok(report.result), evidence)
                }
                Err(error) => (Err(error), None),
            }
        } else {
            let checker = self
                .checker
                .as_deref_mut()
                .ok_or(Error::Invalid("checker is not connected"))?;
            (Ok(checker.check(job)), None)
        };
        self.checked(
            c,
            cards,
            a,
            mark.as_ref(),
            Completion {
                result,
                evidence,
                earlier: told,
                paths: local.map(|checks| checks.paths),
            },
        )
    }

    /// Undo only this goal's build paths, newest first. Tests, chores and
    /// unrelated goals must still be present when the checker looks for red.
    fn red_base(&self, c: &Card, cards: &[Card], base: &str) -> Result<Option<String>> {
        use crate::gitops::{CanonicalError, Run, check_oid};
        let mut tree = None;
        for row in work::goal_build_merges(self.conn, &c.goal_id)?
            .into_iter()
            .rev()
        {
            let (Some(head), Some(old)) = (row.candidate_sha, row.expected_old_sha) else {
                continue;
            };
            let result = self.git.run(
                &[
                    "merge-base",
                    "--is-ancestor",
                    check_oid(&head).map_err(CanonicalError::from)?,
                    base,
                ],
                Run {
                    ok: &[0, 1],
                    ..Default::default()
                },
            );
            let held = match result {
                Ok(result) => result.returncode == 0,
                // Git fails for a build whose commit is gone as well, which is in no base.
                // Where it cannot say, the check waits: with the build still in the base, new
                // tests would pass there and count as never red.
                Err(error) => super::landing::holds(&self.git.path, &head, base)
                    .map_err(|_| CanonicalError::from(error))?,
            };
            if !held {
                continue;
            }
            let Some(build) = cards.iter().find(|b| b.id == row.card_id) else {
                continue;
            };
            tree = Some(self.git.overlay(
                tree.as_deref().unwrap_or(base),
                &old,
                &build.spec.owns_paths,
            )?);
        }
        Ok(tree)
    }

    /// A delayed review may only consume the success recorded for these
    /// exact immutable trees, pin, criteria, complete goal and local interpreter.
    pub(super) fn has_local_pass(
        &self,
        c: &Card,
        cards: &[Card],
        a: &AttemptRow,
        checks: &Checks<'_>,
    ) -> Result<bool> {
        let Some(place) = checks.place.as_ref().filter(|p| p.is_local()) else {
            return Ok(false);
        };
        let pins = if c.spec.kind == CardKind::Build {
            let Some(pins) = self.pins(c, cards)? else {
                return Ok(false);
            };
            Some(pins)
        } else {
            None
        };
        let (paths, ids) = goal_inputs(c, cards);
        let red_base = if c.spec.kind == CardKind::Test {
            self.red_base(c, cards, &a.base_sha)?
        } else {
            None
        };
        let tree = a
            .result_tree
            .as_deref()
            .ok_or(Error::Invalid("missing result tree"))?;
        let from = (tree, a.base_sha.as_str());
        let proofs = CardProofs::of(self.conn, self.git, checks.paths, c, from, self.now())?;
        let decisions = decisions::for_attempt(self.git, &a.base_sha, a.started_at, &c.spec)?;
        let job = Check {
            git: self.git,
            card: c,
            attempt_id: &a.id,
            base_tree: &self.git.tree_of(&a.base_sha)?,
            red_base_tree: red_base.as_deref(),
            on_base: super::planning::on_base(self.conn, c)?,
            pin: pins.as_ref().map(|(_, own)| own),
            from_tree: &a.start_tree,
            tree,
            recheck: false,
            acceptance_paths: &paths,
            decisions: &decisions,
            test_ids: &ids,
            required_test_ids: test_ids(c),
            proofs: proofs.as_ref(),
        };
        let key = place.check_key(
            &job,
            checks.full_test.as_ref(),
            &rules::red_check_builds(c, cards),
        );
        self.conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM check_results WHERE repo_id=? AND card_id=?
             AND attempt_id=? AND from_tree=? AND tree=? AND config_key=?
             AND purpose='attempt' AND outcome IN ('pass', 'flaky'))",
                (&c.repo_id, &c.id, &a.id, job.from_tree, job.tree, key),
                |row| row.get(0),
            )
            .map_err(|_| Error::Invalid("cannot validate local check evidence"))
    }

    fn checked(
        &mut self,
        c: &Card,
        cards: &[Card],
        a: &AttemptRow,
        mark: Option<&EndMark>,
        completion: Completion<'_>,
    ) -> Result<()> {
        let Completion {
            result: report,
            evidence,
            earlier,
            paths,
        } = completion;
        let now = self.now();
        let retry = key(c, "check_infra_streak");
        let (checks, text) = match &report {
            Err(_) => ("error", String::new()),
            Ok(CheckResult::Pass) => ("pass", "checks passed".into()),
            Ok(CheckResult::CardProblem(s)) => ("card_problem", redact(s)),
            Ok(CheckResult::Fail(s)) => ("fail", redact(s)),
            Ok(CheckResult::Infra(s)) => {
                let n = read::kv_get(self.conn, &retry)?
                    .filter(|p| p["attempt"] == a.id)
                    .and_then(|p| p["n"].as_u64())
                    .unwrap_or(0)
                    .min(5) as u32
                    + 1;
                if n < INFRA_LIMIT {
                    write(self.conn, |tx| {
                        kv_set(tx, &retry, &json!({"attempt":a.id,"n":n}), now)
                    })?;
                    self.retry_at
                        .insert(c.id.clone(), now + 30.0 * f64::from(1 << (n - 1)));
                    return Ok(());
                }
                ("infra", redact(s))
            }
        };
        let blocked = mark.filter(|m| m.blocked());
        let problem = matches!(report, Ok(CheckResult::CardProblem(_)));
        let feedback = if let Some(mark) = blocked {
            let mut h = self.handoff(c, a, "succeeded")?;
            h.check(
                &text,
                Some(mark.blocked_reason.as_deref().unwrap_or_default()),
                Some(&mark.claims),
            );
            Some(h)
        } else if checks == "fail" {
            let mut h = self.handoff(c, a, "task_fail")?;
            let empty = Value::Null;
            h.check(
                &text,
                None,
                mark.filter(|m| m.worker_status.is_none()).map(|_| &empty),
            );
            Some(h)
        } else {
            None
        };
        let mut feedback = feedback;
        if let (Some(h), Some(evidence)) = (feedback.as_mut(), &evidence) {
            h.failing(&evidence.tests);
        }
        let fp = problem.then(|| self.fingerprint(c, None)).transpose()?;
        write(self.conn, |tx| {
            // Handoff and fingerprint preparation can involve additional Git reads.
            if paths.is_some_and(super::runtime::pending_stop) {
                return Ok(());
            }
            if let Some(evidence) = &evidence {
                evidence.store(tx, c, a, now)?;
                if checks == "pass" && blocked.is_none() {
                    let mut summary = String::from(if evidence.executed {
                        if c.spec.kind == CardKind::Test {
                            "Path, static and red checks passed on a disposable local copy."
                        } else {
                            "Path and static checks and all configured local tests passed."
                        }
                    } else {
                        "Path and static checks passed. No criteria or full test configured."
                    });
                    if mark.is_some_and(|m| m.worker_status.is_none()) {
                        summary.push_str(" The worker did not provide a structured status.");
                    }
                    summary.push_str(&earlier);
                    kv_set(tx, &key(c, "check_summary"), &json!(summary), now)?;
                }
            }
            if report.is_ok() || blocked.is_some() {
                kv_set(tx, &retry, &Value::Null, now)?;
                super::engine::reset_infra(tx, c, now)?;
            }
            if report.is_err() {
                event(
                    tx,
                    "check_failed",
                    Level::Warn,
                    &[("card", &c.id), ("attempt", &a.id)],
                    json!({"stage":"manager","reason":"manager error during checks"}),
                    now,
                )?;
            } else if checks != "pass" {
                event(
                    tx,
                    "check_failed",
                    Level::Info,
                    &[("card", &c.id), ("attempt", &a.id)],
                    evidence.as_ref().map_or_else(
                        || json!({"stage":checks,"infra":checks=="infra"}),
                        |ev| {
                            json!({"stage":ev.stage,"infra":false,"failures":ev.failures,
                            "false_tests":ev.tests.false_tests})
                        },
                    ),
                    now,
                )?;
            }
            if let Some(feedback) = feedback {
                let reason = match blocked {
                    Some(m) if !problem => format!(
                        "blocked: {}",
                        m.blocked_reason.as_deref().unwrap_or_default()
                    ),
                    _ => text.clone(),
                };
                feedback.save(tx, &reason, now)?;
            }
            if let Some(mark) = blocked {
                let reason = mark.blocked_reason.as_deref().unwrap_or_default();
                let mut facts = json!({"checks":checks,"check_report":py_prefix(&text, 4000)});
                if checks == "fail" {
                    facts["test_ids"] = json!(test_ids(c));
                }
                kv_set(
                    tx,
                    &key(c, "resume_seed"),
                    &json!({"attempt":a.id,"start_tree":a.start_tree,"tree":a.result_tree}),
                    now,
                )?;
                if problem {
                    facts["blocked_reason"] = json!(reason);
                    return hold(
                        tx,
                        c,
                        HoldKind::CardProblem,
                        &text,
                        fp.as_ref(),
                        Some(&facts),
                        now,
                    );
                }
                if mark.waits_for_package(tx, c, &a.id, now)? {
                    return Ok(());
                }
                return hold(
                    tx,
                    c,
                    HoldKind::Blocked,
                    &format!("blocked: {reason}"),
                    None,
                    Some(&facts),
                    now,
                );
            }
            match report {
                Err(_) => {
                    super::end_mark::retry_infra(tx, c, now, "manager error during checks", None)
                }
                Ok(CheckResult::Pass) => state(tx, c, "judging", now),
                Ok(CheckResult::CardProblem(_)) => {
                    hold(tx, c, HoldKind::CardProblem, &text, fp.as_ref(), None, now)
                }
                Ok(CheckResult::Fail(_)) => strike(tx, c, cards, &text, Some(&a.id), None, now),
                Ok(CheckResult::Infra(_)) => hold(tx, c, HoldKind::Infra, &text, None, None, now),
            }
        })?;
        Ok(())
    }
}

pub(crate) fn goal_inputs(c: &Card, cards: &[Card]) -> (Vec<String>, Vec<String>) {
    let goal: Vec<_> = cards
        .iter()
        .filter(|other| other.goal_id == c.goal_id)
        .cloned()
        .collect();
    rules::goal_acceptance(&goal)
}

pub(super) fn actual_size(
    git: &Canonical,
    from: &str,
    tree: &str,
    globs: &[String],
) -> Result<SizeAssessment> {
    let stats: Vec<_> = git
        .numstat(from, tree, globs)?
        .into_iter()
        .map(|s| sizing::NumStat {
            path: glob_text(&s.path).into_owned(),
            added: s.added,
            deleted: s.deleted,
        })
        .collect();
    let mut paths = Vec::new();
    let mut texts = Vec::new();
    for change in git.changes(from, tree, globs)? {
        let path = glob_text(&change.path).into_owned();
        if path
            .rsplit('/')
            .next()
            .is_some_and(|p| p.eq_ignore_ascii_case("pyproject.toml"))
        {
            let read = |blob: &str| git.blob_text(blob, u64::MAX).map(|b| b.text.into_bytes());
            texts.push((
                path.clone(),
                (
                    change.old_blob.as_deref().map(read).transpose()?,
                    change.new_blob.as_deref().map(read).transpose()?,
                ),
            ));
        }
        paths.push(path);
    }
    Ok(sizing::actual_size(
        &stats,
        &paths,
        globs,
        &texts,
        &sizing::DEFAULT_THRESHOLDS,
    ))
}

#[cfg(test)]
mod tests {
    use super::super::resident::tests::{StepClock, card, commit_main, registered};
    use super::*;

    type Test<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    /// On a base taken for one without the build, tests of the build pass, which counts against
    /// the worker that wrote them.
    #[test]
    fn the_red_check_waits_while_git_cannot_say_whether_the_build_is_in_its_base() -> Test {
        let tmp = tempfile::tempdir()?;
        let paths = registered(tmp.path())?;
        let mut db = orch_store::open(paths.db())?;
        let git = super::super::runtime::registered(&paths, &db, "R1")?;
        commit_main(&git, "base.txt", "base\n")?;
        let old = git.rev_parse("refs/heads/main")?;
        commit_main(&git, "feature.txt", "feature\n")?;
        let tree = git.tree_of("refs/heads/main")?;
        let build = git.commit_for_tree(&tree, Some(&old))?;
        let later = git.commit_for_tree(&tree, Some(&build))?;
        let base = git.commit_for_tree(&tree, Some(&later))?;
        card(&mut db, "C00002", "checking", 2.0)?;
        db.execute(
            "UPDATE cards SET kind = 'build', spec = json_set(spec, '$.kind', 'build', \
             '$.owns_paths', json_array('feature.txt')) WHERE id = 'C00001'",
            [],
        )?;
        db.execute(
            "INSERT INTO merges (id, card_id, repo_id, candidate_sha, expected_old_sha, status, \
             enqueued_at, updated_at, merged_at) \
             VALUES ('M1', 'C00001', 'R1', ?1, ?2, 'merged', 1, 1, 1)",
            (&build, &old),
        )?;
        let clock = StepClock(std::cell::Cell::new(5.0));
        let engine = Engine::for_phase(&mut db, "R1", &git, &[], None, &clock);
        let cards = engine.cards()?;
        let test = &cards[1];

        let undone = engine.red_base(test, &cards, &base)?;
        assert!(undone.is_some_and(|tree| Some(tree) != git.tree_of(&base).ok()));
        assert_eq!(engine.red_base(test, &cards, &old)?, None);
        // Git cannot read the history of the base for a moment.
        let object = git.path.join("objects").join(&later[..2]).join(&later[2..]);
        let away = tmp.path().join("away");
        std::fs::rename(&object, &away)?;
        let unknown = engine.red_base(test, &cards, &base);
        std::fs::rename(&away, &object)?;
        // The step is tried again.
        assert!(matches!(unknown, Err(Error::Git(_))), "{unknown:?}");
        Ok(())
    }

    /// A build whose commit is gone from the repository is in no base there.
    #[test]
    fn the_red_check_leaves_out_a_build_whose_commit_is_gone() -> Test {
        let tmp = tempfile::tempdir()?;
        let paths = registered(tmp.path())?;
        let mut db = orch_store::open(paths.db())?;
        let git = super::super::runtime::registered(&paths, &db, "R1")?;
        commit_main(&git, "base.txt", "base\n")?;
        let base = git.rev_parse("refs/heads/main")?;
        db.execute("UPDATE cards SET kind = 'build'", [])?;
        db.execute(
            "INSERT INTO merges (id, card_id, repo_id, candidate_sha, expected_old_sha, status, \
             enqueued_at, updated_at, merged_at) \
             VALUES ('M1', 'C00001', 'R1', ?1, ?2, 'merged', 1, 1, 1)",
            ("1".repeat(40), &base),
        )?;
        let clock = StepClock(std::cell::Cell::new(5.0));
        let engine = Engine::for_phase(&mut db, "R1", &git, &[], None, &clock);
        let cards = engine.cards()?;
        assert_eq!(engine.red_base(&cards[0], &cards, &base)?, None);
        Ok(())
    }
}
