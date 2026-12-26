//! Local checks against the last synchronized contract rows (§27.4–5).
//! The engine still validates the request against its own current state.
use super::{LinkError, decisions, diagnosis, id_number, workflow};
use orch_contract::{
    ActionKind, ActionParams as P, ActionRequest, ActionResponse, ActionSpec, ActionStatus,
    AnswerChoice, BlueprintRef, ConfirmChallenge, ConfirmNeed, ConfirmState, GoalPhase,
    LandingTarget, ParamSpec, Snapshot, TargetRef, TodoItem, TodoKind, UxEventBody as Event,
    ids::{Kind, parse_id},
};
use std::collections::BTreeMap;
use std::sync::Arc;

/// Keep only the identity of the proposed change, not user input or model text.
pub(super) struct Pending {
    pub challenge: Arc<ConfirmChallenge>,
    pub feedback_goal: Option<String>,
    item: Option<(String, i64, Option<TargetRef>)>,
    via_diagnosis: bool,
    approval: Option<(String, Option<BlueprintRef>)>,
    session_goal: Option<String>,
    model_card: Option<String>,
    reviewed_goal: Option<String>,
    undo: Option<(TargetRef, String)>,
}

impl Pending {
    pub fn new(
        challenge: ConfirmChallenge,
        request: &ActionRequest,
        s: &Snapshot,
        feedback_goal: Option<&str>,
    ) -> Result<Self, LinkError> {
        Ok(Self {
            challenge: Arc::new(challenge),
            feedback_goal: feedback_goal.map(str::to_owned),
            item: request
                .item_id
                .clone()
                .zip(request.expect.item_version)
                .map(|(id, version)| (id, version, request.target.clone())),
            // A nested action can be absent from its parent row. For a direct action,
            // keep checking the row's own confirmation policy.
            via_diagnosis: diagnosis::action_card(&request.params).is_some()
                && request
                    .item_id
                    .as_ref()
                    .and_then(|id| item(s, id))
                    .is_some_and(|i| !i.actions.iter().any(|a| a.action == Some(request.action))),
            approval: match &request.params {
                P::GoalSetApprovalMode { goal_id, .. } => {
                    Some((goal_id.clone(), request.expect.blueprint.clone()))
                }
                _ => None,
            },
            // A model change can come from a menu with no todo row. Bind its own IDs.
            session_goal: match &request.params {
                P::GoalSetModels { goal_id, .. } => Some(goal_id.clone()),
                P::CardSetModel { card_id, .. } => {
                    let (_, owner) = super::models::card_identity(s, request, card_id)
                        .ok_or(LinkError::InvalidAction)?;
                    Some(owner.to_owned())
                }
                _ => workflow::selected(s, request)?.map(|p| p.goal_id.clone()),
            },
            model_card: match &request.params {
                P::CardSetModel { card_id, .. } => Some(card_id.clone()),
                _ => None,
            },
            reviewed_goal: match &request.params {
                P::LandingApply { goal_id, .. } | P::UndoGoal { goal_id } => Some(goal_id.clone()),
                _ => None,
            },
            undo: undo_target(&request.params)?.zip(request.expect.merge_id.clone()),
        })
    }

    // Plans have no version. Compare before reducing an update without storing a second
    // copy of user text or plan contents. Countdown ticks and unrelated goals are harmless.
    pub fn superseded(&self, s: &Snapshot, event: &Event) -> bool {
        if self.challenge.op == ActionKind::Resume
            && let Event::EngineHealth { engine } = event
        {
            // A new stop can arrive before the corresponding todo replacement.
            return engine.stops != s.engine.stops
                || engine.paused_reason != s.engine.paused_reason
                || engine.state != s.engine.state
                || engine.lease != s.engine.lease;
        }
        if self.challenge.op == ActionKind::SettingsPromote
            && let Event::ModesChanged { modes } = event
        {
            return modes.run_mode != s.modes.run_mode
                || modes.onboarding_tier != s.modes.onboarding_tier;
        }
        if let Some((id, revision)) = &self.approval {
            match event {
                Event::GoalPhase {
                    goal_id,
                    phase,
                    prev,
                } if goal_id == id => return phase != prev,
                Event::GoalUpsert { goal } if &goal.goal_id == id => {
                    return s.goals.iter().find(|g| &g.goal_id == id).is_none_or(|old| {
                        old.phase != goal.phase || old.approval_mode != goal.approval_mode
                    });
                }
                Event::Phase0Update { session } if &session.goal_id == id => {
                    return revision.as_ref().is_some_and(|revision| {
                        !s.goals
                            .iter()
                            .any(|g| &g.goal_id == id && g.phase == session.phase)
                            || session
                                .blueprint
                                .as_ref()
                                .is_none_or(|bp| !workflow::matches_revision(bp, revision))
                    });
                }
                _ => {}
            }
        }
        if let Some((id, _, _)) = &self.item
            && let Event::TodoUpsert { item: next } = event
            && &next.item_id == id
        {
            return item(s, id) != Some(next);
        }
        // A second owner can appear while the menu waits for confirmation.
        // The selected card and its own session are checked below.
        if let Some(id) = &self.model_card {
            match event {
                Event::CardUpsert { card } if &card.card_id != id => {
                    return id_number(&card.card_id, Kind::Card) == id_number(id, Kind::Card);
                }
                Event::Phase0Update { session }
                    if self.session_goal.as_ref() != Some(&session.goal_id) =>
                {
                    let number = id_number(id, Kind::Card);
                    return session.plan.as_ref().is_some_and(|plan| {
                        plan.cards
                            .iter()
                            .filter_map(|c| c.card_id.as_deref())
                            .any(|other| id_number(other, Kind::Card) == number)
                    });
                }
                _ => {}
            }
        }
        let row_card = match &self.item {
            Some((_, _, Some(target))) if target.kind == Kind::Card => Some(&target.id),
            _ => None,
        };
        if let Some(id) = self.model_card.as_ref().or(row_card) {
            match event {
                Event::CardRemoved { card_id } if card_id == id => return true,
                Event::CardUpsert { card } if &card.card_id == id => {
                    return s.cards.iter().find(|c| &c.card_id == id).is_none_or(|old| {
                        (self.challenge.op == ActionKind::HoldEditCard && old != card)
                            || (self.model_card.is_some() && old.kind != card.kind)
                            || old.hold != card.hold
                            || old.state != card.state
                            || old.lineage_id != card.lineage_id
                            || old.goal_id != card.goal_id
                    });
                }
                _ => {}
            }
        }
        if let Some(id) = &self.session_goal {
            match event {
                Event::Phase0Update { session } if &session.goal_id == id => {
                    return s.phase0.iter().find(|p| &p.goal_id == id).is_none_or(|p| {
                        p.phase != session.phase
                            || p.blueprint != session.blueprint
                            || p.plan != session.plan
                            || p.failure != session.failure
                            || p.questions != session.questions
                    });
                }
                Event::GoalPhase { goal_id, .. } if goal_id == id => return true,
                Event::GoalUpsert { goal } if &goal.goal_id == id => {
                    return s
                        .phase0
                        .iter()
                        .any(|p| &p.goal_id == id && p.phase != goal.phase);
                }
                _ => {}
            }
        }
        if let Some(id) = &self.reviewed_goal {
            // The commit count, destination or completion report may have changed.
            return match event {
                Event::Landing { goal_id, .. }
                | Event::Merged { goal_id, .. }
                | Event::Undo { goal_id, .. }
                | Event::GoalPhase { goal_id, .. }
                | Event::BriefingReady {
                    goal_id: Some(goal_id),
                    ..
                } => id == goal_id,
                Event::GoalUpsert { goal } => id == &goal.goal_id && !s.goals.contains(goal),
                _ => false,
            };
        }
        match (&self.undo, event) {
            (
                Some((target, _)),
                Event::Merged {
                    goal_id, repo_id, ..
                },
            ) => {
                (target.kind == Kind::Goal && &target.id == goal_id)
                    || (target.kind == Kind::Repo && &target.id == repo_id)
            }
            (Some((_, id)), Event::Undo { merge_id, .. }) => id == merge_id,
            (
                Some((target, _)),
                Event::BriefingReady {
                    goal_id: Some(id), ..
                },
            ) => target.kind == Kind::Goal && target.id == *id,
            (Some((target, _)), Event::GoalUpsert { goal })
                if target.kind == Kind::Goal && target.id == goal.goal_id =>
            {
                s.goals
                    .iter()
                    .find(|old| old.goal_id == goal.goal_id)
                    .is_some_and(|old| old.briefing_id != goal.briefing_id)
            }
            _ => false,
        }
    }

    pub fn current(&self, s: &Snapshot) -> bool {
        if let Some(goal_id) = &self.feedback_goal
            && !running(s, goal_id)
        {
            return false;
        }
        let Some((id, version, target)) = &self.item else {
            return true;
        };
        let Some(row) = item(s, id) else {
            return false;
        };
        if row.version != *version || row.target != *target {
            return false;
        }
        if self.via_diagnosis {
            return diagnosis::offers_diagnosis(row);
        }
        if self.challenge.op == ActionKind::HillclimbDecide
            && decisions::hillclimb_goal(s, row).is_none()
        {
            return false;
        }
        if self.challenge.op == ActionKind::PackageDecide
            && !row
                .package
                .as_ref()
                .is_some_and(|p| decisions::pending_package(s, row, &p.request_id))
        {
            return false;
        }
        row.actions.iter().any(|a| {
            a.action == Some(self.challenge.op) && (!a.human_only || self.challenge.human_only)
        })
    }
}

pub(super) fn item<'s>(s: &'s Snapshot, id: &str) -> Option<&'s TodoItem> {
    let mut rows = items(s).filter(|i| i.item_id == id);
    let row = rows.next()?;
    rows.next().is_none().then_some(row)
}

fn running(s: &Snapshot, goal_id: &str) -> bool {
    s.goals
        .iter()
        .any(|g| g.goal_id == goal_id && g.phase == GoalPhase::Running)
}

fn items(s: &Snapshot) -> impl Iterator<Item = &TodoItem> {
    s.todo.decide_now.iter().chain(&s.todo.fyi)
}

/// Only a choice parameter offers a value. Each caller still decides how many parameters
/// or matching choices are unambiguous.
pub(super) fn offers(p: &ParamSpec, value: &str) -> bool {
    p.r#type == "choice" && p.choices.iter().any(|c| c.value == value)
}

#[derive(Clone, Copy)]
pub(super) enum Confirmation {
    Never,
    Confirmed(ActionKind),
    Optional,
    Required,
    Human,
}

impl Confirmation {
    pub(super) fn allows(self, reply: &ActionResponse) -> bool {
        if let Self::Confirmed(op) = self {
            return reply.status != ActionStatus::NeedsConfirm
                && super::providers::valid_confirmation(op, reply);
        }
        match reply.status {
            ActionStatus::Done | ActionStatus::Accepted => {
                matches!(self, Self::Optional | Self::Never)
            }
            ActionStatus::NeedsConfirm if matches!(self, Self::Never) => false,
            ActionStatus::NeedsConfirm => reply
                .challenge
                .as_ref()
                .is_some_and(|c| c.human_only || !matches!(self, Self::Human)),
            // Rejections and stale replies never require a confirmation.
            _ => true,
        }
    }
}

fn undo_target(params: &P) -> Result<Option<TargetRef>, LinkError> {
    let P::UndoLastMerge { goal_id, repo_id } = params else {
        return Ok(None);
    };
    let (kind, id) = match (goal_id, repo_id) {
        (Some(id), None) => (Kind::Goal, id),
        (None, Some(id)) => (Kind::Repo, id),
        _ => return Err(LinkError::InvalidAction),
    };
    TargetRef::new(kind, id)
        .map(Some)
        .map_err(|_| LinkError::InvalidAction)
}

fn scoped_target(r: &ActionRequest, scope: &str, id: &str) -> bool {
    match scope {
        "card" => {
            parse_id(id, Some(Kind::Card)).is_ok()
                && r.target
                    .as_ref()
                    .is_none_or(|t| t.kind == Kind::Card && t.id == id)
        }
        "vendor" | "offering" => r.target.is_none() && !id.trim().is_empty(),
        // What changed is on the row, so the request names it (§27.4).
        "repo" => {
            matches!(&r.params, P::Resume { .. })
                && r.item_id.is_some()
                && r.target
                    .as_ref()
                    .is_some_and(|t| t.kind == Kind::Repo && t.id == id)
        }
        _ => false,
    }
}

fn untyped_rows(s: &Snapshot) -> impl Iterator<Item = &TodoItem> {
    items(s).filter(|i| i.kind == TodoKind::ResumeScope && i.target.is_none())
}

// A visible card can still be waiting for its typed todo after CardUpsert.
fn untyped_stops(s: &Snapshot) -> impl Iterator<Item = (&str, &str)> {
    s.engine.stops.iter().flat_map(move |stop| {
        stop.targets.iter().filter_map(move |id| {
            let typed_card = stop.scope == "card"
                && s.cards.iter().any(|card| card.card_id == *id)
                && items(s).any(|row| {
                    row.kind == TodoKind::ResumeScope
                        && row
                            .target
                            .as_ref()
                            .is_some_and(|t| t.kind == Kind::Card && t.id == *id)
                });
            (!typed_card && matches!(stop.scope.as_str(), "card" | "vendor" | "offering"))
                .then_some((stop.scope.as_str(), id.as_str()))
        })
    })
}

struct ResumeVersion {
    version: i64,
    // Cursor before the first stop change this row survived. None if the
    // previous list was already incomplete, so we cannot identify its stop.
    before_change: Option<i64>,
}

/// Health changes precede the corresponding todo deltas. A row must not
/// acquire a provider that first appeared after that version of the row.
#[derive(Default)]
pub(super) struct ResumeRows {
    rows: BTreeMap<String, ResumeVersion>,
    // Cursor immediately before the current provider stop first appeared.
    providers: BTreeMap<(String, String), i64>,
}

impl ResumeRows {
    pub fn observe(&mut self, s: &Snapshot, event: &Event) {
        match event {
            Event::EngineHealth { engine } if engine.stops != s.engine.stops => {
                let complete = untyped_stops(s).count() == untyped_rows(s).count();
                for item in untyped_rows(s) {
                    self.rows
                        .entry(item.item_id.clone())
                        .or_insert(ResumeVersion {
                            version: item.version,
                            before_change: complete.then_some(s.seq),
                        });
                }
                self.providers.retain(|(scope, id), _| {
                    engine
                        .stops
                        .iter()
                        .any(|stop| &stop.scope == scope && stop.targets.contains(id))
                });
                for next in &engine.stops {
                    if !matches!(next.scope.as_str(), "vendor" | "offering") {
                        continue;
                    }
                    for id in &next.targets {
                        if !s.engine.stops.iter().any(|old| {
                            old.scope == next.scope
                                && old.since == next.since
                                && old.targets.contains(id)
                        }) {
                            self.providers
                                .insert((next.scope.clone(), id.clone()), s.seq);
                        }
                    }
                }
            }
            Event::TodoRemoved { item_id } => {
                self.rows.remove(item_id);
            }
            Event::TodoUpsert { item }
                if self
                    .rows
                    .get(&item.item_id)
                    .is_some_and(|held| item.version > held.version) =>
            {
                self.rows.remove(&item.item_id);
            }
            _ => {}
        }
    }

    pub fn stale(&self, req: &ActionRequest) -> bool {
        let (
            Some(row),
            P::Resume {
                scope,
                target: Some(id),
            },
        ) = (&req.item_id, &req.params)
        else {
            return false;
        };
        let Some(held) = self.rows.get(row) else {
            return false;
        };
        req.target.is_none()
            && held.before_change.is_none_or(|seq| {
                self.providers
                    .get(&(scope.clone(), id.clone()))
                    .is_some_and(|changed| *changed >= seq)
            })
    }
}

fn stopped_target(s: &Snapshot, r: &ActionRequest, scope: &str, id: &str) -> bool {
    if !scoped_target(r, scope, id) {
        return false;
    }
    if r.item_id.is_some() && r.target.is_none() {
        // Never infer a provider from an opaque item id or a translated message.
        return matches!(scope, "vendor" | "offering")
            && untyped_rows(s).count() == 1
            && untyped_stops(s).eq([(scope, id)]);
    }
    s.engine
        .stops
        .iter()
        .any(|stop| stop.scope == scope && stop.targets.iter().any(|t| t == id))
}

pub(super) fn check(
    s: &Snapshot,
    r: &ActionRequest,
    context: Option<&ActionSpec>,
) -> Result<Confirmation, LinkError> {
    let invalid = LinkError::InvalidAction;
    let session = workflow::selected(s, r)?;
    let undo = undo_target(&r.params)?;
    let diagnosis_card = diagnosis::action_card(&r.params);
    let subject = match &r.params {
        P::FeedbackSubmit { goal_id, .. }
        | P::LandingApply { goal_id, .. }
        | P::UndoGoal { goal_id } => Some((Kind::Goal, goal_id)),
        P::BriefingMarkRead { briefing_id } => Some((Kind::Briefing, briefing_id)),
        P::SkillSetExcluded { skill_id, .. } => Some((Kind::Skill, skill_id)),
        _ => None,
    }
    .or(match &r.params {
        P::GoalSetApprovalMode { goal_id, .. }
        | P::GoalFollowup { goal_id }
        | P::GoalSetModels { goal_id, .. } => Some((Kind::Goal, goal_id)),
        P::CardSetModel { card_id, .. } => Some((Kind::Card, card_id)),
        _ => None,
    });
    if let Some((kind, id)) = subject
        && (parse_id(id, Some(kind)).is_err()
            || r.target
                .as_ref()
                .is_some_and(|t| t.kind != kind || &t.id != id))
    {
        return Err(invalid);
    }
    let row = if let Some(id) = &r.item_id {
        let item = item(s, id).ok_or(invalid)?;
        if (subject.is_some() && item.target.is_none())
            || item.target != r.target
            || r.expect.item_version != Some(item.version)
        {
            return Err(invalid);
        }
        let spec = match &r.params {
            P::HillclimbDecide { choice, .. } => decisions::hillclimb_spec(item, choice),
            P::Se4Decide { decision, .. } | P::PackageDecide { decision, .. } => {
                decisions::decision_spec(item, &r.params, decision)
            }
            _ => item
                .actions
                .iter()
                .find(|a| a.action == Some(r.action))
                .or_else(|| {
                    context.filter(|a| {
                        diagnosis_card.is_some()
                            && a.action == Some(r.action)
                            && diagnosis::offers_diagnosis(item)
                    })
                }),
        }
        .ok_or(invalid)?;
        Some((item, spec))
    } else {
        // Omitting the row must not bypass its version or confirmation requirements.
        let effective = r
            .target
            .as_ref()
            .or(undo.as_ref())
            .map(|t| (t.kind, &t.id))
            .or(subject)
            .or_else(|| session.map(|p| (Kind::Goal, &p.goal_id)));
        // The engine takes a look at a CLI without a row only (§27.5). A route is also turned on in
        // the settings, whatever row there is about it or another one.
        let anywhere = matches!(r.params, P::CliRecheck { .. } | P::OfferingEnable { .. });
        if r.expect.item_version.is_some()
            || !anywhere
                && items(s).any(|i| {
                    (i.target == r.target
                        || i.target.as_ref().map(|t| (t.kind, &t.id)) == effective)
                        && i.actions.iter().any(|a| {
                            a.action == Some(r.action) && super::providers::covers(a, &r.params)
                        })
                })
        {
            return Err(invalid);
        }
        None
    };

    let menu = workflow::check(s, r, session)?;
    let specs = [row.map(|(_, spec)| spec), menu, context];
    let valid = match &r.params {
        P::CliRecheck { harness } => {
            // A newly installed CLI need not appear in the previous detect report.
            if !super::inspect::valid_harness(harness)
                || r.target.is_some()
                || r.item_id.is_some()
                || r.expect.blueprint.is_some()
                || r.expect.merge_id.is_some()
                || specs
                    .iter()
                    .flatten()
                    .any(|a| a.needs_confirm || a.human_only)
            {
                return Err(invalid);
            }
            return Ok(Confirmation::Never);
        }
        P::SkillsConfirm { skill_ids, .. } => {
            if r.target.as_ref().is_some_and(|t| {
                t.kind != Kind::Skill || skill_ids.as_slice() != std::slice::from_ref(&t.id)
            }) || row.is_some_and(|(i, _)| {
                i.kind != TodoKind::SkillsConfirm
                    || i.urgency != orch_contract::Urgency::Fyi
                    || !s.todo.fyi.contains(i)
            }) || specs
                .iter()
                .flatten()
                .any(|a| a.needs_confirm || a.human_only)
            {
                return Err(invalid);
            }
            // The explicit Enter on the reviewed list is the entire confirmation (§27.14).
            return Ok(Confirmation::Never);
        }
        P::RecoveryResume { .. } | P::ExitChoice { .. } => return super::session::check(s, r),
        P::HillclimbDecide { goal_id, .. } => {
            decisions::hillclimb_goal(s, row.ok_or(invalid)?.0) == Some(goal_id.as_str())
        }
        P::LessonAccept { lesson_id } | P::LessonDismiss { lesson_id } => {
            let (item, _) = row.ok_or(invalid)?;
            let target = item.target.as_ref().ok_or(invalid)?;
            target.kind == Kind::Lesson
                && target.id == *lesson_id
                && parse_id(lesson_id, Some(Kind::Lesson)).is_ok()
                && item.kind == TodoKind::LessonSuggest
                && item.urgency == orch_contract::Urgency::Fyi
                && s.todo.fyi.iter().any(|i| i.item_id == item.item_id)
                && item
                    .actions
                    .iter()
                    .filter(|a| a.action == Some(r.action))
                    .count()
                    == 1
        }
        P::TodoDismiss { item_id } => {
            let (item, _) = row.ok_or(invalid)?;
            item_id == &item.item_id
                && item.urgency == orch_contract::Urgency::Fyi
                && s.todo.fyi.iter().any(|i| &i.item_id == item_id)
        }
        P::Stop { scope, target } => {
            // A full stop is handled directly by EngineLink::act_from.
            r.expect.blueprint.is_none()
                && r.expect.merge_id.is_none()
                && target
                    .as_deref()
                    .is_some_and(|id| scoped_target(r, scope, id))
        }
        P::Pause { scope, target } => {
            // Queue pause is global. Scoped stops use a separate action (§18).
            scope == "all"
                && target.is_none()
                && r.target.is_none()
                && r.expect.blueprint.is_none()
                && r.expect.merge_id.is_none()
        }
        P::Resume { scope, target } => {
            r.expect.blueprint.is_none()
                && r.expect.merge_id.is_none()
                && if scope == "all" {
                    target.is_none()
                        && r.target.is_none()
                        && row.is_none_or(|(item, _)| {
                            matches!(item.kind, TodoKind::ResumeAll | TodoKind::ResumePause)
                        })
                } else {
                    row.is_none_or(|(item, _)| item.kind == TodoKind::ResumeScope)
                        && target
                            .as_deref()
                            .is_some_and(|id| stopped_target(s, r, scope, id))
                }
        }
        P::ControlApply { plan_hash } => {
            let (item, spec) = row.ok_or(invalid)?;
            // Neither the detail text nor a choice parameter supplies the plan (§27.4), and the
            // hash stands for all of the changes, so nobody can take it for a part of them.
            item.kind == TodoKind::ControlApply
                && decisions::actionable(s, item)
                && !item.item_id.trim().is_empty()
                && item.target.is_none()
                && r.expect.blueprint.is_none()
                && r.expect.merge_id.is_none()
                && item
                    .detail
                    .as_ref()
                    .is_some_and(|d| !d.text.trim().is_empty() && !d.truncated)
                && spec.key == "enter"
                && spec.params.is_empty()
                && spec.human_only
                && spec.needs_confirm
                && item
                    .actions
                    .iter()
                    .filter(|a| a.key == "enter" || a.action == Some(ActionKind::ControlApply))
                    .count()
                    == 1
                && item.control_apply.as_ref().is_some_and(|plan| {
                    &plan.plan_hash == plan_hash
                        && plan_hash.len() == 64
                        && plan_hash
                            .bytes()
                            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                })
        }
        P::GoalSetApprovalMode { .. } | P::GoalFollowup { .. } => workflow::valid_goal_action(s, r),
        P::CardSetModel { .. } | P::GoalSetModels { .. } => super::models::valid(s, r),
        P::SettingsPromote { .. }
        | P::OfferingEnable { .. }
        | P::OfferingDisable { .. }
        | P::CredConnect { .. } => super::providers::valid(s, r),
        P::PackageDecide {
            request_id,
            decision,
        } => {
            let (item, _) = row.ok_or(invalid)?;
            decisions::pending_package(s, item, request_id)
                && matches!(decision.as_str(), "approve" | "reject")
        }
        P::HoldRetryGroup { card_ids } => {
            let (item, _) = row.ok_or(invalid)?;
            item.kind == TodoKind::Unhold && item.covers.as_ref() == Some(card_ids)
        }
        _ if diagnosis_card.is_some() => {
            let (item, spec) = row.ok_or(invalid)?;
            diagnosis::valid_action(s, item, &r.params, spec, context.is_some())
        }
        P::LandingApply {
            goal_id,
            target,
            branch,
        } => {
            let goal = s
                .goals
                .iter()
                .find(|g| g.goal_id == *goal_id)
                .ok_or(invalid)?;
            let offered = row.is_some_and(|(item, _)| item.kind == TodoKind::LandingPending);
            // An action without a target picker only offers the configured destination.
            let mut pickers = specs
                .iter()
                .flatten()
                .flat_map(|a| &a.params)
                .filter(|p| p.name == "target")
                .peekable();
            let available = if pickers.peek().is_none() {
                *target == goal.landing_target
            } else {
                pickers.all(|p| offers(p, target.as_str()))
            };
            available
                && (branch.is_none() || *target == LandingTarget::Branch)
                && (offered || (row.is_none() && context.is_some()))
                && (matches!(goal.phase, GoalPhase::Briefing | GoalPhase::SeedOnly)
                    || (goal.phase == GoalPhase::Done && offered))
        }
        P::FeedbackSubmit { goal_id, text } => !text.trim().is_empty() && running(s, goal_id),
        P::BriefingMarkRead { .. } => {
            row.is_none_or(|(item, _)| item.kind == TodoKind::BriefingUnread)
        }
        P::Phase0Start {
            text,
            folder_choice,
            ..
        } => {
            !text.trim().is_empty()
                && matches!(folder_choice.as_str(), "here" | "subdir" | "git_init")
        }
        P::Phase0Answer {
            question_id,
            choice,
            free_text,
        } => {
            let session = session.ok_or(invalid)?;
            let q = session
                .questions
                .iter()
                .find(|q| q.question_id == *question_id)
                .ok_or(invalid)?;
            let option = |n| free_text.is_none() && q.options.iter().any(|o| o.n == n);
            match choice {
                AnswerChoice::Opt1 => option(1),
                AnswerChoice::Opt2 => option(2),
                AnswerChoice::Opt3 => option(3),
                AnswerChoice::AiDecide => free_text.is_none(),
                AnswerChoice::Free => free_text.as_ref().is_some_and(|t| !t.trim().is_empty()),
                _ => false,
            }
        }
        P::HoldAcceptReplan { .. } | P::OneWayApprove { .. } | P::OneWayHold { .. } => {
            decisions::card_decision(s, row.ok_or(invalid)?.0, &r.params)
        }
        P::ArenaPick { goal_id, .. } | P::ArenaDropGraft { goal_id } => {
            let (item, spec) = row.ok_or(invalid)?;
            if let P::ArenaPick { option, .. } = &r.params {
                let value = match option {
                    0 => "0",
                    1 => "1",
                    _ => return Err(invalid),
                };
                if !spec
                    .params
                    .iter()
                    .any(|p| p.name == "option" && offers(p, value))
                {
                    return Err(invalid);
                }
            }
            item.kind == TodoKind::ArenaResult
                && item
                    .target
                    .as_ref()
                    .is_some_and(|t| t.kind == Kind::Goal && t.id == *goal_id)
                && s.goals.iter().any(|g| g.goal_id == *goal_id)
        }
        P::Se4Decide { item_id, decision } => {
            let (item, _) = row.ok_or(invalid)?;
            decisions::actionable(s, item)
                && !item_id.trim().is_empty()
                && item_id == &item.item_id
                && matches!(
                    (item.kind, decision.as_str()),
                    (TodoKind::Se4Approval, "approve" | "reject")
                        | (TodoKind::Se4Unknown, "done" | "not_done")
                )
        }
        P::UndoGoal { goal_id } => {
            let mut goals = s.goals.iter().filter(|g| &g.goal_id == goal_id);
            r.expect.merge_id.is_none()
                && r.expect.blueprint.is_none()
                && goals
                    .next()
                    .is_some_and(|g| matches!(g.phase, GoalPhase::Briefing | GoalPhase::Landed))
                && goals.next().is_none()
        }
        P::UndoLastMerge { .. } => {
            (r.target.is_none() || r.target == undo)
                && r.expect.blueprint.is_none()
                && r.expect
                    .merge_id
                    .as_ref()
                    .is_some_and(|id| parse_id(id, Some(Kind::Merge)).is_ok())
        }
        _ => true,
    };
    if !valid {
        return Err(invalid);
    }
    // §27.5 specifies no modal for these actions. Do not send contradictory rows.
    if matches!(r.params, P::CredConnect { .. } | P::GoalFollowup { .. }) {
        if specs
            .iter()
            .flatten()
            .any(|a| a.needs_confirm || a.human_only)
        {
            return Err(invalid);
        }
        return Ok(Confirmation::Never);
    }

    // The snapshot can establish a minimum even when the row omits its flags.
    // The settings query supplies option-specific information later (§23.3).
    let state = ConfirmState {
        lifts_full_stop: matches!(&r.params, P::Resume { scope, .. } if scope == "repo")
            || matches!(&r.params, P::Resume { scope, .. } if scope == "all")
                && (s.engine.stops.iter().any(|stop| stop.scope == "all")
                    || row.is_some_and(|(i, _)| i.kind == TodoKind::ResumeAll)),
        releases_one_way_hold: row.is_some_and(|(i, _)| i.kind == TodoKind::Unhold),
        ..ConfirmState::default()
    };
    Ok(minimum_confirmation(&r.params, state, &specs))
}

/// A row, menu or diagnostic action can raise the contract minimum (§27.5).
fn minimum_confirmation(
    params: &P,
    state: ConfirmState,
    specs: &[Option<&ActionSpec>],
) -> Confirmation {
    let mut need = params.confirm_need(state);
    for spec in specs.iter().flatten() {
        if spec.human_only {
            return Confirmation::Human;
        }
        if spec.needs_confirm {
            need = need.max(ConfirmNeed::Enter);
        }
    }
    match need {
        ConfirmNeed::None => Confirmation::Optional,
        ConfirmNeed::Enter => Confirmation::Required,
        ConfirmNeed::HumanOnly => Confirmation::Human,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orch_contract::{ApprovalMode, SettingKey};
    use serde_json::json;

    fn reply(challenge: Option<bool>) -> ActionResponse {
        serde_json::from_value(match challenge {
            None => json!({"request_id": "", "status": "done"}),
            Some(human_only) => json!({"request_id": "", "status": "needs_confirm",
                "challenge": {"challenge_id": "ch-x", "op": "settings_pin",
                    "op_label": {"key": "action.settings_pin.label", "args": {}, "text_args": {}},
                    "human_only": human_only, "expires_at": 1765400120.0}}),
        })
        .unwrap()
    }

    #[test]
    fn approval_expires_before_reducing_a_phase_changing_goal_upsert() {
        // The reducer rejects PhaseViaUpsert. Exercise the pre-reduction guard directly.
        let snapshot = orch_mock::MockEngine::load("s5_web")
            .unwrap()
            .scenario_start();
        let mut goal = snapshot.goals[0].clone();
        let params = P::GoalSetApprovalMode {
            goal_id: goal.goal_id.clone(),
            mode: ApprovalMode::Auto,
        };
        let req = ActionRequest {
            request_id: "approval".into(),
            action: params.action(),
            params,
            item_id: None,
            target: None,
            expect: orch_contract::Expect {
                snapshot_seq: None,
                item_version: None,
                blueprint: None,
                merge_id: None,
            },
        };
        let mut challenge = reply(Some(false)).challenge.unwrap();
        challenge.op = req.action;
        let pending = Pending::new(challenge, &req, &snapshot, None).unwrap();
        assert!(!pending.superseded(&snapshot, &Event::GoalUpsert { goal: goal.clone() }));
        goal.phase = GoalPhase::Briefing;
        assert!(pending.superseded(&snapshot, &Event::GoalUpsert { goal }));
    }

    #[test]
    fn neutral_settings_require_confirmation_without_menu_flags() {
        let params = P::SettingsSet {
            key: SettingKey::UiMouse,
            value: orch_contract::Scalar::Bool(false),
        };
        let minimum = minimum_confirmation(&params, ConfirmState::default(), &[]);
        assert!(matches!(minimum, Confirmation::Required));
        assert!(!minimum.allows(&reply(None)));
        assert!(minimum.allows(&reply(Some(false))));
    }

    #[test]
    fn run_mode_needs_a_human_before_reading_setting_options() {
        let snapshot = orch_mock::MockEngine::load("settings_default")
            .unwrap()
            .scenario_start();
        let request = ActionRequest {
            request_id: "run-mode".into(),
            action: ActionKind::SettingsSet,
            params: P::SettingsSet {
                key: SettingKey::RunMode,
                value: orch_contract::Scalar::Str("unattended".into()),
            },
            item_id: None,
            target: None,
            expect: orch_contract::Expect {
                snapshot_seq: Some(snapshot.seq),
                item_version: None,
                blueprint: None,
                merge_id: None,
            },
        };
        let ordinary: ActionSpec = serde_json::from_value(json!({
            "action":"settings_set","label":{"key":"action.settings_set.label"},
            "key":"enter","human_only":false,"needs_confirm":true,"destructive":false
        }))
        .unwrap();
        let minimum = check(&snapshot, &request, Some(&ordinary)).unwrap();
        assert!(matches!(minimum, Confirmation::Human));
        assert!(!minimum.allows(&reply(None)));
        assert!(!minimum.allows(&reply(Some(false))));
        assert!(minimum.allows(&reply(Some(true))));
    }

    #[test]
    fn section_27_5_confirm_modal_actions_cannot_skip_their_confirmation() {
        for params in [
            P::GoalSetApprovalMode {
                goal_id: "G1".into(),
                mode: ApprovalMode::Auto,
            },
            P::SettingsSetList {
                key: SettingKey::QuotaSaveOrder,
                values: vec![],
            },
            P::SettingsPin {
                role: "plan".into(),
                offering_id: None,
            },
            P::OfferingEnable {
                offering_id: "claude-plan".into(),
            },
            P::OfferingDisable {
                offering_id: "claude-plan".into(),
            },
        ] {
            let op = params.action();
            let minimum = minimum_confirmation(&params, ConfirmState::default(), &[]);
            assert!(matches!(minimum, Confirmation::Required), "{op:?}");
            assert!(!minimum.allows(&reply(None)), "{op:?}");
            assert!(minimum.allows(&reply(Some(false))), "{op:?}");
        }
        let plain = P::Pause {
            scope: "all".into(),
            target: None,
        };
        assert!(matches!(
            minimum_confirmation(&plain, ConfirmState::default(), &[]),
            Confirmation::Optional
        ));
    }
}
