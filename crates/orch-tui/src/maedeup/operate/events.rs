//! What happened, the newest last, behind `e`, and the cleaned log of an attempt that ended
//! (DESIGN.md §26.3, §26.11). Both are read-only, and nothing in them becomes an action.
use super::{
    Operate, T,
    draw::{Sheet, labelled},
    find::{Entry, label_len},
    over::{Move, Page, Side, reload},
    page::{Lines, Look, Step},
    peek::{line_entries, log_lines},
    summaries::ago,
};
use crate::{
    link::peek::decode_log,
    maedeup::{mapping::plain, theme::*},
};
use orch_contract::{EventPage, EventRow, Level, RawLogPage, TextOrigin, ids::Kind};
use ratatui::{crossterm::event::KeyCode, style::Color, text::Line};
use serde_json::json;
use std::time::{Duration, Instant};

const EVERY: Duration = Duration::from_secs(2);

/// The part of the event log on the page.
#[derive(Clone, Default, PartialEq)]
pub(super) struct Part {
    /// Only what is about this goal.
    pub goal: Option<String>,
    /// Where each older page ends, the shown one last. Empty: the newest page.
    pub before: Vec<i64>,
}

/// A page of the log of an attempt.
#[derive(Clone, PartialEq)]
pub(super) struct Ended {
    pub attempt: String,
    /// `None` until the engine says which page is the last one.
    pub page: Option<i64>,
}

pub(super) fn look(part: &Part) -> Look {
    let mut args = json!({});
    if let Some(goal) = &part.goal {
        args["goal_id"] = json!(goal);
    }
    if let Some(before) = part.before.last() {
        args["before"] = json!(before);
    }
    Look::Query("events", args)
}

fn read(v: &Side) -> Option<EventPage> {
    let page: EventPage = serde_json::from_value(v.json()?.clone()).ok()?;
    let sorted = page.rows.is_sorted_by(|a, b| a.n < b.n);
    (sorted && page.rows.len() <= EventPage::ROWS_MAX).then_some(page)
}

pub(super) fn rows(v: &Side) -> Vec<String> {
    let rows = read(v).map_or_else(Vec::new, |page| page.rows);
    rows.iter().map(|row| row.n.to_string()).collect()
}

/// The attempt that a row is about.
fn attempt(row: &EventRow) -> Option<&str> {
    let mut targets = row.targets.iter();
    let target = targets.find(|t| t.kind == Kind::Attempt)?;
    Some(&target.id)
}

/// The engine's name of an event in plain words, for the ones that a person looks for.
fn name(kind: &str) -> Option<T> {
    Some(match kind {
        "goal_added" => T::EventGoalAdded,
        "goal_state" => T::EventGoalState,
        "card_added" => T::EventCardAdded,
        "card_state" => T::EventCardState,
        "attempt_started" => T::EventAttemptStarted,
        "attempt_finished" => T::EventAttemptFinished,
        "check_failed" => T::EventCheckFailed,
        "verdict" => T::EventVerdict,
        "merged" => T::EventMerged,
        "merge_conflict" => T::EventMergeConflict,
        "held" => T::EventHeld,
        "unheld" => T::EventUnheld,
        "paused" => T::EventPaused,
        "resumed" => T::EventResumed,
        "stopped" => T::EventStopped,
        "offering_disabled" => T::EventRouteOff,
        "offering_enabled" => T::EventRouteOn,
        "offering_exhausted" => T::EventRouteSpent,
        "admission_blocked" => T::EventNoRoom,
        "shed" => T::EventShed,
        "card_cost" => T::EventCardCost,
        "policy_applied" => T::EventPolicy,
        "manager_started" => T::EventManager,
        _ => return None,
    })
}

fn color(level: Level) -> Color {
    match level {
        Level::High => RED,
        Level::Warn => GOLD,
        _ => TEXT,
    }
}

pub(super) fn sheet(v: &Side, part: &Part) -> Sheet {
    let l = v.l;
    let mut head = T::EventsTitle.text(l).to_owned();
    if let Some(goal) = &part.goal {
        head.push_str(&format!(" · {}", plain(goal)));
    }
    let (mut lines, mut focus) = (Lines::new(), None);
    let page = read(v);
    match &page {
        None => lines.push(v.pending(T::EventsFailed)),
        Some(page) if page.rows.is_empty() => {
            lines.push(Line::from(span(T::EventsNone.text(l), MUTED)));
        }
        Some(_) => {}
    }
    for (n, row) in page.iter().flat_map(|page| &page.rows).enumerate() {
        let picked = n == v.row;
        let kind = name(&row.kind).map_or_else(|| plain(&row.kind), |name| name.text(l).into());
        // The engine's own words are the rule here, so only others are marked.
        let text = match row.text.origin {
            TextOrigin::Engine => plain(&row.text.text),
            _ => labelled(l, &row.text),
        };
        let first = lines.len();
        lines.push(Line::from(vec![
            span(if picked { "▸ " } else { "  " }, WHITE),
            span(format!("{}  ", ago(l, v.at - row.at)), MUTED),
            span(format!("{kind}  "), color(row.level)),
            span(text, if picked { WHITE } else { TEXT }),
        ]));
        if picked {
            if let Some(attempt) = attempt(row) {
                let open = T::EventLog.fill(l, &[("attempt", &plain(attempt))]);
                lines.push(Line::from(span(format!("    Enter  {open}"), TEXT)));
            }
            focus = Some((first, lines.len()));
        }
    }
    let about = if part.before.is_empty() {
        T::EventsNewest
    } else {
        T::EventsOlder
    };
    Sheet {
        head,
        about: about.text(l).into(),
        note: None,
        keys: T::KeysEvents,
        lines,
        focus,
    }
}

/// What was recorded in each row: what happened, and its facts.
pub(super) fn entries(v: &Side) -> Option<Vec<Entry>> {
    let (page, mut line) = (read(v)?, 0);
    let entry = |(n, row): (usize, &EventRow)| {
        let label = match row.text.origin {
            TextOrigin::Engine => 0,
            origin => label_len(v.l, origin),
        };
        let own = Entry {
            id: row.n,
            line,
            parts: vec![(2, 0), (3, label)],
        };
        // The selected row names its Enter on a line of its own.
        line += 1 + usize::from(n == v.row && attempt(row).is_some());
        own
    };
    Some(page.rows.iter().enumerate().map(entry).collect())
}

/// Whether there are older rows than on this page, and newer ones.
pub(super) fn beyond(v: &Side, part: &Part) -> (bool, bool) {
    let older = read(v).is_some_and(|page| page.before.is_some());
    (older, !part.before.is_empty())
}

pub(super) fn key(v: &Side, part: &Part, code: KeyCode) -> Move {
    let page = read(v);
    let mut turned = part.clone();
    match code {
        KeyCode::Left => match page.and_then(|page| page.before) {
            Some(before) => turned.before.push(before),
            None => return Move::Step(Step::Nothing),
        },
        KeyCode::Right if turned.before.pop().is_some() => {}
        KeyCode::Enter if !v.row_shown => return Move::Step(Step::ShowRow),
        KeyCode::Enter => {
            let row = page.and_then(|page| page.rows.into_iter().nth(v.row));
            return match row.as_ref().and_then(attempt) {
                Some(attempt) => Move::Open(log_of(attempt)),
                None => Move::Step(Step::Nothing),
            };
        }
        _ => return reload(v, code),
    }
    Move::Turn(Page::Events(turned))
}

/// The log of this attempt, whether or not a card still has it.
pub(super) fn log_of(attempt: &str) -> Page {
    Page::Ended(Ended {
        attempt: attempt.into(),
        page: None,
    })
}

pub(super) fn log_look(ended: &Ended) -> Look {
    let page = ended.page.unwrap_or(0);
    Look::Query(
        "raw_log",
        json!({"attempt_id": ended.attempt, "page": page}),
    )
}

fn log(v: &Side, ended: &Ended) -> Option<RawLogPage> {
    decode_log(v.json()?.clone(), &ended.attempt, ended.page.unwrap_or(0))
}

pub(super) fn log_sheet(v: &Side, ended: &Ended) -> Sheet {
    let l = v.l;
    let log = log(v, ended);
    let mut lines = Lines::new();
    let mut head = plain(&ended.attempt);
    match &log {
        Some(log) => {
            let [page, pages] = [log.page + 1, log.pages].map(|n| n.to_string());
            let values = [("attempt", &*head), ("page", &page), ("pages", &pages)];
            head = T::LogTitle.fill(l, &values);
            log_lines(log, &mut lines);
        }
        None => lines.push(v.pending(T::EventLogGone)),
    }
    // Every line comes from the worker, so its mark stands once above them (§27.2).
    let source = crate::i18n::source_label(l, TextOrigin::Worker);
    Sheet {
        head,
        about: format!("[{source}]"),
        note: None,
        keys: T::KeysLog,
        lines,
        focus: None,
    }
}

pub(super) fn ended_entries(v: &Side, ended: &Ended) -> Option<Vec<Entry>> {
    log(v, ended).map(|log| line_entries(&log))
}

pub(super) fn ended_beyond(v: &Side, ended: &Ended) -> (bool, bool) {
    log(v, ended).map_or((false, false), |log| {
        (log.page > 0, log.page + 1 < log.pages)
    })
}

pub(super) fn log_key(v: &Side, ended: &Ended, code: KeyCode) -> Move {
    let by = match code {
        KeyCode::Left => -1,
        KeyCode::Right => 1,
        _ => return reload(v, code),
    };
    match log(v, ended).map(|log| (log.page + by, log.pages)) {
        Some((page, pages)) if (0..pages).contains(&page) => Move::Turn(Page::Ended(Ended {
            page: Some(page),
            ..ended.clone()
        })),
        _ => Move::Step(Step::Nothing),
    }
}

impl Operate {
    /// Whether the page shows the newest events with the last one selected, or none yet. A row
    /// that was found, or a text that waits for Ctrl+C, stays as it is.
    pub(super) fn at_last_event(&self) -> bool {
        if self.at_found_row() || self.page_selected() {
            return false;
        }
        let newest = |page: &Page| matches!(page, Page::Events(part) if part.before.is_empty());
        self.over.last().is_some_and(|over| newest(&over.page))
            && (self.over_rows()).is_some_and(|rows| self.row >= rows.len().saturating_sub(1))
    }

    /// Go to the newest event.
    pub(super) fn last_event(&mut self, now: Instant) {
        if let Some(Page::Events(part)) = self.over.last().map(|over| &over.page) {
            let goal = part.goal.clone();
            let before = Vec::new();
            self.turn_over(Page::Events(Part { goal, before }), now);
        }
    }

    /// The log of events grows while its newest page is open, and a log opens at its end.
    pub(super) fn follow_events(&mut self, now: Instant) {
        let Some(s) = self.snapshot() else { return };
        match self.over.last().map(|over| &over.page) {
            Some(Page::Events(part)) if part.before.is_empty() => {
                let due = now >= self.events_due;
                if let Some(fetch) = self.fetch.as_mut().filter(|f| due && f.reply.is_none()) {
                    fetch.again = true;
                    self.events_due = now + EVERY;
                }
            }
            Some(Page::Ended(ended)) if ended.page.is_none() => {
                let Some(log) = log(&self.side(s), ended) else {
                    return;
                };
                if let Some(Page::Ended(ended)) = self.over.last_mut().map(|over| &mut over.page) {
                    ended.page = Some(log.pages - 1);
                }
                self.repaint(now);
            }
            _ => {}
        }
    }
}
