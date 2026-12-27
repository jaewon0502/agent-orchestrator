//! Keep a verdict tied to the exact diff, including when main moved and the
//! queue sent a candidate back for a fresh judgment.

use orch_contract::{BasePolarity, PlaybookKind, VerdictValue};
use orch_harness::event::Problem;
use orch_store::gates;
use orch_store::read::{self, AttemptRow};
use orch_store::work::{self, JudgeProblem, NewVerdict};
use orch_store::{write, write::kv_set};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::attempt::goal_inputs;
use super::codec::enum_text;
use super::engine::{Engine, Error, LOCK, Result, event, key, state};
use super::guards;
use super::holds::{hold, reset_answered, strike};
use super::line_checks;
use super::ports::{Review, WorkerFailure};
use super::readiness::Place;
use super::rules;
use super::worker_failure::CONTENT_REFUSED;
use crate::acceptance::{self, PinError, PinInput};
use crate::decisions;
use crate::events::Level;
use crate::gitops::{EXEC_MODE, FILE_MODE, WIP_PREFIX, content_id};
use crate::mergeq;
use crate::model::{Card, CardKind, HoldKind};
use crate::policy::control;
use crate::problem_codes::{JUDGE_DIFF_UNREAD, JUDGE_FIX_OUTSIDE_OWNS, JUDGE_PASS_WITH_HIGH};
use crate::router::{self, Diversity};
use single::Judged;

mod fix;
pub(super) mod single;

/// judging.py: the second answer on one candidate that the same rule refuses holds the card.
const JUDGE_RULE_ERRORS_HOLD: i64 = 2;
/// What such a hold says of answers that let the change pass.
pub(crate) const JUDGES_PASSED: &str = "judges passed this change";
/// How long a verifier that failed on a card is passed over for it.
const JUDGE_EXCLUDE_S: f64 = 900.0;

/// What a recorded verdict leads to.
enum Next {
    /// To the merge queue, or for a test card to its pin.
    Pass,
    /// Back for the one fix of a conditional pass, from the judged tree.
    Fix,
    Strike(&'static str),
    /// The verdict decides nothing: another judge gets the change.
    Again,
    Hold {
        kind: HoldKind,
        why: String,
        problem: Problem,
    },
}

/// What the rubric adds for a goal that fixes a bug (§25.4): a patch over the symptom is no
/// fix. It is not in the template, so that it also holds for a rubric applied before it.
const BUGFIX_RUBRIC: &str = include_str!("bugfix_rubric.md");

struct Target {
    head: String,
    from: String,
    tree: String,
    patch_id: String,
    diff: Vec<u8>,
    cid: String,
    /// The merge candidate, when it is judged and not the attempt's own result.
    candidate: Option<String>,
}

fn identity(snapshot: &Value) -> Option<(&str, &str)> {
    Some((
        snapshot.get("model_vendor")?.as_str()?,
        snapshot.get("model")?.as_str()?,
    ))
}

/// The items of the rubric that have an id (§27.8 rule 13).
const RUBRIC_ITEMS: [&str; 4] = [
    "comment_flood",
    "symptom_patch",
    "implementation_test",
    "feature_map_stale",
];

/// The rubric's item a finding is about: its text starts with the id, or its kind is one.
fn rubric_item(finding: &Value) -> Option<&'static str> {
    let text = finding["text"].as_str().unwrap_or_default().trim_start();
    let text = text.trim_start_matches('`');
    RUBRIC_ITEMS
        .into_iter()
        .find(|id| finding["kind"] == *id || text.starts_with(id))
}

/// How much of the code a change adds is comments (§27.8 rule 13): a fact for the judge, never
/// a failure. Nothing for a change that adds no code.
fn comment_density(diff: &[u8]) -> String {
    let (comments, all) = super::added::parse(diff)
        .iter()
        .filter_map(|(path, added)| {
            line_checks::comment_lines(path, &added.text, added.numbers.as_deref())
        })
        .fold((0, 0), |sum, file| (sum.0 + file.0, sum.1 + file.1));
    if all == 0 {
        return String::new();
    }
    format!("\n- comment_density: {comments} of the {all} code lines this change adds are comments")
}

impl Engine<'_> {
    pub(super) fn dispatch_judge(
        &mut self,
        card: &Card,
        cards: &[Card],
        att: &AttemptRow,
    ) -> Result<bool> {
        let globs = if card.spec.kind == CardKind::Build {
            let pins = self.pins(card, cards);
            if let Ok(pins) = &pins
                && self.tests_remade(card, cards, att, pins.as_ref().map(|(_, own)| own))?
            {
                let now = self.now();
                write(self.conn, |tx| {
                    kv_set(tx, &key(card, "judge_target"), &Value::Null, now)?;
                    state(tx, card, "waiting", now)
                })?;
                return Ok(true);
            }
            match pins {
                Ok(Some((full, _))) => full.paths,
                _ => {
                    self.hold(
                        card,
                        HoldKind::Infra,
                        "cannot verify pinned tests for judgment",
                    )?;
                    return Ok(true);
                }
            }
        } else {
            vec![]
        };
        if self.local.is_some() && !self.current_target(card, att, cards, &globs)? {
            return Ok(false);
        }
        let target = self.target(card, att, &globs)?;
        self.review(card, cards, att, &target, &globs)
    }

    // Only a merge candidate may replace the original judgment target. A
    // pin must always describe the tested worker tree. Rebuild from the
    // attempt instead of trusting a delayed target from the card's KV row.
    fn current_target(
        &mut self,
        c: &Card,
        a: &AttemptRow,
        cards: &[Card],
        globs: &[String],
    ) -> Result<bool> {
        let key = key(c, "judge_target");
        let Some(target) = read::kv_get(self.conn, &key)?.filter(|v| !v.is_null()) else {
            return Ok(true);
        };
        if c.spec.kind == CardKind::Test {
            return Err(Error::Invalid("unexpected judgment target"));
        }
        if target["attempt_id"] != a.id {
            // Left over from an earlier attempt (a hold or a strike that did not clear
            // it). The reference judges the attempt then; an error here would stop the
            // manager for every card.
            let now = self.now();
            write(self.conn, |tx| kv_set(tx, &key, &Value::Null, now))?;
            return Ok(true);
        }
        let parent = target["main"]
            .as_str()
            .ok_or(Error::Invalid("missing target base"))?;
        let head = target["head"]
            .as_str()
            .ok_or(Error::Invalid("missing target head"))?;
        crate::gitops::check_oid(head).map_err(|_| Error::Invalid("invalid target head"))?;
        if self.git.rev_parse(&format!("{head}^"))? != parent {
            return Err(Error::Invalid("invalid target parent"));
        }
        let tree = a
            .result_tree
            .as_deref()
            .ok_or(Error::Invalid("missing result tree"))?;
        if self.git.rev_parse(mergeq::MAIN_REF)? != parent {
            // Main moved again during the wait. Re-enter the queue with the
            // original patch and let reuse_decision choose the next target.
            let (patch, _) =
                mergeq::verdict_patch_id(self.git, &a.start_tree, tree, globs, Some(LOCK))?;
            let now = self.now();
            write(self.conn, |tx| {
                kv_set(tx, &key, &Value::Null, now)?;
                work::enqueue_merge(tx, &c.repo_id, &c.id, Some(&patch), now)?;
                state(tx, c, "queued", now)
            })?;
            return Ok(false);
        }
        let pins = self.pins(c, cards)?;
        let candidate = mergeq::build_candidate(
            self.git,
            &mergeq::BuildInput {
                card: c,
                base_commit: &a.base_sha,
                start_tree: &a.start_tree,
                result_tree: tree,
                acceptance_globs: globs,
                own_globs: pins.as_ref().map(|(_, own)| own.paths.as_slice()),
                judged_head: None,
                main_ref: mergeq::MAIN_REF,
                stamp: mergeq::Stamp {
                    attempt_id: Some(&a.id),
                    ..Default::default()
                },
                lock_timeout: LOCK,
            },
        )?;
        if candidate.main_old != parent
            || target["from_tree"] != self.git.tree_of(parent)?
            || candidate.tree.is_none()
            || target["tree"].as_str() != candidate.tree.as_deref()
            || target["patch_id"] != candidate.patch_id
        {
            return Err(Error::Invalid("stale candidate for judgment"));
        }
        Ok(true)
    }

    fn target(&self, c: &Card, a: &AttemptRow, globs: &[String]) -> Result<Target> {
        let (from, tree, head, patch_id, merge) =
            if let Some(Value::Object(t)) = read::kv_get(self.conn, &key(c, "judge_target"))? {
                let get = |k: &str| {
                    t.get(k)
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .ok_or(Error::Invalid("incomplete judge target"))
                };
                (
                    get("from_tree")?,
                    get("tree")?,
                    get("head")?,
                    get("patch_id")?,
                    true,
                )
            } else {
                let tree = a
                    .result_tree
                    .clone()
                    .ok_or(Error::Invalid("missing result tree"))?;
                let head = self
                    .git
                    .ref_value(&format!("{WIP_PREFIX}{}", a.id))?
                    .unwrap_or_else(|| tree.clone());
                let (patch, _) =
                    mergeq::verdict_patch_id(self.git, &a.start_tree, &tree, globs, Some(LOCK))?;
                (a.start_tree.clone(), tree, head, patch, false)
            };
        if self.local.is_some() {
            for oid in [&from, &tree, &head] {
                crate::gitops::check_oid(oid)
                    .map_err(|_| Error::Invalid("invalid judgment target"))?;
            }
            if self.git.tree_of(&head)? != tree
                || self.git.tree_of(&from)? != from
                || mergeq::verdict_patch_id(self.git, &from, &tree, globs, Some(LOCK))?.0
                    != patch_id
            {
                return Err(Error::Invalid("inconsistent judgment target"));
            }
        }
        let diff = self.git.diff_text(&from, &tree, globs)?;
        let cid = content_id(&diff);
        Ok(Target {
            candidate: merge.then(|| head.clone()),
            head,
            from,
            tree,
            patch_id,
            diff,
            cid,
        })
    }

    /// Files of the change that no line rule read.
    fn binaries(&self, t: &Target) -> Result<usize> {
        let mut count = 0;
        for change in self.git.changes::<&str>(&t.from, &t.tree, &[])? {
            let regular = matches!(change.new_mode.as_str(), FILE_MODE | EXEC_MODE);
            if let Some(blob) = change.new_blob.as_deref().filter(|_| regular) {
                count += usize::from(self.git.blob_text(blob, 8000)?.binary);
            }
        }
        Ok(count)
    }

    /// The rubric's "proved by the manager" line (§8.2, DN-25), for the exact change a
    /// passed check recorded: nothing for a change no check ran on. Criteria and the full
    /// test are named only when a local interpreter ran them.
    fn proved_line(&self, c: &Card, a: &AttemptRow, t: &Target) -> Result<String> {
        let (checked, flaky): (i64, i64) = self
            .conn
            .query_row(
                "SELECT COUNT(*), COALESCE(MAX(json_extract(report, '$.flaky')), 0)
                 FROM check_results WHERE repo_id=? AND card_id=? AND attempt_id=?
                 AND from_tree=? AND tree=? AND purpose='attempt'
                 AND outcome IN ('pass', 'flaky')",
                (&c.repo_id, &c.id, &a.id, &t.from, &t.tree),
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|_| Error::Invalid("cannot read local check evidence"))?;
        if checked == 0 {
            return Ok(String::new());
        }
        let kind = c.spec.kind;
        let binaries = self.binaries(t)?;
        let unscanned = format!("binary files not scanned: {binaries}");
        let mut rules = vec!["owns_paths scope"];
        // Plan cards may change protected, hijack and test-config files (§9.3).
        if kind == CardKind::Plan {
            rules.push("control files unchanged");
        } else {
            rules.extend([
                "control and protected files unchanged",
                "no import-hijack files",
            ]);
        }
        rules.push("no symlinks or submodules");
        if matches!(kind, CardKind::Build | CardKind::Chore) {
            rules.push("acceptance test paths unchanged");
        }
        if kind == CardKind::Build {
            rules.push("no test files added or changed");
        }
        // The line rules read added text; a binary file has none.
        rules.push("no secrets in known formats in added text");
        if binaries > 0 {
            rules.push(&unscanned);
        }
        if let Some(local) = self
            .local
            .filter(|l| l.place.as_ref().is_some_and(Place::is_local))
        {
            let must_pass = super::planning::on_base(self.conn, c)? == BasePolarity::MustPass;
            if !c.spec.done_criteria.is_empty() {
                rules.push(if kind == CardKind::Test && must_pass {
                    "the new tests pass on the code as it is"
                } else if kind == CardKind::Test {
                    "the new tests fail before the implementation"
                } else {
                    "acceptance criteria passed"
                });
            }
            if kind != CardKind::Test && local.full_test.is_some() {
                rules.push(if flaky > 0 {
                    "tests passing on the base still pass (mixed results excluded), skips did not grow"
                } else {
                    "tests passing on the base still pass, skips did not grow"
                });
            }
        }
        let mut line = format!("\n- Proved by the manager: {}", rules.join(", "));
        if flaky > 0 {
            line.push_str(&format!(
                "\n- {flaky} tests gave mixed results: they do not count as passed"
            ));
        }
        Ok(line)
    }

    /// What the checks of the text of this change say besides that it passed (§27.8 rules 14 and
    /// 15): which guardrails held it, which could not run, and what they only tell. A change that
    /// was joined with main is checked after its verdict. Until then there is what was found on
    /// it before, and nothing is said to have passed.
    fn noted_lines(&self, c: &Card, a: &AttemptRow, t: &Target) -> Result<String> {
        let newest = |from: &str, tree: &str| -> Result<Option<String>> {
            self.conn
                .prepare(
                    "SELECT report FROM check_results WHERE repo_id=? AND card_id=?
                     AND attempt_id=? AND from_tree=? AND tree=? AND purpose='attempt'
                     AND outcome IN ('pass', 'flaky')
                     ORDER BY checked_at DESC, id DESC LIMIT 1",
                )
                .and_then(|mut q| {
                    q.query_map((&c.repo_id, &c.id, &a.id, from, tree), |row| row.get(0))?
                        .next()
                        .transpose()
                })
                .map_err(|_| Error::Invalid("cannot read local check evidence"))
        };
        if let Some(report) = newest(&t.from, &t.tree)? {
            return Ok(guards::told(&report));
        }
        let before = match (&t.candidate, &a.result_tree) {
            (Some(_), Some(tree)) => newest(&a.start_tree, tree)?,
            _ => None,
        };
        Ok(before.map_or_else(String::new, |r| guards::told_before(&r)))
    }

    fn review(
        &mut self,
        c: &Card,
        cards: &[Card],
        a: &AttemptRow,
        t: &Target,
        globs: &[String],
    ) -> Result<bool> {
        let prior = work::verdicts_by_patch_id(self.conn, &c.id, &t.patch_id, Some(&t.cid))?;
        // An alias can change its model or disappear while checks are running.
        // Only attempts predating the stored request need the live route (S22).
        let saved = read::kv_get(self.conn, &format!("attempt:{}:builder", a.id))?;
        let (vendor, requested) = if let Some(saved) = &saved {
            identity(saved).ok_or(Error::Invalid("invalid builder identity"))?
        } else {
            self.offerings
                .iter()
                .chain(self.verifiers)
                .find(|o| o.id == a.offering_id)
                .map(|o| (o.model_vendor.as_str(), o.model.as_str()))
                .unwrap_or_default()
        };
        let mut builds = Vec::new();
        // A person's fix names the model that answered for the work it was made on.
        let served = a
            .served_model
            .as_deref()
            .or_else(|| saved.as_ref()?.get("served_model")?.as_str());
        if let Some(m) = served.filter(|m| !m.is_empty()) {
            builds.push((vendor, m));
        }
        if !requested.is_empty() && !builds.contains(&(vendor, requested)) {
            builds.push((vendor, requested));
        }
        // One model writes and judges only what the person accepted for this goal (§23.1).
        let one = single::judged(
            self.conn,
            &c.goal_id,
            &builds,
            self.verifiers,
            &self.stops,
            &self.unavailable,
        )? == Judged::Same;
        // A durable test PASS survives a lock timeout or a restart before the
        // pin and card state were committed. Retry only the pin, never the judge.
        if c.spec.kind == CardKind::Test
            && let Some(pass) = prior.iter().rev().find(|r| {
                r.attempt_id == a.id
                    && r.head_sha == t.head
                    && r.verdict == "PASS"
                    && (one || r.diversity != "same_model_fresh")
            })
        {
            self.pin_pass(c, cards, a, t, &pass.id)?;
            return Ok(true);
        }
        let retry = work::get_card_retry(self.conn, &c.id)?.unwrap_or_default();
        let now = self.now();
        let mut available = Vec::new();
        for o in self.verifiers {
            if !self.available(o)
                || retry
                    .judge_excluded
                    .get(&o.id)
                    .is_some_and(|until| *until > now)
            {
                continue;
            }
            // A same-model PASS excludes this candidate's verifier until the
            // alias points to a different vendor or model (DN-01, S23).
            if !one
                && let Some(row) = prior.iter().rev().find(|r| {
                    r.attempt_id == a.id
                        && r.head_sha == t.head
                        && r.verdict == "PASS"
                        && r.diversity == "same_model_fresh"
                        && r.verifier_offering == o.id
                })
            {
                let saved = read::kv_get(self.conn, &format!("verdict:{}:verifier", row.id))?;
                if saved
                    .as_ref()
                    .and_then(identity)
                    .is_none_or(|id| id == (o.model_vendor.as_str(), o.model.as_str()))
                {
                    continue;
                }
            }
            available.push(o);
        }
        // Between judges as diverse, one that spends bought credits comes last (§12).
        available.sort_by_key(|o| self.on_credits(o));
        let Some((o, rank)) = router::select_verify(available, &builds) else {
            return Ok(false);
        };
        if (rank == Diversity::SameModelFresh && !one)
            || self.expected_verifier.is_some_and(|id| id != o.id)
        {
            return Ok(false);
        }
        let goal = read::get_goal(self.conn, &c.goal_id)?.ok_or(Error::Invalid("missing goal"))?;
        // What the person confirmed, the same text the worker got (§8.2).
        let mut brief = super::planning::goal_brief(self.conn, &goal, &c.id)?;
        if let Some(note) = crate::hold_actions::fix_note(self.conn, &c.id, &a.id)? {
            brief.push_str("\n\nThe person made this change by hand and says of it:\n");
            brief.push_str(&note);
        }
        let summary = read::kv_get(self.conn, &key(c, "check_summary"))?;
        let summary = summary.as_ref().and_then(Value::as_str).unwrap_or_default();
        if self.local.is_some() {
            let peak =
                crate::admission::prior_peak(&o.harness, c.spec.kind, Some(false), Some(false));
            if !self.may_start_worker(&c.id, peak, peak)?
                || self.interrupted()
                || crate::control::paused(self.conn)?
            {
                return Ok(false);
            }
            if summary.is_empty() {
                return Err(Error::Invalid("missing check summary"));
            }
        }
        let shown = match c.spec.proofs[..] {
            [] => String::new(),
            _ => super::proofs::facts(self.conn, self.git, c, &t.tree)?,
        };
        let summary = format!(
            "{summary}{}{}{}{shown}",
            self.proved_line(c, a, t)?,
            self.noted_lines(c, a, t)?,
            comment_density(&t.diff)
        );
        let summary = summary.as_str();
        // judge.py: the judge reads the applied default rubric, and the
        // verdict records which one (control/schema.py `rubric_version`).
        let mut rubric = super::applied::snapshot_of(self.conn)
            .and_then(|s| s.files.get("rubrics/default.md").cloned());
        if let Some(text) = &mut rubric
            && orch_store::v4::get_goal_v4_meta(self.conn, &c.goal_id)?
                .is_some_and(|goal| goal.playbook.as_deref() == Some(PlaybookKind::Bugfix.as_str()))
        {
            text.push_str(BUGFIX_RUBRIC);
        }
        if self.live_judge.is_some() && rubric.is_none() {
            self.hold(
                c,
                HoldKind::Infra,
                "the applied policy has no default rubric",
            )?;
            return Ok(true);
        }
        let rubric_version = rubric.as_deref().map_or_else(
            || "default".to_owned(),
            |text| control::rubric_version(control::DEFAULT_RUBRIC, text),
        );
        // A judge that passed the change without the files cut from its prompt gets no third
        // look: the second one is shown the changed lines alone, so that more of it fits.
        let bare = work::count_judge_problems(
            self.conn,
            &c.id,
            &a.id,
            t.candidate.as_deref(),
            JUDGE_DIFF_UNREAD,
        )? > 0;
        let bare_diff = bare
            .then(|| fix::shown(self.git, &t.from, &t.tree, globs, true))
            .transpose()?;
        let fixed = self.conditional_fix(c, a)?;
        let delta = match &fixed {
            Some(mark) => self.fix_delta(mark, t, globs, bare)?,
            None => None,
        };
        let (acceptance_paths, _) = goal_inputs(c, cards);
        // The fix of a conditional pass is a new attempt, held to what `main` says by then.
        let decisions = decisions::for_attempt(self.git, mergeq::MAIN_REF, self.now(), &c.spec)?;
        let review = Review {
            git: self.git,
            card: c,
            goal_prompt: &brief,
            attempt_id: &a.id,
            offering: o,
            from_tree: &t.from,
            tree: &t.tree,
            diff: bare_diff.as_deref().unwrap_or(&t.diff),
            rubric: rubric.as_deref().unwrap_or_default(),
            acceptance_paths: &acceptance_paths,
            decisions: &decisions,
            fix: delta.as_ref(),
        };
        let turn = self.local.map(|checks| checks.underway.judge(&c.id));
        let started = std::time::Instant::now();
        let before = crate::control::newest_event(self.conn)?;
        let (outcome, (findings, repro_tests), spend) =
            if let Some(judge) = self.live_judge.as_deref_mut() {
                // The model call runs aside while the manager thread answers people.
                super::ports::aside(self.pump.as_deref_mut(), self.conn, || {
                    let outcome = judge.try_judge(review, summary);
                    (outcome, judge.details(), judge.spend())
                })
            } else {
                let judge = self
                    .judge
                    .as_deref_mut()
                    .ok_or(Error::Invalid("judge is not connected"))?;
                (Ok(judge.judge(review)), Default::default(), None)
            };
        let took = started.elapsed().as_secs_f64();
        drop(turn);
        if let Some(limit) = spend.as_ref().and_then(|used| used.past_limit.as_deref()) {
            let all = self.verifiers.iter().chain(self.offerings);
            let now = self.now();
            let all = all.chain(self.all_offerings);
            super::worker_failure::note_credits(self.conn, *limit, o, all, now)?;
        }
        // As in the reference's `_record_judge_run`, every run whose CLI was spawned
        // (`jr.started`) has one ledger row, whatever happens next: the usage it reported, an
        // answer that was then refused included, or 0 tokens when it never answered. A run
        // refused before launch has none (`spend` is `None`). The row names the attempt it
        // judged, which leads to the goal whose verify share it counts in (DESIGN.md §27.3).
        // Its role tells it from the worker's own, so without that column it names none.
        if let Some(usage) = spend.as_ref().and_then(super::cli::Usage::ledger) {
            let tagged = orch_store::user_version(self.conn)? >= 4;
            let now = self.now();
            let paid = orch_store::routes::spends_credits(self.conn, &o.id, now)?;
            let row = work::LedgerRow {
                attempt_id: tagged.then_some(a.id.as_str()),
                offering_id: &o.id,
                usage: super::end_mark::priced(usage, paid),
                duration_s: Some(took),
            };
            write(self.conn, |tx| {
                let ledger_id = work::ledger_append(tx, &row, now)?;
                if tagged {
                    let _ = orch_store::v4::set_ledger_role_tag(tx, ledger_id, Some("verify"))?;
                }
                Ok(())
            })?;
        }
        // The person gave the goal up meanwhile: its card ends in a later step (§27.5).
        if super::cancel::cancelled(self.conn, &c.goal_id)? {
            return Ok(false);
        }
        if self.local.is_some() {
            self.refresh_routes()?;
            // A pause lets this review finish: its verdict is kept, and the next step waits.
            if self.interrupted()
                || !self.due(&c.id)
                || self.stopped("offering", &o.id)
                || self.stopped("vendor", &o.model_vendor)
                // An answer stands also when a worker beside it used up the account.
                || (outcome.is_err() && !self.available(o))
                // A person may have lifted the stop that ended this review.
                || (outcome.is_err() && crate::control::full_stop_since(self.conn, before)?)
            {
                return Ok(false);
            }
        }
        // An unavailable verifier must not shut down the supervisor or
        // turn a transport failure into a negative verdict.
        let v = match outcome {
            Ok(verdict) => verdict,
            Err(failure @ (WorkerFailure::AgyQuotaLeft | WorkerFailure::PolicyBlock)) => {
                let now = self.now();
                let mut retry = retry;
                write(self.conn, |tx| {
                    let classified = failure.for_card(tx, &c.id, None)?;
                    let (outcome, reason) = if classified == WorkerFailure::PolicyBlock {
                        ("policy_block", CONTENT_REFUSED)
                    } else {
                        ("transient", "agy 429 with quota left")
                    };
                    let mut payload = json!({"verdict":null,"outcome":outcome,"reason":reason});
                    if failure == WorkerFailure::AgyQuotaLeft {
                        let candidate = t.candidate.as_deref();
                        work::record_judge_agy_429(
                            tx, &c.id, &a.id, candidate, &o.id, outcome, now,
                        )?;
                        payload["problems"] =
                            json!([crate::problem_codes::JUDGE_AGY_429_QUOTA_LEFT]);
                    }
                    // A judge refusal is not a verdict. Exclude only this
                    // verifier for the card, leaving the tested tree intact.
                    retry
                        .judge_excluded
                        .insert(o.id.clone(), now + JUDGE_EXCLUDE_S);
                    work::save_card_retry(tx, &c.id, &retry, now)?;
                    event(
                        tx,
                        "verdict",
                        Level::Info,
                        &[("card", &c.id), ("attempt", &a.id), ("offering", &o.id)],
                        payload,
                        now,
                    )
                })?;
                return Ok(false);
            }
            Err(failure) if self.pump.is_some() => {
                let now = self.now();
                if failure == WorkerFailure::LoginRequired {
                    self.no_login = Some(o.harness.clone());
                }
                let mut retry = retry;
                write(self.conn, |tx| {
                    match failure {
                        WorkerFailure::LimitReached
                        | WorkerFailure::LimitUntil(_)
                        | WorkerFailure::ModelLimit(..)
                        | WorkerFailure::BillingBlocked
                        | WorkerFailure::ModelUnavailable => {
                            failure.apply_route(tx, o, self.verifiers.iter(), now)?;
                        }
                        // Nothing was started, for a busy seat or a stop. That says
                        // nothing about the verifier.
                        WorkerFailure::Transient if spend.is_none() => {}
                        _ => {
                            // A verifier can fail before launch, repeat a
                            // deterministic failure or stay out of service.
                            // Exclude its route for this review, so that the
                            // next one is asked, without disabling unrelated
                            // workers.
                            retry
                                .judge_excluded
                                .insert(o.id.clone(), now + JUDGE_EXCLUDE_S);
                            work::save_card_retry(tx, &c.id, &retry, now)?;
                        }
                    }
                    event(
                        tx,
                        "verdict",
                        Level::Warn,
                        &[("card", &c.id), ("attempt", &a.id), ("offering", &o.id)],
                        json!({"verdict":null,"reason":"verifier unavailable"}),
                        now,
                    )
                })?;
                self.retry_at.insert(c.id.clone(), now + 60.0);
                return Ok(false);
            }
            Err(_) => return Err(Error::Invalid("verifier did not return a trusted decision")),
        };
        let served = v
            .served_model
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(&o.model);
        let mut vendors = self
            .verifiers
            .iter()
            .chain(self.offerings)
            .filter(|x| !x.model.is_empty() && router::same_model(&x.model, served))
            .map(|x| x.model_vendor.as_str());
        let vendor = if v.served_model.as_deref().is_none_or(str::is_empty) {
            o.model_vendor.as_str()
        } else {
            // An unknown or ambiguous vendor cannot claim cross-vendor review.
            vendors
                .next()
                .filter(|v| vendors.all(|other| other == *v))
                .unwrap_or("")
        };
        let diversity = router::least_diversity(&builds, (vendor, served))
            .ok_or(Error::Invalid("missing worker identity"))?;
        let now = self.now();
        let size = Some(c.spec.size_planned);
        crate::estimate::record(self.conn, "judge", Some(&o.model), size, took, now);
        let digest: String = Sha256::digest(&t.diff)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let value = enum_text(&v.value);
        let verdict = NewVerdict {
            card_id: &c.id,
            attempt_id: &a.id,
            head_sha: &t.head,
            patch_id: &t.patch_id,
            diff_sha256: &digest,
            verifier_offering: &o.id,
            served_model: v.served_model.as_deref(),
            diversity: diversity.as_str(),
            rubric_version: &rubric_version,
            verdict: &value,
            findings: &findings,
            repro_tests: &repro_tests,
            cost_usd: None,
            content_id: Some(&t.cid),
        };
        let next = match v.value {
            VerdictValue::Pass => Next::Pass,
            VerdictValue::Fail => Next::Strike("verifier failed the change"),
            VerdictValue::PassConditional => match v.problems.first() {
                Some(problem) => Next::Hold {
                    kind: HoldKind::CardProblem,
                    why: format!(
                        "the judge asks for a fix in files that no worker of this card may change: {}",
                        problem.detail
                    ),
                    problem: problem.clone(),
                },
                None if fixed.is_some() => {
                    Next::Strike("the one fix of a conditional pass left something open")
                }
                None => Next::Fix,
            },
            _ => self
                .refused_twice(c, a, t, &v.problems)?
                .unwrap_or(Next::Again),
        };
        // The next attempt learns what was wrong with this change (§5, §10), as in the reference.
        let feedback = match next {
            Next::Pass | Next::Again => None,
            _ if v.value == VerdictValue::Error => None,
            _ => {
                let outcome = if v.value == VerdictValue::Fail {
                    "verifier_fail"
                } else {
                    "pass_conditional"
                };
                let mut h = self.handoff(c, a, outcome)?;
                h.verdict(&value, &findings, &repro_tests);
                if matches!(next, Next::Fix) {
                    h.must_fix(&findings);
                }
                Some(h)
            }
        };
        let fp = match next {
            Next::Hold {
                kind: HoldKind::CardProblem,
                ..
            } => Some(self.fingerprint(c, None)?),
            _ => None,
        };
        let raise = read::kv_get(self.conn, &key(c, "size_raised"))?.filter(|v| !v.is_null());
        let counts = one || diversity != Diversity::SameModelFresh;
        let queued = counts && c.spec.kind != CardKind::Test;
        let id = write(self.conn, |tx| {
            let id = work::insert_verdict(tx, &verdict, now)?;
            kv_set(
                tx,
                &format!("verdict:{id}:verifier"),
                &json!({"model_vendor":o.model_vendor, "model":o.model}),
                now,
            )?;
            let named = findings.iter().filter_map(rubric_item).collect();
            gates::rules_fired(tx, "judge", &c.goal_id, Some(&a.id), &named, now)?;
            let mut payload = json!({"verdict":verdict.verdict,"diversity":verdict.diversity});
            for problem in &v.problems {
                let problem = JudgeProblem {
                    card_id: &c.id,
                    attempt_id: &a.id,
                    candidate_sha: t.candidate.as_deref(),
                    offering_id: &o.id,
                    verdict_id: Some(&id),
                    code: &problem.code,
                    detail: &problem.detail,
                };
                work::record_judge_problem(tx, &problem, now)?;
            }
            if !v.problems.is_empty() {
                let codes: Vec<_> = v.problems.iter().map(|p| &p.code).collect();
                payload["problems"] = json!(codes);
            }
            if delta.is_some() {
                payload["fix_delta"] = json!(true);
            }
            if let Some(raise) = &raise {
                payload["size"] = raise.clone();
            }
            event(
                tx,
                "verdict",
                if matches!(v.value, VerdictValue::Pass | VerdictValue::PassConditional) {
                    Level::Info
                } else {
                    Level::Warn
                },
                &[("card", &c.id), ("attempt", &a.id), ("verdict", &id)],
                payload,
                now,
            )?;
            // Any other verdict closes this judgment: neither its target nor an earlier
            // conditional pass counts any longer.
            if !matches!(next, Next::Again) && (queued || !matches!(next, Next::Pass)) {
                kv_set(tx, &key(c, "judge_target"), &Value::Null, now)?;
                fix::forget(tx, c, now)?;
            }
            let saved = |why: &str| match feedback {
                Some(feedback) => feedback.save(tx, why, now),
                None => Ok(()),
            };
            match &next {
                Next::Pass if queued => {
                    work::enqueue_merge(tx, &c.repo_id, &c.id, Some(&t.patch_id), now)?;
                    state(tx, c, "queued", now)?;
                }
                // The tests are pinned below. A judge of the same model decides nothing here,
                // or the person accepted it.
                Next::Pass => {}
                Next::Fix => {
                    saved("conditional pass")?;
                    fix::send_back(tx, c, a, t, &id, now)?;
                }
                Next::Strike(why) => {
                    saved(why)?;
                    strike(tx, c, cards, why, Some(&a.id), Some(&id), now)?;
                }
                Next::Again => {
                    let mut retry = retry;
                    retry
                        .judge_excluded
                        .insert(o.id.clone(), now + JUDGE_EXCLUDE_S);
                    work::save_card_retry(tx, &c.id, &retry, now)?;
                }
                Next::Hold { kind, why, problem } => {
                    saved("conditional pass")?;
                    let facts = json!({"code":problem.code,"detail":problem.detail,"verdict":id});
                    hold(tx, c, *kind, why, fp.as_ref(), Some(&facts), now)?;
                }
            }
            Ok(id)
        })?;
        if v.value == VerdictValue::Pass && c.spec.kind == CardKind::Test && counts {
            self.pin_pass(c, cards, a, t, &id)?;
        }
        Ok(true)
    }

    /// The hold for an answer that a rule refuses, once it refused one on this candidate
    /// before (judging.py `_hold_repeated_rule_error`).
    fn refused_twice(
        &self,
        c: &Card,
        a: &AttemptRow,
        t: &Target,
        problems: &[Problem],
    ) -> Result<Option<Next>> {
        for problem in problems {
            let (kind, what) = match problem.code.as_str() {
                JUDGE_FIX_OUTSIDE_OWNS => (
                    HoldKind::CardProblem,
                    "judges ask for fixes in files outside the card's owns_paths".to_owned(),
                ),
                JUDGE_PASS_WITH_HIGH => (
                    HoldKind::Infra,
                    format!("{JUDGES_PASSED} while listing a high finding"),
                ),
                JUDGE_DIFF_UNREAD => (
                    HoldKind::Infra,
                    format!("{JUDGES_PASSED} without reading the files cut from their prompt"),
                ),
                _ => continue,
            };
            let candidate = t.candidate.as_deref();
            let before =
                work::count_judge_problems(self.conn, &c.id, &a.id, candidate, &problem.code)?;
            if before + 1 >= JUDGE_RULE_ERRORS_HOLD {
                return Ok(Some(Next::Hold {
                    kind,
                    why: format!("{what}: {}", problem.detail),
                    problem: problem.clone(),
                }));
            }
        }
        Ok(None)
    }

    fn pin_pass(
        &mut self,
        c: &Card,
        cards: &[Card],
        a: &AttemptRow,
        t: &Target,
        verdict: &str,
    ) -> Result<()> {
        let now = self.now();
        if !t.patch_id.is_empty()
            && let Some(fail) =
                work::lineage_fails_by_patch_id(self.conn, &c.id, &t.patch_id, Some(&t.cid))?.last()
        {
            let mut feedback = self.handoff(c, a, "verifier_fail")?;
            feedback.verdict(&fail.verdict, &fail.findings, &fail.repro_tests);
            write(self.conn, |tx| {
                feedback.save(tx, "cannot pin tests with a failed verdict", now)?;
                strike(
                    tx,
                    c,
                    cards,
                    "cannot pin tests with a failed verdict",
                    Some(&a.id),
                    Some(&fail.id),
                    now,
                )
            })?;
            return Ok(());
        }
        let input = PinInput {
            card_id: &c.id,
            base_commit: &a.base_sha,
            test_result_tree: &t.tree,
            acceptance_paths: &rules::test_card_paths(c, cards),
            lock: Some(LOCK),
        };
        self.drop_orphan_pins(std::slice::from_ref(c));
        match acceptance::pin(self.git, &input) {
            Ok(pin) => {
                write(self.conn, |tx| {
                    work::set_acceptance(tx, &c.id, &pin.git_ref, &pin.hashes_record(), now)?;
                    reset_answered(tx, c, cards, now)?;
                    state(tx, c, "pinned", now)
                })?;
                crate::estimate::record_card(self.conn, &c.id, now);
            }
            Err(PinError::Canonical(_) | PinError::Lock(_)) => {
                self.retry_at.insert(c.id.clone(), now + 60.0);
            }
            Err(e) => {
                let why = format!("cannot pin acceptance: {e}");
                let feedback = self.handoff(c, a, "task_fail")?;
                write(self.conn, |tx| {
                    feedback.save(tx, &why, now)?;
                    strike(tx, c, cards, &why, Some(&a.id), Some(verdict), now)
                })?;
            }
        }
        Ok(())
    }
}
