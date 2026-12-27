//! The questions, the design and the plan while a person has to resume first: the engine starts
//! no call for them, and the page does not say that they are being made (DESIGN.md §25, §27.7).
#[path = "support/operate.rs"]
mod rig;

use orch_contract::Locale;
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};

const LOCALES: [(Locale, &str); 2] = [(Locale::Ko, "ko"), (Locale::En, "en")];
const SIZES: [(u16, u16); 3] = [(100, 36), (60, 30), (48, 15)];
const LEVELS: [u8; 3] = [OPERATE, STOP_ONLY, READ_ONLY];

#[derive(Clone, Copy, Debug)]
enum Step {
    Questions,
    Design,
    Plan,
}

const STEPS: [Step; 3] = [Step::Questions, Step::Design, Step::Plan];

impl Step {
    fn making(self) -> T {
        match self {
            Self::Questions => T::MakingQuestions,
            Self::Design => T::MakingBlueprint,
            Self::Plan => T::MakingPlan,
        }
    }

    fn stage(self) -> T {
        match self {
            Self::Questions => T::Intake,
            Self::Design => T::Blueprint,
            Self::Plan => T::Plan,
        }
    }

    /// The step before its answer came. `runs`: the engine has a call for it.
    fn data(self, locale: &str, runs: bool) -> Value {
        let mut data = scenario(match self {
            Self::Questions => "s0_three_questions",
            Self::Design => "s1_cli",
            Self::Plan => "s3_plan_facts",
        });
        data["script"] = json!([]);
        data["snapshot"]["modes"]["locale"] = json!(locale);
        let run = json!({"started_at": 1765399960.0, "eta": null});
        data["snapshot"]["phase0"][0]["running"] = if runs { run } else { Value::Null };
        data
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Held {
    /// This repository changed outside orch.
    Repo(&'static str),
    Pause,
    All,
}

const HELD: [Held; 3] = [Held::Repo("R1"), Held::Pause, Held::All];

fn held(mut data: Value, by: Held) -> Value {
    let engine = &mut data["snapshot"]["engine"];
    if let Held::Repo(repo) = by {
        engine["stops"] = json!([{"scope": "repo", "targets": [repo], "since": 1765399970.0}]);
        let other = scenario("home_repo_changed");
        let mut row = other["snapshot"]["todo"]["decide_now"][0].clone();
        row["item_id"] = json!(format!("resume_scope:{repo}"));
        row["target"]["id"] = json!(repo);
        row["title"]["args"]["repo_id"] = json!(repo);
        data["snapshot"]["todo"]["decide_now"] = json!([row]);
        data["responses"] = other["responses"].clone();
        for response in data["responses"].as_array_mut().unwrap() {
            if let Some(events) = response.get_mut("events") {
                let ours = ["engine_health", "todo_removed"];
                let events = events.as_array_mut().unwrap();
                events.retain(|e| ours.contains(&e["kind"].as_str().unwrap()));
            }
        }
        return data;
    }
    engine["state"] = json!("paused");
    engine["paused_reason"] = json!("human");
    if by == Held::All {
        engine["stops"] = json!([{"scope": "all", "targets": [], "since": 1765399970.0}]);
    }
    data
}

/// The page of the goal, as it is drawn and as words only: a narrow window breaks its lines.
fn page(data: &Value, level: u8, size: (u16, u16)) -> (String, String) {
    let mut r = Rig::home_at(data, 0.0, level);
    // Questions may have opened it already, and `g` would leave it.
    if r.screen.open_goal().is_none() {
        r.draw_goal();
    }
    r.size = size;
    let shown = r.draw();
    assert!(r.screen.open_goal().is_some(), "no page:\n{shown}");
    (shown.split_whitespace().collect(), shown)
}

fn has(page: &str, text: &str) -> bool {
    page.contains(&text.split_whitespace().collect::<String>())
}

/// It says that it makes this, and for how long.
fn makes(l: Locale, step: Step, page: &str) -> bool {
    let line = format!("{} {}", step.making().text(l), T::Elapsed.text(l));
    has(page, &line)
}

type Case = (Step, (Locale, &'static str), (u16, u16), u8);

fn cases() -> Vec<Case> {
    let mut all = Vec::new();
    for step in STEPS {
        for locale in LOCALES {
            for size in SIZES {
                all.extend(LEVELS.map(|level| (step, locale, size, level)));
            }
        }
    }
    all
}

/// The page says what holds the step, and nothing of one at work.
#[test]
fn nothing_is_said_to_be_made_before_the_resume() {
    let wrong = side_by_side(cases(), |(step, (l, name), size, level)| {
        let mut wrong = Vec::new();
        for by in HELD {
            let (words, shown) = page(&held(step.data(name, false), by), level, size);
            let tells = match by {
                Held::Repo(_) => {
                    let row = match l {
                        Locale::En => "Review the changes made to repo R1 outside orch",
                        _ => "orch 밖에서 바뀐 저장소 R1 확인",
                    };
                    let way = has(&words, T::StoppedInPart.text(l)) == (level == OPERATE);
                    has(&words, row) && way
                }
                Held::Pause => has(&words, T::Paused.text(l)),
                Held::All => has(&words, T::Stopped.text(l)),
            };
            let made = has(&words, step.making().text(l)) || has(&words, T::Elapsed.text(l));
            let halted = format!("{} · {}", step.stage().text(l), T::HomeHalted.text(l));
            if made || !tells || !has(&words, &halted) {
                wrong.push(format!("{step:?} {by:?} {name} {size:?} {level}\n{shown}"));
            }
        }
        wrong
    });
    assert!(wrong.is_empty(), "{} {}", wrong.len(), wrong.join("\n"));
}

/// A call that began before goes on to its end. The same without a stop, and with one that is
/// not of this repository.
#[test]
fn what_goes_on_is_said_to_go_on() {
    let wrong = side_by_side(cases(), |(step, (l, name), size, level)| {
        let mut all = vec![
            ("a call".to_owned(), step.data(name, true)),
            ("no call yet".to_owned(), step.data(name, false)),
            (
                "another repository".to_owned(),
                held(step.data(name, false), Held::Repo("R2")),
            ),
        ];
        let still = |by| (format!("a call, {by:?}"), held(step.data(name, true), by));
        all.extend(HELD.map(still));
        let mut wrong = Vec::new();
        for (why, data) in all {
            let (words, shown) = page(&data, level, size);
            if !makes(l, step, &words) {
                wrong.push(format!("{step:?} {why} {name} {size:?} {level}\n{shown}"));
            }
        }
        wrong
    });
    assert!(wrong.is_empty(), "{} {}", wrong.len(), wrong.join("\n"));
}

#[test]
fn after_the_resume_it_is_made_again() {
    for step in STEPS {
        for (l, name) in LOCALES {
            let mut r = Rig::home(&held(step.data(name, false), Held::Repo("R1")));
            r.enter();
            r.until("the resume", |r| r.sent().len() == 1 && !r.screen.busy());
            r.settle();
            r.enter();
            r.until("the yes", |r| r.sent().len() == 2 && !r.screen.busy());
            r.refresh();
            r.settle();
            let words: String = r.draw_goal().split_whitespace().collect();
            assert!(makes(l, step, &words), "{step:?} {name}\n{}", r.draw());
        }
    }
}

/// The session as the first news of the scenario that `shows` asks for has it.
fn answered(name: &str, locale: &str, shows: impl Fn(&Value) -> bool) -> Value {
    let mut data = scenario(name);
    let script = data["script"].as_array().unwrap();
    let mut sessions = script.iter().map(|s| &s["event"]["session"]);
    let session = sessions
        .find(|s| s.is_object() && shows(s))
        .unwrap()
        .clone();
    data["snapshot"]["goals"][0]["phase"] = session["phase"].clone();
    data["snapshot"]["phase0"][0] = session;
    data["snapshot"]["modes"]["locale"] = json!(locale);
    data["script"] = json!([]);
    data
}

/// What waits for the answer of a person, or failed, is not held by a stop.
#[test]
fn what_waits_for_the_person_does_not_stand_still() {
    for (l, name) in LOCALES {
        let asks = |s: &Value| s["questions"].as_array().is_some_and(|q| !q.is_empty());
        let designed = |s: &Value| s["blueprint"].is_object();
        let planned = |s: &Value| s["phase"] == "launching" && s["plan"].is_object();
        let mut failed = scenario("s2_local_fail");
        failed["snapshot"]["modes"]["locale"] = json!(name);
        let mut r = Rig::home_at(&failed, 60.0, OPERATE);
        r.draw_goal();
        let state = r.mock.lock().unwrap().state().clone();
        assert!(state.phase0[0].failure.is_some());
        failed["snapshot"] = serde_json::to_value(&state).unwrap();
        failed["script"] = json!([]);
        for (what, data) in [
            ("questions", answered("s0_three_questions", name, asks)),
            ("design", answered("s1_cli", name, designed)),
            ("launch", answered("s3_plan_facts", name, planned)),
            ("failure", failed),
        ] {
            for by in HELD {
                for size in SIZES {
                    let (words, shown) = page(&held(data.clone(), by), OPERATE, size);
                    let at = format!("{what} {by:?} {name} {size:?}\n{shown}");
                    for step in [T::Intake, T::Questions, T::Blueprint, T::Prepare, T::Plan] {
                        let halted = format!("{} · {}", step.text(l), T::HomeHalted.text(l));
                        assert!(!has(&words, &halted), "{at}");
                    }
                }
            }
        }
    }
}
