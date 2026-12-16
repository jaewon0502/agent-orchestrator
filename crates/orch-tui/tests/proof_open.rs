//! Opening screenshots uses an engine-issued ID, never a displayed command or path.
use orch_contract::{
    ActionKind, ActionParams, ActionRequest, ActionStatus, Expect, ProofBundle, ProofKind,
};
use orch_mock::MockEngine;
use orch_tui::link::{EngineLink, LinkError, ProofOpen};
use serde_json::{Value, json};
use std::path::Path;

const STATE: &str = "/work/orch-state";
const FILE: &str = "/work/orch-state/proofs/G3/map-filter-detail.png";

fn connected(engine: MockEngine) -> EngineLink<MockEngine> {
    let mut link = EngineLink::new(engine);
    link.connect().unwrap();
    link
}

fn scenario(name: &str) -> (EngineLink<MockEngine>, ProofBundle) {
    let mut link = connected(MockEngine::load(name).unwrap());
    let bundle = serde_json::from_value(link.query("proof", &json!({})).unwrap()).unwrap();
    (link, bundle)
}

fn replying(action: &str, mut response: Value) -> EngineLink<MockEngine> {
    let snapshot = MockEngine::load("settings_default")
        .unwrap()
        .scenario_start();
    response["request_id"] = json!("");
    let data = json!({"about":"Screenshot result", "snapshot":snapshot,
        "responses":[{"match":{"action":action},"response":response}]});
    connected(MockEngine::from_json(&data.to_string()).unwrap())
}

fn done(path: &str) -> Value {
    json!({"status":"done","result":{"kind":"proof_file_path","path":path}})
}

// Return the text, not a `Path`: `Path` equality would hide a noncanonical spelling.
fn opened(outcome: &ProofOpen) -> &str {
    match outcome {
        ProofOpen::File(file) => file.as_path().to_str().unwrap(),
        other => panic!("no file: {other:?}"),
    }
}

#[test]
fn the_preview_and_completion_screens_request_only_the_selected_id() {
    for (name, id, path) in [
        (
            "m1_preview_web",
            "51",
            "/work/orch-state/proofs/G1/b3/map.png",
        ),
        ("s5_proof_web", "pa-31", FILE),
    ] {
        let (mut link, bundle) = scenario(name);
        let seq = link.snapshot().unwrap().seq;
        let reply = link
            .proof_open("open".into(), Path::new(STATE), &bundle, id)
            .unwrap();
        assert_eq!(opened(&reply), path);
        let sent = link.client_mut().requests();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].expect.snapshot_seq, Some(seq));
        assert_eq!(
            serde_json::to_value(&sent[0].params).unwrap(),
            json!({"kind":"proof_open","artifact_id":id})
        );
        assert!(sent[0].target.is_none() && sent[0].item_id.is_none());
    }
}

#[test]
fn a_jpg_under_a_state_directory_with_spaces_retains_the_exact_name() {
    let (_, mut bundle) = scenario("s5_proof_web");
    bundle.artifacts[0].file = Some("proofs/G3/preview one.jpg".into());
    let path = "/work/orch state/proofs/G3/preview one.jpg";
    let mut link = replying("proof_open", done(path));
    let reply = link
        .proof_open(
            "open".into(),
            Path::new("/work/orch state"),
            &bundle,
            "pa-31",
        )
        .unwrap();
    assert_eq!(opened(&reply), path);
}

#[test]
fn redundant_separators_in_the_local_root_do_not_break_a_clean_reply() {
    for root in [
        "/work/./orch-state",
        "/work//orch-state",
        "/work/orch-state/.",
    ] {
        let (mut link, bundle) = scenario("s5_proof_web");
        let reply = link
            .proof_open("open".into(), Path::new(root), &bundle, "pa-31")
            .unwrap();
        assert_eq!(opened(&reply), FILE);
        assert!(link.writable());
    }
}

#[test]
fn text_ambiguous_ids_and_malformed_files_never_reach_the_engine() {
    let (mut link, original) = scenario("s5_proof_web");
    for fault in [
        "other goal",
        "text",
        "other tree",
        "duplicate",
        "missing",
        "no file",
        "wrong type",
        "parent",
        "dot",
        "absolute",
        "empty segment",
        "control",
        "relative state",
        "bad state",
    ] {
        let mut bundle = original.clone();
        let mut root = STATE;
        let mut id = "pa-31";
        let image = &mut bundle.artifacts[0];
        match fault {
            "other goal" => bundle.goal_id = "G1".into(),
            "text" => image.kind = ProofKind::StateChart,
            "other tree" => image.sha = "other".into(),
            "duplicate" => bundle.artifacts.push(original.artifacts[0].clone()),
            "missing" => id = "unknown",
            "no file" => image.file = None,
            "wrong type" => image.file = Some("proofs/G3/report.svg".into()),
            "parent" => image.file = Some("proofs/G3/../G1/file.png".into()),
            "dot" => image.file = Some("proofs/G3/./file.png".into()),
            "absolute" => image.file = Some(FILE.into()),
            "empty segment" => image.file = Some("proofs/G3//file.png".into()),
            "control" => image.file = Some("proofs/G3/bad\nname.jpg".into()),
            "relative state" => root = "work/state",
            _ => root = "/work/../other",
        }
        assert_eq!(
            link.proof_open("open".into(), Path::new(root), &bundle, id),
            Err(LinkError::InvalidAction),
            "{fault}"
        );
    }
    assert!(link.client_mut().requests().is_empty());
}

#[test]
fn a_matching_goal_segment_cannot_redirect_the_proof_root() {
    let (mut link, mut bundle) = scenario("s5_proof_web");
    for (goal, file) in [
        ("G3", "/proofs/G3/map-filter-detail.png"),
        ("..", "proofs/../x/map.png"),
    ] {
        bundle.goal_id = goal.into();
        bundle.artifacts[0].file = Some(file.into());
        assert_eq!(
            link.proof_open("open".into(), Path::new(STATE), &bundle, "pa-31"),
            Err(LinkError::InvalidAction),
            "{file}"
        );
        assert!(link.client_mut().requests().is_empty());
    }
}

#[test]
fn matching_but_invalid_artifact_ids_and_tree_ids_are_rejected_locally() {
    let (mut link, original) = scenario("s5_proof_web");
    for (id, sha) in [
        ("", original.sha.as_str()),
        ("  ", &original.sha),
        ("pa-\n31", &original.sha),
        ("pa-31", ""),
        ("pa-31", "  "),
    ] {
        let mut bundle = original.clone();
        bundle.artifacts[0].artifact_id = id.into();
        bundle.artifacts[0].sha = sha.into();
        bundle.sha = sha.into();
        assert_eq!(
            link.proof_open("open".into(), Path::new(STATE), &bundle, id),
            Err(LinkError::InvalidAction),
            "{id:?}, {sha:?}"
        );
        assert!(link.client_mut().requests().is_empty());
    }
}

#[cfg(unix)]
#[test]
fn invalid_state_directory_text_never_reaches_the_engine() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let (mut link, bundle) = scenario("s5_proof_web");
    for root in [
        OsStr::new("/work/state\n"),
        OsStr::from_bytes(b"/work/\xff"),
    ] {
        assert_eq!(
            link.proof_open("open".into(), Path::new(root), &bundle, "pa-31"),
            Err(LinkError::InvalidAction),
            "{root:?}"
        );
        assert!(link.client_mut().requests().is_empty());
    }
}

#[test]
fn an_id_alone_cannot_bypass_the_file_check() {
    let (mut link, _) = scenario("s5_proof_web");
    let raw = ActionRequest {
        request_id: "raw".into(),
        action: ActionKind::ProofOpen,
        item_id: None,
        target: None,
        params: ActionParams::ProofOpen {
            artifact_id: "pa-31".into(),
        },
        expect: Expect {
            snapshot_seq: None,
            item_version: None,
            blueprint: None,
            merge_id: None,
        },
    };
    assert_eq!(link.act(&raw), Err(LinkError::InvalidAction));
    assert!(link.client_mut().requests().is_empty());
}

#[test]
fn a_different_path_kind_or_incomplete_success_disconnects() {
    let (_, bundle) = scenario("s5_proof_web");
    for reply in [
        done("/work/other/proofs/G3/map-filter-detail.png"),
        done("/work/orch-state/proofs/G3/other.png"),
        done("/work/orch-state/proofs/G3/./map-filter-detail.png"),
        done("/work/orch-state/proofs/G3//map-filter-detail.png"),
        done("/work/orch-state/proofs/G3/map-filter-detail.png/"),
        json!({"status":"done","result":{"kind":"proof_file_path","path":FILE},
            "error":{"code":"refused","message":{"key":"error.refused"}}}),
        json!({"status":"stale","result":{"kind":"proof_file_path","path":FILE}}),
        json!({"status":"done","result":{"kind":"workspace_path","path":FILE}}),
        json!({"status":"done"}),
        json!({"status":"accepted"}),
        json!({"status":"rejected","result":{"kind":"proof_file_path","path":FILE}}),
        json!({"status":"needs_confirm","challenge":{"op":"proof_open","challenge_id":"open",
            "op_label":{"key":"action.proof_open.label"},"human_only":false,"expires_at":1765400120.0}}),
    ] {
        let mut link = replying("proof_open", reply);
        assert_eq!(
            link.proof_open("open".into(), Path::new(STATE), &bundle, "pa-31"),
            Err(LinkError::Protocol)
        );
        assert!(link.snapshot().is_none() && link.challenge().is_none());
    }
    let mut link = replying("stop", done(FILE));
    assert_eq!(link.stop_all("stop".into()), Err(LinkError::Protocol));
}

#[test]
fn a_rejection_or_stale_selection_never_opens_or_replays() {
    let (_, bundle) = scenario("s5_proof_web");
    for status in [ActionStatus::Rejected, ActionStatus::Stale] {
        let mut link = replying("proof_open", json!({"status":status}));
        assert_eq!(
            link.proof_open("open".into(), Path::new(STATE), &bundle, "pa-31"),
            Ok(ProofOpen::NotOpened(status))
        );
        assert!(link.writable());
        assert_eq!(link.client_mut().requests().len(), 1);
    }
}

#[test]
fn a_refusal_that_carries_a_reason_is_not_opened() {
    // No scripted answer matches, so the Mock rejects with `error.refused`.
    let (_, bundle) = scenario("s5_proof_web");
    let mut link = replying("stop", done(FILE));
    assert_eq!(
        link.proof_open("open".into(), Path::new(STATE), &bundle, "pa-31"),
        Ok(ProofOpen::NotOpened(ActionStatus::Rejected))
    );
    assert!(link.writable());
    assert_eq!(link.client_mut().requests().len(), 1);
}
