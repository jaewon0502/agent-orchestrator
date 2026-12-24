//! Screen 5: the finished goal's briefing, evidence, landing and undo (DESIGN.md §25.6).
//!
//! Nothing here sends or keeps state. The page is the snapshot plus the engine's briefing, read
//! again whenever the goal changes or a menu opens, so a choice names what is true now.
use super::{
    P, T,
    draw::{block, label, labelled, list},
    page::{Focus, Lines, Look, Module, Request, Step, View},
};
use crate::{
    link::{briefing, history},
    maedeup::{
        mapping::{notice, plain},
        theme::*,
    },
};
use orch_contract::{
    ActionKind, ActionResult, ActionSpec, Banner, Briefing, CardRow, CardState, DiffFile, DiffView,
    DisplayText, GoalPhase as Phase, HoldKind, LandingStateKind, LandingTarget, Locale, MessageKey,
    MessageRef, MetricValue, OutputBlock, PlainMessageRef, ProofArtifact, ProofKind, TargetRef,
    TodoItem, TodoKind, ids::Kind,
};
use ratatui::{crossterm::event::KeyCode, style::Color, text::Line};
use serde_json::{Value, json};

pub(super) static PAGE: Module = Module {
    claims,
    answers,
    content,
    rows: |v| match opened(v) {
        Open::Briefing => read(v).map_or(0, |b| artifacts(&b).len()),
        Open::Diff(None) => diff(v).map_or(0, |d| d.files.len()),
        _ => 0,
    },
    row_name: |v, at| match opened(v) {
        Open::Briefing => artifacts(&read(v)?).get(at).map(|a| a.artifact_id.clone()),
        Open::Diff(None) => diff(v)?.files.get(at).map(|f| f.path.clone()),
        _ => None,
    },
    query,
    stage: |_| T::Finish,
    draw,
    keys: |v| match opened(v) {
        Open::Briefing if read(v).is_none() => T::KeysRead,
        Open::Briefing => T::KeysFinish,
        Open::Diff(None) => T::KeysDiff,
        Open::Proof(_) | Open::Diff(Some(_)) => T::KeysFullText,
        Open::Landing | Open::Undo | Open::Copy => T::KeysPick,
    },
    key,
    write: |_, _, _| None,
};

const LANDING: &str = "landing";
pub(super) const UNDO: &str = "undo";
const COPY: &str = "copy";
/// The kind of the banner that says why an undo was refused.
const REFUSED_UNDO: &str = "undo";
const PROOF: &str = "proof:";
const DIFF: &str = "diff";
const DIFF_FILE: &str = "diff:";

/// What lies over the briefing.
enum Open<'a> {
    Briefing,
    /// The full text of one proof.
    Proof(&'a str),
    /// The goal's changes, or those of one file.
    Diff(Option<&'a str>),
    Landing,
    Undo,
    Copy,
}

fn opened<'a>(v: &View<'a>) -> Open<'a> {
    match v.open {
        Some(LANDING) => Open::Landing,
        Some(UNDO) => Open::Undo,
        Some(COPY) => Open::Copy,
        Some(DIFF) => Open::Diff(None),
        Some(id) => match (id.strip_prefix(PROOF), id.strip_prefix(DIFF_FILE)) {
            (Some(proof), _) => Open::Proof(proof),
            (_, Some(path)) => Open::Diff(Some(path)),
            _ => Open::Briefing,
        },
        None => Open::Briefing,
    }
}

/// A finished goal has this page once its briefing exists. An unread one asks for attention.
fn claims(v: &View) -> Option<T> {
    v.goal.briefing_id.as_ref()?;
    matches!(v.goal.phase, Phase::Briefing | Phase::Landed | Phase::Done).then(|| {
        if unread(v).is_some() {
            T::WaitFinish
        } else {
            T::InProgress
        }
    })
}

/// The one row of `kind` about `target`. Two rows name no single decision.
fn row<'a>(v: &View<'a>, kind: TodoKind, target: &TargetRef) -> Option<&'a TodoItem> {
    let todo = &v.snapshot.todo;
    let mut rows = todo
        .decide_now
        .iter()
        .chain(&todo.fyi)
        .filter(|i| i.kind == kind && i.target.as_ref() == Some(target));
    let row = rows.next()?;
    rows.next().is_none().then_some(row)
}

fn unread<'a>(v: &View<'a>) -> Option<&'a TodoItem> {
    let id = v.goal.briefing_id.as_ref()?;
    row(
        v,
        TodoKind::BriefingUnread,
        &TargetRef::new(Kind::Briefing, id).ok()?,
    )
}

/// `2` lands the goal and `x` marks its briefing as read. No other row has a key here.
fn answers(v: &View, item: &TodoItem) -> bool {
    let is = |row: Option<&TodoItem>| row.is_some_and(|r| r.item_id == item.item_id);
    is(unread(v)) || (is(landing_row(v)) && !landings(v).is_empty())
}

fn landing_row<'a>(v: &View<'a>) -> Option<&'a TodoItem> {
    let goal = TargetRef::new(Kind::Goal, &v.goal.goal_id).ok()?;
    row(v, TodoKind::LandingPending, &goal)
}

fn goal_banner<'a>(v: &View<'a>) -> Option<&'a Banner> {
    let id = format!("landing:{}", v.goal.goal_id);
    v.snapshot.banners.iter().find(|b| b.banner_id == id)
}

/// The engine's word on the last landing. It is newer than the briefing and says why a branch
/// was used instead of the default one.
fn landing_banner<'a>(v: &View<'a>) -> Option<&'a MessageRef> {
    goal_banner(v)
        .filter(|b| b.kind != REFUSED_UNDO)
        .map(|b| &b.message)
}

/// Why an accepted undo was not carried out after all (§11.2). The engine puts it in the place
/// of the landing's banner, so it says nothing about the landing.
fn undo_refusal<'a>(v: &View<'a>) -> Option<&'a MessageRef> {
    goal_banner(v)
        .filter(|b| b.kind == REFUSED_UNDO)
        .map(|b| &b.message)
}

/// The cards whose merge a person undid. The briefing was written before that.
fn undone<'a>(v: &View<'a>) -> Vec<&'a str> {
    let held = |c: &&CardRow| {
        let kind = c.hold.as_ref().map(|h| h.hold_kind);
        c.goal_id == v.goal.goal_id
            && c.state == CardState::Held
            && kind == Some(HoldKind::HumanUndo)
    };
    let cards = v.snapshot.cards.iter().filter(held);
    cards.map(|c| c.card_id.as_str()).collect()
}

fn content(v: &View) -> Value {
    // A merge or an undo shows in the merged cards before the briefing is written again.
    let merged: Vec<_> = v
        .snapshot
        .cards
        .iter()
        .filter(|c| c.goal_id == v.goal.goal_id && c.state == CardState::Merged)
        .map(|c| &c.card_id)
        .collect();
    json!({
        "briefing": v.goal.briefing_id,
        "cards": [v.goal.cards_merged, v.goal.cards_total],
        "merged": merged,
        "landing": landing_row(v),
        "unread": unread(v),
        "banner": goal_banner(v),
        "undone": undone(v),
        "found": v.json(),
        "failed": v.failed,
        "follow_up": follow_up(v),
    })
}

/// The goal that the last request of this page opened.
fn follow_up<'a>(v: &View<'a>) -> Option<&'a str> {
    match v.result? {
        ActionResult::Goal { goal_id } => Some(goal_id),
        _ => None,
    }
}

fn query(v: &View) -> Option<Look> {
    match opened(v) {
        Open::Proof(id) => {
            return Some(Look::Query("proof_text", json!({ "artifact_id": id })));
        }
        Open::Diff(path) => {
            let mut args = json!({ "goal_id": v.goal.goal_id });
            if let Some(path) = path {
                args["path"] = json!(path);
            }
            return Some(Look::Query("diff", args));
        }
        _ => {}
    }
    let id = v.goal.briefing_id.as_ref()?;
    Some(Look::Query("briefing", json!({ "briefing_id": id })))
}

/// The briefing of exactly this goal.
fn read(v: &View) -> Option<Briefing> {
    briefing::decode(v.json()?, v.goal.briefing_id.as_deref()?)
        .filter(|b| b.goal_id.as_ref() == Some(&v.goal.goal_id))
}

/// The changes the open page asked for.
fn diff(v: &View) -> Option<DiffView> {
    let Open::Diff(path) = opened(v) else {
        return None;
    };
    history::decode_diff(v.json()?, path)
}

/// The full text of the open proof.
fn proof_text(v: &View) -> Option<DisplayText> {
    serde_json::from_value(v.json()?.clone()).ok()
}

/// An answer came, but the page can show nothing of it.
fn unusable(v: &View) -> bool {
    v.found.is_some()
        && match opened(v) {
            Open::Proof(_) => proof_text(v).is_none(),
            Open::Diff(_) => diff(v).is_none(),
            _ => read(v).is_none(),
        }
}

/// What the engine gave as a command or an address, never the text of a worker or a model
/// (§26.9). One that would not be copied as it is shown is left out.
fn copies(b: &Briefing) -> Vec<String> {
    let mut all = Vec::new();
    for output in &b.outputs {
        match output {
            OutputBlock::WebBlock(w) => all.extend([&w.run.display, &w.url]),
            OutputBlock::CliBlock(c) => all.push(&c.run.display),
            OutputBlock::LibraryBlock(l) => {
                all.extend(l.install.iter().chain([&l.test]).map(|c| &c.display));
            }
            _ => {}
        }
    }
    let offered = b.actions.iter().filter_map(|a| a.copy.as_ref());
    let proofs = artifacts(b).iter().filter_map(|a| a.command.as_ref());
    all.extend(offered.chain(proofs).map(|c| &c.display));
    let mut kept: Vec<String> = Vec::new();
    for text in all {
        if !text.trim().is_empty() && plain(text) == *text && !kept.contains(text) {
            kept.push(text.clone());
        }
    }
    // One digit picks each.
    kept.truncate(9);
    kept
}

fn artifacts(b: &Briefing) -> &[ProofArtifact] {
    b.proof.as_ref().map_or(&[], |p| &p.artifacts)
}

/// The briefing's own offer of this action. Two offers name no single one.
fn offer(b: &Briefing, action: ActionKind) -> Option<&ActionSpec> {
    let mut offers = b.actions.iter().filter(|a| a.action == Some(action));
    let one = offers.next()?;
    offers.next().is_none().then_some(one)
}

fn readable(kind: ProofKind) -> bool {
    matches!(
        kind,
        ProofKind::StateChart
            | ProofKind::CliTranscript
            | ProofKind::HttpCheck
            | ProofKind::DomCheck
    )
}

/// The destinations the row offers and the engine can carry out. It refuses a draft PR.
fn landings(v: &View) -> Vec<LandingTarget> {
    let specs = landing_row(v).into_iter().flat_map(|i| &i.actions);
    specs
        .filter(|a| a.action == Some(ActionKind::LandingApply))
        .flat_map(|a| &a.params)
        .filter(|p| p.name == "target")
        .flat_map(|p| &p.choices)
        .filter_map(|c| match c.value.as_str() {
            "branch" => Some(LandingTarget::Branch),
            "main" => Some(LandingTarget::Main),
            _ => None,
        })
        .collect()
}

fn undos(v: &View, b: &Briefing) -> Vec<ActionKind> {
    let mut all = Vec::new();
    if b.undo_merge_id.is_some() && offer(b, ActionKind::UndoLastMerge).is_some() {
        all.push(ActionKind::UndoLastMerge);
    }
    if matches!(v.goal.phase, Phase::Briefing | Phase::Landed)
        && offer(b, ActionKind::UndoGoal).is_some()
    {
        all.push(ActionKind::UndoGoal);
    }
    all
}

/// The engine asks for its own confirmation of every landing and undo (§27.5), so a choice is
/// sent at once and the question on the screen is the engine's.
fn key(v: &View, code: KeyCode) -> Step {
    use KeyCode::{Char, Enter};
    let goal_id = v.goal.goal_id.clone();
    let pick = |c: char| (c as usize) - ('1' as usize);
    if code == Char('r') && (v.failed || unusable(v)) {
        return Step::Reload;
    }
    match (opened(v), code) {
        // Without the briefing the page shows its loss and none of the choices.
        (Open::Landing, Char(_)) if read(v).is_none() => Step::Nothing,
        (Open::Landing, Char(c @ '1'..='9')) => match (landings(v).get(pick(c)), landing_row(v)) {
            (Some(&target), Some(row)) => {
                let mut request = Request::about(
                    &v.goal.goal_id,
                    P::LandingApply {
                        goal_id,
                        target,
                        branch: None,
                    },
                );
                // Name the row as it was drawn, so a newer one is refused.
                request.item_id = Some(row.item_id.clone());
                request.expect.item_version = Some(row.version);
                Step::Send(Box::new(request))
            }
            _ => Step::Nothing,
        },
        (Open::Undo, Char(c @ '1'..='9')) => {
            let Some(b) = read(v) else {
                return Step::Nothing;
            };
            match undos(v, &b).get(pick(c)) {
                Some(ActionKind::UndoLastMerge) => {
                    let params = P::UndoLastMerge {
                        goal_id: Some(goal_id.clone()),
                        repo_id: None,
                    };
                    let mut request = Request::about(&goal_id, params);
                    // The engine refuses it once another merge is the last one.
                    request.expect.merge_id = b.undo_merge_id;
                    Step::Send(Box::new(request))
                }
                Some(_) => Step::Send(Box::new(Request::about(
                    &v.goal.goal_id,
                    P::UndoGoal { goal_id },
                ))),
                None => Step::Nothing,
            }
        }
        (Open::Copy, Char(c @ '1'..='9')) => {
            let all = read(v).map_or_else(Vec::new, |b| copies(&b));
            let mut lines = Vec::new();
            draw(v, &mut lines);
            // The entries end the page, one line each.
            let at = lines.len().saturating_sub(all.len()) + pick(c);
            match all.into_iter().nth(pick(c)) {
                Some(text) => Step::CopyEntry(text, (at, at + 1)),
                None => Step::Nothing,
            }
        }
        // These act on the selected proof or file, which the person may have scrolled past.
        (Open::Briefing, Enter | Char('o')) | (Open::Diff(None), Enter) if !v.row_shown => {
            Step::ShowRow
        }
        (Open::Diff(None), Enter) => match diff(v).and_then(|d| d.files.into_iter().nth(v.row)) {
            Some(file) => Step::Open(format!("{DIFF_FILE}{}", file.path)),
            None => Step::Nothing,
        },
        // Reading the changes does not need the briefing.
        (Open::Briefing, Char('1' | 'd')) => Step::Open(DIFF.into()),
        (Open::Briefing, Char('x')) => match (unread(v), read(v)) {
            // Only what could be read can be marked as read. The row offers no such action, so
            // the request names just the briefing.
            (Some(row), Some(b)) => {
                let params = P::BriefingMarkRead {
                    briefing_id: b.briefing_id,
                };
                let mut request = Request::about(&goal_id, params);
                request.target.clone_from(&row.target);
                Step::Send(Box::new(request))
            }
            _ => Step::Tell(T::NotNow),
        },
        (Open::Briefing, Enter | Char('2'..='5' | 'c' | 'o')) => {
            let Some(b) = read(v) else {
                return Step::Nothing;
            };
            match code {
                Char('5' | 'c') if !copies(&b).is_empty() => Step::Open(COPY.into()),
                Enter | Char('o') => match artifacts(&b).get(v.row) {
                    // The engine names the file. The page has only the proof's id (§31 I5).
                    Some(a) if a.kind == ProofKind::Screenshot && a.file.is_some() => {
                        match &b.proof {
                            Some(p) => Step::Picture(Box::new(p.clone()), a.artifact_id.clone()),
                            None => Step::Nothing,
                        }
                    }
                    Some(a) if readable(a.kind) => Step::Open(format!("{PROOF}{}", a.artifact_id)),
                    Some(_) => Step::Tell(T::NoFullText),
                    None => Step::Nothing,
                },
                Char('2') if !landings(v).is_empty() => Step::Open(LANDING.into()),
                Char('3') if offer(&b, ActionKind::GoalFollowup).is_some() => Step::Send(Box::new(
                    Request::about(&v.goal.goal_id, P::GoalFollowup { goal_id }),
                )),
                Char('4') if !undos(v, &b).is_empty() => Step::Open(UNDO.into()),
                _ => Step::Tell(T::NotNow),
            }
        }
        _ => Step::Nothing,
    }
}

fn draw(v: &View, out: &mut Lines) -> Focus {
    let l = v.locale;
    let pending = |failed: T| {
        let (text, color) = if v.failed || v.found.is_some() {
            (failed, RED)
        } else {
            (T::BriefLoading, GOLD)
        };
        Line::from(span(text.text(l), color))
    };
    if let Open::Proof(_) = opened(v) {
        heading(l, T::FullText, out);
        match proof_text(v) {
            Some(text) => block(l, &text, out),
            None => out.push(pending(T::TextFailed)),
        }
        return None;
    }
    if let Open::Diff(path) = opened(v) {
        heading(l, T::DiffTitle, out);
        let Some(d) = diff(v) else {
            out.push(pending(T::DiffFailed));
            return None;
        };
        return changes(l, &d, v.row, path.is_some(), out);
    }
    let Some(b) = read(v) else {
        out.push(pending(T::BriefFailed));
        return None;
    };
    match opened(v) {
        Open::Landing => {
            heading(l, T::PickLanding, out);
            let all = landings(v);
            for (n, target) in all.iter().enumerate() {
                // Only the engine knows which branch it will be. Its question names it.
                let (name, what) = match target {
                    LandingTarget::Main => (T::LandMain, T::LandMainWhat),
                    _ => (T::LandBranch, T::LandBranchWhat),
                };
                choice(l, n, name.text(l), what, out);
            }
            none_left(l, all.is_empty(), out);
            None
        }
        Open::Undo => {
            heading(l, T::PickUndo, out);
            refused_undo_line(v, out);
            undone_line(l, &undone(v), out);
            let all = undos(v, &b);
            for (n, action) in all.iter().enumerate() {
                let (name, what) = if *action == ActionKind::UndoLastMerge {
                    let merge = b.undo_merge_id.as_deref().unwrap_or("");
                    (plain(merge), T::UndoLastWhat)
                } else {
                    let (goal, merges) = (plain(&v.goal.goal_id), b.stats.merges);
                    let name = format!("{goal} · {} {merges}", T::Merges.text(l));
                    (name, T::UndoGoalWhat)
                };
                choice(l, n, &name, what, out);
            }
            none_left(l, all.is_empty(), out);
            None
        }
        Open::Copy => {
            heading(l, T::PickCopy, out);
            let all = copies(&b);
            for (n, text) in all.iter().enumerate() {
                out.push(Line::from(span(format!("  {}  {text}", n + 1), WHITE)));
            }
            none_left(l, all.is_empty(), out);
            None
        }
        _ => {
            if let Some(goal) = follow_up(v) {
                let name = PlainMessageRef {
                    key: MessageKey::ActionGoalFollowupLabel,
                    args: Default::default(),
                };
                let text = format!("{} · {}", label(l, &name), plain(goal));
                out.push(Line::from(span(text, WHITE)));
            }
            briefing_lines(v, &b, out)
        }
    }
}

/// The files, and the text of the selected one. All of them at once would hide the list.
fn changes(l: Locale, d: &DiffView, row: usize, single: bool, out: &mut Lines) -> Focus {
    let sum = |of: fn(&DiffFile) -> i64| d.files.iter().map(of).sum::<i64>();
    out.push(Line::from(span(
        format!(
            "  {} → {} · {} {} · +{} −{}",
            plain(&d.base_short),
            plain(&d.head_short),
            T::DiffFiles.text(l),
            d.files.len(),
            sum(|f| f.added),
            sum(|f| f.removed)
        ),
        MUTED,
    )));
    if d.truncated {
        out.push(Line::from(span(format!("  {}", T::DiffCut.text(l)), GOLD)));
    }
    if d.files.is_empty() {
        out.push(Line::from(span(
            format!("  {}", T::DiffEmpty.text(l)),
            TEXT,
        )));
    }
    let mut focus = None;
    for (i, file) in d.files.iter().enumerate() {
        let selected = i == row;
        let start = out.len();
        out.push(Line::from(span(
            format!(
                "{} {} · {} · +{} −{}",
                if selected { "▸" } else { " " },
                plain(&file.path),
                plain(&file.status),
                file.added,
                file.removed
            ),
            if selected { WHITE } else { TEXT },
        )));
        if !selected {
            continue;
        }
        focus = Some((start, out.len()));
        if file.hunks.text.is_empty() {
            let why = if file.truncated {
                T::DiffCut
            } else {
                T::DiffNoText
            };
            out.push(Line::from(span(format!("  {}", why.text(l)), GOLD)));
        } else {
            block(l, &file.hunks, out);
        }
    }
    // One file has no other row to select, so its text scrolls freely.
    focus.filter(|_| !single)
}

/// The checks of an undo can end minutes after the engine took it, so its page says what came of
/// it: the reason of a refusal, or the cards it put on hold.
fn refused_undo_line(v: &View, out: &mut Lines) {
    if let Some(why) = undo_refusal(v) {
        let l = v.locale;
        let text = format!("  {} · {}", T::Rejected.text(l), notice(l, why));
        out.push(Line::from(span(text, RED)));
    }
}

fn undone_line(l: Locale, cards: &[&str], out: &mut Lines) {
    if !cards.is_empty() {
        let cards = list(cards.iter().map(|&card| card.to_owned()), "");
        let text = format!("  {} · {cards}", T::HeldUndo.text(l));
        out.push(Line::from(span(text, GOLD)));
    }
}

/// The briefing is written before the landing, and nothing writes it again after it.
fn landed_since(v: &View, b: &Briefing) -> bool {
    let state = b.landing.as_ref().map(|landing| landing.state);
    v.goal.phase == Phase::Landed && state != Some(LandingStateKind::Landed)
}

fn none_left(l: Locale, empty: bool, out: &mut Lines) {
    if empty {
        out.push(Line::from(span(T::NotNow.text(l), GOLD)));
    }
}

/// The order of `U51`: the proof first, the change to the person's own repository last.
fn briefing_lines(v: &View, b: &Briefing, out: &mut Lines) -> Focus {
    let l = v.locale;
    let mut focus = None;
    heading(l, T::Proofs, out);
    if artifacts(b).is_empty() {
        out.push(Line::from(span(T::NoProof.text(l), GOLD)));
    }
    for (i, a) in artifacts(b).iter().enumerate() {
        let start = out.len();
        artifact(l, a, i == v.row, out);
        if i == v.row {
            focus = Some((start, out.len()));
        }
    }
    if let Some(p) = b
        .proof
        .as_ref()
        .filter(|p| !p.unexercised_transitions.is_empty())
    {
        let rows = p.unexercised_transitions.iter().cloned();
        fact(l, T::Unexercised, list(rows, ""), GOLD, out);
    }

    heading(l, T::OneWayChanges, out);
    if b.one_way.is_empty() {
        // The engine may not have looked (§25.6), so an empty list is no promise.
        not_given(l, out);
    } else {
        for flag in &b.one_way {
            out.push(Line::from(span(
                format!("  {}", notice(l, &flag.why)),
                GOLD,
            )));
            let paths = list(flag.paths.iter().cloned(), T::None.text(l));
            out.push(Line::from(span(format!("    {paths}"), TEXT)));
            out.push(Line::from(span(
                format!("    {}", notice(l, &flag.undo)),
                TEXT,
            )));
            if let Some(note) = &flag.judge_note {
                out.push(Line::from(span(format!("    {}", labelled(l, note)), TEXT)));
            }
        }
    }
    results(l, b, &undone(v), out);
    outputs(l, b, out);
    heading(l, T::TrustedBase, out);
    if let Some(base) = &b.trusted_base {
        let tests = format!(
            "{} · {}",
            base.acceptance_count,
            plain(&base.acceptance_ref)
        );
        fact(l, T::AcceptanceTests, tests, TEXT, out);
        let none = T::NotGiven.text(l);
        fact(
            l,
            T::Checks,
            list(base.checks.iter().cloned(), none),
            TEXT,
            out,
        );
        let judges = list(base.judge_vendors.iter().cloned(), none);
        fact(l, T::Judges, judges, TEXT, out);
        for stub in &base.stubs_assumptions {
            out.push(Line::from(span(format!("  {}", notice(l, stub)), TEXT)));
        }
    } else {
        not_given(l, out);
    }
    if !b.amendments.is_empty() {
        heading(l, T::Amendments, out);
        for a in &b.amendments {
            let tests = list(a.tests.iter().cloned(), "");
            let text = format!(
                "  {} · {} · {tests} · {}",
                plain(&a.card_id),
                plain(&a.kind),
                plain(&a.decided_by)
            );
            out.push(Line::from(span(text, TEXT)));
        }
    }
    if !b.lessons.is_empty() || !b.idle_rules.is_empty() {
        heading(l, T::Lessons, out);
        for lesson in &b.lessons {
            let text = format!("  {} · {}", notice(l, &lesson.summary), lesson.occurrences);
            out.push(Line::from(span(text, TEXT)));
        }
        if !b.idle_rules.is_empty() {
            let rules = list(b.idle_rules.iter().cloned(), "");
            fact(l, T::IdleRules, rules, TEXT, out);
        }
    }
    heading(l, T::MyRepo, out);
    refused_undo_line(v, out);
    // The engine's banner is newer than the briefing and says why a branch was used instead.
    if let Some(banner) = landing_banner(v) {
        out.push(Line::from(span(format!("  {}", notice(l, banner)), WHITE)));
    } else if let Some(landing) = b.landing.as_ref().filter(|_| !landed_since(v, b)) {
        let state = match landing.state {
            LandingStateKind::NotLanded => T::NotLanded,
            LandingStateKind::Landing => T::LandingNow,
            LandingStateKind::Landed => T::Landed,
            LandingStateKind::Failed => T::LandFailed,
            LandingStateKind::Reverted => T::LandReverted,
            _ => T::NotKnown,
        };
        let place = landing.r#ref.as_deref().map_or(String::new(), |r| {
            format!(
                " · {} {}",
                plain(r),
                plain(landing.sha_short.as_deref().unwrap_or(""))
            )
        });
        out.push(Line::from(span(
            format!("  {}{place}", state.text(l)),
            WHITE,
        )));
    } else {
        let state = if landed_since(v, b) {
            T::Landed
        } else {
            T::NotLanded
        };
        out.push(Line::from(span(format!("  {}", state.text(l)), WHITE)));
    }
    // Shown for the person to type. The screen runs nothing (§25.6).
    for command in b.actions.iter().filter_map(|a| a.copy.as_ref()) {
        out.push(Line::from(span(
            format!("  $ {}", plain(&command.display)),
            WHITE,
        )));
    }
    focus
}

pub(super) fn heading(l: Locale, title: T, out: &mut Lines) {
    if !out.is_empty() {
        out.push(Line::default());
    }
    out.push(Line::from(span(title.text(l), GEMINI)));
}

fn not_given(l: Locale, out: &mut Lines) {
    out.push(Line::from(span(format!("  {}", T::NotGiven.text(l)), GOLD)));
}

/// What a check of an output said. No answer is not a pass.
fn checked(l: Locale, ok: Option<bool>) -> &'static str {
    match ok {
        Some(true) => T::ProofPass,
        Some(false) => T::ProofFail,
        None => T::ProofUnverified,
    }
    .text(l)
}

fn fact(l: Locale, title: T, value: String, color: Color, out: &mut Lines) {
    out.push(Line::from(vec![
        span(format!("  {}  ", title.text(l)), MUTED),
        span(value, color),
    ]));
}

fn choice(l: Locale, n: usize, name: &str, what: T, out: &mut Lines) {
    out.push(Line::from(span(format!("  {}  {name}", n + 1), WHITE)));
    out.push(Line::from(span(format!("     {}", what.text(l)), TEXT)));
}

pub(super) fn artifact(l: Locale, a: &ProofArtifact, selected: bool, out: &mut Lines) {
    // A flaky or unrun proof is not a pass, whatever else it says (§25.6).
    let (mark, state, color) = match a.status.as_str() {
        _ if a.flaky => ("⚠", T::ProofFlaky, GOLD),
        "pass" => ("✓", T::ProofPass, GEMINI),
        "fail" => ("✗", T::ProofFail, RED),
        "skipped" => ("–", T::ProofNotRun, GOLD),
        _ => ("?", T::ProofUnverified, GOLD),
    };
    let point = if selected { "▸" } else { " " };
    let mut state = state.text(l).to_owned();
    if a.required {
        state.push_str(" · ");
        state.push_str(T::ProofRequired.text(l));
    }
    out.push(Line::from(vec![
        span(format!("{point} {mark} "), color),
        span(notice(l, &a.title), if selected { WHITE } else { TEXT }),
        span(format!("  · {state}"), color),
    ]));
    let (mut how, sha) = (notice(l, &a.how), plain(&a.sha));
    if !how.contains(&sha) {
        how = format!("{how} · {sha}");
    }
    out.push(Line::from(span(format!("     {how}"), MUTED)));
    if let Some(m) = &a.metric {
        metric(l, m, out);
    }
    if let Some(excerpt) = &a.excerpt {
        let first = excerpt.text.lines().next().unwrap_or("");
        let cut = excerpt.truncated || excerpt.text.lines().nth(1).is_some();
        let shown = DisplayText {
            text: first.to_owned(),
            truncated: cut,
            ..excerpt.clone()
        };
        out.push(Line::from(span(
            format!("     {}", labelled(l, &shown)),
            TEXT,
        )));
    }
}

fn metric(l: Locale, m: &MetricValue, out: &mut Lines) {
    let mut text = format!("     {} {}", plain(&m.name), m.value);
    if let Some(baseline) = m.baseline {
        // The contract does not say which direction is better, so this is no "improved".
        let beyond = (m.value - baseline).abs() > m.noise_band;
        let verdict = if beyond {
            T::BeyondNoise
        } else {
            T::WithinNoise
        };
        text.push_str(&format!(
            " · {} {baseline} · {}",
            T::Baseline.text(l),
            verdict.text(l)
        ));
    }
    text.push_str(&format!(
        " · {} ±{} · {}",
        T::NoiseBand.text(l),
        m.noise_band,
        plain(&m.fold)
    ));
    out.push(Line::from(span(text, TEXT)));
}

/// The briefing's own numbers, never corrected here.
fn percent(share: f64) -> String {
    format!("{:.0}%", share * 100.0)
}

/// `undone`: the cards of the goal whose merge was taken back since.
pub(super) fn results(l: Locale, b: &Briefing, undone: &[&str], out: &mut Lines) {
    heading(l, T::Results, out);
    let s = &b.stats;
    let minutes = match s.duration_s / 60 {
        0 => "<1".to_owned(),
        n => n.to_string(),
    };
    out.push(Line::from(span(
        format!(
            "  {} {}/{} · {} {} · {} {} · {} {}",
            T::CardsDone.text(l),
            s.cards_done,
            s.cards_total,
            T::ChecksPassed.text(l),
            s.checks_passed,
            T::Merges.text(l),
            s.merges,
            minutes,
            T::Minutes.text(l)
        ),
        TEXT,
    )));
    undone_line(l, undone, out);
    let none = T::NotGiven.text(l);
    let models = s.models.iter().map(|m| {
        // Asked for, but no CLI said that this model answered (§4.6).
        let mark = if m.confirmed {
            String::new()
        } else {
            format!(" · {}", T::ProofUnverified.text(l))
        };
        format!(
            "{} ({} {} · {} {}{mark})",
            m.label,
            T::Attempts.text(l),
            m.attempts,
            T::Verdicts.text(l),
            m.verdicts
        )
    });
    fact(l, T::ModelsUsed, list(models, none), TEXT, out);
    let limits = s.limits.iter().map(|d| {
        let used = match d.used_pct_delta {
            None => T::NotKnown.text(l).to_owned(),
            // A small rise is not no rise.
            Some(p) if p > 0.0 && p < 1.0 => "<1%".to_owned(),
            Some(p) => format!("{p:.0}%"),
        };
        let alone = s.limits.iter().filter(|o| o.vendor == d.vendor).count() == 1;
        let name = if alone { &d.vendor } else { &d.account };
        format!("{name} {used}")
    });
    fact(l, T::LimitUse, list(limits, none), TEXT, out);
    let share = &b.verify_share;
    let actual = share.actual.map_or(T::NotKnown.text(l).to_owned(), percent);
    let text = format!(
        "{} {} · {} {actual}",
        T::ShareTarget.text(l),
        percent(share.target),
        T::ShareActual.text(l)
    );
    fact(l, T::VerifyShare, text, TEXT, out);
    for item in &b.items {
        out.push(Line::from(span(
            format!("  {}", notice(l, &item.message)),
            TEXT,
        )));
    }
}

fn outputs(l: Locale, b: &Briefing, out: &mut Lines) {
    let none = T::NotGiven.text(l);
    if b.outputs.is_empty() {
        fact(l, T::TryIt, none.to_owned(), GOLD, out);
    }
    for output in &b.outputs {
        let text = match output {
            OutputBlock::WebBlock(w) => {
                let smoke = if w.smoke_ok {
                    T::SmokeOk
                } else {
                    T::SmokeFailed
                };
                format!(
                    "{} · {} · {}",
                    plain(&w.run.display),
                    plain(&w.url),
                    smoke.text(l)
                )
            }
            OutputBlock::CliBlock(c) => {
                let mut text = plain(&c.run.display);
                for part in [&c.example_stdin, &c.expect].into_iter().flatten() {
                    text.push_str(" · ");
                    // Without its line breaks two lines would read as one word.
                    let lines: Vec<_> = part.lines().map(plain).collect();
                    text.push_str(&lines.join(" ⏎ "));
                }
                text
            }
            OutputBlock::MlBlock(m) => {
                let mut text = format!(
                    "{} {} ± {}",
                    plain(&m.metric_name),
                    m.score_mean,
                    m.score_std
                );
                if let Some(baseline) = m.baseline {
                    text.push_str(&format!(" · {} {baseline}", T::Baseline.text(l)));
                }
                if m.submission_path.is_some() || m.submission_ok.is_some() {
                    let path = m.submission_path.as_deref();
                    let path = path.map_or_else(|| none.to_owned(), plain);
                    text.push_str(&format!(" · {path} {}", checked(l, m.submission_ok)));
                }
                text
            }
            OutputBlock::LibraryBlock(b) => {
                let install = b.install.iter().map(|c| c.display.clone());
                list(install.chain([b.test.display.clone()]), none)
            }
            OutputBlock::GenericBlock(g) => {
                let rows = g.artifacts.iter();
                list(
                    rows.map(|a| format!("{} {}", a.path, checked(l, a.check_ok))),
                    none,
                )
            }
            _ => continue,
        };
        fact(l, T::TryIt, text, WHITE, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orch_mock::MockEngine;

    #[test]
    fn only_rows_with_a_key_on_this_page_count_as_answerable() {
        let mut mock = MockEngine::load("s5_landing_branch").unwrap();
        mock.advance(35.0).unwrap();
        let answerable = |snapshot: &orch_contract::Snapshot| -> Vec<TodoKind> {
            let v = View {
                snapshot,
                goal: &snapshot.goals[0],
                locale: Locale::Ko,
                row: 0,
                row_shown: true,
                open: None,
                found: None,
                failed: false,
                result: None,
                feedback: &[],
            };
            let all = snapshot.todo.decide_now.iter().chain(&snapshot.todo.fyi);
            all.filter(|i| answers(&v, i)).map(|i| i.kind).collect()
        };
        let mut snapshot = mock.state().clone();
        assert!(snapshot.todo.fyi.len() > 2, "a row that is not ours");
        let ours = [TodoKind::LandingPending, TodoKind::BriefingUnread];
        assert_eq!(answerable(&snapshot), ours);

        // Without a destination that the engine can carry out, there is nothing to send.
        for row in &mut snapshot.todo.fyi {
            if row.kind == TodoKind::LandingPending {
                row.actions.clear();
            }
        }
        assert_eq!(answerable(&snapshot), ours[1..]);
        // The rows of another goal are not this page's.
        snapshot.goals[0].goal_id = "G9".into();
        snapshot.goals[0].briefing_id = Some("B9".into());
        assert!(answerable(&snapshot).is_empty());
    }
}
