//! What a peer of another contract version is not sent (DESIGN.md §27.1 '판 고정 뒤 더한 칸'): the
//! fields, setting keys, message keys, actions and queries added after the contract was fixed. Such a
//! peer refuses the whole message for one word it does not know, so the engine runs everything it
//! sends to it through [`trim_for_older`]. A `places` event has nothing to leave out: the peer gets
//! a `resync_required` instead and reads the places from the next snapshot.

use crate::{ActionKind, MessageKey, QUERIES};
use serde_json::Value;

const GOAL: &[&str] = &["eta", "stage", "single_judge"];
const CARD: &[&str] = &[
    "hold_reason",
    "retry_at",
    "stall",
    "eta",
    "size_raised",
    "cause_ask",
];
const TODO: &[&str] = &["proof", "control_apply", "covers", "repo_changes"];
const SESSION: &[&str] = &["playbook_guess", "waiting"];
const BLUEPRINT: &[&str] = &["requirements", "follows_goal"];
const PREPARE: &[&str] = &["skipped_detail"];
const PLAN_CARD: &[&str] = &["requirement_ids", "difficulty", "route", "model", "skills"];
const BRIEFING: &[&str] = &["requirements", "judge_notes"];
const STATS: &[&str] = &["check_counts", "change_size"];
const DIAGNOSIS: &[&str] = &["cause_ask"];
const ATTEMPT: &[&str] = &["failed_tests_left_out"];

/// Every place of an `Option` field added later: the query or the event `kind`, the path to the
/// object (`*`: each element of a list), and its keys.
const LATER_FIELDS: &[(&str, &str, &[&str])] = &[
    ("snapshot", "goals/*", GOAL),
    ("snapshot", "cards/*", CARD),
    ("snapshot", "todo/decide_now/*", TODO),
    ("snapshot", "todo/fyi/*", TODO),
    ("snapshot", "phase0/*", SESSION),
    ("snapshot", "phase0/*/blueprint", BLUEPRINT),
    ("snapshot", "phase0/*/prepare", PREPARE),
    ("snapshot", "phase0/*/plan/cards/*", PLAN_CARD),
    ("goal_upsert", "goal", GOAL),
    ("card_upsert", "card", CARD),
    ("todo_upsert", "item", TODO),
    ("phase0_update", "session", SESSION),
    ("phase0_update", "session/blueprint", BLUEPRINT),
    ("phase0_update", "session/prepare", PREPARE),
    ("phase0_update", "session/plan/cards/*", PLAN_CARD),
    ("blueprint", "", BLUEPRINT),
    ("plan", "cards/*", PLAN_CARD),
    ("briefing", "", BRIEFING),
    ("briefing", "stats", STATS),
    ("briefings", "*", BRIEFING),
    ("briefings", "*/stats", STATS),
    ("diagnosis", "", DIAGNOSIS),
    ("diagnosis", "attempts/*", ATTEMPT),
];

/// The message keys, actions and queries added later: the ends of their lists, which only grow
/// there, and the message keys that later notes put among their families: one of
/// `20261217-value-vendor-openai.md`, four of `20261224-card-facts.md`.
const LATER_KEYS_FROM: usize = 520;
const LATER_ACTIONS_FROM: usize = 67;
const LATER_QUERIES_FROM: usize = 22;
const LATER_KEYS_AMONG: [MessageKey; 5] = [
    MessageKey::ValueVendorOpenai,
    MessageKey::ActionBlueprintHoldLabel,
    MessageKey::SettingMemoryMaxWorkers,
    MessageKey::ValueMaxWorkersAuto,
    MessageKey::ValueMaxWorkersUpTo,
];
const LATER_SETTINGS: [&str; 1] = ["memory.max_workers"];

/// The `Option<MessageRef>` fields every version has: they lose a line that cannot be read, and
/// the rest of the object stays.
const OPTIONAL_LINES: [&str; 10] = [
    "blocked_reason",
    "detail",
    "disabled_reason",
    "failed_detail",
    "fix",
    "host_only_hint",
    "overrun_reason",
    "recommended_reason",
    "same_gate",
    "stage",
];

/// Leaves out of `v` what a peer of another contract version cannot read. `name` is the query `v`
/// answers, or the `kind` of the event it is the body of. A list loses the entries that cannot be
/// read. `false`: `v` as a whole cannot be read by that peer, so it is not sent.
#[must_use]
pub fn trim_for_older(name: &str, v: &mut Value) -> bool {
    for (at, path, keys) in LATER_FIELDS {
        if *at == name {
            each(v, path, &mut |object| {
                if let Value::Object(m) = object {
                    m.retain(|k, _| !keys.contains(&k.as_str()));
                }
            });
        }
    }
    name != "places" && readable(v)
}

/// Runs `f` on every value at `path`.
fn each(v: &mut Value, path: &str, f: &mut dyn FnMut(&mut Value)) {
    if path.is_empty() {
        return f(v);
    }
    let (head, rest) = path.split_once('/').unwrap_or((path, ""));
    match v {
        Value::Array(list) if head == "*" => list.iter_mut().for_each(|x| each(x, rest, f)),
        Value::Object(m) => {
            if let Some(x) = m.get_mut(head) {
                each(x, rest, f);
            }
        }
        _ => {}
    }
}

/// Drops the list entries and optional lines with a word added later. `false`: `v` itself has one.
fn readable(v: &mut Value) -> bool {
    match v {
        Value::Array(list) => {
            list.retain_mut(readable);
            true
        }
        Value::Object(m) => {
            let word = |k: &str| m.get(k).and_then(Value::as_str);
            if word("key").is_some_and(later_key)
                || word("action").is_some_and(later_action)
                || word("op").is_some_and(later_action)
                || word("query").is_some_and(later_query)
            {
                return false;
            }
            m.iter_mut().all(|(k, x)| {
                let ok = readable(x);
                if !ok && OPTIONAL_LINES.contains(&k.as_str()) {
                    *x = Value::Null;
                    return true;
                }
                ok
            })
        }
        _ => true,
    }
}

fn later_key(word: &str) -> bool {
    LATER_SETTINGS.contains(&word)
        || MessageKey::ALL[LATER_KEYS_FROM..]
            .iter()
            .chain(&LATER_KEYS_AMONG)
            .any(|k| k.as_str() == word)
}

fn later_action(word: &str) -> bool {
    ActionKind::ALL[LATER_ACTIONS_FROM..]
        .iter()
        .any(|a| a.as_str() == word)
}

fn later_query(word: &str) -> bool {
    QUERIES[LATER_QUERIES_FROM..].contains(&word)
}
