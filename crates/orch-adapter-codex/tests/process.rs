//! Only a locally compiled Rust fake is executed. No user login is required or opened.
use orch_adapter_codex::{Failure, LaunchSpec, LoginLease, Role};
use std::{
    fs::{self, File, Permissions},
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};
use tempfile::{TempDir, tempdir};

struct Fixture {
    _root: TempDir,
    cli: PathBuf,
    work: PathBuf,
    login: PathBuf,
}

const TIME: Duration = Duration::from_secs(5);

impl Fixture {
    fn new() -> Self {
        let root = tempdir().unwrap();
        let cli = root.path().join("synthetic-worker");
        let work = root.path().join("example repo");
        let login = root.path().join("test seat");
        fs::create_dir(&work).unwrap();
        fs::create_dir(&login).unwrap();
        fs::set_permissions(&login, Permissions::from_mode(0o700)).unwrap();
        assert!(
            Command::new("rustc")
                .args(["--edition=2024", "tests/fixtures/fake.rs", "-o"])
                .arg(&cli)
                .status()
                .unwrap()
                .success()
        );
        Self {
            _root: root,
            cli,
            login,
            work,
        }
    }

    fn spec(&self) -> LaunchSpec<'_> {
        LaunchSpec {
            executable: &self.cli,
            login_home: &self.login,
            workdir: &self.work,
            role: Role::WorkspaceWrite,
            model: "test-model",
            effort: "high",
        }
    }
}

#[test]
fn reservation_pins_the_registered_directory_before_any_config_write() {
    let f = Fixture::new();
    let meta = f.login.metadata().unwrap();
    let identity = (meta.dev(), meta.ino());
    let reserve = || LoginLease::try_reserve(&f.login, identity);
    let lease = reserve().unwrap();
    let old = f.login.with_extension("old");
    fs::rename(&f.login, &old).unwrap();
    fs::create_dir(&f.login).unwrap();
    fs::set_permissions(&f.login, Permissions::from_mode(0o700)).unwrap();
    // Changing the path before admission or before launching must fail closed.
    assert!(matches!(reserve(), Err(Failure::InvalidHome)));
    let result = f
        .spec()
        .run_reserved(lease, "build", TIME, |_| panic!("worker started"));
    assert_eq!(result.err().unwrap().reason, Failure::InvalidHome);
    assert!(!f.login.join("config.toml").exists());
    assert!(!old.join("config.toml").exists());
    File::open(old).unwrap().try_lock().unwrap();
}

#[test]
fn a_reserved_home_stays_locked_until_the_fake_worker_finishes() {
    let f = Fixture::new();
    let meta = f.login.metadata().unwrap();
    let reserve = || LoginLease::try_reserve(&f.login, (meta.dev(), meta.ino()));
    let spec = f.spec();
    let lease = reserve().unwrap();
    assert_eq!(spec.check_login(TIME), Err(Failure::HomeBusy));
    assert!(!f.login.join("config.toml").exists());
    let mut observed = false;
    let result = spec
        .run_reserved(lease, "build", TIME, |_| {
            assert!(matches!(reserve(), Err(Failure::HomeBusy)));
            observed = true;
        })
        .unwrap();
    assert!(observed);
    assert_eq!(result.usage.unwrap().input, 12);
    fs::write(f.login.join("other-route"), "").unwrap();
    let rejected = spec.run_reserved(reserve().unwrap(), "build", TIME, |_| {
        panic!("worker started")
    });
    assert_eq!(rejected.err().unwrap().reason, Failure::LoginRequired);
    assert!(reserve().is_ok());
}

#[test]
fn harness_runs_the_same_fake_with_one_shot_stdin_and_a_shared_lease() {
    use orch_adapter_codex::CodexAdapter;
    use orch_harness::{Credential, EventBody, Role as WorkerRole, WorkerAdapter};
    use std::{io::Write, process::Stdio};

    let f = Fixture::new();
    let adapter: &dyn WorkerAdapter = &CodexAdapter;
    let home = tempdir().unwrap();
    let git_config = home.path().join("gitconfig");
    fs::write(&git_config, "").unwrap();
    // The standalone preflight provisions the same managed config the engine checks.
    f.spec().check_login(TIME).unwrap();
    // Simulate a concurrent fork retaining the directory descriptor past the next launch.
    let mut inherited = Vec::new();
    for (role, prompt) in [(WorkerRole::R0, "judge"), (WorkerRole::R1, "build\n한글")] {
        let mut spec = orch_harness::LaunchSpec::new(
            role,
            &f.cli,
            &f.work,
            "test-model",
            Credential {
                kind: CodexAdapter::CREDENTIAL_KIND.into(),
                value: None,
            },
        );
        spec.home = home.path().to_owned();
        spec.tmpdir = spec.home.clone();
        spec.git_config_global = git_config.clone();
        spec.login_home = Some(f.login.clone());
        spec.prompt = Some(prompt.into());
        spec.effort = Some("high".into());
        let launch = adapter.build_launch(&spec).unwrap();
        let lease = File::open(launch.home_lock.as_ref().unwrap()).unwrap();
        lease.try_lock().unwrap();
        inherited.push(lease.try_clone().unwrap());
        assert_eq!(f.spec().check_login(TIME), Err(Failure::HomeBusy));
        assert!(adapter.precheck(&launch).is_empty());
        for path in &launch.home_files {
            let content = match fs::read_to_string(path) {
                Ok(text) => Some(text),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => panic!("{e}"),
            };
            assert!(
                adapter
                    .check_home_file(&launch, path, content.as_deref())
                    .is_empty()
            );
        }
        let mut worker = Command::new(&launch.argv[0])
            .args(&launch.argv[1..])
            .current_dir(&launch.cwd)
            .env_clear()
            .envs(&launch.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        worker
            .stdin
            .take()
            .unwrap()
            .write_all(spec.prompt.as_ref().unwrap().as_bytes())
            .unwrap();
        let output = worker.wait_with_output().unwrap();
        assert!(output.status.success());
        let events: Vec<_> = std::str::from_utf8(&output.stdout)
            .unwrap()
            .lines()
            .flat_map(|line| adapter.parse_stdout_line(line))
            .map(|event| event.body)
            .collect();
        let [
            EventBody::Init(init),
            EventBody::Text(text),
            EventBody::Result(result),
        ] = events.as_slice()
        else {
            panic!("unexpected event sequence")
        };
        assert!(adapter.check_init(init, &launch).is_empty());
        assert!(text.text.contains("UsageLimitReached"));
        assert!(!result.is_error);
        assert_eq!(result.usage.unwrap().input_tokens, 12);
        // Match LoginLease::drop even when another process holds a duplicate descriptor.
        lease.unlock().unwrap();
    }
    drop(inherited);
    for name in ["AGENTS.md", "AGENTS.override.md"] {
        let path = f.login.join(name);
        fs::write(&path, "unexpected instructions").unwrap();
        assert_eq!(f.spec().check_login(TIME), Err(Failure::InvalidHome));
        fs::remove_file(path).unwrap();
    }
}

#[test]
fn only_the_worker_is_observed_and_its_pid_is_still_reserved_on_release() {
    use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};
    use std::cell::Cell;

    struct Observation<'a>(Pid, &'a Cell<bool>);

    impl Drop for Observation<'_> {
        fn drop(&mut self) {
            let flags = WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT | WaitIdOptions::EXITED;
            let result = loop {
                match waitid(WaitId::Pid(self.0), flags) {
                    Err(rustix::io::Errno::INTR) => continue,
                    result => break result,
                }
            };
            // Both a running child and an unreaped exit still belong to us.
            self.1.set(result.is_ok());
        }
    }

    let f = Fixture::new();
    let spec = f.spec();
    fs::write(f.login.join("other-route"), "").unwrap();
    let rejected = spec.run_observed("build", TIME, |_| panic!("observed a login probe"));
    assert_eq!(rejected.err().unwrap().reason, Failure::LoginRequired);
    fs::remove_file(f.login.join("other-route")).unwrap();
    assert!(spec.run_observed("build", TIME, |_| None::<()>).is_ok());
    for (mode, expected) in [
        ("build\n한글", None),
        ("malformed", Some(Failure::MalformedOutput)),
        ("auth", Some(Failure::LoginRequired)),
        // The live worker is killed on a periodic configuration check.
        ("drift-silent", Some(Failure::Drift)),
    ] {
        let released = Cell::new(false);
        let result = spec.run_observed(mode, TIME, |pid| {
            Observation(Pid::from_raw(pid.try_into().unwrap()).unwrap(), &released)
        });
        assert_eq!(result.err().map(|e| e.reason), expected, "{mode}");
        assert!(released.get(), "{mode}");
    }
}

#[test]
fn worker_and_read_only_roles_use_stdin_and_rollout_accounting() {
    let f = Fixture::new();
    for (role, prompt) in [
        (Role::WorkspaceWrite, "build\n한글"),
        (Role::ReadOnly, "judge"),
    ] {
        let spec = LaunchSpec { role, ..f.spec() };
        let report = spec.run(prompt, TIME).unwrap();
        assert!(!report.rollout_reports_chatgpt);
        assert_eq!(report.text, "완료 · UsageLimitReached");
        assert_eq!(report.usage.unwrap().input, 12);
        let usage = report.rollout_usage.unwrap();
        assert_eq!(
            (usage.input, usage.cached_input, usage.output),
            (340, 100, 25)
        );
        assert_eq!(usage.reasoning_output, Some(8));
        assert_eq!(report.limits.len(), 1);
        assert_eq!(report.limits[0].used_percent, 45.5);
        assert_eq!(report.limits[0].window_minutes, 300);
        assert_eq!(report.limits[0].resets_at, Some(1_900_000_000));
    }
    let meta = f.login.join("config.toml").metadata().unwrap();
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
}

#[test]
fn preflight_rejects_unmanaged_settings_busy_seats_and_unsafe_paths() {
    let f = Fixture::new();
    let spec = f.spec();
    let config = f.login.join("config.toml");
    let seat = File::open(&f.login).unwrap();
    seat.try_lock().unwrap();
    // A parallel worker can inherit a duplicate until it calls exec.
    let inherited = seat.try_clone().unwrap();
    assert_eq!(spec.check_login(TIME), Err(Failure::HomeBusy));
    seat.unlock().unwrap();
    drop(seat);
    assert!(!config.exists());
    let other = f.work.join("do-not-overwrite");
    fs::write(&other, "unchanged").unwrap();
    symlink(&other, &config).unwrap();
    assert_eq!(spec.check_login(TIME), Err(Failure::Drift));
    drop(inherited);
    assert_eq!(fs::read_to_string(&other).unwrap(), "unchanged");
    fs::remove_file(&config).unwrap();
    fs::write(&config, "service_tier = \"fast\"").unwrap();
    assert_eq!(spec.check_login(TIME), Err(Failure::Drift));
    assert_eq!(
        fs::read_to_string(&config).unwrap(),
        "service_tier = \"fast\""
    );
    fs::remove_file(&config).unwrap();
    fs::set_permissions(&f.login, Permissions::from_mode(0o755)).unwrap();
    assert_eq!(spec.check_login(TIME), Err(Failure::InvalidHome));
    for invalid in [
        LaunchSpec {
            model: "--remote",
            ..f.spec()
        },
        LaunchSpec {
            effort: "high\nother=1",
            ..f.spec()
        },
        LaunchSpec {
            workdir: &f.login,
            ..f.spec()
        },
        LaunchSpec {
            executable: Path::new("codex"),
            ..f.spec()
        },
    ] {
        assert_eq!(invalid.check_login(TIME), Err(Failure::InvalidLaunch));
    }
}

#[test]
fn rejects_drift_missing_evidence_and_nonzero_exits_without_disclosing_output() {
    let f = Fixture::new();
    let spec = f.spec();
    fs::write(f.login.join("other-route"), "").unwrap();
    assert_eq!(spec.run("build", TIME).err(), Some(Failure::LoginRequired));
    fs::remove_file(f.login.join("other-route")).unwrap();
    for (mode, expected) in [
        ("missing", Failure::Drift),
        ("limit", Failure::LimitReached),
        ("auth", Failure::LoginRequired),
        ("malformed", Failure::MalformedOutput),
        ("provider", Failure::Drift),
        ("model", Failure::Drift),
        ("api", Failure::Drift),
        ("tier", Failure::Drift),
        ("terminal", Failure::Transient),
        ("incomplete", Failure::MalformedOutput),
        ("failed", Failure::TaskFailed),
        ("drift", Failure::Drift),
    ] {
        assert_eq!(spec.run(mode, TIME).err(), Some(expected), "{mode}");
    }
}

#[test]
fn login_cannot_redirect_the_worker_to_a_replacement_program_or_workdir() {
    let f = Fixture::new();
    for change in ["replace-program", "replace-workdir"] {
        fs::write(f.login.join("probe-change"), change).unwrap();
        assert_eq!(
            f.spec().run("build", TIME).err(),
            Some(Failure::Drift),
            "{change}"
        );
        assert!(!f.login.join("worker-ran").exists());
        File::open(&f.login).unwrap().try_lock().unwrap();
    }
}

#[test]
fn login_requires_consistent_route_evidence_from_both_streams() {
    let f = Fixture::new();
    let change = f.login.join("probe-change");
    fs::write(&change, "both").unwrap();
    assert_eq!(f.spec().check_login(TIME), Ok(()));
    fs::write(&change, "conflict").unwrap();
    assert_eq!(
        f.spec().run("build", TIME).err(),
        Some(Failure::LoginRequired)
    );
    assert!(!f.login.join("worker-ran").exists());
}

#[test]
fn a_success_line_does_not_end_the_login_probe_early() {
    let f = Fixture::new();
    fs::write(f.login.join("probe-change"), "change-after-output").unwrap();
    assert_eq!(f.spec().run("build", TIME).err(), Some(Failure::Drift));
    assert!(!f.login.join("worker-ran").exists());
    File::open(&f.login).unwrap().try_lock().unwrap();
}

#[test]
fn login_failure_cannot_hide_a_configuration_change() {
    let f = Fixture::new();
    fs::write(f.login.join("probe-change"), "reject-after-change").unwrap();
    assert_eq!(f.spec().check_login(TIME), Err(Failure::Drift));
    File::open(&f.login).unwrap().try_lock().unwrap();
    assert_eq!(
        fs::read(f.login.join("config.toml")).unwrap(),
        b"# changed during login"
    );
}

#[test]
fn login_that_hangs_after_changing_configuration_is_stopped() {
    let f = Fixture::new();
    fs::write(f.login.join("probe-change"), "hang-after-change").unwrap();
    assert_eq!(f.spec().run("build", TIME).err(), Some(Failure::Drift));
    assert!(!f.login.join("worker-ran").exists());
    File::open(&f.login).unwrap().try_lock().unwrap();
}

#[test]
fn config_drift_stops_a_silent_worker() {
    check_running_config_drift("drift-silent");
}

#[test]
fn config_drift_stops_a_worker_with_continuous_stdout() {
    check_running_config_drift("drift-stdout");
}

fn check_running_config_drift(mode: &str) {
    let f = Fixture::new();
    assert_eq!(f.spec().run(mode, TIME).err(), Some(Failure::Drift));
    let seat = File::open(&f.login).unwrap();
    seat.try_lock().unwrap();
    assert_eq!(fs::read(f.login.join("config.toml")).unwrap(), b"# changed");
}

#[test]
fn late_route_drift_stops_the_worker_before_exit_and_releases_the_seat() {
    let f = Fixture::new();
    for mode in ["late-api", "late-api-diagnostics"] {
        assert_eq!(
            f.spec().run(mode, TIME).err(),
            Some(Failure::Drift),
            "{mode}"
        );
        assert_eq!(f.spec().check_login(TIME), Ok(()));
    }
}

#[test]
fn applied_thread_tier_is_checked_even_when_turn_context_omits_it() {
    let f = Fixture::new();
    let spec = f.spec();
    let report = spec.run("thread-default", TIME).unwrap();
    assert!(!report.rollout_reports_chatgpt);
    assert_eq!(spec.run("thread-fast", TIME).err(), Some(Failure::Drift));
    assert_eq!(
        spec.run("thread-malformed", TIME).err(),
        Some(Failure::MalformedOutput)
    );
}

#[test]
fn retry_notifications_do_not_override_a_completed_turn() {
    let f = Fixture::new();
    assert!(f.spec().run("retry", TIME).is_ok());
}

#[test]
fn final_diagnostics_can_explain_an_unfinished_reconnect() {
    let f = Fixture::new();
    for (mode, expected) in [
        ("retry-auth", Failure::LoginRequired),
        ("retry-limit", Failure::LimitReached),
        ("retry-other", Failure::Transient),
        ("retry-old-limit", Failure::Transient),
        ("retry-limit-then-auth", Failure::LoginRequired),
        ("retry-terminal", Failure::Transient),
    ] {
        assert_eq!(f.spec().run(mode, TIME).err(), Some(expected), "{mode}");
    }
}

#[test]
fn a_refusal_preserves_only_observations_from_a_verified_session() {
    let f = Fixture::new();
    let failure = f
        .spec()
        .run_with_limits("limit-observed", TIME)
        .err()
        .unwrap();
    assert_eq!(failure.reason, Failure::LimitReached);
    assert!(!failure.rollout_reports_chatgpt);
    assert_eq!(failure.limits.len(), 1);
    let window = &failure.limits[0];
    assert_eq!(window.window_minutes, 300);
    assert_eq!(window.used_percent, 100.0);
    assert_eq!(window.resets_at, Some(1_900_000_000));
    let transient = f.spec().run_with_limits("terminal", TIME).err().unwrap();
    assert_eq!(transient.reason, Failure::Transient);
    assert_eq!(transient.limits[0].used_percent, 45.5);
    for (mode, reason) in [
        ("limit", Failure::LimitReached),
        ("limit-no-context", Failure::LimitReached),
        ("api", Failure::Drift),
        ("failed", Failure::TaskFailed),
    ] {
        let error = f.spec().run_with_limits(mode, TIME).err().unwrap();
        assert_eq!(error.reason, reason, "{mode}");
        assert!(error.limits.is_empty(), "{mode}");
        assert!(!error.rollout_reports_chatgpt, "{mode}");
    }
}

#[test]
fn partial_telemetry_never_fabricates_a_window_or_loses_a_valid_turn() {
    let f = Fixture::new();
    let report = f.spec().run("partial", TIME).unwrap();
    assert!(report.rollout_reports_chatgpt);
    assert_eq!(report.limits.len(), 1);
    assert_eq!(report.limits[0].window_minutes, 10080);
    assert_eq!(report.limits[0].used_percent, 100.0);
}

#[test]
fn successful_worker_drains_verbose_logs_and_cleans_up_descendants() {
    let f = Fixture::new();
    for prompt in ["verbose", "background"] {
        assert_eq!(
            f.spec().run(prompt, TIME).unwrap().text,
            "완료 · UsageLimitReached"
        );
    }
}

#[test]
fn timeout_releases_the_login_seat() {
    let f = Fixture::new();
    assert_eq!(
        f.spec().run("timeout", Duration::from_millis(800)).err(),
        Some(Failure::Timeout)
    );
    assert_eq!(f.spec().check_login(TIME), Ok(()));
}
