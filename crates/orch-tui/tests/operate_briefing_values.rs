//! The finished goal's briefing and the first milestone's preview with values as an engine fills
//! them in from its records (DESIGN.md §25.5, §25.6): some known, some not, and commands that
//! are long, quoted or fed by several lines. The commands are only shown and copied here.
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_mock::MockEngine;
use orch_tui::{i18n::ScreenText as T, interaction::terminal::CopyRoute};
use rig::*;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

const RUNNING: &str = "G1";
const DONE: &str = "G3";
/// What a person pastes: in its folder, with its input and its environment, on one line.
const PASTED: &str = "cd '/work/orch state/previews/G1' && printf 'add  \"oat milk\" 100%%\\nlist\\n' | \
    PYTHONPATH=src LABEL='it'\"'\"'s  two  spaces' python3 -m shopping_list.command_line \
    --store /work/orch-state/previews/G1/data/shopping-list-for-the-first-milestone.json \
    --format 'table: name, amount, 가게' --sort name --limit 20";

type Copied = Arc<Mutex<Vec<String>>>;

fn keep_copies(r: &mut Rig) -> Copied {
    let copied = Copied::default();
    let sink = Arc::clone(&copied);
    r.screen.set_copier(move |text| {
        sink.lock().unwrap().push(text.to_owned());
        CopyRoute::Osc52
    });
    copied
}

/// The running goal with its preview, whose command is `display`, next to the finished goal.
fn preview_and_briefing(display: &str) -> Value {
    let mut data = scenario("m1_preview_web");
    let mut mock = MockEngine::from_json(&data.to_string()).unwrap();
    mock.advance(26.0).unwrap();
    let mut snapshot = serde_json::to_value(mock.state()).unwrap();
    snapshot["todo"]["fyi"][0]["actions"][1]["copy"]["display"] = json!(display);
    // Both scenarios number their cards from the same start.
    let text = scenario("s5_landing_branch").to_string();
    let done: Value = serde_json::from_str(&text.replace("\"C000", "\"C001")).unwrap();
    for list in ["/goals", "/cards", "/todo/fyi"] {
        let more = done["snapshot"].pointer(list).unwrap().as_array().unwrap();
        let rows = snapshot.pointer_mut(list).unwrap().as_array_mut().unwrap();
        rows.extend(more.clone());
    }
    // The proof stays that of the preview.
    data["queries"]["briefing"] = done["queries"]["briefing"].clone();
    // The finished goal has a preview of its own, which only its page may offer.
    let rows = snapshot["todo"]["fyi"].as_array_mut().unwrap();
    let id = format!("m1_preview:{DONE}");
    let mut other = rows[0].clone();
    other["item_id"] = json!(id);
    other["target"]["id"] = json!(DONE);
    other["actions"][1]["copy"]["display"] = json!("run-the-other-goal");
    rows.retain(|row| row["item_id"] != id);
    rows.push(other);
    snapshot["unread_briefings"] = done["snapshot"]["unread_briefings"].clone();
    data["snapshot"] = snapshot;
    data["script"] = json!([]);
    data
}

fn go_to(r: &mut Rig, goal: &str) {
    if r.screen.open_goal().is_none() {
        r.key('g');
        r.settle();
    }
    for _ in 0..4 {
        if r.screen.open_goal() == Some(goal) {
            break;
        }
        r.press(KeyCode::Tab);
        r.settle();
    }
    assert_eq!(r.screen.open_goal(), Some(goal));
    r.until_shown(ko(if goal == DONE { T::Results } else { T::Fyi }));
    r.settle();
}

/// The page of the finished goal whose briefing was changed first.
fn briefed(change: impl FnOnce(&mut Value)) -> Rig {
    let mut data = preview_and_briefing("true");
    change(&mut data["queries"]["briefing"]);
    let mut r = Rig::start(&data, 0.0, OPERATE);
    r.size = (110, 80);
    go_to(&mut r, DONE);
    r
}

fn fact(r: &mut Rig, name: T) -> String {
    let (shown, head) = (r.draw(), format!("  {}  ", ko(name)));
    let line = shown.lines().find(|line| line.contains(&head));
    let line = line.unwrap_or_else(|| panic!("no {}:\n{shown}", ko(name)));
    line.split(&head).nth(1).unwrap().trim().to_owned()
}

/// The page without its line breaks and the spaces around them.
fn joined(shown: &str) -> String {
    shown.split_whitespace().collect()
}

#[test]
fn a_model_that_nobody_confirmed_is_marked() {
    let mut r = briefed(|b| {
        b["stats"]["models"] = json!([
            {"label": "model-a", "vendor": "anthropic", "attempts": 3, "verdicts": 0,
             "confirmed": true},
            {"label": "model-b", "vendor": "openai", "attempts": 2, "verdicts": 1,
             "confirmed": false},
        ]);
    });
    let models = fact(&mut r, T::ModelsUsed);
    let (known, asked) = models.split_once("model-b").unwrap();
    let mark = ko(T::ProofUnverified);
    assert!(!known.contains(mark) && asked.contains(mark), "{models}");
}

#[test]
fn a_small_rise_of_a_limit_is_not_zero() {
    for (rise, shown) in [
        (0.37, "<1%"),
        (0.99, "<1%"),
        (0.0, "0%"),
        (1.0, "1%"),
        (17.6, "18%"),
    ] {
        let mut r = briefed(|b| {
            b["stats"]["limits"] =
                json!([{"account": "claude:a", "vendor": "claude", "used_pct_delta": rise}]);
        });
        assert_eq!(fact(&mut r, T::LimitUse), format!("claude {shown}"));
    }
}

#[test]
fn two_accounts_of_one_vendor_are_told_apart() {
    let mut r = briefed(|b| {
        b["stats"]["limits"] = json!([
            {"account": "codex:one", "vendor": "openai", "used_pct_delta": 4.0},
            {"account": "codex:two", "vendor": "openai", "used_pct_delta": null},
            {"account": "anthropic:subscription", "vendor": "anthropic", "used_pct_delta": 7.0},
        ]);
    });
    let limits = fact(&mut r, T::LimitUse);
    let unknown = format!("Codex(codex:two) {}", ko(T::NotKnown));
    assert!(
        limits.contains("Codex(codex:one) 4%") && limits.contains(&unknown),
        "{limits}"
    );
    assert!(limits.contains("Claude 7%"), "{limits}");
}

#[test]
fn the_lines_of_an_example_input_stay_apart() {
    let mut r = briefed(|b| {
        b["outputs"] = json!([{"kind": "cli",
            "run": {"argv": ["todo"], "cwd": ".", "env": [], "timeout_s": 60, "display": "todo"},
            "example_stdin": "add milk\r\nlist\n", "expect": "1. milk\ndone"}]);
    });
    let text = fact(&mut r, T::TryIt);
    assert!(
        !text.contains("milklist") && !text.contains("milkdone"),
        "{text}"
    );
    assert_eq!(text, "todo · add milk ⏎ list · 1. milk ⏎ done");
}

#[test]
fn a_long_quoted_command_is_shown_whole_and_copied_exactly() {
    // The preview of the running goal.
    let mut r = Rig::start(&preview_and_briefing(PASTED), 0.0, OPERATE);
    r.size = (60, 80);
    let copied = keep_copies(&mut r);
    go_to(&mut r, RUNNING);
    r.enter();
    r.until_shown(ko(T::RunIt));
    r.settle();
    let shown = r.draw();
    assert!(joined(&shown).contains(&joined(PASTED)), "{shown}");
    assert!(!shown.contains("other-goal"), "{shown}");
    r.key('c');
    assert_eq!(*copied.lock().unwrap(), [PASTED]);
    assert!(r.none_sent());

    // The result of the finished one.
    let mut r = briefed(|b| {
        b["outputs"] = json!([{"kind": "cli",
            "run": {"argv": ["x"], "cwd": ".", "env": [], "timeout_s": 60, "display": PASTED},
            "example_stdin": null, "expect": null}]);
    });
    r.size.0 = 60;
    let copied = keep_copies(&mut r);
    r.key('5');
    r.until_shown(ko(T::PickCopy));
    r.settle();
    let shown = r.draw();
    assert!(joined(&shown).contains(&joined(PASTED)), "{shown}");
    r.key('1');
    assert_eq!(*copied.lock().unwrap(), [PASTED]);
    assert!(r.none_sent());
}

#[test]
fn a_copy_key_never_copies_from_the_goal_that_was_left() {
    let mut r = Rig::start(&preview_and_briefing(PASTED), 0.0, OPERATE);
    r.size = (100, 80);
    let copied = keep_copies(&mut r);
    go_to(&mut r, RUNNING);
    r.enter();
    r.until_shown(ko(T::RunIt));
    r.settle();
    // At once, and again when the other goal stands: there `c` opens its own menu.
    r.press(KeyCode::Tab);
    r.key('c');
    go_to(&mut r, DONE);
    r.key('c');
    r.until_shown(ko(T::PickCopy));
    r.settle();
    assert!(!r.draw().contains("shopping"), "{}", r.draw());

    // The menu does not come along to the running goal, nor wait open on the finished one.
    r.press(KeyCode::Tab);
    r.key('1');
    go_to(&mut r, RUNNING);
    r.key('1');
    r.settle();
    assert!(!r.draw().contains(ko(T::RunIt)), "the preview closed too");
    go_to(&mut r, DONE);
    assert!(!r.draw().contains(ko(T::PickCopy)));
    assert!(copied.lock().unwrap().is_empty(), "{copied:?}");
    assert!(r.none_sent());
}

#[test]
fn a_preview_that_went_away_leaves_no_command_to_copy() {
    let mut data = preview_and_briefing(PASTED);
    data["script"] = json!([{"after_s": 5.0,
        "event": {"kind": "todo_removed", "item_id": format!("m1_preview:{RUNNING}")}}]);
    let mut r = Rig::start(&data, 0.0, OPERATE);
    let copied = keep_copies(&mut r);
    go_to(&mut r, RUNNING);
    r.enter();
    r.until_shown(ko(T::RunIt));
    r.advance(6.0);
    let end = std::time::Instant::now() + LIMIT;
    while r.draw().contains(ko(T::RunIt)) {
        assert!(std::time::Instant::now() < end, "the command stayed");
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    r.settle();
    r.key('c');
    assert!(copied.lock().unwrap().is_empty());
    assert!(r.none_sent());
}

/// The engine joins the arguments of a proof's command as `shlex.join` does. One with a line
/// break or a terminal control in it would be copied otherwise than it reads.
#[test]
fn the_command_of_a_proof_is_copied_exactly_or_not_offered() {
    let quoted = r#"python -c 'print(1); print('"'"'added'"'"')'"#;
    let long = format!("python -m notes add '{}  end'", "오늘 할 일 ".repeat(30));
    let broken = "python -c 'import sys\nprint(1)'";
    let hidden = "python -m notes '\u{1b}[8msecret\u{202e}'";
    let all = [quoted, &long, broken, hidden, "python -m notes"];
    let mut r = briefed(|b| {
        b["outputs"] = json!([]);
        b["actions"]
            .as_array_mut()
            .unwrap()
            .retain(|a| a["copy"].is_null());
        let proofs = b["proof"]["artifacts"].as_array_mut().unwrap();
        let one = proofs[0].clone();
        *proofs = (1..)
            .zip(all)
            .map(|(n, display)| {
                let mut proof = one.clone();
                proof["artifact_id"] = json!(format!("pa-{n}"));
                proof["command"] = json!({"argv": ["x"], "cwd": ".", "env": [],
                    "timeout_s": 60, "display": display});
                proof
            })
            .collect();
    });
    let copied = keep_copies(&mut r);
    r.key('5');
    r.until_shown(ko(T::PickCopy));
    r.settle();
    let shown = r.draw();
    let offered = [quoted, &long, "python -m notes"];
    for (n, text) in (1..).zip(offered) {
        assert!(
            joined(&shown).contains(&joined(&format!("{n} {text}"))),
            "{shown}"
        );
    }
    assert!(!shown.contains("import sys") && !shown.contains("secret"));
    for key in ['1', '2', '3', '4'] {
        r.key(key);
        r.settle();
    }
    assert_eq!(*copied.lock().unwrap(), offered);
    assert!(r.none_sent());
}
