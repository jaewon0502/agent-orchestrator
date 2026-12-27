//! Exercise the screen's resync decisions with contract data and no manager.
use orch_contract::{
    ApprovalMode, CONTRACT_VERSION, CommanderState, CommanderView, Counters, EngineHealth,
    EngineState, JudgeDiversity, LeaseState, Locale, Modes, OrchestrationView, RunMode, Snapshot,
    TodoBoard, UxEvent, UxEventBody, VerifyShare,
};
use orch_tui::state::{ResyncReason, ScreenState, Update};

fn snapshot(run: &str, seq: i64) -> Snapshot {
    Snapshot {
        contract_version: CONTRACT_VERSION.into(),
        run_id: run.into(),
        seq,
        at: 50.0,
        modes: Modes {
            run_mode: RunMode::Foreground,
            judge_diversity: JudgeDiversity::CrossVendor,
            approval_default: ApprovalMode::ReviewImportant,
            locale: Locale::Ko,
            onboarding_tier: 1,
            human_reserve_pct: 10,
        },
        engine: EngineHealth {
            state: EngineState::Running,
            run_id: run.into(),
            started_at: Some(10.0),
            heartbeat_age_s: Some(0.0),
            lease: LeaseState::Held,
            stops: vec![],
            paused_reason: None,
        },
        orchestration: OrchestrationView {
            engine_version: "test".into(),
            run_mode: RunMode::Foreground,
            commander: CommanderView {
                state: CommanderState::NotYet,
                generation: None,
                route: None,
                model: None,
                context_pct: None,
                last_turn_at: None,
                actions_pending: 0,
            },
            roles: vec![],
            workers_by_model: vec![],
            verify_share: VerifyShare {
                target: 0.3,
                actual: None,
            },
            effective_width: None,
        },
        counters: Counters {
            merged_today: 0,
            running: 0,
            judging: 0,
            merge_queue: 0,
            held: 0,
            waiting_human: 0,
        },
        limits: vec![],
        places: vec![],
        goals: vec![],
        cards: vec![],
        todo: TodoBoard {
            decide_now: vec![],
            fyi: vec![],
        },
        phase0: vec![],
        recovery: None,
        banners: vec![],
        unread_briefings: 0,
    }
}

fn event(run: &str, seq: i64, body: UxEventBody) -> UxEvent {
    UxEvent {
        run_id: run.into(),
        seq,
        at: 55.0,
        body,
    }
}

#[test]
fn mode_changes_update_the_contract_locale_and_resume_cursor() {
    let initial = snapshot("r1", 7);
    let mut modes = initial.modes.clone();
    let mut state = ScreenState::new(initial);
    assert_eq!(state.current().unwrap().modes.locale, Locale::Ko);
    modes.locale = Locale::En;
    let changed = event("r1", 8, UxEventBody::ModesChanged { modes });
    let stream = state.stream_id();
    assert_eq!(state.apply(&stream, &changed), Update::Applied);
    let current = state.current().unwrap();
    assert_eq!(current.modes.locale, Locale::En);
    assert_eq!(
        (current.run_id.as_str(), current.seq, current.at),
        ("r1", 8, 55.0)
    );
}

#[test]
fn invalid_events_request_one_snapshot_and_hide_stale_rows_until_replaced() {
    for rejected in [
        event("r1", 7, UxEventBody::Heartbeat {}),
        event("r1", 9, UxEventBody::Heartbeat {}),
        event("r2", 8, UxEventBody::Heartbeat {}),
        event(
            "r1",
            8,
            UxEventBody::CardRemoved {
                card_id: "C00001".into(),
            },
        ),
        event(
            "r1",
            8,
            UxEventBody::ResyncRequired {
                reason: "expired".into(),
            },
        ),
    ] {
        let mut state = ScreenState::new(snapshot("r1", 7));
        let stream = state.stream_id();
        assert!(matches!(
            state.apply(&stream, &rejected),
            Update::RequestSnapshot(_)
        ));
        assert!(state.current().is_none());
        let delayed = event("r1", 8, UxEventBody::Heartbeat {});
        assert_eq!(state.apply(&stream, &delayed), Update::Ignored);
        assert!(state.current().is_none());

        state = ScreenState::new(snapshot("r2", 0));
        let fresh = state.stream_id();
        assert_eq!(
            state.apply(&fresh, &event("r2", 1, UxEventBody::Heartbeat {})),
            Update::Applied
        );
        assert_eq!(state.current().unwrap().seq, 1);
    }
}

#[test]
fn delayed_events_from_a_replaced_subscription_cannot_advance_the_new_cursor() {
    let old = ScreenState::new(snapshot("r1", 7)).stream_id();
    let mut state = ScreenState::new(snapshot("r1", 12));
    let fresh = state.stream_id();
    let queued = event("r1", 13, UxEventBody::Heartbeat {});
    assert_eq!(state.apply(&old, &queued), Update::Ignored);
    assert_eq!(state.current().unwrap().seq, 12);
    assert_eq!(state.apply(&fresh, &queued), Update::Applied);
    assert_eq!(state.apply(&old, &queued), Update::Ignored);
    assert_eq!(state.current().unwrap().seq, 13);
}

#[test]
fn resync_keeps_sequence_diagnostics_but_no_server_text() {
    let mut state = ScreenState::new(snapshot("r1", 7));
    let stream = state.stream_id();
    assert_eq!(
        state.apply(&stream, &event("r1", 10, UxEventBody::Heartbeat {})),
        Update::RequestSnapshot(ResyncReason::Sequence { have: 7, got: 10 })
    );
    let mut state = ScreenState::new(snapshot("r1", 7));
    let stream = state.stream_id();
    let reset = event(
        "r2",
        0,
        UxEventBody::ResyncRequired {
            reason: "server-supplied text".into(),
        },
    );
    assert_eq!(
        state.apply(&stream, &reset),
        Update::RequestSnapshot(ResyncReason::EngineRequested)
    );
}
