//! What a person has to know before a goal starts is on the page of the smallest window too
//! (DESIGN.md §25.1): who approves its steps, and that uncommitted changes are left out.
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_contract::{ActionParams, ApprovalMode, Locale};
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};

const SIZES: [(u16, u16); 3] = [(48, 15), (60, 20), (100, 30)];

fn squash(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

/// The page of a new goal in a repository with this many changed files.
fn page(locale: &str, dirty: &Value) -> Rig {
    let mut data = scenario("s0_plain_folder");
    data["snapshot"]["modes"]["locale"] = json!(locale);
    data["snapshot"]["modes"]["approval_default"] = json!("review_important");
    let folder = &mut data["queries"]["folder"];
    folder["kind"] = json!("git");
    folder["default_branch"] = json!("main");
    folder["dirty_files"] = dirty.clone();
    let mut r = Rig::start(&data, 0.0, OPERATE);
    r.key('/');
    r.key('x');
    r.until_shown("~/work/demo");
    r
}

#[test]
fn a_small_window_shows_the_mode_and_what_is_left_out() {
    for (locale, l) in [("ko", Locale::Ko), ("en", Locale::En)] {
        for (dirty, said) in [
            (json!(0), None),
            (json!(3), Some(T::FolderDirty)),
            (Value::Null, Some(T::FolderUncounted)),
        ] {
            let mut r = page(locale, &dirty);
            for mode in [T::ModeReview, T::ModeAuto] {
                for size in SIZES {
                    r.size = size;
                    r.settle();
                    let shown = r.draw();
                    let head = shown.lines().next().unwrap();
                    assert!(head.contains(mode.text(l)), "{size:?} {dirty}\n{shown}");
                    assert!(shown.contains("~/work/demo"), "{shown}");
                    if let Some(said) = said {
                        let said = squash(said.text(l));
                        assert!(squash(&shown).contains(&said), "{size:?}\n{shown}");
                    }
                }
                if mode == T::ModeReview {
                    r.press(KeyCode::BackTab);
                }
            }
            r.size = SIZES[0];
            r.settle();
            r.enter();
            r.until("the goal", |r| !r.sent().is_empty());
            let ActionParams::Phase0Start { approval_mode, .. } = &r.sent()[0].params else {
                panic!()
            };
            assert_eq!(*approval_mode, Some(ApprovalMode::Auto));
        }
    }
}
