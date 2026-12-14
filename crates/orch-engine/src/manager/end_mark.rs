//! DN-15: persist the classification before applying it. A restart can finish
//! the same attempt without running its worker or counting a failure twice.

use orch_contract::Outcome;
use orch_store::work::{self, Finish, Usage};
use orch_store::{Connection, StoreError, Transaction, read, write::kv_set};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::attempt::INFRA_LIMIT;
use super::codec::enum_text;
use super::engine::{event, key, state};
use super::handoff::Handoff;
use super::holds::{hold, strike};
use crate::events::Level;
use crate::model::{Card, HoldKind};
use crate::redact::redact;

pub(super) const SNAPSHOT_FAILED: &str = "cannot collect result tree";
/// Told to the next worker after a result was dropped for a leak (§6.4, §10).
pub(super) const LEAK_HANDOFF_REASON: &str = "a secret-shaped string showed in the output or \
     the changed files, so the result was dropped. Do not print secret-shaped strings or \
     write them to files";

/// The complete V3 record. A nullable field must still be present, as in
/// `get_attempt_end_mark` in the reference.
#[derive(Deserialize, Serialize)]
pub(super) struct EndMark {
    pub outcome: Outcome,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub reason: Option<String>,
    pub counts_as_failure: bool,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub worker_status: Option<String>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub blocked_reason: Option<String>,
    pub leaked: bool,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub result_tree: Option<String>,
    pub changed: bool,
    pub claims: Value,
    pub at: f64,
}

pub(super) enum Source<'a> {
    Worker(Usage<'a>),
    Restart,
}

impl EndMark {
    pub fn load(conn: &Connection, id: &str) -> Result<Option<Self>, StoreError> {
        match work::attempt_end_mark(conn, id) {
            Ok(Some(value)) => Ok(serde_json::from_value(value).ok()),
            Ok(None) | Err(StoreError::BadJson { .. }) => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn check(&self) -> bool {
        self.outcome == Outcome::Succeeded
            && self.changed
            && self.result_tree.as_ref().is_some_and(|s| !s.is_empty())
    }

    pub fn blocked(&self) -> bool {
        self.outcome == Outcome::Succeeded && self.worker_status.as_deref() == Some("blocked")
    }

    pub fn replayable(&self) -> bool {
        !self.leaked && (self.check() || self.blocked() || self.counts_as_failure)
    }

    /// The end, its event, and the card/strike change are one transaction. `feedback` is
    /// the attempt's handoff, built from Git before the transaction; it is saved for an
    /// end that does not go on to the checks or a blocked hold (§10).
    #[allow(clippy::too_many_arguments)]
    pub fn apply(
        &self,
        tx: &Transaction<'_>,
        c: &Card,
        cards: &[Card],
        id: &str,
        source: Source<'_>,
        feedback: Option<Handoff>,
        now: f64,
    ) -> Result<(), StoreError> {
        let reason = self
            .reason
            .as_deref()
            .map(|s| redact(s).chars().take(500).collect::<String>());
        let outcome = enum_text(&self.outcome);
        let worker = matches!(&source, Source::Worker(u) if *u != Usage::default());
        let restart = matches!(&source, Source::Restart);
        let (usage, level, payload) = match source {
            Source::Worker(served) => (
                served,
                Level::Info,
                json!({"outcome":outcome,"changed":self.changed}),
            ),
            Source::Restart => (
                Usage::default(),
                Level::Warn,
                json!({
                    "outcome":outcome, "counts":self.counts_as_failure, "recovered":true,
                    "reason":reason.as_deref().filter(|s| s.is_ascii()).map(|s| s.chars().take(300).collect::<String>())
                }),
            ),
        };
        if !work::finish_attempt(
            tx,
            id,
            &Finish {
                outcome: &outcome,
                reason: reason.as_deref(),
                result_tree: self.result_tree.as_deref(),
                counts_as_failure: self.counts_as_failure,
                // An end with no reported usage stores no counts, not zeros (§12).
                usage: worker.then(|| usage.clone()),
                ended_at: now,
            },
        )? {
            return Ok(());
        }
        // §12: one ledger row per worker turn that reported usage, as in the reference.
        if worker && let Some(a) = read::get_attempt(tx, id)? {
            let row = work::LedgerRow {
                attempt_id: Some(id),
                offering_id: &a.offering_id,
                usage: usage.clone(),
                duration_s: Some((now - a.started_at).max(0.0)),
            };
            work::ledger_append(tx, &row, now)?;
        }
        if self.result_tree.as_ref().is_some_and(|s| !s.is_empty())
            && read::kv_get(tx, &key(c, "resume_seed"))?.is_some()
        {
            kv_set(tx, &key(c, "resume_seed"), &Value::Null, now)?;
        }
        event(
            tx,
            "attempt_finished",
            level,
            &[("card", &c.id), ("attempt", id), ("lineage", &c.lineage_id)],
            payload,
            now,
        )?;
        if self.check() {
            return state(tx, c, "checking", now);
        }
        if let Some(mut h) = feedback.filter(|_| !self.blocked()) {
            h.spent(&usage);
            if self.leaked {
                // The worker's words may carry the secret; the next worker hears only why.
                h.carry();
                h.save(tx, LEAK_HANDOFF_REASON, now)?;
            } else {
                h.claims(&self.claims);
                if restart {
                    h.keep_head();
                }
                h.save(tx, reason.as_deref().unwrap_or_default(), now)?;
            }
        }
        if !self.blocked() && !self.counts_as_failure {
            return self.infra(tx, c, id, now);
        }
        super::engine::reset_infra(tx, c, now)?;
        if self.blocked() {
            let reason = self.blocked_reason.as_deref().unwrap_or_default();
            hold(
                tx,
                c,
                HoldKind::Blocked,
                &format!("blocked: {reason}"),
                None,
                None,
                now,
            )
        } else {
            strike(
                tx,
                c,
                cards,
                reason.as_deref().unwrap_or_default(),
                Some(id),
                None,
                now,
            )
        }
    }

    /// The router handles unavailable offerings separately. Transient failures
    /// also back off the card, without moving its lineage up the effort ladder.
    fn infra(&self, tx: &Transaction<'_>, c: &Card, id: &str, now: f64) -> Result<(), StoreError> {
        match self.outcome {
            Outcome::AuthInvalid | Outcome::QuotaExhausted => return state(tx, c, "ready", now),
            Outcome::HarnessDrift => {
                let repeated = read::list_attempts_for_card(tx, &c.id)?
                    .iter()
                    .any(|a| a.id != id && a.outcome.as_deref() == Some("harness_drift"));
                if !repeated {
                    return state(tx, c, "ready", now);
                }
            }
            Outcome::Transient | Outcome::TimeoutInfra => {}
            _ => return Err(StoreError::Invalid("unhandled attempt end mark")),
        }
        retry_infra(
            tx,
            c,
            now,
            self.reason.as_deref().unwrap_or_default(),
            Some((self, id)),
        )
    }
}

/// Manager-side check errors share the infrastructure streak and delay, but
/// provide no evidence against a worker offering.
pub(super) fn retry_infra(
    tx: &Transaction<'_>,
    c: &Card,
    now: f64,
    reason: &str,
    worker: Option<(&EndMark, &str)>,
) -> Result<(), StoreError> {
    let streak = key(c, "infra_streak");
    let n = read::kv_get(tx, &streak)?
        .and_then(|v| v.as_u64())
        .unwrap_or(0)
        .saturating_add(1);
    if n >= u64::from(INFRA_LIMIT) {
        kv_set(tx, &streak, &json!(0), now)?;
        return hold(
            tx,
            c,
            HoldKind::Infra,
            &format!("repeated infrastructure failure: {reason}"),
            None,
            None,
            now,
        );
    }
    kv_set(tx, &streak, &json!(n), now)?;
    if worker.is_some_and(|(mark, _)| mark.leaked) {
        // A dropped result never becomes a seed and reveals no worker text.
        return state(tx, c, "ready", now);
    }
    let mut retry = work::get_card_retry(tx, &c.id)?.unwrap_or_default();
    retry.not_before = retry.not_before.max(now + 30.0 * f64::from(1 << (n - 1)));
    // A failed local snapshot says nothing about the offering.
    if let Some((mark, id)) = worker
        && mark.reason.as_deref() != Some(SNAPSHOT_FAILED)
    {
        let attempt = read::get_attempt(tx, id)?.ok_or(StoreError::Invalid("missing attempt"))?;
        retry.avoid.insert(attempt.offering_id);
    }
    work::save_card_retry(tx, &c.id, &retry, now)?;
    state(tx, c, "ready", now)
}

impl super::engine::Engine<'_> {
    /// The handoff an end mark saves (§10), read from Git before its transaction. None
    /// for an end that goes on to the checks or a blocked hold: those write their own.
    pub(super) fn end_handoff(
        &self,
        c: &Card,
        id: &str,
        mark: &EndMark,
    ) -> super::engine::Result<Option<Handoff>> {
        if mark.check() || mark.blocked() {
            return Ok(None);
        }
        let Some(a) = read::get_attempt(self.conn, id)? else {
            return Ok(None);
        };
        let mut h = self.handoff(c, &a, &enum_text(&mark.outcome))?;
        if mark.leaked {
            // A dropped result names no snapshot of its own.
            h.no_head();
        }
        Ok(Some(h))
    }
}
