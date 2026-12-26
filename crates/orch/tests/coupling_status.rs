//! Coupling point 1 (PORTING.md S2b): `orch status`, `orch status --json` and
//! `orch stop` reach the resident manager this executable runs, over the
//! human socket, and the manager's own peer check (DESIGN.md §2.1) decides
//! what each caller may do.

#[path = "../src/test_program.rs"]
mod test_program;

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

/// A message as the binary prints it in Korean, the language these tests run it in.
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
            .env("LANG", "ko_KR.UTF-8")
            .stdin(Stdio::null());
        cmd
    }

    fn socket(&self) -> PathBuf {
        self.0.join("sockets/human/orch.sock")
    }

    /// The resident manager, once its socket is there.
    fn manager(&self) -> Manager {
        self.manager_with(&[])
    }

    /// [`Self::manager`] with `env` set as well.
    fn manager_with(&self, env: &[(&str, &str)]) -> Manager {
        let mut command = self.resident();
        command.envs(env.iter().copied());
        self.started(command)
    }

    /// The command of the resident manager, its errors read back.
    fn resident(&self) -> Command {
        let mut command = self.command(ORCH);
        command
            .args(["__manager", "--resident-local", "R1", "/usr/bin/python3"])
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        command
    }

    /// The manager `command` starts, once its socket is there.
    fn started(&self, mut command: Command) -> Manager {
        let mut manager = Manager(command.spawn().unwrap());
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
        test_program::install(
            &claude,
            "#!/usr/bin/env python3\nimport subprocess, sys\nsys.exit(subprocess.call(sys.argv[1:]))\n",
        );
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
    // The words it answers with are the manager's: `[ui] locale = "auto"` follows its
    // `LANG` (DESIGN.md §32.2).
    let mut manager = install.manager_with(&[("LANG", "ko_KR.UTF-8")]);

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
/// A control folder at `dir` whose plan applies: every offering its routes name has an alias,
/// and another vendor verifies.
fn control_folder(dir: &Path) {
    const ROUTES: &str = "\
[roles.plan]\nofferings = [{ harness = 'claude', route = 'claude_plan', model = 'critic', effort = 'max' }]\n\
[roles.test]\nofferings = [{ harness = 'codex', route = 'codex_chatgpt', model = 'writer', effort = 'high' }]\n\
[roles.build]\nofferings = [{ harness = 'claude', route = 'claude_plan', model = 'critic', effort = 'max' }]\n\
[roles.verify]\nofferings = [\n  { harness = 'claude', route = 'claude_plan', model = 'critic', effort = 'max' },\n  \
{ harness = 'agy', route = 'google_plan', model = 'other' },\n]\n\
[roles.chore]\nofferings = [{ harness = 'claude', route = 'claude_plan', model = 'critic', effort = 'max' }]\n";
    const ALIASES: &str = "\
[harness.codex.writer]\nmodel = 'test-model'\nvendor = 'openai'\n\
[harness.claude.critic]\nmodel = 'critic-model'\nvendor = 'anthropic'\n\
[harness.agy.other]\nmodel = 'other-model'\nvendor = 'google'\n";
    private_dir(dir);
    private_dir(&dir.join("rubrics"));
    for (name, text) in [
        ("routes.toml", ROUTES),
        ("aliases.toml", ALIASES),
        ("hosts.toml", "[hosts.mac]\nkind = 'mac'\n"),
        ("policy.toml", ""),
        ("rubrics/default.md", "x\n"),
    ] {
        fs::write(dir.join(name), text).unwrap();
    }
}

#[test]
fn the_manager_shows_the_plan_of_the_control_folder_under_its_configuration() {
    let install = Install::new();
    let mut manager = install.manager();
    let waiting = || {
        let json = install.detached(&[ORCH, "status", "--json"], false);
        assert_eq!(json.code, 0, "{json:?}");
        json.json()["todo"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["item_id"] == "control_apply:all")
    };
    // No folder: nothing to apply.
    assert!(!waiting());
    let config = install.0.join(".config");
    private_dir(&config);
    private_dir(&config.join("agent-orchestrator"));
    control_folder(&config.join("agent-orchestrator/control"));
    // DESIGN.md §27.4: a later step reads the folder and shows its plan.
    let deadline = Instant::now() + WAIT;
    while !waiting() {
        assert!(Instant::now() < deadline, "the plan never showed");
        thread::sleep(Duration::from_millis(200));
    }
    assert!(manager.running());
}

#[test]
fn the_manager_shows_the_settings_applied_last_in_its_language() {
    use orch_contract::{ActionParams, ActionRequest, ActionStatus, Expect};
    use orch_engine::manager::apply;

    let install = Install::new();
    let config = install.0.join(".config");
    private_dir(&config);
    private_dir(&config.join("agent-orchestrator"));
    let control = config.join("agent-orchestrator/control");
    control_folder(&control);
    fs::write(
        control.join("policy.toml"),
        "[quota]\nhuman_reserve_pct = 30\n",
    )
    .unwrap();
    let mut conn = orch_store::open(install.0.join("orch.db")).unwrap();
    let plan_hash = apply::plan(&conn, &control).unwrap().hash;
    let req = ActionRequest {
        request_id: "r-1".into(),
        action: orch_contract::ActionKind::ControlApply,
        item_id: Some("control_apply:all".into()),
        target: None,
        params: ActionParams::ControlApply { plan_hash },
        expect: Expect {
            snapshot_seq: None,
            item_version: None,
            blueprint: None,
            merge_id: None,
        },
    };
    let applied = apply::act(&mut conn, &control, &req, 2.0).unwrap().unwrap();
    assert_eq!(applied.status, ActionStatus::Done, "{applied:?}");
    let mut manager = install.manager_with(&[("LANG", "ko_KR.UTF-8")]);
    // DESIGN.md §32.2: the applied reserve, and `[ui] locale = "auto"` in the manager's
    // language.
    let deadline = Instant::now() + WAIT;
    let modes = loop {
        let json = install.detached(&[ORCH, "status", "--json"], false);
        assert_eq!(json.code, 0, "{json:?}");
        let modes = json.json()["modes"].clone();
        if modes["human_reserve_pct"] == 30 {
            break modes;
        }
        assert!(
            Instant::now() < deadline,
            "the applied reserve never showed: {modes}"
        );
        thread::sleep(Duration::from_millis(200));
    };
    assert_eq!(modes["locale"], "ko", "{modes}");
    assert!(manager.running());
}

/// Sends each of `lines` to the manager's socket from a process of its own, as a person at a
/// terminal when `terminal`, and returns the answers in order.
fn ask(install: &Install, terminal: bool, lines: &[String]) -> Vec<Value> {
    const ASK: &str = "import socket, sys\n\
for line in sys.argv[2:]:\n    \
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)\n    \
    s.settimeout(10)\n    \
    s.connect(sys.argv[1])\n    \
    s.sendall(line.encode() + b'\\n')\n    \
    print(s.makefile().readline().strip(), flush=True)\n    \
    s.close()\n";
    let helper = install.0.join("ask.py");
    fs::write(&helper, ASK).unwrap();
    let socket = install.socket();
    let mut argv = vec![
        "/usr/bin/python3",
        helper.to_str().unwrap(),
        socket.to_str().unwrap(),
    ];
    argv.extend(lines.iter().map(String::as_str));
    let ran = install.detached(&argv, terminal);
    assert_eq!(ran.code, 0, "{ran:?}");
    // Under `script` the terminal's own echo can come before an answer on its line.
    let answers: Vec<Value> = ran
        .stdout
        .lines()
        .filter_map(|l| l.find('{').map(|at| &l[at..]))
        .map(|l| serde_json::from_str(l.trim()).unwrap())
        .collect();
    assert_eq!(answers.len(), lines.len(), "{ran:?}");
    answers
}

const SNAPSHOT: &str = r#"{"v":1,"id":"q-1","op":"ux_query","args":{"name":"snapshot"}}"#;

fn act(id: &str, action: &str, item: &str, params: &str) -> String {
    format!(
        r#"{{"v":1,"id":"a-1","op":"ux_act","args":{{"request_id":"{id}","action":"{action}","item_id":{item},"target":null,"params":{{"kind":"{action}",{params}}},"expect":{{}}}}}}"#
    )
}

/// Whether `snapshot` shows the `control_apply:all` row.
fn shows_plan(snapshot: &Value) -> bool {
    let todo = &snapshot["result"]["todo"];
    ["decide_now", "fyi"]
        .iter()
        .flat_map(|list| todo[list].as_array().unwrap().iter())
        .any(|item| item["item_id"] == "control_apply:all")
}

#[test]
fn a_person_applies_the_control_folder_at_the_manager_socket() {
    let install = Install::new();
    let config = install.0.join("cfg");
    private_dir(&config);
    let control = config.join("control");
    control_folder(&control);
    fs::write(
        control.join("policy.toml"),
        "[quota]\nhuman_reserve_pct = 30\n",
    )
    .unwrap();
    let mut manager = install.manager_with(&[
        ("ORCH_CONFIG_HOME", config.to_str().unwrap()),
        ("LANG", "en_US.UTF-8"),
    ]);
    let modes = |snapshot: &Value| {
        assert_eq!(snapshot["ok"], true, "{snapshot}");
        let modes = &snapshot["result"]["modes"];
        (modes["human_reserve_pct"].clone(), modes["locale"].clone())
    };
    // DESIGN.md §32.2: before any apply, the defaults in the language `auto` gives `LANG`;
    // §27.4: the folder's plan shows as a row.
    let deadline = Instant::now() + WAIT;
    loop {
        let snapshot = &ask(&install, false, &[SNAPSHOT.into()])[0];
        assert_eq!(modes(snapshot), (20.into(), "en".into()), "{snapshot}");
        if shows_plan(snapshot) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the plan never showed: {snapshot}"
        );
        thread::sleep(Duration::from_millis(200));
    }
    // The row's hash, sent only to a screen of this contract version.
    let conn = orch_store::open(install.0.join("orch.db")).unwrap();
    let hash = orch_engine::manager::apply::plan(&conn, &control)
        .unwrap()
        .hash;
    // A person asks to apply it: a modal first, nothing applied yet.
    let apply = act(
        "r-1",
        "control_apply",
        r#""control_apply:all""#,
        &format!(r#""plan_hash":"{hash}""#),
    );
    let asked = ask(&install, true, &[apply, SNAPSHOT.into()]);
    assert_eq!(asked[0]["result"]["status"], "needs_confirm", "{asked:?}");
    assert_eq!(
        asked[0]["result"]["challenge"]["human_only"], true,
        "{asked:?}"
    );
    assert_eq!(modes(&asked[1]), (20.into(), "en".into()));
    assert!(shows_plan(&asked[1]));
    // They confirm it: applied, the row gone and the reserve the folder's.
    let challenge = &asked[0]["result"]["challenge"]["challenge_id"];
    let confirm = act(
        "r-2",
        "confirm",
        "null",
        &format!(r#""challenge_id":{challenge}"#),
    );
    let confirmed = ask(&install, true, &[confirm, SNAPSHOT.into()]);
    assert_eq!(confirmed[0]["result"]["status"], "done", "{confirmed:?}");
    assert!(!shows_plan(&confirmed[1]));
    assert_eq!(modes(&confirmed[1]), (30.into(), "en".into()));
    // A later step reads the folder and the applied policy again: the same.
    thread::sleep(Duration::from_millis(1500));
    let later = &ask(&install, false, &[SNAPSHOT.into()])[0];
    assert!(!shows_plan(later));
    assert_eq!(modes(later), (30.into(), "en".into()));
    assert!(manager.running());
}

#[test]
fn a_configuration_root_of_another_user_keeps_the_manager_from_starting() {
    use std::os::unix::fs::{MetadataExt, symlink};
    let install = Install::new();
    // `/usr` is the superuser's: nothing to check where the test runs as the superuser.
    let foreign = Path::new("/usr");
    if foreign.metadata().unwrap().uid() == install.0.metadata().unwrap().uid() {
        return;
    }
    // The root itself, or this user's link to it.
    let link = install.0.join("cfg-link");
    symlink(foreign, &link).unwrap();
    for root in [foreign, &link] {
        let mut command = install.resident();
        command.env("ORCH_CONFIG_HOME", root);
        let mut manager = Manager(command.spawn().unwrap());
        assert!(!manager.ended().success(), "{root:?}");
        let err = std::io::read_to_string(manager.0.stderr.take().unwrap()).unwrap();
        assert_eq!(err, "manager configuration root owned by another user\n");
        assert!(!install.socket().exists());
    }
}

#[test]
fn a_manager_without_home_finds_its_configuration_under_the_account_home() {
    // The state root is the test's; the configuration root, under the account's home, is
    // only read.
    let install = Install::new();
    let mut command = install.resident();
    command.env_remove("HOME");
    let mut manager = install.started(command);
    assert!(manager.running());
}

#[test]
fn a_configuration_path_that_is_not_text_keeps_the_manager_from_starting() {
    use std::os::unix::ffi::OsStringExt;
    let install = Install::new();
    let child = install
        .command(ORCH)
        .args(["__manager", "--resident-local", "R1", "/usr/bin/python3"])
        .env("ORCH_CONFIG_HOME", std::ffi::OsString::from_vec(vec![255]))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // A manager that starts anyway is killed when the test fails.
    let mut manager = Manager(child);
    assert!(!manager.ended().success());
    let err = std::io::read_to_string(manager.0.stderr.take().unwrap()).unwrap();
    assert_eq!(err, "invalid manager configuration path\n");
    assert!(!install.socket().exists());
}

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

/// The limits of the two sides of the human socket, which do not see each other's (see
/// docs/RUST_ARCHITECTURE.md §5). This does not compile once one is raised past another.
const _: () = {
    use orch_client::{ACTION_GREETING, ACTION_LIMIT, RENEW_EVERY};
    use orch_engine::human::handler::{HUMAN_WAIT, LEASE_TTL};
    use orch_engine::peercheck::PEER_PS_LIMIT;

    // The engine gives up its look at who connected half a second before the client of an
    // action gives up its wait for a greeting, so it always answers one that still listens.
    assert!(PEER_PS_LIMIT.as_millis() + 500 <= ACTION_GREETING.as_millis());
    // The client outwaits the manager, which may start on the action at the last moment.
    assert!(ACTION_GREETING.as_millis() + HUMAN_WAIT.as_millis() < ACTION_LIMIT.as_millis());
    // The screen renews no lease while an action of its own runs.
    assert!(RENEW_EVERY.as_millis() + ACTION_LIMIT.as_millis() < LEASE_TTL.as_millis());
};

/// The engine looks at every process before it reads what a connection sends (DESIGN.md §2.1).
/// On a busy machine that takes seconds, and the person's action must outlast it: an action
/// given up meanwhile shows as "nobody knows what became of it", though it never arrived.
#[test]
fn an_action_outlasts_a_slow_peer_check_and_arrives_once() {
    use orch_client::{EngineClient, SocketClient};
    use orch_contract::{ActionKind, ActionResponse, ActionStatus};
    use orch_engine::human::handler::Desk;
    use orch_engine::human::server::{HumanServer, PeerContext, ServerOptions};
    use orch_engine::peercheck::{PeerLevel, PeerVerdict};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let slow = Duration::from_millis(2500);
    let id = RandomState::new().hash_one(());
    let root = Path::new("/tmp").join(format!("orch-sl-{id:016x}"));
    private_dir(&root);
    let install = Install(root.canonicalize().unwrap());
    let (handler, desk) = Desk::pair(install.0.join("stop-request"), || 1_765_400_000.0);
    let checked = AtomicUsize::new(0);
    let server = HumanServer::bind(
        &install.socket(),
        Arc::new(handler),
        ServerOptions::new(Arc::new(move |_: &std::os::unix::net::UnixStream| {
            // The first connection is the screen's hello, the second one the action's.
            if checked.fetch_add(1, Ordering::SeqCst) == 1 {
                thread::sleep(slow);
            }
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
    let over = Arc::new(AtomicBool::new(false));
    let ended = Arc::clone(&over);
    let manager = thread::spawn(move || {
        let mut tickets = 0;
        loop {
            // Read before the look: what came before the end is still counted.
            let last = ended.load(Ordering::SeqCst);
            match desk.next(Duration::from_millis(20)) {
                Some(ticket) => {
                    tickets += 1;
                    ticket.answer(|req| {
                        Ok(ActionResponse {
                            request_id: req.request_id.clone(),
                            status: ActionStatus::Done,
                            receipt: None,
                            error: None,
                            challenge: None,
                            effects: Vec::new(),
                            result: None,
                        })
                    });
                }
                None if last => return tickets,
                None => {}
            }
        }
    });

    let mut client = SocketClient::new(install.socket());
    client.hello().unwrap();
    let started = Instant::now();
    let reply = client.act(&action(ActionKind::Pause, "r-pause"));
    let took = started.elapsed();
    // The connection threads have ended once the server has, so no ticket comes after.
    thread::sleep(slow.saturating_sub(took));
    stopper.stop();
    serving.join().unwrap().unwrap();
    over.store(true, Ordering::SeqCst);
    let tickets = manager.join().unwrap();
    assert_eq!(
        (reply.map(|r| r.status), tickets),
        (Ok(ActionStatus::Done), 1)
    );
    assert!(took >= slow, "{took:?}");
}

#[test]
fn a_resident_manager_backs_up_and_upgrades_a_version_3_database_once() {
    let install = Install::new();
    // Recreate orch.db at schema 3 (P1a) with R1 registered.
    let db_path = install.0.join("orch.db");
    for suffix in ["", "-wal", "-shm"] {
        let _ = fs::remove_file(format!("{}{suffix}", db_path.display()));
    }
    let repo = install.0.join("repos/R1.git");
    let git = Git::new(&install.0.join("gitconfig"), GitOptions::default()).unwrap();
    let baseline = Canonical::new(git, &repo).integrity_baseline().unwrap();
    let mut conn = orch_store::open(&db_path).unwrap();
    assert_eq!(orch_store::migrate_to(&mut conn, 3).unwrap(), 3);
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
    drop(conn);

    // First start: manager backs up V3 -> orch.db.v3.bak, upgrades orch.db to V4, warns once.
    let mut manager = install.manager();
    let json = install.detached(&[ORCH, "status", "--json"], false);
    assert_eq!(json.code, 0, "{json:?}");
    assert_eq!(json.json()["engine"]["state"], "running", "{json:?}");

    let backup = install.0.join("orch.db.v3.bak");
    assert!(backup.is_file(), "V3 backup must be created before upgrade");
    assert_eq!(
        fs::metadata(&backup).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let bak_conn = orch_store::open_read_only(&backup).unwrap();
    assert_eq!(orch_store::user_version(&bak_conn).unwrap(), 3);
    assert!(work::get_repo(&bak_conn, "R1").unwrap().is_some());
    drop(bak_conn);

    let live_conn = orch_store::open_read_only(&db_path).unwrap();
    assert_eq!(
        orch_store::user_version(&live_conn).unwrap(),
        orch_store::SCHEMA_VERSION
    );
    drop(live_conn);

    let stopped = install.detached(&[ORCH, "stop"], true);
    assert_eq!(stopped.code, 0, "{stopped:?}");
    assert!(manager.ended().success());
    let first_err = std::io::read_to_string(manager.0.stderr.take().unwrap()).unwrap();
    assert!(
        first_err.contains(&format!(
            "upgraded database schema from 3 to {}",
            orch_store::SCHEMA_VERSION
        )),
        "expected upgrade warning in stderr: {first_err:?}"
    );
    assert!(
        first_err.contains("orch.db.v3.bak"),
        "expected backup path in stderr: {first_err:?}"
    );

    // Clear the recorded stop so a second resident start stays running, and verify
    // an already-V4 database creates no second backup and prints no upgrade warning.
    let mut clear_conn = orch_store::open(&db_path).unwrap();
    orch_store::write(&mut clear_conn, |tx| {
        tx.execute("DELETE FROM stops", [])?;
        Ok(())
    })
    .unwrap();
    drop(clear_conn);

    let mut second = install.manager();
    let json = install.detached(&[ORCH, "status", "--json"], false);
    assert_eq!(json.code, 0, "{json:?}");
    let stopped = install.detached(&[ORCH, "stop"], true);
    assert_eq!(stopped.code, 0, "{stopped:?}");
    assert!(second.ended().success());
    let second_err = std::io::read_to_string(second.0.stderr.take().unwrap()).unwrap();
    assert!(
        !second_err.contains("upgraded database schema"),
        "unexpected second upgrade warning: {second_err:?}"
    );
    assert!(!install.0.join("orch.db.v3.bak.1").exists());
}

#[test]
fn a_resident_manager_refuses_to_upgrade_a_v3_database_with_needs_cards_goals() {
    let install = Install::new();
    let db_path = install.0.join("orch.db");
    for suffix in ["", "-wal", "-shm"] {
        let _ = fs::remove_file(format!("{}{suffix}", db_path.display()));
    }
    let repo = install.0.join("repos/R1.git");
    let git = Git::new(&install.0.join("gitconfig"), GitOptions::default()).unwrap();
    let baseline = Canonical::new(git, &repo).integrity_baseline().unwrap();
    let mut conn = orch_store::open(&db_path).unwrap();
    assert_eq!(orch_store::migrate_to(&mut conn, 3).unwrap(), 3);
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
        work::insert_goal(
            tx,
            &work::NewGoal {
                id: "G1",
                repo_id: "R1",
                prompt: "pending cards",
                state: "needs_cards",
                milestone: None,
                allowed_effects: &[],
                created_at: Some(1.0),
            },
            1.0,
        )?;
        kv_set(tx, "repo:R1:integrity", &baseline, 1.0)
    })
    .unwrap();
    drop(conn);

    // Resident manager refuses startup, leaves DB at V3, creates no backup, and offline status still reads it.
    let mut manager = Manager(install.resident().spawn().unwrap());
    assert!(!manager.ended().success());
    let err = std::io::read_to_string(manager.0.stderr.take().unwrap()).unwrap();
    assert!(
        err.contains("needs_cards"),
        "expected needs_cards refusal in stderr: {err:?}"
    );
    // It says what to do about them.
    assert!(err.contains("orch goal cancel"), "{err:?}");
    assert!(!install.socket().exists());
    assert!(!install.0.join("orch.db.v3.bak").exists());

    let ro = orch_store::open_read_only(&db_path).unwrap();
    assert_eq!(orch_store::user_version(&ro).unwrap(), 3);
    drop(ro);

    let offline = install.detached(&[ORCH, "status", "--json"], false);
    assert_eq!(offline.code, 3, "{offline:?}");
    assert_eq!(
        offline.json()["goals"].as_array().map(Vec::len),
        Some(1),
        "{offline:?}"
    );
}
