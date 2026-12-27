//! The ways in that do not need a letter: the command search, the mouse, chips for long pastes
//! and the hint for a Korean keyboard (DESIGN.md §26.8–26.10, §26.13).
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind as K,
};
use orch_contract::ActionParams as P;
use orch_tui::{i18n::ScreenText as T, interaction::terminal::CopyRoute};
use rig::*;
use serde_json::{Value, json};
use std::{cell::RefCell, io, rc::Rc, time::Duration};

fn ctrl(r: &mut Rig, c: char) {
    assert!(!r.event(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)));
}

fn words(r: &mut Rig, text: &str) {
    for c in text.chars() {
        r.key(c);
    }
}

fn paste(r: &mut Rig, text: &str) {
    assert!(!r.screen.handle(Event::Paste(text.into()), r.now));
}

fn point(r: &mut Rig, kind: K, x: u16, y: u16) {
    let event = MouseEvent {
        kind,
        column: x,
        row: y,
        modifiers: KeyModifiers::NONE,
    };
    assert!(!r.screen.handle(Event::Mouse(event), r.now));
}

/// The cell where this text starts.
fn find(r: &mut Rig, text: &str) -> (u16, u16) {
    let shown = r.draw();
    let (y, line) = shown
        .lines()
        .enumerate()
        .find(|(_, l)| l.contains(text))
        .unwrap_or_else(|| panic!("no {text}:\n{shown}"));
    let before = &line[..line.find(text).unwrap()];
    (ratatui::text::Span::raw(before).width() as u16, y as u16)
}

fn running() -> Value {
    let mut data = scenario("home_running");
    data["script"] = json!([]);
    data
}

#[test]
fn a_command_is_found_by_its_korean_name_and_runs_like_its_key() {
    let mut r = Rig::home(&running());
    ctrl(&mut r, 'p');
    let shown = r.draw();
    assert!(
        shown.contains(ko(T::Palette)) && shown.contains(ko(T::FocusText)),
        "{shown}"
    );
    // What has no page yet is not offered.
    assert!(!shown.contains(ko(T::CmdLog)) && !shown.contains(ko(T::Unsupported)));
    words(&mut r, "실행 구");
    let shown = r.draw();
    assert!(
        shown.contains(ko(T::CmdMakeup)) && !shown.contains(&format!("{}  s", ko(T::CmdStop))),
        "{shown}"
    );
    r.enter();
    let shown = r.draw();
    assert!(
        shown.contains(ko(T::MakeupWhat)) && !shown.contains(ko(T::Palette)),
        "{shown}"
    );
    // From another page the command leaves that page first.
    r.settle();
    ctrl(&mut r, 'p');
    words(&mut r, "멈추");
    r.enter();
    assert!(r.draw().contains(ko(T::StopMenuWhat)));
    assert!(r.none_sent());
}

#[test]
fn typed_or_pasted_words_never_run_and_esc_closes_the_search() {
    let mut r = Rig::home(&running());
    ctrl(&mut r, 'p');
    paste(&mut r, "q\nstop");
    let shown = r.draw();
    assert!(
        shown.contains("> q stop") && shown.contains(ko(T::PaletteNone)),
        "{shown}"
    );
    r.enter();
    assert!(r.draw().contains(ko(T::Palette)));
    // `Ctrl+C` empties the search and then closes it.
    ctrl(&mut r, 'c');
    assert!(!r.draw().contains("> q"));
    ctrl(&mut r, 'c');
    assert!(!r.draw().contains(ko(T::Palette)));
    ctrl(&mut r, 'p');
    r.press(KeyCode::Esc);
    assert!(!r.draw().contains(ko(T::Palette)) && r.none_sent());
}

#[test]
fn an_empty_line_makes_room_for_the_command_search() {
    let mut r = Rig::home(&running());
    r.key('/');
    let line = r.draw();
    ctrl(&mut r, 'p');
    assert!(r.draw().contains(ko(T::Palette)));
    // Esc leads back to the line.
    r.press(KeyCode::Esc);
    r.settle();
    let shown = r.draw();
    assert!(
        !shown.contains(ko(T::Palette))
            && line.contains(ko(T::KeysText)) == shown.contains(ko(T::KeysText)),
        "{shown}"
    );
    ctrl(&mut r, 'p');
    words(&mut r, "실행 구");
    r.settle();
    r.enter();
    let shown = r.draw();
    assert!(shown.contains(ko(T::MakeupWhat)), "{shown}");
    assert!(r.none_sent());
}

#[test]
fn the_command_search_moves_and_deletes_as_a_terminal_does() {
    let mut r = Rig::home(&running());
    ctrl(&mut r, 'p');
    let picked = |r: &mut Rig| -> String {
        let shown = r.draw();
        let line = shown.lines().find(|l| l.contains('▸')).unwrap();
        line.split('▸').nth(1).unwrap().trim().to_owned()
    };
    let first = picked(&mut r);
    ctrl(&mut r, 'n');
    let second = picked(&mut r);
    assert_ne!(first, second);
    ctrl(&mut r, 'j');
    assert_ne!(second, picked(&mut r));
    ctrl(&mut r, 'k');
    ctrl(&mut r, 'p');
    assert_eq!(first, picked(&mut r));
    words(&mut r, "실행 구성");
    ctrl(&mut r, 'w');
    assert!(r.draw().contains("> 실행 "));
    ctrl(&mut r, 'u');
    assert!(!r.draw().contains("> 실행"));
}

#[test]
fn a_long_search_scrolls_along_with_its_cursor() {
    for width in [48, 80] {
        let mut r = Rig::home(&running());
        r.size = (width, 24);
        r.settle();
        ctrl(&mut r, 'p');
        words(&mut r, &"가나다라마바사아자차".repeat(6));
        words(&mut r, "끝");
        let shown = r.draw();
        assert!(shown.contains("차끝"), "{shown}");
        let (x, _) = r.screen.cursor().map(|at| (at.x, at.y)).unwrap();
        assert!(x < width, "{x}");
        r.press(KeyCode::Home);
        assert!(r.draw().contains("> 가나다"));
    }
}

#[test]
fn a_draft_is_kept_from_the_command_search() {
    let mut r = Rig::home(&running());
    r.key('/');
    words(&mut r, "지도");
    ctrl(&mut r, 'p');
    assert_eq!(r.screen.notice(), Some(T::PaletteBusy));
    assert!(r.draw().contains("지도"));
}

#[test]
fn a_click_selects_a_row_or_a_card_and_the_wheel_moves_on() {
    let mut r = Rig::home(&running());
    let (x, y) = find(&mut r, " 3   ");
    point(&mut r, K::Down(MouseButton::Left), x + 1, y);
    assert!(r.draw().contains("3/5"));
    point(&mut r, K::ScrollDown, x, y);
    assert!(r.draw().contains("4/5"));
    let card = r
        .mock
        .lock()
        .unwrap()
        .state()
        .cards
        .iter()
        .find(|c| c.attempt_id.is_some())
        .unwrap()
        .card_id
        .clone();
    let shown = r.draw();
    let y = shown
        .lines()
        .position(|l| l.trim_start_matches(['│', ' ']).starts_with(&card));
    point(&mut r, K::Down(MouseButton::Left), 5, y.unwrap() as u16);
    let shown = r.draw();
    assert!(
        shown.lines().any(|l| l.contains('▸') && l.contains(&card)),
        "{shown}"
    );
    assert!(r.none_sent());
}

#[test]
fn a_double_click_takes_the_page_and_ctrl_c_copies_it() {
    let mut r = Rig::home(&running());
    let copied = Rc::new(RefCell::new(Vec::new()));
    let seen = Rc::clone(&copied);
    r.screen.set_copier(move |text| {
        seen.borrow_mut().push(text.to_owned());
        CopyRoute::Osc52
    });
    r.key('w');
    r.settle();
    let (x, y) = find(&mut r, ko(T::RolePlan));
    for kind in [K::Down(MouseButton::Left), K::Up(MouseButton::Left)] {
        point(&mut r, kind, x, y);
        r.draw();
    }
    // One click selects nothing, so `Ctrl+C` is still the way out.
    ctrl(&mut r, 'c');
    assert_eq!(r.screen.notice(), Some(T::ExitHint));
    point(&mut r, K::Down(MouseButton::Left), x, y);
    r.draw();
    ctrl(&mut r, 'c');
    assert_eq!(r.screen.notice(), Some(T::Copied));
    let text = copied.borrow().concat();
    assert!(
        text.contains(ko(T::RolePlan)) && text.contains(ko(T::RoleVerify)),
        "{text}"
    );
    assert!(text.contains('\n') && !text.contains('│'));
    // Esc drops the selection first and closes the page only then.
    r.press(KeyCode::Esc);
    assert!(r.draw().contains(ko(T::MakeupWhat)));
    r.press(KeyCode::Esc);
    assert!(!r.draw().contains(ko(T::MakeupWhat)));
}

#[test]
fn ctrl_t_switches_the_mouse_for_this_run() {
    let mut r = Rig::home(&running());
    assert!(r.screen.mouse_on() && !r.draw().contains(ko(T::MouseIsOff)));
    ctrl(&mut r, 't');
    assert!(!r.screen.mouse_on());
    assert_eq!(r.screen.notice(), Some(T::MouseOff));
    assert!(r.draw().contains(ko(T::MouseIsOff)));
    let before = r.draw();
    point(&mut r, K::ScrollDown, 5, 5);
    assert_eq!(r.draw(), before);
    ctrl(&mut r, 't');
    assert!(r.screen.mouse_on() && r.screen.notice() == Some(T::MouseOn));
    // A terminal that refuses keeps its old mode.
    r.screen.mouse_failed();
    assert!(!r.screen.mouse_on() && r.screen.notice() == Some(T::MouseFailed));
}

#[test]
fn the_setting_decides_about_the_mouse_until_the_person_does() {
    let mut data = scenario("settings_default");
    data["script"] = json!([]);
    let rows = data["queries"]["settings"]["rows"].as_array_mut();
    let row = rows
        .unwrap()
        .iter_mut()
        .find(|r| r["key"] == "ui.mouse")
        .unwrap();
    row["value"] = json!(false);
    let mut r = Rig::home(&data);
    assert!(r.screen.mouse_on());
    r.screen.ask_mouse_setting();
    r.until("the setting", |r| !r.screen.mouse_on());
    let mut r = Rig::home(&data);
    r.screen.ask_mouse_setting();
    r.screen.set_mouse(true);
    for _ in 0..5 {
        r.settle();
    }
    assert!(r.screen.mouse_on());
}

#[test]
fn a_long_paste_is_one_chip_that_is_sent_whole() {
    let mut data = scenario("s0_empty_folder");
    data["responses"] = json!([{"match": {"action": "phase0_start"},
        "response": {"request_id": "", "status": "done"}}]);
    let mut r = Rig::home(&data);
    r.key('/');
    words(&mut r, "지도 ");
    let long = "첫 줄\n둘째 줄\n셋째 줄";
    paste(&mut r, long);
    words(&mut r, " 끝");
    let shown = r.draw();
    let size = format!("{}B", long.len());
    let label = ko_with(T::Chip, &[("lines", "3"), ("size", &size)]);
    assert!(shown.contains(&format!("지도 {label} 끝")), "{shown}");
    assert!(
        !shown.contains("둘째 줄") && shown.contains(ko(T::ChipKeys)),
        "{shown}"
    );

    // The person's editor gets the paste alone, and its text takes the place of it.
    ctrl(&mut r, 'e');
    assert_eq!(r.screen.take_paste().as_deref(), Some(long));
    r.screen
        .paste_edited(Ok(Some("새 줄\n끝 줄".into())), r.now);
    let shown = r.draw();
    assert!(
        shown.contains(&ko_with(T::Chip, &[("lines", "2"), ("size", "15B")])),
        "{shown}"
    );
    for (saved, told) in [
        (Ok(None), T::EditorCancelled),
        (Err(io::ErrorKind::NotFound.into()), T::EditorFailed),
    ] {
        ctrl(&mut r, 'e');
        r.screen.paste_edited(saved, r.now);
        assert_eq!(r.screen.notice(), Some(told));
        assert_eq!(r.screen.take_paste(), None);
    }

    // The caret passes a chip in one step, and Backspace takes it whole.
    for _ in 0..3 {
        r.press(KeyCode::Left);
    }
    words(&mut r, "ㄱ");
    assert!(r.draw().contains("지도 ㄱ["), "{}", r.draw());
    r.press(KeyCode::Right);
    r.press(KeyCode::Backspace);
    let shown = r.draw();
    assert!(
        shown.contains("지도 ㄱ 끝") && !shown.contains(ko(T::ChipKeys)),
        "{shown}"
    );
}

#[test]
fn a_korean_letter_works_as_its_key_and_the_hint_comes_once() {
    let mut r = Rig::home(&running());
    assert!(r.draw().contains(ko(T::FocusKeys)));
    r.key('ㅈ');
    r.draw();
    assert!(r.draw().contains(ko(T::MakeupWhat)));
    assert_eq!(r.screen.notice(), Some(T::AliasHint));
    r.press(KeyCode::Esc);
    r.key('ㅈ');
    r.draw();
    assert_eq!(r.screen.notice(), None);
    r.press(KeyCode::Esc);
    // A letter in an input is a letter.
    r.key('/');
    assert!(r.draw().contains(ko(T::FocusText)));
    assert!(!r.sent().iter().any(|s| matches!(s.params, P::Stop { .. })));
}

#[test]
fn pause_from_the_command_search_works_on_the_page_of_a_goal_too() {
    let paused = json!([{"match": {"action": "pause"},
        "response": {"request_id": "", "status": "done"}}]);
    for (name, seconds) in [("home_running", 0.0), ("s1_web", 7.0)] {
        let mut data = scenario(name);
        data["responses"] = paused.clone();
        if seconds == 0.0 {
            data["script"] = json!([]);
        }
        let mut r = Rig::start(&data, seconds, OPERATE);
        if r.screen.open_goal().is_none() {
            r.key('g');
        }
        let goal = r.screen.open_goal().unwrap().to_owned();
        r.settle();
        ctrl(&mut r, 'p');
        words(&mut r, "일시정지");
        r.enter();
        r.until("the pause", |r| r.sent().len() == 1);
        // The pause is not about this goal, so its page waits for no change.
        r.idle();
        assert_eq!(r.screen.open_goal(), Some(goal.as_str()));
        assert!(matches!(&r.sent()[0].params, P::Pause { scope, .. } if scope == "all"));
    }
}

#[test]
fn a_copy_of_the_input_holds_the_pasted_text_and_not_its_label() {
    let mut r = Rig::home(&scenario("s0_empty_folder"));
    let copied = Rc::new(RefCell::new(String::new()));
    let seen = Rc::clone(&copied);
    r.screen.set_copier(move |text| {
        seen.replace(text.to_owned());
        CopyRoute::Osc52
    });
    r.key('/');
    words(&mut r, "앞 ");
    let long = "첫 줄\n둘째 줄\n셋째 줄";
    paste(&mut r, long);
    words(&mut r, " 끝");
    let (x, y) = find(&mut r, "앞 [");
    let end = find(&mut r, "] 끝").0;
    // The whole text, then a part that starts within the label.
    for (from, to, text) in [
        (x, end + 4, format!("앞 {long} 끝")),
        (x + 8, end + 4, format!("{long} 끝")),
        (x, x + 8, format!("앞 {long}")),
    ] {
        r.now += Duration::from_secs(1);
        point(&mut r, K::Down(MouseButton::Left), from, y);
        point(&mut r, K::Drag(MouseButton::Left), to, y);
        point(&mut r, K::Up(MouseButton::Left), to, y);
        r.draw();
        ctrl(&mut r, 'c');
        assert_eq!(r.screen.notice(), Some(T::Copied), "{}", r.draw());
        assert_eq!(*copied.borrow(), text);
        r.press(KeyCode::Esc);
    }
}

#[test]
fn a_setting_that_could_not_be_read_is_asked_for_again() {
    let mut data = scenario("settings_default");
    data["script"] = json!([]);
    let rows = data["queries"]["settings"]["rows"].as_array_mut();
    let mut rows = rows.unwrap().iter_mut();
    rows.find(|r| r["key"] == "ui.mouse").unwrap()["value"] = json!(false);
    let mut r = Rig::home(&data);
    let unreadable = |r: &Rig| {
        let mut answers = r.wire.answers.lock().unwrap();
        answers.insert("settings".into(), Value::Null);
    };
    unreadable(&r);
    r.screen.ask_mouse_setting();
    for _ in 0..5 {
        r.settle();
        std::thread::sleep(Duration::from_millis(5));
    }
    // Nothing is known yet, so the mouse stays as it was.
    assert!(r.screen.mouse_on());
    r.wire.answers.lock().unwrap().clear();
    r.until("the setting", |r| !r.screen.mouse_on());
}
