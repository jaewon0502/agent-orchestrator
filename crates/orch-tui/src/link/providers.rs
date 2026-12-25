//! Provider actions carry identifiers, never credentials (§23.1–3, §27.5).
use super::{models, validate};
use orch_contract::{
    ActionKind, ActionParams as P, ActionRequest, ActionResponse, ActionResult, ActionSpec,
    ActionStatus, MessageKey, Scalar, Snapshot, TargetRef, ids::Kind,
};

// A versioned login row for one CLI must not block another CLI's onboarding, nor the row for one
// step to unattended mode the other steps.
// Ambiguous rows still require a versioned request.
pub(super) fn covers(spec: &ActionSpec, params: &P) -> bool {
    let (name, value) = match params {
        P::CredConnect { harness } => ("harness", harness.as_str()),
        P::SettingsPromote { step } => ("step", step.as_str()),
        _ => return true,
    };
    let mut selectors = spec.params.iter().filter(|p| p.name == name);
    let Some(p) = selectors.next() else {
        return true;
    };
    selectors.next().is_some()
        || p.r#type != "choice"
        || p.choices.is_empty()
        || validate::offers(p, value)
}

fn selected_harness(s: &Snapshot, r: &ActionRequest, harness: &str) -> bool {
    // A login can also start directly during onboarding. Which CLIs can log in is the
    // engine's decision, so there is no client list of names.
    if !models::identifier(harness) {
        return false;
    }
    match &r.item_id {
        None => r.target.is_none(),
        Some(id) => offered(s, r, id, "harness", harness),
    }
}

/// Whether the row `id` has one such action and leaves `value` as its choice for `name`.
fn offered(s: &Snapshot, r: &ActionRequest, id: &str, name: &str, value: &str) -> bool {
    let Some(item) = validate::item(s, id) else {
        return false;
    };
    let mut specs = item.actions.iter().filter(|a| a.action == Some(r.action));
    let Some(spec) = specs.next() else {
        return false;
    };
    let mut params = spec.params.iter().filter(|p| p.name == name);
    let Some(param) = params.next() else {
        return false;
    };
    specs.next().is_none()
        && params.next().is_none()
        && param.r#type == "choice"
        && param.choices.iter().filter(|c| c.value == value).count() == 1
}

pub(super) fn valid(s: &Snapshot, r: &ActionRequest) -> bool {
    if r.expect.merge_id.is_some() || r.expect.blueprint.is_some() {
        return false;
    }
    let settings = r.item_id.is_none() && r.target.is_none();
    match &r.params {
        P::CredConnect { harness } => selected_harness(s, r, harness),
        // The settings show every step. A row offers the one that it is about (§26.4).
        P::SettingsPromote { step } => match &r.item_id {
            None => settings,
            Some(id) => r.target.is_none() && offered(s, r, id, "step", step.as_str()),
        },
        // The current routes need not contain a disabled offering.
        P::OfferingEnable { offering_id } | P::OfferingDisable { offering_id } => {
            settings && models::identifier(offering_id)
        }
        _ => false,
    }
}

// A changed plan is a refusal, never a new challenge or a successful apply (§27.4).
fn valid_control_apply(response: &ActionResponse) -> bool {
    response.result.is_none()
        && (response.error.is_none()
            || matches!(
                response.status,
                ActionStatus::Rejected | ActionStatus::Stale
            ))
}

// The challenge op was checked against the original request. A confirm carries its result.
pub(super) fn valid_confirmation(op: ActionKind, response: &ActionResponse) -> bool {
    match op {
        ActionKind::SettingsSet
        | ActionKind::SettingsSetList
        | ActionKind::SettingsPin
        | ActionKind::SkillsConfirm
        | ActionKind::SkillSetExcluded => valid_change_reply(response),
        ActionKind::FeedbackSubmit => valid_feedback_reply(response),
        ActionKind::SettingsPromote if response.status == ActionStatus::Done => {
            response.error.is_none()
                && matches!(response.result, Some(ActionResult::PromoteGuide { .. }))
        }
        ActionKind::ControlApply => valid_control_apply(response),
        ActionKind::SettingsPromote
        | ActionKind::OfferingEnable
        | ActionKind::OfferingDisable
        | ActionKind::GoalSetApprovalMode => valid_change_reply(response),
        _ => {
            !matches!(response.result, Some(ActionResult::PromoteGuide { .. }))
                && valid_workflow_reply(op, response)
        }
    }
}

// Never start a command here. The engine supplies a structured login command for safe_suspend.
pub(super) fn valid_response(r: &ActionRequest, response: &ActionResponse) -> bool {
    match &r.params {
        P::SettingsSet { .. }
        | P::SettingsSetList { .. }
        | P::SettingsPin { .. }
        | P::SkillsConfirm { .. }
        | P::SkillSetExcluded { .. } => valid_change_reply(response),
        P::FeedbackSubmit { .. } => valid_feedback_reply(response),
        // The goal and session arrive later as events. Only the new goal can be an effect (§27.5).
        P::Phase0Start { .. } => match (response.status, &response.result) {
            (ActionStatus::Accepted | ActionStatus::Done, Some(ActionResult::Goal { goal_id })) => {
                response.error.is_none()
                    && TargetRef::new(Kind::Goal, goal_id).is_ok_and(|goal| {
                        response.effects.is_empty()
                            || response.effects.as_slice() == std::slice::from_ref(&goal)
                    })
            }
            (ActionStatus::Rejected | ActionStatus::Stale, None) => true,
            _ => false,
        },
        P::CredConnect { harness } => match (response.status, &response.result) {
            (ActionStatus::Done, Some(ActionResult::SuspendCommand { argv, hint })) => {
                response.error.is_none()
                    // The engine may wrap the CLI (env, an orch helper), so the program
                    // need not be named after the harness. argv is passed on unchanged.
                    && argv.first().is_some_and(|exe| !exe.trim().is_empty())
                    && argv.iter().all(|arg| !arg.chars().any(char::is_control))
                    && hint.key == MessageKey::OnboardSuspendLogin
                    && hint.args.len() == 1
                    && matches!(hint.args.get("harness"), Some(Scalar::Str(id)) if id == harness)
                    && hint.text_args.is_empty()
            }
            (ActionStatus::Rejected | ActionStatus::Stale, None) => true,
            _ => false,
        },
        P::ControlApply { .. } => valid_control_apply(response),
        // Validate before a stale reply triggers a refresh or success consumes the row.
        // A rerun delivers its bundle via proof_ready. Only a fix reports violations (§27.5).
        P::ProofRerun { .. } | P::ProofFixCard { .. } => {
            let valid_result = match response.result {
                None => true,
                Some(ActionResult::Violations { .. }) => matches!(r.params, P::ProofFixCard { .. }),
                _ => false,
            };
            valid_result
                && match response.status {
                    ActionStatus::Accepted | ActionStatus::Done => response.error.is_none(),
                    ActionStatus::Rejected | ActionStatus::Stale => true,
                    _ => false,
                }
        }
        // The promotion guide belongs to the later confirm reply. `op_label` is display
        // text, not authority: `send` binds the challenge to the op and requires the
        // separate human-only confirmation.
        P::SettingsPromote { .. }
        | P::OfferingEnable { .. }
        | P::OfferingDisable { .. }
        | P::GoalSetApprovalMode { .. } => valid_change_reply(response),
        // Only a direct login can return a command. Promotion guides are checked above
        // against the operation that opened the modal.
        _ => match response.result {
            Some(ActionResult::SuspendCommand { .. }) => false,
            Some(ActionResult::PromoteGuide { .. }) => matches!(r.params, P::Confirm { .. }),
            _ => valid_workflow_reply(r.action, response),
        },
    }
}

// Apply the same result rules before opening a prompt and after confirming it (§27.5).
// A workspace path is supplied by the engine. Never resolve it on the screen host.
fn valid_workflow_reply(op: ActionKind, response: &ActionResponse) -> bool {
    use ActionKind as A;
    match op {
        A::LaunchNow
        | A::LaunchHold
        | A::LaunchSeedOnly
        | A::UndoGoal
        | A::UndoLastMerge
        | A::HoldRetryHint
        | A::HoldRetryRoute
        | A::HoldSkipCard
        | A::HoldWorkspaceDone => valid_change_reply(response),
        A::BlueprintConfirm | A::HoldEditCard | A::HoldAcceptReplan => {
            valid_change_reply(response)
                || (response.status == ActionStatus::Rejected
                    && matches!(response.result, Some(ActionResult::Violations { .. })))
        }
        A::HoldOpenWorkspace if response.status == ActionStatus::Done => {
            response.error.is_none()
                && matches!(&response.result, Some(ActionResult::WorkspacePath { path, .. })
                    if path.strip_prefix('/').is_some_and(super::valid_relative_path))
        }
        A::HoldOpenWorkspace => valid_change_reply(response),
        _ => true,
    }
}

// Changes without a result payload use the same checks before and after confirmation.
// An error can accompany a refusal or stale state, never a prompt or success.
fn valid_change_reply(response: &ActionResponse) -> bool {
    response.result.is_none()
        && match response.status {
            ActionStatus::Rejected | ActionStatus::Stale => true,
            ActionStatus::NeedsConfirm | ActionStatus::Done | ActionStatus::Accepted => {
                response.error.is_none()
            }
            _ => false,
        }
}

// A prompt or refusal cannot acknowledge feedback (§27.5).
// FeedbackLog checks the required receipt and its id on success.
fn valid_feedback_reply(response: &ActionResponse) -> bool {
    valid_change_reply(response)
        && (response.receipt.is_none()
            || matches!(response.status, ActionStatus::Accepted | ActionStatus::Done))
}
