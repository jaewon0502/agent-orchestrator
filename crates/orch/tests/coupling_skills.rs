//! Coupling point 2 (PORTING.md S5b): the real TUI protocol driver
//! (`orch_tui::link::EngineLink<SocketClient>`) talks to the real Rust engine
//! (`HumanServer` + `EngineHandler` + `Board`) over a Unix domain socket for
//! `skills_confirm:scan` FYI emission, `ux_query("skills", {})`, atomic `SkillsConfirm`
//! (including mid-review on-disk edit -> `Stale`), live `TodoRemoved`, `SkillSetExcluded`,
//! and post-confirm edit -> `Changed` re-surfacing.
#![cfg(unix)]

use std::fs;
use std::hash::{BuildHasher, RandomState};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use orch_client::{SocketAccess, SocketClient};
use orch_contract::{ActionStatus, MessageKey, Scalar, SkillSource, SkillState, TodoKind};
use orch_engine::human::handler::{Board, Desk};
use orch_engine::human::server::{HumanServer, PeerContext, ServerOptions, Stopper};
use orch_engine::peercheck::{PeerLevel, PeerVerdict};
use orch_engine::skills::sync_skills;
use orch_engine::uxview::EngineFacts;
use orch_tui::link::{EngineLink, LinkAccess, Sync};

const NOW: f64 = 1_765_400_000.0;

type Screen = EngineLink<SocketClient>;

fn private_dir(path: &Path) {
    fs::DirBuilder::new().mode(0o700).create(path).unwrap();
}

fn short_tmp(tag: &str) -> PathBuf {
    let n = RandomState::new().hash_one((std::process::id(), tag, Instant::now()));
    let dir = std::env::temp_dir().join(format!("orch-sk-{tag}-{:08x}", n as u32));
    private_dir(&dir);
    dir
}

struct LiveEngine {
    root: PathBuf,
    claude_skills: PathBuf,
    codex_skills: PathBuf,
    socket: PathBuf,
    rescan_tx: mpsc::Sender<mpsc::SyncSender<()>>,
    stop: Arc<AtomicBool>,
    stopper: Stopper,
    server: Option<thread::JoinHandle<std::io::Result<()>>>,
    manager: Option<thread::JoinHandle<()>>,
}

impl LiveEngine {
    fn start() -> Self {
        let root = short_tmp("live");
        let claude_skills = root.join("claude_skills");
        let codex_skills = root.join("codex_skills");
        fs::create_dir_all(claude_skills.join("alpha")).unwrap();
        fs::create_dir_all(codex_skills.join("beta")).unwrap();
        fs::write(
            claude_skills.join("alpha").join("SKILL.md"),
            "---\nname: alpha\ndescription: first skill\n---\nFollow workspace conventions.\n",
        )
        .unwrap();
        fs::write(
            codex_skills.join("beta").join("SKILL.md"),
            "---\nname: beta\ndescription: second skill\n---\nCheck unit tests before finish.\n",
        )
        .unwrap();

        let db_path = root.join("orch.db");
        let socket = root.join("engine.sock");
        let stop_file = root.join("stop-request");
        let (handler, desk) = Desk::pair_with(stop_file, || NOW, Board::new());

        let roots = vec![
            (SkillSource::Claude, claude_skills.clone()),
            (SkillSource::Codex, codex_skills.clone()),
        ];

        let mut conn = orch_store::open(&db_path).unwrap();
        orch_store::migrate(&mut conn).unwrap();
        sync_skills(&mut conn, &roots, NOW - 30.0).unwrap();

        let facts = EngineFacts::new("run-skills", NOW);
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

        let (rescan_tx, rescan_rx) = mpsc::channel::<mpsc::SyncSender<()>>();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let manager = thread::spawn(move || {
            let mut step = 1.0;
            while !stop_flag.load(Ordering::SeqCst) {
                while let Ok(ack) = rescan_rx.try_recv() {
                    let now = NOW + step;
                    step += 1.0;
                    sync_skills(&mut conn, &roots, now).unwrap();
                    desk.board().publish(&conn, &facts, now).unwrap();
                    let _ = ack.send(());
                }
                if let Some(ticket) = desk.next(Duration::from_millis(10)) {
                    let now = NOW + step;
                    step += 1.0;
                    ticket.answer(|req| desk.board().answer(&mut conn, &facts, req, 0, now));
                }
            }
        });

        Self {
            root,
            claude_skills,
            codex_skills,
            socket,
            rescan_tx,
            stop,
            stopper,
            server: Some(serving),
            manager: Some(manager),
        }
    }

    fn rescan(&self) {
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        self.rescan_tx.send(ack_tx).unwrap();
        ack_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("manager rescan ack");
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
        self.stop.store(true, Ordering::SeqCst);
        self.stopper.stop();
        if let Some(h) = self.manager.take() {
            let _ = h.join();
        }
        if let Some(h) = self.server.take() {
            let _ = h.join();
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn wait_until(link: &mut Screen, mut pred: impl FnMut(&Screen) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if pred(link) {
            return;
        }
        let _ = link.poll();
        thread::sleep(Duration::from_millis(15));
    }
    assert!(pred(link), "timed out waiting for live snapshot update");
}

#[test]
fn skills_fyi_confirm_stale_exclusion_and_change_detection_couple_over_real_socket() {
    let engine = LiveEngine::start();
    let mut link = engine.connect();

    // 1. Initial snapshot shows skills_confirm:scan in todo.fyi with 2 new, 0 changed.
    let fyi_item = link
        .snapshot()
        .unwrap()
        .todo
        .fyi
        .iter()
        .find(|item| item.item_id == "skills_confirm:scan")
        .cloned()
        .expect("skills_confirm:scan FYI row");
    assert_eq!(fyi_item.kind, TodoKind::SkillsConfirm);
    assert_eq!(fyi_item.title.key, MessageKey::TodoSkillsConfirmTitle);
    assert_eq!(fyi_item.title.args.get("new"), Some(&Scalar::Int(2)));
    assert_eq!(fyi_item.title.args.get("changed"), Some(&Scalar::Int(0)));

    let catalog = link.skills().unwrap();
    assert_eq!(catalog.len(), 2);
    assert!(catalog.iter().all(|s| s.state == SkillState::Pending));

    // 2. Edit beta/SKILL.md on disk WITHOUT rescanning -> SkillsConfirm returns Stale atomically.
    fs::write(
        engine.codex_skills.join("beta").join("SKILL.md"),
        "---\nname: beta\ndescription: second skill\n---\nModified during review.\n",
    )
    .unwrap();
    let stale_resp = link
        .confirm_skills("req-stale".into(), Some(&fyi_item), &catalog)
        .unwrap();
    assert_eq!(stale_resp.status, ActionStatus::Stale);
    assert!(stale_resp.error.is_none());

    // Neither skill was confirmed and the FYI row remains present.
    let still_pending = link.skills().unwrap();
    assert!(still_pending.iter().all(|s| s.state == SkillState::Pending));
    assert!(
        link.snapshot()
            .unwrap()
            .todo
            .fyi
            .iter()
            .any(|item| item.item_id == "skills_confirm:scan")
    );

    // 3. Rescan picks up beta's updated hash; confirming the fresh catalog succeeds and removes FYI.
    engine.rescan();
    let fresh = link.skills().unwrap();
    assert_ne!(fresh[1].sha256, catalog[1].sha256);
    let current_fyi = link
        .snapshot()
        .unwrap()
        .todo
        .fyi
        .iter()
        .find(|item| item.item_id == "skills_confirm:scan")
        .cloned()
        .expect("skills_confirm:scan still open before confirm");
    let ok_resp = link
        .confirm_skills("req-confirm-ok".into(), Some(&current_fyi), &fresh)
        .unwrap();
    assert_eq!(ok_resp.status, ActionStatus::Done);
    assert!(ok_resp.error.is_none());

    wait_until(&mut link, |l| {
        !l.snapshot()
            .unwrap()
            .todo
            .fyi
            .iter()
            .any(|item| item.item_id == "skills_confirm:scan")
    });
    let confirmed = link.skills().unwrap();
    assert!(confirmed.iter().all(|s| s.state == SkillState::Confirmed));

    // 4. SkillSetExcluded disables and restores a confirmed skill cleanly.
    let alpha_id = confirmed[0].skill_id.clone();
    let disable_resp = link
        .set_skill_excluded("req-disable".into(), &alpha_id, true)
        .unwrap();
    assert_eq!(disable_resp.status, ActionStatus::Done);
    assert_eq!(link.skills().unwrap()[0].state, SkillState::Disabled);

    let enable_resp = link
        .set_skill_excluded("req-enable".into(), &alpha_id, false)
        .unwrap();
    assert_eq!(enable_resp.status, ActionStatus::Done);
    assert_eq!(link.skills().unwrap()[0].state, SkillState::Confirmed);

    // 5. Editing a confirmed skill and rescanning transitions it to Changed and re-emits FYI.
    fs::write(
        engine.claude_skills.join("alpha").join("SKILL.md"),
        "---\nname: alpha\ndescription: first skill\n---\nUpdated rules after confirmation.\n",
    )
    .unwrap();
    engine.rescan();
    wait_until(&mut link, |l| {
        l.snapshot().unwrap().todo.fyi.iter().any(|item| {
            item.item_id == "skills_confirm:scan"
                && item.title.args.get("new") == Some(&Scalar::Int(0))
                && item.title.args.get("changed") == Some(&Scalar::Int(1))
        })
    });
    let changed_catalog = link.skills().unwrap();
    assert_eq!(changed_catalog[0].state, SkillState::Changed);
    assert_eq!(changed_catalog[1].state, SkillState::Confirmed);
}
