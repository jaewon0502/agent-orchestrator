//! Coupling point 2 (PORTING.md S5b): the real TUI protocol driver
//! (`orch_tui::link::EngineLink<SocketClient>`) talks to the real Rust engine
//! (`HumanServer` + `EngineHandler` + `Board`) over a Unix domain socket for
//! `ux_query("folder", {path})` and `ux_query("doctor", {})` (DESIGN.md §22.4, §25.1, §27.10).
#![cfg(unix)]

use std::fs;
use std::hash::{BuildHasher, RandomState};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::thread;

use orch_client::{SocketAccess, SocketClient};
use orch_contract::{CliDetect, DockerDetect, DoctorReport, FolderKind, LoginState, QuotaSource};
use orch_engine::human::handler::{Board, Desk};
use orch_engine::human::server::{HumanServer, PeerContext, ServerOptions, Stopper};
use orch_engine::peercheck::{PeerLevel, PeerVerdict};
use orch_engine::phase0::folder::FolderGuard;
use orch_engine::uxview::EngineFacts;
use orch_engine::uxview::doctor::{DoctorInputs, doctor_report, save_last_report};
use orch_tui::link::{EngineLink, LinkAccess, LinkError, Sync};

const NOW: f64 = 1_765_400_000.0;

type Screen = EngineLink<SocketClient>;

fn private_dir(path: &Path) {
    fs::DirBuilder::new().mode(0o700).create(path).unwrap();
}

fn git(repo: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn sample_doctor_report() -> DoctorReport {
    doctor_report(DoctorInputs {
        at: NOW,
        clis: vec![
            CliDetect {
                harness: "claude".into(),
                path_display: Some("/usr/local/bin/claude".into()),
                version: Some("1.2.3".into()),
                tested: true,
                adapter: "available".into(),
                login: LoginState::Ok,
                credential: "ok".into(),
                model_tiers: Some(3),
                quota_source: QuotaSource::Passive,
                catalog_source: "observed".into(),
            },
            CliDetect {
                harness: "gemini".into(),
                path_display: Some("/usr/local/bin/gemini".into()),
                version: Some("0.5.0".into()),
                tested: true,
                adapter: "detect_only".into(),
                login: LoginState::Unknown,
                credential: "unknown".into(),
                model_tiers: None,
                quota_source: QuotaSource::None,
                catalog_source: "none".into(),
            },
        ],
        docker: DockerDetect {
            installed: true,
            running: true,
            version: Some("27.1.1".into()),
            memory_gib: Some(8.0),
        },
        git_ok: true,
        loose_secret_accounts: Vec::new(),
        limits: Vec::new(),
        skills: Vec::new(),
        idle_rules: Vec::new(),
    })
}

struct LiveEngine {
    root: PathBuf,
    state_root: PathBuf,
    config_root: PathBuf,
    home: PathBuf,
    socket: PathBuf,
    desk: Desk,
    conn: orch_store::Connection,
    facts: EngineFacts,
    stopper: Stopper,
    server: Option<thread::JoinHandle<std::io::Result<()>>>,
}

impl LiveEngine {
    fn start() -> Self {
        let id = RandomState::new().hash_one(());
        let root = Path::new("/tmp").join(format!("orch-cfdoc-{id:016x}"));
        private_dir(&root);
        let root = root.canonicalize().unwrap();
        let state_root = root.join("state");
        let config_root = root.join("config");
        let home = root.join("home");
        private_dir(&state_root);
        private_dir(&config_root);
        private_dir(&home);

        let socket = root.join("human.sock");
        let stop_file = root.join("stop-request");
        let guard = FolderGuard::new(state_root.clone(), config_root.clone(), Some(home.clone()));
        let board = Board::new().with_folder_guard(guard);
        let (handler, desk) = Desk::pair_with(stop_file, || NOW, board);

        let mut conn = orch_store::open(state_root.join("orch.db")).unwrap();
        orch_store::migrate(&mut conn).unwrap();
        let facts = EngineFacts::new("run-folder-doctor", NOW);
        desk.board().publish(&conn, &facts, NOW).unwrap();

        let server = HumanServer::bind(
            &socket,
            Arc::new(handler),
            ServerOptions::new(Arc::new(|_: &UnixStream| {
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

        Self {
            root,
            state_root,
            config_root,
            home,
            socket,
            desk,
            conn,
            facts,
            stopper,
            server: Some(serving),
        }
    }

    fn connect(&self) -> Screen {
        let client = SocketClient::foreground(self.socket.clone());
        let mut link = EngineLink::new(client).with_access(|client| match client.access() {
            Some(SocketAccess::Operate) => LinkAccess::Operate {
                leased: client.has_lease(),
            },
            Some(SocketAccess::StopOnly) => LinkAccess::StopOnly,
            _ => LinkAccess::ReadOnly,
        });
        assert_eq!(link.connect(), Ok(Sync::Snapshot));
        assert!(link.client_mut().has_lease());
        link
    }
}

impl Drop for LiveEngine {
    fn drop(&mut self) {
        self.stopper.stop();
        if let Some(h) = self.server.take() {
            let _ = h.join();
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn folder_and_doctor_queries_couple_cleanly_between_tui_and_engine() {
    let mut engine = LiveEngine::start();
    let mut link = engine.connect();

    // Before any doctor report is saved, `doctor` returns UnknownQuery without disconnecting.
    assert_eq!(link.doctor(), Err(LinkError::UnknownQuery));
    assert!(link.client_mut().has_lease());

    // Save a valid DoctorReport and republish -> `link.doctor()` passes all TUI invariants.
    let expected = sample_doctor_report();
    save_last_report(&mut engine.conn, &expected, NOW).unwrap();
    engine
        .desk
        .board()
        .publish(&engine.conn, &engine.facts, NOW + 1.0)
        .unwrap();
    let got = link.doctor().unwrap();
    assert_eq!(got, expected);

    // Prepare empty, plain, and git project folders under the test home.
    let empty_dir = engine.home.join("empty-proj");
    let plain_dir = engine.home.join("plain-proj");
    let git_dir = engine.home.join("git-proj");
    fs::create_dir_all(&empty_dir).unwrap();
    fs::create_dir_all(&plain_dir).unwrap();
    fs::write(plain_dir.join("notes.txt"), "hello\n").unwrap();
    fs::create_dir_all(&git_dir).unwrap();
    fs::write(git_dir.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
    fs::write(git_dir.join("main.rs"), "fn main() {}\n").unwrap();
    git(&git_dir, &["init", "-b", "main"]);
    git(&git_dir, &["config", "user.name", "test"]);
    git(&git_dir, &["config", "user.email", "test@example.com"]);
    git(&git_dir, &["add", "."]);
    git(&git_dir, &["commit", "-m", "init"]);
    fs::write(git_dir.join("dirty.rs"), "// dirty\n").unwrap();

    let empty = link.folder(empty_dir.to_str().unwrap()).unwrap();
    assert_eq!(empty.kind, FolderKind::Empty);
    assert_eq!(empty.path_display, "~/empty-proj");

    let plain = link.folder(plain_dir.to_str().unwrap()).unwrap();
    assert_eq!(plain.kind, FolderKind::Plain);
    assert_eq!(plain.path_display, "~/plain-proj");

    let git_info = link.folder(git_dir.to_str().unwrap()).unwrap();
    assert_eq!(git_info.kind, FolderKind::Git);
    assert_eq!(git_info.path_display, "~/git-proj");
    assert_eq!(git_info.default_branch.as_deref(), Some("main"));
    assert_eq!(git_info.dirty_files, Some(1));
    assert!(git_info.manifests.iter().any(|m| m == "Cargo.toml"));
    assert!(git_info.languages.iter().any(|l| l == "rust"));

    // State root, config root, and home itself are refused.
    for forbidden in [&engine.state_root, &engine.config_root, &engine.home] {
        let info = link.folder(forbidden.to_str().unwrap()).unwrap();
        assert_eq!(info.kind, FolderKind::Refused, "{forbidden:?}: {info:?}");
    }
    assert!(link.client_mut().has_lease());
}
