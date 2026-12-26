//! What the person can see of the suggestions (DESIGN.md §26.8): the chosen one is always on the
//! list, and a letter that can still be a key of the home offers none.
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_contract::Locale;
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};
use std::time::Duration;

/// The page that opens by itself, whose engine offers these sentences.
fn first_page(locale: Locale, offers: &[&str]) -> Rig {
    let mut data = scenario("s0_plain_folder");
    data["queries"]["folder"]["kind"] = json!("git");
    data["snapshot"]["modes"]["locale"] = json!(locale);
    let offer = |text: &&str| {
        json!({"text": text, "source": "wordtable",
            "label": {"key": "autocomplete.wordtable", "args": {}, "text_args": {}}})
    };
    let offers: Vec<Value> = offers.iter().map(offer).collect();
    data["queries"]["autocomplete"] = json!(offers);
    Rig::start(&data, 0.0, OPERATE)
}

fn asked(r: &Rig) -> bool {
    let lookups = r.wire.lookups.lock().unwrap();
    lookups.iter().any(|name| name == "autocomplete")
}

#[test]
fn the_chosen_one_is_on_the_list_in_every_width() {
    let offers = [
        "C00013 멈춰",
        "C00015 멈춰",
        "C00016 멈춰",
        "C00017 멈춰",
        "C00018 멈춰",
    ];
    for size in [(48, 15), (80, 24), (100, 30), (160, 40)] {
        let mut r = first_page(Locale::Ko, &offers);
        r.size = size;
        r.settle();
        for c in "C0".chars() {
            r.key(c);
            r.draw();
        }
        r.until_shown(ko(T::SuggestPick));
        for n in [1, 2, 3, 4, 0] {
            r.press(KeyCode::Down);
            let shown = r.draw();
            let marked = format!("▸ {}", offers[n]);
            assert!(shown.contains(&marked), "{size:?} {marked}\n{shown}");
        }
    }
}

/// Left alone it becomes the key, so nothing may invite the person to stop and choose.
#[test]
fn a_letter_that_can_be_a_key_offers_nothing_until_the_next_one() {
    let mut r = first_page(Locale::En, &["stop everything"]);
    r.key('s');
    for _ in 0..50 {
        r.draw();
        std::thread::sleep(Duration::from_millis(2));
    }
    let shown = r.draw();
    assert!(!shown.contains(T::SuggestFill.text(Locale::En)), "{shown}");
    assert!(!asked(&r));
    r.key('t');
    r.until_shown(T::SuggestFill.text(Locale::En));
    r.now += Duration::from_secs(2);
    r.draw();
    assert!(r.screen.cursor().is_some(), "the line stays open");
    r.press(KeyCode::Tab);
    assert!(r.draw().contains("stop everything"));
    assert!(r.none_sent());
}
