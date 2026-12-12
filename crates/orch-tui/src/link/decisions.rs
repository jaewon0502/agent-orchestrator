//! Decisions use the row the person reviewed, including its optimistic version (§27.4–5).
use super::{EngineLink, LinkError, validate};
use orch_client::EngineClient;
use orch_contract::{
    ActionParams, ActionRequest, ActionResponse, ActionSpec, CardState, Expect, HoldKind, Snapshot,
    TodoItem, TodoKind, Urgency,
    ids::{Kind, parse_id},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackageDecision {
    Approve,
    Reject,
}

/// An approval request and an unknown outcome have disjoint decision sets (§27.5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Se4Decision {
    Approve,
    Reject,
    Done,
    NotDone,
}

/// Separate buttons can share the same action ID but offer different choices.
/// Never borrow another button's confirmation policy.
/// A single action without a picker uses the decision set of its todo kind (§27.5).
pub(super) fn decision_spec<'a>(
    item: &'a TodoItem,
    params: &ActionParams,
    decision: &str,
) -> Option<&'a ActionSpec> {
    let mut matching = item.actions.iter().filter(|a| {
        a.action == Some(params.action())
            && a.params
                .iter()
                .filter(|p| p.name == "decision")
                .all(|p| p.r#type == "choice" && p.choices.iter().any(|c| c.value == decision))
    });
    let spec = matching.next()?;
    matching.next().is_none().then_some(spec)
}

pub(super) fn request(request_id: String, item: &TodoItem, params: ActionParams) -> ActionRequest {
    ActionRequest {
        request_id,
        action: params.action(),
        item_id: Some(item.item_id.clone()),
        target: item.target.clone(),
        params,
        expect: Expect {
            snapshot_seq: None,
            item_version: Some(item.version),
            blueprint: None,
            merge_id: None,
        },
    }
}

pub(super) fn actionable(s: &Snapshot, item: &TodoItem) -> bool {
    item.urgency == Urgency::DecideNow
        && s.todo.decide_now.iter().any(|i| i.item_id == item.item_id)
}

pub(super) fn card_decision(s: &Snapshot, item: &TodoItem, params: &ActionParams) -> bool {
    let Some(target) = &item.target else {
        return false;
    };
    if !actionable(s, item) || target.kind != Kind::Card {
        return false;
    }
    let card = s.cards.iter().find(|c| c.card_id == target.id);
    let held = |kind| {
        card.is_some_and(|c| {
            c.state == CardState::Held && c.hold.as_ref().is_some_and(|h| h.hold_kind == kind)
        })
    };
    match params {
        ActionParams::HoldAcceptReplan { card_id } => {
            item.kind == TodoKind::Unhold
                && card_id == &target.id
                && held(HoldKind::Strikes)
                && item
                    .premise_report
                    .as_ref()
                    .is_some_and(|p| &p.card_id == card_id && p.replan.is_some())
        }
        ActionParams::OneWayApprove { card_id } if item.kind == TodoKind::Unhold => {
            card_id == &target.id && held(HoldKind::OneWay)
        }
        ActionParams::OneWayApprove { card_id } | ActionParams::OneWayHold { card_id } => {
            item.kind == TodoKind::OneWayReview
                && card_id == &target.id
                && card.is_none_or(|c| c.state != CardState::Held)
        }
        _ => false,
    }
}

pub(super) fn pending_package(s: &Snapshot, item: &TodoItem, id: &str) -> bool {
    let Some(package) = &item.package else {
        return false;
    };
    item.kind == TodoKind::PackageRequest
        && actionable(s, item)
        && package.state == "pending"
        && package.decided_by.is_none()
        && package.request_id == id
        && parse_id(id, Some(Kind::PackageRequest)).is_ok()
        && item
            .target
            .as_ref()
            .is_none_or(|t| t.kind == Kind::PackageRequest && t.id == id)
        && parse_id(&package.goal_id, Some(Kind::Goal)).is_ok()
        && parse_id(&package.card_id, Some(Kind::Card)).is_ok()
        && parse_id(&package.attempt_id, Some(Kind::Attempt)).is_ok()
        && s.goals.iter().any(|g| g.goal_id == package.goal_id)
        && s.cards.iter().any(|c| {
            c.card_id == package.card_id
                && c.goal_id == package.goal_id
                && c.state == CardState::WaitingEnv
        })
}

impl<C: EngineClient> EngineLink<C> {
    pub(super) fn check_displayed(&self, displayed: &TodoItem) -> Result<(), LinkError> {
        let s = self.snapshot().ok_or(LinkError::Offline)?;
        if validate::item(s, &displayed.item_id) != Some(displayed) {
            return Err(LinkError::InvalidAction);
        }
        Ok(())
    }

    /// Ask the engine for a challenge. Only a separate confirm call can accept it.
    pub fn decide_se4(
        &mut self,
        request_id: String,
        displayed: &TodoItem,
        decision: Se4Decision,
    ) -> Result<ActionResponse, LinkError> {
        self.check_displayed(displayed)?;
        let decision = match decision {
            Se4Decision::Approve => "approve",
            Se4Decision::Reject => "reject",
            Se4Decision::Done => "done",
            Se4Decision::NotDone => "not_done",
        };
        self.act(&request(
            request_id,
            displayed,
            ActionParams::Se4Decide {
                item_id: displayed.item_id.clone(),
                decision: decision.into(),
            },
        ))
    }

    /// Only an informational row that still offers dismissal may be closed (§27.5).
    pub fn dismiss_fyi(
        &mut self,
        request_id: String,
        displayed: &TodoItem,
    ) -> Result<ActionResponse, LinkError> {
        self.check_displayed(displayed)?;
        self.act(&request(
            request_id,
            displayed,
            ActionParams::TodoDismiss {
                item_id: displayed.item_id.clone(),
            },
        ))
    }

    /// A package decision never installs anything in the client. Its D ID comes from
    /// the structured request, independently of the envelope's request ID.
    pub fn decide_package(
        &mut self,
        request_id: String,
        displayed: &TodoItem,
        decision: PackageDecision,
    ) -> Result<ActionResponse, LinkError> {
        self.check_displayed(displayed)?;
        let package = displayed.package.as_ref().ok_or(LinkError::InvalidAction)?;
        let decision = match decision {
            PackageDecision::Approve => "approve",
            PackageDecision::Reject => "reject",
        };
        self.act(&request(
            request_id,
            displayed,
            ActionParams::PackageDecide {
                request_id: package.request_id.clone(),
                decision: decision.into(),
            },
        ))
    }
}
