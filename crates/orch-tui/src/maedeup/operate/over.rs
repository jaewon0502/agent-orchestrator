//! Pages over the home that belong to no single goal (DESIGN.md §26). Each reads the newest
//! frame and at most one lookup, and returns to what was below it.
use super::{
    Content, Operate, T,
    draw::Sheet,
    page::{Found, Look, Step},
    summaries,
};
use crate::link::ForegroundFrame;
use orch_contract::{Locale, Snapshot};
use ratatui::crossterm::event::KeyCode;
use serde_json::Value;
use std::time::Instant;

#[derive(Clone, PartialEq)]
pub(super) enum Page {
    Summaries,
    Summary(String),
}

/// An open page, and where the person was on the one below it.
pub(super) struct Over {
    pub page: Page,
    row: usize,
    name: Option<String>,
    scroll: u16,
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
    /// Go to the most urgent row of the home.
    Urgent,
}

impl Page {
    fn look(&self) -> Option<Look> {
        summaries::look(self)
    }

    /// The names of the rows that ↑ and ↓ select.
    fn rows(&self, v: &Side) -> Vec<String> {
        summaries::rows(self, v)
    }

    /// Everything a request from this page depends on.
    fn content(&self, v: &Side) -> Value {
        summaries::content(v)
    }

    fn sheet(&self, v: &Side) -> Sheet {
        match self {
            Self::Summaries => summaries::list_sheet(v),
            Self::Summary(id) => summaries::sheet(v, id),
        }
    }

    fn key(&self, v: &Side, code: KeyCode) -> Move {
        summaries::key(self, v, code)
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
        }
    }

    pub(super) fn over_look(&self) -> Option<Look> {
        self.over.last()?.page.look()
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
        Some(over.page.sheet(&self.side(self.snapshot()?)))
    }

    pub(super) fn open_over(&mut self, page: Page, now: Instant) {
        self.over.push(Over {
            page,
            row: self.row,
            name: self.row_name(),
            scroll: self.scroll.get(),
        });
        self.row = 0;
        self.scroll.set(0);
        self.turn_page(now);
    }

    /// Return to the page below, at the row it was left on.
    pub(super) fn close_over(&mut self, now: Instant) {
        let Some(over) = self.over.pop() else { return };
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
            Move::Urgent => self.go_urgent(now),
        }
    }
}
