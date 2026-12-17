//! Apply worker refusals and router actions in the attempt's closing transaction.

use std::collections::BTreeSet;

use orch_contract::Outcome;
use orch_store::{StoreError, Transaction, routes, work, write};
use serde_json::{Value, json};

use super::end_mark::{EndMark, SNAPSHOT_FAILED, Source};
use super::engine::{Engine, Result, event};
use super::ports::WorkerFailure;
use crate::events::Level;
use crate::model::Card;
use crate::router::Offering;

impl WorkerFailure {
    fn classification(self) -> (Outcome, &'static str) {
        match self {
            Self::Transient => (Outcome::Transient, "temporary worker failure"),
            Self::Snapshot => (Outcome::Transient, SNAPSHOT_FAILED),
            Self::SensitiveOutput => (Outcome::Transient, "sensitive output discarded"),
            Self::Unverified => (Outcome::VerifierError, "judge pass left cut files unread"),
            Self::PassWithHigh => (Outcome::VerifierError, "judge pass listed a high finding"),
            Self::Timeout => (Outcome::TimeoutInfra, "worker timed out"),
            Self::LoginRequired => (Outcome::AuthInvalid, "worker login required"),
            Self::Drift => (Outcome::HarnessDrift, "unexpected CLI behavior"),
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
            Self::LimitReached | Self::LimitUntil(_) => {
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
            Self::LoginRequired | Self::Drift => {
                let mut seen = BTreeSet::new();
                for o in all {
                    if (o.id == used.id || (self == Self::Drift && o.harness == used.harness))
                        && seen.insert(&o.id)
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
    ) -> Result<()> {
        let now = self.now();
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
            mark.apply(
                tx,
                c,
                cards,
                id,
                Source::Worker(work::Usage::default()),
                handoff,
                now,
            )?;
            if mark.leaked {
                // `_on_leak`: any secret in the output is a high event. The engine
                // registers no credential values, so `registered` is always false
                // here and the offering stays on.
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
