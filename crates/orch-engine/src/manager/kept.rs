//! Retain failed final snapshots for inspection until the card ends or their day expires.

use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use orch_contract::ids::{Kind, parse_id};
use orch_store::{read, work, write, write::kv_set};
use serde_json::Value;

use super::engine::{Engine, Result};

pub(super) const KEPT: &str = "attempts:kept_worktrees";
const TTL_S: f64 = 24.0 * 3600.0;

impl Engine<'_> {
    /// Reclaim retained directories under the configured CLI root. Disk pressure
    /// can waive the retention period, never the check for a live attempt.
    ///
    /// # Errors
    /// Propagates store failures. An inaccessible directory stays on the retry list.
    pub fn sweep_kept_worktrees(&mut self, all_finished: bool) -> Result<usize> {
        let Some(root) = self
            .worktrees
            .or_else(|| self.worker.as_deref().and_then(|w| w.worktree_root()))
        else {
            return Ok(0);
        };
        let Some(Value::Object(mut entries)) = read::kv_get(self.conn, KEPT)? else {
            return Ok(0);
        };
        let now = self.now();
        let mut dropped = Vec::new();
        for (id, rec) in &entries {
            if parse_id(id, Some(Kind::Attempt)).is_err() {
                dropped.push(id.clone());
                continue;
            }
            let attempt = read::get_attempt(self.conn, id)?;
            let card_id = rec["card"].as_str().unwrap_or_default();
            if let Some(a) = attempt.as_ref()
                && (a.ended_at.is_none() || a.card_id != card_id)
            {
                continue;
            }
            let card = read::get_card(self.conn, card_id)?;
            if card.as_ref().is_some_and(|c| c.repo_id != self.repo) {
                continue;
            }
            let done = card.is_none_or(|c| work::TERMINAL_CARD_STATES.contains(&c.state.as_str()));
            let expired = rec["at"].as_f64().is_none_or(|at| now - at >= TTL_S);
            if (all_finished || done || expired) && remove(root, id) {
                dropped.push(id.clone());
            }
        }
        if !dropped.is_empty() {
            for id in &dropped {
                entries.remove(id);
            }
            write(self.conn, |tx| {
                kv_set(tx, KEPT, &Value::Object(entries), now)
            })?;
        }
        Ok(dropped.len())
    }
}

// Never accept a path from a database entry or traverse a link at either boundary.
fn remove(root: &Path, id: &str) -> bool {
    if !root.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return false;
    }
    let path = root.join(id);
    match path.symlink_metadata() {
        Err(e) => e.kind() == ErrorKind::NotFound,
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(path).is_ok(),
        _ => false,
    }
}
