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

/// Run `cmd` with stdin, stdout and stderr on a new pseudo-terminal.
/// Returns the exit code, all it wrote, and the settings before and after.
fn on_a_terminal(mut cmd: Command) -> (Option<i32>, Vec<u8>, Settings, Settings) {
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
    // SAFETY: ptsname returns a NUL-terminated name for an unlocked master.
    let name = unsafe {
        let p = libc::ptsname(master.as_raw_fd());
        assert!(!p.is_null());
        std::ffi::CStr::from_ptr(p).to_str().unwrap().to_owned()
    };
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
        assert!(Instant::now() < deadline, "the command did not finish");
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
        assert!(
            String::from_utf8(written)
                .unwrap()
                .contains("orch 설치가 없습니다")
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
    assert!(
        String::from_utf8(written)
            .unwrap()
            .contains("전체 정지했습니다.")
    );
    assert!(!root.0.join("stop-request").exists());
}

#[test]
fn the_human_summary_uses_the_same_answer() {
    let root = Root::new();
    let server = manager(&root, "readonly", snapshot);
    let out = root.command(&["status"]).output().unwrap();
    server.join().unwrap();
    assert_eq!(out.status.code(), Some(0));
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.starts_with("관리 프로그램: 응답함, 엔진 running\n병합 1, "));
    assert!(text.ends_with("목표: 0\n지금 할 일: 0\n"));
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
    assert!(text.starts_with("관리 프로그램: 응답 없음(저장된 상태를 읽음), 엔진 "));
    assert!(text.ends_with("목표: 0\n지금 할 일: 0\n"));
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
