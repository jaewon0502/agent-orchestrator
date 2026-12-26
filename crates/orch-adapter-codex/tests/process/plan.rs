//! A planning turn: read-only like a reviewer, with a schema like a worker. The fake checks
//! the whole command line, the schema file and its modes before it answers.
use super::schema::{SCHEMA, assert_cleaned, expect_prompt};
use super::{Fixture, TIME, observe};
use orch_adapter_codex::{
    Cancel, Failure, LaunchSpec, PlanTurn, Report, Role, RunFailure, Stop, UntrustedText,
};
use std::{cell::Cell, fs, time::Duration};

fn planner() -> Fixture {
    let f = Fixture::new();
    fs::write(f.login.join("expect-plan"), "").unwrap();
    f
}

fn read_only(f: &Fixture) -> LaunchSpec<'_> {
    LaunchSpec {
        role: Role::ReadOnly,
        ..f.spec()
    }
}

fn ask(
    f: &Fixture,
    prompt: &str,
    schema: &str,
    cancel: &Cancel,
) -> Result<Report<UntrustedText>, RunFailure> {
    expect_prompt(f, prompt);
    let released = Cell::new(false);
    let result = read_only(f).run_reserved_plan(
        f.reserve().unwrap(),
        PlanTurn { prompt, schema },
        TIME,
        cancel,
        Stop::default(),
        observe(f, &released),
    );
    assert!(released.get(), "{prompt}");
    result
}

#[test]
fn a_plan_is_read_only_and_answers_the_schema() {
    let f = planner();
    let report = ask(&f, "Plan the goal\n둘째 줄", SCHEMA, &Cancel::new()).unwrap();
    assert_eq!(report.text.as_untrusted(), r#"{"status":"done"}"#);
    assert_eq!(report.usage.unwrap().input, 12);
    assert_eq!(report.limits[0].used_percent, 45.5);
    assert_cleaned(&f);
    assert_eq!(fs::read_dir(&f.work).unwrap().count(), 0);
}

#[test]
fn a_schema_that_is_no_inline_object_or_a_writing_role_starts_nothing() {
    let f = planner();
    let refused = |spec: &LaunchSpec<'_>, schema: &str| {
        let result = spec.run_reserved_plan(
            f.reserve().unwrap(),
            PlanTurn {
                prompt: "unused",
                schema,
            },
            TIME,
            &Cancel::new(),
            Stop::default(),
            |_| panic!("a CLI started"),
        );
        assert_eq!(result.err().unwrap().reason, Failure::InvalidLaunch);
    };
    for schema in ["", "{", "[]", "null", "{} {}", "schema.json", "/tmp/a.json"] {
        refused(&read_only(&f), schema);
    }
    refused(&f.spec(), SCHEMA);
    assert!(!f.login.join("config.toml").exists());
    assert!(f.reserve().is_ok());
}

#[test]
fn a_plan_that_ran_with_write_access_is_refused() {
    let f = planner();
    let refused = ask(&f, "wrote", SCHEMA, &Cancel::new()).err().unwrap();
    assert_eq!(refused.reason, Failure::Drift);
    assert_cleaned(&f);
}

#[test]
fn a_cancelled_plan_is_interrupted_and_leaves_no_schema() {
    let f = planner();
    let cancel = Cancel::new();
    let result = std::thread::scope(|scope| {
        scope.spawn(|| {
            let start = std::time::Instant::now();
            while !f.login.join("armed").exists() && start.elapsed() < TIME {
                std::thread::sleep(Duration::from_millis(10));
            }
            cancel.cancel();
        });
        ask(&f, "graceful", SCHEMA, &cancel)
    });
    assert_eq!(result.err().unwrap().reason, Failure::Timeout);
    assert!(f.login.join("interrupted").exists());
    assert_cleaned(&f);

    // Cancelled before it started: neither the probe nor the planner runs.
    fs::remove_file(f.login.join("probe-ran")).unwrap();
    let result = read_only(&f).run_reserved_plan(
        f.reserve().unwrap(),
        PlanTurn {
            prompt: "unused",
            schema: SCHEMA,
        },
        TIME,
        &cancel,
        Stop::default(),
        |_| panic!("a CLI started"),
    );
    assert_eq!(result.err().unwrap().reason, Failure::Timeout);
    assert!(!f.login.join("probe-ran").exists());
    assert!(f.reserve().is_ok());
}

#[test]
fn a_reviewer_on_the_same_seat_still_gets_no_schema() {
    let f = planner();
    ask(&f, "Plan the goal", SCHEMA, &Cancel::new()).unwrap();
    for marker in [
        "expect-plan",
        "expect-prompt",
        "schema-path",
        "schema-ready",
    ] {
        fs::remove_file(f.login.join(marker)).unwrap();
    }
    let report = read_only(&f)
        .run_reserved_controlled(
            f.reserve().unwrap(),
            "judge",
            TIME,
            &Cancel::new(),
            Stop::default(),
            |_| (),
        )
        .unwrap();
    // The fake answers a schema with JSON and everything else with this text.
    assert_eq!(report.text.as_untrusted(), "완료 · UsageLimitReached");
}
