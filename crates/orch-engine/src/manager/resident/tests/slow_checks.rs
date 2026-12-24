//! A person's action whose checks are slow is accepted at once, and the manager goes on.

use std::sync::atomic::{AtomicBool, Ordering};

use orch_contract::{
    ActionParams, ActionRequest, ActionResponse, ActionStatus, Banner, Expect, LandingTarget,
    MessageKey, Snapshot,
};

use super::*;
use crate::human::server::PeerContext;
use crate::manager::undo::tests::smoke_profile;
use crate::peercheck::{PeerLevel, PeerVerdict};

/// How long a held check waits for its [`Gate`]: past every bound these tests put on an answer.
const HELD: Duration = Duration::from_secs(5);
/// More than an answer takes and less than a held check.
const AT_ONCE: Duration = Duration::from_secs(2);

/// A check of an undo that runs until the test lets it end.
#[derive(Clone, Default)]
struct Gate(Arc<GateState>);

#[derive(Default)]
struct GateState {
    open: AtomicBool,
    fails: AtomicBool,
}

impl Gate {
    fn board(&self) -> Board {
        let gate = Arc::clone(&self.0);
        Board::new().with_undo_check(move |_, _| {
            let since = Instant::now();
            while !gate.open.load(Ordering::Relaxed) && since.elapsed() < HELD {
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(!gate.fails.load(Ordering::Relaxed))
        })
    }

    fn open(&self) {
        self.0.open.store(true, Ordering::Relaxed);
    }

    fn close(&self) {
        self.0.open.store(false, Ordering::Relaxed);
    }

    fn fail(&self) {
        self.0.fails.store(true, Ordering::Relaxed);
    }
}

fn serve(resident: &mut Resident<'_, Seats>, board: Board) -> Test {
    resident.serve_humans_with_board(
        ServerOptions::new(Arc::new(|_| {
            PeerContext::new(
                None,
                PeerVerdict {
                    level: PeerLevel::Operate,
                    reasons: Vec::new(),
                    agent: None,
                },
            )
        })),
        board,
    )?;
    Ok(())
}

fn act(resident: &mut Resident<'_, Seats>, id: &str, params: ActionParams) -> Test<ActionResponse> {
    let merge_id = matches!(params, ActionParams::UndoLastMerge { .. }).then(|| "M3".to_owned());
    let req = ActionRequest {
        request_id: id.to_owned(),
        action: params.action(),
        item_id: None,
        target: None,
        params,
        expect: Expect {
            snapshot_seq: None,
            item_version: None,
            blueprint: None,
            merge_id,
        },
    };
    let now = resident.clock.now();
    let humans = resident.humans.as_ref().ok_or("no screens")?;
    let board = humans.desk.board();
    board
        .answer(&mut resident.conn, &humans.facts, &req, 0, now)
        .map_err(|e| format!("{e:?}").into())
}

/// The answer to `params` once the person said yes to its modal.
fn confirmed(
    resident: &mut Resident<'_, Seats>,
    id: &str,
    params: ActionParams,
) -> Test<ActionResponse> {
    let asked = act(resident, id, params)?;
    let said = format!("{asked:?}");
    let challenge = asked.challenge.ok_or(said)?;
    let yes = ActionParams::Confirm {
        challenge_id: challenge.challenge_id,
    };
    act(resident, &format!("{id}-yes"), yes)
}

fn undo_goal() -> ActionParams {
    ActionParams::UndoGoal {
        goal_id: "G3".to_owned(),
    }
}

fn undo_last() -> ActionParams {
    ActionParams::UndoLastMerge {
        goal_id: Some("G3".to_owned()),
        repo_id: None,
    }
}

fn shown(resident: &Resident<'_, Seats>) -> Test<Snapshot> {
    let humans = resident.humans.as_ref().ok_or("no screens")?;
    Ok(humans.desk.board().shown().ok_or("no feed")?)
}

fn refusal(resident: &Resident<'_, Seats>) -> Test<Option<Banner>> {
    let mut banners = shown(resident)?.banners;
    banners.retain(|b| b.banner_id == "landing:G3");
    Ok(banners.pop())
}

/// Wait between steps until `done`, as the manager's loop does.
fn wait_until(
    resident: &mut Resident<'_, Seats>,
    done: impl Fn(&Resident<'_, Seats>) -> Test<bool>,
) -> Test {
    let since = Instant::now();
    while !done(resident)? {
        assert!(since.elapsed() < HELD, "it never came");
        resident.wait(Duration::from_millis(20));
    }
    Ok(())
}

fn goal(db: &Connection) -> Test<(String, String)> {
    Ok(
        db.query_row("SELECT state, phase FROM goals WHERE id = 'G3'", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?,
    )
}

/// The reverts and the undo intents the database holds.
fn undo_rows(db: &Connection) -> Test<(i64, i64)> {
    Ok((
        db.query_row(
            "SELECT COUNT(*) FROM merges WHERE revert_of IS NOT NULL",
            [],
            |r| r.get(0),
        )?,
        pending_count(db)?,
    ))
}

/// Why the last undo of G3 was refused, as its event row tells it.
fn recorded(db: &Connection) -> Test<Option<serde_json::Value>> {
    let mut query = db.prepare(
        "SELECT payload FROM events WHERE kind = 'goal_state' \
         AND json_extract(subject_ids, '$.goal') = 'G3' ORDER BY n DESC LIMIT 1",
    )?;
    let mut rows = query.query([])?;
    Ok(match rows.next()? {
        Some(row) => Some(serde_json::from_str(&row.get::<_, String>(0)?)?),
        None => None,
    })
}

fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only asks whether the process is there.
    unsafe { libc::kill(pid, 0) == 0 }
}

/// Checks that leave their pid at `file` and then run for as long as they are let.
fn endless(db: &mut Connection, file: &Path) {
    smoke_profile(
        db,
        &format!("sleep 600 & echo $! > '{}'; wait", file.display()),
    );
}

fn pid(file: &Path) -> Test<i32> {
    let since = Instant::now();
    loop {
        if let Ok(text) = fs::read_to_string(file)
            && let Ok(pid) = text.trim().parse()
        {
            return Ok(pid);
        }
        assert!(since.elapsed() < AT_ONCE, "the check never started");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_slow_undo_is_accepted_at_once_and_the_manager_goes_on() -> Test {
    let Some(python) = local::test_python::python() else {
        return Ok(());
    };
    for undo in [undo_goal(), undo_last()] {
        let tmp = tempfile::tempdir()?;
        let (paths, mut db) = startable(tmp.path())?;
        let (git, merged) = merged_goal(&paths, &mut db)?;
        let clock = StepClock(Cell::new(100.0));
        let mut measure = || {
            let at = roomy()?;
            Some(MacPoint { ts: 101.0, ..at })
        };
        let mut resident = Resident::open(
            &paths,
            "R1",
            &python,
            Seats::default(),
            &mut measure,
            &clock,
        )?;
        let gate = Gate::default();
        serve(&mut resident, gate.board())?;

        let pressed = Instant::now();
        let answer = confirmed(&mut resident, "undo", undo.clone())?;
        assert_eq!(answer.status, ActionStatus::Accepted, "{answer:?}");
        assert!(answer.error.is_none() && answer.result.is_none());
        assert!(pressed.elapsed() < AT_ONCE);
        assert_eq!(git.rev_parse(MAIN_REF)?, merged);
        assert_eq!(undo_rows(&db)?, (0, 0));

        // The manager steps: it says it is alive, and a card with nothing to do with it starts.
        clock.0.set(101.0);
        let mut judge = Nothing::default();
        assert_eq!(resident.step(&mut judge)?, Step::Progress);
        assert_eq!(
            crate::manager::watch::read_heartbeat(&paths.heartbeat()),
            Some(101.0)
        );
        assert_eq!(resident.pool.started, ["C00002"]);
        assert_eq!(git.rev_parse(MAIN_REF)?, merged);
        assert_eq!(goal(&db)?.0, "done");

        gate.open();
        // A long wait ends as soon as there is something to apply.
        let waited = Instant::now();
        resident.wait(Duration::from_secs(60));
        assert!(waited.elapsed() < AT_ONCE);
        assert_ne!(git.rev_parse(MAIN_REF)?, merged);
        assert_eq!(undo_rows(&db)?, (1, 0));
        let card = read::get_card(&db, "C00003")?.ok_or("C00003")?;
        assert_eq!(card.hold_kind.as_deref(), Some("human_undo"));
        if undo == undo_goal() {
            assert_eq!(goal(&db)?, ("active".into(), "running".into()));
        }
        assert_eq!(refusal(&resident)?, None);
        let told = shown(&resident)?.cards;
        let told = told.iter().find(|c| c.card_id == "C00003").ok_or("card")?;
        assert_eq!(told.state, orch_contract::CardState::Held);
    }
    Ok(())
}

#[test]
fn an_undo_is_refused_late_when_main_moved_meanwhile() -> Test {
    for undo in [undo_goal(), undo_last()] {
        let tmp = tempfile::tempdir()?;
        let (paths, mut db) = startable(tmp.path())?;
        let (git, _) = merged_goal(&paths, &mut db)?;
        let clock = StepClock(Cell::new(100.0));
        let mut measure = roomy;
        let mut resident = resident_at(&paths, &clock, &mut measure)?;
        let gate = Gate::default();
        serve(&mut resident, gate.board())?;

        let answer = confirmed(&mut resident, "undo", undo)?;
        assert_eq!(answer.status, ActionStatus::Accepted, "{answer:?}");
        commit_main(&git, "other.txt", "someone else's work\n")?;
        let moved = git.rev_parse(MAIN_REF)?;
        gate.open();
        wait_until(&mut resident, |r| Ok(refusal(r)?.is_some()))?;

        let told = refusal(&resident)?.ok_or("no banner")?;
        assert_eq!(told.message.key, MessageKey::ErrorConflict);
        let why = recorded(&db)?.ok_or("no event")?;
        assert_eq!(why["reason"], "undo refused: state changed");
        assert_eq!(git.rev_parse(MAIN_REF)?, moved);
        assert_eq!(goal(&db)?, ("done".into(), "briefing".into()));
        assert!(work::get_committing(&db, Some("R1"))?.is_empty());
        assert_eq!(pending_count(&db)?, 0);
    }
    Ok(())
}

#[test]
fn an_undo_whose_checks_fail_names_the_check_every_time() -> Test {
    let tmp = tempfile::tempdir()?;
    let (paths, mut db) = startable(tmp.path())?;
    let (git, merged) = merged_goal(&paths, &mut db)?;
    let clock = StepClock(Cell::new(100.0));
    let mut measure = roomy;
    let mut resident = resident_at(&paths, &clock, &mut measure)?;
    let gate = Gate::default();
    gate.fail();
    serve(&mut resident, gate.board())?;
    for id in ["first", "second"] {
        gate.close();
        let answer = confirmed(&mut resident, id, undo_goal())?;
        assert_eq!(answer.status, ActionStatus::Accepted, "{answer:?}");
        // The refusal of the one before is gone, so the screen can tell the new one from it.
        assert_eq!(refusal(&resident)?, None);
        gate.open();
        wait_until(&mut resident, |r| Ok(refusal(r)?.is_some()))?;
        let told = refusal(&resident)?.ok_or("no banner")?;
        assert_eq!(told.message.key, MessageKey::PrepareDetailCheckFailed);
        assert_eq!(
            told.message.args["check_id"],
            orch_contract::Scalar::Str("full_test".into())
        );
        let why = recorded(&db)?.ok_or("no event")?;
        assert_eq!(why["reason"], "undo refused: check full_test failed");
    }
    assert_eq!(git.rev_parse(MAIN_REF)?, merged);
    assert_eq!(undo_rows(&db)?, (0, 0));
    Ok(())
}

#[test]
fn a_full_stop_ends_the_checks_of_an_undo() -> Test {
    let tmp = tempfile::tempdir()?;
    let (paths, mut db) = startable(tmp.path())?;
    let (git, merged) = merged_goal(&paths, &mut db)?;
    let clock = StepClock(Cell::new(100.0));
    let mut measure = roomy;
    let ran = tmp.path().join("pid");
    endless(&mut db, &ran);
    let mut resident = resident_at(&paths, &clock, &mut measure)?;
    serve(&mut resident, Board::new())?;
    let stop = ActionParams::Stop {
        scope: "all".into(),
        target: None,
    };
    // Pressed on a screen, then left as the file `orch stop` writes.
    for by_file in [false, true] {
        let answer = confirmed(&mut resident, &format!("undo-{by_file}"), undo_goal())?;
        assert_eq!(answer.status, ActionStatus::Accepted, "{answer:?}");
        let check = pid(&ran)?;
        assert!(alive(check));
        let asked = Instant::now();
        if by_file {
            fs::write(paths.stop_request(), "")?;
        } else {
            assert_eq!(
                act(&mut resident, "stop", stop.clone())?.status,
                ActionStatus::Done
            );
        }
        let mut judge = Nothing::default();
        while resident.step(&mut judge)? != Step::Stopped {
            assert!(asked.elapsed() < AT_ONCE, "the manager never stopped");
            resident.wait(Duration::from_millis(5));
        }
        assert!(asked.elapsed() < AT_ONCE);
        assert!(!alive(check), "the check outlived the stop");
        let told = refusal(&resident)?.ok_or("no banner")?;
        assert_eq!(told.message.key, MessageKey::ErrorConflict);
        let why = recorded(&db)?.ok_or("no event")?;
        assert_eq!(why["reason"], "undo refused: stopped while its checks ran");
        assert_eq!(git.rev_parse(MAIN_REF)?, merged);
        assert_eq!(undo_rows(&db)?, (0, 0));

        // Nothing new starts while the stop stands; lifted, the person can press it again.
        let stopped = act(&mut resident, &format!("again-{by_file}"), undo_goal())?;
        assert_eq!(stopped.status, ActionStatus::Rejected, "{stopped:?}");
        let resume = ActionParams::Resume {
            scope: "all".into(),
            target: None,
        };
        confirmed(&mut resident, &format!("resume-{by_file}"), resume)?;
        fs::remove_file(&ran)?;
    }
    Ok(())
}

#[test]
fn a_lost_screen_ends_the_checks_of_an_undo() -> Test {
    let tmp = tempfile::tempdir()?;
    let (paths, mut db) = startable(tmp.path())?;
    let (git, merged) = merged_goal(&paths, &mut db)?;
    let clock = StepClock(Cell::new(100.0));
    let mut measure = roomy;
    let ran = tmp.path().join("pid");
    endless(&mut db, &ran);
    let mut resident = resident_at(&paths, &clock, &mut measure)?;
    serve(&mut resident, Board::new())?;
    let answer = confirmed(&mut resident, "undo", undo_goal())?;
    assert_eq!(answer.status, ActionStatus::Accepted, "{answer:?}");
    let check = pid(&ran)?;
    let lost = Instant::now();
    assert!(resident.sync_lease_state(orch_contract::LeaseState::Lost)?);
    wait_until(&mut resident, |r| Ok(refusal(r)?.is_some()))?;
    assert!(lost.elapsed() < AT_ONCE);
    assert!(!alive(check));
    assert_eq!(git.rev_parse(MAIN_REF)?, merged);
    assert_eq!(undo_rows(&db)?, (0, 0));
    Ok(())
}

#[test]
fn a_restart_in_the_middle_of_an_undo_leaves_nothing_of_it() -> Test {
    let tmp = tempfile::tempdir()?;
    let (paths, mut db) = startable(tmp.path())?;
    let (git, merged) = merged_goal(&paths, &mut db)?;
    let clock = StepClock(Cell::new(100.0));
    let mut measure = roomy;
    let ran = tmp.path().join("pid");
    endless(&mut db, &ran);
    // No card starts, which would take a Python with pytest.
    db.execute("DELETE FROM cards WHERE id = 'C00002'", [])?;
    let mut resident = resident_at(&paths, &clock, &mut measure)?;
    serve(&mut resident, Board::new())?;
    let before = (goal(&db)?, undo_rows(&db)?);
    let answer = confirmed(&mut resident, "undo", undo_goal())?;
    assert_eq!(answer.status, ActionStatus::Accepted, "{answer:?}");
    let check = pid(&ran)?;
    let mut judge = Nothing::default();
    resident.step(&mut judge)?;
    // What a crash here would leave: the database and main know nothing of the undo.
    assert_eq!((goal(&db)?, undo_rows(&db)?), before);
    assert_eq!(git.rev_parse(MAIN_REF)?, merged);
    let ends = Instant::now();
    drop(resident);
    assert!(ends.elapsed() < AT_ONCE);
    assert!(!alive(check), "the check outlived its manager");

    smoke_profile(&mut db, "printf '{\"ok\":true}\\n'");
    let mut measure = roomy;
    let mut resident = resident_at(&paths, &clock, &mut measure)?;
    serve(&mut resident, Board::new())?;
    resident.step(&mut judge)?;
    assert_eq!((goal(&db)?, undo_rows(&db)?), before);
    let answer = confirmed(&mut resident, "undo", undo_goal())?;
    assert_eq!(answer.status, ActionStatus::Accepted, "{answer:?}");
    wait_until(&mut resident, |_| Ok(goal(&db)?.0 == "active"))?;
    assert_ne!(git.rev_parse(MAIN_REF)?, merged);
    assert_eq!(undo_rows(&db)?, (1, 0));
    Ok(())
}

#[test]
fn what_would_move_main_waits_for_an_undo_or_is_told_so() -> Test {
    let tmp = tempfile::tempdir()?;
    let (paths, mut db) = startable(tmp.path())?;
    merged_goal(&paths, &mut db)?;
    orch_store::write(&mut db, |tx| {
        tx.execute("UPDATE cards SET state = 'queued' WHERE id = 'C00002'", [])?;
        tx.execute(
            "INSERT INTO merges (id, card_id, repo_id, status, enqueued_at, updated_at) \
             VALUES ('M4', 'C00002', 'R1', 'queued', 97.0, 97.0)",
            [],
        )?;
        Ok(())
    })?;
    let clock = StepClock(Cell::new(100.0));
    let mut measure = roomy;
    let mut resident = resident_at(&paths, &clock, &mut measure)?;
    let gate = Gate::default();
    serve(&mut resident, gate.board())?;
    let undone = confirmed(&mut resident, "undo", undo_goal())?;
    assert_eq!(undone.status, ActionStatus::Accepted, "{undone:?}");

    let why = |db: &Connection| -> Test<String> {
        let all = stall::stalls(db, 100.0)?;
        Ok(all.get("C00002").ok_or("C00002")?.why.code())
    };
    let mut judge = Nothing::default();
    resident.step(&mut judge)?;
    let card = read::get_card(&db, "C00002")?.ok_or("C00002")?;
    assert_eq!(card.state, "queued");
    assert_eq!(why(&db)?, "order:undo_checks");
    // It would change the tree or the branch the undo is about, so it is not even asked about.
    let landing = ActionParams::LandingApply {
        goal_id: "G3".into(),
        target: LandingTarget::Branch,
    };
    for (id, params) in [("a", undo_goal()), ("b", undo_last()), ("c", landing)] {
        let busy = act(&mut resident, id, params)?;
        assert_eq!(busy.status, ActionStatus::Rejected, "{busy:?}");
        let error = busy.error.ok_or("no error")?;
        assert_eq!(error.message.key, MessageKey::ErrorBusy);
    }

    gate.open();
    wait_until(&mut resident, |_| Ok(goal(&db)?.0 == "active"))?;
    // Its turn again. That it has no work to merge is not what this is about.
    let _ = resident.step(&mut judge);
    assert_ne!(why(&db)?, "order:undo_checks");
    Ok(())
}

/// Writes one tree, and passes whatever it is asked about.
struct Easy(String);

impl crate::manager::ports::Worker for Easy {
    fn run(&mut self, _: crate::manager::ports::Work<'_>) -> crate::manager::ports::WorkResult {
        crate::manager::ports::WorkResult::Succeeded {
            tree: self.0.clone(),
            served_model: None,
        }
    }
}

impl crate::manager::ports::Judge for Easy {
    fn judge(&mut self, _: Review<'_>) -> Verdict {
        Verdict {
            pass: true,
            served_model: None,
        }
    }
}

impl crate::manager::ports::Checker for Easy {
    fn check(&mut self, _: crate::manager::ports::Check<'_>) -> crate::manager::ports::CheckResult {
        crate::manager::ports::CheckResult::Pass
    }
}

/// A person's undo that came while a merge was checked, for as long as its cell says.
struct Undoing<'a>(&'a Cell<bool>);

impl Pump for Undoing<'_> {
    fn begin(&mut self, _: &mut Connection) {}

    fn serve(&mut self, _: &mut Connection, _: Duration) {}

    fn needs_main(&self) -> bool {
        self.0.get()
    }
}

#[test]
fn a_checked_merge_goes_back_to_the_queue_for_an_undo() -> Test {
    let tmp = tempfile::tempdir()?;
    let (paths, mut db) = startable(tmp.path())?;
    let git = runtime::registered(&paths, &db, "R1")?;
    commit_main(&git, "t.txt", "before\n")?;
    let before = git.rev_parse(MAIN_REF)?;
    // The worker's tree, made as a commit that main then goes back from.
    commit_main(&git, "t.txt", "after\n")?;
    let tree = git.tree_of(MAIN_REF)?;
    git.set_ref(MAIN_REF, &before)?;

    let offered = |vendor: &str| Offering {
        id: Offering::make_id("fake", "local", vendor, None),
        harness: "fake".into(),
        route: "local".into(),
        model_alias: vendor.into(),
        model: vendor.into(),
        effort: None,
        model_vendor: vendor.into(),
        limit_owner: vendor.into(),
    };
    let offerings = [offered("one"), offered("two")];
    let (mut worker, mut judge, mut checker) =
        (Easy(tree), Easy(String::new()), Easy(String::new()));
    let undoing = Cell::new(true);
    let mut pump = Undoing(&undoing);
    let mut engine = crate::manager::engine::Engine::new(
        &mut db,
        "R1",
        &git,
        &offerings,
        crate::manager::ports::Ports {
            worker: &mut worker,
            checker: &mut checker,
            judge: &mut judge,
            clock: &At,
        },
    );
    engine.pump = Some(&mut pump);
    for _ in 0..8 {
        engine.tick()?;
    }
    let row = |conn: &Connection| -> Test<String> {
        Ok(read::get_card(conn, "C00002")?.ok_or("C00002")?.state)
    };
    assert_eq!(row(engine.conn)?, "queued");
    assert_eq!(git.rev_parse(MAIN_REF)?, before);

    undoing.set(false);
    engine.tick()?;
    assert_eq!(row(engine.conn)?, "merged");
    assert_ne!(git.rev_parse(MAIN_REF)?, before);
    Ok(())
}
