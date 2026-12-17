//! Compare scheduling, strike coverage and per-build pins to the frozen manager.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use std::sync::LazyLock;

use orch_engine::acceptance::Pin;
use orch_engine::manager::{codec::card_from_row, rules};
use orch_engine::model::Card;
use orch_store::read::CardRow;
use orch_store::work::StrikeRow;
use serde::Deserialize;

#[derive(Deserialize)]
struct Reference {
    files: Vec<String>,
    strikes: Vec<StrikeRow>,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    cards: Vec<CardRow>,
    expected: Vec<Expected>,
    goal: (Vec<String>, Vec<String>),
    cleared: Vec<Vec<i64>>,
    narrow: (Vec<String>, BTreeMap<String, String>),
}

impl Case {
    fn cards(&self) -> Vec<Card> {
        self.cards
            .iter()
            .map(|r| card_from_row(r).expect("card"))
            .collect()
    }
}

#[derive(Deserialize)]
struct Expected {
    builds: Vec<String>,
    paths: Vec<String>,
    ids: Vec<String>,
    ready: bool,
}

static REFERENCE: LazyLock<Reference> = LazyLock::new(|| {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let out = Command::new("python3")
        .arg("-I")
        .arg(root.join("crates/orch-engine/tests/parity/rules_driver.py"))
        .arg(root.join("src"))
        .output()
        .expect("python3 must be on PATH for the parity test");
    assert!(
        out.status.success(),
        "reference driver failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("the driver prints JSON")
});

#[test]
fn scheduling_and_strike_coverage_match_the_reference() {
    assert_eq!(REFERENCE.cases.len(), 128);
    for (i, case) in REFERENCE.cases.iter().enumerate() {
        let cards = case.cards();
        assert_eq!(rules::goal_acceptance(&cards), case.goal, "case {i}");
        for (j, card) in cards.iter().enumerate() {
            let want = &case.expected[j];
            let builds: Vec<_> = rules::build_cards_of(card, &cards)
                .iter()
                .map(|b| b.id.as_str())
                .collect();
            assert_eq!(builds, want.builds, "case {i}, card {j}");
            assert_eq!(
                rules::test_card_paths(card, &cards),
                want.paths,
                "case {i}, card {j}"
            );
            assert_eq!(
                rules::test_card_ids(card, &cards),
                want.ids,
                "case {i}, card {j}"
            );
            assert_eq!(
                rules::deps_ready(card, &cards),
                want.ready,
                "case {i}, card {j}"
            );
            let cleared: Vec<_> = REFERENCE
                .strikes
                .iter()
                .filter(|r| rules::answered(card, r, &cards))
                .map(|r| r.id)
                .collect();
            assert_eq!(cleared, case.cleared[j], "case {i}, card {j}");
        }
    }
}

#[test]
fn shared_helpers_and_sibling_exclusions_match_the_reference() {
    for (i, case) in REFERENCE.cases.iter().enumerate() {
        let cards = case.cards();
        let (test, build) = (&cards[0], &cards[1]);
        let full = Pin {
            card_id: test.id.clone(),
            git_ref: format!("refs/orch/acceptance/{}", test.id),
            commit: "commit".into(),
            tree: "tree".into(),
            paths: rules::test_card_paths(test, &cards),
            file_hashes: REFERENCE
                .files
                .iter()
                .enumerate()
                .map(|(n, f)| (f.clone(), n.to_string()))
                .collect(),
        };
        let pin = rules::build_card_pin(&full, build, test, &cards).expect("valid pin");
        assert_eq!((pin.paths, pin.file_hashes), case.narrow, "case {i}");
    }
}
