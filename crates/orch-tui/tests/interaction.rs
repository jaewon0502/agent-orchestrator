//! Feed terminal events through the public, layout-independent interaction boundary.
use crossterm::event::{
    Event,
    KeyCode::{self, *},
    KeyEvent, KeyEventKind, KeyModifiers as M,
    MouseButton::Left as Primary,
    MouseEvent,
    MouseEventKind::{self, Down, Drag, ScrollUp},
};
use orch_contract::ActionParams;
use orch_mock::MockEngine;
use orch_tui::{
    interaction::{
        Command, Context, Focus, Intent, Interaction, Modal, editor::MAX_BYTES, mouse::Rect,
        row_action,
    },
    link::{EngineLink, InputFrame, LinkAccess, LinkError},
};
use serde_json::json;
use std::time::{Duration, Instant};

fn key(k: KeyCode) -> Event {
    Event::Key(k.into())
}
fn ctrl(c: char) -> Event {
    Event::Key(KeyEvent::new(Char(c), M::CONTROL))
}
fn mouse(kind: MouseEventKind, column: u16, row: u16) -> Event {
    Event::Mouse(MouseEvent {
        kind,
        column,
        row,
        modifiers: M::NONE,
    })
}

const AREA: Rect = Rect {
    x: 2,
    y: 4,
    width: 14,
    height: 2,
};

struct Session {
    ui: Interaction,
    link: EngineLink<MockEngine>,
    now: Instant,
    capture: bool,
}

impl Session {
    fn new() -> Self {
        let mut link = EngineLink::new(MockEngine::load("confirm_modal_human_only").unwrap());
        link.connect().unwrap();
        Self {
            ui: Interaction::default(),
            link,
            now: Instant::now(),
            capture: true,
        }
    }

    fn send(&mut self, event: Event) -> Intent {
        let result = self
            .ui
            .handle(event, self.now, Context::new(&self.link), self.capture);
        if result == Intent::Command(Command::ToggleMouse) {
            self.capture = !self.capture;
        }
        result
    }

    fn type_text(&mut self, text: &str) {
        for c in text.chars() {
            assert_eq!(self.send(key(Char(c))), Intent::None);
        }
    }
}

#[test]
fn committed_jamo_are_only_shortcuts_in_navigation_and_escape_restores_the_entering_pane() {
    let mut s = Session::new();
    assert_eq!(
        s.send(key(Char('ㅔ'))),
        Intent::Command(Command::PauseResume)
    );
    assert!(s.ui.take_alias_hint());
    assert_eq!(s.send(key(Char('한'))), Intent::None);
    assert_eq!(s.send(key(Tab)), Intent::None);
    assert_eq!(s.ui.focus(), Focus::Cards);
    s.type_text("ㅑ한국어ㅂㅔㅑqops/15");
    assert!(!s.ui.take_alias_hint());
    assert_eq!(s.ui.draft().text(), "한국어ㅂㅔㅑqops/15");
    assert_eq!(s.send(key(Esc)), Intent::None);
    assert_eq!(s.ui.focus(), Focus::Cards);
    for focus in [Focus::Todo, Focus::Input, Focus::LivePeek, Focus::Cards] {
        assert_eq!(
            s.send(Event::Key(KeyEvent::new(BackTab, M::SHIFT))),
            Intent::None
        );
        assert_eq!(s.ui.focus(), focus);
    }
    assert_eq!(s.send(key(Char('/'))), Intent::None);
    assert_eq!(s.send(ctrl('j')), Intent::None);
    s.type_text("글e\u{301}👨‍👩‍👧");
    assert_eq!(s.send(ctrl('h')), Intent::None);
    assert_eq!(s.send(key(Backspace)), Intent::None);
    assert_eq!(s.ui.draft().text(), "한국어ㅂㅔㅑqops/15\n글");
    assert_eq!(
        s.send(Event::Key(KeyEvent::new(Char('!'), M::ALT | M::SHIFT))),
        Intent::None
    );
    assert!(s.ui.draft().text().ends_with("글!"));
    assert!(s.link.client_mut().requests().is_empty());
}

#[test]
fn held_ctrl_h_deletes_whole_typed_and_pasted_syllables_in_both_editors() {
    let mut s = Session::new();
    s.type_text("/");
    for search in [false, true] {
        if search {
            assert_eq!(s.send(ctrl('p')), Intent::None);
        }
        s.type_text("앞한");
        assert_eq!(s.send(Event::Paste("글".into())), Intent::None);
        for (kind, expected) in [
            (KeyEventKind::Press, "앞한"),
            (KeyEventKind::Repeat, "앞"),
            (KeyEventKind::Release, "앞"),
        ] {
            let bs = KeyEvent::new_with_kind(Char('h'), M::CONTROL, kind);
            assert_eq!(s.send(Event::Key(bs)), Intent::None);
            let editor = if search {
                s.ui.palette().unwrap().query()
            } else {
                s.ui.draft()
            };
            assert_eq!(editor.text(), expected);
        }
    }
    assert_eq!(s.ui.draft().text(), "앞");
    assert!(s.link.client_mut().requests().is_empty());
}

#[test]
fn mouse_reentry_and_reverse_tab_restore_the_original_pane_without_dropping_text() {
    let mut s = Session::new();
    s.ui.mouse.set_region(Focus::Cards, AREA, "카드", false);
    s.ui.set_editor(Rect { y: 8, ..AREA });
    for (row, pane) in [(4, Focus::Cards), (8, Focus::Input), (8, Focus::Input)] {
        assert_eq!(s.send(mouse(Down(Primary), 2, row)), Intent::Click(pane, 0));
        assert_eq!(
            s.send(mouse(MouseEventKind::Up(Primary), 2, row)),
            Intent::None
        );
        s.now += Duration::from_millis(500);
    }
    s.type_text("ㅂ한글q");
    assert_eq!(s.send(key(Esc)), Intent::None);
    assert_eq!(s.ui.focus(), Focus::Cards);
    for expected in [Focus::Todo, Focus::Input] {
        assert_eq!(
            s.send(Event::Key(KeyEvent::new(Tab, M::SHIFT))),
            Intent::None
        );
        assert_eq!(s.ui.focus(), expected);
    }
    assert_eq!(s.send(key(Esc)), Intent::None);
    assert_eq!(s.ui.focus(), Focus::Todo);
    assert_eq!(s.ui.draft().text(), "ㅂ한글q");
}

#[test]
fn palette_normalizes_korean_and_never_dispatches_a_pasted_command_or_alias() {
    let mut s = Session::new();
    s.type_text("/초안");
    assert_eq!(s.send(ctrl('p')), Intent::None);
    assert_eq!(s.send(Event::Paste("!\nqㅔ".into())), Intent::None);
    assert_eq!(s.ui.palette().unwrap().query().text(), "! qㅔ");
    assert_eq!(s.send(key(Enter)), Intent::None);
    assert_eq!(s.send(ctrl('c')), Intent::None);
    s.type_text("설정");
    assert_eq!(
        s.ui.palette().unwrap().results().collect::<Vec<_>>(),
        [Command::Settings]
    );
    assert_eq!(s.send(key(Enter)), Intent::Command(Command::Settings));
    assert_eq!(s.ui.focus(), Focus::Input);
    assert_eq!(s.ui.draft().text(), "초안");
    assert!(s.link.client_mut().requests().is_empty());
}

#[test]
fn a_visible_candidate_only_fills_a_matching_prefix_at_the_end() {
    let mut s = Session::new();
    s.type_text("/목");
    let scenario = json!({
        "about": "A visible suggestion can be retired by a new subscription",
        "snapshot": s.link.snapshot().unwrap(),
        "queries": {"autocomplete": [
            {"source":"goal","label":{"key":"autocomplete.goal"},"text":"목표 G1"},
            {"source":"worker","label":{"key":"autocomplete.goal"},"text":"목표 G2"},
            {"source":"goal","label":{"key":"autocomplete.recent"},"text":"목표 G3"},
            {"source":"goal","label":{"key":"autocomplete.goal","args":{"id":"G4"}},"text":"목표 G4"},
            {"source":"goal","label":{"key":"autocomplete.goal",
                "text_args":{"note":{"origin":"worker","text":"extra","tainted":true}}},"text":"목표 G5"},
            {"source":"goal","label":{"key":"autocomplete.goal"},"text":"목표\n!"},
            {"source":"goal","label":{"key":"autocomplete.goal"},"text":"문장"}
        ]}
    });
    s.link = EngineLink::new(MockEngine::from_json(&scenario.to_string()).unwrap());
    s.link.connect().unwrap();
    let list = s.link.autocomplete("목").unwrap();
    assert_eq!(s.link.candidates(&list, "목").len(), 1);
    for k in [Left, Right] {
        let context = Context::new(&s.link).with_completion(&list, 0);
        assert_eq!(s.ui.handle(key(k), s.now, context, true), Intent::None);
        assert_eq!(s.ui.draft().text(), "목");
    }
    s.link.connect().unwrap();
    let stale = Context::new(&s.link).with_completion(&list, 0);
    assert_eq!(s.ui.handle(key(Right), s.now, stale, true), Intent::None);
    assert_eq!(s.ui.draft().text(), "목");
    let fresh = s.link.autocomplete("목").unwrap();
    let context = Context::new(&s.link).with_completion(&fresh, 0);
    assert_eq!(s.ui.handle(key(Tab), s.now, context, true), Intent::None);
    assert_eq!(s.ui.draft().text(), "목표 G1");
    assert_eq!(s.ui.focus(), Focus::Input);
    assert_eq!(s.send(key(Tab)), Intent::None);
    assert_eq!(s.ui.focus(), Focus::Todo);
}

#[test]
fn completion_keeps_decomposed_korean_and_excludes_private_or_multiline_prefixes() {
    let mut s = Session::new();
    assert_eq!(s.ui.completion_prefix(), None);
    s.type_text("/목");
    assert_eq!(s.ui.completion_prefix().as_deref(), Some("목"));
    let scenario = json!({
        "about":"A decomposed prefix matches the normalized suggestion",
        "snapshot":s.link.snapshot().unwrap(),
        "queries":{"autocomplete":[
            {"source":"goal","label":{"key":"autocomplete.goal"},"text":"목표 G1"}
        ]}
    });
    s.link = EngineLink::new(MockEngine::from_json(&scenario.to_string()).unwrap());
    s.link.connect().unwrap();
    let list = s
        .link
        .autocomplete(&s.ui.completion_prefix().unwrap())
        .unwrap();
    let context = Context::new(&s.link).with_completion(&list, 0);
    assert_eq!(s.ui.handle(key(Tab), s.now, context, true), Intent::None);
    assert_eq!(s.ui.draft().text(), "목표 G1");
    assert_eq!(s.ui.draft().cursor(), "목표 G1".len());
    assert_eq!(s.send(key(Left)), Intent::None);
    assert_eq!(s.ui.completion_prefix(), None);
    assert_eq!(s.send(key(End)), Intent::None);
    assert_eq!(s.send(ctrl('p')), Intent::None);
    assert_eq!(s.ui.completion_prefix(), None);
    assert_eq!(s.send(key(Esc)), Intent::Closed(Modal::Commands));
    assert_eq!(s.send(ctrl('j')), Intent::None);
    assert_eq!(s.ui.completion_prefix(), None);
    assert_eq!(s.send(ctrl('c')), Intent::None);
    s.type_text(&format!("sk-proj-{}", "a".repeat(32)));
    assert_eq!(s.ui.completion_prefix(), None);
    assert_eq!(s.send(ctrl('c')), Intent::None);
    assert_eq!(s.send(Event::Paste("글".repeat(301))), Intent::None);
    assert_eq!(s.ui.completion_prefix(), None);
    assert!(s.link.client_mut().requests().is_empty());
}

#[test]
fn the_official_ghost_requires_a_fresh_key_even_after_repeated_cursor_motion() {
    let mut s = Session::new();
    s.link = EngineLink::new(MockEngine::load("autocomplete_ghost").unwrap());
    s.link.connect().unwrap();
    s.type_text("/C");
    let choices = s.link.autocomplete("C").unwrap();
    assert_eq!(s.send(key(Left)), Intent::None);
    for _ in 0..2 {
        let context = Context::new(&s.link).with_completion(&choices, 0);
        let repeat = Event::Key(KeyEvent::new_with_kind(
            Right,
            M::NONE,
            KeyEventKind::Repeat,
        ));
        assert_eq!(s.ui.handle(repeat, s.now, context, true), Intent::None);
        assert_eq!(s.ui.draft().text(), "C");
        assert_eq!(s.ui.draft().cursor(), 1);
    }
    let context = Context::new(&s.link).with_completion(&choices, 0);
    assert_eq!(s.ui.handle(key(Right), s.now, context, true), Intent::None);
    assert_eq!(s.ui.draft().text(), "C00013 보류 해제");
    assert!(s.link.client_mut().requests().is_empty());
}

#[test]
fn a_foreground_frame_only_accepts_a_shown_matching_choice_and_fails_closed_offline() {
    let mut s = Session::new();
    s.link = EngineLink::new(MockEngine::load("autocomplete_ghost").unwrap());
    s.link.connect().unwrap();
    s.type_text("/C");
    let list = s.link.autocomplete("C").unwrap();
    let frame = s.link.input_frame(Some(&list));
    assert!(frame.writable());
    assert_eq!(frame.suffix("C", 1), Some("00015 재개"));
    for visible in [None, Some(2)] {
        let context = Context::from_frame(&frame, visible);
        assert_eq!(s.ui.handle(key(Right), s.now, context, true), Intent::None);
        assert_eq!(s.ui.draft().text(), "C");
    }
    s.type_text("0");
    let stale = Context::from_frame(&frame, Some(1));
    assert_eq!(s.ui.handle(key(Right), s.now, stale, true), Intent::None);
    assert_eq!(s.ui.draft().text(), "C0");
    assert_eq!(s.send(key(Backspace)), Intent::None);
    let queued = Context::from_frame(&frame, Some(1));
    s.link.connect().unwrap();
    assert!(!frame.writable());
    assert!(frame.candidates("C").is_empty());
    assert_eq!(frame.suffix("C", 1), None);
    assert_eq!(s.ui.handle(key(Right), s.now, queued, true), Intent::None);
    assert_eq!(s.ui.draft().text(), "C");
    let new_stream = s.link.input_frame(Some(&list));
    assert!(new_stream.candidates("C").is_empty());
    let retired = Context::from_frame(&new_stream, Some(1));
    assert_eq!(s.ui.handle(key(Right), s.now, retired, true), Intent::None);
    assert_eq!(s.ui.draft().text(), "C");
    let fresh = s.link.autocomplete("C").unwrap();
    let frame = s.link.input_frame(Some(&fresh));
    let context = Context::from_frame(&frame, Some(1));
    assert_eq!(s.ui.handle(key(Tab), s.now, context, true), Intent::None);
    assert_eq!(s.ui.draft().text(), "C00015 재개");
    let offline = InputFrame::default();
    let context = Context::from_frame(&offline, Some(1));
    assert_eq!(
        s.ui.handle(key(Enter), s.now, context, true),
        Intent::Unavailable
    );
    assert_eq!(s.ui.draft().text(), "C00015 재개");
    assert!(s.link.client_mut().requests().is_empty());
}

#[test]
fn a_filtered_paste_neither_marks_an_accepted_draft_dirty_nor_moves_a_menu_choice() {
    let mut s = Session::new();
    s.type_text("/한글");
    assert_eq!(s.send(key(Enter)), Intent::Submit);
    for paste in ["", "\x1b[31m", "\x1b]52;c;YWJj\x07"] {
        assert_eq!(s.send(Event::Paste(paste.into())), Intent::None);
    }
    s.ui.finish_submission(true);
    assert!(s.ui.draft().text().is_empty());
    assert_eq!(s.send(key(Enter)), Intent::None);
    assert_eq!(s.send(ctrl('p')), Intent::None);
    assert_eq!(s.send(key(KeyCode::Down)), Intent::None);
    assert_eq!(s.send(Event::Paste("\x1b[31m".into())), Intent::None);
    assert_eq!(s.ui.palette().unwrap().index(), 1);
}

#[test]
fn legacy_enter_bursts_cannot_submit_across_a_redaction_or_palette_transition() {
    let mut s = Session::new();
    s.type_text(&format!("/sk-proj-{}", "a".repeat(32)));
    assert_eq!(s.send(key(Enter)), Intent::Redacted);
    for _ in 0..5 {
        s.now += Duration::from_millis(200);
        assert_eq!(s.send(key(Enter)), Intent::None);
    }
    let release = Event::Key(KeyEvent::new_with_kind(
        Enter,
        M::NONE,
        KeyEventKind::Release,
    ));
    assert_eq!(s.send(release), Intent::None);
    assert_eq!(s.send(key(Enter)), Intent::Submit);
    s.ui.finish_submission(true);
    s.type_text("일반 초안");
    assert_eq!(s.send(ctrl('p')), Intent::None);
    s.type_text("마우스");
    assert_eq!(s.send(key(Enter)), Intent::Command(Command::ToggleMouse));
    s.now += Duration::from_millis(50);
    assert_eq!(s.send(key(Enter)), Intent::None);
    s.now += Duration::from_millis(750);
    assert_eq!(s.send(key(Enter)), Intent::Submit);
}

#[test]
fn palette_enter_cannot_activate_the_todo_behind_it() {
    let mut s = Session::new();
    assert_eq!(s.ui.focus(), Focus::Todo);
    assert_eq!(s.send(ctrl('p')), Intent::None);
    s.type_text("마우스");
    assert_eq!(s.send(key(Enter)), Intent::Command(Command::ToggleMouse));
    assert_eq!(s.ui.modal(), None);
    s.now += Duration::from_millis(50);
    assert_eq!(s.send(key(Enter)), Intent::None);
    s.now += Duration::from_millis(750);
    assert_eq!(s.send(key(Enter)), Intent::Activate(Focus::Todo));
}

#[test]
fn palette_enter_cannot_confirm_the_quit_dialog_it_opens() {
    let mut s = Session::new();
    assert_eq!(s.send(ctrl('p')), Intent::None);
    s.type_text("나가기");
    assert_eq!(s.send(key(Enter)), Intent::None);
    assert_eq!(s.ui.modal(), Some(Modal::Quit));
    s.now += Duration::from_millis(50);
    assert_eq!(s.send(key(Enter)), Intent::None);
    let release = Event::Key(KeyEvent::new_with_kind(
        Enter,
        M::NONE,
        KeyEventKind::Release,
    ));
    assert_eq!(s.send(release), Intent::None);
    assert_eq!(s.send(key(Enter)), Intent::DialogKey(Modal::Quit, Enter));
}

#[test]
fn paste_is_inert_bounded_and_cannot_be_resubmitted_by_repeats_or_late_acks() {
    let mut s = Session::new();
    let payload = "한글\r\n\tfn main() { }\n!qㅑ\x1b]52;c;abc\x07";
    assert_eq!(s.send(Event::Paste(payload.into())), Intent::None);
    assert_eq!(s.ui.focus(), Focus::Todo);
    s.type_text("/");
    assert_eq!(s.send(Event::Paste(payload.into())), Intent::None);
    assert_eq!(s.ui.draft().text(), "한글\n\tfn main() { }\n!qㅑ");
    assert_eq!(s.ui.draft().chips()[0].lines, 3);
    assert_eq!(s.send(ctrl('e')), Intent::EditPaste);
    assert_eq!(
        s.send(Event::Paste("a".repeat(MAX_BYTES + 1))),
        Intent::TooLarge
    );
    assert!(s.link.client_mut().requests().is_empty());
    assert_eq!(s.send(key(Enter)), Intent::Submit);
    assert_eq!(s.send(key(Enter)), Intent::None);
    s.type_text("수정");
    s.ui.finish_submission(true);
    assert!(s.ui.draft().text().ends_with("수정"));
    assert_eq!(s.send(key(Enter)), Intent::Submit);
    s.ui.finish_submission(false);
    assert_eq!(s.send(key(Enter)), Intent::Submit);
    s.ui.finish_submission(true);
    assert_eq!(s.ui.draft().text(), "");
    assert_eq!(s.send(Event::Paste("a".repeat(MAX_BYTES))), Intent::None);
    assert_eq!(s.ui.draft().text().len(), MAX_BYTES);
    assert_eq!(s.send(key(Backspace)), Intent::None);
    assert!(s.ui.draft().text().is_empty());
}

#[test]
fn repeated_shortcuts_and_enter_cannot_act_on_a_fresh_paste() {
    let mut s = Session::new();
    s.type_text("ㅑ");
    let payload = "한글\n!qㅔ\n";
    assert_eq!(s.send(Event::Paste(payload.into())), Intent::None);
    for kind in [KeyEventKind::Repeat, KeyEventKind::Release] {
        for (key, modifiers) in [
            (Enter, M::NONE),
            (Char('!'), M::SHIFT),
            (Tab, M::NONE),
            (Char('t'), M::CONTROL),
            (Char('p'), M::CONTROL),
            (Char('c'), M::CONTROL),
            (Char('e'), M::CONTROL),
        ] {
            let event = Event::Key(KeyEvent::new_with_kind(key, modifiers, kind));
            assert_eq!(s.send(event), Intent::None);
        }
    }
    assert!(s.capture);
    assert_eq!(s.ui.focus(), Focus::Input);
    assert_eq!(s.ui.modal(), None);
    assert_eq!(s.ui.draft().text(), payload);
    assert!(s.link.client_mut().requests().is_empty());
    assert_eq!(s.send(key(Enter)), Intent::Submit);
    assert_eq!(s.send(key(Enter)), Intent::None);
}

#[test]
fn credentials_are_masked_and_split_input_requires_review_before_submission() {
    let mut s = Session::new();
    s.type_text("/");
    let fixture = "a".repeat(32);
    assert_eq!(
        s.send(Event::Paste(format!("sk-proj-{fixture}"))),
        Intent::Redacted
    );
    assert_eq!(s.ui.draft().text(), "[REDACTED]");
    assert!(s.ui.draft().chips()[0].redacted);
    assert_eq!(s.send(key(Backspace)), Intent::None);
    s.type_text("sk-proj-");
    assert_eq!(s.send(Event::Paste(fixture.clone())), Intent::Redacted);
    assert_eq!(s.ui.draft().text(), "[REDACTED]");
    s.ui.set_editor(AREA);
    assert_eq!(s.ui.mouse.text(Focus::Input), Some("[REDACTED]"));
    assert_eq!(s.send(key(Backspace)), Intent::None);
    s.type_text(&format!("sk-proj-{fixture}"));
    assert_eq!(s.send(key(Enter)), Intent::Redacted);
    assert_eq!(s.ui.draft().text(), "[REDACTED]");
    assert!(s.link.client_mut().requests().is_empty());
}

#[test]
fn edit_paste_requires_a_fresh_shortcut_in_the_active_input() {
    let mut s = Session::new();
    s.type_text("/입력");
    assert_eq!(s.send(ctrl('e')), Intent::None);
    assert_eq!(s.send(Event::Paste("첫 줄\n둘째 줄".into())), Intent::None);
    for kind in [KeyEventKind::Repeat, KeyEventKind::Release] {
        let repeated = KeyEvent::new_with_kind(Char('e'), M::CONTROL, kind);
        assert_eq!(s.send(Event::Key(repeated)), Intent::None);
    }
    s.ui.open(Modal::Dialog);
    assert_eq!(s.send(ctrl('e')), Intent::None);
    assert_eq!(s.send(key(Esc)), Intent::Closed(Modal::Dialog));
    assert_eq!(s.send(key(Esc)), Intent::None);
    assert_eq!(s.send(ctrl('e')), Intent::None);
    s.type_text("/");
    assert_eq!(s.send(ctrl('e')), Intent::EditPaste);
    assert_eq!(s.ui.draft().text(), "입력첫 줄\n둘째 줄");
    assert!(s.link.client_mut().requests().is_empty());
}

#[test]
fn ctrl_c_prioritizes_explicit_selection_then_draft_then_timed_exit_never_stop() {
    let mut s = Session::new();
    s.type_text("/한글 문장");
    s.ui.set_editor(AREA);
    assert_eq!(
        s.send(mouse(Down(Primary), 3, 4)),
        Intent::Click(Focus::Input, 0)
    );
    assert_eq!(s.send(mouse(Drag(Primary), 5, 4)), Intent::None);
    assert_eq!(s.ui.mouse.selected(), Some("한글"));
    assert_eq!(s.send(ctrl('c')), Intent::CopySelection);
    assert_eq!(s.send(key(Esc)), Intent::None);
    assert_eq!(s.ui.focus(), Focus::Input);
    assert_eq!(s.ui.draft().text(), "한글 문장");
    assert_eq!(s.send(ctrl('c')), Intent::None);
    assert_eq!(s.ui.draft().text(), "");
    assert_eq!(s.send(ctrl('c')), Intent::ExitHint);
    s.now += Duration::from_millis(2001);
    assert_eq!(s.send(ctrl('c')), Intent::ExitHint);
    s.now += Duration::from_secs(2);
    assert_eq!(s.send(ctrl('c')), Intent::None);
    assert_eq!(s.ui.modal(), Some(Modal::Quit));
    assert_eq!(s.send(ctrl('c')), Intent::Closed(Modal::Quit));
    assert!(s.link.client_mut().requests().is_empty());
}

#[test]
fn interrupt_clears_a_parked_draft_before_starting_the_exit_sequence() {
    for leave in [Esc, Tab] {
        let mut s = Session::new();
        s.type_text("/초안");
        assert_eq!(s.send(Event::Paste(" 가\n나".into())), Intent::None);
        assert_eq!(s.send(key(leave)), Intent::None);
        let focus = s.ui.focus();
        assert_ne!(focus, Focus::Input);
        assert_eq!(s.ui.draft().text(), "초안 가\n나");
        assert_eq!(s.ui.draft().chips().len(), 1);
        assert_eq!(s.send(ctrl('c')), Intent::None);
        assert!(s.ui.draft().text().is_empty());
        assert!(s.ui.draft().chips().is_empty());
        assert_eq!(s.ui.focus(), focus);
        assert_eq!(s.send(ctrl('c')), Intent::ExitHint);
        assert_eq!(s.ui.modal(), None);
        assert!(s.link.client_mut().requests().is_empty());
    }
}

#[test]
fn interrupt_preserves_a_hidden_draft_and_chip_until_the_editor_returns() {
    let mut s = Session::new();
    s.type_text("/초안");
    assert_eq!(s.send(Event::Paste(" 가\n나".into())), Intent::None);
    assert_eq!(s.send(key(Esc)), Intent::None);
    for (w, h) in [(31, 10), (32, 9)] {
        assert_eq!(s.send(Event::Resize(w, h)), Intent::Resize(w, h));
        assert_eq!(s.send(ctrl('c')), Intent::None);
        assert_eq!(s.ui.draft().text(), "초안 가\n나");
        assert_eq!(s.ui.draft().chips().len(), 1);
        assert_eq!(s.ui.modal(), None);
    }
    assert_eq!(s.send(Event::Resize(32, 10)), Intent::Resize(32, 10));
    assert_eq!(s.send(ctrl('c')), Intent::None);
    assert!(s.ui.draft().text().is_empty());
    assert!(s.ui.draft().chips().is_empty());
    assert_eq!(s.send(ctrl('c')), Intent::ExitHint);
    assert!(s.link.client_mut().requests().is_empty());
}

#[test]
fn toggling_mouse_preserves_draft_chip_modal_peek_and_independent_scroll() {
    use orch_client::EngineClient;
    use orch_contract::{ActionKind, ActionRequest, Expect};
    let mut s = Session::new();
    let mut arena = MockEngine::load("s3_arena").unwrap();
    arena.play_to_end().unwrap();
    arena
        .act(&ActionRequest {
            request_id: "launch".into(),
            action: ActionKind::LaunchNow,
            target: None,
            item_id: None,
            params: ActionParams::LaunchNow {},
            expect: Expect {
                snapshot_seq: None,
                item_version: None,
                blueprint: None,
                merge_id: None,
            },
        })
        .unwrap();
    let scenario = json!({
        "about": "Mouse capture changes must preserve the current attempt subscription",
        "snapshot": arena.state(),
        "queries": {"peek": {
            "attempt_id":"A00021", "card_id":"C00011", "model":null,
            "entries":[], "next_index":0, "raw_pages":0
        }}
    });
    s.link = EngineLink::new(MockEngine::from_json(&scenario.to_string()).unwrap());
    s.link.connect().unwrap();
    let mut peek = s.link.peek("C00011", "A00021", s.now).unwrap();
    s.ui.mouse
        .set_region(Focus::LivePeek, AREA, "A00021\n가\n나\n다", true);
    assert_eq!(s.send(mouse(ScrollUp, 3, 4)), Intent::None);
    assert_eq!(s.ui.mouse.offset(Focus::LivePeek), 1);
    s.type_text("/요청");
    assert_eq!(s.send(Event::Paste("a\nb".into())), Intent::None);
    s.ui.open(Modal::Dialog);
    for enabled in [false, true] {
        assert_eq!(s.send(ctrl('t')), Intent::Command(Command::ToggleMouse));
        assert_eq!(s.capture, enabled);
        assert_eq!(s.send(mouse(ScrollUp, 3, 4)), Intent::None);
        assert_eq!(s.send(mouse(Down(Primary), 2, 4)), Intent::None);
        assert_eq!(s.ui.modal(), Some(Modal::Dialog));
        assert_eq!(s.ui.draft().chips().len(), 1);
        assert_eq!(s.ui.draft().text(), "요청a\nb");
        assert_eq!(s.ui.focus(), Focus::Input);
        assert_eq!(s.ui.mouse.offset(Focus::LivePeek), 1);
        assert_eq!(s.ui.mouse.text(Focus::LivePeek), Some("A00021\n가\n나\n다"));
        s.now += Duration::from_secs(1);
        assert!(s.link.poll_peek(&mut peek, s.now).unwrap());
        assert_eq!(peek.view().attempt_id, "A00021");
        assert!(s.link.client_mut().requests().is_empty());
    }
    assert_eq!(s.send(key(Esc)), Intent::Closed(Modal::Dialog));
    s.capture = false;
    assert_eq!(s.send(mouse(Down(Primary), 2, 4)), Intent::None);
    s.capture = true;
    assert_eq!(s.send(Event::Resize(2, 1)), Intent::Resize(2, 1));
    assert_eq!(s.send(mouse(Down(Primary), 2, 4)), Intent::None);
    assert_eq!(s.ui.focus(), Focus::Input);
    assert_eq!(s.ui.draft().text(), "요청a\nb");
}

#[test]
fn a_wheel_scroll_in_the_editor_survives_redraw_until_the_next_edit() {
    let mut s = Session::new();
    s.type_text("/");
    assert_eq!(
        s.send(Event::Paste("첫째\n둘째\n셋째\n넷째".into())),
        Intent::None
    );
    assert_eq!(s.ui.set_editor(AREA).top, 2);
    assert_eq!(s.send(mouse(ScrollUp, 3, 4)), Intent::None);
    assert_eq!(s.ui.set_editor(AREA).top, 1);
    assert_eq!(s.send(ctrl('t')), Intent::Command(Command::ToggleMouse));
    assert_eq!(s.ui.set_editor(AREA).top, 1);
    assert_eq!(s.send(key(Char('!'))), Intent::StopAll);
    assert_eq!(s.send(key(Char('개'))), Intent::None);
    assert_eq!(s.ui.set_editor(AREA).top, 2);
}

#[test]
fn drag_survives_redraw_when_the_next_line_starts_inside_a_wide_cell() {
    let mut s = Session::new();
    s.type_text("/");
    assert_eq!(
        s.send(Event::Paste("한글가나\nabcdef".into())),
        Intent::None
    );
    let area = Rect { width: 4, ..AREA };
    assert_eq!(s.ui.set_editor(area).left, 3);
    assert_eq!(
        s.send(mouse(Down(Primary), 3, 4)),
        Intent::Click(Focus::Input, 6)
    );
    assert_eq!(s.ui.set_editor(area).left, 3);
    assert_eq!(s.send(mouse(Drag(Primary), 5, 4)), Intent::None);
    assert_eq!(s.ui.mouse.selected(), Some("가나"));
    assert_eq!(s.send(ctrl('c')), Intent::CopySelection);
    assert_eq!(s.ui.draft().text(), "한글가나\nabcdef");
    assert_eq!(
        s.send(mouse(MouseEventKind::Up(Primary), 5, 4)),
        Intent::None
    );
    for _ in 0..2 {
        assert_eq!(s.send(ctrl('t')), Intent::Command(Command::ToggleMouse));
        assert_eq!(s.ui.set_editor(area).left, 3);
        assert_eq!(s.ui.mouse.selected(), Some("가나"));
    }
}

#[test]
fn collapsing_the_editor_cannot_turn_a_copy_into_a_draft_clear() {
    let mut s = Session::new();
    s.type_text("/한글 문장");
    s.ui.set_editor(AREA);
    assert_eq!(
        s.send(mouse(Down(Primary), 3, 4)),
        Intent::Click(Focus::Input, 0)
    );
    assert_eq!(s.send(mouse(Drag(Primary), 5, 4)), Intent::None);
    for (w, h) in [(0, 0), (80, 24)] {
        assert_eq!(s.send(Event::Resize(w, h)), Intent::Resize(w, h));
        s.ui.set_editor(AREA);
    }
    assert_eq!(s.send(ctrl('c')), Intent::CopySelection);
    assert_eq!(s.ui.mouse.selected(), Some("한글"));
    assert_eq!(s.ui.draft().text(), "한글 문장");
}

#[test]
fn terminal_focus_loss_cancels_drag_and_interrupt_sequences() {
    let mut s = Session::new();
    s.ui.mouse.set_region(Focus::Todo, AREA, "한글 문장", false);
    assert_eq!(
        s.send(mouse(Down(Primary), 3, 4)),
        Intent::Click(Focus::Todo, 0)
    );
    assert_eq!(s.send(Event::FocusLost), Intent::None);
    assert_eq!(s.send(Event::FocusGained), Intent::None);
    assert_eq!(s.send(mouse(Drag(Primary), 5, 4)), Intent::None);
    assert!(s.ui.mouse.selected().is_none());
    assert_eq!(s.send(ctrl('c')), Intent::ExitHint);
    assert_eq!(s.send(Event::FocusLost), Intent::None);
    assert_eq!(s.send(Event::FocusGained), Intent::None);
    assert_eq!(s.send(ctrl('c')), Intent::ExitHint);
    assert_eq!(s.ui.modal(), None);
}

#[test]
fn a_delayed_explicit_repeat_cannot_approve_a_new_challenge() {
    let mut s = Session::new();
    assert_eq!(s.send(key(Enter)), Intent::Activate(Focus::Todo));
    s.ui.open(Modal::Confirmation);
    // A long initial repeat delay passes the 750 ms burst window. When the terminal
    // reports the key kind, the held Enter still cannot approve the challenge it opened.
    s.now += Duration::from_millis(900);
    for kind in [KeyEventKind::Repeat, KeyEventKind::Release] {
        assert_eq!(
            s.send(Event::Key(KeyEvent::new_with_kind(Enter, M::NONE, kind))),
            Intent::None
        );
    }
    assert_eq!(s.ui.modal(), Some(Modal::Confirmation));
    assert_eq!(
        s.send(key(Enter)),
        Intent::DialogKey(Modal::Confirmation, Enter)
    );
}

#[test]
fn a_held_enter_cannot_open_and_approve_a_challenge_in_one_burst() {
    let mut s = Session::new();
    assert_eq!(s.send(key(Enter)), Intent::Activate(Focus::Todo));
    s.ui.open(Modal::Confirmation);
    for delay in [500, 50, 50, 50, 50, 50, 50] {
        s.now += Duration::from_millis(delay);
        assert_eq!(s.send(key(Enter)), Intent::None);
    }
    s.now += Duration::from_millis(750);
    assert_eq!(
        s.send(key(Enter)),
        Intent::DialogKey(Modal::Confirmation, Enter)
    );
    s.ui.open(Modal::Confirmation);
    assert_eq!(
        s.send(Event::Key(KeyEvent::new_with_kind(
            Enter,
            M::NONE,
            KeyEventKind::Release
        ))),
        Intent::None
    );
    assert_eq!(
        s.send(key(Enter)),
        Intent::DialogKey(Modal::Confirmation, Enter)
    );
}

#[test]
fn access_changes_retire_cached_frames_and_choices_without_a_reconnect() {
    let mut s = Session::new();
    s.link = EngineLink::new(MockEngine::load("autocomplete_ghost").unwrap());
    s.link.connect().unwrap();
    s.type_text("/C");
    let list = s.link.autocomplete("C").unwrap();
    let old = s.link.input_frame(Some(&list));
    let queued = Context::from_frame(&old, Some(1));
    s.link.poll().unwrap();
    assert!(old.suffix("C", 1).is_some());
    s.link = s.link.with_access(|_| LinkAccess::StopOnly);
    assert!(!old.writable());
    assert!(!old.can_stop());
    assert!(old.candidates("C").is_empty());
    let restricted = s.link.input_frame(Some(&list));
    assert!(restricted.can_stop());
    assert!(!restricted.writable());
    s.link = s.link.with_access(|_| LinkAccess::Operate { leased: true });
    assert!(!restricted.can_stop());
    assert!(s.link.writable());
    assert!(s.link.candidates(&list, "C").is_empty());
    assert!(s.link.input_frame(Some(&list)).candidates("C").is_empty());
    assert_eq!(s.ui.handle(key(Right), s.now, queued, true), Intent::None);
    assert_eq!(s.ui.draft().text(), "C");
    let direct = Context::new(&s.link).with_completion(&list, 1);
    assert_eq!(s.ui.handle(key(Right), s.now, direct, true), Intent::None);
    assert_eq!(s.ui.draft().text(), "C");
    let fresh = s.link.autocomplete("C").unwrap();
    assert!(!s.link.candidates(&fresh, "C").is_empty());
}

#[test]
fn direct_contexts_do_not_regain_access_after_a_live_downgrade() {
    use std::cell::Cell;

    thread_local! {
        static ACCESS: Cell<LinkAccess> = const { Cell::new(LinkAccess::Operate { leased: true }) };
    }
    let mut s = Session::new();
    s.link = s.link.with_access(|_| ACCESS.get());
    s.type_text("/초안");
    let submit = Context::new(&s.link);
    let interrupt = Context::new(&s.link);
    assert!(submit.writable() && interrupt.can_stop());

    ACCESS.set(LinkAccess::ReadOnly);
    assert!(!s.link.can_stop());
    ACCESS.set(LinkAccess::Operate { leased: true });
    assert!(s.link.writable());
    assert_eq!(
        s.ui.handle(key(Enter), s.now, submit, true),
        Intent::Unavailable
    );
    assert_eq!(
        s.ui.handle(key(Char('!')), s.now, interrupt, true),
        Intent::Unavailable
    );
    assert_eq!(s.ui.draft().text(), "초안");
    assert_eq!(s.send(key(Char('!'))), Intent::StopAll);
}

#[test]
fn stop_only_allows_interrupt_but_not_submission_and_retires_on_reconnect() {
    let mut s = Session::new();
    s.link = s.link.with_access(|_| LinkAccess::StopOnly);
    let frame = s.link.input_frame(None);
    s.type_text("/초안");
    assert_eq!(s.send(key(Enter)), Intent::Unavailable);
    assert_eq!(s.send(key(Char('!'))), Intent::StopAll);
    let from_frame = Context::from_frame(&frame, None);
    assert_eq!(
        s.ui.handle(key(Char('!')), s.now, from_frame, true),
        Intent::StopAll
    );
    let queued = Context::from_frame(&frame, None);
    s.link.connect().unwrap();
    assert_eq!(
        s.ui.handle(key(Char('!')), s.now, queued, true),
        Intent::Unavailable
    );
    assert_eq!(s.ui.draft().text(), "초안");
    assert!(s.link.client_mut().requests().is_empty());
}

#[test]
fn read_only_stop_keeps_the_confirmation_open() {
    let mut s = Session::new();
    s.ui.open(Modal::Confirmation);
    let offline = InputFrame::default();
    let context = Context::from_frame(&offline, None);
    assert_eq!(
        s.ui.handle(key(Char('!')), s.now, context, true),
        Intent::Unavailable
    );
    assert_eq!(s.ui.modal(), Some(Modal::Confirmation));
    assert!(s.link.client_mut().requests().is_empty());
}

#[test]
fn only_fresh_unmodified_enter_can_confirm_and_only_physical_bang_stops() {
    let mut s = Session::new();
    s.ui.open(Modal::Confirmation);
    for kind in [KeyEventKind::Repeat, KeyEventKind::Release] {
        for code in [Char('!'), Enter, Char('q')] {
            assert_eq!(
                s.send(Event::Key(KeyEvent::new_with_kind(code, M::NONE, kind))),
                Intent::None
            );
        }
    }
    for event in [
        Event::Paste("!\r\n".into()),
        key(Char('ㅔ')),
        ctrl('p'),
        key(Tab),
        Event::Key(KeyEvent::new(Enter, M::SHIFT)),
    ] {
        assert_eq!(s.send(event), Intent::None);
    }
    assert_eq!(
        s.send(key(Enter)),
        Intent::DialogKey(Modal::Confirmation, Enter)
    );
    assert_eq!(s.send(key(Enter)), Intent::None);
    assert!(s.link.client_mut().requests().is_empty());
    assert_eq!(
        s.send(Event::Key(KeyEvent::new(Char('!'), M::SHIFT))),
        Intent::StopAll
    );
    s.link.stop_all("explicit-emergency".into()).unwrap();
    let requests = s.link.client_mut().requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].params,
        ActionParams::Stop {
            scope: "all".into(),
            target: None
        }
    );
}

#[test]
fn offline_editing_does_not_submit_or_replay_and_local_quit_remains_available() {
    let mut s = Session::new();
    *s.link.client_mut() = MockEngine::load("engine_offline").unwrap();
    assert_eq!(s.link.poll(), Err(LinkError::Offline));
    s.type_text("/오프라인");
    assert_eq!(s.send(key(Enter)), Intent::Unavailable);
    assert_eq!(s.send(ctrl('q')), Intent::None);
    assert_eq!(s.send(key(Enter)), Intent::DialogKey(Modal::Quit, Enter));
    assert_eq!(s.send(key(Esc)), Intent::Closed(Modal::Quit));
    *s.link.client_mut() = MockEngine::load("home_quota_levels").unwrap();
    s.link.connect().unwrap();
    assert_eq!(s.ui.draft().text(), "오프라인");
    assert!(s.link.client_mut().requests().is_empty());
    assert_eq!(s.send(key(Enter)), Intent::Submit);
}

#[test]
fn reserved_or_ambiguous_row_keys_never_shadow_home_actions() {
    let s = Session::new();
    let mut row = s.link.snapshot().unwrap().todo.decide_now[0].clone();
    assert!(row_action(&row, Enter).unwrap().human_only);
    for c in "spgmweobuqi/!?1".chars() {
        row.actions[0].key = c.to_string();
        assert!(row_action(&row, Char(c)).is_none());
    }
    row.actions[0].key = "r".into();
    assert!(row_action(&row, Char('r')).is_some());
    row.actions.push(row.actions[0].clone());
    assert!(row_action(&row, Char('r')).is_none());
}
