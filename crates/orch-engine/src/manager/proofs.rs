//! The manager proves each finished milestone on the merged `main`, and the result of a card
//! that names a proof with the checks of that card (DESIGN.md §25.5, §27.8 rules 6 and 9). The
//! commands run twice in a throwaway checkout, those of a milestone on a thread of their own
//! and one milestone at a time; the manager's thread stores the bundle.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;

use orch_contract::{Milestone, MockBoundary, PlaybookKind, ProofBundle, ProofPath, ProofStep};
use orch_store::{Connection, v4};
use serde_json::{Value, json};

use super::engine::{Error, Result, event};
use super::ports::Clock;
use super::previews::Previews;
use crate::events::Level;
use crate::gitops::Canonical;
use crate::loopback;
use crate::model::Card;
use crate::phase0::gate;
use crate::phase0::proof::{
    CliProofRunRequest, ProofSelector, bundle_gate_passed, execute_cli_proofs, load_bundle,
    store_bundle,
};
use crate::state::StatePaths;

/// How long a milestone waits after its proofs could not be started at all.
const RETRY_S: f64 = 60.0;

struct Task {
    goal_id: String,
    milestone: Milestone,
    cancel: Arc<AtomicBool>,
    thread: JoinHandle<std::result::Result<ProofBundle, &'static str>>,
}

/// The proof run in progress, if any.
#[derive(Default)]
pub(super) struct Proofs {
    task: Option<Task>,
    retry_at: BTreeMap<(String, &'static str), f64>,
    /// The folders of the M1 previews, made from those proofs.
    previews: Previews,
}

struct Job {
    state_root: PathBuf,
    bundle_id: String,
    goal_id: String,
    card_id: Option<String>,
    milestone: Milestone,
    sha: String,
    playbook: PlaybookKind,
    steps: Vec<ProofStep>,
    mocks: Vec<MockBoundary>,
    now: f64,
}

impl Job {
    fn run(
        &self,
        git: &Canonical,
        stopped: &dyn Fn() -> bool,
    ) -> std::result::Result<ProofBundle, &'static str> {
        let dir = tempfile::Builder::new()
            .prefix("orch-proof-")
            .tempdir()
            .map_err(|_| "no room for a checkout")?;
        let work_dir = dir.path().join("tree");
        git.tree_of(&self.sha)
            .and_then(|tree| git.write_files(&tree, &work_dir))
            .map_err(|_| "the checkout failed")?;
        execute_cli_proofs(
            &CliProofRunRequest {
                bundle_id: &self.bundle_id,
                goal_id: &self.goal_id,
                card_id: self.card_id.as_deref(),
                milestone: self.milestone,
                sha: &self.sha,
                playbook: self.playbook,
                state_root: &self.state_root,
                work_dir: &work_dir,
                steps: &self.steps,
                mocks: &self.mocks,
                now: self.now,
            },
            stopped,
        )
        .map_err(|_| "the proofs could not be recorded")
    }
}

/// What a run of the proofs of a card says about its result.
pub(super) enum Proved {
    Shown,
    /// These required proofs failed, each with its command.
    Failed(Vec<(String, String)>),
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
        let stage = design.as_ref().and_then(|bp| {
            let mut stages = bp.contracts.work.milestones.iter();
            stages.find(|m| named.iter().any(|id| m.proofs.contains(id)))
        });
        let steps = design.as_ref().map_or_else(Vec::new, |bp| {
            let proofs = bp.contracts.verification.proofs.iter();
            proofs
                .filter(|p| named.contains(&p.proof_id))
                .cloned()
                .collect()
        });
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
                milestone: stage.map_or(Milestone::M1, |m| m.milestone),
                sha: git.commit_for_tree(tree, Some(base))?,
                playbook: playbook(conn, &card.goal_id)?,
                steps,
                mocks: loopback::mocks(conn, &card.repo_id)?,
                now,
            },
        }))
    }

    /// The commands with what they have to show, for the key of a check's result.
    pub(super) fn inputs(&self) -> Value {
        json!([self.named, self.job.steps])
    }

    /// Run them. An error is trouble of this machine.
    pub(super) fn run(
        &self,
        git: &Canonical,
        stopped: &dyn Fn() -> bool,
    ) -> std::result::Result<Proved, &'static str> {
        if self.job.steps.len() < self.named {
            return Ok(Proved::Undecided(
                "the card names a driving proof the design does not have",
            ));
        }
        let bundle = self.job.run(git, stopped)?;
        let bundle = self.made.get_or_init(|| bundle);
        let required = || bundle.artifacts.iter().filter(|a| a.required);
        if bundle_gate_passed(bundle) {
            return Ok(Proved::Shown);
        }
        if required().any(|a| a.status == "skipped") {
            return Ok(Proved::Undecided(
                "the card names a driving proof that cannot run here",
            ));
        }
        let failed = required().filter(|a| a.status != "pass" || a.flaky);
        Ok(Proved::Failed(
            failed
                .map(|a| {
                    let command = a.command.as_ref().map(|c| c.display.clone());
                    (
                        a.proof_id.clone().unwrap_or_default(),
                        command.unwrap_or_default(),
                    )
                })
                .collect(),
        ))
    }

    /// Keep what the run showed.
    pub(super) fn store(&self, conn: &mut Connection) -> Result<()> {
        if let Some(bundle) = self.made.get() {
            store_bundle(conn, bundle)?;
        }
        Ok(())
    }
}

/// What the manager's own run of the proofs of `card` showed on `tree`, for the judge: values
/// of the engine, and the start of what each command printed (§8.2, §27.8 rule 10). Empty
/// without such a run.
pub(super) fn facts(conn: &Connection, git: &Canonical, card: &str, tree: &str) -> Result<String> {
    /// Of the output of one proof.
    const SHOWN: usize = 800;
    let Some(bundle) = load_bundle(conn, ProofSelector::Card(card))? else {
        return Ok(String::new());
    };
    if git.tree_of(&bundle.sha)? != git.tree_of(tree)? {
        return Ok(String::new());
    }
    let mut out = format!(
        "\nDriving proofs the manager ran twice on this exact change, commit {}:\n",
        bundle.sha
    );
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
        match result {
            Ok(bundle) => {
                store_bundle(conn, &bundle)?;
                orch_store::write(conn, |tx| {
                    gate::clear_rerun(tx, &task.goal_id, task.milestone)
                })?;
            }
            Err(reason) => {
                let key = (task.goal_id.clone(), task.milestone.as_str());
                self.retry_at.insert(key, now + RETRY_S);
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
            }
        }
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
        for goal_id in gate::running_goals(conn, repo)? {
            for (milestone, steps) in gate::steps(conn, &goal_id)? {
                if self
                    .retry_at
                    .contains_key(&(goal_id.clone(), milestone.as_str()))
                    || !gate::due(conn, &goal_id, milestone)?
                {
                    continue;
                }
                let sha = match gate::rerun_sha(conn, &goal_id, milestone)? {
                    Some(sha) => sha,
                    None => git.rev_parse(crate::mergeq::MAIN_REF)?,
                };
                let cancel = Arc::new(AtomicBool::new(false));
                let job = Job {
                    state_root: paths.root.clone(),
                    bundle_id: bundle_id(conn, &goal_id, milestone)?,
                    goal_id: goal_id.clone(),
                    card_id: None,
                    milestone,
                    sha,
                    playbook: playbook(conn, &goal_id)?,
                    steps,
                    mocks: loopback::mocks(conn, repo)?,
                    now,
                };
                let (git, stop) = (Arc::clone(git), Arc::clone(&cancel));
                let thread = std::thread::Builder::new()
                    .name("orch-proof".to_owned())
                    .spawn(move || job.run(&git, &|| stop.load(Ordering::Relaxed)))
                    .map_err(|_| Error::Invalid("cannot start the proof thread"))?;
                self.task = Some(Task {
                    goal_id,
                    milestone,
                    cancel,
                    thread,
                });
                return Ok(true);
            }
        }
        Ok(shown)
    }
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
    use crate::manager::ports::{Check, CheckResult};
    use crate::manager::previews::tests::{blueprint, shows, step};
    use crate::manager::resident::tests::{Test, commit_main, registered};
    use crate::manager::runtime;
    use crate::mergeq::MAIN_REF;
    use crate::phase0::blueprint::save_blueprint;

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
        save_blueprint(&mut db, &blueprint(vec![shows(), extra])?).map_err(|e| format!("{e:?}"))?;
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
            let job = Check {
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
                test_ids: &[],
                required_test_ids: &[],
                proofs: proofs.as_ref(),
            };
            let report = execution::run(&local, &job, None, &[], &Baselines::default());
            if let Some(proofs) = &proofs {
                proofs.store(&mut db)?;
            }
            let said = facts(&db, &git, "C00001", tree)?;
            Ok((report, said))
        };

        // A card that names none is checked as before, and the judge reads nothing new.
        let (report, said) = check(&[], &base)?;
        assert_eq!((report.result, said.as_str()), (CheckResult::Pass, ""));

        let (report, said) = check(&["p1"], &base)?;
        assert_eq!(report.stage, "proof");
        assert_eq!(report.tests.at_fault, ["p1"]);
        assert!(
            matches!(report.result, CheckResult::Fail(why) if why.contains("/bin/cat app.txt"))
        );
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
        assert_eq!(facts(&db, &git, "C00001", &base)?, "");
        let ids: Vec<String> = db
            .prepare("SELECT id FROM proof_bundles ORDER BY rowid")?
            .query_map([], |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        assert_eq!(ids, ["C00001-1", "C00001-2"]);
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
        let proved = proofs.ok_or("proofs")?.run(&git, &|| false)?;
        assert!(matches!(proved, Proved::Undecided(_)));
        Ok(())
    }
}
