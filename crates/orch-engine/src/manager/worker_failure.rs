//! Apply worker refusals and router actions in the attempt's closing transaction.

use std::collections::BTreeSet;

use orch_contract::Outcome;
use orch_store::{StoreError, Transaction, read, routes, work, write};
use serde_json::{Value, json};

use super::cli::Usage;
use super::end_mark::{EndMark, SNAPSHOT_FAILED, Source};
use super::engine::{Engine, Result, event};
use super::ports::WorkerFailure;
use crate::events::Level;
use crate::hold_actions::{DRIFT_REASON, LOGIN_REASON, UPGRADE_REASON, leak_disabled, turn_on};
use crate::model::Card;
use crate::router::Offering;

/// The reason of an offering that refused the content of several cards in a row (§4.4).
pub const REFUSED_REASON: &str = "the provider refused the content of several cards";
/// The reason of an offering whose model the provider does not have for this account (§4.4).
pub(crate) const MODEL_GONE_REASON: &str = "requested model unavailable";
/// What an attempt or a hold says when the provider would not work on the content of the card.
pub(crate) const CONTENT_REFUSED: &str = "provider refused the content";
/// A 429 while the plan has something left: the content is suspected, not the route (§4.4).
const QUOTA_LEFT: &str = "agy 429 with quota left";

fn disabled(tx: &Transaction<'_>, offering: &str) -> std::result::Result<bool, StoreError> {
    Ok(tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM offerings WHERE id = ?1 AND disabled = 1)",
        [offering],
        |r| r.get(0),
    )?)
}

/// Try the routes again that had no login or no model. A person logs in or gets the model back
/// outside orch, and only a new start of the manager tells it so. A route that still fails is
/// turned off again by its first turn. One turned off for CLI drift stays off: the same CLI
/// would drift again. So does one that is off after a leak: it waits for the person.
pub(super) fn retry_routes(tx: &Transaction<'_>, now: f64) -> std::result::Result<(), StoreError> {
    for failure in [
        WorkerFailure::LoginRequired,
        WorkerFailure::ModelUnavailable,
    ] {
        for id in routes::off_for(tx, failure.classification().1)? {
            if !leak_disabled(tx, &id)? {
                turn_on(tx, &id, "manager started", now)?;
            }
        }
    }
    Ok(())
}

/// §5: what the end of an attempt says of its route, whichever card it was. Infra failures on
/// several cards in a row rest the route, content refusals switch the offering off (§4.4); an
/// attempt it carried through ends both streaks. A leak, a result the manager could not
/// collect and the first 429 of a card with quota left say nothing of it.
pub(super) fn note_route(
    tx: &Transaction<'_>,
    card: &str,
    attempt: &str,
    mark: &EndMark,
    now: f64,
) -> std::result::Result<(), StoreError> {
    let Some(a) = read::get_attempt(tx, attempt)? else {
        return Ok(());
    };
    match mark.outcome {
        Outcome::Transient | Outcome::TimeoutInfra
            if !mark.leaked
                && !matches!(mark.reason.as_deref(), Some(SNAPSHOT_FAILED | QUOTA_LEFT)) =>
        {
            if let Some(until) = routes::infra_failed(tx, &a.offering_id, card, now)? {
                event(
                    tx,
                    "offering_disabled",
                    Level::Warn,
                    &[("offering", &a.offering_id)],
                    json!({"reason":"infrastructure failures on several cards","until":until}),
                    now,
                )?;
            }
            Ok(())
        }
        Outcome::PolicyBlock
            if routes::content_refused(tx, &a.offering_id, card, REFUSED_REASON, now)? =>
        {
            event(
                tx,
                "offering_disabled",
                Level::High,
                &[("offering", &a.offering_id)],
                json!({"reason":REFUSED_REASON}),
                now,
            )
        }
        Outcome::Succeeded | Outcome::TaskFail => routes::worked(tx, &a.offering_id),
        _ => Ok(()),
    }
}

/// A call of `used` runs on bought credits past `limit` (§12): its account counts as used
/// up, so that new work goes elsewhere first. Told once until the reset.
pub(super) fn note_credits<'a>(
    conn: &mut orch_store::Connection,
    limit: WorkerFailure,
    used: &Offering,
    all: impl Iterator<Item = &'a Offering>,
    now: f64,
) -> Result<()> {
    if routes::unavailable(conn, now)?.on_credits(&used.limit_owner, &used.model) {
        return Ok(());
    }
    write(conn, |tx| {
        let mut facts = limit.exhaust(tx, used, all, now)?;
        facts["paid"] = true.into();
        routes::note_credits(tx, &used.limit_owner, true, now)?;
        exhausted(tx, used, facts, now)
    })?;
    Ok(())
}

fn exhausted(
    tx: &Transaction<'_>,
    used: &Offering,
    facts: Value,
    now: f64,
) -> std::result::Result<(), StoreError> {
    event(
        tx,
        "offering_exhausted",
        Level::Warn,
        &[("offering", &used.id), ("limit_owner", &used.limit_owner)],
        facts,
        now,
    )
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

    pub(super) fn classification(self) -> (Outcome, &'static str) {
        match self {
            Self::Transient => (Outcome::Transient, "temporary worker failure"),
            Self::AgyQuotaLeft => (Outcome::Transient, QUOTA_LEFT),
            Self::PolicyBlock => (Outcome::PolicyBlock, CONTENT_REFUSED),
            Self::Snapshot => (Outcome::Transient, SNAPSHOT_FAILED),
            Self::SensitiveOutput => (Outcome::Transient, "sensitive output discarded"),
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
            Self::SeatBusy => (Outcome::Transient, "every login home is in use"),
            Self::LoginRequired => (Outcome::AuthInvalid, LOGIN_REASON),
            Self::ModelUnavailable => (Outcome::ModelUnavailable, MODEL_GONE_REASON),
            Self::BillingBlocked => (Outcome::BillingBlocked, "subscription billing blocked"),
            Self::Drift | Self::WrongVersion => (Outcome::HarnessDrift, DRIFT_REASON),
            Self::UpgradeRequired => (Outcome::HarnessDrift, UPGRADE_REASON),
            // A turn reports this as a task failure; a probe that hits it is retried.
            Self::OutputCap => (Outcome::Transient, "worker printed past the output cap"),
            Self::LimitReached | Self::LimitUntil(_) | Self::ModelLimit(..) => {
                (Outcome::QuotaExhausted, "worker quota exhausted")
            }
        }
    }

    /// Switch off what the limit covers until its reset. Returns the facts of its event.
    fn exhaust<'a>(
        self,
        tx: &Transaction<'_>,
        used: &Offering,
        all: impl Iterator<Item = &'a Offering>,
        now: f64,
    ) -> std::result::Result<Value, StoreError> {
        let known = match self {
            Self::LimitUntil(t) | Self::ModelLimit(_, Some(t)) => Some(t as f64),
            _ => None,
        };
        let known = known.filter(|t| *t > now);
        // A whole second, so that the note of a guess holds the time in the table.
        let reset = known.unwrap_or_else(|| (now + 3600.).ceil());
        let owner = &used.limit_owner;
        let window = match &self {
            Self::ModelLimit(window, _) if window.covers(used) => Some(window.as_str()),
            _ => None,
        };
        let until = match (self, window) {
            (Self::ModelLimit(covered, _), Some(window)) => {
                let models: BTreeSet<_> = all
                    .filter(|o| o.limit_owner == *owner && covered.covers(o))
                    .map(|o| o.model.clone())
                    .chain([used.model.clone()])
                    .collect();
                routes::exhaust_models(tx, owner, window, models, reset, now)?
            }
            _ => routes::exhaust(tx, owner, "", reset, now)?,
        };
        if known.is_none() && until == reset {
            routes::note_guess(tx, owner, window.unwrap_or_default(), until, now)?;
        }
        Ok(json!({"until": until, "window": window}))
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
            Self::LimitReached
            | Self::LimitUntil(_)
            | Self::ModelLimit(..)
            | Self::BillingBlocked => {
                let limit = self.exhaust(tx, used, all, now)?;
                // Refused all the same: whatever credits it had are of no use.
                routes::note_credits(tx, &used.limit_owner, false, now)?;
                exhausted(tx, used, limit, now)?;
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
                        // One already off keeps its reason, which says what turns it on again:
                        // the person, the login or a new CLI version.
                        && !disabled(tx, &o.id)?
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
            package: None,
            premise: None,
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
            let source = if failure == WorkerFailure::PolicyBlock {
                Source::PolicyBlock(&used.model_vendor, self.offerings, spent.clone())
            } else {
                Source::Worker(spent.clone())
            };
            mark.apply(tx, c, cards, id, source, handoff, now)?;
            // After the end, which still sees the credits that this limit forgets.
            failure.apply_route(tx, used, all, now)?;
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
