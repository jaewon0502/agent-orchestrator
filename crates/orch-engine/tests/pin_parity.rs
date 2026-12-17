//! Parity with the frozen Python reference for acceptance pins (`orch.acceptance`: `pin`,
//! `preview_pin`, `load_pin`, `build_start_tree`, `verify_hashes`), run on a real
//! repository.
//!
//! `tests/parity/pin_driver.py` builds a bare repository with plumbing, copies it to its
//! own side, runs a list of operations and prints each with the reference's answer. This
//! test copies the same repository to a side of its own, runs the same list in order and
//! compares every field, commit ids included. The Korean messages are rendered here (R5).
//!
//! Needs python3 3.12 or newer and git on PATH; the test fails rather than skips without
//! them.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;
use std::time::Duration;

use orch_engine::acceptance::{
    HashProblem, Pin, PinError, PinInput, build_start_tree, load_pin, narrow, pin, preview_pin,
    verify_hashes,
};
use orch_engine::gitops::{
    Canonical, CanonicalError, DEFAULT_LOCK_TIMEOUT, FILE_MODE, Git, GitOptions, Invalid, Run,
    TreeEntry,
};
use serde_json::{Value, json};
use tempfile::TempDir;

struct Reference {
    root: TempDir,
    ops: Vec<Value>,
}

static REFERENCE: LazyLock<Reference> = LazyLock::new(|| {
    let root = tempfile::tempdir().expect("temp dir");
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let out = Command::new("python3")
        .arg("-I")
        .arg(manifest.join("tests/parity/pin_driver.py"))
        .arg(manifest.join("../../src"))
        .arg(root.path())
        .output()
        .expect("python3 must be on PATH for the parity tests");
    assert!(
        out.status.success(),
        "pin_driver.py failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).expect("driver prints JSON");
    Reference {
        root,
        ops: v["ops"].as_array().expect("ops").clone(),
    }
});

fn s(v: &Value) -> &str {
    v.as_str().expect("string")
}

fn strs(v: &Value) -> Vec<String> {
    v.as_array()
        .expect("array")
        .iter()
        .map(|x| s(x).to_owned())
        .collect()
}

fn pairs(v: &Value) -> BTreeMap<String, String> {
    v.as_array()
        .expect("pairs")
        .iter()
        .map(|p| (s(&p[0]).to_owned(), s(&p[1]).to_owned()))
        .collect()
}

fn problem_ko(p: &HashProblem) -> String {
    match p {
        HashProblem::Missing(p) => format!("수락 테스트 파일이 없습니다: {p}"),
        HashProblem::NotRegular(p) => format!("수락 테스트 파일이 일반 파일이 아닙니다: {p}"),
        HashProblem::Differs(p) => format!("수락 테스트 파일이 고정본과 다릅니다: {p}"),
        HashProblem::Unpinned(p) => {
            format!("고정되지 않은 파일이 수락 테스트 경로에 있습니다: {p}")
        }
    }
}

fn show(p: &Pin) -> Value {
    json!({
        "card_id": p.card_id,
        "ref": p.git_ref,
        "commit": p.commit,
        "tree": p.tree,
        "paths": p.paths,
        "file_hashes": p.hashes_record(),
    })
}

struct Side {
    dir: PathBuf,
    canonical: Canonical,
    made: HashMap<usize, Pin>,
}

/// The operation names a pin that was not made; it is not run.
struct Upstream;

impl Side {
    fn mask(&self, text: &str) -> String {
        text.replace(&self.dir.display().to_string(), "<S>")
    }

    fn git_error(&self, e: &CanonicalError) -> Value {
        match e {
            CanonicalError::Git(g) => {
                let kind = if g.timed_out() {
                    "GitTimeout"
                } else {
                    "GitError"
                };
                json!({"err": kind, "msg": self.mask(&g.to_string())})
            }
            other => json!({"err": "ValueError", "msg": self.mask(&other.to_string())}),
        }
    }

    fn error(&self, e: &PinError) -> Value {
        let ko = |msg: String| json!({"err": "PinError", "msg": msg});
        match e {
            e if e.is_value_error() => {
                json!({"err": "ValueError", "msg": self.mask(&e.to_string())})
            }
            PinError::NoFiles => ko("고정할 수락 테스트 파일이 없습니다".to_owned()),
            PinError::NotRegular(p) => ko(format!(
                "수락 테스트 경로에 일반 파일이 아닌 항목이 있습니다: {p}"
            )),
            PinError::Exists(c) => json!({
                "err": "PinExists",
                "msg": format!("{c}의 수락 테스트는 이미 다른 내용으로 고정되어 있습니다"),
            }),
            PinError::Mismatch { card_id, problem } => ko(format!(
                "{card_id}의 고정된 수락 테스트가 기록과 다릅니다: {}",
                problem_ko(problem)
            )),
            PinError::NotLaid { card_id, problem } => ko(format!(
                "{card_id}의 수락 테스트를 시작 트리에 올리지 못했습니다: {}",
                problem_ko(problem)
            )),
            PinError::Lock(l) => json!({"err": "RepoLockTimeout", "msg": l.to_string()}),
            PinError::Canonical(c) => self.git_error(c),
            other => json!({"err": "Other", "msg": other.to_string()}),
        }
    }

    fn made(&self, k: &Value) -> Result<&Pin, Upstream> {
        let k = usize::try_from(k.as_u64().expect("index")).expect("index");
        self.made.get(&k).ok_or(Upstream)
    }

    fn card(&self, v: &Value) -> Result<String, Upstream> {
        match v {
            Value::Object(m) => Ok(self.made(&m["card_of"])?.card_id.clone()),
            v => Ok(s(v).to_owned()),
        }
    }

    fn paths(&self, v: &Value) -> Result<Vec<String>, Upstream> {
        match v {
            Value::Object(m) => Ok(self.made(&m["paths_of"])?.paths.clone()),
            v => Ok(strs(v)),
        }
    }

    fn hashes(&self, v: &Value) -> Result<BTreeMap<String, String>, Upstream> {
        match v {
            Value::Object(m) => Ok(self.made(&m["hashes_of"])?.file_hashes.clone()),
            v => Ok(pairs(v)),
        }
    }

    fn pin_arg(&self, x: &Value) -> Result<Pin, Upstream> {
        let mut p = self.made(&x["of"])?.clone();
        if let Some(n) = x.get("narrow").filter(|n| !n.is_null()) {
            p = narrow(&p, &strs(n)).expect("narrow");
        }
        if let Some(h) = x.get("hashes").filter(|h| !h.is_null()) {
            p.file_hashes = pairs(h);
        }
        Ok(p)
    }

    /// Run `f` with the lock already held when `held`, passing the lock timeout to use.
    fn locked<T>(&self, held: bool, f: impl FnOnce(Option<Duration>) -> T) -> T {
        if held {
            let _guard = self.canonical.lock(Duration::from_secs(5)).expect("lock");
            f(None)
        } else {
            f(Some(DEFAULT_LOCK_TIMEOUT))
        }
    }

    fn run(&mut self, i: usize, op: &str, a: &Value) -> Result<Value, Upstream> {
        let held = a["held"].as_bool().unwrap_or(false);
        Ok(match op {
            "pin" | "preview" => {
                let paths = strs(&a["paths"]);
                let got = self.locked(held, |lock| {
                    let input = PinInput {
                        card_id: s(&a["card"]),
                        base_commit: s(&a["base"]),
                        test_result_tree: s(&a["result"]),
                        acceptance_paths: &paths,
                        lock,
                    };
                    if op == "pin" {
                        pin(&self.canonical, &input)
                    } else {
                        preview_pin(&self.canonical, &input)
                    }
                });
                match got {
                    Ok(p) => {
                        let shown = show(&p);
                        self.made.insert(i, p);
                        shown
                    }
                    Err(e) => self.error(&e),
                }
            }
            "load" => {
                let card = self.card(&a["card"])?;
                let paths = self.paths(&a["paths"])?;
                let hashes = self.hashes(&a["hashes"])?;
                match load_pin(&self.canonical, &card, &paths, &hashes) {
                    Ok(Some(p)) => show(&p),
                    Ok(None) => Value::Null,
                    Err(e) => self.error(&e),
                }
            }
            "start" => {
                let pins = a["pins"]
                    .as_array()
                    .expect("pins")
                    .iter()
                    .map(|x| self.pin_arg(x))
                    .collect::<Result<Vec<_>, _>>()?;
                let got = self.locked(held, |lock| {
                    build_start_tree(&self.canonical, s(&a["base"]), &pins, lock)
                });
                match got {
                    Ok(t) => json!(t),
                    Err(e) => self.error(&e),
                }
            }
            "verify" => {
                let hashes = self.hashes(&a["hashes"])?;
                let paths = (!a["paths"].is_null()).then(|| strs(&a["paths"]));
                match verify_hashes(&self.canonical, s(&a["tree"]), &hashes, paths.as_deref()) {
                    Ok(problems) => json!(problems.iter().map(problem_ko).collect::<Vec<_>>()),
                    Err(e) => self.git_error(&e),
                }
            }
            other => panic!("unknown op {other}"),
        })
    }
}

fn copy_tree(from: &Path, to: &Path) {
    let st = Command::new("cp")
        .arg("-R")
        .arg(from)
        .arg(to)
        .status()
        .expect("cp");
    assert!(st.success(), "cp -R failed");
}

#[test]
fn pins_match_the_reference() {
    let reference = &*REFERENCE;
    let dir = reference.root.path().join("rs");
    std::fs::create_dir(&dir).expect("side dir");
    std::fs::write(dir.join("gitconfig"), "").expect("gitconfig");
    copy_tree(
        &reference.root.path().join("template.git"),
        &dir.join("canon.git"),
    );
    let git = Git::new(&dir.join("gitconfig"), GitOptions::default()).expect("git on PATH");
    let canonical = Canonical::new(git, &dir.join("canon.git"));
    let mut side = Side {
        dir,
        canonical,
        made: HashMap::new(),
    };
    let mut mismatches = Vec::new();
    let mut seen: HashMap<String, (usize, usize)> = HashMap::new();
    for (i, o) in reference.ops.iter().enumerate() {
        let op = s(&o["op"]);
        let want = &o["want"];
        let got = side
            .run(i, op, &o["args"])
            .unwrap_or_else(|Upstream| json!({"skip": true}));
        let counts = seen.entry(op.to_owned()).or_default();
        if want.get("err").is_some() {
            counts.1 += 1;
        } else {
            counts.0 += 1;
        }
        if &got != want {
            mismatches.push(format!("op {i} {op}: want {want}\n            got  {got}"));
        }
    }
    assert!(
        mismatches.is_empty(),
        "{} of {} operations differ:\n{}",
        mismatches.len(),
        reference.ops.len(),
        mismatches.join("\n")
    );
    for op in ["pin", "preview", "load", "start", "verify"] {
        let (ok, err) = seen.get(op).copied().unwrap_or_default();
        assert!(ok > 0 && err > 0, "{op}: {ok} worked, {err} failed");
    }
}

#[test]
fn pin_and_verify_refuse_non_utf8_acceptance_paths() {
    let tmp = tempfile::tempdir().expect("temp dir");
    let cfg = tmp.path().join("gitconfig");
    std::fs::write(&cfg, "").expect("gitconfig");
    let bare = tmp.path().join("canon.git");
    let git = Git::new(&cfg, GitOptions::default()).expect("git on PATH");
    git.run(
        &[
            "init",
            "-q",
            "--bare",
            "--template=",
            bare.to_str().expect("utf8 path"),
        ],
        &Run::default(),
    )
    .expect("init bare");
    let canonical = Canonical::new(git, &bare);

    let hash_blob = |bytes: &[u8]| -> String {
        let res = canonical
            .run(
                &["hash-object", "-w", "--stdin"],
                Run {
                    input: Some(bytes),
                    ..Run::default()
                },
            )
            .expect("hash-object");
        String::from_utf8(res.stdout)
            .expect("utf8 oid")
            .trim()
            .to_owned()
    };
    let blob_a = hash_blob(b"fn a() {}\n");
    let blob_b = hash_blob(b"fn b() {}\n");
    let blob_a_edited = hash_blob(b"fn a() { panic!() }\n");
    let entry = |oid: &str| TreeEntry {
        mode: FILE_MODE.to_owned(),
        kind: "blob".to_owned(),
        oid: oid.to_owned(),
    };

    let base_tree = canonical
        .write_tree(&BTreeMap::from([(
            OsString::from("src/lib.rs"),
            entry(&blob_a),
        )]))
        .expect("base tree");
    let base_commit = canonical
        .commit_for_tree(&base_tree, None)
        .expect("base commit");
    let globs = vec!["tests/*.rs".to_owned()];

    // Case 1: two distinct non-UTF-8 paths (0xFE vs 0xFF) that would collide under glob_text.
    let path_fe = OsString::from_vec(b"tests/\xfe.rs".to_vec());
    let path_ff = OsString::from_vec(b"tests/\xff.rs".to_vec());
    let bad_tree = canonical
        .write_tree(&BTreeMap::from([
            (OsString::from("src/lib.rs"), entry(&blob_a)),
            (path_fe.clone(), entry(&blob_a)),
            (path_ff.clone(), entry(&blob_b)),
        ]))
        .expect("bad tree");
    let bad_input = PinInput {
        card_id: "C00001",
        base_commit: &base_commit,
        test_result_tree: &bad_tree,
        acceptance_paths: &globs,
        lock: Some(DEFAULT_LOCK_TIMEOUT),
    };
    assert!(matches!(
        preview_pin(&canonical, &bad_input),
        Err(PinError::Canonical(CanonicalError::Invalid(
            Invalid::NonUtf8Path(_)
        )))
    ));
    assert!(matches!(
        pin(&canonical, &bad_input),
        Err(PinError::Canonical(CanonicalError::Invalid(
            Invalid::NonUtf8Path(_)
        )))
    ));
    // Ref must not be written when pin creation fails.
    assert_eq!(
        canonical
            .ref_value("refs/orch/acceptance/C00001")
            .expect("ref_value"),
        None
    );

    // Case 2: valid UTF-8 U+FFFD name pinned cleanly, then swapped for a single 0xFF byte name
    // with the exact same blob content — verify_hashes must refuse instead of reporting intact.
    let fffd_name = "tests/\u{fffd}.rs".to_owned();
    let fffd_tree = canonical
        .write_tree(&BTreeMap::from([
            (OsString::from("src/lib.rs"), entry(&blob_a)),
            (OsString::from(&fffd_name), entry(&blob_a)),
        ]))
        .expect("fffd tree");
    let fffd_pin = pin(
        &canonical,
        &PinInput {
            card_id: "C00002",
            base_commit: &base_commit,
            test_result_tree: &fffd_tree,
            acceptance_paths: &globs,
            lock: Some(DEFAULT_LOCK_TIMEOUT),
        },
    )
    .expect("valid UTF-8 U+FFFD name pins");
    assert_eq!(fffd_pin.file_hashes.len(), 1);
    assert!(fffd_pin.file_hashes.contains_key(&fffd_name));
    assert_eq!(
        verify_hashes(&canonical, &fffd_tree, &fffd_pin.file_hashes, Some(&globs))
            .expect("unchanged valid UTF-8"),
        vec![]
    );

    let swapped_ff_tree = canonical
        .write_tree(&BTreeMap::from([
            (OsString::from("src/lib.rs"), entry(&blob_a)),
            (path_ff.clone(), entry(&blob_a)),
        ]))
        .expect("swapped 0xFF tree");
    assert!(matches!(
        verify_hashes(
            &canonical,
            &swapped_ff_tree,
            &fffd_pin.file_hashes,
            Some(&globs)
        ),
        Err(CanonicalError::Invalid(Invalid::NonUtf8Path(_)))
    ));
    assert!(matches!(
        verify_hashes(&canonical, &swapped_ff_tree, &fffd_pin.file_hashes, None),
        Err(CanonicalError::Invalid(Invalid::NonUtf8Path(_)))
    ));
    assert!(matches!(
        verify_hashes(&canonical, &bad_tree, &fffd_pin.file_hashes, Some(&globs)),
        Err(CanonicalError::Invalid(Invalid::NonUtf8Path(_)))
    ));

    // Control: normal UTF-8 names (including non-ASCII) work even when an unrelated non-UTF-8
    // path exists outside acceptance_paths, and content changes are still caught.
    let unrelated_non_utf8 = OsString::from_vec(b"data/\xff.bin".to_vec());
    let ok_tree = canonical
        .write_tree(&BTreeMap::from([
            (OsString::from("src/lib.rs"), entry(&blob_a)),
            (unrelated_non_utf8.clone(), entry(&blob_b)),
            (OsString::from("tests/ok.rs"), entry(&blob_a)),
            (OsString::from("tests/caf\u{e9}.rs"), entry(&blob_b)),
        ]))
        .expect("ok tree");
    let ok_pin = pin(
        &canonical,
        &PinInput {
            card_id: "C00003",
            base_commit: &base_commit,
            test_result_tree: &ok_tree,
            acceptance_paths: &globs,
            lock: Some(DEFAULT_LOCK_TIMEOUT),
        },
    )
    .expect("normal UTF-8 names pin");
    assert_eq!(ok_pin.file_hashes.len(), 2);
    assert_eq!(
        verify_hashes(&canonical, &ok_tree, &ok_pin.file_hashes, Some(&globs))
            .expect("normal unchanged"),
        vec![]
    );
    let edited_tree = canonical
        .write_tree(&BTreeMap::from([
            (OsString::from("src/lib.rs"), entry(&blob_a)),
            (unrelated_non_utf8, entry(&blob_b)),
            (OsString::from("tests/ok.rs"), entry(&blob_a_edited)),
            (OsString::from("tests/caf\u{e9}.rs"), entry(&blob_b)),
        ]))
        .expect("edited tree");
    assert_eq!(
        verify_hashes(&canonical, &edited_tree, &ok_pin.file_hashes, Some(&globs))
            .expect("normal edited"),
        vec![HashProblem::Differs("tests/ok.rs".to_owned())]
    );
}
