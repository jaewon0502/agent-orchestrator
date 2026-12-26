//! The selected proof and the selected file of screen 5 after the person has scrolled past them:
//! the first key only brings them back, and the next one acts on what is then read.
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_contract::{ActionKind, ActionParams};
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};
use std::time::Duration;

/// The scripts used here end with the briefing before this time.
const FINISHED: f64 = 35.0;

/// The finished goal's page. No program is started for a screenshot.
fn opened(data: &Value, size: (u16, u16)) -> Rig {
    let mut r = Rig::start(data, FINISHED, OPERATE);
    r.size = (110, 80);
    r.screen.set_state_dir("/work/orch-state".into());
    r.screen.set_viewer(|_| true);
    r.key('g');
    r.until_shown(ko(T::Results));
    r.settle();
    r.size = size;
    r.settle();
    r
}

#[test]
fn a_screenshot_out_of_view_is_shown_before_it_is_opened() {
    for size in [(48, 15), (100, 24)] {
        for key in [KeyCode::Char('o'), KeyCode::Enter] {
            let mut r = opened(&scenario("s5_proof_web"), size);
            assert!(r.draw().contains('▸'));
            r.press(KeyCode::End);
            r.settle();
            assert!(!r.draw().contains('▸'), "{size:?}:\n{}", r.draw());

            r.press(key);
            assert_eq!(r.screen.notice(), Some(T::RowHidden), "{size:?}");
            assert!(r.draw().contains('▸'), "{size:?}:\n{}", r.draw());
            // It has just come back.
            r.now += Duration::from_millis(100);
            r.press(key);
            assert!(r.none_sent(), "{size:?}");

            r.settle();
            r.now += Duration::from_secs(1);
            r.press(key);
            r.idle();
            let sent = r.sent();
            assert_eq!(r.kinds(), [ActionKind::ProofOpen], "{size:?}");
            let ActionParams::ProofOpen { artifact_id } = &sent[0].params else {
                panic!("{sent:?}");
            };
            assert_eq!(artifact_id, "pa-31");
        }
    }
}

#[test]
fn a_file_out_of_view_is_shown_before_it_is_opened() {
    let mut data = scenario("s5_web");
    let text = &mut data["queries"]["diff"]["files"][0]["hunks"]["text"];
    *text = json!("+a line of the new file\n".repeat(20));
    let mut r = opened(&data, (60, 15));
    r.key('1');
    r.until_shown(ko(T::DiffTitle));
    r.until_shown("▸ src/map/MapView.tsx");
    r.settle();
    r.press(KeyCode::End);
    r.settle();
    assert!(!r.draw().contains('▸'), "{}", r.draw());
    r.enter();
    assert_eq!(r.screen.notice(), Some(T::RowHidden));
    let shown = r.draw();
    assert!(shown.contains("▸ src/map/MapView.tsx"), "{shown}");
    r.now += Duration::from_secs(1);
    r.enter();
    r.until("the file alone", |r| r.screen.notice().is_none());
    assert!(r.none_sent());
}

#[test]
fn keys_about_the_whole_goal_work_wherever_its_briefing_is_read() {
    for (key, menu) in [('2', T::PickLanding), ('5', T::PickCopy)] {
        let mut r = opened(&scenario("s5_landing_branch"), (48, 15));
        r.press(KeyCode::End);
        r.settle();
        assert!(!r.draw().contains('▸'));
        r.key(key);
        r.until_shown(ko(menu));
        assert!(r.none_sent());
    }
}
