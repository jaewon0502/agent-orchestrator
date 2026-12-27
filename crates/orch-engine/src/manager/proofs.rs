//! The manager proves each finished milestone on the merged `main`, and the result of a card
//! that names a proof with the checks of that card (DESIGN.md §25.5, §27.8 rules 6 and 9). The
//! commands run in a throwaway checkout, those of a milestone on a thread of their own
//! and one milestone at a time; the manager's thread stores the bundle.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;

use orch_contract::{
    Blueprint, Check, MetricValue, Milestone, MockBoundary, PlaybookKind, ProofBundle, ProofKind,
    ProofPath, ProofStep,
};
use orch_store::{Connection, v4};
use serde_json::{Value, json};

use super::engine::{Error, Result, event};
use super::ports::Clock;
use super::previews::Previews;
use crate::events::Level;
use crate::gitops::Canonical;
use crate::loopback;
use crate::model::Card;
use crate::pasted;
use crate::phase0::gate;
use crate::phase0::proof::metric::Score;
use crate::phase0::proof::{
    CliProofRunRequest, ProofSelector, bundle_gate_passed, execute_cli_proofs, load_bundle, missed,
    none_ran, store_bundle,
};
use crate::state::StatePaths;
use crate::uxview::{Count, ProofRun, Shared, Turn};

/// How long a milestone waits after its proofs could not be run at all, and how often in a row
/// that may happen before a person gets the row.
const RETRY_S: f64 = 60.0;
const TRIES: u32 = 3;

struct Task {
    goal_id: String,
    milestone: Milestone,
    /// What is stored when it cannot be run.
    none_ran: ProofBundle,
    cancel: Arc<AtomicBool>,
    thread: JoinHandle<std::result::Result<ProofBundle, &'static str>>,
}

/// The proof run in progress, if any.
#[derive(Default)]
pub(super) struct Proofs {
    task: Option<Task>,
    retry_at: BTreeMap<(String, &'static str), f64>,
    /// How often in a row the proofs of a milestone could not be run.
    unrun: BTreeMap<(String, &'static str), u32>,
    /// The folders of the M1 previews, made from those proofs.
    previews: Previews,
    /// Where the screens read how far the run is.
    underway: Shared,
}

struct Job {
    state_root: PathBuf,
    bundle_id: String,
    goal_id: String,
    card_id: Option<String>,
    sha: String,
    playbook: PlaybookKind,
    stages: Vec<Stage>,
    mocks: Vec<MockBoundary>,
    now: f64,
}

/// The proofs of one milestone. They see what each other leaves, and nothing of another stage.
struct Stage {
    milestone: Milestone,
    steps: Vec<ProofStep>,
    /// Those of `steps` that a card needs only for what they leave.
    setup: Vec<String>,
    scores: Vec<Score>,
}

impl Stage {
    /// The commands of `setup`, as a person pastes them.
    fn before(&self) -> impl Iterator<Item = String> {
        let steps = self.steps.iter();
        steps
            .filter(|s| self.setup.contains(&s.proof_id))
            .filter_map(|s| Some(pasted::line(s.command.as_ref()?, s.stdin.as_deref())))
    }
}

impl Job {
    fn request<'a>(&'a self, stage: &'a Stage, work_dir: &'a Path) -> CliProofRunRequest<'a> {
        CliProofRunRequest {
            bundle_id: &self.bundle_id,
            goal_id: &self.goal_id,
            card_id: self.card_id.as_deref(),
            milestone: stage.milestone,
            sha: &self.sha,
            playbook: self.playbook,
            state_root: &self.state_root,
            work_dir,
            steps: &stage.steps,
            setup: &stage.setup,
            mocks: &self.mocks,
            scores: &stage.scores,
            now: self.now,
        }
    }

    /// The bundle of all stages has the milestone of the first.
    fn run(
        &self,
        git: &Canonical,
        stopped: &dyn Fn() -> bool,
        told: &dyn Fn(usize, usize),
    ) -> std::result::Result<ProofBundle, &'static str> {
        let dir = tempfile::Builder::new()
            .prefix("orch-proof-")
            .tempdir()
            .map_err(|_| "no room for a checkout")?;
        let work_dir = dir.path().join("tree");
        git.tree_of(&self.sha)
            .and_then(|tree| git.write_files(&tree, &work_dir))
            .map_err(|_| "the checkout failed")?;
        let total = self
            .stages
            .iter()
            .map(|s| self.request(s, &work_dir).total())
            .sum();
        let mut before = 0;
        let mut all: Option<ProofBundle> = None;
        for stage in &self.stages {
            let req = self.request(stage, &work_dir);
            let bundle = execute_cli_proofs(&req, stopped, &|done, _| told(before + done, total))
                .map_err(|_| "the proofs could not be recorded")?;
            before += req.total();
            match &mut all {
                Some(all) => all.artifacts.extend(bundle.artifacts),
                None => all = Some(bundle),
            }
        }
        let mut all = all.ok_or("no proofs to run")?;
        // Each stage numbered its own.
        for (n, artifact) in all.artifacts.iter_mut().enumerate() {
            artifact.artifact_id = format!("pa-tmp-{}", n + 1);
        }
        Ok(all)
    }
}

/// What a run of the proofs of a card says about its result.
pub(super) enum Proved {
    Shown,
    Failed {
        /// The required proofs that failed, each with its command.
        proofs: Vec<(String, String)>,
        /// The commands that ran before them for what they leave.
        before: Vec<String>,
    },
    /// No run can decide it: the design has no such proof, or this engine cannot run it.
    Undecided(&'static str),
}

/// The driving proofs a card names, as the design of its goal has them now (§27.8 rule 6).
pub struct CardProofs {
    job: Job,
    /// How many the card names.
    named: usize,
    made: OnceLock<ProofBundle>,
}

impl CardProofs {
    /// The proofs of `card` for its result `tree`, made from the commit `base`. `None` when it
    /// names none.
    pub(super) fn of(
        conn: &Connection,
        git: &Canonical,
        paths: &StatePaths,
        card: &Card,
        (tree, base): (&str, &str),
        now: f64,
    ) -> Result<Option<Self>> {
        let named = &card.spec.proofs;
        if named.is_empty() || orch_store::user_version(conn)? < 4 {
            return Ok(None);
        }
        let design = gate::design(conn, &card.goal_id)?;
        let mut stages = design
            .as_ref()
            .map_or_else(Vec::new, |bp| stages(bp, named));
        for s in &mut stages {
            s.scores = scores(conn, design.as_ref(), &card.goal_id, s.milestone, &s.steps)?;
        }
        let made: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM proof_bundles WHERE card_id = ?1",
                [&card.id],
                |r| r.get(0),
            )
            .map_err(orch_store::StoreError::from)?;
        Ok(Some(Self {
            named: named.len(),
            made: OnceLock::new(),
            job: Job {
                state_root: paths.root.clone(),
                bundle_id: format!("{}-{}", card.id, made + 1),
                goal_id: card.goal_id.clone(),
                card_id: Some(card.id.clone()),
                sha: git.commit_for_tree(tree, Some(base))?,
                playbook: playbook(conn, &card.goal_id)?,
                stages,
                mocks: loopback::mocks(conn, &card.repo_id)?,
                now,
            },
        }))
    }

    /// The commands with what they have to show, for the key of a check's result.
    pub(super) fn inputs(&self) -> Value {
        let stages = self.job.stages.iter().map(|stage| {
            let scores = stage.scores.iter();
            let scores: Vec<_> = scores
                .map(|s| json!([s.check, s.confirm, s.baseline, s.measures]))
                .collect();
            json!([stage.steps, scores, stage.setup])
        });
        json!([self.named, stages.collect::<Vec<_>>()])
    }

    /// Run them, and tell `turn` how many are done. An error is trouble of this machine.
    pub(super) fn run(
        &self,
        git: &Canonical,
        stopped: &dyn Fn() -> bool,
        turn: &Turn,
    ) -> std::result::Result<Proved, &'static str> {
        let stages = &self.job.stages;
        let found: usize = stages.iter().map(|s| s.steps.len() - s.setup.len()).sum();
        if found < self.named {
            return Ok(Proved::Undecided(
                "the card names a driving proof the design does not have",
            ));
        }
        let told = |done, total| turn.proved(done, total);
        let bundle = self.job.run(git, stopped, &told)?;
        let bundle = self.made.get_or_init(|| bundle);
        if bundle_gate_passed(bundle) {
            return Ok(Proved::Shown);
        }
        let failed = bundle.artifacts.iter().filter(|a| missed(a));
        if failed.clone().any(|a| a.status == "skipped") {
            return Ok(Proved::Undecided(
                "the card names a driving proof that cannot run here",
            ));
        }
        let proofs: Vec<_> = failed
            .map(|a| {
                let command = a.command.as_ref().map(|c| c.display.clone());
                (
                    a.proof_id.clone().unwrap_or_default(),
                    command.unwrap_or_default(),
                )
            })
            .collect();
        let failed = |s: &&Stage| {
            s.steps
                .iter()
                .any(|p| proofs.iter().any(|f| f.0 == p.proof_id))
        };
        let before = stages.iter().filter(failed).flat_map(Stage::before);
        Ok(Proved::Failed {
            before: before.collect(),
            proofs,
        })
    }

    /// Keep what the run showed.
    pub(super) fn store(&self, conn: &mut Connection) -> Result<()> {
        if let Some(bundle) = self.made.get() {
            store_bundle(conn, bundle)?;
        }
        Ok(())
    }
}

/// What a card that names the proofs `named` runs of each milestone with one of them, still
/// without scores. The commands that come before a named proof in its milestone and that the card
/// does not name itself are the setup. A proof can need what they leave: a search finds what an
/// earlier command stored. One that serves HTTP is only read from, so it leaves nothing, and one
/// that is scored runs in a copy of its own, so it needs nothing.
fn stages(design: &Blueprint, named: &[String]) -> Vec<Stage> {
    let proofs = &design.contracts.verification.proofs;
    let is = |id: &String, kind| {
        let step = |p: &ProofStep| p.proof_id == *id && p.kind == kind;
        proofs.iter().any(step)
    };
    let work = design.contracts.work.milestones.iter();
    work.filter_map(|m| {
        let mine: Vec<_> = m.proofs.iter().filter(|id| named.contains(id)).collect();
        mine.first()?;
        let last = mine.iter().rfind(|id| !is(id, ProofKind::Metric));
        let last = last.and_then(|last| m.proofs.iter().position(|id| id == *last));
        let before = m.proofs[..last.unwrap_or_default()].iter();
        let stores = |id: &&String| !named.contains(id) && is(id, ProofKind::CliTranscript);
        let setup: Vec<_> = before.filter(stores).cloned().collect();
        let of_card = |id: &String| named.contains(id) || setup.contains(id);
        let runs = |p: &&ProofStep| m.proofs.contains(&p.proof_id) && of_card(&p.proof_id);
        Some(Stage {
            milestone: m.milestone,
            steps: proofs.iter().filter(runs).cloned().collect(),
            setup,
            scores: Vec::new(),
        })
    })
    .collect()
}

/// What the manager's own run of the proofs of `card` showed on `tree`, for the judge: values
/// of the engine, and the start of what each command printed (§8.2, §27.8 rule 10). Empty
/// without such a run.
pub(super) fn facts(conn: &Connection, git: &Canonical, card: &Card, tree: &str) -> Result<String> {
    /// Of the output of one proof.
    const SHOWN: usize = 800;
    let Some(bundle) = load_bundle(conn, ProofSelector::Card(&card.id))? else {
        return Ok(String::new());
    };
    if git.tree_of(&bundle.sha)? != git.tree_of(tree)? {
        return Ok(String::new());
    }
    let mut out = format!(
        "\nDriving proofs the manager ran on this exact change, commit {}:\n",
        bundle.sha
    );
    let design = gate::design(conn, &card.goal_id)?;
    let stages = design.map_or_else(Vec::new, |bp| stages(&bp, &card.spec.proofs));
    let before: Vec<_> = stages.iter().flat_map(Stage::before).collect();
    if !before.is_empty() {
        let before = before.join("; ");
        out.push_str(&format!(
            "Ran before them for what they leave, and not judged: {before}\n"
        ));
    }
    for a in &bundle.artifacts {
        let mut words = vec![a.kind.as_str()];
        words.extend(a.path.map(ProofPath::as_str));
        words.push(if a.required {
            "required"
        } else {
            "not required"
        });
        if a.flaky {
            words.push("the two runs differ");
        }
        let id = a.proof_id.as_deref().unwrap_or("?");
        out.push_str(&format!("- {id}: {} ({})\n", a.status, words.join(", ")));
        if let Some(said) = &a.excerpt {
            for line in crate::pystr::py_prefix(&said.text, SHOWN).lines() {
                out.push_str(&format!("    {line}\n"));
            }
        }
    }
    if !bundle.unexercised_transitions.is_empty() {
        let missed = bundle.unexercised_transitions.join(", ");
        out.push_str(&format!("Not shown yet: {missed}\n"));
    }
    Ok(out)
}

/// The scores that show the metric steps among `steps` in `milestone` (§8.7). The first
/// milestone measures where the work starts, on the folds of the experiments and on those kept
/// for the last one. The second has to beat that on the former, the third on the latter.
fn scores(
    conn: &Connection,
    design: Option<&Blueprint>,
    goal_id: &str,
    milestone: Milestone,
    steps: &[ProofStep],
) -> Result<Vec<Score>> {
    let mut found = Vec::new();
    let checks = design.map_or(&[][..], |bp| &bp.contracts.verification.checks);
    for step in steps {
        let check = checks.iter().find_map(|c| match c {
            Check::MetricCheck(m) if Some(&m.check_id) == step.expect.metric_check.as_ref() => {
                Some(m)
            }
            _ => None,
        });
        let Some(check) = check else { continue };
        let measures = milestone == Milestone::M1;
        let folds: &[bool] = match milestone {
            Milestone::M1 => &[false, true],
            Milestone::M3 => &[true],
            _ => &[false],
        };
        for &confirm in folds {
            let baseline = match check.baseline {
                None if !measures => measured(conn, goal_id, &check.metric_name, confirm)?,
                given => given,
            };
            if measures || baseline.is_some() {
                found.push(Score {
                    proof_id: step.proof_id.clone(),
                    check: check.clone(),
                    confirm,
                    baseline,
                    measures,
                });
            }
        }
    }
    Ok(found)
}

/// What the first milestone reached before any experiment.
fn measured(conn: &Connection, goal_id: &str, metric: &str, confirm: bool) -> Result<Option<f64>> {
    let mut st = conn
        .prepare(
            "SELECT a.metric_json FROM proof_artifacts a JOIN proof_bundles b ON b.id = a.bundle_id
                WHERE b.goal_id = ?1 AND b.milestone = 'M1' AND b.card_id IS NULL
                AND a.status = 'pass' AND a.metric_json IS NOT NULL ORDER BY a.id",
        )
        .map_err(orch_store::StoreError::from)?;
    let rows = st
        .query_map([goal_id], |r| r.get::<_, String>(0))
        .map_err(orch_store::StoreError::from)?;
    for row in rows {
        let json = row.map_err(orch_store::StoreError::from)?;
        let taken: Option<MetricValue> = serde_json::from_str(&json).ok();
        if let Some(m) = taken.filter(|m| m.name == metric && m.fold == Score::fold(confirm)) {
            return Ok(Some(m.value));
        }
    }
    Ok(None)
}

fn playbook(conn: &Connection, goal_id: &str) -> Result<PlaybookKind> {
    Ok(v4::get_goal_v4_meta(conn, goal_id)?
        .and_then(|m| serde_json::from_value(json!(m.playbook)).ok())
        .unwrap_or(PlaybookKind::Feature))
}

impl Drop for Proofs {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.cancel.store(true, Ordering::Relaxed);
            let _ = task.thread.join();
        }
    }
}

impl Proofs {
    pub(super) fn telling(underway: Shared) -> Self {
        Self {
            task: None,
            retry_at: BTreeMap::new(),
            unrun: BTreeMap::new(),
            previews: Previews::default(),
            underway,
        }
    }

    pub(super) fn busy(&self) -> bool {
        self.task.is_some() || self.previews.busy()
    }

    /// End the running commands; [`Self::collect`] still joins them.
    pub(super) fn cancel(&self) {
        self.previews.cancel();
        if let Some(task) = &self.task {
            task.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Store the bundle of a finished run. One that was ended, or whose goal no longer needs
    /// it, leaves nothing.
    pub(super) fn collect(&mut self, conn: &mut Connection, clock: &dyn Clock) -> Result<bool> {
        let shown = self.previews.collect(conn, clock.now())?;
        let Some(task) = self.task.take_if(|t| t.thread.is_finished()) else {
            return Ok(shown);
        };
        self.underway.set_proofs(None);
        let result = task
            .thread
            .join()
            .map_err(|_| Error::Invalid("the proof thread failed"))?;
        let now = clock.now();
        let running = v4::get_goal_v4_meta(conn, &task.goal_id)?
            .is_some_and(|m| m.phase == "running")
            && gate::due(conn, &task.goal_id, task.milestone)?;
        if task.cancel.load(Ordering::Relaxed) || !running {
            return Ok(true);
        }
        let key = (task.goal_id.clone(), task.milestone.as_str());
        let bundle = match result {
            Ok(bundle) => {
                let took = now - bundle.created_at;
                crate::estimate::record(conn, "proof", None, None, took, now);
                bundle
            }
            Err(reason) => {
                orch_store::write(conn, |tx| {
                    event(
                        tx,
                        "admission_blocked",
                        Level::Warn,
                        &[("goal", &task.goal_id), ("host", "mac")],
                        json!({"reasons": [reason]}),
                        now,
                    )
                })?;
                let tries = self.unrun.entry(key.clone()).or_default();
                *tries += 1;
                if *tries < TRIES {
                    self.retry_at.insert(key, now + RETRY_S);
                    return Ok(true);
                }
                task.none_ran
            }
        };
        self.unrun.remove(&key);
        store_bundle(conn, &bundle)?;
        orch_store::write(conn, |tx| {
            gate::clear_rerun(tx, &task.goal_id, task.milestone)
        })?;
        Ok(true)
    }

    /// Start the proofs of the first milestone that needs them.
    pub(super) fn advance(
        &mut self,
        conn: &mut Connection,
        git: &Arc<Canonical>,
        paths: &StatePaths,
        repo: &str,
        clock: &dyn Clock,
    ) -> Result<bool> {
        if orch_store::user_version(conn)? < 4 {
            return Ok(false);
        }
        let now = clock.now();
        let shown = self.previews.advance(conn, git, paths, repo, now)?;
        if self.task.is_some() {
            return Ok(shown);
        }
        self.retry_at.retain(|_, at| *at > now);
        for goal_id in gate::running_goals(conn, Some(repo))? {
            for (milestone, steps) in gate::steps(conn, &goal_id)? {
                if self
                    .retry_at
                    .contains_key(&(goal_id.clone(), milestone.as_str()))
                    || !gate::due(conn, &goal_id, milestone)?
                {
                    continue;
                }
                // Without a `main` that can be read nothing says which commit to prove. The last
                // merge then only names the run that failed, which a person hears of in the end.
                let (sha, unread) = match gate::rerun_sha(conn, &goal_id, milestone)? {
                    Some(sha) => (sha, false),
                    None => match git.rev_parse(crate::mergeq::MAIN_REF) {
                        Ok(sha) => (sha, false),
                        Err(e) => (last_merged(conn, repo)?.ok_or(e)?, true),
                    },
                };
                let cancel = Arc::new(AtomicBool::new(false));
                let design = gate::design(conn, &goal_id)?;
                let job = Job {
                    state_root: paths.root.clone(),
                    bundle_id: bundle_id(conn, &goal_id, milestone)?,
                    goal_id: goal_id.clone(),
                    card_id: None,
                    sha,
                    playbook: playbook(conn, &goal_id)?,
                    stages: vec![Stage {
                        milestone,
                        scores: scores(conn, design.as_ref(), &goal_id, milestone, &steps)?,
                        steps,
                        setup: Vec::new(),
                    }],
                    mocks: loopback::mocks(conn, repo)?,
                    now,
                };
                let none_ran = none_ran(&job.request(&job.stages[0], Path::new("")));
                let (git, stop) = (Arc::clone(git), Arc::clone(&cancel));
                let (goal, underway) = (goal_id.clone(), self.underway.clone());
                let told = move |done, total| {
                    underway.set_proofs(Some(ProofRun {
                        goal_id: goal.clone(),
                        milestone,
                        count: Count { done, total },
                    }));
                };
                let thread = std::thread::Builder::new()
                    .name("orch-proof".to_owned())
                    .spawn(move || {
                        if unread {
                            return Err("main cannot be read");
                        }
                        job.run(&git, &|| stop.load(Ordering::Relaxed), &told)
                    })
                    .map_err(|_| Error::Invalid("cannot start the proof thread"))?;
                self.task = Some(Task {
                    goal_id,
                    milestone,
                    none_ran,
                    cancel,
                    thread,
                });
                return Ok(true);
            }
        }
        Ok(shown)
    }
}

/// The commit the last merge left on `main`, by the database alone.
fn last_merged(conn: &Connection, repo: &str) -> Result<Option<String>> {
    let mut stmt = conn
        .prepare(
            "SELECT candidate_sha FROM merges
                WHERE repo_id = ?1 AND status = 'merged' AND candidate_sha != ''
                ORDER BY COALESCE(merged_at, updated_at) DESC, rowid DESC LIMIT 1",
        )
        .map_err(orch_store::StoreError::from)?;
    let mut rows = stmt.query([repo]).map_err(orch_store::StoreError::from)?;
    let row = rows.next().map_err(orch_store::StoreError::from)?;
    let sha = row.map(|r| r.get(0)).transpose();
    Ok(sha.map_err(orch_store::StoreError::from)?)
}

/// The next bundle id of a milestone, such as `G1-M1-2`. Bundles are never removed.
fn bundle_id(conn: &Connection, goal_id: &str, milestone: Milestone) -> Result<String> {
    let milestone = milestone.as_str();
    let made: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM proof_bundles WHERE goal_id = ?1 AND milestone = ?2",
            (goal_id, milestone),
            |r| r.get(0),
        )
        .map_err(orch_store::StoreError::from)?;
    Ok(format!("{goal_id}-{milestone}-{}", made + 1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manager::baseline::Baselines;
    use crate::manager::codec::card_from_row;
    use crate::manager::execution;
    use crate::manager::local::{Local, test_python};
    use crate::manager::ports::{Check as Asked, CheckResult};
    use crate::manager::previews::tests::{blueprint, shows, step};
    use crate::manager::resident::tests::{Test, commit_main, registered};
    use crate::manager::runtime;
    use crate::mergeq::MAIN_REF;
    use crate::phase0::blueprint::save_blueprint;
    use crate::uxview::Review;
    use orch_contract::{BasePolarity, DatasetRef, FoldPlan, Improvement, MetricCheck, ScorerRef};

    #[test]
    fn a_card_that_names_a_proof_passes_only_when_its_own_result_shows_it() -> Test {
        let Some(python) = test_python::python() else {
            return Ok(());
        };
        let dir = tempfile::tempdir()?;
        let paths = registered(dir.path())?;
        let mut db = orch_store::open(paths.db())?;
        let git = runtime::registered(&paths, &db, "R1")?;
        orch_store::write(&mut db, |tx| {
            tx.execute(
                "INSERT INTO phase0_sessions (goal_id, folder_json, updated_at)
                    VALUES ('G1', '{}', 1)",
                [],
            )?;
            Ok(())
        })?;
        let extra = ProofStep {
            required: false,
            ..step("p2", "error", &["/bin/cat", "none.txt"], None, 0)
        };
        let first = step("p0", "success", &["/usr/bin/touch", "seen"], None, 0);
        let steps = vec![first, shows(), extra];
        save_blueprint(&mut db, &blueprint(steps)?).map_err(|e| format!("{e:?}"))?;
        let tree_with = |name: &str| -> Test<String> {
            commit_main(&git, name, "hello\n")?;
            Ok(git.tree_of(MAIN_REF)?)
        };
        let (base, good) = (tree_with("other.txt")?, tree_with("app.txt")?);
        let row = orch_store::read::get_card(&db, "C00001")?.ok_or("card")?;
        let local = Local::new(&python).map_err(|e| format!("{e:?}"))?;
        let mut check = |ids: &[&str], tree: &str| -> Test<_> {
            let mut card = card_from_row(&row)?;
            card.spec.proofs = ids.iter().map(|&id| id.to_owned()).collect();
            let base = git.commit_for_tree(&base, None)?;
            let proofs = CardProofs::of(&db, &git, &paths, &card, (tree, &base), 5.0)?;
            let job = Asked {
                git: &git,
                card: &card,
                attempt_id: "A00001",
                base_tree: tree,
                red_base_tree: None,
                pin: None,
                from_tree: tree,
                tree,
                recheck: false,
                acceptance_paths: &[],
                decisions: &[],
                test_ids: &[],
                required_test_ids: &[],
                on_base: BasePolarity::MustFail,
                proofs: proofs.as_ref(),
                guards: None,
            };
            let report = execution::run(
                &local,
                &job,
                None,
                &[],
                &Baselines::default(),
                &Shared::default().check(&card.id, 2),
            );
            if let Some(proofs) = &proofs {
                proofs.store(&mut db)?;
            }
            let said = facts(&db, &git, &card, tree)?;
            Ok((report, said))
        };

        // A card that names none is checked as before, and the judge reads nothing new.
        let (report, said) = check(&[], &base)?;
        assert_eq!((report.result, said.as_str()), (CheckResult::Pass, ""));

        let (report, said) = check(&["p1"], &base)?;
        assert_eq!(report.stage, "proof");
        assert_eq!(report.tests.at_fault, ["p1"]);
        assert!(
            matches!(&report.result, CheckResult::Fail(why) if why.contains("/bin/cat app.txt"))
        );
        // The next worker and the judge read what ran before it.
        assert!(
            matches!(&report.result, CheckResult::Fail(why) if why.contains("/usr/bin/touch seen"))
        );
        assert!(said.contains("not judged: "), "{said}");
        assert!(said.contains("/usr/bin/touch seen\n- p1"), "{said}");
        assert!(
            said.contains("- p1: fail (cli_transcript, success, required)"),
            "{said}"
        );

        let (report, said) = check(&["p1", "p2"], &good)?;
        assert_eq!(report.result, CheckResult::Pass);
        assert!(
            said.contains("- p1: pass (cli_transcript, success, required)"),
            "{said}"
        );
        assert!(said.contains("    hello"), "{said}");
        assert!(
            said.contains("- p2: fail (cli_transcript, error, not required)"),
            "{said}"
        );
        // What was shown of another result says nothing of this one.
        assert_eq!(facts(&db, &git, &card_from_row(&row)?, &base)?, "");
        let ids: Vec<String> = db
            .prepare("SELECT id FROM proof_bundles ORDER BY rowid")?
            .query_map([], |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        assert_eq!(ids, ["C00001-1", "C00001-2"]);
        Ok(())
    }

    #[test]
    fn a_proof_of_a_card_finds_what_the_commands_before_it_leave() -> Test {
        let dir = tempfile::tempdir()?;
        let paths = registered(dir.path())?;
        let mut db = orch_store::open(paths.db())?;
        let git = runtime::registered(&paths, &db, "R1")?;
        orch_store::write(&mut db, |tx| {
            tx.execute(
                "INSERT INTO phase0_sessions (goal_id, folder_json, updated_at)
                    VALUES ('G1', '{}', 1)",
                [],
            )?;
            Ok(())
        })?;
        commit_main(&git, "app.txt", "milk\n")?;
        let steps = vec![
            step("other", "success", &["/usr/bin/touch", "other"], None, 0),
            step("add", "success", &["/bin/cp", "app.txt", "notes"], None, 0),
            step("bad", "error", &["/bin/cat", "none"], None, 0),
            step("search", "success", &["/bin/cat", "notes"], None, 0),
            step("apart", "error", &["/bin/cat", "other"], None, 1),
            step("after", "success", &["/bin/cat", "none"], None, 0),
        ];
        let mut design = blueprint(steps)?;
        for stage in &mut design.contracts.work.milestones {
            let of: &[&str] = match stage.milestone {
                Milestone::M1 => &["other"],
                Milestone::M2 => &["add", "bad", "search", "apart", "after"],
                _ => &[],
            };
            stage.proofs = of.iter().map(|&id| id.to_owned()).collect();
        }
        save_blueprint(&mut db, &design).map_err(|e| format!("{e:?}"))?;
        let row = orch_store::read::get_card(&db, "C00001")?.ok_or("card")?;
        let main = git.rev_parse(MAIN_REF)?;
        let tree = git.tree_of(MAIN_REF)?;
        let mut card = card_from_row(&row)?;
        let turns = Shared::default();
        let mut run = |ids: &[&str]| -> Test<_> {
            card.spec.proofs = ids.iter().map(|&id| id.to_owned()).collect();
            let proofs = CardProofs::of(&db, &git, &paths, &card, (&tree, &main), 5.0)?;
            let proofs = proofs.ok_or("no proofs")?;
            let turn = turns.check(&card.id, 2);
            let end = proofs.run(&git, &|| false, &turn)?;
            proofs.store(&mut db)?;
            let made = proofs.made.get().ok_or("no bundle")?;
            let shown: Vec<_> = made
                .artifacts
                .iter()
                .map(|a| (a.proof_id.clone().unwrap_or_default(), a.status.clone()))
                .collect();
            let setup: Vec<_> = proofs.job.stages.iter().map(|s| s.setup.clone()).collect();
            assert_eq!(
                turns.now().review.map(|(_, at)| at),
                Some(Review::Prove(Count {
                    done: ids.len(),
                    total: ids.len()
                }))
            );
            Ok((matches!(end, Proved::Shown), shown, setup))
        };

        // The search finds what `add` stored. A command that fails before it takes nothing from
        // the card, and the bundle speaks of the named proof alone.
        let (shown, said, setup) = run(&["search"])?;
        assert!(shown, "{said:?}");
        assert_eq!(said, [("search".to_owned(), "pass".to_owned())]);
        assert_eq!(setup, [["add", "bad"]]);
        // One that is named is asked as before, and another milestone leaves nothing here.
        let (shown, said, setup) = run(&["add", "search", "apart"])?;
        assert!(shown, "{said:?}");
        assert_eq!(said.len(), 3);
        assert_eq!(setup, [["bad"]]);
        // A command that is scored sees none of it, so nothing runs for it.
        let mut scored = design.clone();
        let proofs = scored.contracts.verification.proofs.iter_mut();
        let search = proofs.into_iter().find(|p| p.proof_id == "search");
        search.ok_or("no search")?.kind = ProofKind::Metric;
        let alone = stages(&scored, &["search".to_owned()]);
        assert_eq!((alone.len(), alone[0].setup.len()), (1, 0));
        assert_eq!(stages(&design, &["search".to_owned()])[0].setup.len(), 2);
        // Also not when the same card names a proof of that milestone.
        let (shown, said, _) = run(&["other", "apart"])?;
        assert!(shown, "{said:?}");
        let ids: Vec<_> = said.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, ["other", "apart"]);
        // Also with nothing before either of them, so that both are the first of their milestone.
        let (shown, said, _) = run(&["other", "add"])?;
        assert!(shown, "{said:?}");
        let kept = load_bundle(&db, ProofSelector::Card(&row.id))?.ok_or("not stored")?;
        assert_eq!(kept.artifacts.len(), 2);
        Ok(())
    }

    #[test]
    fn a_card_whose_proof_the_design_lacks_is_a_problem_of_the_card() -> Test {
        let dir = tempfile::tempdir()?;
        let paths = registered(dir.path())?;
        let db = orch_store::open(paths.db())?;
        let git = runtime::registered(&paths, &db, "R1")?;
        commit_main(&git, "app.txt", "hello\n")?;
        let row = orch_store::read::get_card(&db, "C00001")?.ok_or("card")?;
        let mut card = card_from_row(&row)?;
        card.spec.proofs = vec!["p9".to_owned()];
        let main = git.rev_parse(MAIN_REF)?;
        let proofs = CardProofs::of(&db, &git, &paths, &card, (&main, &main), 5.0)?;
        let proved =
            proofs
                .ok_or("proofs")?
                .run(&git, &|| false, &Shared::default().recheck("C1"))?;
        assert!(matches!(proved, Proved::Undecided(_)));
        Ok(())
    }

    #[test]
    fn the_first_milestone_measures_what_the_others_have_to_beat() -> Test {
        let dir = tempfile::tempdir()?;
        let paths = registered(dir.path())?;
        let mut db = orch_store::open(paths.db())?;
        let mut proof = shows();
        proof.kind = ProofKind::Metric;
        proof.expect.metric_check = Some("metric-1".to_owned());
        let mut design = blueprint(vec![proof.clone()])?;
        let check = MetricCheck {
            check_id: "metric-1".to_owned(),
            predict: proof.command.clone().ok_or("no command")?,
            scorer: ScorerRef {
                scorer_id: "f1".to_owned(),
                sha256: "a".to_owned(),
            },
            holdout: DatasetRef {
                dataset_id: "labels".to_owned(),
                sha256: "b".to_owned(),
            },
            metric_name: "f1".to_owned(),
            direction: "maximize".to_owned(),
            baseline: None,
            improvement: Improvement {
                mode: "seed_std_k".to_owned(),
                k: 2.0,
            },
            seeds: 3,
            folds: FoldPlan {
                select: vec![0],
                confirm: vec![1],
            },
        };
        let checks = &mut design.contracts.verification.checks;
        checks.push(Check::MetricCheck(check));
        let wanted = |db: &Connection, milestone| -> Test<Vec<_>> {
            let of = scores(
                db,
                Some(&design),
                "G1",
                milestone,
                std::slice::from_ref(&proof),
            )?;
            let line = |s: &Score| (s.confirm, s.baseline, s.measures);
            Ok(of.iter().map(line).collect())
        };
        let both = [(false, None, true), (true, None, true)];
        assert_eq!(wanted(&db, Milestone::M1)?, both);
        // Nothing is measured yet, so nothing can be beaten.
        assert_eq!(wanted(&db, Milestone::M2)?, []);

        for (n, value) in [(1, 0.5), (2, 0.9)] {
            let metric = |fold: &str, value| {
                json!({"name": "f1", "value": value, "baseline": null, "noise_band": 0.0,
                    "fold": fold})
                .to_string()
            };
            orch_store::write(&mut db, |tx| {
                tx.execute(
                    "INSERT INTO proof_bundles (id, goal_id, milestone, sha, playbook, created_at)
                        VALUES (?1, 'G1', 'M1', 'abc', 'hillclimb', 1)",
                    [format!("G1-M1-{n}")],
                )?;
                for (fold, value) in [("select", value), ("confirm", value + 0.05)] {
                    tx.execute(
                        "INSERT INTO proof_artifacts (bundle_id, proof_id, kind, title_json,
                            how_json, status, sha, metric_json, created_at)
                            VALUES (?1, 'p1', 'metric', '{}', '{}', 'pass', 'abc', ?2, 1)",
                        (format!("G1-M1-{n}"), metric(fold, value)),
                    )?;
                }
                Ok(())
            })?;
        }
        // The first measurement stays the baseline, each kind of fold with its own.
        assert_eq!(wanted(&db, Milestone::M2)?, [(false, Some(0.5), false)]);
        assert_eq!(wanted(&db, Milestone::M3)?, [(true, Some(0.55), false)]);
        Ok(())
    }
}
