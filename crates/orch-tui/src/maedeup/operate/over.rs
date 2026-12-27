//! Pages over the home that belong to no single goal (DESIGN.md §26). Each reads the newest
//! frame and at most one lookup, and returns to what was below it.
use super::{
    Content, Operate, Purpose, SETTLE, T, control, doctor,
    draw::Sheet,
    events, makeup,
    page::{Found, Look, Step},
    peek,
    search::Search,
    settings, skills, stop, summaries,
};
use crate::{
    link::ForegroundFrame,
    maedeup::theme::{GOLD, RED, span},
};
use orch_contract::{Locale, SettingKey, Snapshot};
use ratatui::{
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers},
    text::Line,
};
use serde_json::{Value, json};
use std::{collections::BTreeSet, time::Instant};

#[derive(Clone, PartialEq)]
pub(super) enum Page {
    Summaries,
    Summary(String),
    Settings,
    Setting(SettingKey),
    /// The row of `todo` about control files that were changed by hand.
    Control(String),
    /// The skills that the person took out of the choice to confirm.
    Skills(BTreeSet<String>),
    Doctor,
    /// What an attempt of a card does: the card, then the attempt.
    Peek(String, String),
    /// The cleaned log of the attempt below.
    Log,
    /// What happened, newest last.
    Events(events::Part),
    /// The cleaned log of an attempt that ended.
    Ended(events::Ended),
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
    pub search: Option<Search>,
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
    /// Whether the last drawing had the selected row in it.
    pub row_shown: bool,
    pub peek: Option<&'a peek::Watched>,
    /// What the person looks for on the page.
    pub find: Option<&'a str>,
}

impl<'a> Side<'a> {
    pub fn json(&self) -> Option<&'a Value> {
        match self.found? {
            Found::Json(value) => Some(value),
            Found::Diagnosis(_) => None,
        }
    }

    /// What stands in for an answer that is not there, or that this version cannot read.
    pub fn pending(&self, lost: T) -> Line<'static> {
        let (text, color) = if self.failed && !self.writable {
            (T::NoRights, RED)
        } else if self.failed || self.found.is_some() {
            (lost, RED)
        } else {
            (T::Loading, GOLD)
        };
        Line::from(span(text.text(self.l), color))
    }
}

/// What a key of such a page asks for.
pub(super) enum Move {
    Step(Step),
    Open(Page),
    /// Show this page in the place of the open one.
    Turn(Page),
    /// The same page after a change that is only on this screen.
    Change(Page),
    /// Select this row.
    Row(usize),
    /// The settings of this screen alone.
    Display,
    LogPage(i64),
    /// Go to the most urgent row of the home.
    Urgent,
    StopAll,
}

/// `r` reads the page again once its first answer came.
pub(super) fn reload(v: &Side, code: KeyCode) -> Move {
    let asked = v.failed || v.found.is_some();
    Move::Step(match code {
        KeyCode::Char('r') if asked => Step::Reload,
        _ => Step::Nothing,
    })
}

impl Page {
    /// Whether `/` looks for a text here.
    pub fn searched(&self) -> bool {
        matches!(
            self,
            Self::Peek(..) | Self::Log | Self::Events(_) | Self::Ended(_)
        )
    }

    /// Whether the record goes on outside of what is loaded.
    fn part(&self, v: &Side) -> bool {
        let says = |key: &str| v.json().map_or(&Value::Null, |found| &found[key]);
        match self {
            Self::Peek(..) | Self::Log => v.peek.is_some_and(|w| w.part()),
            Self::Events(part) => !part.before.is_empty() || !says("before").is_null(),
            Self::Ended(_) => says("pages").as_i64() > Some(1),
            _ => false,
        }
    }

    fn look(&self, s: &Snapshot) -> Option<Look> {
        match self {
            Self::Summaries | Self::Summary(_) => summaries::look(self),
            Self::Settings | Self::Setting(_) => Some(settings::look()),
            Self::Skills(_) => Some(skills::look()),
            Self::Doctor => Some(doctor::look()),
            Self::Peek(_, attempt) => peek::look(s, attempt),
            Self::Events(part) => Some(events::look(part)),
            Self::Ended(ended) => Some(events::log_look(ended)),
            Self::Log | Self::Stop | Self::Makeup | Self::Control(_) => None,
        }
    }

    /// The names of the rows that ↑ and ↓ select.
    fn rows(&self, v: &Side) -> Vec<String> {
        match self {
            Self::Summaries => summaries::rows(v),
            Self::Settings => settings::rows(v),
            Self::Setting(key) => settings::choice_rows(v, *key),
            Self::Skills(_) => skills::rows(v),
            Self::Stop => stop::rows(v),
            Self::Events(_) => events::rows(v),
            _ => Vec::new(),
        }
    }

    /// Everything a request from this page depends on.
    fn content(&self, v: &Side) -> Value {
        match self {
            Self::Settings | Self::Setting(_) => settings::content(v),
            Self::Control(id) => control::content(v, id),
            Self::Skills(_) => skills::content(v),
            _ => json!({ "found": v.json(), "failed": v.failed, "rows": self.rows(v) }),
        }
    }

    fn sheet(&self, v: &Side) -> Option<Sheet> {
        match self {
            Self::Summaries => Some(summaries::list_sheet(v)),
            Self::Summary(id) => Some(summaries::sheet(v, id)),
            Self::Settings => Some(settings::list_sheet(v)),
            Self::Setting(key) => Some(settings::sheet(v, *key)),
            Self::Control(id) => Some(control::sheet(v, id)),
            Self::Skills(left_out) => Some(skills::sheet(v, left_out)),
            Self::Doctor => Some(doctor::sheet(v)),
            Self::Peek(_, attempt) => peek::sheet(v, attempt),
            Self::Log => peek::log_sheet(v),
            Self::Events(part) => Some(events::sheet(v, part)),
            Self::Ended(ended) => Some(events::log_sheet(v, ended)),
            Self::Stop => Some(stop::sheet(v)),
            Self::Makeup => Some(makeup::sheet(v)),
        }
    }

    fn key(&self, v: &Side, code: KeyCode) -> Move {
        match self {
            Self::Summaries | Self::Summary(_) => summaries::key(self, v, code),
            Self::Settings => settings::list_key(v, code),
            Self::Setting(key) => settings::key(v, *key, code),
            Self::Control(id) => control::key(v, id, code),
            Self::Skills(left_out) => skills::key(v, left_out, code),
            Self::Doctor => reload(v, code),
            Self::Peek(_, attempt) => peek::key(v, attempt, code),
            Self::Log => peek::log_key(v, code),
            Self::Events(part) => events::key(v, part, code),
            Self::Ended(ended) => events::log_key(v, ended, code),
            Self::Stop => stop::key(v, code),
            Self::Makeup => Move::Step(Step::Nothing),
        }
    }
}

impl Operate {
    pub(super) fn side<'a>(&'a self, s: &'a Snapshot) -> Side<'a> {
        let answer = self.fetch.as_ref().and_then(|f| f.answer.as_ref());
        Side {
            s,
            l: s.modes.locale,
            row: self.row,
            found: answer.and_then(|a| a.as_ref().ok()),
            failed: matches!(answer, Some(Err(()))),
            writable: self.frame.as_ref().is_some_and(ForegroundFrame::writable),
            row_shown: self.row_shown.get(),
            peek: self.peek.as_ref(),
            find: (self.over.last())
                .and_then(|over| over.search.as_ref())
                .map(|search| &*search.text),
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
        let (over, v) = (self.over.last()?, self.side(self.snapshot()?));
        let mut sheet = over.page.sheet(&v)?;
        if let Some(search) = &over.search {
            search.show(v.l, over.page.part(&v), &mut sheet);
        }
        Some(sheet)
    }

    pub(super) fn open_over(&mut self, page: Page, now: Instant) {
        // The rows of the log are not read yet. The first answer brings this to its last one.
        let row = if matches!(page, Page::Events(_)) {
            usize::MAX
        } else {
            0
        };
        self.over.push(Over {
            page,
            row: self.row,
            name: self.row_name(),
            scroll: self.scroll.get(),
            follow: self.follow.get(),
            search: None,
        });
        self.start_watching(now);
        self.row = row;
        self.scroll.set(0);
        self.turn_page(now);
    }

    /// Return to the page below, at the row it was left on.
    pub(super) fn close_over(&mut self, now: Instant) {
        let Some(over) = self.over.pop() else { return };
        self.known.read = false;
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

    /// Show this page in the place of the open one. Esc leads back to the same row below.
    pub(super) fn turn_over(&mut self, page: Page, now: Instant) {
        let Some(mut old) = self.over.pop() else {
            return;
        };
        if let Some(search) = &mut old.search {
            search.at = None;
        }
        self.stop_watching(&old.page);
        self.open_over(page.clone(), now);
        if let Some(new) = self.over.last_mut() {
            *new = Over { page, ..old };
        }
    }

    /// Close them without going back to a row of the page below.
    pub(super) fn close_all_over(&mut self) {
        self.known.read &= self.over.is_empty();
        self.over.clear();
        self.peek = None;
    }

    fn turn_page(&mut self, now: Instant) {
        (self.gone_at, self.landed) = (None, None);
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
        match code {
            KeyCode::Char('/') if over.page.searched() => {
                return self.open_line(String::new(), Purpose::Search);
            }
            KeyCode::Char('n' | 'N') if over.search.is_some() => return self.go_to_match(code),
            _ => {}
        }
        match over.page.key(&self.side(s), code) {
            Move::Step(step) => self.run_step(step, now),
            Move::Open(page) => self.open_over(page, now),
            Move::Turn(page) => self.turn_over(page, now),
            Move::Change(page) => {
                if let Some(over) = self.over.last_mut() {
                    over.page = page;
                }
                self.repaint(now);
            }
            Move::Row(row) => {
                self.row = row;
                self.picked = None;
                self.scroll.set(0);
            }
            Move::Display => {
                self.close_all_over();
                self.leave_page(now);
                let o = KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE);
                let _ = self.home.key(o);
            }
            Move::LogPage(by) => self.turn_log(by),
            Move::Urgent => self.go_urgent(now),
            // It never waits, but here the person did not go to it line by line.
            Move::StopAll
                if self
                    .landed
                    .is_some_and(|at| now.saturating_duration_since(at) < SETTLE) =>
            {
                self.tell(T::Changed);
            }
            Move::StopAll => self.stop_all(),
        }
    }
}
