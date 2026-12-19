//! Coupling point 2 (PORTING.md S5b): the real TUI protocol driver
//! (`orch_tui::link::EngineLink<SocketClient>`) talks to the real Rust engine
//! (`HumanServer` + `EngineHandler` + `Board::reading`) over a Unix domain socket
//! for `settings`, `control_apply`, `settings_set`, `settings_set_list` and
//! `settings_pin` (DESIGN.md §23.3, §27.4, §27.5).
#![cfg(unix)]

use std::fs;
use std::hash::{BuildHasher, RandomState};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use orch_client::{EngineClient as _, SocketAccess, SocketClient};
use orch_contract::{
    ActionParams, ActionRequest, ActionStatus, ApprovalMode, Expect, JudgeDiversity, Scalar,
    SettingKey, SettingRow, SettingsView,
};
use orch_engine::human::handler::{Board, Desk};
use orch_engine::human::server::{HumanServer, PeerContext, ServerOptions, Stopper};
use orch_engine::peercheck::{PeerLevel, PeerVerdict};
use orch_engine::uxview::EngineFacts;
use orch_tui::link::{EngineLink, LinkAccess, LinkError, Sync};

const NOW: f64 = 1_765_400_000.0;
const WAIT: Duration = Duration::from_secs(5);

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

type Screen = EngineLink<SocketClient>;

fn private_dir(path: &Path) {
    fs::DirBuilder::new().mode(0o700).create(path).unwrap();
}

fn write_private(path: &Path, text: &str) {
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

fn write_control_folder(dir: &Path, policy: &str) {
    private_dir(dir);
    private_dir(&dir.join("rubrics"));
    for (name, text) in [
        ("routes.toml", ROUTES),
        ("aliases.toml", ALIASES),
        ("hosts.toml", "[hosts.mac]\nkind = 'mac'\n"),
        ("policy.toml", policy),
        ("rubrics/default.md", "x\n"),
    ] {
        write_private(&dir.join(name), text);
    }
}

struct LiveEngine {
    root: PathBuf,
    control: PathBuf,
    socket: PathBuf,
    stop: Arc<AtomicBool>,
    stopper: Stopper,
    server: Option<thread::JoinHandle<std::io::Result<()>>>,
    manager: Option<thread::JoinHandle<()>>,
}

impl LiveEngine {
    fn start(policy: &str) -> Self {
        let id = RandomState::new().hash_one(());
        let root = Path::new("/tmp").join(format!("orch-cset-{id:016x}"));
        private_dir(&root);
        let root = root.canonicalize().unwrap();
        let control = root.join("control");
        write_control_folder(&control, policy);

        let socket = root.join("human.sock");
        let stop_file = root.join("stop-request");
        let board = Board::reading(control.clone(), Some("en_US.UTF-8".into()));
        let (handler, desk) = Desk::pair_with(stop_file, || NOW, board);

        let mut conn = orch_store::open(root.join("orch.db")).unwrap();
        orch_store::migrate(&mut conn).unwrap();
        let facts = EngineFacts::new("run-settings", NOW);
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

        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let manager = thread::spawn(move || {
            let mut step = 0.0_f64;
            while !stop_flag.load(Ordering::SeqCst) {
                if let Some(ticket) = desk.next(Duration::from_millis(10)) {
                    step += 0.1;
                    let t = NOW + step;
                    ticket.answer(|req| desk.board().answer(&mut conn, &facts, req, 0, t));
                }
            }
        });

        Self {
            root,
            control,
            socket,
            stop,
            stopper,
            server: Some(serving),
            manager: Some(manager),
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

fn change(id: &str, params: ActionParams) -> ActionRequest {
    ActionRequest::new(
        id,
        params,
        None,
        None,
        Expect {
            snapshot_seq: None,
            item_version: None,
            blueprint: None,
            merge_id: None,
        },
    )
}

fn poll_until(link: &mut Screen, mut pred: impl FnMut(&Screen) -> bool) {
    let deadline = Instant::now() + WAIT;
    loop {
        if pred(link) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for snapshot update: {:?}",
            link.snapshot()
        );
        match link.poll() {
            Ok(Sync::Events(0)) => thread::sleep(Duration::from_millis(10)),
            Ok(_) => {}
            Err(e) => panic!("poll failed: {e:?}"),
        }
    }
}

fn row(view: &SettingsView, key: SettingKey) -> SettingRow {
    view.rows
        .iter()
        .find(|r| r.key == key)
        .cloned()
        .unwrap_or_else(|| panic!("missing setting row {key:?}"))
}

fn apply_pending(link: &mut Screen, id: &str) {
    let item = link
        .snapshot()
        .unwrap()
        .todo
        .decide_now
        .iter()
        .find(|i| i.item_id == "control_apply:all")
        .cloned()
        .expect("control_apply:all row");
    let asked = link.control_apply(id.into(), &item).unwrap();
    assert_eq!(asked.status, ActionStatus::NeedsConfirm, "{asked:?}");
    let ch = asked.challenge.expect("apply challenge");
    assert!(ch.human_only);
    let done = link
        .confirm(&ch.challenge_id, format!("{id}-confirm"), NOW)
        .unwrap();
    assert_eq!(done.status, ActionStatus::Done, "{done:?}");
    poll_until(link, |l| {
        l.snapshot()
            .unwrap()
            .todo
            .decide_now
            .iter()
            .all(|i| i.item_id != "control_apply:all")
    });
}

#[test]
fn settings_weaken_and_strengthen_flow_between_tui_and_engine() {
    let engine = LiveEngine::start("[quota]\nhuman_reserve_pct = 20\n");
    let mut link = engine.connect();

    // Before first apply, settings query still succeeds and passes all TUI row validation.
    let before = link.settings().unwrap();
    assert_eq!(
        row(&before, SettingKey::HumanReservePct).value,
        Scalar::Int(20)
    );
    apply_pending(&mut link, "apply-init");

    let snap = link.snapshot().unwrap();
    assert_eq!(snap.modes.human_reserve_pct, 20);
    assert_eq!(snap.modes.judge_diversity, JudgeDiversity::CrossVendor);

    // Weakening: approval.default = "auto" -> human_only modal, updates after confirm + poll.
    let asked = link
        .act(&change(
            "set-auto",
            ActionParams::SettingsSet {
                key: SettingKey::ApprovalDefault,
                value: Scalar::Str("auto".into()),
            },
        ))
        .unwrap();
    assert_eq!(asked.status, ActionStatus::NeedsConfirm, "{asked:?}");
    let ch = asked.challenge.unwrap();
    assert!(ch.human_only);
    assert_eq!(
        link.snapshot().unwrap().modes.approval_default,
        ApprovalMode::ReviewImportant
    );
    let done = link
        .confirm(&ch.challenge_id, "c-auto".into(), NOW)
        .unwrap();
    assert_eq!(done.status, ActionStatus::Done, "{done:?}");
    assert_eq!(
        link.confirm(&ch.challenge_id, "c-auto-again".into(), NOW),
        Err(LinkError::NoConfirmation)
    );
    poll_until(&mut link, |l| {
        l.snapshot().unwrap().modes.approval_default == ApprovalMode::Auto
    });
    assert_eq!(
        row(&link.settings().unwrap(), SettingKey::ApprovalDefault).value,
        Scalar::Str("auto".into())
    );
    assert!(link.snapshot().unwrap().todo.decide_now.is_empty());

    // Weakening numeric: 20 -> 10 requires human_only.
    let asked = link
        .act(&change(
            "set-10",
            ActionParams::SettingsSet {
                key: SettingKey::HumanReservePct,
                value: Scalar::Int(10),
            },
        ))
        .unwrap();
    let ch = asked.challenge.unwrap();
    assert!(ch.human_only);
    let done = link.confirm(&ch.challenge_id, "c-10".into(), NOW).unwrap();
    assert_eq!(done.status, ActionStatus::Done, "{done:?}");
    poll_until(&mut link, |l| {
        l.snapshot().unwrap().modes.human_reserve_pct == 10
    });

    // Strengthening numeric: 10 -> 30 requires plain Enter (not human_only).
    let asked = link
        .act(&change(
            "set-30",
            ActionParams::SettingsSet {
                key: SettingKey::HumanReservePct,
                value: Scalar::Int(30),
            },
        ))
        .unwrap();
    let ch = asked.challenge.unwrap();
    assert!(!ch.human_only);
    let done = link.confirm(&ch.challenge_id, "c-30".into(), NOW).unwrap();
    assert_eq!(done.status, ActionStatus::Done, "{done:?}");
    poll_until(&mut link, |l| {
        l.snapshot().unwrap().modes.human_reserve_pct == 30
    });
    assert!(
        fs::read_to_string(engine.control.join("policy.toml"))
            .unwrap()
            .contains("human_reserve_pct = 30")
    );
    assert!(link.snapshot().unwrap().todo.decide_now.is_empty());
}

#[test]
fn refused_list_pin_and_conflict_flow_over_real_socket() {
    let engine = LiveEngine::start("[quota]\nhuman_reserve_pct = 20\n");
    let mut link = engine.connect();
    apply_pending(&mut link, "apply-init");

    // run.mode = unattended is refused before any modal and leaves lease + settings intact.
    let refused = link
        .act(&change(
            "set-unattended",
            ActionParams::SettingsSet {
                key: SettingKey::RunMode,
                value: Scalar::Str("unattended".into()),
            },
        ))
        .unwrap();
    assert_eq!(refused.status, ActionStatus::Rejected, "{refused:?}");
    assert_eq!(refused.error.unwrap().code, "refused");
    assert!(link.challenge().is_none());
    assert!(link.client_mut().has_lease());
    assert!(!link.settings().unwrap().rows.is_empty());

    // settings_set_list: reorder quota.save_order (Enter modal, not human_only).
    let asked = link
        .act(&change(
            "set-order",
            ActionParams::SettingsSetList {
                key: SettingKey::QuotaSaveOrder,
                values: vec!["google".into(), "anthropic".into()],
            },
        ))
        .unwrap();
    let ch = asked.challenge.unwrap();
    assert!(!ch.human_only);
    let done = link
        .confirm(&ch.challenge_id, "c-order".into(), NOW)
        .unwrap();
    assert_eq!(done.status, ActionStatus::Done, "{done:?}");
    assert_eq!(
        row(&link.settings().unwrap(), SettingKey::QuotaSaveOrder).list,
        vec!["google".to_owned(), "anthropic".to_owned()]
    );

    // settings_pin: pin verify to agy.google_plan.other.none, then clear back to auto.
    let asked = link
        .act(&change(
            "pin-verify",
            ActionParams::SettingsPin {
                role: "verify".into(),
                offering_id: Some("agy.google_plan.other.none".into()),
            },
        ))
        .unwrap();
    let ch = asked.challenge.unwrap();
    assert!(!ch.human_only);
    let done = link.confirm(&ch.challenge_id, "c-pin".into(), NOW).unwrap();
    assert_eq!(done.status, ActionStatus::Done, "{done:?}");
    assert_eq!(
        row(&link.settings().unwrap(), SettingKey::ParserPins)
            .map
            .get("verify")
            .map(String::as_str),
        Some("agy.google_plan.other.none")
    );

    let asked = link
        .act(&change(
            "unpin-verify",
            ActionParams::SettingsPin {
                role: "verify".into(),
                offering_id: None,
            },
        ))
        .unwrap();
    let ch = asked.challenge.unwrap();
    assert!(!ch.human_only);
    let done = link
        .confirm(&ch.challenge_id, "c-unpin".into(), NOW)
        .unwrap();
    assert_eq!(done.status, ActionStatus::Done, "{done:?}");
    assert!(
        !row(&link.settings().unwrap(), SettingKey::ParserPins)
            .map
            .contains_key("verify")
    );

    // Pinning verify to claude.claude_plan.critic.max drops judge_diversity to SingleModel,
    // refuses landing.default = "main" pre-modal, and unpinning restores CrossVendor.
    let asked = link
        .act(&change(
            "pin-verify-same",
            ActionParams::SettingsPin {
                role: "verify".into(),
                offering_id: Some("claude.claude_plan.critic.max".into()),
            },
        ))
        .unwrap();
    let ch = asked.challenge.unwrap();
    let done = link
        .confirm(&ch.challenge_id, "c-pin-same".into(), NOW)
        .unwrap();
    assert_eq!(done.status, ActionStatus::Done, "{done:?}");
    poll_until(&mut link, |l| {
        l.snapshot().unwrap().modes.judge_diversity == JudgeDiversity::SingleModel
    });
    let main_refused = link
        .act(&change(
            "land-main-single",
            ActionParams::SettingsSet {
                key: SettingKey::LandingDefault,
                value: Scalar::Str("main".into()),
            },
        ))
        .unwrap();
    assert_eq!(
        main_refused.status,
        ActionStatus::Rejected,
        "{main_refused:?}"
    );
    assert_eq!(main_refused.error.unwrap().code, "refused");
    assert!(link.challenge().is_none());

    let asked = link
        .act(&change(
            "unpin-verify-restore",
            ActionParams::SettingsPin {
                role: "verify".into(),
                offering_id: None,
            },
        ))
        .unwrap();
    let ch = asked.challenge.unwrap();
    let done = link
        .confirm(&ch.challenge_id, "c-unpin-restore".into(), NOW)
        .unwrap();
    assert_eq!(done.status, ActionStatus::Done, "{done:?}");
    poll_until(&mut link, |l| {
        l.snapshot().unwrap().modes.judge_diversity == JudgeDiversity::CrossVendor
    });

    // Dirty policy.toml between modal and confirm: conflict, disk preserved, plan row published.
    let asked = link
        .act(&change(
            "set-10-conflict",
            ActionParams::SettingsSet {
                key: SettingKey::HumanReservePct,
                value: Scalar::Int(10),
            },
        ))
        .unwrap();
    let ch = asked.challenge.unwrap();
    write_private(
        &engine.control.join("policy.toml"),
        "[quota]\nhuman_reserve_pct = 50\n",
    );
    let conflict = link
        .confirm(&ch.challenge_id, "c-conflict".into(), NOW)
        .unwrap();
    assert_eq!(conflict.status, ActionStatus::Rejected, "{conflict:?}");
    assert_eq!(conflict.error.unwrap().code, "conflict");
    assert!(
        fs::read_to_string(engine.control.join("policy.toml"))
            .unwrap()
            .contains("human_reserve_pct = 50")
    );
    poll_until(&mut link, |l| {
        l.snapshot()
            .unwrap()
            .todo
            .decide_now
            .iter()
            .any(|i| i.item_id == "control_apply:all")
    });
}

#[test]
fn escalation_before_confirm_returns_stale_over_real_socket() {
    let engine = LiveEngine::start("[quota]\nhuman_reserve_pct = 10\n");
    let mut link = engine.connect();
    apply_pending(&mut link, "apply-10");
    assert_eq!(link.snapshot().unwrap().modes.human_reserve_pct, 10);

    // 10 -> 20 is strengthen (plain Enter modal).
    let asked = link
        .act(&change(
            "raise-20",
            ActionParams::SettingsSet {
                key: SettingKey::HumanReservePct,
                value: Scalar::Int(20),
            },
        ))
        .unwrap();
    let ch = asked.challenge.unwrap();
    assert!(!ch.human_only);

    // Meanwhile policy.toml is raised to 30 and applied via a second connection / control_apply.
    write_private(
        &engine.control.join("policy.toml"),
        "[quota]\nhuman_reserve_pct = 30\n",
    );
    // Trigger a settings request on a fresh client to observe conflict & publish the new plan,
    // then apply it via control_apply so the applied reserve jumps to 30.
    let mut other = SocketClient::new(engine.socket.clone());
    other.hello().unwrap();
    let dirty = orch_client::EngineClient::act(
        &mut other,
        &change(
            "probe-dirty",
            ActionParams::SettingsSet {
                key: SettingKey::HumanReservePct,
                value: Scalar::Int(20),
            },
        ),
    )
    .unwrap();
    assert_eq!(dirty.status, ActionStatus::Rejected);
    poll_until(&mut link, |l| {
        l.snapshot()
            .unwrap()
            .todo
            .decide_now
            .iter()
            .any(|i| i.item_id == "control_apply:all")
    });
    let plan_hash = link
        .snapshot()
        .unwrap()
        .todo
        .decide_now
        .iter()
        .find(|i| i.item_id == "control_apply:all")
        .unwrap()
        .control_apply
        .as_ref()
        .unwrap()
        .plan_hash
        .clone();
    let apply_req = ActionRequest::new(
        "apply-30",
        ActionParams::ControlApply { plan_hash },
        Some("control_apply:all".into()),
        None,
        Expect {
            snapshot_seq: None,
            item_version: None,
            blueprint: None,
            merge_id: None,
        },
    );
    let apply_asked = orch_client::EngineClient::act(&mut other, &apply_req).unwrap();
    let apply_ch = apply_asked.challenge.unwrap().challenge_id;
    let apply_done = orch_client::EngineClient::act(
        &mut other,
        &change(
            "apply-30-c",
            ActionParams::Confirm {
                challenge_id: apply_ch,
            },
        ),
    )
    .unwrap();
    assert_eq!(apply_done.status, ActionStatus::Done);
    poll_until(&mut link, |l| {
        l.snapshot().unwrap().modes.human_reserve_pct == 30
    });

    // Confirming the old Enter challenge for 20 now weakens 30 -> 20: stale!
    let stale = link
        .confirm(&ch.challenge_id, "confirm-20".into(), NOW)
        .unwrap();
    assert_eq!(stale.status, ActionStatus::Stale, "{stale:?}");
    assert_eq!(link.snapshot().unwrap().modes.human_reserve_pct, 30);
    assert_eq!(
        row(&link.settings().unwrap(), SettingKey::HumanReservePct).value,
        Scalar::Int(30)
    );
}
