//! Read goal or card changes and browse past briefings without acknowledging them (§26.6).
use super::{EngineLink, LinkError, briefing, id_number, require_id, valid_relative_path};
use orch_client::EngineClient;
use orch_contract::{Briefing, DiffView, TextOrigin, ids::Kind};
use serde_json::json;
use std::collections::HashSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffTarget<'a> {
    Goal(&'a str),
    Card(&'a str),
}

pub(super) fn valid_diff(view: &DiffView, path: Option<&str>) -> bool {
    let mut paths = HashSet::new();
    !view.base_short.trim().is_empty()
        && !view.head_short.trim().is_empty()
        && view.files.iter().all(|file| {
            valid_relative_path(&file.path)
                && path.is_none_or(|name| name == file.path)
                && paths.insert(&file.path)
                && file.added >= 0
                && file.removed >= 0
                && file.hunks.origin == TextOrigin::Worker
        })
}

/// The changes in a raw reply, if they can be shown. `path` is the one that was asked for.
pub(crate) fn decode_diff(reply: &serde_json::Value, path: Option<&str>) -> Option<DiffView> {
    let view = serde_json::from_value::<DiffView>(reply.clone()).ok()?;
    valid_diff(&view, path).then_some(view)
}

/// The summaries in a raw reply, if all of them can be shown.
pub(crate) fn decode_briefings(reply: &serde_json::Value, limit: usize) -> Option<Vec<Briefing>> {
    let list = serde_json::from_value::<Vec<Briefing>>(reply.clone()).ok()?;
    let mut ids = HashSet::new();
    let valid = list.len() <= limit
        && list.iter().all(|b| {
            id_number(&b.briefing_id, Kind::Briefing).is_some_and(|id| ids.insert(id))
                && briefing::valid_context(b)
        });
    valid.then_some(list)
}

impl<C: EngineClient> EngineLink<C> {
    /// DiffView echoes paths, but not the goal or card. Send exactly one typed selector.
    pub fn diff(
        &mut self,
        target: DiffTarget<'_>,
        path: Option<&str>,
    ) -> Result<DiffView, LinkError> {
        let mut args = match target {
            DiffTarget::Goal(id) => {
                require_id(id, Kind::Goal)?;
                json!({"goal_id": id})
            }
            DiffTarget::Card(id) => {
                require_id(id, Kind::Card)?;
                json!({"card_id": id})
            }
        };
        if let Some(path) = path {
            if !valid_relative_path(path) {
                return Err(LinkError::InvalidAction);
            }
            args["path"] = json!(path);
        }
        self.checked_query("diff", &args, |value| decode_diff(&value, path))
    }

    /// Historical goals may be absent from this session. Preserve the engine's order.
    pub fn briefings(&mut self, limit: usize) -> Result<Vec<Briefing>, LinkError> {
        if limit == 0 {
            return Err(LinkError::InvalidAction);
        }
        self.checked_query("briefings", &json!({"limit": limit}), |value| {
            decode_briefings(&value, limit)
        })
    }
}
