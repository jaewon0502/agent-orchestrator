//! The real `orch` in a terminal, from a sentence to a landing (DESIGN.md §25.1 to §25.6).
//!
//! Nothing here reaches into the engine: the person's side is keys and the drawn screen, the
//! other side is a script in the place of Claude Code and one in the place of Python. Both
//! are written below, so no login, network or paid call is used.
#![cfg(unix)]

use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::fs;
use std::hash::{BuildHasher, RandomState};
use std::io::{self, Write as _};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::LazyLock;
use std::thread;
use std::time::{Duration, Instant};

use orch_engine::state::ManagerLock;

const ORCH: &str = env!("CARGO_BIN_EXE_orch");
const WAIT: Duration = Duration::from_secs(45);
/// A page takes no key before it stood for 750 ms, and no two Enters within that time.
const READ: Duration = Duration::from_millis(1100);
/// A key that changed nothing on the page for this long was lost.
const UNSEEN: Duration = Duration::from_secs(5);
/// How often one step has a page read again that could not read its content. A busy machine
/// spoils one lookup, seldom two. Each time is told in the output of the run: an engine that
/// failed every first lookup would else go unseen.
const AGAIN: usize = 2;
const COLS: usize = 120;
const ROWS: usize = 60;

/// Claude Code as the engine calls it: each answer follows from the schema and the prompt.
const CLAUDE: &str = r##"#!/bin/sh
case "$1" in
--version) echo '2.1.337 (Claude Code)'; exit 0;;
# What the manager asks of a CLI for free, before it uses one.
auth|--help) exit 0;;
esac
# A shell that waits for a child ignores an interrupt; the real CLI ends on it.
trap 'exit 130' INT
schema='' model=''
while [ $# -gt 0 ]; do
  case "$1" in
  --json-schema) schema="$2"; shift;;
  --model) model="$2"; shift;;
  esac
  shift
done
prompt=$(cat)
tools='"Read","Glob","Grep"'
case "$schema" in
*'"questions"'*) kind=questions;;
*'"skeleton"'*) kind=design;;
*'"cards"'*) kind=cards;;
*'"verdict"'*) kind=judge;;
*) kind=worker; tools='"Bash","Read","Write","Edit","Glob","Grep"';;
esac
printf '{"type":"system","subtype":"init","cwd":"%s","model":"%s","claude_code_version":"2.1.337","permissionMode":"default","tools":[%s,"StructuredOutput"],"apiKeySource":"none","mcp_servers":[]}\n' "$(pwd -P)" "$model" "$tools"
case "$kind" in
questions) answer='{"questions":[{"topic":"scope","prompt":"Where do notes live?","options":["A file","A database","Memory"]}]}';;
design) answer='@DESIGN@'
  # The person's wish to divide the work parts the two zones.
  if [ -f '@ROOT@/ran/overlaps' ]; then
    case "$prompt" in *'one zone is enough'*) ;; *) answer='@OVERLAP@';; esac
  fi;;
cards) answer='@CARDS@'
  case "$prompt" in *replaced-card*) kind=replan; answer='@REPLAN@';; esac;;
judge)
  if [ -f '@ROOT@/ran/judge-fails' ]; then
    answer='{"verdict":"FAIL","findings":[{"text":"Missing edge case","path":"README.md","severity":"high"}],"repro_tests":[]}'
  else
    answer='{"verdict":"PASS","findings":[],"repro_tests":[]}'
  fi
  if [ -f '@ROOT@/ran/judge-fails-build' ]; then
    case "$prompt" in *at-the-root*) ;; *BUILD-ADD*)
      answer='{"verdict":"FAIL","findings":[{"text":"The note is lost","kind":"edge_case","severity":"high"}],"repro_tests":[]}';;
    esac
  fi
  printf '{"type":"assistant","message":{"content":[{"type":"tool_use","id":"r1","name":"Read","input":{"file_path":"README.md"}}]}}\n';;
worker)
  case "$prompt" in
  *'WRITE-ADD-TEST'*) kind=add-test; mkdir -p tests; echo '# needs src/notes/add.py' > tests/test_add_test.py
    case "$prompt" in *'mind the empty note'*) echo '# an empty note' >> tests/test_add_test.py;; esac;;
  *'WRITE-WHOLE-TEST'*) kind=whole-test; mkdir -p tests; echo '# needs src/notes/add.py' > tests/test_whole_test.py;;
  *'WRITE-SIDE-TEST'*) kind=side-test; mkdir -p tests; echo '# needs src/notes/side.py' > tests/test_side_test.py;;
  *'BUILD-SIDE'*) kind=side; mkdir -p src/notes; echo 'print("side")' > src/notes/side.py;;
  *'BUILD-AGAIN'*) kind=again; mkdir -p src/notes; echo 'print("added")  # once more' > src/notes/add.py;;
  *'BUILD-ADD'*) kind=build; mkdir -p src/notes; echo 'print("added")' > src/notes/add.py
    [ ! -f '@ROOT@/ran/drops-table' ] || echo 'db.execute("DROP TABLE notes")' >> src/notes/add.py;;
  esac
  answer='{"status":"done","claims":{"done":"wrote it","remaining":"","caution":"","ruled_out":[]}}'
  case "$prompt" in *'Premise review'*) kind=review; echo 'print("added")  # at-the-root' > src/notes/add.py;; esac
  if [ -f '@ROOT@/ran/premise-breaks' ]; then
    case "$prompt" in *'Premise review'*)
      rm -rf src
      answer='{"status":"premise_broken","premise_broken":{"premise":"One file holds every note","evidence":"read the design","proposal":"write it once more","weakens_acceptance":false},"claims":{"done":"","remaining":"","caution":"","ruled_out":[]}}';;
    esac
  fi
  if [ -f "@ROOT@/ran/blocks-$kind" ]; then
    rm -rf src
    answer='{"status":"blocked","blocked_reason":"missing_env","claims":{"done":"","remaining":"needs a key","caution":"","ruled_out":[]}}'
  fi;;
esac
echo "$kind" >> '@ROOT@/ran/calls'
printf '%s\n' "$prompt" > "@ROOT@/ran/prompt-$kind"
while [ -f "@ROOT@/ran/hold-$kind" ]; do sleep 0.1; done
printf '{"type":"result","subtype":"success","is_error":false,"structured_output":%s,"modelUsage":{"%s":{"inputTokens":100,"outputTokens":20,"cacheReadInputTokens":10}}}\n' "$answer" "$model"
"##;

/// Python with pytest: a test passes once the file its `needs` line names is there.
const PYTHON: &str = r##"#!/bin/sh
if [ "$1" = "-I" ]; then printf 'os sys\n'; exit 0; fi
if [ "$1" = "-m" ] && [ "$2" = "notes" ]; then
  if [ "$3" = "--bad" ]; then echo 'unknown option --bad'; exit 2; fi
  [ -f src/notes/add.py ] || exit 1
  echo added; exit 0
fi
[ ! -f '@ROOT@/ran/fails-tests' ] || exit 1
while [ -f '@ROOT@/ran/hold-tests' ]; do echo > '@ROOT@/ran/held-tests'; sleep 0.1; done
if [ "$1 $2 $3" = "-m pytest --version" ]; then echo 'pytest 8.0.0'; exit 0; fi
out='' ids=''
for a in "$@"; do
  case "$a" in
  --junitxml=*) out="${a#--junitxml=}";;
  tests/*) ids="$ids $a";;
  esac
done
echo "$(pwd) $*" >> '@ROOT@/ran/python'
if [ -z "$ids" ] && [ -f test_probe.py ]; then
  cat > "$out" <<'EOF'
<testsuite name="pytest" tests="2" errors="0" failures="1" skipped="0">
  <testcase classname="test_probe" file="test_probe.py" name="test_ready"/>
  <testcase classname="test_probe" file="test_probe.py" name="test_red"><failure message="red">red</failure></testcase>
</testsuite>
EOF
  printf '\nVERSIONS 3.12.0 8.0.0\nROOT json re\nSRC\n'
  exit 1
fi
[ -n "$ids" ] || ids=$(ls tests/test_*.py 2>/dev/null)
cases='' failed=0 all=0
for id in $ids; do
  file="${id%%::*}"
  name=$(basename "$file" .py)
  all=$((all + 1))
  need=$(sed -n 's/^# needs //p' "$file" 2>/dev/null)
  if [ -n "$need" ] && [ -f "$need" ]; then
    cases="$cases<testcase classname=\"tests.$name\" file=\"$file\" name=\"test_it\"/>"
  else
    failed=$((failed + 1))
    cases="$cases<testcase classname=\"tests.$name\" file=\"$file\" name=\"test_it\"><failure message=\"assert False\">assert False</failure></testcase>"
  fi
done
[ -z "$out" ] || printf '<testsuites><testsuite name="pytest" tests="%s" errors="0" failures="%s" skipped="0">%s</testsuite></testsuites>' "$all" "$failed" "$cases" > "$out"
[ "$all" -gt 0 ] || exit 5
[ "$failed" -eq 0 ]
"##;

fn design(overlaps: bool) -> String {
    let mut zones =
        vec![serde_json::json!({"id": "app", "name": "App", "paths": ["src/notes/**"]})];
    if overlaps {
        zones.push(serde_json::json!({"id": "add", "name": "Add", "paths": ["src/notes/add.py"]}));
    }
    serde_json::json!({
        "form": "cli",
        "headline": "Keep short notes",
        "sections": [{"title": "Use", "body": "notes add TEXT"}, {"title": "Store", "body": "one file"}],
        "zones": zones,
        "skeleton": [],
        "milestones": [
            {"milestone": "M1", "goal": "Add a note", "proofs": [{
                "path": "success", "argv": ["python", "-m", "notes"], "stdin": null,
                "exit_code": 0, "stdout_contains": ["added"],
            }]},
            {"milestone": "M2", "goal": "List notes", "proofs": []},
            {"milestone": "M3", "goal": "Everything", "proofs": [{
                "path": "success", "argv": ["python", "-m", "notes"], "stdin": null,
                "exit_code": 0, "stdout_contains": ["added"],
            }, {
                "path": "error", "argv": ["python", "-m", "notes", "--bad"], "stdin": null,
                "exit_code": 2, "stdout_contains": ["unknown option"],
            }]},
        ],
    })
    .to_string()
}

fn card(
    slug: &str,
    kind: &str,
    milestone: &str,
    test: &str,
    does: &str,
    after: &[&str],
) -> serde_json::Value {
    let file = format!("tests/test_{}.py", test.replace('-', "_"));
    let owns = if kind == "build" {
        format!("src/notes/{slug}.py")
    } else {
        file.clone()
    };
    serde_json::json!({
        "slug": slug, "kind": kind, "title": slug, "instructions": does,
        "milestone": milestone, "depends_on": after, "owns_paths": [owns],
        "tests": {"card": test, "paths": [file], "test_ids": [format!("{file}::test_it")]},
        "end_to_end": slug == "whole-test", "size": "small", "context_files": [], "untrusted_inputs": false,
    })
}

/// The plan that takes the place of the card `add`, with its tests as they are.
fn replan() -> String {
    let mut again = card(
        "add-again",
        "build",
        "M1",
        "add-test",
        "BUILD-AGAIN",
        &["add-test"],
    );
    again["owns_paths"] = serde_json::json!(["src/notes/add.py"]);
    serde_json::json!({ "cards": [again] }).to_string()
}

fn cards(side: bool) -> String {
    let mut cards = vec![
        card("add-test", "test", "M1", "add-test", "WRITE-ADD-TEST", &[]),
        card("add", "build", "M1", "add-test", "BUILD-ADD", &["add-test"]),
        card(
            "whole-test",
            "test",
            "M3",
            "whole-test",
            "WRITE-WHOLE-TEST",
            &["add"],
        ),
    ];
    if side {
        // Nothing waits on these two, and they wait on none of the others.
        cards.push(card(
            "side-test",
            "test",
            "M2",
            "side-test",
            "WRITE-SIDE-TEST",
            &[],
        ));
        cards.push(card(
            "side",
            "build",
            "M2",
            "side-test",
            "BUILD-SIDE",
            &["side-test"],
        ));
    }
    serde_json::json!({ "cards": cards }).to_string()
}

/// What a terminal of this size shows after `bytes`: the cursor moves, erasing and printing
/// that ratatui uses. Colors and modes change no text.
fn drawn(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let mut cells = vec![vec![Some(' '); COLS]; ROWS];
    let (mut y, mut x) = (0, 0);
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.next() {
                Some('[') => {
                    let mut args = String::new();
                    let end = loop {
                        match chars.next() {
                            Some(c) if ('@'..='~').contains(&c) => break c,
                            Some(c) => args.push(c),
                            None => return page(&cells),
                        }
                    };
                    let n = |i: usize| args.split(';').nth(i).and_then(|v| v.parse::<usize>().ok());
                    match end {
                        'H' => {
                            y = n(0).unwrap_or(1).saturating_sub(1).min(ROWS - 1);
                            x = n(1).unwrap_or(1).saturating_sub(1).min(COLS - 1);
                        }
                        'J' => cells = vec![vec![Some(' '); COLS]; ROWS],
                        _ => {}
                    }
                }
                Some(']') => while chars.next().is_some_and(|c| c != '\u{7}' && c != '\\') {},
                _ => {}
            },
            '\r' => x = 0,
            '\n' => y = (y + 1).min(ROWS - 1),
            c if c.is_control() => {}
            c => {
                let wide = matches!(c, '\u{1100}'..='\u{115f}' | '\u{2e80}'..='\u{a4cf}'
                    | '\u{ac00}'..='\u{d7a3}' | '\u{f900}'..='\u{faff}' | '\u{ff00}'..='\u{ff60}');
                // A wide letter of which one half is written over leaves a blank for the other.
                if x > 0 && x < COLS && cells[y][x].is_none() {
                    cells[y][x - 1] = Some(' ');
                }
                if x < COLS {
                    cells[y][x] = Some(c);
                }
                if wide && x + 1 < COLS {
                    cells[y][x + 1] = None;
                }
                x += 1 + usize::from(wide);
                if x < COLS && cells[y][x].is_none() {
                    cells[y][x] = Some(' ');
                }
            }
        }
    }
    page(&cells)
}

fn page(cells: &[Vec<Option<char>>]) -> String {
    let line = |row: &Vec<Option<char>>| row.iter().flatten().collect::<String>();
    let lines: Vec<String> = cells
        .iter()
        .map(|r| line(r).trim_end().to_owned())
        .collect();
    lines.join("\n")
}

#[test]
fn half_a_wide_letter_does_not_stay() {
    // The page of the folder came over the line that said it was looked up.
    let over = "\u{1b}[1;2H다\u{1b}[1;1H더\u{1b}[1;4H·";
    assert_eq!(drawn(over.as_bytes()).lines().next(), Some("더 ·"));
    let under = "\u{1b}[1;1H다.\u{1b}[1;2H·";
    assert_eq!(drawn(under.as_bytes()).lines().next(), Some(" ·."));
}

/// Written by a shell: a file this process held open for writing could still be open in a child
/// that another test forks, and would then not run (ETXTBSY).
fn script(path: &Path, text: &str) {
    let write = r#"printf '%s' "$1" >"$2" && chmod 755 "$2""#;
    let mut shell = Command::new("/bin/sh");
    let done = shell.args(["-c", write, "sh", text]).arg(path).status();
    assert!(done.unwrap().success());
}

struct Home(PathBuf);

impl Home {
    /// A machine with both scripts and a repository of one commit.
    fn new() -> Self {
        Self::with(&cards(false))
    }

    /// The same machine in a folder with nothing in it, not even a repository.
    fn empty() -> Self {
        let home = Self::new();
        let python = fs::read_to_string(home.0.join("work/.venv/bin/python")).unwrap();
        script(&home.0.join("bin/python3"), &python);
        fs::remove_dir_all(home.0.join("work")).unwrap();
        fs::create_dir(home.0.join("work")).unwrap();
        home
    }

    fn with(cards: &str) -> Self {
        let id = RandomState::new().hash_one(());
        // Under /tmp: a socket path must stay short on macOS.
        let root = Path::new("/tmp").join(format!("orch-screen-{id:016x}"));
        let mut dirs = fs::DirBuilder::new();
        dirs.mode(0o700).recursive(true).create(&root).unwrap();
        let home = Self(root.canonicalize().unwrap());
        for dir in ["bin", "ran", "work/.venv/bin"] {
            dirs.create(home.0.join(dir)).unwrap();
        }
        let at = home.0.to_str().unwrap();
        // It would keep the machine awake; this one only says that it was asked to.
        let awake = format!("#!/bin/sh\necho \"$@\" >> '{at}/awake'\n");
        script(&home.0.join("bin/caffeinate"), &awake);
        // It notes what it was asked to open and ends at once.
        let editor = format!("#!/bin/sh\necho \"$1\" > '{at}/ran/edited'\n");
        script(&home.0.join("bin/editor"), &editor);
        let person = "[user]\n\tname = 김하나\n\temail = hana@example.invalid\n";
        fs::write(home.0.join(".gitconfig"), person).unwrap();
        for name in ["python3", "python"] {
            script(&home.0.join("bin").join(name), "#!/bin/sh\nexit 1\n");
        }
        let claude = CLAUDE
            .replace("@DESIGN@", &design(false))
            .replace("@OVERLAP@", &design(true))
            .replace("@CARDS@", cards)
            .replace("@REPLAN@", &replan())
            .replace("@ROOT@", at);
        script(&home.0.join("bin/claude"), &claude);
        let python = home.0.join("work/.venv/bin/python");
        script(&python, &PYTHON.replace("@ROOT@", at));
        fs::write(home.0.join("work/README.md"), "notes\n").unwrap();
        fs::write(home.0.join("work/.gitignore"), ".venv/\n").unwrap();
        let who = [
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "-qm",
            "first",
        ];
        home.git(&["init", "-q", "-b", "main"]);
        home.git(&["add", "."]);
        home.git(&who);
        home
    }

    fn git(&self, args: &[&str]) -> String {
        let out = self.command("git").args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    fn command(&self, program: &str) -> Command {
        let bin = self.0.join("bin");
        let mut cmd = Command::new(program);
        cmd.env_clear()
            .env("ORCH_STATE_HOME", self.0.join("state"))
            .env("ORCH_CONFIG_HOME", self.0.join("config"))
            .env("HOME", &self.0)
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("SHELL", "/bin/sh")
            .env("EDITOR", "editor")
            .env("TERM", "xterm-256color")
            .env("LANG", "ko_KR.UTF-8")
            .env("ORCH_TEST_IDLE_HOST", "1")
            .current_dir(self.0.join("work"))
            .stdin(Stdio::null());
        cmd
    }

    /// The stages this computer has durations of.
    fn timed(&self) -> Vec<String> {
        let db = orch_store::open_read_only(self.0.join("state/orch.db")).unwrap();
        let sql = "SELECT DISTINCT stage FROM duration_stats ORDER BY stage";
        let mut stages = db.prepare(sql).unwrap();
        let rows = stages.query_map([], |row| row.get(0)).unwrap();
        rows.collect::<Result<_, _>>().unwrap()
    }

    fn calls(&self) -> Vec<String> {
        let text = fs::read_to_string(self.0.join("ran/calls")).unwrap_or_default();
        text.lines().map(str::to_owned).collect()
    }

    /// `orch` at a terminal of its own, out of this test's ancestry: the shell that starts it
    /// exits, so an agent CLI that runs the tests is not above it (§2.1).
    fn orch(&self) -> Screen<'_> {
        let id = RandomState::new().hash_one(());
        let out = self.0.join(format!("ran/{id:016x}"));
        let start = self.0.join("bin/start");
        let pid = out.with_extension("pid");
        let pid = pid.display();
        script(
            &start,
            &format!("#!/bin/sh\nstty rows {ROWS} cols {COLS}\necho $$ > '{pid}'\nexec '{ORCH}'\n"),
        );
        let start = start.to_str().unwrap();
        let words = if cfg!(target_os = "linux") {
            vec!["script", "-qec", start, "/dev/null"]
        } else {
            vec!["script", "-q", "/dev/null", start]
        };
        let mut shell = self.command("/bin/sh");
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
        let line = r#"exec 3<&0; ( cat <&3 | "$@" >"$0.out" 2>&1; echo $? >"$0.tmp"; mv "$0.tmp" "$0.rc" ) &"#;
        let mut shell = shell
            .args(["-c", line])
            .arg(&out)
            .args(&words)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        // Held open, the terminal has no end of input.
        let keys = shell.stdin.take();
        assert!(shell.wait().unwrap().success());
        Screen {
            home: self,
            out,
            keys,
        }
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        if std::env::var_os("ORCH_KEEP_SCREEN_E2E").is_some() {
            eprintln!("kept {}", self.0.display());
        }
        // The manager this test started stops on the request file, whatever failed before.
        let state = self.0.join("state");
        if state.is_dir() {
            let _ = fs::write(state.join("stop-request"), "0");
            let deadline = Instant::now() + Duration::from_secs(20);
            // Its socket stays behind when it was killed, its lock does not.
            let lock = state.join("manager.lock");
            while !ManagerLock::free(&lock) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(50));
            }
        }
        if std::env::var_os("ORCH_KEEP_SCREEN_E2E").is_none() {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

/// One `orch` in its terminal. Dropping it closes the terminal.
struct Screen<'a> {
    home: &'a Home,
    out: PathBuf,
    keys: Option<ChildStdin>,
}

impl Drop for Screen<'_> {
    fn drop(&mut self) {
        // `script` holds the terminal open for as long as the screen runs.
        let pid = fs::read_to_string(self.out.with_extension("pid")).ok();
        let pid = pid.and_then(|p| p.trim().parse::<libc::pid_t>().ok());
        if let Some(pid) = pid.filter(|_| !self.out.with_extension("rc").exists()) {
            // SAFETY: the screen this test started, which has not ended.
            unsafe { libc::kill(pid, libc::SIGHUP) };
        }
    }
}

/// Whether a line of a page is the row of this answer: its key, then its name.
fn answers(line: &str, answer: &str) -> bool {
    let row = line.trim_start_matches([' ', '▸']);
    let name = row.split_once("  ").filter(|(key, _)| key.len() == 1);
    let starts = |table| name.is_some_and(|(_, name)| name.starts_with(&fixed(table, answer)));
    starts(&EN) || starts(&KO)
}

/// The line of a page with the mark of its selected row.
fn marked(page: &str) -> Option<usize> {
    page.lines().position(|l| l.starts_with(" ▸"))
}

/// What a person has before them: a page, and keys to press.
trait Terminal {
    fn page(&self) -> String;
    fn types(&self, keys: &str);
    /// Say in the output of the run what the test had to do twice.
    fn tells(&self, what: &str);
}

/// What a page says where it could not read its content, and the key that reads it again. A
/// lookup has two seconds, which a busy machine can use up, and the screen leaves it to the
/// person to ask again.
fn unread(page: &str) -> Option<(&'static str, &'static str)> {
    const FAILED: [(&str, &str); 7] = [
        ("ui.operate.run.hold_failed", "\r"),
        ("ui.operate.run.proof_failed", "\r"),
        ("ui.operate.finish.failed", "r"),
        ("ui.operate.finish.diff.failed", "r"),
        // This one names no key; `r` works as on the others.
        ("ui.operate.finish.text_failed", "r"),
        // What stands there is from before, as the new answer came too late.
        ("ui.operate.old_again", "r"),
        ("ui.operate.old_enter", "\r"),
    ];
    FAILED.into_iter().find(|(text, _)| has(page, text))
}

/// Have a page that could not read its content read it again, and say so. What it says stays
/// until the next answer is there, and no key may meet that answer by chance. The page is the
/// error once this step has had it read `AGAIN` times. `saw` gets every page this looks at.
fn reads_again(
    at: &impl Terminal,
    (read, unseen): (Duration, Duration),
    again: &mut usize,
    saw: &mut dyn FnMut(&str),
) -> Result<(), String> {
    thread::sleep(read);
    let page = at.page();
    saw(&page);
    let Some((text, key)) = unread(&page) else {
        return Ok(());
    };
    if *again == AGAIN {
        return Err(page);
    }
    *again += 1;
    at.tells(&format!("{text}: read again, {again} of {AGAIN}"));
    at.types(key);
    let since = Instant::now();
    loop {
        let page = at.page();
        saw(&page);
        if since.elapsed() >= unseen || unread(&page).is_none() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(50).min(read));
    }
}

/// Wait until the page is `done`; the page it ended on is the error. One that could not read its
/// content is read again.
fn look_until(
    at: &impl Terminal,
    done: impl Fn(&str) -> bool,
    (read, unseen, wait): (Duration, Duration, Duration),
) -> Result<String, String> {
    let deadline = Instant::now() + wait;
    let mut again = 0;
    loop {
        let page = at.page();
        if done(&page) {
            return Ok(page);
        }
        if Instant::now() >= deadline {
            return Err(page);
        }
        if unread(&page).is_some() {
            reads_again(at, (read, unseen), &mut again, &mut |_| ())?;
        }
        thread::sleep(Duration::from_millis(50).min(read));
    }
}

/// Whether a page said that nobody knows what came of the key of a step. That key is not pressed
/// again in the step, whatever the page says next.
struct Unanswered {
    /// The page still says it of an earlier key.
    earlier: bool,
    said: bool,
}

impl Unanswered {
    /// `page` is what stood there before the key.
    fn before(page: &str) -> Self {
        Self {
            earlier: Self::on(page),
            said: false,
        }
    }

    fn on(page: &str) -> bool {
        const UNKNOWN: [&str; 3] = [
            "ui.operate.result.no_answer",
            "ui.operate.result.unknown",
            // Something came from the engine since, which can be about anything.
            "ui.operate.result.new_state",
        ];
        UNKNOWN.iter().any(|key| has(page, key))
    }

    fn sees(&mut self, page: &str) -> bool {
        let on = Self::on(page);
        self.earlier &= on;
        self.said |= on && !self.earlier;
        self.said
    }
}

/// Press a key until the page is `done`; the page it ended on is the error. A key that came while
/// the page changed, or before the screen reached the manager, is refused with a line that says
/// so, and a person then presses it again. One that came while the page looked something up is
/// refused as well, but that line goes with the end of the lookup, at times before it was ever
/// drawn. The person then sees the page as it was, and presses the key again too.
///
/// A person takes `read` before pressing again, and does it only when the page then still says no
/// or still is as it was: one that moved on meanwhile has taken the key. `unseen` is how long a
/// page stays as it was before the key counts as lost.
///
/// A page that could not read its content first gets the key it names for that. A key that the
/// engine never answered is not pressed again: nobody knows what came of it, and the page says so.
fn press_until(
    at: &impl Terminal,
    key: &str,
    done: impl Fn(&str) -> bool,
    (read, unseen, wait): (Duration, Duration, Duration),
) -> Result<String, String> {
    const REFUSED: [&str; 7] = [
        "ui.operate.result.changed",
        "ui.operate.offline",
        "ui.operate.loading",
        "ui.operate.result.late",
        // A key pressed again before its input line opened counts as text.
        "ui.operate.result.typed_ahead",
        // Only a part of the row stood on the page.
        "ui.operate.result.row_hidden",
        "ui.operate.result.row_unread",
    ];
    let words = |page: &str| -> String { page.chars().filter(|c| c.is_alphabetic()).collect() };
    let refused = |page: &str| REFUSED.iter().any(|key| has(page, key));
    let deadline = Instant::now() + wait;
    thread::sleep(read);
    let mut again = 0;
    let mut page = at.page();
    while unread(&page).is_some() {
        reads_again(at, (read, unseen), &mut again, &mut |_| ())?;
        thread::sleep(read);
        page = at.page();
    }
    let mut from = words(&page);
    let mut unanswered = Unanswered::before(&page);
    at.types(key);
    let mut since = Instant::now();
    loop {
        let page = at.page();
        let lost = unanswered.sees(&page);
        if done(&page) {
            return Ok(page);
        }
        if Instant::now() >= deadline {
            return Err(page);
        }
        if unread(&page).is_some() {
            let mut saw = |page: &str| _ = unanswered.sees(page);
            reads_again(at, (read, unseen), &mut again, &mut saw)?;
            since = Instant::now();
            let page = at.page();
            unanswered.sees(&page);
            from = words(&page);
            continue;
        }
        let said_no = refused(&page);
        // Whatever takes a key says so on the page, at least that it is being sent.
        if !lost && (said_no || (since.elapsed() >= unseen && words(&page) == from)) {
            thread::sleep(read);
            let page = at.page();
            if done(&page) {
                return Ok(page);
            }
            if unanswered.sees(&page) {
                continue;
            }
            if refused(&page) || words(&page) == from {
                at.types(key);
                since = Instant::now();
                from = words(&page);
            } else if said_no && !has(&page, "ui.operate.sending") {
                // The line that said no went, and with it something else on the page. From
                // here on this is the page that a lost key leaves as it is.
                since = Instant::now();
                from = words(&page);
            }
        }
        thread::sleep(Duration::from_millis(50).min(read));
    }
}

/// A screen that shows `pages` one after the other, each for as many looks as it says, and counts
/// the keys. The last page stays, or gives way to `END` once a second key came.
struct Pages {
    pages: Vec<(String, usize)>,
    /// How long one look takes.
    slow: Duration,
    looks: Cell<usize>,
    keys: Cell<usize>,
}

const END: &str = "the next question";
/// No time to read or to wait, and more than enough before a test gives up.
const AT_ONCE: (Duration, Duration, Duration) = (Duration::ZERO, Duration::ZERO, WAIT);

impl Pages {
    fn new(pages: &[(&str, usize)]) -> Self {
        Self {
            pages: pages.iter().map(|(p, n)| ((*p).to_owned(), *n)).collect(),
            slow: Duration::ZERO,
            looks: Cell::new(0),
            keys: Cell::new(0),
        }
    }
}

impl Terminal for Pages {
    fn page(&self) -> String {
        thread::sleep(self.slow);
        let mut look = self.looks.replace(self.looks.get() + 1);
        if self.keys.get() > 1 {
            return END.to_owned();
        }
        for (page, looks) in &self.pages {
            match look.checked_sub(*looks) {
                Some(rest) => look = rest,
                None => return page.clone(),
            }
        }
        self.pages.last().unwrap().0.clone()
    }

    fn types(&self, _: &str) {
        self.keys.set(self.keys.get() + 1);
    }

    fn tells(&self, _: &str) {}
}

/// How often the key is pressed on these pages before the next question stands there.
fn pressed(pages: &[(&str, usize)]) -> usize {
    let at = Pages::new(pages);
    // Every look after the first counts as one that came late.
    press_until(&at, "\r", |page| page == END, AT_ONCE).unwrap();
    at.keys.get()
}

/// The page on which one key ends, and how often it was pressed by then. The end comes after a
/// number of looks and not after a time, so a slow machine sees the last page as often as a fast
/// one, and no run has to be done again.
fn left(at: &Pages) -> (String, usize) {
    let enough = 4 * at.pages.len();
    let done = |page: &str| page == END || at.looks.get() > enough;
    let page = press_until(at, "\r", done, AT_ONCE).unwrap();
    (page, at.keys.get())
}

#[test]
fn a_key_is_pressed_again_only_on_a_page_that_did_not_take_it() {
    let text = |key| fixed(&KO, key);
    let sending = text("ui.operate.sending");
    let asks = "a question";
    // The page moved on between the look that called the key lost and the next press.
    assert_eq!(pressed(&[(asks, 2), (&sending, 3), (END, 1)]), 1);
    assert_eq!(pressed(&[(asks, 9)]), 2);
    // That second look finds the page done, and no later one is needed.
    assert_eq!(pressed(&[(asks, 2), (END, 1), (asks, 9)]), 1);
    // The same after a line that said no.
    let loading = text("ui.operate.loading");
    assert_eq!(
        pressed(&[(asks, 1), (&loading, 1), (&sending, 3), (END, 1)]),
        1
    );
    assert_eq!(pressed(&[(asks, 1), (&loading, 9)]), 2);
    assert_eq!(pressed(&[(asks, 1), (&loading, 1), (asks, 9)]), 2);
    // The line went, and the page is another one by now.
    assert_eq!(
        pressed(&[(asks, 1), (&loading, 1), ("a newer question", 9)]),
        2
    );
}

#[test]
fn a_key_that_the_engine_never_answered_is_not_pressed_again() {
    let text = |key| fixed(&KO, key);
    let silent = text("ui.operate.result.no_answer");
    let unknown = text("ui.operate.result.unknown");
    let offline = format!("{}\n{unknown}", text("ui.operate.offline"));
    let (old, loading) = (text("ui.operate.old_again"), text("ui.operate.loading"));
    // The same, once something else came from the engine. It says nothing about the key.
    let new_state = text("ui.operate.result.new_state");
    let plain = "a list".to_owned();
    for (between, last) in [
        (vec![], &silent),
        // Something else stood on the page before it said so.
        (vec![&old], &silent),
        (vec![&loading], &silent),
        (vec![&offline], &unknown),
        (vec![&old], &new_state),
        // It stood there only while the test looked for something else.
        (vec![&old, &silent], &plain),
    ] {
        let mut pages = vec![("a question", 1)];
        pages.extend(between.iter().map(|page| (page.as_str(), 1)));
        pages.push((last, 1));
        let at = Pages::new(&pages);
        assert_eq!(left(&at), (last.clone(), 1), "{between:?}");
    }
    // Once the time is over, the page it ended on is the error.
    let at = Pages::new(&[(&silent, 1)]);
    let none = Duration::ZERO;
    let page = press_until(&at, "\r", |_| false, (none, none, none));
    assert_eq!((page, at.keys.get()), (Err(silent.clone()), 1));
    // What an earlier key left there is about that key.
    assert_eq!(pressed(&[(&silent, 9)]), 2);
}

#[test]
fn a_key_sent_twice_is_told_from_a_page_that_comes_late() {
    let old = fixed(&KO, "ui.operate.old_again");
    let silent = fixed(&KO, "ui.operate.result.no_answer");
    let pages = [("a question", 1), (old.as_str(), 1), (silent.as_str(), 1)];
    // One key went out before, so the key of this step is the second one.
    let twice = Pages::new(&pages);
    twice.keys.set(1);
    assert_eq!(left(&twice), (END.to_owned(), 2));
    // This machine takes longer than 50 ms to get to the last page.
    let late = Pages {
        slow: Duration::from_millis(30),
        ..Pages::new(&pages)
    };
    assert_eq!(left(&late), (silent, 1));
}

#[test]
fn an_answer_is_found_by_the_name_of_its_row() {
    let done = "action.hold_workspace_done.label";
    let (open, name) = (
        fixed(&KO, "action.hold_open_workspace.label"),
        fixed(&KO, done),
    );
    assert!(answers(&format!(" ▸ 6  {name}"), done));
    assert!(answers(&format!("   6  {}", fixed(&EN, done)), done));
    // The row above it says what to do afterwards, and a result tells what was asked for.
    assert!(!answers(&format!(" ▸ 4  {open} · '{name}'"), done));
    assert!(!answers(&format!(" {name} #1"), done));
}

/// A page that `d` opens and that then says `text`, until the key for that came `needs` times.
/// It can be open from the start.
struct Unread {
    text: String,
    open: bool,
    needs: usize,
    keys: RefCell<Vec<String>>,
    /// How often the run said that the page was read again.
    told: Cell<usize>,
}

impl Unread {
    fn new(key: &str, open: bool, needs: usize) -> Self {
        Self {
            text: fixed(&KO, key),
            open,
            needs,
            keys: RefCell::default(),
            told: Cell::default(),
        }
    }
}

impl Terminal for Unread {
    fn page(&self) -> String {
        let pressed = |key| self.keys.borrow().iter().filter(|k| *k == key).count();
        if !self.open && pressed("d") == 0 {
            "a list".to_owned()
        } else if pressed(unread(&self.text).unwrap().1) >= self.needs {
            END.to_owned()
        } else {
            self.text.clone()
        }
    }

    fn types(&self, keys: &str) {
        self.keys.borrow_mut().push(keys.to_owned());
    }

    fn tells(&self, _: &str) {
        self.told.set(self.told.get() + 1);
    }
}

#[test]
fn a_page_that_could_not_read_its_content_gets_the_key_it_names() {
    for (key, named) in [
        ("ui.operate.run.hold_failed", "\r"),
        ("ui.operate.run.proof_failed", "\r"),
        ("ui.operate.finish.failed", "r"),
        ("ui.operate.finish.diff.failed", "r"),
        ("ui.operate.finish.text_failed", "r"),
        ("ui.operate.old_again", "r"),
        ("ui.operate.old_enter", "\r"),
    ] {
        for (open, keys) in [(false, ["d", named]), (true, [named, "d"])] {
            let at = Unread::new(key, open, 1);
            press_until(&at, "d", |page| page == END, AT_ONCE).unwrap();
            assert_eq!(*at.keys.borrow(), keys);
        }
        // A step that only waits for the page does the same.
        let at = Unread::new(key, true, 1);
        look_until(&at, |page| page == END, AT_ONCE).unwrap();
        assert_eq!(*at.keys.borrow(), [named]);
    }
}

#[test]
fn a_page_that_cannot_read_its_content_a_third_time_ends_the_step() {
    let key = "ui.operate.finish.failed";
    let done = |page: &str| page == END;
    let at = Unread::new(key, false, 2);
    press_until(&at, "d", done, AT_ONCE).unwrap();
    assert_eq!(*at.keys.borrow(), ["d", "r", "r"]);

    let at = Unread::new(key, false, 3);
    let page = press_until(&at, "d", done, AT_ONCE).unwrap_err();
    assert_eq!(page, fixed(&KO, key));
    assert_eq!(*at.keys.borrow(), ["d", "r", "r"]);

    for step in [
        |at: &Unread| press_until(at, "d", |page| page == END, AT_ONCE),
        |at: &Unread| look_until(at, |page| page == END, AT_ONCE),
    ] {
        let at = Unread::new(key, true, 3);
        assert_eq!(step(&at).unwrap_err(), fixed(&KO, key));
        assert_eq!(*at.keys.borrow(), ["r", "r"]);
        assert_eq!(at.told.get(), 2);
    }
}

impl Terminal for Screen<'_> {
    /// What stands on the screen now.
    fn page(&self) -> String {
        drawn(&self.bytes())
    }

    fn types(&self, keys: &str) {
        let mut to = self.keys.as_ref().unwrap();
        to.write_all(keys.as_bytes()).unwrap();
        to.flush().unwrap();
    }

    /// `eprintln!` would show it only for a test that fails.
    fn tells(&self, what: &str) {
        let test = thread::current();
        let _ = writeln!(io::stderr(), "{}: {what}", test.name().unwrap_or("?"));
    }
}

impl Screen<'_> {
    fn bytes(&self) -> Vec<u8> {
        fs::read(self.out.with_extension("out")).unwrap_or_default()
    }

    #[track_caller]
    fn fails(&self, what: &str, page: &str) -> ! {
        let log = fs::read_to_string(self.home.0.join("state/manager.log"));
        let calls = self.home.calls();
        panic!("no {what} on:\n{page}\ncalls: {calls:?}\nmanager.log: {log:?}");
    }

    #[track_caller]
    fn until(&self, what: &str, done: impl Fn(&str) -> bool) -> String {
        match look_until(self, done, (READ, UNSEEN, WAIT)) {
            Ok(page) => page,
            Err(page) => self.fails(what, &page),
        }
    }

    /// How often a text was printed outside the screen.
    fn said(&self, text: &str) -> usize {
        String::from_utf8_lossy(&self.bytes()).matches(text).count()
    }

    /// Wait for a text of the screen, by its key.
    #[track_caller]
    fn shows(&self, key: &str) -> String {
        self.until(key, |page| has(page, key))
    }

    /// Wait for the screen. One that first asks where the cursor is gets a terminal's answer.
    #[track_caller]
    fn opens(&mut self) {
        let deadline = Instant::now() + WAIT;
        while !String::from_utf8_lossy(&self.bytes()).contains("\u{1b}[6n") {
            let page = self.page();
            if has(&page, "ui.operate.keys.stop") {
                return;
            }
            assert!(Instant::now() < deadline, "no screen:\n{page}");
            thread::sleep(Duration::from_millis(20));
        }
        self.types("\u{1b}[1;1R");
    }

    /// Press a key once the page stood long enough to act on it (a page takes keys after
    /// 750 ms, so that a key meant for the last page does nothing on the next).
    fn press(&mut self, key: &str) {
        thread::sleep(READ);
        self.types(key);
    }

    /// Press a key until the text of `next` stands on the screen.
    #[track_caller]
    fn goes(&mut self, key: &str, next: &str) -> String {
        self.presses(key, next, |page| has(page, next))
    }

    /// Start the plan on the screen now, as a person does who does not wait for its countdown.
    #[track_caller]
    fn launches(&mut self) {
        self.goes("\r", "ui.operate.run.cards_now");
    }

    /// Press Enter until the text of `on`, which stands on the page, is gone from it.
    #[track_caller]
    fn enters(&mut self, on: &str) -> String {
        self.shows(on);
        self.presses("\r", &format!("end of {on}"), |page| !has(page, on))
    }

    /// Press a key until the page is `done`, as [`press_until`] does.
    #[track_caller]
    fn presses(&mut self, key: &str, what: &str, done: impl Fn(&str) -> bool) -> String {
        match press_until(self, key, done, (READ, UNSEEN, WAIT)) {
            Ok(page) => page,
            Err(page) => self.fails(what, &page),
        }
    }

    /// Choose an answer of the open hold by its row, for answers that share a key, until the
    /// page is the `next` one. The arrows follow the drawn mark, which goes back to the top when
    /// the page reads its answers again.
    #[track_caller]
    fn picks(&mut self, answer: &str, next: impl Fn(&str) -> bool) -> String {
        let deadline = Instant::now() + WAIT;
        let mut again = 0;
        let mut unanswered = Unanswered::before(&self.page());
        loop {
            let page = self.page();
            let lost = unanswered.sees(&page);
            if next(&page) {
                return page;
            }
            if Instant::now() >= deadline {
                self.fails(answer, &page);
            }
            if unread(&page).is_some() {
                let mut saw = |page: &str| _ = unanswered.sees(page);
                if let Err(page) = reads_again(self, (READ, UNSEEN), &mut again, &mut saw) {
                    self.fails(answer, &page);
                }
                continue;
            }
            if lost {
                thread::sleep(Duration::from_millis(50));
                continue;
            }
            let at = marked(&page);
            // The row that opens the folder names the one that ends the work in it.
            let to = page.lines().position(|line| answers(line, answer));
            let (Some(at), Some(to)) = (at, to) else {
                thread::sleep(Duration::from_millis(50));
                continue;
            };
            match at.cmp(&to) {
                // The mark was back at the top when Enter came: that asks for a hint.
                _ if has(&page, "ui.operate.ask.hint") => self.press("\u{1b}"),
                // An arrow works at once: only what decides something waits for the page.
                Ordering::Less => self.moves("\u{1b}[B", at),
                Ordering::Greater => self.moves("\u{1b}[A", at),
                Ordering::Equal => {
                    self.press("\r");
                    let slow = Instant::now() + Duration::from_secs(5);
                    while Instant::now() < slow {
                        let page = self.page();
                        if unanswered.sees(&page) || next(&page) {
                            break;
                        }
                        thread::sleep(Duration::from_millis(50));
                    }
                }
            }
        }
    }

    /// Say that the work in the folder is done, with nothing to add, up to the question whether
    /// to go on.
    #[track_caller]
    fn hands_in(&mut self) {
        let (note, asks) = ("ui.operate.ask.note", "ui.operate.keys.dialog");
        let open = |p: &str| has(p, note) || has(p, asks);
        let page = self.picks("action.hold_workspace_done.label", open);
        if !has(&page, asks) {
            self.goes("\r", asks);
        }
    }

    /// Press an arrow and look until the mark left line `at`, but not for ever: the page may have
    /// put it back there.
    fn moves(&mut self, arrow: &str, at: usize) {
        self.types(arrow);
        let slow = Instant::now() + READ;
        while Instant::now() < slow && marked(&self.page()) == Some(at) {
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// The completion briefing, which opens by itself unless a person is on another page.
    #[track_caller]
    fn briefed(&mut self) {
        // The preview of M1 on the running page speaks of proofs too.
        let (ready, open) = ("ui.operate.wait.finish", "ui.operate.finish.results");
        let page = self.until(ready, |p| has(p, ready) || has(p, open));
        if !has(&page, open) {
            self.goes("g", open);
        }
    }

    /// Leave with `q` and answer the question of the screen, which the terminal does not repeat.
    #[track_caller]
    fn leaves(mut self, answer: &str, told: &str) {
        self.goes("q", "ui.operate.exit.title");
        self.press(answer);
        let told = ko(told);
        self.until("the answer", |_| self.said(&told) == 1);
        let all = self.ends();
        for asked in ["leave_ask", "leave_ask_paused"] {
            assert!(!all.contains(&ko(asked)));
        }
    }

    /// Leave with `q`, which must ask nothing.
    #[track_caller]
    fn leaves_unasked(mut self) {
        self.press("q");
        assert!(!self.ends().contains(&ko("leave_ask")));
    }

    #[track_caller]
    fn ends(mut self) -> String {
        drop(self.keys.take());
        let rc = self.out.with_extension("rc");
        let deadline = Instant::now() + WAIT;
        while !rc.exists() {
            assert!(Instant::now() < deadline, "goes on:\n{}", self.page());
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(fs::read_to_string(rc).unwrap().trim(), "0");
        String::from_utf8_lossy(&self.bytes()).into_owned()
    }
}

/// The texts of the screen and of `orch` itself. They are parsed once: that takes a debug build
/// some 10 ms, and a wait looks for several texts each time it looks at the page.
static EN: LazyLock<toml::Table> =
    LazyLock::new(|| table(include_str!("../../orch-tui/locales/en.toml")));
static KO: LazyLock<toml::Table> =
    LazyLock::new(|| table(include_str!("../../orch-tui/locales/ko.toml")));
static OWN: LazyLock<toml::Table> = LazyLock::new(|| table(include_str!("../messages/ko.toml")));

fn table(text: &str) -> toml::Table {
    text.parse().unwrap()
}

/// The longest part of a text between its placeholders.
fn fixed(table: &toml::Table, key: &str) -> String {
    let mut parts = key.split('.');
    let first = &table[parts.next().unwrap()];
    let text = parts.fold(first, |at, part| &at[part]).as_str().unwrap();
    let parts = text
        .split('{')
        .map(|p| p.split_once('}').map_or(p, |(_, rest)| rest));
    parts.max_by_key(|p| p.len()).unwrap().trim().to_owned()
}

/// A message of `orch` itself, which is Korean.
fn ko(key: &str) -> String {
    fixed(&OWN, key)
}

/// Whether the screen shows the text of `key` in either of its languages. The words are the
/// screen's own business (§25), so a test names the key. A key without a dot is a text that
/// this test itself supplied.
fn has(page: &str, key: &str) -> bool {
    if !key.contains('.') {
        return page.contains(key);
    }
    let en = fixed(&EN, key);
    let ko = fixed(&KO, key);
    page.contains(&en) || page.contains(&ko)
}

impl Home {
    fn mark(&self, name: &str) {
        fs::write(self.0.join("ran").join(name), "").unwrap();
    }

    fn unmark(&self, name: &str) {
        fs::remove_file(self.0.join("ran").join(name)).unwrap();
    }

    /// The next lookup of a change takes longer than the screen waits for it, as on a machine
    /// that is busy at that moment. Only that lookup reads the names of the files this way.
    fn looks_up_late(&self) {
        let git = r#"#!/bin/sh
PATH=/usr/bin:/bin
export PATH
case "$*" in *' --name-status '*) rm '@ROOT@/ran/late' 2>/dev/null && sleep 3;; esac
exec git "$@"
"#;
        self.mark("late");
        let bin = self.0.join("bin");
        script(
            &bin.join("git.new"),
            &git.replace("@ROOT@", self.0.to_str().unwrap()),
        );
        // The manager can call git at any moment, so it is there whole or not at all.
        fs::rename(bin.join("git.new"), bin.join("git")).unwrap();
    }

    /// The last prompt of this kind of call.
    fn prompt(&self, kind: &str) -> String {
        fs::read_to_string(self.0.join(format!("ran/prompt-{kind}"))).unwrap()
    }

    /// `orch status --json`, which reads and starts nothing. Like the screen it must not
    /// stand under an agent CLI that runs the tests (§2.1), so its shell exits first.
    fn status(&self) -> serde_json::Value {
        let out = self.0.join("ran/status");
        let deadline = Instant::now() + WAIT;
        loop {
            let _ = fs::remove_file(&out);
            let line =
                r#"( sleep 0.1; "$1" status --json >"$0.tmp" 2>/dev/null; mv "$0.tmp" "$0" ) &"#;
            let mut shell = self.command("/bin/sh");
            shell.args(["-c", line]).arg(&out).arg(ORCH);
            shell.stdout(Stdio::null()).stderr(Stdio::null());
            assert!(shell.status().unwrap().success());
            while !out.exists() {
                assert!(Instant::now() < deadline, "status does not end");
                thread::sleep(Duration::from_millis(20));
            }
            if let Ok(status) = serde_json::from_slice(&fs::read(&out).unwrap()) {
                return status;
            }
            assert!(Instant::now() < deadline, "no status");
        }
    }

    #[track_caller]
    fn until(&self, what: &str, done: impl Fn(&serde_json::Value) -> bool) {
        let deadline = Instant::now() + WAIT;
        loop {
            let status = self.status();
            if done(&status) {
                return;
            }
            assert!(Instant::now() < deadline, "no {what}: {status:#}");
            thread::sleep(Duration::from_millis(200));
        }
    }

    /// End the manager without a word (`kill -9`).
    fn kill_manager(&self) {
        let lock = fs::read_to_string(self.0.join("state/manager.lock")).unwrap();
        let pid: libc::pid_t = lock.trim().parse().unwrap();
        // SAFETY: the manager this test's `orch` started, which holds the lock.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
        self.until("the end of the manager", |s| {
            s["engine"]["state"] == "offline"
        });
    }

    /// Wait for what this test sees by itself, without `orch status`.
    #[track_caller]
    fn sees(&self, what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + WAIT;
        while !done() {
            if Instant::now() >= deadline {
                panic!("no {what}: {:#}", self.status());
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// Wait until the CLI was called for this.
    #[track_caller]
    fn called(&self, kind: &str) {
        self.sees(kind, || self.calls().iter().any(|c| c == kind));
    }

    /// The first screen with its first goal at the blueprint.
    fn blueprint(&self, asked: &str) -> Screen<'_> {
        let mut orch = self.orch();
        orch.until("the CLI", |page| page.contains("2.1.337"));
        // The page takes no Enter before it could be read.
        thread::sleep(Duration::from_millis(900));
        orch.types("\r");
        orch.opens();
        orch.goes("/", "ui.operate.new.ask");
        orch.types(asked);
        // Enter starts nothing before the folder was looked up, and looks again if that failed.
        let folder = |page: &str| {
            let kinds = ["ui.operate.folder.git", "ui.operate.folder.empty"];
            kinds.iter().any(|kind| has(page, kind))
        };
        let page = orch.until("the sentence and its folder", |page| {
            page.contains(asked) && (folder(page) || has(page, "ui.operate.load_failed"))
        });
        if !folder(&page) {
            orch.presses("\r", "the folder", folder);
        }
        orch.goes("\r", "Where do notes live?");
        orch.goes("1", "ui.operate.answered");
        orch.goes("\r", "Keep short notes");
        orch
    }

    /// The same goal with its plan on the screen, which starts by itself after 20 s (§25.4).
    fn planned(&self, asked: &str) -> Screen<'_> {
        let mut orch = self.blueprint(asked);
        // A second Enter of a nervous hand approves nothing twice.
        orch.goes("\r\r", "ui.operate.auto_launch");
        orch
    }

    /// The same goal with its cards running.
    fn running(&self) -> Screen<'_> {
        self.running_a("a notes command")
    }

    fn running_a(&self, asked: &str) -> Screen<'_> {
        let mut orch = self.planned(asked);
        orch.launches();
        orch
    }

    /// Open `orch` again after its goal was paused: it says so and goes on to the end.
    #[track_caller]
    fn goes_on(&self) {
        let mut orch = self.orch();
        let said = ko("open_resumed");
        orch.until("the resume", |_| orch.said(&said) == 1);
        orch.opens();
        orch.briefed();
        assert_eq!(self.calls(), CALLS);
        orch.leaves_unasked();
    }
}

/// What a goal without trouble asks of the CLI, in order and nothing twice.
const CALLS: [&str; 9] = [
    "questions",
    "design",
    "cards",
    "add-test",
    "judge",
    "build",
    "judge",
    "whole-test",
    "judge",
];

#[test]
fn a_goal_goes_from_a_sentence_to_its_landing_and_back_on_the_real_screen() {
    let home = Home::new();
    let mut orch = home.planned("a notes command");
    // Nobody presses a key: the plan starts at the end of its countdown.
    orch.shows("ui.operate.run.cards_now");
    orch.briefed();
    assert_eq!(home.calls(), CALLS);
    // Every step was timed, for the estimates of the next goal.
    let steps = [
        "blueprint",
        "build",
        "build_review",
        "build_to_end",
        "check",
        "goal",
        "goal_card",
        "judge",
        "plan",
        "prepare",
        "proof",
        "questions",
        "test",
        "test_review",
        "test_to_end",
    ];
    assert_eq!(home.timed(), steps);
    // The briefing shows the success and the error path, and all that a proof printed.
    let page = orch.page();
    for proof in ["python -m notes ", "python -m notes --bad "] {
        assert!(page.contains(proof), "{page}");
    }
    // Three planning calls, three builds and three judgements of the same size (§26.12).
    let share = fixed(&KO, "ui.operate.finish.share.actual");
    assert!(page.contains(&format!("{share} 33%")), "{page}");
    orch.press("\u{1b}[B");
    let text = orch.goes("\r", "ui.operate.finish.full_text");
    let whole = |p: &str| p.contains("unknown option --bad") && p.contains("[exit 2]");
    if !whole(&text) {
        orch.until("the whole text", whole);
    }
    orch.goes("\u{1b}", "ui.operate.finish.results");
    // The answer and what was confirmed reach the planner and the judge.
    assert!(home.prompt("design").contains("A file"));
    let first = home.git(&["rev-parse", "main"]);
    assert_eq!(home.git(&["branch", "--list", "orch/*"]), "");

    orch.goes("2", "ui.operate.finish.pick.landing");
    orch.goes("1", "ui.operate.keys.dialog");
    orch.goes("\r\r", "brief.landing.done_branch");
    let shown = |file: &str| home.git(&["show", &format!("orch/G1:{file}")]);
    assert_eq!(shown("src/notes/add.py"), "print(\"added\")\n");
    assert_eq!(
        shown("tests/test_whole_test.py"),
        "# needs src/notes/add.py\n"
    );
    // The person's own git config names who the landed commits are by.
    let by = home.git(&["log", "--format=%an <%ae>", "main..orch/G1"]);
    assert!(
        by.lines().all(|l| l == "김하나 <hana@example.invalid>"),
        "{by}"
    );
    if cfg!(target_os = "macos") {
        let awake = fs::read_to_string(home.0.join("awake")).unwrap();
        assert!(awake.starts_with("-i -w "), "{awake}");
    }
    let landed = home.git(&["rev-list", "--count", "main..orch/G1"]);

    // Undo all merges of the goal: number 2 in the list, after the last merge alone. With tests
    // that fail it is taken and then refused, and the briefing says why.
    let tip = home.git(&["rev-parse", "orch/G1"]);
    home.mark("fails-tests");
    orch.goes("4", "ui.operate.finish.pick.undo");
    orch.goes("2", "ui.operate.keys.dialog");
    orch.enters("ui.operate.keys.dialog");
    let waits = [
        "ui.operate.keys.dialog",
        "ui.operate.sending",
        "ui.operate.settling",
    ];
    orch.until("the end of the wait", |p| !waits.iter().any(|k| has(p, k)));
    orch.goes("\u{1b}", "prepare.detail.check_failed");
    assert_eq!(home.git(&["rev-parse", "orch/G1"]), tip);
    home.unmark("fails-tests");

    // Tests that take longer than the 5 s after which a screen gives an answer up: it waits.
    home.mark("hold-tests");
    orch.goes("4", "ui.operate.finish.pick.undo");
    orch.goes("2", "ui.operate.keys.dialog");
    orch.enters("ui.operate.keys.dialog");
    let held = home.0.join("ran/held-tests");
    orch.until("the tests of the undo", |_| held.exists());
    let since = Instant::now();
    orch.shows("ui.operate.settling");
    while since.elapsed() < Duration::from_secs(6) {
        let page = orch.page();
        assert!(has(&page, "ui.operate.settling"), "{page}");
        thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(home.git(&["rev-parse", "orch/G1"]), tip);
    home.unmark("hold-tests");
    orch.shows("ui.operate.run.hold.human_undo");
    let left = home.git(&["ls-tree", "-r", "--name-only", "orch/G1"]);
    assert!(
        !left.contains("add.py") && !left.contains("whole"),
        "{left}"
    );
    let back = home.git(&["rev-list", "--count", "main..orch/G1"]);
    let count = |n: &str| n.trim().parse::<u32>().unwrap();
    assert_eq!(count(&back), count(&landed) + 2);
    // Nothing of it touched the person's own branch and files.
    assert_eq!(home.git(&["rev-parse", "main"]), first);
    assert_eq!(home.git(&["status", "--porcelain"]), "");
    assert_eq!(home.calls(), CALLS);
}

#[test]
fn a_goal_goes_on_in_the_background_after_one_question() {
    let home = Home::new();
    home.mark("hold-build");
    let orch = home.running();
    home.called("build");
    orch.leaves("1", "leave_background");
    home.unmark("hold-build");
    home.until("the end", |s| s["goals"][0]["cards_merged"] == 3);
    let mut orch = home.orch();
    orch.opens();
    orch.briefed();
    // Only the landing is left, which waits for the person anyway.
    orch.leaves_unasked();
}

fn paused(status: &serde_json::Value) -> bool {
    status["engine"]["paused_reason"] == "lease_lost"
}

/// A pause on the way out, and one before it, are the person's own: opening `orch` again does not
/// lift them.
fn a_persons_pause_stays(before: bool) {
    let home = Home::new();
    home.mark("hold-build");
    let mut orch = home.running();
    home.called("build");
    let by_person = |s: &serde_json::Value| s["engine"]["paused_reason"] == "human";
    if before {
        orch.presses("p", "the pause", |_| by_person(&home.status()));
    }
    orch.leaves("2", "leave_still_paused");
    assert!(by_person(&home.status()));
    home.unmark("hold-build");
    thread::sleep(Duration::from_secs(4));
    // The build that ran finishes; not even its judge starts.
    assert_eq!(home.calls(), CALLS[..6]);
    assert!(by_person(&home.status()));

    let mut orch = home.orch();
    orch.opens();
    orch.goes("g", "ui.operate.paused");
    assert!(by_person(&home.status()));
    orch.presses("p", "the end of the pause", |_| !by_person(&home.status()));
    orch.briefed();
    assert_eq!(home.calls(), CALLS);
}

#[test]
fn a_goal_paused_on_the_way_out_starts_nothing_until_the_person_lifts_it() {
    a_persons_pause_stays(false);
}

#[test]
fn a_pause_before_leaving_stays_and_the_worker_that_still_runs_is_asked_about() {
    a_persons_pause_stays(true);
}

#[test]
fn a_goal_whose_terminal_was_closed_pauses_and_goes_on_when_orch_is_opened_again() {
    let home = Home::new();
    home.mark("hold-build");
    let orch = home.running();
    home.called("build");
    drop(orch);
    home.until("the pause", paused);
    home.unmark("hold-build");
    thread::sleep(Duration::from_secs(4));
    // The build that ran finishes; not even its judge starts.
    assert_eq!(home.calls(), CALLS[..6]);
    home.goes_on();
}

/// The manager dies without a word (`kill -9`) while a call of this kind runs. The next `orch`
/// starts another, which ends what the dead one left and does that step again, once.
fn a_killed_manager_is_replaced(kind: &str, at: usize) {
    let home = Home::new();
    let held = format!("hold-{kind}");
    home.mark(&held);
    let orch = home.running();
    home.called(kind);
    home.kill_manager();
    drop(orch);

    let mut orch = home.orch();
    orch.opens();
    let again = || home.calls().iter().filter(|c| *c == kind).count() == 2;
    home.sees("the step again", again);
    // The page of the goal says that it went on by itself.
    orch.goes("g", "ui.operate.run.resumed");
    home.unmark(&held);
    orch.briefed();
    let mut calls = CALLS.to_vec();
    calls.insert(at, kind);
    assert_eq!(home.calls(), calls);
    assert_eq!(home.status()["goals"][0]["cards_merged"], 3);
    orch.goes("2", "ui.operate.finish.pick.landing");
    orch.goes("1", "ui.operate.keys.dialog");
    orch.goes("\r", "brief.landing.done_branch");
    // Each change was merged once.
    let merged = home.git(&["log", "--format=%s", "main..orch/G1"]);
    let merged: Vec<&str> = merged.lines().collect();
    assert_eq!(merged, ["orch: C00003 whole-test", "orch: C00002 add"]);
}

#[test]
fn a_manager_killed_while_a_worker_runs_is_replaced() {
    a_killed_manager_is_replaced("build", 5);
}

#[test]
fn a_manager_killed_while_a_judge_runs_is_replaced() {
    a_killed_manager_is_replaced("judge", 4);
}

/// A worker has a deadline process of its own (§2.1, §7.3), so it ends without its manager and
/// before anybody opens `orch` again.
#[test]
fn a_worker_whose_manager_was_killed_ends_by_itself() {
    let home = Home::new();
    home.mark("hold-build");
    let orch = home.running();
    home.called("build");
    let report = |reason: &str| {
        let attempts = fs::read_dir(home.0.join("state/attempts")).ok()?;
        attempts
            .filter_map(|a| fs::read(a.ok()?.path().join("selfdeadline.json")).ok())
            .filter_map(|r| serde_json::from_slice::<serde_json::Value>(&r).ok())
            .find(|r| r["reason"] == reason)
    };
    // Its deadline process says so only once it started the CLI, which may log its call first.
    home.sees("a worker under its own deadline", || {
        report("running").is_some()
    });
    let running = report("running").unwrap();
    let group: libc::pid_t = running["wrapper_pid"].to_string().parse().unwrap();
    home.kill_manager();
    drop(orch);
    home.sees("the end of the worker", || report("parent_gone").is_some());
    home.sees("the end of its group", || {
        // SAFETY: signal 0 only asks whether the group is there.
        unsafe { libc::kill(-group, 0) != 0 }
    });
}

#[test]
fn a_full_stop_on_the_screen_ends_the_worker_and_holds_until_a_person_lifts_it() {
    let home = Home::new();
    home.mark("hold-build");
    let mut orch = home.running();
    home.called("build");
    orch.press("!");
    // The worker would wait for ever: the manager ends only because it ended the worker.
    home.until("the stop", |s| s["engine"]["state"] == "offline");
    assert_eq!(home.status()["engine"]["stops"][0]["scope"], "all");
    // Everything stands already, so leaving asks nothing.
    orch.leaves_unasked();

    // Anything but Enter leaves the stop as it is.
    let mut orch = home.orch();
    let asked = ko("open_stopped");
    orch.until("the question", |_| orch.said(&asked) == 1);
    orch.types("n\r");
    orch.until("the refusal", |_| orch.said(&ko("open_cancelled")) == 1);
    drop(orch.keys.take());
    orch.until("its end", |_| orch.out.with_extension("rc").exists());
    assert_eq!(home.status()["engine"]["stops"][0]["scope"], "all");

    home.unmark("hold-build");
    let mut orch = home.orch();
    orch.until("the question", |_| orch.said(&asked) == 1);
    orch.types("\r");
    orch.opens();
    orch.briefed();
    // Only the ended build ran again.
    let mut calls = CALLS.to_vec();
    calls.insert(5, "build");
    assert_eq!(home.calls(), calls);
}

#[test]
fn a_card_held_after_three_strikes_goes_on_with_a_hint() {
    let home = Home::new();
    home.mark("judge-fails");
    let mut orch = home.running();
    home.until("the hold", |s| s["goals"][0]["held"] == 1);
    // The next worker was told what the judge found.
    assert!(home.prompt("add-test").contains("Missing edge case"));
    home.unmark("judge-fails");
    orch.shows("todo.unhold.title");
    let page = orch.goes("\r", "action.hold_retry_hint.label");
    assert!(has(&page, "Missing edge case"), "{page}");
    assert!(
        !has(&page, "diagnosis.check.not_run.runner_crashed"),
        "{page}"
    );
    orch.goes("1", "ui.operate.ask.hint");
    orch.types("mind the empty note");
    orch.goes("\r", "ui.operate.keys.dialog");
    orch.enters("ui.operate.keys.dialog");
    orch.briefed();
    assert!(home.prompt("add-test").contains("mind the empty note"));
    // An unchanged change was not judged again, and one hint was enough.
    let calls = home.calls();
    let count = |kind: &str| calls.iter().filter(|c| *c == kind).count();
    assert_eq!((count("add-test"), count("judge")), (4, 4), "{calls:?}");
}

/// Two failures at one gate, then a model that questions the card instead of trying again: the
/// person takes the new plan with two keys, and never looks for a cause.
#[test]
fn a_card_with_a_broken_premise_is_planned_again_once_the_person_takes_the_plan() {
    let home = Home::new();
    home.mark("judge-fails-build");
    home.mark("premise-breaks");
    let mut orch = home.running();
    let page = orch.until("the new plan", |page| page.contains("add-again"));
    assert!(has(&page, "todo.unhold.premise.title"), "{page}");
    for said in ["One file holds every note", "read the design"] {
        assert!(page.contains(said), "{said}:\n{page}");
    }
    let asked = home.prompt("review");
    let (_, failed) = asked.split_once("from=first_failure>>").unwrap();
    assert!(failed.contains("from=second_failure>>") && failed.contains("The note is lost"));
    assert!(home.prompt("replan").contains("One file holds every note"));

    orch.goes("\r", "ui.operate.keys.dialog");
    orch.enters("ui.operate.keys.dialog");
    orch.briefed();
    let trouble = ["build", "judge", "build", "review", "replan", "again"];
    assert_eq!(home.calls()[5..11], trouble);
    assert_eq!(home.status()["goals"][0]["cards_merged"], 3);
    let db = orch_store::open_read_only(home.0.join("state/orch.db")).unwrap();
    let count = |sql| db.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
    let reviews = "SELECT COUNT(*) FROM ledger WHERE role_tag = 'premise'";
    assert_eq!(count(reviews), 1);
    let modes = "SELECT COUNT(*) FROM attempts WHERE mode = 'premise_review'";
    assert_eq!(count(modes), 1);
}

#[test]
fn a_review_that_finds_the_cause_is_judged_and_merged_like_any_other_attempt() {
    let home = Home::new();
    home.mark("judge-fails-build");
    let mut orch = home.running();
    orch.briefed();
    let trouble = ["build", "judge", "build", "review", "judge", "whole-test"];
    assert_eq!(home.calls()[5..11], trouble);
}

#[test]
fn a_cancelled_goal_makes_no_card() {
    let home = Home::new();
    let mut orch = home.blueprint("a notes command");
    orch.goes("c", "ui.operate.keys.dialog");
    // Going back cancels nothing.
    orch.goes("\u{1b}", "ui.operate.keys.blueprint");
    assert_eq!(home.status()["goals"][0]["phase"], "blueprint");
    orch.goes("c", "ui.operate.keys.dialog");
    orch.enters("ui.operate.keys.dialog");
    home.until("the cancelling", |s| s["goals"][0]["phase"] == "cancelled");
    orch.leaves_unasked();
    assert_eq!(home.calls(), ["questions", "design"]);
    assert_eq!(home.git(&["branch", "--format=%(refname:short)"]), "main\n");
}

/// A worker that says what it lacks holds its own card, without a strike; the others go on.
#[test]
fn a_blocked_card_is_held_alone_and_goes_on_once_a_person_says_so() {
    let home = Home::with(&cards(true));
    home.mark("blocks-build");
    let mut orch = home.running();
    // `add-test` and both of the independent cards are through; `whole-test` waits for `add`.
    home.until("the others", |s| {
        s["goals"][0]["held"] == 1 && s["goals"][0]["cards_merged"] == 2
    });
    let mut others = home.calls().split_off(3);
    others.sort_unstable();
    let through = [
        "add-test",
        "build",
        "judge",
        "judge",
        "judge",
        "side",
        "side-test",
    ];
    assert_eq!(others, through);
    let page = orch.goes("\r", "action.hold_retry_hint.label");
    let lacks = fixed(&KO, "diagnosis.blocked.missing_env");
    assert!(page.contains(&lacks.replace("{attempt}", "1")), "{page}");

    home.unmark("blocks-build");
    orch.goes("1", "ui.operate.ask.hint");
    orch.types("the key is there now");
    orch.goes("\r", "ui.operate.keys.dialog");
    orch.enters("ui.operate.keys.dialog");
    orch.briefed();
    assert!(home.prompt("build").contains("the key is there now"));
    assert_eq!(
        home.calls()[10..],
        ["build", "judge", "whole-test", "judge"]
    );
    assert_eq!(home.status()["goals"][0]["cards_merged"], 5);
}

/// A change that throws stored data away waits after its judge, over a manager that dies, for
/// the person: put aside, let out again and merged, and the briefing says who did that (§25.5).
#[test]
fn a_change_that_is_hard_to_undo_waits_for_the_person_before_its_merge() {
    let home = Home::new();
    home.mark("drops-table");
    let orch = home.running();
    let asked = |s: &serde_json::Value| {
        let rows = s["todo"].as_array().unwrap();
        rows.iter().any(|row| row["kind"] == "one_way_review")
    };
    home.until("the question", asked);
    home.kill_manager();
    drop(orch);

    let mut orch = home.orch();
    orch.opens();
    let why = |p: &str| has(p, "one_way.destructive_data.why");
    orch.until("the question on the goal's page", why);
    orch.goes("d", "DROP TABLE notes");
    orch.goes("\u{1b}", "action.one_way_hold.label");
    orch.goes("x", "ui.operate.run.hold.one_way");
    assert_eq!(home.calls().len(), 7, "nothing goes on without it");
    orch.goes("\r", "ui.operate.keys.dialog");
    orch.enters("ui.operate.keys.dialog");
    orch.briefed();
    let page = orch.page();
    for told in [
        "one_way.destructive_data.undo",
        "ui.operate.finish.one_way_approved",
    ] {
        assert!(has(&page, told), "{told}:\n{page}");
    }
    assert_eq!(home.calls(), CALLS);
}

/// The database as a program of schema 4 left it: that schema, and nothing a later one adds.
fn as_schema_4(path: &Path) {
    let old = path.with_extension("v4");
    let mut db = orch_store::open(&old).unwrap();
    assert_eq!(orch_store::migrate_to(&mut db, 4).unwrap(), 4);
    db.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
    db.execute("ATTACH ?1 AS new", [path.to_str().unwrap()])
        .unwrap();
    let names = |db: &orch_store::Connection, sql: &str| -> Vec<String> {
        let mut stmt = db.prepare(sql).unwrap();
        let rows = stmt.query_map([], |r| r.get(0)).unwrap();
        rows.collect::<Result<_, _>>().unwrap()
    };
    let tables =
        "SELECT name FROM main.sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite_%'";
    for table in names(&db, tables) {
        let columns = format!("SELECT name FROM pragma_table_info('{table}', 'main')");
        let columns = names(&db, &columns).join(", ");
        db.execute_batch(&format!(
            "DELETE FROM main.{table};
             INSERT INTO main.{table} ({columns}) SELECT {columns} FROM new.{table}"
        ))
        .unwrap();
    }
    db.execute("UPDATE main.attempts SET one_way_json = NULL", [])
        .unwrap();
    db.execute_batch("DETACH new; PRAGMA journal_mode = DELETE")
        .unwrap();
    drop(db);
    for ending in ["-wal", "-shm"] {
        let mut side = path.as_os_str().to_owned();
        side.push(ending);
        let _ = fs::remove_file(side);
    }
    fs::rename(&old, path).unwrap();
}

/// A version without the classifier left a judged card in the merge queue. The new one looks at
/// its change before it merges, though main never moved.
#[test]
fn a_card_that_an_older_version_left_in_the_queue_is_asked_about_before_it_merges() {
    let home = Home::new();
    home.mark("drops-table");
    let orch = home.running();
    let asked = |s: &serde_json::Value| {
        let rows = s["todo"].as_array().unwrap();
        rows.iter().any(|row| row["kind"] == "one_way_review")
    };
    home.until("the question", asked);
    home.kill_manager();
    drop(orch);
    let db = home.0.join("state/orch.db");
    as_schema_4(&db);
    let read = || orch_store::open_read_only(&db).unwrap();
    assert_eq!(orch_store::user_version(&read()).unwrap(), 4);
    let main = || {
        let sql = "SELECT canonical_path FROM repos";
        let at: String = read().query_row(sql, [], |r| r.get(0)).unwrap();
        home.git(&["--git-dir", &at, "rev-parse", "refs/heads/main"])
    };
    let before = main();

    let mut orch = home.orch();
    orch.opens();
    home.until("the question of the new version", asked);
    let version = orch_store::user_version(&read()).unwrap();
    assert_eq!(version, orch_store::SCHEMA_VERSION);
    assert_eq!(main(), before, "nothing merges before the answer");
    let merged = |s: &serde_json::Value| s["goals"][0]["cards_merged"].as_i64().unwrap();
    let had = merged(&home.status());
    // The goal's page opens by itself if the question was there before the screen, and `g` would
    // then open its menu.
    let goal = "ui.operate.run.cards_now";
    let page = orch.until("a page with the question", |p| {
        has(p, goal) || has(p, "ui.operate.keys.open")
    });
    if !has(&page, goal) {
        orch.goes("g", goal);
    }
    orch.enters("one_way.destructive_data.why");
    home.until("the merge", |s| merged(s) > had);
    assert_ne!(main(), before);
}

/// A change the person put aside can be made by hand instead. What they made is asked about
/// again, and the page shows that change and not the worker's.
#[test]
fn a_hard_to_undo_change_put_aside_is_fixed_by_hand_and_asked_about_as_it_is_now() {
    let home = Home::new();
    home.mark("drops-table");
    let mut orch = home.running();
    orch.until("the question", |p| has(p, "action.one_way_hold.label"));
    orch.goes("x", "ui.operate.run.hold.one_way");
    // The first look at why it is held comes too late, and the second one in time.
    home.looks_up_late();
    orch.goes("d", "action.hold_open_workspace.label");
    assert!(!home.0.join("ran/late").exists());
    let back = |p: &str| has(p, "ui.operate.edit.folder_closed");
    orch.picks("action.hold_open_workspace.label", back);
    let folder = fs::read_to_string(home.0.join("ran/edited")).unwrap();
    let own = "db.execute(\"DELETE FROM notes\")\n";
    fs::write(Path::new(folder.trim()).join("src/notes/add.py"), own).unwrap();
    orch.hands_in();
    orch.enters("ui.operate.keys.dialog");
    home.until("the end of the hold", |s| s["goals"][0]["held"] == 0);
    orch.until("the end of the checks", |p| has(p, "one_way.waiting"));
    // The mark stayed with a card while the hold's row was gone.
    orch.press("\u{1b}[A");
    orch.press("\u{1b}[A");
    orch.until("the question", |p| has(p, "action.one_way_hold.label"));
    home.looks_up_late();
    let page = orch.goes("d", "DELETE FROM notes");
    assert!(!page.contains("DROP TABLE"), "{page}");
}

/// A person's own fix is checked while the screen waits. One that fails says why on the card's
/// row, and the same folder can be handed in again.
#[test]
fn a_persons_own_fix_that_fails_says_why_and_is_taken_once_it_passes() {
    let home = Home::new();
    home.mark("blocks-build");
    let mut orch = home.running();
    home.until("the hold", |s| s["goals"][0]["held"] == 1);
    orch.goes("\r", "action.hold_workspace_done.label");
    // The folder opens in the person's editor, which says here where it is.
    let back = |p: &str| has(p, "ui.operate.edit.folder_closed");
    orch.picks("action.hold_open_workspace.label", back);
    let folder = fs::read_to_string(home.0.join("ran/edited")).unwrap();
    let folder = Path::new(folder.trim());
    assert!(folder.ends_with("human/C00002"), "{folder:?}");
    fs::create_dir_all(folder.join("src/notes")).unwrap();
    fs::write(folder.join("src/notes/add.py"), "whole\n").unwrap();

    home.mark("fails-tests");
    orch.hands_in();
    orch.enters("ui.operate.keys.dialog");
    let waits = [
        "ui.operate.keys.dialog",
        "ui.operate.sending",
        "ui.operate.settling",
    ];
    orch.until("the end of the wait", |p| !waits.iter().any(|k| has(p, k)));
    orch.press("\u{1b}");
    orch.until("why", |p| p.contains("manual_fix#1:check_failed:"));
    assert_eq!(home.status()["goals"][0]["held"], 1);

    home.unmark("fails-tests");
    orch.goes("\r", "action.hold_workspace_done.label");
    orch.hands_in();
    orch.enters("ui.operate.keys.dialog");
    home.until("the end of the hold", |s| s["goals"][0]["held"] == 0);
    orch.until("a row without the reason", |p| !p.contains("manual_fix#"));
}

/// Nothing is there yet: orch makes the repository, and its own first commit.
#[test]
fn a_goal_starts_in_an_empty_folder() {
    let home = Home::empty();
    let mut orch = home.running_a("a notes demo");
    orch.briefed();
    assert_eq!(home.calls(), CALLS);
    let status = home.status();
    assert_eq!(status["goals"][0]["playbook"], "prototype");
    assert_eq!(status["goals"][0]["cards_merged"], 3);
    // The person's branch holds the first commit alone until they say where the result goes.
    assert_eq!(home.git(&["rev-list", "--count", "main"]), "1\n");
    assert_eq!(home.git(&["status", "--porcelain"]), "");
    assert!(!home.0.join("work/src").exists());
}

/// The third choice on the way out stops the worker that runs.
#[test]
fn leaving_can_stop_everything_while_a_worker_runs() {
    let home = Home::new();
    home.mark("hold-build");
    let orch = home.running();
    home.called("build");
    orch.leaves("3", "stop_accepted");
    // The worker would wait for ever: the manager ends only because it ended the worker.
    home.until("the stop", |s| s["engine"]["state"] == "offline");
    assert_eq!(home.status()["engine"]["stops"][0]["scope"], "all");
    assert_eq!(home.calls(), CALLS[..6]);
}

/// A design that breaks a rule cannot be confirmed; the person's words make the next one.
#[test]
fn a_design_that_breaks_a_rule_is_made_again_as_the_person_says() {
    let home = Home::new();
    home.mark("overlaps");
    let mut orch = home.blueprint("a notes command");
    orch.shows("violation.zones_overlap");
    // The list has this title already, and the refusal repeats it below.
    let title = fixed(&KO, "ui.operate.violations");
    orch.presses("\r", "the refusal", |page| {
        page.matches(&title).count() == 2
    });
    assert_eq!(home.status()["goals"][0]["phase"], "blueprint");
    // The engine had the planner try once more by itself before it asked the person.
    assert_eq!(home.calls(), ["questions", "design", "design"]);

    orch.goes("e", "ui.operate.ask.revise");
    orch.types("one zone is enough");
    orch.presses("\r", "the second design", |page| {
        page.contains(" v2 ") && !has(page, "violation.zones_overlap")
    });
    assert!(home.prompt("design").contains("one zone is enough"));
    orch.goes("\r", "ui.operate.auto_launch");
    orch.launches();
    orch.briefed();
    assert_eq!(home.status()["goals"][0]["cards_merged"], 3);
}
