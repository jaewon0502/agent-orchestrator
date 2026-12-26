//! Hand-edited control files that cannot be applied: the page of the row names what to correct
//! and sends nothing (DESIGN.md §26.4, §27.4).
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_contract::{ActionKind, ActionParams as P};
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};

const TITLE: &str = "설정 파일에 고칠 곳 2개 · 아직 적용되지 않음";

/// The refused row, which stays as `change` leaves it.
fn refused(change: impl FnOnce(&mut Value)) -> Value {
    let mut data = scenario("control_apply_refused");
    data["script"] = json!([]);
    change(&mut data["snapshot"]["todo"]["decide_now"][0]);
    data
}

fn problem(file: &str, origin: &str, at: &str) -> Value {
    json!({
        "code": "unknown_key",
        "field_path": at,
        "message": {
            "key": "violation.control_file",
            "args": {"code": "unknown_key"},
            "text_args": {"file": {
                "text": file, "origin": origin, "tainted": origin == "worker", "truncated": false
            }}
        }
    })
}

/// The page of the row, there long enough for a key to act on it.
fn opened(data: &Value, size: (u16, u16)) -> Rig {
    let mut r = Rig::home(data);
    r.size = size;
    r.enter();
    r.until_shown(ko(T::ControlFiles));
    r.settle();
    r
}

/// Without spaces, frames and line ends, so that no break of a line splits what is looked for.
fn squash(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_whitespace() && *c != '│')
        .collect()
}

#[test]
fn the_page_names_every_place_to_correct_and_sends_nothing() {
    let mut r = opened(&refused(|_| {}), (100, 50));
    let shown = r.draw();
    for text in [
        TITLE,
        ko(T::Violations),
        "policy.toml",
        "not_between",
        "quota.human_reserve_pct",
        "routes.toml",
        "unknown_key",
        "roles.build.first",
        ko(T::KeysFullText),
    ] {
        assert!(shown.contains(text), "no {text:?}:\n{shown}");
    }
    // The changes did not get lost: there are none until the files are corrected.
    assert!(!shown.contains(ko(T::ControlNoPlan)), "{shown}");
    assert!(!shown.contains(ko(T::KeysControl)), "{shown}");
    r.enter();
    r.settle();
    assert!(r.none_sent());
}

/// Nothing can be confirmed before the files are corrected, and the home does not ask for it.
#[test]
fn the_home_says_what_to_correct_before_the_page_is_open() {
    let mut r = Rig::home(&scenario("control_apply_refused"));
    r.size = (110, 40);
    let shown = r.draw();
    assert!(squash(&shown).contains(&squash(TITLE)), "{shown}");
    assert!(!shown.contains(ko(T::KindControl)), "{shown}");
}

#[test]
fn corrected_files_take_the_place_of_the_problems() {
    let mut r = opened(&scenario("control_apply_refused"), (100, 50));
    assert!(r.draw().contains(ko(T::Violations)));
    r.advance(10.0);
    r.until_shown("human_reserve_pct: 20 -> 30");
    let shown = r.draw();
    assert!(!shown.contains(ko(T::Violations)), "{shown}");
    assert!(shown.contains(ko(T::ControlWhy)), "{shown}");
    r.settle();
    r.enter();
    r.until("the request", |r| !r.sent().is_empty());
    assert!(matches!(&r.sent()[0].params, P::ControlApply { .. }));
}

#[test]
fn without_a_problem_there_is_no_heading_for_them() {
    for none in [Value::Null, json!([])] {
        let data = refused(|row| {
            row["violations"] = none;
            row["title"] = json!({"key": "todo.control_apply.title", "args": {}, "text_args": {}});
        });
        let shown = opened(&data, (100, 50)).draw();
        assert!(!shown.contains(ko(T::Violations)), "{shown}");
        assert!(shown.contains(ko(T::ControlNoPlan)), "{shown}");
    }
}

/// The engine names 20 at most and counts them all in the title.
#[test]
fn the_last_of_many_problems_can_be_read_in_a_small_window() {
    let long = format!("roles.{}end", "deep_table_name.".repeat(12));
    let data = refused(|row| {
        let mut all: Vec<_> = (1..20)
            .map(|n| problem("routes.toml", "human", &format!("roles.r{n}")))
            .collect();
        all.push(problem("aliases.toml", "human", &long));
        row["violations"] = json!(all);
        row["title"]["args"]["problems"] = json!(25);
    });
    let mut r = opened(&data, (48, 15));
    assert!(squash(&r.draw()).contains(&squash("고칠 곳 25개")));
    let mut read = String::new();
    for _ in 0..80 {
        let shown = r.draw();
        assert!(squash(&shown).contains(&squash(ko(T::KeysFullText))));
        read.push_str(&squash(&shown));
        r.press(KeyCode::Down);
    }
    for n in 1..20 {
        assert!(read.contains(&format!("roles.r{n}")), "no roles.r{n}");
    }
    // Its end is on the last page, not cut off at the edge.
    let last = squash(&r.draw());
    assert!(last.contains(".end"), "{}", r.draw());
    assert!(r.none_sent());
}

#[test]
fn text_of_the_files_is_named_as_such_and_cannot_draw() {
    let data = refused(|row| {
        row["violations"] = json!([problem(
            "a\u{1b}[31m\u{202e}b.toml",
            "worker",
            "x\u{1b}[2J\u{200b}\ny"
        )]);
        row["title"]["args"]["problems"] = json!(1);
    });
    let shown = opened(&data, (100, 50)).draw();
    for hidden in ['\u{1b}', '\u{202e}', '\u{200b}'] {
        assert!(!shown.contains(hidden), "{hidden:?}:\n{shown}");
    }
    assert!(shown.contains("] ab.toml"), "{shown}");
    assert!(shown.contains("x[2Jy"), "{shown}");
}

/// A row that can be applied, with its plan, its hash and its action, and `violations` beside
/// them.
fn planned(violations: Value) -> Value {
    let mut data = scenario("control_apply_review");
    data["script"] = json!([]);
    let row = &mut data["snapshot"]["todo"]["decide_now"][0];
    assert!(row["control_apply"]["plan_hash"].is_string() && row["actions"][0].is_object());
    row["violations"] = violations;
    data
}

fn contradiction() -> Value {
    planned(json!([problem("policy.toml", "human", "quota.x")]))
}

#[test]
fn a_plan_beside_a_problem_is_not_offered() {
    let shown = opened(&contradiction(), (100, 50)).draw();
    assert!(shown.contains("quota.x"), "{shown}");
    assert!(!shown.contains(ko(T::KeysControl)), "{shown}");
    assert!(shown.contains(ko(T::KeysFullText)), "{shown}");
}

#[test]
fn a_plan_beside_a_problem_is_not_sent() {
    let mut r = Rig::home(&contradiction());
    // On the home Enter opens the page only.
    r.enter();
    r.until_shown(ko(T::ControlFiles));
    r.idle();
    assert_eq!(r.kinds(), []);
    for _ in 0..2 {
        r.settle();
        r.enter();
        r.idle();
        assert_eq!(r.kinds(), []);
    }
}

/// The problem arrives while the person reads a plan that could be applied.
#[test]
fn a_problem_that_arrives_takes_the_open_plan_back() {
    let mut data = planned(Value::Null);
    let mut item = contradiction()["snapshot"]["todo"]["decide_now"][0].clone();
    item["version"] = json!(2);
    data["script"] = json!([{"after_s": 5, "event": {"kind": "todo_upsert", "item": item}}]);
    let mut r = opened(&data, (100, 50));
    assert!(r.draw().contains(ko(T::KeysControl)));
    r.advance(5.0);
    r.until_shown("quota.x");
    r.settle();
    r.enter();
    r.idle();
    assert_eq!(r.kinds(), []);
    assert!(!r.draw().contains(ko(T::KeysControl)), "{}", r.draw());
}

#[test]
fn a_plan_without_a_problem_is_offered_and_sent_once() {
    for none in [Value::Null, json!([])] {
        let mut r = opened(&planned(none), (100, 50));
        let shown = r.draw();
        for text in [ko(T::ControlWhy), ko(T::KeysControl)] {
            assert!(shown.contains(text), "no {text:?}:\n{shown}");
        }
        assert!(!shown.contains(ko(T::Violations)), "{shown}");
        r.enter();
        r.idle();
        assert_eq!(r.kinds(), [ActionKind::ControlApply]);
    }
}
