//! The decision records of a project (DESIGN.md §10) in the life of a card: which of them an
//! attempt is told of.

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
}

#[test]
fn an_attempt_is_told_of_the_records_that_hold_when_it_starts() {
    let mut f = two_files();
    let header = "scope = [\"*.txt\"]\nexpires = \"2027-06-30\"";
    let decided = with_record(&f.git, &f.base, "0001-old.md", header);
    let decided = with_record(&f.git, &decided, "0002-ui.md", "scope = [\"ui/**\"]");
    let decided = with_record(&f.git, &decided, "0003-odd.md", "scope = \"**\"");
    f.main_has(&decided);
    let failure = || WorkResult::Failed("red".into());
    f.worker.results = [failure(), failure()].into();
    let clock = Manual(std::cell::Cell::new(LAST_DAY));
    assert!(f.timed(&clock).tick().unwrap());
    clock.0.set(LAST_DAY + 86_400.0);
    assert!(f.timed(&clock).tick().unwrap());
    assert_eq!(f.worker.told, [vec!["0001".to_owned()], vec![]]);

    // What is no record is said once of each version of the file.
    let (level, payload) = event(&f, "source_repo");
    assert_eq!(level, "warn");
    assert_eq!(
        payload["paths"],
        serde_json::json!(["docs/decisions/0003-odd.md"])
    );
    let sql = "SELECT count(*) FROM events WHERE kind = 'source_repo'";
    let said: i64 = f.conn.query_row(sql, [], |r| r.get(0)).unwrap();
    assert_eq!(said, 1);
}
