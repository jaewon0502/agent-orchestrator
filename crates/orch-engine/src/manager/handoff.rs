//! Durable, untrusted feedback for the next worker (§10, DN-17, DN-31).
//! Read git before opening the transaction that changes the card state.

use orch_store::{
    StoreError, Transaction,
    read::{self, AttemptRow},
    write::kv_set,
};
use serde_json::{Value, json};

use super::engine::{Engine, Result, key};
use super::worker_status::clean_text;
use crate::gitops::WIP_PREFIX;
use crate::model::Card;
use crate::redact::redact;

pub(super) struct Handoff {
    key: String,
    data: Value,
}

impl Handoff {
    pub fn check(&mut self, report: &str, blocked: Option<&str>, claims: Option<&Value>) {
        self.data["check_report"] =
            json!(clean_text(report).chars().take(4000).collect::<String>());
        if let Some(blocked) = blocked {
            self.data["blocked_reason"] = json!(blocked);
        }
        if let Some(claims) = claims {
            let field = |name: &str| claims[name].as_str().unwrap_or_default();
            let ruled = claims["ruled_out"].as_array().cloned().unwrap_or_default();
            self.data["worker_claims"] = json!({
                "mark":"unverified", "done":field("done"), "remaining":field("remaining"),
                "caution":field("caution"), "ruled_out":ruled,
            });
        }
    }

    pub fn save(
        mut self,
        tx: &Transaction<'_>,
        reason: &str,
        now: f64,
    ) -> std::result::Result<(), StoreError> {
        let why: String = clean_text(reason).chars().take(4000).collect();
        self.data["last_outcome"]["reason"] = json!(why);
        kv_set(tx, &self.key, &self.data, now)
    }

    /// Keep what a stop does not change from the stored handoff: the checks, the verdict
    /// and check report still in force, a fix list and a merge conflict (DN-31). Without
    /// a snapshot of this attempt, the earlier one is still the work to continue from.
    pub fn carry(&mut self, prev: &Value) {
        for name in [
            "checks",
            "last_verdict",
            "check_report",
            "fix_list",
            "merge_conflict",
        ] {
            let kept = &prev[name];
            let present = match kept {
                Value::Null | Value::Bool(false) => false,
                Value::String(s) => !s.is_empty(),
                Value::Array(a) => !a.is_empty(),
                Value::Object(o) => !o.is_empty(),
                Value::Number(n) => n.as_f64() != Some(0.0),
                Value::Bool(true) => true,
            };
            if present {
                self.data[name] = kept.clone();
            }
        }
        if self.data["head_sha"].is_null() && prev["head_sha"].is_string() {
            self.data["head_sha"] = prev["head_sha"].clone();
        }
    }
}

impl Engine<'_> {
    pub(super) fn handoff(&self, card: &Card, a: &AttemptRow, outcome: &str) -> Result<Handoff> {
        let n = read::list_attempts_for_card(self.conn, &card.id)?
            .len()
            .max(1);
        let head = self
            .git
            .ref_value(&format!("{WIP_PREFIX}{}", a.id))
            .ok()
            .flatten();
        Ok(Handoff {
            key: key(card, "handoff"),
            data: json!({
                "card":card.id, "attempt":n, "head_sha":head, "checks":[],
                "last_verdict":null, "worker_claims":null,
                "spent":{"tokens_in":0,"tokens_out":0,"cache_read":0,"usd_est":"0","quota_pct":{}},
                "last_outcome":{"outcome": outcome}
            }),
        })
    }

    pub(super) fn conflict_handoff(
        &self,
        card: &Card,
        a: &AttemptRow,
        paths: &[String],
        judged_head: Option<&str>,
    ) -> Result<Handoff> {
        let mut h = self.handoff(card, a, "merge_conflict")?;
        if let Some(prev) = read::kv_get(self.conn, &h.key)?
            && prev["fix_list"]
                .as_array()
                .is_some_and(|items| !items.is_empty())
        {
            h.data["fix_list"] = prev["fix_list"].clone();
        }
        let paths = &paths[..paths.len().min(50)];
        let judged = judged_head
            .and_then(|head| self.git.tree_of(head).ok())
            .or_else(|| a.result_tree.clone());
        let diff = a
            .result_tree
            .as_deref()
            .filter(|_| !paths.is_empty())
            .and_then(|tree| {
                let own = self.git.overlay(&a.start_tree, tree, paths).ok()?;
                self.git.diff_text::<&str>(&a.start_tree, &own, &[]).ok()
            })
            .unwrap_or_default();
        let text = clean_text(&String::from_utf8_lossy(&diff));
        let mut excerpt: String = text.chars().take(6000).collect();
        let more = text.chars().count().saturating_sub(6000);
        if more > 0 {
            excerpt.push_str(&format!("\n... ({more} characters omitted)"));
        }
        h.data["merge_conflict"] = json!({
            "paths":paths.iter().map(|p|redact(p)).collect::<Vec<_>>(),
            "judged_tree":judged, "diff":excerpt,
        });
        Ok(h)
    }
}
