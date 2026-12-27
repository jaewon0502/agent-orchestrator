//! `orch` as a person types it (DESIGN.md §22.3, §22.4, §23.1): nothing is made before the
//! first Enter, then the manager starts in a session of its own and the screen opens, and a
//! sentence becomes a goal. Every CLI here is a script and every folder is temporary.

#[path = "../src/test_program.rs"]
mod test_program;

use std::ffi::OsStr;
use std::fs;
use std::hash::{BuildHasher, RandomState};
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use orch_engine::state::StatePaths;

const ORCH: &str = env!("CARGO_BIN_EXE_orch");
const WAIT: Duration = Duration::from_secs(60);

/// The fixed part of a message before its first placeholder, as printed in Korean.
fn ko(key: &str) -> String {
    let table: toml::Table = include_str!("../messages/ko.toml").parse().unwrap();
    let text = table[key].as_str().unwrap();
    text.split('{').next().unwrap().to_owned()
}

/// A message with `value` in its first placeholder, as printed in Korean, up to the next one.
fn about(key: &str, value: &str) -> String {
    let table: toml::Table = include_str!("../messages/ko.toml").parse().unwrap();
    let (before, rest) = table[key].as_str().unwrap().split_once('{').unwrap();
    let after = rest.split_once('}').unwrap().1;
    format!("{before}{value}{}", after.split('{').next().unwrap())
}

/// A text of the screens in Korean, without its spaces.
fn on_screen(key: &str) -> String {
    let texts = include_str!("../../orch-tui/locales/ko.toml");
    let line = texts
        .lines()
        .find_map(|l| l.strip_prefix(key)?.strip_prefix(" = "));
    let text: String = serde_json::from_str(line.unwrap()).unwrap();
    text.replace(' ', "")
}

struct Home(PathBuf);

/// A command at a terminal, with what it wrote so far and a way to type.
struct Typed<'a> {
    home: &'a Home,
    out: PathBuf,
    keys: Option<ChildStdin>,
}

/// A test that fails leaves its command waiting for keys, so its terminal is closed here.
impl Drop for Typed<'_> {
    fn drop(&mut self) {
        let pid = fs::read_to_string(self.out.with_extension("pid")).ok();
        let pid = pid.and_then(|p| p.trim().parse::<libc::pid_t>().ok());
        if let Some(pid) = pid.filter(|_| !self.out.with_extension("rc").exists()) {
            // SAFETY: the command this test started, which has not ended.
            unsafe { libc::kill(pid, libc::SIGHUP) };
        }
    }
}

impl Typed<'_> {
    fn text(&self) -> String {
        String::from_utf8_lossy(&fs::read(self.out.with_extension("out")).unwrap_or_default())
            .into_owned()
    }

    fn until(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + WAIT;
        while !done(self) {
            if Instant::now() >= deadline {
                // Read after `seen`, so what it wrote once its input ended is there too.
                let seen = self.seen();
                panic!("no {what} in:\n{}\n{seen}", self.text());
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// What tells a silent terminal apart: whether the command ends once its input does, what
    /// the manager shows now (the lease, the run mode, the goals) and what it logged.
    fn seen(&mut self) -> String {
        drop(self.keys.take());
        let rc = self.out.with_extension("rc");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !rc.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        let ended = fs::read_to_string(rc).map_or_else(|_| "no".into(), |c| c.trim().to_owned());
        let status = self.home.status();
        let log = fs::read_to_string(self.home.state().join("manager.log"));
        format!("ended: {ended}\nstatus: {status:?}\nmanager.log: {log:?}")
    }

    /// The screen drew the text `key`. It skips over the cells that were blank before, so the
    /// moves between them and the spaces do not count.
    fn draws(&mut self, key: &str) {
        let want = on_screen(key);
        self.until(key, |t| {
            let text = t.text();
            let mut parts = text.split('\u{1b}');
            let mut drawn = parts.next().unwrap_or_default().to_owned();
            for part in parts {
                let end = part.find(|c: char| c.is_ascii_alphabetic());
                drawn.push_str(end.map_or("", |i| &part[i + 1..]));
            }
            drawn.replace(' ', "").contains(&want)
        });
    }

    fn shows(&mut self, text: &str) {
        self.until(text, |t| t.text().contains(text));
    }

    /// `kind` is the one thing the manager behind this screen has for the person to decide.
    fn waits_for(&mut self, kind: &str) {
        self.until(kind, |t| {
            let doc: serde_json::Value =
                serde_json::from_str(&t.home.status().0).unwrap_or_default();
            let rows = doc["todo"].as_array();
            rows.is_some_and(|rows| rows.len() == 1 && rows[0]["kind"] == kind)
        });
    }

    /// What came since the screen took the terminal.
    fn screen(&self) -> String {
        let text = self.text();
        text.split_once("\u{1b}[?1049h")
            .map_or_else(String::new, |s| s.1.to_owned())
    }

    /// The screen is there: it switched to the alternate screen and drew its first page, which
    /// names the key of a full stop. One that first asks where the cursor is gets a terminal's
    /// answer.
    fn opens(&mut self) {
        let asks = |s: &str| s.contains("\u{1b}[6n");
        self.until("screen", |t| {
            let screen = t.screen();
            asks(&screen) || screen.contains('!')
        });
        if asks(&self.screen()) {
            self.types("\u{1b}[1;1R");
        }
    }

    fn types(&mut self, keys: &str) {
        let to = self.keys.as_mut().unwrap();
        to.write_all(keys.as_bytes()).unwrap();
    }

    /// Enter on the first-run page, once it was there long enough to be read.
    fn starts(&mut self) {
        thread::sleep(Duration::from_millis(900));
        self.types("\r");
    }

    /// Leave a home without a goal, whose line takes `q` for a letter until its Enter.
    fn quits(&mut self) {
        self.types("q\r");
    }

    /// Leave with `q` and answer the question of the screen, which comes once the screen shows
    /// what is under way.
    fn leaves(mut self, choice: &str, said: &str) {
        self.until("the goal", |t| t.screen().contains("G1"));
        // The home may know the goal before the screen may act. Until then the terminal asks.
        self.draws("ui.operate.keys.new");
        self.types("q");
        self.shows("[1]");
        self.types(choice);
        self.shows(said);
        let (code, text) = self.ends();
        assert_eq!(code, 0, "{text}");
        assert!(!text.contains(&ko("leave_ask")), "{text}");
    }

    fn ends(mut self) -> (i32, String) {
        drop(self.keys.take());
        let rc = self.out.with_extension("rc");
        self.until("end", |_| rc.exists());
        let code = fs::read_to_string(rc).unwrap().trim().parse().unwrap();
        (code, self.text())
    }
}

fn script(path: &Path, text: &str) {
    test_program::install(path, text);
}

/// `probe` with the JUnit report the checks ask a pytest for first.
fn probe_with_report(probe: &str) -> String {
    let report = r#"for a in "$@"; do case "$a" in --junitxml=*) cat > "${a#--junitxml=}" <<'EOF'
<testsuite name="pytest" tests="2" errors="0" failures="1" skipped="0">
  <testcase classname="test_probe" file="test_probe.py" name="test_ready"/>
  <testcase classname="test_probe" file="test_probe.py" name="test_red"><failure message="red">red</failure></testcase>
</testsuite>
EOF
;; esac; done
printf"#;
    probe.replacen("\nprintf", &format!("\n{report}"), 1)
}

impl Home {
    fn new() -> Self {
        let id = RandomState::new().hash_one(());
        // Under /tmp: a socket path must stay short on macOS.
        let root = Path::new("/tmp").join(format!("orch-entry-{id:016x}"));
        let mut dirs = fs::DirBuilder::new();
        dirs.mode(0o700).recursive(true).create(&root).unwrap();
        let home = Self(root.canonicalize().unwrap());
        for dir in ["bin", "ran", "work/.venv/bin"] {
            dirs.create(home.0.join(dir)).unwrap();
        }
        // The machine's own Python may have pytest.
        for name in ["python3", "python"] {
            script(&home.0.join("bin").join(name), "#!/bin/sh\nexit 1\n");
        }
        // The terminal `script` makes has no size, and a screen draws nothing on that.
        script(
            &home.start(),
            &format!(
                "#!/bin/sh\necho $$ > \"$ENTRY_PID\"\nstty rows 30 cols 120\nexec '{ORCH}' \"$@\"\n"
            ),
        );
        home
    }

    /// A Python of the folder that says it has pytest.
    fn python(&self) {
        let probe = "#!/bin/sh\nif [ \"$1\" = \"-I\" ]; then printf 'os sys\\n'; exit 0; fi\nprintf '\\nVERSIONS 3.12.0 8.0.0\\nROOT json re\\nSRC\\n'\nexit 1\n";
        script(
            &self.0.join("work/.venv/bin/python"),
            &probe_with_report(probe),
        );
    }

    /// A logged-in Claude Code of a tested version that answers no call.
    fn claude(&self) {
        script(
            &self.0.join("bin/claude"),
            "#!/bin/sh\ncase \"$1\" in\n--version) echo '2.1.337 (Claude Code)';;\nauth) exit 0;;\n*) exit 1;;\nesac\n",
        );
    }

    /// `orch` at a terminal that has a size.
    fn start(&self) -> PathBuf {
        self.0.join("start")
    }

    fn state(&self) -> PathBuf {
        self.0.join("state")
    }

    fn command(&self, program: &str) -> Command {
        let mut cmd = Command::new(program);
        cmd.env_clear()
            .env("ORCH_STATE_HOME", self.state())
            .env("ORCH_CONFIG_HOME", self.0.join("config"))
            .env("HOME", &self.0)
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.0.join("bin").display()),
            )
            .env("SHELL", "/bin/sh")
            .env("TERM", "xterm-256color")
            .env("LANG", "ko_KR.UTF-8")
            .current_dir(self.0.join("work"))
            .stdin(Stdio::null());
        cmd
    }

    /// Run `job` with `words` in a shell of its own, out of this test's ancestry: the shell that
    /// starts it exits, so an agent CLI that runs the tests is not above it (§2.1). The job
    /// begins once that shell is gone, and reads what is written here from its descriptor 3.
    fn apart(mut shell: Command, job: &str, words: &[&OsStr]) -> (Child, ChildStdin) {
        // SAFETY: setsid is async-signal-safe and touches no memory of this process.
        unsafe {
            shell.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        // A job of a shell without job control reads nothing unless told to.
        let mut shell = shell
            .arg("-c")
            .arg(format!("exec 3<&0; ( read -r go <&3; {job} ) &"))
            .args(words)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        // Held open, the job has no end of input.
        let mut keys = shell.stdin.take().unwrap();
        assert!(shell.wait().unwrap().success());
        keys.write_all(b"\n").unwrap();
        (shell, keys)
    }

    /// What `orch status --json` prints, and what it says when it is refused.
    fn status(&self) -> (String, String) {
        let mut shell = self.command("/bin/sh");
        shell.stdout(Stdio::piped()).stderr(Stdio::piped());
        let job = r#""$0" status --json 3<&-"#;
        let (shell, _keys) = Self::apart(shell, job, &[ORCH.as_ref()]);
        // Both stay open until the job ends.
        let out = shell.wait_with_output().unwrap();
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        (text(&out.stdout), text(&out.stderr))
    }

    /// `orch` with `args` at a terminal of its own, out of this test's ancestry.
    fn types_in(&self, folder: &str, args: &[&str]) -> Typed<'_> {
        self.types_at(&self.start(), folder, args)
    }

    /// The same at a terminal that cannot draw a screen.
    fn types_plain(&self, args: &[&str]) -> Typed<'_> {
        self.types_at(&self.plain(), "work", args)
    }

    /// `orch` at a terminal that cannot draw a screen.
    fn plain(&self) -> PathBuf {
        let plain = self.0.join("plain");
        script(
            &plain,
            &format!(
                "#!/bin/sh\necho $$ > \"$ENTRY_PID\"\nstty rows 30 cols 120\nTERM=dumb exec '{ORCH}' \"$@\"\n"
            ),
        );
        plain
    }

    fn types_at(&self, start: &Path, folder: &str, args: &[&str]) -> Typed<'_> {
        let id = RandomState::new().hash_one(());
        let out = self.0.join(format!("ran/{id:016x}"));
        let start = start.to_str().unwrap().to_owned();
        let mut words = vec!["script".to_owned()];
        if cfg!(target_os = "linux") {
            let line: Vec<String> = std::iter::once(&start.as_str())
                .chain(args)
                .map(|w| format!("'{w}'"))
                .collect();
            words.extend(["-qec".into(), line.join(" "), "/dev/null".into()]);
        } else {
            words.extend(["-q".into(), "/dev/null".into(), start]);
            words.extend(args.iter().map(|a| (*a).to_owned()));
        }
        let mut shell = self.command("/bin/sh");
        shell
            .current_dir(self.0.join(folder))
            .env("ENTRY_PID", out.with_extension("pid"))
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let job = r#"cat <&3 | "$@" >"$0.out" 2>&1; echo $? >"$0.tmp"; mv "$0.tmp" "$0.rc""#;
        let words: Vec<&OsStr> = std::iter::once(out.as_os_str())
            .chain(words.iter().map(OsStr::new))
            .collect();
        let (_, keys) = Self::apart(shell, job, &words);
        Typed {
            home: self,
            out,
            keys: Some(keys),
        }
    }

    fn types(&self, args: &[&str]) -> Typed<'_> {
        self.types_in("work", args)
    }

    /// Make the work folder a repository with one commit.
    fn repository(&self) {
        for args in [
            &["init", "-q", "-b", "main"][..],
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "first",
            ],
        ] {
            assert!(self.command("git").args(args).status().unwrap().success());
        }
    }

    /// Wait until `orch status` reads the store: no manager answers.
    #[track_caller]
    fn no_manager(&self) {
        let deadline = Instant::now() + WAIT;
        loop {
            let out = self.command(ORCH).arg("status").output().unwrap();
            if out.status.code() == Some(3) {
                return;
            }
            let log = fs::read_to_string(self.state().join("manager.log"));
            assert!(Instant::now() < deadline, "goes on: {out:?} {log:?}");
            thread::sleep(Duration::from_millis(100));
        }
    }

    fn untouched(&self) -> bool {
        !self.state().exists() && !self.0.join("config").exists()
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        // A manager this test started stops on the request file, whatever failed before.
        if self.state().is_dir() {
            let _ = fs::write(self.state().join("stop-request"), "0");
            let deadline = Instant::now() + Duration::from_secs(20);
            while self.state().join("sockets/human/orch.sock").exists() && Instant::now() < deadline
            {
                thread::sleep(Duration::from_millis(50));
            }
        }
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn nothing_is_made_until_the_machine_is_ready_and_the_person_agrees() {
    let home = Home::new();
    // Without a terminal: the status, and no start.
    let out = home.command(ORCH).output().unwrap();
    assert_eq!(out.status.code(), Some(4));
    let out = home.command(ORCH).arg("make a page").output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let out = home.command(ORCH).arg("statsu").output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    // There is nothing to stop, so no request waits for the first manager.
    let (code, text) = home.types(&["stop"]).ends();
    assert_eq!(code, 0, "{text}");
    assert!(text.contains(&ko("stop_nothing")), "{text}");
    assert!(home.untouched());

    // The first-run page says what is missing in place of Enter (§23.1).
    let mut orch = home.types(&[]);
    orch.draws("ui.operate.first.keys.fix");
    orch.types("\r\u{1b}");
    let (code, text) = orch.ends();
    assert_eq!(code, 1);
    assert!(text.contains(&ko("open_cancelled")), "{text}");
    // Where no page can be drawn, the same is said in plain text.
    let (code, text) = home.types_plain(&[]).ends();
    assert_eq!(code, 1);
    assert!(text.contains(&ko("open_no_cli")), "{text}");
    home.claude();
    let (code, text) = home.types(&["make a page"]).ends();
    assert_eq!(code, 1);
    assert!(text.contains(&ko("say_not_ready")), "{text}");
    // The folder's Python runs only once the person agreed.
    let mut orch = home.types(&[]);
    orch.shows("2.1.337");
    orch.starts();
    orch.shows(&ko("open_no_python"));
    assert_eq!(orch.ends().0, 1);

    home.python();
    let mut orch = home.types(&[]);
    orch.draws("ui.operate.first.same_vendor");
    orch.types("\u{1b}");
    let (code, text) = orch.ends();
    assert_eq!(code, 1);
    assert!(text.contains(&ko("open_cancelled")), "{text}");
    let mut orch = home.types_plain(&[]);
    orch.shows("2.1.337");
    orch.types("q\r");
    let (code, text) = orch.ends();
    assert_eq!(code, 1);
    assert!(text.contains(&ko("open_cancelled")), "{text}");
    assert!(home.untouched());

    // The check makes no installation either.
    let out = home.command(ORCH).arg("doctor").output().unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("claude 2.1.337"), "{text}");
    assert!(home.untouched());
}

/// §23.1: the CLI's own login runs on the person's terminal and the page comes back. Without a
/// login the home still opens and says that no route exists; one made since is offered there
/// as a change of the settings.
#[test]
fn a_login_starts_from_the_page_and_a_home_without_one_says_so() {
    let home = Home::new();
    home.python();
    home.repository();
    script(
        &home.0.join("bin/claude"),
        "#!/bin/sh\ncase \"$1 $2\" in\n'--version ') echo '2.1.337 (Claude Code)';;\n'auth status') test -e \"$HOME/in\" || { echo '{\"loggedIn\":false}'; exit 1; };;\n'auth login') echo TYPE-HERE; read answer; test \"$answer\" = me && : > \"$HOME/in\";;\n*) exit 1;;\nesac\n",
    );
    let mut orch = home.types(&[]);
    orch.draws("ui.operate.first.login_needed");
    orch.draws("ui.operate.first.no_roles");
    orch.types("l");
    orch.shows("TYPE-HERE");
    orch.types("me\r");
    orch.draws("ui.operate.first.logged_in");
    assert!(home.untouched());
    fs::remove_file(home.0.join("in")).unwrap();
    orch.types("\u{1b}");
    assert_eq!(orch.ends().0, 1);

    let mut orch = home.types(&[]);
    orch.draws("ui.operate.first.no_roles");
    orch.starts();
    orch.opens();
    orch.draws("todo.credential_missing.title");
    orch.quits();
    assert_eq!(orch.ends().0, 0);
    assert!(!home.0.join("config/control/routes.toml").exists());

    fs::write(home.0.join("in"), "").unwrap();
    let mut orch = home.types(&[]);
    orch.draws("ui.operate.first.same_vendor");
    orch.starts();
    orch.opens();
    // Nothing is applied until the person confirms it there, which is the one thing to do.
    orch.waits_for("control_apply");
    orch.quits();
    assert_eq!(orch.ends().0, 0);
    assert!(home.0.join("config/control/routes.toml").exists());
    let paths = StatePaths::new(home.state());
    assert!(
        orch_engine::manager::install::offerings(&paths)
            .unwrap()
            .is_empty()
    );
}

/// A manager that runs without a route is set up from plain text too, where the page cannot be
/// drawn (§23.1), and goes on running.
#[test]
fn a_login_made_beside_a_running_manager_is_taken_without_the_page() {
    let home = Home::new();
    home.python();
    home.repository();
    script(
        &home.0.join("bin/claude"),
        "#!/bin/sh\ncase \"$1 $2\" in\n'--version ') echo '2.1.337 (Claude Code)';;\n'auth status') test -e \"$HOME/in\" || { echo '{\"loggedIn\":false}'; exit 1; };;\n*) exit 1;;\nesac\n",
    );
    let mut orch = home.types(&[]);
    orch.draws("ui.operate.first.no_roles");
    orch.starts();
    orch.opens();
    orch.quits();
    assert_eq!(orch.ends().0, 0);
    let lock = || fs::read_to_string(home.state().join("manager.lock")).unwrap();
    let (manager, routes) = (lock(), home.0.join("config/control/routes.toml"));
    let question = ko("open_new").lines().next().unwrap().to_owned();

    fs::write(home.0.join("in"), "").unwrap();
    let mut orch = home.types_plain(&[]);
    orch.shows(&question);
    orch.types("q\r");
    let (code, text) = orch.ends();
    assert_eq!(code, 1);
    assert!(text.contains(&ko("open_cancelled")), "{text}");
    assert!(!routes.exists());

    let mut orch = home.types_plain(&[]);
    orch.shows(&question);
    orch.types("\r");
    orch.until("the routes", |_| routes.exists());
    // It waits to be confirmed, as a change of the settings does, and is not asked about again.
    orch.waits_for("control_apply");
    orch.opens();
    orch.quits();
    let (_, text) = orch.ends();
    assert!(!text.contains(&ko("open_starting")), "{text}");
    let written = fs::read_to_string(&routes).unwrap();
    let mut orch = home.types_plain(&[]);
    orch.opens();
    orch.quits();
    assert!(!orch.ends().1.contains(&question));
    assert_eq!(fs::read_to_string(&routes).unwrap(), written);
    assert_eq!(lock(), manager, "the same manager");
}

/// §6.3: `orch login` runs the CLI's own login in the managed folder, which only its owner can
/// open, and says whether it is logged in. A CLI the settings do not name yet is offered.
#[test]
fn a_managed_login_is_made_by_its_own_cli_and_can_be_asked_about() {
    let home = Home::new();
    home.claude();
    home.python();
    home.repository();
    // Each writes the homes it was started with, and takes what the person types.
    let login = "echo \"$HOME $CODEX_HOME\" >TYPED; echo TYPE-HERE; read answer; test \"$answer\" = me && : >in";
    script(
        &home.0.join("bin/codex"),
        &format!(
            "#!/bin/sh\ncase \"$*\" in\n--version) echo 'codex-cli 0.175.0';;\n'login status') if test -e \"$CODEX_HOME/in\"; then echo 'Logged in using ChatGPT'; else echo 'Not logged in'; exit 1; fi;;\n'debug models') echo '{{\"models\":[{{\"slug\":\"codex-test\",\"priority\":1,\"visibility\":\"list\"}}]}}';;\nlogin) cd \"$CODEX_HOME\"; {login};;\n*) exit 2;;\nesac\n"
        ),
    );
    script(
        &home.0.join("bin/agy"),
        &format!(
            "#!/bin/sh\ncase \"$1\" in\n--version) echo '1.5.25';;\nusage) test -e \"$HOME/in\" || exit 1; echo '{{\"status\":\"SUCCESS\",\"command\":{{\"name\":\"usage\",\"data\":{{\"groups\":[{{\"displayName\":\"G\",\"buckets\":[{{\"displayName\":\"B\",\"remainingFraction\":1}}]}}]}}}}}}';;\n'') {login};;\n*) exit 2;;\nesac\n"
        ),
    );
    let mut orch = home.types(&[]);
    orch.draws("ui.operate.first.same_vendor");
    orch.starts();
    orch.opens();
    orch.quits();
    assert_eq!(orch.ends().0, 0);

    for args in [
        &["login"][..],
        &["login", "claude"],
        &["login", "agy", "--home", "9"],
        &["login", "agy", "--status", "1"],
    ] {
        let out = home.command(ORCH).args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}");
    }
    // Nobody is there to type.
    let out = home.command(ORCH).args(["login", "agy"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(!home.state().join("agy-homes/1/TYPED").exists());

    for (harness, args) in [
        ("codex", &["login", "codex"][..]),
        ("agy", &["login", "agy"]),
    ] {
        let status = || {
            let mut asked = home.command(ORCH);
            let asked = asked.args(["login", harness, "--status"]).output().unwrap();
            asked.status.code()
        };
        assert_eq!(status(), Some(1), "{harness}");
        let mut orch = home.types(args);
        orch.shows(&ko(&format!("login_{harness}")));
        orch.shows("TYPE-HERE");
        orch.types("me\r");
        orch.shows(&about("open_found_more", harness));
        if harness == "codex" {
            orch.types("y\r");
            orch.shows(&about("open_added", harness));
        } else {
            orch.types("\r");
        }
        let (code, text) = orch.ends();
        assert_eq!(code, 0, "{text}");
        assert_eq!(status(), Some(0), "{harness}");
        let folder = home.state().join(format!("{harness}-homes/1"));
        assert_eq!(
            folder.metadata().unwrap().permissions().mode() & 0o777,
            0o700
        );
        let typed = fs::read_to_string(folder.join("TYPED")).unwrap();
        assert!(typed.contains(folder.to_str().unwrap()), "{typed}");
    }
    let routes = fs::read_to_string(home.0.join("config/control/routes.toml")).unwrap();
    let used = |harness: &str| {
        let named = format!("harness = \"{harness}\"");
        let mut lines = routes.lines().filter(|l| !l.trim_start().starts_with('#'));
        lines.any(|l| l.contains(&named))
    };
    assert!(used("codex") && !used("agy"), "{routes}");

    // The exit code is about the folder the person just used, not about another one.
    let mut orch = home.types(&["login", "codex", "--home", "2"]);
    orch.shows("TYPE-HERE");
    orch.types("someone else\r");
    let (code, text) = orch.ends();
    assert_eq!(code, 1, "{text}");
    assert!(text.contains(&ko("login_missing")), "{text}");
    let out = home
        .command(ORCH)
        .args(["login", "codex", "--status"])
        .output()
        .unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    assert_eq!(out.status.code(), Some(0), "{text}");
    let row = |number: &str, login: &str| about("login_home", number) + login;
    assert!(
        text.contains(&row("1", &ko("login_ok"))) && text.contains(&row("2", &ko("login_missing"))),
        "{text}"
    );

    // Logging in to a CLI that was left out before asks about it again.
    let mut orch = home.types(&["login", "agy"]);
    orch.shows("TYPE-HERE");
    orch.types("me\r");
    orch.shows(&about("open_found_more", "agy"));
    orch.types("\r");
    assert_eq!(orch.ends().0, 0);
}

/// A CLI's own login on the first-run page makes the folders of orch, so leaving after it does
/// not say that nothing was made.
#[test]
fn leaving_after_a_managed_login_says_what_stays() {
    let home = Home::new();
    script(
        &home.0.join("bin/codex"),
        "#!/bin/sh\ncase \"$*\" in\n--version) echo 'codex-cli 0.175.0';;\n'login status') if test -e \"$CODEX_HOME/in\"; then echo 'Logged in using ChatGPT'; else echo 'Not logged in'; exit 1; fi;;\nlogin) echo TYPE-HERE; read answer; : >\"$CODEX_HOME/in\";;\n*) exit 2;;\nesac\n",
    );
    let mut orch = home.types(&[]);
    orch.draws("ui.operate.first.login_needed");
    orch.types("l");
    orch.shows("TYPE-HERE");
    orch.types("me\r");
    orch.draws("ui.operate.first.logged_in");
    orch.types("\u{1b}");
    let (code, text) = orch.ends();
    assert_eq!(code, 1);
    let stays = about("open_left_login", home.state().to_str().unwrap());
    assert!(text.contains(&stays), "{text}");
    assert!(!text.contains(&ko("open_cancelled")), "{text}");
}

/// §23.1: a CLI that was taken out is not proposed again, on the page and in the question of a
/// terminal that cannot draw it, until the person takes it back: when `orch` says that it is left
/// out, or with `orch login`. The page never shows it as one that will be used.
#[test]
fn a_cli_taken_out_on_the_page_stays_out_until_it_is_taken_back() {
    let home = Home::new();
    home.python();
    home.repository();
    script(
        &home.0.join("bin/claude"),
        "#!/bin/sh\ncase \"$1 $2\" in\n'--version ') echo '2.1.337 (Claude Code)';;\n'auth status') test -e \"$HOME/in\" || { echo '{\"loggedIn\":false}'; exit 1; };;\n*) exit 1;;\nesac\n",
    );
    script(
        &home.0.join("bin/codex"),
        "#!/bin/sh\ncase \"$*\" in\n--version) echo 'codex-cli 0.175.0';;\n'login status') if test -e \"$CODEX_HOME/in\"; then echo 'Logged in using ChatGPT'; else echo 'Not logged in'; exit 1; fi;;\n'debug models') echo '{\"models\":[{\"slug\":\"codex-test\",\"priority\":1,\"visibility\":\"list\"}]}';;\nlogin) echo TYPE-HERE; read answer; : >\"$CODEX_HOME/in\";;\n*) exit 2;;\nesac\n",
    );
    let login = || {
        let mut orch = home.types(&["login", "codex"]);
        orch.shows("TYPE-HERE");
        orch.types("me\r");
        assert_eq!(orch.ends().0, 0);
    };
    let left_out = || fs::read_to_string(home.state().join("left-out-clis")).unwrap_or_default();
    let routes = home.0.join("config/control/routes.toml");
    login();
    let mut orch = home.types(&[]);
    orch.draws("ui.operate.badge.judge.single");
    // The second row of the settings is Codex.
    for key in ["o", "\u{1b}[B", " "] {
        orch.types(key);
        thread::sleep(Duration::from_millis(300));
    }
    orch.draws("ui.operate.first.left_out");
    // One Enter closes the settings, the next one starts.
    orch.starts();
    orch.starts();
    orch.opens();
    orch.quits();
    assert_eq!(orch.ends().0, 0);
    assert_eq!(left_out(), "codex\n");

    let kept_out = about("open_kept_out", "codex");
    for _ in 0..2 {
        let mut orch = home.types(&[]);
        // The page says so by itself, and nothing is asked before it.
        orch.draws("ui.operate.first.left_out");
        assert!(orch.screen().contains("codex"), "{}", orch.screen());
        orch.starts();
        orch.opens();
        orch.quits();
        assert_eq!(orch.ends().0, 0);
        assert_eq!(left_out(), "codex\n");
        assert!(!routes.exists());
    }
    // Taken back on the page, it is proposed again. Without a start nothing is kept.
    let mut orch = home.types(&[]);
    orch.draws("ui.operate.first.left_out");
    for key in ["o", "\u{1b}[B", " "] {
        orch.types(key);
        thread::sleep(Duration::from_millis(300));
    }
    orch.draws("ui.operate.badge.judge.single");
    orch.types("q");
    thread::sleep(Duration::from_millis(300));
    orch.types("q");
    assert_eq!(orch.ends().0, 1);
    assert_eq!(left_out(), "codex\n");

    // A terminal that cannot draw the page is asked in plain text.
    fs::write(home.0.join("in"), "").unwrap();
    assert_eq!(home.types(&["stop"]).ends().0, 0);
    home.no_manager();
    let used = |answer: Option<&str>| {
        let mut orch = home.types_plain(&[]);
        if let Some(answer) = answer {
            orch.shows(&kept_out);
            orch.types(answer);
        }
        orch.shows(ko("open_new").lines().next().unwrap());
        orch.types("q\r");
        let (_, text) = orch.ends();
        let table: toml::Table = include_str!("../messages/ko.toml").parse().unwrap();
        let asked = table["open_new"].as_str().unwrap();
        let before = asked
            .split_once("{used}")
            .unwrap()
            .0
            .lines()
            .last()
            .unwrap();
        let (told, used) = text.split_once(before).unwrap();
        assert_eq!(told.contains(&kept_out), answer.is_some(), "{text}");
        used.lines().next().unwrap().trim().to_owned()
    };
    assert_eq!(used(Some("\r")), "claude");
    login();
    assert_eq!(left_out(), "");
    assert_eq!(used(None), "claude, codex");
    fs::write(home.state().join("left-out-clis"), "claude\n").unwrap();
    let mut orch = home.types_plain(&[]);
    orch.shows(&about("open_kept_out", "claude"));
    orch.types("y\r");
    orch.shows(ko("open_new").lines().next().unwrap());
    orch.types("q\r");
    orch.ends();
    assert_eq!(left_out(), "");
}

/// A login that the person left out is not told as a missing one, also where nothing but the
/// note about it is left of the installation.
#[test]
fn a_start_with_every_login_left_out_says_so() {
    let home = Home::new();
    home.claude();
    home.python();
    home.repository();
    fs::create_dir_all(home.state()).unwrap();
    fs::write(home.state().join("left-out-clis"), "claude\n").unwrap();
    let mut orch = home.types_plain(&[]);
    orch.shows(&about("open_kept_out", "claude"));
    orch.types("\r");
    let (code, text) = orch.ends();
    assert_eq!(code, 1, "{text}");
    let told = ko("open_all_left_out").replace("{harnesses}", "claude");
    let first = told.split(". ").next().unwrap();
    assert!(text.contains(first), "{text}");
    assert!(!home.state().join("orch.db").exists());
}

/// What a manager wrote before it died is still there after the next one started, each begins
/// with a line that says when, and a long log keeps its end only.
#[test]
fn the_log_of_an_earlier_manager_is_kept_within_a_bound() {
    let home = Home::new();
    home.claude();
    home.python();
    home.repository();
    let path = home.state().join("manager.log");
    let log = || fs::read_to_string(&path).unwrap();
    let starts = |text: &str| {
        let version = format!(" starts, orch {}", env!("CARGO_PKG_VERSION"));
        text.lines().filter(|l| l.ends_with(&version)).count()
    };
    let stop = || {
        assert_eq!(home.types(&["stop"]).ends().0, 0);
        home.no_manager();
    };
    let mut orch = home.types(&[]);
    orch.shows("2.1.337");
    orch.starts();
    orch.opens();
    orch.quits();
    assert_eq!(orch.ends().0, 0);
    assert_eq!(starts(&log()), 1, "{}", log());
    stop();
    let again = |wrote: &str| {
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(wrote.as_bytes()).unwrap();
        let mut orch = home.types(&["resume"]);
        orch.shows(&ko("open_stopped"));
        orch.types("\r");
        orch.opens();
        orch.quits();
        assert_eq!(orch.ends().0, 0);
        stop();
        log()
    };
    let text = again("its last words\n");
    assert!(text.contains("its last words\n"), "{text}");
    assert_eq!(starts(&text), 2, "{text}");
    let text = again(&format!(
        "{}its very last words\n",
        "tick\n".repeat(400_000)
    ));
    assert!(text.len() < 1 << 20, "{}", text.len());
    assert!(text.starts_with("tick\n") && text.contains("its very last words\n"));
    assert_eq!(starts(&text), 1);
    assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
}

/// An agent CLI above the tests is refused at the human socket (§2.1), so everything a test
/// asks the manager comes from outside its ancestry. CI has no such CLI, so one is put there.
#[test]
fn the_tests_are_answered_below_an_agent_cli_too() {
    use orch_engine::peercheck::{agent_cli_above, process_table};
    let below = |line: &str| {
        let mut agent = Command::new("/bin/sh");
        agent.arg0("claude").args(["-c", line, "sh"]);
        agent
    };
    let mut agent = below("read -r end; exit 0")
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let seen = agent_cli_above(agent.id().into(), &process_table().unwrap(), None);
    drop(agent.stdin.take());
    assert!(agent.wait().unwrap().success());
    assert_eq!(seen.as_deref(), Some("claude"));

    let test = "control_files_that_were_there_first_wait_for_the_person";
    let out = below("\"$@\"; exit $?")
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", test])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{text}");
    assert!(text.contains("1 passed"), "{text}");
}

/// Control files nobody confirmed yet are shown before they apply, whatever the first-run page
/// would have written (§23.3).
#[test]
fn control_files_that_were_there_first_wait_for_the_person() {
    use orch_engine::manager::install::{self, Found, Models};
    let home = Home::new();
    home.claude();
    home.python();
    home.repository();
    let control = home.0.join("config/control");
    let models = Models {
        main: "codex-test".into(),
        second: Some("codex-judge".into()),
    };
    let found = Found {
        codex: Some(models),
        ..Found::default()
    };
    install::prepare(&StatePaths::new(home.state()), &home.0.join("config")).unwrap();
    assert!(install::write_control(&control, &found).unwrap());
    let routes = fs::read_to_string(control.join("routes.toml")).unwrap();

    let mut orch = home.types(&[]);
    // The question names what is made, though the page did not list it.
    orch.shows(&ko("open_add"));
    orch.shows(home.state().to_str().unwrap());
    orch.types("\r");
    // The person left the files as they are.
    orch.shows(&about("open_found_more", "claude"));
    orch.types("\r");
    orch.opens();
    orch.waits_for("control_apply");
    orch.quits();
    assert_eq!(orch.ends().0, 0);
    let paths = StatePaths::new(home.state());
    assert!(install::offerings(&paths).unwrap().is_empty());
    let after = fs::read_to_string(control.join("routes.toml")).unwrap();
    assert_eq!(after, routes);
}

/// A person may keep `~/.config` in a repository of their own, or have settings of another
/// version: the display settings never keep the work from its screen.
#[test]
fn display_settings_that_cannot_be_read_do_not_keep_the_screen_shut() {
    let home = Home::new();
    home.claude();
    home.python();
    home.repository();
    fs::create_dir(home.0.join("dotfiles")).unwrap();
    let config = home.0.join(".config");
    std::os::unix::fs::symlink("dotfiles", &config).unwrap();
    let mut orch = home.types(&[]);
    orch.shows("2.1.337");
    orch.starts();
    orch.opens();
    orch.quits();
    assert_eq!(orch.ends().0, 0);

    fs::remove_file(&config).unwrap();
    fs::create_dir_all(config.join("agent-orchestrator")).unwrap();
    let file = config.join("agent-orchestrator/maedeup.json");
    fs::write(&file, "{\"version\":999}").unwrap();
    let mut orch = home.types(&[]);
    orch.opens();
    orch.quits();
    assert_eq!(orch.ends().0, 0);
    assert_eq!(fs::read_to_string(&file).unwrap(), "{\"version\":999}");
}

/// A folder in the repository is that repository (§25.1), its Python environment too.
#[test]
fn a_subfolder_works_with_the_python_of_its_repository() {
    let home = Home::new();
    home.claude();
    home.python();
    home.repository();
    fs::create_dir(home.0.join("work/sub")).unwrap();
    let mut orch = home.types_in("work/sub", &[]);
    orch.shows("2.1.337");
    orch.starts();
    orch.opens();
    orch.quits();
    assert_eq!(orch.ends().0, 0);
    let db = orch_store::open_read_only(StatePaths::new(home.state()).db()).unwrap();
    let all = "SELECT group_concat(source_path) FROM repos";
    let registered: String = db.query_row(all, [], |r| r.get(0)).unwrap();
    assert_eq!(registered, home.0.join("work").to_str().unwrap());

    // A goal there works on the whole repository, so its question names that.
    let mut orch = home.types_in("work/sub", &["make a page"]);
    orch.shows(&ko("act_ask_goal"));
    orch.types("q\r");
    orch.shows(&ko("open_cancelled"));
    let (code, text) = orch.ends();
    assert_eq!(code, 1);
    assert!(text.contains(&format!("{registered}\r")), "{text}");
}

/// The yes registers the repository around the folder, so the question names that one: on the
/// first page of the screen, at a terminal that cannot draw one, and once there are settings.
#[test]
fn a_subfolder_is_asked_about_as_its_repository() {
    let home = Home::new();
    home.claude();
    home.python();
    home.repository();
    fs::create_dir(home.0.join("work/sub")).unwrap();
    let work = home.0.join("work");
    let work = work.to_str().unwrap();
    let names_it = |text: &str| {
        assert!(text.contains(work), "{text}");
        assert!(!text.contains("work/sub"), "{text}");
    };

    let mut orch = home.types_in("work/sub", &[]);
    orch.draws("ui.operate.first.folder");
    orch.shows("2.1.337");
    orch.types("\u{1b}");
    names_it(&orch.ends().1);

    let mut orch = home.types_at(&home.plain(), "work/sub", &[]);
    orch.shows("2.1.337");
    orch.types("q\r");
    orch.shows(&ko("open_cancelled"));
    names_it(&orch.ends().1);
    assert!(home.untouched());

    let control = home.0.join("config/control");
    fs::create_dir_all(&control).unwrap();
    fs::write(control.join("routes.toml"), "").unwrap();
    let mut orch = home.types_at(&home.plain(), "work/sub", &[]);
    orch.shows(&ko("open_add"));
    orch.types("q\r");
    orch.shows(&ko("open_cancelled"));
    let (code, text) = orch.ends();
    assert_eq!(code, 1);
    names_it(&text);
    assert!(!home.state().exists());
}

/// A yes is for the folder that was shown. One that became part of a repository since then
/// would register that repository instead.
#[test]
fn a_folder_that_became_another_after_the_question_is_not_registered() {
    let home = Home::new();
    home.claude();
    home.python();
    fs::create_dir_all(home.0.join("work/sub/.venv/bin")).unwrap();
    fs::copy(
        home.0.join("work/.venv/bin/python"),
        home.0.join("work/sub/.venv/bin/python"),
    )
    .unwrap();
    let mut orch = home.types_at(&home.plain(), "work/sub", &[]);
    orch.shows(&format!("{}\r", home.0.join("work/sub").display()));
    home.repository();
    orch.types("\r");
    orch.shows(&about(
        "open_changed",
        home.0.join("work").to_str().unwrap(),
    ));
    assert_eq!(orch.ends().0, 1);
    assert!(home.untouched());
}

/// The same while orch looks for the Python after the yes, which takes its time.
#[test]
fn a_folder_that_became_another_after_the_yes_is_not_registered() {
    let home = Home::new();
    home.claude();
    home.python();
    fs::create_dir_all(home.0.join("work/sub/.venv/bin")).unwrap();
    let ran = home.0.join("ran");
    script(
        &home.0.join("work/sub/.venv/bin/python"),
        &format!(
            "#!/bin/sh\n: > '{ran}/looks'\nwhile [ ! -e '{ran}/goes-on' ]; do sleep 0.05; done\n\
             exec '{work}/.venv/bin/python' \"$@\"\n",
            ran = ran.display(),
            work = home.0.join("work").display(),
        ),
    );
    let mut orch = home.types_at(&home.plain(), "work/sub", &[]);
    orch.shows(&format!("{}\r", home.0.join("work/sub").display()));
    orch.types("\r");
    orch.until("the look for a Python", |_| ran.join("looks").exists());
    home.repository();
    fs::write(ran.join("goes-on"), "").unwrap();
    orch.shows(&about(
        "open_changed",
        home.0.join("work").to_str().unwrap(),
    ));
    assert_eq!(orch.ends().0, 1);
    assert!(!home.state().join("manager.log").exists());
    let db = orch_store::open_read_only(StatePaths::new(home.state()).db()).unwrap();
    let repos = "SELECT COUNT(*) FROM repos";
    let repos: i64 = db.query_row(repos, [], |row| row.get(0)).unwrap();
    assert_eq!(repos, 0);
}

/// §23.1: without a git it can use, orch cannot tell what a repository is.
#[test]
fn an_old_git_is_named_and_not_the_folder() {
    let home = Home::new();
    home.claude();
    home.repository();
    script(
        &home.0.join("bin/git"),
        "#!/bin/sh\necho 'git version 2.34.1'\n",
    );
    let (code, text) = home.types(&[]).ends();
    assert_eq!(code, 1);
    assert!(text.contains(&ko("open_no_git")), "{text}");
    assert!(home.untouched());
}

#[test]
fn a_cli_that_cannot_be_copied_says_why() {
    let home = Home::new();
    home.python();
    home.repository();
    script(
        &home.0.join("bin/claude"),
        "#!/bin/sh\ncase \"$0\" in */bin/claude) ;; *) exit 1;; esac\ncase \"$1\" in\n--version) echo '2.1.337 (Claude Code)';;\nauth) exit 0;;\n*) exit 1;;\nesac\n",
    );
    let mut orch = home.types(&[]);
    orch.shows("2.1.337");
    orch.starts();
    orch.shows(&ko("pin_unusable"));
    assert_eq!(orch.ends().0, 1);
}

/// A manager that was killed left a worker in another folder. Only a manager for that folder
/// settles it, so the person is told which one it is.
#[test]
fn what_is_unfinished_in_another_folder_is_named() {
    use orch_engine::manager::install;
    use orch_engine::phase0::folder::FolderGuard;
    let home = Home::new();
    home.claude();
    home.python();
    let first = home.0.join("first");
    fs::create_dir(&first).unwrap();
    let paths = StatePaths::new(home.state());
    let config = home.0.join("config");
    install::prepare(&paths, &config).unwrap();
    let guard = FolderGuard::new(paths.root.clone(), config, Some(home.0.clone()));
    let repo = install::register(&paths, &first, &guard, 1.0).unwrap();
    let db = orch_store::open(paths.db()).unwrap();
    db.execute_batch(&format!(
        "INSERT INTO goals (id, repo_id, prompt, state, allowed_effects, created_at, updated_at)
           VALUES ('G1', '{repo}', 'x', 'active', '[]', 1, 1);
         INSERT INTO lineages (id, repo_id, owns_paths, test_ids, created_at, updated_at)
           VALUES ('L1', '{repo}', '[]', '[]', 1, 1);
         INSERT INTO cards (id, goal_id, repo_id, lineage_id, slug, kind, spec, state,
                            created_at, updated_at)
           VALUES ('C00001', 'G1', '{repo}', 'L1', 'x', 'build', '{{}}', 'running', 1, 1);
         INSERT INTO attempts (id, card_id, lineage_id, role, offering_id, host_id, base_sha,
                               start_tree, started_at)
           VALUES ('A1', 'C00001', 'L1', 'worker', 'o', 'local', 'b', 't', 1);"
    ))
    .unwrap();
    drop(db);
    let mut orch = home.types(&[]);
    orch.shows("2.1.337");
    orch.starts();
    orch.shows(&about("open_unfinished", first.to_str().unwrap()));
    assert_eq!(orch.ends().0, 1);
    assert!(!home.state().join("manager.log").exists());
}

/// A full stop ends the manager, so lifting it starts one (§11.2), with a login or without.
#[test]
fn a_full_stop_is_lifted_by_resume_and_without_a_login() {
    let home = Home::new();
    home.python();
    home.repository();
    script(
        &home.0.join("bin/claude"),
        "#!/bin/sh\ncase \"$1\" in\n--version) echo '2.1.337 (Claude Code)';;\nauth) echo '{\"loggedIn\":false}'; exit 1;;\n*) exit 1;;\nesac\n",
    );
    let stop = || {
        let (code, text) = home.types(&["stop"]).ends();
        assert_eq!(code, 0, "{text}");
        home.no_manager();
    };
    let mut orch = home.types(&[]);
    orch.draws("ui.operate.first.no_roles");
    orch.starts();
    orch.opens();
    orch.quits();
    assert_eq!(orch.ends().0, 0);
    let resume = "\u{c7ac}\u{ac1c}\u{d574} \u{c918}";
    for args in [&[][..], &["resume"], &[resume]] {
        stop();
        let mut orch = home.types(args);
        orch.shows(&ko("open_stopped"));
        orch.types("\r");
        orch.opens();
        orch.draws("todo.credential_missing.title");
        orch.quits();
        assert_eq!(orch.ends().0, 0, "{args:?}");
    }
    // Nobody is there to say so.
    stop();
    let out = home.command(ORCH).arg("resume").output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let said = String::from_utf8(out.stderr).unwrap();
    assert_eq!(said, ko("say_no_terminal") + "\n");
}

#[test]
fn enter_starts_a_manager_that_outlives_the_screen_and_takes_a_sentence() {
    let home = Home::new();
    home.claude();
    home.python();
    home.repository();
    let mut orch = home.types(&[]);
    orch.shows("2.1.337");
    orch.starts();
    orch.opens();
    orch.quits();
    let (code, text) = orch.ends();
    assert_eq!(code, 0, "{text}");

    // The manager answers, without the screen.
    let (code, text) = home.types(&["status"]).ends();
    assert_eq!(code, 0, "{text}");
    // A sentence is shown for what it was read as, and nothing happens without Enter (§18.1).
    for (sentence, question) in [
        ("make a page", ko("act_ask_goal")),
        // It says how many attempts end: none runs yet.
        ("\u{ba48}\u{cdb0}", about("act_ask_stop_all", "0")),
        (
            "\u{c77c}\u{c2dc} \u{c815}\u{c9c0}\u{d574} \u{c918}",
            ko("act_ask_pause"),
        ),
    ] {
        let mut orch = home.types(&[sentence]);
        orch.shows(&question);
        orch.types("q\r");
        orch.shows(&ko("open_cancelled"));
        assert_eq!(orch.ends().0, 1);
    }
    for args in [&["release L7"][..], &["unhold", "L7"]] {
        let (code, text) = home.types(args).ends();
        assert_eq!(code, 1);
        assert!(text.contains(&about("act_no_hold", "L7")), "{text}");
    }
    let mut orch = home.types(&["make a page"]);
    orch.shows(&ko("act_ask_goal"));
    orch.types("\r");
    orch.shows(&ko("say_taken"));
    assert_eq!(orch.ends().0, 0);
    for (sentence, question, said) in [
        ("pause", "act_ask_pause", "act_paused"),
        (
            "continue everything",
            "act_ask_resume_all",
            "act_resumed_all",
        ),
    ] {
        let mut orch = home.types(&["please", sentence]);
        orch.shows(&ko(question));
        orch.types("\r");
        orch.shows(&ko(said));
        assert_eq!(orch.ends().0, 0);
    }

    // One part of the work, and the queue (§11.2), from another terminal.
    for (args, said) in [
        (
            &["stop", "--vendor", "openai"][..],
            about("act_stopped", "openai"),
        ),
        (
            &["resume", "--vendor", "openai"],
            about("act_resumed", "openai"),
        ),
        (&["pause"], ko("act_paused")),
        (&["resume"], ko("act_resumed_all")),
    ] {
        let (code, text) = home.types(args).ends();
        assert_eq!(code, 0, "{args:?} {text}");
        assert!(text.contains(&said), "{args:?} {text}");
    }
    let (code, text) = home.types(&["stop", "--card", "C99999"]).ends();
    assert_eq!(code, 1, "{text}");
    let (code, text) = home.types(&["resume", "--vendor", "codex"]).ends();
    assert_eq!(code, 1, "{text}");
    assert!(text.contains(&about("act_not_stopped", "openai")), "{text}");

    // With a goal under way, leaving asks; `1` lets it go on without a screen.
    let mut orch = home.types(&[]);
    orch.opens();
    orch.leaves("1", &ko("leave_background"));
    // A screen opened while another held the lease asks too, once that one has let go.
    let mut first = home.types(&[]);
    first.opens();
    let mut second = home.types(&[]);
    second.opens();
    for orch in [first, second] {
        orch.leaves("1", &ko("leave_background"));
        // The server sees that screen's end on a thread of its own.
        thread::sleep(Duration::from_millis(200));
    }

    // Another folder is not taken for the one the manager serves.
    fs::create_dir(home.0.join("other")).unwrap();
    for args in [&[][..], &["make a page"]] {
        let (code, text) = home.types_in("other", args).ends();
        assert_eq!(code, 1);
        assert!(text.contains(&ko("open_elsewhere")), "{text}");
    }
    // Nor is its own folder taken for another one by a terminal whose git cannot read it.
    fs::create_dir(home.0.join("old")).unwrap();
    script(
        &home.0.join("old/git"),
        "#!/bin/sh\necho 'git version 2.34.1'\n",
    );
    let old = home.0.join("old/start");
    let start = home.start();
    script(
        &old,
        &format!(
            "#!/bin/sh\nPATH='{}':\"$PATH\" exec '{}' \"$@\"\n",
            home.0.join("old").display(),
            start.display()
        ),
    );
    for args in [&[][..], &["make a page"]] {
        let (code, text) = home.types_at(&old, "work", args).ends();
        assert_eq!(code, 1);
        assert!(text.contains(&ko("open_no_git")), "{text}");
    }
    let (code, text) = home.types(&["stop"]).ends();
    assert_eq!(code, 0, "{text}");
    home.no_manager();

    // A full stop holds until the person lifts it (§11.2).
    let mut orch = home.types(&[]);
    orch.shows(&ko("open_stopped"));
    orch.types("q\r");
    orch.shows(&ko("open_cancelled"));
    assert_eq!(orch.ends().0, 1);
    let mut orch = home.types(&[]);
    orch.shows(&ko("open_stopped"));
    orch.types("\r");
    orch.opens();
    orch.leaves("1", &ko("leave_background"));

    // A goal that the loss of a screen interrupted goes on with the next manager (§26.6).
    let paths = StatePaths::new(home.state());
    let beat = fs::read_to_string(paths.heartbeat()).unwrap();
    let pid = beat
        .split(|c: char| !c.is_ascii_digit())
        .find(|w| !w.is_empty());
    let pid: libc::pid_t = pid.unwrap().parse().unwrap();
    // SAFETY: the manager this test started; it wrote its id a moment ago.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    home.no_manager();
    let mut db = orch_store::open(paths.db()).unwrap();
    orch_store::write(&mut db, |tx| {
        orch_store::v4::set_goal_phase(tx, "G1", "running", 1.0)?;
        orch_engine::control::pause_for_lease_loss(tx, 1.0)
            .map(|_| ())
            .map_err(|_| orch_store::StoreError::Invalid("pause"))
    })
    .unwrap();
    drop(db);
    let mut orch = home.types(&[]);
    orch.shows(&ko("open_resumed"));
    orch.opens();
    orch.leaves("3", &ko("stop_accepted"));
    home.no_manager();
}

/// The commands of §19.3 at a terminal, with the manager that a person's own files started.
#[test]
fn a_terminal_without_the_screen_reads_and_confirms_what_the_screens_do() {
    let home = Home::new();
    home.claude();
    home.python();
    home.repository();
    let mut orch = home.types(&[]);
    orch.shows("2.1.337");
    orch.starts();
    orch.opens();
    orch.quits();
    assert_eq!(orch.ends().0, 0);
    let run = |args: &[&str], want: i32| {
        let (code, text) = home.types(args).ends();
        assert_eq!(code, want, "{args:?} {text}");
        text
    };
    let answers = |args: &[&str], question: &str, key: &str, want: i32, said: &str| {
        let mut orch = home.types(args);
        orch.shows(question);
        orch.types(key);
        orch.shows(said);
        assert_eq!(orch.ends().0, want, "{args:?}");
    };

    // Two words that a person took for a command never become a goal.
    for args in [
        &["goal", "add"][..],
        &["say", "stop the page"],
        &["top", "now"],
    ] {
        assert!(run(args, 2).contains(&about("script_form", args[0])));
    }
    assert!(run(&["goal", "list"], 0).contains(&about("summary_goals", "0")));
    // In quotes the same words are a sentence.
    let goal = ko("act_ask_goal");
    answers(&["say stop on the page"], &goal, "\r", 0, &ko("say_taken"));
    assert!(run(&["goal", "show", "G1"], 0).contains("G1 "));
    assert!(run(&["events"], 0).contains("  policy_applied  "));
    assert!(run(&["log", "attempt", "A999"], 1).contains(&about("log_gone", "A999")));

    // The person's own change of the files, read and confirmed here.
    assert!(run(&["policy", "apply"], 0).contains(&ko("policy_same")));
    let policy = home.0.join("config/control/policy.toml");
    let before = fs::read_to_string(&policy).unwrap();
    let after = before.replace("human_reserve_pct = 20", "human_reserve_pct = 30");
    assert_ne!(before, after);
    fs::write(&policy, &after).unwrap();
    // At once, though an idle manager looks at the files only every second.
    assert!(run(&["policy", "diff"], 0).contains("human_reserve_pct"));
    fs::write(&policy, "[quota\n").unwrap();
    let refused = run(&["policy", "apply"], 1);
    assert!(refused.contains("policy.toml") && !refused.contains('?'));
    fs::write(&policy, after).unwrap();
    let (apply, ask) = (&["policy", "apply"][..], ko("act_ask_apply"));
    answers(apply, &ask, "q\r", 1, &ko("open_cancelled"));
    // Nobody is there to confirm it.
    let out = home.command(ORCH).args(apply).output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(run(&["policy", "diff"], 0).contains("human_reserve_pct"));
    answers(apply, &ask, "\r", 0, &ko("act_applied"));
    assert!(run(&["policy", "diff"], 0).contains(&ko("policy_same")));

    // A change longer than a row holds (§27.1) is shown to its end before it is applied.
    let long = "# why\n".repeat(500) + &before.replace("_pct = 20", "_pct = 40");
    fs::write(&policy, long).unwrap();
    assert!(run(&["policy", "diff"], 0).contains("+human_reserve_pct = 40"));
    let mut orch = home.types(apply);
    orch.shows("+human_reserve_pct = 40");
    orch.shows(&ask);
    orch.types("\r");
    orch.shows(&ko("act_applied"));
    assert_eq!(orch.ends().0, 0);

    let paths = StatePaths::new(home.state());
    let offerings = orch_engine::manager::install::offerings(&paths).unwrap();
    let id = offerings[0].id.as_str();
    let off = || {
        let db = orch_store::open_read_only(paths.db()).unwrap();
        db.query_row("SELECT disabled FROM offerings WHERE id = ?1", [id], |r| {
            r.get::<_, bool>(0)
        })
        .unwrap()
    };
    for (verb, now) in [("disable", true), ("enable", false)] {
        let (ask, done) = (format!("act_ask_{verb}"), format!("act_{verb}d"));
        let args = ["offering", verb, id];
        answers(&args, &about(&ask, id), "q\r", 1, &ko("open_cancelled"));
        assert_eq!(off(), !now);
        answers(&args, &about(&ask, id), "\r", 0, &about(&done, id));
        assert_eq!(off(), now);
    }
    run(&["offering", "disable", "nobody"], 1);
}

/// A signal from outside ends the screen, and the shell gets its terminal back.
#[test]
fn a_terminated_screen_gives_the_terminal_back() {
    let home = Home::new();
    home.claude();
    home.python();
    home.repository();
    let mut orch = home.types(&[]);
    orch.shows("2.1.337");
    orch.starts();
    orch.opens();
    let pid = fs::read_to_string(orch.out.with_extension("pid")).unwrap();
    let pid: libc::pid_t = pid.trim().parse().unwrap();
    // SAFETY: the command this test started, which is still open.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    let (code, text) = orch.ends();
    assert_ne!(code, 0);
    let (up, down) = ("\u{1b}[?1049h", "\u{1b}[?1049l");
    assert!(text.rfind(up) < text.rfind(down), "{text}");
    // The manager goes on without the screen.
    assert_eq!(home.types(&["status"]).ends().0, 0);

    // §26.13: the option decides for its run.
    for (option, on) in [("--mouse", true), ("--no-mouse", false)] {
        let mut orch = home.types(&[option]);
        orch.opens();
        orch.quits();
        let (code, text) = orch.ends();
        assert_eq!(code, 0, "{text}");
        assert_eq!(text.contains("\u{1b}[?1000h"), on, "{option}");
    }
}

#[test]
fn a_repository_without_a_commit_is_named_before_anything_is_made() {
    let home = Home::new();
    home.claude();
    home.python();
    let init = home.command("git").args(["init", "-q"]).output().unwrap();
    assert!(init.status.success());
    let mut orch = home.types(&[]);
    orch.shows(&ko("open_no_commit"));
    assert_eq!(orch.ends().0, 1);
    let (code, text) = home.types_plain(&[]).ends();
    assert_eq!(code, 1);
    assert!(text.contains(&ko("open_no_commit")), "{text}");
    assert!(home.untouched());
}

/// The person agrees to the folder that the question names, so one whose name a terminal would
/// change is refused before anything is asked.
#[test]
fn a_folder_that_cannot_be_named_is_not_asked_about() {
    let home = Home::new();
    home.claude();
    home.python();
    for folder in ["wo\u{200b}rk", "wo\trk"] {
        fs::create_dir(home.0.join(folder)).unwrap();
        // With the first page of the screen, and at a terminal that cannot draw one.
        for start in [home.start(), home.plain()] {
            let (code, text) = home.types_at(&start, folder, &[]).ends();
            assert!(text.contains(&ko("open_unnamed")), "{folder:?} {text}");
            assert!(text.contains("wo?rk"), "{folder:?} {text}");
            assert_eq!(code, 1);
        }
    }
    assert!(home.untouched());
}
