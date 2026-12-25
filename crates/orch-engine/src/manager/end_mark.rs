//! DN-15: persist the classification before applying it. A restart can finish
//! the same attempt without running its worker or counting a failure twice.

use orch_contract::{AttemptMode, Outcome, PremiseBroken};
use orch_store::work::{self, Finish, Usage};
use orch_store::{Connection, StoreError, Transaction, read, write::kv_set};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::attempt::INFRA_LIMIT;
use super::codec::enum_text;
use super::engine::{event, key, state};
use super::handoff::Handoff;
use super::holds::{hold, strike};
use super::worker_failure::CONTENT_REFUSED;
use super::worker_status::MissingDependency;
use crate::events::Level;
use crate::model::{Card, HoldKind};
use crate::pystr::py_prefix;
use crate::redact::redact;
use crate::router::Offering;

pub(super) const SNAPSHOT_FAILED: &str = "cannot collect result tree";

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
    /// The package change a blocked worker asks for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<MissingDependency>,
    /// What a premise review found to be wrong.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub premise: Option<PremiseBroken>,
    pub at: f64,
}

/// What made the end known. Each says what the run used: `None` when its CLI never started,
/// zeros when it started and did not say (§10).
pub(super) enum Source<'a> {
    Worker(Option<Usage<'a>>),
    PolicyBlock(&'a str, &'a [Offering], Option<Usage<'a>>),
    /// Whether the manager had recorded the run's process group.
    Restart(bool),
}

/// The counts an attempt row stores: an end with no reported usage has none, not zeros (§12).
pub(super) fn measured<'a>(used: Option<&Usage<'a>>) -> Option<Usage<'a>> {
    used.filter(|u| **u != Usage::default()).cloned()
}

/// What a run used, with its cost only when bought credits `paid` for it: the plan's own use is
/// counted in tokens (§12).
pub(super) fn priced(mut used: Usage<'_>, paid: bool) -> Usage<'_> {
    used.usd_est = used.usd_est.filter(|_| paid);
    used
}

/// §12: one ledger row per run, however it ended. Its role is the card's kind, or that of the
/// review the run was.
pub(super) fn charge(
    tx: &Transaction<'_>,
    a: &read::AttemptRow,
    usage: Usage<'_>,
    duration_s: Option<f64>,
    now: f64,
) -> Result<(), StoreError> {
    let row = work::LedgerRow {
        attempt_id: Some(&a.id),
        offering_id: &a.offering_id,
        usage,
        duration_s,
    };
    let id = work::ledger_append(tx, &row, now)?;
    if orch_store::user_version(tx)? >= 4 {
        let review = orch_store::v4::get_attempt_v4_fields(tx, &a.id)?
            .is_some_and(|f| f.mode == AttemptMode::PremiseReview.as_str());
        let role = if review { "premise" } else { &a.role };
        orch_store::v4::set_ledger_role_tag(tx, id, Some(role))?;
    }
    note_cost(tx, &a.card_id, now)
}

/// Tell once of a card that has cost far more than the others of its size (§12).
pub(super) fn note_cost(tx: &Transaction<'_>, card: &str, now: f64) -> Result<(), StoreError> {
    let Some(cost) = orch_store::slop::far_off(tx, card)? else {
        return Ok(());
    };
    let told: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM events \
             WHERE kind = 'card_cost' AND json_extract(subject_ids, '$.card') = ?1)",
        [card],
        |r| r.get(0),
    )?;
    if told {
        return Ok(());
    }
    event(
        tx,
        "card_cost",
        Level::Warn,
        &[("card", card)],
        json!({"tokens": cost.tokens as i64, "usual_tokens": cost.usual as i64}),
        now,
    )
}

impl EndMark {
    pub fn load(conn: &Connection, id: &str) -> Result<Option<Self>, StoreError> {
        match work::attempt_end_mark(conn, id) {
            Ok(Some(value)) => Ok(serde_json::from_value(value).ok()),
            Ok(None) | Err(StoreError::BadJson { .. }) => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub fn check(&self) -> bool {
        self.outcome == Outcome::Succeeded
            && self.changed
            && self.result_tree.as_ref().is_some_and(|s| !s.is_empty())
    }

    pub fn blocked(&self) -> bool {
        self.outcome == Outcome::Succeeded && self.worker_status.as_deref() == Some("blocked")
    }

    /// Whether the card now waits for the package its worker asked for (§25.5).
    pub fn waits_for_package(
        &self,
        tx: &Transaction<'_>,
        c: &Card,
        id: &str,
        now: f64,
    ) -> Result<bool, StoreError> {
        match &self.package {
            Some(wanted) => super::packages::request(tx, c, id, wanted, now),
            None => Ok(false),
        }
    }

    pub fn replayable(&self) -> bool {
        !self.leaked && (self.check() || self.blocked() || self.counts_as_failure)
    }

    /// The end, its event, the handoff and the card/strike change are one transaction.
    /// `handoff` is built from Git before the transaction (`Engine::end_handoff`); it
    /// gets the usage this end reports, which the attempt row does not hold yet (§10).
    #[allow(clippy::too_many_arguments)]
    pub fn apply(
        &self,
        tx: &Transaction<'_>,
        c: &Card,
        cards: &[Card],
        id: &str,
        source: Source<'_>,
        handoff: Option<(Handoff, String)>,
        now: f64,
    ) -> Result<(), StoreError> {
        let reason = self
            .reason
            .as_deref()
            .map(|s| py_prefix(&redact(s), 500).to_owned());
        let outcome = enum_text(&self.outcome);
        let (level, mut payload) = match source {
            // `_after_attempt`: a counted failure or a dropped leak is a warning.
            Source::Worker(_) | Source::PolicyBlock(..) => (
                if self.leaked || self.counts_as_failure {
                    Level::Warn
                } else {
                    Level::Info
                },
                json!({"outcome":outcome,"changed":self.changed}),
            ),
            Source::Restart(_) => (
                Level::Warn,
                json!({
                    "outcome":outcome, "counts":self.counts_as_failure, "recovered":true,
                    "reason":reason.as_deref().filter(|s| s.is_ascii()).map(|s| py_prefix(s, 300))
                }),
            ),
        };
        // How long a run went on that ended while no manager watched is unknown.
        let seen = !matches!(source, Source::Restart(_));
        let (used, policy) = match source {
            Source::Worker(used) => (used, None),
            Source::PolicyBlock(vendor, routes, used) => (used, Some((vendor, routes))),
            Source::Restart(started) => (started.then(Usage::default), None),
        };
        let attempt = read::get_attempt(tx, id)?;
        let paid = match &attempt {
            Some(a) => orch_store::routes::spends_credits(tx, &a.offering_id, now)?,
            None => false,
        };
        let used = used.map(|u| priced(u, paid));
        if !work::finish_attempt(
            tx,
            id,
            &Finish {
                outcome: &outcome,
                reason: reason.as_deref(),
                result_tree: self.result_tree.as_deref(),
                counts_as_failure: self.counts_as_failure,
                usage: measured(used.as_ref()),
                ended_at: now,
            },
        )? {
            return Ok(());
        }
        if seen {
            super::worker_failure::note_route(tx, &c.id, id, self, now)?;
        }
        if paid {
            payload["paid"] = true.into();
        }
        if let (Some(a), Some(usage)) = (&attempt, &used) {
            let duration = seen.then(|| (now - a.started_at).max(0.0));
            charge(tx, a, usage.clone(), duration, now)?;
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
        if let Some((mut h, why)) = handoff {
            h.spent(&used.unwrap_or_default());
            h.save(tx, &why, now)?;
        }
        if let Some((vendor, routes)) = policy {
            // Keep the refusal local to this card and model vendor. The same
            // subscription can carry models from more than one vendor.
            let mut retry = work::get_card_retry(tx, &c.id)?.unwrap_or_default();
            retry.blocked_vendors.insert(vendor.into());
            // A person's pick is not swapped for another vendor without them.
            let pin = super::claim::pinned(tx, c)?;
            if !routes.iter().any(|o| {
                pin.as_ref().is_none_or(|id| *id == o.id)
                    && !retry.blocked_vendors.contains(&o.model_vendor)
            }) {
                return hold(
                    tx,
                    c,
                    HoldKind::Infra,
                    &format!("{CONTENT_REFUSED} and no other route is left for this card"),
                    None,
                    None,
                    now,
                );
            }
            work::save_card_retry(tx, &c.id, &retry, now)?;
        }
        if !self.blocked() && !self.counts_as_failure {
            return self.infra(tx, c, id, now);
        }
        super::engine::reset_infra(tx, c, now)?;
        if self.blocked() {
            if self.waits_for_package(tx, c, id, now)? {
                return Ok(());
            }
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
            let why = reason.as_deref().unwrap_or_default();
            match &self.premise {
                Some(said) => super::premise::broken(tx, c, cards, id, said, why, now),
                None => strike(tx, c, cards, why, Some(id), None, now),
            }
        }
    }

    /// The router handles unavailable offerings separately. Transient failures
    /// also back off the card, without moving its lineage up the effort ladder.
    fn infra(&self, tx: &Transaction<'_>, c: &Card, id: &str, now: f64) -> Result<(), StoreError> {
        match self.outcome {
            Outcome::AuthInvalid
            | Outcome::QuotaExhausted
            | Outcome::ModelUnavailable
            | Outcome::BillingBlocked => return state(tx, c, "ready", now),
            Outcome::HarnessDrift => {
                let repeated = read::list_attempts_for_card(tx, &c.id)?
                    .iter()
                    .any(|a| a.id != id && a.outcome.as_deref() == Some("harness_drift"));
                if !repeated {
                    return state(tx, c, "ready", now);
                }
            }
            Outcome::Transient | Outcome::TimeoutInfra | Outcome::PolicyBlock => {}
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
    if worker.is_some_and(|(mark, _)| mark.leaked || mark.outcome == Outcome::PolicyBlock) {
        // A content refusal can move to a different vendor immediately.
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
