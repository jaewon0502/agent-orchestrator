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
use orch_engine::manager::install::{self, Found, Models};
use orch_engine::manager::local::Local;
use orch_engine::manager::turn::google_seats;
use orch_engine::manager::{pinned, runtime};
use orch_engine::phase0::detect::{
    DetectInputs, build_detect_report, detect_platform, detect_terminal,
};
use orch_engine::router::Offering;
use orch_engine::state::StatePaths;
use serde_json::Value;

use crate::workers::{agy_login, codex_login};

/// Every CLI §23.1 looks for, those without an adapter last.
pub const CLIS: [&str; 5] = ["claude", "agy", "codex", "gemini", "opencode"];

/// How long one check may take (§23.1), and one that starts a whole CLI for its login.
const LIMIT: Duration = Duration::from_secs(3);
const LOGIN_LIMIT: Duration = Duration::from_secs(10);
/// A busy machine can take seconds to start a program, and without git nothing goes on.
const GIT_LIMIT: Duration = Duration::from_secs(10);
/// How long after the last words of a program that ended more may come.
const SILENCE: Duration = Duration::from_millis(200);
/// Bytes of an answer that are read, and of a list of models: Codex sends each one's whole
/// description.
const ANSWER: u64 = 4096;
const CATALOG: u64 = 8 << 20;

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
fn answer(mut cmd: Command, limit: Duration, bytes: u64) -> Option<(bool, String)> {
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
        let (mut start, mut part) = (stdout.by_ref().take(bytes), [0; 4096]);
        while let Ok(n @ 1..) = start.read(&mut part) {
            let _ = sent.send(part[..n].to_vec());
        }
        drop(sent);
        let _ = std::io::copy(&mut stdout, &mut std::io::sink());
    });
    let deadline = Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                // All it said is in the pipe now, but a busy machine may hand it over late. It ends
                // with the pipe, in silence or at the limit: a process it left behind may hold the
                // pipe open, and write on.
                let mut text = Vec::new();
                loop {
                    let left = deadline.saturating_duration_since(Instant::now());
                    let wait = if text.is_empty() {
                        left
                    } else {
                        left.min(SILENCE)
                    };
                    match received.recv_timeout(wait) {
                        Ok(part) => text.extend(part),
                        Err(_) => break,
                    }
                }
                let text = String::from_utf8_lossy(&text).into_owned();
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

/// A model name as the CLIs write them, which a control file can hold.
fn model_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-/".contains(&b))
}

/// The models of `agy models`, a line each of the name and its label: the first Gemini one of
/// high effort, and the first such Claude one. agy lists the one it prefers first.
fn agy_models(list: &str) -> Option<Models> {
    let rows: Vec<(&str, &str)> = list
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .map(|(name, label)| (name.trim(), label.trim()))
        .filter(|(name, _)| model_name(name))
        .collect();
    let best = |family: &str| {
        let ours = || rows.iter().filter(|(name, _)| name.starts_with(family));
        ours()
            .find(|(_, label)| label.ends_with("(High)"))
            .or_else(|| ours().next())
            .map(|(name, _)| (*name).to_owned())
    };
    Some(Models {
        main: best("gemini")?,
        second: best("claude"),
    })
}

/// The first two models of `codex debug models` in the order its own picker shows them.
fn codex_models(list: &str) -> Option<Models> {
    let list: Value = serde_json::from_str(list).ok()?;
    let mut models: Vec<(i64, &str)> = list["models"]
        .as_array()?
        .iter()
        .filter(|m| m["visibility"] == "list")
        .filter_map(|m| Some((m["priority"].as_i64()?, m["slug"].as_str()?)))
        .filter(|(_, name)| model_name(name))
        .collect();
    models.sort_by_key(|(priority, _)| *priority);
    let mut names = models.into_iter().map(|(_, name)| name.to_owned());
    Some(Models {
        main: names.next()?,
        second: names.next(),
    })
}

/// What a CLI's free list of models says from its managed home.
fn catalog(mut cmd: Command, home: &Path) -> Option<String> {
    cmd.current_dir(home)
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("LANG", "en_US.UTF-8");
    answer(cmd, LOGIN_LIMIT, CATALOG)
        .filter(|(ok, _)| *ok)
        .map(|(_, text)| text)
}

impl Probe {
    /// Those of `clis` that the control files can name: the ones a person is logged in
    /// to, with the models their managed home lists. No model is called.
    #[must_use]
    pub fn found(&self, clis: &[CliDetect]) -> Found {
        let login = |harness: &str| {
            let row = clis.iter().find(|c| c.harness == harness);
            row.filter(|c| c.adapter == "available").map(|c| c.login)
        };
        let managed = |harness: &str| login(harness) == Some(LoginState::Ok);
        Found {
            // Its check can fail to answer; the first turn says so then.
            claude: login("claude").is_some_and(|l| l != LoginState::Missing),
            agy: managed("agy")
                .then(|| {
                    let exe = pinned::resolve(&self.paths, &AgyAdapter).ok()?;
                    let mut homes = 1..=google_seats(&self.paths).unwrap_or(1);
                    homes.find_map(|n| {
                        let home = self.paths.root.join(format!("agy-homes/{n}"));
                        let mut cmd = Command::new(&exe);
                        cmd.arg("models")
                            .env_clear()
                            .env("HOME", &home)
                            .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true");
                        agy_models(&catalog(cmd, &home)?)
                    })
                })
                .flatten(),
            codex: managed("codex")
                .then(|| {
                    let exe = pinned::resolve(&self.paths, &CodexAdapter).ok()?;
                    let homes = runtime::codex_homes(&self.paths).ok()?;
                    homes.iter().find_map(|home| {
                        let mut cmd = Command::new(&exe);
                        cmd.args(["debug", "models"])
                            .env_clear()
                            .env("HOME", home)
                            .env("CODEX_HOME", home);
                        codex_models(&catalog(cmd, home)?)
                    })
                })
                .flatten(),
        }
    }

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
        answer(cmd, limit, ANSWER)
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
        self.cli_in(harness, None)
    }

    /// As [`Probe::cli`], with the login of the managed folder `home` only.
    #[must_use]
    pub fn cli_in(&self, harness: &str, home: Option<u8>) -> CliDetect {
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
            "agy" if present => agy_login(&self.paths, self.offering("agy").as_ref(), home),
            "codex" if present => codex_login(&self.paths, self.offering("codex").as_ref(), home),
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

    /// Whether there is a git that orch can use.
    #[must_use]
    pub fn git_ok(&self) -> bool {
        self.find("git")
            .and_then(|exe| self.ask(&exe, &["--version"], GIT_LIMIT))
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

    /// A Python with pytest for the local checks: the environment of the folder or of one above
    /// it in the same repository, then the search path. The checks' own test decides, so a
    /// manager starts with what this gives.
    #[must_use]
    pub fn python(&self, folder: &Path) -> Option<PathBuf> {
        let top = folder.ancestors().position(|d| d.join(".git").exists());
        folder
            .ancestors()
            .take(top.unwrap_or(0) + 1)
            .flat_map(|dir| [".venv/bin/python", "venv/bin/python"].map(|p| dir.join(p)))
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

    /// A busy machine answers late, which is not the same as no Git.
    #[test]
    fn a_git_that_answers_late_is_there() {
        let machine = Machine::new();
        assert!(!machine.probe.git_ok());
        let exe = machine.root.join("bin/git");
        fs::write(&exe, "#!/bin/sh\n/bin/sleep 4\necho 'git version 2.45.0'\n").unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(machine.probe.git_ok());
    }

    /// Its words count although a process it left behind keeps the pipe open.
    #[test]
    fn a_program_that_leaves_a_process_behind_is_heard_at_once() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            "echo 'git version 2.45.0'; /bin/sleep 0.1; echo end; /bin/sleep 8 &",
        ]);
        let started = Instant::now();
        let heard = answer(cmd, GIT_LIMIT, ANSWER);
        assert_eq!(heard, Some((true, "git version 2.45.0\nend\n".to_owned())));
        assert!(started.elapsed() < Duration::from_secs(6));
    }

    /// Nor does what that process goes on to write keep anybody waiting past the limit.
    #[test]
    fn words_that_never_end_are_heard_until_the_limit() {
        let mut cmd = Command::new("/bin/sh");
        let drips = "i=0; while [ $i -lt 100 ]; do printf .; /bin/sleep 0.1; i=$((i+1)); done";
        cmd.args(["-c", &format!("echo 'git version 2.45.0'; ({drips}) &")]);
        let (limit, started) = (Duration::from_secs(2), Instant::now());
        let (ok, text) = answer(cmd, limit, ANSWER).unwrap();
        assert!(ok && text.starts_with("git version 2.45.0\n"), "{text}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    fn models(main: &str, second: Option<&str>) -> Option<Models> {
        Some(Models {
            main: main.into(),
            second: second.map(str::to_owned),
        })
    }

    #[test]
    fn the_models_come_from_the_list_of_the_cli_itself() {
        let list = "Fetching\ngem-x\tOther (High)\ngemini-a-low\tA (Low)\ngemini-a-high\tA (High)\n\
                    claude-b-low\tB (Low)\nclaude-b-high\tB (High)\n";
        assert_eq!(
            agy_models(list),
            models("gemini-a-high", Some("claude-b-high"))
        );
        assert_eq!(agy_models("gemini-a\tA\n"), models("gemini-a", None));
        assert_eq!(agy_models("claude-b-high\tB (High)\n"), None);
        assert_eq!(agy_models("gemini \"x\tA (High)\n"), None);

        let list = r#"{"models":[
            {"slug":"hidden","visibility":"hide","priority":0,"more":{}},
            {"slug":"small","visibility":"list","priority":9},
            {"slug":"large","visibility":"list","priority":2}]}"#;
        assert_eq!(codex_models(list), models("large", Some("small")));
        assert_eq!(codex_models(r#"{"models":[]}"#), None);
        assert_eq!(codex_models("not signed in"), None);
    }
}
