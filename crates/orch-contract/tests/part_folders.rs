//! The folders of checks and packages and the full tests that do not run (change note
//! `20261226-part-folders.md`, DESIGN.md §27.1, §27.7 to §27.9): what they look like on the wire
//! and what a peer of another version gets instead.

mod common;

use common::samples;
use orch_contract::*;
use serde_json::{Value, json};

fn package(cwd: &str) -> PackageSpec {
    PackageSpec {
        cwd: cwd.into(),
        ..samples::package_spec()
    }
}

fn check(cwd: &str) -> JUnitCheck {
    JUnitCheck {
        cwd: cwd.into(),
        ..samples::j_unit_check()
    }
}

#[test]
fn the_top_folder_writes_no_key_and_a_key_left_out_is_the_top() {
    for (top, folder) in [
        (
            serde_json::to_value(check(".")).unwrap(),
            serde_json::to_value(check("web/admin")).unwrap(),
        ),
        (
            serde_json::to_value(package(".")).unwrap(),
            serde_json::to_value(package("web/admin")).unwrap(),
        ),
    ] {
        assert_eq!(top.get("cwd"), None);
        assert_eq!(folder["cwd"], "web/admin");
        let mut without = folder.clone();
        without.as_object_mut().unwrap().remove("cwd");
        assert_eq!(without, top, "the rest is the same");
    }
    let read = |cwd: &str| {
        let v = serde_json::to_value(check(cwd)).unwrap();
        serde_json::from_value::<JUnitCheck>(v).unwrap()
    };
    assert_eq!(read("."), check("."));
    assert_eq!(read("web"), check("web"));
}

#[test]
fn a_folder_is_a_normal_path_inside_the_repository_both_ways() {
    for bad in [
        "",
        "/",
        "/web",
        "..",
        "../web",
        "web/..",
        "web/../api",
        "./web",
        "web/.",
        "web/",
        "web//admin",
        "web\nadmin",
        "web\0",
    ] {
        let refused = |what: &str, encoded: Result<Value, serde_json::Error>, mut good: Value| {
            let err = encoded.unwrap_err().to_string();
            assert!(err.contains("not a folder"), "{what} {bad:?}: {err}");
            good["cwd"] = bad.into();
            good
        };
        let v = refused(
            "check",
            serde_json::to_value(check(bad)),
            serde_json::to_value(check("web")).unwrap(),
        );
        assert!(serde_json::from_value::<JUnitCheck>(v).is_err(), "{bad:?}");
        let v = refused(
            "package",
            serde_json::to_value(package(bad)),
            serde_json::to_value(package("web")).unwrap(),
        );
        assert!(serde_json::from_value::<PackageSpec>(v).is_err(), "{bad:?}");
        let v = refused(
            "left out",
            serde_json::to_value(SuiteLeftOut {
                cwd: bad.into(),
                ..samples::suite_left_out()
            }),
            serde_json::to_value(samples::suite_left_out()).unwrap(),
        );
        assert!(
            serde_json::from_value::<SuiteLeftOut>(v).is_err(),
            "{bad:?}"
        );
    }
    for good in [".", "web", "web/admin", ".config", "a b", "웹"] {
        let v = serde_json::to_value(check(good)).unwrap();
        assert_eq!(serde_json::from_value::<JUnitCheck>(v).unwrap().cwd, good);
    }
}

/// The three designs a person could not see whole on a screen that knows no folder, and one that
/// is all at the top.
fn designs() -> [(Blueprint, bool); 4] {
    let with = |checks: &[&str], packages: &[&str]| {
        let mut bp = samples::blueprint();
        bp.contracts.verification.checks =
            checks.iter().map(|c| Check::JUnitCheck(check(c))).collect();
        bp.contracts.environment.packages = packages.iter().map(|p| package(p)).collect();
        bp
    };
    [
        (with(&["."], &["."]), false),
        (with(&[".", "web"], &["."]), true),
        (with(&["."], &[".", "web/admin"]), true),
        (with(&["web"], &["web/admin"]), true),
    ]
}

#[test]
fn an_older_peer_is_not_sent_a_design_in_folders_and_gets_one_at_the_top_as_before() {
    for (bp, folders) in designs() {
        assert_eq!(bp.contracts.in_folders(), folders);
        let design = serde_json::to_value(&bp).unwrap();
        let mut answer = design.clone();
        assert_eq!(trim_for_older("blueprint", &mut answer), !folders);
        if !folders {
            assert_eq!(
                answer["contracts"]["verification"],
                design["contracts"]["verification"]
            );
            assert_eq!(
                answer["contracts"]["environment"],
                design["contracts"]["environment"]
            );
        }
        let shown = if folders { Value::Null } else { answer };

        let mut session = samples::phase0_session();
        session.phase = GoalPhase::Launching;
        session.blueprint = Some(bp);
        let mut event = serde_json::to_value(UxEventBody::Phase0Update {
            session: session.clone(),
        })
        .unwrap();
        assert!(trim_for_older("phase0_update", &mut event));
        assert_eq!(event["session"]["blueprint"], shown);
        assert_eq!(event["session"]["goal_id"], session.goal_id.as_str());

        let mut snapshot = samples::snapshot();
        snapshot.phase0 = vec![session];
        let mut v = serde_json::to_value(&snapshot).unwrap();
        assert!(trim_for_older("snapshot", &mut v));
        assert_eq!(v["phase0"][0]["blueprint"], shown);
        serde_json::from_value::<Snapshot>(v).unwrap();
    }
}

/// Without its design such a session reads as one whose design is still being made.
#[test]
fn a_screen_without_folders_is_told_why_it_does_not_have_the_design_that_waits_for_it() {
    let row = |goal: &str| TodoItem {
        kind: TodoKind::Phase0Waiting,
        target: Some(TargetRef::new(ids::Kind::Goal, goal).unwrap()),
        title: MessageRef {
            key: MessageKey::TodoPhase0WaitingTitle,
            args: Default::default(),
            text_args: Default::default(),
        },
        ..samples::todo_item()
    };
    let titles = |v: Value| {
        let s: Snapshot = serde_json::from_value(v).unwrap();
        let rows = s.todo.decide_now.into_iter();
        rows.map(|r| r.title.key).collect::<Vec<_>>()
    };
    for trim in [trim_for_older, hide_folders] {
        for (bp, folders) in designs() {
            let session = Phase0Session {
                goal_id: "G1".into(),
                phase: GoalPhase::Blueprint,
                blueprint: Some(bp),
                ..samples::phase0_session()
            };
            let mut snapshot = samples::snapshot();
            snapshot.phase0 = vec![session.clone()];
            snapshot.todo.decide_now = vec![row("G1"), row("G2")];
            let mut v = serde_json::to_value(&snapshot).unwrap();
            assert!(trim("snapshot", &mut v));
            assert_eq!(v["phase0"][0]["blueprint"].is_null(), folders);
            let asks = MessageKey::TodoPhase0WaitingTitle;
            let first = if folders {
                MessageKey::ErrorBadVersion
            } else {
                asks
            };
            assert_eq!(titles(v), [first, asks]);
            // The event has no row, so the screen reads the snapshot instead of it.
            let mut event = serde_json::to_value(UxEventBody::Phase0Update { session }).unwrap();
            assert_eq!(trim("phase0_update", &mut event), !folders);
        }
    }
}

#[test]
fn an_older_peer_reads_in_the_items_of_a_briefing_which_checks_did_not_run() {
    let left = |runner: &str, cwd: &str, reason| SuiteLeftOut {
        runner: runner.into(),
        cwd: cwd.into(),
        reason,
        ..samples::suite_left_out()
    };
    let mut briefing = samples::briefing();
    let before = briefing.items.clone();
    briefing.suites_left_out = Some(vec![
        left("go", "worker", LeftOutReason::Tool),
        left("pytest", ".", LeftOutReason::Person),
    ]);
    let one = serde_json::to_value(&briefing).unwrap();
    for (name, mut v) in [("briefing", one.clone()), ("briefings", json!([one]))] {
        assert!(trim_for_older(name, &mut v));
        let v = if name == "briefings" { v[0].take() } else { v };
        assert_eq!(v.get("suites_left_out"), None, "{name}");
        let got: Briefing = serde_json::from_value(v).unwrap();
        assert_eq!(got.items[..before.len()], before);
        let steps: Vec<&str> = got.items[before.len()..]
            .iter()
            .map(|i| {
                assert_eq!(i.kind, BriefItemKind::Other("suite_left_out".into()));
                assert_eq!(i.message.key, MessageKey::ProofTitleNotRun);
                i.message.text_args["step"].text()
            })
            .collect();
        assert_eq!(steps, ["worker · go", "pytest"]);
    }
    // Nothing is said where nothing is known, nor where every check ran.
    for none in [None, Some(Vec::new())] {
        briefing.suites_left_out = none;
        let mut v = serde_json::to_value(&briefing).unwrap();
        assert!(trim_for_older("briefing", &mut v));
        let got: Briefing = serde_json::from_value(v).unwrap();
        assert_eq!(got.items, before);
        assert_eq!(got.suites_left_out, None);
    }
}
