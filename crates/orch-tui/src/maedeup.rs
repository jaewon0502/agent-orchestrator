//! Maedeup, a Korean Ratatui view of an already synchronized screen.
//!
//! Rendering and navigation never perform I/O. Real snapshots are read-only;
//! the simulated approval and pause paths are confined to the design preview.
mod facts;
pub mod first;
mod home;
mod layout;
mod live;
#[cfg(unix)]
mod local;
pub mod metrics;
mod review;
mod settings;
pub mod terminal;
pub use settings::{Density, Preferences};
use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
};
mod mapping;
pub mod nuri;
pub mod operate;
mod preview;
mod screens;
mod theme;

use crate::{i18n::ScreenText as T, input::dubeolsik};
use nuri::Mood;
use orch_contract::{Locale, Snapshot};
use ratatui::{
    buffer::Buffer,
    crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    layout::Rect,
    text::Line,
    widgets::Widget,
};

#[derive(Default, Clone, Debug)]
struct Board {
    run_id: Option<String>,
    single_turn: bool,
    partial: bool,
    unconfirmed: usize,
    project: String,
    status: String,
    stopped: bool,
    merged: i64,
    goals: Vec<Goal>,
    running: Option<i64>,
    heartbeat_age: Option<u64>,
    queue: Option<(i64, i64)>,
    decisions: Vec<Decision>,
    jobs: Vec<Job>,
    resources: Vec<Resource>,
    /// What the engine reports about each account, or that it does not know.
    limits: Vec<(String, String)>,
    blockers: Vec<String>,
    /// What happened without the person, the recovery of a goal first (§26.6).
    banners: Vec<Banner>,
    facts: Option<facts::Facts>,
    /// The memory of a place runs short.
    pressure: bool,
}
#[derive(Default, Clone, Debug)]
struct Banner {
    text: String,
    /// The key that opens or closes it, if it has one.
    key: &'static str,
    /// What it is about, for one that a key closes on this screen alone.
    closes: Option<String>,
    /// The question about desktop notifications, which its keys answer.
    asks: bool,
}
#[derive(Default, Clone, Debug)]
struct Goal {
    title: String,
    /// Its stage, then what else holds: interrupted, or waiting to land.
    states: Vec<&'static str>,
    merged: i64,
    total: i64,
    playbook: &'static str,
    flags: Vec<facts::Badge>,
    /// What the engine does for the goal itself, else how far the milestone it works on is.
    step: Option<String>,
    /// How long the rest of it takes.
    left: Option<String>,
    /// How many cards are at each step, and the same in fewer words. Empty while none is under way.
    pipe: Vec<String>,
}

#[derive(Default, Clone, Debug)]
struct Job {
    id: String,
    /// The goal of the card. Empty where the board does not know it.
    goal: String,
    memory_key: Option<String>,
    agent: String,
    title: String,
    stage: usize,
    issue: bool,
    detail: String,
    /// The path or the command it works on (§26.2).
    object: Option<String>,
    model: Option<String>,
}
#[derive(Default, Clone, Debug)]
struct Decision {
    identity: Option<(String, i64)>,
    subject: String,
    title: String,
    age: String,
    detail: String,
    risk: String,
    fields: Vec<(&'static str, String)>,
    diff: Option<&'static str>,
    deferred: bool,
    preview_merge: bool,
    /// The engine marks it as something to know, not as a decision (§26.4).
    fyi: bool,
}

impl Board {
    /// The rows that ask for a decision. They come first, and the others go on with the numbers.
    fn asks(&self) -> usize {
        self.decisions.iter().filter(|d| !d.fyi).count()
    }
}

impl Decision {
    fn warning(&self) -> &str {
        self.risk
            .split_once(" · ")
            .map_or(&self.risk, |(warning, _)| warning)
    }
}

#[derive(Default, Clone, Debug)]
struct Resource {
    name: String,
    /// This computer, and not a host with a name of its own.
    local: bool,
    used_gib: Option<f64>,
    note: String,
    /// The engine gave a fresh reading of this host and called its memory normal.
    normal: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    Welcome,
    Home,
    Review,
    Bottlenecks,
    Guide,
    Settings,
    NewGoal,
    Exit,
}

/// The selected row when the feed was lost.
struct Lost {
    row: (String, i64),
    /// Whether `moved` was set then.
    moved: bool,
    /// Whether the home was on the screen since.
    seen: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Demo,
    Snapshot,
    Offline,
}

/// Input is constrained by what was last rendered, including a nested or
/// clipped viewport. Review authorization is reset on every navigation.
#[derive(Default, Clone, Copy)]
struct View {
    small: bool,
    width: u16,
    height: u16,
    max_scroll: u16,
    page_rows: u16,
    review_finished: bool,
}

/// What a click on the home selects.
#[derive(Clone)]
enum Hit {
    Row(usize),
    Card(CardKey),
}

/// A card by its goal and its number. A home from the status file can know no goal (`""`).
type CardKey = (String, String);

impl Job {
    fn key(&self) -> CardKey {
        (self.goal.clone(), self.id.clone())
    }

    fn is(&self, (goal, id): &CardKey) -> bool {
        let same = self.goal == *goal || self.goal.is_empty() || goal.is_empty();
        same && self.id == *id
    }
}

/// The owner supplies a monotonic, decisecond clock. Input cannot send
/// requests to the manager or turn preview text into an action target.
pub struct Maedeup {
    board: Board,
    page: Page,
    previous: Page,
    before_exit: Page,
    source: Source,
    selected: usize,
    job_offset: usize,
    view: Cell<View>,
    scroll: Cell<u16>,
    show_diff: bool,
    prefs: Preferences,
    option: usize,
    goal: String,
    local: Vec<metrics::AgentMemory>,
    simulated_source: bool,
    connection_notice: Option<&'static str>,
    /// The language of the last picture.
    locale: Locale,
    tick: u64,
    celebration: Option<u64>,
    choices: Option<HashSet<String>>,
    /// The keys of the selected row, from the surrounding screen that runs them.
    row_keys: Vec<(&'static str, String)>,
    /// Which of them the last drawing named.
    named: RefCell<Vec<&'static str>>,
    /// The keys of the card table, by its name.
    card_keys: String,
    /// The keys of the surrounding screen that work on the home now. The last one matters most.
    quick_keys: Vec<&'static str>,
    /// Something beside the home has the keys, so the home names none of its own.
    behind: Cell<bool>,
    /// How far the list of all keys is scrolled.
    help: Cell<u16>,
    /// The surrounding screen may act on this engine now.
    writable: bool,
    /// The last reading put another row, or a newer version of it, where the selected one was.
    moved: bool,
    /// What the loss of the feed took from the home, until it is back.
    lost: Option<Lost>,
    /// Whether Enter on the selected row needs a right that the surrounding screen does not have.
    refused: bool,
    /// The recovery banner that the person closed.
    closed: Option<String>,
    /// ↑ and ↓ select a card and not a row (§26.11 `Tab`).
    on_cards: bool,
    /// The selected card. It can have left the table since.
    card: Option<CardKey>,
    /// The person selected that card, and no row since. The first card is marked by itself, and
    /// where a row comes to a home without one the keys go to it: neither is the person's choice.
    chose_card: bool,
    /// Whether the person unfolded or folded the memory panel. Without a choice it opens while
    /// memory runs short.
    memory_open: Option<bool>,
    /// How many CLIs are logged in, and of how many that is not known.
    logins: Option<(usize, usize)>,
    /// The question whether the person wants desktop notifications, while it is open.
    alerts: Option<Banner>,
    /// Where the last drawing put each row and card.
    hits: RefCell<Vec<(Rect, Hit)>>,
}

impl Maedeup {
    fn new(board: Board, source: Source) -> Self {
        Self {
            board,
            source,
            page: Page::Welcome,
            previous: Page::Home,
            before_exit: Page::Home,
            selected: 0,
            job_offset: 0,
            view: Cell::default(),
            scroll: Cell::new(0),
            show_diff: false,
            prefs: Preferences::default(),
            option: 0,
            goal: String::new(),
            local: Vec::new(),
            simulated_source: false,
            connection_notice: None,
            locale: Locale::Ko,
            tick: 0,
            celebration: None,
            choices: None,
            row_keys: Vec::new(),
            named: RefCell::default(),
            card_keys: String::new(),
            quick_keys: Vec::new(),
            behind: Cell::new(false),
            help: Cell::new(0),
            writable: false,
            moved: false,
            lost: None,
            refused: false,
            closed: None,
            on_cards: false,
            chose_card: false,
            card: None,
            memory_open: None,
            logins: None,
            alerts: None,
            hits: RefCell::default(),
        }
    }

    /// Local, disposable Team Calendar example. No engine connection.
    pub fn demo() -> Self {
        Self::new(preview::sample(), Source::Demo)
    }

    /// Pass the current value of EngineLink::snapshot(), including None
    /// during a resync. A missing snapshot never falls back to demo data.
    pub fn from_snapshot(snapshot: Option<&Snapshot>) -> Self {
        let mut ui = Self::new(Board::default(), Source::Offline);
        ui.refresh(snapshot);
        ui
    }

    /// Project official scenario data through the same read-only paths, while
    /// keeping the origin explicit even during replay.
    pub fn scenario(snapshot: Option<&Snapshot>) -> Self {
        let mut ui = Self::from_snapshot(snapshot);
        ui.simulated_source = true;
        ui
    }

    fn source_tag(&self) -> ratatui::text::Span<'static> {
        if self.board.single_turn {
            theme::badge(" 로컬 · 읽기 전용 ", theme::WHITE)
        } else if self.simulated_source && self.source == Source::Snapshot {
            theme::badge(" 모의 · 읽기 전용 ", theme::CODEX)
        } else if self.writable && self.source == Source::Snapshot {
            ratatui::text::Span::default()
        } else {
            theme::tag(self.locale, self.source)
        }
    }

    /// Whether the surrounding screen may act now. Alone the home is read-only and says so.
    fn set_writable(&mut self, writable: bool) {
        self.writable = writable;
    }

    /// The rows of `decide_now` that the surrounding screen can answer, by item id. Without it
    /// every row counts as a decision, as on the read-only home.
    fn set_choices(&mut self, choices: Option<HashSet<String>>) {
        self.choices = choices;
    }

    /// What the keys do to the selected row.
    fn set_keys(
        &mut self,
        row: Vec<(&'static str, String)>,
        cards: String,
        quick: Vec<&'static str>,
    ) {
        self.row_keys = row;
        self.card_keys = cards;
        self.quick_keys = quick;
    }

    /// What Enter does to the selection. A card can have nothing to open.
    fn enter_does(&self) -> &str {
        match self.row_keys.iter().find(|(key, _)| *key == "enter") {
            Some((_, text)) => text,
            None if self.cards_focused() => "",
            None => T::HomeReview.text(self.locale),
        }
    }

    /// The keys of the selected row that are not on the screen yet, as many as fit.
    fn name_keys(&self, room: usize) -> String {
        let mut named = self.named.borrow_mut();
        let mut text = String::new();
        for (key, does) in &self.row_keys {
            if named.contains(key) {
                continue;
            }
            let longer = format!("{text}{}{does}", if text.is_empty() { "" } else { " · " });
            if Line::from(longer.as_str()).width() > room {
                break;
            }
            text = longer;
            named.push(key);
        }
        text
    }

    /// Whether the person can read on the screen what this key does to the selected row.
    fn names(&self, key: &str) -> bool {
        self.named.borrow().contains(&key)
    }

    /// The item id and version of the selected row, as it is drawn.
    fn selected_row(&self) -> Option<&(String, i64)> {
        self.board.decisions.get(self.selected)?.identity.as_ref()
    }

    /// The home is on the screen, empty or not.
    fn see_loss(&mut self) {
        if let Some(lost) = &mut self.lost {
            lost.seen = true;
        }
    }

    /// Whether the selected row is no longer the one that was drawn. Asking forgets it.
    fn take_moved(&mut self) -> bool {
        std::mem::take(&mut self.moved)
    }

    /// Select the row of this item.
    fn select_item(&mut self, id: &str) {
        let is = |d: &Decision| d.identity.as_ref().is_some_and(|(own, _)| own == id);
        if let Some(at) = self.board.decisions.iter().position(is) {
            self.select(at);
        }
    }

    fn has_rows(&self) -> bool {
        !self.board.decisions.is_empty()
    }

    /// Whether a card can be selected. Only the operating screen, which says what its rows can
    /// do, opens one.
    fn has_cards(&self) -> bool {
        self.choices.is_some()
            && self.source == Source::Snapshot
            && self.prefs.details
            && !self.board.jobs.is_empty()
    }

    /// Select what was drawn at this place. A click never runs anything (§26.13).
    fn click(&mut self, x: u16, y: u16) {
        let at = ratatui::layout::Position::new(x, y);
        let hits = self.hits.get_mut();
        let hit = hits.iter().find(|(r, _)| r.contains(at)).map(|(_, h)| h);
        match hit.cloned().filter(|_| self.page == Page::Home) {
            Some(Hit::Row(index)) => self.select(index),
            Some(Hit::Card(key)) => {
                self.on_cards = true;
                self.chose_card = true;
                self.card = Some(key);
            }
            None => {}
        }
    }

    /// Whether the keys act on the card table. Without rows nothing else can be selected.
    fn cards_focused(&self) -> bool {
        self.has_cards() && (self.on_cards || !self.has_rows())
    }

    /// Where the selected card is now.
    fn card_index(&self) -> Option<usize> {
        let key = self.card.as_ref()?;
        self.board.jobs.iter().position(|j| j.is(key))
    }

    /// The goal and the number of the selected card, while the home has it.
    fn selected_card(&self) -> Option<&CardKey> {
        self.card_index().and(self.card.as_ref())
    }

    /// The card that the keys of the person are meant for, also where it is gone or a row came
    /// that took the keys.
    fn meant_card(&self) -> Option<&CardKey> {
        let meant = self.chose_card || self.cards_focused();
        self.card.as_ref().filter(|_| meant)
    }

    /// The first card in view, with the selected one in it while the keys act on cards.
    fn first_card(&self, visible: usize) -> usize {
        let start = self.job_offset;
        match self.card_index().filter(|_| self.cards_focused()) {
            Some(at) => start.clamp((at + 1).saturating_sub(visible), at),
            None => start,
        }
        .min(self.board.jobs.len().saturating_sub(visible))
    }

    /// Move the selection. A card that is gone leaves it at the first one in view.
    fn move_card(&mut self, by: isize) {
        let visible = usize::from(self.view.get().page_rows.max(1));
        let first = self.first_card(visible);
        let last = self.board.jobs.len().saturating_sub(1);
        let at = match self.card_index() {
            Some(at) => at.saturating_add_signed(by).min(last),
            None => first,
        };
        self.card = self.board.jobs.get(at).map(Job::key);
        self.job_offset = first.clamp((at + 1).saturating_sub(visible), at);
    }

    fn banners(&self) -> impl Iterator<Item = &Banner> {
        let open = |b: &&Banner| b.closes.is_none() || b.closes != self.closed;
        // What happened comes before the question.
        self.board.banners.iter().filter(open).chain(&self.alerts)
    }

    /// What the banner that `x` closes is about.
    fn closable(&self) -> Option<&String> {
        self.banners().find_map(|b| b.closes.as_ref())
    }

    /// Close it on this screen. Nothing changes in the engine.
    fn close_banner(&mut self) {
        self.closed = self.closable().cloned();
    }

    fn memory_unfolded(&self) -> bool {
        self.memory_open.unwrap_or(self.board.pressure)
    }

    fn can_choose(&self, d: &Decision) -> bool {
        self.choices
            .as_ref()
            .is_none_or(|ids| d.identity.as_ref().is_some_and(|(id, _)| ids.contains(id)))
    }

    /// Replace all visible rows as a unit and close a stale detail view.
    pub fn refresh(&mut self, snapshot: Option<&Snapshot>) {
        self.connection_notice = None;
        // A final offline snapshot can still contain the previous run's rows.
        let snapshot = snapshot.filter(|s| s.engine.state != orch_contract::EngineState::Offline);
        self.source = if snapshot.is_some() {
            Source::Snapshot
        } else {
            Source::Offline
        };
        if let Some(s) = snapshot {
            self.locale = s.modes.locale;
        }
        let board = snapshot.map(mapping::project).unwrap_or_default();
        // A new snapshot must receive a fresh set of per-attempt readings.
        // Explicit standalone --agent-pid labels never contain a middle dot.
        self.local.retain(|row| !row.label.contains('·'));
        if snapshot.is_none()
            && let Some(row) = self.selected_row()
        {
            self.lost = Some(Lost {
                row: row.clone(),
                moved: self.moved,
                seen: false,
            });
        }
        self.replace_board(board);
        if snapshot.is_some()
            && let Some(lost) = self.lost.take()
        {
            // The loss emptied the home. A row that went meanwhile was still the last one read,
            // and the same row is new only to someone who saw the home without it.
            let other = self.selected_row() != Some(&lost.row);
            self.moved = other || if lost.seen { self.moved } else { lost.moved };
        }
    }

    fn replace_board(&mut self, board: Board) {
        let same_run = board.run_id.is_some() && board.run_id == self.board.run_id;
        let prior = self.board.decisions.get(self.selected);
        let prior = prior.filter(|_| same_run).map(|d| d.identity.clone());
        let keep = prior
            .as_ref()
            .and_then(|prior| board.decisions.iter().position(|d| d.identity == *prior));
        // A newer version of the row stays selected, but nobody has read it yet.
        let newer = prior.as_ref().and_then(|prior| {
            let (id, _) = prior.as_ref()?;
            let same = |d: &Decision| d.identity.as_ref().is_some_and(|(own, _)| own == id);
            board.decisions.iter().position(same)
        });
        if board.pressure != self.board.pressure {
            // What the person chose was about the memory as it was then.
            self.memory_open = None;
        }
        self.board = board;
        // Whatever was selected stays over a loss of the feed and a restart of the engine, also
        // where it is gone: no other card may take the next key in its place.
        if self.card.is_none() && self.source == Source::Snapshot {
            self.card = self.board.jobs.first().map(Job::key);
        }
        if self.card.as_ref().is_some_and(|(goal, _)| goal.is_empty())
            && let Some(at) = self.card_index()
        {
            // Now its goal is known, and the same number in another goal is another card.
            self.card = Some(self.board.jobs[at].key());
        }
        self.celebration = None;
        self.selected = keep.or(newer).unwrap_or(0);
        self.moved |= self.selected_row() != prior.flatten().as_ref();
        if !same_run {
            self.job_offset = 0;
        }
        if keep.is_some() || (same_run && self.page == Page::Bottlenecks) {
            // Preserve a review of the same version, or the position in a
            // long resource list during periodic read-only updates.
            return;
        }
        self.reset_scroll();
        self.goal.clear();
        if self.page == Page::NewGoal {
            self.page = Page::Home;
        }
        if self.before_exit == Page::Review {
            self.before_exit = Page::Home;
        }
        if self.page == Page::Review {
            self.page = Page::Home;
        }
        if self.previous == Page::Review {
            self.previous = Page::Home;
        }
    }

    /// Only fixed, application-provided labels are accepted; socket error text
    /// must never reach the terminal. Cleared on each new snapshot.
    pub fn set_connection_notice(&mut self, notice: Option<&'static str>) {
        self.connection_notice = notice;
    }

    pub fn preferences(&self) -> Preferences {
        self.prefs
    }

    pub fn set_preferences(&mut self, prefs: Preferences) {
        self.prefs = prefs;
    }

    /// Replace all local measurements. Only exact worker keys are eligible
    /// for the per-card column. Standalone PID labels remain separate.
    pub fn set_local_memory(&mut self, samples: Vec<metrics::AgentMemory>) {
        self.local = samples
            .into_iter()
            .map(|mut sample| {
                sample.label = mapping::plain(&sample.label);
                sample
            })
            .collect();
    }

    pub fn page(&self) -> Page {
        self.page
    }

    pub fn set_tick(&mut self, tick: u64) {
        self.tick = tick;
        if self
            .celebration
            .is_some_and(|start| tick.saturating_sub(start) >= 28)
        {
            self.celebration = None;
        }
    }

    pub fn mood(&self) -> Mood {
        if self.board.stopped || self.source == Source::Offline {
            Mood::Rest
        } else if self.celebration.is_some() {
            Mood::Merged
        } else if self.board.asks() == 0 {
            Mood::Working
        } else {
            Mood::Turn
        }
    }

    fn frame(&self) -> u64 {
        if self.prefs.animate { self.tick } else { 0 }
    }

    /// Whether the view needs a timed redraw even without input.
    pub fn moving(&self) -> bool {
        self.celebration.is_some()
            || (self.prefs.animate
                && match self.page {
                    Page::Welcome => self.prefs.character,
                    Page::Home => {
                        self.prefs.character
                            && self.mood() != Mood::Rest
                            && layout::Layout::home(self, self.view.get().height).hero == 6
                    }
                    _ => false,
                })
    }

    fn can_review_blocker(&self) -> bool {
        !self.board.stopped && self.board.decisions.iter().any(|d| d.preview_merge)
    }

    fn reset_scroll(&mut self) {
        self.scroll.set(0);
        self.show_diff = false;
        self.view.set(View {
            small: self.view.get().small,
            ..View::default()
        });
    }

    /// Move a long text by a line or a page.
    fn read_on(&self, place: &Cell<u16>, code: KeyCode) {
        use KeyCode::{Down, PageDown, PageUp};
        let view = self.view.get();
        let by = if matches!(code, PageDown | PageUp) {
            view.page_rows.max(1)
        } else {
            1
        };
        let last = place.get().min(view.max_scroll);
        place.set(if matches!(code, Down | PageDown) {
            last.saturating_add(by).min(view.max_scroll)
        } else {
            last.saturating_sub(by)
        });
        self.view.set(View {
            review_finished: false,
            ..view
        });
    }

    fn select(&mut self, index: usize) {
        self.on_cards = false;
        self.chose_card &= !self.has_rows();
        self.selected = index.min(self.board.decisions.len().saturating_sub(1));
        self.reset_scroll();
    }

    fn enter_goal(&mut self, code: KeyCode) {
        use KeyCode::{Backspace, Char, Enter, Esc};
        match code {
            Esc => self.page = Page::Home,
            Backspace => {
                self.goal.pop();
            }
            Enter if !self.goal.trim().is_empty() => {
                let id = self.board.goals.len() + 7;
                self.board.goals.insert(
                    0,
                    Goal {
                        title: format!("G{id}  {}", self.goal.trim()),
                        total: 1,
                        ..Goal::default()
                    },
                );
                // The preview goal is local; keep the user's layout unchanged.
                self.page = Page::Home;
            }
            Char(c) if self.goal.len() < 240 && !mapping::plain(&c.to_string()).is_empty() => {
                self.goal.push(c)
            }
            _ => {}
        }
        if self.page == Page::Home {
            self.goal.clear();
        }
    }

    /// Returns true only when the terminal owner should exit.
    pub fn key(&mut self, mut key: KeyEvent) -> bool {
        use KeyCode::{Backspace, Char, Down, Enter, Esc, Left, PageDown, PageUp, Right, Tab, Up};
        use Page::*;
        if key.kind == KeyEventKind::Release {
            return false;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == Char('c') {
            return true;
        }
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
            || (key.kind == KeyEventKind::Repeat
                && !matches!(key.code, Up | Down | PageDown | PageUp | Backspace))
        {
            return false;
        }
        let typed = key.code;
        if let Char(c) = typed {
            key.code = Char(dubeolsik(c).unwrap_or(c));
        }
        let view = self.view.get();
        if view.small {
            return key.code == Char('q') && self.page != NewGoal;
        }
        if self.page == NewGoal {
            self.enter_goal(typed);
            return false;
        }
        if self.page == Exit {
            if key.code == Enter {
                return true;
            }
            if matches!(key.code, Esc | Char('q')) {
                self.page = self.before_exit;
            }
            return false;
        }
        if key.code == Char('q') {
            self.before_exit = self.page;
            self.page = Exit;
            self.view.set(View {
                review_finished: false,
                ..view
            });
            return false;
        }
        if matches!(self.page, Settings | Guide) {
            if matches!(key.code, Esc | Char('o') | Char('?')) {
                self.page = self.previous;
            } else if self.page == Settings {
                self.prefs.key(&mut self.option, key.code);
            } else if matches!(key.code, Up | Down | PageDown | PageUp) {
                self.read_on(&self.help, key.code);
            }
            return false;
        }
        match key.code {
            Esc => self.page = Home,
            Char('?') | Char('o') => {
                self.previous = self.page;
                self.page = if key.code == Char('o') {
                    Settings
                } else {
                    self.help.set(0);
                    Guide
                };
                self.view.set(View {
                    review_finished: false,
                    ..view
                });
            }
            Char(' ') => self.prefs.animate = !self.prefs.animate,
            Char('/')
                if self.page == Home && self.source == Source::Demo && !self.board.stopped =>
            {
                self.page = NewGoal
            }
            Char('t') => {
                self.reset_scroll();
                self.page = if self.page == Bottlenecks {
                    Home
                } else {
                    Bottlenecks
                };
            }
            Char('d')
                if self.page == Review && self.board.decisions[self.selected].diff.is_some() =>
            {
                let expand = !self.show_diff;
                self.reset_scroll();
                self.show_diff = expand;
            }
            Char('h') if self.page == Home && self.prefs.memory => {
                self.memory_open = Some(!self.memory_unfolded());
            }
            Char('x') if self.page == Home && self.closable().is_some() => self.close_banner(),
            Char('x') if self.page == Review && self.source == Source::Demo => {
                let item = &mut self.board.decisions[self.selected];
                item.deferred = !item.deferred;
                self.page = Home;
            }
            Up | Down | PageDown | PageUp if matches!(self.page, Review | Bottlenecks) => {
                self.read_on(&self.scroll, key.code);
            }
            // Nothing is there to select, and what was selected can come back.
            Tab | Up | Down | PageUp | PageDown
                if self.page == Home && self.board.jobs.is_empty() && !self.has_rows() => {}
            Tab if self.page == Home => {
                self.on_cards = self.has_cards() && !self.cards_focused();
                self.chose_card = self.cards_focused();
                if self.cards_focused() && self.card_index().is_none() {
                    self.move_card(0);
                }
            }
            Up | Down | PageUp | PageDown if self.page == Home && self.cards_focused() => {
                let page = isize::try_from(view.page_rows.max(1)).unwrap_or(1);
                self.chose_card = true;
                self.move_card(match key.code {
                    Up => -1,
                    Down => 1,
                    PageUp => -page,
                    _ => page,
                });
            }
            Up | Down if self.page == Home => {
                self.select(if key.code == Down {
                    self.selected + 1
                } else {
                    self.selected.saturating_sub(1)
                });
            }
            Left | Right if self.page == Review => {
                self.select(if key.code == Right {
                    self.selected + 1
                } else {
                    self.selected.saturating_sub(1)
                });
            }
            Char(c @ '1'..='9')
                if self.page == Home
                    && (c as usize - '0' as usize) <= self.board.decisions.len() =>
            {
                self.select(c as usize - '1' as usize);
            }
            PageDown | PageUp if self.page == Home && self.prefs.details => {
                let end = usize::from(view.max_scroll);
                let at = self.job_offset.min(end);
                self.job_offset = if key.code == PageDown {
                    (at + usize::from(view.page_rows.max(1))).min(end)
                } else {
                    at.saturating_sub(usize::from(view.page_rows.max(1)))
                };
            }
            Char('!') if self.source == Source::Demo => {
                self.board.stopped = true;
                self.celebration = None;
                self.page = Home;
            }
            Char('r') if self.source == Source::Demo => {
                self.board = preview::sample();
                self.select(0);
                self.job_offset = 0;
                self.celebration = None;
                self.page = Welcome;
            }
            Enter if self.page == Home && self.source == Source::Demo && self.board.stopped => {
                self.board.stopped = false
            }
            Enter if self.page == Home && !self.board.decisions.is_empty() => {
                self.reset_scroll();
                self.page = Review;
            }
            Enter
                if self.page == Review
                    && self.source == Source::Demo
                    && view.review_finished
                    && !self.board.decisions[self.selected].deferred =>
            {
                self.resolve_preview()
            }
            Enter if self.page == Bottlenecks && self.can_review_blocker() => {
                if let Some(i) = self.board.decisions.iter().position(|d| d.preview_merge) {
                    self.select(i);
                    self.page = Review;
                }
            }
            Enter if matches!(self.page, Welcome | Bottlenecks) => self.page = Home,
            _ => {}
        }
        false
    }
}

impl Maedeup {
    /// Draw the home while a panel beside it has the keys.
    fn draw_behind(&self, area: Rect, buf: &mut Buffer) {
        self.behind.set(true);
        self.draw_above(area, 0, buf);
        self.behind.set(false);
    }

    /// Draw in `area` without its last `taken` rows. The window did not change its size, so the
    /// place in a long text stays.
    fn draw_above(&self, area: Rect, taken: u16, buf: &mut Buffer) {
        let area = area.intersection(buf.area);
        let small = area.width < 48 || area.height < 14;
        let previous = self.view.replace(View {
            small,
            width: area.width,
            height: area.height,
            ..View::default()
        });
        self.hits.borrow_mut().clear();
        self.named.borrow_mut().clear();
        if previous.width != area.width || previous.height != area.height || small {
            self.scroll.set(0);
        }
        if area.is_empty() {
            return;
        }
        theme::background(area, buf);
        if small {
            theme::line(buf, area, 0, T::WidenWindow.text(self.locale), theme::GOLD);
            theme::line(buf, area, 1, T::WidenQuit.text(self.locale), theme::MUTED);
            return;
        }
        let area = theme::area(area, 0, 0, area.width, area.height - taken.min(area.height));
        match self.page {
            Page::Settings => self.prefs.draw_home(area, buf, self.option, self),
            Page::Home => home::draw(self, area, buf),
            _ => screens::draw(self, area, buf),
        }
    }
}

impl Widget for &Maedeup {
    fn render(self, area: Rect, buf: &mut Buffer) {
        self.draw_above(area, 0, buf);
    }
}
