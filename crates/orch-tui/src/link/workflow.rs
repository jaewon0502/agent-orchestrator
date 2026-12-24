//! Actions on the current goal and its planning session (§24.3, §25).
use super::{EngineLink, LinkError};
use orch_client::EngineClient;
use orch_contract::{
    ActionKind, ActionParams as P, ActionRequest, ActionResponse, ActionSpec, ApprovalMode,
    Blueprint, BlueprintRef, Expect, GoalPhase as Phase, LimitPreset, Phase0Session, Scalar,
    Snapshot, TargetRef, TodoKind,
    ids::{Kind, parse_id},
};

use LinkError::InvalidAction;

impl<C: EngineClient> EngineLink<C> {
    /// Pin Enter to the exact revision the user saw, even if a poll has since replaced it.
    pub fn confirm_blueprint(
        &mut self,
        request_id: String,
        displayed: &BlueprintRef,
    ) -> Result<ActionResponse, LinkError> {
        let params = P::BlueprintConfirm {};
        self.act(&ActionRequest {
            request_id,
            action: params.action(),
            item_id: None,
            target: Some(
                TargetRef::new(Kind::Goal, &displayed.goal_id).map_err(|_| InvalidAction)?,
            ),
            params,
            expect: Expect {
                snapshot_seq: None,
                item_version: None,
                blueprint: Some(displayed.clone()),
                merge_id: None,
            },
        })
    }
}

/// The contract permits an omitted target only when the session is unambiguous. A hold names its
/// goal itself (§27.5).
fn session<'a>(s: &'a Snapshot, r: &ActionRequest, phases: &[Phase]) -> Option<&'a Phase0Session> {
    let named = match &r.params {
        P::BlueprintHold { goal_id } => Some(goal_id),
        _ => None,
    };
    let mut sessions = s.phase0.iter().filter(|p| {
        phases.contains(&p.phase)
            && named.is_none_or(|id| *id == p.goal_id)
            && s.goals
                .iter()
                .any(|g| g.goal_id == p.goal_id && g.phase == p.phase)
            && r.target
                .as_ref()
                .is_none_or(|t| t.kind == Kind::Goal && t.id == p.goal_id)
            && (p.phase != Phase::Blueprint
                || r.expect
                    .blueprint
                    .as_ref()
                    .is_none_or(|b| b.goal_id == p.goal_id))
    });
    let first = sessions.next()?;
    sessions.next().is_none().then_some(first)
}

pub(super) fn matches_revision(bp: &Blueprint, displayed: &BlueprintRef) -> bool {
    bp.goal_id == displayed.goal_id
        && bp.version == displayed.version
        && !bp.hash.trim().is_empty()
        && bp.hash == displayed.hash
}

fn setting(s: &Snapshot, bp: &Blueprint, field: &str, value: &Scalar) -> bool {
    match (field, value) {
        ("landing.target", Scalar::Str(v)) => bp
            .contracts
            .work
            .landing
            .available
            .iter()
            .any(|t| t.as_str() == v),
        ("limits.preset", Scalar::Str(v)) => LimitPreset::ALL.iter().any(|p| p.as_str() == v),
        ("verification.metric_scoring", Scalar::Str(v)) => {
            matches!(v.as_str(), "local" | "docker")
                && s.goals
                    .iter()
                    .any(|g| g.goal_id == bp.goal_id && g.metric_scoring.is_some())
        }
        ("arena", Scalar::Bool(_)) => bp.arena.is_some(),
        (_, Scalar::Bool(_)) => field
            .strip_prefix("guardrails.")
            .and_then(|f| f.strip_suffix(".enabled"))
            .is_some_and(|id| bp.guardrails.iter().any(|g| g.rule_id == id)),
        _ => false,
    }
}

/// The engine could not make the design (§25.2). The session says so itself, or the row that asks
/// the person does, and a design on the page is then one that nobody can approve.
pub(crate) fn design_failed(s: &Snapshot, p: &Phase0Session) -> bool {
    p.phase == Phase::Blueprint
        && (p.failure.is_some()
            || s.todo.decide_now.iter().any(|row| {
                let target = row.target.as_ref();
                row.kind == TodoKind::PlanFailed
                    && target.is_some_and(|t| t.kind == Kind::Goal && t.id == p.goal_id)
            }))
}

fn check_blueprint(s: &Snapshot, p: &Phase0Session, r: &ActionRequest) -> bool {
    let failed = design_failed(s, p);
    let Some(bp) = &p.blueprint else {
        let open = match &r.params {
            P::BlueprintCancel {} => true,
            P::BlueprintRevise { .. } | P::BlueprintExport {} => failed,
            // What the person wrote in the empty form (§27.7).
            P::BlueprintReplace {
                base_version, toml, ..
            } => failed && *base_version == 0 && !toml.trim().is_empty(),
            _ => false,
        };
        return open && r.expect.blueprint.is_none();
    };
    if bp.goal_id != p.goal_id
        || bp.confirmed.is_some()
        || r.expect
            .blueprint
            .as_ref()
            .is_some_and(|b| !matches_revision(bp, b))
    {
        return false;
    }
    match &r.params {
        P::BlueprintConfirm {} => {
            !failed && r.expect.blueprint.is_some() && bp.violations.is_empty()
        }
        // A design that failed is made again without a word too.
        P::BlueprintRevise { text } => failed || !text.trim().is_empty(),
        P::BlueprintReplace {
            base_version, toml, ..
        } => *base_version == bp.version && !toml.trim().is_empty(),
        P::BlueprintSet { field, value } => setting(s, bp, field, value),
        P::BlueprintExport {} | P::BlueprintSetPlaybook { .. } | P::BlueprintCancel {} => true,
        P::BlueprintHold { .. } => p.approval_mode == ApprovalMode::Auto,
        _ => false,
    }
}

pub(super) fn selected<'a>(
    s: &'a Snapshot,
    r: &ActionRequest,
) -> Result<Option<&'a Phase0Session>, LinkError> {
    if let P::BlueprintHold { goal_id } = &r.params {
        // The one action here that names its goal itself (§27.5), so two designs are no doubt.
        let named = TargetRef::new(Kind::Goal, goal_id).map_err(|_| InvalidAction)?;
        if r.target.as_ref().is_some_and(|t| *t != named) {
            return Err(InvalidAction);
        }
        let named = ActionRequest {
            target: Some(named),
            ..r.clone()
        };
        return session(s, &named, &[Phase::Blueprint])
            .map(Some)
            .ok_or(InvalidAction);
    }
    let phases: &[Phase] = match &r.params {
        P::Phase0Cancel {} => &[Phase::Intake, Phase::Questioning],
        P::Phase0QuestionsDone {} | P::Phase0Answer { .. } => &[Phase::Questioning],
        P::BlueprintConfirm {}
        | P::BlueprintRevise { .. }
        | P::BlueprintReplace { .. }
        | P::BlueprintSet { .. }
        | P::BlueprintExport {}
        | P::BlueprintSetPlaybook { .. }
        | P::BlueprintHold { .. }
        | P::BlueprintCancel {} => &[Phase::Blueprint],
        P::PrepareBackToBlueprint {} => &[Phase::PrepFailed, Phase::Planning],
        P::PrepareRetry {} | P::PrepareFixAuto {} | P::PrepareCancel {} => &[Phase::PrepFailed],
        P::LaunchNow {} | P::LaunchHold {} | P::LaunchSeedOnly {} => &[Phase::Launching],
        P::LaunchRevise { .. } | P::LaunchReplaceCards { .. } => {
            &[Phase::Planning, Phase::Launching]
        }
        _ => return Ok(None),
    };
    session(s, r, phases).map(Some).ok_or(InvalidAction)
}

/// The phase of a unique goal that can still change. A supplied revision must match the
/// blueprint of that goal's only session in the same phase.
pub(super) fn current_goal(s: &Snapshot, r: &ActionRequest, id: &str) -> Option<Phase> {
    let mut goals = s.goals.iter().filter(|g| g.goal_id == id);
    let phase = goals.next()?.phase;
    if goals.next().is_some()
        || matches!(
            phase,
            Phase::Cancelled | Phase::Done | Phase::Landed | Phase::SeedOnly
        )
    {
        return None;
    }
    if let Some(revision) = &r.expect.blueprint {
        let mut sessions = s
            .phase0
            .iter()
            .filter(|p| p.goal_id == id && p.phase == phase);
        let bp = sessions.next()?.blueprint.as_ref()?;
        if sessions.next().is_some() || revision.goal_id != id || !matches_revision(bp, revision) {
            return None;
        }
    }
    Some(phase)
}

/// The goal menu can change the approval mode after planning (§24.3).
/// Follow-up starts a new intake from a completed goal's briefing (§25.6).
pub(super) fn valid_goal_action(s: &Snapshot, r: &ActionRequest) -> bool {
    if r.expect.merge_id.is_some() {
        return false;
    }
    match &r.params {
        P::GoalFollowup { goal_id } => {
            let mut goals = s.goals.iter().filter(|g| g.goal_id == *goal_id);
            matches!(
                goals.next().map(|g| g.phase),
                Some(Phase::Briefing | Phase::Landed | Phase::Done)
            ) && goals.next().is_none()
                && r.expect.blueprint.is_none()
        }
        P::GoalSetApprovalMode { goal_id, .. } => current_goal(s, r, goal_id).is_some(),
        _ => false,
    }
}

// Only the engine can offer a recovery action. A todo row alone may be out of date.
fn menu_spec(p: &Phase0Session, action: ActionKind) -> Result<Option<&ActionSpec>, LinkError> {
    if p.phase == Phase::Launching
        && p.failure.is_none()
        && p.plan.as_ref().is_some_and(|plan| {
            plan.violations.is_empty()
                || matches!(
                    action,
                    ActionKind::LaunchRevise | ActionKind::LaunchReplaceCards
                )
        })
    {
        return Ok(None);
    }
    let menu = p.failure.as_ref().ok_or(InvalidAction)?;
    if !matches!(
        (p.phase, menu.menu.as_str()),
        (Phase::PrepFailed, "prepare" | "metric_docker_down") | (Phase::Planning, "plan")
    ) {
        return Err(InvalidAction);
    }
    menu.actions
        .iter()
        .find(|a| a.action == Some(action))
        .map(Some)
        .ok_or(InvalidAction)
}

pub(super) fn check<'a>(
    s: &'a Snapshot,
    r: &ActionRequest,
    session: Option<&'a Phase0Session>,
) -> Result<Option<&'a ActionSpec>, LinkError> {
    if matches!(r.params, P::Phase0Cancel {}) {
        let p = session.ok_or(InvalidAction)?;
        return (parse_id(&p.goal_id, Some(Kind::Goal)).is_ok()
            && r.expect.blueprint.is_none()
            && r.expect.merge_id.is_none())
        .then_some(None)
        .ok_or(InvalidAction);
    }
    let Some(p) = session.filter(|p| p.phase != Phase::Questioning) else {
        return Ok(None);
    };
    if p.phase == Phase::Blueprint {
        return check_blueprint(s, p, r)
            .then_some(None)
            .ok_or(InvalidAction);
    }
    let spec = menu_spec(p, r.action)?;
    match &r.params {
        P::LaunchRevise { text } => {
            let param = spec.and_then(|a| a.params.iter().find(|p| p.name == "text"));
            if (param.map_or(spec.is_none(), |p| p.required) && text.trim().is_empty())
                || param
                    .and_then(|p| p.max_len)
                    .is_some_and(|max| text.chars().count() as i64 > max)
            {
                return Err(InvalidAction);
            }
        }
        P::LaunchReplaceCards { cards_json, .. }
            if !matches!(
                serde_json::from_str(cards_json),
                Ok(serde_json::Value::Array(_))
            ) =>
        {
            return Err(InvalidAction);
        }
        _ => {}
    }
    Ok(spec)
}
