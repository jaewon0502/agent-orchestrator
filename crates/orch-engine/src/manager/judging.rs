//! Keep a verdict tied to the exact diff, including when main moved and the
//! queue sent a candidate back for a fresh judgment.

use orch_store::read::{self, AttemptRow};
use orch_store::work::{self, NewVerdict};
use orch_store::{write, write::kv_set};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::engine::{Engine, Error, LOCK, Result, event, key, last_success, state};
use super::holds::{reset_answered, strike};
use super::ports::Review;
use super::rules;
use crate::acceptance::{self, PinError, PinInput};
use crate::events::Level;
use crate::gitops::{WIP_PREFIX, content_id};
use crate::mergeq;
use crate::model::{Card, CardKind, CardState, HoldKind};
use crate::router::{self, Diversity};

struct Target {
    head: String,
    from: String,
    tree: String,
    patch_id: String,
    diff: Vec<u8>,
    cid: String,
}

impl Engine<'_> {
    pub(super) fn dispatch_judges(&mut self) -> Result<bool> {
        let cards = self.cards()?;
        let mut changed = false;
        for card in cards.iter().filter(|c| c.state == CardState::Judging) {
            if !self.due(&card.id) {
                continue;
            }
            let Some(att) = last_success(self.conn, &card.id)? else {
                let now = self.now();
                write(self.conn, |tx| state(tx, card, "ready", now))?;
                changed = true;
                continue;
            };
            let globs = if card.spec.kind == CardKind::Build {
                match self.pins(card, &cards) {
                    Ok(Some((full, _))) => full.paths,
                    _ => {
                        self.hold(
                            card,
                            HoldKind::Infra,
                            "cannot verify pinned tests for judgment",
                        )?;
                        changed = true;
                        continue;
                    }
                }
            } else {
                vec![]
            };
            let target = self.target(card, &att, &globs)?;
            changed |= self.review(card, &cards, &att, &target)?;
        }
        Ok(changed)
    }

    fn target(&self, c: &Card, a: &AttemptRow, globs: &[String]) -> Result<Target> {
        let (from, tree, head, patch_id) =
            if let Some(Value::Object(t)) = read::kv_get(self.conn, &key(c, "judge_target"))? {
                let get = |k: &str| {
                    t.get(k)
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .ok_or(Error::Invalid("incomplete judge target"))
                };
                (
                    get("from_tree")?,
                    get("tree")?,
                    get("head")?,
                    get("patch_id")?,
                )
            } else {
                let tree = a
                    .result_tree
                    .clone()
                    .ok_or(Error::Invalid("missing result tree"))?;
                let head = self
                    .git
                    .ref_value(&format!("{WIP_PREFIX}{}", a.id))?
                    .unwrap_or_else(|| tree.clone());
                let (patch, _) =
                    mergeq::verdict_patch_id(self.git, &a.start_tree, &tree, globs, Some(LOCK))?;
                (a.start_tree.clone(), tree, head, patch)
            };
        let diff = self.git.diff_text(&from, &tree, globs)?;
        let cid = content_id(&diff);
        Ok(Target {
            head,
            from,
            tree,
            patch_id,
            diff,
            cid,
        })
    }

    fn review(&mut self, c: &Card, cards: &[Card], a: &AttemptRow, t: &Target) -> Result<bool> {
        let Some(builder) = self.offerings.iter().find(|o| o.id == a.offering_id) else {
            return Ok(false);
        };
        let mut builds = vec![(builder.model_vendor.as_str(), builder.model.as_str())];
        if let Some(m) = a.served_model.as_deref().filter(|m| !m.is_empty()) {
            builds.push((&builder.model_vendor, m));
        }
        // A route which actually served the builder's model cannot try the
        // same candidate again. Another verifier may still be available.
        let prior = work::verdicts_by_patch_id(self.conn, &c.id, &t.patch_id, Some(&t.cid))?;
        // A durable test PASS survives a lock timeout or a restart before the
        // pin and card state were committed. Retry only the pin, never the judge.
        if c.spec.kind == CardKind::Test
            && let Some(pass) = prior.iter().rev().find(|r| {
                r.attempt_id == a.id
                    && r.head_sha == t.head
                    && r.verdict == "PASS"
                    && r.diversity != "same_model_fresh"
            })
        {
            self.pin_pass(c, cards, a, t, &pass.id)?;
            return Ok(true);
        }
        let available = self.verifiers.iter().filter(|o| {
            self.available(o)
                && !prior.iter().any(|r| {
                    r.attempt_id == a.id
                        && r.head_sha == t.head
                        && r.diversity == "same_model_fresh"
                        && r.verifier_offering == o.id
                })
        });
        let Some((o, rank)) = router::select_verify(available, &builds) else {
            return Ok(false);
        };
        if rank == Diversity::SameModelFresh {
            return Ok(false);
        }
        let goal = read::get_goal(self.conn, &c.goal_id)?.ok_or(Error::Invalid("missing goal"))?;
        let v = self.ports.judge.judge(Review {
            git: self.git,
            card: c,
            goal_prompt: &goal.prompt,
            attempt_id: &a.id,
            offering: o,
            from_tree: &t.from,
            tree: &t.tree,
            diff: &t.diff,
        });
        let served = v
            .served_model
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(&o.model);
        let mut vendors = self
            .verifiers
            .iter()
            .chain(self.offerings)
            .filter(|x| !x.model.is_empty() && router::same_model(&x.model, served))
            .map(|x| x.model_vendor.as_str());
        let vendor = if v.served_model.as_deref().is_none_or(str::is_empty) {
            o.model_vendor.as_str()
        } else {
            // An unknown or ambiguous vendor cannot claim cross-vendor review.
            vendors
                .next()
                .filter(|v| vendors.all(|other| other == *v))
                .unwrap_or("")
        };
        let diversity = router::least_diversity(&builds, (vendor, served))
            .ok_or(Error::Invalid("missing worker identity"))?;
        let now = self.now();
        let digest: String = Sha256::digest(&t.diff)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let verdict = NewVerdict {
            card_id: &c.id,
            attempt_id: &a.id,
            head_sha: &t.head,
            patch_id: &t.patch_id,
            diff_sha256: &digest,
            verifier_offering: &o.id,
            served_model: v.served_model.as_deref(),
            diversity: diversity.as_str(),
            rubric_version: "default",
            verdict: if v.pass { "PASS" } else { "FAIL" },
            findings: &[],
            repro_tests: &[],
            cost_usd: None,
            content_id: Some(&t.cid),
        };
        let id = write(self.conn, |tx| {
            let id = work::insert_verdict(tx, &verdict, now)?;
            event(
                tx,
                "verdict",
                if v.pass { Level::Info } else { Level::Warn },
                &[("card", &c.id), ("attempt", &a.id), ("verdict", &id)],
                json!({"verdict":verdict.verdict,"diversity":verdict.diversity}),
                now,
            )?;
            if !v.pass {
                kv_set(tx, &key(c, "judge_target"), &Value::Null, now)?;
                strike(
                    tx,
                    c,
                    cards,
                    "verifier failed the change",
                    Some(&a.id),
                    Some(&id),
                    now,
                )?;
            } else if diversity != Diversity::SameModelFresh && c.spec.kind != CardKind::Test {
                kv_set(tx, &key(c, "judge_target"), &Value::Null, now)?;
                work::enqueue_merge(tx, &c.repo_id, &c.id, Some(&t.patch_id), now)?;
                state(tx, c, "queued", now)?;
            }
            Ok(id)
        })?;
        if v.pass && c.spec.kind == CardKind::Test && diversity != Diversity::SameModelFresh {
            self.pin_pass(c, cards, a, t, &id)?;
        }
        Ok(true)
    }

    fn pin_pass(
        &mut self,
        c: &Card,
        cards: &[Card],
        a: &AttemptRow,
        t: &Target,
        verdict: &str,
    ) -> Result<()> {
        let now = self.now();
        if !t.patch_id.is_empty()
            && let Some(fail) =
                work::lineage_fails_by_patch_id(self.conn, &c.id, &t.patch_id, Some(&t.cid))?.last()
        {
            write(self.conn, |tx| {
                strike(
                    tx,
                    c,
                    cards,
                    "cannot pin tests with a failed verdict",
                    Some(&a.id),
                    Some(&fail.id),
                    now,
                )
            })?;
            return Ok(());
        }
        let input = PinInput {
            card_id: &c.id,
            base_commit: &a.base_sha,
            test_result_tree: &t.tree,
            acceptance_paths: &rules::test_card_paths(c, cards),
            lock: Some(LOCK),
        };
        match acceptance::pin(self.git, &input) {
            Ok(pin) => write(self.conn, |tx| {
                work::set_acceptance(tx, &c.id, &pin.git_ref, &pin.hashes_record(), now)?;
                reset_answered(tx, c, cards, now)?;
                state(tx, c, "pinned", now)
            })?,
            Err(PinError::Canonical(_) | PinError::Lock(_)) => {
                self.retry_at.insert(c.id.clone(), now + 60.0);
            }
            Err(e) => write(self.conn, |tx| {
                strike(
                    tx,
                    c,
                    cards,
                    &format!("cannot pin acceptance: {e}"),
                    Some(&a.id),
                    Some(verdict),
                    now,
                )
            })?,
        }
        Ok(())
    }
}
