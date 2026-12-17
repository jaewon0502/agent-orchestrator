//! DESIGN.md §27.12 message keys: the key-name rules the locale files need, one fixed argument
//! set per key (`MessageKey::args`, `MessageKey::text_args`), and the key families that must
//! agree with another list of the contract. That every `MessageRef` in the Mock scenarios sends
//! exactly its key's names is checked by the Mock tests.

mod common;

use common::checks::obj;
use orch_contract::*;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// The part after `prefix` of every key that starts with it.
fn suffixes(prefix: &str) -> BTreeSet<&'static str> {
    MessageKey::ALL
        .iter()
        .filter_map(|k| k.as_str().strip_prefix(prefix))
        .collect()
}

fn has_key(name: &str) -> bool {
    MessageKey::ALL.iter().any(|k| k.as_str() == name)
}

#[test]
fn keys_are_dotted_lowercase_words_and_none_is_a_dot_prefix_of_another() {
    // The locale files are TOML with flat dotted keys: `a.b` cannot be a string and the table
    // of `a.b.c` at once.
    for k in MessageKey::ALL {
        let s = k.as_str();
        assert!(
            s.split('.').all(|part| !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')),
            "{s}"
        );
    }
    for a in MessageKey::ALL {
        for b in MessageKey::ALL {
            let (a, b) = (a.as_str(), b.as_str());
            assert!(
                !b.strip_prefix(a).is_some_and(|rest| rest.starts_with('.')),
                "{a} is a dot-prefix of {b}"
            );
        }
    }
}

#[test]
fn the_variant_name_is_the_key_in_upper_camel_case() {
    // Split the key on `.` and `_` and capitalize each part: `todo.unhold.premise.title` is
    // `TodoUnholdPremiseTitle`.
    for k in MessageKey::ALL {
        let want: String = k
            .as_str()
            .split(['.', '_'])
            .map(|p| {
                let mut c = p.chars();
                c.next()
                    .map(|f| f.to_ascii_uppercase().to_string() + c.as_str())
                    .unwrap_or_default()
            })
            .collect();
        assert_eq!(format!("{k:?}"), want);
    }
}

#[test]
fn arg_names_are_sorted_and_args_never_carry_person_model_or_worker_text() {
    // §27.12: `args` carry engine values only; paths, routes, selectors, test names, field names,
    // stub names, lineage names, package names and version specs, the person's branch names,
    // matched words and proof-step subjects travel as `text_args`.
    const TEXT: [&str; 16] = [
        "branch",
        "edges",
        "failed_test",
        "field_from",
        "field_to",
        "file",
        "lineage",
        "package",
        "path",
        "route",
        "selector",
        "states_path",
        "step",
        "stub",
        "version_spec",
        "words",
    ];
    for k in MessageKey::ALL {
        let (key, args, text) = (k.as_str(), k.args(), k.text_args());
        assert!(args.windows(2).all(|w| w[0] < w[1]), "{key}: {args:?}");
        assert!(text.windows(2).all(|w| w[0] < w[1]), "{key}: {text:?}");
        for n in args.iter().chain(text) {
            assert!(
                !n.is_empty() && n.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'),
                "{key}: {n:?}"
            );
        }
        for n in args {
            assert!(!text.contains(n), "{key}: `{n}` in both");
            assert!(
                !TEXT.contains(n),
                "{key}: `{n}` is text, not an engine value"
            );
        }
    }
    // `setting.<key>` is the row name, without args even as a confirm-modal title.
    for k in MessageKey::ALL {
        if k.as_str().starts_with("setting.") {
            assert!(k.args().is_empty() && k.text_args().is_empty(), "{k:?}");
        }
    }
}

#[test]
fn plain_message_refs_stage_lines_and_notifications_take_no_text_args() {
    // `PlainMessageRef` (`ActionSpec.label`, `ChoiceOption.label`) has no `text_args` at all;
    // `ActivityLine.stage` takes numbers and ids only (§26.2); `Notification.title` has no free
    // text (§27.11). Each pattern must match a key, so the test cannot pass empty.
    let plain = [
        "action.",
        "view.",
        "copy.",
        "value.",
        "arena.option",
        "diagnosis.route_option",
    ];
    let stage = [
        "stage.",
        "proof.progress",
        "proof.failed_required",
        "proof.flaky",
        "proof.optional_failed",
        "premise.reviewing.",
        "premise.broken.",
        "arena.",
        "one_way.waiting",
    ];
    for pattern in plain.iter().chain(&stage).chain(&["notify."]) {
        let keys: Vec<MessageKey> = MessageKey::ALL
            .into_iter()
            .filter(|k| {
                let s = k.as_str();
                if pattern.ends_with('.') {
                    s.starts_with(pattern)
                } else {
                    s.strip_prefix(pattern)
                        .is_some_and(|rest| rest.is_empty() || rest.starts_with('_'))
                }
            })
            .collect();
        assert!(!keys.is_empty(), "no key for {pattern}");
        for k in keys {
            assert!(
                k.text_args().is_empty(),
                "{}: {:?}",
                k.as_str(),
                k.text_args()
            );
        }
    }
}

#[test]
fn every_query_has_a_view_label_and_every_view_label_names_a_query() {
    let views = suffixes("view.");
    let queries: BTreeSet<&str> = QUERIES.iter().copied().collect();
    assert_eq!(views, queries);
}

#[test]
fn every_fix_line_has_its_check_line() {
    // `Blocker` (and the doctor's findings) name a problem with `onboard.check.<code>` and its
    // fix with `onboard.fix.<code>`; a check may have no fix, a fix never lacks its check.
    let checks = suffixes("onboard.check.");
    let fixes = suffixes("onboard.fix.");
    assert!(!fixes.is_empty());
    for c in &fixes {
        assert!(
            checks.contains(c),
            "onboard.fix.{c} without onboard.check.{c}"
        );
    }
    // The blocker-only code: `Blocker.fix` is not optional.
    assert!(checks.contains("agent_terminal") && fixes.contains("agent_terminal"));
}

#[test]
fn per_reason_and_per_kind_families_name_the_same_values() {
    // A check that did not run: the feed line, the proof row and the diagnosis line.
    let not_run = suffixes("stage.not_run.");
    assert_eq!(not_run.len(), 7, "{not_run:?}");
    assert_eq!(suffixes("proof.how.not_run."), not_run);
    assert_eq!(suffixes("diagnosis.check.not_run."), not_run);
    // A guardrail failure names its kind, so there is one key per `GuardrailKind`.
    let kinds: BTreeSet<&str> = GuardrailKind::ALL.iter().map(|k| k.as_str()).collect();
    for prefix in [
        "stage.guardrail_failed.",
        "diagnosis.check.guardrail.",
        "prepare.detail.guardrail_failed.",
        "lesson.setup.",
    ] {
        assert_eq!(suffixes(prefix), kinds, "{prefix}");
    }
    assert_eq!(
        suffixes("stage.gate_weakening."),
        suffixes("diagnosis.check.gate_weakening.")
    );
}

/// The (args, text_args) pair of a key, by name; panics on a name that is not a key.
fn arg_set(name: &str) -> (&'static [&'static str], &'static [&'static str]) {
    let k = MessageKey::ALL
        .into_iter()
        .find(|k| k.as_str() == name)
        .unwrap_or_else(|| panic!("no key {name}"));
    (k.args(), k.text_args())
}

#[test]
fn keys_of_one_family_take_the_argument_sets_the_design_gives_them() {
    // Most of these keys are in no Mock scenario, so the scenario test cannot see a dropped or an
    // added name. Each family below is one wording per value with the same facts, so its
    // members share one argument set (design-keys section 3).
    type Set = (&'static [&'static str], &'static [&'static str]);
    let families: [(&str, Set); 7] = [
        ("stage.not_run.", (&[], &[])),
        ("proof.how.not_run.", (&["sha"], &[])),
        ("diagnosis.check.not_run.", (&["attempt"], &[])),
        ("stage.gate_weakening.", (&["line"], &[])),
        (
            "diagnosis.check.gate_weakening.",
            (&["attempt", "line"], &["path"]),
        ),
        ("prepare.detail.guardrail_failed.", (&["rule_id"], &[])),
        ("lesson.setup.", (&[], &[])),
    ];
    for (prefix, want) in families {
        let members = suffixes(prefix);
        assert!(!members.is_empty(), "no key for {prefix}");
        for m in members {
            assert_eq!(arg_set(&format!("{prefix}{m}")), want, "{prefix}{m}");
        }
    }
    assert_eq!(
        suffixes("brief.landing.done_"),
        BTreeSet::from(["branch", "draft_pr", "main"])
    );
    // The engine names the branch it made (`orch/G3`) as the engine value `ref`; the person's
    // default branch can have any name (§25.6, §30 X2), so it is the person's text `branch`
    // (§27.12), on the modal and on every result that names it.
    for k in ["brief.landing.done_branch", "brief.landing.done_draft_pr"] {
        assert_eq!(arg_set(k), (&["ref"][..], &[][..]), "{k}");
    }
    assert_eq!(
        arg_set("brief.item.landed"),
        (&["goal_id", "ref"][..], &[][..])
    );
    for k in ["confirm.landing.branch", "confirm.landing.draft_pr"] {
        assert_eq!(arg_set(k), (&["commits", "ref"][..], &[][..]), "{k}");
    }
    assert_eq!(
        arg_set("confirm.landing.main"),
        (&["commits"][..], &["branch"][..])
    );
    assert_eq!(
        arg_set("brief.landing.done_main"),
        (&[][..], &["branch"][..])
    );
    assert_eq!(
        arg_set("brief.item.landed_main"),
        (&["goal_id"][..], &["branch"][..])
    );
    // A package to-do says what changes in its key, one per `PackageChange` (`add` is the plain
    // `.title`), and names the worker's requirement as text.
    for base in ["todo.package_request", "todo.package_auto_installed"] {
        let want: BTreeSet<String> = PackageChange::ALL
            .iter()
            .map(|c| match c {
                PackageChange::Add => "title".to_owned(),
                c => format!("{}.title", c.as_str()),
            })
            .collect();
        let have: BTreeSet<String> = suffixes(&format!("{base}."))
            .into_iter()
            .map(str::to_owned)
            .collect();
        assert_eq!(have, want, "{base}");
        for m in want {
            assert_eq!(
                arg_set(&format!("{base}.{m}")),
                (&["card_id"][..], &["package"][..]),
                "{base}.{m}"
            );
        }
    }
    // Format matched or not is the wording, not a fact (§25.6 '형식 맞음').
    assert_eq!(
        arg_set("proof.title.limit_check_submission"),
        arg_set("proof.title.limit_check_format_mismatch")
    );
    // The package change and the format result are in the key, and the TUI draws the ecosystem
    // from `TodoItem.package`: no key sends them as args.
    for k in MessageKey::ALL {
        for n in ["change", "ecosystem", "format_ok"] {
            assert!(!k.args().contains(&n), "{}: {n}", k.as_str());
        }
    }
    // The notice after undoing a goal landed on its branch names the branch as the landing did
    // (U32 ②).
    assert_eq!(
        arg_set("brief.landing.reverted_branch"),
        arg_set("brief.landing.done_branch")
    );
    // A problem and its fix print the same facts (`Blocker`, the doctor's findings).
    for c in suffixes("onboard.fix.") {
        assert_eq!(
            arg_set(&format!("onboard.check.{c}")),
            arg_set(&format!("onboard.fix.{c}")),
            "onboard.check.{c} and onboard.fix.{c}"
        );
    }
    // Met or not met is the wording, not a fact.
    assert_eq!(
        arg_set("brief.item.hillclimb.min_met"),
        arg_set("brief.item.hillclimb.min_unmet")
    );
    // A recurrence lesson counts its cards and occurrences.
    for g in ["lint_rule", "type_rule", "architecture", "test"] {
        assert_eq!(
            arg_set(&format!("lesson.{g}")),
            (&["cards", "occurrences"][..], &[][..]),
            "lesson.{g}"
        );
    }
    // Every unhold title names the card and its lineage (§26.5 '(L3)' after the name).
    for h in ["blocked", "one_way", "human_undo"] {
        assert_eq!(
            arg_set(&format!("todo.unhold.{h}.title")),
            (&["card", "lineage_id"][..], &["lineage"][..]),
            "todo.unhold.{h}.title"
        );
    }
    // The arena result names the adopted and the kept option: plain substitution cannot derive
    // one from the other (§26.2 'A안 채택 · B안 보관').
    assert_eq!(
        arg_set("arena.adopted"),
        (&["grafts", "kept", "winner"][..], &[][..])
    );
}

#[test]
fn every_key_round_trips_with_its_fixed_args() {
    for k in MessageKey::ALL {
        let m = MessageRef {
            key: k,
            args: k
                .args()
                .iter()
                .map(|n| ((*n).to_owned(), Scalar::Str("1".into())))
                .collect(),
            text_args: k
                .text_args()
                .iter()
                .map(|n| ((*n).to_owned(), DisplayText::new("t", TextOrigin::Model)))
                .collect(),
        };
        let text = serde_json::to_string(&m).unwrap();
        assert_eq!(serde_json::from_str::<MessageRef>(&text).unwrap(), m);
        let back: MessageKey = serde_json::from_value(Value::String(k.as_str().into())).unwrap();
        assert_eq!(back, k);
    }
}

#[test]
fn a_proof_title_decodes_with_its_engine_args_and_its_model_text() {
    let v = json!({
        "key": "proof.title.http_check",
        "args": {"method": "GET", "status": 200},
        "text_args": {
            "route": {"text": "/api/places", "origin": "model", "tainted": true},
            "step": {"text": "places_list", "origin": "model", "tainted": true},
        },
    });
    let m: MessageRef = serde_json::from_value(v.clone()).unwrap();
    assert_eq!(m.key, MessageKey::ProofTitleHttpCheck);
    assert_eq!(
        m.args,
        BTreeMap::from([
            ("method".to_owned(), Scalar::Str("GET".into())),
            ("status".to_owned(), Scalar::Int(200)),
        ])
    );
    assert_eq!(m.text_args["route"].origin, TextOrigin::Model);
    let names: Vec<&str> = m.args.keys().map(String::as_str).collect();
    assert_eq!(names, m.key.args());
    let names: Vec<&str> = m.text_args.keys().map(String::as_str).collect();
    assert_eq!(names, m.key.text_args());
    let mut back = serde_json::to_value(&m).unwrap();
    back["text_args"]["route"]
        .as_object_mut()
        .unwrap()
        .remove("truncated");
    back["text_args"]["step"]
        .as_object_mut()
        .unwrap()
        .remove("truncated");
    assert_eq!(back, v);
}

#[test]
fn the_r2_place_item_is_gone() {
    // Removed with the 2026-12-09 isolation decision (§0); nothing raises it.
    serde_json::from_value::<TodoKind>(json!("r2_place_missing")).unwrap_err();
    serde_json::from_value::<MessageKey>(json!("todo.r2_place_missing.title")).unwrap_err();
    assert!(!has_key("todo.r2_place_missing.title"));
    assert!(
        TodoKind::ALL
            .iter()
            .all(|k| !k.as_str().contains("r2_place"))
    );
}

#[test]
fn failed_tests_are_worker_text() {
    // §27.10 `AttemptBrief.failed_tests`: test node ids come from the worker's test code.
    let mut a = common::samples::attempt_brief();
    a.failed_tests = vec![DisplayText::new(
        "tests/test_login.py::test_login_rejects_bad_password",
        TextOrigin::Worker,
    )];
    let text = serde_json::to_string(&a).unwrap();
    assert_eq!(serde_json::from_str::<AttemptBrief>(&text).unwrap(), a);
    let mut m = obj(&a);
    assert_eq!(
        m["failed_tests"],
        json!([{
            "text": "tests/test_login.py::test_login_rejects_bad_password",
            "origin": "worker",
            "tainted": true,
            "truncated": false,
        }])
    );
    // A bare string is the old shape; untainted worker text is refused like everywhere else.
    m.insert("failed_tests".into(), json!(["tests/test_login.py::t"]));
    serde_json::from_value::<AttemptBrief>(Value::Object(m.clone())).unwrap_err();
    m.insert(
        "failed_tests".into(),
        json!([{"text": "t", "origin": "worker", "tainted": false}]),
    );
    let err = serde_json::from_value::<AttemptBrief>(Value::Object(m)).unwrap_err();
    assert!(err.to_string().contains("must be tainted"), "{err}");
}
