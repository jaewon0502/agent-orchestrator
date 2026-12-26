//! Coupling point 2 — Final 2-Alpha E2E Gate (PORTING.md S5b / 2-alpha).
//!
//! Exercises the complete 2-alpha MVP journey over a real Unix domain socket between
//! `orch_tui::link::EngineLink<SocketClient>` and the real Rust engine (`Resident`,
//! `HumanServer`, `EngineHandler`, `Board`, `Engine`, `Canonical`, `orch_store` V4):
//!
//! 1. `full_2alpha_mvp_flow_screen0_to_screen5_proof_landing_undo_hold_settings_doctor`:
//!    - Screen 0 (`folder`, `detect`, `cli_recheck`, `phase0_start` with secret redaction,
//!      reverse questions `phase0_answer` / `phase0_questions_done`)
//!    - Screen 1 (`blueprint`, `blueprint_confirm`)
//!    - Screen 2 (`phase0::seed::prepare_seed` writing `repo_profiles` + canonical Seed commit)
//!    - Screen 3 (`plan`, `launch_now` materializing cards)
//!    - Worker execution (`Engine::tick` with fake-CLI worker writing a real file + live
//!      `PeekStore` output queried via `peek` & `raw_log` -> real nonexec `checker::inspect`
//!      -> blind `Judge` -> merge queue -> canonical `refs/heads/main` commit -> goal `done`)
//!    - M1 CLI proof preview (`phase0::proof::run_cli_proofs`, `proof`, `proof_text`,
//!      `Snapshot.goals[..].preview_ready == true`)
//!    - Screen 5 completion briefing (made by the last merge, `briefing`,
//!      `briefing_mark_read`)
//!    - Reversible landing (`landing_apply` -> source `orch/<goal_id>` branch)
//!    - Reversible goal undo (`undo_goal` through plain `Board` running real
//!      `repo_profiles.verification` checks -> canonical & source revert, `HoldKind::HumanUndo`)
//!    - Hold diagnosis & human workspace repair (`diagnosis`, `hold_open_workspace`
//!      materializing last attempt tree, human edit, `hold_workspace_done` recording
//!      `offering_id = "human"` attempt + deterministic check -> `CardState::Checking`)
//!    - Control settings (`settings`, `settings_set`) & `doctor` query.
//!
//! 2. `resident_foreground_lease_loss_auto_pauses_and_recovery_resume_restores_dispatch`:
//!    - Real `Resident::open` + `serve_humans_with_board(Board::reading(...).with_lease_ttl(2s))`
//!      + `set_run_mode(RunMode::Foreground)`
//!    - Real `EngineLink<SocketClient>` takes a foreground screen lease and drops; lease expires
//!      to `LeaseState::Lost` -> `Resident::step` durably pauses (`paused_reason = "lease_lost"`),
//!      blocks worker dispatch, and surfaces `RecoveryBanner` in `Snapshot`
//!    - Reconnected screen invokes `ActionParams::RecoveryResume` -> queue resumes and next
//!      `Resident::step` dispatches the ready card without re-pausing.
#![cfg(unix)]

#[path = "../src/test_program.rs"]
mod test_program;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::hash::{BuildHasher, RandomState};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use orch_client::{SocketAccess, SocketClient};
use orch_contract::ids::Kind;
use orch_contract::{
    ActionKind, ActionParams, ActionRequest, ActionResult, ActionStatus, AnswerChoice,
    ApprovalMode, AttachmentIn, Blueprint, BlueprintRef, CardKind, CardState, Check, CliDetect,
    CommandSpec, DisplayText, DockerDetect, EngineState, EstimateTier, EtaEstimate, Expect,
    FolderInfo, FolderKind, GoalPhase, LandingTarget, LimitSafety, Locale, LoginState, Milestone,
    ModelConfidence, PlanCard, PlanPreview, PlaybookKind, PrepareProgress, PrepareStep,
    ProofExpect, ProofKind, ProofPath, ProofStep, Question, QuestionOption, QuestionTopic,
    QuotaSource, RunMode, Scalar, SettingKey, SmokeCliCheck, StepStatus, TargetRef, TextOrigin,
    TodoKind, VerdictValue, VerificationSpec, WorkZone,
};
use orch_engine::admission::{MacPoint, Point};
use orch_engine::gitops::{Canonical, CollectOpts, Git, GitOptions, Run};
use orch_engine::human::handler::{Board, Desk};
use orch_engine::human::server::{HumanServer, PeerContext, ServerOptions, Stopper};
use orch_engine::manager::Engine;
use orch_engine::manager::apply;
use orch_engine::manager::claim::Claim;
use orch_engine::manager::live::Output;
use orch_engine::manager::ports::{
    Check as EngineCheck, CheckResult, Checker, Clock, Judge, LiveJudge, Ports, Review, Verdict,
    Work, WorkResult, Worker, WorkerFailure,
};
use orch_engine::manager::resident::{Completion, Pool, Resident};
use orch_engine::mergeq::MAIN_REF;
use orch_engine::peercheck::{PeerLevel, PeerVerdict};
use orch_engine::phase0::blueprint::save_blueprint;
use orch_engine::phase0::detect::{
    DetectInputs, build_detect_report, detect_platform, detect_terminal,
};
use orch_engine::phase0::folder::FolderGuard;
use orch_engine::phase0::proof::{CliProofRunRequest, run_cli_proofs};
use orch_engine::phase0::seed::{KnownMain, SeedError, SeedRequest, prepare_seed};
use orch_engine::phase0::session::{set_plan_preview, set_questions, update_prepare};
use orch_engine::router::Offering;
use orch_engine::state::StatePaths;
use orch_engine::uxview::EngineFacts;
use orch_engine::uxview::doctor::{DoctorInputs, doctor_report, save_last_report};
use orch_engine::uxview::peek::PeekStore;
use orch_engine::uxview::peek::harness_event::{Event, EventBody};
use orch_store::write::kv_set;
use orch_tui::link::{DiffTarget, EngineLink, LinkAccess, LinkError, ProofTarget, Sync};
use serde_json::Value;

const NOW: f64 = 1_765_500_000.0;

type Screen = EngineLink<SocketClient>;

struct FixedClock(f64);
impl Clock for FixedClock {
    fn now(&self) -> f64 {
        self.0
    }
}

fn private_dir(path: &Path) {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .unwrap();
}

fn short_tmp(tag: &str) -> PathBuf {
    // Use `/tmp` on Unix so `StatePaths::human_socket()` (`.../sockets/human/orch.sock`) stays
    // well below macOS's 104-byte `sun_path` limit even when `$TMPDIR` is deep under `/var/folders`.
    let base = if Path::new("/tmp").is_dir() {
        PathBuf::from("/tmp")
    } else {
        std::env::temp_dir()
    };
    let n = RandomState::new().hash_one((std::process::id(), tag, Instant::now()));
    let dir = base.join(format!("oe-{tag}-{:08x}", n as u32));
    private_dir(&dir);
    dir.canonicalize().unwrap()
}

fn run_git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn write_private(path: &Path, text: &str) {
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

fn write_control_folder(dir: &Path) {
    private_dir(dir);
    private_dir(&dir.join("rubrics"));
    let routes = "\
        [roles.plan]\nofferings = [{ harness = 'claude', route = 'claude_plan', model = 'critic', effort = 'max' }]\n\
        [roles.test]\nofferings = [{ harness = 'codex', route = 'codex_chatgpt', model = 'writer', effort = 'high' }]\n\
        [roles.build]\nofferings = [{ harness = 'claude', route = 'claude_plan', model = 'critic', effort = 'max' }]\n\
        [roles.verify]\nofferings = [\n\
          { harness = 'claude', route = 'claude_plan', model = 'critic', effort = 'max' },\n\
          { harness = 'agy', route = 'google_plan', model = 'other' },\n\
        ]\n\
        [roles.chore]\nofferings = [{ harness = 'claude', route = 'claude_plan', model = 'critic', effort = 'max' }]\n";
    let aliases = "\
        [harness.codex.writer]\nmodel = 'test-model'\nvendor = 'openai'\n\
        [harness.claude.critic]\nmodel = 'critic-model'\nvendor = 'anthropic'\n\
        [harness.agy.other]\nmodel = 'other-model'\nvendor = 'google'\n";
    let policy = "[run]\nmode = \"foreground\"\n[quota]\nhuman_reserve_pct = 20\n\
        [quality]\nverify_share_target = 0.57\n";
    for (name, text) in [
        ("routes.toml", routes),
        ("aliases.toml", aliases),
        ("hosts.toml", "[hosts.mac]\nkind = 'mac'\n"),
        ("policy.toml", policy),
        ("rubrics/default.md", "Verify cleanly.\n"),
    ] {
        write_private(&dir.join(name), text);
    }
}

fn allow_all_opts() -> ServerOptions {
    ServerOptions::new(Arc::new(|_: &UnixStream| {
        PeerContext::new(
            None,
            PeerVerdict {
                level: PeerLevel::Operate,
                reasons: Vec::new(),
                agent: None,
            },
        )
    }))
}

/// A person opens the screen in their project's folder, and a start checks the folder it is
/// open in. The checkout these tests run in is no such folder: CI's is a shallow clone.
fn open_in_an_empty_folder() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| std::env::set_current_dir(short_tmp("here")).unwrap());
}

fn connect_screen(sock: &Path, foreground: bool) -> Screen {
    open_in_an_empty_folder();
    let client = if foreground {
        SocketClient::foreground(sock.to_path_buf())
    } else {
        SocketClient::new(sock.to_path_buf())
    };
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

fn poll_until(link: &mut Screen, mut pred: impl FnMut(&orch_contract::Snapshot) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Some(snap) = link.snapshot()
            && pred(snap)
        {
            return;
        }
        let _ = link.poll().unwrap();
        thread::sleep(Duration::from_millis(15));
    }
    panic!(
        "timed out waiting for snapshot condition; latest={:?}",
        link.snapshot()
    );
}

fn dt(text: &str) -> DisplayText {
    DisplayText::new(text, TextOrigin::Model)
}

fn sample_questions() -> Vec<Question> {
    vec![Question {
        question_id: "q1".to_owned(),
        topic: QuestionTopic::Scope,
        prompt: dt("Output format?"),
        options: vec![
            QuestionOption {
                n: 1,
                text: dt("Plain text"),
                recommended: true,
            },
            QuestionOption {
                n: 2,
                text: dt("JSON"),
                recommended: false,
            },
            QuestionOption {
                n: 3,
                text: dt("TOML"),
                recommended: false,
            },
        ],
        answer: None,
    }]
}

fn e2e_blueprint(goal_id: &str) -> Blueprint {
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
    bp.version = 1;
    bp.hash = String::new();
    bp.created_at = NOW + 10.0;
    bp.confirmed = None;
    bp.contracts.work.zones = vec![WorkZone {
        zone_id: "z1".to_owned(),
        name: dt("Core"),
        owns_paths: vec!["src/**".to_owned()],
    }];
    // Real deterministic verification check run by plain `Board` during `undo_goal` and
    // `hold_workspace_done` (verifying README.md is intact on the checked worktree).
    let smoke = Check::SmokeCliCheck(SmokeCliCheck {
        check_id: "smoke_readme".to_owned(),
        command: CommandSpec {
            argv: vec![
                "/bin/sh".to_owned(),
                "-c".to_owned(),
                "test -f README.md".to_owned(),
            ],
            cwd: ".".to_owned(),
            env: Vec::new(),
            timeout_s: 30,
            display: "check README.md".to_owned(),
        },
        stdin: None,
        expect_exit: 0,
        stdout_contains: Vec::new(),
        stdout_json_keys: Vec::new(),
    });
    bp.contracts.verification = VerificationSpec {
        spec_version: 1,
        checks: vec![smoke],
        seed_check: "smoke_readme".to_owned(),
        full_test: Vec::new(),
        m1_checks: vec!["smoke_readme".to_owned()],
        network: bp.contracts.verification.network,
        gpu: bp.contracts.verification.gpu,
        metric_scoring: bp.contracts.verification.metric_scoring,
        proofs: Vec::new(),
        red_on_base: BTreeMap::new(),
        feature_map_checks: bp.contracts.verification.feature_map_checks.clone(),
        ratchet: None,
        hash: "sha256:e2e-verify".to_owned(),
    };
    bp
}

fn e2e_plan() -> PlanPreview {
    let eta = EtaEstimate {
        stage: "m1".to_owned(),
        elapsed_s: 0,
        min_s: Some(30),
        max_s: Some(90),
        tier: Some(EstimateTier::Short),
        provisional: true,
        overrun_reason: None,
        from_history: false,
    };
    PlanPreview {
        cards: vec![PlanCard {
            card_id: None,
            slug: "hello-feature".to_owned(),
            title: dt("Add hello feature"),
            kind: CardKind::Chore,
            milestone: Milestone::M1,
            zone_id: Some("z1".to_owned()),
            depends_on: Vec::new(),
            playbook: PlaybookKind::Feature,
            arena: false,
            requirement_ids: None,
            difficulty: None,
            route: None,
            model: None,
            skills: None,
            notes: None,
        }],
        review_rounds: 1,
        violations: Vec::new(),
        m1_eta: eta.clone(),
        total_eta: eta,
        limit_safety: LimitSafety::Ok,
        one_way: None,
    }
}

/// Fake-CLI worker that runs a real shell command in a materialized worktree, emits live
/// output (with a secret token to prove `PeekStore` redaction), pauses mid-flight so the screen
/// can exercise live `peek`/`raw_log` over the Unix socket, and collects the resulting tree into
/// the canonical bare repository.
struct FakeCliWorker<'a> {
    peek: Arc<Mutex<PeekStore>>,
    work_root: PathBuf,
    on_inflight: Box<dyn FnMut(&str) + 'a>,
}

impl Worker for FakeCliWorker<'_> {
    fn run(&mut self, job: Work<'_>) -> WorkResult {
        {
            let mut store = self.peek.lock().unwrap();
            store.start_attempt(job.attempt_id, &job.card.id, None);
            store.record_raw_chunk(
                job.attempt_id,
                "worker: starting fake CLI edit; secret sk-ant-api03-SECRETTOKEN1234567890\n",
            );
            store.record_raw_chunk(job.attempt_id, "worker: writing src/hello.txt cleanly\n");
        }
        (self.on_inflight)(job.attempt_id);
        let wt = self.work_root.join(job.attempt_id);
        if wt.exists() {
            let _ = fs::remove_dir_all(&wt);
        }
        job.git
            .materialize(
                job.start_tree,
                &wt,
                &format!("work-{}", job.attempt_id),
                None,
            )
            .expect("materialize worker tree");
        let status = Command::new("/bin/sh")
            .current_dir(&wt)
            .args([
                "-c",
                "mkdir -p src && printf 'hello from 2-alpha\\n' > src/hello.txt",
            ])
            .status()
            .expect("run fake CLI worker script");
        assert!(status.success());
        let tree = job
            .git
            .collect_tree(
                &wt,
                &CollectOpts {
                    base_tree: Some(job.start_tree),
                    ..CollectOpts::default()
                },
            )
            .expect("collect worker tree");
        {
            let mut store = self.peek.lock().unwrap();
            store.finish_attempt(job.attempt_id);
        }
        WorkResult::Succeeded {
            tree,
            served_model: Some("fake-cli-model".to_owned()),
        }
    }
}

/// Deterministic checker running the real nonexec `orch_engine::manager::checker::inspect`.
struct NonexecChecker;
impl Checker for NonexecChecker {
    fn check(&mut self, job: EngineCheck<'_>) -> CheckResult {
        let inspection = orch_engine::manager::checker::inspect(
            job.git,
            &job.card.spec,
            job.from_tree,
            job.tree,
            job.acceptance_paths,
            job.decisions,
            job.test_ids,
            None,
            None,
        )
        .expect("nonexec inspection");
        if inspection.complete && inspection.failures.is_empty() {
            CheckResult::Pass
        } else {
            CheckResult::Fail(inspection.failures.join(","))
        }
    }
}

/// Blind judge verifying that the candidate diff contains the worker's change.
struct PassingJudge {
    reviewed: usize,
}
impl Judge for PassingJudge {
    fn judge(&mut self, job: Review<'_>) -> Verdict {
        let diff_text = String::from_utf8_lossy(job.diff);
        assert!(
            diff_text.contains("hello from 2-alpha"),
            "unexpected diff passed to judge: {diff_text}"
        );
        self.reviewed += 1;
        Verdict::new(VerdictValue::Pass, Some("fake-judge-model".to_owned()))
    }
}

type DbTask = Box<dyn FnOnce(&mut orch_store::Connection, &Board, &EngineFacts) + Send>;

struct LiveHarness {
    root: PathBuf,
    state_root: PathBuf,
    control_dir: PathBuf,
    src_repo: PathBuf,
    can_repo: PathBuf,
    db_path: PathBuf,
    sock: PathBuf,
    peek_store: Arc<Mutex<PeekStore>>,
    done: Arc<AtomicBool>,
    stopper: Stopper,
    db_tx: mpsc::Sender<(DbTask, mpsc::Sender<()>)>,
    manager: Option<thread::JoinHandle<()>>,
    server: Option<thread::JoinHandle<()>>,
}

impl LiveHarness {
    fn start(tag: &str) -> Self {
        let root = short_tmp(tag);
        let state_root = root.join("state");
        private_dir(&state_root);
        private_dir(&state_root.join("repos"));
        private_dir(&state_root.join("worktrees"));
        let control_dir = root.join("control");
        write_control_folder(&control_dir);

        let src_repo = root.join("src");
        private_dir(&src_repo);
        run_git(&src_repo, &["init", "-b", "main"]);
        run_git(&src_repo, &["config", "user.name", "Tester"]);
        run_git(&src_repo, &["config", "user.email", "tester@example.com"]);
        fs::write(src_repo.join("README.md"), "# 2-alpha e2e\n").unwrap();
        run_git(&src_repo, &["add", "README.md"]);
        run_git(&src_repo, &["commit", "-m", "initial"]);

        let can_repo = state_root.join("repos/R1.git");
        run_git(
            &root,
            &[
                "clone",
                "--bare",
                src_repo.to_str().unwrap(),
                can_repo.to_str().unwrap(),
            ],
        );

        let db_path = state_root.join("orch.db");
        let sock = state_root.join("human.sock");
        let stop_file = state_root.join("stop-requested");

        let mut conn = orch_store::open(&db_path).unwrap();
        orch_store::migrate(&mut conn).unwrap();
        let plan = apply::plan(&conn, &control_dir).unwrap();
        apply::apply(&mut conn, &control_dir, &plan.hash, NOW - 10.0).unwrap();
        orch_store::write(&mut conn, |tx| {
            tx.execute(
                "INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at) \
                 VALUES ('R1', ?1, ?2, 'main', ?3)",
                (
                    src_repo.to_str().unwrap(),
                    can_repo.to_str().unwrap(),
                    NOW - 10.0,
                ),
            )?;
            Ok(())
        })
        .unwrap();

        let initial_detect = build_detect_report(DetectInputs {
            at: NOW - 5.0,
            clis: vec![CliDetect {
                harness: "codex".to_owned(),
                path_display: Some("/usr/local/bin/codex".to_owned()),
                version: Some("1.0.0".to_owned()),
                tested: true,
                adapter: "codex".to_owned(),
                login: LoginState::Missing,
                credential: "oauth".to_owned(),
                model_tiers: Some(2),
                quota_source: QuotaSource::Probe,
                catalog_source: "cli".to_owned(),
            }],
            docker: DockerDetect {
                installed: true,
                running: true,
                version: Some("27.0.0".to_owned()),
                memory_gib: Some(8.0),
            },
            git_ok: true,
            python_ok: true,
            platform: detect_platform(),
            terminal: detect_terminal(Some("iTerm.app"), Some("truecolor"), "linux"),
            folder: FolderInfo {
                path_display: src_repo.to_string_lossy().into_owned(),
                kind: FolderKind::Git,
                default_branch: Some("main".to_owned()),
                dirty_files: Some(0),
                manifests: Vec::new(),
                languages: Vec::new(),
            },
            locale: Locale::En,
            loose_secret_accounts: Vec::new(),
            agent_terminal: false,
            tested_version_specs: BTreeMap::new(),
        });
        let board = Board::reading(control_dir.clone(), Some("en_US.UTF-8".to_owned()))
            .with_state_root(state_root.clone())
            .with_detect(initial_detect)
            .with_cli_probe(|harness| CliDetect {
                harness: harness.to_owned(),
                path_display: Some(format!("/usr/local/bin/{harness}")),
                version: Some("1.2.3".to_owned()),
                tested: true,
                adapter: harness.to_owned(),
                login: LoginState::Ok,
                credential: "oauth".to_owned(),
                model_tiers: Some(3),
                quota_source: QuotaSource::Probe,
                catalog_source: "cli".to_owned(),
            });
        let peek_store = board.peek_store();
        let facts = EngineFacts::new("run-2alpha-e2e", NOW);
        board.publish(&conn, &facts, NOW).unwrap();

        let (handler, mut desk) = Desk::pair_with(stop_file, || NOW + 1.0, board);
        let server = HumanServer::bind(&sock, Arc::new(handler), allow_all_opts()).unwrap();
        let stopper = server.stopper();
        let server_thread = thread::spawn(move || {
            let _ = server.serve();
        });

        let done = Arc::new(AtomicBool::new(false));
        let done_mgr = Arc::clone(&done);
        let (db_tx, db_rx) = mpsc::channel::<(DbTask, mpsc::Sender<()>)>();
        let mgr_thread = thread::spawn(move || {
            let mut tick_now = NOW + 1.0;
            while !done_mgr.load(Ordering::Relaxed) {
                while let Ok((task, ack)) = db_rx.try_recv() {
                    task(&mut conn, desk.board(), &facts);
                    tick_now += 0.5;
                    let _ = desk.board().publish(&conn, &facts, tick_now);
                    let _ = ack.send(());
                }
                if let Some(ticket) = desk.next(Duration::from_millis(15)) {
                    tick_now += 0.5;
                    ticket.answer(|req| desk.board().answer(&mut conn, &facts, req, 0, tick_now));
                }
                desk.board().settle_action(&mut conn, &facts, tick_now);
            }
            desk.close();
        });

        Self {
            root,
            state_root,
            control_dir,
            src_repo,
            can_repo,
            db_path,
            sock,
            peek_store,
            done,
            stopper,
            db_tx,
            manager: Some(mgr_thread),
            server: Some(server_thread),
        }
    }

    fn on_db(&self, f: impl FnOnce(&mut orch_store::Connection) + Send + 'static) {
        let rx = self.on_db_with_board_async(move |conn, _, _| f(conn));
        rx.recv_timeout(Duration::from_secs(30))
            .expect("manager thread db task timed out");
    }

    fn on_db_with_board_async(
        &self,
        f: impl FnOnce(&mut orch_store::Connection, &Board, &EngineFacts) + Send + 'static,
    ) -> mpsc::Receiver<()> {
        let (ack_tx, ack_rx) = mpsc::channel();
        self.db_tx.send((Box::new(f), ack_tx)).unwrap();
        ack_rx
    }

    fn connect(&self) -> Screen {
        connect_screen(&self.sock, true)
    }
}

impl Drop for LiveHarness {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Relaxed);
        self.stopper.stop();
        if let Some(t) = self.manager.take() {
            let _ = t.join();
        }
        if let Some(t) = self.server.take() {
            let _ = t.join();
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn plain_req(id: &str, params: ActionParams) -> ActionRequest {
    ActionRequest {
        request_id: id.to_owned(),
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

/// Stands in for the manager, which answers a preparation where canonical `main` may be.
struct AnyMain;

impl KnownMain for AnyMain {
    fn knows(&mut self, _main: &str) -> Result<bool, SeedError> {
        Ok(true)
    }

    fn record(&mut self, _mains: Vec<Option<String>>) -> Result<(), SeedError> {
        Ok(())
    }
}

#[test]
fn full_2alpha_mvp_flow_screen0_to_screen5_proof_landing_undo_hold_settings_doctor() {
    let eng = LiveHarness::start("mvp");
    let mut link = eng.connect();

    // -------------------------------------------------------------------------
    // 1. Screen 0: folder inspect + detect + cli_recheck + phase0_start
    // -------------------------------------------------------------------------
    let folder = link.folder(eng.src_repo.to_str().unwrap()).unwrap();
    assert_eq!(folder.kind, FolderKind::Git);
    assert_eq!(folder.default_branch.as_deref(), Some("main"));

    let det_before = link.detect().unwrap();
    assert_eq!(det_before.clis[0].login, LoginState::Missing);
    let recheck = link
        .act(&plain_req(
            "e2e-cli-recheck",
            ActionParams::CliRecheck {
                harness: "codex".to_owned(),
            },
        ))
        .unwrap();
    assert_eq!(recheck.status, ActionStatus::Done);
    let det_after = link.detect().unwrap();
    assert_eq!(det_after.clis[0].login, LoginState::Ok);

    let start_resp = link
        .act(&plain_req(
            "e2e-p0-start",
            ActionParams::Phase0Start {
                text: "Implement hello feature".to_owned(),
                attachments: vec![AttachmentIn {
                    name: "notes.txt".to_owned(),
                    text: "api key sk-ant-api03-PHASE0SECRET1234567890".to_owned(),
                }],
                folder_choice: "here".to_owned(),
                approval_mode: Some(ApprovalMode::ReviewImportant),
            },
        ))
        .unwrap();
    assert_eq!(start_resp.status, ActionStatus::Done);
    let Some(ActionResult::Goal { goal_id }) = start_resp.result else {
        panic!("expected Goal result, got {:?}", start_resp.result);
    };
    poll_until(&mut link, |s| {
        s.phase0.iter().any(|p| {
            p.goal_id == goal_id && p.phase == GoalPhase::Intake && p.attachments.len() == 1
        })
    });
    let att_sha = link.snapshot().unwrap().phase0[0].attachments[0]
        .sha256
        .clone();
    let att_text = fs::read_to_string(
        eng.state_root
            .join("attachments")
            .join(&goal_id)
            .join(&att_sha),
    )
    .unwrap();
    assert!(!att_text.contains("sk-ant-api03-PHASE0SECRET1234567890"));

    // Reverse questions: answer & finish.
    let gid_q = goal_id.clone();
    eng.on_db(move |conn| {
        set_questions(conn, &gid_q, sample_questions(), NOW + 2.0).unwrap();
    });
    poll_until(&mut link, |s| {
        s.phase0.iter().any(|p| {
            p.goal_id == goal_id && p.phase == GoalPhase::Questioning && !p.questions.is_empty()
        })
    });

    assert_eq!(
        link.act(&plain_req(
            "e2e-p0-ans",
            ActionParams::Phase0Answer {
                question_id: "q1".to_owned(),
                choice: AnswerChoice::Opt1,
                free_text: None,
            },
        ))
        .unwrap()
        .status,
        ActionStatus::Done
    );
    assert_eq!(
        link.act(&plain_req(
            "e2e-p0-qdone",
            ActionParams::Phase0QuestionsDone {}
        ))
        .unwrap()
        .status,
        ActionStatus::Done
    );

    // -------------------------------------------------------------------------
    // 2. Screen 1: Blueprint query + blueprint_confirm
    // -------------------------------------------------------------------------
    let bp = e2e_blueprint(&goal_id);
    let bp_seed = bp.clone();
    eng.on_db(move |conn| {
        save_blueprint(conn, &bp_seed).unwrap();
    });
    poll_until(&mut link, |s| {
        s.phase0.iter().any(|p| {
            p.goal_id == goal_id && p.phase == GoalPhase::Blueprint && p.blueprint.is_some()
        })
    });
    let queried_bp = link.blueprint(&goal_id, None).unwrap();
    assert_eq!(queried_bp.version, 1);

    let bp_ref = BlueprintRef {
        goal_id: goal_id.clone(),
        version: queried_bp.version,
        hash: queried_bp.hash.clone(),
    };
    let bp_confirm = link
        .confirm_blueprint("e2e-bp-confirm".into(), &bp_ref)
        .unwrap();
    assert_eq!(bp_confirm.status, ActionStatus::Done);
    poll_until(&mut link, |s| {
        s.phase0
            .iter()
            .any(|p| p.goal_id == goal_id && p.phase == GoalPhase::Preparing)
    });

    // -------------------------------------------------------------------------
    // 3. Screen 2: Deterministic Seed + repo_profiles -> Screen 3 Plan Preview
    // -------------------------------------------------------------------------
    let gid_seed = goal_id.clone();
    let src_seed = eng.src_repo.clone();
    let can_seed = eng.can_repo.clone();
    let state_seed = eng.state_root.clone();
    let ctrl_seed = eng.control_dir.clone();
    let bp_for_seed = bp.clone();
    eng.on_db(move |conn| {
        let guard = FolderGuard::new(state_seed, ctrl_seed, None);
        let langs = vec!["shell".to_owned()];
        let manifests: Vec<String> = Vec::new();
        let req = SeedRequest {
            repo_id: "R1",
            source_kind: FolderKind::Git,
            source_repo: &src_seed,
            canonical_repo: &can_seed,
            default_branch: "main",
            blueprint: &bp_for_seed,
            languages: &langs,
            manifests: &manifests,
            guard: &guard,
        };
        let seed_out = prepare_seed(
            &req,
            NOW + 8.0,
            |_| Ok(None),
            |_| Ok(true),
            |_| true,
            &mut AnyMain,
        )
        .unwrap();
        orch_store::write(conn, |tx| {
            orch_store::v4::upsert_repo_profile(tx, &seed_out.profile)
        })
        .unwrap();
        assert!(!seed_out.seed_sha.is_empty());
        let planning = update_prepare(
            conn,
            &gid_seed,
            &PrepareProgress {
                steps: vec![
                    (PrepareStep::Canonical, StepStatus::Ok),
                    (PrepareStep::Environment, StepStatus::Ok),
                ],
                failed_detail: None,
                log_tail: Vec::new(),
                skipped_detail: None,
                suites_left_out: None,
            },
            None,
            NOW + 8.5,
        )
        .unwrap();
        assert_eq!(planning.phase, GoalPhase::Planning);
        set_plan_preview(conn, &gid_seed, &e2e_plan(), None, None, NOW + 9.0).unwrap();
    });
    poll_until(&mut link, |s| {
        s.phase0
            .iter()
            .any(|p| p.goal_id == goal_id && p.phase == GoalPhase::Launching && p.plan.is_some())
    });
    let plan = link.plan(&goal_id).unwrap();
    assert_eq!(plan.cards.len(), 1);

    // LaunchNow (Enter modal) -> goal becomes active/running with materialized card.
    let launch_resp = link
        .act(&ActionRequest {
            request_id: "e2e-launch".to_owned(),
            action: ActionKind::LaunchNow,
            item_id: None,
            target: Some(TargetRef {
                kind: Kind::Goal,
                id: goal_id.clone(),
            }),
            params: ActionParams::LaunchNow {},
            expect: Expect {
                snapshot_seq: None,
                item_version: None,
                blueprint: None,
                merge_id: None,
            },
        })
        .unwrap();
    assert_eq!(launch_resp.status, ActionStatus::Done);
    poll_until(&mut link, |s| {
        s.goals
            .iter()
            .any(|g| g.goal_id == goal_id && g.phase == GoalPhase::Running)
            && !s.cards.is_empty()
    });
    let card_id = link.snapshot().unwrap().cards[0].card_id.clone();

    // -------------------------------------------------------------------------
    // 4. Execution: fake-CLI worker + live PeekStore + nonexec check + blind judge + merge
    // -------------------------------------------------------------------------
    let peek_for_worker = Arc::clone(&eng.peek_store);
    let state_for_exec = eng.state_root.clone();
    let can_for_exec = eng.can_repo.clone();
    let db_for_exec = eng.db_path.clone();
    let work_root = eng.root.join("worker-wt");
    private_dir(&work_root);
    let (inflight_tx, inflight_rx) = mpsc::channel::<String>();
    let (resume_tx, resume_rx) = mpsc::channel::<()>();
    let exec_done_rx = eng.on_db_with_board_async(move |conn, board, facts| {
        let git = Git::new(&state_for_exec.join("gitconfig"), GitOptions::default()).unwrap();
        let canonical = Canonical::new(git, &can_for_exec);
        let worker_offering = Offering {
            id: "codex-sub".to_owned(),
            harness: "codex".to_owned(),
            route: "sub".to_owned(),
            model_alias: "gpt5".to_owned(),
            model: "gpt-5".to_owned(),
            effort: None,
            model_vendor: "openai".to_owned(),
            limit_owner: "openai-sub".to_owned(),
        };
        let judge_offering = Offering {
            id: "claude-sub".to_owned(),
            harness: "claude".to_owned(),
            route: "sub".to_owned(),
            model_alias: "sonnet".to_owned(),
            model: "claude-sonnet".to_owned(),
            effort: None,
            model_vendor: "anthropic".to_owned(),
            limit_owner: "anthropic-sub".to_owned(),
        };
        let workers = [worker_offering];
        let verifiers = [judge_offering];
        let mut fake_worker = FakeCliWorker {
            peek: peek_for_worker,
            work_root,
            on_inflight: Box::new(move |attempt_id| {
                let ro = orch_store::open_read_only(&db_for_exec).unwrap();
                board.publish(&ro, facts, NOW + 20.0).unwrap();
                inflight_tx.send(attempt_id.to_owned()).unwrap();
                resume_rx
                    .recv_timeout(Duration::from_secs(15))
                    .expect("test thread to finish live peek");
            }),
        };
        let mut checker = NonexecChecker;
        let mut judge = PassingJudge { reviewed: 0 };
        let clock = FixedClock(NOW + 20.0);
        let mut engine = Engine::new(
            conn,
            "R1",
            &canonical,
            &workers,
            Ports {
                worker: &mut fake_worker,
                checker: &mut checker,
                judge: &mut judge,
                clock: &clock,
            },
        )
        .with_verifiers(&verifiers);
        for _ in 0..16 {
            if !engine.tick().unwrap() {
                break;
            }
        }
        assert_eq!(judge.reviewed, 1);
    });

    // Live Peek & Raw Log queries over the real Unix socket while the worker is in-flight
    // (verifying secret redaction on real `PeekStore` output).
    let attempt_id = inflight_rx
        .recv_timeout(Duration::from_secs(15))
        .expect("worker to enter in-flight state");
    poll_until(&mut link, |s| {
        s.cards.iter().any(|c| {
            c.card_id == card_id
                && c.state == CardState::Running
                && c.attempt_id.as_deref() == Some(attempt_id.as_str())
        })
    });
    let live_peek = link.peek(&card_id, &attempt_id, Instant::now()).unwrap();
    assert_eq!(live_peek.view().card_id, card_id);
    let raw_page = link.raw_log(&live_peek, 0).unwrap();
    let raw_joined: String = raw_page
        .lines
        .iter()
        .map(|l| l.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(raw_joined.contains("writing src/hello.txt cleanly"));
    assert!(!raw_joined.contains("sk-ant-api03-SECRETTOKEN1234567890"));
    resume_tx.send(()).unwrap();
    exec_done_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("engine execution tick loop");

    poll_until(&mut link, |s| {
        s.cards
            .iter()
            .any(|c| c.card_id == card_id && c.state == CardState::Merged)
    });
    let main_after_merge = run_git(&eng.can_repo, &["rev-parse", "refs/heads/main"]);
    assert_eq!(
        run_git(
            &eng.can_repo,
            &["show", &format!("{main_after_merge}:src/hello.txt")]
        ),
        "hello from 2-alpha"
    );
    let ro = orch_store::open_read_only(&eng.db_path).unwrap();

    // -------------------------------------------------------------------------
    // 5. M1 CLI Proof Preview (`run_cli_proofs`, `proof`, `proof_text`, `preview_ready`)
    // -------------------------------------------------------------------------
    let gid_proof = goal_id.clone();
    let state_proof = eng.state_root.clone();
    let can_proof = eng.can_repo.clone();
    let proof_sha = main_after_merge.clone();
    eng.on_db(move |conn| {
        let proof_wt = state_proof.join("proof-wt");
        let git = Git::new(&state_proof.join("gitconfig"), GitOptions::default()).unwrap();
        let canonical = Canonical::new(git, &can_proof);
        canonical
            .write_files(&proof_sha, &proof_wt)
            .expect("export proof worktree");
        let step = ProofStep {
            proof_id: "cli-hello".to_owned(),
            kind: ProofKind::CliTranscript,
            path: ProofPath::Success,
            area: None,
            command: Some(CommandSpec {
                argv: vec![
                    "/bin/sh".to_owned(),
                    "-c".to_owned(),
                    "cat src/hello.txt".to_owned(),
                ],
                cwd: ".".to_owned(),
                env: Vec::new(),
                timeout_s: 30,
                display: "cat src/hello.txt".to_owned(),
            }),
            route: None,
            ui: Vec::new(),
            stdin: None,
            transitions: Vec::new(),
            expect: ProofExpect {
                http: Vec::new(),
                dom: Vec::new(),
                exit_code: Some(0),
                stdout_contains: vec!["hello from 2-alpha".to_owned()],
                metric_check: None,
                limits: None,
            },
            required: true,
        };
        let out = run_cli_proofs(
            conn,
            &CliProofRunRequest {
                state_root: &state_proof,
                work_dir: &proof_wt,
                bundle_id: "B-E2E-1",
                goal_id: &gid_proof,
                card_id: None,
                milestone: Milestone::M1,
                sha: &proof_sha,
                playbook: PlaybookKind::Feature,
                steps: &[step],
                setup: &[],
                mocks: &[],
                scores: &[],
                now: NOW + 25.0,
            },
        )
        .unwrap();
        assert!(out.passed);
    });
    poll_until(&mut link, |s| {
        s.goals
            .iter()
            .any(|g| g.goal_id == goal_id && g.preview_ready)
    });
    let bundle = link.proof(ProofTarget::Goal(&goal_id, None)).unwrap();
    assert_eq!(bundle.artifacts.len(), 1);
    let proof_txt = link
        .proof_text(&bundle, &bundle.artifacts[0].artifact_id)
        .unwrap();
    assert!(proof_txt.text.contains("hello from 2-alpha"));

    // -------------------------------------------------------------------------
    // 6. Screen 5: Completion Briefing + MarkRead + LandingApply + UndoGoal
    // -------------------------------------------------------------------------
    // The last merge made the completion briefing on its own and moved the goal from
    // `running` to `briefing` (DESIGN.md §25.0).
    poll_until(&mut link, |s| {
        s.goals.iter().any(|g| {
            g.goal_id == goal_id && g.phase == GoalPhase::Briefing && g.briefing_id.is_some()
        }) && s.unread_briefings > 0
    });
    let brief_id = link
        .snapshot()
        .unwrap()
        .goals
        .iter()
        .find(|g| g.goal_id == goal_id)
        .and_then(|g| g.briefing_id.clone())
        .unwrap();
    let brief = link.briefing(&brief_id).unwrap();
    assert_eq!(brief.goal_id.as_deref(), Some(goal_id.as_str()));
    assert_eq!(brief.stats.cards_done, 1);
    // The worker wrote one line in one new file, and the diff names its card.
    let size = brief.stats.change_size.expect("how much changed");
    assert_eq!((size.files, size.added, size.removed), (1, 1, 0));
    let diff = link.diff(DiffTarget::Goal(&goal_id), None).unwrap();
    let by: Vec<_> = diff.files.iter().map(|f| f.card_ids.as_deref()).collect();
    assert_eq!(by, [Some(&[card_id.clone()][..])]);
    // The stored target is the applied policy's, as the snapshot shows it, not the default.
    assert_eq!(brief.verify_share.target, 0.57);
    let shown = link.snapshot().unwrap();
    let goal = shown.goals.iter().find(|g| g.goal_id == goal_id).unwrap();
    assert_eq!(goal.verify_share.target, 0.57);
    assert_eq!(
        link.act(&plain_req(
            "e2e-brief-read",
            ActionParams::BriefingMarkRead {
                briefing_id: brief_id.clone(),
            },
        ))
        .unwrap()
        .status,
        ActionStatus::Done
    );
    poll_until(&mut link, |s| s.unread_briefings == 0);

    // LandingApply (branch target `orch/<goal_id>`).
    let land_resp = link
        .request_landing("e2e-land".to_owned(), &brief, LandingTarget::Branch)
        .unwrap();
    assert_eq!(land_resp.status, ActionStatus::NeedsConfirm);
    let ch_land = land_resp.challenge.unwrap();
    assert_eq!(
        link.confirm(&ch_land.challenge_id, "e2e-land-ok".into(), NOW + 32.0)
            .unwrap()
            .status,
        ActionStatus::Done
    );
    poll_until(&mut link, |s| {
        s.goals
            .iter()
            .any(|g| g.goal_id == goal_id && g.phase == GoalPhase::Landed)
    });
    let landed_ref = format!("refs/heads/orch/{goal_id}");
    assert_eq!(
        run_git(&eng.src_repo, &["rev-parse", &landed_ref]),
        main_after_merge
    );

    // UndoGoal through plain `Board` (runs real `repo_profiles.verification` check `smoke_readme`
    // after it is accepted).
    let undo_resp = link
        .act(&ActionRequest {
            request_id: "e2e-undo-goal".to_owned(),
            action: ActionKind::UndoGoal,
            item_id: None,
            target: Some(TargetRef {
                kind: Kind::Goal,
                id: goal_id.clone(),
            }),
            params: ActionParams::UndoGoal {
                goal_id: goal_id.clone(),
            },
            expect: Expect {
                snapshot_seq: None,
                item_version: None,
                blueprint: None,
                merge_id: None,
            },
        })
        .unwrap();
    assert_eq!(undo_resp.status, ActionStatus::NeedsConfirm);
    let ch_undo = undo_resp.challenge.unwrap();
    assert_eq!(
        link.confirm(&ch_undo.challenge_id, "e2e-undo-ok".into(), NOW + 35.0)
            .unwrap()
            .status,
        ActionStatus::Accepted
    );
    poll_until(&mut link, |s| {
        s.goals
            .iter()
            .any(|g| g.goal_id == goal_id && g.phase == GoalPhase::Running)
            && s.cards
                .iter()
                .any(|c| c.card_id == card_id && c.state == CardState::Held)
            && s.todo
                .decide_now
                .iter()
                .any(|i| i.kind == TodoKind::Unhold && i.item_id == format!("unhold:{card_id}"))
    });
    let main_after_undo = run_git(&eng.can_repo, &["rev-parse", "refs/heads/main"]);
    assert_ne!(main_after_undo, main_after_merge);
    assert_eq!(
        run_git(&eng.src_repo, &["rev-parse", &landed_ref]),
        main_after_undo
    );

    // -------------------------------------------------------------------------
    // 7. Hold Diagnosis + Human Workspace Materialize/Edit/Collect/Check
    // -------------------------------------------------------------------------
    let unhold_item = link
        .snapshot()
        .unwrap()
        .todo
        .decide_now
        .iter()
        .find(|i| i.kind == TodoKind::Unhold && i.item_id == format!("unhold:{card_id}"))
        .cloned()
        .expect("unhold todo item");
    let diag = link.diagnosis(&unhold_item).unwrap();
    let ws_open = link
        .act_on_diagnosis(
            "e2e-ws-open".into(),
            &diag,
            ActionParams::HoldOpenWorkspace {
                card_id: card_id.clone(),
            },
        )
        .unwrap();
    assert_eq!(ws_open.status, ActionStatus::Done);
    let Some(ActionResult::WorkspacePath { path: ws_path, .. }) = ws_open.result else {
        panic!("expected WorkspacePath, got {:?}", ws_open.result);
    };
    assert_eq!(
        fs::read_to_string(Path::new(&ws_path).join("src/hello.txt")).unwrap(),
        "hello from 2-alpha\n"
    );
    fs::write(
        Path::new(&ws_path).join("src/hello.txt"),
        "human refined 2-alpha\n",
    )
    .unwrap();
    let ws_done = link
        .act_on_diagnosis(
            "e2e-ws-done".into(),
            &diag,
            ActionParams::HoldWorkspaceDone {
                card_id: card_id.clone(),
                note: None,
            },
        )
        .unwrap();
    assert_eq!(ws_done.status, ActionStatus::NeedsConfirm);
    let ch_ws = ws_done.challenge.unwrap();
    assert!(ch_ws.human_only);
    assert_eq!(
        link.confirm(&ch_ws.challenge_id, "e2e-ws-done-ok".into(), NOW + 38.0)
            .unwrap()
            .status,
        ActionStatus::Accepted
    );
    poll_until(&mut link, |s| {
        s.cards
            .iter()
            .any(|c| c.card_id == card_id && c.state == CardState::Checking)
    });
    let attempts = orch_store::read::list_attempts_for_card(&ro, &card_id).unwrap();
    assert_eq!(attempts.len(), 2);
    let human_attempt = attempts
        .iter()
        .find(|a| a.offering_id == "human")
        .expect("human attempt");
    assert_eq!(human_attempt.offering_id, "human");
    assert_eq!(human_attempt.role, "chore");
    assert_eq!(human_attempt.outcome.as_deref(), Some("succeeded"));
    assert!(
        orch_store::work::attempt_end_mark(&ro, &human_attempt.id)
            .unwrap()
            .is_some(),
        "human workspace fix must persist EndMark"
    );
    let human_tree = human_attempt.result_tree.as_deref().unwrap();
    assert_eq!(
        run_git(
            &eng.can_repo,
            &["show", &format!("{human_tree}:src/hello.txt")]
        ),
        "human refined 2-alpha"
    );

    // -------------------------------------------------------------------------
    // 8. Settings & Doctor over the real Unix socket
    // -------------------------------------------------------------------------
    let settings = link.settings().unwrap();
    assert!(
        settings
            .rows
            .iter()
            .any(|r| r.key == SettingKey::HumanReservePct)
    );
    let set_resp = link
        .act(&plain_req(
            "e2e-set-reserve",
            ActionParams::SettingsSet {
                key: SettingKey::HumanReservePct,
                value: Scalar::Int(30),
            },
        ))
        .unwrap();
    assert_eq!(set_resp.status, ActionStatus::NeedsConfirm);
    let ch_set = set_resp.challenge.unwrap();
    assert_eq!(
        link.confirm(&ch_set.challenge_id, "e2e-set-ok".into(), NOW + 40.0)
            .unwrap()
            .status,
        ActionStatus::Done
    );
    poll_until(&mut link, |s| s.modes.human_reserve_pct == 30);

    assert_eq!(link.doctor(), Err(LinkError::UnknownQuery));
    let expected_doc = doctor_report(DoctorInputs {
        at: NOW + 41.0,
        clis: det_after.clis.clone(),
        docker: det_after.docker.clone(),
        git_ok: true,
        loose_secret_accounts: Vec::new(),
        limits: Vec::new(),
        skills: Vec::new(),
        idle_rules: Vec::new(),
    });
    let doc_seed = expected_doc.clone();
    eng.on_db(move |conn| {
        save_last_report(conn, &doc_seed, NOW + 41.0).unwrap();
    });
    assert_eq!(link.doctor().unwrap(), expected_doc);
}

// =============================================================================
// Test 2: Real `Resident` foreground lease expiry -> auto-pause -> RecoveryResume
// =============================================================================

#[derive(Default)]
struct RecordingPool {
    started: Arc<Mutex<Vec<String>>>,
    printed: Vec<(String, Output)>,
}

/// What a worker printed: the model it runs on, a tool call and its account's use of one limit.
fn worker_output() -> Output {
    let body = |v| Event::new("claude", serde_json::from_value::<EventBody>(v).unwrap());
    Output {
        at: NOW + 1.0,
        line: "raw worker line".into(),
        events: vec![
            body(serde_json::json!({"event": "init", "model": "critic-model-2026"})),
            body(serde_json::json!({
                "event": "tool_use", "name": "Read", "input": {"file_path": "t.txt"},
            })),
            body(serde_json::json!({
                "event": "rate_limit", "status": "allowed", "window": "five_hour",
                "utilization": 0.4, "resets_at": NOW + 900.0,
            })),
        ],
    }
}

impl Pool for RecordingPool {
    type Bound = ();

    fn bind(&mut self, _card: &str, _offering: &Offering) -> Result<Option<()>, WorkerFailure> {
        Ok(Some(()))
    }

    fn start(&mut self, (): (), claim: Arc<Claim>) -> Result<(), WorkerFailure> {
        self.started
            .lock()
            .unwrap()
            .push(claim.work().card.id.clone());
        self.printed
            .push((claim.work().attempt_id.to_owned(), worker_output()));
        Ok(())
    }

    fn try_join(&mut self) -> Option<Completion> {
        None
    }

    fn heard(&mut self) -> Vec<(String, Output)> {
        std::mem::take(&mut self.printed)
    }
}

struct NoopJudge;
impl LiveJudge for NoopJudge {
    fn try_judge(&mut self, _job: Review<'_>, _summary: &str) -> Result<Verdict, WorkerFailure> {
        Ok(Verdict::new(VerdictValue::Pass, None))
    }
}

fn write_fake_pytest_python(path: &Path) {
    let script = r#"#!/bin/sh
if [ "$1" = "-I" ]; then
  printf 'os sys\n'
  exit 0
fi
out=''
for a in "$@"; do
  case "$a" in
    --junitxml=*) out="${a#--junitxml=}" ;;
  esac
done
if [ -n "$out" ]; then
  cat <<'EOF' > "$out"
<testsuite name="pytest" tests="2" errors="0" failures="1" skipped="0">
  <testcase classname="test_probe" file="test_probe.py" name="test_ready"/>
  <testcase classname="test_probe" file="test_probe.py" name="test_red"><failure message="red">red</failure></testcase>
</testsuite>
EOF
fi
printf '\nVERSIONS 3.12.0 8.0.0\nROOT json re\nSRC\n'
exit 1
"#;
    test_program::install(path, script);
}

#[test]
fn resident_foreground_lease_loss_auto_pauses_and_recovery_resume_restores_dispatch() {
    let root = short_tmp("lease");
    let state_root = root.join("state");
    private_dir(&state_root);
    for sub in ["repos", "worktrees", "repos/R1.git"] {
        private_dir(&state_root.join(sub));
    }
    let paths = StatePaths::new(state_root.clone());
    let can_path = state_root.join("repos/R1.git");
    let git = Git::new(&state_root.join("gitconfig"), GitOptions::default()).unwrap();
    git.run(
        &["init", "--bare", "-q", can_path.to_str().unwrap()],
        &Run::default(),
    )
    .unwrap();
    let canonical = Canonical::new(git, &can_path);
    let empty_tree = canonical.write_tree(&BTreeMap::new()).unwrap();
    canonical
        .set_ref(
            MAIN_REF,
            &canonical.commit_for_tree(&empty_tree, None).unwrap(),
        )
        .unwrap();
    let baseline = canonical.integrity_baseline().unwrap();

    let control_dir = root.join("control");
    write_control_folder(&control_dir);

    let mut db = orch_store::open(paths.db()).unwrap();
    orch_store::migrate(&mut db).unwrap();
    let plan = apply::plan(&db, &control_dir).unwrap();
    apply::apply(&mut db, &control_dir, &plan.hash, NOW).unwrap();
    orch_store::write(&mut db, |tx| {
        tx.execute(
            "INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at) \
             VALUES ('R1', ?1, ?2, 'main', ?3)",
            (root.to_str().unwrap(), can_path.to_str().unwrap(), NOW),
        )?;
        tx.execute(
            "INSERT INTO goals (id, repo_id, prompt, state, phase, allowed_effects, \
             created_at, updated_at) \
             VALUES ('G1', 'R1', 'lease goal', 'active', 'running', '[]', ?1, ?1)",
            [NOW],
        )?;
        tx.execute(
            "INSERT INTO lineages (id, repo_id, owns_paths, test_ids, created_at, updated_at) \
             VALUES ('L1', 'R1', '[]', '[]', ?1, ?1)",
            [NOW],
        )?;
        tx.execute(
            "INSERT INTO cards (id, goal_id, repo_id, lineage_id, slug, kind, spec, state, \
             created_at, updated_at) \
             VALUES ('C00001', 'G1', 'R1', 'L1', 'C00001', 'chore', \
             json_object('slug', 'C00001', 'kind', 'chore', 'title', 'Ready card', \
             'instructions', 'Edit t.txt'), 'ready', ?1, ?1)",
            [NOW],
        )?;
        kv_set(tx, "repo:R1:integrity", &baseline, NOW)
    })
    .unwrap();
    drop(db);

    let started = Arc::new(Mutex::new(Vec::new()));
    let pool = RecordingPool {
        started: Arc::clone(&started),
        printed: Vec::new(),
    };
    let sock = paths.human_socket();
    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_mgr = Arc::clone(&stop_flag);
    let step_gate = Arc::new(AtomicBool::new(false));
    let step_gate_mgr = Arc::clone(&step_gate);
    let ready_tx = {
        let (tx, rx) = mpsc::channel::<()>();
        let paths_mgr = paths.clone();
        let ctrl_mgr = control_dir.clone();
        let handle = thread::spawn(move || {
            let clock = FixedClock(NOW + 1.0);
            let mut measure = || {
                Some(Point::Mac(MacPoint {
                    ts: NOW + 1.0,
                    h: 64 << 30,
                    pressure: "normal".into(),
                    disk_free: Some(120 << 30),
                    ..MacPoint::default()
                }))
            };
            let python = paths_mgr.root.join("fake-python");
            write_fake_pytest_python(&python);
            let mut resident =
                Resident::open(&paths_mgr, "R1", &python, pool, &mut measure, &clock).unwrap();
            let board = Board::reading(ctrl_mgr, Some("en_US.UTF-8".to_owned()))
                .with_lease_ttl(Duration::from_secs(2));
            resident
                .serve_humans_with_board(allow_all_opts(), board)
                .unwrap();
            resident.set_run_mode(RunMode::Foreground);
            let _ = tx.send(());
            let mut judge = NoopJudge;
            while !stop_mgr.load(Ordering::Relaxed) {
                resident.wait(Duration::from_millis(15));
                if step_gate_mgr.load(Ordering::Acquire) {
                    let _ = resident.step(&mut judge);
                }
            }
        });
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        handle
    };

    // 1. First foreground screen connects and holds the real screen lease, then stops renewing
    //    (simulating a hung/frozen foreground TUI) so the lease genuinely expires. The TTL is
    //    longer than a client takes to connect again, as the real 15 s are.
    let mut link1 = connect_screen(&sock, true);
    assert!(link1.client_mut().has_lease());

    // 2. Wait past the TTL so the foreground lease genuinely expires (`LeaseState::Lost`),
    //    then enable `Resident::step` — Resident must auto-pause and block dispatching C00001.
    thread::sleep(Duration::from_millis(2100));
    step_gate.store(true, Ordering::Release);
    drop(link1);

    let mut link2 = connect_screen(&sock, false);
    poll_until(&mut link2, |s| {
        s.engine.state == EngineState::Paused
            && s.engine.paused_reason.as_deref() == Some("lease_lost")
            && s.recovery.as_ref().is_some_and(|r| {
                r.goal_ids == vec!["G1".to_owned()] && r.cards_left == 1 && r.cause == "lease_lost"
            })
            && s.goals.iter().any(|g| g.goal_id == "G1" && g.interrupted)
    });
    assert!(
        started.lock().unwrap().is_empty(),
        "ready card must not dispatch while foreground lease-loss pause is active"
    );
    drop(link2);

    // 3. Reconnected foreground screen acquires a fresh lease: the durable `lease_lost` pause and
    //    `RecoveryBanner` MUST remain in place until the human explicitly chooses RecoveryResume.
    let mut link3 = connect_screen(&sock, true);
    assert!(link3.client_mut().has_lease());
    assert_eq!(link3.snapshot().unwrap().engine.state, EngineState::Paused);
    assert!(link3.snapshot().unwrap().recovery.is_some());
    assert!(started.lock().unwrap().is_empty());

    let resume = link3
        .act(&plain_req(
            "e2e-recovery-resume",
            ActionParams::RecoveryResume {
                goal_ids: vec!["G1".to_owned()],
            },
        ))
        .unwrap();
    assert_eq!(resume.status, ActionStatus::Done);
    let resume_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let _ = link3.poll().unwrap();
        if let Some(s) = link3.snapshot()
            && s.engine.state == EngineState::Running
            && s.engine.paused_reason.is_none()
            && s.recovery.is_none()
            && s.goals.iter().all(|g| !g.interrupted)
        {
            break;
        }
        let _ = link3.client_mut().renew_lease();
        assert!(
            Instant::now() < resume_deadline,
            "engine did not resume after RecoveryResume; latest={:?}",
            link3.snapshot()
        );
        thread::sleep(Duration::from_millis(15));
    }

    let dispatch_deadline = Instant::now() + Duration::from_secs(5);
    while started.lock().unwrap().is_empty() {
        let _ = link3.client_mut().renew_lease();
        assert!(
            Instant::now() < dispatch_deadline,
            "C00001 was not dispatched after RecoveryResume"
        );
        thread::sleep(Duration::from_millis(20));
    }
    let dispatched: BTreeSet<String> = started.lock().unwrap().iter().cloned().collect();
    assert!(dispatched.contains("C00001"));

    // 4. What the worker prints reaches the screen: its activity, the model and the limit it
    //    reports and the timeline and raw log of its attempt.
    let shown_deadline = Instant::now() + Duration::from_secs(5);
    let (attempt, model) = loop {
        let _ = link3.poll().unwrap();
        let _ = link3.client_mut().renew_lease();
        if let Some(s) = link3.snapshot()
            && let Some(card) = s.cards.iter().find(|c| c.card_id == "C00001")
            && let Some(line) = &card.activity
            && line.object.as_ref().is_some_and(|o| o.text == "t.txt")
            && let Some(model) = &card.model
            && model.reported.as_deref() == Some("critic-model-2026")
            && s.limits
                .iter()
                .any(|l| l.account == "anthropic:subscription" && l.used_pct == Some(40.0))
        {
            assert_eq!(line.tool_calls, 1);
            assert_eq!(model.requested.as_deref(), Some("critic-model"));
            assert_eq!(model.confidence, ModelConfidence::CliReported);
            let chore = s
                .orchestration
                .roles
                .iter()
                .find(|r| r.role == "chore")
                .unwrap();
            assert_eq!(chore.running_attempts, 1);
            assert_eq!(chore.models, std::slice::from_ref(model));
            break (card.attempt_id.clone().unwrap(), card.model.clone());
        }
        assert!(
            Instant::now() < shown_deadline,
            "the worker's output is not on the screen; latest={:?}",
            link3.snapshot()
        );
        thread::sleep(Duration::from_millis(15));
    };
    let peek = link3.peek("C00001", &attempt, Instant::now()).unwrap();
    // Its limit, still allowed, stands among the limits alone.
    assert_eq!(peek.view().entries.len(), 1);
    assert_eq!(peek.view().model, model);
    assert_eq!(
        link3.raw_log(&peek, 0).unwrap().lines[0].text,
        "raw worker line"
    );

    stop_flag.store(true, Ordering::Relaxed);
    ready_tx.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}
