//! Writing a new goal, the way back from its questions, and the choice of a playbook
//! (DESIGN.md §25.1, §25.2). What reaches the engine is counted, not only what is shown.
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::{Event, KeyCode};
use orch_contract::{
    ActionKind, ActionParams, ApprovalMode, AttachmentIn, GoalPhase, PlaybookKind,
};
use orch_tui::i18n::ScreenText as T;
use rig::*;
use serde_json::{Value, json};
use std::{sync::atomic::Ordering::SeqCst, time::Duration};

/// The home of a folder without goals.
fn empty_home(kind: &str) -> Rig {
    let mut data = scenario("s0_plain_folder");
    data["queries"]["folder"]["kind"] = json!(kind);
    Rig::start(&data, 0.0, OPERATE)
}

/// The home of a folder with a goal at work, whose page would open first.
fn home_at_work() -> Rig {
    let mut data = scenario("home_running");
    data["queries"]["folder"] = scenario("s0_plain_folder")["queries"]["folder"].clone();
    data["queries"]["folder"]["kind"] = json!("git");
    data["responses"] = json!([{"match": {"action": "stop"},
        "response": {"request_id": "", "status": "done"}}]);
    let mut r = Rig::start(&data, 0.0, OPERATE);
    r.press(KeyCode::Esc);
    assert_eq!(r.screen.open_goal(), None);
    r.settle();
    r
}

fn write(r: &mut Rig, text: &str) {
    r.key('/');
    for c in text.chars() {
        r.key(c);
    }
    r.settle();
    let end = std::time::Instant::now() + LIMIT;
    while r.draw().contains(ko(T::Loading)) {
        assert!(std::time::Instant::now() < end);
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    r.settle();
}

fn started(r: &Rig) -> Vec<(String, String)> {
    let start = |p: &ActionParams| match p {
        ActionParams::Phase0Start {
            text,
            folder_choice,
            attachments,
            approval_mode: Some(ApprovalMode::ReviewImportant),
        } if attachments.is_empty() => (text.clone(), folder_choice.clone()),
        other => panic!("{other:?}"),
    };
    r.sent().iter().map(|q| start(&q.params)).collect()
}

#[test]
fn a_sentence_starts_a_goal_and_its_page_opens() {
    for kind in ["empty", "git"] {
        let mut r = empty_home(kind);
        assert_eq!(r.screen.open_goal(), None);
        write(&mut r, "메모 앱에 검색");
        for _ in 0..5 {
            r.enter();
            r.draw();
        }
        r.until("the goal", |r| r.screen.open_goal() == Some("G1"));
        r.settle();
        assert_eq!(started(&r), [("메모 앱에 검색".into(), "here".into())]);
        assert!(!r.screen.busy());
        assert_eq!(r.phase(), GoalPhase::Blueprint);
    }
}

/// §18.1: a sentence that names something orch already does is shown as that and waits for
/// Enter. It starts no goal.
#[test]
fn a_sentence_that_names_an_action_asks_first_and_starts_no_goal() {
    let mut r = home_at_work();
    write(&mut r, "C00012 멈춰 줘");
    r.enter();
    let shown = r.draw();
    assert!(shown.contains(ko(T::AskStop)) && shown.contains("C00012"));
    r.settle();
    r.press(KeyCode::Esc);
    assert_eq!(r.screen.notice(), Some(T::Cancelled));
    assert!(r.none_sent());
    // The sentence is still there.
    r.settle();
    r.enter();
    r.settle();
    r.enter();
    r.until("the stop", |r| !r.sent().is_empty() && !r.screen.busy());
    let stop = ActionParams::Stop {
        scope: "card".into(),
        target: Some("C00012".into()),
    };
    assert_eq!(r.sent().len(), 1);
    assert_eq!(r.sent()[0].params, stop);
    assert!(r.screen.cursor().is_none());
}

/// The link takes a full stop only as the one of `!`, so a confirmed sentence sends that one.
#[test]
fn a_confirmed_full_stop_goes_out_once() {
    for text in ["전체 정지", "멈춰", "stop"] {
        let mut r = home_at_work();
        write(&mut r, text);
        r.enter();
        let shown = r.draw();
        assert!(shown.contains(ko(T::AskStopAll)), "{shown}");
        // It says how many workers it ends (§18.1).
        assert!(
            shown.contains(&format!("{} 4", ko(T::AskRunning))),
            "{shown}"
        );
        assert!(r.none_sent());
        r.settle();
        r.enter();
        assert_eq!(r.screen.notice(), Some(T::StopSent), "{text}");
        r.until("the stop", |r| !r.sent().is_empty());
        r.settle();
        r.enter();
        let stop = ActionParams::Stop {
            scope: "all".into(),
            target: None,
        };
        let sent: Vec<_> = r.sent().into_iter().map(|q| q.params).collect();
        assert_eq!(sent, [stop], "{text}");
        assert!(r.screen.cursor().is_none());
    }
}

/// A sentence that resumes, sent to a repository that changed outside orch.
fn repo_changed(responses: Value) -> Rig {
    let mut data = scenario("home_running");
    let changed = scenario("home_repo_changed");
    data["queries"]["folder"] = scenario("s0_plain_folder")["queries"]["folder"].clone();
    data["snapshot"]["engine"]["stops"] = changed["snapshot"]["engine"]["stops"].clone();
    let mut row = changed["snapshot"]["todo"]["decide_now"][0].clone();
    row["version"] = json!(7);
    row["detail"] = json!({"text": "hooks: added pre-push", "origin": "worker", "tainted": true,
        "truncated": false});
    let rows = data["snapshot"]["todo"]["decide_now"]
        .as_array_mut()
        .unwrap();
    rows.push(row);
    data["responses"] = responses;
    let mut r = Rig::start(&data, 0.0, OPERATE);
    r.press(KeyCode::Esc);
    r.settle();
    write(&mut r, "재개해 줘");
    r.enter();
    r
}

/// The engine asks once more before it lifts such a stop. Its question answered, the page of the
/// new goal is gone and the home takes the keys again.
#[test]
fn a_sentence_whose_action_the_engine_asks_about_leaves_no_page_behind() {
    let mut r = repo_changed(scenario("home_repo_changed")["responses"].clone());
    r.settle();
    r.enter();
    r.until("the question", |r| r.sent().len() == 1 && !r.screen.busy());
    r.settle();
    r.enter();
    r.until("the answer", |r| r.sent().len() == 2 && !r.screen.busy());
    assert_eq!(r.kinds(), [ActionKind::Resume, ActionKind::Confirm]);
    r.settle();
    let shown = r.draw();
    assert!(!shown.contains(ko(T::AskGoal)), "{shown}");
    r.key('o');
    r.settle();
    let shown = r.draw();
    assert!(shown.contains(ko(T::Settings)), "{shown}");
}

/// A stop for a repository that changed outside orch: the question shows what changed, and the
/// request names the row that showed it, so the engine can tell when it changed again (§27.4).
#[test]
fn a_sentence_that_resumes_shows_what_changed_and_names_its_row() {
    let mut r = repo_changed(json!([{"match": {"action": "resume"},
        "response": {"request_id": "", "status": "done"}}]));
    let shown = r.draw();
    assert!(shown.contains(ko(T::AskResumeRepo)), "{shown}");
    assert!(shown.contains("hooks: added pre-push"), "{shown}");
    assert!(shown.contains("Git 훅이 바뀜"), "{shown}");
    assert!(r.none_sent());
    r.settle();
    r.enter();
    r.until("the resume", |r| !r.sent().is_empty());
    let sent = &r.sent()[0];
    let resume = ActionParams::Resume {
        scope: "repo".into(),
        target: Some("R1".into()),
    };
    assert_eq!(sent.params, resume);
    assert_eq!(sent.item_id.as_deref(), Some("resume_scope:R1"));
    assert_eq!(sent.expect.item_version, Some(7));
}

/// The row itself says what changed, and `Enter` on it asks as the human-only modal.
#[test]
fn the_row_of_a_changed_repository_is_answered_where_it_stands() {
    let mut r = Rig::load("home_repo_changed", 0.0);
    let shown = r.draw();
    for text in ["저장소 설정이 바뀜", "Git 훅이 바뀜"] {
        assert!(shown.contains(text), "{shown}");
    }
    r.settle();
    r.enter();
    r.until("the question", |r| r.sent().len() == 1 && !r.screen.busy());
    let asked = r.draw();
    assert!(asked.contains("병합을 다시 시작할까요?"), "{asked}");
    r.settle();
    r.enter();
    r.until("the answer", |r| r.sent().len() == 2 && !r.screen.busy());
    assert_eq!(r.kinds(), [ActionKind::Resume, ActionKind::Confirm]);
}

/// Nothing to lift is not told as a resume that was done.
#[test]
fn a_sentence_that_resumes_what_runs_says_so() {
    let mut r = home_at_work();
    write(&mut r, "재개");
    r.enter();
    assert_eq!(r.screen.notice(), Some(T::NothingStopped));
    let mut r = Rig::start(&scenario("home_stopped"), 0.0, OPERATE);
    r.press(KeyCode::Esc);
    r.settle();
    write(&mut r, "재개");
    r.enter();
    assert_eq!(r.screen.notice(), Some(T::StoppedInPart));
    assert!(r.none_sent());
}

/// §18.1: what may have been meant as an action is no goal before the person says so.
#[test]
fn a_sentence_that_may_name_an_action_is_asked_about_before_it_starts_a_goal() {
    for text in ["멈추지 마", "G3 멈춰", "보류 풀어 줘", "L19 승인"] {
        let mut r = empty_home("git");
        write(&mut r, text);
        r.enter();
        assert!(r.draw().contains(ko(T::AskNewGoal)), "{text}");
        assert!(r.none_sent());
        r.settle();
        r.press(KeyCode::Esc);
        assert_eq!(r.screen.notice(), Some(T::Cancelled));
        // The sentence is still there.
        r.settle();
        r.enter();
        r.settle();
        r.enter();
        r.until("the goal", |r| r.screen.open_goal() == Some("G1"));
        assert_eq!(started(&r), [(text.into(), "here".into())]);
    }
}

/// A hold has more than one way out, so its row opens with them and nothing is sent.
#[test]
fn a_sentence_about_a_hold_opens_its_row() {
    let mut r = home_at_work();
    write(&mut r, "L99 보류 풀어 줘");
    r.enter();
    assert_eq!(r.screen.notice(), Some(T::NotHeld));
    r.press(KeyCode::Esc);
    r.settle();
    write(&mut r, "L19 보류 풀어 줘");
    r.enter();
    assert_eq!(r.screen.open_goal(), Some("G3"));
    r.settle();
    assert!(r.screen.cursor().is_none());
    assert!(r.none_sent());
    let shown = r.draw();
    let picked = |line: &str| line.contains('▸') && line.contains("장소 사진 가져오기");
    assert!(shown.lines().any(picked), "{shown}");
}

#[test]
fn a_plain_folder_is_changed_only_after_a_choice() {
    for (key, choice) in [('1', "git_init"), ('2', "subdir")] {
        let mut r = empty_home("plain");
        write(&mut r, "검색");
        r.enter();
        let shown = r.draw();
        assert!(shown.contains(ko(T::PickInit)) && shown.contains(ko(T::PickSubfolder)));
        // Pressed before the question could be read, and a key that is no answer.
        r.key(key);
        r.enter();
        assert!(r.none_sent());
        r.settle();
        r.key(key);
        r.key(key);
        r.until("the goal", |r| r.screen.open_goal() == Some("G1"));
        assert_eq!(started(&r), [("검색".into(), choice.into())]);
    }
}

#[test]
fn leaving_the_form_sends_nothing() {
    // From the sentence.
    let mut r = empty_home("git");
    write(&mut r, "x");
    r.press(KeyCode::Esc);
    assert_eq!(r.screen.notice(), Some(T::Cancelled));
    assert!(!r.draw().contains(ko(T::NewGoal).trim_start()) || r.screen.cursor().is_none());
    r.settle();
    r.enter();
    assert!(r.none_sent());

    // Back from the choice of a folder the sentence is still there; 3 gives up.
    let mut r = empty_home("plain");
    write(&mut r, "keep me");
    r.enter();
    r.settle();
    r.press(KeyCode::Esc);
    assert!(r.draw().contains("keep me") && r.screen.cursor().is_some());
    r.settle();
    r.enter();
    r.settle();
    r.key('3');
    assert_eq!(r.screen.notice(), Some(T::Cancelled));
    r.settle();
    assert!(r.none_sent());
}

#[test]
fn an_empty_or_secret_sentence_and_a_refused_folder_start_nothing() {
    let mut r = empty_home("git");
    write(&mut r, "  ");
    r.enter();
    assert_eq!(r.screen.notice(), Some(T::Empty));
    r.settle();
    let secret = format!("use sk-ant-{}", "a1B2".repeat(10));
    assert!(!r.screen.handle(Event::Paste(secret.clone()), r.now));
    assert_eq!(r.screen.notice(), Some(T::Masked));
    r.enter();
    r.until("the goal", |r| r.screen.open_goal().is_some());
    let sent = started(&r);
    assert!(sent.len() == 1 && !sent[0].0.contains("a1B2a1B2"));

    let mut r = empty_home("refused");
    write(&mut r, "x");
    assert!(r.draw().contains(ko(T::FolderRefused)));
    r.enter();
    assert_eq!(r.screen.notice(), Some(T::FolderRefused));
    assert!(r.none_sent());
}

#[test]
fn a_lost_start_is_unknown_and_the_goal_is_not_started_twice() {
    let mut r = empty_home("git");
    write(&mut r, "once");
    r.wire.lose_answer.store(true, SeqCst);
    r.enter();
    r.until_still("loss", |r| !r.screen.connected());
    assert_eq!(r.screen.notice(), Some(T::Unknown));
    r.enter();
    r.wire.down.store(false, SeqCst);
    r.until("reconnection", |r| r.screen.connected());
    r.settle();
    assert_eq!(started(&r).len(), 1);
    // The sentence stays, next to the notice that the first try may have worked.
    assert!(r.draw().contains("once") && r.draw().contains(ko(T::NewState)));
}

/// Enter runs into the lost connection, and its refusal goes with that. The warning stays.
#[test]
fn an_enter_while_away_does_not_hide_that_the_start_may_have_worked() {
    // The engine took the first try, or never got it.
    for (took, says) in [(true, T::NewState), (false, T::Unknown)] {
        let mut r = empty_home("git");
        write(&mut r, "once");
        if took {
            r.wire.lose_answer.store(true, SeqCst);
        } else {
            r.wire.down.store(true, SeqCst);
        }
        r.enter();
        r.until("loss", |r| !r.screen.connected());
        assert_eq!(r.screen.notice(), Some(T::Unknown));
        r.now += Duration::from_secs(2);
        r.draw();
        r.enter();
        assert_eq!(r.screen.notice(), Some(T::Offline));
        r.wire.down.store(false, SeqCst);
        r.until("reconnection", |r| r.screen.connected());
        r.settle();
        assert_eq!(r.screen.notice(), Some(says), "{}", r.draw());
        assert!(r.draw().contains("once"));
        assert_eq!(started(&r).len(), usize::from(took));
    }
}

#[test]
fn without_permission_there_is_no_form() {
    for level in [READ_ONLY, STOP_ONLY] {
        let mut r = Rig::start(&scenario("s0_plain_folder"), 0.0, level);
        r.key('/');
        assert_eq!(r.screen.notice(), Some(T::NoRights));
        assert!(r.screen.cursor().is_none() && r.none_sent());
    }
}

#[test]
fn the_page_says_when_the_changed_files_are_not_known() {
    for (kind, dirty, said) in [
        ("git", json!(null), Some(T::FolderUncounted)),
        ("git", json!(3), Some(T::FolderDirty)),
        ("git", json!(0), None),
        ("empty", json!(null), None),
    ] {
        let mut data = scenario("s0_plain_folder");
        data["queries"]["folder"]["kind"] = json!(kind);
        data["queries"]["folder"]["dirty_files"] = dirty.clone();
        let mut r = Rig::start(&data, 0.0, OPERATE);
        write(&mut r, "again");
        let shown = r.draw();
        for text in [T::FolderUncounted, T::FolderDirty] {
            assert_eq!(
                shown.contains(ko(text)),
                said == Some(text),
                "{kind} {dirty}"
            );
        }
    }
}

#[test]
fn a_refused_start_keeps_the_sentence() {
    let mut data = scenario("s0_plain_folder");
    data["queries"]["folder"]["kind"] = json!("git");
    data["responses"][0]["response"] = json!({"request_id": "", "status": "rejected",
        "error": {"code": "bad_request",
            "message": {"key": "error.bad_request", "args": {}, "text_args": {}}}});
    data["responses"][0]["events"] = json!([]);
    let mut r = Rig::start(&data, 0.0, OPERATE);
    write(&mut r, "again");
    r.enter();
    r.idle();
    assert_eq!(r.screen.notice(), Some(T::Rejected));
    assert!(r.draw().contains("again"));
    assert_eq!(started(&r).len(), 1);
}

#[test]
fn esc_leads_from_the_questions_to_the_sentence_and_enter_back() {
    let mut r = Rig::load("s0_three_questions", 5.0);
    r.press(KeyCode::Esc);
    let shown = r.draw();
    assert!(shown.contains(ko(T::InputStage)) && !shown.contains(ko(T::AiDecides)));
    // Answer keys mean nothing here.
    r.settle();
    for c in ['1', '4', 's'] {
        r.key(c);
    }
    assert!(r.none_sent() && r.screen.cursor().is_none());
    r.enter();
    assert!(r.draw().contains(ko(T::AiDecides)));
    r.key('g');
    assert_eq!(r.screen.open_goal(), None);
    assert!(r.none_sent());
}

#[test]
fn a_new_playbook_makes_a_version_that_needs_its_own_approval() {
    let mut r = Rig::load("s1_playbook_auto", 7.0);
    r.key('k');
    assert!(r.draw().contains(ko(T::PickPlaybook)));
    r.settle();
    r.enter();
    r.press(KeyCode::Esc);
    assert!(r.none_sent());
    r.settle();
    r.key('k');
    r.settle();
    let current = r.mock.lock().unwrap().state().phase0[0]
        .blueprint
        .as_ref()
        .map(|b| b.playbook);
    let at = |k| PlaybookKind::ALL.iter().position(|p| *p == k).unwrap() as u32;
    let same = char::from_digit(at(current.unwrap()) + 1, 10).unwrap();
    r.key(same);
    assert_eq!(r.screen.notice(), Some(T::SamePlaybook));
    assert!(r.none_sent());
    let other = PlaybookKind::ALL
        .into_iter()
        .find(|k| Some(*k) != current)
        .unwrap();
    // The engine takes the change, and the new version is late: v1 is still on the screen.
    r.wire.hold_events.store(true, SeqCst);
    r.key(char::from_digit(at(other) + 1, 10).unwrap());
    r.until("answer", |r| r.screen.notice() == Some(T::Done));
    r.settle();
    r.enter();
    assert!(r.screen.busy());
    r.wire.hold_events.store(false, SeqCst);
    r.idle();
    let sent = r.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0].params,
        ActionParams::BlueprintSetPlaybook { playbook: other }
    );
    assert_eq!(sent[0].expect.blueprint.as_ref().unwrap().version, 1);
    r.enter();
    r.idle();
    let sent = r.sent();
    assert_eq!(sent[1].action(), ActionKind::BlueprintConfirm);
    assert_eq!(sent[1].expect.blueprint.as_ref().unwrap().version, 2);
    // The planner had not written version 2 again yet. The one it wrote then can be confirmed.
    assert_eq!(r.screen.notice(), Some(T::Rejected));
    assert_eq!(r.phase(), GoalPhase::Blueprint);
    r.take_news();
    r.settle();
    r.enter();
    r.idle();
    let sent = r.sent();
    assert_eq!(sent[2].action(), ActionKind::BlueprintConfirm);
    assert_eq!(sent[2].expect.blueprint.as_ref().unwrap().version, 3);
    assert_eq!(r.phase(), GoalPhase::Preparing);
}

/// Files for one test, removed at its end.
struct Files(std::path::PathBuf);

impl Files {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("orch-b3-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn put(&self, name: &str, body: impl AsRef<[u8]>) -> String {
        let path = self.0.join(name);
        std::fs::write(&path, body).unwrap();
        path.into_os_string().into_string().unwrap()
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn paste(r: &mut Rig, text: &str) {
    assert!(!r.screen.handle(Event::Paste(text.into()), r.now));
    r.settle();
}

fn attached(r: &Rig) -> Vec<AttachmentIn> {
    let sent = r.sent();
    assert_eq!(sent.len(), 1);
    match &sent[0].params {
        ActionParams::Phase0Start { attachments, .. } => attachments.clone(),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_named_file_is_listed_and_goes_out_masked() {
    let files = Files::new("named");
    let secret = format!("sk-ant-{}", "a1B2".repeat(10));
    let spec = files.put("요강.md", format!("# 데모\n키 {secret}\n"));
    let mut r = empty_home("git");
    write(&mut r, "");
    paste(&mut r, &format!("{spec}를 보고 {spec} 만들기, 없는.md"));
    let shown = r.draw();
    assert!(shown.contains("요강.md") && shown.contains(ko(T::FileMasked)));
    assert!(!shown.contains(ko(T::NotAttached)));
    r.enter();
    r.until("the goal", |r| r.screen.open_goal().is_some());
    let sent = attached(&r);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].name, "요강.md");
    assert!(sent[0].text.starts_with("# 데모\n키 ") && !sent[0].text.contains(&secret));
}

#[test]
fn a_file_that_changed_after_it_was_listed_is_shown_again_first() {
    let files = Files::new("changed");
    let spec = files.put("a.txt", "one");
    let mut r = empty_home("git");
    write(&mut r, "");
    paste(&mut r, &spec);
    files.put("a.txt", "two!");
    r.enter();
    assert_eq!(r.screen.notice(), Some(T::FilesChanged));
    r.enter();
    assert!(r.none_sent());
    r.settle();
    r.enter();
    r.until("the goal", |r| r.screen.open_goal().is_some());
    assert_eq!(attached(&r)[0].text, "two!");
}

#[test]
fn what_one_request_cannot_carry_is_not_attached_and_says_so() {
    let files = Files::new("limits");
    // Each is within the limit of a file. Together they are over the limit of a request.
    let half = files.put("half.md", "x".repeat(150 * 1024));
    let other = files.put("other.md", "y".repeat(150 * 1024));
    let huge = files.put("huge.md", "z".repeat(256 * 1024 + 1));
    let binary = files.put("binary.txt", [0xff, 0xfe, 0]);
    let mut r = empty_home("git");
    write(&mut r, "");
    paste(&mut r, &format!("{half} {other} {huge} {binary}"));
    r.size = (100, 40);
    let shown = r.draw();
    assert_eq!(shown.matches(ko(T::FileOverLimit)).count(), 2);
    assert_eq!(shown.matches(ko(T::FileUnreadable)).count(), 1);
    r.settle();
    r.enter();
    r.until("the goal", |r| r.screen.open_goal().is_some());
    let sent = attached(&r);
    assert!(sent.len() == 1 && sent[0].name == "half.md");
    assert!(serde_json::to_string(&r.sent()[0]).unwrap().len() < 255 * 1024);

    let many: Vec<_> = (0..9).map(|i| files.put(&format!("{i}.md"), "n")).collect();
    let mut r = empty_home("git");
    write(&mut r, "");
    paste(&mut r, &many.join(" "));
    r.enter();
    r.until("the goal", |r| r.screen.open_goal().is_some());
    assert_eq!(attached(&r).len(), 8);
}

#[test]
fn the_goal_starts_in_the_mode_on_the_screen() {
    for (default, tabs, mode) in [
        ("review_important", 0, ApprovalMode::ReviewImportant),
        ("review_important", 1, ApprovalMode::Auto),
        ("auto", 0, ApprovalMode::Auto),
        ("auto", 1, ApprovalMode::ReviewImportant),
    ] {
        let mut data = scenario("s0_plain_folder");
        data["queries"]["folder"]["kind"] = json!("git");
        *data
            .pointer_mut("/snapshot/modes/approval_default")
            .unwrap() = json!(default);
        let mut r = Rig::start(&data, 0.0, OPERATE);
        write(&mut r, "x");
        for _ in 0..tabs {
            r.press(KeyCode::BackTab);
            // The new mode has to be on the screen before Enter means it.
            r.enter();
            assert!(r.none_sent());
        }
        let auto = mode == ApprovalMode::Auto;
        assert_eq!(r.draw().contains(ko(T::StartAuto)), auto);
        r.settle();
        r.enter();
        r.until("the goal", |r| r.screen.open_goal().is_some());
        let ActionParams::Phase0Start { approval_mode, .. } = &r.sent()[0].params else {
            panic!()
        };
        assert_eq!(*approval_mode, Some(mode));
    }
}
