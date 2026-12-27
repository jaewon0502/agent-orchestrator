//! Packages a worker asks for in the middle of a goal (DESIGN.md §25.5, U40): the request, who
//! approves it, and the manager's own commit of the new dependency files.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use orch_contract::{
    ApprovalMode, ConfirmInfo, Ecosystem, OneWayFlag, OneWayKind, PackageChange, PackageRequest,
    TextOrigin,
};
use orch_store::v4::{self, PackageRequestRow};
use orch_store::write::kv_set;
use orch_store::{Connection, StoreError, Transaction, read, work};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::codec::card_from_row;
use super::engine::{Error, LOCK, Result, event, key, state};
use super::envcache::{Cache, Change, Failure, Recipe, requirement_names};
use super::holds::{hold, strike};
use super::integrity;
use super::ports::Clock;
use super::seed::WAITED;
use super::worker_status::{MISSING_DEPENDENCY, MissingDependency};
use crate::events::Level;
use crate::gitops::{Canonical, CanonicalError, FILE_MODE, LockError, Run, TreeEntry};
use crate::hold_actions::hint_kv_key;
use crate::mergeq::MAIN_REF;
use crate::model::{Card, CardState, HoldKind};
use crate::oneway::flag;
use crate::phase0::blueprint::load_blueprint;
use crate::phase0::seed::remember_main;
use crate::stacks::Stack;
use crate::state::StatePaths;

/// A card that asks for more goes to the person: its worker does not know what it needs.
const MAX_REQUESTS: usize = 5;
const PENDING: &str = "pending";
const APPROVED: &str = "approved";
const REJECTED: &str = "rejected";
const HUMAN: &str = "human";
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

/// Set once the project has the approved change: `{"commit", "files", "members"}`, the commit
/// null when none was needed. With `"no_place"`, the members of a workspace of which none was one
/// for it, the worker was told so instead.
fn done_key(id: &str) -> String {
    format!("package:{id}")
}

fn done(conn: &Connection, id: &str) -> std::result::Result<Option<Value>, StoreError> {
    Ok(read::kv_get(conn, &done_key(id))?.filter(|done| !done.is_null()))
}

/// Set while the last request of a card found no place.
fn no_place_key(card: &Card) -> String {
    key(card, "no_place")
}

fn without_place(done: &Value) -> bool {
    done["no_place"].is_array()
}

/// The packages of the design of a goal that found no place when it was prepared, as
/// `{"left_out": [MissingDependency]}`, and where the others went: `{"added": [..]}`.
pub(super) fn design_key(goal: &str) -> String {
    format!("goal:{goal}:design_packages")
}

/// Whether the person agreed to the package of `row` with the design, which had no place for it
/// then.
fn agreed_with_the_design(
    conn: &Connection,
    row: &PackageRequestRow,
) -> std::result::Result<bool, StoreError> {
    let kept = read::kv_get(conn, &design_key(&row.goal_id))?.unwrap_or_default();
    let left_out = kept["left_out"].as_array().into_iter().flatten();
    let same = |left: MissingDependency| {
        left.ecosystem.as_str() == row.ecosystem
            && left.name.eq_ignore_ascii_case(&row.name)
            && left.version_spec == row.version_spec
            && left.change.as_str() == row.change
    };
    Ok(kept["by"] == HUMAN
        && left_out
            .filter_map(|left| serde_json::from_value(left.clone()).ok())
            .any(same))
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
    let mut placed = 0;
    for row in &before {
        placed += usize::from(!done(tx, &row.id)?.is_some_and(|d| without_place(&d)));
    }
    if let Some(same) = same {
        // A stop or a failed installation can come between the approval and the package, and
        // another card can have made a place for it.
        match done(tx, &same.id)? {
            None if same.state == APPROVED => {}
            Some(done) if without_place(&done) => {
                kv_set(tx, &done_key(&same.id), &Value::Null, now)?;
            }
            _ => return Ok(false),
        }
    } else if placed >= MAX_REQUESTS {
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
        v4::decide_package_request(tx, id, to, HUMAN, now)?;
        if !approve && let Some(card) = waiting(tx, &row)? {
            let what = wanted(&row).map_or_else(String::new, |w| described(&w));
            let text = format!("Do the work without this package change: {what}.");
            kv_set(
                tx,
                &hint_kv_key(&card.id),
                &json!({"text": text, "at": now}),
                now,
            )?;
            go_on(tx, &card, now)?;
        }
        Ok(Decided::Done)
    })
}

/// Let a card that waited start again from the work of the attempt that asked, whatever `main`
/// is by then ([`super::seed::tree`]).
fn go_on(tx: &Transaction<'_>, card: &Card, now: f64) -> std::result::Result<(), StoreError> {
    keep_work(tx, card, now)?;
    state(tx, card, "ready", now)
}

fn keep_work(tx: &Transaction<'_>, card: &Card, now: f64) -> std::result::Result<(), StoreError> {
    let seed = key(card, "resume_seed");
    if let Some(mut work) = read::kv_get(tx, &seed)?.filter(Value::is_object) {
        work[WAITED] = json!(true);
        kv_set(tx, &seed, &work, now)?;
    }
    Ok(())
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
            && done(conn, &row.id)?.is_some_and(|d| !without_place(&d))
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
    thread: JoinHandle<Option<std::result::Result<Change, Vec<String>>>>,
}

/// A finished change that is not on `main` yet, or the finding that `from` has no place for it.
struct Ready {
    row: PackageRequestRow,
    from: String,
    change: Change,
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
    /// The files that the card works on.
    within: Vec<String>,
    cancel: Arc<AtomicBool>,
}

impl Job {
    /// Change the dependency files in a copy of the project, and install what they say now.
    fn run(&self) -> Option<std::result::Result<Change, Vec<String>>> {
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
        let Ok(local) = super::runtime::runner(&self.paths, &self.python, None, Vec::new()) else {
            return none();
        };
        let stopped = || self.cancel.load(Ordering::Relaxed) || local.interrupted();
        Cache::of(&self.paths).forget_failures();
        let result = local
            .change(&self.asked, &folder, &self.within, &stopped)
            .and_then(|change| {
                let Change::Made {
                    installer, files, ..
                } = &change
                else {
                    return Ok(change);
                };
                let recipes = Recipe::all(&folder);
                match recipes.iter().find(|r| r.installer() == *installer) {
                    Some(recipe) => local.install(recipe, &folder, &stopped).map(|_| change),
                    // The last package went, or the person wrote down what they installed.
                    None if files.is_empty() || self.asked.change == PackageChange::Remove => {
                        Ok(change)
                    }
                    None => Err(Failure {
                        log: vec![format!("{}: nothing to install from", installer.lock())],
                    }),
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
            Some(Ok(change)) => {
                self.ready = Some(Ready {
                    row: task.row,
                    from: task.from,
                    change,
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
        let rows = v4::list_package_requests(conn, None, None)?;
        for row in rows.iter().filter(|r| r.state == PENDING) {
            if waiting(conn, row)?.is_none_or(|c| c.repo_id != cx.repo) {
                continue;
            }
            let by = if approved_before(&rows, row) || agreed_with_the_design(conn, row)? {
                HUMAN
            } else if self.asked.contains(&row.id) {
                continue;
            } else if allowed(conn, cx, row)? {
                AUTO_RULE
            } else {
                self.asked.insert(row.id.clone());
                continue;
            };
            orch_store::write(conn, |tx| {
                v4::decide_package_request(tx, &row.id, APPROVED, by, now)
            })?;
            changed = true;
        }
        for row in v4::list_package_requests(conn, Some(APPROVED), None)? {
            let Some(card) = waiting(conn, &row)?.filter(|c| c.repo_id == cx.repo) else {
                continue;
            };
            // The card waits for a later one.
            if done(conn, &row.id)?.is_some() {
                continue;
            }
            let Some(asked) = wanted(&row) else {
                continue;
            };
            if asked.ecosystem == Ecosystem::System {
                // The person installs it: the manager is no administrator of the machine.
                finish(conn, &row, &card, None, &[], &[], now)?;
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
                within: card.spec.owns_paths,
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

/// Whether the person's last answer about the package of `row` in its goal approved the same
/// change, for another card. They are not asked again.
fn approved_before(rows: &[PackageRequestRow], row: &PackageRequestRow) -> bool {
    let answers = rows.iter().filter(|r| {
        r.decided_by.as_deref() == Some(HUMAN)
            && r.goal_id == row.goal_id
            && r.ecosystem == row.ecosystem
            && r.name.eq_ignore_ascii_case(&row.name)
    });
    answers
        .max_by(|a, b| a.updated_at.total_cmp(&b.updated_at))
        .is_some_and(|last| {
            last.state == APPROVED
                && last.change == row.change
                && last.version_spec == row.version_spec
        })
}

/// Whether Auto takes the request without asking (§25.5 step 3): a package of the design's
/// languages, from the public registry the tools use by themselves. That step names a list of
/// refused packages too, which no setting holds yet: nothing is refused by its name.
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

/// Whether the project's own settings name another place to fetch packages from, in the files
/// that an installation reads. What cannot be read or told counts as one.
fn other_registry(git: &Canonical, ecosystem: Ecosystem) -> Result<bool> {
    let tree = git.ls_tree(MAIN_REF)?;
    let unread = Cell::new(false);
    let read = |name: &str| {
        let entry = tree.get(OsStr::new(name)).filter(|e| e.kind == "blob")?;
        let text = git.blob_text(&entry.oid, 1024 * 1024);
        unread.set(unread.get() || text.is_err());
        Some(text.ok()?.text)
    };
    let line = |name: &str, marks: &[&str]| {
        read(name).is_some_and(|text| {
            let mut lines = text.lines().map(str::trim_start);
            lines.any(|l| marks.iter().any(|m| l.starts_with(m)))
        })
    };
    let table = |name: &str, places: &[&str]| {
        read(name).is_some_and(|text| {
            text.parse()
                .map_or(true, |doc| places.iter().any(|p| names_place(&doc, p)))
        })
    };
    let other = match ecosystem {
        Ecosystem::Pypi => {
            let top = tree.keys().filter_map(|name| name.to_str());
            let files = requirement_names(top, &|name| read(name).map(String::into_bytes));
            files.is_none_or(|files| files.iter().any(|name| line(name, &PIP_PLACES)))
                || line("pip.conf", &["index-url", "extra-index-url", "find-links"])
                || table("pyproject.toml", &PYPROJECT_PLACES)
                || table("uv.toml", &UV_PLACES)
        }
        // A line for one scope begins with its name.
        Ecosystem::Npm => [".npmrc", "pnpm-workspace.yaml"]
            .iter()
            .any(|name| line(name, &["registr", "@"])),
        Ecosystem::Crates => [".cargo/config.toml", ".cargo/config"]
            .iter()
            .any(|name| table(name, &["source", "registry", "registries"])),
        _ => false,
    };
    Ok(other || unread.get())
}

/// Options of a requirements file. pip takes the beginning of a long name for all of it.
const PIP_PLACES: [&str; 6] = ["-i", "-f", "--index", "--extra", "--find", "--no-index"];
const UV_PLACES: [&str; 4] = ["index", "index-url", "extra-index-url", "find-links"];
const PYPROJECT_PLACES: [&str; 7] = [
    "tool.uv.index",
    "tool.uv.index-url",
    "tool.uv.extra-index-url",
    "tool.uv.find-links",
    "tool.uv.sources",
    "tool.poetry.source",
    "tool.pdm.source",
];

/// Whether `doc` has the entry `path`. A table of packages that all belong to the workspace of
/// the project names no place.
fn names_place(doc: &toml::Table, path: &str) -> bool {
    let mut keys = path.split('.');
    let first = keys.next().and_then(|key| doc.get(key));
    let Some(found) = keys.fold(first, |at, key| at?.get(key)) else {
        return false;
    };
    let own = |place: &toml::Value| place.get("workspace").is_some();
    !(path.ends_with(".sources")
        && found
            .as_table()
            .is_some_and(|packages| packages.values().all(own)))
}

/// Commit the changed files on `main` (§25.5 step 5). False when `main` is busy: try again.
fn settle(conn: &mut Connection, cx: &Context<'_>, ready: &Ready) -> Result<bool> {
    let Ready { row, from, change } = ready;
    let Some(card) = waiting(conn, row)? else {
        // Skipped or stopped meanwhile. Nothing needs the package.
        return Ok(true);
    };
    let now = cx.clock.now();
    let nothing = match change {
        Change::Made { files, .. } => files.is_empty(),
        Change::NoPlace(_) => true,
    };
    if nothing && cx.git.rev_parse(MAIN_REF)? != *from {
        // On another main by now, the next look can find something to do.
        return Ok(true);
    }
    let (files, members) = match change {
        Change::Made { files, members, .. } => (files, members),
        Change::NoPlace(members) => {
            tell_no_place(conn, row, &card, members, now)?;
            return Ok(true);
        }
    };
    if files.is_empty() {
        finish(conn, row, &card, None, &[], members, now)?;
        return Ok(true);
    }
    if cx.undoing || !work::get_committing(conn, Some(cx.repo))?.is_empty() {
        return Ok(false);
    }
    // As before a merge: a `main` that somebody else moved is for the person (§7.1).
    if !integrity::intact(conn, cx.git, cx.repo, now)? {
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
    let mut message = format!("orch: {what}\n\nRequest {} of card {}", row.id, card.id);
    if !members.is_empty() {
        message.push_str(&format!("\nIn {}", members.join(", ")));
    }
    let tree = cx.git.write_tree(&tree)?;
    let commit = cx.git.commit_tree(&tree, &[&main], &message, None, None)?;
    // Known before it moves: everything stops on a `main` that nobody recorded.
    let mains = [Some(main.clone()), Some(commit.clone())];
    orch_store::write(conn, |tx| remember_main(tx, cx.repo, &mains, now))?;
    if !cx.git.update_ref_cas(MAIN_REF, &commit, Some(&main))? {
        return Ok(false);
    }
    let files: Vec<&str> = files.iter().map(|(path, _)| path.as_str()).collect();
    finish(conn, row, &card, Some(&commit), &files, members, now)?;
    Ok(true)
}

/// The packages that were added to the project, for one goal or in a period, as one change
/// that is hard to undo (§25.5 U57). Another version of a package has no flag: the request does
/// not say whether it is a major one.
pub(crate) fn added(
    conn: &Connection,
    goal_id: Option<&str>,
    from: f64,
    to: f64,
) -> std::result::Result<Option<OneWayFlag>, StoreError> {
    let mut files = BTreeSet::new();
    let mut approvals = Vec::new();
    for row in v4::list_package_requests(conn, Some(APPROVED), None)? {
        let of = match goal_id {
            Some(goal) => row.goal_id == goal,
            None => (from..=to).contains(&row.updated_at),
        };
        if !of || row.change != PackageChange::Add.as_str() {
            continue;
        }
        let done = read::kv_get(conn, &done_key(&row.id))?.unwrap_or_default();
        if done["commit"].is_null() {
            continue;
        }
        let named = done["files"].as_array().into_iter().flatten();
        files.extend(named.filter_map(|f| f.as_str().map(str::to_owned)));
        let human = row.decided_by.as_deref() == Some(HUMAN);
        approvals.push(human.then_some(row.updated_at));
    }
    let paths = files.iter().map(String::as_str).collect();
    let mut flag = flag(OneWayKind::DependencyMajor, paths, &Default::default());
    // One that Auto took leaves the whole without a person's word.
    let last = approvals.iter().copied().collect::<Option<Vec<f64>>>();
    let last = last.and_then(|all| all.into_iter().reduce(f64::max));
    flag.approval = last.map(|at| ConfirmInfo {
        at,
        by: HUMAN.to_owned(),
    });
    Ok((!approvals.is_empty()).then_some(flag))
}

/// The card goes on. A crash before this, but after the commit, makes the change again, which
/// then changes no file.
fn finish(
    conn: &mut Connection,
    row: &PackageRequestRow,
    card: &Card,
    commit: Option<&str>,
    files: &[&str],
    members: &[String],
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
            let mut told = format!("{}: {how}", described(&asked));
            if !members.is_empty() {
                told.push_str(&format!(", in {}", members.join(", ")));
            }
            handoff["package_request"] = json!(told);
            handoff
        });
    orch_store::write(conn, |tx| {
        let done = json!({"commit": commit, "files": files, "members": members});
        kv_set(tx, &done_key(&row.id), &done, now)?;
        if let Some(commit) = commit {
            remember_main(tx, &card.repo_id, &[Some(commit.to_owned())], now)?;
        }
        if let Some(handoff) = &handoff {
            kv_set(tx, &key(card, "handoff"), handoff, now)?;
        }
        if read::kv_get(tx, &no_place_key(card))?.is_some() {
            kv_set(tx, &no_place_key(card), &Value::Null, now)?;
        }
        go_on(tx, card, now)
    })?;
    Ok(())
}

/// None of the `members` of the workspace on `main` is a place for the package. The card goes on
/// without it, and its worker is told. Nobody else can help: the person would only read the same.
/// From the second time in a row it counts as a failure of the card, so that it comes to an end.
fn tell_no_place(
    conn: &mut Connection,
    row: &PackageRequestRow,
    card: &Card,
    members: &[String],
    now: f64,
) -> Result<()> {
    let Some(asked) = wanted(row) else {
        return Ok(());
    };
    let what = described(&asked);
    let has = if asked.change == PackageChange::Upgrade {
        " and has it"
    } else {
        ""
    };
    let why = format!(
        "{what}: not done, no crate of the workspace on main is in the files of this card{has}"
    );
    let told = format!(
        "{why}. The crates there: {}. Asking again gives the same answer until main has such a \
         crate: one that this card makes is there only after its merge. Go on without the package.",
        members.join(", ")
    );
    let handoff_key = key(card, "handoff");
    let mut handoff = read::kv_get(conn, &handoff_key)?
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    handoff["package_request"] = json!(told);
    let again = no_place_key(card);
    let repeated = read::kv_get(conn, &again)?.is_some_and(|v| !v.is_null());
    let attempt = read::list_attempts_for_card(conn, &card.id)?.pop();
    let goal = read::CardFilter {
        goal_id: Some(&card.goal_id),
        ..Default::default()
    };
    let cards: Vec<Card> = (read::list_cards(conn, goal)?.iter())
        .filter_map(|c| card_from_row(c).ok())
        .collect();
    orch_store::write(conn, |tx| {
        let done = json!({"commit": null, "files": [], "no_place": members});
        kv_set(tx, &done_key(&row.id), &done, now)?;
        kv_set(tx, &handoff_key, &handoff, now)?;
        kv_set(tx, &again, &json!(true), now)?;
        event(
            tx,
            "card_state",
            Level::Warn,
            &[("card", &card.id), ("goal", &card.goal_id)],
            json!({"reason": &why, "members": members}),
            now,
        )?;
        if !repeated {
            return go_on(tx, card, now);
        }
        keep_work(tx, card, now)?;
        let attempt = attempt.as_ref().map(|a| a.id.as_str());
        strike(tx, card, &cards, &why, attempt, None, now)
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::fs;
    use std::time::{Duration, Instant};

    use orch_store::work::NewAttempt;

    use super::*;
    use crate::manager::envcache::{Installer, tests::workspace};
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

        /// A new attempt of the card ends blocked and asks for `asked`.
        fn ask(&mut self, asked: &MissingDependency) -> Test<bool> {
            self.ask_for("C00002", asked)
        }

        fn ask_for(&mut self, card: &str, asked: &MissingDependency) -> Test<bool> {
            let c = card_from_row(&read::get_card(&self.db, card)?.ok_or("card")?)?;
            let main = self.git.rev_parse(MAIN_REF)?;
            let tree = self.git.tree_of(&main)?;
            let last = read::list_attempts_for_card(&self.db, &c.id)?.len();
            let id = format!("A{}-{}", &card[1..], last + 1);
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

        /// Main with one more file, or with another text of it.
        fn add_to_main(&self, name: &str, text: &str) -> Test {
            let before = self.git.rev_parse(MAIN_REF)?;
            let folder = tempfile::tempdir()?;
            let file = folder.path().join(name);
            fs::create_dir_all(file.parent().ok_or("folder")?)?;
            fs::write(file, text)?;
            let added = self.git.collect_tree(folder.path(), &Default::default())?;
            let tree = self.git.overlay(&before, &added, &[name])?;
            let commit = self.git.commit_for_tree(&tree, Some(&before))?;
            Ok(self.git.set_ref(MAIN_REF, &commit)?)
        }

        /// The last attempt of `card`, on what main is now, left `files`.
        fn leave(&mut self, card: &str, files: &[(&str, &str)]) -> Test {
            let main = self.git.rev_parse(MAIN_REF)?;
            for (name, text) in files {
                self.add_to_main(name, text)?;
            }
            let left = self.git.tree_of(MAIN_REF)?;
            self.git.set_ref(MAIN_REF, &main)?;
            let start = self.git.tree_of(&main)?;
            let seed = json!({"attempt": "A1", "start_tree": start, "tree": left});
            orch_store::write(&mut self.db, |tx| {
                kv_set(tx, &format!("card:{card}:resume_seed"), &seed, 11.0)
            })?;
            Ok(())
        }

        /// The files the next attempt of `card` starts from. Nothing when it starts over.
        fn next(&self, card: &str) -> Test<Option<Vec<(String, String)>>> {
            let start = self.git.tree_of(MAIN_REF)?;
            let seed = read::kv_get(&self.db, &format!("card:{card}:resume_seed"))?;
            let seed = seed.ok_or("seed")?;
            let Some(tree) = crate::manager::seed::tree(&self.git, &seed, &start) else {
                return Ok(None);
            };
            let mut files = Vec::new();
            for (name, entry) in self.git.ls_tree(&tree)? {
                let name = name.into_string().map_err(|_| "a name")?;
                files.push((name, self.git.blob_text(&entry.oid, 1000)?.text));
            }
            Ok(Some(files))
        }

        /// The installation for the request `at` ended well and changed `files`.
        fn installed(&mut self, at: usize, files: &[(&str, &str)]) -> Test {
            let files = files.iter();
            self.packages.ready = Some(Ready {
                row: self.rows()?.remove(at),
                from: self.git.rev_parse(MAIN_REF)?,
                change: Change::Made {
                    installer: Installer::Pip,
                    members: Vec::new(),
                    files: files
                        .map(|(name, text)| ((*name).to_owned(), text.as_bytes().to_vec()))
                        .collect(),
                },
            });
            Ok(())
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

        room.leave("C00002", &[("work.py", "x = 1\n")])?;
        assert_eq!(decide(&mut room.db, "D2", false, 11.0)?, Decided::NotFound);
        assert_eq!(decide(&mut room.db, "D1", false, 11.0)?, Decided::Done);
        assert_eq!(decide(&mut room.db, "D1", true, 12.0)?, Decided::Stale);
        assert_eq!(room.state()?, "ready");
        room.add_to_main("other.py", "y = 1\n")?;
        assert_eq!(room.next("C00002")?.ok_or("the work")?.len(), 3);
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
        let main = room.git.rev_parse(MAIN_REF)?;
        // What the attempt left: its own file, and its own idea of the requirements.
        let left = [("work.py", "x = 1\n"), ("requirements.txt", "pandas\n")];
        room.leave("C00002", &left)?;
        orch_store::write(&mut room.db, |tx| {
            kv_set(tx, "card:C00002:handoff", &json!({"attempt": 1}), 11.0)
        })?;
        room.installed(0, &[("requirements.txt", "attrs\npandas>=2\n")])?;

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
        let file = |name: &str, text: &str| (name.to_owned(), text.to_owned());
        assert_eq!(
            room.next("C00002")?,
            Some(vec![
                file("requirements.txt", "attrs\npandas>=2\n"),
                file("work.py", "x = 1\n"),
            ])
        );
        assert_eq!(
            kept("card:C00002:handoff")?.ok_or("handoff")?["package_request"],
            "add pandas>=2 (pypi): done, the project has it now"
        );
        // The briefings name it with the changes that are hard to undo.
        let told = added(&room.db, Some("G1"), 0.0, 0.0)?.ok_or("no flag")?;
        assert_eq!(told.kind, OneWayKind::DependencyMajor);
        assert_eq!(told.paths, ["requirements.txt"]);
        assert_eq!(told.approval.ok_or("no approval")?.by, HUMAN);
        assert_eq!(added(&room.db, None, 0.0, 1.0)?, None, "before the period");
        assert_eq!(added(&room.db, Some("G2"), 0.0, 99.0)?, None);

        // A worker that still misses it is not sent around in a circle.
        assert!(!room.ask(&pandas())?);
        Ok(())
    }

    #[test]
    fn the_work_of_a_card_that_waited_goes_on_on_top_of_what_main_is_by_then() -> Test {
        let names = |files: Option<Vec<(String, String)>>| -> Vec<String> {
            let files = files.into_iter().flatten();
            files.map(|(name, _)| name).collect()
        };
        let mut room = Room::new(Path::new("/nowhere"))?;
        card(&mut room.db, "C00003", "running", 3.0)?;
        for (id, file) in [("C00002", "two.py"), ("C00003", "three.py")] {
            assert!(room.ask_for(id, &pandas())?);
            room.leave(id, &[(file, "x = 1\n")])?;
        }
        // Another card merged while the person thought about it.
        room.add_to_main("other.py", "y = 1\n")?;
        decide(&mut room.db, "D1", true, 11.0)?;
        room.installed(0, &[("requirements.txt", "attrs\npandas>=2\n")])?;
        assert!(room.tick()?);
        let all = ["other.py", "requirements.txt", "two.py"];
        assert_eq!(names(room.next("C00002")?), all);

        // The package is there already: the other card asked for it too, or the manager
        // stopped right after the commit.
        decide(&mut room.db, "D2", true, 12.0)?;
        room.installed(1, &[])?;
        assert!(room.tick()?);
        let all = ["other.py", "requirements.txt", "three.py"];
        assert_eq!(names(room.next("C00003")?), all);

        // Main goes on until the attempt starts. Only what does not fit is lost.
        room.add_to_main("later.py", "z = 1\n")?;
        assert_eq!(names(room.next("C00003")?).len(), 4);
        room.add_to_main("two.py", "x = 2\n")?;
        assert_eq!(room.next("C00002")?, None);
        assert_eq!(names(room.next("C00003")?).len(), 5);
        Ok(())
    }

    #[test]
    fn one_answer_of_the_person_serves_every_card_that_asks_for_the_same() -> Test {
        let mut room = Room::new(Path::new("/nowhere"))?;
        for id in ["C00003", "C00004", "C00005"] {
            card(&mut room.db, id, "running", 3.0)?;
        }
        let newer = MissingDependency {
            version_spec: Some(">=3".to_owned()),
            ..pandas()
        };
        for (id, asked) in [
            ("C00002", &pandas()),
            ("C00003", &pandas()),
            ("C00004", &newer),
        ] {
            assert!(room.ask_for(id, asked)?);
        }
        let states = |room: &Room| -> Test<Vec<(String, Option<String>)>> {
            let rows = room.rows()?.into_iter();
            Ok(rows.map(|r| (r.state, r.decided_by)).collect())
        };
        assert!(!room.tick()?);
        decide(&mut room.db, "D1", true, 11.0)?;
        assert!(room.tick()?);
        let answered = (APPROVED.to_owned(), Some("human".to_owned()));
        let open = (PENDING.to_owned(), None);
        assert_eq!(states(&room)?, [answered.clone(), answered, open.clone()]);

        // A refusal is about one card, and the last answer about a package counts.
        decide(&mut room.db, "D3", false, 12.0)?;
        assert!(room.ask_for("C00005", &pandas())?);
        room.tick()?;
        assert_eq!(states(&room)?[3], open);
        Ok(())
    }

    #[test]
    fn a_package_that_only_the_python_of_orch_can_have_is_left_to_the_person() -> Test {
        let Some(python) = crate::manager::local::test_python::python() else {
            return Ok(());
        };
        let mut room = Room::new(&python)?;
        commit_main(&room.git, "requirements.txt", "-e .\nattrs\n")?;
        let main = room.git.rev_parse(MAIN_REF)?;
        let run = |room: &mut Room| -> Test {
            assert!(room.tick()?);
            let end = Instant::now() + Duration::from_secs(60);
            while (room.packages.busy() || room.packages.ready.is_some()) && Instant::now() < end {
                room.tick()?;
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(())
        };
        assert!(room.ask(&pandas())?);
        decide(&mut room.db, "D1", true, 11.0)?;
        run(&mut room)?;
        let hold = read::card_hold(&room.db, "C00002")?.ok_or("hold")?;
        let log = hold.facts.ok_or("facts")?["install_log"][0].clone();
        assert!(log.as_str().ok_or("log")?.contains("pandas>=2"), "{log}");
        assert_eq!(room.git.rev_parse(MAIN_REF)?, main, "nothing is committed");

        // The person installed it there and wrote it down.
        commit_main(&room.git, "requirements.txt", "-e .\npandas>=2\nattrs\n")?;
        assert!(room.ask(&pandas())?);
        run(&mut room)?;
        assert_eq!(room.state()?, "ready");
        Ok(())
    }

    fn krate(name: &str, change: PackageChange) -> MissingDependency {
        MissingDependency {
            ecosystem: Ecosystem::Crates,
            name: name.to_owned(),
            version_spec: None,
            change,
            reason: String::new(),
        }
    }

    impl Room {
        /// The project is the workspace of [`workspace`], and the card owns `paths`.
        fn in_a_workspace(python: &Path, paths: &[&str]) -> Test<Self> {
            let mut room = Self::new(python)?;
            commit_main(&room.git, "README.md", "")?;
            for (name, text) in workspace() {
                room.add_to_main(name, text)?;
            }
            room.owns(paths)?;
            Ok(room)
        }

        fn owns(&mut self, paths: &[&str]) -> Test {
            let paths = json!(paths).to_string();
            orch_store::write(&mut self.db, |tx| {
                tx.execute(
                    "UPDATE cards SET spec = json_set(spec, '$.owns_paths', json(?1))",
                    [paths],
                )?;
                Ok(())
            })?;
            Ok(())
        }

        /// Main with one more member, `crates/<path>`, that has `packages`.
        fn add_member(&self, path: &str, packages: &str) -> Test {
            let name = path.replace('/', "-");
            let text = format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
                 [dependencies]\n{packages}"
            );
            self.add_to_main(&format!("crates/{path}/src/lib.rs"), "")?;
            self.add_to_main(&format!("crates/{path}/Cargo.toml"), &text)
        }

        fn strikes(&self) -> Test<usize> {
            Ok(work::open_strikes(&self.db, "L1")?.len())
        }

        fn told(&self) -> Test<String> {
            let handoff = read::kv_get(&self.db, "card:C00002:handoff")?.ok_or("no word")?;
            Ok(handoff["package_request"].to_string())
        }

        /// Ask for `asked`, let the person agree where they have to, and wait for the end.
        fn gets(&mut self, asked: &MissingDependency) -> Test<String> {
            assert!(self.ask(asked)?, "the card waits for the manager");
            let open = self.rows()?.into_iter().find(|r| r.state == PENDING);
            if let Some(row) = open {
                decide(&mut self.db, &row.id, true, 11.0)?;
            }
            let end = Instant::now() + Duration::from_secs(60);
            while self.state()? == WAITING && Instant::now() < end {
                self.tick()?;
                std::thread::sleep(Duration::from_millis(5));
            }
            self.state()
        }

        fn members_with(&self, name: &str) -> Test<Vec<&'static str>> {
            let mut found = Vec::new();
            for member in ["a", "b"] {
                let file = self.main_file(&format!("crates/{member}/Cargo.toml"))?;
                if file.is_some_and(|text| text.contains(name)) {
                    found.push(member);
                }
            }
            Ok(found)
        }
    }

    #[test]
    fn a_package_goes_into_the_members_of_a_workspace_that_the_card_works_in() -> Test {
        let Some(python) = crate::manager::local::test_python::python() else {
            return Ok(());
        };
        for (paths, members) in [
            (&["crates/a/src/**", "docs/a.md"][..], &["a"][..]),
            (&["crates/a/src/lib.rs", "crates/b/"], &["a", "b"]),
        ] {
            let mut room = Room::in_a_workspace(&python, paths)?;
            assert_eq!(room.gets(&krate("tiny", PackageChange::Add))?, "ready");
            assert_eq!(room.members_with("tiny")?, members);
            let lock = room.main_file("Cargo.lock")?.ok_or("no lock")?;
            assert!(lock.contains("tiny"), "{lock}");
            let done = read::kv_get(&room.db, "package:D1")?.ok_or("done")?;
            assert_eq!(done["members"], json!(members));
            // The next one is not kept from its turn by the one before it.
            assert_eq!(room.gets(&krate("small", PackageChange::Add))?, "ready");
            assert_eq!(room.members_with("small")?, members);
        }
        Ok(())
    }

    #[test]
    fn a_package_leaves_only_the_members_that_have_it() -> Test {
        let Some(python) = crate::manager::local::test_python::python() else {
            return Ok(());
        };
        let mut room = Room::in_a_workspace(&python, &["crates/**"])?;
        let has = "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
                   [dev-dependencies]\ntiny = \"1\"\n";
        room.add_to_main("crates/a/Cargo.toml", has)?;
        let other = room.main_file("crates/b/Cargo.toml")?;
        assert_eq!(room.gets(&krate("tiny", PackageChange::Remove))?, "ready");
        assert_eq!(room.members_with("tiny")?, [""; 0]);
        assert_eq!(room.main_file("crates/b/Cargo.toml")?, other);
        Ok(())
    }

    #[test]
    fn a_package_without_a_place_goes_back_to_the_worker_and_never_to_the_person() -> Test {
        let Some(python) = crate::manager::local::test_python::python() else {
            return Ok(());
        };
        let mut room = Room::in_a_workspace(&python, &["crates/new/**"])?;
        let tiny = krate("tiny", PackageChange::Add);
        let main = room.git.rev_parse(MAIN_REF)?;
        let strikes =
            |room: &Room| -> Test<usize> { Ok(work::open_strikes(&room.db, "L1")?.len()) };
        assert_eq!(room.gets(&tiny)?, "ready");
        assert_eq!(room.git.rev_parse(MAIN_REF)?, main);
        assert_eq!(strikes(&room)?, 0);
        let hint = read::kv_get(&room.db, "card:C00002:handoff")?.ok_or("no word")?;
        let hint = hint["package_request"].to_string();
        assert!(
            hint.contains("add tiny (crates)") && hint.contains("a, b"),
            "{hint}"
        );
        // It is no news that the project has it.
        assert!(shown(&room.db)?.1.is_empty());

        // The same again is a failure like any other, so that it comes to an end.
        assert_eq!(room.gets(&tiny)?, "ready");
        assert_eq!(strikes(&room)?, 1);
        assert!(read::card_hold(&room.db, "C00002")?.is_none_or(|h| h.kind.is_none()));

        // Another card has made the crate by now.
        let new = "[package]\nname = \"new\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
        room.add_to_main("crates/new/Cargo.toml", new)?;
        room.add_to_main("crates/new/src/lib.rs", "")?;
        assert_eq!(room.gets(&tiny)?, "ready");
        let file = room.main_file("crates/new/Cargo.toml")?.ok_or("no file")?;
        assert!(file.contains("tiny"), "{file}");
        assert_eq!(room.rows()?.len(), 1);

        // A worker that only ever asks is stopped by the count of failures.
        let mut room = Room::in_a_workspace(&python, &["crates/new/**"])?;
        let states: Vec<String> = (0..4).map(|_| room.gets(&tiny)).collect::<Test<_>>()?;
        assert_eq!(states, ["ready", "ready", "ready", "held"]);
        let hold = read::card_hold(&room.db, "C00002")?.ok_or("no hold")?;
        assert_eq!(hold.kind.as_deref(), Some("strikes"));
        Ok(())
    }

    /// `crates/a/child` is a member of its own below the member `crates/a`.
    #[test]
    fn a_change_for_a_member_leaves_the_one_around_it_alone() -> Test {
        let Some(python) = crate::manager::local::test_python::python() else {
            return Ok(());
        };
        for (paths, change, changed) in [
            ("crates/a/child/src/**", PackageChange::Add, &["child"][..]),
            ("crates/a/child/src/**", PackageChange::Remove, &["child"]),
            // What the pattern can mean below `crates/a` is the child's alone.
            ("crates/a*/child/src/**", PackageChange::Remove, &["child"]),
            (
                "crates/**/child/src/**",
                PackageChange::Remove,
                &["a", "child"],
            ),
            ("crates/a/**", PackageChange::Remove, &["a", "child"]),
        ] {
            let mut room = Room::in_a_workspace(&python, &[paths])?;
            room.add_to_main(
                "Cargo.toml",
                "[workspace]\nresolver = \"2\"\nmembers = [\"crates/a\", \"crates/a/child\", \"crates/b\"]\n",
            )?;
            let has = |package: &str| {
                if change == PackageChange::Add {
                    ""
                } else {
                    package
                }
                .to_owned()
            };
            room.add_member("a", &has("tiny = \"1\"\n"))?;
            room.add_member("a/child", &has("tiny = \"1\"\n"))?;
            let files = ["crates/a/Cargo.toml", "crates/a/child/Cargo.toml"];
            let before = [room.main_file(files[0])?, room.main_file(files[1])?];
            assert_eq!(room.gets(&krate("tiny", change))?, "ready", "{paths}");
            for (at, name) in ["a", "child"].into_iter().enumerate() {
                let same = room.main_file(files[at])? == before[at];
                assert_eq!(!same, changed.contains(&name), "{paths} {change:?} {name}");
            }
        }
        Ok(())
    }

    #[test]
    fn other_versions_of_a_package_are_for_a_member_that_has_it() -> Test {
        let Some(python) = crate::manager::local::test_python::python() else {
            return Ok(());
        };
        let upgrade = MissingDependency {
            version_spec: Some("1".to_owned()),
            ..krate("tiny", PackageChange::Upgrade)
        };
        let mut room = Room::in_a_workspace(&python, &["crates/b/**"])?;
        room.add_member("a", "tiny = \"1.2\"\n")?;
        let main = room.git.rev_parse(MAIN_REF)?;
        assert_eq!(room.gets(&upgrade)?, "ready");
        assert_eq!(room.git.rev_parse(MAIN_REF)?, main);
        assert!(room.told()?.contains("not done"), "{}", room.told()?);

        let mut room = Room::in_a_workspace(&python, &["crates/**"])?;
        room.add_member("a", "tiny = \"1.2\"\n")?;
        orch_store::write(&mut room.db, |tx| {
            kv_set(tx, "card:C00002:handoff", &json!({"attempt": 1}), 9.0)
        })?;
        assert_eq!(room.gets(&upgrade)?, "ready");
        assert_eq!(room.members_with("tiny = \"1\"")?, ["a"]);
        // Without versions it is about the lock file of the whole workspace.
        assert_eq!(room.gets(&krate("tiny", PackageChange::Upgrade))?, "ready");
        assert!(room.told()?.contains(": done"), "{}", room.told()?);
        Ok(())
    }

    /// The manager ended after main moved and before the card was told.
    #[test]
    fn a_removal_made_again_after_a_restart_is_done() -> Test {
        let Some(python) = crate::manager::local::test_python::python() else {
            return Ok(());
        };
        let mut room = Room::in_a_workspace(&python, &["crates/a/**"])?;
        room.add_member("a", "tiny = \"1\"\n")?;
        let tiny = krate("tiny", PackageChange::Remove);
        assert_eq!(room.gets(&tiny)?, "ready");
        for _ in 0..2 {
            orch_store::write(&mut room.db, |tx| {
                kv_set(tx, &done_key("D1"), &Value::Null, 12.0)?;
                kv_set(tx, "card:C00002:handoff", &json!({"attempt": 1}), 12.0)
            })?;
            assert_eq!(room.gets(&tiny)?, "ready");
            assert!(room.told()?.contains(": done"), "{}", room.told()?);
            assert_eq!(room.strikes()?, 0);
        }

        // Another change brings it back while the manager finds nothing to remove.
        orch_store::write(&mut room.db, |tx| {
            kv_set(tx, &done_key("D1"), &Value::Null, 13.0)
        })?;
        assert!(room.ask(&tiny)?);
        assert!(room.tick()? && room.packages.busy());
        room.add_member("a", "tiny = \"1\"\n")?;
        let main = Some(room.git.rev_parse(MAIN_REF)?);
        orch_store::write(&mut room.db, |tx| remember_main(tx, "R1", &[main], 13.0))?;
        let end = Instant::now() + Duration::from_secs(60);
        while room.state()? == WAITING && Instant::now() < end {
            room.tick()?;
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(room.members_with("tiny")?, [""; 0]);
        Ok(())
    }

    #[test]
    fn a_place_that_comes_up_meanwhile_is_taken_and_ends_the_count() -> Test {
        let Some(python) = crate::manager::local::test_python::python() else {
            return Ok(());
        };
        let mut room = Room::in_a_workspace(&python, &["crates/new/**"])?;
        let (tiny, small) = (
            krate("tiny", PackageChange::Add),
            krate("small", PackageChange::Add),
        );
        // The crate comes to main while the manager looks for a place on the main before it.
        assert!(room.ask(&tiny)?);
        decide(&mut room.db, "D1", true, 11.0)?;
        assert!(room.tick()? && room.packages.busy());
        room.add_member("new", "")?;
        let end = Instant::now() + Duration::from_secs(60);
        while room.state()? == WAITING && Instant::now() < end {
            room.tick()?;
            std::thread::sleep(Duration::from_millis(5));
        }
        let file = |room: &Room| room.main_file("crates/new/Cargo.toml");
        assert!(file(&room)?.is_some_and(|text| text.contains("tiny")));

        // One without a place, one that found it, and another without: none came in a row.
        room.owns(&["crates/other/**"])?;
        assert_eq!(room.gets(&small)?, "ready");
        room.owns(&["crates/new/**"])?;
        assert_eq!(room.gets(&small)?, "ready");
        assert!(file(&room)?.is_some_and(|text| text.contains("small")));
        room.owns(&["crates/other/**"])?;
        assert_eq!(room.gets(&krate("tiny", PackageChange::Remove))?, "ready");
        assert_eq!(room.strikes()?, 0);
        Ok(())
    }

    #[test]
    fn what_the_person_agreed_to_with_the_design_is_not_asked_again() -> Test {
        let Some(python) = crate::manager::local::test_python::python() else {
            return Ok(());
        };
        let mut room = Room::in_a_workspace(&python, &["crates/a/**"])?;
        let tiny = krate("tiny", PackageChange::Add);
        let other = MissingDependency {
            version_spec: Some("1".to_owned()),
            ..tiny.clone()
        };
        orch_store::write(&mut room.db, |tx| {
            let kept = json!({"added": [], "left_out": [&tiny], "by": HUMAN});
            kv_set(tx, &design_key("G1"), &kept, 9.0)
        })?;
        assert!(room.ask(&other)?);
        room.tick()?;
        assert_eq!(room.rows()?[0].state, PENDING, "not what they agreed to");
        decide(&mut room.db, "D1", false, 10.0)?;

        // A refusal of the package is the last word about it for this card.
        assert!(!room.ask(&tiny)?);
        orch_store::write(&mut room.db, |tx| {
            tx.execute("DELETE FROM package_requests", [])?;
            Ok(())
        })?;
        assert!(room.ask(&tiny)?);
        room.tick()?;
        let row = room.rows()?.remove(0);
        assert_eq!(row.state, APPROVED);
        assert_eq!(row.decided_by.as_deref(), Some(HUMAN));
        Ok(())
    }

    #[test]
    fn a_crate_that_is_not_there_still_waits_for_the_person() -> Test {
        let Some(python) = crate::manager::local::test_python::python() else {
            return Ok(());
        };
        let mut room = Room::in_a_workspace(&python, &["crates/a/**"])?;
        assert_eq!(room.gets(&krate("nowhere", PackageChange::Add))?, "held");
        let facts = read::card_hold(&room.db, "C00002")?.and_then(|h| h.facts);
        let log = facts.ok_or("no facts")?["install_log"].to_string();
        assert!(log.contains("`nowhere` could not be found"), "{log}");
        Ok(())
    }

    #[test]
    fn another_registry_is_looked_for_where_an_installation_reads() -> Test {
        use Ecosystem::{Crates, Npm, Pypi};
        let room = Room::new(Path::new("/nowhere"))?;
        let empty = room.git.rev_parse(MAIN_REF)?;
        let table = "[tool.uv]\nindex = [{ name = \"x\", url = \"https://x.example.com\" }]\n";
        let member = "[tool.uv.sources]\nown = { workspace = true }\n";
        let git = "[tool.uv.sources]\npandas = { git = \"https://x.example.com/p\" }\n";
        let url = "--extra-index-url https://x.example.com\n";
        for (ecosystem, files, other) in [
            (Pypi, vec![("requirements-dev.txt", url)], true),
            (
                Pypi,
                vec![("requirements-dev.txt", "ruff  # -i no\n")],
                false,
            ),
            (
                Pypi,
                vec![
                    ("requirements.txt", "-r requirements/base.txt\n"),
                    ("requirements/base.txt", url),
                ],
                true,
            ),
            // No installation reads this one.
            (Pypi, vec![("docs/requirements.txt", url)], false),
            // What is installed cannot be told.
            (Pypi, vec![("requirements.txt", "-e .\n")], true),
            (Pypi, vec![("pyproject.toml", table)], true),
            (Pypi, vec![("pyproject.toml", git)], true),
            (Pypi, vec![("pyproject.toml", member)], false),
            (Pypi, vec![("pyproject.toml", "not toml")], true),
            (Pypi, vec![("uv.toml", "index-url = \"https://x\"\n")], true),
            (Npm, vec![("pnpm-workspace.yaml", "registries:\n")], true),
            (Npm, vec![("requirements-dev.txt", url)], false),
            (
                Crates,
                vec![(
                    ".cargo/config.toml",
                    "source.crates-io.replace-with = \"x\"\n",
                )],
                true,
            ),
            (
                Crates,
                vec![(".cargo/config.toml", "[build]\njobs = 1\n")],
                false,
            ),
        ] {
            room.git.set_ref(MAIN_REF, &empty)?;
            for (name, text) in &files {
                room.add_to_main(name, text)?;
            }
            assert_eq!(other_registry(&room.git, ecosystem)?, other, "{files:?}");
        }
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
                    cwd: orch_contract::TOP_FOLDER.to_owned(),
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
        // The manager of another repository cannot tell: it reads other files.
        let elsewhere = Context {
            git: &room.git,
            paths: &room.paths,
            repo: "R2",
            python: &room.python,
            clock: &room.clock,
            undoing: false,
        };
        assert!(!room.packages.advance(&mut room.db, &elsewhere)?);
        assert_eq!(room.rows()?[0].state, PENDING);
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
