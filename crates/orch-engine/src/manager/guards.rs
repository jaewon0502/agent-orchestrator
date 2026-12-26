//! The guardrails of a goal on one change (DESIGN.md §27.8 rule 8): tools that read its code,
//! before any of it runs. In a project that started clean nothing may be found. In one that did
//! not, no rule may be broken more often in a file than the baseline says (the ratchet). A tool
//! that is not here is told, and never counts as passed.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::{fs, io};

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
use crate::gitops::{Canonical, CanonicalError, Run, glob_text};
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
                "\n- The {check} check did not run, or not on all of the code: {tool} is not on this \
                 machine, or gave no whole answer"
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
                let mut found = match look.at(job.tree, check) {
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
                if let Ok(before) = look.at(job.from_tree, check) {
                    found.cut.retain(|p| !went_on(&found.hits, &before, p));
                }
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
                for project in &found.cut {
                    let tool = named(check, project);
                    let first = found.hits.iter().find(|h| h.project == *project);
                    noted.facts.extend(first.map(|h| Broken {
                        rule: check.rules.first().cloned().unwrap_or_default(),
                        path: h.path.clone(),
                        line: h.line,
                        what: format!("{} {} kept {tool} from the rest", check.tool, h.code),
                        ..Broken::default()
                    }));
                    noted.not_run.push((stage.to_owned(), tool));
                }
            }
            passed();
        }
        Ok(Guarded::Passed(noted))
    }

    /// Whether the tool of `check` gave an answer for `project` before the change. For one that the
    /// change adds, or gives its first files, it had none to give.
    fn answered(
        &self,
        look: &Look<'_>,
        job: &Check<'_>,
        check: &GuardrailCheck,
        project: &str,
    ) -> std::result::Result<bool, CanonicalError> {
        let read = |a: Answer| {
            let of = |p: &&str| a.projects.iter().any(|known| known == p);
            let known = [project, ""].into_iter().find(of);
            known.is_some_and(|p| !a.empty.iter().any(|empty| empty == p))
        };
        if !project.is_empty() && !look.at(job.from_tree, check).is_ok_and(read) {
            return Ok(false);
        }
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
            // The rest of what the baseline counts may be where the tool did not look.
            let seen = || {
                let before = look.at(job.from_tree, check).unwrap_or_default().hits;
                let before = before.iter().filter(|h| found.whole(&h.project));
                let of_pair = before.filter(|h| pair_of(&check.tool, h) == *pair);
                i64::try_from(of_pair.count()).is_ok_and(|n| n >= *was)
            };
            if found.silent.is_empty() && found.cut.is_empty() || seen() {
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
        let asked = more.iter().map(|(_, path)| path.as_str()).collect();
        let start = match start(look, job, check, found, &files, &asked)? {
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
            if of.iter().all(|h| start.sure(h)) {
                held.push(broken);
                continue;
            }
            // Nothing says how often its settings find this in the code as it was. What is on a
            // line of the change is new all the same.
            let written = files.written(&pair.1, &of)?;
            if let Some(first) = written.first() {
                broken.line = first.line;
                broken.counts = Some((of.len() - written.len(), of.len()));
                held.push(broken);
            } else {
                broken.what.push_str(
                    " (in code that was there before this change, so its new settings may be all \
                     that finds it)",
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
struct Files<'a> {
    job: &'a Check<'a>,
    new: BTreeSet<String>,
    gone: BTreeSet<String>,
    touched: BTreeSet<String>,
}

impl<'a> Files<'a> {
    fn of(job: &'a Check<'a>) -> std::result::Result<Self, CanonicalError> {
        let mut files = Self {
            job,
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

    /// Those of `hits`, all in the file `path`, on lines that were neither in it before nor in a
    /// file that is gone, from where they could have come.
    fn written<'h>(
        &self,
        path: &str,
        hits: &[&'h Hit],
    ) -> std::result::Result<Vec<&'h Hit>, CanonicalError> {
        let text =
            |tree: &str, path: &str| -> std::result::Result<Option<String>, CanonicalError> {
                let data = files_of(self.job.git, tree)?(path);
                Ok(data.map(|data| String::from_utf8_lossy(&data).into_owned()))
            };
        let mut before = Vec::new();
        if self.new.contains(path) {
            for path in &self.gone {
                before.extend(text(self.job.from_tree, path)?);
            }
        } else {
            before.extend(text(self.job.from_tree, path)?);
        }
        let mut before: Vec<&str> = before
            .iter()
            .flat_map(|t| t.lines())
            .map(str::trim)
            .collect();
        let now = text(self.job.tree, path)?.unwrap_or_default();
        let now: Vec<&str> = now.lines().map(str::trim).collect();
        let mut lines: BTreeSet<usize> = hits.iter().map(|h| h.line).collect();
        lines.retain(|line| {
            let Some(line) = line.checked_sub(1).and_then(|at| now.get(at)) else {
                // It names no place.
                return self.touched.contains(path);
            };
            let old = before.iter().position(|l| l == line);
            old.map(|at| before.swap_remove(at)).is_none()
        });
        Ok(hits
            .iter()
            .copied()
            .filter(|h| lines.contains(&h.line))
            .collect())
    }
}

/// How often a tool found each thing before the card.
#[derive(Default)]
struct Start {
    counts: Counts,
    /// The projects without an answer then.
    silent: BTreeSet<String>,
    /// The files of each project that could not be measured with the settings of the card. `None`
    /// is all of them.
    unsure: BTreeMap<String, Option<BTreeSet<String>>>,
}

impl Start {
    fn sure(&self, hit: &Hit) -> bool {
        match self.unsure.get(&hit.project) {
            None => true,
            Some(None) => false,
            Some(Some(paths)) => !paths.contains(&hit.path),
        }
    }
}

type Outcome<T> = std::result::Result<std::result::Result<T, Problem>, CanonicalError>;

/// What the tool of `check` counted before the card, in the projects that `found` has an answer
/// for. `asked` are the files with more in them now than is known.
fn start(
    look: &Look<'_>,
    job: &Check<'_>,
    check: &GuardrailCheck,
    found: &Answer,
    files: &Files<'_>,
    asked: &BTreeSet<&str>,
) -> Outcome<Start> {
    let base = base_of(job)?;
    let mut projects: BTreeSet<String> = found.projects.iter().cloned().collect();
    projects.extend(look.at(&base, check).unwrap_or_default().projects);
    projects.retain(|p| !found.silent.contains(p));
    let mut start = Start::default();
    for project in projects {
        if found.cut.contains(&project) {
            // Whatever keeps the tool from the rest of the code, the settings of the card included,
            // is new where it did not before.
            match look.at(job.from_tree, check) {
                Ok(there) if !there.silent.contains(&project) => {
                    for (pair, n) in counted(&check.tool, &there.of(&project)) {
                        *start.counts.entry(pair).or_default() += n;
                    }
                }
                Ok(_) | Err(Problem::Failed) => {
                    start.silent.insert(project);
                }
                Err(problem) => return Ok(Err(problem)),
            }
            continue;
        }
        match measured(look, job, check, (found, &project), &base, files, asked)? {
            Ok((counts, unsure)) => {
                for (pair, n) in counts {
                    *start.counts.entry(pair).or_default() += n;
                }
                if unsure.as_ref().is_none_or(|paths| !paths.is_empty()) {
                    start.unsure.insert(project, unsure);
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

/// The same for one project, and [`Start::unsure`] of it.
///
/// A plan card may change the settings, so the code as it was is measured with those of the card.
/// They may need files that only come with them, such as a package of a new layer, and they may
/// be code themselves. So there are several trees to measure, each with less of the card in it.
fn measured(
    look: &Look<'_>,
    job: &Check<'_>,
    check: &GuardrailCheck,
    (found, project): (&Answer, &str),
    base: &str,
    files: &Files<'_>,
    asked: &BTreeSet<&str>,
) -> Outcome<(Counts, Option<BTreeSet<String>>)> {
    let at = |tree: &str| {
        let hits = look.beside(tree, check, project, found);
        hits.map(|hits| counted(&check.tool, &hits))
    };
    let plan = job.card.spec.kind == CardKind::Plan;
    let mut tree = base.to_owned();
    let mut there = at(&tree);
    // The same tree with nothing in the files that came with the card.
    let mut hollow = None;
    if plan && there == Err(Problem::Failed) && !files.new.is_empty() {
        let new: Vec<_> = files.new.iter().collect();
        tree = job.git.overlay(&tree, job.tree, &new)?;
        there = at(&tree);
        hollow = Some(emptied(job.git, base, &tree)?);
    }
    let mut there = match there {
        Ok(there) => there,
        Err(Problem::Failed) if plan => {
            return Ok(at(job.from_tree).map(|there| (there, None)));
        }
        Err(problem) => return Ok(Err(problem)),
    };
    // What the card wrote in the files that came with it was not there before.
    let laid = job.git.changes::<&str>(job.from_tree, &tree, &[])?;
    let laid: BTreeSet<String> = laid
        .iter()
        .map(|c| glob_text(&c.path).into_owned())
        .collect();
    there.retain(|(_, path), _| !laid.contains(path));
    let steers = |path: &String| guardrails::steers(&check.tool, path);
    let mut unsure: BTreeSet<String> = laid.iter().filter(|p| steers(p)).cloned().collect();
    // Nor what those files bring about in others, which is not there while they are empty.
    let mut without_new = |mut there: Counts, hollow: Option<String>| {
        let Some(hollow) = hollow else {
            return Ok(there);
        };
        let (alone, known) = match at(&hollow) {
            Ok(alone) => (alone, true),
            // The settings need what is in them, so nothing says which of the two it comes from.
            Err(Problem::Failed) => match at(job.from_tree) {
                Ok(before) => (before, false),
                Err(Problem::Failed) => (Counts::new(), false),
                Err(problem) => return Err(problem),
            },
            Err(problem) => return Err(problem),
        };
        for (pair, n) in &mut there {
            let left = alone.get(pair).copied().unwrap_or(0);
            if left < *n {
                *n = left;
                if !known {
                    unsure.insert(pair.1.clone());
                }
            }
        }
        Ok(there)
    };
    let mut there = match without_new(there, hollow.clone()) {
        Ok(there) => there,
        Err(problem) => return Ok(Err(problem)),
    };
    // Their code as it was, where that matters: something new is in it, or may have come from it.
    let moves = asked.iter().any(|path| files.new.contains(*path));
    let wanted = laid.into_iter().filter(|path| {
        let old = !files.new.contains(path);
        old && (asked.contains(path.as_str()) || moves && files.gone.contains(path))
    });
    let (mut alone, code): (Vec<String>, Vec<String>) = wanted.partition(steers);
    let mut take = |from: Counts, paths: &[String]| {
        there.extend(from.into_iter().filter(|((_, p), _)| paths.contains(p)));
    };
    if !code.is_empty() {
        let as_it_was = |tree: &str| job.git.overlay(tree, job.from_tree, &code);
        let hollow = hollow.as_deref().map(as_it_was).transpose()?;
        let before = at(&as_it_was(&tree)?);
        match before.and_then(|before| without_new(before, hollow)) {
            Ok(before) => take(before, &code),
            Err(Problem::Failed) => {
                unsure.extend(code.iter().cloned());
                unsure.extend(files.new.iter().cloned());
                alone.extend(code);
            }
            Err(problem) => return Ok(Err(problem)),
        }
    }
    if !alone.is_empty() {
        match at(job.from_tree) {
            Ok(before) => take(before, &alone),
            Err(Problem::Failed) => {}
            Err(problem) => return Ok(Err(problem)),
        }
    }
    Ok(Ok((there, Some(unsure))))
}

/// `tree` with nothing in the files that `base` does not have.
fn emptied(git: &Canonical, base: &str, tree: &str) -> std::result::Result<String, CanonicalError> {
    let input = Run {
        input: Some(b""),
        ..Run::default()
    };
    let blob = git.run(&["hash-object", "-w", "--stdin"], input)?;
    let blob = String::from_utf8_lossy(&blob.stdout).trim().to_owned();
    let known = git.ls_tree(base)?;
    let mut entries = git.ls_tree(tree)?;
    for (path, entry) in &mut entries {
        if entry.mode.starts_with("100") && !known.contains_key(path) {
            entry.oid.clone_from(&blob);
        }
    }
    git.write_tree(&entries)
}

/// The tree a card is held against: with the settings of a plan card, which may change them.
fn base_of(job: &Check<'_>) -> std::result::Result<String, CanonicalError> {
    if job.card.spec.kind != CardKind::Plan {
        return Ok(job.from_tree.to_owned());
    }
    let entries = job.git.ls_tree(job.tree)?;
    let files = entries.keys().map(|path| glob_text(path).into_owned());
    let settings = settings_among(files, &files_of(job.git, job.tree)?);
    job.git.overlay(job.from_tree, job.tree, &settings)
}

/// The patterns of the settings that a guardrail may take, with what those among `files` take in.
fn settings_among(files: impl Iterator<Item = String>, read: guardrails::Read<'_>) -> Vec<String> {
    let mut settings: Vec<String> = protected::TEST_CONFIG_GLOBS
        .iter()
        // Code that a test run loads, which no guardrail takes its settings from.
        .filter(|glob| !glob.ends_with(".py"))
        .chain(&SETTINGS)
        .map(|glob| (*glob).to_owned())
        .collect();
    let named = files.filter(|path| protected::matches_any(path, &settings, false));
    settings.extend(guardrails::taken_in(named.collect(), read));
    settings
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

    /// The same for one project. One that the tree does not have breaks nothing, and one that was
    /// only read in part gave no answer.
    fn project(
        &self,
        tree: &str,
        check: &GuardrailCheck,
        project: &str,
    ) -> std::result::Result<Vec<Hit>, Problem> {
        let found = self.at(tree, check)?;
        let whole = found.whole(project);
        whole.then(|| found.of(project)).ok_or(Problem::Failed)
    }

    /// [`Self::project`] to hold `found` against, which can show that it was read in whole.
    fn beside(
        &self,
        tree: &str,
        check: &GuardrailCheck,
        project: &str,
        found: &Answer,
    ) -> std::result::Result<Vec<Hit>, Problem> {
        let there = self.at(tree, check)?;
        let silent = there.silent.iter().any(|p| p == project);
        if !silent && went_on(&there.hits, found, project) {
            return Ok(there.of(project));
        }
        self.project(tree, check, project)
    }
}

/// Whether what a run `found` in `project` cannot have kept the tool from the rest of the code, since
/// `other` has all of it and more, and was read in whole. Some codes of `tsc` come both ways.
fn went_on(found: &[Hit], other: &Answer, project: &str) -> bool {
    let of = found.iter().filter(|h| h.project == project);
    let there = counted("", &other.of(project));
    other.whole(project)
        && counted("", of)
            .iter()
            .all(|(pair, n)| there.get(pair).is_some_and(|there| there >= n))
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

/// Whether an undo that leaves the checkout `after` breaks no rule of `check` more often than main
/// did before it. `find` runs the tool in a checkout, and `before` writes main into an empty folder.
/// A tool without an answer passes nothing.
pub(super) fn undone(
    check: &GuardrailCheck,
    after: &Path,
    find: &dyn Fn(&Path) -> std::result::Result<Vec<Hit>, Problem>,
    before: &dyn Fn(&Path) -> bool,
) -> bool {
    let count = |mut hits: Vec<Hit>| {
        hits.retain(|h| guardrails::rule_of(&check.rules, &check.tool, &h.code).is_some());
        counted(&check.tool, &hits)
    };
    let Ok(now) = find(after).map(count) else {
        return false;
    };
    if now.is_empty() {
        return true;
    }
    let main = || {
        let dir = tempfile::tempdir().ok()?;
        before(dir.path()).then_some(dir)
    };
    let Some(mut dir) = main() else {
        return false;
    };
    // An undo that brings settings back is no more to blame for old code than a plan card.
    let laid = lay_settings(after, dir.path());
    let there = match (find(dir.path()), laid) {
        (Ok(hits), Ok(_)) => hits,
        (Err(Problem::Failed), Ok(true)) => {
            let Some(plain) = main() else {
                return false;
            };
            dir = plain;
            let Ok(hits) = find(dir.path()) else {
                return false;
            };
            hits
        }
        _ => return false,
    };
    let there = count(there);
    let mut moved = Moved::of(&there, &|path| !after.join(path).exists());
    now.iter().all(|(pair, n)| {
        let over = n - there.get(pair).copied().unwrap_or(0);
        over <= 0 || !dir.path().join(&pair.1).exists() && moved.along(&pair.0, over)
    })
}

/// Give the checkout `to` the settings of the one in `from`. Whether that changed any.
fn lay_settings(from: &Path, to: &Path) -> io::Result<bool> {
    let (new, old) = (files_below(from)?, files_below(to)?);
    let read = |path: &str| fs::read(from.join(path)).ok();
    let settings = settings_among(new.iter().cloned(), &read);
    let mut changed = false;
    for path in new.union(&old) {
        if !protected::matches_any(path, &settings, false) {
            continue;
        }
        let at = to.join(path);
        match read(path) {
            Some(data) if fs::read(&at).is_ok_and(|old| old == data) => continue,
            Some(data) => {
                fs::create_dir_all(at.parent().unwrap_or(to))?;
                fs::write(&at, data)?;
            }
            None => fs::remove_file(&at)?,
        }
        changed = true;
    }
    Ok(changed)
}

/// The plain files of the checkout `top` by their paths, without those of git and of packages.
fn files_below(top: &Path) -> io::Result<BTreeSet<String>> {
    let mut found = BTreeSet::new();
    let mut left = vec![String::new()];
    while let Some(dir) = left.pop() {
        for entry in fs::read_dir(top.join(&dir))? {
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let path = match dir.as_str() {
                "" => name.clone(),
                dir => format!("{dir}/{name}"),
            };
            let kind = entry.file_type()?;
            if kind.is_file() {
                found.insert(path);
            } else if kind.is_dir() && !matches!(name.as_str(), ".git" | "node_modules") {
                left.push(path);
            }
        }
    }
    Ok(found)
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
    use crate::gitops::{CollectOpts, Git, GitOptions};
    use crate::manager::local::test_python;
    use crate::model::{CardSpec, CardState};
    use crate::test_program::install;

    /// Finds the codes that a file of settings or `app.py` names, where a line has one in a
    /// comment. It gives no answer where there is a `clash.py`, or where a file is not there that
    /// the settings need, or has not the word they want in it.
    const LINTER: &str = "import json, pathlib, re, sys\n\
        if pathlib.Path('clash.py').exists(): sys.exit(2)\n\
        reads = [p for p in pathlib.Path('.').rglob('*') if p.suffix in ('.toml', '.json')]\n\
        reads += pathlib.Path('.').glob('app.py')\n\
        on = ' '.join(p.read_text() for p in reads)\n\
        if any(not pathlib.Path(n).exists() for n in re.findall('needs=([a-z.]+)', on)): sys.exit(2)\n\
        for n, word in re.findall('has=([a-z.]+):([A-Z]+)', on):\n    \
        if word not in pathlib.Path(n).read_text(): sys.exit(2)\n\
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
        name = args[args.index('-p') + 1] if '-p' in args else 'tsconfig.json'\n    \
        doc = json.loads(text(name))\n    \
        doc = {**json.loads(text(doc.get('extends', '')) or '{}'), **doc}\n    \
        if (doc.get('module'), doc.get('resolution')) == ('node16', 'bundler'):\n        \
        at = [n for n, l in enumerate(text(name).splitlines(), 1) if 'resolution' in l][0]\n        \
        sys.exit(print(f'{name}({at},1): error TS5095: no') or 2)\n    \
        if not any(map(text, doc['include'])): sys.exit(print('error TS18003: No inputs') or 2)\n    \
        for n in doc.get('needs', []):\n        \
        if not text(n): sys.exit(print(f\"a.ts(1,1): error TS6305: '{n}' has not been built.\") or 2)\n    \
        found = look(doc['include'], doc['on'])\n    \
        found = [f for f in found if f[2] == 'TS1134'] or found\n    \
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

    /// A project that a change adds, or that has its first file by it, had no answer to lose.
    #[test]
    fn a_project_that_gives_no_answer_at_its_start_is_told() {
        let references = |all: &[&str]| {
            let all: Vec<_> = all.iter().map(|p| json!({"path": p})).collect();
            json!({"files": [], "references": all}).to_string()
        };
        let two = references(&["./a.json", "./b.json"]);
        let three = references(&["./a.json", "./b.json", "./c.json"]);
        let project = |file: &str, needs: &str| {
            json!({"include": [file], "on": "TS2322", "needs": [needs]}).to_string()
        };
        let (a, b, c) = (
            project("a.ts", "a.ts"),
            project("b.ts", "out"),
            project("c.ts", "out"),
        );
        let files = [
            ("a.json", &*a),
            ("a.ts", "a();\n"),
            ("b.json", &b),
            ("b.ts", "b();\n"),
        ];
        let with = |more: &[(&'static str, &str)]| -> Vec<(&'static str, String)> {
            let all = files.iter().chain(more);
            all.map(|(name, text)| (*name, (*text).to_owned()))
                .collect()
        };
        let source = ("c.ts", "c();\n");
        let (old, new) = (("tsconfig.json", &*two), ("tsconfig.json", &*three));
        for kind in [CardKind::Chore, CardKind::Plan] {
            for (what, base, after, passes) in [
                (
                    "added",
                    with(&[old]),
                    with(&[new, ("c.json", &c), source]),
                    true,
                ),
                (
                    "its first file",
                    with(&[new, ("c.json", &c)]),
                    with(&[new, ("c.json", &c), source]),
                    true,
                ),
                (
                    "ended",
                    with(&[new, ("c.json", &project("c.ts", "a.ts")), source]),
                    with(&[new, ("c.json", &c), source]),
                    // A plan card may take a tool away where the project brought its own.
                    kind == CardKind::Plan,
                ),
            ] {
                let [base, after] = [&base, &after].map(|files| -> Vec<(&str, &str)> {
                    files.iter().map(|(name, text)| (*name, &**text)).collect()
                });
                let Some(end) = judged_by("tsc", kind, &[], [&base, &after], true, None) else {
                    return;
                };
                let told = |end: std::result::Result<Noted, _>| end.map(|n| n.not_run.len());
                assert_eq!(
                    told(end),
                    if passes { Ok(2) } else { Err(vec![]) },
                    "{what} {kind:?}"
                );
            }
        }
    }

    /// An error in the syntax of a file or in the options keeps `tsc` from all types.
    #[test]
    fn what_a_check_did_not_reach_is_no_pass() {
        let settings = r#"{"include": ["a.ts", "b.ts"], "on": "TS1134 TS2322"}"#;
        let settings = ("tsconfig.json", settings);
        let cut = ("b.ts", "const = 1; // TS1134\n");
        let good = ("b.ts", "b();\n");
        let one = ("a.ts", "a(); // TS2322\n");
        let clean = ("a.ts", "a();\n");
        let known = [("tsc TS2322", "a.ts", 1)];
        for ratchet in [true, false] {
            let says = |base: &[(&str, &str)], after: &[(&str, &str)]| {
                let [base, after] = [base, after].map(|more| [&[settings], more].concat());
                judged_by(
                    "tsc",
                    CardKind::Build,
                    &known,
                    [&base, &after],
                    ratchet,
                    None,
                )
            };
            let Some(same) = says(&[clean, cut], &[one, cut]) else {
                return;
            };
            let same = same.unwrap();
            assert_eq!(same.not_run, [("typecheck".to_owned(), "tsc".to_owned())]);
            let told = same.lines();
            assert!(
                told.contains("b.ts:1 tsc TS1134 kept tsc from the rest"),
                "{told}"
            );
            // Nobody saw that it is better.
            assert_eq!(same.sunk, []);
            // The change that does it answers for that, and one that repairs it for nothing old.
            let broken = says(&[one, good], &[one, cut]).unwrap().unwrap_err();
            assert_eq!(broken[0].path, "b.ts");
            let two = ("a.ts", "a(); // TS2322\nb(); // TS2322\n");
            let repaired = says(&[two, cut], &[two, good]).unwrap().unwrap().lines();
            assert!(
                repaired.contains("gave no answer before this change"),
                "{repaired}"
            );
        }
    }

    #[derive(Debug, PartialEq)]
    enum End {
        Passes,
        /// It passes, and the judge is told of these files.
        Tells(Vec<String>),
        Fails(Vec<String>),
    }

    /// What a plan card brings and what is said of it, for every kind of setting and file.
    #[test]
    fn a_plan_card_answers_for_what_it_adds_and_for_nothing_that_was_there() {
        let old = "a(); // E501\n";
        let noted = "a(); // E501\nb();\n";
        let worse = "a(); // E501\nb(); // E501\n";
        let unused = "a(); // E501\nb(); // F401\n";
        let py = |text: &str| text.replace("//", "#");
        let (p_old, p_noted, p_worse) = (py(old), py(noted), py(worse));
        let (p_old, p_noted, p_worse) = (&*p_old, &*p_noted, &*p_worse);
        let p_unused = &*py(unused);
        let loose = ("ruff.toml", "F401");
        let tight = ("ruff.toml", "F401 E501");
        let needs = ("ruff.toml", "F401 E501 needs=svc.py");
        let has = ("ruff.toml", "F401 E501 has=svc.py:READY");
        let has_js = ("ruff.toml", "F401 E501 has=vite.config.js:READY");
        let svc = ("svc.py", "x = 1\n");
        let ready = ("svc.py", "READY = 1\n");
        let clash = ("clash.py", "");
        let rules = |on: &str, rest: &str| format!("rules = '{on}'\n{rest}");
        let (r_old, r_tight) = (rules("F401", old), rules("F401 E501", old));
        let r_worse = rules("F401 E501", worse);
        let r_unused = rules("F401 E501", unused);
        let r_loose_unused = rules("F401", unused);
        let r_both = rules("F401 E501", "b();\n");
        let r_one = rules("F401", "b();\n");
        let ts = |on: &str| format!(r#"{{"include": ["a.ts", "vite.config.ts"], "on": "{on}"}}"#);
        let (ts_loose, ts_tight) = (ts("TS2322"), ts("TS2322 TS6133"));
        let ts_old = "a(); // TS6133\n";
        let ts_noted = "// why\na(); // TS6133\n";
        let ts_worse = "a(); // TS6133\nb(); // TS6133\n";
        let (ready_old, ready_worse) = (format!("READY\n{p_old}"), format!("READY\n{p_worse}"));
        let opt = |module: &str| {
            format!(
                "{{\"include\": [\"a.ts\"], \"on\": \"TS2322\",\n\"module\": \"{module}\",\n\
                 \"resolution\": \"bundler\"}}"
            )
        };
        let (fits, clashes) = (opt("esnext"), opt("node16"));
        let taken = "{\"extends\": \"conf/base.json\", \"include\": [\"a.ts\"],\n\
                     \"on\": \"TS2322\", \"resolution\": \"bundler\"}";
        let ts_new = "a(); // TS2322\n";
        let more = ("ruff.toml", "F401 needs=app.py");
        let reads = ("ruff.toml", "F401 has=app.py:READY");
        let brings = ("app.py", "E501 = 1\n");
        let brings_ready = ("app.py", "READY = E501 = 1\n");
        let vite = "vite.config.js";
        let eslint = "eslint.config.js";

        type Files<'a> = Vec<(&'a str, &'a str)>;
        let fails = |path: &str| End::Fails(vec![path.to_owned()]);
        let tells = |path: &str| End::Tells(vec![path.to_owned()]);
        let cases: Vec<(&str, &str, Files<'_>, Files<'_>, End)> = vec![
            // Settings that are no code, and a file that is code only.
            (
                "tighter, plain, old",
                "ruff",
                vec![loose, ("a.py", p_old)],
                vec![tight, ("a.py", p_noted)],
                End::Passes,
            ),
            (
                "tighter, plain, new",
                "ruff",
                vec![loose, ("a.py", p_old)],
                vec![tight, ("a.py", p_worse)],
                fails("a.py"),
            ),
            (
                "tighter, plain, moved",
                "ruff",
                vec![loose, ("a.py", p_old)],
                vec![tight, ("b.py", p_old)],
                End::Passes,
            ),
            (
                "tighter, plain, moved and new",
                "ruff",
                vec![loose, ("a.py", p_old)],
                vec![tight, ("b.py", p_worse)],
                fails("b.py"),
            ),
            (
                "looser, plain, old",
                "ruff",
                vec![tight, ("a.py", p_old)],
                vec![loose, ("a.py", p_noted)],
                End::Passes,
            ),
            (
                "looser, plain, new",
                "ruff",
                vec![tight, ("a.py", p_old)],
                vec![loose, ("a.py", p_unused)],
                fails("a.py"),
            ),
            // The same, and a file that is a setting of some program and code of this one.
            (
                "tighter, both, old",
                "ruff",
                vec![loose, (vite, p_old)],
                vec![tight, (vite, p_noted)],
                End::Passes,
            ),
            (
                "tighter, both, new",
                "ruff",
                vec![loose, (vite, p_old)],
                vec![tight, (vite, p_worse)],
                fails(vite),
            ),
            (
                "tighter, both, new of an old rule",
                "ruff",
                vec![loose, (vite, p_old)],
                vec![tight, (vite, p_unused)],
                fails(vite),
            ),
            (
                "tighter, both, untouched",
                "ruff",
                vec![loose, (vite, p_old)],
                vec![tight, (vite, p_old)],
                End::Passes,
            ),
            (
                "tighter, both, moved",
                "ruff",
                vec![loose, (vite, p_old)],
                vec![tight, ("vitest.config.js", p_old)],
                End::Passes,
            ),
            (
                "tighter, both, moved and new",
                "ruff",
                vec![loose, (vite, p_old)],
                vec![tight, ("vitest.config.js", p_worse)],
                fails("vitest.config.js"),
            ),
            (
                "tighter, both, added",
                "ruff",
                vec![loose],
                vec![tight, (vite, p_old)],
                fails(vite),
            ),
            (
                "looser, both, old",
                "ruff",
                vec![tight, (vite, p_old)],
                vec![loose, (vite, p_noted)],
                End::Passes,
            ),
            (
                "looser, both, new",
                "ruff",
                vec![tight, (vite, p_old)],
                vec![loose, (vite, p_unused)],
                fails(vite),
            ),
            (
                "tighter, eslint.config.js of another tool",
                "ruff",
                vec![loose, (eslint, p_old)],
                vec![tight, (eslint, p_noted)],
                End::Passes,
            ),
            (
                "tighter tsconfig, old",
                "tsc",
                vec![("tsconfig.json", &ts_loose), ("vite.config.ts", ts_old)],
                vec![("tsconfig.json", &ts_tight), ("vite.config.ts", ts_noted)],
                End::Passes,
            ),
            (
                "tighter tsconfig, new",
                "tsc",
                vec![("tsconfig.json", &ts_loose), ("vite.config.ts", ts_old)],
                vec![("tsconfig.json", &ts_tight), ("vite.config.ts", ts_worse)],
                fails("vite.config.ts"),
            ),
            // The settings of the tool are code that it reads itself.
            (
                "own, tighter, old",
                "eslint",
                vec![(eslint, &r_old)],
                vec![(eslint, &r_tight)],
                tells(eslint),
            ),
            (
                "own, tighter, new",
                "eslint",
                vec![(eslint, &r_old)],
                vec![(eslint, &r_worse)],
                fails(eslint),
            ),
            (
                "own, tighter, new of an old rule",
                "eslint",
                vec![(eslint, &r_old)],
                vec![(eslint, &r_unused)],
                fails(eslint),
            ),
            (
                "own, looser, old",
                "eslint",
                vec![(eslint, &r_tight)],
                vec![(eslint, &r_old)],
                End::Passes,
            ),
            (
                "own, looser, new",
                "eslint",
                vec![(eslint, &r_tight)],
                vec![(eslint, &r_loose_unused)],
                fails(eslint),
            ),
            (
                "own, moved",
                "eslint",
                vec![(eslint, &r_tight)],
                vec![("eslint.config.mjs", &r_tight)],
                End::Passes,
            ),
            (
                "own, moved and tighter",
                "eslint",
                vec![(eslint, &r_old)],
                vec![("eslint.config.mjs", &r_tight)],
                tells("eslint.config.mjs"),
            ),
            (
                "own, tighter, old in another setting",
                "eslint",
                vec![(eslint, &r_one), (vite, old)],
                vec![(eslint, &r_both), (vite, noted)],
                End::Passes,
            ),
            (
                "own, tighter, new in another setting",
                "eslint",
                vec![(eslint, &r_one), (vite, old)],
                vec![(eslint, &r_both), (vite, worse)],
                fails(vite),
            ),
            // The new settings need a file that comes with them.
            (
                "needs a new file, untouched",
                "ruff",
                vec![loose, ("a.py", p_old)],
                vec![needs, svc, ("a.py", p_old)],
                End::Passes,
            ),
            (
                "needs a new file, old",
                "ruff",
                vec![loose, ("a.py", p_old)],
                vec![needs, svc, ("a.py", p_noted)],
                End::Passes,
            ),
            (
                "needs a new file, new",
                "ruff",
                vec![loose, ("a.py", p_old)],
                vec![needs, svc, ("a.py", p_worse)],
                fails("a.py"),
            ),
            (
                "needs a new file, new in it",
                "ruff",
                vec![loose],
                vec![needs, ("svc.py", p_old)],
                fails("svc.py"),
            ),
            (
                "needs a new file, old in a setting",
                "ruff",
                vec![loose, (vite, p_old)],
                vec![needs, svc, (vite, p_noted)],
                End::Passes,
            ),
            // What such a file brings about in an old one is of the card.
            (
                "a new file finds more, untouched",
                "ruff",
                vec![loose, ("a.py", p_old)],
                vec![more, brings, ("a.py", p_old)],
                fails("a.py"),
            ),
            (
                "a new file finds more, old in a setting",
                "ruff",
                vec![loose, (vite, p_old)],
                vec![more, brings, (vite, p_noted)],
                fails(vite),
            ),
            (
                "a new file finds nothing more",
                "ruff",
                vec![loose, ("a.py", p_unused)],
                vec![more, ("app.py", "x = 1\n"), ("a.py", p_unused)],
                End::Passes,
            ),
            // The settings need what is in the new file, so it is one or the other.
            (
                "needs what is in a new file, untouched",
                "ruff",
                vec![loose, ("a.py", p_old)],
                vec![reads, brings_ready, ("a.py", p_old)],
                tells("a.py"),
            ),
            (
                "needs what is in a new file, new",
                "ruff",
                vec![loose, ("a.py", p_old)],
                vec![reads, brings_ready, ("a.py", p_worse)],
                fails("a.py"),
            ),
            // Options that do not fit each other keep the tool from everything.
            (
                "options that clash",
                "tsc",
                vec![("tsconfig.json", &fits), ("a.ts", "a();\n")],
                vec![("tsconfig.json", &clashes), ("a.ts", ts_new)],
                fails("tsconfig.json"),
            ),
            (
                "options that clash, in a file that is taken in",
                "tsc",
                vec![
                    ("tsconfig.json", taken),
                    ("conf/base.json", r#"{"module": "esnext"}"#),
                    ("a.ts", "a();\n"),
                ],
                vec![
                    ("tsconfig.json", taken),
                    ("conf/base.json", r#"{"module": "node16"}"#),
                    ("a.ts", ts_new),
                ],
                fails("tsconfig.json"),
            ),
            // They need an old file as the card made it, so nothing else can be measured with them.
            (
                "needs a change, untouched",
                "ruff",
                vec![loose, svc, ("a.py", p_old)],
                vec![has, ready, ("a.py", p_old)],
                tells("a.py"),
            ),
            (
                "needs a change, old",
                "ruff",
                vec![loose, svc, ("a.py", p_old)],
                vec![has, ready, ("a.py", p_noted)],
                tells("a.py"),
            ),
            (
                "needs a change, moved",
                "ruff",
                vec![loose, svc, ("a.py", p_old)],
                vec![has, ready, ("b.py", p_old)],
                tells("b.py"),
            ),
            (
                "needs a change, new",
                "ruff",
                vec![loose, svc, ("a.py", p_old)],
                vec![has, ready, ("a.py", p_worse)],
                fails("a.py"),
            ),
            (
                "needs a change, new of an old rule",
                "ruff",
                vec![loose, svc, ("a.py", p_old)],
                vec![has, ready, ("a.py", p_unused)],
                fails("a.py"),
            ),
            (
                "needs a change of a setting, old",
                "ruff",
                vec![loose, (vite, p_old)],
                vec![has_js, (vite, &ready_old)],
                tells(vite),
            ),
            (
                "needs a change of a setting, new",
                "ruff",
                vec![loose, (vite, p_old)],
                vec![has_js, (vite, &ready_worse)],
                fails(vite),
            ),
            // No answer before the card at all.
            (
                "no answer before",
                "ruff",
                vec![loose, clash, ("a.py", p_old)],
                vec![tight, ("a.py", p_old)],
                tells("a.py"),
            ),
        ];
        let mut wrong = Vec::new();
        for (what, tool, base, after, expected) in &cases {
            for ratchet in [true, false] {
                let trees: Trees<'_> = [base, after];
                let Some(end) = judged_by(tool, CardKind::Plan, &[], trees, ratchet, None) else {
                    return;
                };
                let paths = |all: Vec<Broken>| -> Vec<String> {
                    let all: BTreeSet<_> = all.into_iter().map(|b| b.path).collect();
                    all.into_iter().collect()
                };
                let end = match end {
                    Ok(noted) if noted.facts.is_empty() => End::Passes,
                    Ok(noted) => End::Tells(paths(noted.facts)),
                    Err(broken) => End::Fails(paths(broken)),
                };
                if end != *expected {
                    wrong.push(format!("{what} ({ratchet}): {end:?}, not {expected:?}"));
                }
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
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
            assert_eq!(told, "");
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
