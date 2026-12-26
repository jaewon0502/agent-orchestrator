//! The smallest windows, and a window that changes its size: a long word on a request leaves the
//! selection, the target, the question and a full stop in view (DESIGN.md §25, §26.11).
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use orch_contract::{ActionKind, Locale};
use orch_tui::i18n::ScreenText as T;
use ratatui::{Terminal, backend::TestBackend, text::Span};
use rig::*;
use serde_json::{Value, json};
use std::sync::atomic::Ordering::SeqCst;

const SMALL: [(u16, u16); 2] = [(48, 15), (60, 20)];
const LANGUAGES: [(&str, Locale); 2] = [("ko", Locale::Ko), ("en", Locale::En)];

/// Without spaces and frames, so that no break of a line can split what is looked for.
fn squash(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_whitespace() && *c != '│')
        .collect()
}

fn has(shown: &str, text: &str) {
    assert!(
        squash(shown).contains(&squash(text)),
        "no {text:?}:\n{shown}"
    );
}

fn done() -> Value {
    json!({"request_id": "", "status": "done"})
}

fn refused(message: &Value) -> Value {
    json!({"request_id": "", "status": "rejected",
        "error": {"code": "refused", "message": message}})
}

/// The running goal G3 with three decisions and two rows to know about on the home. Feedback gets `response`.
fn running(language: &str, response: &Value) -> Value {
    let mut data = scenario("home_running");
    data["snapshot"]["modes"]["locale"] = json!(language);
    data["script"] = json!([]);
    data["responses"] = json!([{"match": {"action": "feedback_submit"}, "response": response}]);
    data
}

/// The home as the feed fills it, with the second decision selected.
fn select_second(r: &mut Rig) {
    if r.screen.open_goal().is_some() {
        r.press(KeyCode::Esc);
    }
    assert_eq!(r.screen.open_goal(), None);
    let state = r.mock.lock().unwrap().state().clone();
    r.screen.home_mut().refresh(Some(&state));
    r.press(KeyCode::Down);
}

/// Feedback for G3, sent from its page, and then the home while its answer is on the way.
fn feedback(data: &Value) -> Rig {
    let mut r = Rig::start(data, 0.0, OPERATE);
    assert_eq!(r.screen.open_goal(), Some("G3"));
    r.key('f');
    r.key('x');
    r.settle();
    r
}

/// What the person selected, what `g` opens and which keys there are.
fn oriented(shown: &str, locale: Locale) {
    has(shown, "2/5");
    has(
        shown,
        &format!("{} · 로그인 화면", T::KindUnhold.text(locale)),
    );
    has(shown, "Enter");
    has(shown, T::Blockers.text(locale));
}

#[test]
fn a_long_result_leaves_the_selection_and_the_target_on_the_home() {
    let reason = json!({"key": "error.confirm_expired", "args": {}, "text_args": {}});
    for (language, locale) in LANGUAGES {
        for (response, fate, notice) in [
            (refused(&reason), RUN, T::Rejected),
            (done(), DROP, T::NoAnswer),
            (done(), RUN, T::Unknown),
        ] {
            let mut data = scenario("home_running");
            data["snapshot"]["modes"]["locale"] = json!(language);
            data["script"] = json!([]);
            data["responses"] = json!([{"match": {"action": "resume"}, "response": response},
                {"match": {"action": "pause"}, "response": response}]);
            let mut r = Rig::start(&data, 0.0, OPERATE);
            r.wire.hold_answer.store(true, SeqCst);
            r.key('p');
            r.until("the request", |r| r.wire.waiting.load(SeqCst));
            select_second(&mut r);
            r.wire.fate.store(fate, SeqCst);
            r.wire.lose_answer.store(notice == T::Unknown, SeqCst);
            r.wire.hold_answer.store(false, SeqCst);
            r.until("the answer", |r| r.screen.notice() == Some(notice));
            if notice == T::Unknown {
                r.wire.down.store(false, SeqCst);
                r.until("a connection", |r| r.screen.connected());
            }
            for size in SMALL {
                r.size = size;
                let shown = r.draw();
                has(&shown, notice.text(locale));
                if notice == T::Rejected {
                    let why = match locale {
                        Locale::Ko => "작업을 다시 선택하세요.",
                        _ => "Select the action again.",
                    };
                    has(&shown, why);
                }
                oriented(&shown, locale);
                has(&shown, T::StopKey.text(locale));
                has(&shown, &format!("G3 {}", T::WaitDecision.text(locale)));
                has(&shown, T::OpenGoal.text(locale));
            }
        }
    }
}

/// The word that a full stop was not sent also says what to do instead.
#[test]
fn an_unsent_stop_is_told_in_full_on_every_page_of_the_home() {
    for (language, locale) in LANGUAGES {
        for page in [None, Some('?'), Some('o'), Some('t'), Some('\n'), Some('^')] {
            let mut r = Rig::start(&running(language, &done()), 0.0, OPERATE);
            select_second(&mut r);
            r.wire.down.store(true, SeqCst);
            r.until("the loss", |r| !r.screen.connected());
            // The loss draws the rows anew, and Enter waits until a new row can have been read.
            r.settle();
            match page {
                Some('\n') => r.enter(),
                // The home's own question before it closes.
                Some('^') => {
                    let _ = r
                        .screen
                        .home_mut()
                        .key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE));
                }
                Some(key) => r.key(key),
                None => {}
            }
            r.key('!');
            assert_eq!(r.screen.notice(), Some(T::StopUnsent));
            for size in SMALL {
                r.size = size;
                let shown = r.draw();
                has(&shown, T::StopUnsent.text(locale));
                has(&shown, T::StopKey.text(locale));
                // The reader of one language does not get the other with the loss.
                has(&shown, T::Offline.text(locale));
                match page {
                    None => oriented(&shown, locale),
                    Some('o') => {
                        has(&shown, "›");
                        has(&shown, T::LookKeysSmall.text(locale));
                    }
                    Some('t') if locale == Locale::Ko => has(&shown, "Esc 홈"),
                    Some('t') => has(&shown, "Esc home"),
                    Some('^') => has(&shown, "Enter 종료 Esc 돌아가기"),
                    _ => has(&shown, "Esc"),
                }
            }
            // No size may break the drawing, and none that is large enough hides the word.
            for height in 1..=26 {
                for width in [1, 20, 47, 48, 49, 63, 64, 100] {
                    r.size = (width, height);
                    let shown = r.draw();
                    if width >= 48 && height >= 15 {
                        has(&shown, T::StopUnsent.text(locale));
                    }
                }
            }
        }
    }
}

/// Before the first connection, on the page that greets.
#[test]
fn the_first_page_makes_room_for_a_stop_that_was_not_sent() {
    let data = running("ko", &done());
    let mut r = Rig::opening(&data, 0.0, OPERATE, true);
    r.draw();
    r.key('!');
    for size in SMALL {
        r.size = size;
        let shown = r.draw();
        has(&shown, ko(T::StopUnsent));
        has(&shown, "Enter 시작");
    }
}

/// The settings of this screen, which `o` opens without the engine, show the option that a key
/// would change, also with fewer rows than options.
#[test]
fn the_selected_setting_stays_in_view() {
    let mut r = Rig::start(&running("ko", &done()), 0.0, OPERATE);
    select_second(&mut r);
    r.wire.down.store(true, SeqCst);
    r.until("the loss", |r| !r.screen.connected());
    r.key('o');
    r.key('!');
    r.size = (48, 15);
    for _ in 0..12 {
        let shown = r.draw();
        assert_eq!(shown.matches('›').count(), 1, "{shown}");
        r.press(KeyCode::Down);
    }
}

/// A result does not move a long text that is being read.
#[test]
fn a_result_keeps_the_place_in_a_long_text() {
    let mut r = Rig::start(&running("ko", &done()), 0.0, OPERATE);
    select_second(&mut r);
    r.size = (48, 15);
    r.key('t');
    r.draw();
    r.press(KeyCode::Down);
    r.press(KeyCode::Down);
    let before = r.draw();
    r.wire.fate.store(DROP, SeqCst);
    r.key('!');
    r.until("the answer", |r| r.screen.notice() == Some(T::StopUnknown));
    let after = r.draw();
    let first = |shown: &str| shown.lines().nth(2).unwrap().to_owned();
    assert_eq!(first(&before), first(&after), "{before}\n{after}");
    has(&after, ko(T::StopUnknown));
}

/// A reason that is longer than its room says so, and is whole in a larger window.
#[test]
fn a_reason_that_does_not_fit_is_marked() {
    let end = "끝부분";
    let name = format!("orch/{}{end}", "가나다라마".repeat(40));
    let message = json!({"key": "confirm.landing.branch",
        "args": {"commits": 9, "ref": name}, "text_args": {}});
    let mut r = feedback(&running("ko", &refused(&message)));
    r.enter();
    r.until("the answer", |r| r.screen.notice() == Some(T::Rejected));
    r.size = (48, 15);
    let shown = r.draw();
    assert!(!squash(&shown).contains(end), "{shown}");
    let rows: Vec<_> = shown.lines().collect();
    let foot = rows.iter().rposition(|row| row.contains(ko(T::StopKey)));
    let last = rows[foot.unwrap() - 1].trim_end();
    assert!(last.ends_with('…'), "{shown}");
    r.size = (100, 50);
    let shown = r.draw();
    has(&shown, end);
}

/// Text that was not on the screen has to be read before an Enter approves it.
#[test]
fn a_window_made_larger_approves_nothing_at_once() {
    for (before, after) in [((40, 10), (48, 15)), ((48, 15), (100, 50))] {
        let mut r = Rig::load("s1_web", 7.0);
        r.size = before;
        r.settle();
        r.settle();
        r.size = after;
        r.draw();
        r.enter();
        assert!(r.none_sent(), "{before:?} {after:?}");
        assert_eq!(r.screen.notice(), Some(T::Changed));
        r.settle();
        r.enter();
        // The small window has not shown the folders of its checks yet (§25.2).
        for _ in 0..5 {
            if r.screen.notice() == Some(T::RowUnread) {
                assert!(r.none_sent(), "{before:?} {after:?}");
                r.settle();
                r.enter();
            }
        }
        r.until("the approval", |r| !r.sent().is_empty());
        assert_eq!(r.kinds(), [ActionKind::BlueprintConfirm]);
    }
}

/// A blueprint whose cancelling the engine asks about, in these words.
fn asks(label: &Value) -> Rig {
    let mut data = scenario("s1_web");
    data["responses"] = json!([
        {"match": {"action": "blueprint_cancel"}, "response": {
            "request_id": "", "status": "needs_confirm", "challenge": {
                "challenge_id": "ch-1", "op": "blueprint_cancel", "op_label": label,
                "human_only": true, "expires_at": 1_999_999_999.0}}},
        {"match": {"action": "confirm"}, "response": done()},
    ]);
    let mut r = Rig::start(&data, 7.0, OPERATE);
    r.key('c');
    r.until_shown(ko(T::HumanOnly));
    r.settle();
    r
}

fn branch(name: &str) -> Value {
    json!({"key": "confirm.landing.branch", "args": {"commits": 9, "ref": name}, "text_args": {}})
}

#[test]
fn a_question_and_a_long_word_are_both_whole() {
    let name = "orch/a-branch-with-a-long-name-of-two-rows";
    let mut r = asks(&branch(name));
    // An Enter before the new size could be read.
    r.size = (48, 15);
    r.draw();
    r.enter();
    assert_eq!(r.screen.notice(), Some(T::Changed));
    for size in SMALL {
        r.size = size;
        r.settle();
        let shown = r.draw();
        has(&shown, &format!("{name} 브랜치에 반영할까요?"));
        has(&shown, ko(T::HumanOnly));
        has(&shown, ko(T::KeysDialog));
        has(&shown, ko(T::Changed));
        has(&shown, "목표 G1");
    }
    assert_eq!(r.kinds(), [ActionKind::BlueprintCancel]);
    r.enter();
    r.until("the confirmation", |r| r.sent().len() == 2);
}

/// A question of which a part is out of view gets no approval, until the window shows all of it.
#[test]
fn a_question_that_does_not_fit_cannot_be_approved() {
    let name = format!("orch/{}-end", "long-name-".repeat(40));
    let mut r = asks(&branch(&name));
    r.size = (48, 15);
    r.settle();
    let shown = r.draw();
    has(&shown, ko(T::Widen));
    has(&shown, ko(T::KeysDialog));
    r.enter();
    assert_eq!(r.screen.notice(), Some(T::Widen));
    assert_eq!(r.kinds(), [ActionKind::BlueprintCancel]);
    r.size = (100, 50);
    r.settle();
    let shown = r.draw();
    has(&shown, "-end 브랜치에 반영할까요?");
    r.enter();
    r.until("the confirmation", |r| r.sent().len() == 2);
}

/// `!` works in a window that is too small, so its failure is told there too.
#[test]
fn a_window_too_small_still_says_that_a_stop_was_not_sent() {
    let mut r = Rig::load("s1_web", 7.0);
    r.size = (47, 14);
    r.wire.down.store(true, SeqCst);
    r.until("the loss", |r| !r.screen.connected());
    r.key('!');
    let shown = r.draw();
    has(&shown, ko(T::TooSmall));
    has(&shown, ko(T::StopUnsent));
}

/// A character of two columns that begins in the last one has no cell for its second half. A
/// terminal moves it to the next row, and in the last row the next picture ended the program.
#[test]
fn no_character_is_cut_in_half_at_the_right_edge() {
    let pages = [
        ("home_running", 0.0, false),
        ("home_running", 0.0, true),
        ("s0_three_questions", 10.0, false),
        ("s1_cli", 7.0, false),
        ("s3_launch_countdown", 9.0, false),
        ("s5_proof_cli", 60.0, false),
        ("hold_three_strikes", 10.0, false),
    ];
    let mut cut = Vec::new();
    for (name, seconds, home) in pages {
        let mut data = scenario(name);
        data["snapshot"]["modes"]["locale"] = json!("ko");
        let mut r = Rig::start(&data, seconds, OPERATE);
        if home {
            select_second(&mut r);
        }
        for dialog in [false, true] {
            if dialog {
                r.settle();
                r.key('c');
            }
            r.screen.update(r.now);
            for width in 48..=160 {
                let mut terminal = Terminal::new(TestBackend::new(width, 24)).unwrap();
                let done = terminal
                    .draw(|f| f.render_widget(&r.screen, f.area()))
                    .unwrap();
                for y in 0..24 {
                    let last = done.buffer[(width - 1, y)].symbol();
                    if Span::raw(last).width() > 1 {
                        cut.push(format!("{name} {width} row {y}: {last}"));
                    }
                }
            }
        }
    }
    assert!(cut.is_empty(), "{} cut: {cut:#?}", cut.len());
}
