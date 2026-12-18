//! Decisions use the row the person reviewed, including its optimistic version (§27.4–5).
use super::{EngineLink, HillclimbChoice, LessonDecision, LinkError, validate};
use orch_client::EngineClient;
use orch_contract::{
    ActionKind, ActionParams, ActionRequest, ActionResponse, ActionSpec, CardState, Expect,
    GoalPhase, HoldKind, PlaybookKind, Snapshot, TodoItem, TodoKind, Urgency,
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

pub(super) fn hillclimb_goal<'a>(s: &Snapshot, item: &'a TodoItem) -> Option<&'a str> {
    let target = item.target.as_ref()?;
    if item.kind != TodoKind::HillclimbDecision || !actionable(s, item) || target.kind != Kind::Goal
    {
        return None;
    }
    parse_id(&target.id, Some(Kind::Goal)).ok()?;
    let mut goals = s.goals.iter().filter(|g| g.goal_id == target.id);
    let goal = goals.next()?;
    (goals.next().is_none()
        && goal.phase == GoalPhase::Running
        && goal.playbook == PlaybookKind::Hillclimb)
        .then_some(target.id.as_str())
}

pub(super) fn hillclimb_spec<'a>(item: &'a TodoItem, choice: &str) -> Option<&'a ActionSpec> {
    if !matches!(choice, "more" | "finish") {
        return None;
    }
    let mut offer = None;
    for action in item
        .actions
        .iter()
        .filter(|a| a.action == Some(ActionKind::HillclimbDecide))
    {
        let mut pickers = action.params.iter().filter(|p| p.name == "choice");
        let picker = pickers.next()?;
        if picker.r#type != "choice" || pickers.next().is_some() {
            return None;
        }
        for _ in picker
            .choices
            .iter()
            .filter(|option| option.value == choice)
        {
            if offer.replace(action).is_some() {
                return None;
            }
        }
    }
    offer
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

    /// Enter on a reviewed control plan requests its human-only confirmation (§27.4).
    pub fn control_apply(
        &mut self,
        request_id: String,
        displayed: &TodoItem,
    ) -> Result<ActionResponse, LinkError> {
        self.check_displayed(displayed)?;
        let plan = displayed
            .control_apply
            .as_ref()
            .ok_or(LinkError::InvalidAction)?;
        self.act(&request(
            request_id,
            displayed,
            ActionParams::ControlApply {
                plan_hash: plan.plan_hash.clone(),
            },
        ))
    }

    /// Continue the current goal's experiments or take its best result to M3 (§25.4).
    pub fn decide_hillclimb(
        &mut self,
        request_id: String,
        displayed: &TodoItem,
        choice: HillclimbChoice,
    ) -> Result<ActionResponse, LinkError> {
        self.check_displayed(displayed)?;
        let target = displayed.target.as_ref().ok_or(LinkError::InvalidAction)?;
        let choice = match choice {
            HillclimbChoice::More => "more",
            HillclimbChoice::Finish => "finish",
        };
        self.act(&request(
            request_id,
            displayed,
            ActionParams::HillclimbDecide {
                goal_id: target.id.clone(),
                choice: choice.into(),
            },
        ))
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

    /// Send the selected lesson's own action; dismissal records the lesson's signature.
    pub fn decide_lesson(
        &mut self,
        request_id: String,
        displayed: &TodoItem,
        decision: LessonDecision,
    ) -> Result<ActionResponse, LinkError> {
        self.check_displayed(displayed)?;
        let lesson_id = displayed
            .target
            .as_ref()
            .ok_or(LinkError::InvalidAction)?
            .id
            .clone();
        let params = match decision {
            LessonDecision::Accept => ActionParams::LessonAccept { lesson_id },
            LessonDecision::Dismiss => ActionParams::LessonDismiss { lesson_id },
        };
        self.act(&request(request_id, displayed, params))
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
