//! What a person changed in the control files by hand (DESIGN.md §26.4 `control_apply`, §27.5).
//! The page shows the plan of the row, and Enter names that plan by its hash. Only the person
//! can confirm it, and files that changed since are a new plan to read.
use super::{
    P, T,
    draw::{Sheet, block},
    over::{Move, Side},
    page::{Lines, Step},
    running::on_row,
};
use crate::maedeup::theme::*;
use orch_contract::{TodoItem, TodoKind};
use ratatui::{crossterm::event::KeyCode, text::Line};
use serde_json::{Value, json};

fn row<'a>(v: &Side<'a>, id: &str) -> Option<&'a TodoItem> {
    let mut rows = v.s.todo.decide_now.iter();
    rows.find(|i| i.item_id == id && i.kind == TodoKind::ControlApply)
}

/// The request for the shown plan. An older engine gives no hash, and without the changes on
/// the screen there is nothing that the person could have read (§27.4).
fn confirm(row: &TodoItem) -> Option<P> {
    row.detail.as_ref()?;
    let plan_hash = row.control_apply.as_ref()?.plan_hash.clone();
    Some(P::ControlApply { plan_hash })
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
            let why = if confirm(row).is_some() {
                T::ControlWhy
            } else {
                T::ControlNoPlan
            };
            lines.push(Line::from(span(why.text(l), GOLD)));
            lines.push(Line::default());
            if let Some(detail) = &row.detail {
                block(l, detail, &mut lines);
            }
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
    let request = row(v, id).and_then(|row| Some(on_row(row, confirm(row)?)));
    Move::Step(match (code, request) {
        (KeyCode::Enter, Some(request)) => Step::Send(request),
        _ => Step::Nothing,
    })
}
