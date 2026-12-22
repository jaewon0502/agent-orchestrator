//! Screen 4 (DESIGN.md §25.5): a running goal, what it waits for, and the answers to a hold.
//!
//! The list shows the rows of "decide now" that concern the goal. Opening a held card reads its
//! diagnosis, and a key there answers the hold. Requests come from the engine's typed actions
//! and fields alone, never from the text beside them.
use super::{
    P, T,
    draw::{block, label, labelled},
    page::{Focus, Lines, Look, Module, Request, Step, View},
};
use crate::{
    link::Diagnosis,
    maedeup::{
        mapping::{notice, plain},
        theme::*,
    },
};
use orch_contract::{
    ActionKind, ActionResult, ActionSpec, AttemptMode, CardRow, CardState, EngineState, Expect,
    FailureDiagnosis, HoldBrief, HoldKind, LeaseState, Locale, MessageKey, Outcome,
    PlainMessageRef, PremiseReport, RouteOption, RunMode, Snapshot, TodoItem, TodoKind, ids::Kind,
};
use ratatui::{crossterm::event::KeyCode, text::Line};
use serde_json::{Value, json};

/// The engine's own limit for a hint (§27.10 `ParamSpec.max_len`).
const HINT_MAX: usize = 2000;
const HINT: &str = "hint";

pub(super) static PAGE: Module = Module {
    claims: |v| {
        let waits = entries(v).next().is_some();
        Some(if waits {
            T::WaitDecision
        } else {
            T::InProgress
        })
    },
    content,
    rows: |v| match open_hold(v) {
        None => entries(v).count(),
        Some(row) => report(v).map_or(0, |d| answers(v, row, d).len()),
    },
    query: |v| Some(Look::Diagnosis(Box::new(open_hold(v)?.clone()))),
    stage: |_| T::Running,
    draw,
    keys: |v| match open_hold(v) {
        None => T::KeysRunning,
        Some(_) => T::KeysHold,
    },
    key,
    write,
};

/// One line of the list.
#[derive(Clone, Copy)]
enum Entry<'a> {
    /// Goals that stopped with the screen's lease (§26.6).
    Recovery(&'a [String]),
    Todo(&'a TodoItem),
}

fn card<'a>(s: &'a Snapshot, item: &TodoItem) -> Option<&'a CardRow> {
    let target = item.target.as_ref().filter(|t| t.kind == Kind::Card)?;
    s.cards.iter().find(|c| c.card_id == target.id)
}

/// The rows to decide that concern this goal, in the engine's order. A stop without a goal
/// holds up every goal.
fn rows<'a>(s: &'a Snapshot, goal: &'a str) -> impl Iterator<Item = &'a TodoItem> {
    s.todo.decide_now.iter().filter(move |item| {
        let of = |kind| {
            item.target
                .as_ref()
                .is_some_and(|t| t.kind == kind && t.id == goal)
        };
        of(Kind::Goal)
            || card(s, item).is_some_and(|c| c.goal_id == goal)
            || item.package.as_ref().is_some_and(|p| p.goal_id == goal)
            || matches!(item.kind, TodoKind::ResumeAll | TodoKind::ResumePause)
            || (item.kind == TodoKind::ResumeScope && item.target.is_none())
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
    recovery(v.snapshot, &v.goal.goal_id)
        .map(Entry::Recovery)
        .into_iter()
        .chain(rows(v.snapshot, &v.goal.goal_id).map(Entry::Todo))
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
/// request depends on them.
fn content(v: &View) -> Value {
    let s = v.snapshot;
    let holds: Vec<(&str, &Option<HoldBrief>)> = s
        .cards
        .iter()
        .filter(|c| c.goal_id == v.goal.goal_id && c.state == CardState::Held)
        .map(|c| (c.card_id.as_str(), &c.hold))
        .collect();
    json!({
        "rows": rows(s, &v.goal.goal_id).collect::<Vec<_>>(),
        "holds": holds,
        "state": s.engine.state,
        "paused": s.engine.paused_reason,
        "stops": s.engine.stops,
        "recovery": recovery(s, &v.goal.goal_id),
        "found": report(v),
        "failed": v.failed,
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

/// The request behind a row's action, from typed fields alone. `None` for an action that this
/// page does not run.
fn row_params(s: &Snapshot, item: &TodoItem, action: ActionKind) -> Option<P> {
    Some(match (item.kind, action) {
        (TodoKind::ResumeAll | TodoKind::ResumePause, ActionKind::Resume) => resume("all", None),
        (TodoKind::ResumeScope, ActionKind::Resume) => match &item.target {
            Some(t) if t.kind == Kind::Card => resume("card", Some(t.id.clone())),
            Some(_) => return None,
            None => untargeted_stop(s)?,
        },
        (TodoKind::ProofFailed, ActionKind::ProofRerun) => P::ProofRerun {
            bundle_id: item.proof.as_ref()?.bundle_id.clone(),
        },
        (TodoKind::ProofFailed, ActionKind::ProofFixCard) => P::ProofFixCard {
            bundle_id: item.proof.as_ref()?.bundle_id.clone(),
        },
        (TodoKind::Unhold, ActionKind::HoldAcceptReplan) => P::HoldAcceptReplan {
            card_id: item
                .premise_report
                .as_ref()
                .filter(|p| p.replan.is_some())?
                .card_id
                .clone(),
        },
        _ => return None,
    })
}

/// A diagnosis exists for a held card, except for a hard-to-undo change a person held back.
fn diagnosable(s: &Snapshot, item: &TodoItem) -> bool {
    item.kind == TodoKind::Unhold
        && card(s, item)
            .and_then(|c| c.hold.as_ref())
            .is_some_and(|h| h.hold_kind != HoldKind::OneWay)
}

fn runs_row(s: &Snapshot, item: &TodoItem, spec: &ActionSpec) -> bool {
    match (spec.action, spec.query.as_deref()) {
        (Some(action), _) => row_params(s, item, action).is_some(),
        (None, Some("diagnosis")) => diagnosable(s, item),
        _ => false,
    }
}

/// One answer to a hold that this page can send.
struct Answer<'a> {
    key: &'a str,
    action: ActionKind,
    /// The route a retry takes.
    route: Option<&'a RouteOption>,
    /// `None` for the hint, which is typed first.
    params: Option<P>,
}

/// The answers to a hold in the engine's order, one row each. The engine puts two actions on
/// `3` and on `4`, and `2` has one answer for each route. Editing a card needs its current
/// file, which no query returns, and the engine does not run `hold_ask_ai`: neither is one.
fn answers<'a>(v: &View, row: &TodoItem, d: &'a FailureDiagnosis) -> Vec<Answer<'a>> {
    let mut all = Vec::new();
    for spec in &d.actions {
        let Some(action) = spec.action else { continue };
        let card_id = d.card_id.clone();
        let mut add = |route, params| {
            all.push(Answer {
                key: &spec.key,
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
            ActionKind::HoldRetryHint => add(None, None),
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
            ActionKind::HoldWorkspaceDone => add(None, Some(P::HoldWorkspaceDone { card_id })),
            _ => {}
        }
    }
    all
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
fn on_row(row: &TodoItem, params: P) -> Box<Request> {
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
fn on_queue(v: &View, params: P) -> Box<Request> {
    Box::new(Request {
        target: None,
        ..Request::about(&v.goal.goal_id, params)
    })
}

fn key(v: &View, code: KeyCode) -> Step {
    let Some(row) = open_hold(v) else {
        return list_key(v, code);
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

fn list_key(v: &View, code: KeyCode) -> Step {
    // `p` is always pause and resume, whichever row is selected (§26.11).
    if code == KeyCode::Char('p') {
        return pause(v);
    }
    let Some(name) = key_name(code) else {
        return Step::Nothing;
    };
    let row = match entries(v).nth(v.row) {
        Some(Entry::Todo(row)) => row,
        Some(Entry::Recovery(goals)) if code == KeyCode::Enter => {
            return Step::Send(on_queue(
                v,
                P::RecoveryResume {
                    goal_ids: goals.to_vec(),
                },
            ));
        }
        _ => return Step::Nothing,
    };
    let mut specs = row.actions.iter().filter(|a| a.key == name);
    let Some(spec) = specs.next() else {
        return Step::Nothing;
    };
    // Two actions on one key name no single action.
    if specs.next().is_some() || !runs_row(v.snapshot, row, spec) {
        return Step::Tell(T::Unsupported);
    }
    match spec.action.and_then(|a| row_params(v.snapshot, row, a)) {
        Some(params) => Step::Send(on_row(row, params)),
        None => Step::Open(row.item_id.clone()),
    }
}

fn hold_key(v: &View, row: &TodoItem, d: &FailureDiagnosis, code: KeyCode) -> Step {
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
        if !d.actions.iter().any(|a| a.key == name) {
            return Step::Nothing;
        }
        all.retain(|a| a.key == name);
        match all.len() {
            0 => return Step::Tell(T::Unsupported),
            1 => all.swap_remove(0),
            _ => return Step::Tell(T::PickAnswer),
        }
    };
    match chosen.params {
        None => Step::Write {
            id: HINT.into(),
            title: T::AskHint,
            one_line: false,
        },
        // Accepting the new plan belongs to the board row, which carries its version (§27.5).
        Some(params) if chosen.action == ActionKind::HoldAcceptReplan => {
            Step::Send(on_row(row, params))
        }
        // The engine asks for the confirmation of all of these but opening the folder (§27.5).
        Some(params) => Step::Send(on_hold(row, params)),
    }
}

fn accepts_replan(s: &Snapshot, row: &TodoItem) -> Option<P> {
    let mut offers = row
        .actions
        .iter()
        .filter(|a| a.action == Some(ActionKind::HoldAcceptReplan));
    let (Some(_), None) = (offers.next(), offers.next()) else {
        return None;
    };
    row_params(s, row, ActionKind::HoldAcceptReplan)
}

fn write(v: &View, id: &str, text: String) -> Option<Request> {
    let (row, d) = (open_hold(v)?, report(v)?);
    let offered = answers(v, row, d)
        .iter()
        .any(|a| a.action == ActionKind::HoldRetryHint);
    let params = P::HoldRetryHint {
        card_id: d.card_id.clone(),
        hint: text,
    };
    let fits = matches!(&params, P::HoldRetryHint { hint, .. } if hint.chars().count() <= HINT_MAX);
    (id == HINT && offered && fits).then(|| *on_hold(row, params))
}

fn key_name(code: KeyCode) -> Option<String> {
    match code {
        KeyCode::Enter => Some("enter".into()),
        KeyCode::Char(c) => Some(c.to_string()),
        _ => None,
    }
}

/// Pause the queue, or lift exactly that pause. A full stop has its own row and confirmation.
fn pause(v: &View) -> Step {
    let s = v.snapshot;
    if s.engine.state == EngineState::Running {
        return Step::Send(on_queue(
            v,
            P::Pause {
                scope: "all".into(),
                target: None,
            },
        ));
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

fn choice(l: Locale, key: &str, spec: &PlainMessageRef, runs: bool) -> Line<'static> {
    let mut text = format!("  {}  {}", plain(key), label(l, spec));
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
    let Some(row) = open_hold(v) else {
        return draw_list(v, out);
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
    out.push(Line::default());
    out.push(Line::from(span(T::DecideNow.text(l), GOLD)));
    let mut focus = None;
    let start = out.len();
    for (n, entry) in entries(v).enumerate() {
        let (first, picked) = (out.len(), n == v.row);
        let title = match entry {
            Entry::Recovery(goals) => {
                format!("{} · {}", T::Interrupted.text(l), plain(&goals.join(", ")))
            }
            Entry::Todo(row) => notice(l, &row.title),
        };
        let mark = if picked { "▸" } else { " " };
        out.push(Line::from(span(
            format!("{mark} {title}"),
            if picked { WHITE } else { TEXT },
        )));
        if !picked {
            continue;
        }
        match entry {
            Entry::Recovery(_) => {
                let label = PlainMessageRef {
                    key: MessageKey::ActionRecoveryResumeLabel,
                    args: Default::default(),
                };
                out.push(choice(l, "enter", &label, true));
            }
            Entry::Todo(row) => {
                if let Some(detail) = &row.detail {
                    block(l, detail, out);
                }
                if let Some(report) = &row.premise_report {
                    premise(l, report, out);
                }
                for spec in &row.actions {
                    out.push(choice(l, &spec.key, &spec.label, runs_row(s, row, spec)));
                }
            }
        }
        focus = Some((first, out.len()));
    }
    if out.len() == start {
        out.push(Line::from(span(T::NothingToDecide.text(l), MUTED)));
    }
    focus
}

fn draw_hold(v: &View, row: &TodoItem, d: &FailureDiagnosis, out: &mut Lines) -> Focus {
    let l = v.locale;
    out.push(Line::from(span(
        format!("{} {}", T::Dependents.text(l), d.blocked_dependents),
        MUTED,
    )));
    if let Some(report) = &d.premise_report {
        premise(l, report, out);
    }
    let (all, mut n, mut focus) = (answers(v, row, d), 0, None);
    for spec in &d.actions {
        let mut runs = false;
        for answer in all.iter().filter(|a| Some(a.action) == spec.action) {
            runs = true;
            let mut text = label(l, &spec.label);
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
                focus = Some((out.len(), out.len() + 1));
                ("▸", WHITE)
            } else {
                (" ", TEXT)
            };
            let text = format!("{mark} {}  {text}", plain(answer.key));
            out.push(Line::from(span(text, color)));
            n += 1;
        }
        if !runs {
            out.push(choice(l, &spec.key, &spec.label, false));
        }
    }
    if let Some(ActionResult::WorkspacePath { path }) = v.result {
        let text = format!("{}: {}", T::Workspace.text(l), plain(path));
        out.push(Line::from(span(text, GEMINI)));
    }
    out.push(Line::default());
    let (first, second, third) = &d.summary;
    for (n, text) in [first, second, third].into_iter().enumerate() {
        let text = format!("{}. {}", n + 1, notice(l, text));
        out.push(Line::from(span(text, TEXT)));
    }
    if let Some(gate) = &d.same_gate {
        out.push(Line::from(span(notice(l, gate), GOLD)));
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
        let mark = match attempt.outcome {
            Outcome::Succeeded => "✓",
            _ => "✗",
        };
        let mut text = format!("  {mark} {}  {}", n + 1, plain(name));
        if attempt.mode == AttemptMode::PremiseReview {
            text.push_str(&format!(" · {}", T::PremiseReview.text(l)));
        }
        for test in &attempt.failed_tests {
            text.push_str(&format!(" · {}", labelled(l, test)));
        }
        out.push(Line::from(span(text, TEXT)));
    }
    if !d.judge_notes.is_empty() {
        title(T::JudgeNotes, l, out);
        for note in &d.judge_notes {
            block(l, note, out);
        }
    }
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
    title(T::FailureLog, l, out);
    for text in &d.log_tail {
        block(l, text, out);
    }
    focus
}

fn title(text: T, l: Locale, out: &mut Lines) {
    out.push(Line::default());
    out.push(Line::from(span(text.text(l), GOLD)));
}
