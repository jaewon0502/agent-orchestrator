//! Drive real manager transitions while the test controls when each worker returns.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use orch_contract::{MessageKey, Scalar};
use orch_engine::admission::{
    H_WINDOW_S, MAC_PERIOD_S, MAX_WAIT_S, Mode, SHED_INTERVAL_S, STABLE_S, prior_peak,
};
use orch_engine::control::PAUSE_KV_KEY;
use orch_engine::criteria::{DoneCriterion, Expect};
use orch_engine::manager::claim::Claim;
use orch_engine::manager::cli::{CliWorker, Usage};
use orch_engine::manager::live::Output;
use orch_engine::manager::ports::Facts;
use orch_engine::manager::resident::{Completion, Pool, Resident, Step};
use orch_harness::event::{
    ErrorEvent, ErrorKind, ErrorSource, Event, EventBody, RateLimit, RateStatus,
};

use super::cli::{Straying, ledger};
use super::*;

#[derive(Default)]
struct Script {
    busy: Cell<bool>,
    /// The one card no seat takes.
    busy_card: RefCell<Option<String>>,
    bind_error: Cell<Option<WorkerFailure>>,
    binds: Cell<usize>,
    spawn_error: Cell<Option<WorkerFailure>>,
    starts: RefCell<Vec<Arc<Claim>>>,
    done: RefCell<VecDeque<Completion>>,
    samples: RefCell<Vec<(String, i64)>>,
    groups: RefCell<Vec<(String, i64)>>,
    cancelled: RefCell<Vec<String>>,
    heard: RefCell<Vec<(String, Output)>>,
    initialized: RefCell<Vec<String>>,
    stop_on_start: RefCell<Option<std::path::PathBuf>>,
    stop_on_join: RefCell<Option<std::path::PathBuf>>,
    /// What happens while the manager collects.
    on_join: RefCell<Option<Box<dyn FnOnce()>>>,
    /// The group each started worker reports at its start.
    start_group: Cell<Option<i64>>,
    /// Set by any thread: the newest worker ends, blocked.
    end_newest: Arc<AtomicBool>,
}

impl Pool for &Script {
    type Bound = (String, Offering);

    fn bind(
        &mut self,
        card: &str,
        offering: &Offering,
    ) -> Result<Option<Self::Bound>, WorkerFailure> {
        self.binds.set(self.binds.get() + 1);
        if let Some(error) = self.bind_error.take() {
            return Err(error);
        }
        let refused = self.busy.get() || self.busy_card.borrow().as_deref() == Some(card);
        Ok((!refused).then(|| (card.to_owned(), offering.clone())))
    }

    fn start(&mut self, bound: Self::Bound, claim: Arc<Claim>) -> Result<(), WorkerFailure> {
        let job = claim.work();
        assert_eq!(bound.0, job.card.id);
        assert_eq!(&bound.1, job.offering);
        if let Some(group) = self.start_group.get() {
            self.groups
                .borrow_mut()
                .push((job.attempt_id.to_owned(), group));
        }
        self.starts.borrow_mut().push(claim);
        if let Some(path) = self.stop_on_start.borrow_mut().take() {
            assert!(control::write_stop_file(&path, Fixed.now()).unwrap());
        }
        match self.spawn_error.take() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn try_join(&mut self) -> Option<Completion> {
        if self.end_newest.swap(false, Ordering::SeqCst) {
            self.finish(self.starts.borrow().len() - 1, blocked());
        }
        if let Some(happens) = self.on_join.take() {
            happens();
        }
        let done = self.done.borrow_mut().pop_front();
        if done.is_some()
            && let Some(path) = self.stop_on_join.borrow_mut().take()
        {
            assert!(control::write_stop_file(&path, Fixed.now()).unwrap());
        }
        done
    }

    fn measurements(&self) -> Vec<(String, i64)> {
        self.samples.borrow().clone()
    }

    fn spawned(&mut self) -> Vec<(String, i64)> {
        std::mem::take(&mut *self.groups.borrow_mut())
    }

    fn initialized(&mut self) -> Vec<String> {
        std::mem::take(&mut *self.initialized.borrow_mut())
    }

    fn heard(&mut self) -> Vec<(String, Output)> {
        std::mem::take(&mut *self.heard.borrow_mut())
    }

    fn cancel(&mut self, attempt_id: &str) {
        self.cancelled.borrow_mut().push(attempt_id.to_owned());
    }
}

impl Script {
    fn run(&self, index: usize, f: &Registered, action: Action) -> WorkResult {
        CliWorker {
            adapter: Fake {
                calls: &f.calls,
                action,
            },
            worktrees: f.paths.root.join("worktrees"),
        }
        .run(self.starts.borrow()[index].work())
    }

    fn completion(&self, index: usize, result: WorkResult) -> Completion {
        let starts = self.starts.borrow();
        let job = starts[index].work();
        Completion {
            card_id: job.card.id.clone(),
            attempt_id: job.attempt_id.into(),
            offering_id: job.offering.id.clone(),
            result,
        }
    }

    fn finish(&self, index: usize, result: WorkResult) {
        self.done
            .borrow_mut()
            .push_back(self.completion(index, result));
    }
}

fn blocked() -> WorkResult {
    WorkResult::Blocked {
        tree: None,
        reason: "missing_env".into(),
    }
}

fn row(f: &Registered, id: &str) -> read::CardRow {
    read::get_card(&f.conn, id).unwrap().unwrap()
}

/// The stored token counts of an attempt: NULL, not zero, when nothing was measured.
fn tokens(f: &Registered, attempt: &str) -> (Option<i64>, Option<i64>) {
    f.conn
        .query_row(
            "SELECT tokens_in, tokens_out FROM attempts WHERE id=?",
            [attempt],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
}

#[test]
fn resident_runs_red_pin_build_review_and_merge_without_named_commands() {
    use super::local_flow::{ReviewScript, TEST, pair};

    let Some(python) = pytest::python() else {
        return;
    };
    let f = pair();
    let initial = f.git.rev_parse(MAIN).unwrap();
    // core.py runs the setup phase every tick: an inherited instruction file
    // warns, and a finished goal compares the source repository (DN-06, DN-09).
    std::fs::create_dir_all(f.paths.root.join("tmp")).unwrap();
    std::fs::write(f.paths.root.join("tmp/AGENTS.md"), "inherited").unwrap();
    let source = f._dir.path().join("source.git");
    f.git
        .git
        .run(
            &[
                "clone",
                "-q",
                "--bare",
                "--no-hardlinks",
                "-b",
                "main",
                f.git.path.to_str().unwrap(),
                source.to_str().unwrap(),
            ],
            &Run::default(),
        )
        .unwrap();
    f.conn
        .execute(
            "UPDATE repos SET source_path=? WHERE id='R1'",
            [source.to_str().unwrap()],
        )
        .unwrap();
    for (key, value) in [("name", "홍길동"), ("email", "gildong@example.com")] {
        let key = format!("user.{key}");
        let args = ["-C", source.to_str().unwrap(), "config", &key, value];
        f.git.git.run(&args, &Run::default()).unwrap();
    }
    let pool = Script::default();
    let mut judge = ReviewScript {
        calls: 0,
        verdict: Some(true),
    };
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident.step(&mut judge).unwrap();
    let notice = |key: &str| orch_store::notices::get(&f.conn, key).unwrap();
    assert_eq!(notice("state_root_instructions").unwrap().level, "warn");
    assert!(notice("result_fetch:R1").is_none());
    assert_eq!(resident.active(), 1);
    assert_eq!(pool.starts.borrow()[0].work().card.id, CARD);
    assert_eq!(row(&f, SIBLING).state, "waiting");
    pool.finish(
        0,
        pool.run(0, &f, Action::Change("test_calc.py", TEST, false)),
    );
    for _ in 0..6 {
        resident.step(&mut judge).unwrap();
        if pool.starts.borrow().len() == 2 {
            break;
        }
    }
    assert_eq!(row(&f, CARD).state, "pinned");
    assert_eq!(judge.calls, 1);
    assert_eq!(f.git.rev_parse(MAIN).unwrap(), initial);
    let code = "def add(a, b):\n    return a + b\n";
    {
        let starts = pool.starts.borrow();
        let job = starts[1].work();
        assert_eq!(job.card.id, SIBLING);
        let pinned = f
            .git
            .run(
                &["show", &format!("{}:test_calc.py", job.start_tree)],
                Run::default(),
            )
            .unwrap();
        assert_eq!(pinned.stdout, TEST.as_bytes());
    }
    pool.finish(1, pool.run(1, &f, Action::Change("calc.py", code, false)));
    for _ in 0..6 {
        resident.step(&mut judge).unwrap();
        if read::get_goal(&f.conn, "G1").unwrap().unwrap().state == "done" {
            break;
        }
    }
    assert_eq!(
        read::get_goal(&f.conn, "G1").unwrap().unwrap().state,
        "done"
    );
    assert_eq!(resident.step(&mut judge).unwrap(), Step::Progress);
    // The goal's result is on canonical main and not yet in the source.
    assert_eq!(notice("result_fetch:R1").unwrap().level, "info");
    assert_eq!(resident.step(&mut judge).unwrap(), Step::Idle);
    assert_eq!(resident.active(), 0);
    assert_eq!(f.calls.get(), 2);
    assert_eq!(judge.calls, 2);
    assert_eq!(f.records(), 2);
    // How long each card took to its end teaches what is left of the next one (§26.13).
    let mut taught = f
        .conn
        .prepare(
            "SELECT stage FROM duration_stats WHERE stage LIKE '%_to_end' \
             OR stage LIKE '%_review' ORDER BY stage",
        )
        .unwrap();
    let taught = taught.query_map([], |r| r.get::<_, String>(0)).unwrap();
    assert_eq!(
        taught.collect::<Result<Vec<_>, _>>().unwrap(),
        ["build_review", "build_to_end", "test_review", "test_to_end"]
    );
    assert_eq!(f.git.rev_parse("refs/heads/main^").unwrap(), initial);
    // The commit is by the person whose repository it reaches.
    let args = ["log", "-1", "--format=%an <%ae>|%cn <%ce>", "main"];
    let who = f.git.run(&args, Run::default()).unwrap().stdout;
    let person = "홍길동 <gildong@example.com>";
    assert_eq!(
        String::from_utf8(who).unwrap(),
        format!("{person}|{person}\n")
    );
    for (path, expected) in [("calc.py", code), ("test_calc.py", TEST)] {
        let blob = f
            .git
            .run(&["show", &format!("main:{path}")], Run::default())
            .unwrap();
        assert_eq!(blob.stdout, expected.as_bytes());
    }
}

#[test]
fn stop_drains_the_worker_and_restart_checks_reviews_and_merges_exactly_once() {
    let Some(python) = pytest::python() else {
        return;
    };
    let mut spec = chore(CARD);
    spec.done_criteria.push(DoneCriterion {
        runner: "pytest".into(),
        argv: vec!["pytest".into(), "test_notes.py".into()],
        expect: Expect {
            tests_min: 1,
            failed: 0,
            skipped: 0,
        },
    });
    let mut f = Registered::with_card(spec);
    let tree = one_file(
        &f.git,
        "test_notes.py",
        b"def test_notes():\n    assert open('notes.txt').read() == 'draft\\n'\n",
    );
    let initial = f.git.commit_for_tree(&tree, None).unwrap();
    f.git.set_ref(MAIN, &initial).unwrap();
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    assert!(f.dispatch().is_err());
    resident.step(&mut judge).unwrap();
    assert_eq!(resident.active(), 1);
    assert_eq!(row(&f, CARD).state, "running");
    assert_eq!(row(&f, SIBLING).state, "waiting");
    assert!(f.check().is_err());
    let result = pool.run(0, &f, Action::Change("notes.txt", "draft\n", false));
    assert!(control::write_stop_file(&f.paths.stop_request(), Fixed.now()).unwrap());
    assert_eq!(resident.step(&mut judge).unwrap(), Step::Draining);
    assert!(f.paths.stop_request().is_file());
    assert_eq!(read::active_stops(&f.conn).unwrap()[0].scope, "all");
    // The full stop ends the worker once; a turn that had already finished is kept.
    let attempt = pool.starts.borrow()[0].work().attempt_id.to_owned();
    assert_eq!(*pool.cancelled.borrow(), std::slice::from_ref(&attempt));
    assert_eq!(resident.step(&mut judge).unwrap(), Step::Draining);
    assert_eq!(*pool.cancelled.borrow(), [attempt]);
    pool.finish(0, result);
    assert_eq!(resident.step(&mut judge).unwrap(), Step::Stopped);
    assert_eq!(resident.active(), 0);
    assert_eq!(row(&f, CARD).state, "checking");
    assert_eq!(f.records(), 0);
    assert_eq!(f.git.rev_parse(MAIN).unwrap(), initial);
    drop(resident);

    assert!(!f.paths.stop_request().exists());
    let mut stopped = Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    assert_eq!(stopped.step(&mut judge).unwrap(), Step::Stopped);
    assert_eq!(row(&f, CARD).state, "checking");
    drop(stopped);
    orch_store::write(&mut f.conn, |tx| {
        clear_stop(tx, StopScope::All, None, Fixed.now())
    })
    .unwrap();
    pool.busy.set(true);
    pool.finish(0, WorkResult::Failed("late result".into()));
    judge.results.push_back(pass());
    let mut restarted =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    for _ in 0..6 {
        restarted.step(&mut judge).unwrap();
        if row(&f, CARD).state == "merged" {
            break;
        }
    }
    assert_eq!(row(&f, CARD).state, "merged");
    assert_eq!(f.git.rev_parse("refs/heads/main^").unwrap(), initial);
    let main = f.git.rev_parse(MAIN).unwrap();
    // The merge reused the attempt's PASS of the same inputs (DN-13).
    let (checked, reused): (String, i64) = f
        .conn
        .query_row(
            "SELECT (SELECT tree FROM check_results WHERE purpose='attempt' AND outcome='pass'),
                    (SELECT count(*) FROM events WHERE kind='recheck_reused')",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(checked, f.git.tree_of(&main).unwrap());
    assert_eq!(reused, 1);
    assert_eq!(f.records(), 1);
    restarted.step(&mut judge).unwrap();
    assert_eq!(f.git.rev_parse(MAIN).unwrap(), main);
    assert!(judge.results.is_empty());
    assert_eq!(f.calls.get(), 1);
    assert_eq!(pool.starts.borrow().len(), 1);
    assert_eq!(
        read::list_attempts_for_card(&f.conn, CARD).unwrap().len(),
        1
    );
    // The dependent card now runs on the new main without an explicit dispatch.
    pool.busy.set(false);
    restarted.step(&mut judge).unwrap();
    assert_eq!(restarted.active(), 1);
    assert_eq!(pool.starts.borrow()[1].work().card.id, SIBLING);
    assert_eq!(pool.starts.borrow()[1].work().base_sha, main);
    pool.finish(1, blocked());
    restarted.step(&mut judge).unwrap();
    assert_eq!(row(&f, SIBLING).hold_kind.as_deref(), Some("blocked"));
    assert_eq!(f.git.rev_parse(MAIN).unwrap(), main);
    assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
}

#[test]
fn a_full_stop_ends_the_worker_and_the_next_attempt_continues_its_snapshot() {
    let Some(python) = pytest::python() else {
        return;
    };
    let mut f = Registered::new();
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident.step(&mut judge).unwrap();
    assert_eq!(row(&f, CARD).state, "running");
    let attempt = pool.starts.borrow()[0].work().attempt_id.to_owned();
    assert!(control::write_stop_file(&f.paths.stop_request(), Fixed.now()).unwrap());
    assert_eq!(resident.step(&mut judge).unwrap(), Step::Draining);
    assert_eq!(*pool.cancelled.borrow(), std::slice::from_ref(&attempt));
    // The killed CLI reports a failure; the partial file is still collected.
    let result = pool.run(0, &f, Action::Killed("notes.txt", "partial\n"));
    let partial = one_file(&f.git, "notes.txt", b"partial\n");
    assert_eq!(
        result,
        WorkResult::Stopped {
            tree: Some(partial.clone())
        }
    );
    pool.finish(0, result);
    assert_eq!(resident.step(&mut judge).unwrap(), Step::Stopped);
    assert_eq!(row(&f, CARD).state, "stopped");
    let a = read::get_attempt(&f.conn, &attempt).unwrap().unwrap();
    assert_eq!(a.outcome.as_deref(), Some("superseded"));
    assert!(!a.counts_as_failure);
    assert_eq!(a.result_tree.as_deref(), Some(partial.as_str()));
    // The stopped worker reported no usage, so the attempt is unmeasured, not free (§12).
    assert_eq!(tokens(&f, &attempt), (None, None));
    assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
    let handoff = read::kv_get(&f.conn, &format!("card:{CARD}:handoff"))
        .unwrap()
        .unwrap();
    assert_eq!(handoff["last_outcome"]["outcome"], "superseded");
    let head = handoff["head_sha"].as_str().unwrap();
    assert_eq!(f.git.tree_of(head).unwrap(), partial);
    drop(resident);

    // After the stop is lifted, the next attempt starts from the stopped snapshot.
    orch_store::write(&mut f.conn, |tx| {
        clear_stop(tx, StopScope::All, None, Fixed.now())
    })
    .unwrap();
    orch_store::write(&mut f.conn, |tx| {
        tx.execute("UPDATE cards SET state='ready' WHERE id=?", [CARD])
            .map(|_| ())
            .map_err(Into::into)
    })
    .unwrap();
    let mut resumed = Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resumed.step(&mut judge).unwrap();
    assert_eq!(pool.starts.borrow().len(), 2);
    assert_eq!(
        pool.starts.borrow()[1].work().seed_tree,
        Some(partial.as_str())
    );
}

#[test]
fn a_failure_reported_by_a_stopped_worker_is_not_counted_against_the_card() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident.step(&mut judge).unwrap();
    let attempt = pool.starts.borrow()[0].work().attempt_id.to_owned();
    assert!(control::write_stop_file(&f.paths.stop_request(), Fixed.now()).unwrap());
    assert_eq!(resident.step(&mut judge).unwrap(), Step::Draining);
    pool.finish(0, WorkResult::Failed("killed".into()));
    assert_eq!(resident.step(&mut judge).unwrap(), Step::Stopped);
    assert_eq!(row(&f, CARD).state, "stopped");
    let a = read::get_attempt(&f.conn, &attempt).unwrap().unwrap();
    assert_eq!(a.outcome.as_deref(), Some("superseded"));
    assert!(!a.counts_as_failure);
    assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
    assert!(
        read::kv_get(&f.conn, &format!("card:{CARD}:resume_seed"))
            .unwrap()
            .is_none_or(|v| v.is_null())
    );
}

#[test]
fn a_worker_aborted_on_a_stop_file_before_the_next_tick_is_not_counted_as_infra() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident.step(&mut judge).unwrap();
    let attempt = pool.starts.borrow()[0].work().attempt_id.to_owned();
    // Write the stop file and complete the worker with the pre-invoke Transient abort
    // before any intermediate resident tick marks the claim.
    assert!(control::write_stop_file(&f.paths.stop_request(), Fixed.now()).unwrap());
    pool.finish(0, WorkResult::Infra(WorkerFailure::Transient));
    assert_eq!(resident.step(&mut judge).unwrap(), Step::Stopped);
    assert_eq!(row(&f, CARD).state, "stopped");
    let a = read::get_attempt(&f.conn, &attempt).unwrap().unwrap();
    assert_eq!(a.outcome.as_deref(), Some("superseded"));
    assert!(!a.counts_as_failure);
    assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
    assert!(
        read::kv_get(&f.conn, &format!("card:{CARD}:infra_streak"))
            .unwrap()
            .is_none_or(|v| v.is_null())
    );
    assert!(work::get_card_retry(&f.conn, CARD).unwrap().is_none());
}

#[test]
fn a_critical_leak_warning_is_preserved_when_a_full_stop_arrives() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident.step(&mut judge).unwrap();
    pool.finish(0, WorkResult::Infra(WorkerFailure::SensitiveOutput));
    assert!(control::write_stop_file(&f.paths.stop_request(), Fixed.now()).unwrap());
    assert_eq!(resident.step(&mut judge).unwrap(), Step::Stopped);
    let leaks: i64 = f
        .conn
        .query_row(
            "SELECT COUNT(*) FROM events WHERE kind = 'leak_detected'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(leaks, 1);
}

#[test]
fn a_pre_start_stop_closes_the_attempt_as_superseded_while_real_start_failures_retry() {
    let Some(python) = pytest::python() else {
        return;
    };
    // Case 1: stop file arrives right before Pool::start returns Transient.
    let f = Registered::new();
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    *pool.stop_on_start.borrow_mut() = Some(f.paths.stop_request());
    pool.spawn_error.set(Some(WorkerFailure::Transient));
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident.step(&mut judge).unwrap();
    assert_eq!(resident.step(&mut judge).unwrap(), Step::Stopped);
    assert!(!f.paths.stop_request().exists());
    let attempt = pool.starts.borrow()[0].work().attempt_id.to_owned();
    assert_eq!(row(&f, CARD).state, "stopped");
    let a = read::get_attempt(&f.conn, &attempt).unwrap().unwrap();
    assert_eq!(a.outcome.as_deref(), Some("superseded"));
    assert!(!a.counts_as_failure);
    assert!(
        read::kv_get(&f.conn, &format!("card:{CARD}:infra_streak"))
            .unwrap()
            .is_none_or(|v| v.is_null())
    );
    assert!(work::get_card_retry(&f.conn, CARD).unwrap().is_none());

    // Case 2: real start failure with no stop file preserves retry backoff.
    let f2 = Registered::new();
    let pool2 = Script::default();
    pool2.spawn_error.set(Some(WorkerFailure::Transient));
    let mut resident2 =
        Resident::open(&f2.paths, "R1", &python, &pool2, &mut measure, &Fixed).unwrap();
    resident2.step(&mut judge).unwrap();
    let attempt2 = pool2.starts.borrow()[0].work().attempt_id.to_owned();
    assert_eq!(row(&f2, CARD).state, "ready");
    let a2 = read::get_attempt(&f2.conn, &attempt2).unwrap().unwrap();
    assert_eq!(a2.outcome.as_deref(), Some("transient"));
    assert!(work::get_card_retry(&f2.conn, CARD).unwrap().is_some());
}

#[test]
fn a_stop_recorded_while_collecting_the_last_completion_cleans_up_its_request_file() {
    let Some(python) = pytest::python() else {
        return;
    };
    let mut f = Registered::new();
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident.step(&mut judge).unwrap();
    let attempt = pool.starts.borrow()[0].work().attempt_id.to_owned();
    // Create the stop file right as try_join pops the final completion.
    *pool.stop_on_join.borrow_mut() = Some(f.paths.stop_request());
    pool.finish(0, WorkResult::Infra(WorkerFailure::Transient));
    assert_eq!(resident.step(&mut judge).unwrap(), Step::Stopped);
    assert!(
        !f.paths.stop_request().exists(),
        "handled stop_request file must be removed before returning Step::Stopped"
    );
    assert_eq!(row(&f, CARD).state, "stopped");
    let a = read::get_attempt(&f.conn, &attempt).unwrap().unwrap();
    assert_eq!(a.outcome.as_deref(), Some("superseded"));
    assert!(work::get_card_retry(&f.conn, CARD).unwrap().is_none());
    drop(resident);

    // Clearing the DB stop and restarting must not re-trigger a stale stop.
    orch_store::write(&mut f.conn, |tx| {
        clear_stop(tx, StopScope::All, None, Fixed.now())
    })
    .unwrap();
    orch_store::write(&mut f.conn, |tx| {
        tx.execute("UPDATE cards SET state='ready' WHERE id=?", [CARD])
            .map(|_| ())
            .map_err(Into::into)
    })
    .unwrap();
    pool.busy.set(true);
    let mut restarted =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    assert_ne!(restarted.step(&mut judge).unwrap(), Step::Stopped);
    assert!(read::active_stops(&f.conn).unwrap().is_empty());
}

#[test]
fn startup_records_a_pending_stop_before_any_worker_can_run() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let pool = Script::default();
    let mut measure = available;
    let mut judge = Judges::default();
    assert!(control::write_stop_file(&f.paths.stop_request(), Fixed.now()).unwrap());
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    assert_eq!(read::active_stops(&f.conn).unwrap()[0].scope, "all");
    fs::remove_file(f.paths.stop_request()).unwrap();
    assert_eq!(resident.step(&mut judge).unwrap(), Step::Stopped);
    assert_eq!(pool.binds.get(), 0);
    f.untouched();
}

#[test]
fn verifier_quota_defers_the_original_attempt_without_a_strike() {
    struct Limited(usize);
    impl orch_engine::manager::ports::LiveJudge for Limited {
        fn try_judge(&mut self, _: Review<'_>, _: &str) -> Result<Verdict, WorkerFailure> {
            self.0 += 1;
            Err(WorkerFailure::LimitUntil(1400))
        }
    }

    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let clock = Manual(Cell::new(Fixed.now()));
    let pool = Script::default();
    let mut judge = Limited(0);
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
    resident.step(&mut judge).unwrap();
    pool.finish(0, pool.run(0, &f, Action::Write));
    resident.step(&mut judge).unwrap();
    assert_eq!(row(&f, CARD).state, "judging");
    assert_eq!(judge.0, 1);
    assert!(
        orch_store::routes::unavailable(&f.conn, clock.now())
            .unwrap()
            .exhausted
            .contains("anthropic:subscription")
    );
    clock.0.set(1300.);
    resident.step(&mut judge).unwrap();
    assert_eq!(judge.0, 1);
    assert_eq!(f.records(), 1);
    assert!(
        work::latest_verdict_for_card(&f.conn, CARD)
            .unwrap()
            .is_none()
    );
    assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
    clock.0.set(1401.);
    let mut ready = Judges::default();
    ready.results.push_back(pass());
    resident.step(&mut ready).unwrap();
    assert_eq!(row(&f, CARD).state, "merged");
    assert_eq!(
        work::latest_verdict_for_card(&f.conn, CARD)
            .unwrap()
            .unwrap()
            .verdict,
        "PASS"
    );
    assert_eq!(f.records(), 1);
    assert_eq!(pool.starts.borrow().len(), 1);
}

#[test]
fn agy_429_judge_evidence_survives_restart_without_a_verdict_or_strike() {
    struct Refusal(WorkerFailure);
    impl orch_engine::manager::ports::LiveJudge for Refusal {
        fn try_judge(&mut self, job: Review<'_>, _: &str) -> Result<Verdict, WorkerFailure> {
            assert_eq!(job.offering.harness, "agy");
            Err(self.0)
        }
    }
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    // Keep the same reviewer model but route it through the Google plan.
    let files: String = f
        .conn
        .query_row("SELECT files FROM policy_snapshots", [], |r| r.get(0))
        .unwrap();
    let files = files
        .replace("claude_plan", "google_plan")
        .replace("claude", "agy");
    let bundle: std::collections::BTreeMap<String, String> = serde_json::from_str(&files).unwrap();
    let pairs = serde_json::to_vec(&bundle.iter().collect::<Vec<_>>()).unwrap();
    let hash: String = Sha256::digest(pairs)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    f.conn
        .execute("UPDATE policy_snapshots SET files=?, hash=?", [files, hash])
        .unwrap();
    let id = "agy.google_plan.critic.none";
    f.conn
        .execute(
            "UPDATE offerings SET id=?, harness='agy', route='google_plan', \
        limit_owner='google:subscription' WHERE model_alias='critic'",
            [id],
        )
        .unwrap();

    let clock = Manual(Cell::new(Fixed.now()));
    let pool = Script::default();
    let mut measure = available;
    let mut judge = Refusal(WorkerFailure::AgyQuotaLeft);
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
    resident.step(&mut judge).unwrap();
    pool.finish(0, pool.run(0, &f, Action::Write));
    resident.step(&mut judge).unwrap();
    drop(resident);
    assert_eq!(
        work::agy_429_quota_left_count(&f.conn, CARD, None).unwrap(),
        1
    );
    let mut resumed = Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
    clock.0.set(clock.now() + 840.);
    resumed.step(&mut judge).unwrap();
    assert_eq!(
        work::agy_429_quota_left_count(&f.conn, CARD, None).unwrap(),
        1
    );
    clock.0.set(clock.now() + 60.);
    resumed.step(&mut judge).unwrap();
    let details: String = f
        .conn
        .query_row(
            "SELECT group_concat(detail) FROM (SELECT detail FROM judge_problems WHERE \
         candidate_sha IS NULL AND verdict_id IS NULL AND offering_id=? ORDER BY id)",
            [id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(details, "transient,policy_block");
    clock.0.set(clock.now() + 900.);
    resumed
        .step(&mut Refusal(WorkerFailure::PolicyBlock))
        .unwrap();
    let retry = work::get_card_retry(&f.conn, CARD).unwrap().unwrap();
    assert_eq!(retry.judge_excluded[id], clock.now() + 900.);
    assert!(retry.blocked_vendors.is_empty());
    assert_eq!(
        work::agy_429_quota_left_count(&f.conn, CARD, None).unwrap(),
        2
    );
    assert_eq!(row(&f, CARD).state, "judging");
    assert_eq!(f.records(), 1);
    assert!(
        work::latest_verdict_for_card(&f.conn, CARD)
            .unwrap()
            .is_none()
    );
    assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
}

#[test]
fn verifier_timeout_excludes_only_that_route_across_restart() {
    struct Timeout;
    impl orch_engine::manager::ports::LiveJudge for Timeout {
        fn try_judge(&mut self, _: Review<'_>, _: &str) -> Result<Verdict, WorkerFailure> {
            Err(WorkerFailure::Timeout)
        }
    }
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let clock = Manual(Cell::new(Fixed.now()));
    let pool = Script::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
    resident.step(&mut Timeout).unwrap();
    pool.finish(0, pool.run(0, &f, Action::Write));
    resident.step(&mut Timeout).unwrap();
    drop(resident);
    let retry = work::get_card_retry(&f.conn, CARD).unwrap().unwrap();
    assert_eq!(
        retry.judge_excluded["claude.claude_plan.critic.none"],
        Fixed.now() + 900.
    );
    assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
    let mut restarted =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
    let mut judge = Judges::default();
    clock.0.set(Fixed.now() + 800.);
    restarted.step(&mut judge).unwrap();
    assert_eq!(row(&f, CARD).state, "judging");
    clock.0.set(Fixed.now() + 900.);
    judge.results.push_back(pass());
    restarted.step(&mut judge).unwrap();
    assert_eq!(row(&f, CARD).state, "merged");
    assert_eq!(pool.starts.borrow().len(), 1);
}

#[test]
fn verifier_error_excludes_that_route_for_fifteen_minutes_across_restart() {
    struct Broken;
    impl orch_engine::manager::ports::LiveJudge for Broken {
        fn try_judge(&mut self, _: Review<'_>, _: &str) -> Result<Verdict, WorkerFailure> {
            Err(WorkerFailure::VerifierError)
        }
    }
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let clock = Manual(Cell::new(Fixed.now()));
    let pool = Script::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
    resident.step(&mut Broken).unwrap();
    pool.finish(0, pool.run(0, &f, Action::Write));
    resident.step(&mut Broken).unwrap();
    drop(resident);
    let retry = work::get_card_retry(&f.conn, CARD).unwrap().unwrap();
    assert_eq!(
        retry.judge_excluded["claude.claude_plan.critic.none"],
        Fixed.now() + 900.
    );
    assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
    let mut restarted =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
    let mut judge = Judges::default();
    // Still excluded after 60s and 800s; eligible again at 900s.
    clock.0.set(Fixed.now() + 800.);
    restarted.step(&mut judge).unwrap();
    assert_eq!(row(&f, CARD).state, "judging");
    clock.0.set(Fixed.now() + 900.);
    judge.results.push_back(pass());
    restarted.step(&mut judge).unwrap();
    assert_eq!(row(&f, CARD).state, "merged");
}

/// A verifier that stays out of service must not keep the change from the next one. One whose
/// CLI was never started, as with a busy seat, is asked again.
#[test]
fn a_verifier_that_keeps_failing_gives_way_to_the_next_one() {
    use orch_engine::manager::cli::Usage;
    struct Down {
        started: bool,
        asked: Vec<String>,
    }
    impl orch_engine::manager::ports::LiveJudge for Down {
        fn try_judge(&mut self, job: Review<'_>, _: &str) -> Result<Verdict, WorkerFailure> {
            self.asked.push(job.offering.id.clone());
            if job.offering.harness == "claude" {
                Err(WorkerFailure::Transient)
            } else {
                Ok(pass())
            }
        }

        fn spend(&self) -> Option<Usage> {
            self.started.then(Usage::default)
        }
    }
    let Some(python) = pytest::python() else {
        return;
    };
    let critic = r#"{ harness="claude", route="claude_plan", model="critic" }"#;
    let other = r#"{ harness="codex", route="codex_chatgpt", model="other", effort="high" }"#;
    let f = Registered::with_routes(
        &DEFAULT_ROUTES.replace(&format!("[{critic}]"), &format!("[{critic}, {other}]")),
    );
    let clock = Manual(Cell::new(Fixed.now()));
    let pool = Script::default();
    let mut measure = available;
    let mut judge = Down {
        started: false,
        asked: Vec::new(),
    };
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
    resident.step(&mut judge).unwrap();
    pool.finish(0, pool.run(0, &f, Action::Write));
    resident.step(&mut judge).unwrap();
    judge.started = true;
    for _ in 0..2 {
        clock.0.set(clock.now() + 60.);
        resident.step(&mut judge).unwrap();
    }
    let critic = "claude.claude_plan.critic.none";
    assert_eq!(judge.asked, [critic, critic, SECOND]);
    assert_eq!(row(&f, CARD).state, "merged");
}

#[test]
fn malformed_verdict_from_blind_run_excludes_verifier_before_and_after_restart() {
    use orch_engine::manager::cli::{Response, Usage, Workspace};
    struct Malformed {
        calls: usize,
        spend: Option<Usage>,
    }
    impl orch_engine::manager::ports::LiveJudge for Malformed {
        fn try_judge(&mut self, job: Review<'_>, summary: &str) -> Result<Verdict, WorkerFailure> {
            self.calls += 1;
            let workspace = Workspace {
                rule_names: &[],
                root_rule_names: &[],
                refuse_links_into: Vec::new(),
            };
            let usage = Usage {
                served_model: Some("other-model".into()),
                input: 42,
                output: 7,
                ..Usage::default()
            };
            let (result, spend) =
                orch_engine::manager::blind::run_measured(job, summary, &workspace, |_| {
                    Ok(Response {
                        // A FAIL verdict with empty findings fails strict verdict parsing.
                        message: r#"{"verdict":"FAIL","findings":[],"repro_tests":[]}"#.into(),
                        usage,
                        files_read: Default::default(),
                    })
                });
            self.spend = spend;
            result.map(|(v, _)| v)
        }

        fn spend(&self) -> Option<Usage> {
            self.spend.clone()
        }
    }
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let clock = Manual(Cell::new(Fixed.now()));
    let pool = Script::default();
    let mut measure = available;
    let mut judge = Malformed {
        calls: 0,
        spend: None,
    };
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
    resident.step(&mut judge).unwrap();
    pool.finish(0, pool.run(0, &f, Action::Write));
    resident.step(&mut judge).unwrap();
    assert_eq!(judge.calls, 1);
    let retry = work::get_card_retry(&f.conn, CARD).unwrap().unwrap();
    assert_eq!(
        retry.judge_excluded["claude.claude_plan.critic.none"],
        Fixed.now() + 900.
    );
    // Excluded before restart even after the 60s retry timer passes.
    clock.0.set(Fixed.now() + 120.);
    resident.step(&mut judge).unwrap();
    assert_eq!(judge.calls, 1);
    assert_eq!(row(&f, CARD).state, "judging");
    drop(resident);

    // Excluded after restart until the 15-minute window expires.
    let mut restarted =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
    clock.0.set(Fixed.now() + 800.);
    restarted.step(&mut judge).unwrap();
    assert_eq!(judge.calls, 1);
    assert_eq!(row(&f, CARD).state, "judging");

    clock.0.set(Fixed.now() + 900.);
    let mut healthy = Judges::default();
    healthy.results.push_back(pass());
    restarted.step(&mut healthy).unwrap();
    assert_eq!(row(&f, CARD).state, "merged");
}

#[test]
fn a_failed_main_probe_defers_merge_even_after_the_lock_is_gone() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let clock = Manual(Cell::new(Fixed.now()));
    let pool = Script::default();
    let mut judge = Judges::default();
    judge.results.push_back(pass());
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
    resident.step(&mut judge).unwrap();
    pool.finish(0, pool.run(0, &f, Action::Write));
    let lock = f.git.path.join("refs/heads/main.lock");
    fs::write(&lock, b"").unwrap();
    resident.step(&mut judge).unwrap();
    assert_eq!(row(&f, CARD).state, "queued");
    clock.0.set(Fixed.now() + 30.);
    resident.step(&mut judge).unwrap();
    fs::remove_file(lock).unwrap();
    clock.0.set(Fixed.now() + 40.);
    resident.step(&mut judge).unwrap();
    assert_eq!(row(&f, CARD).state, "queued");
    clock.0.set(Fixed.now() + 60.);
    resident.step(&mut judge).unwrap();
    assert_eq!(row(&f, CARD).state, "merged");
    assert_eq!(f.records(), 1);
    assert_eq!(pool.starts.borrow().len(), 1);
}

#[test]
fn a_merge_error_backs_the_card_off_and_keeps_the_manager_admitting_work() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let clock = Manual(Cell::new(Fixed.now()));
    let pool = Script::default();
    let mut judge = Judges::default();
    judge.results.push_back(pass());
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
    resident.step(&mut judge).unwrap();
    pool.finish(0, pool.run(0, &f, Action::Write));
    // A busy main ref keeps the judged card in the queue; then break its merge.
    let lock = f.git.path.join("refs/heads/main.lock");
    fs::write(&lock, b"").unwrap();
    resident.step(&mut judge).unwrap();
    assert_eq!(row(&f, CARD).state, "queued");
    fs::remove_file(lock).unwrap();
    // Refuse the step that records the commit intent, once the card is already merging.
    f.conn
        .execute_batch(
            "CREATE TRIGGER refuse_commit BEFORE UPDATE OF status ON merges \
             WHEN NEW.status = 'committing' BEGIN SELECT RAISE(ABORT, 'refused'); END;",
        )
        .unwrap();
    clock.0.set(Fixed.now() + 60.);
    // The queue backs the card off as an infrastructure failure and the tick reports the
    // error, like the reference. The manager keeps admitting work afterwards.
    let error = resident.step(&mut judge).unwrap_err();
    assert!(error.to_string().contains("refused"), "{error}");
    assert!(!resident.stopping());
    assert_eq!(row(&f, CARD).state, "queued");
    assert_eq!(
        read::kv_get(&f.conn, &format!("card:{CARD}:infra_streak")).unwrap(),
        Some(serde_json::json!(1))
    );
    f.conn.execute_batch("DROP TRIGGER refuse_commit;").unwrap();
    clock.0.set(Fixed.now() + 600.);
    assert_ne!(resident.step(&mut judge).unwrap(), Step::Stopped);
    assert_eq!(row(&f, CARD).state, "merged");
    assert_eq!(f.records(), 1);
}

#[test]
fn a_judge_target_left_by_an_earlier_attempt_is_dropped_not_fatal() {
    let Some(python) = pytest::python() else {
        return;
    };
    let mut f = Registered::new();
    let pool = Script::default();
    let mut judge = Judges::default();
    judge.results.push_back(pass());
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident.step(&mut judge).unwrap();
    pool.finish(0, pool.run(0, &f, Action::Write));
    let head = f.git.rev_parse(MAIN).unwrap();
    let tree = f.git.tree_of(&head).unwrap();
    let stale = serde_json::json!({"tree":tree,"from_tree":tree,"head":head,"patch_id":"",
        "attempt_id":"A99999","main":head});
    orch_store::write(&mut f.conn, |tx| {
        orch_store::write::kv_set(
            tx,
            &format!("card:{CARD}:judge_target"),
            &stale,
            Fixed.now(),
        )
    })
    .unwrap();
    for _ in 0..3 {
        resident.step(&mut judge).unwrap();
    }
    assert!(!resident.stopping());
    assert_eq!(row(&f, CARD).state, "merged");
    assert_eq!(
        read::kv_get(&f.conn, &format!("card:{CARD}:judge_target")).unwrap(),
        Some(serde_json::Value::Null)
    );
}

#[test]
fn a_worker_waits_out_a_repository_lock_held_past_two_seconds() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident.step(&mut judge).unwrap();
    // A merge on the manager thread can hold the lock while the worker thread starts.
    let (taken, wait) = std::sync::mpsc::channel();
    let repo = f.git.path.clone();
    let holder = std::thread::spawn(move || {
        let _lock =
            orch_engine::gitops::repo_lock(&repo, std::time::Duration::from_secs(5)).unwrap();
        taken.send(()).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(3));
    });
    wait.recv().unwrap();
    let result = pool.run(0, &f, Action::Write);
    holder.join().unwrap();
    assert!(!matches!(result, WorkResult::Infra(_)), "{result:?}");
}

#[test]
fn an_unavailable_binding_allows_the_next_policy_route_without_a_failed_attempt() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    pool.bind_error.set(Some(WorkerFailure::Drift));
    resident.step(&mut judge).unwrap();
    f.untouched();
    resident.step(&mut judge).unwrap();
    assert_eq!(resident.active(), 1);
    assert_eq!(pool.starts.borrow()[0].work().offering.id, SECOND);
    resident.request_stop();
    pool.finish(0, blocked());
    assert_eq!(resident.step(&mut judge).unwrap(), Step::Stopped);
    assert!(read::active_stops(&f.conn).unwrap().is_empty());
    assert_eq!(
        read::list_attempts_for_card(&f.conn, CARD).unwrap().len(),
        1
    );
}

#[test]
fn a_failed_baseline_delays_all_ready_cards_and_requires_fresh_integrity() {
    let Some(python) = pytest::python() else {
        return;
    };
    let mut f = competing_cards();
    let broken = one_file(&f.git, "test_broken.py", b"def test_broken(:\n");
    f.git
        .set_ref(MAIN, &f.git.commit_for_tree(&broken, None).unwrap())
        .unwrap();
    orch_store::write(&mut f.conn, |tx| {
        kv_set(
            tx,
            "repo:R1:full_test",
            &json!({"runner":"pytest","argv":["pytest","-q"]}),
            Fixed.now(),
        )
    })
    .unwrap();
    let pool = Script::default();
    let mut judge = Judges::default();
    let clock = Manual(Cell::new(Fixed.now()));
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
    resident.step(&mut judge).unwrap();
    f.untouched();
    f.conn
        .execute("DELETE FROM kv WHERE key = 'repo:R1:integrity'", [])
        .unwrap();
    clock.0.set(Fixed.now() + 29.);
    resident.step(&mut judge).unwrap();
    clock.0.set(Fixed.now() + 30.);
    // A missing baseline is no reason to take another: the queue stops for a person.
    assert_eq!(resident.step(&mut judge).unwrap(), Step::Progress);
    assert_eq!(stop_of(&f), Some(json!(["baseline: missing"])));
    assert!(
        read::kv_get(&f.conn, "repo:R1:integrity")
            .unwrap()
            .is_none()
    );
    assert!(!resident.stopping());
    assert_eq!(pool.binds.get(), 0);
    f.untouched();
}

/// The changes the queue is stopped for, when it is stopped for a changed repository.
fn stop_of(f: &Registered) -> Option<serde_json::Value> {
    control::repository_stop(&f.conn)
        .unwrap()
        .map(|stop| stop["changes"].clone())
}

/// Plant a hook in the canonical repository, as a worker that reached it could.
fn plant_hook(repo: &Path) -> PathBuf {
    let hooks = repo.join("hooks");
    fs::create_dir_all(&hooks).unwrap();
    let hook = hooks.join("post-checkout");
    fs::write(&hook, "#!/bin/sh\n").unwrap();
    hook
}

fn person_resumes(f: &mut Registered, now: f64) {
    orch_store::write(&mut f.conn, |tx| {
        control::resume(tx, "repo", Some("R1"), now).unwrap();
        Ok(())
    })
    .unwrap();
}

#[test]
fn a_repository_a_worker_changed_stops_the_queue_as_its_attempt_ends() {
    let Some(python) = pytest::python() else {
        return;
    };
    let mut f = Registered::new();
    let main = f.git.rev_parse(MAIN).unwrap();
    let pool = Script::default();
    let mut judge = Judges::default();
    judge.results.push_back(pass());
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident.step(&mut judge).unwrap();
    let result = pool.run(0, &f, Action::Write);
    plant_hook(&f.git.path);
    pool.finish(0, result);
    resident.step(&mut judge).unwrap();
    // The attempt is recorded, and nothing uses the repository any more, checks included.
    assert_eq!(stop_of(&f), Some(json!(["hooks: added post-checkout"])));
    for _ in 0..3 {
        assert_eq!(resident.step(&mut judge).unwrap(), Step::Idle);
    }
    assert_eq!(row(&f, CARD).state, "checking");
    assert_eq!(f.records(), 0);
    assert!(!resident.stopping());

    person_resumes(&mut f, Fixed.now());
    for _ in 0..4 {
        resident.step(&mut judge).unwrap();
    }
    // The hook the person accepted is the repository's own now.
    assert_eq!(stop_of(&f), None);
    assert_eq!(row(&f, CARD).state, "merged");
    assert_ne!(f.git.rev_parse(MAIN).unwrap(), main);
}

#[test]
fn integrity_stop_waits_for_a_human_resume() {
    let Some(python) = pytest::python() else {
        return;
    };
    let mut f = Registered::new();
    let hook = plant_hook(&f.git.path);
    let pool = Script::default();
    let mut judge = Judges::default();
    let clock = Manual(Cell::new(Fixed.now()));
    let mut measure = available;
    // A changed repository keeps the manager from no start.
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
    resident.step(&mut judge).unwrap();
    assert_eq!(stop_of(&f), Some(json!(["hooks: added post-checkout"])));
    f.untouched();

    // The hook gone, the queue still waits, and shows that nothing differs any more.
    fs::remove_file(hook).unwrap();
    for minute in 1..5 {
        clock.0.set(Fixed.now() + 60. * f64::from(minute));
        assert_eq!(resident.step(&mut judge).unwrap(), Step::Idle);
    }
    assert_eq!(stop_of(&f), Some(json!([])));
    f.untouched();

    person_resumes(&mut f, clock.0.get());
    resident.step(&mut judge).unwrap();
    assert_eq!(stop_of(&f), None);
    assert_eq!(row(&f, CARD).state, "running");
}

#[test]
fn a_change_made_after_the_person_looked_stops_the_queue_again() {
    let Some(python) = pytest::python() else {
        return;
    };
    let mut f = Registered::new();
    plant_hook(&f.git.path);
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident.step(&mut judge).unwrap();
    fs::write(f.git.path.join("hooks/pre-commit"), "#!/bin/sh\n").unwrap();
    person_resumes(&mut f, Fixed.now());
    resident.step(&mut judge).unwrap();
    assert_eq!(stop_of(&f), Some(json!(["hooks: added pre-commit"])));
    f.untouched();
}

/// Plants a hook while it reviews, then passes the change.
struct Planting(PathBuf);

impl orch_engine::manager::ports::Judge for Planting {
    fn judge(
        &mut self,
        _: orch_engine::manager::ports::Review<'_>,
    ) -> orch_engine::manager::ports::Verdict {
        plant_hook(&self.0);
        pass()
    }
}

#[test]
fn a_repository_changed_before_a_merge_leaves_the_card_queued() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let main = f.git.rev_parse(MAIN).unwrap();
    let pool = Script::default();
    let mut judge = Planting(f.git.path.clone());
    let clock = Manual(Cell::new(Fixed.now()));
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
    resident.step(&mut judge).unwrap();
    pool.finish(0, pool.run(0, &f, Action::Write));
    for minute in 0..5 {
        clock.0.set(Fixed.now() + 60. * f64::from(minute));
        resident.step(&mut judge).unwrap();
    }
    assert_eq!(stop_of(&f), Some(json!(["hooks: added post-checkout"])));
    assert_eq!(row(&f, CARD).state, "queued");
    assert_eq!(f.git.rev_parse(MAIN).unwrap(), main);
}

#[test]
fn a_person_sees_the_changed_repository_and_confirms_before_work_goes_on() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    plant_hook(&f.git.path);
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident.serve_humans(operate()).unwrap();
    let socket = f.paths.human_socket();
    resident.step(&mut judge).unwrap();
    let shown = ask(&socket, SNAPSHOT);
    let row_ = &shown["result"]["todo"]["decide_now"][0];
    assert_eq!(row_["item_id"], "resume_scope:R1", "{shown}");
    assert_eq!(row_["level"], "high");
    assert_eq!(row_["repo_changes"][0]["key"], "repo_change.hooks");
    assert_eq!(shown["result"]["engine"]["state"], "running");
    let activity = &shown["result"]["cards"][0]["activity"];
    assert_eq!(activity["object"]["text"], "environment:repo_changed");
    let version = row_["version"].as_i64().unwrap();
    assert_eq!(row_["detail"]["text"], "hooks: added post-checkout");
    assert_eq!(row_["actions"][0]["human_only"], true);

    let resume = act_params(
        "r-1",
        "resume",
        r#""resume_scope:R1""#,
        r#""scope":"repo","target":"R1""#,
    )
    .replace(
        r#""expect":{"#,
        &format!(r#""expect":{{"item_version":{version}"#),
    );
    let asked = answer_while_waiting(&mut resident, &socket, resume);
    assert!(stop_of(&f).is_some(), "asking lifts nothing");
    ask_while_waiting(&mut resident, &socket, confirm_line("r-2", &asked));
    assert_eq!(stop_of(&f), None);
    resident.step(&mut judge).unwrap();
    assert_eq!(row(&f, CARD).state, "running");
}

#[test]
fn what_an_earlier_manager_left_is_settled_once_the_person_resumes() {
    let Some(python) = pytest::python() else {
        return;
    };
    let mut f = Registered::new();
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident.step(&mut judge).unwrap();
    assert_eq!(row(&f, CARD).state, "running");
    drop(resident);
    plant_hook(&f.git.path);
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident.step(&mut judge).unwrap();
    assert_eq!(row(&f, CARD).state, "running");
    person_resumes(&mut f, Fixed.now());
    resident.step(&mut judge).unwrap();
    let attempts = read::list_attempts_for_card(&f.conn, CARD).unwrap();
    assert_eq!(attempts[0].outcome.as_deref(), Some("superseded"));
}

#[test]
fn startup_refuses_another_repositorys_pending_commit_and_releases_the_lock() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    f.conn.execute_batch(
        "INSERT INTO repos (id,source_path,canonical_path,default_branch,created_at)
             VALUES ('R2','other','other.git','main',0);
         INSERT INTO goals (id,repo_id,prompt,state,milestone,allowed_effects,created_at,updated_at)
             SELECT 'G2','R2',prompt,state,milestone,allowed_effects,created_at,updated_at FROM goals WHERE id='G1';
         INSERT INTO lineages (id,repo_id,owns_paths,test_ids,created_at,updated_at)
             VALUES ('L2','R2','[]','[]',0,0);
         INSERT INTO cards (id,goal_id,repo_id,lineage_id,slug,kind,spec,state,created_at,updated_at)
             SELECT 'C00003','G2','R2','L2',slug,kind,spec,'merging',0,0 FROM cards WHERE id='C00001';
         INSERT INTO merges (id,repo_id,card_id,status,enqueued_at,updated_at)
             VALUES ('M1','R2','C00003','committing',0,0);"
    ).unwrap();
    let pool = Script::default();
    let mut measure = available;
    assert!(matches!(
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed),
        Err(Error::Invalid("another repository needs merge recovery"))
    ));
    let _lock = ManagerLock::acquire(&f.paths.manager_lock(), std::process::id()).unwrap();
    assert_eq!(work::get_committing(&f.conn, Some("R2")).unwrap().len(), 1);
    f.untouched();
}

#[test]
fn a_busy_seat_issues_nothing_and_a_failed_spawn_releases_its_reservation() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let clock = Manual(Cell::new(Fixed.now()));
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
    pool.busy.set(true);
    resident.step(&mut judge).unwrap();
    assert!(pool.binds.get() > 0);
    f.untouched();
    pool.busy.set(false);
    pool.spawn_error.set(Some(WorkerFailure::Transient));
    resident.step(&mut judge).unwrap();
    assert_eq!(resident.active(), 0);
    let attempts = read::list_attempts_for_card(&f.conn, CARD).unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].outcome.as_deref(), Some("transient"));
    assert!(!attempts[0].counts_as_failure);
    let deadline = work::get_card_retry(&f.conn, CARD)
        .unwrap()
        .unwrap()
        .not_before;
    assert_eq!(deadline, clock.now() + 30.);
    clock.0.set(deadline - 1.);
    resident.step(&mut judge).unwrap();
    assert_eq!(pool.starts.borrow().len(), 1);
    clock.0.set(deadline);
    resident.step(&mut judge).unwrap();
    assert_eq!(resident.active(), 1);
    assert_eq!(pool.starts.borrow().len(), 2);

    pool.finish(0, WorkResult::Failed("superseded".into()));
    resident.step(&mut judge).unwrap();
    assert_eq!(resident.active(), 1);
    assert_eq!(row(&f, CARD).state, "running");
    pool.finish(1, blocked());
    resident.step(&mut judge).unwrap();
    assert_eq!(resident.active(), 0);
    assert_eq!(row(&f, CARD).hold_kind.as_deref(), Some("blocked"));
    assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
}

#[test]
fn a_stable_worker_lets_the_next_one_in_after_thirty_seconds() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = competing_cards();
    let clock = Manual(Cell::new(Fixed.now()));
    let mut measure = || {
        Some(Point::Mac(MacPoint {
            ts: clock.now(),
            ..roomy_mac()
        }))
    };
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
    resident.step(&mut judge).unwrap();
    assert_eq!(resident.active(), 1);
    // The CLI passed its init check: the gate waits 30 s from here, not 2 minutes.
    let first = pool.starts.borrow()[0].work().attempt_id.to_owned();
    pool.initialized.borrow_mut().push(first);
    clock.0.set(Fixed.now() + 1.);
    resident.step(&mut judge).unwrap();
    assert_eq!(resident.active(), 1);
    clock.0.set(Fixed.now() + STABLE_S);
    resident.step(&mut judge).unwrap();
    assert_eq!(resident.active(), 1);
    clock.0.set(Fixed.now() + 1. + STABLE_S);
    resident.step(&mut judge).unwrap();
    assert_eq!(resident.active(), 2);
    assert!(Fixed.now() + 1. + STABLE_S < Fixed.now() + MAX_WAIT_S);
}

#[test]
fn a_failed_run_is_weighed_by_the_pressure_the_machine_was_under() {
    let Some(python) = pytest::python() else {
        return;
    };
    let late = || {
        let facts = Facts {
            timed_out: true,
            ..Facts::default()
        };
        WorkResult::Observed(
            Box::new(WorkResult::Failed("time limit reached".into())),
            Box::new(facts),
        )
    };
    let failed = || WorkResult::Failed("the CLI gave up".into());
    let killed = || WorkResult::Infra(WorkerFailure::Killed);
    // Each letter is one measurement: memory pressure, an overloaded CPU, a full disk, or none.
    for (seen, result, outcome, counts, waits) in [
        ("mm--", late(), "timeout_infra", false, true),
        ("cc--", late(), "timeout_infra", false, true),
        // A quarter is not more than a quarter.
        ("m---", late(), "task_fail", true, false),
        ("mmmm", failed(), "task_fail", true, false),
        ("---m", killed(), "resource_pressure", false, false),
        ("mmm-", killed(), "transient", false, true),
        ("---c", killed(), "transient", false, true),
        // A full disk stops new workers, and slows or kills none that run.
        ("dddd", late(), "task_fail", true, false),
        ("dddd", killed(), "transient", false, true),
    ] {
        let f = Registered::new();
        let clock = Manual(Cell::new(Fixed.now()));
        let now = Cell::new('-');
        let mut measure = || {
            Some(Point::Mac(MacPoint {
                ts: clock.now(),
                // Admission stops at this one, and nothing is shed yet.
                compressor_ratio: (now.get() == 'm').then_some(0.75),
                load1: Some(if now.get() == 'c' { 16. } else { 1. }),
                ncpu: Some(8),
                disk_free: Some(if now.get() == 'd' { 1 << 30 } else { 120 << 30 }),
                ..roomy_mac()
            }))
        };
        let pool = Script::default();
        let mut judge = Judges::default();
        let mut resident =
            Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
        resident.step(&mut judge).unwrap();
        let attempt = pool.starts.borrow()[0].work().attempt_id.to_owned();
        for (i, letter) in (1..).zip(seen.chars()) {
            now.set(letter);
            clock.0.set(Fixed.now() + f64::from(i) * MAC_PERIOD_S);
            resident.step(&mut judge).unwrap();
        }
        assert_eq!(resident.active(), 1);
        pool.finish(0, result);
        resident.step(&mut judge).unwrap();
        let a = read::get_attempt(&f.conn, &attempt).unwrap().unwrap();
        assert_eq!(a.outcome.as_deref(), Some(outcome), "{seen}");
        assert_eq!(a.counts_as_failure, counts, "{seen}");
        // An end that says nothing about the card or its route costs it no wait either.
        let retry = work::get_card_retry(&f.conn, CARD).unwrap();
        assert_eq!(retry.is_some_and(|r| r.not_before > 0.0), waits, "{seen}");
    }
}

#[test]
fn a_stopped_worker_leaves_what_it_used() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident.step(&mut judge).unwrap();
    let attempt = pool.starts.borrow()[0].work().attempt_id.to_owned();
    assert!(control::write_stop_file(&f.paths.stop_request(), Fixed.now()).unwrap());
    resident.step(&mut judge).unwrap();
    let result = pool.run(0, &f, Action::Killed("notes.txt", "partial\n"));
    let facts = Facts {
        usage: Some(Usage {
            input: 40,
            output: 2,
            ..Usage::default()
        }),
        ..Facts::default()
    };
    pool.finish(0, WorkResult::Observed(Box::new(result), Box::new(facts)));
    resident.step(&mut judge).unwrap();
    let a = read::get_attempt(&f.conn, &attempt).unwrap().unwrap();
    assert_eq!(a.outcome.as_deref(), Some("superseded"));
    assert_eq!(tokens(&f, &attempt), (Some(40), Some(2)));
    assert_eq!(ledger(&f.conn), [(attempt, "chore".to_owned(), 42)]);
    let h = read::kv_get(&f.conn, &format!("card:{CARD}:handoff"))
        .unwrap()
        .unwrap();
    assert_eq!(h["spent"]["tokens_in"], 40);
}

#[test]
fn critical_memory_pressure_sheds_a_worker_without_counting_it() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let clock = Manual(Cell::new(Fixed.now()));
    let critical = Cell::new(false);
    let mut measure = || {
        Some(Point::Mac(MacPoint {
            ts: clock.now(),
            pressure: if critical.get() { "critical" } else { "normal" }.into(),
            ..roomy_mac()
        }))
    };
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
    resident.step(&mut judge).unwrap();
    assert_eq!(resident.active(), 1);
    let attempt = pool.starts.borrow()[0].work().attempt_id.to_owned();
    pool.samples.borrow_mut().push((attempt.clone(), 100 << 20));
    critical.set(true);
    clock.0.set(Fixed.now() + MAC_PERIOD_S);
    resident.step(&mut judge).unwrap();
    assert_eq!(*pool.cancelled.borrow(), std::slice::from_ref(&attempt));
    assert!(pool.starts.borrow()[0].stop_requested());
    let shed: i64 = f
        .conn
        .query_row("SELECT count(*) FROM events WHERE kind='shed'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(shed, 1);
    let result = pool.run(0, &f, Action::Killed("notes.txt", "partial\n"));
    let partial = one_file(&f.git, "notes.txt", b"partial\n");
    pool.finish(0, result);
    clock.0.set(Fixed.now() + 2. * MAC_PERIOD_S);
    resident.step(&mut judge).unwrap();
    assert_eq!(resident.active(), 0);
    // The card is ready again; admission waits while the place recovers.
    assert_eq!(row(&f, CARD).state, "ready");
    let a = read::get_attempt(&f.conn, &attempt).unwrap().unwrap();
    assert_eq!(a.outcome.as_deref(), Some("resource_pressure"));
    assert!(!a.counts_as_failure);
    // How large it would have grown is unknown (§17.3).
    assert_eq!(
        read::kv_get(&f.conn, "worker_peak:codex:chore").unwrap(),
        None
    );
    // The shed worker reported no usage, so the attempt is unmeasured, not free (§12).
    assert_eq!(tokens(&f, &attempt), (None, None));
    assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
    let seed = read::kv_get(&f.conn, &format!("card:{CARD}:resume_seed"))
        .unwrap()
        .unwrap();
    assert_eq!(seed["tree"], partial.as_str());
    assert_eq!(pool.starts.borrow().len(), 1);
}

fn competing_cards() -> Registered {
    let mut sibling = chore(SIBLING);
    sibling.depends_on.clear();
    sibling.owns_paths = vec!["sibling.txt".into()];
    let mut f = Registered::with_cards(chore(CARD), sibling);
    orch_store::write(&mut f.conn, |tx| {
        for (id, lineage, path) in [
            ("C00003", "L3", "three.txt"),
            ("C00004", "L4", "four.txt"),
            ("C00005", "L5", "notes.txt"),
        ] {
            let mut spec = chore(id);
            spec.owns_paths = vec![path.into()];
            let now = Fixed.now();
            work::insert_lineage(tx, lineage, "R1", &spec.owns_paths, &[], now)?;
            work::insert_cards(
                tx,
                &[work::NewCard {
                    id,
                    goal_id: "G1",
                    repo_id: "R1",
                    lineage_id: lineage,
                    slug: id,
                    kind: kind_str(spec.kind),
                    spec: &spec_to_value(&spec),
                    depends_on: &[],
                    state: "waiting",
                    acceptance_ref: None,
                    acceptance_hashes: &[],
                    hold_reason: None,
                    hold_kind: None,
                    created_at: None,
                }],
                now,
            )?;
        }
        Ok(())
    })
    .unwrap();
    f
}

#[test]
fn parallel_admission_accounts_for_unmeasured_peaks_and_drains_out_of_order() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = competing_cards();
    let clock = Manual(Cell::new(Fixed.now()));
    let peak = prior_peak("codex", CardKind::Chore, None, None);
    let mut measure = || {
        Some(Point::Mac(MacPoint {
            ts: clock.now(),
            h: 2 * peak + Mode::Max.reserve(),
            ..roomy_mac()
        }))
    };
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
    resident.step(&mut judge).unwrap();
    assert_eq!(resident.active(), 1);
    clock.0.set(Fixed.now() + MAX_WAIT_S - 1.);
    resident.step(&mut judge).unwrap();
    assert_eq!(resident.active(), 1);
    clock.0.set(Fixed.now() + MAX_WAIT_S);
    resident.step(&mut judge).unwrap();
    assert_eq!(resident.active(), 2);
    clock.0.set(Fixed.now() + 2. * MAX_WAIT_S);
    resident.step(&mut judge).unwrap();
    assert_eq!(resident.active(), 2);

    let first = pool.starts.borrow()[0].work().attempt_id.to_owned();
    pool.samples.borrow_mut().push((first, peak));
    clock.0.set(clock.now() + 3.);
    resident.step(&mut judge).unwrap();
    assert_eq!(resident.active(), 3);
    let ids: Vec<_> = pool
        .starts
        .borrow()
        .iter()
        .map(|c| c.work().card.id.clone())
        .collect();
    // The sibling shares a lineage and C00005 shares the first worker's path.
    assert_eq!(ids, [CARD, "C00003", "C00004"]);
    pool.finish(2, blocked());
    pool.finish(1, WorkResult::Infra(WorkerFailure::Timeout));
    resident.step(&mut judge).unwrap();
    assert_eq!(resident.active(), 1);
    assert_eq!(row(&f, CARD).state, "running");
    assert_eq!(row(&f, "C00003").state, "ready");
    assert_eq!(row(&f, "C00004").hold_kind.as_deref(), Some("blocked"));
    assert!(
        read::list_attempts_for_card(&f.conn, SIBLING)
            .unwrap()
            .is_empty()
    );
    assert!(
        read::list_attempts_for_card(&f.conn, "C00005")
            .unwrap()
            .is_empty()
    );
    assert!(control::write_stop_file(&f.paths.stop_request(), clock.now()).unwrap());
    pool.finish(0, blocked());
    assert_eq!(resident.step(&mut judge).unwrap(), Step::Stopped);
    assert!(read::list_running_attempts(&f.conn).unwrap().is_empty());
}

/// A verifier that does something before it passes the change.
struct During<F>(F);

impl<F: FnMut() + Send> orch_engine::manager::ports::LiveJudge for During<F> {
    fn try_judge(&mut self, _: Review<'_>, _: &str) -> Result<Verdict, WorkerFailure> {
        (self.0)();
        Ok(pass())
    }
}

/// A clock that any thread can move.
#[derive(Default)]
struct Shared(AtomicU64);

impl Clock for Shared {
    fn now(&self) -> f64 {
        Fixed.now() + self.0.load(Ordering::SeqCst) as f64
    }
}

/// Wait, on a verifier's thread, until the manager has written what `count` counts.
fn written(db: &Path, count: &str) {
    let conn = Connection::open(db).unwrap();
    let started = std::time::Instant::now();
    while conn
        .query_row(count, [], |row| row.get::<_, i64>(0))
        .unwrap()
        == 0
    {
        assert!(started.elapsed().as_secs() < 30, "never: {count}");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

const THIRD_RUNS: &str = "SELECT count(*) FROM cards WHERE id='C00003' AND state='running'";

/// Step until the first card has a verdict.
fn judged<P: Pool>(
    f: &Registered,
    resident: &mut Resident<'_, P>,
    judge: &mut dyn orch_engine::manager::ports::LiveJudge,
) -> String {
    for _ in 0..4 {
        resident.step(judge).unwrap();
        if let Some(verdict) = work::latest_verdict_for_card(&f.conn, CARD).unwrap() {
            return verdict.verdict;
        }
    }
    panic!("no verdict: {}", row(f, CARD).state);
}

/// §17.3: a judge runs beside the workers. More of them start, and end, before it answers.
#[test]
fn workers_start_and_end_while_a_judge_runs() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = competing_cards();
    let pool = Script::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident.step(&mut Judges::default()).unwrap();
    pool.finish(0, pool.run(0, &f, Action::Write));
    let (db, end) = (f.paths.db(), Arc::clone(&pool.end_newest));
    let mut judge = During(move || {
        written(&db, THIRD_RUNS);
        end.store(true, Ordering::SeqCst);
        written(
            &db,
            "SELECT count(*) FROM cards WHERE id='C00003' AND state='held'",
        );
    });
    assert_eq!(judged(&f, &mut resident, &mut judge), "PASS");
    assert_eq!(row(&f, "C00003").hold_kind.as_deref(), Some("blocked"));
}

/// §17.5: a worker is shed while a judge runs, and the judge goes on.
#[test]
fn a_worker_is_shed_while_a_judge_runs() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = competing_cards();
    let clock = Shared::default();
    let critical = AtomicBool::new(false);
    let mut measure = || {
        let pressure = if critical.load(Ordering::SeqCst) {
            "critical"
        } else {
            "normal"
        };
        Some(Point::Mac(MacPoint {
            ts: clock.now(),
            pressure: pressure.into(),
            ..roomy_mac()
        }))
    };
    let pool = Script::default();
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
    resident.step(&mut Judges::default()).unwrap();
    pool.finish(0, pool.run(0, &f, Action::Write));
    let db = f.paths.db();
    let mut judge = During(|| {
        written(&db, THIRD_RUNS);
        critical.store(true, Ordering::SeqCst);
        clock.0.fetch_add(MAC_PERIOD_S as u64, Ordering::SeqCst);
        written(&db, "SELECT count(*) FROM events WHERE kind='shed'");
    });
    assert_eq!(judged(&f, &mut resident, &mut judge), "PASS");
    let starts = pool.starts.borrow();
    assert_eq!(starts[1].work().card.id, "C00003");
    assert_eq!(*pool.cancelled.borrow(), [starts[1].work().attempt_id]);
}

/// A card in review takes memory of its own beside the workers: without it the card waits
/// with that reason, and it goes on once there is room, before the worker ends.
#[test]
fn a_review_beside_a_worker_waits_for_its_own_memory() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = competing_cards();
    let clock = Manual(Cell::new(Fixed.now()));
    let peak = prior_peak("codex", CardKind::Chore, None, None);
    let room = Cell::new(2 * peak);
    let mut measure = || {
        Some(Point::Mac(MacPoint {
            ts: clock.now(),
            h: room.get() + Mode::Max.reserve(),
            ..roomy_mac()
        }))
    };
    let pool = Script::default();
    let mut judge = Judges::default();
    judge.results.push_back(pass());
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
    resident.step(&mut judge).unwrap();
    clock.0.set(clock.now() + MAX_WAIT_S);
    resident.step(&mut judge).unwrap();
    assert_eq!(resident.active(), 2);
    // Room for the worker that goes on, and for nothing else.
    room.set(peak);
    pool.finish(0, pool.run(0, &f, Action::Write));
    clock.0.set(clock.now() + MAX_WAIT_S);
    resident.step(&mut judge).unwrap();
    assert_eq!(resident.active(), 1);
    assert_eq!(row(&f, CARD).state, "checking");
    assert_eq!(reason(&f, CARD, clock.now()), "environment:admission");
    room.set(4 * peak);
    // The low point leaves the window that a decision looks back on.
    clock.0.set(clock.now() + H_WINDOW_S + MAC_PERIOD_S);
    assert_eq!(judged(&f, &mut resident, &mut judge), "PASS");
    assert_eq!(row(&f, "C00003").state, "running");
}

/// The room a finished card waits for is not given to a new worker while another finished card
/// is checked and judged.
#[test]
fn no_worker_starts_before_a_review_that_waits_for_memory() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = competing_cards();
    // With files of its own, C00005 is the worker that could start any time. The size is the one
    // that the fake worker expects.
    f.conn
        .execute_batch(
            "UPDATE cards SET spec = json_set(spec, '$.size_planned', 'standard');
             UPDATE cards SET spec = json_set(spec, '$.owns_paths[0]', 'five.txt')
             WHERE id = 'C00005';
             UPDATE lineages SET owns_paths = '[\"five.txt\"]' WHERE id = 'L5';",
        )
        .unwrap();
    let clock = Manual(Cell::new(Fixed.now()));
    let peak = prior_peak("codex", CardKind::Chore, None, None);
    let room = Cell::new(3 * peak);
    let mut measure = || {
        Some(Point::Mac(MacPoint {
            ts: clock.now(),
            h: room.get() + Mode::Max.reserve(),
            ..roomy_mac()
        }))
    };
    let pool = Script::default();
    let mut judge = Judges::default();
    judge.results.extend([pass(), pass()]);
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
    for _ in 0..3 {
        resident.step(&mut judge).unwrap();
        clock.0.set(clock.now() + MAX_WAIT_S);
    }
    assert_eq!(resident.active(), 3);
    // Two workers end. There is room for the third one, and for nothing else.
    room.set(peak);
    pool.finish(0, pool.run(0, &f, Action::Write));
    let change = Action::Change("three.txt", "draft\n", false);
    pool.finish(1, pool.run(1, &f, change));
    resident.step(&mut judge).unwrap();
    assert_eq!(resident.active(), 1);
    for id in [CARD, "C00003"] {
        assert_eq!(row(&f, id).state, "checking");
        assert_eq!(reason(&f, id, clock.now()), "environment:admission");
    }
    room.set(8 * peak);
    clock.0.set(clock.now() + H_WINDOW_S + MAC_PERIOD_S);
    assert_eq!(judged(&f, &mut resident, &mut judge), "PASS");
    assert_eq!(row(&f, "C00003").state, "checking");
    assert_eq!(row(&f, "C00005").state, "ready");
    assert_eq!(resident.active(), 1);
    // Once nobody waits for room, workers start again.
    for _ in 0..8 {
        if resident.active() == 2 {
            break;
        }
        resident.step(&mut judge).unwrap();
    }
    assert_eq!(resident.active(), 2);
}

/// The answer of a judge is not thrown away because a worker beside it used up the account.
#[test]
fn a_verdict_stands_when_a_worker_used_up_the_account_meanwhile() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = competing_cards();
    let pool = Script::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident.step(&mut Judges::default()).unwrap();
    pool.finish(0, pool.run(0, &f, Action::Write));
    let db = f.paths.db();
    let mut judge = During(move || {
        let mut conn = Connection::open(&db).unwrap();
        orch_store::write(&mut conn, |tx| {
            orch_store::routes::exhaust(tx, "anthropic:subscription", "", 9_999., Fixed.now())
        })
        .unwrap();
    });
    assert_eq!(judged(&f, &mut resident, &mut judge), "PASS");
}

/// §17.5: the first milestone's worker goes last, and among the others the one that got the
/// least done lately goes first, however old it is.
#[test]
fn shedding_spares_the_first_milestone_and_the_busiest_worker() {
    use orch_harness::event::{Event, EventBody, ToolUse};
    let Some(python) = pytest::python() else {
        return;
    };
    let f = competing_cards();
    f.conn
        .execute(
            "UPDATE cards SET spec = json_set(spec, '$.milestone', 'M1') WHERE id = 'C00004'",
            [],
        )
        .unwrap();
    let clock = Manual(Cell::new(Fixed.now()));
    let critical = Cell::new(false);
    let mut measure = || {
        Some(Point::Mac(MacPoint {
            ts: clock.now(),
            pressure: if critical.get() { "critical" } else { "normal" }.into(),
            ..roomy_mac()
        }))
    };
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
    resident.serve_humans(operate()).unwrap();
    for _ in 0..3 {
        resident.step(&mut judge).unwrap();
        clock.0.set(clock.now() + MAX_WAIT_S);
    }
    let started: Vec<_> = pool
        .starts
        .borrow()
        .iter()
        .map(|c| (c.work().card.id.clone(), c.work().attempt_id.to_owned()))
        .collect();
    let attempt = |card: &str| {
        let of_card = started.iter().find(|(id, _)| id == card);
        of_card.expect("a running card").1.clone()
    };
    let (first, third, fourth) = (attempt(CARD), attempt("C00003"), attempt("C00004"));
    let now = clock.now();
    let call = |attempt: &str, at: f64| {
        let tool = ToolUse {
            id: None,
            name: "Read".into(),
            input: serde_json::json!({"file_path": "a.rs"}),
        };
        let output = Output {
            at,
            line: String::new(),
            events: vec![Event::new("codex", EventBody::ToolUse(tool))],
        };
        (attempt.to_owned(), output)
    };
    // The oldest worker did the most in all, and the least lately.
    let old = std::iter::repeat_n(now - 350., 9);
    pool.heard
        .borrow_mut()
        .extend(old.chain([now - 9.]).map(|at| call(&first, at)));
    pool.heard
        .borrow_mut()
        .extend([now - 30., now - 20.].map(|at| call(&third, at)));
    critical.set(true);
    for _ in 0..3 {
        resident.step(&mut judge).unwrap();
        clock.0.set(clock.now() + SHED_INTERVAL_S);
    }
    assert_eq!(*pool.cancelled.borrow(), [first, third, fourth]);
}

/// §7.4: up to the person's number, workers start where the forecast of their growth would
/// refuse them, and no card starts beyond it before one ends.
#[test]
fn the_persons_number_of_workers_replaces_the_forecast() {
    let Some(python) = pytest::python() else {
        return;
    };
    let peak = prior_peak("codex", CardKind::Chore, None, None);
    for (policy, most) in [("", 0), ("[memory]\nmax_workers = 2\n", 2)] {
        let f = competing_cards();
        apply_policy(&f.conn, policy, 2);
        let clock = Manual(Cell::new(Fixed.now()));
        let mut measure = || {
            Some(Point::Mac(MacPoint {
                ts: clock.now(),
                // Room for the reserve, and for less than one expected worker above it.
                h: Mode::Max.reserve() + peak / 2,
                ..roomy_mac()
            }))
        };
        let pool = Script::default();
        let mut judge = Judges::default();
        let mut resident =
            Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
        for n in 0..4 {
            clock.0.set(Fixed.now() + f64::from(n) * MAX_WAIT_S);
            resident.step(&mut judge).unwrap();
        }
        assert_eq!(resident.active(), most, "{policy}");
        if most == 0 {
            assert_eq!(reason(&f, CARD, clock.now()), "environment:admission");
            continue;
        }
        assert_eq!(row(&f, "C00004").state, "ready");
        assert_eq!(reason(&f, "C00004", clock.now()), "order:worker_limit");
        // The number is reached, which is no lack of memory to report.
        let blocks: i64 = f
            .conn
            .query_row(
                "SELECT count(*) FROM events WHERE kind='admission_blocked'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(blocks, 0);
        pool.finish(1, blocked());
        clock.0.set(clock.now() + 1.);
        resident.step(&mut judge).unwrap();
        clock.0.set(clock.now() + MAX_WAIT_S);
        resident.step(&mut judge).unwrap();
        assert_eq!(resident.active(), 2);
        assert_eq!(row(&f, "C00004").state, "running");
    }
}

/// §7.4: the number stands in for the forecast alone. What is measured still keeps a worker
/// from starting.
#[test]
fn the_persons_number_does_not_override_what_is_measured() {
    let Some(python) = pytest::python() else {
        return;
    };
    let short: [fn(&mut MacPoint); 4] = [
        |p| p.h = Mode::Max.reserve() - 1,
        |p| p.pressure = "critical".into(),
        |p| p.compressor_ratio = Some(0.7),
        |p| p.disk_free = Some(1 << 30),
    ];
    for lack in short {
        let f = Registered::new();
        apply_policy(&f.conn, "[memory]\nmax_workers = 8\n", 2);
        let clock = Manual(Cell::new(Fixed.now()));
        let mut measure = || {
            let mut point = MacPoint {
                ts: clock.now(),
                ..roomy_mac()
            };
            lack(&mut point);
            Some(Point::Mac(point))
        };
        let pool = Script::default();
        let mut judge = Judges::default();
        let mut resident =
            Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
        resident.step(&mut judge).unwrap();
        assert_eq!(resident.active(), 0);
        assert_eq!(reason(&f, CARD, clock.now()), "environment:admission");
    }
}

/// §17.3: what workers of this machine really took decides how many fit, once there are
/// enough of them. A stopped or cut-short worker is no measurement.
#[test]
fn admission_learns_from_the_workers_that_came_to_their_end() {
    let Some(python) = pytest::python() else {
        return;
    };
    let peaks = |f: &Registered| {
        read::kv_get(&f.conn, "worker_peak:codex:chore")
            .unwrap()
            .map_or(0, |v| v.as_array().unwrap().len())
    };
    let small = 100 << 20;
    let mut f = competing_cards();
    orch_store::write(&mut f.conn, |tx| {
        let seen = vec![small; 19];
        orch_store::write::kv_set(tx, "worker_peak:codex:chore", &serde_json::json!(seen), 1.0)
    })
    .unwrap();
    let clock = Manual(Cell::new(Fixed.now()));
    let peak = prior_peak("codex", CardKind::Chore, None, None);
    // Room for one worker of the expected size, or for many of the measured one.
    let mut measure = || {
        Some(Point::Mac(MacPoint {
            ts: clock.now(),
            h: Mode::Max.reserve() + peak + peak / 2,
            ..roomy_mac()
        }))
    };
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
    let mut tick = |resident: &mut Resident<'_, &Script>, seconds: f64| {
        clock.0.set(clock.now() + seconds);
        resident.step(&mut judge).unwrap();
    };
    tick(&mut resident, 0.);
    tick(&mut resident, MAX_WAIT_S);
    assert_eq!(resident.active(), 1);
    let measured = |index: usize, bytes: i64| {
        let id = pool.starts.borrow()[index].work().attempt_id.to_owned();
        *pool.samples.borrow_mut() = vec![(id, bytes)];
    };
    // Cut short by its route: not a measurement.
    measured(0, small);
    tick(&mut resident, MAC_PERIOD_S);
    pool.finish(0, WorkResult::Infra(WorkerFailure::Timeout));
    tick(&mut resident, 1.);
    assert_eq!(peaks(&f), 19);
    // The next one ends by itself, and its highest measurement counts, not its last.
    tick(&mut resident, MAX_WAIT_S);
    assert_eq!(resident.active(), 1);
    for bytes in [small / 2, small, small / 4] {
        measured(1, bytes);
        tick(&mut resident, MAC_PERIOD_S);
    }
    pool.finish(1, blocked());
    tick(&mut resident, 1.);
    assert_eq!(peaks(&f), 20);
    assert_eq!(
        read::kv_get(&f.conn, "worker_peak:codex:chore")
            .unwrap()
            .unwrap()[19],
        small
    );
    pool.samples.borrow_mut().clear();
    for _ in 0..2 {
        tick(&mut resident, MAX_WAIT_S);
    }
    // All three that share no path or lineage.
    assert_eq!(resident.active(), 3);
    // A turn cut at its time limit or output cap ends as a failed one: no measurement either.
    measured(2, small);
    tick(&mut resident, MAC_PERIOD_S);
    pool.finish(2, WorkResult::Failed("worker task failed".into()));
    tick(&mut resident, 1.);
    assert_eq!(peaks(&f), 20);
}

/// §17.3: workers measured larger than all the memory the machine has free do not keep the
/// first worker from starting, or none would ever end to bring the measurements down.
#[test]
fn measurements_larger_than_the_machine_still_let_one_worker_run() {
    let Some(python) = pytest::python() else {
        return;
    };
    let mut f = competing_cards();
    orch_store::write(&mut f.conn, |tx| {
        let seen = vec![64_i64 << 30; 20];
        orch_store::write::kv_set(tx, "worker_peak:codex:chore", &serde_json::json!(seen), 1.0)
    })
    .unwrap();
    let clock = Manual(Cell::new(Fixed.now()));
    let mut measure = || {
        Some(Point::Mac(MacPoint {
            ts: clock.now(),
            h: 16 << 30,
            ..roomy_mac()
        }))
    };
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
    for n in 0..4 {
        clock.0.set(Fixed.now() + f64::from(n) * MAX_WAIT_S);
        resident.step(&mut judge).unwrap();
    }
    assert_eq!(resident.active(), 1);
}

/// §17.5: after a shed the place keeps room for two average workers before it fills again,
/// under the person's number too.
#[test]
fn the_persons_number_keeps_the_gap_after_a_shed() {
    let Some(python) = pytest::python() else {
        return;
    };
    let peak = prior_peak("codex", CardKind::Chore, None, None);
    for (spare, again) in [(peak, 0), (3 * peak, 1)] {
        let f = Registered::new();
        apply_policy(&f.conn, "[memory]\nmax_workers = 1\n", 2);
        let clock = Manual(Cell::new(Fixed.now()));
        let critical = Cell::new(false);
        let mut measure = || {
            Some(Point::Mac(MacPoint {
                ts: clock.now(),
                h: Mode::Max.reserve() + spare,
                pressure: if critical.get() { "critical" } else { "normal" }.into(),
                ..roomy_mac()
            }))
        };
        let pool = Script::default();
        let mut judge = Judges::default();
        let mut resident =
            Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
        resident.step(&mut judge).unwrap();
        assert_eq!(resident.active(), 1);
        let id = pool.starts.borrow()[0].work().attempt_id.to_owned();
        *pool.samples.borrow_mut() = vec![(id, 100 << 20)];
        critical.set(true);
        clock.0.set(clock.now() + MAC_PERIOD_S);
        resident.step(&mut judge).unwrap();
        assert!(pool.starts.borrow()[0].stop_requested());
        pool.finish(0, WorkResult::Stopped { tree: None });
        clock.0.set(clock.now() + 1.);
        resident.step(&mut judge).unwrap();
        assert_eq!(resident.active(), 0);
        critical.set(false);
        // Well past the first rest of five minutes.
        for _ in 0..250 {
            clock.0.set(clock.now() + MAC_PERIOD_S);
            resident.step(&mut judge).unwrap();
        }
        assert_eq!(resident.active(), again, "{spare} bytes above the reserve");
    }
}

/// §17.3: low disk clears the kept worktrees even while the person's number is reached and no
/// card asks for admission.
#[test]
fn low_disk_clears_kept_worktrees_while_the_number_is_reached() {
    let Some(python) = pytest::python() else {
        return;
    };
    let mut f = competing_cards();
    apply_policy(&f.conn, "[memory]\nmax_workers = 1\n", 2);
    let clock = Manual(Cell::new(Fixed.now()));
    let low = Cell::new(false);
    let mut measure = || {
        Some(Point::Mac(MacPoint {
            ts: clock.now(),
            disk_free: if low.get() {
                Some(1 << 30)
            } else {
                roomy_mac().disk_free
            },
            ..roomy_mac()
        }))
    };
    let pool = Script::default();
    let mut judge = Judges::default();
    let kept = f.paths.root.join("worktrees").join("A00099");
    std::fs::create_dir_all(&kept).unwrap();
    let now = clock.now();
    orch_store::write(&mut f.conn, |tx| {
        let rec = serde_json::json!({"A00099": {"card": "C00004", "at": now}});
        orch_store::write::kv_set(tx, "attempts:kept_worktrees", &rec, now)
    })
    .unwrap();
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
    resident.step(&mut judge).unwrap();
    assert_eq!(resident.active(), 1);
    // The card it belongs to is not finished, so only the lack of disk takes it.
    assert!(kept.exists());
    low.set(true);
    clock.0.set(clock.now() + MAX_WAIT_S);
    resident.step(&mut judge).unwrap();
    assert!(!kept.exists());
}

#[test]
fn a_completion_must_match_both_the_claim_and_the_stored_attempt() {
    let Some(python) = pytest::python() else {
        return;
    };
    for changed_db in [false, true] {
        let f = Registered::new();
        let pool = Script::default();
        let mut judge = Judges::default();
        let mut measure = available;
        let mut resident =
            Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
        resident.step(&mut judge).unwrap();
        let mut done = pool.completion(0, WorkResult::Failed("stale".into()));
        if changed_db {
            assert_eq!(
                f.conn
                    .execute(
                        "UPDATE attempts SET offering_id=? WHERE id=?",
                        (SECOND, &done.attempt_id)
                    )
                    .unwrap(),
                1
            );
        } else {
            done.card_id = SIBLING.into();
        }
        let before = read::list_running_attempts(&f.conn).unwrap();
        assert_eq!(before.len(), 1);
        pool.done.borrow_mut().push_back(done);
        assert!(resident.step(&mut judge).is_err());
        assert_eq!(row(&f, CARD).state, "running");
        assert_eq!(row(&f, SIBLING).state, "waiting");
        assert_eq!(read::list_running_attempts(&f.conn).unwrap(), before);
        assert!(
            work::attempt_end_mark(&f.conn, &before[0].id)
                .unwrap()
                .is_none()
        );
        assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
    }
}

/// Reap an orphaned worker on another thread, as init would, and hand back its status.
fn reap(mut child: std::process::Child) -> std::sync::mpsc::Receiver<std::process::ExitStatus> {
    let (done, status) = std::sync::mpsc::channel();
    std::thread::spawn(move || done.send(child.wait().unwrap()));
    status
}

/// Date the attempt by the wall clock at `began`, taken just before its worker started.
/// `Fixed` dates it in 1970, so every process of this user would be searched without a
/// recorded group, and on Linux one that is not dumpable (its directory unreadable) would
/// keep the attempt unresolved.
fn began_at(f: &Registered, attempt: &str, began: f64) {
    let changed = f
        .conn
        .execute(
            "UPDATE attempts SET started_at=? WHERE id=?",
            (began, attempt),
        )
        .unwrap();
    assert_eq!(changed, 1);
}

#[test]
fn an_unstoppable_worker_prevents_recovery_from_sending_a_second_attempt() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident.step(&mut judge).unwrap();
    let attempt = pool.starts.borrow()[0].work().attempt_id.to_owned();
    let dir = f.paths.root.join("worktrees").join(&attempt);
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    // A process of this attempt in the manager's own group (here the test's). Stopping
    // that group would stop the manager too, so recovery must leave it alone and refuse.
    let began = epoch_now();
    let mut child = std::process::Command::new("/bin/sh")
        .args(["-c", "exec sleep 60"])
        .current_dir(&dir)
        .spawn()
        .unwrap();
    // SAFETY: getpgrp cannot fail.
    let own = i64::from(unsafe { libc::getpgrp() });
    pool.groups.borrow_mut().push((attempt.clone(), own));
    resident.step(&mut judge).unwrap();
    drop(resident);
    began_at(&f, &attempt, began);
    let opened = Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).map(drop);
    let alive = child.try_wait().unwrap().is_none();
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(alive);
    assert!(opened.is_err());
    assert!(dir.is_dir());
    assert_eq!(row(&f, CARD).state, "running");
    assert!(
        read::get_attempt(&f.conn, &attempt)
            .unwrap()
            .unwrap()
            .ended_at
            .is_none()
    );
    assert_eq!(pool.starts.borrow().len(), 1);

    // Once it has ended, recovery goes ahead without a second attempt.
    pool.busy.set(true);
    let mut restarted =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    restarted.step(&mut judge).unwrap();
    let old = read::get_attempt(&f.conn, &attempt).unwrap().unwrap();
    assert_eq!(old.outcome.as_deref(), Some("superseded"));
    assert!(!old.counts_as_failure);
    // The superseded attempt was never measured, so it is not stored as free (§12).
    assert_eq!(tokens(&f, &attempt), (None, None));
    assert_eq!(pool.starts.borrow().len(), 1);
}

/// Nothing but a new start tells orch that the person logged in again or that the model is back.
#[test]
fn a_route_without_a_login_or_a_model_is_tried_again_after_a_restart() {
    let Some(python) = pytest::python() else {
        return;
    };
    for why in ["worker login required", "requested model unavailable"] {
        returns_after_a_restart(&python, why);
    }
}

fn returns_after_a_restart(python: &Path, why: &str) {
    let f = Registered::new();
    for (id, why) in [(WRITER, why), (SECOND, "unexpected CLI behavior")] {
        let changed = f
            .conn
            .execute(
                "UPDATE offerings SET disabled = 1, disabled_reason = ?2 WHERE id = ?1",
                (id, why),
            )
            .unwrap();
        assert_eq!(changed, 1, "{id}");
    }
    let pool = Script::default();
    let mut measure = available;
    drop(Resident::open(&f.paths, "R1", python, &pool, &mut measure, &Fixed).unwrap());

    let off = orch_store::routes::unavailable(&f.conn, Fixed.now())
        .unwrap()
        .disabled;
    assert!(!off.contains(WRITER), "{why}");
    assert!(off.contains(SECOND), "the same CLI would drift again");
    let told: Vec<String> = f
        .conn
        .prepare(
            "SELECT json_extract(subject_ids, '$.offering') FROM events \
             WHERE kind = 'offering_enabled'",
        )
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(told, [WRITER]);
}

/// A process in its own group working in `dir`, as a worker or someone's editor would.
fn in_group(dir: &std::path::Path) -> std::process::Child {
    use std::os::unix::process::CommandExt;
    std::process::Command::new("/bin/sh")
        .args(["-c", "exec sleep 60"])
        .current_dir(dir)
        .process_group(0)
        .spawn()
        .unwrap()
}

/// The start of a process this test started, as the launcher records it: mach absolute
/// time on macOS, clock ticks since boot (field 22 of its stat) on Linux.
fn born(pid: u32) -> u64 {
    let pid = i32::try_from(pid).unwrap();
    #[cfg(target_os = "macos")]
    {
        // SAFETY: rusage_info_v0 holds only integers and a byte array: all zeroes is valid.
        let mut info: libc::rusage_info_v0 = unsafe { std::mem::zeroed() };
        // SAFETY: flavor RUSAGE_INFO_V0 writes one rusage_info_v0 into this local record
        // and keeps no pointer.
        let read =
            unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V0, (&raw mut info).cast()) };
        assert_eq!(read, 0);
        info.ri_proc_start_abstime
    }
    #[cfg(not(target_os = "macos"))]
    {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        let fields = &stat[stat.rfind(')').unwrap() + 1..];
        fields
            .split_ascii_whitespace()
            .nth(19)
            .unwrap()
            .parse()
            .unwrap()
    }
}

/// Leave the record the launcher writes beside the store right after it spawns an
/// attempt's worker, as a crashed manager leaves it: the manager, card, attempt, worker
/// and its start, then the store's device and inode.
fn launch_record(f: &Registered, attempt: &str, worker: u32, born: u64) {
    use std::io::Write;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let db = f.paths.db().symlink_metadata().unwrap();
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(f.paths.root.join(format!(".worker-{attempt}")))
        .unwrap();
    let manager = std::process::id();
    let (dev, ino) = (db.dev(), db.ino());
    writeln!(
        file,
        "{manager} {CARD} {attempt} {worker} {born} {dev} {ino}"
    )
    .unwrap();
}

#[test]
fn without_a_recorded_group_a_process_in_the_worktree_holds_recovery() {
    holds_recovery(false);
}

#[test]
fn a_launch_record_under_a_reused_worker_id_holds_recovery() {
    holds_recovery(true);
}

/// No group in the store, and no launcher record or, when `reused`, one whose worker
/// ended and whose id went to the process now in the worktree.
fn holds_recovery(reused: bool) {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident.step(&mut judge).unwrap();
    let attempt = pool.starts.borrow()[0].work().attempt_id.to_owned();
    let dir = f.paths.root.join("worktrees").join(&attempt);
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    // The manager dies with neither the store nor the launcher holding a live group for
    // the attempt. A process of ours works in its worktree: the worker, or an editor
    // someone opened there after the crash. Nothing tells them apart, so it is left alone.
    let began = epoch_now();
    let mut editor = in_group(&dir);
    if reused {
        // The record names the editor's id with the worker's earlier start.
        launch_record(&f, &attempt, editor.id(), born(editor.id()) - 1);
    }
    drop(resident);
    began_at(&f, &attempt, began);
    assert_eq!(
        read::get_attempt(&f.conn, &attempt).unwrap().unwrap().pgid,
        None
    );
    pool.busy.set(true);
    let opened = Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).map(drop);
    let alive = editor.try_wait().unwrap().is_none();
    editor.kill().unwrap();
    editor.wait().unwrap();
    assert!(alive);
    assert!(opened.is_err());
    assert_eq!(row(&f, CARD).state, "running");
    let held = read::get_attempt(&f.conn, &attempt).unwrap().unwrap();
    assert!(held.ended_at.is_none());

    // Once it has ended, recovery goes ahead without a second attempt.
    let mut restarted =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    restarted.step(&mut judge).unwrap();
    let old = read::get_attempt(&f.conn, &attempt).unwrap().unwrap();
    assert_eq!(old.outcome.as_deref(), Some("superseded"));
    assert!(!old.counts_as_failure);
    assert_eq!(pool.starts.borrow().len(), 1);
    // Its directory is kept for inspection and swept later, like a failed final snapshot.
    let kept = read::kv_get(&f.conn, "attempts:kept_worktrees")
        .unwrap()
        .unwrap();
    assert_eq!(kept[attempt.as_str()]["card"], CARD);
    assert!(dir.is_dir());
}

#[test]
fn a_worker_left_before_its_group_was_recorded_is_found_by_its_launch_record() {
    use std::os::unix::process::ExitStatusExt;

    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident.step(&mut judge).unwrap();
    let attempt = pool.starts.borrow()[0].work().attempt_id.to_owned();
    let dir = f.paths.root.join("worktrees").join(&attempt);
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    // The manager dies after the launcher recorded its worker and before the store held
    // the worker's group. Later someone opens an editor in the same worktree.
    let began = epoch_now();
    let child = in_group(&dir);
    launch_record(&f, &attempt, child.id(), born(child.id()));
    let editor = in_group(&dir);
    let editor_group = i32::try_from(editor.id()).unwrap();
    drop(resident);
    let reaper = reap(child);
    let editor = reap(editor);
    began_at(&f, &attempt, began);
    assert_eq!(
        read::get_attempt(&f.conn, &attempt).unwrap().unwrap().pgid,
        None
    );

    pool.busy.set(true);
    let opened = Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed);
    let ended = editor
        .recv_timeout(std::time::Duration::from_millis(200))
        .ok();
    if ended.is_none() {
        // SAFETY: a plain signal to the group of the editor this test started.
        unsafe {
            libc::killpg(editor_group, libc::SIGKILL);
        }
        editor.recv().unwrap();
    }
    let mut restarted = opened.unwrap();
    let status = reaper
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the orphaned worker is still running");
    assert_eq!(status.signal(), Some(libc::SIGKILL));
    assert_eq!(ended, None, "the editor was taken for the worker");
    restarted.step(&mut judge).unwrap();
    let old = read::get_attempt(&f.conn, &attempt).unwrap().unwrap();
    assert_eq!(old.outcome.as_deref(), Some("superseded"));
    assert!(!old.counts_as_failure);
    assert_eq!(pool.starts.borrow().len(), 1);
    // Its directory is kept for inspection and swept later, like a failed final snapshot.
    let kept = read::kv_get(&f.conn, "attempts:kept_worktrees")
        .unwrap()
        .unwrap();
    assert_eq!(kept[attempt.as_str()]["card"], CARD);
    assert!(dir.is_dir());
}

#[test]
fn restart_replays_the_durable_end_mark_after_a_failed_close() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident.step(&mut judge).unwrap();
    // DN-15. The end mark commits first. Only the close transaction aborts.
    f.conn
        .execute_batch(
            "CREATE TRIGGER reject_close BEFORE UPDATE OF ended_at ON attempts
         BEGIN SELECT RAISE(ABORT, 'failed close'); END;",
        )
        .unwrap();
    pool.finish(0, blocked());
    assert!(resident.step(&mut judge).is_err());
    drop(resident);
    let pending = read::list_running_attempts(&f.conn).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(row(&f, CARD).state, "running");
    let mark = work::attempt_end_mark(&f.conn, &pending[0].id)
        .unwrap()
        .unwrap();
    assert_eq!(mark["blocked_reason"], "missing_env");
    f.conn.execute_batch("DROP TRIGGER reject_close").unwrap();
    let mut restarted =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    restarted.step(&mut judge).unwrap();
    assert!(read::list_running_attempts(&f.conn).unwrap().is_empty());
    assert_eq!(row(&f, CARD).hold_kind.as_deref(), Some("blocked"));
    assert_eq!(pool.starts.borrow().len(), 1);
    assert_eq!(
        read::list_attempts_for_card(&f.conn, CARD).unwrap().len(),
        1
    );
    // The replayed end carries no usage, so the attempt counts as unmeasured (§12).
    assert_eq!(tokens(&f, &pending[0].id), (None, None));
    assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
}

#[test]
fn a_worker_group_left_by_a_crashed_manager_is_stopped_and_recovered() {
    use std::os::unix::process::{CommandExt, ExitStatusExt};

    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident.step(&mut judge).unwrap();
    let attempt = pool.starts.borrow()[0].work().attempt_id.to_owned();
    let dir = f.paths.root.join("worktrees").join(&attempt);
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    // A worker of this attempt in its own group. Like Codex, it names its worktree only
    // as its working directory, never on its command line.
    let child = std::process::Command::new("/bin/sh")
        .args(["-c", "exec sleep 60"])
        .current_dir(&dir)
        .process_group(0)
        .spawn()
        .unwrap();
    let pgid = i64::from(child.id());
    pool.groups.borrow_mut().push((attempt.clone(), pgid));
    resident.step(&mut judge).unwrap();
    let row = read::get_attempt(&f.conn, &attempt).unwrap().unwrap();
    assert_eq!(row.pgid, Some(pgid));
    // The manager dies; its worker lives on.
    drop(resident);
    let reaper = reap(child);

    pool.busy.set(true);
    let mut restarted =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    let status = reaper
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the orphaned worker is still running");
    assert_eq!(status.signal(), Some(libc::SIGKILL));
    restarted.step(&mut judge).unwrap();
    let old = read::get_attempt(&f.conn, &attempt).unwrap().unwrap();
    assert_eq!(old.outcome.as_deref(), Some("superseded"));
    assert_eq!(pool.starts.borrow().len(), 1);
    // It ran, and what it used is gone with the first manager.
    assert_eq!(ledger(&f.conn), [(attempt, "chore".to_owned(), 0)]);
}

#[test]
fn a_restart_tells_how_a_lost_turn_ended_and_clears_its_report() {
    let Some(python) = pytest::python() else {
        return;
    };
    for (reason, told) in [
        (
            "deadline",
            "manager restarted; the worker was ended at its own deadline",
        ),
        (
            "parent_gone",
            "manager restarted; the worker ended after its manager was gone",
        ),
        // Its deadline process was killed too, so nobody knows more.
        ("running", "manager restarted"),
    ] {
        let f = Registered::new();
        let pool = Script::default();
        let mut judge = Judges::default();
        let mut measure = available;
        let mut resident =
            Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
        resident.step(&mut judge).unwrap();
        let attempt = pool.starts.borrow()[0].work().attempt_id.to_owned();
        drop(resident);
        let report = f.paths.root.join("attempts").join(&attempt);
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&report)
            .unwrap();
        fs::write(
            report.join("selfdeadline.json"),
            json!({"version":2, "reason":reason}).to_string(),
        )
        .unwrap();

        drop(Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap());
        let old = read::get_attempt(&f.conn, &attempt).unwrap().unwrap();
        assert_eq!(old.outcome.as_deref(), Some("superseded"));
        assert_eq!(old.reason.as_deref(), Some(told));
        let finished = read::list_events(&f.conn, None, None, 100)
            .unwrap()
            .into_iter()
            .find(|e| e.kind == "attempt_finished")
            .unwrap();
        assert_eq!(finished.payload["reason"], told);
        assert!(!report.exists(), "{reason}");
    }
}

#[test]
fn broken_path_rules_are_told_while_the_worker_runs_and_survive_a_crash() {
    let Some(python) = pytest::python() else {
        return;
    };
    for crash in [false, true] {
        let f = Registered::new();
        let pool = Script::default();
        let mut judge = Judges::default();
        let mut measure = available;
        let mut resident =
            Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
        let began = epoch_now();
        resident.step(&mut judge).unwrap();
        let claim = Arc::clone(&pool.starts.borrow()[0]);
        let attempt = claim.work().attempt_id.to_owned();
        let worktrees = f.paths.root.join("worktrees");
        let (release, held) = std::sync::mpsc::channel();
        let mut worker = CliWorker {
            adapter: Straying::new(held),
            worktrees: worktrees.clone(),
        };
        let told = || -> Vec<_> {
            read::list_events(&f.conn, None, None, 200)
                .unwrap()
                .into_iter()
                .filter(|e| e.kind == "scope_violation")
                .map(|e| e.payload)
                .collect()
        };
        let first = json!({"rule":"outside_owns", "path":"other/a.txt"});
        let result = std::thread::scope(|scope| {
            // Dropped by a failed assertion too, so that the worker always ends.
            let release = release;
            let turn = scope.spawn(|| worker.run(claim.work()));
            let start = std::time::Instant::now();
            while told().is_empty() && start.elapsed().as_secs() < 30 {
                resident.step(&mut judge).unwrap();
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            assert_eq!(told(), std::slice::from_ref(&first));
            let running = read::get_attempt(&f.conn, &attempt).unwrap().unwrap();
            assert!(running.ended_at.is_none());
            release.send(()).unwrap();
            turn.join().unwrap()
        });
        pool.busy.set(true);
        if crash {
            drop(resident);
            began_at(&f, &attempt, began);
            // What the worker of a dead manager leaves, with a file git does not take.
            let left = worktrees.join(&attempt);
            fs::DirBuilder::new().mode(0o700).create(&left).unwrap();
            fs::write(left.join(".gitignore"), "notes.txt\n").unwrap();
            fs::write(left.join("notes.txt"), "work\n").unwrap();
            drop(Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap());
        } else {
            pool.finish(0, result);
            resident.step(&mut judge).unwrap();
        }
        let handoff = read::kv_get(&f.conn, &format!("card:{CARD}:handoff"))
            .unwrap()
            .unwrap();
        let broken = handoff["scope_violations"].as_array().unwrap();
        assert_eq!(broken[0], json!(["outside_owns", "other/a.txt"]));
        let told = told();
        assert_eq!(told[0], first);
        if crash {
            assert_eq!((broken.len(), told.len()), (1, 1));
            assert_eq!(handoff["uncollected_files"]["paths"], json!(["notes.txt"]));
        } else {
            // The end tells only what is new, ten events of it, and how many it left out.
            assert_eq!((broken.len(), told.len()), (13, 11));
            assert_eq!(told[1]["path"], "other/b10.txt");
            assert_eq!(told[10]["more"], 2);
        }
    }
}

#[test]
fn a_reused_group_id_is_left_alone_and_does_not_block_recovery() {
    use std::os::unix::process::CommandExt;

    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident.step(&mut judge).unwrap();
    let attempt = pool.starts.borrow()[0].work().attempt_id.to_owned();
    // Another program now holds the recorded group id.
    let mut stranger = std::process::Command::new("/bin/sh")
        .args(["-c", "sleep 300"])
        .process_group(0)
        .spawn()
        .unwrap();
    let pgid = i64::from(stranger.id());
    pool.groups.borrow_mut().push((attempt.clone(), pgid));
    resident.step(&mut judge).unwrap();
    drop(resident);

    pool.busy.set(true);
    let opened = Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed);
    let alive = stranger.try_wait().unwrap().is_none();
    stranger.kill().unwrap();
    stranger.wait().unwrap();
    assert!(alive);
    opened.unwrap().step(&mut judge).unwrap();
    let old = read::get_attempt(&f.conn, &attempt).unwrap().unwrap();
    assert_eq!(old.outcome.as_deref(), Some("superseded"));
}

#[test]
fn a_program_under_the_group_id_of_an_ended_worker_does_not_hold_its_card() {
    use std::os::unix::process::CommandExt;

    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let pool = Script::default();
    let mut judge = Judges::default();
    judge.results.push_back(pass());
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    let mut stranger = std::process::Command::new("/bin/sh")
        .args(["-c", "sleep 300"])
        .process_group(0)
        .spawn()
        .unwrap();
    pool.start_group.set(Some(stranger.id().into()));
    resident.step(&mut judge).unwrap();
    pool.finish(
        0,
        pool.run(0, &f, Action::Change("notes.txt", "draft\n", false)),
    );
    pool.busy.set(true);
    for _ in 0..6 {
        resident.step(&mut judge).unwrap();
    }
    let alive = stranger.try_wait().unwrap().is_none();
    stranger.kill().unwrap();
    stranger.wait().unwrap();
    assert!(alive);
    let attempt = pool.starts.borrow()[0].work().attempt_id.to_owned();
    let ended = read::get_attempt(&f.conn, &attempt).unwrap().unwrap();
    assert_eq!(ended.pgid, Some(stranger.id().into()));
    assert_eq!(row(&f, CARD).state, "merged");
}

#[test]
fn restart_holds_reassignment_when_a_trusted_live_worker_changed_cwd_outside_its_worktree() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident.step(&mut judge).unwrap();
    let attempt = pool.starts.borrow()[0].work().attempt_id.to_owned();
    let worktree = f.paths.root.join("worktrees").join(&attempt);
    let elsewhere = f.paths.root.join("elsewhere");
    fs::DirBuilder::new().mode(0o700).create(&worktree).unwrap();
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&elsewhere)
        .unwrap();
    let began = epoch_now();
    // Simulate a live worker whose group and trusted launch record match, but whose cwd
    // moved outside its attempt worktree before the earlier manager died.
    let child = in_group(&elsewhere);
    let pgid = i64::from(child.id());
    let group = i32::try_from(pgid).unwrap();
    launch_record(&f, &attempt, child.id(), born(child.id()));
    pool.groups.borrow_mut().push((attempt.clone(), pgid));
    resident.step(&mut judge).unwrap();
    drop(resident);
    let reaper = reap(child);
    began_at(&f, &attempt, began);

    pool.busy.set(true);
    let held = Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed);
    assert!(
        held.is_err(),
        "restart must hold reassignment while the trusted worker is still alive"
    );
    // Nothing outside the worktree was signalled.
    assert!(
        reaper
            .recv_timeout(std::time::Duration::from_millis(150))
            .is_err()
    );
    // Once that worker exits, restart recovers cleanly.
    // SAFETY: plain signal to the group this test spawned.
    unsafe {
        libc::killpg(group, libc::SIGKILL);
    }
    reaper.recv().unwrap();
    let mut restarted =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    restarted.step(&mut judge).unwrap();
    let old = read::get_attempt(&f.conn, &attempt).unwrap().unwrap();
    assert_eq!(old.outcome.as_deref(), Some("superseded"));
    assert_eq!(pool.starts.borrow().len(), 1);
}

/// The human socket's options for a test: every peer may operate.
fn operate() -> orch_engine::human::server::ServerOptions {
    use orch_engine::human::server::{PeerContext, ServerOptions};
    use orch_engine::peercheck::{PeerLevel, PeerVerdict};
    ServerOptions::new(Arc::new(|_: &std::os::unix::net::UnixStream| {
        PeerContext::new(
            None,
            PeerVerdict {
                level: PeerLevel::Operate,
                reasons: Vec::new(),
                agent: None,
            },
        )
    }))
}

/// One request over the manager's human socket and its answer, from a screen that greets with the
/// engine's own contract version.
fn ask(socket: &std::path::Path, line: &str) -> serde_json::Value {
    let version = orch_contract::CONTRACT_VERSION;
    let hello =
        format!(r#"{{"v":1,"id":"h","op":"ux_hello","args":{{"contract_version":"{version}"}}}}"#);
    answers(socket, &[&hello, line]).pop().unwrap()
}

/// The answers to `lines`, sent one after the other over one connection.
fn answers(socket: &std::path::Path, lines: &[&str]) -> Vec<serde_json::Value> {
    use std::io::{BufRead, Write};
    let mut c = std::os::unix::net::UnixStream::connect(socket).unwrap();
    c.set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .unwrap();
    let mut read = std::io::BufReader::new(c.try_clone().unwrap());
    let one = |line: &&str| {
        c.write_all(format!("{line}\n").as_bytes()).unwrap();
        let mut answer = String::new();
        read.read_line(&mut answer).unwrap();
        serde_json::from_str(&answer).unwrap()
    };
    lines.iter().map(one).collect()
}

/// Ask for the snapshot until the first card's line is at the stage `key`. Its arguments.
fn at_stage(socket: &std::path::Path, key: &str, done: Option<i64>) -> serde_json::Value {
    let started = std::time::Instant::now();
    loop {
        let snapshot = ask(socket, SNAPSHOT);
        let stage = &snapshot["result"]["cards"][0]["activity"]["stage"];
        let args = &stage["args"];
        if stage["key"] == key && done.is_none_or(|n| args["done"] == n) {
            return args.clone();
        }
        assert!(started.elapsed().as_secs() < 30, "never at {key}: {stage}");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

const SNAPSHOT: &str = r#"{"v":1,"id":"q-1","op":"ux_query","args":{"name":"snapshot"}}"#;

fn act_line(action: &str) -> String {
    format!(
        r#"{{"v":1,"id":"a-1","op":"ux_act","args":{{"request_id":"r-1","action":"{action}","item_id":null,"target":null,"params":{{"kind":"{action}","scope":"all"}},"expect":{{}}}}}}"#
    )
}

#[test]
fn a_person_is_answered_while_the_verifier_runs() {
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    /// Holds the verifier's answer until the test lets it go.
    struct Slow {
        entered: mpsc::Sender<()>,
        gate: mpsc::Receiver<()>,
    }
    impl orch_engine::manager::ports::LiveJudge for Slow {
        fn try_judge(&mut self, _: Review<'_>, _: &str) -> Result<Verdict, WorkerFailure> {
            self.entered.send(()).unwrap();
            self.gate.recv_timeout(Duration::from_secs(30)).unwrap();
            Ok(pass())
        }
    }

    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident.serve_humans(operate()).unwrap();
    let socket = f.paths.human_socket();
    assert_eq!(ask(&socket, SNAPSHOT)["result"]["counters"]["running"], 0);
    resident.step(&mut judge).unwrap();
    // Each step brings the screens' feed up to date.
    assert_eq!(ask(&socket, SNAPSHOT)["result"]["counters"]["running"], 1);
    pool.finish(0, pool.run(0, &f, Action::Write));
    let (entered, judging) = mpsc::channel();
    let (open, gate) = mpsc::channel();
    let mut slow = Slow { entered, gate };
    let person = std::thread::spawn({
        let socket = socket.clone();
        move || {
            judging.recv_timeout(Duration::from_secs(30)).unwrap();
            let snapshot = ask(&socket, SNAPSHOT);
            let started = Instant::now();
            let stop = ask(&socket, &act_line("stop"));
            let took = started.elapsed();
            // The feed shows the stop before the verifier returns.
            let after = ask(&socket, SNAPSHOT);
            open.send(()).unwrap();
            (snapshot, stop, took, after)
        }
    });
    resident.step(&mut slow).unwrap();
    let (snapshot, stop, took, after) = person.join().unwrap();
    assert_eq!(snapshot["ok"], true, "{snapshot}");
    // Published before the verifier started: the card is shown judging, not running.
    assert_eq!(snapshot["result"]["counters"]["judging"], 1, "{snapshot}");
    assert_eq!(snapshot["result"]["counters"]["running"], 0, "{snapshot}");
    assert_eq!(after["result"]["engine"]["state"], "paused", "{after}");
    // §31 I3: recorded by the manager thread itself, well inside the stop's own wait.
    assert_eq!(stop["result"]["status"], "done", "{stop}");
    assert!(took < Duration::from_secs(1), "{took:?}");
    assert!(f.paths.stop_request().is_file());
    assert_eq!(read::active_stops(&f.conn).unwrap()[0].scope, "all");
    // The verdict that came back after the stop is not acted on.
    assert_eq!(row(&f, CARD).state, "judging");
    assert!(
        work::latest_verdict_for_card(&f.conn, CARD)
            .unwrap()
            .is_none()
    );
    assert_eq!(resident.step(&mut judge).unwrap(), Step::Stopped);
    drop(resident);
    assert!(!socket.exists());
}

#[test]
fn a_person_is_answered_between_steps() {
    use std::time::{Duration, Instant};

    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    // Without a socket the wait is a plain pause.
    let started = Instant::now();
    resident.wait(Duration::from_millis(50));
    assert!(started.elapsed() >= Duration::from_millis(50));
    resident.serve_humans(operate()).unwrap();
    let socket = f.paths.human_socket();
    let person = std::thread::spawn({
        let socket = socket.clone();
        move || {
            let started = Instant::now();
            (ask(&socket, &act_line("pause")), started.elapsed())
        }
    });
    let started = Instant::now();
    resident.wait(Duration::from_millis(1500));
    let waited = started.elapsed();
    let (pause, took) = person.join().unwrap();
    assert_eq!(pause["result"]["status"], "done", "{pause}");
    assert!(took < Duration::from_secs(1), "{took:?}");
    assert!(waited >= Duration::from_millis(1500), "{waited:?}");
    assert!(control::paused(&f.conn).unwrap());
    // The feed shows the pause before the next step, which starts no work.
    let snapshot = ask(&socket, SNAPSHOT);
    assert_eq!(
        snapshot["result"]["engine"]["state"], "paused",
        "{snapshot}"
    );
    resident.step(&mut judge).unwrap();
    assert!(pool.starts.borrow().is_empty());
}

/// A clock that, once held, stops the next `now` until it is let go, and for no longer
/// than [`Holding::LONGEST`].
#[derive(Default)]
struct Holding {
    held: std::sync::Mutex<bool>,
    waiting: std::sync::atomic::AtomicBool,
    moved: std::sync::Condvar,
}

/// Lets its clock go when dropped, also by a thread that panics before it means to.
struct Held<'a>(&'a Holding);

impl Holding {
    const LONGEST: std::time::Duration = std::time::Duration::from_secs(20);

    fn hold(&self) -> Held<'_> {
        *self.held.lock().unwrap() = true;
        Held(self)
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        *self.0.held.lock().unwrap() = false;
        self.0.moved.notify_all();
    }
}

impl Clock for Holding {
    fn now(&self) -> f64 {
        let held = self.held.lock().unwrap();
        if *held {
            self.waiting
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        let (_held, waited) = self
            .moved
            .wait_timeout_while(held, Self::LONGEST, |held| *held)
            .unwrap();
        assert!(!waited.timed_out(), "the clock was never let go");
        1234.0
    }
}

#[test]
fn a_held_clock_goes_when_its_holder_fails() {
    use std::time::{Duration, Instant};

    let clock = Holding::default();
    let started = Instant::now();
    std::thread::scope(|s| {
        let held = clock.hold();
        let holder = s.spawn(move || {
            let _held = held;
            panic!("the holder fails before it lets go");
        });
        assert_eq!(clock.now(), 1234.0);
        assert!(holder.join().is_err());
    });
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn a_full_stop_its_file_ends_the_manager_with_still_gets_its_answer() {
    use std::io::{BufRead, Write};
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let clock = Holding::default();
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
    resident.serve_humans(operate()).unwrap();
    let socket = f.paths.human_socket();
    // Nothing runs. The step answers no one and then stops at its first `now`: the stop
    // comes then, and its file is there before the manager reads the time. The step then
    // reads the file only once the stop's ticket waits (`Board::stop_file`). A person who
    // fails lets the clock go all the same, and the step ends.
    let held = clock.hold();
    let (step, answer) = std::thread::scope(|s| {
        let person = s.spawn(|| {
            let held = held;
            let deadline = Instant::now() + Duration::from_secs(10);
            while !clock.waiting.load(Ordering::SeqCst) {
                assert!(Instant::now() < deadline, "the step never asked the time");
                std::thread::sleep(Duration::from_millis(5));
            }
            let mut c = std::os::unix::net::UnixStream::connect(&socket).unwrap();
            c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            c.write_all(format!("{}\n", act_line("stop")).as_bytes())
                .unwrap();
            while !f.paths.stop_request().is_file() {
                assert!(Instant::now() < deadline, "the stop left no file");
                std::thread::sleep(Duration::from_millis(5));
            }
            drop(held);
            let mut answer = String::new();
            std::io::BufReader::new(c).read_line(&mut answer).unwrap();
            answer
        });
        let step = resident.step(&mut judge).unwrap();
        // The executable ends as soon as the manager stopped.
        if step == Step::Stopped {
            drop(resident);
        }
        (step, person.join().unwrap())
    });
    assert_eq!(step, Step::Stopped);
    let answer: serde_json::Value = serde_json::from_str(&answer).expect(&answer);
    assert_eq!(answer["ok"], true, "{answer}");
    assert_eq!(answer["result"]["status"], "done", "{answer}");
    assert_eq!(read::active_stops(&f.conn).unwrap().len(), 1);
    let told: i64 = f
        .conn
        .query_row(
            "SELECT count(*) FROM events WHERE kind='stopped'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(told, 1);
    assert!(!socket.exists());
    assert!(!f.paths.stop_request().exists());
}

#[test]
fn a_full_stop_still_waiting_when_the_manager_ends_is_accepted_and_keeps_its_file() {
    use std::io::{BufRead, Write};
    use std::time::{Duration, Instant};

    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let pool = Script::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident.serve_humans(operate()).unwrap();
    let socket = f.paths.human_socket();
    let person = std::thread::spawn({
        let socket = socket.clone();
        move || {
            let mut c = std::os::unix::net::UnixStream::connect(&socket).unwrap();
            c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            c.write_all(format!("{}\n", act_line("stop")).as_bytes())
                .unwrap();
            let mut answer = String::new();
            std::io::BufReader::new(c).read_line(&mut answer).unwrap();
            answer
        }
    });
    // Asked after the manager's last step: it ends before taking the stop in.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !f.paths.stop_request().is_file() {
        assert!(Instant::now() < deadline, "the stop left no file");
        std::thread::sleep(Duration::from_millis(5));
    }
    let started = Instant::now();
    drop(resident);
    let answer = person.join().unwrap();
    let answer: serde_json::Value = serde_json::from_str(&answer).expect(&answer);
    assert_eq!(answer["result"]["status"], "accepted", "{answer}");
    // Not held for the stop's own wait.
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(!socket.exists());
    // The next manager records the stop from its file.
    assert!(f.paths.stop_request().is_file());
    assert!(read::active_stops(&f.conn).unwrap().is_empty());
}

#[test]
fn an_action_asked_while_no_one_waits_is_answered_before_the_next_step() {
    use std::io::{BufRead, Write};
    use std::time::{Duration, Instant};

    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident.serve_humans(operate()).unwrap();
    let socket = f.paths.human_socket();
    // A screen that holds the lease: the snapshot reports it once a step published.
    let mut screen = std::os::unix::net::UnixStream::connect(&socket).unwrap();
    screen
        .write_all(br#"{"v":1,"id":"s-1","op":"ux_subscribe","args":{"lease":true}}"#)
        .unwrap();
    screen.write_all(b"\n").unwrap();
    screen
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut first = String::new();
    std::io::BufReader::new(screen.try_clone().unwrap())
        .read_line(&mut first)
        .unwrap();
    assert!(first.contains(r#""ok":true"#), "{first}");
    let person = std::thread::spawn({
        let socket = socket.clone();
        move || ask(&socket, &act_line("pause"))
    });
    // The pause waits in the inbox; the step answers it before it reads the queue.
    std::thread::sleep(Duration::from_millis(300));
    let started = Instant::now();
    resident.step(&mut judge).unwrap();
    let pause = person.join().unwrap();
    assert_eq!(pause["result"]["status"], "done", "{pause}");
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(pool.starts.borrow().is_empty());
    assert_eq!(ask(&socket, SNAPSHOT)["result"]["engine"]["lease"], "held");
    drop(screen);
}

#[test]
fn a_person_is_answered_while_a_check_runs() {
    use std::time::{Duration, Instant};

    let Some(python) = pytest::python() else {
        return;
    };
    let mut spec = chore(CARD);
    spec.done_criteria.push(DoneCriterion {
        runner: "pytest".into(),
        argv: vec!["pytest".into(), "test_slow.py".into()],
        expect: Expect {
            tests_min: 1,
            failed: 0,
            skipped: 0,
        },
    });
    let f = Registered::with_card(spec);
    let tree = one_file(
        &f.git,
        "test_slow.py",
        b"import time\n\ndef test_slow():\n    time.sleep(3)\n",
    );
    let initial = f.git.commit_for_tree(&tree, None).unwrap();
    f.git.set_ref(MAIN, &initial).unwrap();
    let pool = Script::default();
    let mut judge = Judges::default();
    judge.results.push_back(pass());
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident.serve_humans(operate()).unwrap();
    resident.step(&mut judge).unwrap();
    pool.finish(0, pool.run(0, &f, Action::Write));
    let socket = f.paths.human_socket();
    let db = f.paths.db();
    let person = std::thread::spawn(move || {
        // Ask once the step has taken the completion and its check is under way.
        let conn = orch_store::open(&db).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while read::get_card(&conn, CARD).unwrap().unwrap().state != "checking" {
            assert!(Instant::now() < deadline, "the check never started");
            std::thread::sleep(Duration::from_millis(10));
        }
        // The change was inspected, and its one criterion runs.
        let args = at_stage(&socket, "stage.check_progress", Some(1));
        assert_eq!(args["total"], 2);
        // An action, unlike a query, is answered on the manager thread only.
        let started = Instant::now();
        (ask(&socket, &act_line("pause")), started.elapsed())
    });
    let started = Instant::now();
    resident.step(&mut judge).unwrap();
    let stepped = started.elapsed();
    let (pause, took) = person.join().unwrap();
    assert_eq!(pause["result"]["status"], "done", "{pause}");
    assert!(stepped >= Duration::from_secs(3), "{stepped:?}");
    assert!(took < Duration::from_secs(1), "{took:?} of {stepped:?}");
    // The check's result stands; the pause keeps the verifier from starting.
    assert_eq!(row(&f, CARD).state, "judging");
    assert_eq!(judge.results.len(), 1);
}

#[test]
fn a_person_is_answered_while_a_merge_recheck_runs() {
    let Some((f, initial, pause)) = during_a_recheck(|socket| ask(socket, &act_line("pause")))
    else {
        return;
    };
    assert_eq!(pause["result"]["status"], "done", "{pause}");
    // The pause, seen once the recheck returned, keeps the change off main.
    assert_eq!(row(&f, CARD).state, "queued");
    assert_eq!(f.git.rev_parse(MAIN).unwrap(), initial);
}

#[test]
fn a_goal_cancelled_while_its_merge_is_rechecked_stays_off_main() {
    let Some((f, initial, answer)) = during_a_recheck(|socket| {
        let line = act_params("r-1", "goal_cancel", "null", r#""goal_id":"G1""#);
        let asked = ask(socket, &line);
        ask(socket, &confirm_line("r-2", &asked))
    }) else {
        return;
    };
    assert_eq!(answer["result"]["status"], "accepted", "{answer}");
    assert_eq!(f.git.rev_parse(MAIN).unwrap(), initial);
    let (cards, snapshots) = left_over(&f);
    assert_eq!((cards[CARD].as_str(), snapshots), ("cancelled", 0));
    assert!(work::list_queued_merges(&f.conn, "R1").unwrap().is_empty());
}

/// A verdict that comes back after the person gave the goal up counts against nobody.
#[test]
fn a_verdict_on_a_cancelled_goal_is_no_failure() {
    struct Late<F>(F);
    impl<F: FnMut() + Send> orch_engine::manager::ports::LiveJudge for Late<F> {
        fn try_judge(&mut self, _: Review<'_>, _: &str) -> Result<Verdict, WorkerFailure> {
            (self.0)();
            Ok(Verdict::new(VerdictValue::Fail, None))
        }
    }

    let Some(python) = pytest::python() else {
        return;
    };
    let f = competing_cards();
    let pool = Script::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident.serve_humans(operate()).unwrap();
    let socket = f.paths.human_socket();
    resident.step(&mut Judges::default()).unwrap();
    pool.finish(0, pool.run(0, &f, Action::Write));
    let answered = Arc::new(AtomicBool::new(false));
    let told = Arc::clone(&answered);
    let mut judge = Late(move || {
        let line = act_params("r-1", "goal_cancel", "null", r#""goal_id":"G1""#);
        let asked = ask(&socket, &line);
        let done = ask(&socket, &confirm_line("r-2", &asked));
        told.store(done["result"]["status"] == "accepted", Ordering::SeqCst);
    });
    for _ in 0..6 {
        resident.step(&mut judge).unwrap();
    }
    assert!(answered.load(Ordering::SeqCst), "the judge was never asked");
    assert_eq!(left_over(&f).0[CARD], "cancelled");
    let strikes: i64 = f
        .conn
        .query_row("SELECT sum(strikes) FROM lineages", [], |r| r.get(0))
        .unwrap();
    assert_eq!(strikes, 0);
}

/// What `person` hears over the socket while the recheck of the card's merge runs, with `main`
/// as it was before that step and the one after it.
fn during_a_recheck(
    person: impl FnOnce(&Path) -> serde_json::Value + Send + 'static,
) -> Option<(Registered, String, serde_json::Value)> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    /// How many times the test has run: each run adds a line.
    fn count(runs: &Path) -> usize {
        fs::read_to_string(runs).map_or(0, |s| s.lines().count())
    }
    /// Passes, after marking the attempt's own check flaky so that the merge
    /// cannot reuse it and runs the recheck. It notes the runs so far: the recheck's is next.
    struct Flaky(PathBuf, PathBuf, Arc<AtomicUsize>);
    impl orch_engine::manager::ports::LiveJudge for Flaky {
        fn try_judge(&mut self, _: Review<'_>, _: &str) -> Result<Verdict, WorkerFailure> {
            self.2.store(count(&self.1), Ordering::SeqCst);
            let conn = orch_store::open(&self.0).unwrap();
            let marked = conn
                .execute(
                    "UPDATE check_results SET outcome='flaky' WHERE purpose='attempt'",
                    [],
                )
                .unwrap();
            assert_eq!(marked, 1);
            Ok(pass())
        }
    }

    let python = pytest::python()?;
    let mut spec = chore(CARD);
    spec.done_criteria.push(DoneCriterion {
        runner: "pytest".into(),
        argv: vec!["pytest".into(), "test_slow.py".into()],
        expect: Expect {
            tests_min: 1,
            failed: 0,
            skipped: 0,
        },
    });
    let f = Registered::with_card(spec);
    // The person asks once the recheck's own process runs.
    let runs = f.paths.root.join("test-runs");
    let test = format!(
        "import time\n\ndef test_slow():\n    with open({:?}, 'a') as runs:\n        runs.write('run\\n')\n    time.sleep(2)\n",
        runs.to_str().unwrap()
    );
    let tree = one_file(&f.git, "test_slow.py", test.as_bytes());
    let initial = f.git.commit_for_tree(&tree, None).unwrap();
    f.git.set_ref(MAIN, &initial).unwrap();
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident.serve_humans(operate()).unwrap();
    resident.step(&mut judge).unwrap();
    pool.finish(0, pool.run(0, &f, Action::Write));
    let socket = f.paths.human_socket();
    let db = f.paths.db();
    let judged = Arc::new(AtomicUsize::new(0));
    let mut flaky = Flaky(f.paths.db(), runs.clone(), Arc::clone(&judged));
    let asks = std::thread::spawn(move || {
        let conn = orch_store::open(&db).unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        while read::get_card(&conn, CARD).unwrap().unwrap().state != "merging" {
            assert!(Instant::now() < deadline, "the merge never started");
            std::thread::sleep(Duration::from_millis(10));
        }
        while count(&runs) <= judged.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "the recheck never started");
            std::thread::sleep(Duration::from_millis(10));
        }
        at_stage(&socket, "stage.merge_recheck", None);
        let started = Instant::now();
        (person(&socket), started.elapsed())
    });
    resident.step(&mut flaky).unwrap();
    let (answer, took) = asks.join().unwrap();
    assert!(took < Duration::from_secs(1), "{took:?}");
    resident.step(&mut flaky).unwrap();
    drop(resident);
    Some((f, initial, answer))
}

#[test]
fn the_running_workers_groups_are_kept_for_the_peer_check() {
    use orch_engine::manager::resident::Groups;

    /// What the peer check would count while the verifier runs.
    struct Peek(Groups, Option<std::collections::BTreeSet<i64>>);
    impl orch_engine::manager::ports::LiveJudge for Peek {
        fn try_judge(&mut self, _: Review<'_>, _: &str) -> Result<Verdict, WorkerFailure> {
            self.1 = Some(self.0.current());
            Ok(pass())
        }
    }

    /// Whether a process group exists on this host, as the manager asks before it reviews.
    fn alive(group: i64) -> bool {
        let group = libc::pid_t::try_from(group).unwrap();
        // SAFETY: signal zero only asks whether the group exists.
        let found = unsafe { libc::kill(-group, 0) } == 0;
        found || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
    }
    // The verifier does not start while the worker's recorded group is alive, so the
    // worker's group is one no process has: above the process ids of any host (99999 on
    // macOS, 2^22 on Linux). A small number can be a live group of the host's.
    const WORKER: i64 = 1 << 30;
    assert!(!alive(WORKER), "group {WORKER} is alive on this host");

    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    let groups = resident.groups();
    assert!(groups.current().is_empty());
    // A worker that reports its group as it starts is counted once the step that
    // started it ends.
    pool.start_group.set(Some(WORKER));
    resident.step(&mut judge).unwrap();
    pool.start_group.set(None);
    assert_eq!(groups.current(), [WORKER].into());
    let attempt = pool.starts.borrow()[0].work().attempt_id.to_owned();
    // Group 1 is never a worker's own, and another attempt's is not this manager's.
    pool.groups
        .borrow_mut()
        .extend([("A-other".into(), 4343), (attempt, 1)]);
    resident.step(&mut judge).unwrap();
    assert_eq!(groups.current(), [WORKER].into());
    // A judge's CLI counts while it runs.
    let judging = groups.enter(5151);
    assert_eq!(groups.current(), [WORKER, 5151].into());
    drop(judging);
    assert_eq!(groups.current(), [WORKER].into());
    // The collected worker is gone before the verifier that follows it starts.
    let ran = pool.run(0, &f, Action::Write);
    let ran_as = format!("{ran:?}");
    let ran_as = ran_as.split(['(', ' ', '{']).next().unwrap().to_owned();
    pool.finish(0, ran);
    let mut peek = Peek(groups.clone(), None);
    let stepped = resident.step(&mut peek).unwrap();
    // What the verifier's start depends on in this step, should it not start.
    let tried = read::list_attempts_for_card(&f.conn, CARD)
        .unwrap()
        .pop()
        .unwrap();
    let mut checks = f
        .conn
        .prepare("SELECT purpose, outcome FROM check_results WHERE attempt_id = ? ORDER BY id")
        .unwrap();
    let checks: Vec<(String, String)> = checks
        .query_map([&tried.id], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let seen = format!(
        "worker {ran_as}, step {stepped:?}, card {}, attempt {:?} ended {:?} in group {:?} \
         (alive: {}), checks {checks:?}",
        row(&f, CARD).state,
        tried.outcome,
        tried.ended_at,
        tried.pgid,
        tried.pgid.is_some_and(alive),
    );
    let Some(counted) = peek.1 else {
        panic!("the verifier did not start in this step: {seen}");
    };
    assert!(counted.is_empty(), "the verifier saw {counted:?}: {seen}");
    assert_eq!(resident.active(), 0, "{seen}");
    assert!(groups.current().is_empty(), "{seen}");
}

#[test]
fn the_peer_check_denies_a_peer_in_a_running_workers_group() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let pool = Script::default();
    let mut judge = Judges::default();
    judge.results.push_back(pass());
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    let check = resident.peer_check();
    let (peer, _other) = std::os::unix::net::UnixStream::pair().unwrap();
    // SAFETY: getpgrp cannot fail.
    let own = i64::from(unsafe { libc::getpgrp() });
    let reason = format!("manager_spawned_pgid:pid={},pgid={own}", std::process::id());
    resident.step(&mut judge).unwrap();
    let before = check(&peer);
    // This test is the manager, so its peer (itself) is denied either way.
    assert_eq!(before.level, orch_engine::peercheck::PeerLevel::Deny);
    assert!(!before.reasons.contains(&reason), "{:?}", before.reasons);
    let attempt = pool.starts.borrow()[0].work().attempt_id.to_owned();
    pool.groups.borrow_mut().push((attempt, own));
    resident.step(&mut judge).unwrap();
    assert!(check(&peer).reasons.contains(&reason));
    pool.finish(0, pool.run(0, &f, Action::Write));
    resident.step(&mut judge).unwrap();
    assert!(!check(&peer).reasons.contains(&reason));
    // So is a peer in a judge's group, while that judge runs.
    let judging = resident.groups().enter(own);
    assert!(check(&peer).reasons.contains(&reason));
    drop(judging);
    assert!(!check(&peer).reasons.contains(&reason));
}

/// A person's stop of one card, offering or vendor, as the screen sends it.
fn scoped_stop(id: &str, scope: &str, target: &str) -> String {
    format!(
        r#"{{"v":1,"id":"a-{id}","op":"ux_act","args":{{"request_id":"{id}","action":"stop","item_id":null,"target":null,"params":{{"kind":"stop","scope":"{scope}","target":"{target}"}},"expect":{{}}}}}}"#
    )
}

/// Ask `line` while the resident waits between steps, as the executable's loop does.
fn ask_while_waiting(resident: &mut Resident<'_, &Script>, socket: &std::path::Path, line: String) {
    let answer = answer_while_waiting(resident, socket, line);
    assert_eq!(answer["result"]["status"], "done", "{answer}");
}

/// What the manager answers `line` with while it waits between steps.
fn answer_while_waiting(
    resident: &mut Resident<'_, &Script>,
    socket: &std::path::Path,
    line: String,
) -> serde_json::Value {
    let person = std::thread::spawn({
        let socket = socket.to_owned();
        move || ask(&socket, &line)
    });
    resident.wait(std::time::Duration::from_millis(1200));
    person.join().unwrap()
}

#[test]
fn a_full_stop_lifted_while_its_worker_still_ends_lets_the_manager_go_on() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident.serve_humans(operate()).unwrap();
    let socket = f.paths.human_socket();
    resident.step(&mut judge).unwrap();
    assert_eq!(row(&f, CARD).state, "running");
    assert!(control::write_stop_file(&f.paths.stop_request(), Fixed.now()).unwrap());
    assert_eq!(resident.step(&mut judge).unwrap(), Step::Draining);
    assert_eq!(read::active_stops(&f.conn).unwrap().len(), 1);

    let resume = act_params("r-1", "resume", r#""resume_all:all""#, r#""scope":"all""#);
    let asked = answer_while_waiting(&mut resident, &socket, resume);
    ask_while_waiting(&mut resident, &socket, confirm_line("r-2", &asked));
    assert!(read::active_stops(&f.conn).unwrap().is_empty());
    assert!(!f.paths.stop_request().exists());

    // The worker the stop had ended still has to go; its card starts anew only then.
    assert_eq!(resident.step(&mut judge).unwrap(), Step::Idle);
    assert!(!resident.stopping());
    assert_eq!(pool.starts.borrow().len(), 1);
    let result = pool.run(0, &f, Action::Killed("notes.txt", "partial\n"));
    pool.finish(0, result);
    for _ in 0..3 {
        assert_ne!(resident.step(&mut judge).unwrap(), Step::Stopped);
    }
    assert!(read::active_stops(&f.conn).unwrap().is_empty());
    assert_eq!(pool.starts.borrow().len(), 2);
    assert_eq!(row(&f, CARD).state, "running");
}

/// A stop lifted in the very step that found every worker gone: the manager answered "lifted",
/// so it stays.
#[test]
fn a_full_stop_lifted_as_the_manager_would_end_keeps_it() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident.serve_humans(operate()).unwrap();
    resident.step(&mut judge).unwrap();
    assert!(control::write_stop_file(&f.paths.stop_request(), Fixed.now()).unwrap());
    assert_eq!(resident.step(&mut judge).unwrap(), Step::Draining);
    let socket = f.paths.human_socket();
    let resume = act_params("r-1", "resume", r#""resume_all:all""#, r#""scope":"all""#);
    let asked = answer_while_waiting(&mut resident, &socket, resume);

    let result = pool.run(0, &f, Action::Killed("notes.txt", "partial\n"));
    pool.finish(0, result);
    let lift = confirm_line("r-2", &asked);
    let person = std::rc::Rc::new(Cell::new(None));
    *pool.on_join.borrow_mut() = Some(Box::new({
        let person = person.clone();
        move || {
            person.set(Some(std::thread::spawn(move || ask(&socket, &lift))));
            // Asked before the manager would end; it answers after its tick.
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
    }));
    assert_eq!(resident.step(&mut judge).unwrap(), Step::Idle);
    let answer = person.take().unwrap().join().unwrap();
    assert_eq!(answer["result"]["status"], "done", "{answer}");
    assert!(read::active_stops(&f.conn).unwrap().is_empty());
}

/// A stop pressed and lifted while a review runs has ended that review: the verifier did not
/// fail, so it judges the change at once.
#[test]
fn a_review_ended_by_a_stop_that_was_lifted_meanwhile_is_no_failure() {
    /// Its CLI ends on the stop, which the person has lifted by then.
    struct Ended {
        socket: std::path::PathBuf,
        runs: usize,
    }
    impl orch_engine::manager::ports::LiveJudge for Ended {
        fn try_judge(&mut self, _: Review<'_>, _: &str) -> Result<Verdict, WorkerFailure> {
            self.runs += 1;
            if self.runs > 1 {
                return Ok(pass());
            }
            let stop = act_params("r-1", "stop", "null", r#""scope":"all""#);
            let stopped = ask(&self.socket, &stop);
            assert_eq!(stopped["result"]["status"], "done", "{stopped}");
            let resume = act_params("r-2", "resume", r#""resume_all:all""#, r#""scope":"all""#);
            let asked = ask(&self.socket, &resume);
            let lifted = ask(&self.socket, &confirm_line("r-3", &asked));
            assert_eq!(lifted["result"]["status"], "done", "{lifted}");
            Err(WorkerFailure::Timeout)
        }
    }
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let pool = Script::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident.serve_humans(operate()).unwrap();
    resident.step(&mut Judges::default()).unwrap();
    pool.finish(0, pool.run(0, &f, Action::Write));
    let mut judge = Ended {
        socket: f.paths.human_socket(),
        runs: 0,
    };
    resident.step(&mut judge).unwrap();
    assert!(!f.paths.stop_request().exists());
    assert!(read::active_stops(&f.conn).unwrap().is_empty());
    let left_out = work::get_card_retry(&f.conn, CARD)
        .unwrap()
        .map(|r| r.judge_excluded)
        .unwrap_or_default();
    assert!(left_out.is_empty(), "{left_out:?}");
    // The clock stands still: nothing had to be waited for.
    for _ in 0..3 {
        resident.step(&mut judge).unwrap();
    }
    assert_eq!(judge.runs, 2);
    assert_ne!(row(&f, CARD).state, "judging");
}

/// A control folder whose plan applies: every offering its routes name has an alias, and
/// another vendor verifies.
fn control_folder() -> TempDir {
    use std::os::unix::fs::PermissionsExt;
    const ROUTES: &str = "\
[roles.plan]\nofferings = [{ harness = 'claude', route = 'claude_plan', model = 'critic', effort = 'max' }]\n\
[roles.test]\nofferings = [{ harness = 'codex', route = 'codex_chatgpt', model = 'writer', effort = 'high' }]\n\
[roles.build]\nofferings = [{ harness = 'claude', route = 'claude_plan', model = 'critic', effort = 'max' }]\n\
[roles.verify]\nofferings = [\n  { harness = 'claude', route = 'claude_plan', model = 'critic', effort = 'max' },\n  \
{ harness = 'agy', route = 'google_plan', model = 'other' },\n]\n\
[roles.chore]\nofferings = [{ harness = 'claude', route = 'claude_plan', model = 'critic', effort = 'max' }]\n";
    const ALIASES: &str = "\
[harness.codex.writer]\nmodel = 'test-model'\nvendor = 'openai'\n\
[harness.claude.critic]\nmodel = 'critic-model'\nvendor = 'anthropic'\n\
[harness.agy.other]\nmodel = 'other-model'\nvendor = 'google'\n";
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::create_dir(dir.path().join("rubrics")).unwrap();
    for (name, text) in [
        ("routes.toml", ROUTES),
        ("aliases.toml", ALIASES),
        ("hosts.toml", "[hosts.mac]\nkind = 'mac'\n"),
        ("policy.toml", ""),
        ("rubrics/default.md", "x\n"),
    ] {
        std::fs::write(dir.path().join(name), text).unwrap();
    }
    dir
}

/// Whether the snapshot `answer` shows the control folder's plan waiting.
fn shows_plan(answer: &serde_json::Value) -> bool {
    assert_eq!(answer["ok"], true, "{answer}");
    let todo = &answer["result"]["todo"];
    ["decide_now", "fyi"].iter().any(|list| {
        todo[list]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["item_id"] == "control_apply:all")
    })
}

/// `goal_cancel` of G1, and the answer once the person confirmed it.
fn cancel_goal(resident: &mut Resident<'_, &Script>, socket: &Path) -> serde_json::Value {
    let line = act_params("r-cancel", "goal_cancel", "null", r#""goal_id":"G1""#);
    let asked = answer_while_waiting(resident, socket, line);
    let challenge = &asked["result"]["challenge"];
    assert_eq!(challenge["human_only"], false, "{asked}");
    assert_eq!(challenge["op_label"]["key"], "confirm.goal_cancel");
    answer_while_waiting(resident, socket, confirm_line("r-cancel-yes", &asked))
}

/// The card states, and the snapshots git keeps.
fn left_over(f: &Registered) -> (std::collections::BTreeMap<String, String>, usize) {
    let filter = read::CardFilter::default();
    let cards = read::list_cards(&f.conn, filter).unwrap();
    let refs = f.git.list_refs("refs/orch/wip").unwrap();
    (
        cards.into_iter().map(|c| (c.id, c.state)).collect(),
        refs.len(),
    )
}

#[test]
fn a_cancelled_goal_ends_its_worker_and_its_cards_and_keeps_what_merged() {
    let Some(python) = pytest::python() else {
        return;
    };
    for restart in [false, true] {
        let mut f = competing_cards();
        orch_store::write(&mut f.conn, |tx| {
            work::set_card_state(tx, "C00004", "merged", None, Fixed.now())?;
            let hold = work::Hold {
                kind: Some("strikes"),
                fingerprint: None,
                facts: None,
            };
            work::hold_card(tx, "C00005", "three strikes", &hold, Fixed.now())?;
            work::hold_lineage(tx, "L5", "three strikes", Fixed.now())?;
            // Cards a person stopped, one of them while its worker runs.
            work::set_card_state(tx, "C00003", "stopped", None, Fixed.now())?;
            let card = orch_store::write::StopScope::Card;
            orch_store::write::add_stop(tx, card, Some("C00003"), Fixed.now()).map(|_| ())
        })
        .unwrap();
        let pool = Script::default();
        let mut judge = Judges::default();
        let mut measure = available;
        let mut resident =
            Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
        resident.serve_humans(operate()).unwrap();
        let socket = f.paths.human_socket();
        resident.step(&mut judge).unwrap();
        assert_eq!(row(&f, CARD).state, "running");
        // What the worker had done when it is killed, in a snapshot of its own.
        let killed = pool.run(0, &f, Action::Killed("notes.txt", "partial\n"));

        let answer = cancel_goal(&mut resident, &socket);
        assert_eq!(answer["result"]["status"], "accepted", "{answer}");
        assert_eq!(answer["result"]["effects"][0]["id"], "G1");
        // The goal and what nobody works on end at once.
        let goal = read::get_goal(&f.conn, "G1").unwrap().unwrap();
        assert_eq!(goal.state, "cancelled");
        let (cards, _) = left_over(&f);
        assert_eq!(cards[CARD], "running");
        assert_eq!(cards["C00004"], "merged");
        for id in [SIBLING, "C00003", "C00005"] {
            assert_eq!(cards[id], "cancelled", "{id}");
        }
        let lineage = read::get_lineage(&f.conn, "L5").unwrap().unwrap();
        assert!(!lineage.held);
        if restart {
            drop(resident);
            resident =
                Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
            resident.serve_humans(operate()).unwrap();
        } else {
            resident.step(&mut judge).unwrap();
            assert_eq!(pool.cancelled.borrow().len(), 1);
            pool.finish(0, killed);
        }
        resident.step(&mut judge).unwrap();
        resident.step(&mut judge).unwrap();
        let (cards, snapshots) = left_over(&f);
        assert_eq!(cards[CARD], "cancelled");
        assert_eq!(cards["C00004"], "merged");
        assert_eq!(snapshots, 0);
        assert_eq!(pool.starts.borrow().len(), 1);
        assert!(read::list_running_attempts(&f.conn).unwrap().is_empty());
        let goal = orch_store::v4::get_goal_v4_meta(&f.conn, "G1")
            .unwrap()
            .unwrap();
        assert_eq!(goal.phase, "cancelled");
        // Nobody is asked to resume a card of it.
        assert!(read::active_stops(&f.conn).unwrap().is_empty());
        // There is nothing left to give up.
        let line = act_params("r-again", "goal_cancel", "null", r#""goal_id":"G1""#);
        let again = answer_while_waiting(&mut resident, &socket, line);
        assert_eq!(again["result"]["status"], "rejected", "{again}");
    }
}

fn act_params(id: &str, action: &str, item: &str, params: &str) -> String {
    format!(
        r#"{{"v":1,"id":"a-1","op":"ux_act","args":{{"request_id":"{id}","action":"{action}","item_id":{item},"target":null,"params":{{"kind":"{action}",{params}}},"expect":{{}}}}}}"#
    )
}

/// `control_apply` for the plan with `hash`, as request `id`.
fn apply_line(id: &str, hash: &str) -> String {
    act_params(
        id,
        "control_apply",
        r#""control_apply:all""#,
        &format!(r#""plan_hash":"{hash}""#),
    )
}

/// `confirm` of the challenge in the answer `asked`, as request `id`.
fn confirm_line(id: &str, asked: &serde_json::Value) -> String {
    assert_eq!(asked["result"]["status"], "needs_confirm", "{asked}");
    let challenge = &asked["result"]["challenge"]["challenge_id"];
    act_params(
        id,
        "confirm",
        "null",
        &format!(r#""challenge_id":{challenge}"#),
    )
}

/// A control folder whose plan applies and sets the reserve to 30 (the default is 20).
fn reserve_30() -> TempDir {
    let control = control_folder();
    fs::write(
        control.path().join("policy.toml"),
        "[quota]\nhuman_reserve_pct = 30\n",
    )
    .unwrap();
    control
}

/// A control folder holding what `conn` applied last, but the reserve at 30: a plan that
/// changes only that setting.
fn applied_but_reserve_30(conn: &Connection) -> TempDir {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let applied = orch_store::policy::latest_policy_snapshot(conn)
        .unwrap()
        .expect("an applied policy");
    let dir = tempfile::tempdir().unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    for (name, text) in &applied.files {
        let path = dir.path().join(name);
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(path.parent().unwrap())
            .unwrap();
        fs::write(path, text).unwrap();
    }
    let policy = applied.files.get("policy.toml").map_or("", String::as_str);
    assert!(!policy.contains("[quota]"), "{policy}");
    fs::write(
        dir.path().join("policy.toml"),
        format!("{policy}\n[quota]\nhuman_reserve_pct = 30\n"),
    )
    .unwrap();
    dir
}

/// The files `conn` applied last, as [`applied_but_reserve_30`] found them: writing them back
/// into its folder makes a plan that undoes the reserve.
fn applied_files(conn: &Connection) -> (String, std::collections::BTreeMap<String, String>) {
    let applied = orch_store::policy::latest_policy_snapshot(conn)
        .unwrap()
        .expect("an applied policy");
    (applied.hash, applied.files)
}

/// Applies the plan of `control` from the socket as a person would, `control_apply` and then
/// `confirm` as requests `ids`, on a connection of its own: for a thread while the manager
/// is busy. Returns the answer to the `confirm`.
fn apply_now(socket: &Path, db: &Path, control: &Path, ids: (&str, &str)) -> serde_json::Value {
    let conn = orch_store::open(db).unwrap();
    let hash = orch_engine::manager::apply::plan(&conn, control)
        .unwrap()
        .hash;
    let asked = ask(socket, &apply_line(ids.0, &hash));
    ask(socket, &confirm_line(ids.1, &asked))
}

/// Applies the reserve of `control` and then undoes it, the folder's `policy.toml` written
/// back as `files` holds it: the policy is the one applied before, with a later time.
fn apply_and_undo(
    socket: &Path,
    db: &Path,
    control: &Path,
    (hash, files): &(String, std::collections::BTreeMap<String, String>),
) {
    let applied = apply_now(socket, db, control, ("r-1", "r-2"));
    assert_eq!(applied["result"]["status"], "done", "{applied}");
    match files.get("policy.toml") {
        Some(text) => fs::write(control.join("policy.toml"), text).unwrap(),
        None => fs::remove_file(control.join("policy.toml")).unwrap(),
    }
    let conn = orch_store::open(db).unwrap();
    assert_eq!(
        &orch_engine::manager::apply::plan(&conn, control)
            .unwrap()
            .hash,
        hash
    );
    let undone = apply_now(socket, db, control, ("r-3", "r-4"));
    assert_eq!(undone["result"]["status"], "done", "{undone}");
}

fn reserve(socket: &Path) -> serde_json::Value {
    let snapshot = ask(socket, SNAPSHOT);
    snapshot["result"]["modes"]["human_reserve_pct"].clone()
}

#[test]
fn a_person_applies_the_control_folder_from_the_socket_once_they_confirm_it() {
    use orch_engine::manager::apply::plan;

    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let control = reserve_30();
    let pool = Script::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident
        .serve_humans_with_control(
            operate(),
            control.path().to_owned(),
            Some("en_US.UTF-8".into()),
        )
        .unwrap();
    let socket = f.paths.human_socket();
    assert!(shows_plan(&ask(&socket, SNAPSHOT)));
    // What was applied shows; what the folder says, only once it is applied.
    let before = orch_engine::manager::apply::applied_policy(&f.conn)
        .unwrap()
        .quota
        .human_reserve_pct;
    assert_ne!(before, 30);
    assert_eq!(reserve(&socket), before);
    // `[ui] locale = "auto"` follows the language the manager was given, before any apply
    // too.
    let locale = |socket: &Path| ask(socket, SNAPSHOT)["result"]["modes"]["locale"].clone();
    assert_eq!(locale(&socket), "en");
    let hash = plan(&f.conn, control.path()).unwrap().hash;
    let asked = answer_while_waiting(&mut resident, &socket, apply_line("r-1", &hash));
    assert_eq!(asked["result"]["status"], "needs_confirm", "{asked}");
    let challenge = &asked["result"]["challenge"];
    assert_eq!(challenge["op"], "control_apply", "{asked}");
    assert_eq!(challenge["human_only"], true, "{asked}");
    assert!(plan(&f.conn, control.path()).unwrap().changed);
    assert!(shows_plan(&ask(&socket, SNAPSHOT)));
    assert_eq!(reserve(&socket), before);
    ask_while_waiting(&mut resident, &socket, confirm_line("r-2", &asked));
    assert!(!plan(&f.conn, control.path()).unwrap().changed);
    assert!(!shows_plan(&ask(&socket, SNAPSHOT)));
    assert_eq!(reserve(&socket), 30);
    assert_eq!(locale(&socket), "en");
    // A step reads the folder again: still nothing to apply, and what was applied shows.
    resident.step(&mut Judges::default()).unwrap();
    assert!(!shows_plan(&ask(&socket, SNAPSHOT)));
    assert_eq!(reserve(&socket), 30);
}

#[test]
fn a_plan_confirmed_while_the_dispatch_probes_the_environment_starts_nothing_until_the_next_step() {
    use orch_engine::manager::apply::plan;

    let Some(python) = pytest::python() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let (wrapper, slow, started) = slow_python(dir.path(), &python);
    let f = Registered::new();
    let control = applied_but_reserve_30(&f.conn);
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &wrapper, &pool, &mut measure, &Fixed).unwrap();
    resident
        .serve_humans_with_control(
            operate(),
            control.path().to_owned(),
            Some("ko_KR.UTF-8".into()),
        )
        .unwrap();
    let socket = f.paths.human_socket();
    let hash = plan(&f.conn, control.path()).unwrap().hash;
    let asked = answer_while_waiting(&mut resident, &socket, apply_line("r-1", &hash));
    fs::write(&slow, "").unwrap();
    let person = ask_when_started(socket.clone(), started, slow, confirm_line("r-2", &asked));
    // The preflight read the policy before it was applied: nothing starts with it, and the
    // manager does not stop.
    resident.step(&mut judge).unwrap();
    let ended = person.join();
    assert_released(dir.path());
    let (confirmed, _) = ended.unwrap();
    assert_eq!(confirmed["result"]["status"], "done", "{confirmed}");
    assert!(!plan(&f.conn, control.path()).unwrap().changed);
    assert!(!resident.stopping());
    assert!(pool.starts.borrow().is_empty());
    assert_eq!(pool.binds.get(), 0);
    assert_eq!(reserve(&socket), 30);
    assert_eq!(ask(&socket, SNAPSHOT)["result"]["modes"]["locale"], "ko");
    // The next step checks again with the applied policy and starts the card.
    resident.step(&mut judge).unwrap();
    assert!(!resident.stopping());
    assert_eq!(pool.starts.borrow().len(), 1);
}

#[test]
fn a_policy_broken_while_the_dispatch_probes_the_environment_still_stops_the_dispatch() {
    use std::time::{Duration, Instant};

    let Some(python) = pytest::python() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let (wrapper, slow, started) = slow_python(dir.path(), &python);
    let f = Registered::new();
    let pool = Script::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &wrapper, &pool, &mut measure, &Fixed).unwrap();
    fs::write(&slow, "").unwrap();
    let db = f.paths.db();
    let breaker = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !started.exists() {
            assert!(Instant::now() < deadline, "the preflight never started");
            std::thread::sleep(Duration::from_millis(10));
        }
        let conn = orch_store::open(&db).unwrap();
        conn.execute(
            "UPDATE policy_snapshots SET hash = 'bad' \
             WHERE id = (SELECT max(id) FROM policy_snapshots)",
            [],
        )
        .unwrap();
        fs::remove_file(&slow).unwrap();
    });
    // No policy was applied: the snapshot that cannot be read is refused as before.
    let stepped = resident.step(&mut Judges::default());
    let ended = breaker.join();
    assert_released(dir.path());
    ended.unwrap();
    assert!(stepped.is_err());
    assert!(resident.stopping());
    assert!(pool.starts.borrow().is_empty());
}

#[test]
fn a_plan_confirmed_while_a_check_runs_is_checked_again_and_judged_with_it() {
    use orch_engine::manager::apply::plan;
    use std::time::{Duration, Instant};

    let Some(python) = pytest::python() else {
        return;
    };
    let mut spec = chore(CARD);
    spec.done_criteria.push(DoneCriterion {
        runner: "pytest".into(),
        argv: vec!["pytest".into(), "test_slow.py".into()],
        expect: Expect {
            tests_min: 1,
            failed: 0,
            skipped: 0,
        },
    });
    let f = Registered::with_card(spec);
    // The check ends only once the person is done.
    let held = tempfile::tempdir().unwrap();
    let hold = held.path().join("hold");
    let tree = one_file(&f.git, "test_slow.py", &held_test(&hold, ""));
    let initial = f.git.commit_for_tree(&tree, None).unwrap();
    f.git.set_ref(MAIN, &initial).unwrap();
    let control = applied_but_reserve_30(&f.conn);
    let pool = Script::default();
    let mut judge = Judges::default();
    judge.results.push_back(pass());
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident
        .serve_humans_with_control(operate(), control.path().to_owned(), None)
        .unwrap();
    resident.step(&mut judge).unwrap();
    pool.finish(0, pool.run(0, &f, Action::Write));
    fs::write(&hold, "").unwrap();
    let socket = f.paths.human_socket();
    let hash = plan(&f.conn, control.path()).unwrap().hash;
    let asked = answer_while_waiting(&mut resident, &socket, apply_line("r-1", &hash));
    let line = confirm_line("r-2", &asked);
    let db = f.paths.db();
    let person = std::thread::spawn({
        let socket = socket.clone();
        move || {
            let conn = orch_store::open(&db).unwrap();
            let deadline = Instant::now() + Duration::from_secs(30);
            while read::get_card(&conn, CARD).unwrap().unwrap().state != "checking" {
                assert!(Instant::now() < deadline, "the check never started");
                std::thread::sleep(Duration::from_millis(10));
            }
            let answer = ask(&socket, &line);
            fs::remove_file(&hold).unwrap();
            answer
        }
    });
    resident.step(&mut judge).unwrap();
    let ended = person.join();
    assert_released(held.path());
    let confirmed = ended.unwrap();
    assert_eq!(confirmed["result"]["status"], "done", "{confirmed}");
    assert!(!plan(&f.conn, control.path()).unwrap().changed);
    assert!(!resident.stopping());
    // The check's result was the old policy's: the card is still to be checked, and the
    // verifier did not start.
    assert_eq!(row(&f, CARD).state, "checking");
    assert_eq!(judge.results.len(), 1);
    // The next step checks the same attempt with the applied policy, then judges it.
    resident.step(&mut judge).unwrap();
    assert!(!resident.stopping());
    assert!(judge.results.is_empty());
    assert_eq!(row(&f, CARD).state, "merged");
}

#[test]
fn a_check_failed_while_a_plan_is_confirmed_counts_only_once_checked_with_the_new_policy() {
    use orch_engine::manager::apply::plan;
    use std::time::{Duration, Instant};

    let Some(python) = pytest::python() else {
        return;
    };
    let mut spec = chore(CARD);
    spec.done_criteria.push(DoneCriterion {
        runner: "pytest".into(),
        argv: vec!["pytest".into(), "test_slow.py".into()],
        expect: Expect {
            tests_min: 1,
            failed: 0,
            skipped: 0,
        },
    });
    let f = Registered::with_card(spec);
    // The check ends only once the person is done; the baseline passes, the tree the worker
    // wrote fails.
    let held = tempfile::tempdir().unwrap();
    let hold = held.path().join("hold");
    let test = held_test(&hold, "    assert not pathlib.Path('notes.txt').exists()\n");
    let tree = one_file(&f.git, "test_slow.py", &test);
    let initial = f.git.commit_for_tree(&tree, None).unwrap();
    f.git.set_ref(MAIN, &initial).unwrap();
    let control = applied_but_reserve_30(&f.conn);
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident
        .serve_humans_with_control(operate(), control.path().to_owned(), None)
        .unwrap();
    resident.step(&mut judge).unwrap();
    pool.finish(0, pool.run(0, &f, Action::Write));
    fs::write(&hold, "").unwrap();
    let socket = f.paths.human_socket();
    let hash = plan(&f.conn, control.path()).unwrap().hash;
    let asked = answer_while_waiting(&mut resident, &socket, apply_line("r-1", &hash));
    let line = confirm_line("r-2", &asked);
    let db = f.paths.db();
    let person = std::thread::spawn({
        let socket = socket.clone();
        move || {
            let conn = orch_store::open(&db).unwrap();
            let deadline = Instant::now() + Duration::from_secs(30);
            while read::get_card(&conn, CARD).unwrap().unwrap().state != "checking" {
                assert!(Instant::now() < deadline, "the check never started");
                std::thread::sleep(Duration::from_millis(10));
            }
            let answer = ask(&socket, &line);
            fs::remove_file(&hold).unwrap();
            answer
        }
    });
    resident.step(&mut judge).unwrap();
    let ended = person.join();
    assert_released(held.path());
    let confirmed = ended.unwrap();
    assert_eq!(confirmed["result"]["status"], "done", "{confirmed}");
    assert!(!plan(&f.conn, control.path()).unwrap().changed);
    // The failure found under the policy read before neither counts nor moves the card.
    let strikes = || work::open_strikes(&f.conn, "L1").unwrap().len();
    assert_eq!(strikes(), 0);
    assert_eq!(row(&f, CARD).state, "checking");
    assert_eq!(pool.starts.borrow().len(), 1);
    // The next step checks the same attempt with the applied policy: that failure counts.
    resident.step(&mut judge).unwrap();
    assert!(!resident.stopping());
    assert_eq!(strikes(), 1);
    assert_eq!(row(&f, CARD).state, "ready");
    assert_eq!(pool.starts.borrow().len(), 1);
}

#[test]
fn a_plan_applied_and_undone_while_the_dispatch_probes_the_environment_starts_nothing_yet() {
    let Some(python) = pytest::python() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let (wrapper, slow, started) = slow_python(dir.path(), &python);
    let f = Registered::new();
    let before = applied_files(&f.conn);
    let control = applied_but_reserve_30(&f.conn);
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &wrapper, &pool, &mut measure, &Fixed).unwrap();
    resident
        .serve_humans_with_control(operate(), control.path().to_owned(), None)
        .unwrap();
    let reserve_before = reserve(&f.paths.human_socket());
    fs::write(&slow, "").unwrap();
    let (socket, db, folder) = (
        f.paths.human_socket(),
        f.paths.db(),
        control.path().to_owned(),
    );
    let person = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !started.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "the preflight never started"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        apply_and_undo(&socket, &db, &folder, &before);
        fs::remove_file(&slow).unwrap();
    });
    // The policy is the one read before, but applied anew: nothing starts with what was
    // read, and the manager does not stop.
    resident.step(&mut judge).unwrap();
    let ended = person.join();
    assert_released(dir.path());
    ended.unwrap();
    assert!(!resident.stopping());
    assert!(pool.starts.borrow().is_empty());
    let socket = f.paths.human_socket();
    assert_eq!(reserve(&socket), reserve_before);
    resident.step(&mut judge).unwrap();
    assert!(!resident.stopping());
    assert_eq!(pool.starts.borrow().len(), 1);
}

#[test]
fn a_check_failed_while_a_plan_is_applied_and_undone_counts_only_once_checked_again() {
    use std::time::{Duration, Instant};

    let Some(python) = pytest::python() else {
        return;
    };
    let mut spec = chore(CARD);
    spec.done_criteria.push(DoneCriterion {
        runner: "pytest".into(),
        argv: vec!["pytest".into(), "test_slow.py".into()],
        expect: Expect {
            tests_min: 1,
            failed: 0,
            skipped: 0,
        },
    });
    let f = Registered::with_card(spec);
    // The check ends only once the person is done; the baseline passes, the tree the worker
    // wrote fails.
    let held = tempfile::tempdir().unwrap();
    let hold = held.path().join("hold");
    let test = held_test(&hold, "    assert not pathlib.Path('notes.txt').exists()\n");
    let tree = one_file(&f.git, "test_slow.py", &test);
    let initial = f.git.commit_for_tree(&tree, None).unwrap();
    f.git.set_ref(MAIN, &initial).unwrap();
    let before = applied_files(&f.conn);
    let control = applied_but_reserve_30(&f.conn);
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident
        .serve_humans_with_control(operate(), control.path().to_owned(), None)
        .unwrap();
    resident.step(&mut judge).unwrap();
    pool.finish(0, pool.run(0, &f, Action::Write));
    fs::write(&hold, "").unwrap();
    let (socket, db, folder) = (
        f.paths.human_socket(),
        f.paths.db(),
        control.path().to_owned(),
    );
    let person = std::thread::spawn(move || {
        let conn = orch_store::open(&db).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while read::get_card(&conn, CARD).unwrap().unwrap().state != "checking" {
            assert!(Instant::now() < deadline, "the check never started");
            std::thread::sleep(Duration::from_millis(10));
        }
        apply_and_undo(&socket, &db, &folder, &before);
        fs::remove_file(&hold).unwrap();
    });
    resident.step(&mut judge).unwrap();
    let ended = person.join();
    assert_released(held.path());
    ended.unwrap();
    // The failure found before the policy was applied anew neither counts nor moves the
    // card, and the manager does not stop.
    let strikes = || work::open_strikes(&f.conn, "L1").unwrap().len();
    assert!(!resident.stopping());
    assert_eq!(strikes(), 0);
    assert_eq!(row(&f, CARD).state, "checking");
    resident.step(&mut judge).unwrap();
    assert!(!resident.stopping());
    assert_eq!(strikes(), 1);
    assert_eq!(row(&f, CARD).state, "ready");
    assert_eq!(pool.starts.borrow().len(), 1);
}

#[test]
fn a_stop_of_one_card_offering_or_vendor_ends_only_the_workers_it_names() {
    let Some(python) = pytest::python() else {
        return;
    };
    for scope in ["card", "offering", "vendor"] {
        let f = competing_cards();
        let clock = Manual(Cell::new(Fixed.now()));
        let mut measure = || {
            Some(Point::Mac(MacPoint {
                ts: clock.now(),
                ..roomy_mac()
            }))
        };
        let pool = Script::default();
        let mut judge = Judges::default();
        let mut resident =
            Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
        resident.serve_humans(operate()).unwrap();
        let socket = f.paths.human_socket();
        // Two workers, the second let in once the first is stable.
        resident.step(&mut judge).unwrap();
        let first = pool.starts.borrow()[0].work().attempt_id.to_owned();
        pool.initialized.borrow_mut().push(first);
        clock.0.set(Fixed.now() + 1.);
        resident.step(&mut judge).unwrap();
        clock.0.set(Fixed.now() + 1. + STABLE_S);
        resident.step(&mut judge).unwrap();
        assert_eq!(resident.active(), 2, "{scope}");
        let started: Vec<(String, String, Offering)> = pool
            .starts
            .borrow()
            .iter()
            .map(|c| {
                let job = c.work();
                (
                    job.attempt_id.to_owned(),
                    job.card.id.clone(),
                    job.offering.clone(),
                )
            })
            .collect();
        assert_eq!(started[1].1, "C00003");
        let named = &started[1].2;
        // First a stop that names neither worker: nothing ends.
        let (missed, hit) = match scope {
            "card" => (SIBLING.to_owned(), "C00003".to_owned()),
            "offering" => {
                let other = [WRITER, SECOND]
                    .into_iter()
                    .find(|o| *o != named.id)
                    .unwrap();
                assert!(started.iter().all(|s| s.2.id != other), "{started:?}");
                (other.to_owned(), named.id.clone())
            }
            _ => ("anthropic".to_owned(), named.model_vendor.clone()),
        };
        ask_while_waiting(&mut resident, &socket, scoped_stop("r-1", scope, &missed));
        resident.step(&mut judge).unwrap();
        assert!(pool.cancelled.borrow().is_empty(), "{scope}");
        ask_while_waiting(&mut resident, &socket, scoped_stop("r-2", scope, &hit));
        resident.step(&mut judge).unwrap();
        let ended: Vec<&(String, String, Offering)> = started
            .iter()
            .filter(|s| match scope {
                "card" => s.1 == hit,
                "offering" => s.2.id == hit,
                _ => s.2.model_vendor == hit,
            })
            .collect();
        assert_eq!(
            *pool.cancelled.borrow(),
            ended.iter().map(|s| s.0.clone()).collect::<Vec<_>>(),
            "{scope}"
        );
        if scope == "card" {
            assert_eq!(ended.len(), 1, "only the named card's worker");
        }
        // A step later the stop is not sent again.
        resident.step(&mut judge).unwrap();
        assert_eq!(pool.cancelled.borrow().len(), ended.len(), "{scope}");
        // The ended workers report their kill; it is never counted against the card.
        for (i, s) in started.iter().enumerate() {
            if ended.iter().any(|e| e.0 == s.0) {
                pool.finish(i, WorkResult::Infra(WorkerFailure::Transient));
            }
        }
        resident.step(&mut judge).unwrap();
        for (attempt, card, _) in &ended {
            let a = read::get_attempt(&f.conn, attempt).unwrap().unwrap();
            assert_eq!(a.outcome.as_deref(), Some("superseded"), "{scope}");
            assert!(!a.counts_as_failure, "{scope}");
            // A stopped card waits for its resume; a stopped route lets another take it.
            if scope == "card" {
                assert_eq!(row(&f, card).state, "stopped");
            }
        }
        assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
        assert!(work::open_strikes(&f.conn, "L3").unwrap().is_empty());
        let running = read::list_running_attempts(&f.conn).unwrap();
        if scope == "card" {
            // The other worker runs on.
            assert!(running.iter().any(|r| r.id == started[0].0), "{running:?}");
        }
        // Nothing runs again on what the stop names.
        for s in pool.starts.borrow().iter().skip(started.len()) {
            let job = s.work();
            assert_ne!(job.card.id, hit, "{scope}");
            assert_ne!(job.offering.id, hit, "{scope}");
            assert_ne!(job.offering.model_vendor, hit, "{scope}");
        }
    }
}

#[test]
fn a_card_stopped_while_its_check_runs_keeps_its_place_and_is_checked_after_the_resume() {
    use std::time::{Duration, Instant};

    /// Lets the check end when dropped, also when the person's thread fails.
    struct Release(PathBuf);
    impl Drop for Release {
        fn drop(&mut self) {
            let _ = fs::write(&self.0, "");
        }
    }

    let Some(python) = pytest::python() else {
        return;
    };
    let mut spec = chore(CARD);
    spec.done_criteria.push(DoneCriterion {
        runner: "pytest".into(),
        argv: vec!["pytest".into(), "test_slow.py".into()],
        expect: Expect {
            tests_min: 1,
            failed: 0,
            skipped: 0,
        },
    });
    let mut f = Registered::with_card(spec);
    // The stop goes once the check's own process runs, and the check ends only after the
    // stop is answered (or after 30 s): the answer comes while the check runs, whatever
    // the host took to prepare it.
    let mark = f.paths.root.join("check-started");
    let release = f.paths.root.join("check-release");
    let test = format!(
        "import pathlib, time\n\ndef test_slow():\n    pathlib.Path({:?}).touch()\n    \
         release, deadline = pathlib.Path({:?}), time.monotonic() + 30\n    \
         while not release.exists() and time.monotonic() < deadline:\n        \
         time.sleep(0.01)\n",
        mark.to_str().unwrap(),
        release.to_str().unwrap()
    );
    let tree = one_file(&f.git, "test_slow.py", test.as_bytes());
    let initial = f.git.commit_for_tree(&tree, None).unwrap();
    f.git.set_ref(MAIN, &initial).unwrap();
    let pool = Script::default();
    let mut judge = Judges::default();
    judge.results.push_back(pass());
    let clock = Manual(Cell::new(Fixed.now()));
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
    resident.serve_humans(operate()).unwrap();
    resident.step(&mut judge).unwrap();
    pool.finish(0, pool.run(0, &f, Action::Write));
    let socket = f.paths.human_socket();
    let person = std::thread::spawn(move || {
        let _release = Release(release);
        let deadline = Instant::now() + Duration::from_secs(30);
        while !mark.exists() {
            assert!(Instant::now() < deadline, "the check never started");
            std::thread::sleep(Duration::from_millis(10));
        }
        let started = Instant::now();
        (
            ask(&socket, &scoped_stop("r-1", "card", CARD)),
            started.elapsed(),
        )
    });
    resident.step(&mut judge).unwrap();
    let (stop, took) = person.join().unwrap();
    assert_eq!(stop["result"]["status"], "done", "{stop}");
    assert!(took < Duration::from_secs(1), "{took:?}");
    // The check's result neither moves the card nor counts.
    assert_eq!(row(&f, CARD).state, "checking");
    let checked = |f: &Registered| -> i64 {
        f.conn
            .query_row(
                "SELECT count(*) FROM check_results WHERE purpose='attempt'",
                [],
                |r| r.get(0),
            )
            .unwrap()
    };
    assert_eq!(checked(&f), 0);
    assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
    assert_eq!(judge.results.len(), 1);
    // While the stop holds, the check is not run again.
    let started = Instant::now();
    resident.step(&mut judge).unwrap();
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(row(&f, CARD).state, "checking");
    // After the resume it is checked and goes on.
    orch_store::write(&mut f.conn, |tx| {
        clear_stop(tx, StopScope::Card, Some(CARD), Fixed.now())
    })
    .unwrap();
    // A card that did not move waits 10 s before it is looked at again.
    clock.0.set(Fixed.now() + 11.);
    resident.step(&mut judge).unwrap();
    assert_eq!(checked(&f), 1);
    assert!(judge.results.is_empty());
    assert_eq!(row(&f, CARD).state, "merged");
}

/// A Python that, while `slow` exists, marks `started` and then waits until `slow` is gone
/// (at most 30 s, then it leaves `slow.expired` for [`assert_released`]) before it runs: a
/// preflight of the check environment that ends only once the person is done.
fn slow_python(dir: &Path, python: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let wrapper = dir.join("python3");
    let (slow, started) = (dir.join("slow"), dir.join("started"));
    let slow_text = slow.display();
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nif [ -e '{slow_text}' ]; then\n  touch '{}'\n  i=0\n  \
             while [ -e '{slow_text}' ] && [ $i -lt 300 ]; do sleep 0.1; i=$((i + 1)); done\n  \
             if [ -e '{slow_text}' ]; then touch '{slow_text}.expired'; fi\n\
             fi\nexec '{}' \"$@\"\n",
            started.display(),
            python.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    (wrapper, slow, started)
}

/// A slow pytest file: its test waits while `hold` exists (at most 30 s, then it leaves
/// `hold.expired` for [`assert_released`]) and then runs the lines `then`, so a check that
/// starts while `hold` is there ends only once it is gone.
fn held_test(hold: &Path, then: &str) -> Vec<u8> {
    format!(
        "import pathlib, time\n\ndef test_slow():\n    deadline = time.monotonic() + 30\n    \
         while pathlib.Path({hold:?}).exists() and time.monotonic() < deadline:\n        \
         time.sleep(0.05)\n    \
         if pathlib.Path({hold:?}).exists():\n        \
         pathlib.Path({hold:?} + '.expired').touch()\n{then}"
    )
    .into_bytes()
}

/// Fails when a wait of [`slow_python`] or [`held_test`] in `dir` ran its 30 s out with its
/// file still there: the runner was too slow for the person to be answered first, so what
/// the test then finds is not what it checks.
fn assert_released(dir: &Path) {
    let expired: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .filter(|name| name.to_string_lossy().ends_with(".expired"))
        .collect();
    assert!(
        expired.is_empty(),
        "a hold ran out before the person was answered (a slow runner): {expired:?}"
    );
}

/// Waits for `started`, then sends `line` and returns the answer with the time it took. The
/// preflight is fast again once the person is answered.
fn ask_when_started(
    socket: PathBuf,
    started: PathBuf,
    slow: PathBuf,
    line: String,
) -> std::thread::JoinHandle<(serde_json::Value, std::time::Duration)> {
    use std::time::{Duration, Instant};

    std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !started.exists() {
            assert!(Instant::now() < deadline, "the preflight never started");
            std::thread::sleep(Duration::from_millis(10));
        }
        let at = Instant::now();
        let answer = ask(&socket, &line);
        let took = at.elapsed();
        fs::remove_file(&slow).unwrap();
        (answer, took)
    })
}

#[test]
fn a_card_stopped_while_its_check_environment_is_probed_is_answered_at_once() {
    use std::time::Duration;

    let Some(python) = pytest::python() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let (wrapper, slow, started) = slow_python(dir.path(), &python);
    let mut spec = chore(CARD);
    spec.done_criteria.push(DoneCriterion {
        runner: "pytest".into(),
        argv: vec!["pytest".into(), "test_ok.py".into()],
        expect: Expect {
            tests_min: 1,
            failed: 0,
            skipped: 0,
        },
    });
    let mut f = Registered::with_card(spec);
    // Each run of the test adds a line.
    let runs = f.paths.root.join("test-runs");
    let test = format!(
        "def test_ok():\n    with open({:?}, 'a') as runs:\n        runs.write('run\\n')\n",
        runs.to_str().unwrap()
    );
    let count = || fs::read_to_string(&runs).map_or(0, |s| s.lines().count());
    let tree = one_file(&f.git, "test_ok.py", test.as_bytes());
    let initial = f.git.commit_for_tree(&tree, None).unwrap();
    f.git.set_ref(MAIN, &initial).unwrap();
    let pool = Script::default();
    let mut judge = Judges::default();
    judge.results.push_back(pass());
    let clock = Manual(Cell::new(Fixed.now()));
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &wrapper, &pool, &mut measure, &clock).unwrap();
    resident.serve_humans(operate()).unwrap();
    resident.step(&mut judge).unwrap();
    pool.finish(0, pool.run(0, &f, Action::Write));
    // The worker is done: the next step saves its result and then probes the environment of
    // the check, slowly.
    fs::write(&slow, "").unwrap();
    let person = ask_when_started(
        f.paths.human_socket(),
        started,
        slow,
        scoped_stop("r-1", "card", CARD),
    );
    resident.step(&mut judge).unwrap();
    let ended = person.join();
    assert_released(dir.path());
    let (stop, took) = ended.unwrap();
    assert_eq!(stop["result"]["status"], "done", "{stop}");
    assert!(took < Duration::from_secs(1), "{took:?}");
    // The check does not start: the card stays and nothing counts.
    assert_eq!(count(), 0);
    assert_eq!(row(&f, CARD).state, "checking");
    let checked = |f: &Registered| -> i64 {
        f.conn
            .query_row(
                "SELECT count(*) FROM check_results WHERE purpose='attempt'",
                [],
                |r| r.get(0),
            )
            .unwrap()
    };
    assert_eq!(checked(&f), 0);
    assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
    assert_eq!(judge.results.len(), 1);
    orch_store::write(&mut f.conn, |tx| {
        clear_stop(tx, StopScope::Card, Some(CARD), Fixed.now())
    })
    .unwrap();
    clock.0.set(Fixed.now() + 11.);
    resident.step(&mut judge).unwrap();
    assert_eq!(count(), 1);
    assert_eq!(checked(&f), 1);
    assert_eq!(row(&f, CARD).state, "merged");
}

#[test]
fn a_person_is_answered_while_the_dispatch_probes_the_environment() {
    use std::time::Duration;

    let Some(python) = pytest::python() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let (wrapper, slow, started) = slow_python(dir.path(), &python);
    let f = Registered::new();
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &wrapper, &pool, &mut measure, &Fixed).unwrap();
    resident.serve_humans(operate()).unwrap();
    fs::write(&slow, "").unwrap();
    let person = ask_when_started(f.paths.human_socket(), started, slow, act_line("pause"));
    resident.step(&mut judge).unwrap();
    let ended = person.join();
    assert_released(dir.path());
    let (pause, took) = ended.unwrap();
    assert_eq!(pause["result"]["status"], "done", "{pause}");
    assert!(took < Duration::from_secs(1), "{took:?}");
    // The pause answered during the preflight holds the dispatch.
    assert!(control::paused(&f.conn).unwrap());
    assert!(pool.starts.borrow().is_empty());
    assert_eq!(pool.binds.get(), 0);
}

#[test]
fn a_person_is_answered_while_the_baseline_runs_and_a_pause_then_holds_the_dispatch() {
    use std::time::{Duration, Instant};

    let Some(python) = pytest::python() else {
        return;
    };
    let mut f = Registered::new();
    let mark = f.paths.root.join("baseline-started");
    let test = format!(
        "import pathlib, time\n\ndef test_slow():\n    pathlib.Path({:?}).touch()\n    time.sleep(3)\n",
        mark.to_str().unwrap()
    );
    let tree = one_file(&f.git, "test_slow.py", test.as_bytes());
    f.git
        .set_ref(MAIN, &f.git.commit_for_tree(&tree, None).unwrap())
        .unwrap();
    orch_store::write(&mut f.conn, |tx| {
        kv_set(
            tx,
            "repo:R1:full_test",
            &json!({"runner":"pytest","argv":["pytest","-q","test_slow.py"]}),
            Fixed.now(),
        )
    })
    .unwrap();
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident.serve_humans(operate()).unwrap();
    let socket = f.paths.human_socket();
    let person = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !mark.exists() {
            assert!(Instant::now() < deadline, "the baseline never started");
            std::thread::sleep(Duration::from_millis(10));
        }
        let started = Instant::now();
        (ask(&socket, &act_line("pause")), started.elapsed())
    });
    let started = Instant::now();
    resident.step(&mut judge).unwrap();
    let stepped = started.elapsed();
    let (pause, took) = person.join().unwrap();
    assert_eq!(pause["result"]["status"], "done", "{pause}");
    assert!(stepped >= Duration::from_secs(3), "{stepped:?}");
    assert!(took < Duration::from_secs(1), "{took:?} of {stepped:?}");
    // The baseline passed, but the pause answered during it holds the dispatch: the claim
    // refuses before anything is bound.
    assert!(control::paused(&f.conn).unwrap());
    assert!(pool.starts.borrow().is_empty());
    assert_eq!(pool.binds.get(), 0);
}

/// A card in review that resume() skips (here: stopped by the person while it
/// is judging) must not cap the workers at one. With seats and memory free, a second
/// independent ready card starts next to the first.
#[test]
fn a_stopped_card_in_review_does_not_limit_the_workers_to_one() {
    struct Unavailable(usize);
    impl orch_engine::manager::ports::LiveJudge for Unavailable {
        fn try_judge(&mut self, _: Review<'_>, _: &str) -> Result<Verdict, WorkerFailure> {
            self.0 += 1;
            Err(WorkerFailure::Transient)
        }
    }

    let Some(python) = pytest::python() else {
        return;
    };
    let mut f = competing_cards();
    let clock = Manual(Cell::new(Fixed.now()));
    let mut measure = || {
        Some(Point::Mac(MacPoint {
            ts: clock.now(),
            ..roomy_mac()
        }))
    };
    let pool = Script::default();
    let mut judge = Unavailable(0);
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
    resident.step(&mut judge).unwrap();
    assert_eq!(resident.active(), 1);
    assert_eq!(pool.starts.borrow()[0].work().card.id, CARD);
    pool.finish(0, pool.run(0, &f, Action::Write));
    // The card is checked and waits for a verifier that is not reachable yet; meanwhile the
    // next independent card starts.
    for i in 0..6 {
        clock.0.set(Fixed.now() + 1. + i as f64);
        resident.step(&mut judge).unwrap();
        if resident.active() == 1 {
            break;
        }
    }
    assert_eq!(row(&f, CARD).state, "judging");
    assert_eq!(resident.active(), 1);
    assert_eq!(pool.starts.borrow()[1].work().card.id, "C00003");
    let calls = judge.0;
    assert!(calls >= 1);
    // The person stops the card under review (`stop --card C00001`).
    let now = clock.now();
    orch_store::write(&mut f.conn, |tx| {
        control::stop(tx, "card", Some(CARD), 1, now)
            .map(|_| ())
            .map_err(|_| orch_store::StoreError::Invalid("cannot stop the card"))
    })
    .unwrap();
    // Long after the admission gate allows the next worker and the card's 60 s delay ended.
    let mut admitted = Vec::new();
    for i in 0..6 {
        clock.0.set(Fixed.now() + 2. * MAX_WAIT_S + 10. * i as f64);
        resident.step(&mut judge).unwrap();
        admitted.push(resident.active());
    }
    assert_eq!(row(&f, CARD).state, "judging");
    assert_eq!(judge.0, calls, "the stopped card was not judged again");
    let started: Vec<_> = pool
        .starts
        .borrow()
        .iter()
        .map(|c| c.work().card.id.clone())
        .collect();
    assert!(
        resident.active() >= 2,
        "only one worker runs while the stopped card waits in judging: active per step {admitted:?}, started {started:?}"
    );
}

/// DESIGN §5: drift blocks one CLI version. When the manager's copy moves to another one,
/// what that drift turned off runs again; what was off before stays off.
#[test]
fn a_drift_disable_lasts_only_as_long_as_the_pinned_cli_version() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let pin = |version: &str| {
        let dir = f.paths.root.join("cli/codex");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("state.json"),
            serde_json::json!({"v": 1, "harness": "codex", "current": version}).to_string(),
        )
        .unwrap();
    };
    let state = |conn: &Connection| disabled_reason(conn, WRITER);
    pin("1.0.0");
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident.step(&mut judge).unwrap();
    pool.finish(0, WorkResult::Infra(WorkerFailure::Drift));
    for _ in 0..3 {
        resident.step(&mut judge).unwrap();
    }
    let off = state(&f.conn).expect("drift turns the offering off");
    assert!(off.contains("1.0.0"), "the reason names the version: {off}");
    assert_eq!(pool.starts.borrow().len(), 1);
    pin("1.0.1");
    for _ in 0..3 {
        resident.step(&mut judge).unwrap();
    }
    assert_eq!(state(&f.conn), None);
    assert_eq!(pool.starts.borrow().len(), 2, "the card runs again");
}

/// The version is the one that drifted, also when the drift is collected while stopping.
#[test]
fn a_drift_collected_while_stopping_keeps_the_version_it_was_seen_with() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let pin = |version: &str| {
        let dir = f.paths.root.join("cli/codex");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("state.json"),
            serde_json::json!({"v": 1, "harness": "codex", "current": version}).to_string(),
        )
        .unwrap();
    };
    pin("1.0.0");
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident.step(&mut judge).unwrap();
    assert!(control::write_stop_file(&f.paths.stop_request(), Fixed.now()).unwrap());
    pool.finish(0, WorkResult::Infra(WorkerFailure::Drift));
    for _ in 0..3 {
        if resident.step(&mut judge).unwrap() == Step::Stopped {
            break;
        }
    }
    drop(resident);
    pin("1.0.1");
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident.step(&mut judge).unwrap();
    assert_eq!(disabled_reason(&f.conn, WRITER), None);
}

/// A skipped card never merges, so the cards that wait on it go to the person.
#[test]
fn a_skipped_cards_dependent_is_held_for_a_person() {
    let Some(python) = pytest::python() else {
        return;
    };
    let mut f = Registered::new();
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident.step(&mut judge).unwrap();
    assert_eq!(pool.starts.borrow()[0].work().card.id, CARD);
    pool.finish(0, blocked());
    resident.step(&mut judge).unwrap();
    assert_eq!(row(&f, CARD).state, "held");
    assert_eq!(row(&f, SIBLING).state, "waiting");

    orch_engine::hold_actions::skip_card(&mut f.conn, CARD, Fixed.now()).unwrap();
    for _ in 0..3 {
        resident.step(&mut judge).unwrap();
    }

    let sibling = row(&f, SIBLING);
    assert_eq!(sibling.state, "held");
    assert_eq!(sibling.hold_kind.as_deref(), Some("blocked"));
    let hold = read::card_hold(&f.conn, SIBLING).unwrap().unwrap();
    assert!(hold.reason.unwrap().contains(CARD));
    let diagnosis =
        orch_engine::uxview::diagnosis::load_diagnosis(&f.conn, SIBLING, None, None, vec![])
            .unwrap()
            .unwrap();
    assert_eq!(
        diagnosis.summary.0.key,
        orch_contract::MessageKey::DiagnosisBlockedMissingSubtask
    );
    // It never ran, so no line may say that failures in a row hold it.
    assert_eq!(
        diagnosis.summary.1.key,
        orch_contract::MessageKey::DiagnosisVerdictNotJudged
    );
    // No worker reported anything: the reason names the dependency.
    assert_eq!(
        reason(&f, SIBLING, Fixed.now()),
        format!("card:dependency_skipped {CARD}")
    );
}

/// One card in review whose pin can no longer be loaded must not stop the others. Build
/// SIBLING waits in judging, and the person edits held build C00003 of the same test card so
/// that the test card's acceptance paths widen: SIBLING's pin then fails to load. Each such
/// card backs off and is then held, and the independent card C00004 still starts.
#[test]
fn a_card_whose_pin_fails_backs_off_alone_and_is_then_held() {
    struct OnlyTests(usize);
    impl orch_engine::manager::ports::LiveJudge for OnlyTests {
        fn try_judge(&mut self, job: Review<'_>, _: &str) -> Result<Verdict, WorkerFailure> {
            self.0 += 1;
            if job.card.spec.kind == CardKind::Test {
                Ok(pass())
            } else {
                Err(WorkerFailure::Transient)
            }
        }
    }
    use super::local_flow::{TEST, pair};

    let Some(python) = pytest::python() else {
        return;
    };
    let mut f = pair();
    orch_store::write(&mut f.conn, |tx| {
        let mut spec = CardSpec::new("C00003", CardKind::Build, "Extra", "Add extra");
        spec.size_planned = orch_engine::model::Size::Standard;
        spec.owns_paths = vec!["extra.py".into()];
        spec.done_criteria.push(DoneCriterion {
            runner: "pytest".into(),
            argv: vec!["pytest".into(), "test_calc.py".into()],
            expect: Expect {
                tests_min: 1,
                failed: 0,
                skipped: 0,
            },
        });
        spec.acceptance = Some(Acceptance {
            card: CARD.into(),
            paths: vec!["test_calc.py".into()],
            test_ids: vec!["test_calc.py::test_add".into()],
        });
        let now = Fixed.now();
        work::insert_lineage(tx, "L3", "R1", &spec.owns_paths, &[], now)?;
        work::insert_cards(
            tx,
            &[work::NewCard {
                id: "C00003",
                goal_id: "G1",
                repo_id: "R1",
                lineage_id: "L3",
                slug: "C00003",
                kind: kind_str(spec.kind),
                spec: &spec_to_value(&spec),
                depends_on: &[],
                state: "waiting",
                acceptance_ref: None,
                acceptance_hashes: &[],
                hold_reason: None,
                hold_kind: None,
                created_at: Some(Fixed.now() + 1.),
            }],
            now,
        )?;
        Ok(())
    })
    .unwrap();
    let clock = Manual(Cell::new(Fixed.now()));
    let pool = Script::default();
    let mut judge = OnlyTests(0);
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
    let tick = |resident: &mut Resident<'_, &Script>, judge: &mut OnlyTests, at: f64| {
        clock.0.set(at);
        resident.step(judge)
    };
    let mut at = Fixed.now();
    tick(&mut resident, &mut judge, at).unwrap();
    assert_eq!(pool.starts.borrow()[0].work().card.id, CARD);
    pool.finish(
        0,
        pool.run(0, &f, Action::Change("test_calc.py", TEST, false)),
    );
    for _ in 0..8 {
        at += 11.;
        tick(&mut resident, &mut judge, at).unwrap();
        if pool.starts.borrow().len() == 2 {
            break;
        }
    }
    assert_eq!(row(&f, CARD).state, "pinned");
    assert_eq!(pool.starts.borrow()[1].work().card.id, SIBLING);
    let code = "def add(a, b):\n    return a + b\n";
    pool.finish(1, pool.run(1, &f, Action::Change("calc.py", code, false)));
    // SIBLING passes its checks and waits for the verifier; C00003 starts and is blocked.
    for _ in 0..8 {
        at += 61.;
        tick(&mut resident, &mut judge, at).unwrap();
        if pool.starts.borrow().len() == 3 {
            break;
        }
    }
    assert_eq!(row(&f, SIBLING).state, "judging");
    assert_eq!(pool.starts.borrow()[2].work().card.id, "C00003");
    pool.finish(2, blocked());
    at += 1.;
    tick(&mut resident, &mut judge, at).unwrap();
    assert_eq!(row(&f, "C00003").state, "held");
    // The person edits the held build's acceptance paths (HoldEditCard).
    let patch = serde_json::json!({
        "acceptance": {
            "card": CARD,
            "paths": ["test_calc.py", "calc.py"],
            "test_ids": ["test_calc.py::test_add"],
        }
    });
    let edited =
        orch_engine::hold_actions::edit_card(&mut f.conn, "C00003", &patch.to_string(), false, at)
            .unwrap();
    assert!(
        matches!(
            edited,
            orch_engine::hold_actions::HoldActionOutcome::Applied { .. }
        ),
        "{edited:?}"
    );
    orch_store::write(&mut f.conn, |tx| {
        let mut spec = CardSpec::new("C00004", CardKind::Chore, "Notes", "Write notes");
        spec.owns_paths = vec!["notes.md".into()];
        work::insert_lineage(tx, "L4", "R1", &spec.owns_paths, &[], at)?;
        work::insert_cards(
            tx,
            &[work::NewCard {
                id: "C00004",
                goal_id: "G1",
                repo_id: "R1",
                lineage_id: "L4",
                slug: "C00004",
                kind: kind_str(spec.kind),
                spec: &spec_to_value(&spec),
                depends_on: &[],
                state: "waiting",
                acceptance_ref: None,
                acceptance_hashes: &[],
                hold_reason: None,
                hold_kind: None,
                created_at: Some(Fixed.now() + 2.),
            }],
            at,
        )
    })
    .unwrap();
    for _ in 0..12 {
        at += 601.;
        // The failure is still reported, once per try.
        let _ = tick(&mut resident, &mut judge, at);
        // Reviews wait for the running batch, so end the independent card once it starts.
        if pool.starts.borrow().len() == 4 && resident.active() == 1 {
            pool.finish(3, blocked());
        }
        if row(&f, SIBLING).state == "held" {
            break;
        }
    }
    assert!(!resident.stopping());
    let sibling = row(&f, SIBLING);
    assert_eq!(sibling.state, "held");
    assert_eq!(sibling.hold_kind.as_deref(), Some("infra"));
    let hold = read::card_hold(&f.conn, SIBLING).unwrap().unwrap();
    assert!(hold.reason.unwrap().contains("calc.py"));
    assert!(
        pool.starts
            .borrow()
            .iter()
            .any(|s| s.work().card.id == "C00004"),
        "the broken card blocked dispatch"
    );
}

/// A criterion whose runner the engine cannot run (here vitest, put on a held card by the
/// person's edit) holds the card as a card problem instead of leaving it in `checking`
/// (DESIGN §8.1).
#[test]
fn a_card_whose_runner_cannot_run_is_held_with_the_runner_as_the_reason() {
    let Some(python) = pytest::python() else {
        return;
    };
    let mut f = Registered::new();
    let clock = Manual(Cell::new(Fixed.now()));
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
    resident.step(&mut judge).unwrap();
    pool.finish(0, blocked());
    resident.step(&mut judge).unwrap();
    assert_eq!(row(&f, CARD).state, "held");
    // The person edits the held card's criterion (HoldEditCard) to the repo's JS runner.
    let mut edited = chore(CARD);
    edited.done_criteria.push(DoneCriterion {
        runner: "vitest".into(),
        argv: vec![
            "npx".into(),
            "vitest".into(),
            "run".into(),
            "tests/foo.test.ts".into(),
        ],
        expect: Expect {
            tests_min: 1,
            failed: 0,
            skipped: 0,
        },
    });
    let patch = serde_json::json!({
        "done_criteria": spec_to_value(&edited)["done_criteria"].clone()
    });
    let outcome = orch_engine::hold_actions::edit_card(
        &mut f.conn,
        CARD,
        &patch.to_string(),
        false,
        clock.now(),
    )
    .unwrap();
    assert!(
        matches!(
            outcome,
            orch_engine::hold_actions::HoldActionOutcome::Applied { .. }
        ),
        "{outcome:?}"
    );
    for i in 0..4 {
        clock.0.set(Fixed.now() + 1. + i as f64);
        resident.step(&mut judge).unwrap();
        if pool.starts.borrow().len() == 2 {
            break;
        }
    }
    assert_eq!(
        pool.starts.borrow().len(),
        2,
        "the edited card was not retried"
    );
    pool.finish(1, pool.run(1, &f, Action::Write));
    let mut states = Vec::new();
    for i in 0..8 {
        // Each unchanged turn waits 10 s before the card is looked at again.
        clock.0.set(Fixed.now() + 100. + 11. * i as f64);
        resident.step(&mut judge).unwrap();
        states.push(row(&f, CARD).state);
    }
    let card = row(&f, CARD);
    assert_eq!(card.state, "held", "states {states:?}");
    assert_eq!(card.hold_kind.as_deref(), Some("card_problem"));
    let hold = read::card_hold(&f.conn, CARD).unwrap().unwrap();
    assert!(hold.reason.unwrap().contains("vitest"));
    // The person who opens the hold reads it too.
    let shown =
        orch_engine::uxview::diagnosis::load_diagnosis(&f.conn, CARD, None, None, Vec::new())
            .unwrap()
            .unwrap();
    let told = |line: &orch_contract::DisplayText| line.text.contains("vitest");
    assert!(shown.log_tail.iter().any(told), "{:?}", shown.log_tail);
}

/// Every unfinished card's reason code, and the check that nothing stands unexplained: with no
/// worker running, no card may be left waiting for a next step that does not take it.
fn reasons(f: &Registered) -> std::collections::BTreeMap<String, String> {
    use orch_engine::manager::stall::{Stall, stalls};
    assert!(read::list_running_attempts(&f.conn).unwrap().is_empty());
    let stalls = stalls(&f.conn, Fixed.now()).unwrap();
    for card in read::list_cards(&f.conn, Default::default()).unwrap() {
        if matches!(card.state.as_str(), "merged" | "cancelled") {
            continue;
        }
        let why = &stalls[&card.id].why;
        assert_ne!(
            *why,
            Stall::Next,
            "{} {} has no reason",
            card.id,
            card.state
        );
    }
    stalls
        .into_iter()
        .map(|(id, stalled)| (id, stalled.why.code()))
        .collect()
}

#[test]
fn every_card_has_a_reason_when_nothing_runs() {
    let Some(python) = pytest::python() else {
        return;
    };
    let mut f = Registered::new();
    let pool = Script::default();
    pool.busy.set(true);
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    macro_rules! settle {
        () => {{
            for _ in 0..3 {
                resident.step(&mut judge).unwrap();
            }
            reasons(&f)
        }};
    }
    let waits = format!("order:dependency {CARD}");

    // No seat takes the card.
    let found = settle!();
    assert_eq!(found[CARD], "environment:worker_unavailable");
    assert_eq!(found[SIBLING], waits);

    // The person pauses the queue, then stops the card.
    let now = Fixed.now();
    orch_store::write(&mut f.conn, |tx| {
        orch_store::write::kv_set(
            tx,
            orch_engine::control::PAUSE_KV_KEY,
            &serde_json::json!(true),
            now,
        )
    })
    .unwrap();
    assert_eq!(settle!()[CARD], "person:paused");
    orch_store::write(&mut f.conn, |tx| {
        orch_store::write::kv_set(
            tx,
            orch_engine::control::PAUSE_KV_KEY,
            &serde_json::json!(false),
            now,
        )
    })
    .unwrap();

    // Every route is off.
    f.conn
        .execute("UPDATE offerings SET disabled = 1", [])
        .unwrap();
    assert_eq!(settle!()[CARD], "environment:no_route");

    // The screens get the same reason.
    let facts = orch_engine::uxview::EngineFacts::new("R1", 1.0);
    let snap = orch_engine::uxview::explained(
        &f.conn,
        &facts,
        Fixed.now(),
        &mut orch_engine::uxview::TodoVersions::new(),
    )
    .unwrap();
    let shown = |id: &str| {
        let card = snap.cards.iter().find(|c| c.card_id == id).unwrap();
        let line = card.activity.clone().unwrap();
        line.object.unwrap().text
    };
    assert_eq!(shown(CARD), "environment:no_route");
    assert_eq!(shown(SIBLING), waits);

    // A held card keeps its class apart from the environment's.
    f.conn
        .execute("UPDATE offerings SET disabled = 0", [])
        .unwrap();
    pool.busy.set(false);
    let started = pool.starts.borrow().len();
    for _ in 0..3 {
        resident.step(&mut judge).unwrap();
    }
    assert_eq!(pool.starts.borrow().len(), started + 1);
    pool.finish(started, blocked());
    let found = settle!();
    assert_eq!(found[CARD], "card:held_blocked");
    assert_eq!(found[SIBLING], waits);
}

/// A card that fails only when it is claimed still backs off further each time and is held:
/// asking whether it may be claimed touches nothing of what failed, so it clears no streak.
#[test]
fn a_card_whose_claim_keeps_failing_backs_off_further_and_is_then_held() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let clock = Manual(Cell::new(Fixed.now()));
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
    // The claim takes the repository's lock, which a directory in its place refuses.
    let canonical: String = f
        .conn
        .query_row(
            "SELECT canonical_path FROM repos WHERE id = 'R1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    std::fs::create_dir(orch_engine::gitops::lock_path_for(canonical.as_ref())).unwrap();

    let mut waits = Vec::new();
    for _ in 0..5 {
        assert!(resident.step(&mut judge).is_err());
        let retry = work::get_card_retry(&f.conn, CARD)
            .unwrap()
            .unwrap_or_default();
        waits.push(retry.not_before - clock.0.get());
        clock.0.set(clock.0.get() + 1000.0);
    }

    let card = row(&f, CARD);
    assert_eq!(card.state, "held", "waits: {waits:?}");
    assert_eq!(card.hold_kind.as_deref(), Some("infra"));
    assert_eq!(waits[..4], [30.0, 60.0, 120.0, 240.0]);
    assert!(pool.starts.borrow().is_empty());
}

fn reason(f: &Registered, id: &str, now: f64) -> String {
    orch_engine::manager::stall::stalls(&f.conn, now).unwrap()[id]
        .why
        .code()
}

/// A judging card's reason comes from the judge's own choice of verifier, not from whether
/// any verifier is on.
#[test]
fn a_judging_card_without_a_verifier_it_can_use_says_why() {
    struct Timeout;
    impl orch_engine::manager::ports::LiveJudge for Timeout {
        fn try_judge(&mut self, _: Review<'_>, _: &str) -> Result<Verdict, WorkerFailure> {
            Err(WorkerFailure::Timeout)
        }
    }
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let clock = Manual(Cell::new(Fixed.now()));
    let pool = Script::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
    resident.step(&mut Timeout).unwrap();
    pool.finish(0, pool.run(0, &f, Action::Write));
    resident.step(&mut Timeout).unwrap();
    assert_eq!(row(&f, CARD).state, "judging");

    // The one verifier is set aside for a while.
    let until = Fixed.now() + 900.;
    let next = orch_engine::manager::stall::next_retry(&f.conn, Fixed.now()).unwrap();
    assert_eq!(next, Some(until));
    assert_eq!(
        reason(&f, CARD, Fixed.now()),
        format!("environment:retry_at {until:.0}")
    );
    // Back again, but the model that built the card is the verifier's own.
    let attempt = read::list_attempts_for_card(&f.conn, CARD)
        .unwrap()
        .pop()
        .unwrap();
    f.conn
        .execute(
            "UPDATE kv SET value = ? WHERE key = ?",
            (
                serde_json::json!({"model_vendor": "anthropic", "model": "other-model"})
                    .to_string(),
                format!("attempt:{}:builder", attempt.id),
            ),
        )
        .unwrap();
    assert_eq!(reason(&f, CARD, until), "environment:no_cross_verifier");
}

#[test]
fn one_model_builds_and_judges_only_the_goal_a_person_accepted_it_for() {
    use orch_contract::{
        ActionKind, ActionParams, ActionStatus, JudgeDiversity, LandingTarget, TodoKind,
    };
    let Some(python) = pytest::python() else {
        return;
    };
    let mut f = registered_build();
    // The critic is now the one model of every role.
    apply_files_with_routes(&f.conn, "", "", 3, true);
    f.conn
        .execute(
            "UPDATE offerings SET in_config = 0 WHERE harness = 'codex'",
            [],
        )
        .unwrap();
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    let shown = |conn: &Connection| {
        let facts = orch_engine::uxview::EngineFacts::new("R1", 1.0);
        let mut versions = orch_engine::uxview::TodoVersions::new();
        orch_engine::uxview::explained(conn, &facts, Fixed.now(), &mut versions).unwrap()
    };
    let error = |answer: orch_contract::ActionResponse| {
        assert_eq!(answer.status, ActionStatus::Rejected);
        answer.error.unwrap().message.key.as_str()
    };
    let accept = || ActionParams::GoalAcceptSingleJudge {
        goal_id: "G1".into(),
    };
    let land = |target| ActionParams::LandingApply {
        goal_id: "G1".into(),
        target,
        branch: None,
    };

    for _ in 0..3 {
        resident.step(&mut judge).unwrap();
    }
    assert!(pool.starts.borrow().is_empty());
    assert_eq!(
        reason(&f, CARD, Fixed.now()),
        "environment:no_cross_verifier"
    );
    let snap = shown(&f.conn);
    let row = snap
        .todo
        .decide_now
        .iter()
        .find(|item| item.kind == TodoKind::NoCrossVerifier)
        .unwrap();
    assert_eq!(row.item_id, "no_cross_verifier:G1");
    assert_eq!(
        row.actions[0].action,
        Some(ActionKind::GoalAcceptSingleJudge)
    );

    let answer = act(&mut f.conn, accept());
    assert_eq!(answer.status, ActionStatus::Done, "{:?}", answer.error);
    let snap = shown(&f.conn);
    assert_eq!(snap.goals[0].single_judge.as_ref().unwrap().by, "human");
    assert!(
        !snap
            .todo
            .decide_now
            .iter()
            .any(|item| item.kind == TodoKind::NoCrossVerifier)
    );
    resident.step(&mut judge).unwrap();
    assert_eq!(pool.starts.borrow().len(), 1);
    f.conn
        .execute("UPDATE goals SET phase = 'running'", [])
        .unwrap();
    assert_eq!(
        shown(&f.conn).modes.judge_diversity,
        JudgeDiversity::SingleModel
    );

    // Its work goes to a branch only, and nowhere with nobody there.
    let main = act(&mut f.conn, land(LandingTarget::Main));
    assert_eq!(error(main), "error.single_judge");
    let branch = act(&mut f.conn, land(LandingTarget::Branch));
    assert_eq!(error(branch), "error.conflict", "the goal is not finished");
    apply_files_with_routes(&f.conn, "", "[run]\nmode = 'unattended'\n", 4, true);
    let branch = act(&mut f.conn, land(LandingTarget::Branch));
    assert_eq!(error(branch), "error.single_judge");
    // The word given before does not count there, and giving it again is no answer either.
    assert_eq!(error(act(&mut f.conn, accept())), "error.single_judge");
}

/// The person is asked only when no other model is left: nothing to accept is refused.
#[test]
fn a_single_judge_is_not_accepted_where_another_model_judges() {
    use orch_contract::{ActionParams, ActionStatus};
    let mut f = registered_build();
    for goal_id in ["G1", "G9"] {
        let goal_id = goal_id.into();
        let answer = act(&mut f.conn, ActionParams::GoalAcceptSingleJudge { goal_id });
        assert_eq!(answer.status, ActionStatus::Rejected);
    }
    assert!(orch_store::v4::single_judges(&f.conn).unwrap().is_empty());
}

/// A card that waits on an undone dependency says so while ready or queued, not only while it
/// waits to be promoted.
#[test]
fn a_ready_or_queued_card_names_the_dependency_that_was_undone() {
    let f = Registered::new();
    f.conn
        .execute_batch(&format!(
            "UPDATE cards SET state='held', hold_kind='human_undo' WHERE id='{CARD}';
             UPDATE cards SET state='ready' WHERE id='{SIBLING}';"
        ))
        .unwrap();
    let waits = format!("order:dependency {CARD}");
    assert_eq!(reason(&f, SIBLING, Fixed.now()), waits);
    f.conn
        .execute("UPDATE cards SET state='queued' WHERE id = ?", [SIBLING])
        .unwrap();
    assert_eq!(reason(&f, SIBLING, Fixed.now()), waits);
}

/// A verdict refused for want of memory or disk is the card's reason.
#[test]
fn a_judge_refused_by_admission_is_the_cards_reason() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let pool = Script::default();
    let mut judge = Judges::default();
    let clock = Manual(Cell::new(Fixed.now()));
    let full = Cell::new(false);
    let mut measure = || {
        Some(Point::Mac(MacPoint {
            ts: clock.now(),
            pressure: if full.get() { "critical" } else { "normal" }.into(),
            ..roomy_mac()
        }))
    };
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
    resident.step(&mut judge).unwrap();
    pool.finish(0, pool.run(0, &f, Action::Write));
    full.set(true);
    for n in 1..=3 {
        clock.0.set(Fixed.now() + f64::from(n) * MAC_PERIOD_S);
        resident.step(&mut judge).unwrap();
    }
    assert_eq!(row(&f, CARD).state, "judging");
    assert_eq!(reason(&f, CARD, clock.now()), "environment:admission");
    // Judges run beside workers: one that runs is not what this card waits for.
    f.conn
        .execute("UPDATE cards SET state='running' WHERE id=?", [SIBLING])
        .unwrap();
    assert_eq!(reason(&f, CARD, clock.now()), "environment:admission");
}

/// What stops every card of the repository is the reason while it lasts, also for a card that
/// was refused for its own reason before.
#[test]
fn a_repository_block_outranks_a_cards_old_note_until_its_checks_pass() {
    let Some(python) = pytest::python() else {
        return;
    };
    let mut f = Registered::new();
    let broken = one_file(&f.git, "test_broken.py", b"def test_broken(:\n");
    f.git
        .set_ref(MAIN, &f.git.commit_for_tree(&broken, None).unwrap())
        .unwrap();
    orch_store::write(&mut f.conn, |tx| {
        kv_set(
            tx,
            "repo:R1:full_test",
            &json!({"runner":"pytest","argv":["pytest","-q"]}),
            Fixed.now(),
        )?;
        // What an earlier refusal for want of memory leaves behind.
        kv_set(
            tx,
            &format!("card:{CARD}:dispatch_block"),
            &json!("admission"),
            Fixed.now(),
        )
    })
    .unwrap();
    let pool = Script::default();
    let mut judge = Judges::default();
    let clock = Manual(Cell::new(Fixed.now()));
    let mut measure = || {
        Some(Point::Mac(MacPoint {
            ts: clock.now(),
            pressure: "critical".into(),
            ..roomy_mac()
        }))
    };
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
    resident.step(&mut judge).unwrap();
    assert_eq!(
        reason(&f, CARD, clock.now()),
        "environment:baseline_unusable"
    );

    // The checks pass again, and memory is what refuses the card.
    f.conn
        .execute("DELETE FROM kv WHERE key='repo:R1:full_test'", [])
        .unwrap();
    clock.0.set(Fixed.now() + 30.);
    resident.step(&mut judge).unwrap();
    assert!(pool.starts.borrow().is_empty());
    assert_eq!(reason(&f, CARD, clock.now()), "environment:admission");
}

/// A full stop ends the baseline run, which then says nothing about main: no reason is left
/// behind, and nothing waits before the run is tried again.
#[test]
fn a_stop_during_the_baseline_leaves_no_block() {
    let Some(python) = pytest::python() else {
        return;
    };
    let mut f = Registered::new();
    let mark = f.paths.root.join("baseline-started");
    let test = format!(
        "import pathlib, time\n\ndef test_slow():\n    pathlib.Path({:?}).touch()\n    time.sleep(3)\n",
        mark.to_str().unwrap()
    );
    let tree = one_file(&f.git, "test_slow.py", test.as_bytes());
    f.git
        .set_ref(MAIN, &f.git.commit_for_tree(&tree, None).unwrap())
        .unwrap();
    orch_store::write(&mut f.conn, |tx| {
        kv_set(
            tx,
            "repo:R1:full_test",
            &json!({"runner":"pytest","argv":["pytest","-q","test_slow.py"]}),
            Fixed.now(),
        )
    })
    .unwrap();
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    let stop = f.paths.stop_request();
    let person = std::thread::spawn({
        let (mark, stop) = (mark.clone(), stop.clone());
        move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while !mark.exists() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the baseline never started"
                );
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            fs::write(stop, b"").unwrap();
        }
    });
    resident.step(&mut judge).unwrap();
    person.join().unwrap();
    assert!(pool.starts.borrow().is_empty());
    let noted = read::kv_get(&f.conn, "repo:R1:dispatch_block").unwrap();
    assert_eq!(noted.and_then(|v| v.as_str().map(str::to_owned)), None);

    // Lifted at the same instant: the baseline runs again and the card starts.
    fs::remove_file(stop).unwrap();
    resident.step(&mut judge).unwrap();
    assert_eq!(pool.starts.borrow().len(), 1);
}

/// The resident gives the merge queue one card at a time and never looks for rows of cards
/// that left it, so the hold closes the row itself.
#[test]
fn a_held_queued_card_leaves_no_merge_row_waiting() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    f.conn
        .execute_batch(&format!(
            "UPDATE cards SET state='cancelled' WHERE id='{CARD}';
             UPDATE cards SET state='queued' WHERE id='{SIBLING}';
             INSERT INTO merges (id,repo_id,card_id,status,enqueued_at,updated_at)
                 VALUES ('M00001','R1','{SIBLING}','queued',0,0);"
        ))
        .unwrap();
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident.step(&mut judge).unwrap();

    assert_eq!(row(&f, SIBLING).state, "held");
    let merge = work::get_merge(&f.conn, "M00001").unwrap().unwrap();
    assert_eq!(merge.status, "failed");
}

/// The end of a quota block writes nothing, so it is one of the times the reasons change.
#[test]
fn a_quota_reset_is_a_time_the_reasons_change() {
    let f = Registered::new();
    let until = Fixed.now() + 3600.;
    f.conn
        .execute(
            "INSERT INTO limit_state(limit_owner,window_name,exhausted_until,updated_at) \
             VALUES ('openai:subscription','',?,0)",
            [until],
        )
        .unwrap();
    let next = |now| orch_engine::manager::stall::next_retry(&f.conn, now).unwrap();
    assert_eq!(next(Fixed.now()), Some(until));
    assert_eq!(next(until), None);
}

/// §4.4: the cards a limit kept waiting do not all start when it resets, a restart in between
/// or not.
#[test]
fn cards_that_waited_for_a_limit_start_one_after_another() {
    start_one_after_another(|conn, reset| {
        conn.execute(
            "INSERT INTO limit_state(limit_owner,window_name,exhausted_until,updated_at) \
             VALUES ('openai:subscription','',?,0)",
            [reset],
        )
        .unwrap();
    });
}

/// §17.6: nor do the ones that the share kept of a window kept waiting.
#[test]
fn cards_that_waited_for_a_kept_share_start_one_after_another() {
    start_one_after_another(|conn, reset| {
        conn.execute(
            "INSERT INTO quota_observations(account,window_name,used_frac,resets_at,\
             observed_at,source) VALUES ('openai:subscription','seven_day',0.95,?,?,'passive')",
            [reset, Fixed.now()],
        )
        .unwrap();
    });
}

fn start_one_after_another(limit: impl Fn(&Connection, f64)) {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = competing_cards();
    let reset = Fixed.now() + 600.;
    limit(&f.conn, reset);
    let clock = Manual(Cell::new(Fixed.now()));
    let mut measure = || {
        Some(Point::Mac(MacPoint {
            ts: clock.now(),
            ..roomy_mac()
        }))
    };
    let pool = Script::default();
    let mut judge = Judges::default();
    {
        let mut resident =
            Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
        resident.step(&mut judge).unwrap();
        assert_eq!(reason(&f, CARD, clock.now()), "environment:no_route");
        clock.0.set(reset);
        resident.step(&mut judge).unwrap();
        assert!(pool.starts.borrow().is_empty());
    }
    let mut starts: Vec<(f64, String)> = [CARD, SIBLING, "C00003", "C00004", "C00005"]
        .into_iter()
        .map(|id| {
            let retry = work::get_card_retry(&f.conn, id).unwrap().unwrap();
            assert!(retry.avoid.is_empty());
            (retry.not_before, id.to_owned())
        })
        .collect();
    starts.sort_by(|a, b| a.0.total_cmp(&b.0));
    assert!(starts[0].0 >= reset && starts[4].0 <= reset + 120. + 4. * 60.);
    for pair in starts.windows(2) {
        assert!(pair[1].0 - pair[0].0 > 59.999, "{starts:?}");
    }
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
    clock.0.set(starts[0].0);
    resident.step(&mut judge).unwrap();
    let begun: Vec<_> = pool
        .starts
        .borrow()
        .iter()
        .map(|c| c.work().card.id.clone())
        .collect();
    assert_eq!(begun, [starts[0].1.as_str()]);
    // The next reset is a new one.
    let left: i64 = f
        .conn
        .query_row("SELECT COUNT(*) FROM limit_state", [], |r| r.get(0))
        .unwrap();
    assert_eq!(left, 0);
}

/// §17.6: a worker that its provider refused for now halves the workers of its account, and
/// one more may start after ten minutes. A run that failed for another reason, or the
/// person's setting, leaves them as they are.
#[test]
fn an_account_that_refused_a_worker_takes_fewer_for_a_while() {
    let Some(python) = pytest::python() else {
        return;
    };
    let refusal = Event::new(
        "codex",
        EventBody::Error(ErrorEvent {
            kind: ErrorKind::RateLimit,
            source: ErrorSource::Stream,
            http_status: Some(429),
            message: String::new(),
        }),
    );
    for (policy, told, failure, slower) in [
        ("", true, WorkerFailure::Transient, true),
        ("", false, WorkerFailure::AgyQuotaLeft, true),
        ("", false, WorkerFailure::Transient, false),
        ("", true, WorkerFailure::Timeout, false),
        (
            "[quota]\naimd_enabled = false\n",
            true,
            WorkerFailure::Transient,
            false,
        ),
    ] {
        let f = competing_cards();
        apply_policy(&f.conn, policy, 2);
        let clock = Manual(Cell::new(Fixed.now()));
        let mut measure = || {
            Some(Point::Mac(MacPoint {
                ts: clock.now(),
                ..roomy_mac()
            }))
        };
        let pool = Script::default();
        let mut judge = Judges::default();
        let mut resident =
            Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
        for _ in 0..3 {
            resident.step(&mut judge).unwrap();
            clock.0.set(clock.now() + MAX_WAIT_S);
        }
        assert_eq!(resident.active(), 3);
        if told {
            let id = pool.starts.borrow()[0].work().attempt_id.to_owned();
            let output = Output::now("", vec![refusal.clone()]);
            pool.heard.borrow_mut().push((id, output));
        }
        pool.finish(0, WorkResult::Infra(failure));
        let refused = clock.now();
        resident.step(&mut judge).unwrap();
        pool.finish(1, blocked());
        for wait in [0., 200., 400., 599.] {
            clock.0.set(refused + wait);
            resident.step(&mut judge).unwrap();
        }
        let case = format!("{policy} {told} {failure:?}");
        assert_eq!(resident.active() == 1, slower, "{case}");
        clock.0.set(refused + 600.);
        resident.step(&mut judge).unwrap();
        assert!(resident.active() > 1, "{case}");
    }
}

/// Two routes of two accounts for chores, the critic's first.
const TWO_ACCOUNTS: &str = r#"
    [roles.chore]
    offerings = [
      { harness="claude", route="claude_plan", model="critic" },
      { harness="codex", route="codex_chatgpt", model="writer", effort="high" },
      { harness="codex", route="codex_chatgpt", model="other", effort="high" },
    ]
"#;
const CRITIC: &str = "claude.claude_plan.critic.none";

/// A worker of an account whose plan is used up goes on with bought credits.
fn on_credits() -> Event {
    Event::new(
        "claude",
        EventBody::RateLimit(RateLimit {
            status: RateStatus::Allowed,
            window: Some("seven_day".into()),
            resets_at: Some(Fixed.now() + 9000.),
            utilization: Some(1.0),
            overage_enabled: Some(true),
            using_overage: None,
        }),
    )
}

/// §12: an account past its plan and on bought credits gets work only once no other account
/// can take it, and that work is marked as paid.
#[test]
fn bought_credits_are_spent_only_when_no_other_account_can_take_the_card() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::with_routes(TWO_ACCOUNTS);
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    let on = |i: usize| pool.starts.borrow()[i].work().offering.id.clone();
    resident.step(&mut judge).unwrap();
    assert_eq!(on(0), CRITIC);
    let attempt = pool.starts.borrow()[0].work().attempt_id.to_owned();
    for _ in 0..2 {
        pool.heard
            .borrow_mut()
            .push((attempt.clone(), Output::now("", vec![on_credits()])));
    }
    resident.step(&mut judge).unwrap();
    let paid = |kind: &str| -> Vec<Option<bool>> {
        let mut q = f
            .conn
            .prepare("SELECT json_extract(payload,'$.paid') FROM events WHERE kind=? ORDER BY n")
            .unwrap();
        q.query_map([kind], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    // Told once.
    assert_eq!(paid("offering_exhausted"), [Some(true)]);
    pool.finish(0, WorkResult::Infra(WorkerFailure::Transient));
    resident.step(&mut judge).unwrap();
    assert_eq!(paid("attempt_finished"), [Some(true)]);
    f.conn.execute("DELETE FROM card_retry", []).unwrap();
    // The plan of the other account is there, so nothing is bought.
    resident.step(&mut judge).unwrap();
    assert_eq!(on(1), WRITER);
    let cost = |result: WorkResult| {
        let usage = Usage {
            output: 7,
            usd_micros: Some(1_250_000),
            ..Usage::default()
        };
        let facts = Facts {
            usage: Some(usage),
            ..Facts::default()
        };
        WorkResult::Observed(Box::new(result), Box::new(facts))
    };
    pool.finish(1, cost(WorkResult::Infra(WorkerFailure::LimitReached)));
    resident.step(&mut judge).unwrap();
    resident.step(&mut judge).unwrap();
    assert_eq!(on(2), CRITIC);
    assert_eq!(paid("attempt_finished"), [Some(true), None]);
    // The person is told as long as it lasts, and no work waits for a limit.
    let news = told(&f.conn, Fixed.now());
    assert_eq!(news.len(), 1, "{news:?}");
    assert_eq!(news[0].item_id, "paid_credits:claude");
    assert_eq!(news[0].title.key, MessageKey::TodoPaidCreditsTitle);
    assert!(told(&f.conn, Fixed.now() + 9001.).is_empty());
    pool.finish(2, cost(WorkResult::Infra(WorkerFailure::Transient)));
    resident.step(&mut judge).unwrap();
    assert_eq!(paid("attempt_finished"), [Some(true), None, Some(true)]);
    // Only what credits paid for has a price, in the ledger and on the attempt.
    let rows = |sql: &str| -> Vec<(Option<bool>, Option<f64>)> {
        let mut q = f.conn.prepare(sql).unwrap();
        q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    assert_eq!(
        rows("SELECT paid, usd_est FROM ledger WHERE tokens_out = 7 ORDER BY id"),
        [(Some(false), None), (Some(true), Some(1.25))]
    );
    assert_eq!(
        rows("SELECT NULL, usd_est FROM attempts WHERE tokens_out = 7 ORDER BY started_at, id"),
        [(None, None), (None, Some(1.25))]
    );
}

/// §12: a judge that goes on with bought credits is told of and paid for as a worker is, though
/// no worker has reached the limit.
#[test]
fn a_judge_on_bought_credits_is_marked_as_paid() {
    struct Buys;
    impl orch_engine::manager::ports::LiveJudge for Buys {
        fn try_judge(&mut self, _: Review<'_>, _: &str) -> Result<Verdict, WorkerFailure> {
            Ok(pass())
        }

        fn spend(&self) -> Option<Usage> {
            #[allow(clippy::cast_possible_truncation)]
            let reset = Fixed.now() as i64 + 9000;
            Some(Usage {
                output: 7,
                usd_micros: Some(1_250_000),
                past_limit: Some(Box::new(WorkerFailure::LimitUntil(reset))),
                ..Usage::default()
            })
        }
    }
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let pool = Script::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident.step(&mut Buys).unwrap();
    pool.finish(0, pool.run(0, &f, Action::Write));
    resident.step(&mut Buys).unwrap();
    assert_eq!(row(&f, CARD).state, "merged");
    let paid: (bool, f64) = f
        .conn
        .query_row(
            "SELECT paid, usd_est FROM ledger WHERE role_tag = 'verify'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(paid, (true, 1.25));
    let news = told(&f.conn, Fixed.now());
    assert!(news.iter().any(|i| i.item_id == "paid_credits:claude"));
}

/// The rows a screen shows only to tell something, at `now`.
fn told(conn: &Connection, now: f64) -> Vec<orch_contract::TodoItem> {
    use orch_engine::uxview::{EngineFacts, TodoVersions, explained};
    let facts = EngineFacts::new("run-1", now);
    let snap = explained(conn, &facts, now, &mut TodoVersions::new()).unwrap();
    snap.todo.fyi
}

/// §27.4 `limits_exhausted`: one row while work waits and no account has any limit left, with the
/// time the first one has again.
#[test]
fn work_that_waits_for_the_limit_of_every_account_is_told_once() {
    let mut f = Registered::with_routes(TWO_ACCOUNTS);
    let now = Fixed.now();
    f.conn
        .execute("UPDATE cards SET state = 'ready', updated_at = 5.0", [])
        .unwrap();
    let owner = |id: &str| -> String {
        let sql = "SELECT limit_owner FROM offerings WHERE id = ?1";
        f.conn.query_row(sql, [id], |r| r.get(0)).unwrap()
    };
    let owners = [owner(CRITIC), owner("codex.codex_chatgpt.writer.high")];
    let mut spent = |owner: &str, until: f64| {
        orch_store::write(&mut f.conn, |tx| {
            orch_store::routes::exhaust(tx, owner, "", until, now)
        })
        .unwrap();
    };
    spent(&owners[0], now + 7200.);
    let db = f.paths.db();
    let conn = orch_store::open(&db).unwrap();
    assert!(told(&conn, now).is_empty());
    spent(&owners[1], now + 60.);
    let news = told(&conn, now);
    assert_eq!(news.len(), 1, "{news:?}");
    assert_eq!(news[0].item_id, "limits_exhausted:all");
    assert_eq!((news[0].created_at, news[0].actions.len()), (5.0, 0));
    assert_eq!(news[0].title.key, MessageKey::TodoLimitsExhaustedTitle);
    let Scalar::Str(at) = &news[0].title.args["resets_local"] else {
        panic!("no time: {:?}", news[0].title);
    };
    assert!(at.contains(':'), "{at}");
    // One account is back.
    assert!(told(&conn, now + 61.).is_empty());
    // Nothing waits.
    conn.execute("UPDATE cards SET state = 'cancelled'", [])
        .unwrap();
    assert!(told(&conn, now).is_empty());
}

/// §27.4: a CLI that names no reset leaves the time unknown, although its account is tried again
/// after an hour.
#[test]
fn a_reset_that_no_cli_named_is_not_told_as_known() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::with_routes(TWO_ACCOUNTS);
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    for i in 0..2 {
        resident.step(&mut judge).unwrap();
        pool.finish(i, WorkResult::Infra(WorkerFailure::LimitReached));
        resident.step(&mut judge).unwrap();
    }
    assert_eq!(pool.starts.borrow().len(), 2);
    let title = || {
        let news = told(&f.conn, Fixed.now());
        let row = news.iter().find(|i| i.item_id == "limits_exhausted:all");
        row.expect("a row").title.key
    };
    assert_eq!(title(), MessageKey::TodoLimitsExhaustedUnknownTitle);
    // The usage of an account says later when its window ends.
    let mut conn = orch_store::open(f.paths.db()).unwrap();
    orch_store::write(&mut conn, |tx| {
        let owners = "SELECT limit_owner FROM limit_state";
        let owners: Vec<String> = tx
            .prepare(owners)?
            .query_map([], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        for owner in owners {
            orch_store::routes::exhaust(tx, &owner, "", Fixed.now() + 7200., Fixed.now())?;
        }
        Ok(())
    })
    .unwrap();
    assert_eq!(title(), MessageKey::TodoLimitsExhaustedTitle);
}

/// §12: the run that uses up what the account had still spent bought credits.
#[test]
fn a_run_on_bought_credits_that_ends_at_the_limit_is_marked_as_paid() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::with_routes(TWO_ACCOUNTS);
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident.step(&mut judge).unwrap();
    let attempt = pool.starts.borrow()[0].work().attempt_id.to_owned();
    pool.heard
        .borrow_mut()
        .push((attempt, Output::now("", vec![on_credits()])));
    resident.step(&mut judge).unwrap();
    pool.finish(0, WorkResult::Infra(WorkerFailure::LimitReached));
    resident.step(&mut judge).unwrap();
    let paid: Option<bool> = f
        .conn
        .query_row(
            "SELECT json_extract(payload,'$.paid') FROM events WHERE kind='attempt_finished'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(paid, Some(true));
}

/// §17.6: new work goes to the account the person wants spent first, passes by one that has
/// reached the share they keep, and waits when every account has, until a window starts anew.
#[test]
fn new_work_follows_the_save_order_and_leaves_the_kept_share_alone() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::with_routes(TWO_ACCOUNTS);
    let quota = "[quota]\nhuman_reserve_pct = 20\nsave_order = ['openai', 'anthropic']\n";
    apply_files_with_routes(&f.conn, TWO_ACCOUNTS, quota, 2, true);
    let mut conn = orch_store::open(f.paths.db()).unwrap();
    let mut seen = |account: &str, window: &str, used: f64| {
        let seen = orch_contract::LimitObservation {
            account: format!("{account}:subscription"),
            window: window.into(),
            used_frac: used,
            resets_at: Some(Fixed.now() + 600.),
            observed_at: Fixed.now(),
            source: orch_contract::QuotaSource::Passive,
        };
        orch_engine::quota::record_observation(&mut conn, &seen).unwrap();
    };
    let clock = Manual(Cell::new(Fixed.now()));
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = || {
        Some(Point::Mac(MacPoint {
            ts: clock.now(),
            ..roomy_mac()
        }))
    };
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
    let mut started = |i: usize| {
        resident.step(&mut judge).unwrap();
        let on = pool
            .starts
            .borrow()
            .get(i)
            .map(|c| c.work().offering.id.clone());
        if on.is_some() {
            pool.finish(i, WorkResult::Infra(WorkerFailure::Transient));
            resident.step(&mut judge).unwrap();
            f.conn.execute("DELETE FROM card_retry", []).unwrap();
        }
        on
    };
    // Another model's own window says nothing of this one.
    seen("openai", "seven_day_elsewhere", 0.95);
    seen("openai", "seven_day", 0.79);
    assert_eq!(started(0).as_deref(), Some(WRITER));
    seen("openai", "five_hour", 0.8);
    assert_eq!(started(1).as_deref(), Some(CRITIC));
    seen("anthropic", "seven_day", 0.85);
    assert_eq!(started(2), None);
    // The share a person chose for this goal alone goes before the setting (§25.2 `l`), and what
    // orch filled in by itself does not.
    let design = |origin: &str| {
        f.conn
            .execute_batch(&format!(
                "DELETE FROM blueprints;
                 INSERT INTO blueprints (goal_id, version, hash, form, approval_mode, summary_json,
                    contracts_json, field_origins_json, quality_json, origin, confirmed_at, created_at)
                 SELECT goal_id, 1, 'h', 'cli', 'review_important', '{{}}',
                    '{{\"work\":{{\"limits\":{{\"human_reserve_pct\":10}}}}}}',
                    '{{\"contracts.work.limits.preset\":\"{origin}\"}}', '{{}}', 'model', 1, 1
                 FROM cards WHERE id = '{CARD}'"
            ))
            .unwrap();
    };
    design("ai_auto");
    assert_eq!(reason(&f, CARD, clock.now()), "environment:no_route");
    design("human");
    assert_ne!(reason(&f, CARD, clock.now()), "environment:no_route");
    f.conn.execute("DELETE FROM blueprints", []).unwrap();
    assert_eq!(reason(&f, CARD, clock.now()), "environment:no_route");
    let next = orch_engine::manager::stall::next_retry(&f.conn, clock.now()).unwrap();
    assert_eq!(next, Some(Fixed.now() + 600.));
    // The card gets a start of its own after the reset (§4.4).
    clock.0.set(Fixed.now() + 600.);
    assert_eq!(started(2), None);
    clock.0.set(Fixed.now() + 600. + 120.);
    assert_eq!(started(2).as_deref(), Some(WRITER));
}

/// §6.3: a login that is gone switches off its own routes, and they come on again with it.
#[test]
fn a_lost_login_moves_the_work_to_another_account_until_it_is_back() {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::with_routes(TWO_ACCOUNTS);
    let mut conn = orch_store::open(f.paths.db()).unwrap();
    let harness = |id: &str| -> String {
        f.conn
            .query_row("SELECT harness FROM offerings WHERE id = ?1", [id], |r| {
                r.get(0)
            })
            .unwrap()
    };
    let lost = Arc::new(Mutex::new(Some(harness(CRITIC))));
    assert_ne!(harness(CRITIC), harness(WRITER));
    let clock = Manual(Cell::new(Fixed.now()));
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = || {
        Some(Point::Mac(MacPoint {
            ts: clock.now(),
            ..roomy_mac()
        }))
    };
    let answer = Arc::clone(&lost);
    let mut resident = Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock)
        .unwrap()
        .with_login_check(Arc::new(move |harness| {
            if answer.lock().unwrap().as_deref() == Some(harness) {
                orch_contract::LoginState::Missing
            } else {
                orch_contract::LoginState::Ok
            }
        }));
    let off = |id: &str| -> bool {
        f.conn
            .query_row("SELECT disabled FROM offerings WHERE id = ?1", [id], |r| {
                r.get(0)
            })
            .unwrap()
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    // Paused, so that no card starts before the first answer.
    let mut paused = |on: bool| {
        orch_store::write(&mut conn, |tx| {
            orch_store::write::kv_set(tx, PAUSE_KV_KEY, &serde_json::json!(on), clock.now())
        })
        .unwrap();
    };
    paused(true);
    while !off(CRITIC) {
        assert!(Instant::now() < deadline);
        resident.step(&mut judge).unwrap();
    }
    assert!(!off(WRITER));
    paused(false);
    while pool.starts.borrow().is_empty() {
        assert!(Instant::now() < deadline);
        resident.step(&mut judge).unwrap();
    }
    assert_eq!(pool.starts.borrow()[0].work().offering.id, WRITER);
    *lost.lock().unwrap() = None;
    clock.0.set(clock.now() + 900.);
    while off(CRITIC) {
        assert!(Instant::now() < deadline);
        resident.step(&mut judge).unwrap();
    }
}

/// §6.3: a verifier that finds no login has the login checked, as a worker's route does.
#[test]
fn a_judge_without_a_login_has_it_checked_soon() {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    struct NoLogin;
    impl orch_engine::manager::ports::LiveJudge for NoLogin {
        fn try_judge(&mut self, _: Review<'_>, _: &str) -> Result<Verdict, WorkerFailure> {
            Err(WorkerFailure::LoginRequired)
        }
    }
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let clock = Manual(Cell::new(Fixed.now()));
    let pool = Script::default();
    let mut measure = || {
        Some(Point::Mac(MacPoint {
            ts: clock.now(),
            ..roomy_mac()
        }))
    };
    let asked: Arc<Mutex<Vec<String>>> = Arc::default();
    let heard = Arc::clone(&asked);
    let mut resident = Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock)
        .unwrap()
        .with_login_check(Arc::new(move |harness| {
            let mut asked = heard.lock().unwrap();
            let first = !asked.iter().any(|h| h == harness);
            asked.push(harness.to_owned());
            if first || harness != "claude" {
                orch_contract::LoginState::Ok
            } else {
                orch_contract::LoginState::Missing
            }
        }));
    let deadline = Instant::now() + Duration::from_secs(20);
    // One check at a time: with the second CLI asked, the answer about the judge's is in.
    while asked.lock().unwrap().len() < 2 {
        assert!(Instant::now() < deadline);
        resident.step(&mut NoLogin).unwrap();
    }
    assert_eq!(asked.lock().unwrap()[0], "claude");
    pool.finish(0, pool.run(0, &f, Action::Write));
    resident.step(&mut NoLogin).unwrap();
    assert_eq!(row(&f, CARD).state, "judging");
    clock.0.set(clock.now() + 900.);
    while disabled_reason(&f.conn, CRITIC).is_none() {
        assert!(Instant::now() < deadline, "{:?}", asked.lock().unwrap());
        resident.step(&mut NoLogin).unwrap();
    }
    assert_eq!(disabled_reason(&f.conn, WRITER), None);
}

/// §5: what a run finds of a route that a person switched off meanwhile does not become the
/// reason it is off, which the next login check or CLI version would lift.
#[test]
fn a_route_switched_off_during_its_run_stays_off_for_the_persons_reason() {
    let Some(python) = pytest::python() else {
        return;
    };
    for failure in [
        WorkerFailure::LoginRequired,
        WorkerFailure::ModelUnavailable,
    ] {
        let f = Registered::with_routes(TWO_ACCOUNTS);
        let mut conn = orch_store::open(f.paths.db()).unwrap();
        let pool = Script::default();
        let mut judge = Judges::default();
        let mut measure = available;
        let mut resident =
            Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
        resident.step(&mut judge).unwrap();
        assert_eq!(pool.starts.borrow()[0].work().offering.id, CRITIC);
        assert!(
            orch_engine::hold_actions::disable_offering(&mut conn, CRITIC, Fixed.now()).unwrap()
        );
        pool.finish(0, WorkResult::Infra(failure));
        resident.step(&mut judge).unwrap();
        assert_eq!(
            disabled_reason(&f.conn, CRITIC).as_deref(),
            Some("turned off by a person")
        );
    }
}

/// §8.4: a build route whose only judge of another model is off asks for that judge.
#[test]
fn a_judge_that_is_switched_off_is_asked_for_once() {
    use orch_contract::{ActionKind, TodoKind};
    use orch_engine::uxview::{EngineFacts, TodoVersions, snapshot};

    let f = Registered::new();
    let asked = || {
        let facts = EngineFacts::new("run-1", Fixed.now());
        let snap = snapshot(&f.conn, &facts, Fixed.now(), &mut TodoVersions::new()).unwrap();
        let rows = snap.todo.decide_now.into_iter();
        let mut rows = rows.filter(|i| i.kind == TodoKind::NoCrossVerifier);
        let row = rows.next();
        assert!(rows.next().is_none());
        row
    };
    let off = |id: &str, reason: Option<&str>| {
        f.conn
            .execute(
                "UPDATE offerings SET disabled = ?2 IS NOT NULL, disabled_reason = ?2 WHERE id = ?1",
                (id, reason),
            )
            .unwrap();
    };
    assert!(asked().is_none());
    off(CRITIC, Some("turned off by a person"));
    let row = asked().unwrap();
    assert_eq!(row.item_id, "no_cross_verifier:all");
    assert_eq!(row.actions[0].action, Some(ActionKind::OfferingEnable));
    assert_eq!(row.actions[0].params[0].choices[0].value, CRITIC);
    // Without its worker the build has another trouble, and a login has its own row.
    off(WRITER, Some("turned off by a person"));
    assert!(asked().is_none());
    off(WRITER, None);
    off(CRITIC, Some(orch_engine::manager::logins::LOGIN_MISSING));
    assert!(asked().is_none());
    off(CRITIC, None);
    f.conn
        .execute(
            "INSERT INTO stops(scope, target, created_at) VALUES ('vendor', 'anthropic', 5.0)",
            [],
        )
        .unwrap();
    let row = asked().unwrap();
    assert!(row.actions.is_empty());
    assert_eq!(row.created_at, 5.0);
}

/// Apply the first policy again at `at`, with `[hosts.mac] enabled = on`.
fn switch_mac(f: &Registered, on: bool, at: i64) {
    let files: String = f
        .conn
        .query_row(
            "SELECT files FROM policy_snapshots ORDER BY applied_at LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let mut files: std::collections::BTreeMap<String, String> =
        serde_json::from_str(&files).unwrap();
    let hosts = files.get_mut("hosts.toml").unwrap();
    *hosts = hosts.replacen("enabled = true", &format!("enabled = {on}"), 1);
    keep_snapshot(&f.conn, &files, at);
}

/// `[hosts.mac] enabled = false` starts no worker: the cards wait and say why, a worker that runs
/// ends as ever, and work goes on once the Mac is on again.
#[test]
fn a_mac_switched_off_in_the_hosts_file_only_starts_nothing() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = competing_cards();
    let clock = Manual(Cell::new(Fixed.now()));
    let mut measure = || {
        Some(Point::Mac(MacPoint {
            ts: clock.now(),
            ..roomy_mac()
        }))
    };
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
    resident.step(&mut judge).unwrap();
    assert_eq!(resident.active(), 1);
    switch_mac(&f, false, 2);
    for wait in [0., MAX_WAIT_S, 2. * MAX_WAIT_S] {
        clock.0.set(Fixed.now() + wait);
        resident.step(&mut judge).unwrap();
    }
    pool.finish(0, blocked());
    resident.step(&mut judge).unwrap();
    assert_eq!(resident.active(), 0);
    clock.0.set(clock.now() + MAX_WAIT_S);
    resident.step(&mut judge).unwrap();
    assert_eq!(pool.starts.borrow().len(), 1);
    assert_eq!(reason(&f, SIBLING, clock.now()), "person:mac_off");
    let told: i64 = f
        .conn
        .query_row(
            "SELECT COUNT(*) FROM events WHERE kind = 'admission_blocked' \
             AND payload LIKE '%Mac workers are disabled%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(told, 1);
    switch_mac(&f, true, 3);
    clock.0.set(clock.now() + MAX_WAIT_S);
    resident.step(&mut judge).unwrap();
    assert_eq!(resident.active(), 1);
}

/// Switched off, the Mac still checks, judges and merges what its workers did, also beside one
/// that runs on.
#[test]
fn a_mac_switched_off_still_reviews_what_its_workers_did() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = competing_cards();
    let clock = Manual(Cell::new(Fixed.now()));
    let mut measure = || {
        Some(Point::Mac(MacPoint {
            ts: clock.now(),
            ..roomy_mac()
        }))
    };
    let pool = Script::default();
    let mut judge = Judges::default();
    judge.results.push_back(pass());
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
    for _ in 0..2 {
        resident.step(&mut judge).unwrap();
        clock.0.set(clock.now() + MAX_WAIT_S);
    }
    assert_eq!(resident.active(), 2);
    switch_mac(&f, false, 2);
    resident.step(&mut judge).unwrap();
    pool.finish(0, pool.run(0, &f, Action::Write));
    for _ in 0..4 {
        resident.step(&mut judge).unwrap();
        clock.0.set(clock.now() + MAX_WAIT_S);
    }
    assert_eq!(row(&f, CARD).state, "merged");
    assert_eq!(resident.active(), 1);
    assert_eq!(pool.starts.borrow().len(), 2);
}

/// A queue stopped because git cannot update main is why every queued card waits.
#[test]
fn a_queued_card_says_that_the_merge_queue_is_stopped() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let clock = Manual(Cell::new(Fixed.now()));
    let pool = Script::default();
    let mut judge = Judges::default();
    judge.results.push_back(pass());
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
    resident.step(&mut judge).unwrap();
    pool.finish(0, pool.run(0, &f, Action::Write));
    let lock = f.git.path.join("refs/heads/main.lock");
    fs::write(&lock, b"").unwrap();
    resident.step(&mut judge).unwrap();
    assert_eq!(row(&f, CARD).state, "queued");
    resident.step(&mut judge).unwrap();
    assert_eq!(
        reason(&f, CARD, clock.now()),
        "environment:merge_queue_stopped"
    );

    fs::remove_file(lock).unwrap();
    clock.0.set(Fixed.now() + 60.);
    resident.step(&mut judge).unwrap();
    assert_eq!(row(&f, CARD).state, "merged");
    resident.step(&mut judge).unwrap();
    let noted = read::kv_get(&f.conn, "repo:R1:merge_block").unwrap();
    assert_eq!(noted.and_then(|v| v.as_str().map(str::to_owned)), None);
}

/// One card's cause is not another's: what kept a card from a seat stays its reason after the
/// next card has started.
#[test]
fn a_card_keeps_its_own_dispatch_reason_when_another_starts() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = competing_cards();
    let pool = Script::default();
    pool.busy_card.replace(Some("C00003".into()));
    let mut judge = Judges::default();
    let clock = Manual(Cell::new(Fixed.now()));
    let mut measure = || {
        Some(Point::Mac(MacPoint {
            ts: clock.now(),
            ..roomy_mac()
        }))
    };
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &clock).unwrap();
    // A second worker starts once the first has had time to settle. The check reads right
    // after that step: a later step would refuse the card and record its cause again.
    for n in 0..2 {
        clock.0.set(Fixed.now() + f64::from(n) * MAX_WAIT_S);
        resident.step(&mut judge).unwrap();
    }
    let started: Vec<_> = pool
        .starts
        .borrow()
        .iter()
        .map(|c| c.work().card.id.clone())
        .collect();
    assert_eq!(started, [CARD, "C00004"]);
    assert_eq!(
        reason(&f, "C00003", clock.now()),
        "environment:worker_unavailable"
    );
}

fn write_control(
    f: &mut Registered,
    change: impl FnOnce(
        &orch_store::Transaction<'_>,
    ) -> Result<bool, orch_engine::control::ControlError>,
) {
    let tx = f.conn.transaction().unwrap();
    change(&tx).unwrap();
    tx.commit().unwrap();
}

/// A pause the engine set when the screen's lease ran out is not the person's own.
#[test]
fn a_pause_from_a_lost_screen_is_not_the_persons() {
    let mut f = Registered::new();
    write_control(&mut f, |tx| {
        orch_engine::control::pause_for_lease_loss(tx, Fixed.now())
    });
    assert_eq!(reason(&f, CARD, Fixed.now()), "environment:lease_lost");
    write_control(&mut f, |tx| orch_engine::control::pause(tx, Fixed.now()));
    assert_eq!(reason(&f, CARD, Fixed.now()), "person:paused");
}

/// `goal_set_models` of G1 with these companies and pins.
fn goal_models(id: &str, vendors: &str, pins: &str) -> String {
    let params = format!(
        r#""goal_id":"G1","override":{{"preset":"balanced","enabled_vendors":{vendors},"allow_api":false,"allow_free_tier":false,"role_pins":{pins},"auto_adjusted":[],"downgraded_same_vendor":false}}"#
    );
    act_params(id, "goal_set_models", "null", &params)
}

fn card_model(id: &str, route: &str) -> String {
    let params = format!(r#""card_id":"{CARD}","offering_id":"{route}""#);
    act_params(id, "card_set_model", "null", &params)
}

/// §25.2 `w`, §25.4 `Space`: what a person picks on the screen is where the next worker starts,
/// after a restart too. A pick of the card goes before one of the goal, and that before a pin of
/// the settings.
#[test]
fn the_next_worker_starts_with_the_model_the_person_picked() {
    let Some(python) = pytest::python() else {
        return;
    };
    let both = r#"["openai","anthropic"]"#;
    let pin = |route: &str| format!(r#"{{"chore":"{route}"}}"#);
    let cases = [
        (vec![card_model("r-1", SECOND)], "", SECOND),
        (vec![goal_models("r-1", both, &pin(SECOND))], WRITER, SECOND),
        (
            vec![
                goal_models("r-1", both, &pin(SECOND)),
                card_model("r-2", WRITER),
            ],
            SECOND,
            WRITER,
        ),
    ];
    for (picks, settings, want) in cases {
        let f = Registered::new();
        if !settings.is_empty() {
            let pins = format!("[parser.pins]\nchore = '{settings}'\n");
            super::apply_policy(&f.conn, &pins, 2);
        }
        let pool = Script::default();
        let mut judge = Judges::default();
        let mut measure = available;
        let mut resident =
            Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
        resident.serve_humans(operate()).unwrap();
        for line in picks {
            let done = answer_while_waiting(&mut resident, &f.paths.human_socket(), line);
            assert_eq!(done["result"]["status"], "done", "{done}");
        }
        drop(resident);
        let mut resident =
            Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
        resident.step(&mut judge).unwrap();
        assert_eq!(pool.starts.borrow()[0].work().offering.id, want);
        resident.request_stop();
        pool.finish(0, blocked());
        resident.step(&mut judge).unwrap();
    }
}

/// A picked model that cannot work now keeps its card, and the card's line says why.
#[test]
fn a_card_waits_for_the_model_picked_for_it_and_its_line_says_why() {
    let Some(python) = pytest::python() else {
        return;
    };
    let off = |reason: &str| {
        format!(
            "UPDATE offerings SET disabled = 1, disabled_reason = '{reason}' WHERE id = '{SECOND}'"
        )
    };
    let used_up = "INSERT INTO limit_state (limit_owner, window_name, exhausted_until, updated_at) \
                   VALUES ('openai:subscription', '', 9e12, 1.0)";
    let gone = format!("UPDATE cards SET pinned_offering = 'gone' WHERE id = '{CARD}'");
    let refused = format!(
        "INSERT INTO card_retry (card_id, blocked_vendors, avoid, not_before, judge_excluded, \
         updated_at) VALUES ('{CARD}', '[\"openai\"]', '[]', 0, '{{}}', 1.0)"
    );
    for (happens, why) in [
        (off("by hand"), "route.skip.turned_off"),
        (off("worker login required"), "route.skip.login_needed"),
        (used_up.to_owned(), "route.skip.limit_exhausted"),
        (gone, "route.off.model_gone"),
        // Refused by that company before the pick could be judged by it.
        (refused, "route.off.content_refused"),
    ] {
        let f = Registered::new();
        let pool = Script::default();
        let mut judge = Judges::default();
        let mut measure = available;
        let mut resident =
            Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
        resident.serve_humans(operate()).unwrap();
        let socket = f.paths.human_socket();
        let done = answer_while_waiting(&mut resident, &socket, card_model("r-1", SECOND));
        assert_eq!(done["result"]["status"], "done", "{done}");
        f.conn.execute_batch(&happens).unwrap();
        resident.step(&mut judge).unwrap();
        assert!(pool.starts.borrow().is_empty(), "{why}");
        let line = answer_while_waiting(&mut resident, &socket, SNAPSHOT.to_owned());
        let cards = line["result"]["cards"].as_array().unwrap();
        let card = cards.iter().find(|c| c["card_id"] == CARD).unwrap();
        assert_eq!(card["activity"]["stage"]["key"], why, "{card}");
        assert_eq!(card["stall"]["reason"], "no_route");
        let route = if why.ends_with("model_gone") {
            "gone"
        } else {
            SECOND
        };
        assert_eq!(card["route"], route);
    }
}

/// The same for the models of a goal: its judge, and a worker held back for the person's share.
#[test]
fn a_card_whose_goal_picked_a_model_out_of_limits_says_so() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident.serve_humans(operate()).unwrap();
    let socket = f.paths.human_socket();
    let critic = "claude.claude_plan.critic.none";
    let pins = format!(r#"{{"chore":"{WRITER}","verify":"{critic}"}}"#);
    let line = goal_models("r-1", r#"["openai","anthropic"]"#, &pins);
    let done = answer_while_waiting(&mut resident, &socket, line);
    assert_eq!(done["result"]["status"], "done", "{done}");
    resident.step(&mut judge).unwrap();
    f.conn
        .execute_batch(
            "INSERT INTO limit_state (limit_owner, window_name, exhausted_until, updated_at)
             VALUES ('anthropic:subscription', '', 9e12, 1.0);
             INSERT INTO quota_observations
                 (account, window_name, used_frac, resets_at, observed_at, source)
             VALUES ('openai:subscription', 'seven_day', 0.95, 9e12, 1.0, 'passive')",
        )
        .unwrap();
    pool.finish(0, pool.run(0, &f, Action::Write));
    resident.step(&mut judge).unwrap();
    assert_eq!(row(&f, CARD).state, "judging");
    let mut line_of = |id: &str| {
        resident.step(&mut judge).unwrap();
        let line = answer_while_waiting(&mut resident, &socket, SNAPSHOT.to_owned());
        let mut cards = line["result"]["cards"].as_array().unwrap().iter();
        let card = cards.find(|c| c["card_id"] == id).unwrap();
        assert_eq!(card["stall"]["reason"], "no_route", "{card}");
        card["activity"]["stage"]["key"].clone()
    };
    assert_eq!(line_of(CARD), "route.skip.limit_exhausted");
    // The next card, once this one is out of its way.
    f.conn
        .execute("UPDATE cards SET state = 'merged' WHERE id = ?1", [CARD])
        .unwrap();
    assert_eq!(line_of(SIBLING), "route.skip.own_share_reserved");
}

/// A choice answered while the environment is probed: the worker does not start with the routes
/// read before it.
#[test]
fn a_model_picked_while_the_dispatch_probes_the_environment_is_the_one_that_starts() {
    let Some(python) = pytest::python() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let (wrapper, slow, started) = slow_python(dir.path(), &python);
    let f = Registered::new();
    let pool = Script::default();
    let mut judge = Judges::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &wrapper, &pool, &mut measure, &Fixed).unwrap();
    resident.serve_humans(operate()).unwrap();
    fs::write(&slow, "").unwrap();
    let pins = format!(r#"{{"chore":"{SECOND}"}}"#);
    let line = goal_models("r-1", r#"["openai","anthropic"]"#, &pins);
    let person = ask_when_started(f.paths.human_socket(), started, slow, line);
    resident.step(&mut judge).unwrap();
    let ended = person.join();
    assert_released(dir.path());
    let (done, _) = ended.unwrap();
    assert_eq!(done["result"]["status"], "done", "{done}");
    assert!(pool.starts.borrow().is_empty());
    resident.step(&mut judge).unwrap();
    assert_eq!(pool.starts.borrow()[0].work().offering.id, SECOND);
    resident.request_stop();
    pool.finish(0, blocked());
    resident.step(&mut judge).unwrap();
}

/// The same for the judge, while the checks of the card run.
#[test]
fn a_judge_picked_while_a_check_runs_is_the_one_that_judges() {
    use std::time::{Duration, Instant};

    let Some(python) = pytest::python() else {
        return;
    };
    let mut spec = chore(CARD);
    spec.done_criteria.push(DoneCriterion {
        runner: "pytest".into(),
        argv: vec!["pytest".into(), "test_slow.py".into()],
        expect: Expect {
            tests_min: 1,
            failed: 0,
            skipped: 0,
        },
    });
    let routes = r#"
        [roles.chore]
        offerings = [{ harness="codex", route="codex_chatgpt", model="writer", effort="high" }]
        [roles.verify]
        offerings = [
          { harness="claude", route="claude_plan", model="critic" },
          { harness="codex", route="codex_chatgpt", model="other", effort="high" },
        ]
    "#;
    let f = Registered::with_cards_and_policy(spec, chore(SIBLING), |conn| {
        policy_with_routes(conn, routes);
    });
    let held = tempfile::tempdir().unwrap();
    let hold = held.path().join("hold");
    let tree = one_file(&f.git, "test_slow.py", &held_test(&hold, ""));
    let initial = f.git.commit_for_tree(&tree, None).unwrap();
    f.git.set_ref(MAIN, &initial).unwrap();
    let pool = Script::default();
    let mut judge = Judges::default();
    judge.results.push_back(pass());
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident.serve_humans(operate()).unwrap();
    resident.step(&mut judge).unwrap();
    pool.finish(0, pool.run(0, &f, Action::Write));
    fs::write(&hold, "").unwrap();
    let (socket, db) = (f.paths.human_socket(), f.paths.db());
    let person = std::thread::spawn(move || {
        let conn = orch_store::open(&db).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while read::get_card(&conn, CARD).unwrap().unwrap().state != "checking" {
            assert!(Instant::now() < deadline, "the check never started");
            std::thread::sleep(Duration::from_millis(10));
        }
        let pins = format!(r#"{{"verify":"{SECOND}"}}"#);
        let line = goal_models("r-1", r#"["openai","anthropic"]"#, &pins);
        let answer = ask(&socket, &line);
        fs::remove_file(&hold).unwrap();
        answer
    });
    resident.step(&mut judge).unwrap();
    let ended = person.join();
    assert_released(held.path());
    let done = ended.unwrap();
    assert_eq!(done["result"]["status"], "done", "{done}");
    assert_eq!(judge.results.len(), 1, "nobody judged yet");
    for _ in 0..3 {
        resident.step(&mut judge).unwrap();
    }
    assert_eq!(row(&f, CARD).state, "merged");
    let by: String = f
        .conn
        .query_row("SELECT verifier_offering FROM verdicts", [], |r| r.get(0))
        .unwrap();
    assert_eq!(by, SECOND);
}

/// What the page of a choice asks before it sends one.
#[test]
fn the_routes_of_a_choice_are_shown_before_it_is_made() {
    let Some(python) = pytest::python() else {
        return;
    };
    let f = Registered::new();
    let pool = Script::default();
    let mut measure = available;
    let mut resident =
        Resident::open(&f.paths, "R1", &python, &pool, &mut measure, &Fixed).unwrap();
    resident.serve_humans(operate()).unwrap();
    let socket = f.paths.human_socket();
    let mut ask = |args: String| {
        let line = format!(
            r#"{{"v":1,"id":"q-1","op":"ux_query","args":{{"name":"orchestration",{args}}}}}"#
        );
        answer_while_waiting(&mut resident, &socket, line)
    };
    let card = ask(format!(r#""card_id":"{CARD}""#));
    let roles = card["result"]["roles"].as_array().unwrap();
    assert_eq!(roles.len(), 1, "{card}");
    assert_eq!(roles[0]["active"], json!([WRITER, SECOND]));
    let models = r#"{"preset":"balanced","enabled_vendors":["openai"],"allow_api":false,"allow_free_tier":false,"role_pins":{},"auto_adjusted":[],"downgraded_same_vendor":false}"#;
    let goal = ask(format!(r#""goal_id":"G1","override":{models}"#));
    let roles = goal["result"]["roles"].as_array().unwrap();
    let judges = roles.iter().find(|r| r["role"] == "verify").unwrap();
    assert_eq!(judges["active"], json!([]), "{goal}");
    assert_eq!(
        judges["skipped"][0]["reason"]["key"],
        "route.skip.turned_off"
    );
    // Nothing was taken.
    let stored = orch_store::v4::goal_models(&f.conn, "G1").unwrap();
    assert!(stored.is_none());
    let bad = ask(r#""goal_id":"nobody""#.to_owned());
    assert_eq!(bad["error"]["code"], "bad_request", "{bad}");
}
