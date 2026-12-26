//! Only a locally compiled Rust fake is executed. No user login is required or opened.
use orch_adapter_codex::{Cancel, Failure, LaunchSpec, LoginLease, Role, Stop, Usage};
use rustix::process::{Pid, WaitId, WaitIdOptions, getpgid, test_kill_process, waitid};
use std::{
    cell::Cell,
    fs::{self, File, Permissions},
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex, OnceLock, Weak},
    time::{Duration, Instant},
};
use tempfile::{TempDir, tempdir};

#[path = "process/plan.rs"]
mod plan;
#[path = "process/schema.rs"]
mod schema;

#[path = "process/live.rs"]
mod live;

/// Compile the synthetic CLI once per test binary.
fn compiled_fake() -> &'static Path {
    static FAKE: OnceLock<PathBuf> = OnceLock::new();
    FAKE.get_or_init(|| {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"));
        let out = dir.join("orch-adapter-codex-fake");
        let staging = dir.join(format!("orch-adapter-codex-fake.{}", std::process::id()));
        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        assert!(
            Command::new(rustc)
                .args([
                    "--edition=2024",
                    concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/fake.rs"),
                    "-o",
                ])
                .arg(&staging)
                .status()
                .unwrap()
                .success()
        );
        // Concurrent test binaries build the same program; the rename is atomic.
        fs::rename(&staging, &out).unwrap();
        out
    })
}

/// Pay the first launch cost of each new image before timing login or work.
fn copy_fake(src: &Path, dst: &Path) {
    // Keep the writable executable descriptor in a separate process. On Linux a
    // sibling test forking during an in-process copy can inherit it until exec
    // and cause ETXTBSY when this test immediately launches the fake.
    assert!(
        Command::new("cp")
            .arg(src)
            .arg(dst)
            .status()
            .expect("copy the fake CLI")
            .success()
    );
    assert!(
        Command::new(dst)
            .env_clear()
            .arg("--fixture-ready")
            .status()
            .unwrap()
            .success()
    );
}

/// Share one immutable copy for overlapping tests.
/// The last fixture removes it, independently of other test binaries that
/// might replace the compiler output in CARGO_TARGET_TMPDIR.
fn shared_fake(images: &Mutex<Weak<TempDir>>) -> Arc<TempDir> {
    let mut active = images.lock().unwrap();
    if let Some(image) = active.upgrade() {
        return image;
    }
    let image = Arc::new(tempdir().unwrap());
    copy_fake(compiled_fake(), &image.path().join("synthetic-worker"));
    *active = Arc::downgrade(&image);
    image
}

struct Fixture {
    root: TempDir,
    _image: Arc<TempDir>,
    cli: PathBuf,
    work: PathBuf,
    login: PathBuf,
}

const TIME: Duration = Duration::from_secs(5);

impl Fixture {
    fn new() -> Self {
        static ACTIVE: Mutex<Weak<TempDir>> = Mutex::new(Weak::new());
        Self::using(&ACTIVE)
    }

    fn using(images: &Mutex<Weak<TempDir>>) -> Self {
        let root = tempdir().unwrap();
        let image = shared_fake(images);
        let cli = image.path().join("synthetic-worker");
        let work = root.path().join("example repo");
        let login = root.path().join("test seat");
        fs::create_dir(&work).unwrap();
        fs::create_dir(&login).unwrap();
        fs::set_permissions(&login, Permissions::from_mode(0o700)).unwrap();
        Self {
            root,
            _image: image,
            cli,
            login,
            work,
        }
    }

    fn reserve(&self) -> Result<LoginLease, Failure> {
        let meta = self.login.metadata().unwrap();
        LoginLease::try_reserve(&self.login, (meta.dev(), meta.ino()))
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
fn overlapping_fixtures_share_only_the_program_until_the_last_one_drops() {
    // Local ownership makes cleanup observable even when other tests are running.
    let images = Mutex::new(Weak::new());
    let first = Fixture::using(&images);
    let second = std::thread::scope(|s| s.spawn(|| Fixture::using(&images)).join().unwrap());
    assert_eq!(first.cli, second.cli);
    assert_ne!(first.work, second.work);
    let seat = first.reserve().unwrap();
    assert!(second.reserve().is_ok());
    drop(seat);

    let image = first.cli.parent().unwrap().to_owned();
    let first_root = first.root.path().to_owned();
    let second_root = second.root.path().to_owned();
    drop(first);
    assert!(!first_root.exists());
    assert_eq!(second.spec().check_login(TIME), Ok(()));
    drop(second);
    assert!(!second_root.exists());
    assert!(!image.exists());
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
    let spec = f.spec();
    let lease = f.reserve().unwrap();
    assert_eq!(spec.check_login(TIME), Err(Failure::HomeBusy));
    assert!(!f.login.join("config.toml").exists());
    let mut observed = false;
    let result: orch_adapter_codex::Report = spec
        .run_reserved(lease, "build", TIME, |_| {
            assert!(matches!(f.reserve(), Err(Failure::HomeBusy)));
            observed = true;
        })
        .unwrap();
    assert!(observed);
    // The #87 binding still consumes an unwrapped String on this entry point.
    let message: String = result.text;
    assert_eq!(message, "완료 · UsageLimitReached");
    assert_eq!(result.usage.unwrap().input, 12);
    fs::write(f.login.join("other-route"), "").unwrap();
    let rejected = spec.run_reserved(f.reserve().unwrap(), "build", TIME, |_| {
        panic!("worker started")
    });
    let rejected = rejected.err().unwrap();
    assert_eq!(rejected.reason, Failure::LoginRequired);
    assert_eq!(rejected.usage, None);
    assert!(f.reserve().is_ok());
}

#[test]
fn cancelled_or_expired_admission_releases_the_lease_before_any_settings_write() {
    let f = Fixture::new();
    for timeout in [TIME, Duration::ZERO] {
        let cancel = Cancel::new();
        if !timeout.is_zero() {
            cancel.cancel();
        }
        let result = f.spec().run_reserved_controlled(
            f.reserve().unwrap(),
            "build",
            timeout,
            &cancel,
            Stop::default(),
            |_| panic!("no worker may start"),
        );
        let error = result.err().unwrap();
        assert_eq!(error.reason, Failure::Timeout);
        assert_eq!(error.usage, None);
        assert!(!f.login.join("config.toml").exists());
        assert!(f.reserve().is_ok());
    }
}

#[test]
fn cancelling_a_reserved_login_probe_never_starts_or_observes_a_worker() {
    let f = Fixture::new();
    fs::write(f.login.join("probe-change"), "wait-for-cancel").unwrap();
    let lease = f.reserve().unwrap();
    let cancel = Cancel::new();
    let probe = f.login.join("probe-ready");
    let result = std::thread::scope(|scope| {
        scope.spawn(|| {
            let start = Instant::now();
            while !probe.exists() && start.elapsed() < TIME {
                std::thread::sleep(Duration::from_millis(10));
            }
            let busy = matches!(f.reserve(), Err(Failure::HomeBusy));
            cancel.cancel();
            assert!(probe.exists() && busy);
        });
        f.spec()
            .run_reserved_controlled(lease, "build", TIME, &cancel, Stop::default(), |_| {
                panic!("observed the login probe or started a worker")
            })
    });
    let error = result.err().unwrap();
    assert_eq!(error.reason, Failure::Timeout);
    assert_eq!(error.usage, None);
    assert!(!f.login.join("worker-ran").exists());
    assert!(f.reserve().is_ok());
}

#[test]
fn controlled_admission_keeps_text_wrapped_and_rejects_duplicate_completions() {
    let f = Fixture::new();
    let cancel = Cancel::new();
    let launch = |prompt| {
        f.spec().run_reserved_controlled(
            f.reserve().unwrap(),
            prompt,
            TIME,
            &cancel,
            Stop::IMMEDIATE,
            |_| assert!(matches!(f.reserve(), Err(Failure::HomeBusy))),
        )
    };
    let failure = launch("duplicate-completion").err().unwrap();
    assert_eq!(failure.reason, Failure::MalformedOutput);
    assert!(failure.limits.is_empty());
    let report = launch("build").unwrap();
    assert_eq!(report.text.as_untrusted(), "완료 · UsageLimitReached");
    assert_eq!(report.text.into_untrusted(), "완료 · UsageLimitReached");
    assert_eq!(report.usage.unwrap().input, 12);
    assert!(f.reserve().is_ok());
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
    // R0 stays refused until DESIGN decides Codex's R0 tool lock (§7.2).
    for (prompt, structured) in [("build", false), ("build\n한글", true)] {
        let state = tempdir().unwrap();
        let mut spec = orch_harness::LaunchSpec::new(
            WorkerRole::R1,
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
        if structured {
            spec.state_dir = state.path().to_owned();
            spec.json_schema = Some(r#"{ "type": "object" }"#.into());
        }
        let launch = adapter.build_launch(&spec).unwrap();
        assert_eq!(launch.stdin, orch_harness::Stdin::Prompt);
        let lease = File::open(launch.home_lock.as_ref().unwrap()).unwrap();
        lease.try_lock().unwrap();
        inherited.push(lease.try_clone().unwrap());
        assert_eq!(f.spec().check_login(TIME), Err(Failure::HomeBusy));
        assert!(adapter.precheck(&launch).is_empty());
        assert_eq!(launch.files.len(), usize::from(structured));
        for (path, contents) in &launch.files {
            assert_eq!(path, &state.path().join("codex-output-schema.json"));
            File::create_new(path)
                .unwrap()
                .write_all(contents.as_bytes())
                .unwrap();
        }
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
            // Lines without a normalized event carry only their raw object (leak scan).
            .filter(|body| *body != EventBody::Unknown)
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
        if structured {
            assert_eq!(text.text, r#"{"status":"done"}"#);
        } else {
            assert!(text.text.contains("UsageLimitReached"));
        }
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
fn supervision_wraps_only_turns_and_never_falls_back_after_an_error() {
    use orch_adapter_codex::install_turn_supervisor;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // Registration is process-wide. Keep parallel tests on the default path.
    const CHILD: &str = "ORCH_TEST_CODEX_SUPERVISOR";
    if std::env::var_os(CHILD).is_none() {
        let result = Command::new(std::env::current_exe().unwrap())
            .env(CHILD, "1")
            .arg("--exact")
            .arg(std::thread::current().name().unwrap())
            .status()
            .unwrap();
        assert!(result.success());
        return;
    }

    static CALLS: AtomicUsize = AtomicUsize::new(0);
    static CANCEL: OnceLock<Cancel> = OnceLock::new();
    assert!(install_turn_supervisor(|cmd, remaining| {
        assert!(cmd.get_args().next().is_some_and(|arg| arg == "exec"));
        assert!(!remaining.is_zero() && remaining < TIME);
        match CALLS.fetch_add(1, Ordering::Relaxed) {
            2 => return Err(std::io::Error::other("cannot wrap turn")),
            3 => CANCEL.get().unwrap().cancel(),
            _ => {}
        }
        // A fresh command has no process group set. The observer below checks
        // that the adapter still makes it the group leader before spawning.
        let mut wrapped = Command::new(cmd.get_program());
        wrapped
            .current_dir(cmd.get_current_dir().unwrap())
            .args(cmd.get_args())
            .env_clear()
            .envs(cmd.get_envs().map(|(key, value)| (key, value.unwrap())));
        Ok(wrapped)
    }));
    assert!(!install_turn_supervisor(|_, _| panic!(
        "replaced supervisor"
    )));

    let f = Fixture::new();
    f.spec().check_login(TIME).unwrap();
    assert_eq!(CALLS.load(Ordering::Relaxed), 0);

    let already_stopped = Cancel::new();
    already_stopped.cancel();
    let cancelled =
        f.spec()
            .run_controlled("build", TIME, &already_stopped, Stop::default(), |_| {
                panic!("cancelled worker started")
            });
    assert!(matches!(cancelled, Err(error) if error.reason == Failure::Timeout));
    assert_eq!(CALLS.load(Ordering::Relaxed), 0);

    for (role, prompt) in [(Role::WorkspaceWrite, "build"), (Role::ReadOnly, "judge")] {
        let spec = LaunchSpec { role, ..f.spec() };
        let released = Cell::new(false);
        spec.run_observed(prompt, TIME, observe(&f, &released))
            .unwrap();
        assert!(released.get());
    }
    let failure = f
        .spec()
        .run_observed("build", TIME, |_| panic!("worker started"));
    assert!(matches!(failure, Err(error) if error.reason == Failure::Io));
    assert_eq!(CALLS.load(Ordering::Relaxed), 3);
    assert!(f.reserve().is_ok());

    // A stop may arrive while the host prepares its wrapper. Recheck before spawn.
    let cancel = CANCEL.get_or_init(Cancel::new);
    let cancelled = f
        .spec()
        .run_controlled("build", TIME, cancel, Stop::default(), |_| {
            panic!("cancelled worker started")
        });
    assert!(matches!(cancelled, Err(error) if error.reason == Failure::Timeout));
    assert_eq!(CALLS.load(Ordering::Relaxed), 4);
    assert!(f.reserve().is_ok());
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
fn only_controlled_turns_return_wrapped_text_to_the_caller() {
    let f = Fixture::new();
    let spec = f.spec();
    let legacy: orch_adapter_codex::Report = spec.run_with_limits("build", TIME).unwrap();
    let text: String = legacy.text;
    let controlled = spec
        .run_controlled("build", TIME, &Cancel::default(), Stop::default(), |_| ())
        .unwrap();
    assert_eq!(controlled.text.as_untrusted(), text);
    assert_eq!(controlled.text.into_untrusted(), "완료 · UsageLimitReached");
    assert_eq!(legacy.usage, controlled.usage);
}

#[test]
fn cancellation_or_expiry_before_launch_leaves_settings_untouched() {
    let f = Fixture::new();
    for timeout in [TIME, Duration::ZERO] {
        let cancel = Cancel::new();
        if !timeout.is_zero() {
            cancel.cancel();
        }
        let result = f
            .spec()
            .run_controlled("build", timeout, &cancel, Stop::default(), |_| {
                panic!("no worker may start")
            });
        let error = result.err().unwrap();
        assert_eq!(error.reason, Failure::Timeout);
        assert_eq!(error.usage, None);
        assert!(!f.login.join("config.toml").exists());
    }
}

#[test]
fn invalid_models_fail_before_the_login_probe() {
    let f = Fixture::new();
    fs::write(f.login.join("expect-prompt"), "").unwrap();
    let name = "x".repeat(161);
    let mut spec = f.spec();
    for invalid in [name.as_str(), "x:y", "xé"] {
        spec.model = invalid;
        assert_eq!(spec.check_login(TIME), Err(Failure::InvalidLaunch));
        assert!(!f.login.join("config.toml").exists());
        assert!(!f.login.join("probe-ran").exists());
    }

    spec.model = &name[..160];
    assert_eq!(spec.check_login(TIME), Ok(()));
    assert!(f.login.join("probe-ran").exists());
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
    let busy = spec.run_with_limits("build", TIME).err().unwrap();
    assert_eq!(busy.reason, Failure::HomeBusy);
    assert_eq!(busy.usage, None);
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
        ("web-search", Failure::Drift),
    ] {
        // A previous drift must not reject the next run before the worker starts.
        let f = Fixture::new();
        let released = Cell::new(false);
        let result = f.spec().run_observed(mode, TIME, observe(&f, &released));
        assert_eq!(result.err().map(|e| e.reason), Some(expected), "{mode}");
        assert!(released.get(), "worker not observed: {mode}");
    }
}

#[test]
fn stdout_eof_exposes_a_forbidden_unterminated_event_before_worker_exit() {
    let f = Fixture::new();
    let released = Cell::new(false);
    let result = f.spec().run_controlled(
        "web-search-eof",
        TIME,
        &Cancel::new(),
        Stop::IMMEDIATE,
        observe(&f, &released),
    );
    assert_eq!(result.err().unwrap().reason, Failure::Drift);
    assert!(released.get());
    File::open(&f.login).unwrap().try_lock().unwrap();
}

#[test]
fn stdout_eof_does_not_finalize_a_rollout_the_worker_is_still_writing() {
    let f = Fixture::new();
    let report = f.spec().run("late-rollout", TIME).unwrap();
    assert_eq!(report.usage.unwrap().input, 12);
    assert_eq!(report.rollout_usage.unwrap().input, 340);
}

#[test]
fn login_cannot_redirect_the_worker_to_a_replacement_program_or_workdir() {
    // This probe renames its own executable. Give it a private copy.
    let mut f = Fixture::new();
    let peer = Fixture::new();
    let original = peer.cli.metadata().unwrap().ino();
    let private = f.root.path().join("synthetic-worker");
    copy_fake(&f.cli, &private);
    f.cli = private;
    // Run the executable replacement last so both probes use the prepared image.
    for change in ["replace-workdir", "replace-program"] {
        fs::write(f.login.join("probe-change"), change).unwrap();
        assert_eq!(
            f.spec().run("build", TIME).err(),
            Some(Failure::Drift),
            "{change}"
        );
        assert!(!f.login.join("worker-ran").exists());
        File::open(&f.login).unwrap().try_lock().unwrap();
    }
    assert_eq!(peer.cli.metadata().unwrap().ino(), original);
    assert_eq!(peer.spec().check_login(TIME), Ok(()));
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

/// DESIGN.md §6.3: a check that fails for another reason does not say that the login is gone.
#[test]
fn a_failed_login_probe_means_no_login_only_when_it_says_so() {
    let f = Fixture::new();
    let change = f.login.join("probe-change");
    for (probe, reason) in [
        ("signed-out", Failure::LoginRequired),
        ("broken", Failure::Transient),
    ] {
        fs::write(&change, probe).unwrap();
        assert_eq!(f.spec().check_login(TIME), Err(reason), "{probe}");
    }
}

#[test]
fn login_never_discards_conflicting_evidence_before_a_long_stderr_tail() {
    let f = Fixture::new();
    let change = f.login.join("probe-change");
    fs::write(&change, "padded").unwrap();
    assert_eq!(f.spec().check_login(TIME), Ok(()));
    fs::write(&change, "padded-conflict").unwrap();
    assert_eq!(f.spec().check_login(TIME), Err(Failure::OutputTooLarge));
    assert_eq!(
        f.spec().run("build", TIME).err(),
        Some(Failure::OutputTooLarge)
    );
    assert!(!f.login.join("worker-ran").exists());
    File::open(&f.login).unwrap().try_lock().unwrap();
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
fn a_refusal_keeps_only_completed_turn_counts_for_accounting() {
    let counts = Some(Usage {
        input: 12,
        cached_input: 0,
        output: 2,
        reasoning_output: None,
    });
    for (mode, reason, expected) in [
        ("missing", Failure::Drift, counts),
        // The rollout reports 340 input tokens and quota windows but lacks turn_context.
        ("no-context", Failure::Drift, counts),
        ("no-context-no-usage", Failure::Drift, None),
        ("empty-text", Failure::MalformedOutput, counts),
        ("drift-after-completion", Failure::Drift, counts),
        ("duplicate-completion", Failure::MalformedOutput, counts),
        ("failed", Failure::TaskFailed, counts),
        // The ledger subtracts cached input and counts reasoning once.
        (
            "failed-counts",
            Failure::TaskFailed,
            Some(Usage {
                input: 12,
                cached_input: 5,
                output: 2,
                reasoning_output: Some(1),
            }),
        ),
        ("bad-usage", Failure::MalformedOutput, None),
        ("incomplete", Failure::MalformedOutput, None),
        ("limit-no-context", Failure::LimitReached, None),
    ] {
        // Config drift in one case must not prevent the next worker from starting.
        let f = Fixture::new();
        let error = f.spec().run_with_limits(mode, TIME).err().expect(mode);
        assert_eq!(error.reason, reason, "{mode}");
        assert_eq!(error.usage, expected, "{mode}");
        assert!(error.limits.is_empty(), "{mode}");
        assert!(!error.rollout_reports_chatgpt, "{mode}");
    }
}

#[test]
fn a_worker_that_was_killed_is_told_from_one_that_failed() {
    let f = Fixture::new();
    for (mode, reason, killed) in [
        ("killed", Failure::TaskFailed, true),
        ("killed-status", Failure::TaskFailed, true),
        ("failed", Failure::TaskFailed, false),
        ("auth", Failure::LoginRequired, false),
    ] {
        let failure = f.spec().run_with_limits(mode, TIME).err().unwrap();
        assert_eq!((failure.reason, failure.killed), (reason, killed), "{mode}");
    }
}

/// Nothing ran, so nothing was spent: a caller must not count it as a started run.
#[test]
fn a_supervisor_that_could_not_start_the_cli_is_told_from_a_cli_that_failed() {
    let f = Fixture::new();
    for (mode, not_started) in [
        ("not-started", true),
        ("started-then-125", false),
        ("failed", false),
        ("auth", false),
    ] {
        let failure = f.spec().run_with_limits(mode, TIME).err().unwrap();
        assert_eq!(failure.not_started, not_started, "{mode}");
        assert!(!failure.killed, "{mode}");
    }
}

#[test]
fn stale_stderr_warnings_cannot_turn_a_failed_worker_into_a_quota_refusal() {
    let f = Fixture::new();
    for (mode, reason) in [
        ("limit-then-auth", Failure::LoginRequired),
        ("old-limit", Failure::TaskFailed),
    ] {
        let failure = f.spec().run_with_limits(mode, TIME).err().unwrap();
        assert_eq!(failure.reason, reason, "{mode}");
        assert!(failure.limits.is_empty(), "{mode}");
        assert!(!failure.rollout_reports_chatgpt, "{mode}");
    }
}

#[test]
fn a_refusal_preserves_only_windows_from_a_verified_session() {
    let f = Fixture::new();
    let failure = f
        .spec()
        .run_with_limits("limit-observed", TIME)
        .err()
        .unwrap();
    assert_eq!(failure.reason, Failure::LimitReached);
    assert_eq!(failure.usage, None);
    assert!(!failure.rollout_reports_chatgpt);
    assert_eq!(failure.limits.len(), 1);
    let window = &failure.limits[0];
    assert_eq!(window.window_minutes, 300);
    assert_eq!(window.used_percent, 100.0);
    assert_eq!(window.resets_at, Some(1_900_000_000));
    let transient = f.spec().run_with_limits("terminal", TIME).err().unwrap();
    assert_eq!(transient.reason, Failure::Transient);
    assert_eq!(transient.usage.unwrap().input, 12);
    assert_eq!(transient.limits[0].used_percent, 45.5);
    assert!(transient.rollout_reports_chatgpt);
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

/// DESIGN.md §7.3 and `orch.proc` (`POST_EXIT_EOF_WAIT`, `pipe_leak`): once the leader has
/// exited and its group is gone, a descendant that left the group and still holds the
/// pipes must not turn a finished turn into a timeout or keep the login seat.
#[test]
fn an_escaped_descendant_holding_the_pipes_does_not_time_out_a_finished_turn() {
    let f = warmed();
    let start = Instant::now();
    let result = f.spec().run("escaped", TIME);
    let elapsed = start.elapsed();
    let escaped: i32 = fs::read_to_string(f.login.join("escaped"))
        .unwrap()
        .parse()
        .unwrap();
    let escaped = Pid::from_raw(escaped).unwrap();
    let alive = test_kill_process(escaped).is_ok();
    // The id of a process that is gone can already belong to another one.
    if alive {
        let _ = rustix::process::kill_process(escaped, rustix::process::Signal::KILL);
    }
    assert!(
        alive,
        "the escaped child must outlive the run for this test"
    );
    assert_eq!(
        result.map(|r| r.text).ok().as_deref(),
        Some("완료 · UsageLimitReached")
    );
    assert!(elapsed < TIME, "{elapsed:?}");
    File::open(&f.login).unwrap().try_lock().unwrap();
}

#[test]
fn timeout_releases_the_login_seat() {
    let f = Fixture::new();
    let counts = Usage {
        input: 12,
        cached_input: 0,
        output: 2,
        reasoning_output: None,
    };
    for (prompt, expected) in [
        ("timeout", None),
        ("timeout-after-completion", Some(counts)),
    ] {
        let error = f
            .spec()
            .run_with_limits(prompt, Duration::from_secs(2))
            .err()
            .unwrap();
        assert_eq!(error.reason, Failure::Timeout, "{prompt}");
        assert_eq!(error.usage, expected, "{prompt}");
        assert_eq!(f.spec().check_login(TIME), Ok(()));
    }
}

/// Records, when the adapter drops it, whether the observed PID was still ours
/// (running or an unreaped exit), so the group id could not have been reused.
struct Observation<'a> {
    pid: Pid,
    released: &'a Cell<bool>,
    fixture: &'a Fixture,
}

impl Drop for Observation<'_> {
    fn drop(&mut self) {
        let flags = WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT | WaitIdOptions::EXITED;
        let result = loop {
            match waitid(WaitId::Pid(self.pid), flags) {
                Err(rustix::io::Errno::INTR) => continue,
                result => break result,
            }
        };
        // We must still hold the login while the observer releases the PID.
        self.released
            .set(result.is_ok() && matches!(self.fixture.reserve(), Err(Failure::HomeBusy)));
    }
}

fn observe<'a>(
    fixture: &'a Fixture,
    released: &'a Cell<bool>,
) -> impl FnOnce(u32) -> Observation<'a> {
    move |pid| {
        let pid = Pid::from_raw(pid.try_into().unwrap()).unwrap();
        // The worker leads its own group, so this id is what `orch stop` kills.
        assert_eq!(getpgid(Some(pid)).unwrap(), pid);
        Observation {
            pid,
            released,
            fixture,
        }
    }
}

fn gone(pid: Pid) -> bool {
    let start = Instant::now();
    // A killed orphan is reaped by init shortly after.
    while start.elapsed() < Duration::from_secs(3) {
        if test_kill_process(pid).is_err() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

/// The first exec of a fresh program can be slow (e.g. a macOS scan), so a short
/// deadline could expire during the login probe. Probe once before timing anything.
fn warmed() -> Fixture {
    let f = Fixture::new();
    assert_eq!(f.spec().check_login(TIME), Ok(()));
    f
}

#[test]
fn a_timed_out_worker_is_interrupted_first_and_may_finish_its_turn() {
    let f = warmed();
    let released = Cell::new(false);
    let start = Instant::now();
    let result = f.spec().run_observed(
        "graceful",
        Duration::from_millis(1500),
        observe(&f, &released),
    );
    assert_eq!(result.err().map(|e| e.reason), Some(Failure::Timeout));
    assert!(f.login.join("armed").exists());
    // SIGINT arrived and the CLI exited on its own, long before the 30 s grace.
    assert!(f.login.join("interrupted").exists());
    assert!(start.elapsed() < Duration::from_secs(10));
    assert!(released.get());
    assert_eq!(f.spec().check_login(TIME), Ok(()));
}

#[test]
fn a_stubborn_worker_is_escalated_to_group_sigterm_then_sigkill() {
    let f = warmed();
    let released = Cell::new(false);
    let stop = Stop {
        interrupt_grace: Duration::from_millis(300),
        term_grace: Duration::from_millis(300),
    };
    let timeout = Duration::from_millis(1500);
    let start = Instant::now();
    let result = f.spec().run_controlled(
        "stubborn",
        timeout,
        &Cancel::new(),
        stop,
        observe(&f, &released),
    );
    let elapsed = start.elapsed();
    assert_eq!(result.err().map(|e| e.reason), Some(Failure::Timeout));
    assert!(f.login.join("armed").exists());
    assert!(f.login.join("interrupted").exists());
    assert!(f.login.join("terminated").exists());
    // Both graces were waited for after the deadline, and nothing longer.
    assert!(
        elapsed >= timeout + stop.interrupt_grace + stop.term_grace,
        "{elapsed:?}"
    );
    assert!(elapsed < Duration::from_secs(10), "{elapsed:?}");
    let grandchild: i32 = fs::read_to_string(f.login.join("grandchild"))
        .unwrap()
        .parse()
        .unwrap();
    assert!(gone(Pid::from_raw(grandchild).unwrap()));
    assert!(released.get());
    assert_eq!(f.spec().check_login(TIME), Ok(()));
}

/// DESIGN.md §7.3 and the 2026-12-14 owner decision (docs/DECISIONS_2026-12-09.md 6.3):
/// a stop the adapter decides on by itself skips SIGINT, but the group still gets SIGTERM
/// and the term grace before SIGKILL, as `orch.proc.terminate(sigint_grace=0)` does.
#[test]
fn a_detected_drift_terminates_the_group_before_killing_it() {
    let f = warmed();
    let released = Cell::new(false);
    let stop = Stop {
        // Never waited for: a detected failure does not interrupt first.
        interrupt_grace: Duration::from_secs(30),
        term_grace: Duration::from_millis(300),
    };
    let start = Instant::now();
    let result = f.spec().run_controlled(
        "drift-stubborn",
        TIME,
        &Cancel::new(),
        stop,
        observe(&f, &released),
    );
    let elapsed = start.elapsed();
    assert_eq!(result.err().map(|e| e.reason), Some(Failure::Drift));
    assert!(f.login.join("armed").exists());
    assert!(!f.login.join("interrupted").exists());
    assert!(f.login.join("terminated").exists());
    // The fake ignores SIGTERM for 30 s: only SIGKILL after the term grace ends it.
    assert!(elapsed >= stop.term_grace, "{elapsed:?}");
    assert!(elapsed < Duration::from_secs(10), "{elapsed:?}");
    let grandchild: i32 = fs::read_to_string(f.login.join("grandchild"))
        .unwrap()
        .parse()
        .unwrap();
    assert!(gone(Pid::from_raw(grandchild).unwrap()));
    assert!(released.get());
    File::open(&f.login).unwrap().try_lock().unwrap();
}

#[test]
fn cancellation_stops_the_worker_like_a_timeout_and_frees_the_seat() {
    check_running_cancellation(false);
    check_running_cancellation(true);
}

fn check_running_cancellation(reserved: bool) {
    let f = Fixture::new();
    let cancel = Cancel::new();
    let released = Cell::new(false);
    let start = Instant::now();
    let armed = f.login.join("armed");
    let result = std::thread::scope(|scope| {
        let handle = cancel.clone();
        let armed = &armed;
        scope.spawn(move || {
            // Cancel once the worker runs, however slowly it started.
            while !armed.exists() && start.elapsed() < TIME {
                std::thread::sleep(Duration::from_millis(10));
            }
            handle.cancel();
        });
        let observer = observe(&f, &released);
        if reserved {
            f.spec().run_reserved_controlled(
                f.reserve().unwrap(),
                "graceful",
                TIME,
                &cancel,
                Stop::default(),
                observer,
            )
        } else {
            f.spec()
                .run_controlled("graceful", TIME, &cancel, Stop::default(), observer)
        }
    });
    let refused = result.err().unwrap();
    assert_eq!(refused.reason, Failure::Timeout);
    assert_eq!(refused.usage, None);
    assert!(f.login.join("interrupted").exists());
    assert!(start.elapsed() < TIME);
    assert!(released.get());
    assert_eq!(f.spec().check_login(TIME), Ok(()));
    // An already cancelled run starts neither the probe nor the worker.
    let result = f
        .spec()
        .run_controlled("build", TIME, &cancel, Stop::default(), |_| {
            panic!("no worker may start")
        });
    let refused = result.err().unwrap();
    assert_eq!(refused.reason, Failure::Timeout);
    assert_eq!(refused.usage, None);

    // A new turn can use the same seat immediately, with its own accounting.
    let next = f
        .spec()
        .run_reserved(f.reserve().unwrap(), "build", TIME, |_| {
            assert!(matches!(f.reserve(), Err(Failure::HomeBusy)));
        })
        .unwrap();
    assert_eq!(next.usage.unwrap().input, 12);
    assert!(f.reserve().is_ok());
}

#[test]
fn a_cancellation_from_the_observer_stops_the_worker_before_any_prompt_byte() {
    check_observer_cancellation(false);
    check_observer_cancellation(true);
}

fn check_observer_cancellation(reserved: bool) {
    let f = warmed();
    fs::write(f.login.join("record-stdin"), "").unwrap();
    let (cancel, released) = (Cancel::new(), Cell::new(false));
    let armed = f.login.join("armed");
    let stop = Stop {
        interrupt_grace: TIME,
        term_grace: Duration::ZERO,
    };
    let observer = |pid| {
        // Wait until the fake survives SIGINT so it can report even an empty stdin.
        let start = Instant::now();
        while !armed.exists() && start.elapsed() < TIME {
            std::thread::sleep(Duration::from_millis(10));
        }
        cancel.cancel();
        observe(&f, &released)(pid)
    };
    let result = if reserved {
        f.spec().run_reserved_controlled(
            f.reserve().unwrap(),
            "build",
            TIME,
            &cancel,
            stop,
            observer,
        )
    } else {
        f.spec()
            .run_controlled("build", TIME, &cancel, stop, observer)
    };
    assert_eq!(result.err().map(|e| e.reason), Some(Failure::Timeout));
    assert_eq!(fs::read(f.login.join("received")).unwrap(), b"");
    assert!(released.get());
    assert_eq!(f.spec().check_login(TIME), Ok(()));
}

#[test]
fn a_stop_grace_beyond_the_clock_is_refused_before_anything_starts() {
    let f = Fixture::new();
    for stop in [
        Stop {
            interrupt_grace: Duration::MAX,
            term_grace: Duration::ZERO,
        },
        Stop {
            interrupt_grace: Duration::ZERO,
            term_grace: Duration::MAX,
        },
    ] {
        let result = f
            .spec()
            .run_controlled("build", TIME, &Cancel::new(), stop, |_| {
                panic!("no worker may start")
            });
        let error = result.err().unwrap();
        assert_eq!(error.reason, Failure::InvalidLaunch);
        assert_eq!(error.usage, None);
    }
    // Not even the login home was prepared.
    assert!(!f.login.join("config.toml").exists());
}

#[test]
fn only_the_worker_is_observed_and_released_before_reaping_on_every_outcome() {
    let f = Fixture::new();
    let spec = f.spec();
    fs::write(f.login.join("other-route"), "").unwrap();
    let rejected = spec.run_observed("build", TIME, |_| panic!("observed a login probe"));
    let rejected = rejected.err().unwrap();
    assert_eq!(rejected.reason, Failure::LoginRequired);
    assert_eq!(rejected.usage, None);
    fs::remove_file(f.login.join("other-route")).unwrap();
    assert!(spec.run_observed("build", TIME, |_| None::<()>).is_ok());
    for (mode, expected) in [
        ("build\n한글", None),
        ("background", None),
        ("malformed", Some(Failure::MalformedOutput)),
        ("auth", Some(Failure::LoginRequired)),
        // A live worker is killed at once on a periodic configuration check.
        ("drift-silent", Some(Failure::Drift)),
        ("web-search", Some(Failure::Drift)),
    ] {
        let released = Cell::new(false);
        let result = spec.run_observed(mode, TIME, observe(&f, &released));
        assert_eq!(result.err().map(|e| e.reason), expected, "{mode}");
        assert!(released.get(), "{mode}");
        if mode == "drift-silent" {
            fs::remove_file(f.login.join("config.toml")).unwrap();
        }
    }
}
