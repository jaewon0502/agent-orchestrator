//! The manager proves each finished milestone on the merged `main` (DESIGN.md §25.5, §27.8
//! rule 9). The commands run twice in a throwaway checkout, on a thread of their own and one
//! milestone at a time; the manager's thread stores the bundle.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use orch_contract::{Milestone, PlaybookKind, ProofBundle, ProofStep};
use orch_store::{Connection, v4};
use serde_json::json;

use super::engine::{Error, Result, event};
use super::ports::Clock;
use super::previews;
use crate::events::Level;
use crate::gitops::Canonical;
use crate::phase0::gate;
use crate::phase0::proof::{CliProofRunRequest, execute_cli_proofs, store_bundle};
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
}

struct Job {
    git: Arc<Canonical>,
    state_root: PathBuf,
    bundle_id: String,
    goal_id: String,
    milestone: Milestone,
    sha: String,
    playbook: PlaybookKind,
    steps: Vec<ProofStep>,
    now: f64,
    cancel: Arc<AtomicBool>,
}

impl Job {
    fn run(&self) -> std::result::Result<ProofBundle, &'static str> {
        let dir = tempfile::Builder::new()
            .prefix("orch-proof-")
            .tempdir()
            .map_err(|_| "no room for a checkout")?;
        let work_dir = dir.path().join("tree");
        self.git
            .tree_of(&self.sha)
            .and_then(|tree| self.git.write_files(&tree, &work_dir))
            .map_err(|_| "the checkout failed")?;
        execute_cli_proofs(
            &CliProofRunRequest {
                bundle_id: &self.bundle_id,
                goal_id: &self.goal_id,
                card_id: None,
                milestone: self.milestone,
                sha: &self.sha,
                playbook: self.playbook,
                state_root: &self.state_root,
                work_dir: &work_dir,
                steps: &self.steps,
                now: self.now,
            },
            &self.cancel,
        )
        .map_err(|_| "the proofs could not be recorded")
    }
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
        self.task.is_some()
    }

    /// End the running commands; [`Self::collect`] still joins them.
    pub(super) fn cancel(&self) {
        if let Some(task) = &self.task {
            task.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Store the bundle of a finished run. One that was ended, or whose goal no longer needs
    /// it, leaves nothing.
    pub(super) fn collect(&mut self, conn: &mut Connection, clock: &dyn Clock) -> Result<bool> {
        let Some(task) = self.task.take_if(|t| t.thread.is_finished()) else {
            return Ok(false);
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
        self.retry_at.retain(|_, at| *at > now);
        let goals = gate::running_goals(conn, repo)?;
        let shown = self.preview(conn, git, paths, &goals, now)?;
        if self.busy() {
            return Ok(shown);
        }
        for goal_id in goals {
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
                let playbook = v4::get_goal_v4_meta(conn, &goal_id)?
                    .and_then(|m| serde_json::from_value(json!(m.playbook)).ok())
                    .unwrap_or(PlaybookKind::Feature);
                let cancel = Arc::new(AtomicBool::new(false));
                let job = Job {
                    git: Arc::clone(git),
                    state_root: paths.root.clone(),
                    bundle_id: bundle_id(conn, &goal_id, milestone)?,
                    goal_id: goal_id.clone(),
                    milestone,
                    sha,
                    playbook,
                    steps,
                    now,
                    cancel: Arc::clone(&cancel),
                };
                let thread = std::thread::Builder::new()
                    .name("orch-proof".to_owned())
                    .spawn(move || job.run())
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

    /// Make the M1 previews that are due. One that cannot be made is reported and tried again
    /// later; it holds nothing else up.
    fn preview(
        &mut self,
        conn: &mut Connection,
        git: &Canonical,
        paths: &StatePaths,
        goals: &[String],
        now: f64,
    ) -> Result<bool> {
        let mut changed = false;
        for goal_id in goals {
            let key = (goal_id.clone(), "preview");
            if self.retry_at.contains_key(&key) {
                continue;
            }
            match previews::publish(conn, git, paths, goal_id, now) {
                Ok(made) => changed |= made,
                Err(e) => {
                    self.retry_at.insert(key, now + RETRY_S);
                    let reason = format!("cannot make the M1 preview: {e}");
                    orch_store::write(conn, |tx| {
                        event(
                            tx,
                            "admission_blocked",
                            Level::Warn,
                            &[("goal", goal_id), ("host", "mac")],
                            json!({"reasons": [reason]}),
                            now,
                        )
                    })?;
                    changed = true;
                }
            }
        }
        Ok(changed)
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
    use std::ffi::OsStr;
    use std::time::{Duration, Instant};

    use orch_contract::{ActionSpec, Blueprint, ProofKind, TodoItem, TodoKind, Urgency};
    use serde_json::Value;

    use super::*;
    use crate::manager::resident::tests::{StepClock, Test, registered};
    use crate::manager::runtime;
    use crate::mergeq::MAIN_REF;
    use crate::phase0::blueprint::save_blueprint;
    use crate::uxview::{EngineFacts, TodoVersions};

    /// The blueprint of the Mock's web scenario with one command that reads `app.txt`.
    fn blueprint(expect: &str) -> Test<Blueprint> {
        let scenario: Value =
            serde_json::from_str(include_str!("../../../orch-mock/scenarios/s1_web.json"))?;
        let stored = scenario["script"]
            .as_array()
            .into_iter()
            .flatten()
            .find_map(|item| item["event"]["session"].get("blueprint"))
            .ok_or("no blueprint")?;
        let mut bp: Blueprint = serde_json::from_value(stored.clone())?;
        bp.goal_id = "G1".to_owned();
        bp.version = 1;
        bp.hash.clear();
        bp.confirmed = None;
        let mut step: ProofStep = serde_json::from_value(json!({
            "proof_id": "p1", "kind": "cli_transcript", "path": "success", "area": null,
            "command": {
                "argv": ["/bin/cat", "app.txt"], "cwd": ".",
                "env": [{"name": "PYTHONPATH", "value": "src:."}], "timeout_s": 60,
                "display": "cat app.txt",
            },
            "route": null, "ui": [], "stdin": null, "transitions": [],
            "expect": {
                "http": [], "dom": [], "exit_code": 0, "stdout_contains": [expect],
                "metric_check": null, "limits": null,
            },
            "required": true,
        }))?;
        step.kind = ProofKind::CliTranscript;
        for stage in &mut bp.contracts.work.milestones {
            stage.proofs = if stage.milestone == Milestone::M1 {
                vec![step.proof_id.clone()]
            } else {
                Vec::new()
            };
        }
        bp.contracts.verification.proofs = vec![step];
        Ok(bp)
    }

    /// A running goal whose M1 card is merged, its main holding `app.txt`, after the manager
    /// ran the milestone's proof.
    fn proved(expect: &str) -> Test<(tempfile::TempDir, StatePaths, Connection)> {
        proved_after(expect, |_| Ok(()))
    }

    fn proved_after(
        expect: &str,
        prepare: impl FnOnce(&StatePaths) -> Test,
    ) -> Test<(tempfile::TempDir, StatePaths, Connection)> {
        let dir = tempfile::tempdir()?;
        let paths = registered(dir.path())?;
        prepare(&paths)?;
        let mut db = orch_store::open(paths.db())?;
        let git = Arc::new(runtime::registered(&paths, &db, "R1")?);
        let source = dir.path().join("app.txt");
        std::fs::write(&source, "hello\n")?;
        let text = |args: &[&OsStr]| -> Test<String> {
            let out = git.run(args, Default::default())?;
            Ok(String::from_utf8(out.stdout)?.trim().to_owned())
        };
        let blob = text(&[
            OsStr::new("hash-object"),
            OsStr::new("-w"),
            source.as_os_str(),
        ])?;
        let listing = format!("100644 blob {blob}\tapp.txt\n");
        let tree = git.run(
            &["mktree"],
            crate::gitops::Run {
                input: Some(listing.as_bytes()),
                ..Default::default()
            },
        )?;
        let tree = String::from_utf8(tree.stdout)?.trim().to_owned();
        git.set_ref(MAIN_REF, &git.commit_for_tree(&tree, None)?)?;
        orch_store::write(&mut db, |tx| {
            tx.execute_batch(
                "UPDATE goals SET state = 'active', phase = 'running' WHERE id = 'G1';
                 INSERT INTO phase0_sessions (goal_id, folder_json, updated_at)
                     VALUES ('G1', '{}', 1);
                 UPDATE cards SET milestone = 'M1' WHERE id = 'C00001';
                 INSERT INTO merges (id, repo_id, card_id, status, enqueued_at, updated_at,
                     merged_at) VALUES ('M1', 'R1', 'C00001', 'merged', 2, 2, 2);",
            )?;
            Ok(())
        })?;
        save_blueprint(&mut db, &blueprint(expect)?).map_err(|e| format!("{e:?}"))?;
        let clock = StepClock(std::cell::Cell::new(10.0));
        let mut proofs = Proofs::default();
        drive(&mut proofs, &mut db, &git, &paths, &clock)?;
        Ok((dir, paths, db))
    }

    /// One manager tick after the other, until the proofs have nothing left to do.
    fn drive(
        proofs: &mut Proofs,
        db: &mut Connection,
        git: &Arc<Canonical>,
        paths: &StatePaths,
        clock: &StepClock,
    ) -> Test {
        let deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < deadline {
            let collected = proofs.collect(db, clock)?;
            let started = proofs.advance(db, git, paths, "R1", clock)?;
            if !collected && !started && !proofs.busy() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        Err("the proofs never came to rest".into())
    }

    fn preview_rows(db: &Connection) -> Test<Vec<TodoItem>> {
        let facts = EngineFacts::new("run", 1.0);
        let snap = crate::uxview::snapshot(db, &facts, 20.0, &mut TodoVersions::new())?;
        Ok(snap
            .todo
            .fyi
            .into_iter()
            .filter(|i| i.kind == TodoKind::M1Preview)
            .collect())
    }

    #[test]
    fn a_proved_first_milestone_leaves_a_folder_and_a_command_to_try_it() -> Test {
        let (_dir, paths, db) = proved("hello")?;

        let folder = paths.root.join("previews").join("G1");
        assert_eq!(std::fs::read_to_string(folder.join("app.txt"))?, "hello\n");
        assert!(folder.join(".git").is_dir(), "a repository of its own");
        let rows = preview_rows(&db)?;
        let [row] = rows.as_slice() else {
            panic!("{rows:?}")
        };
        assert_eq!(
            (row.item_id.as_str(), row.urgency),
            ("m1_preview:G1", Urgency::Fyi)
        );
        let keys: Vec<(&str, Option<&str>)> = row
            .actions
            .iter()
            .map(|a: &ActionSpec| (a.key.as_str(), a.query.as_deref()))
            .collect();
        assert_eq!(
            keys,
            [("enter", Some("proof")), ("c", None), ("d", Some("diff"))]
        );
        let run = row.actions[1].copy.as_ref().ok_or("no command")?;
        assert_eq!(run.argv, ["/bin/cat", "app.txt"]);
        assert_eq!(
            run.display,
            format!(
                "cd {} && PYTHONPATH=src:. /bin/cat app.txt",
                folder.display()
            )
        );
        Ok(())
    }

    #[test]
    fn a_preview_is_made_once_and_keeps_what_a_person_added() -> Test {
        let (_dir, paths, mut db) = proved("hello")?;
        let added = paths.root.join("previews/G1/notes.txt");
        std::fs::write(&added, "mine\n")?;

        let git = Arc::new(runtime::registered(&paths, &db, "R1")?);
        let clock = StepClock(std::cell::Cell::new(30.0));
        drive(&mut Proofs::default(), &mut db, &git, &paths, &clock)?;

        assert_eq!(std::fs::read_to_string(added)?, "mine\n");
        Ok(())
    }

    #[test]
    fn a_preview_that_cannot_be_made_is_reported_and_holds_nothing_up() -> Test {
        let (_dir, _paths, db) = proved_after("hello", |paths| {
            Ok(std::fs::write(paths.root.join("previews"), "in the way")?)
        })?;

        assert!(crate::phase0::proof::m1_preview_ready(&db, "G1")?);
        assert_eq!(preview_rows(&db)?, Vec::new());
        let warned: i64 = db.query_row(
            "SELECT COUNT(*) FROM events WHERE kind = 'admission_blocked' \
             AND payload LIKE '%M1 preview%'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(warned, 1);
        Ok(())
    }

    #[test]
    fn a_failed_first_milestone_leaves_no_preview() -> Test {
        let (_dir, paths, db) = proved("goodbye")?;

        assert!(!paths.root.join("previews").join("G1").exists());
        assert_eq!(preview_rows(&db)?, Vec::new());
        Ok(())
    }
}
