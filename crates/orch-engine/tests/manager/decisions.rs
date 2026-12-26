//! The decision records of a project (DESIGN.md §10) in the life of a card: which of them an
//! attempt is told of, and what it is held to until it is merged.

use orch_engine::cards::Why;

use super::*;

/// 2027-06-30, the last day of the records that run out.
const LAST_DAY: f64 = 1_814_313_600.0;

/// `tree` with a record in `docs/decisions/`.
fn with_record(git: &Canonical, tree: &str, name: &str, header: &str) -> String {
    let text = format!("+++\n{header}\n+++\n# {name}\n");
    with_file(
        git,
        tree,
        &format!("docs/decisions/{name}"),
        text.as_bytes(),
    )
}

fn with_file(git: &Canonical, tree: &str, path: &str, contents: &[u8]) -> String {
    let mut entries = git.ls_tree(tree).unwrap();
    let file = git.ls_tree(&one_file(git, "file", contents)).unwrap();
    entries.insert(path.into(), file.into_values().next().unwrap());
    git.write_tree(&entries).unwrap()
}

/// A card that may change `notes.txt` and `more.txt`.
fn two_files() -> Fixture {
    let mut spec = chore(CARD);
    spec.owns_paths.push("more.txt".into());
    Fixture::with_cards(&[(CARD, spec)])
}

impl Fixture {
    fn main_has(&self, tree: &str) {
        self.git.set_ref(MAIN, &self.next_commit(tree)).unwrap();
    }

    /// Whether nothing is held.
    fn goes_on(&self) -> bool {
        let held = "SELECT count(*) FROM cards WHERE state = 'held'";
        self.conn.query_row(held, [], |r| r.get(0)) == Ok(0)
    }

    fn strikes(&self) -> usize {
        work::open_strikes(&self.conn, "L1").unwrap().len()
    }
}

#[test]
fn a_rule_that_comes_to_main_meanwhile_sends_the_card_back_without_a_strike() {
    let mut f = two_files();
    let header = "scope = [\"*.txt\"]\nforbid_paths = [\"notes.txt\"]";
    let decided = with_record(&f.git, &f.base, "0001-notes.md", header);
    f.judge.concurrent_main = Some(f.next_commit(&decided));
    let second = with_file(&f.git, &decided, "more.txt", b"draft\n");
    f.worker.results = [f.changed.clone(), second.clone()]
        .map(|tree| WorkResult::Succeeded {
            tree,
            served_model: None,
        })
        .into();
    f.checker.results = [CheckResult::Pass, CheckResult::Pass, CheckResult::Pass].into();
    f.judge.results = [pass(), pass()].into();
    for _ in 0..12 {
        f.engine().tick().unwrap();
        assert_eq!(f.strikes(), 0);
        if f.state(CARD) == "merged" {
            break;
        }
    }

    assert_eq!(f.state(CARD), "merged");
    assert_eq!(f.git.tree_of(MAIN).unwrap(), second);
    let first = work::get_merge(&f.conn, "M1").unwrap().unwrap();
    assert_eq!(first.status, "failed");
    // The checks never ran on the first change again, and its next worker knows why.
    assert_eq!(f.checker.rechecks, [second]);
    assert_eq!(f.worker.told, [vec![], vec!["0001".to_owned()]]);
    let handoff = f.worker.handoffs[1].as_ref().expect("a handoff");
    let check = &handoff["checks"][0];
    assert!(
        check["detail"].as_str().unwrap().contains("decision 0001"),
        "{handoff}"
    );
    assert_eq!(check["stage"], "nonexec");
}

const STORE: &str = "tests/test_store.py";
const MORE: &str = "tests/test_more.py";

/// A build card that may change `notes.txt`, and the test card that writes its two test files.
/// The worker writes `first`, then the build on it.
fn a_build_and_its_tests() -> (Fixture, String) {
    let paths = vec![STORE.to_owned(), MORE.to_owned()];
    let mut test = CardSpec::new("tests", CardKind::Test, "Tests", "Add tests");
    test.owns_paths.clone_from(&paths);
    let mut build = CardSpec::new("build", CardKind::Build, "Notes", "Write the notes");
    build.owns_paths.push("notes.txt".into());
    build.acceptance = Some(Acceptance {
        card: SIBLING.into(),
        paths,
        test_ids: vec!["test_more".into()],
    });
    let mut f = Fixture::with_cards(&[(CARD, build), (SIBLING, test)]);
    let first = with_file(&f.git, &f.base, STORE, b"store\n");
    let first = with_file(&f.git, &first, MORE, b"more\n");
    f.writes(&first);
    (f, first)
}

impl Fixture {
    /// The next two attempts write the tests of `tests` and the build on them, and both pass.
    fn writes(&mut self, tests: &str) {
        let built = with_file(&self.git, tests, "notes.txt", b"draft\n");
        for tree in [tests.to_owned(), built] {
            let served_model = None;
            let done = WorkResult::Succeeded { tree, served_model };
            self.worker.results.push_back(done);
            self.checker.results.push_back(CheckResult::Pass);
            self.judge.results.push_back(pass());
        }
    }

    #[track_caller]
    fn run_to(&mut self, state: &str) {
        self.run_until(|f| f.state(CARD) == state);
    }

    #[track_caller]
    fn run_until(&mut self, done: impl Fn(&Self) -> bool) {
        for _ in 0..16 {
            if done(self) {
                return;
            }
            self.engine().tick().unwrap();
            assert!(self.goes_on());
            assert_eq!(self.strikes(), 0);
        }
        panic!("the cards do not move on");
    }
}

/// The scope of the build does not reach the rule: only its test card may write the tests.
#[test]
fn tests_that_a_new_rule_forbids_are_made_again_and_not_merged() {
    let (mut f, _) = a_build_and_its_tests();
    let header = format!("scope = [\"tests/**\"]\nforbid_paths = [\"{STORE}\"]");
    let decided = with_record(&f.git, &f.base, "0001-store.md", &header);
    f.judge.concurrent_main = Some(f.next_commit(&decided));
    let second = with_file(&f.git, &decided, MORE, b"more\n");
    f.writes(&second);
    f.checker.results.push_back(CheckResult::Pass);
    f.run_to("merged");

    let merged = with_file(&f.git, &second, "notes.txt", b"draft\n");
    assert_eq!(f.git.tree_of(MAIN).unwrap(), merged);
    assert_eq!(f.checker.rechecks, [merged]);
    let first = work::get_merge(&f.conn, "M1").unwrap().unwrap();
    assert_eq!(first.status, "failed");
    // The next worker of the tests is told of the rule, and why they are written again.
    let none: Vec<String> = vec![];
    let rule = vec!["0001".to_owned()];
    assert_eq!(f.worker.told, [none.clone(), none.clone(), rule, none]);
    let handoff = f.worker.handoffs[2].as_ref().expect("a handoff");
    let detail = handoff["checks"][0]["detail"].as_str().unwrap();
    assert!(detail.contains("decision 0001"), "{handoff}");
}

#[test]
fn tests_that_main_has_already_are_not_stopped_by_a_new_rule() {
    let (mut f, first) = a_build_and_its_tests();
    let header = format!("scope = [\"**\"]\nforbid_paths = [\"{STORE}\"]");
    let decided = with_record(&f.git, &f.base, "0001-store.md", &header);
    let decided = with_file(&f.git, &decided, STORE, b"store\n");
    f.judge.concurrent_main = Some(f.next_commit(&decided));
    f.checker.results.push_back(CheckResult::Pass);
    f.run_to("merged");
    assert_eq!(f.worker.told.len(), 2);
    let entries = f.git.ls_tree(MAIN).unwrap();
    let pinned = f.git.ls_tree(&first).unwrap();
    for path in [STORE, MORE] {
        let path = std::ffi::OsStr::new(path);
        assert_eq!(entries.get(path), pinned.get(path));
    }
}

/// Builds share a test card, so its tests can be made again while another build is at work.
#[test]
fn work_on_tests_that_were_made_again_starts_over_without_a_strike() {
    use orch_engine::acceptance::{PinInput, pin, pin_ref};
    for state in ["checking", "judging", "queued"] {
        for pinned in [false, true] {
            let (mut f, first) = a_build_and_its_tests();
            f.run_to("judging");
            let second = with_file(&f.git, &first, MORE, b"other\n");
            let base = f.git.rev_parse(MAIN).unwrap();
            f.git.delete_ref(&pin_ref(SIBLING).unwrap(), None).unwrap();
            let input = PinInput {
                card_id: SIBLING,
                base_commit: &base,
                test_result_tree: &second,
                acceptance_paths: &[STORE.to_owned(), MORE.to_owned()],
                lock: None,
            };
            let new = pinned.then(|| pin(&f.git, &input).unwrap());
            orch_store::write(&mut f.conn, |tx| {
                let now = Fixed.now();
                work::set_card_state(tx, CARD, state, None, now)?;
                if state == "queued" {
                    work::enqueue_merge(tx, "R1", CARD, None, now)?;
                }
                if let Some(new) = &new {
                    return work::set_acceptance(
                        tx,
                        SIBLING,
                        &new.git_ref,
                        &new.hashes_record(),
                        now,
                    );
                }
                let drop =
                    "UPDATE cards SET acceptance_ref = NULL, acceptance_hashes = '[]' WHERE id = ?";
                tx.execute(drop, [SIBLING])?;
                // Its worker does not come into this test.
                work::set_card_state(tx, SIBLING, "waiting_env", None, now)?;
                Ok(())
            })
            .unwrap();
            let judged = f.judge.told.len();
            f.engine().tick().unwrap();
            assert_eq!(f.state(CARD), "waiting", "{state} {pinned}");
            assert_eq!(f.strikes(), 0);
            assert_eq!(f.judge.told.len(), judged, "{state} {pinned}");
            if state == "queued" {
                let row = work::get_merge(&f.conn, "M1").unwrap().unwrap();
                assert_eq!(row.status, "failed");
            }
        }
    }
}

/// Tests that nobody took back but that cannot be read are trouble of the manager.
#[test]
fn a_build_whose_pinned_tests_are_gone_is_not_judged_and_not_started_over() {
    let (mut f, _) = a_build_and_its_tests();
    f.run_to("judging");
    let pin = orch_engine::acceptance::pin_ref(SIBLING).unwrap();
    f.git.delete_ref(&pin, None).unwrap();
    let judged = f.judge.told.len();
    f.engine().tick().unwrap();
    assert_eq!(f.state(CARD), "held");
    assert_eq!(f.judge.told.len(), judged);
}

/// The queue passes over a build until its test card is pinned, so that card starts although the
/// build is queued in its lineage. The build merges as it is when its own tests stay the same.
#[test]
fn a_queued_build_does_not_keep_its_tests_from_being_made_again() {
    const QUEUED: &str = "C00003";
    const OTHER: &str = "tests/test_other.py";
    for same in [true, false] {
        let test = |paths: &[&str]| Acceptance {
            card: SIBLING.into(),
            paths: paths.iter().map(|&p| p.to_owned()).collect(),
            test_ids: vec!["test_more".into()],
        };
        let mut tests = CardSpec::new("tests", CardKind::Test, "Tests", "Add tests");
        tests.owns_paths = [STORE, MORE, OTHER].map(str::to_owned).into();
        let build = |path: &str, tests| {
            let mut spec = CardSpec::new(path, CardKind::Build, "Notes", "Write the notes");
            spec.owns_paths.push(path.into());
            spec.depends_on.push(SIBLING.into());
            spec.acceptance = Some(tests);
            spec
        };
        let mut f = Fixture::with_cards(&[
            (SIBLING, tests),
            (CARD, build("notes.txt", test(&[STORE, MORE]))),
            (QUEUED, build("other.txt", test(&[OTHER]))),
        ]);
        // The other build starts later in a lineage of its own, so both are at work at once.
        orch_store::write(&mut f.conn, |tx| {
            work::insert_lineage(tx, "L2", "R1", &["notes.txt".into()], &[], Fixed.now())?;
            let later = "UPDATE cards SET lineage_id = 'L2', created_at = 1235.0 WHERE id = ?";
            tx.execute(later, [CARD])?;
            Ok(())
        })
        .unwrap();

        let tree = |base: &str, files: &[(&str, &str)]| {
            files.iter().fold(base.to_owned(), |tree, (path, text)| {
                with_file(&f.git, &tree, path, text.as_bytes())
            })
        };
        let (store, more, old) = ((STORE, "store\n"), (MORE, "more\n"), (OTHER, "other\n"));
        let new = (OTHER, if same { "other\n" } else { "another\n" });
        let (notes, other) = (("notes.txt", "draft\n"), ("other.txt", "draft\n"));
        let header = format!("scope = [\"tests/**\"]\nforbid_paths = [\"{STORE}\"]");
        let decided = with_record(&f.git, &f.base, "0001-store.md", &header);
        let mut results = vec![
            tree(&f.base, &[store, more, old]),
            tree(&f.base, &[old, other]),
            tree(&f.base, &[store, more, notes]),
            tree(&decided, &[more, new]),
        ];
        let merged = tree(&decided, &[more, new, notes, other]);
        if same {
            // The queued build is merged by the time the other one starts again.
            results.push(merged.clone());
        } else {
            results.push(tree(&decided, &[new, other]));
            results.push(tree(&decided, &[more, notes]));
        }
        f.judge.concurrent_main = Some(f.next_commit(&decided));
        let attempts = results.len();
        f.worker.results = (results.into_iter())
            .map(|tree| WorkResult::Succeeded {
                tree,
                served_model: None,
            })
            .collect();
        f.checker.results = (0..16).map(|_| CheckResult::Pass).collect();
        f.judge.results = (0..16).map(|_| pass()).collect();

        // Its first try to merge waits, and the other build tries before it.
        let backoff = |f: &mut Fixture, not_before| {
            let retry = work::CardRetry {
                not_before,
                ..Default::default()
            };
            orch_store::write(&mut f.conn, |tx| {
                work::save_card_retry(tx, QUEUED, &retry, Fixed.now())
            })
            .unwrap();
        };
        f.run_until(|f| f.state(QUEUED) == "judging");
        backoff(&mut f, Fixed.now() + 30.0);
        f.run_until(|f| {
            let tried = work::get_merge(&f.conn, "M2").unwrap();
            tried.is_some_and(|row| row.status == "failed")
        });
        let states = [SIBLING, CARD, QUEUED].map(|id| f.state(id));
        assert_eq!(states, ["ready", "waiting", "queued"]);
        backoff(&mut f, 0.0);
        f.run_until(|f| [CARD, QUEUED].iter().all(|id| f.state(id) == "merged"));
        assert_eq!(f.git.tree_of(MAIN).unwrap(), merged, "{same}");
        assert_eq!(f.worker.told.len(), attempts, "{same}");
    }
}

#[test]
fn an_attempt_is_held_to_the_records_that_held_when_it_started() {
    let mut f = two_files();
    let header = "scope = [\"*.txt\"]\nexpires = \"2027-06-30\"\nforbid_paths = [\"old/**\"]";
    let decided = with_record(&f.git, &f.base, "0001-old.md", header);
    let elsewhere = with_record(&f.git, &decided, "0002-ui.md", "scope = [\"ui/**\"]");
    f.main_has(&elsewhere);
    let changed = with_file(&f.git, &elsewhere, "notes.txt", b"draft\n");
    f.worker.results = [
        WorkResult::Succeeded {
            tree: changed,
            served_model: None,
        },
        blocked(None),
    ]
    .into();
    f.checker.results = [CheckResult::Pass, CheckResult::Fail("red".into())].into();
    f.judge.results.push_back(pass());
    let clock = Manual(std::cell::Cell::new(LAST_DAY));
    assert!(f.timed(&clock).tick().unwrap());

    // Another manager checks it after the record ran out and another one came to main.
    clock.0.set(LAST_DAY + 86_400.0);
    f.main_has(&with_record(
        &f.git,
        &elsewhere,
        "0003-all.md",
        "scope = [\"**\"]",
    ));
    for _ in 0..8 {
        if f.worker.told.len() == 2 {
            break;
        }
        f.timed(&clock).tick().unwrap();
    }
    let first = vec!["0001".to_owned()];
    assert_eq!(f.checker.rechecks.len(), 1);
    assert_eq!(f.checker.against, [first.clone(), first.clone()]);
    // The judge's rules on a fix ask for those of the attempt that would make it.
    assert_eq!(f.judge.told, [["0003"]]);
    assert_eq!(f.worker.told, [first, vec!["0003".to_owned()]]);
}

#[test]
fn a_card_whose_wildcard_a_rule_forbids_does_not_start() {
    let mut spec = chore(CARD);
    spec.owns_paths = vec!["src/old*.py".into()];
    let mut f = Fixture::with_cards(&[(CARD, spec)]);
    let header = "scope = [\"**\"]\nforbid_paths = [\"src/*.py\"]";
    f.main_has(&with_record(&f.git, &f.base, "0001-src.md", header));
    let hold = run_to_hold(&mut f.engine());
    assert_eq!(hold.kind.as_deref(), Some("card_problem"));
    assert!(f.worker.told.is_empty());
}

#[test]
fn a_card_that_may_change_only_what_is_forbidden_waits_for_a_person() {
    let mut f = two_files();
    let header = |path| format!("scope = [\"**\"]\nforbid_paths = [\"{path}\"]");
    let decided = with_record(&f.git, &f.base, "0001-notes.md", &header("notes.txt"));
    let decided = with_record(&f.git, &decided, "0002-more.md", &header("more.txt"));
    let decided = with_record(&f.git, &decided, "0003-odd.md", "scope = \"**\"");
    f.main_has(&decided);
    let hold = run_to_hold(&mut f.engine());
    assert_eq!(hold.kind.as_deref(), Some("card_problem"));
    let card = read::get_card(&f.conn, CARD).unwrap().unwrap();
    assert_eq!(
        card.hold_reason.as_deref(),
        Some("decision 0001, 0002 forbids every path the card may change")
    );
    assert!(f.worker.told.is_empty());

    // A card like it is not taken in any more, but the plan card that replaces a decision is.
    let refused = |f: &mut Fixture, kind| {
        let mut spec = CardSpec::new("again", kind, "Again", "Write notes");
        spec.owns_paths.push("notes.txt".into());
        let result = f.engine().add_cards("G1", &[spec]).unwrap();
        let why = result.errors.into_iter().map(|e| e.why);
        why.filter(|why| matches!(why, Why::ForbiddenByDecision(n) if n == "0001"))
            .count()
    };
    assert_eq!(refused(&mut f, CardKind::Chore), 1);
    assert_eq!(refused(&mut f, CardKind::Plan), 0);

    // Nor one whose wildcard lies within a forbidden one.
    let mut spec = CardSpec::new("part", CardKind::Chore, "Part", "Write notes");
    spec.owns_paths.push("not*.txt".into());
    let hidden = with_record(&f.git, &decided, "0004-txt.md", &header("*.txt"));
    f.main_has(&hidden);
    let result = f.engine().add_cards("G1", &[spec]).unwrap();
    let mut why = result.errors.into_iter().map(|e| e.why);
    assert!(why.any(|why| matches!(why, Why::ForbiddenByDecision(n) if n == "0004")));
    f.main_has(&decided);

    // What is no record is said once of each version of the file.
    let (level, payload) = event(&f, "source_repo");
    assert_eq!(level, "warn");
    assert_eq!(
        payload["paths"],
        serde_json::json!(["docs/decisions/0003-odd.md"])
    );
    let said = |f: &Fixture| -> i64 {
        let sql = "SELECT count(*) FROM events WHERE kind = 'source_repo'";
        f.conn.query_row(sql, [], |r| r.get(0)).unwrap()
    };
    f.engine().unhold(CARD, true, Some("look again")).unwrap();
    run_to_hold(&mut f.engine());
    assert_eq!(said(&f), 1);
    f.main_has(&with_record(&f.git, &decided, "0003-odd.md", "scope = 1"));
    f.engine().unhold(CARD, false, None).unwrap();
    run_to_hold(&mut f.engine());
    assert_eq!(said(&f), 2);
}
