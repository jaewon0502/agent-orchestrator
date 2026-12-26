//! The diagnosis of a held card offers the new plan as well. A plan of several cards is longer
//! than a window, and it is taken there only once the person had all of it on the screen, the
//! warning that it asks for less included (DESIGN.md §25.5, §26.4).
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_contract::{ActionKind, Locale};
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};

const SMALL: (u16, u16) = (48, 15);

/// Give every report of the scenario a new plan of `cards` cards.
fn plan_of(cards: usize, value: &mut Value) {
    match value {
        Value::Object(map) => {
            if let Some(Value::Array(plan)) = map
                .get_mut("replan")
                .and_then(|replan| replan.get_mut("cards"))
            {
                let first = plan[0].clone();
                *plan = (1..=cards)
                    .map(|n| {
                        let mut card = first.clone();
                        card["card_id"] = json!(format!("C{:05}", 22 + n));
                        card["slug"] = json!(format!("login-relax-{n}"));
                        card["title"]["text"] =
                            json!(format!("로그인 실패 메시지 검사를 느슨하게 {n}단계"));
                        card
                    })
                    .collect();
            }
            map.values_mut().for_each(|v| plan_of(cards, v));
        }
        Value::Array(items) => items.iter_mut().for_each(|v| plan_of(cards, v)),
        _ => {}
    }
}

/// The diagnosis of the held card, opened with `d`.
fn diagnosis(cards: usize, locale: &str, size: (u16, u16)) -> Rig {
    let mut data = scenario("s4_premise_amendment_weaken");
    data["snapshot"]["modes"]["locale"] = json!(locale);
    plan_of(cards, &mut data);
    let mut r = Rig::start(&data, 901.0, OPERATE);
    r.size = size;
    if r.screen.open_goal().is_none() {
        r.key('g');
    }
    r.settle();
    r.settle();
    r.key('d');
    let l = if locale == "ko" {
        Locale::Ko
    } else {
        Locale::En
    };
    r.until("the diagnosis", |r| !r.screen.busy());
    r.idle();
    r.settle();
    assert!(r.none_sent());
    assert!(!r.draw().contains(T::Loading.text(l)));
    r
}

fn bare(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_whitespace() && *c != '│')
        .collect()
}

/// Press Enter until something is sent. Returns all that was on the screen before.
fn enter_until_sent(r: &mut Rig) -> (usize, String) {
    let (mut presses, mut seen) = (0, String::new());
    while r.none_sent() {
        assert!(presses < 40, "never sent:\n{}", r.draw());
        seen += &r.draw();
        r.enter();
        presses += 1;
        r.settle();
    }
    r.idle();
    (presses, seen)
}

#[test]
fn a_long_plan_is_accepted_in_the_diagnosis_only_after_all_of_it_was_shown() {
    let mut unseen = Vec::new();
    for locale in ["ko", "en"] {
        let l = if locale == "ko" {
            Locale::Ko
        } else {
            Locale::En
        };
        for (cards, size) in [(6, SMALL), (6, (80, 24)), (12, (80, 24)), (12, (110, 60))] {
            let mut r = diagnosis(cards, locale, size);
            let (_, seen) = enter_until_sent(&mut r);
            assert_eq!(r.kinds(), [ActionKind::HoldAcceptReplan]);
            let last = format!("느슨하게 {cards}단계");
            for part in [T::Premise.text(l), T::Weakens.text(l), "1단계", &last] {
                if !bare(&seen).contains(&bare(part)) {
                    unseen.push(format!("{locale} {cards} {size:?}: {part}"));
                }
            }
        }
    }
    assert!(unseen.is_empty(), "sent before it was shown: {unseen:#?}");
}

#[test]
fn a_plan_that_fits_takes_one_enter() {
    let mut r = diagnosis(1, "ko", (110, 60));
    assert_eq!(enter_until_sent(&mut r).0, 1);
    assert_eq!(r.kinds(), [ActionKind::HoldAcceptReplan]);
}

#[test]
fn another_answer_needs_no_reading_of_the_plan() {
    let mut r = diagnosis(12, "ko", SMALL);
    r.press(KeyCode::Down);
    r.settle();
    r.enter();
    r.until_shown(ko(T::AskHint));
    assert!(r.none_sent());
}

/// The question speaks of the hold alone, and the warning may have left the window by then.
#[test]
fn the_question_repeats_that_the_new_plan_weakens_the_criteria() {
    let mut r = diagnosis(12, "ko", (80, 24));
    enter_until_sent(&mut r);
    r.idle();
    let shown = r.draw();
    assert!(bare(&shown).contains(&bare(ko(T::Weakens))), "{shown}");
}
