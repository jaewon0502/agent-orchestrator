//! Pages over the home that belong to no single goal (DESIGN.md §26). Each reads the newest
//! frame and at most one lookup, and returns to what was below it.
use super::{
    Content, Operate, T,
    draw::Sheet,
    makeup,
    page::{Found, Look, Step},
    peek, stop, summaries,
};
use crate::link::ForegroundFrame;
use orch_contract::{Locale, Snapshot};
use ratatui::crossterm::event::KeyCode;
use serde_json::{Value, json};
use std::time::Instant;

#[derive(Clone, PartialEq)]
pub(super) enum Page {
    Summaries,
    Summary(String),
    /// What an attempt of a card does: the card, then the attempt.
    Peek(String, String),
    /// The cleaned log of the attempt below.
    Log,
    /// What to stop.
    Stop,
    /// Who works, and with which model.
    Makeup,
}

/// An open page, and where the person was on the one below it.
pub(super) struct Over {
    pub page: Page,
    row: usize,
    name: Option<String>,
    scroll: u16,
    follow: bool,
}

/// What such a page is drawn from.
pub(super) struct Side<'a> {
    pub s: &'a Snapshot,
    pub l: Locale,
    pub row: usize,
    /// The answer to [`Page::look`].
    pub found: Option<&'a Found>,
    pub failed: bool,
    /// Whether this screen has the rights that a lookup needs too.
    pub writable: bool,
    pub peek: Option<&'a peek::Watched>,
}

impl<'a> Side<'a> {
    pub fn json(&self) -> Option<&'a Value> {
        match self.found? {
            Found::Json(value) => Some(value),
            Found::Diagnosis(_) => None,
        }
    }
}

/// What a key of such a page asks for.
pub(super) enum Move {
    Step(Step),
    Open(Page),
    /// Show this page in the place of the open one.
    Turn(Page),
    LogPage(i64),
    /// Go to the most urgent row of the home.
    Urgent,
    StopAll,
}

impl Page {
    fn look(&self, s: &Snapshot) -> Option<Look> {
        match self {
            Self::Summaries | Self::Summary(_) => summaries::look(self),
            Self::Peek(_, attempt) => peek::look(s, attempt),
            Self::Log | Self::Stop | Self::Makeup => None,
        }
    }

    /// The names of the rows that ↑ and ↓ select.
    fn rows(&self, v: &Side) -> Vec<String> {
        match self {
            Self::Summaries => summaries::rows(v),
            Self::Stop => stop::rows(v),
            _ => Vec::new(),
        }
    }

    /// Everything a request from this page depends on.
    fn content(&self, v: &Side) -> Value {
        json!({ "found": v.json(), "failed": v.failed, "rows": self.rows(v) })
    }

    fn sheet(&self, v: &Side) -> Option<Sheet> {
        match self {
            Self::Summaries => Some(summaries::list_sheet(v)),
            Self::Summary(id) => Some(summaries::sheet(v, id)),
            Self::Peek(_, attempt) => peek::sheet(v, attempt),
            Self::Log => peek::log_sheet(v),
            Self::Stop => Some(stop::sheet(v)),
            Self::Makeup => Some(makeup::sheet(v)),
        }
    }

    fn key(&self, v: &Side, code: KeyCode) -> Move {
        match self {
            Self::Summaries | Self::Summary(_) => summaries::key(self, v, code),
            Self::Peek(_, attempt) => peek::key(v, attempt, code),
            Self::Log => peek::log_key(code),
            Self::Stop => stop::key(v, code),
            Self::Makeup => Move::Step(Step::Nothing),
        }
    }
}

impl Operate {
    fn side<'a>(&'a self, s: &'a Snapshot) -> Side<'a> {
        let answer = self.fetch.as_ref().and_then(|f| f.answer.as_ref());
        Side {
            s,
            l: s.modes.locale,
            row: self.row,
            found: answer.and_then(|a| a.as_ref().ok()),
            failed: matches!(answer, Some(Err(()))),
            writable: self.frame.as_ref().is_some_and(ForegroundFrame::writable),
            peek: self.peek.as_ref(),
        }
    }

    pub(super) fn over_look(&self) -> Option<Look> {
        self.over.last()?.page.look(self.snapshot()?)
    }

    pub(super) fn over_rows(&self) -> Option<Vec<String>> {
        let over = self.over.last()?;
        Some(over.page.rows(&self.side(self.snapshot()?)))
    }

    pub(super) fn over_content(&self, s: &Snapshot) -> Option<Content> {
        let over = self.over.last()?;
        Some(Content::Home(over.page.content(&self.side(s))))
    }

    pub(super) fn over_sheet(&self) -> Option<Sheet> {
        let over = self.over.last()?;
        over.page.sheet(&self.side(self.snapshot()?))
    }

    pub(super) fn open_over(&mut self, page: Page, now: Instant) {
        self.over.push(Over {
            page,
            row: self.row,
            name: self.row_name(),
            scroll: self.scroll.get(),
            follow: self.follow.get(),
        });
        self.start_watching(now);
        self.row = 0;
        self.scroll.set(0);
        self.turn_page(now);
    }

    /// Return to the page below, at the row it was left on.
    pub(super) fn close_over(&mut self, now: Instant) {
        let Some(over) = self.over.pop() else { return };
        self.stop_watching(&over.page);
        self.follow.set(over.follow);
        self.row = over.row;
        self.scroll.set(over.scroll);
        self.turn_page(now);
        self.picked = over.name;
        self.keep_row(None, now);
        if self.goal_page && self.frame.is_some() && self.current().is_none() {
            // The goal below left the feed meanwhile.
            self.goal_page = false;
            self.tell(T::MovedOn);
        }
    }

    /// Close them without going back to a row of the page below.
    pub(super) fn close_all_over(&mut self) {
        self.over.clear();
        self.peek = None;
    }

    fn turn_page(&mut self, now: Instant) {
        self.picked = None;
        self.fetch = None;
        self.result = None;
        self.refusals.clear();
        self.notice = None;
        self.repaint(now);
    }

    pub(super) fn act_over(&mut self, code: KeyCode, now: Instant) {
        self.press(code, self.row, now);
        let (Some(over), Some(s)) = (self.over.last(), self.snapshot()) else {
            return;
        };
        match over.page.key(&self.side(s), code) {
            Move::Step(step) => self.run_step(step, now),
            Move::Open(page) => self.open_over(page, now),
            Move::Turn(page) => {
                self.close_over(now);
                self.open_over(page, now);
            }
            Move::LogPage(by) => self.turn_log(by),
            Move::Urgent => self.go_urgent(now),
            Move::StopAll => self.stop_all(),
        }
    }
}
