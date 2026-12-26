//! Packages of the machine itself (DESIGN.md §25.5 rule 4): the line that installs one, whether
//! orch can run it here, and the installation. A worker names the package, so the name is data:
//! [`super::worker_status`] checked it, and here it is one argument that no tool reads as an
//! option, a file or a pattern. orch never asks for administrator rights.

use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use orch_contract::{MessageKey, PackageChange};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::envcache::{command, tail};
use super::local::{Output, Problem, TAIL, execute};
use super::runtime::pending_stop;
use super::worker_status::MissingDependency;
use crate::clean::clean_text;
use crate::pystr::py_prefix;
use crate::stacks::Tools;
use crate::state::StatePaths;

/// The limit of a question about what is installed.
const LOOK: Duration = Duration::from_secs(60);
/// The most of its answer: every package of the machine, for dpkg.
const ANSWER_MAX: usize = 8 * 1024 * 1024;
const SAID_MAX_CHARS: usize = 600;

/// The machine that packages are installed on.
#[derive(Clone)]
pub(crate) struct Machine {
    pub os: &'static str,
    /// Whether this process may install packages of the system without a password.
    pub root: bool,
    pub tools: Tools,
}

impl Default for Machine {
    fn default() -> Self {
        Self {
            os: std::env::consts::OS,
            // SAFETY: geteuid has no preconditions.
            root: unsafe { libc::geteuid() } == 0,
            tools: Tools::from_env(),
        }
    }
}

/// How a package gets on this machine, or off it.
pub(crate) struct Plan {
    /// The command. Empty when the package tool of this machine is not known.
    pub argv: Vec<String>,
    /// Why the person has to run it. `None`: orch does.
    pub by_hand: Option<MessageKey>,
}

/// What the machine has of a package.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Seen {
    /// It is there, in this version.
    Here(String),
    Gone,
    /// No tool here could tell.
    Unknown,
}

impl Seen {
    fn here(version: &str) -> Self {
        Self::Here(py_prefix(clean_text(version).trim(), 100).to_owned())
    }
}

/// Why a package is not there after a yes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Failure {
    pub why: MessageKey,
    /// The end of what the tool said.
    pub said: String,
    #[serde(default)]
    pub at: f64,
}

impl Failure {
    fn new(why: MessageKey, said: &[u8]) -> Self {
        let said = clean_text(&tail(said).join("\n"));
        let early = said.chars().count().saturating_sub(SAID_MAX_CHARS);
        Self {
            why,
            said: said.chars().skip(early).collect(),
            at: 0.0,
        }
    }
}

impl Machine {
    pub(crate) fn plan(&self, asked: &MissingDependency) -> Plan {
        use PackageChange::{Remove, Upgrade};
        let apt = self.os == "linux" && self.tools.find("apt-get").is_some();
        if !apt && self.os != "macos" {
            return Plan {
                argv: Vec::new(),
                by_hand: Some(MessageKey::PackageByHandOtherSystem),
            };
        }
        let by_hand = if !apt && self.tools.find("brew").is_none() {
            Some(MessageKey::PackageByHandNoBrew)
        } else if asked.change == Remove {
            Some(MessageKey::PackageByHandRemove)
        } else if asked.version_spec.is_some() {
            Some(MessageKey::PackageByHandVersion)
        } else if apt && !self.root {
            Some(MessageKey::PackageByHandNotRoot)
        } else {
            None
        };
        let name = &asked.name;
        let mut argv = Vec::new();
        if apt {
            if !self.root {
                argv.push("sudo");
            }
            argv.push("apt-get");
            argv.push(if asked.change == Remove {
                "remove"
            } else {
                "install"
            });
            if asked.change == Upgrade {
                argv.push("--only-upgrade");
            }
            if by_hand.is_none() {
                // A yes to this package is none to the removal of others. Without the last a
                // name that apt does not know is a pattern of others.
                argv.extend(["--yes", "--no-remove"]);
                argv.extend(["-o", "APT::Cmd::Pattern-Only=true"]);
            }
        } else {
            argv.push("brew");
            argv.push(match asked.change {
                Remove => "uninstall",
                Upgrade => "upgrade",
                _ => "install",
            });
            argv.push("--formula");
        }
        let mut argv: Vec<String> = argv.into_iter().map(str::to_owned).collect();
        // The name with its tap: the same name of another tap is another program.
        argv.push(if apt {
            name.clone()
        } else {
            format!("homebrew/core/{name}")
        });
        Plan { argv, by_hand }
    }

    fn command(&self, program: &str) -> Option<Command> {
        Some(command(&self.tools.find(program)?, Path::new("/")))
    }

    fn ask(&self, program: &str, args: &[&str], stopped: &dyn Fn() -> bool) -> Option<Vec<u8>> {
        let mut cmd = self.command(program)?;
        cmd.args(args);
        let output = execute(cmd, LOOK, ANSWER_MAX, false, stopped).ok()?;
        (output.exit == 0).then_some(output.stdout)
    }

    /// What Homebrew has of `name`, or why that is not enough, and when that was installed. A
    /// version is in its folder before it can be used: the link comes last, and a keg-only formula
    /// never gets one.
    fn brew(&self, name: &str, stopped: &dyn Fn() -> bool) -> (Result<Seen, MessageKey>, i64) {
        let told = self.ask("brew", &["info", "--json=v2", "--formula", name], stopped);
        let told: Value = told
            .and_then(|text| serde_json::from_slice(&text).ok())
            .unwrap_or_default();
        let formula = &told["formulae"][0];
        let Some(versions) = formula["installed"].as_array() else {
            return (Ok(Seen::Unknown), 0);
        };
        let Some(last) = versions.last() else {
            return (Ok(Seen::Gone), 0);
        };
        let usable = match formula["linked_keg"].as_str() {
            None if formula["keg_only"] == true => last["version"].as_str(),
            linked => linked,
        };
        let seen = usable.map_or(Err(MessageKey::PackageFailedPartly), |v| Ok(Seen::here(v)));
        (seen, last["time"].as_i64().unwrap_or(0))
    }

    /// What dpkg has of `name`. With `provided` another package that provides it counts too: apt
    /// installs one for a name that is no package itself.
    fn dpkg(&self, name: &str, provided: bool, stopped: &dyn Fn() -> bool) -> Seen {
        let format = "--showformat=${db:Status-Status} ${Version} ${Package} ${Provides}\\n";
        let Some(told) = self.ask("dpkg-query", &["--show", format], stopped) else {
            return Seen::Unknown;
        };
        let told = String::from_utf8_lossy(&told);
        // `installed 1:1.3 zlib1g-dev libz-dev (= 1:1.3), other-name`
        let installed: Vec<_> = told
            .lines()
            .filter_map(|line| line.strip_prefix("installed ")?.split_once(' '))
            .map(|(version, rest)| (version, rest.split_once(' ').unwrap_or((rest, ""))))
            .collect();
        if let Some((version, _)) = installed.iter().find(|(_, (package, _))| *package == name) {
            return Seen::here(version);
        }
        let gives = |names: &str| {
            let mut names = names.split(',').map(|n| n.split_whitespace().next());
            names.any(|n| n == Some(name))
        };
        installed
            .iter()
            .find(|(_, (_, names))| provided && gives(names))
            .map_or(Seen::Gone, |(version, (package, _))| {
                Seen::here(&format!("{version} of {package}"))
            })
    }
}

/// The work after a yes: the installation, and the look whether the package is there.
pub(super) struct Job {
    pub machine: Machine,
    pub paths: StatePaths,
    pub asked: MissingDependency,
    pub cancel: Arc<AtomicBool>,
    pub timeout: Duration,
}

impl Job {
    /// What the machine has afterwards, nothing when it was stopped.
    pub(super) fn run(&self) -> Option<Result<Seen, Failure>> {
        let done = self.make();
        (!self.stopped()).then_some(done)
    }

    fn stopped(&self) -> bool {
        self.cancel.load(Ordering::Relaxed) || pending_stop(&self.paths)
    }

    fn make(&self) -> Result<Seen, Failure> {
        let plan = self.machine.plan(&self.asked);
        let remove = self.asked.change == PackageChange::Remove;
        let seen = match plan.by_hand {
            None => self.install(&plan.argv)?,
            Some(_) => self.look(!remove),
        };
        let why = match seen {
            Ok(Seen::Here(_)) | Err(_) if remove => MessageKey::PackageFailedStillThere,
            Ok(Seen::Gone) if !remove => MessageKey::PackageFailedNotFound,
            Ok(seen) => return Ok(seen),
            Err(why) => why,
        };
        Err(Failure::new(why, b""))
    }

    /// What the machine has, or why that is not enough. `provided`: see [`Machine::dpkg`].
    fn look(&self, provided: bool) -> Result<Seen, MessageKey> {
        let (name, stopped) = (&self.asked.name, || self.stopped());
        if self.machine.os != "macos" {
            return Ok(self.machine.dpkg(name, provided, &stopped));
        }
        let (seen, time) = self.machine.brew(name, &stopped);
        let there = matches!(seen, Ok(Seen::Here(_)) | Err(_));
        if there && self.cut().exists() && !self.put_right(time) {
            return Err(MessageKey::PackageFailedPartly);
        }
        seen
    }

    /// Whether the person installed the package anew since orch first saw what its own
    /// installation left at the cut. That it did is kept in the mark, by the `time` of what it saw.
    fn put_right(&self, time: i64) -> bool {
        let first = fs::read_to_string(self.cut()).ok();
        match first.and_then(|text| text.parse::<i64>().ok()) {
            Some(first) if first != time => fs::remove_file(self.cut()).is_ok(),
            Some(_) => false,
            None => {
                let _ = fs::write(self.cut(), time.to_string());
                false
            }
        }
    }

    /// Stands from the start of an installation until the tool ends by itself. Homebrew does not
    /// tell a package whose last steps were cut off from a whole one.
    fn cut(&self) -> PathBuf {
        let name = format!("system-package-{}.cut", self.asked.name);
        self.paths.root.join(name)
    }

    fn install(&self, argv: &[String]) -> Result<Result<Seen, MessageKey>, Failure> {
        let not_started = |_| Failure::new(MessageKey::PackageFailedNotStarted, b"");
        let lock = self.paths.root.join("system-packages.lock");
        let lock = File::create(lock).map_err(not_started)?;
        let end = Instant::now() + self.timeout;
        let mut waited = false;
        let output = loop {
            // The installation of a manager that is gone may go on. Two at once would be wrong,
            // and it may leave nothing to do.
            if !locked(&lock) {
                if waited {
                    let _ = fs::remove_file(self.cut());
                }
                if self.asked.change == PackageChange::Add
                    && let seen @ (Ok(Seen::Here(_)) | Err(_)) = self.look(false)
                {
                    return Ok(seen);
                }
                File::create(self.cut()).map_err(not_started)?;
                break self.execute(argv, &lock);
            }
            waited = true;
            if self.stopped() {
                break Err(Problem::Infra);
            }
            if Instant::now() >= end {
                break Err(Problem::TimedOut);
            }
            std::thread::sleep(Duration::from_millis(200));
        };
        if output.is_ok() {
            let _ = fs::remove_file(self.cut());
        }
        match output {
            Ok(Output { exit: 0, .. }) => Ok(self.look(true)),
            Ok(Output { stdout, .. }) => Err(Failure::new(MessageKey::PackageFailedError, &stdout)),
            Err(Problem::TimedOut) => Err(Failure::new(MessageKey::PackageFailedTimedOut, b"")),
            Err(Problem::Killed(_)) => Err(Failure::new(MessageKey::PackageFailedError, b"")),
            Err(_) => Err(Failure::new(MessageKey::PackageFailedNotStarted, b"")),
        }
    }

    fn execute(&self, argv: &[String], lock: &File) -> Result<Output, Problem> {
        let (program, args) = argv.split_first().ok_or(Problem::NoRunner)?;
        let mut cmd = self.machine.command(program).ok_or(Problem::NoRunner)?;
        cmd.args(args).env("DEBIAN_FRONTEND", "noninteractive");
        let lock = lock.as_raw_fd();
        // SAFETY: fcntl is async-signal-safe, and the caller keeps `lock` open.
        unsafe {
            cmd.pre_exec(move || hold(lock));
        }
        execute(cmd, self.timeout, TAIL, true, &|| self.stopped())
    }
}

fn whole_file() -> libc::flock {
    // SAFETY: every field is a number, for which zero is valid: the file from its start to its end.
    let mut range: libc::flock = unsafe { std::mem::zeroed() };
    range.l_type = libc::F_WRLCK as _;
    range
}

/// Take the lock for this process and keep it over exec. It is one of the process alone: it goes
/// when the package tool ends, whatever service the tool started.
fn hold(lock: i32) -> io::Result<()> {
    let range = whole_file();
    // SAFETY: `lock` is open and `range` is a valid lock.
    let held = unsafe {
        libc::fcntl(lock, libc::F_SETLK, &range) != -1 && libc::fcntl(lock, libc::F_SETFD, 0) != -1
    };
    held.then_some(()).ok_or_else(io::Error::last_os_error)
}

fn locked(lock: &File) -> bool {
    let mut range = whole_file();
    // SAFETY: `lock` is open and `range` is a valid lock, which the call may write to.
    let told = unsafe { libc::fcntl(lock.as_raw_fd(), libc::F_GETLK, &mut range) };
    // It writes the lock that stands in the way, or that there is none.
    told != -1 && range.l_type == whole_file().l_type
}

#[cfg(test)]
pub(super) mod tests {
    use std::fs;

    use orch_contract::Ecosystem;

    use super::*;
    use crate::test_program::install;

    /// A machine with the programs of this test in a temp folder, and a state root.
    pub(in crate::manager) struct Fake {
        pub root: tempfile::TempDir,
        pub machine: Machine,
    }

    /// Homebrew with one package at most: `has` is its version, which is not linked where there is
    /// `unlinked`. An installation waits for `go` where there is `slow`, with the package in its
    /// folder where there is `poured` too. It fails where there is `broken`, and at the link where
    /// there is `conflict`. `time` is when the package was installed, 1 without it.
    const BREW: &str = r#"#!/bin/sh
cd "$HERE" && echo "$*" >> brew.log
read -r answer && exit 9
if [ "$1" = info ]; then
  installed= linked=null keg_only=false
  [ -e has ] && installed="{\"version\":\"$(cat has)\",\"time\":$(cat time 2>/dev/null || echo 1)}" && linked="\"$(cat has)\""
  [ -e unlinked ] && linked=null
  [ -e keg_only ] && linked=null keg_only=true
  echo "{\"formulae\":[{\"installed\":[$installed],\"linked_keg\":$linked,\"keg_only\":$keg_only}]}"
  exit 0
fi
[ "$1" = install ] && [ -e has ] && { echo "Warning: it is already installed"; exit 0; }
[ -e poured ] && echo 7.1 > has
while [ -e slow ] && [ ! -e go ]; do sleep 0.02; done
[ -e broken ] && { echo "Error: no route, ghp_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" >&2; exit 1; }
[ -e lying ] || echo 7.1 > has
[ -e conflict ] && { touch unlinked; echo "Error: The brew link step did not complete"; exit 1; }
exit 0
"#;

    impl Fake {
        pub(in crate::manager) fn mac() -> Self {
            Self::new("macos", false, &[("brew", BREW)])
        }

        pub(in crate::manager) fn new(
            os: &'static str,
            root: bool,
            programs: &[(&str, &str)],
        ) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let bin = dir.path().join("bin");
            fs::create_dir(&bin).unwrap();
            for (name, text) in programs {
                let here = dir.path().to_str().unwrap();
                install(&bin.join(name), &text.replace("$HERE", here));
            }
            let tools = Tools::new(bin.into());
            Self {
                root: dir,
                machine: Machine { os, root, tools },
            }
        }

        pub(in crate::manager) fn put(&self, name: &str, text: &str) {
            fs::write(self.root.path().join(name), text).unwrap();
        }

        pub(in crate::manager) fn has(&self, name: &str) -> bool {
            self.root.path().join(name).exists()
        }

        /// How often brew was asked to `verb`.
        pub(in crate::manager) fn runs(&self, verb: &str) -> usize {
            let log = fs::read_to_string(self.root.path().join("brew.log")).unwrap_or_default();
            log.lines().filter(|line| line.starts_with(verb)).count()
        }

        fn job(&self, asked: MissingDependency) -> Job {
            Job {
                machine: self.machine.clone(),
                paths: StatePaths::new(self.root.path()),
                asked,
                cancel: Arc::default(),
                timeout: Duration::from_secs(60),
            }
        }
    }

    pub(in crate::manager) fn asked(name: &str, change: PackageChange) -> MissingDependency {
        MissingDependency {
            ecosystem: Ecosystem::System,
            name: name.to_owned(),
            version_spec: None,
            change,
            reason: "video".to_owned(),
        }
    }

    fn until(what: impl Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(30);
        while !what() {
            assert!(Instant::now() < end, "it did not happen");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn orch_runs_only_what_needs_no_rights_and_has_one_meaning() {
        use MessageKey::{
            PackageByHandNoBrew as NoBrew, PackageByHandNotRoot as NotRoot,
            PackageByHandOtherSystem as Other, PackageByHandRemove as ByRemove,
            PackageByHandVersion as Version,
        };
        use PackageChange::{Add, Remove, Upgrade};
        let mac = Fake::mac();
        let bare = Fake::new("macos", false, &[]);
        let apt = [("apt-get", "")];
        let root = Fake::new("linux", true, &apt);
        let user = Fake::new("linux", false, &apt);
        let fedora = Fake::new("linux", true, &[]);
        for (fake, change, version, line, by_hand) in [
            (
                &mac,
                Add,
                None,
                "brew install --formula homebrew/core/ffmpeg",
                None,
            ),
            (
                &mac,
                Upgrade,
                None,
                "brew upgrade --formula homebrew/core/ffmpeg",
                None,
            ),
            (
                &mac,
                Remove,
                None,
                "brew uninstall --formula homebrew/core/ffmpeg",
                Some(ByRemove),
            ),
            (
                &mac,
                Add,
                Some("7"),
                "brew install --formula homebrew/core/ffmpeg",
                Some(Version),
            ),
            (
                &bare,
                Add,
                None,
                "brew install --formula homebrew/core/ffmpeg",
                Some(NoBrew),
            ),
            (
                &root,
                Add,
                None,
                "apt-get install --yes --no-remove -o APT::Cmd::Pattern-Only=true ffmpeg",
                None,
            ),
            (
                &root,
                Upgrade,
                None,
                "apt-get install --only-upgrade --yes --no-remove -o APT::Cmd::Pattern-Only=true \
                 ffmpeg",
                None,
            ),
            (&root, Remove, None, "apt-get remove ffmpeg", Some(ByRemove)),
            (
                &user,
                Add,
                None,
                "sudo apt-get install ffmpeg",
                Some(NotRoot),
            ),
            (&fedora, Add, None, "", Some(Other)),
        ] {
            let plan = fake.machine.plan(&MissingDependency {
                version_spec: version.map(str::to_owned),
                ..asked("ffmpeg", change)
            });
            assert_eq!(
                (plan.argv.join(" ").as_str(), plan.by_hand),
                (line, by_hand)
            );
            assert!(plan.by_hand.is_some() || !plan.argv.contains(&"sudo".to_owned()));
        }
    }

    #[test]
    fn a_package_is_said_to_be_there_only_when_the_machine_says_so() {
        let fake = Fake::mac();
        let run = |fake: &Fake, change| fake.job(asked("ffmpeg", change)).run().unwrap();
        let here = || Ok(Seen::Here("7.1".to_owned()));
        assert_eq!(run(&fake, PackageChange::Add), here());
        assert_eq!(fake.runs("install --formula homebrew/core/ffmpeg"), 1);
        // It is there: nothing to install. A newer version is another matter.
        assert_eq!(run(&fake, PackageChange::Add), here());
        assert_eq!(run(&fake, PackageChange::Upgrade), here());
        assert_eq!((fake.runs("install"), fake.runs("upgrade")), (1, 1));
        // The person did not remove it yet.
        let still = run(&fake, PackageChange::Remove).unwrap_err();
        assert_eq!(still.why, MessageKey::PackageFailedStillThere);
        assert_eq!(fake.runs("uninstall"), 0);
        fs::remove_file(fake.root.path().join("has")).unwrap();
        assert_eq!(run(&fake, PackageChange::Remove), Ok(Seen::Gone));

        fake.put("lying", "");
        let gone = run(&fake, PackageChange::Add).unwrap_err();
        assert_eq!(gone.why, MessageKey::PackageFailedNotFound);

        fake.put("broken", "");
        let failed = run(&fake, PackageChange::Add).unwrap_err();
        assert_eq!(failed.why, MessageKey::PackageFailedError);
        assert!(
            failed.said.starts_with("Error: no route"),
            "{}",
            failed.said
        );
        assert!(!failed.said.contains("ghp_a"), "{}", failed.said);
    }

    #[test]
    fn apt_installs_for_root_and_dpkg_tells_what_is_there() {
        let programs = [
            (
                "apt-get",
                "#!/bin/sh\necho \"$DEBIAN_FRONTEND $*\" > $HERE/apt.log\n",
            ),
            (
                "dpkg-query",
                "#!/bin/sh\necho 'installed 1.0 other ffmpeg-doc, ffmpeg-dev (= 2)'\n\
                 [ -e $HERE/apt.log ] && echo 'installed 7:5.1.6-0 ffmpeg ' && exit\n\
                 echo 'config-files 7:5.1.5-0 ffmpeg '\n",
            ),
        ];
        let fake = Fake::new("linux", true, &programs);
        let seen = fake.job(asked("ffmpeg", PackageChange::Add)).run();
        assert_eq!(seen, Some(Ok(Seen::Here("7:5.1.6-0".to_owned()))));
        let ran = fs::read_to_string(fake.root.path().join("apt.log")).unwrap();
        assert_eq!(
            ran,
            "noninteractive install --yes --no-remove -o APT::Cmd::Pattern-Only=true ffmpeg\n"
        );
        // apt took the package that provides a name of no package, or the person had it before.
        for (root, runs) in [(true, true), (false, false)] {
            let fake = Fake::new("linux", root, &programs);
            let seen = fake.job(asked("ffmpeg-dev", PackageChange::Add)).run();
            assert_eq!(seen, Some(Ok(Seen::Here("1.0 of other".to_owned()))));
            assert_eq!(fake.has("apt.log"), runs);
        }
        let gone = fake.job(asked("ffmpeg-dev", PackageChange::Remove)).run();
        assert_eq!(gone, Some(Ok(Seen::Gone)), "it was never a package here");
        // Nothing here knows what this machine has.
        let other = Fake::new("linux", false, &[]);
        let seen = other.job(asked("ffmpeg", PackageChange::Add)).run();
        assert_eq!(seen, Some(Ok(Seen::Unknown)));
    }

    #[test]
    fn an_installation_that_outlived_its_manager_is_waited_for_and_not_made_twice() {
        let fake = Fake::mac();
        fake.put("slow", "");
        let first = fake.job(asked("ffmpeg", PackageChange::Add));
        let second = fake.job(asked("ffmpeg", PackageChange::Add));
        std::thread::scope(|scope| {
            // Nobody is left to note that it ended.
            let first = scope.spawn(|| {
                let lock = File::create(first.paths.root.join("system-packages.lock")).unwrap();
                File::create(first.cut()).unwrap();
                let argv = first.machine.plan(&first.asked).argv;
                first.execute(&argv, &lock).map(|output| output.exit)
            });
            until(|| fake.runs("install") == 1);
            let second = scope.spawn(|| second.run());
            std::thread::sleep(Duration::from_millis(400));
            assert!(!second.is_finished());
            fake.put("go", "");
            let here = Some(Ok(Seen::Here("7.1".to_owned())));
            assert_eq!(first.join().unwrap(), Ok(0));
            assert_eq!(second.join().unwrap(), here);
        });
        assert_eq!(fake.runs("install"), 1);
    }

    #[test]
    fn what_an_installation_left_half_done_is_not_said_to_be_there() {
        let add = |fake: &Fake| fake.job(asked("ffmpeg", PackageChange::Add)).run().unwrap();
        let why = |fake: &Fake| add(fake).unwrap_err().why;
        let here = || Ok(Seen::Here("7.1".to_owned()));
        // The link failed. Another yes changes nothing until the person did something about it.
        let fake = Fake::mac();
        fake.put("conflict", "");
        assert_eq!(why(&fake), MessageKey::PackageFailedError);
        assert_eq!(why(&fake), MessageKey::PackageFailedPartly);
        fs::remove_file(fake.root.path().join("unlinked")).unwrap();
        assert_eq!(add(&fake), here());

        // It was stopped after the package came to its folder: linked, but maybe not set up.
        let fake = Fake::mac();
        fake.put("slow", "");
        fake.put("poured", "");
        let job = fake.job(asked("ffmpeg", PackageChange::Add));
        std::thread::scope(|scope| {
            let running = scope.spawn(|| job.run());
            until(|| fake.has("has"));
            job.cancel.store(true, Ordering::Relaxed);
            assert_eq!(running.join().unwrap(), None);
        });
        fake.put("go", "");
        assert_eq!(why(&fake), MessageKey::PackageFailedPartly);
        assert_eq!(why(&fake), MessageKey::PackageFailedPartly);
        assert_eq!(fake.runs("install"), 1);
        // The person removed it and installed it anew: orch has nothing left to do.
        fake.put("time", "2");
        assert_eq!(add(&fake), here());
        assert_eq!(add(&fake), here());
        assert_eq!(fake.runs("install"), 1);

        // Cut off again, and this time the person only removed it.
        let cut = fake.job(asked("ffmpeg", PackageChange::Add)).cut();
        fs::write(&cut, "").unwrap();
        assert_eq!(why(&fake), MessageKey::PackageFailedPartly);
        fs::remove_file(fake.root.path().join("has")).unwrap();
        assert_eq!(add(&fake), here());
        assert_eq!((fake.runs("install"), cut.exists()), (2, false));

        // A keg-only formula is never linked.
        let fake = Fake::mac();
        fake.put("keg_only", "");
        assert_eq!(add(&fake), here());
    }

    #[test]
    fn an_installation_ends_at_its_time_and_at_a_stop() {
        let fake = Fake::mac();
        fake.put("slow", "");
        let job = Job {
            timeout: Duration::from_millis(300),
            ..fake.job(asked("ffmpeg", PackageChange::Add))
        };
        let late = job.run().unwrap().unwrap_err();
        assert_eq!(late.why, MessageKey::PackageFailedTimedOut);

        // The stop of the one goal, and the one of everything.
        let stops: [&dyn Fn(&Job); 2] = [&|job| job.cancel.store(true, Ordering::Relaxed), &|_| {
            fake.put("stop-request", "")
        }];
        for (at, stop) in stops.into_iter().enumerate() {
            let job = fake.job(asked("ffmpeg", PackageChange::Add));
            std::thread::scope(|scope| {
                let running = scope.spawn(|| job.run());
                until(|| fake.runs("install") == at + 2);
                stop(&job);
                assert_eq!(running.join().unwrap(), None);
            });
        }
        // What was stopped goes on no longer.
        fake.put("go", "");
        std::thread::sleep(Duration::from_millis(200));
        assert!(!fake.has("has"));
    }
}
