//! The engine behind the human socket (DESIGN.md §27.12; PORTING.md R3, decision 29 of the
//! S5b plan): what the [`super::server::HumanServer`] threads answer, and the inbox through
//! which actions reach the manager thread.
//!
//! The socket threads never write the database. They answer:
//!
//! - the `snapshot` query and `ux_subscribe` from the [`Board`], the event feed the manager
//!   thread publishes after each step (§27.6), with one screen lease at a time;
//! - `se4_decide` with `refused`: there is no approval broker before P1b;
//! - every other action by handing it to the manager thread ([`Inbox::Human`]) and waiting for
//!   its answer, at most [`HUMAN_WAIT`] ([`STOP_WAIT`] for a stop). The manager thread answers
//!   between steps and, while a check or a verifier runs on a helper thread, from inside that
//!   wait. An action not started in time is withdrawn and answered `busy`, so a retry cannot
//!   run it twice.
//!
//! A full stop does not wait for the manager thread to take effect: the socket thread first
//! leaves the stop-request file, which running workers and verifiers watch, then hands the
//! stop over so that the manager thread records it (§31 I3; the reference's
//! `_stop_off_main`). When the manager does not answer in time the stop is answered
//! `accepted`: requested and durable, not yet recorded.
//!
//! Before anything an action would do, its `request_id` is looked up (§27.5): the same
//! request sent again gets the answer it got, or the one its first copy still waits for, and
//! another request with that id is `bad_request` and does nothing. An answer is given out
//! only once the feed shows what it did. While a screen is subscribed and nothing else is
//! sent, the feed sends one `heartbeat` every [`HEARTBEAT`], whatever the manager thread is
//! doing.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read as _};
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use orch_contract::ids::{Kind, parse_canonical_id, parse_id};
use orch_contract::text::strip_terminal_controls;
use orch_contract::{
    ActionParams, ActionRequest, ActionResponse, ActionResult, ActionStatus, AnswerChoice,
    ApprovalMode, AttachmentIn, Blueprint, BlueprintRef, Briefing, CliDetect, ConfirmState,
    DetectReport, DisplayText, DockerDetect, DoctorReport, EventPage, FolderInfo, FolderKind,
    JudgeDiversity, LandingTarget, LeaseState, Locale, LoginState, MessageKey, MessageRef,
    Milestone, PersonalSkill, PlanPreview, PromoteStep, RoleRouteView, RouteOption, RunMode,
    Scalar, SettingChange, SettingsView, TargetRef, TextOrigin, TodoItem, TodoKind, UxEvent,
    UxEventBody, Violation,
};
use orch_store::Connection;
use orch_store::read::{EventFilter, LEVELS};
use serde_json::{Map, Value};

mod accepted;

use self::accepted::{Job, Refusal, Task, refuse_undo};
use super::confirm::{Admit, Ask, ConfirmGate, Known, request_hash};
use super::late::{self, Doing, Seldom};
use super::server::{EventSource, Handler, PeerContext};
use super::wire::{ErrorCode, MAX_MESSAGE_BYTES, WireError};
use crate::diff::{DiffError, diff_view, name_cards, valid_relative_path};
use crate::feedback::{SubmitOutcome, submit_feedback};
use crate::gitops::{Canonical, CollectOpts, Git, GitOptions, WIP_PREFIX, check_attempt_id};
use crate::hold_actions::{
    EnableOutcome, HoldActionError, HoldActionOutcome, MAX_CARD_JSON_BYTES, MAX_HINT_CHARS,
    WorkspaceSource, accept_replan, complete_workspace_fix_with_tree, edit_card, folder_open,
    record_workspace_opened_with_tree, refuse_workspace, retry_group, retry_with_hint,
    retry_with_route, skip_card, workspace_kv_key,
};
use crate::manager::apply::ApplyFailure;
use crate::manager::cancel;
use crate::manager::finish::{self, End, Start};
use crate::manager::install::{follow_branch, move_into};
use crate::manager::landing::{
    LandingError, first_commit_count, is_goal_branch,
    preview_commit_count as preview_landing_commit_count,
};
use crate::manager::nonexec;
use crate::manager::oneway::{self, Answered};
use crate::manager::packages::{self, Decided};
use crate::manager::stall::Stall;
use crate::manager::undo::{
    LandingBlockReason, RevertCheckScope, UndoError, UndoGoalOutcome, UndoGoalPlan,
    UndoLastOutcome, UndoLastPlan, load_configured_undo_checks, plan_undo_goal,
    plan_undo_last_merge, prepare_undo_goal, prepare_undo_last_merge,
};
use crate::model::parse_kind;
use crate::phase0::blueprint::{
    BlueprintError, ConfirmBlueprintOutcome, UpdateBlueprintOutcome, confirm_blueprint,
    load_blueprint, set_approval_mode, set_field, set_playbook,
};
use crate::phase0::detect::{
    DetectInputs, build_detect_report, detect_platform, detect_terminal, valid_detect_report,
};
use crate::phase0::folder::{
    FolderGuard, begin_repository, dirty_files, inspect_soon as inspect_folder, make_repository,
    make_subfolder,
};
use crate::phase0::proof::{
    ProofSelector, ProofTextError, load_bundle as load_proof_bundle, load_proof_text,
    parse_artifact_id, proof_picture, valid_id as valid_proof_id,
};
use crate::phase0::seed::ever_had_main;
use crate::phase0::session::{
    LaunchMode, SessionError, StartSessionRequest, answer_question, cancel_session,
    finish_questions, launch_goal, open_draft, plan_design_version, prepare_back_to_blueprint,
    prepare_retry, start_prompt, start_session,
};
use crate::phase0::{drive, gate};
use crate::platform::promote::Platform;
use crate::platform::secrets::{self, WEBHOOK};
use crate::policy::control::{ControlConfig, JUDGED_ROLES, RUBRIC_DIR};
use crate::policy::schema::Policy;
use crate::policy::snapshot::ApplyPlan;
use crate::router::Diversity;
use crate::skills::{
    ConfirmOutcome, confirm_skills, list_catalog as load_skills_catalog, set_skill_excluded,
};
use crate::state::StatePaths;
use crate::uxview::briefing::{
    DEFAULT_BRIEFINGS_LIMIT, MAX_CACHED_BRIEFINGS, decode_raw_briefing, load_recent_briefings,
};
use crate::uxview::diagnosis::{load_diagnosis, route_option};
use crate::uxview::doctor::load_last_report as load_doctor_report;
use crate::uxview::peek::PeekStore;
use crate::uxview::settings::{
    SettingsInputs, op_label as setting_op_label, promote_pending, refusal as setting_refusal,
    setting_change, settings_view, subscription_vendors,
};
use crate::uxview::{Catchup, EngineFacts, Feed, HEARTBEAT_S, PendingApply, SnapshotError};
use crate::uxview::{autocomplete, card_spec, event_log};

/// How long an action waits for the manager thread (the reference's `HUMAN_TIMEOUT_S`).
pub const HUMAN_WAIT: Duration = Duration::from_secs(4);
/// How long a stop waits for the manager thread to record it (`STOP_ANSWER_S`).
pub const STOP_WAIT: Duration = Duration::from_secs(2);
/// How much longer than [`HUMAN_WAIT`] a client waits for its answer.
const CLIENT_MARGIN: Duration = Duration::from_secs(1);
/// A screen lease ends this long after its last renewal (DESIGN.md §27.6).
pub const LEASE_TTL: Duration = Duration::from_secs(15);
/// The longest a subscribed screen goes without an event (§27.6).
pub const HEARTBEAT: Duration = Duration::from_millis((HEARTBEAT_S * 1000.0) as u64);
/// Requests the socket threads remember by `request_id` while they run or after they failed.
/// A finished answer is kept by the gate instead, the newest
/// [`ANSWERS_KEPT`](crate::human::confirm::ANSWERS_KEPT).
const TAKEN_KEPT: usize = 256;

/// The longest text of `card_spec`, as it is written in a message: more could neither be answered
/// nor come back in the action that takes it.
const MAX_CARD_SPEC_BYTES: usize = MAX_MESSAGE_BYTES - 4096;

/// What the manager thread receives besides worker completions.
pub enum Inbox {
    /// One action from the human socket, to answer on the manager thread.
    Human(Ticket),
}

const PENDING: u8 = 0;
const STARTED: u8 = 1;
const WITHDRAWN: u8 = 2;

/// One action waiting for the manager thread, with the way back to its asker.
pub struct Ticket {
    request: ActionRequest,
    /// Whether the screen of the asker shows the folders of a design
    /// ([`PeerContext::shows_folders`]).
    shows_folders: bool,
    state: Arc<AtomicU8>,
    reply: SyncSender<Result<ActionResponse, WireError>>,
}

impl Ticket {
    /// The action as sent.
    #[must_use]
    pub fn request(&self) -> &ActionRequest {
        &self.request
    }

    pub(crate) fn shows_folders(&self) -> bool {
        self.shows_folders
    }

    /// Runs `answer` unless the asker already gave up on it, and sends the result back.
    /// Returns whether it ran.
    pub fn answer(
        self,
        answer: impl FnOnce(&ActionRequest) -> Result<ActionResponse, WireError>,
    ) -> bool {
        if self
            .state
            .compare_exchange(PENDING, STARTED, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return false;
        }
        let _ = self.reply.send(answer(&self.request));
        true
    }
}

fn message(key: MessageKey) -> MessageRef {
    MessageRef {
        key,
        args: BTreeMap::new(),
        text_args: BTreeMap::new(),
    }
}

/// A challenge id never given before (§27.5): eight random bytes, then a count of the ids this
/// process gave. Without randomness the count alone still tells them apart, and a new process
/// has no challenge open.
fn fresh_challenge_id() -> String {
    static GIVEN: AtomicU64 = AtomicU64::new(0);
    let mut random = [0u8; 8];
    let _ = std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut random));
    format!(
        "ch-{}-{}",
        crate::hex::encode(&random),
        GIVEN.fetch_add(1, Ordering::Relaxed)
    )
}

fn refused(req: &ActionRequest) -> ActionResponse {
    crate::control::rejected(
        req.request_id.clone(),
        ErrorCode::Refused.as_str(),
        orch_contract::MessageKey::ErrorRefused,
    )
}

#[derive(Default)]
struct Lease {
    holder: Option<(u64, Instant)>,
    next: u64,
    state: Option<LeaseState>,
    /// The holder's stream ended without an exit choice: another screen may take over at
    /// once, else the lease is lost when it runs out (§22.3).
    left: bool,
    /// A person chose how to leave (`exit_choice`): the end of the stream releases the lease.
    let_go: bool,
}

/// Callback invoked by `ActionParams::CliRecheck` to probe a single CLI harness.
type CliProbe = Arc<dyn Fn(&str) -> CliDetect + Send + Sync>;

/// Callback invoked by `undo_last_merge` / `undo_goal` to run deterministic checks on a revert tree.
type UndoCheck = Arc<dyn Fn(&Path, RevertCheckScope) -> Result<bool, UndoError> + Send + Sync>;

/// The feed the manager publishes and the socket threads read, the screen lease, and the
/// answers kept by `request_id`.
pub struct Board {
    feed: Mutex<Option<Feed>>,
    /// When the feed last sent an event (or started), for the heartbeat.
    sent: Mutex<Instant>,
    changed: Condvar,
    lease: Mutex<Lease>,
    ttl: Duration,
    beat: Duration,
    gate: Mutex<ConfirmGate>,
    /// The requests running or failed, oldest first. Taken before the gate when both are.
    taken: Mutex<Taking>,
    /// How many requests may be running or failed at once.
    room: usize,
    landed: Condvar,
    /// Held while a full stop leaves its file and hands its ticket on, and while the
    /// manager reads that file ([`Self::stop_file`]). The file's path, once a desk has it.
    stop_file: Mutex<Option<PathBuf>>,
    /// The control folder whose plan `control_apply` and `settings_*` apply (DESIGN.md §23.3,
    /// §27.4). Without one those actions are refused and `settings` is not served.
    control: Option<Control>,
    /// Validated schema 4 briefings newest-first (bounded to [`MAX_CACHED_BRIEFINGS`]),
    /// plus the published `rowid` watermark and DB path for bounded point-lookup fallback.
    /// Lock after `Board::feed` whenever both are taken.
    briefings: Mutex<Option<BriefingsCache>>,
    /// Latest validated `doctor:last_report` from schema 4 `kv`, refreshed with [`Self::feed`].
    /// `None` before first publish; `Some(None)` when no valid report is stored.
    /// Lock after `Board::feed` whenever both are taken.
    doctor: Mutex<Option<Option<DoctorReport>>>,
    /// Validated personal-skill catalog from schema 4 `personal_skills`, refreshed with
    /// [`Self::feed`]. `None` before first publish. Lock after `Board::feed` whenever both
    /// are taken.
    skills: Mutex<Option<Vec<PersonalSkill>>>,
    /// Cached onboarding detection report served by `ux_query("detect")` and updated by
    /// `cli_recheck`. Lock after `Board::feed` whenever both are taken.
    detect: Mutex<Option<DetectReport>>,
    /// Optional explicit CLI probe invoked on `cli_recheck` actions.
    cli_probe: Option<CliProbe>,
    platform: Option<Arc<Platform>>,
    /// Optional deterministic check hook invoked during `undo_last_merge` / `undo_goal`.
    undo_check: Option<UndoCheck>,
    /// The accepted undo or finished workspace whose checks run aside, one at a time.
    checks: Mutex<Option<Task>>,
    /// The database's counters when the briefings, the doctor report and the skills were
    /// last loaded: while they stay, those are what the database holds. Only the manager
    /// thread takes it.
    loaded: Mutex<Option<Written>>,
    /// Forbidden roots and user home used to classify paths for `ux_query("folder")`.
    folder_guard: FolderGuard,
    /// Optional installation state root used to read proof files (`proofs/<goal_id>/...`) for
    /// `ux_query("proof_text")`. Falls back to `db_path.parent()` when unset.
    state_root: Option<PathBuf>,
    /// The repository the manager serves: where `phase0_start` without a target starts.
    repo: Option<String>,
    /// Bounded in-memory attempt timeline and cleaned raw-log buffer served by
    /// `ux_query("peek")` and `ux_query("raw_log")`. Never hold `Board::feed` while locking this.
    peek_store: Arc<Mutex<PeekStore>>,
    /// Which part of its step the manager thread is at, for the log.
    doing: Arc<Doing>,
}

struct BriefingsCache {
    recent: Vec<Briefing>,
    max_rowid: i64,
    db_path: Option<PathBuf>,
}

/// Live policy, routes, subscription vendors and judge diversity derived from the last
/// applied control bundle (§23.3, §26.1, §32.2).
struct LiveSettings {
    policy: Policy,
    roles: Vec<RoleRouteView>,
    vendors: Vec<String>,
    judge: JudgeDiversity,
}

impl LiveSettings {
    fn from_config(config: Option<&ControlConfig>) -> Self {
        let Some(config) = config else {
            let mut policy = Policy::default();
            policy.quota.human_reserve_pct = crate::uxview::default_modes().human_reserve_pct;
            return Self {
                policy,
                roles: Vec::new(),
                vendors: Vec::new(),
                judge: JudgeDiversity::None,
            };
        };
        let roles = config
            .routes
            .iter()
            .map(|(role, items)| {
                let order: Vec<String> = items.iter().map(|o| o.id.clone()).collect();
                RoleRouteView {
                    role: (*role).to_owned(),
                    active: order.clone(),
                    order,
                    models: Vec::new(),
                    skipped: Vec::new(),
                    running_attempts: 0,
                }
            })
            .collect();
        let vendors = subscription_vendors(&config.offerings());
        let judge = judge_diversity(config);
        Self {
            policy: config.policy.clone(),
            roles,
            vendors,
            judge,
        }
    }

    fn inputs(&self) -> SettingsInputs<'_> {
        SettingsInputs {
            policy: &self.policy,
            roles: &self.roles,
            vendors: &self.vendors,
        }
    }

    fn live(&self) -> crate::manager::settings::Live<'_> {
        crate::manager::settings::Live {
            judge: self.judge,
            roles: &self.roles,
            vendors: &self.vendors,
        }
    }

    fn view(&self) -> SettingsView {
        settings_view(&self.inputs(), Vec::new(), promote_pending())
    }
}

/// The least best-case judge diversity over every judged worker offering (§8.4, §23.1),
/// respecting `[parser.pins]` on both judged worker roles and `verify`.
pub(crate) fn judge_diversity(config: &ControlConfig) -> JudgeDiversity {
    let verifiers: Vec<_> = config.selectable("verify").collect();
    if verifiers.is_empty() {
        return JudgeDiversity::None;
    }
    let mut best: Option<Diversity> = None;
    for role in JUDGED_ROLES {
        let configured = config.role(role);
        let workers: Vec<_> = config.selectable(role).collect();
        if !configured.is_empty() && workers.is_empty() {
            return JudgeDiversity::None;
        }
        for worker in workers {
            let Some(for_worker) = verifiers
                .iter()
                .map(|v| {
                    crate::router::diversity(
                        (&worker.model_vendor, &worker.model),
                        (&v.model_vendor, &v.model),
                    )
                })
                .max()
            else {
                return JudgeDiversity::None;
            };
            best = Some(match best {
                Some(prev) => prev.min(for_worker),
                None => for_worker,
            });
        }
    }
    match best {
        None => JudgeDiversity::None,
        Some(Diversity::CrossVendor) => JudgeDiversity::CrossVendor,
        Some(Diversity::SameVendorDiffModel) => JudgeDiversity::SameVendorDiffModel,
        Some(Diversity::SameModelFresh) => JudgeDiversity::SingleModel,
    }
}

fn is_settings_action(params: &ActionParams) -> bool {
    matches!(
        params,
        ActionParams::SettingsSet { .. }
            | ActionParams::SettingsSetList { .. }
            | ActionParams::SettingsPin { .. }
    )
}

/// A control folder, the system's `LANG`, the plan the screens were last shown from the
/// folder, and the latest published `settings` view.
struct Control {
    dir: PathBuf,
    lang: Option<String>,
    shown: Mutex<Option<PendingApply>>,
    /// Lock after `Board::feed` whenever both are taken.
    settings: Mutex<Option<SettingsView>>,
    /// `[ui] autocomplete` of the last applied policy, which [`Self::read`] brings up to date.
    autocomplete: AtomicBool,
    /// The last applied bundle and the folder's plan as last read, with what they were read
    /// from. Only the manager thread takes them.
    applied: Mutex<Option<Kept<Written, Option<ControlConfig>>>>,
    planned: Mutex<Option<KeptPlan>>,
}

/// The folder's plan, `None` when it cannot be read, or what refuses its files, kept with the
/// database's counters and the folder's [`Folder`] it was read from.
type KeptPlan = Kept<(Written, Folder), Result<Option<ApplyPlan>, Vec<Violation>>>;

impl Control {
    /// `f` of the last applied bundle, `None` before any or when it cannot be read. It is
    /// read again only once the database may have moved.
    fn with_applied<R>(
        &self,
        conn: &Connection,
        written: Option<&Written>,
        f: impl FnOnce(Option<&ControlConfig>) -> R,
    ) -> R {
        let mut applied = lock(&self.applied);
        let config = Kept::reuse(&mut applied, written.cloned(), || {
            #[cfg(test)]
            tests::LOADS.with(|n| n.set(n.get() + 1));
            crate::manager::apply::applied_config(conn)
        });
        f(config.as_ref())
    }

    /// `facts` with the settings and judge diversity of the last applied bundle (§32.2), or
    /// before any the language of the default `auto`, the plan the folder holds now, and the
    /// matching `SettingsView`, and the applied routes. Changes not applied yet show only in the plan. A plan shown
    /// already keeps the time it was first shown; one that cannot be read, or changes nothing,
    /// is no row. Files that are refused after a bundle was applied are the row that says why.
    ///
    /// What the database and the folder held when they were last read is used again while
    /// `written` and [`Folder::of`] say neither moved.
    fn read(
        &self,
        conn: &Connection,
        written: Option<&Written>,
        facts: &EngineFacts,
        now: f64,
    ) -> (EngineFacts, SettingsView) {
        // Looked at before it is read, so that a change made meanwhile shows next time.
        let folder = Folder::of(&self.dir);
        let (live, mut read, applied) = self.with_applied(conn, written, |config| {
            let live = LiveSettings::from_config(config);
            let read = match config {
                Some(c) => {
                    let mut f = facts.clone().with_policy(&c.policy, self.lang.as_deref());
                    f.modes.judge_diversity = live.judge;
                    f
                }
                // Nothing applied yet: the defaults, the language as `auto` gives it.
                None => EngineFacts {
                    no_route: true,
                    ..facts.clone().with_language(self.lang.as_deref())
                },
            };
            (live, read, config.is_some())
        });
        let mut planned = lock(&self.planned);
        let plan = Kept::reuse(&mut planned, written.cloned().zip(folder), || {
            #[cfg(test)]
            tests::PLANS.with(|n| n.set(n.get() + 1));
            match crate::manager::apply::plan(conn, &self.dir) {
                Ok(plan) => Ok(Some(plan)),
                Err(ApplyFailure::Refused(problems)) if applied => {
                    Err(crate::manager::apply::refusals(&problems))
                }
                Err(_) => Ok(None),
            }
        });
        let mut shown = lock(&self.shown);
        read.pending_apply = shown.take();
        match plan {
            Ok(plan) => read.note_plan(plan.as_ref(), now),
            Err(refused) => read.note_refusal(refused, now),
        }
        // Files that wait to be applied bring the routes: confirming them comes first, not a
        // login.
        read.no_route &= read.pending_apply.is_none();
        shown.clone_from(&read.pending_apply);
        let view = live.view();
        let autocomplete = live.policy.ui.autocomplete;
        self.autocomplete.store(autocomplete, Ordering::Relaxed);
        read.roles = live.roles;
        (read, view)
    }
}

/// A value read from the database or the control folder, with what it was read from.
struct Kept<K, V> {
    /// `None`: something that cannot be compared, so the value is never used again.
    from: Option<K>,
    value: V,
}

impl<K: PartialEq, V> Kept<K, V> {
    /// The value `slot` keeps when it was read from `from`, else `read()`, kept from now on.
    fn reuse(slot: &mut Option<Self>, from: Option<K>, read: impl FnOnce() -> V) -> &V {
        let same = slot
            .as_ref()
            .is_some_and(|kept| from.is_some() && kept.from == from);
        if !same {
            *slot = None;
        }
        &slot
            .get_or_insert_with(|| Kept {
                from,
                value: read(),
            })
            .value
    }
}

/// The database's change counters as the feed compares them (`uxview::feed`), on one
/// connection to one file: while they stay, nothing was written on that connection and no
/// other one committed.
#[derive(Clone, Debug, PartialEq)]
struct Written {
    path: Option<String>,
    changes: u64,
    others: i64,
}

impl Written {
    /// `None` when they cannot be read: then everything is read again.
    fn of(conn: &Connection) -> Option<Self> {
        Some(Self {
            path: conn.path().map(str::to_owned),
            changes: conn.total_changes(),
            others: conn
                .query_row("PRAGMA data_version", [], |r| r.get(0))
                .ok()?,
        })
    }
}

/// How long ago a file must have changed for its time to tell a later change apart: some
/// file systems keep times only to the tick, the coarsest to two seconds.
const SETTLED: Duration = Duration::from_secs(2);

/// All a plan of the control folder reads besides the database
/// ([`crate::policy::snapshot::read_bundle`]): the folder, every entry in it and, when
/// `rubrics` is a folder, every entry in that, as `lstat` gives them, a missing one as
/// `None`. A file written over in place moves its size or its time, one put in its place by
/// a rename its inode, a `chmod` its mode, and any of them its ctime, which a tool that puts
/// the time back (`touch -r`) cannot set.
#[derive(Debug, PartialEq)]
struct Folder(Vec<(PathBuf, Option<Stat>)>);

/// One path as `lstat` gives it.
#[derive(Debug, PartialEq)]
struct Stat {
    dev: u64,
    ino: u64,
    mode: u32,
    uid: u32,
    size: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

impl Folder {
    /// `None` when something in it cannot be looked at or changed too recently for its times
    /// to tell a later change apart ([`SETTLED`]): then the folder is planned again.
    fn of(dir: &Path) -> Option<Self> {
        let dir = crate::policy::snapshot::py_path(dir);
        let mut seen = Vec::new();
        if look(&dir, &mut seen).ok()? {
            for name in names(&dir).ok()? {
                let path = dir.join(&name);
                if look(&path, &mut seen).ok()? && name == RUBRIC_DIR {
                    for name in names(&path).ok()? {
                        look(&path.join(name), &mut seen).ok()?;
                    }
                }
            }
        }
        let since = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()?
            .checked_sub(SETTLED)?;
        let settled = (
            i64::try_from(since.as_secs()).ok()?,
            i64::from(since.subsec_nanos()),
        );
        let recent = seen.iter().any(|(_, s)| {
            s.as_ref()
                .is_some_and(|s| s.mtime >= settled || s.ctime >= settled)
        });
        (!recent).then_some(Self(seen))
    }
}

/// Notes `path` as `lstat` gives it, or as missing. Whether it is a folder, not a link to one.
fn look(path: &Path, seen: &mut Vec<(PathBuf, Option<Stat>)>) -> io::Result<bool> {
    let m = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            seen.push((path.to_owned(), None));
            return Ok(false);
        }
        Err(e) => return Err(e),
    };
    seen.push((
        path.to_owned(),
        Some(Stat {
            dev: m.dev(),
            ino: m.ino(),
            mode: m.mode(),
            uid: m.uid(),
            size: m.size(),
            mtime: (m.mtime(), m.mtime_nsec()),
            ctime: (m.ctime(), m.ctime_nsec()),
        }),
    ));
    Ok(m.is_dir())
}

/// A folder's entry names, in order.
fn names(dir: &Path) -> io::Result<Vec<OsString>> {
    let mut names = fs::read_dir(dir)?
        .map(|e| e.map(|e| e.file_name()))
        .collect::<io::Result<Vec<_>>>()?;
    names.sort();
    Ok(names)
}

#[derive(Default)]
struct Taking {
    entries: VecDeque<Taken>,
    next: u64,
}

/// A request a socket thread took and has no answer for: still running, or failed.
struct Taken {
    /// Which run this is, so that only its own answer lands on it.
    run: u64,
    request_id: String,
    hash: String,
    /// It ended in an error and so took no effect: the same request runs again.
    failed: bool,
}

/// What [`Board::take`] says about a request.
enum Take {
    /// Give this answer: the request, or another with its id, was taken before.
    Answer(Box<Result<ActionResponse, WireError>>),
    /// Run it, then [`Board::land`] its answer on this run.
    Run(u64),
}

/// Lands `internal` for a request whose run ended without an answer (a panic), so that
/// its copies do not wait for ever.
struct Landing<'a> {
    board: &'a Board,
    run: u64,
    req: ActionRequest,
    landed: bool,
}

impl Drop for Landing<'_> {
    fn drop(&mut self) {
        if !self.landed {
            self.board.land(
                self.run,
                &self.req,
                &Err(WireError::new(ErrorCode::Internal)),
            );
        }
    }
}

impl Default for Board {
    fn default() -> Self {
        Self {
            feed: Mutex::default(),
            sent: Mutex::new(Instant::now()),
            changed: Condvar::new(),
            lease: Mutex::default(),
            ttl: LEASE_TTL,
            beat: HEARTBEAT,
            gate: Mutex::default(),
            taken: Mutex::default(),
            room: TAKEN_KEPT,
            landed: Condvar::new(),
            stop_file: Mutex::new(None),
            control: None,
            briefings: Mutex::default(),
            doctor: Mutex::default(),
            skills: Mutex::default(),
            detect: Mutex::default(),
            cli_probe: None,
            platform: None,
            undo_check: None,
            checks: Mutex::default(),
            loaded: Mutex::default(),
            folder_guard: FolderGuard {
                forbidden_roots: Vec::new(),
                home: std::env::var_os("HOME").map(PathBuf::from),
            },
            state_root: None,
            repo: None,
            peek_store: Arc::new(Mutex::new(PeekStore::new())),
            doing: Arc::default(),
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // A reader that panicked cannot leave a feed or a lease half written.
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Board {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A board whose manager applies the plan of the control folder `dir` on `control_apply`,
    /// and whose feed shows that plan while it changes something (DESIGN.md §27.4), and the
    /// settings of the last applied policy, the language as `lang` (the system's `LANG`)
    /// gives it for `[ui] locale = "auto"`: a [`Self::publish`] reads either again once it may
    /// have changed.
    #[must_use]
    pub fn reading(dir: PathBuf, lang: Option<String>) -> Self {
        let mut board = Self {
            control: Some(Control {
                dir: dir.clone(),
                lang,
                shown: Mutex::default(),
                settings: Mutex::default(),
                autocomplete: AtomicBool::new(true),
                applied: Mutex::default(),
                planned: Mutex::default(),
            }),
            ..Self::default()
        };
        board.folder_guard.forbidden_roots.push(dir);
        board
    }

    /// Where the manager thread says which part of its step it is at.
    pub(crate) fn doing(&self) -> &Arc<Doing> {
        &self.doing
    }

    /// The [`FolderGuard`] of `ux_query("folder")` and of every landing, which undo recovery
    /// checks a source repository against too.
    #[must_use]
    pub(crate) fn folder_guard(&self) -> &FolderGuard {
        &self.folder_guard
    }

    /// Replace the [`FolderGuard`] used by `ux_query("folder")`.
    #[must_use]
    pub fn with_folder_guard(mut self, guard: FolderGuard) -> Self {
        self.folder_guard = guard;
        self
    }

    /// Add one forbidden root (such as the installation's state root) to `ux_query("folder")`.
    #[must_use]
    pub fn with_forbidden_root(mut self, root: PathBuf) -> Self {
        if !self.folder_guard.forbidden_roots.contains(&root) {
            self.folder_guard.forbidden_roots.push(root);
        }
        self
    }

    /// Register an explicit deterministic check hook for `undo_last_merge` / `undo_goal`.
    #[must_use]
    pub fn with_undo_check<F>(mut self, check: F) -> Self
    where
        F: Fn(&Path, RevertCheckScope) -> Result<bool, UndoError> + Send + Sync + 'static,
    {
        self.undo_check = Some(Arc::new(check));
        self
    }

    /// Set the installation state root used by `ux_query("proof_text")` to safely read
    /// `proofs/<goal_id>/...` files, and also register it as a forbidden folder root.
    #[must_use]
    pub fn with_state_root(mut self, root: PathBuf) -> Self {
        if !self.folder_guard.forbidden_roots.contains(&root) {
            self.folder_guard.forbidden_roots.push(root.clone());
        }
        self.state_root = Some(root);
        self
    }

    /// Set the repository a `phase0_start` without a target starts in.
    #[must_use]
    pub fn with_repo(mut self, repo: &str) -> Self {
        self.repo = Some(repo.to_owned());
        self
    }

    /// Emit live events (such as `Receipt` or `Banner`) onto the feed and wake subscribed
    /// streams. Returns how many events were accepted by the contract reducer.
    pub fn emit_events(&self, bodies: Vec<UxEventBody>, now: f64) -> usize {
        if bodies.is_empty() {
            return 0;
        }
        let mut feed = lock(&self.feed);
        let sent = feed.as_mut().map_or(0, |f| f.emit(bodies, now));
        if sent > 0 {
            *lock(&self.sent) = Instant::now();
        }
        drop(feed);
        if sent > 0 {
            self.changed.notify_all();
        }
        sent
    }

    /// Seed the onboarding [`DetectReport`] returned by `ux_query("detect")`.
    #[must_use]
    pub fn with_detect(self, report: DetectReport) -> Self {
        *lock(&self.detect) = Some(report);
        self
    }

    /// Replace the cached onboarding [`DetectReport`] returned by `ux_query("detect")`.
    pub fn set_detect(&self, report: DetectReport) {
        *lock(&self.detect) = Some(report);
    }

    /// Attach a CLI probe invoked by `ActionParams::CliRecheck`.
    #[must_use]
    pub fn with_cli_probe(
        mut self,
        probe: impl Fn(&str) -> CliDetect + Send + Sync + 'static,
    ) -> Self {
        self.cli_probe = Some(Arc::new(probe));
        self
    }

    /// The operating system around this manager, which the promotion to unattended mode
    /// registers its background jobs with (§23.2).
    #[must_use]
    pub fn with_platform(mut self, platform: Arc<Platform>) -> Self {
        self.platform = Some(platform);
        self
    }

    /// The system's `LANG`, which `[ui] locale = "auto"` follows.
    pub(crate) fn lang(&self) -> Option<&str> {
        self.control.as_ref()?.lang.as_deref()
    }

    /// All to-do rows, as the screens were last shown them.
    pub(crate) fn rows(&self) -> Vec<TodoItem> {
        lock(&self.feed).as_ref().map_or_else(Vec::new, |feed| {
            let todo = &feed.snapshot().todo;
            todo.decide_now.iter().chain(&todo.fyi).cloned().collect()
        })
    }

    /// Those of [`Self::rows`] that wait for a decision.
    pub(crate) fn decide_now(&self) -> Vec<TodoItem> {
        lock(&self.feed)
            .as_ref()
            .map_or_else(Vec::new, |feed| feed.snapshot().todo.decide_now.clone())
    }

    pub(crate) fn platform(&self) -> Option<&Arc<Platform>> {
        self.platform.as_ref()
    }

    /// Override the screen-lease renewal TTL (defaults to [`LEASE_TTL`]).
    #[must_use]
    pub fn with_lease_ttl(mut self, ttl: Duration) -> Self {
        self.ttl = ttl;
        self
    }

    /// Attach a shared [`PeekStore`] served by `ux_query("peek")` and `ux_query("raw_log")`.
    #[must_use]
    pub fn with_peek_store(mut self, store: Arc<Mutex<PeekStore>>) -> Self {
        self.peek_store = store;
        self
    }

    /// Shared handle to this board's [`PeekStore`] so the manager loop can record live attempt
    /// timelines and raw log output while the socket serves `peek` and `raw_log` queries.
    #[must_use]
    pub fn peek_store(&self) -> Arc<Mutex<PeekStore>> {
        Arc::clone(&self.peek_store)
    }

    /// The control folder this board's manager applies, if any.
    #[must_use]
    pub fn control(&self) -> Option<&Path> {
        self.control.as_ref().map(|c| c.dir.as_path())
    }

    /// Hold while reading the stop-request file. A full stop from the socket leaves its
    /// file and hands its ticket to the manager under the same lock, so a stop recorded
    /// from its file has its ticket waiting already, and the manager answers it before it
    /// ends.
    pub fn stop_file(&self) -> MutexGuard<'_, Option<PathBuf>> {
        lock(&self.stop_file)
    }

    /// Starts the feed, or brings it up to date and wakes the streams when it moved.
    /// Returns the events sent. With a control folder ([`Self::reading`]) the settings and
    /// the plan the feed shows are the last applied policy's and the one the folder holds
    /// now, not those in `facts`.
    ///
    /// The database and the folder are read again only once they may have moved: the
    /// database's change counters, which the feed compares too, and what `lstat` gives for the
    /// folder's entries. So `conn` is the same connection every time, as for the feed.
    ///
    /// # Errors
    /// The database could not be read.
    pub fn publish(
        &self,
        conn: &Connection,
        facts: &EngineFacts,
        now: f64,
    ) -> Result<usize, SnapshotError> {
        // Taken before anything is read, so that a write made meanwhile shows next time.
        let written = Written::of(conn);
        let read;
        let mut view = None;
        let facts = match &self.control {
            Some(control) => {
                let (next_facts, mut next_view) = control.read(conn, written.as_ref(), facts, now);
                if let Some(platform) = &self.platform {
                    next_view.promote = platform.steps();
                }
                read = next_facts;
                view = Some(next_view);
                &read
            }
            None => facts,
        };
        let fresh = written.is_none() || *lock(&self.loaded) != written;
        let loads = if fresh {
            #[cfg(test)]
            tests::LOADS.with(|n| n.set(n.get() + 1));
            Some((
                load_recent_briefings(conn)?,
                load_doctor_report(conn)?,
                load_skills_catalog(conn)?,
            ))
        } else {
            None
        };
        let mut feed = lock(&self.feed);
        let sent = match feed.as_mut() {
            Some(feed) => {
                let sent = feed.refresh(conn, facts, now)?;
                sent + feed.emit(accepted::past_holds(feed.snapshot()), now)
            }
            None => {
                *feed = Some(Feed::start(conn, facts, now)?);
                *lock(&self.sent) = Instant::now();
                0
            }
        };
        if let (Some(control), Some(next_view)) = (&self.control, view) {
            *lock(&control.settings) = Some(next_view);
        }
        if let Some(((recent, max_rowid), doctor, skills)) = loads {
            *lock(&self.briefings) = Some(BriefingsCache {
                recent,
                max_rowid,
                db_path: conn.path().filter(|p| !p.is_empty()).map(PathBuf::from),
            });
            *lock(&self.doctor) = Some(doctor);
            *lock(&self.skills) = Some(skills);
            *lock(&self.loaded) = written;
        }
        if sent > 0 {
            *lock(&self.sent) = Instant::now();
        }
        drop(feed);
        if sent > 0 {
            self.changed.notify_all();
        }
        Ok(sent)
    }

    /// The manager's answer to one action, on the manager thread: stop and pause as
    /// [`crate::control::act`] records them, `control_apply` as
    /// [`crate::manager::apply::act`] applies the control folder's plan (§27.4),
    /// `settings_set` / `settings_set_list` / `settings_pin` as
    /// [`crate::manager::settings::act`] edits and applies `policy.toml` (§23.3), anything
    /// else refused until its port lands. An action whose row of §27.5's table asks for a
    /// modal is not run: the gate answers `needs_confirm` with a challenge and keeps it, and
    /// `confirm` runs it (`super::confirm`). The feed and cached `settings` view are brought
    /// up to date before the answer is kept by `request_id` (§27.5) and returned, so whoever
    /// gets it, its asker or a copy of the request, sees what it did: an applied plan has left
    /// its row. A request kept already gets its answer without running again.
    ///
    /// An undo and `hold_workspace_done` run the repository's own checks, which take minutes.
    /// They are refused at once as anything else, or answered `accepted` when their checks
    /// start; [`Self::settle_action`] applies them once those have ended.
    ///
    /// # Errors
    /// A database failure, or a control folder that cannot be read, answered `internal` and
    /// not kept, so a retry runs. A `confirm` has spent its challenge by then: its retry is
    /// `confirm_expired`, and the plan is asked for again.
    pub fn answer(
        &self,
        conn: &mut Connection,
        facts: &EngineFacts,
        req: &ActionRequest,
        running: i64,
        now: f64,
    ) -> Result<ActionResponse, WireError> {
        if let Some(kept) = lock(&self.gate).answered(req) {
            return Ok(kept);
        }
        // Settings actions and confirmations require a verified applied control snapshot.
        // Do not fall back to default 20% when the latest snapshot fails hash verification.
        let live = self.control.as_ref().and_then(|control| {
            control.with_applied(conn, Written::of(conn).as_ref(), |config| {
                config.map(|c| LiveSettings::from_config(Some(c)))
            })
        });
        if is_settings_action(&req.params)
            && let Some(control) = &self.control
        {
            match crate::manager::apply::plan(conn, &control.dir) {
                Ok(p) if !p.changed => {}
                Ok(_) => {
                    let response = crate::control::rejected(
                        req.request_id.clone(),
                        "conflict",
                        MessageKey::ErrorConflict,
                    );
                    let _ = self.publish(conn, facts, now);
                    return Ok(lock(&self.gate).finish(req, response));
                }
                Err(ApplyFailure::Refused(_)) => {
                    let response = crate::control::rejected(
                        req.request_id.clone(),
                        "bad_request",
                        MessageKey::ErrorBadRequest,
                    );
                    let _ = self.publish(conn, facts, now);
                    return Ok(lock(&self.gate).finish(req, response));
                }
                Err(_) => return Err(WireError::new(ErrorCode::Internal)),
            }
            let Some(live) = &live else {
                let response = refused(req);
                let _ = self.publish(conn, facts, now);
                return Ok(lock(&self.gate).finish(req, response));
            };
            if let Some(down) = setting_refusal(&live.inputs(), live.judge, req) {
                let response =
                    crate::control::rejected(req.request_id.clone(), down.code(), down.message());
                let _ = self.publish(conn, facts, now);
                return Ok(lock(&self.gate).finish(req, response));
            }
        }
        if matches!(
            req.params,
            ActionParams::RecoveryResume { .. } | ActionParams::ExitChoice { .. }
        ) && self.live_run_mode(conn, facts) != RunMode::Foreground
        {
            let response = crate::control::rejected(
                req.request_id.clone(),
                ErrorCode::BadRequest.as_str(),
                MessageKey::ErrorBadRequest,
            );
            let _ = self.publish(conn, facts, now);
            return Ok(lock(&self.gate).finish(req, response));
        }
        // The row of the missing background jobs offers the step that registers them, no other.
        let promotes_elsewhere = match &req.params {
            ActionParams::SettingsPromote { step } => {
                let row = req.item_id.as_deref();
                req.target.is_some()
                    || row.is_some_and(|id| {
                        id != crate::manager::DAEMON_MISSING || *step != PromoteStep::Daemon
                    })
            }
            _ => false,
        };
        if matches!(req.params, ActionParams::Resume { .. })
            && !crate::control::resume_request_valid(req)
            || promotes_elsewhere
        {
            let response = crate::control::rejected(
                req.request_id.clone(),
                ErrorCode::BadRequest.as_str(),
                MessageKey::ErrorBadRequest,
            );
            let _ = self.publish(conn, facts, now);
            return Ok(lock(&self.gate).finish(req, response));
        }
        if matches!(req.params, ActionParams::SettingsPromote { .. }) && self.row_moved(req) {
            let response = crate::control::stale(req.request_id.clone());
            let _ = self.publish(conn, facts, now);
            return Ok(lock(&self.gate).finish(req, response));
        }
        if let ActionParams::LandingApply {
            goal_id,
            target,
            branch,
        } = &req.params
            && let Some(response) = self
                .landing_preflight_rejection(conn, req, goal_id, *target, branch.as_deref())
                .map_err(|()| WireError::new(ErrorCode::Internal))?
        {
            let _ = self.publish(conn, facts, now);
            return Ok(lock(&self.gate).finish(req, response));
        }
        if matches!(req.params, ActionParams::BlueprintCancel {})
            && let Err(response) = match self.recovery_row(req) {
                Ok(plain) => blueprint_cancel_preflight(conn, plain.as_ref().unwrap_or(req))
                    .map_err(|()| WireError::new(ErrorCode::Internal))?,
                Err(refused) => Err(*refused),
            }
        {
            let _ = self.publish(conn, facts, now);
            return Ok(lock(&self.gate).finish(req, response));
        }
        if matches!(
            req.params,
            ActionParams::UndoLastMerge { .. } | ActionParams::UndoGoal { .. }
        ) && let Some(response) = self
            .undo_preflight_rejection(conn, req)
            .map_err(|()| WireError::new(ErrorCode::Internal))?
        {
            let _ = self.publish(conn, facts, now);
            return Ok(lock(&self.gate).finish(req, response));
        }
        if !self
            .repository_intact(conn, req, now)
            .map_err(|()| WireError::new(ErrorCode::Internal))?
        {
            let _ = self.publish(conn, facts, now);
            return Ok(lock(&self.gate).finish(req, conflict_response(req)));
        }
        if let ActionParams::OfferingEnable { offering_id }
        | ActionParams::OfferingDisable { offering_id } = &req.params
            && let Some(response) = offering_rejection(conn, req, offering_id)
                .map_err(|()| WireError::new(ErrorCode::Internal))?
        {
            let _ = self.publish(conn, facts, now);
            return Ok(lock(&self.gate).finish(req, response));
        }
        if let ActionParams::GoalSetApprovalMode { goal_id, mode } = &req.params
            && let Some(response) = approval_mode_rejection(conn, req, goal_id, *mode)
                .map_err(|()| WireError::new(ErrorCode::Internal))?
        {
            let _ = self.publish(conn, facts, now);
            return Ok(lock(&self.gate).finish(req, response));
        }
        if let ActionParams::GoalAcceptSingleJudge { goal_id } = &req.params
            && let Some(response) = self
                .single_judge_rejection(conn, req, goal_id, now)
                .map_err(|()| WireError::new(ErrorCode::Internal))?
        {
            let _ = self.publish(conn, facts, now);
            return Ok(lock(&self.gate).finish(req, response));
        }
        if let ActionParams::GoalCancel { goal_id } = &req.params
            && let Some(response) = goal_cancel_rejection(conn, req, goal_id)
                .map_err(|()| WireError::new(ErrorCode::Internal))?
        {
            let _ = self.publish(conn, facts, now);
            return Ok(lock(&self.gate).finish(req, response));
        }
        if let ActionParams::HoldRetryGroup { card_ids } = &req.params
            && let Some(response) = self.hold_group_rejection(req, card_ids)
        {
            let _ = self.publish(conn, facts, now);
            return Ok(lock(&self.gate).finish(req, response));
        }
        if is_hold_action(&req.params)
            && let Some(response) = self
                .hold_preflight_rejection(conn, req)
                .map_err(|()| WireError::new(ErrorCode::Internal))?
        {
            let _ = self.publish(conn, facts, now);
            return Ok(lock(&self.gate).finish(req, response));
        }
        if let Some(card_id) = one_way_card_id(&req.params)
            && let Some(response) = self
                .one_way_rejection(conn, req, card_id)
                .map_err(|()| WireError::new(ErrorCode::Internal))?
        {
            let _ = self.publish(conn, facts, now);
            return Ok(lock(&self.gate).finish(req, response));
        }
        let has_full_stop =
            crate::control::has_full_stop(conn).map_err(|_| WireError::new(ErrorCode::Internal))?;
        let confirm_label = if let ActionParams::LandingApply {
            goal_id,
            target,
            branch,
        } = &req.params
        {
            match self
                .landing_confirm_label(conn, goal_id, *target, branch.as_deref())
                .map_err(|()| WireError::new(ErrorCode::Internal))?
            {
                Some(label) => Some(label),
                None => {
                    let response = crate::control::rejected(
                        req.request_id.clone(),
                        ErrorCode::Conflict.as_str(),
                        MessageKey::ErrorConflict,
                    );
                    let _ = self.publish(conn, facts, now);
                    return Ok(lock(&self.gate).finish(req, response));
                }
            }
        } else {
            confirm_label(conn, req, has_full_stop)
                .map_err(|()| WireError::new(ErrorCode::Internal))?
        };
        // Going on with a changed repository takes a person's confirmation as well (§26.4), of
        // the state they were shown (§7.1).
        let repository = crate::control::repository_stop(conn)
            .map_err(|_| WireError::new(ErrorCode::Internal))?;
        if repository.is_some()
            && matches!(&req.params, ActionParams::Resume { scope, .. } if scope == "repo")
        {
            // The row of an earlier state may still be on screen.
            self.publish(conn, facts, now)
                .map_err(|_| WireError::new(ErrorCode::Internal))?;
            let shown = req
                .item_id
                .as_deref()
                .and_then(|row| self.shown_version(row));
            if shown.is_none() || shown != req.expect.item_version {
                let response = crate::control::stale(req.request_id.clone());
                return Ok(lock(&self.gate).finish(req, response));
            }
        }
        let releases_one_way = match &req.params {
            ActionParams::OneWayApprove { card_id } => orch_store::read::get_card(conn, card_id)
                .map_err(|_| WireError::new(ErrorCode::Internal))?
                .is_some_and(|card| oneway::held(&card)),
            _ => false,
        };
        // Read here first, so that a database that cannot be read asks nothing.
        one_way_change(conn, &req.params).map_err(|()| WireError::new(ErrorCode::Internal))?;
        let run = if matches!(req.params, ActionParams::Confirm { .. }) || self.runs(&req.params) {
            let admitted = lock(&self.gate).admit(
                req,
                |original| {
                    let resumes = |of: &str| {
                        matches!(&original.params, ActionParams::Resume { scope, .. } if scope == of)
                    };
                    let accepts = resumes("repo") && repository.is_some();
                    Known {
                        state: ConfirmState {
                            lifts_full_stop: accepts || resumes("all") && has_full_stop,
                            setting: match &live {
                                Some(l) => setting_change(&l.inputs(), &original.params),
                                None if is_settings_action(&original.params) => {
                                    SettingChange::Weakens
                                }
                                None => SettingChange::Neutral,
                            },
                            releases_one_way_hold: releases_one_way,
                        },
                        about: repository
                            .filter(|_| accepts)
                            .or_else(|| one_way_change(conn, &original.params).ok().flatten()),
                    }
                },
                now,
                || {
                    let op_label = confirm_label
                        .clone()
                        .or_else(|| {
                            live.as_ref()
                                .and_then(|l| setting_op_label(&l.inputs(), &req.params))
                        })
                        .unwrap_or_else(|| message(MessageKey::ActionSettingsSetLabel));
                    Ask {
                        challenge_id: fresh_challenge_id(),
                        op_label,
                    }
                },
            );
            match admitted {
                Admit::Answer(answer) => {
                    if answer.status == ActionStatus::NeedsConfirm {
                        self.asked_again(&req.params, now);
                    }
                    return Ok(*answer);
                }
                Admit::Run(run) => Some(run),
            }
        } else {
            None
        };
        let (response, live_events) = match run
            .as_deref()
            .map(|run| self.run(conn, run, live.as_ref(), running, now))
        {
            Some(Ok(out)) => out,
            Some(Err(())) => return Err(WireError::new(ErrorCode::Internal)),
            None => (refused(req), Vec::new()),
        };
        if self.checking() && crate::control::has_full_stop(conn).unwrap_or(true) {
            self.end_checks();
        }
        // A feed that cannot be read now is brought up to date after the step.
        let _ = self.publish(conn, facts, now);
        if !live_events.is_empty() {
            self.emit_events(live_events, now);
        }
        Ok(lock(&self.gate).finish(req, response))
    }

    /// The run mode in force: the applied policy's when a control folder is read, since the
    /// facts of this step were built before a policy applied during it.
    pub(crate) fn live_run_mode(&self, conn: &Connection, facts: &EngineFacts) -> RunMode {
        self.control
            .as_ref()
            .and_then(|_| crate::manager::apply::applied_policy(conn))
            .map_or(facts.modes.run_mode, |policy| policy.run.mode)
    }

    /// Whether this manager runs `params`: control actions (`stop`, `pause`, `resume`,
    /// `recovery_resume`, `exit_choice`), Phase 0 Screen 0–3 actions, `landing_apply`,
    /// `goal_accept_single_judge`, `goal_cancel`, `goal_followup`, `proof_open`, `todo_dismiss`, `briefing_mark_read`, `skills_confirm`, `skill_set_excluded`, `feedback_submit`,
    /// `cli_recheck`, `cred_connect`, `offering_enable`, `offering_disable`, and `control_apply` or
    /// `settings_*` with a control folder.
    fn runs(&self, params: &ActionParams) -> bool {
        match params {
            ActionParams::Stop { .. }
            | ActionParams::Pause { .. }
            | ActionParams::Resume { .. }
            | ActionParams::RecoveryResume { .. }
            | ActionParams::ExitChoice { .. }
            | ActionParams::Phase0Start { .. }
            | ActionParams::Phase0Answer { .. }
            | ActionParams::Phase0QuestionsDone {}
            | ActionParams::Phase0Cancel {}
            | ActionParams::BlueprintConfirm {}
            | ActionParams::BlueprintSet { .. }
            | ActionParams::BlueprintSetPlaybook { .. }
            | ActionParams::BlueprintRevise { .. }
            | ActionParams::BlueprintExport {}
            | ActionParams::BlueprintReplace { .. }
            | ActionParams::BlueprintCancel {}
            | ActionParams::BlueprintHold { .. }
            | ActionParams::PrepareRetry {}
            | ActionParams::ProofRerun { .. }
            | ActionParams::ProofFixCard { .. }
            | ActionParams::PackageDecide { .. }
            | ActionParams::PrepareFixAuto {}
            | ActionParams::PrepareBackToBlueprint {}
            | ActionParams::PrepareCancel {}
            | ActionParams::LaunchNow {}
            | ActionParams::LaunchRevise { .. }
            | ActionParams::LaunchReplaceCards { .. }
            | ActionParams::LaunchHold {}
            | ActionParams::LaunchSeedOnly {}
            | ActionParams::LandingApply { .. }
            | ActionParams::UndoLastMerge { .. }
            | ActionParams::UndoGoal { .. }
            | ActionParams::HoldRetryHint { .. }
            | ActionParams::HoldRetryRoute { .. }
            | ActionParams::HoldEditCard { .. }
            | ActionParams::HoldAcceptReplan { .. }
            | ActionParams::HoldSkipCard { .. }
            | ActionParams::HoldOpenWorkspace { .. }
            | ActionParams::HoldWorkspaceDone { .. }
            | ActionParams::HoldAskAi { .. }
            | ActionParams::OneWayApprove { .. }
            | ActionParams::OneWayHold { .. }
            | ActionParams::HoldRetryGroup { .. }
            | ActionParams::GoalFollowup { .. }
            | ActionParams::GoalSetApprovalMode { .. }
            | ActionParams::GoalCancel { .. }
            | ActionParams::ProofOpen { .. }
            | ActionParams::TodoDismiss { .. }
            | ActionParams::BriefingMarkRead { .. }
            | ActionParams::SkillsConfirm { .. }
            | ActionParams::SkillSetExcluded { .. }
            | ActionParams::FeedbackSubmit { .. }
            | ActionParams::CliRecheck { .. }
            | ActionParams::CredConnect { .. }
            | ActionParams::GoalAcceptSingleJudge { .. }
            | ActionParams::OfferingEnable { .. }
            | ActionParams::OfferingDisable { .. } => true,
            ActionParams::ControlApply { .. }
            | ActionParams::SettingsSet { .. }
            | ActionParams::SettingsSetList { .. }
            | ActionParams::SettingsPin { .. } => self.control.is_some(),
            ActionParams::SettingsPromote { .. } => {
                self.control.is_some() && self.platform.is_some()
            }
            _ => false,
        }
    }

    /// Runs an action [`Self::runs`] admitted, or one a confirmation released.
    fn run(
        &self,
        conn: &mut Connection,
        req: &ActionRequest,
        live: Option<&LiveSettings>,
        running: i64,
        now: f64,
    ) -> Result<(ActionResponse, Vec<UxEventBody>), ()> {
        if let Some(done) = crate::control::act(conn, req, running, now) {
            return done.map(|r| (r, Vec::new())).map_err(drop);
        }
        if let Some(done) = self.phase0_action(conn, req, live, now) {
            return done.map(|r| (r, Vec::new()));
        }
        if let ActionParams::BlueprintHold { goal_id } = &req.params {
            return blueprint_hold_action(conn, req, goal_id);
        }
        if let ActionParams::LaunchHold {} = &req.params {
            return launch_hold_action(conn, req);
        }
        if !self.repository_intact(conn, req, now)? {
            return Ok((conflict_response(req), Vec::new()));
        }
        if let ActionParams::LandingApply {
            goal_id,
            target,
            branch,
        } = &req.params
        {
            let to = (*target, branch.as_deref());
            return self.landing_apply_action(conn, req, goal_id, to, now);
        }
        if let Some(done) = self.undo_action(conn, req, now) {
            return done;
        }
        if let Some(done) = self.hold_action(conn, req, now) {
            return done;
        }
        if one_way_card_id(&req.params).is_some() {
            return one_way_action(conn, req, now).map(|r| (r, Vec::new()));
        }
        if let ActionParams::OfferingEnable { offering_id }
        | ActionParams::OfferingDisable { offering_id } = &req.params
        {
            return offering_action(conn, req, offering_id, now).map(|r| (r, Vec::new()));
        }
        if let ActionParams::GoalAcceptSingleJudge { goal_id } = &req.params {
            return self
                .single_judge_action(conn, req, goal_id, now)
                .map(|r| (r, Vec::new()));
        }
        if let ActionParams::GoalCancel { goal_id } = &req.params {
            return self
                .goal_cancel_action(conn, req, goal_id, now)
                .map(|r| (r, Vec::new()));
        }
        if let ActionParams::GoalFollowup { goal_id } = &req.params {
            return self
                .goal_followup_action(conn, req, goal_id, now)
                .map(|r| (r, Vec::new()));
        }
        if let ActionParams::GoalSetApprovalMode { goal_id, mode } = &req.params {
            return goal_set_approval_mode_action(conn, req, goal_id, *mode, now)
                .map(|r| (r, Vec::new()));
        }
        if let ActionParams::ProofOpen { artifact_id } = &req.params {
            return self
                .proof_open_action(conn, req, artifact_id)
                .map(|r| (r, Vec::new()));
        }
        if let ActionParams::TodoDismiss { item_id } = &req.params {
            return self
                .todo_dismiss_action(conn, req, item_id, now)
                .map(|r| (r, Vec::new()));
        }
        if let ActionParams::BriefingMarkRead { briefing_id } = &req.params {
            return mark_briefing_read(conn, req, briefing_id, now).map(|r| (r, Vec::new()));
        }
        if let ActionParams::SkillsConfirm { skill_ids, sha256s } = &req.params {
            return self
                .confirm_skills_action(conn, req, skill_ids, sha256s, now)
                .map(|r| (r, Vec::new()));
        }
        if let ActionParams::SkillSetExcluded { skill_id, excluded } = &req.params {
            return set_skill_excluded_action(conn, req, skill_id, *excluded, now)
                .map(|r| (r, Vec::new()));
        }
        if let ActionParams::FeedbackSubmit { goal_id, text } = &req.params {
            return submit_feedback_action(conn, req, goal_id, text, now);
        }
        if let ActionParams::CliRecheck { harness } = &req.params {
            return Ok((
                self.cli_recheck_action(conn, req, harness, now)?,
                Vec::new(),
            ));
        }
        if let ActionParams::CredConnect { harness } = &req.params {
            return Ok((self.cred_connect_action(req, harness), Vec::new()));
        }
        if let Some(dir) = self.control() {
            if let ActionParams::SettingsPromote { step } = &req.params {
                return self
                    .promote_action(conn, dir, req, *step, now)
                    .map(|r| (r, Vec::new()));
            }
            if let Some(done) = crate::manager::apply::act(conn, dir, req, now) {
                return done.map(|r| (r, Vec::new())).map_err(drop);
            }
            if let Some(live) = live
                && let Some(done) = crate::manager::settings::act(conn, dir, req, live.live(), now)
            {
                return done.map(|r| (r, Vec::new())).map_err(drop);
            }
        }
        Ok((refused(req), Vec::new()))
    }

    /// A recovery choice made on its to-do row (§26.4), as the same choice without the row.
    /// `None` if the request names no row of a recovery menu. The row must be the one on
    /// screen now, for the goal or package request that `req` names.
    fn recovery_row(
        &self,
        req: &ActionRequest,
    ) -> Result<Option<ActionRequest>, Box<ActionResponse>> {
        if !matches!(
            req.params,
            ActionParams::BlueprintRevise { .. }
                | ActionParams::BlueprintExport {}
                | ActionParams::BlueprintCancel {}
                | ActionParams::PrepareFixAuto {}
                | ActionParams::PrepareRetry {}
                | ActionParams::PrepareBackToBlueprint {}
                | ActionParams::PrepareCancel {}
                | ActionParams::LaunchRevise { .. }
                | ActionParams::LaunchReplaceCards { .. }
                | ActionParams::ProofRerun { .. }
                | ActionParams::ProofFixCard { .. }
                | ActionParams::PackageDecide { .. }
        ) {
            return Ok(None);
        }
        let Some(item_id) = &req.item_id else {
            return Ok(None);
        };
        let (subject, kinds): (_, &[_]) = match req.params {
            ActionParams::ProofRerun { .. } | ActionParams::ProofFixCard { .. } => {
                (Kind::Goal, &[TodoKind::ProofFailed])
            }
            ActionParams::PackageDecide { .. } => {
                (Kind::PackageRequest, &[TodoKind::PackageRequest])
            }
            _ => (Kind::Goal, &[TodoKind::PrepFailed, TodoKind::PlanFailed]),
        };
        let of_row = req.target.as_ref().is_some_and(|t| {
            t.kind == subject
                && kinds
                    .iter()
                    .any(|k| *item_id == format!("{}:{}", k.as_str(), t.id))
        });
        if !of_row {
            return Err(Box::new(bad_request_response(req)));
        }
        if let Some(version) = req.expect.item_version {
            let current = lock(&self.feed).as_ref().and_then(|feed| {
                let rows = &feed.snapshot().todo.decide_now;
                rows.iter()
                    .find(|i| i.item_id == *item_id)
                    .map(|i| i.version)
            });
            if current != Some(version) {
                return Err(Box::new(crate::control::stale(req.request_id.clone())));
            }
        }
        let mut plain = req.clone();
        plain.item_id = None;
        plain.expect.item_version = None;
        Ok(Some(plain))
    }

    fn phase0_action(
        &self,
        conn: &mut Connection,
        req: &ActionRequest,
        live: Option<&LiveSettings>,
        now: f64,
    ) -> Option<Result<ActionResponse, ()>> {
        let plain = match self.recovery_row(req) {
            Ok(plain) => plain,
            Err(refused) => return Some(Ok(*refused)),
        };
        let req = plain.as_ref().unwrap_or(req);
        match &req.params {
            ActionParams::Phase0Start {
                text,
                attachments,
                folder_choice,
                approval_mode,
            } => Some(self.phase0_start_action(
                conn,
                req,
                text,
                attachments,
                folder_choice,
                // A start that names no mode takes the applied setting (§32.2).
                approval_mode.or_else(|| live.map(|l| l.policy.approval.default)),
                now,
            )),
            ActionParams::Phase0Answer {
                question_id,
                choice,
                free_text,
            } => Some(phase0_answer_action(
                conn,
                req,
                question_id,
                *choice,
                free_text.as_deref(),
                now,
            )),
            ActionParams::Phase0QuestionsDone {} => {
                Some(phase0_questions_done_action(conn, req, now))
            }
            ActionParams::Phase0Cancel {} => {
                Some(self.phase0_cancel_action(conn, req, &["intake", "questioning"], now))
            }
            ActionParams::BlueprintConfirm {} => Some(blueprint_confirm_action(conn, req, now)),
            ActionParams::BlueprintSet { field, value } => {
                Some(blueprint_change(conn, req, |conn, goal_id, shown| {
                    set_field(conn, goal_id, shown, (field, value), now)
                }))
            }
            ActionParams::BlueprintSetPlaybook { playbook } => {
                Some(blueprint_change(conn, req, |conn, goal_id, shown| {
                    let reason = message(MessageKey::PlaybookSignalPersonChose);
                    set_playbook(conn, goal_id, shown, *playbook, reason, now)
                }))
            }
            ActionParams::BlueprintRevise { text } => {
                Some(blueprint_revise_action(conn, req, text, now))
            }
            ActionParams::BlueprintExport {} => Some(blueprint_export_action(conn, req)),
            ActionParams::BlueprintReplace {
                base_version,
                toml,
                markdown,
            } => {
                Some(self.blueprint_replace_action(conn, req, (*base_version, toml, markdown), now))
            }
            ActionParams::BlueprintCancel {} => Some(self.blueprint_cancel_action(conn, req, now)),
            ActionParams::PrepareFixAuto {} => Some(phase0_step_action(
                conn,
                req,
                &["prep_failed"],
                |conn, goal| drive::fix_preparation(conn, goal, now),
            )),
            ActionParams::LaunchRevise { text } => Some(phase0_step_action(
                conn,
                req,
                &["planning", "launching"],
                |conn, goal| drive::revise_plan(conn, goal, text, now),
            )),
            ActionParams::LaunchReplaceCards {
                cards_json,
                base_hash,
            } => {
                let base = base_hash.as_deref();
                Some(self.launch_replace_cards_action(conn, req, cards_json, base, now))
            }
            ActionParams::PrepareRetry {} => Some(prepare_retry_action(conn, req, now)),
            ActionParams::PrepareBackToBlueprint {} => {
                Some(prepare_back_to_blueprint_action(conn, req, now))
            }
            ActionParams::PrepareCancel {} => {
                Some(self.phase0_cancel_action(conn, req, &["prep_failed"], now))
            }
            ActionParams::ProofRerun { bundle_id } => {
                Some(failed_proof_action(conn, req, bundle_id, |tx, bundle| {
                    gate::request_rerun(tx, bundle, now)
                }))
            }
            ActionParams::ProofFixCard { bundle_id } => {
                Some(failed_proof_action(conn, req, bundle_id, |tx, bundle| {
                    gate::request_fix(tx, bundle, now)
                }))
            }
            ActionParams::PackageDecide {
                request_id,
                decision,
            } => Some(package_decide_action(conn, req, request_id, decision, now)),
            ActionParams::LaunchNow {} => {
                Some(phase0_launch_action(conn, req, LaunchMode::Now, now))
            }
            ActionParams::LaunchSeedOnly {} => {
                Some(phase0_launch_action(conn, req, LaunchMode::SeedOnly, now))
            }
            _ => None,
        }
    }

    fn launch_replace_cards_action(
        &self,
        conn: &mut Connection,
        req: &ActionRequest,
        cards_json: &str,
        base_hash: Option<&str>,
        now: f64,
    ) -> Result<ActionResponse, ()> {
        let goal_id = match resolve_phase0_goal(conn, req, &["planning", "launching"], false)? {
            Ok(gid) => gid,
            Err(resp) => return Ok(resp),
        };
        if base_hash.is_some() {
            let shown = card_spec::plan(conn, &goal_id).map_err(drop)?;
            if shown.as_ref().map(|s| s.hash.as_str()) != base_hash {
                return Ok(crate::control::stale(req.request_id.clone()));
            }
        }
        let Some(goal) = orch_store::read::get_goal(conn, &goal_id).map_err(drop)? else {
            return Ok(not_found_response(req));
        };
        let Some(repo) = orch_store::work::get_repo(conn, &goal.repo_id).map_err(drop)? else {
            return Ok(not_found_response(req));
        };
        let git = canonical_of(&self.resolve_abs_state_root(conn)?, &repo)?;
        match crate::manager::planning::replace_cards(conn, &git, &goal_id, cards_json, now) {
            Ok(violations) if violations.is_empty() => Ok(done_with_goal_effect(req, goal_id)),
            Ok(violations) => Ok(violations_response(req, violations)),
            Err(crate::manager::engine::Error::Invalid(_)) => Ok(bad_request_response(req)),
            Err(_) => Err(()),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn phase0_start_action(
        &self,
        conn: &mut Connection,
        req: &ActionRequest,
        text: &str,
        attachments: &[AttachmentIn],
        folder_choice: &str,
        approval_mode: Option<ApprovalMode>,
        now: f64,
    ) -> Result<ActionResponse, ()> {
        if req.item_id.is_some()
            || req.expect.item_version.is_some()
            || req.expect.blueprint.is_some()
            || req.expect.merge_id.is_some()
            || !matches!(folder_choice, "here" | "subdir" | "git_init")
        {
            return Ok(bad_request_response(req));
        }
        if let Some(target) = &req.target
            && (target.kind != Kind::Repo
                || parse_canonical_id(&target.id, Some(Kind::Repo)).is_err())
        {
            return Ok(bad_request_response(req));
        }
        if orch_store::user_version(conn).map_err(drop)? < 4 {
            return Ok(refused(req));
        }
        let repo_id = if let Some(target) = &req.target {
            // One manager works on one repository: a goal elsewhere would never move.
            if self
                .repo
                .as_ref()
                .is_some_and(|served| *served != target.id)
            {
                return Ok(refused(req));
            }
            target.id.clone()
        } else if let Some(repo) = &self.repo {
            repo.clone()
        } else {
            let mut stmt = conn
                .prepare("SELECT id FROM repos ORDER BY created_at ASC, id ASC LIMIT 1")
                .map_err(drop)?;
            let mut rows = stmt.query([]).map_err(drop)?;
            let Some(row) = rows.next().map_err(drop)? else {
                return Ok(not_found_response(req));
            };
            row.get::<_, String>(0).map_err(drop)?
        };
        let Some(repo) = orch_store::work::get_repo(conn, &repo_id).map_err(drop)? else {
            return Ok(not_found_response(req));
        };
        let state_root = self.state_root.clone().or_else(|| {
            conn.path()
                .filter(|p| !p.is_empty())
                .and_then(|p| Path::new(p).parent().map(Path::to_path_buf))
        });
        let root_path = match state_root {
            Some(root) => root,
            None if attachments.is_empty() => PathBuf::from("."),
            None => return Err(()),
        };
        let mut folder = inspect_folder(&repo.source_path, &self.folder_guard);
        // Checked first: a start that is refused changes nothing in the person's folder.
        if let Err(err) = start_prompt(text, attachments) {
            return map_session_error(req, err);
        }
        let mut left_out = Vec::new();
        match (folder.kind, folder_choice) {
            (FolderKind::Plain, "git_init") => {
                let source = Path::new(&repo.source_path);
                match make_repository(source, self.folder_guard.home.as_deref()) {
                    Some(secrets) => left_out = secrets,
                    None => return Ok(refused(req)),
                }
            }
            (FolderKind::Plain, "subdir") => {
                // The canonical `main` of a repository that has one came from this folder.
                if ever_had_main(conn, &repo).map_err(drop)? {
                    return Ok(refused(req));
                }
                let repos = orch_store::work::list_repos(conn).map_err(drop)?;
                let known = |path: &Path| repos.iter().any(|r| Path::new(&r.source_path) == path);
                let Ok(made) = make_subfolder(Path::new(&repo.source_path), known) else {
                    return Ok(refused(req));
                };
                let path = made.to_str().ok_or(())?;
                move_into(conn, &repo, path, now).map_err(drop)?;
                folder = inspect_folder(path, &self.folder_guard);
            }
            (FolderKind::Plain, _) => return Ok(bad_request_response(req)),
            (FolderKind::Git, _) => {
                if let Some(seen) = &mut folder.default_branch {
                    *seen = follow_branch(conn, &repo, seen).map_err(drop)?;
                }
            }
            _ => {}
        }
        let started = start_session(
            conn,
            &root_path,
            &StartSessionRequest {
                repo_id: &repo.id,
                text,
                attachments,
                folder,
                approval_mode: approval_mode.unwrap_or(ApprovalMode::ReviewImportant),
                has_failing_tests: false,
            },
            now,
        );
        if let Ok((session, _)) = &started
            && !left_out.is_empty()
        {
            orch_store::write(conn, |tx| {
                drive::note_left_out(tx, &session.goal_id, &left_out, now)
            })
            .map_err(drop)?;
        }
        match started {
            Ok((session, _selection)) => Ok(ActionResponse {
                request_id: req.request_id.clone(),
                status: ActionStatus::Done,
                receipt: None,
                error: None,
                challenge: None,
                effects: vec![TargetRef {
                    kind: Kind::Goal,
                    id: session.goal_id.clone(),
                }],
                result: Some(ActionResult::Goal {
                    goal_id: session.goal_id,
                }),
            }),
            Err(err) => map_session_error(req, err),
        }
    }

    /// `goal_followup` (§25.6 `[3]`): opens screen 0 for the finished goal's repository as a
    /// draft goal without text. The next `phase0_start` there fills it.
    fn goal_followup_action(
        &self,
        conn: &mut Connection,
        req: &ActionRequest,
        goal_id: &str,
        now: f64,
    ) -> Result<ActionResponse, ()> {
        if parse_canonical_id(goal_id, Some(Kind::Goal)).is_err()
            || req.item_id.is_some()
            || req.expect.item_version.is_some()
            || req.expect.blueprint.is_some()
            || req.expect.merge_id.is_some()
            || req
                .target
                .as_ref()
                .is_some_and(|t| t.kind != Kind::Goal || t.id != goal_id)
        {
            return Ok(bad_request_response(req));
        }
        if orch_store::user_version(conn).map_err(drop)? < 4 {
            return Ok(refused(req));
        }
        let Some(goal) = orch_store::read::get_goal(conn, goal_id).map_err(drop)? else {
            return Ok(not_found_response(req));
        };
        let meta = orch_store::v4::get_goal_v4_meta(conn, goal_id).map_err(drop)?;
        if !meta.is_some_and(|m| matches!(m.phase.as_str(), "briefing" | "landed" | "done")) {
            return Ok(crate::control::stale(req.request_id.clone()));
        }
        let Some(repo) = orch_store::work::get_repo(conn, &goal.repo_id).map_err(drop)? else {
            return Ok(not_found_response(req));
        };
        let folder = inspect_folder(&repo.source_path, &self.folder_guard);
        match open_draft(conn, &repo.id, &folder, now) {
            Ok(goal_id) => {
                let mut response = done_with_goal_effect(req, goal_id.clone());
                response.result = Some(ActionResult::Goal { goal_id });
                Ok(response)
            }
            Err(err) => map_session_error(req, err),
        }
    }

    /// `proof_open` (§27.5): the picture's path for the screen to hand to the OS viewer.
    fn proof_open_action(
        &self,
        conn: &Connection,
        req: &ActionRequest,
        artifact_id: &str,
    ) -> Result<ActionResponse, ()> {
        if req.expect.blueprint.is_some() || req.expect.merge_id.is_some() {
            return Ok(bad_request_response(req));
        }
        let Some(root) = &self.state_root else {
            return Ok(refused(req));
        };
        match proof_picture(conn, root, artifact_id) {
            Ok(path) => {
                let Some(path) = path.to_str().map(str::to_owned) else {
                    return Ok(not_found_response(req));
                };
                let mut response = done_response(req);
                response.result = Some(ActionResult::ProofFilePath { path });
                Ok(response)
            }
            Err(ProofTextError::NotText) => Ok(bad_request_response(req)),
            Err(ProofTextError::NotFound) => Ok(not_found_response(req)),
            Err(ProofTextError::Store(_)) => Err(()),
        }
    }

    /// `todo_dismiss` (§27.5): hides an `fyi` row until it changes. The version recorded is
    /// the one the feed shows, so a row that moved on since the person saw it is `stale`.
    fn todo_dismiss_action(
        &self,
        conn: &mut Connection,
        req: &ActionRequest,
        item_id: &str,
        now: f64,
    ) -> Result<ActionResponse, ()> {
        if item_id.trim().is_empty()
            || req.item_id.as_deref().is_some_and(|id| id != item_id)
            || req.expect.blueprint.is_some()
            || req.expect.merge_id.is_some()
        {
            return Ok(bad_request_response(req));
        }
        let (version, decide) = {
            let feed = lock(&self.feed);
            let todo = feed.as_ref().map(|f| &f.snapshot().todo);
            let find = |rows: &[orch_contract::TodoItem]| {
                rows.iter()
                    .find(|i| i.item_id == item_id)
                    .map(|i| i.version)
            };
            (
                todo.and_then(|t| find(&t.fyi)),
                todo.is_some_and(|t| find(&t.decide_now).is_some()),
            )
        };
        let Some(version) = version else {
            return Ok(if decide {
                bad_request_response(req)
            } else {
                not_found_response(req)
            });
        };
        if req.expect.item_version.is_some_and(|v| v != version) {
            return Ok(crate::control::stale(req.request_id.clone()));
        }
        let version = u64::try_from(version).map_err(drop)?;
        orch_store::write(conn, |tx| {
            orch_store::v4::dismiss_todo(tx, item_id, version, now)
        })
        .map_err(drop)?;
        Ok(done_response(req))
    }

    fn landing_preflight_rejection(
        &self,
        conn: &Connection,
        req: &ActionRequest,
        goal_id: &str,
        target: LandingTarget,
        branch: Option<&str>,
    ) -> Result<Option<ActionResponse>, ()> {
        // Another branch is only for a landing on one, and only a name orch may have offered.
        let named =
            branch.is_none_or(|b| target == LandingTarget::Branch && is_goal_branch(goal_id, b));
        if !named
            || parse_canonical_id(goal_id, Some(Kind::Goal)).is_err()
            || req.expect.blueprint.is_some()
            || req.expect.merge_id.is_some()
        {
            return Ok(Some(crate::control::rejected(
                req.request_id.clone(),
                ErrorCode::BadRequest.as_str(),
                MessageKey::ErrorBadRequest,
            )));
        }
        if let Some(t) = &req.target
            && (t.kind != Kind::Goal || t.id != goal_id)
        {
            return Ok(Some(crate::control::rejected(
                req.request_id.clone(),
                ErrorCode::BadRequest.as_str(),
                MessageKey::ErrorBadRequest,
            )));
        }
        let expected_item = format!("landing_pending:{goal_id}");
        if let Some(item_id) = &req.item_id
            && item_id != &expected_item
        {
            return Ok(Some(crate::control::rejected(
                req.request_id.clone(),
                ErrorCode::BadRequest.as_str(),
                MessageKey::ErrorBadRequest,
            )));
        }
        if !matches!(target, LandingTarget::Branch | LandingTarget::Main) {
            return Ok(Some(refused(req)));
        }
        if let Some(expected_version) = req.expect.item_version
            && self.shown_version(&expected_item) != Some(expected_version)
        {
            return Ok(Some(crate::control::stale(req.request_id.clone())));
        }
        if orch_store::user_version(conn).map_err(drop)? < 4 {
            return Ok(Some(refused(req)));
        }
        let Some(goal) = orch_store::read::get_goal(conn, goal_id).map_err(drop)? else {
            return Ok(Some(crate::control::rejected(
                req.request_id.clone(),
                ErrorCode::NotFound.as_str(),
                MessageKey::ErrorNotFound,
            )));
        };
        let Some(repo) = orch_store::work::get_repo(conn, &goal.repo_id).map_err(drop)? else {
            return Ok(Some(crate::control::rejected(
                req.request_id.clone(),
                ErrorCode::NotFound.as_str(),
                MessageKey::ErrorNotFound,
            )));
        };
        if target == LandingTarget::Main && repo.default_branch.trim().is_empty() {
            return Ok(Some(crate::control::rejected(
                req.request_id.clone(),
                ErrorCode::BadRequest.as_str(),
                MessageKey::ErrorBadRequest,
            )));
        }
        // A goal that one model was let write and judge goes to a branch, with a person there,
        // also when another model is back since (§23.1, §27.5).
        let alone = orch_store::v4::single_judges(conn).map_err(drop)?;
        if alone.contains_key(goal_id) && (target != LandingTarget::Branch || unattended(conn)) {
            return Ok(Some(crate::control::rejected(
                req.request_id.clone(),
                ErrorCode::Refused.as_str(),
                MessageKey::ErrorSingleJudge,
            )));
        }
        let phase: Option<String> = conn
            .query_row("SELECT phase FROM goals WHERE id = ?1", [goal_id], |r| {
                r.get(0)
            })
            .map_err(drop)?;
        if !matches!(phase.as_deref(), Some("briefing" | "seed_only" | "done")) {
            return Ok(Some(crate::control::rejected(
                req.request_id.clone(),
                ErrorCode::Conflict.as_str(),
                MessageKey::ErrorConflict,
            )));
        }
        self.checks_refusal(conn, req, Some(&goal.repo_id))
    }

    /// Whether a person may still be looking at a confirmation.
    pub(crate) fn confirming(&self, now: f64) -> bool {
        lock(&self.gate).open(now) > 0
    }

    /// The version of the to-do row `item_id` in the snapshot the screens have.
    pub(crate) fn shown_version(&self, item_id: &str) -> Option<i64> {
        let feed = lock(&self.feed);
        let todo = &feed.as_ref()?.snapshot().todo;
        todo.fyi
            .iter()
            .chain(&todo.decide_now)
            .find(|item| item.item_id == item_id)
            .map(|item| item.version)
    }

    /// The answer of a `goal_accept_single_judge` that does nothing. The question has to be
    /// there: a card of the goal waits because no other model can judge it.
    fn single_judge_rejection(
        &self,
        conn: &Connection,
        req: &ActionRequest,
        goal_id: &str,
        now: f64,
    ) -> Result<Option<ActionResponse>, ()> {
        let expected_item = format!("{}:{goal_id}", TodoKind::NoCrossVerifier.as_str());
        if parse_canonical_id(goal_id, Some(Kind::Goal)).is_err()
            || req.expect.blueprint.is_some()
            || req.expect.merge_id.is_some()
            || req.item_id.as_ref().is_some_and(|id| *id != expected_item)
            || req
                .target
                .as_ref()
                .is_some_and(|t| t.kind != Kind::Goal || t.id != goal_id)
        {
            return Ok(Some(bad_request_response(req)));
        }
        if unattended(conn) {
            return Ok(Some(crate::control::rejected(
                req.request_id.clone(),
                ErrorCode::Refused.as_str(),
                MessageKey::ErrorSingleJudge,
            )));
        }
        let accepted = orch_store::v4::single_judges(conn).map_err(drop)?;
        if accepted.contains_key(goal_id) {
            return Ok(Some(done_response(req)));
        }
        if req.expect.item_version.is_some()
            && req.expect.item_version != self.shown_version(&expected_item)
        {
            return Ok(Some(crate::control::stale(req.request_id.clone())));
        }
        let stalls = crate::manager::stall::stalls(conn, now).map_err(drop)?;
        let cards = orch_store::read::list_card_heads(conn).map_err(drop)?;
        let asked = cards.iter().any(|c| {
            c.goal_id == goal_id
                && stalls
                    .get(&c.id)
                    .is_some_and(|s| s.why == Stall::NoCrossVerifier)
        });
        Ok((!asked).then(|| conflict_response(req)))
    }

    /// The answer of a `one_way_approve` or `one_way_hold` that does nothing: a malformed
    /// request, or one about a row the person was not shown as it is now (§27.5).
    fn one_way_rejection(
        &self,
        conn: &Connection,
        req: &ActionRequest,
        card_id: &str,
    ) -> Result<Option<ActionResponse>, ()> {
        let of_row = |kind: TodoKind| {
            let id = format!("{}:{card_id}", kind.as_str());
            req.item_id.as_ref() == Some(&id)
        };
        let approves = matches!(req.params, ActionParams::OneWayApprove { .. });
        if parse_canonical_id(card_id, Some(Kind::Card)).is_err()
            || req.expect.blueprint.is_some()
            || req.expect.merge_id.is_some()
            || !(of_row(TodoKind::OneWayReview) || approves && of_row(TodoKind::Unhold))
            || req
                .target
                .as_ref()
                .is_some_and(|t| t.kind != Kind::Card || t.id != card_id)
        {
            return Ok(Some(bad_request_response(req)));
        }
        let Some(card) = orch_store::read::get_card(conn, card_id).map_err(drop)? else {
            return Ok(Some(not_found_response(req)));
        };
        let stale = self.row_moved(req) || of_row(TodoKind::Unhold) != oneway::held(&card);
        Ok(stale.then(|| crate::control::stale(req.request_id.clone())))
    }

    fn single_judge_action(
        &self,
        conn: &mut Connection,
        req: &ActionRequest,
        goal_id: &str,
        now: f64,
    ) -> Result<ActionResponse, ()> {
        if let Some(rejection) = self.single_judge_rejection(conn, req, goal_id, now)? {
            return Ok(rejection);
        }
        orch_store::write(conn, |tx| {
            orch_store::v4::accept_single_judge(tx, goal_id, "human", now)
        })
        .map_err(drop)?;
        Ok(done_with_goal_effect(req, goal_id.to_owned()))
    }

    /// `goal_cancel` (§27.5). Its cards that are worked on now end in the steps after this one.
    fn goal_cancel_action(
        &self,
        conn: &mut Connection,
        req: &ActionRequest,
        goal_id: &str,
        now: f64,
    ) -> Result<ActionResponse, ()> {
        if let Some(rejection) = goal_cancel_rejection(conn, req, goal_id)? {
            return Ok(rejection);
        }
        let Some(ended) = cancel::cancel_goal(conn, goal_id, now).map_err(drop)? else {
            return Ok(conflict_response(req));
        };
        // The goal is cancelled whether or not this works.
        let _ = self.drop_ended(conn, goal_id, &ended);
        Ok(ActionResponse {
            status: ActionStatus::Accepted,
            ..done_with_goal_effect(req, goal_id.to_owned())
        })
    }

    fn drop_ended(&self, conn: &Connection, goal_id: &str, cards: &[String]) -> Result<(), ()> {
        let goal = orch_store::read::get_goal(conn, goal_id)
            .map_err(drop)?
            .ok_or(())?;
        let repo = orch_store::work::get_repo(conn, &goal.repo_id)
            .map_err(drop)?
            .ok_or(())?;
        let git = canonical_of(&self.resolve_abs_state_root(conn)?, &repo)?;
        cancel::drop_snapshots(conn, &git, cards);
        Ok(())
    }

    fn landing_confirm_label(
        &self,
        conn: &Connection,
        goal_id: &str,
        target: LandingTarget,
        branch: Option<&str>,
    ) -> Result<Option<MessageRef>, ()> {
        let mut start = Start::of(conn, goal_id, &self.folder_guard)
            .map_err(drop)?
            .ok_or(())?;
        if let Some(branch) = branch {
            start = start.on(conn, branch).map_err(drop)?;
        }
        let count = if start.filled_up {
            first_commit_count(Path::new(&start.repo.canonical_path))
        } else {
            preview_landing_commit_count(&start.request(target, &self.folder_guard))
        };
        let Some(commits) = count.map(|n| i64::try_from(n).unwrap_or(i64::MAX)) else {
            return Ok(None);
        };
        let mut args = BTreeMap::new();
        args.insert("commits".to_owned(), Scalar::Int(commits));
        match target {
            LandingTarget::Branch => {
                args.insert("ref".to_owned(), Scalar::Str(start.branch));
                Ok(Some(MessageRef {
                    key: MessageKey::ConfirmLandingBranch,
                    args,
                    text_args: BTreeMap::new(),
                }))
            }
            LandingTarget::Main => {
                let mut text_args = BTreeMap::new();
                text_args.insert(
                    "branch".to_owned(),
                    DisplayText::new(start.repo.default_branch, TextOrigin::Human),
                );
                Ok(Some(MessageRef {
                    key: MessageKey::ConfirmLandingMain,
                    args,
                    text_args,
                }))
            }
            _ => Err(()),
        }
    }

    fn landing_apply_action(
        &self,
        conn: &mut Connection,
        req: &ActionRequest,
        goal_id: &str,
        (target, branch): (LandingTarget, Option<&str>),
        now: f64,
    ) -> Result<(ActionResponse, Vec<UxEventBody>), ()> {
        if let Some(rejection) =
            self.landing_preflight_rejection(conn, req, goal_id, target, branch)?
        {
            return Ok((rejection, Vec::new()));
        }
        let guard = &self.folder_guard;
        let Some(mut start) = Start::of(conn, goal_id, guard).map_err(drop)? else {
            return Ok((not_found_response(req), Vec::new()));
        };
        if let Some(branch) = branch {
            start = start.on(conn, branch).map_err(drop)?;
        }
        let folder = Path::new(&start.repo.source_path);
        let (end, events) =
            if start.filled_up && !begin_repository(folder, &start.repo.default_branch) {
                let why = LandingError::GitFailed("git init of the folder failed");
                (End::Refused(why), Vec::new())
            } else {
                finish::land(conn, &start, target, guard, now).map_err(drop)?
            };
        let rejected = |code: ErrorCode, key| {
            crate::control::rejected(req.request_id.clone(), code.as_str(), key)
        };
        let response = match end {
            End::Landed => crate::control::done(req.request_id.clone()),
            End::Refused(LandingError::UnsupportedTarget) => refused(req),
            End::Refused(LandingError::InvalidGoalId | LandingError::InvalidDefaultBranch) => {
                rejected(ErrorCode::BadRequest, MessageKey::ErrorBadRequest)
            }
            End::BranchMoved
            | End::Refused(
                LandingError::InvalidRepository(_)
                | LandingError::GitFailed(_)
                | LandingError::NoAnswer { .. },
            ) => rejected(ErrorCode::Conflict, MessageKey::ErrorConflict),
        };
        Ok((response, events))
    }

    /// Whether the canonical repository a landing or an undo works on is the one last accepted.
    /// One that is not is a stop, and only the person's resume lets either go on (§7.1).
    fn repository_intact(
        &self,
        conn: &mut Connection,
        req: &ActionRequest,
        now: f64,
    ) -> Result<bool, ()> {
        let Some(repo_id) = Self::repository_of(conn, req)? else {
            return Ok(true);
        };
        self.canonical_intact(conn, &repo_id, now)
    }

    fn canonical_intact(&self, conn: &mut Connection, repo_id: &str, now: f64) -> Result<bool, ()> {
        let Some(repo) = orch_store::work::get_repo(conn, repo_id).map_err(drop)? else {
            return Ok(true);
        };
        let gitconfig = self.resolve_abs_state_root(conn)?.join("gitconfig");
        let git = Git::new(&gitconfig, GitOptions::default()).map_err(drop)?;
        let canonical = Canonical::new(git, Path::new(&repo.canonical_path));
        crate::manager::repository_intact(conn, &canonical, repo_id, now).map_err(drop)
    }

    /// The repository whose `main` a landing or an undo uses, if the request names one.
    fn repository_of(conn: &Connection, req: &ActionRequest) -> Result<Option<String>, ()> {
        match &req.params {
            ActionParams::UndoLastMerge {
                goal_id: Some(gid), ..
            }
            | ActionParams::UndoGoal { goal_id: gid }
            | ActionParams::LandingApply { goal_id: gid, .. } => {
                Ok(orch_store::read::get_goal(conn, gid)
                    .map_err(drop)?
                    .map(|g| g.repo_id))
            }
            ActionParams::UndoLastMerge {
                repo_id: Some(rid), ..
            } => Ok(Some(rid.clone())),
            _ => Ok(None),
        }
    }

    fn undo_preflight_rejection(
        &self,
        conn: &Connection,
        req: &ActionRequest,
    ) -> Result<Option<ActionResponse>, ()> {
        if let Some(rejection) = undo_preflight_rejection(conn, req)? {
            return Ok(Some(rejection));
        }
        let Some(repo_id) = Self::repository_of(conn, req)? else {
            return Ok(Some(refused(req)));
        };
        if self.undo_checks(conn, &repo_id)?.is_none() {
            return Ok(Some(no_undo_checks(req)));
        }
        self.checks_refusal(conn, req, Some(&repo_id))
    }

    fn undo_action(
        &self,
        conn: &mut Connection,
        req: &ActionRequest,
        now: f64,
    ) -> Option<Result<(ActionResponse, Vec<UxEventBody>), ()>> {
        match &req.params {
            ActionParams::UndoLastMerge { .. } => Some(self.undo_last_merge_action(conn, req, now)),
            ActionParams::UndoGoal { goal_id } => {
                Some(self.undo_goal_action(conn, req, goal_id, now))
            }
            _ => None,
        }
    }

    fn undo_last_merge_action(
        &self,
        conn: &mut Connection,
        req: &ActionRequest,
        now: f64,
    ) -> Result<(ActionResponse, Vec<UxEventBody>), ()> {
        let (goal_id, expected_merge_id) = match resolve_undo_last_merge_target(conn, req)? {
            Ok(target) => target,
            Err(resp) => return Ok((resp, Vec::new())),
        };
        let Some(goal) = orch_store::read::get_goal(conn, &goal_id).map_err(drop)? else {
            return Ok((not_found_response(req), Vec::new()));
        };
        let Some(repo) = orch_store::work::get_repo(conn, &goal.repo_id).map_err(drop)? else {
            return Ok((not_found_response(req), Vec::new()));
        };
        if let Some(refusal) = self.checks_refusal(conn, req, Some(&goal.repo_id))? {
            return Ok((refusal, Vec::new()));
        }
        let Some(checks) = self.undo_checks(conn, &goal.repo_id)? else {
            return Ok((no_undo_checks(req), Vec::new()));
        };
        let canonical = PathBuf::from(&repo.canonical_path);
        let source = PathBuf::from(&repo.source_path);
        let guard = &self.folder_guard;
        match prepare_undo_last_merge(
            conn,
            &canonical,
            Some(&source),
            guard,
            &goal_id,
            &expected_merge_id,
        ) {
            Ok(Ok(ready)) => {
                let job = Job::UndoLast {
                    ready,
                    canonical,
                    source,
                };
                self.accept_undo(req, job, checks)
            }
            Ok(Err(UndoLastOutcome::Conflict { merge_id, card_id })) => Ok((
                undo_conflict(req, card_id),
                vec![UxEventBody::Undo {
                    goal_id,
                    merge_id,
                    state: "conflict".to_owned(),
                }],
            )),
            Ok(Err(UndoLastOutcome::LandingBlocked { branch, reason })) => {
                let why = Refusal::LandingBlocked { branch, reason };
                Ok(refuse_undo(conn, req, &goal_id, &goal.repo_id, &why, now))
            }
            Ok(Err(UndoLastOutcome::MainMoved)) => {
                let why = Refusal::MainMoved;
                Ok(refuse_undo(conn, req, &goal_id, &goal.repo_id, &why, now))
            }
            Ok(Err(_)) => Ok((crate::control::stale(req.request_id.clone()), Vec::new())),
            Err(error) => undo_error(req, &error),
        }
    }

    fn undo_goal_action(
        &self,
        conn: &mut Connection,
        req: &ActionRequest,
        goal_id: &str,
        now: f64,
    ) -> Result<(ActionResponse, Vec<UxEventBody>), ()> {
        if let Some(rejection) = self.undo_preflight_rejection(conn, req)? {
            return Ok((rejection, Vec::new()));
        }
        let Some(goal) = orch_store::read::get_goal(conn, goal_id).map_err(drop)? else {
            return Ok((not_found_response(req), Vec::new()));
        };
        let Some(repo) = orch_store::work::get_repo(conn, &goal.repo_id).map_err(drop)? else {
            return Ok((not_found_response(req), Vec::new()));
        };
        let Some(checks) = self.undo_checks(conn, &goal.repo_id)? else {
            return Ok((no_undo_checks(req), Vec::new()));
        };
        let canonical = PathBuf::from(&repo.canonical_path);
        let source = PathBuf::from(&repo.source_path);
        match prepare_undo_goal(conn, &canonical, Some(&source), &self.folder_guard, goal_id) {
            Ok(Ok(ready)) => {
                let job = Job::UndoGoal {
                    ready,
                    canonical,
                    source,
                };
                self.accept_undo(req, job, checks)
            }
            Ok(Err(UndoGoalOutcome::Stale)) => {
                Ok((crate::control::stale(req.request_id.clone()), Vec::new()))
            }
            Ok(Err(UndoGoalOutcome::LandingBlocked { branch, reason })) => {
                let why = Refusal::LandingBlocked { branch, reason };
                Ok(refuse_undo(conn, req, goal_id, &goal.repo_id, &why, now))
            }
            Ok(Err(UndoGoalOutcome::MainMoved)) => {
                let why = Refusal::MainMoved;
                Ok(refuse_undo(conn, req, goal_id, &goal.repo_id, &why, now))
            }
            Ok(Err(UndoGoalOutcome::Conflict {
                card_id: Some(card_id),
                ..
            })) => Ok((undo_conflict(req, card_id), Vec::new())),
            Ok(Err(_)) => Ok((undo_in_progress(req), Vec::new())),
            Err(error) => undo_error(req, &error),
        }
    }

    /// The answer of a `hold_retry_group` that does nothing. The cards are those of the row the
    /// person saw, still held for its cause (§27.5).
    fn hold_group_rejection(
        &self,
        req: &ActionRequest,
        card_ids: &[String],
    ) -> Option<ActionResponse> {
        let named = card_ids.first().is_some_and(|first| {
            req.item_id.as_ref() == Some(&format!("{}:{first}", TodoKind::Unhold.as_str()))
                && req
                    .target
                    .as_ref()
                    .is_none_or(|t| t.kind == Kind::Card && t.id == *first)
        });
        if !named
            || req.expect.item_version.is_none()
            || req.expect.blueprint.is_some()
            || req.expect.merge_id.is_some()
        {
            return Some(bad_request_response(req));
        }
        let shown = self.decide_now().into_iter().any(|row| {
            Some(&row.item_id) == req.item_id.as_ref()
                && Some(row.version) == req.expect.item_version
                && row.covers.as_deref() == Some(card_ids)
        });
        (!shown).then(|| crate::control::stale(req.request_id.clone()))
    }

    fn hold_preflight_rejection(
        &self,
        conn: &Connection,
        req: &ActionRequest,
    ) -> Result<Option<ActionResponse>, ()> {
        let Some(card_id) = hold_card_id(&req.params) else {
            return Ok(None);
        };
        if parse_canonical_id(card_id, Some(Kind::Card)).is_err()
            || req.expect.blueprint.is_some()
            || req.expect.merge_id.is_some()
        {
            return Ok(Some(bad_request_response(req)));
        }
        if let Some(target) = &req.target
            && (target.kind != Kind::Card || target.id != card_id)
        {
            return Ok(Some(bad_request_response(req)));
        }
        let expected_item = format!("unhold:{card_id}");
        match &req.item_id {
            Some(id) if id != &expected_item => return Ok(Some(bad_request_response(req))),
            None if req.expect.item_version.is_some() => {
                return Ok(Some(bad_request_response(req)));
            }
            _ => {}
        }
        match &req.params {
            ActionParams::HoldRetryHint { hint, .. }
                if hint.trim().is_empty() || hint.chars().count() > MAX_HINT_CHARS =>
            {
                return Ok(Some(bad_request_response(req)));
            }
            ActionParams::HoldRetryRoute { offering_id, .. } if offering_id.trim().is_empty() => {
                return Ok(Some(bad_request_response(req)));
            }
            ActionParams::HoldEditCard { card_json, .. }
                if card_json.len() > MAX_CARD_JSON_BYTES
                    || !serde_json::from_str::<Value>(card_json).is_ok_and(|v| v.is_object()) =>
            {
                return Ok(Some(bad_request_response(req)));
            }
            _ => {}
        }
        if let Some(expected_version) = req.expect.item_version {
            let current_version = lock(&self.feed).as_ref().and_then(|feed| {
                let todo = &feed.snapshot().todo;
                todo.decide_now
                    .iter()
                    .chain(&todo.fyi)
                    .find(|item| item.item_id == expected_item)
                    .map(|item| item.version)
            });
            if current_version != Some(expected_version) {
                return Ok(Some(crate::control::stale(req.request_id.clone())));
            }
        }
        let Some(card) = orch_store::read::get_card(conn, card_id).map_err(drop)? else {
            return Ok(Some(not_found_response(req)));
        };
        if card.state != "held" {
            return Ok(Some(crate::control::stale(req.request_id.clone())));
        }
        match &req.params {
            ActionParams::HoldRetryRoute { offering_id, .. } => {
                let row: Option<(String, i64, i64)> = conn
                    .query_row(
                        "SELECT model_vendor, in_config, disabled FROM offerings WHERE id = ?1",
                        [offering_id],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .ok();
                let Some((vendor, in_config, disabled)) = row else {
                    return Ok(Some(bad_request_response(req)));
                };
                if in_config == 0 || disabled != 0 {
                    return Ok(Some(bad_request_response(req)));
                }
                let stops = orch_store::read::active_stops(conn).map_err(drop)?;
                let stopped = stops.iter().any(|s| {
                    (s.scope == "offering" && s.target.as_deref() == Some(offering_id))
                        || (s.scope == "vendor" && s.target.as_deref() == Some(vendor.as_str()))
                });
                let other_role = crate::manager::apply::card_routes(conn, &card.kind)
                    .is_some_and(|routes| routes.iter().all(|o| o.id != *offering_id));
                if stopped || other_role {
                    return Ok(Some(bad_request_response(req)));
                }
            }
            ActionParams::HoldEditCard {
                base_hash: Some(base),
                ..
            } => {
                let shown = card_spec::card(conn, card_id).map_err(drop)?;
                if shown.is_none_or(|s| s.hash != *base) {
                    return Ok(Some(crate::control::stale(req.request_id.clone())));
                }
            }
            ActionParams::HoldAcceptReplan { .. } => {
                if orch_store::user_version(conn).map_err(drop)? < 4 {
                    return Ok(Some(bad_request_response(req)));
                }
                let report = crate::hold_actions::premise_report(conn, card_id).map_err(drop)?;
                if report.is_none_or(|p| p.replan.is_none()) {
                    return Ok(Some(bad_request_response(req)));
                }
            }
            ActionParams::HoldWorkspaceDone {
                note: Some(note), ..
            } if note.chars().count() > ActionParams::WORKSPACE_NOTE_MAX_CHARS => {
                return Ok(Some(bad_request_response(req)));
            }
            // Nothing changed on the screen: there is no folder with a fix in it yet.
            ActionParams::HoldWorkspaceDone { .. }
                if !folder_open(conn, card_id).map_err(drop)? =>
            {
                let why = message(MessageKey::HoldWorkspaceNoChanges);
                return Ok(Some(refused_for(req, ErrorCode::Conflict, why)));
            }
            _ => {}
        }
        self.checks_refusal(conn, req, None)
    }

    fn hold_action(
        &self,
        conn: &mut Connection,
        req: &ActionRequest,
        now: f64,
    ) -> Option<Result<(ActionResponse, Vec<UxEventBody>), ()>> {
        if !is_hold_action(&req.params) {
            return None;
        }
        if let ActionParams::HoldRetryGroup { card_ids } = &req.params {
            let answer = match self.hold_group_rejection(req, card_ids) {
                Some(rejection) => Ok(rejection),
                None => match retry_group(conn, card_ids, now) {
                    Ok(true) => Ok(done_response(req)),
                    Ok(false) => Ok(crate::control::stale(req.request_id.clone())),
                    Err(_) => Err(()),
                },
            };
            return Some(answer.map(|r| (r, Vec::new())));
        }
        if let ActionParams::HoldWorkspaceDone { card_id, note } = &req.params {
            return Some(self.workspace_done_action(conn, req, card_id, note.as_deref(), now));
        }
        Some(
            self.execute_hold_action(conn, req, now)
                .map(|r| (r, Vec::new())),
        )
    }

    fn execute_hold_action(
        &self,
        conn: &mut Connection,
        req: &ActionRequest,
        now: f64,
    ) -> Result<ActionResponse, ()> {
        if let Some(rejection) = self.hold_preflight_rejection(conn, req)? {
            return Ok(rejection);
        }
        if let ActionParams::HoldAskAi { card_id } = &req.params {
            // The model is asked in a step of the manager, which a full stop has ended.
            if crate::control::has_full_stop(conn).map_err(drop)? {
                return Ok(refused(req));
            }
            crate::cause_ask::ask(conn, card_id, now).map_err(drop)?;
            return Ok(ActionResponse {
                status: ActionStatus::Accepted,
                ..crate::control::done(req.request_id.clone())
            });
        }
        let outcome = match &req.params {
            ActionParams::HoldRetryHint { card_id, hint } => {
                retry_with_hint(conn, card_id, hint, now)
            }
            ActionParams::HoldRetryRoute {
                card_id,
                offering_id,
            } => retry_with_route(conn, card_id, offering_id, now),
            ActionParams::HoldEditCard {
                card_id,
                card_json,
                base_hash,
            } => edit_card(conn, card_id, card_json, base_hash.is_some(), now),
            ActionParams::HoldAcceptReplan { card_id } => accept_replan(conn, card_id, now),
            ActionParams::HoldSkipCard { card_id } => skip_card(conn, card_id, now),
            ActionParams::HoldOpenWorkspace { card_id } => {
                self.open_human_workspace(conn, card_id, now)?
            }
            _ => return Ok(refused(req)),
        };
        hold_answer(req, outcome)
    }

    fn workspace_done_action(
        &self,
        conn: &mut Connection,
        req: &ActionRequest,
        card_id: &str,
        note: Option<&str>,
        now: f64,
    ) -> Result<(ActionResponse, Vec<UxEventBody>), ()> {
        if let Some(rejection) = self.hold_preflight_rejection(conn, req)? {
            return Ok((rejection, Vec::new()));
        }
        match self.finish_human_workspace(conn, req, card_id, note, now)? {
            Finish::Now(outcome) => Ok((hold_answer(req, outcome)?, Vec::new())),
            Finish::Refused(why) => Ok((refused_for(req, ErrorCode::Conflict, why), Vec::new())),
            Finish::Accepted(answer) => Ok(*answer),
        }
    }

    fn resolve_abs_state_root(&self, conn: &Connection) -> Result<PathBuf, ()> {
        let base = self.state_root.clone().or_else(|| {
            conn.path()
                .filter(|p| !p.is_empty())
                .and_then(|p| Path::new(p).parent().map(Path::to_path_buf))
        });
        let Some(root) = base else {
            return Err(());
        };
        if root.is_absolute() {
            Ok(root)
        } else {
            Ok(std::env::current_dir().map_err(drop)?.join(root))
        }
    }

    fn phase0_cancel_action(
        &self,
        conn: &mut Connection,
        req: &ActionRequest,
        allowed_phases: &[&str],
        now: f64,
    ) -> Result<ActionResponse, ()> {
        match resolve_phase0_goal(conn, req, allowed_phases, false)? {
            Ok(goal_id) => self.cancel_goal(conn, req, goal_id, now),
            Err(resp) => Ok(resp),
        }
    }

    /// `blueprint_replace`: the edited files as the next version (§25.2).
    fn blueprint_replace_action(
        &self,
        conn: &mut Connection,
        req: &ActionRequest,
        (base, toml, markdown): (i64, &str, &str),
        now: f64,
    ) -> Result<ActionResponse, ()> {
        let shown = match shown_blueprint(conn, req)? {
            Ok(bp) => bp,
            Err(resp) => return Ok(resp),
        };
        let id = shown.goal_id;
        let paths = StatePaths::new(self.resolve_abs_state_root(conn)?);
        match crate::manager::planning::replace_design(conn, &paths, &id, base, toml, markdown, now)
        {
            Ok(None) => Ok(crate::control::stale(req.request_id.clone())),
            Ok(Some(Err(violations))) => Ok(violations_response(req, violations)),
            // A saved design that breaks a rule shows it on screen 1 and cannot be confirmed.
            Ok(Some(Ok(saved))) => Ok(ActionResponse {
                result: (!saved.violations.is_empty()).then_some(ActionResult::Violations {
                    violations: saved.violations,
                }),
                ..done_with_goal_effect(req, id)
            }),
            Err(crate::manager::engine::Error::Invalid(_)) => Ok(bad_request_response(req)),
            Err(_) => Err(()),
        }
    }

    fn blueprint_cancel_action(
        &self,
        conn: &mut Connection,
        req: &ActionRequest,
        now: f64,
    ) -> Result<ActionResponse, ()> {
        match blueprint_cancel_preflight(conn, req)? {
            Ok(goal_id) => self.cancel_goal(conn, req, goal_id, now),
            Err(resp) => Ok(resp),
        }
    }

    fn cancel_goal(
        &self,
        conn: &mut Connection,
        req: &ActionRequest,
        goal_id: String,
        now: f64,
    ) -> Result<ActionResponse, ()> {
        match cancel_session(conn, &goal_id, now) {
            Ok(()) => {
                // The goal is cancelled whether or not this works: the next preparation goes on
                // from whatever `main` it finds.
                let _ = self.empty_unused_canonical(conn, &goal_id);
                Ok(done_with_goal_effect(req, goal_id))
            }
            Err(err) => map_session_error(req, err),
        }
    }

    /// A cancelled preparation leaves nothing in the canonical repository when only it used
    /// that (§25.3). The person's folder is not touched.
    fn empty_unused_canonical(&self, conn: &Connection, goal_id: &str) -> Result<(), ()> {
        let goal = orch_store::read::get_goal(conn, goal_id)
            .map_err(drop)?
            .ok_or(())?;
        let repo = orch_store::work::get_repo(conn, &goal.repo_id)
            .map_err(drop)?
            .ok_or(())?;
        let used: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM goals WHERE repo_id = ?1 AND phase NOT IN \
                 ('intake', 'questioning', 'blueprint', 'cancelled')) \
                 OR EXISTS(SELECT 1 FROM attempts JOIN cards ON cards.id = attempts.card_id \
                 WHERE cards.repo_id = ?1)",
                [&repo.id],
                |r| r.get(0),
            )
            .map_err(drop)?;
        let root = self.resolve_abs_state_root(conn)?;
        let path = Path::new(&repo.canonical_path)
            .canonicalize()
            .map_err(drop)?;
        let own = root.join("repos").canonicalize().map_err(drop)?;
        if used || path.parent() != Some(&own) {
            return Ok(());
        }
        let git = Git::new(&root.join("gitconfig"), GitOptions::default()).map_err(drop)?;
        let canonical = Canonical::new(git, &path);
        let _lock = canonical.lock(Duration::from_secs(1)).map_err(drop)?;
        if !canonical.list_refs("refs").map_err(drop)?.is_empty() {
            canonical.empty().map_err(drop)?;
        }
        Ok(())
    }

    fn open_human_workspace(
        &self,
        conn: &mut Connection,
        card_id: &str,
        now: f64,
    ) -> Result<Result<HoldActionOutcome, HoldActionError>, ()> {
        let Some(card) = orch_store::read::get_card(conn, card_id).map_err(drop)? else {
            return Ok(Ok(HoldActionOutcome::NotFound));
        };
        if card.state != "held" {
            return Ok(Ok(HoldActionOutcome::Stale));
        }
        let Some(repo) = orch_store::work::get_repo(conn, &card.repo_id).map_err(drop)? else {
            return Ok(Ok(HoldActionOutcome::NotFound));
        };
        let abs_root = self.resolve_abs_state_root(conn)?;
        let canonical = canonical_of(&abs_root, &repo)?;
        let last = orch_store::read::list_attempts_for_card(conn, card_id)
            .map_err(drop)?
            .pop();
        let (base_sha, start_tree) = match &last {
            Some(attempt) => (attempt.base_sha.clone(), attempt.start_tree.clone()),
            None => {
                let main_sha = canonical.rev_parse("refs/heads/main").map_err(drop)?;
                let main_tree = canonical.tree_of(&main_sha).map_err(drop)?;
                (main_sha, main_tree)
            }
        };
        let submitted = last
            .as_ref()
            .and_then(|a| a.result_tree.as_deref())
            .filter(|t| !t.trim().is_empty());
        let record = orch_store::read::kv_get(conn, &workspace_kv_key(card_id)).map_err(drop)?;
        let recorded = |name: &str| record.as_ref()?.get(name)?.as_str();
        // What the person was told when the folder was made.
        let put_back: Vec<String> = record
            .as_ref()
            .and_then(|r| r.get("put_back")?.as_array())
            .into_iter()
            .flatten()
            .filter_map(|path| path.as_str().map(str::to_owned))
            .collect();
        // An attempt by hand was made in the folder of the record. What a person changed still
        // counts from the worker's tree that folder was first filled with.
        let by_hand = last.as_ref().is_some_and(|a| a.offering_id == "human");
        let mut source = WorkspaceSource {
            base_sha: Some(&base_sha),
            start_tree: Some(&start_tree),
            source_tree: recorded("source_tree").filter(|_| by_hand),
            attempt: if by_hand {
                recorded("source_attempt")
            } else {
                last.as_ref().map(|a| a.id.as_str())
            },
            put_back: &put_back,
            moved_to: recorded("moved_to"),
        };

        let human_root = abs_root.join("human");
        if human_root.exists() {
            let meta = fs::symlink_metadata(&human_root).map_err(drop)?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(());
            }
        } else {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true).mode(0o700);
            builder.create(&human_root).map_err(drop)?;
        }
        let ws_dir = human_root.join(card_id);
        let ws_str = ws_dir.to_str().ok_or(())?;
        let folder = fs::symlink_metadata(&ws_dir).ok();
        if folder.as_ref().is_some_and(|m| !m.is_dir()) {
            return Err(());
        }
        // Reuse the folder so pressing `4` a second time (which has no confirmation modal)
        // never wipes unsaved edits. It is the last attempt's as long as no worker ran since.
        if folder.is_some()
            && recorded("path") == Some(ws_str)
            && recorded("base_sha").is_some()
            && recorded("start_tree").is_some()
            && recorded("source_attempt") == source.attempt
        {
            let handed_back = record
                .as_ref()
                .and_then(|r| r.get("completed_at"))
                .is_some_and(|at| !at.is_null());
            if handed_back {
                return Ok(record_workspace_opened_with_tree(
                    conn, card_id, ws_str, &source, now,
                ));
            }
            return Ok(Ok(HoldActionOutcome::WorkspaceOpened {
                card_id: card_id.to_owned(),
                workspace_path: ws_str.to_owned(),
                moved_to: source.moved_to.map(str::to_owned),
                put_back,
            }));
        }
        // An editor may run a file such as `.vscode/tasks.json` as soon as the folder opens.
        let (cleaned, put_back) = match submitted {
            Some(tree) => {
                let rules = hand_over_rules(conn, &card)?;
                crate::manager::checker::put_back_protected(
                    &canonical,
                    &rules.card.spec,
                    &start_tree,
                    tree,
                    &rules.acceptance_paths,
                    rules.full_test.as_ref(),
                )
                .map_err(drop)?
            }
            None => (start_tree.clone(), Vec::new()),
        };
        source.source_tree = source.source_tree.or(Some(&cleaned));
        let put_back: Vec<_> = put_back
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect();
        source.put_back = &put_back;
        // Made beside the person's folder, which stays where it is unless this one is whole. A
        // manager that ended in between leaves half a folder, which is nobody's work.
        let new = human_root.join(format!("{card_id}.new"));
        let _ = fs::remove_dir_all(&new);
        let made = canonical
            .materialize(&cleaned, &new, &format!("human-{card_id}"), None)
            .map_err(drop)
            .and_then(|_| {
                fs::set_permissions(&new, fs::Permissions::from_mode(0o700)).map_err(drop)
            });
        if made.is_err() {
            let _ = fs::remove_dir_all(&new);
            return Err(());
        }
        // What the person wrote in a folder of an older attempt stays beside the new one.
        let mut aside = None;
        if folder.is_some() {
            let free = (1u32..)
                .map(|n| format!("{card_id}.{n}"))
                .find(|name| fs::symlink_metadata(human_root.join(name)).is_err())
                .ok_or(())?;
            fs::rename(&ws_dir, human_root.join(&free)).map_err(drop)?;
            aside = Some(free);
        }
        let moved_to = aside
            .as_ref()
            .map(|name| human_root.join(name).to_string_lossy().into_owned());
        source.moved_to = moved_to.as_deref();
        let opened = fs::rename(&new, &ws_dir)
            .map_err(drop)
            .map(|()| record_workspace_opened_with_tree(conn, card_id, ws_str, &source, now));
        if matches!(opened, Ok(Ok(HoldActionOutcome::WorkspaceOpened { .. }))) {
            if let Some(aside) = &aside {
                accepted::log_folder_kept(conn, &card, aside, now);
            }
        } else {
            // The person's own folder goes back to its place: they were not told of another.
            let _ = fs::remove_dir_all(&new);
            let _ = fs::remove_dir_all(&ws_dir);
            if let Some(aside) = &aside {
                let _ = fs::rename(human_root.join(aside), &ws_dir);
            }
        }
        opened
    }

    fn finish_human_workspace(
        &self,
        conn: &mut Connection,
        req: &ActionRequest,
        card_id: &str,
        note: Option<&str>,
        now: f64,
    ) -> Result<Finish, ()> {
        let Some(card) = orch_store::read::get_card(conn, card_id).map_err(drop)? else {
            return Ok(Finish::Now(Ok(HoldActionOutcome::NotFound)));
        };
        if card.state != "held" {
            return Ok(Finish::Now(Ok(HoldActionOutcome::Stale)));
        }
        let opened = orch_store::read::kv_get(conn, &workspace_kv_key(card_id)).map_err(drop)?;
        let Some(Value::Object(ws)) = &opened else {
            return Ok(Finish::Now(Ok(HoldActionOutcome::Stale)));
        };
        if ws.get("completed_at").is_some_and(|v| !v.is_null()) {
            return Ok(Finish::Now(Ok(HoldActionOutcome::Stale)));
        }
        let Some(ws_path) = ws.get("path").and_then(Value::as_str) else {
            return Ok(Finish::Now(Ok(HoldActionOutcome::Stale)));
        };
        let Some(start_tree) = ws.get("start_tree").and_then(Value::as_str) else {
            return Ok(Finish::Now(Ok(HoldActionOutcome::Stale)));
        };
        let source_tree = ws.get("source_tree").and_then(Value::as_str);
        let abs_root = self.resolve_abs_state_root(conn)?;
        let ws_dir = PathBuf::from(ws_path);
        let human_root = fs::canonicalize(abs_root.join("human")).map_err(drop)?;
        let ws_meta = fs::symlink_metadata(&ws_dir).map_err(drop)?;
        if ws_meta.file_type().is_symlink() || !ws_meta.is_dir() {
            return Err(());
        }
        let ws_canon = fs::canonicalize(&ws_dir).map_err(drop)?;
        if !ws_canon.starts_with(&human_root) {
            return Err(());
        }
        let Some(repo) = orch_store::work::get_repo(conn, &card.repo_id).map_err(drop)? else {
            return Ok(Finish::Now(Ok(HoldActionOutcome::NotFound)));
        };
        let canonical = canonical_of(&abs_root, &repo)?;
        let result_tree = canonical
            .collect_tree(
                &ws_canon,
                &CollectOpts {
                    base_tree: Some(start_tree),
                    ..CollectOpts::default()
                },
            )
            .map_err(drop)?;

        let change = canonical
            .numstat::<&str>(source_tree.unwrap_or(start_tree), &result_tree, &[])
            .map_err(drop)?;
        let rules = hand_over_rules(conn, &card)?;
        let attempts = orch_store::read::list_attempts_for_card(conn, card_id).map_err(drop)?;
        let started_at = crate::hold_actions::fix_started_at(ws, &attempts, now);
        // A record without its base is an older one, and is answered as stale below.
        let decisions = match ws.get("base_sha").and_then(Value::as_str) {
            Some(base) => {
                crate::decisions::for_attempt(&canonical, base, started_at, &rules.card.spec)
                    .map_err(drop)?
            }
            None => Vec::new(),
        };
        let inspection = crate::manager::checker::inspect(
            &canonical,
            &rules.card.spec,
            start_tree,
            &result_tree,
            &rules.acceptance_paths,
            &decisions,
            &rules.test_ids,
            rules.full_test.as_ref(),
            None,
        )
        .map_err(drop)?;
        let mut failures: Vec<String> = inspection
            .failures
            .iter()
            .map(|&code| code.to_owned())
            .collect();
        if !inspection.complete {
            failures.push("incomplete_inspection".to_owned());
        }
        // Nothing to check, nothing to wait for: an unchanged tree is refused as it is.
        if failures.is_empty()
            && result_tree != start_tree
            && source_tree != Some(result_tree.as_str())
            && let Some(checks) = load_configured_undo_checks(conn, &card.repo_id).map_err(drop)?
        {
            let job = Job::Workspace {
                card_id: card_id.to_owned(),
                tree: result_tree,
                change,
                note: note.map(str::to_owned),
                opened: opened.clone().unwrap_or_default(),
            };
            let of = (card.goal_id, card.repo_id);
            return self
                .accept_workspace(req, job, of, canonical, checks)
                .map(|answer| Finish::Accepted(Box::new(answer)));
        }
        let outcome = complete_workspace_fix_with_tree(
            conn,
            card_id,
            &result_tree,
            &change,
            note,
            &failures,
            now,
        );
        // The hold's row keeps why, as it does for a fix refused after its checks.
        let why = match &outcome {
            Ok(HoldActionOutcome::CheckFailed { failures, .. }) => failures
                .first()
                .map(|check| format!("check_failed:{check}")),
            Ok(HoldActionOutcome::NoChanges { .. }) => Some("no_changes".to_owned()),
            _ => None,
        };
        if let Some(why) = why {
            orch_store::write(conn, |tx| refuse_workspace(tx, card_id, &why, now)).map_err(drop)?;
        }
        Ok(match outcome {
            Ok(HoldActionOutcome::CheckFailed { failures, .. }) => {
                Finish::Refused(broken_rule(&failures, &inspection.paths))
            }
            outcome => Finish::Now(outcome),
        })
    }

    fn confirm_skills_action(
        &self,
        conn: &mut Connection,
        req: &ActionRequest,
        skill_ids: &[String],
        sha256s: &[String],
        now: f64,
    ) -> Result<ActionResponse, ()> {
        if req.expect.blueprint.is_some() || req.expect.merge_id.is_some() {
            return Ok(crate::control::rejected(
                req.request_id.clone(),
                ErrorCode::BadRequest.as_str(),
                MessageKey::ErrorBadRequest,
            ));
        }
        if let Some(target) = &req.target
            && (target.kind != Kind::Skill || skill_ids.len() != 1 || skill_ids[0] != target.id)
        {
            return Ok(crate::control::rejected(
                req.request_id.clone(),
                ErrorCode::BadRequest.as_str(),
                MessageKey::ErrorBadRequest,
            ));
        }
        match &req.item_id {
            Some(id) if id != "skills_confirm:scan" => {
                return Ok(crate::control::rejected(
                    req.request_id.clone(),
                    ErrorCode::BadRequest.as_str(),
                    MessageKey::ErrorBadRequest,
                ));
            }
            None if req.expect.item_version.is_some() => {
                return Ok(crate::control::rejected(
                    req.request_id.clone(),
                    ErrorCode::BadRequest.as_str(),
                    MessageKey::ErrorBadRequest,
                ));
            }
            _ => {}
        }
        if let Some(expected_version) = req.expect.item_version {
            let current_version = lock(&self.feed).as_ref().and_then(|feed| {
                feed.snapshot()
                    .todo
                    .fyi
                    .iter()
                    .find(|item| item.item_id == "skills_confirm:scan")
                    .map(|item| item.version)
            });
            if current_version != Some(expected_version) {
                return Ok(ActionResponse {
                    request_id: req.request_id.clone(),
                    status: ActionStatus::Stale,
                    receipt: None,
                    error: None,
                    challenge: None,
                    effects: Vec::new(),
                    result: None,
                });
            }
        }
        if orch_store::user_version(conn).map_err(drop)? < 4 {
            return Ok(refused(req));
        }
        match confirm_skills(conn, skill_ids, sha256s, now).map_err(drop)? {
            ConfirmOutcome::Confirmed(_) => Ok(ActionResponse {
                request_id: req.request_id.clone(),
                status: ActionStatus::Done,
                receipt: None,
                error: None,
                challenge: None,
                effects: Vec::new(),
                result: None,
            }),
            ConfirmOutcome::Stale => Ok(ActionResponse {
                request_id: req.request_id.clone(),
                status: ActionStatus::Stale,
                receipt: None,
                error: None,
                challenge: None,
                effects: Vec::new(),
                result: None,
            }),
            ConfirmOutcome::Invalid => Ok(crate::control::rejected(
                req.request_id.clone(),
                ErrorCode::BadRequest.as_str(),
                MessageKey::ErrorBadRequest,
            )),
        }
    }

    /// One step of the promotion (§23.2), which the person has just confirmed. The run mode
    /// changes before the last step is recorded, so that a policy that cannot be written
    /// leaves the list open.
    fn promote_action(
        &self,
        conn: &mut Connection,
        dir: &Path,
        req: &ActionRequest,
        step: PromoteStep,
        now: f64,
    ) -> Result<ActionResponse, ()> {
        let Some(platform) = &self.platform else {
            return Ok(refused(req));
        };
        // The jobs may be back since the person was asked.
        if self.row_moved(req) {
            return Ok(crate::control::stale(req.request_id.clone()));
        }
        if step == PromoteStep::Finish {
            let id = req.request_id.clone();
            let applied =
                crate::manager::settings::set_unattended(conn, dir, id, now).map_err(drop)?;
            if applied.status != ActionStatus::Done {
                return Ok(applied);
            }
        }
        let found = match step {
            PromoteStep::SetupToken => self
                .cli_probe
                .as_ref()
                .is_some_and(|probe| probe("claude").login == LoginState::Ok),
            PromoteStep::Webhook => {
                let policy = crate::manager::apply::applied_policy(conn).ok_or(())?;
                let named = &policy.alerts.webhook_url_keychain_ref;
                let account = if named.is_empty() { WEBHOOK } else { named };
                let locale = crate::uxview::locale_of(policy.ui.locale, self.lang());
                let Some(sent) = platform.try_webhook(account, locale).map_err(drop)? else {
                    // Nothing is kept yet: the step waits and says what comes first.
                    return Ok(guide(req, platform));
                };
                if sent && named.is_empty() {
                    let id = req.request_id.clone();
                    let applied =
                        crate::manager::settings::set_webhook(conn, dir, id, account, now)
                            .map_err(drop)?;
                    if applied.status != ActionStatus::Done {
                        return Ok(applied);
                    }
                }
                sent
            }
            _ => false,
        };
        platform.run(step, found).map_err(drop)?;
        if step == PromoteStep::Daemon && platform.registered() {
            orch_store::write(conn, |tx| {
                orch_store::notices::clear(tx, crate::manager::DAEMON_MISSING)
            })
            .map_err(drop)?;
        }
        Ok(guide(req, platform))
    }

    /// Whether `req` names a row that is not on the screen now as the person saw it.
    fn row_moved(&self, req: &ActionRequest) -> bool {
        let Some(id) = &req.item_id else {
            return false;
        };
        let rows = self.decide_now();
        let row = rows.iter().find(|r| &r.item_id == id);
        req.expect.item_version.is_none() || row.map(|r| r.version) != req.expect.item_version
    }

    /// The command that logs a CLI in or asks for a value at the person's own terminal, which
    /// the screen steps aside for (§26.13). The manager runs none of it and sees no value.
    fn cred_connect_action(&self, req: &ActionRequest, harness: &str) -> ActionResponse {
        let known = CONNECTS.contains(&harness) || secrets::KINDS.contains(&harness);
        if !known
            || req.target.is_some()
            || req.expect.blueprint.is_some()
            || req.expect.merge_id.is_some()
        {
            return bad_request_response(req);
        }
        let Some(platform) = &self.platform else {
            return refused(req);
        };
        if self.row_moved(req) {
            return crate::control::stale(req.request_id.clone());
        }
        let mut hint = message(MessageKey::OnboardSuspendLogin);
        hint.args
            .insert("harness".to_owned(), Scalar::Str(harness.to_owned()));
        let mut argv = platform.connect.clone();
        argv.push(harness.to_owned());
        ActionResponse {
            result: Some(ActionResult::SuspendCommand { argv, hint }),
            ..done_response(req)
        }
    }

    /// `cli_recheck`: look at one CLI again. Its login counts at once for its routes (§6.3).
    fn cli_recheck_action(
        &self,
        conn: &mut Connection,
        req: &ActionRequest,
        harness: &str,
        now: f64,
    ) -> Result<ActionResponse, ()> {
        if !valid_harness_name(harness)
            || req.target.is_some()
            || req.item_id.is_some()
            || req.expect.item_version.is_some()
            || req.expect.blueprint.is_some()
            || req.expect.merge_id.is_some()
        {
            return Ok(bad_request_response(req));
        }
        let Some(probe) = &self.cli_probe else {
            return Ok(refused(req));
        };
        let mut detect = probe(harness);
        crate::manager::logins::settle(conn, harness, detect.login, true, now).map_err(drop)?;
        detect.harness = harness.to_owned();
        if detect.model_tiers.is_some_and(|n| n < 0) {
            detect.model_tiers = None;
        }
        let mut slot = lock(&self.detect);
        let report = slot.get_or_insert_with(|| default_detect_report(now));
        if let Some(existing) = report.clis.iter_mut().find(|c| c.harness == harness) {
            *existing = detect.clone();
        } else {
            report.clis.push(detect.clone());
        }
        report.at = now;
        Ok(ActionResponse {
            request_id: req.request_id.clone(),
            status: ActionStatus::Done,
            receipt: None,
            error: None,
            challenge: None,
            effects: Vec::new(),
            result: Some(ActionResult::CliDetect { detect }),
        })
    }

    /// What a request gets before it does anything (§27.5). The same request gets the answer
    /// it got, or waits for the answer of its copy still running; another request with that
    /// `request_id` is `bad_request`. A request whose copy failed (an error, so it took no
    /// effect) runs. A running request keeps its id however many come after it: when every
    /// place is taken by one, a new request does nothing and is `busy`.
    fn take(&self, req: &ActionRequest) -> Take {
        let hash = request_hash(req);
        let mut taking = lock(&self.taken);
        loop {
            // Looked up with the requests running held, so that an answer cannot move from
            // them to the gate in between.
            if let Some(kept) = lock(&self.gate).answered(req) {
                return Take::Answer(Box::new(Ok(kept)));
            }
            match taking
                .entries
                .iter_mut()
                .find(|t| t.request_id == req.request_id)
            {
                Some(first) if first.hash != hash => {
                    return Take::Answer(Box::new(Ok(crate::control::rejected(
                        req.request_id.clone(),
                        ErrorCode::BadRequest.as_str(),
                        orch_contract::MessageKey::ErrorBadRequest,
                    ))));
                }
                Some(first) if first.failed => {
                    first.failed = false;
                    return Take::Run(first.run);
                }
                Some(_) => {}
                None => {
                    if taking.entries.len() >= self.room {
                        let Some(old) = taking.entries.iter().position(|t| t.failed) else {
                            return Take::Answer(Box::new(Err(WireError::new(ErrorCode::Busy))));
                        };
                        taking.entries.remove(old);
                    }
                    taking.next += 1;
                    let run = taking.next;
                    taking.entries.push_back(Taken {
                        run,
                        request_id: req.request_id.clone(),
                        hash,
                        failed: false,
                    });
                    return Take::Run(run);
                }
            }
            taking = self
                .landed
                .wait(taking)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// The answer of a run [`Board::take`] let go, for its copies: kept by the gate, or, an
    /// error, marked failed so that the same request runs again.
    fn land(&self, run: u64, req: &ActionRequest, answer: &Result<ActionResponse, WireError>) {
        let mut taking = lock(&self.taken);
        if let Some(at) = taking.entries.iter().position(|t| t.run == run) {
            match answer {
                Ok(response) => {
                    let mut gate = lock(&self.gate);
                    // The manager keeps its own answers when it gives them.
                    if gate.answered(req).is_none() {
                        gate.finish(req, response.clone());
                    }
                    drop(gate);
                    taking.entries.remove(at);
                }
                Err(_) => taking.entries[at].failed = true,
            }
        }
        drop(taking);
        self.landed.notify_all();
    }

    /// The lease as the snapshot reports it.
    #[must_use]
    pub fn lease_state(&self) -> LeaseState {
        let mut lease = lock(&self.lease);
        if lease
            .holder
            .is_some_and(|(_, until)| until <= Instant::now())
        {
            lease.holder = None;
            lease.state = Some(LeaseState::Lost);
        }
        lease.state.unwrap_or(LeaseState::NotUsed)
    }

    #[cfg(test)]
    pub(crate) fn shown(&self) -> Option<orch_contract::Snapshot> {
        lock(&self.feed).as_ref().map(|f| f.snapshot().clone())
    }

    /// The events the screens were sent after `seq`.
    #[cfg(test)]
    pub(crate) fn sent_after(&self, seq: i64) -> Vec<orch_contract::UxEvent> {
        match lock(&self.feed).as_ref().map(|f| f.since(seq)) {
            Some(Catchup::Events(events)) => events,
            _ => Vec::new(),
        }
    }

    /// The lease in the feed the screens read.
    #[cfg(test)]
    pub(crate) fn shown_lease(&self) -> Option<LeaseState> {
        let feed = lock(&self.feed);
        feed.as_ref().map(|f| f.snapshot().engine.lease)
    }

    pub(crate) fn take_lease(&self) -> Result<u64, WireError> {
        let mut lease = lock(&self.lease);
        let now = Instant::now();
        if !lease.left && lease.holder.is_some_and(|(_, until)| until > now) {
            return Err(WireError::new(ErrorCode::Conflict));
        }
        lease.left = false;
        lease.let_go = false;
        lease.next += 1;
        let id = lease.next;
        lease.holder = Some((id, now + self.ttl));
        lease.state = Some(LeaseState::Held);
        Ok(id)
    }

    fn renew_lease(&self, id: u64) -> bool {
        let mut lease = lock(&self.lease);
        let now = Instant::now();
        match lease.holder {
            Some((held, until)) if held == id && until > now => {
                lease.holder = Some((id, now + self.ttl));
                true
            }
            Some((held, _)) if held == id => {
                lease.holder = None;
                lease.state = Some(LeaseState::Lost);
                false
            }
            _ => false,
        }
    }

    fn release_lease(&self, id: u64) {
        let mut lease = lock(&self.lease);
        if !lease.holder.is_some_and(|(held, _)| held == id) {
            return;
        }
        if lease.let_go {
            lease.holder = None;
            lease.state = Some(LeaseState::Released);
        } else {
            lease.left = true;
        }
    }

    /// The person chose how to leave the screen that holds the lease.
    fn let_go(&self) {
        lock(&self.lease).let_go = true;
    }
}

/// The [`Handler`] of the manager's human socket.
pub struct EngineHandler {
    board: Arc<Board>,
    inbox: Sender<Inbox>,
    stop_file: PathBuf,
    now: fn() -> f64,
    human_wait: Duration,
    stop_wait: Duration,
    late: Seldom,
    /// Writes a line to the manager's log.
    note: Box<dyn Fn(&str) + Send + Sync>,
}

impl EngineHandler {
    /// `stop_file` is the installation's stop-request file; `now` the wall clock it records.
    #[must_use]
    pub fn new(
        board: Arc<Board>,
        inbox: Sender<Inbox>,
        stop_file: PathBuf,
        now: fn() -> f64,
    ) -> Self {
        Self {
            board,
            inbox,
            stop_file,
            now,
            human_wait: HUMAN_WAIT,
            stop_wait: STOP_WAIT,
            late: Seldom::default(),
            note: Box::new(late::write),
        }
    }

    /// The database of the snapshot on screen, to read only.
    fn read_only(&self) -> Result<Connection, WireError> {
        let cache = lock(&self.board.briefings);
        let cache = cache
            .as_ref()
            .ok_or_else(|| WireError::new(ErrorCode::Busy))?;
        let db_path = cache
            .db_path
            .as_ref()
            .ok_or_else(|| WireError::new(ErrorCode::NotFound))?;
        orch_store::open_read_only(db_path).map_err(|_| WireError::new(ErrorCode::Internal))
    }

    fn forward(
        &self,
        req: ActionRequest,
        shows_folders: bool,
        wait: Duration,
    ) -> Option<Result<ActionResponse, WireError>> {
        let kind = req.action;
        let started = Instant::now();
        let sent = self.send(req, shows_folders)?;
        let state = Arc::clone(&sent.state);
        let answer = sent.wait(wait);
        let now = Instant::now();
        let took = now.saturating_duration_since(started);
        let longest = || self.board.doing.longest(started, now);
        let line = if state.load(Ordering::SeqCst) == WITHDRAWN {
            Some(late::withdrawn(kind, wait, longest()))
        } else if took > wait + CLIENT_MARGIN {
            Some(late::answered_late(kind, took, longest()))
        } else {
            None
        };
        if let Some(line) = line.and_then(|line| self.late.pass(now, took, line)) {
            (self.note)(&line);
        }
        answer
    }

    /// Hands `req` to the manager thread; `None` when no one takes actions any more.
    fn send(&self, req: ActionRequest, shows_folders: bool) -> Option<Sent> {
        let (reply, answer) = mpsc::sync_channel(1);
        let state = Arc::new(AtomicU8::new(PENDING));
        let ticket = Ticket {
            request: req,
            shows_folders,
            state: Arc::clone(&state),
            reply,
        };
        self.inbox.send(Inbox::Human(ticket)).ok()?;
        Some(Sent { answer, state })
    }

    /// A request [`Board::take`] let run.
    fn run(&self, req: ActionRequest, shows_folders: bool) -> Result<ActionResponse, WireError> {
        if matches!(req.params, ActionParams::Se4Decide { .. }) {
            return Ok(refused(&req));
        }
        let is_foreground_exit_stop = req.target.is_none()
            && req.item_id.is_none()
            && req.expect.item_version.is_none()
            && req.expect.blueprint.is_none()
            && req.expect.merge_id.is_none()
            && matches!(&req.params, ActionParams::ExitChoice { choice } if choice == "stop_all")
            && lock(&self.board.feed)
                .as_ref()
                .is_some_and(|feed| feed.snapshot().modes.run_mode == RunMode::Foreground);
        if full_stop(&req) || is_foreground_exit_stop {
            let id = req.request_id.clone();
            // Running workers and verifiers see the file at once (§31 I3). A file already
            // there is the same request; anything else in its place (a directory, a link)
            // the manager refuses, so it is no request at all. The manager reads the file
            // only before the file is there or once the ticket waits for it.
            let (left, sent) = {
                let _file = self.board.stop_file();
                let left = match crate::control::write_stop_file(&self.stop_file, (self.now)()) {
                    Ok(true) => true,
                    Ok(false) => self
                        .stop_file
                        .symlink_metadata()
                        .is_ok_and(|m| m.file_type().is_file()),
                    Err(_) => false,
                };
                (left, self.send(req, shows_folders))
            };
            return match sent.and_then(|sent| sent.wait(self.stop_wait)) {
                Some(result) => result,
                // The manager records this stop from its file.
                None if left => Ok(ActionResponse {
                    request_id: id,
                    status: ActionStatus::Accepted,
                    receipt: None,
                    error: None,
                    challenge: None,
                    effects: Vec::new(),
                    result: None,
                }),
                None => Err(WireError::new(ErrorCode::Busy)),
            };
        }
        let leaving = matches!(req.params, ActionParams::ExitChoice { .. });
        let answer = self
            .forward(req, shows_folders, self.human_wait)
            .unwrap_or_else(|| Err(WireError::new(ErrorCode::Busy)));
        if leaving
            && answer
                .as_ref()
                .is_ok_and(|a| a.status == ActionStatus::Done)
        {
            self.board.let_go();
        }
        answer
    }
}

/// An action handed to the manager thread, and the way its answer comes back.
struct Sent {
    answer: Receiver<Result<ActionResponse, WireError>>,
    state: Arc<AtomicU8>,
}

impl Sent {
    /// The manager's answer when it starts on the action within `wait`; once it has
    /// started, however long it takes. `None` when it did not start in time, and so never
    /// will.
    fn wait(self, wait: Duration) -> Option<Result<ActionResponse, WireError>> {
        match self.answer.recv_timeout(wait) {
            Ok(result) => Some(result),
            Err(RecvTimeoutError::Timeout) => {
                if self
                    .state
                    .compare_exchange(PENDING, WITHDRAWN, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
                {
                    return None;
                }
                // Started: it will finish, and a retry would run it twice. Its answer is
                // still the one to give, so wait for it.
                self.answer.recv().ok()
            }
            Err(RecvTimeoutError::Disconnected) => None,
        }
    }
}

/// A stop of everything, as the screen sends it: no target anywhere.
fn full_stop(req: &ActionRequest) -> bool {
    req.target.is_none()
        && matches!(&req.params, ActionParams::Stop { scope, target: None } if scope == "all")
}

/// What decides which paths of a held card's folder are protected (§9.3).
struct HandOverRules {
    card: crate::model::Card,
    acceptance_paths: Vec<String>,
    test_ids: Vec<String>,
    full_test: Option<crate::model::DoneCriterion>,
}

fn hand_over_rules(
    conn: &Connection,
    row: &orch_store::read::CardRow,
) -> Result<HandOverRules, ()> {
    let card = crate::manager::codec::card_from_row(row).map_err(drop)?;
    let goal_cards: Vec<_> = orch_store::read::list_cards(
        conn,
        orch_store::read::CardFilter {
            goal_id: Some(&row.goal_id),
            ..orch_store::read::CardFilter::default()
        },
    )
    .map_err(drop)?
    .iter()
    .filter_map(|r| crate::manager::codec::card_from_row(r).ok())
    .collect();
    let (acceptance_paths, test_ids) = crate::manager::attempt::goal_inputs(&card, &goal_cards);
    let full_test = orch_store::read::kv_get(conn, &format!("repo:{}:full_test", row.repo_id))
        .map_err(drop)?
        .and_then(|v| crate::manager::codec::criterion(&v).ok());
    Ok(HandOverRules {
        card,
        acceptance_paths,
        test_ids,
        full_test,
    })
}

fn is_hold_action(params: &ActionParams) -> bool {
    matches!(
        params,
        ActionParams::HoldRetryHint { .. }
            | ActionParams::HoldRetryRoute { .. }
            | ActionParams::HoldEditCard { .. }
            | ActionParams::HoldAcceptReplan { .. }
            | ActionParams::HoldSkipCard { .. }
            | ActionParams::HoldOpenWorkspace { .. }
            | ActionParams::HoldWorkspaceDone { .. }
            | ActionParams::HoldAskAi { .. }
            | ActionParams::HoldRetryGroup { .. }
    )
}

fn one_way_card_id(params: &ActionParams) -> Option<&str> {
    match params {
        ActionParams::OneWayApprove { card_id } | ActionParams::OneWayHold { card_id } => {
            Some(card_id)
        }
        _ => None,
    }
}

/// What `one_way_approve` lets in: the attempt and what is hard to undo in it. By the time the
/// person confirms, the card can have another attempt, or main can have moved so that the same one
/// does more. They were shown neither.
fn one_way_change(conn: &Connection, params: &ActionParams) -> Result<Option<Value>, ()> {
    let ActionParams::OneWayApprove { card_id } = params else {
        return Ok(None);
    };
    let last = orch_store::v4::last_one_way(conn, card_id).map_err(drop)?;
    Ok(last.map(|(attempt, flags)| serde_json::json!([attempt, flags])))
}

/// `one_way_approve` and `one_way_hold` (§25.5): the person's word on a hard-to-undo change.
fn one_way_action(
    conn: &mut Connection,
    req: &ActionRequest,
    now: f64,
) -> Result<ActionResponse, ()> {
    let answered = match &req.params {
        ActionParams::OneWayApprove { card_id } => oneway::approve(conn, card_id, now),
        ActionParams::OneWayHold { card_id } => oneway::hold(conn, card_id, now),
        _ => return Ok(refused(req)),
    };
    Ok(match answered.map_err(drop)? {
        Answered::Done => done_response(req),
        Answered::Stale => crate::control::stale(req.request_id.clone()),
        Answered::NotFound => not_found_response(req),
    })
}

fn hold_card_id(params: &ActionParams) -> Option<&str> {
    match params {
        ActionParams::HoldRetryHint { card_id, .. }
        | ActionParams::HoldRetryRoute { card_id, .. }
        | ActionParams::HoldEditCard { card_id, .. }
        | ActionParams::HoldAcceptReplan { card_id }
        | ActionParams::HoldSkipCard { card_id }
        | ActionParams::HoldOpenWorkspace { card_id }
        | ActionParams::HoldWorkspaceDone { card_id, .. }
        | ActionParams::HoldAskAi { card_id } => Some(card_id.as_str()),
        _ => None,
    }
}

fn resolve_undo_last_merge_target(
    conn: &Connection,
    req: &ActionRequest,
) -> Result<Result<(String, String), ActionResponse>, ()> {
    let ActionParams::UndoLastMerge { goal_id, repo_id } = &req.params else {
        return Ok(Err(bad_request_response(req)));
    };
    if req.item_id.is_some() || req.expect.item_version.is_some() || req.expect.blueprint.is_some()
    {
        return Ok(Err(bad_request_response(req)));
    }
    let Some(expected_merge_id) = req.expect.merge_id.as_deref() else {
        return Ok(Err(bad_request_response(req)));
    };
    if parse_canonical_id(expected_merge_id, Some(Kind::Merge)).is_err() {
        return Ok(Err(bad_request_response(req)));
    }
    let expected_target = match (goal_id.as_deref(), repo_id.as_deref()) {
        (Some(gid), None) if parse_canonical_id(gid, Some(Kind::Goal)).is_ok() => (Kind::Goal, gid),
        (None, Some(rid)) if parse_canonical_id(rid, Some(Kind::Repo)).is_ok() => (Kind::Repo, rid),
        _ => return Ok(Err(bad_request_response(req))),
    };
    if let Some(target) = &req.target
        && (target.kind != expected_target.0 || target.id != expected_target.1)
    {
        return Ok(Err(bad_request_response(req)));
    }
    if orch_store::user_version(conn).map_err(drop)? < 4 {
        return Ok(Err(refused(req)));
    }
    let resolved_goal_id = match expected_target {
        (Kind::Goal, gid) => {
            if orch_store::read::get_goal(conn, gid)
                .map_err(drop)?
                .is_none()
            {
                return Ok(Err(not_found_response(req)));
            }
            gid.to_owned()
        }
        (Kind::Repo, rid) => {
            if orch_store::work::get_repo(conn, rid)
                .map_err(drop)?
                .is_none()
            {
                return Ok(Err(not_found_response(req)));
            }
            // DESIGN.md §25.6 U32: home `u` allows undoing only the single latest ordinary merge
            // on the repository once until a newer merge lands; never fall back to an earlier
            // goal's merge after the latest merge was already reverted.
            let latest: Option<(String, String, i64)> = {
                let mut stmt = conn
                    .prepare(
                        "SELECT m.id, c.goal_id, \
                                EXISTS( \
                                    SELECT 1 FROM merges r \
                                    WHERE r.revert_of = m.id AND r.status = 'merged' \
                                ) AS already_reverted \
                         FROM merges m \
                         JOIN cards c ON c.id = m.card_id \
                         WHERE c.repo_id = ?1 \
                           AND m.status = 'merged' \
                           AND m.revert_of IS NULL \
                         ORDER BY COALESCE(m.merged_at, m.updated_at) DESC, m.rowid DESC \
                         LIMIT 1",
                    )
                    .map_err(drop)?;
                let mut rows = stmt.query([rid]).map_err(drop)?;
                match rows.next().map_err(drop)? {
                    Some(row) => Some((
                        row.get::<_, String>(0).map_err(drop)?,
                        row.get::<_, String>(1).map_err(drop)?,
                        row.get::<_, i64>(2).map_err(drop)?,
                    )),
                    None => None,
                }
            };
            match latest {
                Some((latest_mid, gid, 0)) if latest_mid == expected_merge_id => gid,
                _ => return Ok(Err(crate::control::stale(req.request_id.clone()))),
            }
        }
        _ => return Ok(Err(bad_request_response(req))),
    };
    match plan_undo_last_merge(conn, &resolved_goal_id, expected_merge_id) {
        Ok(UndoLastPlan::Ready(_)) => Ok(Ok((resolved_goal_id, expected_merge_id.to_owned()))),
        Ok(UndoLastPlan::Stale) => Ok(Err(crate::control::stale(req.request_id.clone()))),
        Err(UndoError::Invalid(_)) => Ok(Err(bad_request_response(req))),
        Err(_) => Err(()),
    }
}

fn undo_preflight_rejection(
    conn: &Connection,
    req: &ActionRequest,
) -> Result<Option<ActionResponse>, ()> {
    match &req.params {
        ActionParams::UndoLastMerge { .. } => match resolve_undo_last_merge_target(conn, req)? {
            Ok(_) => Ok(None),
            Err(resp) => Ok(Some(resp)),
        },
        ActionParams::UndoGoal { goal_id } => {
            if parse_canonical_id(goal_id, Some(Kind::Goal)).is_err()
                || req.item_id.is_some()
                || req.expect.item_version.is_some()
                || req.expect.blueprint.is_some()
                || req.expect.merge_id.is_some()
            {
                return Ok(Some(bad_request_response(req)));
            }
            if let Some(target) = &req.target
                && (target.kind != Kind::Goal || target.id != *goal_id)
            {
                return Ok(Some(bad_request_response(req)));
            }
            if orch_store::user_version(conn).map_err(drop)? < 4 {
                return Ok(Some(refused(req)));
            }
            if orch_store::read::get_goal(conn, goal_id)
                .map_err(drop)?
                .is_none()
            {
                return Ok(Some(not_found_response(req)));
            }
            match plan_undo_goal(conn, goal_id) {
                Ok(UndoGoalPlan::Ready(_)) => Ok(None),
                Ok(UndoGoalPlan::Stale) => Ok(Some(crate::control::stale(req.request_id.clone()))),
                Ok(UndoGoalPlan::Conflict) => Ok(Some(undo_in_progress(req))),
                Err(UndoError::Invalid(_)) => Ok(Some(bad_request_response(req))),
                Err(_) => Err(()),
            }
        }
        _ => Ok(None),
    }
}

fn parse_blueprint_args(args: &Map<String, Value>) -> Result<(&str, Option<i64>), WireError> {
    if args.is_empty() || args.len() > 2 {
        return Err(WireError::new(ErrorCode::BadRequest));
    }
    let mut goal_id: Option<&str> = None;
    let mut version: Option<i64> = None;
    for (key, val) in args {
        match key.as_str() {
            "goal_id" => {
                let Some(id) = val.as_str() else {
                    return Err(WireError::new(ErrorCode::BadRequest));
                };
                parse_canonical_id(id, Some(Kind::Goal))
                    .map_err(|_| WireError::new(ErrorCode::BadRequest))?;
                goal_id = Some(id);
            }
            "version" => {
                let Some(v) = val.as_i64().filter(|&v| v > 0) else {
                    return Err(WireError::new(ErrorCode::BadRequest));
                };
                version = Some(v);
            }
            _ => return Err(WireError::new(ErrorCode::BadRequest)),
        }
    }
    let Some(goal_id) = goal_id else {
        return Err(WireError::new(ErrorCode::BadRequest));
    };
    Ok((goal_id, version))
}

fn parse_plan_args(args: &Map<String, Value>) -> Result<&str, WireError> {
    if args.len() != 1 {
        return Err(WireError::new(ErrorCode::BadRequest));
    }
    let Some(Value::String(goal_id)) = args.get("goal_id") else {
        return Err(WireError::new(ErrorCode::BadRequest));
    };
    parse_canonical_id(goal_id, Some(Kind::Goal))
        .map_err(|_| WireError::new(ErrorCode::BadRequest))?;
    Ok(goal_id.as_str())
}

/// The one goal or card of `card_spec{goal_id | card_id}`.
fn parse_card_spec_args(args: &Map<String, Value>) -> Result<(Kind, &str), WireError> {
    let bad = || WireError::new(ErrorCode::BadRequest);
    let mut args = args.iter();
    let (Some((key, Value::String(id))), None) = (args.next(), args.next()) else {
        return Err(bad());
    };
    let kind = match key.as_str() {
        "goal_id" => Kind::Goal,
        "card_id" => Kind::Card,
        _ => return Err(bad()),
    };
    parse_canonical_id(id, Some(kind)).map_err(|_| bad())?;
    Ok((kind, id))
}

/// `events{goal_id?, card_id?, level?, before?, limit?}`.
fn parse_events_args(args: &Map<String, Value>) -> Result<(EventFilter<'_>, usize), WireError> {
    let bad = || WireError::new(ErrorCode::BadRequest);
    let mut filter = EventFilter::default();
    let mut limit = EventPage::ROWS_MAX;
    for (key, value) in args {
        let id = |kind| {
            let id = value.as_str().ok_or_else(bad)?;
            parse_canonical_id(id, Some(kind)).map_err(|_| bad())?;
            Ok(Some(id))
        };
        let number = || value.as_i64().filter(|n| *n >= 1).ok_or_else(bad);
        match key.as_str() {
            "goal_id" => filter.goal_id = id(Kind::Goal)?,
            "card_id" => filter.card_id = id(Kind::Card)?,
            "level" => {
                let level = value.as_str().filter(|l| LEVELS.contains(l));
                filter.level = Some(level.ok_or_else(bad)?);
            }
            "before" => filter.before = Some(number()?),
            "limit" => {
                let n = usize::try_from(number()?).map_err(|_| bad())?;
                limit = Some(n)
                    .filter(|n| *n <= EventPage::ROWS_MAX)
                    .ok_or_else(bad)?;
            }
            _ => return Err(bad()),
        }
    }
    Ok((filter, limit))
}

/// What became of a manual fix the person said is done.
enum Finish {
    /// Decided without running the repository's checks.
    Now(Result<HoldActionOutcome, HoldActionError>),
    /// It breaks a rule, and this says which.
    Refused(MessageRef),
    /// Its checks run aside.
    Accepted(Box<(ActionResponse, Vec<UxEventBody>)>),
}

/// orch's own copy of `repo`, read with the git settings of the state root.
fn canonical_of(abs_root: &Path, repo: &orch_store::work::RepoRow) -> Result<Canonical, ()> {
    let git = Git::new(&abs_root.join("gitconfig"), GitOptions::default()).map_err(drop)?;
    Ok(Canonical::new(git, Path::new(&repo.canonical_path)))
}

/// The answer to a hold action that is decided at once.
fn hold_answer(
    req: &ActionRequest,
    outcome: Result<HoldActionOutcome, HoldActionError>,
) -> Result<ActionResponse, ()> {
    match outcome {
        Ok(HoldActionOutcome::Applied { card_id, .. }) => Ok(ActionResponse {
            request_id: req.request_id.clone(),
            status: ActionStatus::Done,
            receipt: None,
            error: None,
            challenge: None,
            effects: vec![TargetRef {
                kind: Kind::Card,
                id: card_id,
            }],
            result: None,
        }),
        Ok(HoldActionOutcome::WorkspaceOpened {
            card_id,
            workspace_path,
            put_back,
            moved_to,
        }) => Ok(ActionResponse {
            request_id: req.request_id.clone(),
            status: ActionStatus::Done,
            receipt: None,
            error: None,
            challenge: None,
            effects: vec![TargetRef {
                kind: Kind::Card,
                id: card_id,
            }],
            result: Some(ActionResult::WorkspacePath {
                path: workspace_path,
                put_back_left_out: put_back
                    .len()
                    .checked_sub(ActionResult::PUT_BACK_MAX)
                    .and_then(|more| i64::try_from(more).ok())
                    .filter(|&more| more > 0),
                put_back: (!put_back.is_empty()).then(|| {
                    put_back
                        .iter()
                        .take(ActionResult::PUT_BACK_MAX)
                        .map(|path| strip_terminal_controls(path).into_owned())
                        .collect()
                }),
                moved_to,
            }),
        }),
        Ok(HoldActionOutcome::CheckFailed { .. }) => Ok(conflict_response(req)),
        Ok(HoldActionOutcome::NoChanges { .. }) => Ok(refused_for(
            req,
            ErrorCode::Conflict,
            message(MessageKey::HoldWorkspaceNoChanges),
        )),
        Ok(HoldActionOutcome::Stale) => Ok(crate::control::stale(req.request_id.clone())),
        Ok(HoldActionOutcome::NotFound) => Ok(not_found_response(req)),
        Err(HoldActionError::Invalid(_)) => Ok(bad_request_response(req)),
        Err(HoldActionError::Store(_) | HoldActionError::Emit(_)) => Err(()),
    }
}

/// The first rule a fix breaks, of all its `failures`, with the first files when it is a rule
/// about `paths`.
fn broken_rule(failures: &[String], paths: &[(&'static str, String)]) -> MessageRef {
    const NAMED: usize = 3;
    let code = failures.first().map_or("", String::as_str);
    let mut files = paths.iter().filter(|(of, _)| *of == code);
    let named: Vec<_> = files
        .by_ref()
        .take(NAMED)
        .map(|(_, path)| strip_terminal_controls(path))
        .collect();
    let code = Scalar::Str(code.to_owned());
    if named.is_empty() {
        let mut why = message(MessageKey::PrepareDetailCheckFailed);
        why.args.insert("check_id".to_owned(), code);
        return why;
    }
    let names = named.join(", ");
    let max = Violation::REASON_MAX_CHARS;
    let short: String = names.chars().take(max).collect();
    let cut = short.len() < names.len();
    let mut told = DisplayText::new(short, TextOrigin::Human);
    told.truncated = cut || files.next().is_some();
    let mut why = message(MessageKey::HoldWorkspaceBrokenRule);
    why.args.insert("code".to_owned(), code);
    why.text_args.insert("paths".to_owned(), told);
    why
}

/// The answer to an undo whose reverted tree could not be made.
fn undo_error(
    req: &ActionRequest,
    error: &UndoError,
) -> Result<(ActionResponse, Vec<UxEventBody>), ()> {
    match error {
        UndoError::Invalid(_) => Ok((bad_request_response(req), Vec::new())),
        UndoError::GitFailed(_) | UndoError::Unsettled => {
            Ok((git_failed_response(req), Vec::new()))
        }
        UndoError::Store(_) | UndoError::Io(_) => Err(()),
    }
}

fn git_failed_response(req: &ActionRequest) -> ActionResponse {
    crate::control::rejected(
        req.request_id.clone(),
        ErrorCode::Conflict.as_str(),
        MessageKey::PrepareDetailGitError,
    )
}

fn bad_request_response(req: &ActionRequest) -> ActionResponse {
    crate::control::rejected(
        req.request_id.clone(),
        ErrorCode::BadRequest.as_str(),
        MessageKey::ErrorBadRequest,
    )
}

fn not_found_response(req: &ActionRequest) -> ActionResponse {
    crate::control::rejected(
        req.request_id.clone(),
        ErrorCode::NotFound.as_str(),
        MessageKey::ErrorNotFound,
    )
}

fn conflict_response(req: &ActionRequest) -> ActionResponse {
    crate::control::rejected(
        req.request_id.clone(),
        ErrorCode::Conflict.as_str(),
        MessageKey::ErrorConflict,
    )
}

/// `req` is refused for a reason the person can act on.
fn refused_for(req: &ActionRequest, code: ErrorCode, why: MessageRef) -> ActionResponse {
    let mut answer = crate::control::rejected(req.request_id.clone(), code.as_str(), why.key);
    if let Some(error) = &mut answer.error {
        error.message = why;
    }
    answer
}

/// No check could tell whether what the undo leaves works.
fn no_undo_checks(req: &ActionRequest) -> ActionResponse {
    refused_for(
        req,
        ErrorCode::Refused,
        message(MessageKey::UndoRefusedNoChecks),
    )
}

/// A revert of the goal is on its way.
fn undo_in_progress(req: &ActionRequest) -> ActionResponse {
    refused_for(
        req,
        ErrorCode::Conflict,
        message(MessageKey::UndoRefusedInProgress),
    )
}

/// The merge of `card_id` cannot be taken out of what was merged since.
fn undo_conflict(req: &ActionRequest, card_id: String) -> ActionResponse {
    let mut why = message(MessageKey::UndoRefusedConflict);
    why.args.insert("card_id".to_owned(), Scalar::Str(card_id));
    refused_for(req, ErrorCode::Conflict, why)
}

/// Why the `branch` of the person's repository that the goal landed on cannot take the undo.
fn blocked(branch: &str, reason: LandingBlockReason) -> MessageRef {
    use LandingBlockReason as R;
    match reason {
        R::BranchCheckedOut => about_branch(MessageKey::UndoRefusedBranchCheckedOut, branch),
        R::DirtyWorktree => about_branch(MessageKey::UndoRefusedUnsavedChanges, branch),
        R::BranchMissing => about_branch(MessageKey::UndoRefusedBranchMissing, branch),
        R::BranchDiverged | R::NotFastForward => {
            about_branch(MessageKey::UndoRefusedBranchMoved, branch)
        }
        R::EarlierUndoWaits => message(MessageKey::UndoRefusedInProgress),
        R::OtherWorkNotLanded => about_branch(MessageKey::UndoRefusedOtherWork, branch),
        R::SourceRepoMissing | R::InvalidRepository(_) | R::NoAnswer { .. } | R::SymbolicRef => {
            message(MessageKey::UndoRefusedRepository)
        }
        R::GitFailed => message(MessageKey::PrepareDetailGitError),
    }
}

/// `key` about a `branch` of the person's repository.
fn about_branch(key: MessageKey, branch: &str) -> MessageRef {
    let mut line = message(key);
    line.text_args.insert(
        "branch".to_owned(),
        DisplayText::new(branch, TextOrigin::Human),
    );
    line
}

/// What the modal of an action other than `landing_apply` and the settings says it does
/// (§27.5 `ConfirmChallenge.op_label`), with the targets read from the database.
fn confirm_label(
    conn: &Connection,
    req: &ActionRequest,
    has_full_stop: bool,
) -> Result<Option<MessageRef>, ()> {
    let with = |key, args: Vec<(&str, Scalar)>| {
        let mut label = message(key);
        label.args = args.into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
        label
    };
    Ok(Some(match &req.params {
        ActionParams::ControlApply { .. } => message(MessageKey::ActionControlApplyLabel),
        ActionParams::Resume { scope, .. } if scope == "all" && has_full_stop => {
            message(MessageKey::ConfirmResumeAll)
        }
        ActionParams::Resume {
            scope,
            target: Some(repo),
        } if scope == "repo" => with(
            MessageKey::ConfirmResumeRepo,
            vec![("repo_id", Scalar::Str(repo.clone()))],
        ),
        ActionParams::Resume { .. } => message(MessageKey::ActionResumeLabel),
        ActionParams::BlueprintCancel {} => message(MessageKey::ActionBlueprintCancelLabel),
        ActionParams::GoalSetApprovalMode {
            goal_id,
            mode: ApprovalMode::Auto,
        } => with(
            MessageKey::ConfirmGoalSetAuto,
            vec![("goal_id", Scalar::Str(goal_id.clone()))],
        ),
        ActionParams::GoalSetApprovalMode { .. } => {
            message(MessageKey::ActionGoalSetApprovalModeLabel)
        }
        ActionParams::UndoLastMerge { .. } => {
            let merge_id = req.expect.merge_id.as_deref().ok_or(())?;
            let card_id: String = conn
                .query_row(
                    "SELECT card_id FROM merges WHERE id = ?1",
                    [merge_id],
                    |r| r.get(0),
                )
                .map_err(drop)?;
            with(
                MessageKey::ConfirmUndoLastMerge,
                vec![
                    ("card_id", Scalar::Str(card_id)),
                    ("merge_id", Scalar::Str(merge_id.to_owned())),
                ],
            )
        }
        ActionParams::UndoGoal { goal_id } => match plan_undo_goal(conn, goal_id) {
            Ok(UndoGoalPlan::Ready(targets)) => with(
                MessageKey::ConfirmUndoGoal,
                vec![
                    ("goal_id", Scalar::Str(goal_id.clone())),
                    (
                        "merges",
                        Scalar::Int(i64::try_from(targets.len()).unwrap_or(i64::MAX)),
                    ),
                ],
            ),
            Ok(_) => message(MessageKey::ActionUndoGoalLabel),
            Err(_) => return Err(()),
        },
        ActionParams::HoldRetryGroup { card_ids } => with(
            MessageKey::ConfirmUnholdGroup,
            vec![(
                "count",
                Scalar::Int(i64::try_from(card_ids.len()).unwrap_or(i64::MAX)),
            )],
        ),
        ActionParams::HoldSkipCard { .. } => message(MessageKey::ActionHoldSkipCardLabel),
        ActionParams::OneWayApprove { .. } => message(MessageKey::ActionOneWayApproveLabel),
        ActionParams::SettingsPromote { step } => message(match step {
            PromoteStep::Daemon => MessageKey::OnboardPromoteStepDaemon,
            PromoteStep::SetupToken => MessageKey::OnboardPromoteStepSetupToken,
            PromoteStep::Remote => MessageKey::OnboardPromoteStepRemote,
            PromoteStep::Webhook => MessageKey::OnboardPromoteStepWebhook,
            PromoteStep::Finish => MessageKey::OnboardPromoteStepFinish,
            _ => MessageKey::ActionSettingsPromoteLabel,
        }),
        ActionParams::OfferingEnable { .. } => message(MessageKey::ActionOfferingEnableLabel),
        ActionParams::OfferingDisable { .. } => message(MessageKey::ActionOfferingDisableLabel),
        ActionParams::GoalCancel { goal_id } => with(
            MessageKey::ConfirmGoalCancel,
            vec![("goal_id", Scalar::Str(goal_id.clone()))],
        ),
        ActionParams::GoalAcceptSingleJudge { goal_id } => with(
            MessageKey::ConfirmSingleJudge,
            vec![("goal_id", Scalar::Str(goal_id.clone()))],
        ),
        other => match hold_card_id(other) {
            Some(card_id) => with(
                MessageKey::ConfirmUnhold,
                vec![("card_id", Scalar::Str(card_id.to_owned()))],
            ),
            None => return Ok(None),
        },
    }))
}

/// Whether the applied policy runs with nobody there.
fn unattended(conn: &Connection) -> bool {
    crate::manager::apply::applied_policy(conn)
        .is_some_and(|policy| policy.run.mode == RunMode::Unattended)
}

/// The answer of an `offering_enable` or `offering_disable` that does nothing: a malformed
/// request, an unknown offering, or turning on one that is off after a leak, which needs an
/// identity this socket cannot verify.
fn offering_rejection(
    conn: &Connection,
    req: &ActionRequest,
    offering_id: &str,
) -> Result<Option<ActionResponse>, ()> {
    if req.item_id.is_some()
        || req.target.is_some()
        || req.expect.item_version.is_some()
        || req.expect.blueprint.is_some()
        || req.expect.merge_id.is_some()
    {
        return Ok(Some(bad_request_response(req)));
    }
    // NULL when there is no such offering.
    let off: Option<bool> = conn
        .query_row(
            "SELECT MAX(disabled) FROM offerings WHERE id = ?1",
            [offering_id],
            |r| r.get(0),
        )
        .map_err(drop)?;
    Ok(match off {
        None => Some(not_found_response(req)),
        Some(true)
            if matches!(req.params, ActionParams::OfferingEnable { .. })
                && crate::hold_actions::leak_disabled(conn, offering_id).map_err(drop)? =>
        {
            Some(refused(req))
        }
        Some(_) => None,
    })
}

fn offering_action(
    conn: &mut Connection,
    req: &ActionRequest,
    offering_id: &str,
    now: f64,
) -> Result<ActionResponse, ()> {
    if let Some(rejection) = offering_rejection(conn, req, offering_id)? {
        return Ok(rejection);
    }
    if matches!(req.params, ActionParams::OfferingDisable { .. }) {
        let off = crate::hold_actions::disable_offering(conn, offering_id, now).map_err(drop)?;
        return Ok(if off {
            done_response(req)
        } else {
            not_found_response(req)
        });
    }
    Ok(
        match crate::hold_actions::enable_offering(conn, offering_id, now).map_err(drop)? {
            EnableOutcome::On => done_response(req),
            EnableOutcome::Leaked => refused(req),
            EnableOutcome::NotFound => not_found_response(req),
        },
    )
}

/// The CLIs `orch cred add` logs in; it asks for the value of every other name.
const CONNECTS: [&str; 3] = ["claude", "agy", "codex"];

fn guide(req: &ActionRequest, platform: &Platform) -> ActionResponse {
    ActionResponse {
        result: Some(ActionResult::PromoteGuide {
            steps: platform.steps(),
        }),
        ..done_response(req)
    }
}

fn done_response(req: &ActionRequest) -> ActionResponse {
    ActionResponse {
        request_id: req.request_id.clone(),
        status: ActionStatus::Done,
        receipt: None,
        error: None,
        challenge: None,
        effects: Vec::new(),
        result: None,
    }
}

fn done_with_goal_effect(req: &ActionRequest, goal_id: String) -> ActionResponse {
    ActionResponse {
        request_id: req.request_id.clone(),
        status: ActionStatus::Done,
        receipt: None,
        error: None,
        challenge: None,
        effects: vec![TargetRef {
            kind: Kind::Goal,
            id: goal_id,
        }],
        result: None,
    }
}

fn map_session_error(req: &ActionRequest, err: SessionError) -> Result<ActionResponse, ()> {
    match err {
        SessionError::Invalid(_) => Ok(bad_request_response(req)),
        SessionError::FolderRefused => Ok(refused(req)),
        SessionError::WrongPhase => Ok(crate::control::stale(req.request_id.clone())),
        SessionError::PlanHasViolations => Ok(conflict_response(req)),
        SessionError::NotFound => Ok(not_found_response(req)),
        SessionError::Store(_) | SessionError::Io(_) => Err(()),
    }
}

fn map_blueprint_error(req: &ActionRequest, err: BlueprintError) -> Result<ActionResponse, ()> {
    match err {
        BlueprintError::Invalid(_) => Ok(bad_request_response(req)),
        BlueprintError::Store(_) => Err(()),
    }
}

fn resolve_phase0_goal(
    conn: &Connection,
    req: &ActionRequest,
    allowed_phases: &[&str],
    allow_blueprint_expect: bool,
) -> Result<Result<String, ActionResponse>, ()> {
    if req.item_id.is_some()
        || req.expect.item_version.is_some()
        || req.expect.merge_id.is_some()
        || (!allow_blueprint_expect && req.expect.blueprint.is_some())
    {
        return Ok(Err(bad_request_response(req)));
    }
    let target_goal = match &req.target {
        Some(t) if t.kind == Kind::Goal && parse_canonical_id(&t.id, Some(Kind::Goal)).is_ok() => {
            Some(t.id.as_str())
        }
        Some(_) => return Ok(Err(bad_request_response(req))),
        None => None,
    };
    let expect_goal = match &req.expect.blueprint {
        Some(bp)
            if parse_canonical_id(&bp.goal_id, Some(Kind::Goal)).is_ok()
                && bp.version > 0
                && !bp.hash.trim().is_empty() =>
        {
            Some(bp.goal_id.as_str())
        }
        Some(_) => return Ok(Err(bad_request_response(req))),
        None => None,
    };
    if let (Some(a), Some(b)) = (target_goal, expect_goal)
        && a != b
    {
        return Ok(Err(bad_request_response(req)));
    }
    if orch_store::user_version(conn).map_err(drop)? < 4 {
        return Ok(Err(refused(req)));
    }
    if let Some(gid) = target_goal {
        let Some(goal) = orch_store::read::get_goal(conn, gid).map_err(drop)? else {
            return Ok(Err(not_found_response(req)));
        };
        let Some(meta) = orch_store::v4::get_goal_v4_meta(conn, gid).map_err(drop)? else {
            return Ok(Err(not_found_response(req)));
        };
        if orch_store::v4::get_phase0_session(conn, gid)
            .map_err(drop)?
            .is_none()
        {
            return Ok(Err(not_found_response(req)));
        }
        if goal.state != "active" || !allowed_phases.contains(&meta.phase.as_str()) {
            return Ok(Err(crate::control::stale(req.request_id.clone())));
        }
        return Ok(Ok(gid.to_owned()));
    }

    let mut stmt = conn
        .prepare(
            "SELECT g.id, g.phase FROM goals g \
             JOIN phase0_sessions s ON s.goal_id = g.id \
             WHERE g.state = 'active' \
               AND g.phase IN ('intake', 'questioning', 'blueprint', 'preparing', \
                               'prep_failed', 'planning', 'launching') \
             ORDER BY g.created_at ASC, g.id ASC",
        )
        .map_err(drop)?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .map_err(drop)?;
    let mut matching = Vec::new();
    let mut any_active = false;
    for row in rows {
        let (gid, phase) = row.map_err(drop)?;
        any_active = true;
        if allowed_phases.contains(&phase.as_str()) {
            matching.push(gid);
        }
    }
    match matching.as_slice() {
        [only] => {
            if let Some(eg) = expect_goal
                && eg != only.as_str()
            {
                return Ok(Err(bad_request_response(req)));
            }
            Ok(Ok(only.clone()))
        }
        [] if any_active => Ok(Err(crate::control::stale(req.request_id.clone()))),
        [] => {
            if let Some(eg) = expect_goal
                && orch_store::v4::get_phase0_session(conn, eg)
                    .map_err(drop)?
                    .is_some()
            {
                return Ok(Err(crate::control::stale(req.request_id.clone())));
            }
            Ok(Err(not_found_response(req)))
        }
        _ => Ok(Err(bad_request_response(req))),
    }
}

/// The answer to a screen without folders that agrees to a design in folders, which it was not
/// sent (DESIGN.md §27.1): its `blueprint_confirm`, or the start of the plan made from
/// that design. `None` for every other request.
pub(crate) fn unseen_design(
    conn: &Connection,
    req: &ActionRequest,
) -> Result<Option<ActionResponse>, WireError> {
    let phase = match req.params {
        ActionParams::BlueprintConfirm {} => "blueprint",
        ActionParams::LaunchNow {} | ActionParams::LaunchSeedOnly {} => "launching",
        _ => return Ok(None),
    };
    let internal = || WireError::new(ErrorCode::Internal);
    // A request for no such goal gets the answer of the action itself.
    let Ok(goal_id) = resolve_phase0_goal(conn, req, &[phase], true).map_err(|()| internal())?
    else {
        return Ok(None);
    };
    // A start goes by the design of the plan, which is not the newest one when a later version
    // waits for its confirmation.
    let version = match phase {
        "launching" => plan_design_version(conn, &goal_id).map_err(|_| internal())?,
        _ => None,
    };
    let design = load_blueprint(conn, &goal_id, version).map_err(|_| internal())?;
    let unseen = design.is_some_and(|bp| bp.contracts.in_folders());
    Ok(unseen.then(|| {
        crate::control::rejected(
            req.request_id.clone(),
            ErrorCode::BadVersion.as_str(),
            ErrorCode::BadVersion.key(),
        )
    }))
}

fn blueprint_cancel_preflight(
    conn: &Connection,
    req: &ActionRequest,
) -> Result<Result<String, ActionResponse>, ()> {
    let goal_id = match resolve_phase0_goal(conn, req, &["blueprint"], true)? {
        Ok(gid) => gid,
        Err(resp) => return Ok(Err(resp)),
    };
    if let Some(expect_bp) = &req.expect.blueprint {
        let latest = match load_blueprint(conn, &goal_id, None) {
            Ok(bp) => bp,
            Err(err) => return Ok(Err(map_blueprint_error(req, err)?)),
        };
        let matches = latest.is_some_and(|bp| {
            bp.confirmed.is_none() && bp.version == expect_bp.version && bp.hash == expect_bp.hash
        });
        if !matches {
            return Ok(Err(crate::control::stale(req.request_id.clone())));
        }
    }
    Ok(Ok(goal_id))
}

fn phase0_answer_action(
    conn: &mut Connection,
    req: &ActionRequest,
    question_id: &str,
    choice: AnswerChoice,
    free_text: Option<&str>,
    now: f64,
) -> Result<ActionResponse, ()> {
    if choice != AnswerChoice::Free && free_text.is_some() {
        return Ok(bad_request_response(req));
    }
    let goal_id = match resolve_phase0_goal(conn, req, &["questioning"], false)? {
        Ok(gid) => gid,
        Err(resp) => return Ok(resp),
    };
    match answer_question(conn, &goal_id, question_id, choice, free_text, now) {
        Ok(_) => Ok(done_with_goal_effect(req, goal_id)),
        Err(err) => map_session_error(req, err),
    }
}

fn phase0_questions_done_action(
    conn: &mut Connection,
    req: &ActionRequest,
    now: f64,
) -> Result<ActionResponse, ()> {
    let goal_id = match resolve_phase0_goal(conn, req, &["questioning"], false)? {
        Ok(gid) => gid,
        Err(resp) => return Ok(resp),
    };
    match finish_questions(conn, &goal_id, now) {
        Ok(_) => Ok(done_with_goal_effect(req, goal_id)),
        Err(err) => map_session_error(req, err),
    }
}

fn blueprint_confirm_action(
    conn: &mut Connection,
    req: &ActionRequest,
    now: f64,
) -> Result<ActionResponse, ()> {
    let goal_id = match resolve_phase0_goal(conn, req, &["blueprint"], true)? {
        Ok(gid) => gid,
        Err(resp) => return Ok(resp),
    };
    let Some(expect_bp) = &req.expect.blueprint else {
        return Ok(bad_request_response(req));
    };
    match confirm_blueprint(conn, &goal_id, expect_bp, "human", now) {
        Ok(ConfirmBlueprintOutcome::Confirmed(_)) => Ok(done_with_goal_effect(req, goal_id)),
        Ok(ConfirmBlueprintOutcome::Stale) => Ok(crate::control::stale(req.request_id.clone())),
        Ok(ConfirmBlueprintOutcome::Due) => Ok(conflict_response(req)),
        Ok(ConfirmBlueprintOutcome::NotFound) => Ok(not_found_response(req)),
        Ok(ConfirmBlueprintOutcome::Violations(violations)) => {
            Ok(violations_response(req, violations))
        }
        Err(err) => map_blueprint_error(req, err),
    }
}

/// `blueprint_hold` (§27.5): Auto no longer confirms this design by itself. The goal is the one
/// of the parameters; the stop is a countdown without a deadline, which the engine never starts
/// again before the person confirmed.
fn blueprint_hold_action(
    conn: &mut Connection,
    req: &ActionRequest,
    goal_id: &str,
) -> Result<(ActionResponse, Vec<UxEventBody>), ()> {
    let only = |response| Ok((response, Vec::new()));
    let named = TargetRef {
        kind: Kind::Goal,
        id: goal_id.to_owned(),
    };
    if req.target.as_ref().is_some_and(|t| *t != named) {
        return only(bad_request_response(req));
    }
    let named = ActionRequest {
        target: Some(named),
        ..req.clone()
    };
    let goal_id = match resolve_phase0_goal(conn, &named, &["blueprint"], true)? {
        Ok(gid) => gid,
        Err(resp) => return only(resp),
    };
    let design = match load_blueprint(conn, &goal_id, None) {
        Ok(design) => design,
        Err(err) => return map_blueprint_error(req, err).and_then(only),
    };
    let auto = orch_store::v4::get_goal_v4_meta(conn, &goal_id)
        .map_err(drop)?
        .is_some_and(|m| m.approval_mode.as_deref() == Some(ApprovalMode::Auto.as_str()));
    if design.is_none() || !auto {
        return only(refused(req));
    }
    stop_countdown(conn, req, goal_id, "blueprint", "blueprint")
}

/// `launch_hold` (§25.4 `p`): the plan of screen 3 no longer starts by itself. No card is made
/// before the person starts the goal (`launch_now`).
fn launch_hold_action(
    conn: &mut Connection,
    req: &ActionRequest,
) -> Result<(ActionResponse, Vec<UxEventBody>), ()> {
    match resolve_phase0_goal(conn, req, &["launching"], false)? {
        Ok(goal_id) => stop_countdown(conn, req, goal_id, "launching", "launch"),
        Err(resp) => Ok((resp, Vec::new())),
    }
}

/// Stop the countdown of a goal in `phase` and tell the screens (§27.6 `countdown`).
fn stop_countdown(
    conn: &mut Connection,
    req: &ActionRequest,
    goal_id: String,
    phase: &str,
    purpose: &str,
) -> Result<(ActionResponse, Vec<UxEventBody>), ()> {
    if let Err(err) = drive::set_countdown(conn, &goal_id, phase, Some((purpose, None))) {
        return map_session_error(req, err).map(|r| (r, Vec::new()));
    }
    let stopped = UxEventBody::Countdown {
        goal_id: goal_id.clone(),
        purpose: purpose.to_owned(),
        deadline_at: None,
    };
    Ok((done_with_goal_effect(req, goal_id), vec![stopped]))
}

/// The person's design or card file breaks a rule of the engine; nothing changed.
fn violations_response(req: &ActionRequest, violations: Vec<Violation>) -> ActionResponse {
    ActionResponse {
        result: Some(ActionResult::Violations { violations }),
        ..bad_request_response(req)
    }
}

fn blueprint_revise_action(
    conn: &mut Connection,
    req: &ActionRequest,
    text: &str,
    now: f64,
) -> Result<ActionResponse, ()> {
    let goal_id = match resolve_phase0_goal(conn, req, &["blueprint"], true)? {
        Ok(gid) => gid,
        Err(resp) => return Ok(resp),
    };
    let expect = req.expect.blueprint.as_ref();
    match drive::revise_blueprint(conn, &goal_id, expect, text, now) {
        Ok(()) => Ok(done_with_goal_effect(req, goal_id)),
        Err(err) => map_session_error(req, err),
    }
}

/// The answer of a `goal_set_approval_mode` that does nothing: a malformed request, an unknown
/// goal, or one with no step left for the mode. A finished goal has only its landing left, which
/// the person does from the briefing: Auto would do it the moment it is chosen (§24.3).
fn approval_mode_rejection(
    conn: &Connection,
    req: &ActionRequest,
    goal_id: &str,
    mode: ApprovalMode,
) -> Result<Option<ActionResponse>, ()> {
    if parse_canonical_id(goal_id, Some(Kind::Goal)).is_err()
        || req.item_id.is_some()
        || req.expect.item_version.is_some()
        || req.expect.merge_id.is_some()
        || req
            .target
            .as_ref()
            .is_some_and(|t| t.kind != Kind::Goal || t.id != goal_id)
    {
        return Ok(Some(bad_request_response(req)));
    }
    if orch_store::user_version(conn).map_err(drop)? < 4 {
        return Ok(Some(refused(req)));
    }
    let Some(meta) = orch_store::v4::get_goal_v4_meta(conn, goal_id).map_err(drop)? else {
        return Ok(Some(not_found_response(req)));
    };
    let over = match meta.phase.as_str() {
        "cancelled" | "done" | "landed" | "seed_only" => true,
        "briefing" => mode == ApprovalMode::Auto,
        _ => false,
    };
    Ok(over.then(|| conflict_response(req)))
}

/// The answer of a `goal_cancel` that does nothing: a malformed request, an unknown goal, or one
/// that is still planned or already over (§27.5).
fn goal_cancel_rejection(
    conn: &Connection,
    req: &ActionRequest,
    goal_id: &str,
) -> Result<Option<ActionResponse>, ()> {
    if parse_canonical_id(goal_id, Some(Kind::Goal)).is_err()
        || req.item_id.is_some()
        || req.expect.item_version.is_some()
        || req.expect.merge_id.is_some()
        || req.expect.blueprint.is_some()
        || req
            .target
            .as_ref()
            .is_some_and(|t| t.kind != Kind::Goal || t.id != goal_id)
    {
        return Ok(Some(bad_request_response(req)));
    }
    if orch_store::user_version(conn).map_err(drop)? < 4 {
        return Ok(Some(refused(req)));
    }
    let Some(meta) = orch_store::v4::get_goal_v4_meta(conn, goal_id).map_err(drop)? else {
        return Ok(Some(not_found_response(req)));
    };
    Ok((meta.phase != "running").then(|| conflict_response(req)))
}

/// `goal_set_approval_mode` (§24.3): who approves the steps of this goal from here on.
fn goal_set_approval_mode_action(
    conn: &mut Connection,
    req: &ActionRequest,
    goal_id: &str,
    mode: ApprovalMode,
    now: f64,
) -> Result<ActionResponse, ()> {
    if let Some(rejection) = approval_mode_rejection(conn, req, goal_id, mode)? {
        return Ok(rejection);
    }
    match set_approval_mode(conn, goal_id, req.expect.blueprint.as_ref(), mode, now) {
        Ok(true) => Ok(done_with_goal_effect(req, goal_id.to_owned())),
        Ok(false) => Ok(crate::control::stale(req.request_id.clone())),
        Err(err) => map_blueprint_error(req, err),
    }
}

/// The design on screen 1, if it is the one the request names, or the empty form where there is
/// none.
fn shown_blueprint(
    conn: &Connection,
    req: &ActionRequest,
) -> Result<Result<Blueprint, ActionResponse>, ()> {
    let goal_id = match resolve_phase0_goal(conn, req, &["blueprint"], true)? {
        Ok(gid) => gid,
        Err(resp) => return Ok(Err(resp)),
    };
    let latest = match load_blueprint(conn, &goal_id, None) {
        Ok(None) => drive::empty_form(conn, &goal_id).map_err(drop)?,
        Ok(bp) => bp,
        Err(err) => return map_blueprint_error(req, err).map(Err),
    };
    let Some(shown) = latest else {
        return Ok(Err(not_found_response(req)));
    };
    let named = req.expect.blueprint.as_ref();
    if named.is_some_and(|e| e.version != shown.version || e.hash != shown.hash) {
        return Ok(Err(crate::control::stale(req.request_id.clone())));
    }
    Ok(Ok(shown))
}

/// `blueprint_export`: the design as the files the editor opens (§25.2).
fn blueprint_export_action(conn: &Connection, req: &ActionRequest) -> Result<ActionResponse, ()> {
    let shown = match shown_blueprint(conn, req)? {
        Ok(bp) => bp,
        Err(resp) => return Ok(resp),
    };
    let (toml, markdown) = crate::manager::planning::export_design(&shown).map_err(drop)?;
    Ok(ActionResponse {
        result: Some(ActionResult::BlueprintExport {
            version: shown.version,
            toml,
            markdown,
        }),
        ..done_with_goal_effect(req, shown.goal_id)
    })
}

/// An action of screens 2 and 3 that only sends the goal to another step.
fn phase0_step_action(
    conn: &mut Connection,
    req: &ActionRequest,
    phases: &[&str],
    act: impl FnOnce(&mut Connection, &str) -> Result<(), SessionError>,
) -> Result<ActionResponse, ()> {
    let goal_id = match resolve_phase0_goal(conn, req, phases, false)? {
        Ok(gid) => gid,
        Err(resp) => return Ok(resp),
    };
    match act(conn, &goal_id) {
        Ok(()) => Ok(done_with_goal_effect(req, goal_id)),
        Err(err) => map_session_error(req, err),
    }
}

/// A choice on the `proof_failed` row (§27.5), for the bundle the row is about now. The
/// manager does the work later, so the answer only says that it took the request.
fn failed_proof_action(
    conn: &mut Connection,
    req: &ActionRequest,
    bundle_id: &str,
    ask: impl FnOnce(
        &orch_store::Transaction<'_>,
        &orch_contract::ProofBundle,
    ) -> Result<(), orch_store::StoreError>,
) -> Result<ActionResponse, ()> {
    if req.expect.item_version.is_some()
        || req.expect.merge_id.is_some()
        || req.expect.blueprint.is_some()
        || !valid_proof_id(bundle_id)
    {
        return Ok(bad_request_response(req));
    }
    let named = load_proof_bundle(conn, ProofSelector::Bundle(bundle_id)).map_err(drop)?;
    let Some(named) = named else {
        return Ok(not_found_response(req));
    };
    if req
        .target
        .as_ref()
        .is_some_and(|t| t.kind != Kind::Goal || t.id != named.goal_id)
    {
        return Ok(bad_request_response(req));
    }
    let meta = orch_store::v4::get_goal_v4_meta(conn, &named.goal_id).map_err(drop)?;
    let running = meta.is_some_and(|m| m.phase == "running");
    let failing = gate::failing(conn, &named.goal_id).map_err(drop)?;
    if !running || failing.is_none_or(|b| b.bundle_id != named.bundle_id) {
        return Ok(crate::control::stale(req.request_id.clone()));
    }
    orch_store::write(conn, |tx| ask(tx, &named)).map_err(drop)?;
    Ok(ActionResponse {
        status: ActionStatus::Accepted,
        ..crate::control::done(req.request_id.clone())
    })
}

/// Take or refuse the package change a worker asked for (§25.5).
fn package_decide_action(
    conn: &mut Connection,
    req: &ActionRequest,
    request_id: &str,
    decision: &str,
    now: f64,
) -> Result<ActionResponse, ()> {
    let approve = match decision {
        "approve" => true,
        "reject" => false,
        _ => return Ok(bad_request_response(req)),
    };
    if req.expect.merge_id.is_some()
        || req.expect.blueprint.is_some()
        || parse_id(request_id, Some(Kind::PackageRequest)).is_err()
        || req
            .target
            .as_ref()
            .is_some_and(|t| t.kind != Kind::PackageRequest || t.id != request_id)
    {
        return Ok(bad_request_response(req));
    }
    Ok(
        match packages::decide(conn, request_id, approve, now).map_err(drop)? {
            Decided::Done if approve => ActionResponse {
                // The installation comes now.
                status: ActionStatus::Accepted,
                ..crate::control::done(req.request_id.clone())
            },
            Decided::Done => crate::control::done(req.request_id.clone()),
            Decided::NotFound => not_found_response(req),
            Decided::Stale => crate::control::stale(req.request_id.clone()),
        },
    )
}

/// A key of screen 1 that saves the design on it as its next version.
fn blueprint_change(
    conn: &mut Connection,
    req: &ActionRequest,
    change: impl FnOnce(
        &mut Connection,
        &str,
        &BlueprintRef,
    ) -> Result<UpdateBlueprintOutcome, BlueprintError>,
) -> Result<ActionResponse, ()> {
    let goal_id = match resolve_phase0_goal(conn, req, &["blueprint"], true)? {
        Ok(gid) => gid,
        Err(resp) => return Ok(resp),
    };
    let expect_bp = if let Some(bp) = &req.expect.blueprint {
        bp.clone()
    } else {
        let Some(latest) = (match load_blueprint(conn, &goal_id, None) {
            Ok(bp) => bp,
            Err(err) => return map_blueprint_error(req, err),
        }) else {
            return Ok(not_found_response(req));
        };
        BlueprintRef {
            goal_id: latest.goal_id,
            version: latest.version,
            hash: latest.hash,
        }
    };
    match change(conn, &goal_id, &expect_bp) {
        Ok(UpdateBlueprintOutcome::Updated(_)) => Ok(done_with_goal_effect(req, goal_id)),
        Ok(UpdateBlueprintOutcome::Stale) => Ok(crate::control::stale(req.request_id.clone())),
        Ok(UpdateBlueprintOutcome::NotFound) => Ok(not_found_response(req)),
        Err(err) => map_blueprint_error(req, err),
    }
}

fn prepare_retry_action(
    conn: &mut Connection,
    req: &ActionRequest,
    now: f64,
) -> Result<ActionResponse, ()> {
    let goal_id = match resolve_phase0_goal(conn, req, &["prep_failed"], false)? {
        Ok(gid) => gid,
        Err(resp) => return Ok(resp),
    };
    match prepare_retry(conn, &goal_id, now) {
        Ok(_) => Ok(done_with_goal_effect(req, goal_id)),
        Err(err) => map_session_error(req, err),
    }
}

fn prepare_back_to_blueprint_action(
    conn: &mut Connection,
    req: &ActionRequest,
    now: f64,
) -> Result<ActionResponse, ()> {
    let goal_id = match resolve_phase0_goal(conn, req, &["prep_failed", "planning"], false)? {
        Ok(gid) => gid,
        Err(resp) => return Ok(resp),
    };
    match prepare_back_to_blueprint(conn, &goal_id, now) {
        Ok(_) => Ok(done_with_goal_effect(req, goal_id)),
        Err(err) => map_session_error(req, err),
    }
}

fn phase0_launch_action(
    conn: &mut Connection,
    req: &ActionRequest,
    mode: LaunchMode,
    now: f64,
) -> Result<ActionResponse, ()> {
    let goal_id = match resolve_phase0_goal(conn, req, &["launching"], false)? {
        Ok(gid) => gid,
        Err(resp) => return Ok(resp),
    };
    match launch_goal(conn, &goal_id, mode, now) {
        Ok(outcome) => {
            let mut effects = Vec::with_capacity(1 + outcome.created_card_ids.len());
            effects.push(TargetRef {
                kind: Kind::Goal,
                id: outcome.goal_id,
            });
            for card_id in outcome.created_card_ids {
                effects.push(TargetRef {
                    kind: Kind::Card,
                    id: card_id,
                });
            }
            Ok(ActionResponse {
                request_id: req.request_id.clone(),
                status: ActionStatus::Done,
                receipt: None,
                error: None,
                challenge: None,
                effects,
                result: None,
            })
        }
        Err(err) => map_session_error(req, err),
    }
}

fn parse_peek_args(args: &Map<String, Value>) -> Result<(&str, i64), WireError> {
    if args.is_empty() || args.len() > 2 {
        return Err(WireError::new(ErrorCode::BadRequest));
    }
    let mut attempt_id: Option<&str> = None;
    let mut since_index: i64 = 0;
    for (key, value) in args {
        match key.as_str() {
            "attempt_id" => {
                let Value::String(id) = value else {
                    return Err(WireError::new(ErrorCode::BadRequest));
                };
                if parse_id(id, Some(Kind::Attempt)).is_err() {
                    return Err(WireError::new(ErrorCode::BadRequest));
                }
                attempt_id = Some(id.as_str());
            }
            "since_index" => {
                let Some(idx) = value.as_i64() else {
                    return Err(WireError::new(ErrorCode::BadRequest));
                };
                if idx < 0 {
                    return Err(WireError::new(ErrorCode::BadRequest));
                }
                since_index = idx;
            }
            _ => return Err(WireError::new(ErrorCode::BadRequest)),
        }
    }
    let Some(attempt_id) = attempt_id else {
        return Err(WireError::new(ErrorCode::BadRequest));
    };
    Ok((attempt_id, since_index))
}

fn parse_raw_log_args(args: &Map<String, Value>) -> Result<(&str, i64), WireError> {
    if args.len() != 2 {
        return Err(WireError::new(ErrorCode::BadRequest));
    }
    let Some(Value::String(attempt_id)) = args.get("attempt_id") else {
        return Err(WireError::new(ErrorCode::BadRequest));
    };
    if parse_id(attempt_id, Some(Kind::Attempt)).is_err() {
        return Err(WireError::new(ErrorCode::BadRequest));
    }
    let Some(page) = args.get("page").and_then(Value::as_i64) else {
        return Err(WireError::new(ErrorCode::BadRequest));
    };
    if page < 0 {
        return Err(WireError::new(ErrorCode::BadRequest));
    }
    Ok((attempt_id.as_str(), page))
}

/// The `dirty_files` of the `brief.landing.fallback_dirty` banner, which tells the person a
/// landing went to a branch because the source's work tree has uncommitted files: the Screen 0
/// count ([`dirty_files`]), which runs no program the folder names. Nothing gates on it. It is
/// at least 1, as the banner says there are such files, and 1 when the count is unknown (git
/// failed, or only a filter the folder names could tell whether a file changed): that is all the
/// fallback itself claims, while a larger number would make files up.
pub(crate) fn count_dirty_files(source_repo: &Path, guard: &FolderGuard) -> i64 {
    dirty_files(source_repo, guard).map_or(1, |n| n.max(1))
}

fn parse_folder_path_arg(args: &Map<String, Value>) -> Result<&str, WireError> {
    if args.len() != 1 {
        return Err(WireError::new(ErrorCode::BadRequest));
    }
    let Some(Value::String(path)) = args.get("path") else {
        return Err(WireError::new(ErrorCode::BadRequest));
    };
    if path.trim().is_empty() || path.contains('\0') {
        return Err(WireError::new(ErrorCode::BadRequest));
    }
    Ok(path.as_str())
}

fn parse_autocomplete_arg(args: &Map<String, Value>) -> Result<&str, WireError> {
    match (args.len(), args.get("prefix")) {
        (1, Some(Value::String(prefix))) => Ok(prefix),
        _ => Err(WireError::new(ErrorCode::BadRequest)),
    }
}

#[derive(Clone, Copy, Debug)]
enum DiffSelector<'a> {
    Goal(&'a str),
    Card(&'a str),
}

fn parse_diff_args(
    args: &Map<String, Value>,
) -> Result<(DiffSelector<'_>, Option<&str>), WireError> {
    let mut goal_id: Option<&str> = None;
    let mut card_id: Option<&str> = None;
    let mut path: Option<&str> = None;
    for (key, val) in args {
        match key.as_str() {
            "goal_id" => {
                let Some(id) = val.as_str() else {
                    return Err(WireError::new(ErrorCode::BadRequest));
                };
                parse_canonical_id(id, Some(Kind::Goal))
                    .map_err(|_| WireError::new(ErrorCode::BadRequest))?;
                goal_id = Some(id);
            }
            "card_id" => {
                let Some(id) = val.as_str() else {
                    return Err(WireError::new(ErrorCode::BadRequest));
                };
                parse_canonical_id(id, Some(Kind::Card))
                    .map_err(|_| WireError::new(ErrorCode::BadRequest))?;
                card_id = Some(id);
            }
            "path" => {
                let Some(p) = val.as_str() else {
                    return Err(WireError::new(ErrorCode::BadRequest));
                };
                if !valid_relative_path(p) {
                    return Err(WireError::new(ErrorCode::BadRequest));
                }
                path = Some(p);
            }
            _ => return Err(WireError::new(ErrorCode::BadRequest)),
        }
    }
    let selector = match (goal_id, card_id) {
        (Some(id), None) => DiffSelector::Goal(id),
        (None, Some(id)) => DiffSelector::Card(id),
        _ => return Err(WireError::new(ErrorCode::BadRequest)),
    };
    Ok((selector, path))
}

fn repo_canonical_path(conn: &Connection, repo_id: &str) -> Result<Option<PathBuf>, WireError> {
    let mut stmt = conn
        .prepare("SELECT canonical_path FROM repos WHERE id = ?1")
        .map_err(|_| WireError::new(ErrorCode::Internal))?;
    let mut rows = stmt
        .query([repo_id])
        .map_err(|_| WireError::new(ErrorCode::Internal))?;
    let Some(row) = rows
        .next()
        .map_err(|_| WireError::new(ErrorCode::Internal))?
    else {
        return Ok(None);
    };
    let path: String = row
        .get(0)
        .map_err(|_| WireError::new(ErrorCode::Internal))?;
    if path.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(PathBuf::from(path)))
}

fn map_diff_error(err: DiffError) -> WireError {
    match err {
        DiffError::InvalidPath => WireError::new(ErrorCode::BadRequest),
        DiffError::InvalidRevision(_) => WireError::new(ErrorCode::NotFound),
        DiffError::Io(io_err) if io_err.kind() == std::io::ErrorKind::NotFound => {
            WireError::new(ErrorCode::NotFound)
        }
        DiffError::GitFailed { .. } | DiffError::Io(_) | DiffError::Store(_) => {
            WireError::new(ErrorCode::Internal)
        }
    }
}

fn query_diff(
    db_path: &Path,
    selector: DiffSelector<'_>,
    path: Option<&str>,
) -> Result<orch_contract::DiffView, WireError> {
    let ro =
        orch_store::open_read_only(db_path).map_err(|_| WireError::new(ErrorCode::Internal))?;
    match selector {
        DiffSelector::Goal(goal_id) => {
            let goal = orch_store::read::get_goal(&ro, goal_id)
                .map_err(|_| WireError::new(ErrorCode::Internal))?
                .ok_or_else(|| WireError::new(ErrorCode::NotFound))?;
            let repo_path = repo_canonical_path(&ro, &goal.repo_id)?
                .ok_or_else(|| WireError::new(ErrorCode::NotFound))?;
            if !repo_path.exists() {
                return Err(WireError::new(ErrorCode::NotFound));
            }
            let mut stmt = ro
                .prepare(
                    "SELECT m.expected_old_sha, m.candidate_sha \
                     FROM merges m \
                     JOIN cards c ON c.id = m.card_id \
                     WHERE c.goal_id = ?1 \
                       AND m.status = 'merged' \
                       AND m.expected_old_sha IS NOT NULL AND m.expected_old_sha != '' \
                       AND m.candidate_sha IS NOT NULL AND m.candidate_sha != '' \
                     ORDER BY COALESCE(m.merged_at, m.updated_at) ASC, m.rowid ASC",
                )
                .map_err(|_| WireError::new(ErrorCode::Internal))?;
            let rows = stmt
                .query_map([goal_id], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|_| WireError::new(ErrorCode::Internal))?;
            let mut first_base: Option<String> = None;
            let mut last_head: Option<String> = None;
            for item in rows {
                let (base, head) = item.map_err(|_| WireError::new(ErrorCode::Internal))?;
                if first_base.is_none() {
                    first_base = Some(base);
                }
                last_head = Some(head);
            }
            let (Some(base), Some(head)) = (first_base, last_head) else {
                return Err(WireError::new(ErrorCode::NotFound));
            };
            let mut view = diff_view(&repo_path, &base, &head, path).map_err(map_diff_error)?;
            name_cards(&ro, &repo_path, goal_id, &mut view).map_err(map_diff_error)?;
            Ok(view)
        }
        DiffSelector::Card(card_id) => {
            let card = orch_store::read::get_card(&ro, card_id)
                .map_err(|_| WireError::new(ErrorCode::Internal))?
                .ok_or_else(|| WireError::new(ErrorCode::NotFound))?;
            let repo_path = repo_canonical_path(&ro, &card.repo_id)?
                .ok_or_else(|| WireError::new(ErrorCode::NotFound))?;
            if !repo_path.exists() {
                return Err(WireError::new(ErrorCode::NotFound));
            }
            // An undone merge is no longer the card's change, and its revert never was (§26.4).
            let merge_pair: Option<(String, String)> = {
                let mut stmt = ro
                    .prepare(
                        "SELECT expected_old_sha, candidate_sha \
                         FROM merges m \
                         WHERE card_id = ?1 \
                           AND status IN ('merged', 'committing') \
                           AND revert_of IS NULL \
                           AND NOT EXISTS (SELECT 1 FROM merges r \
                                           WHERE r.revert_of = m.id AND r.status = 'merged') \
                           AND expected_old_sha IS NOT NULL AND expected_old_sha != '' \
                           AND candidate_sha IS NOT NULL AND candidate_sha != '' \
                         ORDER BY CASE WHEN status = 'merged' THEN 0 ELSE 1 END ASC, \
                                  COALESCE(merged_at, updated_at) DESC, \
                                  rowid DESC \
                         LIMIT 1",
                    )
                    .map_err(|_| WireError::new(ErrorCode::Internal))?;
                let mut rows = stmt
                    .query([card_id])
                    .map_err(|_| WireError::new(ErrorCode::Internal))?;
                match rows
                    .next()
                    .map_err(|_| WireError::new(ErrorCode::Internal))?
                {
                    Some(row) => Some((
                        row.get::<_, String>(0)
                            .map_err(|_| WireError::new(ErrorCode::Internal))?,
                        row.get::<_, String>(1)
                            .map_err(|_| WireError::new(ErrorCode::Internal))?,
                    )),
                    None => None,
                }
            };
            if let Some((base, head)) = merge_pair {
                return diff_view(&repo_path, &base, &head, path).map_err(map_diff_error);
            }
            let mut stmt = ro
                .prepare(
                    "SELECT id, base_sha, \
                            iif(offering_id = 'human' AND outcome = 'succeeded', result_tree, NULL) \
                     FROM attempts WHERE card_id = ?1 AND base_sha != '' \
                     ORDER BY started_at DESC, rowid DESC",
                )
                .map_err(|_| WireError::new(ErrorCode::Internal))?;
            let attempts = stmt
                .query_map([card_id], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                })
                .map_err(|_| WireError::new(ErrorCode::Internal))?;
            for item in attempts {
                let (attempt_id, base_sha, own_fix) =
                    item.map_err(|_| WireError::new(ErrorCode::Internal))?;
                let Ok(checked) = check_attempt_id(&attempt_id) else {
                    continue;
                };
                // Only a worker's snapshot has a ref. A person's fix is the tree they handed in.
                let head = own_fix.unwrap_or_else(|| format!("{WIP_PREFIX}{checked}"));
                match diff_view(&repo_path, &base_sha, &head, path) {
                    Ok(view) => return Ok(view),
                    Err(DiffError::InvalidRevision(_)) => continue,
                    Err(err) => return Err(map_diff_error(err)),
                }
            }
            Err(WireError::new(ErrorCode::NotFound))
        }
    }
}

/// How many edits of protected files (§9.3) are in the change of `card` that `diff` shows.
/// `None`: git could not tell.
fn protected_edits(
    abs_root: &Path,
    conn: &Connection,
    card: &orch_store::read::CardRow,
    diff: &orch_contract::DiffView,
) -> Option<i64> {
    let repo = orch_store::work::get_repo(conn, &card.repo_id).ok()??;
    let git = canonical_of(abs_root, &repo).ok()?;
    let changes = git
        .changes::<&str>(&diff.base_short, &diff.head_short, &[])
        .ok()?;
    let edits = nonexec::protected_edits(&git, &changes, parse_kind(&card.kind)?).ok()?;
    i64::try_from(edits).ok()
}

fn parse_briefing_id_arg(args: &Map<String, Value>) -> Result<&str, WireError> {
    if args.len() != 1 {
        return Err(WireError::new(ErrorCode::BadRequest));
    }
    let Some(Value::String(id)) = args.get("briefing_id") else {
        return Err(WireError::new(ErrorCode::BadRequest));
    };
    parse_canonical_id(id, Some(Kind::Briefing))
        .map_err(|_| WireError::new(ErrorCode::BadRequest))?;
    Ok(id.as_str())
}

fn parse_briefings_limit_arg(args: &Map<String, Value>) -> Result<usize, WireError> {
    if args.is_empty() {
        return Ok(DEFAULT_BRIEFINGS_LIMIT);
    }
    if args.len() != 1 {
        return Err(WireError::new(ErrorCode::BadRequest));
    }
    let Some(val) = args.get("limit") else {
        return Err(WireError::new(ErrorCode::BadRequest));
    };
    let Some(n) = val.as_u64().filter(|&n| n >= 1) else {
        return Err(WireError::new(ErrorCode::BadRequest));
    };
    Ok(usize::try_from(n)
        .unwrap_or(MAX_CACHED_BRIEFINGS)
        .min(MAX_CACHED_BRIEFINGS))
}

fn mark_briefing_read(
    conn: &mut Connection,
    req: &ActionRequest,
    briefing_id: &str,
    now: f64,
) -> Result<ActionResponse, ()> {
    if parse_canonical_id(briefing_id, Some(Kind::Briefing)).is_err() {
        return Ok(crate::control::rejected(
            req.request_id.clone(),
            ErrorCode::BadRequest.as_str(),
            MessageKey::ErrorBadRequest,
        ));
    }
    if let Some(target) = &req.target
        && (target.kind != Kind::Briefing || target.id != briefing_id)
    {
        return Ok(crate::control::rejected(
            req.request_id.clone(),
            ErrorCode::BadRequest.as_str(),
            MessageKey::ErrorBadRequest,
        ));
    }
    if let Some(item_id) = &req.item_id
        && *item_id != format!("briefing_unread:{briefing_id}")
    {
        return Ok(crate::control::rejected(
            req.request_id.clone(),
            ErrorCode::BadRequest.as_str(),
            MessageKey::ErrorBadRequest,
        ));
    }
    if orch_store::user_version(conn).map_err(drop)? < 4 {
        return Ok(refused(req));
    }
    let found = orch_store::write(conn, |tx| {
        let Some(row) = orch_store::v4::get_raw_briefing(tx, briefing_id)? else {
            return Ok(false);
        };
        if decode_raw_briefing(&row).is_none() {
            return Ok(false);
        }
        let _ = orch_store::v4::mark_briefing_read(tx, briefing_id, now)?;
        Ok(true)
    })
    .map_err(drop)?;
    if !found {
        return Ok(crate::control::rejected(
            req.request_id.clone(),
            ErrorCode::NotFound.as_str(),
            MessageKey::ErrorNotFound,
        ));
    }
    Ok(ActionResponse {
        request_id: req.request_id.clone(),
        status: ActionStatus::Done,
        receipt: None,
        error: None,
        challenge: None,
        effects: Vec::new(),
        result: None,
    })
}

fn submit_feedback_action(
    conn: &mut Connection,
    req: &ActionRequest,
    goal_id: &str,
    text: &str,
    now: f64,
) -> Result<(ActionResponse, Vec<UxEventBody>), ()> {
    if parse_canonical_id(goal_id, Some(Kind::Goal)).is_err()
        || req.item_id.is_some()
        || req.expect.item_version.is_some()
        || req.expect.blueprint.is_some()
        || req.expect.merge_id.is_some()
    {
        return Ok((
            crate::control::rejected(
                req.request_id.clone(),
                ErrorCode::BadRequest.as_str(),
                MessageKey::ErrorBadRequest,
            ),
            Vec::new(),
        ));
    }
    if let Some(target) = &req.target
        && (target.kind != Kind::Goal || target.id != goal_id)
    {
        return Ok((
            crate::control::rejected(
                req.request_id.clone(),
                ErrorCode::BadRequest.as_str(),
                MessageKey::ErrorBadRequest,
            ),
            Vec::new(),
        ));
    }
    if orch_store::user_version(conn).map_err(drop)? < 4 {
        return Ok((refused(req), Vec::new()));
    }
    match submit_feedback(conn, goal_id, text, now).map_err(drop)? {
        SubmitOutcome::Accepted(events) => Ok((
            ActionResponse {
                request_id: req.request_id.clone(),
                status: ActionStatus::Done,
                receipt: Some(events.receipt),
                error: None,
                challenge: None,
                effects: Vec::new(),
                result: None,
            },
            vec![events.receipt_event, events.banner_event],
        )),
        SubmitOutcome::InvalidInput => Ok((
            crate::control::rejected(
                req.request_id.clone(),
                ErrorCode::BadRequest.as_str(),
                MessageKey::ErrorBadRequest,
            ),
            Vec::new(),
        )),
        SubmitOutcome::GoalNotFound => Ok((
            crate::control::rejected(
                req.request_id.clone(),
                ErrorCode::NotFound.as_str(),
                MessageKey::ErrorNotFound,
            ),
            Vec::new(),
        )),
        SubmitOutcome::GoalNotActive => Ok((
            crate::control::rejected(
                req.request_id.clone(),
                ErrorCode::Conflict.as_str(),
                MessageKey::ErrorConflict,
            ),
            Vec::new(),
        )),
    }
}

fn parse_diagnosis_card_arg(args: &Map<String, Value>) -> Result<&str, WireError> {
    if args.len() != 1 {
        return Err(WireError::new(ErrorCode::BadRequest));
    }
    let Some(Value::String(id)) = args.get("card_id") else {
        return Err(WireError::new(ErrorCode::BadRequest));
    };
    parse_canonical_id(id, Some(Kind::Card)).map_err(|_| WireError::new(ErrorCode::BadRequest))?;
    Ok(id.as_str())
}

fn parse_proof_args(args: &Map<String, Value>) -> Result<ProofSelector<'_>, WireError> {
    if let Some(Value::String(bundle_id)) = args.get("bundle_id") {
        if args.len() != 1 || !valid_proof_id(bundle_id) {
            return Err(WireError::new(ErrorCode::BadRequest));
        }
        return Ok(ProofSelector::Bundle(bundle_id.as_str()));
    }
    if let Some(Value::String(card_id)) = args.get("card_id") {
        if args.len() != 1 || parse_canonical_id(card_id, Some(Kind::Card)).is_err() {
            return Err(WireError::new(ErrorCode::BadRequest));
        }
        return Ok(ProofSelector::Card(card_id.as_str()));
    }
    if let Some(Value::String(goal_id)) = args.get("goal_id") {
        if parse_canonical_id(goal_id, Some(Kind::Goal)).is_err() {
            return Err(WireError::new(ErrorCode::BadRequest));
        }
        let milestone = match args.get("milestone") {
            None => {
                if args.len() != 1 {
                    return Err(WireError::new(ErrorCode::BadRequest));
                }
                None
            }
            Some(val) => {
                if args.len() != 2 {
                    return Err(WireError::new(ErrorCode::BadRequest));
                }
                let m: Milestone = serde_json::from_value(val.clone())
                    .map_err(|_| WireError::new(ErrorCode::BadRequest))?;
                Some(m)
            }
        };
        return Ok(ProofSelector::Goal(goal_id.as_str(), milestone));
    }
    Err(WireError::new(ErrorCode::BadRequest))
}

fn parse_proof_text_arg(args: &Map<String, Value>) -> Result<&str, WireError> {
    if args.len() != 1 {
        return Err(WireError::new(ErrorCode::BadRequest));
    }
    let Some(Value::String(id)) = args.get("artifact_id") else {
        return Err(WireError::new(ErrorCode::BadRequest));
    };
    if parse_artifact_id(id).is_none() {
        return Err(WireError::new(ErrorCode::BadRequest));
    }
    Ok(id.as_str())
}

/// The routes a held card of `kind` can go on with: neither off nor stopped, and of the card's
/// own role once a policy is applied.
fn diagnosis_routes_from_db(conn: &Connection, kind: &str) -> Vec<RouteOption> {
    let stops = orch_store::read::active_stops(conn).unwrap_or_default();
    let is_stopped = |id: &str, vendor: &str| {
        stops.iter().any(|s| {
            (s.scope == "offering" && s.target.as_deref() == Some(id))
                || (s.scope == "vendor" && s.target.as_deref() == Some(vendor))
        })
    };
    let Ok(mut stmt) = conn.prepare(
        "SELECT id, model_vendor FROM offerings \
         WHERE in_config = 1 AND disabled = 0 \
         ORDER BY id ASC",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
    else {
        return Vec::new();
    };
    let mut open: Vec<_> = rows
        .flatten()
        .filter(|(id, vendor)| !is_stopped(id, vendor))
        .collect();
    if let Some(routes) = crate::manager::apply::card_routes(conn, kind) {
        open = routes
            .into_iter()
            .map(|o| (o.id, o.model_vendor))
            .filter(|route| open.contains(route))
            .collect();
    }
    open.iter()
        .map(|(id, vendor)| route_option(id, vendor))
        .collect()
}

fn set_skill_excluded_action(
    conn: &mut Connection,
    req: &ActionRequest,
    skill_id: &str,
    excluded: bool,
    now: f64,
) -> Result<ActionResponse, ()> {
    if parse_canonical_id(skill_id, Some(Kind::Skill)).is_err()
        || req.item_id.is_some()
        || req.expect.item_version.is_some()
        || req.expect.blueprint.is_some()
        || req.expect.merge_id.is_some()
    {
        return Ok(crate::control::rejected(
            req.request_id.clone(),
            ErrorCode::BadRequest.as_str(),
            MessageKey::ErrorBadRequest,
        ));
    }
    if let Some(target) = &req.target
        && (target.kind != Kind::Skill || target.id != skill_id)
    {
        return Ok(crate::control::rejected(
            req.request_id.clone(),
            ErrorCode::BadRequest.as_str(),
            MessageKey::ErrorBadRequest,
        ));
    }
    if orch_store::user_version(conn).map_err(drop)? < 4 {
        return Ok(refused(req));
    }
    let Some(_) = set_skill_excluded(conn, skill_id, excluded, now).map_err(drop)? else {
        return Ok(crate::control::rejected(
            req.request_id.clone(),
            ErrorCode::NotFound.as_str(),
            MessageKey::ErrorNotFound,
        ));
    };
    Ok(ActionResponse {
        request_id: req.request_id.clone(),
        status: ActionStatus::Done,
        receipt: None,
        error: None,
        challenge: None,
        effects: Vec::new(),
        result: None,
    })
}

impl Handler for EngineHandler {
    fn query(
        &self,
        name: &str,
        args: &Map<String, Value>,
        _peer: &PeerContext,
    ) -> Result<Value, WireError> {
        let feed = lock(&self.board.feed);
        match name {
            "snapshot" => {
                let snapshot = feed
                    .as_ref()
                    .ok_or_else(|| WireError::new(ErrorCode::Busy))?
                    .snapshot();
                serde_json::to_value(snapshot).map_err(|_| WireError::new(ErrorCode::Internal))
            }
            "settings" => {
                if feed.is_none() {
                    return Err(WireError::new(ErrorCode::Busy));
                }
                let control = self
                    .board
                    .control
                    .as_ref()
                    .ok_or_else(|| WireError::new(ErrorCode::NotFound))?;
                let mut view = lock(&control.settings)
                    .clone()
                    .ok_or_else(|| WireError::new(ErrorCode::Busy))?;
                // A recheck changes the CLIs without a change of the settings.
                if let Some(report) = lock(&self.board.detect).as_ref() {
                    view.clis.clone_from(&report.clis);
                }
                serde_json::to_value(view).map_err(|_| WireError::new(ErrorCode::Internal))
            }
            "briefing" => {
                let briefing_id = parse_briefing_id_arg(args)?;
                if feed.is_none() {
                    return Err(WireError::new(ErrorCode::Busy));
                }
                let fallback = {
                    let cache = lock(&self.board.briefings);
                    let cache = cache
                        .as_ref()
                        .ok_or_else(|| WireError::new(ErrorCode::Busy))?;
                    if let Some(found) = cache.recent.iter().find(|b| b.briefing_id == briefing_id)
                    {
                        return serde_json::to_value(found)
                            .map_err(|_| WireError::new(ErrorCode::Internal));
                    }
                    (cache.db_path.clone(), cache.max_rowid)
                };
                drop(feed);
                let (Some(db_path), max_rowid) = fallback else {
                    return Err(WireError::new(ErrorCode::NotFound));
                };
                if max_rowid <= 0 {
                    return Err(WireError::new(ErrorCode::NotFound));
                }
                let ro = orch_store::open_read_only(&db_path)
                    .map_err(|_| WireError::new(ErrorCode::Internal))?;
                if orch_store::user_version(&ro).map_err(|_| WireError::new(ErrorCode::Internal))?
                    < 4
                {
                    return Err(WireError::new(ErrorCode::NotFound));
                }
                let raw =
                    orch_store::v4::get_raw_briefing_at_or_before(&ro, briefing_id, max_rowid)
                        .map_err(|_| WireError::new(ErrorCode::Internal))?;
                let found = raw
                    .as_ref()
                    .and_then(decode_raw_briefing)
                    .ok_or_else(|| WireError::new(ErrorCode::NotFound))?;
                serde_json::to_value(found).map_err(|_| WireError::new(ErrorCode::Internal))
            }
            "briefings" => {
                let limit = parse_briefings_limit_arg(args)?;
                if feed.is_none() {
                    return Err(WireError::new(ErrorCode::Busy));
                }
                let cache = lock(&self.board.briefings);
                let cache = cache
                    .as_ref()
                    .ok_or_else(|| WireError::new(ErrorCode::Busy))?;
                let page: Vec<&Briefing> = cache.recent.iter().take(limit).collect();
                serde_json::to_value(page).map_err(|_| WireError::new(ErrorCode::Internal))
            }
            "folder" => {
                let path = parse_folder_path_arg(args)?;
                if feed.is_none() {
                    return Err(WireError::new(ErrorCode::Busy));
                }
                // Release `feed` before filesystem and git inspection.
                drop(feed);
                let info = inspect_folder(path, &self.board.folder_guard);
                serde_json::to_value(info).map_err(|_| WireError::new(ErrorCode::Internal))
            }
            "doctor" => {
                if !args.is_empty() {
                    return Err(WireError::new(ErrorCode::BadRequest));
                }
                if feed.is_none() {
                    return Err(WireError::new(ErrorCode::Busy));
                }
                let cached = lock(&self.board.doctor);
                let slot = cached
                    .as_ref()
                    .ok_or_else(|| WireError::new(ErrorCode::Busy))?;
                let report = slot
                    .as_ref()
                    .ok_or_else(|| WireError::new(ErrorCode::NotFound))?;
                serde_json::to_value(report).map_err(|_| WireError::new(ErrorCode::Internal))
            }
            "diff" => {
                let (selector, path) = parse_diff_args(args)?;
                if feed.is_none() {
                    return Err(WireError::new(ErrorCode::Busy));
                }
                let db_path = {
                    let cache = lock(&self.board.briefings);
                    cache
                        .as_ref()
                        .ok_or_else(|| WireError::new(ErrorCode::Busy))?
                        .db_path
                        .clone()
                };
                // Release `feed` before read-only SQLite access and git diff execution.
                drop(feed);
                let Some(db_path) = db_path else {
                    return Err(WireError::new(ErrorCode::NotFound));
                };
                let view = query_diff(&db_path, selector, path)?;
                serde_json::to_value(view).map_err(|_| WireError::new(ErrorCode::Internal))
            }
            "skills" => {
                if !args.is_empty() {
                    return Err(WireError::new(ErrorCode::BadRequest));
                }
                if feed.is_none() {
                    return Err(WireError::new(ErrorCode::Busy));
                }
                let cached = lock(&self.board.skills);
                let skills = cached
                    .as_ref()
                    .ok_or_else(|| WireError::new(ErrorCode::Busy))?;
                serde_json::to_value(skills).map_err(|_| WireError::new(ErrorCode::Internal))
            }
            "diagnosis" => {
                let card_id = parse_diagnosis_card_arg(args)?;
                if feed.is_none() {
                    return Err(WireError::new(ErrorCode::Busy));
                }
                let db_path = {
                    let cache = lock(&self.board.briefings);
                    cache
                        .as_ref()
                        .ok_or_else(|| WireError::new(ErrorCode::Busy))?
                        .db_path
                        .clone()
                };
                drop(feed);
                let Some(db_path) = db_path else {
                    return Err(WireError::new(ErrorCode::NotFound));
                };
                let ro = orch_store::open_read_only(&db_path)
                    .map_err(|_| WireError::new(ErrorCode::Internal))?;
                let diff = query_diff(&db_path, DiffSelector::Card(card_id), None).ok();
                let card = orch_store::read::get_card(&ro, card_id)
                    .map_err(|_| WireError::new(ErrorCode::Internal))?
                    .ok_or_else(|| WireError::new(ErrorCode::NotFound))?;
                let routes = diagnosis_routes_from_db(&ro, &card.kind);
                let edits = diff.as_ref().and_then(|diff| {
                    let root = self.board.resolve_abs_state_root(&ro).ok()?;
                    protected_edits(&root, &ro, &card, diff)
                });
                let report = load_diagnosis(&ro, card_id, diff, edits, routes)
                    .map_err(|_| WireError::new(ErrorCode::Internal))?
                    .ok_or_else(|| WireError::new(ErrorCode::NotFound))?;
                serde_json::to_value(report).map_err(|_| WireError::new(ErrorCode::Internal))
            }
            "proof" => {
                let selector = parse_proof_args(args)?;
                if feed.is_none() {
                    return Err(WireError::new(ErrorCode::Busy));
                }
                let db_path = {
                    let cache = lock(&self.board.briefings);
                    cache
                        .as_ref()
                        .ok_or_else(|| WireError::new(ErrorCode::Busy))?
                        .db_path
                        .clone()
                };
                drop(feed);
                let Some(db_path) = db_path else {
                    return Err(WireError::new(ErrorCode::NotFound));
                };
                let ro = orch_store::open_read_only(&db_path)
                    .map_err(|_| WireError::new(ErrorCode::Internal))?;
                let bundle = load_proof_bundle(&ro, selector)
                    .map_err(|_| WireError::new(ErrorCode::Internal))?
                    .ok_or_else(|| WireError::new(ErrorCode::NotFound))?;
                serde_json::to_value(bundle).map_err(|_| WireError::new(ErrorCode::Internal))
            }
            "proof_text" => {
                let artifact_id = parse_proof_text_arg(args)?;
                if feed.is_none() {
                    return Err(WireError::new(ErrorCode::Busy));
                }
                let db_path = {
                    let cache = lock(&self.board.briefings);
                    cache
                        .as_ref()
                        .ok_or_else(|| WireError::new(ErrorCode::Busy))?
                        .db_path
                        .clone()
                };
                drop(feed);
                let Some(db_path) = db_path else {
                    return Err(WireError::new(ErrorCode::NotFound));
                };
                let proof_root = self
                    .board
                    .state_root
                    .clone()
                    .or_else(|| db_path.parent().map(Path::to_path_buf))
                    .ok_or_else(|| WireError::new(ErrorCode::NotFound))?;
                let ro = orch_store::open_read_only(&db_path)
                    .map_err(|_| WireError::new(ErrorCode::Internal))?;
                let text =
                    load_proof_text(&ro, &proof_root, artifact_id).map_err(|err| match err {
                        ProofTextError::NotText => WireError::new(ErrorCode::BadRequest),
                        ProofTextError::NotFound => WireError::new(ErrorCode::NotFound),
                        ProofTextError::Store(_) => WireError::new(ErrorCode::Internal),
                    })?;
                serde_json::to_value(text).map_err(|_| WireError::new(ErrorCode::Internal))
            }
            "autocomplete" => {
                let prefix = parse_autocomplete_arg(args)?;
                let snapshot = feed
                    .as_ref()
                    .ok_or_else(|| WireError::new(ErrorCode::Busy))?
                    .snapshot()
                    .clone();
                drop(feed);
                let control = self.board.control.as_ref();
                if control.is_some_and(|c| !c.autocomplete.load(Ordering::Relaxed)) {
                    return Ok(Value::Array(Vec::new()));
                }
                let stopped = orch_store::read::past_stops(&self.read_only()?)
                    .map_err(|_| WireError::new(ErrorCode::Internal))?;
                serde_json::to_value(autocomplete::candidates(&snapshot, &stopped, prefix))
                    .map_err(|_| WireError::new(ErrorCode::Internal))
            }
            "detect" => {
                if !args.is_empty() {
                    return Err(WireError::new(ErrorCode::BadRequest));
                }
                let at = feed
                    .as_ref()
                    .ok_or_else(|| WireError::new(ErrorCode::Busy))?
                    .snapshot()
                    .at;
                let cached = lock(&self.board.detect).clone();
                drop(feed);
                let report = cached.unwrap_or_else(|| default_detect_report(at));
                if !valid_detect_report(&report) {
                    return Err(WireError::new(ErrorCode::Internal));
                }
                serde_json::to_value(report).map_err(|_| WireError::new(ErrorCode::Internal))
            }
            "orchestration" => {
                if !args.is_empty() {
                    return Err(WireError::new(ErrorCode::BadRequest));
                }
                let view = &feed
                    .as_ref()
                    .ok_or_else(|| WireError::new(ErrorCode::Busy))?
                    .snapshot()
                    .orchestration;
                serde_json::to_value(view).map_err(|_| WireError::new(ErrorCode::Internal))
            }
            "peek" => {
                let (attempt_id, since_index) = parse_peek_args(args)?;
                let model = feed
                    .as_ref()
                    .ok_or_else(|| WireError::new(ErrorCode::Busy))?
                    .snapshot()
                    .cards
                    .iter()
                    .find(|c| c.attempt_id.as_deref() == Some(attempt_id))
                    .and_then(|c| c.model.clone());
                drop(feed);
                let mut peek = lock(&self.board.peek_store);
                if model.is_some() {
                    peek.set_model(attempt_id, model);
                }
                let view = peek
                    .peek_view(attempt_id, since_index)
                    .ok_or_else(|| WireError::new(ErrorCode::NotFound))?;
                serde_json::to_value(view).map_err(|_| WireError::new(ErrorCode::Internal))
            }
            "raw_log" => {
                let (attempt_id, page) = parse_raw_log_args(args)?;
                if feed.is_none() {
                    return Err(WireError::new(ErrorCode::Busy));
                }
                drop(feed);
                let page_view = lock(&self.board.peek_store)
                    .raw_log_page(attempt_id, page)
                    .ok_or_else(|| WireError::new(ErrorCode::NotFound))?;
                serde_json::to_value(page_view).map_err(|_| WireError::new(ErrorCode::Internal))
            }
            "blueprint" => {
                let (goal_id, version) = parse_blueprint_args(args)?;
                if feed.is_none() {
                    return Err(WireError::new(ErrorCode::Busy));
                }
                let db_path = {
                    let cache = lock(&self.board.briefings);
                    cache
                        .as_ref()
                        .ok_or_else(|| WireError::new(ErrorCode::Busy))?
                        .db_path
                        .clone()
                };
                drop(feed);
                let Some(db_path) = db_path else {
                    return Err(WireError::new(ErrorCode::NotFound));
                };
                let ro = orch_store::open_read_only(&db_path)
                    .map_err(|_| WireError::new(ErrorCode::Internal))?;
                let bp = load_blueprint(&ro, goal_id, version)
                    .map_err(|err| match err {
                        BlueprintError::Invalid(_) => WireError::new(ErrorCode::BadRequest),
                        BlueprintError::Store(_) => WireError::new(ErrorCode::Internal),
                    })?
                    .ok_or_else(|| WireError::new(ErrorCode::NotFound))?;
                serde_json::to_value(bp).map_err(|_| WireError::new(ErrorCode::Internal))
            }
            "plan" => {
                let goal_id = parse_plan_args(args)?;
                if feed.is_none() {
                    return Err(WireError::new(ErrorCode::Busy));
                }
                let db_path = {
                    let cache = lock(&self.board.briefings);
                    cache
                        .as_ref()
                        .ok_or_else(|| WireError::new(ErrorCode::Busy))?
                        .db_path
                        .clone()
                };
                drop(feed);
                let Some(db_path) = db_path else {
                    return Err(WireError::new(ErrorCode::NotFound));
                };
                let ro = orch_store::open_read_only(&db_path)
                    .map_err(|_| WireError::new(ErrorCode::Internal))?;
                if orch_store::user_version(&ro).map_err(|_| WireError::new(ErrorCode::Internal))?
                    < 4
                {
                    return Err(WireError::new(ErrorCode::NotFound));
                }
                let Some(row) = orch_store::v4::get_phase0_session(&ro, goal_id)
                    .map_err(|_| WireError::new(ErrorCode::Internal))?
                else {
                    return Err(WireError::new(ErrorCode::NotFound));
                };
                let Some(plan_val) = row.plan else {
                    return Err(WireError::new(ErrorCode::NotFound));
                };
                let plan: PlanPreview = serde_json::from_value(plan_val)
                    .map_err(|_| WireError::new(ErrorCode::NotFound))?;
                if plan.review_rounds < 0 {
                    return Err(WireError::new(ErrorCode::NotFound));
                }
                serde_json::to_value(plan).map_err(|_| WireError::new(ErrorCode::Internal))
            }
            "card_spec" => {
                let subject = parse_card_spec_args(args)?;
                if feed.is_none() {
                    return Err(WireError::new(ErrorCode::Busy));
                }
                drop(feed);
                let ro = self.read_only()?;
                let view = match subject {
                    (Kind::Card, id) => card_spec::card(&ro, id),
                    (_, id) => card_spec::plan(&ro, id),
                }
                .map_err(|_| WireError::new(ErrorCode::Internal))?
                .ok_or_else(|| WireError::new(ErrorCode::NotFound))?;
                let sent = Value::from(view.cards_json.as_str()).to_string();
                if sent.len() > MAX_CARD_SPEC_BYTES
                    || view.card_id.is_some() && view.cards_json.len() > MAX_CARD_JSON_BYTES
                {
                    return Err(WireError::new(ErrorCode::Refused));
                }
                serde_json::to_value(view).map_err(|_| WireError::new(ErrorCode::Internal))
            }
            "events" => {
                let (filter, limit) = parse_events_args(args)?;
                if feed.is_none() {
                    return Err(WireError::new(ErrorCode::Busy));
                }
                drop(feed);
                let page = event_log::page(&self.read_only()?, filter, limit)
                    .map_err(|_| WireError::new(ErrorCode::Internal))?;
                serde_json::to_value(page).map_err(|_| WireError::new(ErrorCode::Internal))
            }
            _ => Err(WireError::new(ErrorCode::NotFound)),
        }
    }

    fn act(&self, req: ActionRequest, peer: &PeerContext) -> Result<ActionResponse, WireError> {
        let run = match self.board.take(&req) {
            Take::Answer(answer) => return *answer,
            Take::Run(run) => run,
        };
        let mut landing = Landing {
            board: &self.board,
            run,
            req: req.clone(),
            landed: false,
        };
        let answer = self.run(req, peer.shows_folders);
        self.board.land(run, &landing.req, &answer);
        landing.landed = true;
        answer
    }

    fn subscribe(
        &self,
        since_seq: Option<i64>,
        lease: bool,
        _peer: &PeerContext,
    ) -> Result<Box<dyn EventSource>, WireError> {
        // What the screen missed is decided now, under the feed's lock: a heartbeat sent
        // before its first read would make a number ahead of the feed look current.
        let (last, pending) = {
            let feed = lock(&self.board.feed);
            let feed = feed
                .as_ref()
                .ok_or_else(|| WireError::new(ErrorCode::Busy))?;
            match since_seq.map(|seq| (seq, feed.since(seq))) {
                None => (feed.seq(), VecDeque::new()),
                Some((_, Catchup::Resync(event))) => (feed.seq(), VecDeque::from([*event])),
                Some((seq, Catchup::Events(events))) => {
                    (events.last().map_or(seq, |e| e.seq), events.into())
                }
            }
        };
        let lease = lease.then(|| self.board.take_lease()).transpose()?;
        Ok(Box::new(Stream {
            board: Arc::clone(&self.board),
            last,
            pending,
            lease,
        }))
    }
}

/// One screen's events after the `seq` it has seen.
struct Stream {
    board: Arc<Board>,
    last: i64,
    pending: VecDeque<UxEvent>,
    lease: Option<u64>,
}

impl EventSource for Stream {
    fn next(&mut self, wait: Duration) -> Option<UxEvent> {
        if let Some(event) = self.pending.pop_front() {
            return Some(event);
        }
        let deadline = Instant::now() + wait;
        let mut feed = lock(&self.board.feed);
        loop {
            if let Some(f) = feed.as_mut() {
                // The first stream to find the feed quiet for a heartbeat's time sends it
                // into the feed, where every stream reads the same one.
                let mut sent = lock(&self.board.sent);
                let quiet = sent.elapsed();
                if quiet >= self.board.beat {
                    f.beat(f.snapshot().at + quiet.as_secs_f64());
                    *sent = Instant::now();
                    self.board.changed.notify_all();
                }
                drop(sent);
                match f.since(self.last) {
                    Catchup::Events(events) if !events.is_empty() => {
                        self.last = events.last().map_or(self.last, |e| e.seq);
                        self.pending.extend(events);
                        return self.pending.pop_front();
                    }
                    Catchup::Resync(event) => {
                        // The screen fetches a new snapshot; the stream goes on from here.
                        self.last = f.seq();
                        return Some(*event);
                    }
                    Catchup::Events(_) => {}
                }
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            let beat = self
                .board
                .beat
                .saturating_sub(lock(&self.board.sent).elapsed());
            let left = left.min(beat.max(Duration::from_millis(1)));
            feed = self
                .board
                .changed
                .wait_timeout(feed, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    fn renew_lease(&mut self) -> bool {
        self.lease.is_some_and(|id| self.board.renew_lease(id))
    }

    fn on_peer_gone(&self) -> Option<Box<dyn FnOnce() + Send>> {
        // The release on drop then changes nothing.
        let (board, id) = (Arc::clone(&self.board), self.lease?);
        Some(Box::new(move || board.release_lease(id)))
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        if let Some(id) = self.lease {
            self.board.release_lease(id);
        }
    }
}

/// The manager thread's end of the inbox.
pub struct Desk {
    inbox: Receiver<Inbox>,
    board: Arc<Board>,
}

impl Desk {
    /// A connected handler and desk around one board.
    #[must_use]
    pub fn pair(stop_file: PathBuf, now: fn() -> f64) -> (EngineHandler, Self) {
        Self::pair_with(stop_file, now, Board::new())
    }

    /// [`Self::pair`] around `board`, such as one [`Board::reading`] a control folder.
    #[must_use]
    pub fn pair_with(stop_file: PathBuf, now: fn() -> f64, board: Board) -> (EngineHandler, Self) {
        let (send, inbox) = mpsc::channel();
        *board.stop_file() = Some(stop_file.clone());
        let board = Arc::new(board);
        (
            EngineHandler::new(Arc::clone(&board), send, stop_file, now),
            Self { inbox, board },
        )
    }

    #[must_use]
    pub fn board(&self) -> &Board {
        &self.board
    }

    /// The next waiting action, waiting at most `wait` for one.
    #[must_use]
    pub fn next(&self, wait: Duration) -> Option<Ticket> {
        let message = if wait.is_zero() {
            self.inbox.try_recv().ok()
        } else {
            self.inbox.recv_timeout(wait).ok()
        };
        message.map(|Inbox::Human(ticket)| ticket)
    }

    /// Lets go of every action still waiting for the manager thread and of any sent from
    /// now on: their askers answer without it, as when it does not take them in time (a
    /// full stop whose file is there is accepted, anything else is busy).
    pub fn close(&mut self) {
        let (_, closed) = mpsc::channel();
        drop(std::mem::replace(&mut self.inbox, closed));
    }
}

fn valid_harness_name(harness: &str) -> bool {
    !harness.trim().is_empty() && !harness.chars().any(char::is_control)
}

fn default_detect_report(at: f64) -> DetectReport {
    let platform = detect_platform();
    let terminal = detect_terminal(None, None, &platform.os);
    build_detect_report(DetectInputs {
        at,
        clis: Vec::new(),
        docker: DockerDetect {
            installed: false,
            running: false,
            version: None,
            memory_gib: None,
        },
        git_ok: true,
        python_ok: true,
        platform,
        terminal,
        folder: FolderInfo {
            path_display: ".".to_owned(),
            kind: FolderKind::Empty,
            default_branch: None,
            dirty_files: None,
            manifests: Vec::new(),
            languages: Vec::new(),
        },
        locale: Locale::Ko,
        loose_secret_accounts: Vec::new(),
        agent_terminal: false,
        tested_version_specs: BTreeMap::new(),
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use orch_contract::{ActionKind, Expect, UxEventBody};
    use orch_store::read;

    use super::*;
    use crate::peercheck::{PeerLevel, PeerVerdict};

    const SHORT: Duration = Duration::from_millis(60);

    thread_local! {
        /// Database loads (briefings, doctor report and skills, or the applied bundle) and
        /// plans of the control folder that [`Board::publish`] made on this thread.
        pub(super) static LOADS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        pub(super) static PLANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// The manager's answer, publishing to `board` as the resident does.
    fn answer(
        conn: &mut Connection,
        board: &Board,
        req: &ActionRequest,
        running: i64,
        now: f64,
    ) -> Result<ActionResponse, WireError> {
        board.answer(conn, &EngineFacts::new("run-1", now), req, running, now)
    }

    fn se4() -> ActionRequest {
        request(
            ActionKind::Se4Decide,
            ActionParams::Se4Decide {
                item_id: "i-1".into(),
                decision: "approve".into(),
            },
        )
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        db: PathBuf,
        stop_file: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let db = dir.path().join("orch.db");
            orch_store::migrate(&mut orch_store::open(&db).unwrap()).unwrap();
            let stop_file = dir.path().join("stop-request");
            Self {
                _dir: dir,
                db,
                stop_file,
            }
        }

        fn conn(&self) -> Connection {
            orch_store::open(&self.db).unwrap()
        }

        /// A handler that gives up after [`SHORT`], and its desk.
        fn pair(&self) -> (EngineHandler, Desk) {
            let (mut handler, desk) = Desk::pair(self.stop_file.clone(), || 1_765_400_000.0);
            handler.human_wait = SHORT;
            handler.stop_wait = SHORT;
            (handler, desk)
        }
    }

    fn peer() -> PeerContext {
        PeerContext::new(
            None,
            PeerVerdict {
                level: PeerLevel::Operate,
                reasons: Vec::new(),
                agent: None,
            },
        )
    }

    fn request(action: ActionKind, params: ActionParams) -> ActionRequest {
        ActionRequest {
            request_id: "r-1".into(),
            action,
            item_id: None,
            target: None,
            params,
            expect: Expect {
                snapshot_seq: None,
                item_version: None,
                blueprint: None,
                merge_id: None,
            },
        }
    }

    fn stop(scope: &str, target: Option<&str>) -> ActionRequest {
        request(
            ActionKind::Stop,
            ActionParams::Stop {
                scope: scope.into(),
                target: target.map(Into::into),
            },
        )
    }

    fn pause() -> ActionRequest {
        request(
            ActionKind::Pause,
            ActionParams::Pause {
                scope: "all".into(),
                target: None,
            },
        )
    }

    /// Answers every action on `conn` as the manager thread does, until `done`.
    fn manager(desk: &Desk, conn: &mut Connection, done: &AtomicBool) {
        while !done.load(Ordering::SeqCst) {
            if let Some(ticket) = desk.next(Duration::from_millis(10)) {
                ticket.answer(|req| answer(conn, desk.board(), req, 0, 2_000.0));
            }
        }
    }

    /// §7.1: the new baseline is what the person was shown. What came to it since, before
    /// they confirmed or before they pressed the row, waits for them again.
    #[test]
    fn a_resume_counts_only_for_the_changed_repository_the_person_was_shown() {
        let f = Fixture::new();
        let mut conn = f.conn();
        let board = Board::new();
        let see = |conn: &mut Connection, hooks: &str, now| {
            let seen = serde_json::json!({ "hooks": hooks });
            orch_store::write(conn, |tx| {
                crate::control::stop_for_repository(
                    tx,
                    "R1",
                    &[format!("hooks: added {hooks}")],
                    Some(&seen),
                    now,
                )
                .map_err(|_| orch_store::StoreError::Invalid("pause"))
            })
            .unwrap();
        };
        let ask = |id: &str, version| ActionRequest {
            request_id: id.into(),
            item_id: Some("resume_scope:R1".into()),
            expect: Expect {
                item_version: Some(version),
                ..pause().expect
            },
            ..request(
                ActionKind::Resume,
                ActionParams::Resume {
                    scope: "repo".into(),
                    target: Some("R1".into()),
                },
            )
        };
        let confirm = |id: &str, asked: ActionResponse| ActionRequest {
            request_id: id.into(),
            ..request(
                ActionKind::Confirm,
                ActionParams::Confirm {
                    challenge_id: asked.challenge.expect("a challenge").challenge_id,
                },
            )
        };
        let accepted =
            |conn: &Connection| read::kv_get(conn, &crate::control::integrity_key("R1")).unwrap();
        see(&mut conn, "post-checkout", 1.0);
        // A resume of everything is not told as one that lifted this.
        let all = ActionRequest {
            request_id: "r-0".into(),
            ..request(
                ActionKind::Resume,
                ActionParams::Resume {
                    scope: "all".into(),
                    target: None,
                },
            )
        };
        let nothing = answer(&mut conn, &board, &all, 0, 1.0).unwrap();
        assert_eq!(nothing.error.expect("a reason").code, "not_found");
        board
            .publish(&conn, &EngineFacts::new("run-1", 1.0), 1.0)
            .unwrap();
        let shown = board.shown_version("resume_scope:R1").expect("a row");
        let asked = answer(&mut conn, &board, &ask("r-1", shown), 0, 2.0).unwrap();
        assert_eq!(asked.status, ActionStatus::NeedsConfirm);
        see(&mut conn, "pre-commit", 3.0);
        let late = answer(&mut conn, &board, &confirm("r-2", asked), 0, 4.0).unwrap();
        assert_eq!(late.status, ActionStatus::Stale);
        assert!(crate::control::repository_changed(&conn).unwrap());
        assert_eq!(accepted(&conn), None);

        see(&mut conn, "pre-push", 5.0);
        let old = answer(&mut conn, &board, &ask("r-3", shown), 0, 6.0).unwrap();
        assert_eq!(old.status, ActionStatus::Stale);
        let shown = board.shown_version("resume_scope:R1").expect("a row");
        let asked = answer(&mut conn, &board, &ask("r-4", shown), 0, 7.0).unwrap();
        // The same look again changes nothing.
        see(&mut conn, "pre-push", 8.0);
        let done = answer(&mut conn, &board, &confirm("r-5", asked), 0, 9.0).unwrap();
        assert_eq!(done.status, ActionStatus::Done);
        assert!(!crate::control::repository_changed(&conn).unwrap());
        assert_eq!(
            accepted(&conn),
            Some(serde_json::json!({ "hooks": "pre-push" }))
        );
    }

    mod control_folder {
        use std::fs;

        use orch_contract::ActionKind;

        use super::super::*;
        use crate::human::confirm::TTL_S;
        use crate::manager::apply::plan;
        use crate::manager::apply::tests::{ROUTES, db, folder};

        const NOW: f64 = 1_765_400_000.0;
        const HOSTS: &str = "[hosts.mac]\nkind = 'mac'\n";

        fn act(id: &str, params: ActionParams) -> ActionRequest {
            ActionRequest {
                request_id: id.into(),
                action: params.action(),
                item_id: matches!(params, ActionParams::ControlApply { .. })
                    .then(|| "control_apply:all".into()),
                target: None,
                params,
                expect: orch_contract::Expect {
                    snapshot_seq: None,
                    item_version: None,
                    blueprint: None,
                    merge_id: None,
                },
            }
        }

        fn apply(id: &str, plan_hash: &str) -> ActionRequest {
            act(
                id,
                ActionParams::ControlApply {
                    plan_hash: plan_hash.into(),
                },
            )
        }

        fn confirm(id: &str, challenge_id: &str) -> ActionRequest {
            act(
                id,
                ActionParams::Confirm {
                    challenge_id: challenge_id.into(),
                },
            )
        }

        /// The plan hash of the `control_apply` row the board's feed shows, if any.
        fn shown(board: &Board) -> Option<String> {
            let feed = lock(&board.feed);
            let todo = &feed.as_ref().expect("a feed").snapshot().todo;
            let rows: Vec<_> = todo
                .decide_now
                .iter()
                .chain(&todo.fyi)
                .filter(|i| i.item_id == "control_apply:all")
                .collect();
            assert!(rows.len() <= 1, "{rows:?}");
            rows.first().map(|i| {
                i.control_apply
                    .as_ref()
                    .expect("its plan")
                    .plan_hash
                    .clone()
            })
        }

        /// Whether the board's feed says that no route exists (§23.1).
        fn no_route(board: &Board) -> bool {
            let feed = lock(&board.feed);
            let todo = &feed.as_ref().expect("a feed").snapshot().todo;
            todo.decide_now
                .iter()
                .any(|i| i.kind == orch_contract::TodoKind::CredentialMissing)
        }

        fn code(r: &ActionResponse) -> Option<&str> {
            r.error.as_ref().map(|e| e.code.as_str())
        }

        #[test]
        fn a_missing_route_is_named_until_files_wait_to_be_applied() {
            let dir = folder(HOSTS, ROUTES);
            let (routes, away) = (dir.path().join("routes.toml"), dir.path().join("away"));
            fs::rename(&routes, &away).unwrap();
            let board = Board::reading(dir.path().to_owned(), None);
            let conn = db();
            let facts = EngineFacts::new("run-1", NOW);
            board.publish(&conn, &facts, NOW).unwrap();
            assert!(no_route(&board) && shown(&board).is_none());
            fs::rename(&away, &routes).unwrap();
            board.publish(&conn, &facts, NOW + 1.0).unwrap();
            assert!(!no_route(&board) && shown(&board).is_some());
        }

        #[test]
        fn a_plan_waits_for_a_person_and_is_applied_once_they_confirm_it() {
            let dir = folder(HOSTS, ROUTES);
            let board = Board::reading(dir.path().to_owned(), Some("ko_KR.UTF-8".into()));
            assert_eq!(board.control(), Some(dir.path()));
            let mut conn = db();
            let facts = EngineFacts::new("run-1", NOW);
            board.publish(&conn, &facts, NOW).unwrap();
            let hash = plan(&conn, dir.path()).unwrap().hash;
            assert_eq!(shown(&board).as_deref(), Some(hash.as_str()));
            // The plan brings the routes, so it is the one thing to do.
            assert!(!no_route(&board));

            let asked = board
                .answer(&mut conn, &facts, &apply("r-1", &hash), 0, NOW)
                .unwrap();
            assert_eq!(asked.status, ActionStatus::NeedsConfirm, "{asked:?}");
            assert_eq!(asked.request_id, "r-1");
            let challenge = asked.challenge.clone().expect("a challenge");
            assert_eq!(challenge.op, ActionKind::ControlApply);
            assert!(challenge.human_only);
            assert_eq!(challenge.op_label.key, MessageKey::ActionControlApplyLabel);
            assert!(challenge.op_label.args.is_empty() && challenge.op_label.text_args.is_empty());
            assert!((challenge.expires_at - (NOW + TTL_S)).abs() < 1e-9);
            // Asked, not applied.
            assert!(plan(&conn, dir.path()).unwrap().changed);
            assert_eq!(shown(&board).as_deref(), Some(hash.as_str()));
            // The same request again is the same modal.
            let again = board
                .answer(&mut conn, &facts, &apply("r-1", &hash), 0, NOW + 1.0)
                .unwrap();
            assert_eq!(again, asked);
            // Another request is another modal, never one a person may be looking at.
            let other = board
                .answer(&mut conn, &facts, &apply("r-9", &hash), 0, NOW + 1.0)
                .unwrap();
            let other = other.challenge.expect("a challenge").challenge_id;
            assert_ne!(other, challenge.challenge_id);

            let done = board
                .answer(
                    &mut conn,
                    &facts,
                    &confirm("r-2", &challenge.challenge_id),
                    0,
                    NOW + 2.0,
                )
                .unwrap();
            assert_eq!(done.status, ActionStatus::Done, "{done:?}");
            assert_eq!(done.request_id, "r-2");
            assert!(!plan(&conn, dir.path()).unwrap().changed);
            // The answer is given once the feed no longer shows the plan.
            assert_eq!(shown(&board), None);
            assert!(!no_route(&board));
            // A challenge is spent once.
            let late = board
                .answer(
                    &mut conn,
                    &facts,
                    &confirm("r-3", &challenge.challenge_id),
                    0,
                    NOW + 3.0,
                )
                .unwrap();
            assert_eq!(code(&late), Some("confirm_expired"), "{late:?}");
        }

        #[test]
        fn a_plan_changed_behind_its_modal_is_a_conflict_and_shows_with_its_own_hash() {
            let dir = folder(HOSTS, ROUTES);
            let board = Board::reading(dir.path().to_owned(), Some("ko_KR.UTF-8".into()));
            let mut conn = db();
            let facts = EngineFacts::new("run-1", NOW);
            board.publish(&conn, &facts, NOW).unwrap();
            let first = plan(&conn, dir.path()).unwrap().hash;
            let asked = board
                .answer(&mut conn, &facts, &apply("r-1", &first), 0, NOW)
                .unwrap();
            let challenge = asked.challenge.expect("a challenge").challenge_id;
            fs::write(dir.path().join("rubrics/default.md"), "y\n").unwrap();
            let refused = board
                .answer(&mut conn, &facts, &confirm("r-2", &challenge), 0, NOW + 1.0)
                .unwrap();
            assert_eq!(refused.status, ActionStatus::Rejected, "{refused:?}");
            assert_eq!(code(&refused), Some("conflict"));
            let second = plan(&conn, dir.path()).unwrap();
            assert!(second.changed);
            assert_ne!(second.hash, first);
            assert_eq!(shown(&board), Some(second.hash.clone()));

            let asked = board
                .answer(&mut conn, &facts, &apply("r-3", &second.hash), 0, NOW + 2.0)
                .unwrap();
            let challenge = asked.challenge.expect("a new challenge").challenge_id;
            let done = board
                .answer(&mut conn, &facts, &confirm("r-4", &challenge), 0, NOW + 3.0)
                .unwrap();
            assert_eq!(done.status, ActionStatus::Done, "{done:?}");
            assert_eq!(shown(&board), None);
        }

        #[test]
        fn a_folder_unreadable_at_its_confirmation_is_internal_and_asked_for_again() {
            use std::os::unix::fs::PermissionsExt;
            let dir = folder(HOSTS, ROUTES);
            let board = Board::reading(dir.path().to_owned(), Some("ko_KR.UTF-8".into()));
            let mut conn = db();
            let facts = EngineFacts::new("run-1", NOW);
            let hash = plan(&conn, dir.path()).unwrap().hash;
            let asked = board
                .answer(&mut conn, &facts, &apply("r-1", &hash), 0, NOW)
                .unwrap();
            let challenge = asked.challenge.expect("a challenge").challenge_id;
            let rubrics = dir.path().join("rubrics");
            fs::set_permissions(&rubrics, fs::Permissions::from_mode(0o000)).unwrap();
            let failed = board.answer(&mut conn, &facts, &confirm("r-2", &challenge), 0, NOW + 1.0);
            fs::set_permissions(&rubrics, fs::Permissions::from_mode(0o700)).unwrap();
            assert_eq!(failed.unwrap_err().code, ErrorCode::Internal);
            // Not kept: the retry is looked at again, and its challenge is spent.
            let again = board
                .answer(&mut conn, &facts, &confirm("r-2", &challenge), 0, NOW + 2.0)
                .unwrap();
            assert_eq!(code(&again), Some("confirm_expired"), "{again:?}");
            assert!(plan(&conn, dir.path()).unwrap().changed);
            let asked = board
                .answer(&mut conn, &facts, &apply("r-3", &hash), 0, NOW + 3.0)
                .unwrap();
            assert_eq!(asked.status, ActionStatus::NeedsConfirm, "{asked:?}");
        }

        /// The reserve and the language the board's feed shows.
        fn shown_settings(board: &Board) -> (i64, orch_contract::Locale) {
            let feed = lock(&board.feed);
            let modes = &feed.as_ref().expect("a feed").snapshot().modes;
            (modes.human_reserve_pct, modes.locale)
        }

        #[test]
        fn files_that_are_refused_after_an_apply_say_where_to_mend_them() {
            let dir = folder(HOSTS, ROUTES);
            let board = Board::reading(dir.path().to_owned(), None);
            let mut conn = db();
            let facts = EngineFacts::new("run-1", NOW);
            let hash = plan(&conn, dir.path()).unwrap().hash;
            crate::manager::apply::apply(&mut conn, dir.path(), &hash, NOW).unwrap();
            let row = |conn: &Connection, at: f64| {
                board.publish(conn, &facts, at).unwrap();
                let todo = board.shown().expect("a feed").todo;
                let mut rows = todo.decide_now.into_iter().chain(todo.fyi);
                rows.find(|i| i.kind == TodoKind::ControlApply)
            };
            assert_eq!(row(&conn, NOW + 1.0), None);

            let policy = dir.path().join("policy.toml");
            fs::write(&policy, "[quota]\nhuman_reserve_pct = 'my secret'\n").unwrap();
            let refused = row(&conn, NOW + 2.0).expect("a row");
            assert_eq!(refused.title.key, MessageKey::TodoControlApplyRefusedTitle);
            assert_eq!(refused.title.args["problems"], Scalar::Int(1));
            assert!(refused.actions.is_empty() && refused.control_apply.is_none());
            let [problem] = &refused.violations.as_ref().expect("the problems")[..] else {
                panic!("{refused:?}");
            };
            assert_eq!(problem.field_path, "quota.human_reserve_pct");
            assert_eq!(problem.message.key, MessageKey::ViolationControlFile);
            assert_eq!(problem.message.text_args["file"].text(), "policy.toml");
            assert!(!format!("{refused:?}").contains("my secret"));

            // Mended, the same row offers the plan.
            fs::write(&policy, "[quota]\nhuman_reserve_pct = 30\n").unwrap();
            let mended = row(&conn, NOW + 3.0).expect("a row");
            assert_eq!(mended.item_id, refused.item_id);
            assert!(mended.control_apply.is_some() && mended.violations.is_none());
            assert_eq!(mended.created_at, refused.created_at);
        }

        #[test]
        fn the_screens_show_the_settings_applied_last_not_those_still_in_the_folder() {
            use orch_contract::Locale;
            let dir = folder(HOSTS, ROUTES);
            fs::write(
                dir.path().join("policy.toml"),
                "[quota]\nhuman_reserve_pct = 30\n",
            )
            .unwrap();
            let board = Board::reading(dir.path().to_owned(), Some("ko_KR.UTF-8".into()));
            let english = Board::reading(dir.path().to_owned(), Some("en_US.UTF-8".into()));
            let mut conn = db();
            let facts = EngineFacts::new("run-1", NOW);
            board.publish(&conn, &facts, NOW).unwrap();
            english.publish(&conn, &facts, NOW).unwrap();
            // Nothing applied yet: the defaults, though the folder says otherwise, in the
            // language the default `auto` gives (§32.2).
            assert_eq!(shown_settings(&board), (20, Locale::Ko));
            assert_eq!(shown_settings(&english), (20, Locale::En));
            let hash = plan(&conn, dir.path()).unwrap().hash;
            let asked = board
                .answer(&mut conn, &facts, &apply("r-1", &hash), 0, NOW)
                .unwrap();
            let challenge = asked.challenge.expect("a challenge").challenge_id;
            assert_eq!(shown_settings(&board), (20, Locale::Ko));
            let done = board
                .answer(&mut conn, &facts, &confirm("r-2", &challenge), 0, NOW + 1.0)
                .unwrap();
            assert_eq!(done.status, ActionStatus::Done, "{done:?}");
            // Shown by the time the answer is given, in the language `LANG` gives `auto`.
            assert_eq!(shown_settings(&board), (30, Locale::Ko));
            // A later change waits in the folder: the screens keep what was applied.
            fs::write(
                dir.path().join("policy.toml"),
                "[quota]\nhuman_reserve_pct = 40\n",
            )
            .unwrap();
            board.publish(&conn, &facts, NOW + 2.0).unwrap();
            assert_eq!(shown_settings(&board), (30, Locale::Ko));
            assert!(shown(&board).is_some());
            // `auto` follows the system's language.
            english.publish(&conn, &facts, NOW + 3.0).unwrap();
            assert_eq!(shown_settings(&english), (30, Locale::En));
        }

        #[test]
        fn without_a_folder_nothing_is_applied_and_no_modal_opens() {
            let board = Board::new();
            assert_eq!(board.control(), None);
            let mut conn = db();
            let facts = EngineFacts::new("run-1", NOW);
            let refused = board
                .answer(&mut conn, &facts, &apply("r-1", "h"), 0, NOW)
                .unwrap();
            assert_eq!(code(&refused), Some("refused"), "{refused:?}");
            assert!(refused.challenge.is_none());
            let unknown = board
                .answer(&mut conn, &facts, &confirm("r-2", "ch-none"), 0, NOW)
                .unwrap();
            assert_eq!(code(&unknown), Some("challenge_unknown"), "{unknown:?}");
            // The facts' own plan is shown when the board reads no folder.
            let dir = folder(HOSTS, ROUTES);
            let mut with_plan = facts.clone();
            with_plan.note_plan(plan(&conn, dir.path()).ok().as_ref(), NOW);
            board.publish(&conn, &with_plan, NOW).unwrap();
            assert_eq!(shown(&board), Some(plan(&conn, dir.path()).unwrap().hash));
        }

        #[test]
        fn the_folder_not_the_facts_decides_the_row_and_a_shown_plan_keeps_its_time() {
            let dir = folder(HOSTS, ROUTES);
            let other = folder(HOSTS, ROUTES);
            fs::write(other.path().join("rubrics/default.md"), "z\n").unwrap();
            let board = Board::reading(dir.path().to_owned(), Some("ko_KR.UTF-8".into()));
            let conn = db();
            let mut facts = EngineFacts::new("run-1", NOW);
            facts.note_plan(Some(&plan(&conn, other.path()).unwrap()), NOW);
            board.publish(&conn, &facts, NOW).unwrap();
            let hash = plan(&conn, dir.path()).unwrap().hash;
            assert_ne!(
                Some(&hash),
                facts.pending_apply.as_ref().map(|p| &p.plan_hash)
            );
            assert_eq!(shown(&board), Some(hash));
            // Read again later, the same plan is the same row: nothing to send.
            assert_eq!(board.publish(&conn, &facts, NOW + 30.0).unwrap(), 0);
            // A folder that cannot be read is no row.
            fs::write(dir.path().join("routes.toml"), "not toml [").unwrap();
            board.publish(&conn, &facts, NOW + 31.0).unwrap();
            assert_eq!(shown(&board), None);
        }

        fn plans() -> usize {
            super::PLANS.with(std::cell::Cell::get)
        }

        /// Puts `path`'s modification time `nanos` past a second long gone, so that only
        /// what a test changes tells it apart. Its ctime is now, whatever this does.
        fn age(path: &Path, nanos: u32) {
            let at = UNIX_EPOCH + Duration::new(1_000_000_000, nanos);
            fs::File::open(path).unwrap().set_modified(at).unwrap();
        }

        /// A control folder whose files are the user's alone and whose mtimes are all old.
        fn aged_folder() -> tempfile::TempDir {
            use std::os::unix::fs::PermissionsExt;
            let dir = folder(HOSTS, ROUTES);
            fs::write(dir.path().join("policy.toml"), "# one\n").unwrap();
            for name in [
                "routes.toml",
                "aliases.toml",
                "hosts.toml",
                "policy.toml",
                "rubrics/default.md",
            ] {
                let path = dir.path().join(name);
                fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
                age(&path, 0);
            }
            age(&dir.path().join("rubrics"), 0);
            age(dir.path(), 0);
            dir
        }

        #[test]
        fn a_publish_plans_the_folder_again_only_once_what_it_reads_may_have_changed() {
            use std::os::unix::fs::PermissionsExt;
            let dir = aged_folder();
            let path = |name: &str| dir.path().join(name);
            let board = Board::reading(dir.path().to_owned(), Some("en_US.UTF-8".into()));
            let conn = db();
            let facts = EngineFacts::new("run-1", NOW);
            let mut at = NOW;
            // Publishes once: how many plans that took. The row is the folder's plan now.
            let mut publish = || {
                at += 1.0;
                let before = plans();
                board.publish(&conn, &facts, at).unwrap();
                let now = plan(&conn, dir.path()).ok().filter(|p| p.changed);
                assert_eq!(shown(&board), now.map(|p| p.hash));
                plans() - before
            };
            assert_eq!(publish(), 1);
            // Every ctime is recent until the window passes.
            assert_eq!(publish(), 1);
            std::thread::sleep(SETTLED + Duration::from_millis(200));
            assert_eq!(publish(), 1);
            assert_eq!(publish(), 0, "nothing changed: the plan kept");

            // Written over in place, the same size, its time put back exactly: only its ctime
            // moves, and it is planned again until that settles.
            let rubric = path("rubrics/default.md");
            let mtime = fs::metadata(&rubric).unwrap().modified().unwrap();
            fs::write(&rubric, "y\n").unwrap();
            fs::File::open(&rubric)
                .unwrap()
                .set_modified(mtime)
                .unwrap();
            assert_eq!(fs::metadata(&rubric).unwrap().modified().unwrap(), mtime);
            assert_eq!(publish(), 1);
            assert_eq!(publish(), 1, "its ctime has not settled");

            // Written over in place, the same size: its time's nanoseconds move.
            fs::write(path("policy.toml"), "# two\n").unwrap();
            age(&path("policy.toml"), 1);
            assert_eq!(publish(), 1);
            // Another size, the same time.
            fs::write(path("policy.toml"), "# three\n").unwrap();
            age(&path("policy.toml"), 1);
            assert_eq!(publish(), 1);
            // Put in its place by a rename, the same size, mode and time.
            fs::write(path("policy.new"), "# four!\n").unwrap();
            fs::set_permissions(path("policy.new"), fs::Permissions::from_mode(0o600)).unwrap();
            age(&path("policy.new"), 1);
            fs::rename(path("policy.new"), path("policy.toml")).unwrap();
            age(dir.path(), 0);
            assert_eq!(publish(), 1);

            // A rubric added, then removed, the folder's time put back each time.
            fs::write(path("rubrics/extra.md"), "z\n").unwrap();
            fs::set_permissions(path("rubrics/extra.md"), fs::Permissions::from_mode(0o600))
                .unwrap();
            age(&path("rubrics/extra.md"), 0);
            age(&path("rubrics"), 0);
            assert_eq!(publish(), 1);
            fs::remove_file(path("rubrics/extra.md")).unwrap();
            age(&path("rubrics"), 0);
            assert_eq!(publish(), 1);

            // Writable by its group: refused, no row; and back.
            fs::set_permissions(path("policy.toml"), fs::Permissions::from_mode(0o620)).unwrap();
            assert_eq!(publish(), 1);
            assert_eq!(shown(&board), None);
            fs::set_permissions(path("policy.toml"), fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(publish(), 1);
            assert!(shown(&board).is_some());

            // A time too recent to tell a later change apart: planned every time until it
            // settles, so a change written within the same tick still shows.
            let recent = std::time::SystemTime::now();
            fs::File::open(path("policy.toml"))
                .unwrap()
                .set_modified(recent)
                .unwrap();
            assert_eq!(publish(), 1);
            fs::write(path("policy.toml"), "# five!\n").unwrap();
            fs::File::open(path("policy.toml"))
                .unwrap()
                .set_modified(recent)
                .unwrap();
            assert_eq!(publish(), 1);
            assert_eq!(publish(), 1);
        }

        #[test]
        fn a_kept_plan_keeps_the_time_it_was_first_shown() {
            let dir = aged_folder();
            let board = Board::reading(dir.path().to_owned(), Some("en_US.UTF-8".into()));
            let mut conn = db();
            let facts = EngineFacts::new("run-1", NOW);
            let since = |board: &Board| {
                let control = board.control.as_ref().unwrap();
                lock(&control.shown).as_ref().map(|p| p.since)
            };
            std::thread::sleep(SETTLED + Duration::from_millis(200));
            board.publish(&conn, &facts, NOW).unwrap();
            assert_eq!(since(&board), Some(NOW));
            let kept = plans();
            board.publish(&conn, &facts, NOW + 30.0).unwrap();
            assert_eq!(plans(), kept);
            assert_eq!(since(&board), Some(NOW));
            // Another plan while one is shown keeps its time, as a row that stays does.
            let rubric = dir.path().join("rubrics/default.md");
            fs::write(&rubric, "y\n").unwrap();
            age(&rubric, 1);
            board.publish(&conn, &facts, NOW + 40.0).unwrap();
            assert_eq!(since(&board), Some(NOW));
            // Applied, it is no row; a change after that starts a time of its own.
            apply_now(&mut conn, &board, dir.path(), &facts, NOW + 50.0);
            assert_eq!(since(&board), None);
            board.publish(&conn, &facts, NOW + 55.0).unwrap();
            assert_eq!(since(&board), None);
            fs::write(&rubric, "z\n").unwrap();
            age(&rubric, 2);
            board.publish(&conn, &facts, NOW + 60.0).unwrap();
            assert_eq!(since(&board), Some(NOW + 60.0));
            board.publish(&conn, &facts, NOW + 70.0).unwrap();
            assert_eq!(since(&board), Some(NOW + 60.0));
        }

        #[test]
        fn an_apply_another_connection_commits_shows_at_the_next_publish() {
            let f = super::Fixture::new();
            let dir = aged_folder();
            fs::write(
                dir.path().join("policy.toml"),
                "[quota]\nhuman_reserve_pct = 30\n",
            )
            .unwrap();
            age(&dir.path().join("policy.toml"), 0);
            let board = Board::reading(dir.path().to_owned(), Some("en_US.UTF-8".into()));
            let conn = f.conn();
            let facts = EngineFacts::new("run-1", NOW);
            board.publish(&conn, &facts, NOW).unwrap();
            let hash = plan(&conn, dir.path()).unwrap().hash;
            assert_eq!(shown(&board), Some(hash.clone()));
            assert_eq!(shown_settings(&board).0, 20);
            let loads = super::loads();
            board.publish(&conn, &facts, NOW + 1.0).unwrap();
            assert_eq!(super::loads(), loads);
            // `orch policy apply` from another process: only `data_version` moves here.
            let mut other = f.conn();
            crate::manager::apply::apply(&mut other, dir.path(), &hash, NOW + 2.0).unwrap();
            board.publish(&conn, &facts, NOW + 3.0).unwrap();
            assert_eq!(shown(&board), None);
            assert_eq!(shown_settings(&board).0, 30);
        }

        fn set(
            id: &str,
            key: orch_contract::SettingKey,
            value: orch_contract::Scalar,
        ) -> ActionRequest {
            act(id, ActionParams::SettingsSet { key, value })
        }

        fn apply_now(
            conn: &mut Connection,
            board: &Board,
            dir: &Path,
            facts: &EngineFacts,
            t: f64,
        ) {
            board.publish(conn, facts, t).unwrap();
            let hash = plan(conn, dir).unwrap().hash;
            let asked = board
                .answer(conn, facts, &apply(&format!("a-{t}"), &hash), 0, t)
                .unwrap();
            let ch = asked.challenge.expect("apply challenge").challenge_id;
            let done = board
                .answer(conn, facts, &confirm(&format!("c-{t}"), &ch), 0, t + 0.1)
                .unwrap();
            assert_eq!(done.status, ActionStatus::Done, "{done:?}");
        }

        fn query_settings(handler: &EngineHandler) -> SettingsView {
            let v = handler
                .query("settings", &Map::new(), &super::peer())
                .unwrap();
            serde_json::from_value(v).unwrap()
        }

        fn row(view: &SettingsView, key: orch_contract::SettingKey) -> orch_contract::SettingRow {
            view.rows
                .iter()
                .find(|r| r.key == key)
                .cloned()
                .unwrap_or_else(|| panic!("missing row {key:?}"))
        }

        fn snapshot_count(conn: &Connection) -> i64 {
            conn.query_row("SELECT COUNT(*) FROM policy_snapshots", [], |r| r.get(0))
                .unwrap()
        }

        /// The facts of a step may still say `foreground` when the policy that made the run
        /// unattended was applied during it, and the other way round.
        #[test]
        fn exit_choice_needs_the_foreground_mode_of_the_applied_policy() {
            for (mode, stale, want) in [
                ("unattended", RunMode::Foreground, ActionStatus::Rejected),
                ("foreground", RunMode::Unattended, ActionStatus::Done),
            ] {
                let dir = folder(HOSTS, ROUTES);
                let policy = dir.path().join("policy.toml");
                let text = fs::read_to_string(&policy).unwrap_or_default();
                fs::write(&policy, format!("{text}\n[run]\nmode = \"{mode}\"\n")).unwrap();
                let board = Board::reading(dir.path().to_owned(), None);
                let mut conn = db();
                let mut facts = EngineFacts::new("run-1", NOW);
                apply_now(&mut conn, &board, dir.path(), &facts, NOW);
                facts.modes.run_mode = stale;
                let choice = ActionParams::ExitChoice {
                    choice: "pause".into(),
                };
                let answer = board
                    .answer(&mut conn, &facts, &act("x-1", choice), 0, NOW + 1.0)
                    .unwrap();
                assert_eq!(answer.status, want, "{mode}");
            }
        }

        /// `[ui] autocomplete` of the applied policy turns the suggestions off, and a stop that a
        /// person lifted can be said again (§26.8).
        #[test]
        fn suggestions_follow_the_applied_setting_and_the_stops_of_before() {
            for (setting, want) in [(true, 1), (false, 0)] {
                let f = super::Fixture::new();
                let dir = folder(HOSTS, ROUTES);
                let policy = dir.path().join("policy.toml");
                let text = fs::read_to_string(&policy).unwrap_or_default();
                fs::write(&policy, format!("{text}\n[ui]\nautocomplete = {setting}\n")).unwrap();
                let board = Board::reading(dir.path().to_owned(), None);
                let (handler, desk) = Desk::pair_with(f.stop_file.clone(), || NOW, board);
                let mut conn = f.conn();
                let facts = EngineFacts::new("run-1", NOW);
                apply_now(&mut conn, desk.board(), dir.path(), &facts, NOW);
                let ask = |args: Value| {
                    let args = args.as_object().unwrap();
                    handler.query("autocomplete", args, &super::peer())
                };
                let go = || ask(serde_json::json!({"prefix": "goo"})).unwrap();
                assert_eq!(go(), serde_json::json!([]));
                let (scope, target) = ("vendor".to_owned(), Some("google".to_owned()));
                let stop = ActionParams::Stop {
                    scope: scope.clone(),
                    target: target.clone(),
                };
                for (n, params) in [stop, ActionParams::Resume { scope, target }]
                    .into_iter()
                    .enumerate()
                {
                    let found = go();
                    let found = found.as_array().unwrap();
                    assert!(found.iter().all(|c| c["source"] == "todo"), "{found:?}");
                    let at = NOW + n as f64 + 1.0;
                    let done = desk
                        .board()
                        .answer(&mut conn, &facts, &act(&format!("s-{n}"), params), 0, at)
                        .unwrap();
                    assert_eq!(done.status, ActionStatus::Done, "{done:?}");
                }
                let found = go();
                assert_eq!(found.as_array().unwrap().len(), want, "{found}");
                if setting {
                    assert_eq!(found[0]["source"], "recent");
                }
                for bad in [
                    serde_json::json!({}),
                    serde_json::json!({"prefix": 1}),
                    serde_json::json!({"prefix": "a", "more": "b"}),
                ] {
                    assert_eq!(ask(bad).unwrap_err().code, ErrorCode::BadRequest);
                }
            }
        }

        #[test]
        fn settings_query_lists_the_clis_of_the_last_check() {
            let f = super::Fixture::new();
            let dir = folder(HOSTS, ROUTES);
            let board = Board::reading(dir.path().to_owned(), None).with_cli_probe(|harness| {
                serde_json::from_value(serde_json::json!({
                    "harness": harness,
                    "path_display": null,
                    "version": "2.1.0",
                    "tested": true,
                    "adapter": "available",
                    "login": "ok",
                    "credential": "ok",
                    "model_tiers": null,
                    "quota_source": "none",
                    "catalog_source": "none",
                }))
                .unwrap()
            });
            let (handler, desk) = Desk::pair_with(f.stop_file.clone(), || NOW, board);
            let mut conn = db();
            let facts = EngineFacts::new("run-1", NOW);
            desk.board().publish(&conn, &facts, NOW).unwrap();
            assert!(query_settings(&handler).clis.is_empty());

            let recheck = ActionParams::CliRecheck {
                harness: "claude".into(),
            };
            let done = desk
                .board()
                .answer(&mut conn, &facts, &act("r-1", recheck), 0, NOW + 1.0)
                .unwrap();
            assert_eq!(done.status, ActionStatus::Done, "{done:?}");
            let clis = query_settings(&handler).clis;
            assert_eq!(clis.len(), 1);
            assert_eq!(clis[0].harness, "claude");
            assert_eq!(clis[0].version.as_deref(), Some("2.1.0"));
        }

        #[test]
        fn settings_query_tracks_publish_and_applied_changes() {
            let f = super::Fixture::new();
            let (plain, plain_desk) = f.pair();
            let facts = EngineFacts::new("run-1", NOW);
            // Before publish: busy. After publish without control folder: not_found.
            assert_eq!(
                plain
                    .query("settings", &Map::new(), &super::peer())
                    .unwrap_err()
                    .code,
                ErrorCode::Busy
            );
            plain_desk.board().publish(&f.conn(), &facts, NOW).unwrap();
            assert_eq!(
                plain
                    .query("settings", &Map::new(), &super::peer())
                    .unwrap_err()
                    .code,
                ErrorCode::NotFound
            );

            let dir = folder(HOSTS, ROUTES);
            let board = Board::reading(dir.path().to_owned(), Some("ko_KR.UTF-8".into()));
            let (handler, desk) = Desk::pair_with(f.stop_file.clone(), || NOW, board);
            assert_eq!(
                handler
                    .query("settings", &Map::new(), &super::peer())
                    .unwrap_err()
                    .code,
                ErrorCode::Busy
            );
            let mut conn = db();
            desk.board().publish(&conn, &facts, NOW).unwrap();
            let before = query_settings(&handler);
            assert_eq!(
                row(&before, orch_contract::SettingKey::HumanReservePct).value,
                orch_contract::Scalar::Int(20)
            );
            assert!(
                row(&before, orch_contract::SettingKey::QuotaSaveOrder)
                    .options
                    .is_empty()
            );

            apply_now(&mut conn, desk.board(), dir.path(), &facts, NOW + 1.0);
            let applied = query_settings(&handler);
            assert_eq!(
                row(&applied, orch_contract::SettingKey::QuotaSaveOrder)
                    .options
                    .iter()
                    .map(|o| o.value.clone())
                    .collect::<Vec<_>>(),
                vec![
                    orch_contract::Scalar::Str("anthropic".into()),
                    orch_contract::Scalar::Str("google".into()),
                    orch_contract::Scalar::Str("openai".into()),
                ]
            );
            let snap = lock(&desk.board().feed)
                .as_ref()
                .unwrap()
                .snapshot()
                .clone();
            assert_eq!(snap.modes.judge_diversity, JudgeDiversity::CrossVendor);
        }

        #[test]
        fn a_start_without_an_approval_mode_follows_the_applied_setting() {
            let f = super::Fixture::new();
            let dir = folder(HOSTS, ROUTES);
            fs::write(
                dir.path().join("policy.toml"),
                "[approval]\ndefault = \"auto\"\n",
            )
            .unwrap();
            let source = tempfile::tempdir().unwrap();
            let state = tempfile::tempdir().unwrap();
            let board = Board::reading(dir.path().to_owned(), None)
                .with_state_root(state.path().to_owned())
                .with_repo("R1");
            let (_handler, desk) = Desk::pair_with(f.stop_file.clone(), || NOW, board);
            let mut conn = db();
            conn.execute(
                "INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at) \
                 VALUES ('R1', ?1, '/can', 'main', 1.0)",
                [source.path().to_str().unwrap()],
            )
            .unwrap();
            let facts = EngineFacts::new("run-1", NOW);
            apply_now(&mut conn, desk.board(), dir.path(), &facts, NOW);

            let mut mode_of_start = |id: &str, approval_mode| {
                let start = act(
                    id,
                    ActionParams::Phase0Start {
                        text: format!("add a login page {id}"),
                        attachments: Vec::new(),
                        folder_choice: "here".into(),
                        approval_mode,
                    },
                );
                let done = desk
                    .board()
                    .answer(&mut conn, &facts, &start, 0, NOW + 1.0)
                    .unwrap();
                assert_eq!(done.status, ActionStatus::Done, "{done:?}");
                let Some(ActionResult::Goal { goal_id }) = done.result else {
                    panic!("no goal: {done:?}");
                };
                conn.query_row(
                    "SELECT approval_mode FROM goals WHERE id = ?1",
                    [goal_id],
                    |r| r.get::<_, String>(0),
                )
                .unwrap()
            };

            assert_eq!(mode_of_start("s-1", None), "auto");
            // A mode the screen names wins over the setting.
            assert_eq!(
                mode_of_start("s-2", Some(ApprovalMode::ReviewImportant)),
                "review_important"
            );
        }

        #[test]
        fn settings_set_weakens_with_human_only_and_strengthens_with_enter() {
            let f = super::Fixture::new();
            let dir = folder(HOSTS, ROUTES);
            fs::write(
                dir.path().join("policy.toml"),
                "[quota]\nhuman_reserve_pct = 20\n",
            )
            .unwrap();
            let board = Board::reading(dir.path().to_owned(), Some("ko_KR.UTF-8".into()));
            let (handler, desk) = Desk::pair_with(f.stop_file.clone(), || NOW, board);
            let mut conn = db();
            let facts = EngineFacts::new("run-1", NOW);
            apply_now(&mut conn, desk.board(), dir.path(), &facts, NOW);

            // Weakening: approval.default = "auto" requires human_only and specific op_label.
            let weaken_auto = set(
                "s-1",
                orch_contract::SettingKey::ApprovalDefault,
                orch_contract::Scalar::Str("auto".into()),
            );
            let asked = desk
                .board()
                .answer(&mut conn, &facts, &weaken_auto, 0, NOW + 1.0)
                .unwrap();
            assert_eq!(asked.status, ActionStatus::NeedsConfirm, "{asked:?}");
            let ch = asked.challenge.expect("challenge");
            assert!(ch.human_only);
            assert_eq!(
                ch.op_label.key,
                MessageKey::ConfirmSettingApprovalDefaultAuto
            );
            assert_eq!(
                lock(&desk.board().feed)
                    .as_ref()
                    .unwrap()
                    .snapshot()
                    .modes
                    .approval_default,
                orch_contract::ApprovalMode::ReviewImportant
            );
            let done = desk
                .board()
                .answer(
                    &mut conn,
                    &facts,
                    &confirm("s-1c", &ch.challenge_id),
                    0,
                    NOW + 2.0,
                )
                .unwrap();
            assert_eq!(done.status, ActionStatus::Done, "{done:?}");
            assert_eq!(
                lock(&desk.board().feed)
                    .as_ref()
                    .unwrap()
                    .snapshot()
                    .modes
                    .approval_default,
                orch_contract::ApprovalMode::Auto
            );
            assert_eq!(
                row(
                    &query_settings(&handler),
                    orch_contract::SettingKey::ApprovalDefault
                )
                .value,
                orch_contract::Scalar::Str("auto".into())
            );
            assert_eq!(shown(desk.board()), None);

            // Weakening numeric: human_reserve_pct 20 -> 10 carries {value: 10}.
            let lower = set(
                "s-2",
                orch_contract::SettingKey::HumanReservePct,
                orch_contract::Scalar::Int(10),
            );
            let asked = desk
                .board()
                .answer(&mut conn, &facts, &lower, 0, NOW + 3.0)
                .unwrap();
            let ch = asked.challenge.expect("challenge");
            assert!(ch.human_only);
            assert_eq!(
                ch.op_label.key,
                MessageKey::ConfirmSettingQuotaHumanReservePctLower
            );
            assert_eq!(
                ch.op_label.args.get("value"),
                Some(&orch_contract::Scalar::Int(10))
            );
            let done = desk
                .board()
                .answer(
                    &mut conn,
                    &facts,
                    &confirm("s-2c", &ch.challenge_id),
                    0,
                    NOW + 4.0,
                )
                .unwrap();
            assert_eq!(done.status, ActionStatus::Done, "{done:?}");
            assert_eq!(
                lock(&desk.board().feed)
                    .as_ref()
                    .unwrap()
                    .snapshot()
                    .modes
                    .human_reserve_pct,
                10
            );

            // Strengthening: human_reserve_pct 10 -> 30 requires Enter (not human_only).
            let raise = set(
                "s-3",
                orch_contract::SettingKey::HumanReservePct,
                orch_contract::Scalar::Int(30),
            );
            let asked = desk
                .board()
                .answer(&mut conn, &facts, &raise, 0, NOW + 5.0)
                .unwrap();
            let ch = asked.challenge.expect("challenge");
            assert!(!ch.human_only);
            assert_eq!(ch.op_label.key, MessageKey::SettingQuotaHumanReservePct);
            let done = desk
                .board()
                .answer(
                    &mut conn,
                    &facts,
                    &confirm("s-3c", &ch.challenge_id),
                    0,
                    NOW + 6.0,
                )
                .unwrap();
            assert_eq!(done.status, ActionStatus::Done, "{done:?}");
            assert_eq!(
                lock(&desk.board().feed)
                    .as_ref()
                    .unwrap()
                    .snapshot()
                    .modes
                    .human_reserve_pct,
                30
            );
            assert!(
                fs::read_to_string(dir.path().join("policy.toml"))
                    .unwrap()
                    .contains("human_reserve_pct = 30")
            );
        }

        /// §23.2: each step asks the person first, does its work once and shows in the settings;
        /// the last one changes the run mode, which no other action can.
        #[test]
        fn the_promotion_registers_the_jobs_and_ends_in_unattended_mode() {
            use crate::platform::promote::tests::{launchctl, platform};
            use orch_contract::StepStatus::{Ok as Done, Pending, Skipped};
            let state = tempfile::tempdir().unwrap();
            let tools = launchctl(true);
            let dir = folder(HOSTS, ROUTES);
            let login = |harness: &str| CliDetect {
                harness: harness.to_owned(),
                path_display: None,
                version: None,
                tested: true,
                adapter: "available".to_owned(),
                login: LoginState::Ok,
                credential: "cli_login".to_owned(),
                model_tiers: None,
                quota_source: orch_contract::QuotaSource::None,
                catalog_source: "none".to_owned(),
            };
            let board = Board::reading(dir.path().to_owned(), None)
                .with_cli_probe(login)
                .with_platform(Arc::new(platform(state.path(), tools.clone())));
            let mut conn = db();
            let facts = EngineFacts::new("run-1", NOW);
            apply_now(&mut conn, &board, dir.path(), &facts, NOW);
            orch_store::write(&mut conn, |tx| {
                let notice = orch_store::notices::NewNotice {
                    key: crate::manager::DAEMON_MISSING,
                    kind: crate::manager::DAEMON_MISSING,
                    level: "high",
                    target_id: None,
                    text_ko: "",
                    op: None,
                    args: None,
                };
                orch_store::notices::set(tx, &notice, NOW)
            })
            .unwrap();
            let mut n = 0;
            let mut step = |conn: &mut Connection, step: PromoteStep| -> ActionResponse {
                n += 1;
                let req = act(&format!("p-{n}"), ActionParams::SettingsPromote { step });
                let at = NOW + f64::from(n);
                let asked = board.answer(conn, &facts, &req, 0, at).unwrap();
                let ch = asked.challenge.expect("a challenge");
                assert!(ch.human_only);
                let yes = confirm(&format!("p-{n}c"), &ch.challenge_id);
                board.answer(conn, &facts, &yes, 0, at + 0.1).unwrap()
            };
            let done = step(&mut conn, PromoteStep::Daemon);
            assert_eq!(done.status, ActionStatus::Done, "{done:?}");
            assert!(tools.taken().iter().any(|c| c.contains("launchctl")));
            assert_eq!(
                orch_store::notices::get(&conn, crate::manager::DAEMON_MISSING).unwrap(),
                None
            );
            step(&mut conn, PromoteStep::SetupToken);
            let mode = |conn: &Connection| {
                crate::manager::apply::applied_policy(conn)
                    .unwrap()
                    .run
                    .mode
            };
            assert_eq!(mode(&conn), RunMode::Foreground);
            let done = step(&mut conn, PromoteStep::Finish);
            let Some(ActionResult::PromoteGuide { steps }) = done.result else {
                panic!("no guide: {done:?}");
            };
            let states: Vec<_> = steps.iter().map(|s| s.status).collect();
            assert_eq!(states, [Done, Skipped, Skipped, Skipped, Done]);
            assert_eq!(mode(&conn), RunMode::Unattended);
            let shown = lock(&board.control.as_ref().unwrap().settings).clone();
            assert_eq!(shown.unwrap().promote, steps);

            // A folder with another change waiting is not applied along with the mode.
            fs::write(dir.path().join("policy.toml"), "# mine\n").unwrap();
            let refused = step(&mut conn, PromoteStep::Finish);
            assert_eq!(code(&refused), Some("conflict"));
            assert!(!steps.iter().any(|s| s.status == Pending));
        }

        /// §26.4: the row of the missing jobs offers its own action, which names the row. It
        /// registers the jobs and takes no other step.
        #[test]
        fn the_row_of_the_missing_jobs_registers_them() {
            use crate::platform::promote::tests::{launchctl, platform};
            let state = tempfile::tempdir().unwrap();
            let dir = folder(HOSTS, ROUTES);
            let platform = Arc::new(platform(state.path(), launchctl(true)));
            let board =
                Board::reading(dir.path().to_owned(), None).with_platform(Arc::clone(&platform));
            let mut conn = db();
            let facts = EngineFacts::new("run-1", NOW);
            apply_now(&mut conn, &board, dir.path(), &facts, NOW);
            orch_store::write(&mut conn, |tx| {
                let notice = orch_store::notices::NewNotice {
                    key: crate::manager::DAEMON_MISSING,
                    kind: crate::manager::DAEMON_MISSING,
                    level: "high",
                    target_id: None,
                    text_ko: "",
                    op: None,
                    args: None,
                };
                orch_store::notices::set(tx, &notice, NOW)
            })
            .unwrap();
            board.publish(&conn, &facts, NOW).unwrap();
            let row = board.decide_now().pop().expect("a row");
            assert_eq!(row.kind, orch_contract::TodoKind::DaemonMissing);
            let ask = |conn: &mut Connection, id: &str, step, version| {
                let mut req = act(id, ActionParams::SettingsPromote { step });
                req.item_id = Some(row.item_id.clone());
                req.expect.item_version = version;
                board.answer(conn, &facts, &req, 0, NOW).unwrap()
            };
            let seen = Some(row.version);
            let other = ask(&mut conn, "r-1", PromoteStep::Finish, seen);
            assert_eq!(code(&other), Some("bad_request"));
            for old in [None, Some(row.version + 1)] {
                let late = ask(&mut conn, &format!("r-2{old:?}"), PromoteStep::Daemon, old);
                assert_eq!(late.status, ActionStatus::Stale);
            }
            let twice = ["r-3", "r-4"].map(|id| {
                let asked = ask(&mut conn, id, PromoteStep::Daemon, seen);
                asked.challenge.expect("a challenge").challenge_id
            });
            assert!(!platform.registered());
            let yes = |conn: &mut Connection, n: usize| {
                let req = confirm(&format!("r-{n}c"), &twice[n]);
                board.answer(conn, &facts, &req, 0, NOW + 1.0).unwrap()
            };
            assert_eq!(yes(&mut conn, 0).status, ActionStatus::Done);
            assert!(platform.registered());
            assert!(board.decide_now().is_empty());
            // The row went while the second question was open.
            assert_eq!(yes(&mut conn, 1).status, ActionStatus::Stale);
        }

        /// The manager names the command and runs nothing: the person logs in at their own
        /// terminal, and the free check afterwards lets the routes run again.
        #[test]
        fn a_login_is_a_command_for_the_terminal_and_the_recheck_brings_its_routes_back() {
            use crate::platform::promote::tests::{launchctl, platform};
            let state = tempfile::tempdir().unwrap();
            let tools = launchctl(true);
            let board = Board::reading(folder(HOSTS, ROUTES).path().to_owned(), None)
                .with_cli_probe(|harness| CliDetect {
                    harness: harness.to_owned(),
                    path_display: None,
                    version: None,
                    tested: true,
                    adapter: "available".to_owned(),
                    login: LoginState::Ok,
                    credential: "cli_login".to_owned(),
                    model_tiers: None,
                    quota_source: orch_contract::QuotaSource::None,
                    catalog_source: "none".to_owned(),
                })
                .with_platform(Arc::new(platform(state.path(), tools.clone())));
            let mut conn = db();
            let facts = EngineFacts::new("run-1", NOW);
            let connect = |conn: &mut Connection, id: &str, harness: &str| {
                let harness = harness.to_owned();
                let req = act(id, ActionParams::CredConnect { harness });
                board.answer(conn, &facts, &req, 0, NOW).unwrap()
            };
            let done = connect(&mut conn, "c-1", "agy");
            let Some(ActionResult::SuspendCommand { argv, hint }) = done.result else {
                panic!("no command: {done:?}");
            };
            assert_eq!(argv, ["/opt/orch", "cred", "add", "agy"]);
            assert_eq!(hint.key, MessageKey::OnboardSuspendLogin);
            assert_eq!(hint.args["harness"], Scalar::Str("agy".to_owned()));
            let refused = connect(&mut conn, "c-2", "/bin/sh");
            assert_eq!(code(&refused), Some("bad_request"));
            assert!(tools.taken().is_empty());

            conn.execute(
                "INSERT INTO offerings (id, harness, route, model_alias, model, model_vendor, \
                 limit_owner, in_config, disabled, disabled_reason, updated_at) \
                 VALUES ('a1', 'agy', 'r', 'm', 'm', 'v', 'o:subscription', 1, 1, ?1, 0)",
                [crate::hold_actions::LOGIN_REASON],
            )
            .unwrap();
            let harness = "agy".to_owned();
            let req = act("c-3", ActionParams::CliRecheck { harness });
            board.answer(&mut conn, &facts, &req, 0, NOW).unwrap();
            let off: bool = conn
                .query_row("SELECT disabled FROM offerings WHERE id = 'a1'", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert!(!off);
        }

        #[test]
        fn settings_refuses_disallowed_and_dirty_requests_before_any_modal() {
            // Same vendor, different models: passes apply_problems (DN-24) with SameVendorDiffModel.
            let same_vendor_routes = "\
[roles.plan]\nofferings = [{ harness = 'claude', route = 'claude_plan', model = 'critic', effort = 'max' }]\n\
[roles.test]\nofferings = [{ harness = 'claude', route = 'claude_plan', model = 'critic', effort = 'max' }]\n\
[roles.build]\nofferings = [{ harness = 'claude', route = 'claude_plan', model = 'critic', effort = 'max' }]\n\
[roles.verify]\nofferings = [{ harness = 'claude', route = 'claude_plan', model = 'second', effort = 'max' }]\n\
[roles.chore]\nofferings = [{ harness = 'claude', route = 'claude_plan', model = 'critic', effort = 'max' }]\n";
            let dir = folder(HOSTS, same_vendor_routes);
            fs::write(
                dir.path().join("aliases.toml"),
                "[harness.claude.critic]\nmodel = 'critic-model'\nvendor = 'anthropic'\n\
                 [harness.claude.second]\nmodel = 'second-model'\nvendor = 'anthropic'\n",
            )
            .unwrap();
            let board = Board::reading(dir.path().to_owned(), Some("ko_KR.UTF-8".into()));
            let mut conn = db();
            let facts = EngineFacts::new("run-1", NOW);

            // Before first apply: valid request gets conflict (not a modal).
            let pre_apply = board
                .answer(
                    &mut conn,
                    &facts,
                    &set(
                        "d-0",
                        orch_contract::SettingKey::HumanReservePct,
                        orch_contract::Scalar::Int(30),
                    ),
                    0,
                    NOW,
                )
                .unwrap();
            assert_eq!(code(&pre_apply), Some("conflict"), "{pre_apply:?}");
            assert!(pre_apply.challenge.is_none());

            apply_now(&mut conn, &board, dir.path(), &facts, NOW + 1.0);
            assert_eq!(
                lock(&board.feed)
                    .as_ref()
                    .unwrap()
                    .snapshot()
                    .modes
                    .judge_diversity,
                JudgeDiversity::SameVendorDiffModel
            );

            // run.mode = unattended is refused pre-modal.
            let unattended = board
                .answer(
                    &mut conn,
                    &facts,
                    &set(
                        "d-1",
                        orch_contract::SettingKey::RunMode,
                        orch_contract::Scalar::Str("unattended".into()),
                    ),
                    0,
                    NOW + 2.0,
                )
                .unwrap();
            assert_eq!(code(&unattended), Some("refused"), "{unattended:?}");
            assert!(unattended.challenge.is_none());

            // landing.default = main with SameVendorDiffModel asks for a human-only modal.
            let main_land = board
                .answer(
                    &mut conn,
                    &facts,
                    &set(
                        "d-2",
                        orch_contract::SettingKey::LandingDefault,
                        orch_contract::Scalar::Str("main".into()),
                    ),
                    0,
                    NOW + 3.0,
                )
                .unwrap();
            assert_eq!(
                main_land.status,
                ActionStatus::NeedsConfirm,
                "{main_land:?}"
            );
            assert!(main_land.challenge.as_ref().is_some_and(|c| c.human_only));

            // Disconnected vendor in save_order and unknown offering in pin are bad_request.
            let bad_vendor = board
                .answer(
                    &mut conn,
                    &facts,
                    &act(
                        "d-2b",
                        ActionParams::SettingsSetList {
                            key: orch_contract::SettingKey::QuotaSaveOrder,
                            values: vec!["openai".into()],
                        },
                    ),
                    0,
                    NOW + 3.5,
                )
                .unwrap();
            assert_eq!(code(&bad_vendor), Some("bad_request"), "{bad_vendor:?}");
            assert!(bad_vendor.challenge.is_none());

            // Unoffered value is bad_request pre-modal.
            let bad = board
                .answer(
                    &mut conn,
                    &facts,
                    &set(
                        "d-3",
                        orch_contract::SettingKey::HumanReservePct,
                        orch_contract::Scalar::Int(25),
                    ),
                    0,
                    NOW + 4.0,
                )
                .unwrap();
            assert_eq!(code(&bad), Some("bad_request"), "{bad:?}");
            assert!(bad.challenge.is_none());

            // Dirty control folder on disk gets conflict pre-modal and publishes the plan row.
            fs::write(
                dir.path().join("policy.toml"),
                "[quota]\nhuman_reserve_pct = 50\n",
            )
            .unwrap();
            let dirty = board
                .answer(
                    &mut conn,
                    &facts,
                    &set(
                        "d-4",
                        orch_contract::SettingKey::HumanReservePct,
                        orch_contract::Scalar::Int(30),
                    ),
                    0,
                    NOW + 5.0,
                )
                .unwrap();
            assert_eq!(code(&dirty), Some("conflict"), "{dirty:?}");
            assert!(dirty.challenge.is_none());
            assert!(shown(&board).is_some());
        }

        #[test]
        fn settings_list_and_pin_apply_after_confirmation() {
            let f = super::Fixture::new();
            let dir = folder(HOSTS, ROUTES);
            let board = Board::reading(dir.path().to_owned(), Some("ko_KR.UTF-8".into()));
            let (handler, desk) = Desk::pair_with(f.stop_file.clone(), || NOW, board);
            let mut conn = db();
            let facts = EngineFacts::new("run-1", NOW);
            apply_now(&mut conn, desk.board(), dir.path(), &facts, NOW);

            let list_req = act(
                "l-1",
                ActionParams::SettingsSetList {
                    key: orch_contract::SettingKey::QuotaSaveOrder,
                    values: vec!["google".into(), "anthropic".into()],
                },
            );
            let asked = desk
                .board()
                .answer(&mut conn, &facts, &list_req, 0, NOW + 1.0)
                .unwrap();
            let ch = asked.challenge.expect("list challenge");
            assert!(!ch.human_only);
            assert_eq!(ch.op_label.key, MessageKey::SettingQuotaSaveOrder);
            let done = desk
                .board()
                .answer(
                    &mut conn,
                    &facts,
                    &confirm("l-1c", &ch.challenge_id),
                    0,
                    NOW + 2.0,
                )
                .unwrap();
            assert_eq!(done.status, ActionStatus::Done, "{done:?}");
            assert_eq!(
                row(
                    &query_settings(&handler),
                    orch_contract::SettingKey::QuotaSaveOrder
                )
                .list,
                vec!["google".to_owned(), "anthropic".to_owned()]
            );

            let pin_req = act(
                "p-1",
                ActionParams::SettingsPin {
                    role: "verify".into(),
                    offering_id: Some("agy.google_plan.other.none".into()),
                },
            );
            let asked = desk
                .board()
                .answer(&mut conn, &facts, &pin_req, 0, NOW + 3.0)
                .unwrap();
            let ch = asked.challenge.expect("pin challenge");
            assert!(!ch.human_only);
            assert_eq!(ch.op_label.key, MessageKey::SettingParserPins);
            let done = desk
                .board()
                .answer(
                    &mut conn,
                    &facts,
                    &confirm("p-1c", &ch.challenge_id),
                    0,
                    NOW + 4.0,
                )
                .unwrap();
            assert_eq!(done.status, ActionStatus::Done, "{done:?}");
            assert_eq!(
                row(
                    &query_settings(&handler),
                    orch_contract::SettingKey::ParserPins
                )
                .map
                .get("verify")
                .map(String::as_str),
                Some("agy.google_plan.other.none")
            );

            // Clearing the pin returns the role to automatic choice.
            let unpin_req = act(
                "p-2",
                ActionParams::SettingsPin {
                    role: "verify".into(),
                    offering_id: None,
                },
            );
            let asked = desk
                .board()
                .answer(&mut conn, &facts, &unpin_req, 0, NOW + 5.0)
                .unwrap();
            let ch = asked.challenge.expect("unpin challenge");
            assert!(!ch.human_only);
            assert_eq!(ch.op_label.key, MessageKey::SettingParserPins);
            let done = desk
                .board()
                .answer(
                    &mut conn,
                    &facts,
                    &confirm("p-2c", &ch.challenge_id),
                    0,
                    NOW + 6.0,
                )
                .unwrap();
            assert_eq!(done.status, ActionStatus::Done, "{done:?}");
            assert!(
                !row(
                    &query_settings(&handler),
                    orch_contract::SettingKey::ParserPins
                )
                .map
                .contains_key("verify")
            );

            // Pinning verify to the same offering as build/chore drops diversity to SingleModel
            // and refuses landing.default = "main" before any modal, while keeping all pin options.
            let pin_same = act(
                "p-3",
                ActionParams::SettingsPin {
                    role: "verify".into(),
                    offering_id: Some("claude.claude_plan.critic.max".into()),
                },
            );
            let asked = desk
                .board()
                .answer(&mut conn, &facts, &pin_same, 0, NOW + 7.0)
                .unwrap();
            let ch = asked.challenge.expect("pin same challenge");
            let done = desk
                .board()
                .answer(
                    &mut conn,
                    &facts,
                    &confirm("p-3c", &ch.challenge_id),
                    0,
                    NOW + 8.0,
                )
                .unwrap();
            assert_eq!(done.status, ActionStatus::Done, "{done:?}");
            assert_eq!(
                lock(&desk.board().feed)
                    .as_ref()
                    .unwrap()
                    .snapshot()
                    .modes
                    .judge_diversity,
                JudgeDiversity::SingleModel
            );
            let pin_options: Vec<_> = row(
                &query_settings(&handler),
                orch_contract::SettingKey::ParserPins,
            )
            .options
            .into_iter()
            .filter(|o| o.entry.as_deref() == Some("verify"))
            .map(|o| o.value)
            .collect();
            assert_eq!(
                pin_options,
                vec![
                    orch_contract::Scalar::Null,
                    orch_contract::Scalar::Str("claude.claude_plan.critic.max".into()),
                    orch_contract::Scalar::Str("agy.google_plan.other.none".into()),
                ]
            );
            let main_refused = desk
                .board()
                .answer(
                    &mut conn,
                    &facts,
                    &set(
                        "p-4",
                        orch_contract::SettingKey::LandingDefault,
                        orch_contract::Scalar::Str("main".into()),
                    ),
                    0,
                    NOW + 9.0,
                )
                .unwrap();
            assert_eq!(code(&main_refused), Some("refused"), "{main_refused:?}");
            assert!(main_refused.challenge.is_none());

            // Unpinning verify restores CrossVendor diversity.
            let unpin_again = act(
                "p-5",
                ActionParams::SettingsPin {
                    role: "verify".into(),
                    offering_id: None,
                },
            );
            let asked = desk
                .board()
                .answer(&mut conn, &facts, &unpin_again, 0, NOW + 10.0)
                .unwrap();
            let ch = asked.challenge.expect("unpin restore challenge");
            let done = desk
                .board()
                .answer(
                    &mut conn,
                    &facts,
                    &confirm("p-5c", &ch.challenge_id),
                    0,
                    NOW + 11.0,
                )
                .unwrap();
            assert_eq!(done.status, ActionStatus::Done, "{done:?}");
            assert_eq!(
                lock(&desk.board().feed)
                    .as_ref()
                    .unwrap()
                    .snapshot()
                    .modes
                    .judge_diversity,
                JudgeDiversity::CrossVendor
            );
        }

        #[test]
        fn a_policy_change_before_confirm_escalates_conflicts_or_keeps_unchanged() {
            let dir = folder(HOSTS, ROUTES);
            fs::write(
                dir.path().join("policy.toml"),
                "[quota]\nhuman_reserve_pct = 10\n",
            )
            .unwrap();
            let board = Board::reading(dir.path().to_owned(), Some("ko_KR.UTF-8".into()));
            let mut conn = db();
            let facts = EngineFacts::new("run-1", NOW);
            apply_now(&mut conn, &board, dir.path(), &facts, NOW);

            // 10 -> 20 is strengthen (Enter, not human_only).
            let asked = board
                .answer(
                    &mut conn,
                    &facts,
                    &set(
                        "e-1",
                        orch_contract::SettingKey::HumanReservePct,
                        orch_contract::Scalar::Int(20),
                    ),
                    0,
                    NOW + 1.0,
                )
                .unwrap();
            let ch = asked.challenge.expect("enter challenge");
            assert!(!ch.human_only);

            // While the Enter challenge is open, control_apply raises reserve to 30.
            fs::write(
                dir.path().join("policy.toml"),
                "[quota]\nhuman_reserve_pct = 30\n",
            )
            .unwrap();
            apply_now(&mut conn, &board, dir.path(), &facts, NOW + 2.0);

            // Confirming 20 now weakens 30 -> 20 (HumanOnly > Enter): gate answers stale.
            let stale = board
                .answer(
                    &mut conn,
                    &facts,
                    &confirm("e-1c", &ch.challenge_id),
                    0,
                    NOW + 3.0,
                )
                .unwrap();
            assert_eq!(stale.status, ActionStatus::Stale, "{stale:?}");
            assert_eq!(
                lock(&board.feed)
                    .as_ref()
                    .unwrap()
                    .snapshot()
                    .modes
                    .human_reserve_pct,
                30
            );

            // Re-selecting the already-applied value (30) succeeds without rewriting or snapshotting.
            let snaps_before = snapshot_count(&conn);
            let text_before = fs::read_to_string(dir.path().join("policy.toml")).unwrap();
            let same = board
                .answer(
                    &mut conn,
                    &facts,
                    &set(
                        "e-2",
                        orch_contract::SettingKey::HumanReservePct,
                        orch_contract::Scalar::Int(30),
                    ),
                    0,
                    NOW + 4.0,
                )
                .unwrap();
            let ch2 = same.challenge.expect("neutral challenge");
            assert!(!ch2.human_only);
            let done = board
                .answer(
                    &mut conn,
                    &facts,
                    &confirm("e-2c", &ch2.challenge_id),
                    0,
                    NOW + 5.0,
                )
                .unwrap();
            assert_eq!(done.status, ActionStatus::Done, "{done:?}");
            assert_eq!(snapshot_count(&conn), snaps_before);
            assert_eq!(
                fs::read_to_string(dir.path().join("policy.toml")).unwrap(),
                text_before
            );

            // Editing policy.toml on disk after modal opens causes conflict on confirm without clobbering.
            let ask3 = board
                .answer(
                    &mut conn,
                    &facts,
                    &set(
                        "e-3",
                        orch_contract::SettingKey::HumanReservePct,
                        orch_contract::Scalar::Int(50),
                    ),
                    0,
                    NOW + 6.0,
                )
                .unwrap();
            let ch3 = ask3.challenge.expect("challenge");
            let external = "[quota]\nhuman_reserve_pct = 40\n";
            fs::write(dir.path().join("policy.toml"), external).unwrap();
            let conflicted = board
                .answer(
                    &mut conn,
                    &facts,
                    &confirm("e-3c", &ch3.challenge_id),
                    0,
                    NOW + 7.0,
                )
                .unwrap();
            assert_eq!(code(&conflicted), Some("conflict"), "{conflicted:?}");
            assert_eq!(
                fs::read_to_string(dir.path().join("policy.toml")).unwrap(),
                external
            );
            assert!(shown(&board).is_some());

            // Corrupting the latest snapshot hash after an Enter modal opens must never fall back
            // to the default 20% reserve: Enter confirm (stale), human_only confirm (refused), and
            // fresh settings_set (refused) all preserve policy.toml and policy_snapshots.
            fs::write(
                dir.path().join("policy.toml"),
                "[quota]\nhuman_reserve_pct = 10\n",
            )
            .unwrap();
            apply_now(&mut conn, &board, dir.path(), &facts, NOW + 8.0);
            let enter_asked = board
                .answer(
                    &mut conn,
                    &facts,
                    &set(
                        "e-corrupt-enter",
                        orch_contract::SettingKey::HumanReservePct,
                        orch_contract::Scalar::Int(20),
                    ),
                    0,
                    NOW + 9.0,
                )
                .unwrap();
            let enter_ch = enter_asked.challenge.expect("enter challenge");
            assert!(!enter_ch.human_only);
            let human_asked = board
                .answer(
                    &mut conn,
                    &facts,
                    &set(
                        "e-corrupt-human",
                        orch_contract::SettingKey::HumanReservePct,
                        orch_contract::Scalar::Int(0),
                    ),
                    0,
                    NOW + 9.5,
                )
                .unwrap();
            let human_ch = human_asked.challenge.expect("human challenge");
            assert!(human_ch.human_only);

            fs::write(
                dir.path().join("policy.toml"),
                "[quota]\nhuman_reserve_pct = 30\n",
            )
            .unwrap();
            apply_now(&mut conn, &board, dir.path(), &facts, NOW + 10.0);
            let count_before = snapshot_count(&conn);
            conn.execute(
                "UPDATE policy_snapshots SET hash = 'corrupted-hash' \
                 WHERE id = (SELECT MAX(id) FROM policy_snapshots)",
                [],
            )
            .unwrap();

            let enter_confirm = board
                .answer(
                    &mut conn,
                    &facts,
                    &confirm("e-corrupt-enter-c", &enter_ch.challenge_id),
                    0,
                    NOW + 11.0,
                )
                .unwrap();
            assert_eq!(
                enter_confirm.status,
                ActionStatus::Stale,
                "{enter_confirm:?}"
            );

            let human_confirm = board
                .answer(
                    &mut conn,
                    &facts,
                    &confirm("e-corrupt-human-c", &human_ch.challenge_id),
                    0,
                    NOW + 11.5,
                )
                .unwrap();
            assert_eq!(code(&human_confirm), Some("refused"), "{human_confirm:?}");

            let fresh = board
                .answer(
                    &mut conn,
                    &facts,
                    &set(
                        "e-corrupt-fresh",
                        orch_contract::SettingKey::HumanReservePct,
                        orch_contract::Scalar::Int(20),
                    ),
                    0,
                    NOW + 12.0,
                )
                .unwrap();
            assert_eq!(code(&fresh), Some("refused"), "{fresh:?}");
            assert!(fresh.challenge.is_none());

            assert_eq!(snapshot_count(&conn), count_before);
            assert!(
                fs::read_to_string(dir.path().join("policy.toml"))
                    .unwrap()
                    .contains("human_reserve_pct = 30")
            );
        }
    }

    #[test]
    fn an_action_nobody_takes_is_busy_and_never_runs() {
        let f = Fixture::new();
        let (handler, desk) = f.pair();
        let started = Instant::now();
        let err = handler.act(pause(), &peer()).unwrap_err();
        assert_eq!(err.code, ErrorCode::Busy);
        assert!(started.elapsed() >= SHORT);
        let ticket = desk.next(Duration::ZERO).expect("the withdrawn ticket");
        assert!(!ticket.answer(|_| unreachable!("a withdrawn action ran")));
        assert!(!crate::control::paused(&f.conn()).unwrap());
    }

    #[test]
    fn an_action_withdrawn_is_written_down_with_what_the_manager_was_at() {
        let f = Fixture::new();
        let (mut handler, desk) = f.pair();
        let lines = Arc::new(Mutex::new(Vec::new()));
        let told = Arc::clone(&lines);
        handler.note = Box::new(move |line| lock(&told).push(line.to_owned()));
        desk.board().doing().enter("a review");
        for id in ["r-1", "r-2"] {
            let mut request = pause();
            request.request_id = id.into();
            assert_eq!(
                handler.act(request, &peer()).unwrap_err().code,
                ErrorCode::Busy
            );
        }
        // One line for both, within a minute.
        let lines = lock(&lines).clone();
        assert_eq!(lines.len(), 1, "{lines:?}");
        let start = "human socket: pause was not started within 0.1 s: the manager was \
                     longest at a review for ";
        assert!(lines[0].starts_with(start), "{lines:?}");
    }

    /// The part that took the time is named, not the one the manager had just gone on to.
    #[test]
    fn a_withdrawn_action_names_what_the_manager_was_longest_at() {
        let f = Fixture::new();
        let (mut handler, desk) = f.pair();
        handler.human_wait = Duration::from_millis(900);
        let lines = Arc::new(Mutex::new(Vec::new()));
        let told = Arc::clone(&lines);
        handler.note = Box::new(move |line| lock(&told).push(line.to_owned()));
        // Long before the action, and so not what it waited for.
        desk.board().doing().enter("a review");
        std::thread::sleep(Duration::from_millis(1_200));
        desk.board().doing().enter("the look at the repository");
        std::thread::scope(|s| {
            let doing = Arc::clone(desk.board().doing());
            s.spawn(move || {
                std::thread::sleep(Duration::from_millis(700));
                doing.enter("a merge");
            });
            assert!(handler.act(pause(), &peer()).is_err());
        });
        let lines = lock(&lines).clone();
        assert!(lines[0].contains("the look at the repository"), "{lines:?}");
    }

    /// The client has given up by then, and shows the same as for an action never started.
    #[test]
    fn an_action_answered_after_its_client_gave_up_is_written_down() {
        let f = Fixture::new();
        let (mut handler, desk) = f.pair();
        let lines = Arc::new(Mutex::new(Vec::new()));
        let told = Arc::clone(&lines);
        handler.note = Box::new(move |line| lock(&told).push(line.to_owned()));
        std::thread::scope(|s| {
            s.spawn(move || {
                let ticket = desk.next(Duration::from_secs(5)).unwrap();
                let _part = desk.board().doing().within("an action");
                ticket.answer(|req| {
                    std::thread::sleep(Duration::from_millis(1_200));
                    Ok(done_response(req))
                });
            });
            assert!(handler.act(pause(), &peer()).is_ok());
        });
        let lines = lock(&lines).clone();
        assert_eq!(lines.len(), 1, "{lines:?}");
        let start = "human socket: pause was answered only after ";
        assert!(lines[0].starts_with(start), "{lines:?}");
        assert!(lines[0].contains("longest at an action for "), "{lines:?}");
    }

    #[test]
    fn an_action_the_manager_started_is_waited_for() {
        let f = Fixture::new();
        let (mut handler, desk) = f.pair();
        handler.note = Box::new(|line| panic!("{line}"));
        let mut conn = f.conn();
        let response = std::thread::scope(|s| {
            s.spawn(move || {
                let ticket = desk.next(Duration::from_secs(5)).unwrap();
                assert!(ticket.answer(|req| {
                    std::thread::sleep(SHORT * 3);
                    answer(&mut conn, desk.board(), req, 0, 2_000.0)
                }));
            });
            handler.act(pause(), &peer())
        });
        assert_eq!(response.unwrap().status, ActionStatus::Done);
        assert!(crate::control::paused(&f.conn()).unwrap());
    }

    #[test]
    fn a_full_stop_leaves_the_file_and_is_accepted_without_the_manager() {
        let f = Fixture::new();
        let (mut handler, desk) = f.pair();
        handler.human_wait = Duration::from_secs(5);
        let started = Instant::now();
        let response = handler.act(stop("all", None), &peer()).unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the stop's own wait"
        );
        assert_eq!(response.status, ActionStatus::Accepted);
        assert_eq!(response.request_id, "r-1");
        assert!(f.stop_file.is_file());
        // Withdrawn: the manager records the stop from the file instead.
        assert!(
            !desk
                .next(Duration::ZERO)
                .unwrap()
                .answer(|_| unreachable!())
        );
        // The same stop sent again gets the same answer and is not handed over again.
        assert_eq!(handler.act(stop("all", None), &peer()).unwrap(), response);
        assert!(desk.next(Duration::ZERO).is_none());
        // Another stop finds the file there and is the same request.
        let mut other = stop("all", None);
        other.request_id = "r-2".into();
        assert_eq!(
            handler.act(other, &peer()).unwrap().status,
            ActionStatus::Accepted
        );
    }

    #[test]
    fn a_full_stop_the_manager_records_is_done() {
        let f = Fixture::new();
        let (handler, desk) = f.pair();
        let mut conn = f.conn();
        let done = &AtomicBool::new(false);
        let response = std::thread::scope(|s| {
            s.spawn(move || manager(&desk, &mut conn, done));
            let response = handler.act(stop("all", None), &peer());
            done.store(true, Ordering::SeqCst);
            response
        });
        assert_eq!(response.unwrap().status, ActionStatus::Done);
        assert!(f.stop_file.is_file());
        let stops = read::active_stops(&f.conn()).unwrap();
        assert_eq!(
            stops.iter().map(|s| s.scope.as_str()).collect::<Vec<_>>(),
            ["all"]
        );
    }

    #[test]
    fn a_stop_that_cannot_leave_its_file_waits_for_the_manager() {
        let f = Fixture::new();
        let (mut handler, _desk) = f.pair();
        handler.stop_file = f.stop_file.join("no-such-dir").join("stop-request");
        let err = handler.act(stop("all", None), &peer()).unwrap_err();
        assert_eq!(err.code, ErrorCode::Busy);
    }

    #[test]
    fn a_narrower_stop_leaves_no_file() {
        let f = Fixture::new();
        let (handler, desk) = f.pair();
        let mut conn = f.conn();
        let done = &AtomicBool::new(false);
        let card = orch_contract::TargetRef::new(orch_contract::ids::Kind::Card, "C00001").unwrap();
        let mut narrow = stop("card", Some("C00001"));
        narrow.target = Some(card.clone());
        std::thread::scope(|s| {
            s.spawn(move || manager(&desk, &mut conn, done));
            let _ = handler.act(narrow, &peer());
            done.store(true, Ordering::SeqCst);
        });
        assert!(!f.stop_file.exists());
        let mut targeted = stop("all", None);
        targeted.target = Some(card);
        assert!(!full_stop(&targeted));
        assert!(!full_stop(&stop("all", Some("x"))));
        assert!(!full_stop(&stop("card", None)));
        assert!(full_stop(&stop("all", None)));
    }

    #[test]
    fn se4_decide_is_refused_without_the_manager() {
        let f = Fixture::new();
        let (handler, desk) = f.pair();
        let req = request(
            ActionKind::Se4Decide,
            ActionParams::Se4Decide {
                item_id: "i-1".into(),
                decision: "approve".into(),
            },
        );
        let response = handler.act(req, &peer()).unwrap();
        assert_eq!(response.status, ActionStatus::Rejected);
        assert_eq!(response.error.unwrap().code, "refused");
        assert!(desk.next(Duration::ZERO).is_none());
    }

    #[test]
    fn a_refused_se4_decide_takes_its_request_id_and_so_does_a_stop() {
        let f = Fixture::new();
        let (handler, desk) = f.pair();
        // No manager: every action that reaches the inbox is answered at once.
        drop(desk);
        assert_eq!(
            handler.act(se4(), &peer()).unwrap().error.unwrap().code,
            "refused"
        );
        // The same id for a stop is another request: refused before it leaves a file.
        let other = handler.act(stop("all", None), &peer()).unwrap();
        assert_eq!(other.error.unwrap().code, "bad_request");
        assert!(!f.stop_file.exists());
        // And the other way round.
        let f = Fixture::new();
        let (handler, desk) = f.pair();
        drop(desk);
        assert_eq!(
            handler.act(stop("all", None), &peer()).unwrap().status,
            ActionStatus::Accepted
        );
        let other = handler.act(se4(), &peer()).unwrap();
        assert_eq!(other.error.unwrap().code, "bad_request");
    }

    #[test]
    fn anything_else_the_manager_does_not_handle_yet_is_refused() {
        let mut conn = Fixture::new().conn();
        let req = request(
            ActionKind::Se4Decide,
            ActionParams::Se4Decide {
                item_id: "i-1".into(),
                decision: "approve".into(),
            },
        );
        let board = Board::new();
        let response = answer(&mut conn, &board, &req, 0, 2_000.0).unwrap();
        assert_eq!(response.status, ActionStatus::Rejected);
        assert_eq!(response.error.unwrap().code, "refused");
        // Another request needs its own id: this one already has an answer.
        let mut other = pause();
        other.request_id = "r-other".into();
        assert_eq!(
            answer(&mut conn, &board, &other, 0, 2_000.0)
                .unwrap()
                .status,
            ActionStatus::Done
        );
    }

    #[test]
    fn one_card_without_a_goal_is_refused_until_the_engine_starts_it() {
        let mut conn = Fixture::new().conn();
        let req = request(
            ActionKind::CardStart,
            ActionParams::CardStart {
                card_json: "{}".into(),
                folder_choice: "current".into(),
                approval_mode: None,
            },
        );
        let response = answer(&mut conn, &Board::new(), &req, 0, 2_000.0).unwrap();
        assert_eq!(response.error.expect("an error").code, "refused");
        assert!(response.challenge.is_none());
    }

    #[test]
    fn the_snapshot_waits_for_the_first_publish() {
        let f = Fixture::new();
        let (handler, desk) = f.pair();
        let args = Map::new();
        assert_eq!(
            handler.query("snapshot", &args, &peer()).unwrap_err().code,
            ErrorCode::Busy
        );
        assert_eq!(
            handler.subscribe(None, false, &peer()).err().unwrap().code,
            ErrorCode::Busy
        );
        let facts = EngineFacts::new("run-1", 1_000.0);
        assert_eq!(desk.board().publish(&f.conn(), &facts, 1_000.0).unwrap(), 0);
        let snapshot = handler.query("snapshot", &args, &peer()).unwrap();
        assert_eq!(snapshot["run_id"], "run-1");
        assert_eq!(snapshot["seq"], 0);
        assert_eq!(
            handler.query("peek", &args, &peer()).unwrap_err().code,
            ErrorCode::BadRequest
        );
        assert_eq!(
            handler
                .query("unknown_query", &args, &peer())
                .unwrap_err()
                .code,
            ErrorCode::NotFound
        );
    }

    #[test]
    fn a_stream_sends_what_the_manager_publishes() {
        let f = Fixture::new();
        let (handler, desk) = f.pair();
        let mut conn = f.conn();
        let facts = EngineFacts::new("run-1", 1_000.0);
        desk.board().publish(&conn, &facts, 1_000.0).unwrap();
        let mut stream = handler.subscribe(None, false, &peer()).unwrap();
        assert!(stream.next(SHORT).is_none());
        crate::control::act(&mut conn, &pause(), 0, 1_001.0)
            .unwrap()
            .unwrap();
        let started = Instant::now();
        let sent = std::thread::scope(|s| {
            let waiting = s.spawn(move || stream.next(Duration::from_secs(5)));
            std::thread::sleep(SHORT);
            let sent = desk.board().publish(&conn, &facts, 1_001.0).unwrap();
            (sent, waiting.join().unwrap())
        });
        // Woken by the publish, not by its own wait running out.
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(sent.0 > 0);
        let first = sent.1.expect("an event once published");
        assert_eq!(first.seq, 1);
        // A screen ahead of the feed resyncs.
        let mut ahead = handler.subscribe(Some(99), false, &peer()).unwrap();
        let resync = ahead.next(SHORT).unwrap();
        assert!(
            matches!(resync.body, UxEventBody::ResyncRequired { .. }),
            "{resync:?}"
        );
        assert!(ahead.next(SHORT).is_none());
    }

    fn stopped_events(conn: &Connection) -> i64 {
        conn.query_row(
            "SELECT count(*) FROM events WHERE kind='stopped'",
            [],
            |r| r.get(0),
        )
        .unwrap()
    }

    /// A handler around a published board that beats every [`SHORT`], and its inbox.
    fn beating(f: &Fixture) -> (EngineHandler, Receiver<Inbox>) {
        let (send, inbox) = mpsc::channel();
        let board = Arc::new(Board {
            beat: SHORT,
            ..Board::default()
        });
        let handler = EngineHandler::new(Arc::clone(&board), send, f.stop_file.clone(), || 1.0);
        board
            .publish(&f.conn(), &EngineFacts::new("run-1", 1_000.0), 1_000.0)
            .unwrap();
        (handler, inbox)
    }

    #[test]
    fn an_idle_feed_sends_every_screen_the_same_heartbeat() {
        let f = Fixture::new();
        let (handler, _inbox) = beating(&f);
        let start = handler.query("snapshot", &Map::new(), &peer()).unwrap();
        let start: orch_contract::Snapshot = serde_json::from_value(start).unwrap();
        let mut a = handler.subscribe(None, false, &peer()).unwrap();
        let mut b = handler.subscribe(None, false, &peer()).unwrap();
        // Nothing is published: the beat comes from the socket threads alone, whatever the
        // manager thread is doing.
        let started = Instant::now();
        let first = a.next(Duration::from_secs(5)).expect("a heartbeat");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the stream's own wait"
        );
        assert!(matches!(first.body, UxEventBody::Heartbeat {}), "{first:?}");
        assert_eq!(first.seq, 1);
        assert!(first.at >= 1_000.0);
        let mut heard = vec![first.clone()];
        heard.extend(a.next(Duration::from_secs(5)));
        let other = b.next(Duration::from_secs(5)).unwrap();
        assert_eq!((other.seq, other.at), (first.seq, first.at));
        // A screen that subscribes again from the start gets the same history.
        let mut again = handler.subscribe(Some(0), false, &peer()).unwrap();
        let replay = again.next(SHORT).unwrap();
        assert_eq!((replay.seq, replay.at), (first.seq, first.at));
        // The screens' own reducer over what they heard reaches the engine's snapshot.
        let reduced = orch_contract::reduce_all(&start, &heard).unwrap();
        let now = handler.query("snapshot", &Map::new(), &peer()).unwrap();
        let now: orch_contract::Snapshot = serde_json::from_value(now).unwrap();
        assert!(now.seq >= reduced.seq);
        let mut tail = handler
            .subscribe(Some(reduced.seq), false, &peer())
            .unwrap();
        let mut rest = Vec::new();
        while let Some(e) = tail.next(Duration::ZERO) {
            if e.seq > now.seq {
                break;
            }
            rest.push(e);
        }
        assert_eq!(orch_contract::reduce_all(&reduced, &rest).unwrap(), now);
    }

    #[test]
    fn a_screen_ahead_of_the_feed_resyncs_even_after_a_quiet_spell() {
        let f = Fixture::new();
        let (handler, _inbox) = beating(&f);
        let mut ahead = handler.subscribe(Some(1), false, &peer()).unwrap();
        let first = ahead.next(SHORT).unwrap();
        assert!(
            matches!(first.body, UxEventBody::ResyncRequired { .. }),
            "{first:?}"
        );
        drop(ahead);
        // Long enough without a screen for the next read to send a heartbeat first.
        std::thread::sleep(SHORT + Duration::from_millis(50));
        let mut ahead = handler.subscribe(Some(1), false, &peer()).unwrap();
        let first = ahead.next(SHORT).unwrap();
        assert!(
            matches!(first.body, UxEventBody::ResyncRequired { .. }),
            "{first:?}"
        );
        // A screen on time hears that heartbeat.
        let mut current = handler.subscribe(Some(0), false, &peer()).unwrap();
        let beat = current.next(Duration::from_secs(5)).unwrap();
        assert!(matches!(beat.body, UxEventBody::Heartbeat {}), "{beat:?}");
        assert_eq!(beat.seq, 1);
    }

    #[test]
    fn a_full_stop_where_its_file_cannot_be_is_busy_without_the_manager() {
        let f = Fixture::new();
        let (handler, _desk) = f.pair();
        // A directory where the file would be: no request a worker or the manager reads.
        std::fs::create_dir(&f.stop_file).unwrap();
        let err = handler.act(stop("all", None), &peer()).unwrap_err();
        assert_eq!(err.code, ErrorCode::Busy);
        std::fs::remove_dir(&f.stop_file).unwrap();
        // A link to nothing, likewise; it is left as it is.
        std::os::unix::fs::symlink(f.stop_file.with_extension("gone"), &f.stop_file).unwrap();
        let (handler, _desk) = f.pair();
        let err = handler.act(stop("all", None), &peer()).unwrap_err();
        assert_eq!(err.code, ErrorCode::Busy);
        assert!(f.stop_file.symlink_metadata().unwrap().is_symlink());
        std::fs::remove_file(&f.stop_file).unwrap();
        // A request already there is kept as it was, and the stop is accepted.
        std::fs::write(&f.stop_file, "stop 1\n").unwrap();
        let (handler, _desk) = f.pair();
        let response = handler.act(stop("all", None), &peer()).unwrap();
        assert_eq!(response.status, ActionStatus::Accepted);
        assert_eq!(std::fs::read_to_string(&f.stop_file).unwrap(), "stop 1\n");
    }

    #[test]
    fn a_request_id_runs_once_and_never_for_another_request() {
        let f = Fixture::new();
        let (handler, desk) = f.pair();
        let mut conn = f.conn();
        let done = &AtomicBool::new(false);
        let (paused, again, other, stopped, resent) = std::thread::scope(|s| {
            s.spawn(move || manager(&desk, &mut conn, done));
            let paused = handler.act(pause(), &peer()).unwrap();
            let again = handler.act(pause(), &peer()).unwrap();
            // Another request under the pause's id: refused before it leaves a file.
            let other = handler.act(stop("all", None), &peer()).unwrap();
            let mut fresh = stop("all", None);
            fresh.request_id = "r-2".into();
            let stopped = handler.act(fresh.clone(), &peer()).unwrap();
            let resent = handler.act(fresh, &peer()).unwrap();
            done.store(true, Ordering::SeqCst);
            (paused, again, other, stopped, resent)
        });
        assert_eq!(paused.status, ActionStatus::Done);
        assert_eq!(again, paused);
        assert_eq!(other.status, ActionStatus::Rejected);
        assert_eq!(other.error.unwrap().code, "bad_request");
        assert_eq!(stopped.status, ActionStatus::Done);
        assert_eq!(resent, stopped);
        let conn = f.conn();
        assert_eq!(read::active_stops(&conn).unwrap().len(), 1);
        assert_eq!(stopped_events(&conn), 1);
    }

    #[test]
    fn a_copy_sent_while_its_request_runs_shares_its_answer() {
        let f = Fixture::new();
        let (mut handler, desk) = f.pair();
        handler.stop_wait = Duration::from_secs(5);
        let mut conn = f.conn();
        let (first, second) = std::thread::scope(|s| {
            let a = s.spawn(|| handler.act(stop("all", None), &peer()));
            let ticket = desk.next(Duration::from_secs(5)).expect("the first copy");
            // The second copy arrives while the first is with the manager.
            let b = s.spawn(|| handler.act(stop("all", None), &peer()));
            std::thread::sleep(SHORT);
            assert!(desk.next(Duration::ZERO).is_none(), "handed over once");
            assert!(ticket.answer(|req| answer(&mut conn, desk.board(), req, 0, 2_000.0)));
            (a.join().unwrap().unwrap(), b.join().unwrap().unwrap())
        });
        assert_eq!(first.status, ActionStatus::Done);
        assert_eq!(first, second);
        assert!(desk.next(Duration::ZERO).is_none());
        let conn = f.conn();
        assert_eq!(read::active_stops(&conn).unwrap().len(), 1);
        assert_eq!(stopped_events(&conn), 1);
    }

    #[test]
    fn a_request_answered_before_is_answered_again_without_its_file() {
        let f = Fixture::new();
        let (handler, desk) = f.pair();
        let mut conn = f.conn();
        let done = &AtomicBool::new(false);
        let first = std::thread::scope(|s| {
            // The manager's end goes with it: from then on nothing is answered.
            s.spawn(move || manager(&desk, &mut conn, done));
            let first = handler.act(stop("all", None), &peer());
            done.store(true, Ordering::SeqCst);
            first
        })
        .unwrap();
        assert_eq!(first.status, ActionStatus::Done);
        // The manager took the file in; as many answers since as are kept with it.
        std::fs::remove_file(&f.stop_file).unwrap();
        for n in 0..crate::human::confirm::ANSWERS_KEPT - 1 {
            let mut other = se4();
            other.request_id = format!("r-se4-{n}");
            handler.act(other, &peer()).unwrap();
        }
        assert_eq!(handler.act(stop("all", None), &peer()).unwrap(), first);
        assert!(!f.stop_file.exists());
    }

    #[test]
    fn a_running_request_keeps_its_id_however_many_come_after_it() {
        for others in [TAKEN_KEPT, TAKEN_KEPT + 1] {
            let f = Fixture::new();
            let (mut handler, desk) = f.pair();
            handler.human_wait = Duration::from_secs(10);
            let mut conn = f.conn();
            let (paused, again) = std::thread::scope(|s| {
                let first = s.spawn(|| handler.act(pause(), &peer()));
                let ticket = desk.next(Duration::from_secs(5)).expect("the pause");
                for n in 0..others {
                    handler
                        .act(with_id(se4(), &format!("r-se4-{n}")), &peer())
                        .unwrap();
                }
                let stopped = handler.act(stop("all", None), &peer()).unwrap();
                assert_eq!(stopped.error.unwrap().code, "bad_request", "{others}");
                assert!(desk.next(Duration::ZERO).is_none(), "{others}");
                assert!(!f.stop_file.exists(), "{others}");
                // The same pause again waits for the first: one ticket, one answer.
                let copy = s.spawn(|| handler.act(pause(), &peer()));
                std::thread::sleep(SHORT);
                assert!(desk.next(Duration::ZERO).is_none(), "{others}");
                assert!(ticket.answer(|req| answer(&mut conn, desk.board(), req, 0, 2_000.0)));
                (
                    first.join().unwrap().unwrap(),
                    copy.join().unwrap().unwrap(),
                )
            });
            assert_eq!(paused.status, ActionStatus::Done, "{others}");
            assert_eq!(again, paused, "{others}");
            assert!(!f.stop_file.exists(), "{others}");
            assert!(read::active_stops(&f.conn()).unwrap().is_empty());
        }
    }

    /// A handler and desk whose board has `room` places for running requests.
    fn cramped(f: &Fixture, room: usize) -> (EngineHandler, Desk) {
        let (send, inbox) = mpsc::channel();
        let board = Arc::new(Board {
            room,
            ..Board::default()
        });
        let mut handler = EngineHandler::new(Arc::clone(&board), send, f.stop_file.clone(), || {
            1_765_400_000.0
        });
        handler.human_wait = Duration::from_secs(10);
        handler.stop_wait = SHORT;
        (handler, Desk { inbox, board })
    }

    fn with_id(mut req: ActionRequest, id: &str) -> ActionRequest {
        req.request_id = id.into();
        req
    }

    #[test]
    fn with_every_place_running_a_new_request_is_busy_and_only_a_failed_one_makes_room() {
        let f = Fixture::new();
        let (handler, desk) = cramped(&f, 2);
        let mut conn = f.conn();
        std::thread::scope(|s| {
            let first = s.spawn(|| handler.act(with_id(pause(), "r-a"), &peer()));
            let a = desk.next(Duration::from_secs(5)).expect("r-a");
            let second =
                s.spawn(|| handler.act(with_id(stop("card", Some("C00001")), "r-b"), &peer()));
            let b = desk.next(Duration::from_secs(5)).expect("r-b");
            // Both places run: a third request does nothing.
            let third = handler.act(with_id(stop("all", None), "r-c"), &peer());
            assert_eq!(third.unwrap_err().code, ErrorCode::Busy);
            assert!(!f.stop_file.exists());
            assert!(desk.next(Duration::ZERO).is_none());
            // The second fails, so its place may go; the first still runs and keeps its id.
            assert!(b.answer(|_| Err(WireError::new(ErrorCode::Internal))));
            assert_eq!(
                second.join().unwrap().unwrap_err().code,
                ErrorCode::Internal
            );
            let refused = handler.act(with_id(se4(), "r-c"), &peer()).unwrap();
            assert_eq!(refused.error.unwrap().code, "refused");
            let other = handler.act(with_id(stop("all", None), "r-a"), &peer());
            assert_eq!(other.unwrap().error.unwrap().code, "bad_request");
            assert!(!f.stop_file.exists());
            assert!(a.answer(|req| answer(&mut conn, desk.board(), req, 0, 2_000.0)));
            assert_eq!(first.join().unwrap().unwrap().status, ActionStatus::Done);
        });
        assert!(desk.next(Duration::ZERO).is_none());
    }

    #[test]
    fn a_closed_desk_lets_go_of_the_actions_waiting_and_to_come() {
        let f = Fixture::new();
        let (mut handler, mut desk) = f.pair();
        handler.stop_wait = Duration::from_secs(10);
        handler.human_wait = Duration::from_secs(10);
        let (stopped, paused) = std::thread::scope(|s| {
            let stopped = s.spawn(|| handler.act(stop("all", None), &peer()));
            let deadline = Instant::now() + Duration::from_secs(5);
            while !f.stop_file.exists() {
                assert!(Instant::now() < deadline, "the stop left no file");
                std::thread::sleep(Duration::from_millis(5));
            }
            let started = Instant::now();
            desk.close();
            let stopped = stopped.join().unwrap();
            assert!(started.elapsed() < Duration::from_secs(1));
            (stopped, handler.act(with_id(pause(), "r-2"), &peer()))
        });
        assert_eq!(stopped.unwrap().status, ActionStatus::Accepted);
        assert_eq!(paused.unwrap_err().code, ErrorCode::Busy);
        assert!(desk.next(Duration::ZERO).is_none());
    }

    #[test]
    fn a_manager_reading_the_stop_file_finds_a_full_stop_with_its_ticket_or_not_at_all() {
        let f = Fixture::new();
        let (mut handler, desk) = f.pair();
        handler.stop_wait = Duration::from_secs(10);
        let mut conn = f.conn();
        let stopped = std::thread::scope(|s| {
            // While the manager reads the file, a stop leaves nothing yet.
            let reading = desk.board().stop_file();
            let stopped = s.spawn(|| handler.act(stop("all", None), &peer()));
            std::thread::sleep(SHORT * 3);
            assert!(!f.stop_file.exists());
            assert!(desk.next(Duration::ZERO).is_none());
            drop(reading);
            // Its file shows only with its ticket waiting. Each look holds the manager's lock;
            // the wait between looks does not, or the stop could not take it to write.
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let reading = desk.board().stop_file();
                if f.stop_file.exists() {
                    break;
                }
                drop(reading);
                assert!(Instant::now() < deadline, "the stop left no file");
                std::thread::sleep(Duration::from_millis(1));
            }
            let ticket = desk.next(Duration::ZERO).expect("its ticket");
            assert!(ticket.answer(|req| answer(&mut conn, desk.board(), req, 0, 2_000.0)));
            stopped.join().unwrap()
        });
        assert_eq!(stopped.unwrap().status, ActionStatus::Done);
        assert_eq!(read::active_stops(&conn).unwrap().len(), 1);
    }

    #[test]
    fn the_manager_runs_a_request_it_answered_once() {
        let f = Fixture::new();
        let board = Board::new();
        let mut conn = f.conn();
        let mut fresh = stop("all", None);
        fresh.request_id = "r-2".into();
        let first = answer(&mut conn, &board, &fresh, 0, 2_000.0).unwrap();
        assert_eq!(first.status, ActionStatus::Done);
        // Lifted since: running it again would stop everything again.
        orch_store::write(&mut conn, |tx| {
            orch_store::write::clear_stop(tx, orch_store::write::StopScope::All, None, 2_000.5)
                .map(|_| ())
        })
        .unwrap();
        let again = answer(&mut conn, &board, &fresh, 0, 2_001.0).unwrap();
        assert_eq!(again, first);
        assert!(read::active_stops(&conn).unwrap().is_empty());
        assert_eq!(stopped_events(&conn), 1);
    }

    #[test]
    fn an_answer_is_kept_only_once_the_feed_shows_it() {
        let f = Fixture::new();
        let board = Board::new();
        let facts = EngineFacts::new("run-1", 1_000.0);
        board.publish(&f.conn(), &facts, 1_000.0).unwrap();
        let mut conn = f.conn();
        let held = lock(&board.feed);
        std::thread::scope(|s| {
            let manager = s.spawn(|| answer(&mut conn, &board, &pause(), 0, 1_001.0));
            // Recorded, and now waiting for the feed.
            let deadline = Instant::now() + Duration::from_secs(5);
            while !crate::control::paused(&f.conn()).unwrap() {
                assert!(Instant::now() < deadline, "the pause never ran");
                std::thread::sleep(Duration::from_millis(5));
            }
            std::thread::sleep(SHORT);
            assert!(lock(&board.gate).answered(&pause()).is_none());
            drop(held);
            assert_eq!(manager.join().unwrap().unwrap().status, ActionStatus::Done);
        });
        assert!(lock(&board.gate).answered(&pause()).is_some());
        assert!(lock(&board.feed).as_ref().unwrap().seq() > 0);
    }

    #[test]
    fn a_full_stop_its_file_recorded_first_is_told_once() {
        let f = Fixture::new();
        let (mut handler, desk) = f.pair();
        handler.stop_wait = Duration::from_secs(5);
        let mut conn = f.conn();
        let response = std::thread::scope(|s| {
            let asker = s.spawn(|| handler.act(stop("all", None), &peer()));
            let ticket = desk.next(Duration::from_secs(5)).expect("handed over");
            // The step reads the file before it reaches the ticket, as `record_stop` does.
            orch_store::write(&mut conn, |tx| {
                crate::control::stop(tx, "all", None, 1, 2_000.0)
                    .map(|_| ())
                    .map_err(|_| orch_store::StoreError::Invalid("stop"))
            })
            .unwrap();
            assert!(ticket.answer(|req| answer(&mut conn, desk.board(), req, 1, 2_001.0)));
            asker.join().unwrap()
        });
        assert_eq!(response.unwrap().status, ActionStatus::Done);
        let conn = f.conn();
        assert_eq!(read::active_stops(&conn).unwrap().len(), 1);
        assert_eq!(stopped_events(&conn), 1);
    }

    #[test]
    fn a_request_id_still_with_the_manager_refuses_another_request() {
        let f = Fixture::new();
        let (handler, desk) = f.pair();
        // Withdrawn after its wait: never answered, but its id is taken.
        assert_eq!(
            handler.act(pause(), &peer()).unwrap_err().code,
            ErrorCode::Busy
        );
        let other = handler.act(stop("all", None), &peer()).unwrap();
        assert_eq!(other.status, ActionStatus::Rejected);
        assert_eq!(other.error.unwrap().code, "bad_request");
        assert!(!f.stop_file.exists());
        assert!(read::active_stops(&f.conn()).unwrap().is_empty());
        // The withdrawn request never ran, so sent again it runs.
        assert!(
            desk.next(Duration::ZERO)
                .is_some_and(|t| !t.answer(|_| unreachable!()))
        );
        let mut conn = f.conn();
        let done = &AtomicBool::new(false);
        let again = std::thread::scope(|s| {
            s.spawn(move || manager(&desk, &mut conn, done));
            let again = handler.act(pause(), &peer());
            done.store(true, Ordering::SeqCst);
            again
        });
        assert_eq!(again.unwrap().status, ActionStatus::Done);
        assert!(crate::control::paused(&f.conn()).unwrap());
    }

    #[test]
    fn one_screen_holds_the_lease_until_it_lets_go_or_lapses() {
        let f = Fixture::new();
        let (send, _inbox) = mpsc::channel();
        let board = Arc::new(Board {
            ttl: SHORT,
            ..Board::default()
        });
        let handler = EngineHandler::new(Arc::clone(&board), send, f.stop_file.clone(), || 1.0);
        board
            .publish(&f.conn(), &EngineFacts::new("run-1", 1.0), 1.0)
            .unwrap();
        assert_eq!(board.lease_state(), LeaseState::NotUsed);
        let mut held = handler.subscribe(None, true, &peer()).unwrap();
        assert_eq!(board.lease_state(), LeaseState::Held);
        assert_eq!(
            handler.subscribe(None, true, &peer()).err().unwrap().code,
            ErrorCode::Conflict
        );
        let mut watching = handler.subscribe(None, false, &peer()).unwrap();
        assert!(!watching.renew_lease());
        assert!(held.renew_lease());
        // A closed terminal is no choice to go on in the background: another screen may take
        // over at once, else the lease is lost.
        drop(held);
        assert_eq!(board.lease_state(), LeaseState::Held);
        let next = handler.subscribe(None, true, &peer()).unwrap();
        drop(next);
        std::thread::sleep(SHORT * 2);
        assert_eq!(board.lease_state(), LeaseState::Lost);
        let leaving = handler.subscribe(None, true, &peer()).unwrap();
        board.let_go();
        drop(leaving);
        assert_eq!(board.lease_state(), LeaseState::Released);
        let mut lapsing = handler.subscribe(None, true, &peer()).unwrap();
        std::thread::sleep(SHORT * 2);
        assert_eq!(board.lease_state(), LeaseState::Lost);
        assert!(!lapsing.renew_lease());
        let mut next = handler.subscribe(None, true, &peer()).unwrap();
        assert!(next.renew_lease());
        // The lapsed holder's end does not release the new one.
        drop(lapsing);
        assert_eq!(board.lease_state(), LeaseState::Held);
        std::thread::sleep(SHORT * 2);
        assert!(!next.renew_lease());
        assert_eq!(board.lease_state(), LeaseState::Lost);
    }

    #[test]
    fn a_closed_screen_frees_the_lease_while_its_stream_still_waits() {
        use std::io::{BufRead as _, BufReader, Write as _};
        use std::os::unix::net::UnixStream;

        use super::super::server::{HumanServer, ServerOptions};

        let f = Fixture::new();
        let (send, _inbox) = mpsc::channel();
        let board = Arc::new(Board::default());
        let handler = EngineHandler::new(Arc::clone(&board), send, f.stop_file.clone(), || 1.0);
        board
            .publish(&f.conn(), &EngineFacts::new("run-1", 1.0), 1.0)
            .unwrap();
        let dir = tempfile::Builder::new()
            .prefix("hl")
            .tempdir_in("/tmp")
            .unwrap();
        let path = dir.path().join("sock/human/orch.sock");
        let opts = ServerOptions::new(Arc::new(|_: &UnixStream| peer()));
        let server = HumanServer::bind(&path, Arc::new(handler), opts).unwrap();
        let stopper = server.stopper();
        let serving = std::thread::spawn(move || server.serve());

        let mut screen = UnixStream::connect(&path).unwrap();
        screen
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        screen
            .write_all(
                b"{\"v\":1,\"id\":\"s\",\"op\":\"ux_subscribe\",\"args\":{\"lease\":true}}\n",
            )
            .unwrap();
        let mut reply = String::new();
        BufReader::new(&screen).read_line(&mut reply).unwrap();
        let reply: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(reply["result"]["lease"], true, "{reply}");
        // The stream's writer waits for the next event behind a publish under way, as it can
        // for a whole poll; the screen's terminal closes meanwhile.
        let feed = lock(&board.feed);
        drop(screen);
        // The next screen, often the next `orch` in the same terminal, takes over at once
        // (§22.3), not only once that writer looks again.
        let deadline = Instant::now() + Duration::from_secs(5);
        let taken = loop {
            if board.take_lease().is_ok() {
                break true;
            }
            if Instant::now() >= deadline {
                break false;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        drop(feed);
        stopper.stop();
        serving.join().unwrap().unwrap();
        assert!(taken, "the closed screen still holds the lease");
    }

    fn sample_briefing(
        id: &str,
        scope: orch_contract::BriefingScope,
        goal_id: Option<&str>,
        period_from: f64,
        period_to: f64,
    ) -> Briefing {
        Briefing {
            briefing_id: id.to_owned(),
            scope,
            goal_id: goal_id.map(str::to_owned),
            period_from,
            period_to,
            stats: orch_contract::BriefStats {
                cards_done: 1,
                cards_total: 1,
                checks_passed: 1,
                merges: 1,
                holds_new: 0,
                duration_s: 60,
                limits: Vec::new(),
                api_usd_est: None,
                models: Vec::new(),
                check_counts: None,
                change_size: None,
                pairs: None,
            },
            outputs: Vec::new(),
            landing: None,
            undo_merge_id: None,
            items: Vec::new(),
            actions: Vec::new(),
            proof: None,
            trusted_base: None,
            amendments: Vec::new(),
            one_way: Vec::new(),
            one_way_left_out: None,
            suites_left_out: None,
            lessons: Vec::new(),
            idle_rules: Vec::new(),
            verify_share: orch_contract::VerifyShare {
                target: 0.7,
                actual: None,
            },
            requirements: None,
            judge_notes: None,
        }
    }

    fn seed_goal(conn: &mut Connection, goal_id: &str, now: f64) {
        orch_store::write(conn, |tx| {
            tx.execute(
                "INSERT OR IGNORE INTO repos (id, source_path, canonical_path, default_branch, created_at) \
                 VALUES ('R1', '/tmp/demo', '/tmp/demo', 'main', ?)",
                [now],
            )?;
            orch_store::work::insert_goal(
                tx,
                &orch_store::work::NewGoal {
                    id: goal_id,
                    repo_id: "R1",
                    prompt: "ship feature",
                    state: "done",
                    milestone: None,
                    allowed_effects: &[],
                    created_at: Some(now),
                },
                now,
            )?;
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn briefing_queries_and_mark_read_validate_args_and_filter_corrupt_rows() {
        let f = Fixture::new();
        let (handler, desk) = f.pair();

        // Valid queries before first publish return Busy; invalid args fail fast with BadRequest.
        assert_eq!(
            handler
                .query(
                    "briefing",
                    serde_json::json!({"briefing_id": "B1"})
                        .as_object()
                        .unwrap(),
                    &peer()
                )
                .unwrap_err()
                .code,
            ErrorCode::Busy
        );
        assert_eq!(
            handler
                .query("briefings", &Map::new(), &peer())
                .unwrap_err()
                .code,
            ErrorCode::Busy
        );
        for bad in [
            serde_json::json!({}),
            serde_json::json!({"briefing_id": "B01"}),
            serde_json::json!({"briefing_id": "G1"}),
            serde_json::json!({"briefing_id": "B1", "extra": true}),
        ] {
            assert_eq!(
                handler
                    .query("briefing", bad.as_object().unwrap(), &peer())
                    .unwrap_err()
                    .code,
                ErrorCode::BadRequest,
                "bad briefing args: {bad}"
            );
        }
        for bad in [
            serde_json::json!({"limit": 0}),
            serde_json::json!({"limit": -1}),
            serde_json::json!({"limit": "2"}),
            serde_json::json!({"limit": 1, "extra": 2}),
            serde_json::json!({"unknown": 1}),
        ] {
            assert_eq!(
                handler
                    .query("briefings", bad.as_object().unwrap(), &peer())
                    .unwrap_err()
                    .code,
                ErrorCode::BadRequest,
                "bad briefings args: {bad}"
            );
        }

        let mut conn = f.conn();
        seed_goal(&mut conn, "G1", 100.0);
        let b1 = sample_briefing(
            "B1",
            orch_contract::BriefingScope::GoalDone,
            Some("G1"),
            100.0,
            200.0,
        );
        let b2_corrupt = sample_briefing(
            "B99",
            orch_contract::BriefingScope::Away,
            None,
            100.0,
            210.0,
        );
        orch_store::write(&mut conn, |tx| {
            orch_store::v4::insert_briefing(
                tx,
                &orch_store::v4::BriefingRow {
                    id: "B1".into(),
                    scope: "goal_done".into(),
                    goal_id: Some("G1".into()),
                    period_from: 100.0,
                    period_to: 200.0,
                    payload: serde_json::to_value(&b1).unwrap(),
                    read_at: None,
                    created_at: 200.0,
                },
            )?;
            // Mismatched row.id ("B2") vs payload.briefing_id ("B99"): must be filtered out everywhere.
            orch_store::v4::insert_briefing(
                tx,
                &orch_store::v4::BriefingRow {
                    id: "B2".into(),
                    scope: "away".into(),
                    goal_id: None,
                    period_from: 100.0,
                    period_to: 210.0,
                    payload: serde_json::to_value(&b2_corrupt).unwrap(),
                    read_at: None,
                    created_at: 210.0,
                },
            )?;
            Ok(())
        })
        .unwrap();

        desk.board()
            .publish(&conn, &EngineFacts::new("run-1", 220.0), 220.0)
            .unwrap();

        let snap: orch_contract::Snapshot =
            serde_json::from_value(handler.query("snapshot", &Map::new(), &peer()).unwrap())
                .unwrap();
        assert_eq!(snap.unread_briefings, 1);
        assert_eq!(snap.goals[0].briefing_id.as_deref(), Some("B1"));
        assert_eq!(snap.todo.fyi.len(), 1);
        assert_eq!(snap.todo.fyi[0].item_id, "briefing_unread:B1");

        let list: Vec<Briefing> =
            serde_json::from_value(handler.query("briefings", &Map::new(), &peer()).unwrap())
                .unwrap();
        assert_eq!(list, vec![b1.clone()]);
        assert_eq!(
            handler
                .query(
                    "briefing",
                    serde_json::json!({"briefing_id": "B2"})
                        .as_object()
                        .unwrap(),
                    &peer()
                )
                .unwrap_err()
                .code,
            ErrorCode::NotFound
        );

        // Bad target / item_id / unknown id on briefing_mark_read.
        let mut bad_target = request(
            ActionKind::BriefingMarkRead,
            ActionParams::BriefingMarkRead {
                briefing_id: "B1".into(),
            },
        );
        bad_target.request_id = "r-bad-target".into();
        bad_target.target = Some(orch_contract::TargetRef::new(Kind::Briefing, "B2").unwrap());
        let resp = answer(&mut conn, desk.board(), &bad_target, 0, 221.0).unwrap();
        assert_eq!(resp.status, ActionStatus::Rejected);
        assert_eq!(resp.error.unwrap().code, "bad_request");

        let mut bad_item = request(
            ActionKind::BriefingMarkRead,
            ActionParams::BriefingMarkRead {
                briefing_id: "B1".into(),
            },
        );
        bad_item.request_id = "r-bad-item".into();
        bad_item.item_id = Some("briefing_unread:B2".into());
        let resp = answer(&mut conn, desk.board(), &bad_item, 0, 222.0).unwrap();
        assert_eq!(resp.status, ActionStatus::Rejected);
        assert_eq!(resp.error.unwrap().code, "bad_request");

        let mut corrupt_mark = request(
            ActionKind::BriefingMarkRead,
            ActionParams::BriefingMarkRead {
                briefing_id: "B2".into(),
            },
        );
        corrupt_mark.request_id = "r-corrupt".into();
        let resp = answer(&mut conn, desk.board(), &corrupt_mark, 0, 223.0).unwrap();
        assert_eq!(resp.status, ActionStatus::Rejected);
        assert_eq!(resp.error.unwrap().code, "not_found");

        // Valid mark_read updates snapshot unread count and clears todo.fyi row.
        let mut ok_mark = request(
            ActionKind::BriefingMarkRead,
            ActionParams::BriefingMarkRead {
                briefing_id: "B1".into(),
            },
        );
        ok_mark.request_id = "r-ok".into();
        ok_mark.target = Some(orch_contract::TargetRef::new(Kind::Briefing, "B1").unwrap());
        let resp = answer(&mut conn, desk.board(), &ok_mark, 0, 224.0).unwrap();
        assert_eq!(resp.status, ActionStatus::Done);
        let snap: orch_contract::Snapshot =
            serde_json::from_value(handler.query("snapshot", &Map::new(), &peer()).unwrap())
                .unwrap();
        assert_eq!(snap.unread_briefings, 0);
        assert!(snap.todo.fyi.is_empty());
        assert_eq!(snap.goals[0].briefing_id.as_deref(), Some("B1"));
    }

    #[test]
    fn schema_3_database_serves_empty_briefings_and_refuses_mark_read() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("v3.db");
        let mut conn = orch_store::open(&db).unwrap();
        orch_store::migrate_to(&mut conn, 3).unwrap();
        let (handler, desk) = Desk::pair(dir.path().join("stop"), || 100.0);
        desk.board()
            .publish(&conn, &EngineFacts::new("run-v3", 100.0), 100.0)
            .unwrap();
        let list: Vec<Briefing> =
            serde_json::from_value(handler.query("briefings", &Map::new(), &peer()).unwrap())
                .unwrap();
        assert!(list.is_empty());
        assert_eq!(
            handler
                .query(
                    "briefing",
                    serde_json::json!({"briefing_id": "B1"})
                        .as_object()
                        .unwrap(),
                    &peer()
                )
                .unwrap_err()
                .code,
            ErrorCode::NotFound
        );
        let mark = request(
            ActionKind::BriefingMarkRead,
            ActionParams::BriefingMarkRead {
                briefing_id: "B1".into(),
            },
        );
        let resp = answer(&mut conn, desk.board(), &mark, 0, 101.0).unwrap();
        assert_eq!(resp.status, ActionStatus::Rejected);
        assert_eq!(resp.error.unwrap().code, "refused");
    }

    #[test]
    fn malformed_json_in_one_briefing_row_is_isolated_without_breaking_publish_or_other_rows() {
        let f = Fixture::new();
        let (handler, desk) = f.pair();
        let mut conn = f.conn();
        seed_goal(&mut conn, "G1", 100.0);
        let b1 = sample_briefing(
            "B1",
            orch_contract::BriefingScope::GoalDone,
            Some("G1"),
            100.0,
            200.0,
        );
        let b2 = sample_briefing("B2", orch_contract::BriefingScope::Away, None, 100.0, 210.0);
        orch_store::write(&mut conn, |tx| {
            orch_store::v4::insert_briefing(
                tx,
                &orch_store::v4::BriefingRow {
                    id: "B1".into(),
                    scope: "goal_done".into(),
                    goal_id: Some("G1".into()),
                    period_from: 100.0,
                    period_to: 200.0,
                    payload: serde_json::to_value(&b1).unwrap(),
                    read_at: None,
                    created_at: 200.0,
                },
            )?;
            orch_store::v4::insert_briefing(
                tx,
                &orch_store::v4::BriefingRow {
                    id: "B2".into(),
                    scope: "away".into(),
                    goal_id: None,
                    period_from: 100.0,
                    period_to: 210.0,
                    payload: serde_json::to_value(&b2).unwrap(),
                    read_at: None,
                    created_at: 210.0,
                },
            )?;
            // Corrupt only B2's payload_json with invalid JSON syntax.
            tx.execute(
                "UPDATE briefings SET payload_json = '{' WHERE id = 'B2'",
                [],
            )?;
            Ok(())
        })
        .unwrap();

        desk.board()
            .publish(&conn, &EngineFacts::new("run-1", 220.0), 220.0)
            .unwrap();

        let snap: orch_contract::Snapshot =
            serde_json::from_value(handler.query("snapshot", &Map::new(), &peer()).unwrap())
                .unwrap();
        assert_eq!(snap.unread_briefings, 1);
        assert_eq!(snap.goals[0].briefing_id.as_deref(), Some("B1"));
        let [banner] = &snap.banners[..] else {
            panic!("{:?}", snap.banners)
        };
        assert_eq!(banner.banner_id, "briefing:B1");

        let got_b1: Briefing = serde_json::from_value(
            handler
                .query(
                    "briefing",
                    serde_json::json!({"briefing_id": "B1"})
                        .as_object()
                        .unwrap(),
                    &peer(),
                )
                .unwrap(),
        )
        .unwrap();
        assert_eq!(got_b1, b1);

        assert_eq!(
            handler
                .query(
                    "briefing",
                    serde_json::json!({"briefing_id": "B2"})
                        .as_object()
                        .unwrap(),
                    &peer()
                )
                .unwrap_err()
                .code,
            ErrorCode::NotFound
        );

        let mut mark_b2 = request(
            ActionKind::BriefingMarkRead,
            ActionParams::BriefingMarkRead {
                briefing_id: "B2".into(),
            },
        );
        mark_b2.request_id = "r-corrupt-json".into();
        let resp = answer(&mut conn, desk.board(), &mark_b2, 0, 221.0).unwrap();
        assert_eq!(resp.status, ActionStatus::Rejected);
        assert_eq!(resp.error.unwrap().code, "not_found");
    }

    #[test]
    fn older_briefing_past_list_cache_limit_keeps_unread_count_goal_link_and_point_lookup() {
        let f = Fixture::new();
        let (handler, desk) = f.pair();
        let mut conn = f.conn();
        seed_goal(&mut conn, "G1", 100.0);

        let b1 = sample_briefing(
            "B1",
            orch_contract::BriefingScope::GoalDone,
            Some("G1"),
            100.0,
            200.0,
        );
        orch_store::write(&mut conn, |tx| {
            orch_store::v4::insert_briefing(
                tx,
                &orch_store::v4::BriefingRow {
                    id: "B1".into(),
                    scope: "goal_done".into(),
                    goal_id: Some("G1".into()),
                    period_from: 100.0,
                    period_to: 200.0,
                    payload: serde_json::to_value(&b1).unwrap(),
                    read_at: None,
                    created_at: 200.0,
                },
            )?;
            for i in 2..=513u64 {
                let id = format!("B{i}");
                let ts = 200.0 + i as f64;
                let item =
                    sample_briefing(&id, orch_contract::BriefingScope::Away, None, 100.0, ts);
                orch_store::v4::insert_briefing(
                    tx,
                    &orch_store::v4::BriefingRow {
                        id,
                        scope: "away".into(),
                        goal_id: None,
                        period_from: 100.0,
                        period_to: ts,
                        payload: serde_json::to_value(&item).unwrap(),
                        read_at: Some(ts + 1.0),
                        created_at: ts,
                    },
                )?;
            }
            Ok(())
        })
        .unwrap();

        desk.board()
            .publish(&conn, &EngineFacts::new("run-1", 1000.0), 1000.0)
            .unwrap();

        // List cache remains bounded at 512 (B513 down to B2).
        let list: Vec<Briefing> = serde_json::from_value(
            handler
                .query(
                    "briefings",
                    serde_json::json!({"limit": 600}).as_object().unwrap(),
                    &peer(),
                )
                .unwrap(),
        )
        .unwrap();
        assert_eq!(list.len(), MAX_CACHED_BRIEFINGS);
        assert_eq!(list.first().unwrap().briefing_id, "B513");
        assert_eq!(list.last().unwrap().briefing_id, "B2");

        // Snapshot still reports unread B1, its fyi row, and G1's goal_done briefing link.
        let snap: orch_contract::Snapshot =
            serde_json::from_value(handler.query("snapshot", &Map::new(), &peer()).unwrap())
                .unwrap();
        assert_eq!(snap.unread_briefings, 1);
        assert_eq!(snap.goals[0].briefing_id.as_deref(), Some("B1"));
        assert_eq!(snap.todo.fyi.len(), 1);
        assert_eq!(snap.todo.fyi[0].item_id, "briefing_unread:B1");

        // Point lookup finds B1 even though it sits outside the 512-row list cache.
        let got_b1: Briefing = serde_json::from_value(
            handler
                .query(
                    "briefing",
                    serde_json::json!({"briefing_id": "B1"})
                        .as_object()
                        .unwrap(),
                    &peer(),
                )
                .unwrap(),
        )
        .unwrap();
        assert_eq!(got_b1, b1);

        // Marking B1 read succeeds and updates the snapshot unread count to 0.
        let mut mark_b1 = request(
            ActionKind::BriefingMarkRead,
            ActionParams::BriefingMarkRead {
                briefing_id: "B1".into(),
            },
        );
        mark_b1.request_id = "r-old-b1".into();
        let resp = answer(&mut conn, desk.board(), &mark_b1, 0, 1001.0).unwrap();
        assert_eq!(resp.status, ActionStatus::Done);
        let snap: orch_contract::Snapshot =
            serde_json::from_value(handler.query("snapshot", &Map::new(), &peer()).unwrap())
                .unwrap();
        assert_eq!(snap.unread_briefings, 0);
        assert!(snap.todo.fyi.is_empty());
        assert_eq!(snap.goals[0].briefing_id.as_deref(), Some("B1"));
    }

    #[test]
    fn away_and_morning_briefings_with_goal_id_are_rejected_even_when_columns_and_payload_match() {
        let f = Fixture::new();
        let (handler, desk) = f.pair();
        let mut conn = f.conn();
        seed_goal(&mut conn, "G1", 100.0);

        let bad_away = sample_briefing(
            "B1",
            orch_contract::BriefingScope::Away,
            Some("G1"),
            100.0,
            200.0,
        );
        let bad_morning = sample_briefing(
            "B2",
            orch_contract::BriefingScope::Morning,
            Some("G1"),
            100.0,
            210.0,
        );
        orch_store::write(&mut conn, |tx| {
            orch_store::v4::insert_briefing(
                tx,
                &orch_store::v4::BriefingRow {
                    id: "B1".into(),
                    scope: "away".into(),
                    goal_id: Some("G1".into()),
                    period_from: 100.0,
                    period_to: 200.0,
                    payload: serde_json::to_value(&bad_away).unwrap(),
                    read_at: None,
                    created_at: 200.0,
                },
            )?;
            orch_store::v4::insert_briefing(
                tx,
                &orch_store::v4::BriefingRow {
                    id: "B2".into(),
                    scope: "morning".into(),
                    goal_id: Some("G1".into()),
                    period_from: 100.0,
                    period_to: 210.0,
                    payload: serde_json::to_value(&bad_morning).unwrap(),
                    read_at: None,
                    created_at: 210.0,
                },
            )?;
            Ok(())
        })
        .unwrap();

        desk.board()
            .publish(&conn, &EngineFacts::new("run-1", 220.0), 220.0)
            .unwrap();

        let snap: orch_contract::Snapshot =
            serde_json::from_value(handler.query("snapshot", &Map::new(), &peer()).unwrap())
                .unwrap();
        assert_eq!(snap.unread_briefings, 0);
        assert!(snap.banners.is_empty());
        assert!(snap.todo.fyi.is_empty());
        assert_eq!(snap.goals[0].briefing_id, None);

        let list: Vec<Briefing> =
            serde_json::from_value(handler.query("briefings", &Map::new(), &peer()).unwrap())
                .unwrap();
        assert!(list.is_empty());

        for id in ["B1", "B2"] {
            assert_eq!(
                handler
                    .query(
                        "briefing",
                        serde_json::json!({"briefing_id": id}).as_object().unwrap(),
                        &peer()
                    )
                    .unwrap_err()
                    .code,
                ErrorCode::NotFound
            );
            let mut mark = request(
                ActionKind::BriefingMarkRead,
                ActionParams::BriefingMarkRead {
                    briefing_id: id.into(),
                },
            );
            mark.request_id = format!("r-bad-{id}");
            let resp = answer(&mut conn, desk.board(), &mark, 0, 221.0).unwrap();
            assert_eq!(resp.status, ActionStatus::Rejected);
            assert_eq!(resp.error.unwrap().code, "not_found");
        }
    }

    #[test]
    fn the_event_log_is_read_back_a_page_at_a_time() {
        use crate::events::{Level, emit};
        use orch_store::work;

        let f = Fixture::new();
        let (handler, desk) = f.pair();
        let mut conn = f.conn();
        for goal in ["G1", "G2"] {
            seed_goal(&mut conn, goal, 100.0);
        }
        let spec = serde_json::json!({});
        orch_store::write(&mut conn, |tx| {
            work::insert_lineage(tx, "L1", "R1", &[], &[], 100.0)?;
            let card = work::NewCard {
                id: "C00001",
                goal_id: "G1",
                repo_id: "R1",
                lineage_id: "L1",
                slug: "a",
                kind: "chore",
                spec: &spec,
                depends_on: &[],
                state: "ready",
                acceptance_ref: None,
                acceptance_hashes: &[],
                hold_reason: None,
                hold_kind: None,
                created_at: None,
            };
            work::insert_cards(tx, &[card], 100.0)?;
            tx.execute("DELETE FROM events", [])?;
            for (kind, level, subjects, payload) in [
                ("goal_state", Level::Info, vec![("goal", "G1")], serde_json::json!({"state": "active"})),
                ("goal_state", Level::Info, vec![("goal", "G2")], serde_json::json!({"state": "active"})),
                (
                    "held",
                    Level::High,
                    vec![("card", "C00001")],
                    serde_json::json!({"kind": "infra", "reason": format!("a\nb {}", "x".repeat(400))}),
                ),
                (
                    "offering_disabled",
                    Level::Warn,
                    vec![("offering", "claude-build")],
                    serde_json::json!({"reason": "policy_block", "note": null}),
                ),
            ] {
                let subjects = subjects
                    .into_iter()
                    .map(|(k, v)| (k.to_owned(), v.to_owned()))
                    .collect();
                emit(tx, kind, level, &subjects, payload.as_object().unwrap(), 101.0).unwrap();
            }
            Ok(())
        })
        .unwrap();
        desk.board()
            .publish(&conn, &EngineFacts::new("run-1", 102.0), 102.0)
            .unwrap();
        let ask = |args: Value| handler.query("events", args.as_object().unwrap(), &peer());
        let page =
            |args: Value| -> EventPage { serde_json::from_value(ask(args).unwrap()).unwrap() };
        let kinds =
            |p: &EventPage| -> Vec<String> { p.rows.iter().map(|r| r.kind.clone()).collect() };

        let all = page(serde_json::json!({}));
        assert_eq!((all.rows.len(), all.before), (4, None));
        assert_eq!(all.rows[0].text.text, "state: active");
        assert_eq!(
            all.rows[3].text.text,
            "offering: claude-build, reason: policy_block"
        );
        // The events of a card are its goal's as well.
        let goal = page(serde_json::json!({"goal_id": "G1"}));
        assert_eq!(kinds(&goal), ["goal_state", "held"]);
        let held = &goal.rows[1];
        assert!(
            held.text
                .text
                .starts_with("C00001: kind: infra, reason: a b x")
        );
        assert_eq!(held.text.text.chars().count(), 300);
        assert!(held.text.truncated);
        assert_eq!(
            held.targets,
            [TargetRef::new(Kind::Card, "C00001").unwrap()]
        );
        let warned = serde_json::json!({"level": "warn", "goal_id": "G1", "card_id": "C00001"});
        assert_eq!(kinds(&page(warned)), ["held"]);
        // Back from the newest, page by page.
        let last = page(serde_json::json!({"limit": 3}));
        assert_eq!(last.before, Some(last.rows[0].n));
        let first = page(serde_json::json!({"limit": 3, "before": last.before}));
        assert_eq!((first.rows.len(), first.before), (1, None));
        assert_eq!(first.rows[0], all.rows[0]);
        for bad in [
            serde_json::json!({"limit": 0}),
            serde_json::json!({"limit": 101}),
            serde_json::json!({"level": "loud"}),
            serde_json::json!({"goal_id": "C00001"}),
            serde_json::json!({"since": 1}),
        ] {
            assert_eq!(
                ask(bad.clone()).unwrap_err().code,
                ErrorCode::BadRequest,
                "{bad}"
            );
        }
    }

    #[test]
    fn folder_and_doctor_queries_validate_args_and_isolate_corrupt_doctor_kv() {
        let f = Fixture::new();
        let (handler, desk) = f.pair();

        // Valid queries before first publish return Busy; bad args fail fast with BadRequest.
        assert_eq!(
            handler
                .query(
                    "folder",
                    serde_json::json!({"path": "/tmp"}).as_object().unwrap(),
                    &peer()
                )
                .unwrap_err()
                .code,
            ErrorCode::Busy
        );
        assert_eq!(
            handler
                .query("doctor", &Map::new(), &peer())
                .unwrap_err()
                .code,
            ErrorCode::Busy
        );
        for bad in [
            serde_json::json!({}),
            serde_json::json!({"path": ""}),
            serde_json::json!({"path": "   "}),
            serde_json::json!({"path": "/tmp\0x"}),
            serde_json::json!({"path": 123}),
            serde_json::json!({"path": "/tmp", "extra": true}),
        ] {
            assert_eq!(
                handler
                    .query("folder", bad.as_object().unwrap(), &peer())
                    .unwrap_err()
                    .code,
                ErrorCode::BadRequest,
                "bad folder args: {bad}"
            );
        }
        assert_eq!(
            handler
                .query(
                    "doctor",
                    serde_json::json!({"extra": 1}).as_object().unwrap(),
                    &peer()
                )
                .unwrap_err()
                .code,
            ErrorCode::BadRequest
        );

        let mut conn = f.conn();
        // Malformed JSON syntax in kv doctor:last_report must not break publish or snapshot.
        orch_store::write(&mut conn, |tx| {
            tx.execute(
                "INSERT INTO kv (key, value, updated_at) VALUES (?1, '{', 100.0)",
                [orch_store::v4::KV_DOCTOR_LAST_REPORT],
            )?;
            Ok(())
        })
        .unwrap();
        desk.board()
            .publish(&conn, &EngineFacts::new("run-1", 100.0), 100.0)
            .unwrap();
        assert!(handler.query("snapshot", &Map::new(), &peer()).is_ok());
        assert_eq!(
            handler
                .query("doctor", &Map::new(), &peer())
                .unwrap_err()
                .code,
            ErrorCode::NotFound
        );

        // Contract-invalid DoctorReport (git_ok = true with git_missing finding) is rejected on
        // save AND ignored if manually injected into kv.
        let mut invalid =
            crate::uxview::doctor::doctor_report(crate::uxview::doctor::DoctorInputs {
                at: 100.0,
                clis: Vec::new(),
                docker: orch_contract::DockerDetect {
                    installed: false,
                    running: false,
                    version: None,
                    memory_gib: None,
                },
                git_ok: false,
                loose_secret_accounts: Vec::new(),
                limits: Vec::new(),
                skills: Vec::new(),
                idle_rules: Vec::new(),
            });
        invalid.git_ok = true;
        assert!(crate::uxview::doctor::save_last_report(&mut conn, &invalid, 101.0).is_err());
        orch_store::write(&mut conn, |tx| {
            let val = serde_json::to_value(&invalid).unwrap();
            orch_store::v4::set_doctor_last_report(tx, &val, 101.0)
        })
        .unwrap();
        desk.board()
            .publish(&conn, &EngineFacts::new("run-1", 102.0), 102.0)
            .unwrap();
        assert_eq!(
            handler
                .query("doctor", &Map::new(), &peer())
                .unwrap_err()
                .code,
            ErrorCode::NotFound
        );

        // Valid report fails on non-finite save timestamp, succeeds on finite timestamp.
        invalid.git_ok = false;
        assert!(crate::uxview::doctor::save_last_report(&mut conn, &invalid, f64::NAN).is_err());
        assert!(
            crate::uxview::doctor::save_last_report(&mut conn, &invalid, f64::INFINITY).is_err()
        );
        crate::uxview::doctor::save_last_report(&mut conn, &invalid, 103.0).unwrap();
        desk.board()
            .publish(&conn, &EngineFacts::new("run-1", 104.0), 104.0)
            .unwrap();
        let got: DoctorReport =
            serde_json::from_value(handler.query("doctor", &Map::new(), &peer()).unwrap()).unwrap();
        assert_eq!(got, invalid);

        // Relative path is classified as Refused (matches phase0::folder::inspect).
        let rel: orch_contract::FolderInfo = serde_json::from_value(
            handler
                .query(
                    "folder",
                    serde_json::json!({"path": "relative/path"})
                        .as_object()
                        .unwrap(),
                    &peer(),
                )
                .unwrap(),
        )
        .unwrap();
        assert_eq!(rel.kind, orch_contract::FolderKind::Refused);
    }

    #[test]
    fn schema_3_database_serves_doctor_as_not_found_and_refuses_save() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("v3.db");
        let mut conn = orch_store::open(&db).unwrap();
        orch_store::migrate_to(&mut conn, 3).unwrap();
        let (handler, desk) = Desk::pair(dir.path().join("stop"), || 100.0);
        desk.board()
            .publish(&conn, &EngineFacts::new("run-v3", 100.0), 100.0)
            .unwrap();
        assert_eq!(
            handler
                .query("doctor", &Map::new(), &peer())
                .unwrap_err()
                .code,
            ErrorCode::NotFound
        );
        let report = crate::uxview::doctor::doctor_report(crate::uxview::doctor::DoctorInputs {
            at: 100.0,
            clis: Vec::new(),
            docker: orch_contract::DockerDetect {
                installed: false,
                running: false,
                version: None,
                memory_gib: None,
            },
            git_ok: true,
            loose_secret_accounts: Vec::new(),
            limits: Vec::new(),
            skills: Vec::new(),
            idle_rules: Vec::new(),
        });
        assert!(crate::uxview::doctor::save_last_report(&mut conn, &report, 100.0).is_err());
    }

    #[test]
    fn diff_query_rejects_malformed_ambiguous_and_traversal_arguments() {
        let f = Fixture::new();
        let (handler, desk) = f.pair();
        let conn = f.conn();
        desk.board()
            .publish(&conn, &EngineFacts::new("run-1", 100.0), 100.0)
            .unwrap();

        for bad in [
            serde_json::json!({}),
            serde_json::json!({"goal_id": "G1", "card_id": "C00001"}),
            serde_json::json!({"goal_id": "bad"}),
            serde_json::json!({"goal_id": "G1", "path": "../escape.rs"}),
            serde_json::json!({"goal_id": "G1", "extra": 1}),
            serde_json::json!({"card_id": "C00001", "path": 123}),
        ] {
            let err = handler
                .query("diff", bad.as_object().unwrap(), &peer())
                .unwrap_err();
            assert_eq!(err.code, ErrorCode::BadRequest, "args={bad}");
        }
        let missing = handler
            .query(
                "diff",
                serde_json::json!({"goal_id": "G1"}).as_object().unwrap(),
                &peer(),
            )
            .unwrap_err();
        assert_eq!(missing.code, ErrorCode::NotFound);
    }

    #[test]
    fn a_diagnosis_counts_the_protected_edits_the_check_refused_in_the_change() {
        let f = Fixture::new();
        let (handler, desk) = f.pair();
        let mut conn = f.conn();
        seed_goal(&mut conn, "G1", 90.0);
        let root = f.db.parent().unwrap();
        let git = Git::new(&root.join("gitconfig"), GitOptions::default()).unwrap();
        git.init_canonical(&root.join("demo.git"), "main").unwrap();
        let git = Canonical::new(git, &root.join("demo.git"));
        let commit = |files: &[(&str, &str)]| {
            let dir = tempfile::tempdir().unwrap();
            for (name, text) in files {
                fs::write(dir.path().join(name), text).unwrap();
            }
            let tree = git.collect_tree(dir.path(), &CollectOpts::default());
            git.commit_for_tree(&tree.unwrap(), None).unwrap()
        };
        let hook = "import pytest\n\n\ndef pytest_configure(config):\n    pass\n";
        let settings = "[tool.pytest.ini_options]\naddopts = ";
        let base = commit(&[
            ("conftest.py", hook),
            ("pyproject.toml", &format!("{settings}'-q'\n")),
        ]);
        // One protected file moved away, and the test settings in another file changed.
        let head = commit(&[
            ("helpers.py", hook),
            ("pyproject.toml", &format!("{settings}'-x'\n")),
        ]);
        git.set_ref(&format!("{WIP_PREFIX}A00001"), &head).unwrap();
        orch_store::write(&mut conn, |tx| {
            tx.execute(
                "UPDATE repos SET canonical_path = ?1",
                [root.join("demo.git").to_str().unwrap()],
            )?;
            tx.execute(
                "INSERT INTO lineages (id, repo_id, owns_paths, test_ids, strikes, held, \
                 created_at, updated_at) VALUES ('L1', 'R1', '[]', '[]', 3, 1, 1, 1)",
                [],
            )?;
            tx.execute(
                "INSERT INTO cards (id, goal_id, repo_id, lineage_id, slug, kind, spec, state, \
                 hold_kind, created_at, updated_at) VALUES ('C00001', 'G1', 'R1', 'L1', 'held', \
                 'build', '{}', 'held', 'strikes', 1, 1)",
                [],
            )?;
            tx.execute(
                "INSERT INTO attempts (id, card_id, lineage_id, role, offering_id, host_id, \
                 base_sha, start_tree, started_at, ended_at, outcome) VALUES ('A00001', \
                 'C00001', 'L1', 'build', 'claude.claude_plan.default.high', 'local', ?1, 't', \
                 1, 2, 'succeeded')",
                [&base],
            )?;
            Ok(())
        })
        .unwrap();
        desk.board()
            .publish(&conn, &EngineFacts::new("run-1", 100.0), 100.0)
            .unwrap();

        let args = serde_json::json!({"card_id": "C00001"});
        let answer = handler.query("diagnosis", args.as_object().unwrap(), &peer());
        let report: orch_contract::FailureDiagnosis =
            serde_json::from_value(answer.unwrap()).unwrap();
        let size = report.summary.2;
        assert_eq!(size.key, MessageKey::DiagnosisDiffSize);
        assert_eq!(size.args["files"], Scalar::Int(2));
        assert_eq!(size.args["protected_edits"], Scalar::Int(2));
    }

    /// With the shipped `routes.toml` each kind of card has routes of its own. The diagnosis
    /// offers those alone, in their order, and a route of another role is refused.
    #[test]
    fn a_held_card_is_offered_and_takes_only_the_routes_of_its_own_role() {
        use crate::manager::apply::{applied_config, apply, plan};
        for kind in ["chore", "test", "build"] {
            let f = Fixture::new();
            let (handler, desk) = f.pair();
            let mut conn = f.conn();
            let control = tempfile::tempdir().unwrap();
            std::fs::create_dir(control.path().join("rubrics")).unwrap();
            crate::policy::init::write_templates(control.path()).unwrap();
            // The one name the person has to fill in.
            let aliases = control.path().join("aliases.toml");
            let shipped = std::fs::read_to_string(&aliases).unwrap();
            let filled = shipped.replace("\nmodel = \"\"", "\nmodel = \"agy-model\"");
            std::fs::write(&aliases, filled).unwrap();
            let hash = plan(&conn, control.path()).unwrap().hash;
            apply(&mut conn, control.path(), &hash, 90.0).unwrap();
            seed_goal(&mut conn, "G1", 90.0);
            orch_store::write(&mut conn, |tx| {
                orch_store::work::insert_lineage(tx, "L1", "R1", &[], &[], 90.0)?;
                orch_store::work::insert_cards(
                    tx,
                    &[orch_store::work::NewCard {
                        id: "C00001",
                        goal_id: "G1",
                        repo_id: "R1",
                        lineage_id: "L1",
                        slug: "held",
                        kind,
                        spec: &serde_json::json!({}),
                        depends_on: &[],
                        state: "held",
                        acceptance_ref: None,
                        acceptance_hashes: &[],
                        hold_reason: Some("three strikes"),
                        hold_kind: Some("strikes"),
                        created_at: Some(90.0),
                    }],
                    90.0,
                )
            })
            .unwrap();
            desk.board()
                .publish(&conn, &EngineFacts::new("run-1", 100.0), 100.0)
                .unwrap();
            let config = applied_config(&conn).unwrap();
            let role: Vec<_> = config.role(kind).iter().map(|o| o.id.clone()).collect();
            let offered = || -> Vec<String> {
                let args = serde_json::json!({"card_id": "C00001"});
                let answer = handler
                    .query("diagnosis", args.as_object().unwrap(), &peer())
                    .unwrap();
                let report: orch_contract::FailureDiagnosis =
                    serde_json::from_value(answer).unwrap();
                report.routes.into_iter().map(|r| r.offering_id).collect()
            };
            assert_eq!(offered(), role, "{kind}");

            let pick = |id: &str| {
                request(
                    ActionKind::HoldRetryRoute,
                    ActionParams::HoldRetryRoute {
                        card_id: "C00001".into(),
                        offering_id: id.into(),
                    },
                )
            };
            let board = desk.board();
            let others: Vec<_> = config
                .offerings()
                .into_iter()
                .filter(|o| !role.contains(&o.id))
                .collect();
            assert!(!others.is_empty());
            for other in others {
                let refused = board
                    .hold_preflight_rejection(&conn, &pick(&other.id))
                    .unwrap()
                    .expect("a route of another role");
                assert_eq!(refused.error.unwrap().code, "bad_request");
                assert!(retry_with_route(&mut conn, "C00001", &other.id, 101.0).is_err());
            }
            let card = read::get_card(&conn, "C00001").unwrap().unwrap();
            assert_eq!(card.state, "held");
            let fields = orch_store::v4::get_card_v4_fields(&conn, "C00001").unwrap();
            assert_eq!(fields.unwrap().pinned_offering, None);

            conn.execute(
                "UPDATE offerings SET disabled = 1 WHERE id = ?1",
                [&role[0]],
            )
            .unwrap();
            assert_eq!(offered(), role[1..], "{kind}: one is off");
            assert!(
                board
                    .hold_preflight_rejection(&conn, &pick(&role[1]))
                    .unwrap()
                    .is_none()
            );
            retry_with_route(&mut conn, "C00001", &role[1], 101.0).unwrap();
        }
    }

    #[test]
    fn skills_query_and_actions_validate_args_item_version_and_schema_version() {
        let f = Fixture::new();
        let (handler, desk) = f.pair();

        // Before first publish, skills query returns Busy.
        assert_eq!(
            handler
                .query("skills", &Map::new(), &peer())
                .unwrap_err()
                .code,
            ErrorCode::Busy
        );

        let skills_root = f._dir.path().join("skills");
        let alpha_dir = skills_root.join("alpha");
        std::fs::create_dir_all(&alpha_dir).unwrap();
        std::fs::write(
            alpha_dir.join("SKILL.md"),
            "---\nname: alpha\ndescription: helper\n---\nFollow repo rules.\n",
        )
        .unwrap();

        let mut conn = f.conn();
        let synced = crate::skills::sync_skills(
            &mut conn,
            &[(orch_contract::SkillSource::Claude, skills_root)],
            100.0,
        )
        .unwrap();
        assert_eq!(synced.len(), 1);
        let facts = EngineFacts::new("run-1", 100.0);
        desk.board().publish(&conn, &facts, 100.0).unwrap();

        // Non-empty args are rejected.
        assert_eq!(
            handler
                .query(
                    "skills",
                    serde_json::json!({"extra": 1}).as_object().unwrap(),
                    &peer(),
                )
                .unwrap_err()
                .code,
            ErrorCode::BadRequest
        );

        let got: Vec<PersonalSkill> =
            serde_json::from_value(handler.query("skills", &Map::new(), &peer()).unwrap()).unwrap();
        assert_eq!(got, synced);

        let empty_expect = || orch_contract::Expect {
            snapshot_seq: None,
            item_version: None,
            blueprint: None,
            merge_id: None,
        };

        // Wrong item_id is rejected as bad_request.
        let bad_item = ActionRequest::new(
            "req-bad-item",
            ActionParams::SkillsConfirm {
                skill_ids: vec![synced[0].skill_id.clone()],
                sha256s: vec![synced[0].sha256.clone()],
            },
            Some("skills_confirm:other".into()),
            None,
            empty_expect(),
        );
        let r = desk
            .board()
            .answer(&mut conn, &facts, &bad_item, 0, 101.0)
            .unwrap();
        assert_eq!(r.status, ActionStatus::Rejected);
        assert_eq!(
            r.error.as_ref().map(|e| e.code.as_str()),
            Some("bad_request")
        );

        // Mismatched item_version returns Stale without confirming.
        let stale_ver = ActionRequest::new(
            "req-stale-ver",
            ActionParams::SkillsConfirm {
                skill_ids: vec![synced[0].skill_id.clone()],
                sha256s: vec![synced[0].sha256.clone()],
            },
            Some("skills_confirm:scan".into()),
            None,
            orch_contract::Expect {
                item_version: Some(99),
                ..empty_expect()
            },
        );
        let r = desk
            .board()
            .answer(&mut conn, &facts, &stale_ver, 0, 102.0)
            .unwrap();
        assert_eq!(r.status, ActionStatus::Stale);
        assert!(r.error.is_none());

        // Missing skill_id on SkillSetExcluded returns Rejected(not_found).
        let missing_excl = ActionRequest::new(
            "req-missing-excl",
            ActionParams::SkillSetExcluded {
                skill_id: "K99".into(),
                excluded: true,
            },
            None,
            Some(orch_contract::TargetRef::new(Kind::Skill, "K99").unwrap()),
            empty_expect(),
        );
        let r = desk
            .board()
            .answer(&mut conn, &facts, &missing_excl, 0, 103.0)
            .unwrap();
        assert_eq!(r.status, ActionStatus::Rejected);
        assert_eq!(r.error.as_ref().map(|e| e.code.as_str()), Some("not_found"));

        // Schema 3 DB serves empty catalog and refuses skill actions.
        let dir_v3 = tempfile::tempdir().unwrap();
        let mut conn_v3 = orch_store::open(dir_v3.path().join("v3.db")).unwrap();
        orch_store::migrate_to(&mut conn_v3, 3).unwrap();
        let (h_v3, d_v3) = Desk::pair(dir_v3.path().join("stop"), || 100.0);
        let facts_v3 = EngineFacts::new("run-v3", 100.0);
        d_v3.board().publish(&conn_v3, &facts_v3, 100.0).unwrap();
        let empty: Vec<PersonalSkill> =
            serde_json::from_value(h_v3.query("skills", &Map::new(), &peer()).unwrap()).unwrap();
        assert!(empty.is_empty());
        let refused_act = ActionRequest::new(
            "req-v3-excl",
            ActionParams::SkillSetExcluded {
                skill_id: "K1".into(),
                excluded: true,
            },
            None,
            None,
            empty_expect(),
        );
        let r_v3 = d_v3
            .board()
            .answer(&mut conn_v3, &facts_v3, &refused_act, 0, 101.0)
            .unwrap();
        assert_eq!(r_v3.status, ActionStatus::Rejected);
        assert_eq!(
            r_v3.error.as_ref().map(|e| e.code.as_str()),
            Some("refused")
        );
    }

    /// Writes the read `away` briefing `B{n}`, created at `n`.
    fn insert_briefing(conn: &mut Connection, n: u32) {
        let id = format!("B{n}");
        let b = sample_briefing(&id, orch_contract::BriefingScope::Away, None, 1.0, 2.0);
        orch_store::write(conn, |tx| {
            orch_store::v4::insert_briefing(
                tx,
                &orch_store::v4::BriefingRow {
                    id,
                    scope: "away".into(),
                    goal_id: None,
                    period_from: 1.0,
                    period_to: 2.0,
                    payload: serde_json::to_value(&b).unwrap(),
                    read_at: Some(3.0),
                    created_at: f64::from(n),
                },
            )
        })
        .unwrap();
    }

    /// The ids of the briefings `board` keeps, newest first.
    fn kept_briefings(board: &Board) -> Vec<String> {
        let cache = lock(&board.briefings);
        let recent = &cache.as_ref().expect("published").recent;
        recent.iter().map(|b| b.briefing_id.clone()).collect()
    }

    fn loads() -> usize {
        LOADS.with(std::cell::Cell::get)
    }

    #[test]
    fn a_publish_loads_the_database_again_only_once_it_was_written() {
        let f = Fixture::new();
        let board = Board::new();
        let mut conn = f.conn();
        let facts = EngineFacts::new("run-1", 1_000.0);
        insert_briefing(&mut conn, 1);
        board.publish(&conn, &facts, 1_000.0).unwrap();
        assert_eq!(kept_briefings(&board), ["B1"]);
        let loaded = loads();
        board.publish(&conn, &facts, 1_001.0).unwrap();
        assert_eq!(loads(), loaded, "nothing written: nothing loaded");
        // Written on the manager's own connection: `total_changes` moves.
        insert_briefing(&mut conn, 2);
        board.publish(&conn, &facts, 1_002.0).unwrap();
        assert_eq!(kept_briefings(&board), ["B2", "B1"]);
        // Committed by another connection: `data_version` moves.
        insert_briefing(&mut f.conn(), 3);
        board.publish(&conn, &facts, 1_003.0).unwrap();
        assert_eq!(kept_briefings(&board), ["B3", "B2", "B1"]);
        let loaded = loads();
        board.publish(&conn, &facts, 1_004.0).unwrap();
        assert_eq!(loads(), loaded);
        assert_eq!(kept_briefings(&board), ["B3", "B2", "B1"]);
    }

    #[test]
    fn a_publish_from_another_database_file_loads_that_file() {
        let (one, two) = (Fixture::new(), Fixture::new());
        insert_briefing(&mut two.conn(), 1);
        let board = Board::new();
        let facts = EngineFacts::new("run-1", 1_000.0);
        // New connections to two files can count alike: the file tells them apart.
        board.publish(&one.conn(), &facts, 1_000.0).unwrap();
        assert!(kept_briefings(&board).is_empty());
        board.publish(&two.conn(), &facts, 1_000.0).unwrap();
        assert_eq!(kept_briefings(&board), ["B1"]);
    }

    #[test]
    fn a_folder_config_cannot_make_the_dirty_count_run_a_program() {
        use crate::gitops::lure::{Lure, work_tree};
        for lure in Lure::ALL {
            let l = work_tree(lure);
            l.check_site(
                // The status fails on the missing HEAD commit: an unknown count, said as one.
                || {
                    assert_eq!(
                        count_dirty_files(&l.repo, &FolderGuard::default()),
                        1,
                        "{lure:?}"
                    )
                },
                // The count's git goes through phase0, which hands no `Command` out: this is
                // the same status through the manager's runner, whose environment phase0's
                // starts from, to show a status here reaches the promisor once that is gone.
                || {
                    let args = [
                        "-C",
                        l.repo.to_str().unwrap(),
                        "--no-optional-locks",
                        "status",
                        "--porcelain=v1",
                    ];
                    let argv = l.git.argv(&args, None, None, &[]);
                    let mut cmd = std::process::Command::new(&argv[0]);
                    cmd.args(&argv[1..])
                        .env_clear()
                        .envs(l.git.env(None, &[]))
                        .current_dir("/");
                    cmd
                },
            );
        }
    }

    #[test]
    fn lured_dirty_count_runs_nothing_and_says_one_when_unknown() {
        use crate::manager::landing::lures::{ALL, Folder, Lure};

        let mut wrong = Vec::new();
        for lure in ALL {
            let folder = Folder::new(lure);
            folder.stale();
            // Two new files: a count that knows them says 2, an unknown one 1.
            for name in ["n1.md", "n2.md"] {
                std::fs::write(folder.source.join(name), "n\n").unwrap();
            }
            let count = count_dirty_files(&folder.source, &folder.guard);
            wrong.extend(folder.trespasses("dirty count"));
            let unknown = matches!(
                lure,
                Lure::Clean
                    | Lure::Process
                    | Lure::Smudge
                    | Lure::Include
                    | Lure::LfsSymlink
                    | Lure::PartialClone
                    | Lure::HookBadName
                    | Lure::HookFlood
            );
            if count != if unknown { 1 } else { 2 } {
                wrong.push(format!("{lure:?} dirty count: {count}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
        // A clean work tree gives 1 too: the banner says there are uncommitted files.
        let folder = Folder::new(Lure::Fsmonitor);
        assert_eq!(count_dirty_files(&folder.source, &folder.guard), 1);
        assert_eq!(folder.trespasses("dirty count"), Vec::<String>::new());
    }
}
