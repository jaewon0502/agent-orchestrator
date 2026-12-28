//! What a peer of another contract version is not sent (DESIGN.md §27.1 '판 고정 뒤 더한 칸'): the
//! fields, setting keys, message keys, actions and queries added after the contract was fixed. Such a
//! peer refuses the whole message for one word it does not know, so the engine runs everything it
//! sends to it through [`trim_for_older`]. A `places` event has nothing to leave out: the peer gets
//! a `resync_required` instead and reads the places from the next snapshot. Nor is a design with a
//! folder other than the top sent ([`hide_folders`]): without its folders it would still have its
//! hash, and a person would confirm what the screen does not show.

use crate::{
    ActionKind, BriefItem, BriefItemKind, DisplayText, GoalPhase, MessageKey, MessageRef, QUERIES,
    SuiteLeftOut, TOP_FOLDER, TextOrigin,
};
use serde::Deserialize;
use serde_json::{Map, Value};
use std::collections::BTreeMap;

/// The `Option` fields a type got later: its own keys, and the places inside it (`*`: each element
/// of a list) of other types that have some.
struct Later {
    keys: &'static [&'static str],
    inside: &'static [(&'static str, &'static Later)],
}

/// A type with no such type inside it.
const fn later(keys: &'static [&'static str]) -> Later {
    Later { keys, inside: &[] }
}

const GOAL: Later = later(&["eta", "stage", "single_judge", "origin"]);
const CARD: Later = later(&[
    "hold_reason",
    "retry_at",
    "stall",
    "eta",
    "size_raised",
    "cause_ask",
]);
const PLACE: Later = later(&["free_disk_gib"]);
const ORCHESTRATION: Later = later(&["effective_width"]);
const ONE_WAY: Later = later(&["approval", "paths_left_out"]);
const VIOLATION: Later = later(&["reason"]);
const LANDING: Later = later(&["remote_public"]);
const PREPARE: Later = later(&["skipped_detail", "suites_left_out"]);
const PREPARE_EVENT: Later = later(&["suites_left_out"]);
const PLAN_CARD: Later = later(&[
    "requirement_ids",
    "difficulty",
    "route",
    "model",
    "skills",
    "notes",
]);
const PLAN: Later = Later {
    keys: &["one_way"],
    inside: &[("cards/*", &PLAN_CARD), ("violations/*", &VIOLATION)],
};
const BLUEPRINT: Later = Later {
    keys: &["requirements", "follows_goal", "one_way"],
    inside: &[
        ("contracts/work/landing", &LANDING),
        ("violations/*", &VIOLATION),
    ],
};
const SESSION: Later = Later {
    keys: &["playbook_guess", "waiting", "running"],
    inside: &[
        ("blueprint", &BLUEPRINT),
        ("prepare", &PREPARE),
        ("plan", &PLAN),
    ],
};
const TODO: Later = Later {
    keys: &[
        "proof",
        "control_apply",
        "covers",
        "repo_changes",
        "route_off",
        "violations",
    ],
    inside: &[("one_way/*", &ONE_WAY), ("premise_report/replan", &PLAN)],
};
const STATS: Later = later(&["check_counts", "change_size", "pairs"]);
const TRUSTED_BASE: Later = later(&["protected_changes", "false_tests_blocked"]);
const BRIEFING: Later = Later {
    keys: &[
        "requirements",
        "judge_notes",
        "one_way_left_out",
        "suites_left_out",
    ],
    inside: &[
        ("stats", &STATS),
        ("trusted_base", &TRUSTED_BASE),
        ("one_way/*", &ONE_WAY),
    ],
};
const ATTEMPT: Later = later(&["failed_tests_left_out"]);
const DIAGNOSIS: Later = Later {
    keys: &["cause_ask"],
    inside: &[("attempts/*", &ATTEMPT), ("premise_report/replan", &PLAN)],
};
const DIFF_FILE: Later = later(&["card_ids", "card_kinds"]);
/// `ActionResult`: the folder of `workspace_path`, the list of `violations`.
const RESULT: Later = Later {
    keys: &["put_back", "put_back_left_out", "moved_to"],
    inside: &[("violations/*", &VIOLATION)],
};

/// Every place of such a type: the query, the event `kind` or `ux_act` (a part of an action's
/// answer), and the path to the object.
const LATER_FIELDS: &[(&str, &str, &Later)] = &[
    ("snapshot", "goals/*", &GOAL),
    ("snapshot", "cards/*", &CARD),
    ("snapshot", "todo/decide_now/*", &TODO),
    ("snapshot", "todo/fyi/*", &TODO),
    ("snapshot", "phase0/*", &SESSION),
    ("snapshot", "places/*", &PLACE),
    ("snapshot", "orchestration", &ORCHESTRATION),
    ("goal_upsert", "goal", &GOAL),
    ("card_upsert", "card", &CARD),
    ("todo_upsert", "item", &TODO),
    ("phase0_update", "session", &SESSION),
    ("prepare_progress", "", &PREPARE_EVENT),
    // The event and the query have one name: its body and its answer.
    ("orchestration", "orchestration", &ORCHESTRATION),
    ("orchestration", "", &ORCHESTRATION),
    ("blueprint", "", &BLUEPRINT),
    ("plan", "", &PLAN),
    ("briefing", "", &BRIEFING),
    ("briefings", "*", &BRIEFING),
    ("diagnosis", "", &DIAGNOSIS),
    ("diff", "files/*", &DIFF_FILE),
    ("ux_act", "", &RESULT),
];

/// Whether the screens of this contract version show the folder of every check and package of a
/// design, and the full tests that the person took out. While they do not, the engine treats a
/// design in folders for them as for an older screen. The value changes only together with the
/// screen that shows them. That is a contract change, so it comes with a note, and a screen built
/// before it is one of an older version.
pub const SCREENS_SHOW_FOLDERS: bool = false;

/// The places of a design that is a field of its session.
const DESIGNS: [(&str, &str); 2] = [("snapshot", "phase0/*"), ("phase0_update", "session")];
/// The places of a briefing.
const BRIEFINGS: [(&str, &str); 2] = [("briefing", ""), ("briefings", "*")];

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

/// Titles that say more than an older key of the same row or question did. The row matters more
/// than what the new title adds, so an older peer gets it under the older key, none of which takes
/// arguments.
const FORMER_KEYS: [(MessageKey, MessageKey); 9] = [
    (MessageKey::OneWayHeld, MessageKey::OneWayWaiting),
    (
        MessageKey::TodoCredentialMissingCliTitle,
        MessageKey::TodoCredentialMissingTitle,
    ),
    (
        MessageKey::TodoCliStoppedCliTitle,
        MessageKey::TodoCliStoppedTitle,
    ),
    (
        MessageKey::TodoCliRefusedCliTitle,
        MessageKey::TodoCliRefusedTitle,
    ),
    (
        MessageKey::TodoResumeScopeRepoChangedTitle,
        MessageKey::TodoResumeScopeTitle,
    ),
    (
        MessageKey::ConfirmGoalSetAuto,
        MessageKey::ActionGoalSetApprovalModeLabel,
    ),
    (
        MessageKey::RouteSkipInfraRest,
        MessageKey::RouteSkipTurnedOff,
    ),
    (
        MessageKey::PlaceBlockedMemoryGrowth,
        MessageKey::PlaceBlockedMemory,
    ),
    (
        MessageKey::PlaybookSignalNoScorer,
        MessageKey::PlaybookSignalNone,
    ),
];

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
    if !hide_folders(name, v) {
        return false;
    }
    for (_, path) in BRIEFINGS.iter().filter(|(at, _)| *at == name) {
        each(v, path, &mut name_left_out);
    }
    for (at, path, fields) in LATER_FIELDS {
        if *at == name {
            leave_out(v, path, fields);
        }
    }
    name != "places" && readable(v)
}

/// Leaves the designs in folders out of `v`, for a screen that does not show folders. `name` and
/// the answer are as for [`trim_for_older`]. A session without its design reads as one whose design
/// is still being made, so the row that asks the person to confirm it says in the snapshot that
/// the version does not do. The event of such a session makes the screen read that snapshot.
#[must_use]
pub fn hide_folders(name: &str, v: &mut Value) -> bool {
    if name == "blueprint" {
        return !in_folders(v);
    }
    let mut unseen = Vec::new();
    for (_, path) in DESIGNS.iter().filter(|(at, _)| *at == name) {
        each(v, path, &mut |session| {
            if let Some(design) = session.get_mut("blueprint").filter(|b| in_folders(b)) {
                *design = Value::Null;
                if session["phase"] == GoalPhase::Blueprint.as_str() {
                    unseen.push(session["goal_id"].clone());
                }
            }
        });
    }
    each(v, "todo/decide_now/*", &mut |row| {
        if row["title"]["key"] == MessageKey::TodoPhase0WaitingTitle.as_str()
            && unseen.contains(&row["target"]["id"])
        {
            row["title"]["key"] = MessageKey::ErrorBadVersion.as_str().into();
        }
    });
    name != "phase0_update" || unseen.is_empty()
}

/// Whether a check or a package of the design is in a folder other than the top, which writes no
/// key ([`crate::CommonContracts::in_folders`]).
fn in_folders(design: &Value) -> bool {
    ["verification/checks", "environment/packages"]
        .iter()
        .filter_map(|list| design.pointer(&format!("/contracts/{list}"))?.as_array())
        .flatten()
        .any(|x| x.get("cwd").is_some())
}

/// Names each of `suites_left_out` in `items`, with a line that every version has, so that a
/// check that did not run does not go unsaid with the field.
fn name_left_out(briefing: &mut Value) {
    let suites = briefing.get("suites_left_out").map(Vec::deserialize);
    let Some(Ok(suites)) = suites else { return };
    let Some(Value::Array(items)) = briefing.get_mut("items") else {
        return;
    };
    items.extend(suites.iter().filter_map(|suite: &SuiteLeftOut| {
        let step = match suite.cwd.as_str() {
            TOP_FOLDER => suite.runner.clone(),
            folder => format!("{folder} · {}", suite.runner),
        };
        let step = DisplayText::new(step, TextOrigin::Worker);
        serde_json::to_value(BriefItem {
            kind: BriefItemKind::Other("suite_left_out".to_owned()),
            target: None,
            message: MessageRef {
                key: MessageKey::ProofTitleNotRun,
                args: BTreeMap::new(),
                text_args: BTreeMap::from([("step".to_owned(), step)]),
            },
        })
        .ok()
    }));
}

/// Takes the later fields of every object at `path`, and of the types inside it, out of `v`.
fn leave_out(v: &mut Value, path: &str, fields: &Later) {
    each(v, path, &mut |object| {
        if let Value::Object(m) = object {
            m.retain(|k, _| !fields.keys.contains(&k.as_str()));
        }
        for (path, fields) in fields.inside {
            leave_out(object, path, fields);
        }
    });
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
            if let Some(key) = m.get("key").and_then(Value::as_str).and_then(former_key) {
                m.insert("key".to_owned(), key.into());
                m.insert("args".to_owned(), Value::Object(Map::new()));
            }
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

fn former_key(word: &str) -> Option<&'static str> {
    FORMER_KEYS
        .iter()
        .find(|(new, _)| new.as_str() == word)
        .map(|(_, former)| former.as_str())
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
