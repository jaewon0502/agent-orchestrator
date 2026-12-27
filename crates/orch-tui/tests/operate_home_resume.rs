//! What stands still, on a home without a running goal: Enter resumes it there, so its row is a
//! decision and not one to look at (DESIGN.md §26.4).
#[path = "support/operate.rs"]
mod rig;

use orch_contract::{ActionKind, ActionParams, Locale};
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};

const LOCALES: [(Locale, &str); 2] = [(Locale::Ko, "ko"), (Locale::En, "en")];
const SIZES: [(u16, u16); 3] = [(100, 36), (60, 30), (48, 15)];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Stop {
    /// Everything, by a person.
    All,
    /// The queue.
    Pause,
    /// The repository changed outside orch.
    Repo,
    Vendor,
    /// One card, whose goal has no page.
    Card,
}

const STOPS: [Stop; 5] = [Stop::All, Stop::Pause, Stop::Repo, Stop::Vendor, Stop::Card];

impl Stop {
    fn scope(self) -> (&'static str, Option<&'static str>) {
        match self {
            Self::All | Self::Pause => ("all", None),
            Self::Repo => ("repo", Some("R1")),
            Self::Vendor => ("vendor", Some("anthropic")),
            Self::Card => ("card", Some("C00024")),
        }
    }

    /// §26.4: only the end of a full stop and a changed repository ask the person once more.
    fn asks(self) -> bool {
        matches!(self, Self::All | Self::Repo)
    }

    fn row(self) -> Value {
        let first = |name| scenario(name)["snapshot"]["todo"]["decide_now"][0].clone();
        match self {
            Self::All => first("confirm_modal_human_only"),
            Self::Repo => first("home_repo_changed"),
            Self::Card => first("home_stopped"),
            Self::Pause => {
                let mut row = first("home_stopped");
                row["item_id"] = json!("resume_pause:all");
                row["kind"] = json!("resume_pause");
                row["title"]["key"] = json!("todo.resume_pause.title");
                row["target"] = Value::Null;
                row
            }
            Self::Vendor => {
                let mut row = first("home_stopped");
                row["item_id"] = json!("resume_scope:anthropic");
                row["target"] = Value::Null;
                row
            }
        }
    }

    fn responses(self) -> Value {
        let mut responses = match self {
            Self::All => scenario("confirm_modal_human_only")["responses"].clone(),
            Self::Repo => scenario("home_repo_changed")["responses"].clone(),
            _ => json!([{"match": {"action": "resume"},
                "response": {"request_id": "", "status": "done"}}]),
        };
        // What follows is about the goals of the other scenario.
        for response in responses.as_array_mut().unwrap() {
            response["events"] = json!([]);
        }
        responses
    }
}

/// These stand still while the only goal is being prepared.
fn preparing(stops: &[Stop], locale: &str) -> Value {
    let mut data = scenario("s2_progress_ok");
    let goals = data["snapshot"]["goals"].as_array().unwrap();
    assert!(goals.len() == 1 && goals[0]["phase"] == "preparing");
    data["script"] = json!([]);
    data["snapshot"]["modes"]["locale"] = json!(locale);
    let rows: Vec<_> = stops.iter().map(|stop| stop.row()).collect();
    data["snapshot"]["todo"] = json!({"decide_now": rows, "fyi": []});
    data["responses"] = stops[0].responses();
    let engine = &mut data["snapshot"]["engine"];
    let mut standing = Vec::new();
    for stop in stops {
        if matches!(stop, Stop::All | Stop::Pause) {
            engine["state"] = json!("paused");
            engine["paused_reason"] = json!("human");
        }
        if *stop != Stop::Pause {
            let (scope, target) = stop.scope();
            let targets: Vec<_> = target.into_iter().collect();
            standing.push(json!({"scope": scope, "targets": targets, "since": 1765399970.0}));
        }
    }
    engine["stops"] = json!(standing);
    if stops.contains(&Stop::Card) {
        let other = scenario("home_stopped");
        let mut cards = other["snapshot"]["cards"].as_array().unwrap().iter();
        let card = cards.find(|c| c["card_id"] == "C00024").unwrap();
        data["snapshot"]["cards"] = json!([card]);
    }
    data
}

/// The same without any goal.
fn alone(stop: Stop, locale: &str) -> Value {
    let mut data = preparing(&[stop], locale);
    data["snapshot"]["goals"] = json!([]);
    data["snapshot"]["phase0"] = json!([]);
    data
}

/// A text of the screen with its values in place.
fn said(l: Locale, text: T, values: &[(&str, &str)]) -> String {
    let fill = |s: String, (name, value): &(&str, &str)| s.replace(&format!("{{{name}}}"), value);
    values.iter().fold(text.text(l).to_owned(), fill)
}

/// What the home says when all of its `n` rows are decisions.
fn decisions(l: Locale, shown: &str, n: usize) -> bool {
    let n = n.to_string();
    let counts = [T::HomeDecisions, T::HomeDecisionsShort];
    counts
        .iter()
        .any(|t| shown.contains(&said(l, *t, &[("n", &n)])))
}

/// The list calls the selected row one to look at, and so does the head, which says of a full
/// stop only that everything stands.
fn only_to_look_at(l: Locale, shown: &str, stop: Stop) -> bool {
    let head = match stop {
        Stop::All => T::HomeStopped.text(l).to_owned(),
        _ => said(l, T::HomeOnlyView, &[("n", "1")]),
    };
    shown.contains(T::HomeReadOnly.text(l)) && shown.contains(&head)
}

#[test]
fn what_enter_resumes_is_a_decision_without_a_running_goal() {
    let mut wrong = Vec::new();
    for (l, name) in LOCALES {
        for stop in STOPS {
            for data in [preparing(&[stop], name), alone(stop, name)] {
                let mut r = Rig::home(&data);
                for size in SIZES {
                    r.size = size;
                    let shown = r.draw();
                    let head = match stop {
                        Stop::All => shown.contains(T::HomeStopped.text(l)),
                        _ => decisions(l, &shown, 1),
                    };
                    let turn = shown.contains(T::HomeYourTurn.text(l));
                    if !turn || !head || shown.contains(T::HomeReadOnly.text(l)) {
                        wrong.push(format!("{stop:?} {name} {size:?}\n{shown}"));
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The home says that Enter resumes, and so it does. A full stop and a repository take a yes of
/// the person alone, and the others none (§26.4, §27.5).
#[test]
fn enter_resumes_once_and_asks_only_where_it_has_to() {
    for (l, name) in LOCALES {
        for stop in STOPS {
            for size in SIZES {
                let at = format!("{stop:?} {name} {size:?}");
                let mut r = Rig::home(&preparing(&[stop], name));
                r.size = size;
                r.settle();
                r.enter();
                r.until("the resume", |r| r.sent().len() == 1 && !r.screen.busy());
                let sent = &r.sent()[0];
                let (scope, target) = stop.scope();
                let resume = ActionParams::Resume {
                    scope: scope.into(),
                    target: target.map(Into::into),
                };
                assert_eq!(sent.params, resume, "{at}");
                let row = stop.row();
                assert_eq!(sent.item_id.as_deref(), row["item_id"].as_str(), "{at}");
                assert_eq!(sent.expect.item_version, row["version"].as_i64(), "{at}");
                let shown = r.draw();
                let asked = shown.contains(T::HumanOnly.text(l));
                assert_eq!(asked, stop.asks(), "{at}\n{shown}");
                if asked {
                    r.settle();
                    r.enter();
                    r.until("the yes", |r| r.sent().len() == 2 && !r.screen.busy());
                }
                r.idle();
                let both = [ActionKind::Resume, ActionKind::Confirm];
                assert_eq!(r.kinds(), both[..1 + usize::from(asked)], "{at}");
            }
        }
    }
}

/// Without the right to act nobody can resume anything.
#[test]
fn without_the_right_to_act_a_stop_is_only_to_look_at() {
    for (l, name) in LOCALES {
        for stop in STOPS {
            for level in [STOP_ONLY, READ_ONLY] {
                let mut r = Rig::home_at(&preparing(&[stop], name), 0.0, level);
                for size in SIZES {
                    r.size = size;
                    let shown = r.draw();
                    let looks = only_to_look_at(l, &shown, stop);
                    assert!(looks, "{stop:?} {level} {size:?}\n{shown}");
                }
                r.settle();
                r.enter();
                r.idle();
                assert!(r.none_sent(), "{stop:?} {level}");
            }
        }
    }
}

/// Each row counts once, and the row that lifts a pause stands on the line of the engine among
/// what holds things up.
#[test]
fn a_pause_and_a_changed_repository_count_once_each() {
    for (l, name) in LOCALES {
        let shown = Rig::home(&preparing(&[Stop::Pause, Stop::Repo], name)).draw();
        assert!(decisions(l, &shown, 2), "{shown}");
        let held = said(l, T::HomeBlockers, &[("n", "2")]);
        assert!(shown.contains(&held), "{shown}");
        let shown = Rig::home(&preparing(&[Stop::Pause], name)).draw();
        let held = said(l, T::HomeBlockers, &[("n", "1")]);
        assert!(shown.contains(&held), "{shown}");
    }
}

/// A row counts for what its own Enter does here, not for its kind.
#[test]
fn a_stop_that_enter_does_not_lift_is_no_decision() {
    for (l, name) in LOCALES {
        for stop in STOPS {
            // The engine offers nothing on the row.
            let mut data = preparing(&[stop], name);
            data["snapshot"]["todo"]["decide_now"][0]["actions"] = json!([]);
            let shown = Rig::home(&data).draw();
            assert!(only_to_look_at(l, &shown, stop), "{stop:?}\n{shown}");
        }

        // Two vendors stand still, and the row does not say which one it means.
        let mut data = preparing(&[Stop::Vendor], name);
        data["snapshot"]["engine"]["stops"][0]["targets"] = json!(["anthropic", "openai"]);
        // Enter opens the page of the goal of this card, which lists no such row yet.
        let mut card = preparing(&[Stop::Card], name);
        card["snapshot"]["cards"][0]["goal_id"] = card["snapshot"]["goals"][0]["goal_id"].clone();
        for (stop, data) in [(Stop::Vendor, data), (Stop::Card, card)] {
            let mut r = Rig::home(&data);
            let shown = r.draw();
            assert!(only_to_look_at(l, &shown, stop), "{stop:?}\n{shown}");
            r.enter();
            r.idle();
            assert!(r.none_sent(), "{stop:?}");
        }

        // A row beside it that no page can answer.
        let mut data = preparing(&[Stop::Repo], name);
        let running = scenario("home_running");
        let rows = running["snapshot"]["todo"]["decide_now"].as_array();
        let mut rows = rows.unwrap().iter();
        let other = rows.find(|row| row["kind"] == "package_request");
        let mut other = other.unwrap().clone();
        other["actions"] = json!([]);
        let rows = data["snapshot"]["todo"]["decide_now"].as_array_mut();
        rows.unwrap().push(other);
        let shown = Rig::home(&data).draw();
        let mixed = said(l, T::HomeMixed, &[("n", "1"), ("others", "1")]);
        assert!(shown.contains(&mixed), "{shown}");
    }
}
