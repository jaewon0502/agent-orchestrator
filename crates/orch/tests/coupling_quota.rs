//! Coupling point 2 (PORTING.md S5b): the real TUI protocol driver
//! (`orch_tui::link::EngineLink<SocketClient>`) talks to the real Rust engine
//! (`HumanServer` + `EngineHandler` + `Board`) over a Unix domain socket for
//! schema 4 quota observations (`Snapshot.limits`, time-driven `Exact -> LowerBound -> Unknown`
//! transitions via `LimitUpsert`, and newly recorded observations).
#![cfg(unix)]

use std::fs;
use std::hash::{BuildHasher, RandomState};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use orch_client::{SocketAccess, SocketClient};
use orch_contract::limits::EXACT_FOR_S;
use orch_contract::{LimitObservation, QuotaKnowledge, QuotaSource};
use orch_engine::human::handler::{Board, Desk};
use orch_engine::human::server::{HumanServer, PeerContext, ServerOptions, Stopper};
use orch_engine::peercheck::{PeerLevel, PeerVerdict};
use orch_engine::quota::{AccountSpec, record_observation};
use orch_engine::uxview::EngineFacts;
use orch_tui::link::{EngineLink, LinkAccess, Sync};

const NOW: f64 = 1_765_400_000.0;
const WAIT: Duration = Duration::from_secs(5);

type Screen = EngineLink<SocketClient>;

fn private_dir(path: &Path) {
    fs::DirBuilder::new().mode(0o700).create(path).unwrap();
}

fn short_tmp(tag: &str) -> PathBuf {
    let n = RandomState::new().hash_one((std::process::id(), tag, Instant::now()));
    let dir = std::env::temp_dir().join(format!("orch-q-{tag}-{:08x}", n as u32));
    private_dir(&dir);
    dir
}

enum Command {
    PublishAt(f64, mpsc::Sender<()>),
    RecordAndPublish(LimitObservation, f64, mpsc::Sender<()>),
    Stop,
}

struct LiveEngine {
    root: PathBuf,
    socket: PathBuf,
    cmd_tx: mpsc::Sender<Command>,
    stopper: Stopper,
    server: Option<thread::JoinHandle<std::io::Result<()>>>,
    manager: Option<thread::JoinHandle<()>>,
}

impl LiveEngine {
    fn start(
        tag: &str,
        schema_version: u32,
        accounts: Vec<AccountSpec>,
        seed: Vec<LimitObservation>,
    ) -> Self {
        let root = short_tmp(tag);
        let db_path = root.join("orch.db");
        let socket = root.join("engine.sock");
        let stop_file = root.join("stop-request");

        let (handler, desk) = Desk::pair_with(stop_file, || NOW, Board::new());
        let mut conn = orch_store::open(&db_path).unwrap();
        orch_store::migrate_to(&mut conn, schema_version).unwrap();
        if schema_version >= 4 {
            for obs in seed {
                record_observation(&mut conn, &obs).unwrap();
            }
        }

        let facts = EngineFacts::new(format!("run-quota-{tag}"), NOW).with_quota_accounts(accounts);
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

        let (cmd_tx, cmd_rx) = mpsc::channel::<Command>();
        let manager = thread::spawn(move || {
            loop {
                if let Ok(cmd) = cmd_rx.try_recv() {
                    match cmd {
                        Command::PublishAt(at, ack) => {
                            desk.board().publish(&conn, &facts, at).unwrap();
                            let _ = ack.send(());
                        }
                        Command::RecordAndPublish(obs, at, ack) => {
                            record_observation(&mut conn, &obs).unwrap();
                            desk.board().publish(&conn, &facts, at).unwrap();
                            let _ = ack.send(());
                        }
                        Command::Stop => break,
                    }
                }
                if let Some(ticket) = desk.next(Duration::from_millis(10)) {
                    ticket.answer(|req| desk.board().answer(&mut conn, &facts, req, 0, NOW));
                }
            }
        });

        Self {
            root,
            socket,
            cmd_tx,
            stopper,
            server: Some(serving),
            manager: Some(manager),
        }
    }

    fn publish_at(&self, at: f64) {
        let (tx, rx) = mpsc::channel();
        self.cmd_tx.send(Command::PublishAt(at, tx)).unwrap();
        rx.recv_timeout(WAIT).unwrap();
    }

    fn record_and_publish(&self, obs: LimitObservation, at: f64) {
        let (tx, rx) = mpsc::channel();
        self.cmd_tx
            .send(Command::RecordAndPublish(obs, at, tx))
            .unwrap();
        rx.recv_timeout(WAIT).unwrap();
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
        let _ = self.cmd_tx.send(Command::Stop);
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

fn poll_until(link: &mut Screen, mut pred: impl FnMut(&Screen) -> bool) {
    let deadline = Instant::now() + WAIT;
    loop {
        if pred(link) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for quota update"
        );
        let _ = link.poll();
        thread::sleep(Duration::from_millis(15));
    }
}

#[test]
fn quota_limits_project_and_age_live_over_real_socket() {
    let accounts = vec![
        AccountSpec {
            account: "codex-main".to_owned(),
            vendor: "openai".to_owned(),
            unobserved_source: QuotaSource::Probe,
            concurrency_cap: Some(2),
        },
        AccountSpec {
            account: "claude-main".to_owned(),
            vendor: "anthropic".to_owned(),
            unobserved_source: QuotaSource::None,
            concurrency_cap: Some(1),
        },
    ];
    let obs_at = NOW - 300.0;
    let resets_at = NOW + 3_600.0;
    let seed = vec![LimitObservation {
        account: "codex-main".to_owned(),
        window: "5h".to_owned(),
        used_frac: 0.42,
        resets_at: Some(resets_at),
        observed_at: obs_at,
        source: QuotaSource::Probe,
    }];

    let engine = LiveEngine::start("live", 4, accounts, seed);
    let mut link = engine.connect();

    // 1. Initial snapshot carries both the Exact observed row and the Unknown unobserved row.
    let snap = link.snapshot().expect("initial snapshot");
    assert_eq!(snap.limits.len(), 2);
    assert_eq!(snap.limits[0].account, "codex-main");
    assert_eq!(snap.limits[0].window.as_deref(), Some("5h"));
    assert_eq!(snap.limits[0].knowledge, QuotaKnowledge::Exact);
    assert_eq!(snap.limits[0].used_pct, Some(42.0));
    assert_eq!(snap.limits[0].concurrency_cap, None);
    assert_eq!(snap.limits[1].account, "claude-main");
    assert_eq!(snap.limits[1].window, None);
    assert_eq!(snap.limits[1].knowledge, QuotaKnowledge::Unknown);
    assert_eq!(snap.limits[1].concurrency_cap, Some(1));

    // 2. Advancing past EXACT_FOR_S without any DB write transitions Exact -> LowerBound.
    let lower_bound_at = obs_at + EXACT_FOR_S + 1.0;
    engine.publish_at(lower_bound_at);
    poll_until(&mut link, |l| {
        l.snapshot().is_some_and(|s| {
            s.limits.first().is_some_and(|r| {
                r.knowledge == QuotaKnowledge::LowerBound
                    && r.used_pct == Some(42.0)
                    && r.concurrency_cap.is_none()
            })
        })
    });

    // 3. Reaching resets_at without any DB write transitions LowerBound -> Unknown + cap.
    engine.publish_at(resets_at);
    poll_until(&mut link, |l| {
        l.snapshot().is_some_and(|s| {
            s.limits.first().is_some_and(|r| {
                r.knowledge == QuotaKnowledge::Unknown
                    && r.used_pct.is_none()
                    && r.concurrency_cap == Some(2)
            })
        })
    });

    // 4. Recording a fresh probe observation transitions back to Exact with the new percentage.
    let fresh_at = resets_at + 60.0;
    engine.record_and_publish(
        LimitObservation {
            account: "codex-main".to_owned(),
            window: "5h".to_owned(),
            used_frac: 0.15,
            resets_at: Some(fresh_at + 18_000.0),
            observed_at: fresh_at,
            source: QuotaSource::Probe,
        },
        fresh_at,
    );
    poll_until(&mut link, |l| {
        l.snapshot().is_some_and(|s| {
            s.limits.first().is_some_and(|r| {
                r.knowledge == QuotaKnowledge::Exact
                    && r.used_pct == Some(15.0)
                    && r.concurrency_cap.is_none()
            })
        })
    });
}

#[test]
fn quota_limits_degrade_safely_on_schema_3_database() {
    let accounts = vec![AccountSpec {
        account: "claude-main".to_owned(),
        vendor: "anthropic".to_owned(),
        unobserved_source: QuotaSource::None,
        concurrency_cap: Some(1),
    }];
    let engine = LiveEngine::start("v3", 3, accounts, Vec::new());
    let link = engine.connect();
    let snap = link.snapshot().expect("initial snapshot");
    assert_eq!(snap.limits.len(), 1);
    assert_eq!(snap.limits[0].account, "claude-main");
    assert_eq!(snap.limits[0].knowledge, QuotaKnowledge::Unknown);
    assert_eq!(snap.limits[0].concurrency_cap, Some(1));
}
