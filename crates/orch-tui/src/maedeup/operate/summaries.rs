//! `b`: what the engine wrote about a time without the person, the newest first (DESIGN.md
//! §26.6). The engine writes it from its records, without a model.
use super::{
    Link, Operate, T,
    draw::{Sheet, labelled},
    finish::{artifact, heading, results},
    over::{Move, Page, Side},
    page::{Found, Lines, Look, Step},
};
use crate::{
    link::{ForegroundFrame, briefing, history},
    maedeup::{
        mapping::{decide_order, duration, notice, plain},
        theme::*,
    },
};
use orch_contract::{
    ActionKind, ActionParams as P, ActionRequest, Briefing, BriefingScope, Expect, Locale,
    Snapshot, TargetRef, TodoItem, TodoKind, ids::Kind,
};
use ratatui::{crossterm::event::KeyCode, text::Line};
use serde_json::{Value, json};
use std::time::Instant;

/// How many of them the list asks for.
const LIST: usize = 20;

pub(super) fn look(page: &Page) -> Option<Look> {
    Some(match page {
        Page::Summaries => Look::Query("briefings", json!({ "limit": LIST })),
        Page::Summary(id) => Look::Query("briefing", json!({ "briefing_id": id })),
    })
}

fn list(v: &Side) -> Option<Vec<Briefing>> {
    history::decode_briefings(v.json()?, LIST)
}

pub(super) fn rows(page: &Page, v: &Side) -> Vec<String> {
    match page {
        Page::Summaries => list(v).unwrap_or_default(),
        Page::Summary(_) => Vec::new(),
    }
    .into_iter()
    .map(|b| b.briefing_id)
    .collect()
}

pub(super) fn content(v: &Side) -> Value {
    json!({ "found": v.json(), "failed": v.failed })
}

/// The unread row of a summary, and whether anything marks the summary as unread.
fn unread<'a>(s: &'a Snapshot, id: &str) -> (Option<&'a TodoItem>, bool) {
    let mut rows = s.todo.fyi.iter().chain(&s.todo.decide_now);
    let row = rows.find(|i| {
        i.kind == TodoKind::BriefingUnread && i.target.as_ref().is_some_and(|t| t.id == id)
    });
    let banner = s.banners.iter().any(|b| {
        let own = b.banner_id.split_once(':').is_some_and(|(_, of)| of == id);
        own && b.expires_at.is_none_or(|at| at > s.at)
    });
    (row, row.is_some() || banner)
}

fn name(l: Locale, b: &Briefing) -> String {
    let goal = b.goal_id.as_deref().map(plain).unwrap_or_default();
    match b.scope {
        BriefingScope::Away => T::SummaryAway.text(l).into(),
        BriefingScope::Morning => T::SummaryMorning.text(l).into(),
        BriefingScope::GoalDone => T::SummaryDone.fill(l, &[("goal", &goal)]),
        _ => T::SummaryOther.text(l).into(),
    }
}

fn ago(l: Locale, seconds: f64) -> String {
    T::TimeAgo.fill(l, &[("time", &duration(l, seconds))])
}

fn unavailable(v: &Side) -> Line<'static> {
    // An answer that this version cannot read is no answer either.
    let (text, color) = if v.failed && !v.writable {
        (T::NoRights, RED)
    } else if v.failed || v.found.is_some() {
        (T::SummariesFailed, RED)
    } else {
        (T::Loading, GOLD)
    };
    Line::from(span(text.text(v.l), color))
}

pub(super) fn list_sheet(v: &Side) -> Sheet {
    let l = v.l;
    let (mut lines, mut focus) = (Lines::new(), None);
    match list(v) {
        None => lines.push(unavailable(v)),
        Some(all) if all.is_empty() => {
            lines.push(Line::from(span(T::SummariesNone.text(l), MUTED)));
        }
        Some(all) => {
            for (i, b) in all.iter().enumerate() {
                let picked = i == v.row;
                if picked {
                    focus = Some((i, i + 1));
                }
                let stats = &b.stats;
                let mut text = format!(
                    "{} {} · {} · {} {}/{} · {} {} · {} {}",
                    if picked { "▸" } else { " " },
                    name(l, b),
                    ago(l, v.s.at - b.period_to),
                    T::CardsDone.text(l),
                    stats.cards_done,
                    stats.cards_total,
                    T::Merges.text(l),
                    stats.merges,
                    T::SummaryHolds.text(l),
                    stats.holds_new,
                );
                let new = unread(v.s, &b.briefing_id).1;
                if new {
                    text.push_str(&format!(" · {}", T::SummaryUnread.text(l)));
                }
                let color = match (picked, new) {
                    (true, _) => WHITE,
                    (_, true) => GOLD,
                    _ => TEXT,
                };
                lines.push(Line::from(span(text, color)));
            }
        }
    }
    Sheet {
        head: T::Summaries.text(l).into(),
        about: String::new(),
        note: None,
        keys: T::KeysSummaries,
        lines,
        focus,
    }
}

pub(super) fn sheet(v: &Side, id: &str) -> Sheet {
    let l = v.l;
    let mut lines = Lines::new();
    let (mut head, mut about) = (T::Summaries.text(l).to_owned(), String::new());
    if let Some(b) = v.json().and_then(|reply| briefing::decode(reply, id)) {
        head = name(l, &b);
        about = T::SummaryPeriod.fill(
            l,
            &[
                ("time", &duration(l, b.period_to - b.period_from)),
                ("ago", &ago(l, v.s.at - b.period_to)),
            ],
        );
        body(v, &b, &mut lines);
    } else {
        lines.push(unavailable(v));
    }
    Sheet {
        head,
        about,
        note: None,
        keys: T::KeysSummary,
        lines,
        focus: None,
    }
}

fn body(v: &Side, b: &Briefing, out: &mut Lines) {
    let l = v.l;
    if let Some(first) = decide_order(v.s).first() {
        let title = notice(l, &first.title);
        let text = format!("1  {} · {title}", T::SummaryUrgent.text(l));
        out.push(Line::from(span(text, WHITE)));
    }
    results(l, b, out);
    if let Some(proof) = &b.proof {
        heading(l, T::Proofs, out);
        for a in &proof.artifacts {
            artifact(l, a, false, out);
        }
        for transition in &proof.unexercised_transitions {
            let text = format!("  {}: {}", T::Unexercised.text(l), plain(transition));
            out.push(Line::from(span(text, GOLD)));
        }
    }
    if !b.one_way.is_empty() {
        heading(l, T::OneWayChanges, out);
        for flag in &b.one_way {
            let why = format!("  {}", notice(l, &flag.why));
            out.push(Line::from(span(why, GOLD)));
            let undo = format!("    {}", notice(l, &flag.undo));
            out.push(Line::from(span(undo, TEXT)));
            if let Some(note) = &flag.judge_note {
                let note = format!("    {}", labelled(l, note));
                out.push(Line::from(span(note, TEXT)));
            }
        }
    }
    if !b.lessons.is_empty() {
        heading(l, T::Lessons, out);
        for lesson in &b.lessons {
            let text = format!("  {} · {}", notice(l, &lesson.summary), lesson.occurrences);
            out.push(Line::from(span(text, TEXT)));
        }
    }
}

pub(super) fn key(page: &Page, v: &Side, code: KeyCode) -> Move {
    match (page, code) {
        (_, KeyCode::Char('r')) if v.failed || v.found.is_some() => Move::Step(Step::Reload),
        (Page::Summaries, KeyCode::Enter) => match rows(page, v).get(v.row) {
            Some(id) => Move::Open(Page::Summary(id.clone())),
            None => Move::Step(Step::Nothing),
        },
        (Page::Summary(_), KeyCode::Char('1')) => Move::Urgent,
        _ => Move::Step(Step::Nothing),
    }
}

impl Operate {
    /// Tell the engine that the open summary was read, once it has been on the screen. Nothing
    /// is said about the answer: the banner and the unread mark go when the engine agrees.
    pub(super) fn mark_read(&mut self, now: Instant) {
        let Some(Page::Summary(id)) = self.over.last().map(|o| &o.page) else {
            return;
        };
        if self.marked.as_ref() == Some(id) || !self.painted.get() || !self.read(now) || self.busy()
        {
            return;
        }
        let shown = self.fetch.as_ref().is_some_and(|f| {
            matches!(&f.answer, Some(Ok(Found::Json(reply)))
                if briefing::decode(reply, id).is_some())
        });
        let (Some(frame), Link::Live(watch)) = (&self.frame, &self.link) else {
            return;
        };
        if !shown || !ForegroundFrame::writable(frame) {
            return;
        }
        let (row, new) = unread(&frame.snapshot, id);
        let Ok(target) = TargetRef::new(Kind::Briefing, id) else {
            return;
        };
        if !new {
            return;
        }
        let offers = |i: &&TodoItem| {
            let mut specs = i.actions.iter();
            specs.any(|a| a.action == Some(ActionKind::BriefingMarkRead))
        };
        let row = row.filter(offers);
        let request = ActionRequest::new(
            super::request_id(),
            P::BriefingMarkRead {
                briefing_id: id.clone(),
            },
            row.map(|i| i.item_id.clone()),
            Some(target),
            Expect {
                snapshot_seq: None,
                item_version: row.map(|i| i.version),
                blueprint: None,
                merge_id: None,
            },
        );
        // Refused because a newer frame is there: the next turn asks again.
        if watch.act_from_frame(frame, request).is_ok() {
            self.marked = Some(id.clone());
        }
    }
}
