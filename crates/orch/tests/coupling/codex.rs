//! The selected executable is always the synthetic fixture, including the login probe.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::hash::{BuildHasher, RandomState};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use orch::codex::Codex;
use orch::workers::group::Group;
use orch_engine::gitops::{Canonical, CollectOpts, Git, GitOptions, Run, WIP_PREFIX};
use orch_engine::manager::cli::{Adapter, CliWorker, Failure, Request, Response, Usage, Workspace};
use orch_engine::manager::ports::{Work, WorkResult, Worker, WorkerFailure};
use orch_engine::manager::turn::Watch;
use orch_engine::manager::worker_status::parse_worker_status;
use orch_engine::mergeq::MAIN_REF;
use orch_engine::model::{Card, CardKind, CardSpec, CardState};
use orch_engine::router::Offering;
use orch_engine::uxview::peek::harness_event::EventBody;

use super::ending;

const RULES: [&str; 3] = ["AGENTS.md", "nested/AgEntS.md", ".codex/config.toml"];

pub(super) struct Scratch(pub(super) PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(super) fn private_dir(path: PathBuf) -> PathBuf {
    fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
    path.canonicalize().unwrap()
}

pub(super) fn compile_fake(root: &Path, fixture: &str) -> PathBuf {
    let exe = root.join("fake-cli");
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join(fixture);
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

pub(super) fn repository(root: &Path) -> (Canonical, String, String) {
    let git = Git::new(&root.join("global"), GitOptions::default()).unwrap();
    let repo = Canonical::new(git, &root.join("canonical.git"));
    repo.run(
        &["init", "--bare", "--initial-branch=main", "--template="],
        Run::default(),
    )
    .unwrap();
    let source = root.join("source");
    for rule in RULES {
        let file = source.join(rule);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, "preserve\n").unwrap();
    }
    let tree = repo.collect_tree(&source, &CollectOpts::default()).unwrap();
    let base = repo.commit_for_tree(&tree, None).unwrap();
    repo.set_ref(MAIN_REF, &base).unwrap();
    (repo, base, tree)
}

// Observe the request and response at the adapter boundary. The worker consumes
// the original response and independently produces its private Collected result.
struct Observe(Codex, Arc<Group>);

impl Adapter for Observe {
    fn workspace(&self, offering: &Offering) -> Result<Workspace, WorkerFailure> {
        self.0.workspace(offering)
    }

    fn watch(&mut self, watch: &Arc<Watch>) {
        self.1.watch(watch);
    }

    fn invoke(&mut self, req: Request<'_>) -> Result<Response, Failure> {
        for rule in RULES {
            assert!(!req.workdir.join(rule).exists());
        }
        let blocked = req.prompt.contains("FAKE_BLOCK");
        let response = self.0.invoke(req)?;
        let report = parse_worker_status(&response.message.as_str().into()).unwrap();
        assert_eq!(report.status, if blocked { "blocked" } else { "done" });
        assert_eq!(
            report.blocked_reason.as_deref(),
            blocked.then_some("missing_env")
        );
        assert_eq!(
            response.usage,
            Usage {
                input: 240,
                cache_read: 100,
                output: 25,
                ..Usage::default()
            }
        );
        Ok(response)
    }
}

#[test]
fn codex_worker_snapshots_only_completed_turns() {
    crate::keep_deadlines();
    let id = RandomState::new().hash_one(());
    let root = Scratch(private_dir(
        std::env::temp_dir().join(format!("orch-coupling-{id:016x}")),
    ));
    let exe = compile_fake(&root.0, "../orch-engine/tests/fixtures/fake_codex.rs");
    let (git, base, start) = repository(&root.0);
    let original = git.ls_tree(&start).unwrap();
    assert_eq!(original.len(), RULES.len());
    let seats = ["first", "second"].map(|name| private_dir(root.0.join(name)));
    let offering = Offering {
        id: Offering::make_id("codex", "codex_chatgpt", "writer", Some("high")),
        harness: "codex".into(),
        route: "codex_chatgpt".into(),
        model_alias: "writer".into(),
        model: "test-model".into(),
        effort: Some("high".into()),
        model_vendor: "openai".into(),
        limit_owner: "openai:subscription".into(),
    };
    let group = Arc::new(Group::default());
    let adapter = Codex::new(&exe, &offering, &seats)
        .unwrap()
        .with_group(Arc::clone(&group));
    let [first, second] = seats.each_ref().map(|p| File::open(p).unwrap());
    first.try_lock().unwrap();
    assert_eq!(adapter.has_free_home(), Ok(true));
    // A second process can take the last seat after the admission probe.
    second.try_lock().unwrap();
    assert_eq!(adapter.has_free_home(), Ok(false));

    let mut worker = CliWorker {
        adapter: Observe(adapter, Arc::clone(&group)),
        worktrees: private_dir(root.0.join("worktrees")),
    };
    let run = |worker: &mut CliWorker<Observe>, attempt_id: &str, mode: &str| {
        let mut spec = CardSpec::new(
            "notes",
            CardKind::Chore,
            "Notes",
            &format!("Write notes.txt {mode}"),
        );
        spec.owns_paths.push("notes.txt".into());
        let card = Card::new("C00001", "G1", "R1", "L1", spec, CardState::Running);
        let result = worker.run(Work {
            git: &git,
            card: &card,
            cards: std::slice::from_ref(&card),
            goal_prompt: "Document the work",
            full_test: None,
            mocks: &[],
            handoff: None,
            skills: "",
            decisions: &[],
            review: &[],
            test_after_build: false,
            on_base: orch_contract::BasePolarity::MustFail,
            attempt_id,
            offering: &offering,
            effort: offering.effort.as_deref(),
            base_sha: &base,
            start_tree: &start,
            seed_tree: None,
            stop: None,
            scope: None,
        });
        // A1 finds no seat and A9 no login, so neither turn began.
        ending(result, !["A1", "A9"].contains(&attempt_id))
    };

    assert!(matches!(
        run(&mut worker, "A1", ""),
        WorkResult::Infra(WorkerFailure::Transient)
    ));
    // No seat, no spawn: nothing settles the admission gate yet.
    assert!(!group.take_initialized());
    second.unlock().unwrap();
    for (attempt, mode, notes) in [
        ("A2", "", Some("done\n")),
        ("A3", "FAKE_BLOCK", Some("blocked\n")),
        ("A4", "FAKE_NO_CHANGE", None),
        ("A10", "FAKE_CHECK", Some("done\n")),
    ] {
        let _ = group.outbox().take();
        assert!(
            matches!(run(&mut worker, attempt, mode), WorkResult::Collected(_)),
            "{attempt}"
        );
        // Every line the worker printed is there for its card's activity and log.
        let heard = group.outbox().take();
        let kinds: Vec<_> = heard
            .iter()
            .map(|o| serde_json::from_str::<serde_json::Value>(&o.line).unwrap())
            .map(|line| line["type"].as_str().unwrap().to_owned())
            .collect();
        // The worker checked its paths twice: a file that is not its own ends the first with 1,
        // which does not fail the turn.
        let checks = if mode == "FAKE_CHECK" { 2 } else { 0 };
        let mut told = vec!["thread.started", "turn.started"];
        told.extend(["item.started", "item.completed"].repeat(checks));
        told.extend(["item.completed", "turn.completed"]);
        assert_eq!(kinds, told, "{attempt}");
        let events = heard.iter().flat_map(|o| &o.events);
        let failed: Vec<_> = events
            .filter_map(|e| match &e.body {
                EventBody::ToolResult(result) => Some(result.is_error),
                _ => None,
            })
            .collect();
        assert_eq!(failed, [true, false][..checks], "{attempt}");
        assert!(
            heard
                .iter()
                .flat_map(|o| &o.events)
                .any(|e| matches!(e.body, EventBody::Text(_))),
            "{attempt}"
        );
        let mut entries = git.ls_tree(&format!("{WIP_PREFIX}{attempt}")).unwrap();
        let note = entries.remove(OsStr::new("notes.txt"));
        assert_eq!(
            note.map(|e| e.oid),
            notes.map(|s| git.blob_id(s.as_bytes()).unwrap())
        );
        assert_eq!(entries, original);
    }
    // Codex has no init check here: its spawn settled the gate, once.
    assert!(group.take_initialized());
    assert!(!group.take_initialized());
    assert!(matches!(
        run(&mut worker, "A5", "FAKE_LOGIN_REQUIRED"),
        WorkResult::Infra(WorkerFailure::LoginRequired)
    ));
    // A turn refused after it reported usage (#142) is the same drift, with no snapshot.
    assert!(matches!(
        run(&mut worker, "A6", "FAKE_NO_CONTEXT"),
        WorkResult::Infra(WorkerFailure::Drift)
    ));
    for attempt in ["A1", "A5", "A6"] {
        assert!(
            git.ref_value(&format!("{WIP_PREFIX}{attempt}"))
                .unwrap()
                .is_none()
        );
    }
    // One home without a login leaves the turn to the other, and the route stays on. Only when
    // none has one is the login of the route lost.
    first.unlock().unwrap();
    let logged_out = seats.each_ref().map(|p| p.join("logged-out"));
    fs::write(&logged_out[0], "").unwrap();
    worker.adapter.0 = Codex::new(&exe, &offering, &seats)
        .unwrap()
        .with_group(Arc::clone(&group))
        .try_reserve_home()
        .unwrap()
        .unwrap();
    assert!(matches!(
        run(&mut worker, "A8", ""),
        WorkResult::Collected(_)
    ));
    fs::write(&logged_out[1], "").unwrap();
    assert!(matches!(
        run(&mut worker, "A9", ""),
        WorkResult::Infra(WorkerFailure::LoginRequired)
    ));
    for file in logged_out {
        fs::remove_file(file).unwrap();
    }
    first.try_lock().unwrap();
    // A turn that fails the same way again and again is ended by the rule, with its draft
    // kept (§7.3, §10). Its group is stopped, so it is the last turn here.
    let looped = run(&mut worker, "A7", "FAKE_LOOP");
    assert!(
        matches!(&looped, WorkResult::Failed(why) if why.starts_with("stopped as a loop: the same error ")),
        "{looped:?}"
    );
    let draft = git.ls_tree(&format!("{WIP_PREFIX}A7")).unwrap();
    assert_eq!(
        draft[OsStr::new("notes.txt")].oid,
        git.blob_id(b"draft\n").unwrap()
    );
    assert_eq!(worker.adapter.0.has_free_home(), Ok(true));
    first.unlock().unwrap();
    assert_eq!(fs::read_dir(worker.worktrees).unwrap().count(), 0);
    assert_eq!(git.rev_parse(MAIN_REF).unwrap(), base);
}

#[test]
fn codex_reviews_only_the_archived_tree_and_drops_stale_details() {
    use orch::verifier::Verifier;
    use orch_contract::VerdictValue;
    use orch_engine::manager::ports::{LiveJudge, Review, Verdict};
    use std::os::unix::fs::symlink;

    crate::keep_deadlines();
    let id = RandomState::new().hash_one(());
    let root = Scratch(private_dir(
        std::env::temp_dir().join(format!("orch-review-{id:016x}")),
    ));
    let exe = compile_fake(&root.0, "tests/coupling/fake_verifier.rs");
    let (git, base, start) = repository(&root.0);
    let source = root.0.join("source");
    fs::write(source.join("notes.txt"), "new notes\n").unwrap();
    symlink("notes.txt", source.join("shortcut")).unwrap();
    let tree = git.collect_tree(&source, &CollectOpts::default()).unwrap();
    let diff = git.diff_text::<&str>(&start, &tree, &[]).unwrap();
    let offering = Offering {
        id: Offering::make_id("codex", "codex_chatgpt", "critic", Some("high")),
        harness: "codex".into(),
        route: "codex_chatgpt".into(),
        model_alias: "critic".into(),
        model: "test-critic".into(),
        effort: Some("high".into()),
        model_vendor: "openai".into(),
        limit_owner: "openai:subscription".into(),
    };
    let seats = ["first", "second"].map(|name| private_dir(root.0.join(name)));
    let mut judge = Verifier::new(&exe, &seats);
    let [first, second] = seats.each_ref().map(|p| File::open(p).unwrap());
    first.try_lock().unwrap();
    second.try_lock().unwrap();
    let card = Card::new(
        "C1",
        "G1",
        "R1",
        "hidden-lineage",
        CardSpec::new("hidden-slug", CardKind::Chore, "Review", "Check notes"),
        CardState::Judging,
    );
    let job = || Review {
        git: &git,
        card: &card,
        goal_prompt: "Check notes",
        attempt_id: "hidden-attempt",
        offering: &offering,
        from_tree: &start,
        tree: &tree,
        diff: &diff,
        rubric: "Block a change that breaks the card.",
        acceptance_paths: &[],
        decisions: &[],
        fix: None,
    };
    assert_eq!(
        judge.try_judge(job(), "passed"),
        Err(WorkerFailure::Transient)
    );
    // No seat, so no review ran and nothing was spent.
    assert_eq!(judge.spend(), None);
    second.unlock().unwrap();
    // The usage the CLI reported, as disjoint counts: cached input is taken out of input,
    // and reasoning stays part of output. This CLI names no served model.
    let reported = Some(Usage {
        input: 100,
        cache_read: 20,
        output: 30,
        ..Usage::default()
    });
    assert_eq!(
        judge.try_judge(job(), "passed"),
        Ok(Verdict::new(VerdictValue::Pass, None))
    );
    assert_eq!(judge.details(), Default::default());
    assert_eq!(judge.spend(), reported);
    assert_eq!(
        judge.try_judge(job(), "passed FAIL_CASE"),
        Ok(Verdict::new(VerdictValue::Fail, None))
    );
    let (findings, repro) = judge.details();
    assert_eq!(findings[0]["path"], "notes.txt");
    assert_eq!(repro, ["assert False"]);
    // A PASS that lists a high finding is judged again (judge.py DN-08).
    let refused = judge.try_judge(job(), "passed INVALID").unwrap();
    assert_eq!(refused.value, VerdictValue::Error);
    assert_eq!(refused.problems[0].code, "judge_pass_with_high");
    assert_eq!(judge.details().0[0]["severity"], "high");
    // The CLI answered: the refused decision still spent its tokens for the ledger (§12).
    assert_eq!(judge.spend(), reported);
    // A CLI that started and failed without an answer gets one 0-token row, as judging.py
    // `_record_judge_run` writes for every started run; not the earlier run's usage.
    assert_eq!(
        judge.try_judge(job(), "passed SILENT"),
        Err(WorkerFailure::VerifierError)
    );
    assert_eq!(judge.details(), Default::default());
    assert_eq!(judge.spend(), Some(Usage::default()));
    // The process that keeps the deadline ran but could not start the CLI: no run, no row.
    assert_eq!(
        judge.try_judge(job(), "passed NOT_STARTED"),
        Err(WorkerFailure::NotStarted)
    );
    assert_eq!(judge.spend(), None);
    // A CLI that reports no usage is recorded as 0 tokens, as the reference records it
    // (judging.py `_record_judge_run`, `u.input_tokens if u else 0`): the ledger's token
    // columns are NOT NULL and cannot say "not reported".
    assert_eq!(
        judge.try_judge(job(), "passed NO_USAGE"),
        Ok(Verdict::new(VerdictValue::Pass, None))
    );
    assert_eq!(judge.spend(), Some(Usage::default()));
    // Team B's #142 cases for a refused run. A rollout without turn_context is refused only
    // at the end, after turn.completed was read, so the run's one row has the counts it
    // reported, as judge.py `run_judge` keeps `final.usage` for every started outcome.
    assert_eq!(
        judge.try_judge(job(), "passed NO_CONTEXT"),
        Err(WorkerFailure::Drift)
    );
    assert_eq!(judge.details(), Default::default());
    assert_eq!(judge.spend(), reported);
    // Its retry, refused the same way after a turn that reported nothing, has one 0-token
    // row of its own and not the earlier run's counts.
    assert_eq!(
        judge.try_judge(job(), "passed NO_CONTEXT NO_USAGE"),
        Err(WorkerFailure::Drift)
    );
    assert_eq!(judge.spend(), Some(Usage::default()));
    // Team B's #146 review: the ledger writes each count as an i64. The largest one it
    // holds is still the run's own row ...
    assert_eq!(
        judge.try_judge(job(), "passed NO_CONTEXT MAX_USAGE"),
        Err(WorkerFailure::Drift)
    );
    assert_eq!(
        judge.spend(),
        Some(Usage {
            input: i64::MAX.unsigned_abs(),
            output: 30,
            ..Usage::default()
        })
    );
    // ... and one past it is no measurement: the same refusal, and the started run's one
    // 0-token row instead of none.
    assert_eq!(
        judge.try_judge(job(), "passed NO_CONTEXT HUGE_USAGE"),
        Err(WorkerFailure::Drift)
    );
    assert_eq!(judge.details(), Default::default());
    assert_eq!(judge.spend(), Some(Usage::default()));
    // An answer with such counts is refused as drift, as one with cached input past input,
    // and has the same 0-token row rather than a verdict without one.
    assert_eq!(
        judge.try_judge(job(), "passed HUGE_USAGE"),
        Err(WorkerFailure::Drift)
    );
    assert_eq!(judge.details(), Default::default());
    assert_eq!(judge.spend(), Some(Usage::default()));
    // A later run with no seat reports nothing, not the earlier usage, which the engine
    // would otherwise write to the ledger a second time.
    second.try_lock().unwrap();
    assert_eq!(
        judge.try_judge(job(), "passed"),
        Err(WorkerFailure::Transient)
    );
    assert_eq!(judge.spend(), None);
    second.unlock().unwrap();
    // While the CLI runs its group is the manager's, so the human socket's peer check
    // refuses a peer in it (DESIGN.md §2.1); it leaves with the CLI.
    let groups = orch_engine::manager::resident::Groups::default();
    let mut counted = Verifier::new(&exe, &seats).with_groups(groups.clone());
    let (verdict, seen) =
        crate::watching_groups(&groups, || counted.try_judge(job(), "passed SLOW"));
    assert_eq!(verdict, Ok(Verdict::new(VerdictValue::Pass, None)));
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert!(seen.iter().all(|&g| g > 1), "{seen:?}");
    assert!(groups.current().is_empty());
    // A pending stop refuses the run before its CLI starts, so it has no row either.
    let state = orch_engine::state::StatePaths::new(private_dir(root.0.join("state")));
    fs::write(state.stop_request(), "").unwrap();
    let mut stopped = Verifier::new(&exe, &seats).with_stop(&state);
    assert_eq!(
        stopped.try_judge(job(), "passed"),
        Err(WorkerFailure::Transient)
    );
    assert_eq!(stopped.spend(), None);
    // The rollout names another model before the CLI prints anything. The adapter may see
    // it right after thread.started and stop the CLI before turn.completed, or only after
    // reading it (Team A's review of #142), so the one row has 0 tokens or the reported
    // counts. NO_CONTEXT above is the deterministic case.
    assert_eq!(
        judge.try_judge(job(), "passed DRIFT"),
        Err(WorkerFailure::Drift)
    );
    let spend = judge.spend();
    assert!(
        spend == Some(Usage::default()) || spend == reported,
        "{spend:?}"
    );
    // An offering this verifier cannot run is refused before launch: no row, and not the
    // earlier run's.
    let other = Offering {
        route: "codex_api".into(),
        ..offering.clone()
    };
    assert_eq!(
        judge.try_judge(
            Review {
                offering: &other,
                ..job()
            },
            "passed"
        ),
        Err(WorkerFailure::Drift)
    );
    assert_eq!(judge.spend(), None);
    assert_eq!(git.rev_parse(MAIN_REF).unwrap(), base);
    assert_eq!(
        fs::read_to_string(source.join("notes.txt")).unwrap(),
        "new notes\n"
    );
}

/// A control folder whose `[roles.plan]` names Codex is applied, and Codex answers the planning
/// call with the JSON of its schema (DESIGN.md §4.1, §25.1, §25.4).
#[test]
fn a_codex_plan_offering_is_applied_and_plans() {
    use orch_engine::manager::apply;
    let id = RandomState::new().hash_one(());
    let root = Scratch(private_dir(
        std::env::temp_dir().join(format!("orch-coupling-{id:016x}")),
    ));
    let mut db = orch_store::open(root.0.join("orch.db")).unwrap();
    orch_store::migrate(&mut db).unwrap();
    let claude =
        "{ harness = 'claude', route = 'claude_plan', model = 'default', effort = 'high' }";
    let codex = "{ harness = 'codex', route = 'codex_chatgpt', model = 'writer', effort = 'high' }";
    let judge =
        "{ harness = 'claude', route = 'claude_plan', model = 'alt_tier', effort = 'high' }";
    let control = |name: &str, planner: &str| {
        let dir = private_dir(root.0.join(name));
        fs::create_dir(dir.join("rubrics")).unwrap();
        let routes: String = ["plan", "test", "build", "verify", "chore"]
            .iter()
            .map(|role| {
                let offering = match *role {
                    "plan" => planner,
                    "verify" => judge,
                    _ => claude,
                };
                format!("[roles.{role}]\nofferings = [{offering}]\n")
            })
            .collect();
        let aliases = "[harness.claude.default]\nmodel = 'opus'\nvendor = 'anthropic'\n\
                       [harness.claude.alt_tier]\nmodel = 'sonnet'\nvendor = 'anthropic'\n\
                       [harness.codex.writer]\nmodel = 'test-model'\nvendor = 'openai'\n";
        for (file, text) in [
            ("routes.toml", routes.as_str()),
            ("aliases.toml", aliases),
            ("hosts.toml", "[hosts.mac]\nkind = 'mac'\n"),
            ("policy.toml", ""),
            ("rubrics/default.md", "x\n"),
        ] {
            fs::write(dir.join(file), text).unwrap();
        }
        dir
    };
    let take = |db: &mut orch_store::Connection, dir: &Path| {
        let plan = apply::plan(db, dir).ok()?;
        apply::apply(db, dir, &plan.hash, 1.0).ok()
    };
    // The same folder with Claude planning is taken: only the planner differs below.
    assert!(take(&mut db, &control("claude", claude)).is_some());
    assert!(take(&mut db, &control("codex", codex)).is_some());
    let exe = compile_fake(&root.0, "../orch-engine/tests/fixtures/fake_codex.rs");
    let seats = [private_dir(root.0.join("first"))];
    // The offering as apply recorded it.
    let offering = db
        .query_row(
            "SELECT id, harness, route, model_alias, model, effort, model_vendor, limit_owner \
             FROM offerings WHERE harness = 'codex' AND in_config = 1",
            [],
            |r| {
                Ok(Offering {
                    id: r.get(0)?,
                    harness: r.get(1)?,
                    route: r.get(2)?,
                    model_alias: r.get(3)?,
                    model: r.get(4)?,
                    effort: r.get(5)?,
                    model_vendor: r.get(6)?,
                    limit_owner: r.get(7)?,
                })
            },
        )
        .unwrap();
    let mut adapter = Codex::new(&exe, &offering, &seats)
        .unwrap()
        .try_reserve_home()
        .unwrap()
        .unwrap();
    adapter.workspace(&offering).unwrap();
    let workdir = private_dir(root.0.join("plan"));
    let reply = adapter.invoke_plan(
        Request {
            workdir: &workdir,
            offering: &offering,
            effort: offering.effort.as_deref(),
            prompt: "Plan the goal",
            write_deny: &[],
            project: &Default::default(),
            timeout: std::time::Duration::from_secs(30),
        },
        r#"{"type":"object"}"#,
    );
    let Ok(reply) = reply else {
        panic!("Codex refused the planning call");
    };
    assert_eq!(reply.message, r#"{"type":"object"}"#);
    assert_eq!((reply.usage.input, reply.usage.output), (240, 25));
}
