//! A person's action whose checks are slow is accepted at once, and the manager goes on.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};

use orch_contract::{
    ActionParams, ActionRequest, ActionResponse, ActionResult, ActionStatus, Banner, Expect,
    LandingTarget, LeaseState, MessageKey, MessageRef, RunMode, Snapshot, TodoItem, UxEventBody,
    VerdictValue,
};

use super::*;
use crate::human::server::PeerContext;
use crate::manager::undo::{UndoError, tests::smoke_profile};
use crate::peercheck::{PeerLevel, PeerVerdict};
use crate::phase0::git::testing::{end_one_with, kill_after_moving, leave_unanswered};

/// How long a held check waits for its [`Gate`]: past all that a slow machine takes until then.
const HELD: Duration = Duration::from_secs(60);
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
            while !gate.open.load(Ordering::Relaxed) {
                if since.elapsed() > HELD {
                    return Err(UndoError::Invalid("the test never opened the gate"));
                }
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

/// Ask `board` for `params` on the manager's connection.
fn ask(
    board: &Board,
    conn: &mut Connection,
    facts: &EngineFacts,
    now: f64,
    id: &str,
    params: ActionParams,
) -> Test<ActionResponse> {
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
    board
        .answer(conn, facts, &req, 0, now)
        .map_err(|e| format!("{e:?}").into())
}

/// The answer to `params` once the person said yes to its modal.
fn agreed(
    mut ask: impl FnMut(&str, ActionParams) -> Test<ActionResponse>,
    id: &str,
    params: ActionParams,
) -> Test<ActionResponse> {
    let asked = ask(id, params)?;
    let said = format!("{asked:?}");
    let challenge = asked.challenge.ok_or(said)?;
    let yes = ActionParams::Confirm {
        challenge_id: challenge.challenge_id,
    };
    ask(&format!("{id}-yes"), yes)
}

fn act(resident: &mut Resident<'_, Seats>, id: &str, params: ActionParams) -> Test<ActionResponse> {
    let now = resident.clock.now();
    let humans = resident.humans.as_ref().ok_or("no screens")?;
    let board = humans.desk.board();
    ask(board, &mut resident.conn, &humans.facts, now, id, params)
}

fn confirmed(
    resident: &mut Resident<'_, Seats>,
    id: &str,
    params: ActionParams,
) -> Test<ActionResponse> {
    agreed(|id, params| act(resident, id, params), id, params)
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
    banner(resident, "landing:G3")
}

fn banner(resident: &Resident<'_, Seats>, id: &str) -> Test<Option<Banner>> {
    let mut banners = shown(resident)?.banners;
    banners.retain(|b| b.banner_id == id);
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

/// The merges and the ends of the undos told after `seq`.
fn ends(resident: &Resident<'_, Seats>, seq: i64) -> Test<Vec<(String, String)>> {
    let sent = resident.board().ok_or("no screens")?.sent_after(seq);
    let undo = |body| match body {
        UxEventBody::Undo {
            merge_id, state, ..
        } => Some((merge_id, state)),
        _ => None,
    };
    Ok(sent.into_iter().filter_map(|e| undo(e.body)).collect())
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
            let ts = 101.0;
            Some(Point::Mac(MacPoint { ts, ..roomy_mac() }))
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

/// §2.1: a check, a review or the baseline run may take far longer than the watchdog waits, and
/// so may its end after a full stop.
#[test]
fn a_manager_that_waits_for_a_long_check_is_not_taken_for_dead() -> Test {
    use crate::manager::watch::{STALE_S, decide, read_heartbeat};
    struct Shared(std::sync::atomic::AtomicU64);
    impl Clock for Shared {
        fn now(&self) -> f64 {
            self.0.load(Ordering::SeqCst) as f64
        }
    }
    for stopped in [false, true] {
        let tmp = tempfile::tempdir()?;
        let (paths, _db) = startable(tmp.path())?;
        let clock = Shared(100.into());
        let mut measure = roomy;
        let mut resident = Resident::open(
            &paths,
            "R1",
            Path::new("/usr/bin/python3"),
            Seats::default(),
            &mut measure,
            &clock,
        )?;
        serve(&mut resident, Board::new())?;
        if stopped {
            fs::write(paths.stop_request(), "")?;
        }
        let (seen, _, failed) = resident.beside(false, |conn, pump| {
            crate::manager::ports::aside(Some(pump), conn, || {
                [200, 100 + 2 * STALE_S as u64, 1900].map(|at| {
                    clock.0.store(at, Ordering::SeqCst);
                    let since = Instant::now();
                    loop {
                        let beat = read_heartbeat(&paths.heartbeat());
                        let seen = decide(at as f64, beat, Some(100.0), Some(7), true, STALE_S);
                        if beat == Some(at as f64) || since.elapsed() > AT_ONCE {
                            return seen;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                })
            })
        })?;
        failed.map_or(Ok(()), Err)?;
        for seen in seen {
            assert!(!seen.kill, "{stopped} {}", seen.reason);
        }
    }
    Ok(())
}

#[test]
fn an_undo_takes_back_the_word_that_the_goal_landed() -> Test {
    for undo in [undo_goal(), undo_last()] {
        let tmp = tempfile::tempdir()?;
        let (paths, mut db) = startable(tmp.path())?;
        merged_goal(&paths, &mut db)?;
        let clock = StepClock(Cell::new(100.0));
        let mut measure = roomy;
        let mut resident = resident_at(&paths, &clock, &mut measure)?;
        let gate = Gate::default();
        serve(&mut resident, gate.board())?;
        let landed = UxEventBody::Banner {
            banner: Banner {
                banner_id: "landing:G3".to_owned(),
                kind: "landing".to_owned(),
                message: MessageRef {
                    key: MessageKey::BriefLandingDoneMain,
                    args: BTreeMap::new(),
                    text_args: BTreeMap::new(),
                },
                expires_at: None,
            },
        };
        let humans = resident.humans.as_ref().ok_or("no screens")?;
        assert_eq!(humans.desk.board().emit_events(vec![landed], 100.0), 1);

        let answer = confirmed(&mut resident, "undo", undo)?;
        assert_eq!(answer.status, ActionStatus::Accepted, "{answer:?}");
        assert!(banner(&resident, "landing:G3")?.is_some(), "still landed");
        gate.open();
        wait_until(&mut resident, |_| Ok(undo_rows(&db)? == (1, 0)))?;
        assert_eq!(banner(&resident, "landing:G3")?, None);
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
        assert_eq!(told.message.key, MessageKey::ChecksChanged);
        let why = recorded(&db)?.ok_or("no event")?;
        assert_eq!(why["reason"], "undo refused: state changed");
        assert_eq!(git.rev_parse(MAIN_REF)?, moved);
        assert_eq!(goal(&db)?, ("done".into(), "briefing".into()));
        assert!(work::get_committing(&db, Some("R1"))?.is_empty());
        assert_eq!(pending_count(&db)?, 0);
    }
    Ok(())
}

/// What the person does in their own repository `src`.
fn persons_git(src: &Path, args: &[&str]) -> Test {
    let who = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
    let mut run = std::process::Command::new("git");
    let out = run.current_dir(src).args(who).args(args).output()?;
    assert!(out.status.success(), "git {args:?}: {out:?}");
    Ok(())
}

/// What the person did in their own repository while the checks ran is not a change of `main`,
/// and trying again helps only once they have cleared it.
#[test]
fn an_undo_refused_late_names_the_landed_branch_that_cannot_take_it() -> Test {
    for undo in [undo_goal(), undo_last()] {
        let tmp = tempfile::tempdir()?;
        let (paths, mut db) = startable(tmp.path())?;
        let outside = tempfile::tempdir()?;
        let src = outside.path().canonicalize()?.join("source-repo");
        let (git, merged, lock) = landed_goal(&paths, &mut db, &src)?;
        fs::remove_file(lock)?;
        let clock = StepClock(Cell::new(100.0));
        let mut measure = roomy;
        let mut resident = resident_at(&paths, &clock, &mut measure)?;
        let gate = Gate::default();
        serve(&mut resident, gate.board())?;

        let answer = confirmed(&mut resident, "undo", undo)?;
        assert_eq!(answer.status, ActionStatus::Accepted, "{answer:?}");
        persons_git(&src, &["checkout", "-q", "orch/G3"])?;
        gate.open();
        wait_until(&mut resident, |r| Ok(refusal(r)?.is_some()))?;

        let told = refusal(&resident)?.ok_or("no banner")?.message;
        assert_eq!(told.key, MessageKey::UndoRefusedBranchCheckedOut);
        assert_eq!(told.text_args["branch"].text(), "orch/G3");
        let why = recorded(&db)?.ok_or("no event")?;
        assert_eq!(
            why["reason"],
            "undo refused: landed on orch/G3: BranchCheckedOut"
        );
        assert_eq!(git.rev_parse(MAIN_REF)?, merged);
        assert_eq!(undo_rows(&db)?, (0, 0));
    }
    Ok(())
}

#[test]
fn an_undo_refused_at_once_says_what_is_in_its_way() -> Test {
    let tmp = tempfile::tempdir()?;
    let (paths, mut db) = startable(tmp.path())?;
    let outside = tempfile::tempdir()?;
    let src = outside.path().canonicalize()?.join("source-repo");
    let (canonical, merged, lock) = landed_goal(&paths, &mut db, &src)?;
    fs::remove_file(lock)?;
    let clock = StepClock(Cell::new(100.0));
    let mut measure = roomy;
    let mut resident = resident_at(&paths, &clock, &mut measure)?;
    serve(&mut resident, Gate::default().board())?;
    let git = |args: &[&str]| persons_git(&src, args);
    let mut asked = 0;
    let goal = || vec![undo_goal()];
    let both = || vec![undo_goal(), undo_last()];
    let mut refused = |resident: &mut Resident<'_, Seats>, undos: Vec<_>, key: MessageKey| {
        for undo in undos {
            asked += 1;
            let answer = confirmed(resident, &format!("undo-{asked}"), undo)?;
            assert_eq!(answer.status, ActionStatus::Rejected, "{answer:?}");
            let error = answer.error.ok_or("no reason")?;
            assert_eq!(error.message.key, key);
            let about = error.message.text_args.get("branch").map(|b| b.text());
            assert!(matches!(about, None | Some("orch/G3")), "{about:?}");
            assert_eq!(about.is_some(), !key.text_args().is_empty());
        }
        Test::Ok(())
    };

    git(&["checkout", "-q", "orch/G3"])?;
    refused(
        &mut resident,
        both(),
        MessageKey::UndoRefusedBranchCheckedOut,
    )?;
    db.execute("UPDATE landings SET target = 'main'", [])?;
    fs::write(src.join("goal_feature.txt"), "not saved\n")?;
    refused(&mut resident, both(), MessageKey::UndoRefusedUnsavedChanges)?;
    // The undo of one merge leaves a landing alone that the person took somewhere else.
    git(&["commit", "-q", "-a", "-m", "by hand"])?;
    refused(&mut resident, goal(), MessageKey::UndoRefusedBranchMoved)?;
    git(&["checkout", "-q", "--detach"])?;
    git(&["branch", "-q", "-D", "orch/G3"])?;
    refused(&mut resident, goal(), MessageKey::UndoRefusedBranchMissing)?;
    fs::rename(&src, src.with_extension("gone"))?;
    refused(&mut resident, goal(), MessageKey::UndoRefusedRepository)?;

    // Never landed, and git was cut off in the revert: no word of a conflict.
    db.execute("DELETE FROM landings", [])?;
    let seq = shown(&resident)?.seq;
    leave_unanswered(Some("revert --no-edit"));
    let cut_off = refused(&mut resident, both(), MessageKey::PrepareDetailGitError);
    leave_unanswered(None);
    cut_off?;
    assert_eq!(ends(&resident, seq)?, []);
    // Now `main` changed the same lines since, on top of the merge.
    commit_main(&canonical, "goal_feature.txt", "changed again\n")?;
    let tree = canonical.rev_parse(&format!("{MAIN_REF}^{{tree}}"))?;
    canonical.set_ref(MAIN_REF, &canonical.commit_for_tree(&tree, Some(&merged))?)?;
    refused(&mut resident, both(), MessageKey::UndoRefusedConflict)?;
    let conflict = [("M3".to_owned(), "conflict".to_owned())];
    assert_eq!(ends(&resident, seq)?, conflict);
    db.execute(
        "INSERT INTO merges (id, card_id, repo_id, status, enqueued_at, updated_at, revert_of) \
         VALUES ('M4', 'C00003', 'R1', 'queued', 99.0, 99.0, 'M3')",
        [],
    )?;
    let answer = act(&mut resident, "undo-twice", undo_goal())?;
    let error = answer.error.ok_or("no reason")?;
    assert_eq!(error.message.key, MessageKey::UndoRefusedInProgress);
    db.execute("DELETE FROM merges WHERE id = 'M4'", [])?;
    // orch's own copy is gone. That is a stop with a row of its own (§7.1), and says nothing
    // about the repository of the person.
    fs::rename(&canonical.path, canonical.path.with_extension("gone"))?;
    let answer = act(&mut resident, "undo-gone", undo_goal())?;
    let error = answer.error.ok_or("no reason")?;
    assert_eq!(error.message.key, MessageKey::ErrorConflict);
    Ok(())
}

#[test]
fn an_undo_tells_when_the_landed_branch_lags_and_when_it_followed() -> Test {
    for undo in [undo_goal(), undo_last()] {
        let tmp = tempfile::tempdir()?;
        let (paths, mut db) = startable(tmp.path())?;
        let outside = tempfile::tempdir()?;
        let src = outside.path().canonicalize()?.join("source-repo");
        let (git, merged, lock) = landed_goal(&paths, &mut db, &src)?;
        let clock = StepClock(Cell::new(100.0));
        let mut measure = roomy;
        let mut resident = resident_at(&paths, &clock, &mut measure)?;
        let gate = Gate::default();
        gate.open();
        serve(&mut resident, gate.board())?;

        let answer = confirmed(&mut resident, "undo", undo.clone())?;
        assert_eq!(answer.status, ActionStatus::Accepted, "{answer:?}");
        wait_until(&mut resident, |r| Ok(refusal(r)?.is_some()))?;
        let told = refusal(&resident)?.ok_or("no banner")?;
        assert_eq!(told.message.key, MessageKey::UndoLandingBehind);
        assert_eq!(told.message.text_args["branch"].text(), "orch/G3");
        assert_ne!(git.rev_parse(MAIN_REF)?, merged);

        fs::remove_file(&lock)?;
        clock.0.set(100.0 + 2.0 * UNDO_LANDING_RETRY_INTERVAL);
        resident.step(&mut Nothing::default())?;
        assert_eq!(pending_count(&db)?, 0);
        let told = refusal(&resident)?.map(|b| (b.kind, b.message.key));
        // One card of the goal undone: the branch it landed on stays its own.
        let whole = undo == undo_goal();
        let want = whole.then(|| ("landing".into(), MessageKey::BriefLandingRevertedBranch));
        assert_eq!(told, want);
    }
    Ok(())
}

/// Main did not take the undo and could not be read right after. That it goes on is told only
/// until the manager knows, and then, once, that it failed.
#[test]
fn an_undo_that_main_turns_out_not_to_have_is_told_as_failed_once() -> Test {
    for undo in [undo_goal(), undo_last()] {
        let tmp = tempfile::tempdir()?;
        let (paths, mut db) = startable(tmp.path())?;
        let outside = tempfile::tempdir()?;
        let src = outside.path().canonicalize()?.join("source-repo");
        let (git, merged, _) = landed_goal(&paths, &mut db, &src)?;
        db.execute("DELETE FROM landings", [])?;
        let clock = StepClock(Cell::new(100.0));
        let mut measure = roomy;
        let mut resident = resident_at(&paths, &clock, &mut measure)?;
        let gate = Gate::default();
        serve(&mut resident, gate.board())?;
        let seq = shown(&resident)?.seq;
        let answer = confirmed(&mut resident, "undo", undo)?;
        assert_eq!(answer.status, ActionStatus::Accepted, "{answer:?}");

        let held = git.path.join("refs/heads/main.lock");
        fs::write(&held, "")?;
        end_one_with("--quiet refs/heads/main^{commit}", 0, 128);
        gate.open();
        wait_until(&mut resident, |r| Ok(refusal(r)?.is_some()))?;
        leave_unanswered(None);
        fs::remove_file(held)?;
        let told = refusal(&resident)?.ok_or("no banner")?;
        assert_eq!(told.message.key, MessageKey::UndoRefusedInProgress);
        assert_eq!(ends(&resident, seq)?, []);

        for _ in 0..2 {
            clock
                .0
                .set(clock.0.get() + 2.0 * UNDO_LANDING_RETRY_INTERVAL);
            resident.step(&mut Nothing::default())?;
            let failed = [("M3".to_owned(), "failed".to_owned())];
            assert_eq!(ends(&resident, seq)?, failed);
            let told = refusal(&resident)?.ok_or("no banner")?;
            assert_eq!(told.message.key, MessageKey::PrepareDetailGitError);
        }
        assert_eq!(git.rev_parse(MAIN_REF)?, merged);
    }
    Ok(())
}

/// Main took the undo and could not be read right after, and the landed branch is locked: both
/// ends are told as when the manager knew at once.
#[test]
fn an_undo_found_done_later_tells_when_the_landed_branch_lags() -> Test {
    for undo in [undo_goal(), undo_last()] {
        let tmp = tempfile::tempdir()?;
        let (paths, mut db) = startable(tmp.path())?;
        let outside = tempfile::tempdir()?;
        let src = outside.path().canonicalize()?.join("source-repo");
        let (git, merged, lock) = landed_goal(&paths, &mut db, &src)?;
        let clock = StepClock(Cell::new(100.0));
        let mut measure = roomy;
        let mut resident = resident_at(&paths, &clock, &mut measure)?;
        let gate = Gate::default();
        serve(&mut resident, gate.board())?;
        let seq = shown(&resident)?.seq;
        let answer = confirmed(&mut resident, "undo", undo.clone())?;
        assert_eq!(answer.status, ActionStatus::Accepted, "{answer:?}");

        kill_after_moving("refs/heads/main");
        gate.open();
        wait_until(&mut resident, |r| Ok(refusal(r)?.is_some()))?;
        leave_unanswered(None);
        let told = refusal(&resident)?.ok_or("no banner")?;
        assert_eq!(told.message.key, MessageKey::UndoRefusedInProgress);
        assert_ne!(git.rev_parse(MAIN_REF)?, merged);

        resident.step(&mut Nothing::default())?;
        let sql = "SELECT id FROM merges WHERE revert_of IS NOT NULL";
        let revert: String = db.query_row(sql, [], |r| r.get(0))?;
        let done = [(revert, "done".to_owned())];
        assert_eq!(ends(&resident, seq)?, done);
        let told = refusal(&resident)?.ok_or("no banner")?;
        assert_eq!(told.message.key, MessageKey::UndoLandingBehind);
        assert_eq!(told.message.text_args["branch"].text(), "orch/G3");

        fs::remove_file(&lock)?;
        clock.0.set(100.0 + 2.0 * UNDO_LANDING_RETRY_INTERVAL);
        resident.step(&mut Nothing::default())?;
        assert_eq!(pending_count(&db)?, 0);
        assert_eq!(ends(&resident, seq)?, done);
        let told = refusal(&resident)?.map(|b| b.message.key);
        let whole = undo == undo_goal();
        assert_eq!(
            told,
            whole.then_some(MessageKey::BriefLandingRevertedBranch)
        );
    }
    Ok(())
}

/// Main took the undo of a goal that never landed, and the first look after that sees only the
/// reverts. No branch lags then, and nothing is left to wait for after the next look.
#[test]
fn an_undo_found_done_later_names_no_branch_when_the_goal_never_landed() -> Test {
    let tmp = tempfile::tempdir()?;
    let (paths, mut db) = startable(tmp.path())?;
    let outside = tempfile::tempdir()?;
    let src = outside.path().canonicalize()?.join("source-repo");
    landed_goal(&paths, &mut db, &src)?;
    db.execute("DELETE FROM landings", [])?;
    let clock = StepClock(Cell::new(100.0));
    let mut measure = roomy;
    let mut resident = resident_at(&paths, &clock, &mut measure)?;
    let gate = Gate::default();
    serve(&mut resident, gate.board())?;
    let seq = shown(&resident)?.seq;
    let answer = confirmed(&mut resident, "undo", undo_goal())?;
    assert_eq!(answer.status, ActionStatus::Accepted, "{answer:?}");
    kill_after_moving("refs/heads/main");
    gate.open();
    wait_until(&mut resident, |r| Ok(refusal(r)?.is_some()))?;

    // It finds the one revert on main, and cannot look for the end of the undo.
    end_one_with("merge-base --is-ancestor", 1, 128);
    resident.step(&mut Nothing::default())?;
    leave_unanswered(None);
    assert_eq!(undo_rows(&db)?, (1, 1));
    let sql = "SELECT id FROM merges WHERE revert_of IS NOT NULL";
    let revert: String = db.query_row(sql, [], |r| r.get(0))?;
    let done = [(revert, "done".to_owned())];
    assert_eq!(ends(&resident, seq)?, done);
    let told = refusal(&resident)?.ok_or("no banner")?;
    assert_eq!(told.message.key, MessageKey::UndoRefusedInProgress);

    clock.0.set(100.0 + 2.0 * UNDO_LANDING_RETRY_INTERVAL);
    resident.step(&mut Nothing::default())?;
    assert_eq!(undo_rows(&db)?, (1, 0));
    assert_eq!(ends(&resident, seq)?, done);
    assert_eq!(refusal(&resident)?, None);
    Ok(())
}

/// The branch the undo waited for has work of the person by then, so it stays as it is and no
/// word that it lags is left.
#[test]
fn an_undo_stops_telling_of_a_landed_branch_the_person_moved_on() -> Test {
    let tmp = tempfile::tempdir()?;
    let (paths, mut db) = startable(tmp.path())?;
    let outside = tempfile::tempdir()?;
    let src = outside.path().canonicalize()?.join("source-repo");
    let (_, _, lock) = landed_goal(&paths, &mut db, &src)?;
    let clock = StepClock(Cell::new(100.0));
    let mut measure = roomy;
    let mut resident = resident_at(&paths, &clock, &mut measure)?;
    let gate = Gate::default();
    gate.open();
    serve(&mut resident, gate.board())?;
    let answer = confirmed(&mut resident, "undo", undo_last())?;
    assert_eq!(answer.status, ActionStatus::Accepted, "{answer:?}");
    wait_until(&mut resident, |r| Ok(refusal(r)?.is_some()))?;
    let told = refusal(&resident)?.ok_or("no banner")?;
    assert_eq!(told.message.key, MessageKey::UndoLandingBehind);

    fs::remove_file(&lock)?;
    persons_git(&src, &["switch", "-q", "orch/G3"])?;
    persons_git(&src, &["commit", "-q", "--allow-empty", "-m", "mine"])?;
    clock.0.set(100.0 + 2.0 * UNDO_LANDING_RETRY_INTERVAL);
    resident.step(&mut Nothing::default())?;
    assert_eq!(pending_count(&db)?, 0);
    assert_eq!(refusal(&resident)?, None);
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
        assert_eq!(told.message.key, MessageKey::ChecksFullStop);
        let why = recorded(&db)?.ok_or("no event")?;
        assert_eq!(why["reason"], "undo refused: stopped while its checks ran");
        assert_eq!(git.rev_parse(MAIN_REF)?, merged);
        assert_eq!(undo_rows(&db)?, (0, 0));

        // Nothing new starts while the stop stands; lifted, the person can press it again.
        let stopped = act(&mut resident, &format!("again-{by_file}"), undo_goal())?;
        assert_eq!(stopped.status, ActionStatus::Rejected, "{stopped:?}");
        let why = stopped.error.ok_or("no reason")?;
        assert_eq!(why.message.key, MessageKey::ChecksFullStop);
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
    let told = refusal(&resident)?.ok_or("no banner")?;
    assert_eq!(told.message.key, MessageKey::ChecksStopped);
    assert!(!alive(check));
    assert_eq!(git.rev_parse(MAIN_REF)?, merged);
    assert_eq!(undo_rows(&db)?, (0, 0));
    Ok(())
}

/// A recheck, a review or a baseline run keeps the manager inside one step for longer than a
/// lease lasts. A lease lost then ends the checks as one lost between steps does, also when
/// they have passed by then.
#[test]
fn a_screen_lost_in_the_middle_of_a_step_ends_the_checks_of_an_undo() -> Test {
    for (passes, run_mode) in [
        (false, RunMode::Foreground),
        (true, RunMode::Foreground),
        (true, RunMode::Unattended),
    ] {
        let tmp = tempfile::tempdir()?;
        let (paths, mut db) = startable(tmp.path())?;
        let (git, merged) = merged_goal(&paths, &mut db)?;
        let clock = StepClock(Cell::new(100.0));
        let mut measure = roomy;
        let ran = tmp.path().join("pid");
        if passes {
            smoke_profile(&mut db, "printf '{\"ok\":true}\\n'");
        } else {
            endless(&mut db, &ran);
        }
        let mut resident = resident_at(&paths, &clock, &mut measure)?;
        serve(
            &mut resident,
            Board::new().with_lease_ttl(Duration::from_millis(50)),
        )?;
        let humans = resident.humans.as_mut().ok_or("no screens")?;
        humans.facts.modes.run_mode = run_mode;
        let taken = humans.desk.board().take_lease();
        taken.map_err(|e| format!("{e:?}"))?;
        resident.sync_lease_state(LeaseState::Held)?;
        let answer = confirmed(&mut resident, "undo", undo_goal())?;
        assert_eq!(answer.status, ActionStatus::Accepted, "{answer:?}");
        let check = if passes { None } else { Some(pid(&ran)?) };

        let humans = resident.humans.as_ref().ok_or("no screens")?;
        let board = humans.desk.board();
        while board.lease_state() != LeaseState::Lost {
            std::thread::sleep(Duration::from_millis(5));
        }
        let mut answering = humans.answering(&clock, 0, humans.facts.lease);
        let lost = Instant::now();
        while board.checking() {
            assert!(
                lost.elapsed() < AT_ONCE,
                "the checks go on without a screen"
            );
            answering.serve(&mut resident.conn, Duration::from_millis(10));
        }
        // Settling it told the screens about the undo, not about an older lease.
        assert_eq!(board.shown_lease(), Some(LeaseState::Lost));
        if run_mode == RunMode::Unattended {
            assert_ne!(git.rev_parse(MAIN_REF)?, merged);
            assert_eq!(undo_rows(&db)?, (1, 0));
            continue;
        }
        assert!(!check.is_some_and(alive));
        assert_eq!(git.rev_parse(MAIN_REF)?, merged);
        assert_eq!(undo_rows(&db)?, (0, 0));
        let why = recorded(&db)?.ok_or("no event")?;
        assert_eq!(why["reason"], "undo refused: stopped while its checks ran");
    }
    Ok(())
}

#[test]
fn a_screen_lost_during_a_wait_ends_the_checks_of_an_undo() -> Test {
    let tmp = tempfile::tempdir()?;
    let (paths, mut db) = startable(tmp.path())?;
    let (git, merged) = merged_goal(&paths, &mut db)?;
    let clock = StepClock(Cell::new(100.0));
    let mut measure = roomy;
    let ran = tmp.path().join("pid");
    endless(&mut db, &ran);
    let mut resident = resident_at(&paths, &clock, &mut measure)?;
    let ttl = Duration::from_millis(200);
    serve(&mut resident, Board::new().with_lease_ttl(ttl))?;
    resident.sync_lease_state(LeaseState::Held)?;
    let answer = confirmed(&mut resident, "undo", undo_goal())?;
    assert_eq!(answer.status, ActionStatus::Accepted, "{answer:?}");
    let check = pid(&ran)?;
    let board = resident.board().ok_or("no screens")?;
    board.take_lease().map_err(|e| format!("{e:?}"))?;
    let waited = Instant::now();
    resident.wait(HELD);
    assert!(waited.elapsed() < AT_ONCE);
    assert!(!alive(check));
    assert_eq!(git.rev_parse(MAIN_REF)?, merged);
    let why = recorded(&db)?.ok_or("no event")?;
    assert_eq!(why["reason"], "undo refused: stopped while its checks ran");
    Ok(())
}

/// The revert is on main by then, so this is no refusal: the screens hear that it is done and
/// that the branch is behind, and once the branch has followed, that it was taken back there.
#[test]
fn an_undo_whose_landed_branch_follows_later_is_told_as_done() -> Test {
    let tmp = tempfile::tempdir()?;
    let (paths, mut db) = startable(tmp.path())?;
    // Outside the state root, where an undo refuses a source.
    let outside = tempfile::tempdir()?;
    let src = outside.path().canonicalize()?.join("source");
    let (git, merged, branch_lock) = landed_goal(&paths, &mut db, &src)?;
    let clock = StepClock(Cell::new(100.0));
    let mut measure = roomy;
    let mut resident = resident_at(&paths, &clock, &mut measure)?;
    let gate = Gate::default();
    serve(&mut resident, gate.board())?;
    let seq = shown(&resident)?.seq;
    let answer = confirmed(&mut resident, "undo", undo_goal())?;
    assert_eq!(answer.status, ActionStatus::Accepted, "{answer:?}");
    gate.open();
    wait_until(&mut resident, |_| Ok(goal(&db)?.0 == "active"))?;

    assert_ne!(git.rev_parse(MAIN_REF)?, merged);
    assert_eq!(undo_rows(&db)?, (1, 1));
    let revert: String = db.query_row(
        "SELECT id FROM merges WHERE revert_of IS NOT NULL",
        [],
        |r| r.get(0),
    )?;
    let told = |resident: &_| ends(resident, seq);
    assert_eq!(told(&resident)?, [(revert.clone(), "done".to_owned())]);
    let line = |resident: &_| -> Test<_> { Ok(refusal(resident)?.map(|b| b.message.key)) };
    assert_eq!(line(&resident)?, Some(MessageKey::UndoLandingBehind));
    // The event log says what is still missing.
    let why = recorded(&db)?.ok_or("no event")?;
    let why = why["reason"].as_str().unwrap_or_default().to_owned();
    assert!(
        why.starts_with("undo done, its landed branch not yet: "),
        "{why}"
    );

    fs::remove_file(branch_lock)?;
    let mut judge = Nothing::default();
    resident.step(&mut judge)?;
    assert_eq!(undo_rows(&db)?, (1, 0));
    assert_eq!(told(&resident)?, [(revert, "done".to_owned())]);
    let followed = Some(MessageKey::BriefLandingRevertedBranch);
    assert_eq!(line(&resident)?, followed);
    Ok(())
}

fn unhold_row(resident: &Resident<'_, Seats>, card: &str) -> Test<(usize, TodoItem)> {
    let id = format!("unhold:{card}");
    let rows = shown(resident)?.todo.decide_now;
    let mut rows = rows.into_iter().enumerate();
    Ok(rows.find(|(_, row)| row.item_id == id).ok_or(id)?)
}

/// A hold is as old as it was after a fix of it was refused. What changes is its row, which
/// says why: a screen that waits for the accepted fix goes on when its page changes, the
/// second time as well as the first.
#[test]
fn a_refused_manual_fix_tells_why_and_leaves_the_hold_as_old_as_it_was() -> Test {
    let tmp = tempfile::tempdir()?;
    let (paths, mut db) = startable(tmp.path())?;
    let git = runtime::registered(&paths, &db, "R1")?;
    commit_main(&git, "t.txt", "before\n")?;
    card(&mut db, "C00005", "ready", 3.0)?;
    for (id, since) in [("C00002", 50.0), ("C00005", 60.0)] {
        db.execute(
            "UPDATE cards SET spec = json_set(spec, '$.owns_paths', json('[\"t.txt\"]')), \
             state = 'held', hold_kind = 'blocked', updated_at = ?2 WHERE id = ?1",
            (id, since),
        )?;
    }
    smoke_profile(&mut db, "exit 1");
    let clock = StepClock(Cell::new(100.0));
    let mut measure = roomy;
    let mut resident = resident_at(&paths, &clock, &mut measure)?;
    serve(&mut resident, Board::new())?;
    let card_id = || "C00002".to_owned();
    let open = ActionParams::HoldOpenWorkspace { card_id: card_id() };
    let opened = act(&mut resident, "open", open)?;
    let Some(ActionResult::WorkspacePath { path, .. }) = opened.result else {
        return Err(format!("{opened:?}").into());
    };
    fs::write(Path::new(&path).join("t.txt"), "by hand\n")?;
    let (at, before) = unhold_row(&resident, "C00002")?;
    assert_eq!((at, before.created_at, &before.detail), (0, 50.0, &None));

    clock.0.set(1000.0);
    let mut version = before.version;
    for n in [1, 2] {
        let done = ActionParams::HoldWorkspaceDone {
            card_id: card_id(),
            note: None,
        };
        let answer = confirmed(&mut resident, &format!("done-{n}"), done)?;
        assert_eq!(answer.status, ActionStatus::Accepted, "{answer:?}");
        assert_eq!(banner(&resident, "hold:C00002")?, None);
        // Nothing of the page changes before the checks have ended.
        assert_eq!(unhold_row(&resident, "C00002")?.1.version, version);
        wait_until(&mut resident, |r| Ok(banner(r, "hold:C00002")?.is_some()))?;
        let (at, row) = unhold_row(&resident, "C00002")?;
        assert_eq!((at, row.created_at), (0, 50.0));
        assert!(row.version > version);
        version = row.version;
        let detail = row.detail.ok_or("no reason")?;
        assert_eq!(detail.text, format!("manual_fix#{n}:check_failed:smoke"));
        let cards = shown(&resident)?.cards;
        let held = cards.iter().find(|c| c.card_id == "C00002").ok_or("card")?;
        assert_eq!(held.hold.as_ref().ok_or("no hold")?.since, 50.0);
        assert_eq!(held.activity.as_ref().ok_or("no reason")?.at, 50.0);
    }
    // Passed, but the folder on record is no longer the one that was handed in: nothing that
    // has to do with `main`.
    smoke_profile(&mut db, "printf '{\"ok\":true}\\n'");
    let done = ActionParams::HoldWorkspaceDone {
        card_id: card_id(),
        note: None,
    };
    let answer = confirmed(&mut resident, "done-3", done)?;
    assert_eq!(answer.status, ActionStatus::Accepted, "{answer:?}");
    let key = crate::hold_actions::workspace_kv_key("C00002");
    let mut open = read::kv_get(&db, &key)?.ok_or("no folder")?;
    open["opened_at"] = serde_json::json!(999.0);
    orch_store::write(&mut db, |tx| kv_set(tx, &key, &open, 1000.0))?;
    wait_until(&mut resident, |r| Ok(banner(r, "hold:C00002")?.is_some()))?;
    let told = banner(&resident, "hold:C00002")?.ok_or("no banner")?;
    assert_eq!(told.message.key, MessageKey::ErrorConflict);
    // A summary of what happened since 900 has no new hold in it.
    let away = crate::uxview::briefing::generate_away_briefing(&mut db, 900.0, 0.7, 1001.0)?;
    assert_eq!(away, None);

    // Settled in another way, the card has no refusal left to tell.
    let skip = ActionParams::HoldSkipCard { card_id: card_id() };
    let skipped = confirmed(&mut resident, "skip", skip)?;
    assert_eq!(skipped.status, ActionStatus::Done, "{skipped:?}");
    assert_eq!(banner(&resident, "hold:C00002")?, None);
    Ok(())
}

/// The reason belongs to the hold it was told in: a card held again later starts without it.
#[test]
fn a_new_hold_does_not_show_why_an_earlier_fix_was_refused() -> Test {
    let tmp = tempfile::tempdir()?;
    let (paths, mut db) = startable(tmp.path())?;
    let held = |db: &Connection, at: f64| -> Test {
        db.execute(
            "UPDATE cards SET state = 'held', hold_kind = 'blocked', updated_at = ?1 \
             WHERE id = 'C00002'",
            [at],
        )?;
        Ok(())
    };
    held(&db, 50.0)?;
    orch_store::write(&mut db, |tx| {
        let refused = serde_json::json!({"n": 1, "why": "check_failed:smoke", "at": 70.0});
        let open = serde_json::json!({"path": "/w", "completed_at": null, "refused": refused});
        kv_set(
            tx,
            &crate::hold_actions::workspace_kv_key("C00002"),
            &open,
            70.0,
        )
    })?;
    let clock = StepClock(Cell::new(100.0));
    let mut measure = roomy;
    let mut resident = resident_at(&paths, &clock, &mut measure)?;
    serve(&mut resident, Board::new())?;
    let detail = unhold_row(&resident, "C00002")?.1.detail;
    assert_eq!(
        detail.ok_or("no reason")?.text,
        "manual_fix#1:check_failed:smoke"
    );
    held(&db, 80.0)?;
    resident.publish();
    assert_eq!(unhold_row(&resident, "C00002")?.1.detail, None);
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
        branch: None,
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
        Verdict::new(VerdictValue::Pass, None)
    }
}

impl crate::manager::ports::Checker for Easy {
    fn check(&mut self, _: crate::manager::ports::Check<'_>) -> crate::manager::ports::CheckResult {
        crate::manager::ports::CheckResult::Pass
    }
}

/// Driven through [`Answering`], which is how a merge hears of an undo that came during its
/// recheck.
#[test]
fn a_checked_merge_goes_back_to_the_queue_for_an_undo() -> Test {
    let tmp = tempfile::tempdir()?;
    let (paths, mut db) = startable(tmp.path())?;
    let (git, before) = merged_goal(&paths, &mut db)?;
    // The worker's tree, made as a commit that main then goes back from.
    let mut files = git.ls_tree(&git.tree_of(&before)?)?;
    commit_main(&git, "t.txt", "after\n")?;
    files.extend(git.ls_tree(&git.tree_of(MAIN_REF)?)?);
    let tree = git.write_tree(&files)?;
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

    let gate = Gate::default();
    let board = gate.board().with_state_root(paths.root.clone());
    let (_handler, desk) = Desk::pair_with(paths.stop_request(), epoch_now, board);
    let facts = EngineFacts::new("run", 2.0);
    desk.board()
        .publish(&db, &facts, 2.0)
        .map_err(|e| format!("{e:?}"))?;
    let answer = agreed(
        |id, params| ask(desk.board(), &mut db, &facts, 100.0, id, params),
        "undo",
        undo_goal(),
    )?;
    assert_eq!(answer.status, ActionStatus::Accepted, "{answer:?}");
    let mut pump = Answering {
        desk: &desk,
        facts: &facts,
        underway: &Shared::default(),
        clock: &At,
        running: 0,
        lease: facts.lease,
    };
    assert!(pump.needs_main());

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

    gate.open();
    let since = Instant::now();
    while desk.board().checking() {
        assert!(since.elapsed() < AT_ONCE, "the undo was never settled");
        let pump = engine.pump.as_mut().ok_or("no pump")?;
        pump.serve(engine.conn, Duration::from_millis(5));
    }
    assert!(!engine.pump.as_ref().ok_or("no pump")?.needs_main());
    let undone = git.rev_parse(MAIN_REF)?;
    assert_ne!(undone, before);
    engine.tick()?;
    assert_eq!(row(engine.conn)?, "merged");
    let files = git.ls_tree(&git.tree_of(MAIN_REF)?)?;
    let names: Vec<_> = files.keys().filter_map(|f| f.to_str()).collect();
    assert_eq!(names, ["t.txt"]);
    Ok(())
}
