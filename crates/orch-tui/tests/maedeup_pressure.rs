//! Admission and worker readings across real Ratatui cell widths.
use orch_contract::{ActivityVerb, CardState, MessageKey, Snapshot, TodoKind};
use orch_mock::MockEngine;
use orch_tui::maedeup::{Maedeup, metrics::AgentMemory};
use ratatui::{
    buffer::Buffer,
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers},
    layout::Rect,
    text::Span,
    widgets::Widget,
};

fn press(ui: &mut Maedeup, key: KeyCode) {
    assert!(!ui.key(KeyEvent::new(key, KeyModifiers::NONE)));
}

fn home(s: &Snapshot) -> Maedeup {
    let mut ui = Maedeup::from_snapshot(Some(s));
    press(&mut ui, KeyCode::Enter);
    ui
}

fn screen(ui: &Maedeup, width: u16, height: u16) -> String {
    let area = Rect::new(0, 0, width, height);
    let mut buffer = Buffer::empty(area);
    ui.render(area, &mut buffer);
    let mut output = String::new();
    for y in 0..height {
        let mut x = 0;
        while x < width {
            let glyph = buffer[(x, y)].symbol();
            output.push_str(glyph);
            x += Span::raw(glyph).width().max(1) as u16;
        }
        output.push('\n');
    }
    output
}

fn sample(label: &str, mib: Option<u64>) -> AgentMemory {
    AgentMemory {
        label: label.to_owned(),
        bytes: mib.map(|v| v << 20),
    }
}

#[test]
fn the_largest_worker_survives_clipping_and_the_panel_retains_every_reading() {
    let mock = MockEngine::load("home_running").unwrap();
    let mut ui = home(mock.state());
    ui.set_local_memory(vec![
        sample("C·C00012", Some(32)),
        sample("X·C00015", None),
        sample("G·C00022", Some(64)),
        sample("X·C00016", Some(1536)),
    ]);
    let narrow = screen(&ui, 48, 14);
    assert!(
        narrow.contains("X·C00016 1.50 GiB") && narrow.contains("+3 t"),
        "{narrow}"
    );
    let wide = screen(&ui, 100, 30);
    assert!(wide.contains("실측 3/4") && wide.contains("X·C00015 —"));
    assert!(wide.contains("병목 3건"));
    press(&mut ui, KeyCode::Char('t'));
    let details = screen(&ui, 100, 30);
    for reading in [
        "C·C00012   32.0 MiB",
        "X·C00015   측정 불가",
        "G·C00022   64.0 MiB",
        "X·C00016   1.50 GiB",
        "여유 182.0 GiB",
    ] {
        assert!(
            details.contains(reading),
            "{reading} not found in {details}"
        );
    }
    press(&mut ui, KeyCode::Esc);
    ui.set_local_memory(vec![sample("X·C00016", None)]);
    let next = screen(&ui, 48, 14);
    assert!(next.contains("측정 불가") && !next.contains("실측") && !next.contains("1.50 GiB"));
}

#[test]
fn a_place_blocks_once_then_disappears_without_hiding_independent_decisions() {
    let mut s = MockEngine::load("home_running").unwrap().state().clone();
    let mut reason = s.todo.decide_now[0].title.clone();
    reason.key = MessageKey::PlaceBlockedMemory;
    let mut second = s.places[0].clone();
    second.place = "build".into();
    second.free_gib = Some(32. / 1024.);
    second.pressure = Some("critical".into());
    second.blocked_reason = Some(reason);
    s.places.extend([second.clone(), second]);
    let mut ui = home(&s);
    let compact = screen(&ui, 48, 14);
    assert!(
        compact.contains("병목 4건") && compact.contains("build · 메모리 부족"),
        "{compact}"
    );
    press(&mut ui, KeyCode::Char('t'));
    let t = screen(&ui, 100, 30);
    assert_eq!(t.matches("메모리 부족").count(), 1);
    assert_eq!(t.matches("32.0 MiB · 위험").count(), 1);
    assert!(t.contains("C00019") && t.contains("여유 182.0 GiB"));
    s.places.truncate(2);
    s.places[1].blocked_reason = None;
    ui.refresh(Some(&s));
    let clear = screen(&ui, 100, 30);
    assert!(clear.contains("병목 3건") && !clear.contains("메모리 부족"));
    assert!(
        clear.contains("32.0 MiB · 위험"),
        "Pressure is not an admission denial"
    );
}

#[test]
fn stale_capacity_is_not_shown_and_queue_counts_are_not_extra_blockers() {
    let mut s = MockEngine::load("home_running").unwrap().state().clone();
    let mut reason = s.todo.decide_now[0].title.clone();
    reason.key = MessageKey::PlaceBlockedStaleSample;
    s.places[0].blocked_reason = Some(reason);
    s.counters.judging = 2;
    s.counters.merge_queue = 5;
    let mut ui = home(&s);
    let summary = screen(&ui, 80, 24);
    assert!(summary.contains("측정 만료") && !summary.contains("182.0 GiB"));
    press(&mut ui, KeyCode::Char('t'));
    let details = screen(&ui, 100, 30);
    assert!(details.contains("병목 4건") && details.contains("판정 중 2장 · 병합 대기열 5장"));
    s.places[0].blocked_reason.as_mut().unwrap().key = MessageKey::PlaceBlockedMergeQueue;
    ui.refresh(Some(&s));
    let backed_up = screen(&ui, 100, 30);
    assert!(backed_up.contains("병합 대기열 확인 필요") && backed_up.contains("여유 182.0 GiB"));
}

#[test]
fn only_an_active_limit_wait_is_a_bottleneck() {
    let mut s = MockEngine::load("home_running").unwrap().state().clone();
    let i = s.cards.iter().position(|c| c.card_id == "C00012").unwrap();
    s.cards[i].activity.as_mut().unwrap().verb = ActivityVerb::WaitingLimit;
    let mut ui = home(&s);
    press(&mut ui, KeyCode::Char('t'));
    let waiting = screen(&ui, 100, 30);
    assert!(waiting.contains("병목 4건") && waiting.contains("C00012 · 한도 대기"));
    s.cards[i].state = CardState::Checking;
    ui.refresh(Some(&s));
    let checking = screen(&ui, 100, 30);
    assert!(checking.contains("병목 3건") && !checking.contains("한도 대기"));
}

#[test]
fn a_second_decision_can_explain_the_same_card_status() {
    let mut s = MockEngine::load("home_stopped").unwrap().state().clone();
    let mut extra = s.todo.decide_now[0].clone();
    extra.kind = TodoKind::OneWayReview;
    extra.item_id = "one_way_review:C00024".into();
    s.todo.decide_now.insert(0, extra);
    let mut ui = home(&s);
    press(&mut ui, KeyCode::Char('t'));
    let panel = screen(&ui, 100, 30);
    assert_eq!(panel.matches("C00024").count(), 1);
    assert!(panel.contains("결정 1번") && panel.contains("결정 2번"));
    assert!(!panel.contains("결정 2번 · 정지"));
}

#[cfg(unix)]
#[test]
fn a_worker_exit_clears_the_previous_attempt_and_a_hold_is_one_blocker() {
    use orch_client::local::{Card, Denial, Status, Worker};
    let mut status = Status {
        installation: (1, 2),
        paused: false,
        stopped: false,
        stopped_vendors: 0,
        stopped_offerings: 0,
        last_denial: None,
        cards: vec![Card {
            id: "C00001".into(),
            goal: "G1".into(),
            repo: "R1".into(),
            title: "Test".into(),
            kind: "plan".into(),
            state: CardState::Running,
            worker: Some(Worker {
                attempt: "A1".into(),
                seconds: 5,
                bytes: Some(17 << 20),
            }),
            hold: None,
            blocked: None,
        }],
    };
    let mut ui = Maedeup::from_snapshot(None);
    press(&mut ui, KeyCode::Enter);
    ui.refresh_local(&status);
    for (w, h) in [(48, 14), (80, 24), (100, 30)] {
        let page = screen(&ui, w, h);
        assert!(page.contains("X·C00001·A1 17.0 MiB") && page.contains("실행 1"));
        assert!(!page.contains("예시"));
    }
    status.cards[0].worker.as_mut().unwrap().bytes = None;
    ui.refresh_local(&status);
    let stale = screen(&ui, 80, 24);
    assert!(!stale.contains("실행 1") && !stale.contains("17.0") && stale.contains("연결 미확인"));
    status.cards[0].state = CardState::Held;
    status.cards[0].worker = None;
    status.cards[0].hold = Some(orch_contract::HoldKind::Blocked);
    status.cards[0].blocked = Some("missing_env".into());
    ui.refresh_local(&status);
    let held = screen(&ui, 48, 14);
    assert!(
        held.contains("병목 1건")
            && held.contains("C00001 · 실행 환경 부족")
            && !held.contains("A1")
    );
    status.cards[0].state = CardState::Ready;
    status.last_denial = Some(Denial {
        seconds: 30,
        reasons: vec!["insufficient memory headroom".into()],
    });
    ui.refresh_local(&status);
    let denied = screen(&ui, 48, 14);
    assert!(denied.contains("30초 전 보류 · 메모리 여유 부족") && denied.contains("병목 1건"));
    status.last_denial = None;
    status.stopped_vendors = 1;
    status.stopped_offerings = 2;
    ui.refresh_local(&status);
    press(&mut ui, KeyCode::Char('t'));
    let limits = screen(&ui, 80, 24);
    assert!(limits.contains("제공사 1곳 정지") && limits.contains("실행 경로 2개 정지"));
    status.stopped_offerings = 0;
    status.stopped_vendors = 0;
    ui.refresh_local(&status);
    assert!(screen(&ui, 80, 24).contains("병목 0건"));
    press(&mut ui, KeyCode::Esc);
    status.cards[0].state = CardState::Running;
    status.cards[0].worker = Some(Worker {
        attempt: "A2".into(),
        seconds: 5,
        bytes: Some(26 << 20),
    });
    ui.refresh_local(&status);
    let restart = screen(&ui, 48, 14);
    assert!(restart.contains("X·C00001·A2 26.0 MiB") && !restart.contains("A1"));
    ui.refresh(None);
    assert!(!screen(&ui, 80, 24).contains("26.0 MiB"));
}
