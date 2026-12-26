//! The page behind `?` on the operating screen: every key of the home and what it does now
//! (DESIGN.md §26.11, §26.13).
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_contract::Locale;
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::json;

/// Each key as the page writes it, with its text.
const KEYS: [(&str, T); 22] = [
    ("Enter", T::HelpEnter),
    ("Tab", T::HelpTab),
    ("x c d r", T::HelpRow),
    ("!", T::HelpStopAll),
    ("s", T::HelpStop),
    ("p", T::CmdPause),
    ("g", T::CmdGoals),
    ("/", T::CmdInput),
    ("w", T::CmdMakeup),
    ("b", T::CmdSummaries),
    ("u", T::CmdUndo),
    ("t", T::BlockersPage),
    ("o", T::CmdSettings),
    ("Space", T::HelpMotion),
    ("PgUp PgDn", T::HelpPages),
    ("r", T::HelpLog),
    ("Ctrl+P", T::Palette),
    ("Ctrl+T", T::CmdMouse),
    ("Ctrl+E", T::HelpEdit),
    ("Ctrl+C", T::HelpCtrlC),
    ("q Ctrl+Q", T::HelpLeave),
    ("Esc", T::HelpBack),
];

fn squash(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

fn help(language: &str) -> Rig {
    let mut data = scenario("home_running");
    data["script"] = json!([]);
    data["snapshot"]["modes"]["locale"] = json!(language);
    let mut r = Rig::home(&data);
    r.key('?');
    r
}

#[test]
fn the_help_names_every_key_of_the_home_in_both_languages() {
    for (language, locale) in [("ko", Locale::Ko), ("en", Locale::En)] {
        let mut r = help(language);
        let shown = squash(&r.draw());
        for (key, text) in KEYS {
            let line = squash(&format!("{key}{}", text.text(locale)));
            assert!(shown.contains(&line), "{line}\n{}", r.draw());
        }
        // How to drag over text while the mouse is on depends on the terminal.
        let bypass = T::HelpBypass.text(locale).split('{').next().unwrap();
        assert!(shown.contains(&squash(bypass)), "{}", r.draw());
        if locale == Locale::En {
            let body = r.draw();
            let page = body.lines().take(45).collect::<String>();
            let korean = |c: char| ('\u{ac00}'..='\u{d7a3}').contains(&c);
            assert!(!page.contains(korean), "{body}");
        }
        r.press(KeyCode::Esc);
        assert!(!r.draw().contains(T::HelpBack.text(locale)));
    }
}

#[test]
fn a_small_window_reads_the_help_by_scrolling() {
    let mut r = help("ko");
    r.size = (48, 15);
    let mut seen = String::new();
    for _ in 0..60 {
        seen.push_str(&squash(&r.draw()));
        r.press(KeyCode::Down);
    }
    for (key, text) in KEYS {
        let first = text.text(Locale::Ko).split(' ').next().unwrap();
        assert!(seen.contains(&squash(&format!("{key}{first}"))), "{key}");
    }
    // It opens at its top again.
    r.press(KeyCode::Esc);
    r.key('?');
    assert!(r.draw().contains(ko(T::HelpTab)), "{}", r.draw());
    assert!(r.none_sent());
}
