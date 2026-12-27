//! Durable half of the merge queue (§2.1, §9.1). Drive the same commit and
//! recovery machines as the exhaustive model. No git operation runs in a write
//! transaction: in particular COMMITTING must be durable before update-ref.

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use orch_mergeq::{
    CasResult, Commit, CommitOutcome, Next, Observation, Record, RecoveryKind, Request,
    RequeueReason, Settle, Step, Unexpected,
};
use orch_store::work::{self, Hold, HoldFingerprint, MergeMove, MergeRow};
use orch_store::{Connection, StoreError, Transaction, read, write};
use serde_json::{Value, json};

use crate::events::{self, EmitError, Level};
use crate::gitops::{Canonical, CanonicalError, LockError, RepoLock, Run, check_oid};
use crate::mergeq::{Candidate, REASON_PATHS_MAX};
use crate::redact::redact;
use crate::router::Diversity;

const COMMIT_LOCK_TIMEOUT: Duration = Duration::from_secs(5);

/// Failure to complete a merge or settle a pending record.
#[derive(Debug)]
pub enum CommitError {
    Store(StoreError),
    Git(CanonicalError),
    Lock(LockError),
    Protocol(Unexpected),
    Invalid(&'static str),
}

impl fmt::Display for CommitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(e) => e.fmt(f),
            Self::Git(e) => e.fmt(f),
            Self::Lock(e) => e.fmt(f),
            Self::Protocol(e) => e.fmt(f),
            Self::Invalid(s) => f.write_str(s),
        }
    }
}

impl std::error::Error for CommitError {}

impl From<StoreError> for CommitError {
    fn from(e: StoreError) -> Self {
        Self::Store(e)
    }
}

impl From<CanonicalError> for CommitError {
    fn from(e: CanonicalError) -> Self {
        Self::Git(e)
    }
}

type Result<T> = std::result::Result<T, CommitError>;

fn queued(conn: &Connection, id: &str, candidate: &Candidate) -> Result<MergeRow> {
    if !conn.is_autocommit() {
        return Err(CommitError::Invalid("merge inside a transaction"));
    }
    let row = work::get_merge(conn, id)?.ok_or_else(|| StoreError::NotFound {
        what: "merge",
        key: id.to_owned(),
    })?;
    if row.card_id != candidate.card_id {
        return Err(CommitError::Invalid("candidate belongs to another card"));
    }
    if row.status != "queued" {
        return Err(CommitError::Invalid("merge is not queued"));
    }
    Ok(row)
}

fn emit(
    tx: &Transaction<'_>,
    row: &MergeRow,
    kind: &str,
    level: Level,
    payload: Value,
    now: f64,
) -> std::result::Result<(), StoreError> {
    let subjects = BTreeMap::from([
        ("repo".into(), row.repo_id.clone()),
        ("card".into(), row.card_id.clone()),
        ("merge".into(), row.id.clone()),
    ]);
    let payload = payload.as_object().expect("object literal");
    events::emit(tx, kind, level, &subjects, payload, now).map_err(|e| match e {
        EmitError::Store(e) => e,
        _ => StoreError::Invalid("invalid merge event"),
    })?;
    Ok(())
}

/// A conflict calls for another attempt, without a strike. Only an end-to-end
/// test's immutable pin needs a new plan instead, with a DN-02 fingerprint.
pub(super) fn record_conflict(
    conn: &mut Connection,
    merge_id: &str,
    candidate: &Candidate,
    fingerprint: Option<&HoldFingerprint>,
    handoff: Option<super::handoff::Handoff>,
    now: f64,
) -> Result<()> {
    if candidate.ok() {
        return Err(CommitError::Invalid("candidate has no conflict"));
    }
    let row = queued(conn, merge_id, candidate)?;
    let count = candidate.conflicts.len();
    let shown = count.min(REASON_PATHS_MAX);
    let mut paths = redact(&candidate.conflicts[..shown].join(", "));
    if count > shown {
        paths.push_str(&format!(" and {} more", count - shown));
    }
    write(conn, |tx| {
        let (reason, level) = if candidate.end_to_end {
            let reason =
                format!("end-to-end tests conflict with main and need replanning: {paths}");
            let hold = Hold {
                kind: Some("card_problem"),
                fingerprint,
                facts: None,
            };
            work::hold_card(tx, &row.card_id, &reason, &hold, now)?;
            (reason, Level::Warn)
        } else {
            work::set_card_state(tx, &row.card_id, "ready", Some(&["merging", "queued"]), now)?;
            (
                format!("conflict with main, retry on the new main without a strike: {paths}"),
                Level::Info,
            )
        };
        // The next attempt is judged on its own tree, like the reference's cleared
        // judge state after a conflict.
        orch_store::write::kv_set(
            tx,
            &format!("card:{}:judge_target", row.card_id),
            &Value::Null,
            now,
        )?;
        if let Some(h) = handoff {
            h.save(tx, &reason, now)?;
        }
        let change = MergeMove {
            status: "conflict",
            reason: Some(&reason),
            ..MergeMove::default()
        };
        work::set_merge_status(tx, merge_id, &change, now)?;
        let payload = json!({"paths": count, "main": candidate.main_old});
        emit(tx, &row, "merge_conflict", level, payload, now)
    })?;
    Ok(())
}

fn lock(git: &Canonical) -> Result<Option<RepoLock>> {
    match git.lock(COMMIT_LOCK_TIMEOUT) {
        Ok(guard) => Ok(Some(guard)),
        Err(LockError::Busy(_)) => Ok(None),
        Err(e) => Err(CommitError::Lock(e)),
    }
}

/// Keep the end of git's first diagnostic: that is where a stale ref lock
/// and the OS error are named. Event payloads currently require ASCII input.
fn git_detail(err: Option<&CanonicalError>) -> String {
    let Some(CanonicalError::Git(err)) = err else {
        return String::new();
    };
    let line = err
        .stderr_tail
        .lines()
        .map(str::trim)
        .find(|s| !s.is_empty())
        .unwrap_or("");
    let text = redact(line);
    let ascii: String = text.chars().filter(char::is_ascii).collect();
    match ascii.len() {
        0 => String::new(),
        1..=160 => format!(" ({ascii})"),
        n => format!(" (...{})", &ascii[n - 157..]),
    }
}

fn requeue(
    conn: &mut Connection,
    row: &MergeRow,
    reason: RequeueReason,
    cas_error: Option<&CanonicalError>,
    now: f64,
) -> Result<()> {
    use RequeueReason as R;
    let text = match reason {
        R::MainMoved => "main changed after candidate creation, rebuild".to_owned(),
        R::CasLost => "main changed just before merge, rebuild".to_owned(),
        R::GitError => format!("git could not advance main{}", git_detail(cas_error)),
        R::RecoveredRetry => "interrupted merge, retry on the same main".to_owned(),
        R::RecoveredRebuild {
            main_missing: false,
        } => "interrupted merge, rebuild on the new main".to_owned(),
        R::RecoveredRebuild { main_missing: true } => {
            "interrupted merge, main is missing".to_owned()
        }
    };
    let level = match reason {
        R::MainMoved | R::CasLost => Level::Info,
        _ => Level::Warn,
    };
    write(conn, |tx| {
        let change = MergeMove {
            status: "queued",
            reason: Some(&text),
            ..MergeMove::default()
        };
        work::set_merge_status(tx, &row.id, &change, now)?;
        work::set_card_state(tx, &row.card_id, "queued", Some(&["merging"]), now)?;
        let mut payload = json!({"state": "queued", "reason": text});
        if matches!(reason, R::RecoveredRetry | R::RecoveredRebuild { .. }) {
            payload["recovered"] = json!(true);
        }
        emit(tx, row, "card_state", level, payload, now)
    })?;
    Ok(())
}

struct Merge<'a> {
    conn: &'a mut Connection,
    git: &'a Canonical,
    row: &'a MergeRow,
    main_ref: &'a str,
    now: f64,
}

impl Merge<'_> {
    fn merged(
        &mut self,
        commit: &str,
        main_old: Option<&str>,
        recovered: bool,
        already_in_main: bool,
    ) -> Result<()> {
        let row = self.row;
        let now = self.now;
        // A person can have dropped the old candidate of a merge that is recovered.
        let tree = self.git.tree_of(commit).ok();
        write(self.conn, |tx| {
            if let Some(tree) = &tree {
                super::guards::merged(tx, &row.repo_id, tree, now)?;
            }
            let change = MergeMove {
                status: "merged",
                no_commit: already_in_main,
                ..MergeMove::default()
            };
            work::set_merge_status(tx, &row.id, &change, now)?;
            work::set_card_state(tx, &row.card_id, "merged", None, now)?;
            let mut payload = json!({"commit": commit, "main_old": main_old});
            if recovered {
                payload["recovered"] = json!(true);
            }
            if already_in_main {
                payload["already_in_main"] = json!(true);
            }
            // A merge that another company's model did not judge is a notice (§8.4, §11.3).
            let judged = work::last_pass_diversity(tx, &row.card_id)?;
            let mut level = Level::Info;
            if let Some(diversity) = judged.filter(|d| d != Diversity::CrossVendor.as_str()) {
                payload["diversity"] = json!(diversity);
                level = Level::Warn;
            }
            emit(tx, row, "merged", level, payload, now)
        })?;
        // Best effort under the same lock. A later disk cleanup can retry it.
        let attempts = read::list_attempts_for_card(self.conn, &row.card_id)?;
        let ids: Vec<_> = attempts.iter().map(|a| a.id.as_str()).collect();
        let _ = self.git.drop_wip_refs(&ids);
        Ok(())
    }

    fn record(&mut self, record: Record<String>, cas_error: Option<&CanonicalError>) -> Result<()> {
        match record {
            Record::Committing {
                candidate,
                expected_old,
            } => {
                let change = MergeMove {
                    status: "committing",
                    candidate_sha: Some(&candidate),
                    expected_old_sha: Some(&expected_old),
                    ..MergeMove::default()
                };
                write(self.conn, |tx| {
                    work::set_merge_status(tx, &self.row.id, &change, self.now)
                })?;
                Ok(())
            }
            Record::Requeued { reason } => {
                requeue(self.conn, self.row, reason, cas_error, self.now)
            }
            Record::Merged {
                commit,
                main_old,
                recovered,
            } => self.merged(&commit, main_old.as_deref(), recovered, false),
        }
    }

    fn drive<K>(
        &mut self,
        mut step: Step<String, K>,
        mut observe: impl FnMut(Observation<String>) -> std::result::Result<Step<String, K>, Unexpected>,
        check_parent: Option<(&str, &str)>,
    ) -> Result<K> {
        let mut _guard = None;
        let mut cas_error = None;
        loop {
            if let Some(record) = step.record {
                self.record(record, cas_error.as_ref())?;
            }
            let obs = match step.next {
                Next::Done(outcome) => return Ok(outcome),
                Next::Unsettled => {
                    // A failed CAS and an unexpected main. Keep COMMITTING for recovery.
                    return Err(
                        cas_error.map_or(CommitError::Invalid("unsettled merge"), CommitError::Git)
                    );
                }
                Next::Ask(Request::TakeLock) => {
                    _guard = lock(self.git)?;
                    if _guard.is_some() {
                        if let Some((commit, expected)) = check_parent
                            && self.git.rev_parse(&format!("{commit}^"))? != expected
                        {
                            return Err(CommitError::Invalid(
                                "candidate parent differs from main_old",
                            ));
                        }
                        Observation::LockTaken
                    } else {
                        Observation::LockBusy
                    }
                }
                Next::Ask(Request::ReadMain) => {
                    Observation::Main(self.git.ref_value(self.main_ref)?)
                }
                Next::Ask(Request::CompareAndSwap { new, expected_old }) => Observation::Cas(
                    match self
                        .git
                        .update_ref_cas(self.main_ref, &new, Some(&expected_old))
                    {
                        Ok(true) => CasResult::Swapped,
                        Ok(false) => CasResult::Lost,
                        Err(e) => {
                            cas_error = Some(e);
                            CasResult::Failed
                        }
                    },
                ),
                Next::Ask(Request::IsAncestor { older, newer }) => {
                    // The old candidate can have disappeared in a repository cleanup.
                    let args = [
                        "merge-base",
                        "--is-ancestor",
                        check_oid(&older).map_err(CanonicalError::from)?,
                        &newer,
                    ];
                    let opts = Run {
                        ok: &[0, 1, 128],
                        ..Run::default()
                    };
                    let result = self.git.run(&args, opts).map_err(CanonicalError::from)?;
                    Observation::Ancestor(result.returncode == 0)
                }
            };
            step = observe(obs).map_err(CommitError::Protocol)?;
        }
    }
}

pub(super) fn commit_merge(
    conn: &mut Connection,
    git: &Canonical,
    merge_id: &str,
    candidate: &Candidate,
    now: f64,
) -> Result<CommitOutcome> {
    let Some(commit) = candidate.commit.as_ref().filter(|_| candidate.ok()) else {
        return Err(CommitError::Invalid("candidate has no commit to merge"));
    };
    let row = queued(conn, merge_id, candidate)?;
    let old = &candidate.main_old;
    let (mut machine, step) = Commit::start(commit.clone(), old.clone());
    Merge {
        conn,
        git,
        row: &row,
        main_ref: &candidate.main_ref,
        now,
    }
    .drive(step, |obs| machine.observe(obs), Some((commit, old)))
}

/// DN-35: close an empty change only when the whole candidate, including
/// acceptance files, was already in main and the checked main has not moved.
pub(super) fn close_in_main(
    conn: &mut Connection,
    git: &Canonical,
    merge_id: &str,
    candidate: &Candidate,
    now: f64,
) -> Result<CommitOutcome> {
    if !candidate.empty() || !candidate.in_main {
        return Err(CommitError::Invalid("candidate tree differs from main"));
    }
    let row = queued(conn, merge_id, candidate)?;
    let Some(_guard) = lock(git)? else {
        return Ok(CommitOutcome::Busy);
    };
    let old = candidate.main_old.as_str();
    if git.ref_value(&candidate.main_ref)?.as_deref() != Some(old) {
        requeue(conn, &row, RequeueReason::MainMoved, None, now)?;
        return Ok(CommitOutcome::Requeued);
    }
    Merge {
        conn,
        git,
        row: &row,
        main_ref: &candidate.main_ref,
        now,
    }
    .merged(old, Some(old), false, true)?;
    Ok(CommitOutcome::Merged)
}

/// Recover one COMMITTING row. Never write the ref during recovery.
pub(super) fn settle(
    conn: &mut Connection,
    git: &Canonical,
    row: &MergeRow,
    main_ref: &str,
    now: f64,
) -> Result<RecoveryKind> {
    if row.status != "committing" || !conn.is_autocommit() {
        return Err(CommitError::Invalid("expected a durable committing row"));
    }
    let (mut machine, step) = Settle::start(
        row.candidate_sha.clone(),
        row.expected_old_sha.clone(),
        true,
    );
    Merge {
        conn,
        git,
        row,
        main_ref,
        now,
    }
    .drive(step, |obs| machine.observe(obs), None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::Path;

    use crate::gitops::{CollectOpts, Git, GitOptions};
    use crate::mergeq::{BuildInput, MAIN_REF, Stamp, build_candidate};
    use crate::model::{Card, CardKind, CardSpec, CardState};

    type Test<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    fn fixture(root: &Path, empty: bool) -> Test<(Connection, Canonical, Candidate)> {
        let git = Git::new(&root.join("gitconfig"), GitOptions::default())?;
        let repo = root.join("r.git");
        git.run(
            &["init", "--bare", "-q", repo.to_str().unwrap()],
            &Run::default(),
        )?;
        let git = Canonical::new(git, &repo);
        let start = git.write_tree(&BTreeMap::new())?;
        let old = git.commit_for_tree(&start, None)?;
        git.set_ref(MAIN_REF, &old)?;
        let dir = root.join("work");
        fs::create_dir(&dir)?;
        if !empty {
            fs::write(dir.join("a.txt"), "hello")?;
        }
        let result = git.collect_tree(&dir, &CollectOpts::default())?;
        let spec = CardSpec::new("a", CardKind::Chore, "A", "Edit a.txt");
        let card = Card::new("C00001", "G1", "R1", "L1", spec, CardState::Merging);
        let candidate = build_candidate(
            &git,
            &BuildInput {
                card: &card,
                base_commit: &old,
                start_tree: &start,
                result_tree: &result,
                acceptance_globs: &[],
                own_globs: None,
                judged_head: None,
                main_ref: MAIN_REF,
                stamp: Stamp {
                    now: Some(1.0),
                    ..Stamp::default()
                },
                lock_timeout: Duration::ZERO,
            },
        )?;
        let mut db = orch_store::open(root.join("db"))?;
        orch_store::migrate(&mut db)?;
        write(&mut db, |tx| {
            tx.execute_batch("
                INSERT INTO repos (id, source_path, canonical_path, default_branch, created_at)
                    VALUES ('R1', 'src', 'r.git', 'main', 1);
                INSERT INTO goals (id, repo_id, prompt, state, allowed_effects, created_at, updated_at)
                    VALUES ('G1', 'R1', 'goal', 'active', '[]', 1, 1);
                INSERT INTO lineages (id, repo_id, owns_paths, test_ids, created_at, updated_at)
                    VALUES ('L1', 'R1', '[]', '[]', 1, 1);
                INSERT INTO cards (id, goal_id, repo_id, lineage_id, slug, kind, spec, state, created_at, updated_at)
                    VALUES ('C00001', 'G1', 'R1', 'L1', 'a', 'chore', '{}', 'merging', 1, 1);")?;
            work::enqueue_merge(tx, "R1", "C00001", Some(&candidate.patch_id), 1.0)
        })?;
        Ok((db, git, candidate))
    }

    #[test]
    fn interrupted_after_swap_recovers_even_if_main_advanced() -> Test {
        let tmp = tempfile::tempdir()?;
        let (mut db, git, c) = fixture(tmp.path(), false)?;
        // The check of the merged tree counted less than the baseline has.
        let count = |n| [(("ruff F401".to_owned(), "a.py".to_owned()), n)].into();
        let report = json!({"noted": {"sunk": [["ruff F401", "a.py", 1]]}});
        write(&mut db, |tx| {
            orch_store::gates::start_ratchet(tx, "R1", &count(3), 1.0)?;
            let check = work::CheckRecord {
                repo_id: "R1",
                purpose: "recheck",
                from_tree: "t",
                tree: c.tree.as_deref().unwrap_or_default(),
                config_key: "k",
                outcome: "pass",
                report: &report,
                card_id: None,
                attempt_id: None,
                checked_at: 1.0,
            };
            work::put_check_result(tx, &check)
        })?;
        // Abort the final transaction at its last write, after the ref swap.
        db.execute_batch(
            "CREATE TEMP TRIGGER crash BEFORE INSERT ON events
            WHEN NEW.kind = 'merged' BEGIN SELECT RAISE(ABORT, 'crash'); END;",
        )?;
        assert!(matches!(
            commit_merge(&mut db, &git, "M1", &c, 2.0),
            Err(CommitError::Store(_))
        ));
        drop(db);
        let mut db = orch_store::open(tmp.path().join("db"))?;
        let head = git.rev_parse(MAIN_REF)?;
        let row = work::get_committing(&db, Some("R1"))?.pop().unwrap();
        assert_eq!(Some(&head), c.commit.as_ref());
        assert_eq!(row.candidate_sha, c.commit);
        assert_eq!(row.expected_old_sha.as_ref(), Some(&c.main_old));
        assert_eq!(read::get_card(&db, "C00001")?.unwrap().state, "merging");
        assert!(read::list_events(&db, None, None, 2)?.is_empty());
        assert_eq!(orch_store::gates::ratchet(&db, "R1")?, count(3));
        let newer = git.commit_for_tree(c.tree.as_ref().unwrap(), Some(&head))?;
        git.set_ref(MAIN_REF, &newer)?;
        assert_eq!(
            settle(&mut db, &git, &row, MAIN_REF, 3.0)?,
            RecoveryKind::Merged
        );
        assert_eq!(git.rev_parse(MAIN_REF)?, newer);
        assert!(work::get_committing(&db, None)?.is_empty());
        assert_eq!(read::get_card(&db, "C00001")?.unwrap().state, "merged");
        assert_eq!(orch_store::gates::ratchet(&db, "R1")?, count(1));
        let events = read::list_events(&db, None, None, 2)?;
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].payload,
            json!({"commit": head, "main_old": c.main_old, "recovered": true})
        );
        Ok(())
    }

    #[test]
    fn interrupted_before_swap_recovers_to_queue_and_retries() -> Test {
        let tmp = tempfile::tempdir()?;
        let (mut db, git, c) = fixture(tmp.path(), false)?;
        let change = MergeMove {
            status: "committing",
            candidate_sha: c.commit.as_deref(),
            expected_old_sha: Some(&c.main_old),
            ..MergeMove::default()
        };
        let row = write(&mut db, |tx| work::set_merge_status(tx, "M1", &change, 2.0))?;
        assert_eq!(
            settle(&mut db, &git, &row, MAIN_REF, 3.0)?,
            RecoveryKind::Retry
        );
        assert_eq!(git.rev_parse(MAIN_REF)?, c.main_old);
        assert_eq!(read::get_card(&db, "C00001")?.unwrap().state, "queued");
        assert_eq!(work::get_merge(&db, "M1")?.unwrap().status, "queued");
        let events = read::list_events(&db, None, None, 2)?;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].payload["recovered"], true);
        assert_eq!(
            commit_merge(&mut db, &git, "M1", &c, 4.0)?,
            CommitOutcome::Merged
        );
        assert_eq!(git.ref_value(MAIN_REF)?, c.commit);
        Ok(())
    }

    #[test]
    fn restart_finishes_the_landed_goal_without_enqueuing_new_work() -> Test {
        use crate::manager::{Engine, ports::*};

        struct Idle;
        impl Clock for Idle {
            fn now(&self) -> f64 {
                3.0
            }
        }
        impl Worker for Idle {
            fn run(&mut self, _: Work<'_>) -> WorkResult {
                panic!("recovery started a worker")
            }
        }
        impl Checker for Idle {
            fn check(&mut self, _: Check<'_>) -> CheckResult {
                panic!("recovery started a recheck")
            }
        }
        impl Judge for Idle {
            fn judge(&mut self, _: Review<'_>) -> Verdict {
                panic!("recovery started a judge")
            }
        }

        let tmp = tempfile::tempdir()?;
        let (mut db, git, c) = fixture(tmp.path(), false)?;
        let change = MergeMove {
            status: "committing",
            candidate_sha: c.commit.as_deref(),
            expected_old_sha: Some(&c.main_old),
            ..MergeMove::default()
        };
        write(&mut db, |tx| {
            work::set_merge_status(tx, "M1", &change, 2.0)?;
            tx.execute(
                "UPDATE repos SET canonical_path = ? WHERE id = 'R1'",
                [git.path.to_str().unwrap()],
            )?;
            orch_store::write::kv_set(tx, crate::control::PAUSE_KV_KEY, &json!(true), 2.0)?;
            tx.execute_batch(r#"
                UPDATE cards SET spec = '{"slug":"a","kind":"chore","title":"A","instructions":"Edit a.txt"}';
                INSERT INTO goals (id, repo_id, prompt, state, allowed_effects, created_at, updated_at)
                    VALUES ('G2', 'R1', 'next goal', 'active', '[]', 1, 1);
                INSERT INTO cards (id, goal_id, repo_id, lineage_id, slug, kind, spec, state, acceptance_ref, created_at, updated_at)
                    VALUES ('C00002', 'G2', 'R1', 'L1', 'b', 'test',
                            '{"slug":"b","kind":"test","title":"B","instructions":"Test","end_to_end":true}',
                            'pinned', 'refs/orch/acceptance/C00002', 1, 1);"#)?;
            Ok(())
        })?;
        git.set_ref(MAIN_REF, c.commit.as_ref().unwrap())?;
        let ports = Ports {
            worker: &mut Idle,
            checker: &mut Idle,
            judge: &mut Idle,
            clock: &Idle,
        };
        let mut engine = Engine::new(&mut db, "R1", &git, &[], ports);
        assert!(engine.tick()?);
        assert!(!engine.tick()?);
        assert_eq!(git.ref_value(MAIN_REF)?, c.commit);
        assert_eq!(read::get_goal(&db, "G1")?.unwrap().state, "done");
        assert_eq!(read::get_card(&db, "C00002")?.unwrap().state, "pinned");
        assert!(work::list_queued_merges(&db, "R1")?.is_empty());
        let events = read::list_events(&db, None, None, 10)?;
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].payload["recovered"], true);
        assert_eq!(events[1].kind, "goal_state");
        assert_eq!(events[2].kind, "manager_started");
        assert_eq!(events[2].payload["recovered_merges"], json!(["M1:merged"]));
        Ok(())
    }

    #[test]
    fn failed_committing_write_cannot_move_main() -> Test {
        let tmp = tempfile::tempdir()?;
        let (mut db, git, c) = fixture(tmp.path(), false)?;
        db.execute_batch(
            "CREATE TEMP TRIGGER crash BEFORE UPDATE ON merges
            WHEN NEW.status = 'committing' BEGIN SELECT RAISE(ABORT, 'crash'); END;",
        )?;
        assert!(matches!(
            commit_merge(&mut db, &git, "M1", &c, 2.0),
            Err(CommitError::Store(_))
        ));
        assert_eq!(git.rev_parse(MAIN_REF)?, c.main_old);
        assert_eq!(work::get_merge(&db, "M1")?.unwrap().status, "queued");
        Ok(())
    }

    #[test]
    fn failed_swap_is_read_back_and_requeued_without_a_strike() -> Test {
        let tmp = tempfile::tempdir()?;
        let (mut db, git, c) = fixture(tmp.path(), false)?;
        let lock = if git.path.join("reftable").is_dir() {
            git.path.join("reftable/tables.list.lock")
        } else {
            git.path.join("refs/heads/main.lock")
        };
        fs::write(&lock, "")?;
        assert_eq!(
            commit_merge(&mut db, &git, "M1", &c, 2.0)?,
            CommitOutcome::GitError
        );
        assert_eq!(git.rev_parse(MAIN_REF)?, c.main_old);
        let row = work::get_merge(&db, "M1")?.unwrap();
        assert_eq!(row.status, "queued");
        assert_eq!(row.candidate_sha, c.commit);
        assert!(row.reason.unwrap().contains(".lock"));
        assert_eq!(read::get_card(&db, "C00001")?.unwrap().state, "queued");
        assert_eq!(read::get_lineage(&db, "L1")?.unwrap().strikes, 0);
        assert_eq!(read::list_events(&db, None, None, 1)?[0].level, "warn");
        fs::remove_file(lock)?;
        assert_eq!(
            commit_merge(&mut db, &git, "M1", &c, 3.0)?,
            CommitOutcome::Merged
        );
        assert_eq!(git.ref_value(MAIN_REF)?, c.commit);
        Ok(())
    }

    #[test]
    fn close_requires_unchanged_main_and_no_new_acceptance_files() -> Test {
        let tmp = tempfile::tempdir()?;
        let (mut db, git, mut c) = fixture(tmp.path(), true)?;
        assert!(c.empty() && c.in_main);
        c.in_main = false;
        assert!(close_in_main(&mut db, &git, "M1", &c, 2.0).is_err());
        c.in_main = true;
        let newer = git.commit_for_tree(c.tree.as_ref().unwrap(), Some(&c.main_old))?;
        git.set_ref(MAIN_REF, &newer)?;
        assert_eq!(
            close_in_main(&mut db, &git, "M1", &c, 3.0)?,
            CommitOutcome::Requeued
        );
        assert_eq!(read::get_card(&db, "C00001")?.unwrap().state, "queued");
        assert_eq!(work::get_merge(&db, "M1")?.unwrap().status, "queued");
        c.main_old = newer.clone();
        assert_eq!(
            close_in_main(&mut db, &git, "M1", &c, 4.0)?,
            CommitOutcome::Merged
        );
        assert_eq!(git.rev_parse(MAIN_REF)?, newer);
        let row = work::get_merge(&db, "M1")?.unwrap();
        assert_eq!(row.status, "merged");
        assert_eq!(row.candidate_sha, None);
        assert_eq!(
            read::list_events(&db, None, None, 1)?[0].payload,
            json!({"commit": newer, "main_old": newer, "already_in_main": true})
        );
        Ok(())
    }

    /// An interrupted try named a commit that never reached main. The merge that then finds its
    /// content in main already has no commit an undo could revert.
    #[test]
    fn a_merge_closed_as_already_in_main_names_no_commit_of_an_earlier_try() -> Test {
        let tmp = tempfile::tempdir()?;
        let (mut db, git, c) = fixture(tmp.path(), true)?;
        let never_landed = git.commit_for_tree(c.tree.as_ref().unwrap(), Some(&c.main_old))?;
        let change = MergeMove {
            status: "committing",
            candidate_sha: Some(&never_landed),
            expected_old_sha: Some(&c.main_old),
            ..MergeMove::default()
        };
        let row = write(&mut db, |tx| work::set_merge_status(tx, "M1", &change, 2.0))?;
        settle(&mut db, &git, &row, MAIN_REF, 3.0)?;
        assert_eq!(
            close_in_main(&mut db, &git, "M1", &c, 4.0)?,
            CommitOutcome::Merged
        );
        let row = work::get_merge(&db, "M1")?.unwrap();
        assert_eq!(row.status, "merged");
        assert_eq!((row.candidate_sha, row.expected_old_sha), (None, None));
        assert!(orch_store::v4::list_landed_merges_for_undo(&db, "G1")?.is_empty());
        Ok(())
    }

    #[test]
    fn conflict_retries_without_strikes_but_an_immutable_pin_needs_a_new_plan() -> Test {
        for e2e in [false, true] {
            let tmp = tempfile::tempdir()?;
            let (mut db, _, mut c) = fixture(tmp.path(), true)?;
            c.tree = None;
            c.end_to_end = e2e;
            c.conflicts = vec!["a.txt".into()];
            let fp = HoldFingerprint::new("spec".into(), None, None, None, vec![]);
            record_conflict(&mut db, "M1", &c, Some(&fp), None, 2.0)?;
            assert_eq!(work::get_merge(&db, "M1")?.unwrap().status, "conflict");
            assert_eq!(read::get_lineage(&db, "L1")?.unwrap().strikes, 0);
            let card = read::get_card(&db, "C00001")?.unwrap();
            if e2e {
                let hold = read::card_hold(&db, &card.id)?.unwrap();
                assert_eq!(hold.kind.as_deref(), Some("card_problem"));
                assert_eq!(hold.fingerprint, Some(json!(fp)));
            } else {
                assert_eq!(card.state, "ready");
            }
            let events = read::list_events(&db, None, None, 2)?;
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].kind, "merge_conflict");
            assert_eq!(events[0].level, if e2e { "warn" } else { "info" });
        }
        Ok(())
    }
}
