//! Live Peek: what an attempt did, the newest last, and its cleaned log behind `r` (DESIGN.md
//! §26.3). Both are read-only, and nothing in them becomes an action.
use super::{
    Link, Operate, T,
    draw::{Sheet, labelled},
    find::{Entry, label_len},
    over::{Move, Page, Side},
    page::{Lines, Look, Step},
};
use crate::{
    link::{ForegroundWatch, LinkError, LivePeek},
    maedeup::{
        facts::window,
        mapping::{duration, model_name, plain},
        theme::*,
    },
};
use orch_contract::{
    AttemptMode, Blueprint, CardRow, Locale, ModelConfidence, ModelInfo, PeekEntry, PeekView,
    RawLogPage, Snapshot,
};
use ratatui::{crossterm::event::KeyCode, text::Line};
use serde_json::json;
use std::{
    sync::mpsc::{Receiver, TryRecvError},
    time::{Duration, Instant},
};

const EVERY: Duration = Duration::from_secs(1);
/// As many entries as one reading of the engine keeps.
const KEEP: usize = 200;

type Reply<T> = Receiver<Result<T, LinkError>>;

/// The attempt that is watched. It goes on while its log lies over it.
pub(super) struct Watched {
    card: String,
    attempt: String,
    live: Option<LivePeek>,
    reply: Option<Reply<LivePeek>>,
    /// When the next reading is due.
    due: Instant,
    /// The entries on the page. While the person reads further up none of them is dropped, so
    /// the page stands still.
    entries: Vec<PeekEntry>,
    /// The last entry that was there when the person left the bottom.
    seen: i64,
    failed: bool,
    ended: bool,
    log: Option<Log>,
}

struct Log {
    page: i64,
    /// The person wants the newest page, whichever that is by now.
    newest: bool,
    reply: Option<Reply<RawLogPage>>,
    shown: Option<RawLogPage>,
    /// The lines that were there when the person left the bottom.
    seen: usize,
    /// The page can have grown since.
    stale: bool,
    failed: bool,
}

/// `None` while the answer is on its way.
fn take<T>(reply: &Reply<T>) -> Option<Result<T, LinkError>> {
    match reply.try_recv() {
        Ok(answer) => Some(answer),
        Err(TryRecvError::Empty) => None,
        Err(TryRecvError::Disconnected) => Some(Err(LinkError::Offline)),
    }
}

/// The page of a card's attempt, if it has one.
pub(super) fn page_of(card: &CardRow) -> Option<Page> {
    let attempt = card.attempt_id.clone()?;
    Some(Page::Peek(card.card_id.clone(), attempt))
}

fn card<'a>(s: &'a Snapshot, attempt: &str) -> Option<&'a CardRow> {
    let mut cards = s.cards.iter();
    cards.find(|c| [&c.attempt_id, &c.arena_peer].contains(&&Some(attempt.to_owned())))
}

impl Watched {
    pub fn new(card: String, attempt: String, now: Instant) -> Self {
        Self {
            card,
            attempt,
            live: None,
            reply: None,
            due: now,
            entries: Vec::new(),
            seen: -1,
            failed: false,
            ended: false,
            log: None,
        }
    }

    fn view(&self) -> Option<&PeekView> {
        self.live.as_ref().map(LivePeek::view)
    }

    /// The pages of the log. The page that was read knows them too when no reading is there.
    fn log_pages(&self) -> i64 {
        let pages = self.view().map_or(0, |view| view.raw_pages);
        let shown = self.log.as_ref().and_then(|log| log.shown.as_ref());
        shown.map_or(pages, |page| page.pages.max(pages))
    }

    fn turn(&mut self, watch: &ForegroundWatch, s: &Snapshot, follow: bool, now: Instant) {
        match self.reply.as_ref().and_then(take) {
            None => {}
            Some(Ok(live)) => {
                self.reply = None;
                self.failed = false;
                let last = self.entries.last().map_or(-1, |e| e.index);
                let new = live.view().entries.iter().filter(|e| e.index > last);
                self.entries.extend(new.cloned());
                self.live = Some(live);
                self.read_on(follow);
            }
            Some(Err(error)) => {
                self.reply = None;
                // Start again if the card still has this attempt. The entries stay.
                self.live = None;
                // The connection it was opened on is gone, which the screen says elsewhere.
                self.failed = !matches!(error, LinkError::Offline | LinkError::InvalidAction);
            }
        }
        if follow && self.log.is_none() {
            let extra = self.entries.len().saturating_sub(KEEP);
            self.entries.drain(..extra);
            self.seen = self.entries.last().map_or(-1, |e| e.index);
        }
        self.ended = card(s, &self.attempt).is_none();
        if self.reply.is_none() && now >= self.due && !self.ended {
            self.due = now + EVERY;
            self.reply = match &self.live {
                Some(live) => watch.poll_peek(live, now),
                None => watch.peek(&self.card, &self.attempt, now),
            }
            .ok();
        }
        if let (Some(log), Some(live)) = (&mut self.log, &self.live) {
            log.turn(watch, live, follow);
        }
    }

    /// The last page of the log grows, and more pages follow it.
    fn read_on(&mut self, follow: bool) {
        let pages = self.view().map_or(0, |v| v.raw_pages);
        if let Some(log) = &mut self.log
            && log.newest
            && log.shown.as_ref().is_none_or(|p| p.page + 1 == p.pages)
        {
            if follow {
                log.page = (pages - 1).max(0);
            }
            log.stale = true;
        }
        // The page says that it is read again after a failure, and an older one does not grow.
        if let Some(log) = self.log.as_mut().filter(|log| log.failed) {
            log.stale = true;
        }
    }

    fn open_log(&mut self) {
        self.log = Some(Log {
            page: self.view().map_or(0, |v| (v.raw_pages - 1).max(0)),
            newest: true,
            reply: None,
            shown: None,
            seen: 0,
            stale: true,
            failed: false,
        });
    }

    /// How much came in below while the person read further up.
    fn fresh(&self) -> usize {
        match &self.log {
            Some(log) => log.lines().len().saturating_sub(log.seen),
            None => self.entries.iter().filter(|e| e.index > self.seen).count(),
        }
    }
}

impl Log {
    fn lines(&self) -> &[orch_contract::DisplayText] {
        self.shown.as_ref().map_or(&[], |p| &p.lines)
    }

    fn turn(&mut self, watch: &ForegroundWatch, live: &LivePeek, follow: bool) {
        if let Some(answer) = self.reply.as_ref().and_then(take) {
            self.reply = None;
            self.failed = answer.is_err();
            if let Ok(page) = answer {
                let other = self.shown.as_ref().is_none_or(|old| old.page != page.page);
                self.shown = Some(page);
                if other {
                    self.seen = self.lines().len();
                }
            }
        }
        if follow {
            self.seen = self.lines().len();
        }
        let wrong = self.shown.as_ref().is_some_and(|p| p.page != self.page);
        if self.reply.is_none() && (self.stale || (wrong && !self.failed)) {
            self.stale = false;
            self.reply = watch.raw_log(live, self.page).ok();
        }
    }
}

/// The name of a model, and how sure it is that this one answers (§26.12).
pub(super) fn model(l: Locale, m: &ModelInfo) -> String {
    let mut cli = plain(&m.harness);
    if let Some(version) = &m.cli_version {
        cli.push_str(&format!(" {}", plain(version)));
    }
    let sure = match m.confidence {
        _ if m.mismatch => T::ModelMismatch,
        ModelConfidence::Requested => T::ModelRequested,
        ModelConfidence::CliReported => T::ModelReported,
        ModelConfidence::ServedConfirmed => T::ModelServed,
        _ => T::ModelUnsure,
    };
    let mut text = cli;
    if let Some(name) = model_name(m) {
        text.push_str(&format!(" · {name}"));
    }
    text.push_str(&format!(" ({})", sure.text(l)));
    if let Some(effort) = &m.effort {
        let effort = T::PeekEffort.fill(l, &[("level", &plain(effort))]);
        text.push_str(&format!(" · {effort}"));
    }
    text
}

fn age(l: Locale, seconds: f64) -> String {
    let seconds = seconds.max(0.0);
    if seconds < 60.0 {
        return T::TimeSeconds.fill(l, &[("s", &format!("{seconds:.0}"))]);
    }
    duration(l, seconds)
}

fn entry(l: Locale, now: f64, e: &PeekEntry) -> Line<'static> {
    let label = match (e.kind.as_str(), &e.name) {
        ("tool_use", Some(name)) => plain(name),
        ("tool_use", None) => T::PeekTool.text(l).into(),
        ("text", _) => T::PeekText.text(l).into(),
        ("tool_result", _) => T::PeekResult.text(l).into(),
        ("error", _) => T::PeekError.text(l).into(),
        ("api_retry", _) => T::PeekRetry.text(l).into(),
        ("rate_limit", Some(name)) => format!("{} {}", T::PeekLimit.text(l), window(l, name)),
        ("rate_limit", None) => T::PeekLimit.text(l).into(),
        ("compaction", _) => T::DoCompact.text(l).into(),
        (kind, _) => plain(kind),
    };
    let when = T::TimeAgo.fill(l, &[("time", &age(l, now - e.at))]);
    let (mark, color) = if e.is_error {
        ("✗", RED)
    } else {
        (" ", TEXT)
    };
    Line::from(vec![
        span(format!("{mark} "), RED),
        span(format!("{label} "), if e.is_error { RED } else { WHITE }),
        span(labelled(l, &e.summary), color),
        span(format!("  {when}"), MUTED),
    ])
}

/// The question that the two options of an arena card settle. It is in the blueprint.
pub(super) fn look(s: &Snapshot, attempt: &str) -> Option<Look> {
    let card = card(s, attempt).filter(|c| c.attempt_mode == Some(AttemptMode::Arena))?;
    let args = json!({ "goal_id": card.goal_id });
    Some(Look::Query("blueprint", args))
}

fn question(v: &Side, card: &CardRow) -> Option<String> {
    let blueprint: Blueprint = serde_json::from_value(v.json()?.clone()).ok()?;
    let arena = blueprint
        .arena
        .filter(|_| blueprint.goal_id == card.goal_id)?;
    let text = labelled(v.l, &arena.question);
    Some(format!("{}: {text}", T::PeekQuestion.text(v.l)))
}

pub(super) fn sheet(v: &Side, attempt: &str) -> Option<Sheet> {
    let (l, watched) = (v.l, v.peek?);
    let values = [
        ("card", &*plain(&watched.card)),
        ("attempt", &plain(attempt)),
    ];
    let mut head = T::PeekTitle.fill(l, &values);
    let row = card(v.s, attempt);
    let mut keys = T::KeysPeek;
    let mut note = row.map(|c| (labelled(l, &c.title), TEXT));
    match row.map(|c| (c, c.attempt_mode)) {
        Some((_, Some(AttemptMode::PremiseReview))) => {
            head.push_str(&format!(" · {}", T::PeekPremise.text(l)));
        }
        Some((c, Some(AttemptMode::Arena))) => {
            // The card's own attempt is option A (§27.3).
            let first = c.attempt_id.as_deref() == Some(attempt);
            let option = [("option", if first { "A" } else { "B" })];
            head.push_str(&format!(" · {}", T::PeekArena.fill(l, &option)));
            if c.arena_peer.is_some() {
                keys = T::KeysPeekArena;
            }
            note = question(v, c).map(|q| (q, GOLD)).or(note);
        }
        _ => {}
    }
    let info = watched.view().and_then(|view| view.model.as_ref());
    let info = info.or(row.and_then(|c| c.model.as_ref()));
    let mut lines = Lines::new();
    lines.extend(watched.entries.iter().map(|e| entry(l, v.at, e)));
    // An attempt that ended is not read again, also when its last reading failed.
    if watched.ended {
        lines.push(Line::from(span(T::PeekEnded.text(l), GOLD)));
    } else if watched.failed {
        lines.push(Line::from(span(T::PeekFailed.text(l), RED)));
    } else if watched.live.is_none() && lines.is_empty() {
        lines.push(Line::from(span(T::Loading.text(l), GOLD)));
    } else if lines.is_empty() {
        lines.push(Line::from(span(T::PeekEmpty.text(l), MUTED)));
    }
    Some(Sheet {
        head,
        about: info.map_or(T::ModelUnsure.text(l).into(), |m| model(l, m)),
        note,
        keys,
        lines,
        focus: None,
    })
}

/// What was recorded of each step: its name and its summary.
pub(super) fn entries(v: &Side) -> Option<Vec<Entry>> {
    let watched = v.peek?;
    let entry = |(line, e): (usize, &PeekEntry)| Entry {
        id: e.index,
        line,
        parts: vec![(1, 0), (2, label_len(v.l, e.summary.origin))],
    };
    let read = watched.live.is_some() || !watched.entries.is_empty();
    read.then(|| watched.entries.iter().enumerate().map(entry).collect())
}

/// Whether the attempt did more before the first step that is here.
pub(super) fn cut(v: &Side) -> bool {
    let first = v.peek.and_then(|watched| watched.entries.first());
    first.is_some_and(|e| e.index > 0)
}

/// The lines of a page of a log, each named by the page too.
pub(super) fn line_entries(page: &RawLogPage) -> Vec<Entry> {
    let first = page.page.saturating_mul(1 << 20);
    let ids = (first..).take(page.lines.len()).enumerate();
    ids.map(|(line, id)| Entry {
        id,
        line,
        parts: vec![(0, 0)],
    })
    .collect()
}

pub(super) fn log_entries(v: &Side) -> Option<Vec<Entry>> {
    let log = v.peek?.log.as_ref()?;
    let shown = log.shown.as_ref().filter(|p| p.page == log.page)?;
    Some(line_entries(shown))
}

/// Whether the log has older pages than this one, and newer ones.
pub(super) fn log_beyond(v: &Side) -> (bool, bool) {
    let Some(watched) = v.peek else {
        return (false, false);
    };
    watched.log.as_ref().map_or((false, false), |log| {
        (log.page > 0, log.page + 1 < watched.log_pages())
    })
}

pub(super) fn log_lines(page: &RawLogPage, out: &mut Lines) {
    for text in &page.lines {
        let more = if text.truncated { "…" } else { "" };
        let text = plain(&text.text.replace('\t', "    "));
        out.push(Line::from(span(format!("{text}{more}"), TEXT)));
    }
}

pub(super) fn log_sheet(v: &Side) -> Option<Sheet> {
    let (l, watched) = (v.l, v.peek?);
    let log = watched.log.as_ref()?;
    let pages = watched.log_pages();
    let head = T::LogTitle.fill(
        l,
        &[
            ("attempt", &plain(&watched.attempt)),
            ("page", &(log.page + 1).min(pages).to_string()),
            ("pages", &pages.to_string()),
        ],
    );
    let mut lines = Lines::new();
    let shown = log.shown.as_ref().filter(|p| p.page == log.page);
    if let Some(page) = shown {
        log_lines(page, &mut lines);
    }
    if watched.ended && (log.failed || shown.is_none()) {
        // The link refuses the log of an attempt that no card has, so no later reading helps.
        lines.push(Line::from(span(T::PeekEnded.text(l), GOLD)));
    } else if log.failed {
        lines.push(Line::from(span(T::LogFailed.text(l), RED)));
    } else if pages == 0 {
        lines.push(Line::from(span(T::LogNone.text(l), MUTED)));
    } else if shown.is_none() {
        lines.push(Line::from(span(T::Loading.text(l), GOLD)));
    }
    // Every line comes from the worker, so its mark stands once above them (§27.2).
    let source = crate::i18n::source_label(l, orch_contract::TextOrigin::Worker);
    Some(Sheet {
        head,
        about: format!("[{source}]"),
        note: None,
        keys: T::KeysLog,
        lines,
        focus: None,
    })
}

pub(super) fn key(v: &Side, attempt: &str, code: KeyCode) -> Move {
    let peer = card(v.s, attempt).and_then(|c| {
        let own = c.attempt_id.as_deref() == Some(attempt);
        let other = if own { &c.arena_peer } else { &c.attempt_id };
        Some(Page::Peek(c.card_id.clone(), other.clone()?))
    });
    match (code, peer) {
        (KeyCode::Char('r'), _) => Move::Open(Page::Log),
        (KeyCode::Tab, Some(page)) => Move::Turn(page),
        _ => Move::Step(Step::Nothing),
    }
}

pub(super) fn log_key(code: KeyCode) -> Move {
    match code {
        KeyCode::Left => Move::LogPage(-1),
        KeyCode::Right => Move::LogPage(1),
        _ => Move::Step(Step::Nothing),
    }
}

impl Operate {
    /// Whether the page follows its newest line (§26.3).
    pub(super) fn follows(&self) -> bool {
        let page = self.over.last().map(|o| &o.page);
        matches!(page, Some(Page::Peek(..) | Page::Log | Page::Ended(_)))
    }

    pub(super) fn fresh(&self) -> usize {
        self.peek.as_ref().map_or(0, Watched::fresh)
    }

    /// Take in what the attempt did since, once a second.
    pub(super) fn watch_attempt(&mut self, now: Instant) {
        if self.frame.is_none() {
            // Nothing from a lost connection stays on the page.
            self.drop_page_selection();
            if let Some(finder) = self.over.last().and_then(|over| over.find.as_ref()) {
                finder.come_back();
            }
        }
        // The steps stand still while the person takes them for Ctrl+C.
        let follow = self.follow.get() && !self.page_selected();
        if let (Some(watched), Link::Live(watch), Some(frame)) =
            (&mut self.peek, &self.link, &self.frame)
        {
            watched.turn(watch, &frame.snapshot, follow, now);
        }
    }

    pub(super) fn start_watching(&mut self, now: Instant) {
        match self.over.last().map(|o| &o.page) {
            Some(Page::Peek(card, attempt)) => {
                self.peek = Some(Watched::new(card.clone(), attempt.clone(), now));
            }
            Some(Page::Log) => {
                if let Some(watched) = &mut self.peek {
                    watched.open_log();
                }
            }
            Some(Page::Ended(_)) => {}
            _ => return,
        }
        self.follow.set(true);
    }

    pub(super) fn stop_watching(&mut self, page: &Page) {
        match page {
            Page::Peek(..) => self.peek = None,
            Page::Log => {
                if let Some(watched) = &mut self.peek {
                    watched.log = None;
                }
            }
            _ => {}
        }
    }

    pub(super) fn turn_log(&mut self, by: i64) {
        let Some(watched) = &mut self.peek else {
            return;
        };
        let pages = watched.log_pages();
        if let Some(log) = &mut watched.log {
            let page = (log.page + by).clamp(0, (pages - 1).max(0));
            if page != log.page {
                log.page = page;
                log.newest = page + 1 >= pages;
                log.failed = false;
                self.follow.set(true);
                self.drop_page_selection();
                if let Some(finder) = self.over.last_mut().and_then(|o| o.find.as_mut()) {
                    finder.forget();
                }
            }
        }
    }
}
