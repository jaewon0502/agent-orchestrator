//! Durable, untrusted feedback for the next worker (§10, DN-17, DN-31).
//! Read git before opening the transaction that changes the card state.

use orch_store::{
    StoreError, Transaction,
    read::{self, AttemptRow},
    work::Usage,
    write::kv_set,
};
use serde_json::{Value, json};

use super::codec::enum_text;
use super::end_mark::EndMark;
use super::engine::{Engine, Result, key};
use super::worker_status::clean_text;
use crate::gitops::WIP_PREFIX;
use crate::model::Card;
use crate::pystr::py_prefix;
use crate::redact::redact;

/// Caps on verifier text carried to the next attempt (as the reference's fix list).
const FINDINGS_MAX: usize = 20;
const FINDING_MAX_CHARS: usize = 1000;
const REPRO_MAX: usize = 5;
/// Earlier attempts kept in `history`, newest last, and the size of each summary field.
const HISTORY_MAX: usize = 3;
const HISTORY_TEXT_CHARS: usize = 200;
const HISTORY_FINDINGS: usize = 2;

/// Told to the next worker after its result was dropped for a leak (§6.4, §10).
const LEAK_HANDOFF: &str = "Secret-shaped text appeared in the output or the changed files, \
so the result was dropped. Do not print secret-shaped strings or write them to files.";

pub(super) struct Handoff {
    key: String,
    data: Value,
}

/// `usd_est` as the reference writes it: four decimals, or "0" when not known.
fn usd(usd_est: Option<f64>) -> String {
    usd_est.map_or_else(|| "0".into(), |v| format!("{v:.4}"))
}

fn short(v: &Value) -> Value {
    v.as_str().map_or(Value::Null, |s| {
        json!(s.chars().take(HISTORY_TEXT_CHARS).collect::<String>())
    })
}

/// One line of `history` from a stored handoff: what the attempt was, how it ended and
/// the first verifier findings. All text is already cleaned and redacted.
fn summary(prev: &Value) -> Value {
    let findings: Vec<Value> = prev["last_verdict"]["findings"]
        .as_array()
        .map(|items| items.iter().take(HISTORY_FINDINGS).map(short).collect())
        .unwrap_or_default();
    json!({
        "attempt":prev["attempt"], "outcome":prev["last_outcome"]["outcome"],
        "reason":short(&prev["last_outcome"]["reason"]),
        "verdict":prev["last_verdict"]["verdict"], "findings":findings,
        "check_report":short(&prev["check_report"]),
    })
}

/// The previous attempts' summaries for the next handoff: the stored history, plus the
/// stored handoff itself when it was written for an earlier attempt than `attempt`.
fn history(prev: Option<&Value>, attempt: usize) -> Vec<Value> {
    let Some(prev) = prev.filter(|p| p.is_object()) else {
        return Vec::new();
    };
    let mut out = prev["history"].as_array().cloned().unwrap_or_default();
    let earlier = prev["attempt"]
        .as_u64()
        .is_some_and(|n| usize::try_from(n).is_ok_and(|n| n < attempt));
    if earlier && !prev["last_outcome"]["outcome"].is_null() {
        out.push(summary(prev));
    }
    let drop = out.len().saturating_sub(HISTORY_MAX);
    out.drain(..drop);
    out
}

impl Handoff {
    pub fn check(&mut self, report: &str, blocked: Option<&str>, claims: Option<&Value>) {
        self.data["check_report"] = json!(py_prefix(&clean_text(report), 4000));
        if let Some(blocked) = blocked {
            self.data["blocked_reason"] = json!(blocked);
        }
        if let Some(claims) = claims {
            self.claims(claims);
        }
    }

    /// The worker's own words, marked unverified (§10).
    pub fn claims(&mut self, claims: &Value) {
        let field = |name: &str| claims[name].as_str().unwrap_or_default();
        let ruled = claims["ruled_out"].as_array().cloned().unwrap_or_default();
        self.data["worker_claims"] = json!({
            "mark":"unverified", "done":field("done"), "remaining":field("remaining"),
            "caution":field("caution"), "ruled_out":ruled,
        });
    }

    /// The verifier's decision on the attempt, in the §10 shape: finding texts and repro
    /// tests. They are reviewer text and reach the worker only inside the untrusted block.
    pub fn verdict(&mut self, verdict: &str, findings: &[Value], repro_tests: &[String]) {
        let cut = |s: &str| {
            clean_text(&redact(s))
                .chars()
                .take(FINDING_MAX_CHARS)
                .collect()
        };
        let texts: Vec<String> = findings
            .iter()
            .filter_map(|f| f["text"].as_str())
            .take(FINDINGS_MAX)
            .map(cut)
            .collect();
        let repro: Vec<String> = repro_tests.iter().take(REPRO_MAX).map(|t| cut(t)).collect();
        self.data["last_verdict"] =
            json!({"verdict":verdict, "findings":texts, "repro_tests":repro});
    }

    /// The usage of the attempt when its row does not hold it yet (before it is finished).
    pub fn spent(&mut self, usage: &Usage<'_>) {
        self.data["spent"]["tokens_in"] = json!(usage.tokens_in);
        self.data["spent"]["tokens_out"] = json!(usage.tokens_out);
        self.data["spent"]["cache_read"] = json!(usage.cache_read_tokens);
        self.data["spent"]["usd_est"] = json!(usd(usage.usd_est));
    }

    pub fn save(
        mut self,
        tx: &Transaction<'_>,
        reason: &str,
        now: f64,
    ) -> std::result::Result<(), StoreError> {
        let why = py_prefix(&clean_text(reason), 4000).to_owned();
        self.data["last_outcome"]["reason"] = json!(why);
        kv_set(tx, &self.key, &self.data, now)
    }

    /// Keep what a stop does not change from the stored handoff: the checks, the verdict
    /// and check report still in force, a fix list and a merge conflict (DN-31). Without
    /// a snapshot of this attempt, the earlier one is still the work to continue from.
    pub fn carry(&mut self, prev: &Value) {
        self.keep(prev);
        self.earlier_head(prev);
    }

    /// The facts of `carry` without the earlier snapshot, as `_carry_handoff` in the
    /// reference.
    pub fn keep(&mut self, prev: &Value) {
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
    }

    fn earlier_head(&mut self, prev: &Value) {
        if self.data["head_sha"].is_null() && prev["head_sha"].is_string() {
            self.data["head_sha"] = prev["head_sha"].clone();
        }
    }
}

impl Engine<'_> {
    pub(super) fn handoff(&self, card: &Card, a: &AttemptRow, outcome: &str) -> Result<Handoff> {
        let mut h = self.attempt_handoff(card, &a.id, outcome)?;
        h.data["spent"] = json!({
            "tokens_in":a.tokens_in, "tokens_out":a.tokens_out,
            "cache_read":a.cache_read_tokens, "usd_est":usd(a.usd_est), "quota_pct":{}
        });
        Ok(h)
    }

    fn attempt_handoff(&self, card: &Card, id: &str, outcome: &str) -> Result<Handoff> {
        let n = read::list_attempts_for_card(self.conn, &card.id)?
            .len()
            .max(1);
        let head = self
            .git
            .ref_value(&format!("{WIP_PREFIX}{id}"))
            .ok()
            .flatten();
        let key = key(card, "handoff");
        let prev = read::kv_get(self.conn, &key)?;
        let mut data = json!({
            "card":card.id, "attempt":n, "head_sha":head, "checks":[],
            "last_verdict":null, "worker_claims":null,
            "spent":{"tokens_in":0,"tokens_out":0,"cache_read":0,"usd_est":"0","quota_pct":{}},
            "last_outcome":{"outcome": outcome}
        });
        let past = history(prev.as_ref(), n);
        if !past.is_empty() {
            data["history"] = json!(past);
        }
        Ok(Handoff { key, data })
    }

    /// The handoff an ended attempt leaves when it goes neither to checks nor to a
    /// blocked hold: a counted failure, an infrastructure outcome or a dropped result
    /// (`_after_attempt` and `_recover_marked` in the reference). `recovered` names
    /// the earlier snapshot when this attempt has no result tree. Read git before the
    /// transaction that applies the mark.
    pub(super) fn end_handoff(
        &self,
        card: &Card,
        id: &str,
        mark: &EndMark,
        recovered: bool,
    ) -> Result<Option<(Handoff, String)>> {
        if mark.check() || mark.blocked() {
            return Ok(None);
        }
        let mut h = self.attempt_handoff(card, id, &enum_text(&mark.outcome))?;
        let prev = read::kv_get(self.conn, &h.key)?.unwrap_or(Value::Null);
        if mark.leaked {
            // The dropped result is never pointed at and the worker's words may hold
            // the secret (§6.4).
            h.data["head_sha"] = Value::Null;
            h.keep(&prev);
            return Ok(Some((h, LEAK_HANDOFF.into())));
        }
        if !mark.claims.is_null() {
            h.claims(&mark.claims);
        }
        if recovered {
            if mark.result_tree.is_none() {
                h.data["head_sha"] = Value::Null;
            }
            h.earlier_head(&prev);
        }
        Ok(Some((h, mark.reason.clone().unwrap_or_default())))
    }

    /// The handoff of an attempt a restart superseded with a usable snapshot
    /// (`_save_restart_seed` in the reference).
    pub(super) fn restart_handoff(&self, card: &Card, id: &str) -> Result<Handoff> {
        let mut h = self.attempt_handoff(card, id, "superseded")?;
        if let Some(prev) = read::kv_get(self.conn, &h.key)? {
            h.keep(&prev);
        }
        Ok(h)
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
        let mut excerpt = py_prefix(&text, 6000).to_owned();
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
