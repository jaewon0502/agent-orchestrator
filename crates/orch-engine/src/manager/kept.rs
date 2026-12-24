//! Retain failed final snapshots for inspection until the card ends or their day expires, and
//! folders that could not be removed until they can be.

use std::fs::{self, Permissions};
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use orch_contract::ids::{Kind, parse_id};
use orch_store::{read, work, write, write::kv_set};
use serde_json::{Value, json};

use super::engine::{Engine, Result};
use crate::model::Card;

const KEPT: &str = "attempts:kept_worktrees";
const TTL_S: f64 = 24.0 * 3600.0;

impl Engine<'_> {
    fn worktree_root(&self) -> Option<&Path> {
        self.worktrees
            .or_else(|| self.worker.as_deref().and_then(|w| w.worktree_root()))
    }

    /// Put the folder of a worker that ended on the list when it is still there: its last
    /// snapshot failed, or it could not be removed.
    pub(super) fn keep_left_worktree(&mut self, card: &Card, id: &str) -> Result<()> {
        let is_dir = |path: &Path| path.symlink_metadata().is_ok_and(|m| m.is_dir());
        if self
            .worktree_root()
            .is_some_and(|root| is_dir(root) && is_dir(&root.join(id)))
        {
            self.record_kept_worktree(card, id)?;
        }
        Ok(())
    }

    pub(super) fn record_kept_worktree(&mut self, card: &Card, id: &str) -> Result<()> {
        let now = self.now();
        write(self.conn, |tx| {
            let mut entries = read::kv_get(tx, KEPT)?
                .filter(Value::is_object)
                .unwrap_or_else(|| json!({}));
            entries[id] = json!({"card":card.id,"at":now});
            kv_set(tx, KEPT, &entries, now)
        })?;
        Ok(())
    }

    /// Reclaim retained directories under the configured CLI root. Disk pressure
    /// can waive the retention period, never the check for a live attempt.
    ///
    /// # Errors
    /// Propagates store failures. An inaccessible directory stays on the retry list.
    pub fn sweep_kept_worktrees(&mut self, all_finished: bool) -> Result<usize> {
        let Some(root) = self.worktree_root() else {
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
        Ok(meta) if meta.is_dir() => remove_tree(&path),
        _ => false,
    }
}

/// Remove a folder that a worker wrote in, and whether it is gone. What lies in a read-only
/// directory, such as a module cache, can be removed only once its owner may write there.
pub(super) fn remove_tree(path: &Path) -> bool {
    fs::remove_dir_all(path).is_ok() || {
        unlock(path);
        fs::remove_dir_all(path).is_ok()
    }
}

/// Give the owner full access to every directory under `root`, never through a link.
pub(super) fn unlock(root: &Path) {
    let mut dirs = vec![root.to_owned()];
    while let Some(dir) = dirs.pop() {
        if !dir.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            continue;
        }
        let _ = fs::set_permissions(&dir, Permissions::from_mode(0o700));
        if let Ok(entries) = fs::read_dir(&dir) {
            dirs.extend(
                entries
                    .flatten()
                    .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                    .map(|e| e.path()),
            );
        }
    }
}
