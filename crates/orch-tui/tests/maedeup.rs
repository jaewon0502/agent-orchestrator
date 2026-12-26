//! Exercise the public widget with a real terminal buffer and a deterministic clock.
use orch_mock::MockEngine;
use orch_tui::{
    link::EngineLink,
    maedeup::{Density, Maedeup, Page, Preferences, metrics::AgentMemory, nuri::Mood},
};
use ratatui::{
    Terminal,
    backend::TestBackend,
    buffer::{Buffer, Cell},
    crossterm::event::{
        KeyCode::{self, Char, Enter, Esc},
        KeyEvent, KeyModifiers,
    },
    layout::Rect,
};

fn press(ui: &mut Maedeup, code: KeyCode) {
    assert!(!ui.key(KeyEvent::new(code, KeyModifiers::NONE)));
}

fn draw(ui: &Maedeup, w: u16, h: u16) -> Buffer {
    let mut terminal = Terminal::new(TestBackend::new(w + 6, h + 4)).unwrap();
    let slot = Rect::new(3, 2, w, h);
    terminal.draw(|f| f.render_widget(ui, slot)).unwrap();
    let buffer = terminal.backend().buffer();
    for pos in buffer.area.positions().filter(|&p| !slot.contains(p)) {
        assert_eq!(
            buffer[pos],
            Cell::EMPTY,
            "overflow at {pos:?} on {:?}",
            ui.page()
        );
    }
    buffer.clone()
}

#[test]
fn every_panel_respects_an_offset_viewport_even_when_too_small() {
    use Page::*;
    for (w, h) in [
        (100, 30),
        (80, 24),
        (60, 18),
        (48, 14),
        (40, 12),
        (1, 1),
        (0, 0),
        (160, 48),
    ] {
        let mut ui = Maedeup::demo();
        assert_eq!(ui.page(), Welcome);
        draw(&ui, w, h);
        if w < 48 || h < 14 {
            for key in [Enter, Enter, Enter, Char('!'), Char('o')] {
                press(&mut ui, key);
                assert_eq!(ui.page(), Welcome);
            }
            continue;
        }
        for (key, expected) in [
            (Enter, Home),
            (Char('o'), Settings),
            (Esc, Home),
            (Char('/'), NewGoal),
            (Esc, Home),
            (Enter, Review),
            (Esc, Home),
            (Char('t'), Bottlenecks),
            (Char('?'), Guide),
            (Esc, Bottlenecks),
            (Char('q'), Exit),
        ] {
            press(&mut ui, key);
            assert_eq!(ui.page(), expected);
            draw(&ui, w, h);
        }
    }
}

#[test]
fn read_only_snapshot_cannot_simulate_actions_and_resync_discards_old_rows() {
    let mut link = EngineLink::new(MockEngine::load("home_running").unwrap());
    link.connect().unwrap();
    let mut ui = Maedeup::from_snapshot(link.snapshot());
    press(&mut ui, Enter);
    let original = draw(&ui, 100, 30);
    assert_eq!(ui.mood(), Mood::Turn);
    press(&mut ui, Char('!'));
    press(&mut ui, Char('r'));
    assert_eq!(ui.page(), Page::Home);
    assert_eq!(draw(&ui, 100, 30), original);
    press(&mut ui, Enter);
    draw(&ui, 100, 30);
    press(&mut ui, Enter);
    assert_eq!(ui.page(), Page::Review);
    assert_eq!(ui.mood(), Mood::Turn);
    ui.refresh(None);
    let mut disconnected = Maedeup::from_snapshot(None);
    press(&mut disconnected, Enter);
    assert_eq!(ui.page(), Page::Home);
    assert_eq!(ui.mood(), Mood::Rest);
    let offline = draw(&ui, 100, 30);
    assert_ne!(offline, original);
    assert_eq!(offline, draw(&disconnected, 100, 30));
    assert!(link.client_mut().requests().is_empty());
    ui.refresh(link.snapshot());
    assert_eq!(draw(&ui, 100, 30), original);
}

#[test]
fn preview_changes_only_on_explicit_keys_and_injected_time() {
    let mut ui = Maedeup::demo();
    press(&mut ui, Enter);
    assert_eq!(ui.mood(), Mood::Turn);
    let full = draw(&ui, 100, 30);
    let shown = ui.preferences();
    let hidden = [
        Preferences {
            details: false,
            ..shown
        },
        Preferences {
            memory: false,
            ..shown
        },
        Preferences {
            character: false,
            ..shown
        },
    ];
    for prefs in hidden {
        ui.set_preferences(prefs);
        assert_ne!(draw(&ui, 100, 30), full);
        ui.set_preferences(shown);
        assert_eq!(draw(&ui, 100, 30), full);
    }
    // These letters belong to the operating screen; the settings page hides and shows the rest.
    for key in ['d', 'm', 'n'] {
        press(&mut ui, Char(key));
        assert_eq!(draw(&ui, 100, 30), full);
    }
    assert!(ui.moving());
    press(&mut ui, Char(' '));
    assert!(!ui.moving());
    let still = draw(&ui, 100, 30);
    ui.set_tick(500);
    assert_eq!(draw(&ui, 100, 30), still);
    press(&mut ui, Char(' '));
    press(&mut ui, Char('!'));
    assert_eq!(ui.mood(), Mood::Rest);
    assert!(!ui.moving());
    press(&mut ui, Enter);
    assert_eq!(ui.mood(), Mood::Turn);
    press(&mut ui, Enter);
    draw(&ui, 100, 30);
    press(&mut ui, Enter);
    assert_eq!(ui.page(), Page::Home);
    assert_eq!(ui.mood(), Mood::Merged);
    ui.set_tick(527);
    assert_eq!(ui.mood(), Mood::Merged);
    ui.set_tick(528);
    assert_eq!(ui.mood(), Mood::Turn);
    for _ in 0..2 {
        press(&mut ui, Enter);
        assert_eq!(ui.page(), Page::Review);
        draw(&ui, 100, 30);
        press(&mut ui, Enter);
    }
    assert_eq!(ui.mood(), Mood::Working);
    press(&mut ui, Enter);
    assert_eq!(ui.page(), Page::Home);
    draw(&ui, 80, 24);
    press(&mut ui, Char('q'));
    assert!(ui.key(KeyEvent::new(Enter, KeyModifiers::NONE)));
}

#[test]
fn cancelling_exit_from_help_preserves_the_panel_and_its_position() {
    let mut ui = Maedeup::demo();
    press(&mut ui, Enter);
    let first = draw(&ui, 80, 18);
    press(&mut ui, KeyCode::PageDown);
    let scrolled = draw(&ui, 80, 18);
    assert_ne!(first, scrolled);
    press(&mut ui, Char('t'));
    let top = draw(&ui, 80, 18);
    press(&mut ui, KeyCode::Down);
    press(&mut ui, KeyCode::Down);
    let resources = draw(&ui, 80, 18);
    assert_ne!(resources, top);
    press(&mut ui, Char('?'));
    press(&mut ui, Char('q'));
    press(&mut ui, Esc);
    assert_eq!(ui.page(), Page::Guide);
    press(&mut ui, Esc);
    assert_eq!(ui.page(), Page::Bottlenecks);
    assert_eq!(resources, draw(&ui, 80, 18));
    press(&mut ui, Esc);
    assert_eq!(scrolled, draw(&ui, 80, 18));
}

#[test]
fn only_the_database_decision_triggers_the_sample_merge() {
    let mut ui = Maedeup::demo();
    press(&mut ui, Enter);
    press(&mut ui, KeyCode::Down);
    press(&mut ui, Enter);
    draw(&ui, 100, 30);
    press(&mut ui, Enter);
    assert_eq!(ui.mood(), Mood::Turn);
    press(&mut ui, KeyCode::Up);
    press(&mut ui, Enter);
    draw(&ui, 100, 30);
    press(&mut ui, Enter);
    assert_eq!(ui.mood(), Mood::Merged);
    ui.set_tick(28);
    assert_eq!(ui.mood(), Mood::Turn);
    press(&mut ui, Char('r'));
    assert_eq!(ui.page(), Page::Welcome);
    let mut fresh = Maedeup::demo();
    fresh.set_tick(28);
    assert_eq!(draw(&ui, 100, 30), draw(&fresh, 100, 30));
}

#[test]
fn a_refresh_during_exit_confirmation_cannot_reopen_a_stale_review() {
    let mut ui = Maedeup::demo();
    for code in [Enter, Enter, Char('?'), Char('q')] {
        press(&mut ui, code);
    }
    ui.refresh(None);
    press(&mut ui, Esc);
    press(&mut ui, Esc);
    assert_eq!(ui.page(), Page::Home);
    draw(&ui, 80, 24);
}

// Read the actual cell contents, skipping continuations of double-width Hangul.
fn screen(ui: &Maedeup, w: u16, h: u16) -> String {
    let b = draw(ui, w, h);
    let mut text = String::new();
    for y in 2..h + 2 {
        let mut x = 3;
        while x < w + 3 {
            let symbol = b[(x, y)].symbol();
            text.push_str(symbol);
            x += ratatui::text::Span::raw(symbol).width().max(1) as u16;
        }
        text.push('\n');
    }
    text
}

#[test]
fn compact_review_keeps_the_current_subject_and_risk_through_the_last_page() {
    let mut ui = Maedeup::demo();
    press(&mut ui, Enter);
    let home = screen(&ui, 100, 30);
    assert!(home.contains("작업 중 7장") && home.contains("결정 대기 별도"));
    press(&mut ui, Enter);
    for diff in [false, true] {
        if diff {
            press(&mut ui, Char('d'));
        }
        let mut finished = false;
        for _ in 0..16 {
            let page = screen(&ui, 48, 14);
            assert!(
                page.lines()
                    .any(|l| l.contains("C0045") && l.contains("되돌리기 어려움"))
            );
            if page.contains("시연 승인") {
                if diff {
                    assert!(page.contains("UPDATE events"));
                } else {
                    assert!(page.contains("복구 방법") && page.contains("승인 후"));
                }
                finished = true;
                break;
            }
            press(&mut ui, KeyCode::PageDown);
        }
        assert!(finished);
    }
    press(&mut ui, KeyCode::Right);
    let next = screen(&ui, 48, 14);
    assert!(
        next.lines()
            .any(|l| l.contains("시간대") && l.contains("검사 3회 실패"))
    );
    assert!(!next.contains("C0045"));
}

#[test]
fn approval_requires_the_displayed_end_of_the_current_review() {
    let mut ui = Maedeup::demo();
    press(&mut ui, Enter);
    let small = screen(&ui, 48, 14);
    assert!(small.contains("DB 마이그레이션 병합 허락"));
    assert!(small.contains("대기 2장"));
    assert!(small.contains("램 예시 GiB C1 2.5 C2 2.3 X1 2.1 G1 1.9 G2 1.6"));
    press(&mut ui, Enter);
    press(&mut ui, Enter);
    assert_eq!(
        ui.page(),
        Page::Review,
        "a second key without a frame cannot approve"
    );
    let first = screen(&ui, 48, 14);
    assert!(first.contains("더 보기"));
    assert!(!first.contains("시연 승인"));
    press(&mut ui, Enter);
    assert_eq!(ui.page(), Page::Review);
    let mut seen = first;
    for _ in 0..8 {
        press(&mut ui, KeyCode::PageDown);
        seen += &screen(&ui, 48, 14);
        if seen.contains("시연 승인") {
            break;
        }
    }
    assert!(seen.contains("복구 방법") && seen.contains("시연 승인"));
    press(&mut ui, Char('d'));
    press(&mut ui, Enter);
    assert_eq!(ui.page(), Page::Review);
    assert!(screen(&ui, 100, 30).contains("ALTER TABLE"));
    draw(&ui, 40, 12);
    press(&mut ui, Enter);
    assert_eq!(ui.page(), Page::Review);
    assert!(screen(&ui, 48, 14).contains("더 보기"));
    draw(&ui, 100, 30);
    press(&mut ui, KeyCode::Right);
    press(&mut ui, Enter);
    assert_eq!(ui.page(), Page::Review);
    press(&mut ui, KeyCode::Left);
    draw(&ui, 100, 30);
    press(&mut ui, Enter);
    assert_eq!(ui.mood(), Mood::Merged);
}

#[test]
fn a_hold_is_visible_and_reversible_and_does_not_release_blocked_work() {
    let mut ui = Maedeup::demo();
    for code in [Enter, Char('t'), Enter, Char('x')] {
        press(&mut ui, code);
    }
    let held = screen(&ui, 100, 30);
    assert!(held.contains("보류") && held.contains("막힌 카드 2장"));
    press(&mut ui, Enter);
    assert!(screen(&ui, 100, 30).contains("보류 해제"));
    press(&mut ui, Enter);
    assert_eq!(ui.page(), Page::Review);
    press(&mut ui, Char('x'));
    assert_eq!(ui.page(), Page::Home);
    press(&mut ui, Enter);
    draw(&ui, 100, 30);
    press(&mut ui, Enter);
    assert_eq!(ui.mood(), Mood::Merged);
}

#[test]
fn preferences_change_the_rendered_home_without_losing_decisions() {
    let mut ui = Maedeup::demo();
    press(&mut ui, Enter);
    let full = screen(&ui, 100, 30);
    assert!(full.contains("G7") && full.contains("7") && full.contains("막힌 카드"));
    for code in [Char('o'), Char('2'), Esc] {
        press(&mut ui, code);
    }
    let focus = screen(&ui, 100, 30);
    assert!(!focus.contains("알림 스케줄러"));
    assert!(
        !focus.contains("G7")
            && !focus.contains("GiB")
            && !focus.contains("누리  결정")
            && focus.contains("현황")
    );
    assert!(focus.contains("막힌 카드 2장"));
    assert_eq!(ui.preferences().density, Density::Compact);
    for code in [Char('o'), Char('3'), Char('o')] {
        press(&mut ui, code);
    }
    assert_eq!(ui.preferences().density, Density::Roomy);
    for code in [Char('o'), Char('1'), Char('o')] {
        press(&mut ui, code);
    }
    assert_eq!(screen(&ui, 100, 30), full);
    assert!(!ui.preferences().timeline && !ui.preferences().legend);
    assert!(!full.contains("계획 수락") && !full.contains("C Claude"));
    for code in [Char('o'), Char('4'), Esc] {
        press(&mut ui, code);
    }
    press(&mut ui, Char('h'));
    let all = ui.preferences();
    let full = screen(&ui, 100, 30);
    assert!(all.timeline && all.legend);
    for (name, flag) in [
        ("5/7", 0),
        ("계획 수락", 1),
        ("에이전트 메모리", 2),
        ("결정 대기 18분", 3),
        ("C Claude", 4),
        ("막힌 카드 2장", 5),
    ] {
        let mut p = all;
        match flag {
            0 => p.goals = false,
            1 => p.timeline = false,
            2 => p.memory = false,
            3 => p.blockers = false,
            4 => p.legend = false,
            _ => p.expanded = false,
        }
        ui.set_preferences(p);
        assert!(full.contains(name), "{name}");
        let current = screen(&ui, 100, 30);
        assert!(!current.contains(name), "{name}");
        if flag == 5 {
            assert!(current.contains("되돌리기 어려움"));
        }
    }
}

#[test]
fn snapshots_keep_counts_and_progress_visible_and_local_samples_separate() {
    let engine = MockEngine::load("home_running").unwrap();
    let mut ui = Maedeup::from_snapshot(Some(engine.state()));
    press(&mut ui, Enter);
    let home = screen(&ui, 100, 30);
    assert!(home.contains("실행 4 · 열린 카드 10"));
    assert!(home.contains("1/12") && home.contains("182.0 GiB"));
    assert!(!home.contains("C1 2.5"));
    ui.set_local_memory(vec![AgentMemory {
        label: "Worker".into(),
        bytes: Some(32 * 1024 * 1024),
    }]);
    let local = screen(&ui, 100, 30);
    assert!(local.contains("실측") && local.contains("Worker 32.0 MiB"));
    press(&mut ui, Char('t'));
    let drill = screen(&ui, 100, 30);
    assert!(
        drill.contains("컴퓨터별") && drill.contains("이 컴퓨터") && drill.contains("32.0 MiB")
    );
    ui.set_local_memory(vec![AgentMemory {
        label: "Worker".into(),
        bytes: None,
    }]);
    assert!(!screen(&ui, 100, 30).contains("32.0 MiB"));
    ui.refresh(None);
    press(&mut ui, Esc);
    let offline = screen(&ui, 80, 24);
    assert!(offline.contains("연결") && !offline.contains("병합 0"));
}

#[test]
fn queue_pause_keeps_running_cards_visible_until_a_full_stop() {
    use orch_tui::link::ExitChoice;

    let mut link = EngineLink::new(MockEngine::load("exit_foreground_busy").unwrap());
    link.connect().unwrap();
    let mut ui = Maedeup::from_snapshot(link.snapshot());
    ui.set_preferences(Preferences {
        timeline: true,
        ..ui.preferences()
    });
    press(&mut ui, Enter);

    link.exit_choice("pause".into(), ExitChoice::Pause).unwrap();
    link.poll().unwrap();
    ui.refresh(link.snapshot());
    let paused = screen(&ui, 128, 36);
    assert!(paused.contains("엔진 일시정지") && paused.contains("실행 2"));
    assert!(!paused.contains("전체 멈춤"));
    assert!(paused.contains("병목 1건") && paused.contains("일시정지 해제"));
    for id in ["C00013", "C00015"] {
        let row = paused.lines().find(|line| line.contains(id)).unwrap();
        assert!(row.contains("실행 중") && row.contains('◐'), "{row}");
    }

    let stopped = MockEngine::load("confirm_modal_human_only").unwrap();
    ui.refresh(Some(stopped.state()));
    let home = screen(&ui, 128, 36);
    assert!(home.contains("전체 멈춤") && home.contains("전체 정지 해제"));
}

#[test]
fn a_demo_goal_is_local_and_typed_shortcuts_are_literal() {
    let mut ui = Maedeup::demo();
    press(&mut ui, Enter);
    press(&mut ui, Char('/'));
    for c in "주간 요약 q!r".chars() {
        press(&mut ui, Char(c));
    }
    press(&mut ui, Enter);
    assert!(screen(&ui, 100, 30).contains("주간 요약 q!r"));
    press(&mut ui, Char('r'));
    press(&mut ui, Enter);
    assert!(!screen(&ui, 100, 30).contains("주간 요약"));
}

#[test]
fn a_live_update_preserves_the_same_decision_but_closes_a_replaced_version() {
    let mock = MockEngine::load("home_running").unwrap();
    let mut snap = mock.state().clone();
    let mut ui = Maedeup::from_snapshot(Some(&snap));
    for k in [Enter, KeyCode::Down, Enter] {
        press(&mut ui, k);
    }
    let before = screen(&ui, 100, 30);
    assert!(before.contains("로그인 화면") && before.contains("실패 3회"));
    snap.seq += 1;
    snap.todo.decide_now.reverse();
    ui.refresh(Some(&snap));
    assert_eq!(ui.page(), Page::Review);
    assert_eq!(screen(&ui, 100, 30), before);
    for d in &mut snap.todo.decide_now {
        d.version += 1;
    }
    ui.refresh(Some(&snap));
    assert_eq!(ui.page(), Page::Home);
    assert!(!screen(&ui, 100, 30).contains("시연 승인"));
}

#[test]
fn review_of_a_real_one_way_flag_shows_recovery_and_never_simulates_approval() {
    let mut link = EngineLink::new(MockEngine::load("s4_one_way_review").unwrap());
    link.connect().unwrap();
    let mut ui = Maedeup::from_snapshot(link.snapshot());
    link.client_mut().advance(15.).unwrap();
    link.poll().unwrap();
    ui.refresh(link.snapshot());
    press(&mut ui, Enter);
    press(&mut ui, Enter);
    let doc = screen(&ui, 100, 30);
    assert!(doc.contains("복구 확인") && doc.contains("변경 경로") && doc.contains("위험"));
    for k in [Char('d'), Char('x'), Enter] {
        press(&mut ui, k);
    }
    assert_eq!(screen(&ui, 100, 30), doc);
    assert!(link.client_mut().requests().is_empty());
}

#[test]
fn stopped_demo_instructions_match_the_actual_enter_action() {
    let mut ui = Maedeup::demo();
    press(&mut ui, Char('!'));
    let home = screen(&ui, 100, 30);
    assert!(home.contains("Enter 재개") && !home.contains("Enter 검토"));
    press(&mut ui, Char('t'));
    let resources = screen(&ui, 100, 30);
    assert!(resources.contains("정지 중") && !resources.contains("Enter로 C0045 검토"));
    assert!(resources.contains("메모리 예시"));
}

#[test]
fn more_height_never_hides_a_previously_visible_card() {
    let mut ui = Maedeup::demo();
    press(&mut ui, Enter);
    let prefs = Preferences::default();
    let count = |text: &str| {
        [
            "C0043", "C0052", "C0040", "C0042", "C0044", "C0046", "C0041",
        ]
        .into_iter()
        .filter(|id| text.contains(id))
        .count()
    };
    for w in [48, 80, 100] {
        for density in [Density::Compact, Density::Auto, Density::Roomy] {
            for full in [false, true] {
                ui.set_preferences(Preferences {
                    density,
                    timeline: full,
                    legend: full,
                    ..prefs
                });
                let mut previous = 0;
                for h in 14..=35 {
                    let home = screen(&ui, w, h);
                    let visible = count(&home);
                    assert!(
                        visible >= previous && visible >= 3,
                        "{w}×{h} {density:?} {full}"
                    );
                    if visible < 7 {
                        assert!(home.contains("PgDn"), "{w}×{h}");
                    }
                    previous = visible;
                }
            }
        }
    }
    ui.set_preferences(prefs);
    for (height, want) in [(24, 6), (26, 7), (27, 7)] {
        assert_eq!(count(&screen(&ui, 80, height)), want);
    }
}

#[test]
fn small_home_exposes_card_paging_and_explains_folded_settings() {
    let mut ui = Maedeup::demo();
    press(&mut ui, Enter);
    let first = screen(&ui, 48, 14);
    assert!(first.contains("1–3 / 7") && first.contains("PgDn") && first.contains("엔진 정상"));
    press(&mut ui, KeyCode::PageDown);
    let middle = screen(&ui, 48, 14);
    assert!(middle.contains("4–6 / 7") && middle.contains("PgUp/Dn"));
    press(&mut ui, KeyCode::PageDown);
    let end = screen(&ui, 48, 14);
    assert!(end.contains("5–7 / 7") && end.contains("PgUp") && end.contains("C0041"));
    press(&mut ui, Char('o'));
    press(&mut ui, Char('4'));
    assert!(screen(&ui, 48, 14).matches("켬·접힘").count() >= 4);
    assert!(!screen(&ui, 100, 30).contains("켬·접힘"));
    press(&mut ui, Esc);
    let mid = screen(&ui, 80, 24);
    assert!(mid.contains("진행 단계") && mid.contains("검사  4/7"));
    assert!(!mid.contains("계 수 구 검 증 판 병"));
    press(&mut ui, Char('h'));
    let full = screen(&ui, 100, 30);
    assert!(full.contains("계획 수락 구현 검사") && full.contains("최댓값 기준"));
    assert_eq!(full.matches("재시도 2/3").count(), 1);
}

#[test]
fn snapshot_origin_and_card_group_are_explicit_in_the_terminal() {
    let engine = MockEngine::load("home_stopped").unwrap();
    let mut ui = Maedeup::scenario(Some(engine.state()));
    press(&mut ui, Enter);
    let home = screen(&ui, 80, 24);
    assert!(home.contains("모의") && home.contains("병목 1건"));
    let mini = screen(&ui, 48, 14);
    assert!(mini.contains("모의 · 읽기 전용"));
    assert!(mini.contains("정지 해제 검토") && mini.contains("PgDn"));
    press(&mut ui, Char('t'));
    assert!(screen(&ui, 48, 14).contains("모의 · 읽기 전용"));
    let details = screen(&ui, 80, 24);
    assert_eq!(details.matches("C00024").count(), 1);
    ui.refresh(None);
    assert!(!screen(&ui, 80, 24).contains("C00024"));
}

#[test]
fn offline_state_inside_a_snapshot_also_invalidates_the_review() {
    let mut snapshot = MockEngine::load("home_running").unwrap().state().clone();
    let mut ui = Maedeup::from_snapshot(Some(&snapshot));
    press(&mut ui, Enter);
    press(&mut ui, Enter);
    assert_eq!(ui.page(), Page::Review);
    snapshot.engine.state = orch_contract::EngineState::Offline;
    ui.refresh(Some(&snapshot));
    let page = screen(&ui, 80, 24);
    assert_eq!(ui.page(), Page::Home);
    assert!(page.contains("연결 대기") && !page.contains("C00014"));
    press(&mut ui, Enter);
    assert_eq!(ui.page(), Page::Home);
}

/// The keys work while the Korean input mode is on, and typed text stays as it is.
#[test]
fn the_pages_answer_to_the_korean_layout() {
    let mut ui = Maedeup::demo();
    press(&mut ui, Enter);
    for (key, page) in [
        ('ㅅ', Page::Bottlenecks),
        ('ㅅ', Page::Home),
        ('ㅐ', Page::Settings),
        ('ㅐ', Page::Home),
        ('ㅂ', Page::Exit),
    ] {
        press(&mut ui, Char(key));
        assert_eq!(ui.page(), page, "{key}");
    }
    press(&mut ui, Esc);
    press(&mut ui, Char('/'));
    assert_eq!(ui.page(), Page::NewGoal);
    for key in ['ㅂ', 'ㅅ'] {
        press(&mut ui, Char(key));
    }
    press(&mut ui, Enter);
    assert!(screen(&ui, 100, 30).contains("ㅂㅅ"));
}
