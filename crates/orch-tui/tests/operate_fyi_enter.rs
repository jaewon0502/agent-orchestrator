//! What Enter does to a note of the home, next to what the row says that it does (DESIGN.md
//! §26.4, §26.11).
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode::Esc;
use orch_contract::{ActionKind as A, ActionParams as P, Locale, TodoItem, TodoKind as K};
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};

const ROUTE: &str = "claude.main.writer";

/// Each kind of note, with the scenario and the second at which its row is there.
const NOTES: [(K, &str, f64); 13] = [
    (K::ArenaResult, "s3_arena", 0.0),
    (K::BriefingUnread, "home_running", 0.0),
    (K::CliFollowed, "home_running", 0.0),
    (K::CliRefused, "home_notices", 0.0),
    (K::LandingPending, "s5_landing_branch", 0.0),
    (K::LessonSuggest, "brief_away", 0.0),
    (K::LimitsExhausted, "home_notices", 0.0),
    (K::M1Preview, "home_card_stages", 90.0),
    (K::ModelPlanChanged, "orch_model_mismatch", 130.0),
    (K::PackageAutoInstalled, "package_auto_logged", 20.0),
    (K::PaidCredits, "home_notices", 25.0),
    (K::ProofFailed, "brief_away", 0.0),
    (K::SkillsConfirm, "skills_confirm_batch", 0.0),
];

fn data(name: &str, l: Locale) -> Value {
    let mut data = scenario(name);
    data["snapshot"]["modes"]["locale"] = json!(if l == Locale::Ko { "ko" } else { "en" });
    if name == "s3_arena" {
        // The note that is left once a design was picked.
        let events = data["responses"][2]["events"].as_array().unwrap();
        let row = events.iter().find(|e| e["item"]["urgency"] == "fyi");
        data["snapshot"]["todo"]["fyi"] = json!([row.unwrap()["item"]]);
    }
    data
}

/// The home with the first note of this kind selected.
fn on(kind: K, data: &Value, at: f64, level: u8) -> (Rig, TodoItem) {
    let mut r = Rig::home_at(data, at, level);
    r.size = (160, 50);
    let todo = r.mock.lock().unwrap().state().todo.clone();
    let mut notes: Vec<_> = todo.fyi.iter().collect();
    // The newest first (§26.4), below the decisions.
    notes.sort_by(|a, b| b.created_at.total_cmp(&a.created_at));
    let place = notes.iter().position(|row| row.kind == kind).unwrap();
    let place = todo.decide_now.len() + place + 1;
    r.key(char::from_digit(place as u32, 10).unwrap());
    r.settle();
    let of = todo.decide_now.len() + notes.len();
    assert!(r.draw().contains(&format!("{place}/{of}")), "{kind:?}");
    (r, notes[place - todo.decide_now.len() - 1].clone())
}

#[test]
fn enter_on_a_note_that_is_only_read_sends_nothing() {
    for l in [Locale::Ko, Locale::En] {
        for (kind, name, at) in NOTES {
            for level in [OPERATE, STOP_ONLY, READ_ONLY] {
                let case = format!("{kind:?} {l:?} {level}");
                let (mut r, _) = on(kind, &data(name, l), at, level);
                let before = r.draw();
                let does = |text: T| before.contains(&format!("Enter {}", text.text(l)));
                assert!(does(T::RowOpen) || does(T::RowRead), "{case}\n{before}");
                r.enter();
                r.idle();
                let after = r.draw();
                assert!(r.none_sent(), "{case}: {:?}", r.sent());
                assert_eq!(r.screen.notice(), None, "{case}");
                assert!(!after.contains(T::KeysDialog.text(l)), "{case}\n{after}");
                // It showed the note as the home says: the home itself is gone.
                assert!(before.contains(T::CueNote.text(l)), "{case}\n{before}");
                assert!(!after.contains(T::CueNote.text(l)), "{case}\n{after}");
            }
        }
    }
}

#[test]
fn a_route_is_turned_on_only_by_the_answer_to_the_question() {
    for l in [Locale::Ko, Locale::En] {
        for yes in [false, true] {
            let (mut r, row) = on(K::OfferingOff, &data("home_notices", l), 0.0, OPERATE);
            let label = match l {
                Locale::Ko => "실행 경로 켜기",
                _ => "Enable run route",
            };
            assert!(r.draw().contains(&format!("Enter {label}")), "{}", r.draw());
            r.enter();
            // The same key held down, or pressed again before the question could be read.
            r.enter();
            r.until("the question", |r| !r.screen.busy());
            r.enter();
            assert!(r.draw().contains(T::KeysDialog.text(l)), "{}", r.draw());
            assert_eq!(r.kinds(), [A::OfferingEnable]);
            let sent = &r.sent()[0];
            let offering_id = ROUTE.to_owned();
            assert_eq!(sent.params, P::OfferingEnable { offering_id });
            assert_eq!(row.route_off.unwrap().offering_id, ROUTE);
            r.settle();
            r.settle();
            if yes {
                r.enter();
                r.enter();
                r.idle();
                assert_eq!(r.kinds(), [A::OfferingEnable, A::Confirm]);
            } else {
                r.press(Esc);
                r.idle();
                assert!(!r.draw().contains(T::KeysDialog.text(l)), "{}", r.draw());
                assert_eq!(r.kinds(), [A::OfferingEnable]);
            }
            let state = r.mock.lock().unwrap().state().clone();
            let mut rows = state.todo.fyi.iter();
            assert_eq!(rows.any(|i| i.kind == K::OfferingOff), !yes);
        }
    }
}

#[test]
fn a_route_stays_off_where_nobody_may_turn_it_on() {
    for l in [Locale::Ko, Locale::En] {
        for level in [STOP_ONLY, READ_ONLY] {
            let (mut r, _) = on(K::OfferingOff, &data("home_notices", l), 0.0, level);
            r.enter();
            r.idle();
            assert!(r.none_sent());
        }
        // One that is off after a leak has no key (§27.4), so that Enter only reads.
        let mut data = data("home_notices", l);
        for row in data["snapshot"]["todo"]["fyi"].as_array_mut().unwrap() {
            row["actions"] = json!([]);
        }
        let (mut r, _) = on(K::OfferingOff, &data, 0.0, OPERATE);
        let reads = format!("Enter {}", T::RowRead.text(l));
        assert!(r.draw().contains(&reads), "{}", r.draw());
        r.enter();
        r.idle();
        assert!(r.none_sent() && r.screen.notice().is_none());
    }
}
