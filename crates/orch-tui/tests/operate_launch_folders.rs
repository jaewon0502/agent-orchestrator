//! Screen 3 names the folders that a start runs checks in before a person starts it, also when
//! Auto confirmed the design and nobody read it (DESIGN.md §25.4).
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_contract::{ActionKind, GoalPhase, Locale};
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};

const LOW: (u16, u16) = (48, 15);
const LANGUAGES: [Locale; 2] = [Locale::Ko, Locale::En];
const WIDTHS: [u16; 4] = [48, 80, 100, 160];

/// The two keys that start a goal, and what each sends. `c` asks first.
const KEYS: [(KeyCode, ActionKind); 2] = [
    (KeyCode::Enter, ActionKind::LaunchNow),
    (KeyCode::Char('c'), ActionKind::LaunchSeedOnly),
];

fn fill(session: &mut Value, folders: &[String]) {
    let web = scenario("s1_web")["script"][0]["event"]["session"]["blueprint"].take();
    let one = &web["contracts"]["verification"]["checks"][0];
    let (mut checks, mut ids) = (Vec::new(), Vec::new());
    for folder in folders {
        let mut check = one.clone();
        let id = format!("full_test:vitest@{folder}");
        check["check_id"] = json!(id);
        check["cwd"] = json!(folder);
        checks.push(check);
        ids.push(id);
    }
    let spec = &mut session["blueprint"]["contracts"]["verification"];
    spec["checks"] = json!(checks);
    spec["m1_checks"] = json!(ids);
    spec["full_test"] = json!(ids);
}

/// A plan that waits for a person to start it, with a check in each of the folders.
fn plan(folders: &[String], locale: Locale) -> Value {
    let mut data = scenario("s3_plan_facts");
    let mut session = data["script"][0]["event"]["session"].take();
    fill(&mut session, folders);
    data["script"] = json!([]);
    data["snapshot"]["modes"]["locale"] = json!(locale);
    data["snapshot"]["goals"][0]["phase"] = session["phase"].clone();
    data["snapshot"]["phase0"][0] = session;
    data
}

fn two() -> Vec<String> {
    vec!["web".into(), "api".into()]
}

/// One of them is longer than a line of the smallest window.
fn many() -> Vec<String> {
    let long = |i: usize| format!("services/payments-gateway-europe-{i}/worker");
    let longest = "one-folder-whose-name-is-longer-than-a-line-of-the-smallest-window";
    (0..9).map(long).chain([longest.into()]).collect()
}

/// The page as it opens on a window of this size. A higher one would have shown it already.
fn opened(data: &Value, size: (u16, u16)) -> Rig {
    let mut r = Rig::opening(data, 0.0, OPERATE, false);
    r.size = size;
    r.until("a connection", |r| r.screen.connected());
    r.settle();
    if r.screen.open_goal().is_none() {
        r.key('g');
    }
    r.settle();
    r
}

fn joined(text: &str) -> String {
    text.split_whitespace().collect()
}

fn says(shown: &str, text: &str) {
    assert!(joined(shown).contains(&joined(text)), "{text}\n{shown}");
}

/// Press the key until it does what it is for. Returns the page at each press.
fn start(r: &mut Rig, (key, sends): (KeyCode, ActionKind)) -> Vec<String> {
    let mut seen = Vec::new();
    loop {
        assert!(seen.len() < 20, "never sent:\n{}", r.draw());
        assert!(r.none_sent(), "{}", r.draw());
        seen.push(joined(&r.draw()));
        r.press(key);
        if r.screen.notice() != Some(T::RowUnread) {
            break;
        }
        r.settle();
    }
    if sends == ActionKind::LaunchSeedOnly {
        assert!(r.none_sent(), "it asks first");
        r.settle();
        r.enter();
    }
    r.until("the start", |r| !r.sent().is_empty());
    assert_eq!(r.kinds(), [sends]);
    seen
}

#[test]
fn a_plan_names_the_folders_it_runs_checks_in() {
    for locale in LANGUAGES {
        for width in WIDTHS {
            for key in KEYS {
                let mut data = plan(&two(), locale);
                let row = |text: &str| format!("{} {text}", T::Checks.text(locale));
                let mut r = opened(&data, (width, 90));
                says(&r.draw(), &row("2 · vitest (web), vitest (api)"));
                r.key('s');
                r.settle();
                says(&r.draw(), &row("2 · vitest (web), vitest (api)"));
                assert_eq!(start(&mut r, key).len(), 1);

                // One that cannot run is not among them, and keeps its own row.
                data["snapshot"]["phase0"][0]["prepare"]["suites_left_out"] = json!([{
                    "check_id": "full_test:vitest@api", "runner": "vitest", "cwd": "api",
                    "reason": "person", "detail": null, "checked_at": 1.0}]);
                let shown = opened(&data, (width, 90)).draw();
                says(&shown, &row("1 · vitest (web)"));
                says(&shown, "api · vitest");
                assert!(!joined(&shown).contains("vitest(api)"), "{shown}");
            }
        }
    }
}

/// Two folders whose names look the same are two folders.
#[test]
fn a_folder_of_a_plan_with_an_unseen_character_does_not_read_as_another_one() {
    let folders = ["web".to_owned(), "web\u{200b}".to_owned()];
    for locale in LANGUAGES {
        for width in WIDTHS {
            let shown = opened(&plan(&folders, locale), (width, 90)).draw();
            says(&shown, r"2 · vitest (web), vitest (web\u{200b})");
        }
    }
}

#[test]
fn on_a_low_window_neither_key_starts_before_every_folder_was_shown() {
    for locale in LANGUAGES {
        for size in [LOW, (80, 15), (100, 15), (160, 15), (48, 24)] {
            for key in KEYS {
                let mut r = opened(&plan(&many(), locale), size);
                let seen = start(&mut r, key);
                assert!(seen.len() > 1 || size != LOW, "{seen:#?}");
                for folder in many() {
                    assert!(
                        seen.iter().any(|shown| shown.contains(&folder)),
                        "{size:?} {folder}\n{seen:#?}"
                    );
                }
            }
        }
    }
}

#[test]
fn another_width_or_other_checks_are_read_again() {
    for key in KEYS {
        let unread = |r: &mut Rig| {
            r.settle();
            r.settle();
            r.press(key.0);
            assert_eq!(r.screen.notice(), Some(T::RowUnread), "{}", r.draw());
            assert!(r.none_sent());
        };
        let mut data = plan(&many(), Locale::Ko);
        let mut r = opened(&data, (160, 90));
        r.size = LOW;
        unread(&mut r);

        // The same version of the design with another check.
        let mut session = data["snapshot"]["phase0"][0].clone();
        let mut more = many();
        more.push("one/more".into());
        fill(&mut session, &more);
        data["script"] = json!([{"after_s": 500.0,
            "event": {"kind": "phase0_update", "session": session}}]);
        let presses = start(&mut opened(&data, LOW), key).len();
        assert!(presses > 1);
        let mut r = opened(&data, LOW);
        for _ in 1..presses {
            r.press(key.0);
            r.settle();
        }
        assert!(r.none_sent());
        let top = "M1 demo";
        assert!(!r.draw().contains(top), "{}", r.draw());
        r.advance(501.0);
        // The engine has it first. Once the page has it too, it goes back to its top.
        r.until_shown(top);
        unread(&mut r);
        r.settle();
        let seen = start(&mut r, key);
        assert!(seen.iter().any(|shown| shown.contains("one/more")));
    }
}

/// The question of `c` stays over the page while the window changes.
#[test]
fn a_question_does_not_start_what_another_width_folded_again() {
    let mut r = opened(&plan(&many(), Locale::Ko), (160, 90));
    r.key('c');
    r.until_shown(ko(T::AskSeedOnly));
    r.size = LOW;
    r.settle();
    r.settle();
    r.enter();
    assert_eq!(r.screen.notice(), Some(T::RowUnread), "{}", r.draw());
    assert!(r.none_sent());
    assert!(!r.draw().contains(ko(T::AskSeedOnly)));
    r.settle();
    start(&mut r, KEYS[1]);
}

/// Nothing of this is asked of a plan whose checks all run at the top.
#[test]
fn a_plan_at_the_top_starts_as_before() {
    for locale in LANGUAGES {
        for size in [LOW, (80, 15), (100, 15), (160, 15), (48, 90), (160, 90)] {
            for key in KEYS {
                let mut r = opened(&plan(&[".".into()], locale), size);
                let checks = format!("{} 1 ·", T::Checks.text(locale));
                assert!(!joined(&r.draw()).contains(&joined(&checks)));
                assert_eq!(start(&mut r, key).len(), 1, "{size:?}");
            }
        }
    }
}

/// The countdown of the engine waits for nobody.
#[test]
fn an_automatic_start_goes_on_without_a_reader() {
    let mut data = scenario("s3_launch_countdown");
    for step in data["script"].as_array_mut().unwrap() {
        if step["event"]["session"]["blueprint"].is_object() {
            fill(&mut step["event"]["session"], &many());
        }
    }
    let mut r = Rig::opening(&data, 17.0, OPERATE, false);
    r.size = LOW;
    r.until("a connection", |r| r.screen.connected());
    r.settle();
    assert_eq!(r.phase(), GoalPhase::Launching);
    r.advance(60.0);
    r.settle();
    assert_eq!(r.phase(), GoalPhase::Running);
    assert!(r.none_sent());
}
