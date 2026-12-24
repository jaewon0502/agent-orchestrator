//! Keep a verdict tied to the exact diff, including when main moved and the
//! queue sent a candidate back for a fresh judgment.

use orch_contract::PlaybookKind;
use orch_store::read::{self, AttemptRow};
use orch_store::work::{self, NewVerdict};
use orch_store::{write, write::kv_set};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::engine::{Engine, Error, LOCK, Result, event, key, state};
use super::holds::{reset_answered, strike};
use super::ports::{Review, WorkerFailure};
use super::readiness::Place;
use super::rules;
use crate::acceptance::{self, PinError, PinInput};
use crate::events::Level;
use crate::gitops::{EXEC_MODE, FILE_MODE, WIP_PREFIX, content_id};
use crate::mergeq;
use crate::model::{Card, CardKind, HoldKind};
use crate::policy::control;
use crate::router::{self, Diversity};

/// judging.py: the second self-contradicting verdict on one candidate holds the card.
const JUDGE_RULE_ERRORS_HOLD: u64 = 2;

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
}

fn identity(snapshot: &Value) -> Option<(&str, &str)> {
    Some((
        snapshot.get("model_vendor")?.as_str()?,
        snapshot.get("model")?.as_str()?,
    ))
}

impl Engine<'_> {
    pub(super) fn dispatch_judge(
        &mut self,
        card: &Card,
        cards: &[Card],
        att: &AttemptRow,
    ) -> Result<bool> {
        let globs = if card.spec.kind == CardKind::Build {
            match self.pins(card, cards) {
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
        self.review(card, cards, att, &target)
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
        let (from, tree, head, patch_id) =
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
                (a.start_tree.clone(), tree, head, patch)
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
            if !c.spec.done_criteria.is_empty() {
                rules.push(if kind == CardKind::Test {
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

    fn review(&mut self, c: &Card, cards: &[Card], a: &AttemptRow, t: &Target) -> Result<bool> {
        let prior = work::verdicts_by_patch_id(self.conn, &c.id, &t.patch_id, Some(&t.cid))?;
        // A durable test PASS survives a lock timeout or a restart before the
        // pin and card state were committed. Retry only the pin, never the judge.
        if c.spec.kind == CardKind::Test
            && let Some(pass) = prior.iter().rev().find(|r| {
                r.attempt_id == a.id
                    && r.head_sha == t.head
                    && r.verdict == "PASS"
                    && r.diversity != "same_model_fresh"
            })
        {
            self.pin_pass(c, cards, a, t, &pass.id)?;
            return Ok(true);
        }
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
            if let Some(row) = prior.iter().rev().find(|r| {
                r.attempt_id == a.id
                    && r.head_sha == t.head
                    && r.verdict == "PASS"
                    && r.diversity == "same_model_fresh"
                    && r.verifier_offering == o.id
            }) {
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
        if rank == Diversity::SameModelFresh || self.expected_verifier.is_some_and(|id| id != o.id)
        {
            return Ok(false);
        }
        let goal = read::get_goal(self.conn, &c.goal_id)?.ok_or(Error::Invalid("missing goal"))?;
        // What the person confirmed, the same text the worker got (§8.2).
        let mut brief = super::planning::goal_brief(self.conn, &goal)?;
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
        let summary = format!("{summary}{}", self.proved_line(c, a, t)?);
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
        let review = Review {
            git: self.git,
            card: c,
            goal_prompt: &brief,
            attempt_id: &a.id,
            offering: o,
            from_tree: &t.from,
            tree: &t.tree,
            diff: &t.diff,
            rubric: rubric.as_deref().unwrap_or_default(),
        };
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
        // As in the reference's `_record_judge_run`, every run whose CLI was spawned
        // (`jr.started`) has one ledger row, whatever happens next: the usage it reported, an
        // answer that was then refused included, or 0 tokens when it never answered. A run
        // refused before launch has none (`spend` is `None`). The row names the attempt it
        // judged, which leads to the goal whose verify share it counts in (DESIGN.md §27.3).
        // Its role tells it from the worker's own, so without that column it names none.
        if let Some(usage) = spend.as_ref().and_then(super::cli::Usage::ledger) {
            let tagged = orch_store::user_version(self.conn)? >= 4;
            let row = work::LedgerRow {
                attempt_id: tagged.then_some(a.id.as_str()),
                offering_id: &o.id,
                usage,
                duration_s: Some(took),
            };
            let now = self.now();
            write(self.conn, |tx| {
                let ledger_id = work::ledger_append(tx, &row, now)?;
                if tagged {
                    let _ = orch_store::v4::set_ledger_role_tag(tx, ledger_id, Some("verify"))?;
                }
                Ok(())
            })?;
        }
        if self.local.is_some() {
            self.refresh_routes()?;
            // A pause lets this review finish: its verdict is kept, and the next step waits.
            if self.interrupted()
                || !self.due(&c.id)
                || !self.available(o)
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
                        ("policy_block", "provider refused the content")
                    } else {
                        ("transient", "agy 429 with quota left")
                    };
                    let mut payload = json!({"verdict":null,"outcome":outcome,"reason":reason});
                    if failure == WorkerFailure::AgyQuotaLeft {
                        // Only a merge recheck has a candidate SHA. A worker's
                        // own head is already identified by the attempt.
                        let target = read::kv_get(tx, &key(c, "judge_target"))?;
                        let candidate = target.as_ref().and_then(|v| v["head"].as_str());
                        work::record_judge_agy_429(
                            tx, &c.id, &a.id, candidate, &o.id, outcome, now,
                        )?;
                        payload["problems"] =
                            json!([crate::problem_codes::JUDGE_AGY_429_QUOTA_LEFT]);
                    }
                    // A judge refusal is not a verdict. Exclude only this
                    // verifier for the card, leaving the tested tree intact.
                    retry.judge_excluded.insert(o.id.clone(), now + 900.0);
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
            Err(WorkerFailure::PassWithHigh) => {
                // judge.py DN-08: an uncounted error, judged again. The
                // manager holds the card on the second for one candidate
                // (judging.py JUDGE_RULE_ERRORS_HOLD).
                let now = self.now();
                let seen_key = key(c, "judge_pass_high");
                let seen = read::kv_get(self.conn, &seen_key)?
                    .filter(|v| v["head"].as_str() == Some(t.head.as_str()))
                    .and_then(|v| v["count"].as_u64())
                    .unwrap_or(0)
                    + 1;
                if seen >= JUDGE_RULE_ERRORS_HOLD {
                    write(self.conn, |tx| {
                        kv_set(tx, &key(c, "judge_target"), &Value::Null, now)?;
                        kv_set(tx, &seen_key, &Value::Null, now)
                    })?;
                    self.hold(
                        c,
                        HoldKind::Infra,
                        "the judge passed this change again while listing a high finding",
                    )?;
                    return Ok(true);
                }
                write(self.conn, |tx| {
                    kv_set(tx, &seen_key, &json!({"head": t.head, "count": seen}), now)?;
                    event(
                        tx,
                        "verdict",
                        Level::Warn,
                        &[("card", &c.id), ("attempt", &a.id), ("offering", &o.id)],
                        json!({"verdict":null,"reason":"pass with a high finding"}),
                        now,
                    )
                })?;
                self.retry_at.insert(c.id.clone(), now + 60.0);
                return Ok(false);
            }
            Err(WorkerFailure::Unverified) => {
                // judge.py DN-26 makes this an uncounted ERROR and holds the
                // card on a repeat. Here the change goes to a person at once,
                // stricter than judge.py: a cut file the prompt could not name
                // stays unverified on every run, and Codex reports no reads.
                let now = self.now();
                write(self.conn, |tx| {
                    kv_set(tx, &key(c, "judge_target"), &Value::Null, now)
                })?;
                self.hold(
                    c,
                    HoldKind::Infra,
                    "the judge passed a change cut from its prompt without showing it read the rest",
                )?;
                return Ok(true);
            }
            Err(failure) if self.admission.is_some() => {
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
                            retry.judge_excluded.insert(o.id.clone(), now + 900.0);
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
            verdict: if v.pass { "PASS" } else { "FAIL" },
            findings: &findings,
            repro_tests: &repro_tests,
            cost_usd: None,
            content_id: Some(&t.cid),
        };
        // The next attempt learns why this change failed (§5, §10), as in the reference.
        let feedback = if v.pass {
            None
        } else {
            let mut h = self.handoff(c, a, "verifier_fail")?;
            h.verdict("FAIL", &findings, &repro_tests);
            Some(h)
        };
        let id = write(self.conn, |tx| {
            let id = work::insert_verdict(tx, &verdict, now)?;
            kv_set(
                tx,
                &format!("verdict:{id}:verifier"),
                &json!({"model_vendor":o.model_vendor, "model":o.model}),
                now,
            )?;
            event(
                tx,
                "verdict",
                if v.pass { Level::Info } else { Level::Warn },
                &[("card", &c.id), ("attempt", &a.id), ("verdict", &id)],
                json!({"verdict":verdict.verdict,"diversity":verdict.diversity}),
                now,
            )?;
            if let Some(feedback) = feedback {
                kv_set(tx, &key(c, "judge_target"), &Value::Null, now)?;
                feedback.save(tx, "verifier failed the change", now)?;
                strike(
                    tx,
                    c,
                    cards,
                    "verifier failed the change",
                    Some(&a.id),
                    Some(&id),
                    now,
                )?;
            } else if diversity != Diversity::SameModelFresh && c.spec.kind != CardKind::Test {
                kv_set(tx, &key(c, "judge_target"), &Value::Null, now)?;
                work::enqueue_merge(tx, &c.repo_id, &c.id, Some(&t.patch_id), now)?;
                state(tx, c, "queued", now)?;
            }
            Ok(id)
        })?;
        if v.pass && c.spec.kind == CardKind::Test && diversity != Diversity::SameModelFresh {
            self.pin_pass(c, cards, a, t, &id)?;
        }
        Ok(true)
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
            Ok(pin) => write(self.conn, |tx| {
                work::set_acceptance(tx, &c.id, &pin.git_ref, &pin.hashes_record(), now)?;
                reset_answered(tx, c, cards, now)?;
                state(tx, c, "pinned", now)
            })?,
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
