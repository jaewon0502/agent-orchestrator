//! `orch cred add <kind>` (DESIGN.md §19.3, §23.1): at the person's own terminal, the login
//! of a CLI, or the hidden input of a key, a token or the webhook address. The screen runs it
//! too, while it steps aside (§26.13). Nothing here reads a login or prints a value.

use std::ffi::OsStr;
use std::io;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use orch::probe::Probe;
use orch_adapter_agy::AgyAdapter;
use orch_adapter_codex::{CodexAdapter, LoginLease};
use orch_client::{EngineClient as _, SocketClient, human_socket};
use orch_contract::{ActionKind, ActionParams, ActionRequest, ActionResult, Expect, LoginState};
use orch_engine::manager::ports::Clock as _;
use orch_engine::manager::turn::{Seat, google_seats};
use orch_engine::manager::{pinned, runtime};
use orch_engine::platform::secrets::{self, NotKept, Secrets};
use orch_engine::platform::{System, setup_file};

use crate::entry::{Place, agent_above, at_terminal, refuse, request_id, tell};
use crate::light::{DEFAULT_LOCALE as L, Msg, Reply, line};

/// How long a home in use is waited for: a turn's own check of it is short.
const HOME_WAIT: Duration = Duration::from_secs(5);

pub(crate) fn add(place: &Place, kind: &str) -> Reply {
    if !at_terminal() {
        return refuse(Msg::SayNoTerminal, &[]);
    }
    if agent_above() {
        return refuse(Msg::CredAgentCli, &[]);
    }
    if !place.paths.db().exists() {
        return refuse(Msg::SayNotReady, &[]);
    }
    let named = [("kind", kind)];
    if secrets::KINDS.contains(&kind) {
        for note in notes(kind) {
            tell(note, &[]);
        }
        tell(Msg::CredValue, &named);
        let commands = Arc::new(System);
        let mut store = Secrets::with_backend(secrets::backend(), &place.paths, commands);
        let now = runtime::WallClock.now();
        return match store.ask(kind) {
            Ok(()) if setup_file::record_credential(&place.paths, kind, now).is_ok() => {
                Reply::out(0, line(L, Msg::CredStored, &named))
            }
            Err(NotKept::TooLong) => refuse(Msg::CredTooLong, &named),
            _ => refuse(Msg::CredNotStored, &named),
        };
    }
    let started = match kind {
        "claude" => run(place.find("claude"), &["auth", "login"], &[]),
        "agy" => agy(place),
        "codex" => codex(place),
        _ => return refuse(Msg::CredUnknown, &[("kinds", &kinds())]),
    };
    match started {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return refuse(Msg::CredNoCli, &[("harness", kind)]);
        }
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
            return refuse(Msg::CredHomeBusy, &[("harness", kind)]);
        }
        Err(_) => return refuse(Msg::CredHome, &[("harness", kind)]),
    }
    // The CLI's own exit says little: agy is left with Ctrl+C. The free check decides.
    let msg = match recheck(&place.paths.root, kind) {
        Some(LoginState::Ok) => Msg::CredLoggedIn,
        Some(LoginState::Missing) => return refuse(Msg::CredNoLogin, &[("harness", kind)]),
        _ => Msg::CredUnchecked,
    };
    Reply::out(0, line(L, msg, &[("harness", kind)]))
}

/// What a person should know before giving the value: no route uses an API key yet (§4.5), and
/// Google may learn from what a key of its free tier sends (`U18`).
fn notes(kind: &str) -> Vec<Msg> {
    let mut notes = Vec::new();
    if kind.ends_with("-api") {
        notes.push(Msg::CredKeptOnly);
    }
    if kind == "gemini-api" {
        notes.push(Msg::CredFreeTier);
    }
    notes
}

/// What can follow `orch cred add`.
fn kinds() -> String {
    let mut all = vec!["claude", "agy", "codex"];
    all.extend(secrets::KINDS);
    all.join(", ")
}

/// Every login home of agy in turn, each held so that no turn runs in it meanwhile. A person
/// closes one that is logged in already with Ctrl+C.
fn agy(place: &Place) -> io::Result<()> {
    let paths = &place.paths;
    let exe = pinned::resolve(paths, &AgyAdapter)
        .ok()
        .or(place.find("agy"));
    let quiet: Vec<(&str, &OsStr)> = pinned::no_update_env(&AgyAdapter)
        .iter()
        .map(|(k, v)| (*k, OsStr::new(v)))
        .collect();
    for n in 1..=google_seats(paths).unwrap_or(1) {
        let home = home(&paths.root.join("agy-homes"), n)?;
        let _seat = held(|| match Seat::acquire(paths, n) {
            Ok(Some(seat)) => Ok(Some(seat)),
            Ok(None) => Ok(None),
            Err(_) => Err(io::ErrorKind::PermissionDenied.into()),
        })?;
        let env = [&quiet[..], &[("HOME", home.as_os_str())]].concat();
        run(exe.clone(), &[], &env)?;
    }
    Ok(())
}

/// The managed Codex homes that are there, or a first one.
fn codex(place: &Place) -> io::Result<()> {
    let paths = &place.paths;
    let exe = pinned::resolve(paths, &CodexAdapter)
        .ok()
        .or(place.find("codex"));
    let mut homes = runtime::codex_homes(paths).unwrap_or_default();
    if homes.is_empty() {
        homes.push(home(&paths.root.join("codex-homes"), 1)?);
    }
    for home in homes {
        let meta = home.symlink_metadata()?;
        let _lease = held(
            || match LoginLease::try_reserve(&home, (meta.dev(), meta.ino())) {
                Ok(lease) => Ok(Some(lease)),
                Err(orch_adapter_codex::Failure::HomeBusy) => Ok(None),
                Err(_) => Err(io::ErrorKind::PermissionDenied.into()),
            },
        )?;
        run(exe.clone(), &["login"], &[("CODEX_HOME", home.as_os_str())])?;
    }
    Ok(())
}

/// Folder `n` of `parent`, made private with it when they are missing.
fn home(parent: &Path, n: u8) -> io::Result<PathBuf> {
    let home = parent.join(n.to_string());
    for dir in [parent, &home] {
        match std::fs::DirBuilder::new().mode(0o700).create(dir) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
            _ => {}
        }
    }
    Ok(home)
}

fn held<T>(mut take: impl FnMut() -> io::Result<Option<T>>) -> io::Result<T> {
    let end = std::time::Instant::now() + HOME_WAIT;
    loop {
        if let Some(held) = take()? {
            return Ok(held);
        }
        if std::time::Instant::now() >= end {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Runs a CLI's login at this terminal. A Ctrl+C there is the CLI's: this process waits on.
fn run(exe: Option<PathBuf>, args: &[&str], env: &[(&str, &OsStr)]) -> io::Result<()> {
    extern "C" fn stay(_: libc::c_int) {}
    let exe = exe.ok_or(io::ErrorKind::NotFound)?;
    let handler = stay as extern "C" fn(libc::c_int) as libc::sighandler_t;
    // SAFETY: the handler does nothing. A handler, not SIG_IGN, is back to the default in the
    // CLI that is started.
    let before = unsafe { libc::signal(libc::SIGINT, handler) };
    let ran = Command::new(exe)
        .args(args)
        .envs(env.iter().copied())
        .status();
    // SAFETY: `before` is what `signal` returned.
    unsafe { libc::signal(libc::SIGINT, before) };
    ran.map(drop)
}

/// Has the running manager look at the login again, which lets its routes run. `None` without
/// a manager.
fn recheck(root: &Path, harness: &str) -> Option<LoginState> {
    let mut client = SocketClient::new(human_socket(root));
    client.hello().ok()?;
    let answer = client.act(&ActionRequest {
        request_id: request_id()?,
        action: ActionKind::CliRecheck,
        item_id: None,
        target: None,
        params: ActionParams::CliRecheck {
            harness: harness.to_owned(),
        },
        expect: Expect {
            snapshot_seq: None,
            item_version: None,
            blueprint: None,
            merge_id: None,
        },
    });
    match answer.ok()?.result? {
        ActionResult::CliDetect { detect } => Some(detect.login),
        _ => None,
    }
}

impl Place {
    fn find(&self, name: &str) -> Option<PathBuf> {
        Probe {
            paths: self.paths.clone(),
            search: std::env::var_os("PATH").unwrap_or_default(),
            home: self.home.clone(),
        }
        .find(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let name = format!("orch-cred-{name}-{}", std::process::id());
            let dir = std::env::temp_dir().join(name);
            std::fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_person_reads_what_an_api_key_does_before_giving_it() {
        assert!(notes("webhook").is_empty() && notes("setup-token").is_empty());
        assert_eq!(notes("anthropic-api").len(), 1);
        assert_eq!(notes("gemini-api").len(), 2);
    }

    #[test]
    fn a_login_home_is_private_and_kept() {
        let dir = Scratch::new("home");
        let parent = dir.0.join("agy-homes");
        let first = home(&parent, 1).unwrap();
        std::fs::write(first.join("kept"), "").unwrap();
        assert_eq!(home(&parent, 1).unwrap(), first);
        assert!(first.join("kept").exists());
        for dir in [&parent, &first] {
            assert_eq!(dir.metadata().unwrap().permissions().mode() & 0o777, 0o700);
        }
    }

    /// The CLI gets its arguments and its home, and its exit does not decide.
    #[test]
    fn a_login_runs_in_its_home() {
        let dir = Scratch::new("run");
        let script = "echo \"$0 $HOME\" > \"$HOME/seen\"; exit 3";
        let env = [("HOME", dir.0.as_os_str())];
        run(Some("/bin/sh".into()), &["-c", script, "login"], &env).unwrap();
        let seen = std::fs::read_to_string(dir.0.join("seen")).unwrap();
        assert_eq!(seen.trim(), format!("login {}", dir.0.display()));
        let none = run(None, &[], &[]).unwrap_err();
        assert_eq!(none.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn a_home_that_cannot_be_used_is_not_waited_for() {
        let mut looks = 0;
        assert_eq!(held(|| Ok(Some(1))).unwrap(), 1);
        let busy = held(|| {
            looks += 1;
            Err::<Option<()>, _>(io::ErrorKind::PermissionDenied.into())
        });
        assert_eq!(busy.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(looks, 1);
    }
}
