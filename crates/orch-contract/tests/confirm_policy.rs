//! The confirmation table of DESIGN.md §27.5 '사람 확인' and §31 I2
//! (`ActionParams::confirm_need`), written out again by hand so the function and the table check
//! each other.

mod common;

use common::samples;
use orch_contract::ConfirmNeed::{Enter, HumanOnly, None as No};
use orch_contract::*;

/// Every state the table tells apart.
fn states() -> Vec<ConfirmState> {
    let mut all = Vec::new();
    for lifts_full_stop in [false, true] {
        for releases_one_way_hold in [false, true] {
            for setting in [SettingChange::Neutral, SettingChange::Weakens] {
                all.push(ConfirmState {
                    lifts_full_stop,
                    releases_one_way_hold,
                    setting,
                });
            }
        }
    }
    all
}

/// §27.5 '사람 확인' for the sample params of every action, in `ActionKind::ALL` order: the
/// answer in the default state and the most any state raises it to. The samples' SE4 decision is
/// not `reject`, and their setting key is `approval.default`, not `run.mode`.
const TABLE: &[(&str, ConfirmNeed, ConfirmNeed)] = &[
    ("phase0_start", No, No),
    ("phase0_answer", No, No),
    ("phase0_questions_done", No, No),
    ("phase0_cancel", No, No),
    ("goal_set_approval_mode", Enter, Enter),
    ("blueprint_confirm", No, No),
    ("blueprint_revise", No, No),
    ("blueprint_export", No, No),
    ("blueprint_replace", No, No),
    ("blueprint_set", No, No),
    ("blueprint_set_playbook", No, No),
    ("blueprint_cancel", Enter, Enter),
    ("prepare_retry", No, No),
    ("prepare_fix_auto", No, No),
    ("prepare_back_to_blueprint", No, No),
    ("prepare_cancel", No, No),
    ("launch_now", No, No),
    ("launch_hold", No, No),
    ("launch_seed_only", No, No),
    ("launch_revise", No, No),
    ("launch_replace_cards", No, No),
    ("feedback_submit", No, No),
    ("package_decide", No, No),
    ("skills_confirm", No, No),
    ("lesson_accept", No, No),
    ("lesson_dismiss", No, No),
    ("proof_open", No, No),
    ("proof_rerun", No, No),
    ("proof_fix_card", No, No),
    ("arena_pick", Enter, Enter),
    ("arena_drop_graft", Enter, Enter),
    ("one_way_approve", No, Enter),
    ("one_way_hold", No, No),
    ("hillclimb_decide", No, No),
    ("hold_retry_hint", HumanOnly, HumanOnly),
    ("hold_retry_route", HumanOnly, HumanOnly),
    ("hold_edit_card", HumanOnly, HumanOnly),
    ("hold_accept_replan", HumanOnly, HumanOnly),
    ("hold_skip_card", Enter, Enter),
    ("hold_open_workspace", No, No),
    ("hold_workspace_done", HumanOnly, HumanOnly),
    ("landing_apply", Enter, Enter),
    ("se4_decide", HumanOnly, HumanOnly),
    ("undo_last_merge", Enter, Enter),
    ("goal_followup", No, No),
    ("stop", No, No),
    ("pause", No, No),
    ("resume", No, HumanOnly),
    ("recovery_resume", No, No),
    ("exit_choice", No, No),
    ("settings_set", Enter, HumanOnly),
    ("settings_promote", HumanOnly, HumanOnly),
    ("cred_connect", No, No),
    ("cli_recheck", No, No),
    ("offering_enable", Enter, Enter),
    ("offering_disable", Enter, Enter),
    ("control_apply", HumanOnly, HumanOnly),
    ("briefing_mark_read", No, No),
    ("todo_dismiss", No, No),
    ("confirm", No, No),
    ("hold_ask_ai", No, No),
    ("card_set_model", No, No),
    ("goal_set_models", No, No),
    ("undo_goal", Enter, Enter),
    ("skill_set_excluded", No, No),
    ("settings_set_list", Enter, Enter),
    ("settings_pin", Enter, Enter),
    ("blueprint_hold", No, No),
    ("goal_cancel", Enter, Enter),
    ("goal_accept_single_judge", Enter, Enter),
    ("hold_retry_group", HumanOnly, HumanOnly),
    ("card_start", No, No),
];

fn sample(kind: ActionKind) -> ActionParams {
    samples::action_params_all()
        .into_iter()
        .find(|p| p.action() == kind)
        .unwrap()
}

#[test]
fn every_action_has_its_row_by_hand() {
    let names: Vec<&str> = TABLE.iter().map(|(n, _, _)| *n).collect();
    let all: Vec<&str> = ActionKind::ALL.iter().map(|a| a.as_str()).collect();
    assert_eq!(names, all, "one row per action, in ActionKind::ALL order");
    for (&kind, &(name, least, most)) in ActionKind::ALL.iter().zip(TABLE) {
        let p = sample(kind);
        let answers: Vec<ConfirmNeed> = states().into_iter().map(|s| p.confirm_need(s)).collect();
        assert_eq!(
            p.confirm_need(ConfirmState::default()),
            least,
            "{name}: in the default state"
        );
        assert_eq!(answers.iter().max(), Some(&most), "{name}: at most");
        assert_eq!(
            answers.iter().min(),
            Some(&least),
            "{name}: no state lowers it"
        );
    }
}

#[test]
fn the_state_changes_only_resume_one_way_approve_and_settings_set() {
    for p in samples::action_params_all() {
        let kind = p.action();
        for s in states() {
            let want = match kind {
                // Only the full stop: lifting a scoped stop or a queue pause needs no modal.
                ActionKind::Resume if s.lifts_full_stop => HumanOnly,
                ActionKind::Resume => No,
                // Releasing a one-way hold is an ordinary modal, never a human-only one.
                ActionKind::OneWayApprove if s.releases_one_way_hold => Enter,
                ActionKind::OneWayApprove => No,
                ActionKind::SettingsSet => match s.setting {
                    SettingChange::Neutral => Enter,
                    SettingChange::Weakens => HumanOnly,
                },
                _ => p.confirm_need(ConfirmState::default()),
            };
            assert_eq!(p.confirm_need(s), want, "{kind:?} in {s:?}");
        }
    }
}

#[test]
fn se4_rejection_and_the_run_mode_are_decided_by_the_params() {
    // §27.5 se4_decide: approval and settling an unknown outcome are human-only; rejecting asks
    // for the ordinary modal.
    for (decision, want) in [
        ("approve", HumanOnly),
        ("done", HumanOnly),
        ("not_done", HumanOnly),
        ("reject", Enter),
    ] {
        let p = ActionParams::Se4Decide {
            item_id: "se4_approval:A1".into(),
            decision: decision.into(),
        };
        for s in states() {
            assert_eq!(p.confirm_need(s), want, "se4 {decision} in {s:?}");
        }
    }
    // §27.5 settings_set: changing `run.mode` switches between foreground and unattended and is
    // human-only whatever the value in force; every other key follows what the change does.
    for key in SettingKey::ALL {
        let p = ActionParams::SettingsSet {
            key,
            value: Scalar::Str("x".into()),
        };
        for s in states() {
            let want = if key == SettingKey::RunMode {
                HumanOnly
            } else {
                match s.setting {
                    SettingChange::Neutral => Enter,
                    SettingChange::Weakens => HumanOnly,
                }
            };
            assert_eq!(p.confirm_need(s), want, "{key:?} in {s:?}");
        }
    }
}

#[test]
fn an_always_human_only_action_is_human_only_in_every_state() {
    for p in samples::action_params_all() {
        let kind = p.action();
        let always = states().into_iter().all(|s| p.confirm_need(s) == HumanOnly);
        if kind.always_human_only() {
            assert!(always, "{kind:?}");
        }
        // The other way round only the params can stand in the way: an SE4 rejection and a
        // `settings_set` of another key than `run.mode`.
        if always && !kind.always_human_only() {
            assert_eq!(kind, ActionKind::Se4Decide, "{kind:?}");
        }
    }
}

#[test]
fn knowing_more_only_raises_the_need() {
    assert!(No < Enter && Enter < HumanOnly);
    assert_eq!(ConfirmState::default().setting, SettingChange::Neutral);
}
