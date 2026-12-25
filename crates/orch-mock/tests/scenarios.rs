//! The Mock engine and its scenarios (DESIGN.md §27.13, §33): every scenario plays to its end
//! through the reducer, and the screen flows it fixes hold.

use orch_client::{ClientError, EngineClient, same_major};
use orch_contract::*;
use orch_mock::{MockEngine, ScenarioError, scenario_names};

fn request(
    id: &str,
    action: ActionKind,
    item_id: Option<&str>,
    params: ActionParams,
) -> ActionRequest {
    ActionRequest {
        request_id: id.into(),
        action,
        item_id: item_id.map(Into::into),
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

/// Scenarios whose flow test acts every scripted response (each such test ends with `all_used`).
const ACTED: &[&str] = &[
    "brief_away",
    "brief_morning",
    "confirm_modal_human_only",
    "control_apply_review",
    "exit_foreground_busy",
    "feedback_applied",
    "feedback_archived",
    "hold_blocked",
    "hold_same_cause",
    "hold_three_strikes",
    "home_card_stages",
    "home_notices",
    "home_repo_changed",
    "home_single_card",
    "home_single_judge",
    "home_single_judge_accepted",
    "home_stopped",
    "m1_preview_web",
    "onboard_no_cli",
    "orch_route_skipped_login",
    "package_auto_logged",
    "package_by_hand",
    "package_request_review",
    "promote_linux",
    "promote_macos",
    "recovery_lease_lost",
    "s0_auto_one_question",
    "s0_empty_folder",
    "s0_plain_folder",
    "s0_three_questions",
    "s1_auto_hold",
    "s1_cli",
    "s1_design_failed",
    "s1_ml",
    "s1_playbook_auto",
    "s1_requirements",
    "s1_stale_confirm",
    "s1_violations",
    "s1_web",
    "s2_local_fail",
    "s2_metric_docker_down",
    "s3_arena",
    "s3_launch_hold",
    "s3_models",
    "s3_plan_facts",
    "s3_plan_failed",
    "s4_ask_ai_explain",
    "s4_gate_weakening",
    "s4_hillclimb_decision",
    "s4_one_way_review",
    "s4_premise_amendment_weaken",
    "s4_premise_review",
    "s4_proof_failed",
    "s4_recommend_unseen_vendor",
    "s5_landing_branch",
    "s5_landing_draft_pr",
    "s5_landing_main_refused_dirty",
    "s5_lesson_suggest",
    "s5_proof_web",
    "s5_requirements",
    "s5_undo",
    "s5_undo_goal",
    "s5_undo_reasons",
    "s5_auto_one_judge",
    "s5_web",
    "s6_auto_resume_lease",
    "settings_weaken_human_only",
    "skills_confirm_batch",
];

#[track_caller]
fn all_used(mock: &MockEngine) {
    assert!(
        mock.unused_responses().is_empty(),
        "responses never acted: {:?}",
        mock.unused_responses()
    );
}

/// The banner `id` has left the state: the engine sent it again with an expiry at or before that
/// event's time, and the reducer dropped it (DESIGN.md §27.6).
#[track_caller]
fn banner_gone(mock: &MockEngine, id: &str) {
    let last = mock.sent().iter().rev().find_map(|e| match &e.body {
        UxEventBody::Banner { banner } if banner.banner_id == id => Some((e.at, banner.expires_at)),
        _ => None,
    });
    assert!(
        matches!(last, Some((at, Some(t))) if t <= at),
        "{id}: last sent {last:?}"
    );
    assert!(
        mock.state().banners.iter().all(|b| b.banner_id != id),
        "{id} is still in the state"
    );
}

#[test]
fn every_scenario_plays_to_its_end_through_the_reducer() {
    let names = scenario_names().unwrap();
    assert!(names.len() >= 3, "{names:?}");
    for name in names {
        let mut mock = MockEngine::load(&name).unwrap_or_else(|e| panic!("{name}: {e}"));
        // The start is a snapshot the engine could send: none of its banners has expired by its
        // own time (DESIGN.md §27.6, the engine builds it with the reducer's rule).
        let start = mock.scenario_start();
        let mut pruned = start.clone();
        prune_expired_banners(&mut pruned, start.at);
        assert_eq!(
            pruned.banners, start.banners,
            "{name}: an expired banner at the start"
        );
        mock.play_to_end().unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(mock.finished(), "{name}");
        mock.check_responses()
            .unwrap_or_else(|e| panic!("{name}: responses: {e}"));
        // The state the Mock holds is the start snapshot plus every sent event.
        let replayed = reduce_all(&mock.scenario_start(), mock.sent())
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(&replayed, mock.state(), "{name}");
        match mock.hello() {
            Ok(v) => assert_eq!(v, mock.state().contract_version, "{name}: hello"),
            Err(ClientError::Offline(_)) => {
                assert!(mock.snapshot().is_err(), "{name}: offline for hello only")
            }
            Err(e) => panic!("{name}: hello: {e}"),
        }
        // Checking the responses does not move the engine, and starts after the whole script
        // even when the clock has not got there.
        let fresh = MockEngine::load(&name).unwrap();
        let before = fresh.state().clone();
        fresh
            .check_responses()
            .unwrap_or_else(|e| panic!("{name}: responses from the start: {e}"));
        assert_eq!(fresh.state(), &before, "{name}");
        // A scenario with scripted responses has a flow test that acts every one of them.
        if !fresh.unused_responses().is_empty() {
            assert!(
                ACTED.contains(&name.as_str()),
                "{name}: no flow test acts its responses"
            );
        }
        assert!(
            same_major(&mock.state().contract_version, CONTRACT_VERSION),
            "{name}: contract_version {} against {CONTRACT_VERSION}",
            mock.state().contract_version
        );
    }
}

#[test]
fn every_display_text_in_the_scenarios_is_terminal_safe_as_written() {
    // Decoding strips terminal controls from a `DisplayText` without an error (DESIGN.md §27.2),
    // so a scenario holding one would show the screens other text than its file says. Each
    // scenario writes its texts as the screens get them.
    fn walk(v: &serde_json::Value, at: &str, n: &mut usize) {
        match v {
            serde_json::Value::Object(m) => {
                if let (Some(serde_json::Value::String(text)), true, true) = (
                    m.get("text"),
                    m.contains_key("origin"),
                    m.contains_key("tainted"),
                ) {
                    *n += 1;
                    assert!(
                        orch_contract::text::is_terminal_safe(text),
                        "{at}: {text:?} holds a terminal control character"
                    );
                }
                for (k, v) in m {
                    walk(v, &format!("{at}/{k}"), n);
                }
            }
            serde_json::Value::Array(a) => {
                for (i, v) in a.iter().enumerate() {
                    walk(v, &format!("{at}/{i}"), n);
                }
            }
            _ => {}
        }
    }
    let mut n = 0;
    for name in scenario_names().unwrap() {
        let path = orch_mock::scenario_dir().join(format!("{name}.json"));
        let text = std::fs::read_to_string(&path).unwrap();
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        walk(&v, &name, &mut n);
    }
    assert!(n > 1000, "the scan found only {n} display texts");
}

#[test]
fn every_scripted_answer_asks_for_the_confirmation_of_the_contract_table() {
    // §27.5 '사람 확인', §31 I2: an action the Mock runs as sent needs no modal by
    // `ActionParams::confirm_need`, and one it answers `needs_confirm` needs that modal, the
    // human-only one exactly when its challenge says so. The state a request meets comes from
    // the item it was sent from; what a `settings_set` does to the value in force may be any.
    fn need(r: &serde_json::Value) -> Option<ConfirmNeed> {
        match r["status"].as_str()? {
            "done" | "accepted" => Some(ConfirmNeed::None),
            "needs_confirm" => Some(if r["challenge"]["human_only"].as_bool()? {
                ConfirmNeed::HumanOnly
            } else {
                ConfirmNeed::Enter
            }),
            _ => None, // A refusal or a stale answer runs nothing.
        }
    }
    /// The params of `m`. `match.params` may leave out what a person types; each missing key
    /// gets the first placeholder that decodes, which no row of the table reads.
    fn params_of(m: &serde_json::Value) -> ActionParams {
        use serde_json::Value as V;
        let mut params = m["params"].as_object().cloned().unwrap_or_default();
        params.insert("kind".into(), m["action"].clone());
        let decode = |p: &serde_json::Map<String, V>| {
            serde_json::from_value::<ActionParams>(V::Object(p.clone())).map_err(|e| e.to_string())
        };
        loop {
            let err = match decode(&params) {
                Ok(p) => return p,
                Err(e) => e,
            };
            let field = err
                .split("missing field `")
                .nth(1)
                .and_then(|s| s.split('`').next())
                .unwrap_or_else(|| panic!("{m}: {err}"))
                .to_owned();
            let missing = format!("missing field `{field}`");
            let mut placeholders = vec![V::Null, V::from(""), V::from(0), V::Array(vec![])];
            let mut i = 0;
            loop {
                let v = placeholders.get(i).cloned();
                params.insert(field.clone(), v.unwrap_or_else(|| panic!("{m}: {field}")));
                match decode(&params) {
                    Ok(_) => break,
                    Err(e) if e.contains("missing field `") && !e.contains(&missing) => break,
                    Err(e) => {
                        // An enum: its first variant.
                        let first = e.split("expected one of `").nth(1);
                        if let Some(v) = first.and_then(|s| s.split('`').next()) {
                            placeholders.push(V::from(v));
                        }
                        i += 1;
                    }
                }
            }
        }
    }
    let (mut checked, mut modals, mut raised) = (0, 0, 0);
    for name in scenario_names().unwrap() {
        let path = orch_mock::scenario_dir().join(format!("{name}.json"));
        let text = std::fs::read_to_string(&path).unwrap();
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        for r in v["responses"].as_array().into_iter().flatten() {
            let m = &r["match"];
            let Some(got) = need(&r["response"]) else {
                continue;
            };
            let p = params_of(m);
            let item = m["item_id"].as_str().unwrap_or("");
            let state = ConfirmState {
                lifts_full_stop: item.starts_with("resume_all:")
                    || p.action() == ActionKind::Resume && m["params"]["scope"] == "repo",
                releases_one_way_hold: item.starts_with("unhold:"),
                setting: SettingChange::Neutral,
            };
            let allowed: Vec<ConfirmNeed> = [SettingChange::Neutral, SettingChange::Weakens]
                .into_iter()
                .map(|setting| p.confirm_need(ConfirmState { setting, ..state }))
                .collect();
            assert!(
                allowed.contains(&got),
                "{name}: {m} is answered {got:?}, the table allows {allowed:?}"
            );
            checked += 1;
            modals += usize::from(got != ConfirmNeed::None);
            raised += usize::from(got > p.confirm_need(ConfirmState::default()));
        }
    }
    assert!(
        checked >= 100 && modals >= 25 && raised >= 5,
        "checked {checked}, modals {modals}, raised by the state {raised}"
    );
}

#[test]
fn a_proof_failed_row_names_its_bundle_exactly_when_it_offers_a_rerun_or_a_fix() {
    // §27.4 `TodoItem.proof`: the engine fills it on the `proof_failed` rows that carry
    // `proof_rerun` or `proof_fix_card`, naming a bundle of the row's own goal and milestone, and
    // the screen sends those actions with that bundle. Read from the files, so the start
    // snapshot, the script and every scripted response's events are all seen.
    use serde_json::Value;
    use std::collections::{BTreeMap, BTreeSet};
    fn walk<'v>(v: &'v Value, out: &mut Vec<&'v serde_json::Map<String, Value>>) {
        match v {
            Value::Object(m) => {
                out.push(m);
                m.values().for_each(|x| walk(x, out));
            }
            Value::Array(a) => a.iter().for_each(|x| walk(x, out)),
            _ => {}
        }
    }
    fn s<'v>(m: &'v serde_json::Map<String, Value>, k: &str) -> Option<&'v str> {
        m.get(k).and_then(Value::as_str)
    }
    let (mut rows, mut answers) = (0, 0);
    for name in scenario_names().unwrap() {
        let path = orch_mock::scenario_dir().join(format!("{name}.json"));
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let resolved_version = MockEngine::load(&name)
            .unwrap()
            .state()
            .contract_version
            .clone();
        let mut objects = Vec::new();
        walk(&v, &mut objects);
        // Every bundle the scenario announces: `proof_ready` events and `ProofBundle` answers.
        let bundles: BTreeSet<(&str, &str, &str)> = objects
            .iter()
            .filter_map(|m| Some((s(m, "goal_id")?, s(m, "milestone")?, s(m, "bundle_id")?)))
            .collect();
        let mut named: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        // The to-do rows (`TodoItem`): a request or a `todo_removed` also names an item.
        let todo = |m: &&&serde_json::Map<String, Value>| {
            ["item_id", "version", "actions"]
                .iter()
                .all(|k| m.contains_key(*k))
        };
        for m in objects.iter().filter(todo) {
            if s(m, "kind") != Some("proof_failed") {
                assert!(
                    !m.contains_key("proof"),
                    "{name}: a {:?} row with a proof ref",
                    m["kind"]
                );
                continue;
            }
            rows += 1;
            let item = s(m, "item_id").unwrap();
            let acts = m["actions"].as_array().unwrap().iter().filter(|a| {
                matches!(
                    s(a.as_object().unwrap(), "action"),
                    Some("proof_rerun" | "proof_fix_card")
                )
            });
            let proof = m.get("proof").and_then(Value::as_object);
            assert_eq!(
                acts.count() > 0,
                proof.is_some(),
                "{name}: {item} has a proof ref exactly when it offers r or Enter on its bundle"
            );
            let Some(proof) = proof else {
                assert!(
                    !m.contains_key("proof"),
                    "{name}: {item} must omit the `proof` key rather than writing null"
                );
                continue;
            };
            // §27.1 '판 고정 뒤 더한 칸': `proof` is only sent when the connection's contract
            // version matches `CONTRACT_VERSION` (not merely `same_major`).
            assert_eq!(
                resolved_version, CONTRACT_VERSION,
                "{name}: {item} carries a proof ref while advertising {resolved_version} instead of {CONTRACT_VERSION}"
            );
            let goal = s(m["target"].as_object().unwrap(), "id").unwrap();
            let (milestone, bundle) = (
                s(proof, "milestone").unwrap(),
                s(proof, "bundle_id").unwrap(),
            );
            assert!(
                bundles.contains(&(goal, milestone, bundle)),
                "{name}: {item} names {bundle} ({milestone}), not a bundle of {goal}"
            );
            if let Some(title) = m["title"]["args"].get("milestone") {
                assert_eq!(
                    title, milestone,
                    "{name}: {item}: the title counts another milestone"
                );
            }
            named.entry(item).or_default().insert(bundle);
        }
        for r in v["responses"].as_array().into_iter().flatten() {
            let m = r["match"].as_object().unwrap();
            if !matches!(s(m, "action"), Some("proof_rerun" | "proof_fix_card")) {
                continue;
            }
            answers += 1;
            let (item, bundle) = (s(m, "item_id").unwrap(), m["params"]["bundle_id"].as_str());
            assert!(
                bundle.is_some_and(|b| named.get(item).is_some_and(|n| n.contains(b))),
                "{name}: a scripted {:?} for {item} names {bundle:?}, not a bundle its rows name",
                m["action"]
            );
        }
    }
    assert!(
        rows >= 3 && answers >= 2,
        "{rows} proof_failed rows, {answers} answers"
    );
}

#[test]
fn mismatched_contract_version_scenarios_omit_proof_key_in_snapshot_and_events() {
    // §27.1 '판 고정 뒤 더한 칸': when a connection's `contract_version` differs from
    // `CONTRACT_VERSION`, neither serialized `snapshot()` nor serialized `todo_upsert` events
    // may carry the `proof` key at all.
    let mut mismatched = 0usize;
    let mut upserts = 0usize;
    let mut snapshot_rows = 0usize;
    let mut saw_brief_away_proof_failed = false;
    let mut saw_old_control_apply = false;
    for name in scenario_names().unwrap() {
        let mut mock = MockEngine::load(&name).unwrap();
        mock.play_to_end().unwrap();
        let Ok(hello) = mock.hello() else { continue };
        let snap = mock.snapshot().unwrap();
        assert_eq!(hello, snap.contract_version, "{name}: hello vs snapshot");
        if hello == CONTRACT_VERSION {
            continue;
        }
        mismatched += 1;
        let snap_v = serde_json::to_value(&snap).unwrap();
        for list in ["decide_now", "fyi"] {
            for row in snap_v["todo"][list].as_array().unwrap() {
                snapshot_rows += 1;
                let obj = row.as_object().unwrap();
                assert!(
                    !obj.contains_key("proof"),
                    "{name} ({hello}): snapshot todo.{list} must omit `proof`"
                );
                assert!(
                    !obj.contains_key("control_apply"),
                    "{name} ({hello}): snapshot todo.{list} must omit `control_apply`"
                );
                if name == "control_apply_old_engine"
                    && obj.get("kind").and_then(|k| k.as_str()) == Some("control_apply")
                {
                    saw_old_control_apply = true;
                }
                if name == "brief_away"
                    && obj.get("kind").and_then(|k| k.as_str()) == Some("proof_failed")
                {
                    saw_brief_away_proof_failed = true;
                }
            }
        }
        for event in mock.sent() {
            if matches!(event.body, UxEventBody::TodoUpsert { .. }) {
                upserts += 1;
                let ev_v = serde_json::to_value(event).unwrap();
                let obj = ev_v["body"]["item"].as_object().unwrap();
                assert!(
                    !obj.contains_key("proof") && !obj.contains_key("control_apply"),
                    "{name} ({hello}): todo_upsert must omit `proof` and `control_apply`"
                );
            }
        }
    }
    assert!(mismatched > 0 && upserts > 0 && snapshot_rows > 0);
    assert!(
        saw_brief_away_proof_failed,
        "expected brief_away (older contract_version) to exercise a proof_failed row without `proof`"
    );
    assert!(
        saw_old_control_apply,
        "expected control_apply_old_engine to exercise a control_apply row without its plan"
    );
}

#[test]
fn card_facts_and_the_worker_limit_appear_only_at_the_current_contract_version() {
    // §27.1 '판 고정 뒤 더한 칸' for the keys of note 20261224-card-facts.md, read from the files so
    // that every snapshot, event and answer is seen: a scenario of an older engine has none of
    // them, nor a settings row an older screen cannot read.
    use serde_json::Value;
    fn keys(v: &Value, out: &mut Vec<&'static str>) {
        const ADDED: [&str; 5] = [
            "hold_reason",
            "retry_at",
            "stall",
            "failed_tests_left_out",
            "stalled",
        ];
        match v {
            Value::Object(m) => {
                out.extend(ADDED.into_iter().filter(|k| m.contains_key(*k)));
                if m.get("key").and_then(Value::as_str) == Some("memory.max_workers") {
                    out.push("memory.max_workers");
                }
                m.values().for_each(|x| keys(x, out));
            }
            Value::Array(a) => a.iter().for_each(|x| keys(x, out)),
            _ => {}
        }
    }
    let mut seen = std::collections::BTreeSet::new();
    for name in scenario_names().unwrap() {
        let path = orch_mock::scenario_dir().join(format!("{name}.json"));
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let mut found = Vec::new();
        keys(&v, &mut found);
        let version = MockEngine::load(&name)
            .unwrap()
            .state()
            .contract_version
            .clone();
        assert!(
            found.is_empty() || version == CONTRACT_VERSION,
            "{name} ({version}): {found:?}"
        );
        seen.extend(found);
    }
    let want = [
        "failed_tests_left_out",
        "hold_reason",
        "memory.max_workers",
        "retry_at",
        "stall",
    ];
    assert!(
        seen.iter().copied().eq(want),
        "every key is shown by a scenario: {seen:?}"
    );
}

/// Every card row of every scenario: the start, each event and each scripted answer's events.
fn every_card_row() -> Vec<(String, CardRow)> {
    use serde_json::Value;
    fn walk(name: &str, v: &Value, out: &mut Vec<(String, CardRow)>) {
        match v {
            Value::Object(m) => {
                if m.contains_key("lineage_name") && m.contains_key("playbook") {
                    let row = serde_json::from_value(v.clone())
                        .unwrap_or_else(|e| panic!("{name}: {e}: {v}"));
                    out.push((name.to_owned(), row));
                }
                m.values().for_each(|x| walk(name, x, out));
            }
            Value::Array(a) => a.iter().for_each(|x| walk(name, x, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    for name in scenario_names().unwrap() {
        let path = orch_mock::scenario_dir().join(format!("{name}.json"));
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        walk(&name, &v, &mut out);
    }
    out
}

#[test]
fn a_card_with_no_worker_on_it_says_its_step() {
    // §26.2: the engine names the step of every card it checks, judges or merges itself.
    use CardState::{Checking, Judging, Merging, Queued, RedCheck, WaitingEnv};
    for (name, c) in every_card_row() {
        if matches!(
            c.state,
            Checking | RedCheck | Judging | Queued | Merging | WaitingEnv
        ) {
            let stage = c.activity.and_then(|line| line.stage);
            assert!(stage.is_some(), "{name} {}: {:?}", c.card_id, c.state);
        }
    }
}

#[test]
fn a_card_that_does_not_move_says_why_with_the_engines_own_facts() {
    // §27.3 `StallReason`: the class is the one of the reason, the reason names a card exactly
    // when it is about one, and the stored facts stand beside the reason that needs them.
    let rows = every_card_row();
    let (mut stalled, mut reasons) = (0, 0);
    for (name, c) in &rows {
        let at = format!("{name} {}", c.card_id);
        if let Some(text) = &c.hold_reason {
            reasons += 1;
            assert!(c.hold.is_some(), "{at}: a hold reason without a hold");
            assert!(
                text.origin == TextOrigin::Worker && text.tainted,
                "{at}: the reason may quote a worker or a test"
            );
            assert!(
                (1..=CardRow::HOLD_REASON_MAX_CHARS).contains(&text.text.chars().count()),
                "{at}: {}",
                text.text
            );
        }
        let Some(stall) = &c.stall else { continue };
        stalled += 1;
        assert_eq!(
            Some(&stall.class),
            stall.reason.class().as_ref(),
            "{at}: {stall:?}"
        );
        assert_eq!(
            stall.blocked_by.is_some(),
            stall.reason.names_a_card(),
            "{at}: {stall:?}"
        );
        if let Some(other) = &stall.blocked_by {
            assert!(
                other != &c.card_id && rows.iter().any(|(n, o)| n == name && &o.card_id == other),
                "{at}: waits for {other}, no card of the scenario"
            );
        }
        if stall.reason == StallCode::RetryAt {
            assert!(c.retry_at.is_some(), "{at}: tried again at no time");
        }
        assert!(
            !matches!(
                c.state,
                CardState::Merged | CardState::Cancelled | CardState::Running
            ),
            "{at}: a {:?} card has no reason to wait",
            c.state
        );
    }
    let (mut limited, mut later) = (0, 0);
    for name in scenario_names().unwrap() {
        let states = states_of(&name);
        for st in &states {
            // The lowest worker limit is 1, so a card waits for it only while a worker runs.
            let waits = |c: &&CardRow| {
                c.stall
                    .as_ref()
                    .is_some_and(|s| s.reason == StallCode::WorkerLimit)
            };
            if let Some(c) = st.cards.iter().find(waits) {
                limited += 1;
                assert!(
                    st.counters.running >= 1,
                    "{name} seq {}: {} waits for the worker limit and nothing runs",
                    st.seq,
                    c.card_id
                );
            }
        }
        // A time already past keeps no card back, so the engine does not send it.
        for (c, at) in states[0]
            .cards
            .iter()
            .filter_map(|c| c.retry_at.map(|t| (c, t)))
        {
            later += 1;
            assert!(at > states[0].at, "{name} {}: {at} is past", c.card_id);
        }
    }
    assert!(limited >= 1 && later >= 1, "{limited} {later}");
    assert!(stalled >= 6 && reasons >= 1, "{stalled} {reasons}");
}

#[test]
fn home_card_facts_shows_the_facts_and_drops_the_reason_when_the_card_moves() {
    let mut mock = MockEngine::load("home_card_facts").unwrap();
    let why = |m: &MockEngine| -> Vec<(String, Option<String>)> {
        m.state()
            .cards
            .iter()
            .filter(|c| c.stall.is_some())
            .map(|c| {
                let s = c.stall.clone().unwrap();
                let line = format!("{}:{}", s.class.as_str(), s.reason.as_str());
                (format!("{} {line}", c.card_id), s.blocked_by)
            })
            .collect()
    };
    let line = |s: &str, by: Option<&str>| (s.to_owned(), by.map(str::to_owned));
    assert_eq!(
        why(&mock),
        [
            // A pinned test card merges with its build, which is held.
            line("C00013 order:awaits_build", Some("C00014")),
            line("C00014 implementation:held_strikes", None),
            line("C00015 order:dependency", Some("C00014")),
            line("C00016 environment:retry_at", None),
            line("C00019 order:dependency", Some("C00018")),
            line("C00017 person:worker_limit", None),
        ]
    );
    // The person allows one worker, and one runs.
    let running = |m: &MockEngine| -> Vec<String> {
        let on = |c: &&CardRow| c.state == CardState::Running;
        let ids: Vec<String> = m
            .state()
            .cards
            .iter()
            .filter(on)
            .map(|c| c.card_id.clone())
            .collect();
        let o = &m.state().orchestration;
        let n = ids.len() as i64;
        assert_eq!(
            (
                m.state().counters.running,
                o.workers_by_model.iter().map(|w| w.running).sum::<i64>(),
                o.roles.iter().map(|r| r.running_attempts).sum::<i64>(),
            ),
            (n, n, n),
            "the counts follow the cards"
        );
        ids
    };
    assert_eq!(running(&mock), ["C00018"]);
    let retry = |m: &MockEngine| m.state().cards.iter().find_map(|c| c.retry_at);
    assert_eq!(retry(&mock).map(|t| t - mock.now()), Some(90.0));
    let d: FailureDiagnosis = serde_json::from_value(
        mock.query("diagnosis", &serde_json::json!({"card_id": "C00014"}))
            .unwrap(),
    )
    .unwrap();
    let last = d.attempts.last().unwrap();
    assert_eq!(
        (last.failed_tests.len(), last.failed_tests_left_out),
        (AttemptBrief::FAILED_TESTS_MAX, Some(3))
    );
    let waiting = why(&mock);
    let on_it = line("C00015 order:dependency", Some("C00014"));
    assert_eq!(
        d.blocked_dependents,
        waiting.iter().filter(|w| **w == on_it).count() as i64,
        "only the waiting card depends on it: a ready card waits for no other"
    );
    mock.play_to_end().unwrap();
    let started = mock
        .state()
        .cards
        .iter()
        .find(|c| c.card_id == "C00017")
        .unwrap();
    assert_eq!(
        (started.state, &started.stall),
        (CardState::Running, &None),
        "the worker before it is done"
    );
    assert_eq!(running(&mock), ["C00017"], "still one worker");
    assert_eq!(why(&mock).len(), 5);
}

#[test]
fn a_control_apply_row_carries_its_plan_exactly_when_it_offers_the_apply() {
    // §27.4 `TodoItem.control_apply`: the engine fills it on the `control_apply` rows that carry
    // the `control_apply` action, with the hash of the plan whose changes the row shows, and the
    // screen sends `control_apply{plan_hash}` with that hash. Read from the files, so the start
    // snapshot and every scripted response's events are seen.
    use serde_json::Value;
    use std::collections::{BTreeMap, BTreeSet};
    fn walk<'v>(v: &'v Value, out: &mut Vec<&'v serde_json::Map<String, Value>>) {
        match v {
            Value::Object(m) => {
                out.push(m);
                m.values().for_each(|x| walk(x, out));
            }
            Value::Array(a) => a.iter().for_each(|x| walk(x, out)),
            _ => {}
        }
    }
    let hex = |h: &str| {
        h.len() == 64
            && h.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    };
    let (mut rows, mut answers) = (0, 0);
    for name in scenario_names().unwrap() {
        let path = orch_mock::scenario_dir().join(format!("{name}.json"));
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let resolved = MockEngine::load(&name)
            .unwrap()
            .state()
            .contract_version
            .clone();
        let mut objects = Vec::new();
        walk(&v, &mut objects);
        let mut plans: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        let todo = |m: &&&serde_json::Map<String, Value>| {
            ["item_id", "version", "actions"]
                .iter()
                .all(|k| m.contains_key(*k))
        };
        for m in objects.iter().filter(todo) {
            let kind = m["kind"].as_str();
            if kind != Some("control_apply") {
                assert!(
                    !m.contains_key("control_apply"),
                    "{name}: a {kind:?} row with a control_apply ref"
                );
                continue;
            }
            rows += 1;
            let item = m["item_id"].as_str().unwrap();
            let applies = m["actions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|a| a["action"].as_str() == Some("control_apply"));
            let plan = m.get("control_apply");
            assert!(
                !plan.is_some_and(Value::is_null),
                "{name}: {item} must omit `control_apply` rather than writing null"
            );
            // §27.1 '판 고정 뒤 더한 칸': only a connection of this contract version gets it.
            assert_eq!(
                plan.is_some(),
                applies && resolved == CONTRACT_VERSION,
                "{name}: {item} carries its plan exactly when it offers the apply at {resolved}"
            );
            let Some(plan) = plan else { continue };
            let hash = plan["plan_hash"].as_str().unwrap();
            assert!(hex(hash), "{name}: {item}: {hash} is not a plan hash");
            assert!(
                !m["detail"].is_null(),
                "{name}: {item} shows the changes its plan applies"
            );
            plans.entry(item).or_default().insert(hash);
        }
        for r in v["responses"].as_array().into_iter().flatten() {
            let m = r["match"].as_object().unwrap();
            if m.get("action").and_then(Value::as_str) != Some("control_apply") {
                continue;
            }
            answers += 1;
            let item = m["item_id"].as_str().unwrap();
            let hash = m["params"]["plan_hash"].as_str();
            assert!(
                hash.is_some_and(|h| plans.get(item).is_some_and(|p| p.contains(h))),
                "{name}: a scripted control_apply for {item} names {hash:?}, not a plan its rows carry"
            );
        }
    }
    assert!(
        rows >= 3 && answers >= 2,
        "{rows} control_apply rows, {answers} answers"
    );
}

#[test]
fn control_apply_review_sends_the_rows_plan_and_asks_again_after_a_conflict() {
    // §27.4 `control_apply`, §27.5: Enter sends `control_apply{plan_hash}` from the row, the
    // human-only modal follows, and a file changed after the confirmation is a `conflict` that
    // applies nothing and shows the new changes for a new confirmation.
    let mut mock = MockEngine::load("control_apply_review").unwrap();
    assert_eq!(mock.hello().unwrap(), CONTRACT_VERSION);
    let start = mock.snapshot().unwrap();
    let row = start.todo.decide_now[0].clone();
    assert_eq!((row.kind, row.version), (TodoKind::ControlApply, 1));
    let enter = &row.actions[0];
    assert_eq!(
        (enter.key.as_str(), enter.action, enter.human_only),
        ("enter", Some(ActionKind::ControlApply), true)
    );
    let send = |mock: &mut MockEngine, id: &str, row: &TodoItem| {
        let plan = row.control_apply.as_ref().expect("the row's plan");
        mock.act(&request(
            id,
            ActionKind::ControlApply,
            Some(&row.item_id),
            ActionParams::ControlApply {
                plan_hash: plan.plan_hash.clone(),
            },
        ))
        .unwrap()
    };
    let confirm = |mock: &mut MockEngine, id: &str, r: ActionResponse| {
        assert_eq!(r.status, ActionStatus::NeedsConfirm);
        let challenge = r.challenge.unwrap();
        assert!(challenge.human_only && challenge.op == ActionKind::ControlApply);
        mock.act(&request(
            id,
            ActionKind::Confirm,
            None,
            ActionParams::Confirm {
                challenge_id: challenge.challenge_id,
            },
        ))
        .unwrap()
    };

    let asked = send(&mut mock, "a1", &row);
    assert!(
        mock.events(start.seq).unwrap().is_empty(),
        "nothing before the confirmation"
    );
    let refused = confirm(&mut mock, "a2", asked);
    assert_eq!(
        (
            refused.status,
            refused.error.as_ref().map(|e| e.code.as_str())
        ),
        (ActionStatus::Rejected, Some("conflict"))
    );
    let again = mock.state().todo.decide_now[0].clone();
    assert_eq!(
        (again.item_id.as_str(), again.version),
        ("control_apply", 2)
    );
    assert_ne!(again.control_apply, row.control_apply, "a new plan");
    assert_ne!(again.detail, row.detail, "its changes shown again");
    assert_eq!(mock.state().modes, start.modes, "nothing applied");

    let asked = send(&mut mock, "a3", &again);
    let done = confirm(&mut mock, "a4", asked);
    assert_eq!(done.status, ActionStatus::Done);
    let end = mock.state();
    assert!(end.todo.decide_now.is_empty());
    assert_eq!(end.modes.human_reserve_pct, 30);
    all_used(&mock);
}

#[test]
fn home_quota_levels_shows_exact_lower_bound_and_unknown_and_moves_with_the_clock() {
    let mut mock = MockEngine::load("home_quota_levels").unwrap();
    let knowledge = |m: &MockEngine| -> Vec<(String, QuotaKnowledge)> {
        m.state()
            .limits
            .iter()
            .map(|r| (r.account.clone(), r.knowledge))
            .collect()
    };
    let start = mock.snapshot().unwrap();
    assert_eq!(
        knowledge(&mock),
        [
            ("acct-a".into(), QuotaKnowledge::Exact),
            ("acct-b".into(), QuotaKnowledge::LowerBound),
            ("acct-c".into(), QuotaKnowledge::Unknown),
        ]
    );
    let c = &start.limits[2];
    assert_eq!((c.window.as_deref(), c.concurrency_cap), (None, Some(1)));
    assert_eq!(c.source, QuotaSource::None);
    assert_eq!(start.limits[0].used_pct, Some(42.0));

    // 300 s old at the start: still exact at +1500, a lower bound past 30 minutes.
    mock.advance(1500.0).unwrap();
    assert_eq!(knowledge(&mock)[0].1, QuotaKnowledge::Exact);
    let before = mock.sent().len();
    mock.advance(1.0).unwrap();
    assert_eq!(knowledge(&mock)[0].1, QuotaKnowledge::LowerBound);
    let upserts: Vec<_> = mock.sent()[before..]
        .iter()
        .filter_map(|e| match &e.body {
            UxEventBody::LimitUpsert { limit } => Some(limit.account.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(upserts, ["acct-a"], "only the row whose derivation changed");

    // acct-b resets an hour after the start: then it is unknown.
    mock.advance(3600.0).unwrap();
    assert_eq!(knowledge(&mock)[1].1, QuotaKnowledge::Unknown);
    assert_eq!(
        limits::safety_from_knowledge(&mock.state().limits[1]),
        Some(LimitSafety::Unknown)
    );

    // A client that follows the events sees the same rows.
    let mut seen = start;
    for e in mock.events(seen.seq).unwrap() {
        seen = reduce(&seen, &e).unwrap();
    }
    assert_eq!(seen.limits, mock.state().limits);
}

#[test]
fn confirm_modal_human_only_needs_the_challenge_then_resumes() {
    let mut mock = MockEngine::load("confirm_modal_human_only").unwrap();
    let start = mock.snapshot().unwrap();
    assert_eq!(start.engine.state, EngineState::Paused);
    let item = &start.todo.decide_now[0];
    let spec = &item.actions[0];
    assert!(spec.human_only && spec.needs_confirm);

    let resume = request(
        "r1",
        ActionKind::Resume,
        Some(&item.item_id),
        ActionParams::Resume {
            scope: "all".into(),
            target: None,
        },
    );
    let first = mock.act(&resume).unwrap();
    assert_eq!(first.request_id, "r1");
    assert_eq!(first.status, ActionStatus::NeedsConfirm);
    let challenge = first.challenge.unwrap();
    assert!(challenge.human_only);
    assert_eq!(challenge.op, ActionKind::Resume);
    assert!(
        mock.events(start.seq).unwrap().is_empty(),
        "nothing happens before confirm"
    );

    let confirm = request(
        "r2",
        ActionKind::Confirm,
        None,
        ActionParams::Confirm {
            challenge_id: challenge.challenge_id,
        },
    );
    let done = mock.act(&confirm).unwrap();
    assert_eq!(
        (done.request_id.as_str(), done.status),
        ("r2", ActionStatus::Done)
    );
    let mut seen = start;
    for e in mock.events(seen.seq).unwrap() {
        seen = reduce(&seen, &e).unwrap();
    }
    assert_eq!(seen.engine.state, EngineState::Running);
    assert!(seen.engine.stops.is_empty());
    assert!(seen.todo.decide_now.is_empty());

    // A challenge answers once: a second confirm is expired (DESIGN.md §27.5).
    let again = mock.act(&confirm).unwrap();
    assert_eq!(again.status, ActionStatus::Rejected);
    let err = again.error.unwrap();
    assert_eq!(
        (err.code.as_str(), err.message.key),
        ("confirm_expired", MessageKey::ErrorConfirmExpired)
    );
    assert_eq!(mock.requests().len(), 3);
    all_used(&mock);
}

#[test]
fn confirm_answers_only_an_open_challenge_before_it_expires() {
    let confirm = |id: &str, challenge: &str| {
        request(
            id,
            ActionKind::Confirm,
            None,
            ActionParams::Confirm {
                challenge_id: challenge.into(),
            },
        )
    };
    let resume = request(
        "r",
        ActionKind::Resume,
        Some("resume_all:all"),
        ActionParams::Resume {
            scope: "all".into(),
            target: None,
        },
    );
    // An id the Mock never gave.
    let mut mock = MockEngine::load("confirm_modal_human_only").unwrap();
    let r = mock.act(&confirm("c0", "ch-1")).unwrap();
    let err = r.error.unwrap();
    assert_eq!(
        (r.status, err.code.as_str(), err.message.key),
        (
            ActionStatus::Rejected,
            "challenge_unknown",
            MessageKey::ErrorChallengeUnknown
        )
    );
    // Too late: nothing happens, and the scripted confirm answer stays unused.
    let challenge = mock.act(&resume).unwrap().challenge.unwrap();
    let wait = challenge.expires_at - mock.now() + 1.0;
    mock.advance(wait).unwrap();
    let seq = mock.state().seq;
    let r = mock.act(&confirm("c1", &challenge.challenge_id)).unwrap();
    assert_eq!(r.error.unwrap().code, "confirm_expired");
    assert_eq!(mock.state().seq, seq);
    assert_eq!(mock.unused_responses(), [1]);
}

#[test]
fn a_response_that_names_params_answers_only_those_params() {
    // s0_three_questions answers q1 with choice 1; another choice for q1, or a question it does
    // not have, is refused and leaves the answers unused.
    let mut mock = MockEngine::load("s0_three_questions").unwrap();
    mock.play_to_end().unwrap();
    for wrong in [
        answer("w1", "q1", AnswerChoice::Opt2, None),
        answer("w2", "q9", AnswerChoice::Opt1, None),
    ] {
        let r = mock.act(&wrong).unwrap();
        assert_eq!(r.error.unwrap().message.key, MessageKey::ErrorRefused);
    }
    assert_eq!(mock.unused_responses(), [0, 1, 2, 3]);
    let r = mock
        .act(&answer("a", "q1", AnswerChoice::Opt1, None))
        .unwrap();
    assert_eq!(r.status, ActionStatus::Done);
    // Text a person types is not pinned.
    let r = mock
        .act(&answer("b", "q2", AnswerChoice::Free, Some("다른 글")))
        .unwrap();
    assert_eq!(r.status, ActionStatus::Done);
}

#[test]
fn engine_offline_answers_nothing() {
    let mut mock = MockEngine::load("engine_offline").unwrap();
    assert!(matches!(mock.hello(), Err(ClientError::Offline(_))));
    assert!(matches!(mock.snapshot(), Err(ClientError::Offline(_))));
    assert!(matches!(mock.events(0), Err(ClientError::Offline(_))));
    assert!(matches!(
        mock.query("snapshot", &serde_json::Value::Null),
        Err(ClientError::Offline(_))
    ));
}

#[test]
fn a_scenario_the_reducer_refuses_does_not_play() {
    let mut s: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(orch_mock::scenario_dir().join("engine_offline.json")).unwrap(),
    )
    .unwrap();
    s["offline"] = false.into();
    s["script"] = serde_json::json!([
        {"after_s": 1, "event": {"kind": "card_removed", "card_id": "C00009"}}
    ]);
    let mut mock = MockEngine::from_json(&s.to_string()).unwrap();
    let err = mock.advance(1.0).unwrap_err();
    assert!(
        matches!(
            &err,
            ScenarioError::Reduce {
                error: ReduceError::Unknown { what: "card", .. },
                ..
            }
        ),
        "{err}"
    );

    s["script"] = serde_json::json!([
        {"after_s": 5, "event": {"kind": "heartbeat"}},
        {"after_s": 4, "event": {"kind": "heartbeat"}}
    ]);
    assert!(matches!(
        MockEngine::from_json(&s.to_string()),
        Err(ScenarioError::Script(_))
    ));

    s["script"] = serde_json::json!([]);
    s["extra"] = 1.into();
    assert!(matches!(
        MockEngine::from_json(&s.to_string()),
        Err(ScenarioError::Parse(_))
    ));
}

#[test]
fn queries_answer_by_name() {
    let mut s: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(orch_mock::scenario_dir().join("engine_offline.json")).unwrap(),
    )
    .unwrap();
    s["offline"] = false.into();
    s["queries"] = serde_json::json!({"settings": {"x": 1}});
    let mut mock = MockEngine::from_json(&s.to_string()).unwrap();
    assert_eq!(
        mock.query("settings", &serde_json::Value::Null).unwrap(),
        serde_json::json!({"x": 1})
    );
    assert!(matches!(
        mock.query("peek", &serde_json::Value::Null),
        Err(ClientError::UnknownQuery(_))
    ));
}

/// Every phase-0 session and goal a scenario can show: the start, the script and the answers.
fn sessions_and_goals(name: &str) -> (Vec<Phase0Session>, Vec<GoalRow>) {
    let mut mock = MockEngine::load(name).unwrap();
    let mut sessions = mock.scenario_start().phase0;
    let mut goals = mock.scenario_start().goals;
    mock.play_to_end().unwrap();
    let text =
        std::fs::read_to_string(orch_mock::scenario_dir().join(format!("{name}.json"))).unwrap();
    let raw: serde_json::Value = serde_json::from_str(&text).unwrap();
    let bodies = mock.sent().iter().map(|e| e.body.clone()).chain(
        raw["responses"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|r| r["events"].as_array().cloned().unwrap_or_default())
            .map(|b| serde_json::from_value::<UxEventBody>(b).unwrap()),
    );
    for body in bodies {
        match body {
            UxEventBody::Phase0Update { session } => sessions.push(session),
            UxEventBody::GoalUpsert { goal } => goals.push(goal),
            _ => {}
        }
    }
    (sessions, goals)
}

#[test]
fn questions_follow_the_fixed_format_and_auto_asks_at_most_one() {
    for name in scenario_names().unwrap() {
        let (sessions, goals) = sessions_and_goals(&name);
        for s in &sessions {
            for q in &s.questions {
                let n: Vec<i64> = q.options.iter().map(|o| o.n).collect();
                assert_eq!(
                    n,
                    [1, 2, 3],
                    "{name} {}: exactly three options",
                    q.question_id
                );
                let rec: Vec<i64> = q
                    .options
                    .iter()
                    .filter(|o| o.recommended)
                    .map(|o| o.n)
                    .collect();
                assert_eq!(
                    rec,
                    [1],
                    "{name} {}: only option 1 is recommended",
                    q.question_id
                );
                assert_ne!(
                    q.prompt.origin,
                    TextOrigin::Human,
                    "{name}: questions are model text"
                );
            }
            let max = match s.approval_mode {
                ApprovalMode::Auto => 1,
                _ => 3,
            };
            assert!(
                s.questions.len() <= max,
                "{name}: {} questions",
                s.questions.len()
            );
            if s.folder.kind == FolderKind::Empty {
                for g in goals.iter().filter(|g| g.goal_id == s.goal_id) {
                    assert!(
                        !matches!(g.playbook, PlaybookKind::Bugfix | PlaybookKind::Gardening),
                        "{name}: an empty folder has nothing to fix or keep"
                    );
                }
            }
        }
    }
}

fn answer(id: &str, qid: &str, choice: AnswerChoice, free: Option<&str>) -> ActionRequest {
    request(
        id,
        ActionKind::Phase0Answer,
        None,
        ActionParams::Phase0Answer {
            question_id: qid.into(),
            choice,
            free_text: free.map(Into::into),
        },
    )
}

#[test]
fn s0_three_questions_records_three_kinds_of_answer_then_makes_the_blueprint() {
    let mut mock = MockEngine::load("s0_three_questions").unwrap();
    let start = mock.snapshot().unwrap();
    assert_eq!(start.phase0[0].phase, GoalPhase::Intake);
    assert!(
        start.phase0[0].questions.is_empty(),
        "questions come after the plan call"
    );
    mock.play_to_end().unwrap();
    assert_eq!(mock.state().goals[0].phase, GoalPhase::Questioning);
    assert_eq!(mock.state().phase0[0].questions.len(), 3);

    for (i, (qid, choice, free)) in [
        ("q1", AnswerChoice::Opt1, None),
        ("q2", AnswerChoice::Free, Some("50MB까지")),
        ("q3", AnswerChoice::AiDecide, None),
    ]
    .into_iter()
    .enumerate()
    {
        let r = mock
            .act(&answer(&format!("a{i}"), qid, choice, free))
            .unwrap();
        assert_eq!(r.status, ActionStatus::Done);
    }
    let answers: Vec<_> = mock.state().phase0[0]
        .questions
        .iter()
        .map(|q| {
            let a = q.answer.as_ref().unwrap();
            (
                a.choice,
                a.free_text.as_ref().map(|t| (t.text.clone(), t.origin)),
            )
        })
        .collect();
    assert_eq!(
        answers,
        [
            (AnswerChoice::Opt1, None),
            (
                AnswerChoice::Free,
                Some(("50MB까지".to_owned(), TextOrigin::Human))
            ),
            (AnswerChoice::AiDecide, None),
        ]
    );
    let done = mock
        .act(&request(
            "d",
            ActionKind::Phase0QuestionsDone,
            None,
            ActionParams::Phase0QuestionsDone {},
        ))
        .unwrap();
    assert_eq!(done.status, ActionStatus::Accepted);
    assert_eq!(mock.state().goals[0].phase, GoalPhase::Blueprint);
    assert_eq!(mock.state().phase0[0].phase, GoalPhase::Blueprint);
    all_used(&mock);
}

#[test]
fn s0_empty_folder_goes_on_with_unanswered_questions() {
    let mut mock = MockEngine::load("s0_empty_folder").unwrap();
    mock.play_to_end().unwrap();
    let s = &mock.state().phase0[0];
    assert_eq!(s.folder.kind, FolderKind::Empty);
    assert_eq!(s.attachments[0].name, "요강.md");
    assert_eq!(mock.state().goals[0].playbook, PlaybookKind::Prototype);
    mock.act(&answer("a", "q1", AnswerChoice::Opt1, None))
        .unwrap();
    // Enter with Q2 unanswered: the AI decides the rest (U12).
    mock.act(&request(
        "d",
        ActionKind::Phase0QuestionsDone,
        None,
        ActionParams::Phase0QuestionsDone {},
    ))
    .unwrap();
    let s = &mock.state().phase0[0];
    assert_eq!(s.phase, GoalPhase::Blueprint);
    assert!(s.questions[1].answer.is_none());
    all_used(&mock);
}

#[test]
fn s0_plain_folder_starts_the_goal_with_git_init() {
    let mut mock = MockEngine::load("s0_plain_folder").unwrap();
    assert!(mock.snapshot().unwrap().goals.is_empty());
    // Before starting, the screen asks the engine what the folder is (DESIGN.md §27.5 `folder`),
    // by its absolute path: the resident engine does not share the screen's working directory.
    let folder: FolderInfo = serde_json::from_value(
        mock.query(
            "folder",
            &serde_json::json!({"path": "/home/demo/work/demo"}),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(folder.kind, FolderKind::Plain);
    assert!(folder.default_branch.is_none());
    let start = request(
        "s",
        ActionKind::Phase0Start,
        None,
        ActionParams::Phase0Start {
            text: "이 폴더의 메모 앱에 검색을 붙여 줘".into(),
            attachments: vec![],
            folder_choice: "git_init".into(),
            approval_mode: None,
        },
    );
    let r = mock.act(&start).unwrap();
    assert_eq!(r.status, ActionStatus::Accepted);
    assert_eq!(
        r.result,
        Some(ActionResult::Goal {
            goal_id: "G1".into()
        })
    );
    let st = mock.state();
    assert_eq!(st.goals[0].phase, GoalPhase::Blueprint);
    assert_eq!(st.phase0[0].folder.kind, FolderKind::Plain);
    assert!(
        st.phase0[0].questions.is_empty(),
        "nothing to ask: straight to the blueprint"
    );
    all_used(&mock);
}

/// §27.5 '`phase0_start`의 답': `effects` is either empty or contains only the new goal once.
fn phase0_start_effects_ok(effects: &[TargetRef], goal: &TargetRef) -> bool {
    effects.is_empty() || effects == std::slice::from_ref(goal)
}

/// Every scripted `phase0_start` answer has the engine's shape (DESIGN.md §27.5 '`phase0_start`의
/// 답'): `accepted` with the new goal as its `result`, no `effects` but that goal, and the goal
/// and its session in the events that come with it.
#[test]
fn every_scripted_goal_start_is_accepted_with_the_new_goal_and_its_session() {
    let g1 = TargetRef::new(ids::Kind::Goal, "G1").unwrap();
    let g2 = TargetRef::new(ids::Kind::Goal, "G2").unwrap();
    assert!(phase0_start_effects_ok(&[], &g1));
    assert!(phase0_start_effects_ok(std::slice::from_ref(&g1), &g1));
    assert!(!phase0_start_effects_ok(&[g1.clone(), g1.clone()], &g1));
    assert!(!phase0_start_effects_ok(std::slice::from_ref(&g2), &g1));
    assert!(!phase0_start_effects_ok(&[g1.clone(), g2], &g1));

    let mut checked = 0;
    for name in scenario_names().unwrap() {
        let text = std::fs::read_to_string(orch_mock::scenario_dir().join(format!("{name}.json")))
            .unwrap();
        let raw: serde_json::Value = serde_json::from_str(&text).unwrap();
        for r in raw["responses"].as_array().into_iter().flatten() {
            if r["match"]["action"] != "phase0_start" {
                continue;
            }
            let answer: ActionResponse = serde_json::from_value(r["response"].clone()).unwrap();
            assert_eq!(answer.status, ActionStatus::Accepted, "{name}");
            let Some(ActionResult::Goal { goal_id }) = &answer.result else {
                panic!("{name}: phase0_start answers without the new goal");
            };
            let goal = TargetRef::new(ids::Kind::Goal, goal_id).unwrap();
            assert!(
                phase0_start_effects_ok(&answer.effects, &goal),
                "{name}: unexpected effects {:?}",
                answer.effects
            );
            let events: Vec<UxEventBody> =
                serde_json::from_value(r["events"].clone()).unwrap_or_default();
            assert!(
                events.iter().any(
                    |e| matches!(e, UxEventBody::GoalUpsert { goal } if goal.goal_id == *goal_id)
                ),
                "{name}: no goal_upsert for {goal_id}"
            );
            assert!(
                events.iter().any(|e| matches!(
                    e,
                    UxEventBody::Phase0Update { session } if session.goal_id == *goal_id
                )),
                "{name}: no phase0_update for {goal_id}"
            );
            checked += 1;
        }
    }
    assert!(checked >= 1, "no scenario starts a goal");
}

#[test]
fn every_blueprint_follows_its_playbook_template() {
    for name in scenario_names().unwrap() {
        let (sessions, _) = sessions_and_goals(&name);
        for bp in sessions.iter().filter_map(|s| s.blueprint.as_ref()) {
            let roles: Vec<MilestoneRole> = bp
                .contracts
                .work
                .milestones
                .iter()
                .map(|m| m.role)
                .collect();
            use MilestoneRole as R;
            let want: &[MilestoneRole] = match bp.playbook {
                PlaybookKind::Feature | PlaybookKind::Prototype => {
                    &[R::Demo, R::Extend, R::AcceptSweep]
                }
                PlaybookKind::Bugfix => &[R::Repro, R::RootFix, R::AcceptSweep],
                PlaybookKind::Hillclimb => &[R::Baseline, R::Experiment, R::Confirm],
                PlaybookKind::Gardening => &[R::Lock, R::Cleanup, R::AcceptSweep],
                other => panic!("{name}: playbook {other:?}"),
            };
            assert_eq!(
                roles, want,
                "{name} v{}: milestone roles (DESIGN.md §25.4)",
                bp.version
            );
            for m in &bp.contracts.work.milestones {
                assert_eq!(
                    m.hillclimb.is_some(),
                    m.role == R::Experiment,
                    "{name}: hillclimb stop only on the experiment milestone"
                );
            }
            assert!(
                bp.arena.is_none() || bp.playbook == PlaybookKind::Prototype,
                "{name}: arena"
            );
            if !bp.violations.is_empty() {
                assert!(
                    bp.confirmed.is_none(),
                    "{name}: a blueprint with violations is not confirmed"
                );
            }
            // §25.2: the estimate on screen 1 is provisional; `playbook_auto` shows as an AI choice.
            assert!(
                bp.eta.provisional,
                "{name}: screen 1 estimate is provisional"
            );
            let want = if bp.playbook_auto {
                FieldOrigin::AiAuto
            } else {
                FieldOrigin::Human
            };
            assert_eq!(
                bp.field_origins.get("playbook"),
                Some(&want),
                "{name}: playbook origin"
            );
            if let Some(c) = &bp.confirmed {
                assert!(
                    c.by == "human" || c.by == "countdown",
                    "{name}: confirmed by {}",
                    c.by
                );
            }
            for t in &bp.transitions {
                assert!(
                    bp.states.contains(&t.src) && bp.states.contains(&t.dst),
                    "{name}: transition {}->{} outside the states",
                    t.src,
                    t.dst
                );
            }
        }
    }
}

fn blueprint_of(mock: &MockEngine) -> Blueprint {
    mock.state().phase0[0]
        .blueprint
        .clone()
        .expect("a blueprint")
}

fn confirm_request(id: &str, bp: &Blueprint) -> ActionRequest {
    let mut r = request(
        id,
        ActionKind::BlueprintConfirm,
        None,
        ActionParams::BlueprintConfirm {},
    );
    r.expect.blueprint = Some(BlueprintRef {
        goal_id: bp.goal_id.clone(),
        version: bp.version,
        hash: bp.hash.clone(),
    });
    r
}

#[test]
fn s1_web_confirms_and_moves_to_preparation() {
    let mut mock = MockEngine::load("s1_web").unwrap();
    assert!(
        mock.state().phase0[0].blueprint.is_none(),
        "the blueprint is still being made"
    );
    mock.play_to_end().unwrap();
    let bp = blueprint_of(&mock);
    assert_eq!(
        (bp.form, bp.playbook, bp.playbook_auto),
        (ArtifactForm::WebApp, PlaybookKind::Prototype, true)
    );
    assert_eq!(bp.states, ["empty", "loading", "results", "error"]);
    let r = mock.act(&confirm_request("c", &bp)).unwrap();
    assert_eq!(r.status, ActionStatus::Accepted);
    assert_eq!(mock.state().goals[0].phase, GoalPhase::Preparing);
    assert_eq!(blueprint_of(&mock).confirmed.unwrap().by, "human");
    all_used(&mock);
}

#[test]
fn s1_auto_countdown_confirms_by_itself_after_twenty_seconds() {
    let mut mock = MockEngine::load("s1_auto_countdown").unwrap();
    mock.advance(6.0).unwrap();
    let s = &mock.state().phase0[0];
    assert_eq!(s.countdown_deadline.map(|d| d - mock.now()), Some(20.0));
    mock.advance(19.0).unwrap();
    assert_eq!(mock.state().goals[0].phase, GoalPhase::Blueprint, "not yet");
    mock.advance(1.0).unwrap();
    let st = mock.state();
    assert_eq!(st.goals[0].phase, GoalPhase::Preparing);
    assert_eq!(st.phase0[0].countdown_deadline, None);
    assert_eq!(blueprint_of(&mock).confirmed.unwrap().by, "countdown");
    assert!(mock.requests().is_empty(), "nobody pressed a key");
}

#[test]
fn s1_auto_hold_stops_the_countdown_and_leaves_the_confirm_to_the_person() {
    // §27.5 `blueprint_hold`: the stop shows as a countdown without a deadline (§27.6), and time
    // alone confirms nothing after it.
    let mut mock = MockEngine::load("s1_auto_hold").unwrap();
    mock.advance(6.0).unwrap();
    let left = |m: &MockEngine| m.state().phase0[0].countdown_deadline.map(|d| d - m.now());
    assert_eq!(left(&mock), Some(20.0));
    mock.advance(5.0).unwrap();
    // The answer is for the goal the request names.
    let hold = |goal: &str| ActionParams::BlueprintHold {
        goal_id: goal.into(),
    };
    assert_ne!(
        act_ok(&mut mock, "other", ActionKind::BlueprintHold, hold("G2")),
        ActionStatus::Done
    );
    assert_eq!(left(&mock), Some(15.0), "still counting");
    assert_eq!(
        act_ok(&mut mock, "hold", ActionKind::BlueprintHold, hold("G1")),
        ActionStatus::Done
    );
    assert_eq!(left(&mock), None);
    mock.advance(60.0).unwrap();
    assert_eq!(mock.state().goals[0].phase, GoalPhase::Blueprint);
    let bp = blueprint_of(&mock);
    assert!(bp.confirmed.is_none(), "nobody confirmed it");
    assert_eq!(
        mock.act(&confirm_request("c", &bp)).unwrap().status,
        ActionStatus::Accepted
    );
    assert_eq!(mock.state().goals[0].phase, GoalPhase::Preparing);
    assert_eq!(blueprint_of(&mock).confirmed.unwrap().by, "human");
    all_used(&mock);
}

#[test]
fn s1_stale_confirm_refuses_the_old_version_then_confirms_the_new_one() {
    let mut mock = MockEngine::load("s1_stale_confirm").unwrap();
    mock.advance(6.0).unwrap();
    let v1 = blueprint_of(&mock);
    mock.play_to_end().unwrap();
    let r = mock.act(&confirm_request("c1", &v1)).unwrap();
    assert_eq!(r.status, ActionStatus::Stale);
    let v2 = blueprint_of(&mock);
    assert_eq!(v2.version, 2);
    assert_ne!(v2.hash, v1.hash);
    assert_eq!(
        mock.act(&confirm_request("c2", &v2)).unwrap().status,
        ActionStatus::Accepted
    );
    assert_eq!(blueprint_of(&mock).version, 2);
    assert_eq!(mock.state().goals[0].phase, GoalPhase::Preparing);
    all_used(&mock);
}

#[test]
fn s1_violations_block_enter_until_a_revision_fixes_them() {
    let mut mock = MockEngine::load("s1_violations").unwrap();
    mock.play_to_end().unwrap();
    let bad = blueprint_of(&mock);
    assert_eq!(bad.violations.len(), 2);
    let r = mock.act(&confirm_request("c", &bad)).unwrap();
    assert_eq!(r.status, ActionStatus::Rejected);
    assert_eq!(
        r.result,
        Some(ActionResult::Violations {
            violations: bad.violations.clone()
        })
    );
    assert_eq!(mock.state().goals[0].phase, GoalPhase::Blueprint);
    let revise = request(
        "e",
        ActionKind::BlueprintRevise,
        None,
        ActionParams::BlueprintRevise {
            text: "재현 테스트를 먼저 넣어 줘".into(),
        },
    );
    assert_eq!(mock.act(&revise).unwrap().status, ActionStatus::Accepted);
    let good = blueprint_of(&mock);
    assert_eq!(good.version, 2);
    assert!(good.violations.is_empty());
    all_used(&mock);
}

#[test]
fn s1_playbook_auto_picks_bugfix_from_a_stack_trace_and_k_switches_it() {
    let mut mock = MockEngine::load("s1_playbook_auto").unwrap();
    mock.play_to_end().unwrap();
    assert!(mock.state().phase0[0].input_text.text.contains("Traceback"));
    let bp = blueprint_of(&mock);
    assert_eq!(
        (bp.playbook, bp.playbook_auto),
        (PlaybookKind::Bugfix, true)
    );
    // The reason names the signal the engine found before the plan call (§25.1).
    assert_eq!(bp.playbook_reason.key, MessageKey::PlaybookSignalStackTrace);
    let k = request(
        "k",
        ActionKind::BlueprintSetPlaybook,
        None,
        ActionParams::BlueprintSetPlaybook {
            playbook: PlaybookKind::Feature,
        },
    );
    assert_eq!(mock.act(&k).unwrap().status, ActionStatus::Done);
    let bp2 = blueprint_of(&mock);
    assert_eq!(
        (bp2.version, bp2.playbook, bp2.playbook_auto),
        (2, PlaybookKind::Feature, false)
    );
    assert_eq!(mock.state().goals[0].playbook, PlaybookKind::Feature);
    // `k` makes it the person's choice (§25.1).
    assert_eq!(
        bp2.playbook_reason.key,
        MessageKey::PlaybookSignalPersonChose
    );
    all_used(&mock);
}

#[test]
fn s1_ml_scores_locally_and_shows_the_weak_isolation_badge() {
    let mut mock = MockEngine::load("s1_ml").unwrap();
    mock.play_to_end().unwrap();
    assert_eq!(
        mock.state().goals[0].metric_scoring,
        Some(MetricScoring::Local)
    );
    let bp = blueprint_of(&mock);
    assert_eq!(
        bp.contracts.verification.metric_scoring,
        MetricScoring::Local
    );
    let exp = &bp.contracts.work.milestones[1];
    let stop = exp.hillclimb.as_ref().unwrap();
    assert_eq!(
        (stop.metric_check.as_str(), stop.min_experiments),
        ("cv_f1", 5)
    );
    let r = mock.act(&confirm_request("c", &bp)).unwrap();
    assert_eq!(r.status, ActionStatus::Accepted);
    assert_eq!(mock.state().goals[0].phase, GoalPhase::Preparing);
    all_used(&mock);
}

/// Every snapshot a scenario passes through: the start, after each script event, then after each
/// response event in file order (as `check_responses` applies them).
fn states_of(name: &str) -> Vec<Snapshot> {
    let mut mock = MockEngine::load(name).unwrap();
    mock.play_to_end().unwrap();
    let mut states = vec![mock.scenario_start()];
    for e in mock.sent() {
        let next = reduce(states.last().unwrap(), e).unwrap();
        states.push(next);
    }
    let text =
        std::fs::read_to_string(orch_mock::scenario_dir().join(format!("{name}.json"))).unwrap();
    let raw: serde_json::Value = serde_json::from_str(&text).unwrap();
    for body in raw["responses"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|r| r["events"].as_array().cloned().unwrap_or_default())
    {
        let last = states.last().unwrap();
        let e = UxEvent {
            run_id: last.run_id.clone(),
            seq: last.seq + 1,
            at: last.at,
            body: serde_json::from_value(body).unwrap(),
        };
        let next = reduce(last, &e).unwrap();
        states.push(next);
    }
    states
}

fn menu_kinds(menu: &str) -> Option<Vec<ActionKind>> {
    use ActionKind as K;
    Some(match menu {
        "blueprint" => vec![K::BlueprintRevise, K::BlueprintExport, K::BlueprintCancel],
        "prepare" => vec![
            K::PrepareFixAuto,
            K::PrepareBackToBlueprint,
            K::PrepareCancel,
        ],
        "metric_docker_down" => vec![K::PrepareRetry, K::PrepareBackToBlueprint],
        "plan" => vec![
            K::LaunchRevise,
            K::PrepareBackToBlueprint,
            K::LaunchReplaceCards,
        ],
        _ => return None,
    })
}

#[test]
fn every_preparation_and_failure_menu_follows_screen_2_and_3() {
    for name in scenario_names().unwrap() {
        for st in states_of(&name) {
            for s in &st.phase0 {
                if let Some(p) = &s.prepare {
                    // Steps appear in the §25.3 order, at most one runs or fails at a time.
                    let pos: Vec<usize> = p
                        .steps
                        .iter()
                        .map(|(step, _)| PrepareStep::ALL.iter().position(|x| x == step).unwrap())
                        .collect();
                    assert!(
                        pos.windows(2).all(|w| w[0] < w[1]),
                        "{name}: step order {pos:?}"
                    );
                    let count =
                        |want: StepStatus| p.steps.iter().filter(|(_, x)| *x == want).count();
                    assert!(
                        count(StepStatus::Running) + count(StepStatus::Failed) <= 1,
                        "{name}"
                    );
                    assert_eq!(
                        p.failed_detail.is_some(),
                        count(StepStatus::Failed) == 1,
                        "{name}"
                    );
                    // A step only starts after every earlier step passed or was skipped.
                    let open = p
                        .steps
                        .iter()
                        .position(|(_, x)| !matches!(x, StepStatus::Ok | StepStatus::Skipped));
                    if let Some(i) = open {
                        assert_eq!(
                            i + 1,
                            p.steps.len(),
                            "{name}: steps after an unfinished one"
                        );
                    }
                    // Step 6 lands only into an empty folder (§25.3); an existing one is untouched.
                    if let Some((_, x)) = p
                        .steps
                        .iter()
                        .find(|(st, _)| *st == PrepareStep::FolderLand)
                    {
                        let empty = s.folder.kind == FolderKind::Empty;
                        assert_eq!(
                            *x == StepStatus::Skipped,
                            !empty,
                            "{name}: folder_land {x:?}"
                        );
                    }
                }
                if s.phase == GoalPhase::PrepFailed {
                    assert!(s.failure.is_some(), "{name}: prep_failed without a menu");
                }
                let Some(f) = &s.failure else { continue };
                let want = menu_kinds(&f.menu).unwrap_or_else(|| panic!("{name}: menu {}", f.menu));
                let got: Vec<ActionKind> = f.actions.iter().map(|a| a.action.unwrap()).collect();
                assert_eq!(got, want, "{name}: {} menu", f.menu);
                for (i, a) in f.actions.iter().enumerate() {
                    assert_eq!(a.key, (i + 1).to_string(), "{name}: menu keys");
                    assert_eq!(
                        a.label.key.as_str(),
                        format!("action.{}.label", a.action.unwrap().as_str()),
                        "{name}"
                    );
                    assert!(!a.human_only, "{name}: recovery is not human-only");
                }
                match f.menu.as_str() {
                    // There is nothing to confirm, so nothing to name a version of (§27.7).
                    "blueprint" => assert_eq!(
                        (s.phase, s.blueprint.is_none()),
                        (GoalPhase::Blueprint, true),
                        "{name}"
                    ),
                    "plan" => assert_eq!(s.phase, GoalPhase::Planning, "{name}"),
                    _ => assert_eq!(s.phase, GoalPhase::PrepFailed, "{name}"),
                }
                if f.menu == "metric_docker_down" {
                    let bp = s.blueprint.as_ref().unwrap();
                    assert_eq!(
                        bp.contracts.verification.metric_scoring,
                        MetricScoring::Docker
                    );
                }
                // The decide-now item carries the same menu (§26.4 `prep_failed`, `plan_failed`).
                let kind = match f.menu.as_str() {
                    "blueprint" | "plan" => TodoKind::PlanFailed,
                    _ => TodoKind::PrepFailed,
                };
                if let Some(item) = st.todo.decide_now.iter().find(|i| i.kind == kind) {
                    assert_eq!(item.actions, f.actions, "{name}: to-do and menu differ");
                }
            }
        }
    }
}

#[test]
fn every_plan_follows_the_intake_rules_and_its_playbook() {
    for name in scenario_names().unwrap() {
        let (sessions, _) = sessions_and_goals(&name);
        for s in &sessions {
            let Some(plan) = &s.plan else { continue };
            assert!(
                matches!(s.phase, GoalPhase::Planning | GoalPhase::Launching),
                "{name}"
            );
            let bp = s.blueprint.as_ref().expect("a plan follows a blueprint");
            assert!(
                bp.confirmed.is_some(),
                "{name}: plan before the blueprint is confirmed"
            );
            let by_slug = |slug: &str| plan.cards.iter().find(|c| c.slug == slug);
            for c in &plan.cards {
                assert_eq!(
                    c.playbook, bp.playbook,
                    "{name}: {} inherits the playbook",
                    c.slug
                );
                for d in &c.depends_on {
                    let dep = by_slug(d).unwrap_or_else(|| panic!("{name}: {} needs {d}", c.slug));
                    assert!(
                        dep.milestone <= c.milestone,
                        "{name}: {} depends on a later {d}",
                        c.slug
                    );
                }
            }
            // §25.4: once the cards are known the estimate is recomputed, no longer provisional,
            // and the countdown runs only when the limit verdict does not pause it (U20).
            assert!(
                !plan.m1_eta.provisional && !plan.total_eta.provisional,
                "{name}"
            );
            if s.countdown_deadline.is_some() {
                assert!(
                    !plan.limit_safety.pauses_countdown(),
                    "{name}: countdown over a pause"
                );
            }
            let arena: Vec<&PlanCard> = plan.cards.iter().filter(|c| c.arena).collect();
            assert!(arena.len() <= 1, "{name}: one key choice, one arena card");
            if let Some(c) = arena.first() {
                assert!(
                    bp.playbook == PlaybookKind::Prototype && bp.arena.is_some(),
                    "{name}"
                );
                assert_eq!(
                    (c.kind, c.milestone),
                    (CardKind::Build, Milestone::M1),
                    "{name}"
                );
            }
            if plan.violations.is_empty() {
                assert!(
                    plan.cards.iter().any(|c| c.milestone == Milestone::M1),
                    "{name}: no M1"
                );
                // v4 §3.2 3: every build card has an acceptance test card in its milestone.
                for c in plan.cards.iter().filter(|c| c.kind == CardKind::Build) {
                    assert!(
                        plan.cards
                            .iter()
                            .any(|t| t.kind == CardKind::Test && t.milestone == c.milestone),
                        "{name}: {} has no test card",
                        c.slug
                    );
                }
                assert!(s.failure.is_none(), "{name}: a passing plan shows no menu");
            } else {
                assert!(
                    s.failure.as_ref().is_some_and(|f| f.menu == "plan"),
                    "{name}"
                );
                assert_eq!(plan.review_rounds, 3, "{name}: three repair rounds first");
            }
        }
    }
}

fn session_of(mock: &MockEngine) -> &Phase0Session {
    &mock.state().phase0[0]
}

fn steps_of(mock: &MockEngine) -> Vec<(PrepareStep, StepStatus)> {
    session_of(mock)
        .prepare
        .as_ref()
        .map(|p| p.steps.clone())
        .unwrap_or_default()
}

fn act_ok(mock: &mut MockEngine, id: &str, kind: ActionKind, params: ActionParams) -> ActionStatus {
    mock.act(&request(id, kind, None, params)).unwrap().status
}

#[test]
fn s2_progress_ok_runs_six_steps_in_order_then_plans() {
    let mut mock = MockEngine::load("s2_progress_ok").unwrap();
    mock.advance(1.0).unwrap();
    assert_eq!(
        steps_of(&mock),
        [(PrepareStep::Canonical, StepStatus::Running)]
    );
    mock.play_to_end().unwrap();
    let all_ok: Vec<_> = PrepareStep::ALL
        .iter()
        .map(|s| (*s, StepStatus::Ok))
        .collect();
    assert_eq!(
        steps_of(&mock),
        all_ok,
        "an empty folder gets the seed in step 6"
    );
    assert_eq!(mock.state().goals[0].phase, GoalPhase::Planning);
    assert!(session_of(&mock).failure.is_none());
    assert!(mock.requests().is_empty(), "nobody had to do anything");
}

#[test]
fn s2_local_fail_shows_the_menu_and_the_ai_fix_prepares_again() {
    let mut mock = MockEngine::load("s2_local_fail").unwrap();
    mock.play_to_end().unwrap();
    let s = session_of(&mock);
    assert_eq!(s.phase, GoalPhase::PrepFailed);
    assert_eq!(s.failure.as_ref().unwrap().menu, "prepare");
    let p = s.prepare.as_ref().unwrap();
    assert_eq!(
        p.steps.last(),
        Some(&(PrepareStep::Baseline, StepStatus::Failed))
    );
    assert!(
        !p.steps.iter().any(|(st, _)| *st == PrepareStep::SeedCommit),
        "nothing committed"
    );
    // The step label stays `prepare.baseline`; the detail says why: a lint guardrail rule, named
    // by the stack template's stable id (§27.7 `GuardrailSpec.rule_id`).
    let detail = p.failed_detail.as_ref().unwrap();
    assert_eq!(detail.key, MessageKey::PrepareDetailGuardrailFailedLint);
    assert_eq!(
        detail.args.get("rule_id"),
        Some(&Scalar::Str("py.ruff.F401".into()))
    );
    assert_eq!(mock.state().todo.decide_now[0].kind, TodoKind::PrepFailed);
    let status = act_ok(
        &mut mock,
        "f",
        ActionKind::PrepareFixAuto,
        ActionParams::PrepareFixAuto {},
    );
    assert_eq!(status, ActionStatus::Accepted);
    let s = session_of(&mock);
    assert_eq!(
        s.blueprint.as_ref().unwrap().version,
        2,
        "the AI fix makes a new blueprint"
    );
    assert!(s.failure.is_none());
    assert_eq!(mock.state().goals[0].phase, GoalPhase::Planning);
    assert_eq!(
        steps_of(&mock).last(),
        Some(&(PrepareStep::FolderLand, StepStatus::Skipped)),
        "an existing repository is not touched"
    );
    assert!(mock.state().todo.decide_now.is_empty());
    all_used(&mock);
}

#[test]
fn s2_metric_docker_down_offers_retry_and_local_scoring() {
    let mut mock = MockEngine::load("s2_metric_docker_down").unwrap();
    mock.play_to_end().unwrap();
    assert_eq!(
        mock.state().goals[0].metric_scoring,
        Some(MetricScoring::Docker)
    );
    let s = session_of(&mock);
    assert_eq!(s.failure.as_ref().unwrap().menu, "metric_docker_down");
    assert_eq!(
        s.prepare.as_ref().unwrap().steps.last(),
        Some(&(PrepareStep::Environment, StepStatus::Failed)),
        "the scoring image is built in the environment step"
    );
    let status = act_ok(
        &mut mock,
        "r",
        ActionKind::PrepareRetry,
        ActionParams::PrepareRetry {},
    );
    assert_eq!(status, ActionStatus::Accepted);
    assert_eq!(mock.state().goals[0].phase, GoalPhase::Planning);
    assert!(steps_of(&mock).contains(&(PrepareStep::Environment, StepStatus::Ok)));
    all_used(&mock);
}

#[test]
fn s3_launch_countdown_starts_by_itself_after_twenty_seconds() {
    let mut mock = MockEngine::load("s3_launch_countdown").unwrap();
    mock.advance(10.0).unwrap();
    let s = session_of(&mock);
    assert_eq!(s.phase, GoalPhase::Launching);
    assert_eq!(s.countdown_deadline.map(|d| d - mock.now()), Some(20.0));
    let plan = s.plan.as_ref().unwrap();
    assert_eq!(plan.cards[0].milestone, Milestone::M1, "M1 first");
    mock.advance(19.0).unwrap();
    assert_eq!(mock.state().goals[0].phase, GoalPhase::Launching, "not yet");
    mock.advance(1.0).unwrap();
    let st = mock.state();
    assert_eq!(st.goals[0].phase, GoalPhase::Running);
    assert!(
        st.phase0.is_empty(),
        "the phase 0 session ends when the goal runs"
    );
    assert!(mock.requests().is_empty());
}

#[test]
fn s3_plan_failed_takes_an_edited_card_file() {
    let mut mock = MockEngine::load("s3_plan_failed").unwrap();
    mock.play_to_end().unwrap();
    let s = session_of(&mock);
    let plan = s.plan.as_ref().unwrap();
    assert_eq!((plan.review_rounds, plan.violations.len()), (3, 1));
    assert_eq!(s.failure.as_ref().unwrap().menu, "plan");
    assert_eq!(mock.state().todo.decide_now[0].kind, TodoKind::PlanFailed);
    let cards = ActionParams::LaunchReplaceCards {
        cards_json: "[]".into(),
        base_hash: None,
    };
    assert_eq!(
        act_ok(&mut mock, "e", ActionKind::LaunchReplaceCards, cards),
        ActionStatus::Accepted
    );
    let s = session_of(&mock);
    assert_eq!(s.phase, GoalPhase::Launching);
    assert!(s.plan.as_ref().unwrap().violations.is_empty());
    assert_eq!(s.countdown_deadline.map(|d| d - mock.now()), Some(20.0));
    assert!(mock.state().todo.decide_now.is_empty());
    all_used(&mock);
}

#[test]
fn s3_arena_runs_two_attempts_and_the_person_picks_when_judges_split() {
    let mut mock = MockEngine::load("s3_arena").unwrap();
    mock.play_to_end().unwrap();
    let bp = blueprint_of(&mock);
    assert_eq!(bp.arena.as_ref().unwrap().options.1.text, "MapLibre");
    let plan = session_of(&mock).plan.clone().unwrap();
    assert_eq!(plan.cards.iter().filter(|c| c.arena).count(), 1);
    assert_eq!(
        act_ok(
            &mut mock,
            "go",
            ActionKind::LaunchNow,
            ActionParams::LaunchNow {}
        ),
        ActionStatus::Accepted
    );
    let st = mock.state();
    assert_eq!(st.goals[0].phase, GoalPhase::Running);
    let card = st.cards.iter().find(|c| c.card_id == "C00011").unwrap();
    assert_eq!(card.attempt_mode, Some(AttemptMode::Arena));
    assert!(
        card.arena_peer.is_some(),
        "the B attempt runs beside the A attempt"
    );
    let item = &st.todo.decide_now[0];
    assert_eq!(
        item.kind,
        TodoKind::ArenaResult,
        "split judges: the person decides"
    );
    let pick = item
        .actions
        .iter()
        .find(|a| a.action == Some(ActionKind::ArenaPick))
        .unwrap();
    assert!(pick.needs_confirm && !pick.human_only);
    let params = ActionParams::ArenaPick {
        goal_id: "G1".into(),
        option: 1,
    };
    // §27.5 arena_pick: the ordinary Enter modal comes first, and nothing is picked before it.
    let before = mock.state().clone();
    let r = mock
        .act(&request("p", ActionKind::ArenaPick, None, params))
        .unwrap();
    assert_eq!(r.status, ActionStatus::NeedsConfirm);
    let c = r.challenge.unwrap();
    assert_eq!((c.op, c.human_only), (ActionKind::ArenaPick, false));
    assert_eq!(mock.state(), &before, "nothing is picked before confirm");
    let confirm = ActionParams::Confirm {
        challenge_id: c.challenge_id,
    };
    assert_eq!(
        act_ok(&mut mock, "pc", ActionKind::Confirm, confirm),
        ActionStatus::Done
    );
    let st = mock.state();
    assert!(st.todo.decide_now.is_empty());
    assert_eq!(st.todo.fyi[0].kind, TodoKind::ArenaResult);
    all_used(&mock);
}

#[test]
fn a_scenario_with_an_unknown_query_or_a_response_the_reducer_refuses_fails() {
    let mut s: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(orch_mock::scenario_dir().join("engine_offline.json")).unwrap(),
    )
    .unwrap();
    s["offline"] = false.into();
    s["queries"] = serde_json::json!({"no_such_query": {}});
    let err = MockEngine::from_json(&s.to_string()).unwrap_err();
    assert!(
        matches!(&err, ScenarioError::Parse(m) if m.contains("no_such_query")),
        "{err}"
    );

    s["queries"] = serde_json::json!({});
    s["responses"] = serde_json::json!([{
        "match": {"action": "resume"},
        "response": {"request_id": "", "status": "done", "receipt": null, "error": null,
                     "challenge": null, "effects": [], "result": null},
        "events": [{"kind": "card_removed", "card_id": "C00009"}]
    }]);
    let mock = MockEngine::from_json(&s.to_string()).unwrap();
    let err = mock.check_responses().unwrap_err();
    assert!(
        matches!(
            &err,
            ScenarioError::Reduce {
                error: ReduceError::Unknown { what: "card", .. },
                ..
            }
        ),
        "{err}"
    );
}

#[test]
fn s0_auto_one_question_answers_once_then_enter_makes_the_blueprint() {
    let mut mock = MockEngine::load("s0_auto_one_question").unwrap();
    mock.play_to_end().unwrap();
    assert_eq!(mock.state().phase0[0].questions.len(), 1);
    let r = mock
        .act(&answer("a", "q1", AnswerChoice::Opt1, None))
        .unwrap();
    assert_eq!(r.status, ActionStatus::Done);
    assert!(mock.state().phase0[0].questions[0].answer.is_some());
    mock.act(&request(
        "d",
        ActionKind::Phase0QuestionsDone,
        None,
        ActionParams::Phase0QuestionsDone {},
    ))
    .unwrap();
    assert_eq!(mock.state().phase0[0].phase, GoalPhase::Blueprint);
    all_used(&mock);
}

#[test]
fn s1_cli_confirms_and_moves_to_preparation() {
    let mut mock = MockEngine::load("s1_cli").unwrap();
    mock.play_to_end().unwrap();
    let bp = blueprint_of(&mock);
    assert_eq!(bp.form, ArtifactForm::Cli);
    // Every rule that is on belongs to one check, and its tool is a package of the project.
    let checks = &bp.contracts.verification.checks;
    let guards: Vec<_> = checks
        .iter()
        .filter_map(|c| match c {
            Check::GuardrailCheck(c) => Some(c),
            _ => None,
        })
        .collect();
    assert_eq!(bp.guardrails.len(), 6);
    for rule in bp.guardrails.iter().filter(|g| g.enabled) {
        let mine = guards.iter().filter(|c| c.rules.contains(&rule.rule_id));
        assert_eq!(mine.count(), 1, "{}", rule.rule_id);
        let packages = &bp.contracts.environment.packages;
        assert!(packages.iter().any(|p| p.name == rule.tool));
    }
    let r = mock.act(&confirm_request("c", &bp)).unwrap();
    assert_eq!(r.status, ActionStatus::Accepted);
    assert_eq!(mock.state().goals[0].phase, GoalPhase::Preparing);
    all_used(&mock);
}

/// M1 preview, feedback receipts, package requests and personal skills (DESIGN.md §27.13).
mod m1_preview_feedback_packages {
    use super::*;

    fn card_in<'s>(st: &'s Snapshot, card_id: &str) -> &'s CardRow {
        st.cards
            .iter()
            .find(|c| c.card_id == card_id)
            .unwrap_or_else(|| panic!("no card {card_id}"))
    }

    #[test]
    fn m1_preview_web_follows_the_main_proof_and_shows_it_before_the_command_and_the_diff() {
        let mut mock = MockEngine::load("m1_preview_web").unwrap();
        assert!(!mock.state().goals[0].preview_ready);
        mock.play_to_end().unwrap();
        let sent: Vec<UxEventBody> = mock.sent().iter().map(|e| e.body.clone()).collect();
        let at = |want: fn(&UxEventBody) -> bool| sent.iter().position(want).expect("an event");
        // §25.5: the last M1 merge, the M1 proof on the canonical main, then the preview and its line.
        let merged = at(|b| matches!(b, UxEventBody::Merged { .. }));
        let proved = at(|b| {
            matches!(
                b,
                UxEventBody::ProofReady {
                    milestone: Milestone::M1,
                    card_id: None,
                    ..
                }
            )
        });
        let shown = at(|b| matches!(b, UxEventBody::M1PreviewReady { .. }));
        let listed = at(
            |b| matches!(b, UxEventBody::TodoUpsert { item } if item.kind == TodoKind::M1Preview),
        );
        assert!(
            merged < proved && proved < shown && shown < listed,
            "merge {merged}, proof {proved}, preview {shown}, item {listed}"
        );
        let UxEventBody::Merged { short_sha, .. } = &sent[merged] else {
            unreachable!()
        };
        let UxEventBody::ProofReady { bundle_id, .. } = &sent[proved] else {
            unreachable!()
        };
        let UxEventBody::M1PreviewReady { preview, .. } = &sent[shown] else {
            unreachable!()
        };

        // The preview carries that same bundle, made on main after the merge, every required proof
        // passing and none flaky; skipped and unexercised entries are notes, not failures.
        let st = mock.state().clone();
        assert!(st.goals[0].preview_ready);
        let m1 = st.goals[0]
            .milestones
            .iter()
            .find(|m| m.milestone == Milestone::M1)
            .unwrap();
        assert_eq!(m1.merged, m1.total, "every M1 card merged");
        // The rows themselves, not only the counters: the snapshot holds every unfinished card.
        let m1_cards: Vec<&CardRow> = st
            .cards
            .iter()
            .filter(|c| c.milestone == Some(Milestone::M1))
            .collect();
        assert_eq!(m1_cards.len() as i64, m1.total);
        for c in &m1_cards {
            assert_eq!(c.state, CardState::Merged, "{} is not merged", c.card_id);
        }
        let proof = preview.proof.as_ref().expect("PreviewInfo.proof");
        assert_eq!(
            (&proof.bundle_id, proof.milestone, proof.card_id.as_ref()),
            (bundle_id, Milestone::M1, None)
        );
        assert!(proof.sha.starts_with(short_sha.as_str()), "{}", proof.sha);
        assert!(
            proof.sha.len() == 40 && proof.sha.bytes().all(|b| b.is_ascii_hexdigit()),
            "a git object id: {}",
            proof.sha
        );
        for a in &proof.artifacts {
            assert_eq!(a.sha, proof.sha, "{}", a.artifact_id);
            // The proof's start command is the engine's own (shlex.join of its argv, §27.8), not
            // the person's preview command with its `cd`.
            if let Some(c) = &a.command {
                assert_eq!(c.display, c.argv.join(" "), "{}", a.artifact_id);
            }
            if a.required {
                assert!(
                    a.status == "pass" && !a.flaky,
                    "{} blocks the preview",
                    a.artifact_id
                );
            }
        }
        assert!(
            proof
                .artifacts
                .iter()
                .any(|a| a.status == "skipped" && !a.required)
        );
        assert_eq!(proof.unexercised_transitions, ["loading->error"]);
        let run = preview.run.as_ref().expect("a run command");
        assert!(
            run.display.contains(&preview.path_display),
            "{}",
            run.display
        );
        assert!(
            preview
                .url
                .as_deref()
                .is_some_and(|u| u.starts_with("http://127.0.0.1:"))
        );
        let arena = preview.arena.as_ref().expect("PreviewInfo.arena");
        assert_eq!(
            (arena.card_id.as_str(), arena.winner, arena.by.as_deref()),
            ("C00011", Some(0), Some("judge"))
        );
        assert!(
            (3..=6).contains(&arena.rubric.len()),
            "3 to 6 rubric items (§25.5)"
        );

        // Non-blocking: one fyi line, nothing to decide, and the M2 card keeps working afterwards.
        assert!(st.todo.decide_now.is_empty());
        let item = st
            .todo
            .fyi
            .iter()
            .find(|i| i.kind == TodoKind::M1Preview)
            .unwrap();
        assert_eq!(card_in(&st, "C00015").state, CardState::Running);
        assert!(
            sent[shown..]
                .iter()
                .any(|b| matches!(b, UxEventBody::Activity { card_id, .. } if card_id == "C00015"))
        );
        // Enter opens the proof block first, `c` copies the run command, the diff is one key (`d`)
        // behind; nothing on the line sends an action, so orch never runs the command (§31 I5).
        assert_eq!(
            (
                item.actions[0].key.as_str(),
                item.actions[0].query.as_deref()
            ),
            ("enter", Some("proof"))
        );
        let diff = item
            .actions
            .iter()
            .position(|a| a.query.as_deref() == Some("diff"))
            .expect("a diff key");
        assert!(diff > 0 && item.actions[diff].key == "d");
        let copies: Vec<&CommandSpec> = item
            .actions
            .iter()
            .filter_map(|a| a.copy.as_ref())
            .collect();
        assert_eq!(copies, [run]);
        assert!(item.actions.iter().all(|a| a.action.is_none()));

        // Inside: `o` on the screenshot gets the engine's own file for that artifact id; a text proof
        // is read with proof_text, it has no file to open.
        let queried: ProofBundle = serde_json::from_value(
            mock.query("proof", &serde_json::json!({ "bundle_id": bundle_id }))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(&queried, proof);
        let shot = proof
            .artifacts
            .iter()
            .find(|a| a.kind == ProofKind::Screenshot)
            .unwrap();
        let r = mock
            .act(&request(
                "o",
                ActionKind::ProofOpen,
                None,
                ActionParams::ProofOpen {
                    artifact_id: shot.artifact_id.clone(),
                },
            ))
            .unwrap();
        assert_eq!(r.status, ActionStatus::Done);
        let Some(ActionResult::ProofFilePath { path }) = r.result else {
            panic!("no path: {:?}", r.result)
        };
        assert!(
            path.ends_with(&format!("/{}", shot.file.as_deref().unwrap())),
            "{path}"
        );
        let http = proof
            .artifacts
            .iter()
            .find(|a| a.kind == ProofKind::HttpCheck)
            .unwrap();
        assert!(http.file.is_none());
        let full: DisplayText = serde_json::from_value(
            mock.query(
                "proof_text",
                &serde_json::json!({ "artifact_id": http.artifact_id }),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(full.origin, TextOrigin::Worker);
        let d: DiffView = serde_json::from_value(
            mock.query("diff", &serde_json::json!({ "goal_id": "G1" }))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(&d.head_short, short_sha);
        all_used(&mock);
    }

    fn feedback(id: &str) -> ActionRequest {
        request(
            id,
            ActionKind::FeedbackSubmit,
            None,
            ActionParams::FeedbackSubmit {
                goal_id: "G1".into(),
                text: "지도 핀 색을 평점에 따라 바꿔 줘".into(),
            },
        )
    }

    /// The receipt, banner and card events after `seq`, in order, and the affected cards of each
    /// `receipt` event.
    fn receipt_trail(mock: &mut MockEngine, seq: i64) -> (Vec<String>, Vec<Vec<String>>) {
        let (mut trail, mut affected) = (Vec::new(), Vec::new());
        for e in mock.events(seq).unwrap() {
            match e.body {
                UxEventBody::Receipt {
                    receipt_id,
                    goal_id,
                    state,
                    affected_cards,
                    ..
                } => {
                    trail.push(format!("receipt {receipt_id} {goal_id} {state}"));
                    affected.push(affected_cards);
                }
                UxEventBody::Banner { banner } => {
                    trail.push(format!("banner {} {}", banner.banner_id, banner.kind))
                }
                UxEventBody::CardUpsert { card } => trail.push(format!("card {}", card.card_id)),
                _ => {}
            }
        }
        (trail, affected)
    }

    #[test]
    fn feedback_applied_changes_only_unstarted_cards_and_the_received_receipt_turns_applied() {
        let mut mock = MockEngine::load("feedback_applied").unwrap();
        let before = mock.snapshot().unwrap();
        let r = mock.act(&feedback("f")).unwrap();
        assert_eq!(r.status, ActionStatus::Accepted, "Planner Lite runs after");
        assert_eq!(r.receipt.unwrap().receipt_id, "F12");
        let (trail, affected) = receipt_trail(&mut mock, before.seq);
        assert_eq!(
            trail,
            [
                "receipt F12 G1 received",
                "banner receipt:F12 receipt",
                "card C00016",
                "card C00018",
                "receipt F12 G1 applied",
                "banner receipt:F12 receipt",
            ]
        );
        assert_eq!(affected, [vec![], vec!["C00016", "C00018"]]);
        // Only cards that had not started (waiting, ready) change, keeping their lineage, or are new;
        // the running C00013, its pinned test card and the merged M1 cards stay exactly as they were
        // (§25.5 step 3).
        let after = mock.state().clone();
        let changed = &affected[1];
        // A changed or added card passes §3.2 again: a new build card gets its acceptance tests from
        // a test card of its milestone that has not started and is among the changed ones (rule 3).
        for id in changed {
            let c = card_in(&after, id);
            if c.kind == CardKind::Build && !before.cards.iter().any(|o| &o.card_id == id) {
                assert!(
                    changed.iter().map(|t| card_in(&after, t)).any(|t| {
                        t.kind == CardKind::Test
                            && t.milestone == c.milestone
                            && matches!(t.state, CardState::Waiting | CardState::Ready)
                    }),
                    "new build card {id} has no acceptance-test card"
                );
            }
        }
        for c in &after.cards {
            let old = before.cards.iter().find(|o| o.card_id == c.card_id);
            if changed.contains(&c.card_id) {
                assert!(
                    matches!(c.state, CardState::Waiting | CardState::Ready),
                    "{}",
                    c.card_id
                );
                if let Some(o) = old {
                    assert!(matches!(o.state, CardState::Waiting | CardState::Ready));
                    assert_eq!(o.lineage_id, c.lineage_id, "the lineage goes on");
                    assert_ne!(o.title, c.title);
                }
            } else {
                assert_eq!(old, Some(c), "{} was touched", c.card_id);
            }
        }
        assert_eq!(after.cards.len(), before.cards.len() + 1);
        assert_eq!(card_in(&after, "C00013").state, CardState::Running);
        assert_eq!(after.goals[0].cards_total, before.goals[0].cards_total + 1);
        // The received banner is replaced by the result, not stacked.
        assert_eq!(after.banners.len(), 1);
        assert!(after.banners[0].expires_at.is_some());
        all_used(&mock);
    }

    #[test]
    fn feedback_archived_touches_no_card_and_keeps_the_feedback_as_a_memo() {
        let mut mock = MockEngine::load("feedback_archived").unwrap();
        let before = mock.snapshot().unwrap();
        assert!(
            before
                .cards
                .iter()
                .all(|c| !matches!(c.state, CardState::Waiting | CardState::Ready)),
            "nothing left that Planner Lite may change"
        );
        let r = mock.act(&feedback("f")).unwrap();
        assert_eq!(
            (r.status, r.receipt.unwrap().receipt_id.as_str()),
            (ActionStatus::Accepted, "F13")
        );
        let (trail, affected) = receipt_trail(&mut mock, before.seq);
        assert_eq!(
            trail,
            [
                "receipt F13 G1 received",
                "banner receipt:F13 receipt",
                "receipt F13 G1 archived",
                "banner receipt:F13 receipt",
            ]
        );
        assert!(affected.iter().all(Vec::is_empty));
        let after = mock.state();
        assert_eq!(after.cards, before.cards);
        assert_eq!(after.goals, before.goals);
        assert_eq!(after.banners.len(), 1);
        all_used(&mock);
    }

    fn decide(id: &str, request_id: &str, decision: &str) -> ActionRequest {
        request(
            id,
            ActionKind::PackageDecide,
            Some(&format!("package_request:{request_id}")),
            ActionParams::PackageDecide {
                request_id: request_id.into(),
                decision: decision.into(),
            },
        )
    }

    /// `(key, action, the one decision the key sends)` of a package item.
    fn package_keys(item: &TodoItem) -> Vec<(&str, Option<ActionKind>, Vec<&str>)> {
        item.actions
            .iter()
            .map(|a| {
                let values = a
                    .params
                    .iter()
                    .filter(|p| p.name == "decision")
                    .flat_map(|p| p.choices.iter().map(|c| c.value.as_str()))
                    .collect();
                (a.key.as_str(), a.action, values)
            })
            .collect()
    }

    /// A package request asks with one key and no modal: `Enter` approves, `x` rejects (§25.5
    /// package step 3 "1키 승인", §27.5 package_decide: no human confirm).
    #[track_caller]
    fn assert_one_key_package_decision(item: &TodoItem) {
        assert_eq!(
            package_keys(item),
            [
                ("enter", Some(ActionKind::PackageDecide), vec!["approve"]),
                ("x", Some(ActionKind::PackageDecide), vec!["reject"]),
            ]
        );
        assert!(
            item.actions
                .iter()
                .all(|a| !a.needs_confirm && !a.human_only && !a.destructive),
            "one key, no modal"
        );
    }

    /// A package of the machine asks for `y` or `n` alone, and the word for the yes says who runs
    /// the command (§25.5 package step 4).
    #[track_caller]
    fn assert_yes_or_no(item: &TodoItem, yes: MessageKey) {
        assert_eq!(
            package_keys(item)[..2],
            [
                ("y", Some(ActionKind::PackageDecide), vec!["approve"]),
                ("n", Some(ActionKind::PackageDecide), vec!["reject"]),
            ]
        );
        assert_eq!(item.actions[0].params[0].choices[0].label.key, yes);
        assert!(
            item.actions
                .iter()
                .all(|a| !a.needs_confirm && !a.human_only && !a.destructive),
            "one key, no modal"
        );
    }

    /// The title says the change in its key and the worker's requirement as worker text, so a
    /// removal never reads as an addition (§27.12).
    #[track_caller]
    fn assert_title_says_the_request(item: &TodoItem, p: &PackageRequest) {
        let want = match (item.kind, p.change) {
            (TodoKind::PackageRequest, PackageChange::Add) => MessageKey::TodoPackageRequestTitle,
            (TodoKind::PackageRequest, PackageChange::Upgrade) => {
                MessageKey::TodoPackageRequestUpgradeTitle
            }
            (TodoKind::PackageRequest, PackageChange::Remove) => {
                MessageKey::TodoPackageRequestRemoveTitle
            }
            (TodoKind::PackageAutoInstalled, PackageChange::Add) => {
                MessageKey::TodoPackageAutoInstalledTitle
            }
            (TodoKind::PackageAutoInstalled, PackageChange::Upgrade) => {
                MessageKey::TodoPackageAutoInstalledUpgradeTitle
            }
            (TodoKind::PackageAutoInstalled, PackageChange::Remove) => {
                MessageKey::TodoPackageAutoInstalledRemoveTitle
            }
            (k, _) => panic!("{k:?} is not a package item"),
        };
        assert_eq!(item.title.key, want, "{}", p.request_id);
        assert_eq!(
            item.title.args.get("card_id"),
            Some(&Scalar::Str(p.card_id.clone()))
        );
        let spec = p.version_spec.as_deref().unwrap_or_default();
        let requirement = match p.ecosystem {
            _ if spec.is_empty() => p.name.clone(),
            Ecosystem::Pypi | Ecosystem::System => format!("{}{spec}", p.name),
            _ => format!("{}@{spec}", p.name),
        };
        assert_eq!(
            item.title.text_args.get("package"),
            Some(&DisplayText::new(requirement, TextOrigin::Worker)),
            "{}",
            p.request_id
        );
    }

    /// Every package to-do in every state of every scenario, so each ecosystem's notation and
    /// every change's key are checked wherever a scenario shows one (home_running's npm D3
    /// included), not only in the package flows.
    #[test]
    fn every_package_item_in_every_scenario_titles_its_request() {
        let mut seen = std::collections::BTreeSet::new();
        for name in scenario_names().unwrap() {
            for st in states_of(&name) {
                for item in st.todo.decide_now.iter().chain(&st.todo.fyi) {
                    if let Some(p) = &item.package {
                        assert_title_says_the_request(item, p);
                        seen.insert((name.clone(), p.request_id.clone()));
                    }
                }
            }
        }
        // home_running D3, package_request_review D7 and D8, package_auto_logged D7 and D8.
        assert!(seen.len() >= 5, "{seen:?}");
    }

    /// The card waiting for a package is the request's card, still holding the attempt that asked.
    #[track_caller]
    fn assert_waits_for_its_request(st: &Snapshot, p: &PackageRequest) {
        let c = card_in(st, &p.card_id);
        assert_eq!(
            (c.goal_id.as_str(), c.attempt_id.as_deref()),
            (p.goal_id.as_str(), Some(p.attempt_id.as_str())),
            "{} asked from another attempt",
            p.request_id
        );
        // Asking for a package is not a failure: the card waits for the environment, unheld.
        assert_eq!((c.state, c.hold.as_ref()), (CardState::WaitingEnv, None));
    }

    #[test]
    fn package_request_review_waits_for_one_key_approve_or_reject_and_counts_no_strike() {
        let mut mock = MockEngine::load("package_request_review").unwrap();
        assert_eq!(
            mock.state().goals[0].approval_mode,
            ApprovalMode::ReviewImportant
        );
        mock.play_to_end().unwrap();
        assert!(mock.requests().is_empty());
        for s in states_of("package_request_review") {
            assert!(
                !s.todo
                    .fyi
                    .iter()
                    .any(|i| i.kind == TodoKind::PackageAutoInstalled),
                "nothing installs by itself in review mode"
            );
        }
        let st = mock.state().clone();
        let items: Vec<&TodoItem> = st
            .todo
            .decide_now
            .iter()
            .filter(|i| i.kind == TodoKind::PackageRequest)
            .collect();
        let mut changes = Vec::new();
        for item in &items {
            let p = item
                .package
                .as_ref()
                .expect("the request rides on the item");
            assert_eq!(item.item_id, format!("package_request:{}", p.request_id));
            assert_eq!(
                item.target,
                Some(TargetRef::new(ids::Kind::PackageRequest, p.request_id.as_str()).unwrap())
            );
            assert_eq!(
                (p.state.as_str(), p.decided_by.as_deref()),
                ("pending", None)
            );
            assert_eq!(p.reason.origin, TextOrigin::Worker);
            assert_waits_for_its_request(&st, p);
            assert_one_key_package_decision(item);
            assert_title_says_the_request(item, p);
            changes.push((p.name.as_str(), p.change));
        }
        assert_eq!(
            changes,
            [
                ("pandas", PackageChange::Add),
                ("numpy", PackageChange::Upgrade)
            ]
        );

        let r = mock.act(&decide("a", "D7", "approve")).unwrap();
        assert_eq!((r.status, r.challenge), (ActionStatus::Accepted, None));
        assert_eq!(card_in(mock.state(), "C00013").state, CardState::Ready);
        let r = mock.act(&decide("r", "D8", "reject")).unwrap();
        assert_eq!(r.status, ActionStatus::Done);
        assert_eq!(card_in(mock.state(), "C00015").state, CardState::Ready);
        assert!(mock.state().todo.decide_now.is_empty());
        all_used(&mock);
    }

    #[test]
    fn package_auto_logged_installs_a_registry_package_unasked_but_a_system_one_still_asks() {
        let mut mock = MockEngine::load("package_auto_logged").unwrap();
        assert_eq!(mock.state().goals[0].approval_mode, ApprovalMode::Auto);
        mock.play_to_end().unwrap();
        assert!(mock.requests().is_empty(), "nobody pressed a key");
        for s in states_of("package_auto_logged") {
            assert!(
                !s.todo
                    .decide_now
                    .iter()
                    .filter_map(|i| i.package.as_ref())
                    .any(|p| p.ecosystem != Ecosystem::System),
                "a registry package asked the person in Auto"
            );
        }
        let st = mock.state().clone();
        let logged = st
            .todo
            .fyi
            .iter()
            .find(|i| i.kind == TodoKind::PackageAutoInstalled)
            .expect("the automatic install is logged");
        let p = logged.package.as_ref().unwrap();
        assert_title_says_the_request(logged, p);
        assert_eq!(
            (
                p.ecosystem,
                p.change,
                p.state.as_str(),
                p.decided_by.as_deref()
            ),
            (
                Ecosystem::Pypi,
                PackageChange::Add,
                "approved",
                Some("auto_rule")
            )
        );
        assert_eq!(card_in(&st, &p.card_id).state, CardState::Ready);
        assert!(mock.sent().iter().any(|e| matches!(
            &e.body,
            UxEventBody::CardUpsert { card }
                if card.card_id == p.card_id && card.state == CardState::WaitingEnv
        )));
        // A system package is never automatic (§27.9): y or n even in Auto, no modal, and the
        // row shows the command.
        let ask = &st.todo.decide_now[0];
        let sys = ask.package.as_ref().unwrap();
        assert_eq!(
            (ask.kind, sys.ecosystem, sys.state.as_str()),
            (TodoKind::PackageRequest, Ecosystem::System, "pending")
        );
        assert_waits_for_its_request(&st, sys);
        assert_yes_or_no(ask, MessageKey::ValuePackageInstall);
        assert_title_says_the_request(ask, sys);
        let on = |item: &TodoItem| item.package.clone().unwrap().system.unwrap();
        assert_eq!((on(ask).by_hand, on(ask).failed), (None, None));
        // A yes that did not work is told, and asked again.
        let r = mock.act(&decide("a", &sys.request_id, "approve")).unwrap();
        assert_eq!(r.status, ActionStatus::Accepted);
        let again = &mock.state().todo.decide_now[0];
        assert_yes_or_no(again, MessageKey::ValuePackageInstall);
        assert_waits_for_its_request(mock.state(), again.package.as_ref().unwrap());
        assert_eq!(on(again).command, on(ask).command);
        assert_eq!(
            on(again).failed.unwrap().key,
            MessageKey::PackageFailedError
        );
        assert_eq!(on(again).said.unwrap().origin, TextOrigin::Worker);
        let r = mock.act(&decide("b", &sys.request_id, "approve")).unwrap();
        assert_eq!(r.status, ActionStatus::Accepted);
        assert_eq!(card_in(mock.state(), &sys.card_id).state, CardState::Ready);
        assert!(mock.state().todo.decide_now.is_empty());
        // The log line stays until the person clears it.
        let r = mock
            .act(&request(
                "x",
                ActionKind::TodoDismiss,
                None,
                ActionParams::TodoDismiss {
                    item_id: logged.item_id.clone(),
                },
            ))
            .unwrap();
        assert_eq!(r.status, ActionStatus::Done);
        assert!(mock.state().todo.fyi.is_empty());
        all_used(&mock);
    }

    #[test]
    fn package_by_hand_shows_the_command_and_a_yes_without_the_package_asks_again() {
        let mut mock = MockEngine::load("package_by_hand").unwrap();
        mock.play_to_end().unwrap();
        let ask = mock.state().todo.decide_now[0].clone();
        let sys = ask.package.as_ref().unwrap();
        assert_waits_for_its_request(mock.state(), sys);
        assert_yes_or_no(&ask, MessageKey::ValuePackageRan);
        assert_title_says_the_request(&ask, sys);
        let on = sys.system.as_ref().unwrap();
        assert_eq!(
            on.by_hand.as_ref().map(|m| m.key),
            Some(MessageKey::PackageByHandNotRoot)
        );
        let copied = ask.actions[2].copy.as_ref().unwrap();
        assert_eq!(on.command.as_ref(), Some(&copied.display));
        assert_eq!(copied.argv.join(" "), copied.display);

        let id = &sys.request_id;
        assert_eq!(
            mock.act(&decide("a", id, "approve")).unwrap().status,
            ActionStatus::Accepted
        );
        let again = mock.state().todo.decide_now[0].package.clone().unwrap();
        assert_eq!(
            again.system.unwrap().failed.map(|m| m.key),
            Some(MessageKey::PackageFailedNotFound)
        );
        mock.act(&decide("b", id, "approve")).unwrap();
        assert_eq!(card_in(mock.state(), &sys.card_id).state, CardState::Ready);
        assert!(mock.state().todo.decide_now.is_empty());
        all_used(&mock);
    }

    #[test]
    fn skills_confirm_batch_confirms_the_preselected_skills_with_one_enter_and_no_modal() {
        let mut mock = MockEngine::load("skills_confirm_batch").unwrap();
        let st = mock.snapshot().unwrap();
        assert!(st.todo.decide_now.is_empty(), "a scan never blocks");
        let item = st
            .todo
            .fyi
            .iter()
            .find(|i| i.kind == TodoKind::SkillsConfirm)
            .unwrap()
            .clone();
        // Enter opens the list; inside, Enter sends skills_confirm: neutral, no modal (§24.4).
        assert_eq!(
            (
                item.actions[0].key.as_str(),
                item.actions[0].query.as_deref()
            ),
            ("enter", Some("skills"))
        );
        let send = item
            .actions
            .iter()
            .find(|a| a.action == Some(ActionKind::SkillsConfirm))
            .unwrap();
        assert_eq!(send.key, "enter");
        assert!(!send.human_only && !send.needs_confirm);
        let skills: Vec<PersonalSkill> =
            serde_json::from_value(mock.query("skills", &serde_json::Value::Null).unwrap())
                .unwrap();
        let states: Vec<SkillState> = skills.iter().map(|s| s.state).collect();
        use SkillState as K;
        assert_eq!(states, [K::Confirmed, K::Changed, K::Pending, K::Disabled]);
        // Preselected: the skills waiting for a confirm. Confirmed and disabled ones are not sent.
        let picked: Vec<&PersonalSkill> = skills
            .iter()
            .filter(|s| matches!(s.state, K::Pending | K::Changed))
            .collect();
        let confirm = |id: &str, sha256s: Vec<String>| {
            request(
                id,
                ActionKind::SkillsConfirm,
                Some(&item.item_id),
                ActionParams::SkillsConfirm {
                    skill_ids: picked.iter().map(|s| s.skill_id.clone()).collect(),
                    sha256s,
                },
            )
        };
        let seen: Vec<String> = picked.iter().map(|s| s.sha256.clone()).collect();
        // A list drawn before `verify` changed again carries an old hash: stale, nothing confirmed.
        let mut old = seen.clone();
        old[0] = "0".repeat(64);
        let r = mock.act(&confirm("old", old)).unwrap();
        assert_eq!(r.status, ActionStatus::Stale);
        assert!(mock.state().todo.fyi.contains(&item));
        let r = mock.act(&confirm("now", seen)).unwrap();
        assert_eq!((r.status, r.challenge), (ActionStatus::Done, None));
        assert!(
            !mock
                .state()
                .todo
                .fyi
                .iter()
                .any(|i| i.kind == TodoKind::SkillsConfirm)
        );
        all_used(&mock);
    }

    /// The rows a real engine derives from the cards and the to-do items agree with them in `st`
    /// (§27.3 Counters, GoalRow, MilestoneRow, OrchestrationView), the plan pairs every build card
    /// with an acceptance-test card of its milestone, pinned before the build card may start
    /// (§3.1, §3.2 rule 3), and every goal, card and request a to-do item names is there.
    #[track_caller]
    fn assert_rows_follow_the_cards(st: &Snapshot, at: &str) {
        let count = |f: &dyn Fn(&CardRow) -> bool| st.cards.iter().filter(|c| f(c)).count() as i64;
        let running = count(&|c| c.state == CardState::Running);
        let c = &st.counters;
        assert_eq!(
            (c.running, c.judging, c.held, c.merge_queue, c.waiting_human),
            (
                running,
                count(&|c| c.state == CardState::Judging),
                count(&|c| c.state == CardState::Held),
                count(&|c| matches!(c.state, CardState::Queued | CardState::Merging)),
                st.todo.decide_now.len() as i64
            ),
            "{at}: counters (running, judging, held, merge queue, waiting for the person)"
        );
        let o = &st.orchestration;
        for w in &o.workers_by_model {
            let on = count(&|c| {
                c.state == CardState::Running
                    && c.model.as_ref().is_some_and(|m| {
                        m.requested.as_deref() == Some(w.label.as_str()) && m.vendor == w.vendor
                    })
            });
            assert_eq!(w.running, on, "{at}: workers of {}", w.label);
        }
        assert_eq!(
            o.workers_by_model.iter().map(|w| w.running).sum::<i64>(),
            running,
            "{at}: workers by model"
        );
        assert_eq!(
            o.roles.iter().map(|r| r.running_attempts).sum::<i64>(),
            running,
            "{at}: running attempts by role"
        );
        for card in st.cards.iter().filter(|c| c.state == CardState::Running) {
            assert!(
                card.attempt_id.is_some() && card.route.is_some() && card.model.is_some(),
                "{at}: {} runs without an attempt",
                card.card_id
            );
        }
        for g in &st.goals {
            let mine: Vec<&CardRow> = st.cards.iter().filter(|c| c.goal_id == g.goal_id).collect();
            let of = |f: &dyn Fn(&CardRow) -> bool| mine.iter().filter(|c| f(c)).count() as i64;
            // Few cards here, so the snapshot holds every card of the goal (§27.1).
            assert_eq!(
                (g.cards_total, g.cards_merged),
                (mine.len() as i64, of(&|c| c.state == CardState::Merged)),
                "{at}: {} totals",
                g.goal_id
            );
            let mut milestones: Vec<Milestone> = mine.iter().filter_map(|c| c.milestone).collect();
            milestones.sort();
            milestones.dedup();
            let want: Vec<(Milestone, i64, i64, i64, i64)> = milestones
                .iter()
                .map(|m| {
                    let at_m = |s: Option<CardState>| {
                        of(&|c| c.milestone == Some(*m) && s.is_none_or(|s| c.state == s))
                    };
                    (
                        *m,
                        at_m(None),
                        at_m(Some(CardState::Merged)),
                        at_m(Some(CardState::Running)),
                        at_m(Some(CardState::Held)),
                    )
                })
                .collect();
            let have: Vec<(Milestone, i64, i64, i64, i64)> = g
                .milestones
                .iter()
                .map(|r| (r.milestone, r.total, r.merged, r.running, r.held))
                .collect();
            assert_eq!(have, want, "{at}: {} milestone rows", g.goal_id);
            for b in mine.iter().filter(|c| c.kind == CardKind::Build) {
                let started = !matches!(b.state, CardState::Waiting | CardState::Cancelled);
                assert!(
                    mine.iter().any(|t| {
                        t.kind == CardKind::Test
                            && t.milestone == b.milestone
                            && (!started
                                || matches!(t.state, CardState::Pinned | CardState::Merged))
                    }),
                    "{at}: build card {} ({:?}) has no acceptance-test card for its state",
                    b.card_id,
                    b.state
                );
            }
            if g.preview_ready {
                assert!(
                    mine.iter()
                        .filter(|c| c.milestone == Some(Milestone::M1))
                        .all(|c| c.state == CardState::Merged),
                    "{at}: a preview before M1 merged"
                );
            }
        }
        for item in st.todo.decide_now.iter().chain(&st.todo.fyi) {
            let goal_there = |id: &str| st.goals.iter().any(|g| g.goal_id == id);
            if let Some(t) = &item.target {
                let there = match t.kind {
                    ids::Kind::Goal => goal_there(&t.id),
                    ids::Kind::Card => st.cards.iter().any(|c| c.card_id == t.id),
                    ids::Kind::PackageRequest => {
                        item.package.as_ref().map(|p| p.request_id.as_str()) == Some(t.id.as_str())
                    }
                    _ => true,
                };
                assert!(there, "{at}: {} names a missing {}", item.item_id, t.id);
            }
            if let Some(p) = &item.package {
                assert!(
                    goal_there(&p.goal_id) && st.cards.iter().any(|c| c.card_id == p.card_id),
                    "{at}: {} asks for a missing card",
                    item.item_id
                );
            }
            if item.kind == TodoKind::M1Preview {
                let g = item.target.as_ref().expect("the preview's goal");
                assert!(
                    st.goals
                        .iter()
                        .any(|r| r.goal_id == g.id && r.preview_ready),
                    "{at}: a preview line without a ready preview"
                );
            }
        }
    }

    /// The states a client sees between batches of events: the start, the end of each scripted
    /// moment and the end of each response's events, in file order. Inside a batch the rows catch up
    /// one event at a time (a `card_upsert` comes before its `counters`).
    fn settled_states(name: &str) -> Vec<Snapshot> {
        let mut mock = MockEngine::load(name).unwrap();
        mock.play_to_end().unwrap();
        let mut st = mock.scenario_start();
        let mut states = vec![st.clone()];
        let sent = mock.sent();
        for (i, e) in sent.iter().enumerate() {
            st = reduce(&st, e).unwrap();
            if sent.get(i + 1).is_none_or(|next| next.at != e.at) {
                states.push(st.clone());
            }
        }
        let text = std::fs::read_to_string(orch_mock::scenario_dir().join(format!("{name}.json")))
            .unwrap();
        let raw: serde_json::Value = serde_json::from_str(&text).unwrap();
        for r in raw["responses"].as_array().into_iter().flatten() {
            for body in r["events"].as_array().into_iter().flatten() {
                let e = UxEvent {
                    run_id: st.run_id.clone(),
                    seq: st.seq + 1,
                    at: st.at,
                    body: serde_json::from_value(body.clone()).unwrap(),
                };
                st = reduce(&st, &e).unwrap();
            }
            states.push(st.clone());
        }
        states
    }

    #[test]
    fn m1_feedback_package_and_skills_rows_follow_the_cards_in_every_state() {
        for name in [
            "m1_preview_web",
            "feedback_applied",
            "feedback_archived",
            "package_request_review",
            "package_auto_logged",
            "package_by_hand",
            "skills_confirm_batch",
        ] {
            for (i, st) in settled_states(name).iter().enumerate() {
                assert_rows_follow_the_cards(st, &format!("{name} state {i}"));
            }
        }
    }
}

/// Screen 5, landing, undo, proof, trusted base, lessons and past briefings (DESIGN.md §27.13).
mod screen5 {
    use super::*;

    // ---- Screen 5, landing, undo and the past briefings (DESIGN.md §25.6, §26.6, §27.10) ----

    fn query_as<T: serde::de::DeserializeOwned>(mock: &mut MockEngine, name: &str) -> T {
        let v = mock.query(name, &serde_json::Value::Null).unwrap();
        serde_json::from_value(v).unwrap_or_else(|e| panic!("query {name}: {e}"))
    }

    fn briefing_of(mock: &mut MockEngine) -> Briefing {
        query_as(mock, "briefing")
    }

    /// Where the first sent event that matches is in the stream.
    #[track_caller]
    fn sent_at(mock: &MockEngine, want: impl Fn(&UxEventBody) -> bool) -> usize {
        mock.sent()
            .iter()
            .position(|e| want(&e.body))
            .expect("event not sent")
    }

    /// Where the last sent event that matches is in the stream.
    #[track_caller]
    fn sent_last(mock: &MockEngine, want: impl Fn(&UxEventBody) -> bool) -> usize {
        mock.sent()
            .iter()
            .rposition(|e| want(&e.body))
            .expect("event not sent")
    }

    /// The last `merged` signal: (merge_id, card_id, short_sha).
    #[track_caller]
    fn last_merge(mock: &MockEngine) -> (String, String, String) {
        let i = sent_last(mock, |e| matches!(e, UxEventBody::Merged { .. }));
        match &mock.sent()[i].body {
            UxEventBody::Merged {
                merge_id,
                card_id,
                short_sha,
                ..
            } => (merge_id.clone(), card_id.clone(), short_sha.clone()),
            _ => unreachable!(),
        }
    }

    /// `landing` signals sent after `seq`: (landing_seq, target, state).
    fn landings_after(mock: &MockEngine, seq: i64) -> Vec<(i64, LandingTarget, LandingStateKind)> {
        mock.sent()
            .iter()
            .filter(|e| e.seq > seq)
            .filter_map(|e| match &e.body {
                UxEventBody::Landing {
                    landing_seq,
                    target,
                    state,
                    ..
                } => Some((*landing_seq, *target, *state)),
                _ => None,
            })
            .collect()
    }

    fn specs_with_key<'a>(specs: &'a [ActionSpec], key: &str) -> Vec<&'a ActionSpec> {
        specs.iter().filter(|s| s.key == key).collect()
    }

    /// Home keys an item or briefing action may not take (DESIGN.md §26.11 item key rule).
    const HOME_KEYS: [&str; 10] = ["s", "p", "g", "m", "w", "e", "o", "b", "u", "q"];

    fn goal_row<'a>(st: &'a Snapshot, goal_id: &str) -> &'a GoalRow {
        st.goals
            .iter()
            .find(|g| g.goal_id == goal_id)
            .unwrap_or_else(|| panic!("no goal {goal_id}"))
    }

    fn cards_of<'a>(st: &'a Snapshot, goal_id: &str) -> Vec<&'a CardRow> {
        st.cards.iter().filter(|c| c.goal_id == goal_id).collect()
    }

    fn fyi_has(st: &Snapshot, item_id: &str) -> bool {
        st.todo.fyi.iter().any(|i| i.item_id == item_id)
    }

    fn confirm_of(id: &str, challenge: &ConfirmChallenge) -> ActionRequest {
        request(
            id,
            ActionKind::Confirm,
            None,
            ActionParams::Confirm {
                challenge_id: challenge.challenge_id.clone(),
            },
        )
    }

    fn artifact_of(bundle: &ProofBundle, kind: ProofKind) -> &ProofArtifact {
        bundle.artifacts.iter().find(|a| a.kind == kind).unwrap()
    }

    fn arg_int(m: &MessageRef, name: &str) -> i64 {
        match m.args.get(name) {
            Some(Scalar::Int(v)) => *v,
            other => panic!("{:?} arg {name}: {other:?}", m.key),
        }
    }

    /// A time or size arg: a numeric string in the unit its name gives (DESIGN.md §27.12).
    fn arg_num(m: &MessageRef, name: &str) -> f64 {
        match m.args.get(name) {
            Some(Scalar::Str(v)) => v
                .parse()
                .unwrap_or_else(|e| panic!("{:?} arg {name} {v:?}: {e}", m.key)),
            other => panic!("{:?} arg {name}: {other:?}", m.key),
        }
    }

    fn required_kinds(bundle: &ProofBundle) -> Vec<ProofKind> {
        bundle
            .artifacts
            .iter()
            .filter(|a| a.required)
            .map(|a| a.kind)
            .collect()
    }

    /// The decide-now item the briefing's `1` button goes to: highest level, then oldest (§26.4).
    fn most_urgent(st: &Snapshot) -> &TodoItem {
        let rank = |l: Level| match l {
            Level::High => 0,
            Level::Warn => 1,
            _ => 2,
        };
        st.todo
            .decide_now
            .iter()
            .min_by(|a, b| {
                (rank(a.level), a.created_at)
                    .partial_cmp(&(rank(b.level), b.created_at))
                    .unwrap()
            })
            .unwrap()
    }

    /// The ids of every briefing a scenario answers (`briefing` and `briefings`), decoded.
    fn briefings_of(mock: &mut MockEngine) -> Vec<Briefing> {
        let mut out = Vec::new();
        if let Ok(v) = mock.query("briefing", &serde_json::Value::Null) {
            out.push(serde_json::from_value(v).unwrap());
        }
        if let Ok(v) = mock.query("briefings", &serde_json::Value::Null) {
            out.extend(serde_json::from_value::<Vec<Briefing>>(v).unwrap());
        }
        out
    }

    /// The newest 'for your information' item: the top of that list (§26.4, newest first). Ties are
    /// refused, so the top is never left to the order of arrival.
    #[track_caller]
    fn newest_fyi(st: &Snapshot) -> &TodoItem {
        let top = st
            .todo
            .fyi
            .iter()
            .max_by(|a, b| a.created_at.partial_cmp(&b.created_at).unwrap())
            .unwrap();
        assert_eq!(
            st.todo
                .fyi
                .iter()
                .filter(|i| i.created_at == top.created_at)
                .count(),
            1,
            "one newest item"
        );
        top
    }

    /// A target that names a goal or a card names one the snapshot has.
    #[track_caller]
    fn assert_target_exists(st: &Snapshot, t: &TargetRef, what: &str) {
        match t.kind {
            ids::Kind::Goal => assert!(
                st.goals.iter().any(|g| g.goal_id == t.id),
                "{what}: no goal {}",
                t.id
            ),
            ids::Kind::Card => assert!(
                st.cards.iter().any(|c| c.card_id == t.id),
                "{what}: no card {}",
                t.id
            ),
            _ => {}
        }
    }

    const IN_FLIGHT: [CardState; 7] = [
        CardState::Running,
        CardState::Checking,
        CardState::RedCheck,
        CardState::Judging,
        CardState::Queued,
        CardState::Merging,
        CardState::WaitingEnv,
    ];

    /// What the engine derives from the cards agrees with them, for scenarios that keep every card of
    /// their goals: milestone rows (a pinned test card is not in flight), goal totals, the M1 preview
    /// flag, the counters, the workers, the cards' goals and the items' targets. The engine started
    /// before every goal that runs in it, so none looks interrupted.
    #[track_caller]
    fn assert_agrees(st: &Snapshot, what: &str) {
        for c in &st.cards {
            assert!(
                st.goals.iter().any(|g| g.goal_id == c.goal_id),
                "{what}: {} without its goal",
                c.card_id
            );
        }
        for g in &st.goals {
            let cards = cards_of(st, &g.goal_id);
            let gid = &g.goal_id;
            if cards.is_empty() {
                assert!(
                    g.cards_total == 0 && g.cards_merged == 0 && !g.preview_ready,
                    "{what}: {gid} has no cards"
                );
                continue;
            }
            let rows: Vec<MilestoneRow> = [Milestone::M1, Milestone::M2, Milestone::M3]
                .into_iter()
                .map(|m| {
                    let mc: Vec<&&CardRow> =
                        cards.iter().filter(|c| c.milestone == Some(m)).collect();
                    let n =
                        |f: &dyn Fn(&CardRow) -> bool| mc.iter().filter(|c| f(c)).count() as i64;
                    MilestoneRow {
                        milestone: m,
                        total: mc.len() as i64,
                        merged: n(&|c| c.state == CardState::Merged),
                        running: n(&|c| IN_FLIGHT.contains(&c.state)),
                        held: n(&|c| c.state == CardState::Held),
                    }
                })
                .collect();
            assert_eq!(g.milestones, rows, "{what}: {gid} milestone rows");
            let merged = rows.iter().map(|r| r.merged).sum::<i64>();
            assert_eq!(
                (g.cards_total, g.cards_merged),
                (cards.len() as i64, merged),
                "{what}: {gid} totals"
            );
            assert_eq!(
                g.preview_ready,
                rows[0].total > 0 && rows[0].merged == rows[0].total,
                "{what}: {gid} preview_ready follows M1"
            );
            if matches!(g.phase, GoalPhase::Running | GoalPhase::Briefing) {
                assert!(
                    st.engine.started_at.is_some_and(|t| t <= g.started_at),
                    "{what}: {gid} started before the engine"
                );
            }
        }
        let count = |states: &[CardState]| {
            st.cards
                .iter()
                .filter(|c| states.contains(&c.state))
                .count() as i64
        };
        let c = &st.counters;
        assert_eq!(
            (c.running, c.judging, c.merge_queue, c.held, c.waiting_human),
            (
                count(&[CardState::Running]),
                count(&[CardState::Judging]),
                count(&[CardState::Queued, CardState::Merging]),
                count(&[CardState::Held]),
                st.todo.decide_now.len() as i64
            ),
            "{what}: counters"
        );
        assert!(
            (0..=count(&[CardState::Merged])).contains(&c.merged_today),
            "{what}: merged_today"
        );
        let workers: i64 = st
            .orchestration
            .workers_by_model
            .iter()
            .map(|w| w.running)
            .sum();
        assert_eq!(workers, c.running, "{what}: workers");
        for i in st.todo.decide_now.iter().chain(&st.todo.fyi) {
            if let Some(t) = &i.target {
                assert_target_exists(st, t, &format!("{what}: {}", i.item_id));
            }
        }
    }

    /// The screen-5 scenarios keep every card of their goals, so every state they show agrees with
    /// its cards (`assert_agrees`): the start, each moment of the script, and after each scripted
    /// response in file order.
    #[test]
    fn every_screen_5_state_agrees_with_its_cards() {
        let names: Vec<String> = scenario_names()
            .unwrap()
            .into_iter()
            .filter(|n| n.starts_with("s5_") || n.starts_with("brief_"))
            .collect();
        assert_eq!(names.len(), 17, "{names:?}");
        for name in names {
            let path = orch_mock::scenario_dir().join(format!("{name}.json"));
            let sc: orch_mock::Scenario =
                serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
            let start = sc.snapshot.at;
            let mut st = sc.snapshot.clone();
            let step = |st: &Snapshot, at: f64, body: &UxEventBody| {
                let event = UxEvent {
                    run_id: st.run_id.clone(),
                    seq: st.seq + 1,
                    at,
                    body: body.clone(),
                };
                reduce(st, &event).unwrap_or_else(|e| panic!("{name}: {e}"))
            };
            assert_agrees(&st, &format!("{name} start"));
            for (i, s) in sc.script.iter().enumerate() {
                st = step(&st, start + s.after_s, &s.event);
                if sc.script.get(i + 1).is_none_or(|n| n.after_s != s.after_s) {
                    assert_agrees(&st, &format!("{name} at {}", s.after_s));
                }
            }
            for (i, r) in sc.responses.iter().enumerate() {
                for body in &r.events {
                    st = step(&st, st.at, body);
                }
                assert_agrees(&st, &format!("{name} after response {i}"));
            }
        }
    }

    /// A hillclimb tally agrees with the goal's M2 cards: one build card per experiment, the
    /// adopted ones merged, the negative results ended with no merge (DESIGN.md §25.6 ML, §27.14
    /// NEGATIVE_RESULT). Whether the minimum is met is in the key, not in an arg (§27.12).
    #[track_caller]
    fn assert_tally_matches_m2(b: &Briefing, st: &Snapshot) {
        let gid = b.goal_id.as_deref().unwrap();
        let tally = &b
            .items
            .iter()
            .find(|i| i.kind == BriefItemKind::Other("hillclimb".into()))
            .expect("the hillclimb tally")
            .message;
        let experiments: Vec<&CardRow> = cards_of(st, gid)
            .into_iter()
            .filter(|c| c.milestone == Some(Milestone::M2) && c.kind == CardKind::Build)
            .collect();
        let adopted = experiments
            .iter()
            .filter(|c| c.state == CardState::Merged)
            .count() as i64;
        let n = experiments.len() as i64;
        assert_eq!(arg_int(tally, "experiments"), n, "one card per experiment");
        assert_eq!(arg_int(tally, "adopted"), adopted, "adopted ones merged");
        assert_eq!(
            arg_int(tally, "negative_results"),
            n - adopted,
            "a negative result leaves no merge"
        );
        assert!(n >= arg_int(tally, "min_experiments"), "minimum met");
        assert_eq!(tally.key, MessageKey::BriefItemHillclimbMinMet);
    }

    #[test]
    fn every_briefing_follows_the_screen_5_rules() {
        for name in scenario_names().unwrap() {
            let mut mock = MockEngine::load(&name).unwrap();
            mock.play_to_end().unwrap();
            let st = mock.state().clone();
            if let Ok(v) = mock.query("briefings", &serde_json::Value::Null) {
                // `b` lists past briefings newest first (§26.6).
                let list: Vec<Briefing> = serde_json::from_value(v).unwrap();
                assert!(
                    list.windows(2).all(|w| w[0].period_to >= w[1].period_to),
                    "{name}: briefings newest first"
                );
            }
            for b in briefings_of(&mut mock) {
                let id = &b.briefing_id;
                match b.scope {
                    BriefingScope::GoalDone => {
                        // §27.10: the proof block is the last milestone's bundle; trusted_base only here.
                        let proof = b
                            .proof
                            .as_ref()
                            .unwrap_or_else(|| panic!("{name} {id}: proof"));
                        assert_eq!(proof.milestone, Milestone::M3, "{name} {id}");
                        assert_eq!(Some(&proof.goal_id), b.goal_id.as_ref(), "{name} {id}");
                        let tb = b
                            .trusted_base
                            .as_ref()
                            .unwrap_or_else(|| panic!("{name} {id}: trusted_base"));
                        // §25.6 entry: the briefing exists only when every required proof passed, and a
                        // flaky or unrun required proof is not a pass (§27.8 rules 10, 15).
                        for a in &proof.artifacts {
                            if a.required {
                                assert!(
                                    a.status == "pass" && !a.flaky,
                                    "{name} {id}: {}",
                                    a.artifact_id
                                );
                            }
                        }
                        // §27.6 proof order: proof_ready with the same bundle came before briefing_ready.
                        let ready = mock.sent().iter().position(|e| {
                            matches!(&e.body, UxEventBody::BriefingReady { briefing_id, .. } if briefing_id == id)
                        });
                        if let Some(ready) = ready {
                            let proof_at = mock.sent().iter().position(|e| {
                                matches!(&e.body, UxEventBody::ProofReady { bundle_id, milestone: Milestone::M3, .. }
                                    if *bundle_id == proof.bundle_id)
                            });
                            assert!(
                                proof_at.is_some_and(|p| p < ready),
                                "{name} {id}: proof_ready before briefing_ready"
                            );
                        }
                        let gid = b.goal_id.as_deref().unwrap();
                        let g = goal_row(&st, gid);
                        let cards = cards_of(&st, gid);
                        // §25.6 entry: every card ended (merged, or an experiment with no commit).
                        assert!(
                            cards.iter().all(|c| matches!(
                                c.state,
                                CardState::Merged | CardState::Cancelled
                            )),
                            "{name} {id}: every card ended"
                        );
                        // The result summary counts the goal's cards and merges, and its verify share.
                        assert_eq!(
                            (b.stats.cards_done, b.stats.cards_total, b.stats.merges),
                            (cards.len() as i64, g.cards_total, g.cards_merged),
                            "{name} {id}: stats"
                        );
                        assert_eq!(b.verify_share, g.verify_share, "{name} {id}");
                        // Hard-to-undo changes: exactly those of the goal's merged cards (U57).
                        let flagged: Vec<OneWayKind> = cards
                            .iter()
                            .filter(|c| c.state == CardState::Merged)
                            .flat_map(|c| c.one_way.clone())
                            .collect();
                        let listed: Vec<OneWayKind> = b.one_way.iter().map(|f| f.kind).collect();
                        assert_eq!(listed, flagged, "{name} {id}: hard-to-undo changes");
                        // The trusted base names the vendors whose models judged.
                        let mut judges: Vec<String> = Vec::new();
                        for m in b.stats.models.iter().filter(|m| m.verdicts > 0) {
                            if !judges.contains(&m.vendor) {
                                judges.push(m.vendor.clone());
                            }
                        }
                        assert_eq!(tb.judge_vendors, judges, "{name} {id}: judges");
                        // Review mode: a person took every change of the acceptance tests (§25.5 U54).
                        if g.approval_mode == ApprovalMode::ReviewImportant {
                            assert!(
                                b.amendments.iter().all(|a| a.decided_by == "human"),
                                "{name} {id}: decided by a person in review mode"
                            );
                        }
                        // The landing block and keys follow the goal's phase (§25.0, §25.6, U31).
                        let landing = b.landing.as_ref().unwrap();
                        let applies = b
                            .actions
                            .iter()
                            .filter(|s| s.action == Some(ActionKind::LandingApply))
                            .count();
                        let copies: Vec<&Vec<String>> = b
                            .actions
                            .iter()
                            .filter_map(|s| s.copy.as_ref().map(|c| &c.argv))
                            .collect();
                        match g.phase {
                            GoalPhase::Landed => {
                                // On main there is no other branch to switch to.
                                let (want, switch) = match landing.target {
                                    LandingTarget::Main => ("refs/heads/main".to_owned(), None),
                                    _ => {
                                        let branch = format!("orch/{gid}");
                                        (format!("refs/heads/{branch}"), Some(branch))
                                    }
                                };
                                assert_eq!(
                                    (landing.state, landing.r#ref.as_deref(), applies),
                                    (LandingStateKind::Landed, Some(want.as_str()), 0),
                                    "{name} {id}: landed"
                                );
                                let command = switch.map(|branch| {
                                    vec!["git".to_owned(), "switch".to_owned(), branch]
                                });
                                assert_eq!(
                                    copies,
                                    command.iter().collect::<Vec<_>>(),
                                    "{name} {id}: the switch command to copy"
                                );
                            }
                            GoalPhase::Briefing => {
                                assert_eq!(
                                    (landing.target, landing.state),
                                    (g.landing_target, LandingStateKind::NotLanded),
                                    "{name} {id}"
                                );
                                let two = specs_with_key(&b.actions, "2");
                                assert!(
                                    applies == 1
                                        && two.len() == 1
                                        && two[0].action == Some(ActionKind::LandingApply),
                                    "{name} {id}: 2 lands"
                                );
                                assert!(copies.is_empty(), "{name} {id}");
                            }
                            other => panic!("{name} {id}: goal in {other:?}"),
                        }
                        if g.playbook == PlaybookKind::Hillclimb {
                            assert_tally_matches_m2(&b, &st);
                        }
                    }
                    _ => {
                        // §26.6: away and morning cover every goal; the trusted base is goal-done only.
                        assert!(b.goal_id.is_none(), "{name} {id}");
                        assert!(b.trusted_base.is_none(), "{name} {id}");
                        assert!(b.landing.is_none() && b.outputs.is_empty(), "{name} {id}");
                        // What happened in the period: its proof, its merges and their flags.
                        if let Some(p) = &b.proof {
                            assert!(
                                (b.period_from..=b.period_to).contains(&p.created_at),
                                "{name} {id}: a proof of the period"
                            );
                        }
                        let merged: Vec<&CardRow> = st
                            .cards
                            .iter()
                            .filter(|c| c.state == CardState::Merged)
                            .collect();
                        assert!(b.stats.merges <= merged.len() as i64, "{name} {id}: merges");
                        for f in &b.one_way {
                            assert!(
                                merged.iter().any(|c| c.one_way.contains(&f.kind)),
                                "{name} {id}: {:?} on a merged card",
                                f.kind
                            );
                        }
                        for i in &b.items {
                            if let Some(t) = &i.target {
                                assert_target_exists(&st, t, &format!("{name} {id}"));
                            }
                        }
                    }
                }
                if let Some(p) = &b.proof {
                    for a in &p.artifacts {
                        assert_eq!(a.sha, p.sha, "{name} {id}: proof made on the bundle's tree");
                        if a.flaky {
                            assert_ne!(
                                a.status, "pass",
                                "{name} {id}: a flaky proof is not a pass"
                            );
                        }
                    }
                }
                for a in &b.amendments {
                    if a.kind == "weaken" {
                        assert_eq!(
                            a.decided_by, "human",
                            "{name} {id}: weakening is never automatic"
                        );
                    }
                }
                for s in &b.actions {
                    assert!(
                        !HOME_KEYS.contains(&s.key.as_str()),
                        "{name} {id}: key {}",
                        s.key
                    );
                    assert!(!s.human_only || s.needs_confirm, "{name} {id}");
                }
            }
        }
    }

    #[test]
    fn s5_web_opens_only_on_request_with_the_proof_inline_and_the_diff_one_key_away() {
        let mut mock = MockEngine::load("s5_web").unwrap();
        let start = mock.snapshot().unwrap();
        assert_eq!(goal_row(&start, "G3").phase, GoalPhase::Running);
        // The M3 proof is announced first; the briefing follows it (§25.6 entry, §27.6 proof order).
        mock.advance(30.0).unwrap();
        assert_eq!(goal_row(mock.state(), "G3").phase, GoalPhase::Running);
        assert_eq!(mock.state().unread_briefings, 0);
        mock.play_to_end().unwrap();
        let st = mock.state().clone();
        let g = goal_row(&st, "G3");
        assert_eq!(g.phase, GoalPhase::Briefing);
        assert_eq!(g.briefing_id.as_deref(), Some("B7"));
        assert_eq!(st.unread_briefings, 1);
        // Not a modal: a banner and the newest 'for your information' item; nothing to decide.
        assert!(st.banners.iter().any(|b| b.banner_id == "briefing:B7"));
        assert!(st.todo.decide_now.is_empty());
        let newest = newest_fyi(&st);
        assert_eq!(newest.kind, TodoKind::BriefingUnread);
        assert_eq!(newest.target.as_ref().unwrap().id, "B7");
        assert_eq!(newest.actions[0].query.as_deref(), Some("briefing"));
        // Review mode: the goal waits for the landing confirm, also as a landing item (§25.0, §26.4).
        let pending = st
            .todo
            .fyi
            .iter()
            .find(|i| i.item_id == "landing_pending:G3")
            .unwrap();
        assert_eq!(pending.actions[0].action, Some(ActionKind::LandingApply));

        let b = briefing_of(&mut mock);
        assert_eq!(
            (b.scope, b.goal_id.as_deref()),
            (BriefingScope::GoalDone, Some("G3"))
        );
        // The proof bundle and the hard-to-undo change are in the briefing; the diff is only a query.
        let proof = b.proof.as_ref().unwrap();
        let announced = sent_at(&mock, |e| matches!(e, UxEventBody::ProofReady { .. }));
        let ready = sent_at(&mock, |e| matches!(e, UxEventBody::BriefingReady { .. }));
        assert!(announced < ready);
        match &mock.sent()[announced].body {
            UxEventBody::ProofReady { bundle_id, .. } => assert_eq!(bundle_id, &proof.bundle_id),
            _ => unreachable!(),
        }
        let one_way: Vec<OneWayKind> = b.one_way.iter().map(|f| f.kind).collect();
        let flagged: Vec<OneWayKind> = st.cards.iter().flat_map(|c| c.one_way.clone()).collect();
        assert_eq!(
            one_way, flagged,
            "every merged hard-to-undo change is listed"
        );
        let diff: DiffView = query_as(&mut mock, "diff");
        assert!(!diff.files.is_empty());
        // Quick check for the web: command, local URL, smoke result (§25.6 table).
        match &b.outputs[..] {
            [OutputBlock::WebBlock(w)] => {
                assert!(w.url.starts_with("http://127.0.0.1:") && w.smoke_ok);
                assert_eq!(w.run.argv, ["npm", "run", "dev"]);
            }
            other => panic!("{other:?}"),
        }
        let landing = b.landing.as_ref().unwrap();
        assert_eq!(
            (landing.target, landing.state),
            (g.landing_target, LandingStateKind::NotLanded)
        );
        // The last merge, the goal's end-to-end acceptance card, is the one 4 undoes.
        let (merge_id, card_id, _) = last_merge(&mock);
        assert_eq!(b.undo_merge_id.as_ref(), Some(&merge_id));
        let last = st.cards.iter().find(|c| c.card_id == card_id).unwrap();
        assert_eq!(
            (last.kind, last.milestone),
            (CardKind::Test, Some(Milestone::M3))
        );
        // 2 land, 3 next feature goal, 4 undo (§25.6 footer).
        let key = |k: &str| {
            let s = specs_with_key(&b.actions, k);
            assert_eq!(s.len(), 1, "key {k}");
            s[0].clone()
        };
        let land = key("2");
        assert_eq!(land.action, Some(ActionKind::LandingApply));
        assert!(land.needs_confirm && !land.human_only);
        assert_eq!(key("3").action, Some(ActionKind::GoalFollowup));
        let undo = key("4");
        assert_eq!(undo.action, Some(ActionKind::UndoLastMerge));
        assert!(undo.needs_confirm && undo.destructive && !undo.human_only);

        let read = ActionParams::BriefingMarkRead {
            briefing_id: "B7".into(),
        };
        assert_eq!(
            act_ok(&mut mock, "r", ActionKind::BriefingMarkRead, read),
            ActionStatus::Done
        );
        assert!(!fyi_has(mock.state(), "briefing_unread:B7"));
        // Read: the banner goes.
        banner_gone(&mock, "briefing:B7");
        let next = mock
            .act(&request(
                "n",
                ActionKind::GoalFollowup,
                None,
                ActionParams::GoalFollowup {
                    goal_id: "G3".into(),
                },
            ))
            .unwrap();
        assert_eq!(
            (next.status, next.result),
            (
                ActionStatus::Accepted,
                Some(ActionResult::Goal {
                    goal_id: "G4".into()
                })
            )
        );
        let st = mock.state();
        let g4 = goal_row(st, "G4");
        assert_eq!(
            (g4.phase, g4.repo_id.as_str()),
            (GoalPhase::Intake, "R1"),
            "screen 0 for the same repository"
        );
        assert!(g4.started_at <= mock.now(), "made by this request");
        assert_eq!(st.phase0[0].folder.kind, FolderKind::Git);
        all_used(&mock);
    }

    #[test]
    fn s5_proof_web_opens_the_screenshot_by_id_and_reads_the_state_chart_as_text() {
        let mut mock = MockEngine::load("s5_proof_web").unwrap();
        mock.play_to_end().unwrap();
        let b = briefing_of(&mut mock);
        let proof = b.proof.clone().unwrap();
        let whole: ProofBundle = query_as(&mut mock, "proof");
        assert_eq!(whole, proof, "the proof query gives the briefing's bundle");
        let shot = artifact_of(&proof, ProofKind::Screenshot);
        let chart = artifact_of(&proof, ProofKind::StateChart);
        assert!(shot.required && shot.status == "pass");
        // Unexercised transitions are a note: the chart passes and the goal still has its briefing.
        assert_eq!(
            proof.unexercised_transitions,
            ["loading->error", "results->empty"]
        );
        assert!(!chart.required && chart.status == "pass" && chart.proof_id.is_none());
        // o on the state chart, a text kind, sends no action: its Mermaid source comes from the
        // proof_text query into a read-only overlay (§26.11, §27.10).
        let text: DisplayText = query_as(&mut mock, "proof_text");
        assert_eq!(text.origin, TextOrigin::Engine);
        assert!(text.text.starts_with("stateDiagram-v2"));
        for t in &proof.unexercised_transitions {
            let (from, to) = t.split_once("->").unwrap();
            assert!(text.text.contains(&format!("{from} --> {to}")), "{t}");
        }
        // The engine gives paths only for pictures in the goal's proofs folder (§27.5 proof_open):
        // every proof_open the scenario answers names a picture of the bundle.
        let path = orch_mock::scenario_dir().join("s5_proof_web.json");
        let sc: orch_mock::Scenario =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let mut opened = 0;
        for r in sc
            .responses
            .iter()
            .filter(|r| r.when.action == ActionKind::ProofOpen)
        {
            let id = r.when.params.as_ref().unwrap()["artifact_id"]
                .as_str()
                .unwrap();
            let a = proof
                .artifacts
                .iter()
                .find(|a| a.artifact_id == id)
                .unwrap();
            let file = a.file.as_deref().unwrap();
            assert!(
                a.kind == ProofKind::Screenshot
                    && file.starts_with("proofs/G3/")
                    && (file.ends_with(".png") || file.ends_with(".jpg")),
                "proof_open answers a picture only: {id}"
            );
            opened += 1;
        }
        assert_eq!(opened, 1);
        // o on the picture: proof_open carries only the artifact id and gets a file in the state folder.
        let r = mock
            .act(&request(
                "o1",
                ActionKind::ProofOpen,
                None,
                ActionParams::ProofOpen {
                    artifact_id: shot.artifact_id.clone(),
                },
            ))
            .unwrap();
        assert_eq!(r.status, ActionStatus::Done);
        let Some(ActionResult::ProofFilePath { path }) = r.result else {
            panic!("{:?}", r.result)
        };
        assert!(path.ends_with(shot.file.as_deref().unwrap()));
        all_used(&mock);
    }

    #[test]
    fn s5_trusted_base_lists_engine_facts_and_puts_the_human_weakening_first() {
        let mut mock = MockEngine::load("s5_trusted_base").unwrap();
        mock.play_to_end().unwrap();
        let st = mock.state().clone();
        let b = briefing_of(&mut mock);
        let tb = b.trusted_base.as_ref().unwrap();
        assert!(tb.acceptance_count > 0 && !tb.acceptance_ref.is_empty());
        let mut checks = tb.checks.clone();
        checks.sort();
        checks.dedup();
        assert_eq!(checks.len(), tb.checks.len(), "checks that ran, once each");
        assert!(!tb.stubs_assumptions.is_empty());
        // What changed from the request: everything, the weakening first; in review mode a person
        // took each replan (§25.5 U54).
        let kinds: Vec<(&str, &str)> = b
            .amendments
            .iter()
            .map(|a| (a.kind.as_str(), a.decided_by.as_str()))
            .collect();
        assert_eq!(kinds, [("weaken", "human"), ("neutral", "human")]);
        for a in &b.amendments {
            assert!(
                !a.tests.is_empty() && !a.evidence.is_empty(),
                "{}",
                a.card_id
            );
            // The change came with a replan: a plan card of this goal that merged.
            let plan = st.cards.iter().find(|c| c.card_id == a.card_id).unwrap();
            assert_eq!(
                (plan.goal_id.as_str(), plan.kind, plan.state),
                ("G3", CardKind::Plan, CardState::Merged),
                "{}",
                a.card_id
            );
            for t in &a.evidence {
                assert_target_exists(&st, t, &a.card_id);
            }
        }
        // Idle rules are only shown: no briefing action touches rules.
        assert_eq!(b.idle_rules, ["ruff:B006", "judge:comment_flood"]);
        for s in &b.actions {
            assert!(matches!(
                s.action,
                Some(
                    ActionKind::LandingApply | ActionKind::GoalFollowup | ActionKind::UndoLastMerge
                )
            ));
        }
        // A flaky proof and one that did not run are optional and neither counts as a pass.
        let proof = b.proof.as_ref().unwrap();
        let flaky: Vec<&ProofArtifact> = proof.artifacts.iter().filter(|a| a.flaky).collect();
        let not_run: Vec<&ProofArtifact> = proof
            .artifacts
            .iter()
            .filter(|a| a.status == "skipped")
            .collect();
        assert_eq!((flaky.len(), not_run.len()), (1, 1));
        for a in flaky.iter().chain(&not_run) {
            assert!(!a.required && a.status != "pass", "{}", a.artifact_id);
        }
        assert!(mock.requests().is_empty());
    }

    #[test]
    fn s5_lesson_suggest_turns_a_repeated_mistake_into_a_gardening_goal() {
        let mut mock = MockEngine::load("s5_lesson_suggest").unwrap();
        // Found while the goal ran: the item is there before the last card merges.
        let start = mock.state().clone();
        let item = start
            .todo
            .fyi
            .iter()
            .find(|i| i.item_id == "lesson_suggest:N3")
            .unwrap()
            .clone();
        assert!(item.created_at > goal_row(&start, "G3").started_at && item.created_at < start.at);
        let keys: Vec<(&str, Option<ActionKind>, Option<&str>)> = item
            .actions
            .iter()
            .map(|s| (s.key.as_str(), s.action, s.query.as_deref()))
            .collect();
        assert_eq!(
            keys,
            [
                ("enter", Some(ActionKind::LessonAccept), None),
                ("x", Some(ActionKind::LessonDismiss), None),
                ("d", None, Some("lesson")),
            ]
        );
        assert!(
            item.actions
                .iter()
                .all(|s| !s.human_only && !s.needs_confirm)
        );
        mock.play_to_end().unwrap();
        let suggested = |id: &'static str| move |e: &UxEventBody| matches!(e, UxEventBody::LessonSuggested { lesson_id } if lesson_id == id);
        let ready = sent_at(&mock, |e| matches!(e, UxEventBody::BriefingReady { .. }));
        assert!(
            sent_at(&mock, suggested("N4")) > ready,
            "setup: after the first briefing"
        );

        let b = briefing_of(&mut mock);
        let [l] = &b.lessons[..] else {
            panic!("{:?}", b.lessons)
        };
        assert_eq!(
            (l.lesson_id.as_str(), l.source.as_str(), l.state.as_str()),
            ("N3", "recurrence", "suggested")
        );
        // The same signature on two of the goal's cards.
        let mut cards: Vec<&str> = l
            .evidence
            .iter()
            .filter(|t| t.kind == ids::Kind::Card)
            .map(|t| t.id.as_str())
            .collect();
        cards.dedup();
        assert!(
            l.occurrences >= 2 && cards.len() >= 2,
            "the same signature on two cards"
        );
        for c in &cards {
            assert_eq!(
                mock.state()
                    .cards
                    .iter()
                    .find(|x| x.card_id == *c)
                    .map(|x| x.goal_id.as_str()),
                Some("G3"),
                "{c}"
            );
        }
        assert_eq!(l.guard_kind, GuardKind::LintRule);
        let one: LessonCandidate = query_as(&mut mock, "lesson");
        assert_eq!(&one, l);
        let all: Vec<LessonCandidate> = query_as(&mut mock, "lessons");
        let setup = all.iter().find(|c| c.source == "setup").unwrap();
        assert!(setup.occurrences == 0 && setup.signature.starts_with("guardrail_missing:"));
        assert!(!b.lessons.iter().any(|c| c.lesson_id == setup.lesson_id));

        let accept = mock
            .act(&request(
                "a",
                ActionKind::LessonAccept,
                None,
                ActionParams::LessonAccept {
                    lesson_id: "N3".into(),
                },
            ))
            .unwrap();
        assert_eq!(accept.status, ActionStatus::Accepted);
        let Some(ActionResult::Goal { goal_id }) = accept.result else {
            panic!("{:?}", accept.result)
        };
        let st = mock.state();
        let g = goal_row(st, &goal_id);
        assert_eq!(
            (g.playbook, g.phase, g.repo_id.as_str()),
            (PlaybookKind::Gardening, GoalPhase::Preparing, "R1")
        );
        assert!(g.started_at <= mock.now(), "made by this Enter");
        // That Enter is the blueprint's confirmation: no questions, confirmed by the person.
        let s = st.phase0.iter().find(|s| s.goal_id == goal_id).unwrap();
        assert!(s.questions.is_empty());
        let confirmed = s.blueprint.as_ref().unwrap().confirmed.as_ref().unwrap();
        assert!(confirmed.by == "human" && confirmed.at <= mock.now());
        assert!(!fyi_has(st, "lesson_suggest:N3"));
        let dismiss = ActionParams::LessonDismiss {
            lesson_id: setup.lesson_id.clone(),
        };
        assert_eq!(
            act_ok(&mut mock, "x", ActionKind::LessonDismiss, dismiss),
            ActionStatus::Done
        );
        assert!(!fyi_has(mock.state(), "lesson_suggest:N4"));
        all_used(&mock);
    }

    #[test]
    fn s5_landing_branch_asks_one_ordinary_confirm_then_lands_on_the_orch_branch() {
        let mut mock = MockEngine::load("s5_landing_branch").unwrap();
        // It starts where s5_web's script leaves the person, G3 in briefing with B7 unread
        // (§33 item 8): nothing arrives before the person acts.
        let mut web = MockEngine::load("s5_web").unwrap();
        web.play_to_end().unwrap();
        assert_eq!(&mock.scenario_start(), web.state());
        assert!(mock.finished() && mock.sent().is_empty());
        let st = mock.state().clone();
        assert_eq!(goal_row(&st, "G3").phase, GoalPhase::Briefing);
        let pending = st
            .todo
            .fyi
            .iter()
            .find(|i| i.kind == TodoKind::LandingPending)
            .unwrap();
        let enter = &pending.actions[0];
        assert_eq!(enter.action, Some(ActionKind::LandingApply));
        assert!(enter.needs_confirm && !enter.human_only);
        let b = briefing_of(&mut mock);
        let landing = b.landing.as_ref().unwrap();
        assert_eq!(
            (landing.target, landing.state),
            (
                goal_row(&st, "G3").landing_target,
                LandingStateKind::NotLanded
            )
        );
        let apply = request(
            "l",
            ActionKind::LandingApply,
            None,
            ActionParams::LandingApply {
                goal_id: "G3".into(),
                target: LandingTarget::Branch,
                branch: None,
            },
        );
        let r = mock.act(&apply).unwrap();
        assert_eq!(r.status, ActionStatus::NeedsConfirm);
        let ch = r.challenge.unwrap();
        assert!(!ch.human_only, "an ordinary Enter modal");
        assert_eq!(ch.op, ActionKind::LandingApply);
        // The modal names the target branch and how many commits land (§25.6).
        assert_eq!(ch.op_label.key, MessageKey::ConfirmLandingBranch);
        assert_eq!(
            ch.op_label.args.get("ref"),
            Some(&Scalar::Str("orch/G3".into()))
        );
        assert_eq!(
            arg_int(&ch.op_label, "commits"),
            b.stats.merges,
            "the modal shows how many commits land"
        );
        assert_eq!(mock.state().seq, st.seq, "nothing happens before Enter");
        assert_eq!(
            mock.act(&confirm_of("c", &ch)).unwrap().status,
            ActionStatus::Accepted
        );
        assert_eq!(
            landings_after(&mock, st.seq),
            [
                (1, LandingTarget::Branch, LandingStateKind::Landing),
                (1, LandingTarget::Branch, LandingStateKind::Landed),
            ]
        );
        assert_eq!(goal_row(mock.state(), "G3").phase, GoalPhase::Landed);
        assert!(!fyi_has(mock.state(), "landing_pending:G3"));
        all_used(&mock);
    }

    #[test]
    fn s5_landing_main_refused_dirty_falls_back_to_the_branch_and_says_why() {
        let mut mock = MockEngine::load("s5_landing_main_refused_dirty").unwrap();
        mock.play_to_end().unwrap();
        let folder: FolderInfo = query_as(&mut mock, "folder");
        // The person's default branch can have any name (§25.6, §30 X2).
        assert_eq!(folder.default_branch.as_deref(), Some("master"));
        let dirty = folder.dirty_files.unwrap();
        assert!(dirty > 0, "uncommitted files on the default branch");
        let st = mock.state().clone();
        assert_eq!(goal_row(&st, "G3").landing_target, LandingTarget::Main);
        assert!(fyi_has(&st, "landing_pending:G3"));
        let apply = request(
            "l",
            ActionKind::LandingApply,
            None,
            ActionParams::LandingApply {
                goal_id: "G3".into(),
                target: LandingTarget::Main,
                branch: None,
            },
        );
        let r = mock.act(&apply).unwrap();
        let ch = r.challenge.unwrap();
        assert!(r.status == ActionStatus::NeedsConfirm && !ch.human_only);
        assert_eq!(ch.op_label.key, MessageKey::ConfirmLandingMain);
        // The modal names the real target, as the person's text (§27.12).
        assert_eq!(
            ch.op_label.text_args.get("branch"),
            Some(&DisplayText::new(
                folder.default_branch.clone().unwrap(),
                TextOrigin::Human
            ))
        );
        assert_eq!(
            mock.act(&confirm_of("c", &ch)).unwrap().status,
            ActionStatus::Accepted
        );
        // Fast-forward only: a dirty default branch is refused and the same apply lands on the
        // engine's branch.
        use LandingStateKind as S;
        use LandingTarget as T;
        assert_eq!(
            landings_after(&mock, st.seq),
            [
                (1, T::Main, S::Landing),
                (1, T::Main, S::Failed),
                (2, T::Branch, S::Landing),
                (2, T::Branch, S::Landed),
            ]
        );
        let why = mock
            .state()
            .banners
            .iter()
            .find(|b| b.banner_id == "landing:G3")
            .unwrap();
        assert_eq!(why.message.key, MessageKey::BriefLandingFallbackDirty);
        assert_eq!(
            arg_int(&why.message, "dirty_files"),
            dirty,
            "the reason shown"
        );
        assert_eq!(
            why.message.args.get("fallback"),
            Some(&Scalar::Str("orch/G3".into()))
        );
        assert_eq!(goal_row(mock.state(), "G3").phase, GoalPhase::Landed);
        assert!(!fyi_has(mock.state(), "landing_pending:G3"));
        all_used(&mock);
    }

    #[test]
    fn s5_undo_reverts_the_last_card_once_and_holds_it_without_a_strike() {
        let mut mock = MockEngine::load("s5_undo").unwrap();
        mock.play_to_end().unwrap();
        let b = briefing_of(&mut mock);
        let (merge_id, card_id, short_sha) = last_merge(&mock);
        assert_eq!(b.undo_merge_id.as_ref(), Some(&merge_id));
        // 4: (1) the last card, (2) the whole goal; both an ordinary confirm (§25.6, U32).
        let four: Vec<Option<ActionKind>> = specs_with_key(&b.actions, "4")
            .iter()
            .map(|s| s.action)
            .collect();
        assert_eq!(
            four,
            [Some(ActionKind::UndoLastMerge), Some(ActionKind::UndoGoal)]
        );
        for s in specs_with_key(&b.actions, "4") {
            assert!(s.needs_confirm && s.destructive && !s.human_only);
        }
        let merged_before = goal_row(mock.state(), "G3").cards_merged;
        let seq = mock.state().seq;
        let mut undo = request(
            "u",
            ActionKind::UndoLastMerge,
            None,
            ActionParams::UndoLastMerge {
                goal_id: Some("G3".into()),
                repo_id: None,
            },
        );
        undo.expect.merge_id = b.undo_merge_id.clone();
        let r = mock.act(&undo).unwrap();
        assert_eq!(r.status, ActionStatus::NeedsConfirm);
        let ch = r.challenge.unwrap();
        assert!(!ch.human_only && ch.op == ActionKind::UndoLastMerge);
        assert_eq!(
            mock.act(&confirm_of("c", &ch)).unwrap().status,
            ActionStatus::Accepted
        );
        let undos: Vec<(String, String)> = mock
            .sent()
            .iter()
            .filter(|e| e.seq > seq)
            .filter_map(|e| match &e.body {
                UxEventBody::Undo {
                    merge_id, state, ..
                } => Some((merge_id.clone(), state.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            undos,
            [
                (merge_id.clone(), "queued".to_owned()),
                (merge_id.clone(), "done".to_owned())
            ]
        );
        let st = mock.state().clone();
        let c = st.cards.iter().find(|c| c.card_id == card_id).unwrap();
        let hold = c.hold.as_ref().unwrap();
        assert_eq!(
            (c.state, hold.hold_kind, hold.strikes),
            (CardState::Held, HoldKind::HumanUndo, 0),
            "not a lineage failure"
        );
        assert_eq!(goal_row(&st, "G3").cards_merged, merged_before - 1);
        let item = st
            .todo
            .decide_now
            .iter()
            .find(|i| i.kind == TodoKind::Unhold)
            .unwrap();
        assert_eq!(item.target.as_ref().unwrap().id, card_id);
        assert_eq!(item.actions[0].query.as_deref(), Some("diagnosis"));
        // Enter: the three-tab diagnosis of this hold (§25.6: the person picks a hint or skips).
        let diag: FailureDiagnosis = query_as(&mut mock, "diagnosis");
        assert_eq!(
            (
                diag.card_id.as_str(),
                diag.lineage_id.as_str(),
                diag.hold_kind,
                diag.strikes
            ),
            (
                card_id.as_str(),
                c.lineage_id.as_str(),
                HoldKind::HumanUndo,
                0
            )
        );
        // Not a failure: the attempt behind the merge passed its checks and its judge, and the change
        // shown is the one reverted.
        let a = diag.attempts.last().unwrap();
        assert_eq!(
            (a.outcome, a.verdict, a.failed_tests.len()),
            (Outcome::Succeeded, Some(VerdictValue::Pass), 0)
        );
        assert_eq!(diag.diff.head_short, short_sha);
        assert!(
            diag.premise_report.is_none()
                && diag.same_gate.is_none()
                && diag.recommended_route.is_none()
        );
        // Only 1 hint (lifting a human_undo hold is human-only, §27.5) and 3 skip (ordinary confirm).
        let menu: Vec<(&str, Option<ActionKind>, bool, bool)> = diag
            .actions
            .iter()
            .map(|s| (s.key.as_str(), s.action, s.human_only, s.needs_confirm))
            .collect();
        assert_eq!(
            menu,
            [
                ("1", Some(ActionKind::HoldRetryHint), true, true),
                ("3", Some(ActionKind::HoldSkipCard), false, true),
            ]
        );
        // One step only: the same merge cannot be undone again.
        undo.request_id = "u2".into();
        assert_eq!(mock.act(&undo).unwrap().status, ActionStatus::Stale);
        all_used(&mock);
    }

    #[test]
    fn s5_ml_auto_lands_by_itself_and_keeps_the_weak_isolation_badge() {
        let mut mock = MockEngine::load("s5_ml").unwrap();
        let g = goal_row(mock.state(), "G2");
        assert_eq!(
            (g.approval_mode, g.metric_scoring),
            (ApprovalMode::Auto, Some(MetricScoring::Local))
        );
        mock.play_to_end().unwrap();
        assert!(mock.requests().is_empty(), "nobody pressed a key");
        let ready = sent_at(&mock, |e| matches!(e, UxEventBody::BriefingReady { .. }));
        let landed = sent_at(&mock, |e| {
            matches!(
                e,
                UxEventBody::Landing {
                    state: LandingStateKind::Landed,
                    ..
                }
            )
        });
        assert!(
            landed < ready,
            "Auto lands before screen 5 shows the result"
        );
        assert_eq!(
            landings_after(&mock, 0),
            [
                (1, LandingTarget::Branch, LandingStateKind::Landing),
                (1, LandingTarget::Branch, LandingStateKind::Landed),
            ]
        );
        let st = mock.state().clone();
        let g = goal_row(&st, "G2");
        assert_eq!(
            (g.phase, g.metric_scoring),
            (GoalPhase::Landed, Some(MetricScoring::Local))
        );
        // Auto: no landing item.
        assert!(
            !st.todo
                .fyi
                .iter()
                .any(|i| i.kind == TodoKind::LandingPending)
        );
        let b = briefing_of(&mut mock);
        let landing = b.landing.as_ref().unwrap();
        assert_eq!(
            (landing.state, landing.r#ref.as_deref()),
            (LandingStateKind::Landed, Some("refs/heads/orch/G2"))
        );
        assert!(
            !b.actions
                .iter()
                .any(|s| s.action == Some(ActionKind::LandingApply))
        );
        // U31: the switch command to copy, as a structured command.
        let copies: Vec<&CommandSpec> = b.actions.iter().filter_map(|s| s.copy.as_ref()).collect();
        let [switch] = &copies[..] else {
            panic!("{copies:?}")
        };
        assert_eq!(switch.argv, ["git", "switch", "orch/G2"]);
        let proof = b.proof.as_ref().unwrap();
        let metric = artifact_of(proof, ProofKind::Metric)
            .metric
            .clone()
            .unwrap();
        assert_eq!(metric.fold, "confirm");
        assert!(metric.value - metric.baseline.unwrap() > metric.noise_band);
        let [OutputBlock::MlBlock(ml)] = &b.outputs[..] else {
            panic!("{:?}", b.outputs)
        };
        assert_eq!(
            (ml.metric_name.as_str(), ml.score_mean, ml.baseline),
            (metric.name.as_str(), metric.value, metric.baseline)
        );
        assert!(ml.seeds >= 2, "mean and seed spread");
        assert_eq!(
            (ml.submission_path.as_ref(), ml.submission_ok),
            (None, None),
            "not a competition"
        );
        assert_eq!(
            required_kinds(proof),
            [ProofKind::Metric, ProofKind::LimitCheck],
            "hillclimb's required proofs"
        );
        // Negative results leave no commit: the merges are fewer than the cards that ended.
        assert_tally_matches_m2(&b, &st);
        assert!(b.stats.merges < b.stats.cards_done);
    }

    #[test]
    fn s5_proof_ml_shows_the_confirm_fold_metric_beyond_noise_and_the_submission_limits() {
        let mut mock = MockEngine::load("s5_proof_ml").unwrap();
        mock.play_to_end().unwrap();
        let st = mock.state().clone();
        assert_eq!(
            goal_row(&st, "G5").metric_scoring,
            Some(MetricScoring::Docker)
        );
        let b = briefing_of(&mut mock);
        let proof = b.proof.clone().unwrap();
        assert_eq!(query_as::<ProofBundle>(&mut mock, "proof"), proof);
        assert_eq!(
            required_kinds(&proof),
            [ProofKind::Metric, ProofKind::LimitCheck]
        );
        let metric = artifact_of(&proof, ProofKind::Metric)
            .metric
            .clone()
            .unwrap();
        assert_eq!(metric.fold, "confirm", "the confirm fold only at M3");
        let gain = metric.value - metric.baseline.unwrap();
        assert!(
            gain > metric.noise_band,
            "beyond the noise band: an improvement"
        );
        let [OutputBlock::MlBlock(ml)] = &b.outputs[..] else {
            panic!("{:?}", b.outputs)
        };
        assert_eq!(
            (ml.score_mean, ml.baseline),
            (metric.value, metric.baseline)
        );
        assert_eq!(
            (ml.submission_path.as_deref(), ml.submission_ok),
            (Some("submission.csv"), Some(true))
        );
        let limits = &artifact_of(&proof, ProofKind::LimitCheck).title;
        assert_eq!(limits.key, MessageKey::ProofTitleLimitCheckSubmission);
        // Minutes against hours and GB against GB, as the engine formats them (§27.12).
        assert!(
            arg_num(limits, "runtime_min") * 60.0 <= arg_num(limits, "runtime_limit_h") * 3600.0
        );
        assert!(arg_num(limits, "memory_gb") <= arg_num(limits, "memory_limit_gb"));
        assert!(arg_int(limits, "submissions_left") >= 1);
        // The format matched: the key says so, no `format_ok` arg (§27.12).
        assert!(!limits.args.contains_key("format_ok"));
        // The file name comes from the worker's code: text, never an engine arg.
        assert_eq!(
            limits.text_args.get("file"),
            Some(&DisplayText::new("submission.csv", TextOrigin::Worker))
        );
        assert_tally_matches_m2(&b, &st);
        let transcript: DisplayText = query_as(&mut mock, "proof_text");
        assert!(transcript.origin == TextOrigin::Worker && transcript.tainted);
    }

    #[test]
    fn s5_proof_cli_gives_every_transcript_a_copyable_command_and_tainted_output() {
        let mut mock = MockEngine::load("s5_proof_cli").unwrap();
        mock.play_to_end().unwrap();
        let b = briefing_of(&mut mock);
        let proof = b.proof.clone().unwrap();
        assert_eq!(query_as::<ProofBundle>(&mut mock, "proof"), proof);
        for a in &proof.artifacts {
            assert_eq!(a.kind, ProofKind::CliTranscript);
            let c = a.command.as_ref().unwrap();
            assert!(!c.argv.is_empty() && c.display == c.argv.join(" "));
            let out = a.excerpt.as_ref().unwrap();
            assert!(
                out.origin == TextOrigin::Worker && out.tainted,
                "{}",
                a.artifact_id
            );
            assert!(!a.flaky, "both runs agreed");
            let file = a.file.as_deref().unwrap();
            assert!(
                !file.ends_with(".png") && !file.ends_with(".jpg"),
                "text, never opened"
            );
            if a.required {
                assert_eq!(
                    (a.path, a.status.as_str()),
                    (Some(ProofPath::Success), "pass")
                );
            }
        }
        let paths: Vec<Option<ProofPath>> = proof.artifacts.iter().map(|a| a.path).collect();
        assert!(
            paths.contains(&Some(ProofPath::Error)),
            "the error path is shown too"
        );
        let [OutputBlock::CliBlock(cli)] = &b.outputs[..] else {
            panic!("{:?}", b.outputs)
        };
        assert!(
            proof
                .artifacts
                .iter()
                .any(|a| a.command.as_ref() == Some(&cli.run))
        );
        let transcript: DisplayText = query_as(&mut mock, "proof_text");
        assert!(transcript.origin == TextOrigin::Worker && transcript.tainted);
    }

    #[test]
    fn brief_away_is_a_banner_and_lists_what_happened_while_away() {
        let mut mock = MockEngine::load("brief_away").unwrap();
        let start = mock.snapshot().unwrap();
        assert!(start.banners.is_empty() && start.unread_briefings == 0);
        mock.play_to_end().unwrap();
        let st = mock.state().clone();
        let banner_id = st
            .banners
            .iter()
            .find(|b| b.kind == "away")
            .expect("an away banner")
            .banner_id
            .clone();
        assert_eq!(st.unread_briefings, 1);
        assert_eq!(st.todo, start.todo, "a banner, not a new item or a modal");
        let b = briefing_of(&mut mock);
        let list: Vec<Briefing> = query_as(&mut mock, "briefings");
        assert_eq!(list[0], b, "b lists the newest first");
        // The older goal-done briefing is of a goal the snapshot still has, landed.
        let done = list
            .iter()
            .find(|x| x.scope == BriefingScope::GoalDone)
            .unwrap();
        let g = goal_row(&st, done.goal_id.as_deref().unwrap());
        assert_eq!(
            (g.phase, g.briefing_id.as_deref()),
            (GoalPhase::Landed, Some(done.briefing_id.as_str()))
        );
        assert_eq!(b.scope, BriefingScope::Away);
        assert!(
            b.period_to - b.period_from >= 1800.0,
            "more than 30 minutes"
        );
        // Merges of the period are today's too.
        assert!(st.counters.merged_today >= b.stats.merges);
        // The 1 button goes to the most urgent blocking item.
        let first = &b.items[0];
        assert_eq!(first.kind, BriefItemKind::Todo(TodoKind::Unhold));
        assert_eq!(first.target, most_urgent(&st).target);
        let kinds: Vec<&BriefItemKind> = b.items.iter().map(|i| &i.kind).collect();
        for k in [
            TodoKind::M1Preview,
            TodoKind::ProofFailed,
            TodoKind::LessonSuggest,
        ] {
            assert!(kinds.contains(&&BriefItemKind::Todo(k)), "{k:?}");
        }
        let lesson = b
            .items
            .iter()
            .find(|i| i.kind == BriefItemKind::Todo(TodoKind::LessonSuggest))
            .unwrap();
        assert_eq!(
            lesson.target.as_ref().map(|t| t.id.as_str()),
            Some(b.lessons[0].lesson_id.as_str())
        );
        let proof = b.proof.as_ref().unwrap();
        assert!(
            proof.artifacts.iter().any(|a| a.flaky) && !proof.unexercised_transitions.is_empty()
        );
        assert!(
            !b.one_way.is_empty() && b.stats.merges >= 1,
            "merges, hard-to-undo marked"
        );
        assert!(!b.stats.limits.is_empty() && b.verify_share.actual.is_some());
        let read = ActionParams::BriefingMarkRead {
            briefing_id: b.briefing_id.clone(),
        };
        assert_eq!(
            act_ok(&mut mock, "r", ActionKind::BriefingMarkRead, read),
            ActionStatus::Done
        );
        // Read: the banner goes.
        banner_gone(&mock, &banner_id);
        all_used(&mock);
    }

    #[test]
    fn brief_morning_covers_the_night_and_lists_the_goals_left_for_today() {
        let mut mock = MockEngine::load("brief_morning").unwrap();
        let start = mock.snapshot().unwrap();
        // The goal-done briefing made overnight is still unread.
        assert_eq!(start.unread_briefings, 1);
        mock.play_to_end().unwrap();
        let st = mock.state().clone();
        let banner_id = st
            .banners
            .iter()
            .find(|b| b.kind == "morning")
            .expect("a morning banner")
            .banner_id
            .clone();
        assert_eq!(st.todo, start.todo, "a banner, not a new item or a modal");
        let b = briefing_of(&mut mock);
        assert_eq!(b.scope, BriefingScope::Morning);
        let period = b.period_to - b.period_from;
        assert!(period >= 6.0 * 3600.0, "more than six hours unseen");
        let list: Vec<Briefing> = query_as(&mut mock, "briefings");
        assert_eq!(list[0], b);
        for x in list.iter().filter(|x| x.scope == BriefingScope::Away) {
            assert!(
                period > x.period_to - x.period_from,
                "longer than an away briefing"
            );
        }
        // A goal landed overnight: only Auto lands with nobody there (§25.6), its goal-done briefing
        // came in the night and waits unread, and the morning briefing says so.
        let landed: Vec<&BriefItem> = b
            .items
            .iter()
            .filter(|i| i.kind == BriefItemKind::Other("landed".into()))
            .collect();
        let [item] = &landed[..] else {
            panic!("{landed:?}")
        };
        let gid = item.target.as_ref().unwrap().id.as_str();
        let g = goal_row(&st, gid);
        assert_eq!(
            (g.phase, g.approval_mode),
            (GoalPhase::Landed, ApprovalMode::Auto)
        );
        let done = list
            .iter()
            .find(|x| x.briefing_id.as_str() == g.briefing_id.as_deref().unwrap())
            .unwrap();
        assert_eq!(done.goal_id.as_deref(), Some(gid));
        let at = done.landing.as_ref().unwrap().at.unwrap();
        assert!((b.period_from..=b.period_to).contains(&at), "overnight");
        assert!(fyi_has(
            &st,
            &format!("briefing_unread:{}", done.briefing_id)
        ));
        // Today's goals: one line for each goal still open, with its cards left.
        let mut listed: Vec<(&str, i64)> = b
            .items
            .iter()
            .filter(|i| i.kind == BriefItemKind::Other("goal_open".into()))
            .map(|i| {
                (
                    i.target.as_ref().unwrap().id.as_str(),
                    arg_int(&i.message, "cards_left"),
                )
            })
            .collect();
        listed.sort();
        let mut open: Vec<(&str, i64)> = st
            .goals
            .iter()
            .filter(|g| {
                !matches!(
                    g.phase,
                    GoalPhase::Landed
                        | GoalPhase::Done
                        | GoalPhase::SeedOnly
                        | GoalPhase::Cancelled
                )
            })
            .map(|g| {
                let left = cards_of(&st, &g.goal_id)
                    .iter()
                    .filter(|c| !matches!(c.state, CardState::Merged | CardState::Cancelled))
                    .count() as i64;
                (g.goal_id.as_str(), left)
            })
            .collect();
        open.sort();
        assert_eq!(listed, open);
        assert_eq!(b.items[0].target, most_urgent(&st).target);
        assert!(
            b.items
                .iter()
                .any(|i| i.kind == BriefItemKind::Todo(TodoKind::M1Preview))
        );
        assert!(!b.lessons.is_empty() && !b.stats.limits.is_empty());
        let read = ActionParams::BriefingMarkRead {
            briefing_id: b.briefing_id.clone(),
        };
        assert_eq!(
            act_ok(&mut mock, "r", ActionKind::BriefingMarkRead, read),
            ActionStatus::Done
        );
        // Read: the banner goes.
        banner_gone(&mock, &banner_id);
        all_used(&mock);
    }
}

/// First-run confirmation, settings, tier-2 promotion, the q modal and recovery (DESIGN.md §27.13).
mod onboarding_settings_recovery {
    use super::*;

    // Tier-1 confirmation, settings [o] with the tier-2 promotion, the q modal and the recovery banners.

    fn detect_of(mock: &mut MockEngine) -> DetectReport {
        serde_json::from_value(mock.query("detect", &serde_json::Value::Null).unwrap()).unwrap()
    }

    fn settings_of(mock: &mut MockEngine) -> SettingsView {
        serde_json::from_value(mock.query("settings", &serde_json::Value::Null).unwrap()).unwrap()
    }

    fn act(mock: &mut MockEngine, id: &str, params: ActionParams) -> ActionResponse {
        mock.act(&request(id, params.action(), None, params))
            .unwrap()
    }

    fn confirm_challenge(mock: &mut MockEngine, id: &str, c: &ConfirmChallenge) -> ActionResponse {
        let params = ActionParams::Confirm {
            challenge_id: c.challenge_id.clone(),
        };
        act(mock, id, params)
    }

    /// The CLI an offering belongs to: the scenarios name offerings `<harness>-<tier>`.
    fn harness_of(offering: &str) -> &str {
        offering.split('-').next().unwrap()
    }

    /// The tier alias of an offering `<harness>-<tier>`; tier `a` is that company's strongest.
    fn tier_of(offering: &str) -> &str {
        offering.split('-').nth(1).unwrap()
    }

    fn route<'p>(p: &'p OnboardProposal, role: &str) -> &'p [String] {
        &p.routes
            .iter()
            .find(|r| r.role == role)
            .unwrap()
            .offering_ids
    }

    /// DESIGN.md §23.1: the first-run proposal is foreground, review-important, 20 % kept for the
    /// person and no paid API fallback (§30 X5, X6), and the engine behind the screen shows the same
    /// modes on the badges (§26.1). Enter starts the foreground manager, so none runs yet: no lease,
    /// no start time, no goal.
    #[track_caller]
    fn assert_first_run_proposal(mock: &MockEngine, report: &DetectReport) {
        let p = &report.proposal;
        assert_eq!(
            (
                p.run_mode,
                p.approval,
                p.human_reserve_pct,
                p.allow_api_fallback
            ),
            (
                RunMode::Foreground,
                ApprovalMode::ReviewImportant,
                20,
                false
            )
        );
        let m = &mock.state().modes;
        assert_eq!(
            (m.run_mode, m.approval_default, m.judge_diversity),
            (p.run_mode, p.approval, p.judge_diversity)
        );
        assert_eq!(
            (m.human_reserve_pct, m.locale, m.onboarding_tier),
            (p.human_reserve_pct, p.locale, 1)
        );
        let st = mock.state();
        assert_eq!(
            (st.engine.state, st.engine.lease, st.engine.started_at),
            (EngineState::Starting, LeaseState::NotUsed, None),
            "no manager before Enter"
        );
        assert!(st.goals.is_empty() && st.cards.is_empty());
    }

    #[test]
    fn onboard_single_claude_judges_with_another_claude_tier_and_opens_screen_0() {
        let mut mock = MockEngine::load("onboard_single_claude").unwrap();
        let d = detect_of(&mut mock);
        assert!(d.blockers.is_empty(), "nothing blocks Enter");
        let [claude] = d.clis.as_slice() else {
            panic!("{:?}", d.clis)
        };
        assert_eq!(
            (
                claude.harness.as_str(),
                claude.adapter.as_str(),
                claude.login
            ),
            ("claude", "available", LoginState::Ok)
        );
        assert_eq!(claude.model_tiers, Some(2));
        // §23.1 judge table, row 2: one CLI with two tier aliases judges with the other model.
        let p = &d.proposal;
        assert_eq!(p.judge_diversity, JudgeDiversity::SameVendorDiffModel);
        for o in p.routes.iter().flat_map(|r| &r.offering_ids) {
            assert_eq!(harness_of(o), "claude", "{o}");
        }
        assert_ne!(route(p, "build")[0], route(p, "verify")[0]);
        // The verify role starts with the company's strongest model (§23.1, U56).
        assert_eq!(tier_of(&route(p, "verify")[0]), "a");
        // One warning: no other company judges (§23.1).
        let warnings: Vec<MessageKey> = p.warnings.iter().map(|w| w.key).collect();
        assert_eq!(warnings, [MessageKey::OnboardWarnSameVendorJudge]);
        assert_first_run_proposal(&mock, &d);
        // No Docker is information only (§24.1); a Mac keeps secrets in the keychain (§27.11).
        assert!(!d.docker.installed);
        assert_eq!(
            (d.platform.os.as_str(), d.platform.secrets_backend),
            ("macos", SecretsBackend::Keychain)
        );
        // The current folder decides screen 0 over home: an empty one starts a new project.
        assert_eq!(d.folder.kind, FolderKind::Empty);
        assert!(mock.state().goals.is_empty());
    }

    #[test]
    fn onboard_two_clis_routes_both_and_judges_across_vendors() {
        let mut mock = MockEngine::load("onboard_two_clis").unwrap();
        let d = detect_of(&mut mock);
        assert!(d.blockers.is_empty());
        let harnesses: Vec<&str> = d.clis.iter().map(|c| c.harness.as_str()).collect();
        assert_eq!(harnesses, ["claude", "agy"]);
        assert!(
            d.clis
                .iter()
                .all(|c| c.adapter == "available" && c.login == LoginState::Ok)
        );
        // U44, U45: claude reports usage in its run stream and has no model list; agy has both probes.
        let sources: Vec<(QuotaSource, &str)> = d
            .clis
            .iter()
            .map(|c| (c.quota_source, c.catalog_source.as_str()))
            .collect();
        assert_eq!(
            sources,
            [
                (QuotaSource::Passive, "observed"),
                (QuotaSource::Probe, "free_list")
            ]
        );
        // §23.1 judge table, row 1: the other company judges.
        let p = &d.proposal;
        assert_eq!(p.judge_diversity, JudgeDiversity::CrossVendor);
        for r in &p.routes {
            let mut h: Vec<&str> = r.offering_ids.iter().map(|o| harness_of(o)).collect();
            h.sort_unstable();
            assert_eq!(h, ["agy", "claude"], "{}: both CLIs", r.role);
        }
        assert_ne!(
            harness_of(&route(p, "build")[0]),
            harness_of(&route(p, "verify")[0])
        );
        // The verify role starts with that company's strongest model (§23.1, U56).
        assert_eq!(tier_of(&route(p, "verify")[0]), "a");
        assert!(p.warnings.is_empty());
        assert_first_run_proposal(&mock, &d);
        assert_eq!(
            (
                d.platform.os.as_str(),
                d.platform.secrets_backend,
                d.platform.daemon_backend.as_str()
            ),
            ("linux", SecretsBackend::File0600, "systemd_user")
        );
        assert!(d.docker.running, "Docker is information only, not a route");
        // The person's default branch may have any name (§27.10 RepoProfile.default_branch).
        assert_eq!(
            (d.folder.kind, d.folder.default_branch.as_deref()),
            (FolderKind::Git, Some("trunk"))
        );
    }

    #[test]
    fn onboard_no_cli_blocks_enter_until_claude_is_installed_and_logged_in() {
        let mut mock = MockEngine::load("onboard_no_cli").unwrap();
        let d = detect_of(&mut mock);
        // §23.1 exceptions: no CLI with an adapter. A detect-only CLI does not count.
        assert!(d.clis.iter().all(|c| c.adapter != "available"));
        assert_eq!(
            (d.clis[0].harness.as_str(), d.clis[0].adapter.as_str()),
            ("gemini", "detect_only")
        );
        let codes: Vec<&str> = d.blockers.iter().map(|b| b.code.as_str()).collect();
        assert_eq!(codes, ["no_cli"]);
        // The problem and its fix are named by the code (§27.10 Blocker).
        assert_eq!(
            (d.blockers[0].message.key, d.blockers[0].fix.key),
            (MessageKey::OnboardCheckNoCli, MessageKey::OnboardFixNoCli)
        );
        assert!(d.proposal.routes.is_empty());
        assert_eq!(d.proposal.judge_diversity, JudgeDiversity::None);
        // The badges show the proposal and no manager runs: Enter is what would start one.
        assert_first_run_proposal(&mock, &d);

        let recheck = |mock: &mut MockEngine, id: &str| -> CliDetect {
            let r = act(
                mock,
                id,
                ActionParams::CliRecheck {
                    harness: "claude".into(),
                },
            );
            match (r.status, r.result) {
                (ActionStatus::Done, Some(ActionResult::CliDetect { detect })) => detect,
                other => panic!("{other:?}"),
            }
        };
        // Installed: found, with an adapter, but not logged in ("로그인 필요 [l]").
        let found = recheck(&mut mock, "r1");
        assert_eq!(
            (found.adapter.as_str(), found.login),
            ("available", LoginState::Missing)
        );
        // l: the engine names the command and the TUI hands it the terminal; no secret crosses the TUI.
        let r = act(
            &mut mock,
            "l",
            ActionParams::CredConnect {
                harness: "claude".into(),
            },
        );
        let Some(ActionResult::SuspendCommand { argv, .. }) = r.result else {
            panic!("{:?}", r.result)
        };
        assert_eq!(argv, ["claude"]);
        let ok = recheck(&mut mock, "r2");
        assert_eq!(
            (ok.adapter.as_str(), ok.login, ok.credential.as_str()),
            ("available", LoginState::Ok, "ok")
        );
        assert!(mock.sent().is_empty(), "nothing is made before Enter");
        all_used(&mock);
    }

    #[test]
    fn settings_default_lists_every_key_with_its_default_and_grades_each_option() {
        let mut mock = MockEngine::load("settings_default").unwrap();
        let v = settings_of(&mut mock);
        // One row per key, in the order of the §23.3 table (items 1 to 9).
        let keys: Vec<&str> = v.rows.iter().map(|r| r.key.as_str()).collect();
        assert_eq!(
            keys,
            [
                "credits.api_daily_cap_usd",
                "credits.api_use_when",
                "parser.enabled",
                "parser.pins",
                "approval.default",
                "run.mode",
                "quota.human_reserve_pct",
                "quota.save_order",
                "credits.allow_api_fallback",
                "skills.auto_scan",
                "landing.default",
                "alerts.desktop",
                "ui.locale",
                "ui.mouse",
                "seed.guardrails",
                "quality.premise_review_after",
                "quality.arena",
                "quality.verify_share_target",
                "memory.max_workers",
            ]
        );
        let mut have: Vec<SettingKey> = v.rows.iter().map(|r| r.key).collect();
        have.sort();
        let mut all = SettingKey::ALL.to_vec();
        all.sort();
        assert_eq!(have, all, "every key once");
        // §32.2 defaults.
        let value = |k: SettingKey| v.rows.iter().find(|r| r.key == k).unwrap().value.clone();
        let s = |t: &str| Scalar::Str(t.into());
        use SettingKey as K;
        assert_eq!(
            [
                K::ApprovalDefault,
                K::RunMode,
                K::LandingDefault,
                K::SeedGuardrails,
                K::Arena,
                K::CreditsApiUseWhen,
                K::UiLocale
            ]
            .map(value),
            [
                s("review_important"),
                s("foreground"),
                s("branch"),
                s("strict"),
                s("ask"),
                s("after_subscription"),
                s("auto")
            ]
        );
        assert_eq!(
            [
                K::HumanReservePct,
                K::PremiseReviewAfter,
                K::VerifyShareTarget,
                K::CreditsApiDailyCapUsd
            ]
            .map(value),
            [
                Scalar::Int(20),
                Scalar::Int(2),
                Scalar::Float(0.7),
                Scalar::Float(5.0)
            ]
        );
        assert_eq!(
            [
                K::AllowApiFallback,
                K::AlertsDesktop,
                K::UiMouse,
                K::SkillsAutoScan,
                K::ParserEnabled
            ]
            .map(value),
            [false, false, true, true, true].map(Scalar::Bool)
        );
        // §27.10 `memory.max_workers`: `auto` first and in force, then numbers from 1 up, each
        // labelled with itself. None weakens a protection, whatever the number.
        let limit = v
            .rows
            .iter()
            .find(|r| r.key == K::MemoryMaxWorkers)
            .unwrap();
        assert_eq!(limit.value, s("auto"));
        let offered: Vec<Scalar> = limit.options.iter().map(|o| o.value.clone()).collect();
        let mut want = vec![s("auto")];
        want.extend((1..=8).map(Scalar::Int));
        assert_eq!(offered, want);
        for o in &limit.options {
            let label = serde_json::to_value(&o.label).unwrap();
            let expected = match &o.value {
                Scalar::Int(n) => {
                    serde_json::json!({"key": "value.max_workers.up_to", "args": {"value": n},
                        "text_args": {}})
                }
                _ => serde_json::json!({"key": "value.max_workers.auto", "args": {},
                    "text_args": {}}),
            };
            assert_eq!(label, expected);
            assert_eq!(o.security, "neutral", "{:?}", o.value);
        }
        for r in &v.rows {
            assert!(r.disabled_reason.is_none(), "{:?}", r.key);
            match r.key.shape() {
                SettingShape::Scalar => {
                    let current = r.options.iter().find(|o| o.value == r.value);
                    assert_eq!(
                        current.map(|o| o.security.as_str()),
                        Some("neutral"),
                        "{:?}: the current value is an option, and keeping it changes nothing",
                        r.key
                    );
                }
                // §32.2: the save order and the pins are unset (`[]`, `{}`), and their value
                // travels in `list` and `map`, never in `value` (§27.10). No order of vendors and
                // no pin weakens anything (U17, §23.3 item 2).
                SettingShape::List | SettingShape::Map => {
                    assert_eq!(
                        (&r.value, r.list.is_empty(), r.map.is_empty()),
                        (&Scalar::Null, true, true),
                        "{:?}: unset",
                        r.key
                    );
                    assert!(
                        r.options.iter().all(|o| o.security == "neutral"),
                        "{:?}",
                        r.key
                    );
                }
            }
        }
        // What the save order and the pins offer (vendors, routes) is checked for every
        // scenario in `setting_lists_doctor::every_setting_row_has_the_shape_of_its_key`.
        // The weakening choices are exactly those of §23.3 and X8; each needs the human-only modal.
        let weaken: Vec<(SettingKey, Scalar)> = v
            .rows
            .iter()
            .flat_map(|r| {
                r.options
                    .iter()
                    .filter(|o| o.security == "weaken")
                    .map(|o| (r.key, o.value.clone()))
            })
            .collect();
        assert_eq!(
            weaken,
            [
                (K::CreditsApiDailyCapUsd, Scalar::Float(10.0)),
                (K::CreditsApiUseWhen, s("always")),
                (K::ApprovalDefault, s("auto")),
                (K::RunMode, s("unattended")),
                (K::HumanReservePct, Scalar::Int(0)),
                (K::HumanReservePct, Scalar::Int(10)),
                (K::AllowApiFallback, Scalar::Bool(true)),
                (K::LandingDefault, s("main")),
                (K::SeedGuardrails, s("light")),
                (K::SeedGuardrails, s("off")),
            ]
        );
        // Strengthening: a lower API cap and a larger reserve; each gets the plain Enter modal.
        let strengthen: Vec<(SettingKey, Scalar)> = v
            .rows
            .iter()
            .flat_map(|r| {
                r.options
                    .iter()
                    .filter(|o| o.security == "strengthen")
                    .map(|o| (r.key, o.value.clone()))
            })
            .collect();
        assert_eq!(
            strengthen,
            [
                (K::CreditsApiDailyCapUsd, Scalar::Float(2.0)),
                (K::HumanReservePct, Scalar::Int(30)),
                (K::HumanReservePct, Scalar::Int(50)),
            ]
        );
        // §32.2: turning premise review or arena off and lowering the verify share are neutral.
        for k in [K::PremiseReviewAfter, K::Arena, K::VerifyShareTarget] {
            let row = v.rows.iter().find(|r| r.key == k).unwrap();
            assert!(row.options.iter().all(|o| o.security == "neutral"), "{k:?}");
        }
        // The badges agree with the rows, and nothing is promoted yet (§23.2 order).
        let m = &mock.state().modes;
        assert_eq!(
            (
                m.approval_default,
                m.run_mode,
                m.human_reserve_pct,
                m.onboarding_tier
            ),
            (ApprovalMode::ReviewImportant, RunMode::Foreground, 20, 1)
        );
        let harnesses: Vec<&str> = v.clis.iter().map(|c| c.harness.as_str()).collect();
        assert_eq!(harnesses, ["claude", "agy"]);
        let steps: Vec<(PromoteStep, StepStatus)> =
            v.promote.iter().map(|s| (s.step, s.status)).collect();
        assert_eq!(steps, PromoteStep::ALL.map(|s| (s, StepStatus::Pending)));
    }

    #[test]
    fn settings_codex_subscription_offers_openai_once_in_the_save_order() {
        // §27.10 `quota.save_order`: a vendor whose subscription route is connected is offered
        // once, by its own name, however many roles the route serves. The pins offer the route
        // only in the roles that use it, and every other row is that of settings_default.
        let mut mock = MockEngine::load("settings_codex_subscription").unwrap();
        let v = settings_of(&mut mock);
        let mut base = MockEngine::load("settings_default").unwrap();
        let d = settings_of(&mut base);
        let s = |t: &str| Scalar::Str(t.into());
        let row = |view: &SettingsView, k: SettingKey| {
            view.rows.iter().find(|r| r.key == k).unwrap().clone()
        };
        let order = row(&v, SettingKey::QuotaSaveOrder);
        let offered: Vec<(Scalar, MessageKey)> = order
            .options
            .iter()
            .map(|o| (o.value.clone(), o.label.key))
            .collect();
        assert_eq!(
            offered,
            [
                (s("anthropic"), MessageKey::ValueVendorAnthropic),
                (s("google"), MessageKey::ValueVendorGoogle),
                (s("openai"), MessageKey::ValueVendorOpenai),
            ]
        );
        assert!(order.list.is_empty(), "unset, as in settings_default");
        let pins = row(&v, SettingKey::ParserPins);
        let codex: Vec<Option<&str>> = pins
            .options
            .iter()
            .filter(|o| o.value == s("codex-a"))
            .map(|o| o.entry.as_deref())
            .collect();
        assert_eq!(codex, [Some("build"), Some("verify")]);
        let without = |rows: Vec<SettingRow>| -> Vec<SettingRow> {
            rows.into_iter()
                .map(|mut r| {
                    r.options
                        .retain(|o| o.value != s("openai") && o.value != s("codex-a"));
                    r
                })
                .collect()
        };
        assert_eq!(without(v.rows.clone()), without(d.rows));
        // The Codex CLI is connected with its subscription: its limits come from its own run
        // stream and its models from what it serves (§27.10 `CliDetect`).
        let codex = v.clis.iter().find(|c| c.harness == "codex").unwrap();
        assert_eq!(
            (
                codex.login,
                codex.credential.as_str(),
                codex.quota_source,
                codex.catalog_source.as_str()
            ),
            (LoginState::Ok, "ok", QuotaSource::Passive, "observed")
        );
        let harnesses: Vec<&str> = v.clis.iter().map(|c| c.harness.as_str()).collect();
        assert_eq!(harnesses, ["claude", "agy", "codex"]);
    }

    #[test]
    fn settings_weaken_human_only_asks_the_person_only_for_weakening_changes_even_in_auto() {
        let mut mock = MockEngine::load("settings_weaken_human_only").unwrap();
        let view = settings_of(&mut mock);
        let security = |key: SettingKey, value: &Scalar| -> String {
            let row = view.rows.iter().find(|r| r.key == key).unwrap();
            let opt = row.options.iter().find(|o| &o.value == value).unwrap();
            opt.security.clone()
        };
        use SettingKey as K;
        let changes = [
            (K::PremiseReviewAfter, Scalar::Int(0), false),
            (K::ApprovalDefault, Scalar::Str("auto".into()), true),
            (K::SeedGuardrails, Scalar::Str("light".into()), true),
        ];
        for (i, (key, value, human_only)) in changes.into_iter().enumerate() {
            if key == K::SeedGuardrails {
                // §27.5, §31 I2: Auto does not skip the human-only modal.
                assert_eq!(mock.state().modes.approval_default, ApprovalMode::Auto);
            }
            // The TUI sends the key and the new value; the engine grades the change (§23.3).
            assert_eq!(security(key, &value) == "weaken", human_only, "{key:?}");
            let seq = mock.state().seq;
            let params = ActionParams::SettingsSet {
                key,
                value: value.clone(),
            };
            let r = act(&mut mock, &format!("s{i}"), params);
            assert_eq!(
                r.status,
                ActionStatus::NeedsConfirm,
                "{key:?}: always a modal"
            );
            let c = r.challenge.unwrap();
            assert_eq!(
                (c.op, c.human_only),
                (ActionKind::SettingsSet, human_only),
                "{key:?}"
            );
            assert_eq!(
                mock.state().seq,
                seq,
                "{key:?}: nothing changes before Enter"
            );
            let done = confirm_challenge(&mut mock, &format!("c{i}"), &c);
            assert_eq!(done.status, ActionStatus::Done, "{key:?}");
        }
        assert_eq!(
            mock.state().modes.approval_default,
            ApprovalMode::Auto,
            "the badge shows Auto"
        );
        // A list goes whole and a pin one role at a time (§27.5, §27.10). Neither key has a
        // weakening value, so both get the plain Enter modal even in Auto, titled with the row's
        // name; the new value is in the request the TUI sent.
        let row = |k: SettingKey| view.rows.iter().find(|r| r.key == k).unwrap();
        let save_order = vec!["google".to_owned(), "anthropic".to_owned()];
        for vendor in &save_order {
            let offered = row(K::QuotaSaveOrder).options.iter();
            assert!(
                offered
                    .clone()
                    .any(|o| o.value == Scalar::Str(vendor.clone())),
                "{vendor}"
            );
        }
        let pin = row(K::ParserPins).options.iter().find(|o| {
            o.entry.as_deref() == Some("verify") && o.value == Scalar::Str("agy-a".into())
        });
        assert_eq!(pin.map(|o| o.security.as_str()), Some("neutral"));
        let lists = [
            (
                K::QuotaSaveOrder,
                ActionParams::SettingsSetList {
                    key: K::QuotaSaveOrder,
                    values: save_order,
                },
            ),
            (
                K::ParserPins,
                ActionParams::SettingsPin {
                    role: "verify".into(),
                    offering_id: Some("agy-a".into()),
                },
            ),
        ];
        for (i, (key, params)) in lists.into_iter().enumerate() {
            let op = params.action();
            assert!(!op.always_human_only(), "{op:?}");
            let seq = mock.state().seq;
            let r = act(&mut mock, &format!("l{i}"), params);
            assert_eq!(r.status, ActionStatus::NeedsConfirm, "{op:?}: a modal");
            let c = r.challenge.unwrap();
            assert_eq!((c.op, c.human_only), (op, false), "{op:?}: neutral");
            assert_eq!(
                (c.op_label.key.as_str(), c.op_label.args.is_empty()),
                (format!("setting.{}", key.as_str()).as_str(), true),
                "{op:?}"
            );
            let done = confirm_challenge(&mut mock, &format!("lc{i}"), &c);
            assert_eq!(done.status, ActionStatus::Done, "{op:?}");
            // Settings are not in the snapshot: the TUI asks `settings` again.
            assert_eq!(mock.state().seq, seq, "{op:?}: no event");
        }
        // A key of the other shape decodes, and the engine refuses it.
        let wrong = ActionParams::SettingsSet {
            key: K::ParserPins,
            value: Scalar::Str("agy-a".into()),
        };
        let r = act(&mut mock, "wrong-shape", wrong);
        assert_eq!(r.status, ActionStatus::Rejected);
        let e = r.error.unwrap();
        assert_eq!(
            (e.code.as_str(), e.message.key),
            ("bad_request", MessageKey::ErrorBadRequest)
        );
        all_used(&mock);
    }

    /// §23.2 from settings [o]: every step waits for the human-only modal, the steps come in their
    /// order, the optional setup token and the remote VM may be skipped, and finish switches to
    /// unattended without the foreground lease. Each platform keeps its own daemon and secret store.
    fn promote_to_unattended(name: &str, daemon: MessageKey, webhook: MessageKey) {
        let mut mock = MockEngine::load(name).unwrap();
        let view = settings_of(&mut mock);
        let pending: Vec<(PromoteStep, StepStatus)> =
            view.promote.iter().map(|s| (s.step, s.status)).collect();
        assert_eq!(pending, PromoteStep::ALL.map(|s| (s, StepStatus::Pending)));
        let st = mock.state();
        assert_eq!(
            (st.modes.run_mode, st.modes.onboarding_tier, st.engine.lease),
            (RunMode::Foreground, 1, LeaseState::Held)
        );
        let mut guide = Vec::new();
        for (i, step) in [
            PromoteStep::Daemon,
            PromoteStep::Webhook,
            PromoteStep::Finish,
        ]
        .into_iter()
        .enumerate()
        {
            let seq = mock.state().seq;
            let r = act(
                &mut mock,
                &format!("p{i}"),
                ActionParams::SettingsPromote { step },
            );
            assert_eq!(r.status, ActionStatus::NeedsConfirm, "{step:?}");
            let c = r.challenge.unwrap();
            assert!(ActionKind::SettingsPromote.always_human_only());
            assert_eq!((c.op, c.human_only), (ActionKind::SettingsPromote, true));
            // The modal names the step (§23.2), not the action.
            assert_eq!(
                c.op_label.key.as_str(),
                format!("onboard.promote_step.{}", step.as_str()),
                "{step:?}"
            );
            assert_eq!(mock.state().seq, seq, "{step:?}: nothing before Enter");
            let done = confirm_challenge(&mut mock, &format!("c{i}"), &c);
            assert_eq!(done.status, ActionStatus::Done);
            let Some(ActionResult::PromoteGuide { steps }) = done.result else {
                panic!("{step:?}: {:?}", done.result)
            };
            let order: Vec<PromoteStep> = steps.iter().map(|s| s.step).collect();
            assert_eq!(order, PromoteStep::ALL, "§23.2 step order");
            let this = steps.iter().find(|s| s.step == step).unwrap();
            assert_eq!(this.status, StepStatus::Ok, "{step:?}");
            if step != PromoteStep::Finish {
                // Only finish switches the mode and ends the foreground lease (§23.2 step 5).
                let st = mock.state();
                assert_eq!(
                    (
                        st.modes.run_mode,
                        st.orchestration.run_mode,
                        st.modes.onboarding_tier,
                        st.engine.lease
                    ),
                    (
                        RunMode::Foreground,
                        RunMode::Foreground,
                        1,
                        LeaseState::Held
                    ),
                    "{step:?}: only finish switches"
                );
            }
            guide = steps;
        }
        use StepStatus as S;
        let status: Vec<StepStatus> = guide.iter().map(|s| s.status).collect();
        assert_eq!(status, [S::Ok, S::Skipped, S::Skipped, S::Ok, S::Ok]);
        let detail = |step: PromoteStep| {
            let s = guide.iter().find(|s| s.step == step).unwrap();
            s.detail.clone().unwrap()
        };
        // The platform's daemon (with linger on Linux) runs two jobs, the manager and the watcher.
        let d = detail(PromoteStep::Daemon);
        assert_eq!(
            (d.key, d.args.get("jobs")),
            (daemon, Some(&Scalar::Int(2))),
            "manager and watcher"
        );
        // The webhook secret is in the platform's store and one test alert went out (§23.2 step 4).
        let w = detail(PromoteStep::Webhook);
        assert_eq!(w.key, webhook);
        assert!(matches!(w.args.get("channel"), Some(Scalar::Str(_))));
        // Finish: the blue 'unattended' badge, no foreground lease, tier 2.
        let st = mock.state();
        assert_eq!(
            (st.modes.run_mode, st.orchestration.run_mode),
            (RunMode::Unattended, RunMode::Unattended)
        );
        assert_eq!(
            (st.engine.lease, st.modes.onboarding_tier),
            (LeaseState::NotUsed, 2)
        );
        all_used(&mock);
    }

    #[test]
    fn promote_macos_installs_launchd_jobs_and_keeps_the_webhook_secret_in_the_keychain() {
        promote_to_unattended(
            "promote_macos",
            MessageKey::OnboardPromoteDaemonLaunchd,
            MessageKey::OnboardPromoteWebhookTestedKeychain,
        );
    }

    #[test]
    fn promote_linux_installs_systemd_user_units_with_linger_and_keeps_the_webhook_secret_in_a_file()
     {
        promote_to_unattended(
            "promote_linux",
            MessageKey::OnboardPromoteDaemonSystemdLinger,
            MessageKey::OnboardPromoteWebhookTestedFile,
        );
    }

    /// What the engine derives from the cards and the to-do items agrees with them (the goal rows,
    /// the counters and the worker counts), and every stop or pause the person set has its resume
    /// item in decide-now: a full stop the human-only `resume_all`, a queue pause and a card stop a
    /// plain-Enter `resume_pause` and `resume_scope` (DESIGN.md §26.4, §26.6, §31 I2).
    #[track_caller]
    fn assert_rows_and_resume_items_follow_the_state(st: &Snapshot) {
        let count = |f: &dyn Fn(&CardRow) -> bool| {
            i64::try_from(st.cards.iter().filter(|c| f(c)).count()).unwrap()
        };
        let in_flight = |c: &CardRow| {
            matches!(
                c.state,
                CardState::Running
                    | CardState::Checking
                    | CardState::RedCheck
                    | CardState::Judging
                    | CardState::Queued
                    | CardState::Merging
                    | CardState::WaitingEnv
            )
        };
        let running = count(&|c| c.state == CardState::Running);
        let judging = count(&|c| c.state == CardState::Judging);
        let c = &st.counters;
        assert_eq!(
            (c.running, c.judging, c.held, c.waiting_human),
            (
                running,
                judging,
                count(&|c| c.state == CardState::Held),
                i64::try_from(st.todo.decide_now.len()).unwrap()
            ),
            "counters"
        );
        let o = &st.orchestration;
        let workers: i64 = o.workers_by_model.iter().map(|w| w.running).sum();
        let attempts: i64 = o.roles.iter().map(|r| r.running_attempts).sum();
        assert_eq!((workers, attempts), (running, running + judging), "workers");
        for card in &st.cards {
            assert!(
                st.goals.iter().any(|g| g.goal_id == card.goal_id),
                "{}",
                card.card_id
            );
            let live = card.state == CardState::Running;
            assert_eq!(
                (card.attempt_id.is_some(), card.model.is_some()),
                (live, live),
                "{}: only a running card has an attempt and a model",
                card.card_id
            );
        }
        for g in &st.goals {
            let mine = |m: Option<Milestone>, f: &dyn Fn(&CardRow) -> bool| {
                count(&|c| {
                    c.goal_id == g.goal_id && m.is_none_or(|m| c.milestone == Some(m)) && f(c)
                })
            };
            assert_eq!(
                (g.cards_total, g.cards_merged),
                (
                    mine(None, &|_| true),
                    mine(None, &|c| c.state == CardState::Merged)
                ),
                "{}",
                g.goal_id
            );
            for r in &g.milestones {
                let m = Some(r.milestone);
                assert_eq!(
                    (r.total, r.merged, r.running, r.held),
                    (
                        mine(m, &|_| true),
                        mine(m, &|c| c.state == CardState::Merged),
                        mine(m, &in_flight),
                        mine(m, &|c| c.state == CardState::Held)
                    ),
                    "{} {:?}",
                    g.goal_id,
                    r.milestone
                );
            }
        }
        // D2: one resume item per stop or pause the person set.
        let mut want: Vec<(TodoKind, Option<String>, bool)> = Vec::new();
        for stop in &st.engine.stops {
            match stop.scope.as_str() {
                "all" => want.push((TodoKind::ResumeAll, None, true)),
                _ => want.extend(
                    stop.targets
                        .iter()
                        .map(|t| (TodoKind::ResumeScope, Some(t.clone()), false)),
                ),
            }
        }
        let full_stop = st.engine.stops.iter().any(|s| s.scope == "all");
        if st.engine.paused_reason.as_deref() == Some("human") && !full_stop {
            want.push((TodoKind::ResumePause, None, false));
        }
        let have: Vec<(TodoKind, Option<String>, bool)> = st
            .todo
            .decide_now
            .iter()
            .filter(|i| {
                matches!(
                    i.kind,
                    TodoKind::ResumeAll | TodoKind::ResumePause | TodoKind::ResumeScope
                )
            })
            .map(|i| {
                let [resume] = i.actions.as_slice() else {
                    panic!("{}: {:?}", i.item_id, i.actions)
                };
                assert_eq!(resume.action, Some(ActionKind::Resume), "{}", i.item_id);
                assert_eq!(resume.human_only, resume.needs_confirm, "{}", i.item_id);
                (
                    i.kind,
                    i.target.as_ref().map(|t| t.id.clone()),
                    resume.human_only,
                )
            })
            .collect();
        assert_eq!(have, want, "resume items");
    }

    /// The decide-now items as (kind, item id).
    fn decide_now_of(st: &Snapshot) -> Vec<(TodoKind, &str)> {
        st.todo
            .decide_now
            .iter()
            .map(|i| (i.kind, i.item_id.as_str()))
            .collect()
    }

    #[test]
    fn exit_foreground_busy_background_keeps_working_pause_lets_attempts_finish_stop_ends_them() {
        let mut mock = MockEngine::load("exit_foreground_busy").unwrap();
        let exit = |mock: &mut MockEngine, choice: &str| {
            let r = act(
                mock,
                choice,
                ActionParams::ExitChoice {
                    choice: choice.into(),
                },
            );
            assert_eq!(r.status, ActionStatus::Done, "{choice}");
            assert!(r.challenge.is_none(), "{choice}: no confirm (§27.5)");
            assert_rows_and_resume_items_follow_the_state(mock.state());
        };
        let workers = |st: &Snapshot| -> Vec<(String, CardState, Option<String>)> {
            ["C00013", "C00015"]
                .iter()
                .map(|id| {
                    let c = st.cards.iter().find(|c| c.card_id == *id).unwrap();
                    (c.card_id.clone(), c.state, c.attempt_id.clone())
                })
                .collect()
        };
        // §26.7: the modal is for foreground with work running or waiting.
        let start = mock.state().clone();
        assert_eq!(
            (
                start.modes.run_mode,
                start.engine.lease,
                start.counters.running
            ),
            (RunMode::Foreground, LeaseState::Held, 2)
        );
        assert_rows_and_resume_items_follow_the_state(&start);
        assert!(start.todo.decide_now.is_empty());

        // [1] Keep going in the background: the lease is let go and work goes on (§22.3).
        exit(&mut mock, "background");
        let st = mock.state();
        assert_eq!(
            (
                st.engine.state,
                st.engine.lease,
                st.engine.paused_reason.as_deref()
            ),
            (EngineState::Running, LeaseState::Released, None)
        );
        assert_eq!(st.modes.run_mode, RunMode::Foreground, "not a promotion");
        assert_eq!(workers(st), workers(&start), "the workers keep going");
        assert!(st.todo.decide_now.is_empty(), "nothing to resume");
        mock.advance(600.0).unwrap();
        assert_eq!(mock.state().engine.lease, LeaseState::Held, "reopened");

        // [2] Pause and exit: no new attempt, the running ones finish; 'paused', not 'full stop',
        // lifted from decide-now with a plain Enter.
        exit(&mut mock, "pause");
        let st = mock.state();
        assert_eq!(
            (
                st.engine.state,
                st.engine.lease,
                st.engine.paused_reason.as_deref()
            ),
            (EngineState::Paused, LeaseState::Released, Some("human"))
        );
        assert!(st.engine.stops.is_empty());
        assert_eq!(workers(st), workers(&start), "running attempts finish");
        assert_eq!(
            decide_now_of(st),
            [(TodoKind::ResumePause, "resume_pause:all")]
        );
        // Reopening does not lift the person's pause (§26.6): the item is still there.
        mock.advance(600.0).unwrap();
        let st = mock.state();
        assert_eq!(
            (
                st.engine.state,
                st.engine.lease,
                st.engine.paused_reason.as_deref()
            ),
            (EngineState::Paused, LeaseState::Held, Some("human"))
        );
        assert_eq!(
            decide_now_of(st),
            [(TodoKind::ResumePause, "resume_pause:all")]
        );
        assert_rows_and_resume_items_follow_the_state(st);

        // [3] Stop everything (= orch stop): a full stop, no attempt left, and lifting it is
        // human-only (D2: paused for the person with a stop of scope all).
        exit(&mut mock, "stop_all");
        let st = mock.state();
        assert_eq!(
            (
                st.engine.state,
                st.engine.lease,
                st.engine.paused_reason.as_deref()
            ),
            (EngineState::Paused, LeaseState::Released, Some("human"))
        );
        let scopes: Vec<&str> = st.engine.stops.iter().map(|s| s.scope.as_str()).collect();
        assert_eq!(scopes, ["all"]);
        assert_eq!(st.counters.running, 0);
        assert_eq!(
            workers(st),
            [
                ("C00013".to_owned(), CardState::Stopped, None),
                ("C00015".to_owned(), CardState::Stopped, None)
            ]
        );
        assert_eq!(decide_now_of(st), [(TodoKind::ResumeAll, "resume_all:all")]);
        all_used(&mock);
    }

    /// §26.6: the banner names the interrupted goals (running, launching or preparing ones) and the
    /// cards they have left.
    #[track_caller]
    fn assert_banner_names_the_interrupted_goals(st: &Snapshot) -> RecoveryBanner {
        let banner = st.recovery.clone().expect("a recovery banner");
        let interrupted: Vec<&GoalRow> = st.goals.iter().filter(|g| g.interrupted).collect();
        let ids: Vec<&str> = interrupted.iter().map(|g| g.goal_id.as_str()).collect();
        assert_eq!(banner.goal_ids, ids);
        let left: i64 = interrupted
            .iter()
            .map(|g| g.cards_total - g.cards_merged)
            .sum();
        assert_eq!(banner.cards_left, left);
        for g in &interrupted {
            assert!(
                matches!(
                    g.phase,
                    GoalPhase::Running | GoalPhase::Launching | GoalPhase::Preparing
                ),
                "{}",
                g.goal_id
            );
            let open = st
                .cards
                .iter()
                .filter(|c| c.goal_id == g.goal_id && c.state != CardState::Merged)
                .count();
            assert_eq!(
                i64::try_from(open).unwrap(),
                g.cards_total - g.cards_merged,
                "{}",
                g.goal_id
            );
        }
        banner
    }

    #[test]
    fn recovery_lease_lost_resumes_the_banner_goals_without_asking_and_keeps_a_card_stop() {
        let mut mock = MockEngine::load("recovery_lease_lost").unwrap();
        let start = mock.state().clone();
        assert_eq!(
            (
                start.engine.state,
                start.engine.lease,
                start.engine.paused_reason.as_deref()
            ),
            (EngineState::Paused, LeaseState::Lost, Some("lease_lost"))
        );
        // The person's stop on C00015 is there from the start, with its own resume item.
        let card_stop = |st: &Snapshot| -> Vec<(String, Vec<String>)> {
            st.engine
                .stops
                .iter()
                .map(|s| (s.scope.clone(), s.targets.clone()))
                .collect()
        };
        let stopped = vec![("card".to_owned(), vec!["C00015".to_owned()])];
        assert_eq!(card_stop(&start), stopped);
        assert_eq!(
            decide_now_of(&start),
            [(TodoKind::ResumeScope, "resume_scope:C00015")]
        );
        assert_rows_and_resume_items_follow_the_state(&start);
        let banner = assert_banner_names_the_interrupted_goals(&start);
        assert_eq!(
            (banner.cause.as_str(), banner.cards_left),
            ("lease_lost", 7)
        );
        // The new screen holds the lease again (ux_subscribe with lease); that alone resumes nothing.
        mock.advance(1.0).unwrap();
        let e = &mock.state().engine;
        assert_eq!((e.state, e.lease), (EngineState::Paused, LeaseState::Held));
        // The screen resumes the banner's goals itself: no question, no modal (§26.6, §27.5).
        let params = ActionParams::RecoveryResume {
            goal_ids: banner.goal_ids.clone(),
        };
        let r = act(&mut mock, "resume", params);
        assert_eq!(r.status, ActionStatus::Done);
        assert!(r.challenge.is_none());
        let st = mock.state();
        assert_eq!(
            (st.engine.state, st.engine.paused_reason.as_deref()),
            (EngineState::Running, None)
        );
        // New attempts start again; the card the person stopped stays stopped, and so does its
        // resume item.
        assert_eq!(card_stop(st), stopped);
        let state = |id: &str| st.cards.iter().find(|c| c.card_id == id).unwrap().state;
        assert_eq!(
            (state("C00013"), state("C00015")),
            (CardState::Running, CardState::Stopped)
        );
        assert_eq!(st.counters.running, 1);
        assert_eq!(
            decide_now_of(st),
            [(TodoKind::ResumeScope, "resume_scope:C00015")]
        );
        assert_rows_and_resume_items_follow_the_state(st);
        all_used(&mock);
    }

    #[test]
    fn recovery_restart_resumes_by_itself_and_leaves_a_held_card_to_the_person() {
        let mut mock = MockEngine::load("recovery_restart").unwrap();
        // Nothing for the screen to send: the scenario scripts no response at all.
        assert!(
            mock.unused_responses().is_empty(),
            "the manager resumes by itself"
        );
        let start = mock.state().clone();
        // A new run, just started, whose recovery already resumed: running with the lease.
        assert_eq!(
            (start.run_id.as_str(), start.engine.run_id.as_str()),
            ("run-2", "run-2")
        );
        assert_eq!(
            (start.engine.state, start.engine.lease),
            (EngineState::Running, LeaseState::Held)
        );
        assert!(start.at - start.engine.started_at.unwrap() < 60.0);
        assert_rows_and_resume_items_follow_the_state(&start);
        let banner = assert_banner_names_the_interrupted_goals(&start);
        assert_eq!(
            (
                banner.cause.as_str(),
                banner.goal_ids.as_slice(),
                banner.cards_left
            ),
            ("restart", ["G3".to_owned(), "G5".to_owned()].as_slice(), 12)
        );
        mock.play_to_end().unwrap();
        let st = mock.state();
        assert_rows_and_resume_items_follow_the_state(st);
        let running: Vec<&str> = st
            .cards
            .iter()
            .filter(|c| c.state == CardState::Running)
            .map(|c| c.goal_id.as_str())
            .collect();
        assert_eq!(running, ["G3", "G5"]);
        // A hold is the person's to lift (§26.6): the card and its decide-now item stay.
        let held = st.cards.iter().find(|c| c.card_id == "C00015").unwrap();
        assert_eq!(
            (held.state, held.hold.as_ref().map(|h| h.hold_kind)),
            (CardState::Held, Some(HoldKind::Strikes))
        );
        assert_eq!(decide_now_of(st), [(TodoKind::Unhold, "unhold:C00015")]);
    }
}

/// Home (screen 4), the run-configuration line and w screen, and Live Peek (DESIGN.md §27.13).
mod home_orchestration_peek {
    use super::*;

    // Home (screen 4), Live Peek and the run-configuration line / `w` screen (DESIGN.md §26, §27.13).

    /// The scenarios of the home area; every state they reach is checked by `engine_could_send`.
    const HOME_AREA: &[&str] = &[
        "home_running",
        "home_single_judge",
        "home_metric_isolation_weak",
        "home_stopped",
        "home_repo_changed",
        "home_card_stages",
        "home_single_judge_accepted",
        "peek_testing",
        "orch_mixed_models",
        "orch_route_skipped_login",
        "orch_model_mismatch",
        "orch_commander_not_yet",
    ];

    fn act_item(
        mock: &mut MockEngine,
        id: &str,
        kind: ActionKind,
        item: Option<&str>,
        params: ActionParams,
    ) -> ActionResponse {
        mock.act(&request(id, kind, item, params)).unwrap()
    }

    fn card_of<'s>(st: &'s Snapshot, card_id: &str) -> &'s CardRow {
        st.cards
            .iter()
            .find(|c| c.card_id == card_id)
            .unwrap_or_else(|| panic!("no card {card_id}"))
    }

    fn role_of<'o>(o: &'o OrchestrationView, name: &str) -> &'o RoleRouteView {
        o.roles
            .iter()
            .find(|r| r.role == name)
            .unwrap_or_else(|| panic!("no role {name}"))
    }

    fn todo_kinds(items: &[TodoItem]) -> Vec<TodoKind> {
        items.iter().map(|i| i.kind).collect()
    }

    /// Whether `part` keeps the order of `whole` (active routes follow routes.toml, §27.3).
    fn in_order(part: &[String], whole: &[String]) -> bool {
        let mut rest = whole.iter();
        part.iter().all(|p| rest.any(|w| w == p))
    }

    /// The home's to-do columns as the screen numbers them (§26.4): decide-now by level (high
    /// first) then oldest first, fyi newest first, the numbers running on from one column into
    /// the next. The reducer appends new items, so the screen orders each column itself.
    fn numbered_board(board: &TodoBoard) -> Vec<(usize, String)> {
        let rank = |l: Level| match l {
            Level::High => 0,
            Level::Warn => 1,
            _ => 2,
        };
        let mut now: Vec<&TodoItem> = board.decide_now.iter().collect();
        now.sort_by(|a, b| {
            rank(a.level)
                .cmp(&rank(b.level))
                .then(a.created_at.total_cmp(&b.created_at))
        });
        let mut fyi: Vec<&TodoItem> = board.fyi.iter().collect();
        fyi.sort_by(|a, b| b.created_at.total_cmp(&a.created_at));
        now.into_iter()
            .chain(fyi)
            .enumerate()
            .map(|(i, item)| (i + 1, item.item_id.clone()))
            .collect()
    }

    /// The states a screen settles on: the start, then the state after the last event sent at each
    /// moment (the engine sends one change as several events at the same time).
    fn settled_states(mock: &MockEngine) -> Vec<Snapshot> {
        let sent = mock.sent();
        let mut st = mock.scenario_start();
        let mut out = vec![st.clone()];
        for (i, e) in sent.iter().enumerate() {
            st = reduce(&st, e).unwrap();
            if sent.get(i + 1).is_none_or(|next| next.at != e.at) {
                out.push(st.clone());
            }
        }
        out
    }

    /// Every settled state of a scenario, labelled: those of its script, then the state after each
    /// scripted response's events, in file order from the end of the script (as `check_responses`
    /// plays them).
    fn settled_states_of(name: &str) -> Vec<(String, Snapshot)> {
        let mut mock = MockEngine::load(name).unwrap();
        mock.play_to_end().unwrap();
        let t0 = mock.scenario_start().at;
        let mut out: Vec<(String, Snapshot)> = settled_states(&mock)
            .into_iter()
            .map(|s| (format!("{name} at {}s", s.at - t0), s))
            .collect();
        let text = std::fs::read_to_string(orch_mock::scenario_dir().join(format!("{name}.json")))
            .unwrap();
        let raw: serde_json::Value = serde_json::from_str(&text).unwrap();
        let mut st = mock.state().clone();
        for (i, r) in raw["responses"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            for body in r["events"].as_array().cloned().unwrap_or_default() {
                let e = UxEvent {
                    run_id: st.run_id.clone(),
                    seq: st.seq + 1,
                    at: st.at,
                    body: serde_json::from_value(body).unwrap(),
                };
                st = reduce(&st, &e).unwrap();
            }
            out.push((format!("{name} after response {i}"), st.clone()));
        }
        out
    }

    /// The role whose routes run a card of this kind (§27.3 `RoleRouteView.role`).
    fn role_name(kind: CardKind) -> &'static str {
        match kind {
            CardKind::Build => "build",
            CardKind::Test => "test",
            CardKind::Plan => "plan",
            CardKind::Chore => "chore",
            other => panic!("no role for {other:?}"),
        }
    }

    /// A state a real engine could send (review rules D2 and D3): what the counters, goal and
    /// milestone rows, role rows and workers say agrees with the cards and the to-do board; every
    /// goal, card, attempt, place and to-do target named exists; each goal's cards follow §3.2; and
    /// each stop or pause has its resume item, of which only the full stop's is human-only.
    #[track_caller]
    pub(super) fn engine_could_send(at: &str, st: &Snapshot) {
        use CardState as S;
        use std::collections::BTreeMap;
        let n =
            |cards: &[&CardRow], s: CardState| cards.iter().filter(|c| c.state == s).count() as i64;
        let all: Vec<&CardRow> = st.cards.iter().collect();
        let running: Vec<&CardRow> = st.cards.iter().filter(|c| c.state == S::Running).collect();
        let o = &st.orchestration;

        // agy reports a selection at startup but never attests the serving model.
        for m in st
            .cards
            .iter()
            .filter_map(|c| c.model.as_ref())
            .chain(o.roles.iter().flat_map(|r| &r.models))
        {
            if m.harness == "agy" {
                assert!(m.served.is_empty(), "{at}: agy cannot report served models");
                assert_ne!(
                    m.confidence,
                    ModelConfidence::ServedConfirmed,
                    "{at}: agy cannot reach ServedConfirmed"
                );
            }
        }

        let c = &st.counters;
        assert_eq!(
            (
                c.running,
                c.judging,
                c.held,
                c.merged_today,
                c.merge_queue,
                c.waiting_human
            ),
            (
                n(&all, S::Running),
                n(&all, S::Judging),
                n(&all, S::Held),
                n(&all, S::Merged),
                n(&all, S::Queued) + n(&all, S::Merging),
                st.todo.decide_now.len() as i64
            ),
            "{at}: counters (running, judging, held, merged_today, merge_queue, waiting_human)"
        );

        for card in &st.cards {
            let id = &card.card_id;
            let goal = st
                .goals
                .iter()
                .find(|g| g.goal_id == card.goal_id)
                .unwrap_or_else(|| panic!("{at}: {id} of a missing goal"));
            assert_eq!(card.playbook, goal.playbook, "{at}: {id} playbook");
            assert_eq!(
                card.hold.is_some(),
                card.state == S::Held,
                "{at}: {id} hold"
            );
            let live = card.attempt_id.is_some();
            match card.state {
                S::Running => {
                    assert!(
                        live && card.route.is_some() && card.elapsed_s.is_some(),
                        "{at}: running {id} without its attempt, route or time"
                    );
                    let m = card.model.as_ref().unwrap();
                    // The served model comes with the attempt's result (§26.12 trust marks).
                    assert_ne!(
                        m.confidence,
                        ModelConfidence::ServedConfirmed,
                        "{at}: running {id} confirmed before its result"
                    );
                    let r = role_of(o, role_name(card.kind));
                    let i = r
                        .active
                        .iter()
                        .position(|x| Some(x) == card.route.as_ref())
                        .unwrap_or_else(|| {
                            panic!("{at}: {id} runs on a route its role does not pick")
                        });
                    assert_eq!(
                        (r.models[i].vendor.as_str(), r.models[i].requested.as_ref()),
                        (m.vendor.as_str(), m.requested.as_ref()),
                        "{at}: {id} model against its route"
                    );
                }
                S::Waiting | S::Ready | S::Merged | S::Pinned | S::Held | S::Stopped => assert!(
                    !live
                        && card.activity.is_none()
                        && card.route.is_none()
                        && card.model.is_none(),
                    "{at}: {id} is {:?} but has an attempt",
                    card.state
                ),
                _ => {}
            }
            if let Some(a) = &card.activity {
                // §26.2: paths and commands are worker text drawn as plain text; model text never
                // reaches the feed; engine stages carry no worker text. A card the engine queues or
                // merges has a step but no attempt.
                assert!(
                    (live || a.stage.is_some() && a.object.is_none()) && a.at <= st.at,
                    "{at}: {id} feed line"
                );
                if let Some(obj) = &a.object {
                    assert!(
                        obj.tainted && obj.origin == TextOrigin::Worker,
                        "{at}: {id}"
                    );
                }
                if a.verb == ActivityVerb::Thinking {
                    assert!(a.object.is_none(), "{at}: {id}");
                }
                assert!(
                    a.stage.as_ref().is_none_or(|s| s.text_args.is_empty()),
                    "{at}: {id} stage"
                );
                // Evidence steps run inside the check stage; the premise-review line belongs to a
                // premise-review attempt (§26.2).
                if a.verb == ActivityVerb::Proving {
                    assert_eq!(
                        card.state,
                        S::Checking,
                        "{at}: {id} proving outside checking"
                    );
                }
                if a.verb == ActivityVerb::PremiseReview {
                    assert_eq!(
                        card.attempt_mode,
                        Some(AttemptMode::PremiseReview),
                        "{at}: {id} premise-review line of another attempt mode"
                    );
                }
            }
            if let Some(p) = &card.place {
                assert!(st.places.iter().any(|x| &x.place == p), "{at}: {id} place");
            }
        }

        // The run-configuration line (§26.12): workers per model are the running cards, the verify
        // role counts the cards being judged and the others the running cards on their routes.
        let mut want: BTreeMap<(String, String), i64> = BTreeMap::new();
        for card in &running {
            let m = card.model.as_ref().unwrap();
            *want
                .entry((m.requested.clone().unwrap_or_default(), m.vendor.clone()))
                .or_default() += 1;
        }
        let got: BTreeMap<(String, String), i64> = o
            .workers_by_model
            .iter()
            .map(|w| ((w.label.clone(), w.vendor.clone()), w.running))
            .collect();
        assert_eq!(got.len(), o.workers_by_model.len(), "{at}: a model twice");
        assert_eq!(got, want, "{at}: workers per model");
        assert_eq!(o.run_mode, st.modes.run_mode, "{at}");
        for r in &o.roles {
            assert_eq!(r.models.len(), r.active.len(), "{at}: {}", r.role);
            assert!(in_order(&r.active, &r.order), "{at}: {}", r.role);
            let mut seen: Vec<&String> = r
                .active
                .iter()
                .chain(r.skipped.iter().map(|s| &s.offering_id))
                .collect();
            let mut order: Vec<&String> = r.order.iter().collect();
            seen.sort();
            order.sort();
            assert_eq!(seen, order, "{at}: {} routes are active or skipped", r.role);
            let want = if r.role == "verify" {
                // A card that waits for its judge says so with a reason (§27.3 `StallReason`).
                all.iter()
                    .filter(|c| c.state == S::Judging && c.stall.is_none())
                    .count() as i64
            } else {
                running
                    .iter()
                    .filter(|c| c.route.as_ref().is_some_and(|x| r.order.contains(x)))
                    .count() as i64
            };
            assert_eq!(r.running_attempts, want, "{at}: {} running", r.role);
            // Every vendor the line can pick has a limit row (§26.1, §27.3).
            for m in &r.models {
                assert!(
                    st.limits.iter().any(|l| l.vendor == m.vendor),
                    "{at}: no limit row for {}",
                    m.vendor
                );
            }
        }
        // The judge badge is the best the routes allow (§23.1 table).
        if let (Some(v), Some(b)) = (
            o.roles.iter().find(|r| r.role == "verify"),
            o.roles.iter().find(|r| r.role == "build"),
        ) {
            let pairs = || {
                v.models
                    .iter()
                    .flat_map(|x| b.models.iter().map(move |y| (x, y)))
            };
            let best = if pairs().any(|(x, y)| x.vendor != y.vendor) {
                JudgeDiversity::CrossVendor
            } else if pairs().any(|(x, y)| x.requested != y.requested) {
                JudgeDiversity::SameVendorDiffModel
            } else {
                JudgeDiversity::SingleModel
            };
            assert_eq!(st.modes.judge_diversity, best, "{at}: judge badge");
        }

        for g in &st.goals {
            let gid = &g.goal_id;
            let cards: Vec<&CardRow> = st.cards.iter().filter(|c| &c.goal_id == gid).collect();
            assert_eq!(
                (g.cards_total, g.cards_merged),
                (cards.len() as i64, n(&cards, S::Merged)),
                "{at}: {gid} cards"
            );
            let mut ms: Vec<Milestone> = cards.iter().filter_map(|c| c.milestone).collect();
            ms.sort();
            ms.dedup();
            let rows: Vec<Milestone> = g.milestones.iter().map(|r| r.milestone).collect();
            assert_eq!(rows, ms, "{at}: {gid} milestone rows");
            for row in &g.milestones {
                let of: Vec<&CardRow> = cards
                    .iter()
                    .copied()
                    .filter(|c| c.milestone == Some(row.milestone))
                    .collect();
                assert_eq!(
                    (row.total, row.merged, row.running, row.held),
                    (
                        of.len() as i64,
                        n(&of, S::Merged),
                        n(&of, S::Running),
                        n(&of, S::Held)
                    ),
                    "{at}: {gid} {:?} row",
                    row.milestone
                );
            }
            if g.preview_ready {
                assert!(
                    cards
                        .iter()
                        .filter(|c| c.milestone == Some(Milestone::M1))
                        .all(|c| c.state == S::Merged),
                    "{at}: {gid} preview before M1 merged"
                );
            }
            assert_eq!(
                st.phase0.iter().any(|p| &p.goal_id == gid),
                is_phase0(g.phase),
                "{at}: {gid} phase-0 session"
            );
            if cards.is_empty() {
                continue;
            }
            // §3.2 3 and 4: every build card has an acceptance test card in its milestone, and one
            // end-to-end test card (M3) covers the goal. v4 `deps_ready`: a build card starts only
            // once that test card is pinned; the test card merges with the last of its builds.
            let tests = |m: Option<Milestone>| {
                cards
                    .iter()
                    .copied()
                    .filter(move |t| t.kind == CardKind::Test && t.milestone == m)
            };
            assert!(
                tests(Some(Milestone::M3)).count() > 0,
                "{at}: {gid} has no end-to-end test card"
            );
            for b in cards.iter().filter(|c| c.kind == CardKind::Build) {
                assert!(
                    tests(b.milestone).count() > 0,
                    "{at}: {} has no test card",
                    b.card_id
                );
                if !matches!(b.state, S::Waiting | S::Stopped | S::Cancelled) {
                    assert!(
                        tests(b.milestone).any(|t| matches!(t.state, S::Pinned | S::Merged)),
                        "{at}: {} started before its acceptance test was pinned",
                        b.card_id
                    );
                }
            }
            for t in cards
                .iter()
                .filter(|c| c.kind == CardKind::Test && c.state == S::Merged)
            {
                assert!(
                    cards
                        .iter()
                        .filter(|b| b.kind == CardKind::Build && b.milestone == t.milestone)
                        .all(|b| b.state == S::Merged),
                    "{at}: {} merged before its builds",
                    t.card_id
                );
            }
        }
        // With one goal running, the line's share is that goal's (§27.3 VerifyShare).
        let open: Vec<&GoalRow> = st
            .goals
            .iter()
            .filter(|g| g.phase == GoalPhase::Running)
            .collect();
        if let [g] = open.as_slice() {
            assert_eq!(g.verify_share, o.verify_share, "{at}: verify share");
        }

        // To-do items: in their column, about things that exist.
        for (col, urgency) in [
            (&st.todo.decide_now, Urgency::DecideNow),
            (&st.todo.fyi, Urgency::Fyi),
        ] {
            for item in col {
                assert_eq!(item.urgency, urgency, "{at}: {}", item.item_id);
            }
        }
        for item in st.todo.decide_now.iter().chain(&st.todo.fyi) {
            let id = &item.item_id;
            if let Some(t) = &item.target {
                use orch_contract::ids::Kind;
                match t.kind {
                    Kind::Card => {
                        card_of(st, &t.id);
                    }
                    Kind::Goal => assert!(st.goals.iter().any(|g| g.goal_id == t.id), "{at}: {id}"),
                    Kind::Repo => assert!(st.goals.iter().any(|g| g.repo_id == t.id), "{at}: {id}"),
                    Kind::PackageRequest => {
                        let p = item.package.as_ref().unwrap();
                        let card = card_of(st, &p.card_id);
                        assert_eq!(
                            (
                                p.request_id.as_str(),
                                card.state,
                                card.attempt_id.as_deref(),
                                card.goal_id.as_str()
                            ),
                            (
                                t.id.as_str(),
                                S::WaitingEnv,
                                Some(p.attempt_id.as_str()),
                                p.goal_id.as_str()
                            ),
                            "{at}: {id}"
                        );
                    }
                    Kind::Briefing => assert!(st.unread_briefings >= 1, "{at}: {id}"),
                    _ => {}
                }
            }
            if item.kind == TodoKind::Unhold {
                let card = card_of(st, &item.target.as_ref().unwrap().id);
                assert!(card.state == S::Held, "{at}: {id} on a card not held");
            }
        }

        // Stops (D2, §26.4, §26.6, §27.5): a full stop pauses the engine for the person and ends
        // every worker; each stop or pause has its resume item; only the full stop's and the
        // changed repository's are human-only.
        let e = &st.engine;
        let full = e.stops.iter().any(|s| s.scope == "all");
        let human_pause =
            e.state == EngineState::Paused && e.paused_reason.as_deref() == Some("human");
        if full {
            assert!(human_pause && running.is_empty(), "{at}: full stop");
        }
        if e.state == EngineState::Running {
            assert!(e.paused_reason.is_none(), "{at}");
        }
        let items = |k: TodoKind| st.todo.decide_now.iter().filter(move |i| i.kind == k);
        assert_eq!(
            items(TodoKind::ResumeAll).count(),
            usize::from(full),
            "{at}"
        );
        assert_eq!(
            items(TodoKind::ResumePause).count(),
            usize::from(human_pause && !full),
            "{at}"
        );
        let mut stopped: Vec<&str> = e
            .stops
            .iter()
            .filter(|s| s.scope != "all")
            .flat_map(|s| s.targets.iter().map(String::as_str))
            .collect();
        let mut scoped: Vec<&str> = items(TodoKind::ResumeScope)
            .map(|i| i.target.as_ref().unwrap().id.as_str())
            .collect();
        stopped.sort_unstable();
        scoped.sort_unstable();
        assert_eq!(stopped, scoped, "{at}: one resume_scope item per stop");
        // A changed repository (scope `repo`, §27.3) stops merges, not cards.
        let repos: Vec<&str> = e
            .stops
            .iter()
            .filter(|s| s.scope == "repo")
            .flat_map(|s| s.targets.iter().map(String::as_str))
            .collect();
        for id in stopped.iter().filter(|id| !repos.contains(id)) {
            assert_eq!(card_of(st, id).state, S::Stopped, "{at}: {id}");
        }
        for k in [
            TodoKind::ResumeAll,
            TodoKind::ResumePause,
            TodoKind::ResumeScope,
        ] {
            for item in items(k) {
                let a = &item.actions[0];
                let repo = item
                    .target
                    .as_ref()
                    .is_some_and(|t| repos.contains(&t.id.as_str()));
                assert_eq!(item.repo_changes.is_some(), repo, "{at}: {}", item.item_id);
                let human = k == TodoKind::ResumeAll || repo;
                assert_eq!(
                    (a.action, a.human_only, a.needs_confirm),
                    (Some(ActionKind::Resume), human, human),
                    "{at}: {}",
                    item.item_id
                );
            }
        }
    }

    #[test]
    fn home_area_states_are_ones_an_engine_could_send() {
        for name in HOME_AREA {
            let states = settled_states_of(name);
            assert!(states.len() >= 2, "{name}: nothing happens");
            for (at, st) in &states {
                engine_could_send(at, st);
            }
        }
    }

    /// Keys the home keeps for itself; an item's `ActionSpec.key` never uses one (§26.11).
    const HOME_KEYS: &[&str] = &["s", "p", "g", "m", "w", "e", "o", "b", "u", "q"];

    #[test]
    fn home_running_feeds_each_card_and_the_counters_follow_the_cards() {
        use std::collections::BTreeMap;
        let mut mock = MockEngine::load("home_running").unwrap();
        let start = mock.snapshot().unwrap();
        // §26.1 badges: foreground, cross-vendor judging, review-important, no stop; both limits
        // were seen minutes ago, so they are exact.
        let m = &start.modes;
        assert_eq!(
            (m.run_mode, m.judge_diversity, m.approval_default),
            (
                RunMode::Foreground,
                JudgeDiversity::CrossVendor,
                ApprovalMode::ReviewImportant
            )
        );
        assert_eq!(start.engine.state, EngineState::Running);
        assert!(start.engine.stops.is_empty(), "no stop badge");
        let knowledge: Vec<_> = start.limits.iter().map(|r| r.knowledge).collect();
        assert_eq!(knowledge, [QuotaKnowledge::Exact, QuotaKnowledge::Exact]);
        assert_eq!(start.goals[0].playbook, PlaybookKind::Prototype);
        // A running card row shows its route and the model's short name (§26, U24).
        let running: Vec<&CardRow> = start
            .cards
            .iter()
            .filter(|c| c.state == CardState::Running)
            .collect();
        assert_eq!(running.len(), 4);
        assert!(
            running
                .iter()
                .all(|c| c.model.is_some() && c.route.is_some())
        );
        // The §26 mock-up's engine feed lines (§26.2, U51, U54): a card being checked shows its
        // evidence progress, and a lineage that failed twice at the same gate runs its third attempt
        // as a premise review by another company's model. Both are engine stages with no worker
        // text.
        let feed = |id: &str| {
            let c = card_of(&start, id);
            let a = c.activity.as_ref().unwrap();
            assert!(a.object.is_none(), "{id} object");
            let stage = a.stage.as_ref().unwrap_or_else(|| panic!("{id} stage"));
            (c.state, a.verb, c.attempt_mode, stage.key)
        };
        assert_eq!(
            feed("C00021"),
            (
                CardState::Checking,
                ActivityVerb::Proving,
                Some(AttemptMode::Normal),
                MessageKey::ProofProgressShots
            )
        );
        assert_eq!(
            feed("C00022"),
            (
                CardState::Running,
                ActivityVerb::PremiseReview,
                Some(AttemptMode::PremiseReview),
                MessageKey::PremiseReviewingOtherVendor
            )
        );

        mock.play_to_end().unwrap();
        // At most two feed updates a second per card (§26.2).
        let mut last: BTreeMap<String, f64> = BTreeMap::new();
        let mut c12 = Vec::new();
        for e in mock.sent() {
            if let UxEventBody::Activity { card_id, line, .. } = &e.body {
                if let Some(prev) = last.insert(card_id.clone(), e.at) {
                    assert!(e.at - prev >= 0.5, "{card_id}: {} after {prev}", e.at);
                }
                if card_id == "C00012" {
                    c12.push(line.verb);
                }
            }
        }
        assert_eq!(c12, [ActivityVerb::Editing, ActivityVerb::Testing]);
        // The tested card went to judging, then merged; the rows followed (checked at every state by
        // `home_area_states_are_ones_an_engine_could_send`).
        let judged = settled_states(&mock)
            .into_iter()
            .any(|st| card_of(&st, "C00012").state == CardState::Judging);
        assert!(judged, "C00012 never judged");
        assert!(mock.sent().iter().any(
            |e| matches!(&e.body, UxEventBody::Merged { card_id, .. } if card_id == "C00012")
        ));
        let end = mock.state();
        let c = card_of(end, "C00012");
        assert_eq!(c.state, CardState::Merged);
        assert!(c.activity.is_none() && c.model.is_none());
        assert_eq!(
            (end.counters.merged_today, end.goals[0].cards_merged),
            (2, 2)
        );
    }

    #[test]
    fn home_running_board_splits_and_numbers_both_columns() {
        let st = MockEngine::load("home_running").unwrap().state().clone();
        let numbered = numbered_board(&st.todo);
        let want = [
            "unhold:C00019",
            "unhold:C00014",
            "package_request:D3",
            "briefing_unread:B7",
            "cli_followed:claude",
        ];
        assert_eq!(
            numbered,
            want.iter()
                .enumerate()
                .map(|(i, id)| (i + 1, (*id).to_owned()))
                .collect::<Vec<_>>()
        );
        // The engine's order is not the screen's.
        let engine: Vec<&str> = st
            .todo
            .decide_now
            .iter()
            .chain(&st.todo.fyi)
            .map(|i| i.item_id.as_str())
            .collect();
        assert_ne!(engine, want);
        for item in st.todo.decide_now.iter().chain(&st.todo.fyi) {
            assert_eq!(item.actions[0].key, "enter", "{}", item.item_id);
            for a in &item.actions {
                assert!(!HOME_KEYS.contains(&a.key.as_str()), "{}", item.item_id);
            }
        }
        // A held card's item opens the three-tab diagnosis; the human-only unhold is inside it.
        for item in st
            .todo
            .decide_now
            .iter()
            .filter(|i| i.kind == TodoKind::Unhold)
        {
            let enter = &item.actions[0];
            assert_eq!(
                (enter.query.as_deref(), enter.action),
                (Some("diagnosis"), None)
            );
        }
        // The package request (§26.4): Enter approves and x rejects, with no modal.
        let pkg = st
            .todo
            .decide_now
            .iter()
            .find(|i| i.kind == TodoKind::PackageRequest)
            .unwrap();
        let decisions: Vec<(&str, Option<ActionKind>, &str, bool)> = pkg
            .actions
            .iter()
            .map(|a| {
                (
                    a.key.as_str(),
                    a.action,
                    a.params[0].choices[0].value.as_str(),
                    a.needs_confirm,
                )
            })
            .collect();
        assert_eq!(
            decisions,
            [
                ("enter", Some(ActionKind::PackageDecide), "approve", false),
                ("x", Some(ActionKind::PackageDecide), "reject", false)
            ]
        );
        let brief = st
            .todo
            .fyi
            .iter()
            .find(|i| i.kind == TodoKind::BriefingUnread)
            .unwrap();
        assert_eq!(brief.actions[0].query.as_deref(), Some("briefing"));
    }

    #[test]
    fn home_single_judge_shows_the_red_badge_refuses_unattended_and_turns_cross_with_a_second_cli()
    {
        let mut mock = MockEngine::load("home_single_judge").unwrap();
        let st = mock.state().clone();
        assert_eq!(st.modes.judge_diversity, JudgeDiversity::SingleModel);
        // One model only: every route of every role runs it.
        let mut models: Vec<(&str, Option<&str>)> = st
            .orchestration
            .roles
            .iter()
            .flat_map(|r| &r.models)
            .map(|m| (m.vendor.as_str(), m.requested.as_deref()))
            .collect();
        models.dedup();
        assert_eq!(models, [("anthropic", Some("model-a"))]);
        // §34 answer 2: foreground and the goal's branch only.
        assert_eq!(st.modes.run_mode, RunMode::Foreground);
        assert!(
            st.goals
                .iter()
                .all(|g| g.landing_target == LandingTarget::Branch)
        );
        let item = &st.todo.decide_now[0];
        assert_eq!(item.kind, TodoKind::NoCrossVerifier);
        let enter = &item.actions[0];
        assert_eq!(
            (enter.key.as_str(), enter.action),
            ("enter", Some(ActionKind::CredConnect))
        );
        assert!(!enter.human_only);
        let choices: Vec<&str> = enter.params[0]
            .choices
            .iter()
            .map(|c| c.value.as_str())
            .collect();
        assert!(choices.contains(&"agy"));

        // A policy refusal (v4 ErrorCode refused), answered by the engine, not the Mock's default.
        let unattended = ActionParams::SettingsSet {
            key: SettingKey::RunMode,
            value: Scalar::Str("unattended".into()),
        };
        let open = mock.unused_responses().len();
        let r = act_item(&mut mock, "u", ActionKind::SettingsSet, None, unattended);
        assert_eq!(mock.unused_responses().len(), open - 1, "scripted refusal");
        assert_eq!(r.status, ActionStatus::Rejected);
        assert_eq!(r.error.unwrap().code, "refused");
        assert_eq!(mock.state(), &st);

        // Enter: the TUI runs the login command in safe_suspend; nothing changes before the recheck.
        let agy = || "agy".to_owned();
        let r = act_item(
            &mut mock,
            "c",
            ActionKind::CredConnect,
            Some(&item.item_id),
            ActionParams::CredConnect { harness: agy() },
        );
        assert_eq!(r.status, ActionStatus::Done);
        assert!(
            matches!(&r.result, Some(ActionResult::SuspendCommand { argv, .. }) if argv[0] == "agy")
        );
        assert_eq!(mock.state(), &st);
        let r = act_item(
            &mut mock,
            "k",
            ActionKind::CliRecheck,
            None,
            ActionParams::CliRecheck { harness: agy() },
        );
        let Some(ActionResult::CliDetect { detect }) = r.result else {
            panic!("{r:?}")
        };
        assert_eq!(detect.login, LoginState::Ok);
        // The next verdicts are cross-vendor: the badge turns green and the item goes; the new
        // account shows with unknown usage.
        let st = mock.state();
        assert_eq!(st.modes.judge_diversity, JudgeDiversity::CrossVendor);
        let o = &st.orchestration;
        assert_ne!(
            role_of(o, "verify").models[0].vendor,
            role_of(o, "build").models[0].vendor
        );
        assert!(st.todo.decide_now.is_empty());
        let agy_row = st.limits.iter().find(|l| l.account == "acct-agy").unwrap();
        assert_eq!(agy_row.knowledge, QuotaKnowledge::Unknown);
        // The row stays as the clock moves the other rows (past 30 minutes the claude row is
        // only a lower bound), and it is the row derive_limit_row gives for an account with no
        // observation yet, with the quota source the recheck reported (DESIGN.md §33).
        mock.advance(1800.0).unwrap();
        let st = mock.state();
        let claude_row = st.limits.iter().find(|l| l.account == "acct-claude");
        assert_eq!(claude_row.unwrap().knowledge, QuotaKnowledge::LowerBound);
        let agy = LimitAccount {
            account: "acct-agy",
            vendor: "google",
            unobserved_source: detect.quota_source,
        };
        let agy_rows: Vec<&LimitRow> = st
            .limits
            .iter()
            .filter(|l| l.account == "acct-agy")
            .collect();
        assert_eq!(
            agy_rows,
            [&derive_limit_row(&agy, None, Some(1), mock.now())]
        );
        all_used(&mock);
    }

    /// The agy row the recheck of home_single_judge sends.
    const AGY_ROW: &str = "/responses/2/events/0/limit";

    /// home_single_judge with `edit` applied to its JSON.
    fn single_judge_with(
        edit: impl FnOnce(&mut serde_json::Value),
    ) -> Result<MockEngine, ScenarioError> {
        let path = orch_mock::scenario_dir().join("home_single_judge.json");
        let mut s: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        edit(&mut s);
        MockEngine::from_json(&s.to_string())
    }

    #[track_caller]
    fn refused_row(edit: impl FnOnce(&mut serde_json::Value)) -> String {
        match single_judge_with(edit) {
            Err(ScenarioError::LimitRow {
                scenario: None,
                account,
                ..
            }) => account,
            Err(e) => panic!("{e}"),
            Ok(_) => panic!("the scenario loads"),
        }
    }

    #[test]
    fn a_limit_row_the_mock_would_not_derive_does_not_load() {
        // A usage share with no observation behind it.
        let account = refused_row(|s| s.pointer_mut(AGY_ROW).unwrap()["used_pct"] = 10.into());
        assert_eq!(account, "acct-agy");
        // An observed row: observations go in `quota`, where the clock moves them.
        let account = refused_row(|s| {
            let row = s.pointer_mut(AGY_ROW).unwrap();
            row["window"] = "weekly".into();
            row["observed_at"] = 1765399990.0.into();
            row["used_pct"] = 10.into();
            row["knowledge"] = "exact".into();
            row["concurrency_cap"] = serde_json::Value::Null;
        });
        assert_eq!(account, "acct-agy");
        // The same in a `limits` set of the script.
        let account = refused_row(|s| {
            let mut row = s.pointer(AGY_ROW).unwrap().clone();
            row["used_pct"] = 10.into();
            s["script"] = serde_json::json!([
                {"after_s": 1, "event": {"kind": "limits", "limits": [row]}}
            ]);
        });
        assert_eq!(account, "acct-agy");
        // One account twice in a `limits` set: the Mock derives one row for it.
        let account = refused_row(|s| {
            let row = s.pointer(AGY_ROW).unwrap().clone();
            s["script"] = serde_json::json!([
                {"after_s": 1, "event": {"kind": "limits", "limits": [row, row]}}
            ]);
        });
        assert_eq!(account, "acct-agy");
        // A row with no observation for an account `quota` observes.
        let claude = serde_json::json!({
            "account": "acct-claude", "vendor": "anthropic", "used_pct": null, "window": null,
            "resets_at": null, "source": "passive", "knowledge": "unknown", "observed_at": null,
            "concurrency_cap": null
        });
        let account = refused_row(|s| *s.pointer_mut(AGY_ROW).unwrap() = claude.clone());
        assert_eq!(account, "acct-claude");
        // A `quota` account under another vendor.
        let account = refused_row(|s| {
            s["quota"][0]["observations"] = serde_json::json!([]);
            let mut row = claude.clone();
            row["vendor"] = "google".into();
            *s.pointer_mut(AGY_ROW).unwrap() = row;
        });
        assert_eq!(account, "acct-claude");
        // A start row of its own: the start rows come from `quota`.
        let account = refused_row(|s| {
            let row = s.pointer(AGY_ROW).unwrap().clone();
            s["snapshot"]["limits"] = serde_json::json!([row]);
        });
        assert_eq!(account, "acct-agy");
    }

    #[test]
    fn a_scripted_limit_row_updates_its_quota_account_and_a_limits_set_replaces_them() {
        let agy = |source, cap, now| {
            let account = LimitAccount {
                account: "acct-agy",
                vendor: "google",
                unobserved_source: source,
            };
            derive_limit_row(&account, None, cap, now)
        };
        let agy_rows = |m: &MockEngine| -> Vec<LimitRow> {
            m.state()
                .limits
                .iter()
                .filter(|l| l.account == "acct-agy")
                .cloned()
                .collect()
        };
        // agy is a quota account the engine knows nothing of yet; the recheck tells its quota
        // source and concurrency cap, and the Mock derives the row from them from then on.
        let mut mock = single_judge_with(|s| {
            s["quota"].as_array_mut().unwrap().push(serde_json::json!({
                "account": "acct-agy", "vendor": "google", "unobserved_source": "none",
                "concurrency_cap": null, "observations": []
            }));
        })
        .unwrap();
        assert_eq!(agy_rows(&mock), [agy(QuotaSource::None, None, mock.now())]);
        let recheck = ActionParams::CliRecheck {
            harness: "agy".into(),
        };
        act_item(&mut mock, "k", ActionKind::CliRecheck, None, recheck);
        mock.advance(1800.0).unwrap();
        assert_eq!(
            agy_rows(&mock),
            [agy(QuotaSource::Probe, Some(1), mock.now())]
        );

        // A `limits` set is the whole set from then on: the claude row does not come back.
        let mut mock = single_judge_with(|s| {
            let row = s.pointer(AGY_ROW).unwrap().clone();
            s["script"] = serde_json::json!([
                {"after_s": 1, "event": {"kind": "limits", "limits": [row]}}
            ]);
        })
        .unwrap();
        mock.advance(1800.0).unwrap();
        assert_eq!(
            mock.state().limits,
            [agy(QuotaSource::Probe, Some(1), mock.now())]
        );
    }

    #[test]
    fn home_metric_isolation_weak_badges_only_the_locally_scored_goal() {
        let badged = |st: &Snapshot| -> Vec<(String, bool)> {
            st.goals
                .iter()
                .map(|g| {
                    (
                        g.goal_id.clone(),
                        g.metric_scoring == Some(MetricScoring::Local),
                    )
                })
                .collect()
        };
        let want = [
            ("G1".to_owned(), true),
            ("G2".to_owned(), false),
            ("G3".to_owned(), false),
        ];
        let states = states_of("home_metric_isolation_weak");
        for st in &states {
            assert_eq!(badged(st), want);
            // Only goals with a metric check (the ML pipelines here) have a scoring at all.
            for g in &st.goals {
                assert_eq!(
                    g.metric_scoring.is_some(),
                    g.form == Some(ArtifactForm::MlPipeline),
                    "{}",
                    g.goal_id
                );
            }
            // On screen 3 the goal row's scoring is the confirmed blueprint's choice.
            for s in &st.phase0 {
                let g = st.goals.iter().find(|g| g.goal_id == s.goal_id).unwrap();
                let bp = s.blueprint.as_ref().unwrap();
                assert!(bp.confirmed.is_some());
                assert_eq!(
                    g.metric_scoring,
                    Some(bp.contracts.verification.metric_scoring)
                );
            }
        }
        let launching = &states[0];
        assert_eq!(launching.goals[1].phase, GoalPhase::Launching);
        assert_eq!(launching.phase0.len(), 1);
        let st = states.last().unwrap();
        let g2 = &st.goals[1];
        assert_eq!(
            (g2.phase, g2.metric_scoring, g2.playbook),
            (
                GoalPhase::Running,
                Some(MetricScoring::Docker),
                PlaybookKind::Hillclimb
            ),
            "competition Docker scoring: no badge once it runs"
        );
        assert!(st.phase0.is_empty(), "the launch ended screen 3");
        assert_eq!(g2.cards_total, 6);
        // Checks always run locally, so there is no isolation mode to badge (§26.1). The snapshot
        // has no such field, so no scenario data can say otherwise; nothing to assert here.
    }

    #[test]
    fn home_stopped_bang_stops_everything_and_only_the_person_lifts_a_stop() {
        let mut mock = MockEngine::load("home_stopped").unwrap();
        let full = |st: &Snapshot| st.engine.stops.iter().any(|s| s.scope == "all");
        let enter = |st: &Snapshot, kind: TodoKind| -> (bool, bool) {
            let item = st.todo.decide_now.iter().find(|i| i.kind == kind).unwrap();
            let a = &item.actions[0];
            assert_eq!(a.action, Some(ActionKind::Resume));
            (a.human_only, a.needs_confirm)
        };
        let st = mock.state().clone();
        assert!(!full(&st));
        assert_eq!(todo_kinds(&st.todo.decide_now), [TodoKind::ResumeScope]);
        // Lifting a card stop is an ordinary Enter (§27.5: only the full stop is human-only).
        assert_eq!(enter(&st, TodoKind::ResumeScope), (false, false));

        // `!`: stop{scope=all} at once, with no item and no modal (§26.11, §31 I3).
        let all = || ActionParams::Stop {
            scope: "all".into(),
            target: None,
        };
        let r = act_item(&mut mock, "bang", ActionKind::Stop, None, all());
        assert_eq!((r.status, r.challenge), (ActionStatus::Done, None));
        let st = mock.state().clone();
        // D2: the engine pauses for the person, with an `all` stop beside the card stop.
        assert!(full(&st), "the red full-stop badge");
        assert_eq!(
            (st.engine.state, st.engine.paused_reason.as_deref()),
            (EngineState::Paused, Some("human"))
        );
        assert!(
            st.cards.iter().all(|c| c.attempt_id.is_none()),
            "every worker ended"
        );
        assert!(st.orchestration.workers_by_model.is_empty());
        assert_eq!(
            todo_kinds(&st.todo.decide_now),
            [TodoKind::ResumeScope, TodoKind::ResumeAll],
            "one item per stop"
        );
        assert_eq!(enter(&st, TodoKind::ResumeAll), (true, true));

        // Enter on the full stop: the human-only modal first, nothing before confirm.
        let resume = || ActionParams::Resume {
            scope: "all".into(),
            target: None,
        };
        let r = act_item(
            &mut mock,
            "r",
            ActionKind::Resume,
            Some("resume_all:all"),
            resume(),
        );
        assert_eq!(r.status, ActionStatus::NeedsConfirm);
        let ch = r.challenge.unwrap();
        assert!(ch.human_only && ch.op == ActionKind::Resume);
        assert_eq!(mock.state(), &st);
        let confirm = ActionParams::Confirm {
            challenge_id: ch.challenge_id,
        };
        let r = act_item(&mut mock, "c", ActionKind::Confirm, None, confirm);
        assert_eq!(r.status, ActionStatus::Done);
        // Lifting the full stop keeps the card stop (v4 rule).
        let st = mock.state().clone();
        assert_eq!(st.engine.state, EngineState::Running);
        let stops: Vec<(&str, &[String])> = st
            .engine
            .stops
            .iter()
            .map(|s| (s.scope.as_str(), s.targets.as_slice()))
            .collect();
        assert_eq!(stops, [("card", &["C00024".to_owned()][..])]);
        assert_eq!(card_of(&st, "C00024").state, CardState::Stopped);
        for id in ["C00021", "C00022"] {
            assert_eq!(card_of(&st, id).state, CardState::Waiting, "{id}");
        }
        assert_eq!(todo_kinds(&st.todo.decide_now), [TodoKind::ResumeScope]);

        // `p` pauses the queue; lifting a pause needs no confirm at all (v4 §11.2).
        let pause = ActionParams::Pause {
            scope: "all".into(),
            target: None,
        };
        let r = act_item(&mut mock, "p", ActionKind::Pause, None, pause);
        assert_eq!(r.status, ActionStatus::Done);
        let st = mock.state().clone();
        assert_eq!(
            (st.engine.state, st.engine.paused_reason.as_deref()),
            (EngineState::Paused, Some("human"))
        );
        assert!(!full(&st), "a pause is not a stop");
        assert_eq!(enter(&st, TodoKind::ResumePause), (false, false));
        let r = act_item(
            &mut mock,
            "p2",
            ActionKind::Resume,
            Some("resume_pause:all"),
            resume(),
        );
        assert_eq!((r.status, r.challenge), (ActionStatus::Done, None));
        let st = mock.state().clone();
        assert_eq!(st.engine.state, EngineState::Running);
        assert_eq!(st.engine.stops.len(), 1);
        assert_eq!(todo_kinds(&st.todo.decide_now), [TodoKind::ResumeScope]);

        // Enter on the card stop: resume{scope=card, target} at once, no challenge.
        let r = act_item(
            &mut mock,
            "s",
            ActionKind::Resume,
            Some("resume_scope:C00024"),
            ActionParams::Resume {
                scope: "card".into(),
                target: Some("C00024".into()),
            },
        );
        assert_eq!((r.status, r.challenge), (ActionStatus::Done, None));
        let st = mock.state();
        assert!(st.engine.stops.is_empty());
        assert_eq!(card_of(st, "C00024").state, CardState::Waiting);
        assert!(st.todo.decide_now.is_empty());
        all_used(&mock);
    }

    #[test]
    fn peek_testing_shows_the_attempt_timeline_and_a_raw_log_page() {
        let mut mock = MockEngine::load("peek_testing").unwrap();
        let start = mock.scenario_start();
        let started_at = start.at - card_of(&start, "C00012").elapsed_s.unwrap() as f64;
        mock.play_to_end().unwrap();
        let st = mock.state().clone();
        let card = card_of(&st, "C00012");
        let attempt = card.attempt_id.clone().unwrap();
        let args = serde_json::json!({"attempt_id": attempt, "since_index": 0});
        let peek: PeekView = serde_json::from_value(mock.query("peek", &args).unwrap()).unwrap();
        assert_eq!(
            (peek.attempt_id.as_str(), peek.card_id.as_str()),
            (attempt.as_str(), "C00012")
        );
        // The head: CLI version, model with its trust mark and effort, as on the card row (§26.12).
        assert_eq!(peek.model, card.model);
        let model = peek.model.as_ref().unwrap();
        assert!(model.cli_version.is_some() && model.effort.is_some());
        // The timeline: at most 200 entries, in order, `next_index` right after the last, nothing
        // before the attempt started.
        assert!(!peek.entries.is_empty() && peek.entries.len() <= 200);
        for w in peek.entries.windows(2) {
            assert_eq!(w[0].index + 1, w[1].index);
            assert!(w[0].at <= w[1].at);
        }
        assert!(peek.entries[0].at >= started_at);
        let last = peek.entries.last().unwrap();
        assert_eq!(peek.next_index, last.index + 1);
        // Summaries are worker or model text, drawn as plain text and used for nothing.
        for e in &peek.entries {
            assert!(e.summary.tainted && e.summary.origin != TextOrigin::Engine);
        }
        // The last entry is the failing test run that the card's feed line shows, and a timeline
        // from index 0 holds every tool call the feed line counts.
        let feed = card.activity.as_ref().unwrap();
        assert_eq!(feed.verb, ActivityVerb::Testing);
        assert_eq!((last.at, last.is_error), (feed.at, true));
        assert!(
            last.summary
                .text
                .starts_with(&feed.object.as_ref().unwrap().text)
        );
        assert_eq!(peek.entries.iter().filter(|e| e.is_error).count(), 1);
        assert_eq!(peek.entries[0].index, 0);
        let tool_uses = peek.entries.iter().filter(|e| e.kind == "tool_use").count();
        assert_eq!(tool_uses as i64, feed.tool_calls);

        // `r`: a page of the cleaned raw log of the same attempt, as lines, never a path.
        let args = serde_json::json!({"attempt_id": attempt, "page": 2});
        let page: RawLogPage =
            serde_json::from_value(mock.query("raw_log", &args).unwrap()).unwrap();
        assert_eq!(page.attempt_id, attempt);
        assert_eq!(page.pages, peek.raw_pages);
        assert!((0..page.pages).contains(&page.page));
        assert!(!page.lines.is_empty());
        for l in &page.lines {
            assert!(l.tainted && l.origin == TextOrigin::Worker);
            assert!(!l.text.contains("logs/"), "no log file path: {}", l.text);
        }
        // Peek is read-only by construction: it is a query, and `MockEngine::query` cannot change
        // the state, so there is nothing to assert about it here.
    }

    /// The time of each orchestration or goal event that changed only the verification share.
    fn share_only_updates(mock: &MockEngine) -> Vec<(String, f64)> {
        let mut st = mock.scenario_start();
        let mut out = Vec::new();
        for e in mock.sent() {
            match &e.body {
                UxEventBody::Orchestration { orchestration } => {
                    let mut same = orchestration.clone();
                    same.verify_share = st.orchestration.verify_share.clone();
                    if same == st.orchestration && *orchestration != st.orchestration {
                        out.push(("line".to_owned(), e.at));
                    }
                }
                UxEventBody::GoalUpsert { goal } => {
                    if let Some(old) = st.goals.iter().find(|g| g.goal_id == goal.goal_id) {
                        let mut same = goal.clone();
                        same.verify_share = old.verify_share.clone();
                        same.updated_at = old.updated_at;
                        if &same == old && goal.verify_share != old.verify_share {
                            out.push((goal.goal_id.clone(), e.at));
                        }
                    }
                }
                _ => {}
            }
            st = reduce(&st, e).unwrap();
        }
        out
    }

    #[test]
    fn orch_mixed_models_shows_each_role_route_model_and_the_verify_share() {
        use std::collections::BTreeSet;
        let mut mock = MockEngine::load("orch_mixed_models").unwrap();
        let st = mock.state().clone();
        let o = &st.orchestration;
        // Plan on one vendor, verify on the other vendor's strongest model first, build on both.
        assert_eq!(role_of(o, "plan").models[0].vendor, "anthropic");
        assert_eq!(role_of(o, "verify").models[0].vendor, "google");
        let build: BTreeSet<&str> = role_of(o, "build")
            .models
            .iter()
            .map(|m| m.vendor.as_str())
            .collect();
        assert_eq!(build.len(), 2);
        // Trust marks (§26.12): requested and CLI-reported carry no served model; only a
        // served-confirmed one does.
        let mut marks = BTreeSet::new();
        for m in o.roles.iter().flat_map(|r| &r.models) {
            marks.insert(m.confidence);
            match m.confidence {
                ModelConfidence::Requested => assert!(m.reported.is_none() && m.served.is_empty()),
                ModelConfidence::CliReported => {
                    assert!(m.reported.is_some() && m.served.is_empty())
                }
                ModelConfidence::ServedConfirmed => {
                    assert!(m.served.iter().any(|s| Some(s) == m.requested.as_ref()));
                }
                _ => {}
            }
            assert!(!m.mismatch);
        }
        assert_eq!(marks.len(), 3);
        // Workers per model: the line's "model-b×2 model-g×1" are the running cards.
        let workers: Vec<(&str, i64)> = o
            .workers_by_model
            .iter()
            .map(|w| (w.label.as_str(), w.running))
            .collect();
        assert_eq!(workers, [("model-b", 2), ("model-g", 1)]);
        assert_eq!(
            o.verify_share,
            VerifyShare {
                target: 0.7,
                actual: Some(0.64)
            }
        );

        mock.play_to_end().unwrap();
        // Updates caused by the share alone come at most every 30 s (§27.3).
        let updates = share_only_updates(&mock);
        for who in ["line", "G3"] {
            let at: Vec<f64> = updates.iter().filter(|u| u.0 == who).map(|u| u.1).collect();
            assert!(at.len() >= 2, "{who}: {updates:?}");
            for w in at.windows(2) {
                assert!(w[1] - w[0] >= 30.0, "{who}: {w:?}");
            }
        }
        let end = mock.state().clone();
        assert_eq!(end.orchestration.verify_share.actual, Some(0.68));
        assert_eq!(role_of(&end.orchestration, "verify").running_attempts, 1);
        let w: OrchestrationView = serde_json::from_value(
            mock.query("orchestration", &serde_json::Value::Null)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(w, end.orchestration, "the w screen shows the same view");
    }

    #[test]
    fn orch_route_skipped_login_skips_the_agy_routes_until_the_login_is_back() {
        let mut mock = MockEngine::load("orch_route_skipped_login").unwrap();
        let st = mock.state().clone();
        // Unknown usage is no reason to skip a route; only the concurrency is lower (§26.12).
        let agy = st.limits.iter().find(|r| r.account == "acct-agy").unwrap();
        assert_eq!(
            (agy.knowledge, agy.concurrency_cap),
            (QuotaKnowledge::Unknown, Some(1))
        );
        for r in &st.orchestration.roles {
            assert!(r.skipped.is_empty() && r.active == r.order, "{}", r.role);
        }
        assert_eq!(st.modes.judge_diversity, JudgeDiversity::CrossVendor);

        mock.play_to_end().unwrap();
        let st = mock.state().clone();
        let o = &st.orchestration;
        // Every agy route is skipped because its login is gone (§26.12).
        let skipped: Vec<(&str, MessageKey)> = o
            .roles
            .iter()
            .flat_map(|r| &r.skipped)
            .map(|s| (s.offering_id.as_str(), s.reason.key))
            .collect();
        let login = MessageKey::RouteSkipLoginNeeded;
        assert_eq!(
            skipped,
            [
                ("agy-plan", login),
                ("agy-test", login),
                ("agy-build", login),
                ("agy-verify", login)
            ]
        );
        // Verify falls back to the builders' vendor: the badge turns yellow (§23.1 table).
        assert_eq!(
            st.modes.judge_diversity,
            JudgeDiversity::SameVendorDiffModel
        );
        let (v, b) = (
            &role_of(o, "verify").models[0],
            &role_of(o, "build").models[0],
        );
        assert_eq!(
            (v.vendor.as_str(), b.vendor.as_str()),
            ("anthropic", "anthropic")
        );
        assert_ne!(v.requested, b.requested, "another model of the same vendor");
        let item = st
            .todo
            .decide_now
            .iter()
            .find(|i| i.kind == TodoKind::AgyLogin)
            .unwrap();
        let enter = &item.actions[0];
        assert_eq!(enter.action, Some(ActionKind::CredConnect));
        assert!(!enter.human_only);
        // The harness the TUI sends is in the spec, not guessed from the item (§26.4).
        let harness: Vec<(&str, &str)> = enter
            .params
            .iter()
            .flat_map(|p| {
                p.choices
                    .iter()
                    .map(move |c| (p.name.as_str(), c.value.as_str()))
            })
            .collect();
        assert_eq!(harness, [("harness", "agy")]);

        let agy = || "agy".to_owned();
        let r = act_item(
            &mut mock,
            "l",
            ActionKind::CredConnect,
            Some(&item.item_id),
            ActionParams::CredConnect { harness: agy() },
        );
        assert!(matches!(
            r.result,
            Some(ActionResult::SuspendCommand { .. })
        ));
        assert_eq!(mock.state(), &st, "nothing changes before the recheck");
        let r = act_item(
            &mut mock,
            "k",
            ActionKind::CliRecheck,
            None,
            ActionParams::CliRecheck { harness: agy() },
        );
        assert!(
            matches!(&r.result, Some(ActionResult::CliDetect { detect }) if detect.login == LoginState::Ok)
        );
        let st = mock.state();
        for r in &st.orchestration.roles {
            assert!(r.skipped.is_empty() && r.active == r.order, "{}", r.role);
        }
        assert_eq!(st.modes.judge_diversity, JudgeDiversity::CrossVendor);
        assert!(
            !st.todo
                .decide_now
                .iter()
                .any(|i| i.kind == TodoKind::AgyLogin)
        );
        all_used(&mock);
    }

    #[test]
    fn orch_model_mismatch_moves_from_requested_to_reported_to_a_different_served_model() {
        let states = states_of("orch_model_mismatch");
        let mut marks: Vec<ModelConfidence> = states
            .iter()
            .filter_map(|s| card_of(s, "C00012").model.as_ref().map(|m| m.confidence))
            .collect();
        marks.dedup();
        assert_eq!(
            marks,
            [
                ModelConfidence::Requested,
                ModelConfidence::CliReported,
                ModelConfidence::ServedConfirmed
            ]
        );
        // No check mark before the served model is known; mismatch means it differs (§26.12).
        for st in &states {
            let models = st
                .cards
                .iter()
                .filter_map(|c| c.model.as_ref())
                .chain(st.orchestration.roles.iter().flat_map(|r| &r.models));
            for m in models {
                let confirmed = m.confidence == ModelConfidence::ServedConfirmed;
                assert!(confirmed || m.served.is_empty());
                assert_eq!(
                    m.mismatch,
                    confirmed && m.requested.as_ref().is_some_and(|r| !m.served.contains(r))
                );
            }
            // The CLI's init event names the model before any tool use or text: while the model is
            // only requested, the card has no feed line.
            let c = card_of(st, "C00012");
            if c.model.as_ref().unwrap().confidence == ModelConfidence::Requested {
                assert!(c.activity.is_none());
            }
        }
        let mut mock = MockEngine::load("orch_model_mismatch").unwrap();
        mock.play_to_end().unwrap();
        let st = mock.state().clone();
        let c = card_of(&st, "C00012");
        // The attempt started with the scenario; its time follows the clock.
        assert_eq!(c.elapsed_s, Some((st.at - mock.scenario_start().at) as u64));
        let m = c.model.clone().unwrap();
        assert!(m.mismatch);
        assert_eq!(
            (m.requested.as_deref(), m.served.as_slice()),
            (Some("model-b"), &["model-b-next".to_owned()][..])
        );
        // The run-configuration line shows the same, sent as an orchestration event with the card.
        assert_eq!(role_of(&st.orchestration, "build").models[0], m);
        let when = |want: fn(&UxEventBody) -> bool| {
            mock.sent().iter().find(|e| want(&e.body)).map(|e| e.at)
        };
        let card_at = when(
            |b| matches!(b, UxEventBody::CardUpsert { card } if card.model.as_ref().is_some_and(|m| m.mismatch)),
        );
        let line_at = when(
            |b| matches!(b, UxEventBody::Orchestration { orchestration } if orchestration.roles.iter().flat_map(|r| &r.models).any(|m| m.mismatch)),
        );
        assert!(card_at.is_some());
        assert_eq!(card_at, line_at);
        // A served model the plan did not expect: model_plan_changed in fyi, Enter opens `w`.
        let item = st
            .todo
            .fyi
            .iter()
            .find(|i| i.kind == TodoKind::ModelPlanChanged)
            .unwrap();
        let enter = &item.actions[0];
        assert_eq!(
            (enter.key.as_str(), enter.query.as_deref(), enter.action),
            ("enter", Some("orchestration"), None)
        );
        let w: OrchestrationView = serde_json::from_value(
            mock.query("orchestration", &serde_json::Value::Null)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(w, st.orchestration);
    }

    #[test]
    fn orch_commander_not_yet_stays_not_yet_with_no_commander_route_or_item() {
        let not_yet = CommanderView {
            state: CommanderState::NotYet,
            generation: None,
            route: None,
            model: None,
            context_pct: None,
            last_turn_at: None,
            actions_pending: 0,
        };
        let none_for_commander = |st: &Snapshot| {
            st.todo.decide_now.iter().chain(&st.todo.fyi).all(|i| {
                !matches!(
                    i.kind,
                    TodoKind::CommanderMassAction | TodoKind::DecisionConfirm
                )
            })
        };
        for st in states_of("orch_commander_not_yet") {
            assert_eq!(st.orchestration.commander, not_yet);
            assert!(
                st.orchestration
                    .roles
                    .iter()
                    .all(|r| !r.role.starts_with("command")),
                "no commander route before P1b"
            );
            assert!(none_for_commander(&st));
        }
        let mut mock = MockEngine::load("orch_commander_not_yet").unwrap();
        mock.play_to_end().unwrap();
        // The engine kept scheduling on its rules: another card started and the line followed.
        let st = mock.state().clone();
        assert_eq!(card_of(&st, "C00015").state, CardState::Running);
        assert_eq!(role_of(&st.orchestration, "build").running_attempts, 2);
        let w: OrchestrationView = serde_json::from_value(
            mock.query("orchestration", &serde_json::Value::Null)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(w.commander, not_yet);
        assert_eq!(w, st.orchestration);
    }
}

/// The 3-tab hold diagnosis and the screen 4 quality-strategy scenarios (DESIGN.md §27.13).
mod hold_diagnosis_quality {
    use super::*;

    // Three-tab hold diagnosis and the screen 4 quality-strategy flows (DESIGN.md §25.5, §26.4).

    pub(super) fn card_of<'s>(st: &'s Snapshot, card_id: &str) -> &'s CardRow {
        st.cards
            .iter()
            .find(|c| c.card_id == card_id)
            .unwrap_or_else(|| panic!("no card {card_id}"))
    }

    /// Act on a to-do item as the TUI does: its id and the version it showed (`expect.item_version`).
    pub(super) fn act_item(
        mock: &mut MockEngine,
        id: &str,
        item: &TodoItem,
        params: ActionParams,
    ) -> ActionResponse {
        let mut r = request(id, params.action(), Some(&item.item_id), params);
        r.expect.item_version = Some(item.version);
        mock.act(&r).unwrap()
    }

    pub(super) fn confirm_with(
        mock: &mut MockEngine,
        id: &str,
        challenge: &ConfirmChallenge,
    ) -> ActionResponse {
        let params = ActionParams::Confirm {
            challenge_id: challenge.challenge_id.clone(),
        };
        mock.act(&request(id, ActionKind::Confirm, None, params))
            .unwrap()
    }

    /// The challenge of a `needs_confirm` answer.
    #[track_caller]
    pub(super) fn challenge_of(r: ActionResponse) -> ConfirmChallenge {
        assert_eq!(r.status, ActionStatus::NeedsConfirm);
        r.challenge.expect("needs_confirm carries a challenge")
    }

    /// (key, action, query) of every key an item shows.
    fn keys_of(item: &TodoItem) -> Vec<(&str, Option<ActionKind>, Option<&str>)> {
        item.actions
            .iter()
            .map(|a| (a.key.as_str(), a.action, a.query.as_deref()))
            .collect()
    }

    fn goal_ref() -> Option<TargetRef> {
        Some(TargetRef::new(ids::Kind::Goal, "G1").unwrap())
    }

    fn card_ref(card_id: &str) -> Option<TargetRef> {
        Some(TargetRef::new(ids::Kind::Card, card_id).unwrap())
    }

    /// Cards a milestone row counts as running: in flight between ready and merged.
    const IN_FLIGHT: [CardState; 7] = [
        CardState::Running,
        CardState::Checking,
        CardState::RedCheck,
        CardState::Judging,
        CardState::Queued,
        CardState::Merging,
        CardState::WaitingEnv,
    ];

    /// What the engine derives from its cards agrees with them: each goal's milestone rows and
    /// totals, the counters, the build role's running attempts and the workers by model; every
    /// to-do target exists; the plan has an acceptance test card for its build cards and the
    /// end-to-end acceptance card in M3 (§3.2 3-4, §27.3).
    #[track_caller]
    pub(super) fn board_agrees(st: &Snapshot) {
        let count = |f: &dyn Fn(&CardRow) -> bool| st.cards.iter().filter(|c| f(c)).count() as i64;
        for g in &st.goals {
            let ours = |m: Milestone, f: &dyn Fn(&CardRow) -> bool| {
                count(&|c| c.goal_id == g.goal_id && c.milestone == Some(m) && f(c))
            };
            for r in &g.milestones {
                let m = r.milestone;
                assert_eq!(
                    (r.total, r.merged, r.running, r.held),
                    (
                        ours(m, &|_| true),
                        ours(m, &|c| c.state == CardState::Merged),
                        ours(m, &|c| IN_FLIGHT.contains(&c.state)),
                        ours(m, &|c| c.state == CardState::Held),
                    ),
                    "{} {m:?} at seq {}",
                    g.goal_id,
                    st.seq
                );
            }
            let totals = (
                g.milestones.iter().map(|r| r.total).sum::<i64>(),
                g.milestones.iter().map(|r| r.merged).sum::<i64>(),
            );
            assert_eq!((g.cards_total, g.cards_merged), totals, "at seq {}", st.seq);
            if g.preview_ready {
                assert!(
                    m1_preview_due(st, g),
                    "{}: an M1 preview before M1 is merged with its proof passed, at seq {}",
                    g.goal_id,
                    st.seq
                );
            }
            let cards: Vec<&CardRow> = st.cards.iter().filter(|c| c.goal_id == g.goal_id).collect();
            let tests = |f: &dyn Fn(&CardRow) -> bool| {
                cards.iter().any(|t| t.kind == CardKind::Test && f(t))
            };
            // A build card's acceptance test card is planned in its milestone (a test card may serve
            // several build cards, §3.2 2); a hillclimb experiment is accepted by its metric instead.
            let builds = cards
                .iter()
                .filter(|c| c.kind == CardKind::Build && c.playbook != PlaybookKind::Hillclimb);
            for b in builds {
                assert!(
                    tests(&|t| t.milestone == b.milestone),
                    "{}: no acceptance test card",
                    b.card_id
                );
            }
            if cards.iter().any(|c| c.kind == CardKind::Build) {
                assert!(
                    tests(&|t| t.milestone == Some(Milestone::M3)),
                    "no end-to-end card"
                );
            }
        }
        let state = |s: &[CardState]| count(&|c| s.contains(&c.state));
        let c = &st.counters;
        assert_eq!(
            (
                c.running,
                c.judging,
                c.merge_queue,
                c.held,
                c.waiting_human,
                c.merged_today
            ),
            (
                state(&[CardState::Running]),
                state(&[CardState::Judging]),
                state(&[CardState::Queued, CardState::Merging]),
                state(&[CardState::Held]),
                st.todo.decide_now.len() as i64,
                state(&[CardState::Merged]),
            ),
            "counters at seq {}",
            st.seq
        );
        let mut workers = std::collections::BTreeMap::new();
        for c in st.cards.iter().filter(|c| c.state == CardState::Running) {
            let m = c.model.as_ref().expect("a running card names its model");
            let label = m.requested.clone().expect("the requested model");
            *workers.entry((label, m.vendor.clone())).or_insert(0) += 1;
        }
        let shown: std::collections::BTreeMap<(String, String), i64> = st
            .orchestration
            .workers_by_model
            .iter()
            .filter(|w| w.running > 0)
            .map(|w| ((w.label.clone(), w.vendor.clone()), w.running))
            .collect();
        assert_eq!(shown, workers, "workers by model at seq {}", st.seq);
        let build: i64 = st
            .orchestration
            .roles
            .iter()
            .filter(|r| r.role == "build")
            .map(|r| r.running_attempts)
            .sum();
        assert_eq!(
            build,
            count(&|c| c.state == CardState::Running && c.kind == CardKind::Build),
            "build attempts at seq {}",
            st.seq
        );
        for item in st.todo.decide_now.iter().chain(&st.todo.fyi) {
            match item.target.as_ref().map(|t| (t.kind, t.id.as_str())) {
                Some((ids::Kind::Card, id)) => {
                    assert!(st.cards.iter().any(|c| c.card_id == id), "{}", item.item_id)
                }
                Some((ids::Kind::Goal, id)) => {
                    assert!(st.goals.iter().any(|g| g.goal_id == id), "{}", item.item_id)
                }
                _ => {}
            }
        }
    }

    /// Every M1 card of the goal is merged and no `proof_failed` item for its M1 is open: the M1
    /// preview may be up (§25.5 M1 preview; §26.4: a failed M1 proof stops it).
    fn m1_preview_due(st: &Snapshot, g: &GoalRow) -> bool {
        let mut m1 = st
            .cards
            .iter()
            .filter(|c| c.goal_id == g.goal_id && c.milestone == Some(Milestone::M1))
            .peekable();
        let merged = m1.peek().is_some() && m1.all(|c| c.state == CardState::Merged);
        let failed = st.todo.decide_now.iter().chain(&st.todo.fyi).any(|i| {
            i.kind == TodoKind::ProofFailed
                && i.target.as_ref().map(|t| (t.kind, t.id.as_str()))
                    == Some((ids::Kind::Goal, g.goal_id.as_str()))
                && i.title.args.get("milestone") == Some(&Scalar::Str("M1".into()))
        });
        merged && !failed
    }

    /// The M1 preview is up exactly when M1 is merged with no failed M1 proof open and the M1 proof
    /// on the canonical main has reported: while its `proof_ready` is still to come there is no
    /// preview, and after it there is one (§25.5, §27.6: `proof_ready` before `m1_preview_ready`).
    #[track_caller]
    fn preview_agrees(st: &Snapshot, rest: &[UxEvent]) {
        for g in &st.goals {
            let proof_to_come = rest.iter().any(|e| {
                matches!(&e.body, UxEventBody::ProofReady { goal_id, milestone: Milestone::M1, card_id: None, .. }
                    if goal_id == &g.goal_id)
            });
            if g.preview_ready {
                assert!(
                    m1_preview_due(st, g) && !proof_to_come,
                    "{}: an M1 preview before M1 is merged with its proof passed, at seq {}",
                    g.goal_id,
                    st.seq
                );
            } else {
                assert!(
                    !m1_preview_due(st, g) || proof_to_come,
                    "{}: M1 merged with its proof passed but no preview, at seq {}",
                    g.goal_id,
                    st.seq
                );
            }
        }
    }

    /// `board_agrees` at the start and after every batch of events the Mock sent at one time (the
    /// engine sends a change as one batch: the rows, then what it derives from them), and
    /// `preview_agrees` also right after every `goal_upsert`, which carries `preview_ready` whole.
    /// The card rows keep the attempt counter's order.
    #[track_caller]
    pub(super) fn agrees_throughout(mock: &MockEngine) {
        let sent = mock.sent();
        let mut st = mock.scenario_start();
        board_agrees(&st);
        preview_agrees(&st, sent);
        for (i, e) in sent.iter().enumerate() {
            st = reduce(&st, e).unwrap();
            if sent.get(i + 1).is_none_or(|next| next.at != e.at) {
                board_agrees(&st);
                preview_agrees(&st, &sent[i + 1..]);
            } else if matches!(e.body, UxEventBody::GoalUpsert { .. }) {
                preview_agrees(&st, &sent[i + 1..]);
            }
        }
        attempts_rise(mock, None);
    }

    /// Attempt ids come from one rising counter, so an attempt never started before one with a
    /// lower id. A card row (or `premise_review_started`) shows an attempt by the time it is sent,
    /// which bounds the attempt's start from above; a card runs one attempt at a time (an arena card
    /// two), so an attempt that replaces the one its row showed started after that row was sent; a
    /// diagnosis gives each attempt's start (`AttemptBrief.started_at`).
    #[track_caller]
    fn attempts_rise(mock: &MockEngine, diag: Option<&FailureDiagnosis>) {
        // (attempt, earliest start, latest start)
        let mut bounds: Vec<(&str, f64, f64)> = Vec::new();
        // card -> the attempt its last row showed, and when
        let mut last = std::collections::BTreeMap::new();
        let start = mock.scenario_start();
        let rows = start.cards.iter().map(|c| (c, start.at));
        let sent = mock.sent().iter().filter_map(|e| match &e.body {
            UxEventBody::CardUpsert { card } => Some((card, e.at)),
            _ => None,
        });
        for (card, at) in rows.chain(sent) {
            if let Some(a) = card.attempt_id.as_deref() {
                let after = match last.get(card.card_id.as_str()) {
                    Some(&(Some(prev), t)) if prev != a && card.arena_peer.is_none() => {
                        f64::next_up(t)
                    }
                    _ => f64::NEG_INFINITY,
                };
                bounds.push((a, after, at));
            }
            last.insert(card.card_id.as_str(), (card.attempt_id.as_deref(), at));
        }
        for e in mock.sent() {
            if let UxEventBody::PremiseReviewStarted { attempt_id, .. } = &e.body {
                bounds.push((attempt_id, f64::NEG_INFINITY, e.at));
            }
        }
        for a in diag.iter().flat_map(|d| &d.attempts) {
            bounds.push((&a.attempt_id, a.started_at, a.started_at));
        }
        // attempt number -> (earliest, latest) start
        let mut span = std::collections::BTreeMap::new();
        for (id, lo, hi) in bounds {
            let n: u64 = id[1..]
                .parse()
                .unwrap_or_else(|_| panic!("attempt id {id}"));
            let s = span.entry(n).or_insert((f64::NEG_INFINITY, f64::INFINITY));
            *s = (s.0.max(lo), s.1.min(hi));
        }
        let spans: Vec<(u64, (f64, f64))> = span.into_iter().collect();
        for (i, (a, (lo, _))) in spans.iter().enumerate() {
            for (b, (_, hi)) in &spans[i + 1..] {
                assert!(
                    lo <= hi,
                    "attempt {a} started after {lo}, but attempt {b} was already shown at {hi}"
                );
            }
        }
    }

    /// The `diagnosis` answer (§27.10 `FailureDiagnosis`) a held card's item opens; its attempts
    /// and the card rows sent so far keep the attempt counter's order.
    #[track_caller]
    fn diagnosis(mock: &mut MockEngine, card_id: &str) -> FailureDiagnosis {
        let answer = mock
            .query("diagnosis", &serde_json::json!({ "card_id": card_id }))
            .unwrap();
        let d = serde_json::from_value(answer).unwrap();
        attempts_rise(mock, Some(&d));
        d
    }

    /// What a three-tab diagnosis says about the held card it opens on (§25.5, §27.10, §27.14).
    #[track_caller]
    fn diagnosis_of_held(d: &FailureDiagnosis, card: &CardRow) {
        let hold = card.hold.as_ref().expect("held");
        assert_eq!(
            (d.card_id.as_str(), d.lineage_id.as_str(), &d.lineage_name),
            (
                card.card_id.as_str(),
                card.lineage_id.as_str(),
                &card.lineage_name
            )
        );
        assert_eq!((d.hold_kind, d.strikes), (hold.hold_kind, hold.strikes));
        // The card was held on its last attempt.
        let last = d.attempts.last().expect("the attempts");
        assert_eq!(Some(&last.attempt_id), card.attempt_id.as_ref());
        assert_eq!(
            (Some(last.mode), Some(&last.model)),
            (card.attempt_mode, card.model.as_ref())
        );
        // A premise report is the review of that last attempt (§25.5 U54).
        if let Some(r) = &d.premise_report {
            assert_eq!(
                (r.card_id.as_str(), r.attempt_id.as_str()),
                (card.card_id.as_str(), last.attempt_id.as_str()),
                "the report of the attempt the card was held on"
            );
        }
        // The strikes are the attempts that count as failures (§5, §10).
        let counted = d
            .attempts
            .iter()
            .filter(|a| matches!(a.outcome, Outcome::TaskFail | Outcome::VerifierFail))
            .count();
        assert_eq!(
            d.strikes, counted as i64,
            "strikes are the counted failures"
        );
        // U26: the recommendation is a route of a vendor this card has not tried.
        let tried: std::collections::BTreeSet<&str> =
            d.attempts.iter().map(|a| a.model.vendor.as_str()).collect();
        match &d.recommended_route {
            Some(r) => {
                assert!(!tried.contains(r.vendor.as_str()), "{r:?}");
                assert!(d.routes.contains(r) && d.recommended_reason.is_some());
            }
            None => {
                assert!(
                    d.routes.iter().all(|r| tried.contains(r.vendor.as_str())),
                    "a vendor not tried yet is recommended"
                );
                assert!(d.recommended_reason.is_none());
            }
        }
        three_tab_menu(d);
    }

    /// §25.5 three-tab table and §27.5: the digit of each choice, what it sends and which confirm it
    /// asks; with a premise report, Enter takes the replan.
    #[track_caller]
    fn three_tab_menu(d: &FailureDiagnosis) {
        use ActionKind as A;
        let menu: Vec<(&str, ActionKind, bool, bool)> = d
            .actions
            .iter()
            .map(|a| {
                let op = a.action.expect("every menu key acts");
                (a.key.as_str(), op, a.human_only, a.needs_confirm)
            })
            .collect();
        let mut want = Vec::new();
        if d.premise_report.is_some() {
            want.push(("enter", A::HoldAcceptReplan, true, true));
        }
        want.extend([
            ("1", A::HoldRetryHint, true, true),
            ("2", A::HoldRetryRoute, true, true),
            ("3", A::HoldEditCard, true, true),
            ("3", A::HoldSkipCard, false, true),
            ("4", A::HoldOpenWorkspace, false, false),
            ("4", A::HoldWorkspaceDone, true, true),
            ("5", A::HoldAskAi, false, false),
        ]);
        assert_eq!(menu, want);
        for (_, op, human_only, _) in &menu {
            assert_eq!(*human_only, op.always_human_only(), "{op:?}");
        }
        // 2 offers the routes of the diagnosis, no other.
        let route = d
            .actions
            .iter()
            .find(|a| a.action == Some(A::HoldRetryRoute))
            .unwrap();
        let offered: Vec<&str> = route.params[0]
            .choices
            .iter()
            .map(|c| c.value.as_str())
            .collect();
        let routes: Vec<&str> = d.routes.iter().map(|r| r.offering_id.as_str()).collect();
        assert_eq!(
            (route.params[0].name.as_str(), offered),
            ("offering_id", routes)
        );
    }

    #[test]
    fn hold_three_strikes_asks_the_ai_read_only_and_unholds_only_through_the_human_only_confirm() {
        let mut mock = MockEngine::load("hold_three_strikes").unwrap();
        mock.play_to_end().unwrap();
        let st = mock.state().clone();
        board_agrees(&st);
        let card = card_of(&st, "C00014");
        let hold = card.hold.as_ref().expect("held");
        assert_eq!(
            (card.state, hold.hold_kind, hold.strikes),
            (CardState::Held, HoldKind::Strikes, 3)
        );
        let item = &st.todo.decide_now[0];
        assert_eq!(
            (item.kind, item.level, item.target.clone()),
            (TodoKind::Unhold, Level::High, card_ref("C00014"))
        );
        assert!(item.premise_report.is_none());
        // Enter opens the three-tab diagnosis (§26.4).
        assert_eq!(keys_of(item), [("enter", None, Some("diagnosis"))]);
        let diag = diagnosis(&mut mock, "C00014");
        diagnosis_of_held(&diag, card);
        // Three different gates: the v4 ladder ran, not a premise review (§25.5 U54 rule 1).
        let gates: Vec<(Option<&str>, Option<VerdictValue>)> = diag
            .attempts
            .iter()
            .map(|a| (a.check_stage.as_deref(), a.verdict))
            .collect();
        assert_eq!(
            gates,
            [
                (Some("acceptance"), None),
                (None, Some(VerdictValue::Fail)),
                (Some("full_test"), None)
            ]
        );
        assert!(diag.attempts.iter().all(|a| a.mode == AttemptMode::Normal));
        assert!(diag.premise_report.is_none() && diag.same_gate.is_none());
        let recommended = diag.recommended_route.clone().expect("a vendor not tried");
        assert_eq!(mock.state(), &st, "the diagnosis is read-only");
        let card_id = || "C00014".to_owned();

        // 5 ask the AI (U27): accepted, and the row says that the question waits.
        let r = act_item(
            &mut mock,
            "ask",
            item,
            ActionParams::HoldAskAi { card_id: card_id() },
        );
        assert_eq!((r.status, r.result), (ActionStatus::Accepted, None));
        let mut told = st.clone();
        let row = told.cards.iter_mut().find(|c| c.card_id == "C00014");
        row.expect("the card").cause_ask = Some(CauseAskState::Asked);
        told.seq = mock.state().seq;
        assert_eq!(mock.state(), &told, "asking the AI changes nothing else");
        let st = told;

        // 2 the recommended model and 1 a hint both lift a three-strike hold: human-only (§31 I2).
        let route = challenge_of(act_item(
            &mut mock,
            "route",
            item,
            ActionParams::HoldRetryRoute {
                card_id: card_id(),
                offering_id: recommended.offering_id.clone(),
            },
        ));
        let hint = challenge_of(act_item(
            &mut mock,
            "hint",
            item,
            ActionParams::HoldRetryHint {
                card_id: card_id(),
                hint: "AI 제안 바탕: 빈 입력부터 확인하세요".to_owned(),
            },
        ));
        for (c, op) in [
            (&route, ActionKind::HoldRetryRoute),
            (&hint, ActionKind::HoldRetryHint),
        ] {
            assert_eq!(c.op, op);
            assert!(c.human_only && op.always_human_only(), "{op:?}");
        }
        assert_eq!(mock.state(), &st, "nothing happens before confirm");

        // Esc on the route modal, Enter on the hint modal: the hold lifts.
        assert_eq!(
            confirm_with(&mut mock, "c", &hint).status,
            ActionStatus::Done
        );
        let st = mock.state();
        let card = card_of(st, "C00014");
        assert_eq!((card.state, card.hold.as_ref()), (CardState::Ready, None));
        assert!(st.todo.decide_now.is_empty());
        assert_eq!(st.counters.held, 0);
        agrees_throughout(&mock);
        all_used(&mock);
    }

    #[test]
    fn hold_blocked_adds_no_strike_and_a_hand_fix_goes_back_through_the_checks() {
        let mut mock = MockEngine::load("hold_blocked").unwrap();
        mock.play_to_end().unwrap();
        let st = mock.state().clone();
        board_agrees(&st);
        let card = card_of(&st, "C00012");
        let hold = card.hold.as_ref().expect("held");
        assert_eq!(
            (card.state, hold.hold_kind),
            (CardState::Held, HoldKind::Blocked)
        );
        // The changed tree of the blocked attempt is checked before the hold.
        let rows: Vec<CardState> = mock
            .sent()
            .iter()
            .filter_map(|e| match &e.body {
                UxEventBody::CardUpsert { card } if card.card_id == "C00012" => Some(card.state),
                _ => None,
            })
            .collect();
        assert_eq!(rows, [CardState::Checking, CardState::Held]);
        let item = &st.todo.decide_now[0];
        assert_eq!(
            (item.kind, item.target.clone()),
            (TodoKind::Unhold, card_ref("C00012"))
        );
        assert_eq!(keys_of(item), [("enter", None, Some("diagnosis"))]);
        let diag = diagnosis(&mut mock, "C00012");
        diagnosis_of_held(&diag, card);
        // A blocked attempt is not a strike (§10): it ends with its report, its checked tree is a
        // fact of the hold, and the strike count is the first attempt's alone.
        let blocked = diag.attempts.last().unwrap();
        assert_eq!(blocked.outcome, Outcome::Succeeded);
        assert!(
            blocked.check_stage.is_some(),
            "the check report rides on the hold"
        );
        assert_eq!(
            hold.strikes,
            diag.attempts.len() as i64 - 1,
            "every attempt but the blocked one counted"
        );
        let card_id = || "C00012".to_owned();

        // 3 skip the card: the normal confirm; 3 edit the card file: human-only. Esc on both.
        let skip = challenge_of(act_item(
            &mut mock,
            "skip",
            item,
            ActionParams::HoldSkipCard { card_id: card_id() },
        ));
        assert_eq!(
            (skip.op, skip.human_only),
            (ActionKind::HoldSkipCard, false)
        );
        let edit = challenge_of(act_item(
            &mut mock,
            "edit",
            item,
            ActionParams::HoldEditCard {
                card_id: card_id(),
                card_json: "{}".into(),
                base_hash: None,
            },
        ));
        assert_eq!((edit.op, edit.human_only), (ActionKind::HoldEditCard, true));

        // 4 fix it by hand: the engine makes the human folder and says where; no confirm, no change.
        let r = act_item(
            &mut mock,
            "open",
            item,
            ActionParams::HoldOpenWorkspace { card_id: card_id() },
        );
        assert_eq!(r.status, ActionStatus::Done);
        let Some(ActionResult::WorkspacePath { path, .. }) = r.result else {
            panic!("{:?}", r.result)
        };
        assert!(path.ends_with("/human/C00012"), "{path}");
        assert_eq!(mock.state(), &st);

        // Done: human-only, then the tree is a human attempt that goes through the checks.
        let done = challenge_of(act_item(
            &mut mock,
            "done",
            item,
            ActionParams::HoldWorkspaceDone {
                card_id: card_id(),
                note: None,
            },
        ));
        assert_eq!(
            (done.op, done.human_only),
            (ActionKind::HoldWorkspaceDone, true)
        );
        assert_eq!(mock.state(), &st, "nothing happens before confirm");
        assert_eq!(
            confirm_with(&mut mock, "c", &done).status,
            ActionStatus::Accepted
        );
        let card = card_of(mock.state(), "C00012");
        assert_eq!(
            (card.state, card.route.as_deref(), card.hold.as_ref()),
            (CardState::Checking, Some("human"), None)
        );
        assert!(
            diag.attempts
                .iter()
                .all(|a| card.attempt_id.as_ref() != Some(&a.attempt_id)),
            "a new attempt"
        );
        assert!(card.model.is_none(), "no model wrote this attempt");
        assert!(mock.state().todo.decide_now.is_empty());
        agrees_throughout(&mock);
        all_used(&mock);
    }

    /// Each `premise_review_started` follows the card row of the attempt it names (§27.6: the
    /// lasting content is in the row; the signal only marks the start).
    #[track_caller]
    fn review_row_first(mock: &MockEngine) {
        let sent = mock.sent();
        for (i, e) in sent.iter().enumerate() {
            if let UxEventBody::PremiseReviewStarted {
                card_id,
                attempt_id,
            } = &e.body
            {
                let row = sent[..i].iter().any(|r| {
                    matches!(&r.body, UxEventBody::CardUpsert { card }
                        if &card.card_id == card_id && card.attempt_id.as_ref() == Some(attempt_id))
                });
                assert!(
                    row,
                    "{card_id} {attempt_id}: the signal came before the row"
                );
            }
        }
    }

    #[test]
    fn s4_premise_review_runs_the_third_attempt_on_another_vendor_and_the_replan_needs_the_human() {
        let mut mock = MockEngine::load("s4_premise_review").unwrap();
        // Two connected vendors: the feed says "another vendor's model" (§25.5, §27.3 attempt_mode).
        let vendors: std::collections::BTreeSet<&str> = mock.state().orchestration.roles[0]
            .models
            .iter()
            .map(|m| m.vendor.as_str())
            .collect();
        assert_eq!(vendors.len(), 2);
        mock.advance(600.0).unwrap();
        let start = mock.scenario_start();
        let attempts: Vec<(String, AttemptMode, String)> =
            std::iter::once(card_of(&start, "C00014"))
                .chain(mock.sent().iter().filter_map(|e| match &e.body {
                    UxEventBody::CardUpsert { card } if card.card_id == "C00014" => Some(card),
                    _ => None,
                }))
                .map(|c| {
                    (
                        c.attempt_id.clone().unwrap(),
                        c.attempt_mode.unwrap(),
                        c.model.as_ref().unwrap().vendor.clone(),
                    )
                })
                .fold(Vec::new(), |mut v, a| {
                    if v.last() != Some(&a) {
                        v.push(a);
                    }
                    v
                });
        let a = |id: &str, mode, vendor: &str| (id.to_owned(), mode, vendor.to_owned());
        assert_eq!(
            attempts,
            [
                a("A00031", AttemptMode::Normal, "anthropic"),
                a("A00032", AttemptMode::Normal, "anthropic"),
                a("A00033", AttemptMode::PremiseReview, "google"),
            ],
            "the third attempt reviews the premise on the vendor the first two did not use"
        );
        review_row_first(&mock);
        let started: Vec<_> = mock
            .sent()
            .iter()
            .filter_map(|e| match &e.body {
                UxEventBody::PremiseReviewStarted {
                    card_id,
                    attempt_id,
                } => Some((card_id.as_str(), attempt_id.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(started, [("C00014", "A00033")]);
        let card = card_of(mock.state(), "C00014");
        assert_eq!(
            card.activity.as_ref().map(|l| l.verb),
            Some(ActivityVerb::PremiseReview)
        );
        let reviewer = card.model.clone();

        // premise_broken: held, and the hold item carries the report and the replan.
        mock.play_to_end().unwrap();
        let st = mock.state().clone();
        board_agrees(&st);
        let item = &st.todo.decide_now[0];
        assert_eq!(item.kind, TodoKind::Unhold);
        let report = item.premise_report.as_ref().expect("a premise report");
        assert_eq!(
            (report.card_id.as_str(), report.attempt_id.as_str()),
            ("C00014", "A00033")
        );
        assert_eq!(report.reviewer, reviewer);
        assert_eq!(report.premise.origin, TextOrigin::Worker);
        assert!(!report.weakens_acceptance);
        let replan = &report.replan.as_ref().expect("a replan").cards;
        assert_eq!(
            replan
                .iter()
                .map(|c| (c.card_id.as_deref(), c.kind))
                .collect::<Vec<_>>(),
            [(Some("C00021"), CardKind::Plan)]
        );
        assert!(
            st.cards.iter().all(|c| c.card_id != "C00021"),
            "the replan waits for the person"
        );
        assert_eq!(
            keys_of(item),
            [
                ("enter", Some(ActionKind::HoldAcceptReplan), None),
                ("d", None, Some("diagnosis")),
            ]
        );
        assert!(item.actions[0].human_only && item.actions[0].needs_confirm);

        // d: the diagnosis shows the shared gate, the attempts and the same report (§27.14).
        let diag = diagnosis(&mut mock, "C00014");
        diagnosis_of_held(&diag, card_of(&st, "C00014"));
        assert_eq!(diag.premise_report.as_ref(), Some(report));
        assert!(diag.same_gate.is_some());
        let gate = |a: &AttemptBrief| (a.check_stage.clone(), a.failed_tests.clone());
        assert_eq!(gate(&diag.attempts[0]), gate(&diag.attempts[1]));
        assert!(gate(&diag.attempts[0]).0.is_some(), "a failed gate");
        let modes: Vec<AttemptMode> = diag.attempts.iter().map(|a| a.mode).collect();
        assert_eq!(
            modes,
            [
                AttemptMode::Normal,
                AttemptMode::Normal,
                AttemptMode::PremiseReview
            ]
        );
        assert_eq!(mock.state(), &st, "the diagnosis is read-only");

        // Enter: the human-only modal, then the plan card is taken and the hold lifts.
        let c = challenge_of(act_item(
            &mut mock,
            "accept",
            item,
            ActionParams::HoldAcceptReplan {
                card_id: "C00014".into(),
            },
        ));
        assert!(c.human_only && c.op == ActionKind::HoldAcceptReplan);
        assert_eq!(mock.state(), &st, "nothing happens before confirm");
        assert_eq!(confirm_with(&mut mock, "c", &c).status, ActionStatus::Done);
        let st = mock.state();
        let plan = card_of(st, "C00021");
        assert_eq!((plan.kind, plan.state), (CardKind::Plan, CardState::Ready));
        let login = card_of(st, "C00014");
        assert_eq!(
            (login.state, login.hold.as_ref()),
            (CardState::Waiting, None),
            "the card waits for the plan card"
        );
        assert!(st.todo.decide_now.is_empty());
        agrees_throughout(&mock);
        all_used(&mock);
    }

    #[test]
    fn s4_premise_amendment_weaken_is_not_applied_in_auto_and_waits_for_the_human_only_confirm() {
        let mut mock = MockEngine::load("s4_premise_amendment_weaken").unwrap();
        mock.play_to_end().unwrap();
        let st = mock.state().clone();
        board_agrees(&st);
        assert_eq!(st.goals[0].approval_mode, ApprovalMode::Auto);
        let mut seen = vec![mock.scenario_start()];
        for e in mock.sent() {
            let next = reduce(seen.last().unwrap(), e).unwrap();
            seen.push(next);
        }
        review_row_first(&mock);
        // A replan that keeps the acceptance tests is used by itself in Auto: nobody is asked.
        assert_eq!(card_of(&st, "C00022").kind, CardKind::Plan);
        assert_eq!(card_of(&st, "C00018").state, CardState::Waiting);
        let c00018 = card_ref("C00018");
        for s in &seen {
            assert!(
                s.cards
                    .iter()
                    .all(|c| c.card_id != "C00018" || c.hold.is_none())
            );
            for i in s.todo.decide_now.iter().chain(&s.todo.fyi) {
                assert!(i.target != c00018, "{}", i.item_id);
                assert!(
                    i.premise_report
                        .as_ref()
                        .is_none_or(|r| r.card_id != "C00018"),
                    "{} asks about C00018's replan",
                    i.item_id
                );
            }
        }

        // The weakening one is still a proposal ten minutes after the hold.
        let item = &st.todo.decide_now[0];
        let report = item.premise_report.as_ref().expect("a premise report");
        assert!(report.weakens_acceptance);
        let replan = &report.replan.as_ref().expect("a replan").cards;
        assert_eq!(replan[0].card_id.as_deref(), Some("C00023"));
        assert!(mock.now() - item.created_at >= 600.0);
        assert!(
            st.cards.iter().all(|c| c.card_id != "C00023"),
            "not applied"
        );
        assert_eq!(card_of(&st, "C00014").state, CardState::Held);
        assert_eq!(
            keys_of(item),
            [
                ("enter", Some(ActionKind::HoldAcceptReplan), None),
                ("d", None, Some("diagnosis")),
            ]
        );
        assert!(item.actions[0].human_only);
        let diag = diagnosis(&mut mock, "C00014");
        diagnosis_of_held(&diag, card_of(&st, "C00014"));
        assert_eq!(diag.premise_report.as_ref(), Some(report));

        // Auto does not skip the human-only modal.
        let c = challenge_of(act_item(
            &mut mock,
            "accept",
            item,
            ActionParams::HoldAcceptReplan {
                card_id: "C00014".into(),
            },
        ));
        assert!(c.human_only);
        assert_eq!(mock.state(), &st);
        assert_eq!(confirm_with(&mut mock, "c", &c).status, ActionStatus::Done);
        let st = mock.state();
        assert_eq!(card_of(st, "C00023").kind, CardKind::Plan);
        assert!(card_of(st, "C00014").hold.is_none());
        assert!(st.todo.decide_now.is_empty());
        agrees_throughout(&mock);
        all_used(&mock);
    }

    #[test]
    fn s4_gate_weakening_names_each_check_code_with_its_file_and_line_in_the_feed_and_the_diagnosis()
     {
        let mut mock = MockEngine::load("s4_gate_weakening").unwrap();
        mock.play_to_end().unwrap();
        let st = mock.state().clone();
        board_agrees(&st);
        // Each failed check leaves its result line on the attempt it checked (§26.2): the key names
        // the check (and the weakening kind) with the line or the rule and the counts. The file is
        // worker text, so it rides in `ActivityLine.object`, never in the stage (§26.2).
        let lines: Vec<(String, MessageRef, Option<DisplayText>)> = mock
            .sent()
            .iter()
            .filter_map(|e| match &e.body {
                UxEventBody::Activity {
                    card_id,
                    attempt_id,
                    line,
                } if card_id == "C00012" => line
                    .stage
                    .clone()
                    .map(|s| (attempt_id.clone(), s, line.object.clone())),
                _ => None,
            })
            .collect();
        let fact = |m: &MessageRef, k: &str| m.args.get(k).cloned();
        let s = |v: &str| Some(Scalar::Str(v.into()));
        let n = |v: i64| Some(Scalar::Int(v));
        let file = |v: &str| Some(DisplayText::new(v, TextOrigin::Worker));
        assert_eq!(
            lines
                .iter()
                .map(|(a, m, object)| (a.as_str(), m.key, object.clone(), fact(m, "line")))
                .collect::<Vec<_>>(),
            [
                (
                    "A00051",
                    MessageKey::StageGateWeakeningSkipAdded,
                    file("tests/test_orders.py"),
                    n(42)
                ),
                (
                    "A00052",
                    MessageKey::StageRatchetRegressed,
                    file("src/api.py"),
                    None
                ),
                (
                    "A00053",
                    MessageKey::StageGateWeakeningExceptionSwallowed,
                    file("src/api.py"),
                    n(58)
                ),
            ]
        );
        // The ratchet line counts against the baseline the engine keeps for this repository (§27.8).
        let bp: Blueprint = serde_json::from_value(
            mock.query("blueprint", &serde_json::json!({"goal_id": "G1"}))
                .unwrap(),
        )
        .unwrap();
        let ratchet = bp
            .contracts
            .verification
            .ratchet
            .as_ref()
            .expect("an existing repository's ratchet");
        let base = ratchet
            .counts
            .iter()
            .find(|c| c.rule_id == "py.ruff.F401" && c.path == "src/api.py")
            .expect("the baseline of that rule and file")
            .count;
        let regressed = &lines[1].1;
        assert_eq!(
            (
                fact(regressed, "rule_id"),
                fact(regressed, "before"),
                fact(regressed, "after")
            ),
            (s("py.ruff.F401"), n(base), n(base + 1))
        );

        // Three counted failures at different gates: held after the v4 ladder.
        let card = card_of(&st, "C00012");
        let hold = card.hold.as_ref().expect("held");
        assert_eq!((hold.hold_kind, hold.strikes), (HoldKind::Strikes, 3));
        let item = &st.todo.decide_now[0];
        assert_eq!(
            (item.kind, item.target.clone()),
            (TodoKind::Unhold, card_ref("C00012"))
        );
        assert_eq!(keys_of(item), [("enter", None, Some("diagnosis"))]);
        let diag = diagnosis(&mut mock, "C00012");
        diagnosis_of_held(&diag, card);
        // Each attempt's check code (AttemptBrief.check_stage) is the code its result line's key
        // names: `stage.<code>` or `stage.<code>.<kind>`.
        let codes: Vec<(&str, Option<&str>)> = diag
            .attempts
            .iter()
            .map(|a| (a.attempt_id.as_str(), a.check_stage.as_deref()))
            .collect();
        let line_codes: Vec<(&str, Option<&str>)> = lines
            .iter()
            .map(|(a, m, _)| {
                let code = m
                    .key
                    .as_str()
                    .strip_prefix("stage.")
                    .map(|rest| rest.split_once('.').map_or(rest, |(code, _)| code));
                (a.as_str(), code)
            })
            .collect();
        assert_eq!(codes, line_codes);
        // Non-executing checks: nothing ran after them, so no failed test and no verdict.
        assert!(diag.attempts.iter().all(|a| a.outcome == Outcome::TaskFail
            && a.failed_tests.is_empty()
            && a.verdict.is_none()
            && a.mode == AttemptMode::Normal));
        assert!(diag.premise_report.is_none() && diag.same_gate.is_none());
        // The last finding's file and line: in the summary line (where the file may be named, as
        // worker text), the diff and the check log.
        let first = &diag.summary.0;
        assert_eq!(
            (
                first.key,
                first.text_args.get("path").cloned(),
                fact(first, "line")
            ),
            (
                MessageKey::DiagnosisCheckGateWeakeningExceptionSwallowed,
                file("src/api.py"),
                n(58)
            )
        );
        assert!(diag.diff.files.iter().any(|f| f.path == "src/api.py"));
        assert!(
            diag.log_tail
                .iter()
                .any(|l| l.origin == TextOrigin::Engine && l.text.contains("src/api.py:58"))
        );
        assert_eq!(mock.state(), &st, "the diagnosis is read-only");

        // 1 a hint: lifting a three-strike hold is human-only (§31 I2).
        let c = challenge_of(act_item(
            &mut mock,
            "hint",
            item,
            ActionParams::HoldRetryHint {
                card_id: "C00012".into(),
                hint: "테스트를 건너뛰거나 예외를 삼키지 말고 잘못된 page 값에 400을 돌려주세요."
                    .into(),
            },
        ));
        assert_eq!((c.op, c.human_only), (ActionKind::HoldRetryHint, true));
        assert_eq!(mock.state(), &st, "nothing happens before confirm");
        assert_eq!(confirm_with(&mut mock, "c", &c).status, ActionStatus::Done);
        let st = mock.state();
        let card = card_of(st, "C00012");
        assert_eq!((card.state, card.hold.as_ref()), (CardState::Ready, None));
        assert!(st.todo.decide_now.is_empty());
        agrees_throughout(&mock);
        all_used(&mock);
    }

    #[test]
    fn s4_proof_failed_holds_back_the_m1_preview_and_no_key_passes_over_the_proof() {
        let mut mock = MockEngine::load("s4_proof_failed").unwrap();
        assert_eq!(mock.hello().unwrap(), CONTRACT_VERSION);
        assert_eq!(mock.snapshot().unwrap().contract_version, CONTRACT_VERSION);
        mock.play_to_end().unwrap();
        assert_eq!(mock.hello().unwrap(), CONTRACT_VERSION);
        let st = mock.snapshot().unwrap();
        assert_eq!(st.contract_version, CONTRACT_VERSION);
        board_agrees(&st);
        let proof_ready = |m: &MockEngine| -> Vec<(Milestone, String)> {
            m.sent()
                .iter()
                .filter_map(|e| match &e.body {
                    UxEventBody::ProofReady {
                        milestone,
                        bundle_id,
                        card_id: None,
                        ..
                    } => Some((*milestone, bundle_id.clone())),
                    _ => None,
                })
                .collect()
        };
        let no_preview = |m: &MockEngine| {
            assert!(
                !m.sent()
                    .iter()
                    .any(|e| matches!(e.body, UxEventBody::M1PreviewReady { .. }))
            );
            let st = m.state();
            assert!(!st.goals[0].preview_ready);
            assert!(
                st.todo
                    .fyi
                    .iter()
                    .chain(&st.todo.decide_now)
                    .all(|i| i.kind != TodoKind::M1Preview)
            );
        };
        assert_eq!(proof_ready(&mock), [(Milestone::M1, "b1".to_owned())]);
        no_preview(&mock);
        let item = &st.todo.decide_now[0];
        assert_eq!(
            (item.kind, item.urgency, item.target.clone()),
            (TodoKind::ProofFailed, Urgency::DecideNow, goal_ref())
        );
        assert_eq!(
            keys_of(item),
            [
                ("enter", Some(ActionKind::ProofFixCard), None),
                ("r", Some(ActionKind::ProofRerun), None),
                ("d", None, Some("proof")),
            ],
            "fix, rerun or look: nothing passes over a failed required proof (§26.4)"
        );
        assert!(
            item.actions
                .iter()
                .all(|a| !a.human_only && !a.needs_confirm)
        );

        // d: the bundle from the canonical main; a required check failed, a required one is flaky.
        let bundle: ProofBundle = serde_json::from_value(
            mock.query(
                "proof",
                &serde_json::json!({"goal_id": "G1", "milestone": "M1"}),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            (
                bundle.bundle_id.as_str(),
                bundle.milestone,
                bundle.card_id.as_deref()
            ),
            ("b1", Milestone::M1, None)
        );
        let required: Vec<&ProofArtifact> =
            bundle.artifacts.iter().filter(|a| a.required).collect();
        let failed = required
            .iter()
            .filter(|a| a.status == "fail" && !a.flaky)
            .count();
        let flaky = required
            .iter()
            .filter(|a| a.flaky && a.status != "pass")
            .count();
        assert!(
            failed > 0 && flaky > 0,
            "a failed and a flaky required proof"
        );
        // The title counts them: a flaky required proof is not a pass (§26.4, §27.8 rule 15).
        let arg = |i: &TodoItem, k: &str| i.title.args.get(k).cloned();
        let int = |v: usize| Some(Scalar::Int(v as i64));
        assert_eq!(
            (arg(item, "failed"), arg(item, "flaky"), arg(item, "total")),
            (int(failed), int(flaky), int(required.len()))
        );
        // A later milestone's feature is skipped on M1 and not required (§25.5 M1 preview).
        assert!(
            bundle
                .artifacts
                .iter()
                .filter(|a| a.status == "skipped")
                .all(|a| !a.required)
        );

        // The row names that bundle itself, so the keys need no event order (§27.4 `proof`).
        let named = |i: &TodoItem| {
            let r = i
                .proof
                .as_ref()
                .expect("a proof_failed row with r and Enter names its bundle");
            (r.bundle_id.clone(), r.milestone)
        };
        assert_eq!(named(item), (bundle.bundle_id.clone(), bundle.milestone));

        // r: rerun after fixing the environment; no longer flaky but still failing, still no preview.
        let r = act_item(
            &mut mock,
            "r",
            item,
            ActionParams::ProofRerun {
                bundle_id: named(item).0,
            },
        );
        assert_eq!(r.status, ActionStatus::Accepted);
        assert_eq!(mock.hello().unwrap(), CONTRACT_VERSION);
        assert_eq!(mock.snapshot().unwrap().contract_version, CONTRACT_VERSION);
        let ready = proof_ready(&mock);
        let (_, again) = ready.last().unwrap();
        assert_ne!(again, "b1", "a new bundle");
        no_preview(&mock);
        let item = mock.snapshot().unwrap().todo.decide_now[0].clone();
        assert_eq!((item.kind, item.version), (TodoKind::ProofFailed, 2));
        assert_eq!(
            (arg(&item, "failed"), arg(&item, "flaky")),
            (int(1), int(0))
        );
        // A new bundle is a new version of the row, which names it.
        assert_eq!(named(&item), (again.clone(), Milestone::M1));

        // Enter: a fix card in M1 with its acceptance test card; the preview still waits.
        let r = act_item(
            &mut mock,
            "f",
            &item,
            ActionParams::ProofFixCard {
                bundle_id: named(&item).0,
            },
        );
        assert_eq!(r.status, ActionStatus::Accepted);
        let st = mock.state();
        assert!(st.todo.decide_now.is_empty());
        let row = |id: &str| {
            let c = card_of(st, id);
            (c.kind, c.milestone, c.state)
        };
        assert_eq!(
            (row("C00019"), row("C00020")),
            (
                (CardKind::Build, Some(Milestone::M1), CardState::Waiting),
                (CardKind::Test, Some(Milestone::M1), CardState::Ready)
            )
        );
        no_preview(&mock);
        agrees_throughout(&mock);
        all_used(&mock);
    }

    #[test]
    fn s4_hillclimb_decision_offers_more_or_finish_once_the_budget_is_spent_and_holds_nothing() {
        let mut mock = MockEngine::load("s4_hillclimb_decision").unwrap();
        mock.play_to_end().unwrap();
        let st = mock.state().clone();
        board_agrees(&st);
        let item = &st.todo.decide_now[0];
        assert_eq!(
            (item.kind, item.target.clone()),
            (TodoKind::HillclimbDecision, goal_ref())
        );
        // The budget is the blueprint's HillclimbStop; the best result is below its target.
        let bp: Blueprint = serde_json::from_value(
            mock.query("blueprint", &serde_json::json!({"goal_id": "G1"}))
                .unwrap(),
        )
        .unwrap();
        let stop = bp
            .contracts
            .work
            .milestones
            .iter()
            .find_map(|m| m.hillclimb.clone())
            .expect("the experiment milestone's stop rule");
        // The stop rule's metric is a metric check of the spec; M3 confirms it with the metric and
        // the submission limits (§27.7 hillclimb row).
        let metric_checks: Vec<&str> = bp
            .contracts
            .verification
            .checks
            .iter()
            .filter_map(|c| match c {
                Check::MetricCheck(m) => Some(m.check_id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(metric_checks, [stop.metric_check.as_str()]);
        let confirm = bp
            .contracts
            .work
            .milestones
            .iter()
            .find(|m| m.milestone == Milestone::M3)
            .unwrap();
        let proofs: Vec<ProofKind> = confirm
            .proofs
            .iter()
            .map(|id| {
                let mut steps = bp.contracts.verification.proofs.iter();
                steps
                    .find(|p| &p.proof_id == id)
                    .expect("a declared proof")
                    .kind
            })
            .collect();
        assert_eq!(proofs, [ProofKind::Metric, ProofKind::LimitCheck]);
        let arg = |k: &str| item.title.args.get(k).cloned();
        let m2 = &st.goals[0].milestones[1];
        assert_eq!(
            (arg("experiments"), Some(m2.total)),
            (stop.max_experiments.map(Scalar::Int), stop.max_experiments),
            "every experiment of the budget ran"
        );
        let (Some(Scalar::Float(best)), Some(Scalar::Float(target))) = (arg("best"), arg("target"))
        else {
            panic!("{:?}", item.title.args)
        };
        assert!(best < target && stop.target == Some(target));
        // Experiments without improvement are recorded, not failures: nothing is held.
        assert!(m2.merged < m2.total && m2.held == 0);
        assert_eq!(st.counters.held, 0);
        assert!(st.cards.iter().all(|c| c.hold.is_none()));
        // One Enter opens one choice: more experiments or finish with this result.
        let spec = &item.actions[0];
        assert_eq!(
            (item.actions.len(), spec.action),
            (1, Some(ActionKind::HillclimbDecide))
        );
        assert!(!spec.human_only && !spec.needs_confirm);
        let choices: Vec<&str> = spec.params[0]
            .choices
            .iter()
            .map(|c| c.value.as_str())
            .collect();
        assert_eq!(
            (spec.params[0].name.as_str(), choices),
            ("choice", vec!["more", "finish"])
        );

        // 2: finish with the current result; the M3 confirm card is ready.
        let r = act_item(
            &mut mock,
            "finish",
            item,
            ActionParams::HillclimbDecide {
                goal_id: "G1".into(),
                choice: "finish".into(),
            },
        );
        assert_eq!(r.status, ActionStatus::Accepted);
        let st = mock.state();
        assert!(st.todo.decide_now.is_empty());
        let confirm = card_of(st, "C00040");
        assert_eq!(
            (confirm.milestone, confirm.state),
            (Some(Milestone::M3), CardState::Ready)
        );
        agrees_throughout(&mock);
        all_used(&mock);
    }

    #[test]
    fn s4_one_way_review_approves_with_one_key_and_a_one_way_hold_adds_no_strike() {
        let mut mock = MockEngine::load("s4_one_way_review").unwrap();
        // The classifier tags a card before it is judged (§25.5 U57 rule 1).
        let start = mock.scenario_start();
        for id in ["C00016", "C00017"] {
            let c = card_of(&start, id);
            assert!(
                c.state == CardState::Judging && !c.one_way.is_empty(),
                "{id}"
            );
        }
        mock.play_to_end().unwrap();
        let st = mock.state().clone();
        board_agrees(&st);
        assert_eq!(st.goals[0].approval_mode, ApprovalMode::ReviewImportant);
        let items = &st.todo.decide_now;
        assert_eq!(items.len(), 2);
        for item in items {
            assert_eq!(item.kind, TodoKind::OneWayReview);
            let target = item.target.as_ref().unwrap();
            let card = card_of(&st, &target.id);
            let kinds: Vec<OneWayKind> = item.one_way.iter().map(|f| f.kind).collect();
            assert_eq!(kinds, card.one_way, "{}", target.id);
            // Three lines: what (kind, paths), why it is hard to undo, how to undo.
            for f in &item.one_way {
                assert!(!f.paths.is_empty());
                assert_eq!(
                    (f.why.key.as_str(), f.undo.key.as_str()),
                    (
                        format!("one_way.{}.why", f.kind.as_str()).as_str(),
                        format!("one_way.{}.undo", f.kind.as_str()).as_str()
                    )
                );
            }
            assert_eq!(
                keys_of(item),
                [
                    ("enter", Some(ActionKind::OneWayApprove), None),
                    ("x", Some(ActionKind::OneWayHold), None),
                    ("d", None, Some("diff")),
                ]
            );
            assert!(
                item.actions
                    .iter()
                    .all(|a| !a.human_only && !a.needs_confirm),
                "one key, no modal (§27.4)"
            );
        }
        let (mig, api) = (&items[0], &items[1]);
        assert_eq!(
            mig.one_way[0].judge_note.as_ref().map(|t| t.origin),
            Some(TextOrigin::Model)
        );
        // d: the diff holds the files the flag names.
        let diff: DiffView = serde_json::from_value(
            mock.query("diff", &serde_json::json!({"card_id": "C00016"}))
                .unwrap(),
        )
        .unwrap();
        for path in &mig.one_way[0].paths {
            assert!(diff.files.iter().any(|f| &f.path == path), "{path}");
        }

        // Enter: into the merge queue at once.
        let r = act_item(
            &mut mock,
            "ok",
            mig,
            ActionParams::OneWayApprove {
                card_id: "C00016".into(),
            },
        );
        assert_eq!(r.status, ActionStatus::Done);
        assert_eq!(card_of(mock.state(), "C00016").state, CardState::Queued);
        board_agrees(mock.state());

        // x: held as one_way, which is not a failure.
        let r = act_item(
            &mut mock,
            "x",
            api,
            ActionParams::OneWayHold {
                card_id: "C00017".into(),
            },
        );
        assert_eq!(r.status, ActionStatus::Done);
        let held = mock.state().clone();
        board_agrees(&held);
        let card = card_of(&held, "C00017");
        let hold = card.hold.as_ref().expect("held");
        assert_eq!((hold.hold_kind, hold.strikes), (HoldKind::OneWay, 0));
        let unhold = &held.todo.decide_now[0];
        assert_eq!(unhold.kind, TodoKind::Unhold);
        // The person who takes it out of the hold sees what they decided about.
        assert_eq!(unhold.one_way, api.one_way);
        assert_eq!(unhold.one_way[0].paths_left_out, Some(3));
        assert_eq!(
            keys_of(unhold),
            [
                ("enter", Some(ActionKind::OneWayApprove), None),
                ("d", None, Some("diagnosis")),
            ]
        );
        assert!(unhold.actions[0].needs_confirm && !unhold.actions[0].human_only);

        // d: the answers of any hold, for a change the person does not want as it is.
        let d: FailureDiagnosis = serde_json::from_value(
            mock.query("diagnosis", &serde_json::json!({"card_id": "C00017"}))
                .unwrap(),
        )
        .unwrap();
        assert_eq!((d.hold_kind, d.strikes), (hold.hold_kind, hold.strikes));
        let answers: Vec<_> = d.actions.iter().filter_map(|a| a.action).collect();
        assert!(answers.contains(&ActionKind::HoldSkipCard));
        assert!(answers.contains(&ActionKind::HoldRetryHint));

        // Releasing it asks the normal confirm, not the human-only one.
        let c = challenge_of(act_item(
            &mut mock,
            "release",
            unhold,
            ActionParams::OneWayApprove {
                card_id: "C00017".into(),
            },
        ));
        assert_eq!((c.op, c.human_only), (ActionKind::OneWayApprove, false));
        assert_eq!(mock.state(), &held);
        assert_eq!(confirm_with(&mut mock, "c", &c).status, ActionStatus::Done);
        let st = mock.state();
        let card = card_of(st, "C00017");
        assert_eq!((card.state, card.hold.as_ref()), (CardState::Queued, None));
        assert!(st.todo.decide_now.is_empty());
        assert_eq!(st.counters.held, 0);
        agrees_throughout(&mock);
        all_used(&mock);
    }
}

/// Every message the scenarios send follows its key (DESIGN.md §27.12): exactly the key's
/// argument names, text arguments as `DisplayText` of the origin their name stands for, a key of
/// the family its field takes, and the confirm-modal title its operation calls for.
mod message_refs {
    use super::*;
    use orch_mock::{Scenario, scenario_dir};
    use serde_json::Value;
    use std::collections::{BTreeMap, BTreeSet};

    /// A message field of the contract: the tail of its JSON path in a scenario (`#` is any array
    /// index), whether it is a `PlainMessageRef`, and the keys it takes (`*` is any run of
    /// characters). The first row whose tail fits wins. `Notification.title` is the notifier's
    /// and never in a scenario.
    struct Field {
        tail: &'static [&'static str],
        name: &'static str,
        plain: bool,
        keys: &'static [&'static str],
    }

    const fn field(
        tail: &'static [&'static str],
        name: &'static str,
        keys: &'static [&'static str],
    ) -> Field {
        Field {
            tail,
            name,
            plain: false,
            keys,
        }
    }

    const fn plain(
        tail: &'static [&'static str],
        name: &'static str,
        keys: &'static [&'static str],
    ) -> Field {
        Field {
            tail,
            name,
            plain: true,
            keys,
        }
    }

    /// `ActivityLine.stage`: engine values only, never worker text (§26.2).
    const STAGE: &[&str] = &[
        "stage.*",
        "proof.progress",
        "proof.progress_shots",
        "proof.failed_required",
        "proof.flaky",
        "proof.optional_failed",
        "premise.reviewing.*",
        "premise.broken.*",
        "arena.judging",
        "arena.adopted",
        "arena.both_failed",
        "arena.split",
        "arena.skipped.*",
        "one_way.waiting",
        // Why the model a person picked for the card cannot take it (§25.4).
        "route.skip.*",
        "route.off.model_gone",
    ];

    /// `FailureDiagnosis.summary`: last check, last verdict or premise report, diff size (§25.5).
    /// A hard-to-undo change that was put aside passed them: a person holds its merge.
    const SUMMARY: &[&str] = &[
        "one_way.held",
        "diagnosis.test_failed.*",
        "diagnosis.check.*",
        "diagnosis.blocked.*",
        "diagnosis.verdict.*",
        "diagnosis.diff_*",
        "diagnosis.human_undo",
        "diagnosis.revert.*",
        "premise.report",
        "premise.report_weakens",
    ];

    const BANNER: &[&str] = &[
        "brief.banner.*",
        "brief.landing.*",
        "checks.*",
        "phase0.no_questions",
        "receipt.*",
        "undo.landing_behind",
    ];

    const FIELDS: &[Field] = &[
        plain(
            &["actions", "#", "label"],
            "ActionSpec.label",
            &["action.*.label", "view.*", "copy.*"],
        ),
        plain(
            &["choices", "#", "label"],
            "ChoiceOption.label",
            &["value.*", "arena.option", "diagnosis.route_option"],
        ),
        field(
            &["options", "#", "label"],
            "SettingOption.label",
            &["value.*"],
        ),
        field(
            &["challenge", "op_label"],
            "ConfirmChallenge.op_label",
            &[
                "action.*.label",
                "confirm.*",
                "onboard.promote_step.*",
                "setting.*",
            ],
        ),
        field(&["receipt", "message"], "Receipt.message", &["receipt.*"]),
        field(
            &["event", "message"],
            "UxEventBody::Receipt.message",
            &["receipt.*"],
        ),
        field(
            &["events", "#", "message"],
            "UxEventBody::Receipt.message",
            &["receipt.*"],
        ),
        field(&["banner", "message"], "Banner.message", BANNER),
        field(&["banners", "#", "message"], "Banner.message", BANNER),
        field(
            &["error", "message"],
            "ActionError.message",
            &[
                "error.*",
                "hold.workspace.no_changes",
                "hold.workspace.broken_rule",
                "prepare.detail.check_failed",
                "prepare.detail.git_error",
                "undo.refused.*",
                // Why a model cannot be chosen (§27.5).
                "disabled.*",
                "route.skip.*",
            ],
        ),
        field(
            &["result", "hint"],
            "ActionResult::SuspendCommand.hint",
            &["onboard.suspend.*"],
        ),
        field(
            &["event", "detail"],
            "UxEventBody::PrepareProgress.detail",
            &["prepare.detail.*"],
        ),
        field(
            &["events", "#", "detail"],
            "UxEventBody::PrepareProgress.detail",
            &["prepare.detail.*"],
        ),
        field(
            &["failed_detail"],
            "PrepareProgress.failed_detail",
            &["prepare.detail.*"],
        ),
        field(
            &["skipped_detail"],
            "PrepareProgress.skipped_detail",
            &["prepare.detail.*"],
        ),
        field(
            &["playbook_reason"],
            "Blueprint.playbook_reason",
            &["playbook.signal.*"],
        ),
        field(
            &["playbook_guess", "reason"],
            "PlaybookGuess.reason",
            &["playbook.signal.*"],
        ),
        field(
            &["violations", "#", "message"],
            "Violation.message",
            &["violation.*"],
        ),
        field(
            &["one_way", "#", "why"],
            "OneWayFlag.why",
            &["one_way.*.why"],
        ),
        field(
            &["one_way", "#", "undo"],
            "OneWayFlag.undo",
            &["one_way.*.undo"],
        ),
        field(
            &["goal", "stage"],
            "GoalRow.stage",
            &["stage.milestone_proof", "stage.milestone_proof_done"],
        ),
        field(&["stage"], "ActivityLine.stage", STAGE),
        field(
            &["size_raised", "reasons", "#"],
            "SizeRaise.reasons",
            &["size.*"],
        ),
        field(
            &["repo_changes", "#"],
            "TodoItem.repo_changes",
            &["repo_change.*"],
        ),
        field(
            &["blocked_reason"],
            "PlaceRow.blocked_reason",
            &["place.blocked.*"],
        ),
        field(
            &["skipped", "#", "reason"],
            "RouteSkip.reason",
            &["route.skip.*"],
        ),
        field(
            &["route_off", "reason"],
            "TodoItem.route_off",
            &["route.off.*", "route.skip.login_needed"],
        ),
        field(
            &["system", "by_hand"],
            "SystemPackage.by_hand",
            &["package.by_hand.*"],
        ),
        field(
            &["system", "failed"],
            "SystemPackage.failed",
            &["package.failed.*"],
        ),
        field(&["notes", "#"], "PlanCard.notes", &["plan.note.*"]),
        field(
            &["overrun_reason"],
            "EtaEstimate.overrun_reason",
            &["eta.overrun.*"],
        ),
        field(
            &["host_only_hint"],
            "PersonalSkill.host_only_hint",
            &["skill.host_only.*"],
        ),
        field(
            &["autocomplete", "#", "label"],
            "AutocompleteCandidate.label",
            &["autocomplete.*"],
        ),
        field(
            &["select_bypass"],
            "TerminalInfo.select_bypass",
            &["onboard.select_bypass.*"],
        ),
        field(
            &["blockers", "#", "message"],
            "Blocker.message",
            &["onboard.check.*"],
        ),
        field(&["blockers", "#", "fix"], "Blocker.fix", &["onboard.fix.*"]),
        field(
            &["findings", "#", "message"],
            "DoctorFinding.message",
            &["onboard.check.*"],
        ),
        field(
            &["findings", "#", "fix"],
            "DoctorFinding.fix",
            &["onboard.fix.*"],
        ),
        field(
            &["warnings", "#"],
            "OnboardProposal.warnings",
            &["onboard.warn.*"],
        ),
        field(
            &["disabled_reason"],
            "SettingRow.disabled_reason",
            &["disabled.*"],
        ),
        field(
            &["promote", "#", "detail"],
            "PromoteStepState.detail",
            &["onboard.promote.*"],
        ),
        field(
            &["steps", "#", "detail"],
            "PromoteStepState.detail",
            &["onboard.promote.*"],
        ),
        field(
            &["artifacts", "#", "title"],
            "ProofArtifact.title",
            &["proof.title.*"],
        ),
        field(
            &["artifacts", "#", "how"],
            "ProofArtifact.how",
            &["proof.how.*"],
        ),
        field(&["summary", "#"], "FailureDiagnosis.summary", SUMMARY),
        field(&["summary"], "LessonCandidate.summary", &["lesson.*"]),
        field(
            &["stubs_assumptions", "#"],
            "TrustedBase.stubs_assumptions",
            &["brief.stub.*", "brief.assume.*"],
        ),
        field(
            &["items", "#", "message"],
            "BriefItem.message",
            &["brief.item.*"],
        ),
        field(
            &["routes", "#", "label"],
            "RouteOption.label",
            &["diagnosis.route_option"],
        ),
        field(
            &["recommended_route", "label"],
            "RouteOption.label",
            &["diagnosis.route_option"],
        ),
        field(
            &["same_gate"],
            "FailureDiagnosis.same_gate",
            &["diagnosis.same_gate.*"],
        ),
        field(
            &["recommended_reason"],
            "FailureDiagnosis.recommended_reason",
            &["diagnosis.recommend.*"],
        ),
        field(&["title"], "TodoItem.title", &["todo.*.title"]),
    ];

    /// `*` is any run of characters, at most once in a pattern.
    fn key_fits(pattern: &str, key: &str) -> bool {
        match pattern.split_once('*') {
            Some((pre, post)) => {
                key.len() >= pre.len() + post.len() && key.starts_with(pre) && key.ends_with(post)
            }
            None => key == pattern,
        }
    }

    fn tail_fits(path: &[String], tail: &[&str]) -> bool {
        path.len() >= tail.len()
            && path[path.len() - tail.len()..]
                .iter()
                .zip(tail)
                .all(|(seg, want)| {
                    seg == want || (*want == "#" && seg.bytes().all(|b| b.is_ascii_digit()))
                })
    }

    fn field_of(path: &[String]) -> Option<&'static Field> {
        FIELDS.iter().find(|f| tail_fits(path, f.tail))
    }

    /// Every scenario file, parsed.
    fn files() -> Vec<(String, Value)> {
        scenario_names()
            .unwrap()
            .into_iter()
            .map(|name| {
                let file = format!("{name}.json");
                let text = std::fs::read_to_string(scenario_dir().join(&file)).unwrap();
                (file, serde_json::from_str(&text).unwrap())
            })
            .collect()
    }

    /// Every value of the files with its file name and its path.
    fn every_value(files: &[(String, Value)]) -> Vec<(&str, Vec<String>, &Value)> {
        fn walk<'a>(
            file: &'a str,
            v: &'a Value,
            path: &mut Vec<String>,
            out: &mut Vec<(&'a str, Vec<String>, &'a Value)>,
        ) {
            out.push((file, path.clone(), v));
            let children: Vec<(String, &Value)> = match v {
                Value::Object(m) => m.iter().map(|(k, x)| (k.clone(), x)).collect(),
                Value::Array(a) => a
                    .iter()
                    .enumerate()
                    .map(|(i, x)| (i.to_string(), x))
                    .collect(),
                _ => Vec::new(),
            };
            for (seg, x) in children {
                path.push(seg);
                walk(file, x, path, out);
                path.pop();
            }
        }
        let mut out = Vec::new();
        for (file, v) in files {
            walk(file, v, &mut Vec::new(), &mut out);
        }
        out
    }

    fn at(file: &str, path: &[String]) -> String {
        format!("{file} /{}", path.join("/"))
    }

    /// A message in a scenario: an object of only `key`, `args` and `text_args`, or the bare key
    /// of `TerminalInfo.select_bypass`.
    struct Msg {
        at: String,
        field: Option<&'static Field>,
        key: MessageKey,
        args: BTreeMap<String, Scalar>,
        text_args: BTreeMap<String, DisplayText>,
    }

    fn is_message(path: &[String], v: &Value) -> bool {
        match v {
            Value::Object(m) => {
                m.get("key").is_some_and(Value::is_string)
                    && m.keys()
                        .all(|k| matches!(k.as_str(), "key" | "args" | "text_args"))
            }
            Value::String(_) => path.last().is_some_and(|s| s == "select_bypass"),
            _ => false,
        }
    }

    /// Every message of every scenario, decoded as its field's type; what does not decode is a
    /// problem.
    fn messages(problems: &mut Vec<String>) -> Vec<Msg> {
        let mut out = Vec::new();
        let files = files();
        for (file, path, v) in every_value(&files) {
            if !is_message(&path, v) {
                continue;
            }
            let at = at(file, &path);
            let field = field_of(&path);
            let v = v.clone();
            let decoded = if v.is_string() {
                serde_json::from_value::<MessageKey>(v)
                    .map(|key| (key, BTreeMap::new(), BTreeMap::new()))
            } else if field.is_some_and(|f| f.plain) {
                serde_json::from_value::<PlainMessageRef>(v)
                    .map(|m| (m.key, m.args, BTreeMap::new()))
            } else {
                serde_json::from_value::<MessageRef>(v).map(|m| (m.key, m.args, m.text_args))
            };
            match decoded {
                Ok((key, args, text_args)) => out.push(Msg {
                    at,
                    field,
                    key,
                    args,
                    text_args,
                }),
                Err(e) => problems.push(format!("{at}: {e}")),
            }
        }
        out
    }

    #[track_caller]
    fn assert_none(problems: &[String]) {
        assert!(
            problems.is_empty(),
            "{} problems:\n{}",
            problems.len(),
            problems.join("\n")
        );
    }

    /// The origin a text argument's name stands for (§27.12): what a person, a model or a
    /// worker wrote.
    fn text_origin(key: MessageKey, name: &str) -> Option<TextOrigin> {
        Some(match name {
            // A path rule names a file of the person's own repository.
            "path" if key == MessageKey::PrepareDetailPathRule => TextOrigin::Human,
            // The planner's instructions name the file.
            "path" if key.as_str().starts_with("plan.note.") => TextOrigin::Model,
            // The person wrote the control file.
            "file" if key == MessageKey::ViolationControlFile => TextOrigin::Human,
            // The person's default branch is a name in the person's own repository, and `paths`
            // are the files the person changed by hand.
            "branch" | "paths" | "words" => TextOrigin::Human,
            "edges" | "lineage" | "route" | "selector" | "states_path" | "step" | "stub" => {
                TextOrigin::Model
            }
            "failed_test" | "field_from" | "field_to" | "file" | "package" | "path" => {
                TextOrigin::Worker
            }
            _ => return None,
        })
    }

    /// A number the engine formats in the key's unit: digits, at most `decimals` decimals, and
    /// no all-zero fraction ("7", "5.1", never "7.0").
    fn numeric_string(v: &str, decimals: usize) -> bool {
        let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        let (whole, frac) = match v.split_once('.') {
            Some((w, f)) => (w, Some(f)),
            None => (v, None),
        };
        digits(whole)
            && (whole == "0" || !whole.starts_with('0'))
            && frac
                .is_none_or(|f| digits(f) && f.len() <= decimals && !f.bytes().all(|b| b == b'0'))
    }

    /// Args whose value has a fixed form (§27.12): time and size numbers as numeric strings, the
    /// local reset time as HH:MM, and engine id lists joined with ", ".
    fn arg_form_fits(name: &str, v: &Scalar) -> bool {
        match (name, v) {
            (
                "runtime_min" | "runtime_limit_h" | "memory_gb" | "memory_limit_gb",
                Scalar::Str(s),
            ) => numeric_string(s, 1),
            ("usd", Scalar::Str(s)) => numeric_string(s, 2),
            ("resets_local", Scalar::Str(s)) => s.split_once(':').is_some_and(|(h, m)| {
                let two = |x: &str, below: u8| {
                    x.len() == 2
                        && x.bytes().all(|b| b.is_ascii_digit())
                        && x.parse::<u8>().is_ok_and(|n| n < below)
                };
                two(h, 24) && two(m, 60)
            }),
            ("card_ids" | "kept_ids", Scalar::Str(s)) => s
                .split(", ")
                .all(|id| ids::parse_id(id, Some(ids::Kind::Card)).is_ok()),
            (
                "runtime_min" | "runtime_limit_h" | "memory_gb" | "memory_limit_gb" | "usd"
                | "resets_local" | "card_ids" | "kept_ids",
                _,
            ) => false,
            _ => true,
        }
    }

    fn scalar_kind(v: &Scalar) -> &'static str {
        match v {
            Scalar::Str(_) => "str",
            Scalar::Int(_) => "int",
            Scalar::Float(_) => "float",
            Scalar::Bool(_) => "bool",
            Scalar::Null => "null",
        }
    }

    #[test]
    fn every_message_sends_exactly_its_keys_argument_names_and_text_of_the_right_origin() {
        let mut problems = Vec::new();
        let msgs = messages(&mut problems);
        assert!(msgs.len() > 1000, "only {} messages found", msgs.len());
        let mut kinds: BTreeMap<String, BTreeSet<&str>> = BTreeMap::new();
        for m in &msgs {
            let (at, key) = (&m.at, m.key.as_str());
            let args: Vec<&str> = m.args.keys().map(String::as_str).collect();
            if args != m.key.args() {
                problems.push(format!(
                    "{at}: {key} args {args:?}, want {:?}",
                    m.key.args()
                ));
            }
            let text: Vec<&str> = m.text_args.keys().map(String::as_str).collect();
            if text != m.key.text_args() {
                problems.push(format!(
                    "{at}: {key} text_args {text:?}, want {:?}",
                    m.key.text_args()
                ));
            }
            for (name, t) in &m.text_args {
                let want = text_origin(m.key, name);
                if want != Some(t.origin) || t.tainted != t.origin.always_tainted() {
                    problems.push(format!(
                        "{at}: {key} text arg {name} is {:?} tainted={}, want {want:?}",
                        t.origin, t.tainted
                    ));
                }
            }
            for (name, v) in &m.args {
                if !arg_form_fits(name, v) {
                    problems.push(format!("{at}: {key} arg {name} = {v:?}"));
                }
                kinds
                    .entry(name.clone())
                    .or_default()
                    .insert(scalar_kind(v));
            }
        }
        // One meaning per arg name across all keys: one kind and never null (a package without
        // a version spec is the bare name in its `package` text).
        for (name, k) in &kinds {
            if k.len() != 1 || k.contains("null") {
                problems.push(format!("arg {name} has kinds {k:?}"));
            }
        }
        assert_none(&problems);
    }

    #[test]
    fn failed_tests_are_worker_text_in_every_scenario() {
        // §27.10 `AttemptBrief.failed_tests`: a test node id names a file and a test of the
        // worker's code, like the diagnosis lines' `failed_test` text arg.
        // The list is bounded in number and length, and a count of the rest stands only beside
        // a full list.
        let mut problems = Vec::new();
        let mut seen = 0;
        let files = files();
        for (file, path, v) in every_value(&files) {
            if let Some(names) = v.get("failed_tests").and_then(Value::as_array) {
                let full = names.len() == AttemptBrief::FAILED_TESTS_MAX;
                let left_out = v.get("failed_tests_left_out").map(|n| n.as_i64());
                if names.len() > AttemptBrief::FAILED_TESTS_MAX
                    || left_out.is_some_and(|n| !full || n.is_none_or(|n| n < 1))
                {
                    problems.push(format!(
                        "{}: {} names and {left_out:?} left out",
                        at(file, &path),
                        names.len()
                    ));
                }
            }
            if !tail_fits(&path, &["failed_tests", "#"]) {
                continue;
            }
            seen += 1;
            match serde_json::from_value::<DisplayText>(v.clone()) {
                Ok(t) if t.text.chars().count() > AttemptBrief::FAILED_TEST_MAX_CHARS => {
                    problems.push(format!("{}: a name too long", at(file, &path)));
                }
                Ok(t) if t.origin == TextOrigin::Worker && t.tainted => {}
                Ok(t) => problems.push(format!(
                    "{}: {:?} tainted={}, want worker text",
                    at(file, &path),
                    t.origin,
                    t.tainted
                )),
                Err(e) => problems.push(format!("{}: {e}", at(file, &path))),
            }
        }
        assert!(seen > 0, "no failed test in any scenario");
        assert_none(&problems);
    }

    #[test]
    fn a_proof_step_left_for_a_later_milestone_says_so_in_its_how_line() {
        // §27.10 `ProofArtifact.how` says how the proof was made. A step the plan builds in a
        // later milestone was skipped, not run: its how-line names that milestone, the same one
        // as its title, and only such a step has that how-line.
        let mut problems = Vec::new();
        let mut seen = 0;
        let files = files();
        for (file, path, v) in every_value(&files) {
            let (Some(title), Some(how)) = (v.get("title"), v.get("how")) else {
                continue;
            };
            let key = |m: &Value| m.get("key").and_then(Value::as_str).map(str::to_owned);
            let later_title = key(title).as_deref() == Some("proof.title.later_milestone");
            let later_how = key(how).as_deref() == Some("proof.how.later_milestone");
            if later_title {
                seen += 1;
            }
            if later_title != later_how {
                problems.push(format!(
                    "{}: title {:?} with how {:?}",
                    at(file, &path),
                    key(title),
                    key(how)
                ));
            } else if later_title {
                let milestone = |m: &Value| m.pointer("/args/milestone").cloned();
                if v.get("status").and_then(Value::as_str) != Some("skipped")
                    || milestone(title) != milestone(how)
                {
                    problems.push(format!(
                        "{}: a later-milestone step is skipped and its how-line names the \
                         milestone of its title",
                        at(file, &path)
                    ));
                }
            }
        }
        assert!(
            seen > 0,
            "no step left for a later milestone in any scenario"
        );
        assert_none(&problems);
    }

    #[test]
    fn every_message_field_takes_its_key_family_and_labels_name_what_they_open() {
        // Every pattern of the table names real keys, so a typo cannot let a field take nothing.
        for f in FIELDS {
            for p in f.keys {
                assert!(
                    MessageKey::ALL.iter().any(|k| key_fits(p, k.as_str())),
                    "{}: {p} fits no key",
                    f.name
                );
            }
        }
        let mut problems = Vec::new();
        for m in messages(&mut problems) {
            match m.field {
                None => problems.push(format!("{}: no message field ends this path", m.at)),
                Some(f) if !f.keys.iter().any(|p| key_fits(p, m.key.as_str())) => {
                    problems.push(format!(
                        "{}: {} takes {:?}, not {}",
                        m.at,
                        f.name,
                        f.keys,
                        m.key.as_str()
                    ))
                }
                Some(_) => {}
            }
        }
        let (mut specs, mut items, mut blockers) = (0, 0, 0);
        let files = files();
        for (file, path, v) in every_value(&files) {
            let Value::Object(o) = v else { continue };
            let at = at(file, &path);
            let key_of = |m: &str| o[m]["key"].as_str().unwrap_or_default().to_owned();
            // An ActionSpec's label names what it does: its action, the query it opens or the
            // command it copies (§27.4).
            if ["label", "human_only", "needs_confirm", "destructive"]
                .iter()
                .all(|k| o.contains_key(*k))
            {
                specs += 1;
                let spec: ActionSpec = match serde_json::from_value(v.clone()) {
                    Ok(s) => s,
                    Err(e) => {
                        problems.push(format!("{at}: {e}"));
                        continue;
                    }
                };
                let label = spec.label.key.as_str();
                let fits = match (spec.action, spec.query.as_deref(), &spec.copy) {
                    (Some(kind), None, None) => label == format!("action.{}.label", kind.as_str()),
                    (None, Some(q), None) => QUERIES.contains(&q) && label == format!("view.{q}"),
                    (None, None, Some(_)) => label.starts_with("copy."),
                    _ => false,
                };
                if !fits {
                    problems.push(format!(
                        "{at}: label {label} for {:?}",
                        (spec.action, &spec.query, &spec.copy)
                    ));
                }
            }
            // A to-do title is its kind's, or a variant of it (§26.4).
            if ["item_id", "kind", "title", "actions"]
                .iter()
                .all(|k| o.contains_key(*k))
            {
                items += 1;
                let (kind, title) = (o["kind"].as_str().unwrap_or_default(), key_of("title"));
                if !(title.starts_with(&format!("todo.{kind}.")) && title.ends_with(".title")) {
                    problems.push(format!("{at}: a {kind} item titled {title}"));
                }
            }
            // A blocker's problem and fix are named by its code (§27.10 Blocker).
            if tail_fits(&path, &["blockers", "#"]) {
                blockers += 1;
                let code = o["code"].as_str().unwrap_or_default();
                let found = (key_of("message"), key_of("fix"));
                if found
                    != (
                        format!("onboard.check.{code}"),
                        format!("onboard.fix.{code}"),
                    )
                {
                    problems.push(format!("{at}: blocker {code} says {found:?}"));
                }
            }
        }
        assert!(
            specs > 0 && items > 0 && blockers > 0,
            "{specs} {items} {blockers}"
        );
        assert_none(&problems);
    }

    #[test]
    fn every_confirm_modal_title_follows_its_operation() {
        // §27.5 ConfirmChallenge.op_label: the facts the modal must show, by operation.
        let mut problems = Vec::new();
        let mut seen = 0;
        for (name, v) in files() {
            let sc: Scenario = serde_json::from_value(v).unwrap();
            for (i, r) in sc.responses.iter().enumerate() {
                let Some(c) = &r.response.challenge else {
                    continue;
                };
                seen += 1;
                let param = |k: &str| r.when.params.as_ref().and_then(|p| p.get(k));
                let param_str = |k: &str| param(k).and_then(Value::as_str).unwrap_or_default();
                let (label, args) = (c.op_label.key.as_str(), &c.op_label.args);
                let fits = match c.op {
                    // A weakening change says what it gives up (§23.3); any other change is
                    // the row's name, and the TUI shows the old and new value.
                    ActionKind::SettingsSet if c.human_only => {
                        let to: &[&str] = match param("value") {
                            Some(Value::String(v)) => &[v.as_str()],
                            Some(Value::Bool(true)) => &["on"],
                            Some(Value::Bool(false)) => &["off"],
                            Some(Value::Number(_)) => &["lower", "raise"],
                            _ => &[],
                        };
                        let setting = param_str("key");
                        to.iter()
                            .any(|v| label == format!("confirm.setting.{setting}.{v}"))
                    }
                    ActionKind::SettingsSet | ActionKind::SettingsSetList => {
                        label == format!("setting.{}", param_str("key")) && args.is_empty()
                    }
                    // §27.10: a pin changes one entry of the one map key.
                    ActionKind::SettingsPin => label == "setting.parser.pins" && args.is_empty(),
                    ActionKind::SettingsPromote => {
                        label == format!("onboard.promote_step.{}", param_str("step"))
                    }
                    ActionKind::LandingApply => {
                        label == format!("confirm.landing.{}", param_str("target"))
                    }
                    // The one external action so far: a push that everyone can read (§25.6).
                    ActionKind::Se4Decide if c.human_only => label == "confirm.landing.draft_pr",
                    ActionKind::UndoLastMerge => label == "confirm.undo_last_merge",
                    ActionKind::UndoGoal => label == "confirm.undo_goal",
                    ActionKind::Resume
                        if r.when
                            .item_id
                            .as_deref()
                            .is_some_and(|i| i.starts_with("resume_all:")) =>
                    {
                        label == "confirm.resume_all"
                    }
                    ActionKind::Resume if c.human_only => {
                        label == "confirm.resume_repo"
                            && args.get("repo_id") == Some(&Scalar::Str(param_str("target").into()))
                    }
                    ActionKind::HoldRetryGroup => {
                        let n = param("card_ids").and_then(Value::as_array).map(Vec::len);
                        label == "confirm.unhold_group"
                            && args.get("count") == n.map(|n| Scalar::Int(n as i64)).as_ref()
                    }
                    ActionKind::GoalCancel => label == "confirm.goal_cancel",
                    ActionKind::GoalSetApprovalMode if param_str("mode") == "auto" => {
                        label == "confirm.goal_set_auto"
                    }
                    ActionKind::GoalAcceptSingleJudge => label == "confirm.single_judge",
                    // A human-only unhold names the card it lets go (§27.5).
                    op if c.human_only && op.as_str().starts_with("hold_") => {
                        label == "confirm.unhold"
                            && args.get("card_id")
                                == param("card_id")
                                    .and_then(Value::as_str)
                                    .map(|id| Scalar::Str(id.into()))
                                    .as_ref()
                    }
                    op => label == format!("action.{}.label", op.as_str()),
                };
                if !fits {
                    problems.push(format!(
                        "{name} response {i}: {:?} human_only={} titled {label} {args:?}",
                        c.op, c.human_only
                    ));
                }
            }
        }
        assert!(seen > 0);
        assert_none(&problems);
    }
}

/// The relay of DESIGN.md §33 item 8: the path screen 0 → 1 → 2 → 3 → M1 preview → feedback
/// receipt → package request → three-tab diagnosis → completion briefing → one-click landing →
/// undo → automatic-stop recovery, laid out stop by stop in that order, each stop held against the
/// phase the stop before it ended in.
///
/// Every stop hands off: in each of the eleven pairs of neighbouring stops, the later stop starts
/// in the phase the earlier one ended in. The one-click landing starts in `briefing`, where the
/// completion briefing ended: s5_landing_branch's snapshot is the state s5_web's script leaves the
/// person in (its flow test compares the two), so the person lands with no arrival played first.
/// The undo starts where the landing ended: s5_undo_goal undoes a goal landed on its branch, which
/// goes back to `running` (undo_goal sends a briefing or landed goal back to running, the owner's
/// decision on PR #63 question 1), where both recovery scenarios and s6_auto_resume_lease start.
///
/// "Phase" is DESIGN.md §25.0's: the `GoalPhase` of the goal a stop is about, the one state
/// machine a goal goes through from screen 0 to landing. The §25.0 table gives each phase its
/// screen and its v4 `goals.state`, and the phases of screens 0 to 3 are also kept in the goal's
/// phase 0 session, which must agree. Inside `running` the quality steps (card states, attempt
/// modes, a milestone's end such as the M1 preview) are not phases ("위 그림과 표는 그대로다"),
/// so the stops inside `running` hand off on `running` alone, and this test does not order the
/// four of them (M1 preview, feedback receipt, package request, diagnosis): feedback_applied,
/// package_request_review and the holds all start before m1_preview_web's preview is up. What
/// makes a scenario show its stop beyond the phases is the stop's `shows`; the rest of what it
/// shows is its flow test's. This test compares no card rows across scenarios: most scenarios are
/// their own fixture of a goal, not one timeline, and goal ids differ between stops, so only the
/// phase of the goal each scenario is about is compared, never ids.
mod hand_off {
    use super::*;

    /// This file, to find the flow tests the stops name (tests inside the other modules are private
    /// to them, so a stop cannot hold them as functions).
    const SOURCE: &str = include_str!("scenarios.rs");

    /// One scenario of a stop.
    struct Play {
        scenario: &'static str,
        /// The goal the stop is about in this scenario.
        goal: &'static str,
        /// The flow test of the scenario, in this file.
        flow: &'static str,
        /// The person's part of the stop once the script has played: what takes the goal to where
        /// the stop ends.
        act: fn(&mut MockEngine),
    }

    /// How a stop starts against the stop before it.
    enum Entry {
        /// The first stop: a new goal in `intake`, the first phase of §25.0.
        First,
        /// Its scenarios start in the phase the stop before ended in.
        Hands,
    }

    struct Stop {
        name: &'static str,
        entry: Entry,
        /// What every scenario of the stop shows of it beyond the phases, so that neither another
        /// scenario of the same phases nor a person who does nothing passes for the stop.
        shows: fn(&Seen) -> bool,
        plays: &'static [Play],
    }

    /// The path of DESIGN.md §33 item 8, in order.
    const STOPS: &[Stop] = &[
        Stop {
            name: "screen 0",
            entry: Entry::First,
            shows: its_phases,
            plays: &[Play {
                scenario: "s0_three_questions",
                goal: "G1",
                flow: "s0_three_questions_records_three_kinds_of_answer_then_makes_the_blueprint",
                act: answer_three_ways,
            }],
        },
        Stop {
            name: "screen 1",
            entry: Entry::Hands,
            shows: its_phases,
            plays: &[Play {
                scenario: "s1_web",
                goal: "G1",
                flow: "s1_web_confirms_and_moves_to_preparation",
                act: confirm_blueprint,
            }],
        },
        Stop {
            name: "screen 2",
            entry: Entry::Hands,
            shows: its_phases,
            plays: &[Play {
                scenario: "s2_progress_ok",
                goal: "G1",
                flow: "s2_progress_ok_runs_six_steps_in_order_then_plans",
                act: watch,
            }],
        },
        Stop {
            name: "screen 3",
            entry: Entry::Hands,
            shows: its_phases,
            plays: &[Play {
                scenario: "s3_launch_countdown",
                goal: "G1",
                flow: "s3_launch_countdown_starts_by_itself_after_twenty_seconds",
                act: watch,
            }],
        },
        Stop {
            name: "M1 preview",
            entry: Entry::Hands,
            shows: m1_preview_comes_up,
            plays: &[Play {
                scenario: "m1_preview_web",
                goal: "G1",
                flow: "m1_preview_web_follows_the_main_proof_and_shows_it_before_the_command_and_the_diff",
                act: watch,
            }],
        },
        Stop {
            name: "feedback receipt",
            entry: Entry::Hands,
            shows: feedback_is_applied,
            plays: &[Play {
                scenario: "feedback_applied",
                goal: "G1",
                flow: "feedback_applied_changes_only_unstarted_cards_and_the_received_receipt_turns_applied",
                act: give_feedback,
            }],
        },
        Stop {
            name: "package request",
            entry: Entry::Hands,
            shows: package_request_is_decided,
            plays: &[Play {
                scenario: "package_request_review",
                goal: "G1",
                flow: "package_request_review_waits_for_one_key_approve_or_reject_and_counts_no_strike",
                act: decide_packages,
            }],
        },
        Stop {
            name: "three-tab diagnosis (AI cause question, hint, other model, hand fix)",
            entry: Entry::Hands,
            shows: hold_is_released,
            plays: &[
                Play {
                    scenario: "hold_three_strikes",
                    goal: "G1",
                    flow: "hold_three_strikes_asks_the_ai_read_only_and_unholds_only_through_the_human_only_confirm",
                    act: ask_the_ai_then_hint,
                },
                Play {
                    scenario: "hold_blocked",
                    goal: "G1",
                    flow: "hold_blocked_adds_no_strike_and_a_hand_fix_goes_back_through_the_checks",
                    act: fix_by_hand,
                },
                Play {
                    scenario: "s4_ask_ai_explain",
                    goal: "G1",
                    flow: "s4_ask_ai_explain_answers_only_when_asked_and_the_persons_edited_hint_lifts_the_hold",
                    act: ask_the_ai_then_send_an_edited_hint,
                },
                Play {
                    scenario: "s4_recommend_unseen_vendor",
                    goal: "G1",
                    flow: "s4_recommend_unseen_vendor_recommends_the_company_the_cards_workers_never_used",
                    act: take_the_recommended_route,
                },
            ],
        },
        Stop {
            name: "completion briefing",
            entry: Entry::Hands,
            shows: briefing_is_read,
            plays: &[Play {
                scenario: "s5_web",
                goal: "G3",
                flow: "s5_web_opens_only_on_request_with_the_proof_inline_and_the_diff_one_key_away",
                act: read_briefing,
            }],
        },
        Stop {
            name: "one-click landing",
            entry: Entry::Hands,
            shows: its_phases,
            plays: &[Play {
                scenario: "s5_landing_branch",
                goal: "G3",
                flow: "s5_landing_branch_asks_one_ordinary_confirm_then_lands_on_the_orch_branch",
                act: land_on_the_branch,
            }],
        },
        Stop {
            name: "undo",
            entry: Entry::Hands,
            shows: goal_is_undone,
            plays: &[Play {
                scenario: "s5_undo_goal",
                goal: "G3",
                flow: "s5_undo_goal_reverts_every_merge_of_a_landed_goal_and_sends_it_back_to_running",
                act: undo_the_whole_goal,
            }],
        },
        Stop {
            name: "automatic-stop recovery",
            entry: Entry::Hands,
            shows: goal_is_recovered,
            plays: &[
                Play {
                    scenario: "recovery_restart",
                    goal: "G3",
                    flow: "recovery_restart_resumes_by_itself_and_leaves_a_held_card_to_the_person",
                    act: watch,
                },
                Play {
                    scenario: "recovery_lease_lost",
                    goal: "G3",
                    flow: "recovery_lease_lost_resumes_the_banner_goals_without_asking_and_keeps_a_card_stop",
                    act: resume_the_banner_goals,
                },
                Play {
                    scenario: "s6_auto_resume_lease",
                    goal: "G3",
                    flow: "s6_auto_resume_lease_resumes_both_goals_without_asking_and_briefs_the_time_away",
                    act: resume_the_banner_goals,
                },
            ],
        },
    ];

    /// Where a scenario starts, where its script leaves the person, and where the stop ends.
    #[derive(Clone, Copy, Debug, PartialEq)]
    struct Leg {
        start: GoalPhase,
        acts_in: GoalPhase,
        end: GoalPhase,
    }

    /// The phase of `goal`, which its phase 0 session agrees with: a goal on screens 0 to 3 has one
    /// in the same phase, a goal past them none (§25.0, `is_phase0`).
    #[track_caller]
    fn phase_of(st: &Snapshot, scenario: &str, goal: &str) -> GoalPhase {
        let row = st
            .goals
            .iter()
            .find(|g| g.goal_id == goal)
            .unwrap_or_else(|| panic!("{scenario}: no goal {goal} at seq {}", st.seq));
        let sessions: Vec<GoalPhase> = st
            .phase0
            .iter()
            .filter(|p| p.goal_id == goal)
            .map(|p| p.phase)
            .collect();
        let want = if is_phase0(row.phase) {
            vec![row.phase]
        } else {
            vec![]
        };
        assert_eq!(
            sessions, want,
            "{scenario}: the phase 0 session of {goal} at seq {}",
            st.seq
        );
        row.phase
    }

    /// The play's flow test is a test in this file that loads the play's scenario, and a scenario
    /// with scripted responses is one whose flow test acts them all (`ACTED`).
    #[track_caller]
    fn has_flow_test(play: &Play, mock: &MockEngine) {
        let Play { scenario, flow, .. } = play;
        let at = SOURCE
            .find(&format!("fn {flow}()"))
            .unwrap_or_else(|| panic!("{scenario}: no flow test {flow}"));
        assert!(
            SOURCE[..at].trim_end().ends_with("#[test]"),
            "{scenario}: {flow} is not a test"
        );
        let body = &SOURCE[at..];
        let body = &body[..body.find("#[test]").unwrap_or(body.len())];
        assert!(
            body.contains(&format!("MockEngine::load(\"{scenario}\")")),
            "{scenario}: {flow} plays another scenario"
        );
        if !mock.unused_responses().is_empty() {
            assert!(
                ACTED.contains(scenario),
                "{scenario}: no flow test acts its responses"
            );
        }
    }

    /// A play as its stop's `shows` sees it: the states where the scenario starts, where its script
    /// leaves the person and where the stop ends, and what the person's part made the engine send.
    struct Seen<'a> {
        goal: &'a str,
        start: Snapshot,
        acts_in: Snapshot,
        end: &'a Snapshot,
        acted: &'a [UxEvent],
    }

    /// Play the scenario through the Mock and the reducer, then the person's part of the stop.
    fn run(stop: &Stop, play: &Play) -> Leg {
        let Play { scenario, goal, .. } = play;
        let mut mock = MockEngine::load(scenario).unwrap_or_else(|e| panic!("{scenario}: {e}"));
        has_flow_test(play, &mock);
        let first = mock.scenario_start();
        let start = phase_of(&first, scenario, goal);
        mock.play_to_end()
            .unwrap_or_else(|e| panic!("{scenario}: {e}"));
        let acts_in = phase_of(mock.state(), scenario, goal);
        let (left, sent) = (mock.state().clone(), mock.sent().len());
        (play.act)(&mut mock);
        let end = phase_of(mock.state(), scenario, goal);
        let seen = Seen {
            goal,
            start: first,
            acts_in: left,
            end: mock.state(),
            acted: &mock.sent()[sent..],
        };
        assert!(
            (stop.shows)(&seen),
            "{scenario} does not show the {}",
            stop.name
        );
        let replayed = reduce_all(&mock.scenario_start(), mock.sent())
            .unwrap_or_else(|e| panic!("{scenario}: {e}"));
        assert_eq!(&replayed, mock.state(), "{scenario}");
        Leg {
            start,
            acts_in,
            end,
        }
    }

    #[test]
    fn every_stop_of_the_path_hands_off_phase_by_phase() {
        let mut before: Option<(&str, Leg)> = None;
        for stop in STOPS {
            let name = stop.name;
            // The scenarios of a stop are one stop: they start, hand over and end alike.
            let legs: Vec<(&str, Leg)> = stop
                .plays
                .iter()
                .map(|p| (p.scenario, run(stop, p)))
                .collect();
            let (first, leg) = legs[0];
            for (scenario, l) in &legs {
                assert_eq!(*l, leg, "{name}: {scenario} against {first}");
            }
            match (&stop.entry, before) {
                (Entry::First, None) => assert_eq!(leg.start, GoalPhase::Intake, "{name}"),
                (Entry::Hands, Some((prev_name, prev))) => assert_eq!(
                    leg.start, prev.end,
                    "{name} starts in {:?}, {prev_name} ended in {:?}",
                    leg.start, prev.end
                ),
                _ => panic!("{name}: only the first stop is Entry::First"),
            }
            before = Some((name, leg));
        }
    }

    /// Enter on the modal a `needs_confirm` answer opened.
    #[track_caller]
    fn enter(mock: &mut MockEngine, asked: ActionResponse) -> ActionStatus {
        assert_eq!(asked.status, ActionStatus::NeedsConfirm);
        let challenge_id = asked.challenge.expect("a challenge").challenge_id;
        act_ok(
            mock,
            "enter",
            ActionKind::Confirm,
            ActionParams::Confirm { challenge_id },
        )
    }

    /// Send one action with no item or target.
    fn ask(mock: &mut MockEngine, params: ActionParams) -> ActionResponse {
        mock.act(&request("ask", params.action(), None, params))
            .unwrap()
    }

    /// Nothing to press: the stop goes on by itself.
    fn watch(_: &mut MockEngine) {}

    /// Screens 0 to 3 and the landing are phases of their own (§25.0): the leg shows them.
    fn its_phases(_: &Seen) -> bool {
        true
    }

    /// A line of `kind` waits for the person where they act, and their part clears it.
    fn clears(seen: &Seen, kind: TodoKind) -> bool {
        let has = |st: &Snapshot| {
            st.todo
                .decide_now
                .iter()
                .chain(&st.todo.fyi)
                .any(|i| i.kind == kind)
        };
        has(&seen.acts_in) && !has(seen.end)
    }

    /// The goal's M1 preview is not up when the scenario starts and is up where the person acts.
    fn m1_preview_comes_up(seen: &Seen) -> bool {
        let up = |st: &Snapshot| {
            st.goals
                .iter()
                .any(|g| g.goal_id == seen.goal && g.preview_ready)
        };
        !up(&seen.start) && up(&seen.acts_in)
    }

    /// The person's feedback comes back as the goal's receipt, received and then applied.
    fn feedback_is_applied(seen: &Seen) -> bool {
        let states: Vec<&str> = seen
            .acted
            .iter()
            .filter_map(|e| match &e.body {
                UxEventBody::Receipt { goal_id, state, .. } if goal_id == seen.goal => {
                    Some(state.as_str())
                }
                _ => None,
            })
            .collect();
        states == ["received", "applied"]
    }

    /// A package request waits for the person, who decides it.
    fn package_request_is_decided(seen: &Seen) -> bool {
        clears(seen, TodoKind::PackageRequest)
    }

    /// A held card waits for its unhold, and the diagnosis releases it.
    fn hold_is_released(seen: &Seen) -> bool {
        clears(seen, TodoKind::Unhold)
    }

    /// The briefing waits unread, and the person opens it.
    fn briefing_is_read(seen: &Seen) -> bool {
        clears(seen, TodoKind::BriefingUnread)
    }

    /// The person's undo of the whole goal is done: its merges are reverted, and every card of the
    /// goal, none held where the person acted, waits held for the person at the end.
    fn goal_is_undone(seen: &Seen) -> bool {
        let reverted = seen.acted.iter().any(|e| {
            matches!(&e.body, UxEventBody::Undo { goal_id, state, .. }
                if goal_id == seen.goal && state == "done")
        });
        let held = |st: &Snapshot| -> Vec<bool> {
            st.cards
                .iter()
                .filter(|c| c.goal_id == seen.goal)
                .map(|c| {
                    c.hold
                        .as_ref()
                        .is_some_and(|h| h.hold_kind == HoldKind::HumanUndo)
                })
                .collect()
        };
        let (before, after) = (held(&seen.acts_in), held(seen.end));
        reverted && !before.contains(&true) && !after.is_empty() && !after.contains(&false)
    }

    /// The recovery banner names the goal where the person acts, and the engine runs at the end.
    fn goal_is_recovered(seen: &Seen) -> bool {
        let named = seen
            .acts_in
            .recovery
            .as_ref()
            .is_some_and(|r| r.goal_ids.iter().any(|g| g == seen.goal));
        named && seen.end.engine.state == EngineState::Running
    }

    /// Screen 0: the three questions answered three ways, then Enter.
    fn answer_three_ways(mock: &mut MockEngine) {
        for (qid, choice, free) in [
            ("q1", AnswerChoice::Opt1, None),
            ("q2", AnswerChoice::Free, Some("up to 50MB")),
            ("q3", AnswerChoice::AiDecide, None),
        ] {
            let r = mock.act(&answer(qid, qid, choice, free)).unwrap();
            assert_eq!(r.status, ActionStatus::Done, "{qid}");
        }
        let done = ActionParams::Phase0QuestionsDone {};
        assert_eq!(
            act_ok(mock, "d", ActionKind::Phase0QuestionsDone, done),
            ActionStatus::Accepted
        );
    }

    /// Screen 1: Enter confirms the blueprint on screen.
    fn confirm_blueprint(mock: &mut MockEngine) {
        let bp = blueprint_of(mock);
        let r = mock.act(&confirm_request("c", &bp)).unwrap();
        assert_eq!(r.status, ActionStatus::Accepted);
    }

    /// Feedback on the running goal: its receipt comes back received, then applied.
    fn give_feedback(mock: &mut MockEngine) {
        let params = ActionParams::FeedbackSubmit {
            goal_id: "G1".into(),
            text: "colour the map pins by rating".into(),
        };
        assert_eq!(ask(mock, params).status, ActionStatus::Accepted);
    }

    /// Enter approves one request, x rejects the other.
    fn decide_packages(mock: &mut MockEngine) {
        for (id, decision, status) in [
            ("D7", "approve", ActionStatus::Accepted),
            ("D8", "reject", ActionStatus::Done),
        ] {
            let params = ActionParams::PackageDecide {
                request_id: id.into(),
                decision: decision.into(),
            };
            let item = format!("package_request:{id}");
            let r = request(id, ActionKind::PackageDecide, Some(&item), params);
            assert_eq!(mock.act(&r).unwrap().status, status, "{id}");
        }
    }

    /// 5 asks the AI for the cause (view-only), then 1 a hint, confirmed.
    fn ask_the_ai_then_hint(mock: &mut MockEngine) {
        let card_id = || "C00014".to_owned();
        let r = ask(mock, ActionParams::HoldAskAi { card_id: card_id() });
        assert_eq!(r.status, ActionStatus::Accepted);
        let hint = ActionParams::HoldRetryHint {
            card_id: card_id(),
            hint: "check the empty input first".into(),
        };
        let asked = ask(mock, hint);
        assert_eq!(enter(mock, asked), ActionStatus::Done);
    }

    /// 4 opens the human workspace, then 'done', confirmed.
    fn fix_by_hand(mock: &mut MockEngine) {
        let card_id = || "C00012".to_owned();
        let r = ask(mock, ActionParams::HoldOpenWorkspace { card_id: card_id() });
        assert_eq!(r.status, ActionStatus::Done);
        let asked = ask(
            mock,
            ActionParams::HoldWorkspaceDone {
                card_id: card_id(),
                note: None,
            },
        );
        assert_eq!(enter(mock, asked), ActionStatus::Accepted);
    }

    /// Opening the briefing from its line marks it read.
    fn read_briefing(mock: &mut MockEngine) {
        let params = ActionParams::BriefingMarkRead {
            briefing_id: "B7".into(),
        };
        assert_eq!(ask(mock, params).status, ActionStatus::Done);
    }

    /// 2 lands on the default target, the orch branch, then Enter.
    fn land_on_the_branch(mock: &mut MockEngine) {
        let params = ActionParams::LandingApply {
            goal_id: "G3".into(),
            target: LandingTarget::Branch,
            branch: None,
        };
        let asked = ask(mock, params);
        assert_eq!(enter(mock, asked), ActionStatus::Accepted);
    }

    /// 5 asks the AI for the cause (view-only), then 1 the person's own edit of its hint, confirmed.
    fn ask_the_ai_then_send_an_edited_hint(mock: &mut MockEngine) {
        let card_id = || "C00012".to_owned();
        let r = ask(mock, ActionParams::HoldAskAi { card_id: card_id() });
        assert_eq!(r.status, ActionStatus::Accepted);
        let hint = ActionParams::HoldRetryHint {
            card_id: card_id(),
            hint: "AI 제안 바탕: reject unknown columns; keep the acceptance test".into(),
        };
        let asked = ask(mock, hint);
        assert_eq!(enter(mock, asked), ActionStatus::Done);
    }

    /// 2 picks the recommended route, the company the card has not tried, then Enter.
    fn take_the_recommended_route(mock: &mut MockEngine) {
        let params = ActionParams::HoldRetryRoute {
            card_id: "C00014".into(),
            offering_id: "offering-b".into(),
        };
        let asked = ask(mock, params);
        assert_eq!(enter(mock, asked), ActionStatus::Accepted);
    }

    /// 4 ② undoes the whole goal, then Enter.
    fn undo_the_whole_goal(mock: &mut MockEngine) {
        let params = ActionParams::UndoGoal {
            goal_id: "G3".into(),
        };
        let asked = ask(mock, params);
        assert_eq!(enter(mock, asked), ActionStatus::Accepted);
    }

    /// The screen resumes the banner's goals itself, without asking.
    fn resume_the_banner_goals(mock: &mut MockEngine) {
        let banner = mock.state().recovery.clone().expect("a recovery banner");
        let params = ActionParams::RecoveryResume {
            goal_ids: banner.goal_ids,
        };
        assert_eq!(ask(mock, params).status, ActionStatus::Done);
    }
}

/// List and map setting rows and the doctor's answer (DESIGN.md §27.5, §27.10, §27.13).
mod setting_lists_doctor {
    use super::*;
    use std::collections::BTreeSet;

    /// The `settings` answer of every scenario that has one, by scenario name, with the routes
    /// of its roles (§27.3) that the save-order and pin options come from.
    fn settings_views() -> Vec<(String, SettingsView, Vec<RoleRouteView>)> {
        let mut out = Vec::new();
        for name in scenario_names().unwrap() {
            let mut mock = MockEngine::load(&name).unwrap();
            if let Ok(v) = mock.query("settings", &serde_json::Value::Null) {
                let view = serde_json::from_value(v).unwrap_or_else(|e| panic!("{name}: {e}"));
                let roles = mock.state().orchestration.roles.clone();
                out.push((name, view, roles));
            }
        }
        out
    }

    #[test]
    fn every_setting_row_has_the_shape_of_its_key() {
        // §27.10 '목록·맵 설정 값': the decoder takes a row of any shape, so this is where the
        // rule is checked. A row's value is in the field of its key's shape, the two others are
        // empty, and only a map row's options name their entry. What a list or map row offers
        // follows from the routes (D3), and no order of vendors and no pin weakens anything
        // (U17, §23.3 item 2).
        let mut seen = std::collections::BTreeSet::new();
        for (name, view, roles) in settings_views() {
            for r in &view.rows {
                let at = format!("{name} {}", r.key.as_str());
                let entries = r.options.iter().filter(|o| o.entry.is_some()).count();
                let shape = r.key.shape();
                seen.insert(format!("{shape:?}"));
                match shape {
                    SettingShape::Scalar => {
                        assert!(r.list.is_empty() && r.map.is_empty(), "{at}");
                        assert_eq!(entries, 0, "{at}");
                    }
                    SettingShape::List => {
                        assert_eq!(r.value, Scalar::Null, "{at}");
                        // The save order offers each vendor that has a subscription route, once,
                        // by its name; API keys are never in it, they are always spent last.
                        let vendors: BTreeSet<&str> = roles
                            .iter()
                            .flat_map(|x| x.models.iter().map(|m| m.vendor.as_str()))
                            .collect();
                        let offered: Vec<&str> = r
                            .options
                            .iter()
                            .map(|o| match &o.value {
                                Scalar::Str(v) => v.as_str(),
                                other => panic!("{at}: {other:?} is no vendor"),
                            })
                            .collect();
                        assert_eq!(offered.len(), vendors.len(), "{at}: {offered:?} once each");
                        assert_eq!(
                            offered.iter().copied().collect::<BTreeSet<_>>(),
                            vendors,
                            "{at}"
                        );
                        for (o, v) in r.options.iter().zip(&offered) {
                            assert_eq!(o.label.key.as_str(), format!("value.vendor.{v}"), "{at}");
                            assert!(o.label.args.is_empty(), "{at}: {v}");
                            assert_eq!(o.security, "neutral", "{at}: {v}: no order weakens");
                        }
                        assert!(r.map.is_empty(), "{at}");
                        assert_eq!(entries, 0, "{at}");
                        // The list holds distinct option values.
                        let distinct: BTreeSet<&String> = r.list.iter().collect();
                        assert_eq!(distinct.len(), r.list.len(), "{at}: a value twice");
                        for v in &r.list {
                            assert!(
                                r.options.iter().any(|o| o.value == Scalar::Str(v.clone())),
                                "{at}: {v} is no option"
                            );
                        }
                    }
                    SettingShape::Map => {
                        assert_eq!(r.value, Scalar::Null, "{at}");
                        // The pins offer, role by role, the parser's own choice and then every
                        // route of the role in its order (§27.3 `RoleRouteView.order`), each
                        // labelled by its own offering; the role is the option's `entry`.
                        let mut want = Vec::new();
                        for x in &roles {
                            let role = Some(x.role.clone());
                            want.push((role.clone(), Scalar::Null, MessageKey::ValuePinAuto));
                            for id in &x.order {
                                let value = Scalar::Str(id.clone());
                                want.push((role.clone(), value, MessageKey::ValueOffering));
                            }
                        }
                        let got: Vec<_> = r
                            .options
                            .iter()
                            .map(|o| (o.entry.clone(), o.value.clone(), o.label.key))
                            .collect();
                        assert_eq!(got, want, "{at}");
                        for o in &r.options {
                            let args: std::collections::BTreeMap<String, Scalar> = match &o.value {
                                Scalar::Null => Default::default(),
                                id => [("offering_id".to_owned(), id.clone())].into(),
                            };
                            assert_eq!(o.label.args, args, "{at}: {:?}", o.entry);
                            assert_eq!(o.security, "neutral", "{at}: {:?}", o.entry);
                        }
                        assert!(r.list.is_empty(), "{at}");
                        assert_eq!(
                            entries,
                            r.options.len(),
                            "{at}: an option without its entry"
                        );
                        // Every entry offers the parser's own choice, and a set entry is one of
                        // that entry's options.
                        for o in &r.options {
                            let entry = o.entry.as_deref();
                            assert!(
                                r.options
                                    .iter()
                                    .any(|x| x.entry.as_deref() == entry && x.value == Scalar::Null),
                                "{at}: {entry:?} cannot go back to auto"
                            );
                        }
                        for (k, v) in &r.map {
                            assert!(
                                r.options
                                    .iter()
                                    .any(|o| o.entry.as_deref() == Some(k.as_str())
                                        && o.value == Scalar::Str(v.clone())),
                                "{at}: {k} = {v} is no option"
                            );
                        }
                    }
                }
            }
        }
        assert_eq!(
            seen,
            BTreeSet::from(["List".into(), "Map".into(), "Scalar".into()]),
            "every shape in some scenario"
        );
    }

    fn doctor_of(mock: &mut MockEngine) -> DoctorReport {
        serde_json::from_value(mock.query("doctor", &serde_json::Value::Null).unwrap()).unwrap()
    }

    /// §27.10 '감지와 `doctor` 점검 항목': each finding has its code's level and keys, names a CLI
    /// exactly when its code is about one, and comes in the order level, `DOCTOR_CHECKS`, `clis`;
    /// and the findings that follow from the report's own facts are there exactly when the facts
    /// are.
    #[track_caller]
    fn assert_report_follows_its_checks(at: &str, r: &DoctorReport) {
        const PER_CLI: [&str; 4] = [
            "login_missing",
            "credential_expiring",
            "cli_untested",
            "cli_detect_only",
        ];
        let rank = |l: Level| match l {
            Level::High => 0,
            Level::Warn => 1,
            Level::Info => 2,
            other => panic!("{at}: no rank for {other:?}"),
        };
        let mut order = Vec::new();
        let mut once = BTreeSet::new();
        for f in &r.findings {
            let code = f.code.as_str();
            let (i, check) = DOCTOR_CHECKS
                .iter()
                .enumerate()
                .find(|(_, c)| c.code == code)
                .unwrap_or_else(|| panic!("{at}: {code} is no doctor check"));
            assert_eq!(f.level, check.level, "{at}: {code} level");
            assert_eq!(
                f.message.key.as_str(),
                format!("onboard.check.{code}"),
                "{at}"
            );
            assert_eq!(f.fix.is_some(), check.has_fix, "{at}: {code} fix");
            if let Some(fix) = &f.fix {
                assert_eq!(fix.key.as_str(), format!("onboard.fix.{code}"), "{at}");
                assert_eq!(
                    fix.args, f.message.args,
                    "{at}: {code}: the fix names the same facts"
                );
            }
            assert_eq!(
                f.subject.is_some(),
                PER_CLI.contains(&code),
                "{at}: {code} subject"
            );
            let cli = f.subject.as_ref().map(|h| {
                assert_eq!(
                    f.message.args.get("harness"),
                    Some(&Scalar::Str(h.clone())),
                    "{at}: {code} names its CLI"
                );
                r.clis
                    .iter()
                    .position(|c| &c.harness == h)
                    .unwrap_or_else(|| panic!("{at}: {code}: {h} is not a detected CLI"))
            });
            assert!(once.insert((code, cli)), "{at}: {code} {cli:?} twice");
            order.push((rank(f.level), i, cli));
        }
        assert!(
            order.windows(2).all(|w| w[0] <= w[1]),
            "{at}: by level, then check, then CLI: {order:?}"
        );
        let about = |code: &str| -> Vec<&str> {
            r.findings
                .iter()
                .filter(|f| f.code == code)
                .filter_map(|f| f.subject.as_deref())
                .collect()
        };
        let clis = |p: &dyn Fn(&CliDetect) -> bool| -> Vec<&str> {
            r.clis
                .iter()
                .filter(|c| p(c))
                .map(|c| c.harness.as_str())
                .collect()
        };
        let adapter = |c: &CliDetect| c.adapter == "available";
        assert_eq!(
            about("login_missing"),
            clis(&|c| adapter(c) && (c.login == LoginState::Missing || c.credential == "missing")),
            "{at}: login_missing"
        );
        assert_eq!(
            about("credential_expiring"),
            clis(&|c| adapter(c) && c.credential == "expiring"),
            "{at}: credential_expiring"
        );
        // An untested version warns only when it was read; the manager follows it (§4.7).
        assert_eq!(
            about("cli_untested"),
            clis(&|c| adapter(c) && !c.tested && c.version.is_some()),
            "{at}: cli_untested"
        );
        for f in r.findings.iter().filter(|f| f.code == "cli_untested") {
            let c = r
                .clis
                .iter()
                .find(|c| Some(&c.harness) == f.subject.as_ref());
            let version = c.and_then(|c| c.version.clone()).map(Scalar::Str);
            assert_eq!(f.message.args.get("version"), version.as_ref(), "{at}");
        }
        assert_eq!(
            about("cli_detect_only"),
            clis(&|c| c.adapter == "detect_only"),
            "{at}: cli_detect_only"
        );
        let has = |code: &str| r.findings.iter().any(|f| f.code == code);
        assert_eq!(has("no_cli"), !r.clis.iter().any(adapter), "{at}: no_cli");
        assert_eq!(has("git_missing"), !r.git_ok, "{at}: git_missing");
        // Docker matters only for competition scoring (§24.1): information, never more.
        let docker_up = r.docker.installed && r.docker.running;
        assert_eq!(
            has("docker_unavailable"),
            !docker_up,
            "{at}: docker_unavailable"
        );
    }

    #[test]
    fn every_doctor_answer_follows_its_checks() {
        let mut seen = 0;
        for name in scenario_names().unwrap() {
            let mut mock = MockEngine::load(&name).unwrap();
            if mock.query("doctor", &serde_json::Value::Null).is_ok() {
                seen += 1;
                assert_report_follows_its_checks(&name, &doctor_of(&mut mock));
            }
        }
        assert!(seen > 0, "no doctor answer in any scenario");
    }

    #[test]
    fn doctor_report_lists_problems_with_fixes_and_the_facts_behind_them() {
        let mut mock = MockEngine::load("doctor_report").unwrap();
        let report = doctor_of(&mut mock);
        assert_report_follows_its_checks("doctor_report", &report);
        let st = mock.state().clone();
        // Every level shows, a problem the person can act on carries its fix, and none is an
        // action: the person reads the lines (§27.10).
        let found: Vec<(&str, Level, Option<&str>, bool)> = report
            .findings
            .iter()
            .map(|f| {
                (
                    f.code.as_str(),
                    f.level,
                    f.subject.as_deref(),
                    f.fix.is_some(),
                )
            })
            .collect();
        assert_eq!(
            found,
            [
                ("secrets_perms", Level::High, None, true),
                ("login_missing", Level::Warn, Some("agy"), true),
                ("cli_untested", Level::Warn, Some("claude"), false),
                ("cli_detect_only", Level::Info, Some("gemini"), false),
                ("docker_unavailable", Level::Info, None, false),
            ]
        );
        // The secrets file is named by its account (one file per account, §27.11), an engine
        // value; a path would be text (§27.12).
        assert_eq!(
            report.findings[0].message.args,
            [("account".to_owned(), Scalar::Str("acct-a".into()))].into()
        );
        // The last report: made no later than now, with the limit rows the engine derives at
        // that time, all three knowledge levels (§27.3).
        assert!(report.at <= st.at);
        assert_eq!(report.limits, st.limits);
        let knowledge: Vec<QuotaKnowledge> = report.limits.iter().map(|l| l.knowledge).collect();
        assert_eq!(
            knowledge,
            [
                QuotaKnowledge::Exact,
                QuotaKnowledge::LowerBound,
                QuotaKnowledge::Unknown
            ]
        );
        // Home shows the same login problem: agy's routes are skipped for it, the judge badge
        // is the same-vendor one, and agy_login waits in decide-now (§26.4, §26.12).
        for role in &st.orchestration.roles {
            assert!(
                role.active.iter().all(|o| o.starts_with("claude-")),
                "{}",
                role.role
            );
            for s in &role.skipped {
                assert!(s.offering_id.starts_with("agy-"), "{}", role.role);
                assert_eq!(s.reason.key, MessageKey::RouteSkipLoginNeeded);
            }
        }
        assert_eq!(
            st.modes.judge_diversity,
            JudgeDiversity::SameVendorDiffModel
        );
        let kinds: Vec<TodoKind> = st.todo.decide_now.iter().map(|i| i.kind).collect();
        assert_eq!(kinds, [TodoKind::AgyLogin]);
        // The skills are what the `skills` query lists, and the changed one waits for the
        // person in the fyi list (§24.4).
        let skills: Vec<PersonalSkill> =
            serde_json::from_value(mock.query("skills", &serde_json::Value::Null).unwrap())
                .unwrap();
        assert_eq!(report.skills, skills);
        let count = |s: SkillState| {
            let n = report.skills.iter().filter(|k| k.state == s).count();
            Scalar::Int(i64::try_from(n).unwrap())
        };
        let item = st
            .todo
            .fyi
            .iter()
            .find(|i| i.kind == TodoKind::SkillsConfirm)
            .expect("the skills item");
        // Only the start of `orch` and `orch doctor` rescan the skills (§24.4), so the item was
        // raised by one of the two.
        assert!(
            item.created_at == report.at || Some(item.created_at) == st.engine.started_at,
            "skills item raised at {}",
            item.created_at
        );
        assert_eq!(
            item.title.args,
            [
                ("changed".to_owned(), count(SkillState::Changed)),
                ("new".to_owned(), count(SkillState::Pending)),
            ]
            .into()
        );
        assert_eq!(count(SkillState::Changed), Scalar::Int(1));
        // The rules idle for 30 goals are shown, never deleted (§27.8 rule 16).
        assert!(!report.idle_rules.is_empty());
        // The home state is one an engine could send (D3).
        super::home_orchestration_peek::engine_could_send("doctor_report", &st);
    }
}

/// The Mock scenarios DESIGN.md §27.14 adds (its list of new scenarios, `doctor_report` aside):
/// asking the AI and the recommended company on the three-tab diagnosis (screen 4), undoing a
/// whole landed goal (screen 5), the automatic resume after a lost lease (scene 6), personal
/// skills on screen 1, and Tab completion in the input field.
mod section_27_14 {
    use super::*;
    use serde_json::{Value, json};
    use std::collections::BTreeSet;

    #[track_caller]
    fn card<'a>(st: &'a Snapshot, id: &str) -> &'a CardRow {
        st.cards
            .iter()
            .find(|c| c.card_id == id)
            .unwrap_or_else(|| panic!("no card {id}"))
    }

    #[track_caller]
    fn goal<'a>(st: &'a Snapshot, id: &str) -> &'a GoalRow {
        st.goals
            .iter()
            .find(|g| g.goal_id == id)
            .unwrap_or_else(|| panic!("no goal {id}"))
    }

    #[track_caller]
    fn query_as<T: serde::de::DeserializeOwned>(
        mock: &mut MockEngine,
        name: &str,
        args: Value,
    ) -> T {
        serde_json::from_value(mock.query(name, &args).unwrap()).unwrap()
    }

    /// Send one action with no item or target.
    fn send(mock: &mut MockEngine, id: &str, params: ActionParams) -> ActionResponse {
        mock.act(&request(id, params.action(), None, params))
            .unwrap()
    }

    /// The modal a `needs_confirm` answer opens.
    #[track_caller]
    fn modal(r: ActionResponse) -> ConfirmChallenge {
        assert_eq!(r.status, ActionStatus::NeedsConfirm, "{r:?}");
        r.challenge.expect("a challenge")
    }

    /// Enter on that modal.
    fn enter(mock: &mut MockEngine, c: &ConfirmChallenge) -> ActionResponse {
        let params = ActionParams::Confirm {
            challenge_id: c.challenge_id.clone(),
        };
        send(mock, "enter", params)
    }

    fn str_arg(m: &MessageRef, name: &str) -> Option<String> {
        match m.args.get(name) {
            Some(Scalar::Str(v)) => Some(v.clone()),
            _ => None,
        }
    }

    const IN_FLIGHT: [CardState; 7] = [
        CardState::Running,
        CardState::Checking,
        CardState::RedCheck,
        CardState::Judging,
        CardState::Queued,
        CardState::Merging,
        CardState::WaitingEnv,
    ];

    /// What the engine derives from the cards agrees with them (§27.3): every goal's milestone
    /// rows, totals and M1 preview flag, the counters, the workers by model and the roles' running
    /// attempts, and every goal or card a to-do item names is in the snapshot.
    #[track_caller]
    fn rows_agree(st: &Snapshot, what: &str) {
        for g in &st.goals {
            let gid = &g.goal_id;
            let cards: Vec<&CardRow> = st.cards.iter().filter(|c| &c.goal_id == gid).collect();
            let rows: Vec<MilestoneRow> = [Milestone::M1, Milestone::M2, Milestone::M3]
                .into_iter()
                .map(|m| {
                    let mc: Vec<&&CardRow> =
                        cards.iter().filter(|c| c.milestone == Some(m)).collect();
                    let n =
                        |f: &dyn Fn(&CardRow) -> bool| mc.iter().filter(|c| f(c)).count() as i64;
                    MilestoneRow {
                        milestone: m,
                        total: mc.len() as i64,
                        merged: n(&|c| c.state == CardState::Merged),
                        running: n(&|c| IN_FLIGHT.contains(&c.state)),
                        held: n(&|c| c.state == CardState::Held),
                    }
                })
                .collect();
            assert_eq!(g.milestones, rows, "{what}: {gid} milestone rows");
            let merged = rows.iter().map(|r| r.merged).sum::<i64>();
            assert_eq!(
                (g.cards_total, g.cards_merged),
                (cards.len() as i64, merged),
                "{what}: {gid} totals"
            );
            assert_eq!(
                g.preview_ready,
                rows[0].total > 0 && rows[0].merged == rows[0].total,
                "{what}: {gid} preview_ready follows M1"
            );
        }
        let count =
            |s: &[CardState]| st.cards.iter().filter(|c| s.contains(&c.state)).count() as i64;
        let c = &st.counters;
        assert_eq!(
            (c.running, c.judging, c.merge_queue, c.held, c.waiting_human),
            (
                count(&[CardState::Running]),
                count(&[CardState::Judging]),
                count(&[CardState::Queued, CardState::Merging]),
                count(&[CardState::Held]),
                st.todo.decide_now.len() as i64
            ),
            "{what}: counters"
        );
        let o = &st.orchestration;
        let workers: i64 = o.workers_by_model.iter().map(|w| w.running).sum();
        let attempts: i64 = o.roles.iter().map(|r| r.running_attempts).sum();
        assert_eq!(
            (workers, attempts),
            (c.running, c.running),
            "{what}: workers"
        );
        for i in st.todo.decide_now.iter().chain(&st.todo.fyi) {
            let Some(t) = &i.target else { continue };
            let known = match t.kind {
                ids::Kind::Goal => st.goals.iter().any(|g| g.goal_id == t.id),
                ids::Kind::Card => st.cards.iter().any(|c| c.card_id == t.id),
                _ => true,
            };
            assert!(known, "{what}: {} names {}", i.item_id, t.id);
        }
    }

    /// The decide-now line the `1` button goes to: the highest level, then the oldest (§26.4, §26.6).
    fn most_urgent(st: &Snapshot) -> &TodoItem {
        let rank = |l: Level| match l {
            Level::High => 0,
            Level::Warn => 1,
            _ => 2,
        };
        st.todo
            .decide_now
            .iter()
            .min_by(|a, b| {
                (rank(a.level), a.created_at)
                    .partial_cmp(&(rank(b.level), b.created_at))
                    .unwrap()
            })
            .expect("a decide-now line")
    }

    #[test]
    fn s4_ask_ai_explain_answers_only_when_asked_and_the_persons_edited_hint_lifts_the_hold() {
        let mut mock = MockEngine::load("s4_ask_ai_explain").unwrap();
        mock.play_to_end().unwrap();
        let st = mock.state().clone();
        rows_agree(&st, "held");
        let held = card(&st, "C00012");
        assert_eq!(
            (held.state, held.hold.as_ref().map(|h| h.hold_kind)),
            (CardState::Held, Some(HoldKind::Blocked))
        );
        let item = st
            .todo
            .decide_now
            .iter()
            .find(|i| i.item_id == "unhold:C00012")
            .expect("the unhold line");
        assert_eq!(item.actions[0].query.as_deref(), Some("diagnosis"));
        // On the diagnosis, 5 is a neutral key: no modal, not human-only (§25.5 three-tab table).
        let diag: FailureDiagnosis = query_as(&mut mock, "diagnosis", json!({"card_id": "C00012"}));
        let five: Vec<&ActionSpec> = diag.actions.iter().filter(|a| a.key == "5").collect();
        assert_eq!(five.len(), 1);
        assert_eq!(five[0].action, Some(ActionKind::HoldAskAi));
        assert!(!five[0].needs_confirm && !five[0].human_only && !five[0].destructive);
        // Before 5 no model text is shown: the engine makes the three summary lines from its
        // records without a model (§25.5, U27).
        let (a, b, c) = &diag.summary;
        assert!(
            [a, b, c]
                .iter()
                .all(|m| m.text_args.values().all(|t| t.origin != TextOrigin::Model)),
            "the three summary lines are the engine's, not a model's"
        );
        assert_eq!(diag.cause_ask, None);

        // 5: accepted without a modal, a receipt or an effect. The card row says how far the
        // question is, and the diagnosis has the answer: view only, model text.
        let params = ActionParams::HoldAskAi {
            card_id: "C00012".into(),
        };
        let r = send(&mut mock, "ask", params);
        assert_eq!((r.status, r.result), (ActionStatus::Accepted, None));
        assert!(r.challenge.is_none() && r.receipt.is_none() && r.effects.is_empty());
        let answered: FailureDiagnosis =
            query_as(&mut mock, "diagnosis", json!({"card_id": "C00012"}));
        let explain = answered
            .cause_ask
            .and_then(|a| a.explain)
            .expect("an answer");
        assert_eq!(explain.card_id, held.card_id);
        for t in [&explain.summary, &explain.suggested_hint] {
            assert_eq!(
                (t.origin, t.tainted),
                (TextOrigin::Model, true),
                "{}",
                t.text
            );
        }
        let mut told = st.clone();
        let row = told.cards.iter_mut().find(|c| c.card_id == "C00012");
        row.expect("the card").cause_ask = Some(CauseAskState::Answered);
        told.seq = mock.state().seq;
        assert_eq!(mock.state(), &told, "asking changes nothing else");
        let st = told;

        // The suggestion goes to the hint box marked 'AI 제안 바탕'; the person rewrites it (here
        // dropping its advice to skip the failing test), so the hint sent is the person's own.
        let hint = "AI 제안 바탕: 명세대로 모르는 열은 거절하세요. 수락 테스트는 그대로 둡니다.";
        assert!(!hint.contains(explain.suggested_hint.text.as_str()));
        let params = ActionParams::HoldRetryHint {
            card_id: "C00012".into(),
            hint: hint.into(),
        };
        let c = modal(send(&mut mock, "hint", params));
        // Sending it as a hint is 1's human-only unhold confirm (§25.5, §30 X16).
        assert_eq!((c.op, c.human_only), (ActionKind::HoldRetryHint, true));
        assert_eq!(c.op_label.key, MessageKey::ConfirmUnhold);
        assert_eq!(str_arg(&c.op_label, "card_id").as_deref(), Some("C00012"));
        assert_eq!(mock.state(), &st, "nothing happens before Enter");

        assert_eq!(enter(&mut mock, &c).status, ActionStatus::Done);
        let st = mock.state();
        let after = card(st, "C00012");
        assert_eq!((after.state, after.hold.as_ref()), (CardState::Ready, None));
        assert!(
            !st.todo
                .decide_now
                .iter()
                .any(|i| i.item_id == "unhold:C00012")
        );
        rows_agree(st, "released");
        all_used(&mock);
    }

    #[test]
    fn s4_recommend_unseen_vendor_recommends_the_company_the_cards_workers_never_used() {
        let mut mock = MockEngine::load("s4_recommend_unseen_vendor").unwrap();
        mock.play_to_end().unwrap();
        let st = mock.state().clone();
        rows_agree(&st, "held");
        let held = card(&st, "C00014");
        assert_eq!(
            held.hold.as_ref().map(|h| (h.hold_kind, h.strikes)),
            Some((HoldKind::Strikes, 3))
        );
        let diag: FailureDiagnosis = query_as(&mut mock, "diagnosis", json!({"card_id": "C00014"}));
        assert_eq!(diag.card_id, held.card_id);
        // Tried: the companies of the models that worked on the card; a company that only judged
        // it is not yet used (U26, the owner's decision on PR #63 question 2).
        let tried: BTreeSet<&str> = diag
            .attempts
            .iter()
            .map(|a| a.model.vendor.as_str())
            .collect();
        let judged: BTreeSet<&str> = diag
            .attempts
            .iter()
            .filter_map(|a| a.verdict_model.as_ref().map(|m| m.vendor.as_str()))
            .collect();
        let rec = diag.recommended_route.clone().expect("a recommended route");
        assert!(
            !tried.contains(rec.vendor.as_str()),
            "{} was tried",
            rec.vendor
        );
        assert!(
            judged.contains(rec.vendor.as_str()),
            "the company that only judged still counts as not tried"
        );
        // One of the routes 2 offers, with its reason naming the company.
        assert!(diag.routes.contains(&rec));
        assert_eq!(rec.label.key, MessageKey::DiagnosisRouteOption);
        assert_eq!(
            str_arg(&rec.label, "offering_id"),
            Some(rec.offering_id.clone())
        );
        let reason = diag.recommended_reason.as_ref().expect("its reason");
        assert_eq!(reason.key, MessageKey::DiagnosisRecommendVendorUntried);
        assert_eq!(str_arg(reason, "vendor"), Some(rec.vendor.clone()));
        let two = diag
            .actions
            .iter()
            .find(|a| a.action == Some(ActionKind::HoldRetryRoute))
            .expect("2 another model");
        assert!(
            two.params[0]
                .choices
                .iter()
                .any(|c| c.value == rec.offering_id)
        );

        // 2 with the recommendation: the human-only unhold confirm, nothing before Enter.
        let params = ActionParams::HoldRetryRoute {
            card_id: "C00014".into(),
            offering_id: rec.offering_id.clone(),
        };
        let c = modal(send(&mut mock, "route", params));
        assert_eq!(
            (c.op, c.human_only, c.op_label.key),
            (ActionKind::HoldRetryRoute, true, MessageKey::ConfirmUnhold)
        );
        assert_eq!(mock.state(), &st, "nothing happens before Enter");
        assert_eq!(enter(&mut mock, &c).status, ActionStatus::Accepted);
        // The hold lifts and the next attempt runs on the recommended offering and company.
        let st = mock.state();
        let next = card(st, "C00014");
        assert_eq!(
            (next.state, next.hold.as_ref(), next.route.as_deref()),
            (CardState::Running, None, Some(rec.offering_id.as_str()))
        );
        assert_eq!(
            next.model.as_ref().map(|m| m.vendor.as_str()),
            Some(rec.vendor.as_str())
        );
        let attempt = next.attempt_id.as_deref().expect("an attempt");
        assert!(
            diag.attempts
                .iter()
                .all(|a| a.attempt_id.as_str() < attempt),
            "a new attempt"
        );
        assert!(
            !st.todo
                .decide_now
                .iter()
                .any(|i| i.item_id == "unhold:C00014")
        );
        assert!(
            st.orchestration
                .workers_by_model
                .iter()
                .any(|w| w.vendor == rec.vendor && w.running == 1)
        );
        rows_agree(st, "next attempt");
        all_used(&mock);
    }

    #[test]
    fn s5_undo_goal_reverts_every_merge_of_a_landed_goal_and_sends_it_back_to_running() {
        let mut mock = MockEngine::load("s5_undo_goal").unwrap();
        mock.play_to_end().unwrap();
        let st = mock.state().clone();
        rows_agree(&st, "landed");
        let g = goal(&st, "G3");
        assert_eq!(
            (g.phase, g.landing_target, g.cards_merged),
            (GoalPhase::Landed, LandingTarget::Branch, g.cards_total)
        );
        // The landed briefing keeps both undo choices on 4, with the ordinary modal (§25.6 U32).
        let b: Briefing = query_as(&mut mock, "briefing", json!({"briefing_id": "B7"}));
        let landing = b.landing.as_ref().expect("the landing block");
        assert_eq!(
            (landing.state, landing.r#ref.as_deref()),
            (LandingStateKind::Landed, Some("refs/heads/orch/G3"))
        );
        let four: Vec<&ActionSpec> = b.actions.iter().filter(|a| a.key == "4").collect();
        let kinds: Vec<Option<ActionKind>> = four.iter().map(|a| a.action).collect();
        assert_eq!(
            kinds,
            [Some(ActionKind::UndoLastMerge), Some(ActionKind::UndoGoal)]
        );
        assert!(
            four.iter()
                .all(|a| a.needs_confirm && a.destructive && !a.human_only)
        );

        // ② the whole goal: Enter on a modal naming the goal and how many merges it reverts.
        let params = ActionParams::UndoGoal {
            goal_id: "G3".into(),
        };
        let c = modal(send(&mut mock, "undo", params));
        assert_eq!((c.op, c.human_only), (ActionKind::UndoGoal, false));
        assert_eq!(c.op_label.key, MessageKey::ConfirmUndoGoal);
        assert_eq!(str_arg(&c.op_label, "goal_id").as_deref(), Some("G3"));
        assert_eq!(
            c.op_label.args.get("merges"),
            Some(&Scalar::Int(b.stats.merges))
        );
        assert_eq!(mock.state(), &st, "nothing happens before Enter");
        let seq = mock.state().seq;
        assert_eq!(enter(&mut mock, &c).status, ActionStatus::Accepted);

        // Every merge of the goal is reverted on canonical main, the last merge first and then
        // newest to oldest, all queued before any is done (one batch through the merge queue).
        let after: Vec<&UxEventBody> = mock
            .sent()
            .iter()
            .filter(|e| e.seq > seq)
            .map(|e| &e.body)
            .collect();
        let undo = |want: &str| -> Vec<(usize, u64)> {
            after
                .iter()
                .enumerate()
                .filter_map(|(i, e)| match e {
                    UxEventBody::Undo {
                        goal_id,
                        merge_id,
                        state,
                    } if goal_id == "G3" && state == want => {
                        let (_, n) = ids::parse_id(merge_id, Some(ids::Kind::Merge)).unwrap();
                        Some((i, n))
                    }
                    _ => None,
                })
                .collect()
        };
        let (queued, done) = (undo("queued"), undo("done"));
        let order = |v: &[(usize, u64)]| v.iter().map(|x| x.1).collect::<Vec<u64>>();
        assert_eq!(order(&queued), order(&done));
        assert_eq!(done.len() as i64, b.stats.merges, "every merge of the goal");
        let last = ids::parse_id(b.undo_merge_id.as_deref().unwrap(), None)
            .unwrap()
            .1;
        assert_eq!(done[0].1, last, "the last merge first");
        assert!(done.windows(2).all(|w| w[0].1 > w[1].1), "newest to oldest");
        assert!(queued.last().unwrap().0 < done[0].0);
        // Landed on the branch: the reverts go there too, as a new landing record that ends
        // reverted (no force push or reset); the 'landed' banner becomes the branch notice and the
        // 'goal done' banner goes.
        let landings: Vec<(i64, LandingTarget, LandingStateKind)> = after
            .iter()
            .filter_map(|e| match e {
                UxEventBody::Landing {
                    goal_id,
                    landing_seq,
                    target,
                    state,
                } if goal_id == "G3" => Some((*landing_seq, *target, *state)),
                _ => None,
            })
            .collect();
        let n = landings[0].0;
        assert!(n > 1, "a new landing record");
        assert_eq!(
            landings,
            [
                (n, LandingTarget::Branch, LandingStateKind::Landing),
                (n, LandingTarget::Branch, LandingStateKind::Reverted)
            ]
        );
        banner_gone(&mock, "briefing:B7");
        let st = mock.state();
        // The branch notice (U32 ②): the same landing banner, now saying the branch holds the
        // revert commits, naming the branch as the landing did, live with no expiry like the
        // other landing banners.
        let landed = |s: &Snapshot| {
            s.banners
                .iter()
                .find(|x| x.banner_id == "landing:G3")
                .cloned()
                .unwrap()
        };
        let (was, notice) = (landed(&mock.scenario_start()), landed(st));
        assert_eq!(was.message.key, MessageKey::BriefLandingDoneBranch);
        assert_eq!(
            (notice.kind.as_str(), notice.message.key),
            ("landing", MessageKey::BriefLandingRevertedBranch)
        );
        let branch = Scalar::Str("orch/G3".into());
        assert_eq!(notice.message.args.get("ref"), Some(&branch));
        assert_eq!(
            notice.message.args, was.message.args,
            "the branch it landed on"
        );
        assert!(notice.message.text_args.is_empty());
        assert_eq!(notice.expires_at, None, "live after the confirm");

        // Every card of the goal waits held by the person's undo, with no strike, each on its own
        // decide-now line whose Enter opens the diagnosis.
        for c in st.cards.iter().filter(|c| c.goal_id == "G3") {
            let h = c.hold.as_ref().expect("held");
            assert_eq!(
                (c.state, h.hold_kind, h.strikes),
                (CardState::Held, HoldKind::HumanUndo, 0),
                "{}",
                c.card_id
            );
            let line = st
                .todo
                .decide_now
                .iter()
                .find(|i| i.target.as_ref().is_some_and(|t| t.id == c.card_id))
                .unwrap_or_else(|| panic!("{}: no unhold line", c.card_id));
            assert_eq!(
                (line.kind, line.title.key, line.actions[0].query.as_deref()),
                (
                    TodoKind::Unhold,
                    MessageKey::TodoUnholdHumanUndoTitle,
                    Some("diagnosis")
                ),
                "{}",
                c.card_id
            );
        }
        // undo_goal sends a briefing or landed goal back to running (the owner's decision on PR #63
        // question 1): the goal runs again with no landing, M1 preview or unread-briefing line and
        // no briefing of its own; a new landing item comes when it is briefed again.
        assert!(
            after.iter().any(|e| matches!(
                e,
                UxEventBody::GoalPhase {
                    goal_id,
                    phase: GoalPhase::Running,
                    prev: GoalPhase::Landed
                } if goal_id == "G3"
            )),
            "the phase change is sent"
        );
        let g = goal(st, "G3");
        assert_eq!(
            (
                g.phase,
                g.cards_merged,
                g.preview_ready,
                g.briefing_id.as_deref()
            ),
            (GoalPhase::Running, 0, false, None)
        );
        assert!(
            !st.todo
                .decide_now
                .iter()
                .chain(&st.todo.fyi)
                .any(|i| matches!(
                    i.kind,
                    TodoKind::LandingPending | TodoKind::M1Preview | TodoKind::BriefingUnread
                ))
        );
        rows_agree(st, "undone");
        // The diagnosis of a person's undo: the hint (human-only) or skipping the card only.
        let d: FailureDiagnosis = query_as(&mut mock, "diagnosis", json!({"card_id": "C00029"}));
        assert_eq!((d.hold_kind, d.strikes), (HoldKind::HumanUndo, 0));
        let menu: Vec<(Option<ActionKind>, bool)> =
            d.actions.iter().map(|a| (a.action, a.human_only)).collect();
        assert_eq!(
            menu,
            [
                (Some(ActionKind::HoldRetryHint), true),
                (Some(ActionKind::HoldSkipCard), false)
            ]
        );
        all_used(&mock);
    }

    #[test]
    fn s6_auto_resume_lease_resumes_both_goals_without_asking_and_briefs_the_time_away() {
        let mut mock = MockEngine::load("s6_auto_resume_lease").unwrap();
        let start = mock.state().clone();
        rows_agree(&start, "reopened");
        let e = &start.engine;
        assert_eq!(
            (e.state, e.lease, e.paused_reason.as_deref()),
            (EngineState::Paused, LeaseState::Lost, Some("lease_lost"))
        );
        // Not the person's stop: nothing is stopped, so nobody is asked (§26.6).
        assert!(e.stops.is_empty());
        // The banner names every goal the lost lease interrupted, all running, and their cards left.
        let banner = start.recovery.clone().expect("a recovery banner");
        let interrupted: Vec<&GoalRow> = start.goals.iter().filter(|g| g.interrupted).collect();
        let names: Vec<&str> = interrupted.iter().map(|g| g.goal_id.as_str()).collect();
        assert_eq!(banner.goal_ids, names);
        assert!(names.len() > 1, "more goals than one");
        assert!(interrupted.iter().all(|g| matches!(
            g.phase,
            GoalPhase::Running | GoalPhase::Launching | GoalPhase::Preparing
        )));
        let open = start
            .cards
            .iter()
            .filter(|c| banner.goal_ids.contains(&c.goal_id) && c.state != CardState::Merged)
            .count() as i64;
        assert_eq!(
            (banner.cause.as_str(), banner.cards_left),
            ("lease_lost", open)
        );
        // Without the lease no attempt starts, but the one already running goes on (§22.3).
        let running: Vec<(String, Option<String>)> = start
            .cards
            .iter()
            .filter(|c| c.state == CardState::Running)
            .map(|c| (c.card_id.clone(), c.attempt_id.clone()))
            .collect();
        assert_eq!(running.len(), 1);
        let ready: Vec<String> = start
            .cards
            .iter()
            .filter(|c| c.state == CardState::Ready)
            .map(|c| c.card_id.clone())
            .collect();
        assert!(!ready.is_empty());

        // The new screen holds the lease again; that alone resumes nothing.
        mock.play_to_end().unwrap();
        let st = mock.state().clone();
        assert_eq!(
            (st.engine.state, st.engine.lease),
            (EngineState::Paused, LeaseState::Held)
        );
        // The lost lease brings an away briefing: one banner line, no new line, no modal, though
        // the person was away for less than 30 minutes (§26.6 away).
        assert!(
            st.banners
                .iter()
                .any(|b| b.kind == "away" && b.message.key == MessageKey::BriefBannerAway)
        );
        assert_eq!(st.unread_briefings, start.unread_briefings + 1);
        assert_eq!(st.todo, start.todo);
        let b: Briefing = query_as(&mut mock, "briefing", json!({"briefing_id": "B9"}));
        assert_eq!((b.scope, b.goal_id.as_deref()), (BriefingScope::Away, None));
        assert!(b.period_to - b.period_from < 1800.0);
        // Its 1 button goes to the most urgent blocking line (U34).
        assert_eq!(b.items[0].target, most_urgent(&st).target);

        // The screen resumes the banner's goals by itself: no question, no modal (§27.5).
        let params = ActionParams::RecoveryResume {
            goal_ids: banner.goal_ids.clone(),
        };
        let r = send(&mut mock, "resume", params);
        assert_eq!(
            (r.status, r.challenge.is_none()),
            (ActionStatus::Done, true)
        );
        let st = mock.state();
        assert_eq!(
            (st.engine.state, st.engine.paused_reason.as_deref()),
            (EngineState::Running, None)
        );
        // The running attempt goes on as it was; the ready cards start new attempts in every
        // banner goal.
        for (id, attempt) in &running {
            let c = card(st, id);
            assert_eq!(
                (c.state, &c.attempt_id),
                (CardState::Running, attempt),
                "{id}"
            );
        }
        let mut resumed: BTreeSet<&str> = BTreeSet::new();
        for id in &ready {
            let c = card(st, id);
            assert_eq!(c.state, CardState::Running, "{id}");
            assert!(c.attempt_id.is_some(), "{id}");
            resumed.insert(c.goal_id.as_str());
        }
        let want: BTreeSet<&str> = banner.goal_ids.iter().map(String::as_str).collect();
        assert_eq!(resumed, want);
        // A hold is the person's to lift: the held card and its line stay.
        let held: Vec<&CardRow> = start
            .cards
            .iter()
            .filter(|c| c.state == CardState::Held)
            .collect();
        assert!(!held.is_empty());
        for h in held {
            assert_eq!(card(st, &h.card_id), h);
        }
        assert_eq!(st.todo, start.todo);
        rows_agree(st, "resumed");
        all_used(&mock);
    }

    fn skills_of(mock: &mut MockEngine) -> Vec<PersonalSkill> {
        query_as(mock, "skills", Value::Null)
    }

    /// Screen 1 ②: the skills the engine applied by itself are scanned skills the person
    /// confirmed as they are now, none needing host tools (§24.4, §25.2).
    #[track_caller]
    fn applied_skills_follow_the_list(bp: &Blueprint, skills: &[PersonalSkill]) {
        assert_eq!(
            bp.field_origins.get("applied_skills"),
            Some(&FieldOrigin::AiAuto)
        );
        let names: BTreeSet<&String> = bp.applied_skills.iter().collect();
        assert_eq!(names.len(), bp.applied_skills.len(), "named once");
        for name in &bp.applied_skills {
            let s = skills
                .iter()
                .find(|s| &s.name == name)
                .unwrap_or_else(|| panic!("{name}: not a scanned skill"));
            assert_eq!(s.state, SkillState::Confirmed, "{name}");
            assert!(s.host_only_hint.is_none(), "{name}");
        }
    }

    #[test]
    fn skills_auto_matched_applies_only_confirmed_skills_that_fit_the_goal() {
        let mut mock = MockEngine::load("skills_auto_matched").unwrap();
        assert!(mock.state().phase0[0].blueprint.is_none());
        mock.play_to_end().unwrap();
        let bp = blueprint_of(&mock);
        let skills = skills_of(&mut mock);
        applied_skills_follow_the_list(&bp, &skills);
        assert_eq!(bp.applied_skills, ["frontend-design", "verify"]);
        // A skill not confirmed as it is now is never applied: disabled by the secret scan,
        // changed since its confirm, or new.
        use SkillState as K;
        let unconfirmed: Vec<&PersonalSkill> =
            skills.iter().filter(|s| s.state != K::Confirmed).collect();
        let states: Vec<SkillState> = unconfirmed.iter().map(|s| s.state).collect();
        assert_eq!(states, [K::Disabled, K::Changed, K::Pending]);
        for s in &unconfirmed {
            assert!(!bp.applied_skills.contains(&s.name), "{}", s.name);
        }
        // Confirmed is not enough: a confirmed skill that does not fit the goal is left out.
        assert!(
            skills
                .iter()
                .any(|s| s.state == K::Confirmed && !bp.applied_skills.contains(&s.name))
        );
        // The changed and the new skill wait behind one fyi line; nothing blocks (§24.4).
        let st = mock.state();
        assert!(st.todo.decide_now.is_empty());
        let line = st
            .todo
            .fyi
            .iter()
            .find(|i| i.kind == TodoKind::SkillsConfirm)
            .expect("the skills line");
        let n = |k: SkillState| Scalar::Int(skills.iter().filter(|s| s.state == k).count() as i64);
        assert_eq!(
            (line.title.args.get("new"), line.title.args.get("changed")),
            (Some(&n(K::Pending)), Some(&n(K::Changed)))
        );
    }

    #[test]
    fn skills_host_only_marks_host_tool_skills_unusable_here_and_never_matches_them() {
        let mut mock = MockEngine::load("skills_host_only").unwrap();
        mock.play_to_end().unwrap();
        let bp = blueprint_of(&mock);
        let skills = skills_of(&mut mock);
        applied_skills_follow_the_list(&bp, &skills);
        let marks: Vec<MessageKey> = skills
            .iter()
            .filter_map(|s| s.host_only_hint.as_ref().map(|h| h.key))
            .collect();
        assert_eq!(
            marks,
            [
                MessageKey::SkillHostOnlyNetwork,
                MessageKey::SkillHostOnlyMcp,
                MessageKey::SkillHostOnlyCredentials
            ]
        );
        for s in &skills {
            let Some(mark) = &s.host_only_hint else {
                continue;
            };
            // A quality filter, not a security one: confirmed, not disabled, and never matched.
            assert_eq!(s.state, SkillState::Confirmed, "{}", s.name);
            assert!(!bp.applied_skills.contains(&s.name), "{}", s.name);
            assert!(
                mark.args.is_empty() && mark.text_args.is_empty(),
                "{}",
                s.name
            );
        }
        assert_eq!(bp.applied_skills, ["frontend-design"]);
        assert!(
            mock.state().todo.fyi.is_empty(),
            "nothing waits for a confirm"
        );
    }

    #[test]
    fn autocomplete_ghost_suggests_by_rule_from_the_state_and_never_from_worker_or_model_text() {
        let mut mock = MockEngine::load("autocomplete_ghost").unwrap();
        mock.play_to_end().unwrap();
        let st = mock.state().clone();
        rows_agree(&st, "state");
        let prefix = "C";
        let list: Vec<AutocompleteCandidate> =
            query_as(&mut mock, "autocomplete", json!({"prefix": prefix}));
        assert!(!list.is_empty());
        // Worker and model text of the state: card titles and lineage names, and item text args.
        let mut foreign: Vec<&str> = Vec::new();
        for c in &st.cards {
            foreign.extend([c.title.text.as_str(), c.lineage_name.text.as_str()]);
        }
        for i in st.todo.decide_now.iter().chain(&st.todo.fyi) {
            foreign.extend(i.title.text_args.values().map(|t| t.text.as_str()));
        }
        let held: Vec<&str> = st
            .cards
            .iter()
            .filter(|c| c.state == CardState::Held)
            .map(|c| c.card_id.as_str())
            .collect();
        let waiting: Vec<&str> = st
            .todo
            .decide_now
            .iter()
            .chain(&st.todo.fyi)
            .filter_map(|i| i.target.as_ref().map(|t| t.id.as_str()))
            .collect();
        for c in &list {
            let text = c.text.as_str();
            // A completion of what was typed, from one of the five rule sources (U28).
            assert!(
                text.len() > prefix.len() && text.starts_with(prefix),
                "{text}"
            );
            assert!(
                ["hold", "goal", "todo", "wordtable", "recent"].contains(&c.source.as_str()),
                "{text}: {}",
                c.source
            );
            assert_eq!(c.label.key.as_str(), format!("autocomplete.{}", c.source));
            assert!(c.label.args.is_empty() && c.label.text_args.is_empty());
            // It names one id, one the state has, and never carries worker or model text.
            let named: Vec<&str> = text
                .split_whitespace()
                .filter(|w| ids::parse_id(w, None).is_ok())
                .collect();
            assert_eq!(named.len(), 1, "{text}");
            let id = named[0];
            assert!(
                st.cards.iter().any(|c| c.card_id == id)
                    || st.goals.iter().any(|g| g.goal_id == id),
                "{text}: {id}"
            );
            for t in &foreign {
                assert!(!text.contains(t), "{text}: {t}");
            }
            match c.source.as_str() {
                "hold" => assert!(held.contains(&id), "{text}: not held"),
                "todo" => assert!(waiting.contains(&id), "{text}: no line waits"),
                _ => {}
            }
        }
        // The ghost, the first candidate, is the held card's unhold.
        assert_eq!(list[0].source, "hold");
        // The scenario has no script: the candidates come from the start state as it is.
        assert!(mock.sent().is_empty());
    }
}

/// What proof_open answers (DESIGN.md §33 item 5, §27.5 `proof_open`, §31 I4, I5): every scripted
/// answer is `ProofFilePath`, the path of the file the engine made in its own state folder for
/// the one artifact the request names, and no other action answers with a proof file path.
mod proof_open_paths {
    use super::*;
    use orch_mock::{Scenario, scenario_dir};
    use serde_json::Value;
    use std::collections::BTreeMap;

    /// The engine's state folder in every scenario: the root of its previews, human workspaces
    /// and proofs (§25.5, §27.5).
    const STATE_DIR: &str = "/work/orch-state";

    /// Every artifact of every proof bundle anywhere in the scenario (start, script, responses,
    /// queries), by id, with the goal of its bundle. An id given twice is the same artifact.
    fn artifacts(v: &Value, out: &mut BTreeMap<String, (String, ProofArtifact)>) {
        match v {
            Value::Object(m) => {
                if m.contains_key("bundle_id") && m.contains_key("artifacts") {
                    let bundle: ProofBundle = serde_json::from_value(v.clone()).unwrap();
                    for a in bundle.artifacts {
                        let id = a.artifact_id.clone();
                        let entry = (bundle.goal_id.clone(), a);
                        let held = out.entry(id.clone()).or_insert_with(|| entry.clone());
                        assert_eq!(*held, entry, "artifact {id} given twice, differently");
                    }
                }
                m.values().for_each(|v| artifacts(v, out));
            }
            Value::Array(a) => a.iter().for_each(|v| artifacts(v, out)),
            _ => {}
        }
    }

    #[test]
    fn every_proof_open_answer_is_a_file_the_engine_made_in_its_state_folder() {
        let mut opened = Vec::new();
        for name in scenario_names().unwrap() {
            let path = scenario_dir().join(format!("{name}.json"));
            let text = std::fs::read_to_string(path).unwrap();
            let sc: Scenario = serde_json::from_str(&text).unwrap();
            let mut known = BTreeMap::new();
            artifacts(&serde_json::from_str(&text).unwrap(), &mut known);
            for (i, r) in sc.responses.iter().enumerate() {
                let at = format!("{name} response {i}");
                let result = r.response.result.as_ref();
                if r.when.action != ActionKind::ProofOpen {
                    assert!(
                        !matches!(result, Some(ActionResult::ProofFilePath { .. })),
                        "{at}: {:?} answers a proof file path",
                        r.when.action
                    );
                    continue;
                }
                // The answer is for the one artifact the request names, never for any id.
                let id = r
                    .when
                    .params
                    .as_ref()
                    .and_then(|p| p.get("artifact_id"))
                    .and_then(Value::as_str)
                    .unwrap_or_else(|| panic!("{at}: answers any artifact id"));
                let Some(ActionResult::ProofFilePath { path }) = result else {
                    panic!("{at}: proof_open answers {result:?}")
                };
                assert_eq!(r.response.status, ActionStatus::Done, "{at}");
                let (goal_id, artifact) = known
                    .get(id)
                    .unwrap_or_else(|| panic!("{at}: no artifact {id} in the scenario"));
                let file = artifact
                    .file
                    .as_deref()
                    .unwrap_or_else(|| panic!("{at}: artifact {id} has no file"));
                // A picture: png or jpg, never a text kind or a format that runs scripts.
                assert!(
                    artifact.kind == ProofKind::Screenshot
                        && (file.ends_with(".png") || file.ends_with(".jpg")),
                    "{at}: artifact {id} is not a picture: {file}"
                );
                // The artifact's own file, in its goal's proofs folder of the state folder: no
                // other root, and no `..` (or `.` or empty) component to climb out of it.
                assert!(
                    file.starts_with(&format!("proofs/{goal_id}/")),
                    "{at}: {file}"
                );
                assert_eq!(*path, format!("{STATE_DIR}/{file}"), "{at}");
                assert!(
                    path.split('/')
                        .skip(1)
                        .all(|c| !["", ".", ".."].contains(&c)),
                    "{at}: {path}"
                );
                opened.push(name.clone());
            }
        }
        assert!(!opened.is_empty(), "no scenario answers proof_open");
    }
}

/// What the contract of the final design added, as the screens meet it (notes
/// 20261224-final-contract.md and 20261224-ux-v6-contract.md).
mod final_contract {
    use super::hold_diagnosis_quality::{
        act_item, agrees_throughout, board_agrees, card_of, challenge_of, confirm_with,
    };
    use super::*;
    use serde_json::{Value, json};

    fn act(mock: &mut MockEngine, id: &str, params: ActionParams) -> ActionResponse {
        mock.act(&request(id, params.action(), None, params))
            .unwrap()
    }

    fn play(name: &str) -> MockEngine {
        let mut mock = MockEngine::load(name).unwrap();
        mock.play_to_end().unwrap();
        mock
    }

    fn keys(lines: &[MessageRef]) -> Vec<MessageKey> {
        lines.iter().map(|m| m.key).collect()
    }

    /// The states the script goes through, one after every event.
    fn states(mock: &MockEngine) -> Vec<Snapshot> {
        let mut st = mock.scenario_start();
        let mut out = vec![st.clone()];
        for e in mock.sent() {
            st = reduce(&st, e).unwrap();
            out.push(st.clone());
        }
        out
    }

    #[test]
    fn a_scenario_of_an_older_engine_has_nothing_an_older_peer_refuses() {
        // §27.1: what the server leaves out for a peer of another version is exactly what such a
        // scenario does not have, in its snapshot, its events and its answers.
        let (mut older, mut newer) = (0, 0);
        for name in scenario_names().unwrap() {
            let path = orch_mock::scenario_dir().join(format!("{name}.json"));
            let v: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
            let current = v["snapshot"]["contract_version"] == "current";
            let mut parts = vec![("snapshot".to_owned(), v["snapshot"].clone())];
            let events = |list: &Value| -> Vec<Value> {
                list.as_array().into_iter().flatten().cloned().collect()
            };
            let mut bodies: Vec<Value> = events(&v["script"])
                .iter()
                .map(|s| s["event"].clone())
                .collect();
            for r in events(&v["responses"]) {
                bodies.extend(events(&r["events"]));
                parts.push(("response".into(), r["response"].clone()));
                for (q, answer) in r["queries"].as_object().into_iter().flatten() {
                    parts.push((q.clone(), answer.clone()));
                }
            }
            for b in bodies {
                parts.push((b["kind"].as_str().unwrap().to_owned(), b));
            }
            for (q, answer) in v["queries"].as_object().into_iter().flatten() {
                parts.push((q.clone(), answer.clone()));
            }
            let mut same = true;
            for (kind, part) in parts {
                let mut left = part.clone();
                same &= trim_for_older(&kind, &mut left) && left == part;
            }
            if !current {
                assert!(same, "{name}: an older peer would refuse part of it");
                older += 1;
            } else if !same {
                newer += 1;
            }
        }
        assert!(older >= 60 && newer >= 12, "{older} {newer}");
    }

    #[test]
    fn s0_no_route_waits_says_why_and_goes_on_without_questions() {
        let mock = play("s0_no_route_waits");
        let start = &mock.scenario_start().phase0[0];
        let guess = start.playbook_guess.as_ref().expect("the first guess");
        assert_eq!(guess.playbook, PlaybookKind::Feature);
        assert!(start.blueprint.is_none());

        let all = states(&mock);
        let waits: Vec<&Snapshot> = all
            .iter()
            .filter(|s| s.phase0[0].waiting.is_some() && !s.todo.decide_now.is_empty())
            .collect();
        let st = waits.first().expect("it waits");
        let wait = st.phase0[0].waiting.as_ref().unwrap();
        assert_eq!(
            wait.skipped
                .iter()
                .map(|s| s.reason.key)
                .collect::<Vec<_>>(),
            [
                MessageKey::RouteSkipLimitExhausted,
                MessageKey::RouteSkipLoginNeeded
            ]
        );
        assert!(wait.retry_at.is_some_and(|t| t > st.at));
        assert_eq!(st.phase0[0].phase, GoalPhase::Intake, "the phase stays");
        let [row] = st.todo.decide_now.as_slice() else {
            panic!("one row");
        };
        assert_eq!(
            (row.kind, row.title.key),
            (
                TodoKind::Phase0Waiting,
                MessageKey::TodoPhase0WaitingNoRouteTitle
            )
        );

        let end = mock.state();
        let s = &end.phase0[0];
        assert_eq!((s.phase, &s.waiting), (GoalPhase::Blueprint, &None));
        assert!(s.questions.is_empty(), "nobody is asked anything (§25.1)");
        assert!(end.todo.decide_now.is_empty());
        let [banner] = end.banners.as_slice() else {
            panic!("one banner");
        };
        assert_eq!(banner.message.key, MessageKey::Phase0NoQuestions);
    }

    #[test]
    fn s1_requirements_keep_their_ids_over_a_revision_and_the_goal_names_the_one_it_continues() {
        let mut mock = play("s1_requirements");
        let first = blueprint_of(&mock);
        let ids = |b: &Blueprint| -> Vec<String> {
            let list = b.requirements.as_ref().expect("requirements");
            assert!(list.len() <= Blueprint::REQUIREMENTS_MAX);
            list.iter().map(|r| r.id.clone()).collect()
        };
        assert_eq!(ids(&first), ["R1", "R2", "R3"]);
        let done = first.follows_goal.clone().expect("a follow-up");
        let goal = mock.state().goals.iter().find(|g| g.goal_id == done);
        assert_eq!(goal.expect("the finished goal").phase, GoalPhase::Landed);
        assert!(
            first.requirements.as_ref().unwrap()[2].when.is_none(),
            "one that holds always"
        );
        let r = act(
            &mut mock,
            "revise",
            ActionParams::BlueprintRevise {
                text: "없는 날짜는 신경 쓰지 말고, 목록은 마감일 순으로 보여 줘".into(),
            },
        );
        assert_eq!(r.status, ActionStatus::Accepted);
        let second = blueprint_of(&mock);
        assert_eq!(ids(&second), ["R1", "R3", "R4"]);
        assert_ne!(first.hash, second.hash, "the person confirms the list too");
        for r in &first.requirements.unwrap() {
            if let Some(kept) = second
                .requirements
                .as_ref()
                .unwrap()
                .iter()
                .find(|x| x.id == r.id)
            {
                assert_eq!(kept, r, "an id keeps its behaviour");
            }
        }
        // The design step said since when it runs; the blueprint ends it.
        let running = mock.scenario_start().phase0[0].running.clone();
        assert!(running.is_some_and(|r| r.started_at < mock.now() && r.eta.is_some()));
        assert!(mock.state().phase0[0].running.is_none());
        // The person's time box makes another version, with another hash.
        let r = act(
            &mut mock,
            "box",
            ActionParams::BlueprintSet {
                field: "limits.time_box_min".into(),
                value: Scalar::Int(90),
            },
        );
        assert_eq!(r.status, ActionStatus::Done);
        let boxed = blueprint_of(&mock);
        assert_eq!(boxed.contracts.work.limits.time_box_min, Some(90));
        assert_eq!(boxed.version, second.version + 1);
        assert_ne!(boxed.hash, second.hash);
        let r = mock.act(&confirm_request("ok", &boxed)).unwrap();
        assert_eq!(r.status, ActionStatus::Accepted);
        let g = mock
            .state()
            .goals
            .iter()
            .find(|g| g.goal_id == "G4")
            .unwrap();
        assert_eq!(g.phase, GoalPhase::Preparing);
        all_used(&mock);
    }

    #[test]
    fn s1_design_failed_offers_three_ways_on_without_a_blueprint() {
        let mut mock = play("s1_design_failed");
        let s = &mock.state().phase0[0];
        assert!(s.blueprint.is_none());
        let menu = s.failure.as_ref().expect("the menu");
        assert_eq!(menu.menu, "blueprint");
        assert_eq!(mock.state().todo.decide_now[0].actions, menu.actions);
        let r = act(&mut mock, "take", ActionParams::BlueprintExport {});
        assert!(
            matches!(
                r.result,
                Some(ActionResult::BlueprintExport { version: 0, .. })
            ),
            "an empty form"
        );
        let r = act(
            &mut mock,
            "again",
            ActionParams::BlueprintRevise { text: "".into() },
        );
        assert_eq!(r.status, ActionStatus::Accepted);
        let st = mock.state();
        assert!(st.phase0[0].failure.is_none() && st.phase0[0].blueprint.is_some());
        assert!(st.todo.decide_now.is_empty());
        all_used(&mock);
    }

    #[test]
    fn s3_plan_facts_says_who_builds_what_and_takes_the_edited_plan_only_from_its_own_text() {
        let mut mock = play("s3_plan_facts");
        let s = mock.state().phase0[0].clone();
        assert_eq!(
            s.prepare.unwrap().skipped_detail.unwrap().key,
            MessageKey::PrepareDetailFolderNotEmpty
        );
        let bp = s.blueprint.unwrap();
        let plan = s.plan.unwrap();
        for r in bp.requirements.as_ref().unwrap() {
            assert!(
                plan.cards.iter().any(|c| c.kind == CardKind::Test
                    && c.requirement_ids
                        .as_ref()
                        .is_some_and(|l| l.contains(&r.id))),
                "{}: no test card covers it",
                r.id
            );
        }
        for c in &plan.cards {
            assert!(
                c.route.is_some() && c.model.is_some() && c.difficulty.is_some(),
                "{}",
                c.slug
            );
            for skill in c.skills.iter().flatten() {
                assert!(bp.applied_skills.contains(skill), "{}: {skill}", c.slug);
            }
        }
        let notes: Vec<MessageKey> = plan
            .cards
            .iter()
            .flat_map(|c| keys(c.notes.as_deref().unwrap_or_default()))
            .collect();
        assert_eq!(
            notes,
            [
                MessageKey::PlanNoteSizeRaised,
                MessageKey::PlanNoteJoinedLineage,
                MessageKey::PlanNoteNamesTestFile,
                MessageKey::PlanNoteNamesOutsideFile
            ]
        );
        assert!(plan.violations.is_empty(), "a note stops no plan");
        assert_eq!(bp.one_way, Some(vec![]), "checked, nothing found");
        assert_eq!(plan.one_way.as_ref().map(Vec::len), Some(1));
        let landing = &bp.contracts.work.landing;
        assert!(landing.remote.is_some() && landing.remote_public == Some(true));
        assert!(mock.scenario_start().phase0[0].running.is_some());
        assert!(mock.state().phase0[0].running.is_none(), "the plan is made");
        let spec: CardSpecView =
            serde_json::from_value(mock.query("card_spec", &json!({"goal_id": "G1"})).unwrap())
                .unwrap();
        assert_eq!((spec.goal_id.as_str(), &spec.card_id), ("G1", &None));
        let cards: Vec<Value> = serde_json::from_str(&spec.cards_json).unwrap();
        let slugs: Vec<&str> = cards.iter().map(|c| c["slug"].as_str().unwrap()).collect();
        assert_eq!(
            slugs,
            plan.cards
                .iter()
                .map(|c| c.slug.as_str())
                .collect::<Vec<_>>()
        );
        let edited = spec
            .cards_json
            .replace("마감일 순 정렬", "마감일이 가까운 것부터 정렬");
        assert_ne!(edited, spec.cards_json);
        let old = path_of_match("s3_plan_facts", 0, "base_hash");
        assert_ne!(old, spec.hash);
        let mut send = |id: &str, hash: String| {
            act(
                &mut mock,
                id,
                ActionParams::LaunchReplaceCards {
                    cards_json: edited.clone(),
                    base_hash: Some(hash),
                },
            )
            .status
        };
        assert_eq!(send("old", old), ActionStatus::Stale);
        assert_eq!(send("now", spec.hash), ActionStatus::Accepted);
        let title = &mock.state().phase0[0].plan.as_ref().unwrap().cards[2].title;
        assert_eq!(title.text, "마감일이 가까운 것부터 정렬");
        all_used(&mock);
    }

    #[test]
    fn s3_models_offers_the_routes_of_a_card_and_takes_a_choice_that_leaves_a_judge() {
        let mut mock = play("s3_models");
        let plan = mock.state().phase0[0].plan.clone().unwrap();
        assert!(plan.cards.iter().all(|c| c.card_id.is_some()));
        let card = plan.cards.iter().find(|c| c.slug == "add-due").unwrap();
        let id = card.card_id.clone().unwrap();
        let view = mock
            .query("orchestration", &json!({ "card_id": id }))
            .unwrap();
        let view: OrchestrationView = serde_json::from_value(view).unwrap();
        let [role] = &view.roles[..] else {
            panic!("the role of the card alone")
        };
        assert_eq!(role.active.first(), card.route.as_ref());
        assert_eq!(role.active.len() + role.skipped.len(), role.order.len());
        let params = ActionParams::CardSetModel {
            card_id: id,
            offering_id: role.active[1].clone(),
        };
        assert_eq!(act(&mut mock, "card", params).status, ActionStatus::Done);
        let plan = mock.state().phase0[0].plan.clone().unwrap();
        let card = plan.cards.iter().find(|c| c.slug == "add-due").unwrap();
        assert_eq!(card.route.as_ref(), Some(&role.active[1]));
        let models = |i: usize| {
            let path = orch_mock::scenario_dir().join("s3_models.json");
            let v: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
            let models = v["responses"][i]["match"]["params"]["override"].clone();
            ActionParams::GoalSetModels {
                goal_id: "G1".into(),
                r#override: serde_json::from_value(models).unwrap(),
            }
        };
        let refused = act(&mut mock, "alone", models(1));
        assert_eq!(
            refused.error.unwrap().message.key,
            MessageKey::DisabledSingleJudge
        );
        assert_eq!(act(&mut mock, "best", models(2)).status, ActionStatus::Done);
        all_used(&mock);
    }

    /// A text parameter the scenario's response `i` answers.
    fn path_of_match(name: &str, i: usize, param: &str) -> String {
        let path = orch_mock::scenario_dir().join(format!("{name}.json"));
        let v: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        v["responses"][i]["match"]["params"][param]
            .as_str()
            .unwrap()
            .to_owned()
    }

    #[test]
    fn home_card_stages_names_each_gate_and_the_milestone_proof_before_the_preview() {
        let mut mock = play("home_card_stages");
        let all = states(&mock);
        let mut card_stages: Vec<MessageKey> = Vec::new();
        let mut goal_stages: Vec<MessageKey> = Vec::new();
        for st in &all {
            let c = card_of(st, "C00013");
            let line = c.activity.as_ref().and_then(|a| a.stage.as_ref());
            if let Some(k) = line.map(|m| m.key)
                && card_stages.last() != Some(&k)
            {
                card_stages.push(k);
            }
            if let Some(k) = st.goals[0].stage.as_ref().map(|m| m.key)
                && goal_stages.last() != Some(&k)
            {
                goal_stages.push(k);
            }
            if st.goals[0].preview_ready {
                assert!(st.goals[0].stage.is_none(), "the proofs are done");
            }
        }
        use MessageKey as K;
        assert_eq!(
            card_stages,
            [
                K::StageCheckProgress,
                K::StageChecksPassed,
                K::ProofProgress,
                K::StageJudgeProgress,
                K::StageJudgePassed,
                K::StageMergeRecheck
            ]
        );
        assert_eq!(
            goal_stages,
            [K::StageMilestoneProof, K::StageMilestoneProofDone]
        );
        // The estimate is a range from history, and the raise names both sizes and the reasons.
        let start = &all[0];
        for e in [&start.goals[0].eta, &card_of(start, "C00013").eta] {
            let e = e.as_ref().expect("an estimate");
            assert!(e.from_history && !e.provisional && e.min_s < e.max_s);
        }
        assert!(card_of(start, "C00013").size_raised.is_none());
        let end = mock.state().clone();
        let raise = card_of(&end, "C00013").size_raised.as_ref().unwrap();
        assert!(raise.from < raise.to);
        assert_eq!(keys(&raise.reasons), [K::SizeLines, K::SizePublicApi]);
        // The places a connected screen draws follow the event.
        let blocked = |st: &Snapshot| st.places[0].blocked_reason.as_ref().map(|m| m.key);
        assert!(
            all.iter()
                .any(|st| blocked(st) == Some(K::PlaceBlockedMemory))
        );
        assert_eq!((blocked(start), blocked(&end)), (None, None));

        let page: EventPage =
            serde_json::from_value(mock.query("events", &json!({"goal_id": "G1"})).unwrap())
                .unwrap();
        assert!(!page.rows.is_empty() && page.rows.len() <= EventPage::ROWS_MAX);
        assert!(
            page.rows
                .windows(2)
                .all(|w| w[0].n < w[1].n && w[0].at <= w[1].at)
        );
        assert_eq!(
            page.before,
            Some(page.rows[0].n),
            "the page before this one"
        );

        // Auto is asked for with what it does by itself.
        let c = challenge_of(act(
            &mut mock,
            "auto",
            ActionParams::GoalSetApprovalMode {
                goal_id: "G1".into(),
                mode: ApprovalMode::Auto,
            },
        ));
        assert_eq!(c.op_label.key, K::ConfirmGoalSetAuto);
        assert_eq!(
            confirm_with(&mut mock, "auto-yes", &c).status,
            ActionStatus::Done
        );
        let end = mock.state().clone();
        assert_eq!(end.goals[0].approval_mode, ApprovalMode::Auto);

        // Giving the goal up is an ordinary Enter; what merged stays.
        let merged = end.goals[0].cards_merged;
        let c = challenge_of(act(
            &mut mock,
            "cancel",
            ActionParams::GoalCancel {
                goal_id: "G1".into(),
            },
        ));
        assert!(!c.human_only);
        assert_eq!(mock.state(), &end, "nothing before the Enter");
        assert_eq!(
            confirm_with(&mut mock, "yes", &c).status,
            ActionStatus::Accepted
        );
        let st = mock.state();
        assert_eq!(st.goals[0].phase, GoalPhase::Cancelled);
        assert_eq!(st.goals[0].cards_merged, merged);
        assert!(st.cards.iter().all(|c| matches!(
            c.state,
            CardState::Merged | CardState::Stopped | CardState::Cancelled
        )));
        board_agrees(st);
        all_used(&mock);
    }

    #[test]
    fn hold_same_cause_tries_every_card_of_the_row_again_with_one_human_only_enter() {
        let mut mock = play("hold_same_cause");
        agrees_throughout(&mock);
        let before = mock.state().clone();
        let [row] = before.todo.decide_now.as_slice() else {
            panic!("one row for the three cards");
        };
        let ids = row.covers.clone().expect("the cards it stands for");
        assert!((2..=TodoItem::COVERS_MAX).contains(&ids.len()));
        assert_eq!(ids[0], row.target.as_ref().unwrap().id, "target first");
        assert_eq!(
            row.title.args.get("count"),
            Some(&Scalar::Int(ids.len() as i64))
        );
        let reason = &card_of(&before, &ids[0]).hold_reason;
        for id in &ids {
            let c = card_of(&before, id);
            assert_eq!((c.state, &c.hold_reason), (CardState::Held, reason), "{id}");
        }
        // The question for the cause: on every row, and the answer in the diagnosis.
        let asks: Vec<Option<CauseAskState>> = ids
            .iter()
            .map(|id| card_of(&before, id).cause_ask)
            .collect();
        assert_eq!(
            asks,
            [
                Some(CauseAskState::Answered),
                Some(CauseAskState::Failed),
                Some(CauseAskState::Failed)
            ]
        );
        assert_eq!(
            card_of(&mock.scenario_start(), "C00019").cause_ask,
            Some(CauseAskState::Asked)
        );
        let d: FailureDiagnosis = serde_json::from_value(
            mock.query("diagnosis", &json!({"card_id": ids[0]}))
                .unwrap(),
        )
        .unwrap();
        let ask = d.cause_ask.expect("the answer stays");
        assert_eq!((ask.state, &ask.failed), (CauseAskState::Answered, &None));
        assert_eq!(
            ask.explain.unwrap().suggested_hint.origin,
            TextOrigin::Model
        );

        // One of them by hand first: what the folder was opened with, and a fix without a change.
        let r = act(
            &mut mock,
            "open",
            ActionParams::HoldOpenWorkspace {
                card_id: ids[0].clone(),
            },
        );
        let Some(ActionResult::WorkspacePath {
            path,
            put_back,
            put_back_left_out,
            moved_to,
        }) = r.result
        else {
            panic!("no folder");
        };
        assert!((1..=ActionResult::PUT_BACK_MAX).contains(&put_back.unwrap().len()));
        assert_eq!(put_back_left_out, None, "the list is whole");
        assert_eq!(moved_to, Some(format!("{path}.1")));
        let note = "설정 파일은 그대로 두고 연결 시간만 늘렸어요";
        let c = challenge_of(act(
            &mut mock,
            "fixed",
            ActionParams::HoldWorkspaceDone {
                card_id: ids[0].clone(),
                note: Some(note.into()),
            },
        ));
        assert!(c.human_only);
        let r = confirm_with(&mut mock, "fixed-yes", &c);
        assert_eq!(r.status, ActionStatus::Rejected);
        assert_eq!(
            r.error.unwrap().message.key,
            MessageKey::HoldWorkspaceNoChanges
        );
        // A change where the card may make none: the rule and the file.
        let c = challenge_of(act(
            &mut mock,
            "elsewhere",
            ActionParams::HoldWorkspaceDone {
                card_id: ids[0].clone(),
                note: None,
            },
        ));
        let r = confirm_with(&mut mock, "elsewhere-yes", &c);
        assert_eq!(r.status, ActionStatus::Rejected);
        let why = r.error.unwrap().message;
        assert_eq!(why.key, MessageKey::HoldWorkspaceBrokenRule);
        assert_eq!(why.args["code"], Scalar::Str("outside_owns".into()));
        assert_eq!(why.text_args["paths"].origin, TextOrigin::Human);
        assert_eq!(mock.state(), &before);

        let c = challenge_of(act_item(
            &mut mock,
            "all",
            row,
            ActionParams::HoldRetryGroup {
                card_ids: ids.clone(),
            },
        ));
        assert!(c.human_only);
        assert_eq!(mock.state(), &before);
        assert_eq!(
            confirm_with(&mut mock, "yes", &c).status,
            ActionStatus::Done
        );
        let st = mock.state();
        for id in &ids {
            let c = card_of(st, id);
            assert_eq!((c.state, &c.hold), (CardState::Ready, &None), "{id}");
            assert!(c.hold_reason.is_none() && c.cause_ask.is_none(), "{id}");
        }
        assert!(st.todo.decide_now.is_empty());
        board_agrees(st);
        all_used(&mock);
    }

    #[test]
    fn home_repo_changed_takes_the_new_state_only_with_the_human_only_enter() {
        let mut mock = play("home_repo_changed");
        let start = mock.scenario_start();
        assert_eq!(start.engine.stops[0].scope, "repo");
        assert_eq!(start.engine.state, EngineState::Running);
        let stall = card_of(&start, "C00024").stall.as_ref().unwrap();
        assert_eq!(stall.reason, StallCode::RepoChanged);
        let (old, now) = (
            &start.todo.decide_now[0],
            mock.state().todo.decide_now[0].clone(),
        );
        assert_eq!(old.item_id, now.item_id);
        assert!(
            now.version > old.version,
            "another change is another version"
        );
        use MessageKey as K;
        assert_eq!(
            keys(now.repo_changes.as_ref().unwrap()),
            [K::RepoChangeConfig, K::RepoChangeHooks, K::RepoChangeRefs]
        );
        let before = mock.state().clone();
        let c = challenge_of(act_item(
            &mut mock,
            "take",
            &now,
            ActionParams::Resume {
                scope: "repo".into(),
                target: Some("R1".into()),
            },
        ));
        assert!(c.human_only);
        assert_eq!(mock.state(), &before);
        assert_eq!(
            confirm_with(&mut mock, "yes", &c).status,
            ActionStatus::Done
        );
        let st = mock.state();
        assert!(st.engine.stops.is_empty() && st.todo.decide_now.is_empty());
        let card = card_of(st, "C00024");
        assert_eq!((card.state, &card.stall), (CardState::Merging, &None));
        all_used(&mock);
    }

    #[test]
    fn home_single_judge_accepted_judges_this_goal_and_lands_it_on_a_branch_at_most() {
        let mut mock = play("home_single_judge_accepted");
        let before = mock.state().clone();
        assert_eq!(before.modes.judge_diversity, JudgeDiversity::SingleModel);
        assert!(before.goals[0].single_judge.is_none());
        let stall = card_of(&before, "C00001").stall.as_ref().unwrap();
        assert_eq!(stall.reason, StallCode::NoCrossVerifier);
        let row = before.todo.decide_now[0].clone();
        assert_eq!(row.target.as_ref().unwrap().id, "G1", "the row of one goal");
        let params = ActionParams::GoalAcceptSingleJudge {
            goal_id: "G1".into(),
        };
        let c = challenge_of(act_item(&mut mock, "accept", &row, params));
        assert!(!c.human_only);
        assert_eq!(
            confirm_with(&mut mock, "yes", &c).status,
            ActionStatus::Done
        );
        let st = mock.state().clone();
        assert_eq!(st.goals[0].single_judge.as_ref().unwrap().by, "human");
        assert_eq!(st.modes, before.modes, "the red badge stays");
        assert!(card_of(&st, "C00001").stall.is_none() && st.todo.decide_now.is_empty());
        for target in [LandingTarget::Main, LandingTarget::DraftPr] {
            let r = act(
                &mut mock,
                target.as_str(),
                ActionParams::LandingApply {
                    goal_id: "G1".into(),
                    target,
                    branch: None,
                },
            );
            assert_eq!(r.status, ActionStatus::Rejected);
            let e = r.error.unwrap();
            assert_eq!(
                (e.code.as_str(), e.message.key),
                ("refused", MessageKey::ErrorSingleJudge)
            );
        }
        assert_eq!(mock.state(), &st);
        all_used(&mock);
    }

    #[test]
    fn s5_landing_draft_pr_waits_for_the_human_only_approval_of_a_public_push() {
        let mut mock = MockEngine::load("s5_landing_draft_pr").unwrap();
        let landed = |mock: &MockEngine| -> Vec<(LandingTarget, LandingStateKind)> {
            let sent = mock.sent().iter().map(|e| &e.body);
            sent.filter_map(|body| match body {
                UxEventBody::Landing { target, state, .. } => Some((*target, *state)),
                _ => None,
            })
            .collect()
        };
        let place = Scalar::Str("origin (github.com/me/places) orch/G3".into());
        let choose = ActionParams::LandingApply {
            goal_id: "G3".into(),
            target: LandingTarget::DraftPr,
            branch: None,
        };
        let ch = challenge_of(act(&mut mock, "l", choose));
        assert!(!ch.human_only, "an ordinary Enter modal");
        assert_eq!(ch.op_label.args.get("ref"), Some(&place));
        let asked = confirm_with(&mut mock, "c", &ch);
        assert_eq!(asked.status, ActionStatus::Accepted);
        // Nothing is pushed yet: only the approval came.
        assert!(landed(&mock).is_empty());
        let row = mock.state().todo.decide_now[0].clone();
        assert_eq!(row.kind, TodoKind::Se4Approval);

        let approve = ActionParams::Se4Decide {
            item_id: row.item_id.clone(),
            decision: "approve".into(),
        };
        let ch = challenge_of(act_item(&mut mock, "approve", &row, approve));
        assert!(ch.human_only);
        assert_eq!(ch.op_label.args.get("ref"), Some(&place));
        confirm_with(&mut mock, "yes", &ch);
        assert!(mock.state().todo.decide_now.is_empty());
        let through = [LandingStateKind::Landing, LandingStateKind::Landed];
        assert_eq!(
            landed(&mock),
            through.map(|s| (LandingTarget::DraftPr, s)).to_vec()
        );
        assert_eq!(mock.state().goals[0].phase, GoalPhase::Landed);
        let told = &mock.state().banners.last().unwrap().message;
        assert_eq!(told.key, MessageKey::BriefLandingDoneDraftPr);
        all_used(&mock);
    }

    #[test]
    fn s5_requirements_answers_each_requirement_and_lands_on_the_suggested_branch() {
        let mut mock = play("s5_requirements");
        let b: Briefing = serde_json::from_value(
            mock.query("briefing", &json!({"briefing_id": "B7"}))
                .unwrap(),
        )
        .unwrap();
        let results = b.requirements.as_ref().expect("the results");
        for r in results {
            for id in &r.card_ids {
                card_of(mock.state(), id);
            }
            assert_eq!(
                r.tests.is_empty(),
                r.status == RequirementStatus::NotChecked,
                "{}: a result names what shows it",
                r.requirement.id
            );
            assert!(r.tests.len() <= RequirementResult::TESTS_MAX);
            assert!(r.tests.iter().all(|t| t.origin == TextOrigin::Worker));
        }
        assert!(
            results
                .iter()
                .any(|r| r.status == RequirementStatus::NotChecked)
        );
        let notes = b.judge_notes.as_ref().expect("the notes");
        assert!(notes.windows(2).all(|w| w[0].severity <= w[1].severity));
        for n in notes {
            assert_eq!(card_of(mock.state(), &n.card_id).state, CardState::Merged);
            assert_eq!(n.text.origin, TextOrigin::Model);
        }
        let counts = b.stats.check_counts.expect("how the checks ended");
        assert_eq!(counts.passed, b.stats.checks_passed);
        assert!(b.stats.change_size.is_some_and(|s| s.files > 0));
        // Who made and who judged: every card once, and never one model alone.
        let pairs = b.stats.pairs.as_ref().expect("the pairs");
        assert_eq!(
            pairs.iter().map(|p| p.cards).sum::<i64>(),
            b.stats.cards_done
        );
        assert!(pairs.iter().all(|p| p.maker.vendor != p.judge.vendor));
        let base = b.trusted_base.as_ref().expect("the trusted base");
        assert_eq!(
            (base.protected_changes, base.false_tests_blocked),
            (Some(0), Some(1))
        );
        let approval = b.one_way[0].approval.as_ref().expect("who approved it");
        assert_eq!(approval.by, "human");
        let diff: DiffView =
            serde_json::from_value(mock.query("diff", &json!({"goal_id": "G3"})).unwrap()).unwrap();
        for f in &diff.files {
            let kinds: Vec<CardKind> = f
                .card_ids
                .as_ref()
                .unwrap()
                .iter()
                .map(|id| card_of(mock.state(), id).kind)
                .collect();
            assert_eq!(f.card_kinds.as_ref(), Some(&kinds), "{}", f.path);
        }

        // The name on the banner is the name that is sent.
        let banner = mock.state().banners.iter().find(|b| b.kind == "landing");
        let line = &banner.expect("the branch moved").message;
        assert_eq!(line.key, MessageKey::BriefLandingBranchMoved);
        let Some(Scalar::Str(name)) = line.args.get("suggest").cloned() else {
            panic!("no name");
        };
        let c = challenge_of(act(
            &mut mock,
            "land",
            ActionParams::LandingApply {
                goal_id: "G3".into(),
                target: LandingTarget::Branch,
                branch: Some(name.clone()),
            },
        ));
        assert!(!c.human_only);
        assert_eq!(c.op_label.args.get("ref"), Some(&Scalar::Str(name.clone())));
        assert_eq!(
            confirm_with(&mut mock, "yes", &c).status,
            ActionStatus::Accepted
        );
        let st = mock.state();
        assert_eq!(st.goals[0].phase, GoalPhase::Landed);
        let banner = st.banners.iter().find(|b| b.kind == "landing").unwrap();
        assert_eq!(
            banner.message.args.get("ref"),
            Some(&Scalar::Str(name.clone()))
        );
        let r = act(
            &mut mock,
            "undo",
            ActionParams::UndoLastMerge {
                goal_id: Some("G3".into()),
                repo_id: None,
            },
        );
        let e = r.error.unwrap();
        assert_eq!(e.message.key, MessageKey::UndoRefusedBranchCheckedOut);
        assert_eq!(e.message.text_args["branch"].text, name);
        all_used(&mock);
    }

    #[test]
    fn s3_launch_hold_stops_the_countdown_and_keeps_the_plan_until_launch_now() {
        let mut mock = play("s3_launch_hold");
        assert!(session_of(&mock).countdown_deadline.is_some());
        let plan = session_of(&mock).plan.clone();
        assert!(plan.is_some());
        let r = act(&mut mock, "hold", ActionParams::LaunchHold {});
        assert_eq!(r.status, ActionStatus::Done);
        assert_eq!(session_of(&mock).countdown_deadline, None);
        mock.advance(60.0).unwrap();
        let s = session_of(&mock);
        assert_eq!((s.phase, &s.plan), (GoalPhase::Launching, &plan));
        let r = act(&mut mock, "go", ActionParams::LaunchNow {});
        assert_eq!(r.status, ActionStatus::Accepted);
        let st = mock.state();
        assert_eq!(st.goals[0].phase, GoalPhase::Running);
        assert!(st.phase0.is_empty());
        all_used(&mock);
    }

    #[test]
    fn home_notices_say_what_keeps_the_work_back_and_which_cli_needs_the_person() {
        let mut mock = play("home_notices");
        let start = mock.scenario_start();
        board_agrees(&start);
        let place = &start.places[0];
        assert_eq!(
            place.blocked_reason.as_ref().map(|m| m.key),
            Some(MessageKey::PlaceBlockedProcesses)
        );
        assert!(place.free_disk_gib.is_some() && mock.state().places[0].blocked_reason.is_none());
        let rows: Vec<&TodoItem> = start
            .todo
            .decide_now
            .iter()
            .chain(&start.todo.fyi)
            .collect();
        for r in &rows {
            // A row of one CLI names it.
            let cli = matches!(
                r.kind,
                TodoKind::CredentialMissing | TodoKind::CliStopped | TodoKind::CliRefused
            );
            assert_eq!(cli, r.title.args.contains_key("harness"), "{}", r.item_id);
            assert_eq!(
                r.route_off.is_some(),
                r.kind == TodoKind::OfferingOff,
                "{}",
                r.item_id
            );
        }
        let off = rows
            .iter()
            .find(|r| r.kind == TodoKind::OfferingOff)
            .unwrap();
        let route = off.route_off.as_ref().unwrap();
        assert_eq!(route.reason.key, MessageKey::RouteOffModelGone);
        assert_eq!(
            off.title.args["offering_id"],
            Scalar::Str(route.offering_id.clone())
        );
        let has = |st: &Snapshot, k: TodoKind| st.todo.fyi.iter().any(|r| r.kind == k);
        assert!(has(&start, TodoKind::LimitsExhausted) && !has(&start, TodoKind::PaidCredits));
        assert_eq!(start.counters.running, 0);
        let end = mock.state().clone();
        board_agrees(&end);
        assert!(!has(&end, TodoKind::LimitsExhausted) && has(&end, TodoKind::PaidCredits));
        assert_eq!(end.counters.running, 1);
        let r = act(
            &mut mock,
            "on",
            ActionParams::OfferingEnable {
                offering_id: route.offering_id.clone(),
            },
        );
        let c = challenge_of(r);
        assert!(!c.human_only && has(mock.state(), TodoKind::OfferingOff));
        assert_eq!(
            confirm_with(&mut mock, "on-yes", &c).status,
            ActionStatus::Done
        );
        assert!(!has(mock.state(), TodoKind::OfferingOff));
        all_used(&mock);
    }

    #[test]
    fn control_apply_refused_names_each_problem_and_offers_nothing_until_it_is_corrected() {
        let mock = play("control_apply_refused");
        let start = mock.scenario_start();
        let row = &start.todo.decide_now[0];
        assert!(row.actions.is_empty() && row.control_apply.is_none());
        let problems = row.violations.as_ref().unwrap();
        assert!((1..=TodoItem::VIOLATIONS_MAX).contains(&problems.len()));
        assert_eq!(
            row.title.args["problems"],
            Scalar::Int(problems.len() as i64)
        );
        for v in problems {
            assert_eq!(v.message.key, MessageKey::ViolationControlFile);
            assert_eq!(v.message.args["code"], Scalar::Str(v.code.clone()));
            assert!(!v.field_path.is_empty());
        }
        let now = &mock.state().todo.decide_now[0];
        assert_eq!(now.item_id, row.item_id);
        assert!(now.version > row.version && now.violations.is_none());
        assert!(now.control_apply.is_some() && !now.actions.is_empty());
    }

    #[test]
    fn s5_undo_reasons_tells_each_refusal_and_what_the_landed_branch_does() {
        let mut mock = play("s5_undo_reasons");
        let landed = mock.state().clone();
        assert_eq!(landed.goals[0].landing_target, LandingTarget::Main);
        let undo = |mock: &mut MockEngine, id: &str| {
            let params = ActionParams::UndoGoal {
                goal_id: "G3".into(),
            };
            act(mock, id, params)
        };
        let r = undo(&mut mock, "first");
        assert_eq!(r.status, ActionStatus::Rejected);
        assert_eq!(
            r.error.unwrap().message.key,
            MessageKey::UndoRefusedUnsavedChanges
        );
        let r = undo(&mut mock, "second");
        assert_eq!(
            r.error.unwrap().message.key,
            MessageKey::UndoRefusedMainMoved
        );
        let told = |st: &Snapshot| {
            let b = st.banners.iter().find(|b| b.banner_id == "landing:G3");
            b.map(|b| b.message.key)
        };
        // Main changed while the checks ran, or they ended early: accepted, then nothing undone.
        for (id, why) in [
            ("third", MessageKey::ChecksChanged),
            ("fourth", MessageKey::ChecksStopped),
        ] {
            let c = challenge_of(undo(&mut mock, id));
            assert_eq!(
                confirm_with(&mut mock, &format!("{id}-yes"), &c).status,
                ActionStatus::Accepted
            );
            assert_eq!(told(mock.state()), Some(why));
            assert_eq!(mock.state().goals, landed.goals);
        }
        let c = challenge_of(undo(&mut mock, "fifth"));
        assert_eq!(
            confirm_with(&mut mock, "fifth-yes", &c).status,
            ActionStatus::Accepted
        );
        // Undone in orch's own copy first; the person's branch follows when it can.
        let lines: Vec<Option<MessageKey>> = states(&mock).iter().map(told).collect();
        assert!(lines.contains(&Some(MessageKey::UndoLandingBehind)));
        let st = mock.state();
        assert_eq!(st.goals[0].phase, GoalPhase::Running);
        assert_eq!(told(st), Some(MessageKey::BriefLandingRevertedMain));
        all_used(&mock);
    }

    #[test]
    fn s5_auto_one_judge_lands_on_a_branch_by_itself_and_says_why() {
        let mock = play("s5_auto_one_judge");
        let start = mock.scenario_start();
        assert_eq!(start.modes.judge_diversity, JudgeDiversity::SingleModel);
        let goal = &start.goals[0];
        assert_eq!(
            (goal.approval_mode, goal.landing_target),
            (ApprovalMode::Auto, LandingTarget::Main)
        );
        let st = mock.state();
        assert_eq!(st.goals[0].phase, GoalPhase::Landed);
        let banner = st.banners.iter().find(|b| b.banner_id == "landing:G3");
        let told = &banner.expect("a banner").message;
        assert_eq!(told.key, MessageKey::BriefLandingFallbackOneJudge);
        assert_eq!(
            told.args.get("fallback"),
            Some(&Scalar::Str("orch/G3".into()))
        );
        all_used(&mock);
    }

    #[test]
    fn home_single_card_starts_one_card_without_a_first_screen() {
        let mut mock = play("home_single_card");
        assert_eq!(mock.state().goals[0].origin, Some(GoalOrigin::Sentence));
        let texts: Vec<String> = (0..2)
            .map(|i| path_of_match("home_single_card", i, "card_json"))
            .collect();
        let start = |mock: &mut MockEngine, id: &str, card_json: &str| {
            let params = ActionParams::CardStart {
                card_json: card_json.into(),
                folder_choice: "here".into(),
                approval_mode: Some(ApprovalMode::ReviewImportant),
            };
            act(mock, id, params)
        };
        let before = mock.state().clone();
        let r = start(&mut mock, "wrong", &texts[0]);
        assert_eq!(r.status, ActionStatus::Rejected);
        let Some(ActionResult::Violations { violations }) = r.result else {
            panic!("no reasons");
        };
        assert!(violations[0].reason.is_some());
        assert_eq!(mock.state(), &before);
        let r = start(&mut mock, "right", &texts[1]);
        assert_eq!(r.status, ActionStatus::Accepted);
        let Some(ActionResult::Goal { goal_id }) = r.result else {
            panic!("no goal");
        };
        let st = mock.state();
        let g = st.goals.iter().find(|g| g.goal_id == goal_id).unwrap();
        assert_eq!(
            (g.origin, g.phase, g.cards_total),
            (Some(GoalOrigin::SingleCard), GoalPhase::Running, 1)
        );
        assert!(st.phase0.is_empty());
        assert_eq!(st.cards.iter().filter(|c| c.goal_id == goal_id).count(), 1);
        all_used(&mock);
    }
}
