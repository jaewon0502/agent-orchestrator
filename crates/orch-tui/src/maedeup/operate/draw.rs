//! Drawing for the operating screen. Every text from outside keeps its source label and loses
//! its control characters; keys and targets never come from what is drawn here.
use super::{
    Numbered, Operate, Purpose, Reading, T,
    attach::Body,
    cards::About,
    chip::Folded,
    design::{self, Fold},
    estimate, find, first_page,
    intake::{Compose, PLAYBOOKS, draft},
    mouse::cells,
    running,
    summaries::ago,
};
use crate::{
    i18n::{self, Part, source_label},
    input::Focus,
    interaction::editor::Editor,
    link::ForegroundFrame,
    maedeup::{
        mapping::{files_left_out, marked, notice, plain, playbook, route, stopped, worded},
        theme::*,
    },
};
use orch_contract::{
    ActionKind, AnswerChoice, ApprovalMode, Briefing, DisplayText, EngineState, FolderKind,
    GoalPhase as Phase, LeaseState, LimitRow, Locale, MessageKey, MessageRef, OneWayFlag,
    OneWayKind, Phase0Session, PlainMessageRef, PlanningWait, PrepareStep, Question, RunMode,
    Scalar, Snapshot, StepStatus, Violation, ids::Kind,
};
use ratatui::{
    buffer::Buffer,
    layout::{Position, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Widget, Wrap},
};
use std::{collections::BTreeMap, time::Instant};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

const MIN: (u16, u16) = (48, 15);
/// From this width on, the work of a card stands beside the home (§26, §26.3).
const BESIDE: u16 = 120;

/// A text on one line: `plain` takes line breaks out, which would join the words around them.
pub(super) fn labelled(locale: Locale, text: &DisplayText) -> String {
    let more = if text.truncated { "…" } else { "" };
    let source = source_label(locale, text.origin);
    let rows = text.text.lines().filter(|row| !row.trim().is_empty());
    let text = rows.map(plain).collect::<Vec<_>>().join(" ");
    format!("[{source}] {text}{more}")
}

/// Keep the author's line breaks, each line cleaned on its own.
pub(super) fn block(locale: Locale, text: &DisplayText, out: &mut Vec<Line<'static>>) {
    let source = source_label(locale, text.origin);
    let last = text.text.lines().count().saturating_sub(1);
    for (i, row) in text.text.lines().enumerate() {
        let head = if i == 0 {
            format!("  [{source}] ")
        } else {
            "  ".into()
        };
        let more = if i == last && text.truncated {
            "…"
        } else {
            ""
        };
        out.push(Line::from(span(
            format!("{head}{}{more}", plain(row)),
            TEXT,
        )));
    }
}

pub(super) fn label(locale: Locale, msg: &PlainMessageRef) -> String {
    let msg = PlainMessageRef {
        key: msg.key,
        args: worded(locale, &msg.args),
    };
    let Some(parts) = i18n::label(locale, &msg) else {
        return msg.key.as_str().to_owned();
    };
    parts
        .iter()
        .map(|part| match part {
            Part::Literal(text) => (*text).to_owned(),
            Part::Value(value) => plain(&i18n::format_value(value)),
            Part::Text(text) => plain(&text.text),
        })
        .collect()
}

pub(super) fn list(items: impl IntoIterator<Item = String>, none: &str) -> String {
    let joined = items.into_iter().collect::<Vec<_>>().join(", ");
    if joined.is_empty() {
        none.to_owned()
    } else {
        plain(&joined)
    }
}

/// `text` on one line. Without its line breaks two lines would read as one word.
pub(super) fn one_line(text: &str) -> String {
    let lines: Vec<_> = text.lines().map(marked).collect();
    lines.join(" ⏎ ")
}

pub(super) fn violations(locale: Locale, rows: &[Violation], out: &mut Vec<Line<'static>>) {
    if rows.is_empty() {
        return;
    }
    let title = T::Violations.text(locale);
    out.push(Line::from(span(format!("{title} {}", rows.len()), RED)));
    for v in rows {
        let text = format!(
            "  {} · {}",
            notice(locale, &v.message),
            plain(&v.field_path)
        );
        out.push(Line::from(span(text, RED)));
    }
}

fn question(
    l: Locale,
    n: usize,
    count: usize,
    q: &Question,
    selected: bool,
    out: &mut Vec<Line<'static>>,
) {
    let color = if selected { GOLD } else { MUTED };
    let mark = if selected { "▸" } else { " " };
    let state = if q.answer.is_some() {
        T::Answered
    } else {
        T::Unanswered
    };
    out.push(Line::from(vec![
        span(format!("{mark} {}/{count}  ", n + 1), color),
        span(labelled(l, &q.prompt), if selected { WHITE } else { TEXT }),
        span(format!("  · {}", state.text(l)), color),
    ]));
    let chosen = q.answer.as_ref().map(|a| a.choice);
    let row = |key: &str, text: String, choice: AnswerChoice| {
        let picked = chosen == Some(choice);
        let dot = if picked { "●" } else { "○" };
        Line::from(span(
            format!("     {dot} {key}  {text}"),
            if picked { GOLD } else { TEXT },
        ))
    };
    for o in &q.options {
        let choice = match o.n {
            1 => AnswerChoice::Opt1,
            2 => AnswerChoice::Opt2,
            3 => AnswerChoice::Opt3,
            _ => continue,
        };
        let mut text = labelled(l, &o.text);
        if o.recommended {
            text.push(' ');
            text.push_str(T::Recommended.text(l));
        }
        out.push(row(&o.n.to_string(), text, choice));
    }
    let mut free = T::FreeAnswer.text(l).to_owned();
    if let Some(text) = q.answer.as_ref().and_then(|a| a.free_text.as_ref()) {
        free.push_str(": ");
        free.push_str(&labelled(l, text));
    }
    out.push(row("4", free, AnswerChoice::Free));
    out.push(row(
        "s",
        T::AiDecides.text(l).into(),
        AnswerChoice::AiDecide,
    ));
    out.push(Line::default());
}

/// Why no route can take the next call of this goal, one row for each route (§27.7).
fn route_wait(l: Locale, wait: &PlanningWait, out: &mut Vec<Line<'static>>) {
    let title = MessageRef {
        key: MessageKey::TodoPhase0WaitingNoRouteTitle,
        args: BTreeMap::new(),
        text_args: BTreeMap::new(),
    };
    out.push(Line::from(span(notice(l, &title), GOLD)));
    let routes: Vec<_> = wait.skipped.iter().map(|s| &*s.offering_id).collect();
    for skip in &wait.skipped {
        let row = format!(
            "  {} · {}",
            route(l, &skip.offering_id, &routes),
            notice(l, &skip.reason)
        );
        out.push(Line::from(span(row, TEXT)));
    }
}

/// The repository of the goal of this session.
fn repo_of<'a>(all: &'a Snapshot, s: &Phase0Session) -> Option<&'a str> {
    let goal = all.goals.iter().find(|g| g.goal_id == s.goal_id)?;
    Some(&goal.repo_id)
}

/// A full stop. The engine calls itself paused then too, and only the stop tells them apart.
pub(super) fn all_stopped(all: &Snapshot) -> bool {
    all.engine.state == EngineState::Stopped || all.engine.stops.iter().any(|s| s.scope == "all")
}

/// What keeps a step from going on that the engine does not work on (§27.7 `running`).
#[derive(Clone, Copy, PartialEq)]
enum Rest {
    /// Its repository, until a person accepts it.
    Repo,
    /// A pause or a full stop.
    Engine,
}

/// The engine may still end the step at work, but it starts none before a person resumes.
fn rest(all: &Snapshot, s: &Phase0Session) -> Option<Rest> {
    if s.failure.is_some() || s.running.is_some() {
        return None;
    }
    let mut stops = all.engine.stops.iter().filter(|stop| stop.scope == "repo");
    let repo = repo_of(all, s);
    if repo.is_some_and(|repo| stops.any(|stop| stop.targets.iter().any(|t| t == repo))) {
        return Some(Rest::Repo);
    }
    (all.engine.state == EngineState::Paused || all_stopped(all)).then_some(Rest::Engine)
}

/// The steps without one at work: the engine leaves the last one as it was, and begins again.
fn at_rest(s: &Phase0Session) -> Phase0Session {
    let mut s = s.clone();
    for (_, status) in s.prepare.iter_mut().flat_map(|p| &mut p.steps) {
        if *status == StepStatus::Running {
            *status = StepStatus::Pending;
        }
    }
    s
}

/// What was made ready for the goal, step by step.
fn prepared(l: Locale, s: &Phase0Session, out: &mut Vec<Line<'static>>) {
    let Some(prepare) = &s.prepare else { return };
    for (step, status) in &prepare.steps {
        let name = match step {
            PrepareStep::Canonical => T::StepCanonical.text(l),
            PrepareStep::SeedTree => T::StepSeedTree.text(l),
            PrepareStep::Environment => T::StepEnvironment.text(l),
            PrepareStep::Baseline => T::StepBaseline.text(l),
            PrepareStep::SeedCommit => T::StepSeedCommit.text(l),
            PrepareStep::FolderLand => T::StepFolderLand.text(l),
            _ => step.as_str(),
        };
        let (mark, color) = match status {
            StepStatus::Ok => ("✓", GEMINI),
            StepStatus::Running => ("…", GOLD),
            StepStatus::Failed => ("✗", RED),
            StepStatus::Skipped => ("–", MUTED),
            _ => ("·", MUTED),
        };
        out.push(Line::from(span(format!("{mark} {name}"), color)));
    }
    if let Some(detail) = &prepare.failed_detail {
        out.push(Line::from(span(notice(l, detail), RED)));
    }
    if let Some(detail) = &prepare.skipped_detail {
        out.push(Line::from(span(notice(l, detail), MUTED)));
    }
    for row in &prepare.log_tail {
        block(l, row, out);
    }
}

fn progress(
    l: Locale,
    s: &Phase0Session,
    limits: &[LimitRow],
    details: bool,
    out: &mut Vec<Line<'static>>,
) {
    // Before it can start the plan is only a list of what is wrong with it.
    let starts = s.phase == Phase::Launching;
    if !starts || s.plan.is_none() {
        prepared(l, s, out);
    }
    if let Some(plan) = &s.plan {
        let estimates = estimate::plan(l, plan, limits);
        if starts {
            let [(demo, to_demo, _), (done, to_done, _), (_, limits, color)] = &estimates;
            let mut what = vec![T::BriefCards.fill(l, &[("n", &plan.cards.len().to_string())])];
            what.push(format!("{} {to_demo}", demo.text(l)));
            what.push(format!("{} {to_done}", done.text(l)));
            let first = plan.cards.iter().map(|c| c.milestone).min();
            let first = plan.cards.iter().filter(|c| Some(c.milestone) == first);
            let scope = match &s.blueprint {
                Some(bp) => {
                    what.insert(0, playbook(l, bp.playbook).to_owned());
                    design::scope(l, bp)
                }
                None => list(first.map(|c| labelled(l, &c.title)), T::None.text(l)),
            };
            design::brief(l, what.join(" · "), scope, (limits.clone(), *color), out);
            out.push(Line::default());
        }
        violations(l, &plan.violations, out);
        one_ways(l, plan.one_way.as_deref(), out);
        let mut fold = Fold {
            out,
            open: details || !starts,
            hidden: 0,
        };
        for (title, text, color) in estimates {
            let title = span(format!("{}  ", title.text(l)), MUTED);
            fold.push(false, vec![title, span(text, color)]);
        }
        for card in &plan.cards {
            // What the engine noticed about a card may need the person.
            let notes = card.notes.as_deref().unwrap_or_default();
            let title = vec![
                span(format!("{}  ", card.milestone.as_str()), GEMINI),
                span(labelled(l, &card.title), TEXT),
            ];
            fold.push(!notes.is_empty(), title);
            for note in notes {
                fold.push(true, span(format!("      {}", notice(l, note)), GOLD));
            }
            if let Some(skills) = card.skills.as_ref().filter(|s| !s.is_empty()) {
                let text = format!("      {}: {}", T::Skills.text(l), plain(&skills.join(", ")));
                fold.push(false, span(text, MUTED));
            }
        }
        if starts {
            let failed = s
                .prepare
                .as_ref()
                .is_some_and(|p| p.failed_detail.is_some());
            let mut done = Vec::new();
            prepared(l, s, &mut done);
            done.into_iter().for_each(|line| fold.push(failed, line));
            fold.end(l, 0);
        }
    }
    for action in s.failure.iter().flat_map(|menu| &menu.actions) {
        let supported = action.action.is_some_and(|a| {
            matches!(a, ActionKind::LaunchRevise | ActionKind::LaunchReplaceCards)
                || super::menu_params(a).is_some()
        });
        let mut text = format!("{}  {}", plain(&action.key), label(l, &action.label));
        if !supported {
            text.push_str(" · ");
            text.push_str(T::Unsupported.text(l));
        }
        out.push(Line::from(span(
            text,
            if supported { WHITE } else { MUTED },
        )));
    }
}

/// What a hard-to-undo change is about. `None` for a kind that this version does not know.
fn kind_name(kind: OneWayKind) -> Option<T> {
    Some(match kind {
        OneWayKind::DbMigration => T::OneWayDb,
        OneWayKind::PublicApi => T::OneWayApi,
        OneWayKind::DependencyMajor => T::OneWayDependency,
        OneWayKind::DataFormat => T::OneWayFormat,
        OneWayKind::AuthPermission => T::OneWayAccess,
        OneWayKind::DestructiveData => T::OneWayDestroys,
        OneWayKind::License => T::OneWayLicense,
        OneWayKind::CiRelease => T::OneWayRelease,
        _ => return None,
    })
}

/// One change that is hard to undo: why it is, the files it is in and the way back, and with
/// `now` when the person let it in. An approval that is not there is not known (§27.3).
pub(super) fn one_way(
    l: Locale,
    flag: &OneWayFlag,
    now: Option<f64>,
    out: &mut Vec<Line<'static>>,
) {
    let why = notice(l, &flag.why);
    let why = match kind_name(flag.kind) {
        Some(kind) => format!("  {} · {why}", kind.text(l)),
        None => format!("  {why}"),
    };
    out.push(Line::from(span(why, GOLD)));
    let mut say = |text: String| out.push(Line::from(span(format!("    {text}"), TEXT)));
    if !flag.paths.is_empty() {
        say(plain(&flag.paths.join(", ")) + &files_left_out(flag));
    }
    say(notice(l, &flag.undo));
    if let Some(note) = &flag.judge_note {
        say(labelled(l, note));
    }
    let approval = flag.approval.as_ref().filter(|a| a.by == "human");
    if let (Some(now), Some(approval)) = (now, approval) {
        let ago = ago(l, now - approval.at);
        say(T::OneWayApproved.fill(l, &[("ago", &ago)]));
    }
}

/// The hard-to-undo changes of a briefing, and how many more there are than it names.
pub(super) fn one_way_changes(l: Locale, b: &Briefing, now: f64, out: &mut Vec<Line<'static>>) {
    for flag in &b.one_way {
        one_way(l, flag, Some(now), out);
    }
    if let Some(more) = b.one_way_left_out.filter(|n| *n > 0) {
        out.push(Line::from(span(format!("  … +{more}"), GOLD)));
    }
}

/// The hard-to-undo parts of a design or a plan, before all that is easy to change (§25.2). The
/// engine says nothing where it did not look, and so does this.
pub(super) fn one_ways(l: Locale, flags: Option<&[OneWayFlag]>, out: &mut Vec<Line<'static>>) {
    let Some(flags) = flags.filter(|f| !f.is_empty()) else {
        return;
    };
    out.push(Line::from(span(T::OneWayChanges.text(l), GEMINI)));
    for flag in flags {
        one_way(l, flag, None, out);
    }
}

pub(super) fn count(lines: &[Line<'static>], width: u16) -> usize {
    Paragraph::new(lines.to_vec())
        .wrap(Wrap { trim: false })
        .line_count(width)
}

/// Where to wrap a text that may reach the right edge. ratatui lets a word end in the last
/// column with a character of two columns, as in Korean. The terminal moves such a character to
/// the next row, which covers what is there or scrolls the whole screen, and in the last row the
/// next `draw` panics on the cell after the buffer. With the last column left free it fits.
pub(super) const fn spare(a: Rect) -> Rect {
    Rect {
        width: a.width.saturating_sub(1),
        ..a
    }
}

/// Draw a wrapped text, and mark the end of one that does not fit.
fn wrapped(b: &mut Buffer, a: Rect, text: &str, color: Color) {
    let a = spare(a);
    let rows = Paragraph::new(span(text, color)).wrap(Wrap { trim: false });
    let more = rows.line_count(a.width) > a.height.into();
    rows.render(a, b);
    if more && a.width > 1 && a.height > 0 {
        let (x, y) = (a.right() - 1, a.bottom() - 1);
        // Never leave half of a wide character next to the mark.
        if b[(x - 1, y)].symbol().width() > 1 {
            b[(x - 1, y)].set_symbol(" ");
        }
        b[(x, y)].set_symbol("…").set_fg(color);
    }
}

/// A page of a goal, or one over the home, before it is laid out.
pub(super) struct Sheet {
    pub head: String,
    pub about: String,
    pub note: Option<(String, Color)>,
    pub keys: T,
    pub lines: Vec<Line<'static>>,
    /// The first line of the selected row, and the line after it.
    pub focus: Option<(usize, usize)>,
}

pub(super) fn size(bytes: usize) -> String {
    match bytes {
        0..1024 => format!("{bytes}B"),
        _ => format!("{}KB", bytes.div_ceil(1024)),
    }
}

fn phase0_stage(phase: Phase) -> T {
    match phase {
        Phase::Questioning => T::Questions,
        Phase::Blueprint => T::Blueprint,
        Phase::Preparing | Phase::PrepFailed => T::Prepare,
        Phase::Planning | Phase::Launching => T::Plan,
        _ => T::Intake,
    }
}

pub(super) fn mode_name(l: Locale, mode: ApprovalMode) -> &'static str {
    match mode {
        ApprovalMode::Auto => T::ModeAuto.text(l),
        _ => T::ModeReview.text(l),
    }
}

fn head(l: Locale, goal: &str, stage: &str, mode: ApprovalMode) -> String {
    let mode = mode_name(l, mode);
    format!("{} {} · {stage} · {mode}", T::Goal.text(l), plain(goal))
}

impl Operate {
    fn sheet(&self, l: Locale) -> Option<Sheet> {
        if let Some(compose) = &self.compose {
            self.frame.as_ref()?;
            let mut sheet = self.compose_sheet(l, compose);
            sheet.lines.splice(0..0, self.suggestion_line(l, None));
            return Some(sheet);
        }
        if !self.over.is_empty() {
            return self.over_sheet();
        }
        if let Some(s) = self.session() {
            return Some(self.phase0_sheet(l, s));
        }
        let (module, view) = self.page()?;
        let mut lines = Vec::new();
        violations(l, &self.refusals, &mut lines);
        let held = running::held_card(&view).cloned().map(About::Held);
        if held.is_some_and(|about| self.cards.keeps(&about)) {
            lines.push(Line::from(span(T::CardsKept.text(l), GOLD)));
        }
        let focus = (module.draw)(&view, &mut lines);
        Some(Sheet {
            head: head(
                l,
                &view.goal.goal_id,
                (module.stage)(&view).text(l),
                view.goal.approval_mode,
            ),
            about: labelled(l, &view.goal.title),
            note: None,
            keys: (module.keys)(&view),
            lines,
            focus,
        })
    }

    /// Whether these lines of a page module are all on the screen, or are all that is on it.
    /// If not, the page moves to them.
    pub(super) fn reach(&self, (start, stop): (usize, usize)) -> bool {
        let Some((sheet, own)) = self.sheet(self.locale()).zip(self.page()) else {
            return false;
        };
        let (offset, width, height) = self.body.get();
        let mut lines = Vec::new();
        (own.0.draw)(&own.1, &mut lines);
        // What the engine refused is listed above the module's own lines.
        let above = sheet.lines.len().saturating_sub(lines.len());
        let rows = |to: usize| count(&sheet.lines[..(above + to).min(sheet.lines.len())], width);
        let (top, bottom) = (rows(start), rows(stop));
        let below = offset + usize::from(height);
        let whole = top >= offset && bottom <= below;
        if whole || (top <= offset && bottom >= below) {
            return true;
        }
        self.scroll.set(u16::try_from(top).unwrap_or(u16::MAX));
        false
    }

    pub(super) fn compose_sheet(&self, l: Locale, compose: &Compose) -> Sheet {
        let mut lines = Vec::new();
        violations(l, &self.refusals, &mut lines);
        let mut say = |text: String, color| lines.push(Line::from(span(text, color)));
        match self.folder() {
            Some(f) => {
                // A small window has room for two lines, and the facts of the folder can fill them.
                match f.dirty_files {
                    Some(n) if n > 0 => say(format!("{} ({n})", T::FolderDirty.text(l)), GOLD),
                    None if f.kind == FolderKind::Git => {
                        say(T::FolderUncounted.text(l).into(), GOLD);
                    }
                    _ => {}
                }
                let (kind, color) = match f.kind {
                    FolderKind::Empty => (T::FolderEmpty, TEXT),
                    FolderKind::Git => (T::FolderGit, TEXT),
                    FolderKind::Plain => (T::FolderPlain, GOLD),
                    _ => (T::FolderRefused, RED),
                };
                let mut facts = vec![plain(&f.path_display), kind.text(l).to_owned()];
                facts.extend(f.default_branch.as_deref().map(plain));
                facts.extend(f.languages.iter().map(|s| plain(s)));
                say(facts.join(" · "), color);
            }
            None if self.looking() => say(T::Loading.text(l).into(), MUTED),
            None => say(T::LoadFailed.text(l).into(), RED),
        }
        let (mode, color) = match compose.mode {
            ApprovalMode::Auto => (T::StartAuto, GOLD),
            _ => (T::ModeReview, TEXT),
        };
        say(
            format!("{}  {}", T::ApprovalMode.text(l), mode.text(l)),
            color,
        );
        for file in &compose.files {
            let (head, facts, color) = match &file.body {
                Body::Ready { text, masked } => {
                    let note = if *masked { T::FileMasked.text(l) } else { "" };
                    let facts = [size(text.len()), note.to_owned()];
                    (T::Attached, facts, if *masked { GOLD } else { TEXT })
                }
                Body::OverLimit => (
                    T::NotAttached,
                    [T::FileOverLimit.text(l).into(), String::new()],
                    RED,
                ),
                Body::Unreadable => (
                    T::NotAttached,
                    [T::FileUnreadable.text(l).into(), String::new()],
                    RED,
                ),
            };
            let mut row = format!("{}  {}", head.text(l), file.name);
            for fact in facts.iter().filter(|f| !f.is_empty()) {
                row.push_str(" · ");
                row.push_str(fact);
            }
            say(row, color);
        }
        if compose.choosing {
            say(String::new(), TEXT);
            say(T::PickFolder.text(l).into(), WHITE);
            for (key, text) in [
                ("1", T::PickInit),
                ("2", T::PickSubfolder),
                ("3", T::PickCancel),
            ] {
                say(format!("  {key}  {}", text.text(l)), TEXT);
            }
        }
        Sheet {
            head: format!("{} · {}", T::NewGoal.text(l), mode_name(l, compose.mode)),
            about: String::new(),
            note: None,
            keys: T::KeysPick,
            lines,
            focus: None,
        }
    }

    /// The sentence behind the questions (§25.1). It was sent, so it is only shown.
    fn input_lines(l: Locale, s: &Phase0Session, out: &mut Vec<Line<'static>>) {
        out.push(Line::from(span(T::InputStage.text(l), WHITE)));
        block(l, &s.input_text, out);
        for a in &s.attachments {
            out.push(Line::from(span(
                format!("  {} · {} B", plain(&a.name), a.bytes),
                TEXT,
            )));
        }
        out.push(Line::from(span(plain(&s.folder.path_display), MUTED)));
    }

    fn phase0_sheet(&self, l: Locale, s: &Phase0Session) -> Sheet {
        let stage = phase0_stage(s.phase);
        let version = s
            .blueprint
            .as_ref()
            .filter(|_| s.phase == Phase::Blueprint)
            .map(|bp| format!(" v{}", bp.version))
            .unwrap_or_default();
        let mut lines = Vec::new();
        violations(l, &self.refusals, &mut lines);
        if let Some(wait) = &s.waiting {
            route_wait(l, wait, &mut lines);
        }
        let mut focus = None;
        if matches!(s.phase, Phase::Intake | Phase::Questioning) {
            self.guess(l, s, &mut lines);
        }
        match s.phase {
            Phase::Questioning if self.at_input => Self::input_lines(l, s, &mut lines),
            Phase::Questioning if !s.questions.is_empty() => {
                for (i, q) in s.questions.iter().enumerate() {
                    let start = lines.len();
                    question(l, i, s.questions.len(), q, i == self.row, &mut lines);
                    if i == self.row {
                        focus = Some((start, lines.len() - 1));
                    }
                }
                let rest = s.questions.iter().filter(|q| q.answer.is_none()).count();
                if rest > 0 {
                    lines.push(Line::from(span(
                        format!("Enter: {} {rest}", T::RestAi.text(l)),
                        MUTED,
                    )));
                }
            }
            Phase::Intake if draft(s) => {
                lines.push(Line::from(span(T::NoGoalYet.text(l), GOLD)));
            }
            Phase::Questioning | Phase::Intake => {
                self.making(l, s, T::MakingQuestions, &mut lines);
            }
            Phase::Blueprint => {
                let failed = self.design_failed(s);
                if failed {
                    lines.push(Line::from(span(T::DesignFailed.text(l), RED)));
                    if s.blueprint.is_some() {
                        lines.push(Line::from(span(T::DesignBelow.text(l), RED)));
                    }
                    lines.push(Line::from(span(T::DesignAgain.text(l), TEXT)));
                }
                match &s.blueprint {
                    Some(bp) => self.draw_design(l, bp, &mut lines),
                    None if failed => {
                        if self.hand.keeps(&s.goal_id) {
                            lines.push(Line::from(span(T::HandKept.text(l), GOLD)));
                        }
                    }
                    None => self.making(l, s, T::MakingBlueprint, &mut lines),
                }
            }
            _ => {
                match s.phase {
                    _ if s.failure.is_some() => {}
                    Phase::Planning => self.making(l, s, T::MakingPlan, &mut lines),
                    Phase::Preparing => self.making(l, s, T::MakingReady, &mut lines),
                    _ => {}
                }
                if self.cards.keeps(&About::Plan(s.goal_id.clone())) {
                    lines.push(Line::from(span(T::CardsKept.text(l), GOLD)));
                }
                let limits = self.snapshot().map_or(&[][..], |s| &s.limits);
                if self.rest(s).is_some() {
                    progress(l, &at_rest(s), limits, self.details, &mut lines);
                } else {
                    progress(l, s, limits, self.details, &mut lines);
                }
            }
        }
        Sheet {
            head: head(
                l,
                &s.goal_id,
                &format!("{}{version}", stage.text(l)),
                s.approval_mode,
            ),
            about: labelled(l, &s.input_text),
            note: self.countdown(l, s),
            keys: self.keys(s),
            lines,
            focus,
        }
    }

    fn rest(&self, s: &Phase0Session) -> Option<Rest> {
        self.snapshot().and_then(|all| rest(all, s))
    }

    /// That the engine makes this and for how long, or why it does not go on with it.
    fn making(&self, l: Locale, s: &Phase0Session, what: T, out: &mut Vec<Line<'static>>) {
        match self.rest(s) {
            None => out.push(self.waiting(l, s, what)),
            Some(rest) => {
                let step = phase0_stage(s.phase).text(l);
                let head = format!("{step} · {}", T::HomeHalted.text(l));
                out.push(Line::from(span(head, RED)));
                // The line above the page says what else holds everything.
                if rest == Rest::Repo {
                    self.standing(l, s, out);
                }
            }
        }
    }

    /// The repository changed outside orch (§25.3, §7.1): what changed, and where a person lets
    /// the step go on.
    fn standing(&self, l: Locale, s: &Phase0Session, out: &mut Vec<Line<'static>>) {
        let Some((all, repo)) = self
            .snapshot()
            .and_then(|all| Some((all, repo_of(all, s)?)))
        else {
            return;
        };
        let row = all.todo.decide_now.iter().find(|row| {
            let target = row.target.as_ref();
            row.repo_changes.is_some()
                && target.is_some_and(|t| t.kind == Kind::Repo && t.id == repo)
        });
        let Some(row) = row else {
            out.push(Line::from(span(stopped(all, "repo", repo), TEXT)));
            return;
        };
        out.push(Line::from(span(notice(l, &row.title), TEXT)));
        for change in running::changed(l, row) {
            out.push(Line::from(span(format!("  {change}"), MUTED)));
        }
        // A pause holds more than this, and only who may act can lift anything.
        let alone = all.engine.state == EngineState::Running;
        if alone && self.frame.as_ref().is_some_and(ForegroundFrame::writable) {
            out.push(Line::from(span(T::StoppedInPart.text(l), TEXT)));
        }
    }

    /// Why the questions may not fit the goal, and which kind of work orch takes it for (§25.1).
    fn guess(&self, l: Locale, s: &Phase0Session, out: &mut Vec<Line<'static>>) {
        let banners = self.snapshot().into_iter().flat_map(|s| &s.banners);
        let goal = Scalar::Str(s.goal_id.clone());
        let fixed = banners.map(|b| &b.message).find(|m| {
            m.key == MessageKey::Phase0FixedQuestions && m.args.get("goal_id") == Some(&goal)
        });
        if let Some(fixed) = fixed {
            out.push(Line::from(span(notice(l, fixed), GOLD)));
        }
        if let Some(guess) = &s.playbook_guess {
            let values = [
                ("playbook", playbook(l, guess.playbook)),
                ("why", &notice(l, &guess.reason)),
            ];
            let text = T::PlaybookGuess.fill(l, &values);
            out.push(Line::from(span(text, MUTED)));
        }
    }

    /// The numbered answers of the selected question, which starts at line `start`, and the line
    /// of each.
    fn answer_lines(&self, start: usize) -> Vec<(Numbered, (usize, usize))> {
        let session = self.session().filter(|s| s.phase == Phase::Questioning);
        let Some((s, q)) = session.and_then(|s| Some((s, s.questions.get(self.row)?))) else {
            return Vec::new();
        };
        let numbered = q.options.iter().filter(|o| (1..=3).contains(&o.n));
        numbered
            .zip(start + 1..)
            .map(|(o, line)| {
                let answer = (s.goal_id.clone(), q.question_id.clone(), o.n);
                (answer, (line, line + 1))
            })
            .collect()
    }

    fn keys(&self, s: &Phase0Session) -> T {
        match s.phase {
            Phase::Questioning if self.at_input => T::KeysInput,
            Phase::Questioning if !s.questions.is_empty() => T::KeysQuestions,
            Phase::Intake if draft(s) => T::KeysDraft,
            Phase::Intake | Phase::Questioning => T::KeysWait,
            Phase::Blueprint if self.design_failed(s) => T::KeysDesignFailed,
            Phase::Blueprint if s.blueprint.as_ref().is_some_and(|b| b.confirmed.is_none()) => {
                T::KeysBlueprint
            }
            Phase::Launching => T::KeysLaunch,
            Phase::PrepFailed | Phase::Planning if s.failure.is_some() => T::KeysFailure,
            _ => T::KeysRead,
        }
    }

    /// Conditions that change what an approval leads to. They stay in view on every page.
    fn warning(&self, l: Locale) -> Option<(String, Color)> {
        let s = self.snapshot()?;
        let mut parts = Vec::new();
        if all_stopped(s) {
            parts.push(T::Stopped.text(l));
        } else if s.engine.state == EngineState::Paused {
            parts.push(T::Paused.text(l));
        }
        if s.modes.run_mode == RunMode::Foreground
            && matches!(s.engine.lease, LeaseState::Lost | LeaseState::Released)
        {
            parts.push(T::LeaseGone.text(l));
        }
        (!parts.is_empty()).then(|| (parts.join(" · "), RED))
    }

    /// What stays in view above the page, on one line of `width`. The page can say something else
    /// below, as after a change, so that its content is old is told here.
    pub(super) fn above(&self, l: Locale, width: u16) -> Option<(String, Color)> {
        let warning = self.warning(l);
        if !self.outdated() {
            return warning;
        }
        let asks = self.asking() || self.dialog.is_some() || self.leaving.is_some();
        let how = if self.looking() || asks || self.palette.is_some() {
            T::Old
        } else if self.draft.borrow().is_some() {
            T::OldEnter
        } else {
            T::OldAgain
        };
        let Some((warning, color)) = warning else {
            return Some((how.text(l).into(), GOLD));
        };
        let both = |old: T| format!("{} · {warning}", old.text(l));
        let text = both(how);
        let fits = text.width() <= usize::from(width);
        Some((if fits { text } else { both(T::Old) }, color))
    }

    fn countdown(&self, l: Locale, s: &Phase0Session) -> Option<(String, Color)> {
        let Some(deadline) = s.countdown_deadline.filter(|d| d.is_finite()) else {
            let waits = match s.phase {
                _ if s.countdown_deadline.is_some() => None,
                Phase::Blueprint if s.approval_mode == ApprovalMode::Auto => s
                    .blueprint
                    .as_ref()
                    .is_some_and(|b| b.confirmed.is_none() && b.violations.is_empty())
                    .then_some(T::AutoWaits),
                // Both modes count here, so no time means that a person has to start it (§25.4).
                Phase::Launching => s
                    .plan
                    .as_ref()
                    .is_some_and(|p| p.violations.is_empty())
                    .then_some(T::LaunchWaits),
                _ => None,
            };
            return waits.map(|text| (text.text(l).into(), GOLD));
        };
        let left = (deadline - self.engine_now(Instant::now())).ceil();
        if left <= 0.0 {
            return Some((T::EngineTurn.text(l).into(), GOLD));
        }
        let text = if s.phase == Phase::Launching {
            T::AutoLaunch
        } else {
            T::AutoConfirm
        };
        let mut text = format!("{left:.0}s {}", text.text(l));
        let writable = self.frame.as_ref().is_some_and(|f| f.writable());
        if writable
            && self
                .counting()
                .is_some_and(|bp| self.hold_asked.as_ref().is_none_or(|(old, _)| *old != bp))
        {
            text.push_str(" · ");
            text.push_str(T::AutoStops.text(l));
        }
        Some((text, GOLD))
    }

    /// How many rows the status takes. `room` is what the rest of the screen can spare; four
    /// rows hold every fixed text next to a goal's name on the smallest window.
    pub(super) fn status_height(text: &str, width: u16, room: u16) -> u16 {
        let rows = Paragraph::new(text).wrap(Wrap { trim: false });
        let width = width.saturating_sub(1);
        rows.line_count(width).clamp(1, room.max(4).into()) as u16
    }

    /// The name of the goal that a result is about, unless its page is the one shown.
    fn elsewhere(&self, l: Locale, about: Option<&String>) -> String {
        match about {
            Some(goal) if self.open_goal() != Some(goal) => {
                format!("{} {} · ", T::Goal.text(l), plain(goal))
            }
            _ => String::new(),
        }
    }

    pub(super) fn status(&self, l: Locale) -> Option<(String, Color)> {
        // Being taken and waiting is one thing to say, not two.
        let waits = self.settling.is_some();
        let notice = self.notice.as_ref();
        if let Some(n) = notice.filter(|n| !waits || n.text != T::Received) {
            let mut text = self.elsewhere(l, n.about.as_ref());
            text.push_str(n.text.text(l));
            if let Some(detail) = &n.detail {
                text.push_str(" · ");
                text.push_str(detail);
            }
            if let Some(waited) = &self.settling {
                text.push_str(" · ");
                if waited.about != n.about {
                    text.push_str(&self.elsewhere(l, waited.about.as_ref()));
                }
                text.push_str(T::Settling.text(l));
            }
            let calm = matches!(
                n.text,
                T::Done
                    | T::Cancelled
                    | T::StopDone
                    | T::MovedOn
                    | T::Copied
                    | T::MouseOn
                    | T::MouseOff
            );
            let color = match n.text {
                _ if calm => GEMINI,
                T::Received | T::FeedbackReceived | T::NewState => GOLD,
                T::ExitHint | T::AliasHint | T::PaletteBusy | T::EditorCancelled => GOLD,
                _ => RED,
            };
            return Some((text, color));
        }
        let (about, text) = match (&self.sent, &self.settling) {
            (Some(sent), _) => (&sent.about, T::Sending),
            (None, Some(waited)) => (&waited.about, T::Settling),
            (None, None) => return None,
        };
        let goal = self.elsewhere(l, about.as_ref());
        Some((goal + text.text(l), GOLD))
    }

    /// Only a connection that was lost is a fault.
    fn away_color(&self) -> Color {
        if self.away == T::Offline { RED } else { GOLD }
    }

    fn access(&self) -> (T, Color) {
        match &self.frame {
            Some(f) if f.writable() => (T::Operate, GEMINI),
            Some(f) if f.can_stop() => (T::StopOnly, GOLD),
            Some(_) => (T::ReadOnly, WHITE),
            None => (self.away, self.away_color()),
        }
    }

    fn draw_home(&self, r: Rect, b: &mut Buffer) {
        let l = self.locale();
        let stop = span(format!("{} ", T::StopKey.text(l)), GOLD);
        let mut text = Vec::new();
        if !self.mouse_on {
            text.push(span(format!("· {} ", T::MouseIsOff.text(l)), MUTED));
        }
        if self.frame.is_none() {
            let away = format!("· {}", self.away.text(l));
            text.push(span(away, self.away_color()));
        } else {
            let open = self.pages();
            let writable = self.frame.as_ref().is_some_and(|f| f.writable());
            if let Some((goal, why)) = first_page(&open) {
                // A page that waits for nobody names its stage: a landed goal is not in progress.
                let stage = || {
                    let s = self.snapshot()?;
                    if let Some(session) = find(s, goal) {
                        return (!writable).then(|| phase0_stage(session.phase));
                    }
                    let (module, view) = self.view(s, goal)?;
                    Some((module.stage)(&view))
                };
                // Without the right to act nothing here waits for the person. Only the words
                // change: `g` still opens the same goal.
                let (why, color) = match why.as_ref().filter(|_| writable) {
                    Some(why) => (*why, GOLD),
                    None => (stage().unwrap_or(T::InProgress), TEXT),
                };
                let more = if open.len() > 1 {
                    format!(" (+{})", open.len() - 1)
                } else {
                    String::new()
                };
                text.push(span(
                    format!(
                        "· {} {}{more} · {}",
                        plain(goal),
                        why.text(l),
                        T::OpenGoal.text(l)
                    ),
                    color,
                ));
            }
        }
        if self.frame.as_ref().is_some_and(|f| f.writable()) {
            text.push(span(format!(" · {}", T::NewKey.text(l)), MUTED));
        }
        let width = |spans: &[Span]| spans.iter().map(Span::width).sum::<usize>();
        let status = self.status(l);
        let told = status.as_ref().map(|(s, c)| span(format!("· {s} "), *c));
        let used = self.focus_mark(l).width()
            + stop.width()
            + told.as_ref().map_or(0, Span::width)
            + width(&text);
        // What the one row of the bar would cut off gets rows of its own, and the home gives
        // them up: a result covers neither the selection nor a full stop.
        let above = status.filter(|_| used > r.width.into());
        text.splice(0..0, told.filter(|_| above.is_none()));
        text.insert(0, stop);
        text.insert(0, self.focus_mark(l));
        let rows = Paragraph::new(Line::from(text)).wrap(Wrap { trim: true });
        let most = if self.frame.is_some() { 2 } else { 3 };
        let height = rows.line_count(spare(r).width).clamp(1, most) as u16;
        let result = above.as_ref().map_or(0, |(s, _)| {
            Self::status_height(s, r.width, r.height.saturating_sub(height) / 3)
        });
        let home = area(r, 0, 0, r.width, r.height - 1);
        self.home.draw_above(home, height - 1 + result, b);
        if let Some((status, color)) = above {
            let a = area(r, 0, r.height - height - result, r.width, result);
            wrapped(b, a, &status, color);
        }
        let a = area(r, 0, r.height - height, r.width, height);
        b.set_style(a, Style::new().bg(PANEL));
        rows.render(spare(a), b);
        let room = r.height.saturating_sub(4 + height);
        let room = area(r, 2, 3, r.width - 4, room);
        let most = r.height.saturating_sub(1 + height + result);
        self.draw_modal(l, room, area(r, 2, 1, r.width - 4, most), b);
        self.draw_palette(l, room, b);
        // Nothing of a closed page stays selected.
        let mut mouse = self.mouse.borrow_mut();
        mouse.remove_region(Focus::LivePeek);
        mouse.remove_region(Focus::Input);
        self.painted.set(self.frame.is_some());
    }

    /// Whether the open page leaves room for the home beside it in a window of this width.
    pub(super) fn beside_home(&self, width: u16) -> bool {
        self.follows() && !self.goal_page && width >= BESIDE
    }

    fn draw_goal(&self, r: Rect, b: &mut Buffer) {
        let l = self.locale();
        background(r, b);
        let (access, color) = self.access();
        let badge_text = format!(" {} ", access.text(l));
        let mut head = vec![badge(&badge_text, color)];
        let Some(page) = self.sheet(l) else {
            // Nothing from a lost connection stays on the page.
            if self.frame.is_none() {
                line(b, r, 0, self.away.text(l), self.away_color());
            } else {
                bar(b, r, 0, Line::from(head));
            }
            let mut top = 4;
            if let Some((text, color)) = self.status(l) {
                let height = Self::status_height(&text, r.width, r.height / 3);
                wrapped(b, area(r, 0, 2, r.width, height), &text, color);
                top = top.max(2 + height);
            }
            let foot = self.foot(l, T::KeysRead, r, b);
            let height = r.height.saturating_sub(top + foot);
            let room = area(r, 2, top, r.width - 4, height);
            self.draw_modal(l, room, room, b);
            self.draw_palette(l, room, b);
            return;
        };
        let foot = self.foot(l, page.keys, r, b);
        let r = if self.beside_home(r.width) {
            let left = r.width / 2;
            let home = area(r, 0, 0, left, r.height - foot);
            self.home.draw_behind(home, b);
            for y in 0..home.height {
                line(b, area(r, left, y, 1, 1), 0, "│", EDGE);
            }
            area(r, left + 1, 0, r.width, r.height)
        } else {
            r
        };
        head.push(span(format!("  {}", page.head), WHITE));
        bar(b, r, 0, Line::from(head));
        let inner = area(r, 1, 0, r.width - 2, r.height);
        // One line is enough to tell a goal. A page over the home explains itself here.
        let mut about = 1;
        if self.over.is_empty() {
            clipped(b, inner, 1, &page.about, MUTED);
        } else {
            about = Self::status_height(&page.about, inner.width, 4);
            wrapped(b, area(inner, 0, 1, inner.width, about), &page.about, MUTED);
        }
        if let Some((text, color)) = self.above(l, inner.width).or(page.note) {
            clipped(b, inner, 1 + about, &text, color);
        }

        let draft_height = match self.draft.borrow().as_ref().map(|d| &d.purpose) {
            None => 0,
            Some(purpose) if purpose.one_line() => 3,
            Some(_) => 5,
        };
        let find_height = self.find_height();
        let status = self.status(l);
        let status_rows = status.as_ref().map_or(1, |(text, color)| {
            // The page keeps its head, a few lines and the mark that more follows.
            let used = foot + draft_height + find_height + 6 + about;
            let room = r.height.saturating_sub(used);
            let height = Self::status_height(text, inner.width, room.min(r.height / 3));
            let a = area(inner, 0, r.height - foot - height, inner.width, height);
            wrapped(b, a, text, *color);
            height
        });
        let below = foot + status_rows + draft_height + find_height;
        let height = r.height.saturating_sub(below + 3 + about);
        let body = area(inner, 0, 2 + about, inner.width, height);

        let (lines, focus) = (page.lines, page.focus);
        let end = count(&lines, body.width).saturating_sub(body.height.into());
        // Keep the selected question in view; paging still reads on from there.
        let base = focus.map_or(0, |(start, stop)| {
            let top = count(&lines[..start], body.width);
            let bottom = count(&lines[..stop], body.width);
            bottom.saturating_sub(body.height.into()).min(top)
        });
        // A double click takes this text as it is, without the line breaks of the window.
        let whole = self.mouse_on.then(|| whole_text(&lines));
        let grows = self.follows();
        let mut offset = (base + usize::from(self.scroll.get())).min(end);
        // What was found stays in view, also when a new line comes in below it.
        let held = self.find_view(&lines, body, end, &mut offset);
        if grows {
            if self.follow.get() {
                offset = end;
            }
            self.follow.set(offset == end && !held);
        }
        let height = usize::from(body.height);
        let rows = |(first, last): (usize, usize)| {
            let to = |line: usize| count(&lines[..line], body.width);
            (to(first), to(last))
        };
        let answers = focus.map_or_else(Vec::new, |(start, _)| self.answer_lines(start));
        if let Some(n) = self.wanted.take()
            && let Some((_, at)) = answers.iter().find(|(answer, _)| answer.2 == n)
        {
            // At the bottom of the page nothing after it shows that the number could mean.
            let (top, bottom) = rows(*at);
            offset = bottom
                .saturating_sub(height)
                .min(top)
                .clamp(base, end.max(base));
        }
        self.row_read.set(true);
        if let Some(focus) = focus {
            let text = || {
                let spans = lines[focus.0..focus.1].iter().flat_map(|line| &line.spans);
                spans.map(|s| s.content.as_ref()).collect()
            };
            offset = self.follow_reading(rows(focus), text, body.width, height, offset);
        }
        self.unseen.borrow_mut().retain(|answer| {
            !answers.iter().any(|(shown, at)| {
                let (top, bottom) = rows(*at);
                let below = offset + height;
                shown == answer
                    && ((top >= offset && bottom <= below) || (top <= offset && bottom >= below))
            })
        });
        self.scroll
            .set(u16::try_from(offset.saturating_sub(base)).unwrap_or(u16::MAX));
        // Its name tells which one it is. A row that is longer than the page may be read on past
        // its name, as long as nothing else is on the page that a key could be meant for.
        self.row_shown.set(focus.is_none_or(|(start, stop)| {
            let top = count(&lines[..start], body.width);
            let bottom = count(&lines[..stop], body.width);
            let below = offset + usize::from(body.height);
            (offset..below).contains(&top) || (top < offset && bottom >= below)
        }));
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((u16::try_from(offset).unwrap_or(u16::MAX), 0))
            .render(body, b);
        self.body.set((offset, body.width, body.height));
        if let Some(text) = whole {
            let mut mouse = self.mouse.borrow_mut();
            mouse.set_region(Focus::LivePeek, cells(body), &text, false);
            if draft_height == 0 {
                mouse.remove_region(Focus::Input);
            }
            if mouse
                .selection()
                .is_some_and(|(pane, _)| pane == Focus::LivePeek)
            {
                b.set_style(body, Modifier::REVERSED);
            }
        }
        if offset < end {
            let more = match self.fresh() {
                n @ 1.. if grows => T::PeekFresh.fill(l, &[("n", &n.to_string())]),
                _ => T::MoreBelow.text(l).into(),
            };
            line(b, inner, body.bottom() - r.y, more, GOLD);
        }
        if draft_height > 0 {
            let top = r.height - below;
            self.draw_draft(l, area(inner, 0, top, inner.width, draft_height), b);
        }
        if find_height > 0 {
            let top = r.height - below;
            self.draw_find(l, area(inner, 0, top, inner.width, find_height), b);
        }
        // A question that needs more than the text leaves the head and what is told below it.
        let most = r.height.saturating_sub(1 + foot + status_rows);
        self.draw_modal(l, body, area(inner, 0, 1, inner.width, most), b);
        self.draw_palette(l, body, b);
        self.painted.set(self.frame.is_some());
    }

    /// The selected row and its version, if its Enter lets a change in.
    fn lets_in(&self) -> Option<(String, i64)> {
        if self.at_home() || !self.over.is_empty() {
            return None;
        }
        if !self.open.is_empty() {
            let row = running::takes_plan(&self.page()?.1)?;
            return Some((row.item_id.clone(), row.version));
        }
        let id = self.row_name()?;
        let row = (self.snapshot()?.todo.decide_now.iter()).find(|row| row.item_id == id)?;
        running::lets_in(row).then_some((id, row.version))
    }

    /// Note how much of the selected row this drawing shows, and go on in it when Enter asked for
    /// the rest. Returns the first line of the page to show.
    fn follow_reading(
        &self,
        (top, bottom): (usize, usize),
        text: impl Fn() -> String,
        width: u16,
        height: usize,
        mut offset: usize,
    ) -> usize {
        let on = self.read_on.take();
        let Some(of) = self.lets_in() else {
            return offset;
        };
        let text = text();
        let mut reading = self.reading.borrow_mut();
        let known = reading
            .take()
            .filter(|r| r.of == of && r.text == text && r.width == width);
        let upto = known.map_or(0, |r| r.upto);
        if on {
            // One line of the last part stays, so that the reader finds the place.
            let next = top + upto.saturating_sub(usize::from(height > 2));
            offset = next.min(bottom.saturating_sub(height)).max(top);
        }
        let hidden = self.asking()
            || self.dialog.is_some()
            || self.leaving.is_some()
            || self.palette.is_some();
        let upto = if hidden || offset > top + upto {
            upto
        } else {
            upto.max((offset + height).min(bottom).saturating_sub(top))
        };
        self.row_read.set(upto >= bottom - top);
        *reading = Some(Reading {
            of,
            text,
            width,
            upto,
        });
        offset
    }

    /// Whether the next key is a command or a letter (§26.8).
    fn focus_mark(&self, l: Locale) -> Span<'static> {
        let asks = self.asking() || self.dialog.is_some() || self.leaving.is_some();
        let writes = self.palette.is_some() || self.draft.borrow().is_some() || self.finding();
        let (mark, color) = if writes && !asks {
            (T::FocusText, GOLD)
        } else {
            (T::FocusKeys, MUTED)
        };
        span(format!("{} ", mark.text(l)), color)
    }

    /// The emergency stop is always the first key named (§26.11). Returns the rows used.
    pub(super) fn foot(&self, l: Locale, keys: T, r: Rect, b: &mut Buffer) -> u16 {
        let keys = if self.asking() {
            T::KeysDialog
        } else if let Some(dialog) = &self.dialog {
            dialog.keys()
        } else if self.leaving.is_some() {
            T::KeysExit
        } else if self.palette.is_some() {
            T::KeysPalette
        } else if self.picking || self.compose.as_ref().is_some_and(|c| c.choosing) {
            T::KeysPick
        } else if let Some(compose) = &self.compose {
            // Tab is the quick start only while nothing is suggested (§26.8).
            match (compose.line.unasked, self.ghost().is_some()) {
                (true, false) => T::KeysCanvas,
                (true, true) => T::KeysCanvasFill,
                (false, false) => T::KeysGoal,
                (false, true) => T::KeysGoalFill,
            }
        } else if self.draft.borrow().is_some() {
            T::KeysText
        } else {
            keys
        };
        let mut text = vec![
            self.focus_mark(l),
            span(T::StopKey.text(l), GOLD),
            span(format!(" · {}", keys.text(l)), MUTED),
        ];
        if !self.mouse_on {
            text.push(span(format!(" · {}", T::MouseIsOff.text(l)), MUTED));
        }
        if self.over.is_empty() && self.pages().len() > 1 {
            text.push(span(format!(" · {}", T::SwitchGoal.text(l)), MUTED));
        }
        let rows = Paragraph::new(Line::from(text)).wrap(Wrap { trim: true });
        let height = rows.line_count(spare(r).width).clamp(1, 4) as u16;
        let a = area(r, 0, r.height - height, r.width, height);
        rows.render(spare(a), b);
        height
    }

    /// In `r`, or in the larger `most` if the question or its keys need more.
    pub(super) fn draw_modal(&self, l: Locale, r: Rect, most: Rect, b: &mut Buffer) {
        let mut lines = Vec::new();
        // The frame, its margin and the column that `spare` leaves free.
        let width = r.width.saturating_sub(5);
        let challenge = self.frame.as_ref().and_then(|f| f.challenge());
        if let Some(c) = challenge {
            lines.push(Line::from(span(notice(l, &c.op_label), WHITE)));
            if let Some(named) = &self.named {
                lines.push(Line::from(span(named.clone(), TEXT)));
            }
            if c.human_only {
                lines.push(Line::from(badge(T::HumanOnly.text(l), GOLD)));
            }
        } else if let Some(dialog) = &self.dialog {
            lines.push(Line::from(span(dialog.title.text(l), WHITE)));
            if let Some(detail) = &dialog.detail {
                lines.push(Line::from(span(detail.clone(), TEXT)));
            }
            for (n, (answer, _)) in dialog.answers.iter().enumerate() {
                if dialog.answers.len() > 1 {
                    let (mark, color) = if n == dialog.row {
                        ("▸", GOLD)
                    } else {
                        (" ", TEXT)
                    };
                    let text = format!("{mark} {}  {answer}", n + 1);
                    lines.push(Line::from(span(one_row(&text, width), color)));
                }
            }
        } else if let Some(leaving) = &self.leaving {
            lines = leaving.lines(l);
        } else if self.picking {
            lines.push(Line::from(span(T::PickPlaybook.text(l), WHITE)));
            let blueprint = self.session().and_then(|s| s.blueprint.as_ref());
            for (i, (kind, name)) in PLAYBOOKS.iter().enumerate() {
                let now = blueprint.is_some_and(|b| b.playbook == *kind);
                let (dot, color) = if now { ("●", GOLD) } else { ("○", TEXT) };
                let text = format!("{dot} {}  {}", i + 1, name.text(l));
                lines.push(Line::from(span(text, color)));
            }
        } else {
            return;
        }
        let keys = match (&self.dialog, &self.leaving) {
            _ if challenge.is_some() => T::KeysDialog,
            (Some(dialog), _) => dialog.keys(),
            (_, Some(leaving)) if leaving.waits() => T::ExitWaits,
            (_, Some(_)) => T::KeysExit,
            _ => T::KeysPick,
        };
        let asked = count(&lines, width) as u16;
        lines.push(Line::from(span(keys.text(l), GOLD)));
        // The question grows with its text, and never hides the keys that answer it.
        let height = (count(&lines, width) as u16).max(4);
        let r = if height + 2 > r.height { most } else { r };
        let height = height.min(r.height.saturating_sub(2)) + 2;
        let box_area = area(r, 0, 0, r.width, height);
        background(box_area, b);
        let inner = panel(b, box_area, "", RED);
        // A clipped question cannot be approved either. The foot still names its keys.
        let cut = asked > inner.height;
        self.cut.set(cut);
        if cut {
            let more = [Line::from(span(T::Widen.text(l), GOLD))];
            let last = (count(&more, width) as u16).min(inner.height);
            let top = inner.height - last;
            lines.pop();
            let text = Paragraph::new(lines).wrap(Wrap { trim: false });
            text.render(spare(area(inner, 0, 0, inner.width, top)), b);
            let more = Paragraph::new(more.to_vec()).wrap(Wrap { trim: false });
            more.render(spare(area(inner, 0, top, inner.width, last)), b);
            return;
        }
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .render(spare(inner), b);
    }

    pub(super) fn draw_draft(&self, l: Locale, r: Rect, b: &mut Buffer) {
        let ghost = self.ghost();
        let mut draft = self.draft.borrow_mut();
        let Some(draft) = draft.as_mut() else { return };
        let title = match draft.purpose {
            Purpose::Answer { .. } => T::AskAnswer,
            Purpose::Page { title, .. } => title,
            Purpose::Goal => T::AskGoal,
            _ => T::AskRevise,
        };
        let folded = Folded::new(l, &draft.editor);
        let title = match folded.labels.is_empty() {
            true => title.text(l).to_owned(),
            false => format!("{} · {}", title.text(l), T::ChipKeys.text(l)),
        };
        let inner = panel(b, r, title, GOLD);
        let (width, height) = (inner.width.into(), inner.height.into());
        let view = if folded.labels.is_empty() {
            draft.editor.viewport(width, height)
        } else {
            let mut short = Editor::default();
            short.insert(&folded.text);
            short.set_cursor(folded.shown(draft.editor.cursor()));
            short.viewport(width, height)
        };
        let mut mouse = self.mouse.borrow_mut();
        if self.mouse_on {
            mouse.set_editor(cells(inner), &folded.text, view.top, view.left);
        }
        let selected = mouse.selection().filter(|(pane, _)| *pane == Focus::Input);
        let mut start = 0;
        for (n, text) in folded.text.split('\n').enumerate() {
            let mut shown = Line::default();
            let mut column = 0;
            for (at, g) in text.grapheme_indices(true) {
                let at = start + at;
                if column >= view.left {
                    let label = folded.labels.iter().find(|(r, _)| r.contains(&at));
                    let color = match label {
                        Some((_, masked)) => [GEMINI, GOLD][usize::from(*masked)],
                        None => WHITE,
                    };
                    let mut glyph = span(g, color);
                    if selected.as_ref().is_some_and(|(_, r)| r.contains(&at)) {
                        glyph.style = glyph.style.add_modifier(Modifier::REVERSED);
                    }
                    shown.push_span(glyph);
                }
                column += g.width();
            }
            start += text.len() + 1;
            if (view.top..view.top + height).contains(&n) {
                row(b, inner, (n - view.top) as u16, shown);
            }
        }
        let at = Position::new(
            inner.x + (view.column.saturating_sub(view.left)) as u16,
            inner.y + (view.row.saturating_sub(view.top)) as u16,
        );
        if inner.contains(at) && self.dialog.is_none() && self.leaving.is_none() && !self.asking() {
            self.cursor.set(Some(at));
            if let Some(rest) = ghost {
                let free = Rect::new(at.x, at.y, inner.right() - at.x, 1);
                clipped(b, free, 0, &rest, MUTED);
            }
        }
    }
}

/// `text` cut to one row, so that a long title leaves room for the other answers.
fn one_row(text: &str, width: u16) -> String {
    if text.width() <= width.into() {
        return text.to_owned();
    }
    let mut end = 0;
    for (at, g) in text.grapheme_indices(true) {
        if text[..at + g.len()].width() >= width.into() {
            break;
        }
        end = at + g.len();
    }
    format!("{}…", &text[..end])
}

/// The text of a page as it can be copied: whole lines, without spaces at their ends.
fn whole_text(lines: &[Line]) -> String {
    let line = |l: &Line| -> String { l.spans.iter().map(|s| s.content.as_ref()).collect() };
    let lines: Vec<String> = lines.iter().map(|l| line(l).trim_end().into()).collect();
    lines.join("\n")
}

impl Widget for &Operate {
    fn render(self, r: Rect, b: &mut Buffer) {
        let r = r.intersection(b.area);
        self.cursor.set(None);
        self.cut.set(false);
        if self.size.replace((r.width, r.height)) != (r.width, r.height) {
            self.sized_at.set(self.turn);
        }
        if r.is_empty() {
            self.painted.set(false);
            return;
        }
        if r.width < MIN.0 || r.height < MIN.1 {
            // A clipped decision cannot be approved.
            self.painted.set(false);
            background(r, b);
            let l = self.locale();
            let mut text = vec![Line::from(T::TooSmall.text(l))];
            // A full stop also works here, and so does the word that it was not sent.
            text.extend(self.status(l).map(|(s, color)| Line::from(span(s, color))));
            let rows = Paragraph::new(text).wrap(Wrap { trim: true });
            rows.render(spare(r), b);
            return;
        }
        if self.draw_canvas(r, b) {
            return;
        }
        if self.goal_page || self.compose.is_some() || !self.over.is_empty() {
            self.draw_goal(r, b);
        } else {
            self.draw_home(r, b);
        }
    }
}
