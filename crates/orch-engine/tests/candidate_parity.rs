//! Parity with the frozen Python reference for building merge candidates (`orch.mergeq`:
//! `build_candidate`, `build_e2e_candidate`, `with_verdict`, `verdict_patch_id`,
//! `predict_conflicts`), run on a real repository.
//!
//! `tests/parity/candidate_driver.py` builds a bare repository with plumbing, copies it to
//! its own side, runs a list of operations and prints each with the reference's answer.
//! This test copies the same repository to a side of its own, runs the same list in order
//! and compares every field of every candidate, commit ids included.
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

use orch_engine::acceptance::{PinInput, pin as make_pin};
use orch_engine::gitops::{
    Canonical, CanonicalError, DEFAULT_LOCK_TIMEOUT, FILE_MODE, Git, GitOptions, Run, TreeEntry,
};
use orch_engine::mergeq::{
    BuildInput, Candidate, CandidateError, E2eInput, Refused, Stamp, build_candidate,
    build_e2e_candidate, predict_conflicts, verdict_patch_id, with_verdict,
};
use orch_engine::model::{Acceptance, Card, CardSpec, CardState, parse_kind};
use serde_json::{Map, Value, json};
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
        .arg(manifest.join("tests/parity/candidate_driver.py"))
        .arg(manifest.join("../../src"))
        .arg(root.path())
        .output()
        .expect("python3 must be on PATH for the parity tests");
    assert!(
        out.status.success(),
        "candidate_driver.py failed: {}",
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

fn opt_s(v: &Value) -> Option<&str> {
    v.as_str()
}

fn strs(v: &Value) -> Vec<String> {
    v.as_array()
        .expect("array")
        .iter()
        .map(|x| s(x).to_owned())
        .collect()
}

fn opt_strs(v: &Value) -> Option<Vec<String>> {
    (!v.is_null()).then(|| strs(v))
}

fn make_card(c: &Value) -> Card {
    let mut spec = CardSpec::new(
        "s",
        parse_kind(s(&c["kind"])).expect("kind"),
        s(&c["title"]),
        "do it",
    );
    spec.acceptance = opt_strs(&c["acc"]).map(|paths| Acceptance {
        card: "C00002".to_owned(),
        paths,
        test_ids: Vec::new(),
    });
    spec.context_files = strs(&c["context"]);
    spec.end_to_end = c["e2e"].as_bool().expect("e2e");
    let mut card = Card::new(s(&c["id"]), "G1", "R1", "L1", spec, CardState::Queued);
    card.acceptance_ref = opt_s(&c["ref"]).map(str::to_owned);
    card.acceptance_hashes = c["hashes"]
        .as_array()
        .expect("hashes")
        .iter()
        .map(|p| (s(&p[0]).to_owned(), s(&p[1]).to_owned()))
        .collect();
    card
}

fn show(c: &Candidate) -> Value {
    json!({
        "card_id": c.card_id,
        "end_to_end": c.end_to_end,
        "main_ref": c.main_ref,
        "main_old": c.main_old,
        "base_commit": c.base_commit,
        "tree": c.tree,
        "commit": c.commit,
        "conflicts": c.conflicts,
        "patch_id": c.patch_id,
        "diff_sha256": c.diff_sha256,
        "content_id": c.content_id,
        "touched_context": c.touched_context,
        "context_hits": c.context_hits,
        "touched_sensitive": c.touched_sensitive,
        "sensitive_hits": c.sensitive_hits,
        "card_sensitive": c.card_sensitive,
        "subject": c.subject,
        "verdict_id": c.verdict_id,
        "attempt_id": c.attempt_id,
        "judged_head": c.judged_head,
        "in_main": c.in_main,
        "ok": c.ok(),
        "empty": c.empty(),
    })
}

struct Side {
    dir: PathBuf,
    canonical: Canonical,
    built: HashMap<usize, Candidate>,
}

/// The operation names a candidate that was not built; it is not run.
struct Upstream;

impl Side {
    fn mask(&self, text: &str) -> String {
        text.replace(&self.dir.display().to_string(), "<S>")
    }

    fn error(&self, e: &CandidateError) -> Value {
        match e {
            CandidateError::Refused(Refused::TitleNotAscii) => json!({"err": "TitleNotAscii"}),
            CandidateError::Canonical(CanonicalError::Git(g)) => {
                let kind = if g.timed_out() {
                    "GitTimeout"
                } else {
                    "GitError"
                };
                json!({"err": kind, "msg": self.mask(&g.to_string())})
            }
            CandidateError::Lock(l) => json!({"err": "RepoLockTimeout", "msg": l.to_string()}),
            other => json!({"err": "ValueError", "msg": self.mask(&other.to_string())}),
        }
    }

    fn cand(&self, v: &Value) -> Result<&Candidate, Upstream> {
        let k = usize::try_from(v["cand"].as_u64().expect("index")).expect("index");
        self.built.get(&k).ok_or(Upstream)
    }

    fn run(
        &mut self,
        i: usize,
        op: &str,
        a: &Value,
    ) -> Result<Result<Value, CandidateError>, Upstream> {
        let stamp = |a: &'_ Value| Stamp {
            verdict_id: None,
            attempt_id: None,
            now: a["now"].as_f64(),
        };
        Ok(match op {
            "build" => {
                let judged = match &a["judged"] {
                    Value::Object(m) => {
                        let c = self.cand(&json!({"cand": m["commit_of"]}))?;
                        c.commit.clone()
                    }
                    v => opt_s(v).map(str::to_owned),
                };
                let card = make_card(&a["card"]);
                let globs = opt_strs(&a["globs"]).unwrap_or_default();
                let own = opt_strs(&a["own"]);
                let input = BuildInput {
                    card: &card,
                    base_commit: s(&a["base"]),
                    start_tree: s(&a["start"]),
                    result_tree: s(&a["result"]),
                    acceptance_globs: &globs,
                    own_globs: own.as_deref(),
                    judged_head: judged.as_deref(),
                    main_ref: s(&a["main_ref"]),
                    stamp: Stamp {
                        verdict_id: opt_s(&a["verdict"]),
                        attempt_id: opt_s(&a["attempt"]),
                        ..stamp(a)
                    },
                    lock_timeout: DEFAULT_LOCK_TIMEOUT,
                };
                build_candidate(&self.canonical, &input).map(|c| {
                    let shown = show(&c);
                    self.built.insert(i, c);
                    shown
                })
            }
            "e2e" => {
                let card = make_card(&a["card"]);
                let globs = opt_strs(&a["globs"]);
                let input = E2eInput {
                    card: &card,
                    base_commit: s(&a["base"]),
                    acceptance_commit: opt_s(&a["pin"]),
                    acceptance_globs: globs.as_deref(),
                    main_ref: s(&a["main_ref"]),
                    stamp: Stamp {
                        verdict_id: opt_s(&a["verdict"]),
                        attempt_id: opt_s(&a["attempt"]),
                        ..stamp(a)
                    },
                    lock_timeout: DEFAULT_LOCK_TIMEOUT,
                };
                build_e2e_candidate(&self.canonical, &input).map(|c| show(&c))
            }
            "with_verdict" => {
                let c = self.cand(&a["cand"])?.clone();
                with_verdict(
                    &self.canonical,
                    &c,
                    s(&a["verdict"]),
                    a["now"].as_f64(),
                    DEFAULT_LOCK_TIMEOUT,
                )
                .map(|c| show(&c))
            }
            "verdict_pid" => {
                let globs = strs(&a["globs"]);
                let pid = |lock| {
                    verdict_patch_id(
                        &self.canonical,
                        s(&a["start"]),
                        s(&a["result"]),
                        &globs,
                        lock,
                    )
                };
                let got = if a["lock"].as_bool().expect("lock") {
                    pid(Some(DEFAULT_LOCK_TIMEOUT))
                } else {
                    let _guard = self.canonical.lock(Duration::from_secs(5)).expect("lock");
                    pid(None)
                };
                got.map(|(p, d)| json!([p, d]))
            }
            "predict" => {
                let changes: Vec<(String, String, String)> = a["changes"]
                    .as_array()
                    .expect("changes")
                    .iter()
                    .map(|c| {
                        (
                            s(&c[0]).to_owned(),
                            s(&c[1]).to_owned(),
                            s(&c[2]).to_owned(),
                        )
                    })
                    .collect();
                predict_conflicts(&self.canonical, &changes).map(|counts| {
                    Value::Object(
                        counts
                            .into_iter()
                            .map(|(k, n)| (k, Value::from(n)))
                            .collect::<Map<_, _>>(),
                    )
                })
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

fn is_oid(v: &Value) -> bool {
    v.as_str()
        .is_some_and(|t| t.len() == 40 && t.bytes().all(|b| b.is_ascii_hexdigit()))
}

#[test]
fn candidates_match_the_reference() {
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
        built: HashMap::new(),
    };
    let mut mismatches = Vec::new();
    let mut seen: HashMap<String, (usize, usize)> = HashMap::new();
    for (i, o) in reference.ops.iter().enumerate() {
        let op = s(&o["op"]);
        let a = &o["args"];
        let mut want = o["want"].clone();
        if o.get("ascii_only").is_some() {
            want = json!({"err": "TitleNotAscii"});
        }
        let mut got = match side.run(i, op, a) {
            Err(Upstream) => json!({"skip": true}),
            Ok(Ok(v)) => v,
            Ok(Err(e)) => side.error(&e),
        };
        if o.get("fuzzy").is_some() {
            assert!(is_oid(&got["commit"]), "op {i}: commit {:?}", got["commit"]);
            for v in [&mut got, &mut want] {
                v["commit"] = Value::Null;
            }
        }
        let tally = seen.entry(op.to_owned()).or_default();
        if got.get("err").is_some() {
            tally.1 += 1;
        } else {
            tally.0 += 1;
        }
        if got != want {
            let ctx: String = a.to_string().chars().take(300).collect();
            mismatches.push(format!("op {i} {op} {ctx}\n  want {want}\n  got  {got}"));
        }
    }
    assert!(
        mismatches.is_empty(),
        "{} of {} operations differ:\n{}",
        mismatches.len(),
        reference.ops.len(),
        mismatches.join("\n")
    );
    for (op, (worked, failed)) in &seen {
        assert!(*worked > 0, "{op} never worked");
        assert!(*failed > 0, "{op} never failed");
    }
}

/// A title that is not ASCII is refused before git runs (see `mergeq::candidate`).
#[test]
fn a_title_that_is_not_ascii_is_refused() {
    let card = make_card(&json!({
        "id": "C00001", "kind": "chore", "title": "caf\u{e9}", "e2e": false, "acc": null,
        "context": [], "ref": null, "hashes": [],
    }));
    let dir = tempfile::tempdir().expect("temp dir");
    std::fs::write(dir.path().join("gitconfig"), "").expect("gitconfig");
    let git = Git::new(&dir.path().join("gitconfig"), GitOptions::default()).expect("git");
    // No repository there: the refusal must come first.
    let canonical = Canonical::new(git, &dir.path().join("missing.git"));
    let input = BuildInput {
        card: &card,
        base_commit: "HEAD",
        start_tree: "HEAD",
        result_tree: "HEAD",
        acceptance_globs: &[],
        own_globs: None,
        judged_head: None,
        main_ref: "refs/heads/main",
        stamp: Stamp::default(),
        lock_timeout: DEFAULT_LOCK_TIMEOUT,
    };
    assert!(matches!(
        build_candidate(&canonical, &input),
        Err(CandidateError::Refused(Refused::TitleNotAscii))
    ));
}

#[test]
fn build_e2e_candidate_refuses_non_utf8_path_renaming_a_pinned_fffd_file() {
    let dir = tempfile::tempdir().expect("temp dir");
    let cfg = dir.path().join("gitconfig");
    std::fs::write(&cfg, "").expect("gitconfig");
    let bare = dir.path().join("canon.git");
    let git = Git::new(&cfg, GitOptions::default()).expect("git");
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
    let blob_src = hash_blob(b"fn lib() {}\n");
    let blob_test = hash_blob(b"#[test] fn e2e() {}\n");
    let entry = |oid: &str| TreeEntry {
        mode: FILE_MODE.to_owned(),
        kind: "blob".to_owned(),
        oid: oid.to_owned(),
    };

    let base_tree = canonical
        .write_tree(&BTreeMap::from([(
            OsString::from("src/lib.rs"),
            entry(&blob_src),
        )]))
        .expect("base tree");
    let base_commit = canonical
        .commit_for_tree(&base_tree, None)
        .expect("base commit");
    canonical
        .update_ref_cas("refs/heads/main", &base_commit, None)
        .expect("seed main");

    let globs = vec!["tests/*.rs".to_owned()];
    let fffd_name = "tests/\u{fffd}.rs".to_owned();
    let fffd_tree = canonical
        .write_tree(&BTreeMap::from([
            (OsString::from("src/lib.rs"), entry(&blob_src)),
            (OsString::from(&fffd_name), entry(&blob_test)),
        ]))
        .expect("fffd tree");
    let pinned = make_pin(
        &canonical,
        &PinInput {
            card_id: "C00001",
            base_commit: &base_commit,
            test_result_tree: &fffd_tree,
            acceptance_paths: &globs,
            lock: Some(DEFAULT_LOCK_TIMEOUT),
        },
    )
    .expect("valid UTF-8 U+FFFD name pins");

    let card = make_card(&json!({
        "id": "C00001",
        "kind": "test",
        "title": "e2e acceptance test",
        "e2e": true,
        "acc": ["tests/*.rs"],
        "context": [],
        "ref": pinned.git_ref,
        "hashes": pinned.hashes_record(),
    }));

    // Normal pinned commit with valid UTF-8 U+FFFD path succeeds cleanly.
    let ok = build_e2e_candidate(
        &canonical,
        &E2eInput {
            card: &card,
            base_commit: &base_commit,
            acceptance_commit: Some(&pinned.commit),
            acceptance_globs: None,
            main_ref: "refs/heads/main",
            stamp: Stamp::default(),
            lock_timeout: DEFAULT_LOCK_TIMEOUT,
        },
    )
    .expect("valid pinned UTF-8 commit builds candidate");
    assert!(ok.tree.is_some());
    assert!(ok.commit.is_some());
    assert!(ok.conflicts.is_empty());

    // Same blob content under raw byte 0xFF instead of UTF-8 U+FFFD must be refused.
    let swapped_tree = canonical
        .write_tree(&BTreeMap::from([
            (OsString::from("src/lib.rs"), entry(&blob_src)),
            (
                OsString::from_vec(b"tests/\xff.rs".to_vec()),
                entry(&blob_test),
            ),
        ]))
        .expect("swapped 0xFF tree");
    let swapped_commit = canonical
        .commit_for_tree(&swapped_tree, Some(&base_commit))
        .expect("swapped commit");
    assert!(matches!(
        build_e2e_candidate(
            &canonical,
            &E2eInput {
                card: &card,
                base_commit: &base_commit,
                acceptance_commit: Some(&swapped_commit),
                acceptance_globs: None,
                main_ref: "refs/heads/main",
                stamp: Stamp::default(),
                lock_timeout: DEFAULT_LOCK_TIMEOUT,
            },
        ),
        Err(CandidateError::Refused(Refused::HashMismatch(id))) if id == "C00001"
    ));
}
