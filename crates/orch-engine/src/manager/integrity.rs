//! The canonical repository's integrity check (DESIGN §7.1, §24.2): a repository that is no
//! longer what was last accepted stops the merge queue and every new attempt until a person
//! resumes. It ends nothing and keeps the manager from no start: the stop has a
//! scope of its own (§27.3 `repo`, [`crate::control::REPOSITORY_STOP_KV_KEY`]).

use orch_store::{Connection, read, write};
use serde_json::{Value, json};

use super::engine::{Error, Result};
use crate::control::{self, ControlError};
use crate::gitops::Canonical;
use crate::mergeq::MAIN_REF;
use crate::phase0::seed;

/// How long a stopped repository waits before the manager looks at it again, so that the
/// person sees what it is like now. Looking never lifts the stop.
pub(super) const LOOK_AGAIN_S: f64 = 30.0;

/// The repository as one look found it.
pub(super) struct Look {
    /// How it differs from what was last accepted: short codes such as
    /// `hooks: added pre-commit` ([`Canonical::check_integrity`]), `main: moved` for a `main` on
    /// a commit the manager did not put there, and `main: removed` for one that is gone.
    pub changes: Vec<String>,
    /// The fingerprint those were read from, which a person's resume accepts, with the commit
    /// of a `main` that was moved. None when the repository could not be read: there is
    /// nothing to accept then.
    pub seen: Option<Value>,
}

/// Compare the repository with its baseline. A missing baseline and a repository that cannot
/// be read are changes too: neither shows that the repository is as it was.
pub(super) fn look(conn: &Connection, git: &Canonical, repo: &str) -> Result<Look> {
    let baseline = read::kv_get(conn, &control::integrity_key(repo))?.filter(Value::is_object);
    let compare = || {
        let seen = git.integrity_baseline()?;
        let changes = match &baseline {
            Some(baseline) => git.integrity_problems(baseline, &seen)?,
            None => vec!["baseline: missing".to_owned()],
        };
        Ok((changes, seen, git.ref_value(MAIN_REF)?))
    };
    // A busy machine can fail one look, and a `main` git failed to look up reads as one that is
    // gone. A person is asked only when the second look says so too.
    let first: std::result::Result<_, crate::gitops::CanonicalError> = compare();
    let seen_well = matches!(&first, Ok((_, _, Some(_))));
    match if seen_well { first } else { compare() } {
        Ok((mut changes, mut seen, main)) => {
            if !seed::is_known_main(conn, repo, main.as_deref())? {
                let how = main.as_ref().map_or("removed", |_| "moved");
                changes.push(format!("main: {how}"));
                seen["main"] = json!(main);
            }
            Ok(Look {
                changes,
                seen: Some(seen),
            })
        }
        Err(e) => Ok(Look {
            changes: vec![format!("unreadable: {}", one_line(&e.to_string()))],
            seen: None,
        }),
    }
}

/// The first line of a git message, short enough for a row.
fn one_line(text: &str) -> String {
    text.lines()
        .next()
        .unwrap_or("")
        .chars()
        .take(200)
        .collect()
}

/// Stop the merge queue and new attempts for what `look` found, until a person resumes.
pub(super) fn stop(conn: &mut Connection, repo: &str, look: &Look, now: f64) -> Result<()> {
    write(conn, |tx| {
        control::stop_for_repository(tx, repo, &look.changes, look.seen.as_ref(), now)
            .map(drop)
            .map_err(|e| match e {
                ControlError::Store(e) => e,
                _ => orch_store::StoreError::Invalid("cannot record the repository stop"),
            })
    })?;
    Ok(())
}

/// Look at the repository and stop for what changed. Whether work on it may go on: not while
/// an earlier stop still waits for a person either. Such a stop is kept up to date, so that
/// the person sees and accepts the repository as it is now, even once it is as it was.
///
/// # Errors
/// A database failure.
pub(super) fn intact(conn: &mut Connection, git: &Canonical, repo: &str, now: f64) -> Result<bool> {
    let look = look(conn, git, repo)?;
    if look.changes.is_empty() && !control::repository_changed(conn)? {
        return Ok(true);
    }
    stop(conn, repo, &look, now)?;
    Ok(false)
}

/// Take the first baseline of a repository that no attempt has touched. Later a missing one
/// is a stop ([`look`]): a new one would accept whatever the attempts left.
pub(super) fn first_baseline(
    conn: &mut Connection,
    git: &Canonical,
    repo: &str,
    now: f64,
) -> Result<()> {
    let key = control::integrity_key(repo);
    if read::kv_get(conn, &key)?.is_some() || attempted(conn, repo)? {
        return Ok(());
    }
    let baseline = git.integrity_baseline()?;
    write(conn, |tx| {
        orch_store::write::kv_set(tx, &key, &baseline, now)
    })?;
    Ok(())
}

/// [`first_baseline`] and [`intact`], for what works on the repository between two steps.
///
/// # Errors
/// As those.
pub(crate) fn repository_intact(
    conn: &mut Connection,
    git: &Canonical,
    repo: &str,
    now: f64,
) -> Result<bool> {
    first_baseline(conn, git, repo, now)?;
    intact(conn, git, repo, now)
}

fn attempted(conn: &Connection, repo: &str) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM attempts JOIN cards ON cards.id = attempts.card_id \
         WHERE cards.repo_id = ?1)",
        [repo],
        |r| r.get(0),
    )
    .map_err(|e| Error::Store(e.into()))
}

#[cfg(test)]
mod tests {
    use super::super::resident::tests::{commit_main, registered};
    use super::super::runtime;
    use super::*;
    use crate::gitops::{Git, GitOptions};

    type Test<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    /// A registered repository whose baseline is gone.
    fn unmarked(root: &std::path::Path) -> Test<(Canonical, Connection)> {
        let paths = registered(root)?;
        let conn = orch_store::open(paths.db())?;
        let git = runtime::registered(&paths, &conn, "R1")?;
        conn.execute("DELETE FROM kv WHERE key = 'repo:R1:integrity'", [])?;
        Ok((git, conn))
    }

    #[test]
    fn missing_baseline_after_an_attempt_stops() -> Test {
        let tmp = tempfile::tempdir()?;
        let (git, mut conn) = unmarked(tmp.path())?;
        conn.execute(
            "INSERT INTO attempts (id, card_id, lineage_id, role, offering_id, host_id, base_sha,
                                   start_tree, started_at)
             VALUES ('A1', 'C00001', 'L1', 'chore', 'o', 'local', 'b', 't', 1)",
            [],
        )?;
        first_baseline(&mut conn, &git, "R1", 2.0)?;
        assert!(read::kv_get(&conn, &control::integrity_key("R1"))?.is_none());
        assert!(!intact(&mut conn, &git, "R1", 2.0)?);
        assert!(control::repository_changed(&conn)?);
        Ok(())
    }

    #[test]
    fn a_repository_no_attempt_touched_gets_its_first_baseline() -> Test {
        let tmp = tempfile::tempdir()?;
        let (git, mut conn) = unmarked(tmp.path())?;
        first_baseline(&mut conn, &git, "R1", 2.0)?;
        assert!(intact(&mut conn, &git, "R1", 2.0)?);
        Ok(())
    }

    /// Git says 1 as well for a ref it cannot read just now.
    #[test]
    fn one_failed_look_at_main_is_not_a_main_that_is_gone() -> Test {
        let tmp = tempfile::tempdir()?;
        let paths = registered(tmp.path())?;
        let mut conn = orch_store::open(paths.db())?;
        let git = runtime::registered(&paths, &conn, "R1")?;
        commit_main(&git, "a.txt", "a\n")?;
        let main = git.ref_value(MAIN_REF)?;
        write(&mut conn, |tx| seed::remember_main(tx, "R1", &[main], 1.0))?;
        // A git that ends one lookup of main with the code in `fault`.
        let (fake, fault) = (tmp.path().join("fake-git"), tmp.path().join("fault"));
        let script = format!(
            "#!/bin/sh\ncase \"$*\" in *'--quiet {MAIN_REF}'*)\n\
             if code=$(cat '{0}' 2>/dev/null); then rm '{0}'; exit \"$code\"; fi;; esac\n\
             exec git \"$@\"\n",
            fault.display()
        );
        crate::test_program::install(&fake, &script);
        let opts = GitOptions {
            binary: Some(fake),
            ..GitOptions::default()
        };
        let flaky = Canonical::new(Git::new(&tmp.path().join("none"), opts)?, &git.path);
        for code in ["1", "128"] {
            std::fs::write(&fault, code)?;
            let now = look(&conn, &flaky, "R1")?;
            assert!(!fault.exists());
            assert_eq!(now.changes, Vec::<String>::new(), "{code}");
        }
        git.delete_ref(MAIN_REF, None)?;
        assert_eq!(look(&conn, &flaky, "R1")?.changes, ["main: removed"]);
        Ok(())
    }

    #[test]
    fn a_repository_that_cannot_be_read_stops_and_offers_nothing_to_accept() -> Test {
        let tmp = tempfile::tempdir()?;
        let paths = registered(tmp.path())?;
        let mut conn = orch_store::open(paths.db())?;
        let git = runtime::registered(&paths, &conn, "R1")?;
        let config = git.path.join("config");
        let sound = std::fs::read(&config)?;
        std::fs::write(&config, "[core\n")?;
        assert!(!intact(&mut conn, &git, "R1", 2.0)?);
        let before = read::kv_get(&conn, &control::integrity_key("R1"))?;
        let resume = |conn: &mut Connection, now| {
            write(conn, |tx| {
                control::resume(tx, "repo", Some("R1"), now).expect("resume");
                Ok(())
            })
        };
        resume(&mut conn, 3.0)?;
        assert_eq!(read::kv_get(&conn, &control::integrity_key("R1"))?, before);
        assert!(!intact(&mut conn, &git, "R1", 4.0)?);
        // Repaired by hand, it is what was accepted before.
        std::fs::write(&config, sound)?;
        resume(&mut conn, 5.0)?;
        assert!(intact(&mut conn, &git, "R1", 6.0)?);
        Ok(())
    }
}
