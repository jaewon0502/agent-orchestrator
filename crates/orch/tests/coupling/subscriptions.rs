//! Both subscription paths use real pins, process supervision and git snapshots.
//! Bind only synthetic accounts and slot counts. No live detection or DB lookup.

use super::codex::{Scratch, compile_fake, private_dir, repository};
use super::ending;
use WorkerFailure::{
    AgyQuotaLeft, Drift, LimitReached, LimitUntil, LoginRequired, SensitiveOutput, Transient,
    VerifierError, WrongVersion,
};
use orch::verifier::ManagedJudge;
use orch::workers::group::Group;
use orch::workers::{BindingResult, Bindings, Bound, agy_with, claude_with};
use orch_contract::VerdictValue;
use orch_engine::gitops::{CollectOpts, WIP_PREFIX};
use orch_engine::manager::cli::{Adapter, CliWorker, Failure, Request, Response, Usage, Workspace};
use orch_engine::manager::pinned;
use orch_engine::manager::ports::{
    LiveJudge, Review, Verdict, Work, WorkResult, Worker, WorkerFailure,
};
use orch_engine::manager::turn::Watch;
use orch_engine::manager::worker_status::parse_worker_status;
use orch_engine::mergeq::MAIN_REF;
use orch_engine::model::{Card, CardKind, CardSpec, CardState};
use orch_engine::router::Offering;
use orch_engine::state::StatePaths;
use std::cell::RefCell;
use std::ffi::OsStr;
use std::fs;
use std::hash::{BuildHasher, RandomState};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

/// `inside` is the folder of the executable below its version, as in an app bundle.
fn install(paths: &StatePaths, harness: &str, version: &str, inside: &str) -> PathBuf {
    let cli = private_dir(paths.root.join("cli"));
    let directory = private_dir(cli.join(harness));
    let bin = inside
        .split_terminator('/')
        .fold(private_dir(directory.join(version)), |at, part| {
            private_dir(at.join(part))
        });
    let exe = compile_fake(&bin, "tests/coupling/subscription_fixture.rs");
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
    let stat = exe.metadata().unwrap();
    let modified = stat.mtime() * 1_000_000_000 + stat.mtime_nsec();
    // Use the platform checksum command so the fixture is independent of
    // the resolver's own hash implementation.
    #[cfg(target_os = "macos")]
    let result = Command::new("shasum")
        .args(["-a", "256"])
        .arg(&exe)
        .output()
        .unwrap();
    #[cfg(not(target_os = "macos"))]
    let result = Command::new("sha256sum").arg(&exe).output().unwrap();
    assert!(result.status.success());
    let output = String::from_utf8(result.stdout).unwrap();
    let hash = output.split_whitespace().next().unwrap();
    let state = format!(
        r#"{{"v":1,"harness":"{harness}","current":"{version}","versions":{{"{version}":{{"how":"auto_free_check","promoted_at":"2026-12-24T00:00:00Z","mode":"copy","exe":{exe:?},"size":{},"mtime_ns":{modified},"sha256":"sha256:{hash}"}}}}}}"#,
        stat.len()
    );
    let pin = directory.join("state.json");
    fs::write(&pin, state).unwrap();
    fs::set_permissions(pin, fs::Permissions::from_mode(0o600)).unwrap();
    exe
}

fn observe(root: &Path, harness: &str, card: &str, workdir: &Path, pid: u32) -> Option<()> {
    assert!(matches!(harness, "claude" | "agy") && pid > 0);
    assert_eq!(card, "C1");
    assert!(
        ["work", "worktrees"]
            .iter()
            .any(|d| workdir.starts_with(root.join(d)))
    );
    fs::write(root.join("observed"), harness).unwrap();
    Some(())
}

thread_local! {
    // The group `bind` last attached, for checks after a managed judge's run.
    static BOUND: RefCell<Option<Arc<Group>>> = const { RefCell::new(None) };
}

// The managed factories' wiring past the login: a synthetic account, two
// agy seats and this observer stand in for HOME, the applied policy and the
// live registration.
fn bind(paths: &StatePaths, card: &str, offering: &Offering, group: &Arc<Group>) -> BindingResult {
    BOUND.set(Some(Arc::clone(group)));
    let account = paths.root.join("account");
    if offering.harness == "claude" {
        claude_with(paths, card, offering, group, &account, observe)
    } else {
        agy_with(paths, card, offering, group, 2, &account, observe)
    }
}

struct Observe(Bound);

impl Adapter for Observe {
    fn workspace(&self, offering: &Offering) -> Result<Workspace, WorkerFailure> {
        self.0.workspace(offering)
    }

    fn watch(&mut self, watch: &Arc<Watch>) {
        self.0.watch(watch);
    }

    fn invoke(&mut self, request: Request<'_>) -> Result<Response, Failure> {
        let offering = request.offering;
        let blocked = request.prompt.contains("BLOCKED_CASE");
        let response = self.0.invoke(request)?;
        assert!(matches!(self.0.workspace(offering), Err(Drift)));
        // The turn's leader entered the group a stop or a shed ends.
        assert!(self.0.group().take_spawned().is_some());
        let status = parse_worker_status(&response.message.as_str().into()).unwrap();
        assert_eq!(status.status, if blocked { "blocked" } else { "done" });
        assert_eq!(
            status.blocked_reason.as_deref(),
            blocked.then_some("missing_env")
        );
        assert_eq!(
            response.usage,
            Usage {
                input: 100,
                output: 20,
                cache_read: 10,
                cache_write: 0,
                served_model: (offering.harness == "claude").then(|| offering.model.clone()),
                usd_micros: None,
                past_limit: None,
            }
        );
        Ok(response)
    }
}

fn google_admission(paths: &StatePaths, offering: &Offering) {
    let reserve = || bind(paths, "C1", offering, &Arc::default());
    assert!(matches!(reserve(), Err(LoginRequired)));
    let home = private_dir(private_dir(paths.root.join("agy-homes")).join("1"));
    let mode = paths.root.join("fixture-mode");
    fs::write(home.join("memory"), "old").unwrap();
    let seat = reserve().unwrap().unwrap();
    assert!(reserve().unwrap().is_none());
    // Admission takes a lease, but never starts the probe or prepares a home
    // on the manager's dispatch thread.
    assert!(home.join("memory").exists());
    drop(seat);
    let directory = private_dir(paths.root.join("preflight"));
    let invoke = || {
        let mut seat = reserve().unwrap().unwrap();
        seat.invoke(Request {
            workdir: &directory,
            offering,
            effort: offering.effort.as_deref(),
            prompt: "must not reach a worker",
            write_deny: &[],
            project: &Default::default(),
            timeout: std::time::Duration::from_secs(60),
        })
    };
    for (case, reason) in [
        ("signed-out", LoginRequired),
        ("empty", Transient),
        ("exhausted", LimitReached),
    ] {
        fs::write(&mode, case).unwrap();
        assert!(
            matches!(invoke(), Err(Failure::Infra(e)) if e == reason),
            "{case}"
        );
        assert!(!home.join("memory").exists());
    }
    fs::write(&mode, "ready").unwrap();
    let rules = home.join(".agents");
    fs::create_dir(&rules).unwrap();
    assert!(matches!(invoke(), Err(Failure::Infra(Drift))));
    fs::remove_dir(rules).unwrap();
    assert!(!paths.root.join("observed").exists());
}

fn exercise(harness: &str, version: &str, inside: &str, keychain: bool) {
    crate::keep_deadlines();
    let id = RandomState::new().hash_one(());
    let root = Scratch(private_dir(
        std::env::temp_dir().join(format!("orch-turn-{id:016x}")),
    ));
    let paths = StatePaths::new(private_dir(root.0.join("state")));
    let account = private_dir(paths.root.join("account"));
    private_dir(account.join(".claude"));
    if keychain {
        private_dir(private_dir(account.join("Library")).join("Keychains"));
    }
    let mode = paths.root.join("fixture-mode");
    fs::write(&mode, "ready").unwrap();
    let claude = harness == "claude";
    let (route, vendor) = if claude {
        ("claude_plan", "anthropic")
    } else {
        ("google_plan", "google")
    };
    let offering = Offering {
        id: Offering::make_id(harness, route, "writer", Some("high")),
        harness: harness.into(),
        route: route.into(),
        model_alias: "writer".into(),
        model: "test-model".into(),
        effort: Some("high".into()),
        model_vendor: vendor.into(),
        limit_owner: format!("{vendor}:subscription"),
    };
    let bindings = Bindings {
        claude: Some(bind),
        agy: Some(bind),
        codex: None,
    };
    let reserve = || bindings.bind(&paths, "C1", &offering);
    assert!(matches!(reserve(), Err(Transient)));
    let exe = install(&paths, harness, version, inside);
    let mut other = offering.clone();
    other.limit_owner = "other:subscription".into();
    assert!(matches!(
        bind(&paths, "C1", &other, &Arc::default()),
        Err(Drift)
    ));
    fs::write(paths.stop_request(), "").unwrap();
    assert!(reserve().unwrap().is_none());
    fs::remove_file(paths.stop_request()).unwrap();
    if !claude {
        google_admission(&paths, &offering);
    }

    let (git, base, start) = repository(&root.0);
    let worktrees = private_dir(paths.root.join("worktrees"));
    let last = RefCell::new(None::<Arc<Group>>);
    // Whether the last turn's group reported its init, and how often the turn
    // marked it: the group reports a mark once however often it was set.
    let delivered = || {
        let group = last.take().unwrap();
        let reported = group.take_initialized();
        assert!(!group.take_initialized());
        (reported, group.init_marks())
    };
    let worker = |attempt: &str, case: &str| {
        let mut spec = CardSpec::new(
            "hidden-slug",
            CardKind::Chore,
            "Notes",
            &format!("Write notes.txt {case}"),
        );
        spec.owns_paths.push("notes.txt".into());
        let card = Card::new("C1", "G1", "R1", "hidden-lineage", spec, CardState::Running);
        let bound = reserve().unwrap().unwrap();
        *last.borrow_mut() = Some(bound.group());
        let mut worker = CliWorker {
            adapter: Observe(bound),
            worktrees: worktrees.clone(),
        };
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
            attempt_id: attempt,
            offering: &offering,
            effort: offering.effort.as_deref(),
            base_sha: &base,
            start_tree: &start,
            seed_tree: None,
            stop: None,
            scope: None,
        });
        ending(result, true)
    };
    let wip = |attempt: &str| git.ref_value(&format!("{WIP_PREFIX}{attempt}")).unwrap();
    for (attempt, case) in [("A1", "DONE_CASE"), ("A2", "BLOCKED_CASE")] {
        let result = worker(attempt, case);
        assert!(
            matches!(result, WorkResult::Collected(_)),
            "{case}: {result:?}"
        );
        // The accepted init marked the group the factory attached, once,
        // though more events follow the init.
        assert_eq!(delivered(), (true, 1), "{case}");
        let mut files = git.ls_tree(&wip(attempt).unwrap()).unwrap();
        assert_eq!(
            files.remove(OsStr::new("notes.txt")).unwrap().oid,
            git.blob_id(b"new notes\n").unwrap()
        );
        assert_eq!(files, git.ls_tree(&start).unwrap());
        assert_eq!(
            fs::read_to_string(paths.root.join("observed")).unwrap(),
            harness
        );
    }
    for (attempt, case, reason) in [
        ("A3", "AUTH_FAILURE", LoginRequired),
        ("A4", "TAMPER", Drift),
    ] {
        assert_eq!(worker(attempt, case), WorkResult::Infra(reason), "{case}");
        assert!(wip(attempt).is_none());
    }
    // A refused init never settles the gate: the turn fails instead, and the
    // gate opens when it ends. A second init before any result fails the turn; the
    // first still settles it once.
    for (attempt, case, reason, settled) in [
        ("A5", "BAD_INIT", WrongVersion, false),
        ("A10", "DUPLICATE_INIT", Drift, true),
    ] {
        assert_eq!(worker(attempt, case), WorkResult::Infra(reason), "{case}");
        assert!(wip(attempt).is_none());
        assert_eq!(delivered(), (settled, u32::from(settled)), "{case}");
    }
    // The check that a Claude worker runs itself names what it may not change, as the one after
    // it would. The turn takes that back and ends well. An agy worker is not told of it.
    let checked = worker("A16", "SELF_CHECK_CASE");
    assert!(matches!(checked, WorkResult::Collected(_)), "{checked:?}");
    assert!(!paths.root.join("attempts/A16").exists());
    // A turn that repeats one call is ended by the rule, with its draft kept (§7.3).
    let looped = worker("A11", "LOOP_CASE");
    assert!(
        matches!(&looped, WorkResult::Failed(why) if why.starts_with("stopped as a loop: the same tool call ")),
        "{looped:?}"
    );
    let runaway = worker("A17", "RUNAWAY_CASE");
    assert!(
        matches!(&runaway, WorkResult::Failed(why) if why.starts_with("stopped as a runaway: more than ")),
        "{runaway:?}"
    );
    let draft = git.ls_tree(&wip("A11").unwrap()).unwrap();
    assert_eq!(
        draft[OsStr::new("notes.txt")].oid,
        git.blob_id(b"draft\n").unwrap()
    );
    if claude {
        // The end of a background command starts another turn after the first result. The init
        // of that turn settles nothing again, and its report and its files count.
        let went_on = worker("A14", "BACKGROUND_CASE");
        assert!(matches!(went_on, WorkResult::Collected(_)), "{went_on:?}");
        assert_eq!(delivered(), (true, 1));
        assert!(wip("A14").is_some());
        // A CLI that does not end by itself after its answer takes nothing from it.
        let killed = worker("A15", "KILLED_AFTER");
        assert!(matches!(killed, WorkResult::Collected(_)), "{killed:?}");
        let workdir = private_dir(paths.root.join("worktrees/limit"));
        let answered = Observe(reserve().unwrap().unwrap()).invoke(Request {
            workdir: &workdir,
            offering: &offering,
            effort: offering.effort.as_deref(),
            prompt: "Write notes.txt STAYS_AFTER",
            write_deny: &[],
            project: &Default::default(),
            timeout: std::time::Duration::from_secs(4),
        });
        assert!(answered.is_ok());
        fs::remove_dir_all(workdir).unwrap();
        // The rule for equal errors reads what Claude reported of each: three different ones
        // are no loop.
        let done = worker("A12", "OTHER_ERRORS_CASE");
        assert!(matches!(done, WorkResult::Collected(_)), "{done:?}");
        let looped = worker("A13", "SAME_ERRORS_CASE");
        assert!(
            matches!(&looped, WorkResult::Failed(why) if why.starts_with("stopped as a loop: the same error 3 times")),
            "{looped:?}"
        );
    }
    // The Claude fixture reports a reset one hour after its own clock.
    let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs() as i64;
    let quota = worker("A6", "QUOTA");
    assert!(
        if claude {
            matches!(quota, WorkResult::Infra(LimitUntil(t)) if (now + 3600..now + 3900).contains(&t))
        } else {
            quota == WorkResult::Infra(LimitReached)
        },
        "{quota:?}"
    );
    assert!(wip("A6").is_none());
    if !claude {
        fs::write(&mode, "ready").unwrap();
        assert_eq!(worker("A7", "THROTTLED"), WorkResult::Infra(AgyQuotaLeft));
        assert!(wip("A7").is_none());
        assert_eq!(
            worker("A8", "MAPPED_QUOTA"),
            WorkResult::Infra(LimitReached)
        );
        assert!(wip("A8").is_none());
        assert!(paths.root.join("catalog-probed").exists());
        // A signed-out first slot may be replaced under the same deadline.
        // The fixture requires a new probe and a lock on the second slot.
        let second = private_dir(paths.root.join("agy-homes/2"));
        fs::write(&mode, "fallback").unwrap();
        assert!(matches!(worker("A9", "FALLBACK"), WorkResult::Collected(_)));
        assert!(wip("A9").is_some());
        assert!(!second.join("memory").exists());
        assert!(paths.root.join("second-probed").exists());
        fs::write(&mode, "ready").unwrap();
    }
    assert_eq!(fs::read_dir(&worktrees).unwrap().count(), 0);

    // Judge the actual WIP tree. The fake rejects visible lineage, worker
    // claims, command access, unhidden rules or a writable snapshot.
    fs::remove_file(paths.root.join("observed")).unwrap();
    let tree = git.tree_of(&wip("A1").unwrap()).unwrap();
    let diff = git.diff_text::<&str>(&start, &tree, &[]).unwrap();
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
        goal_prompt: "Document the work",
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
    // Review as the manager does: ManagedJudge binds the offering and runs the
    // read-only turn under the stop watch.
    let judge = RefCell::new(ManagedJudge::with_bindings(
        &paths,
        Bindings {
            claude: Some(bind),
            agy: Some(bind),
            codex: None,
        },
    ));
    // The last run's usage for its ledger row and whether its init settled the gate.
    let last = RefCell::new((None, false));
    let review_of = |case: &str, tree: &str, diff: &[u8]| {
        let mut judge = judge.borrow_mut();
        let verdict = judge.try_judge(
            Review {
                tree,
                diff,
                ..job()
            },
            &format!("passed {case}"),
        );
        // The run's leader entered its own group, whose PID report is still there.
        let group = BOUND.take().unwrap();
        assert!(group.take_spawned().is_some(), "{case}");
        *last.borrow_mut() = (judge.spend(), group.take_initialized());
        verdict.map(|v| (v, judge.details()))
    };
    let review = |case: &str| review_of(case, &tree, &diff);
    let served_model = claude.then(|| offering.model.clone());
    // judging.py `_record_judge_run`: an answered run's row has the usage it
    // reported, PASS or FAIL.
    let answered = Some(Usage {
        input: 100,
        output: 20,
        cache_read: 10,
        cache_write: 0,
        served_model: served_model.clone(),
        usd_micros: None,
        past_limit: None,
    });
    assert_eq!(
        review(""),
        Ok((
            Verdict::new(VerdictValue::Pass, served_model.clone()),
            Default::default()
        ))
    );
    assert_eq!(last.take(), (answered.clone(), true));
    // While the review's CLI runs its group is the manager's, so the human socket's peer
    // check refuses a peer in it (DESIGN.md §2.1); it leaves with the CLI.
    let groups = orch_engine::manager::resident::Groups::default();
    let mut counted = ManagedJudge::with_bindings(
        &paths,
        Bindings {
            claude: Some(bind),
            agy: Some(bind),
            codex: None,
        },
    )
    .with_groups(groups.clone());
    let (verdict, seen) =
        crate::watching_groups(&groups, || counted.try_judge(job(), "passed SLOW"));
    assert!(verdict.is_ok_and(|v| v.value == VerdictValue::Pass));
    assert!(BOUND.take().is_some());
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert!(seen.iter().all(|&g| g > 1), "{seen:?}");
    assert!(groups.current().is_empty());
    let (verdict, (findings, tests)) = review("FAIL_CASE").unwrap();
    assert_eq!(verdict, Verdict::new(VerdictValue::Fail, served_model));
    assert_eq!(findings[0]["path"], "notes.txt");
    assert_eq!(tests, ["assert False"]);
    assert_eq!(last.take(), (answered.clone(), true));
    assert_eq!(review("OUTSIDE"), Err(Drift));
    assert_eq!(review("WRITER_TOOL"), Err(Drift));
    assert_eq!(review("PROSE_ONLY"), Err(VerifierError));
    for case in [
        "DUPLICATE_OBJECT",
        "DUPLICATE_STRING",
        "BAD_DENIALS",
        "BAD_STATUS",
    ] {
        assert_eq!(review(case), Err(Transient), "{case}");
    }
    // DN-26: a diff cut after notes.txt. The pass stands only when the
    // judge's turn reports a clean read of the cut file in its snapshot.
    let source = root.0.join("source");
    fs::write(source.join("notes.txt"), "new notes\n").unwrap();
    fs::write(source.join("zbig.txt"), "big line\n".repeat(20_000)).unwrap();
    let cut = git.collect_tree(&source, &CollectOpts::default()).unwrap();
    let cut_diff = git.diff_text::<&str>(&start, &cut, &[]).unwrap();
    let unread = |case: &str| {
        let (verdict, _) = review_of(case, &cut, &cut_diff).unwrap();
        assert_eq!(verdict.value, VerdictValue::Error, "{case}");
        let codes: Vec<_> = verdict.problems.iter().map(|p| p.code.as_str()).collect();
        assert_eq!(codes, ["judge_diff_unread"], "{case}");
    };
    unread("");
    // An empty call id names no call (judge.files_read, `if ev.id`).
    unread("CUT_READ_EMPTY_ID");
    let (verdict, _) = review_of("CUT_READ", &cut, &cut_diff).unwrap();
    assert_eq!(verdict.value, VerdictValue::Pass);
    assert_eq!(last.take(), (answered.clone(), true));
    if !claude {
        // agy's first step, index 0, is an id like any other.
        let (verdict, _) = review_of("CUT_READ_STEP0", &cut, &cut_diff).unwrap();
        assert_eq!(verdict.value, VerdictValue::Pass);
    }
    if claude {
        assert_eq!(review("WRONG_MODEL"), Err(Drift));
        // The refused answer still spent its tokens, under the model that served it.
        let served = Usage {
            served_model: Some("other".into()),
            ..answered.clone().unwrap()
        };
        assert_eq!(last.take(), (Some(served), true));
    }
    // A leader that entered and gave no answer, its init refused or never sent,
    // has one 0-token row, as the reference writes one for every spawned run
    // (`jr.started`); neither init settles the admission gate.
    for (case, reason) in [("BAD_INIT", WrongVersion), ("NO_INIT", Drift)] {
        assert_eq!(review(case), Err(reason), "{case}");
        assert_eq!(last.take(), (Some(Usage::default()), false), "{case}");
    }
    // Bound but refused before its leader spawned (a worker's WIP tree is not a
    // reviewable change): no row, and not the last run's 0-token one.
    let commit = wip("A1").unwrap();
    assert_eq!(
        judge.borrow_mut().try_judge(
            Review {
                tree: &commit,
                ..job()
            },
            "passed"
        ),
        Err(Drift)
    );
    let group = BOUND.take().unwrap();
    assert!(group.take_spawned().is_none());
    assert_eq!(judge.borrow().spend(), None);
    // A stop ends the running review (§11.2), which then has a 0-token row; the
    // fixture would answer PASS only after two minutes.
    let hanging = paths.root.join("hanging");
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let until = std::time::Instant::now() + std::time::Duration::from_secs(60);
            while !hanging.exists() {
                assert!(std::time::Instant::now() < until, "the review never ran");
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            fs::write(paths.stop_request(), "").unwrap();
        });
        assert_eq!(review("HANG"), Err(Transient));
    });
    assert_eq!(last.take().0, Some(Usage::default()));
    // With the stop pending, the next review never launches: no row, and not
    // the last run's.
    let mut stopped = judge.borrow_mut();
    assert_eq!(stopped.try_judge(job(), "passed"), Err(Transient));
    assert_eq!(stopped.spend(), None);
    assert!(BOUND.take().is_none());
    drop(stopped);
    fs::remove_file(paths.stop_request()).unwrap();
    if !claude {
        assert!(!paths.root.join("agy-homes/1/memory").exists());
    }
    assert!(!paths.root.join("observed").exists());
    assert_eq!(git.rev_parse(MAIN_REF).unwrap(), base);
    fs::write(exe, "changed").unwrap();
    assert!(matches!(reserve(), Err(Drift)));
}

#[test]
fn claude_managed_worker_and_blind_review() {
    exercise("claude", "2.1.337", "", false);
}

/// macOS keeps the login in the keychain and not in a file of the config directory.
#[test]
fn claude_with_its_login_in_the_keychain_works_and_reviews() {
    exercise("claude", "2.1.337", "", true);
}

/// A version above the tested ones is taken by its pin alone, so the turn must read the pin's
/// version and not the folder the executable is in.
#[test]
fn a_newer_claude_in_an_app_bundle_works_and_reviews() {
    exercise("claude", "2.1.353", "claude.app/Contents/MacOS", false);
}

#[test]
fn gemini_managed_worker_and_blind_review() {
    exercise("agy", "1.5.25", "", false);
}

#[test]
fn live_redaction_allows_example_tokens_and_blocks_registered_secrets() {
    use orch_adapter_claude::ClaudeAdapter;
    use orch_engine::manager::turn::{Login, Subscription};
    use orch_engine::redact::Redactor;

    crate::keep_deadlines();
    let id = RandomState::new().hash_one(());
    let root = Scratch(private_dir(
        std::env::temp_dir().join(format!("orch-redact-{id:016x}")),
    ));
    let paths = StatePaths::new(private_dir(root.0.join("state")));
    let account = private_dir(paths.root.join("account"));
    private_dir(account.join(".claude"));
    fs::write(paths.root.join("fixture-mode"), "ready").unwrap();
    install(&paths, "claude", "2.1.337", "");
    let workdir = private_dir(paths.root.join("work"));
    let offering = Offering {
        id: "claude.claude_plan.default.high".into(),
        harness: "claude".into(),
        route: "claude_plan".into(),
        model_alias: "default".into(),
        model: "test-model".into(),
        effort: Some("high".into()),
        model_vendor: "anthropic".into(),
        limit_owner: "anthropic:subscription".into(),
    };
    let invoke = |prompt: &str, live: Option<Redactor>| {
        let mut sub = Subscription::bind(
            &paths,
            "C1",
            &offering,
            ClaudeAdapter,
            &account,
            Login::Claude,
            observe,
        )
        .unwrap()
        .unwrap();
        // The copy it runs stays, also when another version is taken meanwhile (§4.7).
        let copy = pinned::resolve(&paths, &ClaudeAdapter).unwrap();
        let removal = fs::File::open(copy).unwrap().try_lock();
        assert!(matches!(removal, Err(fs::TryLockError::WouldBlock)));
        if let Some(redactor) = live {
            sub = sub.with_redactor(redactor);
        }
        sub.invoke(Request {
            workdir: &workdir,
            offering: &offering,
            effort: offering.effort.as_deref(),
            prompt,
            write_deny: &[],
            project: &Default::default(),
            timeout: std::time::Duration::from_secs(30),
        })
    };

    // Unregistered example tokens on stdout and stderr do not abort R1 or R0 turns.
    assert!(invoke("Write notes.txt EXAMPLE_TOKEN", None).is_ok());
    let live = || Redactor::new(["registered-secret-value-42"], []).unwrap();
    assert!(invoke("Write notes.txt EXAMPLE_TOKEN", Some(live())).is_ok());

    // Plain and JSON-escaped registered secrets on stdout/stderr abort R1 with SensitiveOutput.
    for case in ["LEAK_STDOUT", "LEAK_STDERR", "LEAK_JSON_ESCAPED"] {
        assert!(
            matches!(
                invoke(&format!("Write notes.txt {case}"), Some(live())),
                Err(Failure::Infra(SensitiveOutput))
            ),
            "R1 {case}"
        );
    }

    // R0 judge path: allow pattern-only example tokens, block plain and JSON-escaped registered secrets.
    let invoke_judge = |prompt: &str, live: Option<Redactor>| {
        let mut sub = Subscription::bind(
            &paths,
            "C1",
            &offering,
            ClaudeAdapter,
            &account,
            Login::Claude,
            observe,
        )
        .unwrap()
        .unwrap();
        if let Some(redactor) = live {
            sub = sub.with_redactor(redactor);
        }
        sub.invoke_verifier(Request {
            workdir: &workdir,
            offering: &offering,
            effort: offering.effort.as_deref(),
            prompt,
            write_deny: &[],
            project: &Default::default(),
            timeout: std::time::Duration::from_secs(30),
        })
    };
    fs::write(workdir.join("notes.txt"), "new notes\n").unwrap();
    fs::set_permissions(workdir.join("notes.txt"), fs::Permissions::from_mode(0o444)).unwrap();
    let judge_prompt =
        |extra: &str| format!("from=goal from=diff from=check_summary +new notes passed {extra}");
    assert!(invoke_judge(&judge_prompt("EXAMPLE_TOKEN"), Some(live())).is_ok());
    for case in ["LEAK_STDOUT", "LEAK_STDERR", "LEAK_JSON_ESCAPED"] {
        assert!(
            matches!(
                invoke_judge(&judge_prompt(case), Some(live())),
                Err(Failure::Infra(SensitiveOutput))
            ),
            "R0 {case}"
        );
    }
}

/// A turn in which agy asks for a login once it is interrupted.
const LOGIN_PROMPT: &str = "Write notes.txt SIGINT_AUTH_WAIT";

/// How an agy worker that got `prompt` ends when its time is up, with the fixture's quota in
/// `mode`, and the limits it told.
fn agy_turn(mode: &str, prompt: &str) -> (Option<Failure>, Vec<String>) {
    use orch_adapter_agy::{
        AgyAdapter, finish_home, prepare_home, quota_headroom, quota_windows, usage_auth_error,
        usage_ready,
    };
    use orch_engine::manager::live::Output;
    use orch_engine::manager::turn::{Google, Login, Subscription};

    crate::keep_deadlines();
    let id = RandomState::new().hash_one(());
    let root = Scratch(private_dir(
        std::env::temp_dir().join(format!("orch-agy-sigint-{id:016x}")),
    ));
    let paths = StatePaths::new(private_dir(root.0.join("state")));
    let account = private_dir(paths.root.join("account"));
    private_dir(private_dir(paths.root.join("agy-homes")).join("1"));
    install(&paths, "agy", "1.5.25", "");
    let workdir = private_dir(paths.root.join("work"));
    let offering = Offering {
        id: "agy.google_plan.default.high".into(),
        harness: "agy".into(),
        route: "google_plan".into(),
        model_alias: "default".into(),
        model: "test-model".into(),
        effort: Some("high".into()),
        model_vendor: "google".into(),
        limit_owner: "google:subscription".into(),
    };
    fs::write(paths.root.join("fixture-mode"), mode).unwrap();
    let heard: Arc<std::sync::Mutex<Vec<Output>>> = Arc::default();
    let told = Arc::clone(&heard);
    let mut sub = Subscription::bind(
        &paths,
        "C1",
        &offering,
        AgyAdapter,
        &account,
        Login::Google {
            homes: 1..=1,
            adapter: Google {
                prepare: prepare_home,
                finish: finish_home,
                usage_ready,
                usage_auth_error,
                quota_headroom,
                quota_windows,
            },
        },
        observe,
    )
    .unwrap()
    .unwrap()
    .with_output(move |output| told.lock().unwrap().push(output));
    let result = sub.invoke(Request {
        workdir: &workdir,
        offering: &offering,
        effort: offering.effort.as_deref(),
        prompt,
        write_deny: &[],
        project: &Default::default(),
        // Time for a busy machine to start the CLI and see its tool call.
        timeout: std::time::Duration::from_secs(4),
    });
    let limits: Vec<_> = heard
        .lock()
        .unwrap()
        .iter()
        .flat_map(|o| &o.events)
        .map(|e| format!("{:?}", e.body))
        .filter(|event| event.starts_with("RateLimit"))
        .collect();
    (result.err(), limits)
}

#[test]
fn what_agy_says_when_its_time_is_up_tells_the_reason_and_the_usage() {
    let (refused, limits) = agy_turn("ready", LOGIN_PROMPT);
    assert!(matches!(refused, Some(Failure::Infra(LoginRequired))));
    assert!(limits.is_empty());
    let (cut, _) = agy_turn("ready", "Write notes.txt SIGINT_RESULT");
    let Some(Failure::Spent(cut, usage)) = cut else {
        panic!("the usage of an interrupted turn is lost");
    };
    assert!(matches!(*cut, Failure::Task));
    assert_eq!((usage.input, usage.output), (10112, 195));
}

/// What the login check read of the account's limits is told, and a used-up window of the
/// model's quota group stops the turn under its own name.
#[test]
fn agy_tells_its_limits_and_stops_at_a_used_up_window() {
    use orch_engine::manager::ports::ModelWindow;

    let (_, limits) = agy_turn("weekly-left", LOGIN_PROMPT);
    assert!(
        matches!(&limits[..], [told] if told.contains(r#"window: Some("weekly")"#)
            && told.contains("utilization: Some(0.0)")),
        "{limits:?}"
    );
    let (result, limits) = agy_turn("weekly-full", LOGIN_PROMPT);
    let window = ModelWindow::new("weekly_google").unwrap();
    assert!(
        matches!(result, Some(Failure::Infra(WorkerFailure::ModelLimit(w, None))) if w == window)
    );
    assert!(limits.is_empty());
    // The group names the model by its label, which only the catalog gives.
    let (result, _) = agy_turn("mapped", LOGIN_PROMPT);
    assert!(matches!(
        result,
        Some(Failure::Infra(WorkerFailure::LimitReached))
    ));
}
