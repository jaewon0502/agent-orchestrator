//! Start-up recovery for the synchronous manager (§2.1, DN-15). The ports
//! own no long-running subprocesses. Only this repository's rows and refs
//! belong to this engine.

use std::path::Path;
use std::time::Duration;

use orch_store::read::{self, AttemptRow};
use orch_store::work::{self, Finish, Usage};
use orch_store::{write, write::kv_set};
use serde_json::json;

use super::codec::card_from_row;
use super::end_mark::{EndMark, Source, charge};
use super::engine::{Engine, Result, event, key, state};
use super::ports::Facts;
use super::scope;
use super::snapshot::restart_seed;
use super::turn::deadline;
use crate::acceptance;
use crate::events::Level;
use crate::model::{Card, CardKind, CardState};

const RESTART: &str = "manager restarted";

impl Engine<'_> {
    /// Settle interrupted work once before dispatch, including during a stop.
    /// The first tick calls this automatically. Returns whether work advanced.
    ///
    /// # Errors
    /// A mismatched repository, unreadable state or failed durable update.
    /// Retrying after an error is safe: only unfinished rows are considered.
    pub fn recover(&mut self) -> Result<bool> {
        if self.recovered {
            return Ok(false);
        }
        self.check_repo()?;
        self.stops = read::active_stops(self.conn)?;
        let now = self.now();
        self.recover_retries(now)?;
        let mut attempts = Vec::new();
        for a in read::list_running_attempts(self.conn)? {
            let Some(row) =
                read::get_card(self.conn, &a.card_id)?.filter(|r| r.repo_id == self.repo)
            else {
                continue;
            };
            let worktree = self.worktrees.map(|trees| trees.join(&a.id));
            self.recover_attempt(&card_from_row(&row)?, &a, worktree.as_deref(), now)?;
            if let Some(worktree) = &worktree {
                deadline::forget(worktree);
            }
            attempts.push(a.id);
        }
        let (mut changed, merges) = self.recover_merges()?;
        changed |= self.recover_cards(now)?;
        if !attempts.is_empty() || !merges.is_empty() {
            write(self.conn, |tx| {
                event(
                    tx,
                    "manager_started",
                    Level::Warn,
                    &[],
                    json!({"recovered_attempts": attempts, "recovered_merges": merges, "recovered_judges": []}),
                    now,
                )
            })?;
            changed = true;
        }
        self.recovered = true;
        Ok(changed)
    }

    // DN-07: worker and merge backoff use wall-clock deadlines. Discard
    // expired exclusions without releasing a vendor's content refusal.
    fn recover_retries(&mut self, now: f64) -> Result<()> {
        for (id, stored) in work::list_card_retries(self.conn, self.repo)? {
            let mut live = stored.clone();
            if read::get_card(self.conn, &id)?
                .is_none_or(|card| work::TERMINAL_CARD_STATES.contains(&card.state.as_str()))
            {
                live = work::CardRetry::default();
            } else {
                if live.not_before <= now {
                    live.not_before = 0.0;
                }
                live.judge_excluded.retain(|_, until| *until > now);
            }
            if live != stored || live == work::CardRetry::default() {
                write(self.conn, |tx| work::save_card_retry(tx, &id, &live, now))?;
            }
        }
        Ok(())
    }

    /// `worktree` is where the attempt's worker ran, if a crash left it.
    fn recover_attempt(
        &mut self,
        c: &Card,
        a: &AttemptRow,
        worktree: Option<&Path>,
        now: f64,
    ) -> Result<()> {
        let reason = worktree
            .and_then(deadline::ended_by)
            .map_or_else(|| RESTART.to_owned(), |how| format!("{RESTART}; {how}"));
        let running = c.state == CardState::Running;
        let stopped = self.stopped("card", &c.id);
        if running
            && !stopped
            && let Some(mark) = EndMark::load(self.conn, &a.id)?.filter(EndMark::replayable)
        {
            let cards = self.cards()?;
            let handoff = self.end_handoff(c, &a.id, &mark, true)?;
            write(self.conn, |tx| {
                let source = Source::Restart(a.pgid.is_some());
                mark.apply(tx, c, &cards, &a.id, source, handoff, now)
            })?;
            return Ok(());
        }
        // Its snapshots' broken rules are stored already. What no snapshot took is still there.
        if running
            && let Some(left) =
                worktree.filter(|dir| dir.symlink_metadata().is_ok_and(|m| m.is_dir()))
        {
            let facts = Facts {
                uncollected: scope::uncollected(self.git, c, &a.start_tree, left),
                ..Facts::default()
            };
            self.record_facts(c, &a.id, &a.offering_id, &facts)?;
        }
        // The WIP ref may have been written before classification. Check the
        // snapshot outside SQLite and save it only for the same start tree.
        let seed = if running {
            restart_seed(self.git, a)
        } else {
            None
        };
        let handoff = seed
            .is_some()
            .then(|| self.restart_handoff(c, &a.id))
            .transpose()?;
        write(self.conn, |tx| {
            if !work::finish_attempt(
                tx,
                &a.id,
                &Finish {
                    outcome: "superseded",
                    reason: Some(&reason),
                    result_tree: None,
                    counts_as_failure: false,
                    usage: None,
                    ended_at: now,
                },
            )? {
                return Ok(());
            }
            // Its CLI ran, and what it used died with the manager.
            if a.pgid.is_some() {
                charge(tx, a, Usage::default(), None, now)?;
            }
            event(
                tx,
                "attempt_finished",
                Level::Warn,
                &[
                    ("attempt", &a.id),
                    ("card", &c.id),
                    ("lineage", &a.lineage_id),
                ],
                json!({"outcome":"superseded", "counts":false, "reason":reason}),
                now,
            )?;
            if running {
                if let Some(h) = handoff {
                    h.save(tx, &reason, now)?;
                }
                if let Some(tree) = seed {
                    kv_set(
                        tx,
                        &key(c, "resume_seed"),
                        &json!({"attempt":a.id, "start_tree":a.start_tree, "tree":tree}),
                        now,
                    )?;
                }
                state(tx, c, if stopped { "stopped" } else { "ready" }, now)?;
            }
            Ok(())
        })?;
        Ok(())
    }

    fn recover_cards(&mut self, now: f64) -> Result<bool> {
        let cards = self.cards()?;
        let queued = work::list_queued_merges(self.conn, self.repo)?;
        let pending = work::get_committing(self.conn, Some(self.repo))?;
        let mut progress = false;
        for c in cards.iter() {
            let target = match c.state {
                // A lock timeout leaves the two-phase intent for settlement.
                CardState::Merging if pending.iter().any(|r| r.card_id == c.id) => continue,
                CardState::Merging if queued.iter().any(|r| r.card_id == c.id) => "queued",
                CardState::Merging => "ready",
                CardState::RedCheck => "checking",
                _ => continue,
            };
            write(self.conn, |tx| state(tx, c, target, now))?;
            progress = true;
        }
        Ok(self.drop_orphan_pins(&cards) || progress)
    }

    /// A crash between creating a test ref and recording it, or an undone merge, can prevent
    /// all later pins of this card. Never delete a recorded or replaced pin.
    pub(super) fn drop_orphan_pins(&self, cards: &[Card]) -> bool {
        let mut refs = cards
            .iter()
            .filter(|c| {
                c.spec.kind == CardKind::Test
                    && c.acceptance_ref.is_none()
                    && !matches!(c.state, CardState::Merged | CardState::Cancelled)
            })
            .filter_map(|c| acceptance::pin_ref(&c.id).ok())
            .peekable();
        if refs.peek().is_none() {
            return false;
        }
        let Ok(_guard) = self.git.lock(Duration::from_secs(5)) else {
            return false;
        };
        let Ok(pins) = self.git.list_refs(acceptance::ACCEPTANCE_REF_PREFIX) else {
            return false;
        };
        let mut removed = false;
        for name in refs {
            if let Some(old) = pins.get(&name) {
                removed |= self.git.delete_ref(&name, Some(old)).unwrap_or(false);
            }
        }
        removed
    }
}
