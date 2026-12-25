//! Coupling point 2 (PORTING.md S5b): the real TUI protocol driver
//! (`orch_tui::link::EngineLink<SocketClient>`) talks to the real Rust engine
//! (`HumanServer` + `EngineHandler` + `Board`) over a Unix domain socket for Phase 0
//! Screen 0–3 queries and actions:
//! - `Snapshot.phase0` projection and incremental `GoalUpsert` / `GoalPhase` / `Phase0Update`,
//! - `ux_query("blueprint")` (latest & explicit version) and `ux_query("plan")`,
//! - `Phase0Start` (with `0600` redacted attachment), `Phase0Answer`, `Phase0QuestionsDone`,
//!   `Phase0Cancel`,
//! - `BlueprintSetPlaybook`, `BlueprintConfirm` (CAS stale rejection, violation payload, confirm),
//!   `BlueprintCancel` (Enter confirmation modal + stale CAS preflight),
//! - `PrepareRetry`, `PrepareBackToBlueprint`, `PrepareCancel`,
//! - `LaunchNow`, `LaunchHold`, `LaunchSeedOnly`.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::hash::{BuildHasher, RandomState};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use orch_client::{EngineClient as _, SocketAccess, SocketClient, read_snapshot};
use orch_contract::{
    ActionKind, ActionParams, ActionRequest, ActionResult, ActionSpec, ActionStatus, AnswerChoice,
    ApprovalMode, AttachmentIn, Blueprint, BlueprintRef, CardKind, CardState, Check, DisplayText,
    EstimateTier, EtaEstimate, Expect, FailureMenu, GoalPhase, LimitSafety, MessageKey, Milestone,
    PlainMessageRef, PlanCard, PlanPreview, PlaybookKind, PrepareProgress, PrepareStep, Question,
    QuestionOption, QuestionTopic, StepStatus, TOP_FOLDER, TargetRef, TextOrigin, WorkZone,
    ids::Kind,
};
use orch_engine::human::handler::{Board, Desk};
use orch_engine::human::server::{HumanServer, PeerContext, ServerOptions, Stopper};
use orch_engine::peercheck::{PeerLevel, PeerVerdict};
use orch_engine::phase0::blueprint::{canonical_blueprint_hash, save_blueprint};
use orch_engine::phase0::session::{set_plan_preview, set_questions, update_prepare};
use orch_engine::uxview::EngineFacts;
use orch_tui::link::{EngineLink, LinkAccess, Sync};
use serde_json::Value;

const NOW: f64 = 1_765_400_000.0;

type Screen = EngineLink<SocketClient>;

fn private_dir(path: &Path) {
    fs::DirBuilder::new().mode(0o700).create(path).unwrap();
}

fn short_tmp(tag: &str) -> PathBuf {
    let n = RandomState::new().hash_one((std::process::id(), tag, Instant::now()));
    let dir = std::env::temp_dir().join(format!("orch-p0-{tag}-{:08x}", n as u32));
    private_dir(&dir);
    dir
}

/// A person opens the screen in their project's folder, and a start checks the folder it is
/// open in. The checkout these tests run in is no such folder: CI's is a shallow clone.
fn open_in_an_empty_folder() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| std::env::set_current_dir(short_tmp("here")).unwrap());
}

fn run_git(dir: &Path, args: &[&str]) {
    let mut cmd = Command::new("git");
    for (k, _) in std::env::vars_os() {
        if k.to_str().is_some_and(|s| s.starts_with("GIT_")) {
            cmd.env_remove(k);
        }
    }
    let out = cmd
        .current_dir(dir)
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(args)
        .output()
        .expect("git spawn");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn setup_repo(root: &Path) -> (PathBuf, PathBuf) {
    let src = root.join("src");
    let can = root.join("can.git");
    fs::create_dir_all(&src).unwrap();
    run_git(&src, &["init", "-b", "main"]);
    run_git(&src, &["config", "user.name", "Tester"]);
    run_git(&src, &["config", "user.email", "tester@example.com"]);
    fs::write(src.join("README.md"), "hello\n").unwrap();
    run_git(&src, &["add", "README.md"]);
    run_git(&src, &["commit", "-m", "init"]);
    run_git(
        root,
        &[
            "clone",
            "--bare",
            src.to_str().unwrap(),
            can.to_str().unwrap(),
        ],
    );
    (src, can)
}

fn pmsg(key: MessageKey) -> PlainMessageRef {
    PlainMessageRef {
        key,
        args: BTreeMap::new(),
    }
}

fn dt(text: &str) -> DisplayText {
    DisplayText::new(text, TextOrigin::Model)
}

fn sample_questions() -> Vec<Question> {
    vec![
        Question {
            question_id: "q1".to_owned(),
            topic: QuestionTopic::Scope,
            prompt: dt("Output format?"),
            options: vec![
                QuestionOption {
                    n: 1,
                    text: dt("JSON"),
                    recommended: true,
                },
                QuestionOption {
                    n: 2,
                    text: dt("YAML"),
                    recommended: false,
                },
                QuestionOption {
                    n: 3,
                    text: dt("TOML"),
                    recommended: false,
                },
            ],
            answer: None,
        },
        Question {
            question_id: "q2".to_owned(),
            topic: QuestionTopic::Constraint,
            prompt: dt("Extra constraints?"),
            options: vec![
                QuestionOption {
                    n: 1,
                    text: dt("Minimal"),
                    recommended: true,
                },
                QuestionOption {
                    n: 2,
                    text: dt("Full"),
                    recommended: false,
                },
                QuestionOption {
                    n: 3,
                    text: dt("Strict"),
                    recommended: false,
                },
            ],
            answer: None,
        },
    ]
}

fn scenario_blueprint(goal_id: &str, version: i64, overlapping_zones: bool) -> Blueprint {
    let parsed: Value =
        serde_json::from_str(include_str!("../../orch-mock/scenarios/s1_web.json")).unwrap();
    let mut bp: Blueprint = parsed["script"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|item| {
            let v = item["event"]["session"].get("blueprint")?;
            (!v.is_null()).then(|| serde_json::from_value(v.clone()).unwrap())
        })
        .expect("scenario blueprint");
    bp.goal_id = goal_id.to_owned();
    // It names no proof, as only the engine's own design may.
    bp.origin = TextOrigin::Engine;
    bp.version = version;
    bp.created_at = NOW + 10.0;
    bp.confirmed = None;
    // The engine sends no screen a design in folders until the screens show them (§27.1).
    let contracts = &mut bp.contracts;
    for check in &mut contracts.verification.checks {
        if let Check::JUnitCheck(check) = check {
            check.cwd = TOP_FOLDER.into();
        }
    }
    for package in &mut contracts.environment.packages {
        package.cwd = TOP_FOLDER.into();
    }
    if overlapping_zones {
        bp.contracts.work.zones = vec![
            WorkZone {
                zone_id: "z1".to_owned(),
                name: dt("API"),
                owns_paths: vec!["src/**".to_owned()],
            },
            WorkZone {
                zone_id: "z2".to_owned(),
                name: dt("Core"),
                owns_paths: vec!["src/lib.rs".to_owned()],
            },
        ];
    } else {
        bp.contracts.work.zones = vec![WorkZone {
            zone_id: "z1".to_owned(),
            name: dt("Core"),
            owns_paths: vec!["src/**".to_owned()],
        }];
    }
    bp.hash = canonical_blueprint_hash(&bp).unwrap();
    bp
}

fn sample_eta(stage: &str) -> EtaEstimate {
    EtaEstimate {
        stage: stage.to_owned(),
        elapsed_s: 0,
        min_s: None,
        max_s: None,
        tier: Some(EstimateTier::Short),
        provisional: true,
        overrun_reason: None,
        from_history: false,
    }
}

fn sample_plan(playbook: PlaybookKind) -> PlanPreview {
    PlanPreview {
        cards: vec![
            PlanCard {
                card_id: None,
                slug: "setup".to_owned(),
                title: dt("Create scaffold"),
                kind: CardKind::Build,
                milestone: Milestone::M1,
                zone_id: Some("z1".to_owned()),
                depends_on: Vec::new(),
                playbook,
                arena: false,
                requirement_ids: None,
                difficulty: None,
                route: None,
                model: None,
                skills: None,
                notes: None,
            },
            PlanCard {
                card_id: None,
                slug: "impl".to_owned(),
                title: dt("Implement command"),
                kind: CardKind::Build,
                milestone: Milestone::M1,
                zone_id: Some("z1".to_owned()),
                depends_on: vec!["setup".to_owned()],
                playbook,
                arena: false,
                requirement_ids: None,
                difficulty: None,
                route: None,
                model: None,
                skills: None,
                notes: None,
            },
        ],
        review_rounds: 1,
        violations: Vec::new(),
        m1_eta: sample_eta("m1"),
        total_eta: sample_eta("total"),
        limit_safety: LimitSafety::Ok,
        one_way: None,
    }
}

fn sample_prep_failure() -> (PrepareProgress, FailureMenu) {
    let progress = PrepareProgress {
        steps: vec![
            (PrepareStep::Canonical, StepStatus::Ok),
            (PrepareStep::Environment, StepStatus::Failed),
        ],
        failed_detail: None,
        log_tail: Vec::new(),
        skipped_detail: None,
        suites_left_out: None,
    };
    let failure = FailureMenu {
        menu: "prepare".to_owned(),
        actions: vec![
            ActionSpec {
                key: "r".to_owned(),
                label: pmsg(MessageKey::ActionPrepareRetryLabel),
                action: Some(ActionKind::PrepareRetry),
                query: None,
                copy: None,
                needs_confirm: false,
                human_only: false,
                destructive: false,
                params: Vec::new(),
            },
            ActionSpec {
                key: "b".to_owned(),
                label: pmsg(MessageKey::ActionPrepareBackToBlueprintLabel),
                action: Some(ActionKind::PrepareBackToBlueprint),
                query: None,
                copy: None,
                needs_confirm: false,
                human_only: false,
                destructive: false,
                params: Vec::new(),
            },
            ActionSpec {
                key: "c".to_owned(),
                label: pmsg(MessageKey::ActionPrepareCancelLabel),
                action: Some(ActionKind::PrepareCancel),
                query: None,
                copy: None,
                needs_confirm: false,
                human_only: false,
                destructive: false,
                params: Vec::new(),
            },
        ],
    };
    (progress, failure)
}

enum MgmtCmd {
    SetQuestions(String, Vec<Question>, mpsc::Sender<()>),
    SaveBlueprint(Box<Blueprint>, mpsc::Sender<Blueprint>),
    SetPrepFailed(String, mpsc::Sender<()>),
    SetPlan(String, Box<PlanPreview>, mpsc::Sender<()>),
    SetPhasePlanning(String, mpsc::Sender<()>),
    ListCards(String, mpsc::Sender<Vec<(String, String, String)>>),
}

struct LiveEngine {
    root: PathBuf,
    state_root: PathBuf,
    sock: PathBuf,
    mgmt: mpsc::Sender<MgmtCmd>,
    done: Arc<AtomicBool>,
    stopper: Stopper,
    manager: Option<thread::JoinHandle<()>>,
    server: Option<thread::JoinHandle<()>>,
}

impl LiveEngine {
    fn start(tag: &str) -> Self {
        let root = short_tmp(tag);
        let state_root = root.join("state");
        private_dir(&state_root);
        let db = state_root.join("orch.db");
        let sock = state_root.join("human.sock");
        let stop_file = state_root.join("stop-requested");
        let (src, can) = setup_repo(&root);

        let mut conn = orch_store::open(&db).unwrap();
        orch_store::migrate(&mut conn).unwrap();
        orch_store::write(&mut conn, |tx| {
            tx.execute(
                "INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at) \
                 VALUES ('R1', ?1, ?2, 'main', ?3)",
                (src.to_str().unwrap(), can.to_str().unwrap(), NOW),
            )?;
            Ok(())
        })
        .unwrap();

        let board = Board::new().with_state_root(state_root.clone());
        let facts = EngineFacts::new("run-p0", NOW);
        board.publish(&conn, &facts, NOW).unwrap();
        let (handler, desk) = Desk::pair_with(stop_file, || NOW + 1.0, board);
        let opts = ServerOptions::new(Arc::new(|_: &UnixStream| {
            PeerContext::new(
                None,
                PeerVerdict {
                    level: PeerLevel::Operate,
                    reasons: Vec::new(),
                    agent: None,
                },
            )
        }));
        let server = HumanServer::bind(&sock, Arc::new(handler), opts).unwrap();
        let stopper = server.stopper();
        let server_thread = thread::spawn(move || {
            let _ = server.serve();
        });

        let done = Arc::new(AtomicBool::new(false));
        let done_mgr = Arc::clone(&done);
        let (mgmt_tx, mgmt_rx) = mpsc::channel::<MgmtCmd>();
        let manager_thread = thread::spawn(move || {
            let mut now = NOW + 1.0;
            while !done_mgr.load(Ordering::Relaxed) {
                while let Ok(cmd) = mgmt_rx.try_recv() {
                    now += 1.0;
                    match cmd {
                        MgmtCmd::SetQuestions(gid, qs, reply) => {
                            set_questions(&mut conn, &gid, qs, now).unwrap();
                            desk.board().publish(&conn, &facts, now).unwrap();
                            let _ = reply.send(());
                        }
                        MgmtCmd::SaveBlueprint(bp, reply) => {
                            let saved = save_blueprint(&mut conn, &bp).unwrap();
                            desk.board().publish(&conn, &facts, now).unwrap();
                            let _ = reply.send(saved);
                        }
                        MgmtCmd::SetPrepFailed(gid, reply) => {
                            let (prog, fail) = sample_prep_failure();
                            update_prepare(&mut conn, &gid, &prog, Some(&fail), now).unwrap();
                            desk.board().publish(&conn, &facts, now).unwrap();
                            let _ = reply.send(());
                        }
                        MgmtCmd::SetPhasePlanning(gid, reply) => {
                            let prog = PrepareProgress {
                                steps: vec![
                                    (PrepareStep::Canonical, StepStatus::Ok),
                                    (PrepareStep::Environment, StepStatus::Ok),
                                ],
                                failed_detail: None,
                                log_tail: Vec::new(),
                                skipped_detail: None,
                                suites_left_out: None,
                            };
                            update_prepare(&mut conn, &gid, &prog, None, now).unwrap();
                            desk.board().publish(&conn, &facts, now).unwrap();
                            let _ = reply.send(());
                        }
                        MgmtCmd::SetPlan(gid, plan, reply) => {
                            set_plan_preview(&mut conn, &gid, &plan, None, None, now).unwrap();
                            desk.board().publish(&conn, &facts, now).unwrap();
                            let _ = reply.send(());
                        }
                        MgmtCmd::ListCards(gid, reply) => {
                            let cards = orch_store::read::list_cards(
                                &conn,
                                orch_store::read::CardFilter::default(),
                            )
                            .unwrap()
                            .into_iter()
                            .filter(|c| c.goal_id == gid)
                            .map(|c| (c.id, c.slug, c.state))
                            .collect();
                            let _ = reply.send(cards);
                        }
                    }
                }
                if let Some(ticket) = desk.next(Duration::from_millis(15)) {
                    now += 1.0;
                    ticket.answer(|req| desk.board().answer(&mut conn, &facts, req, 0, now));
                }
            }
        });

        Self {
            root,
            state_root,
            sock,
            mgmt: mgmt_tx,
            done,
            stopper,
            manager: Some(manager_thread),
            server: Some(server_thread),
        }
    }

    fn connect(&self) -> Screen {
        open_in_an_empty_folder();
        let client = SocketClient::foreground(self.sock.clone());
        let mut link = EngineLink::new(client).with_access(|c| match c.access() {
            Some(SocketAccess::Operate) => LinkAccess::Operate {
                leased: c.has_lease(),
            },
            Some(SocketAccess::StopOnly) => LinkAccess::StopOnly,
            _ => LinkAccess::ReadOnly,
        });
        assert_eq!(link.connect(), Ok(Sync::Snapshot));
        link
    }
}

impl Drop for LiveEngine {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Relaxed);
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

fn poll_until(link: &mut Screen, mut pred: impl FnMut(&orch_contract::Snapshot) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Some(s) = link.snapshot()
            && pred(s)
        {
            return;
        }
        let _ = link.poll().unwrap();
        thread::sleep(Duration::from_millis(15));
    }
    panic!("condition not satisfied before timeout");
}

fn plain_req(request_id: &str, params: ActionParams) -> ActionRequest {
    ActionRequest {
        request_id: request_id.to_owned(),
        action: params.action(),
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

/// `params` as the person chooses it on the to-do row `item_id`.
fn row_req(
    link: &mut Screen,
    request_id: &str,
    item_id: &str,
    params: ActionParams,
) -> ActionRequest {
    let mut req = plain_req(request_id, params);
    poll_until(link, |s| {
        s.todo.decide_now.iter().any(|i| i.item_id == item_id)
    });
    let snap = link.snapshot().unwrap();
    let rows = &snap.todo.decide_now;
    let row = rows.iter().find(|i| i.item_id == item_id).unwrap();
    req.item_id = Some(row.item_id.clone());
    req.target.clone_from(&row.target);
    req.expect.item_version = Some(row.version);
    req
}

#[test]
fn phase0_end_to_end_screen0_through_launch_now() {
    let eng = LiveEngine::start("e2e");
    let mut link = eng.connect();

    // 1. Screen 0: phase0_start with an attachment containing a secret.
    let start_resp = link
        .act(&plain_req(
            "p0-start-1",
            ActionParams::Phase0Start {
                text: "Build a fast CLI converter".to_owned(),
                attachments: vec![AttachmentIn {
                    name: "notes.txt".to_owned(),
                    text: "token sk-ant-api03-AAAAAAAAAAAAAAAAAAAA".to_owned(),
                }],
                folder_choice: "here".to_owned(),
                approval_mode: Some(ApprovalMode::ReviewImportant),
            },
        ))
        .unwrap();
    assert_eq!(start_resp.status, ActionStatus::Done);
    let Some(ActionResult::Goal { goal_id }) = start_resp.result else {
        panic!("expected ActionResult::Goal, got {:?}", start_resp.result);
    };
    poll_until(&mut link, |s| {
        s.phase0.iter().any(|p| {
            p.goal_id == goal_id && p.phase == GoalPhase::Intake && p.attachments.len() == 1
        })
    });
    let snap = link.snapshot().unwrap();
    assert_eq!(snap.phase0.len(), 1);
    assert_eq!(snap.phase0[0].attachments.len(), 1);

    // Attachment file stored under <state_root>/attachments/<goal_id>/<sha256> with mode 0600 and redacted.
    let att_path = eng
        .state_root
        .join("attachments")
        .join(&goal_id)
        .join(&snap.phase0[0].attachments[0].sha256);
    let att_body = fs::read_to_string(&att_path).unwrap();
    assert!(!att_body.contains("sk-ant-api03-AAAAAAAAAAAAAAAAAAAA"));
    let mode = fs::metadata(&att_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    // 2. Questioning: manager attaches 2 questions; user answers q1 and finishes (q2 -> AiDecide).
    let (tx, rx) = mpsc::channel();
    eng.mgmt
        .send(MgmtCmd::SetQuestions(
            goal_id.clone(),
            sample_questions(),
            tx,
        ))
        .unwrap();
    rx.recv().unwrap();
    poll_until(&mut link, |s| {
        s.phase0.iter().any(|p| {
            p.goal_id == goal_id && p.phase == GoalPhase::Questioning && p.questions.len() == 2
        })
    });

    let ans_resp = link
        .act(&plain_req(
            "p0-ans-1",
            ActionParams::Phase0Answer {
                question_id: "q1".to_owned(),
                choice: AnswerChoice::Opt1,
                free_text: None,
            },
        ))
        .unwrap();
    assert_eq!(ans_resp.status, ActionStatus::Done);

    let done_resp = link
        .act(&plain_req(
            "p0-qdone-1",
            ActionParams::Phase0QuestionsDone {},
        ))
        .unwrap();
    assert_eq!(done_resp.status, ActionStatus::Done);
    poll_until(&mut link, |s| {
        s.phase0.iter().any(|p| {
            p.goal_id == goal_id
                && p.phase == GoalPhase::Blueprint
                && p.questions.len() == 2
                && p.questions[1].answer.is_some()
        })
    });
    let s = &link.snapshot().unwrap().phase0[0];
    assert_eq!(
        s.questions[1].answer.as_ref().map(|a| a.choice),
        Some(AnswerChoice::AiDecide)
    );

    // 3. Screen 1 Blueprint: save v1, query latest & explicit v1, change playbook -> v2,
    //    confirm v2 -> Preparing.
    let (tx, rx) = mpsc::channel();
    eng.mgmt
        .send(MgmtCmd::SaveBlueprint(
            Box::new(scenario_blueprint(&goal_id, 1, false)),
            tx,
        ))
        .unwrap();
    let v1 = rx.recv().unwrap();
    poll_until(&mut link, |s| {
        s.phase0.iter().any(|p| {
            p.goal_id == goal_id
                && p.phase == GoalPhase::Blueprint
                && p.blueprint.as_ref().is_some_and(|b| b.version == 1)
        })
    });

    let queried_latest = link.blueprint(&goal_id, None).unwrap();
    assert_eq!(queried_latest.version, 1);
    assert_eq!(queried_latest.hash, v1.hash);
    let queried_v1 = link.blueprint(&goal_id, Some(1)).unwrap();
    assert_eq!(queried_v1, queried_latest);

    let pb_resp = link
        .act(&plain_req(
            "p0-pb-1",
            ActionParams::BlueprintSetPlaybook {
                playbook: PlaybookKind::Prototype,
            },
        ))
        .unwrap();
    assert_eq!(pb_resp.status, ActionStatus::Done);
    poll_until(&mut link, |s| {
        s.phase0.iter().any(|p| {
            p.goal_id == goal_id
                && p.phase == GoalPhase::Blueprint
                && p.blueprint.as_ref().is_some_and(|b| b.version == 2)
        }) && s
            .goals
            .iter()
            .any(|g| g.goal_id == goal_id && g.playbook == PlaybookKind::Prototype)
    });
    let v2 = link.blueprint(&goal_id, None).unwrap();
    assert_eq!(v2.version, 2);
    assert_eq!(v2.playbook, PlaybookKind::Prototype);
    assert!(!v2.playbook_auto);
    assert_eq!(
        link.snapshot()
            .unwrap()
            .goals
            .iter()
            .find(|g| g.goal_id == goal_id)
            .unwrap()
            .playbook,
        PlaybookKind::Prototype
    );

    let v2_ref = BlueprintRef {
        goal_id: goal_id.clone(),
        version: v2.version,
        hash: v2.hash.clone(),
    };
    let confirm_ok = link.confirm_blueprint("p0-bp-ok".into(), &v2_ref).unwrap();
    assert_eq!(confirm_ok.status, ActionStatus::Done);
    poll_until(&mut link, |s| {
        s.phase0
            .iter()
            .any(|p| p.goal_id == goal_id && p.phase == GoalPhase::Preparing)
    });

    // 4. Screen 2 PrepFailed -> PrepareRetry -> Planning -> PlanPreview -> Launching.
    let (tx, rx) = mpsc::channel();
    eng.mgmt
        .send(MgmtCmd::SetPrepFailed(goal_id.clone(), tx))
        .unwrap();
    rx.recv().unwrap();
    poll_until(&mut link, |s| {
        s.phase0.iter().any(|p| {
            p.goal_id == goal_id && p.phase == GoalPhase::PrepFailed && p.failure.is_some()
        })
    });

    let row = format!("prep_failed:{goal_id}");
    let retry = row_req(
        &mut link,
        "p0-prep-retry",
        &row,
        ActionParams::PrepareRetry {},
    );
    let retry_resp = link.act(&retry).unwrap();
    assert_eq!(retry_resp.status, ActionStatus::Done);
    poll_until(&mut link, |s| {
        s.phase0
            .iter()
            .any(|p| p.goal_id == goal_id && p.phase == GoalPhase::Preparing && p.failure.is_none())
    });

    let (tx, rx) = mpsc::channel();
    eng.mgmt
        .send(MgmtCmd::SetPhasePlanning(goal_id.clone(), tx))
        .unwrap();
    rx.recv().unwrap();
    let (tx, rx) = mpsc::channel();
    eng.mgmt
        .send(MgmtCmd::SetPlan(
            goal_id.clone(),
            Box::new(sample_plan(PlaybookKind::Prototype)),
            tx,
        ))
        .unwrap();
    rx.recv().unwrap();
    poll_until(&mut link, |s| {
        s.phase0
            .iter()
            .any(|p| p.goal_id == goal_id && p.phase == GoalPhase::Launching && p.plan.is_some())
    });

    // 5. Screen 3: ux_query("plan") + LaunchNow materializes 2 ready cards and leaves phase0.
    let preview = link.plan(&goal_id).unwrap();
    assert_eq!(preview.cards.len(), 2);
    assert_eq!(preview.cards[0].slug, "setup");
    assert_eq!(preview.cards[1].depends_on, vec!["setup"]);

    let launch_resp = link
        .act(&plain_req("p0-launch-now", ActionParams::LaunchNow {}))
        .unwrap();
    assert_eq!(launch_resp.status, ActionStatus::Done);
    assert_eq!(launch_resp.effects.len(), 3); // goal + 2 cards

    poll_until(&mut link, |s| {
        s.phase0.is_empty()
            && s.goals
                .iter()
                .any(|g| g.goal_id == goal_id && g.phase == GoalPhase::Running)
            && s.cards.len() == 2
    });
    let launched_cards = &link.snapshot().unwrap().cards;
    assert_eq!(launched_cards.len(), 2);
    assert!(
        launched_cards
            .iter()
            .any(|c| c.title.text == "Create scaffold" && c.state == CardState::Ready),
        "root card without dependencies must launch as Ready"
    );
    assert!(
        launched_cards
            .iter()
            .any(|c| c.title.text == "Implement command" && c.state == CardState::Waiting),
        "dependent card must launch as Waiting until prerequisite merges"
    );
}

#[test]
fn blueprint_confirm_stale_and_violations_and_blueprint_cancel_modal() {
    let eng = LiveEngine::start("bp-cancel");
    let mut link = eng.connect();

    let start_resp = link
        .act(&plain_req(
            "s-1",
            ActionParams::Phase0Start {
                text: "Implement feature".to_owned(),
                attachments: Vec::new(),
                folder_choice: "here".to_owned(),
                approval_mode: None,
            },
        ))
        .unwrap();
    let Some(ActionResult::Goal { goal_id }) = start_resp.result else {
        panic!("expected goal_id");
    };
    let (tx, rx) = mpsc::channel();
    eng.mgmt
        .send(MgmtCmd::SetQuestions(goal_id.clone(), Vec::new(), tx))
        .unwrap();
    rx.recv().unwrap();

    // Save v1 with overlapping zones so engine validation produces a violation.
    let (tx, rx) = mpsc::channel();
    eng.mgmt
        .send(MgmtCmd::SaveBlueprint(
            Box::new(scenario_blueprint(&goal_id, 1, true)),
            tx,
        ))
        .unwrap();
    let v1 = rx.recv().unwrap();
    assert!(!v1.violations.is_empty());
    poll_until(&mut link, |s| {
        s.phase0.iter().any(|p| {
            p.goal_id == goal_id
                && p.phase == GoalPhase::Blueprint
                && p.blueprint.as_ref().is_some_and(|b| b.version == 1)
        })
    });

    // Directly test stale hash, violation payload, and stale cancel CAS via raw SocketClient.
    let mut raw = SocketClient::new(eng.sock.clone());
    raw.hello().unwrap();

    let stale_resp = raw
        .act(&ActionRequest {
            request_id: "bp-stale".to_owned(),
            action: ActionKind::BlueprintConfirm,
            item_id: None,
            target: Some(TargetRef {
                kind: Kind::Goal,
                id: goal_id.clone(),
            }),
            params: ActionParams::BlueprintConfirm {},
            expect: Expect {
                snapshot_seq: None,
                item_version: None,
                blueprint: Some(BlueprintRef {
                    goal_id: goal_id.clone(),
                    version: 1,
                    hash: "sha256:0000".to_owned(),
                }),
                merge_id: None,
            },
        })
        .unwrap();
    assert_eq!(stale_resp.status, ActionStatus::Stale);

    let viol_resp = raw
        .act(&ActionRequest {
            request_id: "bp-viol".to_owned(),
            action: ActionKind::BlueprintConfirm,
            item_id: None,
            target: Some(TargetRef {
                kind: Kind::Goal,
                id: goal_id.clone(),
            }),
            params: ActionParams::BlueprintConfirm {},
            expect: Expect {
                snapshot_seq: None,
                item_version: None,
                blueprint: Some(BlueprintRef {
                    goal_id: goal_id.clone(),
                    version: 1,
                    hash: v1.hash.clone(),
                }),
                merge_id: None,
            },
        })
        .unwrap();
    assert_eq!(viol_resp.status, ActionStatus::Rejected);
    assert!(matches!(
        viol_resp.result,
        Some(ActionResult::Violations { ref violations }) if !violations.is_empty()
    ));

    // BlueprintCancel with stale expect.blueprint is rejected with Stale BEFORE issuing a modal.
    let cancel_stale = raw
        .act(&ActionRequest {
            request_id: "bp-cancel-stale".to_owned(),
            action: ActionKind::BlueprintCancel,
            item_id: None,
            target: Some(TargetRef {
                kind: Kind::Goal,
                id: goal_id.clone(),
            }),
            params: ActionParams::BlueprintCancel {},
            expect: Expect {
                snapshot_seq: None,
                item_version: None,
                blueprint: Some(BlueprintRef {
                    goal_id: goal_id.clone(),
                    version: 99,
                    hash: "sha256:dead".to_owned(),
                }),
                merge_id: None,
            },
        })
        .unwrap();
    assert_eq!(cancel_stale.status, ActionStatus::Stale);

    // BlueprintCancel through EngineLink opens Enter confirmation modal, then cancels on confirm.
    let cancel_req = ActionRequest {
        request_id: "bp-cancel-1".to_owned(),
        action: ActionKind::BlueprintCancel,
        item_id: None,
        target: Some(TargetRef {
            kind: Kind::Goal,
            id: goal_id.clone(),
        }),
        params: ActionParams::BlueprintCancel {},
        expect: Expect {
            snapshot_seq: None,
            item_version: None,
            blueprint: Some(BlueprintRef {
                goal_id: goal_id.clone(),
                version: 1,
                hash: v1.hash.clone(),
            }),
            merge_id: None,
        },
    };
    let modal = link.act(&cancel_req).unwrap();
    assert_eq!(modal.status, ActionStatus::NeedsConfirm);
    let ch = modal.challenge.expect("challenge");
    assert!(!ch.human_only);
    assert_eq!(ch.op, ActionKind::BlueprintCancel);
    assert_eq!(ch.op_label.key, MessageKey::ActionBlueprintCancelLabel);

    let done = link
        .confirm(&ch.challenge_id, "bp-cancel-confirm".into(), NOW + 3.0)
        .unwrap();
    assert_eq!(done.status, ActionStatus::Done);
    poll_until(&mut link, |s| {
        s.phase0.is_empty()
            && s.goals
                .iter()
                .any(|g| g.goal_id == goal_id && g.phase == GoalPhase::Cancelled)
    });
}

#[test]
fn prepare_back_to_blueprint_and_launch_hold_and_seed_only() {
    let eng = LiveEngine::start("modes");
    let mut link = eng.connect();

    // Goal 1: PrepareBackToBlueprint -> Blueprint -> Launching -> LaunchHold.
    let r1 = link
        .act(&plain_req(
            "g1-start",
            ActionParams::Phase0Start {
                text: "First goal".to_owned(),
                attachments: Vec::new(),
                folder_choice: "here".to_owned(),
                approval_mode: None,
            },
        ))
        .unwrap();
    let Some(ActionResult::Goal { goal_id: g1 }) = r1.result else {
        panic!("expected g1");
    };
    let (tx, rx) = mpsc::channel();
    eng.mgmt
        .send(MgmtCmd::SetQuestions(g1.clone(), Vec::new(), tx))
        .unwrap();
    rx.recv().unwrap();
    let (tx, rx) = mpsc::channel();
    eng.mgmt
        .send(MgmtCmd::SaveBlueprint(
            Box::new(scenario_blueprint(&g1, 1, false)),
            tx,
        ))
        .unwrap();
    let bp1 = rx.recv().unwrap();
    poll_until(&mut link, |s| {
        s.phase0.iter().any(|p| {
            p.goal_id == g1
                && p.phase == GoalPhase::Blueprint
                && p.blueprint.as_ref().is_some_and(|b| b.version == 1)
        })
    });
    link.confirm_blueprint(
        "g1-confirm".into(),
        &BlueprintRef {
            goal_id: g1.clone(),
            version: bp1.version,
            hash: bp1.hash.clone(),
        },
    )
    .unwrap();
    let (tx, rx) = mpsc::channel();
    eng.mgmt
        .send(MgmtCmd::SetPrepFailed(g1.clone(), tx))
        .unwrap();
    rx.recv().unwrap();
    poll_until(&mut link, |s| {
        s.phase0
            .iter()
            .any(|p| p.goal_id == g1 && p.phase == GoalPhase::PrepFailed && p.failure.is_some())
    });

    let row = format!("prep_failed:{g1}");
    let back = ActionParams::PrepareBackToBlueprint {};
    let back = row_req(&mut link, "g1-back", &row, back);
    let back = link.act(&back).unwrap();
    assert_eq!(back.status, ActionStatus::Done);
    poll_until(&mut link, |s| {
        s.phase0
            .iter()
            .any(|p| p.goal_id == g1 && p.phase == GoalPhase::Blueprint)
    });

    // The confirmed design is open again as v2: confirm it, prepare, plan, then LaunchHold.
    poll_until(&mut link, |s| {
        s.phase0.iter().any(|p| {
            p.goal_id == g1
                && p.phase == GoalPhase::Blueprint
                && p.blueprint.as_ref().is_some_and(|b| b.version == 2)
        })
    });
    link.confirm_blueprint(
        "g1-confirm-2".into(),
        &BlueprintRef {
            goal_id: g1.clone(),
            version: 2,
            hash: bp1.hash.clone(),
        },
    )
    .unwrap();
    let (tx, rx) = mpsc::channel();
    eng.mgmt
        .send(MgmtCmd::SetPhasePlanning(g1.clone(), tx))
        .unwrap();
    rx.recv().unwrap();
    let (tx, rx) = mpsc::channel();
    eng.mgmt
        .send(MgmtCmd::SetPlan(
            g1.clone(),
            Box::new(sample_plan(PlaybookKind::Feature)),
            tx,
        ))
        .unwrap();
    rx.recv().unwrap();
    poll_until(&mut link, |s| {
        s.phase0
            .iter()
            .any(|p| p.goal_id == g1 && p.phase == GoalPhase::Launching && p.plan.is_some())
    });

    let hold = link
        .act(&plain_req("g1-hold", ActionParams::LaunchHold {}))
        .unwrap();
    assert_eq!(hold.status, ActionStatus::Done);
    let cards = || {
        let (tx, rx) = mpsc::channel();
        eng.mgmt.send(MgmtCmd::ListCards(g1.clone(), tx)).unwrap();
        rx.recv().unwrap()
    };
    assert!(cards().is_empty(), "the plan waits for the person");
    poll_until(&mut link, |s| {
        s.phase0.iter().any(|p| {
            p.goal_id == g1
                && p.phase == GoalPhase::Launching
                && p.plan.is_some()
                && p.countdown_deadline.is_none()
        }) && s
            .todo
            .decide_now
            .iter()
            .any(|i| i.item_id == format!("phase0_waiting:{g1}"))
    });
    let start = link
        .act(&plain_req("g1-start-held", ActionParams::LaunchNow {}))
        .unwrap();
    assert_eq!(start.status, ActionStatus::Done);
    let g1_cards = cards();
    assert_eq!(g1_cards.len(), 2);
    assert!(g1_cards.iter().all(|(_, _, st)| st != "held"));

    // Goal 2: LaunchSeedOnly creates 0 cards and transitions phase to SeedOnly.
    let r2 = link
        .act(&plain_req(
            "g2-start",
            ActionParams::Phase0Start {
                text: "Second seed-only goal".to_owned(),
                attachments: Vec::new(),
                folder_choice: "here".to_owned(),
                approval_mode: None,
            },
        ))
        .unwrap();
    let Some(ActionResult::Goal { goal_id: g2 }) = r2.result else {
        panic!("expected g2");
    };
    let (tx, rx) = mpsc::channel();
    eng.mgmt
        .send(MgmtCmd::SetQuestions(g2.clone(), Vec::new(), tx))
        .unwrap();
    rx.recv().unwrap();
    let (tx, rx) = mpsc::channel();
    eng.mgmt
        .send(MgmtCmd::SaveBlueprint(
            Box::new(scenario_blueprint(&g2, 1, false)),
            tx,
        ))
        .unwrap();
    let bp_g2 = rx.recv().unwrap();
    poll_until(&mut link, |s| {
        s.phase0.iter().any(|p| {
            p.goal_id == g2
                && p.phase == GoalPhase::Blueprint
                && p.blueprint.as_ref().is_some_and(|b| b.version == 1)
        })
    });
    link.confirm_blueprint(
        "g2-confirm".into(),
        &BlueprintRef {
            goal_id: g2.clone(),
            version: bp_g2.version,
            hash: bp_g2.hash.clone(),
        },
    )
    .unwrap();
    let (tx, rx) = mpsc::channel();
    eng.mgmt
        .send(MgmtCmd::SetPhasePlanning(g2.clone(), tx))
        .unwrap();
    rx.recv().unwrap();
    let (tx, rx) = mpsc::channel();
    eng.mgmt
        .send(MgmtCmd::SetPlan(
            g2.clone(),
            Box::new(sample_plan(PlaybookKind::Feature)),
            tx,
        ))
        .unwrap();
    rx.recv().unwrap();
    poll_until(&mut link, |s| {
        s.phase0
            .iter()
            .any(|p| p.goal_id == g2 && p.phase == GoalPhase::Launching && p.plan.is_some())
    });

    let seed_only = link
        .act(&plain_req("g2-seed", ActionParams::LaunchSeedOnly {}))
        .unwrap();
    assert_eq!(seed_only.status, ActionStatus::Done);
    poll_until(&mut link, |s| {
        s.goals
            .iter()
            .any(|g| g.goal_id == g2 && g.phase == GoalPhase::SeedOnly)
    });
    let (tx, rx) = mpsc::channel();
    eng.mgmt.send(MgmtCmd::ListCards(g2.clone(), tx)).unwrap();
    assert!(rx.recv().unwrap().is_empty());

    // Goal 3: Phase0Cancel during Intake.
    let r3 = link
        .act(&plain_req(
            "g3-start",
            ActionParams::Phase0Start {
                text: "Cancel me".to_owned(),
                attachments: Vec::new(),
                folder_choice: "here".to_owned(),
                approval_mode: None,
            },
        ))
        .unwrap();
    let Some(ActionResult::Goal { goal_id: g3 }) = r3.result else {
        panic!("expected g3");
    };
    poll_until(&mut link, |s| {
        s.phase0
            .iter()
            .any(|p| p.goal_id == g3 && p.phase == GoalPhase::Intake)
    });
    let cancel_p0 = link
        .act(&plain_req("g3-cancel", ActionParams::Phase0Cancel {}))
        .unwrap();
    assert_eq!(cancel_p0.status, ActionStatus::Done);
    poll_until(&mut link, |s| {
        s.goals
            .iter()
            .any(|g| g.goal_id == g3 && g.phase == GoalPhase::Cancelled)
    });
}

#[test]
fn stale_phase_and_ambiguous_target_follow_section_27_5_rules() {
    let eng = LiveEngine::start("s275");
    let mut link = eng.connect();

    // Create g1 and advance Questioning -> Blueprint.
    let r1 = link
        .act(&plain_req(
            "s275-g1-start",
            ActionParams::Phase0Start {
                text: "Goal one".to_owned(),
                attachments: Vec::new(),
                folder_choice: "here".to_owned(),
                approval_mode: None,
            },
        ))
        .unwrap();
    let Some(ActionResult::Goal { goal_id: g1 }) = r1.result else {
        panic!("expected g1");
    };
    let (tx, rx) = mpsc::channel();
    eng.mgmt
        .send(MgmtCmd::SetQuestions(g1.clone(), sample_questions(), tx))
        .unwrap();
    rx.recv().unwrap();
    poll_until(&mut link, |s| {
        s.phase0
            .iter()
            .any(|p| p.goal_id == g1 && p.phase == GoalPhase::Questioning && p.questions.len() == 2)
    });

    let done1 = link
        .act(&plain_req(
            "s275-qdone-1",
            ActionParams::Phase0QuestionsDone {},
        ))
        .unwrap();
    assert_eq!(done1.status, ActionStatus::Done);
    poll_until(&mut link, |s| {
        s.phase0.iter().any(|p| {
            p.goal_id == g1
                && p.phase == GoalPhase::Blueprint
                && p.questions.len() == 2
                && p.questions[1].answer.is_some()
        })
    });
    // The change of phase is one of several events of that action. The rest can still be on
    // their way, so wait for all that the engine has published.
    let seq_before_stale = read_snapshot(&eng.sock).unwrap().seq;
    poll_until(&mut link, |s| s.seq == seq_before_stale);

    // 1. Re-sending Phase0QuestionsDone with explicit target after leaving Questioning must
    //    return STALE and leave phase & feed untouched.
    let mut raw = SocketClient::new(eng.sock.clone());
    raw.hello().unwrap();
    let stale_qdone = raw
        .act(&ActionRequest {
            request_id: "s275-qdone-2".to_owned(),
            action: ActionKind::Phase0QuestionsDone,
            item_id: None,
            target: Some(TargetRef {
                kind: Kind::Goal,
                id: g1.clone(),
            }),
            params: ActionParams::Phase0QuestionsDone {},
            expect: Expect {
                snapshot_seq: None,
                item_version: None,
                blueprint: None,
                merge_id: None,
            },
        })
        .unwrap();
    assert_eq!(stale_qdone.status, ActionStatus::Stale);
    let _ = link.poll().unwrap();
    assert_eq!(link.snapshot().unwrap().seq, seq_before_stale);
    assert_eq!(
        link.snapshot()
            .unwrap()
            .phase0
            .iter()
            .find(|p| p.goal_id == g1)
            .unwrap()
            .phase,
        GoalPhase::Blueprint
    );

    // Save v1 blueprint for g1 and create a second active Blueprint goal g2.
    let (tx, rx) = mpsc::channel();
    eng.mgmt
        .send(MgmtCmd::SaveBlueprint(
            Box::new(scenario_blueprint(&g1, 1, false)),
            tx,
        ))
        .unwrap();
    let bp1 = rx.recv().unwrap();

    let r2 = link
        .act(&plain_req(
            "s275-g2-start",
            ActionParams::Phase0Start {
                text: "Goal two".to_owned(),
                attachments: Vec::new(),
                folder_choice: "here".to_owned(),
                approval_mode: None,
            },
        ))
        .unwrap();
    let Some(ActionResult::Goal { goal_id: g2 }) = r2.result else {
        panic!("expected g2");
    };
    let (tx, rx) = mpsc::channel();
    eng.mgmt
        .send(MgmtCmd::SetQuestions(g2.clone(), Vec::new(), tx))
        .unwrap();
    rx.recv().unwrap();
    let (tx, rx) = mpsc::channel();
    eng.mgmt
        .send(MgmtCmd::SaveBlueprint(
            Box::new(scenario_blueprint(&g2, 1, false)),
            tx,
        ))
        .unwrap();
    let _bp2 = rx.recv().unwrap();
    poll_until(&mut link, |s| {
        s.phase0.iter().any(|p| {
            p.goal_id == g1
                && p.phase == GoalPhase::Blueprint
                && p.blueprint.as_ref().is_some_and(|b| b.version == 1)
        }) && s.phase0.iter().any(|p| {
            p.goal_id == g2
                && p.phase == GoalPhase::Blueprint
                && p.blueprint.as_ref().is_some_and(|b| b.version == 1)
        })
    });

    // 2. With two active Blueprint goals, omitting target must be REJECTED/bad_request even
    //    when expect.blueprint names g1; both goals stay unconfirmed in Blueprint.
    let ambiguous_confirm = raw
        .act(&ActionRequest {
            request_id: "s275-confirm-ambig".to_owned(),
            action: ActionKind::BlueprintConfirm,
            item_id: None,
            target: None,
            params: ActionParams::BlueprintConfirm {},
            expect: Expect {
                snapshot_seq: None,
                item_version: None,
                blueprint: Some(BlueprintRef {
                    goal_id: g1.clone(),
                    version: bp1.version,
                    hash: bp1.hash.clone(),
                }),
                merge_id: None,
            },
        })
        .unwrap();
    assert_eq!(ambiguous_confirm.status, ActionStatus::Rejected);
    assert_eq!(
        ambiguous_confirm.error.as_ref().map(|e| e.code.as_str()),
        Some("bad_request")
    );
    let _ = link.poll().unwrap();
    for gid in [&g1, &g2] {
        let sess = link
            .snapshot()
            .unwrap()
            .phase0
            .iter()
            .find(|p| p.goal_id == *gid)
            .cloned()
            .unwrap();
        assert_eq!(sess.phase, GoalPhase::Blueprint);
        assert!(sess.blueprint.unwrap().confirmed.is_none());
    }

    // 3. Explicit target confirms g1 cleanly while g2 remains in Blueprint.
    let explicit_confirm = link
        .confirm_blueprint(
            "s275-confirm-g1".into(),
            &BlueprintRef {
                goal_id: g1.clone(),
                version: bp1.version,
                hash: bp1.hash.clone(),
            },
        )
        .unwrap();
    assert_eq!(explicit_confirm.status, ActionStatus::Done);
    poll_until(&mut link, |s| {
        s.phase0
            .iter()
            .any(|p| p.goal_id == g1 && p.phase == GoalPhase::Preparing)
            && s.phase0
                .iter()
                .any(|p| p.goal_id == g2 && p.phase == GoalPhase::Blueprint)
    });
}
