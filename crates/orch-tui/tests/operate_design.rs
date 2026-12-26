//! Screen 1, the design before it is approved: what is hard to undo, and what a new version
//! changed (DESIGN.md §25.2).
#[path = "support/operate.rs"]
mod rig;

use crossterm::event::KeyCode;
use orch_contract::{ActionKind, ActionParams, Scalar};
use orch_tui::{i18n::ScreenText as T, maedeup::operate::Job};
use rig::*;
use serde_json::{Value, json};
use std::sync::atomic::Ordering::SeqCst;

/// The rows of the page that say this.
fn rows(shown: &str, text: T) -> Vec<&str> {
    shown.lines().filter(|l| l.contains(ko(text))).collect()
}

/// `s1_stale_confirm`, whose script has v1 and then v2 of one design.
fn designs(edit: impl Fn(&mut Value, &mut Value)) -> Rig {
    let mut data = scenario("s1_stale_confirm");
    let script = data["script"].as_array_mut().unwrap();
    let (first, second) = script.split_at_mut(1);
    edit(
        &mut first[0]["event"]["session"]["blueprint"],
        &mut second[0]["event"]["session"]["blueprint"],
    );
    Rig::start(&data, 7.0, OPERATE)
}

/// `s` opened the rest of the page.
fn unfolded(r: &mut Rig) -> String {
    r.key('s');
    r.settle();
    r.draw()
}

#[test]
fn three_lines_begin_the_design_and_the_plan_and_s_opens_the_rest() {
    let design = Rig::load("s1_web", 7.0);
    let plan = Rig::load("s3_plan_facts", 12.0);
    for (mut r, folded) in [
        (
            design,
            vec![T::Guardrails, T::Proofs, T::Checks, T::Estimate],
        ),
        (plan, vec![T::ToDemo, T::ToDone]),
    ] {
        let shown = r.draw();
        let at = |text: T| shown.lines().position(|l| l.trim().starts_with(ko(text)));
        let brief = [T::BriefWhat, T::BriefScope, T::BriefLimits].map(at);
        let first = brief[0].unwrap_or_else(|| panic!("{shown}"));
        assert_eq!(brief, [first, first + 1, first + 2].map(Some), "{shown}");
        let titled = |shown: &str, text: T| {
            let title = format!("{}  ", ko(text));
            shown.lines().any(|l| l.trim().starts_with(&title))
        };
        for text in &folded {
            assert!(!titled(&shown, *text), "{text:?}\n{shown}");
        }
        assert!(shown.contains("s 펼치기"), "{shown}");

        // The same key on the Korean layout.
        r.key('ㄴ');
        r.settle();
        let open = r.draw();
        for text in &folded {
            assert!(titled(&open, *text), "{text:?}\n{open}");
        }
        r.key('s');
        r.settle();
        let again = r.draw();
        assert!(folded.iter().all(|text| !titled(&again, *text)), "{again}");
        assert!(r.none_sent());
    }
}

/// Folding may hide no decision, no rule that is broken and nothing that is hard to undo.
#[test]
fn what_needs_the_person_is_never_folded() {
    let flag = json!([{
        "kind": "db_migration", "paths": ["migrations/0004.sql"],
        "why": {"key": "one_way.db_migration.why", "args": {}, "text_args": {}},
        "undo": {"key": "one_way.db_migration.undo", "args": {}, "text_args": {}},
        "judge_note": null
    }]);
    let arena = scenario("s3_arena")["snapshot"]["phase0"][0]["blueprint"]["arena"].clone();
    let mut r = designs(|v1, _| {
        v1["one_way"] = flag.clone();
        v1["arena"] = arena.clone();
    });
    let shown = r.draw();
    assert!(shown.contains("migrations/0004.sql"), "{shown}");
    assert!(shown.contains("지도 그리기 라이브러리") && shown.contains("MapLibre"));
    assert!(
        rows(&shown, T::HardToUndo)
            .iter()
            .any(|l| l.contains("python"))
    );

    let mut r = Rig::load("s1_violations", 7.0);
    let shown = r.draw();
    assert!(shown.contains(ko(T::Violations)), "{shown}");

    let mut data = scenario("s3_plan_facts");
    let text = data.to_string();
    assert!(text.contains("plan.note."), "the scenario has notes");
    data["script"][0]["event"]["session"]["plan"]["one_way"] = flag;
    let mut r = Rig::start(&data, 12.0, OPERATE);
    let folded = r.draw();
    let open = unfolded(&mut r);
    assert!(folded.contains("migrations/0004.sql"), "{folded}");
    // Every note of the open plan is on the folded one too.
    let notes = |shown: &str| {
        let notes = shown.lines().filter(|l| l.starts_with("       "));
        let notes = notes.filter(|l| !l.trim_start().starts_with(ko(T::Skills)));
        notes.filter(|l| !l.trim().is_empty()).count()
    };
    assert!(notes(&folded) > 0, "{folded}");
    assert_eq!(notes(&folded), notes(&open), "{folded}\n{open}");
}

/// The commands of the proofs run on this computer, so the closed part names them.
#[test]
fn a_closed_design_says_that_it_holds_commands() {
    let mut r = Rig::load("s1_ml", 7.0);
    let shown = r.draw();
    let commands = ko(T::BriefCommands).split('{').next().unwrap();
    assert!(rows(&shown, T::BriefWhat).len() == 1);
    assert!(shown.contains(commands), "{shown}");
}

#[test]
fn what_is_hard_to_undo_comes_first_unless_the_person_chose_it() {
    for chosen in [false, true] {
        let mut r = designs(|v1, _| {
            if chosen {
                v1["field_origins"]["contracts.environment.toolchains"] = json!("human");
            }
        });
        let shown = unfolded(&mut r);
        let marked = rows(&shown, T::HardToUndo);
        if chosen {
            assert!(marked.is_empty(), "{shown}");
            continue;
        }
        // The count above the values, and the language. There are no packages to undo.
        assert_eq!(marked.len(), 2, "{shown}");
        assert!(marked[0].contains(ko(T::AiCount)) && marked[1].contains("python"));
        let language = shown.find(marked[1]).unwrap();
        assert!(language < shown.find(rows(&shown, T::Form)[0]).unwrap());
    }
}

#[test]
fn the_design_names_its_form_its_states_and_the_share_for_checking() {
    let mut r = Rig::load("s1_web", 7.0);
    let shown = unfolded(&mut r);
    assert!(rows(&shown, T::Form)[0].contains(ko(T::FormWeb)));
    assert!(rows(&shown, T::States)[0].contains("empty, loading, results, error"));
    assert!(rows(&shown, T::Transitions)[0].contains("empty→loading"));
    assert!(rows(&shown, T::VerifyShare)[0].contains("70%"));
    // A design without states does not mention them.
    let shown = unfolded(&mut Rig::load("s1_cli", 7.0));
    assert!(rows(&shown, T::States).is_empty() && rows(&shown, T::Transitions).is_empty());
}

#[test]
fn checks_and_proofs_have_names_and_stand_once() {
    let mut r = designs(|bp, _| {
        let spec = &mut bp["contracts"]["verification"];
        spec["m1_checks"] = json!(["full_test", "own_check"]);
        spec["full_test"] = json!(["full_test"]);
        let proof = |id: &str| {
            json!({"proof_id": id, "kind": "cli_transcript", "path": "success", "area": null,
                "command": null, "route": null, "ui": [], "stdin": null, "transitions": [],
                "expect": {"http": [], "dom": [], "exit_code": 0, "stdout_contains": [],
                    "metric_check": null, "limits": null},
                "required": true})
        };
        spec["proofs"] = json!([proof("success"), proof("error")]);
    });
    let shown = unfolded(&mut r);
    let checks = rows(&shown, T::Checks)[0];
    assert_eq!(checks.matches(ko(T::WholeTest)).count(), 1, "{checks}");
    assert!(
        checks.contains("own_check") && !shown.contains("full_test"),
        "{shown}"
    );
    let proofs = rows(&shown, T::Proofs)[0];
    assert_eq!(proofs.matches("CLI 실행 기록").count(), 1, "{proofs}");
    assert!(!shown.contains("cli_transcript"), "{shown}");
}

#[test]
fn a_new_version_marks_the_values_it_changed() {
    let mut r = designs(|_, v2| {
        v2["contracts"]["work"]["limits"]["preset"] = json!("reserve_0");
        v2["contracts"]["work"]["limits"]["human_reserve_pct"] = json!(0);
        // The text of this row stays the same.
        v2["contracts"]["work"]["landing"]["auto_apply"] = json!(true);
    });
    let shown = r.draw();
    assert!(!shown.contains('●') && rows(&shown, T::ChangedParts).is_empty());
    r.advance(20.0);
    r.until_shown("v2");
    let shown = r.draw();
    let marked: Vec<_> = shown.lines().filter(|l| l.contains('●')).collect();
    assert_eq!(marked.len(), 4, "{shown}");
    assert!(marked[0].contains(ko(T::ChangedParts)) && marked[0].contains("v1 → v2 · 2"));
    assert!(marked[1].contains(ko(T::Landing)) && marked[2].contains("0%"));
    // The new section of the person's summary; the old one stays plain.
    assert!(marked[3].contains("입출력"));
}

/// Enter approves what the page shows, so a rewritten text and another command are on it before
/// `s` is pressed.
#[test]
fn a_new_version_folds_no_text_and_no_command_that_it_changed() {
    let ml = scenario("s1_ml");
    let proofs =
        ml["script"][0]["event"]["session"]["blueprint"]["contracts"]["verification"]["proofs"]
            .clone();
    let (mut metric, mut limits) = (proofs[0].clone(), proofs[1].clone());
    metric["command"]["display"] = json!("run the metric");
    limits["command"]["display"] = json!("run the limits");
    let ids = json!([metric["proof_id"], limits["proof_id"]]);
    let set = |bp: &mut Value, metric: &Value| {
        bp["contracts"]["verification"]["proofs"] = json!([metric, limits]);
        bp["contracts"]["work"]["milestones"][0]["proofs"] = ids.clone();
    };
    let mut other = metric.clone();
    other["command"]["display"] = json!("run something else");
    let mut r = designs(|v1, v2| {
        set(v1, &metric);
        set(v2, &other);
        v2["summary"]["sections"][0]["body"]["text"] = json!("todo remove");
    });
    let commands = |n: &str| ko_with(T::BriefCommands, &[("n", n)]);
    let shown = r.draw();
    assert!(!shown.contains("todo add") && !shown.contains("run the metric"));
    assert!(shown.contains(&commands("2")), "{shown}");
    r.advance(20.0);
    r.until_shown("v2");
    let shown = r.draw();
    for text in [
        "● [모델] 사용 예시",
        "todo remove",
        "M1  [모델] M1 demo",
        "SQLite",
    ] {
        assert!(shown.contains(text), "{text}\n{shown}");
    }
    let run = shown.lines().find(|l| l.contains("run something else"));
    assert!(run.is_some_and(|l| l.contains('●')), "{shown}");
    // What stayed the same is still closed, and counted.
    assert!(!shown.contains("run the limits") && !shown.contains("M2 extend"));
    assert!(shown.contains(&commands("1")), "{shown}");
}

#[test]
fn one_key_each_moves_the_landing_and_the_reserve_on_from_the_shown_version() {
    let answer = |key: char, available: Value, target: &str, preset: &str| {
        let mut data = scenario("s1_stale_confirm");
        let bp = &mut data["script"][0]["event"]["session"]["blueprint"];
        bp["contracts"]["work"]["landing"]["available"] = available;
        bp["contracts"]["work"]["landing"]["target"] = json!(target);
        bp["contracts"]["work"]["limits"]["preset"] = json!(preset);
        data["responses"] = json!([{
            "match": {"action": "blueprint_set"},
            "response": {"request_id": "", "status": "done"}
        }]);
        let mut r = Rig::start(&data, 7.0, OPERATE);
        r.key(key);
        // The request goes out on another thread.
        r.until("request", |r| !r.sent().is_empty() || !r.screen.busy());
        r.settle();
        let sent = r.sent();
        let Some(request) = sent.first() else {
            assert!(!r.screen.busy());
            return Err(r.screen.notice());
        };
        assert_eq!(sent.len(), 1);
        assert_eq!(request.expect.blueprint.as_ref().unwrap().version, 1);
        match &request.params {
            ActionParams::BlueprintSet {
                field,
                value: Scalar::Str(value),
            } => Ok((field.clone(), value.clone())),
            other => panic!("{other:?}"),
        }
    };
    let sets = |field: &str, value: &str| Ok((field.to_owned(), value.to_owned()));
    let ways = || json!(["main", "branch"]);
    let (branch, all) = ("branch", "reserve_20");
    assert_eq!(
        answer('b', ways(), branch, all),
        sets("landing.target", "main")
    );
    assert_eq!(
        answer('ㅠ', ways(), "main", all),
        sets("landing.target", branch)
    );
    // Nothing else is offered, so there is nothing to send.
    let one = answer('b', json!([branch]), branch, all);
    assert_eq!(one, Err(Some(T::OneLanding)));
    for (now, then) in [
        ("reserve_20", "reserve_10"),
        ("reserve_10", "reserve_0"),
        ("reserve_0", "reserve_20"),
    ] {
        assert_eq!(
            answer('l', ways(), branch, now),
            sets("limits.preset", then)
        );
    }
}

fn exported(version: i64) -> Value {
    json!({
        "match": {"action": "blueprint_export"},
        "response": {"request_id": "", "status": "done", "result": {
            "kind": "blueprint_export", "version": version,
            "toml": format!("version = {version}\n"), "markdown": "# 설계안\n"
        }}
    })
}

/// v1 of a design, whose engine writes it out and then answers the replacement with this.
fn by_hand(answer: Value) -> Rig {
    let mut data = scenario("s1_stale_confirm");
    let taken = answer["status"] == "done";
    let next = data["script"][1]["event"].clone();
    let events = if taken { vec![next] } else { vec![] };
    let replace = json!({
        "match": {"action": "blueprint_replace"}, "response": answer, "events": events
    });
    data["responses"] = json!([exported(1), replace, exported(2)]);
    Rig::start(&data, 7.0, OPERATE)
}

/// The names and texts that the editor was given.
fn opened(r: &mut Rig) -> Vec<(String, String)> {
    r.key('v');
    r.idle();
    match r.screen.take_edit() {
        Some(Job::Files(files)) => files,
        _ => panic!("nothing to edit"),
    }
}

fn save(r: &mut Rig, toml: &str) {
    let files = vec![toml.to_owned(), "# 설계안\n".to_owned()];
    r.screen.edited(Ok(Some(files)), r.now);
}

#[test]
fn the_editor_gets_the_exported_design_and_its_result_replaces_that_version() {
    let mut r = by_hand(json!({"request_id": "", "status": "done"}));
    let files = opened(&mut r);
    let names: Vec<_> = files.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, ["design.toml", "design.md"]);
    assert_eq!(files[0].1, "version = 1\n");
    // The terminal is lent once.
    assert!(r.screen.take_edit().is_none());

    // Neither a failed editor nor an unchanged file sends anything.
    r.screen.edited(Ok(None), r.now);
    assert_eq!(r.screen.notice(), Some(T::Cancelled));
    r.screen
        .edited(Err(std::io::ErrorKind::NotFound.into()), r.now);
    assert_eq!(r.screen.notice(), Some(T::EditorFailed));
    save(&mut r, "version = 1\n");
    assert_eq!(r.screen.notice(), Some(T::NothingEdited));
    assert_eq!(r.kinds(), [ActionKind::BlueprintExport]);

    save(&mut r, "version = 1\nmine = true\n");
    r.idle();
    let sent = r.sent();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[1].expect.blueprint.as_ref().unwrap().version, 1);
    assert_eq!(
        sent[1].params,
        ActionParams::BlueprintReplace {
            base_version: 1,
            toml: "version = 1\nmine = true\n".into(),
            markdown: "# 설계안\n".into(),
        }
    );
    assert!(!r.draw().contains(ko(T::HandKept)));
}

#[test]
fn a_refused_text_opens_again_as_it_was_written() {
    let refused = scenario("s1_violations")["responses"][0]["response"].clone();
    let mut r = by_hand(refused);
    opened(&mut r);
    save(&mut r, "mine = 1\n");
    r.idle();
    assert_eq!(r.screen.notice(), Some(T::Rejected));
    let shown = r.draw();
    assert!(shown.contains(ko(T::Violations)) && shown.contains(ko(T::HandKept)));
    let files = opened(&mut r);
    assert_eq!((files.len(), files[0].1.as_str()), (2, "mine = 1\n"));
    // It was not asked for again.
    let kinds = [ActionKind::BlueprintExport, ActionKind::BlueprintReplace];
    assert_eq!(r.kinds(), kinds);
}

#[test]
fn a_text_about_a_replaced_version_is_not_sent_and_not_lost() {
    let mut r = by_hand(json!({"request_id": "", "status": "done"}));
    opened(&mut r);
    r.advance(20.0);
    r.until_shown("v2");
    r.settle();
    save(&mut r, "mine = 1\n");
    assert_eq!(r.screen.notice(), Some(T::DesignMoved));
    assert_eq!(r.kinds(), [ActionKind::BlueprintExport]);

    // The next version opens beside the text about the old one.
    let files = opened(&mut r);
    let names: Vec<_> = files.iter().map(|(name, _)| name.as_str()).collect();
    let old = ["my-design-v1.toml", "my-design-v1.md"];
    assert_eq!(
        names,
        [&["design.toml", "design.md"][..], &old[..]].concat()
    );
    assert_eq!(
        (&*files[0].1, &*files[2].1),
        ("version = 2\n", "mine = 1\n")
    );
}

/// Close the editor after these texts were saved.
fn close(r: &mut Rig, files: Vec<(String, String)>) {
    let texts = files.into_iter().map(|(_, text)| text).collect();
    r.screen.edited(Ok(Some(texts)), r.now);
}

#[test]
fn a_text_that_was_not_sent_stays_however_often_it_is_looked_at() {
    let mut r = by_hand(json!({"request_id": "", "status": "done"}));
    opened(&mut r);
    r.advance(20.0);
    r.until_shown("v2");
    r.settle();
    // Only the description is new: the rest reads like the next version.
    let mine = ["version = 2\n", "# 내 설명\n"].map(str::to_owned);
    r.screen.edited(Ok(Some(mine.to_vec())), r.now);
    assert_eq!(r.screen.notice(), Some(T::DesignMoved));
    for _ in 0..2 {
        assert!(r.draw().contains(ko(T::HandKept)));
        let files = opened(&mut r);
        assert_eq!(files.len(), 4);
        assert_eq!(files[3].1, "# 내 설명\n");
        close(&mut r, files);
        assert_eq!(r.screen.notice(), Some(T::NothingEdited));
    }
    // It can also be written on in its own file.
    let mut files = opened(&mut r);
    files[2].1 = "mine = 2\n".into();
    close(&mut r, files);
    assert_eq!(opened(&mut r)[2].1, "mine = 2\n");
    let exports = [ActionKind::BlueprintExport, ActionKind::BlueprintExport];
    assert_eq!(r.kinds(), exports);
}

#[test]
fn a_text_stays_while_the_design_of_another_goal_is_edited() {
    let mut data = scenario("s1_stale_confirm");
    let first = data["script"][0]["event"]["session"].clone();
    data["snapshot"]["phase0"][0] = first;
    for list in ["goals", "phase0"] {
        let all = data["snapshot"][list].as_array_mut().unwrap();
        let other = all[0].to_string().replace("\"G1\"", "\"G2\"");
        all.push(serde_json::from_str(&other).unwrap());
    }
    data["script"] = json!([]);
    data["responses"] = json!([exported(1), exported(1)]);
    let mut r = Rig::start(&data, 0.0, OPERATE);
    opened(&mut r);
    r.wire.down.store(true, SeqCst);
    r.until("the loss", |r| !r.screen.connected());
    save(&mut r, "mine = 1\n");
    r.wire.down.store(false, SeqCst);
    r.until("the connection", |r| r.screen.connected());
    r.press(KeyCode::Tab);
    r.settle();
    assert!(!r.draw().contains(ko(T::HandKept)));
    assert_eq!(opened(&mut r)[0].1, "version = 1\n");
    r.press(KeyCode::Tab);
    r.settle();
    assert!(r.draw().contains(ko(T::HandKept)));
    assert_eq!(opened(&mut r)[0].1, "mine = 1\n");
}

#[test]
fn a_text_that_never_left_goes_out_without_another_change() {
    let mut r = by_hand(json!({"request_id": "", "status": "done"}));
    opened(&mut r);
    r.wire.down.store(true, SeqCst);
    r.until("the loss", |r| !r.screen.connected());
    save(&mut r, "mine = 1\n");
    assert_eq!(r.kinds(), [ActionKind::BlueprintExport]);
    r.wire.down.store(false, SeqCst);
    r.until("the connection", |r| r.screen.connected());
    r.settle();
    let files = opened(&mut r);
    assert_eq!(files[0].1, "mine = 1\n");
    close(&mut r, files);
    r.idle();
    let kinds = [ActionKind::BlueprintExport, ActionKind::BlueprintReplace];
    assert_eq!(r.kinds(), kinds);
    assert!(!r.draw().contains(ko(T::HandKept)));
}

/// A design that Auto approves in 20 seconds, unless the engine stops that.
fn counting(edit: impl Fn(&mut Value)) -> Rig {
    let mut data = scenario("s1_auto_hold");
    let answers = data["responses"].as_array_mut().unwrap();
    answers.push(exported(1));
    edit(&mut answers[0]);
    let mut r = Rig::start(&data, 7.0, OPERATE);
    assert!(r.draw().contains(ko(T::AutoConfirm)));
    r
}

#[test]
fn the_countdown_stops_before_the_design_opens_in_the_editor() {
    let mut r = counting(|_| {});
    let files = opened(&mut r);
    assert_eq!(files[0].1, "version = 1\n");
    let kinds = [ActionKind::BlueprintHold, ActionKind::BlueprintExport];
    assert_eq!(r.kinds(), kinds);
    let hold = ActionParams::BlueprintHold {
        goal_id: "G1".into(),
    };
    assert_eq!(r.sent()[0].params, hold);
    assert!(!r.draw().contains(ko(T::AutoConfirm)));
}

#[test]
fn nothing_opens_while_the_countdown_still_runs() {
    let no = json!({"request_id": "", "status": "rejected",
        "error": {"code": "refused", "message": {"key": "error.busy"}}});
    let mut r = counting(|hold| {
        hold["response"] = no.clone();
        hold["events"] = json!([]);
    });
    r.key('v');
    r.idle();
    assert_eq!(r.screen.notice(), Some(T::Rejected));
    assert!(r.screen.take_edit().is_none());
    assert_eq!(r.kinds(), [ActionKind::BlueprintHold]);
    assert!(r.draw().contains(ko(T::AutoConfirm)));

    // Esc takes the wish back while the engine is at it.
    let mut r = counting(|_| {});
    r.wire.hold_events.store(true, SeqCst);
    r.key('v');
    r.until_shown(ko(T::Settling));
    r.press(KeyCode::Esc);
    assert!(!r.screen.busy());
    r.wire.hold_events.store(false, SeqCst);
    r.until("the stop", |r| {
        let state = r.mock.lock().unwrap().state().clone();
        state.phase0[0].countdown_deadline.is_none()
    });
    r.settle();
    r.settle();
    assert!(r.screen.take_edit().is_none());
    assert_eq!(r.kinds(), [ActionKind::BlueprintHold]);
}

#[test]
fn a_text_about_a_design_that_was_approved_meanwhile_says_so() {
    let mut data = scenario("s1_auto_countdown");
    // Another screen approves it: no countdown runs here.
    data["script"].as_array_mut().unwrap().remove(1);
    data["responses"] = json!([exported(1)]);
    let mut r = Rig::start(&data, 7.0, OPERATE);
    opened(&mut r);
    r.advance(20.0);
    r.until_shown(ko(T::MakingReady));
    save(&mut r, "mine = 1\n");
    assert_eq!(r.screen.notice(), Some(T::DesignLeft));
    assert_eq!(r.kinds(), [ActionKind::BlueprintExport]);
}

#[test]
fn the_design_and_the_plan_say_how_long_they_take_and_what_is_left_of_the_limits() {
    // Without a record on this computer there is a size but no time.
    let mut r = Rig::load("s1_web", 7.0);
    let shown = unfolded(&mut r);
    let line = rows(&shown, T::Estimate)[0];
    assert!(line.contains(ko(T::TierMedium)) && line.contains(ko(T::FirstTime)));
    assert!(line.contains(ko(T::Provisional)));
    assert!(rows(&shown, T::LimitLine)[0].contains(ko(T::UsageUnknown)));

    let mut data = scenario("s3_launch_countdown");
    data["quota"] = scenario("home_quota_levels")["quota"].clone();
    let plan = &mut data["script"][0]["event"]["session"]["plan"];
    plan["m1_eta"]["min_s"] = json!(900);
    plan["m1_eta"]["max_s"] = json!(1470);
    plan["limit_safety"] = json!("may_spill_api");
    let mut r = Rig::start(&data, 12.0, OPERATE);
    // The three lines at the top have all of it already.
    let shown = r.draw();
    let demo = format!("15~25 {}", ko(T::Mins));
    assert!(rows(&shown, T::ToDemo)[0].contains(&demo), "{shown}");
    assert!(rows(&shown, T::ToDone)[0].contains(ko(T::FirstTime)));
    let limits = rows(&shown, T::LimitSpill)[0];
    assert!(limits.contains('%') && limits.contains('≥'), "{limits}");
}

#[test]
fn a_wait_shows_its_stage_and_the_time_since_it_began() {
    // The engine had been planning for 300 seconds when this screen opened.
    let mut data = scenario("s3_launch_countdown");
    data["script"] = json!([]);
    let shown = Rig::start(&data, 0.0, OPERATE).draw_goal();
    assert!(rows(&shown, T::MakingPlan)[0].contains("5:0"), "{shown}");

    // From a change that the screen saw, the time counts from there.
    let mut data = scenario("s0_three_questions");
    data["script"][1]["event"]["session"]["questions"] = json!([]);
    let mut r = Rig::start(&data, 0.0, OPERATE);
    r.advance(4.0);
    let shown = r.draw_goal();
    let line = rows(&shown, T::MakingQuestions)[0];
    assert!(line.contains("0:0") && line.contains(ko(T::LeftUnknown)));
}

/// The goal waits for an account in its phase, and its page says why each route is passed over.
#[test]
fn a_goal_without_a_free_account_says_why_on_its_own_page() {
    let mut r = Rig::start(&scenario("s0_no_route_waits"), 5.0, OPERATE);
    let shown = r.draw_goal();
    let title = "쓸 수 있는 AI가 없어 기다리는 중";
    assert!(shown.contains(title), "{shown}");
    for route in ["claude-plan · ", "agy-plan · "] {
        assert!(shown.contains(route), "{shown}");
    }
}

/// Without a design `v` opens the empty form, version 0, and what is written in it becomes the
/// first design.
#[test]
fn a_design_that_could_not_be_made_is_written_in_the_empty_form() {
    let mut data = scenario("s1_design_failed");
    let next = data["responses"][1]["events"].clone();
    data["responses"].as_array_mut().unwrap().push(json!({
        "match": {"action": "blueprint_replace"},
        "response": {"request_id": "", "status": "done"},
        "events": next,
    }));
    let mut r = Rig::start(&data, 60.0, OPERATE);
    let shown = r.draw_goal();
    assert!(shown.contains(ko(T::DesignFailed)), "{shown}");
    assert!(!shown.contains(ko(T::DesignBelow)), "{shown}");
    let files = opened(&mut r);
    assert!(files[0].1.contains("version = 0"), "{files:?}");
    save(&mut r, "form = \"cli\"\n");
    r.until("the request", |r| r.sent().len() == 2);
    let sent = r.sent();
    assert!(sent.iter().all(|s| s.expect.blueprint.is_none()));
    assert!(matches!(
        sent[1].params,
        ActionParams::BlueprintReplace {
            base_version: 0,
            ..
        }
    ));
    r.until_shown(" v1");
    assert!(!r.draw().contains(ko(T::DesignFailed)));
}

/// The engine could not make the design. It says so with the goal, or, beside an earlier design
/// that nobody can approve any more, with the row that asks the person.
#[test]
fn a_failed_design_is_made_again_without_a_word_and_never_approved() {
    let said = scenario("s1_design_failed");
    let mut row = said.clone();
    let made = row["responses"][1]["events"][0]["session"]["blueprint"].clone();
    assert_eq!(made["version"], 1);
    for step in row["script"].as_array_mut().unwrap() {
        if step["event"]["kind"] == "phase0_update" {
            step["event"]["session"]["blueprint"] = made.clone();
            step["event"]["session"]["failure"] = Value::Null;
        } else if step["event"]["kind"] == "todo_upsert" {
            step["event"]["item"]["kind"] = "plan_failed".into();
        }
    }
    let after = &mut row["responses"][1]["events"][0]["session"]["blueprint"];
    after["version"] = 2.into();
    after["hash"] = "sha256:g1-v2".into();
    for (name, data, version) in [
        ("the goal says it", said, " v1"),
        ("the row says it", row, " v2"),
    ] {
        let mut r = Rig::start(&data, 60.0, OPERATE);
        let shown = r.draw();
        assert!(shown.contains(ko(T::DesignFailed)), "{name}: {shown}");
        assert!(!shown.contains(ko(T::MakingBlueprint)), "{name}: {shown}");
        r.enter();
        r.settle();
        assert!(r.none_sent(), "{name}");
        assert_eq!(r.screen.notice(), Some(T::DesignFailed), "{name}");
        r.key('e');
        r.enter();
        r.until("the request", |r| r.sent().len() == 1);
        let sent = r.sent().remove(0);
        assert_eq!(
            sent.params,
            ActionParams::BlueprintRevise {
                text: String::new()
            }
        );
        assert!(sent.item_id.is_some(), "{name}");
        r.until_shown(version);
        assert!(!r.draw().contains(ko(T::DesignFailed)), "{name}");
    }
}

/// A design that did not fail is changed only with a request.
#[test]
fn an_empty_request_about_a_good_design_is_not_sent() {
    let mut r = designs(|_, _| {});
    r.key('e');
    r.enter();
    r.settle();
    assert_eq!(r.screen.notice(), Some(T::Empty));
    assert!(r.none_sent());
}

/// The keys of a design and of a plan stand on one row of a window of 120 columns, in both
/// languages.
#[test]
fn the_keys_of_a_design_fit_on_one_row() {
    for (locale, stop, home) in [
        ("ko", "! 전체 멈춤", "Esc 홈"),
        ("en", "! stop everything", "Esc home"),
    ] {
        for (name, seconds) in [("s1_stale_confirm", 7.0), ("s3_models", 10.0)] {
            let mut data = scenario(name);
            data["snapshot"]["modes"]["locale"] = locale.into();
            let mut r = Rig::start(&data, seconds, OPERATE);
            r.size.0 = 120;
            let shown = r.draw();
            let row = shown.lines().find(|l| l.contains(stop)).unwrap();
            assert!(row.contains(home), "{shown}");
        }
    }
}

/// A design with two rules of the seed, or two that the repository had.
fn ruled(origin: &str) -> Rig {
    let mut data = scenario("s1_stale_confirm");
    let script = data["script"].as_array_mut().unwrap();
    let rule = |id: &str, kind: &str, enabled: bool| {
        json!({
            "rule_id": id, "kind": kind, "tool": "ruff", "enabled": enabled, "origin": origin,
            "config_paths": ["ruff.toml"], "warn_until": null
        })
    };
    for step in script.iter_mut().take(2) {
        step["event"]["session"]["blueprint"]["guardrails"] = json!([
            rule("py.ruff.bugbear", "lint", true),
            rule("py.ruff.unused", "unused", false),
        ]);
    }
    data["responses"] = json!([{
        "match": {"action": "blueprint_set"},
        "response": {"request_id": "", "status": "done"}
    }]);
    Rig::start(&data, 7.0, OPERATE)
}

#[test]
fn r_opens_the_guardrails_and_space_turns_the_selected_one_off_or_on() {
    for (moves, field, on) in [
        (0, "guardrails.py.ruff.bugbear.enabled", false),
        (1, "guardrails.py.ruff.unused.enabled", true),
    ] {
        let mut r = ruled("seed");
        // The same key on the Korean layout.
        r.key('ㄱ');
        r.settle();
        let shown = r.draw();
        assert!(shown.contains(ko(T::RulesTitle)), "{shown}");
        let row = |text: T, dot: &str| {
            let line = shown.lines().find(|l| l.contains(ko(text)));
            assert!(line.is_some_and(|l| l.contains(dot)), "{shown}");
        };
        row(T::RuleTraps, "●");
        row(T::RuleUnused, "○");
        for _ in 0..moves {
            r.press(KeyCode::Down);
            r.settle();
        }
        r.key(' ');
        r.until("request", |r| !r.sent().is_empty());
        let sent = r.sent();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].expect.blueprint.as_ref().unwrap().version, 1);
        let ActionParams::BlueprintSet { field: set, value } = &sent[0].params else {
            panic!("{sent:?}");
        };
        assert_eq!((set.as_str(), value), (field, &Scalar::Bool(on)));
        // The list stays, and Esc leads back to the design.
        r.settle();
        assert!(r.draw().contains(ko(T::RulesTitle)));
        r.press(KeyCode::Esc);
        r.settle();
        assert!(!r.draw().contains(ko(T::RulesTitle)));
    }
}

#[test]
fn the_rules_a_repository_had_are_shown_and_not_changed_here() {
    let mut r = ruled("detected");
    r.key('r');
    r.settle();
    let shown = r.draw();
    assert!(shown.contains(ko(T::RuleNotRun)), "{shown}");
    r.key(' ');
    r.settle();
    assert_eq!(r.screen.notice(), Some(T::RulesOfRepository));
    assert!(r.none_sent());

    let mut none = Rig::load("s1_stale_confirm", 7.0);
    none.key('r');
    none.settle();
    assert_eq!(none.screen.notice(), Some(T::NoRules));
}

/// The rules the engine gives a new Python project, as its scenario has them.
#[test]
fn the_design_says_in_plain_words_what_its_guardrails_hold_to() {
    let mut r = Rig::load("s1_cli", 7.0);
    r.size.0 = 100;
    let shown = unfolded(&mut r);
    for text in [T::RuleNames, T::RuleUnused, T::RuleDebug] {
        assert!(shown.contains(ko(text)), "{text:?}\n{shown}");
    }
    assert!(!shown.contains("py.ruff"), "{shown}");
    // Their tools are packages, and easy to take out again.
    let packages = rows(&shown, T::Packages)[0];
    assert!(packages.contains("ruff, mypy"), "{packages}");
    assert!(!packages.contains(ko(T::HardToUndo)), "{packages}");
}

/// Another terminal can change the design while the list is open. Space must not go to the rule
/// that took the place of the chosen one.
#[test]
fn a_new_version_keeps_the_chosen_rule_or_closes_the_list() {
    let rules = |ids: &[&str]| -> Value {
        let rule = |id: &&str| {
            let kind = if *id == "unused" { "unused" } else { "lint" };
            json!({
                "rule_id": format!("py.ruff.{id}"), "kind": kind, "tool": "ruff",
                "enabled": true, "origin": "seed", "config_paths": ["ruff.toml"],
                "warn_until": null
            })
        };
        ids.iter().map(rule).collect()
    };
    for (after, stays) in [
        (&["pyflakes", "bugbear", "unused"][..], true),
        (&["pyflakes", "bugbear"][..], false),
    ] {
        let mut r = designs(|v1, v2| {
            v1["guardrails"] = rules(&["bugbear", "unused"]);
            v2["guardrails"] = rules(after);
        });
        r.key('r');
        r.settle();
        r.press(KeyCode::Down);
        r.settle();
        r.advance(20.0);
        r.until_shown("v2");
        r.settle();
        let shown = r.draw();
        assert_eq!(shown.contains(ko(T::RulesTitle)), stays, "{shown}");
        if stays {
            let chosen = shown.lines().find(|l| l.contains('›')).unwrap();
            assert!(chosen.contains(ko(T::RuleUnused)), "{shown}");
            r.key(' ');
            r.until("request", |r| !r.sent().is_empty());
            let sent = r.sent();
            assert_eq!(sent[0].expect.blueprint.as_ref().unwrap().version, 2);
            let ActionParams::BlueprintSet { field, .. } = &sent[0].params else {
                panic!("{sent:?}");
            };
            assert_eq!(field, "guardrails.py.ruff.unused.enabled");
        } else {
            assert!(r.none_sent());
        }
    }
}

#[test]
fn a_list_that_a_small_window_cuts_off_changes_no_rule() {
    let mut r = Rig::load("s1_cli", 7.0);
    r.size = (48, 15);
    r.draw();
    r.settle();
    r.key('r');
    r.settle();
    let shown = r.draw();
    // The sentence takes two rows here.
    let start: Vec<_> = ko(T::Widen).split(' ').take(3).collect();
    assert!(shown.contains(&start.join(" ")), "{shown}");
    r.key(' ');
    r.settle();
    assert!(r.none_sent());
    r.press(KeyCode::Esc);
    r.settle();
    assert!(!r.draw().contains(ko(T::RulesTitle)));
}
