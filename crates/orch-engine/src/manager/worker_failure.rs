//! Apply worker refusals and router actions in the attempt's closing transaction.

use std::collections::BTreeSet;

use orch_contract::Outcome;
use orch_store::{StoreError, Transaction, routes, work, write};
use serde_json::{Value, json};

use super::cli::Usage;
use super::end_mark::{EndMark, SNAPSHOT_FAILED, Source};
use super::engine::{Engine, Result, event};
use super::ports::WorkerFailure;
use crate::events::Level;
use crate::hold_actions::{DRIFT_REASON, UPGRADE_REASON};
use crate::model::Card;
use crate::router::Offering;

fn disabled(tx: &Transaction<'_>, offering: &str) -> std::result::Result<bool, StoreError> {
    Ok(tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM offerings WHERE id = ?1 AND disabled = 1)",
        [offering],
        |r| r.get(0),
    )?)
}

pub(crate) const LOGIN_REQUIRED: &str = "worker login required";

/// Try the routes again that had no login, those of one harness or all: a person can log in
/// outside orch, and then only a new start of the manager tells it so. A route that still has
/// none is disabled again by its first turn.
pub(crate) fn login_found(
    tx: &Transaction<'_>,
    harness: Option<&str>,
    now: f64,
) -> std::result::Result<(), StoreError> {
    let reason = if harness.is_some() {
        "logged in"
    } else {
        "manager started"
    };
    for id in routes::enable(tx, LOGIN_REQUIRED, harness, now)? {
        event(
            tx,
            "offering_enabled",
            Level::Info,
            &[("offering", &id)],
            json!({"reason": reason}),
            now,
        )?;
    }
    Ok(())
}

impl WorkerFailure {
    /// DN-12 counts earlier positive probes on this card, even if the
    /// earlier refusal came from the other role or another agy model.
    pub(super) fn for_card(
        self,
        conn: &orch_store::Connection,
        card: &str,
        before_attempt: Option<&str>,
    ) -> std::result::Result<Self, StoreError> {
        if self == Self::AgyQuotaLeft
            && work::agy_429_quota_left_count(conn, card, before_attempt)? > 0
        {
            return Ok(Self::PolicyBlock);
        }
        Ok(self)
    }

    fn classification(self) -> (Outcome, &'static str) {
        match self {
            Self::Transient => (Outcome::Transient, "temporary worker failure"),
            Self::AgyQuotaLeft => (Outcome::Transient, "agy 429 with quota left"),
            Self::PolicyBlock => (Outcome::PolicyBlock, "provider refused the content"),
            Self::Snapshot => (Outcome::Transient, SNAPSHOT_FAILED),
            Self::SensitiveOutput => (Outcome::Transient, "sensitive output discarded"),
            Self::Unverified => (Outcome::VerifierError, "judge pass left cut files unread"),
            Self::PassWithHigh => (Outcome::VerifierError, "judge pass listed a high finding"),
            Self::VerifierError => (
                Outcome::VerifierError,
                "verifier failed to produce a verdict",
            ),
            Self::Timeout => (Outcome::TimeoutInfra, "worker timed out"),
            Self::Overloaded => (
                Outcome::TimeoutInfra,
                "time limit reached on a machine under memory or CPU pressure (not counted)",
            ),
            Self::Killed => (Outcome::Transient, "worker was killed from outside"),
            Self::NotStarted => (Outcome::Transient, "the CLI could not be started"),
            Self::LoginRequired => (Outcome::AuthInvalid, LOGIN_REQUIRED),
            Self::ModelUnavailable => (Outcome::ModelUnavailable, "requested model unavailable"),
            Self::BillingBlocked => (Outcome::BillingBlocked, "subscription billing blocked"),
            Self::Drift | Self::WrongVersion => (Outcome::HarnessDrift, DRIFT_REASON),
            Self::UpgradeRequired => (Outcome::HarnessDrift, UPGRADE_REASON),
            // A turn reports this as a task failure; a probe that hits it is retried.
            Self::OutputCap => (Outcome::Transient, "worker printed past the output cap"),
            Self::LimitReached | Self::LimitUntil(_) => {
                (Outcome::QuotaExhausted, "worker quota exhausted")
            }
        }
    }

    pub(super) fn apply_route<'a>(
        self,
        tx: &Transaction<'_>,
        used: &Offering,
        all: impl Iterator<Item = &'a Offering>,
        now: f64,
    ) -> std::result::Result<(), StoreError> {
        let (_, reason) = self.classification();
        match self {
            Self::LimitReached | Self::LimitUntil(_) | Self::BillingBlocked => {
                let reset = match self {
                    Self::LimitUntil(t) if t as f64 > now => t as f64,
                    _ => now + 3600.,
                };
                let until = routes::exhaust(tx, &used.limit_owner, reset, now)?;
                event(
                    tx,
                    "offering_exhausted",
                    Level::Warn,
                    &[("offering", &used.id), ("limit_owner", &used.limit_owner)],
                    json!({"until":until,"window":null}),
                    now,
                )?;
            }
            Self::LoginRequired
            | Self::ModelUnavailable
            | Self::Drift
            | Self::WrongVersion
            | Self::UpgradeRequired => {
                let whole_cli = self.is_drift() || self == Self::UpgradeRequired;
                let mut seen = BTreeSet::new();
                for o in all {
                    if (o.id == used.id || (whole_cli && o.harness == used.harness))
                        && seen.insert(&o.id)
                        // One already off keeps its reason: a new CLI version turns back on
                        // only what this drift turned off.
                        && !(whole_cli && disabled(tx, &o.id)?)
                    {
                        routes::disable(
                            tx,
                            &routes::Offering {
                                id: &o.id,
                                harness: &o.harness,
                                route: &o.route,
                                model_alias: &o.model_alias,
                                model: &o.model,
                                effort: o.effort.as_deref(),
                                model_vendor: &o.model_vendor,
                                limit_owner: &o.limit_owner,
                            },
                            reason,
                            now,
                        )?;
                        event(
                            tx,
                            "offering_disabled",
                            Level::Warn,
                            &[("offering", &o.id)],
                            json!({"reason":reason}),
                            now,
                        )?;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
}

impl Engine<'_> {
    pub(super) fn worker_failure(
        &mut self,
        c: &Card,
        cards: &[Card],
        id: &str,
        used: &Offering,
        failure: WorkerFailure,
        spent: Option<&Usage>,
    ) -> Result<()> {
        let now = self.now();
        let spent = spent.map(|u| u.ledger().unwrap_or_default());
        let quota_left = failure == WorkerFailure::AgyQuotaLeft;
        let failure = failure.for_card(self.conn, &c.id, Some(id))?;
        let (outcome, reason) = failure.classification();
        let mark = EndMark {
            outcome,
            reason: Some(reason.into()),
            counts_as_failure: false,
            worker_status: None,
            blocked_reason: None,
            leaked: failure == WorkerFailure::SensitiveOutput,
            result_tree: None,
            changed: false,
            claims: Value::Null,
            at: now,
        };
        write(self.conn, |tx| {
            if quota_left {
                work::set_attempt_agy_429(tx, id, Some(true))?;
            }
            work::set_attempt_end_mark(tx, id, &json!(mark))
        })?;
        let handoff = self.end_handoff(c, id, &mark, false)?;
        let all = self
            .offerings
            .iter()
            .chain(self.verifiers)
            .chain(self.all_offerings);
        write(self.conn, |tx| {
            failure.apply_route(tx, used, all, now)?;
            let source = if failure == WorkerFailure::PolicyBlock {
                Source::PolicyBlock(&used.model_vendor, self.offerings, spent.clone())
            } else {
                Source::Worker(spent.clone())
            };
            mark.apply(tx, c, cards, id, source, handoff, now)?;
            if mark.leaked {
                // `_on_leak`: any secret in the output is a high event. Nothing else
                // follows (§6.4: the automatic answer to a leak is gone), so `registered`,
                // which keeps an offering off, stays false.
                event(
                    tx,
                    "leak_detected",
                    Level::High,
                    &[
                        ("card", &c.id),
                        ("lineage", &c.lineage_id),
                        ("attempt", id),
                        ("offering", &used.id),
                    ],
                    json!({"registered": false}),
                    now,
                )?;
            }
            Ok(())
        })?;
        Ok(())
    }
}
