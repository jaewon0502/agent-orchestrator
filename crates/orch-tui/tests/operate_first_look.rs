//! What the operating screen says at first sight: its language, and whether it may act
//! (DESIGN.md §25, §26.7, §32.2).
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_contract::Locale;
use orch_tui::{i18n::ScreenText as T, maedeup::Page};
use rig::*;
use serde_json::json;
use std::sync::atomic::Ordering::SeqCst;

const BADGE: &str = "읽기전용";

/// The home with its rows, as the terminal loop shows it.
fn home(r: &mut Rig) -> String {
    let snapshot = r.mock.lock().unwrap().state().clone();
    r.screen.home_mut().refresh(Some(&snapshot));
    while r.screen.open_goal().is_some() {
        r.press(KeyCode::Esc);
    }
    if r.screen.home_mut().page() == Page::Welcome {
        r.enter();
    }
    assert_eq!(r.screen.home_mut().page(), Page::Home);
    r.draw().replace(' ', "")
}

#[test]
fn only_a_home_without_the_right_to_act_is_called_read_only() {
    for (level, read_only) in [(OPERATE, false), (STOP_ONLY, true), (READ_ONLY, true)] {
        let mut r = Rig::start(&scenario("home_running"), 0.0, level);
        let shown = home(&mut r);
        assert_eq!(shown.contains(BADGE), read_only, "{level}: {shown}");
        assert!(!shown.contains("연결대기"), "{shown}");
        assert!(r.sent().is_empty());
    }
}

#[test]
fn the_home_is_read_only_again_when_the_right_to_act_is_gone() {
    let mut r = Rig::start(&scenario("home_running"), 0.0, OPERATE);
    assert!(!home(&mut r).contains(BADGE));
    // The home may follow its own feed, so it can still show rows here.
    r.wire.down.store(true, SeqCst);
    r.until("a loss", |r| !r.screen.connected());
    assert!(home(&mut r).contains(BADGE));
    r.wire.level.store(READ_ONLY, SeqCst);
    r.wire.down.store(false, SeqCst);
    r.until("a new connection", |r| r.screen.connected());
    assert!(home(&mut r).contains(BADGE));
}

#[test]
fn a_goal_page_speaks_the_language_the_engine_reports() {
    for (name, locale, other) in [
        ("ko", Locale::Ko, Locale::En),
        ("en", Locale::En, Locale::Ko),
    ] {
        let mut data = scenario("s1_web");
        data["snapshot"]["modes"]["locale"] = json!(name);
        let mut r = Rig::start(&data, 7.0, OPERATE);
        let shown = r.draw();
        assert!(shown.contains(T::StopKey.text(locale)), "{shown}");
        assert!(!shown.contains(T::StopKey.text(other)), "{shown}");
    }
}
