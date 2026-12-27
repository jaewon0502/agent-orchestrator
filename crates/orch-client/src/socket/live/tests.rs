use super::*;
use crate::socket::{MAX_LINE, PollFlags, ready, tests as fixtures};
use orch_contract::{ActionParams, ActionStatus, Expect};
use serde_json::json;
use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixListener,
    thread,
};

fn exercise(server: impl FnOnce(&UnixListener) + Send, client: impl FnOnce(SocketClient)) {
    // Keep sun_path short even when the platform's temp directory is long.
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let path = dir.path().join("human");
    let listener = UnixListener::bind(&path).unwrap();
    thread::scope(|s| {
        let task = s.spawn(|| server(&listener));
        client(SocketClient::foreground(&path));
        task.join().unwrap();
    });
}

struct Peer(BufReader<UnixStream>);

impl Peer {
    fn hello(listener: &UnixListener, level: &str, version: &str) -> Self {
        Self::greeting(listener, level, version, || ())
    }

    /// [`Self::hello`], running `before` between the client's `ux_hello` and its answer.
    fn greeting(
        listener: &UnixListener,
        level: &str,
        version: &str,
        before: impl FnOnce(),
    ) -> Self {
        ready(listener, PollFlags::IN, Instant::now() + TIMEOUT).unwrap();
        let (peer, _) = listener.accept().unwrap();
        peer.set_read_timeout(Some(TIMEOUT)).unwrap();
        peer.set_write_timeout(Some(TIMEOUT)).unwrap();
        let mut p = Self(BufReader::new(peer));
        p.expect(
            "hello",
            "ux_hello",
            json!({"contract_version":CONTRACT_VERSION}),
        );
        let mut reply = fixtures::hello();
        reply["result"]["level"] = json!(level);
        reply["result"]["contract_version"] = json!(version);
        reply["result"]["contract_match"] = json!(version == CONTRACT_VERSION);
        before();
        p.send(&format!("{reply}\n"));
        p
    }

    fn state(&mut self, version: &str, mode: &str) {
        self.expect("snapshot", "ux_query", json!({"name":"snapshot"}));
        let mut state = fixtures::snapshot();
        state["result"]["contract_version"] = json!(version);
        state["result"]["modes"]["run_mode"] = json!(mode);
        self.send(&format!("{state}\n"));
    }

    fn expect(&mut self, id: &str, op: &str, args: Value) {
        let mut line = String::new();
        self.0.read_line(&mut line).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&line).unwrap(),
            json!({"v":1,"id":id,"op":op,"args":args})
        );
    }

    fn send(&mut self, bytes: &str) {
        self.0.get_mut().write_all(bytes.as_bytes()).unwrap();
    }

    fn closed(&mut self) {
        assert_eq!(self.0.read_line(&mut String::new()).unwrap(), 0);
    }

    fn subscribe(&mut self, lease: bool, extra: &str) {
        self.expect(
            "subscribe",
            "ux_subscribe",
            json!({"since_seq":3,"lease":lease}),
        );
        self.send(&(ok("subscribe", json!({"subscribed":true,"lease":lease})) + extra));
    }

    fn foreground(listener: &UnixListener, extra: &str) -> Self {
        let mut stream = Self::hello(listener, "operate", CONTRACT_VERSION);
        stream.state(CONTRACT_VERSION, "foreground");
        stream.subscribe(true, extra);
        stream
    }
}

fn ok(id: &str, result: Value) -> String {
    format!("{}\n", json!({"v":1,"id":id,"ok":true,"result":result}))
}

fn event(seq: i64) -> String {
    format!(
        "{}\n",
        json!({"v":1,"stream":"ux","event":{
            "at":42.0,"run_id":"r","seq":seq,"body":{"kind":"heartbeat"}
        }})
    )
}

fn stop() -> ActionRequest {
    ActionRequest {
        request_id: "local-1".into(),
        action: ActionKind::Stop,
        target: None,
        item_id: None,
        params: ActionParams::Stop {
            scope: "all".into(),
            target: None,
        },
        expect: Expect {
            snapshot_seq: None,
            item_version: None,
            blueprint: None,
            merge_id: None,
        },
    }
}

#[test]
fn only_a_full_stop_uses_the_emergency_reply_timeout() {
    let mut action = stop();
    assert_eq!(reply_timeout(&action), Duration::from_secs(3));
    action.params = ActionParams::Stop {
        scope: "vendor".into(),
        target: Some("openai".into()),
    };
    assert_eq!(reply_timeout(&action), Duration::from_secs(5));
}

#[test]
fn a_stop_can_be_accepted_after_the_manager_waits_two_seconds() {
    exercise(
        |listener| {
            let mut peer = Peer::hello(listener, "stop_only", CONTRACT_VERSION);
            peer.expect("act", "ux_act", json!(stop()));
            thread::sleep(Duration::from_millis(2_200));
            peer.send(&ok(
                "act",
                json!({"request_id":"local-1","status":"accepted"}),
            ));
            peer.closed();
        },
        |c| {
            let reply = crate::socket::act(&c.path, &stop()).unwrap();
            assert_eq!(reply.status, ActionStatus::Accepted);
        },
    );
}

#[test]
fn a_queued_pause_can_answer_after_the_transport_deadline() {
    let pause = ActionRequest {
        action: ActionKind::Pause,
        params: ActionParams::Pause {
            scope: "all".into(),
            target: None,
        },
        ..stop()
    };
    exercise(
        |listener| {
            let _opening = Peer::hello(listener, "operate", CONTRACT_VERSION);
            let mut peer = Peer::hello(listener, "operate", CONTRACT_VERSION);
            peer.expect("act", "ux_act", json!(pause));
            thread::sleep(Duration::from_secs(4));
            peer.send(&ok("act", json!({"request_id":"local-1","status":"done"})));
            peer.closed();
        },
        |mut c| {
            c.hello().unwrap();
            assert_eq!(c.act(&pause).unwrap().status, ActionStatus::Done);
        },
    );
}

/// The engine looks at every process before it reads a hello, which takes seconds on a busy
/// machine. The person's action waits for that, and a lookup does not.
#[test]
fn an_action_outwaits_a_slow_greeting_and_a_lookup_does_not() {
    let slow = Duration::from_millis(2_500);
    let (gave_up, given_up) = std::sync::mpsc::channel();
    exercise(
        move |listener| {
            let _opening = Peer::hello(listener, "operate", CONTRACT_VERSION);
            let mut peer = Peer::greeting(listener, "operate", CONTRACT_VERSION, || {
                thread::sleep(slow);
            });
            peer.expect("act", "ux_act", json!(stop()));
            peer.send(&ok("act", json!({"request_id":"local-1","status":"done"})));
            peer.closed();
            // Not greeted before the client has given up, however slow this machine is.
            ready(listener, PollFlags::IN, Instant::now() + TIMEOUT).unwrap();
            let _lookup = listener.accept().unwrap();
            given_up.recv().unwrap();
        },
        |mut c| {
            c.hello().unwrap();
            let started = Instant::now();
            let reply = c.act(&stop());
            assert_eq!(reply.map(|r| r.status), Ok(ActionStatus::Done));
            assert!(started.elapsed() >= slow);
            let started = Instant::now();
            let reply = c.query("settings", &json!({}));
            let took = started.elapsed();
            gave_up.send(()).unwrap();
            assert!(matches!(reply, Err(ClientError::Offline(_))), "{reply:?}");
            assert!(took >= TIMEOUT, "{took:?}");
            assert!(took < 2 * TIMEOUT, "{took:?}");
        },
    );
}

/// A screen renews no lease during an action. After a renewal due and a lookup, the lease has
/// eight seconds left: the action gives up its greeting early enough to end within them.
#[test]
fn an_action_waits_no_longer_for_its_greeting_than_the_lease_allows() {
    let pause = ActionRequest {
        action: ActionKind::Pause,
        params: ActionParams::Pause {
            scope: "all".into(),
            target: None,
        },
        ..stop()
    };
    let (gave_up, given_up) = std::sync::mpsc::channel();
    exercise(
        move |listener| {
            let _sub = Peer::foreground(listener, "");
            ready(listener, PollFlags::IN, Instant::now() + TIMEOUT).unwrap();
            let _action = listener.accept().unwrap();
            given_up.recv().unwrap();
        },
        |mut c| {
            c.snapshot().unwrap();
            let sub = c.subscription.as_mut().unwrap();
            sub.age_lease(crate::socket::RENEW_EVERY + TIMEOUT);
            let started = Instant::now();
            let reply = c.act(&pause);
            let took = started.elapsed();
            gave_up.send(()).unwrap();
            assert!(matches!(reply, Err(ClientError::Offline(_))), "{reply:?}");
            assert!(took >= TIMEOUT, "{took:?}");
            assert!(took < Duration::from_millis(3_500), "{took:?}");
        },
    );
}

#[test]
fn renews_in_place_while_queries_and_actions_have_their_own_channels() {
    exercise(
        |listener| {
            let split = event(5);
            let mut sub = Peer::foreground(listener, &(event(4) + &split[..14]));
            let mut query = Peer::hello(listener, "operate", CONTRACT_VERSION);
            query.expect(
                "peek",
                "ux_query",
                json!({"name":"peek","attempt_id":"A1","since_index":0}),
            );
            query.send(&ok("peek", json!({"items":[{"n":1,"v":null}]})));
            query.closed();
            let mut action = Peer::hello(listener, "operate", CONTRACT_VERSION);
            action.expect("act", "ux_act", json!(stop()));
            action.send(&ok("act", json!({"request_id":"local-1","status":"stale"})));
            action.closed();
            sub.expect("lease-1", "ux_lease", json!({}));
            sub.send(
                &(split[14..].to_owned()
                    + &event(6)
                    + &ok("lease-1", json!({"lease":true}))
                    + &event(7)),
            );
            sub.expect("lease-2", "ux_lease", json!({}));
            sub.send(&ok("lease-2", json!({"lease":true})));
            sub.closed();
        },
        |mut c| {
            assert_eq!(c.hello().unwrap(), CONTRACT_VERSION);
            assert_eq!(c.snapshot().unwrap().seq, 3);
            assert_eq!(c.access(), Some(SocketAccess::Operate));
            assert!(c.has_lease());
            assert_eq!(c.events(3).unwrap()[0].seq, 4);
            assert!(c.events(4).unwrap().is_empty());
            let reply = c
                .query("peek", &json!({"attempt_id":"A1","since_index":0}))
                .unwrap();
            assert_eq!(reply, json!({"items":[{"n":1,"v":null}]}));
            assert_eq!(c.act(&stop()).unwrap().status, ActionStatus::Stale);
            c.renew_lease().unwrap();
            let events = c.events(4).unwrap();
            assert_eq!(events.iter().map(|e| e.seq).collect::<Vec<_>>(), [5, 6, 7]);
            c.renew_lease().unwrap();
            assert!(c.events(7).unwrap().is_empty());
        },
    );
}

#[test]
fn gap_run_change_and_explicit_resync_invalidate_the_stream_and_its_tail() {
    for discontinuity in [
        event(9),
        event(5).replace("\"run_id\":\"r\"", "\"run_id\":\"other\""),
        event(5).replace("\"heartbeat\"", "\"resync_required\",\"reason\":\"lag\""),
    ] {
        exercise(
            |listener| {
                let mut first =
                    Peer::foreground(listener, &(event(4) + &discontinuity + &event(6)));
                first.closed();
                Peer::foreground(listener, &event(4)).closed();
            },
            |mut c| {
                let state = c.snapshot().unwrap();
                let events = c.events(3).unwrap();
                assert_eq!(events.len(), 2);
                let after = orch_contract::reduce(&state, &events[0]).unwrap();
                assert!(orch_contract::reduce(&after, &events[1]).is_err());
                assert!(!c.subscribed());
                assert!(c.renew_lease().is_err());
                c.hello().unwrap();
                let seq = c.snapshot().unwrap().seq;
                assert_eq!(c.events(seq).unwrap()[0].seq, 4);
            },
        );
    }
}

fn conflict(listener: &UnixListener) {
    let mut peer = Peer::hello(listener, "operate", CONTRACT_VERSION);
    peer.state(CONTRACT_VERSION, "foreground");
    peer.expect(
        "subscribe",
        "ux_subscribe",
        json!({"since_seq":3,"lease":true}),
    );
    let reply = json!({"v":1,"id":"subscribe","ok":false,"error":{
        "code":"conflict","message":{"key":"error.conflict"}
    }});
    peer.send(&format!("{reply}\n"));
    peer.closed();
}

#[test]
fn resync_can_reacquire_its_own_releasing_lease_with_a_fresh_cursor() {
    exercise(
        |listener| {
            Peer::foreground(listener, &event(9)).closed();
            conflict(listener);
            let mut next = Peer::hello(listener, "operate", CONTRACT_VERSION);
            next.expect("snapshot", "ux_query", json!({"name":"snapshot"}));
            let mut reply = fixtures::snapshot();
            reply["result"]["seq"] = json!(12);
            next.send(&format!("{reply}\n"));
            next.expect(
                "subscribe",
                "ux_subscribe",
                json!({"since_seq":12,"lease":true}),
            );
            next.send(&(ok("subscribe", json!({"subscribed":true,"lease":true})) + &event(13)));
            next.closed();
        },
        |mut c| {
            c.snapshot().unwrap();
            assert_eq!(c.events(3).unwrap()[0].seq, 9);
            assert!(!c.has_lease());
            c.hello().unwrap();
            let waited = std::cell::Cell::new(false);
            let current = c
                .start(|wait| {
                    assert!(!waited.replace(true));
                    assert!(wait <= HANDOFF);
                })
                .unwrap();
            assert!(waited.get());
            assert_eq!(current.seq, 12);
            assert!(c.has_lease());
            assert_eq!(c.events(12).unwrap()[0].seq, 13);
        },
    );
}

/// The engine notices a closed subscription only between its 200 ms source polls, and a
/// busy machine adds to that (CI saw `coupling_settings` fail with `Offline` on macOS).
/// The one retry must come late enough for a release that takes well over one poll.
#[test]
fn a_handoff_outwaits_a_release_slower_than_one_server_poll() {
    const RELEASE: Duration = Duration::from_millis(600);
    exercise(
        |listener| {
            Peer::foreground(listener, &event(9)).closed();
            let released = Instant::now();
            for _ in 0..2 {
                let mut peer = Peer::hello(listener, "operate", CONTRACT_VERSION);
                peer.state(CONTRACT_VERSION, "foreground");
                peer.expect(
                    "subscribe",
                    "ux_subscribe",
                    json!({"since_seq":3,"lease":true}),
                );
                if released.elapsed() < RELEASE {
                    let reply = json!({"v":1,"id":"subscribe","ok":false,"error":{
                        "code":"conflict","message":{"key":"error.conflict"}
                    }});
                    peer.send(&format!("{reply}\n"));
                    peer.closed();
                    continue;
                }
                peer.send(&(ok("subscribe", json!({"subscribed":true,"lease":true})) + &event(4)));
                peer.closed();
                return;
            }
        },
        |mut c| {
            c.snapshot().unwrap();
            assert_eq!(c.events(3).unwrap()[0].seq, 9);
            c.hello().unwrap();
            assert_eq!(c.start(std::thread::sleep).map(|s| s.seq), Ok(3));
            assert!(c.has_lease());
        },
    );
}

#[test]
fn an_initial_conflict_never_retries_and_a_handoff_retries_only_once() {
    exercise(
        |listener| {
            conflict(listener);
            Peer::foreground(listener, "").closed();
            conflict(listener);
            conflict(listener);
        },
        |mut c| {
            assert_eq!(
                c.start(|_| panic!("another screen owns the lease")),
                Err(crate::socket::lease_conflict())
            );
            c.hello().unwrap();
            c.snapshot().unwrap();
            let waits = std::cell::Cell::new(0);
            let result = c.start(|_| waits.set(waits.get() + 1));
            assert_eq!(result, Err(crate::socket::lease_conflict()));
            assert_eq!(waits.get(), 1);
        },
    );
}

#[test]
fn restricted_peers_without_a_stream_are_snapshot_only() {
    for (level, version) in [
        ("readonly", CONTRACT_VERSION),
        ("readonly", "999.9"),
        ("stop_only", "999.9"),
    ] {
        exercise(
            |listener| {
                let mut peer = Peer::hello(listener, level, version);
                peer.state(version, "foreground");
                peer.closed();
            },
            |mut c| {
                assert_eq!(c.snapshot().unwrap().contract_version, version);
                assert!(!c.subscribed());
                assert!(!c.has_lease());
                assert!(c.events(3).unwrap().is_empty());
                assert!(matches!(c.act(&stop()), Err(ClientError::Protocol(_))));
                assert!(matches!(
                    c.query("doctor", &json!({})),
                    Err(ClientError::Protocol(_))
                ));
                assert!(c.renew_lease().is_err());
            },
        );
    }
}

#[test]
fn foreign_major_keeps_operate_queries_but_no_stream_lease_or_actions() {
    let version = "999.9";
    let settings = json!({"rows": [], "clis": [], "promote": []});
    exercise(
        |listener| {
            let mut peer = Peer::hello(listener, "operate", version);
            peer.state(version, "foreground");
            peer.closed();
            let mut query = Peer::hello(listener, "operate", version);
            query.expect("settings", "ux_query", json!({"name":"settings"}));
            query.send(&ok("settings", settings.clone()));
            query.closed();
        },
        |mut c| {
            assert_eq!(c.snapshot().unwrap().contract_version, version);
            assert_eq!(c.access(), Some(SocketAccess::Operate));
            assert_eq!(c.query("settings", &json!({})).unwrap(), settings);
            assert!(!c.subscribed());
            assert!(!c.has_lease());
            assert!(c.events(3).unwrap().is_empty());
            assert!(c.renew_lease().is_err());
            assert!(matches!(c.act(&stop()), Err(ClientError::Protocol(_))));
        },
    );
}

#[test]
fn foreign_major_query_rechecks_peer_and_exact_version_before_sending() {
    let version = "999.9";
    for (level, next) in [("readonly", version), ("operate", "999.8")] {
        exercise(
            |listener| {
                let mut peer = Peer::hello(listener, "operate", version);
                peer.state(version, "foreground");
                peer.closed();
                Peer::hello(listener, level, next).closed();
            },
            |mut c| {
                c.snapshot().unwrap();
                assert_eq!(c.query("settings", &json!({})), Err(protocol()));
            },
        );
    }
}

#[test]
fn passive_stop_only_and_unattended_subscriptions_never_take_the_lease() {
    for (level, mode, passive) in [
        ("operate", "foreground", true),
        ("operate", "unattended", false),
        ("stop_only", "foreground", false),
    ] {
        exercise(
            |listener| {
                let mut peer = Peer::hello(listener, level, CONTRACT_VERSION);
                peer.state(CONTRACT_VERSION, mode);
                peer.subscribe(false, &event(4));
                if level == "stop_only" {
                    let mut action = Peer::hello(listener, level, CONTRACT_VERSION);
                    action.expect("act", "ux_act", json!(stop()));
                    action.send(&ok("act", json!({"request_id":"local-1","status":"done"})));
                }
                peer.closed();
            },
            |mut c| {
                if passive {
                    c = SocketClient::new(&c.path);
                }
                c.snapshot().unwrap();
                assert!(c.subscribed());
                assert!(!c.has_lease());
                assert_eq!(c.events(3).unwrap()[0].seq, 4);
                if level == "stop_only" {
                    let mut action = stop();
                    action.action = ActionKind::Confirm;
                    action.params = ActionParams::Confirm {
                        challenge_id: "c".into(),
                    };
                    assert!(matches!(c.act(&action), Err(ClientError::Protocol(_))));
                    assert!(matches!(
                        c.query("peek", &json!({})),
                        Err(ClientError::Protocol(_))
                    ));
                    assert_eq!(c.act(&stop()).unwrap().status, ActionStatus::Done);
                }
                assert!(c.renew_lease().is_err());
            },
        );
    }
}

#[test]
fn rejects_bad_envelopes_non_events_and_truncated_streams() {
    for malformed in [
        event(4).replace("\"ux\"", "\"other\""),
        event(4).replace("\"seq\":4", "\"seq\":3,\"seq\":4"),
        event(4).trim_end().to_owned(),
        ok("lease-1", json!({"lease":true})),
        "x".repeat(MAX_LINE),
    ] {
        exercise(
            |listener| drop(Peer::foreground(listener, &malformed)),
            |mut c| {
                c.snapshot().unwrap();
                let result = loop {
                    match c.events(3) {
                        Ok(batch) if batch.is_empty() => thread::yield_now(),
                        other => break other,
                    }
                };
                assert!(matches!(result, Err(ClientError::Protocol(_))));
                assert!(!c.subscribed());
            },
        );
    }
}

#[test]
fn a_closed_subscription_or_incorrect_lease_reply_is_never_renewed_again() {
    for ack in [
        String::new(),
        ok("lease-1", json!({"lease":false})),
        ok("lease-0", json!({"lease":true})),
        r#"{"v":1,"id":"lease-1","ok":false,"error":{"code":"conflict","message":{"key":"error.conflict"}}}
"#.into(),
    ] {
        exercise(
            |listener| {
                let mut sub = Peer::foreground(listener, "");
                sub.expect("lease-1", "ux_lease", json!({}));
                sub.send(&ack);
            },
            |mut c| {
                c.snapshot().unwrap();
                assert!(c.renew_lease().is_err());
                assert!(!c.has_lease());
                assert!(matches!(c.renew_lease(), Err(ClientError::Offline(_))));
            },
        );
    }
}

#[test]
fn rejects_unconfirmed_lease_and_cursor_mismatch() {
    exercise(
        |listener| {
            let mut sub = Peer::hello(listener, "operate", CONTRACT_VERSION);
            sub.state(CONTRACT_VERSION, "foreground");
            sub.expect(
                "subscribe",
                "ux_subscribe",
                json!({"since_seq":3,"lease":true}),
            );
            sub.send(&ok("subscribe", json!({"subscribed":true,"lease":false})));
            sub.closed();
            Peer::foreground(listener, "").closed();
        },
        |mut c| {
            assert!(matches!(c.snapshot(), Err(ClientError::Protocol(_))));
            assert!(c.access().is_none());
            c.snapshot().unwrap();
            assert!(matches!(c.events(2), Err(ClientError::Protocol(_))));
            assert!(c.access().is_none());
        },
    );
}

#[test]
fn a_lost_action_reply_is_not_replayed_when_the_manager_returns() {
    let pause = ActionRequest {
        action: ActionKind::Pause,
        params: ActionParams::Pause {
            scope: "all".into(),
            target: None,
        },
        ..stop()
    };
    exercise(
        |listener| {
            let sub = Peer::foreground(listener, "");
            let mut rpc = Peer::hello(listener, "operate", CONTRACT_VERSION);
            rpc.expect("act", "ux_act", json!(pause));
            // End the reply side after receiving the action. Read through EOF
            // to catch a second action even if it was buffered on this RPC.
            drop(sub);
            rpc.0.get_ref().shutdown(std::net::Shutdown::Write).unwrap();
            rpc.closed();
            // The next connection must ask for a snapshot, even if the
            // previous manager already processed the pause.
            Peer::foreground(listener, "").closed();
        },
        |mut client| {
            client.snapshot().unwrap();
            assert!(matches!(client.act(&pause), Err(ClientError::Offline(_))));
            client.snapshot().unwrap();
            assert!(client.has_lease());
        },
    );
}

/// The first manager never greets the action, and the second takes it and goes away.
#[test]
fn an_action_never_sent_is_told_from_one_whose_answer_is_lost() {
    let (gave_up, given_up) = std::sync::mpsc::channel();
    exercise(
        move |listener| {
            drop(Peer::hello(listener, "operate", CONTRACT_VERSION));
            let (silent, _) = listener.accept().unwrap();
            given_up.recv().unwrap();
            drop(silent);
            let mut taken = Peer::hello(listener, "operate", CONTRACT_VERSION);
            let request = serde_json::to_value(stop()).unwrap();
            taken.expect("act", "ux_act", request);
        },
        |mut c| {
            c.hello().unwrap();
            let client: &mut dyn EngineClient = &mut c;
            let unsent = client.try_act(&stop());
            gave_up.send(()).unwrap();
            assert!(matches!(unsent, Err(ClientError::Offline(_))), "{unsent:?}");
            let lost = client.try_act(&stop());
            assert!(matches!(lost, Ok(Err(ClientError::Offline(_)))), "{lost:?}");
        },
    );
}

#[test]
fn rpc_checks_operation_name_duplicate_fields_and_action_identity() {
    exercise(
        |listener| {
            let mut sub = Peer::foreground(listener, "");
            let mut query = Peer::hello(listener, "operate", CONTRACT_VERSION);
            query.expect("doctor", "ux_query", json!({"name":"doctor"}));
            query.send("{\"v\":1,\"id\":\"doctor\",\"ok\":false,\"error\":{\"code\":\"not_found\",\"message\":{\"key\":\"error.not_found\"}}}\n");
            let mut query = Peer::hello(listener, "operate", CONTRACT_VERSION);
            query.expect("briefings", "ux_query", json!({"name":"briefings"}));
            query.send(
                "{\"v\":1,\"id\":\"briefings\",\"ok\":true,\"result\":[{\"n\":1,\"n\":2}]}\n",
            );
            let mut action = Peer::hello(listener, "operate", CONTRACT_VERSION);
            action.expect("act", "ux_act", json!(stop()));
            action.send(&ok("act", json!({"request_id":"other","status":"done"})));
            Peer::hello(listener, "readonly", CONTRACT_VERSION).closed();
            sub.closed();
        },
        |mut c| {
            c.snapshot().unwrap();
            assert!(matches!(
                c.query("invalid", &json!({})),
                Err(ClientError::UnknownQuery(_))
            ));
            assert!(matches!(
                c.query("peek", &json!({"name":"snapshot"})),
                Err(ClientError::Protocol(_))
            ));
            assert_eq!(
                c.query("doctor", &json!({})),
                Err(ClientError::UnknownQuery("doctor".into()))
            );
            assert!(matches!(
                c.query("briefings", &json!({})),
                Err(ClientError::Protocol(_))
            ));
            assert!(matches!(c.act(&stop()), Err(ClientError::Protocol(_))));
            assert!(matches!(c.act(&stop()), Err(ClientError::Protocol(_))));
        },
    );
}
