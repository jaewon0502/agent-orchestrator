//! DN-15: persist the classification before applying it. A restart can finish
//! the same attempt without running its worker or counting a failure twice.

use orch_contract::Outcome;
use orch_store::work::{self, Finish, Usage};
use orch_store::{Connection, StoreError, Transaction, read, write::kv_set};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::codec::enum_text;
use super::engine::{event, key, state};
use super::holds::{hold, strike};
use crate::events::Level;
use crate::model::{Card, HoldKind};
use crate::redact::redact;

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
    Worker(Option<&'a str>),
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

    /// The end, its event, and the card/strike change are one transaction.
    pub fn apply(
        &self,
        tx: &Transaction<'_>,
        c: &Card,
        cards: &[Card],
        id: &str,
        source: Source<'_>,
        now: f64,
    ) -> Result<(), StoreError> {
        let reason = self
            .reason
            .as_deref()
            .map(|s| redact(s).chars().take(500).collect::<String>());
        let outcome = enum_text(&self.outcome);
        let (served_model, level, payload) = match source {
            Source::Worker(served) => (
                served,
                Level::Info,
                json!({"outcome":outcome,"changed":self.changed}),
            ),
            Source::Restart => (
                None,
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
                usage: Usage {
                    served_model,
                    ..Usage::default()
                },
                ended_at: now,
            },
        )? {
            return Ok(());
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
        kv_set(tx, &key(c, "infra_streak"), &json!(0), now)?;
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
        } else if self.counts_as_failure {
            strike(
                tx,
                c,
                cards,
                reason.as_deref().unwrap_or_default(),
                Some(id),
                None,
                now,
            )
        } else {
            Err(StoreError::Invalid("unhandled attempt end mark"))
        }
    }
}
