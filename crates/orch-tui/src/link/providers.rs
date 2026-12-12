//! Provider actions carry identifiers, never credentials (§23.1–3, §27.5).
use super::validate;
use orch_contract::{
    ActionParams as P, ActionRequest, ActionResponse, ActionResult, ActionSpec, ActionStatus,
    MessageKey, Scalar, Snapshot,
};
use std::path::Path;

// A versioned login row for one CLI must not block another CLI's onboarding.
// Ambiguous rows still require a versioned request.
pub(super) fn covers(spec: &ActionSpec, params: &P) -> bool {
    let P::CredConnect { harness } = params else {
        return true;
    };
    let mut selectors = spec.params.iter().filter(|p| p.name == "harness");
    let Some(p) = selectors.next() else {
        return true;
    };
    selectors.next().is_some()
        || p.r#type != "choice"
        || p.choices.is_empty()
        || p.choices.iter().any(|c| &c.value == harness)
}

fn selected_harness(s: &Snapshot, r: &ActionRequest, harness: &str) -> bool {
    // §23.1: gemini is detect-only. A login can also start directly during onboarding.
    if !matches!(harness, "claude" | "agy" | "codex") {
        return false;
    }
    let Some(id) = &r.item_id else {
        return r.target.is_none();
    };
    let Some(item) = validate::item(s, id) else {
        return false;
    };
    let mut specs = item.actions.iter().filter(|a| a.action == Some(r.action));
    let Some(spec) = specs.next() else {
        return false;
    };
    let mut params = spec.params.iter().filter(|p| p.name == "harness");
    let Some(param) = params.next() else {
        return false;
    };
    specs.next().is_none()
        && params.next().is_none()
        && param.r#type == "choice"
        && param.choices.iter().filter(|c| c.value == harness).count() == 1
}

pub(super) fn valid(s: &Snapshot, r: &ActionRequest) -> bool {
    if r.expect.merge_id.is_some() || r.expect.blueprint.is_some() {
        return false;
    }
    let settings = r.item_id.is_none() && r.target.is_none();
    match &r.params {
        P::CredConnect { harness } => selected_harness(s, r, harness),
        P::SettingsPromote { .. } => settings,
        // The current routes need not contain a disabled offering.
        P::OfferingEnable { offering_id } | P::OfferingDisable { offering_id } => {
            settings && !offering_id.trim().is_empty() && !offering_id.chars().any(char::is_control)
        }
        _ => false,
    }
}

// Never start a command here. The engine supplies a structured login command for safe_suspend.
pub(super) fn valid_response(r: &ActionRequest, response: &ActionResponse) -> bool {
    match &r.params {
        P::CredConnect { harness } => match (response.status, &response.result) {
            (ActionStatus::Done, Some(ActionResult::SuspendCommand { argv, hint })) => {
                response.error.is_none()
                    && argv.first().is_some_and(|exe| {
                        Path::new(exe)
                            .file_name()
                            .is_some_and(|name| name == harness.as_str())
                    })
                    && argv.iter().all(|arg| !arg.chars().any(char::is_control))
                    && hint.key == MessageKey::OnboardSuspendLogin
                    && hint.args.len() == 1
                    && matches!(hint.args.get("harness"), Some(Scalar::Str(id)) if id == harness)
                    && hint.text_args.is_empty()
            }
            (ActionStatus::Rejected | ActionStatus::Stale, None) => true,
            _ => false,
        },
        P::SettingsPromote { step } => {
            // The guide belongs to the subsequent confirm reply. The modal names this step.
            response.result.is_none()
                && response.challenge.as_ref().is_none_or(|c| {
                    c.op_label.key.as_str() == format!("onboard.promote_step.{}", step.as_str())
                        && c.op_label.args.is_empty()
                        && c.op_label.text_args.is_empty()
                })
        }
        P::OfferingEnable { .. } | P::OfferingDisable { .. } => response.result.is_none(),
        _ => true,
    }
}
