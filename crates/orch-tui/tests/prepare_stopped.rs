//! The page of a preparation whose repository changed outside orch: the engine stands still until
//! a person accepts it, and the page says so (DESIGN.md §25.3, §7.1).
#[path = "support/operate.rs"]
mod rig;

use orch_contract::Locale;
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};

const LOCALES: [(Locale, &str); 2] = [(Locale::Ko, "ko"), (Locale::En, "en")];
const SIZES: [(u16, u16); 3] = [(100, 36), (60, 30), (48, 15)];

/// The first step is at work, and nothing stands still.
fn working(locale: &str) -> Value {
    let mut data = scenario("s2_progress_ok");
    data["script"] = json!([]);
    let s = &mut data["snapshot"];
    assert!(s["goals"][0]["phase"] == "preparing" && s["goals"][0]["repo_id"] == "R1");
    s["modes"]["locale"] = json!(locale);
    s["phase0"][0]["prepare"] = json!({"steps": [["canonical", "running"], ["seed_tree", "pending"]],
        "failed_detail": null, "log_tail": []});
    data
}

/// The engine found another commit on the main of this repository. It leaves the steps as they were.
fn stopped(locale: &str, repo: &str) -> Value {
    let mut data = working(locale);
    let other = scenario("home_repo_changed");
    let mut row = other["snapshot"]["todo"]["decide_now"][0].clone();
    row["item_id"] = json!(format!("resume_scope:{repo}"));
    row["target"]["id"] = json!(repo);
    row["title"]["args"]["repo_id"] = json!(repo);
    row["repo_changes"] = json!([{"key": "repo_change.main", "args": {}, "text_args": {}}]);
    data["snapshot"]["todo"]["decide_now"] = json!([row]);
    data["snapshot"]["engine"]["stops"] =
        json!([{"scope": "repo", "targets": [repo], "since": 1765399970.0}]);
    data["responses"] = other["responses"].clone();
    // What else follows there is about the cards of the other goal.
    for response in data["responses"].as_array_mut().unwrap() {
        if let Some(events) = response.get_mut("events") {
            let ours = ["engine_health", "todo_removed"];
            events
                .as_array_mut()
                .unwrap()
                .retain(|e| ours.contains(&e["kind"].as_str().unwrap()));
        }
    }
    data
}

/// The page of the goal.
fn open(data: &Value, level: u8) -> Rig {
    let mut r = Rig::home_at(data, 0.0, level);
    r.draw_goal();
    r
}

/// The page as words only, since a narrow window breaks its lines.
fn page(r: &mut Rig) -> String {
    r.draw().split_whitespace().collect()
}

fn has(page: &str, text: &str) -> bool {
    page.contains(&text.split_whitespace().collect::<String>())
}

fn head(l: Locale) -> String {
    format!("{} · {}", T::Prepare.text(l), T::HomeHalted.text(l))
}

fn at_work(l: Locale) -> String {
    format!("… {}", T::StepCanonical.text(l))
}

fn goes_on(l: Locale, page: &str) -> bool {
    has(page, T::MakingReady.text(l)) && has(page, &at_work(l)) && !has(page, &head(l))
}

#[test]
fn a_preparation_whose_repository_changed_says_that_it_stands_still() {
    for (l, name) in LOCALES {
        for size in SIZES {
            let mut r = open(&stopped(name, "R1"), OPERATE);
            r.size = size;
            let shown = page(&mut r);
            let (review, change) = match l {
                Locale::En => (
                    "Review the changes made to repo R1 outside orch",
                    "The default branch has other commits",
                ),
                _ => (
                    "orch 밖에서 바뀐 저장소 R1 확인",
                    "기본 브랜치에 다른 커밋이 있음",
                ),
            };
            let rest = format!("· {}", T::StepCanonical.text(l));
            for text in [&*head(l), review, change, T::StoppedInPart.text(l), &rest] {
                assert!(has(&shown, text), "{name} {size:?} {text}\n{}", r.draw());
            }
            for text in [T::MakingReady.text(l), T::LeftUnknown.text(l), &at_work(l)] {
                assert!(!has(&shown, text), "{name} {size:?} {text}\n{}", r.draw());
            }
        }
    }
}

/// Nothing is said of a stop that is not known to hold this goal.
#[test]
fn a_preparation_that_goes_on_stays_as_it_was() {
    for (l, name) in LOCALES {
        let mut last_turn = stopped(name, "R1");
        last_turn["snapshot"]["phase0"][0]["running"] =
            json!({"started_at": 1765399960.0, "eta": null});
        let mut vendor = working(name);
        vendor["snapshot"]["engine"]["stops"] =
            json!([{"scope": "vendor", "targets": ["R1"], "since": 1765399970.0}]);
        for (what, data) in [
            ("nothing stands still", working(name)),
            ("another repository", stopped(name, "R2")),
            ("the engine still ends it", last_turn),
            ("a vendor", vendor),
        ] {
            for size in SIZES {
                let mut r = open(&data, OPERATE);
                r.size = size;
                assert!(
                    goes_on(l, &page(&mut r)),
                    "{what} {name} {size:?}\n{}",
                    r.draw()
                );
            }
        }
    }
}

/// The engine as a person paused it, or stopped all of it. It calls itself paused in both.
fn held(mut data: Value, all: bool) -> Value {
    let engine = &mut data["snapshot"]["engine"];
    engine["state"] = json!("paused");
    engine["paused_reason"] = json!("human");
    if all {
        let stop = json!({"scope": "all", "targets": [], "since": 1765399970.0});
        engine["stops"].as_array_mut().unwrap().push(stop);
    }
    data
}

/// The line above the page tells a full stop from a pause.
fn told(l: Locale, page: &str, all: bool) -> bool {
    has(page, T::Stopped.text(l)) == all && has(page, T::Paused.text(l)) != all
}

/// Neither starts a preparation, so none is said to go on. Whether it had begun is not known.
#[test]
fn a_pause_and_a_full_stop_say_nothing_of_a_preparation_at_work() {
    for (l, name) in LOCALES {
        for all in [false, true] {
            for level in [OPERATE, STOP_ONLY, READ_ONLY] {
                for size in SIZES {
                    let mut r = open(&held(working(name), all), level);
                    r.size = size;
                    let shown = page(&mut r);
                    let at = format!("{name} all {all} {level} {size:?}\n{}", r.draw());
                    assert!(told(l, &shown, all), "{at}");
                    let step = format!("· {}", T::StepCanonical.text(l));
                    assert!(has(&shown, &step), "{at}");
                    let wrong = [T::MakingReady.text(l), T::Elapsed.text(l), &at_work(l)];
                    for text in wrong.into_iter().chain([&*head(l)]) {
                        assert!(!has(&shown, text), "{text} {at}");
                    }
                }
            }
        }
    }
}

/// A pause lets the preparation at work end, and a full stop takes a moment to end it.
#[test]
fn a_preparation_at_work_is_shown_in_a_pause_too() {
    for (l, name) in LOCALES {
        for all in [false, true] {
            let mut data = held(working(name), all);
            data["snapshot"]["phase0"][0]["running"] =
                json!({"started_at": 1765399960.0, "eta": null});
            for size in SIZES {
                let mut r = open(&data, OPERATE);
                r.size = size;
                let shown = page(&mut r);
                let right = told(l, &shown, all) && goes_on(l, &shown);
                assert!(right, "{name} all {all} {size:?}\n{}", r.draw());
            }
        }
    }
}

/// What the repository needs is said beside it, but not that nothing else stands still.
#[test]
fn a_changed_repository_is_told_in_a_pause_and_a_full_stop_too() {
    for (l, name) in LOCALES {
        for all in [false, true] {
            let mut r = open(&held(stopped(name, "R1"), all), OPERATE);
            let shown = page(&mut r);
            let right = told(l, &shown, all) && has(&shown, &head(l));
            assert!(right, "{name} all {all}\n{}", r.draw());
            assert!(!has(&shown, T::StoppedInPart.text(l)), "{}", r.draw());
        }
    }
}

/// After the resume the page is again what it was.
#[test]
fn a_lifted_pause_and_full_stop_leave_no_word() {
    for (l, name) in LOCALES {
        for all in [false, true] {
            let mut data = held(working(name), all);
            let engine = working(name)["snapshot"]["engine"].clone();
            data["script"] =
                json!([{"after_s": 1, "event": {"kind": "engine_health", "engine": engine}}]);
            let mut r = open(&data, OPERATE);
            assert!(told(l, &page(&mut r), all), "{}", r.draw());
            r.advance(2.0);
            r.until("the resume", |r| r.screen.connected());
            r.until_shown(T::MakingReady.text(l));
            let shown = page(&mut r);
            assert!(goes_on(l, &shown), "{}", r.draw());
            for text in [T::Paused, T::Stopped] {
                assert!(!has(&shown, text.text(l)), "{}", r.draw());
            }
        }
    }
}

/// Who may only look is told that it stands still, and not to lift it.
#[test]
fn without_the_right_to_act_the_page_only_tells() {
    for (l, name) in LOCALES {
        for level in [STOP_ONLY, READ_ONLY] {
            let mut r = open(&stopped(name, "R1"), level);
            let shown = page(&mut r);
            assert!(has(&shown, &head(l)), "{}", r.draw());
            assert!(!has(&shown, T::StoppedInPart.text(l)), "{}", r.draw());
            r.enter();
            r.idle();
            assert!(r.none_sent(), "{name} {level}");
        }
    }
}

/// A stop without its row is still a stop, and what changed is not guessed.
#[test]
fn a_stop_without_its_row_names_the_repository() {
    for (l, name) in LOCALES {
        let mut data = stopped(name, "R1");
        data["snapshot"]["todo"]["decide_now"] = json!([]);
        let mut r = open(&data, OPERATE);
        let shown = page(&mut r);
        let repo = T::StopRepo.text(l).replace("{name}", "R1");
        assert!(has(&shown, &head(l)) && has(&shown, &repo), "{}", r.draw());
        assert!(!has(&shown, T::StoppedInPart.text(l)), "{}", r.draw());
    }
}

/// The page sends the person to the home, and there its row lets the preparation go on.
#[test]
fn the_page_says_that_it_goes_on_after_the_resume() {
    for (l, name) in LOCALES {
        let mut r = Rig::home(&stopped(name, "R1"));
        let shown: String = r.draw_goal().split_whitespace().collect();
        assert!(has(&shown, &head(l)), "{}", r.draw());
        r.press(ratatui::crossterm::event::KeyCode::Esc);
        r.settle();
        r.enter();
        r.until("the resume", |r| r.sent().len() == 1 && !r.screen.busy());
        r.settle();
        r.enter();
        r.until("the yes", |r| r.sent().len() == 2 && !r.screen.busy());
        r.refresh();
        r.settle();
        let shown: String = r.draw_goal().split_whitespace().collect();
        assert!(goes_on(l, &shown), "{}", r.draw());
    }
}
