//! Screen 5: the finished goal's briefing, evidence, landing and undo (DESIGN.md §25.6).
//!
//! Nothing here sends or keeps state. The page is the snapshot plus the engine's briefing, read
//! again whenever the goal changes or a menu opens, so a choice names what is true now.
use super::{
    P, T,
    draw::{labelled, list, one_line, one_way_changes},
    evidence,
    page::{Focus, Lines, Look, Module, Request, Step, View},
    running,
};
use crate::{
    link::briefing,
    maedeup::{
        facts::product,
        mapping::{banner_text, check, draft_pr, model_name, notice, plain, vendor},
        theme::*,
    },
};
use orch_contract::{
    ActionKind, ActionSpec, Banner, Briefing, CardRow, CardState, GoalPhase as Phase, HoldKind,
    LandingStateKind, LandingTarget, Locale, MessageKey, MessageRef, ModelInfo, NoteSeverity,
    OutputBlock, ProofArtifact, Scalar, TargetRef, TodoItem, TodoKind, ids::Kind,
};
use ratatui::{crossterm::event::KeyCode, style::Color, text::Line};
use serde_json::{Value, json};

pub(super) static PAGE: Module = Module {
    claims,
    answers,
    content,
    rows: |v| match opened(v) {
        Open::Briefing => read(v).map_or(0, |b| artifacts(&b).len()),
        Open::Evidence(page) => evidence::rows(v, page),
        _ => 0,
    },
    row_name: |v, at| match opened(v) {
        Open::Briefing => artifacts(&read(v)?).get(at).map(|a| a.artifact_id.clone()),
        Open::Evidence(page) => evidence::row_name(v, page, at),
        _ => None,
    },
    query,
    stage: |_| T::Finish,
    draw,
    keys: |v| match opened(v) {
        Open::Briefing if read(v).is_none() => T::KeysRead,
        Open::Briefing if !lands(v) => T::KeysFinished,
        Open::Briefing => T::KeysFinish,
        Open::Evidence(page) => evidence::keys(page),
        Open::Landing | Open::Undo | Open::Copy => T::KeysPick,
    },
    key,
    write: |_, _, _| Err(T::NotNow),
};

const LANDING: &str = "landing";
pub(super) const UNDO: &str = "undo";
const COPY: &str = "copy";
/// The kind of the banner that says why an undo was refused.
const REFUSED_UNDO: &str = "undo";

/// What lies over the briefing.
enum Open<'a> {
    Briefing,
    Evidence(evidence::Page<'a>),
    Landing,
    Undo,
    Copy,
}

fn opened<'a>(v: &View<'a>) -> Open<'a> {
    match v.open {
        Some(LANDING) => Open::Landing,
        Some(UNDO) => Open::Undo,
        Some(COPY) => Open::Copy,
        _ if seed_only(v) => Open::Landing,
        _ => evidence::opened(v).map_or(Open::Briefing, Open::Evidence),
    }
}

/// A goal that ended with its Seed (§25.4) has no briefing. Its page is only the landing.
fn seed_only(v: &View) -> bool {
    v.goal.briefing_id.is_none() && matches!(v.goal.phase, Phase::SeedOnly | Phase::Landed)
}

/// A finished goal has this page once its briefing exists. An unread one asks for attention.
fn claims(v: &View) -> Option<T> {
    if waiting_push(v).is_some() {
        return Some(T::WaitDecision);
    }
    if seed_only(v) {
        let landed = landing_banner(v).map(|_| T::InProgress);
        return if landings(v).is_empty() {
            landed
        } else {
            Some(T::WaitSeed)
        };
    }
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

/// `2` lands the goal or answers for its push, and `x` marks its briefing as read. No other row
/// has a key here.
fn answers(v: &View, item: &TodoItem) -> bool {
    let is = |row: Option<&TodoItem>| row.is_some_and(|r| r.item_id == item.item_id);
    is(unread(v)) || is(waiting_push(v)) || (is(landing_row(v)) && !landings(v).is_empty())
}

fn landing_row<'a>(v: &View<'a>) -> Option<&'a TodoItem> {
    let goal = TargetRef::new(Kind::Goal, &v.goal.goal_id).ok()?;
    row(v, TodoKind::LandingPending, &goal)
}

/// Whether `2` has something to choose.
fn lands(v: &View) -> bool {
    waiting_push(v).is_some() || !landings(v).is_empty()
}

/// The draft PR of the goal that everyone could read and that waits for the person's approval.
/// It is answered in the place of the landing menu.
fn waiting_push<'a>(v: &View<'a>) -> Option<&'a TodoItem> {
    let goal = TargetRef::new(Kind::Goal, &v.goal.goal_id).ok()?;
    row(v, TodoKind::Se4Approval, &goal)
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
        "push": waiting_push(v),
        "unread": unread(v),
        "banner": goal_banner(v),
        "undone": undone(v),
        "found": v.json(),
        "failed": v.failed,
    })
}

fn query(v: &View) -> Option<Look> {
    if let Open::Evidence(page) = opened(v) {
        return Some(evidence::look(v, page));
    }
    let id = v.goal.briefing_id.as_ref()?;
    Some(Look::Query("briefing", json!({ "briefing_id": id })))
}

/// The briefing of exactly this goal.
fn read(v: &View) -> Option<Briefing> {
    briefing::decode(v.json()?, v.goal.briefing_id.as_deref()?)
        .filter(|b| b.goal_id.as_ref() == Some(&v.goal.goal_id))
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
    let landing = b.landing.as_ref();
    let landing = landing.filter(|l| l.target == LandingTarget::DraftPr);
    all.extend(
        landing
            .and_then(|l| l.r#ref.as_ref())
            .filter(|r| r.starts_with("https://")),
    );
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

/// Where the person can have the goal put.
enum Landing {
    Main,
    /// The branch of the goal.
    Branch,
    /// A draft PR, from the branch of the goal or from the one that the engine suggests.
    DraftPr(Option<String>),
    /// The branch that the engine suggests, because somebody moved the one of the goal.
    Other(String),
    /// The moved branch, by its name. It is free again once the person renamed or deleted it.
    Again(String),
}

/// A branch that the engine names in its word about the moved one.
fn moved_branch(v: &View, name: &str) -> Option<String> {
    let moved = landing_banner(v).filter(|m| m.key == MessageKey::BriefLandingBranchMoved)?;
    match moved.args.get(name)? {
        Scalar::Str(name) => Some(name.clone()),
        _ => None,
    }
}

/// The destinations the row offers.
fn landings(v: &View) -> Vec<Landing> {
    let specs = landing_row(v).into_iter().flat_map(|i| &i.actions);
    let mut all: Vec<_> = specs
        .filter(|a| a.action == Some(ActionKind::LandingApply))
        .flat_map(|a| &a.params)
        .filter(|p| p.name == "target")
        .flat_map(|p| &p.choices)
        .filter_map(|c| match c.value.as_str() {
            "branch" => Some(moved_branch(v, "suggest").map_or(Landing::Branch, Landing::Other)),
            "draft_pr" => Some(Landing::DraftPr(moved_branch(v, "suggest"))),
            "main" => Some(Landing::Main),
            _ => None,
        })
        .collect();
    if all.iter().any(|to| matches!(to, Landing::Other(_))) {
        all.extend(moved_branch(v, "ref").map(Landing::Again));
    }
    all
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
    if let Open::Evidence(page) = opened(v) {
        return evidence::key(v, page, code);
    }
    // An answer came, but the page can show nothing of it.
    if code == Char('r') && (v.failed || (v.found.is_some() && read(v).is_none())) {
        return Step::Reload;
    }
    match (opened(v), code) {
        // Without the briefing the page shows its loss and none of the choices.
        (Open::Landing, Char(_)) if !seed_only(v) && read(v).is_none() => Step::Nothing,
        (Open::Landing, Char(c)) if let Some(row) = waiting_push(v) => {
            let decision = match c {
                '1' => "approve",
                '2' => "reject",
                _ => return Step::Nothing,
            };
            let params = P::Se4Decide {
                item_id: row.item_id.clone(),
                decision: decision.into(),
            };
            Step::Send(running::on_row(row, params))
        }
        (Open::Landing, Char(c @ '1'..='9')) => {
            match (landings(v).into_iter().nth(pick(c)), landing_row(v)) {
                (Some(to), Some(row)) => {
                    let (target, branch) = match to {
                        Landing::Main => (LandingTarget::Main, None),
                        Landing::Branch => (LandingTarget::Branch, None),
                        Landing::DraftPr(name) => (LandingTarget::DraftPr, name),
                        // The engine picks another name for a landing that says none.
                        Landing::Other(name) | Landing::Again(name) => {
                            (LandingTarget::Branch, Some(name))
                        }
                    };
                    let mut request = Request::about(
                        &v.goal.goal_id,
                        P::LandingApply {
                            goal_id,
                            target,
                            branch,
                        },
                    );
                    // Name the row as it was drawn, so a newer one is refused.
                    request.item_id = Some(row.item_id.clone());
                    request.expect.item_version = Some(row.version);
                    Step::Send(Box::new(request))
                }
                _ => Step::Nothing,
            }
        }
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
        // These act on the selected proof, which the person may have scrolled past.
        (Open::Briefing, Enter | Char('o')) if !v.row_shown => Step::ShowRow,
        // Reading the changes does not need the briefing.
        (Open::Briefing, Char('1' | 'd')) => Step::Open(evidence::DIFF.into()),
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
        (Open::Briefing, Enter | Char('2'..='5' | 'c' | 'o' | 'u')) => {
            let Some(b) = read(v) else {
                return Step::Nothing;
            };
            match code {
                Char('5' | 'c') if !copies(&b).is_empty() => Step::Open(COPY.into()),
                Enter | Char('o') => match &b.proof {
                    Some(bundle) => evidence::open(bundle, v.row),
                    None => Step::Nothing,
                },
                Char('2') if lands(v) => Step::Open(LANDING.into()),
                Char('3') if offer(&b, ActionKind::GoalFollowup).is_some() => Step::Compose,
                Char('4' | 'u') if !undos(v, &b).is_empty() => Step::Open(UNDO.into()),
                _ => Step::Tell(T::NotNow),
            }
        }
        _ => Step::Nothing,
    }
}

fn draw(v: &View, out: &mut Lines) -> Focus {
    let l = v.locale;
    if let Open::Evidence(page) = opened(v) {
        return evidence::draw(v, page, out);
    }
    if seed_only(v) {
        out.push(Line::from(span(T::OnlySeed.text(l), TEXT)));
        if let Some(banner) = landing_banner(v) {
            out.push(Line::from(span(notice(l, banner), WHITE)));
        }
        if lands(v) {
            landing_lines(v, out);
        }
        return None;
    }
    let Some(b) = read(v) else {
        out.push(evidence::pending(v, T::BriefFailed));
        return None;
    };
    match opened(v) {
        Open::Landing => {
            landing_lines(v, out);
            none_left(l, !lands(v), out);
            None
        }
        Open::Undo => {
            heading(l, T::PickUndo, out);
            refused_undo_line(v, out);
            undone_line(l, &undone(v), out);
            let all = undos(v, &b);
            for (n, action) in all.iter().enumerate() {
                let (name, what) = if *action == ActionKind::UndoLastMerge {
                    // Its id reads like a milestone. The engine's question names the card.
                    (T::UndoLast.text(l).to_owned(), T::UndoLastWhat)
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
        _ => briefing_lines(v, &b, out),
    }
}

fn landing_lines(v: &View, out: &mut Lines) {
    let l = v.locale;
    if let Some(row) = waiting_push(v) {
        heading(l, T::PickPush, out);
        let place = row.detail.as_ref().map(|d| plain(&d.text));
        let place = format!("  {}", place.unwrap_or_default());
        out.push(Line::from(span(place, WHITE)));
        choice(l, 0, T::Publish.text(l), T::EveryoneReads, out);
        choice(l, 1, T::KeepPrivate.text(l), T::KeepPrivateWhat, out);
        return;
    }
    heading(l, T::PickLanding, out);
    let branch = T::LandBranch.text(l);
    for (n, to) in landings(v).iter().enumerate() {
        let (name, what) = match to {
            Landing::Main => (T::LandMain.text(l).into(), T::LandMainWhat),
            // Only the engine knows which branch it will be. Its question names it.
            Landing::Branch => (branch.into(), T::LandBranchWhat),
            Landing::DraftPr(name) => {
                let name = name.iter().map(|name| format!(" · {}", plain(name)));
                let name = name.fold(T::LandDraft.text(l).to_owned(), |all, n| all + &n);
                (name, T::LandDraftWhat)
            }
            Landing::Other(name) => (format!("{branch} · {}", plain(name)), T::LandBranchWhat),
            Landing::Again(name) => (format!("{branch} · {}", plain(name)), T::LandAgainWhat),
        };
        choice(l, n, &name, what, out);
    }
    draft_pr_line(v, out);
}

/// Why no draft PR can be chosen, what went wrong with the last one, or that one waits.
fn draft_pr_line(v: &View, out: &mut Lines) {
    let why = landing_row(v).and_then(draft_pr).map(|(why, _)| why);
    let line = waiting_push(v).map(|_| T::DraftWaits).or(why);
    if let Some(line) = line {
        let text = format!("  {}", line.text(v.locale));
        out.push(Line::from(span(text, GOLD)));
    }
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
        evidence::artifact(l, a, i == v.row, out);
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
        one_way_changes(l, b, v.snapshot.at, out);
    }
    results(l, b, &undone(v), out);
    outputs(l, b, out);
    heading(l, T::TrustedBase, out);
    if let Some(base) = &b.trusted_base {
        let (count, at) = (base.acceptance_count, &base.acceptance_ref);
        // The refs of Git, one for each test card, say nothing to a person.
        let tests = if at.starts_with("refs/") || at.contains(',') {
            count.to_string()
        } else {
            format!("{count} · {}", plain(at))
        };
        fact(l, T::AcceptanceTests, tests, TEXT, out);
        let none = T::NotGiven.text(l);
        fact(
            l,
            T::Checks,
            list(base.checks.iter().map(|id| check(l, id)), none),
            TEXT,
            out,
        );
        let judges = list(base.judge_vendors.iter().map(|id| vendor(l, id)), none);
        fact(l, T::Judges, judges, TEXT, out);
        for stub in &base.stubs_assumptions {
            out.push(Line::from(span(format!("  {}", notice(l, stub)), TEXT)));
        }
    } else {
        not_given(l, out);
    }
    if let Some(notes) = b.judge_notes.as_ref().filter(|notes| !notes.is_empty()) {
        heading(l, T::Remarks, out);
        for note in notes {
            let severity = match note.severity {
                NoteSeverity::High => T::RemarkHigh.text(l),
                NoteSeverity::Medium => T::RemarkMedium.text(l),
                NoteSeverity::Low => T::RemarkLow.text(l),
                _ => note.severity.as_str(),
            };
            let text = labelled(l, &note.text);
            let text = format!("  {severity} · {} · {text}", plain(&note.card_id));
            out.push(Line::from(span(text, TEXT)));
        }
    }
    if !b.amendments.is_empty() {
        heading(l, T::Amendments, out);
        // A lowered bar comes first, with what it may mean (§27.10).
        let (lowered, rest): (Vec<_>, Vec<_>) =
            b.amendments.iter().partition(|a| a.kind == "weaken");
        for a in lowered.into_iter().chain(rest) {
            let tests = list(a.tests.iter().cloned(), "");
            let text = format!(
                "  {} · {} · {tests} · {}",
                plain(&a.card_id),
                match &*a.kind {
                    "weaken" => T::AmendWeaken.text(l).into(),
                    "neutral" => T::AmendNeutral.text(l).into(),
                    "strengthen" => T::AmendStrengthen.text(l).into(),
                    kind => plain(kind),
                },
                match &*a.decided_by {
                    "human" => T::AmendHuman.text(l).into(),
                    "auto" => T::AmendAuto.text(l).into(),
                    by => plain(by),
                }
            );
            let weakens = a.kind == "weaken";
            out.push(Line::from(span(text, if weakens { GOLD } else { TEXT })));
            if weakens {
                let text = format!("    {}", T::Weakens.text(l));
                out.push(Line::from(span(text, GOLD)));
            }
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
    if let Some(size) = &b.stats.change_size {
        heading(l, T::ChangedCode, out);
        let [files, added, removed] = [size.files, size.added, size.removed].map(|n| n.to_string());
        let values = [("files", &*files), ("added", &added), ("removed", &removed)];
        let text = T::ChangeSize.fill(l, &values);
        out.push(Line::from(span(format!("  {text}"), TEXT)));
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
    // What an undo of this goal left there.
    let left = format!("remote:{}", v.goal.goal_id);
    if let Some(left) = v.snapshot.banners.iter().find(|b| b.banner_id == left) {
        let text = format!("  {}", banner_text(l, left));
        out.push(Line::from(span(text, TEXT)));
    }
    let failed = landing_row(v).and_then(draft_pr).is_some_and(|(_, f)| f);
    if failed || waiting_push(v).is_some() {
        draft_pr_line(v, out);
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

pub(super) fn choice(l: Locale, n: usize, name: &str, what: T, out: &mut Lines) {
    out.push(Line::from(span(format!("  {}  {name}", n + 1), WHITE)));
    out.push(Line::from(span(format!("     {}", what.text(l)), TEXT)));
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
    if let Some(pairs) = &s.pairs {
        let name = |m: &ModelInfo| model_name(m).unwrap_or_else(|| m.harness.clone());
        let pairs = pairs.iter().map(|pair| {
            let [maker, judge, n] = [name(&pair.maker), name(&pair.judge), pair.cards.to_string()];
            T::Pair.fill(l, &[("maker", &maker), ("judge", &judge), ("n", &n)])
        });
        fact(l, T::Pairs, list(pairs, none), TEXT, out);
    }
    let limits = s.limits.iter().map(|d| {
        let used = match d.used_pct_delta {
            None => T::NotKnown.text(l).to_owned(),
            // A small rise is not no rise.
            Some(p) if p > 0.0 && p < 1.0 => "<1%".to_owned(),
            Some(p) => format!("{p:.0}%"),
        };
        let mut name = product(&d.vendor);
        if s.limits.iter().filter(|o| o.vendor == d.vendor).count() > 1 {
            name.push_str(&format!("({})", d.account));
        }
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
                    text.push_str(&one_line(part));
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
                row_read: true,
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
