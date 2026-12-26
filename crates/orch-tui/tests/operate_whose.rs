//! A sentence on the line while a goal is at work can be feedback for it or a new goal, and the
//! person says which (DESIGN.md §18.1, §25.5).
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_contract::ActionParams;
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};

/// The home of this scenario, in a folder of this kind.
fn home_in(name: &str, kind: &str) -> Rig {
    Rig::home_at(&at_work(name, kind), 0.0, OPERATE)
}

fn at_work(name: &str, kind: &str) -> Value {
    let start = scenario("s0_plain_folder");
    let mut data = scenario(name);
    data["queries"] = json!({"folder": start["queries"]["folder"]});
    data["queries"]["folder"]["kind"] = json!(kind);
    let mut stored = scenario("feedback_applied")["responses"][0]["response"].clone();
    stored["status"] = json!("done");
    let taken = json!({"request_id": "", "status": "accepted"});
    data["responses"] = json!([
        {"match": {"action": "feedback_submit"}, "response": stored},
        {"match": {"action": "phase0_start"}, "response": taken},
    ]);
    data
}

fn home(name: &str) -> Rig {
    home_in(name, "git")
}

/// Write it and press Enter once.
fn say(r: &mut Rig, text: &str) {
    r.key('/');
    for c in text.chars() {
        r.key(c);
    }
    r.settle();
    r.enter();
}

fn sent(r: &mut Rig) -> Vec<ActionParams> {
    r.until("the request", |r| !r.sent().is_empty());
    r.sent().into_iter().map(|q| q.params).collect()
}

fn feedback(goal: &str, text: &str) -> ActionParams {
    ActionParams::FeedbackSubmit {
        goal_id: goal.into(),
        text: text.into(),
    }
}

fn starts(sent: &[ActionParams], text: &str, choice: &str) -> bool {
    matches!(sent, [ActionParams::Phase0Start { text: went, folder_choice, .. }]
        if went == text && folder_choice == choice)
}

/// Open the page of this goal, and go back to the home.
fn view(r: &mut Rig, goal: &str) {
    r.key('g');
    while r.screen.open_goal() != Some(goal) {
        r.settle();
        r.press(KeyCode::Tab);
    }
    r.settle();
    r.press(KeyCode::Esc);
    r.settle();
}

/// The answers that are listed, in their order, and the marked one.
fn answers(r: &mut Rig) -> (Vec<String>, usize) {
    let shown = r.draw();
    let rows = shown.lines().map(|line| line.trim_matches(['│', ' ']));
    let mut marked = usize::MAX;
    let mut all = Vec::new();
    for row in rows {
        let bare = row.trim_start_matches("▸ ");
        if let Some((n, text)) = bare.split_once("  ")
            && n == (all.len() + 1).to_string()
        {
            if bare != row {
                marked = all.len();
            }
            all.push(text.split(" · ").next().unwrap().to_owned());
        }
    }
    (all, marked)
}

#[test]
fn enter_sends_the_sentence_as_feedback_for_the_goal_at_work() {
    let mut r = home("home_running");
    say(&mut r, "로그인은 나중에");
    let shown = r.draw();
    assert!(shown.contains(ko(T::AskWhose)), "{shown}");
    assert!(shown.contains(ko(T::KeysAnswers)), "{shown}");
    // It names the goal by its title too, and was not taken for an action.
    assert!(shown.contains("맛집 지도"), "{shown}");
    assert!(!shown.contains(ko(T::NoAction)), "{shown}");
    let want = ["G3에 피드백으로 보내기", ko(T::AsNewGoal)].map(str::to_owned);
    assert_eq!(answers(&mut r), (want.to_vec(), 0));
    // Not before the question could be read.
    r.now += std::time::Duration::from_millis(100);
    r.key('1');
    assert!(r.none_sent());
    r.settle();
    r.enter();
    assert_eq!(sent(&mut r), [feedback("G3", "로그인은 나중에")]);
    r.idle();
    assert_eq!(r.screen.notice(), Some(T::FeedbackReceived));
    assert!(r.screen.cursor().is_none());
    assert_eq!(r.sent().len(), 1);
    // The home names the goal that got it.
    let told = format!("{} G3 · {}", ko(T::Goal), ko(T::FeedbackReceived));
    let shown: String = r.draw().split_whitespace().collect();
    let told: String = told.split_whitespace().collect();
    assert!(shown.contains(&told), "{shown}");
}

#[test]
fn the_other_answer_starts_a_new_goal() {
    for keys in [&[KeyCode::Char('2')][..], &[KeyCode::Down, KeyCode::Enter]] {
        let mut r = home("home_running");
        say(&mut r, "검색 만들어 줘");
        r.settle();
        for key in keys {
            r.press(*key);
        }
        let sent = sent(&mut r);
        assert!(starts(&sent, "검색 만들어 줘", "here"), "{sent:?}");
    }
    // A folder without a repository is asked about as before.
    let mut r = home_in("home_running", "plain");
    say(&mut r, "검색");
    r.settle();
    r.key('2');
    assert!(r.none_sent() && r.draw().contains(ko(T::PickInit)));
    r.settle();
    r.key('1');
    let sent = sent(&mut r);
    assert!(starts(&sent, "검색", "git_init"), "{sent:?}");
}

/// The key that said "a new goal" is no answer to the question about the folder that it opens.
#[test]
fn a_second_press_does_not_answer_the_folder_question_before_it_could_be_read() {
    let after = std::time::Duration::from_millis;
    // Two goals at work, so `3` is the new goal, and then what cancels.
    let mut r = home_in("recovery_restart", "plain");
    say(&mut r, "검색");
    r.settle();
    r.key('3');
    assert!(r.draw().contains(ko(T::PickInit)));
    r.now += after(100);
    r.key('3');
    let shown = r.draw();
    assert!(
        shown.contains(ko(T::PickInit)) && shown.contains("검색"),
        "{shown}"
    );
    // Once the question could be read it is an answer.
    r.settle();
    r.key('3');
    assert_eq!(r.screen.notice(), Some(T::Cancelled));
    assert!(r.none_sent());
}

/// Many terminals report a held key as one press after another.
#[test]
fn a_held_digit_does_not_answer_the_folder_question_either() {
    let after = std::time::Duration::from_millis;
    for (name, digit) in [("home_running", '2'), ("recovery_restart", '3')] {
        let mut r = home_in(name, "plain");
        say(&mut r, "검색");
        r.settle();
        for _ in 0..40 {
            r.key(digit);
            r.draw();
            r.now += after(50);
        }
        assert!(r.none_sent(), "{digit}");
        let shown = r.draw();
        assert!(
            shown.contains(ko(T::PickInit)) && shown.contains("검색"),
            "{digit}\n{shown}"
        );
        // Esc goes back to the sentence at once.
        r.press(KeyCode::Esc);
        assert!(r.draw().contains("검색") && r.screen.cursor().is_some());
    }
}

#[test]
fn esc_goes_back_to_the_sentence() {
    let mut r = home("home_running");
    say(&mut r, "keep me");
    r.settle();
    r.press(KeyCode::Esc);
    assert!(r.none_sent());
    assert_eq!(r.screen.notice(), Some(T::Cancelled));
    assert!(r.draw().contains("keep me") && r.screen.cursor().is_some());
}

/// The goal that the sentence names comes first, then the one whose page was open last.
#[test]
fn the_goal_that_is_most_likely_meant_comes_first() {
    let order = |r: &mut Rig, text: &str| {
        say(r, text);
        let (all, marked) = answers(r);
        assert_eq!(marked, 0);
        assert_eq!(all.last().map(String::as_str), Some(ko(T::AsNewGoal)));
        r.settle();
        r.press(KeyCode::Esc);
        r.settle();
        r.press(KeyCode::Esc);
        r.settle();
        let goals = all[..all.len() - 1].iter().map(|a| a[..2].to_owned());
        goals.collect::<Vec<_>>()
    };
    let mut r = home("recovery_restart");
    assert_eq!(order(&mut r, "더 크게"), ["G3", "G5"]);
    assert_eq!(order(&mut r, "G5는 더 크게"), ["G5", "G3"]);
    view(&mut r, "G5");
    assert_eq!(order(&mut r, "더 크게"), ["G5", "G3"]);
    // A line that was closed without an answer has not changed which one that is.
    assert_eq!(order(&mut r, "더 크게"), ["G5", "G3"]);
}

#[test]
fn a_second_remark_goes_to_the_goal_that_was_open_last_too() {
    let mut r = home("recovery_restart");
    view(&mut r, "G5");
    for text in ["더 크게", "더 밝게"] {
        say(&mut r, text);
        r.settle();
        r.enter();
        r.idle();
        r.settle();
    }
    let want = [feedback("G5", "더 크게"), feedback("G5", "더 밝게")];
    assert_eq!(sent(&mut r), want);
}

/// §18.1: what may have been meant as an action says that it was not read as one.
#[test]
fn a_sentence_that_may_name_an_action_says_that_it_was_not_read_as_one() {
    let mut r = home("home_running");
    say(&mut r, "G3 멈춰");
    let shown = r.draw();
    assert!(shown.contains(ko(T::NoAction)), "{shown}");
    r.settle();
    r.key('2');
    // It is not asked a second time.
    let sent = sent(&mut r);
    assert!(starts(&sent, "G3 멈춰", "here"), "{sent:?}");
}

/// A goal that has not started its cards takes no feedback, and neither does one that is done.
#[test]
fn a_goal_that_is_not_at_work_is_no_answer() {
    let mut r = home("s1_requirements");
    say(&mut r, "검색 만들어 줘");
    let sent = sent(&mut r);
    assert!(starts(&sent, "검색 만들어 줘", "here"), "{sent:?}");

    let mut r = home("home_metric_isolation_weak");
    say(&mut r, "더 크게");
    let goals = answers(&mut r).0;
    assert!(
        goals.len() == 3 && goals.iter().all(|a| !a.contains("G2")),
        "{goals:?}"
    );
}

/// The line that `3` opens on a finished goal is for the next one, whatever else is at work.
#[test]
fn a_follow_up_is_not_asked_about() {
    let mut data = scenario("s5_web");
    let draft = data["responses"][1]["events"][1]["session"]["folder"].clone();
    data["queries"]["folder"] = draft;
    let mut other: Value = data["snapshot"]["goals"][0].clone();
    other["goal_id"] = json!("G8");
    data["snapshot"]["goals"]
        .as_array_mut()
        .unwrap()
        .push(other);
    let mut r = Rig::start(&data, 60.0, OPERATE);
    if r.screen.open_goal() != Some("G3") {
        r.key('g');
    }
    assert_eq!(r.screen.open_goal(), Some("G3"));
    r.settle();
    r.key('3');
    for c in "정렬".chars() {
        r.key(c);
    }
    r.settle();
    r.enter();
    let sent = sent(&mut r);
    assert!(
        matches!(&sent[0], ActionParams::GoalFollowup { goal_id } if goal_id == "G3"),
        "{sent:?}"
    );
}

/// A goal without a sentence is opened to write it, so that sentence is for no other goal.
#[test]
fn the_sentence_of_a_draft_is_not_asked_about() {
    let mut data = at_work("home_running", "git");
    let opened = scenario("s5_web")["responses"][1]["events"].clone();
    let goals = data["snapshot"]["goals"].as_array_mut().unwrap();
    goals.push(opened[0]["goal"].clone());
    data["snapshot"]["phase0"] = json!([opened[1]["session"]]);
    let mut r = Rig::home_at(&data, 0.0, OPERATE);
    r.key('g');
    assert_eq!(r.screen.open_goal(), Some("G4"));
    r.settle();
    r.enter();
    for c in "정렬".chars() {
        r.key(c);
    }
    r.settle();
    r.enter();
    let sent = sent(&mut r);
    assert!(starts(&sent, "정렬", "here"), "{sent:?}");
}

/// Every answer has one row, so long titles do not push the last ones out of a small window.
#[test]
fn many_goals_with_long_titles_can_be_answered_in_the_smallest_window() {
    let mut data = at_work("home_running", "git");
    let goals = data["snapshot"]["goals"].as_array_mut().unwrap();
    goals[0]["title"]["text"] = json!("긴 제목 ".repeat(40));
    for n in 4..8 {
        let mut other = goals[0].clone();
        other["goal_id"] = json!(format!("G{n}"));
        goals.push(other);
    }
    let mut r = Rig::home_at(&data, 0.0, OPERATE);
    r.size = (48, 15);
    say(&mut r, "더 크게");
    let shown = r.draw();
    assert!(!shown.contains(ko(T::Widen)), "{shown}");
    assert_eq!(answers(&mut r).0.len(), 6, "{shown}");
    r.settle();
    r.key('5');
    assert_eq!(sent(&mut r), [feedback("G7", "더 크게")]);
}

/// The files that the sentence names cannot go along with feedback, and the question says so.
#[test]
fn the_question_says_that_named_files_go_only_with_a_new_goal() {
    let path = std::env::temp_dir().join(format!("orch-whose-{}.md", std::process::id()));
    std::fs::write(&path, "# demo").unwrap();
    let mut r = home("home_running");
    say(&mut r, &format!("{} 대로 해 줘", path.display()));
    let shown = r.draw();
    std::fs::remove_file(&path).unwrap();
    assert!(shown.contains(ko(T::FilesStay)), "{shown}");
}

#[test]
fn refused_feedback_keeps_the_sentence() {
    // The goal ended, and the feed has not said so yet.
    let mut data = at_work("home_running", "git");
    data["responses"][0]["response"] = json!({"request_id": "", "status": "rejected",
        "error": {"code": "conflict",
            "message": {"key": "error.conflict", "args": {}, "text_args": {}}}});
    let mut r = Rig::home_at(&data, 0.0, OPERATE);
    say(&mut r, "더 크게");
    r.settle();
    r.enter();
    r.idle();
    assert_eq!(r.screen.notice(), Some(T::Rejected));
    assert!(r.draw().contains("더 크게"));
    assert!(r.screen.cursor().is_some());
}
