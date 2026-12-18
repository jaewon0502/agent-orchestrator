//! Coupling point 1 (PORTING.md S2b): `orch status`, `orch status --json` and
//! `orch stop` reach the resident manager this executable runs, over the
//! human socket, and the manager's own peer check (DESIGN.md §2.1) decides
//! what each caller may do.

use std::fs;
use std::hash::{BuildHasher, RandomState};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use orch_engine::gitops::{Canonical, Git, GitOptions, Run};
use orch_store::{work, write::kv_set};
use serde_json::Value;

const ORCH: &str = env!("CARGO_BIN_EXE_orch");
const WAIT: Duration = Duration::from_secs(20);

/// A message as the binary prints it in Korean, the settings' default.
fn ko(key: &str) -> String {
    let table: toml::Table = include_str!("../messages/ko.toml").parse().unwrap();
    table[key].as_str().unwrap().to_owned()
}

fn private_dir(path: &Path) {
    fs::DirBuilder::new().mode(0o700).create(path).unwrap();
}

/// An installation with one registered repository and nothing to do.
struct Install(PathBuf);

impl Install {
    fn new() -> Self {
        let id = RandomState::new().hash_one(());
        // Under /tmp: a socket path must stay short on macOS.
        let root = Path::new("/tmp").join(format!("orch-cs-{id:016x}"));
        private_dir(&root);
        let root = root.canonicalize().unwrap();
        for name in ["repos", "worktrees", "repos/R1.git", "bin"] {
            private_dir(&root.join(name));
        }
        let repo = root.join("repos/R1.git");
        let git = Git::new(&root.join("gitconfig"), GitOptions::default()).unwrap();
        git.run(
            &["init", "--bare", "-q", repo.to_str().unwrap()],
            &Run::default(),
        )
        .unwrap();
        let git = Canonical::new(git, &repo);
        let tree = git.write_tree(&Default::default()).unwrap();
        git.set_ref(
            "refs/heads/main",
            &git.commit_for_tree(&tree, None).unwrap(),
        )
        .unwrap();
        let baseline = git.integrity_baseline().unwrap();
        let mut conn = orch_store::open(root.join("orch.db")).unwrap();
        orch_store::migrate(&mut conn).unwrap();
        orch_store::write(&mut conn, |tx| {
            work::insert_repo(
                tx,
                &work::RepoRow {
                    id: "R1".into(),
                    source_path: "source".into(),
                    canonical_path: repo.to_str().unwrap().into(),
                    default_branch: "main".into(),
                    remote_url: None,
                    public: None,
                },
                1.0,
            )?;
            kv_set(tx, "repo:R1:integrity", &baseline, 1.0)
        })
        .unwrap();
        Self(root)
    }

    fn command(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut cmd = Command::new(program);
        cmd.env_clear()
            .env("ORCH_STATE_HOME", &self.0)
            .env("HOME", &self.0)
            .env("PATH", "/usr/bin:/bin")
            .env("SHELL", "/bin/sh")
            .stdin(Stdio::null());
        cmd
    }

    fn socket(&self) -> PathBuf {
        self.0.join("sockets/human/orch.sock")
    }

    /// The resident manager, once its socket is there.
    fn manager(&self) -> Manager {
        let child = self
            .command(ORCH)
            .args(["__manager", "--resident-local", "R1", "/usr/bin/python3"])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut manager = Manager(child);
        let deadline = Instant::now() + WAIT;
        while !self.socket().exists() {
            if let Some(status) = manager.0.try_wait().unwrap() {
                let err = std::io::read_to_string(manager.0.stderr.take().unwrap()).unwrap();
                panic!("the manager ended first ({status}): {err}");
            }
            assert!(
                Instant::now() < deadline,
                "the manager never opened its socket"
            );
            thread::sleep(Duration::from_millis(20));
        }
        manager
    }

    /// Runs `argv` where neither this test nor whatever runs it (an agent CLI, say) is
    /// among its ancestors, since the peer check reads the caller's ancestry: a shell
    /// starts it in the background and exits, so it is reparented. The shell starts a
    /// session of its own, so `argv` has no controlling terminal even when this test runs
    /// at one (under `script`, say), where it would be the terminal's foreground group.
    /// With `terminal`, `script` gives it a pseudo-terminal it leads, as a person's shell
    /// would.
    fn detached(&self, argv: &[&str], terminal: bool) -> Ran {
        let id = RandomState::new().hash_one(());
        let out = self.0.join(format!("ran-{id:016x}"));
        let mut words: Vec<String> = argv.iter().map(|w| (*w).to_owned()).collect();
        if terminal {
            words = if cfg!(target_os = "linux") {
                let line = words.iter().map(|w| format!("'{w}'")).collect::<Vec<_>>();
                vec![
                    "script".into(),
                    "-qec".into(),
                    line.join(" "),
                    "/dev/null".into(),
                ]
            } else {
                [
                    vec!["script".into(), "-q".into(), "/dev/null".into()],
                    words,
                ]
                .concat()
            };
        }
        let mut shell = self.command("/bin/sh");
        // SAFETY: setsid is async-signal-safe and touches no memory of this process.
        unsafe {
            shell.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let status = shell
            .arg("-c")
            .arg(r#"( "$@" >"$0.out" 2>"$0.err" </dev/null; echo $? >"$0.tmp"; mv "$0.tmp" "$0.rc" ) &"#)
            .arg(&out)
            .args(&words)
            .status()
            .unwrap();
        assert!(status.success());
        let rc = out.with_extension("rc");
        let deadline = Instant::now() + WAIT;
        while !rc.exists() {
            assert!(Instant::now() < deadline, "{argv:?} never ended");
            thread::sleep(Duration::from_millis(20));
        }
        let read = |ext: &str| fs::read_to_string(out.with_extension(ext)).unwrap();
        Ran {
            code: read("rc").trim().parse().unwrap(),
            stdout: read("out"),
            stderr: read("err"),
        }
    }

    /// A script named like an agent CLI that runs its arguments as its child. The peer
    /// check knows an agent CLI by its name, or by its script's name under an interpreter
    /// (a copied shell would not run on macOS, which kills a moved system binary).
    fn agent_cli(&self) -> PathBuf {
        let claude = self.0.join("bin/claude");
        fs::write(
            &claude,
            "#!/usr/bin/env python3\nimport subprocess, sys\nsys.exit(subprocess.call(sys.argv[1:]))\n",
        )
        .unwrap();
        fs::set_permissions(&claude, fs::Permissions::from_mode(0o700)).unwrap();
        claude
    }
}

impl Drop for Install {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Debug)]
struct Ran {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Ran {
    fn json(&self) -> Value {
        serde_json::from_str(&self.stdout).unwrap()
    }
}

/// Killed if a test ends while it still runs.
struct Manager(Child);

impl Manager {
    fn running(&mut self) -> bool {
        self.0.try_wait().unwrap().is_none()
    }

    fn ended(&mut self) -> std::process::ExitStatus {
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "the manager did not end");
            thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Manager {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn a_person_at_a_terminal_stops_the_manager_that_answers_status() {
    let install = Install::new();
    let mut manager = install.manager();

    // Without a terminal a caller may read: the manager answers, exit 0.
    let json = install.detached(&[ORCH, "status", "--json"], false);
    assert_eq!(json.code, 0, "{json:?}");
    assert_eq!(json.json()["engine"]["state"], "running", "{json:?}");
    assert_eq!(json.json()["engine"]["stops"], Value::Array(vec![]));
    let human = install.detached(&[ORCH, "status"], false);
    assert_eq!(human.code, 0, "{human:?}");
    assert!(human.stdout.contains(&ko("summary_online")), "{human:?}");

    // ...but not stop: the manager refuses it, and leaves no request behind.
    let refused = install.detached(&[ORCH, "stop"], false);
    assert_eq!(refused.code, 1, "{refused:?}");
    assert!(refused.stdout.is_empty());
    assert!(!refused.stderr.is_empty());
    assert!(manager.running());
    assert!(!install.0.join("stop-request").exists());

    // A person at a terminal stops the idle manager: done, and it ends on its own,
    // taking its socket and leaving no stop request for the next one.
    let stopped = install.detached(&[ORCH, "stop"], true);
    assert_eq!(stopped.code, 0, "{stopped:?}");
    assert!(stopped.stdout.contains(&ko("stop_done")), "{stopped:?}");
    assert!(manager.ended().success());
    assert!(!install.socket().exists());
    assert!(!install.0.join("stop-request").exists());

    // The store keeps the stop: without the manager, status reads it there.
    let after = install.detached(&[ORCH, "status", "--json"], false);
    assert_eq!(after.code, 3, "{after:?}");
    assert_eq!(
        after.json()["engine"]["stops"].as_array().map(Vec::len),
        Some(1)
    );
    assert_eq!(
        after.json()["engine"]["stops"][0]["scope"],
        "all",
        "{after:?}"
    );
}

#[test]
fn a_caller_under_an_agent_cli_is_not_answered() {
    let install = Install::new();
    let mut manager = install.manager();
    let claude = install.agent_cli();
    let claude = claude.to_str().unwrap();

    // The manager refuses the connection, and status says it was refused.
    let status = install.detached(&[claude, ORCH, "status", "--json"], false);
    assert_eq!(status.code, 1, "{status:?}");
    assert!(status.stdout.is_empty());
    let denied = ko("status_unread").replace("{why}", &ko("why_denied"));
    assert_eq!(status.stderr, denied + "\n");
    // Stop is refused on both sides and leaves no request.
    let stop = install.detached(&[claude, ORCH, "stop"], true);
    assert_eq!(stop.code, 1, "{stop:?}");
    assert!(manager.running());
    assert!(!install.0.join("stop-request").exists());
}

/// One action for the client to send: `pause` or a full `stop`.
fn action(kind: orch_contract::ActionKind, id: &str) -> orch_contract::ActionRequest {
    use orch_contract::{ActionKind, ActionParams, ActionRequest, Expect};
    let params = match kind {
        ActionKind::Pause => ActionParams::Pause {
            scope: "all".into(),
            target: None,
        },
        _ => ActionParams::Stop {
            scope: "all".into(),
            target: None,
        },
    };
    ActionRequest {
        request_id: id.into(),
        action: kind,
        item_id: None,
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

#[test]
fn an_answer_slower_than_two_seconds_still_reaches_the_client() {
    use orch_client::{EngineClient, SocketClient};
    use orch_contract::{ActionKind, ActionResponse, ActionStatus};
    use orch_engine::human::handler::{Desk, HUMAN_WAIT, STOP_WAIT};
    use orch_engine::human::server::{HumanServer, PeerContext, ServerOptions};
    use orch_engine::peercheck::{PeerLevel, PeerVerdict};
    use std::sync::Arc;

    // The manager's own socket and handler, with a manager thread that is slow: it starts
    // on a pause after 2.5 s, and never on a full stop, which is accepted once the
    // handler stops waiting for it.
    let id = RandomState::new().hash_one(());
    let root = Path::new("/tmp").join(format!("orch-sl-{id:016x}"));
    private_dir(&root);
    let install = Install(root.canonicalize().unwrap());
    let stop_file = install.0.join("stop-request");
    let (handler, desk) = Desk::pair(stop_file.clone(), || 1_765_400_000.0);
    let server = HumanServer::bind(
        &install.socket(),
        Arc::new(handler),
        ServerOptions::new(Arc::new(|_: &std::os::unix::net::UnixStream| {
            PeerContext::new(
                None,
                PeerVerdict {
                    level: PeerLevel::Operate,
                    reasons: Vec::new(),
                    agent: None,
                },
            )
        })),
    )
    .unwrap();
    let stopper = server.stopper();
    let serving = thread::spawn(move || server.serve());
    let slow = Duration::from_millis(2500);
    assert!(slow < HUMAN_WAIT);
    let manager = thread::spawn(move || {
        let pause = desk.next(WAIT).expect("the pause");
        thread::sleep(slow);
        assert!(pause.answer(|req| Ok(ActionResponse {
            request_id: req.request_id.clone(),
            status: ActionStatus::Done,
            receipt: None,
            error: None,
            challenge: None,
            effects: Vec::new(),
            result: None,
        })));
        let stop = desk.next(WAIT).expect("the stop");
        thread::sleep(STOP_WAIT + Duration::from_secs(1));
        // The handler gave up on it first, and accepted the stop from its file.
        assert!(!stop.answer(|_| unreachable!()));
    });

    let mut client = SocketClient::new(install.socket());
    client.hello().unwrap();
    let started = Instant::now();
    let paused = client.act(&action(ActionKind::Pause, "r-pause")).unwrap();
    let took = started.elapsed();
    assert_eq!(paused.status, ActionStatus::Done, "{paused:?}");
    assert!(took >= slow, "{took:?}");
    let started = Instant::now();
    let stopped = client.act(&action(ActionKind::Stop, "r-stop")).unwrap();
    let took = started.elapsed();
    assert_eq!(stopped.status, ActionStatus::Accepted, "{stopped:?}");
    assert!(took >= STOP_WAIT, "{took:?}");
    assert!(stop_file.is_file());

    manager.join().unwrap();
    stopper.stop();
    serving.join().unwrap().unwrap();
    assert!(!install.socket().exists());
}
