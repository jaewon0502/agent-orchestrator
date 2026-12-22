//! The operating screen: answer a goal's questions and approve its blueprint (DESIGN.md §25).
//!
//! The home view stays the read-only [`Maedeup`]. Only the goal page sends requests, always for
//! the exact session and revision that was drawn, and never again after an unclear outcome.
//! `terminal::watch` remains the read-only entry; [`open`] is the operating one.
mod draw;

use super::{Maedeup, Page as HomePage, mapping, terminal::Options};
use crate::{
    i18n::ScreenText as T,
    input::dubeolsik,
    interaction::{editor::Editor, paste},
    link::{ForegroundFrame, ForegroundWatch, LinkError},
};
use orch_contract::{
    ActionKind, ActionParams as P, ActionRequest, ActionResponse, ActionResult, ActionStatus,
    AnswerChoice, BlueprintRef, Expect, GoalPhase as Phase, Locale, Phase0Session, Snapshot,
    TargetRef, Violation, ids::Kind,
};
use ratatui::{
    crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    layout::Position,
};
use std::{
    cell::{Cell, RefCell},
    hash::{BuildHasher, RandomState},
    io,
    sync::{
        Arc,
        mpsc::{self, Receiver, TryRecvError},
    },
    thread,
    time::{Duration, Instant},
};

/// New content must have been on the screen this long before a key may act on it. It is also the
/// shortest gap between two Enters, since many terminals report a held key as repeated presses.
const SETTLE: Duration = Duration::from_millis(750);
const RETRY: Duration = Duration::from_secs(1);

type Connect = Arc<dyn Fn() -> Result<ForegroundWatch, LinkError> + Send + Sync>;
type Answer = Receiver<Result<ActionResponse, LinkError>>;

enum Link {
    Live(ForegroundWatch),
    Opening(Receiver<Result<ForegroundWatch, LinkError>>),
    Waiting(Instant),
}

/// Which text the input line collects. It is bound to the goal it was opened for.
#[derive(Clone, PartialEq)]
enum Purpose {
    Answer { question_id: String, prompt: String },
    Blueprint,
    Plan,
}

struct Draft {
    goal: String,
    purpose: Purpose,
    editor: Editor,
}

/// A choice that ends a goal needs its own Enter before it is sent.
struct Dialog {
    title: T,
    params: P,
}

struct Sent {
    reply: Answer,
    goal: String,
    question: Option<String>,
    from_draft: bool,
    /// The page the request was made from, to notice when its effect arrives.
    before: Option<Phase0Session>,
}

/// A fixed message, and at most one sanitized value from the engine.
struct Notice {
    text: T,
    detail: Option<String>,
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
    scroll: Cell<u16>,
    cursor: Cell<Option<Position>>,
    /// Whether the content that a key would act on is on the screen now.
    painted: Cell<bool>,
    shown_since: Instant,
    last_enter: Option<Instant>,
    draft: RefCell<Option<Draft>>,
    dialog: Option<Dialog>,
    sent: Option<Sent>,
    stop: Option<Answer>,
    /// An accepted request whose effect has not reached the feed yet.
    settling: Option<Phase0Session>,
    refusals: Vec<Violation>,
    notice: Option<Notice>,
}

fn request_id() -> String {
    // Unique per request, not secret: the engine uses it to recognize a duplicate.
    let half = || RandomState::new().hash_one(Instant::now());
    format!("{:016x}{:016x}", half(), half())
}

fn target(goal: &str) -> Option<TargetRef> {
    TargetRef::new(Kind::Goal, goal).ok()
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
        Phase::Blueprint if s.blueprint.as_ref().is_some_and(|b| b.confirmed.is_none()) => {
            Some(T::WaitBlueprint)
        }
        Phase::PrepFailed | Phase::Planning if s.failure.is_some() => Some(T::WaitFailure),
        Phase::Launching => Some(T::WaitLaunch),
        _ => None,
    }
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
            scroll: Cell::new(0),
            cursor: Cell::new(None),
            painted: Cell::new(false),
            shown_since: now,
            last_enter: None,
            draft: RefCell::new(None),
            dialog: None,
            sent: None,
            stop: None,
            settling: None,
            refusals: Vec::new(),
            notice: None,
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

    /// The goal on the goal page.
    pub fn open_goal(&self) -> Option<&str> {
        self.goal.as_deref().filter(|_| self.goal_page)
    }

    /// Whether an answer or a new state is still awaited.
    pub fn busy(&self) -> bool {
        self.sent.is_some() || self.settling.is_some()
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

    fn locale(&self) -> Locale {
        self.snapshot().map_or(Locale::Ko, |s| s.modes.locale)
    }

    /// The engine's clock: its last reported time plus the time since.
    fn engine_now(&self, now: Instant) -> f64 {
        self.snapshot().map_or(0.0, |s| {
            s.at + now.saturating_duration_since(self.frame_at).as_secs_f64()
        })
    }

    fn tell(&mut self, text: T) {
        self.notice = Some(Notice { text, detail: None });
    }

    fn repaint(&mut self, now: Instant) {
        self.painted.set(false);
        self.shown_since = now;
    }

    /// Take in answers, then the newest frame. Call it before each drawing.
    pub fn update(&mut self, now: Instant) {
        self.receive(now);
        let next = match &self.link {
            Link::Live(watch) => match watch.latest_frame() {
                Ok(frame) => {
                    self.absorb(frame, now);
                    return;
                }
                Err(_) => {
                    // No row of the lost connection stays: it may be out of date.
                    self.frame = None;
                    self.dialog = None;
                    self.repaint(now);
                    // Queued requests are answered before the loss is published.
                    self.receive(now);
                    Link::Waiting(now + RETRY)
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
        let before = self.session().map(subject);
        let asked = self.frame.as_ref().and_then(challenge);
        let asks = challenge(&frame);
        self.frame = Some(frame);
        self.frame_at = now;
        if !self.opened_once {
            // Only at the start: a later goal must never take the screen from the person.
            self.opened_once = true;
            let waiting = self
                .snapshot()
                .and_then(|s| sessions(s).find(|p| waits(p).is_some()));
            if let Some(goal) = waiting.map(|p| p.goal_id.clone()) {
                self.goal = Some(goal);
                self.goal_page = true;
            }
        }
        let after = self.session().map(subject);
        if asks.is_some() {
            self.goal_page = true;
        }
        if before != after || asked != asks {
            self.repaint(now);
        }
        if before != after {
            self.dialog = None;
            self.refusals.clear();
            self.scroll.set(0);
            self.row = after.as_ref().map_or(0, |s| {
                s.questions
                    .iter()
                    .position(|q| q.answer.is_none())
                    .unwrap_or(0)
            });
            self.keep_draft();
        }
        if self.goal_page && after.is_none() && asks.is_none() {
            self.goal_page = false;
            self.tell(T::MovedOn);
        }
        let current = self
            .settling
            .as_ref()
            .and_then(|old| find(self.snapshot()?, &old.goal_id).map(content));
        if self.settling.is_some() && self.settling != current {
            self.settling = None;
        }
    }

    /// Text typed for one question or stage never goes to another.
    fn keep_draft(&mut self) {
        let keep = self.draft.borrow().as_ref().is_none_or(|draft| {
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
                        Purpose::Blueprint => s.phase == Phase::Blueprint && s.blueprint.is_some(),
                        Purpose::Plan => matches!(s.phase, Phase::Planning | Phase::Launching),
                    }
            })
        });
        if !keep {
            self.draft.replace(None);
            self.tell(T::DraftDropped);
        }
    }

    fn receive(&mut self, now: Instant) {
        if let Some(stop) = &self.stop {
            match stop.try_recv() {
                Err(TryRecvError::Empty) => {}
                Ok(Ok(r)) if matches!(r.status, ActionStatus::Done | ActionStatus::Accepted) => {
                    self.stop = None;
                    self.tell(T::StopDone);
                }
                _ => {
                    self.stop = None;
                    self.tell(T::StopUnknown);
                }
            }
        }
        let Some(sent) = &self.sent else { return };
        let result = match sent.reply.try_recv() {
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err(LinkError::Offline),
            Ok(result) => result,
        };
        let Some(sent) = self.sent.take() else { return };
        let response = match result {
            Ok(response) => response,
            Err(error) => {
                self.tell(match error {
                    LinkError::ReadOnly => T::NoRights,
                    LinkError::InvalidAction | LinkError::StaleSkills => T::NotNow,
                    LinkError::NoConfirmation => T::Changed,
                    LinkError::Expired => T::Expired,
                    _ => T::Unknown,
                });
                return;
            }
        };
        match response.status {
            ActionStatus::Done | ActionStatus::Accepted => {
                if sent.from_draft {
                    self.draft.replace(None);
                }
                self.tell(T::Done);
                // The effect can arrive before this answer or after it.
                if response.status == ActionStatus::Accepted {
                    let current = self
                        .snapshot()
                        .and_then(|s| find(s, &sent.goal))
                        .map(content);
                    self.settling = sent.before.filter(|old| current.as_ref() == Some(old));
                }
                if let Some(id) = sent.question {
                    self.advance(&id);
                }
                if sent.from_draft {
                    // The page below has its own meaning for Enter.
                    self.repaint(now);
                }
            }
            ActionStatus::Stale => self.tell(T::Stale),
            ActionStatus::NeedsConfirm => self.notice = None,
            _ => {
                let locale = self.locale();
                self.notice = Some(Notice {
                    text: T::Rejected,
                    detail: response
                        .error
                        .as_ref()
                        .map(|e| mapping::notice(locale, &e.message)),
                });
                if let Some(ActionResult::Violations { violations }) = response.result {
                    self.refusals = violations;
                }
            }
        }
    }

    /// After an answer, the next question without one.
    fn advance(&mut self, answered: &str) {
        let Some(s) = self.session() else { return };
        let count = s.questions.len();
        let next = (1..count)
            .map(|i| (self.row + i) % count)
            .find(|&i| s.questions[i].answer.is_none() && s.questions[i].question_id != answered);
        if let Some(row) = next {
            self.row = row;
        }
    }

    /// Returns true when the person leaves the screen. Leaving sends nothing: the holder of the
    /// foreground lease asks what happens to running goals (§26.7).
    #[must_use]
    pub fn handle(&mut self, event: Event, now: Instant) -> bool {
        match event {
            Event::Key(key) => self.key(key, now),
            Event::Paste(text) => {
                self.paste(&text);
                false
            }
            _ => false,
        }
    }

    fn paste(&mut self, text: &str) {
        if self.sent.is_some() || self.dialog.is_some() || self.asking() {
            return;
        }
        let mut result = None;
        if let Some(draft) = self.draft.get_mut() {
            let mut clean = paste::plain(text).replace('\t', " ");
            if matches!(draft.purpose, Purpose::Answer { .. }) {
                clean = clean.trim_end().replace('\n', " ");
            }
            result = Some(draft.editor.insert_paste(&clean, false));
        }
        match result {
            Some(Ok(true)) => self.tell(T::Masked),
            Some(Err(())) => self.tell(T::TooLong),
            _ => {}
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
        let typing = self.draft.get_mut().is_some() && self.dialog.is_none() && !self.asking();
        let modifiers = key.modifiers - KeyModifiers::SHIFT;
        let literal = typing && modifiers == KeyModifiers::ALT && key.code == Char('!');
        // The emergency stop works on every page, over every dialog and while typing (§26.11).
        if key.code == Char('!') && modifiers.is_empty() {
            if key.kind == KeyEventKind::Press {
                self.stop_all();
            }
            return false;
        }
        let movement = matches!(key.code, Up | Down | PageUp | PageDown);
        if key.kind == KeyEventKind::Repeat && !movement && !(typing && key.code != Enter) {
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
        if modifiers == KeyModifiers::CONTROL && matches!(key.code, Char('c' | 'q')) {
            if self.asking() || self.dialog.is_some() || self.draft.get_mut().is_some() {
                self.back(now);
                return false;
            }
            if self.goal_page {
                self.leave_page(now);
                return false;
            }
            return self.home.key(key);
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
                Enter if modifiers.is_empty() && self.ready(now) => {
                    if let Some(dialog) = self.dialog.take() {
                        self.send(dialog.params, None, false);
                    }
                }
                Esc => self.back(now),
                _ => {}
            }
            return false;
        }
        if typing {
            self.type_key(key, literal, now);
            return false;
        }
        if !modifiers.is_empty() {
            return false;
        }
        let code = match key.code {
            Char(c) => Char(dubeolsik(c).unwrap_or(c)),
            code => code,
        };
        if !self.goal_page {
            if matches!(code, Char('g'))
                && matches!(self.home.page(), HomePage::Home | HomePage::Welcome)
            {
                self.open_page(now);
                return false;
            }
            return self.home.key(key);
        }
        match code {
            Esc if self.settling.is_some() => {
                self.settling = None;
                self.notice = None;
            }
            Esc => self.leave_page(now),
            Char('q') => {
                self.leave_page(now);
                return self.home.key(KeyEvent::new(Char('q'), KeyModifiers::NONE));
            }
            Tab | BackTab => self.switch(code == Tab, now),
            _ => {
                if self
                    .session()
                    .is_some_and(|s| s.phase == Phase::Questioning && !s.questions.is_empty())
                    && matches!(code, Up | Down)
                {
                    let last = self.session().map_or(0, |s| s.questions.len() - 1);
                    self.row = if code == Up {
                        self.row.saturating_sub(1)
                    } else {
                        (self.row + 1).min(last)
                    };
                } else if movement || code == End {
                    let at = self.scroll.get();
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

    fn open_page(&mut self, now: Instant) {
        let chosen = self.snapshot().and_then(|s| {
            sessions(s)
                .find(|p| waits(p).is_some())
                .or_else(|| sessions(s).next())
                .map(|p| p.goal_id.clone())
        });
        if let Some(goal) = chosen {
            self.show(goal, now);
        }
    }

    fn show(&mut self, goal: String, now: Instant) {
        self.goal = Some(goal);
        self.goal_page = true;
        self.row = 0;
        self.scroll.set(0);
        self.refusals.clear();
        self.notice = None;
        self.repaint(now);
    }

    fn switch(&mut self, forward: bool, now: Instant) {
        let goals: Vec<_> = self
            .snapshot()
            .map(|s| sessions(s).map(|p| p.goal_id.clone()).collect())
            .unwrap_or_default();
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
                    self.tell(T::StopSent);
                }
                Err(_) => self.tell(T::StopUnknown),
            },
            (_, Some(false)) => self.tell(T::NoRights),
            _ => self.tell(T::StopUnknown),
        }
    }

    /// Whether a request may go out for what is on the screen. Says why when it may not.
    fn ready(&mut self, now: Instant) -> bool {
        if self.sent.is_some() || self.settling.is_some() {
            return false;
        }
        let latest = match &self.link {
            Link::Live(watch) => watch.latest_frame().ok(),
            _ => None,
        };
        let Some(latest) = latest else {
            self.tell(T::Offline);
            return false;
        };
        if !latest.writable() {
            self.absorb(latest, now);
            self.tell(T::NoRights);
            return false;
        }
        if !self.painted.get() {
            self.tell(T::Changed);
            return false;
        }
        // A heartbeat replaces the frame every few seconds. Go on with the newest one, but only
        // if this goal still reads as it was drawn.
        let same = self.goal.as_ref().is_some_and(|goal| {
            find(&latest.snapshot, goal).map(content) == self.session().map(content)
        });
        self.absorb(latest, now);
        if !same || now.saturating_duration_since(self.shown_since) < SETTLE {
            self.tell(T::Changed);
            return false;
        }
        true
    }

    fn send(&mut self, params: P, blueprint: Option<BlueprintRef>, from_draft: bool) {
        let question = match &params {
            P::Phase0Answer { question_id, .. } => Some(question_id.clone()),
            _ => None,
        };
        let (Some(frame), Link::Live(watch), Some(goal)) = (&self.frame, &self.link, &self.goal)
        else {
            return self.tell(T::Offline);
        };
        let request = ActionRequest::new(
            request_id(),
            params,
            None,
            target(goal),
            Expect {
                snapshot_seq: None,
                item_version: None,
                blueprint,
                merge_id: None,
            },
        );
        match watch.act_from_frame(frame, request) {
            Ok(reply) => {
                self.sent = Some(Sent {
                    reply,
                    goal: goal.clone(),
                    question,
                    from_draft,
                    before: find(&frame.snapshot, goal).map(content),
                });
                self.refusals.clear();
                self.notice = None;
            }
            Err(LinkError::ReadOnly) => self.tell(T::NoRights),
            Err(LinkError::Offline) => self.tell(T::Offline),
            Err(_) => self.tell(T::Changed),
        }
    }

    fn confirm(&mut self, now: Instant) {
        if self.sent.is_some() {
            return;
        }
        if !self.painted.get() || now.saturating_duration_since(self.shown_since) < SETTLE {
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
                    goal: self.goal.clone().unwrap_or_default(),
                    question: None,
                    from_draft: false,
                    before: self.session().map(content),
                });
                self.notice = None;
            }
            Err(_) => self.tell(T::Offline),
        }
    }

    fn write(&mut self, purpose: Purpose, now: Instant) {
        if let Some(goal) = self.goal.clone()
            && self.ready(now)
        {
            self.draft.replace(Some(Draft {
                goal,
                purpose,
                editor: Editor::default(),
            }));
            self.notice = None;
        }
    }

    fn ask(&mut self, title: T, params: P, now: Instant) {
        if self.ready(now) {
            self.dialog = Some(Dialog { title, params });
            self.notice = None;
            self.repaint(now);
        }
    }

    /// The keys of the page's phase (§25.1–25.4).
    fn act(&mut self, code: KeyCode, now: Instant) {
        use KeyCode::{Char, Enter};
        let Some(s) = self.session() else { return };
        match (s.phase, code) {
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
                    );
                }
            }
            (Phase::Questioning, Enter) if !s.questions.is_empty() => {
                if self.ready(now) {
                    self.send(P::Phase0QuestionsDone {}, None, false);
                }
            }
            (Phase::Intake | Phase::Questioning, Char('c')) => {
                self.ask(T::AskDiscard, P::Phase0Cancel {}, now);
            }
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
                    self.send(P::BlueprintConfirm {}, Some(displayed), false);
                }
            }
            (Phase::Blueprint, Char('e')) if s.blueprint.is_some() => {
                self.write(Purpose::Blueprint, now);
            }
            // The engine asks for the confirmation of this one (§27.5).
            (Phase::Blueprint, Char('c')) => {
                if self.ready(now) {
                    self.send(P::BlueprintCancel {}, None, false);
                }
            }
            (Phase::Launching, Enter) => {
                if self.ready(now) {
                    self.send(P::LaunchNow {}, None, false);
                }
            }
            (Phase::Launching, Char('p')) => {
                if self.ready(now) {
                    self.send(P::LaunchHold {}, None, false);
                }
            }
            (Phase::Launching, Char('e')) => self.write(Purpose::Plan, now),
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
                    Some((_, Some(params))) if destructive => {
                        self.ask(T::AskCancel, params, now);
                    }
                    Some((_, Some(params))) => {
                        if self.ready(now) {
                            self.send(params, None, false);
                        }
                    }
                    _ => self.tell(T::Unsupported),
                }
            }
            _ => {}
        }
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
        let one_line = matches!(draft.purpose, Purpose::Answer { .. });
        let fits = match key.code {
            _ if newline => one_line || draft.editor.insert("\n"),
            Char(c) if (plain || literal) && paste::printable(c) => {
                draft.editor.insert(c.encode_utf8(&mut [0; 4]))
            }
            Char(_) | Tab => true,
            code if plain => {
                draft.editor.key(code, 1);
                true
            }
            _ => true,
        };
        if !fits {
            self.tell(T::TooLong);
        }
    }

    fn submit(&mut self, now: Instant) {
        if !self.ready(now) {
            return;
        }
        // Checking the frame can have closed the input line.
        let (masked, text, purpose) = match self.draft.get_mut() {
            Some(draft) => (
                draft.editor.mask_before_submit(),
                draft.editor.text().trim().to_owned(),
                draft.purpose.clone(),
            ),
            None => return,
        };
        match masked {
            Ok(true) => return self.tell(T::Masked),
            Err(()) => return self.tell(T::TooLong),
            Ok(false) if text.is_empty() => return self.tell(T::Empty),
            Ok(false) => {}
        }
        let params = match purpose {
            Purpose::Answer { question_id, .. } => P::Phase0Answer {
                question_id,
                choice: AnswerChoice::Free,
                free_text: Some(text),
            },
            Purpose::Blueprint => P::BlueprintRevise { text },
            Purpose::Plan => P::LaunchRevise { text },
        };
        // A change request is about the version the person read.
        let displayed = self
            .session()
            .and_then(|s| s.blueprint.as_ref())
            .filter(|_| matches!(params, P::BlueprintRevise { .. }))
            .map(|bp| BlueprintRef {
                goal_id: bp.goal_id.clone(),
                version: bp.version,
                hash: bp.hash.clone(),
            });
        self.send(params, displayed, true);
    }
}

/// Open the operating screen beside the terminal's own lease: a drop-in for
/// [`super::terminal::watch`]. `root` and `socket` are the same as there. The connection takes
/// no foreground lease, so the caller keeps holding it and asks how to leave (§22.3, §26.7).
#[cfg(unix)]
pub fn open(
    root: std::path::PathBuf,
    socket: std::path::PathBuf,
    options: Options,
) -> io::Result<()> {
    if options.dump.is_some() {
        return super::terminal::watch(root, socket, options, false);
    }
    let observer = super::live::Observer::installation(root, socket.clone());
    run(
        move || ForegroundWatch::connect_beside(&socket),
        options,
        Some(observer),
    )
}

/// The same screen on any connection. Pass `ForegroundWatch::connect_socket` when this screen
/// should hold the lease itself. Without an observer the home follows the same connection.
pub fn run(
    connect: impl Fn() -> Result<ForegroundWatch, LinkError> + Send + Sync + 'static,
    options: Options,
    observer: Option<super::live::Observer>,
) -> io::Result<()> {
    use super::terminal::Saved;
    use crate::interaction::terminal::Terminal as Modes;
    use ratatui::{Terminal, backend::CrosstermBackend, crossterm::event, layout::Size};

    let saved = Saved::load(options.no_save)?;
    let mut feed = observer.map(super::live::Observer::start).transpose()?;
    let start = Instant::now();
    let mut screen = Operate::new(connect, start);
    screen.home.set_preferences(super::Preferences {
        animate: saved.initial.animate && !options.still,
        ..saved.initial
    });
    let _ = screen
        .home
        .key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let mut still = options.still;
    let mut modes = Modes::enter(false)?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    terminal.clear()?;
    let mut shown = None;
    loop {
        let now = Instant::now();
        screen.update(now);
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
    modes.restore()?;
    let mut prefs = screen.home.preferences();
    if still {
        prefs.animate = saved.initial.animate;
    }
    saved.store(prefs)
}
