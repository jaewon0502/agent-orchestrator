//! '지금 할 일' (DESIGN.md §26.4, §27.4) from schema 1 to 3: a resume row for each stop and for
//! the queue pause, a hold row for each lineage held after three failures and each card held
//! as blocked, and the manager's notices that are to-do kinds.
//!
//! Holds of the other kinds (`card_problem`, `infra`, `overlap`) show on their card row only, but
//! for several cards that the same failure of a tool holds (`covers`): §26.4 gives `unhold` rows
//! to the three-strike, `blocked`, `human_undo` and `one_way` holds, and the last two come with
//! schema 4 (α15).

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use orch_contract::ids::Kind;
use orch_contract::{
    ActionKind, ActionParams, ActionSpec, ChoiceOption, CommandSpec, ConfirmNeed, ConfirmState,
    ControlApplyRef, DisplayText, GoalPhase, GoalRow, Level, MessageKey, MessageRef, OneWayFlag,
    ParamSpec, Phase0Session, PlainMessageRef, PremiseReport, PromoteStep, ProofBundle,
    ProofFailedRef, Scalar, TargetRef, TextOrigin, TodoBoard, TodoItem, TodoKind, Urgency,
};
use orch_store::notices::Notice;
use orch_store::read::{CardRow, StopRow};
use orch_store::{Connection, StoreError};
use sha2::{Digest, Sha256};

use super::{PendingApply, shown};
use crate::manager::draft_pr::{self, Draft};
use crate::manager::oneway::Waiting;
use crate::manager::packages::Shown;
use crate::manager::previews::{self, Preview};
use crate::pasted;
use crate::phase0::{drive, gate};
use crate::skills::PendingSkillsSummary;

pub(super) mod trouble;

/// The versions of the rows a manager run has shown (§27.4 `TodoItem.version`).
///
/// A row gets version 1 the first time its id is seen and one more each time its content
/// differs from what was shown last. A row that leaves the board and comes back goes on
/// from its last version, so within a run a screen never sees a row's version go down (the
/// reducer refuses that, §27.6). A new run starts again at 1 under a new `run_id`, which makes
/// every screen fetch a new snapshot.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TodoVersions {
    seen: HashMap<String, ([u8; 32], i64)>,
}

impl TodoVersions {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn stamp_in_place(&mut self, item: &mut TodoItem) {
        item.version = 0;
        let bytes = serde_json::to_vec(&*item).expect("a built to-do item encodes");
        let digest: [u8; 32] = Sha256::digest(bytes).into();
        let (last, version) = self.seen.entry(item.item_id.clone()).or_insert((digest, 0));
        if *version == 0 || *last != digest {
            *last = digest;
            *version += 1;
        }
        item.version = *version;
    }
}

/// Give every row its version, then leave out the `fyi` rows a person dismissed
/// (`todo_dismiss`, §27.5) at that version or a later one. A row that changes afterwards has
/// a higher version and shows again. A new run counts versions from 1, so there a row
/// dismissed at a higher version stays hidden until its count passes that version.
pub(super) fn stamp_board(
    conn: &Connection,
    board: &mut TodoBoard,
    versions: &mut TodoVersions,
) -> Result<(), StoreError> {
    for item in board.decide_now.iter_mut().chain(&mut board.fyi) {
        versions.stamp_in_place(item);
    }
    let mut kept = Vec::with_capacity(board.fyi.len());
    for item in board.fyi.drain(..) {
        let dismissed = orch_store::v4::todo_dismissed_version(conn, &item.item_id)?;
        if !dismissed.is_some_and(|v| u64::try_from(item.version).is_ok_and(|now| now <= v)) {
            kept.push(item);
        }
    }
    board.fyi = kept;
    Ok(())
}

/// A held card that gets a row, with what its title says.
pub(super) struct HoldRow<'a> {
    pub card: &'a CardRow,
    /// The cards the row stands for, `card` first, when they are held for the same cause.
    pub covers: Vec<String>,
    pub blocked: bool,
    /// The hard-to-undo change that the person put aside.
    pub one_way: Option<Vec<OneWayFlag>>,
    pub strikes: i64,
    pub premise_report: Option<PremiseReport>,
    /// Why the person's own fix was not taken, as a code.
    pub refused: Option<String>,
}

/// An unread completion briefing that gets an `fyi` row (`briefing_unread:<id>`).
pub(super) struct UnreadBriefing<'a> {
    pub briefing_id: &'a str,
    pub goal_id: &'a str,
    pub created_at: f64,
}

/// A finished goal waiting to be landed into the person's repository (`landing_pending:<goal_id>`).
pub(super) struct PendingLanding<'a> {
    pub goal_id: &'a str,
    pub created_at: f64,
    /// Whether a draft PR can be opened, and the code of why not or of what went wrong.
    pub draft_pr: (bool, Option<String>),
}

impl<'a> PendingLanding<'a> {
    pub(super) fn of(conn: &Connection, goal: &'a GoalRow) -> Result<Self, StoreError> {
        Ok(Self {
            goal_id: &goal.goal_id,
            created_at: goal.updated_at,
            draft_pr: draft_pr::offer(conn, &goal.goal_id)?,
        })
    }
}

/// A canonical repository that changed outside orch (§27.3 scope `repo`).
pub(super) struct Repository {
    pub id: String,
    pub since: f64,
    /// How it differs, as the codes of [`crate::gitops::Canonical::integrity_problems`].
    pub changes: Vec<String>,
}

/// What the board is made from.
pub(super) struct Inputs<'a> {
    pub stops: &'a [StopRow],
    /// When the queue was paused, if it is.
    pub paused_since: Option<f64>,
    /// The stop for a canonical repository that changed outside orch.
    pub repository: Option<&'a Repository>,
    pub holds: Vec<HoldRow<'a>>,
    pub notices: &'a [Notice],
    /// The ids of the cards in the snapshot: a row names only those.
    pub cards: &'a BTreeSet<&'a str>,
    pub pending_apply: Option<&'a PendingApply>,
    /// When the manager started without any applied route.
    pub no_route_since: Option<f64>,
    pub unread_briefings: Vec<UnreadBriefing<'a>>,
    pub pending_landings: Vec<PendingLanding<'a>>,
    /// The goals whose draft PR everyone could read, and that waits for the person.
    pub publishing: Vec<(String, Draft)>,
    pub pending_skills: Option<PendingSkillsSummary>,
    pub phase0: Vec<Phase0Row>,
    pub failed_proofs: Vec<ProofBundle>,
    pub previews: Vec<(String, Preview)>,
    /// What keeps work from its routes ([`trouble::rows`]).
    pub trouble: Vec<TodoItem>,
    /// The goals with a card that no other model can judge, and since when one waits.
    pub single_judge: BTreeMap<&'a str, f64>,
    /// Package changes that wait for the person, and those Auto made by its rule.
    pub packages: (Vec<Shown>, Vec<Shown>),
    /// Hard-to-undo changes that wait for the person before their merge.
    pub one_way: Vec<Waiting>,
}

/// The M1 previews of the running goals among `goals` (§25.5).
pub(super) fn m1_previews(
    conn: &Connection,
    goals: &[GoalRow],
) -> Result<Vec<(String, Preview)>, StoreError> {
    if orch_store::user_version(conn)? < 4 {
        return Ok(Vec::new());
    }
    goals
        .iter()
        .filter(|g| g.phase == GoalPhase::Running)
        .filter_map(|g| {
            previews::published(conn, &g.goal_id)
                .map(|p| p.map(|p| (g.goal_id.clone(), p)))
                .transpose()
        })
        .collect()
}

fn m1_preview_row(goal_id: &str, preview: &Preview) -> TodoItem {
    let spec = |key: &str, query: Option<&str>, copy, label| ActionSpec {
        action: None,
        query: query.map(str::to_owned),
        copy,
        key: key.to_owned(),
        label: plain(label),
        human_only: false,
        needs_confirm: false,
        destructive: false,
        params: Vec::new(),
    };
    let mut item = row(
        item_id(TodoKind::M1Preview, goal_id),
        TodoKind::M1Preview,
        Level::Info,
        TargetRef::new(Kind::Goal, goal_id).ok(),
        message(MessageKey::TodoM1PreviewTitle, &[], Vec::new()),
        preview.created_at,
        vec![
            spec("enter", Some("proof"), None, MessageKey::ViewProof),
            spec(
                "c",
                None,
                Some(preview.run.clone()),
                MessageKey::CopyRunCommand,
            ),
            spec("d", Some("diff"), None, MessageKey::ViewDiff),
        ],
    );
    item.urgency = Urgency::Fyi;
    item
}

/// A goal in screens 0 to 3 that a person has to move on.
pub(super) struct Phase0Row {
    kind: TodoKind,
    goal_id: String,
    pub created_at: f64,
    actions: Vec<ActionSpec>,
    /// The next step of the engine waits for an account (§25.1).
    pub no_route: bool,
}

fn open_screen(query: &str, label: MessageKey) -> ActionSpec {
    ActionSpec {
        action: None,
        query: Some(query.to_owned()),
        copy: None,
        key: "enter".to_owned(),
        label: plain(label),
        human_only: false,
        needs_confirm: false,
        destructive: false,
        params: Vec::new(),
    }
}

/// The goals among `sessions` that wait for a person (§26.4): questions to answer, a design to
/// confirm, a plan to start, or a recovery menu to choose from. A goal whose next model call finds
/// no account is one too, though a limit that resets needs nobody.
pub(super) fn phase0_rows(
    conn: &Connection,
    sessions: &[Phase0Session],
    goals: &[GoalRow],
) -> Result<Vec<Phase0Row>, StoreError> {
    let mut rows = Vec::new();
    for s in sessions {
        let menu = || s.failure.as_ref().map(|f| f.actions.clone());
        let step = match s.phase {
            GoalPhase::Intake => Some(drive::Step::Questions),
            GoalPhase::Blueprint => Some(drive::Step::Blueprint),
            GoalPhase::Planning => Some(drive::Step::Cards),
            _ => None,
        };
        let turn = step
            .map(|step| drive::load(conn, &s.goal_id, step))
            .transpose()?
            .unwrap_or_default();
        let (kind, actions) = match s.phase {
            _ if turn.wait.is_some() => (TodoKind::Phase0Waiting, Vec::new()),
            GoalPhase::Questioning => (TodoKind::Phase0Waiting, Vec::new()),
            GoalPhase::Blueprint => {
                let failed = drive::design_failed(&turn);
                // Auto counts down, and a design being made is the engine's turn.
                if (s.blueprint.is_none() && !failed)
                    || s.countdown_deadline.is_some()
                    || turn.ask.is_some()
                {
                    continue;
                }
                if failed {
                    (TodoKind::PlanFailed, drive::design_actions())
                } else {
                    let open = open_screen("blueprint", MessageKey::ViewBlueprint);
                    (TodoKind::Phase0Waiting, vec![open])
                }
            }
            // A plan whose countdown stopped, or that never had one, waits for its start.
            GoalPhase::Launching if s.plan.is_some() && s.countdown_deadline.is_none() => {
                let open = open_screen("plan", MessageKey::ViewPlan);
                (TodoKind::Phase0Waiting, vec![open])
            }
            GoalPhase::PrepFailed => (TodoKind::PrepFailed, menu().unwrap_or_default()),
            GoalPhase::Planning => match menu() {
                Some(actions) => (TodoKind::PlanFailed, actions),
                None => continue,
            },
            _ => continue,
        };
        let Some(goal) = goals.iter().find(|g| g.goal_id == s.goal_id) else {
            continue;
        };
        rows.push(Phase0Row {
            kind,
            goal_id: s.goal_id.clone(),
            created_at: turn.wait.as_ref().map_or(goal.updated_at, |w| w.since),
            actions,
            no_route: turn.wait.is_some(),
        });
    }
    Ok(rows)
}

/// The failed milestone proofs that hold back a running goal among `goals` (§27.4
/// `proof_failed`), one a goal.
pub(super) fn failed_proofs(
    conn: &Connection,
    goals: &[GoalRow],
) -> Result<Vec<ProofBundle>, StoreError> {
    if orch_store::user_version(conn)? < 4 {
        return Ok(Vec::new());
    }
    goals
        .iter()
        .filter(|g| g.phase == GoalPhase::Running)
        .filter_map(|g| gate::failing(conn, &g.goal_id).transpose())
        .collect()
}

fn proof_failed_row(bundle: &ProofBundle) -> TodoItem {
    let required = || bundle.artifacts.iter().filter(|a| a.required);
    let count = |n: usize| Scalar::Int(i64::try_from(n).unwrap_or(i64::MAX));
    let args = [
        (
            "failed",
            count(
                required()
                    .filter(|a| a.status == "fail" && !a.flaky)
                    .count(),
            ),
        ),
        ("flaky", count(required().filter(|a| a.flaky).count())),
        (
            "milestone",
            Scalar::Str(bundle.milestone.as_str().to_owned()),
        ),
        (
            "not_run",
            count(required().filter(|a| a.status == "skipped").count()),
        ),
        ("total", count(bundle.artifacts.len())),
    ];
    let act = |kind, label| action(kind, label, ConfirmNeed::None);
    let rerun = ActionSpec {
        key: "r".to_owned(),
        ..act(ActionKind::ProofRerun, MessageKey::ActionProofRerunLabel)
    };
    let view = ActionSpec {
        action: None,
        query: Some("proof".to_owned()),
        key: "d".to_owned(),
        label: plain(MessageKey::ViewProof),
        ..rerun.clone()
    };
    let fix = act(
        ActionKind::ProofFixCard,
        MessageKey::ActionProofFixCardLabel,
    );
    let mut item = row(
        item_id(TodoKind::ProofFailed, &bundle.goal_id),
        TodoKind::ProofFailed,
        Level::High,
        TargetRef::new(Kind::Goal, &bundle.goal_id).ok(),
        message(MessageKey::TodoProofFailedTitle, &args, Vec::new()),
        bundle.created_at,
        vec![fix, rerun, view],
    );
    item.proof = Some(ProofFailedRef {
        bundle_id: bundle.bundle_id.clone(),
        milestone: bundle.milestone,
    });
    item
}

/// A package change a worker asked for: a question while it waits, news when Auto took it
/// (§25.5).
fn package_row(asked: &Shown, waits: bool) -> TodoItem {
    use orch_contract::PackageChange::{Remove, Upgrade};
    let request = &asked.request;
    let title = match (request.change, waits) {
        (Upgrade, true) => MessageKey::TodoPackageRequestUpgradeTitle,
        (Remove, true) => MessageKey::TodoPackageRequestRemoveTitle,
        (_, true) => MessageKey::TodoPackageRequestTitle,
        (Upgrade, false) => MessageKey::TodoPackageAutoInstalledUpgradeTitle,
        (Remove, false) => MessageKey::TodoPackageAutoInstalledRemoveTitle,
        (_, false) => MessageKey::TodoPackageAutoInstalledTitle,
    };
    let answer = |key: &str, value: &str, label| ActionSpec {
        key: key.to_owned(),
        params: vec![ParamSpec {
            name: "decision".to_owned(),
            r#type: "choice".to_owned(),
            required: true,
            max_len: None,
            choices: vec![ChoiceOption {
                value: value.to_owned(),
                label: plain(label),
            }],
        }],
        ..action(
            ActionKind::PackageDecide,
            MessageKey::ActionPackageDecideLabel,
            ConfirmNeed::None,
        )
    };
    let (kind, level, actions) = if let Some(system) = &request.system {
        let yes = match system.by_hand {
            None => MessageKey::ValuePackageInstall,
            Some(_) => MessageKey::ValuePackageRan,
        };
        let mut actions = vec![
            answer("y", "approve", yes),
            answer("n", "reject", MessageKey::ValuePackageReject),
        ];
        if let (Some(line), Some(_)) = (&system.command, &system.by_hand) {
            // No word of it has a space or a quote.
            let argv = line.split(' ').map(str::to_owned).collect();
            actions.push(ActionSpec {
                key: "c".to_owned(),
                ..copy_command(argv, ".")
            });
        }
        (TodoKind::PackageRequest, Level::Warn, actions)
    } else if waits {
        let actions = vec![
            answer("enter", "approve", MessageKey::ValuePackageApprove),
            answer("x", "reject", MessageKey::ValuePackageReject),
        ];
        (TodoKind::PackageRequest, Level::Warn, actions)
    } else {
        let dismiss = action(
            ActionKind::TodoDismiss,
            MessageKey::ActionTodoDismissLabel,
            ConfirmNeed::None,
        );
        let actions = vec![ActionSpec {
            key: "x".to_owned(),
            ..dismiss
        }];
        (TodoKind::PackageAutoInstalled, Level::Info, actions)
    };
    let mut item = row(
        item_id(kind, &request.request_id),
        kind,
        level,
        TargetRef::new(Kind::PackageRequest, &request.request_id).ok(),
        message(
            title,
            &[("card_id", Scalar::Str(request.card_id.clone()))],
            vec![(
                "package",
                DisplayText::new(asked.spec.clone(), TextOrigin::Worker),
            )],
        ),
        asked.at,
        actions,
    );
    if !waits {
        item.urgency = Urgency::Fyi;
    }
    item.package = Some(request.clone());
    item
}

fn phase0_row(waiting: &Phase0Row) -> TodoItem {
    let (level, title) = match waiting.kind {
        // Why each account is passed over is in the session (§27.7 `PlanningWait`).
        _ if waiting.no_route => (Level::High, MessageKey::TodoPhase0WaitingNoRouteTitle),
        TodoKind::PrepFailed => (Level::High, MessageKey::TodoPrepFailedTitle),
        TodoKind::PlanFailed => (Level::High, MessageKey::TodoPlanFailedTitle),
        _ => (Level::Info, MessageKey::TodoPhase0WaitingTitle),
    };
    row(
        item_id(waiting.kind, &waiting.goal_id),
        waiting.kind,
        level,
        TargetRef::new(Kind::Goal, &waiting.goal_id).ok(),
        message(title, &[], Vec::new()),
        waiting.created_at,
        waiting.actions.clone(),
    )
}

pub(super) fn board(inputs: &Inputs<'_>) -> TodoBoard {
    let mut rows: BTreeMap<String, TodoItem> = BTreeMap::new();
    let mut add = |item: TodoItem| {
        rows.entry(item.item_id.clone()).or_insert(item);
    };
    // A full stop and a pause are one row: `resume` with scope `all` lifts both (v4
    // `todo_items`).
    let full = inputs.stops.iter().find(|s| s.scope == "all");
    if let Some(stop) = full {
        add(resume_row(
            TodoKind::ResumeAll,
            "all",
            None,
            Level::High,
            stop.created_at,
            true,
        ));
    } else if let Some(since) = inputs.paused_since {
        add(resume_row(
            TodoKind::ResumePause,
            "all",
            None,
            Level::Warn,
            since,
            false,
        ));
    }
    if let Some(changed) = inputs.repository {
        add(repository_row(changed));
    }
    for stop in inputs.stops {
        if let (false, Some(target)) = (stop.scope == "all", stop.target.as_deref()) {
            let mut row = resume_row(
                TodoKind::ResumeScope,
                &stop.scope,
                Some(target),
                Level::Warn,
                stop.created_at,
                false,
            );
            // A stopped card the snapshot does not show (merged long ago, or under a goal
            // this program cannot read) is named by `engine.stops` alone.
            if !inputs.cards.contains(target) {
                row.target = None;
            }
            add(row);
        }
    }
    for hold in &inputs.holds {
        add(if hold.covers.is_empty() {
            unhold_row(hold)
        } else {
            group_row(hold)
        });
    }
    let (mut news, mut stopped) = (Vec::new(), BTreeMap::new());
    for notice in inputs.notices {
        match notice_row(notice) {
            Some(item) if item.urgency == Urgency::Fyi => news.push(item),
            Some(item) if item.kind == TodoKind::CliStopped => {
                stopped.insert(item.item_id.clone(), item);
            }
            Some(item) => add(item),
            None => {}
        }
    }
    if let Some(pending) = inputs.pending_apply {
        add(apply_row(pending));
    }
    if let Some(since) = inputs.no_route_since {
        // Connecting is a step of the first-run page (§23.1), not an action of this row.
        add(row(
            item_id(TodoKind::CredentialMissing, "all"),
            TodoKind::CredentialMissing,
            Level::High,
            None,
            message(MessageKey::TodoCredentialMissingTitle, &[], Vec::new()),
            since,
            Vec::new(),
        ));
    }
    for waiting in &inputs.phase0 {
        add(phase0_row(waiting));
    }
    for bundle in &inputs.failed_proofs {
        add(proof_failed_row(bundle));
    }
    for item in &inputs.trouble {
        // The goals whose cards wait for a judge have rows of their own for it.
        let asked = item.kind == TodoKind::NoCrossVerifier && !inputs.single_judge.is_empty();
        if item.urgency == Urgency::DecideNow && !asked {
            let mut item = item.clone();
            // A CLI that stopped is a notice with its version too: one row, whose key turns its
            // routes on again. What the person has to do about it is told before the version.
            if let Some(told) = stopped.remove(&item.item_id) {
                item.detail = item.detail.or(told.detail);
            }
            add(item);
        }
    }
    stopped.into_values().for_each(&mut add);
    for (goal_id, since) in &inputs.single_judge {
        add(single_judge_row(goal_id, *since));
    }
    for asked in &inputs.packages.0 {
        add(package_row(asked, true));
    }
    for waiting in &inputs.one_way {
        add(one_way_row(waiting));
    }
    for (goal_id, draft) in &inputs.publishing {
        add(se4_approval_row(goal_id, draft));
    }
    let mut decide_now: Vec<TodoItem> = rows.into_values().collect();
    // §26.4: the higher level first, then the older.
    decide_now.sort_by(|a, b| {
        Reverse(rank(a.level))
            .cmp(&Reverse(rank(b.level)))
            .then(a.created_at.total_cmp(&b.created_at))
            .then_with(|| a.item_id.cmp(&b.item_id))
    });
    let mut fyi_rows: BTreeMap<String, TodoItem> = BTreeMap::new();
    for landing in &inputs.pending_landings {
        let item = landing_pending_row(landing);
        fyi_rows.entry(item.item_id.clone()).or_insert(item);
    }
    for briefing in &inputs.unread_briefings {
        let item = briefing_unread_row(briefing);
        fyi_rows.entry(item.item_id.clone()).or_insert(item);
    }
    for (goal_id, preview) in &inputs.previews {
        let item = m1_preview_row(goal_id, preview);
        fyi_rows.entry(item.item_id.clone()).or_insert(item);
    }
    for asked in &inputs.packages.1 {
        let item = package_row(asked, false);
        fyi_rows.entry(item.item_id.clone()).or_insert(item);
    }
    if let Some(skills) = inputs.pending_skills {
        let item = skills_confirm_row(skills);
        fyi_rows.entry(item.item_id.clone()).or_insert(item);
    }
    let told = inputs.trouble.iter().cloned();
    for item in news
        .into_iter()
        .chain(told.filter(|i| i.urgency == Urgency::Fyi))
    {
        fyi_rows.entry(item.item_id.clone()).or_insert(item);
    }
    let mut fyi: Vec<TodoItem> = fyi_rows.into_values().collect();
    fyi.sort_by(|a, b| {
        Reverse(rank(a.level))
            .cmp(&Reverse(rank(b.level)))
            .then(a.created_at.total_cmp(&b.created_at))
            .then_with(|| a.item_id.cmp(&b.item_id))
    });
    TodoBoard { decide_now, fyi }
}

fn rank(level: Level) -> u8 {
    match level {
        Level::High => 2,
        Level::Warn => 1,
        _ => 0,
    }
}

/// `"<kind>:<target id>"` (§27.4), with `all` for the rows of the whole engine.
fn item_id(kind: TodoKind, target: &str) -> String {
    format!("{}:{target}", kind.as_str())
}

fn resume_row(
    kind: TodoKind,
    scope: &str,
    target: Option<&str>,
    level: Level,
    created_at: f64,
    lifts_full_stop: bool,
) -> TodoItem {
    let key = match kind {
        TodoKind::ResumeAll => MessageKey::TodoResumeAllTitle,
        TodoKind::ResumePause => MessageKey::TodoResumePauseTitle,
        _ => MessageKey::TodoResumeScopeTitle,
    };
    let params = ActionParams::Resume {
        scope: scope.to_owned(),
        target: target.map(str::to_owned),
    };
    let state = ConfirmState {
        lifts_full_stop,
        ..ConfirmState::default()
    };
    let action = action(
        ActionKind::Resume,
        MessageKey::ActionResumeLabel,
        params.confirm_need(state),
    );
    // Only a card has a `TargetRef` kind; a screen finds an offering or vendor stop in
    // `engine.stops`.
    let target_ref = (scope == "card")
        .then_some(target)
        .flatten()
        .and_then(|id| TargetRef::new(Kind::Card, id).ok());
    row(
        item_id(kind, target.unwrap_or("all")),
        kind,
        level,
        target_ref,
        message(key, &[], Vec::new()),
        created_at,
        vec![action],
    )
}

/// The row of a repository that changed outside orch (§27.4 `repo_changes`). Its detail has the
/// names of what changed, and a repository that cannot be read has nothing else.
fn repository_row(changed: &Repository) -> TodoItem {
    let mut row = resume_row(
        TodoKind::ResumeScope,
        "repo",
        Some(&changed.id),
        Level::High,
        changed.since,
        true,
    );
    row.target = TargetRef::new(Kind::Repo, &changed.id).ok();
    row.title = message(
        MessageKey::TodoResumeScopeRepoChangedTitle,
        &[("repo_id", Scalar::Str(changed.id.clone()))],
        Vec::new(),
    );
    let mut keys = Vec::new();
    for key in changed.changes.iter().filter_map(|c| repo_change(c)) {
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    let lines = keys.into_iter().map(|key| message(key, &[], Vec::new()));
    row.repo_changes = Some(lines.collect());
    row.detail = (!changed.changes.is_empty())
        .then(|| shown(&changed.changes.join("; "), TextOrigin::Worker));
    row
}

/// The line for one code of a change, by the part of the repository it is in. `None` for one
/// that could not be read.
fn repo_change(code: &str) -> Option<MessageKey> {
    Some(match code.split_once(':')?.0 {
        "config" | "config.worktree" => MessageKey::RepoChangeConfig,
        "hooks" => MessageKey::RepoChangeHooks,
        "HEAD" => MessageKey::RepoChangeHead,
        "main" => MessageKey::RepoChangeMain,
        "refs" | "packed-refs" | "info/refs" | "reftable" => MessageKey::RepoChangeRefs,
        "worktrees" | "commondir" => MessageKey::RepoChangeWorktrees,
        "baseline" => MessageKey::RepoChangeNoBaseline,
        part if part.starts_with("objects") => MessageKey::RepoChangeObjects,
        part if part.starts_with("info/") => MessageKey::RepoChangeInfo,
        _ => return None,
    })
}

/// Opens the diagnosis of the row's card.
fn diagnosis(key: &str) -> ActionSpec {
    ActionSpec {
        action: None,
        query: Some("diagnosis".to_owned()),
        copy: None,
        key: key.to_owned(),
        label: plain(MessageKey::ViewDiagnosis),
        human_only: false,
        needs_confirm: false,
        destructive: false,
        params: Vec::new(),
    }
}

/// The cards held for the same cause (§27.4 `covers`): `Enter` tries all of them again.
fn group_row(hold: &HoldRow<'_>) -> TodoItem {
    let count = i64::try_from(hold.covers.len()).unwrap_or(i64::MAX);
    let retry = action(
        ActionKind::HoldRetryGroup,
        MessageKey::ActionHoldRetryGroupLabel,
        ConfirmNeed::HumanOnly,
    );
    let mut item = row(
        item_id(TodoKind::Unhold, &hold.card.id),
        TodoKind::Unhold,
        Level::High,
        TargetRef::new(Kind::Card, &hold.card.id).ok(),
        message(
            MessageKey::TodoUnholdGroupTitle,
            &[("count", Scalar::Int(count))],
            Vec::new(),
        ),
        hold.card.updated_at,
        vec![retry, diagnosis("d")],
    );
    item.covers = Some(hold.covers.clone());
    item
}

fn unhold_row(hold: &HoldRow<'_>) -> TodoItem {
    let card = hold.card;
    let mut args = vec![
        ("card", Scalar::Str(card.id.clone())),
        ("lineage_id", Scalar::Str(card.lineage_id.clone())),
    ];
    let key = if hold.one_way.is_some() {
        MessageKey::TodoUnholdOneWayTitle
    } else if hold.blocked {
        MessageKey::TodoUnholdBlockedTitle
    } else {
        args.push(("strikes", Scalar::Int(hold.strikes)));
        match &hold.premise_report {
            Some(_) => MessageKey::TodoUnholdPremiseTitle,
            None => MessageKey::TodoUnholdTitle,
        }
    };
    let lineage = shown(&card.slug, TextOrigin::Model);
    let mut actions = if hold.one_way.is_some() {
        let params = ActionParams::OneWayApprove {
            card_id: card.id.clone(),
        };
        let state = ConfirmState {
            releases_one_way_hold: true,
            ..ConfirmState::default()
        };
        let approve = action(
            ActionKind::OneWayApprove,
            MessageKey::ActionOneWayApproveLabel,
            params.confirm_need(state),
        );
        // The person who does not want the change as it is has the answers of any hold.
        vec![approve, diagnosis("d")]
    } else {
        vec![diagnosis("enter")]
    };
    if hold
        .premise_report
        .as_ref()
        .is_some_and(|p| p.replan.is_some())
    {
        actions = vec![diagnosis("d")];
        actions.insert(
            0,
            ActionSpec {
                action: Some(ActionKind::HoldAcceptReplan),
                query: None,
                copy: None,
                key: "enter".to_owned(),
                label: plain(MessageKey::ActionHoldAcceptReplanLabel),
                human_only: true,
                needs_confirm: true,
                destructive: false,
                params: Vec::new(),
            },
        );
    }
    let mut item = row(
        item_id(TodoKind::Unhold, &card.id),
        TodoKind::Unhold,
        Level::High,
        TargetRef::new(Kind::Card, &card.id).ok(),
        message(key, &args, vec![("lineage", lineage)]),
        card.updated_at,
        actions,
    );
    item.premise_report = hold.premise_report.clone();
    // What the person decides about does not change with the key they pressed.
    item.one_way = hold.one_way.clone().unwrap_or_default();
    item.detail = hold
        .refused
        .as_ref()
        .map(|why| shown(why, TextOrigin::Engine));
    item
}

/// A hard-to-undo change that passed its gates (§27.4 `one_way_review`).
fn one_way_row(waiting: &Waiting) -> TodoItem {
    let approve = action(
        ActionKind::OneWayApprove,
        MessageKey::ActionOneWayApproveLabel,
        ConfirmNeed::None,
    );
    let hold = ActionSpec {
        key: "x".to_owned(),
        ..action(
            ActionKind::OneWayHold,
            MessageKey::ActionOneWayHoldLabel,
            ConfirmNeed::None,
        )
    };
    let diff = ActionSpec {
        key: "d".to_owned(),
        ..open_screen("diff", MessageKey::ViewDiff)
    };
    let mut item = row(
        item_id(TodoKind::OneWayReview, &waiting.card),
        TodoKind::OneWayReview,
        Level::High,
        TargetRef::new(Kind::Card, &waiting.card).ok(),
        message(
            MessageKey::TodoOneWayReviewTitle,
            &[("card", Scalar::Str(waiting.card.clone()))],
            Vec::new(),
        ),
        waiting.since,
        vec![approve, hold, diff],
    );
    item.one_way = waiting.flags.clone();
    item
}

/// Control files waiting to be applied (§27.4 `control_apply`): the row shows the plan's
/// changes and carries the same plan's hash, which `Enter` sends after the human-only modal
/// (§27.5). A plan that changes again is the same row with its new changes and hash, so its
/// version goes up.
///
/// Files that cannot be applied have no plan to send: the row names each place to mend and goes
/// once the files are right or as they were.
fn apply_row(pending: &PendingApply) -> TodoItem {
    if !pending.refused.is_empty() {
        let problems = Scalar::Int(i64::try_from(pending.refused.len()).unwrap_or(i64::MAX));
        let mut item = row(
            item_id(TodoKind::ControlApply, "all"),
            TodoKind::ControlApply,
            Level::High,
            None,
            message(
                MessageKey::TodoControlApplyRefusedTitle,
                &[("problems", problems)],
                Vec::new(),
            ),
            pending.since,
            Vec::new(),
        );
        let mut violations = pending.refused.clone();
        violations.truncate(TodoItem::VIOLATIONS_MAX);
        item.violations = Some(violations);
        return item;
    }
    let params = ActionParams::ControlApply {
        plan_hash: pending.plan_hash.clone(),
    };
    let action = action(
        ActionKind::ControlApply,
        MessageKey::ActionControlApplyLabel,
        params.confirm_need(ConfirmState::default()),
    );
    let mut item = row(
        item_id(TodoKind::ControlApply, "all"),
        TodoKind::ControlApply,
        Level::High,
        None,
        message(MessageKey::TodoControlApplyTitle, &[], Vec::new()),
        pending.since,
        vec![action],
    );
    // The person wrote these files; what they changed is theirs to review. A screen sends the
    // confirmation only with this text shown (§27.4), and a changed plan always has some.
    item.detail = Some(shown(&pending.diff, TextOrigin::Human));
    item.control_apply = Some(ControlApplyRef {
        plan_hash: pending.plan_hash.clone(),
    });
    item
}

/// A notice whose kind is a to-do kind this version shows. The title of
/// `state_root_instructions` says what to do, and `Enter` (§26.4) copies the command that
/// lists the files it is about.
fn notice_row(n: &Notice) -> Option<TodoItem> {
    let kind: TodoKind = serde_json::from_value(serde_json::Value::String(n.kind.clone())).ok()?;
    let (key, actions) = match kind {
        TodoKind::StateRootInstructions => {
            let files = n.args["files"].as_array().into_iter().flatten();
            let files: Vec<_> = files.filter_map(|f| f.as_str()).collect();
            let list = (!files.is_empty()).then(|| list_files(&files));
            (
                MessageKey::TodoStateRootInstructionsTitle,
                list.into_iter().collect(),
            )
        }
        TodoKind::DaemonMissing => {
            let mut register = action(
                ActionKind::SettingsPromote,
                MessageKey::ActionSettingsPromoteLabel,
                ConfirmNeed::HumanOnly,
            );
            register.params = vec![only_choice(
                "step",
                PromoteStep::Daemon.as_str(),
                plain(MessageKey::OnboardPromoteStepDaemon),
            )];
            (MessageKey::TodoDaemonMissingTitle, vec![register])
        }
        TodoKind::TokenAge => {
            let connect = trouble::connect(n.target_id.as_deref()?);
            (MessageKey::TodoTokenAgeTitle, vec![connect])
        }
        TodoKind::CliFollowed => (
            MessageKey::TodoCliFollowedTitle,
            vec![open_screen("detect", MessageKey::ViewDetect)],
        ),
        TodoKind::CliRefused => (
            MessageKey::TodoCliRefusedTitle,
            vec![open_screen("detect", MessageKey::ViewDetect)],
        ),
        TodoKind::CliStopped => (
            MessageKey::TodoCliStoppedTitle,
            vec![open_screen("detect", MessageKey::ViewDetect)],
        ),
        TodoKind::ModelPlanChanged => (
            MessageKey::TodoModelPlanChangedTitle,
            vec![open_screen("orchestration", MessageKey::ViewOrchestration)],
        ),
        _ => return None,
    };
    let level = serde_json::from_value(serde_json::Value::String(n.level.clone())).ok()?;
    let title = match (kind, n.target_id.as_deref()) {
        (TodoKind::CliRefused, Some(cli)) => {
            trouble::about_cli(MessageKey::TodoCliRefusedCliTitle, cli)
        }
        (TodoKind::CliStopped, Some(cli)) => {
            trouble::about_cli(MessageKey::TodoCliStoppedCliTitle, cli)
        }
        _ => message(key, &[], Vec::new()),
    };
    let mut item = row(
        n.key.clone(),
        kind,
        level,
        None,
        title,
        n.created_at,
        actions,
    );
    let news = matches!(
        kind,
        TodoKind::CliFollowed | TodoKind::CliRefused | TodoKind::ModelPlanChanged
    );
    if news {
        item.urgency = Urgency::Fyi;
    }
    if news || kind == TodoKind::CliStopped {
        // Names, versions and flags, the same in every language.
        item.detail = Some(shown(&n.text_ko, TextOrigin::Engine));
    }
    Some(item)
}

fn list_files(files: &[&str]) -> ActionSpec {
    let argv = ["ls", "-ld"].iter().chain(files);
    copy_command(argv.map(|&arg| arg.to_owned()).collect(), ".")
}

/// `Enter` copies the command that shows the person what the row is about.
fn copy_command(argv: Vec<String>, cwd: &str) -> ActionSpec {
    let mut run = CommandSpec {
        argv,
        cwd: cwd.to_owned(),
        env: Vec::new(),
        timeout_s: 10,
        display: String::new(),
    };
    run.display = pasted::line(&run, None);
    ActionSpec {
        action: None,
        query: None,
        copy: Some(run),
        key: "enter".to_owned(),
        label: plain(MessageKey::CopyRunCommand),
        human_only: false,
        needs_confirm: false,
        destructive: false,
        params: Vec::new(),
    }
}

fn skills_confirm_row(summary: PendingSkillsSummary) -> TodoItem {
    TodoItem {
        item_id: item_id(TodoKind::SkillsConfirm, "scan"),
        version: 0,
        kind: TodoKind::SkillsConfirm,
        urgency: Urgency::Fyi,
        level: Level::Info,
        target: None,
        title: message(
            MessageKey::TodoSkillsConfirmTitle,
            &[
                ("new", Scalar::Int(summary.new_count)),
                ("changed", Scalar::Int(summary.changed_count)),
            ],
            Vec::new(),
        ),
        detail: None,
        created_at: summary.created_at,
        actions: vec![
            ActionSpec {
                action: None,
                query: Some("skills".to_owned()),
                copy: None,
                key: "enter".to_owned(),
                label: plain(MessageKey::ViewSkills),
                human_only: false,
                needs_confirm: false,
                destructive: false,
                params: Vec::new(),
            },
            ActionSpec {
                action: Some(ActionKind::SkillsConfirm),
                query: None,
                copy: None,
                key: "enter".to_owned(),
                label: plain(MessageKey::ActionSkillsConfirmLabel),
                human_only: false,
                needs_confirm: false,
                destructive: false,
                params: Vec::new(),
            },
        ],
        premise_report: None,
        one_way: Vec::new(),
        package: None,
        proof: None,
        control_apply: None,
        covers: None,
        repo_changes: None,
        route_off: None,
        violations: None,
    }
}

/// No other model is left to judge this goal's cards (§8.4): the person may let the one that
/// builds judge them too (§23.1).
fn single_judge_row(goal_id: &str, since: f64) -> TodoItem {
    let accept = ActionSpec {
        key: "a".to_owned(),
        ..action(
            ActionKind::GoalAcceptSingleJudge,
            MessageKey::ActionGoalAcceptSingleJudgeLabel,
            ConfirmNeed::Enter,
        )
    };
    row(
        item_id(TodoKind::NoCrossVerifier, goal_id),
        TodoKind::NoCrossVerifier,
        Level::Warn,
        TargetRef::new(Kind::Goal, goal_id).ok(),
        message(MessageKey::TodoNoCrossVerifierTitle, &[], Vec::new()),
        since,
        vec![accept],
    )
}

/// A push that everyone could read is an external action, which the person approves (§6.1
/// interpretation D). The detail says where it goes.
fn se4_approval_row(goal_id: &str, draft: &Draft) -> TodoItem {
    let answer = |key: &str, value: &str, label, need| ActionSpec {
        key: key.to_owned(),
        params: vec![ParamSpec {
            name: "decision".to_owned(),
            r#type: "choice".to_owned(),
            required: true,
            max_len: None,
            choices: vec![ChoiceOption {
                value: value.to_owned(),
                label: plain(label),
            }],
        }],
        ..action(
            ActionKind::Se4Decide,
            MessageKey::ActionSe4DecideLabel,
            need,
        )
    };
    let mut item = row(
        item_id(TodoKind::Se4Approval, goal_id),
        TodoKind::Se4Approval,
        Level::Warn,
        TargetRef::new(Kind::Goal, goal_id).ok(),
        message(MessageKey::TodoSe4ApprovalTitle, &[], Vec::new()),
        draft.at,
        vec![
            answer(
                "enter",
                "approve",
                MessageKey::ValueLandingDraftPr,
                ConfirmNeed::HumanOnly,
            ),
            answer("x", "reject", MessageKey::ValueOff, ConfirmNeed::Enter),
        ],
    );
    item.detail = Some(shown(&draft.order.place(), TextOrigin::Engine));
    item
}

fn landing_pending_row(landing: &PendingLanding<'_>) -> TodoItem {
    let (offers_draft, note) = &landing.draft_pr;
    let mut choices = vec![ChoiceOption {
        value: "branch".to_owned(),
        label: plain(MessageKey::ValueLandingBranch),
    }];
    if *offers_draft {
        choices.push(ChoiceOption {
            value: "draft_pr".to_owned(),
            label: plain(MessageKey::ValueLandingDraftPr),
        });
    }
    choices.push(ChoiceOption {
        value: "main".to_owned(),
        label: plain(MessageKey::ValueLandingMain),
    });
    let apply = ActionSpec {
        action: Some(ActionKind::LandingApply),
        query: None,
        copy: None,
        key: "enter".to_owned(),
        label: plain(MessageKey::ActionLandingApplyLabel),
        human_only: false,
        needs_confirm: true,
        destructive: false,
        params: vec![ParamSpec {
            name: "target".to_owned(),
            r#type: "choice".to_owned(),
            required: true,
            max_len: None,
            choices,
        }],
    };
    let mut item = row(
        item_id(TodoKind::LandingPending, landing.goal_id),
        TodoKind::LandingPending,
        Level::Info,
        TargetRef::new(Kind::Goal, landing.goal_id).ok(),
        message(MessageKey::TodoLandingPendingTitle, &[], Vec::new()),
        landing.created_at,
        vec![apply],
    );
    item.detail = note.as_ref().map(|n| shown(n, TextOrigin::Engine));
    item.urgency = Urgency::Fyi;
    item
}

fn briefing_unread_row(briefing: &UnreadBriefing<'_>) -> TodoItem {
    let open = ActionSpec {
        action: None,
        query: Some("briefing".to_owned()),
        copy: None,
        key: "enter".to_owned(),
        label: plain(MessageKey::ViewBriefing),
        human_only: false,
        needs_confirm: false,
        destructive: false,
        params: Vec::new(),
    };
    let mut item = row(
        item_id(TodoKind::BriefingUnread, briefing.briefing_id),
        TodoKind::BriefingUnread,
        Level::Info,
        TargetRef::new(Kind::Briefing, briefing.briefing_id).ok(),
        message(
            MessageKey::TodoBriefingUnreadTitle,
            &[("goal_id", Scalar::Str(briefing.goal_id.to_owned()))],
            Vec::new(),
        ),
        briefing.created_at,
        vec![open],
    );
    item.urgency = Urgency::Fyi;
    item
}

fn row(
    item_id: String,
    kind: TodoKind,
    level: Level,
    target: Option<TargetRef>,
    title: MessageRef,
    created_at: f64,
    actions: Vec<ActionSpec>,
) -> TodoItem {
    TodoItem {
        item_id,
        version: 0,
        kind,
        urgency: Urgency::DecideNow,
        level,
        target,
        title,
        detail: None,
        created_at,
        actions,
        premise_report: None,
        one_way: Vec::new(),
        package: None,
        proof: None,
        control_apply: None,
        covers: None,
        repo_changes: None,
        route_off: None,
        violations: None,
    }
}

/// The `Enter` key for `kind`, with the modal its confirmation needs (§27.5 '사람 확인').
fn action(kind: ActionKind, label: MessageKey, need: ConfirmNeed) -> ActionSpec {
    ActionSpec {
        action: Some(kind),
        query: None,
        copy: None,
        key: "enter".to_owned(),
        label: plain(label),
        human_only: need == ConfirmNeed::HumanOnly,
        needs_confirm: need != ConfirmNeed::None,
        destructive: false,
        params: Vec::new(),
    }
}

/// A parameter the row leaves no choice in.
fn only_choice(name: &str, value: &str, label: PlainMessageRef) -> ParamSpec {
    ParamSpec {
        name: name.to_owned(),
        r#type: "choice".to_owned(),
        required: true,
        max_len: None,
        choices: vec![ChoiceOption {
            value: value.to_owned(),
            label,
        }],
    }
}

fn plain(key: MessageKey) -> PlainMessageRef {
    PlainMessageRef {
        key,
        args: BTreeMap::new(),
    }
}

fn message(
    key: MessageKey,
    args: &[(&str, Scalar)],
    text_args: Vec<(&str, DisplayText)>,
) -> MessageRef {
    MessageRef {
        key,
        args: args
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect(),
        text_args: text_args
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v))
            .collect(),
    }
}
