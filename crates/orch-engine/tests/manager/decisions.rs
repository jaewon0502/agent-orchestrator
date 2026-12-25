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
