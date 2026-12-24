//! What is on this machine (DESIGN.md §23.1's detection table): the coding CLIs, their
//! logins, Docker, git and Python. No model is called, nothing is written, and what a login
//! check prints is read only for whether anyone is logged in.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::Read as _;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use orch_adapter_agy::AgyAdapter;
use orch_adapter_claude::{ClaudeAdapter, signed_out};
use orch_adapter_codex::CodexAdapter;
use orch_client::process::{Stop, signal_worker};
use orch_contract::{
    CliDetect, DetectReport, DockerDetect, FolderInfo, Locale, LoginState, QuotaSource,
};
use orch_engine::gitops::{MIN_GIT_VERSION, parse_git_version};
use orch_engine::manager::local::Local;
use orch_engine::manager::{install, pinned};
use orch_engine::phase0::detect::{
    DetectInputs, build_detect_report, detect_platform, detect_terminal,
};
use orch_engine::router::Offering;
use orch_engine::state::StatePaths;

use crate::workers::{agy_login, codex_login};

/// Every CLI §23.1 looks for, those without an adapter last.
pub const CLIS: [&str; 5] = ["claude", "agy", "codex", "gemini", "opencode"];

/// How long one check may take (§23.1), and one that starts a whole CLI for its login.
const LIMIT: Duration = Duration::from_secs(3);
const LOGIN_LIMIT: Duration = Duration::from_secs(10);
/// Bytes of an answer that are read.
const ANSWER: u64 = 4096;

/// Where to look. Tests give a `PATH` of synthetic CLIs.
#[derive(Clone)]
pub struct Probe {
    pub paths: StatePaths,
    pub search: OsString,
    pub home: Option<PathBuf>,
}

/// What [`Probe::look`] found on the machine, whatever the folder.
#[derive(Clone)]
pub struct Machine {
    pub clis: Vec<CliDetect>,
    pub docker: DockerDetect,
    pub git_ok: bool,
}

/// `cmd`'s exit and the start of its output; `None` when it does not start or takes too long.
fn answer(mut cmd: Command, limit: Duration) -> Option<(bool, String)> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let (sent, received) = mpsc::channel();
    // It reads to the end, so that the CLI never waits on a full pipe.
    std::thread::spawn(move || {
        let mut text = Vec::new();
        let _ = stdout.by_ref().take(ANSWER).read_to_end(&mut text);
        let _ = sent.send(text);
        let _ = std::io::copy(&mut stdout, &mut std::io::sink());
    });
    let deadline = Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                // A process it left behind may hold the pipe open.
                let text = received.recv_timeout(Duration::from_millis(200));
                let text = String::from_utf8_lossy(&text.unwrap_or_default()).into_owned();
                return Some((status.success(), text));
            }
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                if let Ok(leader) = i32::try_from(child.id()) {
                    let _ = signal_worker(leader, Stop::Kill);
                }
                let _ = child.wait();
                return None;
            }
        }
    }
}

impl Probe {
    /// The first executable file `name` of the absolute folders in the search path.
    #[must_use]
    pub fn find(&self, name: &str) -> Option<PathBuf> {
        std::env::split_paths(&self.search)
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join(name))
            .find(|path| {
                path.metadata()
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            })
    }

    fn ask(&self, exe: &Path, args: &[&str], limit: Duration) -> Option<(bool, String)> {
        let mut cmd = Command::new(exe);
        cmd.args(args).env("PATH", &self.search);
        answer(cmd, limit)
    }

    fn shown(&self, path: &Path) -> String {
        match self.home.as_ref().and_then(|h| path.strip_prefix(h).ok()) {
            Some(rest) => format!("~/{}", rest.display()),
            None => path.display().to_string(),
        }
    }

    /// One CLI's row (§27.10). A check that fails or takes too long reads as unknown.
    #[must_use]
    pub fn cli(&self, harness: &str) -> CliDetect {
        let exe = self.find(harness);
        let found = exe.as_deref();
        // Without an adapter only the path is shown.
        let look = match harness {
            "claude" => Some(pinned::installed(&self.paths, &ClaudeAdapter, found)),
            "agy" => Some(pinned::installed(&self.paths, &AgyAdapter, found)),
            "codex" => Some(pinned::installed(&self.paths, &CodexAdapter, found)),
            _ => None,
        };
        let present = exe.is_some() || look.as_ref().is_some_and(|l| l.pinned);
        let login = match harness {
            "claude" if present => self.claude_login(found),
            "agy" if present => agy_login(&self.paths, self.offering("agy").as_ref()),
            "codex" if present => codex_login(&self.paths, self.offering("codex").as_ref()),
            _ => LoginState::Unknown,
        };
        CliDetect {
            harness: harness.to_owned(),
            path_display: exe.as_deref().map(|p| self.shown(p)),
            version: look.as_ref().and_then(|l| l.version.clone()),
            // The manager runs its own copy, so a newer installed one does not matter then.
            tested: look.as_ref().is_some_and(|l| l.pinned || l.tested),
            adapter: if look.is_some() && present {
                "available"
            } else {
                "detect_only"
            }
            .to_owned(),
            login,
            credential: match login {
                LoginState::Ok => "ok",
                LoginState::Missing => "missing",
                _ => "unknown",
            }
            .to_owned(),
            model_tiers: match harness {
                _ if !present => None,
                "claude" => Some(2),
                "agy" | "codex" => Some(1),
                _ => None,
            },
            quota_source: match harness {
                "claude" | "codex" => QuotaSource::Passive,
                "agy" => QuotaSource::Probe,
                _ => QuotaSource::None,
            },
            catalog_source: match harness {
                "claude" | "codex" => "observed",
                "agy" => "free_list",
                _ => "none",
            }
            .to_owned(),
        }
    }

    /// A managed login is checked as the turns of its applied route do it.
    fn offering(&self, harness: &str) -> Option<Offering> {
        let applied = install::offerings(&self.paths).unwrap_or_default();
        applied.into_iter().find(|o| o.harness == harness)
    }

    /// The person's own login, by the CLI's free check: the manager's copy says it when there
    /// is one, because the workers run that copy.
    fn claude_login(&self, found: Option<&Path>) -> LoginState {
        let pinned = pinned::resolve(&self.paths, &ClaudeAdapter).ok();
        let Some(exe) = pinned.as_deref().or(found) else {
            return LoginState::Unknown;
        };
        match self.ask(exe, &["auth", "status"], LOGIN_LIMIT) {
            Some((true, _)) => LoginState::Ok,
            Some((false, text)) if signed_out(&text) => LoginState::Missing,
            _ => LoginState::Unknown,
        }
    }

    fn docker(&self) -> DockerDetect {
        let format = "{{.ServerVersion}} {{.MemTotal}}";
        let exe = self.find("docker");
        let told = exe
            .as_ref()
            .and_then(|exe| self.ask(exe, &["info", "--format", format], LIMIT))
            .filter(|(ok, _)| *ok)
            .map(|(_, text)| text);
        let mut words = told.iter().flat_map(|text| text.split_whitespace());
        let version = words
            .next()
            .filter(|v| v.starts_with(|c: char| c.is_ascii_digit()));
        let memory = words.next().and_then(|n| n.parse::<f64>().ok());
        DockerDetect {
            installed: exe.is_some(),
            running: version.is_some(),
            version: version.map(str::to_owned),
            memory_gib: memory
                .filter(|n| n.is_finite() && *n > 0.0)
                .map(|n| n / f64::from(1 << 30)),
        }
    }

    fn git_ok(&self) -> bool {
        self.find("git")
            .and_then(|exe| self.ask(&exe, &["--version"], LIMIT))
            .and_then(|(ok, text)| parse_git_version(text.as_bytes()).filter(|_| ok))
            .is_some_and(|v| v >= MIN_GIT_VERSION)
    }

    /// Everything at once, side by side: the whole takes as long as its slowest check.
    #[must_use]
    pub fn look(&self) -> Machine {
        std::thread::scope(|scope| {
            let clis = CLIS.map(|name| scope.spawn(move || self.cli(name)));
            let docker = scope.spawn(|| self.docker());
            let git_ok = self.git_ok();
            Machine {
                clis: clis
                    .into_iter()
                    .filter_map(|check| check.join().ok())
                    // A CLI that is not here has no row.
                    .filter(|cli| cli.path_display.is_some() || cli.adapter == "available")
                    .collect(),
                docker: docker.join().unwrap_or(DockerDetect {
                    installed: false,
                    running: false,
                    version: None,
                    memory_gib: None,
                }),
                git_ok,
            }
        })
    }

    /// A Python with pytest for the local checks: the folder's own environment, then the
    /// search path. The checks' own test decides, so a manager starts with what this gives.
    #[must_use]
    pub fn python(&self, folder: &Path) -> Option<PathBuf> {
        [".venv/bin/python", "venv/bin/python"]
            .iter()
            .map(|p| folder.join(p))
            .filter(|p| p.exists())
            .chain(["python3", "python"].iter().filter_map(|n| self.find(n)))
            .find(|python| Local::new(python).is_ok())
    }

    /// The report the first screen reads (§27.10).
    #[must_use]
    pub fn detect(
        &self,
        machine: Machine,
        folder: FolderInfo,
        python_ok: bool,
        locale: Locale,
        agent_terminal: bool,
        at: f64,
    ) -> DetectReport {
        let platform = detect_platform();
        let env = |name| std::env::var(name).ok();
        let ranges = BTreeMap::from([
            (
                "claude".to_owned(),
                pinned::tested_range(&ClaudeAdapter).to_owned(),
            ),
            (
                "agy".to_owned(),
                pinned::tested_range(&AgyAdapter).to_owned(),
            ),
            (
                "codex".to_owned(),
                pinned::tested_range(&CodexAdapter).to_owned(),
            ),
        ]);
        let terminal = detect_terminal(
            env("TERM_PROGRAM").as_deref(),
            env("COLORTERM").as_deref(),
            &platform.os,
        );
        build_detect_report(DetectInputs {
            at,
            clis: machine.clis,
            docker: machine.docker,
            git_ok: machine.git_ok,
            python_ok,
            platform,
            terminal,
            folder,
            locale,
            loose_secret_accounts: Vec::new(),
            agent_terminal,
            tested_version_specs: ranges,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::hash::{BuildHasher as _, RandomState};
    use std::os::unix::fs::DirBuilderExt as _;

    use super::*;

    struct Machine {
        root: PathBuf,
        probe: Probe,
    }

    impl Machine {
        fn new() -> Self {
            let id = RandomState::new().hash_one(());
            let root = std::env::temp_dir().join(format!("orch-probe-{id:016x}"));
            let mut dir = fs::DirBuilder::new();
            dir.mode(0o700).create(&root).unwrap();
            let root = root.canonicalize().unwrap();
            for name in ["bin", "state", "state/cli"] {
                dir.create(root.join(name)).unwrap();
            }
            let probe = Probe {
                paths: StatePaths::new(root.join("state")),
                search: root.join("bin").into(),
                home: None,
            };
            Self { root, probe }
        }

        /// The installed Claude Code, whose login check runs `check`.
        fn claude(&self, check: &str) -> PathBuf {
            let exe = self.root.join("bin/claude");
            let text = format!(
                "#!/bin/sh\ncase \"$1\" in\n--version) echo '2.1.337 (Claude Code)';;\n\
                 auth) {check};;\nesac\n"
            );
            // A new file: the old one may still be running.
            let _ = fs::remove_file(&exe);
            fs::write(&exe, text).unwrap();
            fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
            exe
        }

        fn login(&self) -> LoginState {
            self.probe.cli("claude").login
        }
    }

    impl Drop for Machine {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    /// §6.3: only a check that says so means that nobody is logged in.
    #[test]
    fn a_login_check_that_fails_for_another_reason_says_nothing() {
        let machine = Machine::new();
        for (check, want) in [
            (r#"echo '{"loggedIn": true}'"#, LoginState::Ok),
            (r#"echo '{"loggedIn": false}'; exit 1"#, LoginState::Missing),
            (
                "echo 'cannot read the settings' >&2; exit 1",
                LoginState::Unknown,
            ),
            ("echo 'unknown command'; exit 1", LoginState::Unknown),
        ] {
            machine.claude(check);
            assert_eq!(machine.login(), want, "{check}");
        }
    }

    /// The workers run the manager's copy, so an installed CLI that broke since is not asked.
    #[test]
    fn the_managers_copy_says_whether_its_login_is_there() {
        let machine = Machine::new();
        let found = machine.claude("exit 0");
        pinned::pin(&machine.probe.paths, &ClaudeAdapter, &found).unwrap();
        machine.claude(r#"echo '{"loggedIn": false}'; exit 1"#);
        assert_eq!(machine.login(), LoginState::Ok);
        fs::remove_file(&found).unwrap();
        assert_eq!(machine.login(), LoginState::Ok);
    }
}
