//! What a page module gives the operating screen (screens 4 and 5, DESIGN.md §25.5, §25.6).
//!
//! A module is pure: it reads a [`View`] and names rows, text and requests. `Operate` alone
//! sends. It checks that the drawn page is current and was shown long enough, sends once,
//! reports a lost answer as unknown, and shows refusals and the engine's own confirmations.
//!
//! `Operate` keeps these keys: `!`, Esc, `q`, Tab, Ctrl+C, and the ones that scroll. ↑ and ↓
//! select a row while [`Module::rows`] is not zero. Other letters arrive as their Latin key.
// The modules of screens 4 and 5 use the rest once they land.
#![allow(dead_code)]
use super::{P, T, finish, over, running};
use crate::link::{Diagnosis, FeedbackUpdate};
use orch_contract::{
    ActionResult, Expect, GoalPhase as Phase, GoalRow, Locale, ProofBundle, Snapshot, TargetRef,
    TodoItem, ids::Kind,
};
use ratatui::{crossterm::event::KeyCode, text::Line};
use serde_json::Value;
use std::sync::Arc;

pub(super) struct View<'a> {
    pub snapshot: &'a Snapshot,
    pub goal: &'a GoalRow,
    pub locale: Locale,
    /// The selected row. [`Module::content`] must not depend on it.
    pub row: usize,
    /// Whether the person sees which row is selected. Paging can move it out of view.
    pub row_shown: bool,
    /// Whether all of the selected row was on the screen, if its Enter lets a change in. True for
    /// any other row.
    pub row_read: bool,
    /// The item that [`Step::Open`] opened. It may have left the snapshot since.
    pub open: Option<&'a str>,
    /// The answer to [`Module::query`]. An old one stays until the next arrives.
    pub found: Option<&'a Found>,
    /// The query was refused or its answer was unusable.
    pub failed: bool,
    /// What the engine returned with the last request that it accepted from this page.
    pub result: Option<&'a ActionResult>,
    /// What became of recent feedback, the newest last. It is never part of a request.
    pub feedback: &'a [FeedbackUpdate],
}

/// A read-only lookup behind a page. It runs on the subscription, never on the drawing thread.
#[derive(Clone, PartialEq)]
pub(super) enum Look {
    /// One of `orch_client::QUERIES`. The module decodes the answer.
    Query(&'static str, Value),
    /// `orchestration` with these arguments as `view`, beside the answer to `settings`.
    Models(Value),
    /// The diagnosis of a held card's row. It changes with the row's version.
    Diagnosis(Box<TodoItem>),
}

pub(super) enum Found {
    Json(Value),
    Diagnosis(Arc<Diagnosis>),
}

impl PartialEq for Found {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Json(a), Self::Json(b)) => a == b,
            (Self::Diagnosis(a), Self::Diagnosis(b)) => a.report() == b.report(),
            _ => false,
        }
    }
}

impl<'a> View<'a> {
    pub fn json(&self) -> Option<&'a Value> {
        match self.found? {
            Found::Json(value) => Some(value),
            Found::Diagnosis(_) => None,
        }
    }

    pub fn diagnosis(&self) -> Option<&'a Diagnosis> {
        match self.found? {
            Found::Diagnosis(value) => Some(value),
            Found::Json(_) => None,
        }
    }
}

/// A request without its id. Pin what the person read in `expect` and `item_id`.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Request {
    pub params: P,
    pub target: Option<TargetRef>,
    pub item_id: Option<String>,
    pub expect: Expect,
    /// Send `params` as a choice of the shown diagnosis. The other fields are then unused.
    pub diagnosed: bool,
}

impl Request {
    /// A request about the goal itself, with nothing pinned.
    pub fn about(goal: &str, params: P) -> Self {
        Self {
            target: TargetRef::new(Kind::Goal, goal).ok(),
            ..Self::alone(params)
        }
    }

    /// A request about no goal or row, with nothing pinned.
    pub fn alone(params: P) -> Self {
        Self {
            params,
            target: None,
            item_id: None,
            expect: Expect {
                snapshot_seq: None,
                item_version: None,
                blueprint: None,
                merge_id: None,
            },
            diagnosed: false,
        }
    }
}

/// The entry of [`Module::content`] for what a page shows beside its subject. A change there has
/// to be read before a key acts, like any other, but no typed text is about it.
pub(super) const NEWS: &str = "news";

/// What a key asks for.
pub(super) enum Step {
    Nothing,
    /// Show an item of the page, or an item of that item. Esc returns to the row it was opened
    /// from.
    Open(String),
    Send(Box<Request>),
    /// Send after a second Enter. `detail` is shown as it is: clean it first. Do not use this
    /// where the engine asks for its own confirmation.
    Ask {
        title: T,
        detail: Option<String>,
        request: Box<Request>,
    },
    /// Open the input line. The text goes to [`Module::write`] with this id.
    Write {
        id: String,
        title: T,
        one_line: bool,
        /// Drop the text when [`Module::content`] changes. `false` if it is about the goal alone.
        pinned: bool,
        /// Enter on an empty line sends too.
        optional: bool,
    },
    /// Write the sentence of another goal. Nothing is made before it goes out.
    Compose,
    /// The input line about exactly this content, as a pinned [`Step::Write`], with `text` in it
    /// for the person to change. It does not go out as it is.
    Edit {
        id: String,
        title: T,
        text: String,
    },
    Tell(T),
    /// Put this text on the clipboard. It is shown too, for when that fails.
    Copy(String),
    /// The same for one entry of a menu: the lines of the page that show it, as [`Module::draw`]
    /// adds them. An entry that is out of view is shown instead.
    CopyEntry(String, (usize, usize)),
    /// Open the specification of this held card in the person's editor.
    EditCard(String),
    /// Open the screenshot with this id once the engine has checked its file.
    Picture(Box<ProofBundle>, String),
    /// Run the page's lookup again.
    Reload,
    /// Bring the selected row back into view instead of acting on it unseen.
    ShowRow,
    /// Show the rest of the selected row instead of letting in what was not read.
    ReadOn,
    /// Open a page that belongs to no goal. Esc returns to this one.
    Over(over::Page),
}

pub(super) type Lines = Vec<Line<'static>>;
/// The first line of the selected row, and the line after it.
pub(super) type Focus = Option<(usize, usize)>;

pub(super) struct Module {
    /// Whether this goal has a page, and why it waits for the person.
    /// `T::InProgress` means that it has one and does not wait.
    pub claims: fn(&View) -> Option<T>,
    /// Whether a key of this page can send something for this row of `todo.decide_now`. The home
    /// counts only such rows as decisions and shows the others as ones to look at.
    pub answers: fn(&View, &TodoItem) -> bool,
    /// Everything a request from this page depends on, `found` included. A change blocks keys
    /// until it has been read and closes an open input line, so leave out clocks and progress.
    /// Only a change of its [`NEWS`] leaves the input line open.
    pub content: fn(&View) -> Value,
    pub rows: fn(&View) -> usize,
    /// What a row is about, so that the selection stays on it when other rows come and go.
    pub row_name: fn(&View, usize) -> Option<String>,
    /// The lookup this page is drawn from. `found` is empty here.
    pub query: fn(&View) -> Option<Look>,
    pub stage: fn(&View) -> T,
    /// Add the page's lines.
    pub draw: fn(&View, &mut Lines) -> Focus,
    /// The key help below the page.
    pub keys: fn(&View) -> T,
    pub key: fn(&View, KeyCode) -> Step,
    /// The request for text typed after [`Step::Write`]: trimmed, not empty, secrets masked.
    /// Or why it cannot go out.
    pub write: fn(&View, &str, String) -> Result<Request, T>,
}

pub(super) fn module(phase: Phase) -> Option<&'static Module> {
    match phase {
        Phase::Running => Some(&running::PAGE),
        Phase::Briefing | Phase::Landed | Phase::Done | Phase::SeedOnly | Phase::Cancelled => {
            Some(&finish::PAGE)
        }
        _ => None,
    }
}
