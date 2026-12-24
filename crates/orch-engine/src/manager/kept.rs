//! Retain failed final snapshots for inspection until the card ends or their day expires, and
//! folders that could not be removed until they can be. Give up what git keeps for finished
//! cards once the disk is short.

use std::collections::BTreeSet;
use std::fs::{self, Permissions};
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use orch_contract::ids::{Kind, parse_id};
use orch_store::{Connection, StoreError, read, work, write, write::kv_set};
use serde_json::{Value, json};

use super::engine::{Engine, LOCK, Result};
use crate::gitops::{Canonical, DEFAULT_RECLAIM_EXPIRE};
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

/// The ended attempts of the finished cards of `repo`, and the objects that its other cards
/// name by id, which no ref may hold.
pub(super) fn snapshots(
    conn: &Connection,
    repo: &str,
) -> std::result::Result<(Vec<String>, BTreeSet<String>), StoreError> {
    let filter = read::CardFilter {
        repo_id: Some(repo),
        ..Default::default()
    };
    let (mut finished, mut needed) = (Vec::new(), BTreeSet::new());
    let mut verdicts = conn.prepare("SELECT head_sha FROM verdicts WHERE card_id = ?")?;
    for card in read::list_cards(conn, filter)? {
        let attempts = read::list_attempts_for_card(conn, &card.id)?;
        if work::TERMINAL_CARD_STATES.contains(&card.state.as_str()) {
            let ended = attempts.into_iter().filter(|a| a.ended_at.is_some());
            finished.extend(ended.map(|a| a.id));
            continue;
        }
        for a in attempts {
            needed.extend([Some(a.start_tree), a.result_tree].into_iter().flatten());
        }
        for name in ["judge_target", "resume_seed"] {
            if let Some(Value::Object(named)) =
                read::kv_get(conn, &format!("card:{}:{name}", card.id))?
            {
                needed.extend(named.values().filter_map(Value::as_str).map(str::to_owned));
            }
        }
        for head in verdicts.query_map([&card.id], |r| r.get::<_, String>(0))? {
            needed.insert(head?);
        }
    }
    let mut merges = work::list_queued_merges(conn, repo)?;
    merges.extend(work::get_committing(conn, Some(repo))?);
    for m in merges {
        needed.extend([m.candidate_sha, m.expected_old_sha].into_iter().flatten());
    }
    Ok((finished, needed))
}

/// Delete the snapshot refs of the attempts `finished`, then every older object that no ref
/// and none of `needed` holds. What fails now is left for the next time.
pub(super) fn drop_snapshots(git: &Canonical, finished: &[String], needed: &BTreeSet<String>) {
    let Ok(_lock) = git.lock(LOCK) else {
        return;
    };
    let finished: Vec<&str> = finished.iter().map(String::as_str).collect();
    let _ = git.drop_wip_refs(&finished);
    // Git refuses the whole call for a name that is no object here, such as an attempt's id.
    let needed: Vec<&str> = needed
        .iter()
        .map(String::as_str)
        .filter(|id| git.has_object(id).unwrap_or(false))
        .collect();
    let _ = git.reclaim(&needed, DEFAULT_RECLAIM_EXPIRE);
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
