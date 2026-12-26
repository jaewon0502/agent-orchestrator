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
use super::gate_weakening::{Broken, files_of, listed};
use super::local::{Answer, Hit, Local, Problem};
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

/// How many findings are kept that are only told.
const WARNED: usize = 4;

/// Whether `stage` is one of these checks.
pub(super) fn is_stage(stage: &str) -> bool {
    stage == RATCHET || KINDS.iter().any(|k| k.as_str() == stage)
}

/// What a check that let the change pass still has to say.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Noted {
    /// What may weaken a gate, what is wrong in the tests a card may not change, and what a rule
    /// only warns of so far.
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
    /// Keep a few of what `check` found and does not hold against the change, and how many there
    /// are in all.
    fn tell(&mut self, check: &GuardrailCheck, mut found: Vec<Broken>) {
        let all = found.len();
        found.truncate(WARNED);
        if let Some(first) = found.first().filter(|_| all > WARNED).cloned() {
            found.push(Broken {
                what: format!("and more: {} found {all} in all", check.tool),
                ..first
            });
        }
        self.facts.append(&mut found);
    }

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
                "\n- The {check} check did not run: {tool} is not on this machine, or gave no answer"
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
                    // the change. In a project that brought its own tools a plan card may take
                    // one away.
                    Err(Problem::Failed | Problem::TimedOut | Problem::Killed(_))
                        if self.answered(&look, job, check, "")? =>
                    {
                        return Ok(ended(stage, check, &check.command.display));
                    }
                    Err(Problem::Failed) if self.ratchet => {
                        noted.not_run.push((stage.to_owned(), check.tool.clone()));
                        continue;
                    }
                    Err(_) => return Ok(Guarded::Undecided),
                };
                // The same for one project of several, which says nothing of the others.
                for project in &found.silent {
                    if self.answered(&look, job, check, project)? {
                        let run = format!("{} -p {project}", check.command.argv.join(" "));
                        return Ok(ended(stage, check, &run));
                    }
                    if !self.ratchet {
                        return Ok(Guarded::Undecided);
                    }
                    let tool = named(check, project);
                    noted.not_run.push((stage.to_owned(), tool));
                }
                if let Some(ended) = self.held(&look, job, check, &found, &mut noted)? {
                    return Ok(ended);
                }
            }
            passed();
        }
        Ok(Guarded::Passed(noted))
    }

    /// Whether the tool of `check` gave an answer for `project` before the change.
    fn answered(
        &self,
        look: &Look<'_>,
        job: &Check<'_>,
        check: &GuardrailCheck,
        project: &str,
    ) -> std::result::Result<bool, CanonicalError> {
        Ok(look.project(&base_of(job)?, check, project).is_ok()
            || !self.ratchet && look.project(job.from_tree, check, project).is_ok())
    }

    /// Whether what `check` found ends the change. What a card may not change, its pinned tests,
    /// is told and never held against it, and so is what a rule only warns of so far.
    fn held(
        &self,
        look: &Look<'_>,
        job: &Check<'_>,
        check: &GuardrailCheck,
        found: &Answer,
        noted: &mut Noted,
    ) -> std::result::Result<Option<Guarded>, CanonicalError> {
        let pinned = |hit: &Hit| {
            job.pin
                .is_some_and(|pin| protected::matches_any(&hit.path, &pin.paths, true))
        };
        let hits = found.hits.iter().cloned();
        let (tests, mine): (Vec<Hit>, Vec<Hit>) = hits.partition(pinned);
        let mut of_tests = broken(check, &tests);
        for b in &mut of_tests {
            b.what
                .push_str(" (in an acceptance test this card may not change)");
        }
        noted.tell(check, of_tests);
        if check.warn_until.is_some_and(|until| self.milestone < until) {
            noted.tell(check, broken(check, &mine));
            return Ok(None);
        }
        let mine = Answer {
            hits: mine,
            ..found.clone()
        };
        if let Some(ended) = self.compared(look, job, check, &mine, noted)? {
            return Ok(Some(ended));
        }
        let now = counted(&check.tool, &found.hits);
        let own = format!("{} ", check.tool);
        for (pair, was) in &self.baseline {
            let n = now.get(pair).copied().unwrap_or(0);
            if !pair.0.starts_with(&own) || n >= *was {
                continue;
            }
            // The rest of what the baseline counts may be in a project that gave no answer.
            let seen = || {
                let before = look.at(job.from_tree, check).unwrap_or_default().hits;
                let before = before.iter().filter(|h| !found.silent.contains(&h.project));
                let of_pair = before.filter(|h| pair_of(&check.tool, h) == *pair);
                i64::try_from(of_pair.count()).is_ok_and(|n| n >= *was)
            };
            if found.silent.is_empty() || seen() {
                noted.sunk.push((pair.0.clone(), pair.1.clone(), n));
            }
        }
        Ok(None)
    }

    /// No rule may be broken more often in a file than before the card, or than the baseline says
    /// where the project did not start clean. In one that did, all that the card adds is named.
    fn compared(
        &self,
        look: &Look<'_>,
        job: &Check<'_>,
        check: &GuardrailCheck,
        found: &Answer,
        noted: &mut Noted,
    ) -> std::result::Result<Option<Guarded>, CanonicalError> {
        let grown = match self.grown(look, job, check, found, noted)? {
            Ok(grown) => grown,
            Err(_) => return Ok(Some(Guarded::Undecided)),
        };
        if grown.is_empty() {
            return Ok(None);
        }
        let run = &check.command.display;
        if self.ratchet {
            let why = format!(
                "more findings than before the change ({RATCHET}): {}. Run `{run}`",
                listed(&grown)
            );
            return Ok(Some(Guarded::Broken(RATCHET, why, grown.len(), grown)));
        }
        let more = grown.iter().filter_map(|b| b.counts);
        let more = more.map(|(before, now)| now - before).sum();
        let places = places(check, &found.hits, grown);
        let why = format!(
            "{} found {more} more than before the change: {}. Run `{run}`",
            check.tool,
            listed(&places)
        );
        let stage = check.guardrail_kind.as_str();
        Ok(Some(Guarded::Broken(stage, why, more, places)))
    }

    /// Where the rules of `check` are broken more often than the baseline says. What was on main
    /// before the card, by a person's own commit or an undo, is not its doing. What may come from
    /// its settings alone is told, and so is what a tool names that gave no answer before.
    fn grown(
        &self,
        look: &Look<'_>,
        job: &Check<'_>,
        check: &GuardrailCheck,
        found: &Answer,
        noted: &mut Noted,
    ) -> std::result::Result<std::result::Result<Vec<Broken>, Problem>, CanonicalError> {
        let rule = |h: &Hit| guardrails::rule_of(&check.rules, &check.tool, &h.code);
        let mut hits: Vec<&Hit> = found.hits.iter().filter(|h| rule(h).is_some()).collect();
        // The baseline of the repository may be that of a later goal, which found it as it was. It
        // counts all projects of a tool, so a part of them cannot be held against it.
        let before = |all: bool, pair: &Pair| {
            let counted = self.baseline.get(pair).filter(|_| all && self.ratchet);
            counted.copied().unwrap_or(0)
        };
        let all = found.silent.is_empty();
        let more = |(pair, n): (Pair, i64)| (n > before(all, &pair)).then_some(pair);
        let now = counted(&check.tool, hits.iter().copied());
        let more: BTreeSet<Pair> = now.into_iter().filter_map(more).collect();
        if more.is_empty() {
            return Ok(Ok(Vec::new()));
        }
        let files = Files::of(job)?;
        let start = match start(look, job, check, found)? {
            Ok(start) => start,
            Err(problem) => return Ok(Err(problem)),
        };
        // The change repaired what kept the tool from an answer.
        for project in &start.silent {
            let of: Vec<_> = hits.iter().filter(|h| h.project == *project).collect();
            let what = format!(
                "is one of {} places that {} names. It gave no answer before this change, so \
                 nothing says which of them are new",
                of.len(),
                named(check, project)
            );
            noted.facts.extend(of.first().map(|first| Broken {
                rule: check.rules.first().cloned().unwrap_or_default(),
                path: first.path.clone(),
                line: first.line,
                what,
                ..Broken::default()
            }));
        }
        hits.retain(|h| !start.silent.contains(&h.project));
        let all = all && start.silent.is_empty();
        let was = |pair: &Pair| {
            let there = start.counts.get(pair).copied().unwrap_or(0);
            before(all, pair).max(there)
        };
        // A file that moved takes what is wrong in it along.
        let gone = |path: &str| files.gone.contains(path);
        let mut moved = Moved::of(&start.counts, &gone);
        let count = |n: i64| usize::try_from(n).unwrap_or(0);
        let (mut held, mut unsure) = (Vec::new(), Vec::new());
        for (pair, n) in counted(&check.tool, hits.iter().copied()) {
            let was = was(&pair);
            if n <= was || !more.contains(&pair) {
                continue;
            }
            if files.new.contains(&pair.1) && moved.along(&pair.0, n - was) {
                continue;
            }
            let of = hits.iter().copied();
            let of: Vec<&Hit> = of.filter(|h| pair_of(&check.tool, h) == pair).collect();
            let Some((first, rule)) = of.first().and_then(|h| Some((*h, rule(h)?))) else {
                continue;
            };
            let mut broken = Broken {
                rule: rule.clone(),
                path: pair.1.clone(),
                line: first.line,
                what: pair.0.clone(),
                layers: first.layers.clone(),
                counts: Some((count(was), count(n))),
            };
            if of.iter().all(|h| start.sure(h)) || files.touched.contains(&pair.1) {
                held.push(broken);
            } else {
                broken.what.push_str(
                    " (in a file this change leaves as it is, so its new settings may be all that \
                     finds it)",
                );
                unsure.push(broken);
            }
        }
        noted.tell(check, unsure);
        Ok(Ok(held))
    }
}

/// The change ended the tool of `check`, which `run` shows.
fn ended(stage: &'static str, check: &GuardrailCheck, run: &str) -> Guarded {
    let why = format!(
        "{} ended without an answer on this change; run `{run}`",
        check.tool
    );
    Guarded::Broken(stage, why, 1, Vec::new())
}

/// The tool of `check`, and the project it was asked about where it has several.
fn named(check: &GuardrailCheck, project: &str) -> String {
    if project.is_empty() {
        return check.tool.clone();
    }
    format!("{} -p {project}", check.tool)
}

/// What a tool finds, and the file.
type Pair = (String, String);

/// The findings in files that are gone, which may be in new ones now.
struct Moved(BTreeMap<String, i64>);

impl Moved {
    fn of(before: &Counts, gone: &dyn Fn(&str) -> bool) -> Self {
        let mut left = BTreeMap::new();
        for ((what, path), n) in before {
            if gone(path) {
                *left.entry(what.clone()).or_default() += n;
            }
        }
        Self(left)
    }

    /// Whether `n` more of `what` in a new file came with old ones.
    fn along(&mut self, what: &str, n: i64) -> bool {
        match self.0.get_mut(what) {
            Some(left) if *left >= n => {
                *left -= n;
                true
            }
            _ => false,
        }
    }
}

/// The files a card changes.
struct Files {
    new: BTreeSet<String>,
    gone: BTreeSet<String>,
    touched: BTreeSet<String>,
}

impl Files {
    fn of(job: &Check<'_>) -> std::result::Result<Self, CanonicalError> {
        let mut files = Self {
            new: BTreeSet::new(),
            gone: BTreeSet::new(),
            touched: BTreeSet::new(),
        };
        for change in job.git.changes::<&str>(job.from_tree, job.tree, &[])? {
            let path = glob_text(&change.path).into_owned();
            if change.old_blob.is_none() {
                files.new.insert(path.clone());
            } else if change.new_blob.is_none() {
                files.gone.insert(path.clone());
            }
            files.touched.insert(path);
        }
        Ok(files)
    }
}

/// How often a tool found each thing before the card.
#[derive(Default)]
struct Start {
    counts: Counts,
    /// The projects without an answer then.
    silent: BTreeSet<String>,
    /// The projects that could not be measured with the settings of the card.
    unsure: BTreeSet<String>,
}

impl Start {
    fn sure(&self, hit: &Hit) -> bool {
        !self.unsure.contains(&hit.project)
    }
}

type Outcome<T> = std::result::Result<std::result::Result<T, Problem>, CanonicalError>;

/// What the tool of `check` counted before the card, in the projects that `found` has an answer
/// for.
fn start(
    look: &Look<'_>,
    job: &Check<'_>,
    check: &GuardrailCheck,
    found: &Answer,
) -> Outcome<Start> {
    let base = base_of(job)?;
    let mut projects: BTreeSet<String> = found.projects.iter().cloned().collect();
    projects.extend(look.at(&base, check).unwrap_or_default().projects);
    projects.retain(|p| !found.silent.contains(p));
    let mut start = Start::default();
    for project in projects {
        match measured(look, job, check, &project, &base)? {
            Ok((counts, with_settings)) => {
                for (pair, n) in counts {
                    *start.counts.entry(pair).or_default() += n;
                }
                if !with_settings {
                    start.unsure.insert(project);
                }
            }
            Err(Problem::Failed) => {
                start.silent.insert(project);
            }
            Err(problem) => return Ok(Err(problem)),
        }
    }
    Ok(Ok(start))
}

/// The same for one project, and whether that was with the settings of the card.
fn measured(
    look: &Look<'_>,
    job: &Check<'_>,
    check: &GuardrailCheck,
    project: &str,
    base: &str,
) -> Outcome<(Counts, bool)> {
    let at = |tree: &str| {
        let hits = look.project(tree, check, project);
        hits.map(|hits| counted(&check.tool, &hits))
    };
    let mut there = match at(base) {
        Ok(there) => there,
        // The settings may need what only comes with them, such as a package of a new layer.
        Err(Problem::Failed) => return Ok(at(job.from_tree).map(|there| (there, false))),
        Err(problem) => return Ok(Err(problem)),
    };
    // Settings can be code that is checked itself, such as `eslint.config.js`. What the card wrote
    // there was not there before it.
    let taken = job.git.changes::<&str>(job.from_tree, base, &[])?;
    let taken: BTreeSet<_> = taken.iter().map(|c| glob_text(&c.path)).collect();
    if there.keys().any(|(_, path)| taken.contains(path.as_str())) {
        let before = match at(job.from_tree) {
            Ok(before) => before,
            Err(Problem::Failed) => Counts::new(),
            Err(problem) => return Ok(Err(problem)),
        };
        there.retain(|(_, path), _| !taken.contains(path.as_str()));
        let before = before.into_iter();
        there.extend(before.filter(|((_, path), _)| taken.contains(path.as_str())));
    }
    Ok(Ok((there, true)))
}

/// The tree a card is held against: with the settings of a plan card, which may change them.
fn base_of(job: &Check<'_>) -> std::result::Result<String, CanonicalError> {
    if job.card.spec.kind != CardKind::Plan {
        return Ok(job.from_tree.to_owned());
    }
    let mut settings: Vec<String> = protected::TEST_CONFIG_GLOBS
        .iter()
        // Code that a test run loads, which no guardrail takes its settings from.
        .filter(|glob| !glob.ends_with(".py"))
        .chain(&SETTINGS)
        .map(|glob| (*glob).to_owned())
        .collect();
    let entries = job.git.ls_tree(job.tree)?;
    let named = entries.keys().map(|path| glob_text(path).into_owned());
    let named = named.filter(|path| protected::matches_any(path, &settings, false));
    let read = files_of(job.git, job.tree)?;
    settings.extend(guardrails::taken_in(named.collect(), &read));
    job.git.overlay(job.from_tree, job.tree, &settings)
}

/// The settings that are no test configuration, since any card may change how a project builds.
const SETTINGS: [&str; 4] = [
    "**/pyproject.toml",
    "**/package.json",
    "**/tsconfig*.json",
    "**/jsconfig*.json",
];

/// The guardrail checks of a design.
pub(super) fn of_design(checks: &[Verification]) -> impl Iterator<Item = &GuardrailCheck> {
    checks.iter().filter_map(|c| match c {
        Verification::GuardrailCheck(c) => Some(c),
        _ => None,
    })
}

type Found = std::result::Result<Answer, Problem>;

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

    /// The same for one project. One that the tree does not have breaks nothing.
    fn project(
        &self,
        tree: &str,
        check: &GuardrailCheck,
        project: &str,
    ) -> std::result::Result<Vec<Hit>, Problem> {
        let mut found = self.at(tree, check)?;
        if found.silent.iter().any(|p| p == project) {
            return Err(Problem::Failed);
        }
        found.hits.retain(|h| h.project == project);
        Ok(found.hits)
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

/// The places of what has `grown`, in the order the tool names them: each of them where the file
/// had none before, and otherwise the first, since nothing says which are new.
fn places(check: &GuardrailCheck, found: &[Hit], grown: Vec<Broken>) -> Vec<Broken> {
    let pair = |b: Broken| ((b.what.clone(), b.path.clone()), b);
    let mut grown: BTreeMap<_, _> = grown.into_iter().map(pair).collect();
    let mut all = Vec::new();
    for hit in found {
        let pair = pair_of(&check.tool, hit);
        match grown.get(&pair).map(|b| b.counts) {
            Some(Some((0, _))) => all.extend(broken(check, std::slice::from_ref(hit))),
            Some(_) => all.extend(grown.remove(&pair)),
            None => {}
        }
    }
    all
}

fn pair_of(tool: &str, hit: &Hit) -> (String, String) {
    (format!("{tool} {}", hit.code), hit.path.clone())
}

/// How often the tool finds each thing in each file.
pub(super) fn counted<'a>(tool: &str, found: impl IntoIterator<Item = &'a Hit>) -> Counts {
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

/// The same of a change that was joined with main since: what was only told of it.
pub(super) fn told_before(report: &str) -> String {
    let report: Value = serde_json::from_str(report).unwrap_or_default();
    let lines = noted(&report).lines();
    if lines.is_empty() {
        return lines;
    }
    format!(
        "\n- From the check of this change before it was joined with main. Places may have moved \
         since:{lines}"
    )
}

#[cfg(test)]
mod tests {
    use orch_contract::{BasePolarity, CommandSpec};

    use super::*;
    use crate::gitops::{CollectOpts, Git, GitOptions, Run};
    use crate::manager::local::test_python;
    use crate::model::{CardSpec, CardState};
    use crate::test_program::install;

    /// Finds the codes that a file of settings or `app.py` names, where a line has one in a
    /// comment. It gives no answer where there is a `clash.py`, or where a file is not there that
    /// the settings need.
    const LINTER: &str = "import json, pathlib, re, sys\n\
        if pathlib.Path('clash.py').exists(): sys.exit(2)\n\
        reads = [p for p in pathlib.Path('.').rglob('*') if p.suffix in ('.toml', '.json')]\n\
        reads += pathlib.Path('.').glob('app.py')\n\
        on = ' '.join(p.read_text() for p in reads)\n\
        if any(not pathlib.Path(n).exists() for n in re.findall('needs=([a-z.]+)', on)): sys.exit(2)\n\
        found = [{'code': c, 'filename': str(p.resolve()), 'location': {'row': n}}\n    \
        for p in sorted(pathlib.Path('.').rglob('*.*')) if p.suffix in ('.py', '.js')\n    \
        for n, line in enumerate(p.read_text().splitlines(), 1)\n    \
        for c in re.findall('# ([A-Z]+[0-9]+)', line) if c in on]\n\
        print(json.dumps(found))\nsys.exit(bool(found))\n";

    /// The same for `tsc`, whose projects name their files, what they find in them and what has to
    /// be built before, and for `eslint`, whose settings are code that it reads too.
    const SCRIPTS: &str = "import json, pathlib, re, sys\n\
        tool, args = sys.argv[1], sys.argv[2:]\n\
        text = lambda p: pathlib.Path(p).read_text() if pathlib.Path(p).is_file() else ''\n\
        def look(files, on):\n    \
        return [(p, n, c) for p in files for n, line in enumerate(text(p).splitlines(), 1)\n        \
        for c in re.findall('// ([A-Z]+[0-9]+)', line) if c in on]\n\
        if tool == 'tsc':\n    \
        doc = json.loads(text(args[args.index('-p') + 1] if '-p' in args else 'tsconfig.json'))\n    \
        for n in doc.get('needs', []):\n        \
        if not text(n): sys.exit(print(f\"a.ts(1,1): error TS6305: '{n}' has not been built.\") or 2)\n    \
        found = look(doc['include'], doc['on'])\n    \
        for p, n, c in found: print(f'{p}({n},1): error {c}: no')\n    \
        sys.exit(2 * bool(found))\n\
        settings = [l for p in pathlib.Path('.').glob('eslint.config.*') for l in text(p).splitlines()]\n\
        on = ' '.join(l for l in settings if l.startswith('rules'))\n\
        found = look(sorted(str(p) for p in pathlib.Path('.').rglob('*.*js')), on)\n\
        print(json.dumps([{'filePath': p, 'messages': [{'ruleId': c, 'severity': 2, 'line': n}]}\n    \
        for p, n, c in found]))\nsys.exit(bool(found))\n";

    fn check(kind: GuardrailKind, tool: &str) -> GuardrailCheck {
        GuardrailCheck {
            check_id: kind.as_str().to_owned(),
            guardrail_kind: kind,
            tool: tool.to_owned(),
            command: CommandSpec {
                argv: vec![tool.to_owned()],
                cwd: ".".to_owned(),
                env: vec![],
                timeout_s: 60,
                display: tool.to_owned(),
            },
            rules: vec!["py.ruff.lint".to_owned()],
            warn_until: None,
        }
    }

    /// The files of the tree before a change, and of the one after it.
    type Trees<'a> = [&'a [(&'a str, &'a str)]; 2];

    /// What the ratchet says of a card of `kind` that turns `base` into `after`.
    fn ratchet(
        kind: CardKind,
        baseline: &[(&str, &str, i64)],
        trees: Trees<'_>,
    ) -> Option<std::result::Result<Noted, Vec<Broken>>> {
        judged(kind, baseline, trees, true, None)
    }

    /// The same with the glob of the tests the card has to pass, and without the ratchet for a
    /// project that started clean.
    fn judged(
        kind: CardKind,
        baseline: &[(&str, &str, i64)],
        trees: Trees<'_>,
        ratchet: bool,
        tests: Option<&str>,
    ) -> Option<std::result::Result<Noted, Vec<Broken>>> {
        judged_by("ruff", kind, baseline, trees, ratchet, tests)
    }

    /// The same with another tool.
    fn judged_by(
        tool: &str,
        kind: CardKind,
        baseline: &[(&str, &str, i64)],
        [base, after]: Trees<'_>,
        ratchet: bool,
        tests: Option<&str>,
    ) -> Option<std::result::Result<Noted, Vec<Broken>>> {
        let python = test_python::python()?;
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        std::fs::write(at("linter.py"), LINTER).unwrap();
        let (real, linter) = (python.display(), at("linter.py"));
        install(&at("python"), &format!("#!/bin/sh\nexec '{real}' \"$@\"\n"));
        let ruff = format!("#!/bin/sh\nexec '{real}' -I '{}'\n", linter.display());
        install(&at("ruff"), &ruff);
        std::fs::write(at("scripts.py"), SCRIPTS).unwrap();
        let scripts = at("scripts.py");
        for name in ["tsc", "eslint"] {
            let script = format!("exec '{real}' -I '{}' {name} \"$@\"\n", scripts.display());
            install(&at(name), &script);
        }
        install(&at("node"), "#!/bin/sh\nexec /bin/sh \"$@\"\n");
        let local = Local::new(&at("python")).unwrap();
        let local = local.with_tools(Tools::new(dir.path().into()));

        let git = Git::new(&at("gitconfig"), GitOptions::default()).unwrap();
        let repo = at("repo.git");
        let init = ["init", "--bare", "-q", repo.to_str().unwrap()];
        git.run(&init, &Run::default()).unwrap();
        let git = Canonical::new(git, &repo);
        let tree = |files: &[(&str, &str)]| {
            let dir = tempfile::tempdir().unwrap();
            for (name, text) in files {
                let file = dir.path().join(name);
                std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                std::fs::write(file, text).unwrap();
            }
            git.collect_tree(dir.path(), &CollectOpts::default())
                .unwrap()
        };
        let (base, after) = (tree(base), tree(after));
        let spec = CardSpec::new("card", kind, "Card", "Do it");
        let card = Card::new("C00001", "G1", "R1", "L1", spec, CardState::Checking);
        let baseline = baseline.iter();
        let guards = Guards {
            checks: vec![check(GuardrailKind::Typecheck, tool)],
            ratchet,
            baseline: baseline
                .map(|(rule, path, n)| (((*rule).to_owned(), (*path).to_owned()), *n))
                .collect(),
            milestone: Milestone::M1,
            tools: BTreeMap::new(),
        };
        let pin = tests.map(|glob| crate::acceptance::Pin {
            card_id: "C00002".to_owned(),
            git_ref: String::new(),
            commit: String::new(),
            tree: base.clone(),
            paths: vec![glob.to_owned()],
            file_hashes: BTreeMap::new(),
        });
        let job = Check {
            git: &git,
            card: &card,
            attempt_id: "A00001",
            base_tree: &base,
            red_base_tree: None,
            on_base: BasePolarity::MustFail,
            pin: pin.as_ref(),
            from_tree: &base,
            tree: &after,
            recheck: false,
            acceptance_paths: &[],
            decisions: &[],
            test_ids: &[],
            required_test_ids: &[],
            proofs: None,
            guards: Some(&guards),
        };
        Some(match guards.run(&local, &job, &|| {}).unwrap() {
            Guarded::Passed(noted) => Ok(noted),
            Guarded::Broken(stage, _, _, broken) => {
                let regressed = ratchet && !broken.is_empty();
                assert_eq!(stage, if regressed { RATCHET } else { "typecheck" });
                Err(broken)
            }
            Guarded::Undecided => panic!("the tool gave no answer"),
        })
    }

    #[test]
    fn a_file_that_moves_takes_what_is_wrong_in_it_along_and_no_more() {
        let settings = ("ruff.toml", "F401");
        let one = "import os  # F401\n";
        let two = "import os  # F401\nimport re  # F401\n";
        let known = [("ruff F401", "a.py", 1)];
        let base = [settings, ("a.py", one)];
        let moved = ratchet(CardKind::Chore, &known, [&base, &[settings, ("b.py", one)]]);
        let Some(moved) = moved else { return };
        assert_eq!(
            moved.unwrap().sunk,
            [("ruff F401".to_owned(), "a.py".to_owned(), 0)]
        );
        let after = [settings, ("b.py", two)];
        let grown = ratchet(CardKind::Chore, &known, [&base, &after]).unwrap();
        assert_eq!(grown.unwrap_err()[0].counts, Some((0, 2)));
        // The old file is still there, so nothing moved.
        let after = [settings, ("a.py", one), ("b.py", one)];
        let copied = ratchet(CardKind::Chore, &known, [&base, &after]).unwrap();
        assert_eq!(copied.unwrap_err()[0].path, "b.py");
    }

    #[test]
    fn a_change_that_lets_a_tool_answer_again_goes_on_and_its_judge_is_told() {
        let settings = ("ruff.toml", "F401");
        let old = ("a.py", "import os  # F401\nimport re  # F401\n");
        let trees: [&[(&str, &str)]; 2] = [&[settings, old, ("clash.py", "")], &[settings, old]];
        let Some(repaired) = ratchet(CardKind::Chore, &[], trees) else {
            return;
        };
        let told = repaired.unwrap().lines();
        assert!(
            told.contains("a.py:1 is one of 2 places that ruff"),
            "{told}"
        );
        // Without an answer on both sides the check did not run, and that is told.
        let same: [&[(&str, &str)]; 2] = [trees[0], &[settings, old, ("clash.py", "x = 1\n")]];
        let absent = ratchet(CardKind::Chore, &[], same).unwrap().unwrap();
        assert_eq!(absent.not_run.len(), 1);
    }

    #[test]
    fn a_plan_card_that_adds_a_rule_is_not_blamed_for_the_code_that_breaks_it() {
        let code = ("a.py", "x = 1  # E501\n");
        let trees: [&[(&str, &str)]; 2] = [
            &[("ruff.toml", "F401"), code],
            &[("ruff.toml", "F401 E501"), code],
        ];
        let Some(planned) = ratchet(CardKind::Plan, &[], trees) else {
            return;
        };
        assert!(planned.is_ok());
        assert!(ratchet(CardKind::Chore, &[], trees).unwrap().is_err());
    }

    #[test]
    fn a_plan_card_may_tighten_a_setting_wherever_the_tool_reads_it() {
        let points = r#"{"files": [], "references": [{"path": "./tsconfig.app.json"}]}"#;
        let base = [
            ("tsconfig.json", points),
            (
                "tsconfig.app.json",
                r#"{"extends": ["./conf/base"], "on": "F401"}"#,
            ),
            ("conf/base.json", r#"{"on": "F401"}"#),
            ("ruff.toml", "extend = 'conf/lint.toml'"),
            ("conf/lint.toml", "on = 'F401'"),
            ("web/pyproject.toml", "on = 'F401'"),
            ("a.py", "x = 1  # E501\n"),
        ];
        for path in [
            "tsconfig.app.json",
            "conf/base.json",
            "conf/lint.toml",
            "web/pyproject.toml",
        ] {
            let tighter: Vec<_> = base
                .iter()
                .map(|(name, text)| (*name, text.replace("F401", "E501"), *text))
                .map(|(name, new, old)| (name, if name == path { new } else { old.to_owned() }))
                .collect();
            let after: Vec<_> = tighter.iter().map(|(n, t)| (*n, t.as_str())).collect();
            let Some(planned) = ratchet(CardKind::Plan, &[], [&base, &after]) else {
                return;
            };
            assert!(planned.is_ok(), "{path}");
            // What the card itself adds is its doing all the same.
            let more = [&after[..], &[("b.py", "y = 1  # E501\n")]].concat();
            let added = ratchet(CardKind::Plan, &[], [&base, &more]).unwrap();
            assert_eq!(added.unwrap_err()[0].path, "b.py", "{path}");
        }
    }

    #[test]
    fn a_plan_card_is_held_to_the_code_in_the_files_that_only_it_may_change() {
        let settings = ("ruff.toml", "F401");
        let tighter = ("ruff.toml", "F401 E501");
        let unused = "import os  # F401\n";
        for ratchet in [true, false] {
            let plan =
                |base: &[_], after: &[_]| judged(CardKind::Plan, &[], [base, after], ratchet, None);
            for path in ["tests/conftest.py", "sitecustomize.py", "eslint.config.js"] {
                let Some(added) = plan(&[settings], &[settings, (path, unused)]) else {
                    return;
                };
                let added = added.expect_err(path);
                assert_eq!(added[0].path, path);
                assert_eq!(added[0].counts.unwrap_or((0, 1)), (0, 1));
                // What was in it before is not new.
                let more = "import os  # F401\nx = 1\n";
                let same = plan(&[settings, (path, unused)], &[settings, (path, more)]);
                assert!(same.unwrap().is_ok(), "{path}");
            }
            // Nor is what only a tighter setting finds in a file that is no setting of a tool.
            let old = ("conftest.py", "x = 1  # E501\n");
            let new = ("conftest.py", "x = 1  # E501\ny = 1\n");
            assert!(plan(&[settings, old], &[tighter, new]).unwrap().is_ok());
        }
    }

    /// One project of `tsc` that gives no answer hides nothing of the others.
    #[test]
    fn a_project_that_gives_no_answer_hides_no_finding_of_another() {
        const APP: &str = "./tsconfig.app.json";
        const NODE: &str = "./tsconfig.node.json";
        for order in [[APP, NODE], [NODE, APP]] {
            let points = serde_json::json!({
                "files": [], "references": [{"path": order[0]}, {"path": order[1]}],
            });
            let points = points.to_string();
            let fixed = [
                ("tsconfig.json", points.as_str()),
                (
                    "tsconfig.app.json",
                    r#"{"include": ["a.ts", "both.ts"], "on": "TS2322"}"#,
                ),
                (
                    "tsconfig.node.json",
                    r#"{"include": ["n.ts", "both.ts"], "on": "TS2322", "needs": ["built.ts"]}"#,
                ),
                ("n.ts", "n(); // TS2322\n"),
            ];
            let built = ("built.ts", "b();\n");
            let one = "a(); // TS2322\n";
            let two = "a(); // TS2322\nb(); // TS2322\n";
            let known = [("tsc TS2322", "a.ts", 1), ("tsc TS2322", "n.ts", 1)];
            let says = |base: &[_], after: &[_]| {
                let [base, after] = [base, after].map(|more| [&fixed[..], more].concat());
                judged_by("tsc", CardKind::Chore, &known, [&base, &after], true, None)
            };
            let paths = |broken: &[Broken]| -> Vec<String> {
                broken.iter().map(|b| b.path.clone()).collect()
            };
            let Some(worse) = says(&[("a.ts", one)], &[("a.ts", two)]) else {
                return;
            };
            assert_eq!(paths(&worse.expect_err("a.ts got worse")), ["a.ts"]);
            // The other project is told, and what nobody looked at does not lower the baseline.
            let same = says(&[("a.ts", one)], &[("a.ts", one), ("b.ts", "b();\n")]);
            let same = same.unwrap().unwrap();
            let missing = "tsc -p tsconfig.node.json".to_owned();
            assert_eq!(same.not_run, [("typecheck".to_owned(), missing)]);
            assert_eq!(same.sunk, []);
            let better = says(&[("a.ts", one)], &[("a.ts", "a();\n")])
                .unwrap()
                .unwrap();
            assert_eq!(
                better.sunk,
                [("tsc TS2322".to_owned(), "a.ts".to_owned(), 0)]
            );
            // One that a change ended is its doing, and one that it repaired is told.
            let ended = says(&[("a.ts", one), built], &[("a.ts", one)]).unwrap();
            assert_eq!(ended.unwrap_err(), []);
            let new = ("both.ts", "b(); // TS2322\n");
            let repaired = says(&[("a.ts", one), new], &[("a.ts", one), built, new]);
            let told = repaired.unwrap().unwrap().lines();
            assert!(told.contains("tsconfig.node.json"), "{told}");
            let both = says(&[("a.ts", one)], &[("a.ts", two), built]).unwrap();
            assert_eq!(paths(&both.unwrap_err()), ["a.ts"]);
        }
    }

    #[test]
    fn a_plan_card_whose_settings_need_its_own_code_is_held_to_that_code() {
        let settings = ("ruff.toml", "F401");
        let needs = ("ruff.toml", "F401 E501 needs=svc.py");
        let old = ("ui.py", "x = 1  # E501\n");
        let base = [settings, old];
        for ratchet in [true, false] {
            let plan = |after: &[_]| judged(CardKind::Plan, &[], [&base, after], ratchet, None);
            let Some(crossed) = plan(&[needs, old, ("svc.py", "import ui  # F401\n")]) else {
                return;
            };
            let crossed = crossed.unwrap_err();
            let paths: Vec<_> = crossed.iter().map(|b| b.path.as_str()).collect();
            assert_eq!(paths, ["svc.py"]);
            // Whether the settings or the new code are the reason elsewhere, the judge weighs.
            let clean = plan(&[needs, old, ("svc.py", "y = 1\n")]).unwrap().unwrap();
            let told = clean.lines();
            assert!(told.contains("ui.py:1 ruff E501"), "{told}");
            assert!(
                told.contains("a file this change leaves as it is"),
                "{told}"
            );
        }
        // Settings that end the tool on the card's own tree are its doing in a new project. In
        // another one the judge hears that the check did not run.
        let broken = |ratchet| {
            let trees: Trees<'_> = [&base, &[needs, old]];
            judged(CardKind::Plan, &[], trees, ratchet, None).unwrap()
        };
        assert_eq!(broken(false), Err(Vec::new()));
        assert_eq!(broken(true).unwrap().not_run.len(), 1);
    }

    #[test]
    fn a_build_card_is_not_blamed_for_its_pinned_tests_and_its_judge_hears_of_them() {
        let settings = ("ruff.toml", "F401");
        let test = ("tests/test_app.py", "app.find()  # E501\n");
        // The tool finds it only once the module is there.
        let code = ("app.py", "E501 = 1\n");
        let base = [settings, test];
        let after = [settings, test, code];
        let worse = [settings, test, code, ("b.py", "x = 1  # E501\n")];
        let known = [("ruff E501", "tests/test_app.py", 1)];
        for ratchet in [true, false] {
            let build = |known: &[_], after: &[_]| {
                let tests = Some("tests/**");
                judged(CardKind::Build, known, [&base, after], ratchet, tests)
            };
            let Some(passed) = build(&[], &after) else {
                return;
            };
            let told = passed.unwrap().lines();
            assert!(told.contains("tests/test_app.py:1 ruff E501"), "{told}");
            // Its own code is held as before, and only that is named.
            let broken = build(&[], &worse).unwrap().unwrap_err();
            let paths: Vec<_> = broken.iter().map(|b| b.path.as_str()).collect();
            assert_eq!(paths, ["b.py"]);
            // What is still there does not lower the baseline.
            assert_eq!(build(&known, &after).unwrap().unwrap().sunk, []);
        }
    }

    #[test]
    fn a_new_project_fails_for_what_a_card_adds_and_not_for_what_was_there() {
        let settings = ("ruff.toml", "F401");
        let there = ("tools.py", "import os  # F401\n");
        let base = [settings, there];
        let says = |after: &[_]| judged(CardKind::Chore, &[], [&base, after], false, None);
        let Some(same) = says(&[settings, there, ("a.py", "x = 1\n")]) else {
            return;
        };
        assert!(same.is_ok());
        let two = "import re  # F401\nimport io  # F401\n";
        let broken = says(&[settings, there, ("a.py", two)]);
        let broken = broken.unwrap().unwrap_err();
        let places: Vec<_> = broken.iter().map(|b| (b.path.as_str(), b.line)).collect();
        assert_eq!(places, [("a.py", 1), ("a.py", 2)]);
        let worse = [
            settings,
            ("tools.py", "import os  # F401\nimport re  # F401\n"),
        ];
        let broken = says(&worse).unwrap().unwrap_err();
        assert_eq!(broken.len(), 1);
        assert_eq!(broken[0].counts, Some((1, 2)));
    }

    #[test]
    fn a_rule_that_only_warns_keeps_a_few_places_and_the_whole_number() {
        let hits: Vec<_> = (1..=9)
            .map(|line| Hit {
                code: "arg-type".to_owned(),
                path: "a.py".to_owned(),
                line,
                ..Hit::default()
            })
            .collect();
        let mut warns = check(GuardrailKind::Typecheck, "ruff");
        warns.warn_until = Some(Milestone::M2);
        let mut noted = Noted::default();
        noted.tell(&warns, broken(&warns, &hits));
        assert_eq!(noted.facts.len(), WARNED + 1);
        assert!(noted.lines().contains("found 9 in all"));
    }
}
