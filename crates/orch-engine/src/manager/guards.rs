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
                        if look.at(&base_of(job)?, check).is_ok()
                            || !self.ratchet && look.at(job.from_tree, check).is_ok() =>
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
                if let Some(ended) = self.held(&look, job, check, &found, &mut noted)? {
                    return Ok(ended);
                }
            }
            passed();
        }
        Ok(Guarded::Passed(noted))
    }

    /// Whether what `check` found ends the change. What a card may not change, its pinned tests,
    /// is told and never held against it, and so is what a rule only warns of so far.
    fn held(
        &self,
        look: &Look<'_>,
        job: &Check<'_>,
        check: &GuardrailCheck,
        found: &[Hit],
        noted: &mut Noted,
    ) -> std::result::Result<Option<Guarded>, CanonicalError> {
        let pinned = |hit: &Hit| {
            job.pin
                .is_some_and(|pin| protected::matches_any(&hit.path, &pin.paths, true))
        };
        let (tests, mine): (Vec<Hit>, Vec<Hit>) = found.iter().cloned().partition(pinned);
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
        if let Some(ended) = self.compared(look, job, check, &mine, noted)? {
            return Ok(Some(ended));
        }
        let now = counted(&check.tool, found);
        let own = format!("{} ", check.tool);
        for ((rule, path), was) in &self.baseline {
            let n = now.get(&(rule.clone(), path.clone())).copied().unwrap_or(0);
            if rule.starts_with(&own) && n < *was {
                noted.sunk.push((rule.clone(), path.clone(), n));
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
        found: &[Hit],
        noted: &mut Noted,
    ) -> std::result::Result<Option<Guarded>, CanonicalError> {
        let grown = match self.grown(look, job, check, found, noted)? {
            Ok(grown) => grown,
            // The change repaired what kept the tool from an answer.
            Err(Problem::Failed) => {
                let what = format!(
                    "is one of {} places that {} names. It gave no answer before this change, so \
                     nothing says which of them are new",
                    found.len(),
                    check.tool
                );
                noted.facts.extend(found.first().map(|first| Broken {
                    rule: check.rules.first().cloned().unwrap_or_default(),
                    path: first.path.clone(),
                    line: first.line,
                    what,
                    ..Broken::default()
                }));
                return Ok(None);
            }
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
        let places = places(check, found, grown);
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
    /// its settings alone is told.
    fn grown(
        &self,
        look: &Look<'_>,
        job: &Check<'_>,
        check: &GuardrailCheck,
        found: &[Hit],
        noted: &mut Noted,
    ) -> std::result::Result<std::result::Result<Vec<Broken>, Problem>, CanonicalError> {
        let rule = |h: &Hit| guardrails::rule_of(&check.rules, &check.tool, &h.code);
        // The first place of each kind of finding in each file, with its rule.
        let mut first: BTreeMap<(String, String), (&String, &Hit)> = BTreeMap::new();
        for h in found {
            if let Some(rule) = rule(h) {
                first.entry(pair_of(&check.tool, h)).or_insert((rule, h));
            }
        }
        let now = counted(&check.tool, found);
        // The baseline of the repository may be that of a later goal, which found it as it was.
        let baseline = self.ratchet.then_some(&self.baseline);
        let before = |pair: &(String, String)| {
            let counted = baseline.and_then(|b| b.get(pair));
            counted.copied().unwrap_or(0)
        };
        let mut grown: Vec<_> = now
            .iter()
            .filter_map(|(pair, n)| Some((pair, *n, *first.get(pair)?)))
            .filter(|(pair, n, _)| *n > before(pair))
            .collect();
        if grown.is_empty() {
            return Ok(Ok(Vec::new()));
        }
        let (there, with_settings) = match start(look, job, check)? {
            Ok(there) => there,
            Err(problem) => return Ok(Err(problem)),
        };
        let was = |pair: &(String, String)| before(pair).max(there.get(pair).copied().unwrap_or(0));
        // A file that moved takes what is wrong in it along.
        let changes = job.git.changes::<&str>(job.from_tree, job.tree, &[])?;
        let mut moved: BTreeMap<&str, i64> = BTreeMap::new();
        let mut new = BTreeSet::new();
        let mut touched = BTreeSet::new();
        for change in &changes {
            let path = glob_text(&change.path).into_owned();
            touched.insert(path.clone());
            if change.old_blob.is_none() {
                new.insert(path);
            } else if change.new_blob.is_none() {
                for ((rule, _), n) in there.iter().filter(|((_, at), _)| *at == path) {
                    *moved.entry(rule).or_default() += n;
                }
            }
        }
        grown.retain(|(pair, n, _)| {
            let over = *n - was(pair);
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
        let count = |n: i64| usize::try_from(n).unwrap_or(0);
        let broken = grown.into_iter().map(|(pair, n, (rule, first))| Broken {
            rule: rule.clone(),
            path: pair.1.clone(),
            line: first.line,
            what: pair.0.clone(),
            layers: first.layers.clone(),
            counts: Some((count(was(pair)), count(n))),
        });
        let (held, mut unsure): (Vec<_>, Vec<_>) =
            broken.partition(|b| with_settings || touched.contains(&b.path));
        for b in &mut unsure {
            b.what.push_str(
                " (in a file this change leaves as it is, so its new settings may be all that \
                 finds it)",
            );
        }
        noted.tell(check, unsure);
        Ok(Ok(held))
    }
}

/// What was counted, and whether that was with the settings of the card.
type Started = std::result::Result<(Counts, bool), Problem>;

/// What the tool of `check` counted before the card.
fn start(
    look: &Look<'_>,
    job: &Check<'_>,
    check: &GuardrailCheck,
) -> std::result::Result<Started, CanonicalError> {
    let base = base_of(job)?;
    let at = |tree: &str| {
        look.at(tree, check)
            .map(|found| counted(&check.tool, &found))
    };
    let mut there = match at(&base) {
        Ok(there) => there,
        // The settings may need what only comes with them, such as a package of a new layer.
        Err(Problem::Failed) => return Ok(at(job.from_tree).map(|there| (there, false))),
        Err(problem) => return Ok(Err(problem)),
    };
    // Settings can be code that is checked itself, such as `eslint.config.js`. What the card wrote
    // there was not there before it.
    let taken = job.git.changes::<&str>(job.from_tree, &base, &[])?;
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

    fn check(kind: GuardrailKind) -> GuardrailCheck {
        GuardrailCheck {
            check_id: kind.as_str().to_owned(),
            guardrail_kind: kind,
            tool: "ruff".to_owned(),
            command: CommandSpec {
                argv: vec!["ruff".to_owned()],
                cwd: ".".to_owned(),
                env: vec![],
                timeout_s: 60,
                display: "ruff".to_owned(),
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
        let local = Local::new(&at("python")).unwrap();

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
            checks: vec![check(GuardrailKind::Typecheck)],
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
                assert_eq!(stage, if ratchet { RATCHET } else { "typecheck" });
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
                layers: None,
            })
            .collect();
        let mut warns = check(GuardrailKind::Typecheck);
        warns.warn_until = Some(Milestone::M2);
        let mut noted = Noted::default();
        noted.tell(&warns, broken(&warns, &hits));
        assert_eq!(noted.facts.len(), WARNED + 1);
        assert!(noted.lines().contains("found 9 in all"));
    }
}
