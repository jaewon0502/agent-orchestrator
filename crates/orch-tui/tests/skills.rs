//! Selections and hashes have to describe the same review (§24.4).
use orch_contract::{
    ActionParams, ActionRequest, ActionStatus, Expect, PersonalSkill, TargetRef, ids::Kind,
};
use orch_mock::MockEngine;
use orch_tui::link::{EngineLink, LinkError};
use serde_json::{Value, json};

fn skill(id: &str, digit: &str, state: &str) -> Value {
    json!({"skill_id":id,"sha256":digit.repeat(64),"name":"fixture","state":state,
        "source":"codex","size_bytes":12,"host_only_hint":null})
}

#[test]
fn official_skill_lists_preserve_the_reviewed_hashes_and_fyi_row() {
    let mut link = EngineLink::new(MockEngine::load("doctor_report").unwrap());
    link.connect().unwrap();
    assert_eq!(link.skills().unwrap().len(), 2);
    assert!(link.client_mut().requests().is_empty());

    let mut link = EngineLink::new(MockEngine::load("skills_confirm_batch").unwrap());
    link.connect().unwrap();
    let list = link.skills().unwrap();
    let row = link.snapshot().unwrap().todo.fyi[0].clone();
    let selected: Vec<_> = list
        .into_iter()
        .filter(|s| matches!(s.skill_id.as_str(), "K2" | "K3"))
        .collect();
    let reply = link
        .confirm_skills("accept".into(), Some(&row), &selected)
        .unwrap();
    assert_eq!(reply.status, ActionStatus::Done);
    let sent = &link.client_mut().requests()[0];
    assert_eq!(sent.item_id.as_ref(), Some(&row.item_id));
    assert_eq!(sent.expect.item_version, Some(row.version));
    assert_eq!(
        sent.params,
        ActionParams::SkillsConfirm {
            skill_ids: selected.iter().map(|s| s.skill_id.clone()).collect(),
            sha256s: selected.iter().map(|s| s.sha256.clone()).collect(),
        }
    );
}

fn scenario() -> Value {
    let snapshot = MockEngine::load("settings_default")
        .unwrap()
        .scenario_start();
    json!({"about":"Personal skills", "snapshot":snapshot,
        "queries":{"skills":[skill("K1","a","pending"),skill("K2","b","changed"),
            skill("K3","c","confirmed"),skill("K4","d","disabled")]},
        "responses":[{"match":{"action":"skills_confirm"},"response":{"request_id":"","status":"done"}},
                     {"match":{"action":"skill_set_excluded"},"response":{"request_id":"","status":"done"}}]})
}

fn connected(data: Value) -> EngineLink<MockEngine> {
    let mut link = EngineLink::new(MockEngine::from_json(&data.to_string()).unwrap());
    link.connect().unwrap();
    link
}

fn confirm(ids: &[&str], hashes: &[&str]) -> ActionRequest {
    let params = ActionParams::SkillsConfirm {
        skill_ids: ids.iter().map(|id| id.to_string()).collect(),
        sha256s: hashes.iter().map(|hash| hash.repeat(64)).collect(),
    };
    ActionRequest {
        request_id: "confirm-list".into(),
        action: params.action(),
        params,
        item_id: None,
        target: None,
        expect: Expect {
            snapshot_seq: None,
            item_version: None,
            blueprint: None,
            merge_id: None,
        },
    }
}

#[test]
fn raw_requests_cannot_mispair_hashes_or_confirm_an_ineligible_entry() {
    let mut link = connected(scenario());
    for req in [
        confirm(&[], &[]),
        confirm(&["K1", "K2"], &["a"]),
        confirm(&["K1"], &["a", "b"]),
        confirm(&["K1", "K1"], &["a", "a"]),
        confirm(&["K3"], &["c"]),
        confirm(&["K4"], &["d"]),
        confirm(&["C00001"], &["a"]),
        confirm(&["K9"], &["a"]),
    ] {
        assert_eq!(link.act(&req), Err(LinkError::InvalidAction));
    }
    assert!(link.client_mut().requests().is_empty());
}

fn with_row() -> Value {
    let mut data = scenario();
    data["snapshot"]["todo"]["fyi"] = json!([{
        "item_id":"skills:list","kind":"skills_confirm","version":7,"level":"info",
        "urgency":"fyi","created_at":0.0,"target":null,"detail":null,
        "title":{"key":"todo.skills_confirm.title"},
        "actions":[{"action":"skills_confirm","label":{"key":"action.skills_confirm.label"},
            "key":"enter","human_only":false,"needs_confirm":false,"destructive":false}]
    }]);
    data
}

#[test]
fn the_selected_order_survives_a_different_catalog_order_and_uses_the_displayed_version() {
    let mut link = connected(with_row());
    let skills = link.skills().unwrap();
    let row = link.snapshot().unwrap().todo.fyi[0].clone();
    assert!(link.client_mut().requests().is_empty());
    let mut old = row.clone();
    old.version -= 1;
    assert_eq!(
        link.confirm_skills("old".into(), Some(&old), &skills[..1]),
        Err(LinkError::InvalidAction)
    );
    let selected = [skills[1].clone(), skills[0].clone()];
    let response = link
        .confirm_skills("confirm-list".into(), Some(&row), &selected)
        .unwrap();
    assert_eq!(response.status, ActionStatus::Done);
    let mut expected = confirm(&["K2", "K1"], &["b", "a"]);
    expected.item_id = Some(row.item_id);
    expected.expect.item_version = Some(row.version);
    assert_eq!(link.client_mut().requests(), &[expected]);
    assert!(link.challenge().is_none());
}

#[test]
fn a_changed_catalog_never_substitutes_a_new_hash_or_another_skill() {
    let shown: PersonalSkill = serde_json::from_value(skill("K1", "a", "pending")).unwrap();
    for (replacement, expected) in [
        (skill("K1", "c", "changed"), LinkError::StaleSkills),
        (skill("K1", "a", "disabled"), LinkError::InvalidAction),
        (skill("K2", "a", "pending"), LinkError::InvalidAction),
    ] {
        let mut data = scenario();
        data["queries"]["skills"] = json!([replacement]);
        let mut link = connected(data);
        assert_eq!(
            link.confirm_skills("late".into(), None, std::slice::from_ref(&shown)),
            Err(expected)
        );
        assert!(link.client_mut().requests().is_empty());
    }
}

#[test]
fn malformed_catalogs_and_aliases_are_protocol_errors() {
    for issue in [
        "alias",
        "bad id",
        "missing field",
        "negative",
        "hash length",
        "long hash",
        "hash alphabet",
    ] {
        let mut data = scenario();
        let row = &mut data["queries"]["skills"][1];
        match issue {
            "alias" => row["skill_id"] = json!("K01"),
            "bad id" => row["skill_id"] = json!("C00011"),
            "missing field" => {
                row.as_object_mut().unwrap().remove("host_only_hint");
            }
            "negative" => row["size_bytes"] = json!(-1),
            "hash length" => row["sha256"] = json!("f".repeat(63)),
            "long hash" => row["sha256"] = json!("f".repeat(65)),
            _ => row["sha256"] = json!("x".repeat(64)),
        }
        let mut link = connected(data);
        assert_eq!(link.skills(), Err(LinkError::Protocol), "{issue}");
        assert!(link.snapshot().is_none());
        assert!(link.client_mut().requests().is_empty());
    }
}

#[test]
fn a_late_stale_reply_refreshes_without_replaying_an_approval() {
    let mut data = scenario();
    data["responses"][0]["response"]["status"] = json!("stale");
    let mut link = connected(data);
    let shown = link.skills().unwrap();
    let result = link
        .confirm_skills("review".into(), None, &shown[..1])
        .unwrap();
    assert_eq!(result.status, ActionStatus::Stale);
    assert!(link.writable());
    let seq = link.snapshot().unwrap().seq;
    let [sent] = link.client_mut().requests() else {
        panic!("expected one submission")
    };
    assert_eq!(sent.expect.snapshot_seq, Some(seq));
}

#[test]
fn the_review_itself_is_the_only_confirmation() {
    let mut data = scenario();
    data["responses"][0]["response"] = json!({"request_id":"","status":"needs_confirm",
        "challenge":{"challenge_id":"bad","op":"skills_confirm","human_only":false,
        "op_label":{"key":"action.skills_confirm.label"},"expires_at":1800000000.0}});
    let mut link = connected(data);
    assert_eq!(
        link.act(&confirm(&["K1"], &["a"])),
        Err(LinkError::Protocol)
    );
    assert!(link.challenge().is_none());
}

#[test]
fn exclusion_requires_the_current_skill_and_matching_envelope() {
    let mut link = connected(scenario());
    let mut req = confirm(&[], &[]);
    req.params = ActionParams::SkillSetExcluded {
        skill_id: "K1".into(),
        excluded: true,
    };
    req.action = req.params.action();
    req.target = Some(TargetRef::new(Kind::Skill, "K2").unwrap());
    assert_eq!(link.act(&req), Err(LinkError::InvalidAction));
    assert_eq!(
        link.set_skill_excluded("missing".into(), "K8", true),
        Err(LinkError::InvalidAction)
    );
    let result = link
        .set_skill_excluded("exclude".into(), "K1", true)
        .unwrap();
    assert_eq!(result.status, ActionStatus::Done);
    let [sent] = link.client_mut().requests() else {
        panic!("expected one exclusion")
    };
    assert_eq!(sent.target.as_ref().unwrap().id, "K1");
    assert_eq!(sent.params, req.params);
}

#[test]
fn settings_uses_the_matching_fyi_row_and_cannot_guess_between_two() {
    let mut link = connected(with_row());
    let selected = link.skills().unwrap();
    let result = link
        .confirm_skills("settings".into(), None, &selected[..2])
        .unwrap();
    assert_eq!(result.status, ActionStatus::Done);
    let [sent] = link.client_mut().requests() else {
        panic!("expected one approval")
    };
    assert_eq!(sent.item_id.as_deref(), Some("skills:list"));
    assert_eq!(sent.expect.item_version, Some(7));

    let mut data = with_row();
    let mut other = data["snapshot"]["todo"]["fyi"][0].clone();
    other["item_id"] = json!("skills:more");
    data["snapshot"]["todo"]["fyi"]
        .as_array_mut()
        .unwrap()
        .push(other);
    let mut link = connected(data);
    assert_eq!(
        link.confirm_skills("ambiguous".into(), None, &selected[..2]),
        Err(LinkError::InvalidAction)
    );
    assert!(link.client_mut().requests().is_empty());
}

#[test]
fn a_different_board_or_an_unrelated_skill_target_cannot_approve_a_batch() {
    for fault in [
        "wrong board",
        "wrong urgency",
        "single target",
        "extra challenge",
    ] {
        let mut data = with_row();
        let board = &mut data["snapshot"]["todo"];
        match fault {
            "wrong board" => {
                board["decide_now"] = board["fyi"].take();
                board["fyi"] = json!([]);
            }
            "wrong urgency" => board["fyi"][0]["urgency"] = json!("decide_now"),
            "single target" => board["fyi"][0]["target"] = json!({"kind":"K","id":"K1"}),
            _ => board["fyi"][0]["actions"][0]["needs_confirm"] = json!(true),
        }
        let mut link = connected(data);
        let todo = &link.snapshot().unwrap().todo;
        let row = todo
            .fyi
            .first()
            .or_else(|| todo.decide_now.first())
            .unwrap()
            .clone();
        let selected = link.skills().unwrap();
        assert_eq!(
            link.confirm_skills("bad".into(), Some(&row), &selected[..2]),
            Err(LinkError::InvalidAction),
            "{fault}"
        );
        assert!(link.client_mut().requests().is_empty());
    }
}

#[test]
fn mismatched_hashes_request_a_refresh_instead_of_mutating_the_selection() {
    let mut link = connected(scenario());
    assert_eq!(
        link.act(&confirm(&["K1", "K2"], &["b", "a"])),
        Err(LinkError::StaleSkills)
    );
    assert!(link.client_mut().requests().is_empty());
    assert_eq!(link.skills().unwrap().len(), 4);
    let mut data = scenario();
    data["queries"]["skills"] = json!({});
    assert_eq!(connected(data).skills(), Err(LinkError::Protocol));
}

#[test]
fn skill_decisions_reject_foreign_results_and_conflicting_errors() {
    for (index, exclude) in [(0_usize, false), (1, true)] {
        for issue in ["goal", "done", "accepted", "rejected", "stale"] {
            let mut data = scenario();
            let reply = &mut data["responses"][index]["response"];
            if issue == "goal" {
                reply["result"] = json!({"kind":"goal","goal_id":"G1"});
            } else {
                reply["status"] = json!(issue);
                reply["error"] = json!({"code":"refused","message":{"key":"error.refused"}});
            }
            let mut link = connected(data);
            let result = if exclude {
                link.set_skill_excluded("exclude".into(), "K1", true)
            } else {
                link.act(&confirm(&["K1"], &["a"]))
            };
            match issue {
                "rejected" | "stale" => {
                    let reply = result.unwrap();
                    let expected = if issue == "stale" {
                        ActionStatus::Stale
                    } else {
                        ActionStatus::Rejected
                    };
                    assert_eq!(reply.status, expected);
                    assert!(reply.error.is_some());
                    assert!(link.writable());
                }
                _ => {
                    assert_eq!(result, Err(LinkError::Protocol), "{exclude} {issue}");
                    assert!(link.snapshot().is_none());
                }
            }
            assert_eq!(link.client_mut().requests().len(), 1);
        }
    }
}

#[test]
fn a_confirmed_exclusion_still_cannot_return_a_goal() {
    let mut data = scenario();
    let now = data["snapshot"]["at"].as_f64().unwrap();
    data["responses"][1]["response"] = json!({"request_id":"","status":"needs_confirm",
        "challenge":{"challenge_id":"exclude","op":"skill_set_excluded","human_only":false,
            "op_label":{"key":"action.skill_set_excluded.label"},"expires_at":now + 60.0}});
    data["responses"].as_array_mut().unwrap().push(json!({
        "match":{"action":"confirm"},
        "response":{"request_id":"","status":"done","result":{"kind":"goal","goal_id":"G1"}}
    }));
    let mut link = connected(data);
    let reply = link.set_skill_excluded("ask".into(), "K1", true).unwrap();
    assert_eq!(reply.status, ActionStatus::NeedsConfirm);
    assert_eq!(
        link.confirm("exclude", "accept".into(), now),
        Err(LinkError::Protocol)
    );
    assert!(link.snapshot().is_none());
    assert!(link.challenge().is_none());
    assert_eq!(link.client_mut().requests().len(), 2);
}
