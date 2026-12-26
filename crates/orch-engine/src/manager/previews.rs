//! The M1 preview (DESIGN.md §25.5): a folder a person can try the first milestone in, and the
//! command to do it. It is made from the commit the proofs passed on, beside the manager on a
//! thread of its own, and swapped into place when it is whole. What a person changed or added
//! there is never deleted. orch never runs the command.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, ErrorKind, Read};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use orch_contract::{CommandSpec, EnvVar, Milestone, ProofKind, ProofPath, ProofStep};
use orch_store::write::kv_set;
use orch_store::{Connection, StoreError, read};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use super::engine::{Error, Result, event};
use crate::events::Level;
use crate::gitops::Canonical;
use crate::pasted;
use crate::phase0::gate;
use crate::phase0::proof::{ProofSelector, bundle_gate_passed, load_bundle, to_try};
use crate::state::StatePaths;

/// How long a folder that could not be made or removed waits for another try.
const RETRY_S: f64 = 60.0;

/// What is remembered of a preview that was made.
#[derive(Serialize, Deserialize)]
pub(crate) struct Preview {
    pub(crate) bundle_id: String,
    pub(crate) run: CommandSpec,
    pub(crate) created_at: f64,
    pub(crate) folder: PathBuf,
    /// [`fingerprint`] of the folder as it was made.
    made: String,
}

fn key(goal_id: &str) -> String {
    format!("goal:{goal_id}:m1_preview")
}

fn record(conn: &Connection, goal_id: &str) -> std::result::Result<Option<Preview>, StoreError> {
    Ok(read::kv_get(conn, &key(goal_id))?.and_then(|v| serde_json::from_value(v).ok()))
}

/// The id and time of the latest M1 bundle, when it passed and every M1 card is still merged
/// as it was when the bundle was made.
fn proved(
    conn: &Connection,
    goal_id: &str,
) -> std::result::Result<Option<(String, String, f64)>, StoreError> {
    let Some(bundle) = load_bundle(conn, ProofSelector::Goal(goal_id, Some(Milestone::M1)))? else {
        return Ok(None);
    };
    let merged = gate::merged_at(conn, goal_id, Milestone::M1)?;
    let stands = bundle_gate_passed(&bundle) && merged.is_some_and(|at| bundle.created_at >= at);
    Ok(stands.then_some((bundle.bundle_id, bundle.sha, bundle.created_at)))
}

/// Whether every M1 card is still merged as it was when the latest proofs of M1 were made.
/// It does not say that they passed.
pub(crate) fn stands(conn: &Connection, goal_id: &str) -> std::result::Result<bool, StoreError> {
    let Some(merged) = gate::merged_at(conn, goal_id, Milestone::M1)? else {
        return Ok(false);
    };
    let mut stmt = conn.prepare_cached(
        "SELECT created_at >= ?2 FROM proof_bundles \
         WHERE goal_id = ?1 AND card_id IS NULL AND milestone = 'M1' \
         ORDER BY created_at DESC, rowid DESC LIMIT 1",
    )?;
    let mut rows = stmt.query((goal_id, merged))?;
    Ok(match rows.next()? {
        Some(row) => row.get(0)?,
        None => false,
    })
}

/// The preview of a goal, while the folder is there and the proofs it was made from stand.
pub(crate) fn published(
    conn: &Connection,
    goal_id: &str,
) -> std::result::Result<Option<Preview>, StoreError> {
    let Some(preview) = record(conn, goal_id)? else {
        return Ok(None);
    };
    let current = proved(conn, goal_id)?.is_some_and(|(id, _, _)| id == preview.bundle_id);
    Ok((current && preview.folder.is_dir()).then_some(preview))
}

enum Job {
    Make {
        git: Arc<Canonical>,
        previews: PathBuf,
        sha: String,
        preview: Box<Preview>,
        /// The fingerprint of the folder this one replaces, as it was made.
        old: Option<String>,
    },
    /// Remove the folder of an ended goal unless a person changed it.
    Remove { folder: PathBuf, made: String },
    /// Clear what an earlier manager left half done. The folders of the goals in `keep` stay:
    /// they are recorded, or made again.
    Tidy {
        previews: PathBuf,
        keep: BTreeSet<String>,
    },
}

enum Done {
    Made(Box<Preview>),
    Removed,
    Tidied,
    Stopped,
}

struct Task {
    goal_id: String,
    cancel: Arc<AtomicBool>,
    thread: JoinHandle<std::result::Result<Done, String>>,
}

/// The preview folder being made or removed, one at a time.
#[derive(Default)]
pub(super) struct Previews {
    task: Option<Task>,
    /// Goals whose folder could not be made or removed, and when to try again.
    retry_at: BTreeMap<String, f64>,
    /// Whether this manager has cleared what an earlier one left.
    tidied: bool,
}

impl Drop for Previews {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.cancel.store(true, Ordering::Relaxed);
            let _ = task.thread.join();
        }
    }
}

impl Previews {
    pub(super) fn busy(&self) -> bool {
        self.task.is_some()
    }

    /// Do not put a folder into place any more; [`Self::collect`] still joins the thread.
    pub(super) fn cancel(&self) {
        if let Some(task) = &self.task {
            task.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Record what the finished thread did.
    pub(super) fn collect(&mut self, conn: &mut Connection, now: f64) -> Result<bool> {
        let Some(task) = self.task.take_if(|t| t.thread.is_finished()) else {
            return Ok(false);
        };
        let goal_id = task.goal_id;
        let done = task
            .thread
            .join()
            .unwrap_or_else(|_| Err("the preview thread failed".to_owned()));
        match done {
            Ok(Done::Tidied | Done::Stopped) => {}
            Ok(Done::Made(preview)) => {
                let value = serde_json::to_value(&preview)
                    .map_err(|_| Error::Invalid("cannot record the preview"))?;
                orch_store::write(conn, |tx| kv_set(tx, &key(&goal_id), &value, now))?;
                let _ = fs::remove_file(beside(&preview.folder, MADE));
            }
            Ok(Done::Removed) => {
                orch_store::write(conn, |tx| {
                    tx.execute("DELETE FROM kv WHERE key = ?1", [key(&goal_id)])?;
                    Ok(())
                })?;
            }
            Err(reason) => {
                let reason = format!("cannot prepare the M1 preview: {reason}");
                orch_store::write(conn, |tx| {
                    event(
                        tx,
                        "admission_blocked",
                        Level::Warn,
                        &[("goal", &goal_id), ("host", "mac")],
                        json!({"reasons": [reason]}),
                        now,
                    )
                })?;
                self.retry_at.insert(goal_id, now + RETRY_S);
            }
        }
        Ok(true)
    }

    /// Start on the folder of a running goal that has new proofs, else on the folder of an
    /// ended goal.
    pub(super) fn advance(
        &mut self,
        conn: &Connection,
        git: &Arc<Canonical>,
        paths: &StatePaths,
        repo: &str,
        now: f64,
    ) -> Result<bool> {
        if self.busy() {
            return Ok(false);
        }
        self.retry_at.retain(|_, at| *at > now);
        let tidy = if self.tidied {
            None
        } else {
            left_over(conn, paths, repo)?
        };
        self.tidied = true;
        let next = match tidy {
            Some(job) => Some((String::new(), job)),
            None => self.next(conn, git, paths, repo)?,
        };
        let Some((goal_id, job)) = next else {
            return Ok(false);
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&cancel);
        let thread = std::thread::Builder::new()
            .name("orch-preview".to_owned())
            .spawn(move || run(job, &stop))
            .map_err(|_| Error::Invalid("cannot start the preview thread"))?;
        self.task = Some(Task {
            goal_id,
            cancel,
            thread,
        });
        Ok(true)
    }

    fn next(
        &self,
        conn: &Connection,
        git: &Arc<Canonical>,
        paths: &StatePaths,
        repo: &str,
    ) -> Result<Option<(String, Job)>> {
        for goal_id in gate::running_goals(conn, Some(repo))? {
            if self.retry_at.contains_key(&goal_id) {
                continue;
            }
            let Some((bundle_id, sha, created_at)) = proved(conn, &goal_id)? else {
                continue;
            };
            let old = record(conn, &goal_id)?;
            if old.as_ref().is_some_and(|p| p.bundle_id == bundle_id) {
                continue;
            }
            let steps = gate::steps(conn, &goal_id)?;
            let Some(step) = tried(&steps) else {
                continue;
            };
            let previews = paths.root.join("previews");
            let folder = previews.join(&goal_id);
            let preview = Box::new(Preview {
                bundle_id,
                run: command_in(&folder, step),
                created_at,
                folder,
                made: String::new(),
            });
            let job = Job::Make {
                git: Arc::clone(git),
                previews,
                sha,
                preview,
                old: old.map(|p| p.made),
            };
            return Ok(Some((goal_id, job)));
        }
        for goal_id in ended(conn, repo)? {
            if self.retry_at.contains_key(&goal_id) {
                continue;
            }
            let Some(preview) = record(conn, &goal_id)? else {
                continue;
            };
            let job = Job::Remove {
                folder: preview.folder,
                made: preview.made,
            };
            return Ok(Some((goal_id, job)));
        }
        Ok(None)
    }
}

/// The job that clears what an earlier manager left, when there is a place to look at.
fn left_over(conn: &Connection, paths: &StatePaths, repo: &str) -> Result<Option<Job>> {
    let previews = paths.root.join("previews");
    if !previews.is_dir() {
        return Ok(None);
    }
    let mut keep: BTreeSet<_> = gate::running_goals(conn, Some(repo))?.into_iter().collect();
    let mut stmt = conn
        .prepare("SELECT g.id FROM goals g JOIN kv k ON k.key = 'goal:' || g.id || ':m1_preview'")
        .map_err(StoreError::from)?;
    let recorded = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(StoreError::from)?;
    for goal_id in recorded {
        keep.insert(goal_id.map_err(StoreError::from)?);
    }
    Ok(Some(Job::Tidy { previews, keep }))
}

/// The goals of `repo` with a preview whose cards are no longer being worked on.
fn ended(conn: &Connection, repo: &str) -> std::result::Result<Vec<String>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT g.id FROM goals g JOIN kv k ON k.key = 'goal:' || g.id || ':m1_preview' \
         WHERE g.repo_id = ?1 \
           AND NOT (g.state IN ('active', 'done') AND g.phase = 'running') \
         ORDER BY g.id",
    )?;
    let rows = stmt.query_map([repo], |r| r.get(0))?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

/// The command to try M1 with: the first success path, a required one before the others.
fn tried(steps: &[(Milestone, Vec<ProofStep>)]) -> Option<&ProofStep> {
    steps
        .iter()
        .filter(|(milestone, _)| *milestone == Milestone::M1)
        .flat_map(|(_, steps)| steps)
        .filter(|s| {
            matches!(s.kind, ProofKind::CliTranscript | ProofKind::HttpCheck)
                && s.path == ProofPath::Success
                && s.command.is_some()
        })
        .min_by_key(|s| !s.required)
}

/// The command of `step` as run in `folder`. `display` is what a person pastes into a shell.
fn command_in(folder: &Path, step: &ProofStep) -> CommandSpec {
    let mut run = to_try(step).expect("a tried step has a command");
    let cwd = if run.cwd == "." {
        folder.to_path_buf()
    } else {
        folder.join(&run.cwd)
    };
    run.cwd = cwd.display().to_string();
    // As the manager's own runner: caches that Python leaves would read as a person's changes.
    let no_caches = "PYTHONDONTWRITEBYTECODE";
    if run.env.iter().all(|v| v.name != no_caches) {
        run.env.push(EnvVar {
            name: no_caches.to_owned(),
            value: "1".to_owned(),
        });
    }
    run.display = pasted::line(&run, step.stdin.as_deref());
    run
}

/// Beside the folder of a goal: the folder being made, one being looked at, one that may be
/// deleted, and the fingerprint of one put in place, until its record is written.
const NEW: &str = "new";
const OLD: &str = "old";
const GONE: &str = "gone";
const MADE: &str = "made";

fn beside(folder: &Path, what: &str) -> PathBuf {
    let name = folder.file_name().unwrap_or_default().to_string_lossy();
    folder.with_file_name(format!("{name}.{what}"))
}

fn run(job: Job, cancel: &AtomicBool) -> std::result::Result<Done, String> {
    let done = match job {
        Job::Make {
            git,
            previews,
            sha,
            preview,
            old,
        } => {
            let new = beside(&preview.folder, NEW);
            let done = make(&git, &previews, &sha, preview, old, cancel);
            if !matches!(done, Ok(Done::Made(_))) {
                let _ = fs::remove_dir_all(new);
            }
            done
        }
        Job::Remove { folder, made } => {
            delete_if(&folder, |at| untouched(at, &made, cancel)).map(|_| Done::Removed)
        }
        Job::Tidy { previews, keep } => tidy(&previews, &keep, cancel).map(|()| Done::Tidied),
    };
    match done {
        Err(e) if e.kind() == ErrorKind::Interrupted => Ok(Done::Stopped),
        // Git's own reasons come as `Other`.
        Err(e) if e.kind() == ErrorKind::Other => Err(e.to_string()),
        Err(e) => Err(format!(
            "the preview folder cannot be written ({})",
            e.kind()
        )),
        Ok(done) => Ok(done),
    }
}

fn make(
    git: &Canonical,
    previews: &Path,
    sha: &str,
    mut preview: Box<Preview>,
    old: Option<String>,
    cancel: &AtomicBool,
) -> io::Result<Done> {
    match fs::DirBuilder::new().mode(0o700).create(previews) {
        Err(e) if e.kind() != ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    // Only this thread writes the folder beside, and no row ever names it.
    let new = beside(&preview.folder, NEW);
    match fs::remove_dir_all(&new) {
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    git.materialize(sha, &new, "main", None)
        .map_err(|e| io::Error::other(e.to_string()))?;
    preview.made = fingerprint(&new, cancel)?;
    // A manager that ended before the record leaves the fingerprint of what it put in place, or
    // was about to: then the recorded folder is still there.
    let made = beside(&preview.folder, MADE);
    let ours: Vec<_> = old.into_iter().chain(fs::read_to_string(&made)).collect();
    clear(&preview.folder, &ours, cancel)?;
    fs::write(made, &preview.made)?;
    fs::rename(&new, &preview.folder)?;
    Ok(Done::Made(preview))
}

/// Finish or take back what a manager that ended in the middle of a job left in `previews`.
fn tidy(previews: &Path, keep: &BTreeSet<String>, cancel: &AtomicBool) -> io::Result<()> {
    for entry in fs::read_dir(previews)? {
        let path = entry?.path();
        let Some((folder, what)) = path
            .file_stem()
            .zip(path.extension().and_then(|e| e.to_str()))
            .map(|(goal, what)| (previews.join(goal), what))
        else {
            continue;
        };
        match what {
            NEW | GONE => {
                let _ = fs::remove_dir_all(&path);
            }
            OLD => put_back(&path, &folder).map(drop)?,
            MADE if folder
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|goal| !keep.contains(goal)) =>
            {
                let made = fs::read_to_string(&path)?;
                delete_if(&folder, |at| untouched(at, &made, cancel))?;
                fs::remove_file(&path)?;
            }
            _ => {}
        }
    }
    Ok(())
}

/// Whether `folder` is still the directory that was made, and may be deleted. One that
/// cannot be read in full counts as changed.
///
/// # Errors
/// `Interrupted` when the manager stops before that is known.
fn untouched(folder: &Path, made: &str, cancel: &AtomicBool) -> io::Result<bool> {
    if !fs::symlink_metadata(folder).is_ok_and(|m| m.is_dir()) {
        return Ok(false);
    }
    match fingerprint(folder, cancel) {
        Err(e) if e.kind() == ErrorKind::Interrupted => Err(e),
        now => Ok(now.is_ok_and(|now| now == made)),
    }
}

/// Delete what is at `folder` if `unchanged` says so of it, first where it is and then moved
/// aside, so that nothing saved under its path afterwards goes with it. Where it is now is
/// returned when it stays. A program that has a file open in it, or runs in it, can still write
/// into what is being deleted.
fn delete_if(
    folder: &Path,
    unchanged: impl Fn(&Path) -> io::Result<bool>,
) -> io::Result<Option<PathBuf>> {
    if fs::symlink_metadata(folder).is_err() {
        return Ok(None);
    }
    if !unchanged(folder)? {
        return Ok(Some(folder.to_path_buf()));
    }
    let aside = beside(folder, OLD);
    fs::rename(folder, &aside)?;
    let answer = unchanged(&aside);
    if !matches!(answer, Ok(true)) {
        let left = put_back(&aside, folder)?;
        return answer.map(|_| Some(left));
    }
    let gone = beside(folder, GONE);
    fs::rename(aside, &gone)?;
    fs::remove_dir_all(gone)?;
    Ok(None)
}

/// Put what was moved `aside` back where the person knows it, or, when something else is there
/// by now, under a name of its own. Where it is now is returned.
fn put_back(aside: &Path, folder: &Path) -> io::Result<PathBuf> {
    let place = if fs::symlink_metadata(folder).is_err() {
        folder.to_path_buf()
    } else {
        kept(folder)
    };
    fs::rename(aside, &place)?;
    Ok(place)
}

/// Free the place of a preview: delete what is there if it is as one of `made`, else leave it
/// aside.
fn clear(folder: &Path, made: &[String], cancel: &AtomicBool) -> io::Result<()> {
    let left = delete_if(folder, |at| {
        for made in made {
            if untouched(at, made, cancel)? {
                return Ok(true);
            }
        }
        Ok(false)
    })?;
    if left.is_some_and(|at| at == folder) {
        fs::rename(folder, kept(folder))?;
    }
    Ok(())
}

/// A free name beside `folder` for what is kept of it.
fn kept(folder: &Path) -> PathBuf {
    let name = folder.file_name().unwrap_or_default().to_string_lossy();
    (1..)
        .map(|n| folder.with_file_name(format!("{name}.kept-{n}")))
        .find(|p| fs::symlink_metadata(p).is_err())
        .expect("a free name")
}

/// A digest of everything under `root`: names, kinds, permissions, contents and link targets.
/// Git's index is left out: `git status` alone rewrites it.
///
/// # Errors
/// `Interrupted` once `cancel` is set.
fn fingerprint(root: &Path, cancel: &AtomicBool) -> io::Result<String> {
    let go_on = || {
        if cancel.load(Ordering::Relaxed) {
            return Err(io::Error::from(ErrorKind::Interrupted));
        }
        Ok(())
    };
    let mut digest = Sha256::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let mut entries = fs::read_dir(&dir)?.collect::<io::Result<Vec<_>>>()?;
        entries.sort_by_key(fs::DirEntry::file_name);
        for entry in entries {
            go_on()?;
            let path = entry.path();
            let name = path.strip_prefix(root).map_err(io::Error::other)?;
            if name == Path::new(".git/index") {
                continue;
            }
            let meta = entry.metadata()?;
            digest.update(name.as_os_str().as_encoded_bytes());
            digest.update([0]);
            digest.update(meta.permissions().mode().to_le_bytes());
            if meta.is_dir() {
                dirs.push(path);
            } else if meta.is_symlink() {
                digest.update(fs::read_link(&path)?.as_os_str().as_encoded_bytes());
            } else if meta.is_file() {
                let mut file = fs::File::open(&path)?;
                let mut content = Sha256::new();
                let mut block = [0; 65536];
                loop {
                    go_on()?;
                    let read = file.read(&mut block)?;
                    if read == 0 {
                        break;
                    }
                    content.update(&block[..read]);
                }
                digest.update(content.finalize());
            }
        }
    }
    Ok(digest
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

#[cfg(test)]
pub(super) mod tests {
    use std::cell::Cell;
    use std::ffi::OsStr;
    use std::time::{Duration, Instant};

    use orch_contract::{
        ActionSpec, Blueprint, MessageKey, Scalar, Snapshot, TodoItem, TodoKind, Urgency,
    };
    use serde_json::Value;

    use super::*;
    use crate::manager::proofs::Proofs;
    use crate::manager::resident::tests::{StepClock, Test, registered};
    use crate::manager::runtime;
    use crate::mergeq::MAIN_REF;
    use crate::phase0::blueprint::save_blueprint;
    use crate::uxview::{EngineFacts, TodoVersions};

    pub(in crate::manager) fn step(
        id: &str,
        path: &str,
        argv: &[&str],
        stdin: Option<&str>,
        exit: i64,
    ) -> ProofStep {
        serde_json::from_value(json!({
            "proof_id": id, "kind": "cli_transcript", "path": path, "area": null,
            "command": {
                "argv": argv, "cwd": ".",
                "env": [{"name": "PYTHONPATH", "value": "src:."}], "timeout_s": 60,
                "display": argv.join(" "),
            },
            "route": null, "ui": [], "stdin": stdin, "transitions": [],
            "expect": {
                "http": [], "dom": [], "exit_code": exit, "stdout_contains": [],
                "metric_check": null, "limits": null,
            },
            "required": true,
        }))
        .unwrap()
    }

    pub(in crate::manager) fn shows() -> ProofStep {
        step("p1", "success", &["/bin/cat", "app.txt"], None, 0)
    }

    /// The blueprint of the Mock's web scenario with `steps` as the proofs of M1.
    pub(in crate::manager) fn blueprint(steps: Vec<ProofStep>) -> Test<Blueprint> {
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
        for stage in &mut bp.contracts.work.milestones {
            stage.proofs = if stage.milestone == Milestone::M1 {
                steps.iter().map(|s| s.proof_id.clone()).collect()
            } else {
                Vec::new()
            };
        }
        bp.contracts.verification.proofs = steps;
        Ok(bp)
    }

    /// A running goal whose M1 card is merged, and its manager's proofs.
    struct Room {
        _dir: tempfile::TempDir,
        paths: StatePaths,
        db: Connection,
        git: Arc<Canonical>,
        clock: StepClock,
        proofs: Proofs,
    }

    impl Room {
        fn new(steps: Vec<ProofStep>) -> Test<Self> {
            let dir = tempfile::tempdir()?;
            let paths = registered(dir.path())?;
            let mut db = orch_store::open(paths.db())?;
            let git = Arc::new(runtime::registered(&paths, &db, "R1")?);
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
            save_blueprint(&mut db, &blueprint(steps)?).map_err(|e| format!("{e:?}"))?;
            let room = Self {
                _dir: dir,
                paths,
                db,
                git,
                clock: StepClock(Cell::new(10.0)),
                proofs: Proofs::default(),
            };
            room.main_holds("hello\n")?;
            Ok(room)
        }

        /// Make main one commit of `app.txt` and a Python module.
        fn main_holds(&self, text: &str) -> Test {
            let mut listing = String::new();
            for (name, content) in [("app.txt", text), ("helper.py", "x = 1\n")] {
                let source = self.paths.root.join("app.source");
                fs::write(&source, content)?;
                let blob = self.git.run(
                    &[
                        OsStr::new("hash-object"),
                        OsStr::new("-w"),
                        source.as_os_str(),
                    ],
                    Default::default(),
                )?;
                let blob = String::from_utf8(blob.stdout)?;
                listing.push_str(&format!("100644 blob {}\t{name}\n", blob.trim()));
            }
            let tree = self.git.run(
                &["mktree"],
                crate::gitops::Run {
                    input: Some(listing.as_bytes()),
                    ..Default::default()
                },
            )?;
            let tree = String::from_utf8(tree.stdout)?.trim().to_owned();
            self.git
                .set_ref(MAIN_REF, &self.git.commit_for_tree(&tree, None)?)?;
            Ok(())
        }

        /// One manager tick.
        fn tick(&mut self) -> Test<bool> {
            let collected = self.proofs.collect(&mut self.db, &self.clock)?;
            let started =
                self.proofs
                    .advance(&mut self.db, &self.git, &self.paths, "R1", &self.clock)?;
            Ok(collected || started)
        }

        /// Ticks until nothing is left to do.
        fn rest(&mut self) -> Test {
            let deadline = Instant::now() + Duration::from_secs(60);
            while Instant::now() < deadline {
                if !self.tick()? && !self.proofs.busy() {
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            Err("the manager never came to rest".into())
        }

        fn proved(steps: Vec<ProofStep>) -> Test<Self> {
            let mut room = Self::new(steps)?;
            room.rest()?;
            Ok(room)
        }

        /// M1 merged again with `text` on main, proved again.
        fn merged_again(&mut self, text: &str) -> Test {
            self.main_holds(text)?;
            self.db
                .execute("UPDATE merges SET merged_at = 20 WHERE id = 'M1'", [])?;
            self.clock.0.set(30.0);
            self.rest()
        }

        fn warned(&self) -> Test<i64> {
            Ok(self.db.query_row(
                "SELECT COUNT(*) FROM events WHERE kind = 'admission_blocked' \
                 AND payload LIKE '%M1 preview%'",
                [],
                |r| r.get(0),
            )?)
        }

        fn folder(&self) -> PathBuf {
            self.paths.root.join("previews/G1")
        }

        fn read(&self, path: &str) -> Option<String> {
            fs::read_to_string(self.paths.root.join("previews").join(path)).ok()
        }

        fn snapshot(&self) -> Test<Snapshot> {
            let facts = EngineFacts::new("run", 1.0);
            let mut versions = TodoVersions::new();
            Ok(crate::uxview::snapshot(
                &self.db,
                &facts,
                40.0,
                &mut versions,
            )?)
        }

        /// Whether the goal page says that the preview is ready.
        fn ready(&self) -> Test<bool> {
            Ok(self.snapshot()?.goals[0].preview_ready)
        }

        fn rows(&self) -> Test<Vec<TodoItem>> {
            Ok(self
                .snapshot()?
                .todo
                .fyi
                .into_iter()
                .filter(|i| i.kind == TodoKind::M1Preview)
                .collect())
        }

        fn command(&self) -> Test<CommandSpec> {
            let rows = self.rows()?;
            let [row] = rows.as_slice() else {
                return Err(format!("{rows:?}").into());
            };
            Ok(row.actions[1].copy.clone().ok_or("no command")?)
        }
    }

    /// §27.12: after its last card a milestone says how many of its proofs are done.
    #[test]
    fn a_goal_says_how_far_the_proofs_of_its_milestone_are() -> Test {
        let mut room = Room::new(vec![shows()])?;
        let go = room.paths.root.join("go");
        let waits = format!("while [ ! -e '{}' ]; do sleep 0.02; done", go.display());
        let again = step("p2", "success", &["/bin/sh", "-c", &waits], None, 0);
        save_blueprint(
            &mut room.db,
            &Blueprint {
                version: 2,
                ..blueprint(vec![shows(), again])?
            },
        )
        .map_err(|e| format!("{e:?}"))?;
        let underway = crate::uxview::Shared::default();
        room.proofs = Proofs::telling(underway.clone());
        let line = |room: &Room| -> Test<_> {
            let facts = EngineFacts {
                underway: underway.now(),
                ..EngineFacts::new("run", 1.0)
            };
            let mut versions = TodoVersions::new();
            let snap = crate::uxview::explained(&room.db, &facts, 40.0, &mut versions)?;
            let stage = snap.goals[0].stage.clone();
            Ok(stage.map(|s| (s.key, s.args.into_values().collect::<Vec<_>>())))
        };
        assert_eq!(line(&room)?, None);

        room.tick()?;
        let deadline = Instant::now() + Duration::from_secs(60);
        while line(&room)?.is_none() {
            assert!(Instant::now() < deadline, "it never started");
        }
        let m1 = Scalar::Str("M1".to_owned());
        let int = Scalar::Int;
        let none = (
            MessageKey::StageMilestoneProof,
            vec![int(0), m1.clone(), int(2)],
        );
        assert_eq!(line(&room)?, Some(none), "one run of a proof shows nothing");
        fs::write(&go, "")?;
        room.rest()?;
        let done = (MessageKey::StageMilestoneProofDone, vec![m1, int(2)]);
        assert_eq!(line(&room)?, Some(done));

        // The next merge has more to say.
        room.db
            .execute("UPDATE merges SET merged_at = 20 WHERE id = 'M1'", [])?;
        assert_eq!(line(&room)?, None);
        Ok(())
    }

    #[test]
    fn a_proved_first_milestone_leaves_a_folder_and_a_command_to_try_it() -> Test {
        let room = Room::proved(vec![shows()])?;

        assert_eq!(room.read("G1/app.txt").as_deref(), Some("hello\n"));
        assert!(
            room.folder().join(".git").is_dir(),
            "a repository of its own"
        );
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(room.folder())
            .args(["status", "--porcelain"])
            .output()?;
        assert!(status.status.success());
        assert_eq!(status.stdout, b"", "it still works where it was swapped to");
        let rows = room.rows()?;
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
        let run = room.command()?;
        assert_eq!(run.argv, ["/bin/cat", "app.txt"]);
        assert_eq!(
            run.display,
            format!(
                "cd {} && PYTHONPATH=src:. PYTHONDONTWRITEBYTECODE=1 /bin/cat app.txt",
                room.folder().display()
            )
        );
        Ok(())
    }

    #[test]
    fn a_pasted_command_survives_spaces_in_the_folder_and_the_arguments() {
        let step = step(
            "p1",
            "success",
            &["python3", "-m", "notes", "it's two words"],
            None,
            0,
        );

        let run = command_in(Path::new("/a b/previews/G1"), &step);

        assert_eq!(run.cwd, "/a b/previews/G1");
        assert_eq!(
            run.display,
            "cd '/a b/previews/G1' && PYTHONPATH=src:. PYTHONDONTWRITEBYTECODE=1 python3 -m notes \
             'it'\"'\"'s two words'"
        );
    }

    #[test]
    fn a_server_is_offered_with_the_port_it_listens_on() {
        let mut step = step("m1-http-1", "success", &["python3", "app.py"], None, 0);
        step.kind = ProofKind::HttpCheck;
        let run = command_in(Path::new("/p"), &step);
        assert!(run.display.contains(" PORT=8000 "), "{}", run.display);
        assert!(tried(&[(Milestone::M1, vec![step])]).is_some());
    }

    #[test]
    fn the_command_to_try_is_a_success_path_given_its_input() -> Test {
        let fails = step("p1", "error", &["/bin/cat", "nope"], None, 1);
        let fed = step(
            "p2",
            "success",
            &["/bin/cat", "-", "app.txt"],
            Some("hi"),
            0,
        );
        let room = Room::proved(vec![
            fails,
            fed,
            step("p3", "success", &["/bin/ls"], None, 0),
        ])?;

        let run = room.command()?;

        assert_eq!(run.argv, ["/bin/cat", "-", "app.txt"]);
        assert!(
            run.display.ends_with(
                "&& printf 'hi' | PYTHONPATH=src:. PYTHONDONTWRITEBYTECODE=1 /bin/cat - app.txt"
            ),
            "{}",
            run.display
        );
        Ok(())
    }

    #[test]
    fn a_milestone_without_a_success_path_has_no_preview() -> Test {
        let fails = step("p1", "error", &["/bin/cat", "nope"], None, 1);
        let room = Room::proved(vec![fails])?;

        assert_eq!(room.rows()?, Vec::new());
        assert!(!room.folder().exists());
        Ok(())
    }

    #[test]
    fn a_failed_first_milestone_leaves_no_preview() -> Test {
        let room = Room::proved(vec![step("p1", "success", &["/bin/cat", "nope"], None, 0)])?;

        assert!(!room.folder().exists());
        assert_eq!(room.rows()?, Vec::new());
        Ok(())
    }

    #[test]
    fn a_preview_is_made_once_and_keeps_what_a_person_added() -> Test {
        let mut room = Room::proved(vec![shows()])?;
        fs::write(room.folder().join("notes.txt"), "mine\n")?;

        room.proofs = Proofs::default();
        room.rest()?;

        assert_eq!(room.read("G1/notes.txt").as_deref(), Some("mine\n"));
        Ok(())
    }

    #[test]
    fn new_proofs_replace_a_preview_nobody_touched() -> Test {
        let mut room = Room::proved(vec![shows()])?;

        room.merged_again("again\n")?;

        assert_eq!(room.read("G1/app.txt").as_deref(), Some("again\n"));
        let left: Vec<_> = fs::read_dir(room.paths.root.join("previews"))?
            .map(|e| Ok(e?.file_name()))
            .collect::<io::Result<_>>()?;
        assert_eq!(left, ["G1"]);
        assert_eq!(room.rows()?.len(), 1);
        Ok(())
    }

    #[test]
    fn new_proofs_set_a_preview_a_person_changed_aside() -> Test {
        let mut room = Room::proved(vec![shows()])?;
        fs::write(room.folder().join("app.txt"), "my edit\n")?;
        fs::write(room.folder().join("notes.txt"), "mine\n")?;

        room.merged_again("again\n")?;

        assert_eq!(room.read("G1/app.txt").as_deref(), Some("again\n"));
        assert_eq!(room.read("G1.kept-1/app.txt").as_deref(), Some("my edit\n"));
        assert_eq!(room.read("G1.kept-1/notes.txt").as_deref(), Some("mine\n"));
        Ok(())
    }

    #[test]
    fn the_folder_is_made_beside_the_manager() -> Test {
        let mut room = Room::new(vec![shows()])?;
        let deadline = Instant::now() + Duration::from_secs(60);
        while load_bundle(&room.db, ProofSelector::Goal("G1", Some(Milestone::M1)))?.is_none() {
            assert!(Instant::now() < deadline, "no proof");
            room.tick()?;
            std::thread::sleep(Duration::from_millis(1));
        }

        assert!(
            room.proofs.busy(),
            "the manager did not wait for the folder"
        );
        assert_eq!(room.rows()?, Vec::new());
        room.rest()?;
        assert_eq!(room.rows()?.len(), 1);
        Ok(())
    }

    #[test]
    fn a_preview_that_cannot_be_made_is_reported_and_waits_before_the_next_try() -> Test {
        let mut room = Room::new(vec![shows()])?;
        let in_the_way = room.paths.root.join("previews");
        fs::write(&in_the_way, "in the way")?;
        let deadline = Instant::now() + Duration::from_secs(60);
        while room.warned()? == 0 {
            assert!(Instant::now() < deadline, "no warning");
            // The attempt takes long: the clock moves on while it runs.
            room.clock.0.set(room.clock.0.get() + 100.0);
            room.tick()?;
            std::thread::sleep(Duration::from_millis(5));
        }

        room.tick()?;
        assert!(!room.proofs.busy(), "tried again at once");
        assert_eq!(room.rows()?, Vec::new());

        fs::remove_file(in_the_way)?;
        room.clock.0.set(room.clock.0.get() + RETRY_S);
        room.rest()?;
        assert_eq!(room.rows()?.len(), 1);
        assert_eq!(room.warned()?, 1);
        Ok(())
    }

    #[test]
    fn a_remake_that_fails_shows_no_row_and_leaves_the_old_folder_whole() -> Test {
        let mut room = Room::proved(vec![shows()])?;
        fs::write(room.paths.root.join("previews/G1.new"), "in the way")?;

        room.merged_again("again\n")?;

        assert_eq!(room.rows()?, Vec::new());
        assert_eq!(room.read("G1/app.txt").as_deref(), Some("hello\n"));
        Ok(())
    }

    #[test]
    fn an_undone_card_takes_the_row_with_it() -> Test {
        let room = Room::proved(vec![shows()])?;
        assert_eq!(room.rows()?.len(), 1);
        assert!(room.ready()?);

        room.db.execute(
            "UPDATE cards SET state = 'held', hold_kind = 'human_undo' WHERE id = 'C00001'",
            [],
        )?;

        assert_eq!(room.rows()?, Vec::new());
        assert!(!room.ready()?, "main no longer has what was proved");
        Ok(())
    }

    /// Undoing the last merge from the completion briefing leaves the goal finished.
    #[test]
    fn a_finished_goal_that_lost_a_card_has_no_preview() -> Test {
        let room = Room::proved(vec![shows()])?;
        room.db
            .execute("UPDATE goals SET state = 'done', phase = 'briefing'", [])?;
        assert!(room.ready()?);

        room.db.execute(
            "UPDATE cards SET state = 'held', hold_kind = 'human_undo' WHERE id = 'C00001'",
            [],
        )?;

        assert!(!room.ready()?);
        Ok(())
    }

    /// A card that was undone and merged again is not proved by the proofs from before.
    #[test]
    fn a_first_milestone_merged_again_is_not_ready_until_it_is_proved_again() -> Test {
        let mut room = Room::proved(vec![shows()])?;

        room.db
            .execute("UPDATE merges SET merged_at = 20 WHERE id = 'M1'", [])?;
        assert!(!room.ready()?);

        room.merged_again("again\n")?;
        assert!(room.ready()?);
        Ok(())
    }

    /// The undone card's own merge row carries the time of its revert.
    #[test]
    fn dropping_an_undone_card_does_not_bring_the_row_back() -> Test {
        let mut room = Room::new(vec![shows()])?;
        room.db.execute_batch(
            "CREATE TEMP TABLE other AS SELECT * FROM cards WHERE id = 'C00001';
             UPDATE other SET id = 'C00002', slug = 'other';
             INSERT INTO cards SELECT * FROM other;
             DROP TABLE other;
             INSERT INTO merges (id, repo_id, card_id, status, enqueued_at, updated_at, merged_at)
                 VALUES ('M2', 'R1', 'C00002', 'merged', 5, 5, 5);",
        )?;
        room.rest()?;
        assert_eq!(room.rows()?.len(), 1);

        room.db.execute_batch(
            "UPDATE merges SET merged_at = 20 WHERE id = 'M2';
             UPDATE cards SET state = 'cancelled' WHERE id = 'C00002';",
        )?;

        assert_eq!(room.rows()?, Vec::new());
        Ok(())
    }

    #[test]
    fn a_folder_a_person_removed_is_no_row() -> Test {
        let mut room = Room::proved(vec![shows()])?;

        fs::remove_dir_all(room.folder())?;
        room.rest()?;

        assert_eq!(room.rows()?, Vec::new());
        assert!(!room.folder().exists());
        Ok(())
    }

    const END: &str = "UPDATE goals SET state = 'done', phase = 'briefing' WHERE id = 'G1'";

    #[test]
    fn an_ended_goal_leaves_no_folder_unless_a_person_changed_it() -> Test {
        let mut untouched = Room::proved(vec![shows()])?;
        untouched.db.execute(END, [])?;
        untouched.rest()?;
        assert!(!untouched.folder().exists());

        let mut changed = Room::proved(vec![shows()])?;
        fs::write(changed.folder().join("notes.txt"), "mine\n")?;
        changed.db.execute(END, [])?;
        changed.rest()?;
        assert_eq!(changed.read("G1/notes.txt").as_deref(), Some("mine\n"));
        Ok(())
    }

    #[test]
    fn an_ended_goal_keeps_a_folder_it_cannot_read_and_says_nothing() -> Test {
        let mut room = Room::proved(vec![shows()])?;
        let locked = room.folder().join("locked");
        fs::write(&locked, "mine\n")?;
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000))?;

        room.db.execute(END, [])?;
        room.rest()?;

        assert!(locked.exists());
        assert_eq!(room.warned()?, 0);
        assert!(record(&room.db, "G1")?.is_none());
        Ok(())
    }

    #[test]
    fn a_link_a_person_put_in_the_folders_place_stays() -> Test {
        let mut room = Room::proved(vec![shows()])?;
        let moved = room.paths.root.join("elsewhere");
        fs::rename(room.folder(), &moved)?;
        std::os::unix::fs::symlink(&moved, room.folder())?;

        room.db.execute(END, [])?;
        room.rest()?;

        assert!(fs::symlink_metadata(room.folder())?.is_symlink());
        assert!(moved.join("app.txt").is_file());
        Ok(())
    }

    #[test]
    fn a_changed_folder_is_never_moved_to_look_at_it() -> Test {
        let dir = tempfile::tempdir()?;
        let folder = dir.path().join("G1");
        fs::create_dir(&folder)?;

        let left = delete_if(&folder, |at| {
            assert_eq!(at, folder);
            Ok(false)
        })?;

        assert_eq!(left, Some(folder));
        Ok(())
    }

    #[test]
    fn a_stop_while_a_folder_is_looked_at_puts_it_back() -> Test {
        let dir = tempfile::tempdir()?;
        let folder = dir.path().join("G1");
        fs::create_dir(&folder)?;
        fs::write(folder.join("app.txt"), "hello\n")?;

        let left = delete_if(&folder, |at| {
            if at == folder {
                Ok(true)
            } else {
                Err(ErrorKind::Interrupted.into())
            }
        });

        assert!(left.is_err_and(|e| e.kind() == ErrorKind::Interrupted));
        assert!(folder.join("app.txt").is_file());
        assert_eq!(fs::read_dir(dir.path())?.count(), 1);
        Ok(())
    }

    #[test]
    fn a_stop_ends_the_look_at_a_folder() -> Test {
        let dir = tempfile::tempdir()?;
        fs::write(dir.path().join("app.txt"), "hello\n")?;

        let stopped = fingerprint(dir.path(), &AtomicBool::new(true));

        assert!(stopped.is_err_and(|e| e.kind() == ErrorKind::Interrupted));
        Ok(())
    }

    /// What a manager that ended in the middle leaves is tidied by the next one.
    #[test]
    fn a_new_manager_clears_what_the_last_one_left_half_done() -> Test {
        let mut room = Room::proved(vec![shows()])?;
        let previews = room.paths.root.join("previews");
        // Being made, being deleted, being looked at, and put in place but not yet recorded.
        for name in ["G7.new", "G7.gone", "G8.old", "G9"] {
            fs::create_dir(previews.join(name))?;
            fs::write(previews.join(name).join("app.txt"), "hello\n")?;
        }
        let made = fingerprint(&previews.join("G9"), &AtomicBool::new(false))?;
        fs::write(previews.join("G9.made"), made)?;
        fs::create_dir(previews.join("G5.kept-1"))?;

        room.proofs = Proofs::default();
        room.rest()?;

        let mut left: Vec<_> = fs::read_dir(previews)?
            .map(|e| Ok(e?.file_name().into_string().unwrap_or_default()))
            .collect::<io::Result<_>>()?;
        left.sort();
        assert_eq!(left, ["G1", "G5.kept-1", "G8"]);
        assert_eq!(room.rows()?.len(), 1);
        Ok(())
    }

    /// A stop between the swap and its record.
    #[test]
    fn a_folder_put_in_place_without_a_record_is_made_again_in_the_same_place() -> Test {
        let mut room = Room::proved(vec![shows()])?;
        let made = record(&room.db, "G1")?.ok_or("no record")?.made;
        fs::write(room.paths.root.join("previews/G1.made"), made)?;
        room.db
            .execute("DELETE FROM kv WHERE key = ?1", [key("G1")])?;

        room.proofs = Proofs::default();
        room.rest()?;

        assert_eq!(room.rows()?.len(), 1);
        let left = fs::read_dir(room.paths.root.join("previews"))?.count();
        assert_eq!(left, 1, "nothing was set aside");
        Ok(())
    }

    /// The manager ended after it put a folder in place, or right before, and the record is
    /// still that of the folder before.
    #[test]
    fn a_folder_put_in_place_after_the_recorded_one_is_not_taken_for_a_persons() -> Test {
        for put_in_place in [true, false] {
            let mut room = Room::proved(vec![shows()])?;
            let mut value = read::kv_get(&room.db, &key("G1"))?.ok_or("no record")?;
            let there = value["made"].as_str().ok_or("no fingerprint")?.to_owned();
            let left = room.paths.root.join("previews/G1.made");
            if put_in_place {
                fs::write(left, &there)?;
                value["made"] = "of the folder before".into();
            } else {
                fs::write(left, "of the folder that never came")?;
            }
            // Another bundle than the one that is proved now.
            value["bundle_id"] = "before".into();
            orch_store::write(&mut room.db, |tx| kv_set(tx, &key("G1"), &value, 1.0))?;

            room.proofs = Proofs::default();
            room.rest()?;

            assert_eq!(room.rows()?.len(), 1);
            let left = fs::read_dir(room.paths.root.join("previews"))?.count();
            assert_eq!(left, 1, "nothing was set aside");
        }
        Ok(())
    }

    #[test]
    fn what_is_saved_while_a_folder_is_looked_at_is_not_deleted() -> Test {
        let dir = tempfile::tempdir()?;
        let folder = dir.path().join("G1");
        fs::create_dir(&folder)?;

        delete_if(&folder, |_| {
            // An editor saves under the folder's path, making the folder again if it has to.
            fs::create_dir_all(&folder).unwrap();
            fs::write(folder.join("late.txt"), "mine\n").unwrap();
            Ok(true)
        })?;

        assert_eq!(
            fs::read_to_string(folder.join("late.txt")).ok().as_deref(),
            Some("mine\n")
        );
        Ok(())
    }

    #[test]
    fn running_the_offered_command_leaves_nothing_that_keeps_the_folder() -> Test {
        let imports = step(
            "p1",
            "success",
            &["python3", "-c", "import helper"],
            None,
            0,
        );
        let mut room = Room::proved(vec![imports])?;

        let ran = std::process::Command::new("/bin/sh")
            .args(["-c", &room.command()?.display])
            .env_remove("PYTHONDONTWRITEBYTECODE")
            .env_remove("PYTHONPYCACHEPREFIX")
            .status()?;
        assert!(ran.success());
        room.db.execute(END, [])?;
        room.rest()?;

        assert!(!room.folder().exists());
        Ok(())
    }
}
