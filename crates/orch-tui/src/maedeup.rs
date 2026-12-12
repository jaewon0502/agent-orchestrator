//! Maedeup, a Korean Ratatui view of an already synchronized screen.
//!
//! Rendering and navigation never perform I/O. Real snapshots are read-only;
//! the simulated approval and pause paths are confined to the design preview.
mod home;
mod mapping;
pub mod nuri;
mod preview;
mod screens;
mod theme;

use nuri::Mood;
use orch_contract::Snapshot;
use ratatui::{
    buffer::Buffer,
    crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    layout::Rect,
    widgets::Widget,
};

#[derive(Default, Clone, Debug)]
struct Board {
    project: String,
    status: String,
    stopped: bool,
    merged: i64,
    goals: Vec<String>,
    decisions: Vec<Decision>,
    jobs: Vec<Job>,
    resources: Vec<Resource>,
    blockers: Vec<String>,
}
#[derive(Default, Clone, Debug)]
struct Job {
    id: String,
    agent: String,
    title: String,
    stage: usize,
    issue: bool,
    detail: String,
}
#[derive(Default, Clone, Debug)]
struct Decision {
    title: String,
    age: String,
    detail: String,
    preview_merge: bool,
}
#[derive(Default, Clone, Debug)]
struct Resource {
    name: String,
    used_gib: Option<f64>,
    note: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    Welcome,
    Home,
    Review,
    Bottlenecks,
    Guide,
    Exit,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Demo,
    Snapshot,
    Offline,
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
    blocker_offset: usize,
    details: bool,
    memory: bool,
    character: bool,
    animate: bool,
    tick: u64,
    celebration: Option<u64>,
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
            blocker_offset: 0,
            details: true,
            memory: true,
            character: true,
            animate: true,
            tick: 0,
            celebration: None,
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

    /// Replace all visible rows as a unit and close a stale detail view.
    pub fn refresh(&mut self, snapshot: Option<&Snapshot>) {
        self.source = if snapshot.is_some() {
            Source::Snapshot
        } else {
            Source::Offline
        };
        self.board = snapshot.map(mapping::project).unwrap_or_default();
        self.celebration = None;
        self.selected = 0;
        self.job_offset = 0;
        self.blocker_offset = 0;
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
        } else if self.board.decisions.is_empty() {
            Mood::Working
        } else {
            Mood::Turn
        }
    }

    fn frame(&self) -> u64 {
        if self.animate { self.tick } else { 0 }
    }

    /// Whether the view needs a timed redraw even without input.
    pub fn moving(&self) -> bool {
        self.celebration.is_some()
            || (self.animate
                && match self.page {
                    Page::Welcome => self.character,
                    Page::Home => self.character && self.mood() != Mood::Rest,
                    _ => false,
                })
    }

    fn step(&mut self, forward: bool) {
        let (cursor, len) = match self.page {
            Page::Home | Page::Review => (&mut self.selected, self.board.decisions.len()),
            Page::Bottlenecks => (
                &mut self.blocker_offset,
                self.board.blockers.len() + self.board.resources.len(),
            ),
            _ => return,
        };
        *cursor = if forward {
            cursor.saturating_add(1).min(len.saturating_sub(1))
        } else {
            cursor.saturating_sub(1)
        };
    }

    /// Returns true only when the terminal owner should exit.
    pub fn key(&mut self, key: KeyEvent) -> bool {
        use KeyCode::{Char, Down, Enter, Esc, PageDown, PageUp, Up};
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
        {
            return false;
        }
        if key.kind == KeyEventKind::Repeat && !matches!(key.code, Up | Down | PageDown | PageUp) {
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
        match key.code {
            Char('q') => {
                self.before_exit = self.page;
                self.page = Exit;
            }
            Esc if self.page == Guide => self.page = self.previous,
            Esc | Char('x') => self.page = Home,
            Char('?') if self.page != Guide => {
                self.previous = self.page;
                self.page = Guide;
            }
            Char('n') => self.character = !self.character,
            Char('m') => self.memory = !self.memory,
            Char('d') => self.details = !self.details,
            Char(' ') => self.animate = !self.animate,
            Char('t') => {
                self.blocker_offset = 0;
                self.page = if self.page == Bottlenecks {
                    Home
                } else {
                    Bottlenecks
                };
            }
            Up | Down => self.step(key.code == Down),
            PageDown | PageUp if self.page == Home => {
                self.job_offset = if key.code == PageDown {
                    self.job_offset
                        .saturating_add(1)
                        .min(self.board.jobs.len().saturating_sub(1))
                } else {
                    self.job_offset.saturating_sub(1)
                };
            }
            Char('!') if self.source == Source::Demo => {
                self.board.stopped = true;
                self.celebration = None;
                self.page = Home;
            }
            Char('r') if self.source == Source::Demo => {
                self.board = preview::sample();
                self.selected = 0;
                self.job_offset = 0;
                self.celebration = None;
                self.page = Welcome;
            }
            Enter if self.page == Home && self.source == Source::Demo && self.board.stopped => {
                self.board.stopped = false
            }
            Enter if self.page == Home && !self.board.decisions.is_empty() => self.page = Review,
            Enter if self.page == Review && self.source == Source::Demo => self.resolve_preview(),
            Enter if self.page == Welcome || self.page == Bottlenecks => self.page = Home,
            _ => {}
        }
        false
    }
}

impl Widget for &Maedeup {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let area = area.intersection(buf.area);
        if area.is_empty() {
            return;
        }
        theme::background(area, buf);
        if area.width < 48 || area.height < 14 {
            theme::line(
                buf,
                area,
                0,
                "창을 48 × 14 이상으로 넓혀 주세요.",
                theme::GOLD,
            );
            theme::line(buf, area, 1, "Ctrl+C  종료", theme::MUTED);
            return;
        }
        match self.page {
            Page::Home => home::draw(self, area, buf),
            _ => screens::draw(self, area, buf),
        }
    }
}
