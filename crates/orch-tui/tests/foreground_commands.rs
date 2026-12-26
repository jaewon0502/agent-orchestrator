//! Typed commands on the foreground watch share its single subscription task (§26.11, §27.6).
//! Contract-only: the scenario engine behind a recording client. The client can hold one
//! call so a backlog builds up deterministically; nothing waits on wall-clock time.
use orch_client::{ClientError, EngineClient};
use orch_contract::{
    ActionKind, ActionParams, ActionRequest, ActionResponse, ActionStatus, CardState, EngineState,
    Expect, HoldBrief, HoldKind, Snapshot, TodoItem, UxEvent,
};
use orch_mock::MockEngine;
use orch_tui::link::{EngineLink, ExitChoice, ForegroundWatch, LinkAccess, LinkError};
use serde_json::{Value, json};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};

// A bound on a missing answer, not a delay: every answer here is already due.
const LIMIT: Duration = Duration::from_secs(3);
const CARD: &str = "C00011";
const ATTEMPT: &str = "A00021";

// Records action request ids and `?query` names in the order the engine received them.
struct Client {
    mock: MockEngine,
    sent: Arc<Mutex<Vec<String>>>,
    hold: Option<(usize, mpsc::Sender<()>, mpsc::Receiver<()>)>,
    polls_since_query: Option<usize>,
    /// Once set, every call fails as if the connection had dropped.
    cut: Arc<AtomicBool>,
    /// The next lookup is answered too late.
    late: Arc<AtomicBool>,
}

impl Client {
    fn connected(&self) -> Result<(), ClientError> {
        if self.cut.load(Ordering::SeqCst) {
            return Err(ClientError::Offline("connection dropped".into()));
        }
        Ok(())
    }

    fn record(&mut self, entry: String) {
        let count = {
            let mut log = self.sent.lock().unwrap();
            log.push(entry);
            log.len()
        };
        if self.hold.as_ref().is_some_and(|(at, ..)| *at == count)
            && let Some((_, entered, release)) = self.hold.take()
        {
            entered.send(()).unwrap();
            release.recv_timeout(LIMIT).unwrap();
        }
    }
}

impl EngineClient for Client {
    fn hello(&mut self) -> Result<String, ClientError> {
        self.connected()?;
        self.mock.hello()
    }
    fn snapshot(&mut self) -> Result<Snapshot, ClientError> {
        self.connected()?;
        self.mock.snapshot()
    }
    fn events(&mut self, seq: i64) -> Result<Vec<UxEvent>, ClientError> {
        self.connected()?;
        if let Some(n) = &mut self.polls_since_query {
            *n += 1;
        }
        self.mock.events(seq)
    }
    fn act(&mut self, request: &ActionRequest) -> Result<ActionResponse, ClientError> {
        self.connected()?;
        self.record(request.request_id.clone());
        self.mock.act(request)
    }
    fn query(&mut self, name: &str, args: &Value) -> Result<Value, ClientError> {
        self.connected()?;
        self.polls_since_query = Some(0);
        self.record(format!("?{name}"));
        if self.late.swap(false, Ordering::SeqCst) {
            return Err(ClientError::Offline("timed out".into()));
        }
        self.mock.query(name, args)
    }
}

struct Started {
    watch: ForegroundWatch,
    sent: Arc<Mutex<Vec<String>>>,
    cut: Arc<AtomicBool>,
    late: Arc<AtomicBool>,
    /// The scenario clock, for confirmations.
    now: f64,
    entered: mpsc::Receiver<()>,
    release: mpsc::Sender<()>,
}

impl Started {
    fn sent(&self) -> Vec<String> {
        self.sent.lock().unwrap().clone()
    }

    /// Wait until the selected engine call is in flight and blocked.
    fn held(&self) {
        self.entered.recv_timeout(LIMIT).unwrap();
    }
}

/// With `hold`, the first action or query blocks until `release`.
fn start(data: &Value, hold: bool) -> Started {
    start_blocked_at(data, hold.then_some(1))
}

fn start_blocked_at(data: &Value, hold: Option<usize>) -> Started {
    with_permissions(data, hold, |_| LinkAccess::Operate { leased: true })
}

fn with_permissions(
    data: &Value,
    hold: Option<usize>,
    access: fn(&Client) -> LinkAccess,
) -> Started {
    let (entered_tx, entered) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let sent = Arc::new(Mutex::new(Vec::new()));
    let cut = Arc::new(AtomicBool::new(false));
    let late = Arc::new(AtomicBool::new(false));
    let mut link = EngineLink::new(Client {
        mock: MockEngine::from_json(&data.to_string()).unwrap(),
        sent: Arc::clone(&sent),
        hold: hold.map(|at| (at, entered_tx, gate)),
        polls_since_query: None,
        cut: Arc::clone(&cut),
        late: Arc::clone(&late),
    })
    .with_access(access);
    link.connect().unwrap();
    let now = link.client_mut().mock.now();
    Started {
        watch: link.watch_foreground(|_| Ok(())).unwrap(),
        sent,
        cut,
        late,
        now,
        entered,
        release,
    }
}

fn answer<T>(rx: Result<mpsc::Receiver<Result<T, LinkError>>, LinkError>) -> Result<T, LinkError> {
    rx.unwrap().recv_timeout(LIMIT).unwrap()
}

fn status(
    rx: Result<mpsc::Receiver<Result<ActionResponse, LinkError>>, LinkError>,
) -> ActionStatus {
    answer(rx).unwrap().status
}

fn no_expect() -> Expect {
    Expect {
        snapshot_seq: None,
        item_version: None,
        blueprint: None,
        merge_id: None,
    }
}

fn resume(s: &Snapshot, id: &str) -> ActionRequest {
    let row = &s.todo.decide_now[0];
    ActionRequest {
        request_id: id.into(),
        action: ActionKind::Resume,
        item_id: Some(row.item_id.clone()),
        target: row.target.clone(),
        params: ActionParams::Resume {
            scope: "all".into(),
            target: None,
        },
        expect: Expect {
            snapshot_seq: Some(s.seq),
            item_version: Some(row.version),
            ..no_expect()
        },
    }
}

/// The human-only resume scenario, plus a stop, a background exit and one query.
fn base() -> Value {
    let path = orch_mock::scenario_dir().join("confirm_modal_human_only.json");
    let mut data: Value = serde_json::from_reader(std::fs::File::open(path).unwrap()).unwrap();
    let responses = data["responses"].as_array_mut().unwrap();
    responses.push(json!({"match":{"action":"stop","params":{"scope":"all"}},
        "response":{"request_id":"","status":"done"}}));
    responses.push(
        json!({"match":{"action":"exit_choice","params":{"choice":"background"}},
        "response":{"request_id":"","status":"done"}}),
    );
    data["queries"] = json!({"settings": {"shown": true}});
    data
}

#[test]
fn stop_only_and_snapshot_only_views_refuse_unavailable_commands_locally() {
    for stop_only in [false, true] {
        let h = with_permissions(
            &base(),
            None,
            if stop_only {
                |_| LinkAccess::StopOnly
            } else {
                |_| LinkAccess::ReadOnly
            },
        );
        let frame = h.watch.latest_frame().unwrap();
        assert!(!frame.writable());
        assert_eq!(frame.can_stop(), stop_only);
        assert_eq!(
            answer(h.watch.act(resume(&frame.snapshot, "resume"))),
            Err(LinkError::ReadOnly)
        );
        assert_eq!(
            answer(h.watch.query("settings", json!({}))),
            Err(LinkError::ReadOnly)
        );
        assert_eq!(
            answer(h.watch.exit_choice("exit".into(), ExitChoice::Background)),
            Err(LinkError::ReadOnly)
        );
        let stop = h.watch.stop_all("stop".into());
        if stop_only {
            assert_eq!(status(stop), ActionStatus::Done);
            assert_eq!(h.sent(), ["stop"]);
        } else {
            assert_eq!(answer(stop), Err(LinkError::ReadOnly));
            assert!(h.sent().is_empty());
        }
        assert!(h.watch.latest().is_ok());
    }
}

#[test]
fn a_permission_downgrade_during_folder_validation_prevents_the_write() {
    let path = orch_mock::scenario_dir().join("s0_plain_folder.json");
    let data: Value = serde_json::from_reader(std::fs::File::open(path).unwrap()).unwrap();
    let h = with_permissions(&data, None, |client| {
        if client.sent.lock().unwrap().is_empty() {
            LinkAccess::Operate { leased: true }
        } else {
            LinkAccess::StopOnly
        }
    });
    let request = session_request(
        &h.watch.latest().unwrap(),
        "start",
        ActionParams::Phase0Start {
            text: "search".into(),
            attachments: vec![],
            folder_choice: "git_init".into(),
            approval_mode: None,
        },
    );
    assert_eq!(answer(h.watch.act(request)), Err(LinkError::ReadOnly));
    assert_eq!(h.sent(), ["?folder"]);
    let frame = h.watch.latest_frame().unwrap();
    assert!(!frame.writable() && frame.can_stop());
}

#[test]
fn a_permission_downgrade_retires_the_dialog_even_if_access_returns() {
    fn after_read<const STOP: bool>(client: &Client) -> LinkAccess {
        if client.sent.lock().unwrap().len() != 2 {
            LinkAccess::Operate { leased: true }
        } else if STOP {
            LinkAccess::StopOnly
        } else {
            LinkAccess::ReadOnly
        }
    }
    let mut data = base();
    data["queries"]["snapshot"] = data["snapshot"].clone();
    for can_stop in [false, true] {
        let h = with_permissions(
            &data,
            None,
            if can_stop {
                after_read::<true>
            } else {
                after_read::<false>
            },
        );
        let before = h.watch.latest_frame().unwrap();
        let s = before.snapshot.clone();
        let id = answer(h.watch.act_from_frame(&before, resume(&s, "resume")))
            .unwrap()
            .challenge
            .unwrap()
            .challenge_id;
        assert!(h.watch.latest_frame().unwrap().challenge().is_some());
        answer(h.watch.query("settings", json!({}))).unwrap();
        let restricted = h.watch.latest_frame().unwrap();
        assert!(!restricted.writable());
        assert_eq!(restricted.can_stop(), can_stop);
        answer(h.watch.query("snapshot", json!({}))).unwrap();
        let restored = h.watch.latest_frame().unwrap();
        assert!(restored.writable());
        assert_eq!(restored.snapshot.seq, s.seq);
        assert!(!before.input().writable() && !restricted.input().can_stop());
        assert!(matches!(
            h.watch.act_from_frame(&before, resume(&s, "old-grant")),
            Err(LinkError::InvalidAction)
        ));
        assert_eq!(
            answer(h.watch.confirm(&id, "old-enter".into(), h.now)),
            Err(LinkError::NoConfirmation)
        );
        assert!(restricted.challenge().is_none() && restored.challenge().is_none());
        assert_eq!(h.sent(), ["resume", "?settings", "?snapshot"]);
    }
}

#[test]
fn local_refusals_retire_consent_without_waiting_for_the_next_transport_read() {
    for operation in ["query", "act", "confirm"] {
        let mut link = EngineLink::new(MockEngine::load("confirm_modal_human_only").unwrap());
        link.connect().unwrap();
        let now = link.client_mut().now();
        let req = resume(link.snapshot().unwrap(), "resume");
        let id = link.act(&req).unwrap().challenge.unwrap().challenge_id;
        let mut link = link.with_access(|_| LinkAccess::StopOnly);
        assert!(link.can_stop() && !link.writable());
        let err = match operation {
            "query" => link.query("settings", &json!({})).unwrap_err(),
            "act" => link.act(&req).unwrap_err(),
            _ => link.confirm(&id, "enter".into(), now).unwrap_err(),
        };
        assert_eq!(err, LinkError::ReadOnly);
        assert!(link.challenge().is_none());
        let mut link = link.with_access(|_| LinkAccess::Operate { leased: true });
        assert_eq!(
            link.confirm(&id, "old".into(), now),
            Err(LinkError::NoConfirmation)
        );
        assert_eq!(link.client_mut().requests(), &[req]);
    }
}

#[test]
fn a_permission_downgrade_retires_queued_writes_even_if_access_returns() {
    let mut data = base();
    data["queries"]["snapshot"] = data["snapshot"].clone();
    // Queue writes once during the downgrade and once during the subsequent recovery.
    for blocked in [1, 2] {
        let h = with_permissions(&data, Some(blocked), |client| {
            if client.sent.lock().unwrap().len() == 1 {
                LinkAccess::StopOnly
            } else {
                LinkAccess::Operate { leased: true }
            }
        });
        let s = h.watch.latest().unwrap();
        let downgrade = h.watch.query("settings", json!({}));
        let restore = h.watch.query("snapshot", json!({}));
        h.held();
        let queued = h.watch.act(resume(&s, "queued"));
        let exit = h.watch.exit_choice("exit".into(), ExitChoice::Background);
        h.release.send(()).unwrap();
        answer(downgrade).unwrap();
        answer(restore).unwrap();
        assert_eq!(answer(queued), Err(LinkError::ReadOnly));
        assert_eq!(answer(exit), Err(LinkError::ReadOnly));
        assert_eq!(h.watch.latest().unwrap().seq, s.seq);
        assert_eq!(
            status(h.watch.act(resume(&s, "fresh"))),
            ActionStatus::NeedsConfirm
        );
        assert_eq!(h.sent(), ["?settings", "?snapshot", "fresh"]);
    }
}

#[test]
fn a_downgrade_retires_the_backlog_even_if_the_next_poll_restores_access() {
    fn restrict<const POLLS: usize>(client: &Client) -> LinkAccess {
        if client.polls_since_query == Some(POLLS) {
            LinkAccess::StopOnly
        } else {
            LinkAccess::Operate { leased: true }
        }
    }

    // Poll 1 follows the query. At poll 2 both preflight and act can see the restriction.
    for access in [restrict::<0>, restrict::<2>] {
        let mut data = base();
        data["queries"]["snapshot"] = data["snapshot"].clone();
        let h = with_permissions(&data, Some(1), access);
        let s = h.watch.latest().unwrap();
        let read = h.watch.query("settings", json!({}));
        h.held();
        let act = h.watch.act(resume(&s, "queued"));
        let exit = h.watch.exit_choice("exit".into(), ExitChoice::Background);
        h.release.send(()).unwrap();
        answer(read).unwrap();
        assert_eq!(answer(act), Err(LinkError::ReadOnly));
        assert_eq!(answer(exit), Err(LinkError::ReadOnly));
        assert_eq!(h.sent(), ["?settings"]);
        answer(h.watch.query("snapshot", json!({}))).unwrap();
        assert!(h.watch.latest_frame().unwrap().writable());
    }
}

#[test]
fn a_transient_read_only_turn_keeps_stops_already_accepted() {
    for global in [true, false] {
        let mut data = stopped_home();
        data["queries"] = json!({"settings":{}});
        let h = with_permissions(&data, Some(1), |client| {
            if client.polls_since_query == Some(0) {
                LinkAccess::ReadOnly
            } else {
                LinkAccess::Operate { leased: true }
            }
        });
        let read = h.watch.query("settings", json!({}));
        h.held();
        let stop = if global {
            h.watch.stop_all("stop".into())
        } else {
            h.watch.act(card_stop(&h.watch.latest().unwrap(), "stop"))
        };
        h.release.send(()).unwrap();
        answer(read).unwrap();
        answer(stop).unwrap();
        assert_eq!(h.sent(), ["?settings", "stop"]);
    }
}

/// Nothing that waits behind a late lookup is dropped with it.
#[test]
fn a_stop_or_a_write_behind_a_late_lookup_still_goes_out() {
    for stops in [true, false] {
        let mut data = if stops { stopped_home() } else { base() };
        data["queries"] = json!({"settings": {}});
        let h = start(&data, true);
        let s = h.watch.latest().unwrap();
        h.late.store(true, Ordering::SeqCst);
        let read = h.watch.query("settings", json!({}));
        h.held();
        let next = if stops {
            h.watch.stop_all("next".into())
        } else {
            h.watch.act(resume(&s, "next"))
        };
        h.release.send(()).unwrap();
        assert_eq!(answer(read), Err(LinkError::Late));
        answer(next).unwrap();
        assert_eq!(h.sent(), ["?settings", "next"]);
        assert!(h.watch.latest().is_ok());
    }
}

#[test]
fn a_stop_requested_on_a_read_only_frame_does_not_run_after_recovery() {
    let mut data = base();
    data["queries"]["snapshot"] = data["snapshot"].clone();
    let h = with_permissions(&data, Some(2), |client| {
        if client.sent.lock().unwrap().len() == 1 {
            LinkAccess::ReadOnly
        } else {
            LinkAccess::Operate { leased: true }
        }
    });
    answer(h.watch.query("settings", json!({}))).unwrap();
    assert!(!h.watch.latest_frame().unwrap().can_stop());
    let restore = h.watch.query("snapshot", json!({}));
    h.held();
    let stop = h.watch.stop_all("stop".into());
    h.release.send(()).unwrap();
    answer(restore).unwrap();
    assert!(h.watch.latest_frame().unwrap().can_stop());
    assert_eq!(answer(stop), Err(LinkError::ReadOnly));
    assert_eq!(h.sent(), ["?settings", "?snapshot"]);
}

#[test]
fn a_preflight_downgrade_retires_the_exit_even_if_the_scoped_stop_restores_access() {
    let mut data = stopped_home();
    data["queries"] = json!({"settings":{}});
    let h = with_permissions(&data, Some(1), |client| {
        // Only the preflight sees StopOnly. The permitted stop restores access
        // before the command completes, so a later check cannot catch this loss.
        if client.polls_since_query == Some(2) && client.sent.lock().unwrap().len() == 1 {
            LinkAccess::StopOnly
        } else {
            LinkAccess::Operate { leased: true }
        }
    });
    let read = h.watch.query("settings", json!({}));
    h.held();
    let stop = h.watch.act(card_stop(&h.watch.latest().unwrap(), "scoped"));
    let exit = h.watch.exit_choice("exit".into(), ExitChoice::Background);
    h.release.send(()).unwrap();
    answer(read).unwrap();
    answer(stop).unwrap();
    assert_eq!(answer(exit), Err(LinkError::ReadOnly));
    assert_eq!(h.sent(), ["?settings", "scoped"]);
    assert!(h.watch.latest_frame().unwrap().writable());
}

#[test]
fn a_permission_downgrade_preserves_a_queued_stop_only_if_still_authorized() {
    for can_stop in [true, false] {
        let h = with_permissions(
            &base(),
            Some(1),
            if can_stop {
                |client| {
                    if client.sent.lock().unwrap().is_empty() {
                        LinkAccess::Operate { leased: true }
                    } else {
                        LinkAccess::StopOnly
                    }
                }
            } else {
                |client| {
                    if client.sent.lock().unwrap().is_empty() {
                        LinkAccess::Operate { leased: true }
                    } else {
                        LinkAccess::ReadOnly
                    }
                }
            },
        );
        let downgrade = h.watch.query("settings", json!({}));
        h.held();
        let stop = h.watch.stop_all("stop".into());
        h.release.send(()).unwrap();
        answer(downgrade).unwrap();
        if can_stop {
            assert_eq!(status(stop), ActionStatus::Done);
            assert_eq!(h.sent(), ["?settings", "stop"]);
        } else {
            assert_eq!(answer(stop), Err(LinkError::ReadOnly));
            assert_eq!(h.sent(), ["?settings"]);
        }
    }
}

#[test]
fn a_permission_downgrade_during_an_action_does_not_offer_its_challenge() {
    let h = with_permissions(&base(), None, |client| {
        if client.mock.requests().is_empty() {
            LinkAccess::Operate { leased: true }
        } else {
            LinkAccess::StopOnly
        }
    });
    let s = h.watch.latest().unwrap();
    assert_eq!(
        answer(h.watch.act(resume(&s, "resume"))),
        Err(LinkError::ReadOnly)
    );
    let restricted = h.watch.latest_frame().unwrap();
    assert!(restricted.challenge().is_none() && restricted.can_stop());
    assert_eq!(status(h.watch.stop_all("stop".into())), ActionStatus::Done);
    assert_eq!(h.sent(), ["resume", "stop"]);
}

#[test]
fn a_stale_action_can_return_to_a_restricted_subscription() {
    let mut data = base();
    data["responses"][0]["response"] = json!({"request_id":"","status":"stale"});
    let h = with_permissions(&data, None, |client| {
        if client.mock.requests().is_empty() {
            LinkAccess::Operate { leased: true }
        } else {
            LinkAccess::StopOnly
        }
    });
    let before = h.watch.latest_frame().unwrap();
    assert!(before.writable());
    assert_eq!(
        status(h.watch.act(resume(&before.snapshot, "first"))),
        ActionStatus::Stale
    );
    let after = h.watch.latest_frame().unwrap();
    assert!(!after.writable());
    assert!(after.can_stop());
    assert_eq!(
        answer(h.watch.act(resume(&after.snapshot, "again"))),
        Err(LinkError::ReadOnly)
    );
    assert_eq!(status(h.watch.stop_all("stop".into())), ActionStatus::Done);
    assert_eq!(h.sent(), ["first", "stop"]);
}

#[test]
fn act_and_confirm_share_the_subscription_and_a_challenge_is_used_once() {
    let h = start(&base(), false);
    let before = h.watch.latest_frame().unwrap();
    assert!(before.writable());
    let s = &before.snapshot;
    let reply = answer(h.watch.act(resume(s, "req-1"))).unwrap();
    assert_eq!(reply.status, ActionStatus::NeedsConfirm);
    let dialog = h.watch.latest_frame().unwrap();
    assert_eq!(before.snapshot.seq, dialog.snapshot.seq);
    assert!(before.challenge().is_none());
    assert_eq!(dialog.challenge(), reply.challenge.as_ref());
    let id = reply.challenge.unwrap().challenge_id;
    // An open challenge blocks other actions; only the displayed id can be confirmed.
    assert_eq!(
        answer(h.watch.act(resume(s, "req-2"))),
        Err(LinkError::InvalidAction)
    );
    assert_eq!(
        answer(h.watch.confirm("previous-dialog", "c0".into(), h.now)),
        Err(LinkError::NoConfirmation)
    );
    assert_eq!(
        status(h.watch.confirm(&id, "c1".into(), h.now)),
        ActionStatus::Done
    );
    // The confirmation's events are on screen by the time its answer arrives.
    let after = h.watch.latest().unwrap();
    assert_eq!(after.engine.state, EngineState::Running);
    assert!(after.todo.decide_now.is_empty());
    assert!(h.watch.latest_frame().unwrap().challenge().is_none());
    assert_eq!(dialog.challenge().unwrap().challenge_id, id);
    assert_eq!(
        answer(h.watch.confirm(&id, "c2".into(), h.now)),
        Err(LinkError::NoConfirmation)
    );
    assert_eq!(status(h.watch.stop_all("stop".into())), ActionStatus::Done);
    assert!(h.watch.latest().is_ok());
    assert_eq!(h.sent(), ["req-1", "c1", "stop"]);
}

#[test]
fn enter_cannot_approve_a_reply_that_has_not_reached_the_screen() {
    let h = start(&base(), true);
    let s = h.watch.latest().unwrap();
    let opening = h.watch.act(resume(&s, "resume"));
    h.held();
    let early = h.watch.confirm("ch-1", "early".into(), h.now);
    h.release.send(()).unwrap();
    let challenge = answer(opening).unwrap().challenge.unwrap();
    assert_eq!(answer(early), Err(LinkError::NoConfirmation));
    assert_eq!(
        h.watch.latest_frame().unwrap().challenge(),
        Some(&challenge)
    );
    assert_eq!(
        status(
            h.watch
                .confirm(&challenge.challenge_id, "enter".into(), h.now)
        ),
        ActionStatus::Done
    );
    assert_eq!(h.sent(), ["resume", "enter"]);
}

#[test]
fn escape_withdraws_a_confirmation_waiting_behind_a_slow_query() {
    let h = start_blocked_at(&base(), Some(2));
    let s = h.watch.latest().unwrap();
    let challenge = answer(h.watch.act(resume(&s, "resume")))
        .unwrap()
        .challenge
        .unwrap();
    let reading = h.watch.query("settings", json!({}));
    h.held();
    let enter = h
        .watch
        .confirm(&challenge.challenge_id, "enter".into(), h.now);
    h.watch.cancel().unwrap();
    // The withdrawal does not need to wait for the query to finish.
    assert_eq!(answer(enter), Err(LinkError::NoConfirmation));
    h.release.send(()).unwrap();
    answer(reading).unwrap();
    answer(h.watch.query("settings", json!({}))).unwrap();
    let after = h.watch.latest_frame().unwrap();
    assert_eq!(after.snapshot.seq, s.seq);
    assert!(after.challenge().is_none());
    assert_eq!(h.sent(), ["resume", "?settings", "?settings"]);
}

#[test]
fn a_fresh_handshake_retires_queued_writes_even_when_the_cursor_is_reused() {
    let mut data = base();
    data["responses"].as_array_mut().unwrap().insert(
        0,
        json!({
            "match":{"action":"resume"}, "response":{"request_id":"","status":"stale"}
        }),
    );
    let h = start(&data, true);
    let frame = h.watch.latest_frame().unwrap();
    let s = frame.snapshot.clone();
    let stale = h.watch.act(resume(&s, "first"));
    h.held();
    let queued = h.watch.act(resume(&s, "queued"));
    let exit = h
        .watch
        .exit_choice("old-exit".into(), ExitChoice::Background);
    h.release.send(()).unwrap();
    assert_eq!(status(stale), ActionStatus::Stale);
    assert_eq!(h.watch.latest().unwrap().seq, s.seq);
    assert!(!frame.writable());
    assert!(matches!(
        h.watch.act_from_frame(&frame, resume(&s, "old-screen")),
        Err(LinkError::InvalidAction)
    ));
    assert_eq!(answer(queued), Err(LinkError::InvalidAction));
    assert_eq!(answer(exit), Err(LinkError::InvalidAction));
    assert_eq!(
        status(h.watch.act(resume(&s, "fresh"))),
        ActionStatus::NeedsConfirm
    );
    assert_eq!(h.sent(), ["first", "fresh"]);
}

#[test]
fn exit_stop_all_uses_the_current_stream_after_a_stale_response() {
    let mut data = base();
    let responses = data["responses"].as_array_mut().unwrap();
    responses.insert(
        0,
        json!({
            "match":{"action":"resume"}, "response":{"request_id":"","status":"stale"}
        }),
    );
    responses.push(json!({
        "match":{"action":"exit_choice","params":{"choice":"stop_all"}},
        "response":{"request_id":"","status":"done"}
    }));
    let h = start(&data, true);
    let s = h.watch.latest().unwrap();
    let stale = h.watch.act(resume(&s, "first"));
    h.held();
    let exit = h.watch.exit_choice("stop-exit".into(), ExitChoice::StopAll);
    h.release.send(()).unwrap();
    assert_eq!(status(stale), ActionStatus::Stale);
    assert_eq!(status(exit), ActionStatus::Done);
    assert_eq!(h.sent(), ["first", "stop-exit"]);
    assert!(matches!(h.watch.latest(), Err(LinkError::Offline)));
}

#[test]
fn a_replaced_stop_or_row_retires_the_challenge_before_its_reply_is_delivered() {
    let health = |key: &str, value: Value| {
        let mut engine = base()["snapshot"]["engine"].clone();
        engine[key] = value;
        json!({"kind":"engine_health","engine":engine})
    };
    let mut changed = base()["snapshot"]["engine"]["stops"].clone();
    changed[0]["since"] = json!(1765400000.0);
    for change in [
        health("stops", changed),
        health("state", json!("stopped")),
        health("lease", json!("lost")),
        health("paused_reason", json!("lease_lost")),
        json!({"kind":"todo_removed","item_id":"resume_all:all"}),
    ] {
        let mut data = base();
        data["responses"][0]["events"] = json!([change]);
        let h = start(&data, false);
        let s = h.watch.latest().unwrap();
        let reply = answer(h.watch.act(resume(&s, "resume"))).unwrap();
        let challenge = reply.challenge.unwrap();
        let frame = h.watch.latest_frame().unwrap();
        assert_eq!(frame.snapshot.seq, s.seq + 1);
        assert!(frame.challenge().is_none());
        assert_eq!(
            answer(
                h.watch
                    .confirm(&challenge.challenge_id, "enter".into(), h.now)
            ),
            Err(LinkError::NoConfirmation)
        );
        assert_eq!(h.sent(), ["resume"]);
    }
}

#[test]
fn cancelled_or_expired_challenges_are_never_sent_and_the_next_action_is() {
    for reason in ["cancel", "expired"] {
        let h = start(&base(), false);
        let s = h.watch.latest().unwrap();
        let reply = answer(h.watch.act(resume(&s, "req-1"))).unwrap();
        let challenge = reply.challenge.unwrap();
        if reason == "cancel" {
            h.watch.cancel().unwrap();
        } else {
            let late =
                h.watch
                    .confirm(&challenge.challenge_id, "late".into(), challenge.expires_at);
            assert_eq!(answer(late), Err(LinkError::Expired));
        }
        assert_eq!(
            answer(h.watch.confirm(&challenge.challenge_id, "c1".into(), h.now)),
            Err(LinkError::NoConfirmation)
        );
        // The scenario has one resume answer, so the engine refuses the second resume.
        assert_eq!(
            status(h.watch.act(resume(&s, "again"))),
            ActionStatus::Rejected
        );
        assert_eq!(h.sent(), ["req-1", "again"], "{reason}");
    }
}

#[test]
fn a_stale_answer_arrives_after_the_refreshed_frame() {
    let mut data = base();
    let stale = json!({"match":{"action":"resume"}, "response":{"request_id":"","status":"stale"},
        "events":[{"kind":"heartbeat"}]});
    data["responses"].as_array_mut().unwrap().insert(0, stale);
    let h = start(&data, false);
    let before = h.watch.latest().unwrap();
    assert_eq!(
        status(h.watch.act(resume(&before, "req-1"))),
        ActionStatus::Stale
    );
    let after = h.watch.latest().unwrap();
    assert_eq!(after.seq, before.seq + 1);
    // The next action is checked against the refreshed snapshot.
    assert_eq!(
        answer(h.watch.act(resume(&before, "old-seq"))),
        Err(LinkError::InvalidAction)
    );
    assert_eq!(
        status(h.watch.act(resume(&after, "req-2"))),
        ActionStatus::NeedsConfirm
    );
    assert_eq!(h.sent(), ["req-1", "req-2"]);
}

#[test]
fn a_failed_call_takes_the_watch_offline_before_its_answer() {
    let mut data = base();
    // A challenge for another operation is a protocol violation.
    data["responses"][0]["response"]["challenge"]["op"] = json!("stop");
    let h = start(&data, true);
    let s = h.watch.latest().unwrap();
    let failing = h.watch.act(resume(&s, "req-1"));
    h.held();
    // Accepted while the failing call is in flight: answered, not dropped.
    let read = h.watch.query("settings", json!({}));
    h.release.send(()).unwrap();
    assert_eq!(answer(failing), Err(LinkError::Protocol));
    assert_eq!(answer(read), Err(LinkError::Offline));
    assert_eq!(h.watch.latest().unwrap_err(), LinkError::Protocol);
    assert_eq!(
        h.watch.stop_all("late".into()).unwrap_err(),
        LinkError::Offline
    );
    assert_eq!(h.sent(), ["req-1"]);
}

#[test]
fn a_dropped_connection_retires_the_dialog_and_never_sends_queued_writes() {
    // Hold the second engine call: the read issued after the dialog opens.
    let h = start_blocked_at(&base(), Some(2));
    let s = h.watch.latest().unwrap();
    let challenge = answer(h.watch.act(resume(&s, "resume")))
        .unwrap()
        .challenge
        .unwrap();
    let read = h.watch.query("settings", json!({}));
    h.held();
    let enter = h
        .watch
        .confirm(&challenge.challenge_id, "enter".into(), h.now);
    let again = h.watch.act(resume(&s, "again"));
    h.cut.store(true, Ordering::SeqCst);
    h.release.send(()).unwrap();
    // The read was already at the engine. The next poll finds the connection gone.
    assert!(answer(read).is_ok());
    assert_eq!(answer(enter), Err(LinkError::Offline));
    assert_eq!(answer(again), Err(LinkError::Offline));
    assert_eq!(h.watch.latest().unwrap_err(), LinkError::Offline);
    assert_eq!(
        h.watch
            .confirm(&challenge.challenge_id, "late".into(), h.now)
            .unwrap_err(),
        LinkError::Offline
    );
    assert_eq!(h.sent(), ["resume", "?settings"]);
}

#[test]
fn queries_keep_the_contract_list_and_an_unknown_one_leaves_the_watch_open() {
    let h = start(&base(), false);
    assert_eq!(
        answer(h.watch.query("anything", json!({}))),
        Err(LinkError::UnknownQuery)
    );
    assert_eq!(
        answer(h.watch.query("briefings", json!({}))),
        Err(LinkError::UnknownQuery)
    );
    assert!(h.watch.latest().is_ok());
    assert_eq!(
        answer(h.watch.query("settings", json!({}))),
        Ok(json!({"shown": true}))
    );
    assert_eq!(h.sent(), ["?briefings", "?settings"]);
}

fn launched_arena() -> Snapshot {
    let mut mock = MockEngine::load("s3_arena").unwrap();
    mock.play_to_end().unwrap();
    mock.act(&ActionRequest {
        request_id: "launch".into(),
        action: ActionKind::LaunchNow,
        item_id: None,
        target: None,
        params: ActionParams::LaunchNow {},
        expect: no_expect(),
    })
    .unwrap();
    mock.state().clone()
}

#[test]
fn peek_opens_only_a_current_attempt() {
    let batch = json!({"attempt_id":ATTEMPT,"card_id":CARD,"model":null,"entries":[],
        "next_index":0,"raw_pages":1});
    let data = json!({"about":"Peek through the watch", "snapshot":launched_arena(),
        "queries":{"peek":batch}});
    let h = start(&data, false);
    let now = Instant::now();
    assert!(matches!(
        answer(h.watch.peek(CARD, "A00099", now)),
        Err(LinkError::InvalidAction)
    ));
    let peek = answer(h.watch.peek(CARD, ATTEMPT, now)).unwrap();
    assert_eq!(peek.view().attempt_id, ATTEMPT);
    assert_eq!(peek.view().raw_pages, 1);
    assert_eq!(h.sent(), ["?peek"]);
}

// A held card whose unhold row offers the diagnosis query, as in tests/diagnosis.rs.
fn held_card() -> Value {
    let mut snapshot = launched_arena();
    let now = snapshot.at;
    let card = &mut snapshot.cards[0];
    assert_eq!(card.card_id, CARD);
    card.state = CardState::Held;
    card.hold = Some(HoldBrief {
        hold_kind: HoldKind::Strikes,
        strikes: 3,
        since: now,
    });
    card.attempt_id = None;
    card.attempt_mode = None;
    card.arena_peer = None;
    let title = json!({"key":"todo.unhold.title"});
    let report = json!({
        "card_id":CARD,"lineage_id":card.lineage_id,"lineage_name":card.lineage_name,
        "hold_kind":"strikes","strikes":3,"summary":[title,title,title],
        "judge_notes":[],"attempts":[],"log_tail":[],
        "diff":{"base_short":"aaa","head_short":"bbb","files":[],"truncated":false},
        "routes":[],"actions":[],"blocked_dependents":0,"recommended_route":null,
        "recommended_reason":null,"premise_report":null,"same_gate":null
    });
    snapshot.todo.decide_now = vec![
        serde_json::from_value(json!({
            "item_id":"unhold:C00011","version":4,"kind":"unhold","urgency":"decide_now",
            "level":"warn","target":{"kind":"C","id":CARD},"created_at":now,"title":title,
            "detail":null,"actions":[{"query":"diagnosis","key":"enter","label":title,
                "human_only":false,"needs_confirm":false,"destructive":false}]
        }))
        .unwrap(),
    ];
    json!({"about":"Diagnosis through the watch", "snapshot":snapshot,
        "queries":{"diagnosis":report}})
}

#[test]
fn diagnosis_opens_only_the_displayed_row() {
    let h = start(&held_card(), false);
    let item: TodoItem = h.watch.latest().unwrap().todo.decide_now[0].clone();
    let mut old = item.clone();
    old.version -= 1;
    assert!(matches!(
        answer(h.watch.diagnosis(&old)),
        Err(LinkError::InvalidAction)
    ));
    let diagnosis = answer(h.watch.diagnosis(&item)).unwrap();
    assert_eq!(diagnosis.report().card_id, CARD);
    assert_eq!(diagnosis.report().strikes, 3);
    assert_eq!(h.sent(), ["?diagnosis"]);
}

#[test]
fn exit_stop_all_overtakes_a_queued_resume_and_retires_an_open_challenge() {
    for open in [false, true] {
        let mut data = base();
        data["responses"].as_array_mut().unwrap().push(json!({
            "match":{"action":"exit_choice","params":{"choice":"stop_all"}},
            "response":{"request_id":"","status":"done"}
        }));
        let h = start_blocked_at(&data, Some(if open { 2 } else { 1 }));
        let s = h.watch.latest().unwrap();
        if open {
            assert_eq!(
                status(h.watch.act(resume(&s, "open"))),
                ActionStatus::NeedsConfirm
            );
        }
        let read = h.watch.query("settings", json!({}));
        h.held();
        let queued = h.watch.act(resume(&s, "queued"));
        let exit = h.watch.exit_choice("stop-exit".into(), ExitChoice::StopAll);
        h.release.send(()).unwrap();
        answer(read).unwrap();
        assert_eq!(answer(queued), Err(LinkError::InvalidAction));
        assert_eq!(status(exit), ActionStatus::Done);
        assert_eq!(&h.sent()[usize::from(open)..], ["?settings", "stop-exit"]);
        assert!(matches!(h.watch.latest(), Err(LinkError::Offline)));
    }
}

#[test]
fn an_emergency_stop_overtakes_queued_writes_and_later_commands_still_run() {
    let h = start(&base(), true);
    let s = h.watch.latest().unwrap();
    let in_flight = h.watch.query("settings", json!({}));
    h.held();
    let act = h.watch.act(resume(&s, "queued-act"));
    let confirm = h.watch.confirm("ch-1", "queued-confirm".into(), h.now);
    let reads: Vec<_> = (0..16)
        .map(|_| h.watch.query("settings", json!({})))
        .collect();
    let exit = h
        .watch
        .exit_choice("queued-exit".into(), ExitChoice::Background);
    let stop = h.watch.stop_all("stop".into());
    h.release.send(()).unwrap();
    assert!(answer(in_flight).is_ok());
    assert_eq!(status(stop), ActionStatus::Done);
    // Writes queued before the stop are withdrawn unsent; reads still run after it.
    assert_eq!(answer(act), Err(LinkError::InvalidAction));
    assert_eq!(answer(exit), Err(LinkError::InvalidAction));
    assert_eq!(answer(confirm), Err(LinkError::NoConfirmation));
    for read in reads {
        assert!(answer(read).is_ok());
    }
    let sent = h.sent();
    assert_eq!(sent[..2], ["?settings", "stop"]);
    assert_eq!(sent[2..], vec!["?settings".to_owned(); 16]);
    // The watch stays open for what the person does next.
    assert_eq!(
        status(h.watch.act(resume(&s, "after"))),
        ActionStatus::NeedsConfirm
    );
    assert!(h.watch.latest().is_ok());
}

#[test]
fn a_completed_exit_refuses_the_requests_queued_behind_it() {
    let h = start(&base(), true);
    let s = h.watch.latest().unwrap();
    let in_flight = h.watch.query("settings", json!({}));
    h.held();
    let exit = h.watch.exit_choice("exit".into(), ExitChoice::Background);
    let act = h.watch.act(resume(&s, "behind"));
    let read = h.watch.query("settings", json!({}));
    h.release.send(()).unwrap();
    assert!(answer(in_flight).is_ok());
    assert_eq!(status(exit), ActionStatus::Done);
    assert_eq!(h.watch.latest().unwrap_err(), LinkError::Offline);
    assert_eq!(answer(act), Err(LinkError::Offline));
    assert_eq!(answer(read), Err(LinkError::Offline));
    assert_eq!(
        h.watch.stop_all("late".into()).unwrap_err(),
        LinkError::Offline
    );
    assert_eq!(h.sent(), ["?settings", "exit"]);
}

#[test]
fn requests_accepted_while_the_exit_is_in_flight_get_offline() {
    let h = start(&base(), true);
    let exit = h.watch.exit_choice("exit".into(), ExitChoice::Background);
    // The exit itself is the call held at the engine.
    h.held();
    assert_eq!(h.sent(), ["exit"]);
    let read = h.watch.query("settings", json!({}));
    let stop = h.watch.stop_all("stop".into());
    h.release.send(()).unwrap();
    assert_eq!(status(exit), ActionStatus::Done);
    // Explicit answers, not a disconnected channel (`answer` unwraps the receive).
    assert_eq!(answer(read), Err(LinkError::Offline));
    assert_eq!(answer(stop), Err(LinkError::Offline));
    assert_eq!(h.watch.latest().unwrap_err(), LinkError::Offline);
    assert_eq!(h.sent(), ["exit"]);
}

fn session_request(s: &Snapshot, id: &str, params: ActionParams) -> ActionRequest {
    ActionRequest {
        request_id: id.into(),
        action: params.action(),
        item_id: None,
        target: None,
        params,
        expect: Expect {
            snapshot_seq: Some(s.seq),
            ..no_expect()
        },
    }
}

fn stopped_home() -> Value {
    let path = orch_mock::scenario_dir().join("home_stopped.json");
    serde_json::from_reader(std::fs::File::open(path).unwrap()).unwrap()
}

fn card_stop(s: &Snapshot, id: &str) -> ActionRequest {
    session_request(
        s,
        id,
        ActionParams::Stop {
            scope: "card".into(),
            target: Some("C00024".into()),
        },
    )
}

#[test]
fn the_generic_entry_refuses_exits_and_full_stops_but_not_scoped_stops() {
    let data = stopped_home();
    let h = start(&data, false);
    let s = h.watch.latest().unwrap();
    let exit = ActionParams::ExitChoice {
        choice: "background".into(),
    };
    let all = ActionParams::Stop {
        scope: "all".into(),
        target: None,
    };
    let mut kind_only = resume(&s, "kind-only");
    kind_only.action = ActionKind::ExitChoice;
    for request in [
        session_request(&s, "exit", exit),
        session_request(&s, "all", all),
        kind_only,
    ] {
        // Refused before it is queued: there is no receiver to wait on.
        assert_eq!(h.watch.act(request).unwrap_err(), LinkError::InvalidAction);
    }
    // A scoped stop keeps `EngineLink::act`'s own validation and answer.
    let scoped = card_stop(&s, "scoped");
    let mut direct = EngineLink::new(MockEngine::from_json(&data.to_string()).unwrap());
    direct.connect().unwrap();
    let expected = direct.act(&scoped).map(|r| r.status);
    // It passes validation and reaches the engine, which has no answer for it.
    assert_eq!(expected, Ok(ActionStatus::Rejected));
    assert_eq!(answer(h.watch.act(scoped)).map(|r| r.status), expected);
    assert_eq!(h.sent(), ["scoped"]);
    assert!(h.watch.latest().is_ok());
}
