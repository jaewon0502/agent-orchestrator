//! What the engine keeps between ticks while it works through screens 0 to 3 by itself
//! (DESIGN.md §25.1-§25.4), and the person's requests that start a step again.
//!
//! The record is one `kv` value per goal, so a manager that restarts goes on where it was: how
//! often the running step failed, what the engine refused, and what the person asked for.

use std::collections::BTreeMap;

use orch_contract::{
    ActionKind, ActionSpec, Banner, Blueprint, BlueprintRef, FailureMenu, GoalPhase, MessageKey,
    MessageRef, ParamSpec, Phase0Session, PlainMessageRef, PlanningWait, RouteSkip, Scalar,
};
use orch_store::v4;
use orch_store::write::kv_set;
use orch_store::{Connection, StoreError, Transaction, read};
use serde::{Deserialize, Serialize};

use super::blueprint::{BlueprintError, load_blueprint};
use super::session::{self, SessionError};
use crate::clean::strip_controls;
use crate::manager::finish::said;
use crate::redact::redact;

/// How long screens 1 and 3 count down before the engine goes on (§24.3, §25.4).
pub(crate) const COUNTDOWN_S: f64 = 20.0;
/// Answers of one step the engine refuses before it stops asking (§25.1, §25.2: a second one).
pub(crate) const DRAFT_TRIES: u32 = 2;
/// Longest request a person may write to have a design or a plan made again.
const ASK_MAX: usize = 2_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Step {
    #[default]
    Questions,
    Blueprint,
    Cards,
    /// The cards that repair a failed milestone proof; `ask` names its bundle.
    Fix,
    /// The cards that take in what the person wrote about the running goal; `ask` names the
    /// pieces of feedback.
    Feedback,
}

impl Step {
    /// The stage its calls are timed under.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Questions => "questions",
            Self::Blueprint => "blueprint",
            Self::Cards => "plan",
            Self::Fix => "fix",
            Self::Feedback => "feedback",
        }
    }
}

/// Why no account can make the model call a goal needs next (§25.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RouteGap {
    /// None is connected, or they are out for more than one reason.
    NoRoute,
    LimitExhausted,
    LoginNeeded,
    TurnedOff,
}

impl RouteGap {
    fn reason(self) -> Option<MessageKey> {
        match self {
            Self::NoRoute => None,
            Self::LimitExhausted => Some(MessageKey::RouteSkipLimitExhausted),
            Self::LoginNeeded => Some(MessageKey::RouteSkipLoginNeeded),
            Self::TurnedOff => Some(MessageKey::RouteSkipTurnedOff),
        }
    }
}

/// The step waits for an account.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct RouteWait {
    pub gap: RouteGap,
    /// The offerings of the planning role, and why each is passed over.
    #[serde(default)]
    pub skipped: Vec<(String, RouteGap)>,
    /// When a route comes back by itself; none when a person has to act.
    pub until: Option<f64>,
    pub since: f64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Drive {
    pub step: Step,
    /// Answers of this step the engine refused.
    pub tries: u32,
    /// What it refused in the last one: codes and places, never text of a worker.
    pub problems: Vec<String>,
    /// What the person, or the recovery of a failed preparation, asked to change.
    pub ask: Option<String>,
    /// Set while no route can take the step's next call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<RouteWait>,
    /// No model was asked, because the person's repository could not be read. The engine's
    /// plain design may go on to the preparation, which shows the step that fails (§25.2).
    #[serde(default)]
    pub unread: bool,
    /// No first design could be made: the empty form, version 0, that the person may write
    /// theirs in (§27.7).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub form: Option<Box<Blueprint>>,
}

impl RouteWait {
    /// §27.7 `PlanningWait`. An offering that only rests after a failed call has no reason with
    /// a text of its own, so it is not named.
    pub(crate) fn shown(&self) -> PlanningWait {
        let skip = |(id, gap): &(String, RouteGap)| {
            Some(RouteSkip {
                offering_id: id.clone(),
                reason: MessageRef {
                    key: gap.reason()?,
                    args: BTreeMap::new(),
                    text_args: BTreeMap::new(),
                },
            })
        };
        PlanningWait {
            skipped: self.skipped.iter().filter_map(skip).collect(),
            retry_at: self.until.filter(|_| self.gap == RouteGap::LimitExhausted),
        }
    }
}

impl Drive {
    pub(crate) fn new(step: Step) -> Self {
        Self {
            step,
            ..Self::default()
        }
    }
}

/// Feedback has a record of its own: it comes in while the goal's other step waits.
fn key(goal_id: &str, step: Step) -> String {
    match step {
        Step::Feedback => format!("feedback:drive:{goal_id}"),
        _ => format!("phase0:drive:{goal_id}"),
    }
}

/// The record of `step`. One left by another step, or that cannot be read, counts as none.
pub(crate) fn load(conn: &Connection, goal_id: &str, step: Step) -> Result<Drive, StoreError> {
    Ok(read::kv_get(conn, &key(goal_id, step))?
        .and_then(|v| serde_json::from_value::<Drive>(v).ok())
        .filter(|d| d.step == step)
        .unwrap_or_else(|| Drive::new(step)))
}

pub(crate) fn save(
    tx: &Transaction<'_>,
    goal_id: &str,
    drive: &Drive,
    now: f64,
) -> Result<(), StoreError> {
    let value =
        serde_json::to_value(drive).map_err(|_| StoreError::Invalid("cannot encode the step"))?;
    kv_set(tx, &key(goal_id, drive.step), &value, now)
}

pub(crate) fn clear(tx: &Transaction<'_>, goal_id: &str) -> Result<(), StoreError> {
    remove(tx, &key(goal_id, Step::default()))
}

pub(crate) fn clear_feedback(tx: &Transaction<'_>, goal_id: &str) -> Result<(), StoreError> {
    remove(tx, &key(goal_id, Step::Feedback))
}

fn remove(tx: &Transaction<'_>, key: &str) -> Result<(), StoreError> {
    tx.execute("DELETE FROM kv WHERE key = ?1", [key])?;
    Ok(())
}

/// The person's words, as every other text they give a goal.
fn asked(text: &str) -> Result<Option<String>, SessionError> {
    let text = redact(&strip_controls(text)).trim().to_owned();
    if text.chars().count() > ASK_MAX {
        return Err(SessionError::Invalid("the request is too long"));
    }
    Ok((!text.is_empty()).then_some(text))
}

/// The goal's phase, or an error when it is none of `allowed`.
fn in_phase(tx: &Transaction<'_>, goal_id: &str, allowed: &[&str]) -> Result<(), StoreError> {
    let meta = v4::get_goal_v4_meta(tx, goal_id)?.ok_or_else(|| missing(goal_id))?;
    if !allowed.contains(&meta.phase.as_str()) {
        return Err(StoreError::Invalid("wrong_phase"));
    }
    Ok(())
}

fn missing(goal_id: &str) -> StoreError {
    StoreError::NotFound {
        what: "phase0_session",
        key: goal_id.to_owned(),
    }
}

/// Start, pause (`purpose` without a deadline) or clear the countdown of a goal in `phase`.
pub(crate) fn set_countdown(
    conn: &mut Connection,
    goal_id: &str,
    phase: &str,
    countdown: Option<(&str, Option<f64>)>,
) -> Result<(), SessionError> {
    orch_store::write(conn, |tx| {
        in_phase(tx, goal_id, &[phase])?;
        countdown_in(tx, goal_id, countdown)
    })
    .map_err(session::map_store_err)
}

/// `updated_at` stays as it is: a new time ends the model call that runs for the goal, and no
/// design or plan is made from the countdown.
fn countdown_in(
    tx: &Transaction<'_>,
    goal_id: &str,
    countdown: Option<(&str, Option<f64>)>,
) -> Result<(), StoreError> {
    let mut row = v4::get_phase0_session(tx, goal_id)?.ok_or_else(|| missing(goal_id))?;
    row.countdown_purpose = countdown.map(|(purpose, _)| purpose.to_owned());
    row.countdown_deadline = countdown.and_then(|(_, deadline)| deadline);
    v4::upsert_phase0_session(tx, &row)
}

/// Stop the countdown of every plan that only a person at a screen may see start (§24.3): each
/// one outside Auto. Those plans then wait for `Enter`.
pub(crate) fn stop_unseen_launches(conn: &mut Connection) -> Result<bool, StoreError> {
    const UNSEEN: &str = "countdown_purpose = 'launch' AND countdown_deadline IS NOT NULL \
         AND goal_id IN (SELECT id FROM goals WHERE approval_mode IS NOT 'auto')";
    if orch_store::user_version(conn)? < 4 {
        return Ok(false);
    }
    let find = format!("SELECT EXISTS (SELECT 1 FROM phase0_sessions WHERE {UNSEEN})");
    let any: bool = conn.query_row(&find, [], |r| r.get(0))?;
    if !any {
        return Ok(false);
    }
    orch_store::write(conn, |tx| {
        let stop = format!("UPDATE phase0_sessions SET countdown_deadline = NULL WHERE {UNSEEN}");
        Ok(tx.execute(&stop, [])? > 0)
    })
}

fn revised_key(goal_id: &str) -> String {
    format!("goal:{goal_id}:design_revised")
}

/// The design version a person first asked to have changed. Later versions hold that change.
pub(crate) fn revised_design(conn: &Connection, goal_id: &str) -> Result<Option<i64>, StoreError> {
    Ok(read::kv_get(conn, &revised_key(goal_id))?.and_then(|v| v.as_i64()))
}

/// Remember that a person changed the design from `version` on, once.
pub(crate) fn mark_revised(
    tx: &Transaction<'_>,
    goal_id: &str,
    version: i64,
    now: f64,
) -> Result<(), StoreError> {
    let key = revised_key(goal_id);
    if read::kv_get(tx, &key)?.is_none() {
        kv_set(tx, &key, &version.into(), now)?;
    }
    Ok(())
}

fn unasked_key(goal_id: &str) -> String {
    format!("goal:{goal_id}:no_questions")
}

/// Remember that the model gave no questions that can be used, so orch decides by itself (§25.1).
pub(crate) fn mark_unasked(
    tx: &Transaction<'_>,
    goal_id: &str,
    now: f64,
) -> Result<(), StoreError> {
    kv_set(tx, &unasked_key(goal_id), &true.into(), now)
}

/// The banner that tells the person so, for each of the goals in `sessions` it is true of.
pub(crate) fn unasked_banners(
    conn: &Connection,
    sessions: &[Phase0Session],
) -> Result<Vec<Banner>, StoreError> {
    let mut banners = Vec::new();
    for goal_id in sessions.iter().map(|s| &s.goal_id) {
        if read::kv_get(conn, &unasked_key(goal_id))?.is_some() {
            banners.push(Banner {
                banner_id: format!("no_questions:{goal_id}"),
                kind: "info".to_owned(),
                message: said(
                    MessageKey::Phase0NoQuestions,
                    [("goal_id", Scalar::Str(goal_id.clone()))],
                ),
                expires_at: None,
            });
        }
    }
    Ok(banners)
}

/// Why the goal waits for an account in `phase`, if it does.
pub(crate) fn waiting(
    conn: &Connection,
    goal_id: &str,
    phase: GoalPhase,
) -> Result<Option<RouteWait>, StoreError> {
    let step = match phase {
        GoalPhase::Intake => Step::Questions,
        GoalPhase::Blueprint => Step::Blueprint,
        GoalPhase::Planning => Step::Cards,
        _ => return Ok(None),
    };
    Ok(load(conn, goal_id, step)?.wait)
}

/// Whether the design on the screen is not the one asked for last: the model still makes that
/// one, or gave up on it (§25.2). Nobody confirms it then.
pub(crate) fn design_is_due(conn: &Connection, goal_id: &str) -> Result<bool, StoreError> {
    let drive = load(conn, goal_id, Step::Blueprint)?;
    Ok(drive.ask.is_some() || (drive.tries > 0 && !drive.unread))
}

/// The empty form of a goal whose first design could not be made (§27.7).
pub(crate) fn empty_form(
    conn: &Connection,
    goal_id: &str,
) -> Result<Option<Blueprint>, StoreError> {
    Ok(load(conn, goal_id, Step::Blueprint)?.form.map(|form| *form))
}

/// Whether the model failed to give the design asked for last, so that the one on the screen,
/// if any, is an older one (§25.2).
pub(crate) fn design_failed(drive: &Drive) -> bool {
    drive.step == Step::Blueprint && drive.tries >= DRAFT_TRIES && drive.ask.is_none()
}

fn left_out_key(goal_id: &str) -> String {
    format!("goal:{goal_id}:left_out")
}

/// Remember the files of the person's folder that `git_init` did not commit (§25.1). The design
/// names them.
pub(crate) fn note_left_out(
    tx: &Transaction<'_>,
    goal_id: &str,
    files: &[String],
    now: f64,
) -> Result<(), StoreError> {
    kv_set(tx, &left_out_key(goal_id), &files.into(), now)
}

pub(crate) fn left_out(conn: &Connection, goal_id: &str) -> Result<Vec<String>, StoreError> {
    Ok(read::kv_get(conn, &left_out_key(goal_id))?
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default())
}

/// `blueprint_revise`: have the design made again with `text` (§25.2). The version on the
/// screen stays until the next one is ready. Without a text a failed design is tried again.
///
/// # Errors
/// Returns [`SessionError`] on an empty text for a design that did not fail, another phase, or
/// a blueprint other than `expect`.
pub(crate) fn revise_blueprint(
    conn: &mut Connection,
    goal_id: &str,
    expect: Option<&BlueprintRef>,
    text: &str,
    now: f64,
) -> Result<(), SessionError> {
    let request = asked(text)?;
    if request.is_none() && !design_failed(&load(conn, goal_id, Step::Blueprint)?) {
        return Err(SessionError::Invalid("the request is empty"));
    }
    if let Some(expect) = expect {
        let latest = load_blueprint(conn, goal_id, None).map_err(|e| match e {
            BlueprintError::Invalid(m) => SessionError::Invalid(m),
            BlueprintError::Store(e) => SessionError::Store(e),
        })?;
        if latest.is_none_or(|b| b.version != expect.version || b.hash != expect.hash) {
            return Err(SessionError::WrongPhase);
        }
    }
    orch_store::write(conn, |tx| {
        in_phase(tx, goal_id, &["blueprint"])?;
        // The next version starts a countdown of its own, unless the person stopped this one:
        // then every version waits for them (`blueprint_hold`).
        if v4::get_phase0_session(tx, goal_id)?.is_some_and(|r| r.countdown_deadline.is_some()) {
            countdown_in(tx, goal_id, None)?;
        }
        if request.is_some()
            && let Some(shown) = v4::latest_blueprint(tx, goal_id)?
        {
            mark_revised(tx, goal_id, shown.version, now)?;
        }
        let again = "The last answers could not be read. Write the whole design again.";
        let drive = Drive {
            ask: Some(request.unwrap_or_else(|| again.to_owned())),
            ..Drive::new(Step::Blueprint)
        };
        save(tx, goal_id, &drive, now)
    })
    .map_err(session::map_store_err)
}

/// `prepare_fix_auto`: back to screen 1 with a new version that passes what failed (§25.3).
///
/// # Errors
/// As [`session::prepare_back_to_blueprint`], and outside `prep_failed`.
pub(crate) fn fix_preparation(
    conn: &mut Connection,
    goal_id: &str,
    now: f64,
) -> Result<(), SessionError> {
    let current = session::load_session(conn, goal_id, None)?.ok_or(SessionError::NotFound)?;
    if current.phase != orch_contract::GoalPhase::PrepFailed {
        return Err(SessionError::WrongPhase);
    }
    let step = current
        .prepare
        .iter()
        .flat_map(|p| &p.steps)
        .find(|(_, status)| *status == orch_contract::StepStatus::Failed)
        .map_or("unknown", |(step, _)| step.as_str());
    let drive = Drive {
        ask: Some(format!(
            "Preparing the repository from this design failed at the step \"{step}\". Change the \
             design so that this step passes, and keep everything else."
        )),
        ..Drive::new(Step::Blueprint)
    };
    session::prepare_back_to_blueprint(conn, goal_id, now)?;
    Ok(orch_store::write(conn, |tx| {
        save(tx, goal_id, &drive, now)
    })?)
}

/// `launch_revise`: have the plan made again, with `text` when the person wrote one (§25.4).
///
/// # Errors
/// Returns [`SessionError`] on a text too long or another phase.
pub(crate) fn revise_plan(
    conn: &mut Connection,
    goal_id: &str,
    text: &str,
    now: f64,
) -> Result<(), SessionError> {
    let ask = asked(text)?;
    orch_store::write(conn, |tx| {
        in_phase(tx, goal_id, &["planning", "launching"])?;
        let mut row = v4::get_phase0_session(tx, goal_id)?.ok_or_else(|| missing(goal_id))?;
        row.plan = None;
        row.failure = None;
        // The next plan starts a countdown of its own, unless this one was stopped
        // (`launch_hold`).
        if !session::launch_stopped(&row) {
            row.countdown_purpose = None;
            row.countdown_deadline = None;
        }
        row.updated_at = now;
        v4::upsert_phase0_session(tx, &row)?;
        session::drop_plan_specs(tx, goal_id)?;
        tx.execute(
            "DELETE FROM kv WHERE key = ?1",
            [&session::plan_bp_kv_key(goal_id)],
        )?;
        let drive = Drive {
            ask,
            ..Drive::new(Step::Cards)
        };
        save(tx, goal_id, &drive, now)?;
        v4::set_goal_phase(tx, goal_id, "planning", now).map(|_| ())
    })
    .map_err(session::map_store_err)
}

// ------------------------------------------------------------------------------- the menus

fn item(kind: ActionKind, key: &str, label: MessageKey) -> ActionSpec {
    ActionSpec {
        action: Some(kind),
        query: None,
        copy: None,
        key: key.to_owned(),
        label: PlainMessageRef {
            key: label,
            args: BTreeMap::new(),
        },
        human_only: false,
        needs_confirm: false,
        destructive: false,
        params: Vec::new(),
    }
}

fn text_param(name: &str, required: bool, max_len: Option<i64>) -> ParamSpec {
    ParamSpec {
        name: name.to_owned(),
        r#type: "text".to_owned(),
        required,
        max_len,
        choices: Vec::new(),
    }
}

fn back() -> ActionSpec {
    item(
        ActionKind::PrepareBackToBlueprint,
        "2",
        MessageKey::ActionPrepareBackToBlueprintLabel,
    )
}

/// Screen 1's recovery menu, when there is no design at all (§27.7).
pub(crate) fn design_menu() -> FailureMenu {
    FailureMenu {
        menu: "blueprint".to_owned(),
        actions: design_actions(),
    }
}

/// What a person can do about a design that failed (§25.2): have it made again, write it by
/// hand, or give the goal up.
pub(crate) fn design_actions() -> Vec<ActionSpec> {
    vec![
        ActionSpec {
            params: vec![text_param("text", false, Some(ASK_MAX as i64))],
            ..item(
                ActionKind::BlueprintRevise,
                "1",
                MessageKey::ActionBlueprintReviseLabel,
            )
        },
        item(
            ActionKind::BlueprintExport,
            "2",
            MessageKey::ActionBlueprintExportLabel,
        ),
        ActionSpec {
            needs_confirm: true,
            destructive: true,
            ..item(
                ActionKind::BlueprintCancel,
                "3",
                MessageKey::ActionBlueprintCancelLabel,
            )
        },
    ]
}

/// Screen 2's recovery menu (§25.3).
pub(crate) fn prepare_menu() -> FailureMenu {
    FailureMenu {
        menu: "prepare".to_owned(),
        actions: vec![
            item(
                ActionKind::PrepareFixAuto,
                "1",
                MessageKey::ActionPrepareFixAutoLabel,
            ),
            back(),
            ActionSpec {
                destructive: true,
                ..item(
                    ActionKind::PrepareCancel,
                    "3",
                    MessageKey::ActionPrepareCancelLabel,
                )
            },
        ],
    }
}

/// Screen 3's recovery menu (§25.4).
pub(crate) fn plan_menu() -> FailureMenu {
    FailureMenu {
        menu: "plan".to_owned(),
        actions: vec![
            ActionSpec {
                params: vec![text_param("text", false, Some(ASK_MAX as i64))],
                ..item(
                    ActionKind::LaunchRevise,
                    "1",
                    MessageKey::ActionLaunchReviseLabel,
                )
            },
            back(),
            ActionSpec {
                params: vec![text_param("cards_json", true, None)],
                ..item(
                    ActionKind::LaunchReplaceCards,
                    "3",
                    MessageKey::ActionLaunchReplaceCardsLabel,
                )
            },
        ],
    }
}
