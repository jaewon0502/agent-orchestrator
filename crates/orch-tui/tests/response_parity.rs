//! Check the screen boundary only. Use the official event stream twice,
//! changing only the acknowledgement variant in an in-memory scenario.
use orch_contract::{ActionParams, ActionRequest, ActionStatus, Expect, LandingTarget, Snapshot};
use orch_mock::{MockEngine, Scenario, scenario_dir};
use orch_tui::link::{EngineLink, FeedbackState, FeedbackUpdate, LinkError, Sync};

fn run(name: &str, status: ActionStatus) -> (Snapshot, Vec<FeedbackUpdate>) {
    let file = std::fs::File::open(scenario_dir().join(format!("{name}.json"))).unwrap();
    let mut script: Scenario = serde_json::from_reader(file).unwrap();
    let feedback = name.starts_with("feedback_");
    let response = &mut script.responses[usize::from(!feedback)];
    assert_eq!(response.response.status, ActionStatus::Accepted);
    response.response.status = status;
    let mut link = EngineLink::new(MockEngine::new(script).unwrap());
    link.connect().unwrap();
    link.client_mut().play_to_end().unwrap();
    link.poll().unwrap();
    let before = link.snapshot().unwrap().clone();
    let reply = if feedback {
        let reply = link
            .submit_feedback("feedback".into(), "G1", "revise")
            .unwrap();
        assert_eq!(link.feedback()[0].state, FeedbackState::Received);
        reply
    } else {
        let brief = link.briefing("B7").unwrap();
        let first = match name {
            "s5_undo" => link.request_undo_last_merge("undo".into(), &brief),
            "s5_undo_goal" => link.act(&ActionRequest::new(
                "undo",
                ActionParams::UndoGoal {
                    goal_id: "G3".into(),
                },
                None,
                None,
                Expect {
                    snapshot_seq: None,
                    item_version: None,
                    blueprint: None,
                    merge_id: None,
                },
            )),
            "s5_landing_branch" => {
                link.request_landing("land".into(), &brief, LandingTarget::Branch)
            }
            "s5_landing_main_refused_dirty" => {
                link.request_landing("land".into(), &brief, LandingTarget::Main)
            }
            _ => unreachable!(),
        }
        .unwrap();
        assert_eq!(first.status, ActionStatus::NeedsConfirm);
        let id = first.challenge.unwrap().challenge_id;
        let reply = link.confirm(&id, "accept".into(), before.at).unwrap();
        assert_eq!(
            link.confirm(&id, "again".into(), before.at),
            Err(LinkError::NoConfirmation)
        );
        reply
    };
    assert_eq!(reply.status, status);
    assert_eq!(link.snapshot(), Some(&before));
    assert!(matches!(link.poll().unwrap(), Sync::Events(n) if n > 0));
    let after = link.snapshot().unwrap().clone();
    assert_ne!(after.seq, before.seq);
    assert_eq!(&after, link.client_mut().state());
    assert_eq!(
        link.client_mut().requests().len(),
        if feedback { 1 } else { 2 }
    );
    assert_eq!(link.poll(), Ok(Sync::Events(0)));
    (after, link.feedback().to_vec())
}

#[test]
fn landing_and_undo_follow_events_after_either_acknowledgement() {
    for name in [
        "s5_landing_branch",
        "s5_landing_main_refused_dirty",
        "s5_undo",
        "s5_undo_goal",
    ] {
        assert_eq!(
            run(name, ActionStatus::Accepted),
            run(name, ActionStatus::Done),
            "{name}"
        );
    }
}

#[test]
fn feedback_receipts_are_distinct_from_application_or_archival() {
    for (name, state) in [
        ("feedback_applied", FeedbackState::Applied),
        ("feedback_archived", FeedbackState::Archived),
    ] {
        let accepted = run(name, ActionStatus::Accepted);
        assert_eq!(accepted.1.len(), 1);
        assert_eq!(accepted.1[0].state, state);
        assert_eq!(accepted, run(name, ActionStatus::Done), "{name}");
    }
}
