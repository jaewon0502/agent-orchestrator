//! Exercise the reserved manager path against the same synthetic executable as
//! the standalone runner. The child checks modes and argv while the files exist.
use super::{Fixture, TIME, observe, warmed};
use orch_adapter_codex::{Failure, LaunchSpec, Report, Role};
use rustix::process::{Signal, kill_process_group};
use std::{
    cell::Cell,
    fs,
    path::PathBuf,
    time::{Duration, Instant},
};

pub(super) const SCHEMA: &str = r#"
{
    "additionalProperties": false,
    "properties": {"status": {"enum": ["done", "blocked"], "type": "string"}},
    "required": ["status"],
    "type": "object"
}
"#;

pub(super) fn expect_prompt(f: &Fixture, prompt: &str) {
    fs::write(f.login.join("expect-prompt"), prompt).unwrap();
}

pub(super) fn assert_cleaned(f: &Fixture) -> PathBuf {
    assert!(f.login.join("schema-ready").exists());
    let schema = PathBuf::from(fs::read_to_string(f.login.join("schema-path")).unwrap());
    assert!(!schema.try_exists().unwrap());
    assert!(!schema.parent().unwrap().try_exists().unwrap());
    assert!(f.reserve().is_ok());
    schema
}

#[test]
fn private_schema_survives_the_turn_and_each_invocation_gets_a_new_directory() {
    let f = warmed();
    let prompt = "run once\nwith a second line\n";
    expect_prompt(&f, prompt);
    let config = f.login.join("config.toml");
    let original = fs::read(&config).unwrap();
    let mut previous = None;
    for _ in 0..2 {
        let released = Cell::new(false);
        let result: Report = f
            .spec()
            .run_reserved_worker(
                f.reserve().unwrap(),
                prompt,
                TIME,
                SCHEMA,
                observe(&f, &released),
            )
            .unwrap();
        let text: String = result.text;
        assert_eq!(text, r#"{"status":"done"}"#);
        assert_eq!(result.usage.unwrap().input, 12);
        assert_eq!(result.rollout_usage.unwrap().input, 340);
        assert_eq!(result.limits[0].used_percent, 45.5);
        assert!(released.get());
        assert!(f.login.join("probe-ran").exists());
        assert!(f.login.join("prompt-eof").exists());
        let path = assert_cleaned(&f);
        assert!(previous.as_ref() != Some(&path));
        previous = Some(path);
        assert_eq!(fs::read(&config).unwrap(), original);
        assert_eq!(fs::read_dir(&f.work).unwrap().count(), 0);
    }
    // The original standalone command remains available without a schema.
    fs::remove_file(f.login.join("expect-prompt")).unwrap();
    let plain = f
        .spec()
        .run_reserved(f.reserve().unwrap(), "build", TIME, |_| ())
        .unwrap();
    assert!(plain.text.contains("UsageLimitReached"));
}

#[test]
fn refuse_paths_non_objects_and_read_only_before_config_or_probe() {
    let f = Fixture::new();
    expect_prompt(&f, "unused");
    let caller = f.work.join("schema.json");
    fs::write(&caller, SCHEMA).unwrap();
    for schema in [
        caller.to_str().unwrap(),
        "schema.json",
        r#""schema.json""#,
        "[]",
        "null",
        "true",
        "42",
        "{",
        "",
        "{} {}",
    ] {
        let result =
            f.spec()
                .run_reserved_worker(f.reserve().unwrap(), "unused", TIME, schema, |_| {
                    panic!("unexpected worker")
                });
        assert_eq!(result.err().unwrap().reason, Failure::InvalidLaunch);
    }
    let readonly = LaunchSpec {
        role: Role::ReadOnly,
        ..f.spec()
    };
    let result = readonly.run_reserved_worker(f.reserve().unwrap(), "unused", TIME, SCHEMA, |_| {
        panic!("unexpected reviewer")
    });
    assert_eq!(result.err().unwrap().reason, Failure::InvalidLaunch);
    let expired = f.spec().run_reserved_worker(
        f.reserve().unwrap(),
        "unused",
        Duration::ZERO,
        SCHEMA,
        |_| panic!("expired"),
    );
    assert_eq!(expired.err().unwrap().reason, Failure::Timeout);
    assert!(f.reserve().is_ok());
    assert!(!f.login.join("config.toml").exists());
    assert!(!f.login.join("probe-ran").exists());
    assert_eq!(fs::read_to_string(caller).unwrap(), SCHEMA);
}

#[test]
fn refuse_a_different_seat_or_changed_configuration_before_execution() {
    let f = Fixture::new();
    let other = Fixture::new();
    expect_prompt(&f, "unused");
    let spec = f.spec();
    let result = spec.run_reserved_worker(other.reserve().unwrap(), "unused", TIME, SCHEMA, |_| {
        panic!("wrong seat")
    });
    assert_eq!(result.err().unwrap().reason, Failure::InvalidHome);
    assert!(other.reserve().is_ok());
    assert!(!f.login.join("config.toml").exists());
    let config = f.login.join("config.toml");
    fs::write(&config, "existing personal settings").unwrap();
    let result = spec.run_reserved_worker(f.reserve().unwrap(), "unused", TIME, SCHEMA, |_| {
        panic!("changed settings")
    });
    assert_eq!(result.err().unwrap().reason, Failure::Drift);
    assert_eq!(
        fs::read_to_string(config).unwrap(),
        "existing personal settings"
    );
    assert!(!f.login.join("probe-ran").exists());
    assert!(f.reserve().is_ok());
}

#[test]
fn a_failed_probe_never_starts_a_worker() {
    let f = Fixture::new();
    expect_prompt(&f, "unused");
    fs::write(f.login.join("other-route"), "").unwrap();
    let result = f
        .spec()
        .run_reserved_worker(f.reserve().unwrap(), "unused", TIME, SCHEMA, |_| {
            panic!("observed login")
        });
    assert_eq!(result.err().unwrap().reason, Failure::LoginRequired);
    assert!(f.login.join("probe-ran").exists());
    assert!(!f.login.join("schema-ready").exists());
    assert!(f.reserve().is_ok());
}

#[test]
fn failures_keep_verified_limit_information_and_remove_the_schema() {
    for (prompt, reason) in [
        ("malformed", Failure::MalformedOutput),
        ("limit-observed", Failure::LimitReached),
        ("web-search", Failure::Drift),
    ] {
        let f = Fixture::new();
        expect_prompt(&f, prompt);
        let released = Cell::new(false);
        let err = f
            .spec()
            .run_reserved_worker(
                f.reserve().unwrap(),
                prompt,
                TIME,
                SCHEMA,
                observe(&f, &released),
            )
            .err()
            .unwrap();
        assert_eq!(err.reason, reason);
        if reason == Failure::LimitReached {
            assert_eq!(err.limits[0].used_percent, 100.);
        }
        assert!(released.get());
        assert_cleaned(&f);
    }
}

#[test]
fn cancelling_the_observed_fake_group_before_stdin_removes_the_schema() {
    let f = Fixture::new();
    expect_prompt(&f, "never sent");
    let released = Cell::new(false);
    let result =
        f.spec()
            .run_reserved_worker(f.reserve().unwrap(), "never sent", TIME, SCHEMA, |pid| {
                let guard = observe(&f, &released)(pid);
                let start = Instant::now();
                while !f.login.join("schema-ready").exists() {
                    assert!(start.elapsed() < TIME);
                    std::thread::sleep(Duration::from_millis(5));
                }
                // The fake is waiting on stdin. Its unreaped leader still owns this group.
                kill_process_group(guard.pid, Signal::TERM).unwrap();
                guard
            });
    assert!(result.is_err());
    assert!(released.get());
    assert!(!f.login.join("prompt-eof").exists());
    assert_cleaned(&f);
}

#[test]
fn a_running_worker_is_interrupted_and_cleaned_up_at_the_deadline() {
    let f = warmed();
    expect_prompt(&f, "graceful");
    let released = Cell::new(false);
    let result = f.spec().run_reserved_worker(
        f.reserve().unwrap(),
        "graceful",
        Duration::from_millis(1500),
        SCHEMA,
        observe(&f, &released),
    );
    assert_eq!(result.err().unwrap().reason, Failure::Timeout);
    assert!(f.login.join("interrupted").exists());
    assert!(released.get());
    assert_cleaned(&f);
}
