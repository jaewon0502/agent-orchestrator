//! Exercise the manager's retry and hold decisions against a real store and bare git
//! repository. Every worker, check and verdict must be explicitly scripted.

#[path = "manager/cli.rs"]
pub(crate) mod cli;
#[path = "manager/decisions.rs"]
mod decisions;
#[path = "manager/merge_infra.rs"]
mod merge_infra;
#[path = "manager/oneway.rs"]
mod oneway;
#[path = "../src/test_program.rs"]
mod test_program;
#[path = "manager/worker_once.rs"]
mod worker_once;

use std::collections::VecDeque;

use orch_contract::{CardRow, CardState, GoalPhase, VerdictValue};
use orch_engine::gitops::{Canonical, Git, GitOptions, Run};
use orch_engine::manager::codec::{spec_sha256, spec_to_value};
use orch_engine::manager::ports::{
    Check, CheckResult, Checker, Clock, Judge, ModelWindow, Ports, Review, Verdict, Work,
    WorkResult, Worker, WorkerFailure,
};
use orch_engine::manager::{Engine, Error};
use orch_engine::model::{Acceptance, CardKind, CardSpec, Size, kind_str};
use orch_engine::router::Offering;
use orch_engine::uxview;
use orch_store::{Connection, read, work};
use tempfile::TempDir;

const MAIN: &str = "refs/heads/main";
const CARD: &str = "C00001";
const SIBLING: &str = "C00002";

struct Fixed;

impl Clock for Fixed {
    fn now(&self) -> f64 {
        1234.0
    }
}

#[derive(Default)]
struct Workers {
    results: VecDeque<WorkResult>,
    steps: Vec<(String, String)>,
    seeds: Vec<Option<String>>,
    handoffs: Vec<Option<serde_json::Value>>,
    /// The numbers of the decisions each attempt was told of.
    told: Vec<Vec<String>>,
}

impl Worker for Workers {
    fn run(&mut self, job: Work<'_>) -> WorkResult {
        assert!(job.card.id == CARD || job.card.spec.kind != CardKind::Chore);
        self.steps
            .push((job.offering.model.clone(), job.effort.unwrap().into()));
        self.seeds.push(job.seed_tree.map(str::to_owned));
        self.handoffs.push(job.handoff.cloned());
        self.told.push(numbers(job.decisions));
        self.results.pop_front().expect("unexpected attempt")
    }
}

#[derive(Default)]
struct Checks {
    results: VecDeque<CheckResult>,
    rechecks: Vec<String>,
    /// The numbers of the decisions each check held the change against.
    against: Vec<Vec<String>>,
}

fn numbers(decisions: &[orch_engine::decisions::Decision]) -> Vec<String> {
    decisions.iter().map(|d| d.number.clone()).collect()
}

impl Checker for Checks {
    fn check(&mut self, job: Check<'_>) -> CheckResult {
        self.against.push(numbers(job.decisions));
        if job.recheck {
            self.rechecks.push(job.tree.to_owned());
        } else {
            assert_ne!(job.tree, job.from_tree);
        }
        self.results.pop_front().expect("unexpected check")
    }
}

#[derive(Default)]
struct Judges {
    results: VecDeque<Verdict>,
    concurrent_main: Option<String>,
    /// What each review was told of the goal.
    briefs: Vec<String>,
    /// The numbers of the decisions each review had.
    told: Vec<Vec<String>>,
}

impl Judge for Judges {
    fn judge(&mut self, job: Review<'_>) -> Verdict {
        assert!(!job.diff.is_empty());
        self.briefs.push(job.goal_prompt.to_owned());
        self.told.push(numbers(job.decisions));
        if job.card.id == CARD
            && let Some(commit) = self.concurrent_main.take()
        {
            // Another change landed between the attempt and queueing its PASS.
            job.git.set_ref(MAIN, &commit).unwrap();
        }
        self.results.pop_front().expect("unexpected judgment")
    }
}

fn offering(vendor: &str, model: &str) -> Offering {
    let effort = Some("high");
    Offering {
        id: Offering::make_id("fake", "local", model, effort),
        harness: "fake".into(),
        route: "local".into(),
        model_alias: model.into(),
        model: model.into(),
        effort: effort.map(str::to_owned),
        model_vendor: vendor.into(),
        limit_owner: vendor.into(),
    }
}

fn chore(id: &str) -> CardSpec {
    let mut spec = CardSpec::new(id, CardKind::Chore, "Update notes", "Write notes");
    spec.owns_paths.push("notes.txt".into());
    if id == SIBLING {
        spec.depends_on.push(CARD.into());
    }
    spec
}

fn seed(conn: &mut Connection, repo: &str, cards: &[(&str, CardSpec)]) {
    orch_store::write(conn, |tx| {
        let now = Fixed.now();
        work::insert_repo(
            tx,
            &work::RepoRow {
                id: "R1".into(),
                source_path: "source".into(),
                canonical_path: repo.into(),
                default_branch: "main".into(),
                remote_url: None,
                public: None,
            },
            now,
        )?;
        work::insert_goal(
            tx,
            &work::NewGoal {
                id: "G1",
                repo_id: "R1",
                prompt: "Document the work",
                state: "active",
                milestone: None,
                allowed_effects: &["SE0".into(), "SE1".into()],
                created_at: None,
            },
            now,
        )?;
        let paths: Vec<_> = cards
            .iter()
            .flat_map(|(_, c)| c.owns_paths.clone())
            .collect();
        work::insert_lineage(tx, "L1", "R1", &paths, &[], now)?;
        for (id, spec) in cards {
            work::insert_cards(
                tx,
                &[work::NewCard {
                    id,
                    goal_id: "G1",
                    repo_id: "R1",
                    lineage_id: "L1",
                    slug: &spec.slug,
                    kind: kind_str(spec.kind),
                    spec: &spec_to_value(spec),
                    depends_on: &spec.depends_on,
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
}

fn one_file(git: &Canonical, path: &str, contents: &[u8]) -> String {
    let write = |args: &[&str], data: &[u8]| {
        let result = git
            .run(
                args,
                Run {
                    input: Some(data),
                    ..Run::default()
                },
            )
            .unwrap();
        String::from_utf8(result.stdout).unwrap().trim().to_owned()
    };
    let blob = write(&["hash-object", "-w", "--stdin"], contents);
    write(
        &["mktree"],
        format!("100644 blob {blob}\t{path}\n").as_bytes(),
    )
}

struct Fixture {
    conn: Connection,
    git: Canonical,
    base: String,
    changed: String,
    offerings: Vec<Offering>,
    worker: Workers,
    checker: Checks,
    judge: Judges,
    _dir: TempDir,
}

impl Fixture {
    fn new(siblings: bool) -> Self {
        let mut cards = vec![(CARD, chore(CARD))];
        if siblings {
            cards.push((SIBLING, chore(SIBLING)));
        }
        Self::with_cards(&cards)
    }

    fn with_cards(cards: &[(&str, CardSpec)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("r.git");
        let git = Git::new(&dir.path().join("gitconfig"), GitOptions::default()).unwrap();
        git.run(
            &["init", "--bare", "-q", repo.to_str().unwrap()],
            &Run::default(),
        )
        .unwrap();
        let git = Canonical::new(git, &repo);
        let base = git.write_tree(&Default::default()).unwrap();
        git.set_ref(MAIN, &git.commit_for_tree(&base, None).unwrap())
            .unwrap();
        let changed = one_file(&git, "notes.txt", b"draft\n");
        let mut conn = orch_store::open(dir.path().join("manager.db")).unwrap();
        orch_store::migrate(&mut conn).unwrap();
        seed(&mut conn, repo.to_str().unwrap(), cards);
        Self {
            conn,
            git,
            base,
            changed,
            offerings: vec![
                offering("one", "amber"),
                offering("one", "blue"),
                offering("two", "cyan"),
            ],
            worker: Workers::default(),
            checker: Checks::default(),
            judge: Judges::default(),
            _dir: dir,
        }
    }

    fn engine(&mut self) -> Engine<'_> {
        Engine::new(
            &mut self.conn,
            "R1",
            &self.git,
            &self.offerings,
            Ports {
                worker: &mut self.worker,
                checker: &mut self.checker,
                judge: &mut self.judge,
                clock: &Fixed,
            },
        )
    }

    /// The routes as an applied configuration keeps them.
    fn offerings_on_record(&mut self) {
        for o in &self.offerings {
            self.conn
                .execute(
                    "INSERT INTO offerings(id, harness, route, model_alias, model, effort, \
                     model_vendor, limit_owner, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, 1)",
                    (
                        &o.id,
                        &o.harness,
                        &o.route,
                        &o.model_alias,
                        &o.model,
                        &o.effort,
                        &o.model_vendor,
                        &o.limit_owner,
                    ),
                )
                .unwrap();
        }
    }

    fn success(&self) -> WorkResult {
        WorkResult::Succeeded {
            tree: self.changed.clone(),
            served_model: None,
        }
    }

    fn next_commit(&self, tree: &str) -> String {
        let parent = self.git.rev_parse(MAIN).unwrap();
        self.git.commit_for_tree(tree, Some(&parent)).unwrap()
    }

    fn concurrent_main(&mut self) -> String {
        let commit = self.next_commit(&self.changed);
        self.judge.concurrent_main = Some(commit.clone());
        commit
    }
}

fn run_to_hold(engine: &mut Engine<'_>) -> read::CardHoldRow {
    for _ in 0..12 {
        assert!(
            engine.tick().unwrap(),
            "manager stalled before holding the card"
        );
        if let Some(hold) = read::card_hold(engine.connection(), CARD).unwrap() {
            return hold;
        }
    }
    panic!("expected the manager to hold the card");
}

/// Level and payload of the last event of a kind.
fn event(f: &Fixture, kind: &str) -> (String, serde_json::Value) {
    let sql = "SELECT level, payload FROM events WHERE kind = ? ORDER BY n DESC LIMIT 1";
    let row: (String, String) = f
        .conn
        .query_row(sql, [kind], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap();
    (row.0, serde_json::from_str(&row.1).unwrap())
}

fn blocked(tree: Option<String>) -> WorkResult {
    WorkResult::Blocked {
        tree,
        reason: "needs input".into(),
    }
}

/// An undone card can be skipped while a card that started on it already waits to merge. That
/// card never merges over a skipped one, so it goes to the person like a waiting dependent.
#[test]
fn a_queued_dependent_of_a_skipped_undone_card_is_held_for_a_person() {
    let mut f = Fixture::new(true);
    let mut sibling = chore(SIBLING);
    sibling.depends_on = vec![CARD.into()];
    f.conn
        .execute(
            "UPDATE cards SET spec = ?, state = 'queued' WHERE id = ?",
            (spec_to_value(&sibling).to_string(), SIBLING),
        )
        .unwrap();
    f.conn
        .execute_batch(&format!(
            "UPDATE cards SET state='held', hold_kind='human_undo' WHERE id='{CARD}';
             INSERT INTO merges (id,repo_id,card_id,status,enqueued_at,updated_at)
                 VALUES ('M00001','R1','{SIBLING}','queued',0,0);"
        ))
        .unwrap();
    orch_engine::hold_actions::skip_card(&mut f.conn, CARD, Fixed.now()).unwrap();
    for _ in 0..3 {
        f.engine().tick().unwrap();
    }

    let sibling = read::get_card(&f.conn, SIBLING).unwrap().unwrap();
    assert_eq!(sibling.state, "held");
    assert_eq!(sibling.hold_kind.as_deref(), Some("blocked"));
    let merge = work::get_merge(&f.conn, "M00001").unwrap().unwrap();
    assert_eq!(merge.status, "failed");

    // Had it passed review, its second line is about the change that waits: nothing says
    // that failures hold it, and nothing that it was not judged.
    f.conn
        .execute_batch(&format!(
            "INSERT INTO attempts
                 (id,card_id,lineage_id,role,offering_id,host_id,base_sha,start_tree,started_at)
                 SELECT 'A00001',id,lineage_id,'worker','x','mac','b','t',0
                 FROM cards WHERE id='{SIBLING}';
             INSERT INTO verdicts
                 (id,card_id,attempt_id,head_sha,patch_id,diff_sha256,verifier_offering,
                  diversity,rubric_version,verdict,findings,repro_tests,created_at)
                 VALUES ('V00001','{SIBLING}','A00001','h','p','d','v',
                  'cross_vendor','1','PASS','[]','[]',0);"
        ))
        .unwrap();
    let diagnosis =
        orch_engine::uxview::diagnosis::load_diagnosis(&f.conn, SIBLING, None, None, vec![])
            .unwrap()
            .unwrap();
    assert_eq!(
        diagnosis.summary.1.key,
        orch_contract::MessageKey::DiagnosisDiffLines
    );
}

/// Tests ride to main with their build. When the person skips the only build, its pinned test
/// card ends with it, and the goal finishes. A card that waited for the pin goes on first.
#[test]
fn a_pinned_test_card_ends_when_its_only_build_is_skipped() {
    const OTHER: &str = "C00003";
    let mut test = CardSpec::new(CARD, CardKind::Test, "Test notes", "Write the test");
    test.owns_paths.push("tests/**".into());
    let mut build = CardSpec::new(SIBLING, CardKind::Build, "Notes", "Write the notes");
    build.owns_paths.push("notes.txt".into());
    build.acceptance = Some(Acceptance {
        card: CARD.into(),
        paths: vec!["tests/**".into()],
        test_ids: vec!["test_notes".into()],
    });
    let mut other = chore(OTHER);
    other.depends_on = vec![CARD.into()];
    let mut f = Fixture::with_cards(&[(CARD, test), (SIBLING, build), (OTHER, other)]);
    f.conn
        .execute_batch(&format!(
            "UPDATE cards SET state='pinned', acceptance_ref='refs/orch/acceptance/{CARD}'
                 WHERE id='{CARD}';
             UPDATE cards SET state='held', hold_kind='card_problem'
                 WHERE id IN ('{SIBLING}', '{OTHER}');"
        ))
        .unwrap();
    let states = |f: &Fixture| {
        let card = |id| read::get_card(&f.conn, id).unwrap().unwrap().state;
        let goal = read::get_goal(&f.conn, "G1").unwrap().unwrap();
        (card(CARD), card(OTHER), goal.state)
    };
    orch_engine::hold_actions::skip_card(&mut f.conn, SIBLING, Fixed.now()).unwrap();
    f.engine().tick().unwrap();
    assert_eq!(
        states(&f),
        ("pinned".into(), "held".into(), "active".into())
    );

    let ended = format!("UPDATE cards SET state='merged', hold_kind=NULL WHERE id='{OTHER}'");
    f.conn.execute(&ended, []).unwrap();
    f.engine().tick().unwrap();
    assert_eq!(
        states(&f),
        ("cancelled".into(), "merged".into(), "done".into())
    );
    // Home shows a finished goal and no card left to work on.
    let facts = uxview::EngineFacts::new("run-1", 0.0);
    let mut versions = uxview::TodoVersions::default();
    let home = uxview::snapshot(&f.conn, &facts, Fixed.now(), &mut versions).unwrap();
    assert_eq!(home.goals[0].phase, GoalPhase::Done);
    let ended = |c: &CardRow| matches!(c.state, CardState::Merged | CardState::Cancelled);
    assert!(home.cards.iter().all(ended), "{:?}", home.cards);
}

/// A person can drop a goal by skipping its last card. It is finished then: it gets its
/// briefing, whatever its proofs had shown, and no longer counts as running.
#[test]
fn a_goal_whose_cards_were_all_skipped_is_finished() {
    let mut f = Fixture::new(false);
    let sha = "1".repeat(40);
    let said = r#"{"key":"brief.item.m1_preview","args":{},"text_args":{}}"#;
    f.conn
        .execute_batch(&format!(
            "INSERT INTO phase0_sessions (goal_id, folder_json, updated_at)
                 VALUES ('G1', '{{}}', 0);
             INSERT INTO proof_bundles (id, goal_id, milestone, sha, playbook, created_at)
                 VALUES ('PB1', 'G1', 'M1', '{sha}', 'feature', 1);
             INSERT INTO proof_artifacts
                 (bundle_id, proof_id, kind, title_json, how_json, required, status, sha,
                  created_at)
                 VALUES ('PB1', 'p1', 'cli_transcript', '{said}', '{said}', 1, 'fail', '{sha}', 1);
             UPDATE cards SET state='held', hold_kind='human_undo' WHERE id='{CARD}';"
        ))
        .unwrap();
    f.engine().tick().unwrap();
    let goal = |f: &Fixture| read::get_goal(&f.conn, "G1").unwrap().unwrap().state;
    assert_eq!(goal(&f), "active");

    orch_engine::hold_actions::skip_card(&mut f.conn, CARD, Fixed.now()).unwrap();
    f.engine().tick().unwrap();
    assert_eq!(goal(&f), "done");
    assert_eq!((goal_phase(&f).as_str(), briefings(&f)), ("briefing", 1));
}

#[test]
fn blocked_without_a_change_skips_checks_and_judgment() {
    for same_tree in [false, true] {
        let mut f = Fixture::new(false);
        f.worker
            .results
            .push_back(blocked(same_tree.then(|| f.base.clone())));
        let mut engine = f.engine();
        let hold = run_to_hold(&mut engine);
        assert_eq!(hold.kind.as_deref(), Some("blocked"));
        assert!(hold.facts.is_none());
        assert!(
            work::open_strikes(engine.connection(), "L1")
                .unwrap()
                .is_empty()
        );
        assert_eq!(engine.unhold(CARD, false, None).unwrap(), [CARD]);
    }
}

#[test]
fn blocked_changes_are_checked_then_held_with_their_resume_seed() {
    for (result, checks) in [
        (CheckResult::Pass, "pass"),
        (CheckResult::Fail("red".into()), "fail"),
        (
            CheckResult::CardProblem("bad criteria".into()),
            "card_problem",
        ),
    ] {
        let mut f = Fixture::new(false);
        f.worker.results.extend([
            blocked(Some(f.changed.clone())),
            blocked(None),
            blocked(None),
        ]);
        f.checker.results.push_back(result);
        let mut engine = f.engine();
        let hold = run_to_hold(&mut engine);
        let facts = hold.facts.expect("changed work carries check facts");
        assert_eq!(facts["checks"], checks);
        assert!(!facts["check_report"].as_str().unwrap().is_empty());
        if checks == "fail" {
            assert_eq!(facts["test_ids"], serde_json::json!([]));
        }
        let db = engine.connection();
        assert!(work::open_strikes(db, "L1").unwrap().is_empty());
        assert!(work::latest_verdict_for_card(db, CARD).unwrap().is_none());
        let attempts = read::list_attempts_for_card(db, CARD).unwrap();
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].outcome.as_deref(), Some("succeeded"));
        assert!(!attempts[0].counts_as_failure);
        if checks == "card_problem" {
            assert_eq!(hold.kind.as_deref(), Some("card_problem"));
            assert_eq!(facts["blocked_reason"], "needs input");
            assert!(matches!(
                engine.unhold(CARD, false, None),
                Err(Error::Unchanged)
            ));
            assert!(matches!(
                engine.unhold(CARD, true, None),
                Err(Error::NoteRequired)
            ));
            assert_eq!(
                engine
                    .unhold(CARD, true, Some("retry after review"))
                    .unwrap(),
                [CARD]
            );
        } else {
            assert_eq!(hold.kind.as_deref(), Some("blocked"));
            assert_eq!(engine.unhold(CARD, false, None).unwrap(), [CARD]);
        }
        run_to_hold(&mut engine);
        engine.unhold(CARD, false, None).unwrap();
        run_to_hold(&mut engine);
        assert!(f.checker.results.is_empty());
        assert_eq!(
            f.worker.seeds,
            [None, Some(f.changed.clone()), Some(f.changed)]
        );
    }
}

/// Main moved between the two attempts. That ends the work of the first, unless its card waited
/// for a package (DESIGN.md §25.5 step 5) and it still fits.
#[test]
fn only_work_that_waited_for_a_package_goes_on_on_another_main() {
    for (waited, moved, goes_on) in [
        (false, "other.txt", false),
        (true, "other.txt", true),
        (true, "notes.txt", false),
    ] {
        let mut f = Fixture::new(false);
        let main = f.next_commit(&one_file(&f.git, moved, b"main\n"));
        f.git.set_ref(MAIN, &main).unwrap();
        let mut seed =
            serde_json::json!({"attempt": "A1", "start_tree": f.base, "tree": f.changed});
        if waited {
            seed["waited"] = true.into();
        }
        orch_store::write(&mut f.conn, |tx| {
            orch_store::write::kv_set(tx, &format!("card:{CARD}:resume_seed"), &seed, 1.0)
        })
        .unwrap();
        f.worker.results.push_back(blocked(None));
        assert!(f.engine().tick().unwrap());
        let start = f.worker.seeds[0].as_ref();
        assert_eq!(start.is_some(), goes_on, "{waited} {moved}");
        if let Some(tree) = start {
            let files = f.git.ls_tree(tree).unwrap();
            assert!(files.keys().eq(["notes.txt", "other.txt"]));
        }
    }
}

#[test]
fn a_card_problem_compares_main_trees_not_commit_ids() {
    let mut f = Fixture::new(false);
    f.worker.results.push_back(f.success());
    f.checker
        .results
        .push_back(CheckResult::CardProblem("bad criteria".into()));
    let hold = run_to_hold(&mut f.engine());
    let fp = work::HoldFingerprint::from_value(&hold.fingerprint.unwrap()).unwrap();
    assert_eq!(fp.spec_sha256, spec_sha256(&chore(CARD)));
    assert_eq!(fp.base_tree.as_ref(), Some(&f.base));
    f.git.set_ref(MAIN, &f.next_commit(&f.base)).unwrap();
    assert!(matches!(
        f.engine().unhold("L1", false, None),
        Err(Error::Unchanged)
    ));
    f.git.set_ref(MAIN, &f.next_commit(&f.changed)).unwrap();
    assert_eq!(f.engine().unhold(CARD, false, None).unwrap(), [CARD]);
    assert_eq!(
        read::get_card(&f.conn, CARD).unwrap().unwrap().state,
        "waiting"
    );
}

#[test]
fn worker_check_and_verdict_strikes_escalate_then_hold_the_lineage() {
    let mut f = Fixture::new(true);
    f.worker.results = [
        WorkResult::Failed("task failed".into()),
        f.success(),
        f.success(),
    ]
    .into();
    f.checker.results = [CheckResult::Fail("red".into()), CheckResult::Pass].into();
    f.judge
        .results
        .push_back(Verdict::new(VerdictValue::Fail, Some("cyan-1".into())));
    let cross_vendor = f.offerings[2].id.clone();
    let mut engine = f.engine();
    assert_eq!(run_to_hold(&mut engine).kind.as_deref(), Some("strikes"));
    let db = engine.connection();
    let lineage = read::get_lineage(db, "L1").unwrap().unwrap();
    assert!(lineage.held);
    assert_eq!(lineage.strikes, 3);
    assert_eq!(
        read::card_hold(db, SIBLING)
            .unwrap()
            .unwrap()
            .kind
            .as_deref(),
        Some("strikes")
    );
    let strikes = work::open_strikes(db, "L1").unwrap();
    assert_eq!(strikes.len(), 3);
    let verdict = work::latest_verdict_for_card(db, CARD).unwrap().unwrap();
    assert_eq!(verdict.verdict, "FAIL");
    assert_eq!(verdict.verifier_offering, cross_vendor);
    assert_eq!(verdict.diversity, "cross_vendor");
    assert_eq!(strikes[2].verdict_id.as_ref(), Some(&verdict.id));
    assert_eq!(engine.unhold("L1", false, None).unwrap(), [CARD, SIBLING]);
    assert!(
        work::open_strikes(engine.connection(), "L1")
            .unwrap()
            .is_empty()
    );
    assert!(
        !read::get_lineage(engine.connection(), "L1")
            .unwrap()
            .unwrap()
            .held
    );
    assert_eq!(
        f.worker.steps,
        [
            ("amber".into(), "medium".into()),
            ("amber".into(), "high".into()),
            ("blue".into(), "high".into())
        ]
    );
}

#[test]
fn a_cross_vendor_route_serving_the_build_model_cannot_authorize_a_merge() {
    let mut f = Fixture::new(false);
    f.worker.results.push_back(f.success());
    f.checker.results.push_back(CheckResult::Pass);
    f.judge
        .results
        .push_back(Verdict::new(VerdictValue::Pass, Some("amber-2026".into())));
    let cross_vendor = f.offerings[2].id.clone();
    let mut engine = f.engine();
    for _ in 0..5 {
        engine.tick().unwrap();
        if work::latest_verdict_for_card(engine.connection(), CARD)
            .unwrap()
            .is_some()
        {
            break;
        }
    }
    let db = engine.connection();
    let verdict = work::latest_verdict_for_card(db, CARD).unwrap().unwrap();
    assert_eq!(verdict.verdict, "PASS");
    assert_eq!(verdict.verifier_offering, cross_vendor);
    assert_eq!(verdict.diversity, "same_model_fresh");
    assert_eq!(read::get_card(db, CARD).unwrap().unwrap().state, "judging");
    assert!(work::list_queued_merges(db, "R1").unwrap().is_empty());
    assert!(work::open_strikes(db, "L1").unwrap().is_empty());
    assert_eq!(f.git.tree_of(MAIN).unwrap(), f.base);
}

#[test]
fn a_new_policy_or_rebuilt_check_image_releases_a_card_problem() {
    let mut f = Fixture::new(false);
    // These are applied configuration rows, including the observed id behind a stable tag.
    let apply = |conn: &mut Connection, sql: &str| {
        orch_store::write(conn, |tx| {
            tx.execute_batch(sql)?;
            Ok(())
        })
        .unwrap()
    };
    apply(
        &mut f.conn,
        r#"
        INSERT INTO policy_snapshots(hash, files, applied_at) VALUES ('original', '{}', 1);
        INSERT INTO hosts(id, kind, enabled, config, updated_at)
            VALUES ('local', 'docker_local', 1, '{"r2_image":"checks:latest"}', 1);
        INSERT INTO r2_places(host_id, image_id, updated_at) VALUES ('local', 'first', 1);
    "#,
    );
    for change in [
        "UPDATE r2_places SET image_id = 'rebuilt' WHERE host_id = 'local'",
        "INSERT INTO policy_snapshots(hash, files, applied_at) VALUES ('next', '{}', 2)",
    ] {
        f.worker.results.push_back(f.success());
        f.checker
            .results
            .push_back(CheckResult::CardProblem("bad criteria".into()));
        run_to_hold(&mut f.engine());
        assert!(matches!(
            f.engine().unhold(CARD, false, None),
            Err(Error::Unchanged)
        ));
        apply(&mut f.conn, change);
        assert_eq!(f.engine().unhold(CARD, false, None).unwrap(), [CARD]);
    }
}

fn pass() -> Verdict {
    Verdict::new(VerdictValue::Pass, Some("cyan-1".into()))
}

#[test]
fn an_empty_candidate_already_on_main_needs_a_passing_recheck_to_close() {
    for succeeds in [true, false] {
        let mut f = Fixture::new(false);
        let main = f.concurrent_main();
        f.judge.results.push_back(pass());
        f.worker.results.push_back(f.success());
        f.checker.results.push_back(CheckResult::Pass);
        if succeeds {
            // Closing without a commit still answers the card's earlier strike (DN-30).
            f.worker
                .results
                .push_front(WorkResult::Failed("first attempt".into()));
            f.checker.results.push_back(CheckResult::Pass);
            let mut engine = f.engine();
            for _ in 0..8 {
                if !engine.tick().unwrap() {
                    break;
                }
            }
            let db = engine.connection();
            assert_eq!(read::get_card(db, CARD).unwrap().unwrap().state, "merged");
            assert_eq!(work::get_merge(db, "M1").unwrap().unwrap().status, "merged");
            let event = read::list_events(db, None, None, 100)
                .unwrap()
                .into_iter()
                .find(|e| e.kind == "merged" && e.subject_ids["card"] == CARD)
                .expect("merged event");
            assert_eq!(event.payload["already_in_main"], true);
            assert_eq!(event.payload["commit"], main);
        } else {
            f.checker
                .results
                .push_back(CheckResult::Fail("main is red".into()));
            let hold = run_to_hold(&mut f.engine());
            assert_eq!(hold.kind.as_deref(), Some("card_problem"));
            assert_eq!(
                work::get_merge(&f.conn, "M1").unwrap().unwrap().status,
                "failed"
            );
        }
        assert_eq!(f.checker.rechecks, [f.changed]);
        assert_eq!(f.git.rev_parse(MAIN).unwrap(), main);
        assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
    }
}

#[test]
fn an_empty_patch_that_would_land_only_acceptance_files_is_held_without_rechecking() {
    let mut test = CardSpec::new("tests", CardKind::Test, "Test notes", "Add a red test");
    test.owns_paths.push("test_notes.py".into());
    let mut build = CardSpec::new("build", CardKind::Build, "Notes", "Write notes");
    build.owns_paths.push("notes.txt".into());
    build.acceptance = Some(Acceptance {
        card: SIBLING.into(),
        paths: test.owns_paths.clone(),
        test_ids: vec!["test_notes".into()],
    });
    let mut f = Fixture::with_cards(&[(SIBLING, test), (CARD, build)]);
    // The competing commit has notes.txt. The build has both notes.txt and its pinned test.
    let main = f.concurrent_main();
    let tests = one_file(
        &f.git,
        "test_notes.py",
        b"def test_notes():\n    assert open('notes.txt').read().strip() == 'draft'\n",
    );
    let both = f
        .git
        .overlay(&f.changed, &tests, &["test_notes.py"])
        .unwrap();
    f.worker.results = [tests.clone(), both]
        .map(|tree| WorkResult::Succeeded {
            tree,
            served_model: None,
        })
        .into();
    f.checker.results = [CheckResult::Pass, CheckResult::Pass].into();
    f.judge.results = [pass(), pass()].into();
    let hold = run_to_hold(&mut f.engine());
    assert_eq!(hold.kind.as_deref(), Some("card_problem"));
    assert_eq!(
        work::get_merge(&f.conn, "M1").unwrap().unwrap().status,
        "failed"
    );
    assert_eq!(
        read::list_attempts_for_card(&f.conn, CARD).unwrap()[0].start_tree,
        tests
    );
    assert!(f.checker.rechecks.is_empty());
    assert_eq!(f.git.rev_parse(MAIN).unwrap(), main);
    assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
    let fp = work::HoldFingerprint::from_value(&hold.fingerprint.unwrap()).unwrap();
    let pinned = read::get_card(&f.conn, SIBLING).unwrap().unwrap();
    assert!(pinned.acceptance_ref.is_some());
    assert_eq!(fp.acceptance_ref, pinned.acceptance_ref);
}

struct Manual(std::cell::Cell<f64>);

impl Clock for Manual {
    fn now(&self) -> f64 {
        self.0.get()
    }
}

impl Fixture {
    fn timed<'a>(&'a mut self, clock: &'a Manual) -> Engine<'a> {
        Engine::new(
            &mut self.conn,
            "R1",
            &self.git,
            &self.offerings,
            Ports {
                worker: &mut self.worker,
                checker: &mut self.checker,
                judge: &mut self.judge,
                clock,
            },
        )
    }
}

#[test]
fn worker_infra_backs_off_across_restarts_then_holds_only_the_card() {
    let mut f = Fixture::new(true);
    let clock = Manual(std::cell::Cell::new(0.0));
    f.worker.results = (0..5)
        .map(|_| WorkResult::Infra(WorkerFailure::Transient))
        .collect();
    for now in [0., 30., 90., 210., 450.] {
        clock.0.set(now);
        assert!(f.timed(&clock).tick().unwrap());
        assert!(!f.timed(&clock).tick().unwrap());
    }
    let hold = read::card_hold(&f.conn, CARD).unwrap().unwrap();
    assert_eq!(hold.kind.as_deref(), Some("infra"));
    assert_eq!(f.state(SIBLING), "waiting");
    assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
    assert!(work::get_card_retry(&f.conn, CARD).unwrap().is_none());
    assert_ne!(f.worker.steps[0].0, f.worker.steps[1].0);
    assert_eq!(f.timed(&clock).unhold(CARD, false, None).unwrap(), [CARD]);
    f.worker
        .results
        .push_back(WorkResult::Infra(WorkerFailure::Snapshot));
    assert!(f.timed(&clock).tick().unwrap());
    let retry = work::get_card_retry(&f.conn, CARD).unwrap().unwrap();
    assert_eq!(retry.not_before, 480.);
    assert!(retry.avoid.is_empty());
}

#[test]
fn worker_timeout_is_uncounted_and_tries_another_offering_after_backoff() {
    let mut f = Fixture::new(false);
    let clock = Manual(std::cell::Cell::new(10.0));
    f.worker.results = [WorkResult::Infra(WorkerFailure::Timeout), blocked(None)].into();
    assert!(f.timed(&clock).tick().unwrap());
    let a = read::get_attempt(&f.conn, "A1").unwrap().unwrap();
    assert_eq!(a.outcome.as_deref(), Some("timeout_infra"));
    assert!(!a.counts_as_failure);
    assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
    clock.0.set(39.);
    assert!(!f.timed(&clock).tick().unwrap());
    clock.0.set(40.);
    assert!(f.timed(&clock).tick().unwrap());
    assert_ne!(f.worker.steps[0].0, f.worker.steps[1].0);
}

#[test]
fn agy_429_retry_counts_earlier_workers_across_restarts_and_changes_vendor() {
    let mut f = Fixture::new(true);
    for o in &mut f.offerings[..2] {
        o.harness = "agy".into();
        o.route = "google_plan".into();
        o.id = Offering::make_id(&o.harness, &o.route, &o.model, Some("high"));
    }
    f.worker.results = [
        WorkResult::Infra(WorkerFailure::AgyQuotaLeft),
        WorkResult::Infra(WorkerFailure::AgyQuotaLeft),
        blocked(None),
    ]
    .into();
    let clock = Manual(std::cell::Cell::new(0.0));
    assert!(f.timed(&clock).tick().unwrap());
    let first = read::get_attempt(&f.conn, "A1").unwrap().unwrap();
    assert_eq!(first.outcome.as_deref(), Some("transient"));
    assert_eq!(first.agy_429_quota_left, Some(true));
    assert!(!first.counts_as_failure);
    assert!(!f.timed(&clock).tick().unwrap());
    clock.0.set(30.);
    assert!(f.timed(&clock).tick().unwrap());
    let second = read::get_attempt(&f.conn, "A2").unwrap().unwrap();
    assert_eq!(second.outcome.as_deref(), Some("policy_block"));
    assert_eq!(second.agy_429_quota_left, Some(true));
    assert!(!second.counts_as_failure);
    assert_eq!(
        work::agy_429_quota_left_count(&f.conn, CARD, Some("A2")).unwrap(),
        1
    );
    assert_eq!(
        work::agy_429_quota_left_count(&f.conn, SIBLING, None).unwrap(),
        0
    );
    let retry = work::get_card_retry(&f.conn, CARD).unwrap().unwrap();
    assert!(retry.blocked_vendors.contains("one"));
    assert!(retry.not_before <= clock.now());
    assert!(f.timed(&clock).tick().unwrap());
    assert_eq!(f.worker.steps[2].0, "cyan");
    assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
}

#[test]
fn content_refusals_without_another_vendor_hold_only_the_card() {
    for refusal in [WorkerFailure::PolicyBlock, WorkerFailure::AgyQuotaLeft] {
        let mut f = Fixture::new(true);
        f.offerings.truncate(2);
        let earlier = refusal == WorkerFailure::AgyQuotaLeft;
        if earlier {
            orch_store::write(&mut f.conn, |tx| {
                work::record_judge_agy_429(
                    tx,
                    CARD,
                    "A0",
                    Some("candidate"),
                    "critic",
                    "transient",
                    1.,
                )
            })
            .unwrap();
        }
        f.worker.results.push_back(WorkResult::Infra(refusal));
        assert!(f.engine().tick().unwrap());
        let attempt = read::get_attempt(&f.conn, "A1").unwrap().unwrap();
        assert_eq!(attempt.outcome.as_deref(), Some("policy_block"));
        assert_eq!(attempt.agy_429_quota_left, earlier.then_some(true));
        assert_eq!(
            work::agy_429_quota_left_count(&f.conn, CARD, None).unwrap(),
            if earlier { 2 } else { 0 }
        );
        let hold = read::card_hold(&f.conn, CARD).unwrap().unwrap();
        assert_eq!(hold.kind.as_deref(), Some("infra"));
        assert_eq!(f.state(SIBLING), "waiting");
        assert!(work::get_card_retry(&f.conn, CARD).unwrap().is_none());
        assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
    }
}

fn model_limit(window: &str) -> WorkerFailure {
    WorkerFailure::ModelLimit(ModelWindow::new(window).unwrap(), None)
}

/// Another vendor is there, but the person picked this one: the choice goes back to them.
#[test]
fn a_content_refusal_of_the_picked_route_holds_the_card() {
    let mut f = Fixture::new(false);
    let picked = &f.offerings[0].id;
    f.conn
        .execute(
            "UPDATE cards SET pinned_offering = ?1 WHERE id = ?2",
            [picked.as_str(), CARD],
        )
        .unwrap();
    let refused = WorkResult::Infra(WorkerFailure::PolicyBlock);
    f.worker.results.push_back(refused);
    assert!(f.engine().tick().unwrap());
    let hold = read::card_hold(&f.conn, CARD).unwrap().unwrap();
    assert_eq!(hold.kind.as_deref(), Some("infra"));
}

#[test]
fn worker_login_and_quota_errors_change_routes_without_delaying_the_card() {
    for (failure, outcome, next_model) in [
        (WorkerFailure::LoginRequired, "auth_invalid", "blue"),
        (WorkerFailure::ModelUnavailable, "model_unavailable", "blue"),
        (WorkerFailure::BillingBlocked, "billing_blocked", "cyan"),
        (WorkerFailure::LimitReached, "quota_exhausted", "cyan"),
        // One model's own window leaves the account's other models on (§4.4). A window that
        // does not name the model it stopped is the whole account's.
        (model_limit("seven_day_amber"), "quota_exhausted", "blue"),
        (model_limit("seven_day_green"), "quota_exhausted", "cyan"),
    ] {
        let mut f = Fixture::new(false);
        f.worker.results = [WorkResult::Infra(failure), blocked(None)].into();
        assert!(f.engine().tick().unwrap());
        let a = read::get_attempt(&f.conn, "A1").unwrap().unwrap();
        assert_eq!(a.outcome.as_deref(), Some(outcome));
        assert!(!a.counts_as_failure);
        assert_eq!(f.state(CARD), "ready");
        assert!(work::get_card_retry(&f.conn, CARD).unwrap().is_none());
        assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
        assert!(f.engine().tick().unwrap());
        assert_eq!(f.worker.steps[1].0, next_model);
    }
}

/// §5: a third card in a row that fails for the infrastructure rests the whole route, so the
/// card moves to another account instead of the next model of the same one.
#[test]
fn infra_failures_on_several_cards_move_work_to_another_route() {
    let mut f = Fixture::new(false);
    f.offerings_on_record();
    let first = f.offerings[0].id.clone();
    orch_store::write(&mut f.conn, |tx| {
        for card in ["C00007", "C00008"] {
            assert_eq!(
                orch_store::routes::infra_failed(tx, &first, card, 1.)?,
                None
            );
        }
        Ok(())
    })
    .unwrap();
    f.worker.results = [
        WorkResult::Infra(WorkerFailure::Transient),
        WorkResult::Infra(WorkerFailure::Transient),
        blocked(None),
    ]
    .into();
    let clock = Manual(std::cell::Cell::new(100.0));
    assert!(f.timed(&clock).tick().unwrap());
    let rested: String = f
        .conn
        .query_row(
            "SELECT json_extract(subject_ids, '$.offering') || ' ' || \
             json_extract(payload, '$.until') FROM events WHERE kind = 'offering_disabled'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(rested, format!("{first} 1900.0"));
    clock.0.set(130.);
    assert!(f.timed(&clock).tick().unwrap());
    // After the rest the same account gets one more try, and work it ends clears the streak.
    clock.0.set(1900.);
    assert!(f.timed(&clock).tick().unwrap());
    let models: Vec<_> = f.worker.steps.iter().map(|s| s.0.as_str()).collect();
    assert_eq!(models, ["amber", "cyan", "blue"]);
    let left: i64 = f
        .conn
        .query_row(
            "SELECT COUNT(*) FROM kv WHERE key = 'infra_breaker:fake:local:one'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(left, 0);
}

/// §4.4: a third card in a row whose content the provider refuses switches the offering off
/// for every card and says so; the suspicion before it does not count against the route.
#[test]
fn an_offering_that_refuses_the_content_of_every_card_is_switched_off() {
    let mut f = Fixture::new(false);
    f.offerings_on_record();
    let first = f.offerings[0].id.clone();
    let refuse = |conn: &mut Connection, card: &str| {
        orch_store::write(conn, |tx| {
            orch_store::routes::content_refused(tx, &first, card, "refused", 1.)
        })
        .unwrap()
    };
    // An attempt that got through ends the streak.
    assert!(!refuse(&mut f.conn, "C00007"));
    assert!(!refuse(&mut f.conn, "C00008"));
    orch_store::write(&mut f.conn, |tx| orch_store::routes::worked(tx, &first)).unwrap();
    assert!(!refuse(&mut f.conn, "C00008"));
    assert!(!refuse(&mut f.conn, "C00008"));
    assert!(!refuse(&mut f.conn, "C00009"));
    f.worker.results = [WorkResult::Infra(WorkerFailure::PolicyBlock)].into();
    assert!(f.engine().tick().unwrap());
    let off = orch_store::routes::unavailable(&f.conn, Fixed.now()).unwrap();
    assert_eq!(off.disabled, [first.clone()].into());
    assert!(off.next_try().is_none());
    let told: (String, String) = f
        .conn
        .query_row(
            "SELECT level, json_extract(subject_ids, '$.offering') FROM events \
             WHERE kind = 'offering_disabled'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(told, ("high".into(), first));
}

#[test]
fn only_repeated_drift_backs_off_the_card() {
    let mut f = Fixture::new(false);
    f.offerings[2].harness = "other".into();
    f.offerings[2].id = Offering::make_id("other", "local", "cyan", Some("high"));
    f.worker.results = [
        WorkResult::Infra(WorkerFailure::Drift),
        WorkResult::Infra(WorkerFailure::Drift),
    ]
    .into();
    assert!(f.engine().tick().unwrap());
    assert!(work::get_card_retry(&f.conn, CARD).unwrap().is_none());
    assert!(f.engine().tick().unwrap());
    assert_eq!(f.worker.steps[1].0, "cyan");
    let retry = work::get_card_retry(&f.conn, CARD).unwrap().unwrap();
    assert_eq!(retry.not_before, Fixed.now() + 30.);
    assert!(retry.avoid.contains(&f.offerings[2].id));
    assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
}

#[test]
fn interrupted_infra_mark_is_superseded_without_replaying_retry_side_effects() {
    let mut f = Fixture::new(false);
    f.interrupt_finish(WorkResult::Infra(WorkerFailure::Transient));
    assert!(f.engine().recover().unwrap());
    assert_eq!(f.recovered_attempt().outcome.as_deref(), Some("superseded"));
    assert_eq!(f.state(CARD), "ready");
    assert!(work::get_card_retry(&f.conn, CARD).unwrap().is_none());
    assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
}

#[test]
fn blocked_infra_retries_the_same_snapshot_then_holds_without_a_strike() {
    let mut f = Fixture::new(false);
    f.worker.results.push_back(blocked(Some(f.changed.clone())));
    f.checker.results =
        std::iter::repeat_n(CheckResult::Infra("place unavailable".into()), 5).collect();
    let clock = Manual(std::cell::Cell::new(0.0));
    let mut e = f.timed(&clock);
    for now in [0., 30., 90., 210., 450.] {
        clock.0.set(now);
        assert!(e.tick().unwrap());
        assert!(!e.tick().unwrap());
    }
    let h = read::card_hold(e.connection(), CARD).unwrap().unwrap();
    assert_eq!(h.kind.as_deref(), Some("blocked"));
    assert_eq!(h.facts.unwrap()["checks"], "infra");
    assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
    assert_eq!(f.worker.steps.len(), 1);
    assert!(f.checker.results.is_empty());
}

#[test]
fn a_changed_context_gets_a_fresh_verdict_on_the_candidate() {
    let mut spec = chore(CARD);
    spec.context_files = vec!["context.txt".into()];
    let mut f = Fixture::with_cards(&[(CARD, spec)]);
    let base = one_file(&f.git, "context.txt", b"v1\n");
    f.git.set_ref(MAIN, &f.next_commit(&base)).unwrap();
    f.changed = f.git.overlay(&base, &f.changed, &["notes.txt"]).unwrap();
    let moved = one_file(&f.git, "context.txt", b"v2\n");
    let new_main = f.next_commit(&moved);
    f.judge.concurrent_main = Some(new_main.clone());
    f.worker.results.push_back(f.success());
    f.judge.results = [pass(), pass()].into();
    f.checker.results = [CheckResult::Pass, CheckResult::Pass].into();
    let mut e = f.engine();
    for _ in 0..8 {
        if !e.tick().unwrap() {
            break;
        }
    }
    let db = e.connection();
    assert_eq!(
        work::get_merge(db, "M1")
            .unwrap()
            .unwrap()
            .reason
            .as_deref(),
        Some("fresh_context")
    );
    assert_eq!(work::get_merge(db, "M2").unwrap().unwrap().status, "merged");
    let fresh = work::get_verdict(db, "V2").unwrap().unwrap();
    assert_eq!(
        f.git.rev_parse(&format!("{}^", fresh.head_sha)).unwrap(),
        new_main
    );
    assert_eq!(
        f.git.tree_of(&fresh.head_sha).unwrap(),
        f.git.tree_of(MAIN).unwrap()
    );
    assert_eq!(f.worker.steps.len(), 1);
    assert_eq!(f.checker.rechecks.len(), 1);
}

#[test]
fn a_failed_recheck_before_merge_reaches_the_next_worker() {
    let mut f = Fixture::new(false);
    let moved = one_file(&f.git, "other.txt", b"v1\n");
    f.judge.concurrent_main = Some(f.next_commit(&moved));
    f.worker.results.push_back(f.success());
    f.worker.results.push_back(blocked(None));
    f.judge.results = [pass()].into();
    f.checker.results = [
        CheckResult::Pass,
        CheckResult::Fail("red after the merge".into()),
    ]
    .into();
    let mut e = f.engine();
    for _ in 0..8 {
        if !e.tick().unwrap() {
            break;
        }
    }
    drop(e);
    assert_eq!(f.checker.rechecks.len(), 1);
    let handoff = f.worker.handoffs[1].as_ref().expect("a handoff");
    let check = &handoff["checks"][0];
    assert_eq!(check["at"], "recheck before merge", "{handoff}");
    assert_eq!(check["cause"], "implementation");
    assert_eq!(check["detail"], "red after the merge");
    assert_eq!(handoff["check_report"], "red after the merge");
}

#[test]
fn stale_main_lock_pauses_only_merges_and_retries_after_a_probe() {
    let mut f = Fixture::new(false);
    let lock = f.git.path.join("refs/heads/main.lock");
    f.worker.results.push_back(f.success());
    f.judge.results.push_back(pass());
    f.checker.results = [CheckResult::Pass, CheckResult::Pass, CheckResult::Pass].into();
    let clock = Manual(std::cell::Cell::new(10.0));
    let mut e = f.timed(&clock);
    assert!(e.tick().unwrap());
    std::fs::write(&lock, b"").unwrap();
    assert!(e.tick().unwrap());
    assert_eq!(
        work::get_merge(e.connection(), "M1")
            .unwrap()
            .unwrap()
            .status,
        "queued"
    );
    assert_eq!(
        read::kv_get(e.connection(), "card:C00001:infra_streak")
            .unwrap()
            .unwrap(),
        0
    );
    clock.0.set(40.0);
    assert!(!e.tick().unwrap());
    std::fs::remove_file(lock).unwrap();
    assert!(!e.tick().unwrap());
    clock.0.set(70.0);
    assert!(e.tick().unwrap());
    assert_eq!(
        work::get_merge(e.connection(), "M1")
            .unwrap()
            .unwrap()
            .status,
        "merged"
    );
    assert_eq!(f.checker.rechecks.len(), 2);
    assert_eq!(f.worker.steps.len(), 1);
}

#[test]
fn a_pin_retry_does_not_repeat_a_recorded_judgment() {
    let mut test = CardSpec::new("test", CardKind::Test, "Tests", "Add tests");
    test.owns_paths = vec!["test_notes.py".into()];
    let mut f = Fixture::with_cards(&[(CARD, test)]);
    f.changed = one_file(&f.git, "test_notes.py", b"def test_notes(): assert False\n");
    let lock = f.git.path.join("refs/orch/acceptance/C00001.lock");
    std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
    std::fs::write(&lock, b"").unwrap();
    f.worker.results.push_back(f.success());
    f.judge.results.push_back(pass());
    f.checker.results.push_back(CheckResult::Pass);
    {
        let mut e = f.engine();
        assert!(e.tick().unwrap());
        assert!(e.tick().unwrap());
        assert_eq!(
            read::get_card(e.connection(), CARD).unwrap().unwrap().state,
            "judging"
        );
    }
    std::fs::remove_file(lock).unwrap();
    // Pin the recorded PASS even if the builder route is no longer configured.
    f.offerings.clear();
    assert!(f.engine().tick().unwrap());
    assert_eq!(
        read::get_card(&f.conn, CARD).unwrap().unwrap().state,
        "pinned"
    );
    assert!(work::get_verdict(&f.conn, "V2").unwrap().is_none());
}

impl Fixture {
    // DN-15: let the actual worker finish, then abort only the transaction closing
    // the attempt. Reopening drops the temporary trigger and all in-memory state.
    fn interrupt_finish(&mut self, result: WorkResult) {
        self.conn
            .execute_batch(
                "CREATE TEMP TRIGGER interrupt_finish BEFORE UPDATE OF ended_at ON attempts
                 WHEN NEW.ended_at IS NOT NULL
                 BEGIN SELECT RAISE(ABORT, 'interrupted finish'); END;",
            )
            .unwrap();
        self.worker.results.push_back(result);
        let error = self.engine().tick().unwrap_err();
        assert!(error.to_string().contains("interrupted finish"), "{error}");
        self.conn = orch_store::open(self._dir.path().join("manager.db")).unwrap();
        assert_eq!(read::list_running_attempts(&self.conn).unwrap().len(), 1);
        assert!(work::attempt_end_mark(&self.conn, "A1").unwrap().is_some());
    }

    fn state(&self, id: &str) -> String {
        read::get_card(&self.conn, id).unwrap().unwrap().state
    }

    fn recovered_attempt(&self) -> read::AttemptRow {
        let attempt = read::get_attempt(&self.conn, "A1").unwrap().unwrap();
        assert_eq!(attempt.ended_at, Some(Fixed.now()));
        attempt
    }
}

#[test]
fn restart_supersedes_unmarked_work_and_resumes_only_a_usable_snapshot() {
    for leaked in [false, true] {
        let mut f = Fixture::new(false);
        let base = f.git.rev_parse(MAIN).unwrap();
        let baseline = f.git.integrity_baseline().unwrap();
        orch_store::write(&mut f.conn, |tx| {
            // The earlier manager took it before its first attempt.
            orch_store::write::kv_set(tx, "repo:R1:integrity", &baseline, 1000.0)?;
            let id = work::issue_id(tx, orch_store::write::IdKind::Attempt)?;
            work::insert_attempt(
                tx,
                &work::NewAttempt {
                    id: &id,
                    card_id: CARD,
                    lineage_id: "L1",
                    role: "chore",
                    offering_id: &f.offerings[0].id,
                    host_id: "local",
                    base_sha: &base,
                    start_tree: &f.base,
                    started_at: 1000.0,
                    pgid: None,
                },
            )?;
            work::set_card_state(tx, CARD, "running", None, 1000.0)?;
            if leaked {
                // Even a blocked end mark is ineligible for replay when excluded.
                work::set_attempt_end_mark(
                    tx,
                    &id,
                    &serde_json::json!({
                        "outcome":"succeeded", "reason":null, "counts_as_failure":false,
                        "worker_status":"blocked", "blocked_reason":null, "leaked":true,
                        "result_tree":null, "changed":false, "claims":null, "at":1100.0
                    }),
                )?;
            }
            Ok(())
        })
        .unwrap();
        // Review #77-4: the leaked case needs a snapshot to refuse, or the seed check
        // below passes without one.
        let tree = if leaked {
            one_file(&f.git, "notes.txt", b"key = AKIAABCDEFGHIJKLMNOP\n")
        } else {
            f.changed.clone()
        };
        f.git
            .set_ref("refs/orch/wip/A1", &f.next_commit(&tree))
            .unwrap();

        assert!(f.engine().recover().unwrap());
        let a = f.recovered_attempt();
        assert_eq!(a.outcome.as_deref(), Some("superseded"));
        assert!(!a.counts_as_failure);
        assert_eq!(f.state(CARD), "ready");
        assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
        assert_eq!(
            read::kv_get(&f.conn, &format!("card:{CARD}:resume_seed"))
                .unwrap()
                .is_some_and(|v| !v.is_null()),
            !leaked
        );
        f.worker.results.push_back(blocked(None));
        assert!(f.engine().tick().unwrap());
        assert_eq!(f.worker.seeds, [(!leaked).then_some(f.changed)]);
    }
}

#[test]
fn restart_checks_the_finished_tree_without_repeating_the_worker() {
    for was_blocked in [false, true] {
        let mut f = Fixture::new(false);
        f.interrupt_finish(if was_blocked {
            blocked(Some(f.changed.clone()))
        } else {
            f.success()
        });
        assert!(f.engine().recover().unwrap());
        assert_eq!(f.state(CARD), "checking");
        let a = f.recovered_attempt();
        assert_eq!(a.outcome.as_deref(), Some("succeeded"));
        assert_eq!(a.result_tree.as_ref(), Some(&f.changed));
        let events = read::list_events(&f.conn, None, None, 100).unwrap();
        let mut finished = events.iter().filter(|e| e.kind == "attempt_finished");
        assert_eq!(finished.next().unwrap().payload["recovered"], true);
        assert!(finished.next().is_none());
        f.checker.results.push_back(CheckResult::Pass);
        assert!(f.engine().tick().unwrap());
        assert!(f.checker.results.is_empty());
        assert_eq!(f.worker.steps.len(), 1);
        assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
        if was_blocked {
            let hold = read::card_hold(&f.conn, CARD).unwrap().unwrap();
            assert_eq!(hold.kind.as_deref(), Some("blocked"));
            assert_eq!(hold.facts.unwrap()["checks"], "pass");
            assert!(!f.engine().tick().unwrap());
            assert!(
                work::latest_verdict_for_card(&f.conn, CARD)
                    .unwrap()
                    .is_none()
            );
        } else {
            assert_eq!(f.state(CARD), "judging");
        }
    }
}

#[test]
fn first_tick_recovers_a_block_without_a_change_before_scheduling() {
    let mut f = Fixture::new(false);
    f.interrupt_finish(blocked(None));
    f.engine().tick().unwrap();
    let hold = read::card_hold(&f.conn, CARD).unwrap().unwrap();
    assert_eq!(hold.kind.as_deref(), Some("blocked"));
    assert!(hold.facts.is_none());
    assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
}

#[test]
fn restart_counts_a_failure_once_unless_stopped() {
    use orch_store::write::{StopScope, add_stop};
    for stop in [None, Some(StopScope::Card), Some(StopScope::All)] {
        let mut f = Fixture::new(false);
        f.interrupt_finish(WorkResult::Failed("bad result".into()));
        if let Some(scope) = stop {
            let target = (scope == StopScope::Card).then_some(CARD);
            orch_store::write(&mut f.conn, |tx| add_stop(tx, scope, target, Fixed.now())).unwrap();
        }
        assert!(f.engine().recover().unwrap());
        assert!(!f.engine().recover().unwrap());
        let a = f.recovered_attempt();
        let strikes = work::open_strikes(&f.conn, "L1").unwrap();
        if stop.is_some() {
            assert_eq!(f.state(CARD), "stopped");
            assert_eq!(a.outcome.as_deref(), Some("superseded"));
            assert!(!a.counts_as_failure);
            assert!(strikes.is_empty());
        } else {
            assert_eq!(f.state(CARD), "ready");
            assert_eq!(a.outcome.as_deref(), Some("task_fail"));
            assert!(a.counts_as_failure);
            assert_eq!(strikes.len(), 1);
            assert_eq!(strikes[0].attempt_id.as_deref(), Some("A1"));
        }
    }
}

fn handoff(f: &Fixture) -> serde_json::Value {
    read::kv_get(&f.conn, &format!("card:{CARD}:handoff"))
        .unwrap()
        .unwrap_or_default()
}

#[test]
fn every_ended_attempt_that_is_not_checked_leaves_a_handoff() {
    // Review #77-1: a counted failure, an infrastructure outcome and a dropped result
    // hand the next worker this attempt's outcome, as `_after_attempt` does.
    for (result, outcome, reason) in [
        (
            WorkResult::Failed("bad result".into()),
            "task_fail",
            "bad result",
        ),
        (
            WorkResult::Infra(WorkerFailure::Transient),
            "transient",
            "temporary worker failure",
        ),
    ] {
        let mut f = Fixture::new(false);
        f.worker.results.push_back(result);
        assert!(f.engine().tick().unwrap());
        let h = handoff(&f);
        assert_eq!(h["last_outcome"]["outcome"], outcome);
        assert_eq!(h["last_outcome"]["reason"], reason);
        assert_eq!(h["attempt"], 1);
    }

    let mut f = Fixture::new(false);
    let earlier = f.next_commit(&f.changed);
    let key = format!("card:{CARD}:handoff");
    let prev = serde_json::json!({"head_sha": earlier, "check_report": "red: test_a"});
    orch_store::write(&mut f.conn, |tx| {
        orch_store::write::kv_set(tx, &key, &prev, 1.0)
    })
    .unwrap();
    f.git.set_ref("refs/orch/wip/A1", &earlier).unwrap();
    f.worker
        .results
        .push_back(WorkResult::Infra(WorkerFailure::SensitiveOutput));
    assert!(f.engine().tick().unwrap());
    let h = handoff(&f);
    assert!(
        h["head_sha"].is_null(),
        "a dropped result is never pointed at"
    );
    assert!(h["worker_claims"].is_null());
    assert_eq!(h["check_report"], "red: test_a");
    assert!(
        h["last_outcome"]["reason"]
            .as_str()
            .unwrap()
            .starts_with("Secret-shaped text")
    );
}

#[test]
fn a_dropped_leak_is_a_high_event_and_its_end_a_warning() {
    // `_on_leak` and `_after_attempt` in the reference.
    let finished_and_leak = |result: WorkResult| {
        let mut f = Fixture::new(false);
        f.worker.results.push_back(result);
        assert!(f.engine().tick().unwrap());
        let events = read::list_events(&f.conn, None, None, 100).unwrap();
        let finished = events
            .iter()
            .find(|e| e.kind == "attempt_finished")
            .unwrap()
            .clone();
        let leak = events.iter().find(|e| e.kind == "leak_detected").cloned();
        (f.offerings[0].id.clone(), finished, leak)
    };
    let (offering, finished, leak) =
        finished_and_leak(WorkResult::Infra(WorkerFailure::SensitiveOutput));
    assert_eq!(finished.level, "warn");
    let leak = leak.expect("a leak is reported");
    assert_eq!(leak.level, "high");
    assert_eq!(leak.payload["registered"], false);
    assert_eq!(leak.subject_ids["offering"], offering);
    assert_eq!(leak.subject_ids["card"], CARD);
    assert!(leak.n > finished.n);

    let (_, finished, leak) = finished_and_leak(WorkResult::Failed("bad result".into()));
    assert_eq!(finished.level, "warn");
    assert!(leak.is_none());
    let (_, finished, leak) = finished_and_leak(WorkResult::Infra(WorkerFailure::Transient));
    assert_eq!(finished.level, "info");
    assert!(leak.is_none());
}

#[test]
fn restart_leaves_a_handoff_for_a_replayed_strike_and_a_resumed_snapshot() {
    // Review #77-1: `_recover_marked` and `_save_restart_seed` in the reference.
    let mut f = Fixture::new(false);
    f.interrupt_finish(WorkResult::Failed("bad result".into()));
    assert!(f.engine().recover().unwrap());
    let h = handoff(&f);
    assert_eq!(h["last_outcome"]["outcome"], "task_fail");
    assert_eq!(h["last_outcome"]["reason"], "bad result");

    let mut f = Fixture::new(false);
    let base = f.git.rev_parse(MAIN).unwrap();
    orch_store::write(&mut f.conn, |tx| {
        let id = work::issue_id(tx, orch_store::write::IdKind::Attempt)?;
        work::insert_attempt(
            tx,
            &work::NewAttempt {
                id: &id,
                card_id: CARD,
                lineage_id: "L1",
                role: "chore",
                offering_id: &f.offerings[0].id,
                host_id: "local",
                base_sha: &base,
                start_tree: &f.base,
                started_at: 1000.0,
                pgid: None,
            },
        )?;
        work::set_card_state(tx, CARD, "running", None, 1000.0)
    })
    .unwrap();
    let wip = f.next_commit(&f.changed);
    f.git.set_ref("refs/orch/wip/A1", &wip).unwrap();
    assert!(f.engine().recover().unwrap());
    let h = handoff(&f);
    assert_eq!(h["last_outcome"]["outcome"], "superseded");
    assert_eq!(h["last_outcome"]["reason"], "manager restarted");
    assert_eq!(h["head_sha"], wip.as_str());
}

fn strike(f: &mut Fixture, card: &str, reason: &str) {
    orch_store::write(&mut f.conn, |tx| {
        work::add_strike(
            tx,
            "L1",
            &work::Strike {
                card_id: Some(card),
                test_ids: &[],
                attempt_id: None,
                verdict_id: None,
                reason: Some(reason),
            },
            1.0,
        )
        .map(drop)
    })
    .unwrap();
}

fn merge_card(f: &mut Fixture) {
    f.worker.results.push_back(f.success());
    f.checker.results = [CheckResult::Pass, CheckResult::Pass].into();
    f.judge.results.push_back(pass());
    for _ in 0..8 {
        if f.state(CARD) == "merged" {
            return;
        }
        f.engine().tick().unwrap();
    }
    panic!("not merged: {}", f.state(CARD));
}

#[test]
fn a_merge_clears_only_the_strikes_it_answers() {
    // Review #77-4, from test_manager_holds.py: a merge clears its own strikes and those
    // of a merged or cancelled card, never a live sibling's (DN-30), and the lineage
    // counter follows the rows.
    for sibling in ["stopped", "cancelled"] {
        let mut f = Fixture::new(true);
        orch_store::write(&mut f.conn, |tx| {
            work::set_card_state(tx, SIBLING, sibling, None, 1.0)
        })
        .unwrap();
        strike(&mut f, CARD, "own");
        strike(&mut f, SIBLING, "sibling");
        merge_card(&mut f);
        let left: Vec<_> = work::open_strikes(&f.conn, "L1")
            .unwrap()
            .into_iter()
            .map(|s| s.reason.unwrap())
            .collect();
        let lineage = read::get_lineage(&f.conn, "L1").unwrap().unwrap();
        if sibling == "stopped" {
            assert_eq!(left, ["sibling"]);
            assert_eq!(lineage.strikes, 1);
        } else {
            assert!(left.is_empty());
            assert_eq!(lineage.strikes, 0);
        }
    }
}

#[test]
fn a_korean_title_merges_and_names_the_commit() {
    let mut spec = chore(CARD);
    spec.title = "메모 정리 <초안>".into();
    let mut f = Fixture::with_cards(&[(CARD, spec)]);
    merge_card(&mut f);
    assert!(read::card_hold(&f.conn, CARD).unwrap().is_none());
    let log = f
        .git
        .run(&["log", "-1", "--format=%s", MAIN], Run::default())
        .unwrap();
    assert_eq!(
        String::from_utf8(log.stdout).unwrap(),
        "orch: C00001 메모 정리 \u{2039}초안\u{203a}\n"
    );
    let merged = read::list_events(&f.conn, None, None, 100)
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == "merged")
        .count();
    assert_eq!(merged, 1);
}

/// §9.1: of the changes that wait to merge, the one that overlaps the fewest others goes
/// first, before an older one.
#[test]
fn the_change_that_overlaps_the_fewest_others_merges_first() {
    let cards = [CARD, "C00003", "C00004"];
    let mut f = Fixture::with_cards(&cards.map(|id| (id, chore(id))));
    let (a, b) = (
        one_file(
            &f.git, "a.txt", b"a
",
        ),
        one_file(
            &f.git, "b.txt", b"b
",
        ),
    );
    let both = f.git.overlay(&a, &b, &["b.txt"]).unwrap();
    let main = f.git.rev_parse(MAIN).unwrap();
    let base = f.base.clone();
    let baseline = f.git.integrity_baseline().unwrap();
    orch_store::write(&mut f.conn, |tx| {
        // The manager took it before the first of these attempts.
        orch_store::write::kv_set(tx, "repo:R1:integrity", &baseline, 0.5)?;
        for ((card, tree), now) in cards.into_iter().zip([&both, &a, &b]).zip([1., 2., 3.]) {
            let id = format!("A-{card}");
            work::insert_attempt(
                tx,
                &work::NewAttempt {
                    id: &id,
                    card_id: card,
                    lineage_id: "L1",
                    role: "chore",
                    offering_id: "x",
                    host_id: "mac",
                    base_sha: &main,
                    start_tree: &base,
                    started_at: now,
                    pgid: None,
                },
            )?;
            work::finish_attempt(
                tx,
                &id,
                &work::Finish {
                    outcome: "succeeded",
                    reason: None,
                    result_tree: Some(tree),
                    counts_as_failure: false,
                    usage: None,
                    ended_at: now,
                },
            )?;
            work::set_card_state(tx, card, "queued", None, now)?;
            work::enqueue_merge(tx, "R1", card, None, now)?;
        }
        Ok(())
    })
    .unwrap();
    f.checker.results = [CheckResult::Pass, CheckResult::Pass].into();
    f.judge.results.push_back(pass());
    f.engine().tick().unwrap();
    assert_eq!(f.state(CARD), "queued");
    assert_ne!(f.state("C00003"), "queued");
    assert_eq!(f.state("C00004"), "queued");
}

#[test]
fn restart_requeues_only_merges_that_still_have_a_queue_row() {
    let mut f = Fixture::new(true);
    orch_store::write(&mut f.conn, |tx| {
        for id in [CARD, SIBLING] {
            work::set_card_state(tx, id, "merging", None, Fixed.now())?;
        }
        work::enqueue_merge(tx, "R1", CARD, None, Fixed.now())?;
        Ok(())
    })
    .unwrap();
    assert!(f.engine().recover().unwrap());
    assert_eq!(f.state(CARD), "queued");
    assert_eq!(f.state(SIBLING), "ready");
}

#[test]
fn restart_retries_red_checks_and_drops_only_unrecorded_test_pins() {
    let mut test = CardSpec::new("test", CardKind::Test, "Tests", "Add tests");
    test.owns_paths.push("test_notes.py".into());
    let mut sibling = test.clone();
    sibling.slug = "sibling".into();
    let mut f = Fixture::with_cards(&[(CARD, test), (SIBLING, sibling)]);
    let orphan = orch_engine::acceptance::pin_ref(CARD).unwrap();
    let recorded = orch_engine::acceptance::pin_ref(SIBLING).unwrap();
    let commit = f.next_commit(&one_file(&f.git, "test_notes.py", b"test\n"));
    f.git.set_ref(&orphan, &commit).unwrap();
    f.git.set_ref(&recorded, &commit).unwrap();
    orch_store::write(&mut f.conn, |tx| {
        work::set_card_state(tx, CARD, "red_check", None, Fixed.now())?;
        work::set_card_state(tx, SIBLING, "pinned", None, Fixed.now())?;
        work::set_acceptance(tx, SIBLING, &recorded, &[], Fixed.now())
    })
    .unwrap();
    assert!(f.engine().recover().unwrap());
    assert_eq!(f.state(CARD), "checking");
    assert_eq!(f.git.ref_value(&orphan).unwrap(), None);
    assert_eq!(f.git.ref_value(&recorded).unwrap(), Some(commit));
}

#[test]
fn recovery_ignores_incomplete_marks_and_never_revives_cancelled_cards() {
    for (mark, state, next) in [
        ("{", "running", "ready"),
        (
            r#"{"outcome":"task_fail","counts_as_failure":true}"#,
            "running",
            "ready",
        ),
        ("{}", "cancelled", "cancelled"),
    ] {
        let mut f = Fixture::new(false);
        f.interrupt_finish(WorkResult::Failed("interrupted".into()));
        orch_store::write(&mut f.conn, |tx| {
            tx.execute("UPDATE attempts SET end_mark = ? WHERE id = 'A1'", [mark])?;
            work::set_card_state(tx, CARD, state, None, Fixed.now())?;
            Ok(())
        })
        .unwrap();
        assert!(f.engine().recover().unwrap());
        assert_eq!(f.recovered_attempt().outcome.as_deref(), Some("superseded"));
        assert_eq!(f.state(CARD), next);
        assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
    }
}

#[test]
fn restart_is_scoped_to_the_registered_repository() {
    let mut f = Fixture::new(false);
    f.interrupt_finish(WorkResult::Failed("interrupted".into()));
    orch_store::write(&mut f.conn, |tx| {
        tx.execute("INSERT INTO repos (id,source_path,canonical_path,default_branch,created_at) VALUES ('R2','other','other.git','main',0)",[])?;
        tx.execute("UPDATE cards SET repo_id='R2' WHERE id=?",[CARD])?;
        Ok(())
    }).unwrap();
    assert!(!f.engine().recover().unwrap());
    assert_eq!(f.state(CARD), "running");
    assert_eq!(read::list_running_attempts(&f.conn).unwrap().len(), 1);
    assert!(work::open_strikes(&f.conn, "L1").unwrap().is_empty());
}

#[test]
fn a_restarted_merge_waits_until_the_original_retry_deadline() {
    let mut f = Fixture::new(false);
    let clock = Manual(std::cell::Cell::new(10.0));
    f.worker.results.push_back(f.success());
    f.judge.results.push_back(pass());
    f.checker.results = [
        CheckResult::Pass,
        CheckResult::Infra("runner busy".into()),
        CheckResult::Pass,
    ]
    .into();
    {
        let mut e = f.timed(&clock);
        assert!(e.tick().unwrap());
        assert!(e.tick().unwrap());
    }
    assert_eq!(f.state(CARD), "queued");
    assert_eq!(
        work::get_card_retry(&f.conn, CARD)
            .unwrap()
            .unwrap()
            .not_before,
        40.0
    );
    clock.0.set(39.0);
    let mut restarted = f.timed(&clock);
    assert!(!restarted.tick().unwrap());
    clock.0.set(40.0);
    assert!(restarted.tick().unwrap());
    assert_eq!(f.state(CARD), "merged");
    assert!(work::get_card_retry(&f.conn, CARD).unwrap().is_none());
    assert_eq!(f.checker.rechecks.len(), 2);
    assert_eq!(f.worker.steps.len(), 1);
    assert!(work::get_verdict(&f.conn, "V2").unwrap().is_none());
}

#[test]
fn recovery_expires_deadlines_but_keeps_route_restrictions() {
    let mut f = Fixture::new(false);
    let clock = Manual(std::cell::Cell::new(10.0));
    let retry = work::CardRetry {
        blocked_vendors: ["two".to_string()].into(),
        avoid: [f.offerings[0].id.clone()].into(),
        not_before: 20.0,
        judge_excluded: [
            ("old".into(), 10.0),
            (f.offerings[0].id.clone(), 30.0),
            (f.offerings[2].id.clone(), 30.0),
        ]
        .into(),
    };
    orch_store::write(&mut f.conn, |tx| {
        work::save_card_retry(tx, CARD, &retry, 1.0)
    })
    .unwrap();
    f.worker.results.push_back(f.success());
    f.checker.results = [CheckResult::Pass, CheckResult::Pass].into();
    f.judge.results.push_back(pass());
    assert!(f.timed(&clock).tick().unwrap()); // waiting -> ready
    assert_eq!(f.state(CARD), "ready");
    let live = work::get_card_retry(&f.conn, CARD).unwrap().unwrap();
    assert_eq!(live.judge_excluded.len(), 2);
    assert_eq!(live.not_before, 20.0);
    clock.0.set(20.0);
    assert!(f.timed(&clock).tick().unwrap());
    assert_eq!(f.worker.steps[0].0, "blue");
    let live = work::get_card_retry(&f.conn, CARD).unwrap().unwrap();
    assert!(live.avoid.is_empty());
    assert_eq!(live.not_before, 0.0);
    assert_eq!(live.blocked_vendors, retry.blocked_vendors);
    let mut e = f.timed(&clock);
    assert!(!e.tick().unwrap());
    clock.0.set(30.0);
    assert!(e.tick().unwrap());
    assert_eq!(f.state(CARD), "merged");
    assert!(work::get_card_retry(&f.conn, CARD).unwrap().is_none());
}

#[test]
fn a_refused_vendor_is_never_a_fallback_for_an_avoided_worker() {
    let mut f = Fixture::new(false);
    let retry = work::CardRetry {
        blocked_vendors: ["one".to_string()].into(),
        avoid: [f.offerings[2].id.clone()].into(),
        ..Default::default()
    };
    orch_store::write(&mut f.conn, |tx| {
        work::save_card_retry(tx, CARD, &retry, 1.0)
    })
    .unwrap();
    f.worker.results.push_back(blocked(None));
    assert!(f.engine().tick().unwrap());
    assert_eq!(f.worker.steps[0].0, "cyan");
    assert_eq!(f.state(CARD), "held");
    assert!(work::get_card_retry(&f.conn, CARD).unwrap().is_none());
}

#[test]
fn local_admission_delays_the_attempt_and_reports_each_reason_once() {
    use orch_engine::admission::{MacPoint, Mode, Point};
    use orch_engine::manager::places::Places;

    let mut f = Fixture::new(false);
    f.worker.results.push_back(blocked(None));
    let clock = Manual(std::cell::Cell::new(100.0));
    let mut readings = VecDeque::from([
        None,
        None,
        Some(Point::Mac(MacPoint {
            ts: 101.0,
            h: 64 << 30,
            pressure: "normal".into(),
            disk_free: Some(120 << 30),
            ..MacPoint::default()
        })),
    ]);
    let mut measure = || readings.pop_front().expect("unexpected measurement");
    let mut engine = f
        .timed(&clock)
        .with_places(Places::new(&mut measure, Mode::Max));
    assert!(engine.tick().unwrap());
    assert!(!engine.tick().unwrap());
    assert_eq!(
        read::get_card(engine.connection(), CARD)
            .unwrap()
            .unwrap()
            .state,
        "ready"
    );
    assert!(
        read::list_attempts_for_card(engine.connection(), CARD)
            .unwrap()
            .is_empty()
    );
    let events = read::list_events(engine.connection(), None, None, 100).unwrap();
    let blocks: Vec<_> = events
        .iter()
        .filter(|e| e.kind == "admission_blocked")
        .collect();
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].subject_ids["host"], "mac");
    assert!(blocks[0].payload["reasons"][0].is_string());
    clock.0.set(101.0);
    assert!(engine.tick().unwrap());
    assert_eq!(
        read::list_attempts_for_card(engine.connection(), CARD)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(f.worker.steps.len(), 1);
}

/// One card of a Screen 0 goal through the merge queue to `main`, with a bare source
/// repository to compare.
fn finish_the_only_card(f: &mut Fixture, clock: &Manual) {
    f.conn
        .execute(
            "INSERT INTO phase0_sessions (goal_id, folder_json, updated_at) VALUES ('G1', '{}', 0)",
            [],
        )
        .unwrap();
    let src = f._dir.path().join("source.git");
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
                src.to_str().unwrap(),
            ],
            &Run::default(),
        )
        .unwrap();
    f.conn
        .execute(
            "UPDATE repos SET source_path=? WHERE id='R1'",
            [src.to_str().unwrap()],
        )
        .unwrap();
    f.worker.results.push_back(f.success());
    f.judge.results.push_back(pass());
    f.checker.results = [CheckResult::Pass, CheckResult::Pass].into();
    let mut engine = f.timed(clock);
    for _ in 0..8 {
        if !engine
            .tick()
            .expect("a failed briefing must not fail the tick")
        {
            break;
        }
    }
    assert_eq!(
        read::get_card(&f.conn, CARD).unwrap().unwrap().state,
        "merged"
    );
    assert_eq!(
        read::get_goal(&f.conn, "G1").unwrap().unwrap().state,
        "done"
    );
    // The source compare that follows a finished goal ran.
    assert_eq!(
        orch_store::notices::get(&f.conn, "result_fetch:R1")
            .unwrap()
            .unwrap()
            .level,
        "info"
    );
}

fn goal_phase(f: &Fixture) -> String {
    f.conn
        .query_row("SELECT phase FROM goals WHERE id='G1'", [], |r| r.get(0))
        .unwrap()
}

fn briefings(f: &Fixture) -> i64 {
    f.conn
        .query_row("SELECT COUNT(*) FROM briefings", [], |r| r.get(0))
        .unwrap()
}

#[test]
fn merging_the_last_card_of_a_running_goal_makes_its_briefing_and_a_crash_left_goal_gets_one_next()
{
    let mut f = Fixture::new(false);
    let clock = Manual(std::cell::Cell::new(100.0));
    assert_eq!(goal_phase(&f), "running");
    let told = |f: &mut Fixture| {
        let policy = orch_engine::policy::schema::AlertsPolicy::default();
        let new = orch_engine::platform::notify::due(&mut f.conn, &policy, &[], 100.0).unwrap();
        let keys = new.iter().map(|n| n.title.key);
        keys.filter(|k| *k == orch_contract::MessageKey::NotifyGoalDone)
            .count()
    };
    told(&mut f);
    finish_the_only_card(&mut f, &clock);
    assert_eq!(goal_phase(&f), "briefing");
    assert_eq!(briefings(&f), 1);
    assert_eq!(told(&mut f), 1);
    // A crash between the goal's `done` and its briefing leaves it `done` and `running`.
    f.conn
        .execute_batch("DELETE FROM briefings; UPDATE goals SET phase='running' WHERE id='G1';")
        .unwrap();
    clock.0.set(200.0);
    assert!(f.timed(&clock).tick().unwrap());
    assert_eq!(goal_phase(&f), "briefing");
    assert_eq!(briefings(&f), 1);
    assert!(!f.timed(&clock).tick().unwrap());
}

/// The stages with a stored duration, and how often each was measured.
fn timed(f: &Fixture) -> Vec<(String, i64)> {
    let sql = "SELECT stage, COUNT(*) FROM duration_stats GROUP BY stage ORDER BY stage";
    let mut stmt = f.conn.prepare(sql).unwrap();
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    rows.collect::<Result<_, _>>().unwrap()
}

#[test]
fn a_goal_finished_again_after_an_undo_is_timed_only_once() {
    let mut f = Fixture::new(false);
    let clock = Manual(std::cell::Cell::new(2_000.0));
    finish_the_only_card(&mut f, &clock);
    let once = timed(&f);
    assert!(once.contains(&("goal".into(), 1)) && once.contains(&("goal_card".into(), 1)));
    // An undo opened the goal again, and days later its last card is merged once more.
    f.conn
        .execute_batch("UPDATE goals SET state='active', phase='running' WHERE id='G1';")
        .unwrap();
    clock.0.set(200_000.0);
    assert!(f.timed(&clock).tick().unwrap());
    assert_eq!((goal_phase(&f).as_str(), briefings(&f)), ("briefing", 2));
    assert_eq!(timed(&f), once);
}

#[test]
fn a_duration_that_cannot_be_stored_stops_nothing() {
    let mut f = Fixture::new(false);
    f.conn
        .execute_batch(
            "CREATE TRIGGER no_durations BEFORE INSERT ON duration_stats
               BEGIN SELECT RAISE(ABORT, 'refused'); END;",
        )
        .unwrap();
    let clock = Manual(std::cell::Cell::new(2_000.0));
    finish_the_only_card(&mut f, &clock);
    assert_eq!(timed(&f), []);
    assert_eq!((goal_phase(&f).as_str(), briefings(&f)), ("briefing", 1));
    let sql = "SELECT COUNT(*) FROM verdicts";
    let judged: i64 = f.conn.query_row(sql, [], |r| r.get(0)).unwrap();
    assert_eq!(judged, 1);
}

/// The `verify_share.target` the only briefing was stored with.
fn briefed_target(f: &Fixture) -> f64 {
    let payload: String = f
        .conn
        .query_row("SELECT payload_json FROM briefings", [], |r| r.get(0))
        .unwrap();
    let payload: serde_json::Value = serde_json::from_str(&payload).unwrap();
    payload["verify_share"]["target"].as_f64().unwrap()
}

#[test]
fn a_goal_done_briefing_keeps_the_verify_share_target_of_the_applied_policy() {
    use orch_engine::policy::snapshot::bundle_hash;

    // No policy applied: the default.
    let mut f = Fixture::new(false);
    let clock = Manual(std::cell::Cell::new(100.0));
    finish_the_only_card(&mut f, &clock);
    assert_eq!(briefed_target(&f), 0.7);

    let files = |share: &str| {
        let offering = "offerings = [{ harness = 'claude', route = 'claude_plan', \
                        model = 'critic', effort = 'max' }]\n";
        let routes: String = ["plan", "test", "build", "verify", "chore"]
            .map(|role| format!("[roles.{role}]\n{offering}"))
            .concat();
        std::collections::BTreeMap::from(
            [
                ("routes.toml", routes),
                (
                    "aliases.toml",
                    "[harness.claude.critic]\nmodel = 'critic-model'\nvendor = 'anthropic'\n"
                        .into(),
                ),
                ("hosts.toml", "[hosts.mac]\nkind = 'mac'\n".into()),
                (
                    "policy.toml",
                    format!("[quality]\nverify_share_target = {share}\n"),
                ),
                ("rubrics/default.md", "x\n".into()),
            ]
            .map(|(name, text)| (name.to_owned(), text)),
        )
    };
    let mut f = Fixture::new(false);
    let applied = files("0.57");
    orch_store::write(&mut f.conn, |tx| {
        orch_store::policy::insert_policy_snapshot(tx, &bundle_hash(&applied), &applied, 1.0)
    })
    .unwrap();
    assert!(orch_engine::manager::apply::applied_policy(&f.conn).is_some());
    finish_the_only_card(&mut f, &clock);
    assert_eq!(briefed_target(&f), 0.57);

    // A later policy leaves the stored briefing as it was.
    let later = files("0.4");
    orch_store::write(&mut f.conn, |tx| {
        orch_store::policy::insert_policy_snapshot(tx, &bundle_hash(&later), &later, 150.0)
    })
    .unwrap();
    clock.0.set(200.0);
    f.timed(&clock).tick().unwrap();
    assert_eq!(briefings(&f), 1);
    assert_eq!(briefed_target(&f), 0.57);
}

#[test]
fn a_failed_goal_done_briefing_still_settles_the_goal_and_requests_the_source_compare() {
    let mut f = Fixture::new(false);
    // The briefing is made after the goal's `done` commits; make its write fail.
    f.conn
        .execute_batch(
            "CREATE TEMP TRIGGER no_briefing BEFORE INSERT ON briefings
             BEGIN SELECT RAISE(ABORT, 'briefing write failed'); END;",
        )
        .unwrap();
    let clock = Manual(std::cell::Cell::new(100.0));
    finish_the_only_card(&mut f, &clock);
    assert_eq!(briefings(&f), 0);
    // It is tried again, and not every tick.
    assert_eq!(goal_phase(&f), "running");
    let events = read::list_events(&f.conn, None, None, 100).unwrap();
    let warned: Vec<_> = events
        .iter()
        .filter(|e| e.kind == "goal_state" && e.level == "warn")
        .collect();
    assert_eq!(warned.len(), 1, "{events:?}");
    assert_eq!(warned[0].payload["briefing"], false);
    assert!(
        warned[0].payload["reason"]
            .as_str()
            .unwrap()
            .contains("briefing write failed")
    );
    clock.0.set(150.0);
    assert!(!f.timed(&clock).tick().unwrap());
    f.conn.execute_batch("DROP TRIGGER no_briefing").unwrap();
    clock.0.set(161.0);
    assert!(f.timed(&clock).tick().unwrap());
    assert_eq!((goal_phase(&f).as_str(), briefings(&f)), ("briefing", 1));
}

/// A stored value that only a detail of the briefing reads does not keep the goal from its end.
#[test]
fn a_briefing_that_fails_three_times_is_made_without_what_cannot_be_read() {
    let mut f = Fixture::new(false);
    let clock = Manual(std::cell::Cell::new(100.0));
    f.conn
        .execute(
            "INSERT INTO events (n, id, ts, kind, level, subject_ids, payload)
             VALUES (-1, 'E0', 1, 'unheld', 'info', json_object('card', ?1), '{')",
            [CARD],
        )
        .unwrap();
    finish_the_only_card(&mut f, &clock);
    for (now, phase, made) in [(161.0, "running", 0), (222.0, "briefing", 1)] {
        assert_eq!((goal_phase(&f).as_str(), briefings(&f)), ("running", 0));
        clock.0.set(now);
        assert!(f.timed(&clock).tick().unwrap());
        assert_eq!((goal_phase(&f).as_str(), briefings(&f)), (phase, made));
    }
    clock.0.set(300.0);
    assert!(!f.timed(&clock).tick().unwrap());
}

#[test]
fn setup_warnings_are_advisory_and_only_changed_results_emit_events() {
    use orch_engine::state::StatePaths;
    use orch_store::notices;
    use std::fs;

    let mut f = Fixture::new(false);
    let src = f._dir.path().join("source.git");
    let root = f._dir.path().join("state");
    fs::create_dir_all(root.join("tmp")).unwrap();
    let marker = root.join("tmp/AGENTS.md");
    fs::write(&marker, "not part of any board record").unwrap();
    let sync = || {
        let path = src.to_str().unwrap();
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
                    path,
                ],
                &Run::default(),
            )
            .unwrap();
    };
    sync();
    f.conn
        .execute(
            "UPDATE repos SET source_path=? WHERE id='R1'",
            [src.to_str().unwrap()],
        )
        .unwrap();
    let before = f.git.rev_parse(MAIN).unwrap();
    let source = Canonical::new(f.git.git.clone(), &src);
    let git = f.git.git.clone();
    let canonical = f.git.path.clone();
    f.worker.results.push_back(f.success());
    f.judge.results.push_back(pass());
    f.checker.results = [CheckResult::Pass, CheckResult::Pass].into();
    let clock = Manual(std::cell::Cell::new(100.0));
    let mut engine = f.timed(&clock).with_state_paths(StatePaths::new(&root));
    for _ in 0..8 {
        if !engine.tick().unwrap() {
            break;
        }
    }
    let board = |e: &Engine<'_>, key: &str| notices::get(e.connection(), key).unwrap();
    let warning = board(&engine, "state_root_instructions").unwrap();
    assert_eq!(warning.level, "warn");
    assert!(!warning.text_ko.contains("board record"));
    let named = warning.args["files"].as_array().unwrap();
    assert!(named.iter().any(|f| f.as_str() == marker.to_str()));
    assert_eq!(
        read::get_goal(engine.connection(), "G1")
            .unwrap()
            .unwrap()
            .state,
        "done"
    );
    assert_eq!(source.rev_parse(MAIN).unwrap(), before);
    assert_eq!(board(&engine, "result_fetch:R1").unwrap().level, "info");
    assert!(board(&engine, "source_ahead:R1").is_none());
    engine.request_source_compare();
    engine.tick().unwrap();
    let events = read::list_events(engine.connection(), None, None, 100).unwrap();
    assert_eq!(events.iter().filter(|e| e.kind == "source_repo").count(), 1);
    // A failed comparison cannot establish that the result was fetched.
    let moved = root.join("offline");
    fs::rename(&src, &moved).unwrap();
    engine.request_source_compare();
    engine.tick().unwrap();
    assert!(board(&engine, "result_fetch:R1").is_some());
    fs::rename(&moved, &src).unwrap();
    fs::remove_file(&marker).unwrap();
    git.run(
        &[
            "-C",
            src.to_str().unwrap(),
            "fetch",
            "-q",
            canonical.to_str().unwrap(),
            "refs/heads/main:refs/heads/main",
        ],
        &Run::default(),
    )
    .unwrap();
    clock.0.set(3699.0);
    engine.tick().unwrap();
    assert!(board(&engine, "result_fetch:R1").is_some());
    clock.0.set(3700.0);
    engine.tick().unwrap();
    assert!(board(&engine, "result_fetch:R1").is_none());
    let dirs = ["worktrees", "attempts", "tmp"].map(|part| root.join(part));
    let inherited = orch_engine::manager::setup_checks::instruction_files(&dirs);
    assert_eq!(
        board(&engine, "state_root_instructions").is_none(),
        inherited.is_empty()
    );
    // An independent source commit must never be silently imported.
    let parent = source.rev_parse(MAIN).unwrap();
    let ahead = source
        .commit_for_tree(&source.tree_of(MAIN).unwrap(), Some(&parent))
        .unwrap();
    source.set_ref(MAIN, &ahead).unwrap();
    engine.request_source_compare();
    engine.tick().unwrap();
    assert_eq!(board(&engine, "source_ahead:R1").unwrap().level, "warn");
    assert!(board(&engine, "result_fetch:R1").is_none());
    assert_eq!(f.git.rev_parse(MAIN).unwrap(), parent);
}

fn restart_for_judgment(served_model: Option<&str>) -> Fixture {
    let mut f = Fixture::new(false);
    f.worker.results.push_back(WorkResult::Succeeded {
        tree: f.changed.clone(),
        served_model: served_model.map(str::to_owned),
    });
    f.checker.results = [CheckResult::Pass, CheckResult::Pass].into();
    assert!(f.engine().tick().unwrap());
    assert_eq!(f.state(CARD), "judging");
    assert_eq!(f.worker.steps[0].0, "amber");
    f.conn = orch_store::open(f._dir.path().join("manager.db")).unwrap();
    f
}

#[test]
fn judgment_remembers_the_requested_builder_after_its_alias_changes() {
    let mut f = restart_for_judgment(None);
    f.offerings[0].model = "replacement".into();
    f.offerings[0].model_vendor = "two".into();

    // A second route now names the original builder. No judge is scripted.
    let mut verifiers = [offering("one", "amber-2026")];
    assert!(!f.engine().with_verifiers(&verifiers).tick().unwrap());
    assert_eq!(f.state(CARD), "judging");
    assert!(
        work::latest_verdict_for_card(&f.conn, CARD)
            .unwrap()
            .is_none()
    );

    verifiers[0].model = "blue".into();
    f.judge
        .results
        .push_back(Verdict::new(VerdictValue::Pass, None));
    assert!(f.engine().with_verifiers(&verifiers).tick().unwrap());
    let verdict = work::latest_verdict_for_card(&f.conn, CARD)
        .unwrap()
        .unwrap();
    assert_eq!(verdict.diversity, "same_vendor_diff_model");
    assert_eq!(f.state(CARD), "merged");
    // The merge is a notice: no other company's model judged it (§11.3).
    let (level, payload) = event(&f, "merged");
    assert_eq!(
        (level.as_str(), &payload["diversity"]),
        ("warn", &verdict.diversity.into())
    );
}

#[test]
fn a_change_larger_than_planned_is_marked_on_the_card_and_the_verdict() {
    let mut spec = chore(CARD);
    spec.size_planned = Size::Trivial;
    let mut f = Fixture::with_cards(&[(CARD, spec)]);
    let text = "a line of text\n".repeat(400);
    f.worker.results.push_back(WorkResult::Succeeded {
        tree: one_file(&f.git, "notes.txt", text.as_bytes()),
        served_model: None,
    });
    f.checker.results = [CheckResult::Pass, CheckResult::Pass].into();
    f.judge
        .results
        .push_back(Verdict::new(VerdictValue::Pass, Some("cyan-1".into())));
    assert!(f.engine().tick().unwrap());
    let facts = orch_engine::uxview::EngineFacts::new("run-1", Fixed.now());
    let snapshot =
        orch_engine::uxview::snapshot(&f.conn, &facts, Fixed.now(), &mut Default::default());
    let row = snapshot.unwrap().cards.remove(0);
    let raise = row.size_raised.unwrap();
    assert_eq!(raise.from, orch_contract::CardSize::Trivial);
    assert!(raise.to > orch_contract::CardSize::Small);
    assert_eq!(raise.reasons.len(), 1);
    assert_eq!(raise.reasons[0].key, orch_contract::MessageKey::SizeLines);
    while f.state(CARD) != "merged" {
        assert!(f.engine().tick().unwrap());
    }
    let (_, verdict) = event(&f, "verdict");
    assert_eq!(verdict["size"], serde_json::to_value(raise).unwrap());
    let (level, merged) = event(&f, "merged");
    assert_eq!((level.as_str(), merged.get("diversity")), ("info", None));
}

#[test]
fn judgment_uses_both_builder_names_even_if_the_worker_route_disappeared() {
    let mut f = restart_for_judgment(Some("helper"));
    f.offerings.clear();
    let verifiers = [
        offering("two", "helper"),
        offering("two", "amber"),
        offering("one", "blue"),
    ];
    f.judge
        .results
        .push_back(Verdict::new(VerdictValue::Pass, None));
    assert!(f.engine().with_verifiers(&verifiers).tick().unwrap());
    let verdict = work::latest_verdict_for_card(&f.conn, CARD)
        .unwrap()
        .unwrap();
    assert_eq!(verdict.verifier_offering, verifiers[2].id);
    assert_eq!(verdict.diversity, "same_vendor_diff_model");
    assert_eq!(f.state(CARD), "merged");
}

#[test]
fn judgment_retries_a_same_model_pass_only_after_the_verifier_alias_changes() {
    for change_vendor in [false, true] {
        let mut f = restart_for_judgment(None);
        let mut verifiers = [offering("two", "cyan")];
        f.judge
            .results
            .push_back(Verdict::new(VerdictValue::Pass, Some("amber".into())));
        assert!(f.engine().with_verifiers(&verifiers).tick().unwrap());
        assert_eq!(f.state(CARD), "judging");
        f.conn = orch_store::open(f._dir.path().join("manager.db")).unwrap();
        assert!(!f.engine().with_verifiers(&verifiers).tick().unwrap());
        assert!(work::get_verdict(&f.conn, "V2").unwrap().is_none());

        if change_vendor {
            verifiers[0].model_vendor = "one".into();
        } else {
            verifiers[0].model = "blue".into();
        }
        f.judge
            .results
            .push_back(Verdict::new(VerdictValue::Pass, None));
        assert!(f.engine().with_verifiers(&verifiers).tick().unwrap());
        let verdict = work::get_verdict(&f.conn, "V2").unwrap().unwrap();
        assert_eq!(verdict.verifier_offering, verifiers[0].id);
        assert_eq!(f.state(CARD), "merged");
    }
}

#[test]
fn an_accepted_goal_is_judged_by_the_model_that_built_it_when_no_other_is_left() {
    let mut f = restart_for_judgment(None);
    let verifiers = [offering("one", "amber-2026"), offering("two", "cyan")];
    let accept = |f: &mut Fixture| {
        orch_store::write(&mut f.conn, |tx| {
            orch_store::v4::accept_single_judge(tx, "G1", "human", Fixed.now())
        })
        .unwrap();
    };
    // Its limit is spent: the other model comes back by itself, so it is waited for.
    orch_store::write(&mut f.conn, |tx| {
        orch_store::routes::exhaust(tx, "two", "", 9_999.0, Fixed.now())
    })
    .unwrap();
    accept(&mut f);
    assert!(!f.engine().with_verifiers(&verifiers).tick().unwrap());
    assert_eq!(f.state(CARD), "judging");

    // A person switched it off: no judge is left but the builder's own model.
    f.conn
        .execute(
            "INSERT INTO offerings(id,harness,route,model_alias,model,effort,model_vendor, \
             limit_owner,disabled,updated_at) \
             VALUES (?,'fake','local','cyan','cyan','high','two','two',1,1)",
            [&verifiers[1].id],
        )
        .unwrap();
    f.judge
        .results
        .push_back(Verdict::new(VerdictValue::Pass, Some("amber-2026".into())));
    assert!(f.engine().with_verifiers(&verifiers).tick().unwrap());
    let verdict = work::latest_verdict_for_card(&f.conn, CARD)
        .unwrap()
        .unwrap();
    assert_eq!(verdict.verifier_offering, verifiers[0].id);
    assert_eq!(verdict.diversity, "same_model_fresh");
    assert_eq!(f.state(CARD), "merged");
    // The briefing names the pair that the merge went by, and not one that nobody accepted.
    let pairs = |f: &mut Fixture| {
        f.conn.execute("DELETE FROM briefings", []).unwrap();
        let told = orch_engine::uxview::briefing::generate_goal_done_briefing(
            &mut f.conn,
            None,
            "G1",
            0.7,
            Fixed.now(),
        );
        let pairs = told.unwrap().unwrap().stats.pairs.unwrap_or_default();
        pairs.iter().map(|p| p.cards).sum::<i64>()
    };
    assert_eq!(pairs(&mut f), 1);
    f.conn
        .execute("UPDATE goals SET single_judge_at = NULL", [])
        .unwrap();
    assert_eq!(pairs(&mut f), 0);
}

#[test]
fn judgment_of_a_legacy_attempt_uses_its_live_builder_route() {
    let mut f = restart_for_judgment(None);
    f.conn
        .execute("DELETE FROM kv WHERE key = 'attempt:A1:builder'", [])
        .unwrap();
    let verifiers = [offering("two", "amber"), offering("one", "blue")];
    f.judge
        .results
        .push_back(Verdict::new(VerdictValue::Pass, None));
    assert!(f.engine().with_verifiers(&verifiers).tick().unwrap());
    let verdict = work::latest_verdict_for_card(&f.conn, CARD)
        .unwrap()
        .unwrap();
    assert_eq!(verdict.verifier_offering, verifiers[1].id);
    assert_eq!(f.state(CARD), "merged");
}

const HINT: &str = "use library X";

/// The human hint each worker call was given, in order.
fn hints(f: &Fixture) -> Vec<Option<String>> {
    f.worker
        .handoffs
        .iter()
        .map(|h| {
            h.as_ref()
                .and_then(|v| v.get("human_hint"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        })
        .collect()
}

/// Three failed attempts hold the card on strikes, then the person picks hold choice `1`
/// (write a hint and retry, DESIGN §25.5) with `hint`.
fn hold_then_hint(f: &mut Fixture, clock: &Manual, hint: &str) {
    use orch_engine::hold_actions::{HoldActionOutcome, retry_with_hint};
    f.worker.results = (0..3).map(|_| WorkResult::Failed("x".into())).collect();
    assert_eq!(
        run_to_hold(&mut f.timed(clock)).kind.as_deref(),
        Some("strikes")
    );
    assert!(matches!(
        retry_with_hint(&mut f.conn, CARD, hint, clock.now()).unwrap(),
        HoldActionOutcome::Applied { .. }
    ));
}

#[test]
fn a_human_hint_goes_only_into_the_next_handoff() {
    use orch_engine::hold_actions::{HoldActionOutcome, hint_kv_key, retry_with_route};
    let mut f = Fixture::new(false);
    let clock = Manual(std::cell::Cell::new(Fixed.now()));
    hold_then_hint(&mut f, &clock, HINT);
    f.worker.results = (0..3).map(|_| WorkResult::Failed("x".into())).collect();
    assert_eq!(
        run_to_hold(&mut f.timed(&clock)).kind.as_deref(),
        Some("strikes")
    );

    // Choice `2` (another model) carries no hint: the old one must not ride along.
    let cyan = f.offerings[2].clone();
    f.conn
        .execute(
            "INSERT INTO offerings(id, harness, route, model_alias, model, effort, model_vendor, \
             limit_owner, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 1)",
            (
                &cyan.id,
                &cyan.harness,
                &cyan.route,
                &cyan.model_alias,
                &cyan.model,
                &cyan.effort,
                &cyan.model_vendor,
                &cyan.limit_owner,
            ),
        )
        .unwrap();
    assert!(matches!(
        retry_with_route(&mut f.conn, CARD, &cyan.id, clock.now()).unwrap(),
        HoldActionOutcome::Applied { .. }
    ));
    f.worker.results.push_back(WorkResult::Failed("x".into()));
    assert!(f.timed(&clock).tick().unwrap());
    assert_eq!(f.worker.steps[6].0, "cyan");
    let hint = Some(HINT.to_owned());
    assert_eq!(hints(&f), [None, None, None, hint, None, None, None]);
    // The text stays stored, for lesson collection.
    let stored = read::kv_get(&f.conn, &hint_kv_key(CARD)).unwrap().unwrap();
    assert_eq!(stored["text"], HINT);
}

#[test]
fn a_hinted_attempt_that_ends_on_infrastructure_gives_the_hint_to_the_next_attempt() {
    for (failure, outcome) in [
        (WorkerFailure::Timeout, "timeout_infra"),
        (WorkerFailure::Transient, "transient"),
        (WorkerFailure::LimitReached, "quota_exhausted"),
        (WorkerFailure::ModelUnavailable, "model_unavailable"),
    ] {
        let mut f = Fixture::new(false);
        let clock = Manual(std::cell::Cell::new(Fixed.now()));
        hold_then_hint(&mut f, &clock, HINT);
        f.worker.results = [
            WorkResult::Infra(failure),
            WorkResult::Failed("x".into()),
            WorkResult::Failed("x".into()),
        ]
        .into();
        for _ in 0..3 {
            // Past any infrastructure backoff.
            clock.0.set(clock.now() + 1000.);
            assert!(f.timed(&clock).tick().unwrap(), "{outcome}");
        }
        let a = read::get_attempt(&f.conn, "A4").unwrap().unwrap();
        assert_eq!(a.outcome.as_deref(), Some(outcome));
        let hint = Some(HINT.to_owned());
        assert_eq!(
            hints(&f),
            [None, None, None, hint.clone(), hint, None],
            "{outcome}"
        );
    }
}

#[test]
fn a_hinted_attempt_a_person_stopped_gives_the_hint_to_the_next_attempt() {
    let mut f = Fixture::new(false);
    let clock = Manual(std::cell::Cell::new(Fixed.now()));
    hold_then_hint(&mut f, &clock, HINT);
    // A full stop, lifted before the worker exited, leaves the card ready.
    f.worker.results = [
        WorkResult::Stopped { tree: None },
        blocked(None),
        WorkResult::Failed("x".into()),
    ]
    .into();
    assert!(f.timed(&clock).tick().unwrap());
    let a = read::get_attempt(&f.conn, "A4").unwrap().unwrap();
    assert_eq!(a.outcome.as_deref(), Some("superseded"));
    assert_eq!(f.state(CARD), "ready");
    // A worker that reports blocked has had its turn with the hint.
    assert_eq!(
        run_to_hold(&mut f.timed(&clock)).kind.as_deref(),
        Some("blocked")
    );
    assert_eq!(f.timed(&clock).unhold(CARD, false, None).unwrap(), [CARD]);
    assert!(f.timed(&clock).tick().unwrap());
    let hint = Some(HINT.to_owned());
    assert_eq!(hints(&f), [None, None, None, hint.clone(), hint, None]);
}

#[test]
fn a_second_hint_goes_once_into_the_attempt_after_it() {
    let mut f = Fixture::new(false);
    let clock = Manual(std::cell::Cell::new(Fixed.now()));
    hold_then_hint(&mut f, &clock, HINT);
    hold_then_hint(&mut f, &clock, "use library Y");
    f.worker.results = (0..3).map(|_| WorkResult::Failed("x".into())).collect();
    assert_eq!(
        run_to_hold(&mut f.timed(&clock)).kind.as_deref(),
        Some("strikes")
    );
    let (x, y) = (Some(HINT.to_owned()), Some("use library Y".to_owned()));
    assert_eq!(hints(&f), [None, None, None, x, None, None, y, None, None]);
}

/// The folder choice `4` (edit by hand, DESIGN §25.5) opens, without its files: the engine
/// reads only what the record and the two trees say.
fn open_by_hand(f: &mut Fixture, now: f64) {
    use orch_engine::hold_actions::{WorkspaceSource, record_workspace_opened_with_tree};
    let last = read::list_attempts_for_card(&f.conn, CARD)
        .unwrap()
        .pop()
        .unwrap();
    let source = WorkspaceSource {
        base_sha: Some(&last.base_sha),
        start_tree: Some(&last.start_tree),
        source_tree: last.result_tree.as_deref(),
        attempt: Some(&last.id),
        ..WorkspaceSource::default()
    };
    record_workspace_opened_with_tree(&mut f.conn, CARD, "/tmp/by-hand", &source, now).unwrap();
}

const NOTE: Option<&str> =
    Some("Kept the old format. My token is ghp_abcdefghijklmnopqrstuvwxyz0123456789");

fn hand_in(f: &mut Fixture, tree: &str, now: f64) -> read::AttemptRow {
    use orch_engine::hold_actions::{
        HoldActionOutcome, complete_workspace_fix_with_tree, workspace_kv_key,
    };
    let opened = read::kv_get(&f.conn, &workspace_kv_key(CARD))
        .unwrap()
        .unwrap();
    let from = opened["source_tree"].as_str().unwrap();
    let change = f.git.numstat::<&str>(from, tree, &[]).unwrap();
    assert!(matches!(
        complete_workspace_fix_with_tree(&mut f.conn, CARD, tree, &change, NOTE, &[], now).unwrap(),
        HoldActionOutcome::Applied { .. }
    ));
    let row = read::list_attempts_for_card(&f.conn, CARD).unwrap().pop();
    row.filter(|a| a.offering_id == "human").unwrap()
}

/// Three submitted changes that fail their checks hold the card on strikes. Each check report
/// quotes the worker.
fn hold_on_checks(f: &mut Fixture, clock: &Manual) {
    f.worker.results = (0..3)
        .map(|n| WorkResult::Succeeded {
            tree: one_file(&f.git, "notes.txt", format!("worker {n}\n").as_bytes()),
            served_model: Some("served".into()),
        })
        .collect();
    f.checker.results = (0..3)
        .map(|n| CheckResult::Fail(format!("the worker said {n}")))
        .collect();
    let held = run_to_hold(&mut f.timed(clock));
    assert_eq!(held.kind.as_deref(), Some("strikes"));
}

#[test]
fn a_persons_fix_is_checked_judged_by_another_model_and_merged() {
    let mut f = Fixture::new(false);
    let clock = Manual(std::cell::Cell::new(Fixed.now()));
    hold_on_checks(&mut f, &clock);
    let worker = f.worker.steps[2].0.clone();
    open_by_hand(&mut f, clock.now());
    let fixed = one_file(&f.git, "notes.txt", b"by hand\n");
    let fix = hand_in(&mut f, &fixed, clock.now());
    f.checker.results = [CheckResult::Pass, CheckResult::Pass].into();

    // The model that wrote most of the tree, and the one that answered for it, may not judge.
    let own = [offering("two", &worker), offering("two", "served")];
    f.timed(&clock).with_verifiers(&own).tick().unwrap();
    assert_eq!(f.state(CARD), "judging");
    assert!(!f.timed(&clock).with_verifiers(&own).tick().unwrap());

    let other = [offering("three", "judge")];
    f.judge.results.push_back(pass());
    for _ in 0..3 {
        if f.state(CARD) != "merged" {
            f.timed(&clock).with_verifiers(&other).tick().unwrap();
        }
    }
    assert_eq!(f.state(CARD), "merged");
    let main = f.git.rev_parse(MAIN).unwrap();
    assert_eq!(f.git.tree_of(&main).unwrap(), fixed);
    let verdict = work::latest_verdict_for_card(&f.conn, CARD)
        .unwrap()
        .unwrap();
    assert_eq!(verdict.attempt_id, fix.id);
    assert_eq!(verdict.verifier_offering, other[0].id);
    assert_eq!(verdict.diversity, "cross_vendor");
    assert_eq!(f.worker.steps.len(), 3, "no worker ran again");
    let [brief] = &f.judge.briefs[..] else {
        panic!("{:?}", f.judge.briefs);
    };
    assert!(brief.contains("Kept the old format."), "{brief}");
    assert!(!brief.contains("ghp_"), "{brief}");
}

#[test]
fn after_a_persons_fix_the_next_worker_gets_its_diff_statistics_and_no_earlier_words() {
    use orch_engine::hold_actions::retry_with_hint;
    let mut f = Fixture::new(false);
    let clock = Manual(std::cell::Cell::new(Fixed.now()));
    hold_on_checks(&mut f, &clock);
    assert!(handoff(&f).to_string().contains("the worker said"));
    orch_store::write(&mut f.conn, |tx| {
        let seed = serde_json::json!({"attempt": "A3", "start_tree": f.base, "tree": f.changed});
        orch_store::write::kv_set(tx, &format!("card:{CARD}:resume_seed"), &seed, 1.0)
    })
    .unwrap();
    open_by_hand(&mut f, clock.now());
    let fixed = one_file(&f.git, "notes.txt", b"by hand\n");
    hand_in(&mut f, &fixed, clock.now());

    // The check of the fix breaks, so nothing else is said about it, and the person hands the
    // card back to a worker with a hint.
    f.checker.results = [CheckResult::CardProblem("no such test".into())].into();
    f.timed(&clock).tick().unwrap();
    retry_with_hint(&mut f.conn, CARD, HINT, clock.now()).unwrap();
    f.worker.results = [
        WorkResult::Failed("x".into()),
        WorkResult::Failed("x".into()),
    ]
    .into();
    for _ in 0..2 {
        clock.0.set(clock.now() + 1000.);
        assert!(f.timed(&clock).tick().unwrap());
    }

    let stats = serde_json::json!({"files": 1, "added": 1, "deleted": 1,
        "paths": [{"path": "notes.txt", "added": 1, "deleted": 1}]});
    let next = f.worker.handoffs[3].as_ref().unwrap();
    let note = next["human_change"]["note"].clone();
    let said = note.as_str().unwrap();
    assert!(
        said.starts_with("Kept the old format.") && !said.contains("ghp_"),
        "{said}"
    );
    let mut stats = stats;
    stats["note"] = note;
    assert_eq!(next["human_change"], stats);
    assert_eq!(next["human_hint"], HINT);
    assert!(f.worker.seeds[3].is_none());
    // The attempt after that still learns of it, as one line of the history.
    let later = f.worker.handoffs[4].as_ref().unwrap();
    assert_eq!(later["history"][0]["human_change"], stats);
    for handoff in [next, later] {
        assert!(
            !handoff.to_string().contains("the worker said"),
            "{handoff}"
        );
    }
}

#[test]
fn a_refused_fix_still_tells_the_next_worker_what_the_person_changed() {
    let mut f = Fixture::new(false);
    let clock = Manual(std::cell::Cell::new(Fixed.now()));
    hold_on_checks(&mut f, &clock);
    open_by_hand(&mut f, clock.now());
    let fixed = one_file(&f.git, "notes.txt", b"by hand\n");
    let fix = hand_in(&mut f, &fixed, clock.now());
    f.checker.results = [CheckResult::Pass].into();
    f.judge
        .results
        .push_back(Verdict::new(VerdictValue::Fail, None));
    f.worker.results = [WorkResult::Failed("x".into())].into();
    for _ in 0..3 {
        if f.worker.steps.len() == 3 {
            clock.0.set(clock.now() + 1000.);
            f.timed(&clock).tick().unwrap();
        }
    }
    let verdict = work::latest_verdict_for_card(&f.conn, CARD)
        .unwrap()
        .unwrap();
    assert_eq!((verdict.attempt_id, &*verdict.verdict), (fix.id, "FAIL"));
    let next = f.worker.handoffs[3].as_ref().unwrap();
    assert_eq!(next["last_verdict"]["verdict"], "FAIL");
    assert_eq!(next["human_change"]["files"], 1);
    assert!(!next.to_string().contains("the worker said"), "{next}");
}

#[test]
fn a_folder_handed_in_after_more_worker_attempts_is_the_attempt_that_goes_on() {
    let mut f = Fixture::new(false);
    let clock = Manual(std::cell::Cell::new(Fixed.now()));
    hold_on_checks(&mut f, &clock);
    open_by_hand(&mut f, clock.now());
    clock.0.set(clock.now() + 10.);
    f.timed(&clock).unhold(CARD, false, None).unwrap();
    hold_on_checks(&mut f, &clock);
    clock.0.set(clock.now() + 10.);

    let fixed = one_file(&f.git, "notes.txt", b"by hand\n");
    let fix = hand_in(&mut f, &fixed, clock.now());
    f.checker.results = [CheckResult::Pass, CheckResult::Pass].into();
    f.judge.results.push_back(pass());
    for _ in 0..4 {
        if f.state(CARD) != "merged" {
            f.timed(&clock).tick().unwrap();
        }
    }
    let main = f.git.rev_parse(MAIN).unwrap();
    assert_eq!(f.git.tree_of(&main).unwrap(), fixed);
    let verdict = work::latest_verdict_for_card(&f.conn, CARD)
        .unwrap()
        .unwrap();
    assert_eq!(verdict.attempt_id, fix.id);
}
