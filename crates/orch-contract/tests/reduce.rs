//! The pure reducer (DESIGN.md §27.6): each event's effect on the snapshot, and the events it
//! refuses so that the caller resyncs instead of drawing a state the engine never had.

mod common;

use common::samples;
use orch_contract::*;

/// The sample snapshot: run "s", seq 1, one goal / card / phase-0 session / limit / banner, all
/// with id "s"; the goal and the session are in `intake`. Its to-do board has two distinct items.
fn base() -> Snapshot {
    let mut s = samples::snapshot();
    let item = |id: &str, urgency| TodoItem {
        item_id: id.into(),
        urgency,
        ..samples::todo_item()
    };
    s.todo = TodoBoard {
        decide_now: vec![item("a", Urgency::DecideNow)],
        fyi: vec![item("b", Urgency::Fyi)],
    };
    s.goals[0].phase = GoalPhase::Intake;
    s.phase0[0].phase = GoalPhase::Intake;
    s
}

fn ev(seq: i64, body: UxEventBody) -> UxEvent {
    UxEvent {
        run_id: "s".into(),
        seq,
        at: 100.0 + seq as f64,
        body,
    }
}

fn next(s: &Snapshot, body: UxEventBody) -> Result<Snapshot, ReduceError> {
    reduce(s, &ev(s.seq + 1, body))
}

fn ok(s: &Snapshot, body: UxEventBody) -> Snapshot {
    next(s, body).expect("applies")
}

/// `after` equals `before` except for seq and at.
fn only_seq_moved(before: &Snapshot, after: &Snapshot) {
    assert_eq!(after.seq, before.seq + 1);
    assert_eq!(after.at, 100.0 + after.seq as f64);
    let mut same = after.clone();
    same.seq = before.seq;
    same.at = before.at;
    assert_eq!(&same, before);
}

#[test]
fn every_event_kind_applies_to_the_sample_snapshot_except_resync() {
    let s = samples::snapshot();
    for body in samples::ux_event_body_all() {
        let r = next(&s, body.clone());
        match body {
            UxEventBody::ResyncRequired { .. } => {
                assert!(matches!(r, Err(ReduceError::Resync { .. })));
            }
            // The sample goal's phase is the event's prev (both are the first phase).
            _ => {
                let after = r.unwrap_or_else(|e| panic!("{body:?}: {e}"));
                assert_eq!(after.seq, 2);
                serde_json::to_string(&after).expect("still encodes");
            }
        }
    }
}

#[test]
fn refuses_another_run_a_repeat_and_a_gap() {
    let s = base();
    let mut other = ev(2, UxEventBody::Heartbeat {});
    other.run_id = "t".into();
    assert_eq!(
        reduce(&s, &other),
        Err(ReduceError::OtherRun {
            snapshot: "s".into(),
            event: "t".into()
        })
    );
    for seq in [0, 1, 3, 10] {
        assert_eq!(
            reduce(&s, &ev(seq, UxEventBody::Heartbeat {})),
            Err(ReduceError::Seq { have: 1, got: seq })
        );
    }
    let mut last = s.clone();
    last.seq = i64::MAX;
    assert!(matches!(
        reduce(&last, &ev(i64::MIN, UxEventBody::Heartbeat {})),
        Err(ReduceError::Seq { .. })
    ));
}

#[test]
fn resync_required_is_an_error_whatever_its_seq_or_run() {
    let mut e = ev(
        7,
        UxEventBody::ResyncRequired {
            reason: "buffer".into(),
        },
    );
    e.run_id = "t".into();
    assert_eq!(
        reduce(&base(), &e),
        Err(ReduceError::Resync {
            reason: "buffer".into()
        })
    );
}

#[test]
fn signals_move_only_seq_and_at() {
    let s = base();
    let goal_id = || "s".to_owned();
    let signals = vec![
        UxEventBody::Heartbeat {},
        UxEventBody::Receipt {
            receipt_id: "F12".into(),
            goal_id: goal_id(),
            state: "received".into(),
            affected_cards: vec![],
            message: samples::message_ref(),
        },
        UxEventBody::Merged {
            merge_id: "m".into(),
            card_id: "s".into(),
            goal_id: goal_id(),
            repo_id: "r".into(),
            short_sha: "abc1234".into(),
        },
        UxEventBody::Undo {
            goal_id: goal_id(),
            merge_id: "m".into(),
            state: "queued".into(),
        },
        UxEventBody::LessonSuggested {
            lesson_id: "L1".into(),
        },
        UxEventBody::PremiseReviewStarted {
            card_id: "s".into(),
            attempt_id: "s".into(),
        },
    ];
    for body in signals {
        only_seq_moved(&s, &ok(&s, body));
    }
}

#[test]
fn limit_upsert_replaces_the_same_account_and_window_and_adds_others() {
    let s = base();
    let mut row = s.limits[0].clone();
    row.used_pct = Some(99.0);
    let a = ok(&s, UxEventBody::LimitUpsert { limit: row.clone() });
    assert_eq!(a.limits, vec![row.clone()]);

    let mut weekly = row.clone();
    weekly.window = Some("weekly".into());
    let b = ok(
        &a,
        UxEventBody::LimitUpsert {
            limit: weekly.clone(),
        },
    );
    assert_eq!(b.limits, vec![row.clone(), weekly]);

    let mut unobserved = row.clone();
    unobserved.window = None;
    let c = ok(&b, UxEventBody::LimitUpsert { limit: unobserved });
    assert_eq!(c.limits.len(), 3, "no window is its own key");

    let d = ok(&c, UxEventBody::Limits { limits: vec![] });
    assert!(d.limits.is_empty());
}

#[test]
fn places_come_as_the_whole_list() {
    let s = base();
    let mut remote = samples::place_row();
    remote.place = "remote".into();
    let rows = vec![remote, samples::place_row()];
    let a = ok(
        &s,
        UxEventBody::Places {
            places: rows.clone(),
        },
    );
    assert_eq!(a.places, rows);
    let b = ok(&a, UxEventBody::Places { places: vec![] });
    assert_eq!(b.places, []);
}

#[test]
fn goal_phase_checks_prev_and_drops_the_session_after_screen_three() {
    let s = base();
    let phase = |phase, prev| UxEventBody::GoalPhase {
        goal_id: "s".into(),
        phase,
        prev,
    };
    assert_eq!(
        next(&s, phase(GoalPhase::Blueprint, GoalPhase::Questioning)),
        Err(ReduceError::PhaseMismatch {
            goal_id: "s".into(),
            have: GoalPhase::Intake,
            prev: GoalPhase::Questioning
        })
    );
    let q = ok(&s, phase(GoalPhase::Questioning, GoalPhase::Intake));
    assert_eq!(q.goals[0].phase, GoalPhase::Questioning);
    assert_eq!(q.phase0[0].phase, GoalPhase::Questioning);

    let l = ok(&q, phase(GoalPhase::Launching, GoalPhase::Questioning));
    assert_eq!(l.phase0.len(), 1);
    let r = ok(&l, phase(GoalPhase::Running, GoalPhase::Launching));
    assert_eq!(r.goals[0].phase, GoalPhase::Running);
    assert!(r.phase0.is_empty());

    let gone = UxEventBody::GoalPhase {
        goal_id: "x".into(),
        phase: GoalPhase::Running,
        prev: GoalPhase::Intake,
    };
    assert!(matches!(
        next(&s, gone),
        Err(ReduceError::Unknown { what: "goal", .. })
    ));

    let phase0: Vec<_> = GoalPhase::ALL
        .into_iter()
        .filter(|p| is_phase0(*p))
        .collect();
    assert_eq!(
        phase0,
        [
            GoalPhase::Intake,
            GoalPhase::Questioning,
            GoalPhase::Blueprint,
            GoalPhase::Preparing,
            GoalPhase::PrepFailed,
            GoalPhase::Planning,
            GoalPhase::Launching
        ]
    );
}

#[test]
fn goal_upsert_never_changes_a_held_goals_phase() {
    // DESIGN.md §27.6: only `goal_phase` moves a goal, because only it checks `prev` and keeps
    // the phase-0 session in step. A `goal_upsert` that would move it is refused (resync).
    let s = base();
    for phase in [GoalPhase::Blueprint, GoalPhase::Running] {
        let mut goal = s.goals[0].clone();
        goal.phase = phase;
        assert_eq!(
            next(&s, UxEventBody::GoalUpsert { goal }),
            Err(ReduceError::PhaseViaUpsert {
                goal_id: "s".into(),
                have: GoalPhase::Intake,
                got: phase,
            })
        );
    }
    // The same phase replaces the row and leaves the session alone; a goal the snapshot does not
    // have yet arrives in any phase.
    let mut goal = s.goals[0].clone();
    goal.cards_total += 1;
    let a = ok(&s, UxEventBody::GoalUpsert { goal: goal.clone() });
    assert_eq!((&a.goals[0], &a.phase0), (&goal, &s.phase0));
    let mut new = goal.clone();
    new.goal_id = "g2".into();
    new.phase = GoalPhase::Running;
    let b = ok(&a, UxEventBody::GoalUpsert { goal: new.clone() });
    assert_eq!(b.goals, vec![goal, new]);
    // The move itself comes as goal_phase, then the row may follow in its new phase.
    let r = ok(
        &b,
        UxEventBody::GoalPhase {
            goal_id: "s".into(),
            phase: GoalPhase::Running,
            prev: GoalPhase::Intake,
        },
    );
    let mut moved = r.goals[0].clone();
    moved.cards_merged += 1;
    assert!(r.phase0.is_empty());
    let m = ok(
        &r,
        UxEventBody::GoalUpsert {
            goal: moved.clone(),
        },
    );
    assert_eq!(m.goals[0], moved);
}

#[test]
fn goals_cards_banners_and_sessions_upsert_by_id() {
    let s = base();
    let mut goal = s.goals[0].clone();
    goal.cards_merged = 9;
    let mut other_goal = goal.clone();
    other_goal.goal_id = "g2".into();
    let a = ok(&s, UxEventBody::GoalUpsert { goal: goal.clone() });
    let a = ok(
        &a,
        UxEventBody::GoalUpsert {
            goal: other_goal.clone(),
        },
    );
    assert_eq!(a.goals, vec![goal, other_goal]);

    let mut card = s.cards[0].clone();
    card.card_id = "C00002".into();
    let b = ok(&a, UxEventBody::CardUpsert { card: card.clone() });
    assert_eq!(b.cards.len(), 2);
    let b = ok(
        &b,
        UxEventBody::CardRemoved {
            card_id: "s".into(),
        },
    );
    assert_eq!(b.cards, vec![card]);
    assert!(matches!(
        next(
            &b,
            UxEventBody::CardRemoved {
                card_id: "s".into()
            }
        ),
        Err(ReduceError::Unknown { what: "card", .. })
    ));

    let mut banner = s.banners[0].clone();
    banner.kind = "receipt".into();
    let c = ok(
        &b,
        UxEventBody::Banner {
            banner: banner.clone(),
        },
    );
    assert_eq!(c.banners, vec![banner]);

    let mut session = s.phase0[0].clone();
    session.goal_id = "g2".into();
    let d = ok(
        &c,
        UxEventBody::Phase0Update {
            session: session.clone(),
        },
    );
    assert_eq!(d.phase0.len(), 2);
    assert_eq!(d.phase0[1], session);
}

#[test]
fn a_banner_leaves_with_the_first_event_at_or_after_its_expiry() {
    // DESIGN.md §27.3 `Banner`, §27.6: the event's own `at` decides, never a wall clock, and
    // `expires_at == at` has expired (as a confirm challenge has at its `expires_at`, §27.5).
    let mut s = base();
    s.banners.clear();
    let banner = |id: &str, expires_at| Banner {
        banner_id: id.into(),
        kind: "receipt".into(),
        message: samples::message_ref(),
        expires_at,
    };
    let ids = |s: &Snapshot| {
        s.banners
            .iter()
            .map(|b| b.banner_id.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    };
    // Events come at 100 + seq: a receipt sent at 102 that lasts until 105, and a banner that
    // stays until the engine sends it again.
    let a = ok(
        &s,
        UxEventBody::Banner {
            banner: banner("r", Some(105.0)),
        },
    );
    let a = ok(
        &a,
        UxEventBody::Banner {
            banner: banner("live", None),
        },
    );
    let b = ok(&a, UxEventBody::Heartbeat {});
    assert_eq!((b.at, ids(&b).as_str()), (104.0, "r live"), "before");
    let c = ok(&b, UxEventBody::Heartbeat {});
    assert_eq!((c.at, ids(&c).as_str()), (105.0, "live"), "at its expiry");

    // Any event drops every banner that has expired, however long ago.
    let mut old = a.clone();
    old.banners.push(banner("old", Some(1.0)));
    assert_eq!(ids(&ok(&old, UxEventBody::Heartbeat {})), "r live");

    // The engine removes a banner by sending it again with `expires_at` = now.
    let gone = ok(
        &a,
        UxEventBody::Banner {
            banner: banner("live", Some(104.0)),
        },
    );
    assert_eq!(ids(&gone), "r");
}

#[test]
fn the_shared_banner_rule_is_the_reducers() {
    // The engine builds its snapshot with the same helper, at the `at` of the snapshot's last
    // event, so "snapshot N + events = snapshot N+1" holds for banners too (§27.6).
    let mut s = base();
    s.banners = (0..2_000)
        .map(|i| Banner {
            banner_id: format!("receipt:F{i}"),
            kind: "receipt".into(),
            message: samples::message_ref(),
            expires_at: Some(f64::from(i % 100)),
        })
        .collect();
    s.banners.push(Banner {
        banner_id: "landing:G1".into(),
        kind: "landing".into(),
        message: samples::message_ref(),
        expires_at: None,
    });
    let reduced = ok(&s, UxEventBody::Heartbeat {});
    let mut built = s.clone();
    built.seq = reduced.seq;
    built.at = reduced.at;
    prune_expired_banners(&mut built, reduced.at);
    assert_eq!(reduced.banners.len(), 1, "2,000 expired receipts are gone");
    assert_eq!(built, reduced);

    let mut edge = s.clone();
    prune_expired_banners(&mut edge, 49.0);
    assert_eq!(
        edge.banners.len(),
        1 + 2_000 - 1_000,
        "at 49: expiries 0 to 49 have passed, 50 to 99 not"
    );
}

#[test]
fn activity_goes_to_the_cards_attempt_or_its_arena_peer_only() {
    let mut s = base();
    s.cards[0].attempt_id = Some("A1".into());
    s.cards[0].arena_peer = Some("A2".into());
    s.cards[0].activity = None;
    let mut line = samples::activity_line();
    let act = |attempt: &str, line: &ActivityLine| UxEventBody::Activity {
        card_id: "s".into(),
        attempt_id: attempt.into(),
        line: line.clone(),
    };
    let a = ok(&s, act("A1", &line));
    assert_eq!(a.cards[0].activity.as_ref(), Some(&line));
    line.tool_calls = 42;
    let b = ok(&a, act("A2", &line));
    assert_eq!(b.cards[0].activity.as_ref(), Some(&line));
    assert_eq!(
        next(&b, act("A0", &line)),
        Err(ReduceError::OtherAttempt {
            card_id: "s".into(),
            attempt_id: "A0".into()
        })
    );
    let gone = UxEventBody::Activity {
        card_id: "x".into(),
        attempt_id: "A1".into(),
        line,
    };
    assert!(matches!(
        next(&b, gone),
        Err(ReduceError::Unknown { what: "card", .. })
    ));
}

#[test]
fn todo_items_move_between_lists_with_their_urgency_and_never_go_back_a_version() {
    let s = base();
    let mut a = s.todo.decide_now[0].clone();
    a.version = 2;
    a.urgency = Urgency::Fyi;
    let t = ok(&s, UxEventBody::TodoUpsert { item: a.clone() });
    assert!(t.todo.decide_now.is_empty());
    assert_eq!(
        t.todo
            .fyi
            .iter()
            .map(|i| i.item_id.as_str())
            .collect::<Vec<_>>(),
        ["b", "a"]
    );

    let mut b = t.todo.fyi[0].clone();
    b.version = 5;
    let t = ok(&t, UxEventBody::TodoUpsert { item: b.clone() });
    assert_eq!(t.todo.fyi[0], b, "same urgency: replaced in place");

    let mut old = b.clone();
    old.version = 4;
    assert_eq!(
        next(&t, UxEventBody::TodoUpsert { item: old }),
        Err(ReduceError::StaleItem {
            item_id: "b".into(),
            have: 5,
            got: 4
        })
    );

    let mut new = b.clone();
    new.item_id = "c".into();
    new.urgency = Urgency::DecideNow;
    let t = ok(&t, UxEventBody::TodoUpsert { item: new.clone() });
    assert_eq!(t.todo.decide_now, vec![new]);

    let t = ok(
        &t,
        UxEventBody::TodoRemoved {
            item_id: "a".into(),
        },
    );
    assert_eq!(t.todo.fyi, vec![b]);
    assert!(matches!(
        next(
            &t,
            UxEventBody::TodoRemoved {
                item_id: "a".into()
            }
        ),
        Err(ReduceError::Unknown {
            what: "to-do item",
            ..
        })
    ));
}

#[test]
fn countdown_and_prepare_progress_land_in_the_phase0_session() {
    let mut s = base();
    s.phase0[0].prepare = None;
    s.phase0[0].countdown_deadline = None;
    let a = ok(
        &s,
        UxEventBody::Countdown {
            goal_id: "s".into(),
            purpose: "launch".into(),
            deadline_at: Some(500.0),
        },
    );
    assert_eq!(a.phase0[0].countdown_deadline, Some(500.0));
    let a = ok(
        &a,
        UxEventBody::Countdown {
            goal_id: "s".into(),
            purpose: "launch".into(),
            deadline_at: None,
        },
    );
    assert_eq!(a.phase0[0].countdown_deadline, None, "None = paused");

    let step = |step, status, detail| UxEventBody::PrepareProgress {
        goal_id: "s".into(),
        step,
        status,
        detail,
        suites_left_out: None,
    };
    let b = ok(&a, step(PrepareStep::Canonical, StepStatus::Running, None));
    let b = ok(&b, step(PrepareStep::Canonical, StepStatus::Ok, None));
    let b = ok(
        &b,
        step(
            PrepareStep::Environment,
            StepStatus::Failed,
            Some(samples::message_ref()),
        ),
    );
    let p = b.phase0[0].prepare.as_ref().unwrap();
    assert_eq!(
        p.steps,
        [
            (PrepareStep::Canonical, StepStatus::Ok),
            (PrepareStep::Environment, StepStatus::Failed)
        ]
    );
    assert_eq!(p.failed_detail, Some(samples::message_ref()));
    let c = ok(
        &b,
        step(PrepareStep::Environment, StepStatus::Running, None),
    );
    assert_eq!(
        c.phase0[0].prepare.as_ref().unwrap().failed_detail,
        Some(samples::message_ref()),
        "only a failure sets the detail"
    );
    // A skipped step says why in a field of its own, and leaves the failure alone.
    let d = ok(
        &c,
        step(
            PrepareStep::FolderLand,
            StepStatus::Skipped,
            Some(samples::message_ref()),
        ),
    );
    let p = d.phase0[0].prepare.as_ref().unwrap();
    assert_eq!(p.skipped_detail, Some(samples::message_ref()));
    assert_eq!(c.phase0[0].prepare.as_ref().unwrap().skipped_detail, None);
    let again = ok(&d, step(PrepareStep::FolderLand, StepStatus::Running, None));
    assert_eq!(
        again.phase0[0].prepare.as_ref().unwrap().skipped_detail,
        p.skipped_detail
    );
    // Another skipped step without a reason does not clear it.
    let other = ok(
        &again,
        step(PrepareStep::SeedTree, StepStatus::Skipped, None),
    );
    assert_eq!(
        other.phase0[0].prepare.as_ref().unwrap().skipped_detail,
        p.skipped_detail
    );

    // The full tests that do not run come as a whole list, and stay while none comes.
    let left = |ids: &[&str]| UxEventBody::PrepareProgress {
        goal_id: "s".into(),
        step: PrepareStep::Baseline,
        status: StepStatus::Running,
        detail: None,
        suites_left_out: Some(
            ids.iter()
                .map(|id| SuiteLeftOut {
                    check_id: (*id).into(),
                    ..samples::suite_left_out()
                })
                .collect(),
        ),
    };
    let known = |s: &Snapshot| -> Option<Vec<String>> {
        let suites = s.phase0[0].prepare.as_ref()?.suites_left_out.as_ref()?;
        Some(suites.iter().map(|s| s.check_id.clone()).collect())
    };
    assert_eq!(known(&other), None, "not known, which is not none");
    let two = ok(&other, left(&["a", "b"]));
    assert_eq!(known(&two).unwrap(), ["a", "b"]);
    let kept = ok(
        &two,
        step(PrepareStep::FolderLand, StepStatus::Skipped, None),
    );
    assert_eq!(known(&kept).unwrap(), ["a", "b"]);
    assert_eq!(known(&ok(&kept, left(&["b"]))).unwrap(), ["b"]);
    assert_eq!(known(&ok(&kept, left(&[]))).unwrap(), [""; 0]);

    let gone = UxEventBody::Countdown {
        goal_id: "x".into(),
        purpose: "launch".into(),
        deadline_at: None,
    };
    assert!(matches!(
        next(&s, gone),
        Err(ReduceError::Unknown {
            what: "phase-0 session",
            ..
        })
    ));
}

#[test]
fn preview_and_briefing_mark_the_goal_and_count_unread() {
    let mut s = base();
    s.goals[0].preview_ready = false;
    s.goals[0].briefing_id = None;
    s.unread_briefings = 0;
    let a = ok(
        &s,
        UxEventBody::M1PreviewReady {
            goal_id: "s".into(),
            preview: samples::preview_info(),
        },
    );
    assert!(a.goals[0].preview_ready);
    let b = ok(
        &a,
        UxEventBody::BriefingReady {
            briefing_id: "B1".into(),
            scope: BriefingScope::GoalDone,
            goal_id: Some("s".into()),
        },
    );
    assert_eq!(b.goals[0].briefing_id.as_deref(), Some("B1"));
    assert_eq!(b.unread_briefings, 1);
    let c = ok(
        &b,
        UxEventBody::BriefingReady {
            briefing_id: "B2".into(),
            scope: BriefingScope::Morning,
            goal_id: None,
        },
    );
    assert_eq!(c.unread_briefings, 2);
    assert_eq!(c.goals[0].briefing_id.as_deref(), Some("B1"));
}

#[test]
fn reduce_all_applies_in_order_and_stops_at_the_first_refusal() {
    let s = base();
    let events = [
        ev(2, UxEventBody::Heartbeat {}),
        ev(3, UxEventBody::Heartbeat {}),
        ev(5, UxEventBody::Heartbeat {}),
    ];
    assert_eq!(reduce_all(&s, &events[..2]).unwrap().seq, 3);
    assert_eq!(
        reduce_all(&s, &events),
        Err(ReduceError::Seq { have: 3, got: 5 })
    );
}

#[test]
fn whole_value_events_replace_and_upserts_replace_in_place() {
    let s = base();
    let mut engine = s.engine.clone();
    engine.state = if engine.state == EngineState::Paused {
        EngineState::Running
    } else {
        EngineState::Paused
    };
    assert_eq!(
        ok(
            &s,
            UxEventBody::EngineHealth {
                engine: engine.clone()
            }
        )
        .engine,
        engine
    );
    let mut modes = s.modes.clone();
    modes.onboarding_tier += 1;
    modes.human_reserve_pct += 5;
    assert_eq!(
        ok(
            &s,
            UxEventBody::ModesChanged {
                modes: modes.clone()
            }
        )
        .modes,
        modes
    );
    let mut orchestration = s.orchestration.clone();
    orchestration.engine_version = "changed".into();
    assert_eq!(
        ok(
            &s,
            UxEventBody::Orchestration {
                orchestration: orchestration.clone()
            }
        )
        .orchestration,
        orchestration
    );
    let mut counters = s.counters.clone();
    counters.held += 3;
    counters.merged_today += 1;
    assert_eq!(
        ok(
            &s,
            UxEventBody::Counters {
                counters: counters.clone()
            }
        )
        .counters,
        counters
    );

    // An upsert of an id already there replaces that row; it does not add a second one.
    let mut card = s.cards[0].clone();
    card.attempt_id = Some("A99".into());
    let a = ok(&s, UxEventBody::CardUpsert { card: card.clone() });
    assert_eq!(a.cards, vec![card]);
    let mut session = s.phase0[0].clone();
    session.countdown_deadline = Some(500.0);
    let b = ok(
        &s,
        UxEventBody::Phase0Update {
            session: session.clone(),
        },
    );
    assert_eq!(b.phase0, vec![session]);

    // A briefing for a goal the snapshot lacks is refused.
    assert!(matches!(
        next(
            &s,
            UxEventBody::BriefingReady {
                briefing_id: "B1".into(),
                scope: BriefingScope::GoalDone,
                goal_id: Some("x".into()),
            }
        ),
        Err(ReduceError::Unknown { what: "goal", .. })
    ));
}

/// The sample body of one event kind, naming goal "s" and card "c" (the snapshot of
/// `signals_name_a_goal_and_a_card_the_snapshot_has`), with `key` set to `v`.
fn sample_with(kind: &str, key: &str, v: serde_json::Value) -> UxEventBody {
    let body = samples::ux_event_body_all()
        .into_iter()
        .find(|b| serde_json::to_value(b).unwrap()["kind"] == kind)
        .unwrap_or_else(|| panic!("no sample {kind}"));
    let mut j = serde_json::to_value(&body).unwrap();
    assert!(j.get(key).is_some(), "{kind} has no {key}");
    for (id, have) in [("goal_id", "s"), ("card_id", "c")] {
        if j.get(id).is_some_and(serde_json::Value::is_string) {
            j[id] = have.into();
        }
    }
    j[key] = v;
    serde_json::from_value(j).unwrap()
}

#[test]
fn signals_name_a_goal_and_a_card_the_snapshot_has() {
    // DESIGN.md §27.6: a signal's own goal, and the card of the card-level signals sent while
    // the card is unfinished, must be in the snapshot. The card is renamed so that a goal id is
    // looked up among goals and a card id among cards: "c" is only a card, "s" is not one.
    let mut s = base();
    s.cards[0].card_id = "c".into();
    for (kind, key, what) in [
        ("receipt", "goal_id", "goal"),
        ("merged", "goal_id", "goal"),
        ("landing", "goal_id", "goal"),
        ("undo", "goal_id", "goal"),
        ("proof_ready", "goal_id", "goal"),
        ("arena_started", "goal_id", "goal"),
        ("arena_decided", "goal_id", "goal"),
        ("premise_review_started", "card_id", "card"),
        ("arena_started", "card_id", "card"),
    ] {
        let (have, other) = if what == "goal" {
            ("s", "c")
        } else {
            ("c", "s")
        };
        only_seq_moved(&s, &ok(&s, sample_with(kind, key, have.into())));
        for bad in [other, "x"] {
            let r = next(&s, sample_with(kind, key, bad.into()));
            assert!(
                matches!(&r, Err(ReduceError::Unknown { what: w, id }) if *w == what && id == bad),
                "{kind}.{key} = {bad}: {r:?}"
            );
        }
    }
    // Ids the engine may send after the row left the snapshot or before it arrives are not
    // checked.
    for (kind, key, v) in [
        ("merged", "card_id", serde_json::json!("x")),
        ("arena_decided", "card_id", serde_json::json!("x")),
        ("receipt", "affected_cards", serde_json::json!(["x"])),
        ("proof_ready", "card_id", serde_json::json!("x")),
        ("arena_decided", "graft_card_id", serde_json::json!("x")),
        (
            "premise_review_started",
            "attempt_id",
            serde_json::json!("x"),
        ),
        (
            "arena_started",
            "attempt_ids",
            serde_json::json!(["x", "y"]),
        ),
    ] {
        only_seq_moved(&s, &ok(&s, sample_with(kind, key, v)));
    }
}
