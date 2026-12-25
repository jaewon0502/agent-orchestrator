//! Card and lineage holds. Decide a refusal before clearing any strike or hold.

use orch_store::work::{Hold, HoldFingerprint, Strike};
use orch_store::write::kv_set;
use orch_store::{StoreError, Transaction, read, work, write};
use serde_json::{Value, json};

use super::codec::{enum_text, spec_sha256};
use super::engine::{Engine, Error, Result, event, key, state, test_ids};
use super::rules;
use crate::events::Level;
use crate::mergeq::MAIN_REF;
use crate::model::{Card, CardKind, CardState, HoldKind};
use crate::pystr::py_prefix;
use crate::redact::redact;

impl Engine<'_> {
    pub(super) fn fingerprint(
        &self,
        card: &Card,
        fallback: Option<String>,
    ) -> Result<HoldFingerprint> {
        let tree = self.git.tree_of(MAIN_REF).ok().or(fallback);
        let pin = if let Some(a) = card
            .spec
            .acceptance
            .as_ref()
            .filter(|_| card.spec.kind == CardKind::Build)
        {
            read::get_card(self.conn, &a.card)?.and_then(|c| c.acceptance_ref)
        } else {
            card.acceptance_ref.clone()
        };
        Ok(HoldFingerprint::new(
            spec_sha256(&card.spec),
            tree,
            work::policy_hash(self.conn)?,
            pin,
            work::check_images(self.conn)?,
        ))
    }

    /// Release one card or all holds on a lineage, including dependent overlap holds.
    ///
    /// # Errors
    /// A force without a note, unchanged card problem, unknown target, or a store error.
    pub fn unhold(&mut self, target: &str, force: bool, note: Option<&str>) -> Result<Vec<String>> {
        let cards = self.cards()?;
        let by_lineage = target.starts_with('L');
        let lid = if by_lineage {
            target
        } else {
            &cards
                .iter()
                .find(|c| c.id == target)
                .ok_or(Error::Invalid("unknown card"))?
                .lineage_id
        };
        let lineages = read::list_lineages(self.conn, self.repo, None)?;
        let lin = lineages
            .iter()
            .find(|l| l.id == lid)
            .ok_or(Error::Invalid("unknown lineage"))?;
        if force && note.is_none_or(|s| s.trim().is_empty()) {
            return Err(Error::NoteRequired);
        }
        let mut held = Vec::new();
        for card in cards.iter().filter(|c| c.state == CardState::Held) {
            if !by_lineage {
                if card.id == target {
                    held.push(card);
                }
            } else if card.lineage_id == lid {
                held.push(card);
            } else if let Some(Value::Array(blockers)) =
                read::kv_get(self.conn, &key(card, "hold_lineages"))?
                && blockers.iter().any(|v| v == lid)
                && !lineages.iter().any(|l| {
                    l.held
                        && l.id != lid
                        && (l.id == card.lineage_id || blockers.iter().any(|v| v == &l.id))
                })
            {
                held.push(card);
            }
        }
        if !force {
            for c in &held {
                if c.hold_kind == Some(HoldKind::CardProblem)
                    && let Some(old) = read::card_hold(self.conn, &c.id)?
                        .and_then(|h| h.fingerprint)
                        .as_ref()
                        .and_then(HoldFingerprint::from_value)
                    && old
                        .changed(&self.fingerprint(c, old.base_tree.clone())?)
                        .is_empty()
                {
                    return Err(Error::Unchanged);
                }
            }
        }
        let now = self.now();
        let released = write(self.conn, |tx| {
            if lin.held {
                work::unhold_lineage(tx, lid, now)?;
            } else {
                work::reset_strikes(tx, lid, now)?;
            }
            let mut released = Vec::new();
            for c in held {
                if work::unhold_card(tx, &c.id, None, now)? {
                    kv_set(tx, &key(c, "infra_streak"), &json!(0), now)?;
                    work::save_card_retry(tx, &c.id, &work::CardRetry::default(), now)?;
                    if read::kv_get(tx, &key(c, "hold_lineages"))?.is_some() {
                        kv_set(tx, &key(c, "hold_lineages"), &Value::Null, now)?;
                    }
                    released.push(c.id.clone());
                }
            }
            let mut ids = vec![("lineage", lid)];
            if !by_lineage {
                ids.push(("card", target));
            }
            // The current event codec accepts ASCII only. Preserve Unicode notes
            // in the log as reversible escapes, after masking sensitive values.
            let note = note.map(|s| {
                let text = redact(s);
                if text.is_ascii() {
                    text
                } else {
                    text.escape_default().to_string()
                }
            });
            let mut payload = json!({"cards":released,"note":note});
            if force {
                payload["force"] = json!(true);
            }
            event(
                tx,
                "unheld",
                if force { Level::Warn } else { Level::Info },
                &ids,
                payload,
                now,
            )?;
            Ok(released)
        })?;
        for id in &released {
            self.retry_at.remove(id);
        }
        Ok(released)
    }

    pub(super) fn hold(&mut self, c: &Card, kind: HoldKind, reason: &str) -> Result<()> {
        let fp = (kind == HoldKind::CardProblem)
            .then(|| self.fingerprint(c, None))
            .transpose()?;
        let now = self.now();
        write(self.conn, |tx| {
            hold(tx, c, kind, reason, fp.as_ref(), None, now)
        })?;
        Ok(())
    }
}

pub(super) fn hold(
    tx: &Transaction<'_>,
    c: &Card,
    kind: HoldKind,
    why: &str,
    fp: Option<&HoldFingerprint>,
    facts: Option<&Value>,
    now: f64,
) -> std::result::Result<(), StoreError> {
    let text = enum_text(&kind);
    let reason = py_prefix(&redact(why), 300).to_owned();
    if work::hold_card(
        tx,
        &c.id,
        &reason,
        &Hold {
            kind: Some(&text),
            fingerprint: fp,
            facts,
        },
        now,
    )? {
        work::save_card_retry(tx, &c.id, &work::CardRetry::default(), now)?;
        let level = if kind == HoldKind::Blocked {
            Level::Warn
        } else {
            Level::High
        };
        event(
            tx,
            "held",
            level,
            &[("card", &c.id), ("lineage", &c.lineage_id)],
            json!({"kind":text,"reason":reason.is_ascii().then_some(&reason)}),
            now,
        )?;
    }
    Ok(())
}

/// Counted failures in a row that hold a lineage (§5).
pub(super) const LIMIT: i64 = 3;

/// A counted task failure and all affected cards move in the same transaction.
pub(super) fn strike(
    tx: &Transaction<'_>,
    card: &Card,
    cards: &[Card],
    why: &str,
    attempt: Option<&str>,
    verdict: Option<&str>,
    now: f64,
) -> std::result::Result<(), StoreError> {
    let n = count(tx, card, cards, why, attempt, verdict, now)?;
    if n < LIMIT {
        return state(tx, card, "ready", now);
    }
    hold_struck(tx, (&card.id, &card.lineage_id), why, n, now)
}

/// Count a failure without moving a card, and return how many there are in a row now. What still
/// comes in for a goal the person gave up counts against nobody.
pub(super) fn count(
    tx: &Transaction<'_>,
    card: &Card,
    cards: &[Card],
    why: &str,
    attempt: Option<&str>,
    verdict: Option<&str>,
    now: f64,
) -> std::result::Result<i64, StoreError> {
    if super::cancel::cancelled(tx, &card.goal_id)? {
        return Ok(0);
    }
    let ids = if card.spec.kind == CardKind::Test && !card.spec.end_to_end {
        rules::test_card_ids(card, cards)
    } else {
        test_ids(card).to_vec()
    };
    let reason = py_prefix(&redact(why), 300).to_owned();
    super::premise::keep_handoff(tx, &card.id, attempt, now)?;
    work::add_strike(
        tx,
        &card.lineage_id,
        &Strike {
            card_id: Some(&card.id),
            test_ids: &ids,
            attempt_id: attempt,
            verdict_id: verdict,
            reason: Some(&reason),
        },
        now,
    )
}

/// Hold `lineage` after `n` failures in a row, the last of them that of `card`, with its cards
/// that have not started.
pub(super) fn hold_struck(
    tx: &Transaction<'_>,
    (card, lineage): (&str, &str),
    why: &str,
    n: i64,
    now: f64,
) -> std::result::Result<(), StoreError> {
    let reason = py_prefix(&redact(why), 300).to_owned();
    let why: String = format!("three consecutive failures: {reason}")
        .chars()
        .take(300)
        .collect();
    work::hold_lineage(tx, lineage, &why, now)?;
    let mut held = Vec::new();
    for c in read::list_cards(
        tx,
        read::CardFilter {
            lineage_id: Some(lineage),
            ..Default::default()
        },
    )? {
        if (c.id == card || matches!(c.state.as_str(), "waiting" | "ready"))
            && work::hold_card(
                tx,
                &c.id,
                &why,
                &Hold {
                    kind: Some("strikes"),
                    ..Default::default()
                },
                now,
            )?
        {
            held.push(c.id);
        }
    }
    event(
        tx,
        "held",
        Level::High,
        &[("card", card), ("lineage", lineage)],
        json!({"strikes":n,"cards":held}),
        now,
    )
}

pub(super) fn reset_answered(
    tx: &Transaction<'_>,
    card: &Card,
    cards: &[Card],
    now: f64,
) -> std::result::Result<(), StoreError> {
    let done: Vec<_> = work::open_strikes(tx, &card.lineage_id)?
        .iter()
        .filter(|s| rules::answered(card, s, cards))
        .map(|s| s.id)
        .collect();
    if !done.is_empty() {
        work::clear_strikes(tx, &card.lineage_id, &done, now)?;
    }
    Ok(())
}
