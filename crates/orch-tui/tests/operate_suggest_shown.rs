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
        // The last one of the list is written out by either key, and nothing is sent.
        r.press(KeyCode::Up);
        r.press(if size.0 % 100 == 0 {
            KeyCode::Tab
        } else {
            KeyCode::Right
        });
        r.settle();
        let shown = r.draw();
        assert!(shown.contains(offers[4]) && !shown.contains('▸'), "{shown}");
        assert!(r.screen.cursor().is_some() && r.none_sent());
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
    r.now += Duration::from_millis(900);
    r.draw();
    assert!(!asked(&r) && r.screen.cursor().is_some());
    r.key('t');
    r.until_shown(T::SuggestFill.text(Locale::En));
    r.now += Duration::from_secs(2);
    r.draw();
    assert!(r.screen.cursor().is_some(), "the line stays open");
    r.press(KeyCode::Tab);
    assert!(r.draw().contains("stop everything"));
    assert!(r.none_sent());
}

/// The row at the bottom that names the keys, however many rows it takes.
fn foot(shown: &str) -> String {
    let rows: Vec<&str> = shown.lines().map(str::trim).collect();
    rows[rows.len().saturating_sub(4)..].join(" ")
}

/// Tab names what it does now: the quick start until something is suggested, and again after.
#[test]
fn the_keys_at_the_bottom_follow_the_suggestion() {
    let sizes = [(48, 15), (80, 24), (100, 30), (160, 40)];
    for (locale, start, fill) in [
        (Locale::Ko, "Tab 빠른 시작", "Tab 채우기"),
        (Locale::En, "Tab quick start", "Tab fill in"),
    ] {
        for size in sizes {
            // The page that opens by itself, then the line that `/` opens.
            for asked in [false, true] {
                let mut r = first_page(locale, &["C00013 release"]);
                r.size = size;
                r.settle();
                if asked {
                    r.key('/');
                }
                let says = |r: &mut Rig, yes: &str, no: &str| {
                    let shown = r.draw();
                    let foot = foot(&shown);
                    assert!(
                        foot.contains(yes) && !foot.contains(no),
                        "{size:?}\n{shown}"
                    );
                };
                says(&mut r, start, fill);
                r.key('C');
                r.until_shown(T::SuggestFill.text(locale));
                says(&mut r, fill, start);
                r.press(KeyCode::Tab);
                r.settle();
                says(&mut r, start, fill);
                assert!(r.none_sent());
            }
        }
    }
}

/// The longest sentences that the engine offers in English, beside the longer names of the keys.
#[test]
fn the_chosen_one_is_whole_beside_the_keys_in_english() {
    let offers = ["stop C00013", "stop everything"];
    for size in [(48, 15), (80, 24), (100, 30), (160, 40)] {
        let mut r = first_page(Locale::En, &offers);
        r.size = size;
        r.settle();
        for c in "st".chars() {
            r.key(c);
            r.draw();
        }
        r.until_shown(T::SuggestFill.text(Locale::En));
        for n in [1, 0] {
            r.press(KeyCode::Down);
            let shown = r.draw();
            assert!(shown.contains(&format!("▸ {}", offers[n])), "{shown}");
            let pick = shown.contains(T::SuggestPick.text(Locale::En));
            assert_eq!(pick, size.0 > 48 || n == 0, "{shown}");
        }
    }
}
