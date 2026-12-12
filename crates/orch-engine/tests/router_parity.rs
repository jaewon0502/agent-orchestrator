//! Parity of `orch_engine::router` with the frozen Python reference (`src/orch/router.py`):
//! model-name comparison, verdict diversity and the escalation ladder of one card.
//!
//! The driver (`tests/parity/router_driver.py`) builds seeded cases and prints each with the
//! reference's answer. A missing `python3` or an unimportable reference fails the test: it
//! never skips.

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

#[test]
fn same_model_matches_the_reference() {
    let all = cases("same_model");
    assert!(all.len() > 400);
    for c in all {
        assert_eq!(
            r::same_model(s(&c[0]), s(&c[1])),
            c[2].as_bool().expect("bool"),
            "{c}"
        );
    }
}

#[test]
fn diversity_matches_the_reference() {
    for c in cases("diversity") {
        assert_eq!(
            r::diversity(ident(&c[0]), ident(&c[1])).as_str(),
            s(&c[2]),
            "{c}"
        );
    }
    for c in cases("least_diversity") {
        let builds: Vec<(&str, &str)> =
            c[0].as_array().expect("builds").iter().map(ident).collect();
        let got = r::least_diversity(&builds, ident(&c[1])).expect("some build");
        assert_eq!(got.as_str(), s(&c[2]), "{c}");
    }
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
