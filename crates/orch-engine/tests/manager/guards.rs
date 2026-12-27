//! The gates that need no model, on real Git and local pytest (DESIGN.md §27.8 rules 8, 14 to 16).
//! The linter is a stand-in that finds what a line names in a comment, such as `# F401`.

use std::fs;
use std::path::{Path, PathBuf};

use orch_contract::{
    Blueprint, ConfirmInfo, GuardrailSpec, MessageKey, MessageRef, Milestone, TextOrigin,
};
use orch_engine::guardrails::{self, DETECTED};
use orch_engine::phase0::blueprint::save_blueprint;
use orch_engine::policy::schema::Guardrails;
use orch_engine::stacks::Stack;
use serde_json::Value;

use super::local_flow::{ReviewScript, add_to_main, attempt, finish, local_worker};
use super::*;
use crate::test_program::install;
use orch_engine::manager::runtime::check_local;

const LINTER: &str = r##"
import json, pathlib, re, sys
found = []
for path in sorted(pathlib.Path(".").rglob("*.py")):
    for row, line in enumerate(path.read_text().splitlines(), 1):
        for code in re.findall(r"# ([A-Z]+[0-9]+)", line):
            found.append({"code": code, "filename": str(path.resolve()), "location": {"row": row, "column": 1}})
print(json.dumps(found))
sys.exit(bool(found))
"##;

/// A Python with pytest, and `ruff` beside it when `linter` is wanted.
struct Machine {
    _python: pytest::Python,
    dir: tempfile::TempDir,
}

impl Machine {
    fn new(linter: bool) -> Option<Self> {
        let python = pytest::python()?;
        let dir = tempfile::tempdir().unwrap();
        let script = |name: &str, text: String| install(&dir.path().join(name), &text);
        let real = python.display();
        script("python3", format!("#!/bin/sh\nexec '{real}' \"$@\"\n"));
        if linter {
            fs::write(dir.path().join("linter.py"), LINTER).unwrap();
            let linter = dir.path().join("linter.py");
            let linter = linter.display();
            script("ruff", format!("#!/bin/sh\nexec '{real}' -I '{linter}'\n"));
        }
        Some(Self {
            _python: python,
            dir,
        })
    }

    fn python(&self) -> PathBuf {
        self.dir.path().join("python3")
    }
}

/// Give goal G1 a confirmed design with these guardrails.
fn design(f: &mut Registered, rules: Vec<GuardrailSpec>) {
    let scenario: Value =
        serde_json::from_str(include_str!("../../../orch-mock/scenarios/s1_web.json")).unwrap();
    let mut steps = scenario["script"].as_array().unwrap().iter();
    let stored = steps.find_map(|s| s["event"]["session"].get("blueprint"));
    let mut bp: Blueprint = serde_json::from_value(stored.unwrap().clone()).unwrap();
    bp.goal_id = "G1".into();
    bp.version = 1;
    bp.hash.clear();
    // The engine's own design needs no proofs.
    bp.origin = TextOrigin::Engine;
    bp.confirmed = Some(ConfirmInfo {
        at: 1.0,
        by: "human".into(),
    });
    bp.contracts.environment.toolchains.clear();
    bp.contracts.verification.checks = guardrails::checks(&rules);
    bp.guardrails = rules;
    save_blueprint(&mut f.conn, &bp).unwrap();
}

/// The rules of ruff that a new project starts with.
fn seeded(strength: Guardrails) -> Vec<GuardrailSpec> {
    let mut rules = guardrails::seeded(Stack::Pytest, strength, false);
    rules.retain(|g| g.tool == "ruff");
    rules
}

fn detected() -> Vec<GuardrailSpec> {
    let mut rules = seeded(Guardrails::Strict);
    rules.retain(|g| g.rule_id == "py.ruff.lint");
    rules[0].origin = DETECTED.to_owned();
    rules
}

/// One card that may change everything, on a main with `files`.
fn repository(files: &[(&str, &str)]) -> Registered {
    let mut card = chore(CARD);
    card.owns_paths = vec!["**".into()];
    let f = Registered::with_card(card);
    add_to_main(&f, files);
    f.conn
        .execute("UPDATE r2_places SET preflight_ok = 0", [])
        .unwrap();
    f
}

/// The worker leaves `text` in the file `path`, and the checks run on it.
fn change(f: &Registered, python: &Path, path: &'static str, text: &'static str) -> Turn {
    // The stand-in worker knows one effort, which failures in a row raise.
    f.conn
        .execute_batch("DELETE FROM lineage_strikes; UPDATE lineages SET strikes = 0;")
        .unwrap();
    let work = local_worker(f, python, CARD, Action::Change(path, text, false));
    assert_eq!(work.unwrap(), Turn::Checking);
    check_local(&f.paths, "R1", CARD, &attempt(f, CARD), python).unwrap()
}

/// What the person reads on the row of the card.
fn said(f: &Registered) -> MessageRef {
    let facts = orch_engine::uxview::EngineFacts::new("run", 1.0);
    let mut versions = orch_engine::uxview::TodoVersions::new();
    let shown = orch_engine::uxview::explained(&f.conn, &facts, Fixed.now(), &mut versions);
    let shown = shown.unwrap();
    let card = shown.cards.iter().find(|c| c.card_id == CARD).unwrap();
    card.activity.clone().unwrap().stage.unwrap()
}

/// What the next worker reads of the failed check.
fn told(f: &Registered) -> Value {
    let handoff = read::kv_get(&f.conn, &format!("card:{CARD}:handoff")).unwrap();
    handoff.unwrap()["checks"][0].clone()
}

fn fired(f: &Registered) -> Vec<String> {
    let mut q = f
        .conn
        .prepare("SELECT rule_id FROM rule_firings WHERE goal_id = 'G1' ORDER BY id")
        .unwrap();
    let rows = q.query_map([], |r| r.get(0)).unwrap();
    rows.collect::<Result<_, _>>().unwrap()
}

fn report(f: &Registered) -> Value {
    let report: String = f
        .conn
        .query_row(
            "SELECT report FROM check_results ORDER BY id DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    serde_json::from_str(&report).unwrap()
}

fn baseline(f: &Registered) -> Vec<(String, i64)> {
    let rows = orch_store::gates::ratchet(&f.conn, "R1").unwrap();
    rows.into_iter().map(|((_, path), n)| (path, n)).collect()
}

const TEST: &str = "def test_two():\n    assert 1 + 1 == 2\n";

#[test]
fn a_change_that_switches_a_test_off_is_told_with_its_place_before_any_test_runs() {
    let Some(m) = Machine::new(false) else { return };
    let f = repository(&[("test_two.py", TEST)]);
    let off = "import pytest\n\n\n@pytest.mark.skip\ndef test_two():\n    assert 1 + 1 == 2\n";
    assert_eq!(change(&f, &m.python(), "test_two.py", off), Turn::Retry);
    let line = said(&f);
    assert_eq!(line.key, MessageKey::DiagnosisCheckGateWeakeningSkipAdded);
    assert_eq!(line.args["line"], orch_contract::Scalar::Int(4));
    assert_eq!(line.text_args["path"].text, "test_two.py");
    let check = told(&f);
    assert_eq!(check["stage"], "gate_weakening", "{check}");
    assert!(check.get("commands").is_none(), "{check}");
    let detail = check["detail"].as_str().unwrap();
    assert!(detail.contains("test_two.py:4"), "{detail}");
    assert_eq!(fired(&f), ["gate_weakening.skip_added"]);
}

#[test]
fn a_new_project_stays_clean_and_its_judge_hears_what_held_it() {
    let Some(m) = Machine::new(true) else { return };
    let mut f = repository(&[("app.py", "x = 1\n")]);
    design(&mut f, seeded(Guardrails::Strict));
    let python = m.python();
    let unused = "import os  # F401\nx = 1\n";
    assert_eq!(change(&f, &python, "app.py", unused), Turn::Retry);
    let line = said(&f);
    assert_eq!(line.key, MessageKey::DiagnosisCheckGuardrailUnused);
    assert_eq!(line.args["count"], orch_contract::Scalar::Int(1));
    let check = told(&f);
    assert_eq!(check["stage"], "unused");
    let detail = check["detail"].as_str().unwrap();
    assert!(detail.contains("app.py:1 ruff F401"), "{detail}");
    assert!(detail.contains("`ruff check --no-cache .`"), "{detail}");
    assert_eq!(fired(&f), ["py.ruff.unused"]);

    assert_eq!(change(&f, &python, "app.py", "x = 2\n"), Turn::Judging);
    assert_eq!(
        report(&f)["ran"],
        serde_json::json!(["nonexec", "lint", "unused"])
    );
    let mut judge = Hears(String::new());
    let _ = finish(&f, &python, CARD, &mut judge);
    assert!(
        judge.0.contains("Guardrail checks passed: lint, unused"),
        "{}",
        judge.0
    );
}

/// Keeps the summary it was given and never answers.
struct Hears(String);

impl orch_engine::manager::ports::LiveJudge for Hears {
    fn try_judge(&mut self, _: Review<'_>, summary: &str) -> Result<Verdict, WorkerFailure> {
        summary.clone_into(&mut self.0);
        Err(WorkerFailure::Transient)
    }
}

#[test]
fn a_rule_that_only_warns_in_the_first_milestone_holds_from_the_second() {
    let Some(m) = Machine::new(true) else { return };
    for (milestone, turn) in [("M1", Turn::Judging), ("M2", Turn::Retry)] {
        let mut card = chore(CARD);
        card.owns_paths = vec!["**".into()];
        card.milestone = Some(milestone.into());
        let mut f = Registered::with_card(card);
        add_to_main(&f, &[("app.py", "x = 1\n")]);
        f.conn
            .execute("UPDATE r2_places SET preflight_ok = 0", [])
            .unwrap();
        let mut rules = seeded(Guardrails::Light);
        for g in &mut rules {
            g.warn_until = Some(Milestone::M2);
        }
        design(&mut f, rules);
        let python = m.python();
        assert_eq!(
            change(&f, &python, "app.py", "eval(x)  # B006\n"),
            turn,
            "{milestone}"
        );
        if turn == Turn::Judging {
            let mut judge = Hears(String::new());
            let _ = finish(&f, &python, CARD, &mut judge);
            assert!(judge.0.contains("app.py:1 ruff B006"), "{}", judge.0);
        }
    }
}

#[test]
fn what_the_first_milestone_left_is_not_the_doing_of_a_later_card() {
    let Some(m) = Machine::new(true) else { return };
    let mut card = chore(CARD);
    card.owns_paths = vec!["ui.py".into()];
    card.milestone = Some("M2".into());
    let mut f = Registered::with_card(card);
    add_to_main(
        &f,
        &[("store.py", "eval(x)  # B006\n"), ("ui.py", "x = 1\n")],
    );
    f.conn
        .execute("UPDATE r2_places SET preflight_ok = 0", [])
        .unwrap();
    let mut rules = seeded(Guardrails::Light);
    for g in &mut rules {
        g.warn_until = Some(Milestone::M2);
    }
    design(&mut f, rules);
    let python = m.python();
    let worse = "eval(x)  # B006\neval(y)  # B006\n";
    assert_eq!(change(&f, &python, "ui.py", worse), Turn::Retry);
    let check = told(&f);
    assert_eq!(check["stage"], "lint", "{check}");
    let detail = check["detail"].as_str().unwrap();
    assert!(
        detail.contains("ui.py:1 ruff B006; ui.py:2 ruff B006"),
        "{detail}"
    );
    assert!(!detail.contains("store.py"), "{detail}");
    let line = said(&f);
    assert_eq!(line.key, MessageKey::DiagnosisCheckGuardrailLint);
    assert_eq!(line.args["count"], orch_contract::Scalar::Int(2));
    assert_eq!(fired(&f), ["py.ruff.bugbear"]);
    assert_eq!(change(&f, &python, "ui.py", "x = 2\n"), Turn::Judging);
}

#[test]
fn a_tool_that_is_not_there_is_told_and_never_passes() {
    let Some(m) = Machine::new(false) else { return };
    // The tools of this machine are found by their name, so one with a name of its own is not.
    let absent = |mut rules: Vec<GuardrailSpec>, f: &mut Registered| {
        design(f, std::mem::take(&mut rules));
        f.conn
            .execute(
                "UPDATE blueprints SET contracts_json = replace(contracts_json, '\"ruff\"', '\"ruff-not-here\"')",
                [],
            )
            .unwrap();
    };
    let python = m.python();
    // A new project was given its tools: without one nothing is known of the change.
    let mut f = repository(&[("app.py", "x = 1\n")]);
    absent(seeded(Guardrails::Strict), &mut f);
    assert_eq!(change(&f, &python, "app.py", "x = 2\n"), Turn::Checking);
    assert!(fired(&f).is_empty());

    // One that brought its own settings goes on without them, and says so.
    let mut f = repository(&[("app.py", "x = 1\n")]);
    absent(detected(), &mut f);
    assert_eq!(change(&f, &python, "app.py", "x = 2\n"), Turn::Judging);
    assert_eq!(report(&f)["ran"], serde_json::json!(["nonexec"]));
    let mut judge = Hears(String::new());
    let _ = finish(&f, &python, CARD, &mut judge);
    assert!(
        judge.0.contains("The lint check did not run"),
        "{}",
        judge.0
    );
}

const TWICE: &str = "import os  # F401\nimport re  # F401\n";
const ONCE: &str = "import os  # F401\n";

#[test]
fn an_existing_repository_may_not_get_worse_and_its_baseline_only_sinks() {
    let Some(m) = Machine::new(true) else { return };
    let mut f = repository(&[("app.py", TWICE)]);
    design(&mut f, detected());
    let python = m.python();
    let counts = [(("ruff F401".to_owned(), "app.py".to_owned()), 2)].into();
    orch_store::write(&mut f.conn, |tx| {
        orch_store::gates::start_ratchet(tx, "R1", &counts, 1.0)
    })
    .unwrap();

    let worse = "import os  # F401\nimport re  # F401\nimport io  # F401\n";
    assert_eq!(change(&f, &python, "app.py", worse), Turn::Retry);
    let line = said(&f);
    assert_eq!(line.key, MessageKey::DiagnosisCheckRatchetRegressed);
    assert_eq!(line.text_args["path"].text, "app.py");
    let number = |name: &str| line.args[name].clone();
    assert_eq!(number("before"), orch_contract::Scalar::Int(2));
    assert_eq!(number("after"), orch_contract::Scalar::Int(3));
    assert_eq!(told(&f)["stage"], "ratchet_regressed");

    // A new file starts at nothing, whatever the others have.
    assert_eq!(change(&f, &python, "new.py", ONCE), Turn::Retry);
    assert_eq!(baseline(&f), [("app.py".to_owned(), 2)]);

    // A change that is no worse goes on, and once it is merged the baseline is what it left.
    // Every call opens the state anew, as after a restart.
    assert_eq!(change(&f, &python, "app.py", ONCE), Turn::Judging);
    assert_eq!(baseline(&f), [("app.py".to_owned(), 2)]);
    let mut judge = ReviewScript {
        calls: 0,
        verdict: Some(true),
    };
    assert_eq!(finish(&f, &python, CARD, &mut judge).unwrap(), Turn::Merged);
    assert_eq!(baseline(&f), [("app.py".to_owned(), 1)]);
}

#[test]
fn what_was_on_main_before_the_card_is_not_its_doing() {
    let Some(m) = Machine::new(true) else { return };
    // An undo brought two findings back above the baseline of one.
    let mut f = repository(&[("app.py", TWICE)]);
    design(&mut f, detected());
    let python = m.python();
    let counts = [(("ruff F401".to_owned(), "app.py".to_owned()), 1)].into();
    orch_store::write(&mut f.conn, |tx| {
        orch_store::gates::start_ratchet(tx, "R1", &counts, 1.0)
    })
    .unwrap();
    let same = "import os  # F401\nimport re  # F401\nx = 1\n";
    assert_eq!(change(&f, &python, "app.py", same), Turn::Judging);
    assert_eq!(baseline(&f), [("app.py".to_owned(), 1)]);
}

/// The engine asks for `ruff` by another name, so that one of this machine is never found.
const LINT: &str = "lint-here";

fn under_another_name(f: &Registered) {
    let changed = f.conn.execute(
        "UPDATE blueprints SET contracts_json = replace(contracts_json, '[\"ruff\",', ?)",
        [format!("[\"{LINT}\",")],
    );
    assert_eq!(changed.unwrap(), 1);
    let stored: String = f
        .conn
        .query_row("SELECT contracts_json FROM blueprints", [], |r| r.get(0))
        .unwrap();
    assert!(stored.contains(LINT), "{stored}");
}

const NOT_RUN: &str = "The lint check did not run";

#[test]
fn a_judge_hears_of_the_last_check_and_not_of_one_before_it() {
    let Some(m) = Machine::new(true) else { return };
    let mut f = repository(&[("app.py", "x = 1\n")]);
    design(&mut f, detected());
    under_another_name(&f);
    let here = m.dir.path().join(LINT);
    fs::rename(m.dir.path().join("ruff"), &here).unwrap();
    let python = m.python();
    assert_eq!(change(&f, &python, "app.py", "x = 2\n"), Turn::Judging);
    assert_eq!(report(&f)["ran"], serde_json::json!(["nonexec", "lint"]));
    // The tool goes, and another policy asks for the check again before the judge starts.
    fs::remove_file(here).unwrap();
    apply_policy(&f.conn, "[memory]\nmode='normal'\n", 2);
    let mut judge = Hears(String::new());
    assert_eq!(
        finish(&f, &python, CARD, &mut judge).unwrap(),
        Turn::Checking
    );
    let again = check_local(&f.paths, "R1", CARD, &attempt(&f, CARD), &python);
    assert_eq!(again.unwrap(), Turn::Judging);
    let _ = finish(&f, &python, CARD, &mut judge);
    assert!(judge.0.contains(NOT_RUN), "{}", judge.0);
    assert!(!judge.0.contains("Guardrail checks passed"), "{}", judge.0);
}

/// Passes each change, and keeps what it was told. Main moves while it reads the first.
struct Passes {
    newer: String,
    heard: Vec<String>,
}

impl orch_engine::manager::ports::LiveJudge for Passes {
    fn try_judge(&mut self, job: Review<'_>, summary: &str) -> Result<Verdict, WorkerFailure> {
        if self.heard.is_empty() {
            job.git.set_ref(MAIN, &self.newer).unwrap();
        }
        self.heard.push(summary.to_owned());
        Ok(Verdict::new(VerdictValue::Pass, Some("other-model".into())))
    }
}

#[test]
fn the_judge_of_a_change_that_was_joined_with_main_hears_what_its_check_only_told() {
    let Some(m) = Machine::new(false) else { return };
    let mut card = chore(CARD);
    card.owns_paths = vec!["app.py".into()];
    card.context_files = vec!["shared.txt".into()];
    let mut f = Registered::with_card(card);
    add_to_main(&f, &[("shared.txt", "original\n"), ("app.py", "x = 1\n")]);
    f.conn
        .execute("UPDATE r2_places SET preflight_ok = 0", [])
        .unwrap();
    design(&mut f, detected());
    under_another_name(&f);
    let python = m.python();
    assert_eq!(change(&f, &python, "app.py", "x = 2\n"), Turn::Judging);
    let before = f.git.rev_parse(MAIN).unwrap();
    add_to_main(&f, &[("shared.txt", "parallel\n")]);
    let newer = f.git.rev_parse(MAIN).unwrap();
    f.git.set_ref(MAIN, &before).unwrap();
    let mut judge = Passes {
        newer,
        heard: Vec::new(),
    };
    assert_eq!(
        finish(&f, &python, CARD, &mut judge).unwrap(),
        Turn::Judging
    );
    assert_eq!(finish(&f, &python, CARD, &mut judge).unwrap(), Turn::Merged);
    let [first, second] = &judge.heard[..] else {
        panic!("{:?}", judge.heard);
    };
    assert!(first.contains(NOT_RUN), "{first}");
    assert!(!first.contains("before it was joined"), "{first}");
    assert!(second.contains(NOT_RUN), "{second}");
    assert!(
        second.contains("before it was joined with main"),
        "{second}"
    );
}

/// A later goal took in what a person committed, and the older one runs again after an undo.
#[test]
fn a_card_of_a_new_project_is_not_blamed_for_what_a_person_brought_to_main() {
    let Some(m) = Machine::new(true) else { return };
    let mut f = repository(&[("tools.py", ONCE), ("app.py", "x = 1\n")]);
    design(&mut f, seeded(Guardrails::Strict));
    let python = m.python();
    assert_eq!(change(&f, &python, "app.py", TWICE), Turn::Retry);
    let check = told(&f);
    assert_eq!(check["stage"], "unused", "{check}");
    let detail = check["detail"].as_str().unwrap();
    for place in ["app.py:1 ruff F401", "app.py:2 ruff F401"] {
        assert!(detail.contains(place), "{detail}");
    }
    assert!(!detail.contains("tools.py"), "{detail}");
    assert_eq!(said(&f).args["count"], orch_contract::Scalar::Int(2));
    assert_eq!(change(&f, &python, "app.py", "x = 2\n"), Turn::Judging);
}
