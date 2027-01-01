//! The home of a folder without a goal (DESIGN.md §25.1, §26.8): a line that takes typing at once,
//! how it tells a letter from a key of the home, and the quick starts, which send nothing.
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use orch_contract::{ActionKind, ActionParams, ApprovalMode, Locale};
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};
use std::{sync::atomic::Ordering::SeqCst, time::Duration};

const SIZES: [(u16, u16); 3] = [(48, 15), (80, 24), (120, 40)];

fn folder() -> Value {
    let mut data = scenario("s0_plain_folder");
    data["queries"]["folder"]["kind"] = json!("git");
    data["queries"]["settings"] = scenario("settings_default")["queries"]["settings"].clone();
    for action in ["pause", "stop"] {
        let done = json!({"match": {"action": action},
            "response": {"request_id": "", "status": "done"}});
        data["responses"].as_array_mut().unwrap().push(done);
    }
    data
}

fn canvas_of(data: &Value) -> Rig {
    let mut r = Rig::start(data, 0.0, OPERATE);
    r.until_shown("~/work/demo");
    r.settle();
    r
}

fn canvas() -> Rig {
    canvas_of(&folder())
}

fn types(r: &mut Rig, text: &str) {
    for c in text.chars() {
        r.key(c);
    }
}

fn on_canvas(r: &mut Rig) -> bool {
    r.draw().contains(ko(T::CanvasAsk))
}

/// The person looks at the screen for this long and does nothing.
fn waits(r: &mut Rig, ms: u64) {
    r.now += Duration::from_millis(ms);
    r.draw();
}

fn squash(text: &str) -> String {
    text.split_whitespace().collect()
}

#[test]
fn a_folder_without_a_goal_takes_a_sentence_without_a_key_first() {
    for text in [
        "공휴일은 건너뛰게 해 줘",
        "make a page",
        "2 columns, please",
    ] {
        let mut r = canvas();
        assert!(on_canvas(&mut r));
        types(&mut r, text);
        assert!(r.draw().contains(text));
        r.settle();
        r.enter();
        r.until("the goal", |r| !r.sent().is_empty());
        let sent = r.sent();
        assert!(
            matches!(&sent[0].params, ActionParams::Phase0Start { text: went, .. } if went == text),
            "{sent:?}"
        );
        assert_eq!(sent.len(), 1);
    }
}

#[test]
fn the_first_page_fits_every_window_in_both_languages() {
    for (code, l) in [("ko", Locale::Ko), ("en", Locale::En)] {
        let mut data = folder();
        data["snapshot"]["modes"]["locale"] = json!(code);
        let mut r = canvas_of(&data);
        for size in SIZES {
            r.size = size;
            r.settle();
            let shown = r.draw();
            let page = squash(&shown);
            for text in [
                T::StopKey,
                T::CanvasAsk,
                T::AskGoal,
                T::CanvasExample,
                T::StartFeature,
                T::StartBug,
                T::StartTidy,
                T::ModeReview,
                T::JudgeCross,
                T::KeysCanvas,
            ] {
                // A narrow window has room for the beginning of the example.
                let text = squash(text.text(l));
                let text: String = text.chars().take(15).collect();
                assert!(page.contains(&text), "{size:?} {text}\n{shown}");
            }
            let logged = T::LoggedIn.text(l).replace("{n}", "2");
            let head = shown.lines().next().unwrap();
            assert!(head.contains(&logged), "{size:?}\n{shown}");
            // The stop is the first key that the bottom names (§26.11).
            let foot = shown.lines().find(|line| line.contains(T::StopKey.text(l)));
            let before = foot.unwrap().split(T::StopKey.text(l)).next().unwrap();
            assert_eq!(before.trim(), T::FocusText.text(l), "{shown}");
            // Nuri is there once there is room.
            assert_eq!(shown.contains('▀'), size.1 >= 24, "{size:?}\n{shown}");
            assert!(r.screen.cursor().is_some());
        }
    }
}

#[test]
fn a_letter_that_nothing_follows_is_the_key_of_the_home() {
    // The same keys on the Korean layout.
    for (key, title) in [
        ('o', T::Settings),
        ('ㅐ', T::Settings),
        ('?', T::KeysHelp),
        ('b', T::KeysSummaries),
        ('ㅠ', T::KeysSummaries),
        ('s', T::KeysStop),
        ('ㄴ', T::KeysStop),
        ('w', T::KeysMakeup),
        ('t', T::BlockersPage),
    ] {
        for enter in [false, true] {
            let mut r = canvas();
            r.key(key);
            // At first it is a letter, and the page says what else it can be.
            let shown = r.draw();
            assert!(shown.contains(&format!("│ {key}")), "{shown}");
            assert!(on_canvas(&mut r));
            if enter {
                r.enter();
            } else {
                waits(&mut r, 900);
                assert!(on_canvas(&mut r), "{key}: too soon");
                waits(&mut r, 200);
            }
            let shown = squash(&r.draw());
            assert!(shown.contains(&squash(ko(title))), "{key} {enter}\n{shown}");
            assert!(r.none_sent());
            // The line comes back empty.
            r.press(KeyCode::Esc);
            r.settle();
            let shown = r.draw();
            assert!(shown.contains(ko(T::CanvasExample)), "{key}\n{shown}");
        }
    }
}

#[test]
fn a_letter_that_is_typed_on_stays_a_letter() {
    for text in ["sort the list", "quit button", "open api", "pause", "3시간"] {
        let mut r = canvas();
        let mut chars = text.chars();
        r.key(chars.next().unwrap());
        // A slow hand.
        waits(&mut r, 900);
        for c in chars {
            r.key(c);
            waits(&mut r, 900);
        }
        waits(&mut r, 60_000);
        let shown = r.draw();
        assert!(shown.contains(text) && on_canvas(&mut r), "{shown}");
        assert!(r.none_sent());
    }
    // Taking the letter back ends it too.
    let mut r = canvas();
    r.key('o');
    r.press(KeyCode::Backspace);
    waits(&mut r, 5_000);
    assert!(on_canvas(&mut r) && r.draw().contains(ko(T::CanvasExample)));
}

#[test]
fn a_lone_q_leaves_with_its_enter_and_never_by_itself() {
    for q in ['q', 'ㅂ'] {
        let mut r = canvas();
        r.key(q);
        waits(&mut r, 60_000);
        assert!(!r.screen.closed() && on_canvas(&mut r));
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        assert!(r.event(enter), "nothing is under way");
    }

    let mut r = canvas();
    let chord = KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL);
    assert!(r.event(chord));
    assert!(r.none_sent());
}

/// A pause asks the engine for something at once, so no pause of the hand sends it.
#[test]
fn a_key_that_sends_needs_its_enter() {
    let mut r = canvas();
    r.key('p');
    waits(&mut r, 60_000);
    let shown = r.draw();
    assert!(shown.contains("│ p") && on_canvas(&mut r), "{shown}");
    assert!(r.none_sent());
    r.enter();
    r.idle();
    assert_eq!(r.kinds(), [ActionKind::Pause]);
}

#[test]
fn the_full_stop_is_a_letter_only_in_a_sentence() {
    for typed in ["", "  "] {
        let mut r = canvas();
        types(&mut r, typed);
        r.key('!');
        assert_eq!(r.screen.notice(), Some(T::StopSent));
        r.until("the stop", |r| !r.sent().is_empty());
        assert_eq!(r.kinds(), [ActionKind::Stop]);
    }
    let mut r = canvas();
    types(&mut r, "make a page!");
    assert!(r.draw().contains("make a page!"));
    assert!(r.none_sent());
    let mut r = canvas();
    let literal = KeyEvent::new(KeyCode::Char('!'), KeyModifiers::ALT);
    types(&mut r, "go");
    assert!(!r.event(literal));
    assert!(r.draw().contains("go!"));
    assert!(r.none_sent());
}

#[test]
fn after_a_slash_every_letter_is_text() {
    let mut r = canvas();
    r.key('/');
    r.key('o');
    waits(&mut r, 60_000);
    let shown = r.draw();
    assert!(on_canvas(&mut r) && shown.contains("│ o"), "{shown}");
    // A second one is a letter as well.
    r.press(KeyCode::Backspace);
    types(&mut r, "/tmp");
    assert!(r.draw().contains("│ /tmp"));
}

#[test]
fn a_quick_start_fills_the_line_and_sends_nothing() {
    let fills = [T::FillFeature, T::FillBug, T::FillTidy];
    for (n, fill) in fills.iter().enumerate() {
        for by_number in [true, false] {
            let mut r = canvas();
            if by_number {
                r.key(char::from(b'1' + n as u8));
                r.enter();
            } else {
                for _ in 0..=n {
                    r.press(KeyCode::Tab);
                }
            }
            r.settle();
            assert!(r.draw().contains(ko(*fill)), "{}", r.draw());
            // It says nothing to do yet, so Enter does not start a goal with it either.
            r.enter();
            r.settle();
            assert_eq!(r.screen.notice(), Some(T::FillFirst));
            assert_eq!(r.sent().len(), 0);

            types(&mut r, "검색 칸");
            // Tab no longer takes the person's words away.
            r.press(KeyCode::Tab);
            r.settle();
            r.enter();
            r.until("the goal", |r| !r.sent().is_empty());
            let ActionParams::Phase0Start { text, .. } = &r.sent()[0].params else {
                panic!("{:?}", r.sent())
            };
            assert_eq!(*text, format!("{} 검색 칸", ko(*fill)));
        }
    }
}

#[test]
fn shift_tab_changes_the_mode_and_tab_does_not() {
    let mut r = canvas();
    r.press(KeyCode::Tab);
    assert!(!r.draw().contains(ko(T::StartAuto)));
    r.press(KeyCode::BackTab);
    assert!(r.draw().contains(ko(T::StartAuto)));
    types(&mut r, "x");
    r.settle();
    r.enter();
    r.until("the goal", |r| !r.sent().is_empty());
    assert!(matches!(
        r.sent()[0].params,
        ActionParams::Phase0Start {
            approval_mode: Some(ApprovalMode::Auto),
            ..
        }
    ));
}

#[test]
fn esc_leads_to_the_home_and_a_slash_back() {
    let mut r = canvas();
    r.press(KeyCode::Esc);
    for _ in 0..3 {
        r.settle();
        assert!(!on_canvas(&mut r) && r.screen.cursor().is_none());
    }
    // Here a letter is a key at once.
    r.key('b');
    assert!(r.draw().contains(ko(T::KeysSummaries)));
    r.press(KeyCode::Esc);
    r.settle();
    assert!(!on_canvas(&mut r));
    r.key('/');
    assert!(on_canvas(&mut r));
}

#[test]
fn what_waits_for_the_person_is_named_above_the_line() {
    let mut data = scenario("doctor_report");
    data["queries"]["folder"] = folder()["queries"]["folder"].clone();
    let title = "agy";
    for (w, h) in SIZES {
        let mut r = Rig::start(&data, 0.0, OPERATE);
        r.size = (w, h);
        r.until_shown("~/work/demo");
        let shown = r.draw();
        assert!(shown.contains(title) && shown.contains('1'), "{shown}");
        r.press(KeyCode::Esc);
        r.refresh();
        r.settle();
        assert!(r.draw().contains("계정 연결 확인"), "{}", r.draw());
        assert!(r.none_sent());
    }
}

#[test]
fn a_goal_from_elsewhere_takes_the_empty_line_away_and_never_a_sentence() {
    for typed in ["", "make a page"] {
        let mut r = canvas();
        types(&mut r, typed);
        r.settle();
        // The same engine, asked by another screen.
        let mut goal = scenario("home_running")["snapshot"]["goals"][0].clone();
        goal["goal_id"] = json!("G1");
        let data = {
            let mut data = folder();
            data["snapshot"]["goals"] = json!([goal]);
            data["snapshot"]["run_id"] = json!("run-2");
            data
        };
        *r.mock.lock().unwrap() = orch_mock::MockEngine::from_json(&data.to_string()).unwrap();
        r.wire.down.store(true, SeqCst);
        r.until("the loss", |r| !r.screen.connected());
        r.wire.down.store(false, SeqCst);
        r.until("a connection", |r| r.screen.connected());
        r.settle();
        assert_eq!(r.screen.cursor().is_some(), !typed.is_empty());
        assert!(r.draw().contains(typed));
    }
}

#[test]
fn who_may_not_act_gets_the_home_and_no_line() {
    for level in [STOP_ONLY, READ_ONLY] {
        let mut r = Rig::start(&folder(), 0.0, level);
        r.settle();
        assert!(!on_canvas(&mut r) && r.screen.cursor().is_none());
    }
}

#[test]
fn the_search_for_a_command_opens_over_the_empty_line() {
    let mut r = canvas();
    let chord = KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL);
    assert!(!r.event(chord));
    assert!(r.draw().contains(ko(T::KeysPalette)));
    r.press(KeyCode::Esc);
    r.settle();
    assert!(on_canvas(&mut r));
    // A sentence is not given up for it.
    types(&mut r, "make");
    assert!(!r.event(chord));
    assert_eq!(r.screen.notice(), Some(T::PaletteBusy));
}

#[test]
fn a_pasted_sentence_is_text() {
    let mut r = canvas();
    assert!(!r.screen.handle(Event::Paste("o".into()), r.now));
    waits(&mut r, 60_000);
    let shown = r.draw();
    assert!(on_canvas(&mut r) && shown.contains("│ o"), "{shown}");
}

/// The letter of a home key is no longer alone once anything else was done with the line.
#[test]
fn whatever_follows_a_lone_letter_ends_its_key() {
    for (key, rest) in [('o', "pen api"), ('b', " 버튼"), ('q', "uit button")] {
        let mut r = canvas();
        r.key(key);
        assert!(!r.screen.handle(Event::Paste(rest.into()), r.now));
        waits(&mut r, 60_000);
        let shown = r.draw();
        assert!(shown.contains(&format!("│ {key}{rest}")), "{shown}");
        assert!(on_canvas(&mut r) && !r.screen.closed());
    }
    // `Ctrl+C` empties the line. Only a second one leads out.
    let mut r = canvas();
    r.key('q');
    let chord = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
    assert!(!r.event(chord('c')));
    waits(&mut r, 60_000);
    assert!(on_canvas(&mut r) && r.draw().contains(ko(T::CanvasExample)));
    assert!(!r.screen.closed());
    let stop = KeyEvent::new(KeyCode::Char('!'), KeyModifiers::NONE);
    for other in [chord('p'), chord('t'), stop] {
        let mut r = canvas();
        r.key('o');
        assert!(!r.event(other));
        waits(&mut r, 60_000);
        let shown = r.draw();
        assert!(on_canvas(&mut r) && shown.contains("│ o"), "{shown}");
    }
}

/// An `Enter` too soon after the last one does nothing, so the letter is still the key.
#[test]
fn a_swallowed_enter_leaves_the_letter_a_key() {
    let mut r = canvas();
    for key in [KeyCode::Enter, KeyCode::Char('o'), KeyCode::Enter] {
        let key = KeyEvent::new(key, KeyModifiers::NONE);
        assert!(!r.screen.handle(Event::Key(key), r.now));
    }
    assert!(on_canvas(&mut r) && r.draw().contains("│ o"));
    waits(&mut r, 1_100);
    assert!(squash(&r.draw()).contains(&squash(ko(T::Settings))));
    assert!(r.none_sent());
}

/// An input method sends a syllable only when the next one begins, so the program cannot see
/// that the person is still writing.
#[test]
fn a_number_waits_for_its_enter_however_slow_the_sentence_is() {
    let mut r = canvas();
    r.key('3');
    waits(&mut r, 60_000);
    let hint = [("key", "3"), ("does", ko(T::StartTidy))];
    let shown = r.draw();
    assert!(shown.contains(&ko_with(T::LoneKeyEnter, &hint)), "{shown}");
    types(&mut r, "시간마다 백업해 줘");
    r.settle();
    r.enter();
    r.until("the goal", |r| !r.sent().is_empty());
    let sent = r.sent();
    assert!(
        matches!(&sent[0].params, ActionParams::Phase0Start { text, .. }
            if text == "3시간마다 백업해 줘"),
        "{sent:?}"
    );
}

/// The number of logins is the engine's own finding. Without it nothing is claimed.
#[test]
fn the_logins_are_counted_as_the_engine_found_them() {
    let count = |n: &str| ko(T::LoggedIn).replace("{n}", n);
    let mut unsure = folder();
    unsure["queries"]["settings"]["clis"][1]["login"] = json!("unknown");
    let mut out = folder();
    for cli in out["queries"]["settings"]["clis"].as_array_mut().unwrap() {
        cli["login"] = json!("missing");
    }
    let mut none = folder();
    none["queries"].as_object_mut().unwrap().remove("settings");
    let not_known = ko(T::LoggedInUnsure)
        .replace("{n}", "1")
        .replace("{unknown}", "1");
    for (data, says) in [
        (folder(), Some(count("2"))),
        (unsure, Some(not_known)),
        (out, Some(count("0"))),
        (none, None),
    ] {
        let mut r = canvas_of(&data);
        match &says {
            Some(says) => r.until_shown(says),
            None => assert!(!r.draw().contains("로그인됨"), "{}", r.draw()),
        }
        // The home has the same number beside its badges.
        r.press(KeyCode::Esc);
        r.refresh();
        r.settle();
        let shown = r.draw();
        assert_eq!(shown.contains("로그인됨"), says.is_some(), "{shown}");
        assert!(says.is_none_or(|says| shown.contains(&says)));
    }
}
