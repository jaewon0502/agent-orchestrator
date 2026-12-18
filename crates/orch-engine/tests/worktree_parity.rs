//! Parity with the frozen Python reference for the work-tree operations of `orch.gitops`:
//! `materialize`, `collect_tree`, `uncollected`, `wholly_ignored`, `snapshot_wip`,
//! `archive_snapshot` and `safe_extract_tar`, run on real repositories and work trees.
//!
//! `tests/parity/worktree_driver.py` builds a source repository with plumbing, runs a
//! list of operations and file system steps on its own side directory and prints each
//! with the reference's answer. This test runs the same list, in order, on a side
//! directory of its own next to it, and compares.
//!
//! Needs python3 3.12 or newer and git on PATH; the test fails rather than skips without
//! them.

use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;

use orch_engine::gitops::{
    Canonical, CanonicalError, CollectOpts, Git, GitError, GitOptions, ObjectFormat,
    SnapshotResult, matches_any, safe_extract_tar,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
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
        .arg(manifest.join("tests/parity/worktree_driver.py"))
        .arg(manifest.join("../../src"))
        .arg(root.path())
        .output()
        .expect("python3 must be on PATH for the parity tests");
    assert!(
        out.status.success(),
        "worktree_driver.py failed: {}",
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

fn ph(p: &OsStr) -> String {
    hex(p.as_bytes())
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

/// Every entry under `top` (not inside a `.git`): path, kind, permissions, content.
fn walk(top: &Path) -> std::io::Result<Vec<Value>> {
    fn go(top: &Path, rel: &[u8], out: &mut Vec<(String, Value)>) -> std::io::Result<()> {
        let dir = if rel.is_empty() {
            top.to_path_buf()
        } else {
            top.join(OsStr::from_bytes(rel))
        };
        for e in std::fs::read_dir(dir)? {
            let e = e?;
            let name = e.file_name();
            let mut r = rel.to_vec();
            if !r.is_empty() {
                r.push(b'/');
            }
            r.extend_from_slice(name.as_bytes());
            let full = top.join(OsStr::from_bytes(&r));
            let md = std::fs::symlink_metadata(&full)?;
            let perm = md.permissions().mode() & 0o7777;
            let row = if md.file_type().is_symlink() {
                json!([
                    hex(&r),
                    "link",
                    perm,
                    hex(std::fs::read_link(&full)?.as_os_str().as_bytes())
                ])
            } else if md.is_dir() {
                json!([hex(&r), "dir", perm, ""])
            } else {
                json!([
                    hex(&r),
                    "file",
                    perm,
                    hex(&Sha256::digest(std::fs::read(&full)?))
                ])
            };
            out.push((hex(&r), row));
            if md.is_dir() && name.as_bytes() != b".git" {
                go(top, &r, out)?;
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    go(top, b"", &mut out)?;
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out.into_iter().map(|(_, v)| v).collect())
}

/// One side: its directory, its git and the repository it opened.
struct Side {
    dir: PathBuf,
    root: PathBuf,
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
                got.clone()
            }
            Value::Object(m) => Value::Object(
                m.iter()
                    .map(|(k, x)| Ok((k.clone(), self.resolve(x, results)?)))
                    .collect::<Result<_, _>>()?,
            ),
            other => other.clone(),
        })
    }

    /// A path argument: hex of `@S/...`.
    fn side_path(&self, hexed: &Value) -> PathBuf {
        let raw = unhex(s(hexed));
        match raw.strip_prefix(b"@S") {
            Some(rest) => {
                let mut p = self.dir.as_os_str().as_bytes().to_vec();
                p.extend_from_slice(rest);
                PathBuf::from(OsString::from_vec(p))
            }
            None => PathBuf::from(OsString::from_vec(raw)),
        }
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
            CanonicalError::Io(io) => json!({"err": "OSError", "errno": io.raw_os_error()}),
            CanonicalError::Collect(c) => {
                let kind = if c.refused {
                    "WorkTreeRefused"
                } else {
                    "CollectError"
                };
                json!({"err": kind, "msg": self.mask(&c.message)})
            }
            CanonicalError::Snapshot(e) => json!({"err": "SnapshotError", "msg": self.mask(&e.0)}),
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

    fn call(&mut self, op: &str, a: &Value) -> Result<Value, CanonicalError> {
        let path = |k: &str| PathBuf::from(s(&a[k]));
        let globs = |k: &str| opt_strs(&a[k]);
        Ok(match op {
            "ensure" => {
                let repo = self
                    .git
                    .ensure_canonical(&path("source"), &path("canon"), "main")?;
                self.repos.insert(s(&a["slot"]).to_owned(), repo);
                Value::Null
            }
            "mkdir" => {
                std::fs::create_dir_all(self.side_path(&a["path"]))?;
                Value::Null
            }
            "write_file" => {
                std::fs::write(self.side_path(&a["path"]), unhex(s(&a["data"])))?;
                Value::Null
            }
            "symlink" => {
                std::os::unix::fs::symlink(s(&a["target"]), self.side_path(&a["path"]))?;
                Value::Null
            }
            "unlink" => {
                std::fs::remove_file(self.side_path(&a["path"]))?;
                Value::Null
            }
            "chmod" => {
                let mode = u32::try_from(a["mode"].as_u64().expect("mode")).expect("mode");
                std::fs::set_permissions(
                    self.side_path(&a["path"]),
                    std::fs::Permissions::from_mode(mode),
                )?;
                Value::Null
            }
            "mkfifo" => {
                let st = Command::new("mkfifo")
                    .arg(self.side_path(&a["path"]))
                    .status()?;
                assert!(st.success(), "mkfifo");
                Value::Null
            }
            "walk" => Value::from(walk(&path("path"))?),
            "status" => {
                let out = Command::new("git")
                    .arg("-C")
                    .arg(path("path"))
                    .args(["status", "--porcelain=v1", "-z", "--untracked-files=all"])
                    .env_clear()
                    .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .env("HOME", &self.root)
                    .output()?;
                assert!(
                    out.status.success(),
                    "git status failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                Value::from(hex(&out.stdout))
            }
            "same_commit" => Value::from(a["a"]["commit"] == a["b"]["commit"]),
            "extract" => {
                let expected: Option<BTreeMap<OsString, String>> =
                    a["expected"].as_object().map(|m| {
                        m.iter()
                            .map(|(p, o)| (OsString::from_vec(unhex(p)), s(o).to_owned()))
                            .collect()
                    });
                let data = unhex(s(&a["data"]));
                snapshot(&safe_extract_tar(
                    data.as_slice(),
                    &path("dest"),
                    expected.as_ref(),
                    ObjectFormat::Sha1,
                )?)
            }
            _ => {
                let r = &self.repos["c"];
                match op {
                    "tree_of" => Value::from(r.tree_of(s(&a["rev"]))?),
                    "ls_tree" => Value::Object(
                        r.ls_tree(s(&a["tree"]))?
                            .into_iter()
                            .map(|(p, e)| (ph(&p), json!([e.mode, e.kind, e.oid])))
                            .collect(),
                    ),
                    "list_ref_names" => Value::from(
                        r.list_refs(s(&a["prefix"]))?
                            .into_keys()
                            .collect::<Vec<_>>(),
                    ),
                    "materialize" => {
                        let hide = globs("hide");
                        let f = hide.as_ref().map(|g| matcher(g));
                        let commit = r.materialize(
                            s(&a["tree"]),
                            &path("dest"),
                            s(&a["branch"]),
                            f.as_ref().map(|f| f as &dyn Fn(&OsStr) -> bool),
                        )?;
                        // A check copy writes the same files with no repository.
                        if hide.is_none() {
                            let copy = path("dest").with_extension("files");
                            r.write_files(s(&a["tree"]), &copy)?;
                            let files = |top: &Path| {
                                walk(top).map(|rows| {
                                    rows.into_iter()
                                        .filter(|row| {
                                            let name = unhex(s(&row[0]));
                                            name != b".git" && !name.starts_with(b".git/")
                                        })
                                        .collect::<Vec<_>>()
                                })
                            };
                            assert_eq!(
                                files(&copy).expect("walk copy"),
                                files(&path("dest")).expect("walk checkout")
                            );
                            std::fs::remove_dir_all(&copy).expect("remove copy");
                        }
                        Value::from(commit)
                    }
                    "collect" => {
                        let keep = globs("keep");
                        let f = keep.as_ref().map(|g| matcher(g));
                        let links: Vec<PathBuf> = a
                            .get("links")
                            .map(|l| strs(l).into_iter().map(PathBuf::from).collect())
                            .unwrap_or_default();
                        let mut o = CollectOpts {
                            base_tree: a["base"].as_str(),
                            keep_hidden: f.as_ref().map(|f| f as &dyn Fn(&OsStr) -> bool),
                            hidden_tree: a.get("hidden").and_then(Value::as_str),
                            refuse_links_into: &links,
                            ..CollectOpts::default()
                        };
                        if let Some(n) = a.get("max_file_bytes") {
                            o.max_file_bytes = n.as_u64().expect("n");
                        }
                        if let Some(n) = a.get("max_files") {
                            o.max_files = usize::try_from(n.as_u64().expect("n")).expect("n");
                        }
                        if let Some(n) = a.get("max_new_bytes") {
                            o.max_new_bytes = n.as_u64().expect("n");
                        }
                        if let Some(n) = a.get("max_read_bytes") {
                            o.max_read_bytes = n.as_u64().expect("n");
                        }
                        Value::from(r.collect_tree(&path("workdir"), &o)?)
                    }
                    "uncollected" => {
                        let prefixes = globs("keep");
                        let f = prefixes.as_ref().map(|ps| {
                            move |p: &OsStr| {
                                ps.iter().any(|x| p.as_bytes().starts_with(x.as_bytes()))
                            }
                        });
                        let max = usize::try_from(a["max_paths"].as_u64().expect("n")).expect("n");
                        let u = r.uncollected(
                            &path("workdir"),
                            s(&a["base"]),
                            f.as_ref().map(|f| f as &dyn Fn(&OsStr) -> bool),
                            max,
                        )?;
                        json!({
                            "paths": u.paths.iter().map(|p| ph(p)).collect::<Vec<_>>(),
                            "more": u.more,
                            "bytes": u.bytes,
                        })
                    }
                    "wholly_ignored" => {
                        Value::from(r.wholly_ignored(s(&a["tree"]), &strs(&a["globs"]))?)
                    }
                    "snapshot_wip" => {
                        let w = r.snapshot_wip(
                            &path("workdir"),
                            s(&a["attempt"]),
                            s(&a["base"]),
                            a["start"].as_str(),
                            a["tree"].as_str(),
                        )?;
                        json!({"commit": w.commit, "tree": w.tree, "changed": w.changed})
                    }
                    "archive" => {
                        let hide = globs("hide");
                        let f = hide.as_ref().map(|g| matcher(g));
                        snapshot(&r.archive_snapshot(
                            s(&a["tree"]),
                            &path("dest"),
                            f.as_ref().map(|f| f as &dyn Fn(&OsStr) -> bool),
                        )?)
                    }
                    other => panic!("unknown operation {other}"),
                }
            }
        })
    }
}

/// A path filter by the globs of the reference's `matches_any`.
fn matcher(globs: &[String]) -> impl Fn(&OsStr) -> bool + '_ {
    move |p: &OsStr| matches_any(&p.to_string_lossy(), globs).unwrap_or(false)
}

fn snapshot(r: &SnapshotResult) -> Value {
    let mut files: Vec<String> = r.files.iter().map(|p| ph(p)).collect();
    files.sort();
    json!({"files": files, "skipped": r.skipped.iter().map(|p| ph(p)).collect::<Vec<_>>()})
}

fn errno_of(msg: &str) -> Option<i32> {
    msg.strip_prefix("[Errno ")?.split(']').next()?.parse().ok()
}

fn is_oid(v: &Value) -> bool {
    v.as_str()
        .is_some_and(|t| t.len() == 40 && t.bytes().all(|b| b.is_ascii_hexdigit()))
}

#[test]
fn work_tree_operations_match() {
    let reference = &*REFERENCE;
    let dir = reference.root.path().join("rs");
    std::fs::create_dir(&dir).expect("side dir");
    std::fs::write(dir.join("gitconfig"), b"").expect("gitconfig");
    let git = Git::new(&dir.join("gitconfig"), GitOptions::default()).expect("git on PATH");
    let mut side = Side {
        dir,
        root: reference.root.path().to_path_buf(),
        source: reference.root.path().join("source.git"),
        git,
        repos: HashMap::new(),
    };
    let mut results: Vec<Value> = Vec::new();
    let mut seen: BTreeMap<String, (usize, usize)> = BTreeMap::new();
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
        let ctx = || {
            let args = o["args"].to_string();
            let cut = args.char_indices().nth(300).map_or(args.len(), |(i, _)| i);
            format!("operation {k}: {op} {}", &args[..cut])
        };
        if o.get("fuzzy").is_some() && want.get("err").is_none() {
            // The commit carries the time of the run; the rest must match.
            assert!(
                is_oid(&want["commit"]) && is_oid(&got["commit"]),
                "{}: {got}",
                ctx()
            );
            let mut w = want.clone();
            let mut g = got.clone();
            w["commit"] = Value::Null;
            g["commit"] = Value::Null;
            assert_eq!(g, w, "{}", ctx());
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
    for (op, (ok, _)) in &seen {
        assert!(*ok > 0, "{op} never worked");
    }
    for op in [
        "materialize",
        "collect",
        "uncollected",
        "snapshot_wip",
        "archive",
        "extract",
    ] {
        let (ok, err) = seen[op];
        assert!(ok > 0 && err > 0, "{op}: {ok} answers, {err} errors");
    }
}
