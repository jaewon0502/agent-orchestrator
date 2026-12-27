//! A full stop on the page of a running goal. The engine calls itself paused then too, and the
//! page does not (DESIGN.md §25.5).
#[path = "support/operate.rs"]
mod rig;

use orch_contract::Locale;
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};

const LOCALES: [(Locale, &str); 2] = [(Locale::Ko, "ko"), (Locale::En, "en")];
const SIZES: [(u16, u16); 3] = [(100, 36), (60, 30), (48, 15)];

/// A running goal while the engine is in this state for this reason, with these stops.
fn running(locale: &str, state: &str, reason: Option<&str>, stops: &[(&str, &[&str])]) -> Value {
    let mut data = scenario("home_running");
    data["script"] = json!([]);
    data["snapshot"]["modes"]["locale"] = json!(locale);
    let engine = &mut data["snapshot"]["engine"];
    engine["state"] = json!(state);
    engine["paused_reason"] = json!(reason);
    let stops = stops
        .iter()
        .map(|(scope, targets)| json!({"scope": scope, "targets": targets, "since": 1765399970.0}));
    engine["stops"] = stops.collect();
    data
}

/// The page of the running goal as words only, since a narrow window breaks its lines.
fn page(data: &Value, level: u8, size: (u16, u16)) -> (String, String) {
    let mut r = Rig::home_at(data, 0.0, level);
    r.size = size;
    let shown = r.draw_goal();
    (shown.split_whitespace().collect(), shown)
}

fn has(page: &str, text: &str) -> bool {
    page.contains(&text.split_whitespace().collect::<String>())
}

fn scope(l: Locale) -> String {
    format!("{}: {}", T::StopScope.text(l), T::StopScopeAll.text(l))
}

#[test]
fn a_full_stop_is_not_called_a_pause() {
    for (l, name) in LOCALES {
        let data = running(name, "paused", Some("human"), &[("all", &[])]);
        for level in [OPERATE, STOP_ONLY, READ_ONLY] {
            for size in SIZES {
                let (words, shown) = page(&data, level, size);
                let at = format!("{name} {level} {size:?}\n{shown}");
                for text in [T::Stopped.text(l), &scope(l)] {
                    assert!(has(&words, text), "{text} {at}");
                }
                for text in [T::EnginePaused, T::Paused, T::WhyHuman] {
                    assert!(!has(&words, text.text(l)), "{text:?} {at}");
                }
            }
        }
    }
}

/// Every other state keeps its line, its reason and its scope.
#[test]
fn what_is_no_full_stop_is_told_as_before() {
    for (l, name) in LOCALES {
        let repo: &[(&str, &[&str])] = &[("repo", &["R1"])];
        for (state, reason, stops, line) in [
            (
                "paused",
                Some("human"),
                &[][..],
                Some((T::EnginePaused, T::WhyHuman)),
            ),
            (
                "paused",
                Some("human"),
                repo,
                Some((T::EnginePaused, T::WhyHuman)),
            ),
            (
                "paused",
                Some("lease_lost"),
                &[][..],
                Some((T::EnginePaused, T::WhyLease)),
            ),
            (
                "stopped",
                None,
                &[][..],
                Some((T::EngineStopped, T::NotGiven)),
            ),
            (
                "stopped",
                None,
                &[("all", &[][..])][..],
                Some((T::EngineStopped, T::NotGiven)),
            ),
            ("running", None, repo, None),
            ("running", None, &[][..], None),
        ] {
            for size in SIZES {
                let (words, shown) = page(&running(name, state, reason, stops), OPERATE, size);
                let at = format!("{name} {state} {reason:?} {stops:?} {size:?}\n{shown}");
                match line {
                    Some((state, why)) => {
                        let (state, why) = (state.text(l), why.text(l));
                        let line = format!("{state} · {}: {why}", T::Why.text(l));
                        assert!(has(&words, &line), "{at}");
                    }
                    None => {
                        for text in [T::EnginePaused, T::EngineStopped, T::Paused, T::Stopped] {
                            assert!(!has(&words, text.text(l)), "{text:?} {at}");
                        }
                    }
                }
                let repo = T::StopRepo.text(l).replace("{name}", "R1");
                let repo = format!("{}: {repo}", T::StopScope.text(l));
                let stands = stops.iter().any(|(scope, _)| *scope == "repo");
                assert_eq!(has(&words, &repo), stands, "{at}");
            }
        }
    }
}
