//! What the input line can be completed to (`ux_query("autocomplete")`, DESIGN.md §26.8, U28).
//!
//! By rule from the present state alone: the ids of orch and the words of a small table. No title,
//! reason or other text of a worker or a model is ever part of it.

use orch_contract::{
    AutocompleteCandidate, CardState, GoalPhase, Locale, MessageKey, Snapshot, TodoItem, TodoKind,
};

use super::message;

/// The most that the screen lists.
const MOST: usize = 5;

/// The sentences for `action` with their target. Files, because engine sources hold no Korean (R5).
fn sentences(locale: Locale, action: &str, target: &str) -> impl Iterator<Item = String> {
    let table = match locale {
        Locale::Ko => include_str!("autocomplete_ko.txt"),
        _ => include_str!("autocomplete_en.txt"),
    };
    let rows = table.lines().filter_map(move |line| {
        let (name, sentence) = line.split_once(' ')?;
        (name == action).then_some(sentence)
    });
    rows.map(move |sentence| sentence.replace("{}", target))
}

/// The sentences that begin with `prefix`, what waits for the person first. `stopped` are the
/// vendors and routes that were stopped once, the last one first.
pub(crate) fn candidates(
    s: &Snapshot,
    stopped: &[String],
    prefix: &str,
) -> Vec<AutocompleteCandidate> {
    let mut found: Vec<AutocompleteCandidate> = Vec::new();
    let mut offer = |label: MessageKey, action: &str, target: &str| {
        for text in sentences(s.modes.locale, action, target) {
            let longer = text.len() > prefix.len() && text.starts_with(prefix);
            if longer && found.iter().all(|c| c.text != text) {
                found.push(AutocompleteCandidate {
                    text,
                    label: message(label, &[]),
                    source: label
                        .as_str()
                        .trim_start_matches("autocomplete.")
                        .to_owned(),
                });
            }
        }
    };
    let waits = |kind| s.todo.decide_now.iter().filter(move |i| i.kind == kind);
    let id = |item: &TodoItem| item.target.as_ref().map(|t| t.id.clone());
    let stops = |scope: &str| s.engine.stops.iter().any(|stop| stop.scope == scope);
    let targets = || {
        let some = s.engine.stops.iter().filter(|stop| stop.scope != "repo");
        some.flat_map(|stop| &stop.targets)
    };

    for card in waits(TodoKind::Unhold).filter_map(id) {
        offer(MessageKey::AutocompleteHold, "release", &card);
    }
    for goal in s.goals.iter().filter(|g| g.phase == GoalPhase::Running) {
        offer(MessageKey::AutocompleteGoal, "goal", &goal.goal_id);
    }
    let paused = waits(TodoKind::ResumePause).next().is_some();
    if stops("all") || stops("repo") || paused {
        offer(MessageKey::AutocompleteTodo, "resume_all", "");
    }
    for target in targets() {
        offer(MessageKey::AutocompleteTodo, "resume", target);
    }
    if !stops("all") {
        offer(MessageKey::AutocompleteWordtable, "stop_all", "");
        if !paused {
            offer(MessageKey::AutocompleteWordtable, "pause", "");
        }
    }
    let on = |target: &String| targets().all(|stopped| stopped != target);
    let at_work = s.cards.iter().filter(|c| c.state == CardState::Running);
    for card in at_work.map(|c| &c.card_id).filter(|id| on(id)) {
        offer(MessageKey::AutocompleteWordtable, "stop", card);
    }
    for target in stopped.iter().filter(|target| on(target)) {
        offer(MessageKey::AutocompleteRecent, "stop", target);
    }
    found.truncate(MOST);
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn home(change: impl FnOnce(&mut Value)) -> Snapshot {
        let raw = include_str!("../../../orch-mock/scenarios/home_running.json");
        let mut doc: Value = serde_json::from_str(raw).unwrap();
        change(&mut doc["snapshot"]);
        serde_json::from_value(doc["snapshot"].take()).unwrap()
    }

    fn offered(s: &Snapshot, prefix: &str) -> Vec<(String, String)> {
        let found = candidates(s, &["google".into(), "openai".into()], prefix);
        for c in &found {
            assert_eq!(c.label.key.as_str(), format!("autocomplete.{}", c.source));
            assert!(c.label.args.is_empty() && c.label.text_args.is_empty());
        }
        found.into_iter().map(|c| (c.source, c.text)).collect()
    }

    fn rows(rows: &[(&str, &str)]) -> Vec<(String, String)> {
        let own = |(a, b): &(&str, &str)| ((*a).to_owned(), (*b).to_owned());
        rows.iter().map(own).collect()
    }

    #[test]
    fn the_answer_is_the_one_of_the_mock_scenario() {
        let raw = include_str!("../../../orch-mock/scenarios/autocomplete_ghost.json");
        let mut doc: Value = serde_json::from_str(raw).unwrap();
        let s: Snapshot = serde_json::from_value(doc["snapshot"].take()).unwrap();
        let found = serde_json::to_value(candidates(&s, &[], "C")).unwrap();
        assert_eq!(found, doc["queries"]["autocomplete"]);
    }

    #[test]
    fn the_state_gives_what_can_be_said_now_and_a_hold_comes_first() {
        let s = home(|_| {});
        let found = offered(&s, "C");
        assert_eq!(found.len(), MOST);
        assert_eq!(
            found[..2],
            rows(&[("hold", "C00014 보류 해제"), ("hold", "C00019 보류 해제")])
        );
        assert!(
            found[2..].iter().all(|(source, _)| source == "wordtable"),
            "{found:?}"
        );
        assert_eq!(offered(&s, "C00012"), rows(&[("wordtable", "C00012 멈춰")]));
        assert_eq!(offered(&s, "G"), rows(&[("goal", "G3")]));
        assert_eq!(offered(&s, "멈"), rows(&[("wordtable", "멈춰")]));
        assert_eq!(offered(&s, "일시"), rows(&[("wordtable", "일시정지")]));
        assert_eq!(offered(&s, "go"), rows(&[("recent", "google 멈춰")]));
        // Nothing is stopped, and what is written out needs nothing more.
        for prefix in ["재", "멈춰", "로그인"] {
            assert_eq!(offered(&s, prefix), [], "{prefix}");
        }
    }

    #[test]
    fn a_stop_or_a_pause_offers_its_end_and_not_itself_again() {
        let stopped = home(|s| {
            s["engine"]["stops"] = json!([
                {"scope": "card", "targets": ["C00012"], "since": 1.0},
                {"scope": "vendor", "targets": ["google"], "since": 1.0},
            ]);
        });
        assert_eq!(
            offered(&stopped, "C00012"),
            rows(&[("todo", "C00012 재개")])
        );
        assert_eq!(offered(&stopped, "go"), rows(&[("todo", "google 재개")]));
        let paused = home(|s| {
            let row = &mut s["todo"]["decide_now"][0];
            row["kind"] = json!("resume_pause");
        });
        assert_eq!(offered(&paused, "재"), rows(&[("todo", "재개")]));
        assert_eq!(offered(&paused, "일"), []);
    }

    #[test]
    fn an_english_screen_gets_english_sentences() {
        let s = home(|s| s["modes"]["locale"] = json!("en"));
        assert_eq!(offered(&s, "release C00014"), []);
        assert_eq!(
            offered(&s, "release")[0],
            rows(&[("hold", "release C00014")])[0]
        );
        assert_eq!(offered(&s, "C00014"), rows(&[("hold", "C00014 release")]));
        assert_eq!(
            offered(&s, "stop")[0],
            rows(&[("wordtable", "stop everything")])[0]
        );
    }
}
