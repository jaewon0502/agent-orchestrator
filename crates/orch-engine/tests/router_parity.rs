//! Parity of `orch_engine::router` with the frozen Python reference (`src/orch/router.py`):
//! model-name comparison, verdict diversity and the escalation ladder of one card.
//!
//! The driver (`tests/parity/router_driver.py`) builds seeded cases and prints each with the
//! reference's answer. A missing `python3` or an unimportable reference fails the test: it
//! never skips.
//!
//! Where the engine departs from the reference on purpose, the pair is in `DEPARTURES` with
//! the engine's answer, and every other pair still matches the reference.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;

use orch_engine::router::{self as r, Offering};
use orch_engine::sizing::Size;
use serde_json::Value;

static REFERENCE: LazyLock<Value> = LazyLock::new(|| {
    let root: PathBuf = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let out = Command::new("python3")
        .arg("-I")
        .arg(root.join("crates/orch-engine/tests/parity/router_driver.py"))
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

fn s(v: &Value) -> &str {
    v.as_str().expect("a string")
}

fn cases(key: &str) -> &'static [Value] {
    REFERENCE[key].as_array().expect("cases")
}

fn ident(v: &Value) -> (&str, &str) {
    (s(&v[0]), s(&v[1]))
}

/// Why `same_model` departs from the reference, by id. Each keeps a PASS from the worker's
/// own model, spelled another way, from counting as another model's at the merge gate.
const WHY: &[(&str, &str)] = &[
    ("GA-1", "`.` and `_` split name parts"),
    ("GA-2", "same parts, other separators"),
];

/// (id, name, name, the engine's answer).
type Departure = (&'static str, &'static str, &'static str, bool);

/// Model-name pairs (either order) where `same_model` departs from the reference on purpose.
const DEPARTURES: &[Departure] = &[
    ("GA-1", "x-4-5", "x-4.5", true),
    ("GA-1", "x-4-5", "x_4_5", true),
    ("GA-1", "x-4.5", "x_4_5", true),
    ("GA-1", "x-4-5-20251101", "x-4.5", true),
    ("GA-1", "x-4-5-20251101", "x_4_5", true),
    ("GA-1", "x-4", "x-4.5", true),
    ("GA-1", "x-4", "x_4_5", true),
    ("GA-2", "-opus", "opus", true),
    ("GA-2", "-opus", "Opus", true),
    ("GA-2", "-opus", "opus@", true),
    ("GA-2", "a--b", "a-b", true),
    ("GA-2", "a--b", "a/b", true),
    ("GA-2", "a-b", "a/b", true),
];

fn why(id: &str) -> &'static str {
    WHY.iter().find(|(i, _)| *i == id).expect("a reason").1
}

/// The departure row for a pair of model names, in either order.
fn departure(a: &str, b: &str) -> Option<&'static Departure> {
    DEPARTURES
        .iter()
        .find(|(_, x, y, _)| (*x, *y) == (a, b) || (*x, *y) == (b, a))
}

#[test]
fn same_model_matches_the_reference() {
    let all = cases("same_model");
    assert!(all.len() > 400);
    let mut departed = std::collections::HashSet::new();
    for c in all {
        let (a, b) = (s(&c[0]), s(&c[1]));
        let reference = c[2].as_bool().expect("bool");
        if let Some(row) = departure(a, b) {
            let (id, _, _, engine) = *row;
            assert_eq!(r::same_model(a, b), engine, "{id} ({}): {c}", why(id));
            assert_ne!(reference, engine, "{id} no longer departs: {c}");
            departed.insert(row);
        } else {
            assert_eq!(r::same_model(a, b), reference, "{c}");
        }
    }
    assert_eq!(
        departed.len(),
        DEPARTURES.len(),
        "every departure is a driver case"
    );
}

/// A build and verifier model the engine counts as one model where the reference did not.
fn departs_to_same(build: &str, verifier: &str) -> bool {
    departure(build, verifier).is_some_and(|(_, _, _, engine)| *engine)
}

#[test]
fn diversity_matches_the_reference() {
    let mut departed = 0;
    for c in cases("diversity") {
        let (build, verifier) = (ident(&c[0]), ident(&c[1]));
        let want = if departs_to_same(build.1, verifier.1) {
            departed += 1;
            "same_model_fresh"
        } else {
            s(&c[2])
        };
        assert_eq!(r::diversity(build, verifier).as_str(), want, "{c}");
    }
    for c in cases("least_diversity") {
        let builds: Vec<(&str, &str)> =
            c[0].as_array().expect("builds").iter().map(ident).collect();
        let verifier = ident(&c[1]);
        let got = r::least_diversity(&builds, verifier).expect("some build");
        let want = if builds.iter().any(|b| departs_to_same(b.1, verifier.1)) {
            departed += 1;
            "same_model_fresh"
        } else {
            s(&c[2])
        };
        assert_eq!(got.as_str(), want, "{c}");
    }
    assert!(departed > 0, "the departures reach diversity too");
}

#[test]
fn ladders_match_the_reference() {
    let mut long = 0;
    for c in cases("ladders") {
        let offs: Vec<Offering> = c["offerings"]
            .as_array()
            .expect("offerings")
            .iter()
            .map(|o| Offering {
                id: s(&o["id"]).into(),
                harness: s(&o["harness"]).into(),
                route: s(&o["route"]).into(),
                model_alias: s(&o["model_alias"]).into(),
                model: s(&o["model"]).into(),
                effort: o["effort"].as_str().map(str::to_string),
                model_vendor: s(&o["model_vendor"]).into(),
                limit_owner: s(&o["limit_owner"]).into(),
            })
            .collect();
        let size = Size::parse(s(&c["size"])).expect("a size");
        let got: Vec<Value> = r::effort_ladder(&offs, size)
            .iter()
            .map(|(o, e)| {
                let i = offs.iter().position(|x| x == o).expect("from the list");
                serde_json::json!([i, e])
            })
            .collect();
        let want = c["steps"].as_array().expect("steps");
        assert_eq!(&got, want, "{c}");
        if want.len() > 4 {
            long += 1;
        }
    }
    assert!(long > 50, "the cases should build long ladders ({long})");
}
