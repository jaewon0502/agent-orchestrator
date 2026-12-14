//! The Mock refuses a broken caller or a broken scenario instead of playing it partly or
//! wrongly. Each section is one rule of the crate docs.

use orch_mock::{MockEngine, ScenarioError, scenario_dir};

// ---------------------------------------------------------------- load(name)

#[test]
fn load_takes_a_scenario_name_and_never_a_path() {
    assert!(MockEngine::load("home_running").is_ok());
    let absolute = scenario_dir().join("home_running");
    let absolute = absolute.to_str().unwrap();
    for name in [
        "../scenarios/home_running",
        "./home_running",
        absolute,
        "a/b",
        r"a\b",
        "..",
        "home_running.json",
        "",
        "home running",
        "home_running\0",
    ] {
        let err = MockEngine::load(name).err();
        assert!(
            matches!(&err, Some(ScenarioError::Read(m)) if m.contains("not a scenario name")),
            "{name:?}: {err:?}"
        );
    }
}

#[test]
fn every_scenario_file_has_a_name_load_takes() {
    for name in orch_mock::scenario_names().unwrap() {
        if let Err(ScenarioError::Read(e)) = MockEngine::load(&name) {
            panic!("{name}: {e}");
        }
    }
}
