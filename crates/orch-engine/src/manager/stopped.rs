//! An attempt the manager ended: a person's full stop (§11.2: continue from the
//! snapshot and the handoff) or memory shedding (§17.5), or one the system killed under
//! memory pressure (§5). The attempt closes without a
//! strike, the next attempt hears that this one was stopped and where its snapshot is,
//! and its worktree starts from that snapshot.

use orch_store::read;
use orch_store::work::{Finish, finish_attempt};
use orch_store::{write, write::kv_set};
use serde_json::json;

use super::claim::StopKind;
use super::cli::Usage;
use super::end_mark::{charge, measured};
use super::engine::{Engine, LOCK, Result, event, key, state};
use crate::events::Level;
use crate::gitops::WIP_PREFIX;
use crate::model::Card;

/// The attempt's outcome, and its reason, which is also the handoff's account of its end.
pub(super) type End = (&'static str, &'static str);
const STOPPED: End = ("superseded", "stopped by a person");
const SHED: End = (
    "resource_pressure",
    "shed under memory pressure (not counted)",
);
pub(super) const KILLED: End = (
    "resource_pressure",
    "killed by the system under memory pressure (not counted)",
);

impl From<StopKind> for End {
    fn from(kind: StopKind) -> Self {
        match kind {
            StopKind::All | StopKind::Scoped => STOPPED,
            StopKind::Shed => SHED,
        }
    }
}

impl Engine<'_> {
    pub(super) fn finish_stopped(
        &mut self,
        c: &Card,
        id: &str,
        base: &str,
        tree: Option<String>,
        (outcome, reason): End,
        used: Option<&Usage>,
    ) -> Result<()> {
        let used = used.map(|u| u.ledger().unwrap_or_default());
        let a = read::get_attempt(self.conn, id)?
            .ok_or(super::engine::Error::Invalid("stale worker completion"))?;
        // A stop must not fail on its snapshot: without one, the earlier snapshot is
        // still the work to continue from.
        let tree = tree.and_then(|tree| self.anchor(id, base, &tree).ok());
        if tree.is_none()
            && self.worktrees.is_none_or(|root| {
                root.symlink_metadata().is_ok_and(|m| m.is_dir())
                    && root.join(id).symlink_metadata().is_ok_and(|m| m.is_dir())
            })
        {
            self.record_kept_worktree(c, id)?;
        }
        let changed = tree.as_deref().is_some_and(|t| t != a.start_tree);
        let mut handoff = self.handoff(c, &a, outcome)?;
        if let Some(prev) = read::kv_get(self.conn, &key(c, "handoff"))? {
            handoff.carry(&prev);
        }
        handoff.spent(&used.clone().unwrap_or_default());
        // Only a stop still in force keeps the card stopped: a resume that came before
        // the worker exited already lifted it, and nothing else would wake the card.
        let held = read::active_stops(self.conn)?
            .iter()
            .any(|s| s.scope == "all" || (s.scope == "card" && s.target.as_deref() == Some(&c.id)));
        let now = self.now();
        write(self.conn, |tx| {
            if !finish_attempt(
                tx,
                id,
                &Finish {
                    outcome,
                    reason: Some(reason),
                    result_tree: tree.as_deref(),
                    counts_as_failure: false,
                    // Without a report it is unmeasured, not free (§12).
                    usage: measured(used.as_ref()),
                    ended_at: now,
                },
            )? {
                return Ok(());
            }
            if let Some(usage) = &used {
                let duration = Some((now - a.started_at).max(0.0));
                charge(tx, &a, usage.clone(), duration, now)?;
            }
            event(
                tx,
                "attempt_finished",
                Level::Warn,
                &[("card", &c.id), ("attempt", id), ("lineage", &c.lineage_id)],
                json!({"outcome":outcome, "counts":false, "reason":reason, "changed":changed}),
                now,
            )?;
            handoff.save(tx, reason, now)?;
            if let Some(tree) = tree.as_deref().filter(|_| changed) {
                kv_set(
                    tx,
                    &key(c, "resume_seed"),
                    &json!({"attempt":id, "start_tree":a.start_tree, "tree":tree}),
                    now,
                )?;
            }
            state(tx, c, if held { "stopped" } else { "ready" }, now)
        })?;
        Ok(())
    }

    // The worker's final snapshot normally set the WIP ref already. A tree from
    // anywhere else gets one, so git gc cannot remove the resume seed.
    fn anchor(&self, id: &str, base: &str, tree: &str) -> Result<String> {
        let name = format!("{WIP_PREFIX}{id}");
        let tree = self.git.tree_of(tree)?;
        let current = self.git.ref_value(&name).ok().flatten();
        if current.is_some_and(|head| self.git.tree_of(&head).is_ok_and(|t| t == tree)) {
            return Ok(tree);
        }
        let _lock = self
            .git
            .lock(LOCK)
            .map_err(|e| super::engine::Error::Candidate(e.into()))?;
        let head = self.git.commit_for_tree(&tree, Some(base))?;
        self.git.set_ref(&name, &head)?;
        Ok(tree)
    }
}
