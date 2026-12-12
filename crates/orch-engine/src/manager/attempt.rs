//! READY -> RUNNING -> CHECKING (or RED_CHECK) -> JUDGING.
//! Hold blocked changes only after their checks and retain the snapshot for resume.

use orch_store::read::{self, AttemptRow};
use orch_store::work::{self, Finish, NewAttempt, Usage};
use orch_store::write;
use orch_store::write::{IdKind, kv_set};
use serde_json::{Value, json};

use super::engine::{
    Engine, Error, LOCK, Result, event, key, last_success, state, test_ids, tree_paths,
};
use super::holds::{hold, strike};
use super::ports::{Check, CheckResult, Work, WorkResult};
use super::rules;
use crate::events::Level;
use crate::gitops::{Canonical, LockError, WIP_PREFIX, content_id, glob_text};
use crate::mergeq::MAIN_REF;
use crate::model::{Card, CardKind, CardState, HoldKind, Size, kind_str};
use crate::redact::redact;
use crate::router::{self, Offering};
use crate::{acceptance, cards, intake, sizing};

pub(super) const INFRA_LIMIT: u32 = 5;

impl Engine<'_> {
    pub(super) fn schedule(&mut self) -> Result<bool> {
        let cards = self.cards()?;
        let mut ready: Vec<_> = cards
            .iter()
            .filter(|c| c.state == CardState::Ready)
            .collect();
        ready.sort_by(|a, b| a.created_at.total_cmp(&b.created_at).then(a.id.cmp(&b.id)));
        for card in ready {
            if !self.due(&card.id)
                || cards.iter().any(|c| {
                    (c.lineage_id == card.lineage_id
                        || c.spec.owns_paths.iter().any(|p| {
                            card.spec
                                .owns_paths
                                .iter()
                                .any(|q| crate::protected::globs_may_overlap(p, q, true))
                        }))
                        && matches!(
                            c.state,
                            CardState::Running
                                | CardState::Checking
                                | CardState::RedCheck
                                | CardState::Judging
                                | CardState::Queued
                                | CardState::Merging
                        )
                })
            {
                continue;
            }
            let Some(lin) = read::get_lineage(self.conn, &card.lineage_id)? else {
                continue;
            };
            if lin.held {
                continue;
            }
            let mut routes: Vec<_> = self
                .offerings
                .iter()
                .filter(|o| {
                    self.available(o)
                        && (card.spec.kind != CardKind::Build
                            || self.verifiers.iter().any(|v| {
                                self.available(v) && !router::same_model(&o.model, &v.model)
                            }))
                })
                .cloned()
                .collect();
            if card.spec.kind == CardKind::Build
                && let Some(a) = &card.spec.acceptance
                && let Some(author) = last_success(self.conn, &a.card)?
                && routes.iter().any(|o| o.id != author.offering_id)
            {
                routes.retain(|o| o.id != author.offering_id);
            }
            let ladder = router::effort_ladder(&routes, card.spec.size_planned);
            if let Some((o, effort)) = router::ladder_step(&ladder, lin.strikes as usize)
                && self.attempt(card, &cards, o, effort.as_deref())?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn attempt(
        &mut self,
        c: &Card,
        cards: &[Card],
        o: &Offering,
        effort: Option<&str>,
    ) -> Result<bool> {
        if cards::placement_problem(&c.spec, cards::WORKER_RUNNERS).is_some() {
            self.hold(c, HoldKind::CardProblem, "no supported worker placement")?;
            return Ok(true);
        }
        let pins = if c.spec.kind == CardKind::Build {
            match self.pins(c, cards) {
                Ok(Some((_, own))) => vec![own],
                Ok(None) => return Ok(false),
                Err(e) => {
                    self.hold(c, HoldKind::Infra, &format!("cannot load acceptance: {e}"))?;
                    return Ok(true);
                }
            }
        } else {
            vec![]
        };
        let (base, start, seed) = {
            let _lock = match self.git.lock(LOCK) {
                Ok(l) => l,
                Err(LockError::Busy(_)) => return Ok(false),
                Err(e) => return Err(Error::Candidate(e.into())),
            };
            let base = self.git.rev_parse(MAIN_REF)?;
            let start = if pins.is_empty() {
                self.git.tree_of(&base)?
            } else {
                acceptance::build_start_tree(self.git, &base, &pins, None)?
            };
            let seed = read::kv_get(self.conn, &key(c, "resume_seed"))?
                .filter(|v| v["start_tree"] == start)
                .and_then(|v| self.git.tree_of(v["tree"].as_str()?).ok());
            (base, start, seed)
        };
        let problems = intake::base_tree_problems(&c.spec, &tree_paths(self.git, &start)?);
        if !problems.is_empty() {
            self.hold(
                c,
                HoldKind::CardProblem,
                &format!("invalid start tree: {problems:?}"),
            )?;
            return Ok(true);
        }
        let now = self.now();
        let id = write(self.conn, |tx| {
            let id = work::issue_id(tx, IdKind::Attempt)?;
            work::insert_attempt(
                tx,
                &NewAttempt {
                    id: &id,
                    card_id: &c.id,
                    lineage_id: &c.lineage_id,
                    role: kind_str(c.spec.kind),
                    offering_id: &o.id,
                    host_id: "local",
                    base_sha: &base,
                    start_tree: &start,
                    started_at: now,
                    pgid: None,
                },
            )?;
            state(tx, c, "running", now)?;
            event(
                tx,
                "attempt_started",
                Level::Info,
                &[("card", &c.id), ("attempt", &id)],
                json!({"effort":effort}),
                now,
            )?;
            Ok(id)
        })?;
        let result = self.ports.worker.run(Work {
            git: self.git,
            card: c,
            attempt_id: &id,
            offering: o,
            effort,
            base_sha: &base,
            start_tree: &start,
            seed_tree: seed.as_deref(),
        });
        self.finish(c, cards, &id, &base, &start, result)?;
        Ok(true)
    }

    fn finish(
        &mut self,
        c: &Card,
        cards: &[Card],
        id: &str,
        base: &str,
        start: &str,
        result: WorkResult,
    ) -> Result<()> {
        let (tree, served, blocked, mut failed) = match result {
            WorkResult::Succeeded { tree, served_model } => (Some(tree), served_model, None, None),
            WorkResult::Blocked { tree, reason } => (tree, None, Some(redact(&reason)), None),
            WorkResult::Failed(reason) => (None, None, None, Some(redact(&reason))),
        };
        // Anchor the snapshot so that git gc cannot remove a pending check or resume seed.
        let snapshot = tree
            .map(|tree| {
                let tree = self.git.tree_of(&tree)?;
                let head = self.git.commit_for_tree(&tree, Some(base))?;
                self.git.set_ref(&format!("{WIP_PREFIX}{id}"), &head)?;
                Ok::<_, Error>(tree)
            })
            .transpose();
        let now = self.now();
        let tree = match snapshot {
            Ok(t) => t,
            Err(e) => {
                write(self.conn, |tx| {
                    work::finish_attempt(
                        tx,
                        id,
                        &Finish {
                            outcome: "transient",
                            reason: Some("cannot collect result tree"),
                            result_tree: None,
                            counts_as_failure: false,
                            usage: Usage::default(),
                            ended_at: now,
                        },
                    )?;
                    hold(
                        tx,
                        c,
                        HoldKind::Infra,
                        "cannot collect result tree",
                        None,
                        None,
                        now,
                    )
                })?;
                return Err(e);
            }
        };
        let changed = tree.as_deref().is_some_and(|t| t != start);
        if blocked.is_none() && tree.is_some() && !changed {
            failed = Some("no change".into());
        }
        let outcome = if failed.is_some() {
            "task_fail"
        } else {
            "succeeded"
        };
        let mark = json!({"outcome":outcome,"reason":failed,"counts_as_failure":failed.is_some(),
            "worker_status":if blocked.is_some(){"blocked"}else{"done"},"blocked_reason":blocked,
            "leaked":false,"result_tree":tree,"changed":changed,"claims":null,"at":now});
        write(self.conn, |tx| {
            work::set_attempt_end_mark(tx, id, &mark)?;
            if tree.is_some() && read::kv_get(tx, &key(c, "resume_seed"))?.is_some() {
                kv_set(tx, &key(c, "resume_seed"), &Value::Null, now)?;
            }
            work::finish_attempt(
                tx,
                id,
                &Finish {
                    outcome,
                    reason: failed.as_deref(),
                    result_tree: tree.as_deref(),
                    counts_as_failure: failed.is_some(),
                    usage: Usage {
                        served_model: served.as_deref(),
                        ..Usage::default()
                    },
                    ended_at: now,
                },
            )?;
            event(
                tx,
                "attempt_finished",
                Level::Info,
                &[("card", &c.id), ("attempt", id)],
                json!({"outcome":outcome,"changed":changed}),
                now,
            )?;
            if failed.is_some() || !changed {
                kv_set(tx, &key(c, "infra_streak"), &json!(0), now)?;
            }
            if let Some(reason) = failed {
                strike(tx, c, cards, &reason, Some(id), None, now)
            } else if let Some(reason) = blocked.filter(|_| !changed) {
                hold(
                    tx,
                    c,
                    HoldKind::Blocked,
                    &format!("blocked: {reason}"),
                    None,
                    None,
                    now,
                )
            } else {
                state(tx, c, "checking", now)
            }
        })?;
        Ok(())
    }

    pub(super) fn dispatch_checks(&mut self) -> Result<bool> {
        let cards = self.cards()?;
        let mut changed = false;
        for c in cards
            .iter()
            .filter(|c| matches!(c.state, CardState::Checking | CardState::RedCheck))
        {
            if !self.due(&c.id) {
                continue;
            }
            let now = self.now();
            if let Some(att) = last_success(self.conn, &c.id)? {
                self.check_attempt(c, &cards, &att)?;
            } else {
                write(self.conn, |tx| state(tx, c, "ready", now))?;
            }
            changed = true;
        }
        Ok(changed)
    }

    fn check_attempt(&mut self, c: &Card, cards: &[Card], a: &AttemptRow) -> Result<()> {
        let now = self.now();
        let tree = a
            .result_tree
            .as_deref()
            .ok_or(Error::Invalid("missing worker tree"))?;
        let pins = if c.spec.kind == CardKind::Build {
            match self.pins(c, cards) {
                Ok(Some(pins)) => Some(pins),
                Ok(None) => {
                    write(self.conn, |tx| state(tx, c, "waiting", now))?;
                    return Ok(());
                }
                Err(e) => {
                    return self.hold(c, HoldKind::Infra, &format!("cannot load acceptance: {e}"));
                }
            }
        } else {
            None
        };
        let globs = pins
            .as_ref()
            .map_or(&[][..], |(full, _)| full.paths.as_slice());
        if c.spec.kind == CardKind::Test && c.state == CardState::Checking {
            write(self.conn, |tx| state(tx, c, "red_check", now))?;
        }
        let mark = work::attempt_end_mark(self.conn, &a.id)?;
        let blocked = mark
            .as_ref()
            .filter(|m| m["worker_status"] == "blocked")
            .map(|m| m["blocked_reason"].as_str().unwrap_or(""));
        let cid = self
            .git
            .diff_text(&a.start_tree, tree, globs)
            .ok()
            .map(|d| content_id(&d))
            .filter(|s| !s.is_empty());
        let size_globs = pins.as_ref().map_or_else(
            || {
                c.spec
                    .acceptance
                    .as_ref()
                    .map_or(&[][..], |a| a.paths.as_slice())
            },
            |(_, own)| own.paths.as_slice(),
        );
        let size = actual_size(self.git, &a.start_tree, tree, size_globs).ok();
        write(self.conn, |tx| {
            work::set_attempt_content_id(tx, &a.id, cid.as_deref())?;
            work::set_attempt_size(tx, &a.id, size.map(Size::as_str))
        })?;
        if blocked.is_none()
            && cid.is_some()
            && let Some(fail) =
                work::lineage_fails_by_patch_id(self.conn, &c.id, "", cid.as_deref())?.last()
        {
            write(self.conn, |tx| {
                strike(
                    tx,
                    c,
                    cards,
                    "same change as a failed verdict",
                    Some(&a.id),
                    Some(&fail.id),
                    now,
                )
            })?;
            return Ok(());
        }
        let (paths, ids) = goal_inputs(c, cards);
        let required = if c.spec.kind == CardKind::Test {
            rules::test_card_ids(c, cards)
        } else {
            test_ids(c).to_vec()
        };
        let red_base = if c.spec.end_to_end {
            self.red_base(c, cards, &a.base_sha)?
        } else {
            None
        };
        let report = self.ports.checker.check(Check {
            git: self.git,
            card: c,
            attempt_id: &a.id,
            base_tree: &self.git.tree_of(&a.base_sha)?,
            red_base_tree: red_base.as_deref(),
            pin: pins.as_ref().map(|(_, own)| own),
            from_tree: &a.start_tree,
            tree,
            recheck: false,
            acceptance_paths: &paths,
            test_ids: &ids,
            required_test_ids: &required,
        });
        self.checked(c, cards, a, blocked, report)
    }

    /// Undo only this goal's build paths, newest first. Tests, chores and
    /// unrelated goals must still be present when the checker looks for red.
    fn red_base(&self, c: &Card, cards: &[Card], base: &str) -> Result<Option<String>> {
        use crate::gitops::{CanonicalError, Run, check_oid};
        let mut tree = None;
        for row in work::goal_build_merges(self.conn, &c.goal_id)?
            .into_iter()
            .rev()
        {
            let (Some(head), Some(old)) = (row.candidate_sha, row.expected_old_sha) else {
                continue;
            };
            let result = self
                .git
                .run(
                    &[
                        "merge-base",
                        "--is-ancestor",
                        check_oid(&head).map_err(CanonicalError::from)?,
                        base,
                    ],
                    Run {
                        ok: &[0, 1, 128],
                        ..Default::default()
                    },
                )
                .map_err(CanonicalError::from)?;
            if result.returncode != 0 {
                continue;
            }
            let Some(build) = cards.iter().find(|b| b.id == row.card_id) else {
                continue;
            };
            tree = Some(self.git.overlay(
                tree.as_deref().unwrap_or(base),
                &old,
                &build.spec.owns_paths,
            )?);
        }
        Ok(tree)
    }

    fn checked(
        &mut self,
        c: &Card,
        cards: &[Card],
        a: &AttemptRow,
        blocked: Option<&str>,
        report: CheckResult,
    ) -> Result<()> {
        let now = self.now();
        let retry = key(c, "check_infra_streak");
        let (checks, text) = match &report {
            CheckResult::Pass => ("pass", "checks passed".into()),
            CheckResult::CardProblem(s) => ("card_problem", redact(s)),
            CheckResult::Fail(s) => ("fail", redact(s)),
            CheckResult::Infra(s) => {
                let n = read::kv_get(self.conn, &retry)?
                    .filter(|p| p["attempt"] == a.id)
                    .and_then(|p| p["n"].as_u64())
                    .unwrap_or(0)
                    .min(5) as u32
                    + 1;
                if n < INFRA_LIMIT {
                    write(self.conn, |tx| {
                        kv_set(tx, &retry, &json!({"attempt":a.id,"n":n}), now)
                    })?;
                    self.retry_at
                        .insert(c.id.clone(), now + 30.0 * f64::from(1 << (n - 1)));
                    return Ok(());
                }
                ("infra", redact(s))
            }
        };
        let problem = matches!(report, CheckResult::CardProblem(_));
        let fp = problem.then(|| self.fingerprint(c, None)).transpose()?;
        write(self.conn, |tx| {
            kv_set(tx, &retry, &Value::Null, now)?;
            kv_set(tx, &key(c, "infra_streak"), &json!(0), now)?;
            if checks != "pass" {
                event(
                    tx,
                    "check_failed",
                    Level::Info,
                    &[("card", &c.id), ("attempt", &a.id)],
                    json!({"stage":checks,"infra":checks=="infra"}),
                    now,
                )?;
            }
            if let Some(reason) = blocked {
                let mut facts = json!({"checks":checks,"check_report":text.chars().take(4000).collect::<String>()});
                if checks == "fail" {
                    facts["test_ids"] = json!(test_ids(c));
                }
                kv_set(
                    tx,
                    &key(c, "resume_seed"),
                    &json!({"attempt":a.id,"start_tree":a.start_tree,"tree":a.result_tree}),
                    now,
                )?;
                if problem {
                    facts["blocked_reason"] = json!(reason);
                    return hold(
                        tx,
                        c,
                        HoldKind::CardProblem,
                        &text,
                        fp.as_ref(),
                        Some(&facts),
                        now,
                    );
                }
                return hold(
                    tx,
                    c,
                    HoldKind::Blocked,
                    &format!("blocked: {reason}"),
                    None,
                    Some(&facts),
                    now,
                );
            }
            match report {
                CheckResult::Pass => state(tx, c, "judging", now),
                CheckResult::CardProblem(_) => {
                    hold(tx, c, HoldKind::CardProblem, &text, fp.as_ref(), None, now)
                }
                CheckResult::Fail(_) => strike(tx, c, cards, &text, Some(&a.id), None, now),
                CheckResult::Infra(_) => hold(tx, c, HoldKind::Infra, &text, None, None, now),
            }
        })?;
        Ok(())
    }
}

pub(super) fn goal_inputs(c: &Card, cards: &[Card]) -> (Vec<String>, Vec<String>) {
    let goal: Vec<_> = cards
        .iter()
        .filter(|other| other.goal_id == c.goal_id)
        .cloned()
        .collect();
    rules::goal_acceptance(&goal)
}

pub(super) fn actual_size(
    git: &Canonical,
    from: &str,
    tree: &str,
    globs: &[String],
) -> Result<Size> {
    let stats: Vec<_> = git
        .numstat(from, tree, globs)?
        .into_iter()
        .map(|s| sizing::NumStat {
            path: glob_text(&s.path).into_owned(),
            added: s.added,
            deleted: s.deleted,
        })
        .collect();
    let mut paths = Vec::new();
    let mut texts = Vec::new();
    for change in git.changes(from, tree, globs)? {
        let path = glob_text(&change.path).into_owned();
        if path
            .rsplit('/')
            .next()
            .is_some_and(|p| p.eq_ignore_ascii_case("pyproject.toml"))
        {
            let read = |blob: &str| git.blob_text(blob, u64::MAX).map(|b| b.text.into_bytes());
            texts.push((
                path.clone(),
                (
                    change.old_blob.as_deref().map(read).transpose()?,
                    change.new_blob.as_deref().map(read).transpose()?,
                ),
            ));
        }
        paths.push(path);
    }
    Ok(sizing::actual_size(&stats, &paths, globs, &texts, &sizing::DEFAULT_THRESHOLDS).size)
}
