//! Screen 0 must never turn an unavailable or ambiguous folder into a start request.
#[path = "support/queries.rs"]
mod queries;

use orch_contract::{ActionParams, ActionRequest, ActionStatus, Expect, FolderKind};
use orch_mock::MockEngine;
use orch_tui::link::{EngineLink, LinkError};
use serde_json::{Value, json};

fn connected(mock: MockEngine) -> EngineLink<MockEngine> {
    let mut link = EngineLink::new(mock);
    link.connect().unwrap();
    link
}

fn with_queries(queries: Value) -> MockEngine {
    scenario(queries, json!([]))
}

fn scenario(queries: Value, responses: Value) -> MockEngine {
    let snapshot = MockEngine::load("s0_plain_folder")
        .unwrap()
        .scenario_start();
    MockEngine::from_json(
        &json!({
            "about": "Folder query variations before phase0_start",
            "snapshot": snapshot,
            "queries": queries,
            "responses": responses,
        })
        .to_string(),
    )
    .unwrap()
}

fn folder(kind: &str) -> Value {
    json!({
        "kind": kind, "path_display": ".", "manifests": [], "languages": [],
        "default_branch": (kind == "git").then_some("trunk"),
        "dirty_files": (kind == "git").then_some(2),
    })
}

fn start(choice: &str) -> ActionRequest {
    let params = ActionParams::Phase0Start {
        text: "search".into(),
        attachments: vec![],
        folder_choice: choice.into(),
        approval_mode: None,
    };
    ActionRequest {
        request_id: "start".into(),
        action: params.action(),
        item_id: None,
        target: None,
        params,
        expect: Expect {
            snapshot_seq: None,
            item_version: None,
            blueprint: None,
            merge_id: None,
        },
    }
}

#[test]
fn invalid_preview_paths_are_rejected_before_querying() {
    let mut link = connected(with_queries(json!({})));
    for path in ["", "  ", "demo\0test"] {
        assert_eq!(link.folder(path), Err(LinkError::InvalidAction));
    }
    assert_eq!(link.folder("."), Err(LinkError::UnknownQuery));
}

#[test]
fn plain_requires_an_explicit_choice_and_preserves_it() {
    for choice in ["git_init", "subdir"] {
        let mut link = connected(MockEngine::load("s0_plain_folder").unwrap());
        let info = link.folder(".").unwrap();
        assert_eq!(info.kind, FolderKind::Plain);
        assert_eq!(info.manifests, ["package.json"]);
        assert_eq!(link.act(&start("here")), Err(LinkError::InvalidAction));
        assert!(link.client_mut().requests().is_empty());
        let request = start(choice);
        link.act(&request).unwrap();
        assert_eq!(link.client_mut().requests(), &[request]);
    }
}

#[test]
fn empty_and_git_only_forward_here() {
    for kind in ["empty", "git"] {
        let mut link = connected(with_queries(json!({ "folder": folder(kind) })));
        for choice in ["git_init", "subdir"] {
            assert_eq!(link.act(&start(choice)), Err(LinkError::InvalidAction));
        }
        assert!(link.client_mut().requests().is_empty());
        let request = start("here");
        // The unscripted Mock refusal must reach screen 0 without disconnecting it.
        let reply = link.act(&request).unwrap();
        assert_eq!(reply.status, ActionStatus::Rejected);
        assert!(reply.error.is_some() && link.writable());
        assert_eq!(link.client_mut().requests(), &[request]);
    }
}

fn start_reply(mut response: Value) -> EngineLink<MockEngine> {
    response["request_id"] = json!("");
    connected(scenario(
        json!({"folder": folder("empty")}),
        json!([{"match":{"action":"phase0_start"}, "response":response}]),
    ))
}

#[test]
fn screen_zero_accepts_a_new_goal_but_waits_for_its_events() {
    for status in [ActionStatus::Accepted, ActionStatus::Done] {
        for effects in [json!([]), json!([{"kind":"G", "id":"G1"}])] {
            let mut link = start_reply(json!({
                "status": status, "result": {"kind":"goal", "goal_id":"G1"}, "effects": effects
            }));
            assert_eq!(link.act(&start("here")).unwrap().status, status);
            let snapshot = link.snapshot().unwrap();
            assert!(snapshot.goals.is_empty() && snapshot.phase0.is_empty());
        }
    }
}

#[test]
fn a_successful_start_must_name_one_valid_goal_and_no_other_effect() {
    let result = json!({"kind":"goal", "goal_id":"G1"});
    let goal = json!({"kind":"G", "id":"G1"});
    let error = json!({"code":"refused", "message":{"key":"error.refused"}});
    for status in [ActionStatus::Accepted, ActionStatus::Done] {
        for reply in [
            json!({"status":status}),
            json!({"status":status, "result":{"kind":"workspace_path", "path":"."}}),
            json!({"status":status, "result":{"kind":"goal", "goal_id":"R1"}}),
            json!({"status":status, "result":{"kind":"goal", "goal_id":"G01"}}),
            json!({"status":status, "result":result, "error":error}),
            json!({"status":status, "result":result, "effects":[{"kind":"G", "id":"G2"}]}),
            json!({"status":status, "result":result, "effects":[goal, goal]}),
        ] {
            let mut link = start_reply(reply);
            assert_eq!(link.act(&start("here")), Err(LinkError::Protocol));
            assert!(link.snapshot().is_none());
        }
    }
}

#[test]
fn a_refusal_overrides_an_earlier_preview() {
    let mut link = connected(MockEngine::load("s0_plain_folder").unwrap());
    assert_eq!(link.folder(".").unwrap().kind, FolderKind::Plain);
    *link.client_mut() = with_queries(json!({ "folder": folder("refused") }));
    for choice in ["here", "git_init", "subdir"] {
        assert_eq!(link.act(&start(choice)), Err(LinkError::InvalidAction));
    }
    assert!(link.client_mut().requests().is_empty());
}

#[test]
fn missing_or_malformed_queries_never_fall_back_to_here() {
    let mut link = connected(with_queries(json!({})));
    assert_eq!(link.act(&start("here")), Err(LinkError::UnknownQuery));
    assert!(link.client_mut().requests().is_empty());

    let mut negative = folder("git");
    negative["dirty_files"] = json!(-1);
    for reply in [json!({"kind": "empty"}), folder("unknown"), negative] {
        let mut link = connected(with_queries(json!({ "folder": reply })));
        assert_eq!(link.act(&start("here")), Err(LinkError::Protocol));
        assert!(link.client_mut().requests().is_empty());
        assert!(link.snapshot().is_none());
    }
}

#[test]
fn the_resident_engine_receives_the_screens_absolute_folder() {
    let mut link = queries::record(with_queries(json!({"folder": folder("refused")})));
    assert_eq!(link.act(&start("here")), Err(LinkError::InvalidAction));
    let [(name, args)] = link.client_mut().sent.as_slice() else {
        panic!("expected a single folder check");
    };
    assert_eq!(name, "folder");
    let sent = std::path::Path::new(args["path"].as_str().unwrap());
    assert!(sent.is_absolute() && sent == std::env::current_dir().unwrap());
}
