//! What a person changed in the control files by hand (DESIGN.md §26.4 `control_apply`, §27.5).
//! The page shows the plan of the row, and Enter names that plan by its hash. Only the person
//! can confirm it, and files that changed since are a new plan to read. Files that cannot be
//! applied have no plan: the page names what to correct.
use super::{
    P, T,
    draw::{Sheet, block, violations},
    over::{Move, Side},
    page::{Lines, Step},
    running::on_row,
};
use crate::maedeup::{mapping::notice, theme::*};
use orch_contract::{TodoItem, TodoKind, Violation};
use ratatui::{crossterm::event::KeyCode, text::Line};
use serde_json::{Value, json};

fn row<'a>(v: &Side<'a>, id: &str) -> Option<&'a TodoItem> {
    let mut rows = v.s.todo.decide_now.iter();
    rows.find(|i| i.item_id == id && i.kind == TodoKind::ControlApply)
}

/// The request for the shown plan. An older engine gives no hash, and without all of the changes
/// on the screen there is nothing that the person could have read (§27.4). Files with a problem
/// cannot be applied, whatever else the row holds.
fn confirm(row: &TodoItem) -> Option<P> {
    if !problems(row).is_empty() {
        return None;
    }
    row.detail.as_ref().filter(|detail| !detail.truncated)?;
    let plan_hash = row.control_apply.as_ref()?.plan_hash.clone();
    Some(P::ControlApply { plan_hash })
}

/// Whether the engine sent only the first part of the changes, whose hash is the one of them all.
/// Without a hash there is no plan that the command for the whole text could apply either.
fn cut(row: &TodoItem) -> bool {
    problems(row).is_empty()
        && row.control_apply.is_some()
        && row.detail.as_ref().is_some_and(|detail| detail.truncated)
}

/// What the person has to correct before these files can be applied (§27.4).
fn problems(row: &TodoItem) -> &[Violation] {
    row.violations.as_deref().unwrap_or_default()
}

/// Whether the person can decide the row on this page.
pub(super) fn decidable(row: &TodoItem) -> bool {
    row.kind == TodoKind::ControlApply && confirm(row).is_some()
}

pub(super) fn content(v: &Side, id: &str) -> Value {
    json!(row(v, id).map(|row| (row.version, &row.detail, confirm(row).is_some())))
}

pub(super) fn sheet(v: &Side, id: &str) -> Sheet {
    let l = v.l;
    let mut lines = Lines::new();
    let row = row(v, id);
    match row {
        None => lines.push(Line::from(span(T::ControlGone.text(l), TEXT))),
        Some(row) => {
            let problems = problems(row);
            // The title counts all of them, and the engine names only the first ones.
            let why = if !problems.is_empty() {
                notice(l, &row.title)
            } else if confirm(row).is_some() {
                T::ControlWhy.text(l).into()
            } else if cut(row) {
                T::ControlCut.text(l).into()
            } else {
                T::ControlNoPlan.text(l).into()
            };
            lines.push(Line::from(span(why, GOLD)));
            lines.push(Line::default());
            if let Some(detail) = &row.detail {
                block(l, detail, &mut lines);
            }
            violations(l, problems, &mut lines);
        }
    }
    let can = row.is_some_and(decidable);
    Sheet {
        head: T::ControlFiles.text(l).into(),
        about: String::new(),
        note: None,
        keys: if can { T::KeysControl } else { T::KeysFullText },
        lines,
        focus: None,
    }
}

pub(super) fn key(v: &Side, id: &str, code: KeyCode) -> Move {
    let row = row(v, id);
    let request = row.and_then(|row| Some(on_row(row, confirm(row)?)));
    Move::Step(match (code, request) {
        (KeyCode::Enter, Some(request)) => Step::Send(request),
        (KeyCode::Enter, None) if row.is_some_and(cut) => Step::Tell(T::ControlCut),
        _ => Step::Nothing,
    })
}
