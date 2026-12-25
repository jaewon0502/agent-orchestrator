//! The stop menu behind `s`: everything, or one card, model route or vendor (DESIGN.md §11.2,
//! §26.11). What a target is called comes from typed fields alone.
use super::{
    P, T,
    draw::{Sheet, labelled},
    over::{Move, Side},
    page::{Lines, Request, Step},
};
use crate::maedeup::{
    mapping::{plain, route, vendor},
    theme::*,
};
use orch_contract::{CardState, Locale, Snapshot, TargetRef, ids::Kind};
use ratatui::{crossterm::event::KeyCode, text::Line};
use std::collections::BTreeSet;

struct Target {
    scope: &'static str,
    /// Empty for everything.
    id: String,
    text: String,
}

/// The row of a card, as [`rows`] names it.
pub(super) fn card_row(id: &str) -> String {
    format!("card:{id}")
}

/// What can still be stopped. A stop that is on has a row of its own that lifts it.
fn targets(s: &Snapshot, l: Locale) -> Vec<Target> {
    let stopped = |scope: &str, id: &str| {
        let mut stops = s.engine.stops.iter();
        stops.any(|stop| stop.scope == scope && stop.targets.iter().any(|t| t == id))
    };
    let mut all = Vec::new();
    if !s.engine.stops.iter().any(|stop| stop.scope == "all") {
        all.push(Target {
            scope: "all",
            id: String::new(),
            text: T::StopEverything.text(l).into(),
        });
    }
    // The cards with a worker first: these are the ones that run wild.
    let mut cards: Vec<_> = s
        .cards
        .iter()
        .filter(|c| {
            !matches!(
                c.state,
                CardState::Merged | CardState::Pinned | CardState::Cancelled
            )
        })
        .collect();
    cards.sort_by_key(|c| c.attempt_id.is_none());
    let models = s.cards.iter().filter_map(|c| c.model.as_ref());
    let vendors: BTreeSet<&str> = models
        .map(|m| m.vendor.as_str())
        .chain(s.limits.iter().map(|r| r.vendor.as_str()))
        .collect();
    let routes: BTreeSet<&str> = s.cards.iter().filter_map(|c| c.route.as_deref()).collect();
    let groups = [
        ("offering", T::StopRoute, routes),
        ("vendor", T::StopVendor, vendors),
    ];
    all.extend(cards.into_iter().map(|c| Target {
        scope: "card",
        id: c.card_id.clone(),
        text: T::StopCard.fill(
            l,
            &[
                ("card", &plain(&c.card_id)),
                ("title", &labelled(l, &c.title)),
            ],
        ),
    }));
    let among: Vec<_> = groups[0].2.iter().copied().collect();
    for (scope, text, ids) in groups {
        all.extend(ids.into_iter().map(|id| Target {
            scope,
            id: id.into(),
            text: match scope {
                "vendor" => text.fill(l, &[("name", &vendor(l, id))]),
                _ => text.fill(l, &[("name", &route(l, id, &among))]),
            },
        }));
    }
    all.retain(|t| t.scope == "all" || !stopped(t.scope, &t.id));
    all
}

pub(super) fn rows(v: &Side) -> Vec<String> {
    let all = targets(v.s, v.l).into_iter();
    all.map(|t| format!("{}:{}", t.scope, t.id)).collect()
}

pub(super) fn sheet(v: &Side) -> Sheet {
    let l = v.l;
    let mut lines = Lines::new();
    let mut focus = None;
    for (n, target) in targets(v.s, l).into_iter().enumerate() {
        let picked = n == v.row;
        let mark = if picked { "▸" } else { " " };
        let color = match (target.scope, picked) {
            ("all", _) => RED,
            (_, true) => WHITE,
            _ => TEXT,
        };
        if picked {
            focus = Some((lines.len(), lines.len() + 1));
        }
        lines.push(Line::from(span(format!("{mark} {}", target.text), color)));
    }
    Sheet {
        head: T::StopMenu.text(l).into(),
        about: T::StopMenuWhat.text(l).into(),
        note: None,
        keys: T::KeysStop,
        lines,
        focus,
    }
}

pub(super) fn key(v: &Side, code: KeyCode) -> Move {
    let target = targets(v.s, v.l).into_iter().nth(v.row);
    let (KeyCode::Enter, Some(target)) = (code, target) else {
        return Move::Step(Step::Nothing);
    };
    if target.scope == "all" {
        return Move::StopAll;
    }
    if !v.row_shown {
        return Move::Step(Step::ShowRow);
    }
    let card = (target.scope == "card").then(|| TargetRef::new(Kind::Card, &target.id).ok());
    Move::Step(Step::Send(Box::new(Request {
        target: card.flatten(),
        ..Request::alone(P::Stop {
            scope: target.scope.into(),
            target: Some(target.id),
        })
    })))
}
