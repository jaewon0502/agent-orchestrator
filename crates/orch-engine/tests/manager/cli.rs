//! Run a real child built only from the synthetic fixture. No PATH lookup of an agent CLI.

use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use orch_engine::gitops::WIP_PREFIX;
use orch_engine::manager::cli::{Adapter, CliWorker, Failure, Request, Response, Usage, Workspace};
use orch_engine::manager::envcache::{Base, Cache, Project, Recipe};
use orch_engine::manager::turn::Watch;
use orch_engine::model::Size;
use orch_engine::stacks::{Stack, Tools};
use orch_engine::state::StatePaths;
use orch_harness::{Event, EventBody, ToolUse};
use serde_json::{Value, json};

use super::*;

/// The attempt, the role and the tokens of every ledger row.
pub(crate) fn ledger(conn: &Connection) -> Vec<(String, String, i64)> {
    conn.prepare("SELECT attempt_id, role_tag, tokens_in + tokens_out FROM ledger ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

pub(crate) fn compile_fake(dir: &Path) -> PathBuf {
    let exe = dir.join("fake-worker");
    let source =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../orch-engine/tests/fixtures/fake_codex.rs");
    assert!(
        Command::new("rustc")
            .args(["--edition=2024", "-Dwarnings"])
            .arg(source)
            .arg("-o")
            .arg(&exe)
            .status()
            .unwrap()
            .success()
    );
    exe
}

struct Fake {
    exe: PathBuf,
    private: TempDir,
    last_workdir: Option<PathBuf>,
}

impl Adapter for Fake {
    fn workspace(&self, o: &Offering) -> Result<Workspace, WorkerFailure> {
        assert_eq!(o.harness, "codex");
        Ok(Workspace {
            rule_names: &["AGENTS.md", "AGENTS.override.md", ".codex", ".agents"],
            root_rule_names: &[],
            refuse_links_into: vec![self.private.path().to_owned()],
        })
    }
    fn invoke(&mut self, req: Request<'_>) -> Result<Response, Failure> {
        assert_eq!(
            fs::metadata(req.workdir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert!(req.prompt.contains("Document the work"));
        assert_eq!(req.timeout, Duration::from_secs(45 * 60));
        assert!(!req.workdir.join("nested/AgEntS.md").exists());
        assert!(!req.workdir.join(".codex/config.toml").exists());
        self.last_workdir = Some(req.workdir.to_owned());
        let mut child = Command::new(&self.exe)
            .current_dir(req.workdir)
            .env_clear()
            .env("CODEX_HOME", self.private.path())
            .args([
                "exec",
                "--json",
                "--strict-config",
                "--color",
                "never",
                "--sandbox",
                "workspace-write",
                "--model",
                &req.offering.model,
                "-c",
                &format!("model_reasoning_effort=\"{}\"", req.effort.unwrap()),
                "--disable",
                "apps",
                "--disable",
                "memories",
                "-",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(req.prompt.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        if !out.status.success() {
            assert!(out.stderr.starts_with(b"Not logged in"));
            return Err(Failure::Infra(WorkerFailure::LoginRequired));
        }
        // Only the fixed synthetic protocol is understood by this test double.
        let events: Vec<Value> = String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        assert_eq!(events.len(), 4);
        assert_eq!(events[3]["type"], "turn.completed");
        let u = &events[3]["usage"];
        let cached = u["cached_input_tokens"].as_u64().unwrap();
        Ok(Response {
            message: events[2]["item"]["text"].as_str().unwrap().to_owned(),
            usage: Usage {
                input: u["input_tokens"].as_u64().unwrap() - cached,
                output: u["output_tokens"].as_u64().unwrap(),
                cache_read: cached,
                ..Usage::default()
            },
            files_read: Default::default(),
        })
    }
}

fn fixture(mode: &str) -> Fixture {
    fixture_owning(mode, chore(CARD).owns_paths)
}

fn fixture_owning(mode: &str, owns: Vec<String>) -> Fixture {
    let mut spec = chore(CARD);
    spec.owns_paths = owns;
    spec.instructions = format!("Write notes.txt {mode}");
    spec.size_planned = Size::Standard;
    let mut f = Fixture::with_cards(&[(CARD, spec)]);
    let mut o = offering("one", "test-model");
    o.harness = "codex".into();
    o.id = Offering::make_id(&o.harness, &o.route, &o.model_alias, o.effort.as_deref());
    f.offerings[0] = o;
    let files = f._dir.path().join("base");
    for file in ["AGENTS.md", "nested/AgEntS.md", ".codex/config.toml"] {
        let path = files.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "keep\n").unwrap();
    }
    f.base = f.git.collect_tree(&files, &Default::default()).unwrap();
    f.git.set_ref(MAIN, &f.next_commit(&f.base)).unwrap();
    f
}

fn tick<A: Adapter>(f: &mut Fixture, worker: &mut CliWorker<A>) {
    let mut engine = Engine::new(
        &mut f.conn,
        "R1",
        &f.git,
        &f.offerings[..1],
        Ports {
            worker,
            checker: &mut f.checker,
            judge: &mut f.judge,
            clock: &Fixed,
        },
    )
    .with_verifiers(&f.offerings[2..]);
    assert!(engine.tick().unwrap());
}

/// Exercise the same scenarios with a fake adapter or the external composition root.
pub(crate) fn exercise<A: Adapter>(worker: &mut CliWorker<A>) {
    for mode in ["", "FAKE_BLOCK", "FAKE_NO_CHANGE", "FAKE_LOGIN_REQUIRED"] {
        let mut f = fixture(mode);
        let initial = f.git.rev_parse(MAIN).unwrap();
        match mode {
            "" => {
                f.checker.results = [CheckResult::Pass, CheckResult::Pass].into();
                f.judge.results.push_back(pass());
            }
            "FAKE_BLOCK" => f
                .checker
                .results
                .push_back(CheckResult::Fail("test red".into())),
            _ => {}
        }
        tick(&mut f, worker);
        let a = f.recovered_attempt();
        let mark = work::attempt_end_mark(&f.conn, &a.id).unwrap().unwrap();
        assert_eq!(a.served_model, None);
        if mode != "FAKE_LOGIN_REQUIRED" {
            assert_eq!(
                (a.tokens_in, a.cache_read_tokens, a.tokens_out),
                (240, 100, 25)
            );
        }
        match mode {
            "" => {
                assert_eq!(mark["worker_status"], "done");
                assert_eq!(mark["claims"]["done"], "reviewed notes");
                for _ in 0..5 {
                    if f.state(CARD) == "merged" {
                        break;
                    }
                    tick(&mut f, worker);
                }
                assert_eq!(f.state(CARD), "merged");
                assert_ne!(f.git.rev_parse(MAIN).unwrap(), initial);
                let head = f.git.ls_tree(MAIN).unwrap();
                for (p, entry) in f.git.ls_tree(&f.base).unwrap() {
                    assert_eq!(head.get(&p), Some(&entry));
                }
                let notes = &head[OsStr::new("notes.txt")];
                assert_eq!(f.git.blob_text(&notes.oid, 100).unwrap().text, "done\n");
            }
            "FAKE_BLOCK" => {
                let hold = read::card_hold(&f.conn, CARD).unwrap().unwrap();
                assert_eq!(hold.kind.as_deref(), Some("blocked"));
                assert_eq!(mark["blocked_reason"], "missing_env");
                let h = read::kv_get(&f.conn, &format!("card:{CARD}:handoff"))
                    .unwrap()
                    .unwrap();
                assert_eq!(h["blocked_reason"], "missing_env");
                assert_eq!(h["worker_claims"]["mark"], "unverified");
                assert_eq!(h["worker_claims"]["done"], mark["claims"]["done"]);
                assert_eq!(h["check_report"], "test red");
                assert_eq!(h["last_outcome"]["outcome"], "succeeded");
                assert_eq!(h["attempt"], 1);
                assert_eq!(
                    f.git.tree_of(h["head_sha"].as_str().unwrap()).unwrap(),
                    a.result_tree.clone().unwrap()
                );
                assert_eq!(hold.facts.unwrap()["checks"], "fail");
                assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
                assert!(
                    work::latest_verdict_for_card(&f.conn, CARD)
                        .unwrap()
                        .is_none()
                );
                assert!(mark["changed"].as_bool().unwrap());
                assert!(!a.counts_as_failure);
            }
            "FAKE_NO_CHANGE" => {
                assert_eq!(a.outcome.as_deref(), Some("task_fail"));
                assert!(a.counts_as_failure);
                assert_eq!(work::open_strikes(&f.conn, "L1").unwrap().len(), 1);
            }
            _ => {
                assert_eq!(a.outcome.as_deref(), Some("auth_invalid"));
                assert!(!a.counts_as_failure);
                assert!(a.result_tree.is_none());
                assert!(
                    orch_store::routes::unavailable(&f.conn, Fixed.now())
                        .unwrap()
                        .disabled
                        .contains(&a.offering_id)
                );
            }
        }
        if !mode.is_empty() {
            assert_eq!(initial, f.git.rev_parse(MAIN).unwrap());
        }
        assert!(f.checker.results.is_empty() && f.judge.results.is_empty());
    }
}

#[test]
fn fake_codex_turns_reach_the_store_and_only_checked_work_reaches_main() {
    let bin = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut worker = CliWorker {
        worktrees: root.path().to_owned(),
        adapter: Fake {
            exe: compile_fake(bin.path()),
            private: tempfile::tempdir().unwrap(),
            last_workdir: None,
        },
    };
    exercise(&mut worker);
    assert!(!worker.adapter.last_workdir.unwrap().exists());
}

struct Answer {
    change: Option<String>,
    message: String,
}

impl Adapter for Answer {
    fn workspace(&self, _: &Offering) -> Result<Workspace, WorkerFailure> {
        Ok(Workspace {
            rule_names: &[],
            root_rule_names: &[],
            refuse_links_into: vec![],
        })
    }
    fn invoke(&mut self, req: Request<'_>) -> Result<Response, Failure> {
        if let Some(change) = &self.change {
            fs::write(req.workdir.join("notes.txt"), change).unwrap();
        }
        Ok(Response {
            message: self.message.clone(),
            usage: Usage::default(),
            files_read: Default::default(),
        })
    }
}

/// Works in a copy that got the packages of `project`.
struct Linked {
    project: Project,
    answer: Answer,
}

impl Adapter for Linked {
    fn workspace(&self, offering: &Offering) -> Result<Workspace, WorkerFailure> {
        self.answer.workspace(offering)
    }
    fn project(&self, _: &Path) -> Project {
        self.project.clone()
    }
    fn invoke(&mut self, req: Request<'_>) -> Result<Response, Failure> {
        assert!(req.workdir.join("node_modules/a/index.js").is_file());
        self.answer.invoke(req)
    }
}

/// The second `node_modules` cannot be made: something that is no folder has its name.
#[test]
fn packages_that_could_be_linked_only_in_part_are_no_work_of_the_worker() {
    let mut f = fixture("");
    let files = f._dir.path().join("base");
    for (name, text) in [
        ("package.json", "{}"),
        ("package-lock.json", "{}"),
        ("web/package.json", "{}"),
    ] {
        fs::create_dir_all(files.join(name).parent().unwrap()).unwrap();
        fs::write(files.join(name), text).unwrap();
    }
    std::os::unix::fs::symlink("gone", files.join("web/node_modules")).unwrap();
    f.base = f.git.collect_tree(&files, &Default::default()).unwrap();
    f.git.set_ref(MAIN, &f.next_commit(&f.base)).unwrap();

    let bin = tempfile::tempdir().unwrap();
    for (name, script) in [
        ("node", "echo v24.0.0"),
        (
            "npm",
            "[ \"$1\" = --version ] && { echo 10.0.0; exit 0; }\n\
             mkdir -p node_modules/a web/node_modules/b\necho a > node_modules/a/index.js",
        ),
    ] {
        // Through a shell: a program this process has open for writing cannot be run.
        let done = Command::new("sh")
            .args([
                "-c",
                "printf '#!/bin/sh\\n%s\\n' \"$1\" > \"$2\" && chmod 755 \"$2\"",
            ])
            .args(["sh", script])
            .arg(bin.path().join(name))
            .status();
        assert!(done.unwrap().success());
    }
    let base = Base {
        python: Path::new("/nowhere/python"),
        identity: "one",
        tools: &Tools::new(bin.path().into()),
    };
    let state = StatePaths::new(f._dir.path().join("state"));
    let recipe = Recipe::read(Stack::Vitest, &files).unwrap();
    let made = Cache::of(&state)
        .get(&recipe, &files, base, &|| false)
        .unwrap();
    let project = Project::from(Some(made));
    assert!(project.links());

    f.checker.results.push_back(CheckResult::Pass);
    let mut worker = CliWorker {
        worktrees: f._dir.path().to_owned(),
        adapter: Linked {
            project,
            answer: Answer {
                change: Some("work".into()),
                message: String::new(),
            },
        },
    };
    tick(&mut f, &mut worker);
    let tree = f.recovered_attempt().result_tree.expect("the work");
    let mut want = f.git.ls_tree(&f.base).unwrap();
    let mut got = f.git.ls_tree(&tree).unwrap();
    assert!(got.remove(OsStr::new("notes.txt")).is_some());
    want.remove(OsStr::new("notes.txt"));
    assert_eq!(got, want);
}

#[test]
fn missing_status_requires_a_change_and_never_invents_a_report() {
    for changed in [false, true] {
        let mut f = fixture("");
        if changed {
            f.checker.results.push_back(CheckResult::Pass);
        }
        let mut worker = CliWorker {
            worktrees: f._dir.path().to_owned(),
            adapter: Answer {
                change: changed.then(|| "work".into()),
                message: json!({"status":"blocked","blocked_reason":"missing_env"}).to_string(),
            },
        };
        tick(&mut f, &mut worker);
        let a = f.recovered_attempt();
        assert_eq!(a.counts_as_failure, !changed);
        let mark = work::attempt_end_mark(&f.conn, &a.id).unwrap().unwrap();
        assert_eq!(mark["worker_status"], Value::Null);
        assert_eq!(f.state(CARD), if changed { "judging" } else { "ready" });
    }
}

#[test]
fn unsafe_results_do_not_become_wip_or_claims() {
    let marker = "PRIVATE KEY";
    let synthetic = format!("-----BEGIN {marker}-----\nexample only\n-----END {marker}-----");
    for in_file in [false, true] {
        let mut f = fixture("");
        let mut worker = CliWorker {
            worktrees: f._dir.path().to_owned(),
            adapter: Answer {
                change: Some(if in_file {
                    synthetic.clone()
                } else {
                    "work".into()
                }),
                message: if in_file {
                    "done".into()
                } else {
                    synthetic.clone()
                },
            },
        };
        tick(&mut f, &mut worker);
        let a = f.recovered_attempt();
        assert!(a.result_tree.is_none() && !a.counts_as_failure);
        let mark = work::attempt_end_mark(&f.conn, &a.id).unwrap().unwrap();
        assert_eq!(mark["leaked"], true);
        assert_eq!(mark["claims"], Value::Null);
        assert!(
            f.git
                .ref_value(&format!("{}{}", orch_engine::gitops::WIP_PREFIX, a.id))
                .unwrap()
                .is_none()
        );
    }
}

/// Writes these files and reports the card done.
struct Files(&'static [&'static str]);

impl Adapter for Files {
    fn workspace(&self, _: &Offering) -> Result<Workspace, WorkerFailure> {
        Ok(Workspace {
            rule_names: &[],
            root_rule_names: &[],
            refuse_links_into: vec![],
        })
    }
    fn invoke(&mut self, req: Request<'_>) -> Result<Response, Failure> {
        for file in self.0 {
            let path = req.workdir.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "work\n").unwrap();
        }
        Ok(Response {
            message: json!({"status":"done","claims":{
                "done":"wrote it", "remaining":"", "caution":"", "ruled_out":[],
            }})
            .to_string(),
            usage: Usage::default(),
            files_read: Default::default(),
        })
    }
}

/// A repository that ignores `dist/` and `*.log`, with a card that may change `owns`.
fn ignoring(owns: &[&str]) -> Fixture {
    let mut f = fixture_owning("", owns.iter().map(|g| (*g).to_owned()).collect());
    let files = f._dir.path().join("base");
    fs::write(files.join(".gitignore"), "dist/\n*.log\n").unwrap();
    f.base = f.git.collect_tree(&files, &Default::default()).unwrap();
    f.git.set_ref(MAIN, &f.next_commit(&f.base)).unwrap();
    f
}

fn events(f: &Fixture, kind: &str) -> Vec<(String, Value)> {
    read::list_events(&f.conn, None, None, 100)
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == kind)
        .map(|e| (e.level, e.payload))
        .collect()
}

#[test]
fn files_that_git_ignores_are_told_to_the_person_and_the_next_worker() {
    let mut f = ignoring(&["dist/**", "notes.txt"]);
    // The last one is ignored too, but is none of the card's.
    let written = &["dist/app.js", "dist/lib/a.js", "other/run.log"];
    let mut worker = CliWorker {
        worktrees: f._dir.path().to_owned(),
        adapter: Files(written),
    };
    tick(&mut f, &mut worker);
    let a = f.recovered_attempt();
    assert!(a.counts_as_failure);
    let reason = a.reason.unwrap();
    assert!(
        reason.starts_with("no change, but git ignores files") && reason.ends_with("(1: dist/)"),
        "{reason}"
    );
    let told = events(&f, "uncollected_files");
    assert_eq!(told, [("warn".to_owned(), json!({"count":1, "bytes":10}))]);
    let h = read::kv_get(&f.conn, &format!("card:{CARD}:handoff"))
        .unwrap()
        .unwrap();
    assert_eq!(
        h["uncollected_files"],
        json!({"paths":["dist/"], "more":0, "bytes":10})
    );
    assert!(h.get("scope_violations").is_none());
    assert!(events(&f, "scope_violation").is_empty());
}

#[test]
fn a_card_whose_files_git_ignores_is_held_before_its_worker_runs() {
    let mut f = ignoring(&["dist/**", "dist/app.js"]);
    let mut worker = CliWorker {
        worktrees: f._dir.path().to_owned(),
        adapter: Files(&[]),
    };
    tick(&mut f, &mut worker);
    assert_eq!(f.state(CARD), "held");
    assert!(
        read::list_attempts_for_card(&f.conn, CARD)
            .unwrap()
            .is_empty()
    );
    let held = events(&f, "held");
    assert_eq!(held.len(), 1);
    assert!(held[0].1.to_string().contains("git ignores every path"));
}

#[test]
fn broken_path_rules_are_told_to_the_person_and_the_next_worker() {
    let mut f = ignoring(&["notes.txt"]);
    let mut worker = CliWorker {
        worktrees: f._dir.path().to_owned(),
        adapter: Files(&["notes.txt", "other/b.txt", "other/a.txt"]),
    };
    f.checker
        .results
        .push_back(CheckResult::Fail("nonexec: outside_owns".into()));
    tick(&mut f, &mut worker);
    let a = f.recovered_attempt();
    let pairs = json!([
        ["outside_owns", "other/a.txt"],
        ["outside_owns", "other/b.txt"]
    ]);
    let told = events(&f, "scope_violation");
    assert_eq!(told.len(), 2);
    for (level, payload) in &told {
        assert_eq!(level, "high");
        assert_eq!(payload["rule"], "outside_owns");
    }
    let stored = work::attempt_scope_facts(&f.conn, &a.id).unwrap().unwrap();
    assert_eq!(stored["violations"], pairs);
    assert_eq!(stored["violations_total"], 2);
    assert_eq!(stored["tree"], json!(a.result_tree));
    // The check failed, and its handoff has them.
    let h = read::kv_get(&f.conn, &format!("card:{CARD}:handoff"))
        .unwrap()
        .unwrap();
    assert_eq!(h["scope_violations"], pairs);
}

/// Makes the same call until a rule ends the turn, and says how many calls that took.
fn repeat_a_call(watch: &Watch, ended: &mpsc::Receiver<()>) -> usize {
    let start = Instant::now();
    let mut calls = 0;
    while ended.try_recv().is_err() {
        assert!(start.elapsed() < Duration::from_secs(60) && calls < 500);
        calls += 1;
        watch.heard(&[Event::new(
            "claude",
            EventBody::ToolUse(ToolUse {
                id: Some(calls.to_string()),
                name: "Bash".into(),
                input: json!({"command":"make"}),
            }),
        )]);
        std::thread::sleep(Duration::from_millis(50));
    }
    calls
}

/// A turn that writes a file outside its card's paths, repeats itself until the collector
/// has taken that file, and writes twelve more once `held` lets it go on.
pub(crate) struct Straying {
    ended: Option<(Arc<Watch>, mpsc::Receiver<()>)>,
    held: mpsc::Receiver<()>,
}

impl Straying {
    pub(crate) fn new(held: mpsc::Receiver<()>) -> Self {
        Self { ended: None, held }
    }
}

impl Adapter for Straying {
    fn workspace(&self, _: &Offering) -> Result<Workspace, WorkerFailure> {
        Ok(Workspace {
            rule_names: &[],
            root_rule_names: &[],
            refuse_links_into: vec![],
        })
    }
    fn watch(&mut self, watch: &Arc<Watch>) {
        let (send, ended) = mpsc::channel();
        watch.on_hit(move || send.send(()).unwrap());
        self.ended = Some((Arc::clone(watch), ended));
    }
    fn invoke(&mut self, req: Request<'_>) -> Result<Response, Failure> {
        let (watch, ended) = self.ended.take().unwrap();
        let other = req.workdir.join("other");
        fs::create_dir(&other).unwrap();
        fs::write(other.join("a.txt"), "stray").unwrap();
        repeat_a_call(&watch, &ended);
        let _ = self.held.recv();
        for n in 10..22 {
            fs::write(other.join(format!("b{n}.txt")), "stray").unwrap();
        }
        Err(Failure::Infra(WorkerFailure::Transient))
    }
}

/// A turn that writes a draft and then makes the same call until a rule ends it.
struct Looping {
    ended: Option<(Arc<Watch>, mpsc::Receiver<()>)>,
    /// What the ended turn leaves: the signal's exit, or a login refusal seen before it.
    left: WorkerFailure,
}

impl Adapter for Looping {
    fn workspace(&self, _: &Offering) -> Result<Workspace, WorkerFailure> {
        Ok(Workspace {
            rule_names: &[],
            root_rule_names: &[],
            refuse_links_into: vec![],
        })
    }
    fn watch(&mut self, watch: &Arc<Watch>) {
        let (send, ended) = mpsc::channel();
        watch.on_hit(move || send.send(()).unwrap());
        self.ended = Some((Arc::clone(watch), ended));
    }
    fn invoke(&mut self, req: Request<'_>) -> Result<Response, Failure> {
        let (watch, ended) = self.ended.take().unwrap();
        fs::write(req.workdir.join("notes.txt"), "draft").unwrap();
        // The first eight calls came with a new draft: that is progress, not a loop.
        let calls = repeat_a_call(&watch, &ended);
        assert!(calls >= 16, "{calls}");
        fs::write(req.workdir.join("notes.txt"), "last words").unwrap();
        Err(Failure::Infra(self.left))
    }
}

#[test]
fn a_looping_turn_is_ended_with_its_work_and_its_reason_kept() {
    for (left, looped) in [
        (WorkerFailure::Transient, true),
        (WorkerFailure::LoginRequired, false),
    ] {
        let mut f = fixture("");
        let mut worker = CliWorker {
            worktrees: f._dir.path().to_owned(),
            adapter: Looping { ended: None, left },
        };
        tick(&mut f, &mut worker);
        let a = f.recovered_attempt();
        let kept = f.git.ls_tree(&format!("{WIP_PREFIX}{}", a.id)).unwrap();
        let text = |words: &str| f.git.blob_id(words.as_bytes()).unwrap();
        assert_eq!(a.counts_as_failure, looped);
        if looped {
            assert_eq!(a.outcome.as_deref(), Some("task_fail"));
            let mark = work::attempt_end_mark(&f.conn, &a.id).unwrap().unwrap();
            let reason = mark["reason"].as_str().unwrap();
            assert!(reason.starts_with("stopped as a loop: the same tool call "));
            assert!(reason.ends_with("with no file change (Bash)"), "{reason}");
            // The next worker reads why, and what the last minute left.
            let h = read::kv_get(&f.conn, &format!("card:{CARD}:handoff"))
                .unwrap()
                .unwrap();
            assert_eq!(h["last_outcome"]["reason"], reason);
            assert!(h["head_sha"].is_string());
            assert_eq!(kept[OsStr::new("notes.txt")].oid, text("last words"));
        } else {
            // What the account refused outranks the rule that ended the turn. No last
            // snapshot is taken then: this one the collector took while the turn ran.
            assert_eq!(a.outcome.as_deref(), Some("auth_invalid"));
            assert_eq!(kept[OsStr::new("notes.txt")].oid, text("draft"));
        }
    }
}

/// A turn that ends in a failure, after its CLI was started or before.
struct Failing {
    started: bool,
    end: Option<Failure>,
}

impl Adapter for Failing {
    fn workspace(&self, _: &Offering) -> Result<Workspace, WorkerFailure> {
        Ok(Workspace {
            rule_names: &[],
            root_rule_names: &[],
            refuse_links_into: vec![],
        })
    }
    fn watch(&mut self, watch: &Arc<Watch>) {
        if self.started {
            watch.spawned(std::process::id());
        }
    }
    fn invoke(&mut self, req: Request<'_>) -> Result<Response, Failure> {
        if self.started {
            // Its deadline process, killed with the group, could not clear its report.
            let id = req.workdir.file_name().unwrap();
            let reports = req.workdir.ancestors().nth(2).unwrap().join("attempts");
            fs::create_dir_all(reports.join(id)).unwrap();
            fs::write(reports.join(id).join("selfdeadline.json"), "{}").unwrap();
        }
        Err(self.end.take().unwrap())
    }
}

#[test]
fn every_started_run_has_its_ledger_row_with_what_it_used() {
    let spent = |end| {
        let usage = Usage {
            served_model: Some("test-model".into()),
            input: 40,
            output: 2,
            cache_read: 1,
            cache_write: 0,
            usd_micros: None,
            past_limit: None,
        };
        Failure::Spent(Box::new(end), usage)
    };
    let limit = Failure::Infra(WorkerFailure::LimitReached);
    let login = || Failure::Infra(WorkerFailure::LoginRequired);
    for (started, end, outcome, row, stored) in [
        (true, spent(Failure::Task), "task_fail", Some(42), Some(40)),
        (true, spent(limit), "quota_exhausted", Some(42), Some(40)),
        // It ran, and what it used is not known: a row, but no counts for the attempt.
        (true, login(), "auth_invalid", Some(0), None),
        (false, login(), "auth_invalid", None, None),
        // The process that keeps the deadline ran, but the CLI under it never did.
        (
            true,
            Failure::Infra(WorkerFailure::NotStarted),
            "transient",
            None,
            None,
        ),
    ] {
        let mut f = fixture("");
        let worktrees = f._dir.path().join("worktrees");
        fs::create_dir(&worktrees).unwrap();
        let mut worker = CliWorker {
            worktrees,
            adapter: Failing {
                started,
                end: Some(end),
            },
        };
        tick(&mut f, &mut worker);
        let a = f.recovered_attempt();
        // The manager saw this end, so nothing is left for the next one to read.
        assert!(!f._dir.path().join("attempts").join(&a.id).exists());
        assert_eq!(a.outcome.as_deref(), Some(outcome));
        let counts: Option<i64> = f
            .conn
            .query_row("SELECT tokens_in FROM attempts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(counts, stored);
        assert_eq!(
            ledger(&f.conn),
            row.map(|tokens| (a.id.clone(), "chore".to_owned(), tokens))
                .into_iter()
                .collect::<Vec<_>>()
        );
        if a.counts_as_failure {
            let h = read::kv_get(&f.conn, &format!("card:{CARD}:handoff"))
                .unwrap()
                .unwrap();
            assert_eq!(h["spent"]["tokens_in"], 40);
        }
    }
}

struct Resume {
    private: PathBuf,
    refuse: bool,
}

impl Adapter for Resume {
    fn workspace(&self, _: &Offering) -> Result<Workspace, WorkerFailure> {
        Ok(Workspace {
            rule_names: &["AGENTS.md"],
            root_rule_names: &[],
            refuse_links_into: vec![self.private.clone()],
        })
    }

    fn invoke(&mut self, req: Request<'_>) -> Result<Response, Failure> {
        assert!(!req.workdir.join("AGENTS.md").exists());
        if self.refuse {
            // A link out to the synthetic private directory must refuse the snapshot.
            std::os::unix::fs::symlink(&self.private, req.workdir.join("shortcut")).unwrap();
        } else {
            assert_eq!(
                fs::read_to_string(req.workdir.join("notes.txt")).unwrap(),
                "draft"
            );
            assert!(!req.workdir.join("conftest.py").exists());
            assert!(req.prompt.contains("conftest.py"));
            assert!(req.prompt.contains("from=handoff"));
            assert!(req.prompt.contains("needs input") && req.prompt.contains("red"));
        }
        fs::write(req.workdir.join("notes.txt"), "finished").unwrap();
        Ok(Response {
            message: json!({"status":"done","claims":{
                "done":"notes","remaining":"","caution":"","ruled_out":[]
            }})
            .to_string(),
            usage: Usage::default(),
            files_read: Default::default(),
        })
    }
}

#[test]
fn refused_tree_is_kept_privately_without_anchoring_an_unsafe_link() {
    let mut f = fixture("");
    let root = tempfile::tempdir().unwrap();
    let private = tempfile::tempdir().unwrap();
    let mut worker = CliWorker {
        worktrees: root.path().to_owned(),
        adapter: Resume {
            private: private.path().canonicalize().unwrap(),
            refuse: true,
        },
    };
    tick(&mut f, &mut worker);
    let a = f.recovered_attempt();
    assert_eq!(a.outcome.as_deref(), Some("task_fail"));
    assert!(a.counts_as_failure && a.result_tree.is_none());
    let kept = read::kv_get(&f.conn, "attempts:kept_worktrees")
        .unwrap()
        .unwrap();
    assert_eq!(kept[&a.id]["card"], CARD);
    assert_eq!(
        fs::read_to_string(root.path().join(&a.id).join("notes.txt")).unwrap(),
        "finished"
    );
    assert!(
        f.git
            .ref_value(&format!("{}{}", orch_engine::gitops::WIP_PREFIX, a.id))
            .unwrap()
            .is_none()
    );
    fs::write(private.path().join("safe"), "keep").unwrap();
    let clock = Manual(std::cell::Cell::new(Fixed.now() + 86399.0));
    let mut engine = Engine::new(
        &mut f.conn,
        "R1",
        &f.git,
        &f.offerings,
        Ports {
            worker: &mut worker,
            checker: &mut f.checker,
            judge: &mut f.judge,
            clock: &clock,
        },
    );
    assert_eq!(engine.sweep_kept_worktrees(false).unwrap(), 0);
    clock.0.set(Fixed.now() + 86400.0);
    assert_eq!(engine.sweep_kept_worktrees(false).unwrap(), 1);
    assert!(!root.path().join(&a.id).exists());
    assert_eq!(
        fs::read_to_string(private.path().join("safe")).unwrap(),
        "keep"
    );
    assert_eq!(engine.sweep_kept_worktrees(true).unwrap(), 0);
}

/// A worker whose tools leave a read-only directory behind.
struct Sealing {
    /// Where a link in the worktree leads, so that its tree is refused.
    private: Option<PathBuf>,
    /// Seal the directory of all worktrees too, so that no entry of it can be removed.
    stuck: bool,
}

impl Adapter for Sealing {
    fn workspace(&self, _: &Offering) -> Result<Workspace, WorkerFailure> {
        Ok(Workspace {
            rule_names: &[],
            root_rule_names: &[],
            refuse_links_into: self.private.iter().cloned().collect(),
        })
    }
    fn invoke(&mut self, req: Request<'_>) -> Result<Response, Failure> {
        let cache = req.workdir.join("cache");
        fs::create_dir(&cache).unwrap();
        fs::write(cache.join("module"), "x").unwrap();
        fs::set_permissions(&cache, fs::Permissions::from_mode(0o555)).unwrap();
        if let Some(private) = &self.private {
            std::os::unix::fs::symlink(private, req.workdir.join("shortcut")).unwrap();
        }
        if self.stuck {
            let all = req.workdir.parent().unwrap();
            fs::set_permissions(all, fs::Permissions::from_mode(0o500)).unwrap();
        }
        Ok(Response {
            message: json!({"status":"done","claims":{
                "done":"notes","remaining":"","caution":"","ruled_out":[]
            }})
            .to_string(),
            usage: Usage::default(),
            files_read: Default::default(),
        })
    }
}

#[test]
fn a_folder_with_a_read_only_directory_is_removed_now_or_by_a_later_sweep() {
    let private = tempfile::tempdir().unwrap();
    let linked = Some(private.path().canonicalize().unwrap());
    for (private, stuck, swept) in [(None, false, 0), (linked, false, 1), (None, true, 1)] {
        let mut f = fixture("");
        let root = tempfile::tempdir().unwrap();
        let mut worker = CliWorker {
            worktrees: root.path().to_owned(),
            adapter: Sealing { private, stuck },
        };
        f.checker.results = [CheckResult::Fail("red".into())].into();
        tick(&mut f, &mut worker);
        let a = f.recovered_attempt();
        let folder = root.path().join(&a.id);
        assert_eq!(folder.exists(), swept == 1);
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let mut engine = Engine::new(
            &mut f.conn,
            "R1",
            &f.git,
            &f.offerings,
            Ports {
                worker: &mut worker,
                checker: &mut f.checker,
                judge: &mut f.judge,
                clock: &Fixed,
            },
        );
        assert_eq!(engine.sweep_kept_worktrees(true).unwrap(), swept);
        assert!(!folder.exists());
    }
    assert!(private.path().is_dir());
}

#[test]
fn reclaim_ignores_paths_from_the_store_and_retries_inaccessible_directories() {
    let mut f = fixture("");
    let root = tempfile::tempdir().unwrap();
    let private = tempfile::tempdir().unwrap();
    let mut worker = CliWorker {
        worktrees: root.path().to_owned(),
        adapter: Resume {
            private: private.path().to_owned(),
            refuse: true,
        },
    };
    tick(&mut f, &mut worker);
    let a = f.recovered_attempt();
    let retained = root.path().join(&a.id);
    let saved = root.path().join("saved");
    fs::rename(&retained, &saved).unwrap();
    std::os::unix::fs::symlink(&saved, &retained).unwrap();
    let key = "attempts:kept_worktrees";
    let mut records = read::kv_get(&f.conn, key).unwrap().unwrap();
    records["../saved"] = json!({"card":CARD, "at":0});
    records[saved.to_str().unwrap()] = json!({"card":CARD, "at":0});
    records[&a.id]["path"] = json!(private.path());
    orch_store::write(&mut f.conn, |tx| {
        orch_store::write::kv_set(tx, key, &records, Fixed.now())
    })
    .unwrap();
    let mut engine = Engine::new(
        &mut f.conn,
        "R1",
        &f.git,
        &f.offerings,
        Ports {
            worker: &mut worker,
            checker: &mut f.checker,
            judge: &mut f.judge,
            clock: &Fixed,
        },
    );
    assert_eq!(engine.sweep_kept_worktrees(true).unwrap(), 2);
    assert!(saved.join("notes.txt").is_file());
    assert!(read::kv_get(engine.connection(), key).unwrap().unwrap()[&a.id].is_object());
    fs::remove_file(&retained).unwrap();
    fs::rename(&saved, &retained).unwrap();
    assert_eq!(engine.sweep_kept_worktrees(true).unwrap(), 1);
    assert!(!retained.exists());
    assert!(private.path().is_dir());
}

#[test]
fn a_resume_starts_from_the_draft_and_restores_protected_paths() {
    let mut f = fixture("");
    let root = tempfile::tempdir().unwrap();
    let draft_dir = f._dir.path().join("base");
    fs::write(draft_dir.join("notes.txt"), "draft").unwrap();
    fs::write(draft_dir.join("conftest.py"), "# discard").unwrap();
    let seed = f.git.collect_tree(&draft_dir, &Default::default()).unwrap();
    f.worker.results.push_back(blocked(Some(seed)));
    f.checker.results = [CheckResult::Fail("red".into()), CheckResult::Pass].into();
    f.engine().tick().unwrap();
    f.engine().unhold(CARD, false, None).unwrap();
    let mut worker = CliWorker {
        worktrees: root.path().to_owned(),
        adapter: Resume {
            private: f._dir.path().to_owned(),
            refuse: false,
        },
    };
    tick(&mut f, &mut worker);
    let a = read::get_attempt(&f.conn, "A2").unwrap().unwrap();
    assert_eq!(a.start_tree, f.base);
    assert_eq!(a.outcome.as_deref(), Some("succeeded"));
    let files = f.git.ls_tree(a.result_tree.as_deref().unwrap()).unwrap();
    assert!(!files.contains_key(OsStr::new("conftest.py")));
    assert!(files.contains_key(OsStr::new("AGENTS.md")));
    assert_eq!(f.state(CARD), "judging");
}

#[test]
fn retry_after_main_moves_keeps_feedback_even_without_a_seed() {
    struct Feedback;
    impl Worker for Feedback {
        fn run(&mut self, job: Work<'_>) -> WorkResult {
            assert!(job.seed_tree.is_none());
            let h = job.handoff.unwrap();
            assert_eq!(h["blocked_reason"], "needs input");
            assert_eq!(h["check_report"], "the test failed");
            assert!(h["head_sha"].is_string());
            assert_eq!(h["last_outcome"]["reason"], "blocked: needs input");
            blocked(None)
        }
    }
    let mut f = Fixture::new(false);
    f.worker.results.push_back(blocked(Some(f.changed.clone())));
    f.checker
        .results
        .push_back(CheckResult::Fail("the test failed".into()));
    run_to_hold(&mut f.engine());
    f.engine().unhold(CARD, false, None).unwrap();
    let other = one_file(&f.git, "other.txt", b"new main");
    f.git.set_ref(MAIN, &f.next_commit(&other)).unwrap();
    let mut feedback = Feedback;
    let mut engine = Engine::new(
        &mut f.conn,
        "R1",
        &f.git,
        &f.offerings,
        Ports {
            worker: &mut feedback,
            checker: &mut f.checker,
            judge: &mut f.judge,
            clock: &Fixed,
        },
    );
    run_to_hold(&mut engine);
    assert_eq!(
        read::list_attempts_for_card(engine.connection(), CARD)
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn merge_conflict_returns_the_reviewed_diff_for_rework_without_a_strike() {
    let mut f = Fixture::new(false);
    let other = one_file(&f.git, "notes.txt", b"other change\n");
    f.judge.concurrent_main = Some(f.next_commit(&other));
    f.worker.results.push_back(f.success());
    f.judge.results.push_back(pass());
    f.checker.results.push_back(CheckResult::Pass);
    let mut e = f.engine();
    for _ in 0..5 {
        if work::get_merge(e.connection(), "M1")
            .unwrap()
            .is_some_and(|m| m.status == "conflict")
        {
            break;
        }
        assert!(e.tick().unwrap());
    }
    let key = format!("card:{CARD}:handoff");
    let h = read::kv_get(e.connection(), &key).unwrap().unwrap();
    assert_eq!(h["last_outcome"]["outcome"], "merge_conflict");
    let facts = &h["merge_conflict"];
    assert_eq!(facts["paths"], json!(["notes.txt"]));
    assert_eq!(facts["judged_tree"], f.changed);
    let diff = facts["diff"].as_str().unwrap();
    assert!(diff.contains("+draft"));
    assert!(!diff.contains("other change"));
    assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
    assert_eq!(f.state(CARD), "ready");
}
