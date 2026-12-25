//! The guardrails of a goal on one change (DESIGN.md §27.8 rule 8): tools that read its code,
//! before any of it runs. In a project that started clean nothing may be found. In one that did
//! not, no rule may be broken more often in a file than the baseline says (the ratchet). A tool
//! that is not here is told, and never counts as passed.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use orch_contract::{Check as Verification, GuardrailCheck, GuardrailKind, Milestone};
use orch_store::gates::{self, Counts};
use orch_store::{Connection, StoreError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::engine::Result;
use super::gate_weakening::{Broken, listed};
use super::local::{Hit, Local, Problem};
use super::planning::{confirmed, milestone_of};
use super::ports::Check;
use crate::gitops::{Canonical, CanonicalError, glob_text};
use crate::guardrails;
use crate::model::{Card, CardKind};
use crate::protected;
use crate::stacks::Tools;

/// The stage at which the ratchet turns a change down.
pub(super) const RATCHET: &str = "ratchet_regressed";
/// The kinds in the order they run, each the stage of its checks.
const KINDS: [GuardrailKind; 4] = [
    GuardrailKind::Lint,
    GuardrailKind::Unused,
    GuardrailKind::Typecheck,
    GuardrailKind::ImportBoundary,
];

/// Whether `stage` is one of these checks.
pub(super) fn is_stage(stage: &str) -> bool {
    stage == RATCHET || KINDS.iter().any(|k| k.as_str() == stage)
}

/// What a check that let the change pass still has to say.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Noted {
    /// What may weaken a gate, and what a rule only warns of so far.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub facts: Vec<Broken>,
    /// The checks that did not run, each with the tool that was not there.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_run: Vec<(String, String)>,
    /// Where rules are broken less often than the baseline says.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sunk: Vec<(String, String, i64)>,
}

impl Noted {
    /// For the judge, in the lines of the check summary.
    fn lines(&self) -> String {
        let mut out = String::new();
        if !self.facts.is_empty() {
            out.push_str(&format!(
                "\n- Not refused by a check, for you to weigh: {}",
                listed(&self.facts)
            ));
        }
        for (check, tool) in &self.not_run {
            out.push_str(&format!(
                "\n- The {check} check did not run: {tool} is not on this machine"
            ));
        }
        out
    }
}

/// The checks of one goal's design, as they stand for one card.
pub struct Guards {
    checks: Vec<GuardrailCheck>,
    /// The repository did not start clean.
    ratchet: bool,
    baseline: Counts,
    milestone: Milestone,
    /// The programs of this machine that may run them.
    tools: BTreeMap<String, Option<String>>,
}

/// How the checks of the text ended.
pub(super) enum Guarded {
    Passed(Noted),
    /// The stage, what to say of it, how often, and where.
    Broken(&'static str, String, usize, Vec<Broken>),
    /// It could not be found out, through no fault of the change.
    Undecided,
}

impl Guards {
    /// What the confirmed design of the card's goal asks for. A setting or a design that came
    /// later changes nothing about a goal that runs. `None` without any guardrail.
    pub(super) fn of(conn: &Connection, card: &Card, tools: &Tools) -> Result<Option<Self>> {
        if orch_store::user_version(conn)? < 4 {
            return Ok(None);
        }
        let Some(design) = confirmed(conn, &card.goal_id)? else {
            return Ok(None);
        };
        let kinds = |c: &GuardrailCheck| {
            // The types and the imports of a test that comes before its code cannot be right.
            card.spec.kind != CardKind::Test
                || matches!(
                    c.guardrail_kind,
                    GuardrailKind::Lint | GuardrailKind::Unused
                )
        };
        let mut checks: Vec<_> = of_design(&design.contracts.verification.checks)
            .filter(|c| kinds(c))
            .cloned()
            .collect();
        if checks.is_empty() {
            return Ok(None);
        }
        checks.sort_by_key(|c| KINDS.iter().position(|k| *k == c.guardrail_kind));
        let programs = checks.iter().filter_map(|c| c.command.argv.first());
        Ok(Some(Self {
            ratchet: guardrails::ratcheted(&design.guardrails),
            baseline: gates::ratchet(conn, &card.repo_id)?,
            milestone: milestone_of(&card.spec).unwrap_or(Milestone::M1),
            tools: programs.map(|p| (p.clone(), tools.version(p))).collect(),
            checks,
        }))
    }

    /// For the key of a check's result.
    pub(super) fn inputs(&self) -> Value {
        json!([self.checks, self.ratchet, self.milestone, self.tools])
    }

    /// The stages, each once and in order.
    pub(super) fn stages(&self) -> Vec<&'static str> {
        let mut stages: Vec<_> = self
            .checks
            .iter()
            .map(|c| c.guardrail_kind.as_str())
            .collect();
        stages.dedup();
        stages
    }

    /// Run them on the tree of `job`. `passed` is told of each stage that is done.
    pub(super) fn run(
        &self,
        local: &Local,
        job: &Check<'_>,
        passed: &dyn Fn(),
    ) -> std::result::Result<Guarded, CanonicalError> {
        let mut noted = Noted::default();
        let look = Look {
            local,
            git: job.git,
            seen: RefCell::default(),
        };
        // Two checks of one kind are one stage.
        for stage in self.stages() {
            for check in self
                .checks
                .iter()
                .filter(|c| c.guardrail_kind.as_str() == stage)
            {
                let found = match look.at(job.tree, check) {
                    Ok(found) => found,
                    Err(Problem::NoRunner) if self.ratchet => {
                        noted.not_run.push((stage.to_owned(), check.tool.clone()));
                        continue;
                    }
                    // A tool that gives an answer for the tree before the change was ended by
                    // the change.
                    Err(Problem::Failed | Problem::TimedOut | Problem::Killed(_))
                        if look.at(&base_of(job)?, check).is_ok() =>
                    {
                        let why = format!(
                            "{} ended without an answer on this change; run `{}`",
                            check.tool, check.command.display
                        );
                        return Ok(Guarded::Broken(stage, why, 1, Vec::new()));
                    }
                    Err(Problem::Failed) if self.ratchet => {
                        noted.not_run.push((stage.to_owned(), check.tool.clone()));
                        continue;
                    }
                    Err(_) => return Ok(Guarded::Undecided),
                };
                let ended = if self.ratchet {
                    self.ratcheted(&look, job, check, &found, &mut noted)?
                } else {
                    self.clean(check, &found, &mut noted)
                };
                if let Some(ended) = ended {
                    return Ok(ended);
                }
            }
            passed();
        }
        Ok(Guarded::Passed(noted))
    }

    /// A project that started clean stays so. A rule that only warns so far is told.
    fn clean(&self, check: &GuardrailCheck, found: &[Hit], noted: &mut Noted) -> Option<Guarded> {
        let mut broken = broken(check, found);
        if broken.is_empty() {
            return None;
        }
        if check.warn_until.is_some_and(|until| self.milestone < until) {
            noted.facts.append(&mut broken);
            return None;
        }
        let why = format!(
            "{} found {}: {}. Run `{}`",
            check.tool,
            broken.len(),
            listed(&broken),
            check.command.display
        );
        let stage = check.guardrail_kind.as_str();
        Some(Guarded::Broken(stage, why, broken.len(), broken))
    }

    /// No rule may be broken more often in a file than the baseline says. What was on main
    /// before the card, by a person's own commit or an undo, is not its doing.
    fn ratcheted(
        &self,
        look: &Look<'_>,
        job: &Check<'_>,
        check: &GuardrailCheck,
        found: &[Hit],
        noted: &mut Noted,
    ) -> std::result::Result<Option<Guarded>, CanonicalError> {
        let now = counted(&check.tool, found);
        let before = |pair: &(String, String)| self.baseline.get(pair).copied().unwrap_or(0);
        let mut grown: Vec<_> = now.iter().filter(|(pair, n)| **n > before(pair)).collect();
        if !grown.is_empty() {
            let base = base_of(job)?;
            let there = match look.at(&base, check) {
                Ok(there) => counted(&check.tool, &there),
                Err(_) => return Ok(Some(Guarded::Undecided)),
            };
            // A file that moved takes what is wrong in it along.
            let changes = job.git.changes::<&str>(&base, job.tree, &[])?;
            let mut moved: BTreeMap<&str, i64> = BTreeMap::new();
            let mut new = BTreeSet::new();
            for change in &changes {
                let path = glob_text(&change.path).into_owned();
                if change.old_blob.is_none() {
                    new.insert(path);
                } else if change.new_blob.is_none() {
                    for ((rule, _), n) in there.iter().filter(|((_, at), _)| *at == path) {
                        *moved.entry(rule).or_default() += n;
                    }
                }
            }
            grown.retain(|(pair, n)| {
                let over = **n - before(pair).max(there.get(pair).copied().unwrap_or(0));
                if over <= 0 {
                    return false;
                }
                match moved.get_mut(pair.0.as_str()) {
                    Some(left) if new.contains(&pair.1) && *left >= over => {
                        *left -= over;
                        false
                    }
                    _ => true,
                }
            });
            if !grown.is_empty() {
                let count = |n: i64| usize::try_from(n).unwrap_or(0);
                let spot = |pair: &(String, String)| {
                    let mut hits = found.iter().filter(|h| pair_of(&check.tool, h) == *pair);
                    hits.next().map_or(0, |h| h.line)
                };
                let broken: Vec<_> = grown
                    .iter()
                    .map(|(pair, n)| Broken {
                        rule: check.rules.first().cloned().unwrap_or_default(),
                        path: pair.1.clone(),
                        line: spot(pair),
                        what: pair.0.clone(),
                        layers: None,
                        counts: Some((
                            count(before(pair).max(there.get(pair).copied().unwrap_or(0))),
                            count(**n),
                        )),
                    })
                    .collect();
                let why = format!(
                    "more findings than before the change ({RATCHET}): {}. Run `{}`",
                    listed(&broken),
                    check.command.display
                );
                return Ok(Some(Guarded::Broken(RATCHET, why, broken.len(), broken)));
            }
        }
        let mine = format!("{} ", check.tool);
        for ((rule, path), was) in &self.baseline {
            let n = now.get(&(rule.clone(), path.clone())).copied().unwrap_or(0);
            if rule.starts_with(&mine) && n < *was {
                noted.sunk.push((rule.clone(), path.clone(), n));
            }
        }
        Ok(None)
    }
}

/// The tree a card is held against: with the settings of a plan card, which may change them.
fn base_of(job: &Check<'_>) -> std::result::Result<String, CanonicalError> {
    if job.card.spec.kind != CardKind::Plan {
        return Ok(job.from_tree.to_owned());
    }
    let settings = [
        protected::TEST_CONFIG_GLOBS,
        &["pyproject.toml", "package.json", "tsconfig.json"],
    ]
    .concat();
    job.git.overlay(job.from_tree, job.tree, &settings)
}

/// The guardrail checks of a design.
pub(super) fn of_design(checks: &[Verification]) -> impl Iterator<Item = &GuardrailCheck> {
    checks.iter().filter_map(|c| match c {
        Verification::GuardrailCheck(c) => Some(c),
        _ => None,
    })
}

type Found = std::result::Result<Vec<Hit>, Problem>;

/// What each tool says of each tree, asked once: two checks can have one command.
struct Look<'a> {
    local: &'a Local,
    git: &'a Canonical,
    seen: RefCell<HashMap<(String, Vec<String>), Found>>,
}

impl Look<'_> {
    fn at(&self, tree: &str, check: &GuardrailCheck) -> Found {
        let key = (tree.to_owned(), check.command.argv.clone());
        if let Some(seen) = self.seen.borrow().get(&key) {
            return seen.clone();
        }
        let found = self.local.findings(self.git, tree, check);
        self.seen.borrow_mut().insert(key, found.clone());
        found
    }
}

/// The findings of one check, under the ids of its rules. Those of another check with the same
/// tool are left to it.
pub(super) fn broken(check: &GuardrailCheck, found: &[Hit]) -> Vec<Broken> {
    found
        .iter()
        .filter_map(|h| {
            let rule = guardrails::rule_of(&check.rules, &check.tool, &h.code)?;
            Some(Broken {
                rule: rule.clone(),
                path: h.path.clone(),
                line: h.line,
                what: match &h.layers {
                    Some((from, to)) => format!("{from} -> {to}"),
                    None => format!("{} {}", check.tool, h.code),
                },
                layers: h.layers.clone(),
                counts: None,
            })
        })
        .collect()
}

fn pair_of(tool: &str, hit: &Hit) -> (String, String) {
    (format!("{tool} {}", hit.code), hit.path.clone())
}

/// How often the tool finds each thing in each file.
pub(super) fn counted(tool: &str, found: &[Hit]) -> Counts {
    let mut counts = Counts::new();
    for hit in found {
        *counts.entry(pair_of(tool, hit)).or_default() += 1;
    }
    counts
}

/// Lower the baseline of `repo` to what the check of the tree that is on main now counted.
pub(super) fn merged(
    tx: &orch_store::Transaction<'_>,
    repo: &str,
    tree: &str,
    now: f64,
) -> std::result::Result<(), StoreError> {
    let report: Option<String> = {
        let mut stmt = tx.prepare(
            "SELECT report FROM check_results WHERE repo_id = ? AND tree = ? \
             AND purpose IN ('attempt', 'recheck') AND outcome IN ('pass', 'flaky') \
             ORDER BY checked_at DESC, id DESC LIMIT 1",
        )?;
        let mut rows = stmt.query((repo, tree))?;
        rows.next()?.map(|r| r.get(0)).transpose()?
    };
    let report: Value = report.map_or(Value::Null, |r| {
        serde_json::from_str(&r).unwrap_or_default()
    });
    let sunk = noted(&report).sunk.into_iter();
    let sunk = sunk.map(|(rule, path, n)| ((rule, path), n)).collect();
    gates::sink_ratchet(tx, repo, &sunk, now)
}

fn noted(report: &Value) -> Noted {
    serde_json::from_value(report["noted"].clone()).unwrap_or_default()
}

/// What the stored result of a passed check tells the judge of the guardrails.
pub(super) fn told(report: &str) -> String {
    let report: Value = serde_json::from_str(report).unwrap_or_default();
    let ran = report["ran"].as_array().into_iter().flatten();
    let ran = ran
        .filter_map(Value::as_str)
        .filter(|stage| is_stage(stage));
    let ran: Vec<_> = ran.collect();
    let mut out = String::new();
    if !ran.is_empty() {
        out = format!("\n- Guardrail checks passed: {}", ran.join(", "));
    }
    out + &noted(&report).lines()
}
