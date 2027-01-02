//! The operating screen: answer a goal's questions and approve its blueprint (DESIGN.md §25).
//!
//! The home view stays the read-only [`Maedeup`]. Only the goal page sends requests, always for
//! the exact session and revision that was drawn, and never again after an unclear outcome.
//! `terminal::watch` remains the read-only entry; [`open`] is the operating one.
mod attach;
mod by_hand;
mod canvas;
mod cards;
mod chip;
mod commands;
mod control;
mod design;
mod doctor;
mod draw;
mod estimate;
mod events;
mod evidence;
mod finish;
mod home;
mod intake;
mod known;
mod leave;
mod makeup;
mod mouse;
mod over;
mod page;
mod peek;
mod picture;
mod running;
mod settings;
mod skills;
mod stop;
mod suggest;
mod summaries;

pub use by_hand::Job;

use super::{Maedeup, Page as HomePage, mapping, terminal::Options};
use crate::{
    i18n::ScreenText as T,
    input::{Focus, dubeolsik},
    interaction::{
        Palette,
        editor::Editor,
        external,
        mouse::Mouse,
        paste,
        terminal::{self, CopyRoute},
    },
    link::{Diagnosis, ExitChoice, ForegroundFrame, ForegroundWatch, LinkError, design_failed},
};
use orch_contract::{
    ActionKind, ActionParams as P, ActionRequest, ActionResponse, ActionResult, ActionStatus,
    AnswerChoice, ApprovalMode, BlueprintRef, GoalPhase as Phase, Locale, Phase0Session, Question,
    Receipt, Snapshot, Violation,
    ids::{Kind, parse_id},
};
use ratatui::{
    crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    layout::Position,
};
use serde_json::Value;
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    hash::{BuildHasher, RandomState},
    io, mem,
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        Arc,
        mpsc::{self, Receiver, TryRecvError},
    },
    thread,
    time::{Duration, Instant},
};

/// New content must have been on the screen this long before a key may act on it. It is also the
/// shortest gap between two Enters, since many terminals report a held key as repeated presses.
pub(super) const SETTLE: Duration = Duration::from_millis(750);
/// The row of a page on which nothing is selected.
const NO_ROW: usize = usize::MAX;
const RETRY: Duration = Duration::from_secs(1);

use cards::About;
use page::{Found, Look, Module, Request, Step, View};
use picture::{Picture, Viewer};

type Connect = Arc<dyn Fn() -> Result<ForegroundWatch, LinkError> + Send + Sync>;
type Answer = Receiver<Result<ActionResponse, LinkError>>;

enum Link {
    Live(ForegroundWatch),
    Opening(Receiver<Result<ForegroundWatch, LinkError>>),
    Waiting(Instant),
}

/// An answer to a question: the goal, the question and the number.
type Numbered = (String, String, i64);

/// Which text the input line collects. It is bound to the goal it was opened for.
#[derive(Clone, PartialEq)]
enum Purpose {
    Answer {
        question_id: String,
        prompt: String,
    },
    /// The sentence of a new goal.
    Goal,
    Blueprint,
    Plan,
    /// Text a page module asked for, about exactly this content.
    Page {
        id: String,
        title: T,
        one_line: bool,
        about: Option<Content>,
        /// What the input line was opened with, if the person did not type all of it.
        given: Option<String>,
        /// It may go out empty.
        optional: bool,
    },
}

impl Purpose {
    fn one_line(&self) -> bool {
        matches!(
            self,
            Self::Answer { .. } | Self::Page { one_line: true, .. }
        )
    }
}

struct Draft {
    goal: String,
    purpose: Purpose,
    editor: Editor,
}

/// A choice that is hard to take back needs its own Enter before it is sent.
struct Dialog {
    title: T,
    detail: Option<String>,
    /// More than one are listed, each with its number, and `row` is the one that Enter takes. An
    /// answer without a request starts the written sentence as a new goal.
    answers: Vec<(String, Option<Request>)>,
    row: usize,
}

impl Dialog {
    fn keys(&self) -> T {
        if self.answers.len() > 1 {
            T::KeysAnswers
        } else {
            T::KeysDialog
        }
    }
}

/// What a request depends on. Two equal values read the same to the person.
#[derive(Clone, PartialEq)]
enum Content {
    Phase0(Box<Phase0Session>),
    Page {
        phase: Phase,
        open: Option<String>,
        value: Value,
    },
    /// The rows and the state of the engine that the home shows.
    Home(Value),
}

impl Content {
    /// Whether text typed about `self` is still about `now`: only the page's news may differ.
    fn keeps(&self, now: &Self) -> bool {
        let subject = |content: &Self| {
            let mut content = content.clone();
            if let Self::Page { value, .. } = &mut content
                && let Some(parts) = value.as_object_mut()
            {
                parts.remove(page::NEWS);
            }
            content
        };
        subject(self) == subject(now)
    }
}

enum Reply {
    Json(Receiver<Result<Value, LinkError>>),
    Diagnosis(Receiver<Result<Diagnosis, LinkError>>),
}

impl Reply {
    fn start(watch: &ForegroundWatch, look: &Look) -> Option<Self> {
        match look {
            Look::Query(name, args) => watch.query(name, args.clone()).ok().map(Self::Json),
            Look::Diagnosis(item) => watch.diagnosis(item).ok().map(Self::Diagnosis),
        }
    }

    /// `None` while the answer is on its way.
    fn poll(&self) -> Option<Result<Found, LinkError>> {
        fn take<T>(reply: &Receiver<Result<T, LinkError>>) -> Option<Result<T, LinkError>> {
            match reply.try_recv() {
                Ok(answer) => Some(answer),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => Some(Err(LinkError::Offline)),
            }
        }
        match self {
            Self::Json(reply) => take(reply).map(|a| a.map(Found::Json)),
            Self::Diagnosis(reply) => take(reply).map(|a| a.map(|d| Found::Diagnosis(Arc::new(d)))),
        }
    }
}

/// The read-only query behind a page. Its answer is shown, and compared like the snapshot.
struct Fetch {
    want: Look,
    /// The page without the answer. The query runs again when this changes.
    base: Option<Content>,
    reply: Option<Reply>,
    answer: Option<Result<Found, ()>>,
    /// The connection the answer came from is gone.
    again: bool,
    /// The newest answer came too late, so `answer` is the one before it.
    late: bool,
}

struct Sent {
    reply: Answer,
    goal: String,
    /// The goal it is about, if it is about one: a pause of the whole queue or a new goal is not.
    about: Option<String>,
    /// The item that was open on that goal's page.
    open: Option<String>,
    question: Option<String>,
    from_draft: bool,
    /// The effect changes the page, so nothing more is sent from the old one.
    settles: bool,
    /// What the engine said about it before the request.
    basis: Basis,
    /// The page the request was made from, to notice when its effect arrives.
    before: Option<Content>,
    /// The result of the request before it, if nobody knew that when this one went out.
    doubted: Option<(Basis, Option<String>)>,
}

/// What only the engine can change: no page the person opens and no answer it reads is part.
#[derive(Clone, PartialEq)]
enum Basis {
    Goal(String, Option<Content>),
    /// A request that starts a goal has none yet. The draft that this screen opened for it is no
    /// news while nobody has written its goal.
    Goals(Vec<String>, Option<String>),
}

/// A page that waits for the effect of its last request.
struct Settling {
    goal: String,
    about: Option<String>,
    old: Content,
    basis: Basis,
    /// The engine only took the request, so its result is not known yet.
    accepted: bool,
}

/// A fixed message, and at most one sanitized value from the engine.
struct Notice {
    text: T,
    detail: Option<String>,
    /// The goal of the request that this is the result of. It is named while the goal's page is
    /// not the one shown.
    about: Option<String>,
}

/// The whole operating screen. The owner calls [`Self::update`] before each drawing and passes
/// terminal events to [`Self::handle`], both with one monotonic clock.
pub struct Operate {
    connect: Connect,
    link: Link,
    frame: Option<ForegroundFrame>,
    frame_at: Instant,
    home: Maedeup,
    goal: Option<String>,
    goal_page: bool,
    opened_once: bool,
    row: usize,
    /// The item a page module opened, and the row to return to.
    /// The opened items, the shown one last, with the rows they were opened from.
    open: Vec<(String, usize, Option<String>)>,
    /// The name of the row to select again once the page can be read.
    picked: Option<String>,
    fetch: Option<Fetch>,
    /// A key was refused because the page was still being looked up, and the screen says so.
    refused: bool,
    /// What the engine returned with the last accepted request of this page.
    result: Option<ActionResult>,
    /// Which module draws a goal after launch.
    modules: fn(Phase) -> Option<&'static Module>,
    /// The open pages that belong to no goal, the shown one last.
    over: Vec<over::Over>,
    peek: Option<peek::Watched>,
    /// When the open log of events is read again.
    events_due: Instant,
    /// Whether a page that grows shows its newest line (§26.3).
    follow: Cell<bool>,
    /// The summary that this screen last told the engine was read.
    marked: Option<String>,
    /// A new goal being written. It takes the place of the goal page.
    compose: Option<intake::Compose>,
    /// The person left the line that a home without a goal opens with.
    canvas_closed: bool,
    /// A key that ran late closed the screen.
    closed: bool,
    known: known::Known,
    /// The started goal, until the feed has its page.
    started: Option<String>,
    /// The questions' Esc leads back to the sentence they came from (§25.1).
    at_input: bool,
    /// The first row of the page that was drawn, and the width and height it was drawn in.
    body: Cell<(usize, u16, u16)>,
    /// The list of playbooks is open over the blueprint.
    picking: bool,
    /// The design and the plan show more than their summary.
    details: bool,
    /// The version whose countdown a key has asked the engine to stop, and the last such key.
    hold_asked: Option<(BlueprintRef, Instant)>,
    history: design::History,
    hand: by_hand::Hand,
    cards: cards::Cards,
    scroll: Cell<u16>,
    /// Whether the last drawing had the selected row in it.
    row_shown: Cell<bool>,
    /// Whether all of the selected row was on the screen, if its Enter lets a change in.
    row_read: Cell<bool>,
    reading: RefCell<Option<Reading>>,
    /// The next drawing goes on where the reading of the row stopped.
    read_on: Cell<bool>,
    /// The questions of each goal as they last came, without their recorded answers.
    last_questions: HashMap<String, Vec<Question>>,
    /// Answers whose number changed its meaning and that have not been on the screen since.
    unseen: RefCell<HashSet<Numbered>>,
    /// The answer that the next drawing brings into view.
    wanted: Cell<Option<i64>>,
    cursor: Cell<Option<Position>>,
    /// Whether the content that a key would act on is on the screen now.
    painted: Cell<bool>,
    /// The question over the page did not fit, so nobody can have read all of it.
    cut: Cell<bool>,
    /// The size of the last drawing, and since when it has that size.
    size: Cell<(u16, u16)>,
    sized_at: Cell<Instant>,
    /// The time of the turn that is drawn next.
    turn: Instant,
    shown_since: Instant,
    /// When the feed of the home last put another row under the selection.
    row_since: Option<Instant>,
    /// Whether the rows or cards of the home were on the screen before.
    home_seen: bool,
    last_enter: Option<Instant>,
    /// Where the line stood that left the page of what can be stopped while it was selected.
    gone_at: Option<usize>,
    /// When the arrows put the selection on a line of that page while nothing was selected. The
    /// line can be the one that stops everything.
    landed: Option<Instant>,
    /// The last key that asked a page for something, to tell a held key from a new press.
    last_act: Option<(KeyCode, usize, Instant)>,
    ahead: Option<Ahead>,
    held: bool,
    /// The goal of the last request. The engine's question about it names no goal.
    asker: Option<String>,
    /// What that request was about, for the person's answer to the engine's question.
    asked: Option<String>,
    /// The result that nobody knew when the action of that question went out.
    asked_in_doubt: Option<(Basis, Option<String>)>,
    /// The route or the held change of the last request. The engine's question does not name it.
    named: Option<String>,
    draft: RefCell<Option<Draft>>,
    dialog: Option<Dialog>,
    leaving: Option<leave::Leaving>,
    left: Option<ExitChoice>,
    /// The first of two presses of `Ctrl+C`.
    interrupted: Option<Instant>,
    palette: Option<Palette>,
    mouse: RefCell<Mouse>,
    mouse_on: bool,
    mouse_choice: mouse::Choice,
    /// Where the button went down last.
    pressed: Option<Focus>,
    /// The paste that waits for the person's editor.
    editing: Option<Range<usize>>,
    /// A first Korean letter in the place of a key, and whether its hint still waits (§26.8).
    alias: Option<bool>,
    sent: Option<Sent>,
    stop: Option<Answer>,
    /// An accepted request whose effect has not reached the feed yet.
    settling: Option<Settling>,
    /// The state before a request whose result is unknown, and what the request was about.
    unsure: Option<(Basis, Option<String>)>,
    /// What a picture was told with while that result was unknown.
    picture_word: Option<T>,
    /// The word that a full stop was not sent is set aside while news comes in.
    stop_unsent: bool,
    /// The engine process of the last frame.
    run: Option<String>,
    /// The language of the last frame. A lost connection does not change it.
    locale: Locale,
    state_dir: Option<PathBuf>,
    copier: Box<dyn FnMut(&str) -> CopyRoute>,
    viewer: Viewer,
    picture: Option<Picture>,
    refusals: Vec<Violation>,
    notice: Option<Notice>,
    /// What it means to have no connection: none yet, one that was lost, or an engine that a
    /// full stop has ended.
    away: T,
}

fn request_id() -> String {
    // Unique per request, not secret: the engine uses it to recognize a duplicate.
    let half = || RandomState::new().hash_one(Instant::now());
    format!("{:016x}{:016x}", half(), half())
}

/// How far a row whose Enter lets a change in was on the screen, from its first line on.
struct Reading {
    /// The row and its version, its text and the width it is folded to. Another one is unread.
    of: (String, i64),
    text: String,
    width: u16,
    /// The folded lines seen without a gap.
    upto: usize,
}

/// A key that did not open its input line, while the person may be typing the text already.
struct Ahead {
    opens: KeyCode,
    /// When its last key came.
    at: Instant,
    /// Whether a part of the text was dropped. The line must not open for the rest of it.
    typed: bool,
    /// The text was pasted or its line closed. People read such a text before its Enter, so that
    /// Enter belongs to it however late it comes.
    enter: bool,
    /// The text was pasted, which can happen over a question too.
    pasted: bool,
    /// The last letter and how often it came in a row without haste.
    row: (KeyCode, u8),
}

impl Ahead {
    fn new(opens: KeyCode, now: Instant) -> Self {
        Self {
            opens,
            at: now,
            typed: false,
            enter: false,
            pasted: false,
            row: (opens, 0),
        }
    }

    /// Whether the person may still be typing the text of which a part was dropped.
    fn goes_on(&self, now: Instant) -> bool {
        self.typed && now.saturating_duration_since(self.at) <= 2 * SETTLE
    }

    /// Whether the person means the key: no word has the same letter three times in a row.
    fn insists(&mut self, code: KeyCode, passed: Duration) -> bool {
        let (last, times) = self.row;
        let on = matches!(code, KeyCode::Char(_)) && last == code && passed >= SETTLE;
        self.row = (code, if on { times + 1 } else { 1 });
        self.row.1 >= 3
    }
}

/// What the person decides about. Progress, clocks and recorded answers do not change it.
fn subject(s: &Phase0Session) -> Phase0Session {
    let mut s = Phase0Session {
        countdown_deadline: None,
        ..content(s)
    };
    for q in &mut s.questions {
        q.answer = None;
    }
    s
}

/// Everything on the page that a request depends on, including recorded answers and whether a
/// countdown runs: a hold can change nothing else.
fn content(s: &Phase0Session) -> Phase0Session {
    Phase0Session {
        prepare: None,
        running: None,
        countdown_deadline: s.countdown_deadline.map(|_| 0.0),
        ..s.clone()
    }
}

/// The sessions of screens 0 to 3. A goal listed twice, or in two phases, has no safe target.
fn sessions(s: &Snapshot) -> impl Iterator<Item = &Phase0Session> {
    use Phase::{Blueprint, Intake, Launching, Planning, PrepFailed, Preparing, Questioning};
    s.phase0.iter().filter(|p| {
        let mut goals = s.goals.iter().filter(|g| g.goal_id == p.goal_id);
        matches!(
            p.phase,
            Intake | Questioning | Blueprint | Preparing | PrepFailed | Planning | Launching
        ) && goals.next().is_some_and(|g| g.phase == p.phase)
            && goals.next().is_none()
            && s.phase0.iter().filter(|o| o.goal_id == p.goal_id).count() == 1
    })
}

fn find<'a>(s: &'a Snapshot, goal: &str) -> Option<&'a Phase0Session> {
    sessions(s).find(|p| p.goal_id == goal)
}

/// Why this goal needs the person, if it does.
fn waits(s: &Phase0Session) -> Option<T> {
    match s.phase {
        Phase::Questioning if !s.questions.is_empty() => Some(T::WaitQuestions),
        Phase::Intake if intake::draft(s) => Some(T::WaitGoal),
        Phase::Blueprint if s.failure.is_some() => Some(T::WaitFailure),
        Phase::Blueprint if s.blueprint.as_ref().is_some_and(|b| b.confirmed.is_none()) => {
            Some(T::WaitBlueprint)
        }
        Phase::PrepFailed | Phase::Planning if s.failure.is_some() => Some(T::WaitFailure),
        Phase::Launching => Some(T::WaitLaunch),
        _ => None,
    }
}

/// The page to offer first: a question to the person, then results to read.
fn first_page(pages: &[(String, Option<T>)]) -> Option<&(String, Option<T>)> {
    let asks = |why: Option<T>| why.is_some_and(|w| w != T::WaitFinish);
    let question = pages.iter().find(|(_, why)| asks(*why));
    question
        .or_else(|| pages.iter().find(|(_, why)| why.is_some()))
        .or(pages.first())
}

/// The failure menu's actions that need nothing but the goal.
fn menu_params(action: ActionKind) -> Option<P> {
    Some(match action {
        ActionKind::PrepareRetry => P::PrepareRetry {},
        ActionKind::PrepareFixAuto => P::PrepareFixAuto {},
        ActionKind::PrepareBackToBlueprint => P::PrepareBackToBlueprint {},
        ActionKind::PrepareCancel => P::PrepareCancel {},
        _ => return None,
    })
}

fn page_content(module: &Module, view: &View) -> Content {
    Content::Page {
        phase: view.goal.phase,
        open: view.open.map(str::to_owned),
        value: (module.content)(view),
    }
}

impl Operate {
    /// `connect` opens one connection. It runs on its own thread, again after each loss.
    /// A connection made without the lease leaves the lease to whoever holds it.
    pub fn new(
        connect: impl Fn() -> Result<ForegroundWatch, LinkError> + Send + Sync + 'static,
        now: Instant,
    ) -> Self {
        Self {
            connect: Arc::new(connect),
            link: Link::Waiting(now),
            frame: None,
            frame_at: now,
            home: Maedeup::from_snapshot(None),
            goal: None,
            goal_page: false,
            opened_once: false,
            row: 0,
            open: Vec::new(),
            picked: None,
            fetch: None,
            refused: false,
            result: None,
            modules: page::module,
            over: Vec::new(),
            marked: None,
            peek: None,
            events_due: now,
            follow: Cell::new(true),
            compose: None,
            canvas_closed: false,
            closed: false,
            known: known::Known::default(),
            started: None,
            at_input: false,
            body: Cell::new((0, 0, 0)),
            picking: false,
            details: false,
            hold_asked: None,
            history: design::History::default(),
            hand: by_hand::Hand::default(),
            cards: cards::Cards::default(),
            scroll: Cell::new(0),
            row_shown: Cell::new(true),
            row_read: Cell::new(true),
            reading: RefCell::default(),
            read_on: Cell::new(false),
            last_questions: HashMap::new(),
            unseen: RefCell::default(),
            wanted: Cell::new(None),
            cursor: Cell::new(None),
            painted: Cell::new(false),
            cut: Cell::new(false),
            size: Cell::new((0, 0)),
            sized_at: Cell::new(now),
            turn: now,
            shown_since: now,
            row_since: None,
            home_seen: false,
            last_enter: None,
            last_act: None,
            ahead: None,
            held: false,
            gone_at: None,
            landed: None,
            asker: None,
            asked: None,
            asked_in_doubt: None,
            named: None,
            draft: RefCell::new(None),
            dialog: None,
            leaving: None,
            left: None,
            interrupted: None,
            palette: None,
            mouse: RefCell::default(),
            mouse_on: true,
            mouse_choice: mouse::Choice::default(),
            pressed: None,
            editing: None,
            alias: None,
            sent: None,
            stop: None,
            settling: None,
            unsure: None,
            picture_word: None,
            stop_unsent: false,
            run: None,
            locale: Locale::Ko,
            state_dir: None,
            // Without a clipboard of its own, a machine behind SSH hands the text to the terminal.
            copier: Box::new(|text| {
                terminal::copy(text, terminal::takes_osc52(|name| std::env::var(name).ok()))
            }),
            viewer: Arc::new(picture::open),
            picture: None,
            refusals: Vec::new(),
            notice: None,
            away: T::Connecting,
        }
    }

    /// The read-only home. Its feed and display settings belong to the caller.
    pub fn home_mut(&mut self) -> &mut Maedeup {
        &mut self.home
    }

    /// The message of the last action or change, as a catalog key.
    pub fn notice(&self) -> Option<T> {
        self.notice.as_ref().map(|n| n.text)
    }

    /// Where the engine keeps its files. Without it no screenshot opens.
    pub fn set_state_dir(&mut self, dir: PathBuf) {
        self.state_dir = Some(dir);
    }

    /// Replace the clipboard, for a test.
    pub fn set_copier(&mut self, copier: impl FnMut(&str) -> CopyRoute + 'static) {
        self.copier = Box::new(copier);
    }

    /// Replace the program that shows a screenshot, for a test. It runs on its own thread and
    /// tells whether the picture was shown.
    pub fn set_viewer(&mut self, viewer: impl Fn(&Path) -> bool + Send + Sync + 'static) {
        self.viewer = Arc::new(viewer);
    }

    /// The goal on the goal page.
    pub fn open_goal(&self) -> Option<&str> {
        self.goal
            .as_deref()
            .filter(|_| self.goal_page && self.over.is_empty())
    }

    /// Whether an answer or a new state is still awaited.
    pub fn busy(&self) -> bool {
        self.sent.is_some()
            || self.settling.is_some()
            || self.started.is_some()
            || self.picture.is_some()
    }

    /// Whether a key that ran after a moment closed the screen.
    pub fn closed(&self) -> bool {
        self.closed
    }

    pub fn connected(&self) -> bool {
        self.frame.is_some()
    }

    /// Where the terminal cursor belongs, so an input method composes at the text.
    pub fn cursor(&self) -> Option<Position> {
        self.cursor.get()
    }

    fn snapshot(&self) -> Option<&Snapshot> {
        self.frame.as_ref().map(|f| &*f.snapshot)
    }

    fn session(&self) -> Option<&Phase0Session> {
        find(self.snapshot()?, self.goal.as_deref()?)
    }

    /// The page of a goal that a module draws. A goal listed twice has no safe target.
    fn view<'a>(&'a self, s: &'a Snapshot, goal: &str) -> Option<(&'static Module, View<'a>)> {
        let mut goals = s.goals.iter().filter(|g| g.goal_id == goal);
        let (Some(row), None) = (goals.next(), goals.next()) else {
            return None;
        };
        let module = (self.modules)(row.phase)?;
        let current = self.goal.as_deref() == Some(goal);
        let answer = self
            .fetch
            .as_ref()
            .filter(|_| current)
            .and_then(|f| f.answer.as_ref());
        let view = View {
            snapshot: s,
            goal: row,
            locale: s.modes.locale,
            row: self.row,
            row_shown: self.row_shown.get(),
            row_read: self.row_read.get(),
            open: self
                .open
                .last()
                .filter(|_| current)
                .map(|(id, ..)| id.as_str()),
            found: answer.and_then(|a| a.as_ref().ok()),
            failed: matches!(answer, Some(Err(()))),
            result: self.result.as_ref().filter(|_| current),
            feedback: self.frame.as_ref().map_or(&[], ForegroundFrame::feedback),
        };
        (module.claims)(&view).map(|_| (module, view))
    }

    fn page(&self) -> Option<(&'static Module, View<'_>)> {
        self.view(self.snapshot()?, self.goal.as_deref()?)
    }

    /// What is drawn for a goal, or for the home if `goal` is empty.
    fn content(&self, s: &Snapshot, goal: &str) -> Option<Content> {
        if goal.is_empty() {
            let over = self.over_content(s);
            return over.or_else(|| Some(Self::home_content(s)));
        }
        if let Some(session) = find(s, goal) {
            return Some(Content::Phase0(Box::new(content(session))));
        }
        let (module, view) = self.view(s, goal)?;
        Some(page_content(module, &view))
    }

    fn basis(&self, goal: Option<&str>) -> Basis {
        let s = self.snapshot();
        let Some(goal) = goal else {
            return self.goals_but(self.compose.as_ref().and_then(|c| c.drafted.clone()));
        };
        let content = s.and_then(|s| {
            if goal.is_empty() {
                return Some(Self::home_content(s));
            }
            if let Some(session) = find(s, goal) {
                return Some(Content::Phase0(Box::new(content(session))));
            }
            let (module, view) = self.view(s, goal)?;
            let bare = View {
                row: 0,
                open: None,
                found: None,
                failed: false,
                result: None,
                feedback: &[],
                ..view
            };
            Some(page_content(module, &bare))
        });
        Basis::Goal(goal.to_owned(), content)
    }

    fn goals_but(&self, own: Option<String>) -> Basis {
        let mut goals = Vec::new();
        if let Some(s) = self.snapshot() {
            let empty = |goal: &str| {
                let mut all = s.phase0.iter();
                all.find(|p| p.goal_id == goal).is_none_or(intake::draft)
            };
            for goal in &s.goals {
                let id = &goal.goal_id;
                if own.as_ref() != Some(id) || goal.phase != Phase::Intake || !empty(id) {
                    goals.push(id.clone());
                }
            }
        }
        Basis::Goals(goals, own)
    }

    /// The same as `old`, read from the newest frame.
    fn basis_now(&self, old: &Basis) -> Basis {
        match old {
            Basis::Goal(goal, _) => self.basis(Some(goal)),
            Basis::Goals(_, draft) => self.goals_but(draft.clone()),
        }
    }

    /// The result of a request is unknown. A later state is worth a look, but it can come from
    /// anyone and never counts as a success.
    fn doubt(&mut self, text: T, basis: Basis, about: Option<String>) {
        self.report(text, about.clone());
        self.unsure = Some((basis, about));
        self.picture_word = None;
        self.look_again();
    }

    fn look_again(&mut self) {
        if self.frame.is_none() {
            return;
        }
        let Some((old, about)) = self.unsure.take() else {
            return;
        };
        if self.basis_now(&old) == old {
            self.unsure = Some((old, about));
        } else if !self.told_stop_unsent() {
            self.report(T::NewState, about);
        }
    }

    /// The person hears that a full stop was not sent. It sent nothing and changed nothing.
    fn told_stop_unsent(&self) -> bool {
        self.stop_unsent
            || self
                .notice
                .as_ref()
                .is_some_and(|n| n.text == T::StopUnsent)
    }

    /// The word on a picture still stands. It says nothing about the action before it.
    fn told_picture(&self) -> bool {
        let told = self.notice.as_ref().map(|n| n.text);
        self.picture_word.is_some() && self.picture_word == told
    }

    fn opened(&self) -> Option<String> {
        self.open.last().map(|(id, ..)| id.clone())
    }

    fn current(&self) -> Option<Content> {
        let goal = self.here();
        if goal.is_empty() && !self.at_home() {
            return None;
        }
        self.content(self.snapshot()?, &goal)
    }

    fn subject(&self) -> Option<Content> {
        match self.session().filter(|_| !self.at_home()) {
            Some(session) => Some(Content::Phase0(Box::new(subject(session)))),
            None => self.current(),
        }
    }

    fn phase(&self) -> Option<Phase> {
        let goal = self.goal.as_deref()?;
        let mut goals = self.snapshot()?.goals.iter();
        goals.find(|g| g.goal_id == goal).map(|g| g.phase)
    }

    /// The rows of `decide_now` that a page here can answer, or the home itself. Phase 0 answers
    /// on its own page.
    fn choices(&self) -> HashSet<String> {
        use orch_contract::TodoKind::{Phase0Waiting, PlanFailed, PrepFailed};
        let Some(s) = self.snapshot().filter(|_| {
            // Without the right to act every row is only to look at.
            self.frame.as_ref().is_some_and(ForegroundFrame::writable)
        }) else {
            return HashSet::new();
        };
        let views: Vec<_> = s
            .goals
            .iter()
            .filter_map(|g| self.view(s, &g.goal_id))
            .collect();
        let answered = |item: &orch_contract::TodoItem| {
            let phase0 = matches!(item.kind, Phase0Waiting | PrepFailed | PlanFailed)
                && item
                    .target
                    .as_ref()
                    .and_then(|t| find(s, &t.id))
                    .is_some_and(|session| waits(session).is_some());
            let on_page = views.iter().any(|(m, view)| (m.answers)(view, item));
            phase0 || on_page || control::decidable(item) || self.resumes(s, item)
        };
        let rows = s.todo.decide_now.iter().filter(|item| answered(item));
        rows.map(|item| item.item_id.clone()).collect()
    }

    /// Every goal with a page, and why it waits for the person if it does.
    fn pages(&self) -> Vec<(String, Option<T>)> {
        let Some(s) = self.snapshot() else {
            return Vec::new();
        };
        let mut all: Vec<_> = sessions(s).map(|p| (p.goal_id.clone(), waits(p))).collect();
        for goal in &s.goals {
            if let Some((module, view)) = self.view(s, &goal.goal_id) {
                let why = (module.claims)(&view).filter(|&why| why != T::InProgress);
                all.push((goal.goal_id.clone(), why));
            }
        }
        all
    }

    fn locale(&self) -> Locale {
        self.snapshot().map_or(self.locale, |s| s.modes.locale)
    }

    /// The engine's clock: its last reported time plus the time since.
    fn engine_now(&self, now: Instant) -> f64 {
        self.snapshot().map_or(0.0, |s| {
            s.at + now.saturating_duration_since(self.frame_at).as_secs_f64()
        })
    }

    fn tell(&mut self, text: T) {
        self.report(text, None);
    }

    /// Tell the result of a request about this goal.
    fn report(&mut self, text: T, about: Option<String>) {
        self.notice = Some(Notice {
            text,
            detail: None,
            about,
        });
    }

    fn repaint(&mut self, now: Instant) {
        self.painted.set(false);
        self.cut.set(false);
        self.shown_since = now;
    }

    /// Whether what is on the screen can have been read. Another size of the window shows other
    /// lines, so it counts as new content.
    fn read(&self, now: Instant) -> bool {
        let since = self.shown_since.max(self.sized_at.get());
        now.saturating_duration_since(since) >= SETTLE
    }

    /// Take in answers, then the newest frame. Call it before each drawing.
    pub fn update(&mut self, now: Instant) {
        self.turn = now;
        self.receive(now);
        self.keep_stop_notice(|screen| screen.go_on(now));
    }

    fn go_on(&mut self, now: Instant) {
        self.forget_interrupt(now);
        self.follow_mouse_setting(now);
        if self.alias == Some(true) && self.notice.is_none() && self.sent.is_none() {
            self.alias = Some(false);
            self.tell(T::AliasHint);
        }
        self.show_picture();
        self.follow(now);
        self.open_held(now);
        self.receive_cards();
        let choices = self.choices();
        self.home.set_choices(Some(choices));
        let writable = self.frame.as_ref().is_some_and(ForegroundFrame::writable);
        self.home.set_writable(writable);
        self.home
            .set_keys(self.row_keys(), self.card_keys(), self.quick_keys());
        self.home.refused = self.enter_refused();
        self.follow_settings();
        self.follow_alone(now);
        self.keep_canvas(now);
        self.follow_suggestions();
        self.see_rows(now);
        self.follow_events(now);
        self.look_up(now);
        self.mark_read(now);
        self.watch_attempt(now);
    }

    /// Run the open page's query, and again when the page or the connection changed.
    fn look_up(&mut self, now: Instant) {
        let Link::Live(watch) = &self.link else {
            return;
        };
        if self.frame.is_none() {
            return;
        }
        let wanted = self
            .page()
            .filter(|_| self.goal_page)
            .and_then(|(m, view)| {
                let bare = View {
                    found: None,
                    failed: false,
                    ..view
                };
                Some(((m.query)(&bare)?, Some(page_content(m, &bare))))
            });
        let wanted = match &self.compose {
            Some(compose) => Some((compose.look(), None)),
            None if !self.over.is_empty() => self.over_look().map(|look| (look, None)),
            None => wanted,
        };
        let Some((want, base)) = wanted else {
            self.fetch = None;
            // The person has left the page that the key was for.
            if mem::take(&mut self.refused) {
                self.notice.take_if(|n| n.text == T::Loading);
            }
            return;
        };
        let old = self.fetch.take();
        let (same, fresh) = old.as_ref().map_or((false, false), |f| {
            (f.want == want, f.want == want && f.base == base && !f.again)
        });
        let mut fetch = match old {
            Some(old) if fresh => old,
            old => {
                let old = old.filter(|_| same);
                Fetch {
                    reply: Reply::start(watch, &want),
                    want,
                    base,
                    late: old.as_ref().is_some_and(|f| f.late),
                    // The last answer stays readable, but nothing is sent until the next one.
                    answer: old.and_then(|f| f.answer),
                    again: false,
                }
            }
        };
        let got = match fetch.reply.as_ref().and_then(Reply::poll) {
            None => None,
            Some(Ok(found)) => Some(Ok(found)),
            Some(Err(LinkError::Offline)) => {
                fetch.reply = None;
                fetch.again = true;
                None
            }
            // It says nothing about the content, so the text typed about it stays too.
            Some(Err(LinkError::Late)) if matches!(fetch.answer, Some(Ok(_))) => {
                fetch.reply = None;
                fetch.late = true;
                self.refused = false;
                self.notice.take_if(|n| n.text == T::Loading);
                if self.notice.is_none() {
                    self.tell(T::LoadFailed);
                }
                None
            }
            Some(Err(_)) => Some(Err(())),
        };
        let mut changed = false;
        let mut name = None;
        if let Some(answer) = got {
            fetch.reply = None;
            let late = mem::take(&mut fetch.late);
            let refused = mem::take(&mut self.refused);
            let was = self
                .notice
                .take_if(|n| n.text == T::Loading || late && n.text == T::LoadFailed);
            if refused && was.is_some_and(|n| n.text == T::Loading) {
                // The answer can come before the refusal was ever drawn.
                self.tell(T::Changed);
            }
            changed = fetch.answer.as_ref() != Some(&answer);
            self.fetch = Some(fetch);
            if changed && self.at_last_event() {
                self.row = usize::MAX;
            } else if changed {
                name = self.row_name();
            }
            if let Some(fetch) = &mut self.fetch {
                fetch.answer = Some(answer);
            }
        } else {
            self.fetch = Some(fetch);
        }
        if changed {
            self.dialog = None;
            self.repaint(now);
            self.keep_draft(now);
            self.keep_row(name, now);
        }
    }

    /// Whether the page still waits for the answer it is drawn from.
    pub fn looking(&self) -> bool {
        self.fetch
            .as_ref()
            .is_some_and(|f| f.reply.is_some() || f.again)
    }

    /// Refuse a key that came before the page was there. What came of it stays on the screen once
    /// the page is there, since nothing else shows that the key did nothing.
    fn refuse(&mut self) {
        self.tell(T::Loading);
        self.refused = true;
    }

    /// Run the open page's lookup again, unless one is on its way. Its answer would be dropped,
    /// and the lookups run one after another. Every one ends, if only as too late.
    fn read_again(&mut self) {
        if let Some(fetch) = self.fetch.as_mut().filter(|f| f.reply.is_none()) {
            fetch.again = true;
        }
    }

    /// Whether the page shows the answer before one that came too late. The live view of a
    /// worker comes from elsewhere, and `r` is its log.
    fn outdated(&self) -> bool {
        self.fetch.as_ref().is_some_and(|f| f.late)
            && !matches!(self.over.last(), Some(over) if matches!(over.page, over::Page::Peek(..)))
    }

    /// Where the arrows start while nothing is selected: at the place of the line that went, so
    /// that who stops one card after another meets the next one, and not the full stop.
    fn first_line(&self) -> usize {
        // The top is no place to go on from: the line of the full stop can have come back there.
        self.gone_at.filter(|at| *at > 0).unwrap_or_else(|| {
            let rows = self.over_rows().unwrap_or_default();
            let card = rows.iter().position(|name| stop::is_card(name));
            card.unwrap_or(0)
        })
    }

    /// The page of what can be stopped is open. Its row never moves by itself: Enter there
    /// stops something, and the goal that was open before goes on.
    fn stopping(&self) -> bool {
        matches!(self.over.last(), Some(over) if over.page == over::Page::Stop)
    }

    fn row_name(&self) -> Option<String> {
        if let Some(rows) = self.over_rows() {
            return rows.get(self.row).cloned();
        }
        if self.at_home() {
            return None;
        }
        let (m, view) = self.page()?;
        (m.row_name)(&view, self.row)
    }

    /// Keep the selection on the row called `name` wherever it is now. An Enter must not go to
    /// the row that took its place.
    fn keep_row(&mut self, name: Option<String>, now: Instant) {
        let over = self.over_rows();
        if self.at_home() && over.is_none() {
            return;
        }
        let name = name.or_else(|| self.picked.take());
        let find = |rows: usize, named: &dyn Fn(usize) -> Option<String>| {
            let is = |i: &usize| name.is_some() && named(*i) == name;
            let at = Some(self.row).filter(is).or_else(|| (0..rows).find(is));
            (rows, at)
        };
        let found = match over {
            Some(rows) => Some(find(rows.len(), &|i| rows.get(i).cloned())),
            None => self
                .page()
                .map(|(m, view)| find((m.rows)(&view), &|i| (m.row_name)(&view, i))),
        };
        let Some((rows, at)) = found else {
            self.picked = name;
            return;
        };
        let bare = self.row == NO_ROW;
        if self.stopping() && at.is_none() && (bare || name.is_some()) {
            // What was selected is gone, and nothing is selected until the person selects it.
            let at = mem::replace(&mut self.row, NO_ROW);
            if !bare {
                self.gone_at = Some(at);
                self.repaint(now);
                if self.notice.is_none() && !self.busy() {
                    self.tell(T::RowGone);
                }
            }
            return;
        }
        self.row = at.unwrap_or(self.row.min(rows.saturating_sub(1)));
        if at.is_some() || name.is_none() {
            return;
        }
        if rows == 0 {
            // The page is not there yet, or has nothing that a key could act on.
            self.picked = name;
            return;
        }
        self.repaint(now);
        // What a request came to matters more, and its own row often goes with it.
        if self.notice.is_none() && !self.busy() {
            self.tell(T::RowGone);
        }
    }

    fn follow(&mut self, now: Instant) {
        let next = match &self.link {
            Link::Live(watch) => match watch.latest_frame() {
                Ok(frame) => {
                    self.absorb(frame, now);
                    return;
                }
                Err(_) => {
                    self.picked = self.row_name().or_else(|| self.picked.take());
                    // No row of the lost connection stays: it may be out of date.
                    self.frame = None;
                    self.dialog = None;
                    if let Some(fetch) = &mut self.fetch {
                        fetch.reply = None;
                        fetch.again = true;
                    }
                    self.repaint(now);
                    // The link publishes a loss before it answers the request that met it, and
                    // dropping the link waits for that answer. Take it in this same turn, or
                    // the page would say for one turn that the request is still being sent.
                    self.link = Link::Waiting(now + RETRY);
                    self.receive(now);
                    return;
                }
            },
            Link::Opening(opening) => match opening.try_recv() {
                Ok(Ok(watch)) => Link::Live(watch),
                Err(TryRecvError::Empty) => return,
                _ => Link::Waiting(now + RETRY),
            },
            Link::Waiting(at) if now < *at => return,
            Link::Waiting(_) => {
                let (tx, rx) = mpsc::channel();
                let connect = Arc::clone(&self.connect);
                let started = thread::Builder::new()
                    .name("orch-operate".into())
                    .spawn(move || drop(tx.send(connect())));
                match started {
                    Ok(_) => Link::Opening(rx),
                    Err(_) => Link::Waiting(now + RETRY),
                }
            }
        };
        self.link = next;
        if let Link::Live(watch) = &self.link
            && let Ok(frame) = watch.latest_frame()
        {
            self.absorb(frame, now);
        }
    }

    fn absorb(&mut self, frame: ForegroundFrame, now: Instant) {
        if self
            .frame
            .as_ref()
            .is_some_and(|f| Arc::ptr_eq(&f.snapshot, &frame.snapshot))
        {
            return;
        }
        let challenge = |f: &ForegroundFrame| f.challenge().map(|c| c.challenge_id.clone());
        let (before, phase) = (self.subject(), self.phase());
        let mut name = self.row_name();
        let asked = self.frame.as_ref().and_then(challenge);
        let asks = challenge(&frame);
        if self.frame.is_none()
            && self
                .notice
                .as_ref()
                .is_some_and(|n| matches!(n.text, T::Connecting | T::Offline | T::StoppedAway))
        {
            // It refused a key for want of this connection.
            self.notice = None;
            // The key changed nothing about a request whose result nobody knows.
            if let Some((_, about)) = &self.unsure {
                self.report(T::Unknown, about.clone());
            }
        }
        // The engine records a full stop, shows it and then ends. Only that record tells it
        // from any other loss.
        let stopped = frame.snapshot.engine.stops.iter().any(|s| s.scope == "all");
        self.away = if stopped { T::StoppedAway } else { T::Offline };
        let run = &frame.snapshot.run_id;
        let restarted = self.run.as_ref().is_some_and(|old| old != run);
        self.run = Some(run.clone());
        self.locale = frame.snapshot.modes.locale;
        self.history.follow(&frame.snapshot);
        if !self.told_stop_unsent()
            && !self.told_picture()
            && !self
                .notice
                .as_ref()
                .is_some_and(|n| matches!(n.text, T::Unknown | T::NoAnswer))
        {
            // The person has moved on from it.
            self.unsure = None;
        }
        let chosen = self
            .goal
            .as_ref()
            .and_then(|goal| self.last_questions.get(goal)?.get(self.row))
            .map(|q| q.question_id.clone());
        // The rest of a text that began without an engine can come only now.
        if self.frame.is_none()
            && let Some(ahead) = self.ahead.as_mut().filter(|a| a.typed)
        {
            ahead.at = now;
        }
        self.frame = Some(frame);
        self.frame_at = now;
        if !self.opened_once {
            // Only at the start: a later goal must never take the screen from the person.
            self.opened_once = true;
            // Results to read can wait on the home, a question cannot.
            let waiting = self
                .pages()
                .into_iter()
                .find(|(_, why)| why.is_some_and(|w| w != T::WaitFinish));
            if let Some((goal, _)) = waiting {
                self.goal = Some(goal);
                self.goal_page = true;
            }
        }
        // A lost connection has no phase to compare; the same goal comes back as it was.
        if phase.is_some() && phase != self.phase() {
            self.open.clear();
            if !self.stopping() {
                (name, self.picked) = (None, None);
            }
        }
        if asks.is_some()
            && asks != asked
            && self.goal != self.asker
            && let Some(goal) = self.asker.clone()
        {
            // The person went to another goal while the engine was making up its question.
            self.show(goal, now);
            name = None;
        }
        let after = self.subject();
        if asks.is_some() && (self.asker.is_some() || self.compose.is_some()) {
            self.goal_page = true;
        }
        if before != after || asked != asks {
            self.repaint(now);
        }
        if before != after {
            self.dialog = None;
            self.picking = false;
            self.at_input = false;
            self.refusals.clear();
            self.scroll.set(0);
            if let Some(s) = self.session().filter(|_| !self.stopping()) {
                self.row = s
                    .questions
                    .iter()
                    .position(|q| q.answer.is_none())
                    .unwrap_or(0);
            }
            self.keep_row(name, now);
            self.keep_draft(now);
        } else if name.is_some() && self.row_name() != name {
            // Rows that no request depends on came or went above it.
            self.keep_row(name, now);
        }
        self.note_questions(chosen);
        if self.goal_page && after.is_none() && asks.is_none() {
            self.goal_page = false;
            // A line written from that page has left it, and no goal moved.
            if self.compose.is_none() {
                self.tell(T::MovedOn);
            }
        }
        self.show_started(now);
        if restarted {
            // The new process may know nothing of what the old one had only taken.
            if let Some(waited) = self.settling.take().filter(|w| w.accepted) {
                self.doubt(T::Unknown, waited.basis, waited.about);
            }
            if self.started.is_some() {
                let goals = self.basis(None);
                self.close_compose(now);
                self.doubt(T::Unknown, goals, None);
            }
        }
        let arrived = self.settling.as_ref().is_some_and(|w| {
            let current = self.snapshot().and_then(|s| self.content(s, &w.goal));
            current.as_ref() != Some(&w.old)
        });
        if arrived {
            self.settling = None;
        }
        self.look_again();
    }

    /// Text typed for one question or stage never goes to another.
    fn keep_draft(&mut self, now: Instant) {
        let keep = self.draft.borrow().as_ref().is_none_or(|draft| {
            if draft.purpose == Purpose::Goal {
                return self.compose.is_some();
            }
            if let Purpose::Page { about, .. } = &draft.purpose {
                return self.goal.as_ref() == Some(&draft.goal)
                    && match about {
                        Some(about) => self.current().is_some_and(|now| about.keeps(&now)),
                        None => self.page().is_some(),
                    };
            }
            self.session().is_some_and(|s| {
                s.goal_id == draft.goal
                    && match &draft.purpose {
                        Purpose::Answer {
                            question_id,
                            prompt,
                        } => {
                            s.phase == Phase::Questioning
                                && s.questions.iter().any(|q| {
                                    q.question_id == *question_id && q.prompt.text == *prompt
                                })
                        }
                        Purpose::Blueprint => {
                            s.phase == Phase::Blueprint
                                && (s.blueprint.is_some() || self.design_failed(s))
                        }
                        Purpose::Plan => matches!(s.phase, Phase::Planning | Phase::Launching),
                        Purpose::Goal | Purpose::Page { .. } => false,
                    }
            })
        });
        if !keep {
            self.draft.replace(None);
            // The person may be in the middle of the text.
            self.ahead = Some(Ahead {
                typed: true,
                enter: true,
                ..Ahead::new(KeyCode::Null, now)
            });
            self.tell(T::DraftDropped);
        }
    }

    fn receive(&mut self, now: Instant) {
        self.receive_stop();
        self.receive_exit();
        self.keep_stop_notice(|screen| screen.receive_answer(now));
    }

    /// Run what happens without the person. None of it covers the word on a full stop, which
    /// stays until a newer one or until the person does something else.
    fn keep_stop_notice(&mut self, run: impl FnOnce(&mut Self)) {
        let about_stop = |n: &Notice| {
            matches!(
                n.text,
                T::StopSent | T::StopDone | T::StopUnsent | T::StopUnknown
            )
        };
        let stop = self.notice.take_if(|n| about_stop(n));
        self.stop_unsent = stop.as_ref().is_some_and(|n| n.text == T::StopUnsent);
        run(self);
        self.stop_unsent = false;
        if stop.is_some() && !self.notice.as_ref().is_some_and(about_stop) {
            self.notice = stop;
        }
    }

    fn receive_stop(&mut self) {
        if let Some(stop) = &self.stop {
            match stop.try_recv() {
                Err(TryRecvError::Empty) => {}
                Ok(Ok(r)) if matches!(r.status, ActionStatus::Done | ActionStatus::Accepted) => {
                    self.stop = None;
                    self.tell(T::StopDone);
                }
                // The link says so only of a request that it never handed over.
                Ok(Err(LinkError::Offline | LinkError::Late)) => {
                    self.stop = None;
                    self.tell(T::StopUnsent);
                }
                _ => {
                    self.stop = None;
                    self.tell(T::StopUnknown);
                }
            }
        }
    }

    fn receive_answer(&mut self, now: Instant) {
        let Some(sent) = &self.sent else { return };
        let result = match sent.reply.try_recv() {
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err(LinkError::Offline),
            Ok(result) => result,
        };
        let Some(sent) = self.sent.take() else { return };
        let about = sent.about;
        let same_goal = self.here() == sent.goal;
        let here = same_goal && self.opened() == sent.open;
        let took =
            |r: &ActionResponse| matches!(r.status, ActionStatus::Done | ActionStatus::Accepted);
        self.hand.answered(result.as_ref().is_ok_and(took));
        let opened = result.as_ref().ok().filter(|r| took(r));
        let opened = opened.and_then(|r| match &r.result {
            Some(ActionResult::Goal { goal_id }) => Some(goal_id.clone()),
            _ => None,
        });
        if self.fill_draft(opened, now) {
            return;
        }
        let asks = |r: &ActionResponse| r.status == ActionStatus::NeedsConfirm;
        if !result.as_ref().is_ok_and(asks) {
            self.cards.answered(result.as_ref().is_ok_and(took));
        }
        // What a page over the home lists does not come with the feed, so it is read again.
        if !self.over.is_empty()
            && !result.as_ref().is_ok_and(asks)
            && let Some(fetch) = &mut self.fetch
        {
            fetch.again = true;
        }
        let response = match result {
            Ok(response) => response,
            Err(error) => {
                let live = matches!(&self.link, Link::Live(w) if w.latest_frame().is_ok());
                match error {
                    LinkError::ReadOnly => self.report(T::NoRights, about),
                    LinkError::InvalidAction => self.report(T::NotNow, about),
                    // The one before may have been carried out, so nobody is told to try again.
                    LinkError::Late if let Some((basis, about)) = sent.doubted => {
                        self.doubt(T::NoAnswer, basis, about);
                    }
                    LinkError::Late => self.report(T::Late, about),
                    LinkError::StaleSkills => self.report(T::Stale, about),
                    LinkError::NoConfirmation => self.report(T::Changed, about),
                    LinkError::Expired => self.report(T::Expired, about),
                    LinkError::NoAnswer if live => self.doubt(T::NoAnswer, sent.basis, about),
                    _ => self.doubt(T::Unknown, sent.basis, about),
                }
                return;
            }
        };
        match response.status {
            ActionStatus::Done | ActionStatus::Accepted => {
                if sent.from_draft {
                    self.draft.replace(None);
                } else if self.compose.is_some() {
                    // The sentence named an action, so it starts no goal (§18.1).
                    self.close_compose(now);
                }
                let accepted = response.status == ActionStatus::Accepted;
                // The engine calls feedback done once it is stored. Only a later receipt event
                // says that a card took it, so no answer is told as an effect (§25.5).
                let feedback = |r: &Receipt| parse_id(&r.receipt_id, Some(Kind::Feedback)).is_ok();
                let text = match &response.receipt {
                    Some(receipt) if feedback(receipt) => T::FeedbackReceived,
                    _ if accepted => T::Received,
                    _ => T::Done,
                };
                self.report(text, about.clone());
                // Another goal or item can be on the page by now, and this says nothing about it.
                self.result = response.result.filter(|_| here);
                self.open_result();
                if matches!(self.result, Some(ActionResult::WorkspacePath { .. })) {
                    // The open folder adds a choice to the page.
                    self.read_again();
                }
                if let (Some(ActionResult::Goal { goal_id }), true) =
                    (&self.result, self.compose.is_some())
                {
                    self.started = Some(goal_id.clone());
                    self.show_started(now);
                }
                // The effect can arrive before this answer or after it. A receipt is told apart
                // from its effect: the page goes on, and shows the outcome when it comes.
                let waits = accepted && response.receipt.is_none();
                if waits || sent.settles {
                    let current = self.snapshot().and_then(|s| self.content(s, &sent.goal));
                    self.settling =
                        sent.before
                            .filter(|old| current.as_ref() == Some(old))
                            .map(|old| Settling {
                                goal: sent.goal,
                                about,
                                old,
                                basis: sent.basis,
                                accepted,
                            });
                }
                if let Some(id) = sent.question.filter(|_| same_goal) {
                    self.advance(&id, now);
                }
                if sent.from_draft {
                    // The page below has its own meaning for Enter.
                    self.repaint(now);
                }
            }
            ActionStatus::Stale => {
                self.report(T::Stale, about);
                // The link connected again, and takes no choice of what it answered before.
                if let Some(fetch) = &mut self.fetch {
                    fetch.again = true;
                }
            }
            ActionStatus::NeedsConfirm => {
                self.asked_in_doubt = sent.doubted;
                self.notice = None;
            }
            _ => {
                let locale = self.locale();
                self.notice = Some(Notice {
                    text: T::Rejected,
                    detail: response
                        .error
                        .as_ref()
                        .map(|e| mapping::notice(locale, &e.message)),
                    about,
                });
                if let Some(ActionResult::Violations { violations }) =
                    response.result.filter(|_| same_goal)
                {
                    self.refusals = violations;
                }
            }
        }
    }

    /// After an answer, the next question without one.
    fn advance(&mut self, answered: &str, now: Instant) {
        let Some(s) = self.session() else { return };
        let count = s.questions.len();
        let next = (1..count)
            .map(|i| (self.row + i) % count)
            .find(|&i| s.questions[i].answer.is_none() && s.questions[i].question_id != answered);
        if let Some(row) = next {
            self.row = row;
            // The person did not choose this question, so it has to be read first.
            self.repaint(now);
        }
    }

    /// Returns true when the person leaves the screen. Leaving sends nothing: the holder of the
    /// foreground lease asks what happens to running goals (§26.7).
    #[must_use]
    pub fn handle(&mut self, event: Event, now: Instant) -> bool {
        match event {
            Event::Key(key) => self.key(key, now),
            Event::Paste(text) => {
                self.paste(&text, now);
                false
            }
            Event::Mouse(event) => {
                self.pointer(event, now);
                false
            }
            Event::Resize(width, height) => {
                self.mouse.get_mut().resize(width, height);
                false
            }
            Event::FocusLost => {
                self.mouse.get_mut().cancel_gesture();
                false
            }
            _ => false,
        }
    }

    fn paste(&mut self, text: &str, now: Instant) {
        self.take_alone();
        if self.palette.is_some() {
            return self.paste_in_palette(text);
        }
        let choosing = self.compose.as_ref().is_some_and(|c| c.choosing);
        if choosing {
            return;
        }
        if self.dialog.is_some() || self.asking() || self.draft.get_mut().is_none() {
            return self.drop_paste(text, now);
        }
        if self.busy() {
            return;
        }
        let mut result = None;
        if let Some(draft) = self.draft.get_mut() {
            let mut clean = paste::plain(text).replace('\t', " ");
            let one_line = draft.purpose.one_line();
            if one_line {
                clean = clean.trim_end().replace('\n', " ");
            }
            result = Some(draft.editor.insert_paste(&clean, !one_line));
        }
        match result {
            Some(Ok(true)) => self.tell(T::Masked),
            Some(Err(())) => self.tell(T::TooLong),
            _ => {}
        }
        if self.find_files(false) {
            self.repaint(now);
        }
    }

    /// A paste that no line takes is told, and the Enter after it runs nothing.
    /// A line break or blanks count too: the person pasted something and may end it.
    fn drop_paste(&mut self, text: &str, now: Instant) {
        // Without a frame nobody knows yet whether a line opens, and the text may go on there.
        let writable = self.frame.as_ref().is_none_or(ForegroundFrame::writable);
        if !writable || paste::plain(text).is_empty() {
            return;
        }
        let waited = self.ahead.is_some();
        let asks = self.dialog.is_some() || self.asking();
        let ahead = self
            .ahead
            .get_or_insert_with(|| Ahead::new(KeyCode::Null, now));
        (ahead.typed, ahead.enter, ahead.at) = (true, true, now);
        ahead.pasted = true;
        if waited && !asks {
            self.drop_typed();
        } else {
            self.tell(T::PasteDropped);
        }
    }

    fn asking(&self) -> bool {
        self.frame.as_ref().is_some_and(|f| f.challenge().is_some())
    }

    fn key(&mut self, key: KeyEvent, now: Instant) -> bool {
        use KeyCode::{BackTab, Char, Down, End, Enter, Esc, PageDown, PageUp, Tab, Up};
        if key.kind == KeyEventKind::Release {
            return false;
        }
        self.held = false;
        let typing = self.draft.get_mut().is_some() && self.dialog.is_none() && !self.asking();
        let modifiers = key.modifiers - KeyModifiers::SHIFT;
        let literal = typing && modifiers == KeyModifiers::ALT && key.code == Char('!');
        // The emergency stop works on every page, over every dialog and while typing (§26.11).
        if key.code == Char('!') && modifiers.is_empty() {
            if key.kind == KeyEventKind::Press {
                self.take_alone();
                self.stop_all();
            }
            return false;
        }
        let movement = matches!(key.code, Up | Down | PageUp | PageDown);
        let writes = typing || self.palette.is_some();
        if key.kind == KeyEventKind::Repeat && !movement && !(writes && key.code != Enter) {
            return false;
        }
        // A held Enter must not run on into whatever its first press opened.
        if key.code == Enter
            && self
                .last_enter
                .replace(now)
                .is_some_and(|t| now.saturating_duration_since(t) < SETTLE)
        {
            return false;
        }
        let alone = self.take_alone();
        if modifiers == KeyModifiers::CONTROL && matches!(key.code, Char('c' | 'q')) {
            return self.interrupt(key.code == Char('c'), now);
        }
        self.interrupted = None;
        if modifiers == KeyModifiers::CONTROL && key.code == Char('t') {
            self.toggle_mouse();
            return false;
        }
        if key.code == Esc && self.mouse.get_mut().clear_selection() {
            self.notice = None;
            return false;
        }
        if (self.asking() || self.dialog.is_some())
            && matches!(key.code, Enter | Esc)
            && self.ahead.take_if(|a| a.pasted).is_some()
            && key.code == Enter
        {
            // It ends a text that was pasted, and does not answer the question.
            self.tell(T::PasteDropped);
            return false;
        }
        if self.asking() {
            match key.code {
                Enter if modifiers.is_empty() => self.confirm(now),
                Esc => self.back(now),
                _ => {}
            }
            return false;
        }
        if self.dialog.is_some() {
            match key.code {
                Enter if modifiers.is_empty() && self.ready(now) => self.answer(None, now),
                Char(c @ '1'..='9') if modifiers.is_empty() => {
                    let n = c as usize - '1' as usize;
                    let listed = self.dialog.as_ref().map_or(0, |d| d.answers.len());
                    if listed > 1 && n < listed && self.ready(now) {
                        // Held, it must not answer the question that this answer opens.
                        self.last_act = Some((key.code, 0, now));
                        self.answer(Some(n), now);
                    }
                }
                Up | Down => {
                    if let Some(dialog) = &mut self.dialog {
                        let last = dialog.answers.len() - 1;
                        dialog.row = match key.code {
                            Up => dialog.row.saturating_sub(1),
                            _ => last.min(dialog.row + 1),
                        };
                    }
                }
                Esc => self.back(now),
                _ => {}
            }
            return false;
        }
        if self.leaving.is_some() {
            self.choose_exit(key.code, now);
            return false;
        }
        if modifiers == KeyModifiers::CONTROL && key.code == Char('p') {
            if self.palette.take().is_none() {
                self.open_palette(now);
            }
            return false;
        }
        if self.palette.is_some() {
            return self.palette_key(key, now);
        }
        if typing && modifiers == KeyModifiers::CONTROL && key.code == Char('e') {
            self.edit_paste();
            return false;
        }
        let latin = match key.code {
            Char(c) => Char(dubeolsik(c).unwrap_or(c)),
            code => code,
        };
        if latin != key.code && !typing && self.alias.is_none() {
            self.alias = Some(true);
        }
        if self.compose.as_ref().is_some_and(|c| c.choosing) {
            self.choose_folder(latin, now);
            return false;
        }
        if self.picking {
            self.choose_playbook(latin, now);
            return false;
        }
        if self.started.is_some() {
            if key.code == Esc {
                self.close_compose(now);
            }
            return false;
        }
        if typing {
            if let Some(closes) = self.canvas_key(key, alone, now) {
                return closes;
            }
            self.type_key(key, literal, now);
            return false;
        }
        if !modifiers.is_empty() {
            return false;
        }
        let code = latin;
        if self.typed_ahead(code, modifiers == key.modifiers, now) {
            return false;
        }
        if code == Char('q') {
            return self.quit(now);
        }
        if !self.goal_page && self.over.is_empty() {
            if matches!(code, Char('g' | '/'))
                && matches!(self.home.page(), HomePage::Home | HomePage::Welcome)
            {
                if code == Char('/') || self.pages().is_empty() {
                    if self.busy() {
                        self.tell(T::LineWaits);
                        self.ahead = Some(Ahead::new(code, now));
                    } else {
                        self.open_compose(now);
                    }
                } else {
                    self.open_page(now);
                }
                return false;
            }
            if self.home.names("y") && matches!(code, Char('y' | 'n')) {
                self.answer_alerts(code == Char('y'), now);
                return false;
            }
            if self.began_early(code) {
                // The Enter of a text that was pasted before is still to come.
                let ahead = self
                    .ahead
                    .get_or_insert_with(|| Ahead::new(KeyCode::Null, now));
                (ahead.typed, ahead.at) = (true, now);
                self.drop_typed();
                return false;
            }
            if self.home.page() == HomePage::Home
                && (self.run_home_key(code, now) || self.act_on_home(code, now))
            {
                return false;
            }
            return self.home.key(key);
        }
        if code != Char('q') && self.hold_countdown(code, now) {
            return false;
        }
        match code {
            Esc if !self.over.is_empty() => self.close_over(now),
            BackTab if !self.over.is_empty() => {}
            End if self
                .over
                .last()
                .is_some_and(|o| matches!(o.page, over::Page::Events(_))) =>
            {
                self.last_event(now);
            }
            Esc if self.settling.is_some() => {
                // What it would have opened stays closed.
                self.settling = None;
                self.hand.stay();
                self.notice = None;
            }
            Esc if self.answering() => {
                if self.at_input {
                    self.ask(T::AskDiscard, P::Phase0Cancel {}, now);
                } else {
                    self.at_input = true;
                    self.scroll.set(0);
                    self.notice = None;
                    self.repaint(now);
                }
            }
            Enter if self.at_input => {
                self.at_input = false;
                self.repaint(now);
            }
            Char('g') if self.answering() => self.leave_page(now),
            Esc if !self.open.is_empty() => {
                if let Some((_, row, name)) = self.open.pop() {
                    (self.row, self.picked) = (row, name);
                }
                self.result = None;
                self.scroll.set(0);
                self.refusals.clear();
                self.notice = None;
                self.repaint(now);
                let read = self.page().is_some_and(|(m, view)| {
                    let bare = View {
                        found: None,
                        failed: false,
                        ..view
                    };
                    let want = (m.query)(&bare);
                    want.is_none() || want.as_ref() == self.fetch.as_ref().map(|f| &f.want)
                });
                if read {
                    self.keep_row(None, now);
                }
            }
            Esc => self.leave_page(now),
            Tab | BackTab if self.over.is_empty() => self.switch(code == Tab, now),
            _ => {
                let over = self.over_rows().map(|rows| rows.len());
                let rows = match (self.session(), self.page()) {
                    _ if !self.over.is_empty() => over.unwrap_or(0),
                    (Some(s), _) if self.answering() && !self.at_input => s.questions.len(),
                    (None, Some((m, view))) => (m.rows)(&view),
                    _ => 0,
                };
                if rows > 0 && matches!(code, Up | Down) {
                    self.row = if self.row == NO_ROW {
                        self.landed = Some(now);
                        self.repaint(now);
                        self.first_line().min(rows - 1)
                    } else if code == Up {
                        self.row.saturating_sub(1)
                    } else {
                        (self.row + 1).min(rows - 1)
                    };
                    self.picked = None;
                    self.scroll.set(0);
                } else if movement || code == End {
                    let at = self.scroll.get();
                    // Drawing turns it on again at the last line.
                    self.follow.set(code == End);
                    // Drawing clamps the offset to the text.
                    self.scroll.set(match code {
                        Up => at.saturating_sub(1),
                        Down => at.saturating_add(1),
                        PageUp => at.saturating_sub(10),
                        PageDown => at.saturating_add(10),
                        _ => u16::MAX,
                    });
                } else {
                    self.act(code, now);
                }
            }
        }
        false
    }

    /// Do what the question on the screen was answered with: the marked answer, or this one.
    fn answer(&mut self, row: Option<usize>, now: Instant) {
        let Some(mut dialog) = self.dialog.take() else {
            return;
        };
        match dialog.answers.swap_remove(row.unwrap_or(dialog.row)).1 {
            // The link takes a full stop only as the one of `!`.
            Some(request) if matches!(request.params, P::Stop { target: None, .. }) => {
                self.close_compose(now);
                self.stop_all();
            }
            Some(request) => {
                let written = matches!(request.params, P::Phase0Start { .. });
                self.submit_request(request, written, now);
            }
            None => self.start_new(false, now),
        }
    }

    fn open_page(&mut self, now: Instant) {
        let pages = self.pages();
        if let Some((goal, _)) = first_page(&pages).cloned() {
            self.show(goal, now);
        }
    }

    fn show(&mut self, goal: String, now: Instant) {
        self.goal = Some(goal);
        self.goal_page = true;
        self.close_all_over();
        self.row = 0;
        self.picked = None;
        self.at_input = false;
        self.picking = false;
        self.details = false;
        self.open.clear();
        self.result = None;
        self.fetch = None;
        self.scroll.set(0);
        self.refusals.clear();
        self.notice = None;
        self.repaint(now);
    }

    fn switch(&mut self, forward: bool, now: Instant) {
        let goals: Vec<_> = self.pages().into_iter().map(|(goal, _)| goal).collect();
        if goals.len() < 2 {
            return;
        }
        let at = goals
            .iter()
            .position(|g| Some(g) == self.goal.as_ref())
            .unwrap_or(0);
        let step = if forward { 1 } else { goals.len() - 1 };
        self.show(goals[(at + step) % goals.len()].clone(), now);
    }

    fn leave_page(&mut self, now: Instant) {
        self.goal_page = false;
        self.at_input = false;
        self.result = None;
        self.repaint(now);
        if self.home.page() == HomePage::Welcome {
            let _ = self
                .home
                .key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        }
    }

    /// Close the topmost of confirmation, dialog and input line.
    fn back(&mut self, now: Instant) {
        if self.asking() {
            if let Link::Live(watch) = &self.link {
                let _ = watch.cancel();
            }
            self.tell(T::Cancelled);
        } else if self.dialog.take().is_some() {
            self.tell(T::Cancelled);
        } else if let Some(leaving) = &self.leaving {
            if leaving.waits() {
                return;
            }
            self.leaving = None;
            self.notice = None;
        } else if self.sent.is_none() && self.compose.is_some() {
            let blank = self.canvas_blank();
            let from = self.compose.as_mut().and_then(|c| c.from.take());
            self.canvas_closed = true;
            self.close_compose(now);
            if let Some(goal) = from {
                self.show(goal, now);
            }
            if !blank {
                self.tell(T::Cancelled);
            }
        } else if self.sent.is_none() {
            self.draft.replace(None);
            self.notice = None;
        }
        self.repaint(now);
    }

    fn stop_all(&mut self) {
        if self.stop.is_some() {
            return;
        }
        let allowed = self.frame.as_ref().map(ForegroundFrame::can_stop);
        match (&self.link, allowed) {
            (Link::Live(watch), Some(true)) => match watch.stop_all(request_id()) {
                Ok(reply) => {
                    self.stop = Some(reply);
                    self.dialog = None;
                    self.leaving = None;
                    self.tell(T::StopSent);
                }
                Err(_) => self.tell(T::StopUnsent),
            },
            (_, Some(false)) => self.tell(T::NoRights),
            _ => self.tell(T::StopUnsent),
        }
    }

    /// Whether a request may go out for what is on the screen. Says why when it may not.
    fn ready(&mut self, now: Instant) -> bool {
        if self.busy() || self.held {
            return false;
        }
        let latest = match &self.link {
            Link::Live(watch) => watch.latest_frame().ok(),
            _ => None,
        };
        let Some(latest) = latest else {
            self.tell(self.away);
            return false;
        };
        if !latest.writable() {
            self.absorb(latest, now);
            self.tell(T::NoRights);
            return false;
        }
        if self.fetch.as_ref().is_some_and(|f| f.late) {
            // Over a line that is written, Enter is the key that reads an old page again.
            let asks = !self.looking() && self.draft.get_mut().is_some();
            self.read_again();
            if asks {
                self.tell(T::Loading);
                return false;
            }
        }
        if self.looking() {
            self.refuse();
            return false;
        }
        if self.cut.get() {
            self.tell(T::Widen);
            return false;
        }
        if !self.painted.get() {
            self.tell(T::Changed);
            return false;
        }
        // A heartbeat replaces the frame every few seconds. Go on with the newest one, but only
        // if this goal still reads as it was drawn.
        let same = self.compose.is_some()
            || self.content(&latest.snapshot, &self.here()) == self.current();
        self.absorb(latest, now);
        if !same || !self.read(now) {
            self.tell(T::Changed);
            return false;
        }
        true
    }

    fn send(&mut self, params: P, blueprint: Option<BlueprintRef>, from_draft: bool, now: Instant) {
        if let Some(goal) = &self.goal {
            let mut request = self.about(goal, params);
            request.expect.blueprint = blueprint;
            self.submit_request(request, from_draft, now);
        }
    }

    /// A request about the goal. A failure offers its choices on a row of the to-do list too, and
    /// the link then takes them only with that row, as it was drawn.
    fn about(&self, goal: &str, params: P) -> Request {
        let action = params.action();
        let mut request = Request::about(goal, params);
        let mut rows = self.snapshot().into_iter().flat_map(|s| &s.todo.decide_now);
        if let Some(row) = rows.find(|i| {
            i.target == request.target && i.actions.iter().any(|a| a.action == Some(action))
        }) {
            request.item_id = Some(row.item_id.clone());
            request.expect.item_version = Some(row.version);
        }
        request
    }

    fn submit_request(&mut self, request: Request, from_draft: bool, now: Instant) {
        let request = match &mut self.compose {
            Some(compose) => compose.first(request),
            None => request,
        };
        let before = self.current();
        // Whatever the person did not confirm is over.
        self.cards.sent = false;
        let Request {
            params,
            target,
            item_id,
            expect,
            diagnosed,
        } = request;
        let shown = match self.fetch.as_ref().and_then(|f| f.answer.as_ref()) {
            Some(Ok(Found::Diagnosis(shown))) if diagnosed => Some(Arc::clone(shown)),
            _ if diagnosed => return self.tell(T::NotNow),
            _ => None,
        };
        let question = match &params {
            P::Phase0Answer { question_id, .. } => Some(question_id.clone()),
            _ => None,
        };
        // The goal page answers these with new content. An answer can repeat the recorded one, and
        // a pause of the whole queue changes no page.
        let settles = matches!(before, Some(Content::Phase0(_)))
            && !matches!(
                params,
                P::Phase0Answer { .. } | P::BlueprintExport {} | P::Pause { .. } | P::Resume { .. }
            );
        let goal = self.here();
        let starts = matches!(params, P::Phase0Start { .. });
        let basis = self.basis((!starts).then_some(goal.as_str()));
        // Without a target it concerns more than the goal whose page it was sent from.
        let about = match (&target, self.snapshot()) {
            (Some(target), Some(s)) if self.at_home() || self.compose.is_some() => {
                home::goal_of(s, target)
            }
            _ => self.goal.clone().filter(|_| target.is_some()),
        };
        let named = match &params {
            P::OfferingEnable { offering_id } | P::OfferingDisable { offering_id } => {
                Some(mapping::route_and_id(self.locale(), offering_id))
            }
            // Only the release of a hold is asked about, and another row may be selected by then.
            P::OneWayApprove { .. } => self.snapshot().and_then(|s| {
                let mut rows = s.todo.decide_now.iter();
                let row = rows.find(|row| Some(&row.item_id) == item_id.as_ref())?;
                Some(mapping::notice(s.modes.locale, &row.title))
            }),
            // The question speaks of the hold alone.
            P::HoldAcceptReplan { .. } => {
                let rows = self.snapshot().map(|s| &s.todo.decide_now);
                let mut rows = rows.into_iter().flatten();
                let row = rows.find(|row| Some(&row.item_id) == item_id.as_ref());
                let row = row.and_then(|row| row.premise_report.as_ref());
                let seen = shown
                    .as_ref()
                    .and_then(|d| d.report().premise_report.as_ref());
                let weakens = seen.or(row).is_some_and(|report| report.weakens_acceptance);
                weakens.then(|| T::Weakens.text(self.locale()).to_owned())
            }
            _ => None,
        };
        let request = ActionRequest::new(request_id(), params, item_id, target, expect);
        let sent = self.admitted(now, |watch, frame| match &shown {
            Some(shown) => watch.act_on_diagnosis(
                frame,
                request.request_id.clone(),
                Arc::clone(shown),
                request.params.clone(),
            ),
            None => watch.act_from_frame(frame, request.clone()),
        });
        match sent {
            Ok(reply) => {
                self.asker = self.goal.clone().filter(|_| !self.at_home());
                self.asked = about.clone();
                self.named = named;
                self.sent = Some(Sent {
                    reply,
                    goal,
                    about,
                    open: self.opened(),
                    question,
                    from_draft,
                    settles,
                    basis,
                    before,
                    doubted: self.unsure.take(),
                });
                self.result = None;
                self.refusals.clear();
                self.notice = None;
            }
            Err(LinkError::ReadOnly) => self.tell(T::NoRights),
            Err(LinkError::Offline) => self.tell(self.away),
            Err(_) => self.tell(T::Changed),
        }
    }

    /// Hand a request over from the newest frame. The link takes one only from the frame it
    /// published last, and a heartbeat can replace that after [`Self::ready`] looked. Such a
    /// refusal queued nothing, so the same request is handed over again, but only while its
    /// page and the rights read exactly as they did.
    fn admitted<R>(
        &mut self,
        now: Instant,
        hand_over: impl Fn(&ForegroundWatch, &ForegroundFrame) -> Result<R, LinkError>,
    ) -> Result<R, LinkError> {
        const TRIES: usize = 3;
        let mut tries = 1;
        loop {
            let (Some(frame), Link::Live(watch)) = (&self.frame, &self.link) else {
                return Err(LinkError::Offline);
            };
            let refused = match hand_over(watch, frame) {
                Err(LinkError::InvalidAction) if tries < TRIES => LinkError::InvalidAction,
                result => return result,
            };
            let latest = watch.latest_frame()?;
            let (old, new) = (&frame.snapshot, &latest.snapshot);
            let same = !Arc::ptr_eq(old, new)
                && old.run_id == new.run_id
                && old.seq <= new.seq
                && latest.writable()
                && frame.challenge().is_none()
                && latest.challenge().is_none()
                && (self.goal.is_none() && !self.at_home()
                    || self.content(new, &self.here()) == self.content(old, &self.here()));
            if !same {
                return Err(refused);
            }
            self.absorb(latest, now);
            tries += 1;
        }
    }

    fn confirm(&mut self, now: Instant) {
        if self.sent.is_some() {
            return;
        }
        if self.cut.get() {
            return self.tell(T::Widen);
        }
        if !self.painted.get() || !self.read(now) {
            return self.tell(T::Changed);
        }
        let engine_now = self.engine_now(now);
        let (Some(frame), Link::Live(watch)) = (&self.frame, &self.link) else {
            return;
        };
        let Some(id) = frame.challenge().map(|c| c.challenge_id.clone()) else {
            return;
        };
        match watch.confirm(&id, request_id(), engine_now) {
            Ok(reply) => {
                self.sent = Some(Sent {
                    reply,
                    goal: self.here(),
                    about: self.asked.clone(),
                    open: self.opened(),
                    question: None,
                    // The page of a new goal closes on the answer, and its line with it.
                    from_draft: self.compose.is_none() && self.draft.borrow().is_some(),
                    settles: !self.at_home() && self.session().is_some(),
                    basis: self.basis(Some(&self.here())),
                    before: self.current(),
                    doubted: self.asked_in_doubt.take(),
                });
                self.notice = None;
            }
            Err(_) => self.tell(self.away),
        }
    }

    fn design_failed(&self, s: &Phase0Session) -> bool {
        self.snapshot().is_some_and(|all| design_failed(all, s))
    }

    fn write(&mut self, purpose: Purpose, now: Instant) {
        let Some(goal) = self.goal.clone() else {
            return;
        };
        if self.ready(now) {
            self.open_line(goal, purpose);
        } else {
            self.expect_text(now);
        }
    }

    /// The last key opened no input line. Without the rights nothing typed after it is sent.
    fn expect_text(&mut self, now: Instant) {
        let writable = self.frame.as_ref().is_some_and(ForegroundFrame::writable);
        let opens = self.last_act.filter(|_| writable).map(|(code, ..)| code);
        self.ahead = opens.map(|opens| Ahead::new(opens, now));
    }

    /// Whether this key belongs to a text that the person began to type before its input line
    /// could open. Its letters would run other keys, and its Enter would approve the page.
    fn typed_ahead(&mut self, code: KeyCode, plain: bool, now: Instant) -> bool {
        use KeyCode::{Backspace, Char, Enter};
        let Some(mut ahead) = self.ahead.take() else {
            return false;
        };
        // Who may only read has no line for the rest of a text, and sends nothing.
        if self.frame.as_ref().is_some_and(|f| !f.writable()) {
            return false;
        }
        let passed = now.saturating_duration_since(ahead.at);
        let settled = passed >= SETTLE;
        // The same key asks for the line again, unless it is held or a letter of the text.
        let again = code == ahead.opens && !ahead.typed;
        // `4` brought a question back into view, and this is another answer to it.
        let answers = ahead.opens == Char('4') && matches!(code, Char('1'..='3' | 's'));
        let text = matches!(code, Char(_) | Enter | Backspace);
        let meant = passed > 2 * SETTLE
            || settled && (again || answers && !ahead.typed)
            || ahead.insists(code, passed);
        if !text || meant && !(ahead.enter && code == Enter) {
            // The Enter of the text is still to come, unless the person leaves the page.
            let stays = !matches!(code, KeyCode::Esc | KeyCode::Tab | KeyCode::BackTab);
            self.ahead = (ahead.enter && stays).then_some(ahead);
            return false;
        }
        ahead.at = now;
        if !again {
            ahead.typed = true;
            self.drop_typed();
        }
        // Enter ends the text, and with Shift it is a new line in it.
        if code != Enter || !plain {
            self.ahead = Some(ahead);
        }
        true
    }

    /// A part of a text without a line is dropped, so no line opens for the rest of it.
    fn drop_typed(&mut self) {
        self.hand.stay();
        // That its line closed says more, and it is about this text too.
        if self.notice() != Some(T::DraftDropped) {
            self.tell(T::TypedAhead);
        }
    }

    fn open_line(&mut self, goal: String, purpose: Purpose) {
        self.draft.replace(Some(Draft {
            goal,
            purpose,
            editor: Editor::default(),
        }));
        self.ahead = None;
        self.notice = None;
    }

    fn ask(&mut self, title: T, params: P, now: Instant) {
        if let Some(goal) = &self.goal {
            self.ask_first(title, None, self.about(goal, params), now);
        }
    }

    fn ask_first(&mut self, title: T, detail: Option<String>, request: Request, now: Instant) {
        let answers = vec![(String::new(), Some(request))];
        self.ask_among(title, detail, answers, now);
    }

    fn ask_among(
        &mut self,
        title: T,
        detail: Option<String>,
        answers: Vec<(String, Option<Request>)>,
        now: Instant,
    ) {
        if self.ready(now) {
            self.dialog = Some(Dialog {
                title,
                detail,
                answers,
                row: 0,
            });
            self.notice = None;
            self.repaint(now);
        }
    }

    /// The keys of the page's phase (§25.1–25.4).
    fn act(&mut self, code: KeyCode, now: Instant) {
        use KeyCode::{Char, Enter};
        if self.at_input {
            // The questions are out of view, so no key answers them.
            return;
        }
        if code == Char('r') && self.outdated() {
            return self.run_step(Step::Reload, now);
        }
        if !self.over.is_empty() {
            return self.act_over(code, now);
        }
        self.press(code, self.row, now);
        let Some(s) = self.session() else {
            return self.act_on_page(code, now);
        };
        if let (Phase::Blueprint, Char(key @ ('b' | 'l' | 'm' | 'v'))) = (s.phase, code) {
            return self.design_key(key, now);
        }
        match (s.phase, code) {
            (Phase::Questioning, Char('1'..='4' | 's')) if !self.row_shown.get() => {
                self.show_row(now);
                if code == Char('4') {
                    self.expect_text(now);
                }
            }
            (Phase::Questioning, Char(c @ '1'..='3'))
                if self.unseen_answer(s, i64::from(c as u8 - b'0')) =>
            {
                self.show_row(now);
                self.wanted.set(Some(i64::from(c as u8 - b'0')));
            }
            (Phase::Questioning, Char('1'..='4' | 's')) => {
                let Some(q) = s.questions.get(self.row) else {
                    return;
                };
                let question_id = q.question_id.clone();
                let choice = match code {
                    Char('1') => AnswerChoice::Opt1,
                    Char('2') => AnswerChoice::Opt2,
                    Char('3') => AnswerChoice::Opt3,
                    Char('s') => AnswerChoice::AiDecide,
                    _ => {
                        let prompt = q.prompt.text.clone();
                        return self.write(
                            Purpose::Answer {
                                question_id,
                                prompt,
                            },
                            now,
                        );
                    }
                };
                if self.ready(now) {
                    self.send(
                        P::Phase0Answer {
                            question_id,
                            choice,
                            free_text: None,
                        },
                        None,
                        false,
                        now,
                    );
                }
            }
            (Phase::Questioning, Enter) if !s.questions.is_empty() => {
                if self.ready(now) {
                    self.send(P::Phase0QuestionsDone {}, None, false, now);
                }
            }
            (Phase::Blueprint, Char('k'))
                if s.blueprint.as_ref().is_some_and(|b| b.confirmed.is_none()) =>
            {
                if self.ready(now) {
                    self.picking = true;
                    self.notice = None;
                    self.repaint(now);
                }
            }
            (Phase::Blueprint | Phase::Launching, Char('s')) => {
                self.details = !self.details;
                self.scroll.set(0);
                self.repaint(now);
            }
            (Phase::Intake, Enter) => {
                let goal = s.goal_id.clone();
                self.open_draft(&goal, now);
            }
            (Phase::Intake | Phase::Questioning, Char('c')) if !self.answering() => {
                self.ask(T::AskDiscard, P::Phase0Cancel {}, now);
            }
            (Phase::Blueprint, Enter) if self.design_failed(s) => self.tell(T::DesignFailed),
            (Phase::Blueprint, Enter) => {
                let Some(bp) = s.blueprint.as_ref().filter(|b| b.confirmed.is_none()) else {
                    return;
                };
                if !bp.violations.is_empty() {
                    return self.tell(T::Violations);
                }
                let displayed = BlueprintRef {
                    goal_id: bp.goal_id.clone(),
                    version: bp.version,
                    hash: bp.hash.clone(),
                };
                if self.ready(now) {
                    self.send(P::BlueprintConfirm {}, Some(displayed), false, now);
                }
            }
            (Phase::Blueprint, Char('e')) if s.blueprint.is_some() || self.design_failed(s) => {
                self.write(Purpose::Blueprint, now);
            }
            // The engine asks for the confirmation of this one (§27.5).
            (Phase::Blueprint, Char('c')) => {
                if self.ready(now) {
                    self.send(P::BlueprintCancel {}, None, false, now);
                }
            }
            (Phase::Launching, Enter) => {
                if self.ready(now) {
                    self.send(P::LaunchNow {}, None, false, now);
                }
            }
            (Phase::Launching, Char('p')) => {
                if self.ready(now) {
                    self.send(P::LaunchHold {}, None, false, now);
                }
            }
            (Phase::Launching, Char('e')) => self.revise_plan(false, now),
            (Phase::Launching, Char('v')) => self.revise_plan(true, now),
            (Phase::Launching, Char('c')) => {
                self.ask(T::AskSeedOnly, P::LaunchSeedOnly {}, now);
            }
            (Phase::PrepFailed | Phase::Planning, Char(c @ '1'..='9')) => {
                let mut rows = s
                    .failure
                    .iter()
                    .flat_map(|m| &m.actions)
                    .filter(|a| a.key == c.to_string());
                // Two rows on one key name no single action.
                let (Some(row), None) = (rows.next(), rows.next()) else {
                    return;
                };
                let (action, destructive) = (row.action, row.destructive);
                match action.map(|a| (a, menu_params(a))) {
                    Some((ActionKind::LaunchRevise, _)) => self.write(Purpose::Plan, now),
                    Some((ActionKind::LaunchReplaceCards, _)) => {
                        let about = About::Plan(s.goal_id.clone());
                        if self.ready(now) {
                            self.ask_cards(about);
                        }
                    }
                    Some((_, Some(params))) if destructive => {
                        self.ask(T::AskCancel, params, now);
                    }
                    Some((_, Some(params))) => {
                        if self.ready(now) {
                            self.send(params, None, false, now);
                        }
                    }
                    _ => self.tell(T::Unsupported),
                }
            }
            _ => {}
        }
    }

    fn unseen_answer(&self, s: &Phase0Session, n: i64) -> bool {
        s.questions.get(self.row).is_some_and(|q| {
            let answer = (s.goal_id.clone(), q.question_id.clone(), n);
            self.unseen.borrow().contains(&answer)
        })
    }

    /// Note the answers whose number means something else than before. `chosen` is the question
    /// that was selected. The first questions of a goal change nothing.
    fn note_questions(&mut self, chosen: Option<String>) {
        let Some(frame) = &self.frame else { return };
        let mut now = HashMap::new();
        let mut unseen = self.unseen.borrow_mut();
        for s in sessions(&frame.snapshot).filter(|s| s.phase == Phase::Questioning) {
            let new = subject(s).questions;
            if let Some(old) = self
                .last_questions
                .get(&s.goal_id)
                .filter(|old| **old != new)
            {
                let current = self.goal.as_ref() == Some(&s.goal_id);
                for (i, q) in new.iter().enumerate() {
                    let moved = current && i == self.row && chosen.as_ref() != Some(&q.question_id);
                    if moved || !old.contains(q) {
                        let id = |n| (s.goal_id.clone(), q.question_id.clone(), n);
                        unseen.extend(q.options.iter().map(|o| id(o.n)));
                    }
                }
            }
            now.insert(s.goal_id.clone(), new);
        }
        unseen.retain(|(goal, ..)| now.contains_key(goal));
        drop(unseen);
        self.last_questions = now;
    }

    /// Many terminals report a held key as one press after another. Each would send the same
    /// again as soon as the last answer is there.
    fn press(&mut self, code: KeyCode, row: usize, now: Instant) {
        let last = self.last_act.replace((code, row, now));
        self.held = last.is_some_and(|(key, at_row, at)| {
            (key, at_row) == (code, row) && now.saturating_duration_since(at) < SETTLE
        });
    }

    /// Bring the selected row back into view. The key that asked for it does nothing else.
    fn show_row(&mut self, now: Instant) {
        self.scroll.set(0);
        self.repaint(now);
        self.tell(T::RowHidden);
    }

    /// Show the next part of a row that is longer than the page. A key that is held, or that came
    /// before this part could be read, does not go on.
    fn read_on(&mut self, now: Instant) {
        if self.busy() || self.held {
            return;
        }
        if !self.painted.get() || !self.read(now) {
            return self.tell(T::Changed);
        }
        self.read_on.set(true);
        self.repaint(now);
        self.tell(T::RowUnread);
    }

    /// A page module names what a key asks for. Sending it follows the same rules everywhere.
    fn act_on_page(&mut self, code: KeyCode, now: Instant) {
        let Some(step) = self.page().map(|(m, view)| (m.key)(&view, code)) else {
            return;
        };
        self.run_step(step, now);
    }

    fn run_step(&mut self, step: Step, now: Instant) {
        match step {
            Step::Nothing => {}
            Step::Tell(T::Loading) if self.looking() => self.refuse(),
            Step::Tell(text) => self.tell(text),
            Step::Copy(_) if !self.readable(None, now) => {}
            Step::CopyEntry(_, lines) if !self.readable(Some(lines), now) => {}
            Step::Copy(text) | Step::CopyEntry(text, _) => {
                let route = (self.copier)(&text);
                self.notice = Some(Notice {
                    text: if route == CopyRoute::Manual {
                        T::CopyByHand
                    } else {
                        T::Copied
                    },
                    detail: Some(paste::plain(&text)),
                    about: None,
                });
            }
            Step::Picture(bundle, id) => {
                if self.ready(now) {
                    self.ask_picture(&bundle, &id, now);
                }
            }
            Step::Reload => {
                self.read_again();
                self.notice = None;
            }
            Step::ShowRow => self.show_row(now),
            Step::ReadOn => self.read_on(now),
            Step::Over(page) => self.open_over(page, now),
            Step::Compose => {
                let goal = self.goal.clone();
                self.open_compose(now);
                if let Some(compose) = &mut self.compose {
                    compose.from = goal;
                }
            }
            Step::Open(id) => {
                let name = self.row_name();
                self.open.push((id, self.row, name));
                self.picked = None;
                self.result = None;
                self.row = 0;
                self.scroll.set(0);
                self.refusals.clear();
                self.notice = None;
                self.repaint(now);
            }
            Step::Send(request) => {
                if self.ready(now) {
                    self.submit_request(*request, false, now);
                }
            }
            Step::EditCard(card) => {
                if self.ready(now) {
                    self.ask_cards(About::Held(card));
                }
            }
            Step::Ask {
                title,
                detail,
                request,
            } => self.ask_first(title, detail, *request, now),
            Step::Write {
                id,
                title,
                one_line,
                pinned,
                optional,
            } => {
                let about = pinned.then(|| self.current()).flatten();
                self.write(
                    Purpose::Page {
                        id,
                        title,
                        one_line,
                        about,
                        given: None,
                        optional,
                    },
                    now,
                );
            }
            Step::Edit { id, title, text } => {
                let about = self.current();
                self.write(
                    Purpose::Page {
                        id,
                        title,
                        one_line: false,
                        about,
                        given: Some(text.clone()),
                        optional: false,
                    },
                    now,
                );
                if let Some(draft) = self.draft.get_mut() {
                    draft.editor.insert(&text);
                }
            }
        }
    }

    /// Whether the person can have read what a key would copy. Says why when not. Copying needs
    /// no engine, so nothing else is asked for.
    fn readable(&mut self, lines: Option<(usize, usize)>, now: Instant) -> bool {
        // The text can have taken the place of the one that was read.
        if !self.painted.get() || !self.read(now) {
            self.tell(T::Changed);
            return false;
        }
        if lines.is_some_and(|lines| !self.reach(lines)) {
            self.repaint(now);
            self.tell(T::RowHidden);
            return false;
        }
        true
    }

    /// The version on the page that Auto approves when its countdown ends.
    fn counting(&self) -> Option<BlueprintRef> {
        let s = self.session()?;
        let counts = s.phase == Phase::Blueprint
            && s.approval_mode == ApprovalMode::Auto
            && s.countdown_deadline.is_some();
        self.displayed()
            .filter(|_| counts && s.blueprint.as_ref().is_some_and(|b| b.confirmed.is_none()))
    }

    /// Any key stops the countdown of screen 1, and the person approves after that (§25.2). It
    /// has stopped when the engine's news has no deadline any more, not when it answers.
    /// Whether the key is used up: one that asks for something itself waits for the stop.
    fn hold_countdown(&mut self, code: KeyCode, now: Instant) -> bool {
        let Some(shown) = self.counting() else {
            return false;
        };
        let writable = self.frame.as_ref().is_some_and(|f| f.writable());
        if self.busy() || !writable || !self.painted.get() {
            return false;
        }
        // `v` stops it by itself and opens the design once it has stopped.
        if code == KeyCode::Char('v') {
            return false;
        }
        let asks = matches!(
            code,
            KeyCode::Enter | KeyCode::Char('b' | 'c' | 'e' | 'k' | 'l' | 'm')
        );
        let last = self.hold_asked.take().filter(|(old, _)| *old == shown);
        let goal_id = shown.goal_id.clone();
        self.hold_asked = Some((shown, now));
        // The engine did not stop it. The person can still decide before it ends, and another
        // key asks again, but not one that is held down.
        if last.is_some_and(|(_, at)| asks || now.saturating_duration_since(at) < SETTLE) {
            return false;
        }
        self.send(P::BlueprintHold { goal_id }, None, false, now);
        if code == KeyCode::Char('e') {
            self.ahead = Some(Ahead::new(code, now));
        }
        asks
    }

    /// The version of the blueprint on the page.
    fn displayed(&self) -> Option<BlueprintRef> {
        let bp = self.session()?.blueprint.as_ref()?;
        Some(BlueprintRef {
            goal_id: bp.goal_id.clone(),
            version: bp.version,
            hash: bp.hash.clone(),
        })
    }

    /// Whether the page asks questions.
    fn answering(&self) -> bool {
        let session = self.session().filter(|_| self.over.is_empty());
        session.is_some_and(|s| s.phase == Phase::Questioning && !s.questions.is_empty())
    }

    fn type_key(&mut self, key: KeyEvent, literal: bool, now: Instant) {
        use KeyCode::{Char, Enter, Esc, Tab};
        if key.code == Esc {
            return self.back(now);
        }
        // The text on its way is the text shown.
        if self.sent.is_some() {
            return;
        }
        let modifiers = key.modifiers;
        let plain = (modifiers - KeyModifiers::SHIFT).is_empty();
        let newline = (key.code == Enter && modifiers == KeyModifiers::SHIFT)
            || (key.code == Char('j') && modifiers == KeyModifiers::CONTROL);
        if key.code == Enter && plain && !newline {
            return self.submit(now);
        }
        let Some(draft) = self.draft.get_mut() else {
            return;
        };
        let one_line = draft.purpose.one_line();
        let fits = match key.code {
            _ if newline => one_line || draft.editor.insert("\n"),
            Char(c) if (plain || literal) && paste::printable(c) => {
                draft.editor.insert(c.encode_utf8(&mut [0; 4]))
            }
            Char(_) | Tab => true,
            code if plain => {
                draft.editor.key(code, 1);
                let back = matches!(code, KeyCode::Left | KeyCode::Up | KeyCode::Home);
                draft.editor.leave_chip(!back);
                true
            }
            _ => true,
        };
        if !fits {
            self.tell(T::TooLong);
        }
        if self.find_files(false) {
            self.repaint(now);
        }
    }

    fn submit(&mut self, now: Instant) {
        if !self.ready(now) {
            // If this Enter found the line closed, it was the one that ends the text.
            if self.draft.get_mut().is_none() {
                self.ahead = None;
            }
            return;
        }
        let again = self.session().is_some_and(|s| self.design_failed(s));
        // Checking the frame can have closed the input line.
        let (masked, text, purpose) = match self.draft.get_mut() {
            Some(draft) => (
                draft.editor.mask_before_submit(),
                draft.editor.text().trim().to_owned(),
                draft.purpose.clone(),
            ),
            None => return,
        };
        let optional = matches!(purpose, Purpose::Page { optional: true, .. });
        match masked {
            Ok(true) => return self.tell(T::Masked),
            Err(()) => return self.tell(T::TooLong),
            Ok(false)
                if text.is_empty() && !(purpose == Purpose::Blueprint && again || optional) =>
            {
                return self.tell(T::Empty);
            }
            Ok(false) => {}
        }
        let params = match purpose {
            Purpose::Page { id, given, .. } => {
                if given.is_some_and(|given| given.trim() == text) {
                    return self.tell(T::EditFirst);
                }
                let request = self.page().map(|(m, view)| (m.write)(&view, &id, text));
                return match request {
                    Some(Ok(request)) => self.submit_request(request, true, now),
                    Some(Err(why)) => self.tell(why),
                    None => self.tell(T::NotNow),
                };
            }
            Purpose::Answer { question_id, .. } => P::Phase0Answer {
                question_id,
                choice: AnswerChoice::Free,
                free_text: Some(text),
            },
            Purpose::Goal => return self.start_goal(now),
            Purpose::Blueprint => P::BlueprintRevise { text },
            Purpose::Plan => P::LaunchRevise { text },
        };
        // A change request is about the version the person read.
        let displayed = self
            .displayed()
            .filter(|_| matches!(params, P::BlueprintRevise { .. }));
        self.send(params, displayed, true, now);
    }
}

/// Open the operating screen beside the terminal's own lease: a drop-in for
/// [`super::terminal::watch`]. `root` and `socket` are the same as there. The connection takes
/// no foreground lease, so the caller keeps holding it. It returns how the person left if the
/// engine took that here; without it the caller asks (§22.3, §26.7).
#[cfg(unix)]
pub fn open(
    root: std::path::PathBuf,
    socket: std::path::PathBuf,
    options: Options,
) -> io::Result<Option<ExitChoice>> {
    if options.dump.is_some() {
        return super::terminal::watch(root, socket, options, false).map(|()| None);
    }
    let observer = super::live::Observer::installation(root.clone(), socket.clone());
    run_in(
        Some(root),
        move || ForegroundWatch::connect_beside(&socket),
        options,
        Some(observer),
        |_| {},
    )
}

/// The same screen on any connection. Pass `ForegroundWatch::connect_socket` when this screen
/// should hold the lease itself. Without an observer the home follows the same connection.
pub fn run(
    connect: impl Fn() -> Result<ForegroundWatch, LinkError> + Send + Sync + 'static,
    options: Options,
    observer: Option<super::live::Observer>,
) -> io::Result<Option<ExitChoice>> {
    run_in(None, connect, options, observer, |_| {})
}

/// `turn` runs before each frame. Tests take the terminal away there.
fn run_in(
    state_dir: Option<PathBuf>,
    connect: impl Fn() -> Result<ForegroundWatch, LinkError> + Send + Sync + 'static,
    options: Options,
    observer: Option<super::live::Observer>,
    mut turn: impl FnMut(&mut Operate),
) -> io::Result<Option<ExitChoice>> {
    use super::terminal::{Saved, blank};
    use crate::interaction::terminal::{Terminal as Modes, takes_title};
    use ratatui::{backend::CrosstermBackend, crossterm::event, layout::Size};

    let saved = Saved::load(options.no_save)?;
    let mut feed = observer.map(super::live::Observer::start).transpose()?;
    let start = Instant::now();
    let mut screen = Operate::new(connect, start);
    screen.state_dir = state_dir;
    screen.home.set_preferences(super::Preferences {
        animate: saved.initial.animate && !options.still,
        ..saved.initial
    });
    let _ = screen
        .home
        .key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let mut still = options.still;
    match options.mouse {
        Some(on) => screen.set_mouse(on),
        None => screen.ask_mouse_setting(),
    }
    let mut modes = Modes::enter(screen.mouse_on())?;
    let mut terminal = blank(CrosstermBackend::new(io::stdout()))?;
    let mut shown = None;
    let titles = takes_title(|name| std::env::var(name).ok()) && known::title_badge();
    if saved.may_ask() && known::notifies() {
        screen.ask_about_alerts();
    }
    let mut asked = false;
    loop {
        let now = Instant::now();
        screen.update(now);
        turn(&mut screen);
        if screen.left().is_some() || screen.closed() {
            break;
        }
        if titles {
            // A title that did not come through is only missing.
            let _ = modes.set_badge(screen.waiting_decisions());
        }
        if screen.alerts_answered() && !asked {
            asked = true;
            saved.note_asked();
        }
        if modes.mouse() != screen.mouse_on() && modes.set_mouse(screen.mouse_on()).is_err() {
            screen.mouse_failed();
        }
        if let Some(text) = screen.take_paste() {
            // The connection has its own thread, so the lease goes on meanwhile (§26.13).
            modes.safe_suspend(|| {
                screen.paste_edited(external::edit(&text), Instant::now());
                Ok(())
            })?;
            terminal = blank(CrosstermBackend::new(io::stdout()))?;
        }
        if let Some(job) = screen.take_edit() {
            let saved = modes.safe_suspend(|| Ok(job.run(options.at_keyboard)))?;
            terminal = blank(CrosstermBackend::new(io::stdout()))?;
            super::first::drain()?;
            screen.edited(saved, Instant::now());
        }
        match feed.as_mut() {
            Some(feed) => feed.poll(&mut screen.home),
            None => {
                let seq = screen.snapshot().map(|s| (s.run_id.clone(), s.seq));
                if seq != shown {
                    let snapshot = screen.frame.as_ref().map(|f| Arc::clone(&f.snapshot));
                    screen.home.refresh(snapshot.as_deref());
                    shown = seq;
                }
            }
        }
        screen
            .home
            .set_tick((start.elapsed().as_millis() / 100) as u64);
        let drawn = terminal
            .draw(|f| {
                f.render_widget(&screen, f.area());
                if let Some(at) = screen.cursor() {
                    f.set_cursor_position(at);
                }
            })?
            .area;
        if !event::poll(Duration::from_millis(100))? {
            continue;
        }
        let event = event::read()?;
        // A key can arrive before the resize it was pressed on.
        if matches!(event, Event::Key(_)) && terminal.size()? != Size::from(drawn) {
            continue;
        }
        let animated = screen.home.preferences().animate;
        if screen.handle(event, Instant::now()) {
            break;
        }
        still &= animated == screen.home.preferences().animate;
    }
    // The terminal may be gone. The settings and the way the person left hold all the same.
    let _ = modes.restore();
    let mut prefs = screen.home.preferences();
    if still {
        prefs.animate = saved.initial.animate;
    }
    saved.store(prefs)?;
    Ok(screen.left())
}

#[cfg(test)]
mod tests;
