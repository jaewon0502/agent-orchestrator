//! The confirm gate (DESIGN.md §27.5 confirm flow): which requests wait for a modal, how
//! `confirm` runs the kept request, when a challenge is late, and how a request sent again with
//! the same `request_id` is answered.

use orch_contract::{
    ActionKind, ActionParams as P, ActionRequest, ActionResponse, ActionResult, ActionStatus,
    ConfirmState, Expect, LandingTarget, MessageKey, MessageRef, Scalar, SettingChange, SettingKey,
    TargetRef, ids::Kind,
};
use orch_engine::human::confirm::{
    ANSWERS_KEPT, Admit, Ask, ConfirmGate, MAX_PENDING, SPENT_KEPT, TTL_S, request_hash,
};
use std::collections::BTreeMap;

const NOW: f64 = 1_765_400_000.0;

fn request(id: &str, params: P) -> ActionRequest {
    ActionRequest {
        request_id: id.into(),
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

fn landing(id: &str) -> ActionRequest {
    request(
        id,
        P::LandingApply {
            goal_id: "G1".into(),
            target: LandingTarget::ALL[0],
            branch: None,
        },
    )
}

fn confirm(id: &str, challenge_id: &str) -> ActionRequest {
    request(
        id,
        P::Confirm {
            challenge_id: challenge_id.into(),
        },
    )
}

fn label(key: MessageKey) -> MessageRef {
    MessageRef {
        key,
        args: BTreeMap::new(),
        text_args: BTreeMap::new(),
    }
}

fn ask(id: &str) -> impl FnOnce() -> Ask + use<> {
    let challenge_id = id.to_owned();
    move || Ask {
        challenge_id,
        op_label: label(MessageKey::ActionLandingApplyLabel),
    }
}

fn no_ask() -> Ask {
    panic!("no challenge was needed")
}

fn default_state(_: &ActionRequest) -> ConfirmState {
    ConfirmState::default()
}

fn fixed_state(state: ConfirmState) -> impl FnOnce(&ActionRequest) -> ConfirmState {
    move |_| state
}

fn done(request_id: &str) -> ActionResponse {
    ActionResponse {
        request_id: request_id.into(),
        status: ActionStatus::Done,
        receipt: None,
        error: None,
        challenge: None,
        effects: vec![TargetRef::new(Kind::Goal, "G1").unwrap()],
        result: Some(ActionResult::Goal {
            goal_id: "G1".into(),
        }),
    }
}

fn answer(admit: Admit) -> ActionResponse {
    match admit {
        Admit::Answer(r) => *r,
        Admit::Run(req) => panic!("ran {:?}", req.action),
    }
}

fn error_code(r: &ActionResponse) -> &str {
    assert_eq!(r.status, ActionStatus::Rejected);
    &r.error.as_ref().unwrap().code
}

#[test]
fn a_request_without_a_modal_runs_at_once_and_its_answer_is_kept() {
    let mut gate = ConfirmGate::new();
    let req = request("r1", P::BlueprintExport {});
    assert_eq!(
        gate.admit(&req, default_state, NOW, no_ask),
        Admit::Run(Box::new(req.clone()))
    );
    let sent = gate.finish(&req, done("r1"));
    assert_eq!(sent, done("r1"));
    // Sent again: the kept answer, not a second run.
    assert_eq!(
        answer(gate.admit(&req, default_state, NOW + 1.0, no_ask)),
        sent
    );
    assert_eq!(gate.open(NOW), 0);
}

#[test]
fn an_enter_row_waits_for_confirm_which_runs_the_kept_request_once() {
    let mut gate = ConfirmGate::new();
    let req = landing("r1");
    let asked = answer(gate.admit(&req, default_state, NOW, ask("ch-1")));
    assert_eq!(asked.request_id, "r1");
    assert_eq!(asked.status, ActionStatus::NeedsConfirm);
    let challenge = asked.challenge.clone().unwrap();
    assert_eq!(challenge.challenge_id, "ch-1");
    assert_eq!(challenge.op, ActionKind::LandingApply);
    assert_eq!(
        challenge.op_label,
        label(MessageKey::ActionLandingApplyLabel)
    );
    assert!(!challenge.human_only);
    assert_eq!(challenge.expires_at, NOW + TTL_S);
    assert_eq!(gate.open(NOW), 1);

    // The same request again gets the same challenge; no second one is made.
    assert_eq!(
        answer(gate.admit(&req, default_state, NOW + 1.0, no_ask)),
        asked
    );

    let ok = confirm("r2", "ch-1");
    let before_late = NOW + TTL_S - 0.001;
    assert_eq!(
        gate.admit(&ok, default_state, before_late, no_ask),
        Admit::Run(Box::new(req))
    );
    // The run answers under the original id; the screen gets it under the confirm's.
    let sent = gate.finish(&ok, done("r1"));
    assert_eq!(sent.request_id, "r2");
    assert_eq!(sent.status, ActionStatus::Done);
    assert_eq!(gate.open(before_late), 0);
    assert_eq!(
        answer(gate.admit(&ok, default_state, before_late, no_ask)),
        sent,
        "the confirm sent again gets its answer, the action does not run twice"
    );
    let again = confirm("r3", "ch-1");
    assert_eq!(
        error_code(&answer(gate.admit(
            &again,
            default_state,
            before_late,
            no_ask
        ))),
        "confirm_expired",
        "a challenge is used once"
    );
}

#[test]
fn the_table_and_the_state_decide_the_modal() {
    let mut gate = ConfirmGate::new();
    let hint = request(
        "r1",
        P::HoldRetryHint {
            card_id: "C1".into(),
            hint: "x".into(),
        },
    );
    let asked = answer(gate.admit(&hint, default_state, NOW, ask("ch-1")));
    assert!(asked.challenge.unwrap().human_only);

    let resume = |id: &str, scope: &str| {
        request(
            id,
            P::Resume {
                scope: scope.into(),
                target: None,
            },
        )
    };
    let full = ConfirmState {
        lifts_full_stop: true,
        ..ConfirmState::default()
    };
    let asked = answer(gate.admit(&resume("r2", "all"), fixed_state(full), NOW, ask("ch-2")));
    assert!(asked.challenge.unwrap().human_only);
    let scoped = resume("r3", "goal");
    assert_eq!(
        gate.admit(&scoped, default_state, NOW, no_ask),
        Admit::Run(Box::new(scoped.clone()))
    );

    let set = |id: &str| {
        request(
            id,
            P::SettingsSet {
                key: SettingKey::ALL[0],
                value: Scalar::Int(1),
            },
        )
    };
    let weakens = ConfirmState {
        setting: SettingChange::Weakens,
        ..ConfirmState::default()
    };
    let asked = answer(gate.admit(&set("r4"), fixed_state(weakens), NOW, ask("ch-3")));
    assert!(asked.challenge.unwrap().human_only);
    // §23.3: a change that does not weaken (the default) still asks for the ordinary modal.
    let asked = answer(gate.admit(&set("r5"), default_state, NOW, ask("ch-4")));
    assert!(!asked.challenge.unwrap().human_only);
}

#[test]
fn a_challenge_is_late_at_expires_at_and_an_id_never_given_is_unknown() {
    let mut gate = ConfirmGate::new();
    answer(gate.admit(&landing("r1"), default_state, NOW, ask("ch-1")));
    assert_eq!(gate.open(NOW + TTL_S - 0.001), 1);
    assert_eq!(gate.open(NOW + TTL_S), 0);
    let late = confirm("r2", "ch-1");
    assert_eq!(
        error_code(&answer(gate.admit(
            &late,
            default_state,
            NOW + TTL_S,
            no_ask
        ))),
        "confirm_expired"
    );
    assert_eq!(gate.open(NOW), 0, "a late challenge is gone");
    let unknown = confirm("r3", "ch-9");
    let refused = answer(gate.admit(&unknown, default_state, NOW, no_ask));
    assert_eq!(error_code(&refused), "challenge_unknown");
    assert_eq!(
        refused.error.unwrap().message.key,
        MessageKey::ErrorChallengeUnknown
    );
}

#[test]
fn a_challenge_past_the_limit_drops_the_oldest() {
    let mut gate = ConfirmGate::new();
    for i in 0..=MAX_PENDING {
        let at = NOW + i as f64;
        answer(gate.admit(
            &landing(&format!("r{i}")),
            default_state,
            at,
            ask(&format!("ch-{i}")),
        ));
    }
    let at = NOW + MAX_PENDING as f64;
    assert_eq!(gate.open(at), MAX_PENDING);
    let oldest = confirm("c0", "ch-0");
    assert_eq!(
        error_code(&answer(gate.admit(&oldest, default_state, at, no_ask))),
        "confirm_expired",
        "the dropped challenge is spent, not unknown"
    );
    let next = confirm("c1", "ch-1");
    assert_eq!(
        gate.admit(&next, default_state, at, no_ask),
        Admit::Run(Box::new(landing("r1")))
    );
}

#[test]
fn same_timestamp_eviction_drops_earliest_issued_regardless_of_id_order() {
    let mut gate = ConfirmGate::new();
    answer(gate.admit(&landing("r0"), default_state, NOW, ask("zz-oldest")));
    for i in 1..=MAX_PENDING {
        answer(gate.admit(
            &landing(&format!("r{i}")),
            default_state,
            NOW,
            ask(&format!("a-{i:03}")),
        ));
    }
    assert_eq!(gate.open(NOW), MAX_PENDING);
    let oldest = confirm("c-old", "zz-oldest");
    assert_eq!(
        error_code(&answer(gate.admit(&oldest, default_state, NOW, no_ask))),
        "confirm_expired",
        "earliest issued challenge is evicted even when its id sorts last"
    );
    let second = confirm("c-second", "a-001");
    assert_eq!(
        gate.admit(&second, default_state, NOW, no_ask),
        Admit::Run(Box::new(landing("r1")))
    );
}

#[test]
fn confirm_turns_stale_when_state_now_requires_stronger_confirmation() {
    let mut gate = ConfirmGate::new();
    let set_reserve = request(
        "r1",
        P::SettingsSet {
            key: SettingKey::HumanReservePct,
            value: Scalar::Int(30),
        },
    );
    // Current reserve is 20%: setting 30% does not weaken, so an ordinary modal is issued.
    let asked = answer(gate.admit(
        &set_reserve,
        |r| {
            assert_eq!(r, &set_reserve);
            ConfirmState {
                setting: SettingChange::Neutral,
                ..ConfirmState::default()
            }
        },
        NOW,
        ask("ch-reserve"),
    ));
    assert_eq!(asked.status, ActionStatus::NeedsConfirm);
    assert!(!asked.challenge.as_ref().unwrap().human_only);

    // Before confirm arrives, reserve rises to 50%: setting 30% now weakens and needs HumanOnly.
    let ok = confirm("r2", "ch-reserve");
    let stale_reply = answer(gate.admit(
        &ok,
        |orig| {
            assert_eq!(
                orig, &set_reserve,
                "state closure receives the stored original request on confirm"
            );
            ConfirmState {
                setting: SettingChange::Weakens,
                ..ConfirmState::default()
            }
        },
        NOW + 1.0,
        no_ask,
    ));
    assert_eq!(stale_reply.request_id, "r2");
    assert_eq!(stale_reply.status, ActionStatus::Stale);
    assert!(stale_reply.challenge.is_none());
    let err = stale_reply.error.as_ref().unwrap();
    assert_eq!(err.code, "conflict");
    assert_eq!(err.message.key, MessageKey::ErrorConflict);
    assert_eq!(gate.open(NOW + 1.0), 0, "challenge is consumed");

    // Replaying the same confirm id gets the kept stale answer.
    assert_eq!(
        answer(gate.admit(
            &ok,
            |_| -> ConfirmState { panic!("kept answer should not re-evaluate state") },
            NOW + 2.0,
            no_ask
        )),
        stale_reply
    );
    // A fresh confirm for the consumed challenge reports confirm_expired.
    let retry = confirm("r3", "ch-reserve");
    assert_eq!(
        error_code(&answer(gate.admit(
            &retry,
            |_| -> ConfirmState { panic!("spent challenge should not re-evaluate state") },
            NOW + 2.0,
            no_ask
        ))),
        "confirm_expired"
    );

    // Conversely, a HumanOnly challenge still runs if the latest state only needs Enter.
    let asked_strong = answer(gate.admit(
        &request(
            "r4",
            P::SettingsSet {
                key: SettingKey::HumanReservePct,
                value: Scalar::Int(30),
            },
        ),
        fixed_state(ConfirmState {
            setting: SettingChange::Weakens,
            ..ConfirmState::default()
        }),
        NOW + 3.0,
        ask("ch-strong"),
    ));
    assert!(asked_strong.challenge.unwrap().human_only);
    let ok_strong = confirm("r5", "ch-strong");
    assert_eq!(
        gate.admit(
            &ok_strong,
            fixed_state(ConfirmState {
                setting: SettingChange::Neutral,
                ..ConfirmState::default()
            }),
            NOW + 4.0,
            no_ask,
        ),
        Admit::Run(Box::new(request(
            "r4",
            P::SettingsSet {
                key: SettingKey::HumanReservePct,
                value: Scalar::Int(30),
            },
        )))
    );
}

#[test]
fn the_same_id_with_another_request_is_refused() {
    let mut gate = ConfirmGate::new();
    let req = request("r1", P::BlueprintExport {});
    gate.admit(&req, default_state, NOW, no_ask);
    gate.finish(&req, done("r1"));
    let other = request("r1", P::Phase0Cancel {});
    let refused = answer(gate.admit(&other, default_state, NOW, no_ask));
    assert_eq!(error_code(&refused), "bad_request");
    assert_eq!(refused.request_id, "r1");
    let mut moved = request("r1", P::BlueprintExport {});
    moved.expect.snapshot_seq = Some(3);
    assert_eq!(
        error_code(&answer(gate.admit(&moved, default_state, NOW, no_ask))),
        "bad_request",
        "expect is part of the request"
    );
}

#[test]
fn only_the_newest_answers_and_spent_ids_are_kept() {
    let mut gate = ConfirmGate::new();
    for i in 0..=ANSWERS_KEPT {
        let req = request(&format!("r{i}"), P::BlueprintExport {});
        gate.admit(&req, default_state, NOW, no_ask);
        gate.finish(&req, done(&req.request_id));
    }
    // The first answer is forgotten, so its id is free again; the second is still kept.
    let first = request("r0", P::Phase0Cancel {});
    assert_eq!(
        gate.admit(&first, default_state, NOW, no_ask),
        Admit::Run(Box::new(first.clone()))
    );
    let second = request("r1", P::Phase0Cancel {});
    assert_eq!(
        error_code(&answer(gate.admit(&second, default_state, NOW, no_ask))),
        "bad_request"
    );

    let mut gate = ConfirmGate::new();
    for i in 0..=SPENT_KEPT {
        let at = NOW + i as f64 * TTL_S;
        answer(gate.admit(
            &landing(&format!("l{i}")),
            default_state,
            at,
            ask(&format!("ch-{i}")),
        ));
    }
    // Each challenge was late when the next came, and the last is late now: one more spent id
    // than the gate keeps.
    let at = NOW + (SPENT_KEPT + 1) as f64 * TTL_S;
    let forgotten = confirm("c0", "ch-0");
    assert_eq!(
        error_code(&answer(gate.admit(&forgotten, default_state, at, no_ask))),
        "challenge_unknown"
    );
    let kept = confirm("c1", "ch-1");
    assert_eq!(
        error_code(&answer(gate.admit(&kept, default_state, at, no_ask))),
        "confirm_expired"
    );
}

#[test]
fn the_hash_is_the_canonical_json_of_the_request_without_its_id() {
    let mut req = request(
        "r1",
        P::BlueprintRevise {
            text: "검색 칸을 위로".into(),
        },
    );
    req.target = Some(TargetRef::new(Kind::Goal, "G1").unwrap());
    req.expect.snapshot_seq = Some(7);
    // Python: json.dumps(request without request_id, sort_keys=True, separators=(",", ":"),
    // ensure_ascii=False), sha256 of its UTF-8 bytes.
    assert_eq!(
        request_hash(&req),
        "c8acf4a3d647584be1e68a8ffd17cac88c510bf2b957c8a7c427077905867ec9"
    );
    let mut renamed = req.clone();
    renamed.request_id = "r2".into();
    assert_eq!(request_hash(&renamed), request_hash(&req));
    let mut other = req.clone();
    other.item_id = Some("hold:C1".into());
    assert_ne!(request_hash(&other), request_hash(&req));
}
