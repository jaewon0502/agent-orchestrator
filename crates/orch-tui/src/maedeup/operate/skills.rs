//! The person's own skills that the engine found (DESIGN.md §24.4). New and changed ones are
//! chosen already, and one Enter confirms them with the hashes that were on the screen.
use super::{
    P, T,
    draw::{Sheet, size},
    over::{Move, Page, Side, reload},
    page::{Lines, Look, Request, Step},
    running::on_row,
};
use crate::maedeup::{
    mapping::{notice, plain},
    theme::*,
};
use orch_contract::{
    ActionKind, PersonalSkill, SkillSource, SkillState, TargetRef, TodoItem, TodoKind, ids::Kind,
};
use ratatui::{crossterm::event::KeyCode, text::Line};
use serde_json::{Value, json};
use std::collections::BTreeSet;

pub(super) fn look() -> Look {
    Look::Query("skills", json!({}))
}

fn read(v: &Side) -> Option<Vec<PersonalSkill>> {
    serde_json::from_value(v.json()?.clone()).ok()
}

pub(super) fn rows(v: &Side) -> Vec<String> {
    let all = read(v).unwrap_or_default();
    all.into_iter().map(|s| s.skill_id).collect()
}

/// The row of the home that asks for this, if it is there.
fn row<'a>(v: &Side<'a>) -> Option<&'a TodoItem> {
    let mut rows = v.s.todo.fyi.iter();
    rows.find(|i| {
        let mut specs = i.actions.iter();
        i.kind == TodoKind::SkillsConfirm
            && specs.any(|a| a.action == Some(ActionKind::SkillsConfirm))
    })
}

pub(super) fn content(v: &Side) -> Value {
    let row = row(v).map(|row| (&row.item_id, row.version));
    json!({ "found": v.json(), "failed": v.failed, "row": row })
}

fn waits(skill: &PersonalSkill) -> bool {
    matches!(skill.state, SkillState::Pending | SkillState::Changed)
}

pub(super) fn sheet(v: &Side, left_out: &BTreeSet<String>) -> Sheet {
    let l = v.l;
    let (mut lines, mut focus) = (Lines::new(), None);
    let all = read(v);
    match &all {
        None => lines.push(v.pending(T::SkillsFailed)),
        Some(all) if all.is_empty() => {
            lines.push(Line::from(span(T::SkillsNone.text(l), MUTED)));
        }
        Some(all) => {
            for (i, skill) in all.iter().enumerate() {
                let picked = i == v.row;
                let start = lines.len();
                let (state, color) = match skill.state {
                    SkillState::Confirmed => (T::SkillConfirmed, TEXT),
                    SkillState::Pending => (T::SkillPending, GOLD),
                    SkillState::Changed => (T::SkillChanged, GOLD),
                    SkillState::Disabled => (T::SkillOff, MUTED),
                    _ => (T::NotKnown, MUTED),
                };
                let from = match skill.source {
                    SkillSource::Claude => "~/.claude/skills",
                    SkillSource::Agents => "~/.agents/skills",
                    SkillSource::Codex => "~/.codex/skills",
                    _ => T::OtherFolder.text(l),
                };
                let mark = if picked { "▸" } else { " " };
                let choice = match waits(skill) {
                    true if left_out.contains(&skill.skill_id) => "[ ]",
                    true => "[x]",
                    false => "   ",
                };
                let bytes = usize::try_from(skill.size_bytes).unwrap_or_default();
                let text = format!(
                    "{mark} {choice} {} · {} · {from} · {}",
                    plain(&skill.name),
                    state.text(l),
                    size(bytes)
                );
                lines.push(Line::from(span(text, if picked { WHITE } else { color })));
                if let Some(why) = &skill.host_only_hint {
                    let why = format!("        {}", notice(l, why));
                    lines.push(Line::from(span(why, GOLD)));
                }
                if picked {
                    focus = Some((start, lines.len()));
                }
            }
        }
    }
    let asks = all.iter().flatten().any(waits);
    Sheet {
        head: T::Skills.text(l).into(),
        about: T::SkillsAbout.text(l).into(),
        note: None,
        keys: if asks {
            T::KeysSkillsAsk
        } else {
            T::KeysSkills
        },
        lines,
        focus,
    }
}

pub(super) fn key(v: &Side, left_out: &BTreeSet<String>, code: KeyCode) -> Move {
    let all = read(v).unwrap_or_default();
    let step = match (code, all.get(v.row)) {
        (KeyCode::Char(' ' | 'x'), Some(_)) if !v.row_shown => Step::ShowRow,
        (KeyCode::Char(' '), Some(skill)) if waits(skill) => {
            let mut left_out = left_out.clone();
            if !left_out.remove(&skill.skill_id) {
                left_out.insert(skill.skill_id.clone());
            }
            return Move::Change(Page::Skills(left_out));
        }
        (KeyCode::Char('x'), Some(skill)) => {
            let params = P::SkillSetExcluded {
                skill_id: skill.skill_id.clone(),
                excluded: skill.state != SkillState::Disabled,
            };
            Step::Send(Box::new(Request {
                target: TargetRef::new(Kind::Skill, &skill.skill_id).ok(),
                ..Request::alone(params)
            }))
        }
        (KeyCode::Enter, _) => {
            let chosen = all
                .iter()
                .filter(|s| waits(s) && !left_out.contains(&s.skill_id));
            let (skill_ids, sha256s): (Vec<_>, Vec<_>) = chosen
                .map(|s| (s.skill_id.clone(), s.sha256.clone()))
                .unzip();
            if skill_ids.is_empty() {
                return Move::Step(Step::Tell(T::NoneChosen));
            }
            let params = P::SkillsConfirm { skill_ids, sha256s };
            Step::Send(match row(v) {
                Some(row) => on_row(row, params),
                None => Box::new(Request::alone(params)),
            })
        }
        _ => return reload(v, code),
    };
    Move::Step(step)
}
