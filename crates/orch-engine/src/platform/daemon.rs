//! The two background jobs of unattended mode (DESIGN.md §19.4, §23.2 step 1): the manager,
//! which the system starts at login and again whenever it ends, and the watchdog, which runs
//! once a minute and ends a manager whose heartbeat stopped, so that the system starts it
//! again. launchd user agents on macOS, systemd user units on Linux.
//!
//! The jobs get only PATH, HOME, LANG, the docker client's settings and `ORCH_*`, and no value
//! that looks like a secret. A job of another state directory under the same label is left alone.
//!
//! The manager's job may start while a manager that a terminal started still runs. It waits
//! for that one to end ([`JOB_ENV`]) instead of failing on the lock again and again.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use orch_contract::{DaemonBackend, DaemonSpec, DaemonStatus};

use super::{Commands, write_file};
use crate::state::{STATE_ENV, StatePaths};

/// Set for the manager's job, so that it knows it is one.
pub const JOB_ENV: &str = "ORCH_JOB";
/// Seconds between two runs of the watchdog.
const WATCH_EVERY_S: u32 = 60;
/// Seconds before systemd starts a manager that ended again. launchd waits 10 by itself.
const RESTART_S: u32 = 10;
/// How long the system's service tool may take.
const TOOL: Duration = Duration::from_secs(20);
const ENV_KEYS: [&str; 8] = [
    "PATH",
    "HOME",
    "LANG",
    "DOCKER_HOST",
    "DOCKER_CONTEXT",
    "DOCKER_CONFIG",
    "DOCKER_CERT_PATH",
    "DOCKER_TLS_VERIFY",
];
const LAUNCHCTL: &str = "/bin/launchctl";
const SYSTEMCTL: &str = "systemctl";

/// Which service manager runs the jobs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Services {
    Launchd,
    Systemd,
}

impl Services {
    /// This system's.
    #[must_use]
    pub const fn here() -> Self {
        if cfg!(target_os = "macos") {
            Self::Launchd
        } else {
            Self::Systemd
        }
    }

    /// Where a user's jobs are kept under `home`.
    fn folder(self, home: &Path) -> PathBuf {
        home.join(match self {
            Self::Launchd => "Library/LaunchAgents",
            Self::Systemd => ".config/systemd/user",
        })
    }
}

/// What a job may read of the environment of the program that registers it.
///
/// # Errors
/// A value that looks like a secret or that no job file can hold. The variable is named, not
/// its value.
pub fn job_env(
    vars: impl IntoIterator<Item = (String, String)>,
) -> Result<BTreeMap<String, String>, String> {
    let mut kept = BTreeMap::new();
    for (key, value) in vars {
        let ours = key.strip_prefix("ORCH_").is_some_and(|rest| {
            !rest.is_empty()
                && rest
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        });
        if value.is_empty() || key == JOB_ENV || !(ours || ENV_KEYS.contains(&key.as_str())) {
            continue;
        }
        if value.chars().any(char::is_control) || !crate::redact::find(&value).is_empty() {
            return Err(format!("{key} cannot be passed to a background job"));
        }
        kept.insert(key, value);
    }
    Ok(kept)
}

/// The jobs of one state directory.
pub struct Jobs<'a> {
    services: Services,
    commands: &'a dyn Commands,
    root: PathBuf,
    folder: PathBuf,
    prefix: String,
    env: BTreeMap<String, String>,
    uid: u32,
    /// This process is the manager's job.
    own: bool,
}

impl<'a> Jobs<'a> {
    #[must_use]
    pub fn new(
        services: Services,
        commands: &'a dyn Commands,
        paths: &StatePaths,
        home: &Path,
        prefix: String,
        mut env: BTreeMap<String, String>,
    ) -> Self {
        // The jobs start in no folder of the person's: a relative root would be another one.
        env.insert(
            STATE_ENV.to_owned(),
            paths.root.to_string_lossy().into_owned(),
        );
        Self {
            services,
            commands,
            root: paths.root.clone(),
            folder: services.folder(home),
            prefix,
            env,
            // SAFETY: getuid has no preconditions.
            uid: unsafe { libc::getuid() },
            own: std::env::var_os(JOB_ENV).is_some(),
        }
    }

    /// The manager's label, then the watchdog's.
    #[must_use]
    pub fn labels(&self) -> [String; 2] {
        ["manager", "watchdog"].map(|job| format!("{}.agent-orchestrator.{job}", self.prefix))
    }

    /// The two jobs that run the manager with `manager` and the watchdog with `watchdog`.
    #[must_use]
    pub fn specs(&self, manager: Vec<String>, watchdog: Vec<String>) -> [DaemonSpec; 2] {
        let [first, second] = self.labels();
        [(first, manager, true), (second, watchdog, false)].map(
            |(label, program_args, keep_alive)| DaemonSpec {
                label,
                program_args,
                state_dir: self.root.to_string_lossy().into_owned(),
                keep_alive,
            },
        )
    }

    /// Whether the files of both jobs are there and start this state directory's manager.
    #[must_use]
    pub fn written(&self) -> bool {
        self.labels().iter().all(|label| {
            let file = self.file(label, self.main_ending());
            std::fs::read_to_string(file).is_ok_and(|text| {
                state_dir_in(&text).is_some_and(|dir| Path::new(&dir) == self.root)
            })
        })
    }

    /// Take this process's own job away, once it is about to end and [`Jobs::uninstall`] left it
    /// loaded: the system would start it again.
    pub fn leave(&self) {
        let [manager, _] = self.labels();
        if self.own && !self.file(&manager, self.main_ending()).exists() {
            match self.services {
                Services::Launchd => {
                    let target = format!("gui/{}/{manager}", self.uid);
                    self.commands.leave(&[LAUNCHCTL, "bootout", &target]);
                }
                Services::Systemd => {
                    let unit = format!("{manager}.service");
                    self.commands
                        .leave(&[SYSTEMCTL, "--user", "--no-block", "stop", &unit]);
                }
            }
        }
    }

    const fn main_ending(&self) -> &'static str {
        match self.services {
            Services::Launchd => "plist",
            Services::Systemd => "service",
        }
    }

    fn file(&self, label: &str, ending: &str) -> PathBuf {
        self.folder.join(format!("{label}.{ending}"))
    }

    fn log(&self, spec: &DaemonSpec) -> String {
        let name = if spec.keep_alive {
            "manager.out.log"
        } else {
            "watchdog.out.log"
        };
        let logs = StatePaths::new(&self.root).logs();
        logs.join(name).to_string_lossy().into_owned()
    }

    fn env_of(&self, spec: &DaemonSpec) -> BTreeMap<String, String> {
        let mut env = self.env.clone();
        if spec.keep_alive {
            env.insert(JOB_ENV.to_owned(), "1".to_owned());
        }
        env
    }

    /// The files of `spec`'s job: each ending and text.
    fn texts(&self, spec: &DaemonSpec) -> Vec<(&'static str, String)> {
        match self.services {
            Services::Launchd => vec![("plist", self.plist(spec))],
            Services::Systemd if spec.keep_alive => vec![("service", self.unit(spec))],
            Services::Systemd => vec![
                ("service", self.unit(spec)),
                (
                    "timer",
                    format!(
                        "[Unit]\nDescription=orch watchdog, once a minute\n\n[Timer]\n\
                         OnActiveSec={WATCH_EVERY_S}\nOnUnitActiveSec={WATCH_EVERY_S}\n\n\
                         [Install]\nWantedBy=timers.target\n"
                    ),
                ),
            ],
        }
    }

    fn plist(&self, spec: &DaemonSpec) -> String {
        let text = |s: &str| format!("<string>{}</string>", escaped(s));
        let args: String = spec
            .program_args
            .iter()
            .map(|arg| format!("\t\t{}\n", text(arg)))
            .collect();
        let env: String = self
            .env_of(spec)
            .iter()
            .map(|(k, v)| format!("\t\t<key>{}</key>\n\t\t{}\n", escaped(k), text(v)))
            .collect();
        // The manager's children inherit its scheduling: `Background` would slow the workers.
        let when = if spec.keep_alive {
            "\t<key>KeepAlive</key>\n\t<true/>\n\t<key>ProcessType</key>\n\
             \t<string>Interactive</string>\n\t<key>RunAtLoad</key>\n\t<true/>\n"
                .to_owned()
        } else {
            format!(
                "\t<key>ProcessType</key>\n\t<string>Background</string>\n\
                 \t<key>StartInterval</key>\n\t<integer>{WATCH_EVERY_S}</integer>\n"
            )
        };
        let log = text(&self.log(spec));
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
             \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
             <plist version=\"1.0\">\n<dict>\n\
             \t<key>Label</key>\n\t{}\n\
             \t<key>ProgramArguments</key>\n\t<array>\n{args}\t</array>\n\
             \t<key>EnvironmentVariables</key>\n\t<dict>\n{env}\t</dict>\n{when}\
             \t<key>WorkingDirectory</key>\n\t{}\n\
             \t<key>StandardOutPath</key>\n\t{log}\n\
             \t<key>StandardErrorPath</key>\n\t{log}\n\
             \t<key>Umask</key>\n\t<integer>{}</integer>\n</dict>\n</plist>\n",
            text(&spec.label),
            text(&spec.state_dir),
            0o077,
        )
    }

    fn unit(&self, spec: &DaemonSpec) -> String {
        let args: Vec<String> = spec
            .program_args
            .iter()
            .map(|arg| quoted(&arg.replace('$', "$$")))
            .collect();
        let env: String = self
            .env_of(spec)
            .iter()
            .map(|(k, v)| format!("Environment={}\n", quoted(&format!("{k}={v}"))))
            .collect();
        let (what, limit, how, install) = if spec.keep_alive {
            (
                "manager",
                "StartLimitIntervalSec=0\n",
                format!("Restart=always\nRestartSec={RESTART_S}\n"),
                "\n[Install]\nWantedBy=default.target\n",
            )
        } else {
            ("watchdog", "", "Type=oneshot\n".to_owned(), "")
        };
        let log = self.log(spec).replace('%', "%%");
        format!(
            "[Unit]\nDescription=orch {what}\n{limit}\n[Service]\nExecStart={}\n{env}\
             WorkingDirectory={}\nStandardOutput=append:{log}\nStandardError=append:{log}\n\
             UMask=0077\n{how}{install}",
            args.join(" "),
            spec.state_dir.replace('%', "%%"),
        )
    }

    fn tool(&self, argv: &[&str]) -> super::Ran {
        self.commands.run(argv, "", TOOL)
    }

    /// What the service manager says of `label`'s job. `None` when it has none loaded.
    fn loaded(&self, label: &str) -> Option<BTreeMap<String, String>> {
        let ran = match self.services {
            Services::Launchd => {
                self.tool(&[LAUNCHCTL, "print", &format!("gui/{}/{label}", self.uid)])
            }
            Services::Systemd => self.tool(&[
                SYSTEMCTL,
                "--user",
                "show",
                &self.started_unit(label),
                "--property=ActiveState,MainPID,ExecMainStatus",
            ]),
        };
        let mut said = BTreeMap::new();
        for line in ran.text.lines() {
            if let Some((key, value)) = line.split_once('=') {
                // The job's own values come first; those of nested tables follow.
                said.entry(key.trim().to_owned())
                    .or_insert_with(|| value.trim().to_owned());
            }
        }
        let there = match self.services {
            Services::Launchd => true,
            Services::Systemd => said
                .get("ActiveState")
                .is_some_and(|s| !matches!(s.as_str(), "inactive" | "failed")),
        };
        (ran.ok && there).then_some(said)
    }

    /// The unit that starts `label`'s job: the watchdog's is its timer.
    fn started_unit(&self, label: &str) -> String {
        let [manager, _] = self.labels();
        let ending = if label == manager { "service" } else { "timer" };
        format!("{label}.{ending}")
    }

    fn load(&self, label: &str) -> bool {
        match self.services {
            Services::Launchd => {
                let file = self.file(label, "plist").to_string_lossy().into_owned();
                let domain = format!("gui/{}", self.uid);
                self.tool(&[LAUNCHCTL, "bootstrap", &domain, &file]).ok
            }
            Services::Systemd => {
                let unit = self.started_unit(label);
                self.tool(&[SYSTEMCTL, "--user", "daemon-reload"]).ok
                    && self
                        .tool(&[SYSTEMCTL, "--user", "enable", "--now", &unit])
                        .ok
            }
        }
    }

    fn unload(&self, label: &str) {
        match self.services {
            Services::Launchd => {
                let target = format!("gui/{}/{label}", self.uid);
                self.tool(&[LAUNCHCTL, "bootout", &target]);
            }
            Services::Systemd => {
                let unit = self.started_unit(label);
                self.tool(&[SYSTEMCTL, "--user", "disable", "--now", &unit]);
            }
        }
    }

    /// Whether `file` starts a manager of a state directory other than this one that is still
    /// there.
    fn of_another(&self, file: &Path) -> bool {
        std::fs::read_to_string(file)
            .ok()
            .and_then(|text| state_dir_in(&text))
            .map(PathBuf::from)
            .is_some_and(|dir| dir != self.root && dir.exists())
    }
}

impl DaemonBackend for Jobs<'_> {
    fn kind(&self) -> &str {
        match self.services {
            Services::Launchd => "launchd",
            Services::Systemd => "systemd",
        }
    }

    /// Writes the job's files and has the system start it. One that runs as written stays.
    fn install(&mut self, spec: &DaemonSpec) -> Result<(), String> {
        let failed = |what: &str, e: &io::Error| format!("cannot write {what}: {}", e.kind());
        if self.of_another(&self.file(&spec.label, self.main_ending())) {
            return Err(format!("{} belongs to another state directory", spec.label));
        }
        let logs = StatePaths::new(&self.root).logs();
        std::fs::create_dir_all(&logs).map_err(|e| failed("the log folder", &e))?;
        std::fs::create_dir_all(&self.folder).map_err(|e| failed("the job folder", &e))?;
        let mut same = true;
        for (ending, text) in self.texts(spec) {
            let file = self.file(&spec.label, ending);
            if std::fs::read_to_string(&file).is_ok_and(|old| old == text) {
                continue;
            }
            same = false;
            write_file(&file, &text, 0o644).map_err(|e| failed(&spec.label, &e))?;
        }
        let loaded = self.loaded(&spec.label).is_some();
        // This process cannot replace the job it runs as. The new file counts from the next
        // start on.
        if loaded && (same || (self.own && spec.keep_alive)) {
            return Ok(());
        }
        if loaded {
            self.unload(&spec.label);
        }
        if self.load(&spec.label) {
            Ok(())
        } else {
            Err(format!("{} did not start {}", self.kind(), spec.label))
        }
    }

    /// Takes both jobs away. The job this process runs as stays loaded until it ends
    /// ([`Jobs::leave`]): unloading it would end this process.
    fn uninstall(&mut self) -> Result<(), String> {
        let labels = self.labels();
        for (label, manager) in labels.iter().zip([true, false]) {
            let file = self.file(label, self.main_ending());
            if self.of_another(&file) {
                return Err(format!("{label} belongs to another state directory"));
            }
            if !(self.own && manager) {
                self.unload(label);
            }
            // The link by which systemd starts a unit, which stays where the unit was not disabled.
            let wanted = format!("default.target.wants/{label}.service");
            let files = ["plist", "service", "timer"].map(|ending| self.file(label, ending));
            for file in files.into_iter().chain([self.folder.join(wanted)]) {
                match std::fs::remove_file(file) {
                    Err(e) if e.kind() != io::ErrorKind::NotFound => {
                        return Err(format!("cannot remove {label}: {}", e.kind()));
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    /// The manager's job. `installed` only when both jobs are written and loaded.
    fn status(&self) -> Result<DaemonStatus, String> {
        let [manager, watchdog] = self.labels();
        let said = self.loaded(&manager);
        let number = |keys: [&str; 2]| {
            let said = said.as_ref()?;
            keys.iter().find_map(|k| said.get(*k)?.parse::<i64>().ok())
        };
        let pid = number(["pid", "MainPID"]).filter(|&pid| pid > 0);
        Ok(DaemonStatus {
            installed: self.written() && said.is_some() && self.loaded(&watchdog).is_some(),
            running: pid.is_some(),
            pid,
            last_exit: number(["last exit code", "ExecMainStatus"]),
        })
    }
}

/// The state directory a job file starts in, in either format.
fn state_dir_in(text: &str) -> Option<String> {
    if let Some((_, rest)) = text.split_once("<key>WorkingDirectory</key>") {
        let (value, _) = rest.split_once("<string>")?.1.split_once("</string>")?;
        return quick_xml::escape::unescape(value)
            .ok()
            .map(std::borrow::Cow::into_owned);
    }
    let line = text
        .lines()
        .find_map(|line| line.strip_prefix("WorkingDirectory="))?;
    Some(line.replace("%%", "%"))
}

fn escaped(text: &str) -> String {
    quick_xml::escape::escape(text).into_owned()
}

/// One word of a unit file's value.
fn quoted(text: &str) -> String {
    let text = text
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%");
    format!("\"{text}\"")
}

#[cfg(test)]
mod tests {
    use super::super::Ran;
    use super::super::tests::{Recorded, ok};
    use super::*;
    use std::sync::Mutex;

    struct Place {
        dir: tempfile::TempDir,
        paths: StatePaths,
    }

    impl Place {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("state & more");
            std::fs::create_dir(&root).unwrap();
            Self {
                dir,
                paths: StatePaths::new(root),
            }
        }

        fn jobs<'a>(&self, services: Services, tools: &'a Recorded) -> Jobs<'a> {
            let env = BTreeMap::from([("PATH".to_owned(), "/usr/bin:/bin".to_owned())]);
            let mut jobs = Jobs::new(
                services,
                tools,
                &self.paths,
                self.dir.path(),
                "local.test".to_owned(),
                env,
            );
            jobs.uid = 501;
            jobs.own = false;
            jobs
        }
    }

    /// A service manager that keeps what was loaded.
    fn launchd() -> Recorded {
        let loaded = Mutex::new(Vec::<String>::new());
        Recorded::new(move |argv| {
            let mut loaded = loaded.lock().unwrap();
            let label = |target: &str| target.rsplit('/').next().unwrap_or("").to_owned();
            match argv {
                [LAUNCHCTL, "bootstrap", "gui/501", file] => {
                    loaded.push(label(file).trim_end_matches(".plist").to_owned());
                    ok("")
                }
                [LAUNCHCTL, "bootout", target] => {
                    loaded.retain(|l| *l != label(target));
                    ok("")
                }
                [LAUNCHCTL, "print", target] if loaded.contains(&label(target)) => ok(
                    "gui/501/x = {\n\tstate = running\n\tpid = 77\n\tlast exit code = 0\n\tx = {\n\t\tpid = 9\n\t}\n}\n",
                ),
                _ => Ran::default(),
            }
        })
    }

    fn args(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| (*w).to_owned()).collect()
    }

    fn specs(jobs: &Jobs<'_>) -> [DaemonSpec; 2] {
        jobs.specs(
            args(&["/opt/my <tools>/orch", "__manager", "R1"]),
            args(&["/opt/my <tools>/orch", "__manager", "--watch"]),
        )
    }

    #[test]
    fn both_agents_are_written_loaded_and_taken_away_again() {
        let place = Place::new();
        let tools = launchd();
        let mut jobs = place.jobs(Services::Launchd, &tools);
        assert!(!jobs.status().unwrap().installed);
        let [manager, watchdog] = specs(&jobs);
        jobs.install(&manager).unwrap();
        assert!(!jobs.status().unwrap().installed, "no watchdog yet");
        jobs.install(&watchdog).unwrap();
        let status = jobs.status().unwrap();
        assert!(status.installed && status.running);
        assert_eq!((status.pid, status.last_exit), (Some(77), Some(0)));

        let read = |label: &str| std::fs::read_to_string(jobs.file(label, "plist")).unwrap();
        let text = read(&manager.label);
        assert!(text.contains("<key>KeepAlive</key>\n\t<true/>"));
        assert!(text.contains("<string>/opt/my &lt;tools&gt;/orch</string>"));
        assert!(text.contains("<key>ORCH_JOB</key>"));
        assert_eq!(
            state_dir_in(&text),
            place.paths.root.to_str().map(Into::into)
        );
        let text = read(&watchdog.label);
        assert!(text.contains("<key>StartInterval</key>\n\t<integer>60</integer>"));
        assert!(!text.contains("KeepAlive") && !text.contains("ORCH_JOB"));

        // As written and loaded: nothing is started again.
        tools.taken();
        jobs.install(&manager).unwrap();
        assert!(tools.taken().iter().all(|c| c.contains(" print ")));

        jobs.uninstall().unwrap();
        assert!(!jobs.written());
        let calls = tools.taken();
        assert_eq!(calls.iter().filter(|c| c.contains("bootout")).count(), 2);
        assert!(!jobs.status().unwrap().installed);
    }

    /// Unloading its own job would end the manager in the middle of the answer.
    #[test]
    fn the_job_itself_is_unloaded_only_when_it_ends() {
        let place = Place::new();
        let tools = launchd();
        let mut jobs = place.jobs(Services::Launchd, &tools);
        let [manager, watchdog] = specs(&jobs);
        jobs.install(&manager).unwrap();
        jobs.install(&watchdog).unwrap();
        jobs.own = true;
        tools.taken();
        jobs.leave();
        assert!(tools.taken().is_empty(), "the job stays");
        jobs.uninstall().unwrap();
        let booted = |calls: Vec<String>| -> Vec<String> {
            calls
                .into_iter()
                .filter(|c| c.contains("bootout"))
                .collect()
        };
        assert_eq!(
            booted(tools.taken()),
            ["/bin/launchctl bootout gui/501/local.test.agent-orchestrator.watchdog"]
        );
        jobs.leave();
        assert_eq!(
            booted(tools.taken()),
            ["/bin/launchctl bootout gui/501/local.test.agent-orchestrator.manager"]
        );
    }

    #[test]
    fn a_job_of_another_state_directory_is_left_alone() {
        let place = Place::new();
        let tools = launchd();
        let mut jobs = place.jobs(Services::Launchd, &tools);
        let [manager, _] = specs(&jobs);
        jobs.install(&manager).unwrap();
        let other = place.dir.path().join("other");
        std::fs::create_dir(&other).unwrap();
        jobs.root = other;
        tools.taken();
        assert!(jobs.install(&manager).is_err());
        assert!(jobs.uninstall().is_err());
        assert!(tools.taken().is_empty());
        assert!(jobs.file(&manager.label, "plist").exists());
        // One whose state directory is gone is a leftover.
        std::fs::remove_dir_all(&place.paths.root).unwrap();
        jobs.install(&manager).unwrap();
    }

    #[test]
    fn a_job_that_does_not_start_is_an_error() {
        let place = Place::new();
        let tools = Recorded::new(|_| Ran::default());
        let mut jobs = place.jobs(Services::Launchd, &tools);
        let [manager, _] = specs(&jobs);
        assert!(jobs.install(&manager).is_err());
    }

    #[test]
    fn systemd_gets_a_service_and_a_service_with_a_timer() {
        let place = Place::new();
        let tools = Recorded::new(|argv| {
            if argv.contains(&"show") {
                ok("ActiveState=active\nMainPID=12\nExecMainStatus=0\n")
            } else {
                ok("")
            }
        });
        let mut jobs = place.jobs(Services::Systemd, &tools);
        let [mut manager, watchdog] = specs(&jobs);
        manager.program_args.push("50% $HOME \"x\"".to_owned());
        jobs.install(&watchdog).unwrap();
        jobs.install(&manager).unwrap();
        let read = |label: &str, ending| std::fs::read_to_string(jobs.file(label, ending)).unwrap();
        let unit = read(&manager.label, "service");
        assert!(unit.contains("\"50%% $$HOME \\\"x\\\"\"\n"), "{unit}");
        assert!(unit.contains("Restart=always\n") && unit.contains("WantedBy=default.target\n"));
        assert_eq!(
            state_dir_in(&unit),
            place.paths.root.to_str().map(Into::into)
        );
        assert!(read(&watchdog.label, "service").contains("Type=oneshot\n"));
        assert!(read(&watchdog.label, "timer").contains("OnUnitActiveSec=60\n"));
        let status = jobs.status().unwrap();
        assert_eq!((status.installed, status.pid), (true, Some(12)));
        // Enabling the unit linked it here, and its own process does not disable it.
        let wants = jobs.folder.join("default.target.wants");
        std::fs::create_dir(&wants).unwrap();
        let link = wants.join(format!("{}.service", manager.label));
        std::os::unix::fs::symlink(jobs.file(&manager.label, "service"), &link).unwrap();
        jobs.own = true;
        jobs.uninstall().unwrap();
        assert!(link.symlink_metadata().is_err());
        std::fs::remove_dir(&wants).unwrap();
        let calls = tools.taken();
        assert!(
            calls.iter().any(|c| c
                == "systemctl --user disable --now local.test.agent-orchestrator.watchdog.timer")
        );
        assert_eq!(std::fs::read_dir(&jobs.folder).unwrap().count(), 0);
    }

    #[test]
    fn a_job_gets_no_other_variable_and_no_secret() {
        let var = |k: &str, v: &str| (k.to_owned(), v.to_owned());
        let kept = job_env([
            var("PATH", "/bin"),
            var("PYTHONPATH", "/x"),
            var("ORCH_CONFIG_HOME", "/c"),
            var("ORCH_JOB", "1"),
            var("LANG", ""),
        ])
        .unwrap();
        let keys: Vec<&str> = kept.keys().map(String::as_str).collect();
        assert_eq!(keys, ["ORCH_CONFIG_HOME", "PATH"]);
        let token = format!("ghp_{}", "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8");
        let refused = job_env([var("ORCH_EXTRA", &token)]).unwrap_err();
        assert!(refused.contains("ORCH_EXTRA") && !refused.contains(&token));
        assert!(job_env([var("PATH", "/a\n/b")]).is_err());
    }
}
