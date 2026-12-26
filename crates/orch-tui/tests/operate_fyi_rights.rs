//! What the home says and does where its keys may not be used: a note can be read, and a decision
//! is not said to start anything (DESIGN.md §26.4).
#[path = "support/operate.rs"]
mod rig;

use orch_contract::Locale;
use orch_tui::{i18n::ScreenText as T, interaction::terminal::CopyRoute};
use rig::*;
use serde_json::{Value, json};
use std::sync::atomic::Ordering::SeqCst;

#[test]
fn a_note_is_read_where_its_key_may_not_be_used() {
    for l in [Locale::Ko, Locale::En] {
        for level in [STOP_ONLY, READ_ONLY] {
            let mut data = scenario("home_notices");
            data["snapshot"]["modes"]["locale"] = json!(if l == Locale::Ko { "ko" } else { "en" });
            let mut r = Rig::home_at(&data, 0.0, level);
            r.size = (160, 50);
            // The route that went off by itself.
            r.key('4');
            r.settle();
            let shown = r.draw();
            let reads = format!("Enter {}", T::RowRead.text(l));
            assert!(shown.contains(&reads), "{shown}");
            // The hint above the rows says the same (§26.11).
            assert!(shown.contains(T::CueNote.text(l)), "{shown}");
            let starts = T::CueStarts.text(l).split('{').next().unwrap();
            assert!(!shown.contains(starts), "{shown}");
            r.enter();
            r.idle();
            assert_eq!(r.screen.notice(), None);
            let shown = r.draw();
            assert!(
                shown.contains(&format!("◆ {} 4/5", T::Fyi.text(l))),
                "{shown}"
            );
            assert!(r.none_sent());
        }
    }
}

/// The home with one decision whose Enter sends a request.
fn paused(l: Locale) -> Value {
    let mut data = scenario("home_running");
    data["snapshot"]["modes"]["locale"] = json!(if l == Locale::Ko { "ko" } else { "en" });
    let mut row = data["snapshot"]["todo"]["decide_now"][0].clone();
    row["item_id"] = json!("resume_pause:all");
    row["kind"] = json!("resume_pause");
    row["target"] = Value::Null;
    row["title"] = json!({"key": "todo.resume_pause.title", "args": {}, "text_args": {}});
    row["actions"] = json!([{"action": "resume", "query": null, "copy": null, "key": "enter",
        "label": {"key": "action.resume.label", "args": {}}, "human_only": false,
        "needs_confirm": false, "destructive": false, "params": []}]);
    data["snapshot"]["todo"] = json!({"decide_now": [row], "fyi": []});
    data["script"] = json!([]);
    data["responses"] = json!([{"match": {"action": "resume"},
        "response": {"request_id": "", "status": "done"}}]);
    data
}

const SIZES: [(u16, u16); 4] = [(48, 40), (80, 40), (100, 45), (160, 50)];

#[test]
fn a_decision_is_not_said_to_start_where_its_key_may_not_be_used() {
    let mut wrong = Vec::new();
    for l in [Locale::Ko, Locale::En] {
        let starts = T::CueStarts.text(l).split('{').next().unwrap();
        for size in SIZES {
            for level in [OPERATE, STOP_ONLY, READ_ONLY] {
                let mut r = Rig::home_at(&paused(l), 0.0, level);
                r.size = size;
                r.settle();
                let shown = r.draw();
                let says = (
                    shown.contains(starts),
                    shown.contains(T::CueNoRights.text(l)),
                    shown.contains(T::CueReason.text(l)),
                );
                let may = level == OPERATE;
                if says != (may, !may, false) {
                    wrong.push(format!("{l:?} {size:?} {level} {says:?}\n{shown}"));
                }
                // The key does what it did before.
                r.enter();
                r.idle();
                assert_eq!(r.sent().len(), usize::from(may), "{l:?} {size:?} {level}");
                if !may {
                    assert_eq!(r.screen.notice(), Some(T::NoRights));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Whoever gets the right back reads again that the key starts something.
#[test]
fn the_hint_follows_the_right() {
    let starts = ko(T::CueStarts).split('{').next().unwrap();
    let mut r = Rig::home_at(&paused(Locale::Ko), 0.0, READ_ONLY);
    r.size = (148, 45);
    r.settle();
    assert!(!r.draw().contains(starts), "{}", r.draw());
    r.wire.level.store(OPERATE, SeqCst);
    r.until_shown(starts);
    assert!(!r.draw().contains(ko(T::CueNoRights)), "{}", r.draw());
    r.wire.level.store(READ_ONLY, SeqCst);
    r.until_shown(ko(T::CueNoRights));
    assert!(!r.draw().contains(starts), "{}", r.draw());
    assert!(r.none_sent());
}

/// Enter on these rows copies a command, which needs no right to act.
#[test]
fn a_row_whose_enter_copies_is_not_said_to_need_a_right() {
    for kind in ["state_root_instructions", "baseline_blocked"] {
        for level in [OPERATE, STOP_ONLY, READ_ONLY] {
            let mut data = paused(Locale::Ko);
            let row = &mut data["snapshot"]["todo"]["decide_now"][0];
            row["item_id"] = json!(format!("{kind}:all"));
            row["kind"] = json!(kind);
            row["title"]["key"] = json!(format!("todo.{kind}.title"));
            row["actions"][0]["action"] = Value::Null;
            row["actions"][0]["label"]["key"] = json!("copy.git_switch");
            row["actions"][0]["copy"] = json!({"argv": ["git", "status"], "cwd": ".", "env": [],
                "timeout_s": 60, "display": "git status"});
            let mut r = Rig::home_at(&data, 0.0, level);
            r.screen.set_copier(|_| CopyRoute::Osc52);
            r.size = (160, 50);
            r.settle();
            let shown = r.draw();
            let starts = ko(T::CueStarts).split('{').next().unwrap();
            assert!(
                !shown.contains(ko(T::CueNoRights)),
                "{kind} {level}\n{shown}"
            );
            assert!(shown.contains(starts), "{kind} {level}\n{shown}");
            r.enter();
            assert_eq!(r.screen.notice(), Some(T::Copied), "{kind} {level}");
            assert!(r.none_sent());
        }
    }
}
