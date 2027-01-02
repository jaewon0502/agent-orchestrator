//! Durable, untrusted feedback for the next worker (§10, DN-17, DN-31).
//! Read git before opening the transaction that changes the card state.

use orch_store::{
    StoreError, Transaction,
    read::{self, AttemptRow},
    work::Usage,
    write::kv_set,
};
use serde_json::{Value, json};

use super::checker::Tests;
use super::codec::enum_text;
use super::end_mark::EndMark;
use super::engine::{Engine, Result, key};
use super::repro::Counterexample;
use super::worker_status::clean_text;
use crate::criteria::DoneCriterion;
use crate::gitops::{NumStat, WIP_PREFIX, glob_text};
use crate::model::{Card, CardKind};
use crate::pystr::py_prefix;
use crate::redact::{redact, redact_obj};

/// Caps on verifier text carried to the next attempt.
const FINDINGS_MAX: usize = 20;
const FINDING_MAX_CHARS: usize = 1000;
const REPRO_MAX: usize = 5;
/// Earlier attempts kept in `history`, newest last, and the size of each summary field.
const HISTORY_MAX: usize = 3;
const HISTORY_TEXT_CHARS: usize = 200;
const HISTORY_FINDINGS: usize = 2;
/// Caps on one entry of `checks`: the reason, and the required test ids and commands.
const DETAIL_MAX_CHARS: usize = 1000;
pub(super) const NAMES_MAX: usize = 20;
const NAME_MAX_CHARS: usize = 200;
/// Why required tests did not run, in the manager's own words.
const NOT_LOADED: &str = "A test file could not be loaded, so not every test ran.";
/// `last_outcome.reason` of a fix a person made by hand.
const HAND_BACK: &str = "A person changed the files by hand and handed them in.";
/// `checks[].at` of the re-check just before a merge; the other is the attempt's own check.
pub(super) const RECHECK: &str = "recheck before merge";

/// Told to the next worker after its result was dropped for a leak (§6.4, §10).
const LEAK_HANDOFF: &str = "Secret-shaped text appeared in the output or the changed files, \
so the result was dropped. Do not print secret-shaped strings or write them to files.";

pub(super) struct Handoff {
    key: String,
    data: Value,
    /// What a failed check would have run, kept until the failure is known.
    attempt: String,
    card_commands: Vec<String>,
    full_command: Option<String>,
    required: Vec<String>,
    /// What this attempt's failed check said about tests.
    failing: Tests,
    /// `check` was called: `save` looks up whether this attempt's check failed.
    checked: bool,
}

/// One failed check as the next worker reads it. The reason and the names are cleaned
/// here and redacted with the rest of the handoff.
pub(super) struct Failed<'a> {
    pub at: &'a str,
    /// "implementation", "card_or_test" or "environment".
    pub cause: &'a str,
    pub stage: Option<&'a str>,
    pub failures: usize,
    pub detail: &'a str,
    /// The tree the worker submitted: what tells a repeated change from a new one.
    pub tree: Option<&'a str>,
    /// What it says about tests. A red check's at fault did not fail as they had to.
    pub tests: &'a Tests,
}

fn command(c: &DoneCriterion) -> String {
    clean_text(&redact(&c.argv.join(" ")))
        .chars()
        .take(DETAIL_MAX_CHARS)
        .collect()
}

/// `usd_est` as the reference writes it: four decimals, or "0" when not known. A cost that
/// is not a finite number is not known either, so the handoff never says "NaN" or "inf".
fn usd(usd_est: Option<f64>) -> String {
    usd_est
        .filter(|v| v.is_finite())
        .map_or_else(|| "0".into(), |v| format!("{v:.4}"))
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
    let mut line = json!({
        "attempt":prev["attempt"], "outcome":prev["last_outcome"]["outcome"],
        "reason":short(&prev["last_outcome"]["reason"]),
        "verdict":prev["last_verdict"]["verdict"], "findings":findings,
        "check_report":short(&prev["check_report"]),
    });
    if prev["human_change"].is_object() {
        line["human_change"] = prev["human_change"].clone();
    }
    line
}

/// The names of tests as they are kept: no secret, and none too long.
pub(super) fn names(ids: &[String]) -> Vec<String> {
    let name = |id: &String| {
        clean_text(&redact(id))
            .chars()
            .take(NAME_MAX_CHARS)
            .collect()
    };
    ids.iter().map(name).collect()
}

/// A person handed back the card's last attempt, made by hand (§25.5). The stored handoff
/// told of the attempts before it in the words of their workers and judges. The next worker
/// gets what git counts in the person's change and the person's own `note` instead, and no
/// snapshot from before it.
pub(crate) fn hand_back(
    tx: &Transaction<'_>,
    card_id: &str,
    change: &[NumStat],
    note: Option<&str>,
    now: f64,
) -> std::result::Result<(), StoreError> {
    let n = read::list_attempts_for_card(tx, card_id)?.len();
    let paths: Vec<Value> = change
        .iter()
        .take(NAMES_MAX)
        .map(|s| {
            let path: String = clean_text(&glob_text(&s.path))
                .chars()
                .take(NAME_MAX_CHARS)
                .collect();
            json!({"path":path, "added":s.added, "deleted":s.deleted})
        })
        .collect();
    let mut stats = json!({
        "files":change.len(),
        "added":change.iter().filter_map(|s| s.added).sum::<u64>(),
        "deleted":change.iter().filter_map(|s| s.deleted).sum::<u64>(),
        "paths":paths,
    });
    if change.len() > NAMES_MAX {
        stats["paths_left_out"] = json!(change.len() - NAMES_MAX);
    }
    if let Some(note) = note {
        stats["note"] = json!(note);
    }
    let data = json!({
        "card":card_id, "attempt":n, "human_change":stats,
        "last_outcome":{"outcome":"succeeded", "reason":HAND_BACK},
    });
    kv_set(
        tx,
        &format!("card:{card_id}:handoff"),
        &redact_obj(&data),
        now,
    )?;
    kv_set(
        tx,
        &format!("card:{card_id}:resume_seed"),
        &Value::Null,
        now,
    )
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

/// The numbered `fix_list` of a conditional pass (§8.5). Its worker gets it in the handoff,
/// and the judge of the fix gets the same numbers. The path and the text are a judge's.
pub(super) fn fix_list(findings: &[Value]) -> Vec<Value> {
    findings
        .iter()
        .take(FINDINGS_MAX)
        .enumerate()
        .map(|(i, f)| {
            json!({
                "id":i + 1, "path":f["path"], "severity":f["severity"],
                "text":finding_text(f["text"].as_str().unwrap_or_default()),
            })
        })
        .collect()
}

fn finding_text(text: &str) -> String {
    clean_text(&redact(text))
        .chars()
        .take(FINDING_MAX_CHARS)
        .collect()
}

impl Handoff {
    /// Record why a check failed. The same failure as in the stored handoff names the
    /// first attempt that had it, so the next worker does not repeat that change.
    pub fn failed(&mut self, failed: &Failed<'_>, prev: Option<&Value>) {
        let detail: String = clean_text(&redact(failed.detail))
            .chars()
            .take(DETAIL_MAX_CHARS)
            .collect();
        let mut entry = json!({
            "at":failed.at, "cause":failed.cause, "detail":detail,
            "attempt":self.data["attempt"],
        });
        if let Some(tree) = failed.tree {
            entry["tree"] = json!(tree);
        }
        if let Some(stage) = failed.stage {
            entry["stage"] = json!(stage);
        }
        if failed.failures > 0 {
            entry["failures"] = json!(failed.failures);
        }
        let mut commands = Vec::new();
        // An unknown stage names everything the check was to run.
        if !matches!(failed.stage, Some("full_test" | "nonexec")) {
            commands.extend(self.card_commands.iter().cloned());
        }
        if !matches!(failed.stage, Some("acceptance" | "red_check" | "nonexec")) {
            commands.extend(self.full_command.clone());
        }
        let named = if failed.stage == Some("red_check") {
            "not_red"
        } else {
            "failed"
        };
        let at_fault = names(&failed.tests.at_fault);
        let not_run = names(&failed.tests.not_run);
        if failed.tests.load_error {
            entry["not_run_why"] = json!(NOT_LOADED);
        }
        for (name, all) in [
            ("commands", &commands),
            ("required_tests", &self.required),
            (named, &at_fault),
            ("not_run", &not_run),
        ] {
            if all.is_empty() {
                continue;
            }
            entry[name] = json!(all.iter().take(NAMES_MAX).collect::<Vec<_>>());
            if all.len() > NAMES_MAX {
                entry[format!("{name}_left_out")] = json!(all.len() - NAMES_MAX);
            }
        }
        if let Some(prev) = prev
            && prev["attempt"].as_u64() < self.data["attempt"].as_u64()
        {
            // The stage, count and message do not name the failing tests: only the same
            // submitted change failing the same way is known to repeat.
            let before = &prev["checks"][0];
            if failed.tree.is_some()
                && [
                    "at",
                    "cause",
                    "stage",
                    "failures",
                    "detail",
                    "tree",
                    "failed",
                    "not_red",
                    "not_run",
                    "not_run_why",
                ]
                .iter()
                .all(|k| before[k] == entry[k])
            {
                let first = before["same_change_as_attempt"]
                    .as_u64()
                    .or_else(|| before["attempt"].as_u64());
                entry["same_change_as_attempt"] = json!(first);
            }
        }
        self.data["checks"] = json!([entry]);
    }

    /// What the check that `check` is about to record said about tests.
    pub fn failing(&mut self, tests: &Tests) {
        self.failing = tests.clone();
    }

    pub fn check(&mut self, report: &str, blocked: Option<&str>, claims: Option<&Value>) {
        self.checked = true;
        self.report(report);
        if let Some(blocked) = blocked {
            self.data["blocked_reason"] = json!(blocked);
        }
        if let Some(claims) = claims {
            self.claims(claims);
        }
    }

    pub fn report(&mut self, report: &str) {
        self.data["check_report"] = json!(py_prefix(&clean_text(report), 4000));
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
        let texts: Vec<String> = findings
            .iter()
            .filter_map(|f| f["text"].as_str())
            .take(FINDINGS_MAX)
            .map(finding_text)
            .collect();
        let repro: Vec<String> = repro_tests
            .iter()
            .take(REPRO_MAX)
            .map(|t| finding_text(t))
            .collect();
        self.data["last_verdict"] =
            json!({"verdict":verdict, "findings":texts, "repro_tests":repro});
    }

    /// What the counterexamples of that decision showed when the manager ran them.
    pub fn counterexamples(&mut self, tests: &[Counterexample]) {
        if !tests.is_empty() {
            self.data["last_verdict"]["counterexamples"] = super::repro::for_worker(tests);
        }
    }

    /// The next attempt is the one fix of a conditional pass, for these findings alone.
    pub fn must_fix(&mut self, findings: &[Value]) {
        self.data["fix_list"] = json!(fix_list(findings));
    }

    /// The usage of the attempt when its row does not hold it yet (before it is finished).
    pub fn spent(&mut self, usage: &Usage<'_>) {
        self.data["spent"]["tokens_in"] = json!(usage.tokens_in);
        self.data["spent"]["tokens_out"] = json!(usage.tokens_out);
        self.data["spent"]["cache_read"] = json!(usage.cache_read_tokens);
        self.data["spent"]["usd_est"] = json!(usd(usage.usd_est));
    }

    /// The check failure this same transaction just logged, if it did: a blocked worker's
    /// checks may have passed. Its stage is the failed stage, or for a check without
    /// stored evidence the class of the result.
    fn logged_failure(
        &mut self,
        tx: &Transaction<'_>,
        now: f64,
    ) -> std::result::Result<(), StoreError> {
        let Some(found) = read::list_events(tx, None, None, 16)?
            .into_iter()
            .rev()
            .find(|e| {
                e.kind == "check_failed"
                    && e.ts == now
                    && e.subject_ids["attempt"] == self.attempt.as_str()
            })
        else {
            return Ok(());
        };
        let logged = found.payload["stage"].as_str().unwrap_or_default();
        let (cause, stage) = match logged {
            "card_problem" => ("card_or_test", None),
            // "manager": the check itself broke on the manager's side.
            "infra" | "manager" => ("environment", None),
            "fail" | "" => ("implementation", None),
            stage => ("implementation", Some(stage)),
        };
        let detail = self.data["check_report"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let prev = read::kv_get(tx, &self.key)?;
        let tree = read::get_attempt(tx, &self.attempt)?.and_then(|a| a.result_tree);
        let failing = std::mem::take(&mut self.failing);
        self.failed(
            &Failed {
                at: "check",
                cause,
                stage,
                failures: found.payload["failures"]
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .unwrap_or(0),
                detail: &detail,
                tree: tree.as_deref(),
                tests: &failing,
            },
            prev.as_ref(),
        );
        Ok(())
    }

    pub fn save(
        mut self,
        tx: &Transaction<'_>,
        reason: &str,
        now: f64,
    ) -> std::result::Result<(), StoreError> {
        if self.checked {
            self.logged_failure(tx, now)?;
        }
        let why = py_prefix(&clean_text(reason), 4000).to_owned();
        self.data["last_outcome"]["reason"] = json!(why);
        // Secret masking at the one place a handoff is stored (§6.4). The texts built here
        // are cleaned already; claims, carried facts, the fix list and history come from
        // records an earlier writer left. Only strings change: counts and ids stay.
        kv_set(tx, &self.key, &redact_obj(&self.data), now)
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
        // The next worker learns what a person's own attempt changed, however it ends.
        if let Some(own) = prev.as_ref().filter(|p| p["attempt"] == n)
            && own["human_change"].is_object()
        {
            data["human_change"] = own["human_change"].clone();
        }
        for (name, fact) in self.facts_of(card, id)? {
            data[name] = fact;
        }
        let past = history(prev.as_ref(), n);
        if !past.is_empty() {
            data["history"] = json!(past);
        }
        let full_command = super::runtime::full_test(self.conn, &card.repo_id)?
            .as_ref()
            .map(command);
        Ok(Handoff {
            key,
            data,
            attempt: id.to_owned(),
            card_commands: card.spec.done_criteria.iter().map(command).collect(),
            full_command,
            required: if card.spec.kind == CardKind::Test {
                // What its red check requires: its own ids and its builds' (§3.1).
                super::rules::test_card_ids(card, &self.cards()?)
            } else {
                super::engine::test_ids(card).to_vec()
            }
            .iter()
            .map(|t| clean_text(&redact(t)))
            .collect(),
            failing: Default::default(),
            checked: false,
        })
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
        // An attempt that a limit or an outage ended did not use up the one fix of a
        // conditional pass: the next one starts from the same tree and needs the same list.
        if !mark.counts_as_failure && mark.result_tree.is_none() && self.fix_waits(card)? {
            for name in ["fix_list", "last_verdict"] {
                if let Some(kept) = prev.get(name).filter(|kept| !kept.is_null()) {
                    h.data[name] = kept.clone();
                }
            }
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

#[cfg(test)]
mod tests {
    use super::*;
    use orch_store::{Connection, migrate, write};

    fn bare(key: &str, data: Value) -> Handoff {
        Handoff {
            key: key.into(),
            data,
            attempt: String::new(),
            card_commands: Vec::new(),
            full_command: None,
            required: Vec::new(),
            failing: Default::default(),
            checked: false,
        }
    }

    #[test]
    fn a_saved_handoff_masks_secrets_and_keeps_counts_and_ids() {
        let secret = format!("sk-ant-api03-{}", "A1b2C3d4".repeat(4));
        let sha = "0123456789abcdef0123456789abcdef01234567";
        // A handoff an earlier writer stored unmasked; this attempt carries its facts on.
        let prev = json!({
            "card":"C1", "attempt":1, "head_sha":sha,
            "check_report":format!("FAILED test_key: {secret}"),
            "merge_conflict":{
                "paths":["calc.py"], "judged_tree":sha, "diff":format!("+KEY = \"{secret}\"")
            },
            "fix_list":[{"text":format!("remove {secret}"), "path":"calc.py"}],
            "last_verdict":{"verdict":"FAIL", "findings":[format!("prints {secret}")], "repro_tests":[]},
            "last_outcome":{"outcome":"task_fail", "reason":format!("worker said {secret}")},
        });
        let mut h = bare(
            "card:C1:handoff",
            json!({
                "card":"C1", "attempt":2, "head_sha":null, "checks":[], "last_verdict":null,
                "worker_claims":null, "last_outcome":{"outcome":"superseded"},
                "history":history(Some(&prev), 2),
            }),
        );
        h.spent(&Usage {
            tokens_in: 1_234_567_890,
            tokens_out: 89,
            cache_read_tokens: 5,
            usd_est: Some(0.125),
            ..Usage::default()
        });
        h.claims(&json!({
            "done":format!("used {secret}"), "remaining":"", "caution":"",
            "ruled_out":[format!("not {secret}")],
        }));
        h.carry(&prev);
        let mut db = Connection::open_in_memory().unwrap();
        migrate(&mut db).unwrap();
        write(&mut db, |tx| h.save(tx, "restart", 1.0)).unwrap();
        let stored = read::kv_get(&db, "card:C1:handoff").unwrap().unwrap();
        assert!(!stored.to_string().contains(&secret), "{stored}");
        for masked in [
            &stored["check_report"],
            &stored["merge_conflict"]["diff"],
            &stored["fix_list"][0]["text"],
            &stored["last_verdict"]["findings"][0],
            &stored["worker_claims"]["done"],
            &stored["worker_claims"]["ruled_out"][0],
            &stored["history"][0]["reason"],
        ] {
            assert!(masked.as_str().unwrap().contains("[REDACTED:"), "{masked}");
        }
        assert_eq!(
            stored["spent"],
            json!({"tokens_in":1_234_567_890, "tokens_out":89, "cache_read":5, "usd_est":"0.1250"})
        );
        assert_eq!(stored["card"], "C1");
        assert_eq!(stored["attempt"], 2);
        assert_eq!(stored["head_sha"], sha);
        assert_eq!(stored["merge_conflict"]["judged_tree"], sha);
        assert_eq!(stored["merge_conflict"]["paths"], json!(["calc.py"]));
        assert_eq!(stored["history"][0]["attempt"], 1);
        assert_eq!(stored["last_outcome"]["outcome"], "superseded");
    }

    #[test]
    fn a_cost_that_is_not_a_number_is_written_as_unknown() {
        let mut h = bare("card:C1:handoff", json!({}));
        for (cost, want) in [
            (Some(f64::NAN), "0"),
            (Some(f64::INFINITY), "0"),
            (Some(f64::NEG_INFINITY), "0"),
            (None, "0"),
            (Some(0.125), "0.1250"),
        ] {
            h.spent(&Usage {
                usd_est: cost,
                ..Usage::default()
            });
            assert_eq!(h.data["spent"]["usd_est"], want, "{cost:?}");
        }
    }

    #[test]
    fn a_repeat_names_the_attempt_that_was_checked_not_one_that_carried_it() {
        let handoff = |n: usize| super::Handoff {
            key: String::new(),
            data: serde_json::json!({ "attempt": n }),
            attempt: String::new(),
            card_commands: Vec::new(),
            full_command: None,
            required: Vec::new(),
            failing: Default::default(),
            checked: false,
        };
        let failed = super::Failed {
            at: "check",
            cause: "implementation",
            stage: None,
            failures: 0,
            detail: "acceptance criteria failed",
            tree: Some("a-tree"),
            tests: &Default::default(),
        };
        let mut first = handoff(1);
        first.failed(&failed, None);
        // Attempt 2 was stopped before any check and kept what attempt 1 left.
        let carried = serde_json::json!({ "attempt": 2, "checks": first.data["checks"] });
        let mut third = handoff(3);
        third.failed(&failed, Some(&carried));
        assert_eq!(third.data["checks"][0]["same_change_as_attempt"], 1);
    }

    #[test]
    fn failing_tests_are_cleaned_and_bounded() {
        let mut handoff = super::Handoff {
            key: String::new(),
            data: serde_json::json!({ "attempt": 1 }),
            attempt: String::new(),
            card_commands: Vec::new(),
            full_command: None,
            required: Vec::new(),
            failing: Default::default(),
            checked: false,
        };
        let secret = format!("tests/test_a.py::test_key[sk-ant-api03-{}]", "A".repeat(24));
        let long = format!("tests/test_a.py::test_long[{}]", "x".repeat(400));
        let mut tests = vec![secret, long];
        tests.extend((0..23).map(|n| format!("tests/test_a.py::test_{n}")));
        handoff.failed(
            &super::Failed {
                at: "check",
                cause: "implementation",
                stage: Some("full_test"),
                failures: 1,
                detail: "tests passing on the base regressed on the candidate",
                tree: None,
                tests: &super::Tests {
                    at_fault: tests,
                    ..Default::default()
                },
            },
            None,
        );
        let check = &handoff.data["checks"][0];
        let named = check["failed"].as_array().unwrap();
        assert_eq!(named.len(), 20);
        assert_eq!(check["failed_left_out"], 5);
        assert!(!named[0].as_str().unwrap().contains("sk-ant-"), "{check}");
        assert_eq!(named[1].as_str().unwrap().chars().count(), 200);
    }
}
