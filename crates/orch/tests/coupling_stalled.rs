//! The reasons of cards that do not move (PORTING.md S5b): the Mock scene the screens are built
//! against carries the codes the real engine sends in the object of a card's activity.
#![cfg(unix)]

use std::path::PathBuf;

use orch_contract::{ActivityVerb, CardState, HoldKind, Snapshot, TextOrigin};
use orch_engine::manager::stall::Stall;

fn home_stalled() -> Snapshot {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../orch-mock/scenarios/home_stalled.json");
    let text = std::fs::read_to_string(path).unwrap();
    let mut scene: serde_json::Value = serde_json::from_str(&text).unwrap();
    serde_json::from_value(scene["snapshot"].take()).unwrap()
}

#[test]
fn home_stalled_carries_the_engines_reason_codes() {
    let snapshot = home_stalled();
    let card = |id: &str| snapshot.cards.iter().find(|c| c.card_id == id).unwrap();
    for (id, state, verb, reason) in [
        (
            "C00018",
            CardState::Waiting,
            ActivityVerb::Idle,
            Stall::Dependency("C00012".into()),
        ),
        (
            "C00023",
            CardState::Ready,
            ActivityVerb::WaitingLimit,
            Stall::NoRoute,
        ),
        (
            "C00024",
            CardState::Ready,
            ActivityVerb::Retrying,
            Stall::Retry {
                until: snapshot.at + 90.0,
            },
        ),
        (
            "C00025",
            CardState::Held,
            ActivityVerb::Idle,
            Stall::DependencySkipped("C00026".into()),
        ),
        (
            "C00014",
            CardState::Held,
            ActivityVerb::Idle,
            Stall::Held(orch_engine::model::HoldKind::Strikes),
        ),
    ] {
        let card = card(id);
        assert_eq!(card.state, state, "{id}");
        let line = card.activity.as_ref().expect(id);
        assert_eq!(line.verb, verb, "{id}");
        let object = line.object.as_ref().expect(id);
        assert_eq!(object.text, reason.code(), "{id}");
        assert_eq!(object.origin, TextOrigin::Engine, "{id}");
    }
    // The screen can name the card waited for, and the held card has its hold too.
    assert!(snapshot.cards.iter().any(|c| c.card_id == "C00012"));
    let hold = card("C00014").hold.as_ref().unwrap();
    assert_eq!(hold.hold_kind, HoldKind::Strikes);
    // Held as the engine holds it, although no worker reported anything.
    let hold = card("C00025").hold.as_ref().unwrap();
    assert_eq!(hold.hold_kind, HoldKind::Blocked);
    assert_eq!(card("C00026").state, CardState::Cancelled);
}
