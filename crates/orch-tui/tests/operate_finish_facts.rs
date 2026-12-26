//! What the finish page adds to the results: how large the change is, who judged whose work and
//! what the judges remarked, and the names on its menus (DESIGN.md §25.6).
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_contract::{ActionParams as P, LandingTarget, Locale};
use orch_tui::i18n::ScreenText as T;
use ratatui::{Terminal, backend::TestBackend};
use rig::*;
use serde_json::{Value, json};

/// The finish page of G3 with this briefing.
fn page(edit: impl Fn(&mut Value)) -> Rig {
    let mut data = scenario("s5_requirements");
    edit(&mut data["queries"]["briefing"]);
    let mut r = Rig::start(&data, 5.0, OPERATE);
    r.size = (140, 120);
    r.draw_goal();
    r.until_shown(ko(T::Results));
    r.settle();
    r
}

#[test]
fn the_results_name_the_size_the_pairs_and_the_remarks() {
    let mut r = page(|_| {});
    let shown = r.draw();
    let size = [("files", "23"), ("added", "1184"), ("removed", "96")];
    assert!(shown.contains(&ko_with(T::ChangeSize, &size)), "{shown}");
    let pair = [("maker", "model-a"), ("judge", "model-b"), ("n", "7")];
    let line = shown.lines().find(|l| l.contains(ko(T::Pairs))).unwrap();
    assert!(line.contains(&ko_with(T::Pair, &pair)), "{line}");
    let at = |text: &str| {
        shown
            .find(text)
            .unwrap_or_else(|| panic!("no {text}:\n{shown}"))
    };
    let worst = shown.lines().find(|l| l.contains("빈 칩 줄")).unwrap();
    assert!(worst.contains(ko(T::RemarkMedium)) && worst.contains("C00017 · [모델]"));
    assert!(at("빈 칩 줄") < at("닫기 버튼에"));
    // The change stands before the person's own repository, as in the order of the design.
    assert!(at(ko(T::Remarks)) < at(ko(T::ChangedCode)));
    assert!(at(ko(T::ChangedCode)) < at(ko(T::MyRepo)));
}

/// Judges write in lines, and a remark takes one.
#[test]
fn the_lines_of_a_remark_do_not_run_together() {
    let mut r = page(|b| b["judge_notes"][0]["text"]["text"] = json!("first\nsecond\n\nthird"));
    let shown = r.draw();
    assert!(shown.contains("first second third"), "{shown}");
}

#[test]
fn nothing_is_said_where_the_engine_gives_nothing() {
    let mut r = page(|b| {
        b.as_object_mut().unwrap().remove("judge_notes");
        let stats = b["stats"].as_object_mut().unwrap();
        stats.remove("change_size");
        stats.remove("pairs");
    });
    let shown = r.draw();
    // The bottom row names the key of the changed code, too.
    let titles: Vec<_> = shown.lines().map(str::trim).collect();
    assert!(titles.contains(&ko(T::MyRepo)) && !titles.contains(&ko(T::ChangedCode)));
    assert!(!shown.contains(ko(T::Remarks)) && !shown.contains(ko(T::Pairs)));
    let mut r = page(|b| b["judge_notes"] = json!([]));
    assert!(!r.draw().contains(ko(T::Remarks)));
}

#[test]
fn a_moved_branch_is_replaced_by_the_suggested_one() {
    let mut r = page(|_| {});
    r.key('2');
    r.settle();
    let name = format!("{} · orch/G3-2", ko(T::LandBranch));
    assert!(r.draw().contains(&name), "{}", r.draw());
    r.key('1');
    r.until_shown(ko(T::KeysDialog));
    r.settle();
    let branch = Some("orch/G3-2".to_owned());
    let (goal_id, target) = ("G3".to_owned(), LandingTarget::Branch);
    let params = P::LandingApply {
        goal_id,
        target,
        branch,
    };
    assert_eq!(r.sent()[0].params, params);
    r.enter();
    r.idle();
    assert_eq!(r.sent().len(), 2);
}

/// The person can clear the moved branch out of the way and land on it as before.
#[test]
fn the_moved_branch_stays_on_the_menu() {
    let mut r = page(|_| {});
    r.key('2');
    r.settle();
    let shown = r.draw();
    assert!(shown.contains(ko(T::LandAgainWhat)), "{shown}");
    let name = format!("{} · orch/G3 ", ko(T::LandBranch));
    let line = shown.lines().find(|l| l.contains(&name)).unwrap();
    let digit = line.chars().find(char::is_ascii_digit).unwrap();
    r.key(digit);
    r.until("the request", |r| !r.sent().is_empty());
    let (goal_id, target) = ("G3".to_owned(), LandingTarget::Branch);
    // Without the name the engine would take the next free one while the branch is still moved.
    let branch = Some("orch/G3".to_owned());
    let params = P::LandingApply {
        goal_id,
        target,
        branch,
    };
    assert_eq!(r.sent()[0].params, params);
}

#[test]
fn a_branch_that_nobody_moved_has_no_name_of_its_own() {
    let mut r = Rig::load("s5_landing_branch", 35.0);
    r.size = (140, 120);
    r.draw_goal();
    r.until_shown(ko(T::Results));
    r.settle();
    r.key('2');
    r.settle();
    assert!(!r.draw().contains(ko(T::LandAgainWhat)));
    r.key('1');
    r.until("the request", |r| !r.sent().is_empty());
    assert!(matches!(
        &r.sent()[0].params,
        P::LandingApply { branch: None, .. }
    ));
}

#[test]
fn undoing_the_last_merge_does_not_read_like_a_milestone() {
    let mut r = page(|_| {});
    let merge = scenario("s5_requirements")["queries"]["briefing"]["undo_merge_id"].clone();
    let merge = merge.as_str().unwrap().to_owned();
    r.key('u');
    r.settle();
    let shown = r.draw();
    assert!(shown.contains(ko(T::UndoLast)), "{shown}");
    assert!(!shown.contains(&merge), "{merge}\n{shown}");
    r.press(KeyCode::Esc);

    // Neither does the engine's question, which names the card.
    let mut data = scenario("s5_undo");
    data["snapshot"]["modes"]["locale"] = json!("ko");
    let responses = data["responses"].as_array().unwrap();
    let asks = |r: &&Value| r["match"]["action"] == "undo_last_merge";
    let asked = responses.iter().find(asks).unwrap()["response"]["challenge"].clone();
    let message = serde_json::from_value(asked["op_label"].clone()).unwrap();
    let parts = orch_tui::i18n::message(orch_contract::Locale::Ko, &message).unwrap();
    let said = format!("{parts:?}");
    let [card, merge] = ["card_id", "merge_id"].map(|k| asked["op_label"]["args"][k].to_string());
    assert!(said.contains(&card) && !said.contains(&merge), "{said}");
}

#[test]
fn what_differs_from_the_request_is_said_in_words() {
    let row = |card: &str, kind: &str, by: &str| {
        json!({"card_id": card, "kind": kind, "tests": ["tests/test_a.py::test_a"],
            "evidence": [], "decided_by": by})
    };
    let mut r = page(|b| {
        b["amendments"] = json!([
            row("C00010", "weaken", "human"),
            row("C00011", "neutral", "auto"),
            row("C00012", "strengthen", "auto"),
        ]);
    });
    let shown = r.draw();
    for (card, kind, by) in [
        ("C00010", T::AmendWeaken, T::AmendHuman),
        ("C00011", T::AmendNeutral, T::AmendAuto),
        ("C00012", T::AmendStrengthen, T::AmendAuto),
    ] {
        let row = format!(
            "{card} · {} · tests/test_a.py::test_a · {}",
            ko(kind),
            ko(by)
        );
        assert!(shown.contains(&row), "{row}\n{shown}");
    }
    // A bar that was lowered stands out.
    let mut terminal = Terminal::new(TestBackend::new(140, 120)).unwrap();
    let done = terminal
        .draw(|f| f.render_widget(&r.screen, f.area()))
        .unwrap();
    let color = |card: &str| {
        let y = shown
            .lines()
            .position(|l| l.contains(&format!("{card} · ")));
        done.buffer[(5, u16::try_from(y.unwrap()).unwrap())].fg
    };
    assert_ne!(color("C00010"), color("C00011"));
    assert_eq!(color("C00011"), color("C00012"));
}

/// The words of the label alone do not say that a bug can hide behind a lowered bar.
#[test]
fn a_lowered_bar_comes_first_with_its_warning_also_in_a_small_window() {
    let bare = |text: &str| text.replace(|c: char| c.is_whitespace() || c == '│', "");
    for (locale, l) in [("ko", Locale::Ko), ("en", Locale::En)] {
        for size in [(140, 120), (48, 200)] {
            for lowered in [true, false] {
                let row = |card: &str, kind: &str| {
                    json!({"card_id": card, "kind": kind, "tests": ["tests/test_a.py::test_a"],
                        "evidence": [], "decided_by": "human"})
                };
                let last = if lowered { "weaken" } else { "neutral" };
                let mut data = scenario("s5_requirements");
                data["snapshot"]["modes"]["locale"] = json!(locale);
                data["queries"]["briefing"]["amendments"] =
                    json!([row("C00011", "strengthen"), row("C00010", last)]);
                let mut r = Rig::start(&data, 5.0, OPERATE);
                r.size = size;
                r.draw_goal();
                r.until_shown(T::Amendments.text(l));
                let shown = bare(&r.draw());
                let warns = shown.contains(&bare(T::Weakens.text(l)));
                assert_eq!(warns, lowered, "{locale} {size:?}\n{shown}");
                let [low, other] = ["C00010·", "C00011·"].map(|card| shown.find(card).unwrap());
                assert_eq!(low < other, lowered, "{shown}");
            }
        }
    }
}

/// The engine gives one ref of Git for each test card.
#[test]
fn the_trusted_base_names_no_git_refs_and_the_judges_by_their_name() {
    for (given, tests) in [
        ("a41c07e", "12 · a41c07e"),
        ("refs/orch/acceptance/C00001", "12"),
        (
            "refs/orch/acceptance/C00001, refs/orch/acceptance/C00003",
            "12",
        ),
    ] {
        let mut r = page(|b| b["trusted_base"]["acceptance_ref"] = json!(given));
        let shown = r.draw();
        let fact = |name: T| {
            let head = format!("  {}  ", ko(name));
            let line = shown.lines().find_map(|l| l.split_once(&head));
            line.unwrap_or_else(|| panic!("{shown}"))
                .1
                .trim()
                .to_owned()
        };
        assert_eq!(fact(T::AcceptanceTests), tests);
        assert_eq!(fact(T::Judges), "Anthropic, Google");
    }
}
