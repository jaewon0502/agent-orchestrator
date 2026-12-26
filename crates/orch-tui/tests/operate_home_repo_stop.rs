//! The stop of a repository that changed outside orch, on a home without a running goal: Enter
//! lifts it there, so it is a decision and not a row to look at (DESIGN.md §26.4).
#[path = "support/operate.rs"]
mod rig;

use orch_contract::{ActionKind, ActionParams, Locale};
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};

const LOCALES: [(Locale, &str); 2] = [(Locale::Ko, "ko"), (Locale::En, "en")];
const SIZES: [(u16, u16); 3] = [(100, 36), (60, 30), (48, 15)];

/// The only goal is being prepared when the repository stops.
fn preparing(locale: &str) -> Value {
    let mut data = scenario("s2_progress_ok");
    let changed = scenario("home_repo_changed");
    let goal = &data["snapshot"]["goals"][0];
    assert_eq!(goal["phase"], "preparing");
    assert_eq!(data["snapshot"]["goals"].as_array().unwrap().len(), 1);
    data["script"] = json!([]);
    data["snapshot"]["modes"]["locale"] = json!(locale);
    data["snapshot"]["engine"]["stops"] = changed["snapshot"]["engine"]["stops"].clone();
    data["snapshot"]["todo"] =
        json!({"decide_now": [changed["snapshot"]["todo"]["decide_now"][0]], "fyi": []});
    data["responses"] = changed["responses"].clone();
    // The rest is about the cards of the other scenario.
    let events = data["responses"][1]["events"].as_array_mut().unwrap();
    events.truncate(2);
    data
}

/// The same row without any goal.
fn alone(locale: &str) -> Value {
    let mut data = preparing(locale);
    data["snapshot"]["goals"] = json!([]);
    data["snapshot"]["phase0"] = json!([]);
    data
}

/// What the home says of `n` rows, all of them decisions.
fn decisions(l: Locale, shown: &str, n: usize) -> bool {
    let n = n.to_string();
    let counts = [T::HomeDecisions, T::HomeDecisionsShort];
    counts
        .iter()
        .any(|t| shown.contains(&t.fill(l, &[("n", &n)])))
}

fn only_to_look_at(l: Locale, shown: &str) -> bool {
    shown.contains(T::HomeReadOnly.text(l))
        && shown.contains(&T::HomeOnlyView.fill(l, &[("n", "1")]))
}

#[test]
fn the_stop_of_a_repository_is_a_decision_without_a_running_goal() {
    let mut wrong = Vec::new();
    for (l, name) in LOCALES {
        for (what, data) in [("preparing", preparing(name)), ("no goal", alone(name))] {
            let mut r = Rig::home(&data);
            for size in SIZES {
                r.size = size;
                let shown = r.draw();
                let turn = shown.contains(T::HomeYourTurn.text(l));
                if !turn || !decisions(l, &shown, 1) || only_to_look_at(l, &shown) {
                    wrong.push(format!("{what} {name} {size:?}\n{shown}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The home says that Enter resumes, and so it does: the engine asks, and one yes lifts it.
#[test]
fn enter_lifts_the_stop_of_a_repository_once() {
    for (l, name) in LOCALES {
        for size in SIZES {
            let mut r = Rig::home(&preparing(name));
            r.size = size;
            r.settle();
            r.enter();
            r.until("the question", |r| r.sent().len() == 1 && !r.screen.busy());
            let sent = &r.sent()[0];
            let resume = ActionParams::Resume {
                scope: "repo".into(),
                target: Some("R1".into()),
            };
            assert_eq!(sent.params, resume);
            assert_eq!(sent.item_id.as_deref(), Some("resume_scope:R1"));
            assert_eq!(sent.expect.item_version, Some(1));
            assert!(r.draw().contains(T::HumanOnly.text(l)), "{}", r.draw());
            r.settle();
            r.enter();
            r.until("the answer", |r| r.sent().len() == 2 && !r.screen.busy());
            r.idle();
            assert_eq!(r.kinds(), [ActionKind::Resume, ActionKind::Confirm]);
        }
    }
}

/// Without the right to act nobody can answer it.
#[test]
fn without_the_right_to_act_the_stop_is_only_to_look_at() {
    for (l, name) in LOCALES {
        for level in [STOP_ONLY, READ_ONLY] {
            let mut r = Rig::home_at(&preparing(name), 0.0, level);
            for size in SIZES {
                r.size = size;
                let shown = r.draw();
                assert!(only_to_look_at(l, &shown), "{level} {size:?}\n{shown}");
            }
            r.settle();
            r.enter();
            r.idle();
            assert!(r.none_sent(), "{level}");
        }
    }
}

/// A row counts only for what its own Enter does, whatever stands beside it.
#[test]
fn only_a_row_that_enter_answers_is_a_decision() {
    for (l, name) in LOCALES {
        // The engine offers nothing on the row.
        let mut data = preparing(name);
        data["snapshot"]["todo"]["decide_now"][0]["actions"] = json!([]);
        let shown = Rig::home(&data).draw();
        assert!(only_to_look_at(l, &shown), "{shown}");

        // Another row beside it, which no page can answer.
        let mut data = preparing(name);
        let running = scenario("home_running");
        let mut rows = running["snapshot"]["todo"]["decide_now"]
            .as_array()
            .unwrap()
            .iter();
        let mut other = rows
            .find(|row| row["kind"] == "package_request")
            .unwrap()
            .clone();
        other["actions"] = json!([]);
        data["snapshot"]["todo"]["decide_now"]
            .as_array_mut()
            .unwrap()
            .push(other);
        let shown = Rig::home(&data).draw();
        let mixed = T::HomeMixed.fill(l, &[("n", "1"), ("others", "1")]);
        assert!(shown.contains(&mixed), "{shown}");
    }
}
