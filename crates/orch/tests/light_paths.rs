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
fn on_a_terminal(mut cmd: Command) -> (Option<i32>, Vec<u8>, Settings, Settings) {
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
        &[("answer", &online), ("state", "running")],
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
            String::from_utf8(out.stderr).unwrap(),
            ko("script_form", &[("word", args[0])]) + "\n"
        );
    }
}
