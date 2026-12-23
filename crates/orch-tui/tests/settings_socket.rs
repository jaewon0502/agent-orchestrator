//! Exercise the screen and its Unix transport together, with the official Mock as the peer.
#![cfg(unix)]

use crossterm::event::{Event, KeyCode};
use orch_client::{EngineClient, SocketAccess, SocketClient};
use orch_contract::{
    ActionParams, ActionRequest, ActionStatus, ApprovalMode, CONTRACT_VERSION, Expect, Scalar,
    SettingKey,
};
use orch_mock::{MockEngine, Scenario, scenario_dir};
use orch_tui::{
    interaction::{Context, Intent, Interaction},
    link::{EngineLink, ForegroundFrame, ForegroundWatch, LinkAccess, LinkError, Sync},
};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, ErrorKind, Write},
    os::unix::net::{UnixListener, UnixStream},
    sync::mpsc::{self, RecvTimeoutError},
    thread,
    time::Duration,
};

type Screen = EngineLink<SocketClient>;

struct Peer(BufReader<UnixStream>);

impl Peer {
    fn read(&mut self) -> Value {
        let mut line = String::new();
        self.0.read_line(&mut line).unwrap();
        let request: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(request["v"], 1);
        request
    }

    fn answer(&mut self, request: &Value, result: Value) {
        let reply = json!({"v":1, "id":request["id"], "ok":true, "result":result});
        self.send(&reply);
    }

    fn send(&mut self, value: &Value) {
        self.0
            .get_mut()
            .write_all(format!("{value}\n").as_bytes())
            .unwrap();
    }
}

// Keep the subscription open across independent RPCs. Send any events before acknowledging
// the RPC so the next poll needs no sleep or assumption about thread scheduling.
fn serve(
    listener: UnixListener,
    mut mock: MockEngine,
    level: &str,
    done: mpsc::Receiver<()>,
) -> Vec<String> {
    let version = mock.hello().unwrap();
    let mut subscription = None;
    let mut calls = Vec::new();
    listener.set_nonblocking(true).unwrap();
    loop {
        let stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                // The sender also drops if the client panics before sending an expected RPC.
                if done.recv_timeout(Duration::from_millis(1)) == Err(RecvTimeoutError::Timeout) {
                    continue;
                }
                return calls;
            }
            Err(e) => panic!("accept: {e}"),
        };
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut peer = Peer(BufReader::new(stream));
        let hello = peer.read();
        assert_eq!(hello["op"], "ux_hello");
        assert_eq!(hello["args"]["contract_version"], CONTRACT_VERSION);
        peer.answer(
            &hello,
            json!({"protocol":1, "contract_version":version,
            "contract_match":version == CONTRACT_VERSION, "level":level, "reason":"test"}),
        );
        let request = peer.read();
        let args = &request["args"];
        match request["op"].as_str().unwrap() {
            "ux_query" if args["name"] == "snapshot" => {
                assert!(subscription.is_none());
                let state = mock.snapshot().unwrap();
                peer.answer(&request, json!(state));
                if level == "readonly" {
                    continue;
                }
                let sub = peer.read();
                assert_eq!(sub["op"], "ux_subscribe");
                let lease = level == "operate";
                assert_eq!(sub["args"], json!({"since_seq":state.seq, "lease":lease}));
                peer.answer(&sub, json!({"subscribed":true,"lease":lease}));
                subscription = Some(peer);
            }
            "ux_query" if args["name"] == "folder" => {
                assert_eq!(level, "operate");
                let path = args["path"].as_str().unwrap();
                assert!(std::path::Path::new(path).is_absolute());
                calls.push("folder".to_owned());
                peer.answer(
                    &request,
                    mock.query("folder", &json!({"path":path})).unwrap(),
                );
            }
            "ux_query" => {
                assert_eq!(args, &json!({"name":"settings"}));
                calls.push("settings".to_owned());
                peer.answer(&request, mock.query("settings", &json!({})).unwrap());
            }
            "ux_act" => {
                let action: ActionRequest = serde_json::from_value(args.clone()).unwrap();
                calls.push(action.action.as_str().to_owned());
                let before = mock.state().seq;
                // A nonmatching action also gets a default refusal. Only accept scripted replies.
                let remaining = mock.unused_responses().len();
                let response = mock.act(&action).unwrap();
                assert_eq!(mock.unused_responses().len() + 1, remaining, "{action:?}");
                for event in mock.events(before).unwrap() {
                    let frame = json!({"v":1, "stream":"ux", "event":event});
                    subscription.as_mut().unwrap().send(&frame);
                }
                peer.answer(&request, json!(response));
            }
            op => panic!("unexpected operation {op}"),
        }
    }
}

fn with_peer(mock: MockEngine, level: &str, check: impl FnOnce(&std::path::Path)) -> Vec<String> {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let path = dir.path().join("human");
    let listener = UnixListener::bind(&path).unwrap();
    thread::scope(|scope| {
        let (done, end) = mpsc::channel();
        let server = scope.spawn(move || serve(listener, mock, level, end));
        check(&path);
        drop(done);
        server.join().unwrap()
    })
}

fn exercise(mock: MockEngine, check: impl FnOnce(&mut Screen)) -> Vec<String> {
    with_peer(mock, "operate", |path| {
        let client = SocketClient::foreground(path);
        let mut link = EngineLink::new(client).with_access(|client| match client.access() {
            Some(SocketAccess::Operate) => LinkAccess::Operate {
                leased: client.has_lease(),
            },
            Some(SocketAccess::StopOnly) => LinkAccess::StopOnly,
            _ => LinkAccess::ReadOnly,
        });
        assert_eq!(link.connect(), Ok(Sync::Snapshot));
        assert!(link.client_mut().has_lease());
        check(&mut link);
    })
}

fn change(params: ActionParams) -> ActionRequest {
    ActionRequest::new(
        "change",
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

#[test]
fn only_the_event_after_a_single_human_confirmation_changes_the_display() {
    let calls = exercise(
        MockEngine::load("settings_weaken_human_only").unwrap(),
        |link| {
            let now = link.snapshot().unwrap().at;
            let reply = link
                .act(&change(ActionParams::SettingsSet {
                    key: SettingKey::ApprovalDefault,
                    value: Scalar::Str("auto".into()),
                }))
                .unwrap();
            assert_eq!(reply.status, ActionStatus::NeedsConfirm);
            let challenge = reply.challenge.unwrap();
            assert!(challenge.human_only);
            let id = &challenge.challenge_id;
            assert_eq!(
                link.confirm(id, "accept".into(), now).unwrap().status,
                ActionStatus::Done
            );
            assert_eq!(
                link.confirm(id, "again".into(), now),
                Err(LinkError::NoConfirmation)
            );
            assert_eq!(
                link.snapshot().unwrap().modes.approval_default,
                ApprovalMode::ReviewImportant
            );
            assert_eq!(link.poll(), Ok(Sync::Events(1)));
            assert_eq!(
                link.snapshot().unwrap().modes.approval_default,
                ApprovalMode::Auto
            );
        },
    );
    assert_eq!(calls, ["settings", "settings_set", "confirm"]);
}

#[test]
fn a_refused_mode_change_keeps_the_subscription_and_settings_available() {
    let file = scenario_dir().join("home_single_judge.json");
    let mut data: Scenario = serde_json::from_reader(std::fs::File::open(file).unwrap()).unwrap();
    // This scenario has the refusal but no settings query.
    let view = MockEngine::load("settings_default")
        .unwrap()
        .query("settings", &json!({}))
        .unwrap();
    data.queries.insert("settings".into(), view);
    let calls = exercise(MockEngine::new(data).unwrap(), |link| {
        let before = link.snapshot().unwrap().modes.clone();
        let reply = link
            .act(&change(ActionParams::SettingsSet {
                key: SettingKey::RunMode,
                value: Scalar::Str("unattended".into()),
            }))
            .unwrap();
        assert_eq!(reply.status, ActionStatus::Rejected);
        assert_eq!(reply.error.unwrap().code, "refused");
        assert!(link.challenge().is_none());
        assert!(link.client_mut().has_lease());
        assert!(!link.settings().unwrap().rows.is_empty());
        assert_eq!(link.poll(), Ok(Sync::Events(0)));
        assert_eq!(link.snapshot().unwrap().modes, before);
    });
    assert_eq!(calls, ["settings", "settings_set", "settings"]);
}

#[test]
fn list_order_and_role_pin_use_their_own_wire_actions_and_confirmation() {
    for params in [
        ActionParams::SettingsSetList {
            key: SettingKey::QuotaSaveOrder,
            values: vec!["google".into(), "anthropic".into()],
        },
        ActionParams::SettingsPin {
            role: "verify".into(),
            offering_id: Some("agy-a".into()),
        },
    ] {
        let request = change(params);
        let calls = exercise(
            MockEngine::load("settings_weaken_human_only").unwrap(),
            |link| {
                let now = link.snapshot().unwrap().at;
                let reply = link.act(&request).unwrap();
                assert_eq!(reply.status, ActionStatus::NeedsConfirm);
                let prompt = reply.challenge.unwrap();
                assert!(!prompt.human_only);
                let ack = link
                    .confirm(&prompt.challenge_id, "accept".into(), now)
                    .unwrap();
                assert_eq!(ack.status, ActionStatus::Done);
                assert!(link.challenge().is_none());
            },
        );
        assert_eq!(calls, ["settings", request.action.as_str(), "confirm"]);
    }
}

#[test]
fn a_plan_conflict_requires_the_replacement_row_and_fresh_consent() {
    let calls = exercise(MockEngine::load("control_apply_review").unwrap(), |link| {
        let now = link.snapshot().unwrap().at;
        let first = link.snapshot().unwrap().todo.decide_now[0].clone();
        let old = link
            .control_apply("review".into(), &first)
            .unwrap()
            .challenge
            .unwrap()
            .challenge_id;
        let conflict = link.confirm(&old, "accept".into(), now).unwrap();
        assert_eq!(conflict.error.unwrap().code, "conflict");
        assert_eq!(link.poll(), Ok(Sync::Events(1)));
        assert_eq!(
            link.control_apply("stale".into(), &first),
            Err(LinkError::InvalidAction)
        );
        let current = link.snapshot().unwrap().todo.decide_now[0].clone();
        assert_ne!(first.control_apply, current.control_apply);
        let new = link
            .control_apply("review-new".into(), &current)
            .unwrap()
            .challenge
            .unwrap()
            .challenge_id;
        assert_eq!(
            link.confirm(&old, "again".into(), now),
            Err(LinkError::NoConfirmation)
        );
        assert_eq!(
            link.confirm(&new, "accept-new".into(), now).unwrap().status,
            ActionStatus::Done
        );
        assert_eq!(link.poll(), Ok(Sync::Events(2)));
        let state = link.snapshot().unwrap();
        assert!(state.todo.decide_now.is_empty());
        assert_eq!(state.modes.human_reserve_pct, 30);
    });
    assert_eq!(
        calls,
        ["control_apply", "confirm", "control_apply", "confirm"]
    );
}

fn key(ui: &mut Interaction, frame: &ForegroundFrame, code: KeyCode) -> Intent {
    ui.handle(
        Event::Key(code.into()),
        std::time::Instant::now(),
        Context::from_frame(frame.input(), None),
        true,
    )
}

#[test]
fn a_foreground_submission_uses_the_displayed_input_and_one_socket_action() {
    use KeyCode::{Char, Enter};
    let calls = with_peer(
        MockEngine::load("s0_plain_folder").unwrap(),
        "operate",
        |socket| {
            let watch = ForegroundWatch::connect_socket(socket).unwrap();
            let frame = watch.latest_frame().unwrap();
            assert!(frame.writable() && frame.can_stop());
            assert!(frame.snapshot.goals.is_empty());
            let mut ui = Interaction::default();
            for c in "/search".chars() {
                assert_eq!(key(&mut ui, &frame, Char(c)), Intent::None);
            }
            assert_eq!(key(&mut ui, &frame, Enter), Intent::Submit);
            assert_eq!(key(&mut ui, &frame, Enter), Intent::None);
            assert_eq!(ui.draft().text(), "search");
            // Simulate an explicit directory choice in the view. The peer is a Mock.
            let mut start = change(ActionParams::Phase0Start {
                text: ui.draft().text().into(),
                attachments: vec![],
                folder_choice: "git_init".into(),
                approval_mode: None,
            });
            start.expect.snapshot_seq = Some(frame.snapshot.seq);
            let answer = watch.act_from_frame(&frame, start.clone()).unwrap();
            let reply = answer
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap();
            assert_eq!(reply.status, ActionStatus::Accepted);
            ui.finish_submission(true);
            assert_eq!(ui.draft().text(), "");
            let current = watch.latest_frame().unwrap();
            assert!(current.snapshot.seq > frame.snapshot.seq);
            assert_eq!(
                current.snapshot.phase0[0].phase,
                orch_contract::GoalPhase::Blueprint
            );
            start.request_id = "stale".into();
            assert!(matches!(
                watch.act_from_frame(&frame, start),
                Err(LinkError::InvalidAction)
            ));
            drop(watch);
            assert!(!current.input().writable() && !current.input().can_stop());
        },
    );
    assert_eq!(calls, ["folder", "phase0_start"]);
}

#[test]
fn socket_authority_overrides_the_lease_shown_in_the_snapshot() {
    use KeyCode::{Char, Enter};
    for level in ["readonly", "stop_only"] {
        let calls = with_peer(MockEngine::load("home_stopped").unwrap(), level, |socket| {
            let watch = ForegroundWatch::connect_socket(socket).unwrap();
            let frame = watch.latest_frame().unwrap();
            let mut ui = Interaction::default();
            assert!(!frame.writable());
            let stop = key(&mut ui, &frame, Char('!'));
            if level == "stop_only" {
                assert_eq!(stop, Intent::StopAll);
                let reply = watch
                    .stop_all("stop".into())
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .unwrap();
                assert_eq!(reply.status, ActionStatus::Done);
            } else {
                assert_eq!(stop, Intent::Unavailable);
            }
            for c in "/test".chars() {
                assert_eq!(key(&mut ui, &frame, Char(c)), Intent::None);
            }
            assert_eq!(key(&mut ui, &frame, Enter), Intent::Unavailable);
            assert_eq!(ui.draft().text(), "test");
        });
        assert_eq!(
            calls,
            if level == "stop_only" {
                vec!["stop"]
            } else {
                vec![]
            }
        );
    }
}

#[test]
fn missing_socket_never_falls_back_to_a_preview_or_an_operating_session() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    assert!(matches!(
        ForegroundWatch::connect_socket(dir.path().join("absent")),
        Err(LinkError::Offline)
    ));
}
