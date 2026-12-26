//! Screen 4 (DESIGN.md §25.5): a running goal, what it waits for, and the answers to a hold.
//!
//! The list shows the rows of "decide now" that concern the goal. Opening a held card reads its
//! diagnosis, and a key there answers the hold. Requests come from the engine's typed actions
//! and fields alone, never from the text beside them.
use super::{
    P, T,
    draw::{block, label, labelled, one_way},
    events::{self, Part},
    evidence,
    finish::choice as numbered,
    over::Page,
    page::{Focus, Lines, Look, Module, NEWS, Request, Step, View},
    peek,
};
use crate::{
    link::{Diagnosis, FeedbackState},
    maedeup::{
        mapping::{ecosystem_label, left, model_name, notice, plain, skipped, stall, word},
        theme::*,
    },
};
use orch_contract::{
    ActionKind, ActionResult, ActionSpec, ActivityVerb, ApprovalMode, AttemptMode, CardRow,
    CardSize, CardState, CauseAsk, CauseAskState, ChoiceOption, DisplayText, EngineState, Expect,
    FailureDiagnosis, HoldBrief, HoldKind, LeaseState, Locale, MessageKey, MessageRef, Milestone,
    Outcome, PlainMessageRef, PremiseReport, PromoteStep, ProofBundle, ProofFailedRef, RouteOption,
    RunMode, Scalar, SizeRaise, Snapshot, SystemPackage, TextOrigin, TodoItem, TodoKind, Urgency,
    ids::Kind,
};
use ratatui::{crossterm::event::KeyCode, style::Color, text::Line};
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// The engine's own limit for a hint (§27.10 `ParamSpec.max_len`).
const HINT_MAX: usize = 2000;
const HINT: &str = "hint";
const NOTE: &str = "note";
const FEEDBACK: &str = "feedback";
/// The page of the M1 proof. Row ids have a colon, so none is equal to it.
const PREVIEW: &str = "m1_preview";
/// What a person does with the goal itself (§24.3).
const MENU: &str = "goal_menu";

pub(super) static PAGE: Module = Module {
    claims: |v| {
        let waits = entries(v).any(Entry::waits);
        Some(if waits {
            T::WaitDecision
        } else {
            T::InProgress
        })
    },
    answers: |v, item| {
        rows(v.snapshot, &v.goal.goal_id).any(|row| row.item_id == item.item_id)
            && decidable(v.snapshot, item)
    },
    content,
    rows: |v| match (evidence::opened(v), open_hold(v)) {
        (Some(page), _) => evidence::rows(v, page),
        (_, Some(row)) => report(v).map_or(0, |d| answers(v, row, d).len()),
        _ if v.open == Some(MENU) => 0,
        _ if open_proof(v).is_some() => bundle(v).map_or(0, |b| b.artifacts.len()),
        _ => entries(v).count(),
    },
    row_name,
    query: |v| {
        if let Some(row) = open_hold(v) {
            return Some(Look::Diagnosis(Box::new(row.clone())));
        }
        if let Some(page) = evidence::opened(v) {
            return Some(evidence::look(v, page));
        }
        let args = match open_proof(v)? {
            Proof::M1 => json!({"goal_id": v.goal.goal_id, "milestone": Milestone::M1}),
            Proof::Failed(failed) => json!({"bundle_id": failed.bundle_id}),
        };
        Some(Look::Query("proof", args))
    },
    stage: |_| T::Running,
    draw,
    keys: |v| match (evidence::opened(v), open_hold(v)) {
        (Some(page), _) => evidence::keys(page),
        (_, Some(_)) => T::KeysHold,
        _ if v.open == Some(MENU) => T::KeysPick,
        _ if open_proof(v).is_some() => T::KeysProof,
        _ => T::KeysRunning,
    },
    key: |v, code| match key(v, code) {
        Step::Nothing => Step::Nothing,
        _ if !v.row_shown && by_row(v, code) => Step::ShowRow,
        Step::Send(_) if !v.row_read && matches!(code, KeyCode::Enter | KeyCode::Char('y')) => {
            Step::ReadOn
        }
        step => step,
    },
    write,
};

fn row_name(v: &View, at: usize) -> Option<String> {
    if let Some(page) = evidence::opened(v) {
        return evidence::row_name(v, page, at);
    }
    let Some(row) = open_hold(v) else {
        if open_proof(v).is_some() {
            let artifact = bundle(v)?.artifacts.into_iter().nth(at);
            return artifact.map(|a| a.artifact_id);
        }
        return Some(match entries(v).nth(at)? {
            Entry::Recovery(_) => "recovery".into(),
            Entry::Todo(row) | Entry::View(row) | Entry::Fyi(row) => row.item_id.clone(),
            Entry::Preview => PREVIEW.into(),
            // Nobody chose the first row: a decision that arrives takes its place.
            Entry::Card(_) if at == 0 => return None,
            Entry::Card(card) => card.card_id.clone(),
        });
    };
    let all = answers(v, row, report(v)?);
    all.get(at).map(|a| format!("{} {:?}", a.key, a.params))
}

/// One line of the list.
#[derive(Clone, Copy)]
enum Entry<'a> {
    /// Goals that stopped with the screen's lease (§26.6).
    Recovery(&'a [String]),
    Todo(&'a TodoItem),
    /// A decision that this page cannot send.
    View(&'a TodoItem),
    /// The engine marks the goal but gives no row for the preview.
    Preview,
    Fyi(&'a TodoItem),
    /// An unfinished card, to look at its work (§26.3).
    Card(&'a CardRow),
}

impl Entry<'_> {
    fn waits(self) -> bool {
        matches!(self, Self::Recovery(_) | Self::Todo(_))
    }
}

/// The proof that is open: what the M1 cards show, or what blocks a milestone.
enum Proof<'a> {
    M1,
    Failed(&'a ProofFailedRef),
}

fn card<'a>(s: &'a Snapshot, item: &TodoItem) -> Option<&'a CardRow> {
    let target = item.target.as_ref().filter(|t| t.kind == Kind::Card)?;
    s.cards.iter().find(|c| c.card_id == target.id)
}

/// The rows to decide that concern this goal, in the engine's order.
fn rows<'a>(s: &'a Snapshot, goal: &'a str) -> impl Iterator<Item = &'a TodoItem> {
    about(s, &s.todo.decide_now, goal)
}

/// The rows of `list` about this goal. A stop without a goal holds up every goal.
fn about<'a>(
    s: &'a Snapshot,
    list: &'a [TodoItem],
    goal: &'a str,
) -> impl Iterator<Item = &'a TodoItem> {
    list.iter().filter(move |item| {
        let of = |kind| {
            item.target
                .as_ref()
                .is_some_and(|t| t.kind == kind && t.id == goal)
        };
        of(Kind::Goal)
            || card(s, item).is_some_and(|c| c.goal_id == goal)
            || item.package.as_ref().is_some_and(|p| p.goal_id == goal)
            || matches!(item.kind, TodoKind::ResumeAll | TodoKind::ResumePause)
            || (item.kind == TodoKind::ResumeScope
                && item.target.as_ref().is_none_or(|t| t.kind == Kind::Repo))
    })
}

/// Goals that wait for the person after the foreground lease was lost (§26.6). A restart
/// resumes by itself, so its banner offers nothing.
fn recovery<'a>(s: &'a Snapshot, goal: &str) -> Option<&'a [String]> {
    let banner = s.recovery.as_ref()?;
    (s.modes.run_mode == RunMode::Foreground
        && s.engine.state == EngineState::Paused
        && s.engine.paused_reason.as_deref() == Some("lease_lost")
        && matches!(s.engine.lease, LeaseState::Lost | LeaseState::Held)
        && !s.engine.stops.iter().any(|stop| stop.scope == "all")
        && banner.cause == "lease_lost"
        && banner.goal_ids.iter().any(|id| id == goal))
    .then_some(&banner.goal_ids)
}

fn entries<'a>(v: &View<'a>) -> impl Iterator<Item = Entry<'a>> + use<'a> {
    let (s, goal) = (v.snapshot, v.goal);
    let notes = || about(s, &s.todo.fyi, &goal.goal_id);
    let bare = goal.preview_ready && !notes().any(|i| i.kind == TodoKind::M1Preview);
    recovery(s, &goal.goal_id)
        .map(Entry::Recovery)
        .into_iter()
        .chain(
            rows(s, &goal.goal_id)
                .filter(|i| decidable(s, i))
                .map(Entry::Todo),
        )
        .chain(
            rows(s, &goal.goal_id)
                .filter(|i| !decidable(s, i))
                .map(Entry::View),
        )
        .chain(bare.then_some(Entry::Preview))
        .chain(notes().map(Entry::Fyi))
        .chain(open_cards(v).map(Entry::Card))
}

fn open_cards<'a>(v: &View<'a>) -> impl Iterator<Item = &'a CardRow> + use<'a> {
    let goal = v.goal;
    v.snapshot.cards.iter().filter(move |c| {
        c.goal_id == goal.goal_id
            && !matches!(
                c.state,
                CardState::Merged | CardState::Pinned | CardState::Cancelled
            )
    })
}

fn open_proof<'a>(v: &View<'a>) -> Option<Proof<'a>> {
    let id = v.open?;
    if id == PREVIEW {
        return v.goal.preview_ready.then_some(Proof::M1);
    }
    let row = rows(v.snapshot, &v.goal.goal_id).find(|row| row.item_id == id)?;
    (row.kind == TodoKind::ProofFailed)
        .then_some(row.proof.as_ref()?)
        .map(Proof::Failed)
}

/// The bundle on the page, if it is the one the page asked for and all of it is from one commit.
fn bundle(v: &View) -> Option<ProofBundle> {
    let bundle: ProofBundle = serde_json::from_value(v.json()?.clone()).ok()?;
    let asked = match open_proof(v)? {
        Proof::M1 => bundle.milestone == Milestone::M1,
        Proof::Failed(failed) => {
            bundle.bundle_id == failed.bundle_id && bundle.milestone == failed.milestone
        }
    };
    (asked
        && bundle.goal_id == v.goal.goal_id
        && bundle.card_id.is_none()
        && bundle.artifacts.iter().all(|a| a.sha == bundle.sha))
    .then_some(bundle)
}

/// The row whose diagnosis is open. Once its hold is gone, the list is the page again.
fn open_hold<'a>(v: &View<'a>) -> Option<&'a TodoItem> {
    let id = v.open?;
    rows(v.snapshot, &v.goal.goal_id).find(|row| row.item_id == id && diagnosable(v.snapshot, row))
}

fn report<'a>(v: &View<'a>) -> Option<&'a FailureDiagnosis> {
    v.diagnosis().map(Diagnosis::report)
}

/// Activity, clocks and the counts of other cards change every second while a goal runs, and no
/// request depends on them. What an AI says about a hold is news: a hint typed meanwhile is
/// about the hold and not about that answer.
fn content(v: &View) -> Value {
    let s = v.snapshot;
    let held = || {
        let of = |c: &&CardRow| c.goal_id == v.goal.goal_id && c.state == CardState::Held;
        s.cards.iter().filter(of)
    };
    let holds: Vec<(&str, &Option<HoldBrief>)> =
        held().map(|c| (c.card_id.as_str(), &c.hold)).collect();
    let asks: Vec<(&str, Option<CauseAskState>)> =
        held().map(|c| (c.card_id.as_str(), c.cause_ask)).collect();
    let mut found = report(v).cloned();
    let answer = found.as_mut().and_then(|d| d.cause_ask.take());
    json!({
        "rows": rows(s, &v.goal.goal_id).collect::<Vec<_>>(),
        "holds": holds,
        "state": s.engine.state,
        "paused": s.engine.paused_reason,
        "stops": s.engine.stops,
        "recovery": recovery(s, &v.goal.goal_id),
        "fyi": about(s, &s.todo.fyi, &v.goal.goal_id).collect::<Vec<_>>(),
        "preview": v.goal.preview_ready,
        "found": found,
        "proof": v.json(),
        "failed": v.failed,
        NEWS: [json!(asks), json!(answer), json!(v.goal.approval_mode)],
    })
}

fn resume(scope: &str, target: Option<String>) -> P {
    P::Resume {
        scope: scope.into(),
        target,
    }
}

/// The one stop an untargeted row can mean. Two stops or two rows name none.
fn untargeted_stop(s: &Snapshot) -> Option<P> {
    let mut rows = s
        .todo
        .decide_now
        .iter()
        .chain(&s.todo.fyi)
        .filter(|i| i.kind == TodoKind::ResumeScope && i.target.is_none());
    let mut stops = s
        .engine
        .stops
        .iter()
        .filter(|stop| matches!(stop.scope.as_str(), "vendor" | "offering"))
        .flat_map(|stop| stop.targets.iter().map(|id| (&stop.scope, id)));
    let (Some(_), None, Some((scope, id)), None) =
        (rows.next(), rows.next(), stops.next(), stops.next())
    else {
        return None;
    };
    Some(resume(scope, Some(id.clone())))
}

/// The one choice that a row's action leaves for the parameter `name`.
fn only<'a>(spec: &'a ActionSpec, name: &str) -> Option<&'a ChoiceOption> {
    let param = spec.params.iter().find(|p| p.name == name)?;
    match param.choices.as_slice() {
        [choice] => Some(choice),
        _ => None,
    }
}

/// What a row's action does, in words. Yes and no to a package are one action with one name, and
/// only their choice tells them apart.
pub(super) fn act_name(l: Locale, spec: &ActionSpec) -> String {
    // The engine has one name for both answers to an external action.
    if spec.action == Some(ActionKind::Se4Decide)
        && let Some(choice) = only(spec, "decision")
    {
        match choice.value.as_str() {
            "approve" => return T::Publish.text(l).to_owned(),
            "reject" => return T::KeepPrivate.text(l).to_owned(),
            _ => {}
        }
    }
    let choice = (spec.action == Some(ActionKind::PackageDecide))
        .then(|| only(spec, "decision"))
        .flatten();
    label(l, choice.map_or(&spec.label, |choice| &choice.label))
}

/// The request behind a row's action, from typed fields alone. `None` for an action that this
/// page does not run.
fn row_params(s: &Snapshot, item: &TodoItem, spec: &ActionSpec) -> Option<P> {
    let value = |name| Some(only(spec, name)?.value.clone());
    Some(match (item.kind, spec.action?) {
        (_, ActionKind::TodoDismiss) if item.urgency == Urgency::Fyi => P::TodoDismiss {
            item_id: item.item_id.clone(),
        },
        (TodoKind::ResumeAll | TodoKind::ResumePause, ActionKind::Resume) => resume("all", None),
        (TodoKind::ResumeScope, ActionKind::Resume) => match &item.target {
            Some(t) if t.kind == Kind::Card => resume("card", Some(t.id.clone())),
            Some(t) if t.kind == Kind::Repo => resume("repo", Some(t.id.clone())),
            Some(_) => return None,
            None => untargeted_stop(s)?,
        },
        (TodoKind::ProofFailed, ActionKind::ProofRerun) => P::ProofRerun {
            bundle_id: item.proof.as_ref()?.bundle_id.clone(),
        },
        (TodoKind::ProofFailed, ActionKind::ProofFixCard) => P::ProofFixCard {
            bundle_id: item.proof.as_ref()?.bundle_id.clone(),
        },
        (TodoKind::NoCrossVerifier, ActionKind::GoalAcceptSingleJudge) => {
            let goal = item.target.as_ref().filter(|t| t.kind == Kind::Goal)?;
            P::GoalAcceptSingleJudge {
                goal_id: goal.id.clone(),
            }
        }
        (_, ActionKind::CredConnect) => P::CredConnect {
            harness: value("harness")?,
        },
        (_, ActionKind::CliRecheck) => P::CliRecheck {
            harness: value("harness")?,
        },
        (TodoKind::DaemonMissing, ActionKind::SettingsPromote) => {
            let step = PromoteStep::Daemon;
            (value("step")? == step.as_str()).then_some(P::SettingsPromote { step })?
        }
        // The engine takes no word on a change that the row cannot describe.
        (TodoKind::OneWayReview, ActionKind::OneWayApprove) if unread(item) => return None,
        (TodoKind::OneWayReview | TodoKind::Unhold, ActionKind::OneWayApprove) => {
            P::OneWayApprove {
                card_id: card(s, item)?.card_id.clone(),
            }
        }
        (TodoKind::OneWayReview, ActionKind::OneWayHold) => P::OneWayHold {
            card_id: card(s, item)?.card_id.clone(),
        },
        (TodoKind::Unhold, ActionKind::HoldAcceptReplan) => P::HoldAcceptReplan {
            card_id: item
                .premise_report
                .as_ref()
                .filter(|p| p.replan.is_some())?
                .card_id
                .clone(),
        },
        (TodoKind::Unhold, ActionKind::HoldRetryGroup) => P::HoldRetryGroup {
            card_ids: item.covers.clone()?,
        },
        (TodoKind::OfferingOff, ActionKind::OfferingEnable) => P::OfferingEnable {
            offering_id: item.route_off.as_ref()?.offering_id.clone(),
        },
        (TodoKind::Se4Approval, ActionKind::Se4Decide) => P::Se4Decide {
            item_id: item.item_id.clone(),
            decision: value("decision")?,
        },
        (TodoKind::PackageRequest, ActionKind::PackageDecide) => P::PackageDecide {
            request_id: item.package.as_ref()?.request_id.clone(),
            decision: value("decision")?,
        },
        _ => return None,
    })
}

/// What a key of a row does where no goal's page is open. A lookup needs the page of its goal.
pub(super) fn row_step(s: &Snapshot, row: &TodoItem, key: &str) -> Option<Step> {
    let spec = row.actions.iter().find(|a| a.key == key)?;
    if !sole_key(row, spec) {
        return None;
    }
    if let Some(text) = command(spec) {
        return Some(Step::Copy(text.into()));
    }
    let params = row_params(s, row, spec)?;
    Some(Step::Send(match params {
        // These are about the CLI or the route, whatever has become of the row (§27.5).
        P::CliRecheck { .. } | P::OfferingEnable { .. } => Box::new(Request::alone(params)),
        _ => on_row(row, params),
    }))
}

/// A diagnosis exists for a held card.
fn diagnosable(s: &Snapshot, item: &TodoItem) -> bool {
    item.kind == TodoKind::Unhold && card(s, item).is_some_and(|c| c.hold.is_some())
}

/// The engine found something hard to undo and cannot read what. A held row may only lack it
/// because an older engine sent none.
fn unread(item: &TodoItem) -> bool {
    item.kind == TodoKind::OneWayReview && item.one_way.is_empty()
}

/// Whether Enter or `y` on this row lets a change or a package in, so all of the row has to be
/// read.
pub(super) fn lets_in(item: &TodoItem) -> bool {
    use ActionKind::{HoldAcceptReplan, OneWayApprove, PackageDecide};
    let mut yes = item
        .actions
        .iter()
        .filter(|a| a.key == "enter" || a.key == "y");
    // A new plan too: only the row says that it asks for less, the question does not.
    yes.any(|a| {
        matches!(
            a.action,
            Some(HoldAcceptReplan | OneWayApprove | PackageDecide)
        )
    })
}

/// The row whose new plan Enter takes on the open diagnosis, so all of that plan has to be read.
pub(super) fn takes_plan<'a>(v: &View<'a>) -> Option<&'a TodoItem> {
    if evidence::opened(v).is_some() {
        return None;
    }
    let (row, d) = open_hold(v).zip(report(v))?;
    let chosen = answers(v, row, d).into_iter().nth(v.row)?;
    (chosen.action == ActionKind::HoldAcceptReplan).then_some(row)
}

/// The page a row's lookup opens.
fn row_page(v: &View, item: &TodoItem, spec: &ActionSpec) -> Option<String> {
    match (spec.query.as_deref()?, item.kind) {
        ("diagnosis", _) if diagnosable(v.snapshot, item) => Some(item.item_id.clone()),
        ("proof", TodoKind::M1Preview) if v.goal.preview_ready => Some(PREVIEW.into()),
        ("proof", TodoKind::ProofFailed) if item.proof.is_some() => Some(item.item_id.clone()),
        ("diff", TodoKind::M1Preview) if v.goal.preview_ready => Some(evidence::DIFF.into()),
        ("diff", TodoKind::OneWayReview) => {
            let card = &card(v.snapshot, item)?.card_id;
            Some(evidence::diff_of(Some(card), None))
        }
        _ => None,
    }
}

fn runs_row(v: &View, item: &TodoItem, spec: &ActionSpec) -> bool {
    if !sole_key(item, spec) {
        return false;
    }
    match spec.action {
        Some(_) => row_params(v.snapshot, item, spec).is_some(),
        None => row_page(v, item, spec).is_some() || command(spec).is_some(),
    }
}

/// Whether the person can decide the row here. Reading a proof or a diff decides nothing; a
/// diagnosis always holds an answer.
fn decidable(s: &Snapshot, item: &TodoItem) -> bool {
    let mut specs = item.actions.iter().filter(|spec| sole_key(item, spec));
    specs.any(|spec| match spec.action {
        Some(_) => row_params(s, item, spec).is_some(),
        None => spec.query.as_deref() == Some("diagnosis") && diagnosable(s, item),
    })
}

/// Keys of the list that mean the same whichever row is selected (§26.11).
fn page_key(key: &str) -> bool {
    matches!(key, "p" | "f" | "g" | "e" | "q" | "!")
}

/// Two actions on one key of a row name no single action, so that key does nothing. A key of
/// the page never reaches the row.
fn sole_key(item: &TodoItem, spec: &ActionSpec) -> bool {
    !page_key(&spec.key) && item.actions.iter().filter(|a| a.key == spec.key).count() == 1
}

/// The engine's own command behind a copy key. The person pastes and runs it (§26.9), so text
/// that would not look the same on the screen is no command to copy.
fn command(spec: &ActionSpec) -> Option<&str> {
    let text = spec.copy.as_ref()?.display.as_str();
    (!text.is_empty() && plain(text) == text).then_some(text)
}

/// The copy keys of this goal's preview.
fn preview_commands<'a>(v: &View<'a>) -> impl Iterator<Item = &'a ActionSpec> {
    about(v.snapshot, &v.snapshot.todo.fyi, &v.goal.goal_id)
        .filter(|row| row.kind == TodoKind::M1Preview)
        .flat_map(|row| &row.actions)
        .filter(|spec| command(spec).is_some())
}

/// One answer to a hold that this page can send.
struct Answer<'a> {
    key: &'a str,
    action: ActionKind,
    /// The route a retry takes.
    route: Option<&'a RouteOption>,
    /// `None` for the hint, the card and the note to a fix, which are written first.
    params: Option<P>,
}

/// The answers to a hold in the engine's order, one row each. The engine puts two actions on
/// `3` and on `4`, and `2` has one answer for each route. The editor opens with `v` here as on
/// the pages before the start, which leaves `3` to skipping the card.
fn answers<'a>(v: &View, row: &TodoItem, d: &'a FailureDiagnosis) -> Vec<Answer<'a>> {
    let mut all = Vec::new();
    for spec in &d.actions {
        let Some(action) = spec.action else { continue };
        let card_id = d.card_id.clone();
        let key = match action {
            ActionKind::HoldEditCard => "v",
            _ => &spec.key,
        };
        let mut add = |route, params| {
            all.push(Answer {
                key,
                action,
                route,
                params,
            });
        };
        match action {
            ActionKind::HoldAcceptReplan => {
                if let Some(params) = accepts_replan(v.snapshot, row) {
                    add(None, Some(params));
                }
            }
            ActionKind::HoldRetryHint | ActionKind::HoldEditCard => add(None, None),
            ActionKind::HoldRetryRoute => {
                for route in routes(d, spec) {
                    let params = P::HoldRetryRoute {
                        card_id: card_id.clone(),
                        offering_id: route.offering_id.clone(),
                    };
                    add(Some(route), Some(params));
                }
            }
            ActionKind::HoldSkipCard => add(None, Some(P::HoldSkipCard { card_id })),
            ActionKind::HoldOpenWorkspace => add(None, Some(P::HoldOpenWorkspace { card_id })),
            ActionKind::HoldWorkspaceDone if after_opening(d).is_none() => add(None, None),
            ActionKind::HoldAskAi => add(None, Some(P::HoldAskAi { card_id })),
            _ => {}
        }
    }
    all
}

/// Handing the folder back while it is not open: the engine then gives it the key that opens the
/// folder, as the step after that (§25.5). It is no choice yet.
fn after_opening(d: &FailureDiagnosis) -> Option<&ActionSpec> {
    let find = |action| d.actions.iter().find(|a| a.action == Some(action));
    let open = find(ActionKind::HoldOpenWorkspace)?;
    find(ActionKind::HoldWorkspaceDone).filter(|done| done.key == open.key)
}

/// The key to show beside a choice of the diagnosis, blank where it would mislead. The engine
/// may put one key on several choices: beside an answer it stands only if it runs that answer,
/// and beside a choice this page cannot run only if no other choice has it.
fn shown_key<'a>(d: &FailureDiagnosis, all: &[Answer], key: &'a str, runs: bool) -> &'a str {
    let namesakes = if runs {
        all.iter().filter(|a| a.key == key).count()
    } else {
        d.actions.iter().filter(|a| a.key == key).count()
    };
    if namesakes == 1 { key } else { " " }
}

/// The routes the engine accepts, its recommendation first (§25.5 choice 2).
fn routes<'a>(d: &'a FailureDiagnosis, spec: &ActionSpec) -> Vec<&'a RouteOption> {
    let best = d.recommended_route.as_ref();
    let is_best = |r: &RouteOption| best.is_some_and(|b| b.offering_id == r.offering_id);
    let offered = |r: &RouteOption| {
        let mut pickers = spec.params.iter().filter(|p| p.name == "offering_id");
        pickers.all(|p| p.choices.iter().any(|c| c.value == r.offering_id))
    };
    best.into_iter()
        .chain(d.routes.iter().filter(|r| !is_best(r)))
        .filter(|r| offered(r))
        .collect()
}

/// A request about the row as it was drawn.
/// A login or a step to unattended mode that a page other than the home asks for. Where a row
/// offers the same, the request is about that row, so that its version is checked.
pub(super) fn anywhere(s: &Snapshot, params: P) -> Box<Request> {
    let (action, name, value) = match &params {
        P::CredConnect { harness } => (ActionKind::CredConnect, "harness", harness.as_str()),
        P::SettingsPromote { step } => (ActionKind::SettingsPromote, "step", step.as_str()),
        _ => return Box::new(Request::alone(params)),
    };
    let mut rows = s.todo.decide_now.iter().chain(&s.todo.fyi);
    let row = rows.find(|row| {
        let mut specs = row.actions.iter().filter(|a| a.action == Some(action));
        let offered = specs.next().and_then(|spec| only(spec, name));
        row.target.is_none() && offered.is_some_and(|choice| choice.value == value)
    });
    match row {
        Some(row) => on_row(row, params),
        None => Box::new(Request::alone(params)),
    }
}

pub(super) fn on_row(row: &TodoItem, params: P) -> Box<Request> {
    Box::new(Request {
        params,
        target: row.target.clone(),
        item_id: Some(row.item_id.clone()),
        expect: Expect {
            snapshot_seq: None,
            item_version: Some(row.version),
            blueprint: None,
            merge_id: None,
        },
        diagnosed: false,
    })
}

/// A choice of the diagnosis on the page. The link binds it to that diagnosis and its row.
fn on_hold(row: &TodoItem, params: P) -> Box<Request> {
    Box::new(Request {
        diagnosed: true,
        ..*on_row(row, params)
    })
}

/// A request about the whole queue. It has no row and no target (§27.5).
fn on_queue(params: P) -> Box<Request> {
    Box::new(Request::alone(params))
}

/// Whether what a key does depends on the selected row. In a diagnosis a number names its own
/// answer.
fn by_row(v: &View, code: KeyCode) -> bool {
    if open_hold(v).is_some() {
        return code == KeyCode::Enter;
    }
    if evidence::opened(v).is_some() || open_proof(v).is_some() {
        let opens = matches!(code, KeyCode::Enter | KeyCode::Char('o'));
        return opens && (PAGE.rows)(v) > 0;
    }
    v.open != Some(MENU) && !matches!(code, KeyCode::Char('p' | 'f' | 'g' | 'e'))
}

fn key(v: &View, code: KeyCode) -> Step {
    if let Some(page) = evidence::opened(v) {
        return evidence::key(v, page, code);
    }
    if v.open == Some(MENU) {
        return menu_key(v, code);
    }
    let Some(row) = open_hold(v) else {
        let Some(proof) = open_proof(v) else {
            return list_key(v, code);
        };
        let Some(shown) = bundle(v) else {
            let unread = v.failed || v.found.is_some();
            return if code == KeyCode::Enter && unread {
                Step::Reload
            } else {
                Step::Nothing
            };
        };
        return match code {
            KeyCode::Enter | KeyCode::Char('o') => evidence::open(&shown, v.row),
            _ if matches!(proof, Proof::Failed(_)) => Step::Nothing,
            KeyCode::Char('d') => Step::Open(evidence::DIFF.into()),
            _ => {
                let name = key_name(code);
                let mut offered = preview_commands(v).filter(|s| Some(&s.key) == name.as_ref());
                match (offered.next().and_then(command), offered.next()) {
                    (Some(text), None) => Step::Copy(text.into()),
                    _ => Step::Nothing,
                }
            }
        };
    };
    let Some(d) = report(v) else {
        // The page has no answers yet: no key can mean one.
        return match code {
            KeyCode::Enter if v.failed => Step::Reload,
            _ if v.failed => Step::Nothing,
            _ => Step::Tell(T::Loading),
        };
    };
    hold_key(v, row, d, code)
}

/// What happened to this goal.
fn log_of_goal(v: &View) -> Step {
    Step::Over(Page::Events(Part {
        goal: Some(v.goal.goal_id.clone()),
        before: Vec::new(),
    }))
}

/// The other approval mode of the goal.
fn other_mode(v: &View) -> ApprovalMode {
    match v.goal.approval_mode {
        ApprovalMode::Auto => ApprovalMode::ReviewImportant,
        _ => ApprovalMode::Auto,
    }
}

/// The engine asks for its own confirmation of a mode and of giving a goal up (§27.5).
fn menu_key(v: &View, code: KeyCode) -> Step {
    let goal_id = v.goal.goal_id.clone();
    let params = match code {
        KeyCode::Char('1') => P::GoalSetApprovalMode {
            goal_id,
            mode: other_mode(v),
        },
        KeyCode::Char('2') => return log_of_goal(v),
        KeyCode::Char('3') => P::GoalCancel { goal_id },
        KeyCode::Char('4') => return Step::Over(Page::GoalModels(goal_id, None)),
        // These mean the same wherever they are pressed on the page (§26.11).
        KeyCode::Char('p' | 'f' | 'e') => return list_key(v, code),
        _ => return Step::Nothing,
    };
    Step::Send(Box::new(Request::about(&v.goal.goal_id, params)))
}

fn draw_menu(v: &View, out: &mut Lines) {
    let l = v.locale;
    out.push(Line::from(span(T::MenuTitle.text(l), GOLD)));
    let (mode, asks) = match other_mode(v) {
        ApprovalMode::Auto => (T::MenuAuto, T::MenuAutoWhat),
        _ => (T::MenuReview, T::MenuReviewWhat),
    };
    let cancel = word(l, MessageKey::ActionGoalCancelLabel);
    let events = word(l, MessageKey::ViewEvents);
    let models = word(l, MessageKey::ActionGoalSetModelsLabel);
    for (n, (name, what)) in [
        (mode.text(l), asks),
        (&events, T::MenuEventsWhat),
        (&cancel, T::MenuCancelWhat),
        (&models, T::MenuModelsWhat),
    ]
    .into_iter()
    .enumerate()
    {
        numbered(l, n, name, what, out);
    }
}

fn list_key(v: &View, code: KeyCode) -> Step {
    // `p` is always pause and resume, whichever row is selected (§26.11).
    if code == KeyCode::Char('p') {
        return pause(v.snapshot);
    }
    if code == KeyCode::Char('f') {
        return Step::Write {
            id: FEEDBACK.into(),
            title: T::AskFeedback,
            one_line: false,
            // It names the goal alone: a card that moves on must not take the text away.
            pinned: false,
            optional: false,
        };
    }
    match code {
        KeyCode::Char('g') => return Step::Open(MENU.into()),
        KeyCode::Char('e') => return log_of_goal(v),
        _ => {}
    }
    let Some(name) = key_name(code) else {
        return Step::Nothing;
    };
    let row = match entries(v).nth(v.row) {
        Some(Entry::Todo(row) | Entry::View(row) | Entry::Fyi(row)) => row,
        Some(Entry::Preview) if code == KeyCode::Enter => return Step::Open(PREVIEW.into()),
        Some(Entry::Card(card)) if code == KeyCode::Enter => {
            return peek::page_of(card).map_or(Step::Tell(T::PeekNone), Step::Over);
        }
        Some(Entry::Card(card)) if code == KeyCode::Char('w') => {
            return Step::Over(Page::CardModel(card.card_id.clone()));
        }
        Some(Entry::Recovery(goals)) if code == KeyCode::Enter => {
            return Step::Send(on_queue(P::RecoveryResume {
                goal_ids: goals.to_vec(),
            }));
        }
        _ => return Step::Nothing,
    };
    let Some(spec) = row.actions.iter().find(|a| a.key == name) else {
        return Step::Nothing;
    };
    if !runs_row(v, row, spec) {
        return Step::Tell(T::Unsupported);
    }
    if let Some(page) = row_page(v, row, spec) {
        return Step::Open(page);
    }
    if let Some(text) = command(spec) {
        return Step::Copy(text.into());
    }
    match row_params(v.snapshot, row, spec) {
        Some(params) => Step::Send(on_row(row, params)),
        None => Step::Tell(T::Unsupported),
    }
}

fn hold_key(v: &View, row: &TodoItem, d: &FailureDiagnosis, code: KeyCode) -> Step {
    if code == KeyCode::Char('r') {
        let last = d.attempts.last();
        return last.map_or(Step::Tell(T::LogNone), |a| {
            Step::Over(events::log_of(&a.attempt_id))
        });
    }
    let mut all = answers(v, row, d);
    let chosen = if code == KeyCode::Enter {
        if v.row >= all.len() {
            return Step::Nothing;
        }
        all.swap_remove(v.row)
    } else {
        let Some(name) = key_name(code) else {
            return Step::Nothing;
        };
        all.retain(|a| a.key == name);
        let other = |a: &ActionSpec| a.key == name && a.action != Some(ActionKind::HoldEditCard);
        if all.is_empty() && !d.actions.iter().any(other) {
            return Step::Nothing;
        }
        match all.len() {
            0 => return Step::Tell(T::Unsupported),
            1 => all.swap_remove(0),
            _ => return Step::Tell(T::PickAnswer),
        }
    };
    match chosen.params {
        None if chosen.action == ActionKind::HoldEditCard => Step::EditCard(d.card_id.clone()),
        None if chosen.action == ActionKind::HoldWorkspaceDone => Step::Write {
            id: NOTE.into(),
            title: T::AskNote,
            one_line: false,
            pinned: true,
            optional: true,
        },
        None => match suggested(v.locale, d) {
            Some(text) => Step::Edit {
                id: HINT.into(),
                title: T::AskHint,
                text,
            },
            None => Step::Write {
                id: HINT.into(),
                title: T::AskHint,
                one_line: false,
                pinned: true,
                optional: false,
            },
        },
        // Accepting the new plan belongs to the board row, which carries its version (§27.5).
        Some(params) if chosen.action == ActionKind::HoldAcceptReplan => {
            Step::Send(on_row(row, params))
        }
        // The engine asks for the confirmation of all of these but opening the folder (§27.5).
        Some(params) => Step::Send(on_hold(row, params)),
    }
}

/// The held card on the page, if the engine takes another specification for it.
pub(super) fn held_card<'a>(v: &View<'a>) -> Option<&'a String> {
    open_hold(v)?;
    let d = report(v)?;
    let mut actions = d.actions.iter();
    actions
        .any(|a| a.action == Some(ActionKind::HoldEditCard))
        .then_some(&d.card_id)
}

pub(super) fn replace_card(
    v: &View,
    card_json: String,
    base_hash: Option<String>,
) -> Option<Request> {
    let card_id = held_card(v)?.clone();
    let params = P::HoldEditCard {
        card_id,
        card_json,
        base_hash,
    };
    Some(*on_hold(open_hold(v)?, params))
}

/// The hint an AI suggested for this hold, marked as such, for the person to change (§25.5).
fn suggested(l: Locale, d: &FailureDiagnosis) -> Option<String> {
    let explain = d.cause_ask.as_ref()?.explain.as_ref()?;
    let hint = plain(&explain.suggested_hint.text().replace('\n', " "));
    let text = format!("{}: {hint}", T::AiBased.text(l));
    (!hint.trim().is_empty()).then(|| text.chars().take(HINT_MAX).collect())
}

fn accepts_replan(s: &Snapshot, row: &TodoItem) -> Option<P> {
    let mut offers = row
        .actions
        .iter()
        .filter(|a| a.action == Some(ActionKind::HoldAcceptReplan));
    let (Some(offer), None) = (offers.next(), offers.next()) else {
        return None;
    };
    row_params(s, row, offer)
}

fn write(v: &View, id: &str, text: String) -> Result<Request, T> {
    if id == FEEDBACK {
        let goal_id = v.goal.goal_id.clone();
        let params = P::FeedbackSubmit { goal_id, text };
        return Ok(Request::about(&v.goal.goal_id, params));
    }
    let Some((row, d)) = open_hold(v).zip(report(v)) else {
        return Err(T::NotNow);
    };
    let (action, most) = match id {
        HINT => (ActionKind::HoldRetryHint, HINT_MAX),
        NOTE => (ActionKind::HoldWorkspaceDone, P::WORKSPACE_NOTE_MAX_CHARS),
        _ => return Err(T::NotNow),
    };
    if !answers(v, row, d).iter().any(|a| a.action == action) {
        return Err(T::NotNow);
    }
    if text.chars().count() > most {
        return Err(T::TooLong);
    }
    let card_id = d.card_id.clone();
    let params = if id == NOTE {
        let note = Some(text).filter(|note| !note.is_empty());
        P::HoldWorkspaceDone { card_id, note }
    } else {
        P::HoldRetryHint {
            card_id,
            hint: text,
        }
    };
    Ok(*on_hold(row, params))
}

pub(super) fn key_name(code: KeyCode) -> Option<String> {
    match code {
        KeyCode::Enter => Some("enter".into()),
        KeyCode::Char(c) => Some(c.to_string()),
        _ => None,
    }
}

/// Pause the queue, or lift exactly that pause. A full stop has its own row and confirmation.
pub(super) fn pause(s: &Snapshot) -> Step {
    if s.engine.state == EngineState::Running {
        return Step::Send(on_queue(P::Pause {
            scope: "all".into(),
            target: None,
        }));
    }
    let mut paused = s
        .todo
        .decide_now
        .iter()
        .filter(|item| item.kind == TodoKind::ResumePause);
    match (paused.next(), paused.next()) {
        (Some(row), None)
            if row
                .actions
                .iter()
                .any(|a| a.action == Some(ActionKind::Resume)) =>
        {
            Step::Send(on_row(row, resume("all", None)))
        }
        _ => Step::Tell(T::NotNow),
    }
}

fn choice(l: Locale, key: &str, name: &str, runs: bool) -> Line<'static> {
    let mut text = format!("  {}  {name}", plain(key));
    if !runs {
        text.push_str(" · ");
        text.push_str(T::Unsupported.text(l));
    }
    Line::from(span(text, if runs { WHITE } else { MUTED }))
}

fn premise(l: Locale, p: &PremiseReport, out: &mut Lines) {
    for (title, text) in [
        (T::Premise, &p.premise),
        (T::Evidence, &p.evidence),
        (T::Proposal, &p.proposal),
    ] {
        out.push(Line::from(span(title.text(l), GOLD)));
        block(l, text, out);
    }
    if p.weakens_acceptance {
        out.push(Line::from(span(T::Weakens.text(l), RED)));
    }
    if let Some(plan) = &p.replan {
        out.push(Line::from(span(T::Replan.text(l), GOLD)));
        for card in &plan.cards {
            out.push(Line::from(span(
                format!(
                    "  {} · {}",
                    card.milestone.as_str(),
                    labelled(l, &card.title)
                ),
                TEXT,
            )));
        }
    }
}

fn draw(v: &View, out: &mut Lines) -> Focus {
    if let Some(page) = evidence::opened(v) {
        return evidence::draw(v, page, out);
    }
    if v.open == Some(MENU) {
        draw_menu(v, out);
        return None;
    }
    let Some(row) = open_hold(v) else {
        let Some(proof) = open_proof(v) else {
            return draw_list(v, out);
        };
        return draw_proof(v, &proof, out);
    };
    let l = v.locale;
    out.push(Line::from(span(notice(l, &row.title), WHITE)));
    if let Some(d) = report(v) {
        return draw_hold(v, row, d, out);
    }
    let (text, color) = if v.failed {
        (T::HoldFailed, RED)
    } else {
        (T::Loading, GOLD)
    };
    out.push(Line::from(span(text.text(l), color)));
    None
}

/// What changed in the repository of this row, in words. The names of the files are its detail.
pub(super) fn changed(l: Locale, row: &TodoItem) -> Vec<String> {
    match &row.repo_changes {
        Some(none) if none.is_empty() && row.detail.is_none() => {
            vec![T::RepoAsBefore.text(l).to_owned()]
        }
        Some(changes) => changes.iter().map(|m| notice(l, m)).collect(),
        None => Vec::new(),
    }
}

/// A row's title. Every stop of a card or a model has the same one, so what the request would
/// resume is named beside it.
fn heading(v: &View, row: &TodoItem) -> String {
    let mut text = notice(v.locale, &row.title);
    if row.kind == TodoKind::ResumeScope
        && row.repo_changes.is_none()
        && let Some(spec) = (row.actions.iter()).find(|a| a.action == Some(ActionKind::Resume))
        && let Some(P::Resume {
            target: Some(id), ..
        }) = row_params(v.snapshot, row, spec)
    {
        text.push_str(&format!(" · {}", plain(&id)));
    }
    text
}

fn draw_list(v: &View, out: &mut Lines) -> Focus {
    let (l, s) = (v.locale, v.snapshot);
    for m in &v.goal.milestones {
        out.push(Line::from(span(
            format!(
                "{}  {} {}/{} · {} {} · {} {}",
                m.milestone.as_str(),
                T::CardsMerged.text(l),
                m.merged,
                m.total,
                T::CardsRunning.text(l),
                m.running,
                T::CardsHeld.text(l),
                m.held
            ),
            if m.held > 0 { GOLD } else { TEXT },
        )));
    }
    let stage = v.goal.stage.as_ref().map(|stage| notice(l, stage));
    let left = v.goal.eta.as_ref().and_then(|eta| left(l, eta));
    let now: Vec<String> = stage.into_iter().chain(left).collect();
    if !now.is_empty() {
        out.push(Line::from(span(now.join(" · "), CODEX)));
    }
    // The engine already went on by itself (§26.6): this only says so.
    if let Some(banner) = s
        .recovery
        .as_ref()
        .filter(|b| b.cause == "restart" && b.goal_ids.contains(&v.goal.goal_id))
    {
        out.push(Line::from(span(
            format!("⟲ {} {}", T::Resumed.text(l), banner.cards_left),
            CODEX,
        )));
    }
    engine(v, out);
    feedback(v, out);
    out.push(Line::default());
    out.push(Line::from(span(T::DecideNow.text(l), GOLD)));
    let mut focus = None;
    if !entries(v).any(Entry::waits) {
        out.push(Line::from(span(T::NothingToDecide.text(l), MUTED)));
    }
    let mut group = T::DecideNow;
    for (n, entry) in entries(v).enumerate() {
        let of = match entry {
            Entry::Recovery(_) | Entry::Todo(_) => T::DecideNow,
            Entry::View(_) => T::ViewOnly,
            Entry::Preview | Entry::Fyi(_) => T::Fyi,
            // The cards have a list of their own below.
            Entry::Card(_) => break,
        };
        if of != group {
            group = of;
            title(of, l, out);
        }
        let (first, picked) = (out.len(), n == v.row);
        let name = match entry {
            Entry::Recovery(goals) => {
                format!("{} · {}", T::Interrupted.text(l), plain(&goals.join(", ")))
            }
            Entry::Todo(row) | Entry::View(row) | Entry::Fyi(row) => heading(v, row),
            Entry::Preview => T::Preview.text(l).to_owned(),
            Entry::Card(card) => plain(&card.card_id),
        };
        let mark = if picked { "▸" } else { " " };
        out.push(Line::from(span(
            format!("{mark} {name}"),
            if picked { WHITE } else { TEXT },
        )));
        if !picked {
            continue;
        }
        let enter = |key| choice(l, "enter", &word(l, key), true);
        match entry {
            Entry::Recovery(_) => out.push(enter(MessageKey::ActionRecoveryResumeLabel)),
            Entry::Preview => out.push(enter(MessageKey::ViewProof)),
            Entry::Card(_) => {}
            Entry::Todo(row) | Entry::View(row) | Entry::Fyi(row) => {
                for text in changed(l, row) {
                    out.push(Line::from(span(format!("  {text}"), GOLD)));
                }
                if let Some(detail) = &row.detail {
                    block(l, detail, out);
                }
                if let Some(text) = refused_fix(l, row) {
                    out.push(Line::from(span(format!("  {text}"), GOLD)));
                }
                if let Some(package) = &row.package {
                    let from = ecosystem_label(l, package.ecosystem);
                    out.push(Line::from(span(format!("  {from}"), TEXT)));
                    block(l, &package.reason, out);
                    if let Some(system) = &package.system {
                        on_machine(l, system, out);
                    }
                }
                if let Some(report) = &row.premise_report {
                    premise(l, report, out);
                }
                for flag in &row.one_way {
                    one_way(l, flag, None, out);
                }
                if unread(row) {
                    let text = T::OneWayUnread.text(l);
                    out.push(Line::from(span(format!("  {text}"), GOLD)));
                }
                for spec in &row.actions {
                    // Beside a choice it would promise that choice and do something else.
                    let key = if page_key(&spec.key) { " " } else { &spec.key };
                    out.push(choice(l, key, &act_name(l, spec), runs_row(v, row, spec)));
                }
            }
        }
        focus = Some((first, out.len()));
    }
    focus.or(cards(v, out))
}

/// What a yes to a package of the machine does, and why the last one did not do it (§25.5).
fn on_machine(l: Locale, system: &SystemPackage, out: &mut Lines) {
    let mut say = |text: String, color| out.push(Line::from(span(format!("  {text}"), color)));
    if let Some(failed) = &system.failed {
        say(notice(l, failed), RED);
    }
    if let Some(why) = &system.by_hand {
        say(notice(l, why), GOLD);
    }
    if let Some(command) = &system.command {
        let runs = match system.by_hand {
            None => T::SystemOrch,
            Some(_) => T::SystemYou,
        };
        say(runs.fill(l, &[("command", &plain(command))]), WHITE);
    }
    if let Some(said) = &system.said {
        block(l, said, out);
    }
}

/// Why the engine as a whole does not go on. Only a cause it names is a cause.
fn engine(v: &View, out: &mut Lines) {
    let (l, engine) = (v.locale, &v.snapshot.engine);
    let state = match engine.state {
        EngineState::Running => None,
        EngineState::Starting => Some(T::EngineStarting),
        EngineState::Paused => Some(T::EnginePaused),
        EngineState::Stopped => Some(T::EngineStopped),
        EngineState::Degraded => Some(T::EngineDegraded),
        _ => Some(T::NotGiven),
    };
    if let Some(state) = state {
        let why = match engine.paused_reason.as_deref() {
            Some("lease_lost") => T::WhyLease,
            Some("human") => T::WhyHuman,
            _ => T::NotGiven,
        };
        let text = format!("{} · {}: {}", state.text(l), T::Why.text(l), why.text(l));
        out.push(Line::from(span(text, GOLD)));
    }
    for stop in &engine.stops {
        let text = format!(
            "{}: {} {}",
            T::StopScope.text(l),
            plain(&stop.scope),
            plain(&stop.targets.join(", "))
        );
        out.push(Line::from(span(text, GOLD)));
    }
}

/// Each unfinished card: its state, the reason the engine gives, and whether it waits for the
/// person. A reason is a statement, not a request: it adds no key and no decision, and nothing
/// here promises that a card recovers.
fn cards(v: &View, out: &mut Lines) -> Focus {
    let (l, s) = (v.locale, v.snapshot);
    let above = entries(v).count() - open_cards(v).count();
    let mut focus = None;
    for (n, card) in open_cards(v).enumerate() {
        if n == 0 {
            title(T::CardsNow, l, out);
        }
        let (state, why) = standing(s, card);
        let stage = card.activity.as_ref().and_then(|line| line.stage.as_ref());
        // A stage that counts stands for the state, one that only names it again is left out.
        let counted = stage.filter(|stage| counts(card.state, stage.key));
        let picked = above + n == v.row;
        let mut text = format!(
            "{} {} {} · {}",
            if picked { "▸" } else { " " },
            plain(&card.card_id),
            labelled(l, &card.title),
            counted.map_or_else(|| state.text(l).to_owned(), |stage| notice(l, stage))
        );
        // The kind of a hold comes first, but for a hold that no worker asked for.
        let known = why.is_some_and(|why| why != T::NotGiven);
        let stall = if known {
            skipped(s, card)
        } else {
            stall(s, card)
        };
        if let Some(stall) = stall {
            text.push_str(&format!(" · {}: {}", T::Why.text(l), stall.text(l)));
        } else if let Some(why) = why {
            text.push_str(&format!(" · {}: {}", T::Why.text(l), why.text(l)));
            if why == T::HeldStrikes
                && let Some(hold) = &card.hold
            {
                text.push_str(&format!(" {}", hold.strikes));
            }
        }
        if let Some(line) = &card.activity {
            if card.state == CardState::Running {
                text.push_str(&format!(" · {}", doing(line.verb).text(l)));
                if let Some(object) = &line.object {
                    text.push_str(&format!(" {}", labelled(l, object)));
                }
            }
            if counted.is_none()
                && let Some(stage) = stage.filter(|stage| !repeats(card.state, stage.key))
            {
                text.push_str(&format!(" · {}", notice(l, stage)));
            }
        } else if card.state == CardState::Running {
            text.push_str(&format!(" · {}", T::NotGiven.text(l)));
        }
        if let Some(left) = card.eta.as_ref().and_then(|eta| left(l, eta)) {
            text.push_str(&format!(" · {left}"));
        }
        let asks = rows(s, &v.goal.goal_id).filter(|row| concerns(row, card));
        let (next, color) = asks.fold((T::NoAsk, TEXT), |next, row| {
            if decidable(s, row) {
                (T::YouDecide, GOLD)
            } else if next.0 == T::YouDecide {
                next
            } else {
                (T::SeeOnly, GOLD)
            }
        });
        text.push_str(&format!(" · {}", next.text(l)));
        if let Some(name) = card.model.as_ref().and_then(model_name) {
            text.push_str(&format!(" · {name}"));
        }
        let first = out.len();
        out.push(Line::from(span(text, if picked { WHITE } else { color })));
        // The kind says what sort of hold it is, the stored words say what happened.
        if card.state == CardState::Held
            && let Some(reason) = &card.hold_reason
        {
            block(l, reason, out);
        }
        if let Some(raise) = &card.size_raised {
            out.push(Line::from(span(format!("    {}", raised(l, raise)), TEXT)));
        }
        if picked {
            let change = word(l, MessageKey::ActionCardSetModelLabel);
            for (key, does) in [("Enter", T::CardPeek.text(l)), ("w", &change)] {
                out.push(Line::from(span(format!("    {key}  {does}"), TEXT)));
            }
            focus = Some((first, out.len()));
        }
    }
    focus
}

/// Why a card is checked and judged as a larger one than it was planned (§8.3).
fn raised(l: Locale, raise: &SizeRaise) -> String {
    let [from, to] = [raise.from, raise.to].map(|size| match size {
        CardSize::Trivial => T::SizeTrivial.text(l),
        CardSize::Small => T::SizeSmall.text(l),
        CardSize::Standard => T::SizeStandard.text(l),
        CardSize::Large => T::SizeLarge.text(l),
        _ => size.as_str(),
    });
    let mut text = T::SizeRaised.fill(l, &[("from", from), ("to", to)]);
    for why in &raise.reasons {
        text.push_str(&format!(" · {}", notice(l, why)));
    }
    text
}

fn concerns(row: &TodoItem, card: &CardRow) -> bool {
    let target = row.target.as_ref();
    target.is_some_and(|t| t.kind == Kind::Card && t.id == card.card_id)
        || row
            .package
            .as_ref()
            .is_some_and(|p| p.card_id == card.card_id)
}

/// Whether this stage only names the card's state again, in whatever words of the locale.
fn repeats(state: CardState, stage: MessageKey) -> bool {
    matches!(
        (state, stage),
        (
            CardState::Checking | CardState::RedCheck,
            MessageKey::StageChecking
        ) | (CardState::Judging, MessageKey::StageJudging)
            | (CardState::Queued, MessageKey::StageQueued)
            | (CardState::Merging, MessageKey::StageMerging)
            | (CardState::WaitingEnv, MessageKey::StageWaitingEnv)
    )
}

/// Whether this stage names the card's state and how far it is.
fn counts(state: CardState, stage: MessageKey) -> bool {
    matches!(
        (state, stage),
        (CardState::Checking, MessageKey::StageCheckProgress)
            | (CardState::Judging, MessageKey::StageJudgeProgress)
    )
}

/// A card's state, and its reason where the state alone does not say it.
fn standing(s: &Snapshot, card: &CardRow) -> (T, Option<T>) {
    match card.state {
        CardState::Waiting => (T::CardWaiting, Some(T::NotGiven)),
        CardState::Ready => (T::CardReady, Some(T::NotGiven)),
        CardState::Running => (T::CardRunning, None),
        CardState::Checking => (T::CardChecking, None),
        CardState::RedCheck => (T::CardRedCheck, None),
        CardState::Judging => (T::CardJudging, None),
        CardState::Queued => (T::CardQueued, None),
        CardState::Merging => (T::CardMerging, None),
        CardState::WaitingEnv => (T::CardEnv, None),
        CardState::Stopped => {
            let mut stops = s.engine.stops.iter().filter(|stop| stop.scope == "card");
            let named = stops.any(|stop| stop.targets.contains(&card.card_id));
            (T::CardStopped, (!named).then_some(T::NotGiven))
        }
        CardState::Held => {
            let why = match card.hold.as_ref().map(|h| h.hold_kind) {
                Some(HoldKind::CardProblem) => T::HeldCard,
                Some(HoldKind::Strikes) => T::HeldStrikes,
                Some(HoldKind::Blocked) => T::HeldBlocked,
                Some(HoldKind::Infra) => T::HeldInfra,
                Some(HoldKind::Overlap) => T::HeldOverlap,
                Some(HoldKind::HumanUndo) => T::HeldUndo,
                Some(HoldKind::OneWay) => T::HeldOneWay,
                _ => T::NotGiven,
            };
            (T::CardHeld, Some(why))
        }
        _ => (T::NotGiven, None),
    }
}

fn doing(verb: ActivityVerb) -> T {
    match verb {
        ActivityVerb::Reading => T::DoReading,
        ActivityVerb::Editing => T::DoEditing,
        ActivityVerb::Testing => T::DoTesting,
        ActivityVerb::Running => T::DoCommand,
        ActivityVerb::Thinking => T::DoThinking,
        ActivityVerb::WaitingLimit => T::DoLimit,
        ActivityVerb::Retrying => T::DoRetry,
        ActivityVerb::Compacting => T::DoCompact,
        ActivityVerb::Idle => T::DoIdle,
        ActivityVerb::Checking => T::CardChecking,
        ActivityVerb::Judging => T::CardJudging,
        ActivityVerb::Merging => T::CardMerging,
        ActivityVerb::WaitingEnv => T::CardEnv,
        ActivityVerb::Proving => T::DoProof,
        ActivityVerb::PremiseReview => T::PremiseReview,
        _ => T::NotGiven,
    }
}

/// How an attempt ended. Only failed work and a failed review are the work's own failure (§5):
/// a limit, a login or the infrastructure says nothing about it. Nothing here is a success: the
/// contract's `succeeded` says that the run ended normally, also when the worker reported that
/// it was blocked, and the card is on hold.
fn ending(outcome: Outcome) -> (&'static str, T, Color) {
    match outcome {
        Outcome::Succeeded => ("–", T::EndSucceeded, TEXT),
        Outcome::TaskFail => ("✗", T::EndTaskFail, RED),
        Outcome::VerifierFail => ("✗", T::EndVerifierFail, RED),
        Outcome::VerifierError => ("–", T::EndVerifierError, GOLD),
        Outcome::QuotaExhausted => ("–", T::EndQuotaExhausted, GOLD),
        Outcome::BillingBlocked => ("–", T::EndBillingBlocked, GOLD),
        Outcome::AuthInvalid => ("–", T::EndAuthInvalid, GOLD),
        Outcome::ModelUnavailable => ("–", T::EndModelUnavailable, GOLD),
        Outcome::HarnessDrift => ("–", T::EndHarnessDrift, GOLD),
        Outcome::Transient => ("–", T::EndTransient, GOLD),
        Outcome::TimeoutInfra => ("–", T::EndTimeoutInfra, GOLD),
        Outcome::Superseded => ("–", T::EndSuperseded, GOLD),
        Outcome::CommanderCheckFail => ("–", T::EndCommanderCheckFail, GOLD),
        Outcome::ResourcePressure => ("–", T::EndResourcePressure, GOLD),
        Outcome::ResourceLeak => ("–", T::EndResourceLeak, GOLD),
        Outcome::PolicyBlock => ("–", T::EndPolicyBlock, GOLD),
        Outcome::NegativeResult => ("–", T::EndNegativeResult, GOLD),
        _ => ("–", T::NotGiven, GOLD),
    }
}

/// The newest word on each piece of feedback about this goal. Receiving it is not applying it.
fn feedback(v: &View, out: &mut Lines) {
    let sent = v.feedback.iter().filter(|f| f.goal_id == v.goal.goal_id);
    for update in sent.rev().take(3) {
        let color = match update.state {
            FeedbackState::Received => CODEX,
            FeedbackState::Applied => GEMINI,
            FeedbackState::Archived => GOLD,
        };
        out.push(Line::from(span(notice(v.locale, &update.message), color)));
    }
}

/// The proof comes first (`U51`), then the command that the person runs in another terminal.
fn draw_proof(v: &View, proof: &Proof, out: &mut Lines) -> Focus {
    let l = v.locale;
    let Some(bundle) = bundle(v) else {
        out.push(evidence::pending(v, T::ProofUnread));
        return None;
    };
    let name = format!(
        "{} · {} · {}",
        bundle.milestone.as_str(),
        T::ProofFrom.text(l),
        plain(&bundle.sha)
    );
    out.push(Line::from(span(name, GOLD)));
    if bundle.artifacts.is_empty() {
        out.push(Line::from(span(T::NoProof.text(l), GOLD)));
    }
    let mut focus = None;
    for (i, a) in bundle.artifacts.iter().enumerate() {
        let start = out.len();
        evidence::artifact(l, a, i == v.row, out);
        if i == v.row {
            focus = Some((start, out.len()));
        }
    }
    for transition in &bundle.unexercised_transitions {
        let text = format!("{}: {}", T::Unexercised.text(l), plain(transition));
        out.push(Line::from(span(text, GOLD)));
    }
    if matches!(proof, Proof::Failed(_)) {
        return focus;
    }
    for (n, spec) in preview_commands(v).enumerate() {
        if n == 0 {
            title(T::RunIt, l, out);
        }
        let text = format!("  {}", command(spec).unwrap_or_default());
        out.push(Line::from(span(text, WHITE)));
        out.push(choice(l, &spec.key, &label(l, &spec.label), true));
    }
    out.push(choice(l, "d", &word(l, MessageKey::ViewDiff), true));
    focus
}

/// A person's own fix that the engine did not take, which it tells after its checks as
/// `manual_fix#<n>:<why>` in the detail of the hold (DESIGN.md §11.2). The words are those of the
/// engine's own banner about it. A reason that this version does not know is left out.
fn refused_fix(l: Locale, row: &TodoItem) -> Option<String> {
    let detail = row.detail.as_ref()?;
    if row.kind != TodoKind::Unhold || detail.origin != TextOrigin::Engine || detail.truncated {
        return None;
    }
    let (n, why) = detail.text.strip_prefix("manual_fix#")?.split_once(':')?;
    if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut args = BTreeMap::new();
    let key = match why {
        "changed" => Some(MessageKey::ErrorConflict),
        "stopped" => Some(MessageKey::ChecksStopped),
        "full_stop" => Some(MessageKey::ChecksFullStop),
        "git_error" => Some(MessageKey::PrepareDetailGitError),
        "internal" => Some(MessageKey::ErrorInternal),
        "no_changes" => {
            args.insert("count".to_owned(), Scalar::Int(0));
            Some(MessageKey::SizeFiles)
        }
        _ => why.strip_prefix("check_failed:").map(|id| {
            args.insert("check_id".to_owned(), Scalar::Str(id.to_owned()));
            MessageKey::PrepareDetailCheckFailed
        }),
    };
    // Not the name of the action: that one is a choice on the same page.
    let mut text = format!("{} #{n} · {}", T::OwnFix.text(l), T::Rejected.text(l));
    if let Some(key) = key {
        text.push_str(&format!(" · {}", label(l, &PlainMessageRef { key, args })));
    }
    Some(text)
}

fn draw_hold(v: &View, row: &TodoItem, d: &FailureDiagnosis, out: &mut Lines) -> Focus {
    let l = v.locale;
    out.push(Line::from(span(
        format!("{} {}", T::Dependents.text(l), d.blocked_dependents),
        MUTED,
    )));
    if let Some(text) = refused_fix(l, row) {
        out.push(Line::from(span(text, GOLD)));
    }
    let plan = out.len();
    if let Some(report) = &d.premise_report {
        premise(l, report, out);
    }
    let (all, mut n, mut focus) = (answers(v, row, d), 0, None);
    let later = after_opening(d);
    for spec in d.actions.iter().filter(|spec| Some(*spec) != later) {
        let mut runs = false;
        for answer in all.iter().filter(|a| Some(a.action) == spec.action) {
            runs = true;
            let mut text = label(l, &spec.label);
            if answer.action == ActionKind::HoldOpenWorkspace
                && let Some(done) = later
            {
                let next = T::ThenDone.fill(l, &[("next", &label(l, &done.label))]);
                text.push_str(&format!(" · {next}"));
            }
            if let Some(route) = answer.route {
                text.push_str(&format!(
                    " · {} · {}",
                    notice(l, &route.label),
                    plain(&route.vendor)
                ));
                let best = d.recommended_route.as_ref();
                if best.is_some_and(|b| b.offering_id == route.offering_id) {
                    text.push_str(&format!(" · {}", T::Recommended.text(l)));
                    if let Some(why) = &d.recommended_reason {
                        text.push_str(&format!(" · {}", notice(l, why)));
                    }
                }
            }
            let (mark, color) = if n == v.row {
                // What the plan asks for belongs to the answer that takes it.
                let takes = answer.action == ActionKind::HoldAcceptReplan;
                let first = if takes { plan } else { out.len() };
                focus = Some((first, out.len() + 1));
                ("▸", WHITE)
            } else {
                (" ", TEXT)
            };
            // Enter runs the selected answer, whichever one the engine gave it to.
            let key = match answer.key {
                "enter" if n != v.row => " ",
                key => shown_key(d, &all, key, true),
            };
            let text = format!("{mark} {}  {text}", plain(key));
            out.push(Line::from(span(text, color)));
            n += 1;
        }
        if !runs {
            let key = shown_key(d, &all, &spec.key, false);
            out.push(choice(l, key, &label(l, &spec.label), false));
        }
    }
    if let Some(ActionResult::WorkspacePath {
        path,
        put_back,
        put_back_left_out,
        moved_to,
    }) = v.result
    {
        let text = format!("{}: {}", T::Workspace.text(l), plain(path));
        out.push(Line::from(span(text, GEMINI)));
        // What orch did to it before the person could look.
        let mut told = |key, count: Option<i64>, path: Option<&String>| {
            let line = MessageRef {
                key,
                args: (count.into_iter())
                    .map(|n| ("count".to_owned(), Scalar::Int(n)))
                    .collect(),
                text_args: (path.into_iter())
                    .map(|p| DisplayText::new(p.as_str(), TextOrigin::Engine))
                    .map(|p| ("path".to_owned(), p))
                    .collect(),
            };
            out.push(Line::from(span(notice(l, &line), TEXT)));
        };
        let named = put_back.as_ref().map_or(0, |files| files.len() as i64);
        let count = named + put_back_left_out.unwrap_or(0).max(0);
        if count > 0 {
            told(MessageKey::HoldWorkspacePutBack, Some(count), None);
        }
        if moved_to.is_some() {
            told(MessageKey::HoldWorkspaceMovedAside, None, moved_to.as_ref());
        }
    }
    out.push(Line::default());
    let (first, second, third) = &d.summary;
    // The engine repeats a line where it has nothing else to say of the hold.
    let mut summary = vec![first, second, third];
    summary.dedup();
    for (n, text) in summary.into_iter().enumerate() {
        let text = format!("{}. {}", n + 1, notice(l, text));
        out.push(Line::from(span(text, TEXT)));
    }
    if let Some(gate) = &d.same_gate {
        out.push(Line::from(span(notice(l, gate), GOLD)));
    }
    if let Some(ask) = &d.cause_ask {
        guess(l, ask, out);
    }
    title(T::Tries, l, out);
    for (n, attempt) in d.attempts.iter().enumerate() {
        let model = &attempt.model;
        let name = model
            .alias
            .as_ref()
            .or(model.reported.as_ref())
            .or(model.requested.as_ref())
            .unwrap_or(&model.harness);
        let (mark, end, color) = ending(attempt.outcome);
        let mut text = format!("  {mark} {}  {} · {}", n + 1, plain(name), end.text(l));
        if attempt.mode == AttemptMode::PremiseReview {
            text.push_str(&format!(" · {}", T::PremiseReview.text(l)));
        }
        for test in &attempt.failed_tests {
            text.push_str(&format!(" · {}", labelled(l, test)));
        }
        // The engine names only the first ones, which would look like all of them.
        if let Some(more) = attempt.failed_tests_left_out.filter(|n| *n > 0) {
            text.push_str(&format!(" · … +{more}"));
        }
        out.push(Line::from(span(text, color)));
    }
    missing(l, d.attempts.is_empty(), out);
    title(T::JudgeNotes, l, out);
    for note in &d.judge_notes {
        block(l, note, out);
    }
    missing(l, d.judge_notes.is_empty(), out);
    title(T::LastChange, l, out);
    for file in &d.diff.files {
        let text = format!("  {} +{} -{}", plain(&file.path), file.added, file.removed);
        out.push(Line::from(span(text, CODEX)));
        block(l, &file.hunks, out);
        if file.truncated {
            out.push(Line::from(span("  …", MUTED)));
        }
    }
    if d.diff.truncated {
        out.push(Line::from(span("  …", MUTED)));
    }
    missing(l, d.diff.files.is_empty() && !d.diff.truncated, out);
    title(T::FailureLog, l, out);
    for text in &d.log_tail {
        block(l, text, out);
    }
    missing(l, d.log_tail.is_empty(), out);
    focus
}

/// What the AI said that the person asked about this hold. It stands under a title that calls
/// it a guess. Its hint goes nowhere by itself: the person changes and sends it as the hint of
/// the hold ([`suggested`]).
fn guess(l: Locale, ask: &CauseAsk, out: &mut Lines) {
    title(T::AiGuess, l, out);
    if ask.state == CauseAskState::Asked {
        out.push(Line::from(span(T::AiAsked.text(l), MUTED)));
    }
    if let Some(failed) = &ask.failed {
        out.push(Line::from(span(notice(l, failed), GOLD)));
    }
    if let Some(explain) = &ask.explain {
        block(l, &explain.summary, out);
        out.push(Line::from(span(T::AiHint.text(l), MUTED)));
        block(l, &explain.suggested_hint, out);
    }
}

/// An empty part can mean that there was nothing or that it was not read.
fn missing(l: Locale, empty: bool, out: &mut Lines) {
    if empty {
        out.push(Line::from(span(
            format!("  {}", T::NotGiven.text(l)),
            MUTED,
        )));
    }
}

fn title(text: T, l: Locale, out: &mut Lines) {
    out.push(Line::default());
    out.push(Line::from(span(text.text(l), GOLD)));
}
