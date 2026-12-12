//! Read goal or card changes and browse past briefings without acknowledging them (§26.6).
use super::{EngineLink, LinkError, briefing};
use orch_client::EngineClient;
use orch_contract::{
    Briefing, DiffView, TextOrigin,
    ids::{Kind, parse_id},
};
use serde_json::json;
use std::collections::HashSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffTarget<'a> {
    Goal(&'a str),
    Card(&'a str),
}

// Keep the repository-relative name unchanged. Never resolve paths on the TUI host.
fn valid_path(path: &str) -> bool {
    !path.chars().any(char::is_control)
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

fn valid_diff(view: &DiffView, path: Option<&str>) -> bool {
    let mut paths = HashSet::new();
    !view.base_short.trim().is_empty()
        && !view.head_short.trim().is_empty()
        && view.files.iter().all(|file| {
            valid_path(&file.path)
                && path.is_none_or(|name| name == file.path)
                && paths.insert(&file.path)
                && file.added >= 0
                && file.removed >= 0
                && file.hunks.origin == TextOrigin::Worker
        })
}

impl<C: EngineClient> EngineLink<C> {
    /// DiffView echoes paths, but not the goal or card. Send exactly one typed selector.
    pub fn diff(
        &mut self,
        target: DiffTarget<'_>,
        path: Option<&str>,
    ) -> Result<DiffView, LinkError> {
        let mut args = match target {
            DiffTarget::Goal(id) if parse_id(id, Some(Kind::Goal)).is_ok() => {
                json!({"goal_id": id})
            }
            DiffTarget::Card(id) if parse_id(id, Some(Kind::Card)).is_ok() => {
                json!({"card_id": id})
            }
            _ => return Err(LinkError::InvalidAction),
        };
        if let Some(path) = path {
            if !valid_path(path) {
                return Err(LinkError::InvalidAction);
            }
            args["path"] = json!(path);
        }
        self.checked_query("diff", &args, |value| {
            let view = serde_json::from_value::<DiffView>(value).ok()?;
            valid_diff(&view, path).then_some(view)
        })
    }

    /// Historical goals may be absent from this session. Preserve the engine's order.
    pub fn briefings(&mut self, limit: usize) -> Result<Vec<Briefing>, LinkError> {
        if limit == 0 {
            return Err(LinkError::InvalidAction);
        }
        self.checked_query("briefings", &json!({"limit": limit}), |value| {
            let list = serde_json::from_value::<Vec<Briefing>>(value).ok()?;
            let mut ids = HashSet::new();
            let valid = list.len() <= limit
                && list.iter().all(|b| {
                    b.period_from <= b.period_to
                        && parse_id(&b.briefing_id, Some(Kind::Briefing))
                            .is_ok_and(|id| ids.insert(id))
                        && briefing::valid_context(b)
                });
            valid.then_some(list)
        })
    }
}
