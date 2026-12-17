//! Parity with the frozen Python reference for the git runner of `orch.gitops`: argument
//! checks, `parse_git_version`, `content_id`, the error text, and `Git` itself run against
//! the same fake git (a shell script that prints its argv and environment, fails or hangs)
//! and against the real git for `patch_id`.
//!
//! `tests/parity/gitops_driver.py` builds seeded inputs and prints the reference's answers.
//! The Korean setup messages are rendered here, never by the engine (R5).
//!
//! Needs python3 3.12 or newer on PATH; the test fails rather than skips without one.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use orch_engine::gitops::{
    self, ArgKind, CommitIdentity, Git, GitError, GitNote, GitOptions, GitSetupError, Run,
};
use serde_json::Value;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

static REFERENCE: LazyLock<Value> = LazyLock::new(|| {
    let root = repo_root();
    let driver = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/parity/gitops_driver.py");
    let out = Command::new("python3")
        .arg("-I")
        .arg(&driver)
        .arg(root.join("src"))
        .output()
        .expect("python3 must be on PATH for the parity tests");
    assert!(
        out.status.success(),
        "gitops_driver.py failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("driver prints JSON")
});

/// The runner test changes the working directory, which is shared by the whole process.
static CWD: Mutex<()> = Mutex::new(());

fn s(v: &Value) -> &str {
    v.as_str().expect("string")
}

fn unhex(v: &Value) -> Vec<u8> {
    let t = s(v);
    (0..t.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&t[i..i + 2], 16).expect("hex"))
        .collect()
}

fn strs(v: &Value) -> Vec<String> {
    v.as_array()
        .expect("array")
        .iter()
        .map(|x| s(x).to_owned())
        .collect()
}

fn triple(v: &Value) -> (u64, u64, u64) {
    let a = v.as_array().expect("array");
    let n = |i: usize| a[i].as_u64().expect("number");
    (n(0), n(1), n(2))
}

/// The person-facing text of a setup error, as the reference words it.
fn setup_ko(e: &GitSetupError) -> String {
    let min = gitops::fmt_version(gitops::MIN_GIT_VERSION);
    match e {
        GitSetupError::NotFound => format!("git을 찾을 수 없습니다. git {min} 이상을 설치하세요."),
        GitSetupError::UnknownVersion(out) => format!("git 버전을 알 수 없습니다: {out}"),
        GitSetupError::TooOld(v) => format!(
            "git {min} 이상이 필요합니다 (지금 {}). 새 git을 설치하고 다시 실행하세요.",
            gitops::fmt_version(*v)
        ),
        GitSetupError::Git(e) => e.to_string(),
    }
}

#[test]
fn constants_match() {
    let c = &REFERENCE["consts"];
    assert_eq!(strs(&c["safe_config"]), gitops::SAFE_CONFIG);
    assert_eq!(triple(&c["min"]), gitops::MIN_GIT_VERSION);
    assert_eq!(triple(&c["merge_base"]), gitops::MERGE_BASE_OPTION_VERSION);
    assert_eq!(triple(&c["verbatim"]), gitops::PATCH_ID_VERBATIM_VERSION);
    let t: Vec<f64> = c["timeouts"]
        .as_array()
        .expect("array")
        .iter()
        .map(|x| x.as_f64().expect("f64"))
        .collect();
    let ours = [
        gitops::DEFAULT_TIMEOUT,
        gitops::SLOW_TIMEOUT,
        gitops::DEFAULT_LOCK_TIMEOUT,
        gitops::KILL_WAIT,
    ];
    assert_eq!(t, ours.map(|d| d.as_secs_f64()));
    assert_eq!(c["tail"].as_u64(), Some(gitops::STDERR_TAIL_CHARS as u64));
    assert_eq!(
        strs(&c["prefixes"]),
        [
            gitops::SOURCE_PREFIX,
            gitops::WIP_PREFIX,
            gitops::IMPORT_PREFIX,
            gitops::BUNDLE_TMP_PREFIX
        ]
    );
    let mut ns = gitops::MANAGED_REF_NAMESPACES.to_vec();
    ns.sort_unstable();
    assert_eq!(strs(&c["namespaces"]), ns);
    assert_eq!(
        strs(&c["manager"]),
        [
            gitops::MANAGER_NAME,
            gitops::MANAGER_EMAIL,
            gitops::FIXED_DATE
        ]
    );
    assert_eq!(
        strs(&c["modes"]),
        [
            gitops::FILE_MODE,
            gitops::EXEC_MODE,
            gitops::SYMLINK_MODE,
            gitops::GITLINK_MODE
        ]
    );
    assert_eq!(s(&c["scheme"]), gitops::CONTENT_ID_SCHEME);
}

#[test]
fn argument_checks_match() {
    let mut seen = std::collections::BTreeMap::<&str, (usize, usize)>::new();
    for case in REFERENCE["checks"].as_array().expect("checks") {
        let kind = s(&case["kind"]);
        let value = s(&case["value"]);
        let want = &case["out"];
        let got: Option<Value> = match kind {
            "oid" => gitops::check_oid(value).ok().map(Value::from),
            "rev" => gitops::check_rev(value).ok().map(Value::from),
            "ref" => gitops::check_ref(value).ok().map(Value::from),
            "attempt" => gitops::check_attempt_id(value).ok().map(Value::from),
            "tree" => gitops::tree_path_parts(value).ok().map(Value::from),
            other => panic!("unknown kind {other}"),
        };
        let expected = if want.is_null() {
            None
        } else {
            Some(want.clone())
        };
        assert_eq!(got, expected, "{kind} {value:?}");
        let e = seen.entry(kind).or_default();
        if expected.is_some() {
            e.0 += 1
        } else {
            e.1 += 1
        }
    }
    // Both answers come up for every kind, so a check that always says yes or no fails.
    for (kind, (yes, no)) in &seen {
        assert!(*yes > 0 && *no > 0, "{kind}: {yes} accepted, {no} refused");
    }
    let err = gitops::check_ref("refs/a..b").expect_err("refused");
    assert_eq!(err.kind, ArgKind::Ref);
}

#[test]
fn identities_match() {
    for case in REFERENCE["identities"].as_array().expect("identities") {
        let (name, email) = (s(&case["name"]), s(&case["email"]));
        let got = CommitIdentity::new(name, email);
        assert_eq!(
            got.is_ok(),
            case["ok"].as_bool().expect("bool"),
            "{name:?} <{email:?}>"
        );
        if let Ok(id) = got {
            let env = id.env(Some(gitops::FIXED_DATE));
            assert_eq!(env.len(), 6);
            assert_eq!(env[0], ("GIT_AUTHOR_NAME", name.to_owned()));
        }
    }
}

#[test]
fn versions_match() {
    for case in REFERENCE["versions"].as_array().expect("versions") {
        let text = unhex(&case["text"]);
        let want = if case["out"].is_null() {
            None
        } else {
            Some(triple(&case["out"]))
        };
        assert_eq!(
            gitops::parse_git_version(&text),
            want,
            "{:?}",
            String::from_utf8_lossy(&text)
        );
    }
}

#[test]
fn content_ids_match() {
    let mut distinct = std::collections::HashSet::new();
    for case in REFERENCE["content"].as_array().expect("content") {
        let diff = unhex(&case["diff"]);
        let got = gitops::content_id(&diff);
        assert_eq!(got, s(&case["out"]), "{:?}", String::from_utf8_lossy(&diff));
        distinct.insert(got);
    }
    assert!(
        distinct.len() > 1000,
        "only {} distinct ids",
        distinct.len()
    );
}

#[test]
fn display_args_and_error_text_match() {
    for case in REFERENCE["display"].as_array().expect("display") {
        let argv = strs(&case["argv"]);
        let got: Vec<String> = gitops::display_args(&argv)
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(got, strs(&case["out"]), "{argv:?}");
    }
    for case in REFERENCE["errors"].as_array().expect("errors") {
        let argv: Vec<OsString> = strs(&case["argv"])
            .into_iter()
            .map(OsString::from)
            .collect();
        let note = s(&case["note"]);
        let note = (!note.is_empty()).then(|| GitNote::Other(note.to_owned()));
        let rc = i32::try_from(case["rc"].as_i64().expect("rc")).expect("i32");
        let e = GitError::new(argv, rc, &unhex(&case["stderr"]), note);
        assert_eq!(e.to_string(), s(&case["out"]));
    }
    for case in REFERENCE["gfmt"].as_array().expect("gfmt") {
        let x = case["x"].as_f64().expect("f64");
        assert_eq!(gitops::fmt_g(x), s(&case["out"]), "{x:?}");
    }
}

fn fake(dir: &Path, version: &str) -> PathBuf {
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).expect("bin dir");
    let p = bin.join(format!("git-{version}"));
    // Written by `sh`, so this process never holds it open for writing: on Linux a file
    // open for writing cannot be run (ETXTBSY), and a test thread that forks while
    // `fs::write` has it open passes that descriptor to its child until the child execs.
    let status = Command::new("sh")
        .args([
            "-c",
            r#"printf '%s' "$1" > "$2" && chmod 755 "$2""#,
            "sh",
            s(&REFERENCE["fake_git"]),
        ])
        .arg(&p)
        .status()
        .expect("write fake git");
    assert!(status.success(), "write fake git");
    p
}

fn masked(text: &[u8], dir: &Path) -> String {
    String::from_utf8_lossy(text).replace(&dir.display().to_string(), "<T>")
}

fn opt_path(v: &Value) -> Option<PathBuf> {
    v.as_str().map(PathBuf::from)
}

fn pid_gone(pid: libc::pid_t) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    if unsafe { libc::kill(pid, 0) } != 0 {
        return true;
    }
    // A container's first process may not reap orphans; a zombie is gone too.
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|st| {
        st.rsplit(')')
            .next()
            .is_some_and(|rest| rest.trim_start().starts_with('Z'))
    })
}

#[test]
fn the_runner_matches_on_a_fake_git() {
    let _cwd = CWD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let reference = &*REFERENCE;
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path().canonicalize().expect("canonical tmp");
    let before = std::env::current_dir().expect("cwd");
    std::env::set_current_dir(&dir).expect("chdir");
    let config = dir.join("gitconfig");
    std::fs::write(&config, "").expect("config");
    let fake_path = s(&reference["fake_path"]).to_owned();
    let opts = |binary: PathBuf| GitOptions {
        binary: Some(binary),
        timeout: Duration::from_secs(5),
        path: Some(fake_path.clone()),
        identity: None,
    };
    let g = Git::new(Path::new("gitconfig"), opts(fake(&dir, "2.45.1"))).expect("fake git 2.45.1");
    assert_eq!(g.version, (2, 45, 1));
    let env = g.env(Some(Path::new("i")), &[("PATH", "/over"), ("EXTRA", "1")]);
    let paths: Vec<_> = env.iter().filter(|(k, _)| k == "PATH").collect();
    assert_eq!(paths.len(), 1, "a caller's variable replaces the fixed one");
    assert_eq!(paths[0].1, "/over");
    assert_eq!(env.last().map(|(k, _)| k.as_str()), Some("EXTRA"));

    for case in reference["runs"].as_array().expect("runs") {
        let args = strs(&case["args"]);
        let config_opts = strs(&case["config"]);
        let config_refs: Vec<&str> = config_opts.iter().map(String::as_str).collect();
        let env_pairs: Vec<(String, String)> = case["env"]
            .as_array()
            .expect("env")
            .iter()
            .map(|p| (s(&p[0]).to_owned(), s(&p[1]).to_owned()))
            .collect();
        let env_refs: Vec<(&str, &str)> = env_pairs
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let (git_dir, work_tree, index) = (
            opt_path(&case["git_dir"]),
            opt_path(&case["work_tree"]),
            opt_path(&case["index_file"]),
        );
        let res = g
            .run(
                &args,
                &Run {
                    git_dir: git_dir.as_deref(),
                    work_tree: work_tree.as_deref(),
                    index_file: index.as_deref(),
                    config: &config_refs,
                    env: &env_refs,
                    ..Run::default()
                },
            )
            .expect("fake run");
        assert_eq!(
            i64::from(res.returncode),
            case["returncode"].as_i64().expect("rc")
        );
        assert_eq!(masked(&res.stdout, &dir), s(&case["stdout"]), "{args:?}");
        let argv: Vec<String> = res
            .argv
            .iter()
            .map(|a| masked(a.as_encoded_bytes(), &dir))
            .collect();
        let mut want = strs(&case["argv"]);
        // The binary path is the fake's own, under <T>.
        want[0] = masked(g.binary.as_os_str().as_encoded_bytes(), &dir);
        assert_eq!(argv, want);
    }

    let fails = reference["failures"].as_array().expect("failures");
    let err = g.run(&["fail"], &Run::default()).expect_err("exit 3");
    assert_eq!(
        masked(err.to_string().as_bytes(), &dir),
        s(&fails[0]["str"])
    );
    assert_eq!(err.returncode, 3);
    let res = g
        .run(
            &["fail"],
            &Run {
                ok: &[0, 3],
                ..Run::default()
            },
        )
        .expect("3 is ok");
    assert_eq!(res.returncode, 3);
    assert_eq!(masked(&res.stderr, &dir), s(&fails[1]["stderr"]));

    let pid_file = dir.join("hang.pid");
    let pid_text = pid_file.display().to_string();
    let started = std::time::Instant::now();
    let err = g
        .run(
            &["hang"],
            &Run {
                timeout: Some(Duration::from_millis(500)),
                env: &[("HANG_PID", &pid_text)],
                ..Run::default()
            },
        )
        .expect_err("timed out");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the hang was not cut short"
    );
    assert!(err.timed_out());
    assert_eq!(err.returncode, -9);
    assert_eq!(
        masked(err.to_string().as_bytes(), &dir),
        s(&fails[2]["str"])
    );
    let pid: libc::pid_t = std::fs::read_to_string(&pid_file)
        .expect("pid")
        .trim()
        .parse()
        .expect("pid");
    // Checked once per round: asked again after it is gone, the number may already
    // belong to a new process of a test running beside this one.
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    let mut gone = pid_gone(pid);
    while !gone && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
        gone = pid_gone(pid);
    }
    assert!(gone, "the hanging git's child {pid} outlived the kill");

    for case in reference["setup"].as_array().expect("setup") {
        let version = s(&case["version"]);
        let got = match version {
            "missing" => Git::new(&config, opts(dir.join("bin/missing"))),
            "nowhere" => Git::new(
                &config,
                GitOptions {
                    path: Some(dir.join("nowhere").display().to_string()),
                    ..GitOptions::default()
                },
            ),
            v => Git::new(&config, opts(fake(&dir, v))),
        };
        match (got, case["error"].as_str()) {
            (Ok(git), None) => assert_eq!(git.version, triple(&case["got"])),
            (Err(e), Some(want)) => assert_eq!(setup_ko(&e), want, "{version}"),
            (got, want) => panic!("{version}: got {got:?}, want error {want:?}"),
        }
    }
    std::env::set_current_dir(before).expect("chdir back");
}

#[test]
fn patch_ids_match_on_the_real_git() {
    let reference = &*REFERENCE;
    assert!(
        reference["real_git"].as_bool().expect("bool"),
        "the parity tests need git on PATH"
    );
    let tmp = tempfile::tempdir().expect("tempdir");
    let config = tmp.path().join("gitconfig");
    std::fs::write(&config, "").expect("config");
    let g = Git::new(&config, GitOptions::default()).expect("real git");
    for case in reference["patch_ids"].as_array().expect("patch ids") {
        let diff = unhex(&case["diff"]);
        assert_eq!(g.patch_id(&diff).expect("patch-id"), s(&case["out"]));
    }
    let res = g.run(&["rev-parse", "--is-bare-repository"], &Run::default());
    let err = res.expect_err("no repository from /");
    assert_eq!(err.returncode, 128);
    assert!(
        err.to_string()
            .starts_with("git failed (exit 128): rev-parse --is-bare-repository\n")
    );
}
