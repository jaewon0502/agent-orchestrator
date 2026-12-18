//! Parity with the frozen Python reference for the canonical repository of `orch.gitops`:
//! `ensure_canonical` and the `Canonical` methods, run on real repositories.
//!
//! `tests/parity/canonical_driver.py` builds a source repository with plumbing (fixed
//! dates and names, so every object id is the same each run), runs a list of operations on
//! its own side directory and prints each with the reference's answer. This test runs the
//! same list, in order, on a side directory of its own next to it, and compares. An
//! operation the driver marks with a `GA-n` id departs on purpose: [`PLANNED`] holds the
//! Rust answer. A few checks of `Git::stream` that need no reference follow.
//!
//! Needs python3 3.12 or newer and git on PATH; the test fails rather than skips without
//! them.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::io::{BufRead, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use orch_engine::gitops::{
    Canonical, CanonicalError, CommitIdentity, Git, GitError, GitOptions, Run, Stream, TreeEntry,
};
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
        .arg(manifest.join("tests/parity/canonical_driver.py"))
        .arg(manifest.join("../../src"))
        .arg(root.path())
        .output()
        .expect("python3 must be on PATH for the parity tests");
    assert!(
        out.status.success(),
        "canonical_driver.py failed: {}",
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

fn unhex(t: &str) -> Vec<u8> {
    (0..t.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&t[i..i + 2], 16).expect("hex"))
        .collect()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn ph(p: &std::ffi::OsStr) -> String {
    hex(p.as_bytes())
}

fn refs(v: &[String]) -> Vec<&str> {
    v.iter().map(String::as_str).collect()
}

fn strs(v: &Value) -> Vec<String> {
    v.as_array()
        .expect("array")
        .iter()
        .map(|x| s(x).to_owned())
        .collect()
}

/// One side: its directory, its git and the repositories it opened.
struct Side {
    dir: PathBuf,
    source: PathBuf,
    git: Git,
    repos: HashMap<String, Canonical>,
}

/// The operation names the answer of one that failed; it is not run.
struct Upstream;

impl Side {
    fn mask(&self, text: &str) -> String {
        text.replace(&self.dir.display().to_string(), "<S>")
    }

    /// `@SRC`, `@S` and `{"$": k}` replaced, as the driver does.
    fn resolve(&self, v: &Value, results: &[Value]) -> Result<Value, Upstream> {
        Ok(match v {
            Value::String(t) => {
                if let Some(rest) = t.strip_prefix("@SRC") {
                    Value::from(format!("{}{rest}", self.source.display()))
                } else if let Some(rest) = t.strip_prefix("@S") {
                    Value::from(format!("{}{rest}", self.dir.display()))
                } else {
                    v.clone()
                }
            }
            Value::Array(a) => Value::Array(
                a.iter()
                    .map(|x| self.resolve(x, results))
                    .collect::<Result<_, _>>()?,
            ),
            Value::Object(m) if m.len() == 1 && m.contains_key("$") => {
                let got =
                    &results[usize::try_from(m["$"].as_u64().expect("index")).expect("index")];
                if got.get("err").is_some() {
                    return Err(Upstream);
                }
                match got.as_str().and_then(|t| t.strip_prefix("<S>")) {
                    Some(rest) => Value::from(format!("{}{rest}", self.dir.display())),
                    None => got.clone(),
                }
            }
            Value::Object(m) => Value::Object(
                m.iter()
                    .map(|(k, x)| Ok((k.clone(), self.resolve(x, results)?)))
                    .collect::<Result<_, _>>()?,
            ),
            other => other.clone(),
        })
    }

    fn show_str(&self, v: &Value) -> Value {
        match v {
            Value::String(t) => Value::from(self.mask(t)),
            Value::Array(a) => Value::Array(a.iter().map(|x| self.show_str(x)).collect()),
            Value::Object(m) => Value::Object(
                m.iter()
                    .map(|(k, x)| (self.mask(k), self.show_str(x)))
                    .collect(),
            ),
            other => other.clone(),
        }
    }

    fn error(&self, e: &CanonicalError) -> Value {
        match e {
            CanonicalError::Git(g) => self.git_error(g),
            CanonicalError::Io(io) => os_error(io),
            other => json!({"err": "ValueError", "msg": self.mask(&other.to_string())}),
        }
    }

    fn git_error(&self, g: &GitError) -> Value {
        let kind = if g.timed_out() {
            "GitTimeout"
        } else {
            "GitError"
        };
        json!({"err": kind, "msg": self.mask(&g.to_string())})
    }

    fn repo(&self, a: &Value) -> &Canonical {
        let slot = a.get("repo").and_then(Value::as_str).unwrap_or("c");
        &self.repos[slot]
    }

    fn call(&mut self, op: &str, a: &Value) -> Result<Value, CanonicalError> {
        let path = |k: &str| PathBuf::from(s(&a[k]));
        let opt = |k: &str| a[k].as_str();
        let list = |k: &str| strs(&a[k]);
        let map = |m: BTreeMap<String, String>| {
            Value::Object(m.into_iter().map(|(k, v)| (k, Value::from(v))).collect())
        };
        let path_map = |m: Map<String, Value>| Value::Object(m);
        Ok(match op {
            "mkdir" => {
                std::fs::create_dir_all(path("path"))?;
                Value::Null
            }
            "write_file" => {
                std::fs::write(path("path"), unhex(s(&a["data"])))?;
                Value::Null
            }
            "symlink" => {
                std::os::unix::fs::symlink(s(&a["target"]), path("path"))?;
                Value::Null
            }
            "unlink" => {
                std::fs::remove_file(path("path"))?;
                Value::Null
            }
            "chmod" => {
                use std::os::unix::fs::PermissionsExt;
                let mode = u32::try_from(a["mode"].as_u64().expect("mode")).expect("mode");
                std::fs::set_permissions(path("path"), std::fs::Permissions::from_mode(mode))?;
                Value::Null
            }
            "truncate" => {
                std::fs::File::create(path("path"))?.set_len(a["size"].as_u64().expect("size"))?;
                Value::Null
            }
            "listdir" => {
                let mut names: Vec<String> = std::fs::read_dir(path("path"))?
                    .map(|e| e.map(|e| e.file_name().to_string_lossy().into_owned()))
                    .collect::<Result<_, _>>()?;
                names.sort();
                Value::from(names)
            }
            "ensure" => {
                let branch = opt("branch").unwrap_or("main");
                let repo = self
                    .git
                    .ensure_canonical(&path("source"), &path("canon"), branch)?;
                let out = map(repo.list_refs("refs/")?);
                self.repos.insert(s(&a["slot"]).to_owned(), repo);
                out
            }
            "set_version" => {
                let v = a["v"].as_array().expect("version");
                let n = |i: usize| v[i].as_u64().expect("number");
                self.git.version = (n(0), n(1), n(2));
                for r in self.repos.values_mut() {
                    r.git.version = self.git.version;
                }
                Value::Null
            }
            "run" => {
                let res = self.repo(a).run(&list("args"), Run::default())?;
                json!({"hex": hex(&res.stdout)})
            }
            _ => {
                let r = self.repo(a);
                match op {
                    "object_format" => Value::from(r.object_format()?.name()),
                    "zero_oid" => Value::from(r.zero_oid()?),
                    "blob_id" => Value::from(r.blob_id(&unhex(s(&a["data"])))?),
                    "rev_parse" => Value::from(r.rev_parse(s(&a["rev"]))?),
                    "ref_value" => Value::from(r.ref_value(s(&a["ref"]))?),
                    "tree_of" => Value::from(r.tree_of(s(&a["rev"]))?),
                    "has_object" => Value::from(r.has_object(s(&a["oid"]))?),
                    "commit_tree" => {
                        let who = a["identity"]
                            .as_array()
                            .map(|w| CommitIdentity::new(s(&w[0]), s(&w[1])).expect("identity"));
                        let parents = list("parents");
                        Value::from(r.commit_tree(
                            s(&a["tree"]),
                            &refs(&parents),
                            s(&a["message"]),
                            opt("date"),
                            who.as_ref(),
                        )?)
                    }
                    "commit_for_tree" => {
                        Value::from(r.commit_for_tree(s(&a["tree"]), opt("parent"))?)
                    }
                    "set_ref" => {
                        r.set_ref(s(&a["ref"]), s(&a["new"]))?;
                        Value::Null
                    }
                    "update_ref_cas" => {
                        Value::from(r.update_ref_cas(s(&a["ref"]), s(&a["new"]), opt("old"))?)
                    }
                    "delete_ref" => Value::from(r.delete_ref(s(&a["ref"]), opt("old"))?),
                    "drop_wip_refs" => Value::from(r.drop_wip_refs(&refs(&list("ids")))?),
                    "reclaim" => {
                        r.reclaim(&refs(&list("keep")), s(&a["expire"]))?;
                        Value::Null
                    }
                    "list_refs" => map(r.list_refs(s(&a["prefix"]))?),
                    "ls_tree" => path_map(
                        r.ls_tree(s(&a["tree"]))?
                            .into_iter()
                            .map(|(p, e)| (ph(&p), json!([e.mode, e.kind, e.oid])))
                            .collect(),
                    ),
                    "write_tree" => {
                        let entries: BTreeMap<OsString, TreeEntry> = a["entries"]
                            .as_array()
                            .expect("entries")
                            .iter()
                            .map(|e| {
                                let e = strs(e);
                                (
                                    OsString::from_vec(unhex(&e[0])),
                                    TreeEntry {
                                        mode: e[1].clone(),
                                        kind: e[2].clone(),
                                        oid: e[3].clone(),
                                    },
                                )
                            })
                            .collect();
                        Value::from(r.write_tree(&entries)?)
                    }
                    "overlay" => {
                        Value::from(r.overlay(s(&a["base"]), s(&a["src"]), &list("globs"))?)
                    }
                    "changes" => Value::from(
                        r.changes(s(&a["a"]), s(&a["b"]), &list("exclude"))?
                            .into_iter()
                            .map(|c| {
                                json!({
                                    "path": ph(&c.path),
                                    "status": c.status,
                                    "old_mode": c.old_mode,
                                    "new_mode": c.new_mode,
                                    "old_blob": c.old_blob,
                                    "new_blob": c.new_blob,
                                    "is_symlink": c.is_symlink,
                                })
                            })
                            .collect::<Vec<_>>(),
                    ),
                    "numstat" => Value::from(
                        r.numstat(s(&a["a"]), s(&a["b"]), &list("exclude"))?
                            .into_iter()
                            .map(|n| json!([ph(&n.path), n.added, n.deleted]))
                            .collect::<Vec<_>>(),
                    ),
                    "diff_text" => {
                        json!({"hex": hex(&r.diff_text(s(&a["a"]), s(&a["b"]), &list("exclude"))?)})
                    }
                    "patch_id" => Value::from(r.patch_id(&unhex(s(&a["diff"]["hex"])))?),
                    "blob_text" => {
                        let limit = a["limit"].as_u64().expect("limit");
                        let b = r.blob_text(s(&a["blob"]), limit)?;
                        json!({"text": b.text, "truncated": b.truncated, "binary": b.binary, "size": b.size})
                    }
                    "file_hashes" => path_map(
                        r.file_hashes(s(&a["tree"]), &list("globs"))?
                            .into_iter()
                            .map(|(p, h)| (ph(&p), Value::from(h)))
                            .collect(),
                    ),
                    "merge_trees" => {
                        let m = r.merge_trees(s(&a["base"]), s(&a["ours"]), s(&a["theirs"]))?;
                        json!({"tree": m.tree, "conflicts": m.conflicts.iter().map(|c| ph(c)).collect::<Vec<_>>()})
                    }
                    "create_bundle" => {
                        let revs = list("revs");
                        let basis = list("basis");
                        let p = r.create_bundle(&refs(&revs), &path("path"), &refs(&basis))?;
                        Value::from(p.display().to_string())
                    }
                    "verify_bundle" => map(r.verify_bundle(&path("path"))?),
                    "fetch_bundle" => {
                        let pairs: Vec<Vec<String>> =
                            a["map"].as_array().expect("map").iter().map(strs).collect();
                        let pairs: Vec<(&str, &str)> = pairs
                            .iter()
                            .map(|p| (p[0].as_str(), p[1].as_str()))
                            .collect();
                        map(r.fetch_bundle(&path("path"), &pairs)?)
                    }
                    "sync_source" => map(r.sync_source(&path("source"))?),
                    "integrity_baseline" => r.integrity_baseline()?,
                    "check_integrity" => Value::from(r.check_integrity(&a["baseline"])?),
                    other => panic!("unknown operation {other}"),
                }
            }
        })
    }
}

/// An OS error as the reference's `OSError` reads; only the error number is compared.
fn os_error(e: &std::io::Error) -> Value {
    json!({"err": "OSError", "errno": e.raw_os_error()})
}

fn errno_of(msg: &str) -> Option<i32> {
    msg.strip_prefix("[Errno ")?.split(']').next()?.parse().ok()
}

fn is_oid(v: &Value) -> bool {
    v.as_str()
        .is_some_and(|t| t.len() == 40 && t.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// The Rust answer of an operation that departs from the reference on purpose.
enum Planned {
    /// The reference's problems, then these.
    More(&'static [&'static str]),
    /// An OS error with this number (`None`: an error of the port's own, without one).
    OsError(Option<i32>),
}

/// Planned departures of the canonical integrity check (§7.1). The driver marks each
/// departing operation with its id; the Rust answer is asserted here, one line of reason.
const PLANNED: &[(&str, &str, Planned)] = &[
    (
        "GA-1",
        "a link in place of packed-refs would make git read refs from outside the repository",
        Planned::More(&["packed-refs: unexpected symlink"]),
    ),
    (
        "GA-2",
        "a link in objects/info (a commit graph git trusts) would be read from outside",
        Planned::More(&["objects/info: unexpected symlink commit-graph"]),
    ),
    (
        "GA-3",
        "a hooks directory that cannot be listed fails closed; os.walk passes over it",
        Planned::OsError(Some(libc::EACCES)),
    ),
    (
        "GA-4",
        "a file over the 16 MiB fingerprint cap fails closed instead of being read whole",
        Planned::OsError(None),
    ),
];

fn planned(id: &str, want: &Value) -> Value {
    let Some((_, _, rust)) = PLANNED.iter().find(|(g, _, _)| *g == id) else {
        panic!("unknown planned departure {id}");
    };
    match rust {
        Planned::More(extra) => {
            let mut problems = want.as_array().expect("the reference's problems").clone();
            problems.extend(extra.iter().map(|p| Value::from(*p)));
            Value::Array(problems)
        }
        Planned::OsError(errno) => json!({"err": "OSError", "errno": errno}),
    }
}

#[test]
fn canonical_operations_match() {
    let reference = &*REFERENCE;
    let dir = reference.root.path().join("rs");
    std::fs::create_dir(&dir).expect("side dir");
    std::fs::write(dir.join("gitconfig"), b"").expect("gitconfig");
    let git = Git::new(&dir.join("gitconfig"), GitOptions::default()).expect("git on PATH");
    let mut side = Side {
        dir,
        source: reference.root.path().join("source.git"),
        git,
        repos: HashMap::new(),
    };
    let mut results: Vec<Value> = Vec::new();
    let mut seen: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    let mut departed = Vec::new();
    for (k, o) in reference.ops.iter().enumerate() {
        let op = s(&o["op"]);
        let got = match side.resolve(&o["args"], &results) {
            Err(Upstream) => json!({"skip": true}),
            Ok(args) => match side.call(op, &args) {
                Ok(v) => side.show_str(&v),
                Err(e) => side.error(&e),
            },
        };
        let want = &o["want"];
        let ctx = || format!("operation {k}: {op} {}", o["args"]);
        if let Some(id) = o.get("ga").and_then(Value::as_str) {
            assert_eq!(got, planned(id, want), "{} ({id})", ctx());
            departed.push(id.to_owned());
        } else if o.get("fuzzy").is_some() {
            assert!(is_oid(want) && is_oid(&got), "{}: {want} / {got}", ctx());
        } else if want.get("err").and_then(Value::as_str) == Some("OSError") {
            assert_eq!(got["err"], "OSError", "{}: {got}", ctx());
            assert_eq!(
                got["errno"].as_i64(),
                errno_of(s(&want["msg"])).map(i64::from),
                "{}: {want} / {got}",
                ctx()
            );
        } else {
            assert_eq!(&got, want, "{}", ctx());
        }
        let e = seen.entry(op.to_owned()).or_default();
        if want.get("err").is_some() {
            e.1 += 1;
        } else {
            e.0 += 1;
        }
        results.push(got);
    }
    // Every operation of the list worked at least once.
    for (op, (ok, _)) in &seen {
        assert!(*ok > 0, "{op} never worked");
    }
    // Every planned departure ran; the driver leaves GA-3 out for root, who lists anything.
    // SAFETY: geteuid has no preconditions.
    let root = unsafe { libc::geteuid() } == 0;
    for (id, _, _) in PLANNED {
        assert!(
            departed.iter().any(|d| d == id) || (root && *id == "GA-3"),
            "{id} never ran"
        );
    }
    assert!(
        seen.len() >= 39,
        "only {} kinds of operation ran",
        seen.len()
    );
}

fn plain_git(dir: &Path) -> Git {
    std::fs::write(dir.join("gitconfig"), b"").expect("gitconfig");
    Git::new(&dir.join("gitconfig"), GitOptions::default()).expect("git on PATH")
}

fn bare_repo(dir: &Path, git: &Git) -> PathBuf {
    let repo = dir.join("r.git");
    git.run(
        &[
            OsString::from("init"),
            "-q".into(),
            "--bare".into(),
            repo.clone().into_os_string(),
        ],
        &Run::default(),
    )
    .expect("init");
    repo
}

#[test]
fn a_stream_answers_and_drains() {
    let dir = tempfile::tempdir().expect("temp dir");
    let git = plain_git(dir.path());
    let repo = bare_repo(dir.path(), &git);
    let opts = Stream {
        git_dir: Some(&repo),
        stdin: true,
        ..Stream::default()
    };
    let got: Result<(), GitError> =
        git.stream(&["hash-object", "-w", "--stdin"], &opts, None, |pipe| {
            pipe.stdin()
                .expect("stdin")
                .write_all(b"hello\n")
                .expect("write");
            Ok(())
        });
    // The body returns before git answers; stdin is closed and the answer drained.
    got.expect("hash-object");
    let id = git
        .run(
            &[
                OsString::from("--git-dir"),
                repo.clone().into_os_string(),
                "cat-file".into(),
                "-t".into(),
                "ce013625030ba8dba906f756967f9e9ca394464a".into(),
            ],
            &Run::default(),
        )
        .expect("the blob was written");
    assert_eq!(id.stdout, b"blob\n");
}

#[test]
fn a_stream_reports_git_failing() {
    let dir = tempfile::tempdir().expect("temp dir");
    let git = plain_git(dir.path());
    let repo = bare_repo(dir.path(), &git);
    let opts = Stream {
        git_dir: Some(&repo),
        ..Stream::default()
    };
    let mut sink = Vec::new();
    let got: Result<(), GitError> = git.stream(
        &["cat-file", "-p", "1111111111111111111111111111111111111111"],
        &opts,
        Some(&mut sink),
        |pipe| {
            let mut out = Vec::new();
            pipe.stdout()
                .read_to_end(&mut out)
                .map_err(|e| pipe.error(e.to_string().as_bytes(), "read"))?;
            Ok(())
        },
    );
    let e = got.expect_err("missing object");
    assert_eq!(e.returncode, 128);
    assert!(!e.timed_out());
    // A failure carries stderr itself; the sink only gets the warnings of a success.
    assert!(e.stderr_tail.contains("fatal"), "{e}");
    assert!(sink.is_empty(), "{sink:?}");
}

#[test]
fn a_stream_kills_git_when_the_body_stops() {
    let dir = tempfile::tempdir().expect("temp dir");
    let git = plain_git(dir.path());
    let repo = bare_repo(dir.path(), &git);
    // cat-file --batch waits for input that never ends while stdin stays open.
    let opts = Stream {
        git_dir: Some(&repo),
        stdin: true,
        ..Stream::default()
    };
    let started = Instant::now();
    let got: Result<(), Stop> = git.stream(&["cat-file", "--batch"], &opts, None, |pipe| {
        pipe.stdin()
            .expect("stdin")
            .write_all(b"0000000000000000000000000000000000000000\n")
            .expect("write");
        pipe.stdin().expect("stdin").flush().expect("flush");
        let mut line = String::new();
        pipe.stdout().read_line(&mut line).expect("read");
        assert!(line.ends_with("missing\n"), "{line:?}");
        Err(Stop::Body)
    });
    assert_eq!(got, Err(Stop::Body));
    assert!(started.elapsed() < Duration::from_secs(10));
}

/// A body's own error, beside the stream's.
#[derive(Debug, PartialEq)]
enum Stop {
    Body,
    Git(GitError),
}

impl From<GitError> for Stop {
    fn from(e: GitError) -> Self {
        Self::Git(e)
    }
}

#[test]
fn a_stream_times_out() {
    let dir = tempfile::tempdir().expect("temp dir");
    let git = plain_git(dir.path());
    let repo = bare_repo(dir.path(), &git);
    let opts = Stream {
        git_dir: Some(&repo),
        stdin: true,
        timeout: Some(Duration::from_millis(300)),
        ..Stream::default()
    };
    let started = Instant::now();
    // The body waits on git, git waits on the body: only the timer ends it.
    let got: Result<(), GitError> = git.stream(&["cat-file", "--batch"], &opts, None, |pipe| {
        let mut line = String::new();
        let _ = pipe.stdout().read_line(&mut line);
        Ok(())
    });
    let e = got.expect_err("timed out");
    assert!(e.timed_out(), "{e}");
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[test]
fn a_partial_stream_stops_git_early() {
    let dir = tempfile::tempdir().expect("temp dir");
    let git = plain_git(dir.path());
    let repo = bare_repo(dir.path(), &git);
    let big = vec![b'x'; 4 << 20];
    let id = git
        .run(
            &[
                OsString::from("--git-dir"),
                repo.clone().into_os_string(),
                "hash-object".into(),
                "-w".into(),
                "--stdin".into(),
            ],
            &Run {
                input: Some(&big),
                ..Run::default()
            },
        )
        .expect("hash");
    let id = String::from_utf8(id.stdout).expect("id").trim().to_owned();
    let opts = Stream {
        git_dir: Some(&repo),
        partial: true,
        ..Stream::default()
    };
    let got: Result<Vec<u8>, GitError> =
        git.stream(&["cat-file", "blob", id.as_str()], &opts, None, |pipe| {
            let mut head = vec![0; 10];
            pipe.stdout()
                .read_exact(&mut head)
                .map_err(|e| pipe.error(e.to_string().as_bytes(), "read"))?;
            Ok(head)
        });
    assert_eq!(got.expect("partial read"), b"xxxxxxxxxx");
}
