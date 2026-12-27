//! DESIGN §29 boundary test 2: `orch stop` and `orch status [--json]` reach
//! the manager through orch-client only. Run on a pseudo-terminal, they leave
//! its settings as they were, write no escape sequence and create nothing in
//! the installation.

use std::fs::{self, File};
use std::hash::{BuildHasher, RandomState};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use orch_contract::CONTRACT_VERSION;
use serde_json::{Value, json};

/// A message as the binary prints it in Korean, the language these tests run it in.
fn ko(key: &str, args: &[(&str, &str)]) -> String {
    let table: toml::Table = include_str!("../messages/ko.toml").parse().unwrap();
    let mut text = table[key].as_str().unwrap().to_owned();
    for (name, value) in args {
        text = text.replace(&format!("{{{name}}}"), value);
    }
    text
}

struct Root(PathBuf);

impl Root {
    fn new() -> Self {
        let id = RandomState::new().hash_one(());
        // Under /tmp: a socket path must stay short on macOS.
        let dir = Path::new("/tmp").join(format!("orch-light-{id:016x}"));
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        Self(dir.canonicalize().unwrap())
    }

    fn missing() -> Self {
        let root = Self::new();
        fs::remove_dir(&root.0).unwrap();
        root
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_orch"));
        cmd.env_clear()
            .env("ORCH_STATE_HOME", &self.0)
            .env("PATH", "/usr/bin:/bin")
            .env("LANG", "ko_KR.UTF-8")
            .args(args);
        cmd
    }

    fn entries(&self) -> Vec<PathBuf> {
        let mut all = Vec::new();
        let mut dirs = vec![self.0.clone()];
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path.clone());
                }
                all.push(path.strip_prefix(&self.0).unwrap().to_owned());
            }
        }
        all.sort();
        all
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A fake manager that answers one connection: the hello, then one request.
fn manager(root: &Root, level: &str, answer: fn(&Value) -> Value) -> thread::JoinHandle<Value> {
    let dir = root.0.join("sockets/human");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .unwrap();
    let server = UnixListener::bind(dir.join("orch.sock")).unwrap();
    let level = level.to_owned();
    server.set_nonblocking(true).unwrap();
    thread::spawn(move || {
        // A command that never connects must fail the test, not hang it.
        let deadline = Instant::now() + Duration::from_secs(20);
        let conn = loop {
            match server.accept() {
                Ok((conn, _)) => break conn,
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "the command never connected");
                    thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("{e}"),
            }
        };
        conn.set_nonblocking(false).unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut peer = BufReader::new(conn);
        let hello = read(&mut peer);
        assert_eq!(hello["op"], "ux_hello");
        let reply = json!({"v": 1, "id": hello["id"], "ok": true, "result": {
            "protocol": 1, "contract_version": CONTRACT_VERSION, "contract_match": true,
            "level": level, "reason": "test"}});
        writeln!(peer.get_mut(), "{reply}").unwrap();
        let request = read(&mut peer);
        let reply = json!({"v": 1, "id": request["id"], "ok": true, "result": answer(&request)});
        writeln!(peer.get_mut(), "{reply}").unwrap();
        request
    })
}

/// A fake manager that answers every connection until the test ends, and what it was asked. An
/// answer that is a string is the code of an error.
fn answering(
    root: &Root,
    level: &'static str,
    answer: impl FnMut(&Value) -> Value + Send + 'static,
) -> Arc<Mutex<Vec<Value>>> {
    let dir = root.0.join("sockets/human");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .unwrap();
    let server = UnixListener::bind(dir.join("orch.sock")).unwrap();
    let asked = Arc::new(Mutex::new(Vec::new()));
    let (seen, answer) = (Arc::clone(&asked), Arc::new(Mutex::new(answer)));
    thread::spawn(move || {
        for conn in server.incoming() {
            let (seen, answer) = (Arc::clone(&seen), Arc::clone(&answer));
            // The first connection stays open beside those of the queries.
            thread::spawn(move || {
                let mut peer = BufReader::new(conn.unwrap());
                let hello = read(&mut peer);
                let reply = json!({"v": 1, "id": hello["id"], "ok": true, "result": {
                    "protocol": 1, "contract_version": CONTRACT_VERSION, "contract_match": true,
                    "level": level, "reason": "test"}});
                writeln!(peer.get_mut(), "{reply}").unwrap();
                let mut line = String::new();
                if peer.read_line(&mut line).unwrap_or(0) == 0 {
                    return;
                }
                let request: Value = serde_json::from_str(&line).unwrap();
                let mut answer = answer.lock().unwrap();
                seen.lock().unwrap().push(request["args"].clone());
                let reply = match (*answer)(&request) {
                    Value::String(code) => json!({"v": 1, "id": request["id"], "ok": false,
                        "error": {"code": code, "message": {"key": format!("error.{code}")}}}),
                    result => json!({"v": 1, "id": request["id"], "ok": true, "result": result}),
                };
                // A test may end the command as soon as it has asked. That must not stop the
                // answers to the next one.
                let _ = writeln!(peer.get_mut(), "{reply}");
            });
        }
    });
    asked
}

fn scenario(text: &str) -> Value {
    let mut scenario: Value = serde_json::from_str(text).unwrap();
    let mut view = scenario["snapshot"].take();
    view["contract_version"] = json!(CONTRACT_VERSION);
    view
}

fn said(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).unwrap()
}

fn read(peer: &mut BufReader<UnixStream>) -> Value {
    let mut line = String::new();
    peer.read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}

fn snapshot(_: &Value) -> Value {
    json!({
        "contract_version": CONTRACT_VERSION, "run_id": "r", "seq": 3, "at": 42.0,
        "modes": {"run_mode": "foreground", "judge_diversity": "cross_vendor",
            "approval_default": "review_important", "locale": "ko",
            "onboarding_tier": 1, "human_reserve_pct": 20},
        "engine": {"state": "running", "run_id": "r", "started_at": 1.0,
            "heartbeat_age_s": 0.0, "lease": "held", "stops": [], "paused_reason": null},
        "orchestration": {"engine_version": "0.1.0", "run_mode": "foreground",
            "commander": {"state": "not_yet", "generation": null, "route": null,
                "model": null, "context_pct": null, "last_turn_at": null, "actions_pending": 0},
            "roles": [], "workers_by_model": [], "verify_share": {"target": 0.7, "actual": 0.64}},
        "counters": {"merged_today": 1, "running": 0, "judging": 0, "merge_queue": 0,
            "held": 0, "waiting_human": 0},
        "limits": [], "places": [], "goals": [], "cards": [],
        "todo": {"decide_now": [], "fyi": []},
        "phase0": [], "recovery": null, "banners": [], "unread_briefings": 0
    })
}

fn stopped(request: &Value) -> Value {
    json!({"request_id": request["args"]["request_id"], "status": "done"})
}

/// A done stop that also claims a result: §27.5 gives a stop none.
fn done_with_a_result(request: &Value) -> Value {
    json!({"request_id": request["args"]["request_id"], "status": "done",
        "result": {"kind": "goal", "goal_id": "G1"}})
}

/// An accepted stop with a challenge, which belongs to needs_confirm only.
fn accepted_with_a_challenge(request: &Value) -> Value {
    json!({"request_id": request["args"]["request_id"], "status": "accepted",
        "challenge": {"challenge_id": "c1", "op": "stop",
            "op_label": {"key": "todo.resume_all.title"}, "human_only": true,
            "expires_at": 9.0}})
}

/// The terminal settings a program could change: modes and control chars.
type Settings = (u64, u64, u64, u64, Vec<u8>);

// tcflag_t is u32 on Linux and u64 on macOS.
#[allow(clippy::useless_conversion)]
fn settings(fd: &File) -> Settings {
    let mut t = std::mem::MaybeUninit::<libc::termios>::uninit();
    // SAFETY: fd is an open terminal and t is written before it is read.
    let t = unsafe {
        assert_eq!(libc::tcgetattr(fd.as_raw_fd(), t.as_mut_ptr()), 0);
        t.assume_init()
    };
    (
        u64::from(t.c_iflag),
        u64::from(t.c_oflag),
        u64::from(t.c_cflag),
        u64::from(t.c_lflag),
        t.c_cc.to_vec(),
    )
}

/// Where `ptsname_r` is missing, `ptsname` answers in one buffer for the
/// whole process: hold this from the call until its name is copied, or a test
/// on another thread may overwrite it.
#[cfg(not(target_os = "linux"))]
static PTSNAME: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A new nonblocking pseudo-terminal master and the path of its slave.
fn open_pty() -> (File, String) {
    // SAFETY: plain libc calls on a descriptor this function owns.
    let master = unsafe {
        let fd = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
        assert!(fd >= 0);
        assert_eq!(libc::grantpt(fd), 0);
        assert_eq!(libc::unlockpt(fd), 0);
        let flags = libc::fcntl(fd, libc::F_GETFL);
        assert_eq!(libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK), 0);
        <File as std::os::fd::FromRawFd>::from_raw_fd(fd)
    };
    let name = slave_name(&master);
    (master, name)
}

/// The path of an unlocked master's slave. Linux writes it into this call's
/// own buffer (`ptsname_r`), so no other thread can change it.
#[cfg(target_os = "linux")]
fn slave_name(master: &File) -> String {
    let mut buf: [libc::c_char; 256] = [0; 256];
    // SAFETY: ptsname_r writes at most buf.len() bytes, the NUL included.
    let rc = unsafe { libc::ptsname_r(master.as_raw_fd(), buf.as_mut_ptr(), buf.len()) };
    assert_eq!(rc, 0);
    // SAFETY: on success the buffer holds a NUL-terminated name.
    let name = unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) };
    name.to_str().unwrap().to_owned()
}

/// The path of an unlocked master's slave, copied under [`PTSNAME`].
#[cfg(not(target_os = "linux"))]
fn slave_name(master: &File) -> String {
    let held = PTSNAME
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // SAFETY: ptsname returns a NUL-terminated name for an unlocked master,
    // copied before the lock that keeps other callers out is released.
    let name = unsafe {
        let p = libc::ptsname(master.as_raw_fd());
        assert!(!p.is_null());
        std::ffi::CStr::from_ptr(p).to_str().unwrap().to_owned()
    };
    drop(held);
    name
}

/// Run `cmd` with stdin, stdout and stderr on a new pseudo-terminal.
/// Returns the exit code, all it wrote, and the settings before and after.
fn on_a_terminal(cmd: Command) -> (Option<i32>, Vec<u8>, Settings, Settings) {
    typing(cmd, None)
}

/// The end of every question that Enter alone answers.
const ASKS: &str = "Enter, 아니면 q: ";

/// The exit code and the text of `cmd` for a person who answers its question with Enter.
fn agreeing(cmd: Command) -> (Option<i32>, String) {
    let (code, written, ..) = typing(cmd, Some("\r"));
    (code, said(written))
}

/// As [`on_a_terminal`], with `keys` typed once a question waits for them.
fn typing(mut cmd: Command, mut keys: Option<&str>) -> (Option<i32>, Vec<u8>, Settings, Settings) {
    let (master, name) = open_pty();
    let slave = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open(name)
        .unwrap();
    let before = settings(&slave);
    let mut child = cmd
        .stdin(Stdio::from(slave.try_clone().unwrap()))
        .stdout(Stdio::from(slave.try_clone().unwrap()))
        .stderr(Stdio::from(slave.try_clone().unwrap()))
        .spawn()
        .unwrap();
    let mut written = Vec::new();
    let drain = |written: &mut Vec<u8>| {
        let mut buf = [0_u8; 4096];
        loop {
            match (&master).read(&mut buf) {
                Ok(0) => break,
                Ok(n) => written.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                // Linux reports EIO once no process holds the other side.
                Err(e) if e.raw_os_error() == Some(libc::EIO) => break,
                Err(e) => panic!("{e}"),
            }
        }
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        drain(&mut written);
        if String::from_utf8_lossy(&written).ends_with(ASKS)
            && let Some(keys) = keys.take()
        {
            (&master).write_all(keys.as_bytes()).unwrap();
        }
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            // End and reap it before failing, so no orphan holds the terminal.
            let _ = child.kill();
            let _ = child.wait();
            panic!("the command did not finish");
        }
        thread::sleep(Duration::from_millis(10));
    };
    drain(&mut written);
    (status.code(), written, before, settings(&slave))
}

fn assert_plain(written: &[u8]) {
    assert!(!written.contains(&0x1b), "escape sequence written");
    assert!(std::str::from_utf8(written).is_ok());
}

#[test]
fn without_an_installation_status_is_four_and_creates_nothing() {
    for args in [&["status"][..], &["status", "--json"]] {
        let root = Root::missing();
        let (code, written, before, after) = on_a_terminal(root.command(args));
        assert_eq!(code, Some(4));
        assert_eq!(before, after);
        assert_plain(&written);
        assert_eq!(
            String::from_utf8(written).unwrap(),
            format!("{}\r\n", ko("status_not_installed", &[]))
        );
        assert!(!root.0.exists());
    }
}

#[test]
fn status_json_from_a_manager_on_a_terminal_leaves_it_as_it_was() {
    let root = Root::new();
    let server = manager(&root, "readonly", snapshot);
    let (code, written, before, after) = on_a_terminal(root.command(&["status", "--json"]));
    let request = server.join().unwrap();
    assert_eq!(request["op"], "ux_query");
    assert_eq!(request["args"], json!({"name": "snapshot"}));
    assert_eq!(code, Some(0));
    assert_eq!(before, after);
    assert_plain(&written);
    let doc: Value = serde_json::from_slice(written.trim_ascii()).unwrap();
    assert_eq!(doc["contract_version"], CONTRACT_VERSION);
    assert_eq!(doc["counters"]["merged_today"], 1);
    assert_eq!(
        root.entries(),
        [
            Path::new("sockets"),
            Path::new("sockets/human"),
            Path::new("sockets/human/orch.sock")
        ]
    );
}

#[test]
fn status_json_writes_one_document_and_nothing_else() {
    let root = Root::new();
    let server = manager(&root, "readonly", snapshot);
    let out = root.command(&["status", "--json"]).output().unwrap();
    server.join().unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stderr.is_empty());
    let text = String::from_utf8(out.stdout).unwrap();
    assert_eq!(text.matches('\n').count(), 1);
    let doc: Value = serde_json::from_str(&text).unwrap();
    let keys: Vec<&str> = doc
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        [
            "at",
            "contract_version",
            "counters",
            "engine",
            "goals",
            "limits",
            "modes",
            "todo"
        ]
    );
}

#[test]
fn stop_on_a_terminal_sends_one_stop_and_leaves_no_request_file() {
    let root = Root::new();
    let server = manager(&root, "stop_only", stopped);
    let (code, written, before, after) = on_a_terminal(root.command(&["stop"]));
    let request = server.join().unwrap();
    assert_eq!(request["op"], "ux_act");
    assert_eq!(
        request["args"]["params"],
        json!({"kind": "stop", "scope": "all", "target": null})
    );
    assert_eq!(code, Some(0));
    assert_eq!(before, after);
    assert_plain(&written);
    assert_eq!(
        String::from_utf8(written).unwrap(),
        format!("{}\r\n", ko("stop_done", &[]))
    );
    assert!(!root.0.join("stop-request").exists());
}

/// §11.2: one card, model or vendor, and the queue. Unlike a full stop none of these leaves a
/// request behind when no manager answers.
#[test]
fn a_part_of_the_work_is_stopped_and_resumed_by_its_option() {
    let offering = "agy.google_plan.default.high";
    let scoped = |kind: &str, scope: &str, target: &str| json!({"kind": kind, "scope": scope, "target": target});
    let all = |kind: &str| json!({"kind": kind, "scope": "all", "target": null});
    for (args, params, said) in [
        (
            &["stop", "--card", "C00012"][..],
            scoped("stop", "card", "C00012"),
            "act_stopped",
        ),
        (
            &["stop", "--offering", offering],
            scoped("stop", "offering", offering),
            "act_stopped",
        ),
        (
            &["stop", "--vendor", "openai"],
            scoped("stop", "vendor", "openai"),
            "act_stopped",
        ),
        (
            &["resume", "--vendor", "openai"],
            scoped("resume", "vendor", "openai"),
            "act_resumed",
        ),
        (&["pause"], all("pause"), "act_paused"),
        (&["resume"], all("resume"), "act_resumed_all"),
    ] {
        let root = Root::new();
        let gone = root.command(args).output().unwrap();
        assert_eq!(gone.status.code(), Some(3), "{args:?}");
        assert!(root.entries().is_empty(), "{args:?}");

        let server = manager(&root, "operate", stopped);
        let out = root.command(args).output().unwrap();
        let request = server.join().unwrap();
        assert_eq!(request["op"], "ux_act");
        assert_eq!(request["args"]["params"], params);
        assert_eq!(out.status.code(), Some(0), "{args:?}");
        let target = args.last().unwrap();
        assert_eq!(
            String::from_utf8(out.stdout).unwrap(),
            ko(said, &[("target", target)]) + "\n"
        );
    }
    for args in [
        &["stop", "now"][..],
        &["stop", "--card", "L1"],
        &["stop", "--vendor"],
        &["pause", "--vendor", "openai"],
        &["resume", "--card", "C00012", "C00013"],
    ] {
        let root = Root::new();
        let out = root.command(args).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}");
    }
}

/// A company goes by its name, its CLI's or its models', as in a sentence (§18.1). Another word
/// is refused with the names that are taken, and reaches no manager.
#[test]
fn a_company_is_named_as_people_name_it() {
    for (name, vendor) in [
        ("codex", "openai"),
        ("claude", "anthropic"),
        ("Gemini", "google"),
        ("agy", "google"),
    ] {
        let root = Root::new();
        let server = manager(&root, "operate", stopped);
        let out = root.command(&["stop", "--vendor", name]).output().unwrap();
        let request = server.join().unwrap();
        assert_eq!(request["args"]["params"]["target"], vendor);
        assert_eq!(out.status.code(), Some(0), "{name}");
    }
    let root = Root::new();
    let out = root
        .command(&["stop", "--vendor", "nobody"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(
        String::from_utf8(out.stderr).unwrap(),
        ko("act_unknown_vendor", &[("name", "nobody")]) + "\n"
    );
}

/// A resume that lifted nothing does not read as one that did.
#[test]
fn a_resume_of_what_was_not_stopped_says_so() {
    fn nothing(request: &Value) -> Value {
        json!({"request_id": request["args"]["request_id"], "status": "rejected",
            "error": {"code": "not_found", "message": {"key": "error.not_found"}}})
    }
    for (args, said) in [
        (
            &["resume", "--card", "C99999"][..],
            ko("act_not_stopped", &[("target", "C99999")]),
        ),
        (&["resume"], ko("act_nothing_stopped", &[])),
        (
            &["stop", "--card", "C99999"],
            ko("act_refused", &[("code", "not_found")]),
        ),
    ] {
        let root = Root::new();
        let server = manager(&root, "operate", nothing);
        let out = root.command(args).output().unwrap();
        server.join().unwrap();
        assert_eq!(out.status.code(), Some(1));
        assert_eq!(String::from_utf8(out.stderr).unwrap(), said + "\n");
    }
}

/// Lifting a full stop needs a person's own word (§27.5), which nobody can give here.
#[test]
fn a_full_stop_is_not_lifted_without_a_terminal() {
    fn asks(request: &Value) -> Value {
        json!({"request_id": request["args"]["request_id"], "status": "needs_confirm",
            "challenge": {"challenge_id": "c1", "op": "resume",
                "op_label": {"key": "todo.resume_all.title"}, "human_only": true,
                "expires_at": 9.0}})
    }
    let root = Root::new();
    let server = manager(&root, "operate", asks);
    let out = root.command(&["resume"]).output().unwrap();
    server.join().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        String::from_utf8(out.stderr).unwrap(),
        ko("say_no_terminal", &[]) + "\n"
    );
}

#[test]
fn a_stop_answer_that_contradicts_itself_is_exit_one_and_sent_once() {
    for answer in [done_with_a_result, accepted_with_a_challenge] {
        let root = Root::new();
        let server = manager(&root, "stop_only", answer);
        let out = root.command(&["stop"]).output().unwrap();
        let request = server.join().unwrap();
        assert_eq!(request["op"], "ux_act");
        assert_eq!(out.status.code(), Some(1));
        assert!(out.stdout.is_empty());
        assert_eq!(
            String::from_utf8(out.stderr).unwrap(),
            ko("stop_unclear", &[]) + "\n"
        );
        // One connection only: the fake answers once, so a retry would fail it.
        assert!(!root.0.join("stop-request").exists());
    }
}

#[test]
fn terminals_opened_at_once_keep_their_own_names() {
    let opened: Vec<(File, String)> = thread::scope(|s| {
        let handles: Vec<_> = (0..8).map(|_| s.spawn(open_pty)).collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let mut names: Vec<&str> = opened.iter().map(|(_, n)| n.as_str()).collect();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), opened.len());
    // Each name is its own master's slave: what is written there comes back here.
    for (i, (master, name)) in opened.iter().enumerate() {
        let mut slave = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY)
            .open(name)
            .unwrap();
        let mark = [b'a' + u8::try_from(i).unwrap()];
        slave.write_all(&mark).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut got = [0_u8; 1];
        loop {
            match (&*master).read(&mut got) {
                Ok(1) => break,
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "nothing came back on {name}");
                    thread::sleep(Duration::from_millis(10));
                }
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(got, mark, "{name}");
    }
}

#[test]
fn the_human_summary_uses_the_same_answer() {
    let root = Root::new();
    let server = manager(&root, "readonly", snapshot);
    let out = root.command(&["status"]).output().unwrap();
    server.join().unwrap();
    assert_eq!(out.status.code(), Some(0));
    let text = String::from_utf8(out.stdout).unwrap();
    let online = ko("summary_online", &[]);
    let first = ko(
        "summary_manager",
        &[("answer", &online), ("state", &ko("state_running", &[]))],
    );
    assert!(text.starts_with(&format!("{first}\n")), "{text}");
    assert!(text.ends_with(&empty_tail()), "{text}");
}

/// The summary's last lines with no goal and nothing to do.
fn empty_tail() -> String {
    format!(
        "\n{}\n{}\n",
        ko("summary_goals", &[("count", "0")]),
        ko("summary_todo", &[("count", "0")])
    )
}

#[test]
fn a_paused_queue_shows_in_the_summary_from_the_store() {
    let root = Root::new();
    let mut conn = orch_store::open(root.0.join("orch.db")).unwrap();
    orch_store::migrate(&mut conn).unwrap();
    conn.execute_batch("INSERT INTO kv(key, value, updated_at) VALUES ('paused', 'true', 1);")
        .unwrap();
    drop(conn);
    let out = root.command(&["status"]).output().unwrap();
    assert_eq!(out.status.code(), Some(3));
    let text = String::from_utf8(out.stdout).unwrap();
    let paused = ko("summary_paused", &[]);
    let line = ko("summary_stops", &[("stops", &paused)]);
    assert!(text.contains(&format!("\n{line}\n")), "{text}");
    let json = root.command(&["status", "--json"]).output().unwrap();
    let doc: Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(doc["engine"]["paused_reason"], "human");
    assert!(!text.contains("human"));
}

#[test]
fn without_a_manager_the_summary_says_it_read_the_store() {
    let root = Root::new();
    let mut conn = orch_store::open(root.0.join("orch.db")).unwrap();
    orch_store::migrate(&mut conn).unwrap();
    drop(conn);
    let before = root.entries();
    let out = root.command(&["status"]).output().unwrap();
    assert_eq!(out.status.code(), Some(3));
    let text = String::from_utf8(out.stdout).unwrap();
    let offline = ko("summary_offline", &[]);
    let first = ko("summary_manager", &[("answer", &offline), ("state", "")]);
    assert!(text.starts_with(&first), "{text}");
    assert!(text.ends_with(&empty_tail()), "{text}");
    // A reader of a WAL database opens SQLite's own -wal and -shm files.
    let after: Vec<_> = root
        .entries()
        .into_iter()
        .filter(|p| {
            !p.to_string_lossy().ends_with("-wal") && !p.to_string_lossy().ends_with("-shm")
        })
        .collect();
    assert_eq!(after, before);
}

#[test]
fn status_reads_a_version_3_database_without_modifying_it_and_refuses_v2_or_newer() {
    let root = Root::new();
    let db_path = root.0.join("orch.db");
    let mut conn = orch_store::open(&db_path).unwrap();
    assert_eq!(orch_store::migrate_to(&mut conn, 3).unwrap(), 3);
    conn.execute_batch("INSERT INTO kv(key, value, updated_at) VALUES ('paused', 'true', 1);")
        .unwrap();
    drop(conn);

    let json = root.command(&["status", "--json"]).output().unwrap();
    assert_eq!(json.status.code(), Some(3));
    let doc: Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(doc["engine"]["paused_reason"], "human");
    // Read-only status leaves the V3 database untouched and writes no backup.
    let ro = orch_store::open_read_only(&db_path).unwrap();
    assert_eq!(orch_store::user_version(&ro).unwrap(), 3);
    assert!(!root.0.join("orch.db.v3.bak").exists());
    drop(ro);

    // Schema 2 and schema > SCHEMA_VERSION are still rejected.
    for bad_version in [2u32, orch_store::SCHEMA_VERSION + 1] {
        let rw = orch_store::open(&db_path).unwrap();
        rw.pragma_update(None, "user_version", bad_version).unwrap();
        drop(rw);
        let out = root.command(&["status", "--json"]).output().unwrap();
        assert_eq!(out.status.code(), Some(1), "version {bad_version}");
    }
}

/// §32.2, U3: what is said before a status is read is in the system's language, English when that
/// is not known.
#[test]
fn a_command_speaks_the_language_of_the_system() {
    let en: toml::Table = include_str!("../messages/en.toml").parse().unwrap();
    let english = en["status_not_installed"].as_str().unwrap().to_owned();
    let root = Root::missing();
    for (lang, want) in [
        (Some("ko_KR.UTF-8"), ko("status_not_installed", &[])),
        (Some("en_US.UTF-8"), english.clone()),
        (Some("ja_JP.UTF-8"), english.clone()),
        (None, english),
    ] {
        let mut command = root.command(&["status"]);
        match lang {
            Some(lang) => command.env("LANG", lang),
            None => command.env_remove("LANG"),
        };
        let out = command.output().unwrap();
        assert_eq!(out.status.code(), Some(4), "{lang:?}");
        assert_eq!(String::from_utf8(out.stderr).unwrap(), want + "\n");
    }
}

/// §19.3: the goals as the screens have them, also for a script without a terminal, which may read
/// the snapshot and nothing else (§2.1).
#[test]
fn the_goals_are_listed_and_shown_with_their_cards() {
    let view = scenario(include_str!("../../orch-mock/scenarios/home_running.json"));
    let root = Root::new();
    let gone = root.command(&["goal", "list"]).output().unwrap();
    assert_eq!(gone.status.code(), Some(3));
    assert!(gone.stdout.is_empty() && root.entries().is_empty());

    let shown = view.clone();
    let asked = answering(&root, "readonly", move |_| shown.clone());
    let run = |args: &[&str]| {
        let out = root.command(args).output().unwrap();
        (out.status.code(), said(out.stdout), said(out.stderr))
    };
    let title = view["goals"][0]["title"]["text"].as_str().unwrap();
    let (code, text, _) = run(&["goal", "list"]);
    assert_eq!(code, Some(0));
    assert!(
        text.contains("G3 running") && text.contains(title),
        "{text}"
    );
    let (code, text, _) = run(&["goal", "list", "--json"]);
    let doc: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(code, Some(0));
    assert_eq!(
        doc,
        json!({"contract_version": CONTRACT_VERSION, "at": view["at"], "goals": view["goals"]})
    );
    let (code, text, _) = run(&["goal", "show", "G3"]);
    assert_eq!(code, Some(0));
    let cards = view["cards"].as_array().unwrap();
    assert_eq!(text.lines().count(), 1 + cards.len(), "{text}");
    let (_, text, _) = run(&["goal", "show", "G3", "--json"]);
    let doc: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(doc["goal"], view["goals"][0]);
    assert_eq!(doc["cards"].as_array().unwrap().len(), cards.len());
    let (code, text, why) = run(&["goal", "show", "G9", "--json"]);
    assert_eq!((code, text.as_str()), (Some(1), ""));
    assert_eq!(why, ko("goal_unknown", &[("goal", "G9")]) + "\n");

    let sent = asked.lock().unwrap().len();
    for args in [
        &["events"][..],
        &["log", "attempt", "A1"],
        &["goal", "cancel", "G3"],
    ] {
        let (code, text, _) = run(args);
        assert_eq!((code, text.as_str()), (Some(1), ""), "{args:?}");
    }
    // None of them was even asked for.
    assert_eq!(asked.lock().unwrap().len(), sent);
}

/// The snapshot counts the cards that it leaves out, and so does what is shown of a goal.
#[test]
fn a_goal_says_how_many_of_its_cards_are_not_listed() {
    let mut view = scenario(include_str!("../../orch-mock/scenarios/home_running.json"));
    let cards = view["cards"].as_array().unwrap();
    let merged = cards.iter().filter(|c| c["state"] == "merged").count();
    let count = cards.len();
    view["goals"][0]["cards_merged"] = json!(merged + 2);
    view["goals"][0]["cards_total"] = json!(count + 2 + 3);
    let root = Root::new();
    answering(&root, "readonly", move |_| view.clone());
    let out = root.command(&["goal", "show", "G3"]).output().unwrap();
    let left_out = ko("goal_left_out", &[("merged", "2"), ("cancelled", "3")]);
    let text = said(out.stdout);
    assert_eq!(text.lines().count(), 1 + count + 1, "{text}");
    assert_eq!(text.lines().last(), Some(&*left_out));
}

/// §27.5: what needs a person's word is asked for and then not done where nobody can give it.
#[test]
fn what_a_person_confirms_is_not_done_without_a_terminal() {
    let review = scenario(include_str!(
        "../../orch-mock/scenarios/control_apply_review.json"
    ));
    let row = review["todo"]["decide_now"][0].clone();
    for (args, params) in [
        (
            &["goal", "cancel", "G3"][..],
            json!({"kind": "goal_cancel", "goal_id": "G3"}),
        ),
        (
            &["offering", "enable", "agy-b"],
            json!({"kind": "offering_enable", "offering_id": "agy-b"}),
        ),
        (
            &["offering", "disable", "agy-b"],
            json!({"kind": "offering_disable", "offering_id": "agy-b"}),
        ),
        (
            &["policy", "apply"],
            json!({"kind": "control_apply", "plan_hash": row["control_apply"]["plan_hash"]}),
        ),
    ] {
        let root = Root::new();
        let view = review.clone();
        let asked = answering(&root, "operate", move |request| {
            if request["op"] == "ux_query" {
                return view.clone();
            }
            json!({"request_id": request["args"]["request_id"], "status": "needs_confirm",
                "challenge": {"challenge_id": "c1", "op": request["args"]["action"],
                    "op_label": {"key": "action.control_apply.label"}, "human_only": true,
                    "expires_at": 9.0}})
        });
        let out = root.command(args).output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        assert!(out.stdout.is_empty());
        assert_eq!(said(out.stderr), ko("say_no_terminal", &[]) + "\n");
        let asked = asked.lock().unwrap();
        let acts: Vec<_> = asked.iter().filter(|a| a["params"].is_object()).collect();
        assert_eq!(acts.len(), 1, "{args:?}");
        assert_eq!(acts[0]["params"], params);
        // It answers the changes that were read, so others make it stale.
        if args[0] == "policy" {
            assert_eq!(acts[0]["item_id"], row["item_id"]);
            assert_eq!(acts[0]["expect"]["item_version"], row["version"]);
        }
    }
}

/// §27.5: a yes to one question is no yes to another, so an answer that asks about something else
/// is not put to the person.
#[test]
fn a_question_about_something_else_is_not_asked() {
    let question = |op: &str, id: &str| {
        json!({"challenge_id": id, "op": op, "op_label": {"key": "action.control_apply.label"},
            "human_only": true, "expires_at": 9.0})
    };
    let right = question("goal_cancel", "c1");
    let error = json!({"code": "conflict", "message": {"key": "error.denied"}});
    for (challenge, error, result) in [
        (question("offering_disable", "c1"), None, None),
        (question("confirm", "c1"), None, None),
        (question("goal_cancel", " "), None, None),
        (right.clone(), Some(error), None),
        (right, None, Some(json!({"kind": "goal", "goal_id": "G3"}))),
    ] {
        let root = Root::new();
        let asked = answering(&root, "operate", move |request| {
            json!({"request_id": request["args"]["request_id"], "status": "needs_confirm",
                "challenge": challenge, "error": error, "result": result})
        });
        let (code, written, ..) = on_a_terminal(root.command(&["goal", "cancel", "G3"]));
        assert_eq!(said(written), ko("act_unclear", &[]) + "\r\n");
        assert_eq!(code, Some(1));
        // The cancel alone, and no confirm.
        let asked = asked.lock().unwrap();
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0]["action"], "goal_cancel");
    }
}

/// A manager's side of an action that needs a person's word: it asks, and does it once confirmed.
fn confirming(request: &Value) -> Value {
    let (id, action) = (&request["args"]["request_id"], &request["args"]["action"]);
    if action == "confirm" {
        return json!({"request_id": id, "status": "done"});
    }
    json!({"request_id": id, "status": "needs_confirm",
        "challenge": {"challenge_id": "c1", "op": action,
            "op_label": {"key": "action.control_apply.label"}, "human_only": true,
            "expires_at": 9.0}})
}

/// A route named by an alias of 64 characters, the longest that `aliases.toml` takes, which ends
/// in `last`.
fn long_route(last: char) -> String {
    format!("claude.claude_plan.{}{last}.high", "a".repeat(63))
}

/// §27.5: the yes is for one route, so the question has all of its name. Two long names can
/// differ in their last letter alone.
#[test]
fn a_long_route_is_named_whole_before_and_after_the_yes() {
    for (verb, last) in [
        ("enable", 'x'),
        ("enable", 'y'),
        ("disable", 'x'),
        ("disable", 'y'),
    ] {
        let id = long_route(last);
        let root = Root::new();
        let asked = answering(&root, "operate", confirming);
        let (code, text) = agreeing(root.command(&["offering", verb, &id]));
        let target = [("target", &*id)];
        assert!(
            text.contains(&ko(&format!("act_ask_{verb}"), &target)),
            "{text}"
        );
        assert!(
            text.contains(&ko(&format!("act_{verb}d"), &target)),
            "{text}"
        );
        assert_eq!(code, Some(0));
        let asked = asked.lock().unwrap();
        assert_eq!(asked.len(), 2);
        let params = json!({"kind": format!("offering_{verb}"), "offering_id": id});
        assert_eq!(asked[0]["params"], params);
        assert_eq!(asked[1]["params"]["challenge_id"], "c1");
    }
}

/// So does a sentence, and the answer to a stop or a resume that asks nothing.
#[test]
fn a_long_route_is_named_whole_by_a_stop_and_a_resume() {
    let id = long_route('x');
    let target = [("target", &*id)];
    for (verb, said_of_it) in [("stop", "act_stopped"), ("resume", "act_resumed")] {
        let root = Root::new();
        answering(&root, "operate", stopped);
        let out = root.command(&[verb, "--offering", &id]).output().unwrap();
        assert_eq!(said(out.stdout), ko(said_of_it, &target) + "\n");
    }
    let root = Root::new();
    answering(&root, "operate", |request| {
        json!({"request_id": request["args"]["request_id"], "status": "rejected",
            "error": {"code": "not_found", "message": {"key": "error.not_found"}}})
    });
    let out = root
        .command(&["resume", "--offering", &id])
        .output()
        .unwrap();
    assert_eq!(said(out.stderr), ko("act_not_stopped", &target) + "\n");

    let root = Root::new();
    answering(&root, "operate", stopped);
    let (code, text) = agreeing(root.command(&[&format!("stop {id}")]));
    assert!(text.contains(&ko("act_ask_stop", &target)), "{text}");
    assert!(text.contains(&ko("act_stopped", &target)), "{text}");
    assert_eq!(code, Some(0));
}

/// A name that a terminal would act on or hide is not asked about, and nothing is sent.
#[test]
fn what_cannot_be_named_is_not_asked_about_or_sent() {
    for part in ["a\nb", "\u{1b}[2J", "a\u{200b}b", "a b"] {
        let id = format!("claude.claude_plan.{part}.high");
        for args in [
            ["offering", "enable", &id],
            ["offering", "disable", &id],
            ["stop", "--offering", &id],
            ["resume", "--offering", &id],
        ] {
            let root = Root::new();
            let asked = answering(&root, "operate", confirming);
            let (code, text) = agreeing(root.command(&args));
            assert_eq!(text, ko("act_unnamed", &[]) + "\r\n", "{args:?}");
            assert_eq!(code, Some(1));
            assert!(asked.lock().unwrap().is_empty(), "{args:?}");
        }
    }
}

/// §18.1: the hold of a card is lifted on the route of the question, which the manager named.
#[test]
fn a_hold_is_lifted_only_on_a_route_that_can_be_named() {
    let blocked = include_str!("../../orch-mock/scenarios/hold_blocked.json");
    let doc: Value = serde_json::from_str(blocked).unwrap();
    let held = |field: &str, id: &str| {
        let steps = doc["script"].as_array().unwrap().iter();
        let mut found = steps.map(|s| &s["event"][field]);
        found.rfind(|v| v[id].is_string()).unwrap().clone()
    };
    let mut view = scenario(blocked);
    view["cards"] = json!([held("card", "card_id")]);
    view["todo"]["decide_now"] = json!([held("item", "item_id")]);
    for (route, whole) in [
        (long_route('x'), true),
        ("claude.claude_plan.\u{1b}[2J.high".to_owned(), false),
    ] {
        let mut diagnosis = doc["queries"]["diagnosis"].clone();
        diagnosis["recommended_route"]["offering_id"] = json!(route);
        let view = view.clone();
        let root = Root::new();
        let asked = answering(
            &root,
            "operate",
            move |request| match request["args"]["name"].as_str() {
                Some("snapshot") => view.clone(),
                Some(_) => diagnosis.clone(),
                None => confirming(request),
            },
        );
        let (code, text) = agreeing(root.command(&["release C00012"]));
        let asked = asked.lock().unwrap();
        let sent = asked.iter().filter(|a| a["params"].is_object()).count();
        if whole {
            let args = [("target", "C00012"), ("route", &*route)];
            assert!(text.contains(&ko("act_ask_release", &args)), "{text}");
            assert!(text.contains(&ko("act_released", &args)), "{text}");
            assert_eq!((code, sent), (Some(0), 2));
        } else {
            assert_eq!(text, ko("act_unnamed", &[]) + "\r\n");
            assert_eq!((code, sent), (Some(1), 0));
        }
    }
}

/// §27.4: the row names every kind of change, and its detail only the first files of a long list
/// or none. The yes takes the repository as it is, so the question has the kinds.
#[test]
fn the_question_about_a_changed_repository_names_every_kind_of_change() {
    let names = json!({"text": "config; hooks: pre-commit", "origin": "worker", "tainted": true,
        "truncated": true});
    for detail in [json!(null), names] {
        let changed = include_str!("../../orch-mock/scenarios/home_repo_changed.json");
        let mut view = scenario(changed);
        let rows = view["todo"]["decide_now"].as_array_mut().unwrap();
        let row = rows.iter_mut().find(|r| r["repo_changes"].is_array());
        row.unwrap()["detail"] = detail.clone();
        let root = Root::new();
        answering(&root, "operate", move |request| {
            let args = &request["args"];
            if request["op"] == "ux_query" {
                view.clone()
            } else if args["params"]["scope"] == "all" {
                json!({"request_id": args["request_id"], "status": "rejected",
                    "error": {"code": "not_found", "message": {"key": "error.not_found"}}})
            } else {
                confirming(request)
            }
        });
        let (code, text) = agreeing(root.command(&["resume"]));
        for kind in ["저장소 설정이 바뀜", "Git 훅이 바뀜"] {
            assert!(text.contains(kind), "{text}");
        }
        let cut = text.contains("hooks: pre-commit\u{2026}");
        assert_eq!(cut, detail.is_object(), "{text}");
        assert!(
            text.contains(&ko("act_ask_resume", &[("target", "R1")])),
            "{text}"
        );
        assert_eq!(code, Some(0));
    }
}

/// A mistyped word is only shown again, so it may be cut, but not without a sign.
#[test]
fn a_long_mistyped_word_is_marked_where_it_is_cut() {
    let word = "x".repeat(41);
    let cut = "x".repeat(40) + "\u{2026}";
    let root = Root::new();
    for (args, text) in [
        (&[&*word][..], ko("say_unknown", &[("word", &cut)])),
        (
            &["stop", "--vendor", &word],
            ko("act_unknown_vendor", &[("name", &cut)]),
        ),
    ] {
        let out = root.command(args).output().unwrap();
        assert_eq!(out.status.code(), Some(2));
        assert_eq!(said(out.stderr), text + "\n");
    }
}

#[test]
fn the_changed_settings_files_are_shown_with_what_is_wrong_in_them() {
    let review = scenario(include_str!(
        "../../orch-mock/scenarios/control_apply_review.json"
    ));
    let changes = review["todo"]["decide_now"][0]["detail"]["text"].clone();
    let refused = scenario(include_str!(
        "../../orch-mock/scenarios/control_apply_refused.json"
    ));
    for (view, code, words) in [
        (review, 0, vec![changes.as_str().unwrap()]),
        (
            refused,
            1,
            vec!["quota.human_reserve_pct", "roles.build.first"],
        ),
        (snapshot(&json!({})), 0, vec![&*ko("policy_same", &[])]),
    ] {
        let root = Root::new();
        answering(&root, "readonly", move |_| view.clone());
        let out = root.command(&["policy", "diff"]).output().unwrap();
        assert_eq!(out.status.code(), Some(code));
        let text = said(out.stdout) + &said(out.stderr);
        assert!(words.iter().all(|word| text.contains(word)), "{text}");
    }
}

/// §27.4: a manager of another version sends the changes without the hash that applies them.
#[test]
fn changes_without_a_plan_are_shown_and_not_applied() {
    let view = scenario(include_str!(
        "../../orch-mock/scenarios/control_apply_old_engine.json"
    ));
    let row = view["todo"]["decide_now"][0].clone();
    assert!(row["control_apply"].is_null());
    let root = Root::new();
    let asked = answering(&root, "operate", move |_| view.clone());
    let out = root.command(&["policy", "diff"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    let changes = row["detail"]["text"].as_str().unwrap();
    assert!(said(out.stdout).starts_with(changes));
    let out = root.command(&["policy", "apply"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(said(out.stderr), ko("policy_no_plan", &[]) + "\n");
    let asked = asked.lock().unwrap();
    assert!(asked.iter().all(|args| args["params"].is_null()));
}

/// §27.1: a row holds only the first of a long change, which may end in a value that a person has
/// to see. Without the files that it was made from, no more of it can be shown.
#[test]
fn a_change_that_is_not_shown_whole_is_not_applied() {
    let mut view = scenario(include_str!(
        "../../orch-mock/scenarios/control_apply_review.json"
    ));
    view["todo"]["decide_now"][0]["detail"]["truncated"] = json!(true);
    let changes = view["todo"]["decide_now"][0]["detail"]["text"].clone();
    let root = Root::new();
    let asked = answering(&root, "operate", move |_| view.clone());
    let out = root.command(&["policy", "diff"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    let shown = format!("{}\u{2026}\n", changes.as_str().unwrap());
    assert_eq!(said(out.stdout), shown);
    let out = root.command(&["policy", "apply"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert_eq!(said(out.stderr), ko("policy_cut", &[]) + "\n");
    let asked = asked.lock().unwrap();
    assert!(asked.iter().all(|args| args["params"].is_null()));
}

/// The log of `count` events, a page at a time as the engine gives it.
fn event_page(count: i64, args: &Value) -> Value {
    let end = args["before"].as_i64().unwrap_or(count + 1);
    let start = (end - 100).max(1);
    let rows: Vec<Value> = (start..end)
        .map(|n| {
            json!({"n": n, "at": 1.5, "kind": "goal_state", "level": "info",
                "targets": [{"kind": "G", "id": "G1"}],
                "text": {"text": format!("state: {n}"), "origin": "worker", "tainted": true,
                    "truncated": false}})
        })
        .collect();
    json!({"rows": rows, "before": (start > 1).then_some(start)})
}

/// A manager with no room for the first look has not shown that the log is empty.
#[test]
fn events_followed_from_a_busy_manager_start_at_the_newest_page() {
    let root = Root::new();
    let mut first = true;
    answering(&root, "operate", move |request| {
        if std::mem::take(&mut first) {
            return json!("busy");
        }
        event_page(370, &request["args"])
    });
    let mut orch = root
        .command(&["events", "-f", "--json"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(orch.stdout.take().unwrap()).lines();
    let row: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
    orch.kill().unwrap();
    orch.wait().unwrap();
    assert_eq!(row["n"], 271);
}

/// `orch events -f | head -1` ends, also when nothing new comes.
#[test]
fn following_events_ends_once_nobody_reads_them() {
    let root = Root::new();
    answering(&root, "operate", |request| event_page(1, &request["args"]));
    let mut orch = root
        .command(&["events", "-f"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut pipe = BufReader::new(orch.stdout.take().unwrap());
    pipe.read_line(&mut String::new()).unwrap();
    drop(pipe);
    let deadline = Instant::now() + Duration::from_secs(20);
    let ended = loop {
        let ended = orch.try_wait().unwrap();
        if ended.is_some() || Instant::now() >= deadline {
            break ended;
        }
        thread::sleep(Duration::from_millis(50));
    };
    let _ = orch.kill();
    orch.wait().unwrap();
    assert_eq!(ended.and_then(|status| status.code()), Some(0));
}

/// More events than one page between two looks are each printed once, in order.
#[test]
fn followed_events_come_once_each_and_in_order() {
    let root = Root::new();
    let mut looks = 0;
    let asked = answering(&root, "operate", move |request| {
        let args = &request["args"];
        looks += i64::from(args["before"].is_null());
        event_page(if looks == 1 { 120 } else { 370 }, args)
    });
    let mut orch = root
        .command(&["events", "-f", "--level", "warn", "--json"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(orch.stdout.take().unwrap()).lines();
    // The newest page, then all that came since.
    for n in 21..=370 {
        let row: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
        assert_eq!(row["n"], n);
    }
    // A look without anything new prints nothing again.
    let looks = || {
        let asked = asked.lock().unwrap();
        assert!(asked.iter().all(|args| args["level"] == "warn"));
        asked.iter().filter(|args| args["before"].is_null()).count()
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    while looks() < 4 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
    }
    orch.kill().unwrap();
    orch.wait().unwrap();
    assert!(looks() >= 4 && lines.next().is_none());

    let out = root.command(&["events"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    let text = said(out.stdout);
    assert_eq!(text.lines().count(), 100);
    assert!(
        text.ends_with("  info  goal_state  G1 state: 370\n"),
        "{text}"
    );
}

/// An answer that is not the page before the place asked for would be printed twice, or be asked
/// for without end.
#[test]
fn followed_events_end_at_a_page_of_another_place() {
    let root = Root::new();
    let mut looks = 0;
    answering(&root, "operate", move |request| {
        looks += 1;
        // The newest page whatever is asked for.
        event_page(
            if looks == 1 { 1 } else { 370 },
            &json!({"level": request["args"]["level"]}),
        )
    });
    let (code, written, ..) = on_a_terminal(root.command(&["events", "-f"]));
    assert_eq!(code, Some(1));
    let text = said(written);
    assert_eq!(text.lines().count(), 2, "{text}");
    assert!(text.ends_with(&(ko("read_at_terminal", &[]) + "\r\n")));
}

#[test]
fn the_log_of_an_attempt_is_printed_whole_or_not_at_all() {
    let root = Root::new();
    answering(&root, "operate", |request| {
        let page = &request["args"]["page"];
        if request["args"]["attempt_id"] != "A7" {
            return json!("not_found");
        }
        json!({"attempt_id": "A7", "page": page, "pages": 2, "lines": [
            {"text": format!("line {page}"), "origin": "worker", "tainted": true,
                "truncated": false}]})
    });
    let out = root.command(&["log", "attempt", "A7"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(said(out.stdout), "line 0\nline 1\n");
    let out = root.command(&["log", "attempt", "A8"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        said(out.stderr),
        ko("log_gone", &[("attempt", "A8")]) + "\n"
    );
}

/// §27.10: a page of another attempt, another page and a line that no worker wrote are no part of
/// the log that was asked for.
#[test]
fn a_log_with_something_else_in_it_is_not_printed() {
    let engine = json!([{"text": "state", "origin": "engine", "tainted": false,
        "truncated": false}]);
    for (at, field, wrong) in [
        (0, "attempt_id", json!("A8")),
        (1, "attempt_id", json!("A8")),
        (1, "page", json!(0)),
        (1, "pages", json!(1)),
        (1, "lines", engine),
    ] {
        let root = Root::new();
        let asked = format!("{field} of page {at}");
        answering(&root, "operate", move |request| {
            let page = &request["args"]["page"];
            let mut log = json!({"attempt_id": "A7", "page": page, "pages": 2, "lines": [
                {"text": format!("line {page}"), "origin": "worker", "tainted": true,
                    "truncated": false}]});
            if page == at {
                log[field] = wrong.clone();
            }
            log
        });
        let out = root.command(&["log", "attempt", "A7"]).output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{asked}");
        assert_eq!(said(out.stdout), "", "{asked}");
        assert_eq!(said(out.stderr), ko("read_at_terminal", &[]) + "\n");
    }
}

/// The first word of a command makes no sentence: its other forms, and the commands of §19.3
/// that are not there yet, are mistakes.
#[test]
fn another_form_of_a_command_is_a_mistake() {
    for args in [
        &["goal"][..],
        &["goal", "list", "all"],
        &["goal", "show", "C00001"],
        &["events", "--level", "loud"],
        &["events", "--level"],
        &["log", "commander"],
        &["policy", "undo"],
        &["offering", "disable"],
        &["card", "add", "G1", "--file", "cards.json"],
        &["resolve-unknown", "A1"],
    ] {
        let root = Root::new();
        let out = root.command(args).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert_eq!(
            said(out.stderr),
            ko("script_form", &[("word", args[0])]) + "\n"
        );
    }
}
