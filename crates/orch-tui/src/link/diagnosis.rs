//! Read-only diagnosis and explicit recovery actions for one held card (§25.5, §27.10).
use super::{EngineLink, LinkError, decisions, history, validate};
use crate::state::StreamId;
use LinkError::InvalidAction;
use orch_client::EngineClient;
use orch_contract::{
    ActionParams as P, ActionResponse, ActionSpec, CardRow, CardState, FailureDiagnosis, HoldBrief,
    HoldKind, Snapshot, TextOrigin, TodoItem, TodoKind, Urgency,
    ids::{Kind, parse_id},
};
use serde_json::json;

/// A diagnosis belongs to one subscription, todo revision and hold. Only the engine's
/// typed choices are actionable. A suggested hint never becomes an action by itself.
pub struct Diagnosis {
    stream: StreamId,
    item_id: String,
    version: i64,
    card: CardRow,
    report: FailureDiagnosis,
}

impl Diagnosis {
    pub fn report(&self) -> &FailureDiagnosis {
        &self.report
    }
}

pub(super) fn offers_diagnosis(item: &TodoItem) -> bool {
    item.kind == TodoKind::Unhold
        && item.urgency == Urgency::DecideNow
        && item
            .actions
            .iter()
            .any(|a| a.query.as_deref() == Some("diagnosis"))
}

fn held<'s>(s: &'s Snapshot, item: &TodoItem) -> Option<(&'s CardRow, &'s HoldBrief)> {
    let target = item.target.as_ref()?;
    if item.kind != TodoKind::Unhold || !decisions::actionable(s, item) || target.kind != Kind::Card
    {
        return None;
    }
    let card = s
        .cards
        .iter()
        .find(|c| c.card_id == target.id && c.state == CardState::Held)?;
    if !s.goals.iter().any(|g| g.goal_id == card.goal_id) {
        return None;
    }
    let hold = card.hold.as_ref()?;
    (hold.hold_kind != HoldKind::OneWay).then_some((card, hold))
}

// The top-level replan action is advertised by the unhold row itself.
pub(super) fn action_card(params: &P) -> Option<&str> {
    match params {
        P::HoldRetryHint { card_id, .. }
        | P::HoldRetryRoute { card_id, .. }
        | P::HoldEditCard { card_id, .. }
        | P::HoldSkipCard { card_id }
        | P::HoldOpenWorkspace { card_id }
        | P::HoldWorkspaceDone { card_id, .. }
        | P::HoldAskAi { card_id } => Some(card_id),
        _ => None,
    }
}

// A direct row must supply its own route choices. A diagnosis also has a typed routes list.
pub(super) fn valid_action(
    s: &Snapshot,
    item: &TodoItem,
    params: &P,
    spec: &ActionSpec,
    from_report: bool,
) -> bool {
    let Some((card, _)) = held(s, item) else {
        return false;
    };
    if action_card(params) != Some(&card.card_id) {
        return false;
    }
    match params {
        P::HoldRetryRoute { offering_id, .. } => {
            let mut choices = spec
                .params
                .iter()
                .filter(|p| p.name == "offering_id" && p.r#type == "choice")
                .peekable();
            !offering_id.trim().is_empty()
                && (from_report || choices.peek().is_some())
                && choices.all(|p| p.choices.iter().any(|c| c.value == *offering_id))
        }
        P::HoldRetryHint { hint, .. } => !hint.trim().is_empty(),
        P::HoldEditCard { card_json, .. } => {
            serde_json::from_str::<serde_json::Value>(card_json).is_ok_and(|v| v.is_object())
        }
        _ => true,
    }
}

impl<C: EngineClient> EngineLink<C> {
    /// Opening a diagnosis does not release the hold or ask a model for advice.
    pub fn diagnosis(&mut self, displayed: &TodoItem) -> Result<Diagnosis, LinkError> {
        let state = self.state.as_ref().ok_or(LinkError::Offline)?;
        let stream = state.stream_id();
        let s = self.snapshot().ok_or(LinkError::Offline)?;
        if !offers_diagnosis(displayed) || validate::item(s, &displayed.item_id) != Some(displayed)
        {
            return Err(InvalidAction);
        }
        let (card, hold) = held(s, displayed).ok_or(InvalidAction)?;
        let card = card.clone();
        let hold = hold.clone();
        let reply = self.query("diagnosis", &json!({"card_id":card.card_id}))?;
        let Ok(report) = serde_json::from_value::<FailureDiagnosis>(reply) else {
            self.disconnect();
            return Err(LinkError::Protocol);
        };
        if report.card_id != card.card_id
            || report.lineage_id != card.lineage_id
            || !history::valid_diff(&report.diff, None)
            || report
                .judge_notes
                .iter()
                .any(|note| note.origin != TextOrigin::Model)
            || report
                .attempts
                .iter()
                .flat_map(|attempt| &attempt.failed_tests)
                .any(|test| test.origin != TextOrigin::Worker)
            || parse_id(&card.lineage_id, Some(Kind::Lineage)).is_err()
            || report
                .premise_report
                .as_ref()
                .is_some_and(|p| p.card_id != card.card_id)
        {
            self.disconnect();
            return Err(LinkError::Protocol);
        }
        if report.hold_kind != hold.hold_kind || report.strikes != hold.strikes {
            return Err(InvalidAction);
        }
        Ok(Diagnosis {
            stream,
            item_id: displayed.item_id.clone(),
            version: displayed.version,
            card,
            report,
        })
    }

    /// Use the displayed route and menu. A reconnect or a new hold retires the report.
    pub fn act_on_diagnosis(
        &mut self,
        request_id: String,
        displayed: &Diagnosis,
        params: P,
    ) -> Result<ActionResponse, LinkError> {
        let s = self.snapshot().ok_or(LinkError::Offline)?;
        let item = validate::item(s, &displayed.item_id).ok_or(InvalidAction)?;
        let (card, hold) = held(s, item).ok_or(InvalidAction)?;
        let report = displayed.report();
        if !self
            .state
            .as_ref()
            .is_some_and(|s| s.on_stream(&displayed.stream))
            || item.version != displayed.version
            || !offers_diagnosis(item)
            || Some(hold) != displayed.card.hold.as_ref()
            || card.goal_id != displayed.card.goal_id
            || (matches!(params, P::HoldEditCard { .. }) && card != &displayed.card)
            || card.card_id != report.card_id
            || card.lineage_id != report.lineage_id
            || action_card(&params) != Some(&report.card_id)
        {
            return Err(InvalidAction);
        }
        let mut offered = report
            .actions
            .iter()
            .filter(|a| a.action == Some(params.action()));
        let spec = offered.next().ok_or(InvalidAction)?;
        if offered.next().is_some() {
            return Err(InvalidAction);
        }
        if let P::HoldRetryRoute { offering_id, .. } = &params
            && !report
                .routes
                .iter()
                .chain(&report.recommended_route)
                .any(|r| r.offering_id == *offering_id)
        {
            return Err(InvalidAction);
        }
        self.act_from(&decisions::request(request_id, item, params), Some(spec))
    }
}
