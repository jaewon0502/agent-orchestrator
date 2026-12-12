//! Start-up recovery for the synchronous manager (§2.1). The ports
//! own no long-running subprocesses. Only this repository's rows and refs
//! belong to this engine.

use std::time::Duration;

use orch_store::{read, work, write};

use super::engine::{Engine, Result, state};
use crate::acceptance;
use crate::model::{Card, CardKind, CardState};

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
        let mut changed = self.recover_merges()?;
        changed |= self.recover_cards(now)?;
        self.recovered = true;
        Ok(changed)
    }

    fn recover_cards(&mut self, now: f64) -> Result<bool> {
        let cards = self.cards()?;
        let queued = work::list_queued_merges(self.conn, self.repo)?;
        let pending = work::get_committing(self.conn, Some(self.repo))?;
        let mut progress = false;
        for c in &cards {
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

    /// A crash between creating a test ref and recording it can prevent all
    /// later pins of this card. Never delete a recorded or replaced pin.
    fn drop_orphan_pins(&self, cards: &[Card]) -> bool {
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
