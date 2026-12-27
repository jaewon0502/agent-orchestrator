//! The new plan for a card whose premise review found a broken premise (DESIGN.md §25.5 U54,
//! §27.14, §30 X31): one planning call for the cards that take its place. The manager runs the
//! counterexample of the review again first, and only one that shows the same lets the plan
//! change the acceptance tests. In Auto the first plan of a lineage that keeps them is taken
//! at once; every other one waits on the held card for the person.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Instant;

use orch_contract::{Blueprint, CommandSpec, EnvVar, MockBoundary, PremiseReport};
use orch_store::read::{self, CardRow};
use orch_store::{Connection, StoreError, Transaction, v4};
use serde_json::json;

use super::super::engine::{Error, Result};
use super::super::premise::{self, Wanted};
use super::{
    Context, Goal, PLAN_ROUNDS, PlanCall, PlanReply, Planner, Planning, RETRY_S, call_began,
    decided, draft, load, main_base, main_tree, malformed, prompt, reason, spent,
};
use crate::cards;
use crate::gitops::Canonical;
use crate::hold_actions;
use crate::model::{CardKind, CardSpec};
use crate::pasted;
use crate::phase0::proof::reproduces;
use crate::phase0::session;
use crate::router::Offering;
use crate::stacks::Stack;

/// How long the command of a counterexample may take.
const SHOWN_TIMEOUT_S: u64 = 300;

/// The plan that is made now.
pub(super) struct Task {
    wanted: Wanted,
    goal_id: String,
    offering: Offering,
    cancel: Arc<AtomicBool>,
    started: Instant,
    /// The newest event when the call started.
    since: i64,
    thread: JoinHandle<Reply>,
}

/// The planner, whether the counterexample showed the same again, and the answer.
type Reply = (Box<dyn Planner>, Option<bool>, PlanReply);

impl Task {
    pub(super) fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub(super) fn end(self) {
        self.cancel();
        let _ = self.thread.join();
    }
}

/// The command of a counterexample as the manager runs it: a test runner without the options a
/// card may not set, or `python`, `node` or a script of the repository (§27.8 rule 1). None for
/// any other.
fn command(argv: &[String], stack: Stack, python: &str) -> Option<CommandSpec> {
    let starts =
        |prefix: &[&str]| argv.len() >= prefix.len() && prefix.iter().eq(&argv[..prefix.len()]);
    let mut runners = cards::RUNNER_PREFIXES.iter();
    let runner = runners.find(|(_, prefixes)| prefixes.iter().any(|p| starts(p)));
    let first = argv.first()?.as_str();
    let mut run = argv.to_vec();
    match (runner, first) {
        (Some((runner, _)), _) => {
            if (1..argv.len()).any(|i| cards::refused_flag(runner, argv, i).is_some()) {
                return None;
            }
            if *runner == "pytest" && !first.starts_with("python") {
                run.splice(..1, [python, "-m", "pytest"].map(str::to_owned));
            }
        }
        (None, "python" | "python3" | "node") => {}
        (None, script) => {
            let path = script.strip_prefix("./").unwrap_or(script);
            if !script.contains('/') || cards::path_problem(path).is_some() {
                return None;
            }
        }
    }
    if matches!(run[0].as_str(), "python" | "python3") {
        python.clone_into(&mut run[0]);
    }
    Some(CommandSpec {
        display: pasted::join(argv),
        argv: run,
        cwd: ".".to_owned(),
        env: match stack {
            Stack::Pytest => vec![EnvVar {
                name: "PYTHONPATH".to_owned(),
                value: "src:.".to_owned(),
            }],
            _ => Vec::new(),
        },
        timeout_s: SHOWN_TIMEOUT_S,
    })
}

/// What the thread needs to run a counterexample again.
struct Shown {
    state_root: std::path::PathBuf,
    tree: String,
    command: Option<CommandSpec>,
    observed: String,
    mocks: Vec<MockBoundary>,
}

impl Shown {
    fn again(&self, git: &Canonical, stopped: &dyn Fn() -> bool) -> bool {
        let Some(command) = &self.command else {
            return false;
        };
        let Ok(dir) = tempfile::Builder::new().prefix("orch-proof-").tempdir() else {
            return false;
        };
        let work = dir.path().join("tree");
        let run = |work: &Path| {
            let from = (self.state_root.as_path(), work);
            reproduces(from, command, &self.observed, &self.mocks, stopped)
        };
        git.write_files(&self.tree, &work).is_ok() && run(&work).unwrap_or(false)
    }
}

impl Planning {
    /// Make the next new plan, when no other call runs.
    pub(super) fn replan(&mut self, conn: &mut Connection, cx: &Context<'_>) -> Result<bool> {
        let now = cx.clock.now();
        let mut changed = false;
        for wanted in premise::wanted(conn)? {
            let card = wanted.card(conn)?;
            let Some(card) = card else {
                orch_store::write(conn, |tx| wanted.forget(tx))?;
                changed = true;
                continue;
            };
            if card.repo_id != cx.repo || self.busy() || self.waiting(&card.id) {
                continue;
            }
            if premise::stopped(conn, &card)? {
                continue;
            }
            // Without a planner or a design there is no plan to make.
            let goal = match self.connected {
                true => load(conn, &card.goal_id)?.filter(|g| g.blueprint.is_some()),
                false => None,
            };
            let started = match &goal {
                Some(goal) => self.start_replan(conn, cx, &wanted, &card, goal)?,
                None => false,
            };
            if !started && !self.waiting(&card.id) {
                orch_store::write(conn, |tx| wanted.give_up(tx, now))?;
            }
            changed = true;
        }
        Ok(changed)
    }

    /// Whether the call was started. When none could be, the card waits for a route or nobody
    /// ever makes the plan.
    fn start_replan(
        &mut self,
        conn: &mut Connection,
        cx: &Context<'_>,
        wanted: &Wanted,
        card: &CardRow,
        goal: &Goal,
    ) -> Result<bool> {
        let now = cx.clock.now();
        let Some(bp) = &goal.blueprint else {
            return Ok(false);
        };
        let offering = match self.route(conn, now)? {
            Ok(offering) => offering,
            Err(wait) => {
                // A person has to act before a route comes back: they are asked about the card.
                if wait.until.is_some() || !wanted.alone {
                    self.retry_at.insert(card.id.clone(), now + RETRY_S);
                }
                return Ok(false);
            }
        };
        let review = read::get_attempt(conn, &wanted.attempt)?
            .ok_or(Error::Invalid("missing review attempt"))?;
        let stack = Stack::designed(bp);
        let shown = match &wanted.broken.counterexample {
            Some(shown) if shown.reproduced.is_none() => Some(Shown {
                state_root: cx.paths.root.clone(),
                tree: review
                    .result_tree
                    .unwrap_or_else(|| review.start_tree.clone()),
                command: command(&shown.argv, stack, &cx.python.to_string_lossy()),
                observed: shown.observed.text().to_owned(),
                mocks: crate::loopback::mocks(conn, &card.repo_id)?,
            }),
            _ => None,
        };
        let handoff = read::kv_get(conn, &format!("card:{}:handoff", card.id))?;
        let replaced = hold_actions::replaced_with(conn, card)?;
        let filter = read::CardFilter {
            goal_id: Some(&card.goal_id),
            ..read::CardFilter::default()
        };
        let taken = crate::feedback::applied(conn, &card.goal_id)?;
        let slugs = read::list_cards(conn, filter)?.into_iter().map(|c| c.slug);
        let slugs: Vec<String> = slugs.collect();
        let tests = card.spec["acceptance"]["card"].as_str();
        let tests = tests.map(|id| read::get_card(conn, id)).transpose()?;
        let tests = tests.flatten().filter(|t| t.id != card.id).map(|t| t.slug);
        let cancel = Arc::new(AtomicBool::new(false));
        let mut call = PlanCall {
            git: Arc::clone(cx.git),
            // With the pinned tests of the card, which `main` does not have yet.
            tree: Some(review.start_tree),
            goal_id: card.goal_id.clone(),
            offering: offering.clone(),
            schema: draft::cards_schema(),
            prompt: String::new(),
            cancel: Arc::clone(&cancel),
        };
        let since = crate::control::newest_event(conn)?;
        call_began(conn, &offering, now)?;
        let Some(mut planner) = self.planner.take() else {
            return Ok(false);
        };
        let (session, bp) = (goal.session.clone(), bp.clone());
        let (root, asked) = (cx.paths.root.clone(), wanted.clone());
        let thread = std::thread::Builder::new()
            .name("orch-replan".to_owned())
            .spawn(move || {
                let mut broken = asked.broken;
                if let Some(seen) = &mut broken.counterexample
                    && let Some(shown) = &shown
                {
                    seen.reproduced = Some(shown.again(&call.git, &|| call.cancelled()));
                }
                call.prompt = prompt::replan(
                    (&session, &root, &bp),
                    &replaced,
                    &broken,
                    handoff.as_ref(),
                    &taken,
                    &slugs,
                    tests.as_deref(),
                    &asked.problems,
                );
                // Intake holds the new cards against the decisions of `main`.
                let decided = decided(&call.git, main_tree(&call.git).as_deref(), now);
                call.prompt.push_str(&decided);
                let reply = planner.plan(&call);
                let seen = broken.counterexample.and_then(|c| c.reproduced);
                (planner, seen, reply)
            })
            .map_err(|_| Error::Invalid("cannot start the planning thread"))?;
        self.replan = Some(Task {
            wanted: wanted.clone(),
            goal_id: card.goal_id.clone(),
            offering,
            cancel,
            started: Instant::now(),
            since,
            thread,
        });
        Ok(true)
    }

    /// Take the answer, if there is one. A plan that a stop interrupted is asked for again.
    pub(super) fn collect_replan(
        &mut self,
        conn: &mut Connection,
        cx: &Context<'_>,
    ) -> Result<bool> {
        let Some(task) = self.replan.take() else {
            return Ok(false);
        };
        let card = task.wanted.card(conn)?;
        if !task.thread.is_finished() {
            let ends = match &card {
                Some(card) => premise::stopped(conn, card)?,
                None => true,
            };
            if ends {
                task.cancel();
            }
            self.replan = Some(task);
            return Ok(false);
        }
        let Ok((planner, seen, reply)) = task.thread.join() else {
            return Err(Error::Invalid("the planning thread failed"));
        };
        self.planner = Some(planner);
        let now = cx.clock.now();
        let elapsed = task.started.elapsed().as_secs_f64();
        let usage = reply.usage.as_ref();
        spent(conn, &task.goal_id, &task.offering, usage, elapsed, now)?;
        let (Some(card), false) = (card, task.cancel.load(Ordering::Relaxed)) else {
            return Ok(true);
        };
        let mut wanted = task.wanted;
        if let Some(shown) = &mut wanted.broken.counterexample {
            shown.reproduced = seen;
        }
        let answer = match reply.answer {
            Ok(answer) => {
                self.faltered.remove(&task.offering.limit_owner);
                answer
            }
            Err(_) if crate::control::full_stop_since(conn, task.since)? => return Ok(true),
            Err(failure) => {
                orch_store::write(conn, |tx| wanted.save(tx, now))?;
                self.failed(conn, &card.id, &task.offering, failure, now)?;
                return Ok(true);
            }
        };
        let Some(goal) = load(conn, &task.goal_id)? else {
            return Ok(true);
        };
        let Some(bp) = &goal.blueprint else {
            return Ok(true);
        };
        match new_plan(conn, cx, &wanted, &card, bp, &answer, now)? {
            Ok(planned) => offer(conn, &wanted, &card, &planned, now)?,
            Err(problems) => {
                wanted.tries += 1;
                wanted.problems = problems;
                orch_store::write(conn, |tx| match wanted.tries < PLAN_ROUNDS {
                    true => wanted.save(tx, now),
                    false => wanted.give_up(tx, now),
                })?;
            }
        }
        Ok(true)
    }
}

/// The report of the review with its plan, and the card file of the plan.
type Planned = (PremiseReport, Vec<CardSpec>);

/// The cards of `answer` as a plan that can take the place of `card`, or what is wrong with
/// them.
fn new_plan(
    conn: &mut Connection,
    cx: &Context<'_>,
    wanted: &Wanted,
    card: &CardRow,
    bp: &Blueprint,
    answer: &str,
    now: f64,
) -> Result<std::result::Result<Planned, Vec<String>>> {
    let proofs = &bp.contracts.verification.proofs;
    let mut specs = match draft::cards(answer, Stack::designed(bp), proofs) {
        Err(why) => return Ok(Err(malformed(&why))),
        Ok(Err(errors)) => return Ok(Err(errors.iter().map(reason).collect())),
        Ok(Ok(specs)) => specs,
    };
    let last = card.spec["end_to_end"] == true;
    let milestone = v4::get_card_v4_fields(conn, &card.id)?.and_then(|f| f.milestone);
    for spec in &mut specs {
        // The goal keeps its one end-to-end card, unless that is the one planned again.
        spec.end_to_end &= last && spec.kind == CardKind::Test;
        if milestone.is_some() {
            spec.milestone.clone_from(&milestone);
        }
    }
    if last && !specs.iter().any(|s| s.end_to_end) {
        return Ok(Err(vec!["no card is \"end_to_end\"".to_owned()]));
    }
    let replaced = hold_actions::replaced_with(conn, card)?;
    let shown = wanted.broken.counterexample.as_ref();
    let kept = keep_checks(&replaced, &mut specs, Stack::designed(bp));
    let weakens = !kept || hold_actions::weakens(conn, &replaced, &specs)?;
    if weakens && shown.is_none_or(|c| c.reproduced != Some(true)) {
        let why = "the new cards leave out or write again a test, a check or a proof of the old \
                   one, and no counterexample shows that it is wrong";
        return Ok(Err(vec![why.to_owned()]));
    }
    let ids: Vec<String> = replaced.into_iter().map(|c| c.id).collect();
    let base = main_base(cx.git, now);
    let tried = session::try_intake(conn, &card.goal_id, &specs, &ids, base.as_ref(), now)
        .map_err(super::refused)?;
    if !tried.ok() {
        return Ok(Err(tried.errors.iter().map(reason).collect()));
    }
    let rounds = i64::from(wanted.tries + 1);
    let safety = super::limit_safety(conn, cx, bp, specs.len(), now)?;
    let mut plan = draft::preview(&specs, bp, rounds, Vec::new(), safety, &tried);
    crate::estimate::plan(conn, &mut plan)?;
    let Some(mut report) = hold_actions::premise_report(conn, &card.id)? else {
        return Err(Error::Invalid("missing premise report"));
    };
    report.replan = Some(plan);
    report.weakens_acceptance = weakens;
    let planned = (report, specs);
    Ok(match misfit(conn, wanted, card, &planned, now)? {
        Some(why) => Err(vec![why.to_owned()]),
        None => Ok(planned),
    })
}

/// Give the new cards every check of the `replaced` ones that the engine did not write, such as
/// one the person added: the planner has no word for it. The last new card of the kind gets it.
/// Whether there was one for each.
fn keep_checks(replaced: &[CardRow], specs: &mut [CardSpec], stack: Stack) -> bool {
    for old in replaced.iter().filter_map(hold_actions::spec_of) {
        let tests = old.acceptance.as_ref();
        let own = tests.and_then(|t| draft::own_tests(stack, &t.paths, &t.test_ids).ok());
        let alike = |s: &CardSpec| (s.kind == CardKind::Test) == (old.kind == CardKind::Test);
        let last = specs.iter().rposition(|s| {
            let mut others = specs.iter().filter(|o| alike(o));
            alike(s) && !others.any(|o| o.depends_on.contains(&s.slug))
        });
        for check in &old.done_criteria {
            if Some(check) == own.as_ref() {
                continue;
            }
            let Some(last) = last else { return false };
            if !specs[last].done_criteria.contains(check) {
                specs[last].done_criteria.push(check.clone());
            }
        }
    }
    true
}

/// Put the plan with the report of the review.
fn attach(
    tx: &Transaction<'_>,
    wanted: &Wanted,
    report: &PremiseReport,
    specs: &[CardSpec],
    now: f64,
) -> std::result::Result<(), StoreError> {
    v4::set_attempt_premise(tx, &wanted.attempt, &json!(report))?;
    hold_actions::save_replan_specs(tx, &wanted.attempt, specs, now)
}

/// Why the plan could not be taken now, if it could not: it is taken and undone.
fn misfit(
    conn: &mut Connection,
    wanted: &Wanted,
    card: &CardRow,
    (report, specs): &Planned,
    now: f64,
) -> Result<Option<&'static str>> {
    const FITS: &str = "it fits";
    let tried = orch_store::write(conn, |tx| {
        attach(tx, wanted, report, specs, now)?;
        hold_actions::replace(tx, card, "auto", now)?;
        Err::<(), _>(StoreError::Invalid(FITS))
    });
    match tried {
        Err(StoreError::Invalid(FITS)) | Ok(()) => Ok(None),
        Err(StoreError::Invalid(why)) => Ok(Some(why)),
        Err(e) => Err(e.into()),
    }
}

/// Auto takes the plan here and now, unless it asks for less than before or the person changed
/// the mode meanwhile: then the card is held for them. After a stop of the card the plan is
/// asked for again.
fn offer(
    conn: &mut Connection,
    wanted: &Wanted,
    card: &CardRow,
    (report, specs): &Planned,
    now: f64,
) -> Result<()> {
    let alone = wanted.alone
        && !report.weakens_acceptance
        && premise::takes_alone(conn, &card.goal_id, &wanted.lineage)?;
    orch_store::write(conn, |tx| {
        if premise::stopped(tx, card)? {
            return Ok(());
        }
        attach(tx, wanted, report, specs, now)?;
        if alone {
            wanted.forget(tx)?;
            premise::took_alone(tx, &wanted.lineage, now)?;
            hold_actions::replace(tx, card, "auto", now)
        } else {
            wanted.give_up(tx, now)
        }
    })?;
    Ok(())
}
