//! The R1 worker's structured report (handoff.py, §10). Claims are unverified.

use std::sync::LazyLock;

use regex::Regex;
use serde::Serialize;
use serde_json::{Value, json};
use unicode_normalization::UnicodeNormalization;

use crate::events::clean_text_ascii;
use crate::pystr::{py_rstrip, py_strip};
use crate::redact::redact;

pub const BLOCKED_REASONS: [&str; 4] = [
    "spec_conflict",
    "needs_contract_change",
    "missing_subtask",
    "missing_env",
];

const CLAIM_MAX_CHARS: usize = 2000;
const RULED_OUT_MAX_ITEMS: usize = 20;
const RULED_OUT_MAX_CHARS: usize = 500;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkerStatus {
    pub status: String,
    pub blocked_reason: Option<String>,
    pub claims: Value,
}

/// Accept either a structured object or one JSON encoding of that object.
/// Validate the entire report before applying the limits on retained claims.
#[must_use]
pub fn parse_worker_status(obj: &Value) -> Option<WorkerStatus> {
    let decoded;
    let obj = if let Some(text) = obj.as_str() {
        decoded = serde_json::from_str::<Value>(text).ok()?;
        &decoded
    } else {
        obj
    };
    let report = obj.as_object()?;
    if report
        .keys()
        .any(|k| !matches!(k.as_str(), "status" | "blocked_reason" | "claims"))
    {
        return None;
    }
    let reason = match report.get("blocked_reason") {
        Some(Value::String(s)) if BLOCKED_REASONS.contains(&s.as_str()) => Some(s),
        None => None,
        _ => return None,
    };
    let status = report.get("status")?.as_str()?;
    let blocked_reason = match status {
        "done" => None,
        "blocked" => Some(reason?.clone()),
        _ => return None,
    };
    let claims = report.get("claims")?.as_object()?;
    let done = claims.get("done")?.as_str()?;
    let remaining = claims.get("remaining")?.as_str()?;
    let caution = claims.get("caution")?.as_str()?;
    let ruled = claims.get("ruled_out")?.as_array()?;
    if claims.len() != 4 || !ruled.iter().all(Value::is_string) {
        return None;
    }
    let ruled_out: Vec<_> = ruled
        .iter()
        .take(RULED_OUT_MAX_ITEMS)
        .filter_map(Value::as_str)
        .map(|s| claim(s, RULED_OUT_MAX_CHARS))
        .collect();
    Some(WorkerStatus {
        status: status.to_owned(),
        blocked_reason,
        claims: json!({
            "done": claim(done, CLAIM_MAX_CHARS),
            "remaining": claim(remaining, CLAIM_MAX_CHARS),
            "caution": claim(caution, CLAIM_MAX_CHARS),
            "ruled_out": ruled_out,
        }),
    })
}

fn claim(text: &str, limit: usize) -> String {
    let cleaned = clean_text(text);
    let trimmed = py_strip(&cleaned);
    if let Some((at, _)) = trimmed.char_indices().nth(limit) {
        format!("{} …", py_rstrip(&trimmed[..at]))
    } else {
        trimmed.to_owned()
    }
}

static ANSI: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)?|\x1b[@-_]")
        .expect("ANSI sequences")
});
static CONTROLS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\p{C}&&[^\n\t]]").expect("control characters"));

fn strip_controls(text: &str) -> String {
    let stripped = ANSI.replace_all(text, "");
    CONTROLS
        .replace_all(&stripped, "")
        .replace('\t', " ")
        .replace(['\u{2028}', '\u{2029}'], "\n")
}

/// session.clean_text without a wrapper marker (§16.7). Strip controls both
/// before and after normalization, then mask sensitive spans and neutralize tags.
pub(super) fn clean_text(text: &str) -> String {
    if let Some(cleaned) = clean_text_ascii(text) {
        return cleaned;
    }
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let normalized: String = strip_controls(&text).nfkc().collect();
    redact(&strip_controls(&normalized))
        .replace('<', "‹")
        .replace('>', "›")
}
