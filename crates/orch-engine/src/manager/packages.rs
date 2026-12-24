//! Packages a worker asks for in the middle of a goal (DESIGN.md §25.5, U40): the request, who
//! approves it, and the manager's own commit of the new dependency files.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use orch_contract::{ApprovalMode, Ecosystem, PackageChange, PackageRequest, TextOrigin};
use orch_store::v4::{self, PackageRequestRow};
use orch_store::write::kv_set;
use orch_store::{Connection, StoreError, Transaction, read, work};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::codec::card_from_row;
use super::engine::{Error, LOCK, Result, key, state};
use super::envcache::{Cache, Recipe, Written};
use super::holds::hold;
use super::ports::Clock;
use super::worker_status::{MISSING_DEPENDENCY, MissingDependency};
use crate::gitops::{Canonical, CanonicalError, FILE_MODE, LockError, Run, TreeEntry};
use crate::hold_actions::hint_kv_key;
use crate::mergeq::MAIN_REF;
use crate::model::{Card, CardState, HoldKind};
use crate::phase0::blueprint::load_blueprint;
use crate::stacks::Stack;
use crate::state::StatePaths;

/// A card that asks for more goes to the person: its worker does not know what it needs.
const MAX_REQUESTS: usize = 5;
const PENDING: &str = "pending";
const APPROVED: &str = "approved";
const REJECTED: &str = "rejected";
const AUTO_RULE: &str = "auto_rule";
/// The state of a card whose worker asked for a package.
const WAITING: &str = "waiting_env";

fn text_enum<T: DeserializeOwned>(text: &str) -> Option<T> {
    serde_json::from_value(json!(text)).ok()
}

/// The request of a row, unless another version of the program wrote it.
fn wanted(row: &PackageRequestRow) -> Option<MissingDependency> {
    Some(MissingDependency {
        ecosystem: text_enum(&row.ecosystem)?,
        name: row.name.clone(),
        version_spec: row.version_spec.clone(),
        change: text_enum(&row.change)?,
        reason: row.reason.clone(),
    })
}

/// Set once the project has the approved change: `{"commit"}`, null when none was needed.
fn done_key(id: &str) -> String {
    format!("package:{id}")
}

fn done(conn: &Connection, id: &str) -> std::result::Result<bool, StoreError> {
    Ok(read::kv_get(conn, &done_key(id))?.is_some())
}

/// Record what the blocked worker of `c` asks for, and let the card wait for it. False when
/// the person has to look at the card instead: the change was refused before, the project has
/// it already, or the card asked too often.
pub(super) fn request(
    tx: &Transaction<'_>,
    c: &Card,
    attempt: &str,
    asked: &MissingDependency,
    now: f64,
) -> std::result::Result<bool, StoreError> {
    if orch_store::user_version(tx)? < 4 {
        return Ok(false);
    }
    let before = v4::list_package_requests(tx, None, Some(&c.id))?;
    let same = before.iter().rev().find(|r| {
        r.ecosystem == asked.ecosystem.as_str()
            && r.name.eq_ignore_ascii_case(&asked.name)
            && r.change == asked.change.as_str()
            && (r.state == REJECTED || r.version_spec == asked.version_spec)
    });
    if let Some(same) = same {
        // A stop or a failed installation can come between the approval and the package.
        if same.state != APPROVED || done(tx, &same.id)? {
            return Ok(false);
        }
    } else if before.len() >= MAX_REQUESTS {
        return Ok(false);
    } else {
        let all = v4::list_package_requests(tx, None, None)?;
        let last = all
            .iter()
            .filter_map(|r| r.id.strip_prefix('D')?.parse::<u64>().ok())
            .max();
        v4::insert_package_request(
            tx,
            &PackageRequestRow {
                id: format!("D{}", last.unwrap_or(0) + 1),
                goal_id: c.goal_id.clone(),
                card_id: c.id.clone(),
                attempt_id: attempt.to_owned(),
                ecosystem: asked.ecosystem.as_str().to_owned(),
                name: asked.name.clone(),
                version_spec: asked.version_spec.clone(),
                change: asked.change.as_str().to_owned(),
                reason: asked.reason.clone(),
                state: PENDING.to_owned(),
                decided_by: None,
                created_at: now,
                updated_at: now,
            },
        )?;
    }
    state(tx, c, WAITING, now)?;
    Ok(true)
}

/// What became of a person's answer.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Decided {
    Done,
    NotFound,
    /// The request was answered before.
    Stale,
}

/// Take a person's answer to a request (`package_decide`). A refused card goes on without the
/// change.
pub(crate) fn decide(
    conn: &mut Connection,
    id: &str,
    approve: bool,
    now: f64,
) -> std::result::Result<Decided, StoreError> {
    if orch_store::user_version(conn)? < 4 {
        return Ok(Decided::NotFound);
    }
    orch_store::write(conn, |tx| {
        let rows = v4::list_package_requests(tx, None, None)?;
        let Some(row) = rows.into_iter().find(|r| r.id == id) else {
            return Ok(Decided::NotFound);
        };
        if row.state != PENDING {
            return Ok(Decided::Stale);
        }
        let to = if approve { APPROVED } else { REJECTED };
        v4::decide_package_request(tx, id, to, "human", now)?;
        if !approve && let Some(card) = waiting(tx, &row)? {
            let what = wanted(&row).map_or_else(String::new, |w| described(&w));
            let text = format!("Do the work without this package change: {what}.");
            kv_set(
                tx,
                &hint_kv_key(&card.id),
                &json!({"text": text, "at": now}),
                now,
            )?;
            state(tx, &card, "ready", now)?;
        }
        Ok(Decided::Done)
    })
}

/// Such as `add pandas>=2 (pypi)`.
fn described(asked: &MissingDependency) -> String {
    format!(
        "{} {} ({})",
        asked.change.as_str(),
        asked.spec(),
        asked.ecosystem.as_str()
    )
}

/// The card of a request, while it waits for it in a goal that goes on.
fn waiting(
    conn: &Connection,
    row: &PackageRequestRow,
) -> std::result::Result<Option<Card>, StoreError> {
    let card = read::get_card(conn, &row.card_id)?
        .and_then(|c| card_from_row(&c).ok())
        .filter(|c| c.state == CardState::WaitingEnv);
    let goal = read::get_goal(conn, &row.goal_id)?;
    Ok(card.filter(|_| goal.is_some_and(|g| g.state == "active")))
}

/// A request as a screen shows it, with its time.
pub(crate) struct Shown {
    pub request: PackageRequest,
    /// Name and versions in one text.
    pub spec: String,
    pub at: f64,
}

/// The requests that wait for the person, and the changes the rule of Auto let through in the
/// goals that go on.
///
/// # Errors
/// A database failure.
pub(crate) fn shown(
    conn: &Connection,
) -> std::result::Result<(Vec<Shown>, Vec<Shown>), StoreError> {
    let (mut pending, mut installed) = (Vec::new(), Vec::new());
    if orch_store::user_version(conn)? < 4 {
        return Ok((pending, installed));
    }
    for row in v4::list_package_requests(conn, None, None)? {
        let open = row.state == PENDING && waiting(conn, &row)?.is_some();
        let ruled = row.decided_by.as_deref() == Some(AUTO_RULE)
            && done(conn, &row.id)?
            && read::get_goal(conn, &row.goal_id)?.is_some_and(|g| g.state == "active");
        let Some(asked) = wanted(&row).filter(|_| open || ruled) else {
            continue;
        };
        let item = Shown {
            spec: asked.spec(),
            at: if open { row.created_at } else { row.updated_at },
            request: PackageRequest {
                request_id: row.id,
                goal_id: row.goal_id,
                card_id: row.card_id,
                attempt_id: row.attempt_id,
                ecosystem: asked.ecosystem,
                name: row.name,
                version_spec: row.version_spec,
                change: asked.change,
                reason: orch_contract::DisplayText::new(row.reason, TextOrigin::Worker),
                state: row.state,
                decided_by: row.decided_by,
            },
        };
        if open {
            pending.push(item);
        } else {
            installed.push(item);
        }
    }
    Ok((pending, installed))
}

struct Task {
    row: PackageRequestRow,
    /// The commit whose files were changed.
    from: String,
    cancel: Arc<AtomicBool>,
    /// The end of the log when the packages cannot be installed, nothing when it was stopped.
    thread: JoinHandle<Option<std::result::Result<Written, Vec<String>>>>,
}

/// A finished change that is not on `main` yet.
struct Ready {
    row: PackageRequestRow,
    from: String,
    files: Written,
}

/// The package change in progress, one at a time.
#[derive(Default)]
pub(super) struct Packages {
    task: Option<Task>,
    ready: Option<Ready>,
    /// The requests the rule of Auto left to the person.
    asked: BTreeSet<String>,
}

pub(super) struct Context<'a> {
    pub git: &'a Arc<Canonical>,
    pub paths: &'a StatePaths,
    pub repo: &'a str,
    pub python: &'a Path,
    pub clock: &'a dyn Clock,
    /// An undo is being checked: the next `main` comes from it.
    pub undoing: bool,
}

struct Job {
    git: Arc<Canonical>,
    paths: StatePaths,
    python: PathBuf,
    from: String,
    asked: MissingDependency,
    cancel: Arc<AtomicBool>,
}

impl Job {
    /// Change the dependency files in a copy of the project, and install what they say now.
    fn run(&self) -> Option<std::result::Result<Written, Vec<String>>> {
        let none = || Some(Err(Vec::new()));
        let Ok(tmp) = tempfile::tempdir() else {
            return none();
        };
        let folder = tmp.path().join("project");
        if std::fs::create_dir(&folder).is_err()
            || self.git.write_files(&self.from, &folder).is_err()
        {
            return none();
        }
        let Ok(local) = super::runtime::runner(&self.paths, &self.python, Vec::new()) else {
            return none();
        };
        let stopped = || self.cancel.load(Ordering::Relaxed) || local.interrupted();
        Cache::of(&self.paths).forget_failures();
        let result = local
            .change(&self.asked, &folder, &stopped)
            .and_then(|(installer, files)| {
                let recipes = Recipe::all(&folder);
                match recipes.iter().find(|r| r.installer() == installer) {
                    Some(recipe) => local.install(recipe, &folder, &stopped).map(|_| files),
                    // The last package went.
                    None => Ok(files),
                }
            });
        (!stopped()).then(|| result.map_err(|failure| failure.log))
    }
}

impl Drop for Packages {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.cancel.store(true, Ordering::Relaxed);
            let _ = task.thread.join();
        }
    }
}

impl Packages {
    pub(super) fn busy(&self) -> bool {
        self.task.is_some()
    }

    /// End the running installation; [`Self::collect`] still joins it.
    pub(super) fn cancel(&self) {
        if let Some(task) = &self.task {
            task.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Take the result of a finished installation. One that was stopped is made again.
    pub(super) fn collect(&mut self, conn: &mut Connection, clock: &dyn Clock) -> Result<bool> {
        let Some(task) = self.task.take_if(|t| t.thread.is_finished()) else {
            return Ok(false);
        };
        let result = task
            .thread
            .join()
            .map_err(|_| Error::Invalid("the package thread failed"))?;
        match result {
            Some(Ok(files)) => {
                self.ready = Some(Ready {
                    row: task.row,
                    from: task.from,
                    files,
                });
            }
            Some(Err(log)) => {
                if let Some(card) = waiting(conn, &task.row)? {
                    let facts = json!({"package": task.row.id, "install_log": log});
                    let why = format!("blocked: {MISSING_DEPENDENCY}");
                    let now = clock.now();
                    orch_store::write(conn, |tx| {
                        hold(tx, &card, HoldKind::Blocked, &why, None, Some(&facts), now)
                    })?;
                }
            }
            None => {}
        }
        Ok(true)
    }

    /// Put a finished change on `main`, let Auto approve what its rule allows, and start on the
    /// next approved request.
    pub(super) fn advance(&mut self, conn: &mut Connection, cx: &Context<'_>) -> Result<bool> {
        if self.task.is_some() || orch_store::user_version(conn)? < 4 {
            return Ok(false);
        }
        if let Some(ready) = self.ready.take() {
            let settled = settle(conn, cx, &ready)?;
            if !settled {
                self.ready = Some(ready);
            }
            return Ok(settled);
        }
        let now = cx.clock.now();
        let mut changed = false;
        for row in v4::list_package_requests(conn, Some(PENDING), None)? {
            if self.asked.contains(&row.id) || waiting(conn, &row)?.is_none() {
                continue;
            }
            if allowed(conn, cx, &row)? {
                orch_store::write(conn, |tx| {
                    v4::decide_package_request(tx, &row.id, APPROVED, AUTO_RULE, now)
                })?;
                changed = true;
            } else {
                self.asked.insert(row.id);
            }
        }
        for row in v4::list_package_requests(conn, Some(APPROVED), None)? {
            let Some(card) = waiting(conn, &row)?.filter(|c| c.repo_id == cx.repo) else {
                continue;
            };
            let Some(asked) = wanted(&row) else {
                continue;
            };
            if asked.ecosystem == Ecosystem::System {
                // The person installs it: the manager is no administrator of the machine.
                finish(conn, &row, &card, None, now)?;
                return Ok(true);
            }
            let from = cx.git.rev_parse(MAIN_REF)?;
            let cancel = Arc::new(AtomicBool::new(false));
            let job = Job {
                git: Arc::clone(cx.git),
                paths: cx.paths.clone(),
                python: cx.python.to_owned(),
                from: from.clone(),
                asked,
                cancel: Arc::clone(&cancel),
            };
            let thread = std::thread::Builder::new()
                .name("orch-packages".to_owned())
                .spawn(move || job.run())
                .map_err(|_| Error::Invalid("cannot start the package thread"))?;
            self.task = Some(Task {
                row,
                from,
                cancel,
                thread,
            });
            return Ok(true);
        }
        Ok(changed)
    }
}

/// Whether Auto takes the request without asking (§25.5 step 3): a package of the design's
/// languages, from the public registry the tools use by themselves.
fn allowed(conn: &Connection, cx: &Context<'_>, row: &PackageRequestRow) -> Result<bool> {
    let auto = v4::get_goal_v4_meta(conn, &row.goal_id)?
        .and_then(|m| m.approval_mode)
        .is_some_and(|m| m == ApprovalMode::Auto.as_str());
    let Some(ecosystem) = text_enum::<Ecosystem>(&row.ecosystem) else {
        return Ok(false);
    };
    if !auto || ecosystem == Ecosystem::System {
        return Ok(false);
    }
    let design = load_blueprint(conn, &row.goal_id, None)
        .map_err(|_| Error::Invalid("cannot read the design"))?;
    let known = design.is_some_and(|bp| {
        Stack::designed(&bp).ecosystem() == ecosystem
            || bp
                .contracts
                .environment
                .packages
                .iter()
                .any(|p| p.ecosystem == ecosystem)
    });
    Ok(known && !other_registry(cx.git, ecosystem)?)
}

/// Whether the project's own settings name another place to fetch packages from.
fn other_registry(git: &Canonical, ecosystem: Ecosystem) -> Result<bool> {
    let (files, marks): (&[&str], &[&str]) = match ecosystem {
        Ecosystem::Pypi => (
            &["pyproject.toml", "uv.toml", "pip.conf", "requirements.txt"],
            &[
                "[[tool.uv.index]]",
                "[[tool.poetry.source]]",
                "[[tool.pdm.source]]",
                "[[index]]",
                "index-url",
                "extra-index-url",
                "find-links",
                "--index-url",
                "--extra-index-url",
                "--find-links",
                "-i ",
                "-f ",
            ],
        ),
        // A line for one scope begins with its name.
        Ecosystem::Npm => (&[".npmrc"], &["registry", "@"]),
        Ecosystem::Crates => (
            &[".cargo/config.toml", ".cargo/config"],
            &["[source", "[registr"],
        ),
        _ => (&[], &[]),
    };
    let tree = git.ls_tree(MAIN_REF)?;
    for entry in files
        .iter()
        .filter_map(|f| tree.get(&OsString::from(f)))
        .filter(|e| e.kind == "blob")
    {
        let text = git.blob_text(&entry.oid, 1024 * 1024)?.text;
        if text
            .lines()
            .any(|l| marks.iter().any(|m| l.trim_start().starts_with(m)))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Commit the changed files on `main` (§25.5 step 5). False when `main` is busy: try again.
fn settle(conn: &mut Connection, cx: &Context<'_>, ready: &Ready) -> Result<bool> {
    let Ready { row, from, files } = ready;
    let Some(card) = waiting(conn, row)? else {
        // Skipped or stopped meanwhile. Nothing needs the package.
        return Ok(true);
    };
    let now = cx.clock.now();
    if files.is_empty() {
        finish(conn, row, &card, None, now)?;
        return Ok(true);
    }
    if cx.undoing || !work::get_committing(conn, Some(cx.repo))?.is_empty() {
        return Ok(false);
    }
    let _lock = match cx.git.lock(LOCK) {
        Ok(lock) => lock,
        Err(LockError::Busy(_)) => return Ok(false),
        Err(e) => return Err(Error::Candidate(e.into())),
    };
    let main = cx.git.rev_parse(MAIN_REF)?;
    let mut tree = cx.git.ls_tree(&main)?;
    if main != *from {
        let old = cx.git.ls_tree(from)?;
        let moved = |(path, _): &(String, Vec<u8>)| {
            let path = OsString::from(path);
            old.get(&path) != tree.get(&path)
        };
        if files.iter().any(moved) {
            // Another change of the packages came first: make this one on top of it.
            return Ok(true);
        }
    }
    for (path, data) in files {
        let input = Run {
            input: Some(data),
            ..Run::default()
        };
        let blob = cx
            .git
            .run(&["hash-object", "-w", "--stdin"], input)
            .map_err(CanonicalError::from)?;
        let entry = TreeEntry {
            mode: FILE_MODE.to_owned(),
            kind: "blob".to_owned(),
            oid: String::from_utf8_lossy(&blob.stdout).trim().to_owned(),
        };
        tree.insert(path.into(), entry);
    }
    let what = wanted(row).map_or_else(String::new, |w| described(&w));
    let message = format!("orch: {what}\n\nRequest {} of card {}", row.id, card.id);
    let tree = cx.git.write_tree(&tree)?;
    let commit = cx.git.commit_tree(&tree, &[&main], &message, None, None)?;
    // The work of the attempt that asked goes on, on top of the new files.
    let paths: Vec<_> = files.iter().map(|(path, _)| path.as_str()).collect();
    let on_top = |tree: &Value| match tree.as_str() {
        Some(tree) => cx.git.overlay(tree, &commit, &paths).map(Value::from),
        None => Ok(Value::Null),
    };
    let seed = match read::kv_get(conn, &key(&card, "resume_seed"))? {
        Some(mut seed) if seed.is_object() => {
            for part in ["start_tree", "tree"] {
                seed[part] = on_top(&seed[part])?;
            }
            Some(seed)
        }
        _ => None,
    };
    if !cx.git.update_ref_cas(MAIN_REF, &commit, Some(&main))? {
        return Ok(false);
    }
    finish(conn, row, &card, Some((&commit, seed)), now)?;
    Ok(true)
}

/// The card goes on. A crash before this, but after the commit, makes the change again, which
/// then changes no file.
fn finish(
    conn: &mut Connection,
    row: &PackageRequestRow,
    card: &Card,
    commit: Option<(&str, Option<Value>)>,
    now: f64,
) -> Result<()> {
    let handoff = read::kv_get(conn, &key(card, "handoff"))?
        .filter(Value::is_object)
        .zip(wanted(row))
        .map(|(mut handoff, asked)| {
            let how = if asked.ecosystem == Ecosystem::System {
                "approved, and installed on this machine by the person"
            } else if asked.change == PackageChange::Remove {
                "done, the project no longer has it"
            } else {
                "done, the project has it now"
            };
            handoff["package_request"] = json!(format!("{}: {how}", described(&asked)));
            handoff
        });
    orch_store::write(conn, |tx| {
        let sha = commit.as_ref().map(|(sha, _)| *sha);
        kv_set(tx, &done_key(&row.id), &json!({"commit": sha}), now)?;
        if let Some((_, Some(seed))) = &commit {
            kv_set(tx, &key(card, "resume_seed"), seed, now)?;
        }
        if let Some(handoff) = &handoff {
            kv_set(tx, &key(card, "handoff"), handoff, now)?;
        }
        state(tx, card, "ready", now)
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::time::{Duration, Instant};

    use orch_store::work::NewAttempt;

    use super::*;
    use crate::manager::previews::tests::{blueprint, shows};
    use crate::manager::resident::tests::{StepClock, Test, card, commit_main, registered};
    use crate::manager::runtime;
    use crate::phase0::blueprint::save_blueprint;

    /// A goal with a card whose worker, A00001, is blocked.
    struct Room {
        _dir: tempfile::TempDir,
        paths: StatePaths,
        python: PathBuf,
        db: Connection,
        git: Arc<Canonical>,
        clock: StepClock,
        packages: Packages,
    }

    fn pandas() -> MissingDependency {
        MissingDependency {
            ecosystem: Ecosystem::Pypi,
            name: "pandas".to_owned(),
            version_spec: Some(">=2".to_owned()),
            change: PackageChange::Add,
            reason: "read_csv".to_owned(),
        }
    }

    impl Room {
        fn new(python: &Path) -> Test<Self> {
            let dir = tempfile::tempdir()?;
            let paths = registered(dir.path())?;
            let mut db = orch_store::open(paths.db())?;
            let git = Arc::new(runtime::registered(&paths, &db, "R1")?);
            commit_main(&git, "requirements.txt", "attrs\n")?;
            card(&mut db, "C00002", "running", 2.0)?;
            orch_store::write(&mut db, |tx| {
                tx.execute_batch(
                    "UPDATE goals SET state = 'active', phase = 'running' WHERE id = 'G1';",
                )?;
                Ok(())
            })?;
            Ok(Self {
                _dir: dir,
                paths,
                python: python.to_owned(),
                db,
                git,
                clock: StepClock(Cell::new(10.0)),
                packages: Packages::default(),
            })
        }

        fn card(&self) -> Test<Card> {
            Ok(card_from_row(
                &read::get_card(&self.db, "C00002")?.ok_or("card")?,
            )?)
        }

        /// A new attempt of the card ends blocked and asks for `asked`.
        fn ask(&mut self, asked: &MissingDependency) -> Test<bool> {
            let c = self.card()?;
            let main = self.git.rev_parse(MAIN_REF)?;
            let tree = self.git.tree_of(&main)?;
            let last = read::list_attempts_for_card(&self.db, &c.id)?.len();
            let id = format!("A{:05}", last + 1);
            Ok(orch_store::write(&mut self.db, |tx| {
                work::insert_attempt(
                    tx,
                    &NewAttempt {
                        id: &id,
                        card_id: &c.id,
                        lineage_id: &c.lineage_id,
                        role: "R1",
                        offering_id: "o",
                        host_id: "local",
                        base_sha: &main,
                        start_tree: &tree,
                        started_at: 9.0,
                        pgid: None,
                    },
                )?;
                request(tx, &c, &id, asked, 9.0)
            })?)
        }

        fn rows(&self) -> Test<Vec<PackageRequestRow>> {
            Ok(v4::list_package_requests(&self.db, None, None)?)
        }

        fn tick(&mut self) -> Test<bool> {
            let collected = self.packages.collect(&mut self.db, &self.clock)?;
            let cx = Context {
                git: &self.git,
                paths: &self.paths,
                repo: "R1",
                python: &self.python,
                clock: &self.clock,
                undoing: false,
            };
            Ok(self.packages.advance(&mut self.db, &cx)? || collected)
        }

        fn state(&self) -> Test<String> {
            Ok(read::get_card(&self.db, "C00002")?.ok_or("card")?.state)
        }

        fn main_file(&self, name: &str) -> Test<Option<String>> {
            let tree = self.git.ls_tree(MAIN_REF)?;
            let Some(entry) = tree.get(&OsString::from(name)) else {
                return Ok(None);
            };
            Ok(Some(self.git.blob_text(&entry.oid, 1000)?.text))
        }
    }

    #[test]
    fn a_refused_change_lets_the_card_go_on_without_it_once() -> Test {
        let mut room = Room::new(Path::new("/nowhere"))?;
        assert!(room.ask(&pandas())?);
        assert_eq!(room.state()?, WAITING);
        let (pending, installed) = shown(&room.db)?;
        assert_eq!((pending.len(), installed.len()), (1, 0));
        assert_eq!(pending[0].request.request_id, "D1");
        assert_eq!(pending[0].spec, "pandas>=2");
        // The person has to decide: a goal that is not on Auto.
        assert!(!room.tick()?);

        assert_eq!(decide(&mut room.db, "D2", false, 11.0)?, Decided::NotFound);
        assert_eq!(decide(&mut room.db, "D1", false, 11.0)?, Decided::Done);
        assert_eq!(decide(&mut room.db, "D1", true, 12.0)?, Decided::Stale);
        assert_eq!(room.state()?, "ready");
        assert!(shown(&room.db)?.0.is_empty());
        let hint = crate::hold_actions::pending_hint(&room.db, "C00002")?;
        assert_eq!(
            hint.as_deref(),
            Some("Do the work without this package change: add pandas>=2 (pypi).")
        );

        // The same again, with other versions too, is for the person.
        let newer = MissingDependency {
            version_spec: Some(">=3".to_owned()),
            ..pandas()
        };
        assert!(!room.ask(&pandas())? && !room.ask(&newer)?);
        assert_eq!(room.rows()?.len(), 1);
        Ok(())
    }

    #[test]
    fn an_approved_change_is_committed_and_the_work_goes_on_on_top_of_it() -> Test {
        let mut room = Room::new(Path::new("/nowhere"))?;
        assert!(room.ask(&pandas())?);
        assert_eq!(decide(&mut room.db, "D1", true, 11.0)?, Decided::Done);
        assert_eq!(room.state()?, WAITING);
        // What the attempt left: its own file, and its own idea of the requirements.
        let main = room.git.rev_parse(MAIN_REF)?;
        let start = room.git.tree_of(&main)?;
        commit_main(&room.git, "work.py", "x = 1\n")?;
        let left = room.git.tree_of(MAIN_REF)?;
        room.git.set_ref(MAIN_REF, &main)?;
        orch_store::write(&mut room.db, |tx| {
            let seed = json!({"attempt": "A1", "start_tree": start, "tree": left});
            kv_set(tx, "card:C00002:resume_seed", &seed, 11.0)?;
            kv_set(tx, "card:C00002:handoff", &json!({"attempt": 1}), 11.0)
        })?;
        room.packages.ready = Some(Ready {
            row: room.rows()?.remove(0),
            from: main.clone(),
            files: vec![(
                "requirements.txt".to_owned(),
                b"attrs\npandas>=2\n".to_vec(),
            )],
        });

        // Nothing moves main while a merge is on its way there.
        orch_store::write(&mut room.db, |tx| {
            tx.execute_batch(
                "INSERT INTO merges (id, repo_id, card_id, status, enqueued_at, updated_at)
                    VALUES ('M1', 'R1', 'C00001', 'committing', 2, 2);",
            )?;
            Ok(())
        })?;
        assert!(!room.tick()?);
        assert_eq!(room.git.rev_parse(MAIN_REF)?, main);
        orch_store::write(&mut room.db, |tx| {
            tx.execute("DELETE FROM merges", [])?;
            Ok(())
        })?;
        assert!(room.tick()?);

        assert_eq!(room.state()?, "ready");
        let new = room.git.rev_parse(MAIN_REF)?;
        assert_eq!(room.git.rev_parse(&format!("{new}^"))?, main);
        assert_eq!(
            room.main_file("requirements.txt")?.as_deref(),
            Some("attrs\npandas>=2\n")
        );
        let kept = |name: &str| read::kv_get(&room.db, name);
        assert_eq!(kept("package:D1")?.ok_or("done")?["commit"], json!(new));
        let seed = kept("card:C00002:resume_seed")?.ok_or("seed")?;
        assert_eq!(seed["start_tree"], json!(room.git.tree_of(&new)?));
        let tree = room.git.ls_tree(seed["tree"].as_str().ok_or("tree")?)?;
        let names: Vec<_> = tree.keys().filter_map(|n| n.to_str()).collect();
        assert_eq!(names, ["requirements.txt", "work.py"]);
        assert_eq!(
            kept("card:C00002:handoff")?.ok_or("handoff")?["package_request"],
            "add pandas>=2 (pypi): done, the project has it now"
        );

        // A worker that still misses it is not sent around in a circle.
        assert!(!room.ask(&pandas())?);
        Ok(())
    }

    #[test]
    fn auto_takes_packages_of_the_design_from_the_public_registry_alone() -> Test {
        let mut room = Room::new(Path::new("/nowhere"))?;
        orch_store::write(&mut room.db, |tx| {
            tx.execute_batch(
                "UPDATE goals SET approval_mode = 'auto' WHERE id = 'G1';
                 INSERT INTO phase0_sessions (goal_id, folder_json, updated_at)
                    VALUES ('G1', '{}', 1);",
            )?;
            Ok(())
        })?;
        let mut bp = blueprint(vec![shows()])?;
        let suite = Stack::Vitest.full_test();
        bp.contracts
            .verification
            .checks
            .push(orch_contract::Check::JUnitCheck(
                orch_contract::JUnitCheck {
                    check_id: crate::stacks::FULL_CHECK.to_owned(),
                    runner: suite.runner,
                    argv: suite.argv,
                    expect: orch_contract::JunitExpect {
                        tests_min: 1,
                        failed: 0,
                        skipped: 0,
                    },
                    scope: orch_contract::CheckScope::Full,
                },
            ));
        save_blueprint(&mut room.db, &bp).map_err(|e| format!("{e:?}"))?;
        let npm = |name: &str| MissingDependency {
            ecosystem: Ecosystem::Npm,
            name: name.to_owned(),
            ..pandas()
        };
        let system = MissingDependency {
            ecosystem: Ecosystem::System,
            ..pandas()
        };
        for asked in [npm("react"), pandas(), system] {
            assert!(room.ask(&asked)?);
        }
        let cx = |room: &Room, at: usize| -> Test<bool> {
            let cx = Context {
                git: &room.git,
                paths: &room.paths,
                repo: "R1",
                python: &room.python,
                clock: &room.clock,
                undoing: false,
            };
            Ok(allowed(&room.db, &cx, &room.rows()?[at])?)
        };
        // The design is a web page: npm, but not Python and never the machine itself.
        assert_eq!(
            [cx(&room, 0)?, cx(&room, 1)?, cx(&room, 2)?],
            [true, false, false]
        );
        commit_main(
            &room.git,
            ".npmrc",
            "registry=https://packages.example.com/\n",
        )?;
        assert!(!cx(&room, 0)?, "another registry");
        commit_main(&room.git, ".npmrc", "save-exact=true\n")?;
        assert!(cx(&room, 0)?);
        orch_store::write(&mut room.db, |tx| {
            tx.execute("UPDATE goals SET approval_mode = 'review_important'", [])?;
            Ok(())
        })?;
        assert!(!cx(&room, 0)?);
        Ok(())
    }

    #[test]
    fn a_change_that_cannot_be_made_holds_the_card_and_says_why() -> Test {
        let Some(python) = crate::manager::local::test_python::python() else {
            return Ok(());
        };
        let mut room = Room::new(&python)?;
        let react = MissingDependency {
            ecosystem: Ecosystem::Npm,
            name: "react".to_owned(),
            ..pandas()
        };
        assert!(room.ask(&react)?);
        decide(&mut room.db, "D1", true, 11.0)?;
        assert!(room.tick()?);
        assert!(room.packages.busy());
        let end = Instant::now() + Duration::from_secs(60);
        while room.packages.busy() && Instant::now() < end {
            room.tick()?;
            std::thread::sleep(Duration::from_millis(5));
        }
        let hold = read::card_hold(&room.db, "C00002")?.ok_or("hold")?;
        assert_eq!(hold.kind.as_deref(), Some("blocked"));
        let log = hold.facts.ok_or("facts")?["install_log"][0].clone();
        assert!(log.as_str().ok_or("log")?.contains("no known npm"));
        assert!(!room.rows()?[0].decided_by.is_none());

        // The approval stays: the next time it asks, the manager tries again.
        assert!(room.ask(&react)?);
        assert_eq!((room.state()?.as_str(), room.rows()?.len()), (WAITING, 1));

        // A package of the machine is the person's to install.
        orch_store::write(&mut room.db, |tx| {
            tx.execute("DELETE FROM package_requests", [])?;
            Ok(())
        })?;
        let system = MissingDependency {
            ecosystem: Ecosystem::System,
            ..pandas()
        };
        assert!(room.ask(&system)?);
        decide(&mut room.db, "D1", true, 12.0)?;
        assert!(room.tick()?);
        assert_eq!(room.state()?, "ready");
        Ok(())
    }
}
