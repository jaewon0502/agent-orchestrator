use super::*;
use crate::socket::{self, tests as fixture};
use orch_contract::{
    ActionParams, ActionRequest, ActionStatus, CONTRACT_VERSION, EngineState, GoalPhase,
    StatusJson, TodoKind,
};
use rustix::event::PollFlags;
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::{
        fs::{DirBuilderExt, PermissionsExt, symlink},
        net::{UnixListener, UnixStream},
    },
    thread,
    time::{Duration, Instant},
};
use tempfile::TempDir;

fn installation() -> TempDir {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn prepare_socket_path(root: &Path) -> PathBuf {
    let socket = human_socket(root);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(socket.parent().unwrap())
        .unwrap();
    socket
}

fn listener(root: &Path) -> UnixListener {
    UnixListener::bind(prepare_socket_path(root)).unwrap()
}

fn store(root: &Path) -> orch_store::Connection {
    let mut conn = orch_store::open(root.join("orch.db")).unwrap();
    orch_store::migrate(&mut conn).unwrap();
    conn.execute_batch(
        "INSERT INTO repos(id,source_path,canonical_path,default_branch,created_at)
               VALUES ('R1','/src','/repo','main',1);
         INSERT INTO goals(id,repo_id,prompt,state,allowed_effects,created_at,updated_at)
               VALUES ('G1','R1','private prompt','active','[]',1,1),
                      ('G2','R1','private prompt','needs_cards','[]',1,1);
         INSERT INTO lineages(id,repo_id,owns_paths,test_ids,held,created_at,updated_at)
               VALUES ('L1','R1','[]','[]',1,1,1),('L2','R1','[]','[]',0,1,1);
         INSERT INTO cards(id,goal_id,repo_id,lineage_id,slug,kind,spec,state,created_at,updated_at)
               VALUES ('C00001','G1','R1','L1','a','build','{}','held',1,1),
                      ('C00002','G1','R1','L1','b','test','{}','held',1,1),
                      ('C00003','G1','R1','L2','c','build','{}','merged',1,1),
                      ('C00004','G1','R1','L2','d','build','{}','judging',1,1),
                      ('C00005','G1','R1','L2','e','build','{}','held',1,1);
         INSERT INTO attempts(id,card_id,lineage_id,role,offering_id,host_id,base_sha,start_tree,started_at)
               VALUES ('A1','C00004','L2','judge','example','local','base','tree',1);
         INSERT INTO merges(id,repo_id,card_id,status,enqueued_at,updated_at,merged_at)
               VALUES ('M1','R1','C00003','merged',1,1,2),
                      ('M2','R1','C00004','committing',1,1,NULL);
         INSERT INTO stops(scope,target,created_at)
               VALUES ('all',NULL,1),('card','C00001',2);
         INSERT INTO kv(key,value,updated_at) VALUES ('paused','true',1);
         INSERT INTO events(n,id,ts,kind,level,subject_ids,payload)
               VALUES (1,'E1',1,'paused','info','{}','{}');",
    ).unwrap();
    conn
}

fn read(peer: &mut BufReader<UnixStream>) -> Value {
    let mut line = String::new();
    peer.read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}

fn serve<T>(
    root: &Path,
    hello: Value,
    respond: impl FnOnce(Value) -> Value + Send,
    run: impl FnOnce() -> T,
) -> T {
    let server = listener(root);
    thread::scope(|scope| {
        let task = scope.spawn(move || {
            let timeout = Duration::from_secs(3);
            socket::ready(&server, PollFlags::IN, Instant::now() + timeout).unwrap();
            let (conn, _) = server.accept().unwrap();
            conn.set_read_timeout(Some(timeout)).unwrap();
            conn.set_write_timeout(Some(timeout)).unwrap();
            let mut peer = BufReader::new(conn);
            assert_eq!(read(&mut peer)["op"], "ux_hello");
            writeln!(peer.get_mut(), "{hello}").unwrap();
            let mut line = String::new();
            if peer.read_line(&mut line).unwrap() != 0 {
                let response = respond(serde_json::from_str(&line).unwrap());
                writeln!(peer.get_mut(), "{response}").unwrap();
                assert_eq!(peer.read_line(&mut String::new()).unwrap(), 0);
            }
        });
        let result = run();
        task.join().unwrap();
        result
    })
}

#[test]
fn resolves_override_relative_tilde_and_default_installations() {
    let cwd = Path::new("/example");
    assert_eq!(
        resolve(Some("state"), None, cwd).unwrap(),
        cwd.join("state")
    );
    assert_eq!(
        resolve(Some("~/state"), Some("/h"), cwd).unwrap(),
        Path::new("/h/state")
    );
    assert_eq!(
        resolve(Some("/other"), None, cwd).unwrap(),
        Path::new("/other")
    );
    assert_eq!(
        resolve(None, Some("/h"), cwd).unwrap(),
        Path::new("/h/.local/state/agent-orchestrator")
    );
    assert!(resolve(None, None, cwd).is_err());
    assert_eq!(human_socket(cwd), cwd.join("sockets/human/orch.sock"));
}

#[test]
fn unresolved_home_never_selects_a_state_directory_under_the_working_tree() {
    let cwd = Path::new("/work");
    for (path, home) in [
        ("~", None),
        ("~/state", None),
        ("~other/state", Some("/h")),
        ("~other", None),
    ] {
        assert!(matches!(
            resolve(Some(path), home, cwd),
            Err(ClientError::Protocol(_))
        ));
    }
    assert_eq!(
        resolve(Some("~"), Some("/h"), cwd).unwrap(),
        Path::new("/h")
    );
    assert_eq!(
        resolve(Some("./~literal/state"), None, cwd).unwrap(),
        cwd.join("~literal/state")
    );
}

#[test]
fn missing_installation_returns_four_without_creating_anything() {
    let dir = installation();
    for root in [dir.path().to_owned(), dir.path().join("missing")] {
        let report = status(&root).unwrap();
        assert_eq!(report.exit_code(), 4);
        assert!(report.to_json().unwrap().is_none());
    }
    assert!(dir.path().read_dir().unwrap().next().is_none());
}

#[test]
fn a_changed_repository_is_a_stop_of_its_own_while_no_manager_runs() {
    let dir = installation();
    let db = store(dir.path());
    db.execute_batch(
        r#"DELETE FROM stops; DELETE FROM kv;
           INSERT INTO kv(key,value,updated_at) VALUES
             ('repository_stop','{"repo":"R1","since":4.0,"changes":["main: moved"]}',4);"#,
    )
    .unwrap();
    let s = status(dir.path()).unwrap().status.unwrap();
    assert_eq!(s.engine.paused_reason, None);
    let [stop] = &s.engine.stops[..] else {
        panic!("{:?}", s.engine.stops);
    };
    assert_eq!((stop.scope.as_str(), stop.since), ("repo", 4.0));
    assert!(s.todo.iter().any(|t| t.item_id == "resume_scope:R1"));
}

/// §22.4, §27.3: a goal that waits for its answers after its screen was gone.
#[test]
fn offline_status_reads_the_phase_the_playbook_and_the_reason_of_a_pause() {
    let dir = installation();
    let db = store(dir.path());
    db.execute_batch(
        r#"DELETE FROM stops;
           UPDATE kv SET value = '{"since":3.0,"reason":"lease_lost"}' WHERE key = 'paused';
           UPDATE goals SET phase = 'questioning', playbook = 'bugfix' WHERE id = 'G1';
           UPDATE goals SET state = 'active', phase = 'prep_failed' WHERE id = 'G2';"#,
    )
    .unwrap();
    let s = status(dir.path()).unwrap().status.unwrap();
    assert_eq!(s.engine.paused_reason.as_deref(), Some("lease_lost"));
    assert_eq!(s.goals[0].phase, GoalPhase::Questioning);
    assert_eq!(s.goals[0].playbook, orch_contract::PlaybookKind::Bugfix);
    assert_eq!(s.goals[1].phase, GoalPhase::PrepFailed);
    let items: Vec<_> = s.todo.iter().map(|t| t.item_id.as_str()).collect();
    assert_eq!(
        items,
        [
            "phase0_waiting:G1",
            "prep_failed:G2",
            "unhold:L1",
            "unhold:C00005"
        ]
    );
    assert_eq!(s.todo[0].target.as_ref().unwrap().id, "G1");
    assert_eq!(s.counters.waiting_human, 4);
}

#[test]
fn offline_status_keeps_a_goal_running_until_its_briefing() {
    let dir = installation();
    let db = store(dir.path());
    db.execute_batch(
        "UPDATE goals SET state = 'done', phase = 'running';
         INSERT INTO phase0_sessions (goal_id, folder_json, updated_at) VALUES ('G1', '{}', 1);",
    )
    .unwrap();
    let phases = || {
        let goals = status(dir.path()).unwrap().status.unwrap().goals;
        goals.iter().map(|g| g.phase).collect::<Vec<_>>()
    };
    // The second is from before Screen 0, which has no briefing.
    assert_eq!(phases(), [GoalPhase::Running, GoalPhase::Done]);
    db.execute("UPDATE goals SET phase = 'done' WHERE id = 'G1'", [])
        .unwrap();
    assert_eq!(phases(), [GoalPhase::Done, GoalPhase::Done]);
}

#[test]
fn offline_projection_is_read_only_and_counts_all_cards_but_one_decision_per_lineage() {
    let dir = installation();
    let root = dir.path();
    let db = store(root);
    let version = || {
        db.pragma_query_value(None, "data_version", |r| r.get::<_, i64>(0))
            .unwrap()
    };
    let before = version();
    let report = status(root).unwrap();
    assert_eq!(report.exit_code(), 3);
    let document = report.to_json().unwrap().unwrap();
    assert!(!document.contains("private prompt"));
    let s: StatusJson = serde_json::from_str(&document).unwrap();
    assert_eq!(s.engine.state, EngineState::Offline);
    assert_eq!(s.engine.stops.len(), 2);
    assert_eq!(s.engine.paused_reason.as_deref(), Some("human"));
    assert_eq!(s.goals[0].phase, GoalPhase::Running);
    assert_eq!(s.goals[1].phase, GoalPhase::Planning);
    assert_eq!(
        (
            s.goals[0].cards_total,
            s.goals[0].cards_merged,
            s.goals[0].held
        ),
        (5, 1, 3)
    );
    assert_eq!(s.goals[1].cards_total, 0);
    assert_eq!(
        (
            s.counters.running,
            s.counters.judging,
            s.counters.held,
            s.counters.merge_queue
        ),
        (1, 1, 3, 1)
    );
    assert_eq!(s.counters.waiting_human, 5);
    assert_eq!(
        s.todo
            .iter()
            .map(|t| t.item_id.as_str())
            .collect::<Vec<_>>(),
        [
            "unhold:L1",
            "unhold:C00005",
            "resume_all:1",
            "resume_scope:2",
            "resume_pause:all"
        ]
    );
    assert_eq!(s.todo[1].target.as_ref().unwrap().id, "C00005");
    assert_eq!(s.todo[4].kind, TodoKind::ResumePause);
    assert_eq!(version(), before);
    local::read_transaction(root, |conn, _| {
        assert!(conn.execute("UPDATE goals SET prompt=prompt", []).is_err());
        assert_eq!(status::offline(conn, 2.)?.counters.merged_today, 1);
        assert_eq!(status::offline(conn, 172_802.)?.counters.merged_today, 0);
        Ok(())
    })
    .unwrap();
    // An undone merge does not count, and neither does its undo.
    db.execute_batch(
        "INSERT INTO merges(id,repo_id,card_id,status,revert_of,enqueued_at,updated_at,merged_at)
         VALUES ('M3','R1','C00003','merged','M1',2,2,2);",
    )
    .unwrap();
    let merged = local::read_transaction(root, |conn, _| {
        Ok(status::offline(conn, 2.)?.counters.merged_today)
    });
    assert_eq!(merged.unwrap(), 0);
}

#[test]
fn stale_socket_falls_back_but_live_refusal_and_invalid_state_do_not() {
    use rustix::net::{self, AddressFamily, SocketAddrUnix, SocketType};

    let dir = installation();
    let root = dir.path();
    let db = store(root);
    // Bind without listening. A concurrent fork could keep a dropped listener
    // accepting connections until exec, turning a stale socket into a live one.
    let stale = net::socket(AddressFamily::UNIX, SocketType::STREAM, None).unwrap();
    rustix::io::fcntl_setfd(&stale, rustix::io::FdFlags::CLOEXEC).unwrap();
    let address = SocketAddrUnix::new(prepare_socket_path(root)).unwrap();
    net::bind(&stale, &address).unwrap();
    drop(stale);
    assert_eq!(status(root).unwrap().exit_code(), 3);
    fs::remove_file(human_socket(root)).unwrap();
    let denied = json!({"v":1,"id":"-","ok":false,"error":{"code":"denied","message":{"key":"error.denied"}}});
    let result = serve(
        root,
        denied,
        |_| panic!("unexpected query"),
        || status(root),
    );
    assert!(matches!(result, Err(ClientError::AccessDenied)));
    fs::remove_file(human_socket(root)).unwrap();
    db.execute(
        "UPDATE stops SET target = 'private text' WHERE scope='card'",
        [],
    )
    .unwrap();
    assert!(matches!(status(root), Err(ClientError::Protocol(_))));
}

#[test]
fn live_status_uses_only_hello_and_snapshot_and_drops_display_fields() {
    let dir = installation();
    let root = dir.path();
    fs::write(root.join("orch.db"), b"unreadable").unwrap();
    let report = serve(root, fixture::hello(), |query| {
        assert_eq!(query["op"], "ux_query");
        assert_eq!(query["args"], json!({"name":"snapshot"}));
        let mut reply = fixture::snapshot();
        let text = json!({"origin":"model","tainted":true,"text":"private caption"});
        reply["result"]["goals"] = json!([{
            "goal_id":"G1","repo_id":"R1","title":text,"phase":"running","approval_mode":"review_important",
            "metric_scoring":null,"landing_target":"branch","form":null,"playbook":"feature",
            "verify_share":{"target":0.7,"actual":null},"milestones":[],"cards_total":53,
            "cards_merged":52,"started_at":1,"updated_at":2,"interrupted":false,
            "preview_ready":false,"briefing_id":null
        }]);
        reply["result"]["cards"] = json!([{
            "card_id":"C00001","goal_id":"G1","lineage_id":"L1","lineage_name":text,"title":text,
            "state":"held","kind":"build","playbook":"feature","milestone":null,"activity":null,
            "attempt_id":null,"attempt_mode":null,"route":null,"model":null,"place":null,
            "elapsed_s":null,"hold":null,"hold_reason":text,"retry_at":5.5,
            "stall":{"class":"environment","reason":"retry_at","blocked_by":null}
        },{
            "card_id":"C00002","goal_id":"G1","lineage_id":"L1","lineage_name":text,"title":text,
            "state":"running","kind":"build","playbook":"feature","milestone":null,"activity":null,
            "attempt_id":null,"attempt_mode":null,"route":null,"model":null,"place":null,
            "elapsed_s":null,"hold":null
        },{
            "card_id":"C00003","goal_id":"G1","lineage_id":"L2","lineage_name":text,"title":text,
            "state":"ready","kind":"build","playbook":"feature","milestone":null,"activity":null,
            "attempt_id":null,"attempt_mode":null,"route":null,"model":null,"place":null,
            "elapsed_s":null,"hold":null,
            "stall":{"class":"order","reason":"from_a_later_engine","blocked_by":"C00002"}
        }]);
        let mut todo = json!({"item_id":"unhold:L1","version":1,"kind":"unhold","urgency":"decide_now",
            "level":"warn","target":{"kind":"L","id":"L1"},"title":{"key":"todo.unhold.title"},
            "detail":text,"created_at":2,"actions":[]});
        reply["result"]["todo"]["decide_now"] = json!([todo]);
        todo["item_id"] = json!("unhold:C00001");
        todo["urgency"] = json!("fyi");
        reply["result"]["todo"]["fyi"] = json!([todo]);
        reply
    }, || status(root)).unwrap();
    assert_eq!(report.exit_code(), 0);
    let output = report.to_json().unwrap().unwrap();
    assert!(!output.contains("private caption"));
    let data: StatusJson = serde_json::from_str(&output).unwrap();
    assert_eq!(data.goals[0].held, 1);
    assert_eq!(data.goals[0].cards_merged, 52);
    assert_eq!(data.todo.len(), 2);
    assert_eq!(data.todo[1].item_id, "unhold:C00001");
    // The reasons a screen reads from the card rows, for the cards that have one; a word this
    // client does not know is passed on.
    let raw: Value = serde_json::from_str(&output).unwrap();
    assert_eq!(
        raw["stalled"],
        json!([
            {"goal_id":"G1","card_id":"C00001","retry_at":5.5,
             "stall":{"class":"environment","reason":"retry_at","blocked_by":null}},
            {"goal_id":"G1","card_id":"C00003","retry_at":null,
             "stall":{"class":"order","reason":"from_a_later_engine","blocked_by":"C00002"}}
        ])
    );
}

#[test]
fn live_status_leaves_the_stalled_key_out_when_no_card_has_a_reason() {
    let dir = installation();
    let root = dir.path();
    let report = serve(
        root,
        fixture::hello(),
        |_| fixture::snapshot(),
        || status(root),
    )
    .unwrap();
    let raw: Value = serde_json::from_str(&report.to_json().unwrap().unwrap()).unwrap();
    assert_eq!(raw.get("stalled"), None);
}

#[test]
fn status_of_another_contract_version_has_no_stalled_key_and_names_that_version() {
    // §27.4: such an engine sends no reasons, so the missing key does not say that no card is
    // stuck. `contract_version` is the engine's, not the one this `orch` was built with.
    let dir = installation();
    let root = dir.path();
    let major = CONTRACT_VERSION.split('.').next().unwrap();
    let theirs = format!("{major}.99999");
    let mut hello = fixture::hello();
    hello["result"]["contract_version"] = json!(theirs);
    hello["result"]["contract_match"] = json!(false);
    let report = serve(
        root,
        hello,
        |_| {
            let mut v = fixture::snapshot();
            v["result"]["contract_version"] = json!(theirs);
            v
        },
        || status(root),
    )
    .unwrap();
    assert_eq!(report.exit_code(), 0);
    let raw: Value = serde_json::from_str(&report.to_json().unwrap().unwrap()).unwrap();
    assert_eq!(raw["contract_version"], json!(theirs));
    assert_eq!(raw.get("stalled"), None);
}

#[test]
fn live_stop_sends_one_typed_request_and_never_turns_any_answer_into_a_file() {
    for status in [
        ActionStatus::Accepted,
        ActionStatus::Rejected,
        ActionStatus::Stale,
        ActionStatus::Done,
    ] {
        let dir = installation();
        let root = dir.path();
        let mut greeting = fixture::hello();
        greeting["result"]["level"] = json!("stop_only");
        let outcome = serve(root, greeting, |msg| {
            assert_eq!(msg["op"], "ux_act");
            assert_eq!(msg["args"]["params"], json!({"kind":"stop","scope":"all","target":null}));
            let action: ActionRequest = serde_json::from_value(msg["args"].clone()).unwrap();
            assert_eq!(action.request_id.len(), 32);
            assert!(action.request_id.bytes().all(|c| c.is_ascii_hexdigit()));
            assert_eq!(&action.request_id[12..13], "4");
            assert!(matches!(action.request_id.as_bytes()[16], b'8'|b'9'|b'a'|b'b'));
            json!({"v":1,"id":"act","ok":true,"result":{"request_id":action.request_id,"status":status}})
        }, || stop(root)).unwrap();
        let StopOutcome::Answered(response) = outcome else {
            panic!("expected an answer")
        };
        assert_eq!(response.status, status);
        assert!(!root.join("stop-request").exists());
    }
}

/// Answer `connections` connections, the first with a hello alone and each other one with a hello
/// and one request, and return what was asked.
fn answer(
    server: &UnixListener,
    connections: usize,
    result: impl Fn(Option<&str>, Option<&str>) -> Value,
) -> Vec<Value> {
    let mut opening = Vec::new();
    let mut sent = Vec::new();
    for _ in 0..connections {
        let timeout = Duration::from_secs(3);
        socket::ready(server, PollFlags::IN, Instant::now() + timeout).unwrap();
        let (conn, _) = server.accept().unwrap();
        conn.set_read_timeout(Some(timeout)).unwrap();
        let mut peer = BufReader::new(conn);
        assert_eq!(read(&mut peer)["op"], "ux_hello");
        let mut greeting = fixture::hello();
        greeting["result"]["level"] = json!("operate");
        writeln!(peer.get_mut(), "{greeting}").unwrap();
        if opening.is_empty() {
            opening.push(peer);
            continue;
        }
        let request = read(&mut peer);
        let mut result = result(request["op"].as_str(), request["args"]["name"].as_str());
        if request["op"] == "ux_act" {
            result["request_id"] = request["args"]["request_id"].clone();
        }
        let reply = json!({"v":1,"id":request["id"],"ok":true,"result":result});
        writeln!(peer.get_mut(), "{reply}").unwrap();
        sent.push(request["args"].clone());
    }
    sent
}

/// §18.1: what lifts a hold is read before anything is sent, and it answers the row it was read
/// from, so a row that changed since is refused.
#[test]
fn a_release_takes_the_recommended_route_and_answers_the_row_it_read() {
    let mut running: Value = serde_json::from_str(include_str!(
        "../../../orch-mock/scenarios/home_running.json"
    ))
    .unwrap();
    running["snapshot"]["contract_version"] = json!(CONTRACT_VERSION);
    let held: Value = serde_json::from_str(include_str!(
        "../../../orch-mock/scenarios/hold_three_strikes.json"
    ))
    .unwrap();
    let found = &held["queries"]["diagnosis"];
    let dir = installation();
    let server = listener(dir.path());
    let (released, sent) = thread::scope(|scope| {
        let task = scope.spawn(|| {
            answer(&server, 4, |op, name| match (op, name) {
                (_, Some("snapshot")) => running["snapshot"].clone(),
                (_, Some("diagnosis")) => found.clone(),
                _ => json!({"status": "done"}),
            })
        });
        let (params, row) = release(dir.path(), "L14").unwrap().unwrap();
        act(dir.path(), params.clone(), Some(&row)).unwrap();
        ((params, row), task.join().unwrap())
    });
    let (params, row) = released;
    let ActionParams::HoldRetryRoute {
        card_id,
        offering_id,
    } = params
    else {
        panic!("{params:?}")
    };
    assert_eq!(card_id, "C00014");
    assert_eq!(offering_id, found["recommended_route"]["offering_id"]);
    assert_eq!(sent[1]["card_id"], "C00014");
    assert_eq!(sent[2]["item_id"], "unhold:C00014");
    assert_eq!(sent[2]["expect"]["item_version"], json!(row.version));
}

/// The row a resume of everything answers, and none where nothing stands (DESIGN §7.1).
#[test]
fn a_resume_reads_the_row_of_what_stands() {
    let mut running: Value = serde_json::from_str(include_str!(
        "../../../orch-mock/scenarios/home_running.json"
    ))
    .unwrap();
    running["snapshot"]["contract_version"] = json!(CONTRACT_VERSION);
    let pause = json!({"item_id": "resume_pause:all", "version": 3, "kind": "resume_pause",
        "urgency": "decide_now", "level": "warn", "target": null,
        "title": {"key": "todo.resume_pause.title", "args": {}, "text_args": {}},
        "detail": null, "created_at": 1.0, "actions": []});
    let changed: Value = serde_json::from_str(include_str!(
        "../../../orch-mock/scenarios/home_repo_changed.json"
    ))
    .unwrap();
    let changed = &changed["snapshot"]["todo"]["decide_now"][0];
    let mut expected = Vec::new();
    for row in [None, Some(changed), Some(&pause)] {
        if let Some(row) = row {
            let rows = &mut running["snapshot"]["todo"]["decide_now"];
            rows.as_array_mut().unwrap().push(row.clone());
            // The pause comes first, whatever the order on the board is.
            let of = if row == changed {
                ("repo", Some("R1"))
            } else {
                ("all", None)
            };
            expected.insert(0, of);
        }
        let dir = installation();
        let server = listener(dir.path());
        let snapshot = &running["snapshot"];
        let found = thread::scope(|scope| {
            scope.spawn(|| answer(&server, 2, |_, _| snapshot.clone()));
            standing(dir.path()).unwrap()
        });
        let of = found.iter().map(|(params, _)| match params {
            ActionParams::Resume { scope, target } => (scope.as_str(), target.as_deref()),
            other => panic!("{other:?}"),
        });
        assert_eq!(of.collect::<Vec<_>>(), expected);
    }
}

#[test]
fn refusal_or_unreadable_reply_never_uses_offline_stop() {
    for greeting in [
        fixture::hello(),
        json!({"v":1,"id":"-","ok":false,"error":{"code":"denied","message":{"key":"error.denied"}}}),
        json!({"v":2,"id":"hello","ok":true,"result":{}}),
    ] {
        let is_denied = greeting["error"]["code"] == "denied";
        let dir = installation();
        let root = dir.path();
        let outcome = serve(
            root,
            greeting,
            |_| panic!("unexpected action"),
            || stop::request(root, || panic!("unexpected fallback"), || Ok(1.)),
        );
        if is_denied {
            assert!(matches!(outcome, Err(ClientError::AccessDenied)));
        } else {
            assert!(matches!(outcome, Err(ClientError::Protocol(_))));
        }
        assert!(!root.join("stop-request").exists());
    }
}

#[test]
fn a_wire_level_stop_refusal_is_final_even_after_an_operating_hello() {
    let dir = installation();
    let root = dir.path();
    let mut greeting = fixture::hello();
    greeting["result"]["level"] = json!("operate");
    let result = serve(
        root,
        greeting,
        |msg| {
            assert_eq!(msg["op"], "ux_act");
            json!({"v":1,"id":"act","ok":false,"error":{"code":"refused","message":{"key":"error.refused"}}})
        },
        || stop::request(root, || panic!("unexpected fallback"), || Ok(1.)),
    );
    assert!(matches!(result, Err(ClientError::Protocol(_))));
    assert!(!root.join("stop-request").exists());
}

/// §11.2: a manager left running before an update that changed the contract's major can still be
/// stopped, by its answer or by the file.
#[test]
fn a_full_stop_reaches_a_manager_of_another_contract_major() {
    for readable in [true, false] {
        let dir = installation();
        let root = dir.path();
        fs::write(root.join("orch.db"), b"").unwrap();
        let mut hello = fixture::hello();
        hello["result"]["contract_version"] = json!("999.9");
        hello["result"]["contract_match"] = json!(false);
        hello["result"]["level"] = json!("operate");
        let outcome = serve(
            root,
            hello.clone(),
            |msg| {
                assert_eq!(msg["op"], "ux_act");
                assert_eq!(msg["args"]["action"], "stop");
                let id = &msg["args"]["request_id"];
                let status = if readable { "accepted" } else { "later" };
                json!({"v":1,"id":"act","ok":true,"result":{"request_id":id,"status":status}})
            },
            || offline_stop(root),
        )
        .unwrap();
        assert_eq!(matches!(outcome, StopOutcome::Answered(_)), readable);
        assert_eq!(root.join("stop-request").exists(), !readable);

        // Anything else is not sent.
        fs::remove_file(human_socket(root)).unwrap();
        let card = ActionParams::Stop {
            scope: "card".into(),
            target: Some("C00001".into()),
        };
        let refused = serve(
            root,
            hello,
            |_| panic!("unexpected action"),
            || act(root, card, None),
        );
        assert!(matches!(refused, Err(ClientError::Incompatible)));
    }
}

#[test]
fn a_busy_manager_does_not_authorize_an_independent_database_read() {
    let dir = installation();
    let root = dir.path();
    let _db = store(root);
    let busy =
        json!({"v":1,"id":"-","ok":false,"error":{"code":"busy","message":{"key":"error.busy"}}});
    let result = serve(root, busy, |_| panic!("unexpected query"), || status(root));
    assert!(result.unwrap_err().is_busy());
}

#[test]
fn a_busy_hello_never_advances_to_goal_submission() {
    let dir = installation();
    let root = dir.path();
    let result = serve(
        root,
        refusal(&json!({"id":"-"}), "busy"),
        |_| panic!("unexpected request after busy"),
        || submit_goal(root, "R1", "sample"),
    );
    assert!(matches!(result, Err(GoalError::NotSent(e)) if e.is_busy()));
    assert!(!root.join("orch.db").exists());
}

#[test]
fn status_reports_server_errors_without_reading_a_local_database() {
    for (code, expected) in [
        ("too_large", ClientError::ResponseTooLarge),
        ("internal", ClientError::ServerInternal),
    ] {
        let dir = installation();
        let root = dir.path();
        let _db = store(root);
        let result = serve(
            root,
            fixture::hello(),
            |msg| {
                assert_eq!(msg["op"], "ux_query");
                assert_eq!(msg["args"]["name"], "snapshot");
                refusal(&msg, code)
            },
            || status(root),
        );
        assert_eq!(result.unwrap_err(), expected);
    }
}

fn refusal(msg: &Value, code: &str) -> Value {
    json!({"v":1,"id":msg["id"],"ok":false,"error":{
        "code":code,"message":{"key":format!("error.{code}"),"args":{"info":"private"}}
    }})
}

fn offline_stop(root: &Path) -> Result<StopOutcome, ClientError> {
    stop::request(root, || Ok(()), || Ok(42.))
}

#[test]
fn stop_keeps_the_checked_fallback_for_internal_failures_but_not_oversized_replies() {
    for (code, allowed) in [("internal", true), ("internal", false), ("too_large", true)] {
        let dir = installation();
        let root = dir.path();
        fs::write(root.join("orch.db"), b"").unwrap();
        let mut hello = fixture::hello();
        hello["result"]["level"] = json!("operate");
        let result = serve(
            root,
            hello,
            |msg| {
                assert_eq!(msg["op"], "ux_act");
                assert_eq!(msg["args"]["action"], "stop");
                refusal(&msg, code)
            },
            || {
                stop::request(
                    root,
                    || {
                        assert_eq!(code, "internal");
                        if allowed {
                            Ok(())
                        } else {
                            Err(ClientError::Protocol("denied".into()))
                        }
                    },
                    || Ok(42.),
                )
            },
        );
        let path = root.join("stop-request");
        match (code, allowed) {
            ("internal", true) => {
                assert!(matches!(result, Ok(StopOutcome::Requested)));
                assert_eq!(fs::read_to_string(&path).unwrap(), "stop 42\n");
            }
            ("internal", false) => assert!(matches!(result, Err(ClientError::Protocol(_)))),
            _ => assert!(matches!(result, Err(ClientError::ResponseTooLarge))),
        }
        assert_eq!(path.exists(), code == "internal" && allowed);
    }
}

#[test]
fn busy_or_offline_stop_checks_the_caller_then_preserves_one_private_file() {
    let dir = installation();
    let root = dir.path().join("new");
    let denied = stop::request(
        &root,
        || Err(ClientError::Protocol("denied".into())),
        || Ok(1.),
    );
    assert!(denied.is_err());
    // Without an installation there is nothing to stop, and the first manager must not find a
    // request.
    assert!(matches!(offline_stop(&root), Ok(StopOutcome::Nothing)));
    assert!(!root.exists());
    fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
    fs::write(root.join("orch.db"), b"").unwrap();
    assert!(matches!(offline_stop(&root), Ok(StopOutcome::Requested)));
    let file = root.join("stop-request");
    assert_eq!(file.metadata().unwrap().mode() & 0o777, 0o600);
    assert_eq!(root.metadata().unwrap().mode() & 0o777, 0o700);
    assert_eq!(fs::read_to_string(&file).unwrap(), "stop 42\n");
    fs::write(&file, b"pending").unwrap();
    let busy =
        json!({"v":1,"id":"-","ok":false,"error":{"code":"busy","message":{"key":"error.busy"}}});
    let outcome = serve(
        &root,
        busy,
        |_| panic!("unexpected action"),
        || offline_stop(&root),
    );
    assert!(matches!(outcome, Ok(StopOutcome::AlreadyRequested)));
    assert_eq!(fs::read(&file).unwrap(), b"pending");
}

#[test]
fn neither_path_follows_links_or_mistakes_a_collision_for_a_stop() {
    let dir = installation();
    let root = dir.path();
    let target = root.join("sentinel");
    fs::write(&target, b"unchanged").unwrap();
    for name in ["stop-request", "orch.db", "sockets"] {
        symlink(&target, root.join(name)).unwrap();
    }
    assert!(status(root).is_err());
    assert!(offline_stop(root).is_err());
    fs::remove_file(root.join("sockets")).unwrap();
    assert!(status(root).is_err());
    assert!(offline_stop(root).is_err());
    fs::remove_file(root.join("stop-request")).unwrap();
    fs::create_dir(root.join("stop-request")).unwrap();
    assert!(offline_stop(root).is_err());
    assert_eq!(fs::read(&target).unwrap(), b"unchanged");
}

fn operating() -> Value {
    let mut greeting = fixture::hello();
    greeting["result"]["level"] = json!("operate");
    greeting
}

/// `last` greets the connection of the action.
fn submit_in_folder(kind: &str, last: &Value) -> Result<String, GoalError> {
    let dir = installation();
    let server = listener(dir.path());
    thread::scope(|scope| {
        let task = scope.spawn(|| {
            // SocketClient handshakes on the opening socket and again for each RPC.
            let greet = |greeting: &Value| {
                let timeout = Duration::from_secs(3);
                socket::ready(&server, PollFlags::IN, Instant::now() + timeout).unwrap();
                let (conn, _) = server.accept().unwrap();
                conn.set_read_timeout(Some(timeout)).unwrap();
                conn.set_write_timeout(Some(timeout)).unwrap();
                let mut peer = BufReader::new(conn);
                assert_eq!(read(&mut peer)["op"], "ux_hello");
                writeln!(peer.get_mut(), "{greeting}").unwrap();
                peer
            };
            let connect = || greet(&operating());
            let mut opening = connect();
            let mut peer = connect();
            let query = read(&mut peer);
            assert_eq!(query["op"], "ux_query");
            assert_eq!(query["args"]["name"], "folder");
            let sent = Path::new(query["args"]["path"].as_str().unwrap());
            assert!(sent.is_absolute() && sent == std::env::current_dir().unwrap());
            let folder = json!({"v":1,"id":"folder","ok":true,"result":{
                "kind":kind,"path_display":".","manifests":[],"languages":[],
                "default_branch":(kind == "git").then_some("main"),
                "dirty_files":(kind == "git").then_some(0)
            }});
            writeln!(peer.get_mut(), "{folder}").unwrap();
            if kind != "git" {
                // Both existing connections must close without another request.
                assert_eq!(peer.read_line(&mut String::new()).unwrap(), 0);
                assert_eq!(opening.read_line(&mut String::new()).unwrap(), 0);
                return;
            }
            let mut peer = connect();
            assert_eq!(read(&mut peer)["args"], json!({"name":"snapshot"}));
            writeln!(peer.get_mut(), "{}", fixture::snapshot()).unwrap();
            let mut peer = greet(last);
            if last["ok"] == false {
                assert_eq!(peer.read_line(&mut String::new()).unwrap(), 0);
                return;
            }
            let request = read(&mut peer);
            assert_eq!(request["op"], "ux_act");
            let action: ActionRequest = serde_json::from_value(request["args"].clone()).unwrap();
            assert!(matches!(
                action.params,
                orch_contract::ActionParams::Phase0Start { .. }
            ));
            assert_eq!(action.target.unwrap().id, "R1");
            let answer = json!({"v":1,"id":"act","ok":true,"result":{
                "request_id":action.request_id,"status":"accepted",
                "result":{"kind":"goal","goal_id":"G1"},"effects":[]
            }});
            writeln!(peer.get_mut(), "{answer}").unwrap();
        });
        let result = submit_goal(dir.path(), "R1", "start a draft");
        task.join().unwrap();
        // After the synchronous call returns, no further RPC may be queued.
        server.set_nonblocking(true).unwrap();
        let error = server.accept().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        result
    })
}

#[test]
fn sentence_queries_the_absolute_folder_and_accepts_one_queued_goal() {
    assert_eq!(submit_in_folder("git", &operating()).unwrap(), "G1");
}

#[test]
fn a_sentence_whose_own_connection_is_refused_was_not_sent() {
    let result = submit_in_folder("git", &refusal(&json!({"id":"-"}), "busy"));
    assert!(matches!(result, Err(GoalError::NotSent(e)) if e.is_busy()));
}

#[test]
fn sentence_stops_before_snapshot_or_action_outside_git() {
    for kind in ["empty", "plain", "refused"] {
        let result = submit_in_folder(kind, &operating());
        assert!(matches!(
            result,
            Err(GoalError::NotSent(ClientError::Protocol(_)))
        ));
    }
}
