//! The home, its review and the resources page in English: what is still Korean on them came from
//! the engine as data, never from the screen.
use orch_contract::Locale;
use orch_mock::MockEngine;
use orch_tui::maedeup::Maedeup;
use ratatui::{
    Terminal,
    backend::TestBackend,
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers},
    text::Span,
};

fn hangul(c: char) -> bool {
    ('\u{ac00}'..='\u{d7a3}').contains(&c)
}

fn picture(ui: &Maedeup, (w, h): (u16, u16)) -> String {
    let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
    terminal.draw(|f| f.render_widget(ui, f.area())).unwrap();
    let buffer = terminal.backend().buffer();
    let mut text = String::new();
    for y in 0..h {
        let mut x = 0;
        while x < w {
            let symbol = buffer[(x, y)].symbol();
            text.push_str(symbol);
            x += Span::raw(symbol).width().max(1) as u16;
        }
        text.push('\n');
    }
    text
}

/// Every run of Hangul on the screen that the data of the scenario does not hold.
fn foreign(shown: &str, data: &str) -> Vec<String> {
    shown
        .split(|c| !hangul(c))
        .filter(|run| !run.is_empty() && !data.contains(run))
        .map(str::to_owned)
        .collect()
}

#[test]
fn the_screens_own_words_follow_the_language_of_the_engine() {
    for name in [
        "home_running",
        "home_stopped",
        "home_stalled",
        "home_card_facts",
        "home_quota_levels",
        "home_single_judge",
        "home_metric_isolation_weak",
        "orch_mixed_models",
        "hold_three_strikes",
        "package_request_review",
        "s2_metric_docker_down",
        "s4_one_way_review",
        "s4_proof_failed",
        "s5_undo",
        "s6_auto_resume_lease",
        "s0_empty_folder",
    ] {
        let mut snapshot = MockEngine::load(name).unwrap().state().clone();
        snapshot.modes.locale = Locale::En;
        let data = serde_json::to_string(&snapshot).unwrap();
        for size in [(48, 14), (80, 24), (148, 45)] {
            for key in [None, Some(KeyCode::Enter), Some(KeyCode::Char('t'))] {
                let mut ui = Maedeup::from_snapshot(Some(&snapshot));
                // The first key only ends the opening picture.
                ui.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
                if let Some(code) = key {
                    ui.key(KeyEvent::new(code, KeyModifiers::NONE));
                }
                let shown = picture(&ui, size);
                assert_eq!(
                    foreign(&shown, &data),
                    [""; 0],
                    "{name} {size:?} {key:?}\n{shown}"
                );
            }
        }
    }
}

#[test]
fn the_language_stays_while_the_engine_is_away() {
    let mut snapshot = MockEngine::load("home_running").unwrap().state().clone();
    snapshot.modes.locale = Locale::En;
    let mut ui = Maedeup::from_snapshot(Some(&snapshot));
    ui.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    ui.refresh(None);
    for size in [(30, 8), (48, 14), (100, 30)] {
        let shown = picture(&ui, size);
        assert_eq!(foreign(&shown, ""), [""; 0], "{shown}");
    }
}
