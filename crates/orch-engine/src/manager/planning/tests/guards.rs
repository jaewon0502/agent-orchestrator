//! The guardrails of a design (DESIGN.md §25.2, §25.3): the list of screen 1, the settings the
//! seed writes, and the baseline of a repository that was there before.

use super::*;
use crate::guardrails;
use crate::manager::local::test_python;

const TOOLS: [&str; 3] = ["ruff", "mypy", "import-linter"];

/// The design of a small tool in two layers.
fn layered() -> String {
    let mut drawn: serde_json::Value = serde_json::from_str(&design("Notes")).unwrap();
    drawn["layers"] = json!(["cli", "store"]);
    drawn["skeleton"] = json!([
        {"path": "src/notes/cli", "kind": "dir", "purpose": "Commands", "layer": "cli"},
        {"path": "src/notes/store", "kind": "dir", "purpose": "Files", "layer": "store"},
    ]);
    drawn.to_string()
}

fn setting(room: &mut Room, strength: &str) -> Test {
    apply_settings(
        &mut room.db,
        &format!("[seed]\nguardrails = '{strength}'\n"),
    )
}

fn on(bp: &Blueprint) -> Vec<&str> {
    let on = bp.guardrails.iter().filter(|g| g.enabled);
    on.map(|g| g.rule_id.as_str()).collect()
}

fn installs(bp: &Blueprint) -> Vec<&str> {
    let packages = bp.contracts.environment.packages.iter();
    packages.map(|p| p.name.as_str()).collect()
}

fn checked(bp: &Blueprint) -> Vec<&str> {
    let checks = &bp.contracts.verification.checks;
    let checks = crate::manager::guards::of_design(checks);
    checks.map(|c| c.check_id.as_str()).collect()
}

fn switch(room: &mut Room, rule: &str, on: bool) -> ActionStatus {
    let params = ActionParams::BlueprintSet {
        field: format!("guardrails.{rule}.enabled"),
        value: Scalar::Bool(on),
    };
    room.send(None, params).status
}

#[test]
fn a_new_python_project_shows_its_rules_and_a_person_turns_single_ones_off() -> Test {
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    setting(&mut room, "strict")?;
    let script = Script::new(&[NO_QUESTIONS, &layered()]);
    run_until_settled(&room, &script);
    let bp = room.goal().blueprint.ok_or("no design")?;
    assert_eq!(validate_blueprint(&bp), []);
    assert_eq!(bp.layers, ["cli", "store"]);
    assert_eq!(on(&bp).len(), 7);
    assert_eq!(installs(&bp), TOOLS);
    assert_eq!(
        checked(&bp),
        [
            "lint-ruff",
            "unused-ruff",
            "typecheck-mypy",
            "import-boundary-import-linter"
        ]
    );

    // A rule that is off takes its check and its tool with it.
    let off = switch(&mut room, "py.mypy.strict", false);
    assert_eq!(off, ActionStatus::Done);
    let bp = room.goal().blueprint.ok_or("no design")?;
    assert!(!on(&bp).contains(&"py.mypy.strict"));
    assert_eq!(installs(&bp), ["ruff", "import-linter"]);
    assert!(!checked(&bp).contains(&"typecheck-mypy"));
    assert_eq!(
        switch(&mut room, "py.nothing", false),
        ActionStatus::Rejected
    );

    // The next draft and the person's own edit keep the choice.
    let ask = ActionParams::BlueprintRevise {
        text: "Shorter".into(),
    };
    assert_eq!(room.send(None, ask).status, ActionStatus::Done);
    script.say(&layered());
    run_until_settled(&room, &script);
    let redrafted = room.goal().blueprint.ok_or("no design")?;
    let (version, toml, markdown) = room.exported(None)?;
    let done = room.replaced(version, &toml, &markdown);
    assert_eq!(done.status, ActionStatus::Done);
    let edited = room.goal().blueprint.ok_or("no design")?;
    for later in [&redrafted, &edited] {
        assert_eq!(on(later), on(&bp));
        assert_eq!(later.layers, bp.layers);
        assert_eq!(installs(later).len(), 2);
        let origin = later.field_origins.get("guardrails");
        assert_eq!(origin, Some(&orch_contract::FieldOrigin::Human));
    }

    // Once the design is confirmed, neither a key nor the setting makes the goal's rules weaker.
    room.confirm();
    assert_ne!(
        switch(&mut room, "py.ruff.bugbear", false),
        ActionStatus::Done
    );
    // Its workers are told what checks their code, and can run it themselves.
    let goal = read::get_goal(&room.db, &room.goal)?.ok_or("no goal")?;
    let brief = goal_brief(&room.db, &goal, "C00001")?;
    assert!(
        brief.contains("ruff check --no-cache .; lint-imports --no-cache."),
        "{brief}"
    );
    setting(&mut room, "off")?;
    let running = room.goal().blueprint.ok_or("no design")?;
    assert_eq!(on(&running), on(&edited));
    Ok(())
}

/// A package the project needs for itself is not the tool of a rule, though it may be the same.
#[test]
fn a_tool_that_a_person_adds_as_a_package_stays_without_its_rule() -> Test {
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    setting(&mut room, "strict")?;
    run_until_settled(&room, &Script::new(&[NO_QUESTIONS, &design("Notes")]));
    let off = switch(&mut room, "py.mypy.strict", false);
    assert_eq!(off, ActionStatus::Done);
    let (version, toml, markdown) = room.exported(None)?;
    // The tools of the rules are not among the packages that a person chooses.
    assert!(!toml.contains("name = \"ruff\""), "{toml}");
    let added = toml.replace("packages = []", "packages = [{ name = \"mypy\" }]");
    let done = room.replaced(version, &added, &markdown);
    assert_eq!(done.status, ActionStatus::Done, "{done:?}");
    let bp = room.goal().blueprint.ok_or("no design")?;
    assert_eq!(installs(&bp), ["mypy", "ruff"]);
    for on in [true, false] {
        let done = switch(&mut room, "py.mypy.strict", on);
        assert_eq!(done, ActionStatus::Done);
        let bp = room.goal().blueprint.ok_or("no design")?;
        assert_eq!(installs(&bp), ["mypy", "ruff"], "{on}");
    }
    let (version, toml, markdown) = room.exported(None)?;
    assert!(toml.contains("name = \"mypy\""), "{toml}");
    let done = room.replaced(version, &toml, &markdown);
    assert_eq!(done.status, ActionStatus::Done, "{done:?}");
    let bp = room.goal().blueprint.ok_or("no design")?;
    assert_eq!(installs(&bp), ["mypy", "ruff"]);
    Ok(())
}

/// A rule that is on again is checked again, and a choice on a page that is out of date changes
/// nothing.
#[test]
fn a_rule_goes_on_again_and_an_old_page_switches_none() -> Test {
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    setting(&mut room, "strict")?;
    run_until_settled(&room, &Script::new(&[NO_QUESTIONS, &layered()]));
    let first = room.goal().blueprint.ok_or("no design")?;
    let seen = |bp: &Blueprint| BlueprintRef {
        goal_id: bp.goal_id.clone(),
        version: bp.version,
        hash: bp.hash.clone(),
    };
    let off = switch(&mut room, "py.mypy.strict", false);
    assert_eq!(off, ActionStatus::Done);
    let without = room.goal().blueprint.ok_or("no design")?;

    // The page still shows the first version, where the rule is on.
    let goal = room.goal.clone();
    let field = "guardrails.py.ruff.bugbear.enabled";
    let mut set = |expect: &BlueprintRef| {
        let change = (field, &Scalar::Bool(false));
        crate::phase0::blueprint::set_field(&mut room.db, &goal, expect, change, 50.0)
    };
    let stale = crate::phase0::blueprint::UpdateBlueprintOutcome::Stale;
    assert_eq!(set(&seen(&first)).map_err(|e| format!("{e:?}"))?, stale);
    let other = BlueprintRef {
        hash: first.hash.clone(),
        ..seen(&without)
    };
    assert_eq!(set(&other).map_err(|e| format!("{e:?}"))?, stale);
    assert_eq!(room.goal().blueprint.as_ref(), Some(&without));

    let on_again = switch(&mut room, "py.mypy.strict", true);
    assert_eq!(on_again, ActionStatus::Done);
    let bp = room.goal().blueprint.ok_or("no design")?;
    assert_eq!(bp.guardrails, first.guardrails);
    assert_eq!(
        (installs(&bp), checked(&bp)),
        (installs(&first), checked(&first))
    );
    assert_eq!(validate_blueprint(&bp), []);
    Ok(())
}

#[test]
fn the_setting_and_the_playbook_say_how_strong_the_rules_of_a_new_project_are() -> Test {
    for (strength, rules, warns) in [("strict", 6, 0), ("light", 6, 1), ("off", 0, 0)] {
        let mut room = Room::new(ApprovalMode::ReviewImportant)?;
        setting(&mut room, strength)?;
        run_until_settled(&room, &Script::new(&[NO_QUESTIONS, &design("Notes")]));
        let bp = room.goal().blueprint.ok_or("no design")?;
        assert_eq!(on(&bp).len(), rules, "{strength}");
        let light = |bp: &Blueprint| {
            let rules = bp.guardrails.iter();
            rules.filter(|g| g.warn_until.is_some()).count()
        };
        assert_eq!(light(&bp), warns, "{strength}");
        if strength == "strict" {
            // A prototype gets the lighter ones, and loses them again with another playbook.
            for (playbook, warns) in [(PlaybookKind::Prototype, 1), (PlaybookKind::Feature, 0)] {
                let params = ActionParams::BlueprintSetPlaybook { playbook };
                assert_eq!(room.send(None, params).status, ActionStatus::Done);
                let bp = room.goal().blueprint.ok_or("no design")?;
                assert_eq!(light(&bp), warns, "{playbook:?}");
            }
        }
    }
    Ok(())
}

/// A Python whose environments get stand-ins of the tools in the place of an installation. The
/// linter finds what a line names in a comment, such as `# F401`.
struct Machine {
    _python: test_python::Python,
    dir: tempfile::TempDir,
}

impl Machine {
    fn new() -> Option<Self> {
        let python = test_python::python()?;
        let dir = tempfile::tempdir().unwrap();
        let (real, here) = (python.display(), dir.path().display());
        let linter = "import json, pathlib, re, sys\n\
             found = [{'code': c, 'filename': str(p.resolve()), 'location': {'row': n}}\n    \
             for p in sorted(pathlib.Path('.').rglob('*.py'))\n    \
             for n, line in enumerate(p.read_text().splitlines(), 1)\n    \
             for c in re.findall('# ([A-Z]+[0-9]+)', line)]\n\
             print(json.dumps(found))\nsys.exit(bool(found))\n";
        fs::write(dir.path().join("linter.py"), linter).unwrap();
        let script = |name: &str, body: String| {
            install(&dir.path().join(name), &format!("#!/bin/sh\n{body}\n"));
        };
        script("ruff", format!("exec '{real}' -I '{here}/linter.py'"));
        script("mypy", "exit 0".to_owned());
        script(
            "lint-imports",
            "echo 'Contracts: 1 kept, 0 broken.'".to_owned(),
        );
        script(
            "inner",
            format!(
                "if [ \"$1 $2\" = '-m pip' ]; then\n  cp '{here}/ruff' '{here}/mypy' \
                 '{here}/lint-imports' \"$(dirname \"$0\")\"; exit 0\nfi\nexec '{real}' \"$@\""
            ),
        );
        script(
            "python",
            format!(
                "if [ \"$1 $2\" = '-m venv' ]; then\n  mkdir -p \"$3/bin\"; \
                 cp '{here}/inner' \"$3/bin/python\"; exit 0\nfi\nexec '{real}' \"$@\""
            ),
        );
        Some(Self {
            _python: python,
            dir,
        })
    }

    fn python(&self) -> PathBuf {
        self.dir.path().join("python")
    }
}

#[test]
fn the_seed_has_the_settings_of_its_rules_and_starts_only_when_they_find_nothing() -> Test {
    let Some(machine) = Machine::new() else {
        return Ok(());
    };
    for (purpose, clean) in [("Commands", true), ("# F821", false)] {
        let mut room = Room::new(ApprovalMode::ReviewImportant)?;
        room.python = machine.python();
        setting(&mut room, "strict")?;
        let mut drawn: serde_json::Value = serde_json::from_str(&layered())?;
        drawn["skeleton"].as_array_mut().ok_or("no list")?.push(
            json!({"path": "src/notes/main.py", "kind": "stub", "purpose": purpose, "layer": null}),
        );
        let script = Script::new(&[NO_QUESTIONS, &drawn.to_string()]);
        run_until_settled(&room, &script);
        room.confirm();
        run_until_settled(&room, &script);
        let session = room.goal().session;
        let prepared = session.prepare.ok_or("no steps")?;
        if !clean {
            assert_eq!(session.phase, GoalPhase::PrepFailed, "{prepared:?}");
            let why = prepared.failed_detail.ok_or("no cause")?;
            assert_eq!(why.key, MessageKey::PrepareDetailGuardrailFailedLint);
            let rule = Scalar::Str("py.ruff.pyflakes".into());
            assert_eq!(why.args["rule_id"], rule);
            assert_eq!(prepared.log_tail[0].text(), "src/notes/main.py:1 ruff F821");
            continue;
        }
        assert_eq!(session.phase, GoalPhase::Planning, "{prepared:?}");
        let git = crate::manager::runtime::registered(&room.paths, &room.db, "R1")?;
        let tree = git.ls_tree(&main_tree(&git).ok_or("no main")?)?;
        let text = |name: &str| -> Test<String> {
            let entry = tree.get(std::ffi::OsStr::new(name)).ok_or("no such file")?;
            Ok(git.blob_text(&entry.oid, 4096)?.text)
        };
        assert_eq!(text("requirements.txt")?, "ruff\nmypy\nimport-linter\n");
        assert!(text("ruff.toml")?.contains("\"F401\""));
        assert!(text("mypy.ini")?.contains("strict = True"));
        let layers = text(".importlinter")?;
        assert!(
            layers.ends_with("layers =\n    notes.cli\n    notes.store\n"),
            "{layers}"
        );
        text("src/notes/cli/__init__.py")?;
        let profile = v4::get_repo_profile(&room.db, "R1")?.ok_or("no profile")?;
        assert!(profile.protected_extra.contains(&"ruff.toml".to_owned()));
        assert_eq!(profile.guardrail_tools[1]["strict"], json!(null));
        assert_eq!(profile.verification["ratchet"], json!(null));
    }
    Ok(())
}

#[test]
fn what_an_existing_repository_does_wrong_is_counted_once_and_a_missing_tool_is_told() -> Test {
    let Some(machine) = Machine::new() else {
        return Ok(());
    };
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    room.python = machine.python();
    room.speaks(&["python"])?;
    let source = existing(&room)?;
    fs::write(
        source.join("notes.py"),
        "import os  # F401\nimport re  # F401\n",
    )?;
    fs::write(source.join("ruff.toml"), "[lint]\n")?;
    git(&source, &["add", "-A"]);
    git(&source, &["commit", "-q", "-m", "Start"]);
    let script = Script::new(&[NO_QUESTIONS, &design("Notes")]);
    run_until_settled(&room, &script);
    let bp = room.goal().blueprint.ok_or("no design")?;
    assert_eq!(validate_blueprint(&bp), []);
    assert_eq!(on(&bp), ["py.ruff.lint"]);
    assert_eq!(bp.guardrails[0].origin, guardrails::DETECTED);
    // Its tools are its own to install, and its rules its own to choose.
    assert!(installs(&bp).is_empty());
    assert_eq!(
        switch(&mut room, "py.ruff.lint", false),
        ActionStatus::Rejected
    );

    room.confirm();
    run_until_settled(&room, &script);
    let counts = |db: &Connection| orch_store::gates::ratchet(db, "R1");
    let pair = ("ruff F401".to_owned(), "notes.py".to_owned());
    assert_eq!(counts(&room.db)?, [(pair.clone(), 2)].into());
    let profile = v4::get_repo_profile(&room.db, "R1")?.ok_or("no profile")?;
    assert_eq!(profile.verification["ratchet"]["counts"][0]["count"], 2);
    assert_eq!(profile.guardrail_gaps, ["typecheck", "import_boundary"]);

    // The next goal finds more, which the person put there, and a tool that is not here.
    fs::write(
        source.join("notes.py"),
        "import os  # F401\nimport re  # F401\nimport io  # F401\n",
    )?;
    fs::write(source.join(".importlinter"), "[importlinter]\n")?;
    fs::remove_file(machine.dir.path().join("lint-imports"))?;
    git(&source, &["add", "-A"]);
    git(&source, &["commit", "-q", "-m", "More"]);
    room.db
        .execute("UPDATE goals SET phase = 'done', state = 'done'", [])?;
    room.goal = room.start(ApprovalMode::ReviewImportant)?;
    room.speaks(&["python"])?;
    room.db.execute(
        "UPDATE phase0_sessions SET folder_json = json_set(folder_json, '$.kind', 'git')",
        [],
    )?;
    let script = Script::new(&[NO_QUESTIONS, &design("Notes")]);
    run_until_settled(&room, &script);
    room.confirm();
    run_until_settled(&room, &script);
    let prepared = room.goal().session.prepare.ok_or("no steps")?;
    let told = prepared.skipped_detail.ok_or("the person is not told")?;
    assert_eq!(told.key, MessageKey::StageNotRunToolMissing);
    assert_eq!(counts(&room.db)?, [(pair, 2)].into());
    Ok(())
}

impl Room {
    /// What `requirements.txt` on canonical main says, which is also what is installed.
    fn required(&self) -> Test<String> {
        let git = crate::manager::runtime::registered(&self.paths, &self.db, "R1")?;
        let tree = git.ls_tree(&main_tree(&git).ok_or("no main")?)?;
        let entry = tree
            .get(std::ffi::OsStr::new("requirements.txt"))
            .ok_or("no requirements.txt")?;
        let text = git.blob_text(&entry.oid, 4096)?.text;
        let installed = fs::read_dir(self.paths.cache().join("envs"))?
            .flatten()
            .filter(|e| e.path().join("ready").is_file())
            .any(|e| {
                let from = e.path().join("project/requirements.txt");
                fs::read_to_string(from).is_ok_and(|from| from == text)
            });
        assert!(installed, "{text}");
        Ok(text)
    }

    /// A person writes `text` to `requirements.txt` on canonical main, and accepts that main.
    fn requires(&mut self, text: &str) -> Test {
        let canonical = crate::manager::runtime::registered(&self.paths, &self.db, "R1")?;
        let dir = tempfile::tempdir()?;
        let to = dir.path().to_str().ok_or("path")?;
        git(&canonical.path, &["clone", "-q", "-b", "main", ".", to]);
        fs::write(dir.path().join("requirements.txt"), text)?;
        git(dir.path(), &["commit", "-q", "-a", "-m", "Mine"]);
        git(dir.path(), &["push", "-q", "origin", "HEAD:main"]);
        let main = Some(canonical.rev_parse("refs/heads/main")?);
        orch_store::write(&mut self.db, |tx| {
            crate::phase0::seed::remember_main(tx, "R1", &[main], 60.0)
        })?;
        Ok(())
    }

    /// Go back to the design of a prepared goal.
    fn back(&mut self) -> Test {
        assert_eq!(self.phase(), GoalPhase::Planning);
        let (id, now) = (self.goal.clone(), self.clock.now());
        session::prepare_back_to_blueprint(&mut self.db, &id, now).map_err(|e| format!("{e:?}"))?;
        Ok(())
    }

    /// Confirm the design and prepare it.
    fn prepares(&mut self, script: &Script) -> Test<String> {
        self.confirm();
        run_until_settled(self, script);
        let prepared = self.goal().session;
        assert_eq!(prepared.phase, GoalPhase::Planning, "{prepared:?}");
        self.required()
    }
}

/// A second preparation takes back what the first one wrote for a rule or a design that is not
/// so any more, and nothing that a person wrote.
#[test]
fn a_second_preparation_brings_the_packages_to_the_design_it_has() -> Test {
    let Some(machine) = Machine::new() else {
        return Ok(());
    };
    let mut room = Room::new(ApprovalMode::ReviewImportant)?;
    room.python = machine.python();
    setting(&mut room, "strict")?;
    let mut drawn: serde_json::Value = serde_json::from_str(&design("Notes"))?;
    drawn["packages"] = json!([{"name": "rich", "versions": "==13"}, {"name": "attrs"}]);
    let script = Script::new(&[NO_QUESTIONS, &drawn.to_string()]);
    run_until_settled(&room, &script);
    assert_eq!(room.prepares(&script)?, "rich==13\nattrs\nruff\nmypy\n");

    // A rule goes off, and the person asks for another version and one package less.
    room.back()?;
    let off = switch(&mut room, "py.mypy.strict", false);
    assert_eq!(off, ActionStatus::Done);
    let (version, toml, markdown) = room.exported(None)?;
    let edited = toml.replace("==13", "==14");
    let edited = edited.replace("[[packages]]\nname = \"attrs\"\n", "");
    let done = room.replaced(version, &edited, &markdown);
    assert_eq!(done.status, ActionStatus::Done, "{done:?}\n{edited}");
    assert_eq!(room.prepares(&script)?, "ruff\nrich==14\n");

    // The same design again changes nothing.
    room.back()?;
    assert_eq!(room.prepares(&script)?, "ruff\nrich==14\n");

    // What the person wrote stays, whether its rule and its package are in the design or not.
    room.requires("Ruff==0.6.9\nrich==12\nattrs==1\nmypy\n")?;
    room.back()?;
    let kept = "Ruff==0.6.9\nrich==12\nattrs==1\nmypy\n";
    assert_eq!(room.prepares(&script)?, kept);
    room.back()?;
    let rules: Vec<_> = on(&room.goal().blueprint.ok_or("no design")?)
        .into_iter()
        .map(str::to_owned)
        .collect();
    for rule in &rules {
        assert_eq!(switch(&mut room, rule, false), ActionStatus::Done);
    }
    assert_eq!(room.prepares(&script)?, kept);
    Ok(())
}
