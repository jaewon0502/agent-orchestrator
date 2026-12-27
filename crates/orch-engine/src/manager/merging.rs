//! One candidate at a time on canonical main. A queued PASS is only a hint:
//! re-evaluate the patch, the main it saw, and the lineage's FAILs before CAS.

use std::collections::HashMap;
use std::path::Path;

use orch_mergeq::{CommitOutcome, RecoveryKind};
use orch_store::work::{MergeMove, MergeRow};
use orch_store::write::kv_set;
use orch_store::{Connection, StoreError, Transaction, read, work, write};
use serde_json::{Value, json};

use super::attempt::{INFRA_LIMIT, actual_size, goal_inputs};
use super::engine::{Engine, Error, LOCK, Result, event, key, last_success, state, test_ids};
use super::handoff::{Failed, Handoff, RECHECK};
use super::holds::{hold, reset_answered, strike};
use super::ports::{Check, CheckResult};
use super::proofs::CardProofs;
use super::{commit, integrity, oneway, rules, undo};
use crate::decisions;
use crate::events::Level;
use crate::gitops::{Canonical, LockError, Run, glob_text};
use crate::mergeq::{
    self, BuildInput, Candidate, CandidateError, E2eInput, MAIN_REF, PassSeen, QueuedMerge,
    ReuseCode, Stamp, VerdictLookup,
};
use crate::model::{Card, CardKind, CardState, HoldKind};
use crate::phase0::folder::person_identity;
use crate::pystr::py_prefix;
use crate::redact::redact;
use crate::sizing::effective_size;

/// How long a goal whose completion briefing failed waits for the next try, and the failure in a
/// row from which on a plain briefing takes its place.
const BRIEF_RETRY_S: f64 = 60.0;
const BRIEF_TRIES: u32 = 3;

/// The pure queue interface is infallible. Propagate read errors before
/// acting on its answer so an unreadable FAIL can never authorize a merge.
struct Lookup<'a> {
    conn: &'a Connection,
    /// Only a judge of another model counts (§8.4).
    other_model: bool,
    error: Option<StoreError>,
}

impl VerdictLookup for Lookup<'_> {
    fn last_lineage_fail(&mut self, card: &str, patch: &str, cid: Option<&str>) -> Option<String> {
        match work::lineage_fails_by_patch_id(self.conn, card, patch, cid) {
            Ok(mut rows) => rows.pop().map(|r| r.id),
            Err(e) => {
                self.error = Some(e);
                None
            }
        }
    }
    fn pass(&mut self, card: &str, patch: &str, cid: Option<&str>) -> Option<PassSeen> {
        match work::find_pass_by_patch_id(self.conn, card, patch, self.other_model, cid) {
            Ok(row) => row.map(|r| PassSeen {
                verdict_id: r.id,
                head_sha: r.head_sha,
            }),
            Err(e) => {
                self.error = Some(e);
                None
            }
        }
    }
}

fn failed(
    tx: &Transaction<'_>,
    row: &MergeRow,
    reason: &str,
    now: f64,
) -> std::result::Result<(), StoreError> {
    let reason = py_prefix(&redact(reason), 300).to_owned();
    work::set_merge_status(
        tx,
        &row.id,
        &MergeMove {
            status: "failed",
            reason: Some(&reason),
            ..Default::default()
        },
        now,
    )?;
    Ok(())
}

enum Failure<'a> {
    Hold(HoldKind),
    Strike(Option<&'a str>),
    MissingWork,
    /// `main` forbids by now what the change does. Its worker could not know that.
    NewDecision,
    /// The acceptance tests of the change are made again, and then the change.
    NewTests,
}

/// `(card, start tree, result tree)` of a queued change.
type Change = (String, String, String);

/// How many other queued changes each queued change overlaps (§9.1), kept until the queue or
/// a tree in it changes.
#[derive(Default)]
pub(super) struct Overlaps {
    of: Vec<Change>,
    counts: HashMap<String, usize>,
}

impl Overlaps {
    fn count(&mut self, git: &Canonical, changes: Vec<Change>) -> &HashMap<String, usize> {
        if self.of != changes {
            // They only order the queue. A change that git cannot read fails at its own merge.
            let counts = mergeq::predict_conflicts(git, &changes).unwrap_or_default();
            self.counts = counts.into_iter().collect();
            self.of = changes;
        }
        &self.counts
    }
}

impl Engine<'_> {
    /// Finish durable records and their follow-ups even under a pause or stop.
    /// Recovery never starts a merge or advances a git ref.
    pub(super) fn recover_merges(&mut self) -> Result<(bool, Vec<String>)> {
        let actions = self.settle_committing()?;
        let mut changed = actions.iter().any(|(_, k)| *k != RecoveryKind::Skipped);
        changed |= self.settle_goals(false, None)?;
        let summary = actions
            .into_iter()
            .take(20)
            .map(|(id, kind)| format!("{id}:{}", kind.as_str()))
            .collect();
        Ok((changed, summary))
    }

    fn settle_committing(&mut self) -> Result<Vec<(String, RecoveryKind)>> {
        let now = self.now();
        let mut actions = Vec::new();
        for row in work::get_committing(self.conn, Some(self.repo))? {
            // Git did not say yet whether main has this undo. As a merge of its card it would
            // count as one, and only `undo::recover_pending_reverts` may settle it.
            if undo::is_revert(self.conn, &row.id)? {
                actions.push((row.id, RecoveryKind::Skipped));
                continue;
            }
            let outcome = commit::settle(self.conn, self.git, &row, MAIN_REF, now)?;
            if outcome == RecoveryKind::Merged {
                self.after_merge(&row.card_id)?;
            }
            actions.push((row.id, outcome));
        }
        Ok(actions)
    }

    pub(super) fn dispatch_merges(&mut self) -> Result<bool> {
        let actions = self.settle_committing()?;
        let mut progress = actions.iter().any(|(_, k)| *k != RecoveryKind::Skipped);
        if actions.iter().any(|(_, k)| *k == RecoveryKind::Skipped) {
            return Ok(progress);
        }
        progress |= self.settle_goals(true, None)?;
        self.advance_queue(None, progress)
    }

    pub(super) fn advance_queue(
        &mut self,
        target: Option<&str>,
        mut progress: bool,
    ) -> Result<bool> {
        if self.probe_after.is_some() && !self.probe_main()? {
            return Ok(progress);
        }
        let now = self.now();
        let rows = work::list_queued_merges(self.conn, self.repo)?;
        if rows.is_empty() {
            return Ok(progress);
        }
        let cards = self.cards()?;
        let by_id: HashMap<_, _> = cards.iter().map(|c| (c.id.clone(), c.clone())).collect();
        let queue: Vec<_> = rows
            .iter()
            .map(|r| QueuedMerge {
                id: r.id.clone(),
                card_id: r.card_id.clone(),
                enqueued_at: r.enqueued_at,
            })
            .collect();
        let mut changes = Vec::new();
        // One change alone has nothing to go before.
        for row in rows.iter().filter(|_| rows.len() > 1) {
            if let Some(a) = last_success(self.conn, &row.card_id)?
                && let Some(tree) = a.result_tree
            {
                changes.push((row.card_id.clone(), a.start_tree, tree));
            }
        }
        let overlaps = self.overlaps.count(self.git, changes);
        for item in mergeq::order_queue(&queue, &by_id, overlaps) {
            let row = rows
                .iter()
                .find(|r| r.id == item.id)
                .ok_or(Error::Invalid("missing queue row"))?;
            let Some(c) = by_id
                .get(&row.card_id)
                .filter(|c| matches!(c.state, CardState::Queued | CardState::Merging))
            else {
                if target.is_some() {
                    continue;
                }
                write(self.conn, |tx| failed(tx, row, "card left the queue", now))?;
                progress = true;
                continue;
            };
            if !self.due(&c.id)
                || work::get_card_retry(self.conn, &c.id)?.is_some_and(|r| r.not_before > now)
                || !mergeq::merge_blockers(c, &cards).is_empty()
                || oneway::asks(self.conn, &c.goal_id, &c.id)?.is_some()
            {
                continue;
            }
            // Respect queue order without advancing a different request.
            if target.is_some_and(|id| id != c.id) || self.interrupted() {
                return Ok(progress);
            }
            // MERGING with a still queued row also covers a restart before COMMITTING.
            if c.state == CardState::Queued {
                write(self.conn, |tx| state(tx, c, "merging", now))?;
            }
            let result = self.start_merge(c, row, &cards);
            // Only an interrupted pre-commit step can be retried here. A durable
            // COMMITTING intent must be settled against main before any retry.
            if let Err(err) = &result
                && work::get_merge(self.conn, &row.id)?.is_some_and(|r| r.status == "queued")
                && read::get_card(self.conn, &c.id)?.is_some_and(|r| r.state == "merging")
            {
                if matches!(
                    err,
                    Error::Candidate(CandidateError::Lock(LockError::Busy(_)))
                        | Error::Pin(crate::acceptance::PinError::Lock(LockError::Busy(_)))
                ) {
                    write(self.conn, |tx| state(tx, c, "queued", now))?;
                    return Ok(progress);
                }
                self.merge_infra(c, row, &cards, "manager error during merge")?;
            }
            return result.map(|started| progress || started);
        }
        Ok(progress)
    }

    fn start_merge(&mut self, c: &Card, row: &MergeRow, cards: &[Card]) -> Result<bool> {
        let Some(a) = last_success(self.conn, &c.id)? else {
            return self.merge_failed(
                c,
                row,
                cards,
                "no successful work to merge",
                Failure::MissingWork,
            );
        };
        let pins = self.pins(c, cards);
        if let Ok(pins) = &pins
            && self.tests_remade(c, cards, &a, pins.as_ref().map(|(_, own)| own))?
        {
            let why = "the acceptance tests of this work are made again";
            return self.merge_failed(c, row, cards, why, Failure::NewTests);
        }
        let pins = match pins {
            Ok(None) if c.spec.kind != CardKind::Build && !c.spec.end_to_end => None,
            Ok(Some(pins)) => Some(pins),
            _ => {
                return self.merge_failed(
                    c,
                    row,
                    cards,
                    "cannot load pinned acceptance",
                    Failure::Hold(HoldKind::Infra),
                );
            }
        };
        let other_model = !super::judging::single::accepted(self.conn, &c.goal_id)?;
        let passed = if c.spec.end_to_end {
            // Queued without a patch: its verdict is the one its tests were pinned on.
            work::latest_verdict_for_card(self.conn, &c.id)?
                .filter(|v| v.attempt_id == a.id && v.verdict == "PASS")
        } else {
            row.patch_id
                .as_deref()
                .filter(|p| !p.is_empty())
                .map(|p| work::find_pass_by_patch_id(self.conn, &c.id, p, other_model, None))
                .transpose()?
                .flatten()
        };
        let repo =
            work::get_repo(self.conn, self.repo)?.ok_or(Error::Invalid("unknown repository"))?;
        let who = person_identity(Path::new(&repo.source_path), self.home);
        let stamp = Stamp {
            attempt_id: Some(&a.id),
            verdict_id: passed.as_ref().map(|v| v.id.as_str()),
            now: Some(self.now()),
            identity: Some(&who),
        };
        let strip = if c.spec.end_to_end {
            &[][..]
        } else {
            pins.as_ref()
                .map_or(&[][..], |(full, _)| full.paths.as_slice())
        };
        let candidate = if c.spec.end_to_end {
            let (pin, _) = pins
                .as_ref()
                .ok_or(Error::Invalid("missing end-to-end pin"))?;
            mergeq::build_e2e_candidate(
                self.git,
                &E2eInput {
                    card: c,
                    base_commit: &a.base_sha,
                    acceptance_commit: Some(&pin.commit),
                    acceptance_globs: Some(&pin.paths),
                    main_ref: MAIN_REF,
                    stamp,
                    lock_timeout: LOCK,
                },
            )
        } else {
            mergeq::build_candidate(
                self.git,
                &BuildInput {
                    card: c,
                    base_commit: &a.base_sha,
                    start_tree: &a.start_tree,
                    result_tree: a
                        .result_tree
                        .as_deref()
                        .ok_or(Error::Invalid("missing result tree"))?,
                    acceptance_globs: strip,
                    own_globs: pins.as_ref().map(|(_, own)| own.paths.as_slice()),
                    judged_head: passed.as_ref().map(|v| v.head_sha.as_str()),
                    main_ref: MAIN_REF,
                    stamp,
                    lock_timeout: LOCK,
                },
            )
        };
        let now = self.now();
        let cand = match candidate {
            Ok(cand) => cand,
            Err(CandidateError::Lock(LockError::Busy(_))) => {
                write(self.conn, |tx| state(tx, c, "queued", now))?;
                return Ok(false);
            }
            Err(e @ CandidateError::Refused(_)) => {
                return self.merge_failed(
                    c,
                    row,
                    cards,
                    &format!("cannot build merge candidate: {e}"),
                    Failure::Hold(HoldKind::Infra),
                );
            }
            Err(e) => {
                return self.merge_infra(c, row, cards, &format!("cannot prepare candidate: {e}"));
            }
        };
        let Some(tree) = cand.tree.as_deref() else {
            let fp = c
                .spec
                .end_to_end
                .then(|| self.fingerprint(c, None))
                .transpose()?;
            let handoff = if cand.end_to_end {
                None
            } else {
                let judged = passed.as_ref().map(|v| v.head_sha.as_str());
                Some(self.conflict_handoff(c, &a, &cand.conflicts, judged)?)
            };
            commit::record_conflict(self.conn, &row.id, &cand, fp.as_ref(), handoff, now)?;
            return Ok(true);
        };
        let from = self.git.tree_of(&cand.main_old)?;
        let changed = |strip: &[String]| -> Result<Vec<String>> {
            let changes = self.git.changes(&from, tree, strip)?;
            let paths = changes.iter().map(|c| glob_text(&c.path).into_owned());
            Ok(paths.collect())
        };
        let changes = changed(strip)?;
        // The pinned tests that main does not have come to it with the build. Their own card
        // wrote them, so its scope and its attempt say what holds for them.
        if let Some(test) = (c.spec.acceptance.as_ref())
            .filter(|_| c.spec.kind == CardKind::Build)
            .and_then(|a| cards.iter().find(|t| t.id == a.card))
        {
            let mut tests = changed(&[])?;
            tests.retain(|path| !changes.contains(path));
            let written =
                last_success(self.conn, &test.id)?.ok_or(Error::Invalid("missing test attempt"))?;
            if let Some(number) = self.newly_forbidden(test, &written, &cand.main_old, &tests)? {
                let why = format!(
                    "decision {number} came to main after the acceptance tests were written and \
                     forbids a path they change, so they are made again"
                );
                self.remake_tests(test, &written, &why)?;
                let h = self.recheck_handoff(c, &cand, "card_or_test", None, &why)?;
                return self.merge_failed_with(c, row, cards, &why, Failure::NewTests, h);
            }
        }
        if let Some(number) = self.newly_forbidden(c, &a, &cand.main_old, &changes)? {
            let why = format!(
                "decision {number} came to main after this work began and forbids a path it changes"
            );
            let ran = Some(("nonexec", 1, super::checker::Tests::default()));
            let h = self.recheck_handoff(c, &cand, "implementation", ran, &why)?;
            return self.merge_failed_with(c, row, cards, &why, Failure::NewDecision, h);
        }
        let size = if cand.empty() {
            c.spec.size_planned
        } else {
            effective_size(
                c.spec.size_planned,
                actual_size(self.git, &from, tree, strip)?.size,
                c.spec.untrusted_inputs,
            )
        };
        let mut lookup = Lookup {
            conn: self.conn,
            other_model,
            error: None,
        };
        let reuse = mergeq::reuse_decision(c, &cand, size, &mut lookup)
            .map_err(|_| Error::Invalid("cannot decide candidate reuse"))?;
        if let Some(err) = lookup.error {
            return Err(err.into());
        }
        match reuse.code {
            ReuseCode::Empty if !cand.in_main => {
                return self.merge_failed(
                    c,
                    row,
                    cards,
                    "only acceptance files would reach main",
                    Failure::Hold(HoldKind::CardProblem),
                );
            }
            ReuseCode::BlockedFail => {
                return self.merge_failed(
                    c,
                    row,
                    cards,
                    "candidate matches a failed verdict",
                    Failure::Strike(reuse.prior_verdict_id.as_deref()),
                );
            }
            _ if reuse.needs_fresh_judge => {
                let target = json!({"tree":tree,"from_tree":from,"head":cand.commit,"patch_id":cand.patch_id,
                    "attempt_id":a.id,"main":cand.main_old});
                write(self.conn, |tx| {
                    failed(tx, row, reuse.code.as_str(), now)?;
                    kv_set(tx, &key(c, "judge_target"), &target, now)?;
                    state(tx, c, "judging", now)
                })?;
                return Ok(true);
            }
            _ => {}
        }
        // Main moved, so what merges is not the change that was classified (§25.5), or a version
        // without the classifier left the card here.
        let moved = cand.main_old != a.base_sha && !cand.empty();
        if c.spec.kind != CardKind::Test && (moved || oneway::unclassified(self.conn, &a.id)?) {
            // Of a change that main has already, only the attempt still tells what it was.
            let change = match &a.result_tree {
                Some(result) if cand.empty() => (a.start_tree.as_str(), result.as_str()),
                _ => (from.as_str(), tree),
            };
            let flags = oneway::of_change(self.git, change.0, change.1, strip)?;
            write(self.conn, |tx| oneway::store(tx, &a.id, flags))?;
            if oneway::asks(self.conn, &c.goal_id, &c.id)?.is_some() {
                write(self.conn, |tx| state(tx, c, "queued", now))?;
                return Ok(false);
            }
        }
        let candidate = if let Some(id) = reuse
            .verdict_id
            .filter(|id| Some(id) != cand.verdict_id.as_ref())
        {
            mergeq::with_verdict(self.git, &cand, &id, Some(now), Some(&who), LOCK)?
        } else {
            cand
        };
        self.recheck(
            c,
            row,
            cards,
            pins.as_ref().map(|(_, own)| own),
            &candidate,
            &from,
        )
    }

    /// The decision that forbids one of `paths` to `c` when it starts now, but did not to its
    /// attempt `a`.
    fn newly_forbidden(
        &self,
        c: &Card,
        a: &read::AttemptRow,
        main: &str,
        paths: &[String],
    ) -> Result<Option<String>> {
        let current = decisions::for_attempt(self.git, main, self.now(), &c.spec)?;
        if current.iter().all(|d| d.forbid_paths.is_empty()) {
            return Ok(None);
        }
        let told = decisions::for_attempt(self.git, &a.base_sha, a.started_at, &c.spec)?;
        Ok(paths.iter().find_map(|path| {
            decisions::forbidding(&current, path)
                .filter(|_| decisions::forbidding(&told, path).is_none())
                .map(|d| d.number.clone())
        }))
    }

    /// Send the card `test` back to write its tests again. They are no longer pinned, and the
    /// builds that started on them see that by [`Engine::tests_remade`].
    fn remake_tests(&mut self, test: &Card, a: &read::AttemptRow, why: &str) -> Result<()> {
        let ran = Some(("nonexec", 1, super::checker::Tests::default()));
        let handoff = self.failed_handoff(test, a, "implementation", ran, why)?;
        let now = self.now();
        write(self.conn, |tx| {
            crate::hold_actions::drop_pin(tx, &test.id)?;
            handoff.save(tx, why, now)?;
            state(tx, test, "ready", now)
        })?;
        Ok(())
    }
}

/// A stored check: its from tree, outcome and attempt.
type Stored = (String, String, String);

impl Engine<'_> {
    /// r2places `reusable_check` (DN-13): an earlier PASS of exactly these
    /// inputs, either the attempt's own check while main has not moved or an
    /// earlier recheck of this tree. A flaky pass is never reused, and a test
    /// card's merge always runs its full checks. Returns the attempt it was
    /// recorded for.
    fn reusable_check(
        &self,
        c: &Card,
        cand: &Candidate,
        job: &Check<'_>,
        key: &str,
    ) -> Result<Option<String>> {
        let Some(tree) = cand
            .tree
            .as_deref()
            .filter(|_| c.spec.kind != CardKind::Test)
        else {
            return Ok(None);
        };
        let attempt = match cand.attempt_id.as_deref() {
            Some(id) => read::get_attempt(self.conn, id)?,
            None => None,
        };
        let mut found = None;
        if let Some(a) = attempt
            .filter(|a| a.base_sha == cand.main_old && a.result_tree.as_deref() == Some(tree))
        {
            found = self
                .conn
                .prepare(
                    "SELECT from_tree, outcome, attempt_id FROM check_results WHERE repo_id=?
                     AND purpose='attempt' AND tree=? AND config_key=? AND from_tree=?",
                )
                .and_then(|mut q| {
                    q.query_map((&c.repo_id, tree, key, &a.start_tree), |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                        ))
                    })?
                    .next()
                    .transpose()
                })
                .map_err(|_| Error::Invalid("cannot read stored checks"))?
                .filter(|(_, outcome, _): &Stored| outcome == "pass");
        }
        if found.is_none() {
            found = self
                .conn
                .prepare(
                    "SELECT from_tree, outcome, attempt_id FROM check_results WHERE repo_id=?
                     AND purpose='recheck' AND tree=? AND config_key=?
                     ORDER BY checked_at DESC, id DESC LIMIT 1",
                )
                .and_then(|mut q| {
                    q.query_map((&c.repo_id, tree, key), |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                        ))
                    })?
                    .next()
                    .transpose()
                })
                .map_err(|_| Error::Invalid("cannot read stored checks"))?
                .filter(|(_, outcome, _): &Stored| outcome == "pass");
        }
        // merging.py `_recheck_job`: the from tree computed for this recheck
        // must match too.
        Ok(found
            .filter(|(from, _, _)| from == job.from_tree)
            .map(|(_, _, attempt)| attempt))
    }

    fn recheck(
        &mut self,
        c: &Card,
        row: &MergeRow,
        cards: &[Card],
        pin: Option<&crate::acceptance::Pin>,
        cand: &Candidate,
        base: &str,
    ) -> Result<bool> {
        let (paths, ids) = goal_inputs(c, cards);
        let from = if let Some(own) = pin.filter(|_| c.spec.kind == CardKind::Build) {
            crate::acceptance::build_start_tree(
                self.git,
                &cand.main_old,
                std::slice::from_ref(own),
                Some(LOCK),
            )?
        } else {
            base.to_owned()
        };
        let tree = cand
            .tree
            .as_deref()
            .ok_or(Error::Invalid("cannot recheck conflict"))?;
        let proofs = match self.local {
            Some(local) => {
                let from = (tree, cand.main_old.as_str());
                CardProofs::of(self.conn, self.git, local.paths, c, from, self.now())?
            }
            None => None,
        };
        let id = cand
            .attempt_id
            .as_deref()
            .ok_or(Error::Invalid("missing attempt id"))?;
        let a = read::get_attempt(self.conn, id)?.ok_or(Error::Invalid("missing attempt"))?;
        let decisions = decisions::for_attempt(self.git, &a.base_sha, a.started_at, &c.spec)?;
        let job = Check {
            git: self.git,
            card: c,
            attempt_id: id,
            base_tree: base,
            red_base_tree: None,
            on_base: super::planning::on_base(self.conn, c)?,
            pin,
            from_tree: &from,
            tree,
            recheck: true,
            acceptance_paths: &paths,
            decisions: &decisions,
            test_ids: &ids,
            required_test_ids: test_ids(c),
            proofs: proofs.as_ref(),
        };
        // Stage, failure count and tests, when the local executable stages ran.
        let mut ran = None;
        let check = if let Some(local) = self.local {
            let place = local
                .place
                .as_ref()
                .ok_or(Error::Invalid("missing local environment"))?;
            let key = place.check_key(&job, local.full_test.as_ref(), &[]);
            let reused = self.reusable_check(c, cand, &job, &key)?;
            let outcome = if reused.is_some() {
                Some(super::checker::Report {
                    result: CheckResult::Pass,
                    stage: "reused",
                    failures: 0,
                    flaky: 0,
                    tests: Default::default(),
                })
            } else {
                local.load_baseline(self.conn, &c.repo_id, job.base_tree)?;
                // The recheck runs aside while the manager thread answers people.
                let outcome = super::ports::aside(self.pump.as_deref_mut(), self.conn, || {
                    local.run(&job, place, &[])
                });
                let now = self.now();
                local.save_baselines(self.conn, &c.repo_id, now)?;
                outcome?
            };
            self.stops = read::active_stops(self.conn)?;
            if self.interrupted()
                || self.stopped("card", &c.id)
                || crate::control::paused(self.conn)?
                || outcome.is_none()
            {
                let now = self.now();
                write(self.conn, |tx| state(tx, c, "queued", now))?;
                return Ok(false);
            }
            if let Some(proofs) = &proofs {
                proofs.store(self.conn)?;
            }
            let report = outcome.expect("checked above");
            ran = Some((report.stage, report.failures, (*report.tests).clone()));
            if let Some(from_attempt) = reused {
                // merging.py `_on_recheck_reused`: the same inputs passed
                // before, so this recheck did not run them again (DN-13).
                let now = self.now();
                write(self.conn, |tx| {
                    event(
                        tx,
                        "recheck_reused",
                        Level::Info,
                        &[
                            ("card", &c.id),
                            ("goal", &c.goal_id),
                            ("repo", &c.repo_id),
                            ("lineage", &c.lineage_id),
                            ("merge", &row.id),
                        ],
                        json!({"from_attempt": from_attempt}),
                        now,
                    )
                })?;
                report.result
            } else if let Some(evidence) =
                super::checker::Evidence::new(&report, &job, place, local.full_test.as_ref(), &[])
            {
                let now = self.now();
                write(self.conn, |tx| evidence.recheck(tx, &job, now))?;
                report.result
            } else {
                report.result
            }
        } else {
            self.checker
                .as_deref_mut()
                .ok_or(Error::Invalid("checker is not connected"))?
                .check(job)
        };
        match check {
            CheckResult::CardProblem(s) => {
                let h = self.recheck_handoff(c, cand, "card_or_test", ran, &s)?;
                let hold = Failure::Hold(HoldKind::CardProblem);
                return self.merge_failed_with(c, row, cards, &s, hold, h);
            }
            CheckResult::Infra(s) => {
                let h = self.recheck_handoff(c, cand, "environment", ran, &s)?;
                return self.merge_infra_with(c, row, cards, &s, h);
            }
            CheckResult::Fail(s) if cand.empty() => {
                // Main already holds this change and fails: not this change's defect.
                let why = format!("main failed recheck: {s}");
                let h = self.recheck_handoff(c, cand, "card_or_test", ran, &why)?;
                let hold = Failure::Hold(HoldKind::CardProblem);
                return self.merge_failed_with(c, row, cards, &why, hold, h);
            }
            CheckResult::Fail(s) => {
                let h = self.recheck_handoff(c, cand, "implementation", ran, &s)?;
                return self.merge_failed_with(c, row, cards, &s, Failure::Strike(None), h);
            }
            CheckResult::Pass => {}
        }
        let now = self.now();
        self.stops = read::active_stops(self.conn)?;
        // An undo a person asked for during the recheck is made for the main there is now.
        if self.stopped("card", &c.id)
            || super::cancel::cancelled(self.conn, &c.goal_id)?
            || self.interrupted()
            || crate::control::paused(self.conn)?
            || self.pump.as_ref().is_some_and(|pump| pump.needs_main())
            // The person took the goal out of Auto meanwhile.
            || oneway::asks(self.conn, &c.goal_id, &c.id)?.is_some()
        {
            write(self.conn, |tx| state(tx, c, "queued", now))?;
            return Ok(false);
        }
        // Not probed again as a failed ref update is: only a person lets the queue go on.
        if !integrity::intact(self.conn, self.git, self.repo, now)? || self.interrupted() {
            write(self.conn, |tx| state(tx, c, "queued", now))?;
            return Ok(false);
        }
        let outcome = if cand.empty() {
            commit::close_in_main(self.conn, self.git, &row.id, cand, now)?
        } else {
            commit::commit_merge(self.conn, self.git, &row.id, cand, now)?
        };
        match outcome {
            CommitOutcome::Merged => {
                self.after_merge(&c.id)?;
                // A test card came to its end when it was pinned.
                if c.spec.kind != CardKind::Test {
                    crate::estimate::record_card(self.conn, &c.id, now);
                }
                self.settle_goals(true, self.local.map(|_| c.goal_id.as_str()))?;
            }
            CommitOutcome::Requeued => {}
            CommitOutcome::Busy => {
                write(self.conn, |tx| state(tx, c, "queued", now))?;
                return Ok(false);
            }
            CommitOutcome::GitError => {
                self.git_failures = self.git_failures.saturating_add(1);
                self.probe_after = Some(now + self.probe_delay());
                let level = if self.git_failures == 1 {
                    Level::High
                } else {
                    Level::Warn
                };
                write(self.conn, |tx| {
                    event(
                        tx,
                        "integrity",
                        level,
                        &[("repo", self.repo), ("card", &c.id), ("merge", &row.id)],
                        json!({"ok":false,"note":"git could not update main"}),
                        now,
                    )
                })?;
            }
        }
        Ok(true)
    }

    fn probe_delay(&self) -> f64 {
        (30.0 * f64::from(1 << self.git_failures.saturating_sub(1).min(6))).min(1800.0)
    }

    /// A failed ref update stops this repository's queue, not the card. Verify
    /// that git can take the ref lock again, aborting without changing main.
    fn probe_main(&mut self) -> Result<bool> {
        let now = self.now();
        if self.probe_after.is_some_and(|due| now < due) {
            return Ok(false);
        }
        self.probe_after = Some(now + self.probe_delay());
        if !integrity::intact(self.conn, self.git, self.repo, now)? {
            return Ok(false);
        }
        let Ok(_lock) = self.git.lock(std::time::Duration::from_secs(1)) else {
            return Ok(false);
        };
        let Ok(Some(old)) = self.git.ref_value(MAIN_REF) else {
            return Ok(false);
        };
        let input = format!("start\nverify {MAIN_REF} {old}\nprepare\nabort\n");
        if self
            .git
            .run(
                &["update-ref", "--stdin"],
                Run {
                    input: Some(input.as_bytes()),
                    ..Default::default()
                },
            )
            .is_err()
        {
            return Ok(false);
        }
        write(self.conn, |tx| {
            event(
                tx,
                "integrity",
                Level::Info,
                &[("repo", self.repo)],
                json!({"ok":true}),
                now,
            )
        })?;
        self.probe_after = None;
        Ok(true)
    }

    /// What the next worker reads about a failed re-check. Read git before the
    /// transaction that ends the merge.
    fn recheck_handoff(
        &self,
        c: &Card,
        cand: &Candidate,
        cause: &str,
        ran: Option<(&str, usize, super::checker::Tests)>,
        detail: &str,
    ) -> Result<Option<Handoff>> {
        let Some(id) = cand.attempt_id.as_deref() else {
            return Ok(None);
        };
        let Some(a) = read::list_attempts_for_card(self.conn, &c.id)?
            .into_iter()
            .find(|a| a.id == id)
        else {
            return Ok(None);
        };
        self.failed_handoff(c, &a, cause, ran, detail).map(Some)
    }

    fn failed_handoff(
        &self,
        c: &Card,
        a: &read::AttemptRow,
        cause: &str,
        ran: Option<(&str, usize, super::checker::Tests)>,
        detail: &str,
    ) -> Result<Handoff> {
        let mut h = self.handoff(c, a, "recheck_failed")?;
        let none = Default::default();
        let prev = read::kv_get(self.conn, &key(c, "handoff"))?;
        h.failed(
            &Failed {
                at: RECHECK,
                cause,
                stage: ran.as_ref().map(|r| r.0),
                failures: ran.as_ref().map_or(0, |r| r.1),
                detail,
                tree: a.result_tree.as_deref(),
                tests: ran.as_ref().map_or(&none, |r| &r.2),
            },
            prev.as_ref(),
        );
        h.report(&redact(detail));
        Ok(h)
    }

    fn merge_infra(
        &mut self,
        c: &Card,
        row: &MergeRow,
        cards: &[Card],
        reason: &str,
    ) -> Result<bool> {
        self.merge_infra_with(c, row, cards, reason, None)
    }

    /// `merge_infra`, leaving `handoff` once the retries are used up.
    fn merge_infra_with(
        &mut self,
        c: &Card,
        row: &MergeRow,
        cards: &[Card],
        reason: &str,
        handoff: Option<Handoff>,
    ) -> Result<bool> {
        let k = key(c, "infra_streak");
        let n = read::kv_get(self.conn, &k)?
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
            .min(5) as u32
            + 1;
        if n >= INFRA_LIMIT {
            let hold = Failure::Hold(HoldKind::Infra);
            return self.merge_failed_with(c, row, cards, reason, hold, handoff);
        }
        let now = self.now();
        write(self.conn, |tx| {
            let mut retry = work::get_card_retry(tx, &c.id)?.unwrap_or_default();
            retry.not_before = retry.not_before.max(now + 30.0 * f64::from(1 << (n - 1)));
            work::save_card_retry(tx, &c.id, &retry, now)?;
            kv_set(tx, &k, &json!(n), now)?;
            state(tx, c, "queued", now)
        })?;
        Ok(true)
    }

    fn merge_failed(
        &mut self,
        c: &Card,
        row: &MergeRow,
        cards: &[Card],
        why: &str,
        action: Failure<'_>,
    ) -> Result<bool> {
        self.merge_failed_with(c, row, cards, why, action, None)
    }

    fn merge_failed_with(
        &mut self,
        c: &Card,
        row: &MergeRow,
        cards: &[Card],
        why: &str,
        action: Failure<'_>,
        handoff: Option<Handoff>,
    ) -> Result<bool> {
        let action = match action {
            Failure::Strike(_) | Failure::NewDecision if c.spec.end_to_end => {
                Failure::Hold(HoldKind::CardProblem)
            }
            other => other,
        };
        let fp = matches!(action, Failure::Hold(HoldKind::CardProblem))
            .then(|| self.fingerprint(c, None))
            .transpose()?;
        let now = self.now();
        write(self.conn, |tx| {
            failed(tx, row, why, now)?;
            if let Some(handoff) = handoff {
                handoff.save(tx, why, now)?;
            }
            match action {
                Failure::Hold(kind) => hold(tx, c, kind, why, fp.as_ref(), None, now),
                Failure::Strike(id) => {
                    // A struck card is judged afresh on its next attempt.
                    kv_set(tx, &key(c, "judge_target"), &Value::Null, now)?;
                    strike(tx, c, cards, why, None, id, now)
                }
                Failure::MissingWork => state(tx, c, "ready", now),
                Failure::NewDecision => {
                    kv_set(tx, &key(c, "judge_target"), &Value::Null, now)?;
                    state(tx, c, "ready", now)
                }
                Failure::NewTests => {
                    kv_set(tx, &key(c, "judge_target"), &Value::Null, now)?;
                    state(tx, c, "waiting", now)
                }
            }
        })?;
        Ok(true)
    }

    fn after_merge(&mut self, id: &str) -> Result<()> {
        let cards = self.cards()?;
        let c = cards
            .iter()
            .find(|c| c.id == id)
            .ok_or(Error::Invalid("missing merged card"))?;
        let now = self.now();
        write(self.conn, |tx| {
            reset_answered(tx, c, &cards, now)?;
            work::save_card_retry(tx, &c.id, &work::CardRetry::default(), now)?;
            kv_set(tx, &key(c, "judge_target"), &Value::Null, now)?;
            kv_set(tx, &key(c, "infra_streak"), &json!(0), now)
        })?;
        self.git_failures = 0;
        self.probe_after = None;
        self.retry_at.remove(id);
        Ok(())
    }

    /// Idempotent after a crash between a durable MERGED and its follow-up.
    pub(super) fn settle_goals(
        &mut self,
        enqueue_e2e: bool,
        only_goal: Option<&str>,
    ) -> Result<bool> {
        let now = self.now();
        let cards = self.cards()?;
        let mut changed = false;
        for c in cards.iter().filter(|c| {
            c.state == CardState::Pinned
                && c.spec.kind == CardKind::Test
                && only_goal.is_none_or(|id| c.goal_id == id)
        }) {
            if c.spec.end_to_end {
                if enqueue_e2e && mergeq::e2e_gate(c, cards.iter()).is_ok_and(|gate| gate.ready) {
                    write(self.conn, |tx| {
                        work::enqueue_merge(tx, &c.repo_id, &c.id, None, now)?;
                        state(tx, c, "queued", now)
                    })?;
                    changed = true;
                }
            } else {
                let builds = rules::build_cards_of(c, &cards);
                let end = if builds.iter().any(|b| b.state != CardState::Merged) {
                    None
                } else if !builds.is_empty() {
                    Some("merged")
                } else {
                    dropped_with_its_builds(c, &cards).then_some("cancelled")
                };
                if let Some(end) = end {
                    write(self.conn, |tx| {
                        work::save_card_retry(tx, &c.id, &work::CardRetry::default(), now)?;
                        state(tx, c, end, now)
                    })?;
                    changed = true;
                }
            }
        }
        for goal in read::list_goals(self.conn, Some(self.repo), Some(&["active"]))? {
            if only_goal.is_some_and(|id| goal.id != id) {
                continue;
            }
            let own = read::list_cards(
                self.conn,
                read::CardFilter {
                    goal_id: Some(&goal.id),
                    ..Default::default()
                },
            )?;
            let of = |state: &str| own.iter().filter(|c| c.state == state).count();
            let merged = of("merged");
            // A skipped card is finished too, even when no other is left (§25.6). A goal
            // without cards is still being planned. While an undo of it is open, a card that
            // counts as merged may be undone.
            if !own.is_empty()
                && merged + of("cancelled") == own.len()
                && !(orch_store::user_version(self.conn)? >= 4
                    && undo::has_open_revert_for_goal(self.conn, &goal.id)?)
            {
                write(self.conn, |tx| {
                    // `set_goal_state` also moves the phase to `done`, which stays the end of
                    // a goal made without Screen 0. A Screen 0 goal that was `running` stays
                    // `running` until its completion briefing moves it on to `briefing`
                    // (DESIGN.md §25.0); the pass below makes that briefing.
                    let running = orch_store::user_version(tx)? >= 4
                        && tx.query_row(
                            "SELECT g.phase = 'running' AND EXISTS \
                             (SELECT 1 FROM phase0_sessions s WHERE s.goal_id = g.id) \
                             FROM goals g WHERE g.id = ?1",
                            [&goal.id],
                            |r| r.get::<_, bool>(0),
                        )?;
                    work::set_goal_state(tx, &goal.id, "done", now)?;
                    super::finish::lands_alone(tx, &goal.id, now)?;
                    if running {
                        orch_store::v4::set_goal_phase(tx, &goal.id, "running", now)?;
                    }
                    event(
                        tx,
                        "goal_state",
                        Level::Info,
                        &[("goal", &goal.id), ("repo", self.repo)],
                        json!({"state":"done","cards":merged}),
                        now,
                    )
                })?;
                self.request_source_compare();
                changed = true;
            }
        }
        changed |= self.brief_finished_goals(only_goal, now)?;
        Ok(changed)
    }

    /// Make the completion briefing of every finished Screen 0 goal still in phase `running`: the
    /// goals finished just now, and any left by a crash between the `done` write and its
    /// briefing. The goal's `done` is already committed and no longer `active`, so a failed
    /// briefing must not skip the source compare or the other goals, nor fail the tick. It leaves
    /// a warning event and is tried again [`BRIEF_RETRY_S`] later; from the [`BRIEF_TRIES`]th
    /// failure on, a plain one takes its place. A briefing that is not ready yet (`Ok(None)`,
    /// e.g. a failed required proof) leaves the goal `running` for a later pass.
    fn brief_finished_goals(&mut self, only_goal: Option<&str>, now: f64) -> Result<bool> {
        use crate::phase0::gate;
        use crate::uxview::briefing;
        if orch_store::user_version(self.conn)? < 4 {
            return Ok(false);
        }
        let goals = gate::unbriefed_goals(self.conn, Some(self.repo))?;
        if goals.is_empty() {
            return Ok(false);
        }
        let share_target = super::apply::verify_share_target(self.conn);
        let mut changed = false;
        for goal_id in goals
            .iter()
            .filter(|id| only_goal.is_none_or(|only| only == id.as_str()))
        {
            let (failed, last) = gate::unwritten(self.conn, goal_id)?.unwrap_or_default();
            if (failed > 0 && now < last + BRIEF_RETRY_S)
                || gate::holds_briefing(self.conn, goal_id)?
            {
                continue;
            }
            let git = Some(self.git);
            let ids = [("goal", goal_id.as_str()), ("repo", self.repo)];
            let mut made =
                briefing::generate_goal_done_briefing(self.conn, git, goal_id, share_target, now);
            if let Err(err) = &made {
                let reason = py_prefix(&redact(&err.to_string()), 300).to_owned();
                let _ = write(self.conn, |tx| {
                    gate::note_unwritten(tx, goal_id, failed + 1, now)?;
                    let log = json!({"state":"running","briefing":false,"reason":reason});
                    event(tx, "goal_state", Level::Warn, &ids, log, now)
                });
                changed = true;
                if failed + 1 >= BRIEF_TRIES {
                    made = briefing::generate_plain_briefing(
                        self.conn,
                        git,
                        goal_id,
                        share_target,
                        now,
                    );
                }
            }
            if let Ok(Some(_)) = made {
                crate::estimate::record_goal(self.conn, goal_id, now);
                write(self.conn, |tx| {
                    gate::clear_unwritten(tx, goal_id)?;
                    let log = json!({"state":"done","briefing":true});
                    event(tx, "goal_state", Level::Info, &ids, log, now)
                })?;
                changed = true;
            }
        }
        Ok(changed)
    }
}

/// Whether every build of a pinned test card was dropped: its tests ride to main with a build,
/// so they never get there, and the card would keep its goal open for good. While another card
/// that waited for the pin goes on, it stays.
fn dropped_with_its_builds(test: &Card, cards: &[Card]) -> bool {
    !rules::red_check_builds(test, cards).is_empty()
        && !cards.iter().any(|c| {
            c.spec.depends_on.contains(&test.id)
                && !matches!(c.state, CardState::Merged | CardState::Cancelled)
        })
}
