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
    ApprovalMode, ConfirmInfo, DisplayText, Ecosystem, MessageKey, OneWayFlag, OneWayKind,
    PackageChange, PackageRequest, SystemPackage, TextOrigin,
};
use orch_store::v4::{self, PackageRequestRow};
use orch_store::write::kv_set;
use orch_store::{Connection, StoreError, Transaction, read, work};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::codec::card_from_row;
use super::engine::{Error, LOCK, Result, key, state};
use super::envcache::{Cache, Failure, INSTALL_TIMEOUT, Recipe, Written, requirement_names};
use super::finish::said;
use super::holds::hold;
use super::integrity;
use super::ports::Clock;
use super::seed::WAITED;
use super::system::{self, Machine, Seen};
use super::worker_status::{MISSING_DEPENDENCY, MissingDependency};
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

/// Set once the project has the approved change: `{"commit", "files"}`, the commit null when
/// none was needed.
fn done_key(id: &str) -> String {
    format!("package:{id}")
}

/// How the last yes to a package of the machine failed in a goal: [`system::Failure`].
fn failed_key(row: &PackageRequestRow, asked: &MissingDependency) -> String {
    format!("package_failed:{}:{}", row.goal_id, described(asked))
}

/// The command that the last yes to a package of the machine let orch run in a goal, null when
/// the yes said that the person did it.
fn agreed_key(row: &PackageRequestRow, asked: &MissingDependency) -> String {
    format!("package_agreed:{}:{}", row.goal_id, described(asked))
}

/// Remember what a yes to `row` means on `machine`.
pub(super) fn agree(
    tx: &Transaction<'_>,
    row: &PackageRequestRow,
    machine: &Machine,
    now: f64,
) -> std::result::Result<(), StoreError> {
    let Some(asked) = wanted(row).filter(|w| w.ecosystem == Ecosystem::System) else {
        return Ok(());
    };
    let plan = machine.plan(&asked);
    let command = plan.by_hand.is_none().then_some(plan.argv);
    kv_set(tx, &agreed_key(row, &asked), &json!(command), now)
}

/// Whether a yes in the goal of `row` covers what orch would do for it now. One from before orch
/// installed packages of the machine, or that said "I did it", lets it run nothing.
fn agreed(
    conn: &Connection,
    row: &PackageRequestRow,
    machine: &Machine,
) -> std::result::Result<bool, StoreError> {
    let Some(asked) = wanted(row).filter(|w| w.ecosystem == Ecosystem::System) else {
        return Ok(true);
    };
    let plan = machine.plan(&asked);
    let command = read::kv_get(conn, &agreed_key(row, &asked))?;
    Ok(plan.by_hand.is_some() || command == Some(json!(plan.argv)))
}

fn failed(
    conn: &Connection,
    row: &PackageRequestRow,
) -> std::result::Result<Option<system::Failure>, StoreError> {
    let Some(asked) = wanted(row) else {
        return Ok(None);
    };
    let kept = read::kv_get(conn, &failed_key(row, &asked))?;
    Ok(kept.and_then(|v| serde_json::from_value(v).ok()))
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
/// change. `shown` is what the row told the person about a package of the machine.
pub(crate) fn decide(
    conn: &mut Connection,
    id: &str,
    approve: bool,
    shown: Option<&SystemPackage>,
    now: f64,
) -> std::result::Result<Decided, StoreError> {
    decide_on(conn, &Machine::default(), id, approve, shown, now)
}

/// [`decide`], where `machine` says what a yes to a package of the machine does.
fn decide_on(
    conn: &mut Connection,
    machine: &Machine,
    id: &str,
    approve: bool,
    shown: Option<&SystemPackage>,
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
        if approve && let Some(asked) = wanted(&row).filter(|w| w.ecosystem == Ecosystem::System) {
            // Homebrew can come or go after the row was drawn: "I did it" is no yes to a command
            // of orch, and the other way round.
            let means = on_machine(machine, &asked, None);
            if !shown.is_some_and(|s| s.command == means.command && s.by_hand == means.by_hand) {
                return Ok(Decided::Stale);
            }
        }
        let to = if approve { APPROVED } else { REJECTED };
        v4::decide_package_request(tx, id, to, HUMAN, now)?;
        if approve {
            agree(tx, &row, machine, now)?;
        }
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
    let seed = key(card, "resume_seed");
    if let Some(mut work) = read::kv_get(tx, &seed)?.filter(Value::is_object) {
        work[WAITED] = json!(true);
        kv_set(tx, &seed, &work, now)?;
    }
    state(tx, card, "ready", now)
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
    shown_on(conn, &Machine::default())
}

/// [`shown`], where `machine` says what a yes to a package of the machine does.
fn shown_on(
    conn: &Connection,
    machine: &Machine,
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
        let system = if open && asked.ecosystem == Ecosystem::System {
            Some(on_machine(machine, &asked, failed(conn, &row)?))
        } else {
            None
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
                reason: DisplayText::new(row.reason, TextOrigin::Worker),
                state: row.state,
                decided_by: row.decided_by,
                system,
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

/// What a yes to the package `asked` does on `machine`, and how the last one failed.
fn on_machine(
    machine: &Machine,
    asked: &MissingDependency,
    failed: Option<system::Failure>,
) -> SystemPackage {
    let plan = machine.plan(asked);
    let line = |key: MessageKey| said(key, []);
    let (failed, text) = failed.map(|f| (f.why, f.said)).unzip();
    SystemPackage {
        command: (!plan.argv.is_empty()).then(|| crate::pasted::join(&plan.argv)),
        by_hand: plan.by_hand.map(line),
        failed: failed.map(line),
        said: text
            .filter(|text| !text.is_empty())
            .map(|text| DisplayText::new(text, TextOrigin::Worker)),
    }
}

/// How the work on a request ended.
enum End {
    /// The files that say what the project needs now, from the commit they were changed in.
    Files(String, Written),
    /// The end of the log: the packages cannot be installed.
    Failed(Vec<String>),
    /// What became of a package of the machine.
    System(std::result::Result<Seen, system::Failure>),
}

struct Task {
    row: PackageRequestRow,
    cancel: Arc<AtomicBool>,
    /// Nothing when it was stopped.
    thread: JoinHandle<Option<End>>,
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
    pub(super) machine: Machine,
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
    fn run(self) -> Option<End> {
        let none = || Some(End::Failed(Vec::new()));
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
            .change(&self.asked, &folder, &stopped)
            .and_then(|(installer, files)| {
                let recipes = Recipe::all(&folder);
                match recipes.iter().find(|r| r.installer() == installer) {
                    Some(recipe) => local.install(recipe, &folder, &stopped).map(|_| files),
                    // The last package went, or the person wrote down what they installed.
                    None if files.is_empty() || self.asked.change == PackageChange::Remove => {
                        Ok(files)
                    }
                    None => Err(Failure {
                        log: vec![format!("{}: nothing to install from", installer.lock())],
                    }),
                }
            });
        if stopped() {
            return None;
        }
        Some(match result {
            Ok(files) => End::Files(self.from, files),
            Err(failure) => End::Failed(failure.log),
        })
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

    /// Take the result of a finished installation. One that was stopped is made again, unless
    /// nobody waits for it any more.
    pub(super) fn collect(&mut self, conn: &mut Connection, clock: &dyn Clock) -> Result<bool> {
        let Some(task) = self.task.take_if(|t| t.thread.is_finished()) else {
            if let Some(task) = &self.task
                && waiting(conn, &task.row)?.is_none()
            {
                self.cancel();
            }
            return Ok(false);
        };
        let result = task
            .thread
            .join()
            .map_err(|_| Error::Invalid("the package thread failed"))?;
        let now = clock.now();
        match (result, waiting(conn, &task.row)?) {
            (Some(End::Files(from, files)), _) => {
                self.ready = Some(Ready {
                    row: task.row,
                    from,
                    files,
                });
            }
            (Some(End::Failed(log)), Some(card)) => {
                let facts = json!({"package": task.row.id, "install_log": log});
                let why = format!("blocked: {MISSING_DEPENDENCY}");
                orch_store::write(conn, |tx| {
                    hold(tx, &card, HoldKind::Blocked, &why, None, Some(&facts), now)
                })?;
            }
            (Some(End::System(Ok(seen))), Some(card)) => {
                let how = match seen {
                    Seen::Here(version) => format!("done, this machine has version {version}"),
                    Seen::Gone => "done, this machine no longer has it".to_owned(),
                    Seen::Unknown => {
                        "the person said yes, the manager could not check the result".to_owned()
                    }
                };
                finish(conn, &task.row, &card, None, &[], &how, now)?;
            }
            (Some(End::System(Err(failure))), Some(_)) => {
                ask_again(conn, &task.row, system::Failure { at: now, ..failure })?;
            }
            _ => {}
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
            let since = failed(conn, row)?.map_or(f64::MIN, |f| f.at);
            let before = approved_before(&rows, row, since);
            let by = if before && agreed(conn, row, &self.machine)? {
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
            if waiting(conn, &row)?.is_none_or(|c| c.repo_id != cx.repo) {
                continue;
            }
            let Some(asked) = wanted(&row) else {
                continue;
            };
            if !agreed(conn, &row, &self.machine)? {
                orch_store::write(conn, |tx| v4::reopen_package_request(tx, &row.id, now))?;
                changed = true;
                continue;
            }
            let cancel = Arc::new(AtomicBool::new(false));
            let stop = Arc::clone(&cancel);
            let thread = std::thread::Builder::new().name("orch-packages".to_owned());
            let thread = if asked.ecosystem == Ecosystem::System {
                let job = system::Job {
                    machine: self.machine.clone(),
                    paths: cx.paths.clone(),
                    asked,
                    cancel: stop,
                    timeout: INSTALL_TIMEOUT,
                };
                thread.spawn(move || job.run().map(End::System))
            } else {
                let job = Job {
                    git: Arc::clone(cx.git),
                    paths: cx.paths.clone(),
                    python: cx.python.to_owned(),
                    from: cx.git.rev_parse(MAIN_REF)?,
                    asked,
                    cancel: stop,
                };
                thread.spawn(move || job.run())
            };
            let thread = thread.map_err(|_| Error::Invalid("cannot start the package thread"))?;
            self.task = Some(Task {
                row,
                cancel,
                thread,
            });
            return Ok(true);
        }
        Ok(changed)
    }
}

/// Put the request for a package of the machine to the person again, with why it is not there,
/// and those that their yes had approved with it.
fn ask_again(
    conn: &mut Connection,
    row: &PackageRequestRow,
    failure: system::Failure,
) -> Result<()> {
    let Some(asked) = wanted(row) else {
        return Ok(());
    };
    let kept = serde_json::to_value(&failure).map_err(|_| Error::Invalid("cannot keep why"))?;
    orch_store::write(conn, |tx| {
        for other in v4::list_package_requests(tx, Some(APPROVED), None)? {
            let same = other.goal_id == row.goal_id
                && wanted(&other).is_some_and(|w| described(&w) == described(&asked));
            if same && !done(tx, &other.id)? {
                v4::reopen_package_request(tx, &other.id, failure.at)?;
            }
        }
        kv_set(tx, &failed_key(row, &asked), &kept, failure.at)
    })?;
    Ok(())
}

/// Whether the person's last answer after `since` about the package of `row` in its goal
/// approved the same change, for another card. They are not asked again.
fn approved_before(rows: &[PackageRequestRow], row: &PackageRequestRow, since: f64) -> bool {
    let answers = rows.iter().filter(|r| {
        r.decided_by.as_deref() == Some(HUMAN)
            && r.updated_at > since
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
    let Ready { row, from, files } = ready;
    let Some(card) = waiting(conn, row)? else {
        // Skipped or stopped meanwhile. Nothing needs the package.
        return Ok(true);
    };
    let now = cx.clock.now();
    let how = if row.change == PackageChange::Remove.as_str() {
        "done, the project no longer has it"
    } else {
        "done, the project has it now"
    };
    if files.is_empty() {
        finish(conn, row, &card, None, &[], how, now)?;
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
    let message = format!("orch: {what}\n\nRequest {} of card {}", row.id, card.id);
    let tree = cx.git.write_tree(&tree)?;
    let commit = cx.git.commit_tree(&tree, &[&main], &message, None, None)?;
    // Known before it moves: everything stops on a `main` that nobody recorded.
    let mains = [Some(main.clone()), Some(commit.clone())];
    orch_store::write(conn, |tx| remember_main(tx, cx.repo, &mains, now))?;
    if !cx.git.update_ref_cas(MAIN_REF, &commit, Some(&main))? {
        return Ok(false);
    }
    let files: Vec<&str> = files.iter().map(|(path, _)| path.as_str()).collect();
    finish(conn, row, &card, Some(&commit), &files, how, now)?;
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

/// The card goes on, and its worker is told `how` the request ended. A crash before this, but
/// after the commit, makes the change again, which then changes no file.
fn finish(
    conn: &mut Connection,
    row: &PackageRequestRow,
    card: &Card,
    commit: Option<&str>,
    files: &[&str],
    how: &str,
    now: f64,
) -> Result<()> {
    let handoff = read::kv_get(conn, &key(card, "handoff"))?
        .filter(Value::is_object)
        .zip(wanted(row))
        .map(|(mut handoff, asked)| {
            handoff["package_request"] = json!(format!("{}: {how}", described(&asked)));
            handoff
        });
    orch_store::write(conn, |tx| {
        let done = json!({"commit": commit, "files": files});
        kv_set(tx, &done_key(&row.id), &done, now)?;
        if let Some(commit) = commit {
            remember_main(tx, &card.repo_id, &[Some(commit.to_owned())], now)?;
        }
        if let Some(handoff) = &handoff {
            kv_set(tx, &key(card, "handoff"), handoff, now)?;
        }
        go_on(tx, card, now)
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
    use crate::manager::previews::tests::{blueprint, shows};
    use crate::manager::resident::tests::{StepClock, Test, card, commit_main, registered};
    use crate::manager::runtime;
    use crate::manager::system::tests::{Fake, asked};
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
                files: files
                    .map(|(name, text)| ((*name).to_owned(), text.as_bytes().to_vec()))
                    .collect(),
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
        assert_eq!(
            decide(&mut room.db, "D2", false, None, 11.0)?,
            Decided::NotFound
        );
        assert_eq!(
            decide(&mut room.db, "D1", false, None, 11.0)?,
            Decided::Done
        );
        assert_eq!(
            decide(&mut room.db, "D1", true, None, 12.0)?,
            Decided::Stale
        );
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
        assert_eq!(decide(&mut room.db, "D1", true, None, 11.0)?, Decided::Done);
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
        decide(&mut room.db, "D1", true, None, 11.0)?;
        room.installed(0, &[("requirements.txt", "attrs\npandas>=2\n")])?;
        assert!(room.tick()?);
        let all = ["other.py", "requirements.txt", "two.py"];
        assert_eq!(names(room.next("C00002")?), all);

        // The package is there already: the other card asked for it too, or the manager
        // stopped right after the commit.
        decide(&mut room.db, "D2", true, None, 12.0)?;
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
        decide(&mut room.db, "D1", true, None, 11.0)?;
        assert!(room.tick()?);
        let answered = (APPROVED.to_owned(), Some("human".to_owned()));
        let open = (PENDING.to_owned(), None);
        assert_eq!(states(&room)?, [answered.clone(), answered, open.clone()]);

        // A refusal is about one card, and the last answer about a package counts.
        decide(&mut room.db, "D3", false, None, 12.0)?;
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
        decide(&mut room.db, "D1", true, None, 11.0)?;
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
        decide(&mut room.db, "D1", true, None, 11.0)?;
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

        Ok(())
    }

    /// The room on the machine of `fake`, with a card that waits for ffmpeg.
    fn on(fake: &Fake) -> Test<Room> {
        let mut room = Room::new(Path::new("/nowhere"))?;
        room.packages.machine = fake.machine.clone();
        orch_store::write(&mut room.db, |tx| {
            kv_set(tx, "card:C00002:handoff", &json!({"attempt": 1}), 9.0)
        })?;
        assert!(room.ask(&asked("ffmpeg", PackageChange::Add))?);
        Ok(room)
    }

    impl Room {
        /// The person says yes to `id` at `at`, and the work on it ends.
        fn yes(&mut self, id: &str, at: f64) -> Test {
            let machine = &self.packages.machine;
            let (pending, _) = shown_on(&self.db, machine)?;
            let row = pending.into_iter().find(|p| p.request.request_id == id);
            let shown = row.and_then(|p| p.request.system);
            assert_eq!(
                decide_on(&mut self.db, machine, id, true, shown.as_ref(), at)?,
                Decided::Done
            );
            self.clock.0.set(at + 1.0);
            self.finish()
        }

        fn finish(&mut self) -> Test {
            assert!(self.tick()?);
            let end = Instant::now() + Duration::from_secs(60);
            while self.packages.busy() && Instant::now() < end {
                self.tick()?;
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(())
        }

        /// What the row of the first request that waits says of the machine.
        fn asks(&self) -> Test<SystemPackage> {
            let (pending, _) = shown_on(&self.db, &self.packages.machine)?;
            let first = pending.into_iter().next().ok_or("nothing waits")?;
            Ok(first.request.system.ok_or("no command")?)
        }

        fn told(&self) -> Test<Value> {
            let handoff = read::kv_get(&self.db, "card:C00002:handoff")?;
            Ok(handoff.ok_or("handoff")?["package_request"].clone())
        }
    }

    #[test]
    fn a_yes_installs_a_package_of_the_machine_once_for_every_card_that_asks() -> Test {
        let fake = Fake::mac();
        let mut room = on(&fake)?;
        let asks = room.asks()?;
        let line = "brew install --formula homebrew/core/ffmpeg";
        assert_eq!(asks.command.as_deref(), Some(line));
        assert_eq!((asks.by_hand, asks.failed, asks.said), (None, None, None));
        // Nothing happens before the answer, in Auto either.
        orch_store::write(&mut room.db, |tx| {
            tx.execute("UPDATE goals SET approval_mode = 'auto'", [])?;
            Ok(())
        })?;
        assert!(!room.tick()? && fake.runs("") == 0);

        room.yes("D1", 11.0)?;
        assert_eq!((room.state()?.as_str(), fake.runs("install")), ("ready", 1));
        assert_eq!(
            room.told()?,
            "add ffmpeg (system): done, this machine has version 7.1"
        );
        assert_eq!(added(&room.db, Some("G1"), 0.0, 0.0)?, None, "no commit");

        card(&mut room.db, "C00003", "running", 3.0)?;
        assert!(room.ask_for("C00003", &asked("ffmpeg", PackageChange::Add))?);
        room.finish()?;
        assert_eq!(room.rows()?[1].state, APPROVED);
        assert_eq!(fake.runs("install"), 1, "it is there");
        assert_eq!(
            read::get_card(&room.db, "C00003")?.ok_or("card")?.state,
            "ready"
        );
        Ok(())
    }

    #[test]
    fn an_installation_that_failed_is_told_and_asked_again() -> Test {
        let fake = Fake::mac();
        fake.put("broken", "");
        let mut room = on(&fake)?;
        card(&mut room.db, "C00003", "running", 3.0)?;
        assert!(room.ask_for("C00003", &asked("ffmpeg", PackageChange::Add))?);
        room.yes("D1", 11.0)?;
        // Neither card is held, and no earlier yes counts for either any more.
        assert_eq!((room.state()?.as_str(), fake.runs("install")), (WAITING, 1));
        for row in room.rows()? {
            assert_eq!((row.state.as_str(), row.decided_by), (PENDING, None));
        }
        assert!(!room.tick()?);
        let asks = room.asks()?;
        let why = asks.failed.ok_or("no reason")?;
        assert_eq!(why.key, MessageKey::PackageFailedError);
        assert!(asks.said.ok_or("no words")?.text.contains("no route"));

        // A new yes serves both.
        std::fs::remove_file(fake.root.path().join("broken"))?;
        room.yes("D1", 20.0)?;
        assert_eq!((room.state()?.as_str(), fake.runs("install")), ("ready", 2));
        assert!(shown_on(&room.db, &fake.machine)?.0.is_empty());

        // The last one was a no.
        fake.put("broken", "");
        std::fs::remove_file(fake.root.path().join("has"))?;
        card(&mut room.db, "C00004", "running", 4.0)?;
        assert!(room.ask_for("C00004", &asked("ffmpeg", PackageChange::Add))?);
        room.clock.0.set(30.0);
        room.finish()?;
        assert_eq!(room.rows()?[2].state, PENDING);
        assert_eq!(
            decide(&mut room.db, "D3", false, None, 31.0)?,
            Decided::Done
        );
        assert!(!room.tick()?);
        assert_eq!(fake.runs("install"), 3);
        Ok(())
    }

    #[test]
    fn what_the_person_ran_is_looked_for_before_the_worker_hears_of_it() -> Test {
        let fake = Fake::mac();
        let mut room = on(&fake)?;
        let pinned = MissingDependency {
            version_spec: Some("8".to_owned()),
            ..asked("ffmpeg", PackageChange::Upgrade)
        };
        assert_eq!(
            decide(&mut room.db, "D1", false, None, 10.0)?,
            Decided::Done
        );
        assert!(room.ask(&pinned)?);
        let why = |asks: Option<orch_contract::MessageRef>| asks.map(|m| m.key);
        let asks = room.asks()?;
        assert_eq!(why(asks.by_hand), Some(MessageKey::PackageByHandVersion));
        room.yes("D2", 11.0)?;
        assert_eq!(room.state()?, WAITING);
        let asks = room.asks()?;
        assert_eq!(why(asks.failed), Some(MessageKey::PackageFailedNotFound));
        assert!(room.told()?.is_null());

        fake.put("has", "7.9");
        room.yes("D2", 20.0)?;
        // The version is the one it saw, not the one that was asked for.
        assert_eq!(
            room.told()?,
            "upgrade ffmpeg@8 (system): done, this machine has version 7.9"
        );
        assert_eq!(fake.runs("upgrade") + fake.runs("install"), 0);

        // Without a tool to ask, the word of the person is passed on as that.
        let bare = Fake::new("macos", false, &[]);
        let mut room = on(&bare)?;
        room.yes("D1", 11.0)?;
        assert_eq!(room.state()?, "ready");
        assert_eq!(
            room.told()?,
            "add ffmpeg (system): the person said yes, the manager could not check the result"
        );
        Ok(())
    }

    #[test]
    fn a_yes_to_what_the_machine_no_longer_needs_is_asked_again() -> Test {
        let (bare, fake) = (Fake::new("macos", false, &[]), Fake::mac());
        // Homebrew comes, or goes, between the row and the answer.
        for (before, after) in [(&bare, &fake), (&fake, &bare)] {
            let mut room = on(before)?;
            let shown = room.asks()?;
            room.packages.machine = after.machine.clone();
            let machine = &after.machine;
            for shown in [Some(&shown), None] {
                let said = decide_on(&mut room.db, machine, "D1", true, shown, 11.0)?;
                assert_eq!(said, Decided::Stale);
            }
            assert!(!room.tick()?);
            assert_eq!(room.rows()?[0].state, PENDING);
            assert_eq!(fake.runs(""), 0);
            assert_ne!(room.asks()?.by_hand, shown.by_hand);
        }
        Ok(())
    }

    #[test]
    fn a_yes_that_was_not_to_the_command_of_orch_lets_it_run_nothing() -> Test {
        // The one of a version whose orch left the installation to the person, done or not.
        for done in [false, true] {
            let fake = Fake::mac();
            let mut room = on(&fake)?;
            orch_store::write(&mut room.db, |tx| {
                v4::decide_package_request(tx, "D1", APPROVED, HUMAN, 10.0)?;
                if done {
                    kv_set(tx, &done_key("D1"), &json!({"commit": null}), 10.0)?;
                    tx.execute("UPDATE cards SET state = 'ready' WHERE id = 'C00002'", [])?;
                }
                Ok(())
            })?;
            card(&mut room.db, "C00003", "running", 3.0)?;
            assert!(room.ask_for("C00003", &asked("ffmpeg", PackageChange::Add))?);
            for _ in 0..3 {
                room.tick()?;
            }
            assert_eq!(fake.runs(""), 0);
            assert_eq!(room.rows()?[1].state, PENDING);
            assert_eq!(room.rows()?[0].state == APPROVED, done);
            room.yes("D2", 20.0)?;
            assert_eq!(fake.runs("install"), 1);
        }

        // "I did it", while there was no Homebrew.
        let bare = Fake::new("macos", false, &[]);
        let mut room = on(&bare)?;
        room.yes("D1", 11.0)?;
        assert_eq!(room.state()?, "ready");
        let fake = Fake::mac();
        room.packages.machine = fake.machine.clone();
        card(&mut room.db, "C00003", "running", 3.0)?;
        assert!(room.ask_for("C00003", &asked("ffmpeg", PackageChange::Add))?);
        assert!(!room.tick()?);
        assert_eq!(
            (room.rows()?[1].state.as_str(), fake.runs("")),
            (PENDING, 0)
        );
        Ok(())
    }

    #[test]
    fn a_stopped_goal_stops_the_installation_and_a_restart_makes_it_again() -> Test {
        let fake = Fake::mac();
        fake.put("slow", "");
        let mut room = on(&fake)?;
        let busy = |room: &mut Room, installs: usize| -> Test {
            let end = Instant::now() + Duration::from_secs(60);
            while fake.runs("install") < installs {
                assert!(Instant::now() < end);
                room.tick()?;
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(())
        };
        let shown = room.asks()?;
        decide_on(&mut room.db, &fake.machine, "D1", true, Some(&shown), 11.0)?;
        busy(&mut room, 1)?;
        // The manager ends in the middle, and the next one goes on with the same answer.
        room.packages = Packages::default();
        room.packages.machine = fake.machine.clone();
        assert!(!fake.has("has"));
        busy(&mut room, 2)?;

        orch_store::write(&mut room.db, |tx| {
            tx.execute("UPDATE goals SET state = 'cancelled' WHERE id = 'G1'", [])?;
            Ok(())
        })?;
        let end = Instant::now() + Duration::from_secs(30);
        while room.packages.busy() {
            assert!(Instant::now() < end, "it goes on for nobody");
            room.tick()?;
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!room.tick()? && !fake.has("has"));
        Ok(())
    }
}
